//! The PNG path.
//!
//! PNG differs from JPEG in two ways that matter. It carries an alpha channel,
//! which the perceptual metric has no concept of, and its lossy mode is palette
//! quantization rather than a quality dial.
//!
//! Quantization reduces the colour count; oxipng then performs the palette
//! encoding and the lossless compression. Splitting it that way avoids
//! hand-rolling an indexed-PNG encoder.

use crate::{Error, Image};

/// Decoded pixels with alpha.
pub struct RgbaImage {
    pub pixels: Vec<rgb::RGBA8>,
    pub width: usize,
    pub height: usize,
}

impl RgbaImage {
    pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
        Self::decode_capped(bytes, None)
    }

    /// Decoded with the orientation an `eXIf` chunk records applied to the
    /// pixels, because the re-encoded file carries no `eXIf` to say it.
    pub fn decode_capped(bytes: &[u8], max_dimension: Option<u32>) -> Result<Self, Error> {
        let img = crate::capped(crate::decode_limited(bytes)?, max_dimension).to_rgba8();
        let (width, height) = (img.width() as usize, img.height() as usize);
        let pixels: Vec<rgb::RGBA8> = img
            .into_raw()
            .as_chunks::<4>()
            .0
            .iter()
            .map(|c| rgb::RGBA8::new(c[0], c[1], c[2], c[3]))
            .collect();
        let (pixels, width, height) = crate::oriented(&pixels, width, height, orientation(bytes));
        Ok(RgbaImage { pixels, width, height })
    }

    pub fn shorter_side(&self) -> usize {
        self.width.min(self.height)
    }

    pub fn has_alpha(&self) -> bool {
        self.pixels.iter().any(|p| p.a != 255)
    }

    /// Flatten onto a uniform background so the metric can see it.
    ///
    /// SSIMULACRA2 has no alpha concept. The reference tool scores twice against
    /// light and dark backgrounds and keeps the worse result, because a difference
    /// hidden against one background can be obvious against the other.
    fn composite(&self, background: u8) -> Image {
        let bg = background as u32;
        let pixels = self
            .pixels
            .iter()
            .map(|p| {
                let a = p.a as u32;
                let mix = |c: u8| (((c as u32 * a) + bg * (255 - a)) / 255) as u8;
                [mix(p.r), mix(p.g), mix(p.b)]
            })
            .collect();
        Image { pixels, width: self.width, height: self.height }
    }

    pub fn encode_png(&self) -> Result<Vec<u8>, Error> {
        let mut raw = Vec::with_capacity(self.pixels.len() * 4);
        for p in &self.pixels {
            raw.extend_from_slice(&[p.r, p.g, p.b, p.a]);
        }
        let buf = image::RgbaImage::from_raw(self.width as u32, self.height as u32, raw)
            .ok_or_else(|| Error::Encode("pixel buffer did not match dimensions".into()))?;
        let mut out = std::io::Cursor::new(Vec::new());
        buf.write_to(&mut out, image::ImageFormat::Png)
            .map_err(|e| Error::Encode(e.to_string()))?;
        Ok(out.into_inner())
    }
}

/// Score a PNG candidate against its reference, honouring alpha.
///
/// Returns the worse of two scores, taken against a dark and a light background.
pub fn score_rgba(reference: &RgbaImage, candidate: &RgbaImage) -> Result<f64, Error> {
    if !reference.has_alpha() && !candidate.has_alpha() {
        return crate::score(&reference.composite(255), &candidate.composite(255));
    }
    let dark = crate::score(&reference.composite(26), &candidate.composite(26))?;
    let light = crate::score(&reference.composite(229), &candidate.composite(229))?;
    Ok(dark.min(light))
}

