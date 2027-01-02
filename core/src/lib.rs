//! Perceptual image compression engine.
//!
//! The engine encodes to a perceptual target rather than a fixed quality number.
//! For each image it searches for the smallest file that still scores at or above
//! a SSIMULACRA2 threshold.

mod metadata;
pub mod ffi;
pub mod heif;
pub mod tiff;
pub mod gainmap;
pub mod gif;
pub mod png;
pub mod recipe;
pub mod source;
pub mod svg;
pub mod pdf;
pub mod webp;
#[cfg(target_os = "macos")]
pub mod imageio;
pub use metadata::{extract_icc, extract_orientation};
pub use source::Source;

/// SSIMULACRA2 misindexes its internal weight table below this size and returns
/// scores that are not meaningful. Perceptual targeting must be refused here.
pub const MIN_PERCEPTUAL_DIM: usize = 113;

/// JPEG cannot reach an arbitrary score. Above roughly this value the search
/// cannot converge, so it must fail rather than exhaust its probe budget.
pub const JPEG_SCORE_CEILING: f64 = 91.0;

/// The largest picture the engine will decode.
///
/// A small file can declare an enormous one: a forty kilobyte PNG claiming
/// 60000 by 60000 asks the decoder for fourteen gigabytes, and the answer is
/// either an abort that takes every other job with it or a machine in swap.
/// Refusing on the declared size, before anything is allocated, turns that into
/// an ordinary typed error. The cap sits far above any camera — a 48 megapixel
/// phone photograph is a fifth of it, and a large stitched panorama still fits.
pub const MAX_PIXELS: usize = 250_000_000;

/// Peak memory of a quality search per pixel, rounded up.
///
/// A search holds the picture, each candidate and the metric's working planes
/// at once, so its peak grows with the pixel count. Peak footprint measured on
/// svk (M1, 8 GB) with the release build: 1.64 GB for a 6 megapixel JPEG (274
/// bytes a pixel) and 3.56 GB for a 12 megapixel one (296).
pub const QUALITY_BYTES_PER_PIXEL: u64 = 300;

/// Physical memory assumed when the machine cannot be asked.
#[cfg(not(target_arch = "wasm32"))]
const FALLBACK_MEMORY: u64 = 8 << 30;

/// The most pixels a quality search will take on: the count whose search fits
/// in half of this Mac's memory. A picture above it is encoded once at the
/// fixed quality, as Fast does, and the result says so.
///
/// Nothing else bounds one job: the queue's memory model only limits how many
/// run together, and `MAX_PIXELS` lets through a picture whose search would
/// ask for over 60 GB. Half of memory keeps a 12 megapixel phone photograph
/// searchable on an 8 GB Mac (about 14 megapixels there, 28 on 16 GB, 57 on
/// 32 GB).
#[cfg(not(target_arch = "wasm32"))]
pub fn max_quality_pixels() -> usize {
    static CAP: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *CAP.get_or_init(|| quality_pixels_for_memory(physical_memory().unwrap_or(FALLBACK_MEMORY)))
}

/// In a browser the budget is the module's own address space, 4 GiB on
/// wasm32, rather than the machine's memory. Peak wasm memory of a quality
/// search measured in Chromium and Firefox was at most 126 bytes a pixel (a
/// 3.8 megapixel PNG; a 12 megapixel JPEG took 117), and half of 4 GiB at that
/// rate is 17.0 megapixels.
#[cfg(target_arch = "wasm32")]
pub fn max_quality_pixels() -> usize {
    17_000_000
}

/// The quality-search pixel budget for a machine with `memory` bytes.
pub fn quality_pixels_for_memory(memory: u64) -> usize {
    usize::try_from(memory / 2 / QUALITY_BYTES_PER_PIXEL).unwrap_or(usize::MAX)
}

/// Installed memory in bytes, from the `hw.memsize` sysctl.
#[cfg(target_os = "macos")]
fn physical_memory() -> Option<u64> {
    extern "C" {
        fn sysctlbyname(
            name: *const std::ffi::c_char,
            oldp: *mut std::ffi::c_void,
            oldlenp: *mut usize,
            newp: *mut std::ffi::c_void,
            newlen: usize,
        ) -> std::ffi::c_int;
    }
    let mut value: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    // SAFETY: the name is NUL-terminated, and `value`/`len` describe a writable
    // u64 that outlives the call.
    let rc = unsafe {
        sysctlbyname(c"hw.memsize".as_ptr(), (&raw mut value).cast(), &raw mut len, std::ptr::null_mut(), 0)
    };
    (rc == 0 && len == std::mem::size_of::<u64>() && value > 0).then_some(value)
}

#[cfg(all(not(target_os = "macos"), not(target_arch = "wasm32")))]
fn physical_memory() -> Option<u64> {
    None
}

/// Ceiling on what a decoder may allocate, as a backstop behind the size check.
///
/// Large enough for any picture that passes `MAX_PIXELS`, including the
/// decoder's own working buffers.
const MAX_DECODE_ALLOC: u64 = 1_500_000_000;

/// Decode with the declared size checked first and an allocation ceiling behind it.
///
/// Both halves matter. The size check gives a typed error naming the dimensions,
/// which is what a person needs to see; the allocation ceiling catches whatever
/// a malformed header can do that the size check cannot anticipate.
fn decode_limited(bytes: &[u8]) -> Result<image::DynamicImage, Error> {
    let sized = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| Error::Decode(e.to_string()))?;
    let (width, height) = sized.into_dimensions().map_err(|e| Error::Decode(e.to_string()))?;
    let pixels = (width as usize).saturating_mul(height as usize);
    if pixels > MAX_PIXELS {
        return Err(Error::TooLarge { width: width as usize, height: height as usize });
    }

    if png::has_ragged_palette(bytes) {
        return Err(Error::Decode("the PNG's palette is not a whole number of colours".into()));
    }

    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| Error::Decode(e.to_string()))?;
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(limits);
    // A decoder that panics on a malformed file has refused it; the caller
    // gets an error like any other refusal.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| reader.decode()))
        .map_err(|_| Error::Decode("the decoder stopped on a malformed file".into()))?
        .map_err(|e| Error::Decode(e.to_string()))
}

#[derive(Debug)]
pub enum Error {
    Decode(String),
    Encode(String),
    Metric(String),
    /// The image is too small for perceptual targeting to be valid.
    TooSmall { shorter_side: usize },
    /// No quality setting reached the target. Carries the best score seen.
    Unreachable { best_score: f64 },
    /// The target was met, but only by a file larger than the original. An
    /// optimizer must never grow a file; the caller keeps the original.
    NoSmallerResult { best_bytes: usize, original_bytes: usize },
    /// Strip found no metadata to remove. The file is already what Strip
    /// would make of it, which is an outcome rather than a failure; the
    /// application reports it as one, under the same code as an already
    /// optimal file.
    NothingToRemove,
    /// Strip found metadata, but the file without it would be larger than the
    /// original, so the original is kept, metadata included. Not an outcome
    /// like `NothingToRemove`: the user asked for the metadata to go and it is
    /// still there, so it carries its own code and is shown as a failure.
    StripWouldGrow { best_bytes: usize, original_bytes: usize },
    /// The picture declares more pixels than the engine will decode.
    TooLarge { width: usize, height: usize },
    /// The colour count could not be brought down to the floor that was asked
    /// for. The floor is imagequant's own scale and is unrelated to a perceptual
    /// score, so it is carried in its own variant rather than borrowed into one.
    ColoursUnreachable { floor: u8 },
    /// The format can have its metadata removed but cannot be re-encoded.
    ReadOnlyFormat { format: &'static str },
    /// A PDF carries a digital signature. Any rewrite, Strip included, would
    /// break it, so the file is refused rather than returned unsigned.
    Signed,
    /// Strip found nothing else to remove from a PDF, but the PDF carries
    /// attached files, which no mode reads. Not `NothingToRemove`: a location
    /// inside an attachment would still be there, so it carries its own code
    /// and is shown as a failure.
    AttachmentsUnread { attachments: usize },
    /// A gain map among a TIFF's pixels, usually in the embedded preview a
    /// raw file carries, holds XMP with its rendering parameters and more,
    /// which Strip refuses in a photograph's gain map too.
    PreviewMetadata,
    /// A camera raw would no longer open once stripped: the camera keeps what
    /// the file is read by, in its Make and Model and maker notes, beside its
    /// own details. `checked` when macOS opened the original and not the
    /// stripped copy; otherwise a camera raw other than a DNG that could not
    /// be checked, because nothing here opens it as a raw.
    RawUnopenable { checked: bool },
    /// Something below panicked. Reported rather than allowed to unwind into C,
    /// where it would abort the process and take every other job with it.
    Panicked,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Decode(m) => write!(f, "decode failed: {m}; the file was not changed"),
            Error::Encode(m) => write!(f, "encode failed: {m}; the file was not changed"),
            Error::Metric(m) => write!(f, "metric failed: {m}; the file was not changed"),
            Error::TooSmall { shorter_side } => write!(
                f,
                "image is {shorter_side}px on its shorter side. Perceptual targeting requires at least {MIN_PERCEPTUAL_DIM}px; the file was not changed"
            ),
            Error::Unreachable { best_score } => write!(
                f,
                "target unreachable; best achievable score was {best_score:.2}; the file was not changed"
            ),
            Error::NoSmallerResult { best_bytes, original_bytes } => write!(
                f,
                "the result would be {best_bytes} bytes, no smaller than the original {original_bytes}; keeping the original"
            ),
            Error::NothingToRemove => write!(f, "nothing to remove; the file was not changed"),
            Error::StripWouldGrow { best_bytes, original_bytes } => write!(
                f,
                "metadata was found, but the file without it would be {best_bytes} bytes, no smaller than the original {original_bytes}; the original was kept with its metadata"
            ),
            Error::TooLarge { width, height } => write!(
                f,
                "image declares {width}x{height} pixels, beyond the {MAX_PIXELS} the engine will decode; the file was not changed"
            ),
            Error::ColoursUnreachable { floor } => write!(
                f,
                "this image cannot be reduced to a colour quality of {floor}; the file was not changed"
            ),
            Error::ReadOnlyFormat { format: "PDF" } => write!(
                f,
                "a PDF is rewritten as a PDF, with the pictures inside it re-encoded in place, and does not become another format; the file was not changed"
            ),
            Error::ReadOnlyFormat { format } => write!(
                f,
                "{format} can have its location and camera data removed, but squint cannot re-encode it yet; the file was not changed"
            ),
            Error::Signed => write!(
                f,
                "this PDF is digitally signed, and any change would break the signature; the file was not changed"
            ),
            Error::AttachmentsUnread { attachments } => write!(
                f,
                "nothing else to remove, but this PDF carries {attachments} attached file{}, which Strip does not read; the file was not changed",
                if *attachments == 1 { "" } else { "s" }
            ),
            Error::PreviewMetadata => write!(
                f,
                "this file's embedded preview has a gain map whose XMP holds more than its rendering parameters; the file was not changed"
            ),
            Error::RawUnopenable { checked: true } => write!(
                f,
                "macOS could not open this camera raw once stripped, because the details naming the camera are also how it is read; the file was not changed. A DNG copy of it strips safely"
            ),
            Error::RawUnopenable { checked: false } => write!(
                f,
                "this camera raw cannot be checked here, and stripping one usually leaves a file nothing opens; the file was not changed. A DNG copy of it strips safely"
            ),
            Error::Panicked => write!(f, "the engine failed unexpectedly; the file was not changed"),
        }
    }
}

/// Decoded pixels with dimensions. Always RGB8.
///
/// Both sides of a comparison must reach this struct through the same decode
/// path. Comparing a Display P3 reference against an untagged candidate shifts
/// the score by more than the difference between metric implementations.
pub struct Image {
    pub pixels: Vec<[u8; 3]>,
    pub width: usize,
    pub height: usize,
}

/// Fit a decoded picture inside a long-edge cap, if one applies.
///
/// Lanczos, because the cap exists to make a picture that will be looked at
/// rather than archived, and a cheap filter shows on exactly the fine detail a
/// roof photograph is sent to show. A picture already inside the cap is
/// returned untouched: this never enlarges.
pub(crate) fn capped(img: image::DynamicImage, max_dimension: Option<u32>) -> image::DynamicImage {
    match max_dimension {
        Some(cap) if img.width().max(img.height()) > cap => {
            img.resize(cap, cap, image::imageops::FilterType::Lanczos3)
        }
        _ => img,
    }
}

impl Image {
    pub fn from_rgb8(bytes: &[u8], width: usize, height: usize) -> Self {
        let pixels = bytes.as_chunks::<3>().0.to_vec();
        Image { pixels, width, height }
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        Self::decode_capped(bytes, None)
    }

    pub fn decode_capped(bytes: &[u8], max_dimension: Option<u32>) -> Result<Self, Error> {
        let img = capped(decode_limited(bytes)?, max_dimension).to_rgb8();
        let (w, h) = (img.width() as usize, img.height() as usize);
        Ok(Image::from_rgb8(&img.into_raw(), w, h))
    }

    pub fn shorter_side(&self) -> usize {
        self.width.min(self.height)
    }

    pub fn megapixels(&self) -> f64 {
        (self.width * self.height) as f64 / 1_000_000.0
    }

    /// Bake an EXIF orientation into the pixels.
    ///
    /// squint drops EXIF on re-encode, so an orientation left as a tag would be
    /// lost and the image would display rotated. Applying it to the pixels makes
    /// the file correct without metadata.
    pub fn apply_orientation(&mut self, orientation: u16) {
        if !(2..=8).contains(&orientation) {
            return;
        }
        let (pixels, w, h) = oriented(&self.pixels, self.width, self.height, orientation);
        self.pixels = pixels;
        self.width = w;
        self.height = h;
    }

    /// A borrowed sRGB view of the pixels, as the metric reads them.
    fn as_pixel_slice(&self) -> Result<fast_ssim2::PixelView<'_>, Error> {
        fast_ssim2::PixelView::new(
            self.pixels.as_flattened(),
            self.width as u32,
            self.height as u32,
            self.width * 3,
            fast_ssim2::PixelFormat::RGB8_SRGB,
        )
        // Display rather than Debug: the error's Debug form carries the
        // source path of the build machine's crate registry.
        .map_err(|e| Error::Metric(e.to_string()))
    }

    /// Flat RGB bytes, as the JPEG encoder wants them.
    fn flat(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(self.pixels.len() * 3);
        for p in &self.pixels {
            out.extend_from_slice(p);
        }
        out
    }
}

/// Apply an EXIF orientation to a grid of pixels, returning it and its new size.
///
/// Written once and used for both the picture and its gain map. The two are a
/// matched pair, so a map turned differently from the image it lifts would
/// brighten the wrong corner of it.
pub fn oriented<P: Copy + Default>(
    pixels: &[P],
    width: usize,
    height: usize,
    orientation: u16,
) -> (Vec<P>, usize, usize) {
    if !(2..=8).contains(&orientation) {
        return (pixels.to_vec(), width, height);
    }
    let (w, h) = (width, height);
    let transposed = matches!(orientation, 5..=8);
    let (nw, nh) = if transposed { (h, w) } else { (w, h) };
    let mut out = vec![P::default(); w * h];

    for y in 0..h {
        for x in 0..w {
            let (nx, ny) = match orientation {
                2 => (w - 1 - x, y),
                3 => (w - 1 - x, h - 1 - y),
                4 => (x, h - 1 - y),
                5 => (y, x),
                6 => (h - 1 - y, x),
                7 => (h - 1 - y, w - 1 - x),
                8 => (y, w - 1 - x),
                _ => (x, y),
            };
            out[ny * nw + nx] = pixels[y * w + x];
        }
    }
    (out, nw, nh)
}

/// Score a candidate against its reference. 100 is identical, 90 is visually
/// lossless under a flicker test, 80 is the highest quality useful for web
/// delivery, 70 is a good general web target.
///
/// The metric is asymmetric. Always pass the reference first.
pub fn score(reference: &Image, candidate: &Image) -> Result<f64, Error> {
    fast_ssim2::compute_ssimulacra2(&reference.as_pixel_slice()?, &candidate.as_pixel_slice()?)
        .map_err(|e| Error::Metric(format!("{e:?}")))
}

