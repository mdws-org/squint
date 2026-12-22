//! C interface, so the macOS application can call the engine directly.
//!
//! Ownership rule: every buffer returned here was allocated by Rust and must be
//! handed back to `squint_result_free`. Nothing else may free it.

use crate::{optimize_as, strip_typed, Error, Hdr, Mode, Optimized, OutputFormat};
use std::os::raw::{c_char, c_int};

pub const SQUINT_MODE_FAST: c_int = 0;
pub const SQUINT_MODE_QUALITY: c_int = 1;
pub const SQUINT_MODE_STRIP: c_int = 2;

pub const SQUINT_FORMAT_JPEG: c_int = 0;
pub const SQUINT_FORMAT_AVIF: c_int = 1;
pub const SQUINT_FORMAT_WEBP_LOSSLESS: c_int = 2;

pub const SQUINT_HDR_ABSENT: c_int = 0;
pub const SQUINT_HDR_PRESERVED: c_int = 1;
pub const SQUINT_HDR_DROPPED: c_int = 2;

/// Encodes the search may spend on one image. The application does not choose
/// this; only the command line harness varies it, for measurement.
const DEFAULT_PROBES: usize = 6;

pub const SQUINT_OK: c_int = 0;
pub const SQUINT_ERR_DECODE: c_int = 1;
pub const SQUINT_ERR_ENCODE: c_int = 2;
pub const SQUINT_ERR_METRIC: c_int = 3;
pub const SQUINT_ERR_TOO_SMALL: c_int = 4;
pub const SQUINT_ERR_UNREACHABLE: c_int = 5;
pub const SQUINT_ERR_NO_SMALLER: c_int = 6;
pub const SQUINT_ERR_NULL_INPUT: c_int = 7;
pub const SQUINT_ERR_TOO_LARGE: c_int = 8;
pub const SQUINT_ERR_PANIC: c_int = 9;
pub const SQUINT_ERR_COLOURS: c_int = 10;
pub const SQUINT_ERR_READ_ONLY: c_int = 11;
pub const SQUINT_ERR_UNKNOWN_FORMAT: c_int = 12;
pub const SQUINT_ERR_UNKNOWN_MODE: c_int = 13;
/// Strip found metadata but the file without it would be larger, so the
/// original was kept with its metadata. Distinct from `SQUINT_ERR_NO_SMALLER`,
/// which the app reports as "nothing to remove" in Strip mode.
pub const SQUINT_ERR_STRIP_GREW: c_int = 14;
/// The PDF is digitally signed; any rewrite would break the signature.
pub const SQUINT_ERR_SIGNED: c_int = 15;
/// Strip found nothing else to remove, but the PDF carries attached files,
/// which no mode reads. 15 is SQUINT_ERR_SIGNED.
pub const SQUINT_ERR_ATTACHMENTS: c_int = 16;
/// A gain map among a TIFF's pixels, usually in its embedded preview, holds
/// XMP with its rendering parameters and more.
pub const SQUINT_ERR_PREVIEW: c_int = 17;
/// A camera raw would no longer open once stripped, so it was left as it was.
pub const SQUINT_ERR_RAW: c_int = 18;

/// The result of one optimization.
///
/// `score` is NaN when no metric was evaluated, which is the normal case in fast
/// mode. Callers must check `error` before reading `data`.
#[repr(C)]
pub struct SquintResult {
    pub data: *mut u8,
    pub len: usize,
    pub original_len: usize,
    pub score: f64,
    /// What became of a high dynamic range gain map. See the `SQUINT_HDR_` values.
    pub hdr: c_int,
    /// Non-zero when the colour count was reduced to shrink the file.
    pub quantized: c_int,
    pub error: c_int,
    /// Human-readable error details allocated by Rust, or null when no message is set.
    pub error_message: *mut c_char,
    pub converted: c_int,
    /// Files attached inside a PDF, kept as they were because no mode reads
    /// them. Zero for every other format and on failure.
    pub attachments: c_int,
    /// JavaScript actions removed from a PDF. Zero for every other format and
    /// on failure.
    pub scripts: c_int,
    /// Non-zero when quality was asked for and the picture was too large to
    /// search, so it was encoded once at the fixed quality.
    pub quality_fallback: c_int,
}

impl SquintResult {
    fn failure(error: c_int, original_len: usize, message: Option<&str>) -> Self {
        let error_message = message
            .and_then(|s| std::ffi::CString::new(s).ok())
            .map_or(std::ptr::null_mut(), |c| c.into_raw());
        SquintResult {
            data: std::ptr::null_mut(),
            len: 0,
            original_len,
            score: f64::NAN,
            hdr: SQUINT_HDR_ABSENT,
            quantized: 0,
            error,
            error_message,
            converted: 0,
            attachments: 0,
            scripts: 0,
            quality_fallback: 0,
        }
    }
}