/// Reduce the colour count with imagequant, keeping alpha.
///
/// `min_quality` is a floor, not a target: imagequant refuses to emit a result it
/// cannot bring up to that quality, which is the behaviour ImageOptim exposes as
/// `PngMinQuality` and the reason libimagequant is worth its GPL obligation.
#[cfg(feature = "lossy-png")]
pub fn quantize(image: &RgbaImage, min_quality: u8, max_quality: u8) -> Result<RgbaImage, Error> {
    let mut liq = imagequant::new();
    liq.set_quality(min_quality, max_quality)
        .map_err(|e| Error::Encode(format!("quality range rejected: {e:?}")))?;

    let mut src = liq
        .new_image(&image.pixels[..], image.width, image.height, 0.0)
        .map_err(|e| Error::Encode(format!("{e:?}")))?;

    let mut res = liq
        .quantize(&mut src)
        .map_err(|_| Error::ColoursUnreachable { floor: min_quality })?;
    res.set_dithering_level(1.0).ok();

    let (palette, indices) = res
        .remapped(&mut src)
        .map_err(|e| Error::Encode(format!("{e:?}")))?;

    let pixels = indices.iter().map(|&i| palette[i as usize]).collect();
    Ok(RgbaImage { pixels, width: image.width, height: image.height })
}

/// The signature every PNG opens with.
const SIGNATURE: &[u8] = &[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];

/// Walk a PNG's chunks, yielding `(kind, whole_chunk_bytes)`.
///
/// Returns `None` rather than a partial list if the file does not walk cleanly,
/// because a chunk length that runs past the end of the file means the rest of
/// the walk is reading whatever happens to be there.
fn chunks(png: &[u8]) -> Option<Vec<(&[u8], &[u8])>> {
    if !png.starts_with(SIGNATURE) {
        return None;
    }
    let mut out = Vec::new();
    let mut i = SIGNATURE.len();
    while i + 12 <= png.len() {
        let len = u32::from_be_bytes([png[i], png[i + 1], png[i + 2], png[i + 3]]) as usize;
        let total = len.checked_add(12)?;
        if i + total > png.len() {
            return None;
        }
        let kind = &png[i + 4..i + 8];
        out.push((kind, &png[i..i + total]));
        i += total;
        if kind == b"IEND" {
            return Some(out);
        }
    }
    None // ran out of file without reaching the end marker
}

/// Whether a PNG has a palette chunk that is not a whole number of RGB triples.
///
/// The PNG specification makes such a chunk an error. png 0.18.1 panics on one
/// where it should return that error (image-rs/image-png#694), so the file is
/// refused before the decoder reads it.
pub(crate) fn has_ragged_palette(png: &[u8]) -> bool {
    chunks(png).is_some_and(|all| all.iter().any(|(kind, whole)| *kind == b"PLTE" && (whole.len() - 12) % 3 != 0))
}

/// Chunks that decide how a PNG's colours are read.
///
/// The re-encoder writes none of these, so without carrying them across, a
/// Display P3 screenshot comes back untagged and is read as sRGB. That is the
/// ImageOptim behaviour this project exists to correct, and it was reaching the
/// PNG path unnoticed because only the JPEG path was ever checked for it.
const PNG_COLOUR: [&[u8; 4]; 5] = [b"iCCP", b"sRGB", b"gAMA", b"cHRM", b"cICP"];

/// Lift the colour chunks out of a PNG, whole.
///
/// Copied verbatim, with their length and checksum, so nothing has to be
/// recomputed: the bytes that described the colour space in the source describe
/// it in the output.
pub fn colour_chunks(png: &[u8]) -> Vec<Vec<u8>> {
    let Some(found) = chunks(png) else { return Vec::new() };
    found
        .into_iter()
        .filter(|(kind, _)| PNG_COLOUR.iter().any(|k| k[..] == **kind))
        .map(|(_, whole)| whole.to_vec())
        .collect()
}

/// Put colour chunks back, directly after `IHDR` where the format requires them.
///
/// A chunk whose kind is already present is skipped, so this cannot produce a
/// file with two of anything.
pub fn with_colour_chunks(png: &[u8], carried: &[Vec<u8>]) -> Option<Vec<u8>> {
    if carried.is_empty() {
        return Some(png.to_vec());
    }
    let present = chunks(png)?;
    let header = present.first().filter(|(kind, _)| *kind == b"IHDR")?.1.len();
    let at = SIGNATURE.len() + header;

    let mut out = Vec::with_capacity(png.len() + carried.iter().map(Vec::len).sum::<usize>());
    out.extend_from_slice(&png[..at]);
    for chunk in carried {
        let kind = chunk.get(4..8)?;
        if present.iter().any(|(k, _)| *k == kind) {
            continue;
        }
        out.extend_from_slice(chunk);
    }
    out.extend_from_slice(&png[at..]);
    Some(out)
}