/// Encode to JPEG, carrying the colour profile across.
///
/// Passing `None` for `icc` produces an untagged file. That is the bug ImageOptim
/// ships: it drops the profile with the EXIF, so Display P3 photographs are then
/// read as sRGB and their colours shift. Callers should pass the source profile.
pub fn encode_jpeg(image: &Image, quality: f32, icc: Option<&[u8]>) -> Result<Vec<u8>, Error> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut comp = mozjpeg::Compress::new(mozjpeg::ColorSpace::JCS_RGB);
        comp.set_size(image.width, image.height);
        comp.set_quality(quality);
        let mut started = comp.start_compress(Vec::new())?;
        if let Some(profile) = icc {
            started.write_icc_profile(profile);
        }
        started.write_scanlines(&image.flat())?;
        started.finish()
    }))
    .map_err(|_| Error::Encode("mozjpeg panicked".into()))?
    .map_err(|e| Error::Encode(e.to_string()))
}

/// Whether a file signals high dynamic range, without lifting anything out.
pub fn has_gain_map(bytes: &[u8]) -> bool {
    gainmap::signals_hdr(bytes)
}

/// Strip a secondary image's metadata while keeping what makes it usable.
///
/// The general stripper removes every container it is not told to keep, which
/// for a gain map would take its parameters with the camera identity. They go
/// back on afterwards.
fn strip_gain_map(map: &[u8]) -> Result<Vec<u8>, Error> {
    let kept = gainmap::descriptive_segments(map).ok_or_else(|| {
        Error::Encode("the gain map's XMP holds more than its rendering parameters".into())
    })?;
    metadata::strip_jpeg(map)
        .and_then(|bare| gainmap::insert_segments(&bare, &kept))
        .ok_or_else(|| Error::Encode("could not strip a secondary image".into()))
}

/// Strip a JPEG file, keeping the secondary images its Multi Picture Format
/// index lists, each stripped of its own metadata.
///
/// A secondary image is picture data, not metadata. Stripping a photograph of
/// its location should not also take away half its brightness, or one eye of
/// a stereo pair. An `orientation` other than 1 goes back on the primary as a
/// tag, before anything else, because it lengthens the picture and the index
/// records where the picture ends. So do the two maker note values an iPhone
/// applies its gain map by, when the file has a gain map: with them gone the
/// map is still there and the picture is shown without it. Returns the file
/// and what became of a gain map; `None` when the primary does not walk as a
/// JPEG.
pub(crate) fn strip_jpeg_file(bytes: &[u8], orientation: u16) -> Result<Option<(Vec<u8>, Hdr)>, Error> {
    let found = gainmap::extract(bytes);
    let headroom = found.as_ref().filter(|found| found.has_gain_map).and_then(|_| {
        gainmap::segments(bytes)
            .into_iter()
            .find(|(marker, _, payload)| *marker == 0xE1 && payload.starts_with(b"Exif\0\0"))
            .and_then(|(_, _, payload)| heif::jpeg_headroom(payload))
    });
    let exif = match (headroom, orientation) {
        (Some(headroom), turned) => Some(heif::jpeg_exif_segment(headroom, turned)),
        (None, 1) => None,
        (None, turned) => Some(metadata::orientation_segment(turned)),
    };
    let bare = metadata::strip_jpeg(bytes).and_then(|stripped| match exif {
        None => Some(stripped),
        Some(exif) => gainmap::insert_segments(&stripped, &[(0xE1, exif)]),
    });
    let Some(bare) = bare else {
        return Ok(None);
    };
    Ok(Some(match found {
        Some(found) => {
            let cleaned = found
                .images
                .iter()
                .map(|img| strip_gain_map(img))
                .collect::<Result<Vec<_>, _>>()?;
            let hdr = if found.has_gain_map { Hdr::Preserved } else { Hdr::Absent };
            match gainmap::attach_listed(&bare, &cleaned, &found.entries, found.iso_segment.as_deref()) {
                Some(joined) => (joined, hdr),
                // Reattaching failed, so whatever was carried is gone.
                None if found.has_gain_map => (bare, Hdr::Dropped),
                None => (bare, Hdr::Absent),
            }
        }
        // No index to read. The marker in the primary can still say a map was
        // there, and stripping cuts at the end of the primary, so it is gone
        // either way and must not be reported as absent.
        None if gainmap::signals_hdr(bytes) => (bare, Hdr::Dropped),
        None => (bare, Hdr::Absent),
    }))
}

/// One encode plus one measurement.
#[derive(Debug, Clone)]
pub struct Probe {
    pub quality: f32,
    pub score: f64,
    pub bytes: usize,
}

#[derive(Debug)]
pub struct SearchResult {
    pub chosen: Probe,
    pub data: Vec<u8>,
    pub probes: Vec<Probe>,
}

/// Find the smallest JPEG that still scores at or above `target`.
///
/// The search collapses its bracket rather than exiting as soon as a probe lands
/// within tolerance. Tolerance exit is inherited from video encoding, where the
/// goal is to land near a number; here the goal is the smallest file above a bar,
/// and exiting early was measured to cost 13-45% in file size.
///
/// Returns the best *satisfying probe* rather than the bracket endpoint, because
/// quality is not monotonic in the encoder setting for synthetic content: text
/// and interface screenshots have been measured to invert by up to 3.5 points.
/// The size a result must beat, or `None` when nothing is being replaced.
///
/// Never growing a file is a rule about replacing one: an optimizer that hands
/// back something bigger has failed, and the caller keeps what it had. It says
/// nothing about a conversion, where the output is a different kind of thing
/// written beside the original — a vector drawing is a few hundred bytes and
/// any raster of it is thousands. Callers say which case they are in rather
/// than leaving `optimize` to infer it, because the two answers used to differ
/// by mode on the same file.
pub type SizeToBeat = Option<usize>;

/// What the engine writes, which is not always what it read.
///
/// JPEG is the default and the only thing the application asks for. The other
/// two are reachable from the command line, where a conversion is asked for
/// deliberately rather than inferred from the file that arrived.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    Jpeg,
    /// Written by the system rather than a crate. No pure-Rust AVIF encoder can
    /// embed an ICC profile, and a wide-gamut picture without one is read as
    /// sRGB and comes out flat.
    Avif,
    /// Lossless, because `image-webp` has no other kind. Suited to what a PNG
    /// suits and wrong for photographs, which the never-grow rule refuses on
    /// its own without this having to guess what a picture is of.
    WebpLossless,
    /// JPEG written by the system encoder rather than mozjpeg. Never named by a
    /// caller: it is chosen internally for a photograph whose gain map is being
    /// kept, because macOS will only decode a gain map beside a primary its own
    /// encoder wrote. It costs about 30% more bytes than mozjpeg at the same
    /// score, measured on an iPhone photograph.
    JpegSystem,
}

impl OutputFormat {
    pub fn extension(self) -> &'static str {
        match self {
            OutputFormat::Jpeg | OutputFormat::JpegSystem => "jpg",
            OutputFormat::Avif => "avif",
            OutputFormat::WebpLossless => "webp",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "jpeg" | "jpg" => Some(OutputFormat::Jpeg),
            "avif" => Some(OutputFormat::Avif),
            "webp" => Some(OutputFormat::WebpLossless),
            _ => None,
        }
    }

    /// Whether a quality search means anything for this format.
    ///
    /// A lossless encode has one outcome, so probing it would measure the same
    /// file repeatedly and report a score of 100 every time.
    fn searchable(self) -> bool {
        !matches!(self, OutputFormat::WebpLossless)
    }

    fn encode(self, image: &Image, quality: f32, icc: Option<&[u8]>) -> Result<Vec<u8>, Error> {
        match self {
            OutputFormat::Jpeg => encode_jpeg(image, quality, icc),
            OutputFormat::WebpLossless => webp::encode_lossless(image, icc),
            #[cfg(target_os = "macos")]
            OutputFormat::Avif => imageio::encode_avif(image, quality, icc),
            #[cfg(not(target_os = "macos"))]
            OutputFormat::Avif => Err(Error::ReadOnlyFormat { format: "AVIF" }),
            #[cfg(target_os = "macos")]
            OutputFormat::JpegSystem => imageio::encode_jpeg(image, quality, icc),
            #[cfg(not(target_os = "macos"))]
            OutputFormat::JpegSystem => Err(Error::ReadOnlyFormat { format: "JPEG through the system encoder" }),
        }
    }

    /// Read an encode back for scoring, through whatever can read it.
    ///
    /// The `image` crate has no AVIF decoder here, so that one goes back
    /// through the same door the engine reads an AVIF by.
    fn decode_back(self, data: &[u8]) -> Result<Image, Error> {
        match self {
            OutputFormat::Avif => Ok(Source::open(data, None)?.image),
            _ => Image::decode(data),
        }
    }

    /// Where to open the search for a given target.
    ///
    /// Each curve is fitted to its own encoder: the JPEG one to mozjpeg, the
    /// AVIF one to Image I/O measured on a 12 megapixel photograph. The opener
    /// only decides where to probe first — the bracket spans the whole range
    /// either way — so a curve that is off costs probes rather than accuracy.
    fn predict_quality(self, target: f64) -> f32 {
        match self {
            OutputFormat::Avif => (1.587 * target - 44.4).clamp(30.0, 98.0) as f32,
            // Fitted to three probes of the system encoder on a 12 megapixel
            // iPhone photograph: 50 scored 79.2, 65 scored 86.2, 80 scored 90.4.
            OutputFormat::JpegSystem => (2.14 * target - 119.0).clamp(30.0, 98.0) as f32,
            _ => (8.30 * (0.0285 * target).exp()).clamp(30.0, 98.0) as f32,
        }
    }
}

pub fn search(
    reference: &Image,
    target: f64,
    max_probes: usize,
    original_bytes: SizeToBeat,
    icc: Option<&[u8]>,
) -> Result<SearchResult, Error> {
    search_as(OutputFormat::Jpeg, reference, target, max_probes, original_bytes, icc)
}

pub fn search_as(
    format: OutputFormat,
    reference: &Image,
    target: f64,
    max_probes: usize,
    original_bytes: SizeToBeat,
    icc: Option<&[u8]>,
) -> Result<SearchResult, Error> {
    search_files(format, reference, target, max_probes, original_bytes, |q| format.encode(reference, q, icc))
}

/// The search behind `search_as`, over files `encode` writes at a quality.
///
/// Each file is read back as `format` and scored against `reference`, and its
/// whole length is the size that counts. So a caller whose encode carries
/// more than the picture, a gain map beside it, is searched on the file it
/// will hand back and not on a stand-in for it.
fn search_files(
    format: OutputFormat,
    reference: &Image,
    target: f64,
    max_probes: usize,
    original_bytes: SizeToBeat,
    mut encode: impl FnMut(f32) -> Result<Vec<u8>, Error>,
) -> Result<SearchResult, Error> {
    if reference.shorter_side() < MIN_PERCEPTUAL_DIM {
        return Err(Error::TooSmall { shorter_side: reference.shorter_side() });
    }

    let (probes, best) = find_quality(format.predict_quality(target), target, max_probes, |q| {
        let data = encode(q)?;
        let decoded = format.decode_back(&data)?;
        Ok((score(reference, &decoded)?, data.len(), data))
    })?;

    match best {
        Some((chosen, data)) => {
            // An optimizer must never grow a file. A source that is already
            // compressed can require more bytes to match than it originally took.
            if let Some(limit) = original_bytes {
                if chosen.bytes >= limit {
                    return Err(Error::NoSmallerResult {
                        best_bytes: chosen.bytes,
                        original_bytes: limit,
                    });
                }
            }
            Ok(SearchResult { chosen, data, probes })
        }
        None => {
            let best_score = probes.iter().map(|p| p.score).fold(f64::MIN, f64::max);
            Err(Error::Unreachable { best_score })
        }
    }
}

/// What `find_quality` hands back: every probe it made, and the smallest
/// one that met the target with whatever the measurement kept for it.
type Found<D> = (Vec<Probe>, Option<(Probe, D)>);

/// Look for the lowest quality whose score meets `target`, in at most
/// `max_probes` measurements, opening at `first`.
///
/// `measure` encodes at a quality and returns the score, the size, and
/// whatever the caller wants kept for the probe that wins.
fn find_quality<D>(
    first: f32,
    target: f64,
    max_probes: usize,
    mut measure: impl FnMut(f32) -> Result<(f64, usize, D), Error>,
) -> Result<Found<D>, Error> {
    let mut probes: Vec<Probe> = Vec::new();
    let mut best: Option<(Probe, D)> = None;
    if !target.is_finite() || !first.is_finite() {
        return Ok((probes, best));
    }
    // The bracket spans the whole legal range and the prediction decides only
    // where to probe first. An earlier version narrowed the bracket to a window
    // around the prediction and meant to widen it on demand, but the widening
    // could never fire: it asked whether the first probe had landed at an edge,
    // and the first probe is the prediction, which sits in the middle by
    // construction. A picture needing a quality outside that window was refused
    // as unreachable, quoting a best score measured only inside a window the
    // search had never left. Spending the prediction on the opener rather than
    // on the bounds keeps the speed and drops the false refusal.
    let mut lo = 20.0f32;
    let mut hi = 98.0f32;
    let mut next = first;
    // Whether the last probe met the target, and how many probes running
    // have come out the same way without halving the bracket.
    let mut last_met = None::<bool>;
    let mut run = 0i32;

    for _ in 0..max_probes {
        let mut q = next.round().clamp(lo, hi);
        if probes.iter().any(|p| p.quality == q) {
            // Interpolation landed somewhere already measured. Bisect rather
            // than stop: the bracket can still be several points wide, and the
            // smallest satisfying encode may be inside it.
            let mid = ((lo + hi) / 2.0).round().clamp(lo, hi);
            if mid == q || probes.iter().any(|p| p.quality == mid) {
                break; // genuinely collapsed onto measured points
            }
            q = mid;
        }

        let (s, bytes, kept) = measure(q)?;
        let probe = Probe { quality: q, score: s, bytes };
        probes.push(probe.clone());

        let met = s >= target;
        let left = if met { q - lo } else { hi - q };
        let slow = left > (hi - lo) / 2.0;
        run = if last_met == Some(met) && slow { run + 1 } else { 1 };
        last_met = Some(met);
        if met {
            // Satisfies. Keep it if it is the smallest satisfying result so far.
            let better = best.as_ref().is_none_or(|(b, _)| probe.bytes < b.bytes);
            if better {
                best = Some((probe, kept));
            }
            hi = q;
        } else {
            lo = q;
        }

        if hi - lo <= 1.0 {
            // The bracket opens on the two ends of the range, and neither
            // has been measured until a probe lands on it. With nothing
            // satisfying yet the top end is the one quality left that might;
            // otherwise the bottom end may be a smaller file still.
            let measured = |q: f32| probes.iter().any(|p| p.quality == q);
            next = if best.is_none() { hi } else { lo };
            if measured(next) {
                break;
            }
            continue;
        }

        // Interpolate once the target is bracketed. Before that the two
        // directions are not symmetric, and treating them the same is what made
        // the old search refuse images it could have encoded.
        //
        // With nothing satisfying yet, go straight to the ceiling. Whether the
        // target is reachable at all is the only question outstanding, one probe
        // answers it, and creeping upward can exhaust the budget before arriving
        // — which turns a reachable target into a refusal just as surely as a
        // bracket that could not widen. With nothing failing yet there is already
        // an answer in hand and only its size is in question, so step down
        // gently and keep the interpolation accurate.
        const STEP: f32 = 8.0;
        next = match interpolate(&probes, lo, hi, target) {
            // A score that misses the target by a hair sits at the foot of a
            // long chord to the far end of the bracket, and the chord then
            // lands one step above it, again and again, until the budget is
            // gone with the bracket still wide and the only satisfying probe
            // far too high. So the step has a floor: one point, doubling each
            // time a probe falls on the same side of the target as the last
            // without halving the bracket, measured from the end of the
            // bracket that just moved. A chord that is closing in at least as
            // fast as bisection would is left alone.
            Some(between) => {
                let least = 2f32.powi(run - 1);
                let strode = if met { between.min(hi - least) } else { between.max(lo + least) };
                strode.clamp(lo + 1.0, hi - 1.0)
            }
            None if best.is_none() => hi,
            None => (q - STEP).max(lo),
        };
    }
    Ok((probes, best))
}