fn code_for(e: &Error) -> c_int {
    match e {
        Error::Decode(_) => SQUINT_ERR_DECODE,
        Error::Encode(_) => SQUINT_ERR_ENCODE,
        Error::Metric(_) => SQUINT_ERR_METRIC,
        Error::TooSmall { .. } => SQUINT_ERR_TOO_SMALL,
        Error::Unreachable { .. } => SQUINT_ERR_UNREACHABLE,
        Error::NoSmallerResult { .. } | Error::NothingToRemove => SQUINT_ERR_NO_SMALLER,
        Error::StripWouldGrow { .. } => SQUINT_ERR_STRIP_GREW,
        Error::TooLarge { .. } => SQUINT_ERR_TOO_LARGE,
        Error::ColoursUnreachable { .. } => SQUINT_ERR_COLOURS,
        Error::ReadOnlyFormat { .. } => SQUINT_ERR_READ_ONLY,
        Error::Signed => SQUINT_ERR_SIGNED,
        Error::AttachmentsUnread { .. } => SQUINT_ERR_ATTACHMENTS,
        Error::PreviewMetadata => SQUINT_ERR_PREVIEW,
        Error::RawUnopenable { .. } => SQUINT_ERR_RAW,
        Error::Panicked => SQUINT_ERR_PANIC,
    }
}

/// Optimize an encoded image held in memory, writing the format it arrived in.
///
/// `mode` is one of the `SQUINT_MODE_` values. `png_min_quality` below 0
/// disables quantization. The input format is detected from the bytes; the
/// caller does not say. A format the engine cannot write as itself comes back
/// as JPEG with `converted` set.
///
/// # Safety
/// `input` must point to `input_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn squint_optimize(
    input: *const u8,
    input_len: usize,
    mode: c_int,
    target: f64,
    fixed_quality: f32,
    png_min_quality: c_int,
    max_dimension: c_int,
) -> SquintResult {
    // SAFETY: `squint_optimize_as` asks only that `input` point to `input_len`
    // readable bytes, which is this function's own contract with its caller.
    unsafe {
        squint_optimize_as(
            input,
            input_len,
            SQUINT_FORMAT_JPEG,
            mode,
            target,
            fixed_quality,
            png_min_quality,
            max_dimension,
        )
    }
}

/// Optimize, writing the format the caller names.
///
/// `format` is one of the `SQUINT_FORMAT_` values. JPEG is what `squint_optimize`
/// asks for: a JPEG or PNG is re-encoded as itself, and anything else becomes a
/// JPEG. Naming AVIF or lossless WebP is a conversion, and the result is a
/// different kind of file from the input, reported through `converted` so the
/// caller writes it beside the original rather than over it. A PDF is rewritten
/// as a PDF whatever format is named, or refused when the name is not JPEG.
///
/// A format code that is not one of the three is refused rather than read as
/// JPEG. Collapsing an unrecognised mode into fast is what once turned strip
/// into a re-encode, and a format read wrong would overwrite a file with
/// another kind of file.
///
/// # Safety
/// `input` must point to `input_len` readable bytes.
#[no_mangle]
pub unsafe extern "C" fn squint_optimize_as(
    input: *const u8,
    input_len: usize,
    format: c_int,
    mode: c_int,
    target: f64,
    fixed_quality: f32,
    png_min_quality: c_int,
    max_dimension: c_int,
) -> SquintResult {
    if input.is_null() || input_len == 0 {
        return SquintResult::failure(SQUINT_ERR_NULL_INPUT, 0, None);
    }
    let format = match format {
        SQUINT_FORMAT_JPEG => OutputFormat::Jpeg,
        SQUINT_FORMAT_AVIF => OutputFormat::Avif,
        SQUINT_FORMAT_WEBP_LOSSLESS => OutputFormat::WebpLossless,
        _ => return SquintResult::failure(SQUINT_ERR_UNKNOWN_FORMAT, input_len, None),
    };
    // SAFETY: `input` was checked non-null above, a `u8` pointer has no
    // alignment to meet, and the caller guarantees `input_len` readable bytes
    // behind it for the length of this call.
    let bytes = unsafe { std::slice::from_raw_parts(input, input_len) };
    // Every mode is named here and any other value is refused. Collapsing the
    // unrecognised case into fast is what once silently turned strip into a
    // re-encode: the caller asked for the pixels to be left alone and got
    // them rewritten.
    let mode = match mode {
        SQUINT_MODE_FAST => Mode::Fast,
        SQUINT_MODE_QUALITY => Mode::Quality,
        SQUINT_MODE_STRIP => Mode::Strip,
        _ => return SquintResult::failure(SQUINT_ERR_UNKNOWN_MODE, input_len, None),
    };
    let png_min = if png_min_quality < 0 { None } else { Some(png_min_quality.min(100) as u8) };
    // Zero or below means no cap, matching how the header describes it.
    let cap = (max_dimension > 0).then_some(max_dimension as u32);

    // Nothing may unwind past this frame. It is `extern "C"`, so a panic crossing
    // it aborts the process, which in a batch means every other file in flight
    // dies with no error reported to anyone. A panic is a defect either way; the
    // difference is whether one file fails or all of them do.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        optimize_as(bytes, format, mode, target, fixed_quality, png_min, DEFAULT_PROBES, cap)
    }))
    .unwrap_or(Err(Error::Panicked));
    result_of(outcome, input_len)
}