/// How hard to work at lossless recompression.
///
/// The cost is not symmetric with the gain. On a 12 megapixel image the thorough
/// preset takes an order of magnitude longer than the quick one for a few percent
/// of size, which is the wrong trade for the mode that has to feel instant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Effort {
    Quick,
    Thorough,
}

/// Lossless recompression. oxipng also reduces the colour type, which is what
/// turns a quantized RGBA buffer into an indexed PNG.
pub fn optimize_lossless(png: &[u8], effort: Effort) -> Result<Vec<u8>, Error> {
    optimize_lossless_as(png, effort, false)
}

/// Whether a PNG's colour chunks describe three colour channels: an RGB
/// profile, or a `cICP`, which is defined for colour data only.
///
/// A profile says in its header what it is a profile of, and PNG requires that
/// to agree with the colour type. An RGB profile on a greyscale file is not
/// valid, and a reader measured with one (Image I/O) reported no profile at
/// all.
fn describes_colour(png: &[u8]) -> bool {
    let Some(found) = chunks(png) else { return false };
    found.into_iter().any(|(kind, whole)| {
        if kind == b"cICP" {
            return true;
        }
        if kind != b"iCCP" {
            return false;
        }
        // A name, a zero, the compression method, then the profile deflated.
        // The data colour space is four bytes sixteen into the profile.
        let data = whole.get(8..whole.len().saturating_sub(4));
        let Some(stream) = data.and_then(|d| d.get(d.iter().position(|b| *b == 0)? + 2..)) else {
            return false;
        };
        let mut header = [0u8; 20];
        std::io::Read::read_exact(&mut flate2::read::ZlibDecoder::new(stream), &mut header).is_ok()
            && &header[16..20] == b"RGB "
    })
}

/// `optimize_lossless`, keeping the result in a form the source's colour
/// chunks can still be put back on.
///
/// oxipng stores grey pixels as greyscale, which would leave a carried RGB
/// profile describing samples the file no longer has. With `colour` that one
/// reduction is turned off; the others still run.
fn optimize_lossless_as(png: &[u8], effort: Effort, colour: bool) -> Result<Vec<u8>, Error> {
    let mut opts = match effort {
        Effort::Quick => oxipng::Options::from_preset(1),
        Effort::Thorough => oxipng::Options::from_preset(4),
    };
    if colour {
        opts.grayscale_reduction = false;
    }
    oxipng::optimize_from_memory(png, &opts).map_err(|e| Error::Encode(e.to_string()))
}

/// Whether a PNG is an animation: it announces its frames in an `acTL`.
pub fn is_animated(png: &[u8]) -> bool {
    chunks(png).is_some_and(|found| found.iter().any(|(kind, _)| *kind == b"acTL"))
}

#[derive(Debug)]
pub struct PngResult {
    pub data: Vec<u8>,
    pub score: Option<f64>,
    pub quantized: bool,
    /// A target was given, but the picture has more than the pixels a search
    /// may take on, so the colours were handled as Fast handles them.
    pub quality_fallback: bool,
}

/// Optimize a PNG. With `min_quality` set, colours are quantized first.
///
/// Never returns a file larger than the input.
pub fn optimize_png(
    bytes: &[u8],
    min_quality: Option<u8>,
    target: Option<f64>,
    effort: Effort,
    max_dimension: Option<u32>,
) -> Result<PngResult, Error> {
    optimize_png_within(bytes, min_quality, target, effort, max_dimension, crate::max_quality_pixels())
}

