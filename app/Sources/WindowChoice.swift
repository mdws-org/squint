import Foundation

/// What a drop onto the window does: the six treatments the Finder entries
/// offer, and after them the person's own recipes.
///
/// The window has to reach everything the right-click menu reaches. A photo in
/// a folder Finder does not offer the Services entries for, or one the person
/// would rather drag than right-click, otherwise has no route to the email or
/// social copy at all. A recipe has no Finder entry, so the window is the only
/// place the application offers one.
struct WindowChoice: Identifiable, Hashable {
    /// The treatments the application has always had.
    enum BuiltIn: String, CaseIterable {
        case shrink, email, social, quality, avif, strip
    }

    private enum Kind: Hashable {
        case builtIn(BuiltIn)
        /// A recipe file, by the id its name gives it.
        case recipe(id: String, Engine.Recipe)
    }

    private let kind: Kind

    static let shrink = WindowChoice(kind: .builtIn(.shrink))
    static let email = WindowChoice(kind: .builtIn(.email))
    static let social = WindowChoice(kind: .builtIn(.social))
    static let quality = WindowChoice(kind: .builtIn(.quality))
    static let avif = WindowChoice(kind: .builtIn(.avif))
    static let strip = WindowChoice(kind: .builtIn(.strip))

    static func recipe(id: String, _ recipe: Engine.Recipe) -> WindowChoice {
        WindowChoice(kind: .recipe(id: id, recipe))
    }

    /// Built-in treatments and recipes cannot collide: a recipe's id is
    /// prefixed with a character no built-in's has.
    var id: String {
        switch kind {
        case .builtIn(let builtIn): return builtIn.rawValue
        case .recipe(let id, _): return "recipe:" + id
        }
    }

    /// The file a recipe came from, without `.recipe`. Nil for a built-in.
    var recipeID: String? {
        if case .recipe(let id, _) = kind { return id }
        return nil
    }

    var isRecipe: Bool {
        if case .recipe = kind { return true }
        return false
    }

    /// This edition's built-in treatments. The store edition writes only in
    /// place, so the three that write a new file are absent.
    static var builtIn: [WindowChoice] { builtIn(store: Edition.isStore) }

    /// The window's built-in treatments in the store edition or the full one.
    static func builtIn(store: Bool) -> [WindowChoice] {
        store ? [.shrink, .quality, .strip] : BuiltIn.allCases.map { WindowChoice(kind: .builtIn($0)) }
    }

    /// Short enough to sit side by side in the window's picker.
    var label: String {
        switch kind {
        case .builtIn(.shrink): return "Shrink"
        case .builtIn(.email): return "Email"
        case .builtIn(.social): return "Social"
        case .builtIn(.quality): return "Quality"
        case .builtIn(.avif): return "AVIF"
        case .builtIn(.strip): return "Strip"
        case .recipe(_, let recipe): return recipe.name
        }
    }

    var preset: Preset {
        switch kind {
        case .builtIn(.shrink): return .plain(.fast)
        case .builtIn(.email): return .email
        case .builtIn(.social): return .social
        case .builtIn(.quality): return .plain(.quality)
        case .builtIn(.avif): return .avif
        case .builtIn(.strip): return .plain(.strip)
        case .recipe(_, let recipe): return Preset(recipe: recipe)
        }
    }

    /// Whether the window's quality target applies. AVIF is searched to it as
    /// the Quality entry is; a recipe carries its own.
    var usesTarget: Bool { self == .quality || self == .avif }

    /// One line under the drop prompt, saying what happens to a dropped file.
    var summary: String {
        switch kind {
        case .builtIn(.shrink): return "JPEG, PNG and PDF, replaced in place."
        case .builtIn(.email): return "Writes name-email.jpg at 2048 pixels beside the original."
        case .builtIn(.social): return "Writes name-social.jpg at 1440 pixels beside the original."
        case .builtIn(.quality): return "JPEG, PNG and PDF, the smallest file that meets the target, replaced in place."
        case .builtIn(.avif): return "Writes name.avif beside the original, searched to the target."
        case .builtIn(.strip): return "Removes location, camera and date. Pixels are untouched."
        case .recipe(_, let recipe): return recipe.summary ?? Self.describe(recipe)
        }
    }

    /// What a recipe without a summary of its own does, from its settings.
    private static func describe(_ recipe: Engine.Recipe) -> String {
        if recipe.mode == .strip { return "Removes location, camera and date. Pixels are untouched." }
        let size = recipe.maxDimension.map { " at \($0) pixels" } ?? ""
        let how = recipe.mode == .quality ? "searched to target \(recipe.target.formatted())" : "at quality \(Int(recipe.quality))"
        if recipe.format == .avif {
            return "Writes name\(recipe.suffix ?? "").avif\(size) beside the original, \(how)."
        }
        if let suffix = recipe.suffix {
            return "Writes name\(suffix)\(size) beside the original, \(how)."
        }
        return "JPEG, PNG and PDF, \(how), replaced in place."
    }
}
