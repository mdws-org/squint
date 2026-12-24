import AppIntents
import CoreGraphics
import ImageIO
import UniformTypeIdentifiers
import XCTest
@testable import Squint

/// The Shortcuts action as Shortcuts runs it: files in, files out, and no
/// folder anywhere.
final class ShortcutsActionTests: XCTestCase {
    private var directory: URL!

    override func setUpWithError() throws {
        directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("SquintShortcutsTests-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        try FileManager.default.removeItem(at: directory)
    }

    func testTheActionOffersAllSixTreatmentsUnderTheirFinderNames() {
        let choices = ShortcutTreatment.choices(recipesIn: nil)

        XCTAssertEqual(choices.map(\.id), ["shrink", "email", "social", "quality", "avif", "strip"])
        XCTAssertEqual(choices.map(ShortcutTreatment.title(of:)), [
            "Shrink", "Shrink for Email", "Shrink for Social",
            "Shrink to a Quality Target", "Convert to AVIF", "Remove Location Data",
        ])
    }

    func testARecipeInTheFolderIsOfferedAfterTheBuiltIns() throws {
        try Data("name = Thumb\nmode = fast\nquality = 40\nmax-dimension = 32\nsuffix = -thumb\n".utf8)
            .write(to: directory.appendingPathComponent("thumb.recipe"))

        let choices = ShortcutTreatment.choices(recipesIn: directory)

        XCTAssertEqual(choices.count, 7)
        XCTAssertEqual(choices.last?.id, "recipe:thumb")
        XCTAssertEqual(choices.last.map(ShortcutTreatment.title(of:)), "Thumb")

        let output = try ShortcutTreatment.run(try jpeg(side: 128), filename: "photo.jpg", choice: try XCTUnwrap(choices.last))
        XCTAssertEqual(output.filename, "photo-thumb.jpg")
        XCTAssertEqual(try size(of: output.data).width, 32)
    }

    func testShrinkKeepsTheNameAndReturnsASmallerJPEG() throws {
        let photo = try jpeg(side: 512)

        let output = try ShortcutTreatment.run(photo, filename: "photo.jpg", choice: .shrink)

        XCTAssertEqual(output.filename, "photo.jpg")
        XCTAssertLessThan(output.data.count, photo.count)
        XCTAssertEqual(try size(of: output.data).width, 512)
    }

    func testShrinkForEmailCapsTheLongEdgeAndNamesTheCopy() throws {
        let output = try ShortcutTreatment.run(try jpeg(side: 2400), filename: "IMG_0001.jpeg", choice: .email)

        XCTAssertEqual(output.filename, "IMG_0001-email.jpg")
        XCTAssertEqual(try size(of: output.data).width, 2048)
    }

    func testConvertToAVIFReturnsAnAVIFNamedAsOne() throws {
        let output = try ShortcutTreatment.run(try jpeg(side: 512), filename: "photo.jpg", choice: .avif)

        XCTAssertEqual(output.filename, "photo.avif")
        XCTAssertTrue(output.data[4..<8].elementsEqual("ftyp".utf8))
    }

    func testAPictureWithNothingToRemoveComesBackAsItArrived() throws {
        let photo = try jpeg(side: 16)
        let stripped = try ShortcutTreatment.run(photo, filename: "photo.jpg", choice: .strip).data

        let again = try ShortcutTreatment.run(stripped, filename: "photo.jpg", choice: .strip)

        XCTAssertEqual(again.data, stripped)
        XCTAssertEqual(again.filename, "photo.jpg")
    }

    func testAFileTheEngineRefusesIsRefusedByNameWithTheEnginesReason() throws {
        let junk = Data("this is not a picture".utf8)
        var engineMessage = ""
        do { _ = try Engine.optimize(junk, mode: .fast) } catch { engineMessage = error.localizedDescription }
        XCTAssertFalse(engineMessage.isEmpty)

        XCTAssertThrowsError(try ShortcutTreatment.run(junk, filename: "notes.jpg", choice: .shrink)) { error in
            XCTAssertEqual(error.localizedDescription, "notes.jpg: \(engineMessage)")
            XCTAssertTrue(error is ShortcutTreatment.Refusal)
        }
    }

    /// The intent itself, as Shortcuts calls it.
    func testTheIntentReturnsOneFileForEachItWasGiven() async throws {
        var intent = ShrinkImagesIntent()
        intent.files = [
            IntentFile(data: try jpeg(side: 512), filename: "a.jpg", type: .jpeg),
            IntentFile(data: try jpeg(side: 256), filename: "b.jpg", type: .jpeg),
        ]
        intent.treatment = TreatmentEntity(.social)

        let files = try await intent.perform().value ?? []

        XCTAssertEqual(files.map(\.filename), ["a-social.jpg", "b-social.jpg"])
        XCTAssertEqual(try size(of: try XCTUnwrap(files.first).data).width, 512)
    }

    func testTheIntentStopsOnAFileTheEngineRefuses() async throws {
        var intent = ShrinkImagesIntent()
        intent.files = [IntentFile(data: Data("no".utf8), filename: "bad.png", type: .png)]
        intent.treatment = TreatmentEntity(.quality)

        do {
            _ = try await intent.perform()
            XCTFail("a file that is not a picture was passed through")
        } catch {
            XCTAssertTrue(error.localizedDescription.hasPrefix("bad.png: "), error.localizedDescription)
        }
    }

    func testEveryTreatmentIsListedForShortcutsAndFoundAgainByItsID() async throws {
        let listed = try await TreatmentQuery().suggestedEntities()
        XCTAssertEqual(Array(listed.map(\.id).prefix(6)), ["shrink", "email", "social", "quality", "avif", "strip"])

        let found = try await TreatmentQuery().entities(for: ["strip", "recipe:not-there"])
        XCTAssertEqual(found.map(\.title), ["Remove Location Data"])
    }

    /// A square with a gradient and some noise, so there is something to
    /// compress and something a size cap changes.
    private func jpeg(side: Int, quality: Double = 0.95) throws -> Data {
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
        let data = NSMutableData()
        let destination = try XCTUnwrap(
            CGImageDestinationCreateWithData(data, UTType.jpeg.identifier as CFString, 1, nil)
        )
        CGImageDestinationAddImage(
            destination, image, [kCGImageDestinationLossyCompressionQuality: quality] as CFDictionary
        )
        XCTAssertTrue(CGImageDestinationFinalize(destination))
        return data as Data
    }

    private func size(of picture: Data) throws -> (width: Int, height: Int) {
        let source = try XCTUnwrap(CGImageSourceCreateWithData(picture as CFData, nil))
        let image = try XCTUnwrap(CGImageSourceCreateImageAtIndex(source, 0, nil))
        return (image.width, image.height)
    }
}
