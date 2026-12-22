import Foundation
import UniformTypeIdentifiers

/// Runs jobs with a concurrency limit chosen from what the machine can hold.
///
/// Cores are the wrong limit here. A perceptual comparison of a 12 megapixel
/// image peaks at 2.84 GB, so running one per core drives a 16 GB machine into
/// swap and finishes slower than running fewer. Fast mode evaluates no metric and
/// is bounded by cores as usual.
@MainActor
final class JobQueue: ObservableObject {
    /// One queue for the whole application. The window and the Finder service
    /// both feed it, so work arriving by either route joins the same run and
    /// respects the same concurrency limit — including work that arrives while a
    /// run is already under way, which is re-checked rather than left waiting.
    static let shared = JobQueue()

    private init() {}

    @Published private(set) var jobs: [Job] = []
    @Published private(set) var isRunning = false
    /// What the window's picker governs. It decides what a drop onto the
    /// window does, and nothing else: files arriving from Finder carry their own.
    @Published var choice: WindowChoice = .shrink
    @Published var target: Double = 80

    /// Measured peak for one 12 megapixel comparison: 2.84 GB. Rounded up,
    /// because the figure grows with pixel count and phone cameras are moving up.
    private static let bytesPerQualityJob: UInt64 = 3_000_000_000

    /// Fraction of physical memory this application is willing to claim.
    ///
    /// Chosen to reproduce the measured optimum. On an 8 core, 8 GB machine,
    /// 16 files in quality mode took 36 s at two concurrent, 60 s at four, and
    /// 116 s at eight, against 63 s if run one at a time. Concurrency past the
    /// point where the working sets fit is not merely wasted, it is negative:
    /// eight-way was nearly twice as slow as serial. This share yields 2 on 8 GB,
    /// 4 on 16 GB, 8 on 32 GB.
    private static let memoryShare = 0.75

    /// The cap for a batch, set by the most demanding mode it contains.
    ///
    /// A quality job holds gigabytes where a fast job holds megabytes, so one
    /// quality job in the batch binds the whole pass. Batches are single-mode in
    /// practice, since a right-click carries one instruction; the mixed case is
    /// rare enough to be worth handling conservatively rather than cleverly.
    static func concurrencyLimit(for jobs: [Job]) -> Int {
        let cores = ProcessInfo.processInfo.activeProcessorCount
        guard jobs.contains(where: { $0.mode == .quality }) else {
            // Fast peaks at 167 MB per job and strip does not decode at all, so
            // memory is not the binding constraint for either.
            return cores
        }
        let usable = UInt64(Double(ProcessInfo.processInfo.physicalMemory) * memoryShare)
        let byMemory = Int(usable / bytesPerQualityJob)
        return max(1, min(cores, byMemory))
    }

    /// Queue files, in the mode they were asked for.
    ///
    /// The mode travels with the job rather than being read off this object when
    /// the run starts. A right-click carries its own instruction, and a file
    /// queued as Strip must not be re-encoded because something else changed the
    /// window's picker in between.
    func add(_ urls: [URL], mode: Engine.Mode, target: Double? = nil) {
        add(urls, preset: .plain(mode), target: target)
    }

    func add(_ urls: [URL], preset: Preset, target: Double? = nil) {
        let requested = target ?? preset.target ?? self.target
        // A file already waiting or being worked on is not queued again. The
        // same file dropped twice, or sent from Finder while it sits in the
        // window's queue, would otherwise be read and replaced by two jobs at
        // once. A file whose job has finished may be queued again.
        var seen = Set(jobs.filter { $0.state == .waiting || $0.state == .working }.map { Self.key(for: $0.url) })
        let fresh = urls.filter { seen.insert(Self.key(for: $0)).inserted }
        jobs.append(contentsOf: fresh.map { Job(url: $0, preset: preset, target: requested) })

        // Claimed here, synchronously, rather than inside the task. `run` is
        // enqueued and not executed, so two calls landing before it starts would
        // both find this false and both begin a run over overlapping snapshots —
        // the same file read, optimized and replaced twice at once.
        guard !isRunning else { return }
        isRunning = true
        Task { await run() }
    }

    /// One path for one file however its URL spells it: `..`, `.` and symbolic
    /// links resolved.
    private static func key(for url: URL) -> String {
        url.standardizedFileURL.resolvingSymlinksInPath().path
    }

    func clear() {
        guard !isRunning else { return }
        jobs.removeAll()
    }

    /// Drain the queue, including anything that arrives while draining.
    ///
    /// `isRunning` is already true on entry, claimed by `add`.
    private func run() async {
        defer { isRunning = false }

        // Re-checked after each pass. Work queued while a pass was in flight used
        // to be appended and then never looked at again: the rows sat at
        // "waiting" for good, which reads as done and is the worst possible
        // outcome for a batch whose whole purpose was removing a location.
        while true {
            let pass = jobs.filter { $0.state == .waiting }
            if pass.isEmpty { return }
            await runPass(pass)
        }
    }