/// Strip, naming the type of file the bytes came from: its type identifier as
/// macOS gives it for the file's extension, such as `com.nikon.raw-image`, or
/// null when there is none. A camera raw that macOS opened before stripping
/// and cannot open after is refused with `SQUINT_ERR_RAW`, as is a camera raw
/// other than a DNG that it does not open as a raw at all.
///
/// # Safety
/// `input` must point to `input_len` readable bytes, and `type_hint` must be
/// null or point to a NUL-terminated string.
#[no_mangle]
pub unsafe extern "C" fn squint_strip_typed(input: *const u8, input_len: usize, type_hint: *const c_char) -> SquintResult {
    if input.is_null() || input_len == 0 {
        return SquintResult::failure(SQUINT_ERR_NULL_INPUT, 0, None);
    }
    // SAFETY: `input` was checked non-null above, a `u8` pointer has no
    // alignment to meet, and the caller guarantees `input_len` readable bytes
    // behind it for the length of this call.
    let bytes = unsafe { std::slice::from_raw_parts(input, input_len) };
    let hint = if type_hint.is_null() {
        None
    } else {
        // SAFETY: `type_hint` was checked non-null, and the caller guarantees
        // it points to a NUL-terminated string that lives through this call.
        unsafe { std::ffi::CStr::from_ptr(type_hint) }.to_str().ok()
    };
    // As in `squint_optimize_as`: nothing may unwind past this frame.
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| strip_typed(bytes, hint)))
        .unwrap_or(Err(Error::Panicked));
    result_of(outcome, input_len)
}

fn result_of(outcome: Result<Optimized, Error>, input_len: usize) -> SquintResult {
    match outcome {
        Ok(out) => {
            // A boxed slice has no spare capacity, so `len` alone is enough to
            // rebuild it in `squint_result_free`.
            let len = out.data.len();
            let ptr = Box::into_raw(out.data.into_boxed_slice()).cast::<u8>();
            SquintResult {
                data: ptr,
                len,
                original_len: out.original_bytes,
                score: out.score.unwrap_or(f64::NAN),
                hdr: match out.hdr {
                    Hdr::Absent => SQUINT_HDR_ABSENT,
                    Hdr::Preserved => SQUINT_HDR_PRESERVED,
                    Hdr::Dropped => SQUINT_HDR_DROPPED,
                },
                quantized: c_int::from(out.quantized),
                error: SQUINT_OK,
                error_message: std::ptr::null_mut(),
                converted: if out.converted_from.is_some() { 1 } else { 0 },
                attachments: c_int::try_from(out.attachments).unwrap_or(c_int::MAX),
                scripts: c_int::try_from(out.scripts).unwrap_or(c_int::MAX),
                quality_fallback: c_int::from(out.quality_fallback),
            }
        }
        Err(e) => SquintResult::failure(code_for(&e), input_len, Some(&e.to_string())),
    }
}

/// Release a buffer returned by `squint_optimize`, `squint_optimize_as` or
/// `squint_strip_typed`.
///
/// # Safety
/// Must be called at most once per result, and only on results this library
/// produced.
#[no_mangle]
pub unsafe extern "C" fn squint_result_free(result: SquintResult) {
    if !result.data.is_null() && result.len > 0 {
        let data = std::ptr::slice_from_raw_parts_mut(result.data, result.len);
        // SAFETY: a non-null `data` was made by `Box::into_raw` on a boxed
        // slice of exactly `len` bytes in `squint_optimize_as`, and the caller
        // guarantees this result came from this library and is freed once.
        drop(unsafe { Box::from_raw(data) });
    }
    if !result.error_message.is_null() {
        // SAFETY: a non-null `error_message` was made by `CString::into_raw` in
        // `SquintResult::failure`, and the caller guarantees it is freed once.
        drop(unsafe { std::ffi::CString::from_raw(result.error_message) });
    }
}

