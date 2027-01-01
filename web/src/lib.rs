//! squint-core in a browser: bytes in, bytes out.
//!
//! `optimize` makes the call the Mac application makes (`optimize_as` with
//! JPEG output, target 80, fixed quality 75, PNG color floor 70, 6 probes, no
//! size cap), or `strip_typed` with no type hint, as the command line does off
//! macOS. Before that it refuses what the browser cannot do the way the native
//! build does: a format not enabled here, an SVG with text (the browser has no
//! system fonts), and a picture over the browser's memory limits. Nothing is
//! ever downgraded quietly: a refusal names the limit.

use squint_core::{gif, heif, optimize_as, pdf, strip_typed, svg, tiff, webp, Mode, OutputFormat};
use wasm_bindgen::prelude::*;

/// The Mac application's settings (app/Sources/Engine.swift, Preset.swift;
/// core/src/ffi.rs DEFAULT_PROBES).
const TARGET: f64 = 80.0;
const FIXED_QUALITY: f32 = 75.0;
const PNG_MIN_QUALITY: Option<u8> = Some(70);
const PROBES: usize = 6;

/// imagequant refuses `width > isize::MAX / size_of::<f_pixel>() / height`.
/// On wasm32 isize::MAX is 2^31 - 1 and an f_pixel is 16 bytes.
pub const PNG_PIXEL_CAP: u64 = (i32::MAX as u64) / 16;

#[wasm_bindgen]
extern "C" {
    #[wasm_bindgen(js_namespace = console)]
    fn error(s: &str);
}

/// Send a panic's message to the console before the trap, so a failed job says why.
#[wasm_bindgen(start)]
pub fn start() {
    std::panic::set_hook(Box::new(|info| error(&format!("panic: {info}"))));
}

/// What kind of file the bytes are, by the same tests the engine uses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    Jpeg,
    Png,
    Webp,
    Gif,
    Svg,
    Pdf,
    Tiff,
    Heif,
    Unknown,
}

impl Kind {
    fn of(bytes: &[u8]) -> Kind {
        if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
            Kind::Jpeg
        } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
            Kind::Png
        } else if webp::is_webp(bytes) {
            Kind::Webp
        } else if gif::is_gif(bytes) {
            Kind::Gif
        } else if pdf::is_pdf(bytes) {
            Kind::Pdf
        } else if tiff::is_tiff(bytes) {
            Kind::Tiff
        } else if heif::is_isobmff_image(bytes) {
            Kind::Heif
        } else if svg::is_svg(bytes) {
            Kind::Svg
        } else {
            Kind::Unknown
        }
    }

    fn name(self) -> &'static str {
        match self {
            Kind::Jpeg => "JPEG",
            Kind::Png => "PNG",
            Kind::Webp => "WebP",
            Kind::Gif => "GIF",
            Kind::Svg => "SVG",
            Kind::Pdf => "PDF",
            Kind::Tiff => "TIFF",
            Kind::Heif => "HEIC and AVIF",
            Kind::Unknown => "this kind of file",
        }
    }

    fn id(self) -> &'static str {
        match self {
            Kind::Jpeg => "jpeg",
            Kind::Png => "png",
            Kind::Webp => "webp",
            Kind::Gif => "gif",
            Kind::Svg => "svg",
            Kind::Pdf => "pdf",
            Kind::Tiff => "tiff",
            Kind::Heif => "heif",
            Kind::Unknown => "unknown",
        }
    }
}

/// Which kinds may reach the engine. A kind is enabled
/// only when the golden-file test (web/tests/golden.json) shows the browser
/// writing the same bytes as the native command line. A GIF or TIFF in Fast
/// or Quality, and an SVG in Strip, reach the engine so that it refuses them
/// in its own words, as it does natively.
fn enabled(kind: Kind) -> bool {
    kind != Kind::Heif
}

fn parse_mode(mode: &str) -> Result<Mode, JsError> {
    match mode {
        "fast" => Ok(Mode::Fast),
        "quality" => Ok(Mode::Quality),
        "strip" => Ok(Mode::Strip),
        other => Err(JsError::new(&format!("unknown mode {other}"))),
    }
}