/// `optimize_png`, with the largest picture a colour search may take on named
/// rather than taken from `max_quality_pixels()`. Above it a target is dropped
/// and the colours are reduced to `min_quality`, as Fast reduces them.
pub(crate) fn optimize_png_within(
    bytes: &[u8],
    min_quality: Option<u8>,
    target: Option<f64>,
    effort: Effort,
    max_dimension: Option<u32>,
    quality_pixels: usize,
) -> Result<PngResult, Error> {
    // The decoder hands back an animation's first frame and nothing else, and
    // there is no encoder here that writes frames. Strip keeps them.
    if is_animated(bytes) {
        return Err(Error::ReadOnlyFormat { format: "animated PNG" });
    }

    // Reducing colours means working at eight bits a sample, which a picture
    // stored at sixteen cannot be brought down to without loss. It is
    // recompressed, in every mode.
    if is_sixteen_bit(bytes) {
        return recompress_sixteen_bit(bytes, effort, max_dimension);
    }

    let source = RgbaImage::decode_capped(bytes, max_dimension)?;
    let quality_fallback = target.is_some() && source.width.saturating_mul(source.height) > quality_pixels;
    let target = if quality_fallback { None } else { target };

    // Quality mode promises a score, and a picture this small cannot be scored.
    if target.is_some() && source.shorter_side() < crate::MIN_PERCEPTUAL_DIM {
        return Err(Error::TooSmall { shorter_side: source.shorter_side() });
    }

    let (candidate, quantized) = match reduction(&source, min_quality, target)? {
        #[cfg(feature = "lossy-png")]
        Some(floor) => (quantize(&source, floor, 100)?, true),
        _ => (RgbaImage::decode_capped(bytes, max_dimension)?, false),
    };

    let encoded = candidate.encode_png()?;
    let optimized = optimize_lossless_as(&encoded, effort, describes_colour(bytes))?;

    // The encoder writes no colour chunks at all, so they are put back from the
    // source. After the lossless pass rather than before it, since oxipng is free
    // to rewrite what it is given but not what it has already returned.
    let optimized = with_colour_chunks(&optimized, &colour_chunks(bytes))
        .ok_or_else(|| Error::Encode("could not carry the colour profile across".into()))?;

    if optimized.len() >= bytes.len() {
        return Err(Error::NoSmallerResult {
            best_bytes: optimized.len(),
            original_bytes: bytes.len(),
        });
    }

    // Quality mode reports what this result actually scored. Fast mode measures
    // nothing, which is what makes it fast.
    let score = match target {
        Some(_) => Some(score_rgba(&source, &candidate)?),
        None => None,
    };

    Ok(PngResult { data: optimized, score, quantized, quality_fallback })
}

/// Whether a PNG stores sixteen bits a sample, as its header says.
pub fn is_sixteen_bit(png: &[u8]) -> bool {
    // The header is the first chunk: its depth is the ninth byte of its data.
    png.starts_with(SIGNATURE) && png.get(12..16) == Some(b"IHDR") && png.get(24) == Some(&16)
}

/// Recompress a sixteen-bit PNG without changing a sample.
///
/// The colours are never reduced and nothing is scored, since the result is
/// the source's own pixels. The picture is still made smaller when a longest
/// side is given, and a turn its `eXIf` records is still applied, both at
/// sixteen bits. oxipng stores the samples in the smallest form that holds
/// them exactly, so a picture whose sixteen bits carry only eight comes out at
/// eight.
fn recompress_sixteen_bit(bytes: &[u8], effort: Effort, max_dimension: Option<u32>) -> Result<PngResult, Error> {
    let img = crate::capped(crate::decode_limited(bytes)?, max_dimension).into_rgba16();
    let (width, height) = (img.width() as usize, img.height() as usize);
    let raw = img.into_raw();
    let (pixels, width, height) = crate::oriented(raw.as_chunks::<4>().0, width, height, orientation(bytes));
    let samples: Vec<u16> = pixels.into_iter().flatten().collect();
    let buf = image::ImageBuffer::<image::Rgba<u16>, _>::from_raw(width as u32, height as u32, samples)
        .ok_or_else(|| Error::Encode("pixel buffer did not match dimensions".into()))?;
    let mut encoded = std::io::Cursor::new(Vec::new());
    buf.write_to(&mut encoded, image::ImageFormat::Png)
        .map_err(|e| Error::Encode(e.to_string()))?;

    let optimized = optimize_lossless_as(&encoded.into_inner(), effort, describes_colour(bytes))?;
    let optimized = with_colour_chunks(&optimized, &colour_chunks(bytes))
        .ok_or_else(|| Error::Encode("could not carry the colour profile across".into()))?;
    if optimized.len() >= bytes.len() {
        return Err(Error::NoSmallerResult { best_bytes: optimized.len(), original_bytes: bytes.len() });
    }
    Ok(PngResult { data: optimized, score: None, quantized: false, quality_fallback: false })
}