/// A static, human-readable description of an error code. Never null, never freed.
#[no_mangle]
pub extern "C" fn squint_error_message(code: c_int) -> *const c_char {
    let s: &'static [u8] = match code {
        SQUINT_OK => b"ok\0",
        SQUINT_ERR_DECODE => b"the image could not be decoded; the file was not changed\0",
        SQUINT_ERR_ENCODE => b"the image could not be encoded; the file was not changed\0",
        SQUINT_ERR_METRIC => b"the perceptual metric failed; the file was not changed\0",
        SQUINT_ERR_TOO_SMALL => b"too small to judge perceptually. Use fast mode; the file was not changed\0",
        SQUINT_ERR_UNREACHABLE => b"the quality target cannot be reached for this image; the file was not changed\0",
        SQUINT_ERR_NO_SMALLER => b"already optimal; a smaller file is not possible\0",
        SQUINT_ERR_NULL_INPUT => b"no input was provided\0",
        SQUINT_ERR_TOO_LARGE => b"this image is too large to open safely; the file was not changed\0",
        SQUINT_ERR_PANIC => b"the engine failed unexpectedly; the file was not changed\0",
        SQUINT_ERR_COLOURS => b"this image's colours cannot be reduced that far; the file was not changed\0",
        SQUINT_ERR_READ_ONLY => b"this format can have its location data removed but cannot be shrunk yet; the file was not changed\0",
        SQUINT_ERR_UNKNOWN_FORMAT => b"the output format asked for is not one squint writes; the file was not changed\0",
        SQUINT_ERR_UNKNOWN_MODE => b"the mode asked for is not one squint has; the file was not changed\0",
        SQUINT_ERR_STRIP_GREW => b"metadata was found, but removing it would make the file larger; the original was kept with its metadata\0",
        SQUINT_ERR_SIGNED => b"this PDF is digitally signed, and any change would break the signature; the file was not changed\0",
        SQUINT_ERR_ATTACHMENTS => b"nothing else to remove, but this PDF carries attached files, which Strip does not read; the file was not changed\0",
        SQUINT_ERR_PREVIEW => b"this file's embedded preview has a gain map whose XMP holds more than its rendering parameters; the file was not changed\0",
        SQUINT_ERR_RAW => b"this camera raw would no longer open once stripped; the file was not changed. A DNG copy of it strips safely\0",
        _ => b"unknown error\0",
    };
    s.as_ptr() as *const c_char
}

/// A recipe as the application reads one. Text fields are UTF-8, ended by a
/// zero byte, and sized for the longest value the format allows.
#[repr(C)]
pub struct SquintRecipe {
    pub mode: c_int,
    pub format: c_int,
    /// Longest side in pixels, or 0 when the recipe gives none.
    pub max_dimension: c_int,
    pub quality: c_int,
    /// The colour floor for a PNG, or -1 for lossless.
    pub png_quality: c_int,
    pub target: f64,
    pub name: [c_char; 164],
    /// Empty when the recipe gives none.
    pub suffix: [c_char; 36],
    /// Empty when the recipe gives none.
    pub summary: [c_char; 484],
}

/// Copy `text` into `field` with a zero byte after it. Every field is sized
/// for the longest value `recipe::parse` lets through.
fn fill(field: &mut [c_char], text: &str) {
    let room = field.len().saturating_sub(1);
    let bytes = &text.as_bytes()[..text.len().min(room)];
    for (slot, byte) in field.iter_mut().zip(bytes) {
        *slot = *byte as c_char;
    }
    field[bytes.len()] = 0;
}

fn recipe_out(r: &crate::recipe::Recipe) -> SquintRecipe {
    let mut out = SquintRecipe {
        mode: match r.mode {
            Mode::Fast => SQUINT_MODE_FAST,
            Mode::Quality => SQUINT_MODE_QUALITY,
            Mode::Strip => SQUINT_MODE_STRIP,
        },
        format: if r.format == OutputFormat::Avif { SQUINT_FORMAT_AVIF } else { SQUINT_FORMAT_JPEG },
        max_dimension: r.max_dimension.map_or(0, |n| n as c_int),
        quality: c_int::from(r.quality),
        png_quality: c_int::from(r.png_quality),
        target: r.target,
        name: [0; 164],
        suffix: [0; 36],
        summary: [0; 484],
    };
    fill(&mut out.name, &r.name);
    fill(&mut out.suffix, r.suffix.as_deref().unwrap_or(""));
    fill(&mut out.summary, r.summary.as_deref().unwrap_or(""));
    out
}