/// Where the chord between the probes at the two ends of the bracket
/// crosses the target: nothing until both ends have been measured. The ends
/// are used, and not the two scores nearest the target, because a score
/// that falls as quality rises can put the nearest scores outside the
/// bracket.
fn interpolate(probes: &[Probe], lo: f32, hi: f32, target: f64) -> Option<f32> {
    let at = |q: f32| probes.iter().find(|p| p.quality == q);
    let (b, a) = (at(lo)?, at(hi)?);
    if (a.score - b.score).abs() < f64::EPSILON {
        return None;
    }
    let t = (target - b.score) / (a.score - b.score);
    Some((b.quality as f64 + t * (a.quality - b.quality) as f64) as f32)
}

/// How hard to work.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    /// Encode once at a fixed quality and evaluate no metric. ImageOptim's speed.
    Fast,
    /// Search for the smallest file meeting a perceptual target.
    Quality,
    /// Remove metadata without touching the pixels. The result is
    /// pixel-identical to the input and usually only slightly smaller.
    Strip,
}

/// What became of a high dynamic range photograph's gain map.
///
/// Reported on every result so that losing the extra range is never something a
/// file does quietly. A picture that comes back flat on the display it was taken
/// for should say so.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Hdr {
    /// The source carried no gain map.
    Absent,
    /// The source carried one and the output carries it too.
    Preserved,
    /// The source carried one and the output does not.
    Dropped,
}

/// The outcome of optimizing one file.
pub struct Optimized {
    pub data: Vec<u8>,
    /// Every encode the search measured, in the order it took them. Empty on
    /// the paths that do no searching. Carried so the command line harness can
    /// report a search without running its own copy of one.
    pub probes: Vec<Probe>,
    /// Absent in fast mode, and for images too small to score.
    pub score: Option<f64>,
    /// The encoder quality the written file was made at: the chosen probe's
    /// after a search, the fixed quality in fast mode. Absent where no quality
    /// setting applies, which is PNG, PDF, Strip and lossless WebP. A search
    /// can measure two probes at the same score, so the chosen one is named
    /// here rather than left for a reader to find by matching scores.
    pub quality: Option<f32>,
    pub hdr: Hdr,
    /// True when the colour count was reduced. PNG's lossy mode is a palette
    /// reduction rather than a quality dial, and it is on by default, so a file
    /// can come back visibly changed with no score to show for it.
    pub quantized: bool,
    pub original_bytes: usize,
    pub converted_from: Option<&'static str>,
    /// Files attached inside a PDF, kept as they were: no mode reads them.
    /// Zero for every other format.
    pub attachments: usize,
    /// JavaScript actions removed from a PDF. Zero for every other format.
    pub scripts: usize,
    /// Quality was asked for, but the picture (or a picture inside a PDF) has
    /// more than `max_quality_pixels()`, so it was encoded once at the fixed
    /// quality instead of searched.
    pub quality_fallback: bool,
}

/// Strip, knowing what kind of file the bytes came from. `type_hint` is the
/// file's type identifier as macOS names it from its extension, such as
/// `com.nikon.raw-image`.
///
/// A camera raw keeps what it is read by, in its Make and Model and its maker
/// notes, beside the camera's own details, so stripping one can leave pixels
/// that nothing will develop. On macOS the original and the stripped copy are
/// both opened as that kind of raw, and when only the original opens the file
/// is refused. A raw that cannot be checked that way, because macOS does not
/// open it as a raw, there is no macOS or no type was given, is refused unless
/// it is a DNG. Strip through `optimize` is this with no type.
pub fn strip_typed(bytes: &[u8], type_hint: Option<&str>) -> Result<Optimized, Error> {
    // A PDF says who wrote it, with what, and when, in its info dictionary
    // and again in an XMP packet. Both go; the pages are untouched.
    if pdf::is_pdf(bytes) {
        let r = pdf::rewrite(bytes, Mode::Strip, 0.0, 0.0, 0, None)?;
        if r.metadata_removed == 0 {
            // A location inside an attached file would still be there, so
            // "nothing to remove" would be the wrong claim.
            if r.attachments > 0 {
                return Err(Error::AttachmentsUnread { attachments: r.attachments });
            }
            return Err(Error::NothingToRemove);
        }
        // A rewritten document is not always smaller: one its writer had
        // packed tighter than this can, or one with little to lose, comes
        // back larger. A larger result is refused as it is for every
        // other format, and the original stands.
        if r.data.len() >= bytes.len() {
            return Err(Error::StripWouldGrow {
                best_bytes: r.data.len(),
                original_bytes: bytes.len(),
            });
        }
        return Ok(Optimized {
            data: r.data,
            probes: Vec::new(),
            score: None,
            quality: None,
            hdr: Hdr::Absent,
            quantized: false,
            original_bytes: bytes.len(),
            converted_from: None,
            attachments: r.attachments,
            scripts: r.scripts,
            quality_fallback: r.quality_fallback,
        });
    }

    // A HEIF is stripped by destroying its metadata where it lies rather
    // than cutting it out, so the result is exactly as long as the input.
    // Whether anything was removed is answered by how much was destroyed,
    // not by the file having shrunk.
    if gif::is_gif(bytes) {
        let (stripped, wiped) = gif::strip_gif(bytes)
            .ok_or_else(|| Error::Decode("this GIF is not laid out as expected".into()))?;
        if wiped == 0 {
            return Err(Error::NothingToRemove);
        }
        return Ok(Optimized {
            data: stripped,
            probes: Vec::new(),
            score: None,
            quality: None,
            hdr: Hdr::Absent,
            quantized: false,
            original_bytes: bytes.len(),
            converted_from: None,
            attachments: 0,
            scripts: 0,
            quality_fallback: false,
        });
    }

    // A WebP is stripped by rebuilding its chunk chain, so unlike a HEIF the
    // metadata genuinely leaves and the file shrinks. Whether anything was
    // removed is still reported the same way, as the payload bytes dropped.
    if webp::is_webp(bytes) {
        let (stripped, wiped) = webp::strip_webp(bytes)
            .ok_or_else(|| Error::Decode("this WebP is not laid out as expected".into()))?;
        // An `EXIF` chunk holding only the orientation is dropped and
        // written back the same, so a second Strip is caught here.
        if wiped == 0 || stripped == bytes {
            return Err(Error::NothingToRemove);
        }
        return Ok(Optimized {
            data: stripped,
            probes: Vec::new(),
            score: None,
            quality: None,
            hdr: Hdr::Absent,
            quantized: false,
            original_bytes: bytes.len(),
            converted_from: None,
            attachments: 0,
            scripts: 0,
            quality_fallback: false,
        });
    }

    if heif::is_isobmff_image(bytes) || tiff::is_tiff(bytes) {
        let (stripped, wiped) = if heif::is_isobmff_image(bytes) {
            let container = heif::container_name(bytes);
            heif::strip_heif(bytes).ok_or_else(|| {
                Error::Decode(format!("this {container} is not laid out as expected"))
            })?
        } else {
            tiff::strip_tiff_checked(bytes).map_err(|refused| match refused {
                tiff::Refused::Preview => Error::PreviewMetadata,
                tiff::Refused::Layout => Error::Decode("this TIFF is not laid out as expected".into()),
            })?
        };
        // Destroying metadata that an earlier Strip already destroyed
        // rewrites the same bytes, so a second Strip is caught here.
        if wiped == 0 || stripped == bytes {
            return Err(Error::NothingToRemove);
        }
        if tiff::is_tiff(bytes) {
            raw_check(bytes, &stripped, type_hint)?;
        }
        return Ok(Optimized {
            data: stripped,
            probes: Vec::new(),
            score: None,
            quality: None,
            hdr: Hdr::Absent,
            quantized: false,
            original_bytes: bytes.len(),
            converted_from: None,
            attachments: 0,
            scripts: 0,
            quality_fallback: false,
        });
    }

    let (stripped, hdr) = if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        (png::strip_png(bytes), Hdr::Absent)
    } else {
        match strip_jpeg_file(bytes, extract_orientation(bytes))? {
            Some((file, hdr)) => (Some(file), hdr),
            None => (None, Hdr::Absent),
        }
    };
    let stripped = stripped.ok_or_else(|| Error::Decode("not a JPEG or PNG".into()))?;

    if stripped == bytes {
        return Err(Error::NothingToRemove);
    }
    // Something came out but the file did not shrink: the orientation
    // block written back can outweigh a very small amount removed.
    if stripped.len() >= bytes.len() {
        return Err(Error::StripWouldGrow {
            best_bytes: stripped.len(),
            original_bytes: bytes.len(),
        });
    }
    Ok(Optimized {
        data: stripped,
        probes: Vec::new(),
        score: None,
        quality: None,
        hdr,
        quantized: false,
        original_bytes: bytes.len(),
        converted_from: None,
        attachments: 0,
        scripts: 0,
        quality_fallback: false,
    })
}

#[cfg(target_os = "macos")]
fn raw_check(original: &[u8], stripped: &[u8], type_hint: Option<&str>) -> Result<(), Error> {
    raw_check_with(original, stripped, type_hint.map(|hint| move |b: &[u8]| imageio::opens_as_raw(b, hint)))
}

#[cfg(not(target_os = "macos"))]
fn raw_check(original: &[u8], stripped: &[u8], _type_hint: Option<&str>) -> Result<(), Error> {
    raw_check_with(original, stripped, None::<fn(&[u8]) -> bool>)
}

/// `opens` says whether bytes open as the raw the file is named as, where
/// something can. When it opens the original, the stripped copy has to open
/// too. Otherwise nothing has checked the strip, and a camera raw other than
/// a DNG is refused.
fn raw_check_with(original: &[u8], stripped: &[u8], opens: Option<impl Fn(&[u8]) -> bool>) -> Result<(), Error> {
    if let Some(opens) = opens {
        if opens(original) {
            return if opens(stripped) { Ok(()) } else { Err(Error::RawUnopenable { checked: true }) };
        }
    }
    if tiff::is_camera_raw(original) {
        Err(Error::RawUnopenable { checked: false })
    } else {
        Ok(())
    }
}

/// Optimize an encoded image, dispatching on its format.
///
/// This is the single entry point. The command line harness and the C API both
/// call it, so the application cannot drift away from what the CLI measures.
pub fn optimize(
    bytes: &[u8],
    mode: Mode,
    target: f64,
    fixed_quality: f32,
    png_min_quality: Option<u8>,
    max_probes: usize,
    max_dimension: Option<u32>,
) -> Result<Optimized, Error> {
    optimize_as(
        bytes,
        OutputFormat::Jpeg,
        mode,
        target,
        fixed_quality,
        png_min_quality,
        max_probes,
        max_dimension,
    )
}

/// Optimize, writing a format the caller names.
///
/// `optimize` is this with JPEG, which is what the application asks for and all
/// it has ever asked for. Naming another format is a conversion the caller has
/// decided on, so the result goes beside the original like any other conversion
/// and nothing is replaced.
#[expect(clippy::too_many_arguments, reason = "mirrors the C entry point squint_optimize_as, one argument per caller setting")]
pub fn optimize_as(
    bytes: &[u8],
    format: OutputFormat,
    mode: Mode,
    target: f64,
    fixed_quality: f32,
    png_min_quality: Option<u8>,
    max_probes: usize,
    max_dimension: Option<u32>,
) -> Result<Optimized, Error> {
    let settings = Settings { mode, target, fixed_quality, png_min_quality, max_probes, max_dimension };
    optimize_within(bytes, format, &settings, max_quality_pixels())
}

/// What a caller asked `optimize_as` for, carried as one value.
#[derive(Clone, Copy)]
struct Settings {
    mode: Mode,
    target: f64,
    fixed_quality: f32,
    png_min_quality: Option<u8>,
    max_probes: usize,
    max_dimension: Option<u32>,
}

