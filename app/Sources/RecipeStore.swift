import Foundation

/// The person's own recipes: the `.recipe` files in Squint's Application
/// Support folder, read by the engine.
///
/// The store edition's folder is the same path inside its sandbox container.
/// The sandbox grants the file it was handed and not the folder around it, so
/// that edition uses only the recipes that replace a file in place: no
/// `suffix`, and `format` left out or `jpeg`. `jpeg` is the format's default
/// and means every file stays the kind it was, a PNG a PNG and a PDF a PDF,
/// so a recipe with `png-quality` is one of them.
///
/// Read again each time the application comes forward, so that a file saved in
/// an editor is in the picker by the time the window is looked at.
@MainActor
final class RecipeStore: ObservableObject {
    static let shared = RecipeStore()

    /// Valid recipes, in the order of their file names.
    @Published private(set) var choices: [WindowChoice] = []
    /// Files that were not used, each with the reason, for the window to say.
    @Published private(set) var refused: [String] = []

    /// Ids a file may not take, because a built-in recipe has them.
    private nonisolated static let reserved: Set<String> = ["email", "social"]
    /// The most recipes the picker lists.
    private nonisolated static let limit = 24
    /// The most files looked at, so that a folder of thousands costs no more
    /// than a folder of this many.
    private nonisolated static let examined = 64

    /// `~/Library/Application Support/Squint/Recipes`, the folder
    /// `squint --recipe <id>` reads.
    nonisolated static var folder: URL? {
        FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first?
            .appendingPathComponent("Squint", isDirectory: true)
            .appendingPathComponent("Recipes", isDirectory: true)
    }

    private init() {}

    /// Read the folder again, off the main thread: a folder on a slow volume
    /// must not hold the window.
    ///
    /// The folder and the edition's rule are parameters so that the store
    /// edition's reading can be run from the full edition's tests.
    func reload(from folder: URL? = RecipeStore.folder, inPlaceOnly: Bool = Edition.isStore) async {
        guard let folder else { return }
        let read = await Task.detached(priority: .userInitiated) {
            Self.read(folder, inPlaceOnly: inPlaceOnly)
        }.value
        (choices, refused) = read
    }

    /// A recipe this edition can use, or why the file is not one.
    private enum Checked {
        case recipe(id: String, Engine.Recipe)
        case refused(String)
    }

    /// Every test a recipe file must pass, applied by `read` and
    /// `importRecipe` alike. The reason reads after "name was not used: " or
    /// "name was not imported: ".
    private nonisolated static func check(_ file: URL, inPlaceOnly: Bool) -> Checked {
        let id = file.deletingPathExtension().lastPathComponent
        guard file.pathExtension == "recipe" else {
            return .refused("its name must end in .recipe.")
        }
        guard Engine.isRecipeID(id) else {
            return .refused("its name must be lower case letters, digits and hyphens, at most 32.")
        }
        guard !reserved.contains(id) else {
            return .refused("Squint has a built-in recipe of that name.")
        }
        // A plain file and nothing else: opening a pipe would wait for a
        // writer that never comes, and a link can point anywhere.
        let facts = try? file.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey])
        guard facts?.isRegularFile == true else {
            return .refused("it is not a plain file.")
        }
        // Refused by size before it is read, so that the read below is of
        // a small file whole and never of part of a large one.
        guard let size = facts?.fileSize, size <= 4096 else {
            return .refused("the file is over 4096 bytes.")
        }
        do {
            let recipe = try Engine.recipe(try Data(contentsOf: file))
            guard !inPlaceOnly || Preset(recipe: recipe).writesInPlace else {
                return .refused("it writes a copy beside the original, which only the full edition does.")
            }
            return .recipe(id: id, recipe)
        } catch {
            return .refused(error.localizedDescription.replacingOccurrences(of: "\n", with: "; "))
        }
    }

    /// Why a file was not imported.
    struct ImportRefusal: LocalizedError, Equatable {
        let message: String
        var errorDescription: String? { message }
    }

    /// Copy a recipe file into the folder, after the checks the folder's own
    /// files get, and return its id. A file that fails one is not copied.
    /// A recipe of the same name already there is replaced: importing an
    /// edited file is how the store edition's copy is brought up to date.
    @discardableResult
    nonisolated static func importRecipe(
        _ file: URL, into folder: URL, inPlaceOnly: Bool = Edition.isStore
    ) throws -> String {
        let name = file.lastPathComponent
        switch check(file, inPlaceOnly: inPlaceOnly) {
        case .refused(let reason):
            throw ImportRefusal(message: "\(name) was not imported: \(reason)")
        case .recipe(let id, _):
            let manager = FileManager.default
            try manager.createDirectory(at: folder, withIntermediateDirectories: true)
            let existing = (try? manager.contentsOfDirectory(at: folder, includingPropertiesForKeys: nil)) ?? []
            let others = existing.filter { $0.pathExtension == "recipe" && $0.lastPathComponent != name }
            guard others.count < limit else {
                throw ImportRefusal(message: "\(name) was not imported: the picker lists \(limit) recipes.")
            }
            // Read whole and written whole, so the folder never holds half a
            // recipe and never a link to the file that was chosen.
            try Data(contentsOf: file).write(to: folder.appendingPathComponent(name), options: .atomic)
            return id
        }
    }

    /// Remove a recipe's file from the folder. Only a name that is a recipe
    /// id is acted on, so nothing outside the folder can be named.
    ///
    /// Having nothing to remove is not an error: the menu lists what the
    /// folder held when it was last read, and a recipe deleted in Finder
    /// since then is already as gone as was asked. A file that is there and
    /// cannot be deleted is an error.
    nonisolated static func remove(id: String, from folder: URL) throws {
        guard isRecipeIDForRemoval(id) else { return }
        do {
            try FileManager.default.removeItem(at: folder.appendingPathComponent(id + ".recipe"))
        } catch CocoaError.fileNoSuchFile {
            return
        }
    }

    private nonisolated static func isRecipeIDForRemoval(_ id: String) -> Bool {
        Engine.isRecipeID(id) && !reserved.contains(id)
    }

    /// The recipes in a folder and the files there that were refused.
    nonisolated static func read(
        _ folder: URL, inPlaceOnly: Bool = Edition.isStore
    ) -> (choices: [WindowChoice], refused: [String]) {
        let files = (try? FileManager.default.contentsOfDirectory(at: folder, includingPropertiesForKeys: nil)) ?? []
        var choices: [WindowChoice] = []
        var refused: [String] = []
        let recipes = files
            .filter { $0.pathExtension == "recipe" }
            .sorted { $0.lastPathComponent < $1.lastPathComponent }
        if recipes.count > examined {
            refused.append("Only the first \(examined) recipe files were read.")
        }
        for file in recipes.prefix(examined) {
            let name = file.lastPathComponent
            switch check(file, inPlaceOnly: inPlaceOnly) {
            case .refused(let reason):
                refused.append("\(name) was not used: \(reason)")
            case .recipe(let id, let recipe):
                guard choices.count < limit else {
                    refused.append("\(name) was not used: the picker lists \(limit) recipes.")
                    continue
                }
                choices.append(.recipe(id: id, recipe))
            }
        }
        return (choices, refused)
    }
}