/// The colour floor to quantize at, or `None` to leave the colours alone.
#[cfg(feature = "lossy-png")]
fn reduction(source: &RgbaImage, min_quality: Option<u8>, target: Option<f64>) -> Result<Option<u8>, Error> {
    match target {
        // Quality mode. The colour floor is searched rather than taken on trust,
        // because it is imagequant's own scale and says nothing about how the
        // result will score.
        Some(t) => search_colours(source, t),
        None => Ok(min_quality),
    }
}

/// Built without a quantizer, the colours are always left alone: Fast mode is
/// lossless, and Quality mode meets any target with the untouched pixels.
#[cfg(not(feature = "lossy-png"))]
fn reduction(_: &RgbaImage, _: Option<u8>, _: Option<f64>) -> Result<Option<u8>, Error> {
    Ok(None)
}

/// Probes the search may spend. Each one quantizes, encodes and scores.
#[cfg(feature = "lossy-png")]
const MAX_COLOUR_PROBES: usize = 6;

/// Find the fewest colours that still meet the perceptual target.
///
/// The lever is imagequant's quality floor, which is its own scale and predicts
/// nothing about SSIMULACRA2 — so it is searched rather than assumed, the way
/// the JPEG path searches its quality setting. Fewer colours means a smaller
/// file, so the search wants the lowest floor that still satisfies.
///
/// The floor is not reliably monotonic in the score, so the best satisfying
/// probe is kept rather than the endpoint of the bracket, for the same reason
/// the JPEG search keeps its own.
///
/// PNG has an option JPEG does not: leaving the pixels alone. That is
/// pixel-identical to the source and so meets any target by construction, which
/// makes it the answer when no reduction does. A perceptual target on a PNG can
/// therefore never be unreachable, only expensive.
#[cfg(feature = "lossy-png")]
fn search_colours(source: &RgbaImage, target: f64) -> Result<Option<u8>, Error> {
    let (mut lo, mut hi) = (0u8, 100u8);
    let mut best: Option<u8> = None;

    for _ in 0..MAX_COLOUR_PROBES {
        if lo > hi {
            break;
        }
        let floor = lo + (hi - lo) / 2;
        // imagequant refuses outright when it cannot reach the floor it was
        // given. That is a failure of this probe, not of the search: a lower
        // floor may still satisfy, so it is treated as a floor that did not.
        match quantize(source, floor, 100) {
            Ok(reduced) if score_rgba(source, &reduced)? >= target => {
                best = Some(floor);
                match floor.checked_sub(1) {
                    Some(next) => hi = next,
                    None => break, // nothing below zero left to try
                }
            }
            _ => lo = floor.saturating_add(1),
        }
    }

    // `None` means nothing reduced far enough, and the pixels are left alone.
    Ok(best)
}


/// Which way up this PNG says it goes, 1 when it does not say.
///
/// A PNG records a turn only in the TIFF block of an `eXIf` chunk, the same
/// block a JPEG keeps in APP1, so the tag is read by the same walk.
pub fn orientation(png: &[u8]) -> u16 {
    chunks(png)
        .and_then(|found| {
            found
                .into_iter()
                .find(|(kind, _)| *kind == b"eXIf")
                .and_then(|(_, whole)| crate::metadata::orientation_in_tiff(&whole[8..whole.len() - 4]))
        })
        .unwrap_or(1)
}

/// A whole chunk: length, kind, data and the checksum over kind and data.
fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 12);
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(&out[4..]).to_be_bytes());
    out
}

/// The CRC-32 a PNG chunk carries (ISO 3309, reflected, polynomial 0xEDB88320).
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// Chunks a PNG needs in order to render. Everything else is metadata.
///
/// The animation chunks are here because an animated PNG's later frames are
/// picture, not provenance: dropping them leaves a still image and calls it
/// unchanged. `cHRM` and `cICP` are here for the same reason `iCCP` is — a file
/// that keeps its gamma and loses its primaries has had its colours altered.
const PNG_KEEP: [&[u8; 4]; 13] = [
    b"IHDR", b"PLTE", b"IDAT", b"IEND", // structure and pixels
    b"tRNS", b"iCCP", b"sRGB", b"gAMA", // transparency and colour
    b"cHRM", b"cICP", // colour primaries, and HDR signalling
    b"acTL", b"fcTL", b"fdAT", // animation frames
];

