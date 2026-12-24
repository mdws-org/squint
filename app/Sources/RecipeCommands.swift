import AppKit
import SwiftUI
import UniformTypeIdentifiers

/// The Recipes menu: bring a recipe file into Squint's folder, show the
/// folder, and remove a recipe.
///
/// The store edition needs it, because its folder is inside the sandbox
/// container where nobody would look for it. The full edition has it too, so
/// that the two are used the same way.
struct RecipeCommands: Commands {
    @ObservedObject private var recipes = RecipeStore.shared
    @ObservedObject private var queue = JobQueue.shared

    var body: some Commands {
        CommandMenu("Recipes") {
            Button("Import Recipe…", action: importRecipes)
                .disabled(queue.isRunning)
            Button("Show Recipes Folder", action: showFolder)
            Divider()
            Menu("Remove Recipe") {
                ForEach(recipes.choices) { choice in
                    Button(choice.label) { remove(choice) }
                }
            }
            .disabled(recipes.choices.isEmpty || queue.isRunning)
        }
    }

    private func importRecipes() {
        guard let folder = RecipeStore.folder else { return }
        let panel = NSOpenPanel()
        panel.allowsMultipleSelection = true
        panel.canChooseDirectories = false
        panel.allowedContentTypes = [UTType(filenameExtension: "recipe") ?? .data, .plainText]
        panel.message = "Choose recipe files to copy into Squint."
        panel.prompt = "Import"
        guard panel.runModal() == .OK else { return }
        var refusals: [String] = []
        for file in panel.urls {
            do {
                try RecipeStore.importRecipe(file, into: folder)
            } catch {
                refusals.append(error.localizedDescription)
            }
        }
        Task { await recipes.reload() }
        if !refusals.isEmpty {
            report(refusals.joined(separator: "\n\n"))
        }
    }

    private func showFolder() {
        guard let folder = RecipeStore.folder else { return }
        do {
            try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
            NSWorkspace.shared.activateFileViewerSelecting([folder])
        } catch {
            report(error.localizedDescription)
        }
    }

    private func remove(_ choice: WindowChoice) {
        guard let id = choice.recipeID, let folder = RecipeStore.folder else { return }
        do {
            try RecipeStore.remove(id: id, from: folder)
        } catch {
            report(error.localizedDescription)
        }
        Task { await recipes.reload() }
    }

    private func report(_ text: String) {
        let alert = NSAlert()
        alert.messageText = "Recipes"
        alert.informativeText = text
        alert.runModal()
    }
}
