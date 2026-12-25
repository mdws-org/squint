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

    /// A treatment added to the full edition's window is one the action has
    /// to offer too.
    func testTheActionOffersWhatTheFullEditionsWindowOffers() {
        let window = WindowChoice.builtIn(store: false)

        XCTAssertEqual(window.count, WindowChoice.BuiltIn.allCases.count)
        XCTAssertEqual(ShortcutTreatment.choices(recipesIn: nil, store: false), window)
    }

    /// The store edition's window leaves out what writes beside an original.
    /// The action writes nowhere, so it leaves nothing out.
    func testTheStoreEditionsActionOffersTheThreeItsWindowLeavesOut() {
        let window = WindowChoice.builtIn(store: true)
        let action = ShortcutTreatment.choices(recipesIn: nil, store: true)

        XCTAssertEqual(window, [.shrink, .quality, .strip])
        XCTAssertEqual(action.filter { !window.contains($0) }, [.email, .social, .avif])
        XCTAssertEqual(action.count, WindowChoice.BuiltIn.allCases.count)
    }

    /// The names are the Finder entries', as the application's Info.plist
    /// registers them, without the application's name in front.
    func testEachTreatmentGoesByItsFinderEntrysName() throws {
        let services = try XCTUnwrap(Bundle.main.infoDictionary?["NSServices"] as? [[String: Any]])
        let entries = services.compactMap { ($0["NSMenuItem"] as? [String: String])?["default"] }
        XCTAssertEqual(entries.count, 6)

        XCTAssertEqual(
            ShortcutTreatment.choices(recipesIn: nil, store: false).map { "Squint: " + ShortcutTreatment.title(of: $0) },
            entries
        )
    }

    func testTheStoreEditionOffersOnlyTheRecipesThatReplaceAFileInPlace() throws {
        try Data("name = Thumb\nmode = fast\nquality = 40\nmax-dimension = 32\nsuffix = -thumb\n".utf8)
            .write(to: directory.appendingPathComponent("thumb.recipe"))
        try Data("name = Small\nmode = fast\nquality = 40\n".utf8)
            .write(to: directory.appendingPathComponent("small.recipe"))

        let full = ShortcutTreatment.choices(recipesIn: directory, store: false).filter(\.isRecipe).map(\.id)
        let store = ShortcutTreatment.choices(recipesIn: directory, store: true).filter(\.isRecipe).map(\.id)

        XCTAssertEqual(full.sorted(), ["recipe:small", "recipe:thumb"])
        XCTAssertEqual(store, ["recipe:small"])
    }

    func testARecipeInTheFolderIsOfferedAfterTheBuiltIns() throws {
        try Data("name = Thumb\nmode = fast\nquality = 40\nmax-dimension = 32\nsuffix = -thumb\n".utf8)
            .write(to: directory.appendingPathComponent("thumb.recipe"))

        let choices = ShortcutTreatment.choices(recipesIn: directory, store: false)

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

        XCTAssertThrowsError(try ShortcutTreatment.run(junk, filename: "notes.jpg", choice: .shrink)) { error in
            XCTAssertEqual(error.localizedDescription, 
                "notes.jpg: decode failed: The image format could not be determined; the file was not changed"
)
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
        XCTAssertEqual(Array(listed.map(\.id).prefix(6)), WindowChoice.BuiltIn.allCases.map(\.rawValue))

        let found = try await TreatmentQuery().entities(for: ["strip", "recipe:not-there"])
        XCTAssertEqual(found.map(\.title), ["Remove Location Data"])
    }

    func testAPDFComesBackAsASmallerPDFUnderItsOwnName() async throws {
        let document = try pdf(picturing: try picture(side: 1024, noisy: true))
        var intent = ShrinkImagesIntent()
        intent.files = [IntentFile(data: document, filename: "scan.pdf", type: .pdf)]
        intent.treatment = TreatmentEntity(.shrink)

        let files = try await intent.perform().value ?? []
        let file = try XCTUnwrap(files.first)

        XCTAssertEqual(file.filename, "scan.pdf")
        XCTAssertTrue(file.data.starts(with: Array("%PDF".utf8)))
        XCTAssertLessThan(file.data.count, document.count)
    }

    /// A file on disk, as Shortcuts hands one over from Finder.
    func testAFileOnDiskIsLeftAsItWasAndNothingIsWrittenBesideIt() async throws {
        let original = try jpeg(side: 512)
        let url = directory.appendingPathComponent("photo.jpg")
        try original.write(to: url)
        var intent = ShrinkImagesIntent()
        intent.files = [IntentFile(fileURL: url, filename: "photo.jpg", type: .jpeg)]

        for choice in [WindowChoice.shrink, .email, .avif, .strip] {
            intent.treatment = TreatmentEntity(choice)
            let files = try await intent.perform().value ?? []
            XCTAssertEqual(files.count, 1, choice.id)
        }

        XCTAssertEqual(try Data(contentsOf: url), original)
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: directory.path), ["photo.jpg"])
    }

    func testAHEICIsShrunkToAJPEGNamedAsOne() throws {
        let heic = try encoded(try picture(side: 512), as: .heic, quality: 0.95)

        let output = try ShortcutTreatment.run(heic, filename: "IMG_0001.HEIC", choice: .shrink)

        XCTAssertEqual(output.filename, "IMG_0001.jpg")
        XCTAssertTrue(output.data.starts(with: [0xFF, 0xD8]))
    }

    func testAnAVIFIsShrunkToAJPEGNamedAsOne() throws {
        let avif = try ShortcutTreatment.run(try jpeg(side: 512), filename: "photo.jpg", choice: .avif).data

        let output = try ShortcutTreatment.run(avif, filename: "photo.avif", choice: .shrink)

        XCTAssertEqual(output.filename, "photo.jpg")
        XCTAssertTrue(output.data.starts(with: [0xFF, 0xD8]))
    }

    /// An AVIF already searched to the target has no smaller AVIF.
    func testAConversionThatWouldBeLargerIsRefusedByName() throws {
        let avif = try ShortcutTreatment.run(try jpeg(side: 512), filename: "photo.jpg", choice: .avif).data

        XCTAssertThrowsError(try ShortcutTreatment.run(avif, filename: "photo.avif", choice: .avif)) { error in
            XCTAssertEqual(
                error.localizedDescription,
                "photo.avif: an AVIF of this picture would be larger than the original, so none was made"
            )
        }
    }

    /// A one-page PDF holding one picture, as a scanner writes one.
    private func pdf(picturing image: CGImage) throws -> Data {
        let data = NSMutableData()
        var box = CGRect(x: 0, y: 0, width: 612, height: 792)
        let consumer = try XCTUnwrap(CGDataConsumer(data: data))
        let context = try XCTUnwrap(CGContext(consumer: consumer, mediaBox: &box, nil))
        context.beginPDFPage(nil)
        context.draw(image, in: box)
        context.endPDFPage()
        context.closePDF()
        return data as Data
    }

    private func jpeg(side: Int, quality: Double = 0.95) throws -> Data {
        try encoded(try picture(side: side), as: .jpeg, quality: quality)
    }

    private func encoded(_ image: CGImage, as type: UTType, quality: Double) throws -> Data {
        let data = NSMutableData()
        let destination = try XCTUnwrap(CGImageDestinationCreateWithData(data, type.identifier as CFString, 1, nil))
        CGImageDestinationAddImage(
            destination, image, [kCGImageDestinationLossyCompressionQuality: quality] as CFDictionary
        )
        XCTAssertTrue(CGImageDestinationFinalize(destination))
        return data as Data
    }

    /// A square with a gradient, so there is something to compress and
    /// something a size cap changes. With `noisy`, each row also carries
    /// blocks of a repeatable pseudo-random shade, which a lossless
    /// compressor cannot fold away.
    private func picture(side: Int, noisy: Bool = false) throws -> CGImage {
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
        if noisy {
            var state: UInt64 = 0x5DEECE66D
            for row in stride(from: 0, to: side, by: 4) {
                for column in stride(from: 0, to: side, by: 4) {
                    state = state &* 6364136223846793005 &+ 1442695040888963407
                    let shade = CGFloat((state >> 33) & 0xFF) / 255
                    context.setFillColor(red: shade, green: shade, blue: 1 - shade, alpha: 1)
                    context.fill(CGRect(x: column, y: row, width: 4, height: 4))
                }
            }
        }
        return try XCTUnwrap(context.makeImage())
    }

    private func size(of picture: Data) throws -> (width: Int, height: Int) {
        let source = try XCTUnwrap(CGImageSourceCreateWithData(picture as CFData, nil))
        let image = try XCTUnwrap(CGImageSourceCreateImageAtIndex(source, 0, nil))
        return (image.width, image.height)
    }
}