/// Read a recipe file. Returns 0 and fills `out`, or the number of problems
/// found, in which case `out` is left alone and `message` receives them as
/// text, one to a line, cut to fit and ended by a zero byte.
///
/// # Safety
/// `text` must point to `len` readable bytes, `out` to a writable
/// `SquintRecipe`, and `message` to `message_len` writable bytes or be null.
#[no_mangle]
pub unsafe extern "C" fn squint_recipe_parse(
    text: *const u8,
    len: usize,
    out: *mut SquintRecipe,
    message: *mut c_char,
    message_len: usize,
) -> c_int {
    if out.is_null() || (text.is_null() && len != 0) {
        return -1;
    }
    let bytes: &[u8] = if len == 0 {
        &[]
    } else {
        // SAFETY: `text` is not null, a `u8` pointer has no alignment to meet,
        // and the caller guarantees `len` readable bytes behind it.
        unsafe { std::slice::from_raw_parts(text, len) }
    };
    // Nothing may unwind past this frame into Swift.
    let parsed = std::panic::catch_unwind(|| crate::recipe::parse(bytes));
    match parsed {
        Ok(Ok(recipe)) => {
            // SAFETY: `out` is not null and the caller guarantees it writable.
            unsafe { out.write(recipe_out(&recipe)) };
            0
        }
        Ok(Err(problems)) => {
            if !message.is_null() && message_len > 0 {
                let said: Vec<String> = problems.iter().map(ToString::to_string).collect();
                let said = said.join("\n");
                // Cut on a character boundary, leaving room for the zero byte.
                let mut end = said.len().min(message_len - 1);
                while !said.is_char_boundary(end) {
                    end -= 1;
                }
                // SAFETY: `message` has `message_len` writable bytes, and
                // `end` is at most one less than that.
                unsafe { std::ptr::copy_nonoverlapping(said.as_ptr(), message.cast::<u8>(), end) };
                // SAFETY: `end` is inside the buffer, so the pointer is too.
                let last = unsafe { message.add(end) };
                // SAFETY: `last` points at a writable byte of the buffer.
                unsafe { last.write(0) };
            }
            problems.len() as c_int
        }
        Err(_) => -1,
    }
}

/// Whether `id`, a zero-ended string, can name a recipe. 1 or 0.
///
/// # Safety
/// `id` must be null or point to a zero-ended string.
#[no_mangle]
pub unsafe extern "C" fn squint_recipe_valid_id(id: *const c_char) -> c_int {
    if id.is_null() {
        return 0;
    }
    // SAFETY: `id` is not null and the caller guarantees it zero-ended.
    let id = unsafe { std::ffi::CStr::from_ptr(id) };
    c_int::from(id.to_str().is_ok_and(crate::recipe::valid_id))
}

pub const SQUINT_RECIPE_EMAIL: c_int = 0;
pub const SQUINT_RECIPE_SOCIAL: c_int = 1;

