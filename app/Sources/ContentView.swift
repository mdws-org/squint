import SwiftUI
import UniformTypeIdentifiers

struct ContentView: View {
    @StateObject private var queue = JobQueue.shared
    @StateObject private var recipes = RecipeStore.shared
    @State private var isTargeted = false
    /// The name of a selected recipe whose file has gone, until the next read.
    @State private var missingRecipe: String?

    var body: some View {
        VStack(spacing: 0) {
            controls
            if !recipes.refused.isEmpty || missingRecipe != nil {
                refusedRecipes
            }
            Divider()
            if queue.jobs.isEmpty {
                dropPrompt
            } else {
                list
            }
            if Edition.isStore {
                Divider()
                fullEditionNote
            }
        }
        .frame(minWidth: 640, minHeight: 320)
        .onDrop(of: [.fileURL], isTargeted: $isTargeted) { providers in
            load(providers)
            return true
        }
        .background(isTargeted ? Color.accentColor.opacity(0.08) : Color.clear)
        .onAppear(perform: reloadRecipes)
        .onReceive(NotificationCenter.default.publisher(for: NSApplication.didBecomeActiveNotification)) { _ in
            reloadRecipes()
        }
        // A reload that a run held off happens when the run ends.
        .onChange(of: queue.isRunning) { _, running in
            if !running { reloadRecipes() }
        }
    }

    /// Read the recipes folder again. A selected recipe whose file was edited
    /// stays selected with what the file now says. One whose file has gone, or
    /// is no longer valid, gives way to Shrink, and the window says so:
    /// Shrink replaces originals, and the recipe may not have.
    private func reloadRecipes() {
        guard !queue.isRunning else { return }
        Task {
            await recipes.reload()
            missingRecipe = nil
            guard !queue.isRunning, let id = queue.choice.recipeID, !recipes.choices.contains(queue.choice) else {
                return
            }
            if let edited = recipes.choices.first(where: { $0.recipeID == id }) {
                queue.choice = edited
            } else {
                missingRecipe = queue.choice.label
                queue.choice = .shrink
            }
        }
    }

    /// The built-in treatments side by side, as they have always been. With
    /// recipes there are too many to sit in a row, so they go in a menu, the
    /// built-in ones first.
    @ViewBuilder
    private var picker: some View {
        if recipes.choices.isEmpty {
            Picker("", selection: $queue.choice) {
                ForEach(WindowChoice.builtIn) { choice in
                    Text(choice.label).tag(choice)
                }
            }
            .pickerStyle(.segmented)
            .frame(width: Edition.isStore ? 240 : 400)
        } else {
            Picker("", selection: $queue.choice) {
                ForEach(WindowChoice.builtIn) { choice in
                    Text(choice.label).tag(choice)
                }
                Divider()
                ForEach(recipes.choices) { choice in
                    Text(choice.label).tag(choice)
                }
            }
            .pickerStyle(.menu)
            .labelsHidden()
            .frame(width: 240, alignment: .leading)
        }
    }

    private var refusedRecipes: some View {
        VStack(alignment: .leading, spacing: 2) {
            if let missingRecipe {
                Text("The recipe \(missingRecipe) can no longer be used, so the picker is back on Shrink, which replaces originals.")
            }
            // A few lines, so that a folder of broken files cannot push the
            // window's contents out of it.
            ForEach(recipes.refused.prefix(4), id: \.self) { line in
                Text(line).lineLimit(2)
            }
            if recipes.refused.count > 4 {
                Text("and \(recipes.refused.count - 4) more recipe files were not used.")
            }
        }
        .font(.callout)
        .foregroundStyle(.secondary)
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(.horizontal, 12)
        .padding(.bottom, 8)
    }

    private var controls: some View {
        HStack(spacing: 12) {
            picker
                .disabled(queue.isRunning)

            if queue.choice.usesTarget {
                Text("target \(Int(queue.target))")
                    .foregroundStyle(.secondary)
                    .monospacedDigit()
                Slider(value: $queue.target, in: 60...90, step: 1)
                    .frame(width: 120)
                    .disabled(queue.isRunning)
            }

            Spacer()

            if !queue.jobs.isEmpty {
                Button("Clear", action: queue.clear)
                    .disabled(queue.isRunning)
            }
        }
        .padding(12)
    }

    private var dropPrompt: some View {
        VStack(spacing: 6) {
            Text("Drop images here")
                .font(.title3)
            Text(queue.choice.summary)
                .font(.callout)
                .foregroundStyle(.secondary)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }

    private var list: some View {
        List(queue.jobs) { job in
            JobRow(job: job)
        }
        .listStyle(.inset)
    }

    /// The store edition says once, at the foot of the window, what it leaves
    /// to the other edition.
    private var fullEditionNote: some View {
        HStack(spacing: 4) {
            Text("Email and social copies, AVIF, lossy PNG and recipes that write a copy are in the free full edition:")
            Link("github.com/mdws-org/squint", destination: Edition.fullEditionURL)
        }
        .font(.callout)
        .foregroundStyle(.secondary)
        .padding(.vertical, 8)
    }

    private func load(_ providers: [NSItemProvider]) {
        for provider in providers {
            _ = provider.loadObject(ofClass: URL.self) { url, _ in
                guard let url else { return }
                Task { @MainActor in queue.add([url], preset: queue.choice.preset) }
            }
        }
    }
}

/// One row, observing its own job.
///
/// The queue publishes its array of jobs, so the list redraws when a job is
/// added or cleared. A job's state is published by the job itself, and a row
/// that reads it through a plain reference is not told when it changes: the
/// row would show "working" until something else made the list redraw, such
/// as the next file being added. Observing the job here is what makes a row
/// move to its result the moment the work finishes.
private struct JobRow: View {
    @ObservedObject var job: Job

    var body: some View {
        HStack {
            VStack(alignment: .leading, spacing: 2) {
                Text(job.name)
                Text(job.detail)
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            Spacer()
            if job.state == .working {
                ProgressView().controlSize(.small)
            }
        }
        .padding(.vertical, 2)
    }
}