/// Remove metadata chunks from a PNG without touching the pixels.
///
/// `IDAT` is copied unchanged, so the image is pixel-identical. Dropped chunks
/// include `tEXt`, `iTXt` and `zTXt` (where generators write prompts and seeds),
/// `eXIf` (location and camera data), `tIME`, and `caBX` (C2PA credentials).
///
/// The colour chunks are kept, for the same reason the JPEG path keeps ICC.
/// An orientation the `eXIf` chunk recorded is written back in an `eXIf` of
/// its own holding nothing else, before the first `IDAT` as the format asks:
/// the pixels are copied untouched, so the tag is all that says which way up
/// they go.
///
/// Refuses rather than returning what it managed to copy. A file whose chunk
/// lengths do not walk cleanly, or that is missing a header, pixels, or an end
/// marker, is left alone: the caller writes the result over the original, and a
/// partial copy of a photograph is worse than no copy at all.
pub fn strip_png(png: &[u8]) -> Option<Vec<u8>> {
    let walked = chunks(png)?;
    let turned = orientation(png);
    let mut out = Vec::with_capacity(png.len());
    out.extend_from_slice(SIGNATURE);

    let (mut header, mut pixels, mut end) = (false, false, false);
    for (kind, whole) in walked {
        match kind {
            b"IHDR" => header = true,
            b"IDAT" if !pixels => {
                pixels = true;
                if turned != 1 {
                    out.extend_from_slice(&chunk(b"eXIf", &crate::metadata::orientation_tiff(turned)));
                }
            }
            b"IEND" => end = true,
            _ => {}
        }
        if PNG_KEEP.iter().any(|k| k[..] == *kind) {
            out.extend_from_slice(whole);
        }
    }
    (header && pixels && end).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Written by ExifTool 13.55 (`-n -Orientation=6`) into a PNG: an `eXIf`
    /// chunk holding the orientation and YCbCrPositioning. Made by
    /// `tools/audit-2026-11-06.py make`.
    const EXIFTOOL_ORIENTATION_6: &[u8] = include_bytes!("../tests/fixtures/orientation-6.png");

    /// A 32 by 32 indexed PNG whose `PLTE` chunk is 10 bytes long: three
    /// colours and one stray byte. Every checksum is right.
    const PLTE_LENGTH_10: &[u8] = include_bytes!("../tests/fixtures/plte-length-10.png");

    #[test]
    fn a_palette_that_is_not_whole_colours_is_refused_by_name() {
        let refused = RgbaImage::decode(PLTE_LENGTH_10).err().expect("the file is refused");
        assert!(refused.to_string().contains("palette is not a whole number of colours"), "{refused}");
        let refused = Image::decode(PLTE_LENGTH_10).err().expect("the file is refused");
        assert!(refused.to_string().contains("palette is not a whole number of colours"), "{refused}");
    }

    #[test]
    fn a_decoder_panic_comes_back_as_a_refusal() {
        // Without its end marker the file does not walk as chunks, so the
        // palette check passes it and the decoder meets the stray byte.
        let no_end_marker = &PLTE_LENGTH_10[..PLTE_LENGTH_10.len() - 12];
        assert!(!has_ragged_palette(no_end_marker), "the palette check must not be what refuses this");
        assert!(matches!(RgbaImage::decode(no_end_marker), Err(Error::Decode(_))));
    }

    fn exif_chunks(png: &[u8]) -> Vec<Vec<u8>> {
        chunks(png)
            .expect("walks as a PNG")
            .into_iter()
            .filter(|(kind, _)| *kind == b"eXIf")
            .map(|(_, whole)| whole[8..whole.len() - 4].to_vec())
            .collect()
    }

    #[test]
    fn a_strip_keeps_which_way_up_a_png_goes_and_nothing_else_of_its_exif() {
        assert_eq!(orientation(EXIFTOOL_ORIENTATION_6), 6, "the fixture is not turned");
        let out = strip_png(EXIFTOOL_ORIENTATION_6).expect("a well formed file");
        assert_eq!(orientation(&out), 6, "the picture would come back on its side");
        assert_eq!(exif_chunks(&out), vec![crate::metadata::orientation_tiff(6)], "more than the turn survived");
        assert!(out.len() < EXIFTOOL_ORIENTATION_6.len());
        // What a strip writes, a second strip leaves as it is.
        assert_eq!(strip_png(&out).expect("the result strips"), out);
    }

    #[test]
    fn a_re_encoded_png_has_its_turn_in_the_pixels() {
        let source = RgbaImage::decode(EXIFTOOL_ORIENTATION_6).expect("decodes");
        let plain = image::load_from_memory(EXIFTOOL_ORIENTATION_6).expect("decodes");
        assert_eq!(
            (source.width, source.height),
            (plain.height() as usize, plain.width() as usize),
            "a quarter turn was not applied"
        );
        let out = optimize_png(EXIFTOOL_ORIENTATION_6, None, None, Effort::Quick, None).expect("re-encodes");
        let back = image::load_from_memory(&out.data).expect("the result decodes");
        assert_eq!((back.width() as usize, back.height() as usize), (source.width, source.height));
        assert!(exif_chunks(&out.data).is_empty(), "the re-encode carried EXIF across");
    }

    /// A sixteen-bit picture that needs all sixteen bits, stored uncompressed
    /// so that a recompression is smaller. Every fifth pixel is fully
    /// transparent and still has a colour, which must come back too.
    fn sixteen_bit_png(width: u32, height: u32) -> (Vec<u16>, Vec<u8>) {
        let samples: Vec<u16> = (0..width * height * 4)
            .map(|i| match (i % 4, (i / 4) % 5) {
                (3, 0) => 0,
                (3, _) => 0xFFFF - (i % 251) as u16,
                _ => (i * 257 + i / 7) as u16 | 1,
            })
            .collect();
        let mut raw = Vec::new();
        for y in 0..height as usize {
            raw.push(0);
            for v in &samples[y * width as usize * 4..(y + 1) * width as usize * 4] {
                raw.extend_from_slice(&v.to_be_bytes());
            }
        }
        // One stored deflate block per row, which every row here is short enough for.
        let mut idat = vec![0x78, 0x01];
        let rows: Vec<&[u8]> = raw.chunks(width as usize * 8 + 1).collect();
        for (i, row) in rows.iter().enumerate() {
            idat.push(u8::from(i + 1 == rows.len()));
            idat.extend_from_slice(&(row.len() as u16).to_le_bytes());
            idat.extend_from_slice(&(!(row.len() as u16)).to_le_bytes());
            idat.extend_from_slice(row);
        }
        let (mut a, mut b) = (1u32, 0u32);
        for v in &raw {
            a = (a + u32::from(*v)) % 65521;
            b = (b + a) % 65521;
        }
        idat.extend_from_slice(&((b << 16) | a).to_be_bytes());
        let mut header = Vec::new();
        header.extend_from_slice(&width.to_be_bytes());
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&[16, 6, 0, 0, 0]);
        let mut png = SIGNATURE.to_vec();
        png.extend(chunk(b"IHDR", &header));
        png.extend(chunk(b"IDAT", &idat));
        png.extend(chunk(b"IEND", &[]));
        (samples, png)
    }

    #[test]
    fn a_sixteen_bit_png_keeps_every_sample_in_every_mode() {
        let (samples, source) = sixteen_bit_png(96, 64);
        assert!(is_sixteen_bit(&source));
        let decoded = image::load_from_memory(&source).expect("the fixture decodes");
        assert_eq!(decoded.into_rgba16().into_raw(), samples, "the fixture is not what it was built from");

        // Lossless, Fast with a colour floor, and Quality with a target.
        for (floor, target, effort) in [
            (None, None, Effort::Quick),
            (Some(70), None, Effort::Quick),
            (Some(70), Some(80.0), Effort::Thorough),
        ] {
            let out = optimize_png(&source, floor, target, effort, None).expect("recompresses");
            assert!(out.data.len() < source.len());
            assert!(!out.quantized);
            assert!(is_sixteen_bit(&out.data), "came out at eight bits with floor {floor:?} target {target:?}");
            let back = image::load_from_memory(&out.data).expect("the result decodes");
            assert_eq!(back.into_rgba16().into_raw(), samples, "a sample changed with floor {floor:?} target {target:?}");
        }
    }

    #[test]
    fn a_sixteen_bit_png_made_smaller_is_still_sixteen_bit() {
        let (_, source) = sixteen_bit_png(96, 64);
        let out = optimize_png(&source, Some(70), None, Effort::Quick, Some(48)).expect("resizes");
        let back = image::load_from_memory(&out.data).expect("the result decodes");
        assert_eq!((back.width(), back.height()), (48, 32));
        // The decoder's own account of the depth, and samples that use it.
        assert_eq!(back.color(), image::ColorType::Rgba16);
        assert!(back.into_rgba16().into_raw().iter().any(|v| v % 257 != 0), "no sample needs sixteen bits");
    }

    /// A small ICC header and nothing after it: enough to say what kind of
    /// samples the profile is of, which is all that is read here.
    fn profile_chunk(space: &[u8; 4]) -> Vec<u8> {
        let mut profile = vec![0u8; 128];
        profile[16..20].copy_from_slice(space);
        let mut data = b"test\0\0".to_vec();
        let mut deflate = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut deflate, &profile).expect("deflates");
        data.extend(deflate.finish().expect("deflates"));
        chunk(b"iCCP", &data)
    }

    /// An eight-bit RGB picture every pixel of which is grey, stored
    /// uncompressed, with `extra` chunks after its header.
    fn grey_as_rgb_png(extra: &[u8]) -> Vec<u8> {
        let (width, height) = (64u32, 64u32);
        let mut raw = Vec::new();
        for y in 0..height {
            raw.push(0);
            for x in 0..width {
                raw.extend_from_slice(&[(x * 3 + y) as u8; 3]);
            }
        }
        let mut deflate = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::none());
        std::io::Write::write_all(&mut deflate, &raw).expect("deflates");
        let mut header = Vec::new();
        header.extend_from_slice(&width.to_be_bytes());
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&[8, 2, 0, 0, 0]);
        let mut png = SIGNATURE.to_vec();
        png.extend(chunk(b"IHDR", &header));
        png.extend_from_slice(extra);
        png.extend(chunk(b"IDAT", &deflate.finish().expect("deflates")));
        png.extend(chunk(b"IEND", &[]));
        png
    }

    /// The colour type a PNG's header gives: 0 and 4 are greyscale.
    fn colour_type(png: &[u8]) -> u8 {
        png[25]
    }

    #[test]
    fn a_grey_picture_with_an_rgb_profile_stays_a_colour_file() {
        // With nothing describing it, grey pixels are stored as greyscale.
        let bare = optimize_png(&grey_as_rgb_png(&[]), None, None, Effort::Quick, None).expect("recompresses");
        assert_eq!(colour_type(&bare.data), 0, "the fixture is not reduced to grey on its own");

        for carried in [profile_chunk(b"RGB "), chunk(b"cICP", &[9, 16, 0, 1])] {
            let source = grey_as_rgb_png(&carried);
            let out = optimize_png(&source, None, None, Effort::Quick, None).expect("recompresses");
            assert!(matches!(colour_type(&out.data), 2 | 3 | 6), "stored as greyscale under a colour description");
            assert_eq!(colour_chunks(&out.data), vec![carried], "the description was not carried");
            let (before, after) = (image::load_from_memory(&source), image::load_from_memory(&out.data));
            assert_eq!(before.expect("decodes").into_rgb8(), after.expect("decodes").into_rgb8());
        }
    }

    #[test]
    fn an_animated_png_is_refused_rather_than_cut_to_its_first_frame() {
        let still = grey_as_rgb_png(&[]);
        assert!(!is_animated(&still));
        // Two frames announced; the refusal comes before any frame is read.
        let animated = grey_as_rgb_png(&chunk(b"acTL", &[0, 0, 0, 2, 0, 0, 0, 0]));
        assert!(is_animated(&animated));
        for floor in [None, Some(70)] {
            let refused = optimize_png(&animated, floor, None, Effort::Quick, None);
            assert!(matches!(refused, Err(Error::ReadOnlyFormat { .. })), "{:?}", refused.map(|r| r.data.len()));
        }
        // Strip copies the file's chunks and keeps the animation.
        assert!(is_animated(&strip_png(&animated).expect("strips")));
    }

    #[test]
    fn a_chunk_checksum_is_the_one_png_readers_check() {
        // The IEND chunk every PNG ends with has this checksum.
        assert_eq!(chunk(b"IEND", &[]), [0, 0, 0, 0, b'I', b'E', b'N', b'D', 0xAE, 0x42, 0x60, 0x82]);
    }
}
