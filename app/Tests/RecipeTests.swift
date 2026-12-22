import CoreGraphics
import ImageIO
import UniformTypeIdentifiers
import XCTest
@testable import Squint

/// Recipes as the application meets them: files in a folder, read by the
/// engine, and applied through the same queue as every other treatment.
@MainActor
final class RecipeTests: XCTestCase {
    private var directory: URL!

    override func setUp() async throws {
        directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("SquintRecipeTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try await waitForRunToEnd()
        JobQueue.shared.clear()
    }

    override func tearDown() async throws {
        try await waitForRunToEnd()
        JobQueue.shared.clear()
        try FileManager.default.removeItem(at: directory)
    }

    func testEmailAndSocialAreTheEnginesRecipeFiles() throws {
        let email = try XCTUnwrap(Engine.builtInRecipe(SQUINT_RECIPE_EMAIL))
        XCTAssertEqual(email.name, "Email")
        XCTAssertEqual(email.maxDimension, 2048)
        XCTAssertEqual(email.suffix, "-email")
        XCTAssertEqual(email.summary, WindowChoice.email.summary)
        XCTAssertEqual(Preset.email.maxDimension, 2048)
        XCTAssertEqual(Preset.email.suffix, "-email")
        XCTAssertEqual(Preset.email.mode, .fast)

        let social = try XCTUnwrap(Engine.builtInRecipe(SQUINT_RECIPE_SOCIAL))
        XCTAssertEqual(social.summary, WindowChoice.social.summary)
        XCTAssertEqual(Preset.social.maxDimension, 1440)
        XCTAssertEqual(Preset.social.suffix, "-social")
        XCTAssertNil(Engine.builtInRecipe(2))
    }

    func testFolderIsReadIntoChoicesAndRefusals() throws {
        try write("web.recipe", "name = Web hero\nmode = quality\nformat = avif\ntarget = 72.5\nmax-dimension = 1600\n")
        try write("archive.recipe", "name = Archive\nmode = fast\nquality = 90\npng-quality = -1\nsuffix = _a\n")
        try write("broken.recipe", "name = Broken\nmode = fast\nmax-dimention = 9\n")
        try write("email.recipe", "name = Mine\nmode = strip\n")
        try write("Not An Id.recipe", "name = Odd\nmode = strip\n")
        try write("notes.txt", "name = Ignored\nmode = strip\n")
        try write("zbig.recipe", "name = Big\nmode = strip\n" + String(repeating: "#", count: 5000))

        let (choices, refused) = RecipeStore.read(directory)

        XCTAssertEqual(choices.map(\.label), ["Archive", "Web hero"])
        XCTAssertEqual(choices.map(\.id), ["recipe:archive", "recipe:web"])
        XCTAssertTrue(choices.allSatisfy { $0.isRecipe && !$0.usesTarget })

        let archive = choices[0].preset
        XCTAssertEqual(archive.fixedQuality, 90)
        XCTAssertEqual(archive.pngMinQuality, -1)
        XCTAssertEqual(archive.suffix, "_a")
        XCTAssertNil(archive.target)
        XCTAssertFalse(archive.writesInPlace)

        let web = choices[1].preset
        XCTAssertEqual(web.format, .avif)
        XCTAssertEqual(web.target, 72.5)
        XCTAssertEqual(web.maxDimension, 1600)

        try FileManager.default.createSymbolicLink(
            at: directory.appendingPathComponent("linked.recipe"),
            withDestinationURL: directory.appendingPathComponent("web.recipe")
        )
        let again = RecipeStore.read(directory)
        XCTAssertEqual(again.choices.map(\.id), ["recipe:archive", "recipe:web"], "a link was read as a recipe")
        XCTAssertTrue(again.refused.contains { $0.hasPrefix("linked.recipe") && $0.contains("plain file") })

        XCTAssertEqual(refused.count, 4)
        XCTAssertTrue(refused.contains { $0.hasPrefix("zbig.recipe") && $0.contains("4096") })
        XCTAssertTrue(refused.contains { $0.hasPrefix("broken.recipe") && $0.contains("line 3") && $0.contains("max-dimention") })
        XCTAssertTrue(refused.contains { $0.hasPrefix("email.recipe") && $0.contains("built-in") })
        XCTAssertTrue(refused.contains { $0.hasPrefix("Not An Id.recipe") })
    }

    func testThePickerListsTheFirstTwentyFourByFileName() throws {
        for number in (1...26).reversed() {
            try write(String(format: "r%02d.recipe", number), "name = Recipe \(number)\nmode = strip\n")
        }

        let (choices, refused) = RecipeStore.read(directory)

        XCTAssertEqual(choices.count, 24)
        XCTAssertEqual(choices.first?.label, "Recipe 1")
        XCTAssertEqual(choices.last?.label, "Recipe 24")
        XCTAssertEqual(refused.count, 2)
        XCTAssertTrue(refused.allSatisfy { $0.contains("24") }, "\(refused)")
    }

    func testARecipeWithNoSuffixReplacesTheOriginalInPlace() async throws {
        try write("small.recipe", "name = Small\nmode = fast\nquality = 20\n")
        let choice = try XCTUnwrap(RecipeStore.read(directory).choices.first)
        let photo = try makeJPEG("photo.jpg", side: 256)
        let before = try Data(contentsOf: photo)

        JobQueue.shared.add([photo], preset: choice.preset)
        try await waitForRunToEnd()

        let after = try Data(contentsOf: photo)
        XCTAssertLessThan(after.count, before.count)
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: directory.path).sorted(), ["photo.jpg", "small.recipe"])
    }

    func testAFolderThatIsNotThereHoldsNothing() {
        let (choices, refused) = RecipeStore.read(directory.appendingPathComponent("absent"))
        XCTAssertTrue(choices.isEmpty)
        XCTAssertTrue(refused.isEmpty)
    }

    func testARecipeIsAppliedByTheQueue() async throws {
        try write("thumb.recipe", "name = Thumb\nmode = fast\nquality = 40\nmax-dimension = 32\nsuffix = -thumb\n")
        let choice = try XCTUnwrap(RecipeStore.read(directory).choices.first)
        let photo = try makeJPEG("photo.jpg", side: 128)
        let before = try Data(contentsOf: photo)

        JobQueue.shared.add([photo], preset: choice.preset)
        try await waitForRunToEnd()

        XCTAssertEqual(try Data(contentsOf: photo), before, "the original was changed")
        let copy = directory.appendingPathComponent("photo-thumb.jpg")
        let source = try XCTUnwrap(CGImageSourceCreateWithURL(copy as CFURL, nil))
        let image = try XCTUnwrap(CGImageSourceCreateImageAtIndex(source, 0, nil))
        XCTAssertEqual(image.width, 32)
        XCTAssertEqual(image.height, 32)
    }

    func testARecipeThatWouldLandOnTheOriginalWritesNothing() async throws {
        // An AVIF recipe with a size cap, given a file already named `.avif`:
        // the name it would write is the original's.
        try write("small.recipe", "name = Small\nmode = fast\nformat = avif\nmax-dimension = 64\n")
        let choice = try XCTUnwrap(RecipeStore.read(directory).choices.first)
        let photo = try makeJPEG("photo.avif", side: 128, type: UTType("public.avif")!)
        let before = try Data(contentsOf: photo)

        JobQueue.shared.add([photo], preset: choice.preset)
        try await waitForRunToEnd()

        XCTAssertEqual(try Data(contentsOf: photo), before, "the original was replaced")
        let job = try XCTUnwrap(JobQueue.shared.jobs.first { $0.url == photo })
        guard case .failed(let reason) = job.state else {
            return XCTFail("the job was not refused: \(job.state)")
        }
        XCTAssertTrue(reason.contains("over the original"), reason)
    }

    func testARecipesTargetIsTheOneSearchedFor() throws {
        try write("web.recipe", "name = Web\nmode = quality\ntarget = 61\n")
        let choice = try XCTUnwrap(RecipeStore.read(directory).choices.first)
        let photo = try makeJPEG("held.jpg", side: 16)
        JobQueue.shared.target = 85

        // Queued, not run: the target a job carries is fixed when it is added.
        JobQueue.shared.add([photo], preset: choice.preset)
        let job = try XCTUnwrap(JobQueue.shared.jobs.first { $0.url == photo })

        XCTAssertEqual(job.target, 61)
        JobQueue.shared.target = 80
    }

    private func write(_ name: String, _ text: String) throws {
        try Data(text.utf8).write(to: directory.appendingPathComponent(name))
    }

    private func waitForRunToEnd() async throws {
        let deadline = Date().addingTimeInterval(30)
        while JobQueue.shared.isRunning {
            guard Date() < deadline else {
                XCTFail("the run did not end within 30 seconds")
                return
            }
            try await Task.sleep(nanoseconds: 10_000_000)
        }
    }

    /// A square with a gradient, so that it has something to compress.
    private func makeJPEG(_ name: String, side: Int, type: UTType = .jpeg) throws -> URL {
        let url = directory.appendingPathComponent(name)
        let context = try XCTUnwrap(CGContext(
            data: nil, width: side, height: side, bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpace(name: CGColorSpace.sRGB)!,
            bitmapInfo: CGImageAlphaInfo.noneSkipLast.rawValue
        ))
        for row in 0..<side {
            let shade = CGFloat(row) / CGFloat(side)
            context.setFillColor(red: shade, green: 0.3, blue: 1 - shade, alpha: 1)
            context.fill(CGRect(x: 0, y: row, width: side, height: 1))
        }
        let image = try XCTUnwrap(context.makeImage())
        let destination = try XCTUnwrap(
            CGImageDestinationCreateWithURL(url as CFURL, type.identifier as CFString, 1, nil)
        )
        CGImageDestinationAddImage(destination, image, nil)
        XCTAssertTrue(CGImageDestinationFinalize(destination))
        return url
    }
}
