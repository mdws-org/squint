import Foundation
import UniformTypeIdentifiers

/// A named destination: everything the engine needs to know, decided in advance.
///
/// The Finder menu offers destinations, not settings. Whatever a destination
/// needs — a mode, a size cap, whether the original survives — belongs in here,
/// so that nothing is decided at the moment of use.
struct Preset {
    let mode: Engine.Mode
    /// Long-edge cap in pixels, or nil for the picture's own size.
    let maxDimension: Int32?
    /// Appended to the filename when the result is written beside the original
    /// rather than over it. A preset that resizes writes beside: the cap throws
    /// resolution away, and a photograph kept as documentation should not lose
    /// it because a copy was being made for an email.
    let suffix: String?
    /// What the engine writes. Anything but `jpeg` is a conversion, and a
    /// conversion is written beside the original: the result is a different
    /// kind of file, and the original stays what it was.
    let format: Engine.Format
    /// The quality a Fast encode is made at.
    var fixedQuality: Float = 75
    /// The colour floor for a PNG, or -1 for lossless.
    var pngMinQuality: Int32 = 70
    /// The target a recipe names. Nil for the treatments that take theirs from
    /// the window's slider.
    var target: Double?

    /// True when the result replaces the original. A preset that resizes or
    /// converts never does; the three plain modes always do.
    var writesInPlace: Bool { suffix == nil && format == .jpeg }

    /// The three plain modes, replacing in place as they always have.
    static func plain(_ mode: Engine.Mode) -> Preset {
        Preset(mode: mode, maxDimension: nil, suffix: nil, format: .jpeg)
    }

    /// Convert to AVIF: the picture at its own size, searched to the quality
    /// target as the Quality entry is, and written beside the original as
    /// `name.avif`.
    ///
    /// No cap, because AVIF is chosen for bytes rather than for a smaller
    /// picture: it is the format for a web page or an archive that wants the
    /// whole photograph in a fraction of the space. The search is the one the
    /// application exists for; a fixed quality would hand back a number nobody
    /// chose.
    static let avif = Preset(mode: .quality, maxDimension: nil, suffix: nil, format: .avif)

    /// Shrink for email: 2048 pixels on the long edge, written beside the
    /// original as `name-email.jpg`.
    ///
    /// Measured on a 4032x3024 photograph: 129 KB, so about thirty photographs
    /// fit under any provider's attachment limit, and the picture stays sharp
    /// on every phone and laptop it will be seen on. 2048 rather than smaller
    /// because a client zooms into exactly the detail a job photograph is sent
    /// to show.
    ///
    /// The numbers are the engine's built-in `email` recipe, the same one
    /// `squint --recipe email` uses; the literal is what that file says, kept
    /// for the case that cannot happen of the engine not having it.
    static let email = Engine.builtInRecipe(SQUINT_RECIPE_EMAIL).map(Preset.init(recipe:))
        ?? Preset(mode: .fast, maxDimension: 2048, suffix: "-email", format: .jpeg)

    /// Shrink for social: 1440 pixels on the long edge, written beside the
    /// original as `name-social.jpg`.
    ///
    /// Smaller than the email copy because the destinations are different.
    /// Instagram shows a feed picture 1080 pixels wide, so 1440 is never
    /// upscaled there; X displays up to 4096 but recompresses whatever it is
    /// given; and a Nostr client recompresses nothing at all, so the file that
    /// is posted is the file everyone downloads. Measured on a 5712x4284
    /// photograph: 331 KB, about half the email copy.
    ///
    /// Re-encoding is what removes the location: a job-site photograph carries
    /// the client's address in its EXIF, and every mode but Strip drops all of
    /// it and keeps only the colour profile.
    ///
    /// The engine's built-in `social` recipe, as `email` is.
    static let social = Engine.builtInRecipe(SQUINT_RECIPE_SOCIAL).map(Preset.init(recipe:))
        ?? Preset(mode: .fast, maxDimension: 1440, suffix: "-social", format: .jpeg)

    /// The engine's result for one file's bytes under this preset.
    ///
    /// The one place a preset becomes an engine call, so the queue and the
    /// Shortcuts action cannot come to treat the same file differently.
    /// Strip is told the file's type, as macOS gives it for the extension, so
    /// a camera raw can be checked to still open once stripped.
    func run(_ input: Data, pathExtension: String, target: Double) throws -> Engine.Result {
        if mode == .strip {
            return try Engine.strip(input, typeHint: UTType(filenameExtension: pathExtension)?.identifier)
        }
        return try Engine.optimize(
            input,
            mode: mode,
            format: format,
            target: target,
            fixedQuality: fixedQuality,
            pngMinQuality: pngMinQuality,
            maxDimension: maxDimension
        )
    }

    /// Where this preset's output goes for a given input.
    ///
    /// The extension names what the engine wrote, not what the input was
    /// called. A JPEG that arrived as `IMG_1234.heic` (Dropbox's camera upload
    /// does exactly this) comes out as `IMG_1234-email.jpg`, a HEIC comes out
    /// as a `.jpg` because that is what it became, and a conversion to AVIF
    /// comes out as `IMG_1234.avif` with no suffix, since the extension alone
    /// already tells it apart from the original.
    func destination(for url: URL, outputExtension: String) -> URL {
        if writesInPlace { return url }
        let stem = url.deletingPathExtension().lastPathComponent
        return url
            .deletingLastPathComponent()
            .appendingPathComponent(stem + (suffix ?? ""))
            .appendingPathExtension(outputExtension)
    }
}

// In an extension so that the memberwise initializer the built-in presets
// use is still synthesized.
extension Preset {
    /// What a recipe file asks for.
    init(recipe: Engine.Recipe) {
        self.init(
            mode: recipe.mode,
            maxDimension: recipe.maxDimension,
            suffix: recipe.suffix,
            format: recipe.format,
            fixedQuality: recipe.quality,
            pngMinQuality: recipe.pngQuality,
            // Only a searched recipe has a target. One left out of the file is
            // the format's default, not the slider's position: a recipe is
            // decided in advance.
            target: recipe.mode == .quality ? recipe.target : nil
        )
    }
}
