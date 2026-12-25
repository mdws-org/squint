import Foundation

/// The person's own recipes: the `.recipe` files in Squint's Application
/// Support folder, read by the engine.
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
    func reload() async {
        // The store edition writes only in place and is sandboxed away from
        // the folder; recipes are the full edition's.
        guard !Edition.isStore, let folder = Self.folder else { return }
        let read = await Task.detached(priority: .userInitiated) { Self.read(folder) }.value
        (choices, refused) = read
    }

    /// The recipes in a folder and the files there that were refused.
    nonisolated static func read(_ folder: URL) -> (choices: [WindowChoice], refused: [String]) {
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
            let id = file.deletingPathExtension().lastPathComponent
            guard Engine.isRecipeID(id) else {
                refused.append("\(name) was not used: its name must be lower case letters, digits and hyphens, at most 32.")
                continue
            }
            guard !reserved.contains(id) else {
                refused.append("\(name) was not used: Squint has a built-in recipe of that name.")
                continue
            }
            // A plain file and nothing else: opening a pipe would wait for a
            // writer that never comes, and a link can point anywhere.
            let facts = try? file.resourceValues(forKeys: [.isRegularFileKey, .fileSizeKey])
            guard facts?.isRegularFile == true else {
                refused.append("\(name) was not used: it is not a plain file.")
                continue
            }
            // Refused by size before it is read, so that the read below is of
            // a small file whole and never of part of a large one.
            guard let size = facts?.fileSize, size <= 4096 else {
                refused.append("\(name) was not used: the file is over 4096 bytes.")
                continue
            }
            guard choices.count < limit else {
                refused.append("\(name) was not used: the picker lists \(limit) recipes.")
                continue
            }
            do {
                choices.append(.recipe(id: id, try Engine.recipe(try Data(contentsOf: file))))
            } catch {
                let reason = error.localizedDescription.replacingOccurrences(of: "\n", with: "; ")
                refused.append("\(name) was not used: \(reason)")
            }
        }
        return (choices, refused)
    }
}
