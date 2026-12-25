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
        // Back to this edition's own folder, for whichever test runs next.
        await RecipeStore.shared.reload()
    }

    func testEmailAndSocialAreTheEnginesRecipeFiles() throws {
        let email = try XCTUnwrap(Engine.builtInRecipe(SQUINT_RECIPE_EMAIL))
        XCTAssertEqual(email.name, "Email")
        XCTAssertEqual(email.maxDimension, 2048)
        XCTAssertEqual(email.suffix, "-email")
        XCTAssertEqual(email.mode, .fast)
        // The window's sentence is written in Swift and the recipe's in the
        // engine's file: the two must say the same thing.
        XCTAssertEqual(email.summary, WindowChoice.email.summary)

        let social = try XCTUnwrap(Engine.builtInRecipe(SQUINT_RECIPE_SOCIAL))
        XCTAssertEqual(social.name, "Social")
        XCTAssertEqual(social.maxDimension, 1440)
        XCTAssertEqual(social.suffix, "-social")
        XCTAssertEqual(social.summary, WindowChoice.social.summary)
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

    func testTheStoreEditionUsesOnlyRecipesThatReplaceInPlace() throws {
        try write("gentle.recipe", "name = Gentle\nmode = fast\nquality = 88\n")
        try write("searched.recipe", "name = Searched\nmode = quality\ntarget = 72\n")
        try write("clean.recipe", "name = Clean\nmode = strip\n")
        try write("copy.recipe", "name = Copy\nmode = fast\nquality = 60\nsuffix = -c\n")
        try write("web.recipe", "name = Web\nmode = quality\nformat = avif\n")
        try write("thumb.recipe", "name = Thumb\nmode = fast\nmax-dimension = 64\nsuffix = -t\n")
        // `format = jpeg` said aloud is the same recipe as `format` left out,
        // and a PNG setting does not make a recipe write a copy.
        try write("plain.recipe", "name = Plain\nmode = fast\nformat = jpeg\nquality = 70\n")
        try write("flat.recipe", "name = Flat\nmode = fast\npng-quality = 40\n")

        let store = RecipeStore.read(directory, inPlaceOnly: true)
        XCTAssertEqual(store.choices.map(\.label), ["Clean", "Flat", "Gentle", "Plain", "Searched"])
        XCTAssertEqual(store.choices.first { $0.label == "Flat" }?.preset.pngMinQuality, 40)
        XCTAssertEqual(store.refused.count, 3)
        XCTAssertTrue(store.refused.allSatisfy { $0.contains("only the full edition") }, "\(store.refused)")
        XCTAssertEqual(Set(store.refused.map { String($0.prefix { $0 != " " }) }), ["copy.recipe", "web.recipe", "thumb.recipe"])

        let full = RecipeStore.read(directory, inPlaceOnly: false)
        XCTAssertEqual(full.choices.map(\.label), ["Clean", "Copy", "Flat", "Gentle", "Plain", "Searched", "Thumb", "Web"])
        XCTAssertTrue(full.refused.isEmpty)
    }

    func testTheStoreEditionsWindowListsTheInPlaceRecipesInItsFolder() async throws {
        try write("gentle.recipe", "name = Gentle\nmode = fast\nquality = 88\n")
        try write("copy.recipe", "name = Copy\nmode = fast\nquality = 60\nsuffix = -c\n")

        await RecipeStore.shared.reload(from: directory, inPlaceOnly: true)
        XCTAssertEqual(RecipeStore.shared.choices.map(\.label), ["Gentle"])
        XCTAssertEqual(RecipeStore.shared.refused.count, 1)
        XCTAssertTrue(RecipeStore.shared.refused.first?.hasPrefix("copy.recipe was not used: ") == true)

        await RecipeStore.shared.reload(from: directory, inPlaceOnly: false)
        XCTAssertEqual(RecipeStore.shared.choices.map(\.label), ["Copy", "Gentle"])
        XCTAssertTrue(RecipeStore.shared.refused.isEmpty)
    }

    func testEmailAndSocialAreOfferedOnlyOutsideTheStoreEdition() throws {
        // A file cannot bring either name into the store edition's picker.
        try write("email.recipe", "name = Email\nmode = fast\nquality = 80\n")
        try write("social.recipe", "name = Social\nmode = fast\nquality = 80\n")
        try write("gentle.recipe", "name = Gentle\nmode = fast\nquality = 88\n")

        let store = WindowChoice.builtIn(store: true) + RecipeStore.read(directory, inPlaceOnly: true).choices
        XCTAssertEqual(store.map(\.id), ["shrink", "quality", "strip", "recipe:gentle"])
        XCTAssertEqual(store.map(\.label), ["Shrink", "Quality", "Strip", "Gentle"])

        let full = WindowChoice.builtIn(store: false) + RecipeStore.read(directory, inPlaceOnly: false).choices
        XCTAssertEqual(full.map(\.id), ["shrink", "email", "social", "quality", "avif", "strip", "recipe:gentle"])
    }

    func testImportCopiesAValidRecipeAndReplacesAnEarlierOne() throws {
        let folder = directory.appendingPathComponent("Recipes", isDirectory: true)
        try write("gentle.recipe", "name = Gentle\nmode = fast\nquality = 88\n")
        let source = directory.appendingPathComponent("gentle.recipe")

        XCTAssertEqual(try RecipeStore.importRecipe(source, into: folder, inPlaceOnly: true), "gentle")
        XCTAssertEqual(RecipeStore.read(folder, inPlaceOnly: true).choices.map(\.preset.fixedQuality), [88])

        try write("gentle.recipe", "name = Gentle\nmode = fast\nquality = 61\n")
        try RecipeStore.importRecipe(source, into: folder, inPlaceOnly: true)
        XCTAssertEqual(RecipeStore.read(folder, inPlaceOnly: true).choices.map(\.preset.fixedQuality), [61])
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: folder.path), ["gentle.recipe"])

        // A copy, not a link to the file that was chosen.
        try FileManager.default.removeItem(at: source)
        XCTAssertEqual(RecipeStore.read(folder, inPlaceOnly: true).choices.count, 1)
    }

    func testImportRefusesWhatTheFolderWouldRefuseAndCopiesNothing() throws {
        let folder = directory.appendingPathComponent("Recipes", isDirectory: true)
        try write("broken.recipe", "name = Broken\nmode = fast\nmax-dimention = 9\n")
        try write("copy.recipe", "name = Copy\nmode = fast\nsuffix = -c\n")
        try write("email.recipe", "name = Mine\nmode = strip\n")
        try write("Not An Id.recipe", "name = Odd\nmode = strip\n")
        try write("notes.txt", "name = Notes\nmode = strip\n")
        try write("zbig.recipe", "name = Big\nmode = strip\n" + String(repeating: "#", count: 5000))

        let expected = [
            "broken.recipe": "max-dimention", "copy.recipe": "only the full edition", "email.recipe": "built-in",
            "Not An Id.recipe": "lower case", "notes.txt": ".recipe", "zbig.recipe": "4096",
        ]
        for (name, reason) in expected {
            XCTAssertThrowsError(
                try RecipeStore.importRecipe(directory.appendingPathComponent(name), into: folder, inPlaceOnly: true), name
            ) { error in
                let message = error.localizedDescription
                XCTAssertTrue(message.hasPrefix("\(name) was not imported: ") && message.contains(reason), message)
            }
        }
        XCTAssertFalse(FileManager.default.fileExists(atPath: folder.path), "a refused import left something behind")

        // The full edition takes the recipe that writes a copy.
        XCTAssertEqual(try RecipeStore.importRecipe(directory.appendingPathComponent("copy.recipe"), into: folder, inPlaceOnly: false), "copy")
    }

    func testARefusedImportLeavesAFolderThatIsThereAsItWas() throws {
        let folder = directory.appendingPathComponent("Recipes", isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let kept = Data("name = Gentle\nmode = fast\nquality = 88\n".utf8)
        try kept.write(to: folder.appendingPathComponent("gentle.recipe"))
        try Data("a note".utf8).write(to: folder.appendingPathComponent("notes.txt"))

        // One of the same name as a recipe already there, and one new name.
        try write("gentle.recipe", "name = Gentle\nmode = fast\nqualty = 61\n")
        try write("copy.recipe", "name = Copy\nmode = fast\nsuffix = -c\n")
        for name in ["gentle.recipe", "copy.recipe"] {
            XCTAssertThrowsError(
                try RecipeStore.importRecipe(directory.appendingPathComponent(name), into: folder, inPlaceOnly: true), name
            )
        }

        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: folder.path).sorted(), ["gentle.recipe", "notes.txt"])
        XCTAssertEqual(try Data(contentsOf: folder.appendingPathComponent("gentle.recipe")), kept)
        XCTAssertEqual(try Data(contentsOf: folder.appendingPathComponent("notes.txt")), Data("a note".utf8))
    }

    func testImportStopsAtThePickersLimit() throws {
        let folder = directory.appendingPathComponent("Recipes", isDirectory: true)
        for number in 1...25 {
            let name = String(format: "r%02d.recipe", number)
            try write(name, "name = Recipe \(number)\nmode = strip\n")
            let file = directory.appendingPathComponent(name)
            if number <= 24 {
                try RecipeStore.importRecipe(file, into: folder, inPlaceOnly: true)
            } else {
                XCTAssertThrowsError(try RecipeStore.importRecipe(file, into: folder, inPlaceOnly: true)) {
                    XCTAssertTrue($0.localizedDescription.contains("24"), $0.localizedDescription)
                }
            }
        }
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: folder.path).count, 24)
        // Replacing one already there is not a twenty-fifth.
        try RecipeStore.importRecipe(directory.appendingPathComponent("r03.recipe"), into: folder, inPlaceOnly: true)
    }

    func testRemoveDeletesOnlyTheNamedRecipe() throws {
        try write("gentle.recipe", "name = Gentle\nmode = fast\nquality = 88\n")
        try write("clean.recipe", "name = Clean\nmode = strip\n")
        try write("photo.jpg", "not a recipe")

        try RecipeStore.remove(id: "gentle", from: directory)
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: directory.path).sorted(), ["clean.recipe", "photo.jpg"])

        // A name that is not a recipe id reaches nothing.
        try RecipeStore.remove(id: "../clean", from: directory.appendingPathComponent("absent"))
        try RecipeStore.remove(id: "photo.jpg", from: directory)
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: directory.path).sorted(), ["clean.recipe", "photo.jpg"])
    }

    func testRemovingARecipeThatIsAlreadyGoneIsNotAnError() throws {
        try write("clean.recipe", "name = Clean\nmode = strip\n")

        XCTAssertNoThrow(try RecipeStore.remove(id: "gone", from: directory))
        XCTAssertNoThrow(try RecipeStore.remove(id: "gone", from: directory.appendingPathComponent("absent")))
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: directory.path), ["clean.recipe"])
    }

    func testARecipeThatCannotBeDeletedIsAnError() throws {
        try write("clean.recipe", "name = Clean\nmode = strip\n")
        // A folder that may not be written to: the file is there and stays.
        try FileManager.default.setAttributes([.posixPermissions: 0o555], ofItemAtPath: directory.path)
        defer { try? FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: directory.path) }

        XCTAssertThrowsError(try RecipeStore.remove(id: "clean", from: directory))
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: directory.path), ["clean.recipe"])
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