    private func runPass(_ pass: [Job]) async {
        var pending = pass[...]
        let limit = Self.concurrencyLimit(for: pass)

        await withTaskGroup(of: Void.self) { group in
            var active = 0
            while !pending.isEmpty || active > 0 {
                while active < limit, let job = pending.first {
                    pending = pending.dropFirst()
                    active += 1
                    job.state = .working
                    let (preset, target) = (job.preset, job.target)
                    group.addTask { await Self.process(job, preset: preset, target: target) }
                }
                if active > 0 {
                    await group.next()
                    active -= 1
                }
            }
        }
    }

    /// What a file looked like when it was read: its length, when it was last
    /// written, and which file on the volume it is.
    private struct Stamp: Equatable {
        let size: Int
        let modified: Date
        let file: Int

        init(_ url: URL) throws {
            let attributes = try FileManager.default.attributesOfItem(atPath: url.path)
            size = (attributes[.size] as? NSNumber)?.intValue ?? -1
            modified = attributes[.modificationDate] as? Date ?? .distantPast
            file = (attributes[.systemFileNumber] as? NSNumber)?.intValue ?? -1
        }
    }

    /// Read, optimize, and replace. The work happens off the main actor; only the
    /// state update comes back to it.
    ///
    /// The file is stamped before it is read and checked again before it is
    /// replaced. A quality search can take a minute, and an edit saved in that
    /// time would otherwise be overwritten by a result made from the bytes
    /// the file held before it.
    private static func process(_ job: Job, preset: Preset, target: Double) async {
        let url = await job.url
        let outcome: Job.State = await Task.detached(priority: .userInitiated) {
            do {
                let readAt = try Stamp(url)
                let input = try Data(contentsOf: url)
                // Judged from the bytes, not the name: a JPEG that arrived
                // as `.heic` is a JPEG and may be replaced in place as one,
                // and a HEIC named `.jpg` is still a HEIC. The engine writes
                // JPEG for every format it cannot re-encode as itself, so the
                // only place such a picture may go is beside itself.
                // The store edition writes nothing beside an original, so it
                // names the treatment that still applies here instead.
                let besideOnly = Edition.isStore
                    ? "this picture would become a JPEG beside the original, which only the full edition writes; Strip removes its location data in place"
                    : "this picture is re-encoded as a JPEG, so it can only be written beside the original; use Squint: Shrink for Email"
                let isIsobmff = input.count >= 12 && input[4..<8].elementsEqual("ftyp".utf8)
                if isIsobmff && preset.writesInPlace && preset.mode != .strip {
                    return .failed(besideOnly)
                }
                // Strip is told the file's type so a camera raw can be checked
                // to still open once stripped.
                let result = preset.mode == .strip
                    ? try Engine.strip(input, typeHint: UTType(filenameExtension: url.pathExtension)?.identifier)
                    : try Engine.optimize(
                        input,
                        mode: preset.mode,
                        format: preset.format,
                        target: target,
                        fixedQuality: preset.fixedQuality,
                        pngMinQuality: preset.pngMinQuality,
                        maxDimension: preset.maxDimension
                    )
                let destination = preset.destination(for: url, outputExtension: result.outputExtension)
                // Compared without regard to case, because the volume very
                // likely does not regard it either: `Photo.AVIF` converted to
                // AVIF would be written to `Photo.avif`, which on a
                // case-insensitive disk is the original.
                let landsOnSource = destination.path.lowercased() == url.path.lowercased()
                // The check that actually guards the write: whatever the name
                // said, a result of another format never lands on the source.
                if result.converted && landsOnSource {
                    // The guard fires on where the result would land, not on
                    // what the source is, so the message says that and no
                    // more: a PNG named `.avif` arrives here too.
                    return .failed(
                        preset.format == .avif
                            ? "the AVIF would be written over the original, so nothing was written"
                            : besideOnly
                    )
                }
                if landsOnSource {
                    let replaced = try Writer.replaceInPlace(url, with: result.data) {
                        try Stamp(url) == readAt
                    }
                    guard replaced else {
                        return .failed("the file changed while Squint was working on it, so nothing was written")
                    }
                } else {
                    // A derived copy: the original is not touched, and a copy
                    // from an earlier run of the same preset is replaced.
                    try result.data.write(to: destination, options: .atomic)
                }
                return .done(
                    bytes: result.data.count,
                    originalBytes: result.originalBytes,
                    score: result.score,
                    hdr: result.hdr,
                    quantized: result.quantized,
                    outputExtension: result.outputExtension,
                    attachments: result.attachments,
                    scripts: result.scripts,
                    qualityFallback: result.qualityFallback
                )
            } catch let failure as Engine.Failure {
                // "Already optimal" answers a question about the original.
                // A conversion asked a different one, whether a smaller file
                // of another kind exists, and when the engine refuses the
                // larger result the honest outcome is that nothing was
                // written, said in those words.
                if failure.isAlreadyOptimal && preset.format != .jpeg {
                    return .failed(
                        "an \(preset.format.name) of this picture would be larger than the original, so none was written"
                    )
                }
                return failure.isAlreadyOptimal ? .alreadyOptimal : .failed(failure.message)
            } catch {
                return .failed(error.localizedDescription)
            }
        }.value

        await MainActor.run { job.state = outcome }
    }
}