/// `optimize_as`, with the largest picture a quality search may take on named
/// rather than taken from `max_quality_pixels()`.
fn optimize_within(bytes: &[u8], format: OutputFormat, settings: &Settings, quality_pixels: usize) -> Result<Optimized, Error> {
    let Settings { mode, target, fixed_quality, png_min_quality, max_probes, max_dimension } = *settings;
    if mode == Mode::Strip {
        return strip_typed(bytes, None);
    }

    // An SVG is not refused here. It rasterizes in `Source::open` and comes
    // back with `converted_from` set, exactly as a HEIC does. What must not
    // happen is the result landing on top of the drawing, and that is the
    // caller's to prevent: the engine cannot see where its output will go.

    // A GIF is a palette format with frames and squint has no GIF encoder, so
    // Strip above is the only mode that reads one.
    if gif::is_gif(bytes) {
        return Err(Error::ReadOnlyFormat { format: "GIF" });
    }

    if tiff::is_tiff(bytes) {
        return Err(Error::ReadOnlyFormat { format: "TIFF" });
    }

    // A still WebP is re-encoded as a JPEG, exactly as a HEIC is, and arrives
    // through `Source::open` below with `converted_from` set. An animation has
    // no encoder here and is refused before it reaches a decoder that would
    // hand back its first frame and nothing else, which is the same reason a
    // GIF is refused above.
    if webp::is_webp(bytes) && webp::is_animated(bytes) {
        return Err(Error::ReadOnlyFormat { format: "WebP" });
    }

    // An animated PNG, for the same reason: every path below would keep its
    // first frame and report a smaller file.
    if png::is_animated(bytes) {
        return Err(Error::ReadOnlyFormat { format: "animated PNG" });
    }

    // The ISOBMFF spelling of the same thing. `Source::open` refuses these too,
    // but the refusal belongs beside the other formats that cannot be
    // re-encoded, where a reader looking for what squint will not convert finds
    // the whole list in one place.
    if heif::is_image_sequence(bytes) {
        return Err(Error::ReadOnlyFormat { format: heif::container_name(bytes) });
    }

    // A PDF is not a picture and never becomes one: it is rewritten as itself,
    // with the pictures inside it re-encoded in place. Naming another format
    // for one is refused rather than quietly ignored.
    if pdf::is_pdf(bytes) {
        if format != OutputFormat::Jpeg {
            return Err(Error::ReadOnlyFormat { format: "PDF" });
        }
        let r = pdf::rewrite(
            bytes,
            mode,
            target,
            fixed_quality,
            max_probes,
            Some(pdf::DEFAULT_MAX_DPI),
        )?;
        if r.data.len() >= bytes.len() {
            return Err(Error::NoSmallerResult {
                best_bytes: r.data.len(),
                original_bytes: bytes.len(),
            });
        }
        return Ok(Optimized {
            data: r.data,
            probes: Vec::new(),
            score: None,
            quality: None,
            hdr: Hdr::Absent,
            quantized: false,
            original_bytes: bytes.len(),
            converted_from: None,
            attachments: r.attachments,
            scripts: r.scripts,
            quality_fallback: r.quality_fallback,
        });
    }

    // A PNG asked for as a PNG stays one. A PNG asked for as something else is
    // a conversion like any other and goes through the decode path below.
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) && format == OutputFormat::Jpeg {
        let effort = match mode {
            Mode::Quality => png::Effort::Thorough,
            // Strip returns before reaching here; Fast must not pay the
            // thorough preset, which costs an order of magnitude for a few
            // percent.
            Mode::Fast | Mode::Strip => png::Effort::Quick,
        };
        let r = png::optimize_png_within(
            bytes,
            png_min_quality,
            (mode == Mode::Quality).then_some(target),
            effort,
            max_dimension,
            quality_pixels,
        )?;
        return Ok(Optimized {
            data: r.data,
            probes: Vec::new(),
            score: r.score,
            quality: None,
            hdr: Hdr::Absent,
            quantized: r.quantized,
            original_bytes: bytes.len(),
            converted_from: None,
            attachments: 0,
            scripts: 0,
            quality_fallback: r.quality_fallback,
        });
    }

    let src = Source::open(bytes, max_dimension)?;
    // A format the caller named is a conversion just as much as a HEIC arriving
    // for re-encoding is, and the file it produces is a different kind of thing
    // from the one it read. Naming what it came from needs the input's own name,
    // which `Source` supplies only for the formats it converts; a JPEG and a PNG
    // are read as themselves and say nothing.
    let converted_from = src.converted_from.or(if format == OutputFormat::Jpeg {
        None
    } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
        Some("PNG")
    } else {
        Some("JPEG")
    });
    // Nothing is being replaced when the format changes, so there is no size
    // to beat. Decided once, here, so that every mode answers the same way.
    //
    // A format the caller named is the exception. A HEIC or an SVG is converted
    // because it cannot be re-encoded as itself, and a raster of a drawing is
    // legitimately larger than the few hundred bytes the drawing took; asking
    // for AVIF or WebP is asking for a smaller file of the same picture, and
    // one that came out larger did not do what was asked. This is what refuses
    // a photograph encoded as lossless WebP, without anything here having to
    // guess what a picture is of.
    let size_to_beat: SizeToBeat = if format != OutputFormat::Jpeg {
        Some(bytes.len())
    } else {
        converted_from.is_none().then_some(bytes.len())
    };
    let orientation = src.orientation;
    let image = src.image;
    let icc = src.icc;

    // Decided on the picture as decoded, after any cap on its size, since that
    // is what the search would hold.
    let quality_fallback = mode == Mode::Quality && image.width.saturating_mul(image.height) > quality_pixels;
    let mode = if quality_fallback { Mode::Fast } else { mode };

    // A JPEG photograph with a gain map, rewritten in place at its own size,
    // keeps the map, and so does a photograph converted to AVIF at its own
    // size. Email and Social copies and capped pictures do not: they are made
    // to be sent somewhere small, and the original beside them keeps its range.
    #[cfg(target_os = "macos")]
    if max_dimension.is_none() {
        let hdr = HdrSource { bytes, orientation };
        if format == OutputFormat::Jpeg
            && converted_from.is_none()
            && gainmap::extract(bytes).is_some_and(|found| found.has_gain_map)
        {
            let mut r = hdr_kept(&hdr, None, &image, icc.as_deref(), mode, target, fixed_quality, max_probes, size_to_beat)?;
            r.quality_fallback = quality_fallback;
            return Ok(r);
        }
        if format == OutputFormat::Avif && (has_gain_map(bytes) || src.has_gain_map) {
            // A map that cannot be carried, or that the system will not write,
            // is not a reason to refuse the conversion: the picture is written
            // without it below and the result says the range was removed. It
            // is made ready before anything is searched, so a map that cannot
            // be carried costs no search.
            if let Ok(map) = imageio::gain_map_for_avif(bytes, orientation, image.width, image.height) {
                match hdr_kept(&hdr, Some(&map), &image, icc.as_deref(), mode, target, fixed_quality, max_probes, size_to_beat) {
                    Ok(mut r) => {
                        r.quality_fallback = quality_fallback;
                        r.converted_from = converted_from;
                        return Ok(r);
                    }
                    Err(Error::Encode(_)) => {}
                    Err(e) => return Err(e),
                }
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = orientation;

    let (data, score, probes, quality) = match mode {
        // Strip is handled above and never reaches this match.
        Mode::Fast | Mode::Strip => {
            let quality = format.searchable().then_some(fixed_quality);
            (format.encode(&image, fixed_quality, icc.as_deref())?, None, Vec::new(), quality)
        }
        // A lossless format has one outcome, so there is nothing to search for:
        // probing would encode the same file repeatedly and score it 100 each
        // time. It is encoded once and reported without a score, because a
        // number that is always the same measures nothing.
        Mode::Quality if !format.searchable() => {
            (format.encode(&image, fixed_quality, icc.as_deref())?, None, Vec::new(), None)
        }
        Mode::Quality => {
            // The ceiling is JPEG's. AVIF was measured past it, so applying the
            // same number to both would refuse a target this encoder can reach.
            if format == OutputFormat::Jpeg && target > JPEG_SCORE_CEILING {
                return Err(Error::Unreachable { best_score: JPEG_SCORE_CEILING });
            }
            let r = search_as(format, &image, target, max_probes, size_to_beat, icc.as_deref())?;
            (r.data, Some(r.chosen.score), r.probes, Some(r.chosen.quality))
        }
    };

    // Reached by a copy, a capped picture, a conversion to JPEG or WebP, or a
    // picture with no map. A map is carried only by `hdr_kept`, which needs
    // the system encoder and the source's own layout; here the picture was
    // turned upright and written without one, and that is reported as dropped
    // rather than lost quietly.
    let hdr = if has_gain_map(bytes) || src.has_gain_map { Hdr::Dropped } else { Hdr::Absent };

    // Checked on the finished file rather than the picture alone: carrying the
    // gain map costs bytes, and an optimizer must never grow a file.
    if let Some(limit) = size_to_beat {
        if data.len() >= limit {
            return Err(Error::NoSmallerResult {
                best_bytes: data.len(),
                original_bytes: limit,
            });
        }
    }
    Ok(Optimized {
        data,
        probes,
        score,
        quality,
        hdr,
        quantized: false,
        original_bytes: bytes.len(),
        converted_from,
        attachments: 0,
        scripts: 0,
        quality_fallback,
    })
}

/// The EXIF orientation that undoes another. Orientations 6 and 8 are quarter
/// turns in opposite directions; every other one undoes itself.
#[cfg_attr(not(target_os = "macos"), allow(dead_code, reason = "only the macOS Image I/O path calls it"))]
fn inverse_orientation(orientation: u16) -> u16 {
    match orientation {
        6 => 8,
        8 => 6,
        o => o,
    }
}

/// The source a kept gain map is copied from, and how its pixels were laid out.
#[cfg(target_os = "macos")]
struct HdrSource<'a> {
    bytes: &'a [u8],
    orientation: u16,
}

/// Write a photograph at its own size, keeping its gain map: a JPEG rewritten
/// in place, or, given a map made ready for it, any photograph converted to
/// AVIF.
///
/// The system encoder writes the whole file and copies the map across from the
/// source, as `imageio::encode_jpeg_with_gain_map` explains. The map is laid out
/// the way the source's pixels were, so a JPEG is turned back to that layout
/// and the orientation is written as a tag rather than applied.
///
/// A JPEG is searched with the map attached to every probe, because the system
/// writes a different picture beside a map than it writes alone
/// (`imageio::encode_jpeg_with`), and the probe chosen is the file returned.
/// An AVIF is searched without the map and has it attached once, to the encode
/// chosen: there the picture beside the map was measured identical, sample for
/// sample, to the one written alone.
#[cfg(target_os = "macos")]
#[expect(clippy::too_many_arguments, reason = "the search settings optimize_as received, passed through unchanged")]
fn hdr_kept(
    source: &HdrSource,
    avif_map: Option<&imageio::GainMap>,
    upright: &Image,
    icc: Option<&[u8]>,
    mode: Mode,
    target: f64,
    fixed_quality: f32,
    max_probes: usize,
    size_to_beat: SizeToBeat,
) -> Result<Optimized, Error> {
    let avif = avif_map.is_some();
    // A JPEG keeps the source's layout and a tag that says how to turn it; an
    // AVIF is written upright with the map turned to match, for the reason
    // `imageio::encode_avif_with_gain_map` gives.
    let laid = if avif {
        Image { pixels: upright.pixels.clone(), width: upright.width, height: upright.height }
    } else {
        let back = inverse_orientation(source.orientation);
        let (pixels, width, height) = oriented(&upright.pixels, upright.width, upright.height, back);
        Image { pixels, width, height }
    };

    let kept = |data, quality, score, probes| Optimized {
        data,
        probes,
        score,
        quality: Some(quality),
        hdr: Hdr::Preserved,
        quantized: false,
        original_bytes: source.bytes.len(),
        converted_from: None,
        attachments: 0,
        scripts: 0,
        quality_fallback: false,
    };

    let (quality, score, probes) = match mode {
        Mode::Quality if !avif => {
            if target > JPEG_SCORE_CEILING {
                return Err(Error::Unreachable { best_score: JPEG_SCORE_CEILING });
            }
            let map = imageio::gain_map_for_jpeg(source.bytes)?;
            let orientation = source.orientation.max(1);
            let r = search_files(OutputFormat::JpegSystem, &laid, target, max_probes, size_to_beat, |q| {
                imageio::encode_jpeg_with(&laid, q, icc, orientation, &map)
            })?;
            return Ok(kept(r.data, r.chosen.quality, Some(r.chosen.score), r.probes));
        }
        Mode::Quality => {
            // No ceiling is applied: AVIF was measured past JPEG's.
            let r = search_as(OutputFormat::Avif, &laid, target, max_probes, size_to_beat, icc)?;
            (r.chosen.quality, Some(r.chosen.score), r.probes)
        }
        // AVIF is written by the system encoder with or without a map, so the
        // fixed quality means here what it means everywhere else.
        _ if avif => (fixed_quality, None, Vec::new()),
        // Fast measures nothing, so the fixed quality is carried across to the
        // system encoder's scale: mozjpeg at 75 scored 77.0 on the photograph
        // the curve above was fitted to, and the system encoder at 50 scored
        // 79.2, so two thirds of the mozjpeg figure lands just above it.
        _ => ((fixed_quality * 2.0 / 3.0).clamp(20.0, 98.0), None, Vec::new()),
    };

    let data = match avif_map {
        Some(map) => imageio::encode_avif_with_gain_map(&laid, quality, icc, map)?,
        None => imageio::encode_jpeg_with_gain_map(&laid, quality, icc, source.orientation.max(1), source.bytes)?,
    };
    if let Some(limit) = size_to_beat {
        if data.len() >= limit {
            return Err(Error::NoSmallerResult { best_bytes: data.len(), original_bytes: limit });
        }
    }
    Ok(kept(data, quality, score, probes))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-page little-endian TIFF of 16 pixel bytes with a camera maker
    /// to strip, Photometric `photometric`, and `extra` entries.
    fn raw_like(photometric: u32, extra: &[(u16, u16, u32, u32)]) -> Vec<u8> {
        const MAKE: &[u8] = b"Acme Camera Co\0";
        let mut out = b"II\x2A\x00\0\0\0\0".to_vec();
        out.extend_from_slice(MAKE);
        let pixels = out.len() as u32;
        out.extend_from_slice(&[0xAA; 16]);
        let mut entries = vec![
            (0x0106u16, 3u16, 1u32, photometric),
            (0x010F, 2, MAKE.len() as u32, 8),
            (0x0111, 4, 1, pixels),
            (0x0117, 4, 1, 16),
        ];
        entries.extend_from_slice(extra);
        entries.sort_by_key(|e| e.0);
        let dir = out.len() as u32;
        out[4..8].copy_from_slice(&dir.to_le_bytes());
        out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
        for (tag, kind, count, value) in entries {
            for field in [&tag.to_le_bytes()[..], &kind.to_le_bytes(), &count.to_le_bytes(), &value.to_le_bytes()] {
                out.extend_from_slice(field);
            }
        }
        out.extend_from_slice(&0u32.to_le_bytes());
        out
    }

    /// A raw the system opened is refused only when the stripped copy does
    /// not open; one it could not open is judged as if nothing could check
    /// it, and refused when it is a camera raw other than a DNG.
    #[test]
    fn a_raw_is_refused_when_its_strip_broke_it_or_could_not_be_checked() {
        let raw = raw_like(32803, &[]);
        let dng = raw_like(32803, &[(0xC612, 1, 4, 0x0000_0401)]);
        let plain = raw_like(2, &[]);
        let stripped = b"stripped".as_slice();
        let both = |_: &[u8]| true;
        let neither = |_: &[u8]| false;
        let only_stripped = |b: &[u8]| b == stripped;
        for original in [&raw, &dng, &plain] {
            let only_original = |b: &[u8]| b == original.as_slice();
            assert!(raw_check_with(original, stripped, Some(both)).is_ok());
            assert!(matches!(
                raw_check_with(original, stripped, Some(only_original)),
                Err(Error::RawUnopenable { checked: true })
            ));
        }
        type Opens<'a> = Option<&'a dyn Fn(&[u8]) -> bool>;
        let unopened: [Opens; 3] = [Some(&neither), Some(&only_stripped), None];
        for opens in unopened {
            assert!(matches!(raw_check_with(&raw, stripped, opens), Err(Error::RawUnopenable { checked: false })));
            assert!(raw_check_with(&dng, stripped, opens).is_ok());
            assert!(raw_check_with(&plain, stripped, opens).is_ok());
        }
    }

    /// A camera raw that nothing here opens as a raw is refused untouched,
    /// and a DNG is stripped. A synthetic raw is not one macOS develops, so
    /// this holds there too.
    #[test]
    fn an_unchecked_camera_raw_is_refused_and_a_dng_is_stripped() {
        let raw = raw_like(32803, &[]);
        let dng = raw_like(32803, &[(0xC612, 1, 4, 0x0000_0401)]);
        let plain = raw_like(2, &[]);
        for hint in [None, Some("com.nikon.raw-image")] {
            assert!(matches!(strip_typed(&raw, hint), Err(Error::RawUnopenable { checked: false })), "{hint:?}");
            let out = strip_typed(&dng, hint).expect("a DNG strips");
            assert!(!out.data.windows(4).any(|w| w == b"Acme"), "the maker stayed with {hint:?}");
            assert!(strip_typed(&plain, hint).is_ok(), "a TIFF of ordinary pixels was refused with {hint:?}");
        }
    }

    /// macOS is asked by type, and a file it does not develop is not taken
    /// for one it does.
    #[cfg(target_os = "macos")]
    #[test]
    fn on_macos_a_raw_is_asked_about_by_its_type() {
        let raw = raw_like(32803, &[]);
        assert!(!imageio::opens_as_raw(&raw, "com.nikon.raw-image"));
        assert!(!imageio::opens_as_raw(b"not an image", "com.nikon.raw-image"));
        assert_eq!(imageio::type_for_extension("nef").as_deref(), Some("com.nikon.raw-image"));
        assert_eq!(imageio::type_for_extension("zzqqx"), None);
        assert_eq!(imageio::type_for_extension("a\0b"), None);
    }

    #[test]
    fn turning_by_an_orientation_and_its_inverse_is_no_turn() {
        // A 3x2 grid with every cell distinct, so any misplacement shows.
        let grid: Vec<u8> = (0..6).collect();
        for o in 1..=8u16 {
            let (turned, w, h) = oriented(&grid, 3, 2, o);
            let (back, bw, bh) = oriented(&turned, w, h, inverse_orientation(o));
            assert_eq!((bw, bh), (3, 2), "orientation {o} came back the wrong shape");
            assert_eq!(back, grid, "orientation {o} and its inverse did not cancel");
        }
    }

    #[test]
    fn a_format_is_named_by_what_it_writes() {
        for (name, want) in [
            ("jpeg", OutputFormat::Jpeg),
            ("jpg", OutputFormat::Jpeg),
            ("avif", OutputFormat::Avif),
            ("webp", OutputFormat::WebpLossless),
        ] {
            assert_eq!(OutputFormat::parse(name), Some(want), "{name} should be understood");
        }
        // A format squint can read but not write must not be accepted here: the
        // flag would be taken and then quietly produce something else.
        for name in ["tiff", "gif", "heic", "png", "", "AVIF"] {
            assert_eq!(OutputFormat::parse(name), None, "{name} is not written");
        }

        assert_eq!(OutputFormat::Jpeg.extension(), "jpg");
        assert_eq!(OutputFormat::Avif.extension(), "avif");
        assert_eq!(OutputFormat::WebpLossless.extension(), "webp");
    }

    #[test]
    fn a_stripped_pdf_is_never_larger_than_it_came() {
        use lopdf::{dictionary, Document, Object};

        // A long producer string, so that losing it is a shrink no layout
        // difference between two writers can hide.
        let mut doc = Document::with_version("1.5");
        let info = doc.add_object(dictionary! { "Producer" => Object::string_literal("Quartz PDFContext ".repeat(256)) });
        doc.trailer.set("Info", Object::Reference(info));
        let pages = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Pages".to_vec()), "Kids" => Object::Array(vec![]), "Count" => Object::Integer(0),
        });
        let catalog = doc.add_object(dictionary! {
            "Type" => Object::Name(b"Catalog".to_vec()), "Pages" => Object::Reference(pages),
        });
        doc.trailer.set("Root", Object::Reference(catalog));
        for i in 0..200 {
            doc.add_object(dictionary! {
                "Type" => Object::Name(b"Annot".to_vec()), "Contents" => Object::string_literal(format!("note {i}")),
            });
        }

        let mut plain = Vec::new();
        doc.save_to(&mut plain).unwrap();
        let r = optimize(&plain, Mode::Strip, 0.0, 0.0, None, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert!(r.data.len() < plain.len(), "stripping a plain file should shrink it");

        // Three objects written by hand with no room to spare. Losing a
        // one-letter producer cannot pay for the object stream and the
        // cross-reference stream the rewrite wraps everything in.
        let tiny = {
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
            out.push_str(&format!(
                "trailer<</Size {}/Root 1 0 R/Info 3 0 R>>\nstartxref\n{xref}\n%%EOF\n",
                objects.len() + 1
            ));
            out.into_bytes()
        };
        let rewritten = pdf::rewrite(&tiny, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(rewritten.metadata_removed, 1);
        assert!(
            rewritten.data.len() > tiny.len(),
            "test premise: rewriting {} hand-written bytes should come out larger, got {}",
            tiny.len(),
            rewritten.data.len()
        );
        match optimize(&tiny, Mode::Strip, 0.0, 0.0, None, 0, None) {
            Err(Error::StripWouldGrow { best_bytes, original_bytes }) => {
                assert_eq!(original_bytes, tiny.len());
                assert_eq!(best_bytes, rewritten.data.len());
            }
            Err(e) => panic!("{e}"),
            Ok(r) => panic!("a stripped PDF of {} bytes was handed back for one of {}", r.data.len(), tiny.len()),
        }
    }

    #[test]
    fn a_lossless_format_is_not_searched() {
        // Probing a lossless encoder measures the same file over and over and
        // scores it 100 every time, so the search must not be entered at all.
        assert!(!OutputFormat::WebpLossless.searchable());
        assert!(OutputFormat::Jpeg.searchable());
        assert!(OutputFormat::Avif.searchable());
    }

    #[test]
    fn a_pdf_is_never_written_as_a_picture_format() {
        // Refused before the document is even opened: a PDF is rewritten as
        // itself, and naming another format for one is a mistake to report
        // rather than a flag to drop.
        for format in [OutputFormat::Avif, OutputFormat::WebpLossless] {
            match optimize_as(b"%PDF-1.7\n", format, Mode::Fast, 80.0, 0.0, None, 0, None) {
                Err(Error::ReadOnlyFormat { format: "PDF" }) => {}
                Err(e) => panic!("{e}"),
                Ok(_) => panic!("a PDF was written as {format:?}"),
            }
        }
    }

    #[test]
    fn each_encoder_opens_the_search_on_its_own_curve() {
        // The opener only decides where to probe first, but a curve fitted to
        // the wrong encoder wastes the probe budget. AVIF needs a markedly
        // higher setting than JPEG for the same score, measured on a 12
        // megapixel photograph, and the two must not share a prediction.
        let jpeg = OutputFormat::Jpeg.predict_quality(80.0);
        let avif = OutputFormat::Avif.predict_quality(80.0);
        assert!(avif > jpeg, "AVIF opened at {avif}, JPEG at {jpeg}");
        for f in [OutputFormat::Jpeg, OutputFormat::Avif] {
            for target in [10.0, 50.0, 80.0, 95.0, 200.0] {
                let q = f.predict_quality(target);
                assert!((30.0..=98.0).contains(&q), "{f:?} opened at {q} for {target}");
            }
        }
    }

    /// A HEIC now decodes for re-encoding; a TIFF still does not, and must keep
    /// saying so in its own words rather than through a decoder's complaint.
    #[test]
    fn a_tiff_is_still_refused_for_re_encoding() {
        let mut tiff_bytes = vec![0u8; 32];
        tiff_bytes[0..4].copy_from_slice(&[b'I', b'I', 42, 0]);
        match optimize(&tiff_bytes, Mode::Fast, 80.0, 75.0, Some(70), 6, None) {
            Err(Error::ReadOnlyFormat { format: "TIFF" }) => {}
            Err(e) => panic!("expected ReadOnlyFormat TIFF, got {e:?}"),
            Ok(_) => panic!("expected ReadOnlyFormat TIFF, got a result"),
        }
    }

    /// A raw file whose embedded preview carries its own EXIF, as an iPhone
    /// ProRAW file's does with the GPS position in it, strips: the preview's
    /// EXIF is rewritten in place. So is the XMP of a gain map that carries
    /// more than its rendering parameters, and one whose parameters cannot
    /// be told from the rest is refused with its own message rather than as
    /// a TIFF laid out wrongly.
    #[test]
    fn a_tiff_whose_preview_carries_exif_strips_and_an_unclean_gain_map_is_cleaned_or_refused() {
        let tiff_with = |preview: &[u8]| {
            let mut tiff = vec![b'I', b'I', 42, 0, 0, 0, 0, 0];
            tiff.extend_from_slice(preview);
            let directory = tiff.len() as u32;
            tiff[4..8].copy_from_slice(&directory.to_le_bytes());
            tiff.extend_from_slice(&2u16.to_le_bytes());
            for (tag, kind, count, value) in [(0x0201u16, 4u16, 1u32, 8u32), (0x0202, 4, 1, preview.len() as u32)] {
                tiff.extend_from_slice(&tag.to_le_bytes());
                tiff.extend_from_slice(&kind.to_le_bytes());
                tiff.extend_from_slice(&count.to_le_bytes());
                tiff.extend_from_slice(&value.to_le_bytes());
            }
            tiff.extend_from_slice(&0u32.to_le_bytes());
            tiff
        };
        let mut exif = b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0 GPS 51.5074 N".to_vec();
        let mut preview = vec![0xFF, 0xD8, 0xFF, 0xE1];
        preview.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        preview.append(&mut exif);
        preview.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02, 0x11, 0xFF, 0xD9]);
        match optimize(&tiff_with(&preview), Mode::Strip, 0.0, 0.0, None, 0, None) {
            Ok(out) => assert!(!out.data.windows(7).any(|w| w == b"51.5074"), "the preview kept its location"),
            Err(e) => panic!("expected the preview cleaned, got {e:?}"),
        }
        let gain_map_xmp = b"http://ns.adobe.com/xap/1.0/\0<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\"><rdf:Description rdf:about=\"\" xmlns:HDRGainMap=\"http://ns.apple.com/HDRGainMap/1.0/\" xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\"><HDRGainMap:HDRGainMapVersion>65536</HDRGainMap:HDRGainMapVersion><xmp:CreatorTool>iPhone 12 Pro</xmp:CreatorTool></rdf:Description></rdf:RDF></x:xmpmeta>";
        let mut pair = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x11, 0xFF, 0xD9, 0xFF, 0xD8, 0xFF, 0xE1];
        pair.extend_from_slice(&((gain_map_xmp.len() + 2) as u16).to_be_bytes());
        pair.extend_from_slice(gain_map_xmp);
        pair.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02, 0x11, 0xFF, 0xD9]);
        let out = optimize(&tiff_with(&pair), Mode::Strip, 0.0, 0.0, None, 0, None)
            .unwrap_or_else(|e| panic!("expected the gain map's XMP rewritten, got {e:?}"));
        assert_eq!(out.data.len(), tiff_with(&pair).len(), "nothing in the file moved");
        assert!(!holds(&out.data, b"iPhone 12 Pro") && !holds(&out.data, b"CreatorTool"), "the camera's name was kept");
        assert!(holds(&out.data, b"<HDRGainMap:HDRGainMapVersion>65536</HDRGainMap:HDRGainMapVersion>"));

        let at = pair.windows(17).position(|w| w == b"<xmp:CreatorTool>").unwrap();
        pair.splice(at..at + 17 + 13 + 18, b"<HDRGainMap:Camera>12</HDRGainMap:Camera>".iter().copied());
        let length = (pair.len() - 13 - 7) as u16;
        pair[13..15].copy_from_slice(&length.to_be_bytes());
        let preview: &[u8] = &pair;
        match optimize(&tiff_with(preview), Mode::Strip, 0.0, 0.0, None, 0, None) {
            Err(Error::PreviewMetadata) => {}
            Err(e) => panic!("expected PreviewMetadata, got {e:?}"),
            Ok(_) => panic!("expected PreviewMetadata, got a result"),
        }
    }

    /// A 2 wide by 3 tall image whose pixels encode their own coordinates as
    /// `y * 10 + x`, so a transform can be checked by reading values back.
    fn coded() -> Image {
        let mut pixels = Vec::new();
        for y in 0..3u8 {
            for x in 0..2u8 {
                pixels.push([y * 10 + x, 0, 0]);
            }
        }
        Image { pixels, width: 2, height: 3 }
    }

    fn at(img: &Image, x: usize, y: usize) -> u8 {
        img.pixels[y * img.width + x][0]
    }

    #[test]
    fn orientation_1_is_a_no_op() {
        let mut img = coded();
        img.apply_orientation(1);
        assert_eq!((img.width, img.height), (2, 3));
        assert_eq!(at(&img, 0, 0), 0);
        assert_eq!(at(&img, 1, 2), 21);
    }

    #[test]
    fn orientation_3_rotates_180() {
        let mut img = coded();
        img.apply_orientation(3);
        assert_eq!((img.width, img.height), (2, 3));
        // The bottom right pixel becomes the top left.
        assert_eq!(at(&img, 0, 0), 21);
        assert_eq!(at(&img, 1, 2), 0);
    }

    #[test]
    fn orientation_6_rotates_90_clockwise() {
        let mut img = coded();
        img.apply_orientation(6);
        // Dimensions transpose.
        assert_eq!((img.width, img.height), (3, 2));
        // Rotating clockwise moves the bottom left corner to the top left.
        assert_eq!(at(&img, 0, 0), 20);
        assert_eq!(at(&img, 1, 0), 10);
        assert_eq!(at(&img, 2, 0), 0);
        assert_eq!(at(&img, 0, 1), 21);
    }

    #[test]
    fn orientation_8_rotates_90_counterclockwise() {
        let mut img = coded();
        img.apply_orientation(8);
        assert_eq!((img.width, img.height), (3, 2));
        // The top right corner moves to the top left.
        assert_eq!(at(&img, 0, 0), 1);
        assert_eq!(at(&img, 2, 1), 20);
    }

    #[test]
    fn out_of_range_orientation_is_ignored() {
        let mut img = coded();
        img.apply_orientation(99);
        assert_eq!((img.width, img.height), (2, 3));
        assert_eq!(at(&img, 0, 0), 0);
    }

    /// A picture wider than it is tall, so that a width and height read the
    /// wrong way round cannot describe the same pixels.
    fn gradient(width: usize, height: usize) -> Image {
        let pixels = (0..width * height)
            .map(|i| {
                let (x, y) = (i % width, i / width);
                [(x * 255 / width) as u8, (y * 255 / height) as u8, ((x * y) % 256) as u8]
            })
            .collect();
        Image { pixels, width, height }
    }

    /// The same picture with fixed noise of up to `amplitude` added to every
    /// channel.
    fn with_noise(image: &Image, amplitude: u8) -> Image {
        let mut state = 7u32;
        let pixels = image
            .pixels
            .iter()
            .map(|p| {
                p.map(|c| {
                    state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    let n = ((state >> 16) % (2 * u32::from(amplitude) + 1)) as i32 - i32::from(amplitude);
                    (i32::from(c) + n).clamp(0, 255) as u8
                })
            })
            .collect();
        Image { pixels, width: image.width, height: image.height }
    }

    /// An identical copy scores at the top of the scale, more noise scores
    /// lower than less, and pictures of different sizes are an error rather
    /// than a panic.
    #[test]
    fn the_score_ranks_damage_and_refuses_pictures_of_different_sizes() {
        let reference = gradient(192, 128);
        let identical = score(&reference, &gradient(192, 128)).unwrap();
        assert!(identical > 99.9, "an identical copy scored {identical}");

        let light = score(&reference, &with_noise(&reference, 3)).unwrap();
        let heavy = score(&reference, &with_noise(&reference, 40)).unwrap();
        assert!(light < identical, "light noise scored {light}, identical {identical}");
        assert!(heavy < light - 10.0, "heavy noise scored {heavy}, light {light}");

        let shorter = gradient(192, 127);
        assert!(matches!(score(&reference, &shorter), Err(Error::Metric(_))));
        assert!(matches!(score(&shorter, &reference), Err(Error::Metric(_))));
    }

    /// A real PNG large enough to score, with enough colours that reducing them
    /// is a measurable loss rather than a no-op.
    fn photographic_png(side: usize) -> Vec<u8> {
        let pixels = (0..side * side)
            .map(|i| {
                let (x, y) = (i % side, i / side);
                rgb::RGBA8::new(
                    (x * 255 / side) as u8,
                    (y * 255 / side) as u8,
                    ((x * y) % 256) as u8,
                    255,
                )
            })
            .collect();
        png::RgbaImage { pixels, width: side, height: side }.encode_png().unwrap()
    }

    /// A noisy photograph-like JPEG, so a fixed-quality re-encode of it is
    /// smaller and a search has something to measure.
    fn noisy_jpeg(side: usize) -> Vec<u8> {
        let mut state = 1u32;
        let pixels: Vec<u8> = (0..side * side * 3)
            .map(|i| {
                state = state.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                ((i % 256) as u8).wrapping_add((state >> 24) as u8 / 4)
            })
            .collect();
        encode_jpeg(&Image::from_rgb8(&pixels, side, side), 95.0, None).expect("encodes")
    }

    /// The size and score of a JPEG at every quality from 20 to 98, measured
    /// on forty photographs of 6 to 24 megapixels by encoding and scoring
    /// each one: what a search would see, without the encoding.
    const QUALITY_CURVES: &str = include_str!("../tests/fixtures/quality-curves.csv");

    /// Each photograph's curve, as (bytes, score) indexed by quality less 20.
    fn quality_curves() -> Vec<Vec<(usize, f64)>> {
        let mut curves: Vec<Vec<(usize, f64)>> = Vec::new();
        let mut last = "";
        for line in QUALITY_CURVES.lines().skip(1) {
            let field: Vec<&str> = line.split(',').collect();
            if field[0] != last {
                curves.push(Vec::new());
                last = field[0];
            }
            let quality: usize = field[1].parse().unwrap();
            let curve = curves.last_mut().unwrap();
            assert_eq!(quality, 20 + curve.len(), "{}: qualities out of order", field[0]);
            curve.push((field[2].parse().unwrap(), field[3].parse().unwrap()));
        }
        assert_eq!((curves.len(), curves[0].len()), (40, 79));
        curves
    }

    /// The search settles on the smallest file that meets the target, give
    /// or take two percent, in the six probes the application allows, and
    /// refuses nothing that some quality would have satisfied.
    ///
    /// A curve whose score falls back under the target above the smallest
    /// satisfying quality is left out: narrowing a bracket assumes a score
    /// that rises with quality, and no order of probes finds that one.
    #[test]
    fn the_search_finds_the_smallest_file_that_meets_the_target() {
        let (mut searched, mut probes_made) = (0, 0);
        for target in [70.0, 75.0, 80.0, 85.0, 90.0] {
            for (photo, curve) in quality_curves().iter().enumerate() {
                let passing = curve.iter().enumerate().filter(|(_, (_, s))| *s >= target);
                let Some((at, &(smallest, _))) = passing.min_by_key(|(_, (bytes, _))| *bytes) else { continue };
                if curve[at..].iter().any(|(_, s)| *s < target) {
                    continue;
                }
                let first = OutputFormat::Jpeg.predict_quality(target);
                let (probes, best) = find_quality(first, target, 6, |q| {
                    let (bytes, s) = curve[q as usize - 20];
                    Ok((s, bytes, ()))
                })
                .unwrap();
                let (chosen, ()) = best.unwrap_or_else(|| panic!("photo {photo} at {target}: refused"));
                assert!(
                    chosen.bytes as f64 <= smallest as f64 * 1.02,
                    "photo {photo} at {target}: quality {} is {} bytes where {smallest} would do; probes {:?}",
                    chosen.quality,
                    chosen.bytes,
                    probes.iter().map(|p| (p.quality, p.score)).collect::<Vec<_>>()
                );
                searched += 1;
                assert!(probes.len() <= 6, "photo {photo} at {target}: {} probes", probes.len());
                probes_made += probes.len();
            }
        }
        assert_eq!(searched, 174, "the fixture no longer covers what it did");
        assert!(probes_made <= searched * 5, "{probes_made} probes over {searched} searches");
    }

    /// A search over a made-up curve: the score at each quality, with a
    /// file that grows by a kilobyte a point.
    fn search_over(score_at: impl Fn(f32) -> f64, first: f32, target: f64) -> Found<()> {
        find_quality(first, target, 6, |q| Ok((score_at(q), 1000 * q as usize, ()))).unwrap()
    }

    /// The score at a quality, read off straight lines between measurements.
    fn along(measured: &[(f32, f64)], q: f32) -> f64 {
        let above = measured.iter().position(|(at, _)| *at >= q).unwrap_or(measured.len() - 1).max(1);
        let ((q0, s0), (q1, s1)) = (measured[above - 1], measured[above]);
        s0 + (s1 - s0) * f64::from((q - q0) / (q1 - q0))
    }

    /// The ends of the range are probed like any other quality: a target
    /// only the top quality meets is met, and the bottom quality is chosen
    /// when it will do.
    #[test]
    fn the_search_measures_the_ends_of_the_range_before_giving_up_on_them() {
        // Opening one below the top, where the score misses by a hair.
        let (probes, best) = search_over(|q| if q >= 98.0 { 87.0 } else { 86.0 }, 97.0, 86.3);
        assert_eq!(best.map(|(p, ())| p.quality), Some(98.0), "probes {probes:?}");
        // Everything satisfies, down to the bottom of the range.
        let (probes, best) = search_over(|_| 90.0, 37.0, 52.4);
        assert_eq!(best.map(|(p, ())| p.quality), Some(20.0), "probes {probes:?}");
        // Nothing satisfies, and the top was measured to find that out.
        let (probes, best) = search_over(|_| 10.0, 97.0, 86.3);
        assert!(best.is_none() && probes.iter().any(|p| p.quality == 98.0), "probes {probes:?}");
    }

    /// A chord that is already closing in is not pushed past the answer.
    /// The scores are a photograph's through the system encoder, whose
    /// opening guess for this target was thirty points low: the probes at
    /// 98, 50 and 42 all satisfy, each better than halving the bracket, and
    /// the quality just under 42 is the answer.
    #[test]
    fn a_search_that_is_converging_is_left_to_converge() {
        const MEASURED: [(f32, f64); 7] =
            [(31.0, 61.398), (38.0, 67.712), (40.0, 69.495), (41.0, 70.044), (42.0, 71.442), (50.0, 76.261), (98.0, 91.008)];
        let (probes, best) = search_over(|q| along(&MEASURED, q), 31.0, 70.0);
        assert_eq!(best.map(|(p, ())| p.quality), Some(41.0), "probes {probes:?}");
    }

    /// The search holds where the score falls as quality rises. The scores
    /// are a photograph's through the system encoder, which scores 98 below
    /// 92 and 92 below 90: the two scores nearest the target are then at 74
    /// and 98 whatever the bracket has narrowed to.
    #[test]
    fn the_chord_runs_between_the_ends_of_the_bracket() {
        const MEASURED: [(f32, f64); 9] = [
            (74.0, 86.449), (78.0, 88.123), (79.0, 88.561), (81.0, 89.253), (83.0, 90.134),
            (86.0, 91.141), (90.0, 92.103), (92.0, 91.523), (98.0, 91.078),
        ];
        let (probes, best) = search_over(|q| along(&MEASURED, q), 74.0, 90.0);
        assert_eq!(best.map(|(p, ())| p.quality), Some(83.0), "probes {probes:?}");
    }

    /// A target that is not a number is answered with no result.
    #[test]
    fn a_target_that_is_not_a_number_is_not_searched_for() {
        let (probes, best) = search_over(|_| 90.0, 60.0, f64::NAN);
        assert!(probes.is_empty() && best.is_none());
    }

    /// A 12 MP phone photograph (4032x3024) must stay searchable on an 8 GB
    /// Mac, and the budget must grow with memory rather than sit at one number.
    #[test]
    fn the_search_budget_scales_with_memory_and_keeps_a_phone_photo_searchable() {
        let phone = 4032 * 3024;
        let eight = quality_pixels_for_memory(8 << 30);
        assert!(eight > phone, "a 12 MP photo would not be searched on 8 GB ({eight})");
        assert!(eight < 20_000_000, "8 GB allows a search that would not fit ({eight})");
        assert!(quality_pixels_for_memory(16 << 30).abs_diff(2 * eight) <= 1, "16 GB is not twice 8 GB");
        if cfg!(target_os = "macos") {
            assert!(physical_memory().is_some(), "hw.memsize could not be read");
        }
        assert_eq!(max_quality_pixels(), quality_pixels_for_memory(physical_memory().unwrap_or(FALLBACK_MEMORY)));
    }

    /// A search's memory grows with the picture, about 300 bytes a pixel, and
    /// nothing bounded it: the decode limit let through a picture whose search
    /// would ask for tens of gigabytes. Above the budget, quality is encoded
    /// once at the fixed quality, and the result says so.
    #[test]
    fn a_picture_above_the_search_budget_is_encoded_once_and_says_so() {
        let quality = Settings {
            mode: Mode::Quality,
            target: 70.0,
            fixed_quality: 75.0,
            png_min_quality: Some(70),
            max_probes: 6,
            max_dimension: None,
        };
        let jpeg = noisy_jpeg(160);
        let over = optimize_within(&jpeg, OutputFormat::Jpeg, &quality, 159 * 160).unwrap_or_else(|e| panic!("{e}"));
        assert!(over.quality_fallback, "the result does not say the search was skipped");
        assert!(over.probes.is_empty(), "a picture over the budget was searched");
        assert_eq!((over.score, over.quality), (None, Some(75.0)), "not encoded as Fast encodes");
        let fast = optimize(&jpeg, Mode::Fast, 70.0, 75.0, Some(70), 6, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(over.data, fast.data, "the fallback is not what Fast writes");

        let within = optimize_within(&jpeg, OutputFormat::Jpeg, &quality, 160 * 160).unwrap_or_else(|e| panic!("{e}"));
        assert!(!within.quality_fallback);
        assert!(!within.probes.is_empty(), "a picture inside the budget was not searched");

        let png = photographic_png(160);
        let lossless = Settings { png_min_quality: None, ..quality };
        let over = optimize_within(&png, OutputFormat::Jpeg, &lossless, 159 * 160).unwrap_or_else(|e| panic!("{e}"));
        assert!(over.quality_fallback, "a PNG over the budget does not say so");
        assert_eq!(over.score, None, "a PNG over the budget was searched");
    }

    #[test]
    fn a_png_quality_search_meets_the_target_it_was_given() {
        let source = photographic_png(160);
        let r = png::optimize_png(&source, Some(70), Some(70.0), png::Effort::Quick, None)
            .expect("a reachable target");
        let score = r.score.expect("quality mode reports what it measured");
        assert!(score >= 70.0, "returned {score}, below the target it was given");
    }

    /// PNG can always leave the pixels alone, which scores 100 by construction,
    /// so a perceptual target on a PNG is never unreachable.
    #[test]
    fn a_png_target_no_reduction_can_meet_falls_back_to_leaving_the_pixels_alone() {
        let source = photographic_png(160);
        let r = png::optimize_png(&source, Some(70), Some(99.0), png::Effort::Quick, None)
            .expect("lossless always satisfies");
        assert!(!r.quantized, "colours were reduced despite a target none could meet");
        assert!(r.score.unwrap() >= 99.0);
    }

    #[test]
    fn a_png_too_small_to_score_is_refused_in_quality_mode() {
        let source = photographic_png(64);
        let refused = png::optimize_png(&source, Some(70), Some(80.0), png::Effort::Quick, None);
        assert!(matches!(refused, Err(Error::TooSmall { .. })));
    }

    /// A minimal PNG carrying one text chunk, which must not survive stripping.
    fn png_with_text() -> Vec<u8> {
        fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let mut c = Vec::new();
            c.extend_from_slice(&(data.len() as u32).to_be_bytes());
            c.extend_from_slice(kind);
            c.extend_from_slice(data);
            c.extend_from_slice(&[0, 0, 0, 0]); // CRC is not checked by the stripper
            c
        }
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend(chunk(b"IHDR", &[0; 13]));
        png.extend(chunk(b"tEXt", b"Comment\0secret location"));
        png.extend(chunk(b"iCCP", b"profile"));
        png.extend(chunk(b"IDAT", b"pixels"));
        png.extend(chunk(b"IEND", b""));
        png
    }

    #[test]
    fn stripping_a_png_removes_text_and_keeps_pixels_and_profile() {
        let out = png::strip_png(&png_with_text()).expect("valid png");
        assert!(!out.windows(4).any(|w| w == b"tEXt"), "text chunk survived");
        assert!(!out.windows(6).any(|w| w == b"secret"), "text payload survived");
        assert!(out.windows(4).any(|w| w == b"IDAT"), "pixels were dropped");
        assert!(out.windows(4).any(|w| w == b"iCCP"), "colour profile was dropped");
        assert!(out.len() < png_with_text().len());
    }

    #[test]
    fn stripping_rejects_input_that_is_not_a_png() {
        assert!(png::strip_png(b"not a png at all").is_none());
    }

    #[test]
    fn stripping_rejects_input_that_is_not_a_jpeg() {
        assert!(metadata::strip_jpeg(b"not a jpeg").is_none());
    }

    #[test]
    fn a_heif_stripped_twice_has_nothing_to_remove_the_second_time() {
        let (heif, _) = heif::tests::heif_with_exif();
        let strip = |b: &[u8]| optimize_as(b, OutputFormat::Jpeg, Mode::Strip, 0.0, 0.0, None, 0, None);

        let once = strip(&heif).expect("the EXIF item is removed");
        assert_ne!(once.data, heif);
        match strip(&once.data) {
            Err(Error::NothingToRemove) => {}
            Err(e) => panic!("expected NothingToRemove, got {e}"),
            Ok(_) => panic!("the second Strip reported something removed"),
        }
    }

    /// The output of a failed walk used to be returned as a success. Since the
    /// caller writes that over the original, every one of these refusals is a
    /// photograph not destroyed.
    #[test]
    fn a_png_that_does_not_walk_cleanly_is_refused_rather_than_truncated() {
        let good = png_with_text();

        // A chunk claiming to be longer than the file.
        let mut lying = good.clone();
        lying[8..12].copy_from_slice(&0xFFFF_u32.to_be_bytes());
        assert!(png::strip_png(&lying).is_none(), "a bad length must refuse");

        // Cut short, so the end marker never arrives.
        assert!(png::strip_png(&good[..good.len() - 4]).is_none(), "truncation must refuse");

        // Structurally walkable, but carrying no pixels.
        let mut headless = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        headless.extend_from_slice(&0u32.to_be_bytes());
        headless.extend_from_slice(b"IEND");
        headless.extend_from_slice(&[0, 0, 0, 0]);
        assert!(png::strip_png(&headless).is_none(), "a file with no pixels must refuse");
    }

    #[test]
    fn a_jpeg_whose_segment_length_is_wrong_is_refused_rather_than_truncated() {
        // A marker, an APP1 that lies about its length by one byte, then a scan.
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1, 0x00, 0x08];
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02, 0x11, 0x22, 0xFF, 0xD9]);
        assert!(metadata::strip_jpeg(&jpeg).is_some(), "the control must strip");

        let mut off_by_one = jpeg.clone();
        off_by_one[5] = 0x09; // the walk now lands one byte past the next marker
        assert!(metadata::strip_jpeg(&off_by_one).is_none());

        let mut runs_past_the_end = jpeg.clone();
        runs_past_the_end[4..6].copy_from_slice(&0xFF00_u16.to_be_bytes());
        assert!(metadata::strip_jpeg(&runs_past_the_end).is_none());
    }

    /// A primary and its secondaries joined by a Multi Picture Format index,
    /// each the smallest JPEG the stripper walks, one secondary per XMP packet
    /// given. The primary carries EXIF, so Strip always has something to remove.
    fn joined_with(secondary_xmp: &[&str]) -> Vec<u8> {
        joined_with_exif(b"Exif\0\0camera serial".to_vec(), secondary_xmp)
    }

    /// The same, with the primary's EXIF segment given.
    fn joined_with_exif(exif: Vec<u8>, secondary_xmp: &[&str]) -> Vec<u8> {
        let tiny = |segs: &[(u8, Vec<u8>)]| {
            let bare = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x11, 0x22, 0xFF, 0xD9];
            gainmap::insert_segments(&bare, segs).unwrap()
        };
        let xmp = |packet: &str| {
            (0xE1, [&b"http://ns.adobe.com/xap/1.0/\0"[..], packet.as_bytes()].concat())
        };
        let primary = tiny(&[(0xE1, exif)]);
        let secondaries: Vec<Vec<u8>> = secondary_xmp.iter().map(|p| tiny(&[xmp(p)])).collect();
        gainmap::attach(&primary, &secondaries, None).unwrap()
    }

    fn holds(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    /// A 640x480 picture drawn from arithmetic, written by Image I/O as a
    /// JPEG with a gain map (`tools/make-hdr-fixture.swift`).
    #[cfg(target_os = "macos")]
    const HDR_JPEG: &[u8] = include_bytes!("../tests/fixtures/hdr-gain-map.jpg");

    /// The score a quality search reports for a photograph that keeps its gain
    /// map is the score of the file it wrote, which meets the target, and the
    /// size it reports is that file's. The system writes a different picture
    /// beside a map than it writes alone, so a search that measured the
    /// picture alone reported a score the file did not have.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_quality_search_on_an_hdr_jpeg_measures_the_file_it_writes() {
        let reference = Source::open(HDR_JPEG, None).expect("the fixture opens").image;
        for target in [72.0, 80.0, 88.0] {
            let out = optimize(HDR_JPEG, Mode::Quality, target, 75.0, None, 6, None)
                .unwrap_or_else(|e| panic!("target {target}: {e}"));
            assert_eq!(out.hdr, Hdr::Preserved);
            assert!(gainmap::extract(&out.data).is_some_and(|found| found.has_gain_map), "the map is gone");
            assert!(out.data.len() < HDR_JPEG.len());

            let written = Image::decode(&out.data).expect("the result decodes");
            let measured = score(&reference, &written).expect("the result scores");
            let reported = out.score.expect("a quality search reports a score");
            assert!((measured - reported).abs() < 1e-6, "target {target}: reported {reported}, the file scores {measured}");
            assert!(measured >= target, "target {target}: the file scores {measured}");

            let chosen = out.probes.iter().find(|p| Some(p.quality) == out.quality).expect("the chosen probe is listed");
            assert_eq!(chosen.bytes, out.data.len(), "the chosen probe is not the file returned");
        }
    }

    /// A quality search to AVIF still measures the picture without its map
    /// and attaches the map once, to the encode it chose. That is sound for
    /// AVIF because the system writes the same picture with a map as without
    /// one, which this holds it to: the file written keeps the map, scores
    /// what the run reports, and meets the target. No quality or score is
    /// pinned, because the system's AVIF encoder differs between macOS
    /// versions.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_quality_search_to_avif_on_an_hdr_jpeg_scores_the_file_it_writes() {
        let reference = Source::open(HDR_JPEG, None).expect("the fixture opens").image;
        for target in [72.0, 80.0] {
            let out = optimize_as(HDR_JPEG, OutputFormat::Avif, Mode::Quality, target, 75.0, None, 6, None)
                .unwrap_or_else(|e| panic!("target {target}: {e}"));
            assert_eq!(out.hdr, Hdr::Preserved);

            let decoded = Source::open(&out.data, None).expect("the result decodes");
            assert!(decoded.has_gain_map, "the map is gone");
            let written = decoded.image;
            let measured = score(&reference, &written).expect("the result scores");
            let reported = out.score.expect("a quality search reports a score");
            assert!((measured - reported).abs() < 1e-6, "target {target}: reported {reported}, the file scores {measured}");
            assert!(measured >= target, "target {target}: the file scores {measured}");
        }
    }

    #[test]
    fn strip_keeps_a_gain_maps_parameters_from_either_vendor() {
        for packet in [heif::tests::IPHONE_JPEG_GAIN_MAP_XMP, heif::tests::ULTRA_HDR_GAIN_MAP_XMP] {
            let out = optimize(&joined_with(&[packet]), Mode::Strip, 0.0, 0.0, None, 0, None)
                .unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(out.hdr, Hdr::Preserved);
            assert!(holds(&out.data, packet.as_bytes()), "the map lost its parameters");
            assert!(!holds(&out.data, b"camera serial"));
        }
    }

    /// An iPhone applies its gain map by two values in the EXIF maker note.
    /// Strip writes those back, with the orientation, beside a gain map, and
    /// nothing else of the EXIF; without a gain map it writes neither.
    #[test]
    fn strip_keeps_the_maker_note_values_a_gain_map_is_applied_by() {
        let exif_of = |jpeg: &[u8]| {
            gainmap::segments(jpeg)
                .into_iter()
                .find(|(marker, _, payload)| *marker == 0xE1 && payload.starts_with(b"Exif\0\0"))
                .map(|(_, _, payload)| payload.to_vec())
        };
        let values = [(351_733, 100_000), (-12_345, 100_000)];
        let mut exif = heif::jpeg_exif_segment(values, 6);
        exif.extend_from_slice(b" camera serial");

        let with_map = joined_with_exif(exif.clone(), &[heif::tests::IPHONE_JPEG_GAIN_MAP_XMP]);
        let (out, hdr) = strip_jpeg_file(&with_map, 6).unwrap().expect("the file walks as a JPEG");
        assert_eq!(hdr, Hdr::Preserved);
        let kept = exif_of(&out).expect("an EXIF segment was written back");
        assert_eq!(heif::jpeg_headroom(&kept), Some(values));
        assert_eq!(extract_orientation(&out), 6);
        assert!(!holds(&out, b"camera serial"));
        assert_eq!(gainmap::extract(&out).map(|found| found.images.len()), Some(1), "the index still finds the map");

        let (upright, _) = strip_jpeg_file(&with_map, 1).unwrap().unwrap();
        assert_eq!(exif_of(&upright).and_then(|kept| heif::jpeg_headroom(&kept)), Some(values));

        let bare = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x11, 0x22, 0xFF, 0xD9];
        let alone = gainmap::insert_segments(&bare, &[(0xE1, exif)]).unwrap();
        let (out, hdr) = strip_jpeg_file(&alone, 1).unwrap().unwrap();
        assert_eq!(hdr, Hdr::Absent);
        assert_eq!(exif_of(&out), None, "a picture with no gain map kept part of its EXIF");

        // Nor beside a secondary that is not a gain map.
        let depth = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:exif="http://ns.adobe.com/exif/1.0/" exif:GPSLatitude="51,30.4N"/></rdf:RDF></x:xmpmeta>"#;
        let mut exif = heif::jpeg_exif_segment(values, 1);
        exif.extend_from_slice(b" camera serial");
        let (out, hdr) = strip_jpeg_file(&joined_with_exif(exif, &[depth]), 1).unwrap().unwrap();
        assert_eq!(hdr, Hdr::Absent);
        assert_eq!(exif_of(&out), None, "a picture with no gain map kept part of its EXIF");
    }

    /// A gain map whose XMP holds its parameters and more keeps the
    /// parameters and loses the rest.
    #[test]
    fn strip_keeps_only_the_parameters_of_a_gain_map_whose_xmp_says_where_it_was_taken() {
        let located = heif::tests::IPHONE_JPEG_GAIN_MAP_XMP.replace(
            "xmlns:apdi=",
            "xmlns:exif=\"http://ns.adobe.com/exif/1.0/\" exif:GPSLatitude=\"51,30.4N\" xmlns:apdi=",
        );
        let out = optimize(&joined_with(&[&located]), Mode::Strip, 0.0, 0.0, None, 0, None)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out.hdr, Hdr::Preserved);
        assert!(!holds(&out.data, b"GPSLatitude") && !holds(&out.data, b"51,30.4N"), "the location was kept");
        assert!(!holds(&out.data, b"camera serial"));
        assert_eq!(gainmap::extract(&out.data).map(|found| found.images.len()), Some(1));
        for kept in [
            &b"<apdi:AuxiliaryImageType>urn:com:apple:photo:2020:aux:hdrgainmap</apdi:AuxiliaryImageType>"[..],
            b"<apdi:NativeFormat>1278226488</apdi:NativeFormat>",
            b"<apdi:StoredFormat>1278226488</apdi:StoredFormat>",
            b"<HDRGainMap:HDRGainMapVersion>131072</HDRGainMap:HDRGainMapVersion>",
            b"<HDRGainMap:HDRGainMapHeadroom>2.839412</HDRGainMap:HDRGainMapHeadroom>",
        ] {
            assert!(holds(&out.data, kept), "the map lost a parameter");
        }
    }

    /// A gain map is unusable without its parameters, so one whose XMP holds
    /// a parameter that cannot be told from the rest is refused rather than
    /// written back flat.
    #[test]
    fn strip_refuses_a_gain_map_whose_parameters_cannot_be_told_from_the_rest() {
        let located = heif::tests::IPHONE_JPEG_GAIN_MAP_XMP.replace(
            "<apdi:NativeFormat>",
            "<HDRGainMap:Latitude>51.5</HDRGainMap:Latitude><apdi:NativeFormat>",
        );
        match optimize(&joined_with(&[&located]), Mode::Strip, 0.0, 0.0, None, 0, None) {
            Err(Error::Encode(m)) => assert!(m.contains("gain map"), "{m}"),
            Err(e) => panic!("refused for the wrong reason: {e}"),
            Ok(out) => panic!(
                "written, with the location {}",
                if holds(&out.data, b"Latitude") { "kept" } else { "removed" }
            ),
        }
    }

    /// A secondary whose bytes happen to match a gain map's markers but whose
    /// XMP names no rendering parameters at all is not refused: there is
    /// nothing in that packet a renderer needs, so it goes.
    #[test]
    fn strip_drops_xmp_that_holds_no_rendering_parameters_even_on_a_likely_gain_map() {
        let container = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:GContainer="http://ns.google.com/photos/1.0/container/" GContainer:Directory="depth map at home"/></rdf:RDF></x:xmpmeta>"#;
        let out = optimize(&joined_with(&[container]), Mode::Strip, 0.0, 0.0, None, 0, None)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(!holds(&out.data, b"depth map at home"), "the packet survived");
        assert_eq!(gainmap::extract(&out.data).map(|found| found.images.len()), Some(1));
    }

    /// Any other secondary has no use for XMP, so it loses the packet and
    /// keeps its place in the file.
    #[test]
    fn strip_removes_the_xmp_of_a_secondary_that_is_not_a_gain_map() {
        let located = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/"><rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#"><rdf:Description xmlns:exif="http://ns.adobe.com/exif/1.0/" exif:GPSLatitude="51,30.4N"/></rdf:RDF></x:xmpmeta>"#;
        let out = optimize(&joined_with(&[located]), Mode::Strip, 0.0, 0.0, None, 0, None)
            .unwrap_or_else(|e| panic!("{e}"));
        assert!(!holds(&out.data, b"GPSLatitude"), "the secondary kept its location");
        assert_eq!(gainmap::extract(&out.data).map(|found| found.images.len()), Some(1));
    }

    #[test]
    fn a_jpeg_with_no_end_marker_is_refused() {
        let jpeg = vec![0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x11, 0x22, 0x33];
        assert!(metadata::strip_jpeg(&jpeg).is_none());
    }

    /// One marker segment: FF, the marker, a big-endian length, the payload.
    fn segment(marker: u8, payload: &[u8]) -> Vec<u8> {
        let mut s = vec![0xFF, marker];
        s.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
        s.extend_from_slice(payload);
        s
    }

    const XMP_GPS: &[u8] =
        b"http://ns.adobe.com/xap/1.0/\0<exif:GPSLatitude>33,26.9N</exif:GPSLatitude>";

    /// A progressive JPEG carries several scans, and the format allows APPn and
    /// comment segments before any of them, not only before the first. Those
    /// used to be copied with the scan data, so the location survived a Strip.
    #[test]
    fn metadata_between_scans_is_removed() {
        let first_scan = [0x12, 0xFF, 0x00, 0x34, 0xFF, 0xD0, 0x56];
        let second_scan = [0x78, 0x9A];
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend(segment(0xC2, b"frame"));
        jpeg.extend(segment(0xDA, b"\x01\x01\x00"));
        jpeg.extend_from_slice(&first_scan);
        jpeg.extend(segment(0xE1, XMP_GPS));
        jpeg.extend(segment(0xFE, b"taken at home"));
        jpeg.extend(segment(0xC4, b"table"));
        jpeg.extend(segment(0xDA, b"\x01\x01\x00"));
        jpeg.extend_from_slice(&second_scan);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);

        let mut expected = vec![0xFF, 0xD8];
        expected.extend(segment(0xC2, b"frame"));
        expected.extend(segment(0xDA, b"\x01\x01\x00"));
        expected.extend_from_slice(&first_scan);
        expected.extend(segment(0xC4, b"table"));
        expected.extend(segment(0xDA, b"\x01\x01\x00"));
        expected.extend_from_slice(&second_scan);
        expected.extend_from_slice(&[0xFF, 0xD9]);

        assert_eq!(metadata::strip_jpeg(&jpeg).expect("walks cleanly"), expected);
    }

    /// An APPn segment between scans can hold a whole thumbnail JPEG, end marker
    /// included. Searching the scan data for the first FFD9 stopped there and
    /// wrote a picture with its later scans cut off.
    #[test]
    fn an_end_marker_inside_metadata_between_scans_does_not_cut_the_picture() {
        let mut thumbnail = b"Exif\0\0".to_vec();
        thumbnail.extend_from_slice(&[0xFF, 0xD8, 0x01, 0x02, 0xFF, 0xD9]);
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend(segment(0xDA, b"\x01\x01\x00"));
        jpeg.push(0x11);
        jpeg.extend(segment(0xE1, &thumbnail));
        jpeg.extend(segment(0xDA, b"\x01\x01\x00"));
        jpeg.extend_from_slice(&[0x22, 0xFF, 0xD9]);

        let out = metadata::strip_jpeg(&jpeg).expect("walks cleanly");
        assert!(out.ends_with(&[0x22, 0xFF, 0xD9]), "the second scan was cut off");
        assert!(!out.windows(4).any(|w| w == b"Exif"));
    }

    /// A single-scan file, restart markers and fill bytes included, strips to
    /// exactly what the scan copy produced before: headers filtered, the scan
    /// and end marker byte for byte.
    #[test]
    fn a_single_scan_jpeg_strips_exactly_as_before() {
        let scan = [0x11, 0xFF, 0x00, 0x22, 0xFF, 0xD3, 0x33, 0xFF, 0xFF];
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend(segment(0xE1, XMP_GPS));
        jpeg.extend(segment(0xC0, b"frame"));
        jpeg.extend(segment(0xDA, b"\x01\x01\x00"));
        jpeg.extend_from_slice(&scan);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg.extend_from_slice(b"trailing MPF data past the end of the image");

        let mut expected = vec![0xFF, 0xD8];
        expected.extend(segment(0xC0, b"frame"));
        expected.extend(segment(0xDA, b"\x01\x01\x00"));
        expected.extend_from_slice(&scan);
        expected.extend_from_slice(&[0xFF, 0xD9]);

        assert_eq!(metadata::strip_jpeg(&jpeg).expect("walks cleanly"), expected);
    }

    /// Arithmetic-coded scans may carry the TEM marker, FF01, which stands
    /// alone like a restart marker. It is scan data, not the end of the scan.
    #[test]
    fn a_tem_marker_inside_a_scan_is_scan_data() {
        let scan = [0x11, 0xFF, 0x01, 0x22, 0x33];
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend(segment(0xC9, b"frame"));
        jpeg.extend(segment(0xDA, b"\x01\x01\x00"));
        jpeg.extend_from_slice(&scan);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        let mut with_xmp = jpeg.clone();
        with_xmp.splice(2..2, segment(0xE1, XMP_GPS));

        assert_eq!(metadata::strip_jpeg(&with_xmp).expect("a TEM marker refused the file"), jpeg);
    }

    /// The profile is kept in APP2, where it is read from, and nowhere else.
    #[test]
    fn a_profile_tag_on_some_other_segment_does_not_survive() {
        // APP13 carrying the profile tag: length covers the twelve payload bytes.
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xED, 0x00, 0x0E];
        jpeg.extend_from_slice(b"ICC_PROFILE\0");
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02, 0x11, 0x22, 0xFF, 0xD9]);
        let out = metadata::strip_jpeg(&jpeg).expect("walks cleanly");
        assert!(!out.windows(11).any(|w| w == b"ICC_PROFILE"));
    }

    fn has(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    /// The smallest whole ICC profile: a 132-byte header and empty tag table,
    /// its declared size equal to its length and `acsp` where it belongs.
    fn tiny_icc_profile() -> Vec<u8> {
        let mut p = vec![0u8; 132];
        p[0..4].copy_from_slice(&132u32.to_be_bytes());
        p[36..40].copy_from_slice(b"acsp");
        p
    }

    /// An APP2 ICC chunk: tag, sequence number, count, data.
    fn icc_app2(seq: u8, count: u8, data: &[u8]) -> Vec<u8> {
        segment(0xE2, &[&b"ICC_PROFILE\0"[..], &[seq, count], data].concat())
    }

    /// A single-scan JPEG with the given segments before its scan.
    fn jpeg_with_segments(segs: &[Vec<u8>]) -> Vec<u8> {
        let mut jpeg = vec![0xFF, 0xD8];
        for s in segs {
            jpeg.extend_from_slice(s);
        }
        jpeg.extend(segment(0xC0, b"frame"));
        jpeg.extend(segment(0xDA, b"\x01\x01\x00"));
        jpeg.extend_from_slice(&[0x11, 0x22, 0xFF, 0xD9]);
        jpeg
    }

    /// An APP2 segment that only opens with the profile tag carried whatever
    /// followed through a Strip.
    #[test]
    fn an_app2_that_is_not_a_profile_does_not_survive_a_strip() {
        let jpeg = jpeg_with_segments(&[icc_app2(1, 1, b"SQUINT-CANARY-GPS 33.4484N 112.0740W")]);
        let out = metadata::strip_jpeg(&jpeg).expect("walks cleanly");
        assert!(!has(&out, b"SQUINT-CANARY-GPS"), "data behind a fake profile tag survived");
        assert!(extract_icc(&jpeg).is_none(), "a fake profile was read as one");
    }

    /// A whole profile survives byte for byte, and one extra chunk past the
    /// count it declares takes the whole run with it.
    #[test]
    fn a_profile_survives_only_as_a_whole() {
        let profile = tiny_icc_profile();
        let (first, second) = profile.split_at(60);
        let whole = jpeg_with_segments(&[icc_app2(2, 2, second), icc_app2(1, 2, first)]);
        assert_eq!(extract_icc(&whole), Some(profile.clone()), "the control must read");
        assert_eq!(metadata::strip_jpeg(&whole).expect("walks cleanly"), whole, "a real profile was touched");

        let smuggled = jpeg_with_segments(&[icc_app2(1, 2, first), icc_app2(2, 2, second), icc_app2(3, 2, b"SQUINT-CANARY-GPS")]);
        let out = metadata::strip_jpeg(&smuggled).expect("walks cleanly");
        assert!(!has(&out, b"SQUINT-CANARY-GPS"), "a chunk past the count survived");
        assert!(!has(&out, b"ICC_PROFILE"), "a broken run must go whole");

        let mut lying = profile.clone();
        lying[0..4].copy_from_slice(&100u32.to_be_bytes());
        assert!(extract_icc(&jpeg_with_segments(&[icc_app2(1, 1, &lying)])).is_none(), "a size that lies was read");
        let mut too_many_tags = profile;
        too_many_tags[128..132].copy_from_slice(&1u32.to_be_bytes());
        assert!(extract_icc(&jpeg_with_segments(&[icc_app2(1, 1, &too_many_tags)])).is_none(), "a tag table past the end was read");
    }

    /// Writers pad a profile to a four-byte boundary, so up to three zero
    /// bytes past the declared size are still the one profile. A non-zero
    /// byte there, or four bytes of anything, is data riding along with it.
    #[test]
    fn a_profile_padded_to_four_bytes_survives_and_nothing_more_does() {
        for pad in 1..=3 {
            let mut padded = tiny_icc_profile();
            padded.extend(std::iter::repeat_n(0u8, pad));
            let jpeg = jpeg_with_segments(&[icc_app2(1, 1, &padded)]);
            assert_eq!(extract_icc(&jpeg), Some(padded), "{pad} bytes of padding were refused");
            assert_eq!(metadata::strip_jpeg(&jpeg).expect("walks cleanly"), jpeg, "a padded profile was touched");
        }

        let mut four = tiny_icc_profile();
        four.extend_from_slice(&[0, 0, 0, 0]);
        let mut marked = tiny_icc_profile();
        marked.extend_from_slice(&[0, b'G', 0]);
        for extra in [four, marked] {
            let jpeg = jpeg_with_segments(&[icc_app2(1, 1, &extra)]);
            assert!(extract_icc(&jpeg).is_none(), "{} bytes past the size were read", extra.len() - 132);
            let out = metadata::strip_jpeg(&jpeg).expect("walks cleanly");
            assert!(!has(&out, b"ICC_PROFILE"), "a profile with data past its size survived");
        }
    }

    /// A progressive JPEG may carry its EXIF between scans. The orientation
    /// was read only before the first scan while Strip removed the segment
    /// wherever it sat, so a portrait came back on its side.
    #[test]
    fn an_orientation_between_scans_survives_a_strip() {
        // The EXIF segment `jpeg_with_orientation` builds, with a location after it.
        let source = jpeg_with_orientation(3, 6, true);
        let app1_len = u16::from_be_bytes([source[4], source[5]]) as usize;
        let mut payload = source[6..4 + app1_len].to_vec();
        payload.extend_from_slice(b"SQUINT-CANARY-GPS 33.4484N 112.0740W");

        let profile = tiny_icc_profile();
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend(segment(0xC2, b"frame"));
        jpeg.extend(segment(0xDA, b"\x01\x01\x00"));
        jpeg.extend_from_slice(&[0x11, 0xFF, 0x00, 0x22]);
        jpeg.extend(segment(0xE1, &payload));
        jpeg.extend(icc_app2(1, 1, &profile));
        jpeg.extend(segment(0xDA, b"\x01\x01\x00"));
        jpeg.extend_from_slice(&[0x33, 0xFF, 0xD9]);

        assert_eq!(extract_orientation(&jpeg), 6, "the orientation between scans was not read");
        assert_eq!(extract_icc(&jpeg), Some(profile), "the profile between scans was not read");
        let out = optimize(&jpeg, Mode::Strip, 0.0, 0.0, None, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert!(!has(&out.data, b"SQUINT-CANARY-GPS"), "the location survived");
        assert_eq!(extract_orientation(&out.data), 6, "the orientation was lost");
    }

    /// Adobe's APP14 segment says how a four-component scan is to be read: CMYK
    /// or YCCK, and whether the channels are inverted. It holds a version and
    /// flags and nothing about the photographer. Dropping it with the other APPn
    /// segments made a Photoshop CMYK JPEG render as a colour negative after a
    /// Strip that promises identical pixels.
    #[test]
    fn the_adobe_colour_transform_segment_survives_a_strip() {
        let adobe: &[u8] = b"Adobe\x00\x64\x00\x00\x00\x00\x02";
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xEE, 0x00, (adobe.len() + 2) as u8];
        jpeg.extend_from_slice(adobe);
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02, 0x11, 0x22, 0xFF, 0xD9]);
        let out = metadata::strip_jpeg(&jpeg).expect("walks cleanly");
        assert_eq!(out, jpeg, "the Adobe segment must be kept byte for byte");
    }

    /// Only Adobe's own segment is kept. Anything else in APP14 is dropped like
    /// every other application segment.
    #[test]
    fn other_app14_payloads_are_still_removed() {
        let other: &[u8] = b"Ducky\x00camera owner";
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xEE, 0x00, (other.len() + 2) as u8];
        jpeg.extend_from_slice(other);
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02, 0x11, 0x22, 0xFF, 0xD9]);
        let out = metadata::strip_jpeg(&jpeg).expect("walks cleanly");
        assert!(!out.windows(5).any(|w| w == b"Ducky"));
    }

    /// Adobe's segment is exactly twelve bytes. One that opens the same way
    /// and carries more is not that segment and goes, whatever it carries.
    #[test]
    fn an_app14_that_only_starts_like_adobes_is_removed() {
        let longer: &[u8] = b"Adobe\x00\x64\x00\x00\x00\x00\x02owner Ben Meadows";
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xEE, 0x00, (longer.len() + 2) as u8];
        jpeg.extend_from_slice(longer);
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x02, 0x11, 0x22, 0xFF, 0xD9]);
        let out = metadata::strip_jpeg(&jpeg).expect("walks cleanly");
        assert!(!out.windows(10).any(|w| w == b"Ben Meadow"), "the extra bytes survived");
    }

    #[test]
    fn a_png_re_encode_carries_the_colour_chunks_across() {
        let source = png_with_text();
        // Stand in for the encoder's output: same picture, no colour chunks.
        let mut bare = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        for (kind, data) in [(&b"IHDR"[..], &[0u8; 13][..]), (b"IDAT", b"pixels"), (b"IEND", b"")] {
            bare.extend_from_slice(&(data.len() as u32).to_be_bytes());
            bare.extend_from_slice(kind);
            bare.extend_from_slice(data);
            bare.extend_from_slice(&[0, 0, 0, 0]);
        }
        assert!(!bare.windows(4).any(|w| w == b"iCCP"), "the stand-in starts untagged");

        let carried = png::colour_chunks(&source);
        let out = png::with_colour_chunks(&bare, &carried).expect("valid png");

        assert!(out.windows(4).any(|w| w == b"iCCP"), "the profile did not come across");
        // It has to precede the pixels, or a decoder will not apply it.
        let icc = out.windows(4).position(|w| w == b"iCCP").unwrap();
        let idat = out.windows(4).position(|w| w == b"IDAT").unwrap();
        assert!(icc < idat, "the profile must come before the pixels");

        // Applying it twice must not produce two of anything.
        let again = png::with_colour_chunks(&out, &carried).expect("valid png");
        assert_eq!(again.len(), out.len(), "a second pass duplicated a chunk");
    }

    #[test]
    fn the_orientation_squint_writes_is_the_orientation_it_reads() {
        for turned in [2u16, 3, 4, 5, 6, 7, 8] {
            let payload = metadata::orientation_segment(turned);
            let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
            jpeg.extend_from_slice(&((payload.len() + 2) as u16).to_be_bytes());
            jpeg.extend_from_slice(&payload);
            jpeg.extend_from_slice(&[0xFF, 0xD9]);
            assert_eq!(extract_orientation(&jpeg), turned);
        }
    }

    /// A JPEG whose only EXIF field is the orientation, with the field's type,
    /// value and byte order as given, and a scan to strip.
    fn jpeg_with_orientation(kind: u16, value: u32, big: bool) -> Vec<u8> {
        let u16b = |v: u16| if big { v.to_be_bytes() } else { v.to_le_bytes() };
        let u32b = |v: u32| if big { v.to_be_bytes() } else { v.to_le_bytes() };
        let mut exif = b"Exif\0\0".to_vec();
        exif.extend_from_slice(if big { b"MM" } else { b"II" });
        exif.extend_from_slice(&u16b(42));
        exif.extend_from_slice(&u32b(8));
        exif.extend_from_slice(&u16b(1));
        exif.extend_from_slice(&u16b(0x0112));
        exif.extend_from_slice(&u16b(kind));
        exif.extend_from_slice(&u32b(1));
        // A SHORT sits in the value field's first two bytes, a LONG fills it.
        if kind == 3 {
            exif.extend_from_slice(&u16b(value as u16));
            exif.extend_from_slice(&[0, 0]);
        } else {
            exif.extend_from_slice(&u32b(value));
        }
        exif.extend_from_slice(&u32b(0));
        let mut jpeg = vec![0xFF, 0xD8];
        jpeg.extend(segment(0xE1, &exif));
        jpeg.extend(segment(0xFE, b"a comment, so a strip has something to remove"));
        jpeg.extend(segment(0xC0, b"frame"));
        jpeg.extend(segment(0xDA, b"\x01\x01\x00"));
        jpeg.extend_from_slice(&[0x11, 0x22, 0xFF, 0xD9]);
        jpeg
    }

    /// Image I/O reads an orientation only when it is a SHORT from 1 to 8.
    /// A big-endian LONG 6 was read as 0 and a little-endian one as 6, so Strip
    /// wrote back an orientation of 0, which no reader accepts, or a turn the
    /// source's viewers never applied.
    #[test]
    fn an_orientation_that_is_not_a_short_from_1_to_8_is_no_orientation() {
        for big in [true, false] {
            assert_eq!(extract_orientation(&jpeg_with_orientation(3, 6, big)), 6, "the control must read");
            for (kind, value) in [(4u16, 6u32), (3, 0), (3, 9), (9, 6)] {
                let jpeg = jpeg_with_orientation(kind, value, big);
                assert_eq!(extract_orientation(&jpeg), 1, "type {kind} value {value} big-endian {big} was read");
                let out = optimize(&jpeg, Mode::Strip, 0.0, 0.0, None, 0, None).unwrap_or_else(|e| panic!("{e}"));
                assert!(
                    !out.data.windows(2).any(|w| w == [0xFF, 0xE1]),
                    "type {kind} value {value} big-endian {big} wrote an orientation back"
                );
            }
        }
    }

    /// A stereo pair as a 3D camera writes one: two views, each listed in the
    /// Multi Picture Format index as a disparity image (type 0x020002), the
    /// first also flagged as the picture to show (0x20000000).
    fn stereo_pair() -> Vec<u8> {
        let view = |name: &[u8]| {
            let mut j = vec![0xFF, 0xD8];
            j.extend(segment(0xFE, name));
            j.extend(segment(0xC0, b"frame"));
            j.extend(segment(0xDA, b"\x01\x01\x00"));
            j.extend_from_slice(&[0x11, 0x22, 0xFF, 0xD9]);
            j
        };
        let (left, right) = (view(b"left view"), view(b"right view"));
        let index = |primary_len: u32, right_at: u32| {
            let mut p = b"MPF\0MM\x00\x2a\x00\x00\x00\x08\x00\x03".to_vec();
            p.extend_from_slice(&[0xB0, 0x00, 0x00, 0x07, 0, 0, 0, 4, b'0', b'1', b'0', b'0']);
            p.extend_from_slice(&[0xB0, 0x01, 0x00, 0x04, 0, 0, 0, 1, 0, 0, 0, 2]);
            p.extend_from_slice(&[0xB0, 0x02, 0x00, 0x07, 0, 0, 0, 32, 0, 0, 0, 50, 0, 0, 0, 0]);
            for (attribute, size, at) in [(0x2002_0002u32, primary_len, 0u32), (0x0002_0002, right.len() as u32, right_at)] {
                p.extend_from_slice(&attribute.to_be_bytes());
                p.extend_from_slice(&size.to_be_bytes());
                p.extend_from_slice(&at.to_be_bytes());
                p.extend_from_slice(&[0, 0, 0, 0]);
            }
            p
        };
        // The index goes straight after SOI, so its TIFF header sits ten bytes
        // in: SOI, the segment's marker and length, and "MPF\0".
        let primary_len = left.len() + 4 + index(0, 0).len();
        let mut out = vec![0xFF, 0xD8];
        out.extend(segment(0xE2, &index(primary_len as u32, (primary_len - 10) as u32)));
        out.extend_from_slice(&left[2..]);
        out.extend_from_slice(&right);
        out
    }

    /// The type and flags of each picture a Multi Picture Format index lists,
    /// read from the bytes.
    fn listed_attributes(jpeg: &[u8]) -> Vec<u32> {
        let at = jpeg.windows(4).position(|w| w == b"MPF\0").expect("an index") + 4;
        let count = u32::from_be_bytes(jpeg[at + 30..at + 34].try_into().unwrap()) as usize;
        (0..count)
            .map(|k| u32::from_be_bytes(jpeg[at + 50 + 16 * k..at + 54 + 16 * k].try_into().unwrap()))
            .collect()
    }

    /// Strip wrote every secondary back as type 0, undefined, and the primary
    /// as a plain baseline primary, so a stereo pair stopped saying it was one.
    #[test]
    fn strip_keeps_the_types_a_stereo_pair_lists_its_views_under() {
        let source = stereo_pair();
        assert_eq!(listed_attributes(&source), [0x2002_0002, 0x0002_0002], "the fixture is not a stereo pair");
        let out = optimize(&source, Mode::Strip, 0.0, 0.0, None, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(listed_attributes(&out.data), [0x2002_0002, 0x0002_0002], "the views lost their types");
        assert!(!out.data.windows(9).any(|w| w == b"left view"), "the primary's comment survived");
        assert!(!out.data.windows(10).any(|w| w == b"right view"), "the second view's comment survived");
    }

    #[test]
    fn perceptual_targeting_is_refused_below_the_valid_size() {
        let img = Image { pixels: vec![[0, 0, 0]; 100 * 100], width: 100, height: 100 };
        match search(&img, 80.0, 4, Some(999_999), None) {
            Err(Error::TooSmall { shorter_side }) => assert_eq!(shorter_side, 100),
            other => panic!("expected TooSmall, got {other:?}"),
        }
    }

    #[test]
    fn error_display_includes_file_unmodified_statement_and_specifics() {
        let err_too_small = Error::TooSmall { shorter_side: 100 };
        assert_eq!(
            err_too_small.to_string(),
            "image is 100px on its shorter side. Perceptual targeting requires at least 113px; the file was not changed"
        );

        let err_unreachable = Error::Unreachable { best_score: 88.20 };
        assert_eq!(
            err_unreachable.to_string(),
            "target unreachable; best achievable score was 88.20; the file was not changed"
        );

        let err_no_smaller = Error::NoSmallerResult { best_bytes: 612000, original_bytes: 480000 };
        assert_eq!(
            err_no_smaller.to_string(),
            "the result would be 612000 bytes, no smaller than the original 480000; keeping the original"
        );

        assert_eq!(Error::NothingToRemove.to_string(), "nothing to remove; the file was not changed");

        let err_strip_grew = Error::StripWouldGrow { best_bytes: 1210, original_bytes: 1180 };
        assert_eq!(
            err_strip_grew.to_string(),
            "metadata was found, but the file without it would be 1210 bytes, no smaller than the original 1180; the original was kept with its metadata"
        );
        // Raised at equal size too, where "larger" would be false.
        let same = Error::StripWouldGrow { best_bytes: 1180, original_bytes: 1180 }.to_string();
        assert!(!same.contains("larger"), "{same}");

        let err_too_large = Error::TooLarge { width: 60000, height: 60000 };
        assert_eq!(
            err_too_large.to_string(),
            "image declares 60000x60000 pixels, beyond the 250000000 the engine will decode; the file was not changed"
        );

        let err_decode = Error::Decode("invalid header".into());
        assert_eq!(err_decode.to_string(), "decode failed: invalid header; the file was not changed");

        let err_encode = Error::Encode("out of memory".into());
        assert_eq!(err_encode.to_string(), "encode failed: out of memory; the file was not changed");

        let err_metric = Error::Metric("dimension mismatch".into());
        assert_eq!(err_metric.to_string(), "metric failed: dimension mismatch; the file was not changed");

        let err_panic = Error::Panicked;
        assert_eq!(err_panic.to_string(), "the engine failed unexpectedly; the file was not changed");
    }

    #[test]
    fn ffi_error_reporting_provides_specific_message_and_static_fallbacks() {
        use std::ffi::CStr;

        // `squint_error_message` returns a pointer to a NUL-terminated static
        // byte string for every code, so each `from_ptr` below reads a valid C
        // string that lives for the whole program.
        let message = |code| {
            // SAFETY: see above; the pointer is never null and never dangles.
            unsafe { CStr::from_ptr(ffi::squint_error_message(code)) }.to_str().unwrap()
        };
        assert_eq!(message(ffi::SQUINT_ERR_DECODE), "the image could not be decoded; the file was not changed");
        assert_eq!(message(ffi::SQUINT_ERR_NO_SMALLER), "already optimal; a smaller file is not possible");
        assert_eq!(message(ffi::SQUINT_ERR_SIGNED), Error::Signed.to_string());

        let bad_input = b"not an image";
        // SAFETY: `bad_input` is a live array and the length passed is its own.
        let res = unsafe {
            ffi::squint_optimize(
                bad_input.as_ptr(),
                bad_input.len(),
                ffi::SQUINT_MODE_FAST,
                80.0,
                75.0,
                70,
                0,
            )
        };
        assert_ne!(res.error, ffi::SQUINT_OK);
        assert_eq!(res.converted, 0);
        assert!(!res.error_message.is_null());
        // SAFETY: a non-null `error_message` is a NUL-terminated string the
        // library allocated with `CString::into_raw`, still owned by `res`,
        // which is not freed until after the borrow below ends.
        let cstr = unsafe { CStr::from_ptr(res.error_message) }.to_str().unwrap().to_owned();
        assert!(
            cstr.contains("the file was not changed"),
            "expected failure message to state the file was not changed, got: {cstr}"
        );
        // SAFETY: `res` came from `squint_optimize` and is freed exactly once.
        unsafe { ffi::squint_result_free(res) };
    }
}
