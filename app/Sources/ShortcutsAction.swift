import AppIntents
import Foundation
import UniformTypeIdentifiers

/// One file through one treatment, as bytes in and bytes out.
///
/// The Shortcuts action is handed copies and hands copies back, so nothing
/// here knows about a folder: no original is replaced and nothing is written
/// beside one. That is also why every treatment is offered in the App Store
/// edition, whose window leaves out the three that write a new file.
enum ShortcutTreatment {
    /// The result for one file, named for what it now is.
    struct Output {
        let data: Data
        let filename: String
    }

    /// Why a run stopped, in words Shortcuts can show.
    struct Refusal: LocalizedError, CustomLocalizedStringResourceConvertible {
        let message: String
        var errorDescription: String? { message }
        var localizedStringResource: LocalizedStringResource { "\(message)" }
    }

    /// The quality target for the two searched treatments: the command line's
    /// default. A recipe carries its own.
    static let target = 80.0

    /// The full edition's window list, offered in both editions.
    static let builtIn = WindowChoice.builtIn(store: false)

    /// Every treatment the action offers: the six built in, then the recipes
    /// in `folder` that the edition's window lists. The store edition's are
    /// the ones that replace a file in place.
    static func choices(recipesIn folder: URL? = RecipeStore.folder, store: Bool = Edition.isStore) -> [WindowChoice] {
        guard let folder else { return builtIn }
        return builtIn + RecipeStore.read(folder, inPlaceOnly: store).choices
    }

    /// The name a treatment goes by in Shortcuts: the Finder entry's, without
    /// the application's name in front, or the recipe's own.
    static func title(of choice: WindowChoice) -> String {
        switch choice {
        case .shrink: return "Shrink"
        case .email: return "Shrink for Email"
        case .social: return "Shrink for Social"
        case .quality: return "Shrink to a Quality Target"
        case .avif: return "Convert to AVIF"
        case .strip: return "Remove Location Data"
        default: return choice.label
        }
    }

    /// Apply `choice` to one file's bytes.
    ///
    /// A file that is already as small as it will go, or has nothing to
    /// remove, comes back as it arrived: that is what the window does with it,
    /// and a shortcut can carry on with the file. A conversion that would be
    /// larger than the original is refused, since the file handed back would
    /// not be the kind that was asked for. Everything else the engine refuses
    /// is refused here, with the file's name in front of the engine's reason.
    static func run(_ input: Data, filename: String, choice: WindowChoice) throws -> Output {
        let preset = choice.preset
        let name = filename as NSString
        do {
            let result = try preset.run(input, pathExtension: name.pathExtension, target: preset.target ?? target)
            let stem = name.deletingPathExtension + (preset.suffix ?? "")
            return Output(data: result.data, filename: stem + "." + result.outputExtension)
        } catch let failure as Engine.Failure where failure.isAlreadyOptimal {
            guard preset.format == .jpeg else {
                throw Refusal(
                    message: "\(filename): an \(preset.format.name) of this picture would be larger than the original, so none was made"
                )
            }
            return Output(data: input, filename: filename)
        } catch let failure as Engine.Failure {
            throw Refusal(message: "\(filename): \(failure.message)")
        }
    }
}

/// A treatment as Shortcuts lists it.
struct TreatmentEntity: AppEntity {
    static var typeDisplayRepresentation: TypeDisplayRepresentation = "Treatment"
    static var defaultQuery = TreatmentQuery()

    /// `WindowChoice.id`: a built-in's own name, or `recipe:` and the file's.
    let id: String
    let title: String

    init(_ choice: WindowChoice) {
        id = choice.id
        title = ShortcutTreatment.title(of: choice)
    }

    var displayRepresentation: DisplayRepresentation { DisplayRepresentation(title: "\(title)") }
}

/// Read from the recipes folder each time Shortcuts asks, so a recipe saved
/// in an editor is in the list the next time it is opened.
struct TreatmentQuery: EntityQuery {
    func entities(for identifiers: [String]) async throws -> [TreatmentEntity] {
        ShortcutTreatment.choices().filter { identifiers.contains($0.id) }.map(TreatmentEntity.init)
    }

    func suggestedEntities() async throws -> [TreatmentEntity] {
        ShortcutTreatment.choices().map(TreatmentEntity.init)
    }
}

struct ShrinkImagesIntent: AppIntent {
    static var title: LocalizedStringResource = "Shrink Images"
    static var description = IntentDescription(
        "Shrinks pictures and PDFs, converts pictures to AVIF, or removes location and camera data, and passes the results on. The files it is given are not changed.",
        searchKeywords: ["compress", "optimize", "strip", "location", "metadata", "EXIF", "AVIF", "PDF"]
    )
    static var openAppWhenRun = false

    @Parameter(title: "Files", supportedTypeIdentifiers: ["public.image", "com.adobe.pdf"])
    var files: [IntentFile]

    @Parameter(title: "Treatment")
    var treatment: TreatmentEntity

    static var parameterSummary: some ParameterSummary {
        Summary("Apply \(\.$treatment) to \(\.$files)")
    }

    /// One file at a time. A quality search on a 12 megapixel picture peaks
    /// near 3 GB, and Shortcuts gives no way to learn what else is running.
    func perform() async throws -> some IntentResult & ReturnsValue<[IntentFile]> {
        // Looked up again by id, so a recipe edited since the shortcut was
        // saved runs as the file now reads, and one that was deleted is said
        // to be gone.
        guard let choice = ShortcutTreatment.choices().first(where: { $0.id == treatment.id }) else {
            throw ShortcutTreatment.Refusal(
                message: "The recipe \u{201C}\(treatment.title)\u{201D} is no longer in Squint\u{2019}s Recipes folder."
            )
        }
        var results: [IntentFile] = []
        for file in files {
            let output = try ShortcutTreatment.run(file.data, filename: file.filename, choice: choice)
            results.append(IntentFile(
                data: output.data,
                filename: output.filename,
                type: UTType(filenameExtension: (output.filename as NSString).pathExtension)
            ))
        }
        return .result(value: results)
    }
}

/// Lists the action in Shortcuts and Spotlight without any setup.
struct SquintShortcuts: AppShortcutsProvider {
    static var appShortcuts: [AppShortcut] {
        AppShortcut(
            intent: ShrinkImagesIntent(),
            phrases: ["Shrink images with \(.applicationName)"],
            shortTitle: "Shrink Images",
            systemImageName: "arrow.down.right.and.arrow.up.left"
        )
    }
}
