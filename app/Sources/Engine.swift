import Foundation

/// Swift face of the Rust engine.
///
/// Every buffer the engine returns is owned by Rust. This type is the only place
/// that knows it, and it always hands the buffer back.
enum Engine {
    enum Mode: Int32 {
        /// Encode once at a fixed quality, evaluate no metric.
        case fast = 0
        /// Search for the smallest file meeting a perceptual target.
        case quality = 1
        /// Remove metadata without touching the pixels.
        case strip = 2
    }

    /// What became of a high dynamic range photograph's gain map.
    enum Hdr: Int32 {
        case absent = 0
        case preserved = 1
        case dropped = 2
    }

    /// What the engine is asked to write.
    ///
    /// `jpeg` is the plain case: a JPEG or PNG is re-encoded as itself, a PDF
    /// is rewritten as a PDF, and anything else becomes a JPEG. Naming `avif`
    /// is a conversion of whatever arrived, and the result is a different kind
    /// of file that goes beside the original.
    enum Format: Int32 {
        case jpeg = 0
        case avif = 1

        /// How the format is named to a person.
        var name: String {
            switch self {
            case .jpeg: return "JPEG"
            case .avif: return "AVIF"
            }
        }
    }

    struct Result {
        let data: Data
        /// Absent in fast mode, and for images too small to judge.
        let score: Double?
        let hdr: Hdr
        /// True when the colour count was reduced, which PNG does by default.
        let quantized: Bool
        let originalBytes: Int
        /// True when the output is a different kind of file from the input: a
        /// JPEG made from a HEIC, or an AVIF made from anything. Such a result
        /// must never land on the source.
        let converted: Bool
        /// Files attached inside a PDF. The engine reads none of them, so a
        /// Strip cannot vouch for what they carry.
        let attachments: Int
        /// JavaScript actions removed from a PDF.
        let scripts: Int
        /// Quality was asked for, but the picture was too large to search and
        /// was encoded once at the fixed quality.
        let qualityFallback: Bool

        var ratio: Double { Double(data.count) / Double(originalBytes) }

        /// The extension the bytes actually are, read from their magic rather
        /// than from what was asked for. AVIF is the only ISOBMFF file the
        /// engine writes, so a `ftyp` box at offset 4 is enough to name it.
        var outputExtension: String {
            if data.starts(with: [0x89, 0x50, 0x4E, 0x47]) { return "png" }
            if data.starts(with: Array("%PDF".utf8)) { return "pdf" }
            if data.count >= 12, data[4..<8].elementsEqual("ftyp".utf8) { return "avif" }
            return "jpg"
        }
    }

    struct Failure: LocalizedError {
        let code: Int32
        let message: String
        var errorDescription: String? { message }

        /// True when the file is simply already optimal, which is an outcome
        /// rather than a fault and should not be presented as an error.
        var isAlreadyOptimal: Bool { code == SQUINT_ERR_NO_SMALLER }
    }

    static func optimize(
        _ input: Data,
        mode: Mode,
        format: Format = .jpeg,
        target: Double = 80,
        fixedQuality: Float = 75,
        pngMinQuality: Int32 = 70,
        maxDimension: Int32? = nil
    ) throws -> Result {
        let result = input.withUnsafeBytes { raw -> SquintResult in
            let base = raw.bindMemory(to: UInt8.self).baseAddress
            return squint_optimize_as(
                base, input.count, format.rawValue, mode.rawValue, target, fixedQuality,
                pngMinQuality, maxDimension ?? 0
            )
        }
        return try take(result)
    }

    /// Strip, naming the file's type as macOS gives it for the extension, so a
    /// camera raw that would no longer open once stripped is refused.
    /// A recipe as the engine read it (docs/recipes.md). The engine is the only
    /// reader of the format, so the application and the command line cannot
    /// come to disagree about what a file means.
    struct Recipe: Hashable {
        let name: String
        let mode: Mode
        let format: Format
        let maxDimension: Int32?
        let suffix: String?
        let target: Double
        let quality: Float
        let pngQuality: Int32
        let summary: String?

        fileprivate init?(_ raw: SquintRecipe) {
            guard let mode = Mode(rawValue: raw.mode), let format = Format(rawValue: raw.format) else {
                return nil
            }
            self.name = Engine.text(raw.name)
            self.mode = mode
            self.format = format
            self.maxDimension = raw.max_dimension > 0 ? raw.max_dimension : nil
            let suffix = Engine.text(raw.suffix)
            self.suffix = suffix.isEmpty ? nil : suffix
            self.target = raw.target
            self.quality = Float(raw.quality)
            self.pngQuality = raw.png_quality
            let summary = Engine.text(raw.summary)
            self.summary = summary.isEmpty ? nil : summary
        }
    }

    /// Why a recipe file was not used: every problem in it, one to a line.
    struct RecipeProblems: LocalizedError {
        let message: String
        var errorDescription: String? { message }
    }

    /// A zero-ended C field as a string.
    private static func text<T>(_ field: T) -> String {
        withUnsafeBytes(of: field) { String(decoding: $0.prefix { $0 != 0 }, as: UTF8.self) }
    }

    static func recipe(_ file: Data) throws -> Recipe {
        var raw = SquintRecipe()
        var message = [CChar](repeating: 0, count: 2048)
        let problems = file.withUnsafeBytes { bytes -> Int32 in
            squint_recipe_parse(
                bytes.bindMemory(to: UInt8.self).baseAddress, file.count, &raw, &message, message.count
            )
        }
        guard problems == 0, let recipe = Recipe(raw) else {
            throw RecipeProblems(message: String(cString: message))
        }
        return recipe
    }

    /// One of the recipes compiled into the engine, by a `SQUINT_RECIPE_` value.
    static func builtInRecipe(_ which: Int32) -> Recipe? {
        var raw = SquintRecipe()
        return squint_recipe_built_in(which, &raw) == 0 ? Recipe(raw) : nil
    }

    static func isRecipeID(_ id: String) -> Bool {
        id.withCString { squint_recipe_valid_id($0) == 1 }
    }

    static func strip(_ input: Data, typeHint: String?) throws -> Result {
        let result = input.withUnsafeBytes { raw -> SquintResult in
            let base = raw.bindMemory(to: UInt8.self).baseAddress
            if let typeHint {
                return typeHint.withCString { squint_strip_typed(base, input.count, $0) }
            }
            return squint_strip_typed(base, input.count, nil)
        }
        return try take(result)
    }

    /// The engine's result as Swift values, handing its buffer back.
    private static func take(_ result: SquintResult) throws -> Result {
        defer { squint_result_free(result) }

        guard result.error == SQUINT_OK, let bytes = result.data else {
            let message: String
            if let msgPtr = result.error_message, msgPtr.pointee != 0 {
                message = String(cString: msgPtr)
            } else {
                message = String(cString: squint_error_message(result.error))
            }
            throw Failure(code: result.error, message: message)
        }

        // Copy before the deferred free reclaims the Rust allocation.
        let data = Data(bytes: bytes, count: result.len)
        return Result(
            data: data,
            score: result.score.isNaN ? nil : result.score,
            hdr: Hdr(rawValue: result.hdr) ?? .absent,
            quantized: result.quantized != 0,
            originalBytes: result.original_len,
            converted: result.converted != 0,
            attachments: Int(result.attachments),
            scripts: Int(result.scripts),
            qualityFallback: result.quality_fallback != 0
        )
    }
}