fn megapixels(pixels: u64) -> String {
    format!("{:.1}", pixels as f64 / 1e6)
}

const ELSEWHERE: &str = "Use the Mac app or the squint command line for this file.";

/// The size a raster file declares in its header, read without decoding it.
/// A PNG's is read from its IHDR, which must be its first chunk; the image
/// crate's PNG reader reads on to the first IDAT before it answers.
fn declared_pixels(bytes: &[u8]) -> Option<u64> {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1A, b'\n']) {
        if bytes.get(12..16)? != b"IHDR" {
            return None;
        }
        let w = u32::from_be_bytes(bytes.get(16..20)?.try_into().ok()?);
        let h = u32::from_be_bytes(bytes.get(20..24)?.try_into().ok()?);
        return Some(u64::from(w) * u64::from(h));
    }
    let reader = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format().ok()?;
    let (w, h) = reader.into_dimensions().ok()?;
    Some(u64::from(w) * u64::from(h))
}

/// The refusal for a file this page will not pass to the engine, if any.
fn refusal(bytes: &[u8], kind: Kind, mode: Mode, quality_cap: u64) -> Option<String> {
    if !enabled(kind) {
        return Some(format!("{} files are not handled in the browser. {ELSEWHERE}", kind.name()));
    }
    if mode == Mode::Strip {
        return None;
    }
    // resvg draws text with the system's fonts, which a browser page cannot
    // read, so the drawing would come out without its words.
    if kind == Kind::Svg && (find(bytes, b"<text").is_some() || find(bytes, b":text").is_some()) {
        return Some(format!(
            "This SVG has text, and the browser cannot reach the fonts to draw it. {ELSEWHERE}"
        ));
    }
    let pixels = match kind {
        Kind::Jpeg | Kind::Png | Kind::Webp => declared_pixels(bytes)?,
        _ => return None,
    };
    if kind == Kind::Png && PNG_MIN_QUALITY.is_some() && pixels > PNG_PIXEL_CAP {
        return Some(format!(
            "This PNG is {} megapixels. The browser can reduce the colors of a PNG up to {} megapixels. {ELSEWHERE}",
            megapixels(pixels),
            megapixels(PNG_PIXEL_CAP)
        ));
    }
    if mode == Mode::Quality && pixels > quality_cap {
        return Some(quality_cap_message(Some(pixels), quality_cap));
    }
    None
}

fn quality_cap_message(pixels: Option<u64>, cap: u64) -> String {
    let what = match pixels {
        Some(p) => format!("This picture is {} megapixels.", megapixels(p)),
        None => "A picture in this file is too large to search here.".to_string(),
    };
    format!(
        "{what} In the browser, Quality searches pictures up to {} megapixels, and it does not fall back to Fast. {ELSEWHERE}",
        megapixels(cap)
    )
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

/// The cap a Quality search is held to: the one the page asks for, and never
/// more than the engine's own (`max_quality_pixels`, set for wasm32 from its
/// 4 GiB address space).
fn effective_quality_cap(asked: u64) -> u64 {
    asked.min(squint_core::max_quality_pixels() as u64)
}

#[wasm_bindgen]
pub struct Output {
    data: Vec<u8>,
    score: Option<f64>,
    quality: Option<f32>,
    quantized: bool,
    converted_from: Option<String>,
    scripts: usize,
    attachments: usize,
}

#[wasm_bindgen]
impl Output {
    /// Moves the bytes out; a second call returns an empty array.
    #[wasm_bindgen(js_name = takeData)]
    pub fn take_data(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.data)
    }
    #[wasm_bindgen(getter)]
    pub fn score(&self) -> Option<f64> {
        self.score
    }
    #[wasm_bindgen(getter)]
    pub fn quality(&self) -> Option<f32> {
        self.quality
    }
    #[wasm_bindgen(getter)]
    pub fn quantized(&self) -> bool {
        self.quantized
    }
    /// The kind of file the result was converted from, when it is now a JPEG.
    #[wasm_bindgen(getter, js_name = convertedFrom)]
    pub fn converted_from(&self) -> Option<String> {
        self.converted_from.clone()
    }
    #[wasm_bindgen(getter)]
    pub fn scripts(&self) -> usize {
        self.scripts
    }
    #[wasm_bindgen(getter)]
    pub fn attachments(&self) -> usize {
        self.attachments
    }
}