/// A recipe that ships inside the engine, by one of the `SQUINT_RECIPE_`
/// values. Returns 0 and fills `out`, or 1 for a value that names none.
///
/// # Safety
/// `out` must point to a writable `SquintRecipe`.
#[no_mangle]
pub unsafe extern "C" fn squint_recipe_built_in(which: c_int, out: *mut SquintRecipe) -> c_int {
    let id = usize::try_from(which).ok().and_then(|i| crate::recipe::BUILT_IN.get(i)).map(|(id, _)| *id);
    match id.and_then(crate::recipe::built_in) {
        Some(recipe) if !out.is_null() => {
            // SAFETY: `out` is not null and the caller guarantees it writable.
            unsafe { out.write(recipe_out(&recipe)) };
            0
        }
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A picture with no structure to exploit, so a PNG of it is close to raw
    /// size and any lossy encode of it is far smaller: the never-grow rule can
    /// never be what decides these tests.
    fn noisy_png(side: u32) -> Vec<u8> {
        let mut state: u32 = 0x9E37_79B9;
        let img = image::RgbImage::from_fn(side, side, |_, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let b = state.to_be_bytes();
            image::Rgb([b[0], b[1], b[2]])
        });
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    fn call(bytes: &[u8], format: c_int, mode: c_int) -> SquintResult {
        // SAFETY: the pointer and length come from one live slice.
        unsafe { squint_optimize_as(bytes.as_ptr(), bytes.len(), format, mode, 80.0, 75.0, -1, 0) }
    }

    fn free(r: SquintResult) {
        // SAFETY: every result in these tests comes from this library and is
        // passed here once, after its last read.
        unsafe { squint_result_free(r) }
    }

    fn message(r: &SquintResult) -> String {
        if r.error_message.is_null() {
            return String::new();
        }
        // SAFETY: a non-null `error_message` is a NUL-terminated string from
        // `CString::into_raw`, alive until `r` is freed, which `r`'s borrow
        // here prevents.
        unsafe { std::ffi::CStr::from_ptr(r.error_message) }.to_string_lossy().into_owned()
    }

    fn output(r: &SquintResult) -> &[u8] {
        assert!(!r.data.is_null());
        // SAFETY: a non-null `data` points to `len` initialized bytes owned by
        // `r`, and the returned slice borrows `r`, so it cannot outlive the
        // free that takes `r` by value.
        unsafe { std::slice::from_raw_parts(r.data, r.len) }
    }

    fn strip_typed_call(bytes: &[u8], hint: Option<&std::ffi::CStr>) -> SquintResult {
        // SAFETY: the pointer and length come from one live slice, and the hint
        // is null or a live NUL-terminated string.
        unsafe { squint_strip_typed(bytes.as_ptr(), bytes.len(), hint.map_or(std::ptr::null(), std::ffi::CStr::as_ptr)) }
    }

    #[test]
    fn a_typed_strip_with_no_input_is_refused_and_a_null_type_is_none() {
        // SAFETY: a null input is the case under test, which the function
        // checks before reading anything; the hint is null.
        let r = unsafe { squint_strip_typed(std::ptr::null(), 0, std::ptr::null()) };
        assert_eq!(r.error, SQUINT_ERR_NULL_INPUT);
        free(r);
        // A TIFF of ordinary pixels with a camera maker to strip.
        const MAKE: &[u8] = b"Acme Camera Co\0";
        let mut tiff = b"II\x2A\x00\0\0\0\0".to_vec();
        tiff.extend_from_slice(MAKE);
        tiff.extend_from_slice(&[0xAA; 16]);
        let dir = tiff.len() as u32;
        tiff[4..8].copy_from_slice(&dir.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        for (tag, kind, count, value) in
            [(0x0106u16, 3u16, 1u32, 2u32), (0x010F, 2, MAKE.len() as u32, 8), (0x0111, 4, 1, 8 + MAKE.len() as u32), (0x0117, 4, 1, 16)]
        {
            for field in [&tag.to_le_bytes()[..], &kind.to_le_bytes(), &count.to_le_bytes(), &value.to_le_bytes()] {
                tiff.extend_from_slice(field);
            }
        }
        tiff.extend_from_slice(&[0; 4]);
        for hint in [None, Some(c"public.tiff")] {
            let r = strip_typed_call(&tiff, hint);
            assert_eq!(r.error, SQUINT_OK, "with {hint:?}");
            assert!(!output(&r).windows(4).any(|w| w == b"Acme"), "the maker stayed with {hint:?}");
            free(r);
        }
    }

    /// A camera raw that nothing here opens as a raw comes back as its own
    /// error code, with the engine's sentence.
    #[test]
    fn a_refused_camera_raw_has_its_own_code() {
        let mut tiff = b"II\x2A\x00\0\0\0\0".to_vec();
        tiff.extend_from_slice(b"Acme Camera Co\0\0");
        tiff.extend_from_slice(&[0xAA; 16]);
        tiff[4..8].copy_from_slice(&40u32.to_le_bytes());
        tiff.extend_from_slice(&4u16.to_le_bytes());
        for (tag, kind, count, value) in [(0x0106u16, 3u16, 1u32, 32803u32), (0x010F, 2, 15, 8), (0x0111, 4, 1, 24), (0x0117, 4, 1, 16)] {
            for field in [&tag.to_le_bytes()[..], &kind.to_le_bytes(), &count.to_le_bytes(), &value.to_le_bytes()] {
                tiff.extend_from_slice(field);
            }
        }
        tiff.extend_from_slice(&[0; 4]);
        let r = strip_typed_call(&tiff, Some(c"com.nikon.raw-image"));
        assert_eq!(r.error, SQUINT_ERR_RAW);
        assert!(r.data.is_null());
        let text = message(&r);
        assert!(text.contains("DNG"), "{text}");
        // SAFETY: `squint_error_message` returns a static NUL-terminated string.
        let fixed = unsafe { std::ffi::CStr::from_ptr(squint_error_message(SQUINT_ERR_RAW)) };
        assert!(!fixed.to_bytes().starts_with(b"unknown"));
        free(r);
        // The older entry point strips through the same check.
        let r = call(&tiff, SQUINT_FORMAT_JPEG, SQUINT_MODE_STRIP);
        assert_eq!(r.error, SQUINT_ERR_RAW);
        free(r);
    }

    #[test]
    fn a_format_code_the_engine_does_not_know_is_refused() {
        let png = noisy_png(16);
        // 99 is nobody's format. Reading it as JPEG would hand the caller a
        // JPEG it did not ask for and let it be written over the source.
        let r = call(&png, 99, SQUINT_MODE_FAST);
        assert_eq!(r.error, SQUINT_ERR_UNKNOWN_FORMAT);
        assert!(r.data.is_null());
        assert_eq!(r.original_len, png.len());
        free(r);
    }

    #[test]
    fn a_mode_code_the_engine_does_not_know_is_refused() {
        let png = noisy_png(16);
        // Read as fast, this would re-encode a file whose caller may have
        // asked for its pixels to be left alone.
        let r = call(&png, SQUINT_FORMAT_JPEG, 7);
        assert_eq!(r.error, SQUINT_ERR_UNKNOWN_MODE);
        assert!(r.data.is_null());
        free(r);
    }

    /// A PDF with a long producer entry, so that a Strip of it shrinks, and
    /// one attached file listed in its EmbeddedFiles name tree.
    fn pdf_with_an_attachment() -> Vec<u8> {
        let producer = "x".repeat(4000);
        let objects = [
            "<</Type/Catalog/Pages 2 0 R/Names<</EmbeddedFiles<</Names[(a.txt)4 0 R]>>>>>>".to_string(),
            "<</Type/Pages/Kids[]/Count 0>>".to_string(),
            format!("<</Producer({producer})>>"),
            "<</Type/Filespec/F(a.txt)/EF<</F 5 0 R>>>>".to_string(),
            "<</Type/EmbeddedFile/Length 5>>stream\nhello\nendstream".to_string(),
        ];
        assembled(&objects)
    }

    /// A PDF holding `objects` as objects 1, 2 and on, with the first as the
    /// catalog and the third as the info dictionary.
    fn assembled(objects: &[String]) -> Vec<u8> {
        let mut out = String::from("%PDF-1.7\n");
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.push_str(&format!("{} 0 obj{body}endobj\n", i + 1));
        }
        let xref = out.len();
        out.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1));
        for offset in offsets {
            out.push_str(&format!("{offset:010} 00000 n \n"));
        }
        out.push_str(&format!("trailer<</Size {}/Root 1 0 R/Info 3 0 R>>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1));
        out.into_bytes()
    }

    /// The count of attached files reaches the app with the result, so the row
    /// can say they were kept unread.
    #[test]
    fn a_strip_reports_the_files_attached_to_a_pdf() {
        let pdf = pdf_with_an_attachment();
        let r = call(&pdf, SQUINT_FORMAT_JPEG, SQUINT_MODE_STRIP);
        assert_eq!(r.error, SQUINT_OK, "{}", message(&r));
        assert_eq!(r.attachments, 1);
        free(r);
    }

    /// The count of scripts removed reaches the app with the result, so the row
    /// can say they went.
    #[test]
    fn a_strip_reports_the_scripts_it_removed_from_a_pdf() {
        let objects = [
            "<</Type/Catalog/Pages 2 0 R/OpenAction<</S/JavaScript/JS(app.alert\\(1\\))>>>>".to_string(),
            "<</Type/Pages/Kids[]/Count 0>>".to_string(),
            format!("<</Producer({})>>", "x".repeat(4000)),
        ];
        let r = call(&assembled(&objects), SQUINT_FORMAT_JPEG, SQUINT_MODE_STRIP);
        assert_eq!(r.error, SQUINT_OK, "{}", message(&r));
        assert_eq!(r.scripts, 1);
        free(r);
    }

    /// Three hand-written objects with no room to spare: removing the one
    /// producer entry cannot pay for the object and cross-reference streams the
    /// rewrite adds, so a Strip of it comes out larger.
    fn tiny_pdf_with_producer() -> Vec<u8> {
        let objects = ["<</Type/Catalog/Pages 2 0 R>>", "<</Type/Pages/Kids[]/Count 0>>", "<</Producer(x)>>"];
        let mut out = String::from("%PDF-1.4\n");
        let mut offsets = Vec::new();
        for (i, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.push_str(&format!("{} 0 obj{body}endobj\n", i + 1));
        }
        let xref = out.len();
        out.push_str(&format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1));
        for offset in offsets {
            out.push_str(&format!("{offset:010} 00000 n \n"));
        }
        out.push_str(&format!("trailer<</Size {}/Root 1 0 R/Info 3 0 R>>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1));
        out.into_bytes()
    }

    /// A Strip that found metadata but would have grown the file keeps the
    /// original, metadata included. It came back under the already-optimal
    /// code, which the app words as "nothing to remove" in Strip mode: a claim
    /// about privacy that was false.
    #[test]
    fn a_strip_that_would_grow_is_not_reported_as_nothing_to_remove() {
        let pdf = tiny_pdf_with_producer();
        // SAFETY: the pointer and length come from one live vector.
        let r = unsafe { squint_optimize(pdf.as_ptr(), pdf.len(), SQUINT_MODE_STRIP, 80.0, 75.0, -1, 0) };
        let code = r.error;
        free(r);
        assert_ne!(code, SQUINT_OK, "the test premise is a Strip that grows");
        assert_ne!(code, SQUINT_ERR_NO_SMALLER, "a grown Strip was reported as nothing to remove");
    }

    #[test]
    fn the_plain_entry_point_still_means_the_input_format() {
        let png = noisy_png(64);
        // SAFETY: the pointer and length come from one live vector.
        let r = unsafe {
            squint_optimize(png.as_ptr(), png.len(), SQUINT_MODE_FAST, 80.0, 75.0, -1, 0)
        };
        // Noise may already be as small as a PNG gets, which is an outcome and
        // not a routing fault. What must hold is that nothing was converted.
        if r.error == SQUINT_OK {
            let out = output(&r);
            assert!(out.starts_with(&[0x89, b'P', b'N', b'G']), "a PNG stays a PNG");
            assert_eq!(r.converted, 0);
        } else {
            assert_eq!(r.error, SQUINT_ERR_NO_SMALLER);
        }
        free(r);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn asking_for_avif_reports_a_conversion() {
        let png = noisy_png(128);
        let r = call(&png, SQUINT_FORMAT_AVIF, SQUINT_MODE_FAST);
        assert_eq!(r.error, SQUINT_OK, "{}", message(&r));
        let out = output(&r);
        assert_eq!(&out[4..8], b"ftyp", "the bytes are an ISOBMFF container");
        assert_eq!(r.converted, 1, "an AVIF made from a PNG is a different kind of file");
        assert!(r.len < png.len());
        free(r);
    }

    #[test]
    fn a_pdf_asked_for_as_avif_is_refused_not_converted() {
        let pdf = b"%PDF-1.4\n1 0 obj << /Type /Catalog >> endobj\ntrailer << /Root 1 0 R >>\n%%EOF\n";
        let r = call(pdf, SQUINT_FORMAT_AVIF, SQUINT_MODE_FAST);
        assert_eq!(r.error, SQUINT_ERR_READ_ONLY);
        assert!(r.data.is_null());
        free(r);
    }

    fn text_of(field: &[c_char]) -> String {
        let bytes: Vec<u8> = field.iter().take_while(|c| **c != 0).map(|c| *c as u8).collect();
        String::from_utf8(bytes).expect("utf-8")
    }

    fn blank() -> SquintRecipe {
        SquintRecipe {
            mode: -9,
            format: -9,
            max_dimension: -9,
            quality: -9,
            png_quality: -9,
            target: -9.0,
            name: [1; 164],
            suffix: [1; 36],
            summary: [1; 484],
        }
    }

    #[test]
    fn a_recipe_crosses_the_c_interface_whole() {
        // The longest name and summary the format allows, in four-byte characters.
        let name = "\u{1F600}".repeat(40);
        let summary = "\u{1F600}".repeat(120);
        let text = format!("name = {name}\nmode = quality\nformat = avif\ntarget = 72.5\nsuffix = -{}\nsummary = {summary}\nmax-dimension = 65535\npng-quality = -1\n", "s".repeat(31));
        let mut out = blank();
        // SAFETY: `text` is a live string of the length given and `out` a live struct.
        let problems = unsafe { squint_recipe_parse(text.as_ptr(), text.len(), &raw mut out, std::ptr::null_mut(), 0) };
        assert_eq!(problems, 0);
        assert_eq!((out.mode, out.format, out.max_dimension, out.png_quality), (SQUINT_MODE_QUALITY, SQUINT_FORMAT_AVIF, 65535, -1));
        assert_eq!(out.target, 72.5);
        assert_eq!(text_of(&out.name), name);
        assert_eq!(text_of(&out.suffix), format!("-{}", "s".repeat(31)));
        assert_eq!(text_of(&out.summary), summary);
    }

    #[test]
    fn a_bad_recipe_crosses_as_its_problems_and_leaves_the_output_alone() {
        let text = "name = Bad\nmode = fast\nmax-dimention = 9\n";
        let mut out = blank();
        let mut message = [1 as c_char; 200];
        // SAFETY: every pointer is to a live buffer of the length given.
        let problems =
            unsafe { squint_recipe_parse(text.as_ptr(), text.len(), &raw mut out, message.as_mut_ptr(), message.len()) };
        assert_eq!(problems, 1);
        assert_eq!(out.mode, -9, "the output was written for a recipe that was refused");
        assert!(text_of(&message).contains("line 3"), "{}", text_of(&message));
        // A buffer too small for the text holds what fits and still ends.
        let mut small = [1 as c_char; 8];
        // SAFETY: as above.
        unsafe { squint_recipe_parse(text.as_ptr(), text.len(), &raw mut out, small.as_mut_ptr(), small.len()) };
        assert_eq!(text_of(&small).len(), 7);
    }

    #[test]
    fn an_id_is_checked_across_the_c_interface() {
        // SAFETY: the pointer is null or to a zero-ended literal.
        let valid = |id: *const c_char| unsafe { squint_recipe_valid_id(id) };
        assert_eq!(valid(c"web-hero".as_ptr()), 1);
        assert_eq!(valid(c"Web Hero".as_ptr()), 0);
        assert_eq!(valid(c"../x".as_ptr()), 0);
        assert_eq!(valid(std::ptr::null()), 0);
    }

    #[test]
    fn the_built_in_recipes_cross_by_number() {
        let mut out = blank();
        // SAFETY: `out` is a live struct.
        assert_eq!(unsafe { squint_recipe_built_in(SQUINT_RECIPE_EMAIL, &raw mut out) }, 0);
        assert_eq!((text_of(&out.name).as_str(), out.max_dimension, text_of(&out.suffix).as_str()), ("Email", 2048, "-email"));
        // SAFETY: as above.
        assert_eq!(unsafe { squint_recipe_built_in(SQUINT_RECIPE_SOCIAL, &raw mut out) }, 0);
        assert_eq!((out.max_dimension, text_of(&out.suffix).as_str()), (1440, "-social"));
        // SAFETY: as above.
        assert_eq!(unsafe { squint_recipe_built_in(2, &raw mut out) }, 1);
        // SAFETY: as above.
        assert_eq!(unsafe { squint_recipe_built_in(-1, &raw mut out) }, 1);
    }
}
