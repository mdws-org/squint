import CoreGraphics
import ImageIO
import UniformTypeIdentifiers
import XCTest
@testable import Squint

/// The application has one queue, so these tests share it: each waits for any
/// run to end and empties it first, and counts only the files it made.
@MainActor
final class JobQueueTests: XCTestCase {
    private var queue: JobQueue { .shared }
    private var directory: URL!

    override func setUp() async throws {
        directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("SquintTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try await waitForRunToEnd()
        queue.clear()
    }

    override func tearDown() async throws {
        try await waitForRunToEnd()
        queue.clear()
        try FileManager.default.removeItem(at: directory)
    }

    func testSameFileDroppedTwiceIsQueuedOnce() throws {
        let photo = try makeJPEG("photo.jpg")

        queue.add([photo], mode: .strip)
        queue.add([photo], mode: .strip)

        XCTAssertEqual(jobs(for: photo).count, 1)
    }

    func testSameFileInOneDropIsQueuedOnce() throws {
        let photo = try makeJPEG("photo.jpg")

        queue.add([photo, photo], mode: .strip)

        XCTAssertEqual(jobs(for: photo).count, 1)
    }

    /// `.`, `..` and a symbolic link all name the file already queued.
    func testSameFileByAnotherSpellingIsQueuedOnce() throws {
        let photo = try makeJPEG("photo.jpg")
        let subdirectory = directory.appendingPathComponent("sub", isDirectory: true)
        try FileManager.default.createDirectory(at: subdirectory, withIntermediateDirectories: true)
        let link = directory.appendingPathComponent("link.jpg")
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: photo)
        let spellings = [
            URL(fileURLWithPath: directory.path + "/./photo.jpg"),
            URL(fileURLWithPath: subdirectory.path + "/../photo.jpg"),
            link,
        ]

        queue.add([photo], mode: .strip)
        queue.add(spellings, mode: .strip)

        XCTAssertEqual(queue.jobs.count, 1)
    }

    func testDifferentFileIsStillQueued() throws {
        let first = try makeJPEG("first.jpg")
        let second = try makeJPEG("second.jpg")

        queue.add([first], mode: .strip)
        queue.add([second], mode: .strip)

        XCTAssertEqual(jobs(for: first).count, 1)
        XCTAssertEqual(jobs(for: second).count, 1)
    }

    func testRunFinishesEveryJob() async throws {
        let first = try makeJPEG("first.jpg")
        let second = try makeJPEG("second.jpg")

        queue.add([first, second], mode: .strip)
        try await waitForRunToEnd()

        XCTAssertFalse(queue.isRunning)
        XCTAssertEqual(queue.jobs.count, 2)
        for job in queue.jobs {
            XCTAssertNotEqual(job.state, .waiting, job.name)
            XCTAssertNotEqual(job.state, .working, job.name)
        }
    }

    func testFileWhoseJobFinishedMayBeQueuedAgain() async throws {
        let photo = try makeJPEG("photo.jpg")

        queue.add([photo], mode: .strip)
        try await waitForRunToEnd()
        queue.add([photo], mode: .strip)

        let queued = jobs(for: photo)
        XCTAssertEqual(queued.count, 2)
        XCTAssertEqual(queued.last?.state, .waiting)
    }

    private func jobs(for url: URL) -> [Job] {
        queue.jobs.filter { $0.url == url }
    }

    private func waitForRunToEnd() async throws {
        let deadline = Date().addingTimeInterval(30)
        while queue.isRunning {
            guard Date() < deadline else {
                XCTFail("the run did not end within 30 seconds")
                return
            }
            try await Task.sleep(nanoseconds: 10_000_000)
        }
    }

    /// A small real JPEG, so the engine has a picture to work on.
    private func makeJPEG(_ name: String) throws -> URL {
        let url = directory.appendingPathComponent(name)
        let context = try XCTUnwrap(CGContext(
            data: nil, width: 16, height: 16, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpace(name: CGColorSpace.sRGB)!,
            bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue
        ))
        context.setFillColor(red: 0.8, green: 0.3, blue: 0.1, alpha: 1)
        context.fill(CGRect(x: 0, y: 0, width: 16, height: 16))
        let image = try XCTUnwrap(context.makeImage())
        let destination = try XCTUnwrap(
            CGImageDestinationCreateWithURL(url as CFURL, UTType.jpeg.identifier as CFString, 1, nil)
        )
        CGImageDestinationAddImage(destination, image, nil)
        XCTAssertTrue(CGImageDestinationFinalize(destination))
        return url
    }
}