/// The kind of file, as the page names it: jpeg, png, webp, gif, svg, pdf,
/// tiff, heif or unknown.
#[wasm_bindgen]
pub fn kind(bytes: &[u8]) -> String {
    Kind::of(bytes).id().to_string()
}

/// The limits this module holds a job to, for the page to show.
#[wasm_bindgen(js_name = qualityPixelCap)]
pub fn quality_pixel_cap() -> f64 {
    effective_quality_cap(u64::MAX) as f64
}

#[wasm_bindgen(js_name = pngPixelCap)]
pub fn png_pixel_cap() -> f64 {
    PNG_PIXEL_CAP as f64
}

/// Optimize one file in `mode` (fast, quality or strip). `quality_cap` is the
/// most pixels the page lets a Quality search take on in this browser; it is
/// lowered to this module's own cap when it asks for more.
#[wasm_bindgen]
pub fn optimize(bytes: &[u8], mode: &str, quality_cap: f64) -> Result<Output, JsError> {
    let mode = parse_mode(mode)?;
    let kind = Kind::of(bytes);
    // `as` saturates: Infinity leaves only this module's cap, and NaN or a
    // negative number allows no Quality search at all.
    let cap = effective_quality_cap(quality_cap as u64);
    if let Some(message) = refusal(bytes, kind, mode, cap) {
        return Err(JsError::new(&message));
    }
    let r = if mode == Mode::Strip {
        strip_typed(bytes, None)
    } else {
        optimize_as(bytes, OutputFormat::Jpeg, mode, TARGET, FIXED_QUALITY, PNG_MIN_QUALITY, PROBES, None)
    }
    .map_err(|e| JsError::new(&e.to_string()))?;
    // The engine encodes a picture over its own cap once at the fixed quality
    // and says so. Here that is refused rather than passed off as a Quality result.
    if r.quality_fallback {
        return Err(JsError::new(&quality_cap_message(None, cap)));
    }
    Ok(Output {
        data: r.data,
        score: r.score,
        quality: r.quality,
        quantized: r.quantized,
        converted_from: r.converted_from.map(str::to_string),
        scripts: r.scripts,
        attachments: r.attachments,
    })
}

/// wasi-libc (linked for mozjpeg's C code) still calls five WASI functions for
/// stdio, sleep and exit. Defining them here resolves them at link time, so the
/// module imports nothing from `wasi_snapshot_preview1` and the browser needs no
/// WASI shim. Writes are discarded, seeks and closes fail with EBADF, polls with
/// ENOSYS, and exit traps.
#[cfg(target_os = "unknown")]
mod wasi_stubs {
    #[repr(C)]
    struct Ciovec {
        buf: *const u8,
        len: usize,
    }
    #[no_mangle]
    unsafe extern "C" fn __imported_wasi_snapshot_preview1_fd_write(_fd: i32, iovs: *const Ciovec, n: usize, written: *mut usize) -> u16 {
        let mut total = 0;
        for i in 0..n {
            // SAFETY: wasi-libc passes `n` valid iovecs.
            total += unsafe { (*iovs.add(i)).len };
        }
        // SAFETY: wasi-libc passes a valid pointer for the count written.
        unsafe { *written = total };
        0
    }
    #[no_mangle]
    extern "C" fn __imported_wasi_snapshot_preview1_fd_seek(_fd: i32, _off: i64, _whence: i32, _new: *mut u64) -> u16 {
        8
    }
    #[no_mangle]
    extern "C" fn __imported_wasi_snapshot_preview1_fd_close(_fd: i32) -> u16 {
        8
    }
    #[no_mangle]
    extern "C" fn __imported_wasi_snapshot_preview1_poll_oneoff(_i: *const u8, _o: *mut u8, _n: usize, _ev: *mut usize) -> u16 {
        52
    }
    #[no_mangle]
    extern "C" fn __imported_wasi_snapshot_preview1_proc_exit(_code: i32) -> ! {
        core::arch::wasm32::unreachable()
    }
}
