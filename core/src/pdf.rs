//! PDF, where the pictures are the file and everything else is small.
//!
//! A scanned document is a wrapper around a handful of JPEGs. Measured across
//! Ben's own files: a 14 MB scan is thirty 300 dpi JPEGs, an 11 MB product
//! sheet is one image stored with no compression at all, and a 12 MB contract
//! is a mix of scans, raw samples and fax-coded pages. The text, the vectors
//! and the structure together are a rounding error against any of that.
//!
//! So the work here is not document plumbing. Each image is lifted out, run
//! through the same perceptual search that a JPEG on its own would get, and
//! put back where it was. Nothing else in the file is touched: the page tree,
//! the content streams, the fonts and the vector art come through unchanged,
//! which is what keeps text selectable and searchable afterwards.
//!
//! An image is placed on a page by the transformation matrix in the content
//! stream, not by its own pixel count, so a smaller image drawn by the same
//! matrix covers the same area at a lower resolution. That is what makes a
//! resolution cap possible without rewriting a single content stream.

use std::cell::Cell;
use std::collections::BTreeSet;

use lopdf::{Document, Object, ObjectId};

use crate::{encode_jpeg, search_as, Error, Image, Mode, OutputFormat};

/// Resolution the presets cap at, in dots per inch.
///
/// Measured on a 300 dpi scan of Ben's: at a perceptual target of 80, capping
/// here halves the file where re-encoding alone takes off an eighth. 200 dpi
/// gives back a third and 120 takes off nearly three quarters, but 120 is
/// visibly soft on scanned text and starts to cost OCR.
pub const DEFAULT_MAX_DPI: f32 = 150.0;

/// Below this many pixels on the shorter side an image is left alone.
///
/// The perceptual metric is not meaningful under `MIN_PERCEPTUAL_DIM`, and an
/// icon or a rule three pixels tall is not where a document's bytes are.
const MIN_IMAGE_DIM: usize = crate::MIN_PERCEPTUAL_DIM;

/// The long side of US Letter in points, used when a page declares no box.
const FALLBACK_PAGE_LONG_PT: f32 = 792.0;

/// What a pass over a document did.
pub struct Rewritten {
    pub data: Vec<u8>,
    /// Images re-encoded, of those that were candidates.
    pub images_rewritten: usize,
    pub images_seen: usize,
    /// Entries removed from the document's own metadata.
    pub metadata_removed: usize,
    /// Files attached to the document. No mode reads or changes them, so the
    /// caller can say so rather than present the document as clean.
    pub attachments: usize,
    /// JavaScript actions removed. Also counted in `metadata_removed`, so a
    /// document whose only removable content is a script is not reported as
    /// having nothing to remove.
    pub scripts: usize,
    /// Quality was asked for and at least one picture had more than
    /// `max_quality_pixels()`, so it was encoded once at the fixed quality.
    pub quality_fallback: bool,
}

/// Files attached to the document, as a reader finds them: every filespec
/// the trailer reaches whose /EF names an embedded file stream, through the
/// EmbeddedFiles name tree, a file attachment annotation, or an associated
/// file list. /Type on the stream is optional, so it is not what is counted.
/// One file is counted once, whether two filespecs name the same stream or
/// one filespec gives it as both /F and /UF.
fn attachment_count(doc: &Document) -> usize {
    let resolve = |o: &Object| -> Option<ObjectId> {
        match o {
            Object::Reference(id) => Some(*id),
            _ => None,
        }
    };
    let mut seen = BTreeSet::new();
    let mut counted: BTreeSet<ObjectId> = BTreeSet::new();
    let mut files = 0;
    let mut stack: Vec<&Object> = doc.trailer.iter().map(|(_, v)| v).collect();
    while let Some(object) = stack.pop() {
        let dict = match object {
            Object::Reference(id) => {
                if seen.insert(*id) {
                    if let Ok(o) = doc.get_object(*id) {
                        stack.push(o);
                    }
                }
                continue;
            }
            Object::Array(items) => {
                stack.extend(items.iter());
                continue;
            }
            Object::Dictionary(d) => d,
            Object::Stream(s) => &s.dict,
            _ => continue,
        };
        let ef = match dict.get(b"EF") {
            Ok(Object::Dictionary(d)) => Some(d),
            Ok(Object::Reference(id)) => doc.get_object(*id).and_then(Object::as_dict).ok(),
            _ => None,
        };
        if let Some(ef) = ef {
            let targets: BTreeSet<ObjectId> = ef
                .iter()
                .filter_map(|(_, v)| resolve(v))
                .filter(|id| doc.get_object(*id).map(|o| o.as_stream().is_ok()).unwrap_or(false))
                .collect();
            if !targets.is_empty() && targets.is_disjoint(&counted) {
                files += 1;
            }
            counted.extend(targets);
        }
        stack.extend(dict.iter().map(|(_, v)| v));
    }
    files
}

/// Whether these bytes are a PDF.
///
/// The marker is allowed to sit a little way in: some writers put a byte order
/// mark or stray whitespace first, and a file that opens everywhere else should
/// not be refused here on a technicality.
///
/// A file that opens as one of the pictures squint reads is that picture, even
/// with the marker in its first kilobyte: a JPEG comment or a PNG text chunk
/// can hold any text, and read as a PDF the picture is refused as one lopdf
/// cannot parse.
pub fn is_pdf(bytes: &[u8]) -> bool {
    let window = &bytes[..bytes.len().min(1024)];
    window.windows(5).any(|w| w == b"%PDF-") && !is_picture(bytes)
}

/// Whether these bytes open the way one of the formats squint reads as a
/// picture does.
fn is_picture(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0xFF, 0xD8, 0xFF])
        || bytes.starts_with(b"\x89PNG\r\n\x1a\n")
        || crate::gif::is_gif(bytes)
        || crate::webp::is_webp(bytes)
        || crate::heif::is_isobmff_image(bytes)
        || crate::tiff::is_tiff(bytes)
        || crate::svg::is_svg(bytes)
}

/// Filters whose contents this module will not attempt to re-encode.
///
/// `CCITTFaxDecode` and `JBIG2Decode` are one bit per pixel, which is what a
/// fax-mode scan of text produces; a JPEG of it is both larger and worse.
/// Both are left exactly as they are.
fn is_untouchable_filter(name: &[u8]) -> bool {
    matches!(name, b"CCITTFaxDecode" | b"JBIG2Decode")
}

/// The last filter named on a stream, which is the one the bytes are in.
fn outermost_filter(stream: &lopdf::Stream) -> Option<Vec<u8>> {
    match stream.dict.get(b"Filter").ok()? {
        Object::Name(n) => Some(n.clone()),
        Object::Array(a) => a.last()?.as_name().ok().map(|n| n.to_vec()),
        _ => None,
    }
}

/// A page's `/MediaBox`, its own or the one it inherits from the page tree.
///
/// The box is one of the entries a page may leave to an ancestor, and a writer
/// whose pages are all one size tends to declare it once on the root `/Pages`
/// node and nowhere else: Ghostscript, LibreOffice and Word's export all do.
/// Read off the leaf alone, such a document has no page size at all.
fn media_box(doc: &Document, page: ObjectId) -> Option<&Vec<Object>> {
    let mut node = page;
    // A page tree is a few levels deep; the bound is against a `/Parent` cycle.
    for _ in 0..64 {
        let dict = doc.get_dictionary(node).ok()?;
        if let Ok(boxed) = dict.get(b"MediaBox") {
            return doc.dereference(boxed).ok()?.1.as_array().ok();
        }
        node = dict.get(b"Parent").ok()?.as_reference().ok()?;
    }
    None
}

/// The longest side of any page in the document, in points.
///
/// The longest side rather than the width, because the cap is applied to a
/// picture's longest side too, and mixing the two measures a portrait page's
/// height against its width: a 300 dpi scan of a letter page came out at 113
/// dpi where 150 was asked for, a quarter more detail thrown away than intended.
///
/// Every image is measured against this one page rather than against the page
/// it sits on. Finding an image's own page means walking each page's resources,
/// and the answer only decides how much to downsample: judging a picture
/// against a page at least as large as its own estimates its resolution low, so
/// the error is always towards leaving detail alone.
fn longest_page_pt(doc: &Document) -> f32 {
    let mut longest = 0.0f32;
    for (_, id) in doc.get_pages() {
        let Some(boxed) = media_box(doc, id) else { continue };
        if boxed.len() != 4 {
            continue;
        }
        let num = |o: &Object| o.as_float().or_else(|_| o.as_i64().map(|i| i as f32)).unwrap_or(0.0);
        let side = (num(&boxed[2]) - num(&boxed[0])).abs().max((num(&boxed[3]) - num(&boxed[1])).abs());
        if side > longest {
            longest = side;
        }
    }
    if longest > 1.0 { longest } else { FALLBACK_PAGE_LONG_PT }
}

/// How many bytes each sample carries, or `None` for a space this will not read.
///
/// A scanner names its colour space by pointing at an ICC profile rather than
/// by calling it `DeviceRGB`, and the component count then lives in `/N` on the
/// stream that profile sits in. Reading only the plain names skips exactly the
/// files most worth rewriting: an 11 MB product sheet, one uncompressed image,
/// was passed over for this reason.
///
/// CMYK, a four-channel profile, the calibrated spaces and every space not
/// named here give `None`, and a picture in one of them is not re-encoded:
/// the re-encode writes three channels with no colour management, so their
/// colours would change.
fn colour_components(doc: &Document, space: &Object) -> Option<usize> {
    match space {
        Object::Name(name) => match name.as_slice() {
            b"DeviceRGB" => Some(3),
            b"DeviceGray" => Some(1),
            _ => None,
        },
        Object::Array(parts) => {
            if parts.first()?.as_name().ok()? != b"ICCBased" {
                return None;
            }
            let dict = match parts.get(1)? {
                Object::Reference(id) => &doc.get_object(*id).ok()?.as_stream().ok()?.dict,
                Object::Stream(stream) => &stream.dict,
                _ => return None,
            };
            match followed(doc, dict, b"N")?.as_i64().ok()? {
                1 => Some(1),
                3 => Some(3),
                _ => None,
            }
        }
        Object::Reference(id) => colour_components(doc, doc.get_object(*id).ok()?),
        _ => None,
    }
}

/// Decode one image XObject to pixels, or `None` when it is not one this reads.
fn decode_image(doc: &Document, stream: &lopdf::Stream, filter: Option<&[u8]>) -> Option<Image> {
    let width = stream.dict.get(b"Width").ok()?.as_i64().ok()? as usize;
    let height = stream.dict.get(b"Height").ok()?.as_i64().ok()? as usize;
    if width.min(height) < MIN_IMAGE_DIM || width.saturating_mul(height) > crate::MAX_PIXELS {
        return None;
    }

    // Only the two colour spaces a scanner produces are read; anything
    // indexed, separated or in a colour space this cannot name is left alone
    // rather than guessed at. One channel is read only as DeviceGray: the
    // re-encode writes DeviceRGB, and grey a one-channel profile defined
    // would no longer be read through it.
    let space = stream.dict.get(b"ColorSpace").ok()?;
    let components = colour_components(doc, space)?;
    if components == 1 && doc.dereference(space).ok()?.1.as_name().ok() != Some(&b"DeviceGray"[..]) {
        return None;
    }
    match filter {
        // DCTDecode alone: the stream is a JPEG exactly as it would be on
        // disk, so it goes through the same decoder every other JPEG here
        // does. Under another filter it is not, and is left alone. Its own
        // channel count must be the colour space's, /DecodeParms, whose
        // /ColorTransform says how a reader takes three channels, must be
        // absent, and readers must agree on what its three channels are.
        Some(b"DCTDecode") => {
            if filter_names(doc, &stream.dict)?.len() != 1 {
                return None;
            }
            let markers = jpeg_markers(&stream.content)?;
            let agreed = components != 3 || readers_agree(&markers);
            if stream.dict.has(b"DecodeParms") || markers.ids.len() != components || !agreed {
                return None;
            }
            Image::decode(&stream.content).ok()
        }
        // JPXDecode alone and without parameters: the stream is a JPEG 2000
        // file as it would be on disk. Only under a device space: the file
        // names sRGB or grey itself, and a reader that went by the file
        // rather than by a profile in the dictionary would draw the JPEG
        // written back, which has only the profile, in other colours.
        Some(b"JPXDecode") => {
            let bare = filter_names(doc, &stream.dict)?.len() == 1;
            let device = matches!(doc.dereference(space).ok()?.1, Object::Name(_));
            if !bare || !device || stream.dict.has(b"DecodeParms") || stream.dict.has(b"DecodeParams") {
                return None;
            }
            decode_jpx(&stream.content, width, height, components)
        }
        // Raw samples, possibly deflated.
        None | Some(b"FlateDecode") | Some(b"LZWDecode") | Some(b"RunLengthDecode") => {
            if stream.dict.get(b"BitsPerComponent").ok()?.as_i64().ok()? != 8 {
                return None;
            }
            let raw = decoded(doc, stream)?;
            if raw.len() < width * height * components {
                return None;
            }
            let mut rgb = Vec::with_capacity(width * height * 3);
            for px in raw.chunks_exact(components).take(width * height) {
                match components {
                    3 => rgb.extend_from_slice(px),
                    _ => rgb.extend_from_slice(&[px[0], px[0], px[0]]),
                }
            }
            Some(Image::from_rgb8(&rgb, width, height))
        }
        _ => None,
    }
}

/// Decode a JPEG 2000 picture whose dictionary gives `width`, `height` and
/// a colour space over `components` channels, or `None` when it is not one
/// of the plain pictures `jp2_is_plain` describes, the decoder refuses it
/// (its own memory limit included), or what the decoder returns is not
/// exactly those channels: full size, eight bits, unsigned, no alpha.
///
/// The samples are the decoder's component values, after the codestream's
/// own colour transform and with no colour conversion. A reader takes them
/// through the dictionary's colour space, which is also how the JPEG
/// written in their place is read.
fn decode_jpx(data: &[u8], width: usize, height: usize, components: usize) -> Option<Image> {
    if !jp2_is_plain(data, width, height, components) {
        return None;
    }
    // A panic inside the decoder leaves this picture alone, as an error does.
    let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        j2k::J2kDecoder::new(data).ok()?.decode_native_components().ok()
    }))
    .ok()??;
    let planes = decoded.planes();
    let size = (u32::try_from(width).ok()?, u32::try_from(height).ok()?);
    let whole = |plane: &j2k::J2kNativeComponentPlane| {
        plane.dimensions() == size
            && plane.sampling() == (1, 1)
            && plane.bit_depth() == 8
            && !plane.signed()
            && plane.bytes_per_sample() == 1
            && plane.data().len() == width * height
    };
    if decoded.has_alpha() || planes.len() != components || !planes.iter().all(whole) {
        return None;
    }
    let mut rgb = Vec::new();
    rgb.try_reserve_exact(width * height * 3).ok()?;
    match planes {
        [grey] => grey.data().iter().for_each(|&v| rgb.extend_from_slice(&[v, v, v])),
        [r, g, b] => {
            for ((&r, &g), &b) in r.data().iter().zip(g.data()).zip(b.data()) {
                rgb.extend_from_slice(&[r, g, b]);
            }
        }
        _ => return None,
    }
    Some(Image::from_rgb8(&rgb, width, height))
}

/// Whether `data` is a JP2 file holding one picture whose components are
/// what a dictionary over `components` channels says they are, with nothing
/// a reader could take another way.
///
/// The file opens with the signature box and then a file type box of
/// brand `jp2 `, and holds after them one `jp2h`, then one `jp2c`, and
/// otherwise only the metadata boxes Strip removes. `jp2h` holds `ihdr`
/// first, one `colr` and otherwise only resolution boxes: no per-component depths, palette, channel
/// mapping or channel definitions. `ihdr` gives this width and height,
/// this many components, eight unsigned bits each and the JPEG 2000
/// compression type. `colr` names, by the enumerated method, sRGB for
/// three components and greyscale for one. sYCC and an embedded profile
/// are refused, because readers differ on whether the dictionary's colour
/// space overrides them. A bare codestream is refused, having no header.
/// The codestream's own header must say the same of its components
/// (`codestream_is_plain`).
fn jp2_is_plain(data: &[u8], width: usize, height: usize, components: usize) -> bool {
    jp2_plain_header(data).is_some_and(|(w, h, count, enumerated, codestream)| {
        let named = match components {
            3 => JP2_SRGB,
            1 => JP2_GREYSCALE,
            _ => return false,
        };
        (w as usize, h as usize, usize::from(count), enumerated) == (width, height, components, named)
            && codestream_is_plain(codestream, w, h, components)
    })
}

/// For the `jpx` fuzz target, which cannot reach a private function: read
/// `data` as the JPEG 2000 picture of a PDF whose dictionary gives the size
/// and component count the file's own header states, and return the
/// picture's width, height and pixel count.
#[doc(hidden)]
pub fn fuzz_jpx(data: &[u8]) -> Option<(usize, usize, usize)> {
    let (width, height, components, _, _) = jp2_plain_header(data)?;
    let image = decode_jpx(data, width as usize, height as usize, usize::from(components))?;
    Some((image.width, image.height, image.pixels.len()))
}

/// Whether a codestream's main header gives a picture of this size placed
/// at the origin, uses nothing beyond the first part of the standard, has
/// `components` components, each eight bits, unsigned and not subsampled,
/// and holds no component registration marker (CRG), which shifts one
/// component against another by a fraction of a sample and which readers
/// do not all apply.
fn codestream_is_plain(codestream: &[u8], width: u32, height: u32, components: usize) -> bool {
    const SOT: u8 = 0x90;
    const CRG: u8 = 0x63;
    let walk = || -> Option<bool> {
        if !codestream.starts_with(&[0xFF, 0x4F, 0xFF, 0x51]) {
            return Some(false);
        }
        let length = |at: usize| Some(usize::from(u16::from_be_bytes([*codestream.get(at)?, *codestream.get(at + 1)?])));
        // SIZ: 36 bytes of sizes and a count, then depth and two sampling
        // factors for each component.
        let mut i = 4 + length(4)?;
        let siz = codestream.get(6..i)?;
        let each = siz.get(36..)?;
        let declared = usize::from(u16::from_be_bytes([siz[34], siz[35]]));
        let word = |at: usize| u32::from_be_bytes([siz[at], siz[at + 1], siz[at + 2], siz[at + 3]]);
        // Capabilities with the top bit set are the standard's extensions;
        // then the far corner, and the picture's offset from the origin.
        if siz[0] & 0x80 != 0 || (word(2), word(6), word(10), word(14)) != (width, height, 0, 0) {
            return Some(false);
        }
        if declared != components || each.len() != 3 * components || each.chunks(3).any(|c| c != [7, 1, 1]) {
            return Some(false);
        }
        loop {
            match *codestream.get(i..i + 2)? {
                [0xFF, SOT] => return Some(true),
                [0xFF, CRG] => return Some(false),
                [0xFF, _] => i += 2 + length(i + 2)?,
                _ => return Some(false),
            }
        }
    };
    walk().unwrap_or(false)
}

/// The enumerated colour spaces of a JP2 `colr` box that are read.
const JP2_SRGB: u32 = 16;
const JP2_GREYSCALE: u32 = 17;

/// The width, height, component count, enumerated colour space and
/// codestream of a JP2 file laid out as `jp2_is_plain` requires, or `None`
/// when it is not.
fn jp2_plain_header(data: &[u8]) -> Option<(u32, u32, u16, u32, &[u8])> {
    let (signature, first) = jp2_box(data, 0)?;
    if signature != b"jP  " || data[first.clone()] != [0x0D, 0x0A, 0x87, 0x0A][..] {
        return None;
    }
    let (file_type, second) = jp2_box(data, first.end)?;
    if file_type != b"ftyp" || !data[second.clone()].starts_with(b"jp2 ") {
        return None;
    }
    let (mut header, mut codestream) = (None, None);
    let mut i = second.end;
    while i < data.len() {
        let (kind, body) = jp2_box(data, i)?;
        i = body.end;
        match kind {
            b"jp2h" if header.is_none() && codestream.is_none() => header = Some(&data[body]),
            b"jp2c" if header.is_some() && codestream.is_none() => codestream = Some(&data[body]),
            other if JP2_DROP.contains(&other) => {}
            _ => return None,
        }
    }
    let (header, codestream) = (header?, codestream?);
    let (mut size, mut colour) = (None, None);
    let mut i = 0;
    while i < header.len() {
        let (kind, body) = jp2_box(header, i)?;
        i = body.end;
        let body = &header[body];
        match kind {
            b"ihdr" if i == body.len() + 8 && body.len() == 14 => {
                // Depth 7 is eight bits unsigned; type 7 is JPEG 2000.
                if body[10..12] != [7, 7] {
                    return None;
                }
                let word = |at: usize| u32::from_be_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]);
                size = Some((word(4), word(0), u16::from_be_bytes([body[8], body[9]])));
            }
            b"colr" if colour.is_none() && body.len() == 7 && body[0] == 1 => {
                colour = Some(u32::from_be_bytes([body[3], body[4], body[5], body[6]]));
            }
            b"res " => {}
            _ => return None,
        }
    }
    let (width, height, count) = size?;
    Some((width, height, count, colour?, codestream))
}

/// What a JPEG's markers up to its first scan say about its samples: the
/// ids its frame header gives its components, and the colour transform of
/// its last Adobe segment.
struct JpegMarkers {
    ids: Vec<u8>,
    adobe: Option<u8>,
}

/// `None` when the markers do not lead to a frame header and then a scan.
fn jpeg_markers(data: &[u8]) -> Option<JpegMarkers> {
    if !data.starts_with(&[0xFF, 0xD8]) {
        return None;
    }
    let (mut ids, mut adobe) = (None, None);
    let mut i = 2;
    loop {
        if *data.get(i)? != 0xFF {
            return None;
        }
        let marker = *data.get(i + 1)?;
        match marker {
            0xFF => {
                i += 1;
                continue;
            }
            0xDA => return Some(JpegMarkers { ids: ids?, adobe }),
            0xD9 => return None,
            _ => {}
        }
        let length = usize::from(u16::from_be_bytes([*data.get(i + 2)?, *data.get(i + 3)?]));
        let segment = data.get(i + 4..i + 2 + length)?;
        match marker {
            0xC0..=0xCF if !matches!(marker, 0xC4 | 0xC8 | 0xCC) && ids.is_none() => {
                let count = usize::from(*segment.get(5)?);
                ids = Some((0..count).map(|k| segment.get(6 + 3 * k).copied()).collect::<Option<Vec<u8>>>()?);
            }
            0xEE if segment.starts_with(b"Adobe") => adobe = Some(*segment.get(11)?),
            _ => {}
        }
        i += 2 + length;
    }
}

/// Whether zune-jpeg, which decodes a three-channel JPEG here, takes its
/// samples as RGB or YCbCr the way pdf.js does. zune-jpeg takes RGB when
/// the component ids are 'R', 'G', 'B' or an Adobe segment says transform
/// 0; pdf.js lets an Adobe segment decide, then the ids. libjpeg decides as
/// pdf.js does once a JFIF segment, which every mode removes before this
/// is asked, is gone.
fn readers_agree(markers: &JpegMarkers) -> bool {
    let rgb_ids = markers.ids == b"RGB";
    let zune = rgb_ids || markers.adobe == Some(0);
    zune == markers.adobe.map_or(rgb_ids, |transform| transform == 0)
}

/// The inline-image abbreviations a picture's own dictionary may carry.
/// pdf.js reads each before the full key, so a picture carrying one is not
/// described by what this module reads.
const ABBREVIATIONS: [&[u8]; 9] = [b"BPC", b"CS", b"D", b"DP", b"F", b"H", b"I", b"IM", b"W"];

/// Whether Fast and Quality may re-encode a picture without changing what is
/// drawn. A re-encode is lossy and writes three channels, or keeps a profile
/// over three, so the picture must say nothing that such samples would make
/// untrue: no /Decode, no /ImageMask, no colour-key /Mask (a /Mask that is a
/// stream is a stencil and stays as it is), no /SMaskInData but 0, and none
/// of the abbreviations. A soft mask with /Matte must keep its picture's
/// size and holds colours pre-blended with the picture's, which a lossy
/// re-encode would no longer match, so its picture is left alone too. The
/// colour space is checked where the picture is decoded.
fn reencodable(doc: &Document, dict: &lopdf::Dictionary) -> bool {
    let mask_is_stream = !dict.has(b"Mask") || matches!(followed(doc, dict, b"Mask"), Some(Object::Stream(_)));
    let data_alpha = dict.has(b"SMaskInData") && !matches!(followed(doc, dict, b"SMaskInData"), Some(Object::Integer(0)));
    let matte = matches!(followed(doc, dict, b"SMask"), Some(Object::Stream(mask)) if mask.dict.has(b"Matte"));
    mask_is_stream
        && !data_alpha
        && !matte
        && !dict.has(b"Decode")
        && !dict.has(b"ImageMask")
        && !ABBREVIATIONS.iter().any(|key| dict.has(key))
}

/// The image XObjects that carry a picture, in the order they sit in the file.
///
/// Two kinds of image are not pictures. A stencil mask (`/ImageMask true`)
/// paints a shape and is one bit per pixel. A soft mask is another image's
/// alpha channel: a reader takes it as single-channel `DeviceGray` whatever
/// its dictionary says, so handing it back as a three-channel JPEG paints the
/// wrong opacity over the picture it belongs to. Any stream another image
/// names as its `/SMask` or `/Mask` is therefore left with the bytes it
/// arrived with, however it happens to be encoded. So is an attached file
/// (`embedded_files`), whatever its dictionary says.
fn image_candidates(doc: &Document) -> Vec<ObjectId> {
    let mut left_alone = embedded_files(doc);
    let mut pictures = Vec::new();
    for (id, object) in doc.objects.iter() {
        let Ok(stream) = object.as_stream() else { continue };
        if !is_image(doc, &stream.dict) {
            continue;
        }
        for key in [&b"SMask"[..], b"Mask"] {
            if let Ok(Object::Reference(mask)) = stream.dict.get(key) {
                left_alone.insert(*mask);
            }
        }
        let is_stencil = stream
            .dict
            .get(b"ImageMask")
            .and_then(|o| o.as_bool())
            .unwrap_or(false);
        if !is_stencil {
            pictures.push(*id);
        }
    }
    pictures.retain(|id| !left_alone.contains(id));
    pictures
}

/// Whether the document, as it stands, carries a person's digital signature,
/// and every object the trailer reaches. A signature dictionary is /Type /Sig
/// or /DocTimeStamp, or any dictionary with /ByteRange and /Contents. The walk
/// follows references, so an entry written as a separate object is still
/// seen. A field nobody has signed has no such dictionary, and an earlier
/// revision's signature that nothing refers to any more is not reached.
/// `skip` holds Reader's usage-rights signatures, found by where they sit
/// rather than by what they claim.
fn signature_walk(doc: &Document, skip: &BTreeSet<ObjectId>) -> (bool, BTreeSet<ObjectId>) {
    let mut seen: BTreeSet<ObjectId> = skip.clone();
    let mut stack: Vec<&Object> = doc.trailer.iter().map(|(_, v)| v).collect();
    let mut signed = false;
    while let Some(object) = stack.pop() {
        let dict = match object {
            Object::Reference(id) => {
                if seen.insert(*id) {
                    if let Ok(o) = doc.get_object(*id) {
                        stack.push(o);
                    }
                }
                continue;
            }
            Object::Array(items) => {
                stack.extend(items.iter());
                continue;
            }
            Object::Dictionary(d) => d,
            Object::Stream(s) => &s.dict,
            _ => continue,
        };
        signed |= is_signature(dict);
        stack.extend(dict.iter().map(|(_, v)| v));
    }
    (signed, seen)
}

fn is_signature(dict: &lopdf::Dictionary) -> bool {
    let kind = dict.get(b"Type").and_then(Object::as_name).ok();
    matches!(kind, Some(b"Sig" | b"DocTimeStamp")) || (dict.has(b"ByteRange") && dict.has(b"Contents"))
}

/// Reader's usage-rights signatures: the objects at the catalog's /Perms /UR3
/// (or older /UR). Made with Adobe's key to unlock form features in old
/// versions of Reader, they name no person. Found by position, so a person's
/// signature elsewhere cannot pass for one by naming the UR3 transform.
fn usage_rights(doc: &Document) -> BTreeSet<ObjectId> {
    let perms = doc
        .catalog()
        .and_then(|c| c.get(b"Perms"))
        .and_then(|p| match p {
            Object::Reference(id) => doc.get_object(*id),
            other => Ok(other),
        })
        .and_then(Object::as_dict);
    let Ok(perms) = perms else { return BTreeSet::new() };
    [&b"UR3"[..], b"UR"]
        .iter()
        .filter_map(|k| perms.get(k).ok().and_then(|v| v.as_reference().ok()))
        .collect()
}

/// Delete signature dictionaries the document no longer reaches, in every
/// mode: an earlier revision's signature still names its signer, the place
/// and the time, and only Strip prunes unreferenced objects. Returns how many
/// went, which count as metadata removed.
fn drop_orphaned_signatures(doc: &mut Document, reached: &BTreeSet<ObjectId>, rights: &BTreeSet<ObjectId>) -> usize {
    let orphans: Vec<ObjectId> = doc
        .objects
        .iter()
        .filter(|(id, _)| !reached.contains(id) || rights.contains(id))
        .filter(|(_, o)| match o {
            Object::Dictionary(d) => is_signature(d),
            Object::Stream(s) => is_signature(&s.dict),
            _ => false,
        })
        .map(|(id, _)| *id)
        .collect();
    for id in &orphans {
        doc.objects.remove(id);
    }
    orphans.iter().filter(|id| !rights.contains(id)).count()
}

/// Remove Reader's usage rights from the catalog. A rewrite breaks their
/// signature, and a broken one makes Reader warn about the document; without
/// them the file is an ordinary form.
fn drop_usage_rights(doc: &mut Document) {
    let Ok(root) = doc.trailer.get(b"Root").and_then(Object::as_reference) else { return };
    let perms = match doc.get_object(root).and_then(Object::as_dict).and_then(|c| c.get(b"Perms")) {
        Ok(Object::Reference(id)) => Some(*id),
        _ => None,
    };
    let emptied = match perms {
        Some(id) => doc.get_object_mut(id).and_then(Object::as_dict_mut).map(|d| {
            d.remove(b"UR3");
            d.remove(b"UR");
            d.is_empty()
        }),
        None => doc.get_object_mut(root).and_then(Object::as_dict_mut).and_then(|c| c.get_mut(b"Perms"))
            .and_then(Object::as_dict_mut).map(|d| {
                d.remove(b"UR3");
                d.remove(b"UR");
                d.is_empty()
            }),
    };
    if matches!(emptied, Ok(true)) {
        if let Ok(catalog) = doc.get_object_mut(root).and_then(Object::as_dict_mut) {
            catalog.remove(b"Perms");
        }
    }
}

/// Refuse a document the rewrite would not write back whole.
///
/// An encrypted one, first. `lopdf` decrypts a document that opens with the
/// empty user password and drops its /Encrypt as it does, and the save then
/// writes it in the clear, its password and permissions gone. One it cannot
/// decrypt (a user password, a security handler it does not know, an
/// encryption dictionary in the trailer itself) it loads with no objects but
/// the encryption dictionary, and the save writes a file with no pages. The
/// first is caught by the decryption `lopdf` records, the second by the
/// /Encrypt it leaves in the trailer.
///
/// Then a document whose pages did not all load, however that came about:
/// no catalog leading to a page tree, or a page the tree names whose
/// dictionary is not there to read. The save writes only what was loaded, so
/// such a page would be missing from the result. `lopdf` keeps a slot for a
/// page it could not load and never consults /Count, so the pages are checked
/// one by one rather than counted.
fn refuse_unless_whole(doc: &Document) -> Result<(), Error> {
    if doc.trailer.has(b"Encrypt") || doc.encryption_state.is_some() {
        return Err(Error::Decode(
            "this PDF is encrypted, and a rewrite would remove its password and permissions or lose its pages".into(),
        ));
    }
    let tree = doc.catalog().and_then(|c| c.get(b"Pages")).and_then(|p| doc.dereference(p)).and_then(|(_, p)| p.as_dict());
    if tree.is_err() || doc.page_iter().any(|page| doc.get_dictionary(page).is_err()) {
        return Err(Error::Decode(
            "not all the pages of this PDF could be read, and a rewrite would lose the ones that could not".into(),
        ));
    }
    Ok(())
}

/// Re-encode the pictures inside a PDF, and remove what the document discloses.
///
/// `max_dpi` caps resolution, judged against the widest page. `mode` decides
/// whether each image is searched to a perceptual target or encoded once at a
/// fixed quality, exactly as a standalone picture would be.
pub fn rewrite(
    bytes: &[u8],
    mode: Mode,
    target: f64,
    fixed_quality: f32,
    max_probes: usize,
    max_dpi: Option<f32>,
) -> Result<Rewritten, Error> {
    let mut doc = Document::load_mem(bytes)
        .map_err(|e| Error::Decode(format!("this PDF could not be read: {e}")))?;
    refuse_unless_whole(&doc)?;

    // Any rewrite invalidates a digital signature, Strip included, and the
    // signature itself names the signer, the place and the time. Writing the
    // file anyway would hand back a document that claims a signature it no
    // longer carries.
    let rights = usage_rights(&doc);
    let (signed, reached) = signature_walk(&doc, &rights);
    if signed {
        return Err(Error::Signed);
    }
    // Strip writes every JBIG2 stream out byte for byte, so each is checked
    // before anything changes, and again before the save.
    let jbig2 = if mode == Mode::Strip {
        refuse_abbreviated_filters(&doc)?;
        jbig2_streams(&doc)?
    } else {
        Vec::new()
    };
    drop_usage_rights(&mut doc);
    let orphaned = drop_orphaned_signatures(&mut doc, &reached, &rights);

    let scripts = remove_scripts(&mut doc);
    let document_metadata = strip_document_metadata(&mut doc);
    let (pictures_cleaned, found_compressed) = strip_image_metadata(&mut doc, mode == Mode::Strip)?;
    let metadata_removed = orphaned + scripts + document_metadata + pictures_cleaned;

    // Strip means the pixels are not touched, in a PDF as anywhere else. The
    // document's own metadata has already gone, and so has the EXIF inside its
    // JPEG pictures; their scans keep every byte they arrived with.
    if mode == Mode::Strip {
        compress_where_smaller(&mut doc, &found_compressed);
        // Removing metadata and storing the cleaned pictures must not have
        // changed or removed a JBIG2 stream or a globals stream one draws
        // on. Pruning, next, removes only what nothing refers to.
        if jbig2_streams(&doc)? != jbig2 {
            return Err(uninspectable(b"JBIG2Decode"));
        }
        // An object nothing refers to any more is still written out by the
        // save, so a removed reference would leave its target (an annotation's
        // author, an editor's private data) in the file.
        doc.prune_objects();
        refuse_inline_pictures(&doc)?;
        let attachments = attachment_count(&doc);
        let mut out = Vec::new();
        doc.save_modern(&mut out)
            .map_err(|e| Error::Encode(format!("this PDF could not be written: {e}")))?;
        return Ok(Rewritten {
            data: out,
            images_rewritten: 0,
            images_seen: 0,
            metadata_removed,
            attachments,
            scripts,
            quality_fallback: false,
        });
    }

    let page_long_in = (longest_page_pt(&doc) / 72.0).max(1.0);

    // Collected first because re-encoding borrows the document mutably, one
    // object at a time, and the walk that finds them borrows it immutably.
    let candidates = image_candidates(&doc);

    let mut images_rewritten = 0usize;
    let mut quality_fallback = false;
    let images_seen = candidates.len();

    for id in candidates {
        let Ok(object) = doc.get_object(id) else { continue };
        let Ok(stream) = object.as_stream() else { continue };
        let filter = outermost_filter(stream);
        if filter.as_deref().map(is_untouchable_filter).unwrap_or(false) || !reencodable(&doc, &stream.dict) {
            continue;
        }
        let original_len = stream.content.len();
        // A space that names a profile over three components still describes
        // the samples after re-encoding, because nothing here converts colour:
        // the profile stays with the picture, which is the rule for every
        // other format. A DeviceGray source comes back as three channels.
        let keeps_space = stream
            .dict
            .get(b"ColorSpace")
            .ok()
            .and_then(|space| colour_components(&doc, space))
            == Some(3);
        let Some(image) = decode_image(&doc, stream, filter.as_deref()) else { continue };

        // The cap is on resolution, and resolution is pixels across the page
        // rather than pixels alone.
        let long_edge = image.width.max(image.height) as f32;
        let capped = match max_dpi {
            Some(dpi) if long_edge / page_long_in > dpi => {
                Some((dpi * page_long_in).round() as u32)
            }
            _ => None,
        };
        let Some((encoded, w, h, fell_back)) =
            encode_one(&image, mode, target, fixed_quality, max_probes, capped)
        else {
            continue;
        };
        quality_fallback |= fell_back;

        // Never grow: a picture already smaller than anything this can produce
        // keeps the bytes it arrived with.
        if encoded.len() >= original_len {
            continue;
        }

        let Ok(stream) = doc.get_object_mut(id).and_then(|o| o.as_stream_mut()) else { continue };
        stream.set_content(encoded);
        stream.dict.set("Filter", Object::Name(b"DCTDecode".to_vec()));
        stream.dict.set("Width", Object::Integer(w as i64));
        stream.dict.set("Height", Object::Integer(h as i64));
        if !keeps_space {
            stream.dict.set("ColorSpace", Object::Name(b"DeviceRGB".to_vec()));
        }
        stream.dict.set("BitsPerComponent", Object::Integer(8));
        // Parameters describing how the old bytes were packed say nothing true
        // about the new ones.
        stream.dict.remove(b"DecodeParms");
        stream.dict.remove(b"DecodeParams");
        // Says whether JPEG 2000 data carries its own alpha, and a JPEG has none.
        stream.dict.remove(b"SMaskInData");
        images_rewritten += 1;
    }
    // After re-encoding, which reads a JPEG only when it is stored bare.
    compress_where_smaller(&mut doc, &found_compressed);

    // Written the way a current producer writes: the small objects packed
    // into object streams and the cross-reference table as a stream. Written
    // one object at a time instead, every real document tried came back
    // larger than it arrived even with its metadata gone, and the never-grow
    // rule then refused all of them.
    let mut out = Vec::new();
    doc.save_modern(&mut out)
        .map_err(|e| Error::Encode(format!("this PDF could not be written: {e}")))?;

    Ok(Rewritten {
        data: out,
        images_rewritten,
        images_seen,
        metadata_removed,
        attachments: attachment_count(&doc),
        scripts,
        quality_fallback,
    })
}

/// Refuse, for Strip, a document that draws a picture inline (`BI` … `ID`
/// … `EI`, ISO 32000-1 8.9.7) under a filter that can carry metadata inside
/// the picture's data: DCTDecode, JPXDecode, JBIG2Decode, or any filter
/// that is not one of `SAMPLE_FILTERS`. A picture under none of those
/// holds its samples and nothing else.
///
/// Every stream drawn as content (`content_streams`) is searched, whatever
/// its own dictionary says it is, and refuses the document when it cannot
/// be decoded. Every other stream that decodes is searched too, unless it
/// is known to hold something else (`not_content`), since a reader may
/// draw it in a way not listed there. One that does not decode is passed
/// over, a JBIG2 picture among them: `decoded` does not undo JBIG2Decode.
/// The streams of a /Contents array are searched joined as well
/// (`contents_arrays`).
fn refuse_inline_pictures(doc: &Document) -> Result<(), Error> {
    let drawn = content_streams(doc);
    let known = not_content(doc);
    for (id, object) in &doc.objects {
        let Object::Stream(stream) = object else { continue };
        if !drawn.contains(id) && known.contains(id) {
            continue;
        }
        match decoded(doc, stream) {
            Some(data) => inline_pictures_allowed(&data)?,
            None if drawn.contains(id) => return Err(unread_content()),
            None => {}
        }
    }
    for streams in contents_arrays(doc) {
        let parts: Option<Vec<Vec<u8>>> =
            streams.iter().map(|id| decoded(doc, doc.get_object(*id).ok()?.as_stream().ok()?)).collect();
        if let Some(parts) = parts {
            inline_pictures_allowed(&parts.join(&b'\n'))?;
        }
    }
    Ok(())
}

/// The streams of every /Contents array written as an object of its own,
/// in order. A page draws them as one stream, joined by newlines (ISO
/// 32000-1 7.8.2), so an inline picture may start in one and go on in the
/// next.
fn contents_arrays(doc: &Document) -> Vec<Vec<ObjectId>> {
    doc.objects
        .values()
        .filter_map(|o| followed(doc, o.as_dict().ok()?, b"Contents"))
        .filter(|contents| matches!(contents, Object::Array(_)))
        .map(|contents| streams_at(doc, contents, false, 4))
        .collect()
}

/// Refuse `data` when it draws an inline picture squint cannot look inside,
/// or when its inline dictionaries could not be read (`draws_compressed_inline`).
fn inline_pictures_allowed(data: &[u8]) -> Result<(), Error> {
    match draws_compressed_inline(data) {
        Some(false) => Ok(()),
        Some(true) => Err(Error::Decode(
            "a page of this PDF draws a picture inline stored as JPEG, JPEG 2000, JBIG2 or a format squint does not know, which squint cannot look inside, so its metadata cannot be shown to be removed".into(),
        )),
        None => Err(unread_content()),
    }
}

fn unread_content() -> Error {
    Error::Decode(
        "a content stream in this PDF could not be read to its end, so a picture drawn inline in it cannot be shown to be free of metadata".into(),
    )
}

/// The filters that only unpack samples, by full and abbreviated name (ISO
/// 32000-1 Table 6 and Table 94).
const SAMPLE_FILTERS: [&[u8]; 12] = [
    b"FlateDecode", b"Fl", b"LZWDecode", b"LZW", b"RunLengthDecode", b"RL", b"ASCIIHexDecode", b"AHx", b"ASCII85Decode",
    b"A85", b"CCITTFaxDecode", b"CCF",
];

/// The most bytes from a `BI` that its dictionary is read through, which
/// keeps a stream holding many `BI /` from being read over and over to its
/// end. A real inline dictionary is at most a few kilobytes, the largest
/// entry an Indexed CMYK colour table written in hex, about 2 KB.
const INLINE_DICTIONARY_LIMIT: usize = 16 * 1024;

/// Whether `data` holds an inline picture's dictionary naming a filter
/// other than `SAMPLE_FILTERS` (`inline_filter_refused`); `None` when a
/// dictionary is still being read `INLINE_DICTIONARY_LIMIT` bytes on, which
/// no real one is. The bytes are not read as content syntax: every `BI`
/// followed by white space and comments or none, then `/`, is tried,
/// whatever byte comes before it (pdf.js takes `cmBI` to end in the
/// operator), after syntax a reader passes over, and inside another inline
/// picture's data, since readers do not agree on where that data ends.
/// `None` too when the dictionaries together take more reading than four
/// times the stream's length and four windows, which no real stream does.
fn draws_compressed_inline(data: &[u8]) -> Option<bool> {
    inline_search(data, 4 * data.len() + 4 * INLINE_DICTIONARY_LIMIT).0
}

/// `draws_compressed_inline`, reading at most `budget` bytes for all the
/// dictionaries together, with the bytes it read.
fn inline_search(data: &[u8], budget: usize) -> (Option<bool>, usize) {
    let mut examined = 0;
    for (i, _) in data.windows(2).enumerate().filter(|(_, pair)| *pair == b"BI") {
        let end = data.len().min(i + INLINE_DICTIONARY_LIMIT.min(budget - examined));
        let window = Scan::new(&data[..end]);
        let refused = inline_filter_refused(&window, skip_space(&window, i + 2));
        examined += window.far.get().min(end) - i;
        if window.far.get() > end && end < data.len() {
            return (None, examined);
        }
        if refused == Some(true) {
            return (Some(true), examined);
        }
    }
    (Some(false), examined)
}

/// Bytes read as content syntax, and one past the furthest index reading
/// asked for, which is past their end when reading ran out of them.
struct Scan<'a> {
    bytes: &'a [u8],
    far: Cell<usize>,
}

impl<'a> Scan<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Scan { bytes, far: Cell::new(0) }
    }

    fn get(&self, i: usize) -> Option<&'a u8> {
        self.far.set(self.far.get().max(i + 1));
        self.bytes.get(i)
    }
}

/// Read an inline picture's dictionary from `i`: name keys and their values
/// up to the `ID` that ends it. `None` when it does not read that way, so
/// is not a dictionary; otherwise whether any /F or /Filter entry is other
/// than a name or array of names from `SAMPLE_FILTERS` (a reference, a
/// number, another filter). An inline dictionary cannot hold a reference,
/// but pdf.js follows one.
fn inline_filter_refused(data: &Scan, mut i: usize) -> Option<bool> {
    if data.get(i) != Some(&b'/') {
        return None;
    }
    let mut refused = false;
    loop {
        i = skip_space(data, i);
        if data.get(i) != Some(&b'/') {
            return (data.bytes[i..regular_end(data, i)] == *b"ID").then_some(refused);
        }
        let key_end = regular_end(data, i + 1);
        let start = skip_space(data, key_end);
        let end = value_end(data, start, 0)?;
        if matches!(&unescaped_name(&data.bytes[i + 1..key_end])[..], b"F" | b"Filter") {
            refused |= !sample_filters_only(&data.bytes[start..end]);
        }
        i = end;
    }
}

/// Whether a filter value is a name, or an array of names, all of them
/// `SAMPLE_FILTERS`.
fn sample_filters_only(value: &[u8]) -> bool {
    let is_sample = |raw: &[u8]| SAMPLE_FILTERS.contains(&&unescaped_name(raw)[..]);
    let read = Scan::new(value);
    match value.first() {
        Some(b'/') => is_sample(&value[1..]),
        Some(b'[') => {
            let mut i = 1;
            loop {
                i = skip_space(&read, i);
                match value.get(i) {
                    Some(b']') => return true,
                    Some(b'/') => {
                        let end = regular_end(&read, i + 1);
                        if !is_sample(&value[i + 1..end]) {
                            return false;
                        }
                        i = end;
                    }
                    _ => return false,
                }
            }
        }
        _ => false,
    }
}

/// A name's characters with each `#` and two hex digits replaced by the
/// byte they stand for (ISO 32000-1 7.3.5).
fn unescaped_name(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while let Some(&b) = raw.get(i) {
        let hex = raw.get(i + 1..i + 3).filter(|h| h.iter().all(u8::is_ascii_hexdigit));
        match hex.and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok()) {
            Some(byte) if b == b'#' => {
                out.push(byte);
                i += 3;
            }
            _ => {
                out.push(b);
                i += 1;
            }
        }
    }
    out
}

/// Streams known to hold something other than content: attached files
/// (`embedded_files`); those whose own dictionary says so (`holds_data`);
/// those the catalog names as data (`catalog_data`); and by the entries
/// that name them, font programs, colour profiles, XMP packets, pictures
/// (masks and thumbnails), JBIG2 global segments, CID font tables and
/// sounds (`NAMED_NOT_CONTENT`, the stream of an ICCBased colour space).
fn not_content(doc: &Document) -> BTreeSet<ObjectId> {
    let mut known = embedded_files(doc);
    known.extend(catalog_data(doc));
    for (id, object) in &doc.objects {
        if matches!(object, Object::Stream(s) if holds_data(doc, &s.dict)) {
            known.insert(*id);
        }
        not_content_named(doc, object, &mut known);
    }
    known
}

/// Whether a stream's own dictionary, its values followed through
/// references, says it holds data: a picture (/Subtype /Image); a sampled
/// function (/FunctionType 0); the vertices of a mesh shading (/ShadingType
/// 4 to 7, ISO 32000-1 8.7.4.5.5 to 8.7.4.5.8); a threshold array
/// (/HalftoneType 6, 10 or 16, 10.5.5.3 to 10.5.5.5); and, by its /Type, an
/// XMP packet, an object or cross-reference stream, 3D artwork (13.6.3) or a
/// sound (13.3).
fn holds_data(doc: &Document, dict: &lopdf::Dictionary) -> bool {
    let name_at = |key: &[u8]| followed(doc, dict, key).and_then(|o| o.as_name().ok());
    let number_at = |key: &[u8]| followed(doc, dict, key).and_then(|o| o.as_i64().ok());
    name_at(b"Subtype") == Some(&b"Image"[..])
        || number_at(b"FunctionType") == Some(0)
        || matches!(number_at(b"ShadingType"), Some(4..=7))
        || matches!(number_at(b"HalftoneType"), Some(6 | 10 | 16))
        || matches!(name_at(b"Type"), Some(b"Metadata" | b"ObjStm" | b"XRef" | b"3D" | b"Sound"))
}

/// Streams the catalog names as data: the XML packets of an XFA form, which
/// /AcroForm /XFA gives as one stream or an array of names and streams (ISO
/// 32000-1 12.7.8), and every stream a document security store reaches,
/// its certificates, OCSP responses, CRLs and timestamps (/DSS and its /VRI
/// entries, ISO 32000-2 12.8.4.3).
fn catalog_data(doc: &Document) -> Vec<ObjectId> {
    let Ok(catalog) = doc.catalog() else { return Vec::new() };
    let mut found = Vec::new();
    if let Some(Object::Dictionary(form)) = followed(doc, catalog, b"AcroForm") {
        if let Ok(xfa) = form.get(b"XFA") {
            found.extend(streams_at(doc, xfa, false, 4));
        }
    }
    if let Ok(store) = catalog.get(b"DSS") {
        found.extend(streams_at(doc, store, true, 10));
    }
    found
}

/// Streams that hold an attached file: those whose /Type is EmbeddedFile,
/// and those an /EF dictionary anywhere names, since /Type on them is
/// optional. No mode reads or changes them.
fn embedded_files(doc: &Document) -> BTreeSet<ObjectId> {
    let mut files = BTreeSet::new();
    for (id, object) in &doc.objects {
        if let Object::Stream(s) = object {
            if followed(doc, &s.dict, b"Type").and_then(|o| o.as_name().ok()) == Some(&b"EmbeddedFile"[..]) {
                files.insert(*id);
            }
        }
        embedded_files_named(doc, object, &mut files);
    }
    files
}

/// Add to `files` the streams that the /EF dictionaries written inside
/// `object` name.
fn embedded_files_named(doc: &Document, object: &Object, files: &mut BTreeSet<ObjectId>) {
    let dict = match object {
        Object::Array(items) => {
            items.iter().for_each(|o| embedded_files_named(doc, o, files));
            return;
        }
        Object::Dictionary(d) => d,
        Object::Stream(s) => &s.dict,
        _ => return,
    };
    if let Some(Object::Dictionary(ef)) = followed(doc, dict, b"EF") {
        files.extend(ef.iter().filter_map(|(_, v)| v.as_reference().ok()));
    }
    dict.iter().for_each(|(_, v)| embedded_files_named(doc, v, files));
}

/// Entries whose stream holds something other than content: font programs,
/// an output profile, an XMP packet, a picture's soft mask or stencil mask,
/// a page's thumbnail picture, JBIG2 global segments, a CID font's glyph
/// map and glyph set, and the sound of a sound annotation or action (ISO
/// 32000-1 12.5.6.16, 12.6.4.8). An /SMask that is a dictionary is a
/// soft-mask group, whose /G is drawn content (`content_streams`).
const NAMED_NOT_CONTENT: [&[u8]; 12] = [
    b"FontFile", b"FontFile2", b"FontFile3", b"DestOutputProfile", b"Metadata", b"SMask", b"Mask", b"Thumb", b"JBIG2Globals",
    b"CIDToGIDMap", b"CIDSet", b"Sound",
];

/// Add to `known` the streams that the arrays and dictionaries written
/// inside `object` name as holding something other than content.
fn not_content_named(doc: &Document, object: &Object, known: &mut BTreeSet<ObjectId>) {
    let dict = match object {
        Object::Array(items) => {
            let first = items.first().and_then(|o| doc.dereference(o).ok()).and_then(|(_, o)| o.as_name().ok());
            if first == Some(&b"ICCBased"[..]) {
                known.extend(items.get(1).and_then(|o| o.as_reference().ok()));
            }
            items.iter().for_each(|o| not_content_named(doc, o, known));
            return;
        }
        Object::Dictionary(d) => d,
        Object::Stream(s) => &s.dict,
        _ => return,
    };
    for key in NAMED_NOT_CONTENT {
        known.extend(dict.get(key).ok().and_then(|o| o.as_reference().ok()));
    }
    dict.iter().for_each(|(_, v)| not_content_named(doc, v, known));
}

/// Every stream the document draws as content: form XObjects and tiling
/// patterns by their own dictionaries, the type followed through a
/// reference, whatever a /Contents, /CharProcs or /AP entry anywhere in
/// the document refers to, and the group /G of every dictionary that is an
/// /SMask value or names an /S, which pdf.js draws as a form whatever the
/// /S and whatever the group's own dictionary say.
fn content_streams(doc: &Document) -> BTreeSet<ObjectId> {
    let mut found = BTreeSet::new();
    for (id, object) in &doc.objects {
        match object {
            Object::Stream(s) => {
                let subtype = followed(doc, &s.dict, b"Subtype").and_then(|o| o.as_name().ok());
                let pattern = followed(doc, &s.dict, b"PatternType").and_then(|o| o.as_i64().ok());
                if subtype == Some(&b"Form"[..]) || pattern == Some(1) {
                    found.insert(*id);
                }
                content_streams_named(doc, &s.dict, &mut found);
            }
            other => content_streams_in(doc, other, &mut found),
        }
    }
    found
}

/// Add the streams that the dictionaries written inside `object` name as
/// /Contents, /CharProcs or /AP.
fn content_streams_in(doc: &Document, object: &Object, found: &mut BTreeSet<ObjectId>) {
    match object {
        Object::Array(items) => items.iter().for_each(|o| content_streams_in(doc, o, found)),
        Object::Dictionary(d) => content_streams_named(doc, d, found),
        _ => {}
    }
}

fn content_streams_named(doc: &Document, dict: &lopdf::Dictionary, found: &mut BTreeSet<ObjectId>) {
    if let Ok(contents) = dict.get(b"Contents") {
        found.extend(streams_at(doc, contents, false, 4));
    }
    for key in [&b"CharProcs"[..], b"AP"] {
        if let Ok(value) = dict.get(key) {
            found.extend(streams_at(doc, value, true, 6));
        }
    }
    let has_kind = followed(doc, dict, b"S").is_some_and(|o| o.as_name().is_ok());
    if let (true, Ok(group)) = (has_kind, dict.get(b"G")) {
        found.extend(streams_at(doc, group, false, 4));
    }
    if let Some(Object::Dictionary(mask)) = followed(doc, dict, b"SMask") {
        if let Ok(group) = mask.get(b"G") {
            found.extend(streams_at(doc, group, false, 4));
        }
    }
    dict.iter().for_each(|(_, v)| content_streams_in(doc, v, found));
}

/// The streams `object` is or refers to, through arrays and, with
/// `through_dicts`, dictionary values, following at most `hops` steps.
fn streams_at(doc: &Document, object: &Object, through_dicts: bool, hops: usize) -> Vec<ObjectId> {
    let Some(hops) = hops.checked_sub(1) else { return Vec::new() };
    match object {
        Object::Reference(id) => match doc.get_object(*id) {
            Ok(Object::Stream(_)) => vec![*id],
            Ok(other) => streams_at(doc, other, through_dicts, hops),
            Err(_) => Vec::new(),
        },
        Object::Array(items) => items.iter().flat_map(|o| streams_at(doc, o, through_dicts, hops)).collect(),
        Object::Dictionary(d) if through_dicts => d.iter().flat_map(|(_, v)| streams_at(doc, v, through_dicts, hops)).collect(),
        _ => Vec::new(),
    }
}

fn is_white(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}

fn is_delimiter(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

fn is_regular(b: u8) -> bool {
    !is_white(b) && !is_delimiter(b)
}

/// Past white space and comments from `i`.
fn skip_space(data: &Scan, mut i: usize) -> usize {
    loop {
        while data.get(i).is_some_and(|b| is_white(*b)) {
            i += 1;
        }
        if data.get(i) != Some(&b'%') {
            return i;
        }
        while data.get(i).is_some_and(|b| *b != b'\n' && *b != b'\r') {
            i += 1;
        }
    }
}

fn regular_end(data: &Scan, mut i: usize) -> usize {
    while data.get(i).is_some_and(|b| is_regular(*b)) {
        i += 1;
    }
    i
}

/// Where the object that starts at `i` ends: a name, a literal or hex
/// string, an array, a dictionary, a reference (`5 0 R`), a brace, or a run
/// of regular characters (a number, `true`, `null`, or a word pdf.js would
/// take as a command). A hex string ends at its first `>` whatever comes
/// before it, since pdf.js skips bytes that are not hex digits. `None` for
/// anything else, and for an array or dictionary nested past 32 levels.
fn value_end(data: &Scan, i: usize, depth: usize) -> Option<usize> {
    if depth > 32 {
        return None;
    }
    match *data.get(i)? {
        b'/' => Some(regular_end(data, i + 1)),
        b'(' => string_end(data, i),
        b'<' if data.get(i + 1) == Some(&b'<') => elements_end(data, i + 2, b">>", depth),
        b'<' => {
            let mut close = i + 1;
            while *data.get(close)? != b'>' {
                close += 1;
            }
            Some(close + 1)
        }
        b'[' => elements_end(data, i + 1, b"]", depth),
        b'{' | b'}' => Some(i + 1),
        b if is_regular(b) => {
            let end = regular_end(data, i);
            Some(reference_end(data, i, end).unwrap_or(end))
        }
        _ => None,
    }
}

/// Where a reference ends whose object number is `data[start..end]`: two
/// unsigned integers, then `R`.
fn reference_end(data: &Scan, start: usize, end: usize) -> Option<usize> {
    let digits = |from: usize, to: usize| to > from && data.bytes[from..to].iter().all(u8::is_ascii_digit);
    let generation = skip_space(data, end);
    let generation_end = regular_end(data, generation);
    let r = skip_space(data, generation_end);
    let r_end = regular_end(data, r);
    (digits(start, end) && digits(generation, generation_end) && data.bytes[r..r_end] == *b"R").then_some(r_end)
}

/// Where an array or dictionary whose elements start at `i` ends, just past
/// `close`, every element read by `value_end`.
fn elements_end(data: &Scan, mut i: usize, close: &[u8], depth: usize) -> Option<usize> {
    loop {
        i = skip_space(data, i);
        if close.iter().enumerate().all(|(k, c)| data.get(i + k) == Some(c)) {
            return Some(i + close.len());
        }
        i = value_end(data, i, depth + 1)?;
    }
}

/// Where the literal string opening at `i` ends, balanced parentheses and
/// backslash escapes taken into account.
fn string_end(data: &Scan, i: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut j = i;
    loop {
        match *data.get(j)? {
            b'\\' => j += 1,
            b'(' => depth += 1,
            b')' => {
                depth -= 1;
                if depth == 0 {
                    return Some(j + 1);
                }
            }
            _ => {}
        }
        j += 1;
    }
}

/// Draw a picture smaller, through the same filter every other cap here uses.
fn downscaled(picture: &Image, edge: u32) -> Option<Image> {
    let buffer =
        image::RgbImage::from_raw(picture.width as u32, picture.height as u32, picture.flat())?;
    let smaller = crate::capped(image::DynamicImage::ImageRgb8(buffer), Some(edge)).to_rgb8();
    let (w, h) = (smaller.width() as usize, smaller.height() as usize);
    Some(Image::from_rgb8(&smaller.into_raw(), w, h))
}

/// Encode one picture the way the mode asks for, with the size it came out as
/// and whether a quality search was skipped for its size.
fn encode_one(
    image: &Image,
    mode: Mode,
    target: f64,
    fixed_quality: f32,
    max_probes: usize,
    cap: Option<u32>,
) -> Option<(Vec<u8>, usize, usize, bool)> {
    let scaled;
    let image = match cap {
        Some(edge) => {
            scaled = downscaled(image, edge)?;
            &scaled
        }
        None => image,
    };
    let too_large = image.width.saturating_mul(image.height) > crate::max_quality_pixels();
    let encoded = match mode {
        Mode::Quality if image.shorter_side() >= crate::MIN_PERCEPTUAL_DIM && !too_large => {
            // No size to beat here: the caller compares against the stream it
            // is replacing, which is a different thing from this picture alone.
            search_as(OutputFormat::Jpeg, image, target, max_probes, None, None)
                .ok()
                .map(|r| r.data)?
        }
        _ => encode_jpeg(image, fixed_quality, None).ok()?,
    };
    Some((encoded, image.width, image.height, mode == Mode::Quality && too_large))
}

/// Remove what the document says about itself.
///
/// The same rule the other formats follow: keep what is needed to render and
/// drop the rest by exclusion, so a producer field nobody has heard of yet
/// leaves without being named. `/Info` carries the author, the application and
/// the times the file was written; `/Metadata` is an XMP packet that usually
/// repeats all of it and often more, and sits on the catalog, then again on
/// pages, pictures and fonts that were made by a tool that signs its work.
///
/// An XMP packet is a stream of its own that a `/Metadata` entry points at,
/// and `save_to` writes every stream the document holds whether anything
/// still points at it or not. Taking the entry off the dictionary leaves the
/// packet's plain text in the file for anyone with a text editor, so the
/// stream goes from the object table as well.
fn strip_document_metadata(doc: &mut Document) -> usize {
    let mut removed = 0;

    // The trailer usually points at the info dictionary; emptying it is enough,
    // and leaves a valid reference for any reader that expects one. A writer
    // may also put the dictionary in the trailer itself, and that copy is
    // emptied in place.
    match doc.trailer.get(b"Info").cloned() {
        Ok(Object::Reference(id)) => {
            if let Ok(info) = doc.get_dictionary_mut(id) {
                removed += info.len();
                *info = lopdf::Dictionary::new();
            }
        }
        Ok(Object::Dictionary(info)) => {
            removed += info.len();
            doc.trailer.set("Info", lopdf::Dictionary::new());
        }
        _ => {}
    }

    let mut packets: BTreeSet<ObjectId> = BTreeSet::new();
    for (id, object) in doc.objects.iter_mut() {
        let dict = match object {
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &mut stream.dict,
            _ => continue,
        };
        // A packet nothing points at any more, left behind by an earlier
        // writer, is still in the file and still says what it says.
        let is_packet = dict
            .get(b"Type")
            .and_then(|t| t.as_name())
            .map(|n| n == b"Metadata")
            .unwrap_or(false);
        if is_packet {
            packets.insert(*id);
        }
        if let Some(entry) = dict.remove(b"Metadata") {
            removed += 1;
            if let Ok(target) = entry.as_reference() {
                packets.insert(target);
            }
        }
    }
    for id in packets {
        doc.delete_object(id);
    }

    // A PDF 1.5 cross-reference stream is an object whose dictionary is the
    // trailer, info dictionary included when the writer put it there directly.
    // lopdf loads it like any other object and writes it back out beside the
    // fresh cross-reference it builds on save, so the old trailer, author and
    // all, would ride along. It describes the file as it arrived and nothing
    // reads it once the document is rewritten.
    let stale_xref: Vec<ObjectId> = doc
        .objects
        .iter()
        .filter(|(_, o)| {
            o.as_stream().ok().and_then(|s| s.dict.get(b"Type").ok()).and_then(|t| t.as_name().ok())
                == Some(&b"XRef"[..])
        })
        .map(|(id, _)| *id)
        .collect();
    for id in stale_xref {
        doc.objects.remove(&id);
    }

    removed += strip_annotations_and_piece_info(doc);
    refresh_file_id(doc);
    removed
}

/// Whether a dictionary is a JavaScript action: one whose /S is /JavaScript,
/// or any that carries a /JS script, which a rendition action can as well.
fn is_script_action(dict: &lopdf::Dictionary) -> bool {
    dict.has(b"JS") || dict.get(b"S").and_then(Object::as_name).map(|n| n == b"JavaScript").unwrap_or(false)
}

/// Whether a value is a JavaScript action, written inline or as a reference
/// to one of `scripts`.
fn is_script(value: &Object, scripts: &BTreeSet<ObjectId>) -> bool {
    match value {
        Object::Reference(id) => scripts.contains(id),
        Object::Dictionary(d) => is_script_action(d),
        _ => false,
    }
}

/// Remove every JavaScript action from the document, and return how many.
///
/// A script is a payload of its own in a file being shared, and the scripts a
/// document carries commonly write the author or the tool into it. They are
/// reached four ways: the catalog's /Names /JavaScript tree, run when the
/// document opens; /OpenAction; an /AA dictionary of trigger actions on the
/// catalog, a page, an annotation or a field; and an /A or /Next action on a
/// link or an outline item. Every entry whose value is a JavaScript action is
/// removed wherever it sits, the /JavaScript tree goes whole, an /AA left
/// with nothing in it goes, and the action objects, their script streams and
/// the tree's nodes are deleted, because the save writes every object whether
/// anything refers to it or not.
fn remove_scripts(doc: &mut Document) -> usize {
    let mut scripts: BTreeSet<ObjectId> = BTreeSet::new();
    let mut doomed: BTreeSet<ObjectId> = BTreeSet::new();
    for (id, object) in &doc.objects {
        let dict = match object {
            Object::Dictionary(d) => d,
            Object::Stream(s) => &s.dict,
            _ => continue,
        };
        if is_script_action(dict) {
            scripts.insert(*id);
            if let Ok(Object::Reference(body)) = dict.get(b"JS") {
                doomed.insert(*body);
            }
        }
    }
    doomed.extend(remove_javascript_tree(doc));

    let mut inline = 0;
    let mut emptied: BTreeSet<ObjectId> = BTreeSet::new();
    for (id, object) in doc.objects.iter_mut() {
        if scripts.contains(id) {
            continue;
        }
        inline += scrub_scripts(object, &scripts);
        if matches!(object, Object::Dictionary(d) if d.is_empty()) {
            emptied.insert(*id);
        }
    }
    // An /AA held as an object of its own and emptied above.
    for object in doc.objects.values_mut() {
        let dict = match object {
            Object::Dictionary(d) => d,
            Object::Stream(s) => &mut s.dict,
            _ => continue,
        };
        if matches!(dict.get(b"AA"), Ok(Object::Reference(aa)) if emptied.contains(aa)) {
            dict.remove(b"AA");
        }
    }
    for id in scripts.iter().chain(&doomed) {
        doc.objects.remove(id);
    }
    scripts.len() + inline
}

/// Take the /JavaScript tree off the catalog's /Names, returning the ids of
/// its nodes. Every value in the tree is a script, so nothing in it is kept.
fn remove_javascript_tree(doc: &mut Document) -> BTreeSet<ObjectId> {
    let Ok(root) = doc.trailer.get(b"Root").and_then(Object::as_reference) else { return BTreeSet::new() };
    let names = match doc.get_object(root).and_then(Object::as_dict).and_then(|c| c.get(b"Names")) {
        Ok(Object::Reference(id)) => Some(*id),
        _ => None,
    };
    let tree = match names {
        Some(id) => doc.get_object_mut(id).and_then(Object::as_dict_mut).ok().and_then(|n| n.remove(b"JavaScript")),
        None => doc
            .get_object_mut(root)
            .and_then(Object::as_dict_mut)
            .and_then(|c| c.get_mut(b"Names"))
            .and_then(Object::as_dict_mut)
            .ok()
            .and_then(|n| n.remove(b"JavaScript")),
    };
    let mut nodes = BTreeSet::new();
    let mut stack: Vec<Object> = tree.into_iter().collect();
    while let Some(node) = stack.pop() {
        let dict = match node {
            Object::Reference(id) => {
                if !nodes.insert(id) {
                    continue;
                }
                match doc.get_object(id).and_then(Object::as_dict) {
                    Ok(d) => d.clone(),
                    Err(_) => continue,
                }
            }
            Object::Dictionary(d) => d,
            _ => continue,
        };
        if let Ok(Object::Array(kids)) = dict.get(b"Kids") {
            stack.extend(kids.iter().cloned());
        }
    }
    nodes
}

/// Remove script actions from one object and everything written inside it,
/// returning how many of them were written inline. One referred to by id is
/// counted where it is deleted.
fn scrub_scripts(object: &mut Object, scripts: &BTreeSet<ObjectId>) -> usize {
    match object {
        Object::Dictionary(d) => scrub_script_entries(d, scripts),
        Object::Stream(s) => scrub_script_entries(&mut s.dict, scripts),
        Object::Array(items) => {
            let inline = items.iter().filter(|o| matches!(o, Object::Dictionary(d) if is_script_action(d))).count();
            items.retain(|o| !is_script(o, scripts));
            inline + items.iter_mut().map(|o| scrub_scripts(o, scripts)).sum::<usize>()
        }
        _ => 0,
    }
}

fn scrub_script_entries(dict: &mut lopdf::Dictionary, scripts: &BTreeSet<ObjectId>) -> usize {
    let found: Vec<(Vec<u8>, bool)> = dict
        .iter()
        .filter(|(_, v)| is_script(v, scripts))
        .map(|(k, v)| (k.clone(), matches!(v, Object::Dictionary(_))))
        .collect();
    let mut inline = 0;
    for (key, written_inline) in found {
        dict.remove(&key);
        inline += usize::from(written_inline);
    }
    for (_, value) in dict.iter_mut() {
        inline += scrub_scripts(value, scripts);
    }
    if matches!(dict.get(b"AA"), Ok(Object::Dictionary(aa)) if aa.is_empty()) {
        dict.remove(b"AA");
    }
    if matches!(dict.get(b"Next"), Ok(Object::Array(next)) if next.is_empty()) {
        dict.remove(b"Next");
    }
    inline
}

/// Who wrote each comment and when, and an application's private editing
/// data. An annotation's /T names its author and /M and /CreationDate date it;
/// its /Contents is the comment itself and stays. /PieceInfo, on a page or the
/// catalog, is where Illustrator, Acrobat and others keep their own data, and
/// /LastModified dates the page. A page may hold its annotations in an array
/// of its own, through a reference to one, or as dictionaries in the array.
///
/// An annotation can also be reached without being in any /Annots: as a form
/// field's widget, through the AcroForm's /Fields and each field's /Kids; as
/// the comment another replies to, through /IRT; and as a comment's pop-up,
/// through /Popup. Those are scrubbed too, and whatever is reached through
/// /Fields or /Kids keeps its /T, which there is a field's name.
fn strip_annotations_and_piece_info(doc: &mut Document) -> usize {
    let mut removed = 0;
    let mut annotations: BTreeSet<ObjectId> = BTreeSet::new();
    let mut arrays: BTreeSet<ObjectId> = BTreeSet::new();
    for object in doc.objects.values_mut() {
        let dict = match object {
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &mut stream.dict,
            _ => continue,
        };
        for key in [&b"PieceInfo"[..], b"LastModified"] {
            removed += usize::from(dict.remove(key).is_some());
        }
        match dict.get_mut(b"Annots") {
            Ok(Object::Array(items)) => removed += scrub_annotation_array(items, &mut annotations),
            Ok(Object::Reference(id)) => {
                arrays.insert(*id);
            }
            _ => {}
        }
    }
    for id in arrays {
        if let Ok(Object::Array(items)) = doc.get_object_mut(id) {
            removed += scrub_annotation_array(items, &mut annotations);
        }
    }
    let fields = reached_annotations(doc, &mut annotations);
    for id in annotations {
        if let Ok(annot) = doc.get_dictionary_mut(id) {
            removed += if fields.contains(&id) { scrub_dates(annot) } else { scrub_annotation(annot) };
        }
    }
    removed
}

/// Add to `annotations` every annotation and field reached from it through
/// /IRT and /Popup, and from the AcroForm's /Fields through /Kids. Returns
/// the ones reached as fields.
fn reached_annotations(doc: &Document, annotations: &mut BTreeSet<ObjectId>) -> BTreeSet<ObjectId> {
    let reference = |o: &Object| o.as_reference().ok();
    let resolved = |o: &Object| -> Option<lopdf::Dictionary> {
        match o {
            Object::Reference(id) => doc.get_object(*id).and_then(Object::as_dict).ok().cloned(),
            Object::Dictionary(d) => Some(d.clone()),
            _ => None,
        }
    };
    let array = |o: &Object| -> Vec<Object> {
        match o {
            Object::Reference(id) => doc.get_object(*id).and_then(Object::as_array).cloned().unwrap_or_default(),
            Object::Array(items) => items.clone(),
            _ => Vec::new(),
        }
    };
    let roots = doc
        .catalog()
        .ok()
        .and_then(|c| c.get(b"AcroForm").ok())
        .and_then(resolved)
        .and_then(|form| form.get(b"Fields").ok().map(array))
        .unwrap_or_default();

    let mut fields = BTreeSet::new();
    let mut stack: Vec<(ObjectId, bool)> = annotations.iter().map(|id| (*id, false)).collect();
    stack.extend(roots.iter().filter_map(reference).map(|id| (id, true)));
    let mut seen: BTreeSet<(ObjectId, bool)> = BTreeSet::new();
    while let Some((id, as_field)) = stack.pop() {
        if !seen.insert((id, as_field)) {
            continue;
        }
        annotations.insert(id);
        if as_field {
            fields.insert(id);
        }
        let Ok(dict) = doc.get_dictionary(id) else { continue };
        for key in [&b"IRT"[..], b"Popup"] {
            if let Some(next) = dict.get(key).ok().and_then(reference) {
                stack.push((next, false));
            }
        }
        if as_field {
            if let Ok(kids) = dict.get(b"Kids") {
                stack.extend(array(kids).iter().filter_map(reference).map(|kid| (kid, true)));
            }
        }
    }
    fields
}

/// Remove an annotation's or a field's dates and nothing else.
fn scrub_dates(annot: &mut lopdf::Dictionary) -> usize {
    [&b"M"[..], b"CreationDate"].iter().map(|key| usize::from(annot.remove(key).is_some())).sum()
}

/// Scrub the annotations held in an /Annots array itself, and collect the ones
/// it refers to.
fn scrub_annotation_array(items: &mut [Object], referred: &mut BTreeSet<ObjectId>) -> usize {
    let mut removed = 0;
    for item in items {
        match item {
            Object::Reference(id) => {
                referred.insert(*id);
            }
            Object::Dictionary(annot) => removed += scrub_annotation(annot),
            _ => {}
        }
    }
    removed
}

/// Remove an annotation's author and dates. A form field's widget keeps its
/// /T: there it is the field's name, which the form is filled, scripted and
/// submitted by, not a person.
fn scrub_annotation(annot: &mut lopdf::Dictionary) -> usize {
    let is_field = annot.has(b"FT")
        || annot.get(b"Subtype").and_then(|s| s.as_name()).map(|n| n == b"Widget").unwrap_or(false);
    let mut removed = scrub_dates(annot);
    if !is_field {
        removed += usize::from(annot.remove(b"T").is_some());
    }
    removed
}

/// Replace the trailer's /ID, which ties this file to every other copy and
/// version of the same document, with a fresh one. An encrypted document's
/// keys are derived from its /ID, so it is left alone there. Not counted as
/// metadata removed: nearly every PDF has one, and counting it would make a
/// second Strip report something removed every time.
fn refresh_file_id(doc: &mut Document) {
    if doc.trailer.has(b"Encrypt") || !doc.trailer.has(b"ID") {
        return;
    }
    use std::hash::{BuildHasher, Hasher};
    let random = std::collections::hash_map::RandomState::new();
    let mut id = Vec::with_capacity(16);
    for half in 0..2u8 {
        let mut h = random.build_hasher();
        h.write_u8(half);
        id.extend_from_slice(&h.finish().to_le_bytes());
    }
    let fresh = Object::String(id, lopdf::StringFormat::Hexadecimal);
    doc.trailer.set("ID", Object::Array(vec![fresh.clone(), fresh]));
}

/// Remove EXIF, XMP and the other application segments from the JPEG pictures
/// inside a document, the way a JPEG Strip does, leaving each scan byte for
/// byte. A scanner or img2pdf stores a photograph as its whole JPEG file, GPS
/// and camera serial included; ReportLab and qpdf wrap it in ASCII or Flate
/// first. Outer filters are undone, each as a content stream's are
/// (`undo_filters`), and the stripped JPEG is stored bare, or under Flate
/// when it was found compressed and that is smaller (`compress_where_smaller`).
///
/// JPEG 2000 pictures lose their XML, UUID and other non-picture boxes and
/// their codestream comments the same way.
///
/// A picture is an image XObject, or any stream whose filters name JPEG,
/// JPEG 2000 or JBIG2: pdf.js decodes a /SMask or /Mask as a picture
/// without asking for /Subtype, and a thumbnail is a picture by where it
/// sits. Only image XObjects are re-encoded (`image_candidates`). An
/// attached file (`embedded_files`) is not a picture, whatever its
/// dictionary says, and is neither read nor changed.
///
/// With `strict`, which Strip asks for, a picture whose filters cannot be
/// undone, whose JPEG or JPEG 2000 data does not walk, or which is stored
/// under a filter this does not know refuses the document, because what it
/// carries cannot be shown to be gone. A JBIG2 picture is left as it is:
/// Strip has checked it already (`jbig2_streams`), whatever its /Subtype.
///
/// A picture, or a stream naming a JPEG, JPEG 2000 or JBIG2 filter, that
/// carries /F or /DP is not looked inside: pdf.js reads those as /Filter
/// and /DecodeParms on any stream, where the standard reads /F as an
/// external file. Strip refuses the document for it, for /DP or an /F
/// holding a filter already (`refuse_abbreviated_filters`), and here for an
/// /F holding a file specification. Without `strict` such a stream is left
/// as it is.
///
/// Returns the number of pictures that lost metadata, and those of them
/// that were found under a compressing filter, for `compress_where_smaller`.
fn strip_image_metadata(doc: &mut Document, strict: bool) -> Result<(usize, Vec<ObjectId>), Error> {
    let unreadable = || Error::Decode("a picture inside this PDF could not be read, so its metadata cannot be shown to be removed".into());
    let files = embedded_files(doc);
    let mut work = Vec::new();
    for (id, object) in &doc.objects {
        let Ok(stream) = object.as_stream() else { continue };
        if files.contains(id) {
            continue;
        }
        let picture = is_image(doc, &stream.dict) || names_coded_picture(doc, &stream.dict);
        if picture && (stream.dict.has(b"F") || stream.dict.has(b"DP")) {
            if strict {
                return Err(unreadable());
            }
            continue;
        }
        if !picture || !stream.dict.has(b"Filter") {
            // No filter: the stream is bare samples, with nowhere to hold metadata.
            continue;
        }
        let Some(filters) = filter_names(doc, &stream.dict) else {
            if strict {
                return Err(unreadable());
            }
            continue;
        };
        match filters.last().map(Vec::as_slice) {
            None => {}
            Some(b"DCTDecode" | b"JPXDecode") => work.push((*id, filters)),
            Some(last) if decodes_to_samples(last) => {}
            Some(b"JBIG2Decode") if strict => {}
            Some(last) if strict => return Err(uninspectable(last)),
            Some(_) => {}
        }
    }

    let mut stripped = 0;
    let mut found_compressed = Vec::new();
    for (id, filters) in work {
        if clean_picture(doc, id, &filters, strict)? {
            stripped += 1;
            if filters.iter().any(|f| matches!(f.as_slice(), b"FlateDecode" | b"LZWDecode" | b"RunLengthDecode")) {
                found_compressed.push(id);
            }
        }
    }
    Ok((stripped, found_compressed))
}

/// Store each picture of `ids`, stored bare under its own filter, under
/// Flate as well when that is smaller. A picture found under Flate, LZW or
/// RunLength can be larger bare than it arrived, and the document then
/// larger than the original. Flate goes first with no parameters, and the
/// picture keeps its own: /DecodeParms stays absent, or becomes null and
/// the picture's.
fn compress_where_smaller(doc: &mut Document, ids: &[ObjectId]) {
    for id in ids {
        let Ok(stream) = doc.get_object_mut(*id).and_then(Object::as_stream_mut) else { continue };
        let Ok(own @ Object::Name(_)) = stream.dict.get(b"Filter").cloned() else { continue };
        let Some(compressed) = zlib_compressed(&stream.content).filter(|c| c.len() < stream.content.len()) else { continue };
        stream.dict.set("Filter", vec![Object::Name(b"FlateDecode".to_vec()), own]);
        if let Ok(params) = stream.dict.get(b"DecodeParms").cloned() {
            stream.dict.set("DecodeParms", vec![Object::Null, params]);
        }
        stream.set_content(compressed);
    }
}

/// `data` as one zlib stream at the strongest compression.
fn zlib_compressed(data: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write;
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::best());
    encoder.write_all(data).ok()?;
    encoder.finish().ok()
}

/// Remove the metadata of picture `id`, whose filters are `filters` and the
/// last of them DCTDecode or JPXDecode, and store it bare under that filter
/// with the parameters given for it, resolved. Whether anything was
/// removed; with `strict`, an error when the picture cannot be read.
fn clean_picture(doc: &mut Document, id: ObjectId, filters: &[Vec<u8>], strict: bool) -> Result<bool, Error> {
    let unreadable = || Error::Decode("a picture inside this PDF could not be read, so its metadata cannot be shown to be removed".into());
    let Ok(stream) = doc.get_object(id).and_then(Object::as_stream) else { return Ok(false) };
    let (outer, last) = filters.split_at(filters.len() - 1);
    let read = filter_chain(doc, &stream.dict).and_then(|(_, params)| {
        let data = undo_filters(&stream.content, outer, &params[..outer.len()], MAX_DECODED)?;
        Some((data, params.last().cloned().unwrap_or(Object::Null)))
    });
    let Some((data, own)) = read else { return if strict { Err(unreadable()) } else { Ok(false) } };
    let clean = if last[0] == b"JPXDecode" {
        strip_jpx(&data)
    } else {
        match crate::strip_jpeg_file(&data, 1) {
            Ok(found) => found.map(|(clean, _)| clean),
            Err(e) if strict => return Err(e),
            Err(_) => return Ok(false),
        }
    };
    let clean = match clean {
        Some(clean) => clean,
        None if strict => return Err(unreadable()),
        None => return Ok(false),
    };
    if clean == data {
        return Ok(false);
    }
    let Ok(stream) = doc.get_object_mut(id).and_then(Object::as_stream_mut) else { return Ok(false) };
    stream.dict.set("Filter", Object::Name(last[0].clone()));
    match own {
        own @ Object::Dictionary(_) => stream.dict.set("DecodeParms", own),
        _ => {
            stream.dict.remove(b"DecodeParms");
        }
    }
    stream.set_content(clean);
    Ok(true)
}

/// Whether a stream is an image XObject, its /Subtype followed through a
/// reference.
fn is_image(doc: &Document, dict: &lopdf::Dictionary) -> bool {
    followed(doc, dict, b"Subtype").and_then(|o| o.as_name().ok()) == Some(&b"Image"[..])
}

/// Whether a stream's /Filter, or the /F that pdf.js reads as one, names a
/// picture format that holds metadata (JPEG, JPEG 2000, JBIG2), by its full
/// name or the abbreviation a lenient reader takes.
fn names_coded_picture(doc: &Document, dict: &lopdf::Dictionary) -> bool {
    [&b"Filter"[..], b"F"]
        .into_iter()
        .flat_map(|key| names_at(doc, dict, key))
        .any(|n| matches!(n.as_slice(), b"DCTDecode" | b"JPXDecode" | b"JBIG2Decode" | b"DCT" | b"JPX"))
}

/// The names the value at `key` gives, alone or in an array, each followed
/// through references; an array entry that is not a name is passed over.
fn names_at(doc: &Document, dict: &lopdf::Dictionary, key: &[u8]) -> Vec<Vec<u8>> {
    match followed(doc, dict, key) {
        Some(Object::Name(n)) => vec![n.clone()],
        Some(Object::Array(items)) => items.iter().filter_map(|o| doc.dereference(o).ok()?.1.as_name().ok().map(<[u8]>::to_vec)).collect(),
        _ => Vec::new(),
    }
}

/// Decoded size allowed for a stream, against one built to expand without
/// limit: a stream declares its own length and a file may declare anything.
/// All of a stream's filters share it.
const MAX_DECODED: usize = 512 * 1024 * 1024;

/// Filters whose output is image samples and nothing else, so a picture whose
/// last filter is one of these has no container to hold metadata. The short
/// names are the inline-image abbreviations, which some writers use on
/// streams too.
fn decodes_to_samples(filter: &[u8]) -> bool {
    matches!(
        filter,
        b"FlateDecode" | b"Fl" | b"LZWDecode" | b"LZW" | b"RunLengthDecode" | b"RL"
            | b"ASCIIHexDecode" | b"AHx" | b"ASCII85Decode" | b"A85" | b"CCITTFaxDecode" | b"CCF"
    )
}

/// A JPEG 2000 picture with everything that is not picture data removed:
/// `xml `, `uuid`, `uinf`, `jp2i`, label and association boxes, and the
/// comments in the codestream's main header. Takes the JP2/JPX file form or a
/// bare codestream, the two forms a PDF may store.
///
/// `None` when the data does not walk, holds a box this does not know, or
/// keeps a comment in a tile-part header, which cannot be removed without
/// rewriting the lengths the codestream records for its tile parts.
fn strip_jpx(data: &[u8]) -> Option<Vec<u8>> {
    const SIGNATURE: &[u8] = b"\x00\x00\x00\x0cjP  \r\n\x87\n";
    if data.starts_with(&[0xFF, 0x4F, 0xFF, 0x51]) {
        return strip_codestream(data);
    }
    if !data.starts_with(SIGNATURE) {
        return None;
    }
    let mut codestreams = 0;
    let out = filter_jp2_boxes(data, 0, &mut codestreams)?;
    (codestreams > 0).then_some(out)
}

/// Boxes of a JP2 or JPX file kept whole: the signature and file type, reader
/// requirements, and what a picture's header boxes hold (size, bit depth,
/// colour, palette, channel mapping, resolution, layer compositing).
const JP2_KEEP: [&[u8; 4]; 14] = [
    b"jP  ", b"ftyp", b"rreq", b"ihdr", b"bpcc", b"colr", b"pclr", b"cmap", b"cdef", b"resc", b"resd", b"cgrp",
    b"opct", b"creg",
];
/// Boxes that hold only other boxes, filtered the same way: the header boxes
/// at the top of the file, and the resolution box inside a header. A box of
/// either kind anywhere else is refused rather than walked into, which also
/// bounds how deep the walk goes.
const JP2_SUPER: [&[u8; 4]; 3] = [b"jp2h", b"jpch", b"jplh"];
/// Boxes that describe rather than draw the picture, removed: XML, UUID
/// boxes and the URL list that names them, intellectual property, free
/// space, and JPX labels and associations.
const JP2_DROP: [&[u8; 4]; 8] = [b"xml ", b"uuid", b"uinf", b"jp2i", b"free", b"asoc", b"lbl ", b"nlst"];

/// Rebuild the boxes in `data`, keeping, filtering, stripping or dropping each
/// by its type. `None` for a box of any other type, or a length that does not
/// fit.
fn filter_jp2_boxes(data: &[u8], depth: usize, codestreams: &mut usize) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len());
    let mut i = 0;
    while i < data.len() {
        let (kind, body) = jp2_box(data, i)?;
        let next = body.end;
        let body = &data[body];
        let is = |set: &[&[u8; 4]]| set.contains(&kind);
        if is(&JP2_KEEP) {
            push_jp2_box(&mut out, kind, body);
        } else if (depth == 0 && is(&JP2_SUPER)) || (depth == 1 && kind == b"res ") {
            push_jp2_box(&mut out, kind, &filter_jp2_boxes(body, depth + 1, codestreams)?);
        } else if depth == 0 && kind == b"jp2c" {
            push_jp2_box(&mut out, kind, &strip_codestream(body)?);
            *codestreams += 1;
        } else if !is(&JP2_DROP) {
            return None;
        }
        i = next;
    }
    Some(out)
}

/// The type and body of the box starting at `i`. A length of 1 means a 64-bit
/// length follows, and 0 means the box runs to the end of `data`.
fn jp2_box(data: &[u8], i: usize) -> Option<(&[u8; 4], std::ops::Range<usize>)> {
    let header = data.get(i..i.checked_add(8)?)?;
    let kind: &[u8; 4] = header[4..8].try_into().ok()?;
    let (size, header_len) = match u32::from_be_bytes([header[0], header[1], header[2], header[3]]) {
        0 => (data.len() - i, 8),
        1 => {
            let wide: [u8; 8] = data.get(i + 8..i + 16)?.try_into().ok()?;
            (usize::try_from(u64::from_be_bytes(wide)).ok()?, 16)
        }
        n => (n as usize, 8),
    };
    let end = i.checked_add(size)?;
    if size < header_len || end > data.len() {
        return None;
    }
    Some((kind, i + header_len..end))
}

fn push_jp2_box(out: &mut Vec<u8>, kind: &[u8; 4], body: &[u8]) {
    match u32::try_from(body.len() + 8) {
        Ok(size) => out.extend_from_slice(&size.to_be_bytes()),
        Err(_) => {
            out.extend_from_slice(&1u32.to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(&(body.len() as u64 + 16).to_be_bytes());
            out.extend_from_slice(body);
            return;
        }
    }
    out.extend_from_slice(kind);
    out.extend_from_slice(body);
}

/// A JPEG 2000 codestream with the comment segments (`FF64`) of its main
/// header removed. Each tile part records its own length from its `SOT`
/// marker, and nothing records where the main header ends, so the tile parts
/// are copied as they are. Anything after the end-of-codestream marker goes.
///
/// `None` when the walk loses the marker boundary, when a tile-part header
/// carries a comment, or when no end-of-codestream marker closes it.
fn strip_codestream(cs: &[u8]) -> Option<Vec<u8>> {
    const COM: u8 = 0x64;
    const SOT: u8 = 0x90;
    const SOD: u8 = 0x93;
    if !cs.starts_with(&[0xFF, 0x4F]) {
        return None;
    }
    let segment_len = |at: usize, end: usize| -> Option<usize> {
        let len = u16::from_be_bytes([*cs.get(at + 2)?, *cs.get(at + 3)?]) as usize;
        (len >= 2 && at + 2 + len <= end).then_some(len)
    };
    let mut out = vec![0xFF, 0x4F];
    let mut i = 2;
    // Main header: marker segments up to the first tile part.
    loop {
        if *cs.get(i)? != 0xFF {
            return None;
        }
        let marker = *cs.get(i + 1)?;
        if marker == SOT {
            break;
        }
        let len = segment_len(i, cs.len())?;
        if marker != COM {
            out.extend_from_slice(&cs[i..i + 2 + len]);
        }
        i += 2 + len;
    }
    // Tile parts, each `SOT` giving its length (Psot) from its own first byte;
    // a length of zero means the last tile part, running to the end marker.
    while cs.get(i..i + 2) == Some(&[0xFF, SOT][..]) {
        if segment_len(i, cs.len())? != 10 {
            return None;
        }
        let psot = u32::from_be_bytes([cs[i + 6], cs[i + 7], cs[i + 8], cs[i + 9]]) as usize;
        let end = match psot {
            0 => cs.windows(2).rposition(|w| w == [0xFF, 0xD9])?,
            n => i.checked_add(n)?,
        };
        if end < i + 12 || end > cs.len() {
            return None;
        }
        let mut j = i + 12;
        loop {
            if *cs.get(j)? != 0xFF || j + 2 > end {
                return None;
            }
            let marker = cs[j + 1];
            if marker == SOD {
                break;
            }
            if marker == COM {
                return None;
            }
            j += 2 + segment_len(j, end)?;
        }
        out.extend_from_slice(&cs[i..end]);
        i = end;
    }
    if cs.get(i..i + 2) != Some(&[0xFF, 0xD9][..]) {
        return None;
    }
    out.extend_from_slice(&[0xFF, 0xD9]);
    Some(out)
}

/// A stream's filters in decoding order, following references, or `None` when
/// it has none or they are not names.
fn filter_names(doc: &Document, dict: &lopdf::Dictionary) -> Option<Vec<Vec<u8>>> {
    let resolve = |o: &Object| -> Option<Object> {
        match o {
            Object::Reference(id) => doc.get_object(*id).ok().cloned(),
            other => Some(other.clone()),
        }
    };
    match resolve(dict.get(b"Filter").ok()?)? {
        Object::Name(n) => Some(vec![n]),
        Object::Array(items) => items
            .iter()
            .map(|o| resolve(o).and_then(|o| o.as_name().ok().map(<[u8]>::to_vec)))
            .collect(),
        _ => None,
    }
}

/// The value at `key`, followed through references; `None` when it is absent
/// or a reference leads nowhere.
fn followed<'a>(doc: &'a Document, dict: &'a lopdf::Dictionary, key: &[u8]) -> Option<&'a Object> {
    doc.dereference(dict.get(key).ok()?).ok().map(|(_, o)| o)
}

/// The most filters a stream may name, lopdf's own limit.
const MAX_FILTERS: usize = 16;

/// A stream's data with its filters undone the way pdf.js and MuPDF undo
/// them, or `None` when that cannot be done with confidence.
///
/// Those readers take /F for /Filter and /DP for /DecodeParms, pdf.js even
/// ahead of /Filter, and follow a reference wherever one is written;
/// `lopdf` reads neither abbreviation, takes /Filter only as a name or an
/// array of names, and treats parameters it cannot read as none. So a
/// stream that names a filter under an abbreviated key
/// (`abbreviates_a_filter`), or has both /F and /Filter, is not read; one
/// whose /F is a file specification and that names no /Filter is read as
/// unfiltered, as those readers read it. The filters and their parameters
/// are resolved here, and a filter or a predictor that is not undone here
/// (`undo_filter`), or a value that does not resolve, gives `None`. A
/// /Filter of null or an empty array is no filter at all.
fn decoded(doc: &Document, stream: &lopdf::Stream) -> Option<Vec<u8>> {
    decoded_within(doc, stream, MAX_DECODED)
}

/// `decoded`, with `budget` the most bytes all of the stream's filters
/// together may produce.
fn decoded_within(doc: &Document, stream: &lopdf::Stream, budget: usize) -> Option<Vec<u8>> {
    let (filters, params) = filter_chain(doc, &stream.dict)?;
    undo_filters(&stream.content, &filters, &params, budget)
}

/// A stream's filters in decoding order, each with its parameters resolved,
/// or `None` when they are not read with confidence (see `decoded`).
fn filter_chain(doc: &Document, dict: &lopdf::Dictionary) -> Option<(Vec<Vec<u8>>, Vec<Object>)> {
    if abbreviates_a_filter(doc, dict) || (dict.has(b"F") && dict.has(b"Filter")) {
        return None;
    }
    let (filters, as_array) = match dict.get(b"Filter") {
        Err(_) => (Vec::new(), false),
        Ok(given) => match doc.dereference(given).ok()?.1 {
            Object::Null => (Vec::new(), false),
            Object::Array(_) => (filter_names(doc, dict)?, true),
            _ => (filter_names(doc, dict)?, false),
        },
    };
    if filters.is_empty() {
        return Some((filters, Vec::new()));
    }
    if filters.len() > MAX_FILTERS {
        return None;
    }
    let params = decode_params(doc, dict, filters.len(), as_array)?;
    Some((filters, params))
}

/// `content` with `filters` undone in order, each with the parameters at
/// its position in `params`, or `None` when one does not undo whole
/// (`undo_filter`) or all of them together produce more than `budget`
/// bytes.
fn undo_filters(content: &[u8], filters: &[Vec<u8>], params: &[Object], budget: usize) -> Option<Vec<u8>> {
    let mut bytes = content.to_vec();
    let mut left = budget;
    for (filter, given) in filters.iter().zip(params) {
        bytes = undo_filter(filter, given, &bytes, left)?;
        left = left.checked_sub(bytes.len())?;
    }
    Some(bytes)
}

/// `input` with one filter undone, producing at most `limit` bytes. lopdf
/// hands back whatever came before a bad byte, a bad code or the end of
/// the data as if it were all of it, where pdf.js reads on, so each
/// filter's data must be shown whole first: Flate and LZW are decoded
/// here, and the others must reach the end their filter marks before lopdf
/// decodes them. A predictor is applied by lopdf to data already shown
/// whole.
fn undo_filter(filter: &[u8], params: &Object, input: &[u8], limit: usize) -> Option<Vec<u8>> {
    let whole = match filter {
        b"FlateDecode" => inflate_whole(input, limit, is_white)?,
        b"LZWDecode" => lzw_whole(input, usize::try_from(param(params, b"EarlyChange").unwrap_or(1)).ok()?, limit)?,
        b"RunLengthDecode" if run_length_ends(input) => through_lopdf(filter, &Object::Null, input, limit)?,
        b"ASCIIHexDecode" if hex_ends(input) => through_lopdf(filter, &Object::Null, input, limit)?,
        b"ASCII85Decode" if base85_ends(input) => through_lopdf(filter, &Object::Null, input, limit)?,
        _ => return None,
    };
    let predicted = matches!(filter, b"FlateDecode" | b"LZWDecode") && param(params, b"Predictor").unwrap_or(1) > 1;
    if predicted {
        through_lopdf(filter, params, input, limit)
    } else {
        Some(whole)
    }
}

/// An integer among one filter's parameters.
fn param(params: &Object, key: &[u8]) -> Option<i64> {
    params.as_dict().ok()?.get(key).ok()?.as_i64().ok()
}

fn through_lopdf(filter: &[u8], params: &Object, input: &[u8], limit: usize) -> Option<Vec<u8>> {
    let mut dict = lopdf::Dictionary::new();
    dict.set("Filter", Object::Name(filter.to_vec()));
    dict.set("DecodeParms", params.clone());
    lopdf::Stream::new(dict, input.to_vec()).decompressed_content_with_limit(limit).ok()
}

/// `input` inflated, when it is one whole zlib stream (RFC 1950) and
/// nothing after it but bytes `white` accepts: the deflate data reaches its
/// final block, and `zlib_intact` holds. A second zlib stream after the
/// first is refused, not passed over, in case a reader reads on into it.
/// `None` past `limit` bytes.
fn inflate_whole(input: &[u8], limit: usize, white: fn(u8) -> bool) -> Option<Vec<u8>> {
    let mut inflater = flate2::Decompress::new(true);
    let mut out = Vec::new();
    loop {
        if out.len() > limit {
            return None;
        }
        // Inflating writes only into spare capacity, so capacity is held
        // to one byte past the limit, enough to see that it was passed.
        if out.len() == out.capacity() {
            out.reserve_exact(out.capacity().max(1 << 16).min(limit.saturating_add(1) - out.len()));
        }
        let (read, written) = (inflater.total_in(), inflater.total_out());
        let rest = input.get(usize::try_from(read).ok()?..)?;
        if inflater.decompress_vec(rest, &mut out, flate2::FlushDecompress::None).ok()? == flate2::Status::StreamEnd {
            break;
        }
        if inflater.total_in() == read && inflater.total_out() == written {
            return None;
        }
    }
    let end = usize::try_from(inflater.total_in()).ok()?;
    let trailer_only = input.get(end..)?.iter().all(|b| white(*b));
    (out.len() <= limit && trailer_only && zlib_intact(input, &out, white)).then_some(out)
}

/// The refusal for a picture stored as `filter`, a form whose content this
/// cannot show to be clean.
fn uninspectable(filter: &[u8]) -> Error {
    Error::Decode(format!(
        "a picture inside this PDF is stored as {}, which squint cannot look inside, so its metadata cannot be shown to be removed",
        String::from_utf8_lossy(filter)
    ))
}

/// What of a JBIG2 or globals stream Strip writes out unchanged: its id,
/// its bytes, and its /Filter, /DecodeParms and /Length.
type Jbig2Kept = (ObjectId, Vec<u8>, [Option<Object>; 3]);

/// Whether a stream's /F holds a name or an array, through references, or
/// it has /DP at all. pdf.js and MuPDF read these as /Filter and
/// /DecodeParms, pdf.js even ahead of /Filter, where the standard gives /F
/// a file specification (a string or a dictionary), so which filter decodes
/// such a stream depends on the viewer.
fn abbreviates_a_filter(doc: &Document, dict: &lopdf::Dictionary) -> bool {
    dict.has(b"DP") || matches!(followed(doc, dict, b"F"), Some(Object::Name(_) | Object::Array(_)))
}

/// Refuse, for Strip, a document with a stream that names its filter under
/// an abbreviated key (`abbreviates_a_filter`).
fn refuse_abbreviated_filters(doc: &Document) -> Result<(), Error> {
    if doc.objects.values().filter_map(|o| o.as_stream().ok()).any(|s| abbreviates_a_filter(doc, &s.dict)) {
        return Err(Error::Decode(
            "a stream in this PDF names its filter with an abbreviated key, which viewers read in different ways, so its metadata cannot be shown to be removed".into(),
        ));
    }
    Ok(())
}

/// Every JBIG2 stream in the document and every stream named anywhere as
/// /JBIG2Globals, when each holds nothing but what a decoder draws a page
/// from; anything else refuses the document, since Strip keeps them byte
/// for byte.
///
/// A JBIG2 stream is any stream one of whose filters is JBIG2Decode,
/// whatever its /Subtype says. It must be stored under that filter alone
/// (`jbig2_picture_stored`), a globals stream bare or under one Flate
/// (`jbig2_globals_bytes`), and the segments of each must pass
/// `jbig2_segments_clean`.
fn jbig2_streams(doc: &Document) -> Result<Vec<Jbig2Kept>, Error> {
    let kept = |id: ObjectId, stream: &lopdf::Stream| -> Jbig2Kept {
        let entry = |key: &[u8]| stream.dict.get(key).ok().cloned();
        (id, stream.content.clone(), [entry(b"Filter"), entry(b"DecodeParms"), entry(b"Length")])
    };
    let mut found = Vec::new();
    for (id, object) in &doc.objects {
        let Ok(stream) = object.as_stream() else { continue };
        if names_jbig2(doc, &stream.dict) {
            if !jbig2_picture_stored(doc, stream) {
                return Err(uninspectable(b"JBIG2Decode"));
            }
            jbig2_segments_clean(&stream.content)?;
            found.push(kept(*id, stream));
        }
    }
    let mut budget = MAX_DECODED;
    for id in jbig2_globals_named(doc) {
        let Ok(stream) = doc.get_object(id).and_then(Object::as_stream) else { continue };
        let segments = jbig2_globals_bytes(doc, stream, &mut budget).ok_or_else(|| uninspectable(b"JBIG2Decode"))?;
        jbig2_segments_clean(&segments)?;
        found.push(kept(id, stream));
    }
    Ok(found)
}

/// Whether any filter a stream names, through references, is JBIG2Decode.
fn names_jbig2(doc: &Document, dict: &lopdf::Dictionary) -> bool {
    names_at(doc, dict, b"Filter").iter().any(|n| n == b"JBIG2Decode")
}

/// Every stream a /JBIG2Globals entry anywhere in the document names.
fn jbig2_globals_named(doc: &Document) -> BTreeSet<ObjectId> {
    let mut named = BTreeSet::new();
    let mut stack: Vec<&Object> = doc.objects.values().chain(doc.trailer.iter().map(|(_, v)| v)).collect();
    while let Some(object) = stack.pop() {
        let dict = match object {
            Object::Array(items) => {
                stack.extend(items);
                continue;
            }
            Object::Dictionary(d) => d,
            Object::Stream(s) => &s.dict,
            _ => continue,
        };
        if let Ok((Some(id), Object::Stream(_))) = dict.get(b"JBIG2Globals").and_then(|g| doc.dereference(g)) {
            named.insert(id);
        }
        stack.extend(dict.iter().map(|(_, v)| v));
    }
    named
}

/// Keys that have a reader take a stream's data or its decoding from
/// somewhere other than its bytes, /Filter and /DecodeParms: an external
/// file and its filters, and the /DecodeParams misspelling some writers
/// use. /DP, which pdf.js reads as /DecodeParms, refuses the document
/// before this is reached (`refuse_abbreviated_filters`).
const JBIG2_REFUSED_KEYS: [&[u8]; 4] = [b"F", b"FFilter", b"FDecodeParms", b"DecodeParams"];

/// Whether a stream holds none of `JBIG2_REFUSED_KEYS`, is not typed as an
/// object stream (which lopdf regenerates or drops on save rather than
/// writing out), and its /Length is the number of bytes it holds, so the
/// bytes checked are the ones a reader takes. A stream typed as a
/// cross-reference stream is deleted with the stale ones before the save,
/// and the `jbig2_streams` check Strip repeats after removing metadata
/// then no longer matches the first, or errs, and refuses the document.
fn jbig2_plain(doc: &Document, stream: &lopdf::Stream) -> bool {
    let length = stream.dict.get(b"Length").and_then(|l| doc.dereference(l)).and_then(|(_, l)| l.as_i64());
    length.is_ok_and(|l| usize::try_from(l).is_ok_and(|l| l == stream.content.len()))
        && !JBIG2_REFUSED_KEYS.iter().any(|key| stream.dict.has(key))
        && !matches!(stream.dict.get(b"Type").and_then(Object::as_name), Ok(b"ObjStm"))
}

/// Whether a JBIG2 stream is stored the one way Strip keeps: JBIG2Decode
/// its only filter, `jbig2_plain`, and /DecodeParms absent, null, or a
/// dictionary, alone or in a one-element array, whose /JBIG2Globals, if it
/// has one, names a stream.
fn jbig2_picture_stored(doc: &Document, stream: &lopdf::Stream) -> bool {
    let only_jbig2 = matches!(filter_names(doc, &stream.dict).as_deref(), Some([only]) if only == b"JBIG2Decode");
    if !only_jbig2 || !jbig2_plain(doc, stream) {
        return false;
    }
    let Ok(params) = stream.dict.get(b"DecodeParms") else { return true };
    let params = match doc.dereference(params).ok().map(|(_, o)| o) {
        Some(Object::Array(items)) if items.len() == 1 => doc.dereference(&items[0]).ok().map(|(_, o)| o),
        Some(Object::Array(_)) => None,
        other => other,
    };
    match params {
        Some(Object::Null) => true,
        Some(Object::Dictionary(params)) => match params.get(b"JBIG2Globals") {
            Ok(globals) => matches!(doc.dereference(globals), Ok((Some(_), Object::Stream(_)))),
            Err(_) => true,
        },
        _ => false,
    }
}

/// A globals stream's segments: its bytes when it names no filter, or what
/// they inflate to when Flate is its one filter and the zlib stream is
/// whole (`inflate_whole`), within what is left of `budget`, which that
/// uses up. `None` for any other filter, for decode parameters of any
/// kind, and when `jbig2_plain` fails.
fn jbig2_globals_bytes(doc: &Document, stream: &lopdf::Stream, budget: &mut usize) -> Option<Vec<u8>> {
    if stream.dict.has(b"DecodeParms") || !jbig2_plain(doc, stream) {
        return None;
    }
    if !stream.dict.has(b"Filter") {
        return Some(stream.content.clone());
    }
    if !matches!(filter_names(doc, &stream.dict).as_deref(), Some([only]) if only == b"FlateDecode") {
        return None;
    }
    // Nothing but ASCII white space after the zlib stream, NUL not among it.
    let inflated = inflate_whole(&stream.content, *budget, |b| b.is_ascii_whitespace())?;
    *budget = budget.saturating_sub(inflated.len());
    Some(inflated)
}

/// Whether `stored` is a zlib stream (RFC 1950) that ends with the checksum
/// of `inflated`: a header naming deflate, a window zlib allows and no
/// preset dictionary, and the Adler-32 of `inflated` as its last four
/// bytes, or as four bytes followed only by bytes `white` accepts. The
/// checksum's own bytes may be white space, so each length of trailing
/// white space is tried.
fn zlib_intact(stored: &[u8], inflated: &[u8], white: fn(u8) -> bool) -> bool {
    let &[method, flags, ..] = stored else { return false };
    let header = method & 0x0F == 8 && method >> 4 <= 7 && flags & 0x20 == 0 && u16::from_be_bytes([method, flags]) % 31 == 0;
    let sum = adler32(inflated).to_be_bytes();
    let trailing = stored.iter().rev().take_while(|b| white(**b)).count();
    header && (0..=trailing).any(|n| stored[..stored.len() - n].ends_with(&sum))
}

fn adler32(data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let (mut a, mut b) = (1u32, 0u32);
    // The most bytes that can be summed before `b` could overflow.
    for chunk in data.chunks(5552) {
        for &byte in chunk {
            a += u32::from(byte);
            b += a;
        }
        a %= MOD;
        b %= MOD;
    }
    (b << 16) | a
}

/// LZW data (ISO 32000-1 7.4.4) decoded the way pdf.js decodes it, when
/// every code is one the table holds and the data ends one of two ways: an
/// end-of-data code with nothing after the byte it ends in but white space,
/// or the end of the input where a code would start, with only zero bits
/// left, where pdf.js and MuPDF stop too. `early` is /EarlyChange, 0 or 1.
/// `None` past `limit` bytes.
///
/// Each entry the table adds is the string the previous code wrote and the
/// first byte of the next, which sit next to each other in the output, so
/// an entry is kept as where it starts there and how long it is.
fn lzw_whole(input: &[u8], early: usize, limit: usize) -> Option<Vec<u8>> {
    const CLEAR: usize = 256;
    const END: usize = 257;
    let mut table: Vec<(usize, usize)> = Vec::new();
    let mut out = Vec::new();
    let (mut at, mut width, mut previous) = (0usize, 9usize, None::<(usize, usize)>);
    loop {
        let Some(code) = lzw_code(input, at, width) else {
            return lzw_code(input, at, input.len() * 8 - at).is_some_and(|rest| rest == 0).then_some(out);
        };
        at += width;
        if code == CLEAR {
            (table, width, previous) = (Vec::new(), 9, None);
            continue;
        }
        if code == END {
            break;
        }
        let (start, next) = (out.len(), 258 + table.len());
        let length = match code {
            0..=255 => {
                out.push(code as u8);
                1
            }
            _ if code < next => {
                let (from, length) = table[code - 258];
                out.extend_from_within(from..from + length);
                length
            }
            _ if code == next => {
                let (from, length) = previous?;
                out.extend_from_within(from..from + length);
                out.push(out[from]);
                length + 1
            }
            _ => return None,
        };
        if out.len() > limit {
            return None;
        }
        if let (Some((from, length)), true) = (previous, next < 4096) {
            table.push((from, length + 1));
        }
        previous = Some((start, length));
        if width < 12 && 258 + table.len() + early >= 1 << width {
            width += 1;
        }
    }
    input[at.div_ceil(8)..].iter().all(|b| is_white(*b)).then_some(out)
}

/// The `width`-bit code starting `at` bits into `input`, most significant
/// bit first, or `None` when the data ends before it does.
fn lzw_code(input: &[u8], at: usize, width: usize) -> Option<usize> {
    (at..at + width).try_fold(0usize, |code, bit| {
        let byte = *input.get(bit / 8)?;
        Some(code << 1 | usize::from(byte >> (7 - bit % 8) & 1))
    })
}

/// Whether RunLength data reaches its end-of-data byte (128) with every
/// run before it whole.
fn run_length_ends(input: &[u8]) -> bool {
    let mut at = 0;
    while let Some(&length) = input.get(at) {
        match length {
            128 => return true,
            0..=127 => at += usize::from(length) + 2,
            _ => at += 2,
        }
    }
    false
}

/// Whether ASCII hex data reaches its end marker `>` with nothing before it
/// but hex digits and white space.
fn hex_ends(input: &[u8]) -> bool {
    input
        .iter()
        .position(|b| *b == b'>')
        .is_some_and(|end| input[..end].iter().all(|b| b.is_ascii_hexdigit() || b.is_ascii_whitespace()))
}

/// Whether base-85 data reaches its end marker `~>` with nothing before it
/// but base-85 digits, `z`, and the white space both lopdf and pdf.js pass
/// over (space, tab, carriage return and line feed).
fn base85_ends(input: &[u8]) -> bool {
    let digit = |c: u8| matches!(c, b'!'..=b'u' | b'z' | b' ' | b'\t' | b'\r' | b'\n');
    input.iter().position(|&c| !digit(c)).is_some_and(|end| input[end..].starts_with(b"~>"))
}

/// The decode parameters of each of `count` filters, resolved, as a reader
/// pairs them: one dictionary for a single filter name, an array with an
/// entry or null for each filter of an array. Any other form, which pdf.js
/// and `lopdf` would pair differently, gives `None`.
fn decode_params(doc: &Document, dict: &lopdf::Dictionary, count: usize, as_array: bool) -> Option<Vec<Object>> {
    let mut params = match dict.get(b"DecodeParms") {
        Err(_) => Vec::new(),
        Ok(given) => match (doc.dereference(given).ok()?.1, as_array) {
            (Object::Null, _) => Vec::new(),
            (one @ Object::Dictionary(_), false) => vec![resolved_params(doc, one)?],
            (Object::Array(items), true) => items.iter().take(count).map(|p| resolved_params(doc, p)).collect::<Option<_>>()?,
            _ => return None,
        },
    };
    params.resize(count, Object::Null);
    Some(params)
}

/// One filter's parameters with every value resolved, or `None` when one
/// does not resolve, a number `lopdf` reads is not an integer, the
/// predictor is one it does not apply (it applies 2 and 10 to 15, and 1 or
/// less is none, as in pdf.js), or /EarlyChange is not 0 or 1: pdf.js
/// widens its codes at the table size plus the value as given, so any
/// other value is read differently from here.
fn resolved_params(doc: &Document, given: &Object) -> Option<Object> {
    let dict = match doc.dereference(given).ok()?.1 {
        Object::Null => return Some(Object::Null),
        Object::Dictionary(d) => d,
        _ => return None,
    };
    let mut clean = lopdf::Dictionary::new();
    for (key, value) in dict.iter() {
        clean.set(key.clone(), doc.dereference(value).ok()?.1.clone());
    }
    for key in [&b"Predictor"[..], b"Columns", b"Colors", b"BitsPerComponent", b"EarlyChange"] {
        if clean.has(key) && clean.get(key).and_then(Object::as_i64).is_err() {
            return None;
        }
    }
    let predictor = clean.get(b"Predictor").and_then(Object::as_i64).unwrap_or(1);
    let early_change = clean.get(b"EarlyChange").and_then(Object::as_i64).unwrap_or(1);
    ((predictor <= 2 || (10..=15).contains(&predictor)) && (0..=1).contains(&early_change)).then_some(Object::Dictionary(clean))
}

/// Segment types a decoder draws a page from (T.88 7.3): symbol and pattern
/// dictionaries, text, halftone, generic and refinement regions, and code
/// tables.
const JBIG2_DRAWN: [u8; 15] = [0, 4, 6, 7, 16, 20, 22, 23, 36, 38, 39, 40, 42, 43, 53];

/// Check that `data`, a JBIG2 stream in the embedded organisation PDF uses
/// (T.88 D.3, ISO 32000-1 7.4.7), is segments one after another to its
/// last byte (`jbig2_segment`), each of a type in `JBIG2_DRAWN`, or page
/// information, end of stripe, end of page or end of file with the data
/// length T.88 7.4.8 to 7.4.11 gives it, and nothing after end of file. An
/// extension segment (type 62), where comments are kept, has a refusal of
/// its own; profiles (52), the reserved types and everything else that
/// fails have the general one.
fn jbig2_segments_clean(data: &[u8]) -> Result<(), Error> {
    const END_OF_FILE: u8 = 51;
    let mut i = 0;
    while i < data.len() {
        let (kind, body) = jbig2_segment(data, i).ok_or_else(|| uninspectable(b"JBIG2Decode"))?;
        let drawn = match kind {
            62 => {
                return Err(Error::Decode(
                    "a JBIG2 picture inside this PDF holds a comment or other extension segment, so its metadata cannot be shown to be removed".into(),
                ))
            }
            48 => body.len() == 19,
            50 => body.len() == 4,
            49 => body.is_empty(),
            END_OF_FILE => body.is_empty() && body.end == data.len(),
            kind => JBIG2_DRAWN.contains(&kind),
        };
        if !drawn {
            return Err(uninspectable(b"JBIG2Decode"));
        }
        i = body.end;
    }
    Ok(())
}

/// The type and the data of the segment whose header starts at `at`
/// (T.88 7.2), or `None` when the header does not fit, its referred-to
/// count is 5 or 6 or in the long form, a retain bit is set beyond the
/// segments it refers to, a segment it refers to is not numbered
/// below its own number (T.88 7.2.5), its data length is the unknown-length
/// value 0xFFFFFFFF, or its data runs past the end of `data`. Referred-to
/// numbers are one, two or four bytes wide as the segment's own number is
/// at most 256, at most 65536 or larger.
fn jbig2_segment(data: &[u8], at: usize) -> Option<(u8, std::ops::Range<usize>)> {
    let read = |from: usize, width: usize| data.get(from..from.checked_add(width)?).map(big_endian);
    let number = read(at, 4)?;
    let flags = *data.get(at + 4)?;
    // Three bits of count with five retain bits. The long form (top three
    // bits all set) is refused: jbig2dec reads one retain byte fewer than
    // T.88 gives for many counts, and pdf.js reads the form as a short one,
    // so each finds the next segment header somewhere else. Of the retain
    // bits, bit 0 is this segment's and bits 1 to the count those of the
    // segments it refers to; a byte with any bit above those set is refused
    // too, since pdfium and jbig2dec take the count from the top three bits
    // alone while pdf.js's JavaScript decoder compares the whole byte,
    // reading 7 as the long form and throwing on 5 and 6.
    let referred = *data.get(at + 5)?;
    let count = match referred >> 5 {
        short @ 0..=4 if (referred & 0x1F) >> (short + 1) == 0 => usize::from(short),
        _ => return None,
    };
    let refs_at = at + 6;
    let width = match number {
        0..=256 => 1,
        257..=65536 => 2,
        _ => 4,
    };
    let refers = data.get(refs_at..refs_at.checked_add(count.checked_mul(width)?)?)?;
    if refers.chunks(width).any(|n| big_endian(n) >= number) {
        return None;
    }
    let length_at = refs_at + refers.len() + if flags & 0x40 != 0 { 4 } else { 1 };
    let length = read(length_at, 4)?;
    if length == u32::MAX {
        return None;
    }
    let start = length_at + 4;
    let end = start.checked_add(usize::try_from(length).ok()?)?;
    (end <= data.len()).then_some((flags & 0x3F, start..end))
}

fn big_endian(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0, |n, b| (n << 8) | u32::from(*b))
}

/// Pages a document declares, for the harness to report.
pub fn page_count(bytes: &[u8]) -> Option<usize> {
    Document::load_mem(bytes).ok().map(|d| d.get_pages().len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::dictionary;

    fn name(n: &str) -> Object {
        Object::Name(n.as_bytes().to_vec())
    }

    fn rect(w: i64, h: i64) -> Object {
        Object::Array(vec![Object::Integer(0), Object::Integer(0), Object::Integer(w), Object::Integer(h)])
    }

    fn image(dict: lopdf::Dictionary) -> Object {
        Object::Stream(lopdf::Stream::new(dict, vec![0u8]))
    }

    /// A catalog over one page, returning the ids of the tree root and the page.
    fn one_page(doc: &mut Document, page: lopdf::Dictionary, tree: lopdf::Dictionary) -> (ObjectId, ObjectId) {
        let pages = doc.new_object_id();
        let mut page = page;
        page.set("Type", name("Page"));
        page.set("Parent", Object::Reference(pages));
        let page = doc.add_object(page);
        let mut tree = tree;
        tree.set("Type", name("Pages"));
        tree.set("Kids", Object::Array(vec![Object::Reference(page)]));
        tree.set("Count", Object::Integer(1));
        doc.objects.insert(pages, Object::Dictionary(tree));
        let catalog = doc.add_object(dictionary! { "Type" => name("Catalog"), "Pages" => Object::Reference(pages) });
        doc.trailer.set("Root", Object::Reference(catalog));
        (pages, page)
    }

    /// The smallest JPEG `strip_jpeg` walks: an EXIF segment naming a place,
    /// then a scan.
    const SCAN_ONLY: [u8; 10] = [0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02, 0x11, 0x22, 0xFF, 0xD9];

    fn jpeg_with_exif() -> Vec<u8> {
        let exif: &[u8] = b"Exif\0\0GPS 33.4484N 112.0740W";
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpeg.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(exif);
        jpeg.extend_from_slice(&SCAN_ONLY[2..]);
        jpeg
    }

    /// A one-page PDF drawing one image stream stored under `filter`.
    fn pdf_with_image(filter: Object, content: Vec<u8>) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let picture = doc.add_object(Object::Stream(lopdf::Stream::new(
            dictionary! {
                "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 1, "Height" => 1,
                "ColorSpace" => name("DeviceRGB"), "BitsPerComponent" => 8, "Filter" => filter,
            },
            content,
        )));
        one_page(
            &mut doc,
            dictionary! { "Resources" => dictionary! { "XObject" => dictionary! {
                "Im0" => Object::Reference(picture) } } },
            dictionary! { "MediaBox" => rect(612, 792) },
        );
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    fn first_image_content(bytes: &[u8]) -> Vec<u8> {
        let doc = Document::load_mem(bytes).unwrap();
        doc.objects
            .values()
            .filter_map(|o| o.as_stream().ok())
            .find(|s| s.dict.get(b"Subtype").and_then(|n| n.as_name()).map(|n| n == b"Image").unwrap_or(false))
            .expect("the image is still there")
            .content
            .clone()
    }

    /// An img2pdf or scanner PDF stores each photograph as its JPEG file, EXIF
    /// and GPS included. Strip removed the document's metadata and left every
    /// picture's, while the row said the location was gone.
    #[test]
    fn strip_removes_exif_from_the_pictures_inside() {
        let bytes = pdf_with_image(name("DCTDecode"), jpeg_with_exif());
        let out = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert!(!out.data.windows(4).any(|w| w == b"Exif"), "the picture's EXIF survived");
        assert_eq!(first_image_content(&out.data), SCAN_ONLY, "the scan must be untouched");
        assert!(out.metadata_removed >= 1, "a picture's EXIF is metadata removed");
    }

    /// The trailer may hold the info dictionary itself rather than a reference
    /// to one. Only the reference was emptied, so a direct dictionary kept the
    /// author, and a file carrying nothing else reported nothing to remove. A
    /// 1.5 file also keeps a copy of the trailer in its old cross-reference
    /// stream, which lopdf wrote back out unchanged.
    #[test]
    fn an_info_dictionary_written_into_the_trailer_is_emptied() {
        let mut doc = Document::with_version("1.5");
        one_page(&mut doc, dictionary! {}, dictionary! { "MediaBox" => rect(612, 792) });
        doc.trailer.set("Info", dictionary! { "Author" => Object::string_literal("Ben Meadows") });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();

        let out = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert!(!out.data.windows(11).any(|w| w == b"Ben Meadows"), "the author survived");
        assert_eq!(out.metadata_removed, 1);
    }

    /// A reviewed PDF names each commenter in the annotation's /T and dates
    /// every comment; an Illustrator or Acrobat export keeps its private
    /// editing data in /PieceInfo; and /ID ties the file to every other copy
    /// of the same document. Strip kept all of it.
    #[test]
    fn comment_authors_editing_data_and_the_file_id_go() {
        let mut doc = Document::with_version("1.5");
        let note = doc.add_object(dictionary! {
            "Type" => name("Annot"), "Subtype" => name("Text"), "Rect" => rect(10, 10),
            "T" => Object::string_literal("Ben Meadows"),
            "M" => Object::string_literal("D:20261017120000-07'00'"),
            "CreationDate" => Object::string_literal("D:20261016090000-07'00'"),
            "Contents" => Object::string_literal("move this paragraph up"),
        });
        one_page(
            &mut doc,
            dictionary! {
                "Annots" => Object::Array(vec![Object::Reference(note)]),
                "PieceInfo" => dictionary! { "Illustrator" => dictionary! { "Private" => Object::string_literal("layer history") } },
            },
            dictionary! { "MediaBox" => rect(612, 792) },
        );
        let original_id = Object::string_literal("0123456789ABCDEF");
        doc.trailer.set("ID", Object::Array(vec![original_id.clone(), original_id.clone()]));
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();

        let out = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        // Read back through the parser: the writer packs plain objects into
        // compressed object streams, so a string missing from the raw bytes
        // proves nothing.
        let after = Document::load_mem(&out.data).unwrap();
        let annot = after
            .objects
            .values()
            .filter_map(|o| o.as_dict().ok())
            .find(|d| d.get(b"Subtype").and_then(|s| s.as_name()).map(|n| n == b"Text").unwrap_or(false))
            .expect("the annotation is still there");
        for key in [&b"T"[..], b"M", b"CreationDate"] {
            assert!(!annot.has(key), "/{} survived", String::from_utf8_lossy(key));
        }
        assert_eq!(annot.get(b"Contents").unwrap().as_str().unwrap(), b"move this paragraph up");
        assert!(after.objects.values().filter_map(|o| o.as_dict().ok()).all(|d| !d.has(b"PieceInfo")));
        match after.trailer.get(b"ID") {
            Ok(Object::Array(id)) => assert!(id.len() == 2 && id[0] != original_id, "the /ID was not replaced"),
            other => panic!("expected a fresh /ID, found {other:?}"),
        }
    }

    /// Whether any object in a document, strings and decoded streams
    /// included, still holds `needle`.
    fn mentions(doc: &Document, needle: &[u8]) -> bool {
        fn holds(o: &Object, needle: &[u8]) -> bool {
            match o {
                Object::String(s, _) | Object::Name(s) => s.windows(needle.len()).any(|w| w == needle),
                Object::Array(items) => items.iter().any(|i| holds(i, needle)),
                Object::Dictionary(d) => d.iter().any(|(_, v)| holds(v, needle)),
                Object::Stream(s) => {
                    s.dict.iter().any(|(_, v)| holds(v, needle))
                        || s.decompressed_content().unwrap_or_else(|_| s.content.clone()).windows(needle.len()).any(|w| w == needle)
                }
                _ => false,
            }
        }
        doc.objects.values().any(|o| holds(o, needle))
    }

    fn strip_and_reload(doc: &mut Document) -> Document {
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        let out = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        Document::load_mem(&out.data).unwrap()
    }

    fn note(author: Object) -> lopdf::Dictionary {
        dictionary! {
            "Type" => name("Annot"), "Subtype" => name("Text"), "Rect" => rect(10, 10),
            "T" => author, "Contents" => Object::string_literal("move this paragraph up"),
        }
    }

    /// A page may hold its annotations through a reference to an array, as
    /// qpdf and incremental Acrobat saves write it, or hold an annotation
    /// dictionary in the array itself. Neither was visited.
    #[test]
    fn authors_in_indirect_arrays_and_inline_annotations_go() {
        let mut doc = Document::with_version("1.5");
        let first = doc.add_object(note(Object::string_literal("Ben Meadows")));
        let array = doc.add_object(Object::Array(vec![Object::Reference(first)]));
        one_page(&mut doc, dictionary! { "Annots" => Object::Reference(array) }, dictionary! { "MediaBox" => rect(612, 792) });
        assert!(!mentions(&strip_and_reload(&mut doc), b"Ben Meadows"), "an indirect array kept its author");

        let mut doc = Document::with_version("1.5");
        let inline = Object::Dictionary(note(Object::string_literal("Ben Meadows")));
        one_page(&mut doc, dictionary! { "Annots" => Object::Array(vec![inline]) }, dictionary! { "MediaBox" => rect(612, 792) });
        assert!(!mentions(&strip_and_reload(&mut doc), b"Ben Meadows"), "an inline annotation kept its author");
    }

    fn script(source: Object) -> lopdf::Dictionary {
        dictionary! { "S" => name("JavaScript"), "JS" => source }
    }

    /// Whether any dictionary in a document still has `key`.
    fn any_has(doc: &Document, key: &[u8]) -> bool {
        fn holds(o: &Object, key: &[u8]) -> bool {
            match o {
                Object::Array(items) => items.iter().any(|i| holds(i, key)),
                Object::Dictionary(d) => d.has(key) || d.iter().any(|(_, v)| holds(v, key)),
                Object::Stream(s) => s.dict.has(key) || s.dict.iter().any(|(_, v)| holds(v, key)),
                _ => false,
            }
        }
        doc.objects.values().any(|o| holds(o, key)) || doc.trailer.iter().any(|(_, v)| holds(v, key))
    }

    /// A document carrying a script in each of the places a reader runs one
    /// from: the /JavaScript name tree, /OpenAction, the catalog's and a
    /// page's /AA, and a link's /A with another behind it in /Next. Five
    /// scripts, two of them inline.
    fn scripted() -> Document {
        let mut doc = Document::with_version("1.5");
        let body = doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! {}, b"/* closed by Ben Meadows */".to_vec())));
        let on_close = doc.add_object(script(Object::Reference(body)));
        let named = doc.add_object(script(Object::string_literal("this.info.author = 'Ben Meadows';")));
        let tree = doc.add_object(dictionary! { "Names" => Object::Array(vec![Object::string_literal("init"), Object::Reference(named)]) });
        let then = doc.add_object(script(Object::string_literal("app.beep(0);")));
        let link = doc.add_object(dictionary! {
            "Type" => name("Annot"), "Subtype" => name("Link"), "Rect" => rect(10, 10),
            "A" => dictionary! { "S" => name("URI"), "URI" => Object::string_literal("https://example.com/"),
                "Next" => Object::Array(vec![Object::Reference(then)]) },
        });
        one_page(
            &mut doc,
            dictionary! { "Annots" => Object::Array(vec![Object::Reference(link)]),
                "AA" => dictionary! { "O" => script(Object::string_literal("console.println('page');")) } },
            dictionary! { "MediaBox" => rect(612, 792) },
        );
        let root = doc.trailer.get(b"Root").and_then(Object::as_reference).unwrap();
        let catalog = doc.get_dictionary_mut(root).unwrap();
        catalog.set("Names", dictionary! { "JavaScript" => Object::Reference(tree) });
        catalog.set("OpenAction", script(Object::string_literal("app.alert('opened');")));
        catalog.set("AA", dictionary! { "WC" => Object::Reference(on_close) });
        doc
    }

    #[test]
    fn every_script_goes_and_the_count_says_how_many() {
        let mut bytes = Vec::new();
        scripted().save_to(&mut bytes).unwrap();
        for mode in [Mode::Strip, Mode::Fast] {
            let out = rewrite(&bytes, mode, 80.0, 75.0, 1, None).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(out.scripts, 5, "{mode:?} counted the wrong number of scripts");
            let after = Document::load_mem(&out.data).unwrap();
            for key in [&b"JS"[..], b"JavaScript", b"OpenAction", b"AA", b"Next"] {
                assert!(!any_has(&after, key), "{mode:?} left a /{}", String::from_utf8_lossy(key));
            }
            assert!(!mentions(&after, b"Ben Meadows"), "{mode:?} left a script's text in the file");
            assert!(!mentions(&after, b"JavaScript"), "{mode:?} left an action naming JavaScript");
            assert!(mentions(&after, b"https://example.com/"), "{mode:?} removed the link the script followed");
        }
    }

    /// A widget reached only through the form's /Fields and a field's /Kids,
    /// and a comment reached only as the one another replies to, kept their
    /// dates, and the comment its author: only /Annots was read.
    #[test]
    fn annotations_reached_through_fields_kids_and_replies_lose_authors_and_dates() {
        const DATE: &str = "D:20260101120000Z";
        let mut doc = Document::with_version("1.5");
        let original = doc.add_object(dictionary! {
            "Type" => name("Annot"), "Subtype" => name("Text"), "Rect" => rect(10, 10),
            "T" => Object::string_literal("Ben Meadows"), "M" => Object::string_literal(DATE),
            "CreationDate" => Object::string_literal(DATE), "Contents" => Object::string_literal("original"),
        });
        let reply = doc.add_object(dictionary! {
            "Type" => name("Annot"), "Subtype" => name("Text"), "Rect" => rect(10, 10),
            "IRT" => Object::Reference(original), "Contents" => Object::string_literal("reply"),
        });
        let field = doc.new_object_id();
        let widget = doc.add_object(dictionary! {
            "Type" => name("Annot"), "Subtype" => name("Widget"), "Rect" => rect(10, 10), "Parent" => Object::Reference(field),
            "M" => Object::string_literal(DATE), "CreationDate" => Object::string_literal(DATE),
        });
        doc.objects.insert(field, Object::Dictionary(dictionary! {
            "FT" => name("Tx"), "T" => Object::string_literal("customer_name"), "Kids" => Object::Array(vec![Object::Reference(widget)]),
        }));
        one_page(&mut doc, dictionary! { "Annots" => Object::Array(vec![Object::Reference(reply)]) }, dictionary! { "MediaBox" => rect(612, 792) });
        let root = doc.trailer.get(b"Root").and_then(Object::as_reference).unwrap();
        doc.get_dictionary_mut(root)
            .unwrap()
            .set("AcroForm", dictionary! { "Fields" => Object::Array(vec![Object::Reference(field)]) });

        let after = strip_and_reload(&mut doc);
        assert!(!mentions(&after, b"Ben Meadows"), "the replied-to comment kept its author");
        assert!(!mentions(&after, DATE.as_bytes()), "a date survived");
        assert!(mentions(&after, b"customer_name"), "the field lost its name");
        assert!(mentions(&after, b"original"), "the comment itself went");
    }

    /// A form field's widget is an annotation too, and there /T is the field's
    /// name, which the form is filled, scripted and submitted by. It stays.
    #[test]
    fn a_form_fields_name_is_kept() {
        let mut doc = Document::with_version("1.5");
        let field = doc.add_object(dictionary! {
            "Type" => name("Annot"), "Subtype" => name("Widget"), "FT" => name("Tx"), "Rect" => rect(10, 10),
            "T" => Object::string_literal("customer_name"), "V" => Object::string_literal("filled in"),
        });
        one_page(&mut doc, dictionary! { "Annots" => Object::Array(vec![Object::Reference(field)]) }, dictionary! { "MediaBox" => rect(612, 792) });
        let after = strip_and_reload(&mut doc);
        let widget = after
            .objects
            .values()
            .filter_map(|o| o.as_dict().ok())
            .find(|d| d.get(b"Subtype").and_then(|s| s.as_name()).map(|n| n == b"Widget").unwrap_or(false))
            .expect("the field is still there");
        assert_eq!(widget.get(b"T").unwrap().as_str().unwrap(), b"customer_name", "the field lost its name");
    }

    /// An author or editing data held in an object of its own stayed in the
    /// file after the reference to it was removed, because the save writes
    /// every object.
    #[test]
    fn what_a_removed_reference_pointed_at_goes_too() {
        let mut doc = Document::with_version("1.5");
        let author = doc.add_object(Object::string_literal("Ben Meadows"));
        let private = doc.add_object(dictionary! { "Illustrator" => dictionary! { "Private" => Object::string_literal("layer history") } });
        let first = doc.add_object(note(Object::Reference(author)));
        one_page(
            &mut doc,
            dictionary! { "Annots" => Object::Array(vec![Object::Reference(first)]), "PieceInfo" => Object::Reference(private) },
            dictionary! { "MediaBox" => rect(612, 792) },
        );
        let after = strip_and_reload(&mut doc);
        assert!(!mentions(&after, b"Ben Meadows"), "the author object survived");
        assert!(!mentions(&after, b"layer history"), "the editing data survived");
    }

    fn first_image_filter(bytes: &[u8]) -> Object {
        let doc = Document::load_mem(bytes).unwrap();
        doc.objects
            .values()
            .filter_map(|o| o.as_stream().ok())
            .find(|s| s.dict.get(b"Subtype").and_then(|n| n.as_name()).map(|n| n == b"Image").unwrap_or(false))
            .expect("the image is still there")
            .dict
            .get(b"Filter")
            .unwrap()
            .clone()
    }

    /// ReportLab and qpdf store a JPEG under an outer filter, ASCII hex or
    /// Flate before DCTDecode. The picture was skipped and kept its EXIF. The
    /// outer filters are undone and the JPEG is stored bare.
    #[test]
    fn a_picture_under_a_filter_chain_loses_its_exif_too() {
        // Long enough that Flate shrinks it, which lopdf requires before it
        // will compress at all.
        let exif = [&b"Exif\0\0"[..], &[b'x'; 400], b"GPS 33.4484N 112.0740W"].concat();
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpeg.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        jpeg.extend_from_slice(&exif);
        jpeg.extend_from_slice(&SCAN_ONLY[2..]);
        let hex: Vec<u8> = jpeg.iter().map(|b| format!("{b:02X}")).collect::<String>().into_bytes();
        let mut flate = lopdf::Stream::new(dictionary! {}, jpeg.clone());
        flate.compress().unwrap();
        assert!(flate.dict.has(b"Filter"), "lopdf did not compress the fixture");
        for (outer, stored) in [("ASCIIHexDecode", [hex, b">".to_vec()].concat()), ("FlateDecode", flate.content)] {
            let chain = Object::Array(vec![name(outer), name("DCTDecode")]);
            let out = rewrite(&pdf_with_image(chain, stored), Mode::Strip, 0.0, 0.0, 0, None)
                .unwrap_or_else(|e| panic!("{outer}: {e}"));
            assert_eq!(first_image_content(&out.data), SCAN_ONLY, "{outer}: the EXIF survived");
            assert_eq!(first_image_filter(&out.data).as_name().unwrap(), b"DCTDecode");
        }
    }

    fn has(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    fn has_at(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }

    fn jp2_box_bytes(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    /// A JPEG 2000 codestream: SOC, a stand-in SIZ, the main-header segments
    /// given, one tile part whose header holds `tile_header`, then EOC.
    fn codestream(main: &[u8], tile_header: &[u8]) -> Vec<u8> {
        let mut cs = vec![0xFF, 0x4F, 0xFF, 0x51, 0x00, 0x06, 0, 0, 0, 0];
        cs.extend_from_slice(main);
        let psot = (12 + tile_header.len() + 2 + 2) as u32;
        cs.extend_from_slice(&[0xFF, 0x90, 0x00, 0x0A, 0x00, 0x00]);
        cs.extend_from_slice(&psot.to_be_bytes());
        cs.extend_from_slice(&[0x00, 0x01]);
        cs.extend_from_slice(tile_header);
        cs.extend_from_slice(&[0xFF, 0x93, 0x12, 0x34, 0xFF, 0xD9]);
        cs
    }

    /// A codestream comment segment carrying `text`.
    fn jpx_comment(text: &[u8]) -> Vec<u8> {
        let mut c = vec![0xFF, 0x64];
        c.extend_from_slice(&((text.len() + 4) as u16).to_be_bytes());
        c.extend_from_slice(&[0x00, 0x01]);
        c.extend_from_slice(text);
        c
    }

    /// A JP2 file: signature, file type, header, the extra boxes given, then
    /// the codestream.
    fn jp2_with(extra: &[Vec<u8>], cs: &[u8]) -> Vec<u8> {
        let mut f = b"\x00\x00\x00\x0cjP  \r\n\x87\n".to_vec();
        f.extend(jp2_box_bytes(b"ftyp", b"jp2 \x00\x00\x00\x00jp2 "));
        f.extend(jp2_box_bytes(b"jp2h", &[jp2_box_bytes(b"ihdr", &[0; 14]), jp2_box_bytes(b"colr", &[1, 0, 0, 0, 0, 0, 16])].concat()));
        for e in extra {
            f.extend_from_slice(e);
        }
        f.extend(jp2_box_bytes(b"jp2c", cs));
        f
    }

    /// A JPEG 2000 picture carries XMP in an `xml ` box, anything at all in a
    /// `uuid` box, and text in codestream comments. Only DCTDecode pictures
    /// were looked inside, so Strip reported a JPX picture's location gone.
    #[test]
    fn strip_removes_metadata_from_jpeg_2000_pictures() {
        let cs = codestream(&jpx_comment(b"SQUINT-CANARY-GPS comment"), &[]);
        let jp2 = jp2_with(
            &[
                jp2_box_bytes(b"xml ", b"<exif:GPSLatitude>SQUINT-CANARY-GPS</exif:GPSLatitude>"),
                jp2_box_bytes(b"uuid", &[&[0xAB; 16][..], b"SQUINT-CANARY-GPS"].concat()),
            ],
            &cs,
        );
        let expected = jp2_with(&[], &codestream(&[], &[]));
        for content in [jp2, cs.clone()] {
            let out = rewrite(&pdf_with_image(name("JPXDecode"), content), Mode::Strip, 0.0, 0.0, 0, None)
                .unwrap_or_else(|e| panic!("{e}"));
            assert!(!has(&out.data, b"SQUINT-CANARY-GPS"), "a JPEG 2000 picture's metadata survived");
            assert!(out.metadata_removed >= 1);
            assert_eq!(first_image_filter(&out.data).as_name().unwrap(), b"JPXDecode");
        }
        let out = rewrite(&pdf_with_image(name("JPXDecode"), jp2_with(&[jp2_box_bytes(b"xml ", b"x")], &cs)), Mode::Strip, 0.0, 0.0, 0, None)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(first_image_content(&out.data), expected, "the picture boxes must be kept byte for byte");
    }

    /// What cannot be shown clean is refused: a comment in a tile-part
    /// header, a box of a type nothing here knows, and a JBIG2 picture whose
    /// bytes are not a sequence of segments.
    #[test]
    fn strip_refuses_pictures_it_cannot_look_inside() {
        let tile_comment = codestream(&[], &jpx_comment(b"SQUINT-CANARY-GPS"));
        let unknown_box = jp2_with(&[jp2_box_bytes(b"zzzz", b"SQUINT-CANARY-GPS")], &codestream(&[], &[]));
        for (filter, content) in [("JPXDecode", tile_comment), ("JPXDecode", unknown_box), ("JBIG2Decode", b"SQUINT-CANARY-GPS".to_vec())] {
            let bytes = pdf_with_image(name(filter), content);
            assert!(rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).is_err(), "{filter}: Strip reported success");
        }
    }

    /// A picture stored as bare samples, under Flate or none at all, has no
    /// container for metadata and strips as before.
    #[test]
    fn pictures_of_bare_samples_still_strip() {
        let bytes = pdf_with_image(name("FlateDecode"), vec![0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]);
        assert!(rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).is_ok());
    }

    // JBIG2 segments, written out field by field in the order T.88 7.2 lays
    // a header out: segment number, flags (type in bits 0-5, bit 6 set for a
    // four-byte page association), referred-to count with retain bits, the
    // referred-to numbers, the page association. `jb2` adds the data length
    // and the data.

    fn jb2(header: &[u8], data: &[u8]) -> Vec<u8> {
        [header, &(data.len() as u32).to_be_bytes(), data].concat()
    }

    fn jb2_header(number: u32, rest: &[u8]) -> Vec<u8> {
        [&number.to_be_bytes()[..], rest].concat()
    }

    /// Region segment information (T.88 7.4.1) for an 8 by 1 region at 0,0.
    const JB2_REGION: [u8; 17] = [0, 0, 0, 8, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    /// Generic region flags (arithmetic, template 0), its four AT pixels, and
    /// coded data ending in the 0xFF 0xAC end marker.
    const JB2_GENERIC_TAIL: [u8; 14] = [0x00, 0x03, 0xFF, 0xFD, 0xFF, 0x02, 0xFE, 0xFE, 0xFE, 0x12, 0x34, 0x56, 0xFF, 0xAC];
    /// Text region flags, symbol instance count and coded data.
    const JB2_TEXT_TAIL: [u8; 13] = [0x00, 0x00, 0, 0, 0, 1, 0x31, 0xDB, 0x51, 0xCE, 0x51, 0xFF, 0xAC];
    const JB2_CANARY: &str = "SQUINT-CANARY-GPS";

    /// Page information (type 48), page 1: 8 by 1, resolution unknown.
    fn jb2_page(n: u32) -> Vec<u8> {
        jb2(&jb2_header(n, &[0x30, 0x00, 0x01]), &[0, 0, 0, 8, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0x00, 0x00, 0x00])
    }

    /// An immediate generic region (type 38) on page 1.
    fn jb2_generic(n: u32) -> Vec<u8> {
        jb2(&jb2_header(n, &[0x26, 0x00, 0x01]), &[&JB2_REGION[..], &JB2_GENERIC_TAIL].concat())
    }

    /// A symbol dictionary (type 0) with no page, as a globals stream holds.
    fn jb2_symbols(n: u32) -> Vec<u8> {
        jb2(&jb2_header(n, &[0x00, 0x01, 0x00]), &[0x00, 0x00, 0x03, 0xFF, 0xFD, 0xFF, 0x02, 0xFE, 0xFE, 0xFE, 0, 0, 0, 1, 0, 0, 0, 1, 0x2A, 0xE2, 0xFF, 0xAC])
    }

    /// An immediate text region (type 6) on page 1 referring to the given
    /// one-byte segment numbers.
    fn jb2_text(n: u32, refers: &[u8]) -> Vec<u8> {
        let header = jb2_header(n, &[&[0x06, (refers.len() as u8) << 5][..], refers, &[0x01]].concat());
        jb2(&header, &[&JB2_REGION[..], &JB2_TEXT_TAIL].concat())
    }

    /// End of stripe (type 50, its four-byte end row), end of page (49) and
    /// end of file (51).
    fn jb2_end_of_stripe(n: u32) -> Vec<u8> {
        jb2(&jb2_header(n, &[0x32, 0x00, 0x01]), &[0, 0, 0, 0])
    }

    fn jb2_end_of_page(n: u32) -> Vec<u8> {
        jb2(&jb2_header(n, &[0x31, 0x00, 0x01]), &[])
    }

    fn jb2_end_of_file(n: u32) -> Vec<u8> {
        jb2(&jb2_header(n, &[0x33, 0x00, 0x00]), &[])
    }

    fn ucs2(text: &str) -> Vec<u8> {
        text.bytes().flat_map(|b| [0, b]).collect()
    }

    /// An extension segment (type 62) of extension type `kind` on `page`,
    /// holding the canary as a name and value pair (T.88 7.4.15), in
    /// two-byte characters when bit 1 of `kind` is set as it is for the
    /// multi-byte comment.
    fn jb2_comment(n: u32, page: u8, kind: u32) -> Vec<u8> {
        let body = if kind & 2 != 0 {
            [ucs2("Author"), vec![0, 0], ucs2(JB2_CANARY), vec![0; 4]].concat()
        } else {
            [&b"Author\0"[..], JB2_CANARY.as_bytes(), b"\0\0"].concat()
        };
        jb2(&jb2_header(n, &[0x3E, 0x00, page]), &[&kind.to_be_bytes()[..], &body].concat())
    }

    /// Extension types: the single-byte and multi-byte comments, and one
    /// T.88 does not define, each also with bit 31 (necessary) set.
    const JB2_EXTENSIONS: [(u32, &str); 6] = [
        (0x2000_0000, "an ASCII comment"),
        (0xA000_0000, "an ASCII comment marked necessary"),
        (0x2000_0002, "a Unicode comment"),
        (0xA000_0002, "a Unicode comment marked necessary"),
        (0x0000_0005, "an extension of unknown type"),
        (0x8000_0005, "an extension of unknown type marked necessary"),
    ];

    /// The two header examples T.88 gives in 7.2.8, each given a two-byte
    /// data part: segment 32 refers to three segments with one-byte numbers;
    /// segment 564 uses the long form for nine referred-to segments with
    /// two-byte numbers and a four-byte page association (1025).
    fn jb2_t88_examples() -> [Vec<u8>; 2] {
        let one = [0x00, 0x00, 0x00, 0x20, 0x86, 0x6B, 0x02, 0x1E, 0x05, 0x04];
        let two = [
            0x00, 0x00, 0x02, 0x34, 0x40, 0xE0, 0x00, 0x00, 0x09, 0x02, 0xFD, 0x01, 0x00, 0x00, 0x02, 0x00, 0x1E, 0x00, 0x05,
            0x02, 0x00, 0x02, 0x01, 0x02, 0x02, 0x02, 0x03, 0x02, 0x04, 0x00, 0x00, 0x04, 0x01,
        ];
        [jb2(&one, &[0xAA, 0xBB]), jb2(&two, &[0xCC, 0xDD])]
    }

    /// A long-form header that T.88 and jbig2dec read to different ends.
    /// T.88 gives a count of 8 two retain bytes, ceil(9 / 8); jbig2dec reads
    /// (8 + 1) / 8 = 1, so it takes every later field one byte early. Read
    /// by T.88, segment 12 is a generic region whose 256 data bytes are a
    /// comment segment; read by jbig2dec, its data length is 1, and that
    /// comment segment is the next one.
    fn jb2_long_form_hiding_a_comment() -> Vec<u8> {
        let header = [
            &[0x00, 0x00, 0x00, 0x0C][..], // segment number 12
            &[0x26],                       // flags: immediate generic region, one-byte page association
            &[0xE0, 0x00, 0x00, 0x08],     // long form, referred-to count 8
            &[0x00, 0x00],                 // retain bytes: two for T.88, jbig2dec takes the first only
            &[1, 2, 3, 4, 5, 6, 7, 8],     // referred-to segments, all below 12
            &[0x00],                       // page association; jbig2dec's first byte of data length
            &[0x00, 0x00, 0x01, 0x00],     // data length 256; jbig2dec reads 00 00 00 01 and takes 00 as data
        ]
        .concat();
        let value = format!("{JB2_CANARY:<232}");
        let body = [&0x2000_0000u32.to_be_bytes()[..], b"Author\0", value.as_bytes(), b"\0\0"].concat();
        let comment = jb2(&jb2_header(13, &[0x3E, 0x00, 0x01]), &body);
        assert_eq!(comment.len(), 256, "the comment must fill segment 12's data exactly");
        [header, comment].concat()
    }

    /// Where pdf.js's JavaScript decoder ends the header of the segment at
    /// the start of `data` when its referred-to byte is exactly 7, which it
    /// reads as the long form: the count is the four bytes from that byte on
    /// with the top three bits cleared, then come (count + 7) >> 3 retain
    /// bytes, the referred-to numbers one, two or four bytes wide as the
    /// segment's number is at most 256, at most 65536 or larger, the page
    /// association and the four-byte data length.
    fn pdfjs_long_form_header_end(data: &[u8]) -> usize {
        let number = u32::from_be_bytes(data[0..4].try_into().unwrap());
        let count = (u32::from_be_bytes(data[5..9].try_into().unwrap()) & 0x1FFF_FFFF) as usize;
        let width = match number {
            0..=256 => 1,
            257..=65536 => 2,
            _ => 4,
        };
        let page = if data[4] & 0x40 != 0 { 4 } else { 1 };
        9 + ((count + 7) >> 3) + count * width + page + 4
    }

    /// Segment 2, an immediate generic region on page 1 whose referred-to
    /// byte is 0x07 and whose data is a whole comment segment (number 3).
    ///
    /// T.88, pdfium and jbig2dec take the count from the top three bits:
    ///   bytes 0-3   00 00 00 02  segment number 2
    ///   byte  4     26           immediate generic region, one-byte page association
    ///   byte  5     07           count 0, retain bits 00111
    ///   byte  6     01           page association 1
    ///   bytes 7-10  00 00 00 29  data length 41
    ///   bytes 11-51              data: the comment segment
    /// pdf.js's decoder compares the whole byte with 7 and reads the long form:
    ///   bytes 5-8   07 01 00 00  count 0x07010000 = 117,506,048
    ///   then 14,688,256 retain bytes, 117,506,048 one-byte numbers, the page
    ///   association and the data length: a header of 132,194,318 bytes, so
    ///   no stream shorter than that can put anything where pdf.js looks next.
    ///   `a_header_pdfjs_reads_as_the_long_form_cannot_hide_a_comment` lays out
    ///   one at full size.
    fn jb2_whole_byte_seven() -> Vec<u8> {
        let comment = jb2_comment(3, 1, 0x2000_0000);
        assert_eq!(comment.len(), 0x29);
        let segment = jb2(&jb2_header(2, &[0x26, 0x07, 0x01]), &comment);
        assert_eq!(pdfjs_long_form_header_end(&segment), 132_194_318);
        segment
    }

    /// Segment 9, a text region on page 1 whose referred-to byte is `byte`,
    /// referring to the one-byte segment numbers given.
    fn jb2_retaining(byte: u8, refers: &[u8]) -> Vec<u8> {
        jb2(&jb2_header(9, &[&[0x06, byte][..], refers, &[0x01]].concat()), &[0xEE])
    }

    /// Segment 600, long form with seven referred-to segments: one byte of
    /// retain bits (this segment and seven others), two-byte numbers.
    fn jb2_seven_refs() -> Vec<u8> {
        let header = [
            0x00, 0x00, 0x02, 0x58, 0x00, 0xE0, 0x00, 0x00, 0x07, 0x00, 0x00, 0x01, 0x00, 0x02, 0x00, 0x03, 0x00, 0x04, 0x00,
            0x05, 0x00, 0x06, 0x00, 0x07, 0x01,
        ];
        jb2(&header, &[0xEE])
    }

    /// Segment `n`, a text region on page 1 in the long form, referring to
    /// segments 1 to `count` with one-byte numbers after `retain` bytes of
    /// retain bits (one bit for this segment and one for each it refers to).
    fn jb2_long_refers(n: u32, count: u8, retain: usize) -> Vec<u8> {
        let refers: Vec<u8> = (1..=count).collect();
        jb2(&jb2_header(n, &[&[0x06, 0xE0, 0x00, 0x00, count][..], &vec![0; retain], &refers, &[0x01]].concat()), &[0xEE])
    }

    /// Segment `n`, a text region on page 1 referring to one segment whose
    /// number is written as the bytes given.
    fn jb2_refers(n: u32, number: &[u8]) -> Vec<u8> {
        jb2(&jb2_header(n, &[&[0x06, 0x20][..], number, &[0x01]].concat()), &[0xEE])
    }

    /// The worked example in ISO 32000-1:2008 7.4.7: a picture whose text
    /// region draws on a symbol dictionary in a globals stream. The standard
    /// prints both in hex under ASCIIHexDecode; these are its bytes.
    const ISO_PICTURE_HEX: &str = "000000013000010000001300000034000000420000000000\
        00000040000000000002062000010000001e000000340000\
        004200000000000000000200100000000231db51ce51ffac";
    const ISO_GLOBALS_HEX: &str = "0000000000010000000032000003fffdff02fefefe000000\
        01000000012ae225aea9a5a538b4d9999c5c8e56ef0f872\
        7f2b53d4e37ef795cc5506dffac";

    fn unhex(text: &str) -> Vec<u8> {
        let digits: Vec<u8> = text.bytes().filter(u8::is_ascii_hexdigit).collect();
        digits.chunks(2).map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap()).collect()
    }

    fn ahx(data: &[u8]) -> Vec<u8> {
        [data.iter().map(|b| format!("{b:02X}")).collect::<String>().into_bytes(), b">".to_vec()].concat()
    }

    /// The Adler-32 checksum a zlib stream ends with (RFC 1950 8.2).
    fn adler(data: &[u8]) -> u32 {
        let (mut a, mut b) = (1u32, 0u32);
        for &byte in data {
            a = (a + u32::from(byte)) % 65521;
            b = (b + a) % 65521;
        }
        (b << 16) | a
    }

    /// `data` as a zlib stream of one stored (uncompressed) deflate block, so
    /// a test can name /FlateDecode without a compressor.
    fn zlib_stored(data: &[u8]) -> Vec<u8> {
        let len = u16::try_from(data.len()).expect("one stored block holds at most 65535 bytes");
        [&[0x78, 0x01, 0x01][..], &len.to_le_bytes(), &(!len).to_le_bytes(), data, &adler(data).to_be_bytes()].concat()
    }

    /// `first` then `second` as a zlib stream of two stored deflate blocks,
    /// and the same stream cut off after the first block.
    fn zlib_two_blocks(first: &[u8], second: &[u8]) -> (Vec<u8>, Vec<u8>) {
        let block = |last: u8, data: &[u8]| {
            let len = u16::try_from(data.len()).unwrap();
            [&[last][..], &len.to_le_bytes(), &(!len).to_le_bytes(), data].concat()
        };
        let cut = [&[0x78, 0x01][..], &block(0, first)].concat();
        let whole = [&cut[..], &block(1, second), &adler(&[first, second].concat()).to_be_bytes()].concat();
        (whole, cut)
    }

    /// `data` as LZW (ISO 32000-1 7.4.4.2) the plainest way: clear-table,
    /// each byte as its own code, then end-of-data, the code width growing
    /// one code early as the default /EarlyChange 1 has it.
    fn lzw(data: &[u8]) -> Vec<u8> {
        let codes = std::iter::once(256).chain(data.iter().map(|&b| u32::from(b))).chain(std::iter::once(257));
        let (mut out, mut acc, mut held) = (Vec::new(), 0u64, 0u32);
        let (mut next, mut width) = (258u32, 9u32);
        for (i, code) in codes.enumerate() {
            acc = (acc << width) | u64::from(code);
            held += width;
            while held >= 8 {
                held -= 8;
                out.push((acc >> held) as u8);
            }
            if i >= 2 {
                next += 1;
                if next + 1 >= 1 << width && width < 12 {
                    width += 1;
                }
            }
        }
        if held > 0 {
            out.push((acc << (8 - held)) as u8);
        }
        out
    }

    /// The fixtures above decode, through lopdf, to what they are built from.
    #[test]
    fn the_jbig2_fixtures_hold_what_they_claim() {
        let undone = |filter: &str, stored: &[u8]| {
            lopdf::Stream::new(dictionary! { "Filter" => name(filter) }, stored.to_vec()).decompressed_content().unwrap()
        };
        let symbols = [jb2_symbols(0), jb2_symbols(1)];
        assert_eq!(undone("LZWDecode", &lzw(&symbols[0])), symbols[0]);
        assert_eq!(undone("FlateDecode", &zlib_stored(&symbols[0])), symbols[0]);
        let (whole, cut) = zlib_two_blocks(&symbols[0], &symbols[1]);
        assert_eq!(undone("FlateDecode", &whole), symbols.concat());
        assert_eq!(undone("FlateDecode", &cut), symbols[0], "lopdf inflates a stream cut after its first block to that block");
        assert_eq!(undone("ASCIIHexDecode", &ahx(&symbols[0])), symbols[0]);
        assert_eq!(unhex(ISO_PICTURE_HEX).len(), 72);
        assert_eq!(unhex(ISO_GLOBALS_HEX).len(), 61);
    }

    /// An edit to a picture's dictionary, given the document and the id of
    /// the globals stream.
    type Jb2Shape<'a> = &'a dyn Fn(&mut Document, &mut lopdf::Dictionary, Option<ObjectId>);

    /// A one-page PDF drawing each of `pictures` as an image XObject under
    /// /JBIG2Decode, each naming in its /DecodeParms the globals stream made
    /// from `globals` (its dictionary and stored bytes) when there is one.
    /// `shape` then edits each picture's dictionary. Returns the file and the
    /// ids of the pictures and of the globals stream.
    fn jb2_pdf(pictures: &[Vec<u8>], globals: Option<(lopdf::Dictionary, Vec<u8>)>, shape: Jb2Shape) -> (Vec<u8>, Vec<ObjectId>) {
        let mut doc = Document::with_version("1.5");
        let globals = globals.map(|(dict, content)| doc.add_object(Object::Stream(lopdf::Stream::new(dict, content))));
        let mut xobjects = lopdf::Dictionary::new();
        let mut watched = Vec::new();
        for (i, content) in pictures.iter().enumerate() {
            let mut dict = dictionary! {
                "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 8, "Height" => 1,
                "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 1, "Filter" => name("JBIG2Decode"),
            };
            if let Some(g) = globals {
                dict.set("DecodeParms", dictionary! { "JBIG2Globals" => Object::Reference(g) });
            }
            shape(&mut doc, &mut dict, globals);
            let id = doc.add_object(Object::Stream(lopdf::Stream::new(dict, content.clone())));
            xobjects.set(format!("Im{i}"), Object::Reference(id));
            watched.push(id);
        }
        watched.extend(globals);
        one_page(&mut doc, dictionary! { "Resources" => dictionary! { "XObject" => xobjects } }, dictionary! { "MediaBox" => rect(612, 792) });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        (bytes, watched)
    }

    const KEEP: Jb2Shape = &|_, _, _| {};

    /// Each stream in `ids` as it is stored in `bytes`, dictionary and bytes,
    /// or `None` where it is not there.
    fn jb2_stored(bytes: &[u8], ids: &[ObjectId]) -> Vec<Option<(lopdf::Dictionary, Vec<u8>)>> {
        let doc = Document::load_mem(bytes).unwrap();
        ids.iter()
            .map(|id| doc.get_object(*id).and_then(Object::as_stream).ok().map(|s| (s.dict.clone(), s.content.clone())))
            .collect()
    }

    /// A picture that draws a text region from symbol 0 of a globals stream.
    fn jb2_drawing() -> Vec<u8> {
        [jb2_page(2), jb2_text(3, &[0])].concat()
    }

    /// A one-page PDF written as stored, its picture (object 4) drawing
    /// `jb2_drawing` from a globals stream (object 5) of symbol 0 whose
    /// dictionary also holds `entries`. Written by hand because lopdf does
    /// not write a stream typed as an object or cross-reference stream.
    fn jb2_globals_with(entries: &str) -> (Vec<u8>, Vec<ObjectId>) {
        let stream = |dict: &str, data: &[u8]| [format!("<<{dict}/Length {}>>\nstream\n", data.len()).as_bytes(), data, b"\nendstream"].concat();
        let picture = "/Type/XObject/Subtype/Image/Width 8/Height 1/ColorSpace/DeviceGray/BitsPerComponent 1/Filter/JBIG2Decode/DecodeParms<</JBIG2Globals 5 0 R>>";
        let bytes = hand_written(
            &[
                (1, b"<</Type/Catalog/Pages 2 0 R>>".to_vec()),
                (2, b"<</Type/Pages/Kids[3 0 R]/Count 1/MediaBox[0 0 612 792]>>".to_vec()),
                (3, b"<</Type/Page/Parent 2 0 R/Resources<</XObject<</Im0 4 0 R>>>>>>".to_vec()),
                (4, stream(picture, &jb2_drawing())),
                (5, stream(entries, &jb2_symbols(0))),
            ],
            "/Root 1 0 R",
        );
        (bytes, vec![(4, 0), (5, 0)])
    }

    struct Jb2Case {
        name: String,
        pdf: (Vec<u8>, Vec<ObjectId>),
        accepted: bool,
    }

    fn jb2_case(name: impl Into<String>, pdf: (Vec<u8>, Vec<ObjectId>), accepted: bool) -> Jb2Case {
        Jb2Case { name: name.into(), pdf, accepted }
    }

    /// Every JBIG2 document Strip is given here: the ones it accepts, leaving
    /// each JBIG2 picture and globals stream exactly as it was, and the ones
    /// it refuses.
    fn jb2_cases() -> Vec<Jb2Case> {
        fn picture(segments: &[Vec<u8>]) -> (Vec<u8>, Vec<ObjectId>) {
            jb2_pdf(&[segments.concat()], None, KEEP)
        }
        fn drawn_with(dict: lopdf::Dictionary, globals: Vec<u8>) -> (Vec<u8>, Vec<ObjectId>) {
            jb2_pdf(&[jb2_drawing()], Some((dict, globals)), KEEP)
        }
        fn shaped(shape: Jb2Shape) -> (Vec<u8>, Vec<ObjectId>) {
            jb2_pdf(&[jb2_drawing()], Some((dictionary! {}, jb2_symbols(0))), shape)
        }
        let flate = || dictionary! { "Filter" => name("FlateDecode") };
        let symbols: Vec<u8> = (0..20).flat_map(jb2_symbols).collect();
        let clean = [jb2_page(1), jb2_generic(2)].concat();
        let commented = [jb2_page(1), jb2_comment(2, 1, 0x2000_0000), jb2_generic(3)].concat();
        let iso = || Some((dictionary! {}, unhex(ISO_GLOBALS_HEX)));
        let (two_blocks, cut_after_one) = zlib_two_blocks(&jb2_symbols(0), &jb2_symbols(1));
        let mut bad_checksum = zlib_stored(&jb2_symbols(0));
        *bad_checksum.last_mut().unwrap() ^= 1;
        let mut past_end = jb2_generic(2);
        past_end.pop();
        let mut short_header = jb2_page(2);
        short_header.truncate(7);
        let [t88_short, t88_long] = jb2_t88_examples();

        let mut cases = vec![
            jb2_case("the ISO 32000-1 7.4.7 example's bytes, picture and globals", jb2_pdf(&[unhex(ISO_PICTURE_HEX)], iso(), KEEP), true),
            jb2_case("page information and a generic region", picture(std::slice::from_ref(&clean)), true),
            jb2_case(
                "end of stripe, end of page and end of file",
                picture(&[jb2_page(1), jb2_generic(2), jb2_end_of_stripe(3), jb2_end_of_page(4), jb2_end_of_file(5)]),
                true,
            ),
            jb2_case("globals under Flate", drawn_with(flate(), deflated(&symbols)), true),
            jb2_case("globals under Flate in two blocks", drawn_with(flate(), two_blocks), true),
            jb2_case("globals under Flate with a newline after the checksum", drawn_with(flate(), [zlib_stored(&symbols), b"\n".to_vec()].concat()), true),
            jb2_case("two pictures sharing one globals stream", jb2_pdf(&[jb2_drawing(), jb2_drawing()], Some((dictionary! {}, symbols.clone())), KEEP), true),
            jb2_case("the short-form header example of T.88 7.2.8", picture(&[t88_short]), true),
            jb2_case("segments 256 and 257, referring with one- and two-byte numbers", picture(&[jb2_page(1), jb2_refers(256, &[0x01]), jb2_refers(257, &[0x01, 0x00])]), true),
            jb2_case(
                "segments 65536 and 65537, referring with two- and four-byte numbers",
                picture(&[jb2_page(1), jb2_refers(65536, &[0x01, 0x01]), jb2_refers(65537, &[0x00, 0x01, 0x00, 0x00])]),
                true,
            ),
            jb2_case(
                "a four-byte page association",
                picture(&[jb2_page(1), jb2(&jb2_header(2, &[0x66, 0x00, 0, 0, 0, 1]), &[&JB2_REGION[..], &JB2_GENERIC_TAIL].concat())]),
                true,
            ),
            jb2_case(
                "the filter and its parameters through references in one-element arrays",
                shaped(&|doc, dict, g| {
                    let filter = doc.add_object(name("JBIG2Decode"));
                    let params = doc.add_object(dictionary! { "JBIG2Globals" => Object::Reference(g.unwrap()) });
                    dict.set("Filter", vec![Object::Reference(filter)]);
                    dict.set("DecodeParms", vec![Object::Reference(params)]);
                }),
                true,
            ),
            jb2_case("a picture and globals written by hand", jb2_globals_with(""), true),
            jb2_case("/DecodeParms null", jb2_pdf(&[jb2_drawing()], None, &|_, dict, _| dict.set("DecodeParms", Object::Null)), true),
            jb2_case("/DecodeParms [null]", jb2_pdf(&[jb2_drawing()], None, &|_, dict, _| dict.set("DecodeParms", vec![Object::Null])), true),
            jb2_case("/DecodeParms an empty dictionary", jb2_pdf(&[jb2_drawing()], None, &|_, dict, _| dict.set("DecodeParms", dictionary! {})), true),
            jb2_case(
                "a clean stream whose /Subtype is given by reference",
                shaped(&|doc, dict, _| dict.set("Subtype", Object::Reference(doc.add_object(name("Image"))))),
                true,
            ),
            jb2_case(
                "a clean stream with no /Subtype",
                shaped(&|_, dict, _| {
                    dict.remove(b"Subtype");
                }),
                true,
            ),
        ];
        let retaining: [(u8, &[u8]); 8] = [(0x00, &[]),(0x01, &[]), (0x20, &[1]), (0x21, &[1]), (0x22, &[1]), (0x23, &[1]), (0x47, &[1, 2]), (0x9F, &[1, 2, 3, 4])];
        for (byte, refers) in retaining {
            cases.push(jb2_case(format!("referred-to byte {byte:#04x}, count {}", refers.len()), picture(&[jb2_page(1), jb2_retaining(byte, refers)]), true));
        }
        for byte in [0x05, 0x06] {
            cases.push(jb2_case(format!("referred-to byte {byte:#04x}, count 0 with stray retain bits"), picture(&[jb2_page(1), jb2_retaining(byte, &[])]), false));
        }

        for (kind, what) in JB2_EXTENSIONS {
            cases.push(jb2_case(format!("{what} in the picture"), picture(&[jb2_page(1), jb2_comment(2, 1, kind), jb2_generic(3)]), false));
            cases.push(jb2_case(format!("{what} in the globals"), drawn_with(dictionary! {}, [jb2_symbols(0), jb2_comment(1, 0, kind)].concat()), false));
        }
        let unknown_length = |kind: u8, tail: &[u8]| [jb2_header(2, &[kind, 0x00, 0x01, 0xFF, 0xFF, 0xFF, 0xFF]), JB2_REGION.to_vec(), tail.to_vec(), vec![0, 0, 0, 1]].concat();
        cases.extend([
            jb2_case("a profiles segment", picture(&[jb2(&jb2_header(0, &[0x34, 0x00, 0x00]), &[0, 0, 0, 1, 0, 0, 0, 1]), clean.clone()]), false),
            jb2_case("a reserved segment type", picture(&[jb2_page(1), jb2(&jb2_header(2, &[0x36, 0x00, 0x01]), JB2_CANARY.as_bytes())]), false),
            jb2_case("a generic region of unknown length", picture(&[jb2_page(1), unknown_length(0x26, &JB2_GENERIC_TAIL)]), false),
            jb2_case("a text region of unknown length", picture(&[jb2_page(1), unknown_length(0x06, &JB2_TEXT_TAIL)]), false),
            jb2_case("a truncated header", picture(&[jb2_page(1), short_header]), false),
            jb2_case("a data length past the end", picture(&[jb2_page(1), past_end]), false),
            jb2_case("a byte after the last segment", picture(&[clean.clone(), vec![0x0A]]), false),
            jb2_case("a segment after end of file", picture(&[jb2_page(1), jb2_end_of_file(2), jb2_generic(3)]), false),
            jb2_case("a referred-to count of 5 in the short form", picture(&[jb2_page(1), jb2(&jb2_header(9, &[0x06, 0xA0, 1, 2, 3, 4, 5, 0x01]), &[0xEE])]), false),
            jb2_case("a referred-to count of 6 in the short form", picture(&[jb2_page(1), jb2(&jb2_header(9, &[0x06, 0xC0, 1, 2, 3, 4, 5, 6, 0x01]), &[0xEE])]), false),
            jb2_case("referred-to byte 0x07 on a generic region whose data is a comment", picture(&[jb2_page(1), jb2_whole_byte_seven()]), false),
            jb2_case("referred-to byte 0x50, count 2 with retain bit 4", picture(&[jb2_page(1), jb2_retaining(0x50, &[1, 2])]), false),
            jb2_case("a reference to the segment's own number",picture(&[jb2_page(1), jb2_text(2, &[2])]), false),
            jb2_case("a reference to a number above the segment's own", picture(&[jb2_page(1), jb2_text(2, &[3]), jb2_generic(3)]), false),
            jb2_case("the long-form header example of T.88 7.2.8", picture(&[t88_long]), false),
            jb2_case("a long-form referred-to count of 7", picture(&[jb2_page(1), jb2_seven_refs()]), false),
            jb2_case("a long-form referred-to count of 8", picture(&[jb2_page(1), jb2_long_refers(20, 8, 2)]), false),
            jb2_case("a long-form referred-to count of 9", picture(&[jb2_page(1), jb2_long_refers(21, 9, 2)]), false),
            jb2_case("a long-form referred-to count of 16", picture(&[jb2_page(1), jb2_long_refers(30, 16, 3)]), false),
            jb2_case("a long-form header jbig2dec reads as a comment segment", picture(&[jb2_page(1), jb2_long_form_hiding_a_comment()]), false),
            jb2_case("an enormous referred-to count over a short stream", picture(&[jb2_page(1), jb2_header(2, &[0x06, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x02, 0x03])]), false),
            jb2_case("page information of 20 bytes", picture(&[jb2(&jb2_header(1, &[0x30, 0x00, 0x01]), &[0; 20]), jb2_generic(2)]), false),
            jb2_case("end of stripe of 5 bytes", picture(&[clean.clone(), jb2(&jb2_header(3, &[0x32, 0x00, 0x01]), &[0; 5])]), false),
            jb2_case("end of page with a data byte", picture(&[clean.clone(), jb2(&jb2_header(3, &[0x31, 0x00, 0x01]), &[0])]), false),
            jb2_case("end of file with a data byte", picture(&[clean.clone(), jb2(&jb2_header(3, &[0x33, 0x00, 0x00]), &[0])]), false),
            jb2_case(
                "Flate before JBIG2Decode",
                jb2_pdf(&[deflated(&clean.repeat(8))], None, &|_, dict, _| dict.set("Filter", vec![name("FlateDecode"), name("JBIG2Decode")])),
                false,
            ),
            jb2_case(
                "ASCIIHex before JBIG2Decode",
                jb2_pdf(&[ahx(&clean)], None, &|_, dict, _| dict.set("Filter", vec![name("ASCIIHexDecode"), name("JBIG2Decode")])),
                false,
            ),
            jb2_case(
                "an identity Crypt filter before JBIG2Decode, over clean segments",
                jb2_pdf(std::slice::from_ref(&clean), None, &|_, dict, _| dict.set("Filter", vec![name("Crypt"), name("JBIG2Decode")])),
                false,
            ),
            jb2_case(
                "the ISO 32000-1 7.4.7 example exactly as printed, in hex",
                jb2_pdf(
                    &[format!("{ISO_PICTURE_HEX} >").into_bytes()],
                    Some((dictionary! { "Filter" => name("ASCIIHexDecode") }, format!("{ISO_GLOBALS_HEX} >").into_bytes())),
                    &|_, dict, g| {
                        dict.set("Filter", vec![name("ASCIIHexDecode"), name("JBIG2Decode")]);
                        dict.set("DecodeParms", vec![Object::Null, dictionary! { "JBIG2Globals" => Object::Reference(g.unwrap()) }.into()]);
                    },
                ),
                false,
            ),
            jb2_case("/F on the picture", shaped(&|_, dict, _| dict.set("F", Object::string_literal("scan.jb2"))), false),
            jb2_case("/FFilter on the picture", shaped(&|_, dict, _| dict.set("FFilter", name("JBIG2Decode"))), false),
            jb2_case("/FDecodeParms on the picture", shaped(&|_, dict, _| dict.set("FDecodeParms", dictionary! {})), false),
            jb2_case("/DecodeParams on the picture", shaped(&|_, dict, g| dict.set("DecodeParams", dictionary! { "JBIG2Globals" => Object::Reference(g.unwrap()) })), false),
            jb2_case(
                "/DecodeParms of two entries",
                shaped(&|_, dict, g| dict.set("DecodeParms", vec![Object::Null, dictionary! { "JBIG2Globals" => Object::Reference(g.unwrap()) }.into()])),
                false,
            ),
            jb2_case("/DecodeParms a number", shaped(&|_, dict, _| dict.set("DecodeParms", 1)), false),
            jb2_case("/DecodeParms [1]", shaped(&|_, dict, _| dict.set("DecodeParms", vec![Object::Integer(1)])), false),
            jb2_case("/DecodeParms a name", shaped(&|_, dict, _| dict.set("DecodeParms", name("JBIG2Globals"))), false),
            jb2_case(
                "/JBIG2Globals naming a dictionary object",
                shaped(&|doc, dict, _| dict.set("DecodeParms", dictionary! { "JBIG2Globals" => Object::Reference(doc.add_object(dictionary! {})) })),
                false,
            ),
            jb2_case("/JBIG2Globals a direct dictionary", shaped(&|_, dict, _| dict.set("DecodeParms", dictionary! { "JBIG2Globals" => dictionary! {} })), false),
            jb2_case("/JBIG2Globals null", shaped(&|_, dict, _| dict.set("DecodeParms", dictionary! { "JBIG2Globals" => Object::Null })), false),
            jb2_case("/JBIG2Globals naming no object", shaped(&|_, dict, _| dict.set("DecodeParms", dictionary! { "JBIG2Globals" => Object::Reference((999, 0)) })), false),
            jb2_case("globals under LZW", drawn_with(dictionary! { "Filter" => name("LZWDecode") }, lzw(&jb2_symbols(0))), false),
            jb2_case(
                "globals under Flate twice",
                drawn_with(dictionary! { "Filter" => vec![name("FlateDecode"), name("FlateDecode")] }, zlib_stored(&deflated(&symbols))),
                false,
            ),
            jb2_case(
                "globals under Flate with /DecodeParms",
                drawn_with(dictionary! { "Filter" => name("FlateDecode"), "DecodeParms" => dictionary! { "Predictor" => 1 } }, deflated(&symbols)),
                false,
            ),
            jb2_case("globals under Flate cut off after its first block", drawn_with(flate(), cut_after_one), false),
            jb2_case("globals under Flate with a wrong checksum", drawn_with(flate(), bad_checksum), false),
            jb2_case("globals typed as an object stream", jb2_globals_with("/Type/ObjStm/N 0/First 0"), false),
            jb2_case("globals that are not segments", drawn_with(dictionary! {}, JB2_CANARY.as_bytes().to_vec()), false),
            jb2_case(
                "a stream with /Subtype given by reference, holding a comment",
                jb2_pdf(std::slice::from_ref(&commented), None, &|doc, dict, _| dict.set("Subtype", Object::Reference(doc.add_object(name("Image"))))),
                false,
            ),
            jb2_case(
                "a stream with no /Subtype, holding a comment",
                jb2_pdf(&[commented], None, &|_, dict, _| {
                    dict.remove(b"Subtype");
                }),
                false,
            ),
            jb2_case(
                "globals holding a comment, named only from a dictionary of their own",
                jb2_pdf(&[clean], Some((dictionary! {}, [jb2_symbols(0), jb2_comment(1, 0, 0x2000_0000)].concat())), &|doc, dict, g| {
                    dict.remove(b"DecodeParms");
                    doc.add_object(dictionary! { "JBIG2Globals" => Object::Reference(g.unwrap()) });
                }),
                false,
            ),
        ]);
        cases
    }

    /// A scanned page stores its text as JBIG2, so a scanned document could
    /// not be stripped at all while every JBIG2 picture refused it. A picture
    /// and the globals stream it draws on are now read through, and kept byte
    /// for byte when they hold nothing but what a decoder draws; anything
    /// else, a comment segment above all, still refuses the document.
    #[test]
    fn strip_keeps_a_clean_jbig2_picture_whole_and_refuses_any_other() {
        let mut wrong = Vec::new();
        for case in jb2_cases() {
            let (bytes, ids) = &case.pdf;
            let before = jb2_stored(bytes, ids);
            assert!(before.iter().all(Option::is_some), "{}: the fixture lost a stream", case.name);
            match (case.accepted, strip_or_refusal(bytes)) {
                (true, Ok(out)) if jb2_stored(&out.data, ids) == before => {}
                (true, Ok(_)) => wrong.push(format!("{}: a JBIG2 stream or its dictionary changed", case.name)),
                (true, Err(e)) => wrong.push(format!("{}: refused: {e}", case.name)),
                (false, Ok(_)) => wrong.push(format!("{}: Strip reported success", case.name)),
                (false, Err(_)) => {}
            }
        }
        assert!(wrong.is_empty(), "{} JBIG2 cases wrong:\n{}", wrong.len(), wrong.join("\n"));
    }

    /// A JBIG2 refusal says what kind of thing stopped it, and never quotes
    /// what the stream holds.
    #[test]
    fn a_jbig2_refusal_says_why_without_quoting_the_stream() {
        let comment = "a JBIG2 picture inside this PDF holds a comment or other extension segment";
        let unreadable = "a picture inside this PDF is stored as JBIG2Decode, which squint cannot look inside";
        let cases = [
            ("a comment in the picture", jb2_pdf(&[[jb2_page(1), jb2_comment(2, 1, 0x2000_0000)].concat()], None, KEEP), comment),
            (
                "a comment in the globals",
                jb2_pdf(&[jb2_drawing()], Some((dictionary! {}, [jb2_symbols(0), jb2_comment(1, 0, 0x2000_0002)].concat())), KEEP),
                comment,
            ),
            ("a picture that is not segments", jb2_pdf(&[JB2_CANARY.as_bytes().to_vec()], None, KEEP), unreadable),
        ];
        for (case, (bytes, _), reason) in cases {
            let Err(error) = strip_or_refusal(&bytes) else { panic!("{case}: Strip reported success") };
            let message = error.to_string();
            assert!(message.contains(reason) && message.contains("so its metadata cannot be shown to be removed"), "{case}: {message}");
            assert!(!message.contains(JB2_CANARY) && !message.contains("Author"), "{case}: the message quotes the stream");
        }
    }

    /// A referred-to byte of 0x07 is a count of 0 to T.88, pdfium and
    /// jbig2dec, and the long form to pdf.js's JavaScript decoder
    /// (`pdfjs_long_form_header_end`). Here segment 2's data, to the first
    /// reading, runs to the end of the stream; to the second, its header ends
    /// some 132 MB on with a data length of 0, and a whole comment segment
    /// starts there. Strip refuses the stream at segment 2's header.
    #[test]
    fn a_header_pdfjs_reads_as_the_long_form_cannot_hide_a_comment() {
        let comment = jb2_comment(3, 1, 0x2000_0000);
        // Number 2, an immediate generic region with a one-byte page
        // association, referred-to byte 0x07, page 1, then T.88's data length,
        // whose first two bytes pdf.js takes as the low half of its count.
        let header = |length: u32| [&[0, 0, 0, 2, 0x26, 0x07, 0x01][..], &length.to_be_bytes()].concat();
        let length_for = |length: u32| u32::try_from(pdfjs_long_form_header_end(&header(length)) + comment.len() - 11).unwrap();
        let length = (0..4).fold(0, |length, _| length_for(length));
        assert_eq!(length_for(length), length, "the data length and the count it feeds agree");
        let mut data = vec![0u8; 11 + length as usize];
        data[..11].copy_from_slice(&header(length));
        let pdfjs_next = pdfjs_long_form_header_end(&data);
        data[pdfjs_next..].copy_from_slice(&comment);
        assert_eq!(pdfjs_next, 132_196_588);
        assert_eq!(data[pdfjs_next - 4..pdfjs_next], [0; 4], "pdf.js reads a data length of 0 for segment 2");
        assert_eq!(
            jbig2_segment(&data, pdfjs_next).map(|(kind, body)| (kind, body.end)),
            Some((62, data.len())),
            "a whole comment segment starts where pdf.js ends segment 2's header"
        );
        let Err(error) = jbig2_segments_clean(&data) else { panic!("a stream whose comment pdf.js would read was accepted") };
        assert!(error.to_string().contains("which squint cannot look inside"), "{error}");
    }

    /// Strip checks every JBIG2 and globals stream again after removing
    /// metadata and refuses the document when they differ from what it
    /// checked first. A JBIG2 picture with no globals, typed as a
    /// cross-reference stream, passes the first check and is then deleted
    /// with the stale cross-reference streams; the second check finds no
    /// JBIG2 stream at all and errs on nothing, so only the comparison of
    /// the two refuses the document.
    #[test]
    fn strip_refuses_when_removing_metadata_changes_a_jbig2_stream() {
        let picture = [jb2_page(1), jb2_generic(2)].concat();
        let dict = format!("/Type/XRef/Subtype/Image/Width 8/Height 1/ColorSpace/DeviceGray/BitsPerComponent 1/Filter/JBIG2Decode/Length {}", picture.len());
        let bytes = hand_written(
            &[
                (1, b"<</Type/Catalog/Pages 2 0 R>>".to_vec()),
                (2, b"<</Type/Pages/Kids[3 0 R]/Count 1/MediaBox[0 0 612 792]>>".to_vec()),
                (3, b"<</Type/Page/Parent 2 0 R/Resources<</XObject<</Im0 4 0 R>>>>>>".to_vec()),
                (4, [format!("<<{dict}>>\nstream\n").as_bytes(), &picture, b"\nendstream"].concat()),
            ],
            "/Root 1 0 R",
        );
        let mut doc = Document::load_mem(&bytes).unwrap();
        assert_eq!(jbig2_streams(&doc).map(|kept| kept.len()).ok(), Some(1), "the picture passes the first check");
        strip_document_metadata(&mut doc);
        assert_eq!(jbig2_streams(&doc).map(|kept| kept.len()).ok(), Some(0), "the second check finds nothing and does not err");
        let Err(error) = strip_or_refusal(&bytes) else { panic!("Strip reported success") };
        assert!(error.to_string().contains("which squint cannot look inside"), "{error}");
    }

    /// A globals stream typed as a cross-reference stream passes the first
    /// check and is then deleted with the stale cross-reference streams,
    /// which would leave the picture naming a globals stream the saved file
    /// does not hold. The second check itself refuses the document, since
    /// the picture's /JBIG2Globals no longer names a stream.
    #[test]
    fn strip_refuses_when_removing_metadata_deletes_the_globals_a_jbig2_picture_names() {
        let (bytes, _) = jb2_globals_with("/Type/XRef");
        let mut doc = Document::load_mem(&bytes).unwrap();
        assert_eq!(jbig2_streams(&doc).map(|kept| kept.len()).ok(), Some(2), "the picture and its globals pass the first check");
        strip_document_metadata(&mut doc);
        assert!(jbig2_streams(&doc).is_err(), "the second check refuses the picture whose globals are gone");
        let Err(error) = strip_or_refusal(&bytes) else { panic!("Strip reported success") };
        assert!(error.to_string().contains("which squint cannot look inside"), "{error}");
    }

    /// Fast and Quality never touched a JBIG2 picture and still do not, with
    /// a comment in it or without.
    #[test]
    fn fast_and_quality_leave_a_jbig2_picture_and_its_globals_as_they_were() {
        let commented = [unhex(ISO_PICTURE_HEX), jb2_comment(3, 1, 0x2000_0000)].concat();
        for picture in [unhex(ISO_PICTURE_HEX), commented] {
            let (bytes, ids) = jb2_pdf(&[picture], Some((dictionary! {}, unhex(ISO_GLOBALS_HEX))), KEEP);
            let before = jb2_stored(&bytes, &ids);
            for mode in [Mode::Fast, Mode::Quality] {
                let out = rewrite(&bytes, mode, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{mode:?}: {e}"));
                assert!(jb2_stored(&out.data, &ids) == before, "{mode:?}: a JBIG2 stream or its dictionary changed");
            }
        }
    }

    /// A one-page PDF whose page contents are `q Q` in a stream whose
    /// dictionary also holds `entries`, written as they are stored.
    fn page_contents_with(entries: &str) -> Vec<u8> {
        let content = b"q Q";
        hand_written(
            &[
                (1, b"<</Type/Catalog/Pages 2 0 R>>".to_vec()),
                (2, b"<</Type/Pages/Kids[3 0 R]/Count 1/MediaBox[0 0 612 792]>>".to_vec()),
                (3, b"<</Type/Page/Parent 2 0 R/Contents 4 0 R>>".to_vec()),
                (4, [format!("<</Length {}{entries}>>\nstream\n", content.len()).as_bytes(), content, b"\nendstream"].concat()),
            ],
            "/Root 1 0 R",
        )
    }

    /// pdf.js and MuPDF read /F as /Filter when a stream has no /Filter, and
    /// pdf.js reads it first even when it has one, and /DP as /DecodeParms.
    /// The standard gives /F on a stream a file specification, a string or a
    /// dictionary, instead. Strip refuses a document with any stream whose
    /// /F holds a name or an array, or that has /DP, since what such a
    /// stream decodes to depends on the viewer; Fast and Quality do not.
    #[test]
    fn strip_refuses_a_filter_named_under_an_abbreviated_key() {
        let commented = [jb2_page(1), jb2_comment(2, 1, 0x2000_0000), jb2_generic(3)].concat();
        let refused: Vec<(&str, Vec<u8>)> = vec![
            (
                "/F /JBIG2Decode and no /Filter, over a comment",
                jb2_pdf(std::slice::from_ref(&commented), None, &|_, dict, _| {
                    dict.remove(b"Filter");
                    dict.set("F", name("JBIG2Decode"));
                })
                .0,
            ),
            (
                "/Filter /FlateDecode and /F /JBIG2Decode, over a comment",
                jb2_pdf(&[zlib_stored(&commented)], None, &|_, dict, _| {
                    dict.set("Filter", name("FlateDecode"));
                    dict.set("F", name("JBIG2Decode"));
                })
                .0,
            ),
            (
                "/F /DCTDecode and no /Filter, over a JPEG with EXIF",
                jb2_pdf(&[jpeg_with_exif()], None, &|_, dict, _| {
                    dict.remove(b"Filter");
                    dict.set("F", name("DCTDecode"));
                })
                .0,
            ),
            (
                "/F [/JBIG2Decode] and no /Filter, over a comment",
                jb2_pdf(std::slice::from_ref(&commented), None, &|_, dict, _| {
                    dict.remove(b"Filter");
                    dict.set("F", vec![name("JBIG2Decode")]);
                })
                .0,
            ),
            (
                "/F naming /JBIG2Decode through a reference, over a comment",
                jb2_pdf(std::slice::from_ref(&commented), None, &|doc, dict, _| {
                    dict.remove(b"Filter");
                    dict.set("F", Object::Reference(doc.add_object(name("JBIG2Decode"))));
                })
                .0,
            ),
            (
                "/DP on a JPEG picture",
                jb2_pdf(&[jpeg_with_exif()], None, &|_, dict, _| {
                    dict.set("Filter", name("DCTDecode"));
                    dict.set("DP", dictionary! {});
                })
                .0,
            ),
            (
                "/DP on a clean JBIG2 picture",
                jb2_pdf(&[jb2_drawing()], Some((dictionary! {}, jb2_symbols(0))), &|_, dict, g| {
                    dict.set("DP", dictionary! { "JBIG2Globals" => Object::Reference(g.unwrap()) });
                })
                .0,
            ),
            ("/DP on a clean JBIG2 globals stream", jb2_pdf(&[jb2_drawing()], Some((dictionary! { "DP" => dictionary! {} }, jb2_symbols(0))), KEEP).0),
            ("/F /FlateDecode on a page's contents", page_contents_with("/F/FlateDecode")),
        ];
        let accepted = [
            ("/F a file specification string on a page's contents", page_contents_with("/F(notes.txt)")),
            ("/F a file specification dictionary on a page's contents", page_contents_with("/F<</Type/Filespec/F(notes.txt)>>")),
            ("an ordinary document", pdf_with_image(name("DCTDecode"), jpeg_with_exif())),
        ];
        let reason = "a stream in this PDF names its filter with an abbreviated key, which viewers read in different ways, so its metadata cannot be shown to be removed";
        let mut wrong = Vec::new();
        for (case, bytes) in &refused {
            match strip_or_refusal(bytes) {
                Ok(_) => wrong.push(format!("{case}: Strip reported success")),
                Err(e) if !e.to_string().contains(reason) => wrong.push(format!("{case}: refused for another reason: {e}")),
                Err(_) => {}
            }
            if let Err(e) = rewrite(bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)) {
                wrong.push(format!("{case}: Fast refused: {e}"));
            }
        }
        for (case, bytes) in &accepted {
            if let Err(e) = strip_or_refusal(bytes) {
                wrong.push(format!("{case}: refused: {e}"));
            }
        }
        assert!(wrong.is_empty(), "{} cases wrong:\n{}", wrong.len(), wrong.join("\n"));
    }

    /// A filter may be named through a reference. It still names DCTDecode.
    #[test]
    fn a_filter_given_by_reference_is_followed() {
        let mut doc = Document::with_version("1.5");
        let filter = doc.add_object(name("DCTDecode"));
        let picture = doc.add_object(Object::Stream(lopdf::Stream::new(
            dictionary! {
                "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 1, "Height" => 1,
                "ColorSpace" => name("DeviceRGB"), "BitsPerComponent" => 8, "Filter" => Object::Reference(filter),
            },
            jpeg_with_exif(),
        )));
        one_page(
            &mut doc,
            dictionary! { "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => Object::Reference(picture) } } },
            dictionary! { "MediaBox" => rect(612, 792) },
        );
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        let out = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(first_image_content(&out.data), SCAN_ONLY, "the EXIF survived");
    }

    /// A one-page PDF with an AcroForm signature field. `signature` is the
    /// field's value, or `None` for a field nobody has signed yet.
    fn pdf_with_signature_field(signature: Option<lopdf::Dictionary>) -> Vec<u8> {
        let mut doc = Document::with_version("1.7");
        let (_, page) = one_page(&mut doc, dictionary! {}, dictionary! { "MediaBox" => rect(612, 792) });
        let mut field = dictionary! {
            "FT" => name("Sig"), "T" => Object::string_literal("Signature1"),
            "Type" => name("Annot"), "Subtype" => name("Widget"), "Rect" => rect(0, 0),
            "P" => Object::Reference(page),
        };
        if let Some(sig) = signature {
            field.set("V", Object::Reference(doc.add_object(sig)));
        }
        let field = doc.add_object(field);
        let root = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        let catalog = doc.get_object_mut(root).unwrap().as_dict_mut().unwrap();
        catalog.set("AcroForm", dictionary! { "Fields" => vec![Object::Reference(field)], "SigFlags" => 3 });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    fn signed_by(who: &str) -> lopdf::Dictionary {
        dictionary! {
            "Type" => name("Sig"), "Filter" => name("Adobe.PPKLite"),
            "SubFilter" => name("adbe.pkcs7.detached"),
            "Name" => Object::string_literal(who), "Location" => Object::string_literal("Phoenix, AZ"),
            "Reason" => Object::string_literal("I approve this document"),
            "M" => Object::string_literal("D:20261018120000-07'00'"),
            "ByteRange" => vec![0.into(), 840.into(), 960.into(), 240.into()],
            "Contents" => Object::String(vec![0x30, 0x82, 0x01, 0x00], lopdf::StringFormat::Hexadecimal),
        }
    }

    /// A signature names its signer, where and when it was made, and why.
    /// Rewriting the document breaks the signature anyway, so any change,
    /// Strip or a shrink, would leave a document that claims a signature it no
    /// longer carries. A signed PDF is refused with a reason instead.
    #[test]
    fn a_signed_pdf_is_refused_with_a_reason_in_every_mode() {
        let bytes = pdf_with_signature_field(Some(signed_by("Ben Meadows")));
        for mode in [Mode::Strip, Mode::Fast, Mode::Quality] {
            match rewrite(&bytes, mode, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)) {
                Ok(_) => panic!("a signed PDF was rewritten in {mode:?}"),
                Err(e) => assert!(matches!(e, Error::Signed), "{mode:?} refused for another reason: {e}"),
            }
        }
    }

    fn strip_or_refusal(bytes: &[u8]) -> Result<Rewritten, Error> {
        rewrite(bytes, Mode::Strip, 0.0, 0.0, 0, None)
    }

    /// The byte range may be written as a separate object. It is still a
    /// signature, and so is a dictionary that says it is one without it.
    #[test]
    fn a_signature_is_found_whatever_form_its_entries_take() {
        // The range as its own object, in the same document as the field.
        let mut doc = Document::with_version("1.7");
        let (_, page) = one_page(&mut doc, dictionary! {}, dictionary! { "MediaBox" => rect(612, 792) });
        let range = doc.add_object(Object::Array(vec![0.into(), 840.into(), 960.into(), 240.into()]));
        let mut sig = signed_by("Ben Meadows");
        sig.remove(b"Type");
        sig.set("ByteRange", Object::Reference(range));
        let sig = doc.add_object(sig);
        let field = doc.add_object(dictionary! {
            "FT" => name("Sig"), "T" => Object::string_literal("Signature1"), "Type" => name("Annot"),
            "Subtype" => name("Widget"), "Rect" => rect(0, 0), "P" => Object::Reference(page),
            "V" => Object::Reference(sig),
        });
        let root = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        doc.get_object_mut(root).unwrap().as_dict_mut().unwrap()
            .set("AcroForm", dictionary! { "Fields" => vec![Object::Reference(field)] });
        let mut indirect = Vec::new();
        doc.save_to(&mut indirect).unwrap();
        let reloaded = Document::load_mem(&indirect).unwrap();
        let byte_range = reloaded.objects.values().filter_map(|o| o.as_dict().ok())
            .find_map(|d| d.get(b"ByteRange").ok().cloned());
        assert!(matches!(byte_range, Some(Object::Reference(_))), "the fixture lost its indirect range");
        assert!(matches!(strip_or_refusal(&indirect), Err(Error::Signed)), "an indirect byte range was missed");

        let mut typed_only = signed_by("Ben Meadows");
        typed_only.remove(b"ByteRange");
        typed_only.remove(b"Contents");
        let bytes = pdf_with_signature_field(Some(typed_only));
        assert!(matches!(strip_or_refusal(&bytes), Err(Error::Signed)), "a type-only signature was missed");
    }

    /// An earlier revision's signature that nothing refers to any more does
    /// not make the document signed, and Strip drops it with its signer.
    #[test]
    fn an_unreferenced_signature_from_an_earlier_revision_is_not_a_signature() {
        let mut doc = Document::with_version("1.7");
        one_page(&mut doc, dictionary! {}, dictionary! { "MediaBox" => rect(612, 792) });
        doc.add_object(signed_by("Old Signer"));
        doc.trailer.set("Info", dictionary! { "Author" => Object::string_literal("Ben Meadows") });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        for mode in [Mode::Strip, Mode::Fast] {
            let out = rewrite(&bytes, mode, 80.0, 75.0, 8, None).unwrap_or_else(|e| panic!("{mode:?}: {e}"));
            let written = Document::load_mem(&out.data).unwrap();
            assert!(!mentions(&written, b"Old Signer"), "{mode:?} wrote the stale signer out");
        }
    }

    /// A form Adobe extended for Reader carries a usage-rights signature
    /// made with Adobe's key, not a person's. It is not a reason to refuse the
    /// file; the rewrite drops it, since a broken one makes Reader warn.
    #[test]
    fn a_reader_usage_rights_signature_is_dropped_rather_than_refused() {
        let mut doc = Document::with_version("1.7");
        one_page(&mut doc, dictionary! {}, dictionary! { "MediaBox" => rect(612, 792) });
        let mut ur = signed_by("ARE Acrobat Product v8.0 P23 0002337");
        ur.set("Reference", vec![Object::Dictionary(dictionary! {
            "Type" => name("SigRef"), "TransformMethod" => name("UR3") })]);
        let ur = doc.add_object(ur);
        let root = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        let catalog = doc.get_object_mut(root).unwrap().as_dict_mut().unwrap();
        catalog.set("Perms", dictionary! { "UR3" => Object::Reference(ur) });
        doc.trailer.set("Info", dictionary! { "Author" => Object::string_literal("Ben Meadows") });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();

        for mode in [Mode::Strip, Mode::Fast] {
            let out = rewrite(&bytes, mode, 80.0, 75.0, 8, None).unwrap_or_else(|e| panic!("{mode:?}: {e}"));
            let doc = Document::load_mem(&out.data).unwrap();
            let catalog = doc.catalog().unwrap();
            let rights = catalog.get(b"Perms").and_then(|p| doc.dereference(p)).ok()
                .and_then(|(_, p)| p.as_dict().ok().map(|d| d.has(b"UR3")));
            assert_ne!(rights, Some(true), "{mode:?} kept the usage-rights signature");
        }
    }

    /// Only the signature at the catalog's /Perms /UR3 is Reader's. A
    /// person's signature in a form field that claims the UR3 transform is
    /// still a person's signature.
    #[test]
    fn a_field_signature_claiming_usage_rights_is_still_refused() {
        let mut sig = signed_by("Ben Meadows");
        sig.set("Reference", vec![Object::Dictionary(dictionary! {
            "Type" => name("SigRef"), "TransformMethod" => name("UR3") })]);
        let bytes = pdf_with_signature_field(Some(sig));
        assert!(matches!(strip_or_refusal(&bytes), Err(Error::Signed)), "a signer hid behind the UR3 transform");
    }

    /// A form with a signature field that nobody has signed carries no
    /// signature to break, so it is not refused.
    #[test]
    fn an_unsigned_signature_field_is_not_refused() {
        let bytes = pdf_with_signature_field(None);
        rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
    }

    /// A timestamp-only document signature (/DocTimeStamp) is a signature too.
    #[test]
    fn a_document_timestamp_counts_as_a_signature() {
        let mut stamp = signed_by("TSA");
        stamp.set("Type", name("DocTimeStamp"));
        stamp.set("SubFilter", name("ETSI.RFC3161"));
        // Without /Contents only the type identifies it.
        stamp.remove(b"Contents");
        let bytes = pdf_with_signature_field(Some(stamp));
        assert!(matches!(rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None), Err(Error::Signed)),
                "a time-stamped PDF was rewritten");
    }

    /// A PDF with one attached file and an author.
    fn pdf_with_attachment() -> Vec<u8> {
        let mut doc = Document::with_version("1.7");
        one_page(&mut doc, dictionary! {}, dictionary! { "MediaBox" => rect(612, 792) });
        let file = doc.add_object(Object::Stream(lopdf::Stream::new(
            dictionary! { "Type" => name("EmbeddedFile") },
            b"attached notes, taken at 33.4484N 112.0740W".to_vec(),
        )));
        let spec = doc.add_object(dictionary! {
            "Type" => name("Filespec"), "F" => Object::string_literal("notes.txt"),
            "EF" => dictionary! { "F" => Object::Reference(file) },
        });
        let root = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        let catalog = doc.get_object_mut(root).unwrap().as_dict_mut().unwrap();
        catalog.set("Names", dictionary! { "EmbeddedFiles" => dictionary! {
            "Names" => vec![Object::string_literal("notes.txt"), Object::Reference(spec)] } });
        doc.trailer.set("Info", dictionary! { "Author" => Object::string_literal("Ben Meadows") });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    fn attachment_content(bytes: &[u8]) -> Option<Vec<u8>> {
        let doc = Document::load_mem(bytes).unwrap();
        doc.objects.values().filter_map(|o| o.as_stream().ok()).find_map(|s| {
            let kind = s.dict.get(b"Type").and_then(Object::as_name).ok();
            (kind == Some(&b"EmbeddedFile"[..])).then(|| s.decompressed_content().unwrap_or_else(|_| s.content.clone()))
        })
    }

    /// A one-page PDF whose catalog lists the given filespecs as attachments,
    /// with an author so that Strip has something else to remove.
    fn pdf_with_filespecs(build: impl FnOnce(&mut Document) -> Vec<Object>) -> Vec<u8> {
        let mut doc = Document::with_version("1.7");
        one_page(&mut doc, dictionary! {}, dictionary! { "MediaBox" => rect(612, 792) });
        let specs = build(&mut doc);
        let mut names = Vec::new();
        for (n, spec) in specs.into_iter().enumerate() {
            names.push(Object::string_literal(format!("file{n}")));
            names.push(spec);
        }
        let root = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        let catalog = doc.get_object_mut(root).unwrap().as_dict_mut().unwrap();
        catalog.set("Names", dictionary! { "EmbeddedFiles" => dictionary! { "Names" => names } });
        doc.trailer.set("Info", dictionary! { "Author" => Object::string_literal("Ben Meadows") });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    fn file_stream(doc: &mut Document, typed: bool, body: &[u8]) -> ObjectId {
        let dict = if typed { dictionary! { "Type" => name("EmbeddedFile") } } else { dictionary! {} };
        doc.add_object(Object::Stream(lopdf::Stream::new(dict, body.to_vec())))
    }

    fn filespec(doc: &mut Document, ef: lopdf::Dictionary) -> Object {
        Object::Reference(doc.add_object(dictionary! { "Type" => name("Filespec"), "EF" => ef }))
    }

    /// /Type on an embedded file stream is optional; what makes a stream an
    /// attachment is the filespec's /EF pointing at it.
    #[test]
    fn an_attachment_without_a_type_is_counted() {
        let bytes = pdf_with_filespecs(|doc| {
            let file = file_stream(doc, false, b"untyped attachment");
            vec![filespec(doc, dictionary! { "F" => Object::Reference(file) })]
        });
        assert_eq!(rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap().attachments, 1);
    }

    /// One file is one attachment: two filespecs naming the same stream, or
    /// one filespec giving the same file as /F and /UF in two streams.
    #[test]
    fn each_attached_file_is_counted_once() {
        let bytes = pdf_with_filespecs(|doc| {
            let shared = file_stream(doc, true, b"shared");
            let (f, uf) = (file_stream(doc, true, b"same file"), file_stream(doc, true, b"same file"));
            vec![
                filespec(doc, dictionary! { "F" => Object::Reference(shared) }),
                filespec(doc, dictionary! { "F" => Object::Reference(shared) }),
                filespec(doc, dictionary! { "F" => Object::Reference(f), "UF" => Object::Reference(uf) }),
            ]
        });
        assert_eq!(rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, None).unwrap().attachments, 2);
    }

    /// An embedded file stream that nothing refers to is not an attachment a
    /// reader can open, and a shrink, which does not prune, must not count it.
    #[test]
    fn an_orphaned_file_stream_is_not_counted() {
        let bytes = pdf_with_filespecs(|doc| {
            file_stream(doc, true, b"orphan");
            Vec::new()
        });
        assert_eq!(rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, None).unwrap().attachments, 0);
    }

    /// With nothing else to remove, a PDF that carries an attachment is not
    /// "nothing to remove": Strip says what it left unread.
    #[test]
    fn a_strip_that_finds_only_attachments_says_so() {
        let mut doc = Document::with_version("1.7");
        one_page(&mut doc, dictionary! {}, dictionary! { "MediaBox" => rect(612, 792) });
        let file = file_stream(&mut doc, true, b"the only thing in here");
        let spec = filespec(&mut doc, dictionary! { "F" => Object::Reference(file) });
        let root = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        let catalog = doc.get_object_mut(root).unwrap().as_dict_mut().unwrap();
        catalog.set("Names", dictionary! { "EmbeddedFiles" => dictionary! {
            "Names" => vec![Object::string_literal("a.txt"), spec] } });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        match crate::optimize(&bytes, Mode::Strip, 0.0, 0.0, None, 0, None) {
            Err(Error::AttachmentsUnread { attachments: 1 }) => {}
            other => panic!("expected the attachment to be reported, got {:?}", other.map(|o| o.data.len())),
        }
    }

    /// A PDF can carry files of its own: an invoice's XML, a spreadsheet, a
    /// photograph with its own location. No mode reads or changes them, and
    /// Strip said nothing about them, so a document with an attachment came
    /// back looking clean. They are kept as they are, and counted.
    #[test]
    fn files_attached_to_a_pdf_are_kept_and_counted() {
        let bytes = pdf_with_attachment();
        for mode in [Mode::Strip, Mode::Fast] {
            let out = rewrite(&bytes, mode, 80.0, 75.0, 8, None).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(out.attachments, 1, "{mode:?} did not count the attached file");
            assert_eq!(attachment_content(&out.data).as_deref(),
                       Some(&b"attached notes, taken at 33.4484N 112.0740W"[..]), "{mode:?} changed the attachment");
        }
        let plain = pdf_with_image(name("DCTDecode"), jpeg_with_exif());
        assert_eq!(rewrite(&plain, Mode::Strip, 0.0, 0.0, 0, None).unwrap().attachments, 0);
    }

    /// A picture Strip cannot walk keeps whatever it carries, so the document
    /// is refused rather than written with it and reported clean.
    #[test]
    fn a_picture_that_cannot_be_read_refuses_the_strip() {
        let mut truncated = jpeg_with_exif();
        truncated.truncate(truncated.len() - 2); // no end of image
        let bytes = pdf_with_image(name("DCTDecode"), truncated);
        assert!(rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).is_err(), "written with its EXIF");
    }

    /// An HDR photograph placed whole in a PDF keeps its gain map, as it does
    /// when stripped on its own. Cutting at the primary's end of image threw
    /// the map away.
    #[test]
    fn a_picture_inside_keeps_its_gain_map() {
        let iso: &[u8] = b"urn:iso:std:iso:ts:21496:-1\0\0\0";
        let mut map = vec![0xFF, 0xD8, 0xFF, 0xE2];
        map.extend_from_slice(&((iso.len() + 2) as u16).to_be_bytes());
        map.extend_from_slice(iso);
        map.extend_from_slice(&SCAN_ONLY[2..]);
        let photo = crate::gainmap::attach(&jpeg_with_exif(), &[map], None).unwrap();

        let out = rewrite(&pdf_with_image(name("DCTDecode"), photo), Mode::Strip, 0.0, 0.0, 0, None)
            .unwrap_or_else(|e| panic!("{e}"));
        let stored = first_image_content(&out.data);
        assert!(!stored.windows(4).any(|w| w == b"Exif"), "the EXIF survived");
        let found = crate::gainmap::extract(&stored).expect("the gain map was cut off");
        assert_eq!(found.images.len(), 1);
    }

    #[test]
    fn a_pdf_is_recognised_by_its_marker_wherever_it_starts() {
        assert!(is_pdf(b"%PDF-1.7\n..."));
        // Some writers put a byte order mark or stray bytes first, and the file
        // opens everywhere else, so it is not refused here on a technicality.
        assert!(is_pdf(b"\xef\xbb\xbf   %PDF-1.4 rest"));
        assert!(!is_pdf(b"\x89PNG\r\n\x1a\n"));
        assert!(!is_pdf(b"not a pdf"));
        assert!(!is_pdf(b""));
        // The marker has to be near the front, not anywhere in a large file.
        let mut late = vec![b'x'; 4096];
        late.extend_from_slice(b"%PDF-1.7");
        assert!(!is_pdf(&late));
    }

    /// A picture whose first kilobyte holds the marker, in a JPEG comment as
    /// ExifTool writes one or a PNG text chunk, was read as a PDF, and Strip
    /// refused it as a document lopdf could not parse.
    #[test]
    fn a_picture_carrying_the_marker_is_still_a_picture() {
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xFE, 0x00, 0x1A];
        jpeg.extend_from_slice(b"%PDF-1.7 scanned by Jane");
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x07, b'f', b'r', b'a', b'm', b'e']);
        jpeg.extend_from_slice(&[0xFF, 0xDA, 0x00, 0x05, 0x01, 0x01, 0x00, 0x11, 0x22, 0xFF, 0xD9]);
        assert!(!is_pdf(&jpeg), "a JPEG with the marker in a comment was read as a PDF");
        let out = crate::optimize(&jpeg, Mode::Strip, 0.0, 0.0, None, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert!(!out.data.windows(5).any(|w| w == b"%PDF-"), "the comment survived");

        let mut png = b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR".to_vec();
        png.extend_from_slice(&[0; 17]);
        png.extend_from_slice(b"\0\0\0\x10tEXt%PDF-1.4 notes");
        assert!(!is_pdf(&png), "a PNG with the marker in a text chunk was read as a PDF");
    }

    #[test]
    fn a_picture_keeps_the_profile_its_colours_are_defined_by() {
        // Flat raw samples above the perceptual minimum, so the fast encode
        // is far smaller than the source and the rewrite goes through.
        let side = MIN_IMAGE_DIM + 15;
        let raw = |components: usize| vec![0x80u8; side * side * components];
        let mut doc = Document::with_version("1.5");
        let profile = doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! { "N" => 3 }, vec![])));
        let icc = Object::Array(vec![name("ICCBased"), Object::Reference(profile)]);
        let tagged = doc.add_object(Object::Stream(lopdf::Stream::new(
            dictionary! {
                "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => side as i64, "Height" => side as i64,
                "ColorSpace" => icc, "BitsPerComponent" => 8,
            },
            raw(3),
        )));
        let grey = doc.add_object(Object::Stream(lopdf::Stream::new(
            dictionary! {
                "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => side as i64, "Height" => side as i64,
                "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 8,
            },
            raw(1),
        )));
        one_page(
            &mut doc,
            dictionary! { "Resources" => dictionary! { "XObject" => dictionary! {
                "Im0" => Object::Reference(tagged), "Im1" => Object::Reference(grey),
            } } },
            dictionary! { "MediaBox" => rect(612, 792) },
        );
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();

        let rewritten = rewrite(&bytes, Mode::Fast, 0.0, 75.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(rewritten.images_rewritten, 2, "both pictures should have been re-encoded");

        let after = Document::load_mem(&rewritten.data).unwrap();
        let space_of = |id: ObjectId| after.get_object(id).unwrap().as_stream().unwrap().dict.get(b"ColorSpace").unwrap().clone();
        // The profile is still the space the samples are read through.
        let kept = space_of(tagged);
        assert_eq!(kept.as_array().unwrap()[0].as_name().unwrap(), b"ICCBased", "the profile was dropped: {kept:?}");
        // One channel became three, and a one-channel profile would lie about them.
        assert_eq!(space_of(grey).as_name().unwrap(), b"DeviceRGB");
    }

    #[test]
    fn the_filters_that_would_come_out_worse_are_left_alone() {
        // One bit per pixel. A JPEG of fax-coded text is both larger and worse.
        for filter in [&b"CCITTFaxDecode"[..], b"JBIG2Decode"] {
            assert!(is_untouchable_filter(filter), "{filter:?} must be left alone");
        }
        for filter in [&b"DCTDecode"[..], b"FlateDecode", b"LZWDecode", b"JPXDecode"] {
            assert!(!is_untouchable_filter(filter));
        }
    }

    #[test]
    fn the_outermost_filter_is_the_one_the_bytes_are_in() {
        let named = lopdf::Stream::new(dictionary! { "Filter" => Object::Name(b"DCTDecode".to_vec()) }, vec![]);
        assert_eq!(outermost_filter(&named).as_deref(), Some(&b"DCTDecode"[..]));

        // A chain is applied in order, so the last one named is the encoding
        // the stored bytes actually carry.
        let chained = lopdf::Stream::new(
            dictionary! { "Filter" => Object::Array(vec![
                Object::Name(b"FlateDecode".to_vec()),
                Object::Name(b"DCTDecode".to_vec()),
            ]) },
            vec![],
        );
        assert_eq!(outermost_filter(&chained).as_deref(), Some(&b"DCTDecode"[..]));

        let bare = lopdf::Stream::new(dictionary! {}, vec![]);
        assert_eq!(outermost_filter(&bare), None);
    }

    #[test]
    fn a_mask_is_not_a_picture() {
        let mut doc = Document::with_version("1.5");
        // A JPEG-coded soft mask looks like any other grey picture from its
        // own dictionary; only the picture that uses it says what it is.
        let soft = doc.add_object(image(dictionary! {
            "Type" => name("XObject"), "Subtype" => name("Image"),
            "ColorSpace" => name("DeviceGray"), "Filter" => name("DCTDecode"),
        }));
        let stencil = doc.add_object(image(dictionary! {
            "Type" => name("XObject"), "Subtype" => name("Image"), "ImageMask" => Object::Boolean(true),
        }));
        let picture = doc.add_object(image(dictionary! {
            "Type" => name("XObject"), "Subtype" => name("Image"), "ColorSpace" => name("DeviceRGB"),
            "SMask" => Object::Reference(soft), "Mask" => Object::Reference(stencil),
        }));
        let plain = doc.add_object(image(dictionary! { "Type" => name("XObject"), "Subtype" => name("Image") }));
        doc.add_object(image(dictionary! { "Type" => name("XObject"), "Subtype" => name("Form") }));

        assert_eq!(image_candidates(&doc), vec![picture, plain]);
    }

    #[test]
    fn a_colour_space_named_through_a_profile_is_still_read() {
        let doc = Document::with_version("1.5");

        assert_eq!(colour_components(&doc, &Object::Name(b"DeviceRGB".to_vec())), Some(3));
        assert_eq!(colour_components(&doc, &Object::Name(b"DeviceGray".to_vec())), Some(1));
        assert_eq!(colour_components(&doc, &Object::Name(b"DeviceCMYK".to_vec())), None);

        // What a scanner actually writes: the space points at an ICC profile
        // and the component count lives on that stream. Reading only the plain
        // names skipped an 11 MB file that compressed to 183 KB once this
        // worked.
        let profile = Object::Stream(lopdf::Stream::new(dictionary! { "N" => 3 }, vec![]));
        let icc = Object::Array(vec![Object::Name(b"ICCBased".to_vec()), profile]);
        assert_eq!(colour_components(&doc, &icc), Some(3));

        let grey = Object::Array(vec![
            Object::Name(b"ICCBased".to_vec()),
            Object::Stream(lopdf::Stream::new(dictionary! { "N" => 1 }, vec![])),
        ]);
        assert_eq!(colour_components(&doc, &grey), Some(1));

        // Four components is CMYK. Converting it without honouring the profile
        // changes the colours, so it is left alone.
        let cmyk = Object::Array(vec![
            Object::Name(b"ICCBased".to_vec()),
            Object::Stream(lopdf::Stream::new(dictionary! { "N" => 4 }, vec![])),
        ]);
        assert_eq!(colour_components(&doc, &cmyk), None);

        // An indexed or separation space is not one this reads.
        let indexed = Object::Array(vec![Object::Name(b"Indexed".to_vec()), Object::Integer(255)]);
        assert_eq!(colour_components(&doc, &indexed), None);
    }

    #[test]
    fn a_page_size_declared_once_on_the_tree_is_still_read() {
        // What Ghostscript, LibreOffice and Word's export write: one box on
        // the root, and every page inherits it.
        let mut doc = Document::with_version("1.5");
        let (tree, page) = one_page(&mut doc, dictionary! {}, dictionary! { "MediaBox" => rect(842, 1191) });
        assert_eq!(longest_page_pt(&doc), 1191.0, "an A3 page inherited from the tree");

        // A page's own box wins over the tree's.
        doc.get_dictionary_mut(page).unwrap().set("MediaBox", rect(612, 792));
        assert_eq!(longest_page_pt(&doc), 792.0);

        // No box anywhere is US Letter, not zero.
        doc.get_dictionary_mut(page).unwrap().remove(b"MediaBox");
        doc.get_dictionary_mut(tree).unwrap().remove(b"MediaBox");
        assert_eq!(longest_page_pt(&doc), FALLBACK_PAGE_LONG_PT);
    }

    #[test]
    fn a_document_stops_saying_who_made_it() {
        let mut doc = Document::with_version("1.5");
        let info = doc.add_object(dictionary! {
            "Producer" => Object::string_literal("iPhone OS 11.3 Quartz PDFContext"),
            "Author" => Object::string_literal("Ben Meadows"),
            "CreationDate" => Object::string_literal("D:20180210154820-07'00'"),
        });
        doc.trailer.set("Info", Object::Reference(info));

        let removed = strip_document_metadata(&mut doc);
        assert_eq!(removed, 3, "every entry should have gone");

        let left = doc.get_dictionary(info).expect("the dictionary survives as an empty one");
        assert!(left.is_empty(), "the info dictionary still names something");

        // Running it again finds nothing, which is how the caller tells an
        // already-clean document from one it changed.
        assert_eq!(strip_document_metadata(&mut doc), 0);
    }

    #[test]
    fn an_xmp_packet_leaves_the_file_and_not_only_the_catalog() {
        let mut doc = Document::with_version("1.5");
        let mut packet = |tool: &str| {
            doc.add_object(Object::Stream(lopdf::Stream::new(
                dictionary! { "Type" => name("Metadata"), "Subtype" => name("XML") },
                format!("<x:xmpmeta><rdf:Description xmp:CreatorTool=\"{tool}\"/></x:xmpmeta>").into_bytes(),
            )))
        };
        let on_document = packet("Quartz PDFContext");
        let on_page = packet("Adobe Photoshop");
        let on_picture = packet("Adobe Illustrator");
        // Nothing points at this one: an earlier writer left it behind.
        let orphan = packet("Acrobat Pro");

        let picture = doc.add_object(image(dictionary! {
            "Type" => name("XObject"), "Subtype" => name("Image"), "Metadata" => Object::Reference(on_picture),
        }));
        let (_, page) = one_page(
            &mut doc,
            dictionary! {
                "Metadata" => Object::Reference(on_page),
                "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => Object::Reference(picture) } },
            },
            dictionary! {},
        );
        let catalog = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        doc.get_dictionary_mut(catalog).unwrap().set("Metadata", Object::Reference(on_document));

        assert_eq!(strip_document_metadata(&mut doc), 3, "one entry each on the catalog, the page and the picture");
        for id in [on_document, on_page, on_picture, orphan] {
            assert!(!doc.has_object(id), "packet {id:?} is still in the object table");
        }
        assert!(doc.get_object(picture).is_ok(), "the picture itself stays");
        assert!(!doc.get_dictionary(page).unwrap().has(b"Metadata"));

        // What matters is the file, not the object table: `save_to` writes
        // every object it holds, pointed at or not.
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        assert!(!out.windows(11).any(|w| w == b"CreatorTool"), "an XMP packet survived into the written file");

        assert_eq!(strip_document_metadata(&mut doc), 0);
    }

    /// A PDF written byte by byte: each object's number and body, then a
    /// cross-reference table in which a number with no body is free, then the
    /// trailer entries given.
    fn hand_written(objects: &[(u32, Vec<u8>)], trailer: &str) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n".to_vec();
        let size = objects.iter().map(|(n, _)| *n).max().unwrap_or(0) as usize + 1;
        let mut offsets = vec![None; size];
        for (n, body) in objects {
            offsets[*n as usize] = Some(out.len());
            out.extend_from_slice(format!("{n} 0 obj\n").as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {size}\n").as_bytes());
        for offset in offsets {
            let entry = match offset {
                Some(at) => format!("{at:010} 00000 n \n"),
                None => "0000000000 65535 f \n".to_string(),
            };
            out.extend_from_slice(entry.as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<</Size {size}{trailer}>>\nstartxref\n{xref}\n%%EOF\n").as_bytes());
        out
    }

    const CANARY_PAGE: &[u8] = b"BT /F1 24 Tf 72 700 Td (SQUINT-CANARY-TEXT) Tj ET";

    /// One page of text and an author, the bodies of the page's content
    /// stream and the info dictionary's author given as they are stored.
    fn text_document(content: &[u8], author: &str, more: Vec<(u32, Vec<u8>)>, trailer: &str) -> Vec<u8> {
        let mut objects = vec![
            (1, b"<</Type/Catalog/Pages 2 0 R>>".to_vec()),
            (2, b"<</Type/Pages/Kids[3 0 R]/Count 1/MediaBox[0 0 612 792]>>".to_vec()),
            (3, b"<</Type/Page/Parent 2 0 R/Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>".to_vec()),
            (4, [format!("<</Length {}>>\nstream\n", content.len()).as_bytes(), content, b"\nendstream"].concat()),
            (5, b"<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>".to_vec()),
            (6, format!("<</Author {author}>>").into_bytes()),
        ];
        objects.extend(more);
        hand_written(&objects, &format!("/Root 1 0 R/Info 6 0 R{trailer}"))
    }

    /// One-page PDF 1.4 files, each the page of `CANARY_PAGE` and an author
    /// of "SQUINT-CANARY-AUTHOR", encrypted with the standard security
    /// handler at revision 2 (/V 1/R 2): RC4 with a 40-bit key, and
    /// printing, changing, copying and annotating not permitted (/P -64).
    /// The file ID is "squint-fixture-1" twice. Each was made with an owner
    /// password; the first and third have an empty user password and open
    /// without one, the second has a user password set. No test needs the
    /// owner or the user password.
    ///
    /// The encryption dictionary is object 7 in the first two, and written
    /// into the trailer itself in the third.
    const RC4_40_EMPTY_USER_PASSWORD: &[u8] = include_bytes!("../tests/fixtures/rc4-40-empty-user-password.pdf");
    const RC4_40_WITH_USER_PASSWORD: &[u8] = include_bytes!("../tests/fixtures/rc4-40-with-user-password.pdf");
    const RC4_40_STANDARD_HANDLER_IN_THE_TRAILER: &[u8] =
        include_bytes!("../tests/fixtures/rc4-40-standard-handler-in-the-trailer.pdf");

    /// Documents that are encrypted, each refused in every mode before
    /// anything is rewritten.
    fn encrypted_fixtures() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            // Opens in any viewer without a password; lopdf decrypts it, and
            // a rewrite would come out with the encryption and the
            // permissions gone.
            ("rc4_40_empty_user_password", RC4_40_EMPTY_USER_PASSWORD.to_vec()),
            // Needs a password to open; lopdf loads it as an empty document.
            ("rc4_40_with_user_password", RC4_40_WITH_USER_PASSWORD.to_vec()),
            // A security handler nothing here knows.
            (
                "unknown_security_handler",
                text_document(
                    b"BT ET",
                    "(SQUINT-CANARY-AUTHOR)",
                    vec![(7, b"<</Filter/NoSuchHandler/V 9>>".to_vec())],
                    "/Encrypt 7 0 R/ID[<00><00>]",
                ),
            ),
            // The standard handler, written into the trailer rather than as
            // an object of its own, which lopdf does not decrypt through.
            ("standard_handler_in_the_trailer", RC4_40_STANDARD_HANDLER_IN_THE_TRAILER.to_vec()),
        ]
    }

    /// Documents that are not encrypted, and are rewritten as before.
    fn unencrypted_fixtures() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            ("plain_text_document", text_document(CANARY_PAGE, "(SQUINT-CANARY-AUTHOR)", vec![], "")),
            (
                "the_word_encrypt_in_a_string_and_a_page",
                text_document(b"BT /F1 24 Tf 72 700 Td (/Encrypt 7 0 R) Tj ET", "(/Encrypt 7 0 R)", vec![], ""),
            ),
        ]
    }

    /// Documents whose pages do not all load, refused in every mode: the
    /// rewrite writes only what was loaded, so a page lopdf could not read
    /// would be missing from the result.
    fn unloaded_page_fixtures() -> Vec<(&'static str, Vec<u8>)> {
        let two_pages = |page: Option<&[u8]>| {
            let mut objects = vec![
                (1, b"<</Type/Catalog/Pages 2 0 R>>".to_vec()),
                (2, b"<</Type/Pages/Kids[3 0 R 4 0 R]/Count 2/MediaBox[0 0 612 792]>>".to_vec()),
                (3, b"<</Type/Page/Parent 2 0 R>>".to_vec()),
            ];
            if let Some(body) = page {
                objects.push((4, body.to_vec()));
            }
            objects.push((5, b"<</Author(SQUINT-CANARY-AUTHOR)>>".to_vec()));
            hand_written(&objects, "/Root 1 0 R/Info 5 0 R")
        };
        vec![
            ("a_page_not_in_the_file", two_pages(None)),
            ("a_page_that_does_not_parse", two_pages(Some(b"<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792"))),
            (
                "no_page_tree",
                hand_written(
                    &[(1, b"<</Type/Catalog/Pages 9 0 R>>".to_vec()), (5, b"<</Author(SQUINT-CANARY-AUTHOR)>>".to_vec())],
                    "/Root 1 0 R/Info 5 0 R",
                ),
            ),
        ]
    }

    const ALL_MODES: [Mode; 3] = [Mode::Strip, Mode::Fast, Mode::Quality];

    /// The fixture that opens without a password is a real encrypted
    /// document: decrypted with the empty password, its page says what it
    /// was written to say. Without this, its refusal below could be a
    /// refusal of a broken file.
    #[test]
    fn the_encrypted_fixture_decrypts_with_the_empty_password() {
        let doc = Document::load_mem(RC4_40_EMPTY_USER_PASSWORD).unwrap();
        let pages = doc.get_pages();
        assert_eq!(pages.len(), 1, "test premise: the page did not load");
        assert!(has(&doc.get_page_content(pages[&1]), CANARY_PAGE), "test premise: the page did not decrypt");
    }

    #[test]
    fn an_encrypted_pdf_is_refused_in_every_mode() {
        for (name, bytes) in encrypted_fixtures() {
            for mode in ALL_MODES {
                match rewrite(&bytes, mode, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)) {
                    Ok(out) => panic!("{name}: {mode:?} wrote {} bytes from {}", out.data.len(), bytes.len()),
                    Err(e) => assert!(e.to_string().contains("encrypted"), "{name}: {mode:?} refused for another reason: {e}"),
                }
            }
        }
    }

    #[test]
    fn an_unencrypted_pdf_is_not_refused_as_encrypted() {
        for (name, bytes) in unencrypted_fixtures() {
            for mode in ALL_MODES {
                let out = rewrite(&bytes, mode, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI))
                    .unwrap_or_else(|e| panic!("{name}: {mode:?}: {e}"));
                let after = Document::load_mem(&out.data).unwrap();
                let pages = after.get_pages();
                assert_eq!(pages.len(), 1, "{name}: {mode:?} lost the page");
                assert!(has(&after.get_page_content(pages[&1]), b") Tj ET"), "{name}: {mode:?} lost the text");
            }
        }
    }

    #[test]
    fn a_pdf_whose_pages_do_not_all_load_is_refused_in_every_mode() {
        for (name, bytes) in unloaded_page_fixtures() {
            for mode in ALL_MODES {
                match rewrite(&bytes, mode, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)) {
                    Ok(out) => panic!("{name}: {mode:?} wrote {} bytes from {}", out.data.len(), bytes.len()),
                    Err(e) => assert!(e.to_string().contains("pages"), "{name}: {mode:?} refused for another reason: {e}"),
                }
            }
        }
    }

    /// A one-page PDF whose content stream `content` is placed where a reader
    /// draws it from: the page's /Contents, the second of two in a /Contents
    /// array, a form XObject the page paints, a Type 3 glyph the page shows,
    /// a tiling pattern the page fills with, the group of a soft mask the
    /// page's graphics state sets (with no /Subtype, which pdf.js does not
    /// ask for), an annotation's appearance, given directly or under an
    /// appearance state, or a page entry nothing here knows.
    fn drawn_in(place: &str, content: &[u8]) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let add = |doc: &mut Document, dict: lopdf::Dictionary, body: &[u8]| {
            doc.add_object(Object::Stream(lopdf::Stream::new(dict, body.to_vec())))
        };
        let form = || dictionary! { "Type" => name("XObject"), "Subtype" => name("Form"), "BBox" => rect(10, 10) };
        let page = match place {
            "page_contents" => dictionary! { "Contents" => Object::Reference(add(&mut doc, dictionary! {}, content)) },
            "page_contents_array" => {
                let first = add(&mut doc, dictionary! {}, b"q Q");
                let second = add(&mut doc, dictionary! {}, content);
                dictionary! { "Contents" => vec![Object::Reference(first), Object::Reference(second)] }
            }
            "form_xobject" => {
                let fm = add(&mut doc, form(), content);
                dictionary! {
                    "Resources" => dictionary! { "XObject" => dictionary! { "Fm0" => Object::Reference(fm) } },
                    "Contents" => Object::Reference(add(&mut doc, dictionary! {}, b"/Fm0 Do")),
                }
            }
            "type3_glyph" => {
                let glyph = add(&mut doc, dictionary! {}, content);
                let font = doc.add_object(dictionary! {
                    "Type" => name("Font"), "Subtype" => name("Type3"), "FontBBox" => rect(10, 10),
                    "FontMatrix" => vec![Object::Real(0.1), 0.into(), 0.into(), Object::Real(0.1), 0.into(), 0.into()],
                    "CharProcs" => dictionary! { "a" => Object::Reference(glyph) },
                    "Encoding" => dictionary! { "Differences" => vec![97.into(), name("a")] },
                    "FirstChar" => 97, "LastChar" => 97, "Widths" => vec![10.into()],
                });
                dictionary! {
                    "Resources" => dictionary! { "Font" => dictionary! { "F1" => Object::Reference(font) } },
                    "Contents" => Object::Reference(add(&mut doc, dictionary! {}, b"BT /F1 12 Tf (a) Tj ET")),
                }
            }
            "tiling_pattern" => {
                let pattern = add(
                    &mut doc,
                    dictionary! { "PatternType" => 1, "PaintType" => 1, "TilingType" => 1, "BBox" => rect(10, 10),
                        "XStep" => 10, "YStep" => 10, "Resources" => dictionary! {} },
                    content,
                );
                dictionary! {
                    "Resources" => dictionary! { "Pattern" => dictionary! { "P0" => Object::Reference(pattern) } },
                    "Contents" => Object::Reference(add(&mut doc, dictionary! {}, b"/Pattern cs /P0 scn 0 0 10 10 re f")),
                }
            }
            "soft_mask_group" => {
                let group = add(
                    &mut doc,
                    dictionary! { "BBox" => rect(10, 10),
                        "Group" => dictionary! { "S" => name("Transparency"), "CS" => name("DeviceGray") } },
                    content,
                );
                let state = doc.add_object(dictionary! {
                    "Type" => name("ExtGState"),
                    "SMask" => dictionary! { "S" => name("Luminosity"), "G" => Object::Reference(group) },
                });
                dictionary! {
                    "Resources" => dictionary! { "ExtGState" => dictionary! { "GS0" => Object::Reference(state) } },
                    "Contents" => Object::Reference(add(&mut doc, dictionary! {}, b"/GS0 gs 0 0 10 10 re f")),
                }
            }
            "annotation_appearance" | "annotation_appearance_state" => {
                let ap = add(&mut doc, form(), content);
                let normal = if place == "annotation_appearance" {
                    Object::Reference(ap)
                } else {
                    Object::Dictionary(dictionary! { "On" => Object::Reference(ap) })
                };
                let annot = doc.add_object(dictionary! {
                    "Type" => name("Annot"), "Subtype" => name("Square"), "Rect" => rect(10, 10),
                    "AS" => name("On"), "AP" => dictionary! { "N" => normal },
                });
                dictionary! { "Annots" => vec![Object::Reference(annot)] }
            }
            "unknown_key" => dictionary! {
                "Contents" => Object::Reference(add(&mut doc, dictionary! {}, PLAIN_CONTENT)),
                "SQUINTPrivate" => Object::Reference(add(&mut doc, dictionary! {}, content)),
            },
            other => panic!("no such place: {other}"),
        };
        one_page(&mut doc, page, dictionary! { "MediaBox" => rect(612, 792) });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    /// An inline image: `BI`, the dictionary entries given, `ID`, the data,
    /// and `EI`, between a save and a restore.
    fn inline_image(entries: &str, data: &[u8]) -> Vec<u8> {
        [format!("q 10 0 0 10 0 0 cm\nBI /W 1 /H 1 /BPC 8 /CS /RGB {entries}\nID ").as_bytes(), data, b"\nEI\nQ\n"].concat()
    }

    fn hex_data(bytes: &[u8]) -> Vec<u8> {
        [bytes.iter().map(|b| format!("{b:02X}")).collect::<String>().as_bytes(), b">"].concat()
    }

    /// Every place `drawn_in` puts a content stream.
    const PLACES: [&str; 9] = [
        "page_contents", "page_contents_array", "form_xobject", "type3_glyph", "tiling_pattern", "soft_mask_group",
        "annotation_appearance", "annotation_appearance_state", "unknown_key",
    ];

    /// Small 1-bit inline masks, unfiltered and under CCITT, the way
    /// scanning and office software draw glyphs and rules: data a mask
    /// cannot hide metadata in.
    fn inline_masks() -> Vec<u8> {
        let mut state = 0x2545_F491u32;
        let mut noise = || {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        };
        let mut out = Vec::new();
        for n in 0..90 {
            let (filter, data): (&str, Vec<u8>) = match n % 3 {
                0 => ("", (0..12).map(|_| noise()).collect()),
                1 => ("/F /CCF /DP << /K -1 /Columns 16 /BlackIs1 true >> ", vec![0x26, 0xA0, 0x01, 0x00, 0x10, 0x01]),
                _ => ("/D [1 0] ", (0..12).map(|_| noise()).collect()),
            };
            out.extend(format!("q 16 0 0 6 {} {} cm\nBI /IM true /W 16 /H 6 /BPC 1 {filter}ID ", n * 3, n * 7).as_bytes());
            out.extend(data);
            out.extend(b"\nEI Q\n");
        }
        out
    }

    /// Content streams, and whether Strip must refuse the document that
    /// draws them.
    fn inline_image_fixtures() -> Vec<(&'static str, Vec<u8>, bool)> {
        let dct = inline_image("/F /DCT", &jpeg_with_exif());
        let flate = [0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01];
        // Image data holding the bytes "EI" between white space, followed by
        // bytes that are not content, then the image's real end.
        let tricky_raw = b"BI /W 8 /H 1 /BPC 8 /CS /G\nID \nEI\n)Z(Z\nEI\n".to_vec();
        // pdf.js splits a run of letters where a known operator ends, so
        // `cmBI` is `cm` and then `BI`, and reads `1BI` as `1` and `BI`.
        let glued_to = |before: &str| {
            let at = has_at(&dct, b"\nBI ").expect("the inline image starts with BI");
            [&dct[..at], before.as_bytes(), &dct[at + 1..]].concat()
        };
        vec![
            ("dct_abbreviated", dct.clone(), true),
            ("dct_full_name", inline_image("/Filter /DCTDecode", &jpeg_with_exif()), true),
            ("dct_under_ascii_hex", inline_image("/F [/AHx /DCT]", &hex_data(&jpeg_with_exif())), true),
            ("dct_under_ascii_hex_full_names", inline_image("/Filter [/ASCIIHexDecode /DCTDecode]", &hex_data(&jpeg_with_exif())), true),
            ("jpx", inline_image("/F /JPXDecode", b"\x00\x00\x00\x0cjP  \r\n\x87\nGPS"), true),
            ("jpx_abbreviated_which_is_no_abbreviation", inline_image("/F /JPX", b"\x00\x00\x00\x0cjP  \r\n\x87\nGPS"), true),
            ("jbig2", inline_image("/F /JBIG2Decode", b"SQUINT-CANARY-GPS"), true),
            ("unknown_filter", inline_image("/F /NoSuchDecode", b"SQUINT-CANARY-GPS"), true),
            ("unknown_short_filter", inline_image("/F /Foo", b"SQUINT-CANARY-GPS"), true),
            ("filter_by_reference", inline_image("/Filter 5 0 R", &jpeg_with_exif()), true),
            ("filter_array_holding_a_reference", inline_image("/F [/AHx 5 0 R]", &hex_data(&jpeg_with_exif())), true),
            ("filter_a_number", inline_image("/F 5", &jpeg_with_exif()), true),
            ("filter_key_escaped", inline_image("/#46 /DCT", &jpeg_with_exif()), true),
            ("filter_name_escaped", inline_image("/F /DC#54", &jpeg_with_exif()), true),
            ("dct_named_twice", inline_image("/F /Fl /Filter /DCT", &jpeg_with_exif()), true),
            ("dct_after_decode_parameters", inline_image("/DP << /K -1 /Columns 1 /X [1 (a\\)b) <41>] >> /F /DCT", &jpeg_with_exif()), true),
            ("dct_after_an_indexed_colour_space", inline_image("/CS [/I /RGB 1 (ab)] /D [0 1] /F /DCT", &jpeg_with_exif()), true),
            ("dct_with_a_slash_right_after_bi", [b"q BI/W 1/H 1/F/DCT ID ".as_slice(), &jpeg_with_exif(), b"\nEI Q"].concat(), true),
            ("dct_after_a_comment_after_bi", [b"q BI %c\n/W 1 /H 1 /F /DCT ID ".as_slice(), &jpeg_with_exif(), b"\nEI Q"].concat(), true),
            ("dct_inside_the_data_of_an_unfiltered_picture",
                inline_image("", &[b"BI /W 8 /H 8 /F /DCT ID ".as_slice(), &jpeg_with_exif(), b"\nEI "].concat()), true),
            ("dct_after_data_holding_ei", [&tricky_raw[..], &dct].concat(), true),
            ("data_holding_bi", b"BI /W 12 /H 1 /BPC 8 /CS /G ID BI /F/DCT ID\nEI\n".to_vec(), true),
            ("operator_glued_to_bi", glued_to(""), true),
            ("operator_glued_to_bi_with_dct", [b"q 8 0 0 8 0 0 cmBI /W 8 /H 8 /F /DCT ID ".as_slice(), &jpeg_with_exif(), b"\nEI Q\n"].concat(), true),
            ("number_glued_to_bi", glued_to(" 1"), true),
            ("dct_after_a_stray_brace", dct_after(b"} "), true),
            ("dct_after_a_bad_hex_string", dct_after(b"<zz> Tj "), true),
            ("dct_after_an_array_holding_a_command", dct_after(b"[x] TJ "), true),
            ("bi_and_ei_in_strings", b"BT /F1 12 Tf (BI /F /DCT ID x EI) Tj [(BI) 10 (EI)] TJ <4249> Tj ET % BI /F /DCT ID\n".to_vec(), true),
            ("dct_after_a_comment_longer_than_any_inline_dictionary",
                inline_image(&format!("%{}\n/F /DCT", "x".repeat(INLINE_DICTIONARY_LIMIT)), &jpeg_with_exif()), true),
            ("dct_after_an_array_longer_than_any_inline_dictionary",
                inline_image(&format!("/D [{}] /F /DCT", "0 1 ".repeat(INLINE_DICTIONARY_LIMIT / 4)), &jpeg_with_exif()), true),
            ("dct_after_a_hex_string_holding_other_bytes", inline_image("/X <zz> /F /DCT", &jpeg_with_exif()), true),
            ("flate", inline_image("/F /Fl", &flate), false),
            ("flate_full_name", inline_image("/Filter /FlateDecode", &flate), false),
            ("flate_name_escaped", inline_image("/Filter /Fl#61teDecode", &flate), false),
            ("ascii_hex", inline_image("/F /AHx", b"FF00FF>"), false),
            ("ascii_hex_then_flate", inline_image("/F [/AHx /Fl]", &hex_data(&flate)), false),
            ("ascii85_then_flate", inline_image("/F [/A85 /Fl] /DP [null null]", b"GapM<~>"), false),
            ("run_length", inline_image("/F /RL", b"\x02abc\x80"), false),
            ("lzw", inline_image("/F /LZW /DP << /EarlyChange 1 >>", b"\x80\x0b\x60\x50\x22\x0c\x0c\x85\x01"), false),
            ("ccitt", inline_image("/F /CCF /DP << /K -1 /Columns 1 >>", b"\x00\x10\x20"), false),
            ("empty_filter_array", inline_image("/F []", b"\x01\x02\x03"), false),
            ("flate_after_an_indexed_cmyk_palette_in_hex",
                [format!("q BI /W 1 /H 1 /BPC 8 /CS [/I /CMYK 255 <{}>] /F /Fl ID ", "C0".repeat(1024)).as_bytes(), &flate, b"\nEI Q"].concat(), false),
            ("flate_after_a_hex_string_holding_other_bytes", inline_image("/X <zz> /F /Fl", &flate), false),
            ("unfiltered", inline_image("", b"\x01\x02\x03"), false),
            ("true_mask", b"q 8 0 0 2 0 0 cm BI /IM true /W 8 /H 2 /D [1 0] ID \xff\x00\nEI Q".to_vec(), false),
            ("many_small_inline_masks", inline_masks(), false),
            ("unfiltered_data_holding_an_inline_header", inline_image("", b"BI /W 8 /H 8 ID "), false),
            ("unfiltered_data_holding_a_dct_header_that_does_not_read_to_id", inline_image("", b"BI /F /DCT 7 ID "), false),
            ("unfiltered_data_holding_a_dct_header_without_id", inline_image("", b"BI /F /DCT /W 8"), false),
            ("no_end_of_image", b"q BI /W 1 /H 1 /BPC 8 /CS /G ID x Q".to_vec(), false),
            ("data_holding_ei", tricky_raw, false),
            ("inline_header_naming_no_filter_in_a_string", b"BT (BI /W 8 /H 8 ID x EI) Tj ET".to_vec(), false),
            ("bi_and_a_slash_in_running_text", b"BI /W and BI ID".to_vec(), false),
            ("bi_as_a_name", b"/BI BMC EMC q Q".to_vec(), false),
            ("no_inline_image", PLAIN_CONTENT.to_vec(), false),
        ]
    }

    /// Strip refuses a picture drawn inline under a filter that can carry
    /// metadata inside its data (JPEG, JPEG 2000, JBIG2, or one not known),
    /// in every place a stream is drawn from, wherever its `BI` stands: in
    /// another inline picture's data, glued to an operator, after syntax a
    /// reader passes over, or in a string. A picture of bare samples, under
    /// no filter or only filters that pack samples, holds nothing else, and
    /// does not refuse the document.
    #[test]
    fn strip_refuses_inline_pictures_it_cannot_look_inside() {
        let mut wrong = Vec::new();
        for (name, content, refused) in inline_image_fixtures() {
            for place in PLACES {
                let bytes = drawn_in(place, &content);
                match (rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None), refused) {
                    (Ok(_), true) => wrong.push(format!("{name} in {place}: Strip reported success")),
                    (Err(e), false) => wrong.push(format!("{name} in {place}: refused: {e}")),
                    (Err(e), true) if !e.to_string().contains("inline") => {
                        wrong.push(format!("{name} in {place}: refused for another reason: {e}"))
                    }
                    _ => {}
                }
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// The refusal says what was found, in the words the other refusals use.
    #[test]
    fn an_inline_picture_is_named_in_the_refusal() {
        let bytes = drawn_in("page_contents", &inline_image("/F /DCT", &jpeg_with_exif()));
        let refusal = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).err().expect("Strip reported success").to_string();
        assert!(
            refusal.contains(
                "a page of this PDF draws a picture inline stored as JPEG, JPEG 2000, JBIG2 or a format squint does not know, which squint cannot look inside, so its metadata cannot be shown to be removed"
            ),
            "{refusal}"
        );
    }

    /// An appearance stream is a form XObject, but readers draw one whose
    /// dictionary does not say so as well, so it is found through the /AP
    /// that names it rather than by its /Subtype.
    #[test]
    fn an_appearance_stream_without_a_subtype_is_still_read() {
        let mut doc = Document::with_version("1.5");
        let ap = doc.add_object(Object::Stream(lopdf::Stream::new(
            dictionary! { "BBox" => rect(10, 10) },
            inline_image("/F /DCT", &jpeg_with_exif()),
        )));
        let annot = doc.add_object(dictionary! {
            "Type" => name("Annot"), "Subtype" => name("Square"), "Rect" => rect(10, 10),
            "AP" => dictionary! { "N" => Object::Reference(ap) },
        });
        one_page(&mut doc, dictionary! { "Annots" => vec![Object::Reference(annot)] }, dictionary! { "MediaBox" => rect(612, 792) });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        match rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None) {
            Ok(_) => panic!("Strip reported success"),
            Err(e) => assert!(e.to_string().contains("inline"), "refused for another reason: {e}"),
        }
    }

    /// A page whose /Contents is an array is drawn as its streams joined by
    /// a newline (ISO 32000-1 7.8.2), so a `BI` that ends one stream and the
    /// dictionary that starts the next are one inline picture.
    #[test]
    fn strip_reads_an_inline_picture_split_across_a_pages_content_streams() {
        let flate = vec![0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01];
        for (filter, data, refused) in [("/F /DCT", jpeg_with_exif(), true), ("/F /Fl", flate, false)] {
            let mut doc = Document::with_version("1.5");
            let first = doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! {}, b"q 8 0 0 8 0 0 cm BI".to_vec())));
            let rest = [format!("/W 8 /H 8 /BPC 8 /CS /G {filter} ID ").as_bytes(), &data, b"\nEI Q"].concat();
            let second = doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! {}, rest)));
            let page = dictionary! { "Contents" => vec![Object::Reference(first), Object::Reference(second)] };
            one_page(&mut doc, page, dictionary! { "MediaBox" => rect(612, 792) });
            let mut bytes = Vec::new();
            doc.save_to(&mut bytes).unwrap();
            match (rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None), refused) {
                (Ok(_), true) => panic!("{filter}: Strip reported success"),
                (Err(e), false) => panic!("{filter}: refused: {e}"),
                (Err(e), true) => assert!(e.to_string().contains("a page of this PDF draws a picture inline"), "{filter}: {e}"),
                (Ok(_), false) => {}
            }
        }
    }

    /// A stream where every `BI` starts a dictionary that is read far, here
    /// a string holding the strings of the `BI`s after it, before it fails
    /// short of the window would cost the window's length for each `BI`, and
    /// such a stream compresses to almost nothing. Reading stops once the
    /// bytes read for all its dictionaries pass a budget, and Strip refuses
    /// the stream as unreadable.
    #[test]
    fn reading_a_streams_inline_dictionaries_stops_at_a_budget() {
        let data = ["BI/a(".repeat(2000), ")".repeat(2000)].concat().repeat(16).into_bytes();
        let budget = 4 * data.len();
        let (found, examined) = inline_search(&data, budget);
        assert_eq!(found, None, "{examined} bytes read for a budget of {budget}");
        assert!(examined <= budget, "{examined} bytes read for a budget of {budget}");
        let refusal = rewrite(&drawn_in("page_contents", &data), Mode::Strip, 0.0, 0.0, 0, None).err().expect("Strip reported success");
        assert!(refusal.to_string().contains("could not be read to its end"), "{refusal}");
    }

    /// Only Strip claims the metadata is gone; the other modes leave inline
    /// images as they found them, as before.
    #[test]
    fn inline_pictures_do_not_refuse_the_other_modes() {
        for (name, content, _) in inline_image_fixtures() {
            for place in PLACES {
                let bytes = drawn_in(place, &content);
                for mode in [Mode::Fast, Mode::Quality] {
                    rewrite(&bytes, mode, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{name} in {place}: {mode:?}: {e}"));
                }
            }
        }
    }


    /// `data` under the PNG Up predictor in rows of `columns` bytes, the last
    /// row padded with spaces.
    fn png_up(data: &[u8], columns: usize) -> Vec<u8> {
        let mut padded = data.to_vec();
        padded.resize(data.len().div_ceil(columns) * columns, b' ');
        let mut out = Vec::new();
        let mut previous = vec![0u8; columns];
        for row in padded.chunks(columns) {
            out.push(2);
            out.extend(row.iter().zip(&previous).map(|(c, p)| c.wrapping_sub(*p)));
            previous = row.to_vec();
        }
        out
    }

    /// A one-page PDF whose page content is one stream: the entries `entries`
    /// returns, given the document to add objects to, over the bytes `stored`.
    fn page_content_pdf(entries: impl FnOnce(&mut Document) -> lopdf::Dictionary, stored: &[u8]) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let dict = entries(&mut doc);
        let contents = doc.add_object(Object::Stream(lopdf::Stream::new(dict, stored.to_vec())));
        one_page(&mut doc, dictionary! { "Contents" => Object::Reference(contents) }, dictionary! { "MediaBox" => rect(612, 792) });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    /// A one-page PDF that draws `content` through a form XObject whose
    /// /Subtype, or a tiling pattern whose /PatternType, is given by
    /// reference.
    fn drawn_through_reference(kind: &str, content: &[u8]) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let page_content = |doc: &mut Document, body: &[u8]| {
            Object::Reference(doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! {}, body.to_vec()))))
        };
        let page = if kind == "form" {
            let subtype = doc.add_object(name("Form"));
            let form = doc.add_object(Object::Stream(lopdf::Stream::new(
                dictionary! { "Type" => name("XObject"), "Subtype" => Object::Reference(subtype), "BBox" => rect(10, 10) },
                content.to_vec(),
            )));
            dictionary! {
                "Resources" => dictionary! { "XObject" => dictionary! { "Fm0" => Object::Reference(form) } },
                "Contents" => page_content(&mut doc, b"/Fm0 Do"),
            }
        } else {
            let tiling = doc.add_object(Object::Integer(1));
            let pattern = doc.add_object(Object::Stream(lopdf::Stream::new(
                dictionary! { "PatternType" => Object::Reference(tiling), "PaintType" => 1, "TilingType" => 1,
                    "BBox" => rect(10, 10), "XStep" => 10, "YStep" => 10, "Resources" => dictionary! {} },
                content.to_vec(),
            )));
            dictionary! {
                "Resources" => dictionary! { "Pattern" => dictionary! { "P0" => Object::Reference(pattern) } },
                "Contents" => page_content(&mut doc, b"/Pattern cs /P0 scn 0 0 10 10 re f"),
            }
        };
        one_page(&mut doc, page, dictionary! { "MediaBox" => rect(612, 792) });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    /// Content streams that draw an inline picture only when their filters
    /// and parameters are read the way pdf.js and MuPDF read them (references
    /// followed, /DP and /F honoured), with the bytes stored for the stream
    /// that holds the picture, and whether Strip must refuse the document.
    fn content_stream_fixtures() -> Vec<(&'static str, Vec<u8>, Vec<u8>, bool)> {
        let dct = inline_image("/F /DCT", &jpeg_with_exif());
        let plain = PLAIN_CONTENT.to_vec();
        let hex = |data: &[u8]| hex_data(data);
        let predicted = |data: &[u8]| zlib_stored(&png_up(&[&[b' '; 16][..], data].concat(), 16));
        let mut fixtures = Vec::new();
        let mut content = |name: &'static str, entries: fn(&mut Document) -> lopdf::Dictionary, stored: Vec<u8>, refused: bool| {
            fixtures.push((name, page_content_pdf(entries, &stored), stored, refused));
        };
        content("filter_name_by_reference", |d| dictionary! { "Filter" => Object::Reference(d.add_object(name("ASCIIHexDecode"))) }, hex(&dct), true);
        content("filter_array_holding_a_reference",
            |d| dictionary! { "Filter" => vec![Object::Reference(d.add_object(name("ASCIIHexDecode")))] }, hex(&dct), true);
        content("filter_array_by_reference",
            |d| dictionary! { "Filter" => Object::Reference(d.add_object(Object::Array(vec![name("ASCIIHexDecode")]))) }, hex(&dct), true);
        content("abbreviated_decode_parameters", |_| dictionary! { "Filter" => name("FlateDecode"), "DP" => dictionary! { "Predictor" => 12, "Columns" => 16 } },
            predicted(&dct), true);
        content("decode_parameters_by_reference",
            |d| dictionary! { "Filter" => name("FlateDecode"), "DecodeParms" => Object::Reference(d.add_object(dictionary! { "Predictor" => 12, "Columns" => 16 })) },
            predicted(&dct), true);
        content("abbreviated_filter", |_| dictionary! { "F" => name("ASCIIHexDecode") }, hex(&dct), true);
        content("empty_filter_array", |_| dictionary! { "Filter" => Object::Array(vec![]) }, dct.clone(), true);
        content("unsupported_predictor", |_| dictionary! { "Filter" => name("FlateDecode"), "DecodeParms" => dictionary! { "Predictor" => 5 } },
            zlib_stored(&plain), true);
        content("unknown_filter", |_| dictionary! { "Filter" => name("NoSuchDecode") }, plain.clone(), true);
        // pdf.js ignores parameters whose shape does not match the filters,
        // lopdf applies them, and a real predictor is read differently again.
        content("parameter_array_for_one_filter", |_| dictionary! { "Filter" => name("FlateDecode"), "DecodeParms" => vec![dictionary! {}.into()] },
            zlib_stored(&plain), true);
        content("one_parameter_dictionary_for_a_filter_array",
            |_| dictionary! { "Filter" => vec![name("FlateDecode")], "DecodeParms" => dictionary! {} }, zlib_stored(&plain), true);
        content("real_predictor", |_| dictionary! { "Filter" => name("FlateDecode"), "DecodeParms" => dictionary! { "Predictor" => Object::Real(12.0), "Columns" => 16 } },
            predicted(&plain), true);
        content("flate_named_by_reference", |d| dictionary! { "Filter" => Object::Reference(d.add_object(name("FlateDecode"))) },
            zlib_stored(&plain), false);
        content("filter_null", |_| dictionary! { "Filter" => Object::Null }, plain.clone(), false);
        content("decode_parameters_by_reference_over_plain_content",
            |d| dictionary! { "Filter" => name("FlateDecode"), "DecodeParms" => Object::Reference(d.add_object(dictionary! { "Predictor" => 12, "Columns" => 16 })) },
            predicted(&plain), false);
        content("decode_parameters_with_values_by_reference",
            |d| dictionary! { "Filter" => name("FlateDecode"), "DecodeParms" => dictionary! { "Predictor" => Object::Reference(d.add_object(12)), "Columns" => 16 } },
            predicted(&plain), false);
        // Each filter's data must run to the end its filter marks, every
        // byte before it one the filter reads. lopdf hands back what came
        // before a bad byte or code as if it were all, where pdf.js reads on.
        content("ascii85_with_a_byte_outside_its_alphabet", |_| dictionary! { "Filter" => name("ASCII85Decode") },
            [ascii85(b"q Q "), b"v".to_vec(), ascii85(&dct), b"~>".to_vec()].concat(), true);
        content("ascii85_without_its_end", |_| dictionary! { "Filter" => name("ASCII85Decode") }, ascii85(&plain), true);
        content("ascii85_whole", |_| dictionary! { "Filter" => name("ASCII85Decode") },
            [ascii85(&plain[..8]), b" \r\n".to_vec(), ascii85(&plain[8..]), b"~>".to_vec()].concat(), false);
        content("lzw_with_an_invalid_code", |_| dictionary! { "Filter" => name("LZWDecode") },
            lzw_codes(&[&[256][..], &literal_codes(b"q Q\n"), &[400], &literal_codes(&dct), &[257]].concat()), true);
        // pdf.js and MuPDF stop at the end of the data where a code would
        // start, so that ends it when the bits left are padding.
        content("lzw_cut_after_its_last_code", |_| dictionary! { "Filter" => name("LZWDecode") },
            lzw_codes(&[&[256][..], &literal_codes(&plain)].concat()), false);
        content("lzw_cut_in_bits_that_are_not_padding", |_| dictionary! { "Filter" => name("LZWDecode") }, {
            let mut stored = lzw_codes(&[&[256][..], &literal_codes(&plain)].concat());
            *stored.last_mut().unwrap() |= 1;
            stored
        }, true);
        content("lzw_whole", |_| dictionary! { "Filter" => name("LZWDecode") },
            lzw_codes(&[&[256][..], &literal_codes(&plain), &[257]].concat()), false);
        content("flate_with_a_wrong_checksum", |_| dictionary! { "Filter" => name("FlateDecode") }, {
            let mut stored = zlib_stored(&plain);
            *stored.last_mut().unwrap() ^= 1;
            stored
        }, true);
        content("flate_cut_after_a_block_that_is_not_the_last", |_| dictionary! { "Filter" => name("FlateDecode") }, {
            let mut stored = zlib_stored(&plain);
            stored[2] = 0;
            stored.truncate(stored.len() - 4);
            stored
        }, true);
        content("flate_with_data_after_it", |_| dictionary! { "Filter" => name("FlateDecode") },
            [zlib_stored(&plain), b"x".to_vec()].concat(), true);
        content("flate_with_white_space_after_it", |_| dictionary! { "Filter" => name("FlateDecode") },
            [zlib_stored(&plain), b"\r\n".to_vec()].concat(), false);
        content("flate_whose_checksum_ends_in_white_space", |_| dictionary! { "Filter" => name("FlateDecode") },
            [zlib_stored(&checksum_ending_in_white_space()), b"\n".to_vec()].concat(), false);
        // pdf.js switches code width at the table size plus /EarlyChange as
        // given, so any value but 0 or 1 is read differently from here.
        content("lzw_early_change_2", |_| dictionary! { "Filter" => name("LZWDecode"), "DecodeParms" => dictionary! { "EarlyChange" => 2 } },
            lzw_codes(&[&[256][..], &literal_codes(&plain), &[257]].concat()), true);
        content("lzw_early_change_minus_1", |_| dictionary! { "Filter" => name("LZWDecode"), "DecodeParms" => dictionary! { "EarlyChange" => -1 } },
            lzw_codes(&[&[256][..], &literal_codes(&plain), &[257]].concat()), true);
        content("lzw_early_change_0", |_| dictionary! { "Filter" => name("LZWDecode"), "DecodeParms" => dictionary! { "EarlyChange" => 0 } },
            lzw_codes(&[&[256][..], &literal_codes(&plain), &[257]].concat()), false);
        content("lzw_with_data_after_its_end", |_| dictionary! { "Filter" => name("LZWDecode") },
            [lzw_codes(&[&[256][..], &literal_codes(&plain), &[257]].concat()), b"x".to_vec()].concat(), true);
        content("lzw_with_white_space_after_its_end", |_| dictionary! { "Filter" => name("LZWDecode") },
            [lzw_codes(&[&[256][..], &literal_codes(&plain), &[257]].concat()), b"\0\r\n".to_vec()].concat(), false);
        // NUL is white space in PDF (ISO 32000-1 Table 1); a second zlib
        // member is not.
        content("flate_with_nul_after_it", |_| dictionary! { "Filter" => name("FlateDecode") },
            [zlib_stored(&plain), b"\0\0".to_vec()].concat(), false);
        content("flate_with_a_second_member_after_it", |_| dictionary! { "Filter" => name("FlateDecode") },
            [zlib_stored(&plain), zlib_stored(b" ")].concat(), true);
        content("run_length_without_its_end", |_| dictionary! { "Filter" => name("RunLengthDecode") },
            run_length(&plain)[..plain.len() + 1].to_vec(), true);
        content("run_length_with_a_run_cut_short", |_| dictionary! { "Filter" => name("RunLengthDecode") },
            [&[40u8][..], &plain[..8], &[128]].concat(), true);
        content("run_length_whole", |_| dictionary! { "Filter" => name("RunLengthDecode") }, run_length(&plain), false);
        content("ascii_hex_without_its_end", |_| dictionary! { "Filter" => name("ASCIIHexDecode") },
            hex(&plain)[..plain.len() * 2].to_vec(), true);
        content("ascii_hex_holding_a_byte_that_is_not_a_digit", |_| dictionary! { "Filter" => name("ASCIIHexDecode") },
            [&hex(&plain)[..8], b"\x00", &hex(&plain)[8..]].concat(), true);
        content("sixteen_filters", |_| dictionary! { "Filter" => vec![name("ASCIIHexDecode"); 16] },
            (0..16).fold(plain.clone(), |inner, _| hex(&inner)), false);
        content("seventeen_filters", |_| dictionary! { "Filter" => vec![name("ASCIIHexDecode"); 17] },
            (0..17).fold(plain.clone(), |inner, _| hex(&inner)), true);
        fixtures.push(("form_subtype_by_reference", drawn_through_reference("form", &dct), dct.clone(), true));
        fixtures.push(("pattern_type_by_reference", drawn_through_reference("pattern", &dct), dct.clone(), true));
        fixtures.push(("form_subtype_by_reference_over_plain_content", drawn_through_reference("form", &plain), plain.clone(), false));
        fixtures
    }

    /// Content that draws a rectangle and nothing inline.
    const PLAIN_CONTENT: &[u8] = b"q 1 0 0 1 0 0 cm 0 0 10 10 re f Q";

    /// `data` in base-85 (ISO 32000-1 7.4.3), a final partial group written
    /// short, with no end marker.
    fn ascii85(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for group in data.chunks(4) {
            let mut word = [0u8; 4];
            word[..group.len()].copy_from_slice(group);
            let mut value = u32::from_be_bytes(word);
            let mut digits = [0u8; 5];
            for digit in digits.iter_mut().rev() {
                *digit = (value % 85) as u8 + b'!';
                value /= 85;
            }
            out.extend_from_slice(&digits[..group.len() + 1]);
        }
        out
    }

    /// Each byte as the LZW code that stands for it.
    fn literal_codes(data: &[u8]) -> Vec<u16> {
        data.iter().map(|b| u16::from(*b)).collect()
    }

    /// LZW codes packed nine bits each, most significant first, which holds
    /// while the table stays under 511 entries.
    fn lzw_codes(codes: &[u16]) -> Vec<u8> {
        let (mut acc, mut bits, mut out) = (0u32, 0, Vec::new());
        for code in codes {
            acc = (acc << 9) | u32::from(*code);
            bits += 9;
            while bits >= 8 {
                out.push((acc >> (bits - 8)) as u8);
                bits -= 8;
            }
            acc &= (1 << bits) - 1;
        }
        if bits > 0 {
            out.push((acc << (8 - bits)) as u8);
        }
        out
    }

    /// `data` as RunLength literal runs, then the end-of-data byte.
    fn run_length(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for run in data.chunks(128) {
            out.push((run.len() - 1) as u8);
            out.extend_from_slice(run);
        }
        out.push(128);
        out
    }

    /// Plain content, padded with spaces and a one-letter comment until the
    /// last byte of its Adler-32 checksum is itself white space.
    fn checksum_ending_in_white_space() -> Vec<u8> {
        (0..64)
            .flat_map(|n| (b'a'..=b'z').map(move |letter| [PLAIN_CONTENT, &vec![b' '; n], &[b'%', letter]].concat()))
            .find(|content| zlib_stored(content).last().is_some_and(u8::is_ascii_whitespace))
            .expect("a padding ends the checksum in white space")
    }

    /// What an LZW encoder writes decodes to what it was given, through
    /// table references, every code width and the clear codes a full table
    /// brings, with /EarlyChange 1 and 0.
    #[test]
    fn lzw_reads_what_an_encoder_writes() {
        let mut state = 0x2545_F491u32;
        let data: Vec<u8> = (0..200_000).map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            b"q Q cm re f BT ET Tj "[(state >> 24) as usize % 21]
        }).collect();
        for (early, mut encoder) in [
            (1, weezl::encode::Encoder::with_tiff_size_switch(weezl::BitOrder::Msb, 8)),
            (0, weezl::encode::Encoder::new(weezl::BitOrder::Msb, 8)),
        ] {
            let stored = encoder.encode(&data).unwrap();
            assert_eq!(lzw_whole(&stored, early, MAX_DECODED).as_deref(), Some(&data[..]), "EarlyChange {early}");
            assert!(lzw_whole(&stored, 1 - early, MAX_DECODED).as_deref() != Some(&data[..]), "read with the other EarlyChange");
        }
    }

    /// Decoding a stream through several filters is held to one size limit
    /// for all of them together, not one for each.
    #[test]
    fn one_size_limit_covers_every_filter_of_a_stream() {
        let data = vec![b'q'; 100];
        let stream = lopdf::Stream::new(
            dictionary! { "Filter" => vec![name("ASCIIHexDecode"), name("ASCIIHexDecode")] },
            hex_data(&hex_data(&data)),
        );
        let doc = Document::with_version("1.5");
        // 201 bytes from the first filter, then 100 from the second.
        assert_eq!(decoded_within(&doc, &stream, 301).as_deref(), Some(&data[..]));
        assert_eq!(decoded_within(&doc, &stream, 300), None, "301 bytes decoded within a limit of 300");
    }

    /// A content stream's filters and their parameters were read with lopdf's
    /// own decoder, which takes /Filter only as a name or an array of names
    /// and reads /DecodeParms alone, and forms and patterns were found by a
    /// /Subtype or /PatternType written directly. A referenced filter, the
    /// /DP and /F that pdf.js and MuPDF read, a referenced /DecodeParms, or a
    /// form typed by reference left an inline JPEG unseen, and Strip reported
    /// success with its EXIF in the file.
    #[test]
    fn strip_reads_content_streams_the_way_viewers_do() {
        let mut wrong = Vec::new();
        for (name, bytes, stored, refused) in content_stream_fixtures() {
            // A filter named under /F or /DP refuses the document before any
            // stream is read (`refuse_abbreviated_filters`).
            let reason = if name.starts_with("abbreviated_") { "names its filter with an abbreviated key" } else { "inline" };
            match (rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None), refused) {
                (Ok(out), true) => wrong.push(format!(
                    "{name}: Strip reported success; the stream drawing the JPEG came out unchanged: {}",
                    has(&out.data, &stored)
                )),
                (Err(e), false) => wrong.push(format!("{name}: refused: {e}")),
                (Err(e), true) if !e.to_string().contains(reason) => wrong.push(format!("{name}: refused for another reason: {e}")),
                _ => {}
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// A square JPEG of noise with `components` channels (1, 3 or 4) at
    /// quality 100, far larger than what Fast writes for the same pixels.
    /// It carries no JFIF segment, which every mode removes as metadata, so
    /// a picture no mode re-encodes comes out byte for byte.
    fn noise_jpeg(components: usize, side: usize) -> Vec<u8> {
        let jpeg = noise_jpeg_as_written(components, side);
        if jpeg[2..4] != [0xFF, 0xE0] {
            return jpeg;
        }
        let end = 4 + usize::from(u16::from_be_bytes([jpeg[4], jpeg[5]]));
        [&jpeg[..2], &jpeg[end..]].concat()
    }

    fn noise_jpeg_as_written(components: usize, side: usize) -> Vec<u8> {
        let space = match components {
            1 => mozjpeg::ColorSpace::JCS_GRAYSCALE,
            3 => mozjpeg::ColorSpace::JCS_RGB,
            _ => mozjpeg::ColorSpace::JCS_CMYK,
        };
        let mut state = 0x2545_F491u32;
        let samples: Vec<u8> = (0..side * side * components)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state >> 24) as u8
            })
            .collect();
        let mut comp = mozjpeg::Compress::new(space);
        comp.set_size(side, side);
        comp.set_quality(100.0);
        let mut started = comp.start_compress(Vec::new()).unwrap();
        started.write_scanlines(&samples).unwrap();
        started.finish().unwrap()
    }

    /// A one-page PDF, its longest side `page_pt` points, drawing one
    /// picture of `side` pixels square, 8 bits per component, stored as
    /// `content` with the entries `entries` returns; and the picture's id.
    fn pdf_with_picture(
        side: i64,
        page_pt: i64,
        entries: impl FnOnce(&mut Document) -> lopdf::Dictionary,
        content: Vec<u8>,
    ) -> (Vec<u8>, ObjectId) {
        let mut doc = Document::with_version("1.5");
        let mut dict = dictionary! {
            "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => side, "Height" => side, "BitsPerComponent" => 8,
        };
        for (key, value) in entries(&mut doc).iter() {
            dict.set(key.clone(), value.clone());
        }
        let picture = doc.add_object(Object::Stream(lopdf::Stream::new(dict, content)));
        one_page(
            &mut doc,
            dictionary! { "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => Object::Reference(picture) } } },
            dictionary! { "MediaBox" => rect(page_pt, page_pt) },
        );
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        (bytes, picture)
    }

    fn stream_in(bytes: &[u8], id: ObjectId) -> lopdf::Stream {
        Document::load_mem(bytes).unwrap().get_object(id).unwrap().as_stream().unwrap().clone()
    }

    fn icc(doc: &mut Document, components: i64) -> Object {
        let profile = doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! { "N" => components }, vec![])));
        Object::Array(vec![name("ICCBased"), Object::Reference(profile)])
    }

    /// Pictures whose samples Fast and Quality cannot re-encode without
    /// changing what is drawn: the colour space is not one the re-encode
    /// keeps (CMYK, calibrated, through a four-channel profile), or the
    /// dictionary says something about the samples that a lossy re-encode
    /// into three channels would make untrue (/Decode, a colour-key /Mask,
    /// /SMaskInData, /DecodeParms on a JPEG), or carries an abbreviation that
    /// pdf.js reads before the full key.
    fn untouchable_picture_fixtures() -> Vec<(&'static str, Vec<u8>, ObjectId)> {
        let flat = |components: usize| vec![0x80u8; 128 * 128 * components];
        let mut fixtures = Vec::new();
        let mut jpeg = |name: &'static str, components: usize, entries: fn(&mut Document) -> lopdf::Dictionary| {
            let (bytes, id) = pdf_with_picture(128, 612, |d| {
                let mut dict = entries(d);
                dict.set("Filter", self::name("DCTDecode"));
                dict
            }, noise_jpeg(components, 128));
            fixtures.push((name, bytes, id));
        };
        jpeg("cmyk", 4, |_| dictionary! { "ColorSpace" => name("DeviceCMYK") });
        jpeg("cmyk_inverted", 4, |_| dictionary! { "ColorSpace" => name("DeviceCMYK"), "Decode" => vec![1.into(), 0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into(), 0.into()] });
        jpeg("cmyk_through_a_profile", 4, |d| dictionary! { "ColorSpace" => icc(d, 4) });
        jpeg("cmyk_by_reference", 4, |d| dictionary! { "ColorSpace" => Object::Reference(d.add_object(name("DeviceCMYK"))) });
        jpeg("grey_inverted", 1, |_| dictionary! { "ColorSpace" => name("DeviceGray"), "Decode" => vec![1.into(), 0.into()] });
        jpeg("grey_colour_key", 1, |_| dictionary! { "ColorSpace" => name("DeviceGray"), "Mask" => vec![0.into(), 10.into()] });
        jpeg("rgb_colour_key", 3, |_| dictionary! { "ColorSpace" => name("DeviceRGB"), "Mask" => vec![0.into(), 10.into(), 0.into(), 10.into(), 0.into(), 10.into()] });
        jpeg("rgb_colour_key_by_reference", 3, |d| dictionary! { "ColorSpace" => name("DeviceRGB"),
            "Mask" => Object::Reference(d.add_object(vec![0.into(), 10.into(), 0.into(), 10.into(), 0.into(), 10.into()])) });
        jpeg("rgb_abbreviated_colour_space", 3, |_| dictionary! { "ColorSpace" => name("DeviceRGB"), "CS" => name("DeviceRGB") });
        jpeg("rgb_abbreviated_interpolate", 3, |_| dictionary! { "ColorSpace" => name("DeviceRGB"), "I" => true });
        jpeg("rgb_abbreviated_decode", 3, |_| dictionary! { "ColorSpace" => name("DeviceRGB"), "D" => vec![0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()] });
        jpeg("rgb_soft_mask_in_data", 3, |_| dictionary! { "ColorSpace" => name("DeviceRGB"), "SMaskInData" => 1 });
        jpeg("rgb_colour_transform", 3, |_| dictionary! { "ColorSpace" => name("DeviceRGB"), "DecodeParms" => dictionary! { "ColorTransform" => 0 } });
        jpeg("rgb_image_mask_by_reference", 3, |d| dictionary! { "ColorSpace" => name("DeviceRGB"), "ImageMask" => Object::Reference(d.add_object(false)) });
        jpeg("calibrated_rgb", 3, |_| dictionary! { "ColorSpace" => vec![name("CalRGB"), dictionary! { "WhitePoint" => vec![Object::Real(0.9505), 1.into(), Object::Real(1.089)] }.into()] });
        jpeg("four_channel_jpeg_called_rgb", 4, |_| dictionary! { "ColorSpace" => name("DeviceRGB") });
        let raw = |name: &'static str, entries: fn(&mut Document) -> lopdf::Dictionary, content: Vec<u8>| {
            let (bytes, id) = pdf_with_picture(128, 612, entries, content);
            (name, bytes, id)
        };
        fixtures.push(raw("raw_grey_inverted", |_| dictionary! { "ColorSpace" => name("DeviceGray"), "Decode" => vec![1.into(), 0.into()] }, flat(1)));
        fixtures.push(raw("raw_rgb_colour_key",
            |_| dictionary! { "ColorSpace" => name("DeviceRGB"), "Mask" => vec![0.into(), 10.into(), 0.into(), 10.into(), 0.into(), 10.into()] }, flat(3)));
        fixtures.push(raw("raw_abbreviated_decode_parameters",
            |_| dictionary! { "ColorSpace" => name("DeviceRGB"), "Filter" => name("FlateDecode"),
                "DP" => dictionary! { "Predictor" => 12, "Columns" => 128, "Colors" => 3 } },
            zlib_stored(&png_up(&flat(3), 384))));
        // A one-channel profile describes grey the re-encode, written as
        // DeviceRGB, would no longer be read through.
        fixtures.push(raw("raw_grey_through_a_profile", |d| dictionary! { "ColorSpace" => icc(d, 1) }, flat(1)));
        fixtures.push(raw("grey_jpeg_through_a_profile",
            |d| dictionary! { "ColorSpace" => icc(d, 1), "Filter" => name("DCTDecode") }, noise_jpeg(1, 128)));
        // A JPEG under another filter: the stored bytes are not the JPEG a
        // reader draws, even when they happen to read as one.
        fixtures.push(raw("jpeg_under_an_outer_filter",
            |_| dictionary! { "ColorSpace" => name("DeviceRGB"), "Filter" => vec![name("RunLengthDecode"), name("DCTDecode")] },
            noise_jpeg(3, 128)));
        fixtures
    }

    /// Fast decoded a JPEG under DCTDecode whatever its colour space and
    /// wrote it back as DeviceRGB, keeping /Decode, /Mask and the
    /// abbreviations: a CMYK scan came back in other colours, an inverted one
    /// against three components, a colour key matched against lossy samples.
    /// The raw-sample path had the same /Decode and /Mask hazard, and read
    /// /DP not at all.
    #[test]
    fn fast_and_quality_leave_alone_pictures_they_would_change() {
        let mut wrong = Vec::new();
        for (name, bytes, id) in untouchable_picture_fixtures() {
            let before = stream_in(&bytes, id);
            for mode in [Mode::Fast, Mode::Quality] {
                let out = rewrite(&bytes, mode, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{name}: {mode:?}: {e}"));
                let after = stream_in(&out.data, id);
                if after.content != before.content || format!("{:?}", after.dict) != format!("{:?}", before.dict) {
                    wrong.push(format!(
                        "{name}: {mode:?} re-encoded the picture, {} bytes to {}, /ColorSpace now {:?}",
                        before.content.len(),
                        after.content.len(),
                        after.dict.get(b"ColorSpace").ok()
                    ));
                }
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// The plain cases still shrink: a DeviceRGB and a DeviceGray JPEG are
    /// re-encoded and still decode to the same size.
    #[test]
    fn fast_still_reencodes_plain_rgb_and_grey_jpegs() {
        for (components, space) in [(3, "DeviceRGB"), (1, "DeviceGray")] {
            let jpeg = noise_jpeg(components, 128);
            let (bytes, id) = pdf_with_picture(128, 612, |_| dictionary! { "ColorSpace" => name(space), "Filter" => name("DCTDecode") }, jpeg.clone());
            let out = rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{space}: {e}"));
            assert_eq!(out.images_rewritten, 1, "{space}: the picture was not re-encoded");
            let after = stream_in(&out.data, id);
            assert!(after.content != jpeg, "{space}: the stream did not change");
            let decoded = Image::decode(&after.content).unwrap_or_else(|e| panic!("{space}: {e}"));
            assert_eq!((decoded.width, decoded.height), (128, 128), "{space}");
        }
    }

    /// A raw picture's /DecodeParms may be a reference, and its predictor
    /// may be given by reference too. Read without them, the samples came out
    /// as the predictor's row bytes and Fast re-encoded that.
    #[test]
    fn fast_reads_raw_samples_through_referenced_decode_parameters() {
        let flat = vec![0x80u8; 128 * 128 * 3];
        let builds: [fn(&mut Document) -> lopdf::Dictionary; 2] = [
            |d| dictionary! { "ColorSpace" => name("DeviceRGB"), "Filter" => name("FlateDecode"),
                "DecodeParms" => Object::Reference(d.add_object(dictionary! { "Predictor" => 12, "Columns" => 128, "Colors" => 3 })) },
            |d| dictionary! { "ColorSpace" => name("DeviceRGB"), "Filter" => name("FlateDecode"),
                "DecodeParms" => dictionary! { "Predictor" => Object::Reference(d.add_object(12)), "Columns" => 128, "Colors" => 3 } },
        ];
        for (n, build) in builds.into_iter().enumerate() {
            let (bytes, id) = pdf_with_picture(128, 612, build, zlib_stored(&png_up(&flat, 384)));
            let out = rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{n}: {e}"));
            let after = stream_in(&out.data, id);
            assert_eq!(out.images_rewritten, 1, "case {n}: the picture was not re-encoded");
            let decoded = Image::decode(&after.content).unwrap_or_else(|e| panic!("{n}: {e}"));
            let mean = decoded.flat().iter().map(|b| u64::from(*b)).sum::<u64>() / decoded.flat().len() as u64;
            assert!((124..=132).contains(&mean), "case {n}: the re-encoded picture averages {mean}, not the 128 it was");
        }
    }

    /// A soft mask with /Matte must be the size of its picture (ISO 32000-1
    /// 11.6.5.3), and the mask is not resized with the picture. The picture
    /// is left as it is.
    #[test]
    fn fast_leaves_a_picture_alone_when_its_soft_mask_has_a_matte() {
        for matte in [true, false] {
            let (bytes, id) = pdf_with_picture(
                300,
                72,
                |d| {
                    let mut mask = dictionary! {
                        "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 300, "Height" => 300,
                        "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 8,
                    };
                    if matte {
                        mask.set("Matte", vec![0.into(), 0.into(), 0.into()]);
                    }
                    let mask = d.add_object(Object::Stream(lopdf::Stream::new(mask, vec![0xFF; 300 * 300])));
                    dictionary! { "ColorSpace" => name("DeviceRGB"), "Filter" => name("DCTDecode"), "SMask" => Object::Reference(mask) }
                },
                noise_jpeg(3, 300),
            );
            let before = stream_in(&bytes, id);
            let out = rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{e}"));
            let after = stream_in(&out.data, id);
            if matte {
                assert!(after.content == before.content, "a picture whose mask has a matte was re-encoded");
            } else {
                assert_eq!(after.dict.get(b"Width").unwrap().as_i64().unwrap(), 150, "the cap no longer applies");
            }
        }
    }

    /// A one-page PDF drawing `PLAIN_CONTENT`, whose page dictionary also
    /// holds the entries `entries` returns, given the document to add
    /// objects to.
    fn page_holding(entries: fn(&mut Document) -> lopdf::Dictionary) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let mut page = entries(&mut doc);
        let contents = doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! {}, PLAIN_CONTENT.to_vec())));
        page.set("Contents", Object::Reference(contents));
        one_page(&mut doc, page, dictionary! { "MediaBox" => rect(612, 792) });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    fn stream_of(doc: &mut Document, dict: lopdf::Dictionary, body: &[u8]) -> Object {
        Object::Reference(doc.add_object(Object::Stream(lopdf::Stream::new(dict, body.to_vec()))))
    }

    /// Streams that hold no content a reader draws, and whether Strip must
    /// refuse the document they are in. A stream reached in a way nothing
    /// here knows as drawing is searched all the same, and refuses the
    /// document when it holds an inline picture under a filter that can
    /// carry metadata. The kinds of stream that are known to hold something
    /// else do not.
    fn stream_role_fixtures() -> Vec<(&'static str, Vec<u8>, bool)> {
        vec![
            ("inline_picture_under_a_key_nothing_here_knows", page_holding(|d| {
                let body = inline_image("/F /DCT", &jpeg_with_exif());
                dictionary! { "SQUINTPrivate" => stream_of(d, dictionary! {}, &body) }
            }), true),
            ("picture_samples_holding_bi", page_holding(|d| {
                let picture = stream_of(d, dictionary! { "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 4,
                    "Height" => 1, "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 8 }, b" BI ");
                dictionary! { "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => picture } } }
            }), false),
            ("font_program_holding_bi", page_holding(|d| {
                let program = stream_of(d, dictionary! {}, b"\x00\x01 BI \x02");
                let descriptor = d.add_object(dictionary! { "Type" => name("FontDescriptor"), "FontName" => name("X"), "FontFile2" => program });
                let font = d.add_object(dictionary! { "Type" => name("Font"), "Subtype" => name("TrueType"), "BaseFont" => name("X"),
                    "FontDescriptor" => Object::Reference(descriptor) });
                dictionary! { "Resources" => dictionary! { "Font" => dictionary! { "F1" => Object::Reference(font) } } }
            }), false),
            ("colour_profile_holding_bi", page_holding(|d| {
                let profile = stream_of(d, dictionary! { "N" => 1 }, b" BI ");
                let picture = stream_of(d, dictionary! { "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 1,
                    "Height" => 1, "ColorSpace" => vec![name("ICCBased"), profile], "BitsPerComponent" => 8 }, b"\x80");
                dictionary! { "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => picture } } }
            }), false),
            ("attached_file_holding_bi", page_holding(|d| {
                let file = stream_of(d, dictionary! {}, b"notes BI here");
                let annot = d.add_object(dictionary! { "Type" => name("Annot"), "Subtype" => name("FileAttachment"), "Rect" => rect(10, 10),
                    "FS" => dictionary! { "Type" => name("Filespec"), "F" => Object::string_literal("notes.txt"), "EF" => dictionary! { "F" => file } } });
                dictionary! { "Annots" => vec![Object::Reference(annot)] }
            }), false),
            ("postscript_function_holding_bi", page_holding(|d| {
                let function = stream_of(d, dictionary! { "FunctionType" => 4, "Domain" => vec![0.into(), 1.into()],
                    "Range" => vec![0.into(), 1.into()] }, b"{ 0 BI pop }");
                dictionary! { "SQUINTFunction" => function }
            }), false),
            ("xml_holding_bi", page_holding(|d| {
                dictionary! { "SQUINTXml" => stream_of(d, dictionary! {}, b"<?xml version=\"1.0\"?><a> BI </a>") }
            }), false),
            ("character_map", page_holding(|d| {
                let cmap = b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap /CMapName /X def 1 begincodespacerange \
                    <00> <FF> endcodespacerange 1 beginbfchar <41> <0042> endbfchar endcmap CMapName currentdict /CMap defineresource pop end end";
                dictionary! { "SQUINTCMap" => stream_of(d, dictionary! {}, cmap) }
            }), false),
            ("binary_data", page_holding(|d| {
                let mut state = 0x2545_F491u32;
                let noise: Vec<u8> = (0..65536).map(|_| {
                    state ^= state << 13;
                    state ^= state >> 17;
                    state ^= state << 5;
                    (state >> 24) as u8
                }).collect();
                dictionary! { "SQUINTBinary" => stream_of(d, dictionary! {}, &noise) }
            }), false),
            // pdf.js runs the /G of any graphics state's /SMask as a form,
            // whatever its /S names and whatever the group stream says it is.
            ("soft_mask_of_any_kind", page_holding(|d| {
                let group = stream_of(d, dictionary! {}, &[b"} ".as_slice(), &inline_image("/F /DCT", &jpeg_with_exif())].concat());
                soft_mask_state(d, dictionary! { "S" => name("Foo"), "G" => group })
            }), true),
            ("soft_mask_of_any_kind_typed_as_an_attached_file", page_holding(|d| {
                let group = stream_of(d, dictionary! { "Type" => name("EmbeddedFile") }, &inline_image("/F /DCT", &jpeg_with_exif()));
                soft_mask_state(d, dictionary! { "S" => name("Foo"), "G" => group })
            }), true),
            ("soft_mask_without_a_kind_typed_as_an_attached_file", page_holding(|d| {
                let group = stream_of(d, dictionary! { "Type" => name("EmbeddedFile") }, &inline_image("/F /DCT", &jpeg_with_exif()));
                soft_mask_state(d, dictionary! { "G" => group })
            }), true),
            ("soft_mask_by_reference_typed_as_an_attached_file", page_holding(|d| {
                let group = stream_of(d, dictionary! { "Type" => name("EmbeddedFile") }, &inline_image("/F /DCT", &jpeg_with_exif()));
                let mask = d.add_object(dictionary! { "S" => name("Alpha"), "G" => group });
                soft_mask_state(d, dictionary! { "Ref" => Object::Reference(mask) })
            }), true),
            ("group_and_kind_under_a_key_nothing_here_knows", page_holding(|d| {
                let group = stream_of(d, dictionary! { "Type" => name("EmbeddedFile") }, &inline_image("/F /DCT", &jpeg_with_exif()));
                dictionary! { "SQUINTMask" => dictionary! { "S" => name("Bar"), "G" => group } }
            }), true),
            // pdf.js passes over syntax it does not expect and reads on: a
            // stray brace or bracket, a malformed array or hex string, an
            // operator glued to the BI after it.
            ("inline_picture_after_a_glued_operator_under_a_key_nothing_here_knows",
                page_holding(|d| dictionary! { "SQUINTPrivate" => stream_of(d, dictionary! {}, &dct_after(b"q 10 0 0 10 0 0 cm")) }), true),
            ("inline_picture_after_a_stray_brace_under_a_key_nothing_here_knows",
                page_holding(|d| dictionary! { "SQUINTPrivate" => stream_of(d, dictionary! {}, &dct_after(b"} ")) }), true),
            ("inline_picture_after_an_array_holding_a_command_under_a_key_nothing_here_knows",
                page_holding(|d| dictionary! { "SQUINTPrivate" => stream_of(d, dictionary! {}, &dct_after(b"[x] TJ ")) }), true),
            ("inline_picture_after_a_bad_hex_string_under_a_key_nothing_here_knows",
                page_holding(|d| dictionary! { "SQUINTPrivate" => stream_of(d, dictionary! {}, &dct_after(b"<zz> Tj ")) }), true),
            // The letters BI in ordinary text, never followed by a name or ID.
            ("postscript_function_holding_the_letters_bi", page_holding(|d| {
                let function = stream_of(d, dictionary! { "FunctionType" => 4, "Domain" => vec![0.into(), 1.into()],
                    "Range" => vec![0.into(), 1.into()] }, b"{ 0 BIG pop (BI) pop RGBI pop BI\n}");
                dictionary! { "SQUINTFunction" => function }
            }), false),
            ("xml_holding_the_letters_bi", page_holding(|d| {
                dictionary! { "SQUINTXml" => stream_of(d, dictionary! {}, b"<?xml version=\"1.0\"?><a>BIG (BI) RGBI BI</a><b>BI</b>") }
            }), false),
            // Running text that opens like an inline picture but does not
            // read as its dictionary up to `ID` is not one.
            ("xml_holding_bi_and_a_slash_in_running_text", page_holding(|d| {
                dictionary! { "SQUINTXml" => stream_of(d, dictionary! {}, b"<?xml version=\"1.0\"?><a>BI /W and BI ID</a>") }
            }), false),
        ]
    }

    /// Page entries holding a graphics state whose /SMask is `mask`.
    fn soft_mask_state(doc: &mut Document, mask: lopdf::Dictionary) -> lopdf::Dictionary {
        let state = match mask.get(b"Ref") {
            Ok(reference) => doc.add_object(dictionary! { "Type" => name("ExtGState"), "SMask" => reference.clone() }),
            Err(_) => doc.add_object(dictionary! { "Type" => name("ExtGState"), "SMask" => mask }),
        };
        dictionary! { "Resources" => dictionary! { "ExtGState" => dictionary! { "GS0" => Object::Reference(state) } } }
    }

    /// `before`, then an inline JPEG carrying EXIF, its `BI` right after.
    fn dct_after(before: &[u8]) -> Vec<u8> {
        [before, b"BI /W 1 /H 1 /BPC 8 /CS /RGB /F /DCT\nID ", &jpeg_with_exif(), b"\nEI\nQ\n"].concat()
    }

    /// A stream reached in a role that draws it is read as content whatever
    /// its own dictionary says it is.
    #[test]
    fn a_drawn_role_outweighs_what_a_stream_says_it_is() {
        let dct = inline_image("/F /DCT", &jpeg_with_exif());
        let mut wrong = Vec::new();
        for kind in [dictionary! { "Type" => name("EmbeddedFile") }, dictionary! { "Subtype" => name("Image") },
            dictionary! { "FunctionType" => 0 }]
        {
            let bytes = page_content_pdf(|_| kind.clone(), &dct);
            if rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).is_ok() {
                wrong.push(format!("page contents typed {kind:?}: Strip reported success"));
            }
        }
        let typed_group = page_holding(|d| {
            let group = stream_of(d, dictionary! { "Type" => name("EmbeddedFile") }, &inline_image("/F /DCT", &jpeg_with_exif()));
            soft_mask_state(d, dictionary! { "S" => name("Luminosity"), "G" => group })
        });
        if rewrite(&typed_group, Mode::Strip, 0.0, 0.0, 0, None).is_ok() {
            wrong.push("soft mask group typed as an attached file: Strip reported success".into());
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    #[test]
    fn every_stream_that_could_be_drawn_is_read() {
        let mut wrong = Vec::new();
        for (name, bytes, refused) in stream_role_fixtures() {
            match (rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None), refused) {
                (Ok(_), true) => wrong.push(format!("{name}: Strip reported success")),
                (Err(e), false) => wrong.push(format!("{name}: refused: {e}")),
                _ => {}
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// An image's /Subtype may be a reference. Such a picture's EXIF was
    /// left in place, its /F and /DP went unread, and its soft mask was
    /// taken for a picture of its own.
    #[test]
    fn strip_reads_a_picture_whose_subtype_is_a_reference() {
        let (bytes, id) = pdf_with_picture(1, 612, |d| dictionary! {
            "Subtype" => Object::Reference(d.add_object(name("Image"))), "ColorSpace" => name("DeviceRGB"), "Filter" => name("DCTDecode"),
        }, jpeg_with_exif());
        let out = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(stream_in(&out.data, id).content, SCAN_ONLY, "the EXIF survived");
    }

    /// pdf.js reads /F as /Filter and /DP as /DecodeParms on every stream,
    /// where the standard reads /F as an external file. A picture, or a
    /// stream naming a JPEG, JPEG 2000 or JBIG2 filter there, that carries
    /// either is refused by Strip, and left as it is by the other modes. An
    /// /F holding a filter, or /DP, refuses the document for every stream
    /// (`refuse_abbreviated_filters`); an /F holding a file specification
    /// refuses it for a picture.
    #[test]
    fn a_picture_with_abbreviated_filter_entries_is_refused_or_left_alone() {
        let abbreviated = "names its filter with an abbreviated key";
        let unread = "a picture inside this PDF could not be read";
        let refused: [(&str, Vec<u8>, &str); 4] = [
            ("picture_filtered_through_f", pdf_with_picture(1, 612, |_| dictionary! {
                "ColorSpace" => name("DeviceRGB"), "F" => name("DCTDecode") }, jpeg_with_exif()).0, abbreviated),
            ("picture_with_dp", pdf_with_picture(1, 612, |_| dictionary! {
                "ColorSpace" => name("DeviceRGB"), "Filter" => name("DCTDecode"), "DP" => dictionary! {} }, jpeg_with_exif()).0, abbreviated),
            ("untyped_stream_filtered_through_f", page_holding(|d| dictionary! {
                "SQUINTPhoto" => stream_of(d, dictionary! { "F" => name("DCT") }, &jpeg_with_exif()) }), abbreviated),
            ("picture_with_a_file_specification_as_f", pdf_with_picture(1, 612, |_| dictionary! {
                "ColorSpace" => name("DeviceRGB"), "Filter" => name("DCTDecode"), "F" => Object::string_literal("photo.jpg") }, jpeg_with_exif()).0, unread),
        ];
        for (name, bytes, reason) in &refused {
            match rewrite(bytes, Mode::Strip, 0.0, 0.0, 0, None) {
                Ok(_) => panic!("{name}: Strip reported success"),
                Err(e) => assert!(e.to_string().contains(reason), "{name}: refused for another reason: {e}"),
            }
        }
        let (bytes, id) = pdf_with_picture(1, 612, |_| dictionary! {
            "ColorSpace" => name("DeviceRGB"), "Filter" => name("DCTDecode"), "DP" => dictionary! {} }, jpeg_with_exif());
        let out = rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(stream_in(&out.data, id).content, jpeg_with_exif(), "Fast changed a picture whose filters it does not read");
    }

    #[test]
    fn fast_leaves_alone_the_soft_mask_of_a_picture_typed_by_reference() {
        let (bytes, id) = pdf_with_picture(128, 612, |d| {
            let mask = stream_of(d, dictionary! { "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 128, "Height" => 128,
                "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 8, "Filter" => name("DCTDecode") }, &noise_jpeg(1, 128));
            dictionary! { "Subtype" => Object::Reference(d.add_object(name("Image"))), "ColorSpace" => name("DeviceRGB"),
                "Filter" => name("DCTDecode"), "SMask" => mask }
        }, noise_jpeg(3, 128));
        let mask = stream_in(&bytes, id).dict.get(b"SMask").unwrap().as_reference().unwrap();
        let out = rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(stream_in(&out.data, mask).content, noise_jpeg(1, 128), "the soft mask was re-encoded as a picture");
    }

    /// `jpeg`, whose three components are numbered 1 to 3, with their ids
    /// set to `ids` in its frame header and every scan header, and the
    /// segments given placed after its start-of-image marker. Entropy-coded
    /// data stuffs every 0xFF it holds, so 0xFF 0xDA there is a scan header.
    fn with_markers(jpeg: &[u8], ids: [u8; 3], segments: &[Vec<u8>]) -> Vec<u8> {
        let mut out = jpeg.to_vec();
        let mut i = 2;
        while !(0xC0..=0xC2).contains(&out[i + 1]) {
            i += 2 + usize::from(u16::from_be_bytes([out[i + 2], out[i + 3]]));
        }
        assert_eq!([out[i + 9], out[i + 10], out[i + 13], out[i + 16]], [3, 1, 2, 3], "test premise");
        for (k, id) in ids.into_iter().enumerate() {
            out[i + 10 + 3 * k] = id;
        }
        let scans: Vec<usize> = out.windows(2).enumerate().filter(|(_, w)| *w == [0xFF, 0xDA]).map(|(at, _)| at).collect();
        for at in scans {
            for k in 0..usize::from(out[at + 4]) {
                let selector = &mut out[at + 5 + 2 * k];
                *selector = ids[usize::from(*selector) - 1];
            }
        }
        [&out[..2], &segments.concat(), &out[2..]].concat()
    }

    /// An Adobe APP14 segment with colour transform `transform`.
    fn adobe(transform: u8) -> Vec<u8> {
        [&[0xFF, 0xEE, 0x00, 0x0E][..], b"Adobe", &[0, 100, 0, 0, 0, 0, transform]].concat()
    }

    /// Whether a three-channel JPEG's samples are YCbCr or RGB is decided by
    /// its markers, and readers decide differently: zune-jpeg, which Fast
    /// decodes with, takes component ids R, G, B as RGB over an Adobe
    /// segment; pdf.js lets the Adobe segment decide. A JPEG they would read
    /// in different colours is left alone; one they agree on is still
    /// re-encoded.
    #[test]
    fn fast_leaves_alone_a_jpeg_that_readers_read_in_different_colours() {
        const RGB: [u8; 3] = *b"RGB";
        const NUMBERED: [u8; 3] = [1, 2, 3];
        let cases = [
            ("adobe_ycc_with_rgb_ids", RGB, vec![adobe(1)], false),
            ("adobe_ycck_with_rgb_ids", RGB, vec![adobe(2)], false),
            ("numbered_ids", NUMBERED, vec![], true),
            ("adobe_ycc", NUMBERED, vec![adobe(1)], true),
            ("rgb_ids", RGB, vec![], true),
            ("adobe_rgb_with_rgb_ids", RGB, vec![adobe(0)], true),
        ];
        let mut wrong = Vec::new();
        for (case, ids, segments, reencoded) in cases {
            let jpeg = with_markers(&noise_jpeg(3, 128), ids, &segments);
            let (bytes, id) = pdf_with_picture(128, 612, |_| dictionary! { "ColorSpace" => name("DeviceRGB"), "Filter" => name("DCTDecode") }, jpeg.clone());
            let out = rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{case}: {e}"));
            if (stream_in(&out.data, id).content != jpeg) != reencoded {
                wrong.push(format!("{case}: re-encoded {}, expected {reencoded}", !reencoded));
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// The colour rule does not stop the pictures it allows: raw RGB and
    /// grey samples, a JPEG tagged with a three-channel profile, and JPEGs
    /// with a stencil /Mask or a soft mask without /Matte are re-encoded.
    #[test]
    fn fast_still_reencodes_the_pictures_the_colour_rule_allows() {
        let flat = |components: usize| vec![0x80u8; 128 * 128 * components];
        let cases: Vec<(&str, Vec<u8>, ObjectId)> = vec![
            ("raw_rgb", pdf_with_picture(128, 612, |_| dictionary! { "ColorSpace" => name("DeviceRGB") }, flat(3))),
            ("raw_grey", pdf_with_picture(128, 612, |_| dictionary! { "ColorSpace" => name("DeviceGray") }, flat(1))),
            ("jpeg_through_a_three_channel_profile",
                pdf_with_picture(128, 612, |d| dictionary! { "ColorSpace" => icc(d, 3), "Filter" => name("DCTDecode") }, noise_jpeg(3, 128))),
            ("jpeg_with_a_stencil_mask", pdf_with_picture(128, 612, |d| dictionary! {
                "ColorSpace" => name("DeviceRGB"), "Filter" => name("DCTDecode"),
                "Mask" => stream_of(d, dictionary! { "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 8, "Height" => 8,
                    "ImageMask" => true }, &[0x55; 8]) }, noise_jpeg(3, 128))),
            ("jpeg_with_a_soft_mask", pdf_with_picture(128, 612, |d| dictionary! {
                "ColorSpace" => name("DeviceRGB"), "Filter" => name("DCTDecode"),
                "SMask" => stream_of(d, dictionary! { "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 128, "Height" => 128,
                    "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 8 }, &[0xFF; 128 * 128]) }, noise_jpeg(3, 128))),
        ]
        .into_iter()
        .map(|(name, (bytes, id))| (name, bytes, id))
        .collect();
        let mut wrong = Vec::new();
        for (name, bytes, id) in cases {
            let before = stream_in(&bytes, id);
            let out = rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{name}: {e}"));
            if out.images_rewritten != 1 || stream_in(&out.data, id).content == before.content {
                wrong.push(format!("{name}: {} pictures re-encoded", out.images_rewritten));
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// Strip undoes the filters over a JPEG only when each reaches the end
    /// its filter marks; RunLength data without its end-of-data byte is not
    /// shown whole.
    #[test]
    fn strip_refuses_a_jpeg_whose_outer_filter_does_not_reach_its_end() {
        let whole = run_length(&jpeg_with_exif());
        let (bytes, id) = pdf_with_picture(1, 612, |_| dictionary! { "ColorSpace" => name("DeviceRGB"),
            "Filter" => vec![name("RunLengthDecode"), name("DCTDecode")] }, whole.clone());
        let out = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(stream_in(&out.data, id).content, SCAN_ONLY, "the EXIF survived");
        let (cut, _) = pdf_with_picture(1, 612, |_| dictionary! { "ColorSpace" => name("DeviceRGB"),
            "Filter" => vec![name("RunLengthDecode"), name("DCTDecode")] }, whole[..whole.len() - 1].to_vec());
        assert!(rewrite(&cut, Mode::Strip, 0.0, 0.0, 0, None).is_err(), "Strip reported success");
    }

    /// Entries for a picture, given the document to add objects to.
    type Build = fn(&mut Document) -> lopdf::Dictionary;
    /// Entries for a picture, given the document and the dictionary of a
    /// stream it is to hold.
    type MaskedBuild = fn(&mut Document, lopdf::Dictionary) -> lopdf::Dictionary;
    /// A case name, the picture's /Filter and /DecodeParms, the bytes stored,
    /// and the /DecodeParms expected after Strip.
    type StoredCase = (&'static str, Object, Option<Object>, Vec<u8>, Option<Object>);

    /// `jpeg` with an EXIF segment naming a place placed after its
    /// start-of-image marker.
    fn with_exif(jpeg: &[u8]) -> Vec<u8> {
        let exif: &[u8] = b"Exif\0\0GPS 33.4484N 112.0740W";
        let segment = [&[0xFF, 0xE1][..], &((exif.len() + 2) as u16).to_be_bytes(), exif].concat();
        [&jpeg[..2], &segment, &jpeg[2..]].concat()
    }

    /// pdf.js decodes a picture's /SMask and /Mask streams as pictures
    /// without asking for /Subtype, and a thumbnail is a picture by where it
    /// sits. Such a stream holding a JPEG with EXIF was neither cleaned nor
    /// refused.
    #[test]
    fn a_jpeg_that_does_not_say_it_is_a_picture_loses_its_exif() {
        let untyped = || dictionary! { "Width" => 1, "Height" => 1, "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 8,
            "Filter" => name("DCTDecode") };
        let builds: [(&str, MaskedBuild); 3] = [
            ("soft_mask", |d, mask| {
                let mask = stream_of(d, mask, &jpeg_with_exif());
                dictionary! { "ColorSpace" => name("DeviceRGB"), "SMask" => mask }
            }),
            ("stencil_mask", |d, mask| {
                let mask = stream_of(d, mask, &jpeg_with_exif());
                dictionary! { "ColorSpace" => name("DeviceRGB"), "Mask" => mask }
            }),
            ("thumbnail", |d, thumb| {
                let thumb = stream_of(d, thumb, &jpeg_with_exif());
                dictionary! { "ColorSpace" => name("DeviceRGB"), "Thumb" => thumb }
            }),
        ];
        for (case, build) in builds {
            let (bytes, id) = pdf_with_picture(1, 612, |d| build(d, untyped()), vec![0x80; 3]);
            let out = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{case}: {e}"));
            let picture = stream_in(&out.data, id);
            let holder = match case {
                "thumbnail" => picture.dict.get(b"Thumb").unwrap().clone(),
                "soft_mask" => picture.dict.get(b"SMask").unwrap().clone(),
                _ => picture.dict.get(b"Mask").unwrap().clone(),
            };
            assert_eq!(stream_in(&out.data, holder.as_reference().unwrap()).content, SCAN_ONLY, "{case}: the EXIF survived");
        }
    }

    /// A stream that names a JBIG2 filter is a picture by its filter, and
    /// Strip cannot look inside one.
    #[test]
    fn a_jbig2_stream_that_does_not_say_it_is_a_picture_refuses_the_strip() {
        let bytes = page_holding(|d| dictionary! {
            "SQUINTPicture" => stream_of(d, dictionary! { "Filter" => name("JBIG2Decode") }, b"SQUINT-CANARY-GPS") });
        let Err(error) = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None) else { panic!("Strip reported success") };
        assert!(error.to_string().contains("stored as JBIG2Decode, which squint cannot look inside"), "{error}");
    }

    const SCAN_XMP: &[u8] = b"<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><dc:creator>SQUINT-CANARY-XMP</dc:creator></x:xmpmeta>";
    const SCAN_CONTENTS: &[u8] = b"q 8 0 0 1 0 0 cm /Im0 Do Q q 128 0 0 128 0 0 cm /Im1 Do Q\n";

    /// A generic region segment numbered `n` whose coded data holds `data`
    /// before its end marker.
    fn jb2_generic_holding(n: u32, data: &[u8]) -> Vec<u8> {
        jb2(&jb2_header(n, &[0x26, 0x00, 0x01]), &[&JB2_REGION[..], &JB2_GENERIC_TAIL[..12], data, &[0xFF, 0xAC]].concat())
    }

    /// A scanned page as a scanner or OCR tool writes it: a JBIG2 picture of
    /// segments `scan`, with /Subtype /Image when `typed`, drawing on a
    /// globals stream of segments `globals`; a photograph whose JPEG carries
    /// EXIF, stored under Flate; an /Info dictionary and an XMP packet; and
    /// page contents `contents`. Returns the file, the ids of the JBIG2
    /// picture and its globals, and the photograph's id.
    fn scanned_pdf(scan: Vec<u8>, globals: Vec<u8>, typed: bool, contents: &[u8]) -> (Vec<u8>, Vec<ObjectId>, ObjectId) {
        let mut doc = Document::with_version("1.5");
        let globals = doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! {}, globals)));
        let mut scan_dict = dictionary! {
            "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 8, "Height" => 1, "ColorSpace" => name("DeviceGray"),
            "BitsPerComponent" => 1, "Filter" => name("JBIG2Decode"), "DecodeParms" => dictionary! { "JBIG2Globals" => Object::Reference(globals) },
        };
        if !typed {
            scan_dict.remove(b"Subtype");
        }
        let scan = doc.add_object(Object::Stream(lopdf::Stream::new(scan_dict, scan)));
        let photo = doc.add_object(Object::Stream(lopdf::Stream::new(
            dictionary! {
                "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 128, "Height" => 128, "ColorSpace" => name("DeviceRGB"),
                "BitsPerComponent" => 8, "Filter" => vec![name("FlateDecode"), name("DCTDecode")],
            },
            deflated(&with_exif(&noise_jpeg(3, 128))),
        )));
        let contents = doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! {}, contents.to_vec())));
        let xobjects = dictionary! { "Im0" => Object::Reference(scan), "Im1" => Object::Reference(photo) };
        one_page(
            &mut doc,
            dictionary! { "Resources" => dictionary! { "XObject" => xobjects }, "Contents" => Object::Reference(contents) },
            dictionary! { "MediaBox" => rect(612, 792) },
        );
        let xmp = doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! { "Type" => name("Metadata"), "Subtype" => name("XML") }, SCAN_XMP.to_vec())));
        let root = doc.trailer.get(b"Root").and_then(Object::as_reference).unwrap();
        doc.get_dictionary_mut(root).unwrap().set("Metadata", Object::Reference(xmp));
        let info = doc.add_object(dictionary! { "Author" => Object::string_literal("SQUINT-CANARY-AUTHOR") });
        doc.trailer.set("Info", Object::Reference(info));
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        (bytes, vec![scan, globals], photo)
    }

    /// A clean scanned page whose picture holds a long run that Flate would
    /// shrink, so a step that compressed it would change it.
    fn clean_scan() -> Vec<u8> {
        [jb2_drawing(), jb2_generic_holding(4, &[0; 256])].concat()
    }

    /// A scanned document with a clean JBIG2 picture, a photograph with EXIF
    /// under Flate and document metadata: Strip keeps the JBIG2 picture and
    /// its globals byte for byte, through cleaning and storing the
    /// photograph and pruning; stores the photograph without its EXIF, bare
    /// or under Flate; and removes /Info and the XMP packet.
    #[test]
    fn strip_keeps_a_scanned_page_whole_and_cleans_the_photograph_beside_it() {
        let (bytes, ids, photo) = scanned_pdf(clean_scan(), jb2_symbols(0), true, SCAN_CONTENTS);
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("refused: {e}"));
        assert!(jb2_stored(&out.data, &ids) == jb2_stored(&bytes, &ids), "a JBIG2 stream or its dictionary changed");
        let stored = stream_in(&out.data, photo);
        let jpeg = match stored.dict.get(b"Filter").unwrap() {
            Object::Name(n) if n == b"DCTDecode" => stored.content.clone(),
            filters if *filters == Object::from(vec![name("FlateDecode"), name("DCTDecode")]) => {
                inflate_whole(&stored.content, MAX_DECODED, is_white).expect("the photograph's Flate is whole")
            }
            other => panic!("the photograph is stored under {other:?}"),
        };
        assert!(jpeg == noise_jpeg(3, 128), "the photograph kept its EXIF or lost its scan");
        let doc = Document::load_mem(&out.data).unwrap();
        let info = doc.trailer.get(b"Info").ok().map(|i| doc.dereference(i).ok().and_then(|(_, i)| i.as_dict().ok()).map(lopdf::Dictionary::len));
        assert!(matches!(info, None | Some(Some(0))), "the /Info dictionary survived: {info:?}");
        assert!(doc.catalog().unwrap().get(b"Metadata").is_err(), "the catalog still names an XMP packet");
        let packets = doc.objects.values().filter_map(|o| o.as_stream().ok()).filter(|s| has(&s.content, b"SQUINT-CANARY-XMP")).count();
        assert_eq!(packets, 0, "the XMP packet survived");
    }

    /// The same document with a comment segment in its JBIG2 picture is
    /// refused, for the comment.
    #[test]
    fn strip_refuses_a_scanned_page_whose_jbig2_picture_holds_a_comment() {
        let commented = [jb2_page(2), jb2_comment(3, 1, 0x2000_0000), jb2_text(4, &[0])].concat();
        let (bytes, _, _) = scanned_pdf(commented, jb2_symbols(0), true, SCAN_CONTENTS);
        let Err(error) = strip_or_refusal(&bytes) else { panic!("Strip reported success") };
        assert!(error.to_string().contains("a JBIG2 picture inside this PDF holds a comment or other extension segment"), "{error}");
    }

    /// A clean JBIG2 picture that is a picture only by its filter, with no
    /// /Subtype, is kept byte for byte and does not refuse the document,
    /// although its segments and its globals hold what an inline picture
    /// opens with: they are pictures' data, never searched as content.
    #[test]
    fn strip_keeps_a_clean_jbig2_picture_that_is_a_picture_only_by_its_filter() {
        let scan = [jb2_drawing(), jb2_generic_holding(4, b" BI /W 8 /F /DCT ID ")].concat();
        let globals = [jb2_symbols(0), jb2(&jb2_header(1, &[0x00, 0x01, 0x00]), b" BI /W 8 /F /DCT ID ")].concat();
        let (bytes, ids, _) = scanned_pdf(scan, globals, false, SCAN_CONTENTS);
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("refused: {e}"));
        assert!(jb2_stored(&out.data, &ids) == jb2_stored(&bytes, &ids), "a JBIG2 stream or its dictionary changed");
    }

    /// A clean JBIG2 picture does not let an inline picture on the same page
    /// through.
    #[test]
    fn strip_refuses_an_inline_picture_beside_a_clean_jbig2_picture() {
        let contents = [SCAN_CONTENTS, &inline_image("/F /DCT", &jpeg_with_exif())].concat();
        let (bytes, _, _) = scanned_pdf(clean_scan(), jb2_symbols(0), true, &contents);
        let Err(error) = strip_or_refusal(&bytes) else { panic!("Strip reported success") };
        assert!(error.to_string().contains("a page of this PDF draws a picture inline"), "{error}");
    }

    /// A JBIG2 picture whose /F is a file specification is refused by the
    /// JBIG2 check, which keeps only a picture whose bytes are its data.
    #[test]
    fn strip_refuses_a_jbig2_picture_whose_f_is_a_file_specification() {
        let (bytes, _) = jb2_pdf(&[jb2_drawing()], Some((dictionary! {}, jb2_symbols(0))), &|_, dict, _| dict.set("F", Object::string_literal("scan.jb2")));
        let Err(error) = strip_or_refusal(&bytes) else { panic!("Strip reported success") };
        assert!(error.to_string().contains("stored as JBIG2Decode, which squint cannot look inside"), "{error}");
    }

    /// A globals stream under Flate may have nothing after its zlib stream
    /// but ASCII white space. NUL, which a content stream may have there,
    /// refuses the document.
    #[test]
    fn strip_refuses_jbig2_globals_whose_flate_is_followed_by_nul() {
        let flate = dictionary! { "Filter" => name("FlateDecode") };
        let globals = [zlib_stored(&jb2_symbols(0)), b"\0".to_vec()].concat();
        let (bytes, _) = jb2_pdf(&[jb2_drawing()], Some((flate, globals)), KEEP);
        let Err(error) = strip_or_refusal(&bytes) else { panic!("Strip reported success") };
        assert!(error.to_string().contains("stored as JBIG2Decode, which squint cannot look inside"), "{error}");
    }

    /// Fast on the scanned document re-encodes the photograph and leaves the
    /// JBIG2 picture and its globals as they were.
    #[test]
    fn fast_reencodes_the_photograph_beside_a_scanned_page_and_keeps_the_scan() {
        let (bytes, ids, photo) = scanned_pdf(clean_scan(), jb2_symbols(0), true, SCAN_CONTENTS);
        let out = rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{e}"));
        assert!(jb2_stored(&out.data, &ids) == jb2_stored(&bytes, &ids), "a JBIG2 stream or its dictionary changed");
        assert_eq!(out.images_rewritten, 1, "the photograph was not re-encoded");
        let stored = stream_in(&out.data, photo);
        let jpeg = if stored.dict.get(b"Filter").unwrap() == &name("DCTDecode") {
            stored.content
        } else {
            inflate_whole(&stored.content, MAX_DECODED, is_white).expect("the photograph's Flate is whole")
        };
        assert!(jpeg != noise_jpeg(3, 128), "the photograph came out as it went in, without its EXIF");
        assert_eq!(Image::decode(&jpeg).map(|i| (i.width, i.height)).ok(), Some((128, 128)));
    }

    /// A picture only by its filter is cleaned in every mode but never
    /// re-encoded, and a mask never is.
    #[test]
    fn fast_cleans_but_does_not_reencode_a_mask_that_does_not_say_it_is_a_picture() {
        let (bytes, id) = pdf_with_picture(128, 612, |d| {
            let mask = stream_of(d, dictionary! { "Width" => 128, "Height" => 128, "ColorSpace" => name("DeviceGray"),
                "BitsPerComponent" => 8, "Filter" => name("DCTDecode") }, &with_exif(&noise_jpeg(1, 128)));
            dictionary! { "ColorSpace" => name("DeviceRGB"), "Filter" => name("DCTDecode"), "SMask" => mask }
        }, noise_jpeg(3, 128));
        let mask = stream_in(&bytes, id).dict.get(b"SMask").unwrap().as_reference().unwrap();
        for mode in [Mode::Fast, Mode::Quality] {
            let out = rewrite(&bytes, mode, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{mode:?}: {e}"));
            assert_eq!(stream_in(&out.data, mask).content, noise_jpeg(1, 128), "{mode:?}: the mask kept its EXIF or was re-encoded");
        }
    }

    /// Inflating within a limit holds no more memory than the limit allows,
    /// plus one byte to see that it was passed.
    #[test]
    fn inflating_holds_no_more_than_its_limit() {
        use std::io::Write;
        let data = vec![b'q'; 100_000];
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(&data).unwrap();
        let stored = encoder.finish().unwrap();
        let out = inflate_whole(&stored, data.len(), is_white).expect("the data fits its limit");
        assert_eq!(out, data);
        assert!(out.capacity() <= data.len() + 1, "{} bytes held for a limit of {}", out.capacity(), data.len());
    }

    fn deflated(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    /// A JPEG whose scan is long and compresses to almost nothing, after an
    /// EXIF segment of noise that does not compress: Flate around the
    /// whole is far smaller than the cleaned JPEG stored bare.
    fn compressible_jpeg_with_exif() -> (Vec<u8>, Vec<u8>) {
        let mut state = 0x2545_F491u32;
        let noise: Vec<u8> = (0..600).map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        }).collect();
        let exif = [&b"Exif\0\0GPS 33.4484N 112.0740W "[..], &noise].concat();
        let clean = [&[0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02][..], &vec![0u8; 20_000], &[0xFF, 0xD9]].concat();
        let segment = [&[0xFF, 0xE1][..], &((exif.len() + 2) as u16).to_be_bytes(), &exif].concat();
        ([&clean[..2], &segment, &clean[2..]].concat(), clean)
    }

    /// The stream `id` names in `bytes`, its filters and its parameters.
    fn picture_entries(bytes: &[u8], id: ObjectId) -> (lopdf::Stream, Option<Object>, Option<Object>) {
        let doc = Document::load_mem(bytes).unwrap();
        let stream = doc.get_object(id).unwrap().as_stream().unwrap().clone();
        let resolve = |key: &[u8]| stream.dict.get(key).ok().map(|o| doc.dereference(o).unwrap().1.clone());
        let (filter, params) = (resolve(b"Filter"), resolve(b"DecodeParms"));
        (stream, filter, params)
    }

    /// A scanner stores a JPEG under Flate. Cleaned and stored bare, it came
    /// out larger than the file it came from, so the never-grow rule kept
    /// the original with its EXIF. Flate is kept around the cleaned JPEG
    /// when that is smaller, with no outer parameters and the picture's own
    /// kept.
    #[test]
    fn a_jpeg_found_under_compression_is_stored_compressed_when_that_is_smaller() {
        let (jpeg, clean) = compressible_jpeg_with_exif();
        let own = || dictionary! { "ColorTransform" => 0 };
        let lzw = |data: &[u8]| {
            let codes: Vec<u16> = data.chunks(200).flat_map(|run| [&[256][..], &literal_codes(run)].concat()).chain([257]).collect();
            lzw_codes(&codes)
        };
        let cases: Vec<StoredCase> = vec![
            ("flate", vec![name("FlateDecode"), name("DCTDecode")].into(), None, deflated(&jpeg), None),
            ("flate_with_own_parameters", vec![name("FlateDecode"), name("DCTDecode")].into(),
                Some(vec![Object::Null, own().into()].into()), deflated(&jpeg), Some(vec![Object::Null, own().into()].into())),
            ("lzw_with_early_change", vec![name("LZWDecode"), name("DCTDecode")].into(),
                Some(vec![dictionary! { "EarlyChange" => 1 }.into(), Object::Null].into()), lzw(&jpeg), None),
            ("run_length", vec![name("RunLengthDecode"), name("DCTDecode")].into(), None, run_length(&jpeg), None),
            ("ascii_hex_then_flate", vec![name("ASCIIHexDecode"), name("FlateDecode"), name("DCTDecode")].into(), None,
                hex_data(&deflated(&jpeg)), None),
        ];
        let mut wrong = Vec::new();
        for (case, filter, params, stored, expected_params) in cases {
            let (bytes, id) = pdf_with_picture(1, 612, |_| {
                let mut dict = dictionary! { "ColorSpace" => name("DeviceRGB"), "Filter" => filter };
                if let Some(params) = params {
                    dict.set("DecodeParms", params);
                }
                dict
            }, stored);
            let out = match crate::strip_typed(&bytes, None) {
                Ok(out) => out,
                Err(e) => {
                    wrong.push(format!("{case}: {e}"));
                    continue;
                }
            };
            let (stream, filter, params) = picture_entries(&out.data, id);
            if filter != Some(vec![name("FlateDecode"), name("DCTDecode")].into()) || params != expected_params {
                wrong.push(format!("{case}: /Filter {filter:?} /DecodeParms {params:?}"));
                continue;
            }
            let inflated = inflate_whole(&stream.content, MAX_DECODED, is_white);
            if inflated.as_deref() != Some(&clean[..]) || !stream.content.ends_with(&adler(&clean).to_be_bytes()) {
                wrong.push(format!("{case}: the stream does not inflate to the cleaned JPEG"));
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// Fast still re-encodes a JPEG a scanner stored under Flate: it is
    /// cleaned and stored bare first, and stored compressed only after.
    #[test]
    fn fast_still_reencodes_a_jpeg_found_under_flate() {
        let (bytes, id) = pdf_with_picture(128, 612, |_| dictionary! { "ColorSpace" => name("DeviceRGB"),
            "Filter" => vec![name("FlateDecode"), name("DCTDecode")] }, deflated(&with_exif(&noise_jpeg(3, 128))));
        let out = rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out.images_rewritten, 1, "the picture was not re-encoded");
        assert!(!has(&out.data, b"GPS 33.4484N"), "the EXIF survived");
        let (stream, filter, _) = picture_entries(&out.data, id);
        let jpeg = match filter {
            Some(Object::Name(n)) if n == b"DCTDecode" => Some(stream.content),
            Some(f) if f == Object::from(vec![name("FlateDecode"), name("DCTDecode")]) => inflate_whole(&stream.content, MAX_DECODED, is_white),
            other => panic!("the picture ended under /Filter {other:?}"),
        };
        let jpeg = jpeg.expect("the stored bytes do not undo through the /Filter they are under");
        assert!(jpeg.starts_with(&[0xFF, 0xD8]), "the stored bytes under /Filter are not a JPEG");
        assert!(jpeg != noise_jpeg(3, 128) && jpeg != with_exif(&noise_jpeg(3, 128)), "the picture was not re-encoded");
    }

    /// A small JPEG under Flate is stored bare when bare is smaller, its own
    /// parameters kept.
    #[test]
    fn a_small_jpeg_found_under_compression_is_stored_bare() {
        let own = dictionary! { "ColorTransform" => 0 };
        let (bytes, id) = pdf_with_picture(1, 612, |_| dictionary! { "ColorSpace" => name("DeviceRGB"),
            "Filter" => vec![name("FlateDecode"), name("DCTDecode")], "DecodeParms" => vec![Object::Null, own.clone().into()] },
            deflated(&jpeg_with_exif()));
        let out = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        let (stream, filter, params) = picture_entries(&out.data, id);
        assert_eq!(stream.content, SCAN_ONLY);
        assert_eq!(filter, Some(name("DCTDecode")));
        assert_eq!(params, Some(own.into()));
    }

    /// A JPEG's own /DecodeParms may be given by reference, alone or as the
    /// last entry of an array. Dropped, a /ColorTransform 0 went with it and
    /// the picture's colours changed.
    #[test]
    fn a_jpegs_own_parameters_given_by_reference_are_kept() {
        let builds: [(&str, Build, Vec<u8>); 3] = [
            ("alone", |d| dictionary! { "ColorSpace" => name("DeviceRGB"), "Filter" => name("DCTDecode"),
                "DecodeParms" => Object::Reference(d.add_object(dictionary! { "ColorTransform" => 0 })) }, jpeg_with_exif()),
            ("last_of_an_array", |d| dictionary! { "ColorSpace" => name("DeviceRGB"), "Filter" => vec![name("FlateDecode"), name("DCTDecode")],
                "DecodeParms" => vec![Object::Null, Object::Reference(d.add_object(dictionary! { "ColorTransform" => 0 }))] }, deflated(&jpeg_with_exif())),
            ("value_by_reference", |d| dictionary! { "ColorSpace" => name("DeviceRGB"), "Filter" => name("DCTDecode"),
                "DecodeParms" => dictionary! { "ColorTransform" => Object::Reference(d.add_object(0)) } }, jpeg_with_exif()),
        ];
        let mut wrong = Vec::new();
        for (case, build, stored) in builds {
            let (bytes, id) = pdf_with_picture(1, 612, build, stored);
            let out = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{case}: {e}"));
            let doc = Document::load_mem(&out.data).unwrap();
            let stream = doc.get_object(id).unwrap().as_stream().unwrap();
            let transform = stream.dict.get(b"DecodeParms").ok()
                .and_then(|p| doc.dereference(p).ok()).and_then(|(_, p)| p.as_dict().ok())
                .and_then(|p| p.get(b"ColorTransform").ok()).and_then(|t| doc.dereference(t).ok()).and_then(|(_, t)| t.as_i64().ok());
            if stream.content != SCAN_ONLY || transform != Some(0) {
                wrong.push(format!("{case}: /DecodeParms {:?}", stream.dict.get(b"DecodeParms").ok()));
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// A stream of data a fixture adds, and the entries the page and the
    /// catalog get to name it.
    type Placed = (ObjectId, lopdf::Dictionary, lopdf::Dictionary);
    type Place = fn(&mut Document) -> Placed;

    /// A one-page PDF holding the stream `place` adds, its page drawing
    /// `PLAIN_CONTENT` or, with `drawn`, that stream as its /Contents.
    fn holding_data(place: Place, drawn: bool) -> Vec<u8> {
        let mut doc = Document::with_version("1.7");
        let (data, mut page, entries) = place(&mut doc);
        let contents = if drawn { data } else { doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! {}, PLAIN_CONTENT.to_vec()))) };
        page.set("Contents", Object::Reference(contents));
        one_page(&mut doc, page, dictionary! { "MediaBox" => rect(612, 792) });
        let root = doc.trailer.get(b"Root").unwrap().as_reference().unwrap();
        let catalog = doc.get_object_mut(root).unwrap().as_dict_mut().unwrap();
        for (key, value) in entries.iter() {
            catalog.set(key.clone(), value.clone());
        }
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    /// Each stream of data, holding what an inline JPEG opens with, does
    /// not refuse Strip in the place it holds data, and does when the same
    /// stream is also a page's content.
    fn data_read_only_when_drawn(cases: &[(&str, Place)]) {
        let mut wrong = Vec::new();
        for (case, place) in cases {
            if let Err(e) = rewrite(&holding_data(*place, false), Mode::Strip, 0.0, 0.0, 0, None) {
                wrong.push(format!("{case}: refused: {e}"));
            }
            if rewrite(&holding_data(*place, true), Mode::Strip, 0.0, 0.0, 0, None).is_ok() {
                wrong.push(format!("{case}: drawn as page content, Strip reported success"));
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// XFA packets with a logo in base64, where `BI/` falls in the text, and
    /// text that reads as an inline JPEG's dictionary.
    const XFA_WITH_BASE64: &[u8] =
        b"<?xml version=\"1.0\"?><template><field><value><image contentType=\"image/png\">iVBORw0KGgoAAAANSUhEUgABI/W8AAAAfFcSJAAAA</image></value><toolTip>BI /W 1 /F /DCT ID</toolTip></field></template>";

    fn xfa_stream(doc: &mut Document) -> ObjectId {
        doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! {}, XFA_WITH_BASE64.to_vec())))
    }

    /// An AcroForm's /XFA holds XML that viewers parse as XML, never as
    /// content; LiveCycle and AEM forms embed pictures in it as base64, whose
    /// alphabet holds B, I and /. Such a form was refused.
    #[test]
    fn an_xfa_form_is_not_read_as_content_unless_drawn() {
        data_read_only_when_drawn(&[
            ("xfa_stream", |d| {
                let xfa = xfa_stream(d);
                (xfa, dictionary! {}, dictionary! { "AcroForm" => dictionary! { "Fields" => Object::Array(vec![]), "XFA" => Object::Reference(xfa) } })
            }),
            ("xfa_array_of_packets", |d| {
                let (preamble, template) = (d.add_object(Object::Stream(lopdf::Stream::new(dictionary! {}, b"<xdp:xdp>".to_vec()))), xfa_stream(d));
                let packets = vec![Object::string_literal("preamble"), Object::Reference(preamble), Object::string_literal("template"), Object::Reference(template)];
                (template, dictionary! {}, dictionary! { "AcroForm" => dictionary! { "Fields" => Object::Array(vec![]), "XFA" => packets } })
            }),
            ("xfa_array_and_form_by_reference", |d| {
                let template = xfa_stream(d);
                let packets = d.add_object(vec![Object::string_literal("template"), Object::Reference(template)]);
                let form = d.add_object(dictionary! { "Fields" => Object::Array(vec![]), "XFA" => Object::Reference(packets) });
                (template, dictionary! {}, dictionary! { "AcroForm" => Object::Reference(form) })
            }),
        ]);
    }

    /// Mesh vertex data that holds an inline JPEG's dictionary.
    const MESH_DATA: &[u8] = b"\x00\x10\x7f\x03 BI /W 1 /F /DCT ID \x01\x02\xfe\x80";

    fn mesh_shading(doc: &mut Document, kind: Object) -> Placed {
        let shading = doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! {
            "ShadingType" => kind, "ColorSpace" => name("DeviceRGB"), "BitsPerCoordinate" => 8, "BitsPerComponent" => 8,
            "BitsPerFlag" => 8, "VerticesPerRow" => 2, "Decode" => vec![0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()],
        }, MESH_DATA.to_vec())));
        (shading, dictionary! { "Resources" => dictionary! { "Shading" => dictionary! { "Sh0" => Object::Reference(shading) } } }, dictionary! {})
    }

    /// Shadings of types 4 to 7 are streams of binary vertex data, often
    /// megabytes, written by matplotlib, cairo, Illustrator and Mathematica.
    #[test]
    fn a_mesh_shading_is_not_read_as_content_unless_drawn() {
        data_read_only_when_drawn(&[
            ("free_form_triangles", |d| mesh_shading(d, 4.into())),
            ("lattice_triangles", |d| mesh_shading(d, 5.into())),
            ("coons_patches", |d| mesh_shading(d, 6.into())),
            ("tensor_patches", |d| mesh_shading(d, 7.into())),
            ("type_by_reference", |d| {
                let kind = d.add_object(6);
                mesh_shading(d, Object::Reference(kind))
            }),
        ]);
    }

    fn data_stream(doc: &mut Document, dict: lopdf::Dictionary) -> ObjectId {
        doc.add_object(Object::Stream(lopdf::Stream::new(dict, MESH_DATA.to_vec())))
    }

    fn halftone(doc: &mut Document, kind: i64) -> Placed {
        let screen = data_stream(doc, dictionary! { "Type" => name("Halftone"), "HalftoneType" => kind, "Width" => 4, "Height" => 4,
            "Width2" => 2, "Height2" => 2, "Xsquare" => 2, "Ysquare" => 2 });
        let state = doc.add_object(dictionary! { "Type" => name("ExtGState"), "HT" => Object::Reference(screen) });
        (screen, dictionary! { "Resources" => dictionary! { "ExtGState" => dictionary! { "GS0" => Object::Reference(state) } } }, dictionary! {})
    }

    /// 3D artwork, sounds, threshold-array halftones and the certificates,
    /// OCSP responses, CRLs and timestamps of a document security store are
    /// binary data, never content.
    #[test]
    fn three_d_sound_halftone_and_validation_data_are_not_read_as_content_unless_drawn() {
        data_read_only_when_drawn(&[
            ("three_d_artwork", |d| {
                let art = data_stream(d, dictionary! { "Type" => name("3D"), "Subtype" => name("U3D") });
                let annot = d.add_object(dictionary! { "Type" => name("Annot"), "Subtype" => name("3D"), "Rect" => rect(10, 10), "3DD" => Object::Reference(art) });
                (art, dictionary! { "Annots" => vec![Object::Reference(annot)] }, dictionary! {})
            }),
            ("typed_sound", |d| {
                let sound = data_stream(d, dictionary! { "Type" => name("Sound"), "R" => 8000 });
                (sound, dictionary! { "SQUINTSound" => Object::Reference(sound) }, dictionary! {})
            }),
            ("sound_of_an_annotation", |d| {
                let sound = data_stream(d, dictionary! { "R" => 8000 });
                let annot = d.add_object(dictionary! { "Type" => name("Annot"), "Subtype" => name("Sound"), "Rect" => rect(10, 10), "Sound" => Object::Reference(sound) });
                (sound, dictionary! { "Annots" => vec![Object::Reference(annot)] }, dictionary! {})
            }),
            ("halftone_type_6", |d| halftone(d, 6)),
            ("halftone_type_10", |d| halftone(d, 10)),
            ("halftone_type_16", |d| halftone(d, 16)),
            ("security_store_certificate", |d| {
                let cert = data_stream(d, dictionary! {});
                (cert, dictionary! {}, dictionary! { "DSS" => dictionary! { "Certs" => vec![Object::Reference(cert)] } })
            }),
            ("security_store_ocsp_and_crl", |d| {
                let (ocsp, crl) = (data_stream(d, dictionary! {}), data_stream(d, dictionary! {}));
                let store = d.add_object(dictionary! { "OCSPs" => vec![Object::Reference(ocsp)], "CRLs" => vec![Object::Reference(crl)] });
                (crl, dictionary! {}, dictionary! { "DSS" => Object::Reference(store) })
            }),
            ("security_store_validation_entry", |d| {
                let (cert, stamp) = (data_stream(d, dictionary! {}), data_stream(d, dictionary! {}));
                let certs = d.add_object(vec![Object::Reference(cert)]);
                let entry = d.add_object(dictionary! { "Cert" => Object::Reference(certs), "TS" => Object::Reference(stamp) });
                let store = dictionary! { "VRI" => dictionary! { "0A1B2C" => Object::Reference(entry) } };
                (cert, dictionary! {}, dictionary! { "DSS" => store })
            }),
        ]);
    }

    /// LZW codes of the widths given, packed most significant bit first.
    fn lzw_packed(codes: &[(usize, usize)]) -> Vec<u8> {
        let bits: Vec<bool> = codes.iter().flat_map(|&(code, width)| (0..width).rev().map(move |b| (code >> b) & 1 == 1)).collect();
        bits.chunks(8).map(|byte| byte.iter().enumerate().fold(0u8, |acc, (k, &bit)| acc | (u8::from(bit) << (7 - k)))).collect()
    }

    /// `data` LZW-coded with no clear code at all: once the table holds
    /// 4096 codes it stops growing and the codes stay 12 bits wide. Each
    /// code's width is the one a reader holds when it comes to it.
    fn lzw_without_clears(data: &[u8], early: usize) -> Vec<(usize, usize)> {
        let mut table: std::collections::HashMap<Vec<u8>, usize> = std::collections::HashMap::new();
        let mut codes = Vec::new();
        let mut width = 9;
        let mut emit = |codes: &mut Vec<(usize, usize)>, code: usize| {
            codes.push((code, width));
            let read_table = (codes.len() - 1).min(4096 - 258);
            if width < 12 && 258 + read_table + early >= 1 << width {
                width += 1;
            }
        };
        let mut word: Vec<u8> = Vec::new();
        for &byte in data {
            let longer = [&word[..], &[byte]].concat();
            if longer.len() == 1 || table.contains_key(&longer) {
                word = longer;
                continue;
            }
            emit(&mut codes, if word.len() == 1 { usize::from(word[0]) } else { table[&word] });
            if 258 + table.len() < 4096 {
                table.insert(longer, 258 + table.len());
            }
            word = vec![byte];
        }
        emit(&mut codes, if word.len() == 1 { usize::from(word[0]) } else { table[&word] });
        emit(&mut codes, 257);
        codes
    }

    /// The end of LZW data where a code would start, with only zero bits
    /// left, ends it as an end-of-data code does: pdf.js and MuPDF stop
    /// there. An invalid code, a first code after a clear that the table
    /// does not hold, bits that are not padding, and anything but white
    /// space after an end-of-data code are still refused.
    #[test]
    fn lzw_ends_where_its_data_does() {
        let text = b"q 1 0 0 1 0 0 cm 0 0 10 10 re f Q".to_vec();
        let literal = |data: &[u8]| -> Vec<(usize, usize)> { data.iter().map(|b| (usize::from(*b), 9)).collect() };
        let clear = [(256usize, 9usize)];
        let cut = lzw_packed(&[&clear[..], &literal(&text)].concat());
        assert_eq!(lzw_whole(&cut, 1, MAX_DECODED).as_deref(), Some(&text[..]), "data cut after its last code");
        let ended = lzw_packed(&[&clear[..], &literal(&text), &[(257, 9)]].concat());
        assert_ne!((clear.len() + text.len() + 1) * 9 % 8, 0, "test premise: the end-of-data code ends inside a byte");
        assert_eq!(lzw_whole(&[&ended[..], b"\r\n"].concat(), 1, MAX_DECODED).as_deref(), Some(&text[..]), "end-of-data code, then white space");
        let mut state = 0x2545_F491u32;
        let long: Vec<u8> = (0..60_000).map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            b"q Q cm re f BT ET Tj "[(state >> 24) as usize % 21]
        }).collect();
        for early in [0, 1] {
            let codes = lzw_without_clears(&long, early);
            assert!(codes.iter().filter(|(_, width)| *width == 12).count() > 4096, "test premise: the table fills and coding goes on");
            assert_eq!(lzw_whole(&lzw_packed(&codes), early, MAX_DECODED).as_deref(), Some(&long[..]), "EarlyChange {early}: a full table with no clear code");
        }
        let refused: [(&str, Vec<u8>); 4] = [
            ("garbage_after_the_end", [&ended[..], b"x"].concat()),
            ("an_invalid_code", lzw_packed(&[&clear[..], &literal(b"q"), &[(400, 9)], &literal(b" Q")].concat())),
            ("a_first_code_the_table_does_not_hold", lzw_packed(&[&clear[..], &[(258, 9)], &literal(b"q Q")].concat())),
            ("bits_left_that_are_not_padding", {
                let mut dirty = cut.clone();
                *dirty.last_mut().unwrap() |= 1;
                dirty
            }),
        ];
        assert_ne!(cut.len() * 8 - (clear.len() + text.len()) * 9, 0, "test premise: the cut data ends in padding bits");
        for (case, stored) in refused {
            assert_eq!(lzw_whole(&stored, 1, MAX_DECODED), None, "{case}");
        }
    }

    /// An attached file is never read or changed, in any mode, even when its
    /// stream names a JPEG or JPEG 2000 filter or calls itself a picture.
    #[test]
    fn an_attached_file_stored_as_a_picture_is_not_changed() {
        let jpx = jp2_with(&[jp2_box_bytes(b"xml ", b"<exif:GPSLatitude>SQUINT-CANARY-GPS</exif:GPSLatitude>")], &codestream(&[], &[]));
        let cases: [(&str, lopdf::Dictionary, Vec<u8>); 4] = [
            ("typed_jpeg", dictionary! { "Type" => name("EmbeddedFile"), "Filter" => name("DCTDecode") }, jpeg_with_exif()),
            ("untyped_jpeg", dictionary! { "Filter" => name("DCTDecode") }, jpeg_with_exif()),
            ("jpeg_2000", dictionary! { "Type" => name("EmbeddedFile"), "Filter" => name("JPXDecode") }, jpx),
            ("calling_itself_a_picture", dictionary! { "Type" => name("EmbeddedFile"), "Subtype" => name("Image"), "Width" => 128, "Height" => 128,
                "ColorSpace" => name("DeviceRGB"), "BitsPerComponent" => 8, "Filter" => name("DCTDecode") }, with_exif(&noise_jpeg(3, 128))),
        ];
        let mut wrong = Vec::new();
        for (case, dict, body) in cases {
            let mut file = None;
            let bytes = pdf_with_filespecs(|d| {
                let id = d.add_object(Object::Stream(lopdf::Stream::new(dict.clone(), body.clone())));
                file = Some(id);
                vec![filespec(d, dictionary! { "F" => Object::Reference(id) })]
            });
            let file = file.unwrap();
            let before = stream_in(&bytes, file);
            for mode in [Mode::Strip, Mode::Fast, Mode::Quality] {
                match rewrite(&bytes, mode, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)) {
                    Err(e) => wrong.push(format!("{case}: {mode:?}: {e}")),
                    Ok(out) => {
                        let after = stream_in(&out.data, file);
                        if after.content != body || format!("{:?}", after.dict) != format!("{:?}", before.dict) {
                            wrong.push(format!("{case}: {mode:?} changed the attached file, {} bytes to {}", body.len(), after.content.len()));
                        }
                    }
                }
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// An ICC profile's /N may be given by reference, and a picture tagged
    /// with such a profile is still re-encoded.
    #[test]
    fn fast_reads_a_profiles_component_count_given_by_reference() {
        let (bytes, id) = pdf_with_picture(128, 612, |d| {
            let count = d.add_object(3);
            let profile = d.add_object(Object::Stream(lopdf::Stream::new(dictionary! { "N" => Object::Reference(count) }, vec![])));
            dictionary! { "ColorSpace" => vec![name("ICCBased"), Object::Reference(profile)], "Filter" => name("DCTDecode") }
        }, noise_jpeg(3, 128));
        let out = rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out.images_rewritten, 1, "the picture was not re-encoded");
        assert!(stream_in(&out.data, id).content != noise_jpeg(3, 128), "the stream did not change");
    }

    /// Samples for a 128 by 128 test picture: red rises left to right, green
    /// top to bottom, blue stays low, each with a little noise so that the
    /// lossless JPEG 2000 file is larger than a JPEG of it. One component
    /// takes the red ramp. `flat` gives one colour throughout.
    fn jpx_samples(components: usize, flat: bool) -> Vec<u8> {
        let mut state = 0x9E37_79B9u32;
        let mut out = Vec::with_capacity(128 * 128 * components);
        for y in 0..128u32 {
            for x in 0..128u32 {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                let noise = if flat { 0 } else { (state >> 28) as u8 };
                let ramps = if flat { [90, 90, 90] } else { [(x + 40) as u8, (y + 40) as u8, 20] };
                out.extend(ramps[..components].iter().map(|v| v + noise));
            }
        }
        out
    }

    /// A lossless JPEG 2000 codestream of 128 by 128 samples.
    fn jpx_codestream(samples: &[u8], components: u16, bit_depth: u8) -> Vec<u8> {
        let samples = j2k::J2kLosslessSamples { data: samples, width: 128, height: 128, components, bit_depth, signed: false };
        j2k::encode_j2k_lossless(samples, &j2k::J2kLosslessEncodeOptions::default()).unwrap_or_else(|e| panic!("{e}")).codestream
    }

    /// The parts of a JP2 file a test may vary: what `ihdr` says, the body of
    /// `colr`, boxes added to the header and to the top level, the codestream.
    struct Jp2 {
        components: u16,
        depth: u8,
        colr: Vec<u8>,
        header_extra: Vec<Vec<u8>>,
        top_extra: Vec<Vec<u8>>,
        codestream: Vec<u8>,
    }

    impl Jp2 {
        /// Three eight-bit sRGB components, or one of greyscale, over the
        /// noisy test picture.
        fn plain(components: u16) -> Self {
            let colr = vec![1, 0, 0, 0, 0, 0, if components == 3 { 16 } else { 17 }];
            let codestream = jpx_codestream(&jpx_samples(usize::from(components), false), components, 8);
            Jp2 { components, depth: 7, colr, header_extra: Vec::new(), top_extra: Vec::new(), codestream }
        }

        fn bytes(&self) -> Vec<u8> {
            self.bytes_with_header_order(false)
        }

        /// With `extra_first`, the extra header boxes come before `ihdr`
        /// and no `colr` of this file's own is written.
        fn bytes_with_header_order(&self, extra_first: bool) -> Vec<u8> {
            let mut ihdr = [128u32.to_be_bytes(), 128u32.to_be_bytes()].concat();
            ihdr.extend(self.components.to_be_bytes());
            ihdr.extend([self.depth, 7, 0, 0]);
            let header = if extra_first {
                [self.header_extra.concat(), jp2_box_bytes(b"ihdr", &ihdr)].concat()
            } else {
                [jp2_box_bytes(b"ihdr", &ihdr), jp2_box_bytes(b"colr", &self.colr), self.header_extra.concat()].concat()
            };
            let mut file = b"\x00\x00\x00\x0cjP  \r\n\x87\n".to_vec();
            file.extend(jp2_box_bytes(b"ftyp", b"jp2 \x00\x00\x00\x00jp2 "));
            file.extend(jp2_box_bytes(b"jp2h", &header));
            file.extend(self.top_extra.concat());
            file.extend(jp2_box_bytes(b"jp2c", &self.codestream));
            file
        }
    }

    fn jpx_pdf(entries: impl FnOnce(&mut Document) -> lopdf::Dictionary, content: Vec<u8>) -> (Vec<u8>, ObjectId) {
        pdf_with_picture(
            128,
            612,
            |doc| {
                let mut dict = dictionary! { "Filter" => name("JPXDecode") };
                dict.extend(&entries(doc));
                dict
            },
            content,
        )
    }

    /// The mean difference between a decoded picture and interleaved RGB.
    fn mean_difference(image: &Image, rgb: &[u8]) -> f64 {
        let total: u64 = image.pixels.iter().flatten().zip(rgb).map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
        total as f64 / rgb.len() as f64
    }

    /// A scanner's JPEG 2000 page comes back as a JPEG showing the same
    /// picture, channel for channel, and its dictionary describes a JPEG.
    #[test]
    fn a_jpeg_2000_picture_is_reencoded_as_a_jpeg_of_the_same_picture() {
        let source = jpx_samples(3, false);
        let jp2 = Jp2::plain(3).bytes();
        for mode in [Mode::Fast, Mode::Quality] {
            let (bytes, id) = jpx_pdf(|_| dictionary! { "ColorSpace" => name("DeviceRGB"), "SMaskInData" => 0 }, jp2.clone());
            let out = rewrite(&bytes, mode, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(out.images_rewritten, 1, "{mode:?}: the picture was not re-encoded");
            let after = stream_in(&out.data, id);
            assert!(after.content.len() < jp2.len(), "{mode:?}: the picture grew");
            assert_eq!(after.dict.get(b"Filter").and_then(Object::as_name).ok(), Some(&b"DCTDecode"[..]), "{mode:?}");
            assert_eq!(after.dict.get(b"ColorSpace").and_then(Object::as_name).ok(), Some(&b"DeviceRGB"[..]), "{mode:?}");
            assert_eq!(after.dict.get(b"BitsPerComponent").and_then(Object::as_i64).ok(), Some(8), "{mode:?}");
            for side in [&b"Width"[..], b"Height"] {
                assert_eq!(after.dict.get(side).and_then(Object::as_i64).ok(), Some(128), "{mode:?}");
            }
            assert!(!after.dict.has(b"SMaskInData"), "{mode:?}: /SMaskInData describes JPEG 2000 data");
            let decoded = Image::decode(&after.content).unwrap_or_else(|e| panic!("{mode:?}: {e}"));
            assert_eq!((decoded.width, decoded.height), (128, 128), "{mode:?}");
            let difference = mean_difference(&decoded, &source);
            assert!(difference < 8.0, "{mode:?}: the JPEG is not the picture, mean difference {difference}");
        }
    }

    /// One grey component comes back as three equal channels in DeviceRGB,
    /// as a grey picture stored any other way does.
    #[test]
    fn a_grey_jpeg_2000_picture_is_reencoded_as_three_channels() {
        let grey = jpx_samples(1, false);
        let source: Vec<u8> = grey.iter().flat_map(|&v| [v, v, v]).collect();
        let (bytes, id) = jpx_pdf(|_| dictionary! { "ColorSpace" => name("DeviceGray") }, Jp2::plain(1).bytes());
        let out = rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out.images_rewritten, 1, "the picture was not re-encoded");
        let after = stream_in(&out.data, id);
        assert_eq!(after.dict.get(b"ColorSpace").and_then(Object::as_name).ok(), Some(&b"DeviceRGB"[..]));
        let decoded = Image::decode(&after.content).unwrap_or_else(|e| panic!("{e}"));
        let difference = mean_difference(&decoded, &source);
        assert!(difference < 8.0, "the JPEG is not the picture, mean difference {difference}");
    }

    /// A metadata box beside the picture, and a resolution box in its
    /// header, do not stop the re-encode.
    #[test]
    fn a_jpeg_2000_picture_may_carry_metadata_and_a_resolution() {
        let mut jp2 = Jp2::plain(3);
        jp2.top_extra = vec![jp2_box_bytes(b"xml ", b"<x/>")];
        jp2.header_extra = vec![jp2_box_bytes(b"res ", &jp2_box_bytes(b"resc", &[0, 150, 0, 1, 0, 150, 0, 1, 0, 0]))];
        let (bytes, id) = jpx_pdf(|_| dictionary! { "ColorSpace" => name("DeviceRGB") }, jp2.bytes());
        let out = rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out.images_rewritten, 1, "the picture was not re-encoded");
        assert_eq!(stream_in(&out.data, id).dict.get(b"Filter").and_then(Object::as_name).ok(), Some(&b"DCTDecode"[..]));
    }

    /// JPEG 2000 pictures that are left with the bytes they arrived with:
    /// the dictionary or the file says something a three-channel JPEG would
    /// make untrue, readers differ on what the components are, or the
    /// decoder does not return what the header promised.
    fn untouched_jpx_fixtures() -> Vec<(&'static str, Vec<u8>, ObjectId, Vec<u8>)> {
        let rgb = || dictionary! { "ColorSpace" => name("DeviceRGB") };
        let plain = Jp2::plain(3).bytes();
        let grey = Jp2::plain(1).bytes();
        let sixteen: Vec<u8> = jpx_samples(3, false).iter().flat_map(|&v| [v, v]).collect();
        let sixteen = jpx_codestream(&sixteen, 3, 16);
        let varied = |change: &dyn Fn(&mut Jp2)| {
            let mut jp2 = Jp2::plain(3);
            change(&mut jp2);
            jp2.bytes()
        };
        let mut fixtures: Vec<(&'static str, Vec<u8>, ObjectId, Vec<u8>)> = Vec::new();
        let mut add = |label, entries: &dyn Fn(&mut Document) -> lopdf::Dictionary, content: Vec<u8>| {
            let (bytes, id) = jpx_pdf(entries, content.clone());
            fixtures.push((label, bytes, id, content));
        };
        add("decode_parms", &|_| dictionary! { "ColorSpace" => name("DeviceRGB"), "DecodeParms" => dictionary! {} }, plain.clone());
        add("decode_params", &|_| dictionary! { "ColorSpace" => name("DeviceRGB"), "DecodeParams" => dictionary! {} }, plain.clone());
        add("alpha_in_the_data", &|_| dictionary! { "ColorSpace" => name("DeviceRGB"), "SMaskInData" => 1 }, plain.clone());
        add("no_colour_space", &|_| dictionary! {}, plain.clone());
        add("cmyk_dictionary", &|_| dictionary! { "ColorSpace" => name("DeviceCMYK") }, plain.clone());
        add("grey_dictionary_over_three_components", &|_| dictionary! { "ColorSpace" => name("DeviceGray") }, plain.clone());
        add("rgb_dictionary_over_one_component", &|_| rgb(), grey.clone());
        add("one_channel_profile", &|doc| dictionary! { "ColorSpace" => icc(doc, 1) }, grey);
        add("three_channel_profile", &|doc| dictionary! { "ColorSpace" => icc(doc, 3) }, plain.clone());
        add("width_differs", &|_| dictionary! { "ColorSpace" => name("DeviceRGB"), "Width" => 120 }, plain);
        add("height_differs", &|_| dictionary! { "ColorSpace" => name("DeviceRGB"), "Height" => 120 }, Jp2::plain(3).bytes());
        add("sycc", &|_| rgb(), varied(&|j| j.colr[6] = 18));
        add("embedded_profile", &|_| rgb(), varied(&|j| j.colr = [&[2u8, 0, 0][..], &[0; 128]].concat()));
        add("two_colour_boxes", &|_| rgb(), varied(&|j| j.header_extra = vec![jp2_box_bytes(b"colr", &[1, 0, 0, 0, 0, 0, 16])]));
        add("sixteen_bits", &|_| rgb(), varied(&|j| (j.depth, j.codestream) = (15, sixteen.clone())));
        add("sixteen_bits_under_an_eight_bit_header", &|_| rgb(), varied(&|j| j.codestream = sixteen.clone()));
        add("one_component_under_a_three_component_header", &|_| rgb(), varied(&|j| j.codestream = Jp2::plain(1).codestream));
        // Three colour channels, the first and third exchanged.
        let exchanged = [&[0u8, 3][..], &[0, 0, 0, 0, 0, 3], &[0, 1, 0, 0, 0, 2], &[0, 2, 0, 0, 0, 1]].concat();
        add("channel_definitions", &|_| rgb(), varied(&|j| j.header_extra = vec![jp2_box_bytes(b"cdef", &exchanged)]));
        let one_named_srgb = Jp2 { colr: vec![1, 0, 0, 0, 0, 0, 16], ..Jp2::plain(1) };
        add("one_component_named_srgb", &|_| rgb(), one_named_srgb.bytes());
        add("palette", &|_| rgb(), varied(&|j| j.header_extra = vec![jp2_box_bytes(b"pclr", &[0, 1, 3, 7, 7, 7, 0, 0, 0])]));
        add("depth_per_component", &|_| rgb(), varied(&|j| j.header_extra = vec![jp2_box_bytes(b"bpcc", &[7, 7, 7])]));
        add("reader_requirements", &|_| rgb(), varied(&|j| j.top_extra = vec![jp2_box_bytes(b"rreq", &[1, 0, 0, 0, 0])]));
        add("unknown_box", &|_| rgb(), varied(&|j| j.top_extra = vec![jp2_box_bytes(b"zzzz", b"?")]));
        add("two_codestreams", &|_| rgb(), varied(&|j| j.top_extra = vec![jp2_box_bytes(b"jp2c", &j.codestream.clone())]));
        add("codestream_cut_short", &|_| rgb(), varied(&|j| j.codestream.truncate(60)));
        add("bare_codestream", &|_| rgb(), Jp2::plain(3).codestream);
        // The file type box is the 20 bytes after the 12 of the signature.
        let whole = Jp2::plain(3).bytes();
        add("no_file_type", &|_| rgb(), [&whole[..12], &whole[32..]].concat());
        add("two_file_types", &|_| rgb(), [&whole[..32], &whole[12..]].concat());
        add("jpx_brand", &|_| rgb(), [&whole[..20], b"jpx ", &whole[24..]].concat());
        let colour_first = Jp2 { header_extra: vec![jp2_box_bytes(b"colr", &[1, 0, 0, 0, 0, 0, 16])], colr: Vec::new(), ..Jp2::plain(3) };
        add("colour_before_the_header_box", &|_| rgb(), colour_first.bytes_with_header_order(true));
        add("extended_capabilities", &|_| rgb(), varied(&|j| j.codestream[6] = 0x80));
        add("offset_from_the_origin", &|_| rgb(), varied(&|j| {
            // The far corner and the offset both moved by eight: still 128 across.
            j.codestream[8..12].copy_from_slice(&136u32.to_be_bytes());
            j.codestream[16..20].copy_from_slice(&8u32.to_be_bytes());
        }));
        let header_at = whole.windows(4).position(|w| w == b"jp2h").unwrap() - 4;
        let codestream_at = whole.windows(4).position(|w| w == b"jp2c").unwrap() - 4;
        let reordered = [&whole[..header_at], &whole[codestream_at..], &whole[header_at..codestream_at]].concat();
        add("codestream_before_the_header", &|_| rgb(), reordered);
        // The second component registered half a sample to the right.
        let registration = [&[0xFFu8, 0x63, 0, 14][..], &[0, 0, 0, 0], &[0x80, 0, 0, 0], &[0, 0, 0, 0]].concat();
        add("component_registration", &|_| rgb(), varied(&|j| {
            let after_siz = 4 + usize::from(u16::from_be_bytes([j.codestream[4], j.codestream[5]]));
            j.codestream.splice(after_siz..after_siz, registration.clone());
        }));
        add("flat_picture_a_jpeg_would_enlarge", &|_| rgb(), varied(&|j| j.codestream = jpx_codestream(&jpx_samples(3, true), 3, 8)));
        fixtures
    }

    #[test]
    fn jpeg_2000_pictures_squint_cannot_vouch_for_are_left_alone() {
        let mut wrong = Vec::new();
        for (label, bytes, id, content) in untouched_jpx_fixtures() {
            let out = match rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)) {
                Ok(out) => out,
                Err(e) => {
                    wrong.push(format!("{label}: the document was refused: {e}"));
                    continue;
                }
            };
            let after = stream_in(&out.data, id);
            if out.images_rewritten != 0 || after.content != content {
                wrong.push(format!("{label}: the picture was changed"));
            }
            if after.dict.get(b"Filter").and_then(Object::as_name).ok() != Some(&b"JPXDecode"[..]) {
                wrong.push(format!("{label}: the filter is no longer JPXDecode"));
            }
        }
        assert!(wrong.is_empty(), "\n{}", wrong.join("\n"));
    }

    /// The filter may be written as a one-element array.
    #[test]
    fn a_jpeg_2000_filter_written_as_an_array_is_read() {
        let filter = Object::Array(vec![name("JPXDecode")]);
        let entries = |_: &mut Document| dictionary! { "ColorSpace" => name("DeviceRGB"), "Filter" => filter.clone() };
        let (bytes, id) = pdf_with_picture(128, 612, entries, Jp2::plain(3).bytes());
        let out = rewrite(&bytes, Mode::Fast, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out.images_rewritten, 1, "the picture was not re-encoded");
        assert_eq!(stream_in(&out.data, id).dict.get(b"Filter").and_then(Object::as_name).ok(), Some(&b"DCTDecode"[..]));
    }

    /// Strip leaves a JPEG 2000 picture's codestream as it is.
    #[test]
    fn strip_does_not_reencode_a_jpeg_2000_picture() {
        let jp2 = Jp2::plain(3).bytes();
        let (bytes, id) = jpx_pdf(|_| dictionary! { "ColorSpace" => name("DeviceRGB") }, jp2.clone());
        let out = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        let after = stream_in(&out.data, id);
        assert_eq!(after.dict.get(b"Filter").and_then(Object::as_name).ok(), Some(&b"JPXDecode"[..]));
        assert_eq!(after.content, jp2);
    }
}
