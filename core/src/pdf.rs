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

use std::collections::{BTreeMap, BTreeSet};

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

/// A ceiling on what one decompressed image may occupy.
///
/// A stream declares its own decompressed length and a file may declare
/// anything. `lopdf` will honour the declaration, so the limit is given here
/// rather than discovered when the machine starts swapping.
const MAX_IMAGE_BYTES: usize = 512 * 1024 * 1024;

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
    attached_streams(doc).0
}

/// The number of files attached to the document (`attachment_count`), and
/// every stream an /EF the trailer reaches names. A filespec nothing reaches
/// leaves with Strip's prune, so the streams it names are not attachments.
fn attached_streams(doc: &Document) -> (usize, BTreeSet<ObjectId>) {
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
    (files, counted)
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
/// `CCITTFaxDecode` is one bit per pixel, which is what a fax-mode scan of text
/// produces; a JPEG of it is both larger and worse. `JPXDecode` is JPEG 2000,
/// which nothing in this tree can read. Both are left exactly as they are.
fn is_untouchable_filter(name: &[u8]) -> bool {
    matches!(name, b"CCITTFaxDecode" | b"JPXDecode" | b"JBIG2Decode")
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
/// CMYK is left alone deliberately. Converting it to RGB without honouring the
/// profile changes the colours, and this module has no colour management.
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
            match dict.get(b"N").ok()?.as_i64().ok()? {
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

    match filter {
        // Once any filter before it is undone, the stream is a JPEG exactly
        // as it would be on disk, so it goes through the same decoder every
        // other JPEG here does.
        Some(b"DCTDecode") => Image::decode(&format_bytes(doc, stream)?).ok(),
        // Raw samples, possibly deflated. Only the two colour spaces a scanner
        // produces are read; anything indexed, separated or in a colour space
        // this cannot name is left alone rather than guessed at.
        None | Some(b"FlateDecode") | Some(b"LZWDecode") | Some(b"RunLengthDecode") => {
            if stream.dict.get(b"BitsPerComponent").ok()?.as_i64().ok()? != 8 {
                return None;
            }
            let components = colour_components(doc, stream.dict.get(b"ColorSpace").ok()?)?;
            let raw = stream.decompressed_content_with_limit(MAX_IMAGE_BYTES).ok()?;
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

/// Streams whose last filter has another filter before it.
fn under_other_filters(doc: &Document) -> BTreeSet<ObjectId> {
    doc.objects
        .iter()
        .filter(|(_, o)| o.as_stream().is_ok_and(|s| filter_names(doc, &s.dict).is_some_and(|f| f.len() > 1)))
        .map(|(id, _)| *id)
        .collect()
}

/// Inline-image abbreviations (ISO 32000-1 Table 93) that pdf.js reads on
/// any image ahead of the full name: those of the entries a re-encoding
/// sets or removes, and of /Decode and /ImageMask.
const ABBREVIATIONS: [&[u8]; 8] = [b"BPC", b"CS", b"D", b"DP", b"F", b"H", b"IM", b"W"];

/// Whether a picture re-encoded as an RGB or grey JPEG is drawn as it was:
/// its colour space is one `colour_components` reads, and it has no
/// /Decode, /ImageMask, /Mask or /SMaskInData, nor an abbreviation a viewer
/// would read in place of an entry the re-encoding sets.
fn plainly_drawn(doc: &Document, dict: &lopdf::Dictionary) -> bool {
    let space = dict.get(b"ColorSpace").ok().and_then(|s| colour_components(doc, s));
    let unplain: [&[u8]; 4] = [b"Decode", b"ImageMask", b"Mask", b"SMaskInData"];
    space.is_some() && !unplain.iter().chain(&ABBREVIATIONS).any(|key| dict.has(key))
}

/// Whether a stream's /Subtype, followed through a reference, is /Image.
fn is_image(doc: &Document, dict: &lopdf::Dictionary) -> bool {
    matches!(dict.get(b"Subtype").and_then(|s| doc.dereference(s)), Ok((_, Object::Name(n))) if n == b"Image")
}

/// The bytes a picture's last filter reads: its content with every filter
/// before the last undone (`undo_outer`). A single filter reads the content
/// as it is.
fn format_bytes<'a>(doc: &Document, stream: &'a lopdf::Stream) -> Option<std::borrow::Cow<'a, [u8]>> {
    let filters = filter_names(doc, &stream.dict)?;
    let (_, outer) = filters.split_last()?;
    if outer.is_empty() {
        return Some(std::borrow::Cow::Borrowed(&stream.content));
    }
    let mut params = filter_params(doc, &stream.dict, filters.len())?;
    params.pop();
    undo_outer(doc, &stream.content, outer, &params).map(std::borrow::Cow::Owned)
}

/// The image XObjects that carry a picture, in the order they sit in the file.
///
/// Two kinds of image are not pictures. A stencil mask (`/ImageMask true`)
/// paints a shape and is one bit per pixel. A soft mask is another image's
/// alpha channel: a reader takes it as single-channel `DeviceGray` whatever
/// its dictionary says, so handing it back as a three-channel JPEG paints the
/// wrong opacity over the picture it belongs to. Any stream another image
/// names as its `/SMask` or `/Mask` is therefore left with the bytes it
/// arrived with, however it happens to be encoded.
fn image_candidates(doc: &Document) -> Vec<ObjectId> {
    let mut masks: BTreeSet<ObjectId> = BTreeSet::new();
    let mut pictures = Vec::new();
    for (id, object) in doc.objects.iter() {
        let Ok(stream) = object.as_stream() else { continue };
        if !is_image(doc, &stream.dict) {
            continue;
        }
        for key in [&b"SMask"[..], b"Mask"] {
            if let Ok(Object::Reference(mask)) = stream.dict.get(key) {
                masks.insert(*mask);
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
    pictures.retain(|id| !masks.contains(id));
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
    drop_usage_rights(&mut doc);
    let orphaned = drop_orphaned_signatures(&mut doc, &reached, &rights);

    // Taken before the strip below, which may store such a picture bare.
    let wrapped = under_other_filters(&doc);
    let scripts = remove_scripts(&mut doc);
    let metadata_removed = orphaned
        + scripts
        + strip_document_metadata(&mut doc)
        + strip_image_metadata(&mut doc, mode == Mode::Strip)?;

    // Strip means the pixels are not touched, in a PDF as anywhere else. The
    // document's own metadata has already gone, and so has the EXIF inside its
    // JPEG pictures; their scans keep every byte they arrived with.
    if mode == Mode::Strip {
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
        if filter.as_deref().map(is_untouchable_filter).unwrap_or(false) {
            continue;
        }
        // A viewer reads /DP ahead of the /DecodeParms the re-encoding
        // removes, so it would still describe bytes that are gone. A JPEG
        // found under another filter is re-encoded only when the RGB or
        // grey JPEG it becomes is drawn the same way (`plainly_drawn`).
        if stream.dict.has(b"DP") || (wrapped.contains(&id) && !plainly_drawn(&doc, &stream.dict)) {
            continue;
        }
        let original_len = stream.content.len();
        // A space that names a profile over three components still describes
        // the samples after re-encoding, because nothing here converts colour:
        // the profile stays with the picture, which is the rule for every
        // other format. A single-component source comes back as three, and a
        // profile for one channel says nothing true about those.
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
        images_rewritten += 1;
    }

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

/// Refuse, for Strip, a document that draws a picture inline in a content
/// stream (`BI` … `ID` … `EI`, ISO 32000-1 8.9.7) under a filter that is not
/// one of the sample filters: a JPEG, JPEG 2000 or JBIG2 picture carries its
/// metadata inside the data, where nothing here reaches. The standard allows
/// only DCT among those inline, but a writer can name any filter. A content
/// stream that cannot be decoded or read to its end is refused too, since an
/// inline picture in it could not be ruled out.
///
/// The content streams are those a reader draws: a page's /Contents, a form
/// XObject (an annotation's appearance among them), a tiling pattern, and a
/// Type 3 font's glyph procedures. `lopdf`'s own content parser is not used:
/// it drops the dictionary of every inline image that has a filter.
fn refuse_inline_pictures(doc: &Document) -> Result<(), Error> {
    for id in content_streams(doc) {
        let Ok(stream) = doc.get_object(id).and_then(Object::as_stream) else { continue };
        let found = match stream.decompressed_content_with_limit(MAX_DECODED) {
            Ok(data) if !names_inline_image(&data) => continue,
            Ok(data) => inline_filter_refusal(&data),
            Err(_) => Err(()),
        };
        match found {
            Ok(None) => {}
            Ok(Some(filter)) => {
                return Err(Error::Decode(format!(
                    "a picture drawn inline in this PDF is stored as {}, which squint cannot look inside, so its metadata cannot be shown to be removed",
                    String::from_utf8_lossy(&filter)
                )))
            }
            Err(()) => {
                return Err(Error::Decode(
                    "a content stream in this PDF could not be read to its end, so a picture drawn inline in it cannot be shown to be free of metadata".into(),
                ))
            }
        }
    }
    Ok(())
}

/// Every stream the document draws as content: form XObjects and tiling
/// patterns by their own dictionaries, and whatever a /Contents, /CharProcs
/// or /AP entry anywhere in the document refers to.
fn content_streams(doc: &Document) -> BTreeSet<ObjectId> {
    let mut found = BTreeSet::new();
    for (id, object) in &doc.objects {
        match object {
            Object::Stream(s) => {
                let subtype = s.dict.get(b"Subtype").and_then(Object::as_name).ok();
                let pattern = s.dict.get(b"PatternType").and_then(Object::as_i64).ok();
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

/// Content stream operators (ISO 32000-1, Annex A) other than the three an
/// inline image is written with.
const OPERATORS: [&[u8]; 70] = [
    b"b", b"B", b"b*", b"B*", b"BDC", b"BMC", b"BT", b"BX", b"c", b"cm", b"CS", b"cs", b"d", b"d0", b"d1", b"Do",
    b"DP", b"EMC", b"ET", b"EX", b"f", b"F", b"f*", b"G", b"g", b"gs", b"h", b"i", b"j", b"J", b"K", b"k", b"l",
    b"m", b"M", b"MP", b"n", b"q", b"Q", b"re", b"RG", b"rg", b"ri", b"s", b"S", b"SC", b"sc", b"SCN", b"scn",
    b"sh", b"T*", b"Tc", b"Td", b"TD", b"Tf", b"Tj", b"TJ", b"TL", b"Tm", b"Tr", b"Ts", b"Tw", b"Tz", b"v", b"w",
    b"W", b"W*", b"y", b"'", b"\"",
];

fn is_white(b: u8) -> bool {
    matches!(b, 0 | 9 | 10 | 12 | 13 | 32)
}

fn is_delimiter(b: u8) -> bool {
    matches!(b, b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%')
}

fn is_regular(b: u8) -> bool {
    !is_white(b) && !is_delimiter(b)
}

/// Whether `data` holds `BI` as a token of its own anywhere, which every
/// inline image starts with. Without one there is nothing to parse.
fn names_inline_image(data: &[u8]) -> bool {
    data.windows(2).enumerate().any(|(i, w)| {
        w == b"BI" && (i == 0 || !is_regular(data[i - 1])) && data.get(i + 2).is_none_or(|b| !is_regular(*b))
    })
}

/// The first filter, of any inline image in a content stream, that is not
/// a sample filter; `Ok(None)` when there is none, and `Err` when the stream
/// cannot be read to its end.
///
/// Where an inline image's data ends is not recorded. It is taken to end at
/// the first `EI` between white space or delimiters after which the content
/// reads as content up to the next inline image or the end, so the bytes
/// `EI` inside the data are passed over.
fn inline_filter_refusal(data: &[u8]) -> Result<Option<Vec<u8>>, ()> {
    let mut scan = ContentScan { data, budget: data.len().saturating_mul(8).saturating_add(4096) };
    let (mut at, mut compat) = (0, 0);
    while let Some(after_bi) = scan.segment(at, &mut compat)? {
        let (filters, start) = scan.inline_dictionary(after_bi)?;
        if let Some(filter) = filters.into_iter().find(|f| !decodes_to_samples(f)) {
            return Ok(Some(filter));
        }
        at = (start..data.len().saturating_sub(1))
            .filter(|&p| {
                data[p..p + 2] == *b"EI"
                    && !is_regular(data[p - 1])
                    && data.get(p + 2).is_none_or(|b| !is_regular(*b))
            })
            .find(|&p| {
                let mut trial = compat;
                scan.segment(p + 2, &mut trial).is_ok()
            })
            .ok_or(())?
            + 2;
    }
    Ok(None)
}

/// A value an operand or an inline image's dictionary holds, as far as the
/// scan needs to know it.
enum Operand {
    Name(Vec<u8>),
    Array(Vec<Operand>),
    Other,
}

enum Token<'a> {
    Operand(Operand),
    Keyword(&'a [u8]),
}

/// A reader of content stream syntax, bounded by a number of tokens so that
/// trying where an inline image ends cannot run away.
struct ContentScan<'a> {
    data: &'a [u8],
    budget: usize,
}

impl<'a> ContentScan<'a> {
    fn skip_space(&self, mut i: usize) -> usize {
        loop {
            while self.data.get(i).is_some_and(|b| is_white(*b)) {
                i += 1;
            }
            if self.data.get(i) != Some(&b'%') {
                return i;
            }
            while self.data.get(i).is_some_and(|b| *b != b'\n' && *b != b'\r') {
                i += 1;
            }
        }
    }

    fn regular_end(&self, mut i: usize) -> usize {
        while self.data.get(i).is_some_and(|b| is_regular(*b)) {
            i += 1;
        }
        i
    }

    /// Read operators and operands from `i` up to the next `BI`, returning
    /// where its dictionary starts, or `None` at the end of the stream. An
    /// operator this does not know, outside a `BX`/`EX` section, or anything
    /// that is not content syntax, is an error.
    fn segment(&mut self, mut i: usize, compat: &mut usize) -> Result<Option<usize>, ()> {
        loop {
            i = self.skip_space(i);
            if i >= self.data.len() {
                return Ok(None);
            }
            let (token, end) = self.token(i, 0).ok_or(())?;
            i = end;
            match token {
                Token::Operand(_) => {}
                Token::Keyword(b"BI") => return Ok(Some(i)),
                Token::Keyword(b"BX") => *compat += 1,
                Token::Keyword(b"EX") => *compat = compat.saturating_sub(1),
                Token::Keyword(word) if OPERATORS.contains(&word) || (*compat > 0 && word != b"ID" && word != b"EI") => {}
                Token::Keyword(_) => return Err(()),
            }
        }
    }

    /// An inline image's dictionary from `i` to its `ID`: the filters it
    /// names, and where its data starts, after the one white-space byte that
    /// follows `ID`.
    fn inline_dictionary(&mut self, mut i: usize) -> Result<(Vec<Vec<u8>>, usize), ()> {
        let mut filters = Vec::new();
        loop {
            i = self.skip_space(i);
            let (key, end) = self.token(i, 0).ok_or(())?;
            i = end;
            let key = match key {
                Token::Keyword(b"ID") => break,
                Token::Operand(Operand::Name(key)) => key,
                _ => return Err(()),
            };
            i = self.skip_space(i);
            let (Token::Operand(value), end) = self.token(i, 0).ok_or(())? else { return Err(()) };
            i = end;
            if key == b"F" || key == b"Filter" {
                match value {
                    Operand::Name(n) => filters.push(n),
                    Operand::Array(items) => {
                        for item in items {
                            let Operand::Name(n) = item else { return Err(()) };
                            filters.push(n);
                        }
                    }
                    Operand::Other => return Err(()),
                }
            }
        }
        // `i` is just past `ID`, and the data starts one white-space byte on.
        match self.data.get(i) {
            Some(b) if is_white(*b) => Ok((filters, i + 1)),
            _ => Err(()),
        }
    }

    /// One token starting at `i`: an operand, read whole when it is an
    /// array or a dictionary, or a keyword. `None` for what is not content
    /// syntax.
    fn token(&mut self, i: usize, depth: usize) -> Option<(Token<'a>, usize)> {
        self.budget = self.budget.checked_sub(1)?;
        if depth > 32 {
            return None;
        }
        let data = self.data;
        match *data.get(i)? {
            b'/' => {
                let end = self.regular_end(i + 1);
                Some((Token::Operand(Operand::Name(data[i + 1..end].to_vec())), end))
            }
            b'(' => Some((Token::Operand(Operand::Other), self.string_end(i)?)),
            b'<' if data.get(i + 1) == Some(&b'<') => self.dictionary(i + 2, depth),
            b'<' => {
                let close = i + 1 + data[i + 1..].iter().position(|b| *b == b'>')?;
                let hex = data[i + 1..close].iter().all(|b| b.is_ascii_hexdigit() || is_white(*b));
                hex.then_some((Token::Operand(Operand::Other), close + 1))
            }
            b'[' => self.array(i + 1, depth),
            b')' | b'>' | b']' | b'{' | b'}' => None,
            _ => {
                let end = self.regular_end(i);
                let word = &data[i..end];
                let operand = is_number(word) || matches!(word, b"true" | b"false" | b"null");
                Some((if operand { Token::Operand(Operand::Other) } else { Token::Keyword(word) }, end))
            }
        }
    }

    fn array(&mut self, mut i: usize, depth: usize) -> Option<(Token<'a>, usize)> {
        let mut items = Vec::new();
        loop {
            i = self.skip_space(i);
            if *self.data.get(i)? == b']' {
                return Some((Token::Operand(Operand::Array(items)), i + 1));
            }
            let (Token::Operand(item), end) = self.token(i, depth + 1)? else { return None };
            items.push(item);
            i = end;
        }
    }

    fn dictionary(&mut self, mut i: usize, depth: usize) -> Option<(Token<'a>, usize)> {
        loop {
            i = self.skip_space(i);
            if self.data.get(i..i + 2)? == b">>" {
                return Some((Token::Operand(Operand::Other), i + 2));
            }
            let (Token::Operand(_), end) = self.token(i, depth + 1)? else { return None };
            i = end;
        }
    }

    /// Where the literal string opening at `i` ends, balanced parentheses
    /// and backslash escapes taken into account.
    fn string_end(&self, i: usize) -> Option<usize> {
        let mut depth = 0usize;
        let mut j = i;
        loop {
            match *self.data.get(j)? {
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
}

/// Whether a token is a number: an optional sign, then digits with at most
/// one decimal point among them.
fn is_number(word: &[u8]) -> bool {
    let digits = word.strip_prefix(b"+").or_else(|| word.strip_prefix(b"-")).unwrap_or(word);
    digits.iter().any(u8::is_ascii_digit)
        && digits.iter().all(|b| b.is_ascii_digit() || *b == b'.')
        && digits.iter().filter(|b| **b == b'.').count() <= 1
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
/// first. Outer filters are undone and the stripped JPEG is stored bare, or
/// under Flate when it was found compressed and Flate makes it smaller.
///
/// JPEG 2000 pictures lose their XML, UUID and other non-picture boxes and
/// their codestream comments the same way. JBIG2 pictures lose their comment
/// segments, and so does every /JBIG2Globals stream that any stream's decode
/// parameters name, at any position, since each is written out with the file.
///
/// Every outcome is decided before anything is written. With `strict`, which
/// Strip asks for, a picture whose filters cannot be undone the way a viewer
/// undoes them, whose JPEG, JPEG 2000 or JBIG2 data does not walk, or which
/// is stored under a filter this does not know refuses the document, because
/// what it carries cannot be shown to be gone; so does a globals stream whose
/// comments cannot be removed. Without `strict` such a picture is left as it
/// is, and a globals stream is rewritten only when every JBIG2 stream naming
/// it was looked inside and stays whole without what the globals lose,
/// nothing else in the file refers to it, and it carries no /DP. Attached
/// files are never looked inside. Returns the number of pictures and
/// globals streams that lost metadata.
///
/// Each stream is decoded once to decide what happens to it, keeping only
/// that decision, and once more when it is written, so one stream's bytes
/// are held at a time however many the file has.
fn strip_image_metadata(doc: &mut Document, strict: bool) -> Result<usize, Error> {
    let survey = survey_streams(doc, strict)?;
    let mut globals = plan_globals(doc, &survey.named, strict)?;
    let mut rewrites = Vec::new();
    let mut looked_inside = BTreeSet::new();
    for picture in survey.pictures {
        match plan_picture(doc, &picture, &globals) {
            Ok(clean) => {
                looked_inside.insert(picture.id);
                if clean.is_some() {
                    rewrites.push(picture);
                }
            }
            Err(e) => refuse_if(strict, || e)?,
        }
    }
    let mut kept_whole = referenced_elsewhere(doc, &survey.named);
    kept_whole.extend(&survey.abbreviated);
    for (id, named) in &survey.jbig2 {
        if !looked_inside.contains(id) {
            kept_whole.extend(named);
        }
    }
    for id in kept_whole {
        if globals.get(&id).is_some_and(|g| !g.removed.is_empty()) {
            refuse_if(strict, globals_in_use)?;
            globals.remove(&id);
        }
    }
    write_plans(doc, &globals, rewrites)
}

/// Store each globals stream that loses segments, and each picture that
/// loses metadata, with its other filters undone, decoding and stripping
/// each again as it is written. One found under a filter that compresses
/// is stored under Flate when Flate makes it smaller, so it is not written
/// out larger than it was found; otherwise a globals stream is stored
/// unfiltered and a picture under its last filter alone. Returns how many.
///
/// No stream is in more than one plan and none is written before it is
/// decoded here, so each decodes as it did when it was planned. `Err` if
/// one does not.
fn write_plans(doc: &mut Document, globals: &BTreeMap<ObjectId, Globals>, pictures: Vec<Picture>) -> Result<usize, Error> {
    let mut written = 0;
    for (&id, plan) in globals.iter().filter(|(_, g)| !g.removed.is_empty()) {
        let (kept, _, _) = globals_kept(doc, id)?;
        if let Ok(stream) = doc.get_object_mut(id).and_then(Object::as_stream_mut) {
            stream.set_plain_content(kept);
            if plan.compressed {
                // Leaves the stream unfiltered when Flate would not shrink it.
                let _ = stream.compress();
            }
            written += 1;
        }
    }
    for picture in pictures {
        let clean = plan_picture(doc, &picture, globals)?.ok_or_else(unreadable_picture)?;
        let (Ok(stream), Some(last)) = (doc.get_object_mut(picture.id).and_then(Object::as_stream_mut), picture.filters.last()) else {
            continue;
        };
        let (content, flate) = stored(clean, picture.filters.iter().any(|f| compresses(f)));
        let (filter, params) = if flate {
            (
                Object::Array(vec![Object::Name(b"FlateDecode".to_vec()), Object::Name(last.clone())]),
                picture.params.map(|params| Object::Array(vec![Object::Null, params])),
            )
        } else {
            (Object::Name(last.clone()), picture.params)
        };
        stream.dict.set("Filter", filter);
        match params {
            Some(params) => stream.dict.set("DecodeParms", params),
            None => {
                stream.dict.remove(b"DecodeParms");
            }
        }
        stream.set_content(content);
        written += 1;
    }
    Ok(written)
}

/// `clean` under Flate when `compress` and Flate makes it smaller, and
/// whether it is; otherwise `clean` as it is. Takes the bytes, so they are
/// not copied.
fn stored(clean: Vec<u8>, compress: bool) -> (Vec<u8>, bool) {
    let mut stream = lopdf::Stream::new(lopdf::Dictionary::new(), clean);
    if compress {
        // Leaves the stream unfiltered when Flate would not shrink it.
        let _ = stream.compress();
    }
    let flate = stream.dict.has(b"Filter");
    (stream.content, flate)
}

/// Filters that store their input in fewer bytes, as against those that
/// only re-encode it as text.
fn compresses(filter: &[u8]) -> bool {
    matches!(filter, b"FlateDecode" | b"Fl" | b"LZWDecode" | b"LZW" | b"RunLengthDecode" | b"RL")
}

/// `Err` from `error` when `strict`, so Strip refuses what the other modes
/// leave as it is.
fn refuse_if(strict: bool, error: impl FnOnce() -> Error) -> Result<(), Error> {
    if strict {
        Err(error())
    } else {
        Ok(())
    }
}

fn unreadable_picture() -> Error {
    Error::Decode("a picture inside this PDF could not be read, so its metadata cannot be shown to be removed".into())
}

fn uninspectable(what: &str) -> Error {
    Error::Decode(format!(
        "a picture inside this PDF is stored as {what}, which squint cannot look inside, so its metadata cannot be shown to be removed"
    ))
}

fn globals_in_use() -> Error {
    Error::Decode(
        "a JBIG2 globals stream inside this PDF holds comments that something else in the file still uses, so its metadata cannot be removed".into(),
    )
}

/// Why a JBIG2 stream cannot be shown clean, by kind, so a refusal names
/// the kind and nothing the stream holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Jbig2Refusal {
    /// The bytes do not walk as one segment after another (`strip_jbig2`).
    Unwalkable,
    /// A region whose data length is the unknown-length value, which only
    /// decoding can end (`jbig2_segment`).
    UnknownLength,
    /// A segment of a type that is neither drawn from nor a comment, or of
    /// a fixed-length type at another length (`jbig2_keeps`).
    UnknownSegment,
    /// A kept segment refers to a comment that is removed.
    RefersToComment,
}

impl Jbig2Refusal {
    /// The refusal for a JBIG2 `stream` ("picture" or "globals stream").
    fn refusal(self, stream: &str) -> Error {
        let why = match self {
            Self::Unwalkable => "is not a sequence of segments squint can walk",
            Self::UnknownLength => "holds a region of unknown length, which only decoding can end",
            Self::UnknownSegment => "holds a segment squint does not know",
            Self::RefersToComment => "has a segment that refers to a comment",
        };
        Error::Decode(format!("a JBIG2 {stream} inside this PDF {why}, so its metadata cannot be shown to be removed"))
    }
}

fn external_data() -> Error {
    Error::Decode(
        "a stream inside this PDF takes its data from a file outside it, which squint cannot look inside, so its metadata cannot be shown to be removed".into(),
    )
}

fn abbreviated_parameters() -> Error {
    Error::Decode(
        "a stream inside this PDF gives its decode parameters as /DP, which viewers read in place of /DecodeParms or not at all, so its metadata cannot be shown to be removed".into(),
    )
}

/// What a walk over every stream finds before anything is decided: the
/// pictures to look inside, every /JBIG2Globals stream named anywhere, each
/// stream that may decode JBIG2 with the globals streams it names (one of
/// its filters is JBIG2Decode, its filters do not read, or it is never
/// looked inside), and every stream that carries /DP.
///
/// A picture is a stream whose /Subtype is /Image and which has a filter
/// (with none it is bare samples, with nowhere to hold metadata), or any
/// stream that names a picture format among its filters, whatever its
/// dictionary calls it. A stream named as /JBIG2Globals is planned as
/// globals only, so no stream is in two plans and none that is kept whole
/// for its globals use is rewritten as a picture.
///
/// Three kinds of stream are never looked inside. An attached file
/// (`attached_streams`) is the user's own and is reported apart. A stream
/// whose data is an external file is not in the PDF, and refuses `strict`.
/// A stream that carries /DP, the inline-image abbreviation of /DecodeParms
/// that pdf.js reads ahead of it on every stream, is decoded one way by one
/// viewer and another way by the next; it refuses `strict` when it would
/// be looked inside or names or is a globals stream.
#[derive(Default)]
struct Survey {
    pictures: Vec<Picture>,
    named: BTreeSet<ObjectId>,
    jbig2: Vec<(ObjectId, Vec<ObjectId>)>,
    abbreviated: BTreeSet<ObjectId>,
}

fn survey_streams(doc: &Document, strict: bool) -> Result<Survey, Error> {
    let (_, attached) = attached_streams(doc);
    let mut survey = Survey::default();
    for (&id, object) in &doc.objects {
        let Ok(stream) = object.as_stream() else { continue };
        survey.add(doc, id, &stream.dict, attached.contains(&id), strict)?;
    }
    if !survey.named.is_disjoint(&survey.abbreviated) {
        refuse_if(strict, abbreviated_parameters)?;
    }
    survey.pictures.retain(|p| !survey.named.contains(&p.id));
    Ok(survey)
}

impl Survey {
    /// Take in the stream `id` with dictionary `dict`.
    fn add(&mut self, doc: &Document, id: ObjectId, dict: &lopdf::Dictionary, attached: bool, strict: bool) -> Result<(), Error> {
        let (named, readable) = globals_named(doc, dict);
        if !readable {
            refuse_if(strict, unreadable_picture)?;
        }
        let external = dict.has(b"F");
        if external {
            refuse_if(strict, external_data)?;
        }
        let abbreviated = dict.has(b"DP");
        if abbreviated {
            self.abbreviated.insert(id);
        }
        let filters = filter_names(doc, dict);
        let picture = names_picture_format(doc, dict) || (is_image(doc, dict) && filters.as_ref().is_none_or(|f| !f.is_empty()));
        let left = external || attached || abbreviated;
        if abbreviated && !attached && (picture || !named.is_empty()) {
            refuse_if(strict, abbreviated_parameters)?;
        }
        if !named.is_empty() && (left || filters.as_ref().is_none_or(|f| f.iter().any(|n| n == b"JBIG2Decode"))) {
            self.jbig2.push((id, named.clone()));
        }
        self.named.extend(named);
        if picture && !left {
            self.pictures.extend(to_look_inside(doc, id, dict, filters, strict)?);
        }
        Ok(())
    }
}

/// Whether a filter a stream names, read whether or not the others are
/// names, is a picture format.
fn names_picture_format(doc: &Document, dict: &lopdf::Dictionary) -> bool {
    let format = |o: &Object| matches!(doc.dereference(o), Ok((_, Object::Name(n))) if is_picture_format(n));
    match dict.get(b"Filter").and_then(|f| doc.dereference(f)) {
        Ok((_, Object::Array(items))) => items.iter().any(format),
        Ok((_, other)) => format(other),
        Err(_) => false,
    }
}

/// Filters whose output is a picture format that can carry metadata. The
/// short name is the inline-image abbreviation, which a stream may use too.
fn is_picture_format(filter: &[u8]) -> bool {
    matches!(filter, b"DCTDecode" | b"DCT" | b"JPXDecode" | b"JBIG2Decode")
}

/// The picture to look inside, when its last filter is DCTDecode, JPXDecode
/// or JBIG2Decode and every filter before it passes bytes through. A picture
/// whose filters do not read, whose last filter is not one this knows, or
/// with a filter before the last that does more than pass bytes through is
/// refused when `strict` and otherwise left as it is.
fn to_look_inside(
    doc: &Document,
    id: ObjectId,
    dict: &lopdf::Dictionary,
    filters: Option<Vec<Vec<u8>>>,
    strict: bool,
) -> Result<Option<Picture>, Error> {
    let Some(filters) = filters else {
        refuse_if(strict, unreadable_picture)?;
        return Ok(None);
    };
    if let Some(other) = filters.iter().rev().skip(1).find(|f| !passes_through(f)) {
        let what = format!("{} with another filter after it", String::from_utf8_lossy(other));
        refuse_if(strict, || uninspectable(&what))?;
        return Ok(None);
    }
    match filters.last().map(Vec::as_slice) {
        None => return Ok(None),
        Some(b"DCTDecode" | b"JPXDecode" | b"JBIG2Decode") => {}
        Some(last) if decodes_to_samples(last) => return Ok(None),
        Some(last) => {
            refuse_if(strict, || uninspectable(&String::from_utf8_lossy(last)))?;
            return Ok(None);
        }
    }
    let found = picture(doc, id, dict, filters);
    if found.is_none() {
        refuse_if(strict, unreadable_picture)?;
    }
    Ok(found)
}

/// A picture whose container is looked inside: the stream, its filters in
/// decoding order, the decode parameters of each filter before the last, the
/// parameters of the last filter as given, which stay with the picture once
/// the others are undone, and for JBIG2 the globals stream that filter draws
/// on.
struct Picture {
    id: ObjectId,
    filters: Vec<Vec<u8>>,
    outer_params: Vec<Option<Object>>,
    params: Option<Object>,
    globals: Option<ObjectId>,
}

/// `None` when the decode parameters do not match the filters
/// (`filter_params`), or the JBIG2Decode filter's /JBIG2Globals names
/// something other than a stream.
fn picture(doc: &Document, id: ObjectId, dict: &lopdf::Dictionary, filters: Vec<Vec<u8>>) -> Option<Picture> {
    let mut outer_params = filter_params(doc, dict, filters.len())?;
    let params = outer_params.pop()?;
    let globals = if filters.last()?.as_slice() == b"JBIG2Decode" { globals_entry(doc, params.as_ref())? } else { None };
    Some(Picture { id, filters, outer_params, params, globals })
}

/// Each filter's decode parameters as given, by position (ISO 32000-1
/// 7.3.8.2): a dictionary when a single filter is named on its own, an array
/// when the filters are an array, with null or a missing entry where a filter
/// has none. A reference is kept as a reference. `None` when the form does
/// not match the filters, which viewers read in different ways, an entry is
/// neither a dictionary nor null, or there are more filters than lopdf
/// undoes on one stream (`Stream::MAX_FILTERS`), since squint undoes each
/// of them itself.
fn filter_params(doc: &Document, dict: &lopdf::Dictionary, count: usize) -> Option<Vec<Option<Object>>> {
    if count > lopdf::Stream::MAX_FILTERS {
        return None;
    }
    let single = matches!(dict.get(b"Filter").and_then(|f| doc.dereference(f)), Ok((_, Object::Name(_))));
    let Ok(given) = dict.get(b"DecodeParms") else { return Some(vec![None; count]) };
    let entries: Vec<&Object> = match doc.dereference(given).ok()?.1 {
        Object::Null => Vec::new(),
        Object::Dictionary(_) if single => vec![given],
        Object::Array(list) if !single => list.iter().take(count).collect(),
        _ => return None,
    };
    let mut params = entries
        .into_iter()
        .map(|entry| match doc.dereference(entry).ok()?.1 {
            Object::Null => Some(None),
            Object::Dictionary(_) => Some(Some(entry.clone())),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    params.resize(count, None);
    Some(params)
}

/// The parameters `filter` is undone with here, each value dereferenced, as
/// a dictionary or null. `None` when `filter` is not one lopdf undoes, when a
/// parameter is not given as a dictionary, or when a parameter that changes
/// the output is not one squint applies as a viewer does (ISO 32000-1
/// 7.4.4.4, Tables 8 and 9): a predictor other than 1, 2 or 10 to 15, a
/// component depth other than 1, 2, 4, 8 or 16, colours or columns below one,
/// or an early change other than 0 or 1. Other entries are read by no
/// decoder of these filters and are left out.
fn outer_params(doc: &Document, filter: &[u8], given: Option<&Object>) -> Option<Object> {
    let keys: &[&[u8]] = match filter {
        b"FlateDecode" => &[b"Predictor", b"Colors", b"BitsPerComponent", b"Columns"],
        b"LZWDecode" => &[b"Predictor", b"Colors", b"BitsPerComponent", b"Columns", b"EarlyChange"],
        b"ASCIIHexDecode" | b"ASCII85Decode" | b"RunLengthDecode" => &[],
        _ => return None,
    };
    let Some(given) = given else { return Some(Object::Null) };
    let given = doc.dereference(given).ok()?.1.as_dict().ok()?;
    let mut params = lopdf::Dictionary::new();
    for &key in keys {
        let Ok(value) = given.get(key) else { continue };
        let value = doc.dereference(value).ok()?.1.as_i64().ok()?;
        let applies = match key {
            b"Predictor" => matches!(value, 1 | 2 | 10..=15),
            b"BitsPerComponent" => matches!(value, 1 | 2 | 4 | 8 | 16),
            b"EarlyChange" => matches!(value, 0 | 1),
            _ => value >= 1,
        };
        if !applies {
            return None;
        }
        params.set(key.to_vec(), value);
    }
    Some(Object::Dictionary(params))
}

/// `content` with `filters` undone in decoding order, each with the
/// parameters at its position in `params`. `None` when a filter or its
/// parameters are not ones undone here (`outer_params`), a filter's data
/// does not reach its end (`undo_one`), or the bytes do not decode within
/// `MAX_DECODED`.
fn undo_outer(doc: &Document, content: &[u8], filters: &[Vec<u8>], params: &[Option<Object>]) -> Option<Vec<u8>> {
    if params.len() != filters.len() {
        return None;
    }
    let mut bytes = content.to_vec();
    for (filter, given) in filters.iter().zip(params) {
        bytes = undo_one(filter, outer_params(doc, filter, given.as_ref())?, bytes)?;
    }
    Some(bytes)
}

/// `input` with one filter undone through lopdf, with `params` as
/// `outer_params` gives them. lopdf hands back whatever came out before an
/// error or the end of the bytes, and inflates again as raw deflate when
/// zlib fails at once, so a stream cut short or damaged would pass as a
/// shorter one; `None` unless the data reaches the end its filter marks
/// (`reaches_end`) and, for Flate, the zlib stream is whole
/// (`zlib_intact`). The checksum covers the bytes before any predictor, so
/// a stream with one is inflated twice.
fn undo_one(filter: &[u8], params: Object, input: Vec<u8>) -> Option<Vec<u8>> {
    if !reaches_end(filter, &params, &input) {
        return None;
    }
    let mut dict = lopdf::Dictionary::new();
    dict.set("Filter", Object::Name(filter.to_vec()));
    let mut stream = lopdf::Stream::new(dict, input);
    if filter == b"FlateDecode" {
        let inflated = stream.decompressed_content_with_limit(MAX_DECODED).ok()?;
        if !zlib_intact(&stream.content, &inflated) {
            return None;
        }
        let predictor = params.as_dict().ok().and_then(|p| p.get(b"Predictor").ok()).and_then(|p| p.as_i64().ok());
        if predictor.is_none_or(|p| p == 1) {
            return Some(inflated);
        }
    }
    stream.dict.set("DecodeParms", params);
    stream.decompressed_content_with_limit(MAX_DECODED).ok()
}

/// Whether `input` runs to the end its filter marks (ISO 32000-1 7.4): LZW
/// to its end-of-data code, RunLength to its end-of-data byte, ASCII hex to
/// `>`, and base-85 to `~>` with nothing before it that is not base-85.
/// Flate's end is its checksum, checked once it is inflated.
fn reaches_end(filter: &[u8], params: &Object, input: &[u8]) -> bool {
    match filter {
        b"LZWDecode" => {
            let early = params.as_dict().ok().and_then(|p| p.get(b"EarlyChange").ok()).and_then(|e| e.as_i64().ok());
            lzw_ends(input, early != Some(0))
        }
        b"RunLengthDecode" => run_length_ends(input),
        b"ASCIIHexDecode" => input.contains(&b'>'),
        b"ASCII85Decode" => {
            let digit = |c: u8| c.is_ascii_whitespace() || c == b'z' || (b'!'..=b'u').contains(&c);
            input.iter().position(|&c| !digit(c)).is_some_and(|end| input[end..].starts_with(b"~>"))
        }
        _ => true,
    }
}

/// Whether `stored` is a zlib stream (RFC 1950) that ends with the checksum
/// of `inflated`: a header naming deflate, a window zlib allows and no
/// preset dictionary, and the Adler-32 of `inflated` as its last four
/// bytes, or as four bytes followed only by white space. The checksum's own
/// bytes may be white space, so each length of trailing white space is
/// tried.
fn zlib_intact(stored: &[u8], inflated: &[u8]) -> bool {
    let &[method, flags, ..] = stored else { return false };
    let header = method & 0x0F == 8 && method >> 4 <= 7 && flags & 0x20 == 0 && u16::from_be_bytes([method, flags]) % 31 == 0;
    let sum = adler32(inflated).to_be_bytes();
    let trailing = stored.iter().rev().take_while(|b| b.is_ascii_whitespace()).count();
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

/// Whether LZW data (ISO 32000-1 7.4.4.2) reaches its end-of-data code
/// (257) with every code before it one the table holds. The decoder adds
/// an entry for each code but the first after a clear-table code (256), up
/// to 4096, and the code width grows from 9 to 12 bits as it does, one code
/// early when `early`. Only the widths are followed, not the table's
/// strings.
fn lzw_ends(input: &[u8], early: bool) -> bool {
    const CLEAR: u32 = 256;
    const END: u32 = 257;
    let (mut at, mut next, mut width, mut first) = (0usize, 258u32, 9usize, true);
    while let Some(code) = read_bits(input, at, width) {
        at += width;
        match code {
            CLEAR => (next, width, first) = (258, 9, true),
            END => return true,
            code if (first && code > END) || code > next => return false,
            _ => {
                if !first && next < 4096 {
                    next += 1;
                    if next + u32::from(early) >= 1 << width && width < 12 {
                        width += 1;
                    }
                }
                first = false;
            }
        }
    }
    false
}

/// The `width` bits (at most 12) of `data` from bit `at`, most significant
/// first, or `None` past the end.
fn read_bits(data: &[u8], at: usize, width: usize) -> Option<u32> {
    if at.checked_add(width)? > data.len().checked_mul(8)? {
        return None;
    }
    let window = (0..3).fold(0u32, |w, i| (w << 8) | u32::from(*data.get(at / 8 + i).unwrap_or(&0)));
    Some((window >> (24 - at % 8 - width)) & ((1 << width) - 1))
}

/// Decoded size allowed for each filter a stream's bytes are undone through,
/// against a stream built to expand without limit.
const MAX_DECODED: usize = 512 * 1024 * 1024;

/// Every /JBIG2Globals stream a stream's decode parameters name, at any
/// position (ISO 32000-1 7.4.7, Table 12), and whether every such entry
/// names a stream. The parameters looked in are /DecodeParms, the
/// /FDecodeParms an external file is decoded with, the misspelt
/// /DecodeParams some writers use, and the /DP abbreviation pdf.js reads. A
/// stream named where no filter reads it is still written out with the
/// file.
fn globals_named(doc: &Document, dict: &lopdf::Dictionary) -> (Vec<ObjectId>, bool) {
    let mut named = Vec::new();
    let mut readable = true;
    for key in [&b"DecodeParms"[..], b"FDecodeParms", b"DecodeParams", b"DP"] {
        let entries: Vec<&Object> = match dict.get(key).and_then(|p| doc.dereference(p)) {
            Ok((_, Object::Array(list))) => list.iter().collect(),
            Ok((_, other)) => vec![other],
            Err(_) => Vec::new(),
        };
        for entry in entries {
            match globals_entry(doc, Some(entry)) {
                Some(id) => named.extend(id),
                None => readable = false,
            }
        }
    }
    (named, readable)
}

/// The globals stream one parameters entry names: `Some(None)` for none,
/// `None` when its /JBIG2Globals names something other than a stream.
fn globals_entry(doc: &Document, entry: Option<&Object>) -> Option<Option<ObjectId>> {
    let Some(Ok(entry)) = entry.map(|e| doc.dereference(e).and_then(|(_, o)| o.as_dict())) else { return Some(None) };
    match entry.get(b"JBIG2Globals") {
        Err(_) | Ok(Object::Null) => Some(None),
        Ok(Object::Reference(id)) if doc.get_object(*id).and_then(Object::as_stream).is_ok() => Some(Some(*id)),
        Ok(_) => None,
    }
}

/// The streams in `globals` that something in the file refers to other than
/// through a /JBIG2Globals entry: rewriting one would change that use too.
fn referenced_elsewhere(doc: &Document, globals: &BTreeSet<ObjectId>) -> BTreeSet<ObjectId> {
    let mut found = BTreeSet::new();
    let mut pending: Vec<&Object> = doc.objects.values().chain(doc.trailer.iter().map(|(_, v)| v)).collect();
    while let Some(object) = pending.pop() {
        let dict = match object {
            Object::Reference(id) => {
                if globals.contains(id) {
                    found.insert(*id);
                }
                continue;
            }
            Object::Array(items) => {
                pending.extend(items);
                continue;
            }
            Object::Dictionary(dict) => dict,
            Object::Stream(stream) => &stream.dict,
            _ => continue,
        };
        for (key, value) in dict.iter() {
            if key.as_slice() != b"JBIG2Globals" || !matches!(value, Object::Reference(_)) {
                pending.push(value);
            }
        }
    }
    found
}

/// What happens to a globals stream: the numbers of the segments it loses,
/// none when it is left as it is, and whether it was found under a filter
/// that compresses.
struct Globals {
    removed: BTreeSet<u32>,
    compressed: bool,
}

/// Each globals stream in `named` as `strip_jbig2` leaves it. One that does
/// not decode or walk refuses when `strict` and is otherwise left out, so it
/// is not rewritten.
fn plan_globals(doc: &Document, named: &BTreeSet<ObjectId>, strict: bool) -> Result<BTreeMap<ObjectId, Globals>, Error> {
    let mut plans = BTreeMap::new();
    for &id in named {
        match globals_kept(doc, id) {
            Ok((_, removed, compressed)) => {
                plans.insert(id, Globals { removed, compressed });
            }
            Err(e) => refuse_if(strict, || e)?,
        }
    }
    Ok(plans)
}

/// A globals stream's segments once its comments are gone, the numbers of
/// those removed, and whether one of its filters compresses. `Err` with the
/// reason when it does not decode or walk.
fn globals_kept(doc: &Document, id: ObjectId) -> Result<(Vec<u8>, BTreeSet<u32>, bool), Error> {
    let (bytes, compressed) = globals_content(doc, id).ok_or_else(unreadable_picture)?;
    let (kept, removed) = strip_jbig2(&bytes, &BTreeSet::new()).map_err(|why| why.refusal("globals stream"))?;
    Ok((kept, removed, compressed))
}

/// The decoded bytes of a globals stream, its own filters undone, and
/// whether one of those filters compresses.
fn globals_content(doc: &Document, id: ObjectId) -> Option<(Vec<u8>, bool)> {
    let stream = doc.get_object(id).and_then(Object::as_stream).ok()?;
    if !stream.dict.has(b"Filter") {
        return Some((stream.content.clone(), false));
    }
    let filters = filter_names(doc, &stream.dict)?;
    let params = filter_params(doc, &stream.dict, filters.len())?;
    let compressed = filters.iter().any(|f| compresses(f));
    undo_outer(doc, &stream.content, &filters, &params).map(|bytes| (bytes, compressed))
}

/// What a picture is stored as once its metadata is gone: `Ok(None)` when it
/// has none, `Err` with the reason when it cannot be shown clean. A JBIG2
/// picture is checked against the segments its globals stream loses.
fn plan_picture(doc: &Document, picture: &Picture, globals: &BTreeMap<ObjectId, Globals>) -> Result<Option<Vec<u8>>, Error> {
    let stream = doc.get_object(picture.id).and_then(Object::as_stream).map_err(|_| unreadable_picture())?;
    let (last, outer) = picture.filters.split_last().ok_or_else(unreadable_picture)?;
    let bytes = undo_outer(doc, &stream.content, outer, &picture.outer_params).ok_or_else(unreadable_picture)?;
    let none = BTreeSet::new();
    let clean = match last.as_slice() {
        b"DCTDecode" => crate::strip_jpeg_file(&bytes, 1)?.map(|(clean, _)| clean).ok_or_else(unreadable_picture)?,
        b"JPXDecode" => strip_jpx(&bytes).ok_or_else(unreadable_picture)?,
        _ => {
            let gone = picture.globals.and_then(|g| globals.get(&g)).map_or(&none, |g| &g.removed);
            strip_jbig2(&bytes, gone).map_err(|why| why.refusal("picture"))?.0
        }
    };
    Ok((clean != bytes).then_some(clean))
}

/// Segment types a decoder draws a page from (T.88 7.3): symbol and pattern
/// dictionaries, text, halftone, generic and refinement regions, and code
/// tables. Kept whole: everything the segment header's data length covers is
/// copied, including any bytes a decoder never reads past the end of the
/// coded data, since only decoding finds where that ends.
const JBIG2_DRAWN: [u8; 15] = [0, 4, 6, 7, 16, 20, 22, 23, 36, 38, 39, 40, 42, 43, 53];

/// Extension types of the single-byte and multi-byte coded comments (T.88
/// 7.4.15), the segments removed.
const JBIG2_COMMENTS: [u32; 2] = [0x2000_0000, 0x2000_0002];

/// One segment of a JBIG2 stream: its number, its type, where its
/// referred-to segment numbers lie and how many bytes each takes, and where
/// its data part lies. The segment itself runs from wherever its header
/// began to the end of its data.
struct Jbig2Segment {
    number: u32,
    kind: u8,
    refers: std::ops::Range<usize>,
    width: usize,
    data: std::ops::Range<usize>,
}

impl Jbig2Segment {
    fn referred<'a>(&self, data: &'a [u8]) -> impl Iterator<Item = u32> + 'a {
        data[self.refers.clone()].chunks(self.width).map(big_endian)
    }
}

fn big_endian(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0, |n, b| (n << 8) | u32::from(*b))
}

/// A JBIG2 stream in the embedded organisation PDF uses (T.88 D.3, ISO
/// 32000-1 7.4.7): segments one after another, each header followed by its
/// data. Comment segments are removed and every other segment is kept byte
/// for byte, numbers unchanged. Returns the kept bytes and the numbers of
/// the removed segments.
///
/// `gone` holds segments already removed from the globals stream this one
/// draws on. `Err`, so the stream is refused, when a header does not parse
/// (`jbig2_segment`), segment numbers go down, data runs past the end, bytes
/// follow the last segment, a segment follows end of file, a segment is of a
/// type that is neither drawn from nor a comment, or a kept segment refers
/// to a removed one. A segment refers only to smaller numbers and numbers do
/// not go down, so a removed segment it refers to in this stream has already
/// been seen when its header is read.
fn strip_jbig2(data: &[u8], gone: &BTreeSet<u32>) -> Result<(Vec<u8>, BTreeSet<u32>), Jbig2Refusal> {
    const END_OF_FILE: u8 = 51;
    let mut out = Vec::with_capacity(data.len());
    let mut removed = BTreeSet::new();
    let mut previous = 0;
    let mut i = 0;
    while i < data.len() {
        let segment = jbig2_segment(data, i)?;
        let end = segment.data.end;
        if segment.number < previous || (segment.kind == END_OF_FILE && end != data.len()) {
            return Err(Jbig2Refusal::Unwalkable);
        }
        previous = segment.number;
        if jbig2_keeps(&segment, data).ok_or(Jbig2Refusal::UnknownSegment)? {
            if segment.referred(data).any(|n| removed.contains(&n) || gone.contains(&n)) {
                return Err(Jbig2Refusal::RefersToComment);
            }
            out.extend_from_slice(&data[i..end]);
        } else {
            removed.insert(segment.number);
        }
        i = end;
    }
    Ok((out, removed))
}

/// Whether a segment is kept (`true`) or removed as a comment (`false`).
/// `None` for a segment of any other type, and for a page information, end
/// of stripe, end of page or end of file segment whose data is not the
/// length T.88 7.4.8 to 7.4.11 give it, since bytes past that length are
/// read by no decoder.
fn jbig2_keeps(segment: &Jbig2Segment, data: &[u8]) -> Option<bool> {
    let len = segment.data.len();
    match segment.kind {
        kind if JBIG2_DRAWN.contains(&kind) => Some(true),
        48 => (len == 19).then_some(true),
        50 => (len == 4).then_some(true),
        49 | 51 => (len == 0).then_some(true),
        62 => {
            let extension = data.get(segment.data.clone())?.get(..4)?;
            let extension = u32::from_be_bytes(extension.try_into().ok()?);
            JBIG2_COMMENTS.contains(&extension).then_some(false)
        }
        _ => None,
    }
}

/// The segment whose header starts at `at` (T.88 7.2). `UnknownLength` when
/// the data length is the unknown-length value 0xFFFFFFFF, and `Unwalkable`
/// when the header does not fit, the short-form referred-to count is 5 or
/// 6, a referred-to number is not smaller than the segment's own (T.88
/// 7.2.5), or the data runs past the end of `data`. An unknown length is
/// ended by decoding the region, and pdfium and jbig2dec end it at different
/// places, so where the next segment starts cannot be known without
/// decoding. Nothing is allocated: the referred-to numbers are read where
/// they lie.
fn jbig2_segment(data: &[u8], at: usize) -> Result<Jbig2Segment, Jbig2Refusal> {
    jbig2_header(data, at).ok_or(Jbig2Refusal::Unwalkable)?
}

/// `jbig2_segment`, with `None` for every header that does not walk and
/// `Some(Err(UnknownLength))` for one of unknown length.
fn jbig2_header(data: &[u8], at: usize) -> Option<Result<Jbig2Segment, Jbig2Refusal>> {
    let read = |from: usize, width: usize| data.get(from..from.checked_add(width)?).map(big_endian);
    let number = read(at, 4)?;
    let flags = *data.get(at + 4)?;
    // Three bits of count with five retain bits, or in the long form 29 bits
    // of count then one retain bit for this segment and each it refers to.
    let (count, refs_at) = match *data.get(at + 5)? >> 5 {
        short @ 0..=4 => (usize::from(short), at + 6),
        7 => {
            let count = (read(at + 5, 4)? & 0x1FFF_FFFF) as usize;
            (count, at + 9 + (count + 8) / 8)
        }
        _ => return None,
    };
    let width = match number {
        0..=256 => 1,
        257..=65536 => 2,
        _ => 4,
    };
    let refers = refs_at..count.checked_mul(width)?.checked_add(refs_at)?;
    if data.get(refers.clone())?.chunks(width).any(|n| big_endian(n) >= number) {
        return None;
    }
    let length_at = refers.end + if flags & 0x40 != 0 { 4 } else { 1 };
    let length = read(length_at, 4)?;
    if length == u32::MAX {
        return Some(Err(Jbig2Refusal::UnknownLength));
    }
    let start = length_at + 4;
    let end = start.checked_add(length as usize)?;
    (end <= data.len()).then_some(Ok(Jbig2Segment { number, kind: flags & 0x3F, refers, width, data: start..end }))
}

/// Filters that turn bytes into other bytes and nothing more, so another
/// filter may follow them. The short names are the inline-image
/// abbreviations, which some writers use on streams too; only the full
/// names are undone here.
fn passes_through(filter: &[u8]) -> bool {
    matches!(
        filter,
        b"FlateDecode" | b"Fl" | b"LZWDecode" | b"LZW" | b"RunLengthDecode" | b"RL" | b"ASCIIHexDecode" | b"AHx" | b"ASCII85Decode" | b"A85"
    )
}

/// Filters whose output is image samples and nothing else, so a picture whose
/// last filter is one of these has no container to hold metadata.
fn decodes_to_samples(filter: &[u8]) -> bool {
    passes_through(filter) || matches!(filter, b"CCITTFaxDecode" | b"CCF")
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

/// A stream's filters in decoding order, following references: none when
/// /Filter is absent or null, and `None` when they are not names.
fn filter_names(doc: &Document, dict: &lopdf::Dictionary) -> Option<Vec<Vec<u8>>> {
    let resolve = |o: &Object| -> Option<Object> {
        match o {
            Object::Reference(id) => doc.get_object(*id).ok().cloned(),
            other => Some(other.clone()),
        }
    };
    let Ok(filter) = dict.get(b"Filter") else { return Some(Vec::new()) };
    match resolve(filter)? {
        Object::Null => Some(Vec::new()),
        Object::Name(n) => Some(vec![n]),
        Object::Array(items) => items
            .iter()
            .map(|o| resolve(o).and_then(|o| o.as_name().ok().map(<[u8]>::to_vec)))
            .collect(),
        _ => None,
    }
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
    /// outer filters are undone and this JPEG, which Flate does not shrink,
    /// is stored bare.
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
        jb2(&header, &[&JB2_REGION[..], &[0x00, 0x00, 0, 0, 0, 1, 0x31, 0xDB, 0x51, 0xCE, 0x51, 0xFF, 0xAC]].concat())
    }

    /// An extension segment (type 62) of the given extension type on `page`.
    fn jb2_extension(n: u32, page: u8, kind: u32, body: &[u8]) -> Vec<u8> {
        jb2(&jb2_header(n, &[0x3E, 0x00, page]), &[&kind.to_be_bytes()[..], body].concat())
    }

    /// A single-byte coded comment (T.88 7.4.15.1): name, value, end.
    fn jb2_ascii_comment(n: u32, page: u8) -> Vec<u8> {
        jb2_extension(n, page, 0x2000_0000, &[b"Author\0", JB2_CANARY.as_bytes(), b"\0\0"].concat())
    }

    fn ucs2(text: &str) -> Vec<u8> {
        text.bytes().flat_map(|b| [0, b]).collect()
    }

    /// A multi-byte coded comment (T.88 7.4.15.2), each character two bytes.
    fn jb2_ucs2_comment(n: u32) -> Vec<u8> {
        jb2_extension(n, 1, 0x2000_0002, &[ucs2("Author"), vec![0, 0], ucs2(JB2_CANARY), vec![0, 0, 0, 0]].concat())
    }

    /// An immediate generic region whose length field says unknown
    /// (0xFFFFFFFF), followed by the region information, `flags`, `at` and
    /// whatever data and row count are given.
    fn jb2_open_generic(n: u32, kind: u8, flags: u8, at: &[u8], rest: &[u8]) -> Vec<u8> {
        [&jb2_header(n, &[kind, 0x00, 0x01, 0xFF, 0xFF, 0xFF, 0xFF])[..], &JB2_REGION, &[flags], at, rest].concat()
    }

    const JB2_AT: [u8; 8] = [0x03, 0xFF, 0xFD, 0xFF, 0x02, 0xFE, 0xFE, 0xFE];

    /// The two header examples T.88 gives in 7.2.8, each given a two-byte
    /// data part: segment 32 refers to three segments with one-byte numbers;
    /// segment 564 uses the long form for nine referred-to segments with
    /// two-byte numbers and a four-byte page association (1025).
    fn jb2_t88_examples() -> Vec<u8> {
        let one = [0x00, 0x00, 0x00, 0x20, 0x86, 0x6B, 0x02, 0x1E, 0x05, 0x04];
        let two = [
            0x00, 0x00, 0x02, 0x34, 0x40, 0xE0, 0x00, 0x00, 0x09, 0x02, 0xFD, 0x01, 0x00, 0x00, 0x02, 0x00, 0x1E, 0x00, 0x05,
            0x02, 0x00, 0x02, 0x01, 0x02, 0x02, 0x02, 0x03, 0x02, 0x04, 0x00, 0x00, 0x04, 0x01,
        ];
        [jb2(&one, &[0xAA, 0xBB]), jb2(&two, &[0xCC, 0xDD])].concat()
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

    /// Segment 65537, a comment referring to segment 564 with a four-byte
    /// number, and segment 65538, a generic region with a four-byte page
    /// association.
    fn jb2_wide_numbers() -> (Vec<u8>, Vec<u8>) {
        let comment = jb2(
            &[0x00, 0x01, 0x00, 0x01, 0x3E, 0x20, 0x00, 0x00, 0x02, 0x34, 0x01],
            &[&0x2000_0000u32.to_be_bytes()[..], b"Author\0", JB2_CANARY.as_bytes(), b"\0\0"].concat(),
        );
        let region = jb2(&[0x00, 0x01, 0x00, 0x02, 0x66, 0x00, 0x00, 0x00, 0x00, 0x01], &[&JB2_REGION[..], &JB2_GENERIC_TAIL].concat());
        (comment, region)
    }

    enum Jb2Expect {
        /// Strip succeeds and stores exactly these bytes for the picture and
        /// its globals stream.
        Stripped(Vec<u8>, Option<Vec<u8>>),
        /// Strip succeeds and leaves both streams as they were.
        Untouched,
        /// Strip refuses the document.
        Refused,
    }

    struct Jb2Case {
        name: &'static str,
        picture: Vec<u8>,
        globals: Option<Vec<u8>>,
        expect: Jb2Expect,
    }

    fn jb2_case(name: &'static str, picture: &[Vec<u8>], globals: Option<&[Vec<u8>]>, expect: Jb2Expect) -> Jb2Case {
        Jb2Case { name, picture: picture.concat(), globals: globals.map(|g| g.concat()), expect }
    }

    /// Every JBIG2 case: what Strip keeps, removes and refuses.
    fn jb2_cases() -> Vec<Jb2Case> {
        use Jb2Expect::{Refused, Stripped, Untouched};
        let (wide_comment, wide_region) = jb2_wide_numbers();
        // Coded data in which pdfium's decoder stops at 0xFF 0x90 and reads a
        // row count, so the comment after it is a segment of its own; a
        // search for 0xFF 0xAC takes the comment as part of the region.
        let open_hiding_comment = jb2_open_generic(
            2,
            0x26,
            0x00,
            &JB2_AT,
            &[&[0x12, 0x34, 0xFF, 0x90, 0, 0, 0, 1][..], &jb2_ascii_comment(3, 1), &[0xFF, 0xAC, 0, 0, 0, 1]].concat(),
        );
        let mut past_end = jb2_generic(2);
        past_end.pop();
        let mut short_page = jb2_page(1);
        short_page.truncate(7);
        vec![
            jb2_case(
                "an ASCII and a Unicode comment in the picture",
                &[jb2_page(1), jb2_ascii_comment(2, 1), jb2_generic(3), jb2_ucs2_comment(4)],
                None,
                Stripped([jb2_page(1), jb2_generic(3)].concat(), None),
            ),
            jb2_case("no comment anywhere", &[jb2_page(1), jb2_generic(2)], None, Untouched),
            jb2_case(
                "a comment in the globals stream",
                &[jb2_page(2), jb2_generic(3)],
                Some(&[jb2_symbols(0), jb2_ascii_comment(1, 0)]),
                Stripped([jb2_page(2), jb2_generic(3)].concat(), Some(jb2_symbols(0))),
            ),
            jb2_case("globals without a comment", &[jb2_page(1), jb2_text(2, &[0])], Some(&[jb2_symbols(0)]), Untouched),
            jb2_case(
                "long-form counts, two- and four-byte numbers, four-byte page",
                &[jb2_t88_examples(), jb2_seven_refs(), wide_comment, wide_region.clone()],
                None,
                Stripped([jb2_t88_examples(), jb2_seven_refs(), wide_region].concat(), None),
            ),
            jb2_case(
                "a referred-to count of exactly 8, two bytes of retain bits",
                &[jb2_page(1), jb2_long_refers(20, 8, 2), jb2_ascii_comment(21, 1)],
                None,
                Stripped([jb2_page(1), jb2_long_refers(20, 8, 2)].concat(), None),
            ),
            jb2_case(
                "a referred-to count of exactly 16, three bytes of retain bits",
                &[jb2_page(1), jb2_long_refers(30, 16, 3), jb2_ascii_comment(31, 1)],
                None,
                Stripped([jb2_page(1), jb2_long_refers(30, 16, 3)].concat(), None),
            ),
            jb2_case(
                "segments 256 and 257, referring with one- and two-byte numbers",
                &[jb2_page(1), jb2_refers(256, &[0x01]), jb2_refers(257, &[0x01, 0x00]), jb2_ascii_comment(258, 1)],
                None,
                Stripped([jb2_page(1), jb2_refers(256, &[0x01]), jb2_refers(257, &[0x01, 0x00])].concat(), None),
            ),
            jb2_case(
                "segments 65536 and 65537, referring with two- and four-byte numbers",
                &[jb2_page(1), jb2_refers(65536, &[0x01, 0x01]), jb2_refers(65537, &[0x00, 0x01, 0x00, 0x00]), jb2_ascii_comment(65538, 1)],
                None,
                Stripped([jb2_page(1), jb2_refers(65536, &[0x01, 0x01]), jb2_refers(65537, &[0x00, 0x01, 0x00, 0x00])].concat(), None),
            ),
            jb2_case(
                "a header claiming an enormous referred-to count over a short stream",
                &[jb2_page(1), jb2_header(2, &[0x06, 0xFF, 0xFF, 0xFF, 0xFF, 0x01, 0x02, 0x03])],
                None,
                Refused,
            ),
            jb2_case("a segment referring to one numbered above its own", &[jb2_page(1), jb2_text(2, &[3]), jb2_generic(3)], None, Refused),
            jb2_case("a kept segment refers to a comment that comes after it", &[jb2_page(1), jb2_text(5, &[3]), jb2_ascii_comment(3, 1)], None, Refused),
            jb2_case(
                "end of page and end of file kept",
                &[jb2_page(1), jb2_generic(2), jb2_ascii_comment(3, 1), jb2(&jb2_header(4, &[0x31, 0x00, 0x01]), &[]), jb2(&jb2_header(5, &[0x33, 0x00, 0x00]), &[])],
                None,
                Stripped(
                    [jb2_page(1), jb2_generic(2), jb2(&jb2_header(4, &[0x31, 0x00, 0x01]), &[]), jb2(&jb2_header(5, &[0x33, 0x00, 0x00]), &[])].concat(),
                    None,
                ),
            ),
            jb2_case("a truncated header", &[jb2_page(1), jb2_ascii_comment(2, 1), short_page], None, Refused),
            jb2_case("a data length past the end", &[jb2_page(1), jb2_ascii_comment(3, 1), past_end], None, Refused),
            jb2_case("a reserved segment type", &[jb2_page(1), jb2(&jb2_header(2, &[0x36, 0x00, 0x01]), b"SQUINT-CANARY-GPS")], None, Refused),
            jb2_case("a profiles segment", &[jb2(&jb2_header(0, &[0x34, 0x00, 0x00]), &[0, 0, 0, 1, 0, 0, 0, 1]), jb2_page(1), jb2_generic(2)], None, Refused),
            jb2_case("a kept segment refers to a removed one", &[jb2_page(1), jb2_ascii_comment(2, 1), jb2_text(3, &[2])], None, Refused),
            jb2_case(
                "a kept segment refers to a comment removed from the globals",
                &[jb2_page(2), jb2_text(3, &[1])],
                Some(&[jb2_symbols(0), jb2_ascii_comment(1, 0)]),
                Refused,
            ),
            jb2_case("a necessary extension of unknown type", &[jb2_page(1), jb2_extension(2, 1, 0xA000_0004, b"SQUINT-CANARY-GPS"), jb2_generic(3)], None, Refused),
            jb2_case("an extension of unknown type", &[jb2_page(1), jb2_extension(2, 1, 0x0000_0005, b"SQUINT-CANARY-GPS"), jb2_generic(3)], None, Refused),
            jb2_case("a comment type marked necessary", &[jb2_page(1), jb2_extension(2, 1, 0xA000_0000, b"SQUINT-CANARY-GPS\0\0\0")], None, Refused),
            jb2_case("bytes after the last segment", &[jb2_page(1), jb2_generic(2), vec![0x0A]], None, Refused),
            jb2_case(
                "an unknown-length region, which only decoding can end",
                &[jb2_page(1), open_hiding_comment],
                None,
                Refused,
            ),
            jb2_case(
                "a segment after end of file",
                &[jb2_page(1), jb2(&jb2_header(2, &[0x33, 0x00, 0x00]), &[]), jb2_ascii_comment(3, 1)],
                None,
                Refused,
            ),
            jb2_case(
                "a referred-to count of five in the short form",
                &[jb2_page(1), jb2(&jb2_header(2, &[0x06, 0xA0, 0, 0, 0, 0, 0, 0x01]), &[0x00])],
                None,
                Refused,
            ),
            jb2_case("page information 20 bytes long, one too many",&[jb2(&jb2_header(1, &[0x30, 0x00, 0x01]), &[0; 20]), jb2_generic(2)], None, Refused),
            jb2_case("globals that are not segments", &[jb2_page(1), jb2_generic(2)], Some(&[b"SQUINT-CANARY-GPS".to_vec()]), Refused),
        ]
    }

    /// A PDF with one page drawing each picture, every picture under `filter`
    /// and, with `globals`, sharing one /JBIG2Globals stream stored under
    /// `globals_filter`.
    fn pdf_with_jbig2(filter: &Object, pictures: &[Vec<u8>], globals: Option<(Option<Object>, Vec<u8>)>) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let globals = globals.map(|(gf, content)| {
            let mut dict = lopdf::Dictionary::new();
            if let Some(gf) = gf {
                dict.set("Filter", gf);
            }
            doc.add_object(Object::Stream(lopdf::Stream::new(dict, content)))
        });
        let mut xobjects = lopdf::Dictionary::new();
        for (i, content) in pictures.iter().enumerate() {
            let mut dict = dictionary! {
                "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 8, "Height" => 1,
                "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 1, "Filter" => filter.clone(),
            };
            if let Some(g) = globals {
                let params = Object::Dictionary(dictionary! { "JBIG2Globals" => Object::Reference(g) });
                match filter {
                    Object::Array(chain) => {
                        let mut list = vec![Object::Null; chain.len() - 1];
                        list.push(params);
                        dict.set("DecodeParms", Object::Array(list));
                    }
                    _ => dict.set("DecodeParms", params),
                }
            }
            let id = doc.add_object(Object::Stream(lopdf::Stream::new(dict, content.clone())));
            xobjects.set(format!("Im{i}"), Object::Reference(id));
        }
        one_page(&mut doc, dictionary! { "Resources" => dictionary! { "XObject" => xobjects } }, dictionary! { "MediaBox" => rect(612, 792) });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        bytes
    }

    /// The stored bytes of each picture, in object order, and of the globals
    /// stream they all name, checking that every stream's /Length is its byte
    /// count and that every picture names the same globals stream.
    fn jbig2_streams(bytes: &[u8]) -> (Vec<Vec<u8>>, Option<Vec<u8>>) {
        let doc = Document::load_mem(bytes).unwrap();
        let stored = |s: &lopdf::Stream| {
            assert_eq!(s.dict.get(b"Length").unwrap().as_i64().unwrap() as usize, s.content.len(), "/Length is not the byte count");
            s.content.clone()
        };
        let mut pictures = Vec::new();
        let mut named = BTreeSet::new();
        for object in doc.objects.values() {
            let Ok(s) = object.as_stream() else { continue };
            if s.dict.get(b"Subtype").and_then(|n| n.as_name()).map(|n| n == b"Image").unwrap_or(false) {
                pictures.push(stored(s));
                let params = match s.dict.get(b"DecodeParms") {
                    Ok(Object::Array(list)) => list.last().cloned(),
                    Ok(other) => Some(other.clone()),
                    Err(_) => None,
                };
                named.insert(params.and_then(|p| p.as_dict().ok().and_then(|d| d.get(b"JBIG2Globals").ok()).and_then(|g| g.as_reference().ok())));
            }
        }
        assert_eq!(named.len(), 1, "the pictures do not name one globals stream: {named:?}");
        let globals = named.into_iter().next().flatten().map(|id| stored(doc.get_object(id).unwrap().as_stream().unwrap()));
        (pictures, globals)
    }

    /// A scanned page stores its text as JBIG2, whose comment segments carry
    /// an author, a title or anything else. Each picture was refused outright,
    /// so a scanned document could not be stripped at all.
    #[test]
    fn jbig2_pictures_lose_their_comments_and_keep_every_other_segment() {
        for case in jb2_cases() {
            let globals = case.globals.clone().map(|g| (None, g));
            let bytes = pdf_with_jbig2(&name("JBIG2Decode"), std::slice::from_ref(&case.picture), globals);
            let result = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None);
            let name_ = case.name;
            match case.expect {
                Jb2Expect::Refused => assert!(result.is_err(), "{name_}: Strip reported success"),
                Jb2Expect::Untouched => {
                    let out = result.unwrap_or_else(|e| panic!("{name_}: {e}"));
                    assert_eq!(jbig2_streams(&out.data), (vec![case.picture], case.globals), "{name_}: the streams changed");
                }
                Jb2Expect::Stripped(picture, globals) => {
                    let out = result.unwrap_or_else(|e| panic!("{name_}: {e}"));
                    assert!(!has(&out.data, JB2_CANARY.as_bytes()) && !has(&out.data, &ucs2(JB2_CANARY)), "{name_}: a comment survived");
                    assert!(out.metadata_removed >= 1, "{name_}: nothing was counted");
                    assert_eq!(first_image_filter(&out.data).as_name().unwrap(), b"JBIG2Decode", "{name_}");
                    assert_eq!(jbig2_streams(&out.data), (vec![picture], globals), "{name_}: the kept segments are not byte for byte");
                }
            }
        }
    }

    /// Hex and Flate before JBIG2Decode are undone and the stripped segments
    /// stored bare after hex and under Flate again after Flate, as for JPEG;
    /// a picture with nothing to remove keeps its filters and bytes.
    #[test]
    fn a_jbig2_picture_under_a_filter_chain_is_stripped_too() {
        let hex = |b: &[u8]| [b.iter().map(|b| format!("{b:02X}")).collect::<String>().into_bytes(), b">".to_vec()].concat();
        let chain = Object::Array(vec![name("ASCIIHexDecode"), name("JBIG2Decode")]);
        let commented = [jb2_page(1), jb2_ascii_comment(2, 1), jb2_generic(3), jb2_ucs2_comment(4)].concat();
        let out = rewrite(&pdf_with_jbig2(&chain, &[hex(&commented)], None), Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(jbig2_streams(&out.data).0, vec![[jb2_page(1), jb2_generic(3)].concat()]);
        assert_eq!(first_image_filter(&out.data).as_name().unwrap(), b"JBIG2Decode");

        let mut flate = lopdf::Stream::new(dictionary! {}, [commented, jb2_generic(5).repeat(20)].concat());
        flate.compress().unwrap();
        assert!(flate.dict.has(b"Filter"), "lopdf did not compress the fixture");
        let chain = Object::Array(vec![name("FlateDecode"), name("JBIG2Decode")]);
        let out = rewrite(&pdf_with_jbig2(&chain, &[flate.content], None), Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert!(!has(&out.data, JB2_CANARY.as_bytes()), "the comment survived under Flate");
        let stored = jbig2_streams(&out.data).0;
        assert_eq!(stored.len(), 1);
        assert_eq!(inflate(&stored[0]), [jb2_page(1), jb2_generic(3), jb2_generic(5).repeat(20)].concat());
        assert_eq!(first_image_filter(&out.data), chain);

        let clean = hex(&[jb2_page(1), jb2_generic(2)].concat());
        let chain = Object::Array(vec![name("ASCIIHexDecode"), name("JBIG2Decode")]);
        let out = rewrite(&pdf_with_jbig2(&chain, std::slice::from_ref(&clean), None), Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(jbig2_streams(&out.data).0, vec![clean], "a clean picture was rewritten");
        assert_eq!(first_image_filter(&out.data), chain);
    }

    /// `content` undone through Flate.
    fn inflate(content: &[u8]) -> Vec<u8> {
        inflate_with(content, Object::Null)
    }

    /// `content` undone through Flate with `params`, as a viewer applies
    /// them, failing unless the stream ends with the checksum of what it
    /// inflates to before any predictor. lopdf keeps what it inflated when
    /// the checksum is wrong.
    fn inflate_with(content: &[u8], params: Object) -> Vec<u8> {
        let raw = lopdf::Stream::new(dictionary! { "Filter" => name("FlateDecode") }, content.to_vec()).decompressed_content().unwrap();
        assert!(content.ends_with(&adler(&raw).to_be_bytes()), "the Flate stream does not end with the checksum of what it holds");
        lopdf::Stream::new(dictionary! { "Filter" => name("FlateDecode"), "DecodeParms" => params }, content.to_vec())
            .decompressed_content()
            .unwrap()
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

    /// `stored` undone through `filter` with `params` as lopdf undoes it,
    /// to check a fixture before it is used.
    fn undone(filter: &str, params: Object, stored: &[u8]) -> Vec<u8> {
        lopdf::Stream::new(dictionary! { "Filter" => name(filter), "DecodeParms" => params }, stored.to_vec())
            .decompressed_content()
            .unwrap()
    }

    /// `content` under Flate, as lopdf compresses it.
    fn deflated(content: &[u8]) -> Vec<u8> {
        let mut stream = lopdf::Stream::new(dictionary! {}, content.to_vec());
        stream.compress().unwrap();
        assert!(stream.dict.has(b"Filter"), "lopdf did not compress the fixture");
        stream.content
    }

    /// A picture or globals stream found under Flate is stored under Flate
    /// again once its metadata is gone. A scanner that wraps every JPEG in
    /// Flate had each one stored bare, and the whole file came out larger
    /// than it arrived, so Strip kept the metadata instead.
    #[test]
    fn a_stream_found_under_flate_is_stored_under_flate_again() {
        let flate_then = |last: &str| Object::Array(vec![name("FlateDecode"), name(last)]);

        let scan = [&[0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02][..], &[0x11; 600], &[0xFF, 0xD9]].concat();
        let exif = [&b"Exif\0\0"[..], b"GPS 33.4484N 112.0740W"].concat();
        let jpeg = [&[0xFF, 0xD8, 0xFF, 0xE1][..], &((exif.len() + 2) as u16).to_be_bytes(), &exif, &scan[2..]].concat();
        let (bytes, id) = pdf_with_picture(flate_then("DCTDecode"), deflated(&jpeg), |_, _| None);
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("JPEG under Flate: {e}"));
        let picture = stream_in(&out.data, id);
        assert_eq!(picture.dict.get(b"Filter").unwrap(), &flate_then("DCTDecode"), "JPEG under Flate");
        assert!(!picture.dict.has(b"DecodeParms"), "JPEG under Flate");
        assert_eq!(inflate(&picture.content), scan, "JPEG under Flate: the EXIF survived or the scan changed");
        assert!(picture.content.len() < scan.len(), "JPEG under Flate: stored no smaller than bare");

        let commented = [jb2_page(1), jb2_ascii_comment(2, 1), jb2_generic(3), jb2_generic(5).repeat(40)].concat();
        let clean = [jb2_page(1), jb2_generic(3), jb2_generic(5).repeat(40)].concat();
        let (bytes, id) = pdf_with_picture(flate_then("JBIG2Decode"), deflated(&commented), |_, _| None);
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("JBIG2 under Flate: {e}"));
        assert!(!has(&out.data, JB2_CANARY.as_bytes()), "JBIG2 under Flate: the comment survived");
        let picture = stream_in(&out.data, id);
        assert_eq!(picture.dict.get(b"Filter").unwrap(), &flate_then("JBIG2Decode"), "JBIG2 under Flate");
        assert_eq!(inflate(&picture.content), clean, "JBIG2 under Flate: the kept segments are not byte for byte");
        assert!(picture.content.len() < clean.len(), "JBIG2 under Flate: stored no smaller than bare");

        let segments: Vec<Vec<u8>> = (0..40).map(|n| if n == 1 { jb2_ascii_comment(1, 0) } else { jb2_symbols(n) }).collect();
        let clean_globals: Vec<u8> = segments.iter().enumerate().filter(|&(n, _)| n != 1).flat_map(|(_, s)| s.clone()).collect();
        let mut globals_id = None;
        let (bytes, id) = pdf_with_picture(flate_then("JBIG2Decode"), zlib_stored(&[jb2_page(41), jb2_text(42, &[0])].concat()), |doc, _| {
            let mut stream = lopdf::Stream::new(dictionary! {}, segments.concat());
            stream.compress().unwrap();
            assert!(stream.dict.has(b"Filter"), "lopdf did not compress the globals fixture");
            let globals = doc.add_object(Object::Stream(stream));
            globals_id = Some(globals);
            Some(Object::Array(vec![Object::Null, globals_params(globals)]))
        });
        let globals_id = globals_id.unwrap();
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("globals under Flate: {e}"));
        assert!(!has(&out.data, JB2_CANARY.as_bytes()), "globals under Flate: the comment survived");
        let globals = stream_in(&out.data, globals_id);
        assert_eq!(globals.dict.get(b"Filter").unwrap().as_name().unwrap(), b"FlateDecode", "globals under Flate");
        assert!(!globals.dict.has(b"DecodeParms"), "globals under Flate");
        assert_eq!(inflate(&globals.content), clean_globals, "globals under Flate: the kept segments are not byte for byte");
        assert!(globals.content.len() < clean_globals.len(), "globals under Flate: stored no smaller than bare");
        assert_eq!(globals_drawn_on(&out.data, id), Some(globals_id), "the picture no longer draws on its globals");
    }

    /// A JBIG2 refusal says which kind of thing could not be shown clean,
    /// in words of its own, never anything the stream holds.
    #[test]
    fn a_jbig2_refusal_names_its_reason() {
        let open_region = jb2_open_generic(2, 0x26, 0x00, &JB2_AT, &[0x12, 0x34, 0xFF, 0xAC, 0, 0, 0, 1]);
        let cases = [
            ("an unknown-length region", vec![jb2_page(1), open_region], None, "a JBIG2 picture inside this PDF holds a region of unknown length"),
            (
                "a reserved segment type",
                vec![jb2_page(1), jb2(&jb2_header(2, &[0x36, 0x00, 0x01]), JB2_CANARY.as_bytes())],
                None,
                "a JBIG2 picture inside this PDF holds a segment squint does not know",
            ),
            (
                "a kept segment refers to a comment",
                vec![jb2_page(1), jb2_ascii_comment(2, 1), jb2_text(3, &[2])],
                None,
                "a JBIG2 picture inside this PDF has a segment that refers to a comment",
            ),
            ("bytes after the last segment", vec![jb2_page(1), jb2_generic(2), vec![0x0A]], None, "a JBIG2 picture inside this PDF is not a sequence of segments squint can walk"),
            (
                "globals that are not segments",
                vec![jb2_page(1), jb2_generic(2)],
                Some(vec![JB2_CANARY.as_bytes().to_vec()]),
                "a JBIG2 globals stream inside this PDF is not a sequence of segments squint can walk",
            ),
        ];
        for (case, picture, globals, reason) in cases {
            let bytes = pdf_with_jbig2(&name("JBIG2Decode"), &[picture.concat()], globals.map(|g| (None, g.concat())));
            let Err(error) = strip_or_refusal(&bytes) else { panic!("{case}: Strip reported success") };
            let message = error.to_string();
            assert!(message.contains(reason), "{case}: {message}");
            assert!(message.contains("so its metadata cannot be"), "{case}: {message}");
            assert!(!message.contains(JB2_CANARY), "{case}: the message quotes the stream");
        }
    }

    /// One globals stream may serve several pictures (ISO 32000-1 7.4.7). Its
    /// comment goes once, every picture still names it, and a picture that
    /// refers to the removed comment refuses the document.
    #[test]
    fn a_globals_stream_shared_by_two_pictures_is_stripped_once() {
        let globals = [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat();
        let picture = [jb2_page(2), jb2_text(3, &[0])].concat();
        let bytes = pdf_with_jbig2(&name("JBIG2Decode"), &[picture.clone(), picture.clone()], Some((None, globals.clone())));
        let out = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert!(!has(&out.data, JB2_CANARY.as_bytes()), "the globals comment survived");
        assert_eq!(jbig2_streams(&out.data), (vec![picture.clone(), picture.clone()], Some(jb2_symbols(0))));

        let hex: Vec<u8> = [globals.iter().map(|b| format!("{b:02x}")).collect::<String>().into_bytes(), b">".to_vec()].concat();
        let bytes = pdf_with_jbig2(&name("JBIG2Decode"), &[picture.clone(), picture.clone()], Some((Some(name("ASCIIHexDecode")), hex)));
        let out = rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(jbig2_streams(&out.data).1, Some(jb2_symbols(0)), "hex-coded globals were not stripped");

        let refers_to_comment = [jb2_page(2), jb2_text(3, &[1])].concat();
        let bytes = pdf_with_jbig2(&name("JBIG2Decode"), &[picture, refers_to_comment], Some((None, globals)));
        assert!(rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None).is_err(), "the second picture lost a segment it refers to");
    }

    fn unhex(text: &str) -> Vec<u8> {
        let digits: Vec<u8> = text.bytes().filter(u8::is_ascii_hexdigit).collect();
        digits.chunks(2).map(|p| u8::from_str_radix(std::str::from_utf8(p).unwrap(), 16).unwrap()).collect()
    }

    /// The worked example in ISO 32000-1:2008 7.4.7, as the standard prints
    /// it: a text region drawn from a symbol dictionary in a globals stream,
    /// both stored in hex.
    const ISO_PICTURE_HEX: &str = "000000013000010000001300000034000000420000000000\
        00000040000000000002062000010000001e000000340000\
        004200000000000000000200100000000231db51ce51ffac";
    const ISO_GLOBALS_HEX: &str = "0000000000010000000032000003fffdff02fefefe000000\
        01000000012ae225aea9a5a538b4d9999c5c8e56ef0f872\
        7f2b53d4e37ef795cc5506dffac";

    /// The standard's own example strips without change, and with a comment
    /// added to it strips back to the example's segments.
    #[test]
    fn the_iso_32000_example_strips_and_keeps_its_segments() {
        let chain = Object::Array(vec![name("ASCIIHexDecode"), name("JBIG2Decode")]);
        let globals = || Some((Some(name("ASCIIHexDecode")), format!("{ISO_GLOBALS_HEX} >").into_bytes()));
        let picture = format!("{ISO_PICTURE_HEX} >").into_bytes();
        let out = rewrite(&pdf_with_jbig2(&chain, std::slice::from_ref(&picture), globals()), Mode::Strip, 0.0, 0.0, 0, None)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(jbig2_streams(&out.data), (vec![picture], Some(format!("{ISO_GLOBALS_HEX} >").into_bytes())));

        let comment: String = jb2_ascii_comment(3, 1).iter().map(|b| format!("{b:02x}")).collect();
        let commented = format!("{ISO_PICTURE_HEX}{comment} >").into_bytes();
        let out = rewrite(&pdf_with_jbig2(&chain, &[commented], globals()), Mode::Strip, 0.0, 0.0, 0, None)
            .unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(jbig2_streams(&out.data), (vec![unhex(ISO_PICTURE_HEX)], Some(format!("{ISO_GLOBALS_HEX} >").into_bytes())));
        assert_eq!(first_image_filter(&out.data).as_name().unwrap(), b"JBIG2Decode");
    }

    fn ahx(data: &[u8]) -> Vec<u8> {
        [data.iter().map(|b| format!("{b:02X}")).collect::<String>().into_bytes(), b">".to_vec()].concat()
    }

    /// `data` as a zlib stream of one stored (uncompressed) deflate block.
    fn zlib_stored(data: &[u8]) -> Vec<u8> {
        let len = u16::try_from(data.len()).unwrap();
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
    /// each byte as its own code, then end-of-data unless `end` is false. A
    /// decoder adds a table entry for every code after the first, so the
    /// code width still grows from 9 bits, one code early when `early`.
    fn lzw(data: &[u8], early: bool, end: bool) -> Vec<u8> {
        let mut codes: Vec<u32> = std::iter::once(256).chain(data.iter().map(|&b| u32::from(b))).collect();
        if end {
            codes.push(257);
        }
        let (mut out, mut acc, mut held) = (Vec::new(), 0u64, 0u32);
        let (mut next, mut width) = (258u32, 9u32);
        for (i, code) in codes.into_iter().enumerate() {
            acc = (acc << width) | u64::from(code);
            held += width;
            while held >= 8 {
                held -= 8;
                out.push((acc >> held) as u8);
            }
            if i >= 2 {
                next += 1;
                if next + u32::from(early) >= 1 << width && width < 12 {
                    width += 1;
                }
            }
        }
        if held > 0 {
            out.push((acc << (8 - held)) as u8);
        }
        out
    }

    /// `data` as RunLength (ISO 32000-1 7.4.5): literal runs of at most 128
    /// bytes, then end-of-data.
    fn run_length(data: &[u8]) -> Vec<u8> {
        let mut out: Vec<u8> = data.chunks(128).flat_map(|run| [&[(run.len() - 1) as u8][..], run].concat()).collect();
        out.push(128);
        out
    }

    /// `data` in ASCII base-85 (ISO 32000-1 7.4.3), ended by `~>`.
    fn a85(data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for group in data.chunks(4) {
            let mut word = [0u8; 4];
            word[..group.len()].copy_from_slice(group);
            let mut n = u32::from_be_bytes(word);
            let mut digits = [0u8; 5];
            for digit in digits.iter_mut().rev() {
                *digit = (n % 85) as u8 + b'!';
                n /= 85;
            }
            out.extend_from_slice(&digits[..group.len() + 1]);
        }
        out.extend_from_slice(b"~>");
        out
    }

    /// `data` in rows of `columns` bytes, each led by PNG filter type 0
    /// (none), as a Flate stream with a PNG predictor holds it.
    fn png_rows(data: &[u8], columns: usize) -> Vec<u8> {
        data.chunks(columns).flat_map(|row| [&[0u8][..], row].concat()).collect()
    }

    fn add_stream(doc: &mut Document, content: Vec<u8>) -> ObjectId {
        doc.add_object(Object::Stream(lopdf::Stream::new(lopdf::Dictionary::new(), content)))
    }

    fn globals_params(globals: ObjectId) -> Object {
        Object::Dictionary(dictionary! { "JBIG2Globals" => Object::Reference(globals) })
    }

    /// A one-page PDF drawing one 8 by 1 picture stored as `content` under
    /// `filter`. `build` adds what else the case needs, putting any further
    /// XObjects the page draws into the dictionary it is given, and returns
    /// the picture's /DecodeParms. Returns the file and the picture's id.
    fn pdf_with_picture(
        filter: Object,
        content: Vec<u8>,
        build: impl FnOnce(&mut Document, &mut lopdf::Dictionary) -> Option<Object>,
    ) -> (Vec<u8>, ObjectId) {
        let mut doc = Document::with_version("1.5");
        let mut xobjects = lopdf::Dictionary::new();
        let params = build(&mut doc, &mut xobjects);
        let mut dict = dictionary! {
            "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 8, "Height" => 1,
            "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 1, "Filter" => filter,
        };
        if let Some(params) = params {
            dict.set("DecodeParms", params);
        }
        let id = doc.add_object(Object::Stream(lopdf::Stream::new(dict, content)));
        xobjects.set("Im0", Object::Reference(id));
        one_page(&mut doc, dictionary! { "Resources" => dictionary! { "XObject" => xobjects } }, dictionary! { "MediaBox" => rect(612, 792) });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        (bytes, id)
    }

    /// The stream `id` in a written file, its /Length checked against its
    /// bytes.
    fn stream_in(bytes: &[u8], id: ObjectId) -> lopdf::Stream {
        let doc = Document::load_mem(bytes).unwrap();
        let stream = doc.get_object(id).unwrap().as_stream().unwrap().clone();
        assert_eq!(stream.dict.get(b"Length").unwrap().as_i64().unwrap() as usize, stream.content.len(), "/Length is not the byte count");
        stream
    }

    /// The globals stream the picture `id` draws on in a written file: the
    /// /JBIG2Globals entry at its last filter's position, followed through
    /// references.
    fn globals_drawn_on(bytes: &[u8], id: ObjectId) -> Option<ObjectId> {
        let doc = Document::load_mem(bytes).unwrap();
        let stream = doc.get_object(id).unwrap().as_stream().unwrap();
        let params = doc.dereference(stream.dict.get(b"DecodeParms").ok()?).unwrap().1;
        let entry = match params {
            Object::Array(list) => list.last()?,
            other => other,
        };
        doc.dereference(entry).unwrap().1.as_dict().ok()?.get(b"JBIG2Globals").ok()?.as_reference().ok()
    }

    /// A non-strict pass, as Fast and Quality make before re-encoding,
    /// changes no object in the file.
    fn untouched_when_not_strict(bytes: &[u8], case: &str) {
        let mut doc = Document::load_mem(bytes).unwrap();
        let before = doc.objects.clone();
        let removed = strip_image_metadata(&mut doc, false).unwrap_or_else(|e| panic!("{case}: {e}"));
        assert_eq!(removed, 0, "{case}: a non-strict pass counted something removed");
        assert!(doc.objects == before, "{case}: a non-strict pass changed the file");
    }

    /// The parameters the picture `id` in `bytes` gives its last filter, as
    /// the file gives them (a reference stays a reference): the dictionary
    /// when one filter is named, the array's entry at the last filter's
    /// position otherwise. `None` when there are none or the entry is null.
    fn own_params(bytes: &[u8], id: ObjectId) -> Option<Object> {
        let doc = Document::load_mem(bytes).unwrap();
        let stream = doc.get_object(id).unwrap().as_stream().unwrap();
        let given = stream.dict.get(b"DecodeParms").ok()?;
        let entry = match doc.dereference(stream.dict.get(b"Filter").unwrap()).unwrap().1 {
            Object::Array(filters) => doc.dereference(given).unwrap().1.as_array().unwrap().get(filters.len() - 1)?.clone(),
            _ => given.clone(),
        };
        (entry != Object::Null).then_some(entry)
    }

    /// Strip succeeds, no comment survives, and the picture `id` holds
    /// exactly `clean` under JBIG2Decode, stored either bare or under Flate
    /// in fewer bytes than bare. Its parameters are its own as the file gave
    /// them: on their own when bare, and after a null at Flate's position
    /// when under Flate, where the bytes are inflated through whatever
    /// parameters the written file gives Flate.
    fn assert_stripped_to(bytes: &[u8], id: ObjectId, clean: &[u8], case: &str) -> Vec<u8> {
        let own = own_params(bytes, id);
        let out = strip_or_refusal(bytes).unwrap_or_else(|e| panic!("{case}: {e}"));
        assert!(!has(&out.data, JB2_CANARY.as_bytes()) && !has(&out.data, &ucs2(JB2_CANARY)), "{case}: a comment survived");
        let doc = Document::load_mem(&out.data).unwrap();
        let picture = stream_in(&out.data, id);
        let filter = picture.dict.get(b"Filter").unwrap();
        let params = picture.dict.get(b"DecodeParms").ok().cloned();
        let held = if *filter == Object::Array(vec![name("FlateDecode"), name("JBIG2Decode")]) {
            assert!(picture.content.len() < clean.len(), "{case}: stored under Flate no smaller than bare");
            assert_eq!(params, own.map(|own| Object::Array(vec![Object::Null, own])), "{case}: the parameters under Flate are not null then the picture's own");
            let flate = match &params {
                Some(list) => doc.dereference(&doc.dereference(list).unwrap().1.as_array().unwrap()[0]).unwrap().1.clone(),
                None => Object::Null,
            };
            inflate_with(&picture.content, flate)
        } else {
            assert_eq!(filter.as_name().unwrap(), b"JBIG2Decode", "{case}");
            assert_eq!(params, own, "{case}: the picture's parameters are not its own");
            picture.content.clone()
        };
        assert_eq!(held, clean, "{case}: the kept segments are not byte for byte");
        out.data
    }

    /// Fast and Quality strip pictures too, and refuse nothing. A picture
    /// that refers to a comment in its globals stream cannot be stripped, so
    /// the globals stream keeps that comment: removed, the picture would
    /// name a segment that no longer exists and fail to draw.
    #[test]
    fn a_globals_comment_a_picture_refers_to_stays_outside_strip() {
        let globals = [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat();
        let picture = [jb2_page(2), jb2_text(3, &[1])].concat();
        let bytes = pdf_with_jbig2(&name("JBIG2Decode"), std::slice::from_ref(&picture), Some((None, globals.clone())));
        let out = rewrite(&bytes, Mode::Fast, 0.0, 75.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(jbig2_streams(&out.data), (vec![picture], Some(globals)), "Fast changed the streams");
        untouched_when_not_strict(&bytes, "non-strict");
    }

    /// A picture's format is its last filter only when every filter before
    /// it passes bytes through. JBIG2, JPEG or JPEG 2000 data with another
    /// filter after it was taken for bare samples and kept its metadata.
    #[test]
    fn a_picture_format_before_another_filter_is_refused() {
        let jbig2 = [jb2_page(1), jb2_ascii_comment(2, 1), jb2_generic(3)].concat();
        let jpx = jp2_with(&[jp2_box_bytes(b"xml ", JB2_CANARY.as_bytes())], &codestream(&[], &[]));
        for (format, content) in [("JBIG2Decode", jbig2), ("DCTDecode", jpeg_with_exif()), ("JPXDecode", jpx)] {
            for after in ["FlateDecode", "ASCIIHexDecode"] {
                let chain = Object::Array(vec![name(format), name(after)]);
                let (bytes, _) = pdf_with_picture(chain, content.clone(), |_, _| None);
                assert!(strip_or_refusal(&bytes).is_err(), "{format} then {after}: Strip reported success");
                untouched_when_not_strict(&bytes, &format!("{format} then {after}"));
            }
        }
    }

    /// One filter named on its own takes a dictionary of parameters. Given
    /// an array, some viewers read its first entry and some read nothing, so
    /// which globals stream the picture draws on is not known.
    #[test]
    fn a_single_filter_with_an_array_of_parameters_is_refused() {
        let picture = [jb2_page(2), jb2_ascii_comment(3, 1), jb2_text(4, &[0])].concat();
        let (bytes, _) = pdf_with_picture(name("JBIG2Decode"), picture, |doc, _| {
            let globals = add_stream(doc, [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat());
            Some(Object::Array(vec![globals_params(globals)]))
        });
        assert!(strip_or_refusal(&bytes).is_err(), "Strip reported success");
        untouched_when_not_strict(&bytes, "an array for one filter");
    }

    /// /JBIG2Globals in the parameters of a stream that is not a JBIG2
    /// picture is never drawn from, but the stream it names is written out
    /// with the file, so it loses its comments too.
    #[test]
    fn globals_named_by_any_stream_lose_their_comments() {
        let mut named = Vec::new();
        let (bytes, id) = pdf_with_picture(name("DCTDecode"), jpeg_with_exif(), |doc, xobjects| {
            let for_picture = add_stream(doc, [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat());
            let for_form = add_stream(doc, [jb2_symbols(0), jb2_ucs2_comment(1)].concat());
            let form = doc.add_object(Object::Stream(lopdf::Stream::new(
                dictionary! {
                    "Type" => name("XObject"), "Subtype" => name("Form"), "BBox" => rect(1, 1),
                    "DecodeParms" => globals_params(for_form),
                },
                Vec::new(),
            )));
            xobjects.set("Fm0", Object::Reference(form));
            named.extend([for_picture, for_form]);
            Some(globals_params(for_picture))
        });
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("{e}"));
        assert!(!has(&out.data, JB2_CANARY.as_bytes()) && !has(&out.data, &ucs2(JB2_CANARY)), "a globals comment survived");
        for globals in named {
            assert_eq!(stream_in(&out.data, globals).content, jb2_symbols(0));
        }
        assert_eq!(stream_in(&out.data, id).content, SCAN_ONLY, "the picture's EXIF survived");
    }

    /// Each filter before the picture's own is undone with the parameters at
    /// its position, followed through references, as a viewer undoes it.
    /// Parameters squint cannot apply the way a viewer does refuse the
    /// picture.
    #[test]
    fn outer_filters_are_undone_with_their_own_parameters() {
        let commented = [jb2_page(1), jb2_ascii_comment(2, 1), jb2_generic(3), jb2_ucs2_comment(4), jb2_generic(5)].concat();
        let clean = [jb2_page(1), jb2_generic(3), jb2_generic(5)].concat();
        let chain = |outer: &[&str]| Object::Array(outer.iter().map(|f| name(f)).chain([name("JBIG2Decode")]).collect());
        let png = |columns: i64| dictionary! { "Predictor" => 12, "Columns" => columns };

        let (bytes, id) = pdf_with_picture(chain(&["FlateDecode"]), zlib_stored(&png_rows(&commented, 1)), |doc, _| {
            Some(Object::Array(vec![Object::Reference(doc.add_object(png(1))), Object::Null]))
        });
        assert_stripped_to(&bytes, id, &clean, "a predictor given by reference");

        let (bytes, id) = pdf_with_picture(chain(&["FlateDecode"]), zlib_stored(&png_rows(&commented, 1)), |doc, _| {
            let predictor = doc.add_object(12);
            Some(Object::Array(vec![Object::Dictionary(dictionary! { "Predictor" => Object::Reference(predictor), "Columns" => 1 }), Object::Null]))
        });
        assert_stripped_to(&bytes, id, &clean, "a predictor whose value is a reference");

        let inner = zlib_stored(&png_rows(&commented, 2));
        let (bytes, id) = pdf_with_picture(chain(&["FlateDecode", "FlateDecode"]), zlib_stored(&png_rows(&inner, 1)), |_, _| {
            Some(Object::Array(vec![Object::Dictionary(png(1)), Object::Dictionary(png(2)), Object::Null]))
        });
        assert_stripped_to(&bytes, id, &clean, "two outer filters with parameters");

        let big = [&commented[..], &jb2_generic(6).repeat(40)].concat();
        let big_clean = [&clean[..], &jb2_generic(6).repeat(40)].concat();
        let (bytes, id) = pdf_with_picture(chain(&["FlateDecode"]), zlib_stored(&png_rows(&big, 1)), |doc, _| {
            Some(Object::Array(vec![Object::Reference(doc.add_object(png(1))), Object::Null]))
        });
        let out = assert_stripped_to(&bytes, id, &big_clean, "a predictor, then stored under Flate again");
        assert_eq!(stream_in(&out, id).dict.get(b"Filter").unwrap(), &chain(&["FlateDecode"]), "a predictor: not stored under Flate again");

        let refused = [
            ("a predictor viewers reject", dictionary! { "Predictor" => 5, "Columns" => 1 }),
            ("a predictor that is not a number", dictionary! { "Predictor" => Object::string_literal("12") }),
            ("a component depth predictors do not take", dictionary! { "Predictor" => 2, "BitsPerComponent" => 3 }),
        ];
        for (case, params) in refused {
            let (bytes, _) = pdf_with_picture(chain(&["FlateDecode"]), zlib_stored(&commented), |_, _| {
                Some(Object::Array(vec![Object::Dictionary(params), Object::Null]))
            });
            assert!(strip_or_refusal(&bytes).is_err(), "{case}: Strip reported success");
            untouched_when_not_strict(&bytes, case);
        }

        let globals = [jb2_symbols(0), jb2_ascii_comment(1, 0), jb2_symbols(2)].concat();
        let mut globals_id = None;
        let (bytes, _) = pdf_with_picture(name("JBIG2Decode"), [jb2_page(3), jb2_text(4, &[0])].concat(), |doc, _| {
            let predictor = doc.add_object(12);
            let id = doc.add_object(Object::Stream(lopdf::Stream::new(
                dictionary! {
                    "Filter" => name("FlateDecode"),
                    "DecodeParms" => dictionary! { "Predictor" => Object::Reference(predictor), "Columns" => 1 },
                },
                zlib_stored(&png_rows(&globals, 1)),
            )));
            globals_id = Some(id);
            Some(globals_params(id))
        });
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("globals under a predictor: {e}"));
        let stored = stream_in(&out.data, globals_id.unwrap());
        let clean = [jb2_symbols(0), jb2_symbols(2)].concat();
        assert!(!stored.dict.has(b"DecodeParms"), "globals under a predictor kept parameters for bytes they no longer hold");
        let held = match stored.dict.get(b"Filter") {
            Ok(filter) => {
                assert_eq!(filter.as_name().unwrap(), b"FlateDecode", "globals under a predictor");
                assert!(stored.content.len() < clean.len(), "globals under a predictor: stored under Flate no smaller than bare");
                inflate(&stored.content)
            }
            Err(_) => stored.content.clone(),
        };
        assert_eq!(held, clean, "globals under a predictor");

        let segments: Vec<Vec<u8>> = (0..40).map(|n| if n == 1 { jb2_ascii_comment(1, 0) } else { jb2_symbols(n) }).collect();
        let clean: Vec<u8> = segments.iter().enumerate().filter(|&(n, _)| n != 1).flat_map(|(_, s)| s.clone()).collect();
        let mut globals_id = None;
        let (bytes, _) = pdf_with_picture(name("JBIG2Decode"), [jb2_page(41), jb2_text(42, &[0])].concat(), |doc, _| {
            let predictor = doc.add_object(12);
            let id = doc.add_object(Object::Stream(lopdf::Stream::new(
                dictionary! {
                    "Filter" => name("FlateDecode"),
                    "DecodeParms" => dictionary! { "Predictor" => Object::Reference(predictor), "Columns" => 1 },
                },
                zlib_stored(&png_rows(&segments.concat(), 1)),
            )));
            globals_id = Some(id);
            Some(globals_params(id))
        });
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("large globals under a predictor: {e}"));
        let stored = stream_in(&out.data, globals_id.unwrap());
        assert_eq!(stored.dict.get(b"Filter").ok().and_then(|f| f.as_name().ok()), Some(&b"FlateDecode"[..]), "large globals under a predictor: not stored under Flate again");
        assert!(!stored.dict.has(b"DecodeParms"), "large globals under a predictor kept parameters for bytes they no longer hold");
        assert!(stored.content.len() < clean.len(), "large globals under a predictor: stored under Flate no smaller than bare");
        assert_eq!(inflate(&stored.content), clean, "large globals under a predictor");
    }

    /// Every /JBIG2Globals a picture's parameters name is written out with
    /// the file, so each is stripped; the picture draws only on the one at
    /// its JBIG2Decode filter's position.
    #[test]
    fn globals_named_at_another_position_are_stripped_too() {
        let picture = [jb2_page(2), jb2_text(3, &[0])].concat();
        let mut named = Vec::new();
        let chain = Object::Array(vec![name("ASCIIHexDecode"), name("JBIG2Decode")]);
        let (bytes, id) = pdf_with_picture(chain, ahx(&picture), |doc, _| {
            let unused = add_stream(doc, [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat());
            let used = add_stream(doc, jb2_symbols(0));
            named.extend([unused, used]);
            Some(Object::Array(vec![globals_params(unused), globals_params(used)]))
        });
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("{e}"));
        assert!(!has(&out.data, JB2_CANARY.as_bytes()), "the comment in the unused globals stream survived");
        for globals in &named {
            assert_eq!(stream_in(&out.data, *globals).content, jb2_symbols(0));
        }
        assert_eq!(stream_in(&out.data, id).content, ahx(&picture), "a clean picture was rewritten");
        assert_eq!(globals_drawn_on(&out.data, id), Some(named[1]));
    }

    /// Parameters, an array of them, and each entry may be given by
    /// reference; the picture still draws on the same globals stream.
    #[test]
    fn parameters_given_by_reference_are_followed() {
        let picture = [jb2_page(2), jb2_ascii_comment(3, 1), jb2_text(4, &[0])].concat();
        let clean = [jb2_page(2), jb2_text(4, &[0])].concat();
        let globals = [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat();

        let mut named = None;
        let (bytes, id) = pdf_with_picture(name("JBIG2Decode"), picture.clone(), |doc, _| {
            let g = add_stream(doc, globals.clone());
            named = Some(g);
            Some(Object::Reference(doc.add_object(globals_params(g))))
        });
        let out = assert_stripped_to(&bytes, id, &clean, "a dictionary by reference");
        assert_eq!(stream_in(&out, named.unwrap()).content, jb2_symbols(0));
        assert_eq!(globals_drawn_on(&out, id), named);

        let mut named = None;
        let chain = Object::Array(vec![name("ASCIIHexDecode"), name("JBIG2Decode")]);
        let (bytes, id) = pdf_with_picture(chain, ahx(&picture), |doc, _| {
            let g = add_stream(doc, globals.clone());
            named = Some(g);
            let entry = doc.add_object(globals_params(g));
            Some(Object::Reference(doc.add_object(Object::Array(vec![Object::Null, Object::Reference(entry)]))))
        });
        let out = assert_stripped_to(&bytes, id, &clean, "an array and its entry by reference");
        assert_eq!(stream_in(&out, named.unwrap()).content, jb2_symbols(0));
        assert_eq!(globals_drawn_on(&out, id), named);
    }

    /// Once the filters before it are undone, a picture keeps the
    /// parameters at its own filter's position, for JPEG and JPEG 2000 as
    /// for JBIG2.
    #[test]
    fn a_picture_keeps_the_parameters_of_its_own_filter() {
        let jpx = jp2_with(&[jp2_box_bytes(b"xml ", JB2_CANARY.as_bytes())], &codestream(&[], &[]));
        let cases = [("DCTDecode", jpeg_with_exif(), SCAN_ONLY.to_vec()), ("JPXDecode", jpx, jp2_with(&[], &codestream(&[], &[])))];
        for (format, content, clean) in cases {
            let own = dictionary! { "ColorTransform" => 0 };
            let chain = Object::Array(vec![name("ASCIIHexDecode"), name(format)]);
            let (bytes, id) = pdf_with_picture(chain, ahx(&content), |_, _| Some(Object::Array(vec![Object::Null, Object::Dictionary(own.clone())])));
            let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("{format}: {e}"));
            let picture = stream_in(&out.data, id);
            assert_eq!(picture.content, clean, "{format}");
            assert_eq!(picture.dict.get(b"Filter").unwrap().as_name().unwrap(), format.as_bytes());
            assert_eq!(picture.dict.get(b"DecodeParms").unwrap().as_dict().unwrap(), &own, "{format}: the parameters were not its own");
        }
    }

    /// A globals stream the file also uses as something else is not
    /// rewritten, since that use would change too; with a comment in it,
    /// Strip refuses.
    #[test]
    fn globals_the_file_uses_otherwise_are_left_alone() {
        let picture = [jb2_page(2), jb2_text(3, &[0])].concat();
        let (bytes, _) = pdf_with_picture(name("JBIG2Decode"), picture, |doc, xobjects| {
            let globals = add_stream(doc, [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat());
            xobjects.set("Im1", Object::Reference(globals));
            Some(globals_params(globals))
        });
        assert!(strip_or_refusal(&bytes).is_err(), "Strip reported success");
        untouched_when_not_strict(&bytes, "globals used otherwise");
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

    /// A picture found under a filter that compresses is stored under Flate
    /// again with null at Flate's position and its own parameters, as the
    /// file gave them, at its own filter's. Parameters of the filters it was
    /// found under (a predictor, an early change) describe bytes it no
    /// longer holds and go.
    #[test]
    fn a_picture_stored_under_flate_again_keeps_only_its_own_parameters() {
        let flate_then = |last: &str| Object::Array(vec![name("FlateDecode"), name(last)]);

        let scan = [&[0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02][..], &[0x11; 600], &[0xFF, 0xD9]].concat();
        let exif = [&b"Exif\0\0"[..], b"GPS 33.4484N 112.0740W"].concat();
        let jpeg = [&[0xFF, 0xD8, 0xFF, 0xE1][..], &((exif.len() + 2) as u16).to_be_bytes(), &exif, &scan[2..]].concat();
        let own = Object::Dictionary(dictionary! { "ColorTransform" => 0 });
        let (bytes, id) = pdf_with_picture(flate_then("DCTDecode"), deflated(&jpeg), |_, _| Some(Object::Array(vec![Object::Null, own.clone()])));
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("JPEG with a colour transform: {e}"));
        let picture = stream_in(&out.data, id);
        assert_eq!(picture.dict.get(b"Filter").unwrap(), &flate_then("DCTDecode"), "JPEG with a colour transform");
        assert_eq!(picture.dict.get(b"DecodeParms").ok(), Some(&Object::Array(vec![Object::Null, own])), "JPEG with a colour transform");
        assert_eq!(inflate(&picture.content), scan, "JPEG with a colour transform: the EXIF survived or the scan changed");

        let main = [&[0xFF, 0x52, 0x02, 0x02][..], &[0u8; 512]].concat();
        let jpx = jp2_with(&[jp2_box_bytes(b"xml ", JB2_CANARY.as_bytes())], &codestream(&main, &[]));
        let (bytes, id) = pdf_with_picture(flate_then("JPXDecode"), deflated(&jpx), |_, _| None);
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("JPEG 2000: {e}"));
        assert!(!has(&out.data, JB2_CANARY.as_bytes()), "JPEG 2000: the XML survived");
        let picture = stream_in(&out.data, id);
        assert_eq!(picture.dict.get(b"Filter").unwrap(), &flate_then("JPXDecode"), "JPEG 2000");
        assert!(!picture.dict.has(b"DecodeParms"), "JPEG 2000: parameters appeared");
        assert_eq!(inflate(&picture.content), jp2_with(&[], &codestream(&main, &[])), "JPEG 2000");

        let commented = [jb2_page(2), jb2_ascii_comment(3, 1), jb2_text(4, &[0]), jb2_generic(5).repeat(40)].concat();
        let clean = [jb2_page(2), jb2_text(4, &[0]), jb2_generic(5).repeat(40)].concat();
        let mut globals = None;
        let (bytes, id) = pdf_with_picture(flate_then("JBIG2Decode"), zlib_stored(&png_rows(&commented, 1)), |doc, _| {
            let g = add_stream(doc, jb2_symbols(0));
            globals = Some(g);
            Some(Object::Array(vec![Object::Dictionary(dictionary! { "Predictor" => 12, "Columns" => 1 }), globals_params(g)]))
        });
        let out = assert_stripped_to(&bytes, id, &clean, "JBIG2 with its globals last, under a predictor");
        assert_eq!(stream_in(&out, id).dict.get(b"Filter").unwrap(), &flate_then("JBIG2Decode"), "JBIG2 with its globals last: not stored under Flate again");
        assert_eq!(globals_drawn_on(&out, id), globals, "JBIG2 with its globals last: the picture no longer draws on its globals");

        let commented = [jb2_page(1), jb2_ascii_comment(2, 1), jb2_generic(3), jb2_generic(5).repeat(20)].concat();
        let clean = [jb2_page(1), jb2_generic(3), jb2_generic(5).repeat(20)].concat();
        let early = dictionary! { "EarlyChange" => 0, "Predictor" => 12, "Columns" => 1 };
        let cases = [
            ("LZW with an early change and a predictor", "LZWDecode", Some(early), lzw(&png_rows(&commented, 1), false, true)),
            ("LZW", "LZWDecode", None, lzw(&commented, true, true)),
            ("RunLength", "RunLengthDecode", None, run_length(&commented)),
        ];
        for (case, filter, params, stored) in cases {
            let given = params.clone().map_or(Object::Null, Object::Dictionary);
            assert_eq!(undone(filter, given, &stored), commented, "{case}: the fixture does not decode");
            let (bytes, id) = pdf_with_picture(Object::Array(vec![name(filter), name("JBIG2Decode")]), stored, |_, _| {
                params.map(|p| Object::Array(vec![Object::Dictionary(p), Object::Null]))
            });
            let out = assert_stripped_to(&bytes, id, &clean, case);
            let picture = stream_in(&out, id);
            assert_eq!(picture.dict.get(b"Filter").unwrap(), &flate_then("JBIG2Decode"), "{case}: not stored under Flate");
            assert!(!picture.dict.has(b"DecodeParms"), "{case}: kept parameters for bytes it no longer holds");
        }
    }

    /// An outer filter is undone only when it reaches its own end: Flate
    /// its checksum, LZW and RunLength their end-of-data codes, ASCII hex
    /// and base-85 their end markers. The decoders keep whatever came out
    /// before an error or the end of the bytes, so a stream cut short whose
    /// partial output ends on a segment boundary walked as a whole picture
    /// and was stored again as a complete stream.
    #[test]
    fn an_outer_filter_that_does_not_reach_its_end_is_refused() {
        let commented = [jb2_page(1), jb2_ascii_comment(2, 1), jb2_generic(3)].concat();
        assert!(commented.len() <= 118, "the fixture no longer fits one run with room to claim more");
        let (whole, cut) = zlib_two_blocks(&commented, &jb2_generic(5));
        let mut bad_sum = zlib_stored(&commented);
        *bad_sum.last_mut().unwrap() ^= 1;
        let mut short_run = run_length(&commented);
        short_run.pop();
        short_run[0] += 10;
        let hex = ahx(&commented);
        let base85 = a85(&commented);
        let cases = [
            ("Flate cut after its first block", "FlateDecode", cut),
            ("Flate with a wrong checksum", "FlateDecode", bad_sum),
            ("LZW with no end-of-data code", "LZWDecode", lzw(&commented, true, false)),
            ("RunLength whose last run claims more than follows", "RunLengthDecode", short_run),
            ("ASCII hex with no end marker", "ASCIIHexDecode", hex[..hex.len() - 1].to_vec()),
            ("ASCII base-85 with no end marker", "ASCII85Decode", base85[..base85.len() - 2].to_vec()),
        ];
        for (case, filter, stored) in cases {
            assert_eq!(undone(filter, Object::Null, &stored), commented, "{case}: lopdf does not hand back whole segments");
            let (bytes, _) = pdf_with_picture(Object::Array(vec![name(filter), name("JBIG2Decode")]), stored, |_, _| None);
            assert!(strip_or_refusal(&bytes).is_err(), "{case}: Strip reported success");
            untouched_when_not_strict(&bytes, case);
        }

        let clean = [jb2_page(1), jb2_generic(3)].concat();
        let ended = [
            ("Flate in two blocks", "FlateDecode", whole, [&clean[..], &jb2_generic(5)].concat()),
            ("LZW", "LZWDecode", lzw(&commented, true, true), clean.clone()),
            ("RunLength", "RunLengthDecode", run_length(&commented), clean.clone()),
            ("ASCII hex", "ASCIIHexDecode", hex, clean.clone()),
            ("ASCII base-85", "ASCII85Decode", base85, clean.clone()),
        ];
        for (case, filter, stored, clean) in ended {
            let (bytes, id) = pdf_with_picture(Object::Array(vec![name(filter), name("JBIG2Decode")]), stored, |_, _| None);
            assert_stripped_to(&bytes, id, &clean, case);
        }
    }

    /// A drawn JBIG2 picture may also be another picture's globals stream.
    /// Stripped as a picture, it lost a comment the other picture refers
    /// to, which then failed to draw, though the other picture was left
    /// alone for that very reason. Strip refuses the file because the
    /// stream, read as globals, is stored as JBIG2, which a globals stream
    /// cannot be undone from; that holds whether or not the stream is also
    /// planned as a picture, so the non-strict pass and Fast are what show
    /// it is not.
    #[test]
    fn a_picture_that_is_also_globals_is_left_whole() {
        let drawn = [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat();
        let picture = [jb2_page(2), jb2_text(3, &[1])].concat();
        let mut also = None;
        let (bytes, id) = pdf_with_picture(name("JBIG2Decode"), picture.clone(), |doc, xobjects| {
            let g = doc.add_object(Object::Stream(lopdf::Stream::new(
                dictionary! {
                    "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 8, "Height" => 1,
                    "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 1, "Filter" => name("JBIG2Decode"),
                },
                drawn.clone(),
            )));
            xobjects.set("Im1", Object::Reference(g));
            also = Some(g);
            Some(globals_params(g))
        });
        let Err(error) = strip_or_refusal(&bytes) else { panic!("Strip reported success") };
        assert_eq!(error.to_string(), unreadable_picture().to_string(), "Strip refused for another reason");
        untouched_when_not_strict(&bytes, "a picture that is also another's globals");
        let out = rewrite(&bytes, Mode::Fast, 0.0, 75.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(stream_in(&out.data, also.unwrap()).content, drawn, "Fast changed the picture another draws on");
        assert_eq!(stream_in(&out.data, id).content, picture, "Fast changed the picture that refers to it");
    }

    /// A stream is a picture whatever its dictionary calls it when one of
    /// its filters is a picture format, and a /Subtype given by reference
    /// is followed. Only a direct /Subtype /Image was looked inside, so
    /// these kept their metadata while Strip reported success.
    #[test]
    fn a_picture_is_found_by_its_format_whatever_its_subtype() {
        let jpx = jp2_with(&[jp2_box_bytes(b"xml ", JB2_CANARY.as_bytes())], &codestream(&[], &[]));
        let cases = [
            ("DCTDecode", jpeg_with_exif(), SCAN_ONLY.to_vec()),
            ("JPXDecode", jpx, jp2_with(&[], &codestream(&[], &[]))),
            ("JBIG2Decode", [jb2_page(1), jb2_ascii_comment(2, 1), jb2_generic(3)].concat(), [jb2_page(1), jb2_generic(3)].concat()),
        ];
        for (format, content, clean) in cases {
            for by_reference in [true, false] {
                let case = format!("{format}, /Subtype {}", if by_reference { "by reference" } else { "absent" });
                let mut doc = Document::with_version("1.5");
                let mut dict = dictionary! {
                    "Type" => name("XObject"), "Width" => 8, "Height" => 1,
                    "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 1, "Filter" => name(format),
                };
                if by_reference {
                    dict.set("Subtype", Object::Reference(doc.add_object(name("Image"))));
                }
                let id = doc.add_object(Object::Stream(lopdf::Stream::new(dict, content.clone())));
                one_page(
                    &mut doc,
                    dictionary! { "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => Object::Reference(id) } } },
                    dictionary! { "MediaBox" => rect(612, 792) },
                );
                let mut bytes = Vec::new();
                doc.save_to(&mut bytes).unwrap();
                let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("{case}: {e}"));
                assert_eq!(stream_in(&out.data, id).content, clean, "{case}: the metadata survived");
            }
        }

        let mut doc = Document::with_version("1.5");
        let subtype = doc.add_object(name("Image"));
        let id = doc.add_object(Object::Stream(lopdf::Stream::new(
            dictionary! {
                "Type" => name("XObject"), "Subtype" => Object::Reference(subtype), "Width" => 8, "Height" => 1,
                "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 1, "Filter" => name("SquintUnknownDecode"),
            },
            JB2_CANARY.as_bytes().to_vec(),
        )));
        one_page(
            &mut doc,
            dictionary! { "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => Object::Reference(id) } } },
            dictionary! { "MediaBox" => rect(612, 792) },
        );
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        assert!(strip_or_refusal(&bytes).is_err(), "an image by reference under a filter squint does not know: Strip reported success");
    }

    /// /JBIG2Globals may be named from /FDecodeParms, which a stream with an
    /// external file uses, or from the misspelt /DecodeParams. Either way the
    /// stream it names is written out with the file, so it loses its
    /// comments too. A stream whose data is an external file is not inside
    /// the PDF to look at, so Strip refuses it, and its globals stay whole.
    /// So does a stream that names globals through /DP, the inline-image
    /// abbreviation of /DecodeParms that pdf.js reads on any stream.
    #[test]
    fn globals_named_outside_decode_parms_lose_their_comments_too() {
        let mut named = Vec::new();
        let (bytes, id) = pdf_with_picture(name("DCTDecode"), jpeg_with_exif(), |doc, xobjects| {
            let from_f = add_stream(doc, [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat());
            let misspelt = add_stream(doc, [jb2_symbols(0), jb2_ucs2_comment(1)].concat());
            let form = doc.add_object(Object::Stream(lopdf::Stream::new(
                dictionary! {
                    "Type" => name("XObject"), "Subtype" => name("Form"), "BBox" => rect(1, 1),
                    "FDecodeParms" => globals_params(from_f), "DecodeParams" => globals_params(misspelt),
                },
                Vec::new(),
            )));
            xobjects.set("Fm0", Object::Reference(form));
            named.extend([from_f, misspelt]);
            None
        });
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("{e}"));
        assert!(!has(&out.data, JB2_CANARY.as_bytes()) && !has(&out.data, &ucs2(JB2_CANARY)), "a globals comment survived");
        for globals in named {
            assert_eq!(stream_in(&out.data, globals).content, jb2_symbols(0));
        }
        assert_eq!(stream_in(&out.data, id).content, SCAN_ONLY, "the picture's EXIF survived");

        let (bytes, _) = pdf_with_picture(name("JBIG2Decode"), [jb2_page(1), jb2_generic(2)].concat(), |doc, xobjects| {
            let globals = add_stream(doc, [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat());
            let external = doc.add_object(Object::Stream(lopdf::Stream::new(
                dictionary! {
                    "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 8, "Height" => 1,
                    "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 1,
                    "F" => Object::string_literal("scan.jb2"), "FFilter" => name("JBIG2Decode"),
                    "FDecodeParms" => globals_params(globals),
                },
                Vec::new(),
            )));
            xobjects.set("Im1", Object::Reference(external));
            None
        });
        assert!(strip_or_refusal(&bytes).is_err(), "a stream drawn from an external file: Strip reported success");
        untouched_when_not_strict(&bytes, "a stream drawn from an external file");

        let (bytes, _) = pdf_with_picture(name("JBIG2Decode"), [jb2_page(1), jb2_generic(2)].concat(), |doc, xobjects| {
            let external = doc.add_object(Object::Stream(lopdf::Stream::new(
                dictionary! {
                    "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 8, "Height" => 1,
                    "ColorSpace" => name("DeviceRGB"), "BitsPerComponent" => 8,
                    "F" => Object::string_literal("photo.jpg"), "FFilter" => name("DCTDecode"),
                },
                Vec::new(),
            )));
            xobjects.set("Im1", Object::Reference(external));
            None
        });
        assert!(strip_or_refusal(&bytes).is_err(), "a JPEG drawn from an external file: Strip reported success");
        untouched_when_not_strict(&bytes, "a JPEG drawn from an external file");

        let mut from_dp = None;
        let (bytes, _) = pdf_with_picture(name("DCTDecode"), SCAN_ONLY.to_vec(), |doc, xobjects| {
            let globals = add_stream(doc, [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat());
            let form = doc.add_object(Object::Stream(lopdf::Stream::new(
                dictionary! {
                    "Type" => name("XObject"), "Subtype" => name("Form"), "BBox" => rect(1, 1),
                    "DP" => globals_params(globals),
                },
                Vec::new(),
            )));
            xobjects.set("Fm0", Object::Reference(form));
            from_dp = Some(globals);
            None
        });
        let Err(error) = strip_or_refusal(&bytes) else { panic!("globals named through /DP: Strip reported success") };
        assert!(error.to_string().contains("/DP"), "globals named through /DP: refused for another reason: {error}");
        untouched_when_not_strict(&bytes, "globals named through /DP");
        let out = rewrite(&bytes, Mode::Fast, 0.0, 75.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(stream_in(&out.data, from_dp.unwrap()).content, [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat(), "Fast changed globals named through /DP");
    }

    /// Fast re-encodes a JPEG found under Flate as it re-encodes a bare one.
    /// Once its EXIF had gone it was stored under Flate again, and the
    /// re-encoding read the deflated bytes as a JPEG, failed, and left it.
    /// The pass before Fast may store a picture bare when Flate saves too
    /// little, so the decoder is also called on the stream as it was found.
    #[test]
    fn fast_re_encodes_a_jpeg_found_under_flate() {
        let side = 128;
        let rgb: Vec<u8> = (0..side * side * 3).map(|i| (i * 7919 % 251) as u8).collect();
        let jpeg = crate::encode_jpeg(&Image::from_rgb8(&rgb, side, side), 95.0, None).unwrap();
        let exif = [&b"Exif\0\0"[..], &[b'x'; 400], b"GPS 33.4484N 112.0740W"].concat();
        let with_exif = [&jpeg[..2], &[0xFF, 0xE1], &((exif.len() + 2) as u16).to_be_bytes(), &exif, &jpeg[2..]].concat();
        let mut doc = Document::with_version("1.5");
        let id = doc.add_object(Object::Stream(lopdf::Stream::new(
            dictionary! {
                "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => side as i64, "Height" => side as i64,
                "ColorSpace" => name("DeviceRGB"), "BitsPerComponent" => 8,
                "Filter" => Object::Array(vec![name("FlateDecode"), name("DCTDecode")]),
            },
            deflated(&with_exif),
        )));
        one_page(
            &mut doc,
            dictionary! { "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => Object::Reference(id) } } },
            dictionary! { "MediaBox" => rect(612, 792) },
        );
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        let loaded = Document::load_mem(&bytes).unwrap();
        let wrapped = loaded.get_object(id).unwrap().as_stream().unwrap();
        let image = decode_image(&loaded, wrapped, Some(b"DCTDecode")).expect("the JPEG under Flate was not decoded");
        assert_eq!((image.width, image.height), (side, side), "the JPEG under Flate decoded at another size");
        let out = rewrite(&bytes, Mode::Fast, 0.0, 40.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out.images_rewritten, 1, "the picture was not re-encoded");
        let picture = stream_in(&out.data, id);
        assert_eq!(picture.dict.get(b"Filter").unwrap(), &name("DCTDecode"));
        assert!(!has(&out.data, b"GPS 33.4484N") && !has(&picture.content, b"Exif"), "the EXIF survived");
        assert!(Image::decode(&picture.content).is_ok(), "the re-encoded picture does not decode");
    }

    /// A one-page PDF drawing each stream `build` returns as an XObject of
    /// its own, after `build` has added whatever else the case needs.
    /// Returns the file and the ids of the drawn streams.
    fn pdf_drawing(build: impl FnOnce(&mut Document) -> Vec<(lopdf::Dictionary, Vec<u8>)>) -> (Vec<u8>, Vec<ObjectId>) {
        let mut doc = Document::with_version("1.5");
        let streams = build(&mut doc);
        let mut xobjects = lopdf::Dictionary::new();
        let mut ids = Vec::new();
        for (i, (dict, content)) in streams.into_iter().enumerate() {
            let id = doc.add_object(Object::Stream(lopdf::Stream::new(dict, content)));
            xobjects.set(format!("Im{i}"), Object::Reference(id));
            ids.push(id);
        }
        one_page(&mut doc, dictionary! { "Resources" => dictionary! { "XObject" => xobjects } }, dictionary! { "MediaBox" => rect(612, 792) });
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        (bytes, ids)
    }

    /// The dictionary of an 8 by 1 one-bit picture under `filter`.
    fn bilevel(filter: Object) -> lopdf::Dictionary {
        dictionary! {
            "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 8, "Height" => 1,
            "ColorSpace" => name("DeviceGray"), "BitsPerComponent" => 1, "Filter" => filter,
        }
    }

    /// An RGB picture `side` pixels square as a JPEG at quality 95, with
    /// enough detail that Fast's re-encoding at a low quality is smaller.
    fn detailed_jpeg(side: usize) -> Vec<u8> {
        let rgb: Vec<u8> = (0..side * side * 3).map(|i| (i * 7919 % 251) as u8).collect();
        crate::encode_jpeg(&Image::from_rgb8(&rgb, side, side), 95.0, None).unwrap()
    }

    /// A four-component (CMYK) JPEG `side` pixels square.
    fn cmyk_jpeg(side: usize) -> Vec<u8> {
        let samples: Vec<u8> = (0..side * side * 4).map(|i| (i * 7919 % 251) as u8).collect();
        let mut comp = mozjpeg::Compress::new(mozjpeg::ColorSpace::JCS_CMYK);
        comp.set_size(side, side);
        comp.set_quality(95.0);
        let mut started = comp.start_compress(Vec::new()).unwrap();
        started.write_scanlines(&samples).unwrap();
        started.finish().unwrap()
    }

    /// /DP is the inline-image abbreviation of /DecodeParms, and pdf.js
    /// reads it on every stream, ahead of /DecodeParms. A globals stream
    /// named through /DP was never looked at and kept its comment, a stream
    /// with both was planned against the entry a viewer passes over, and a
    /// rewritten stream kept a /DP that no longer described its bytes.
    /// Strip refuses a stream it would look inside, or that names or is a
    /// globals stream, when it carries /DP; the other modes leave such a
    /// stream, and every globals stream it names, as they are.
    #[test]
    fn decode_parameters_abbreviated_as_dp_refuse_strip_and_are_left_alone_otherwise() {
        let commented = || [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat();
        let draws_on_symbols = [jb2_page(2), jb2_text(3, &[0])].concat();
        let mut cases: Vec<(&str, Vec<u8>, Vec<ObjectId>)> = Vec::new();

        let mut kept = Vec::new();
        let (bytes, _) = pdf_drawing(|doc| {
            let globals = add_stream(doc, commented());
            kept.push(globals);
            let mut dict = bilevel(name("JBIG2Decode"));
            dict.set("DP", globals_params(globals));
            vec![(dict, draws_on_symbols.clone())]
        });
        cases.push(("globals named only through /DP", bytes, std::mem::take(&mut kept)));

        let (bytes, _) = pdf_drawing(|doc| {
            let plain = add_stream(doc, jb2_symbols(0));
            let other = add_stream(doc, commented());
            kept.extend([plain, other]);
            let mut dict = bilevel(name("JBIG2Decode"));
            dict.set("DecodeParms", globals_params(plain));
            dict.set("DP", globals_params(other));
            vec![(dict, draws_on_symbols.clone())]
        });
        cases.push(("globals named through both /DecodeParms and /DP", bytes, std::mem::take(&mut kept)));

        let (bytes, _) = pdf_drawing(|_| {
            let mut dict = bilevel(Object::Array(vec![name("FlateDecode"), name("JBIG2Decode")]));
            dict.set("DP", Object::Array(vec![Object::Null, Object::Null]));
            vec![(dict, zlib_stored(&[jb2_page(1), jb2_ascii_comment(2, 1), jb2_generic(3)].concat()))]
        });
        cases.push(("a picture under Flate that carries /DP", bytes, Vec::new()));

        let (bytes, _) = pdf_drawing(|doc| {
            let globals = doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! { "DP" => dictionary! { "Predictor" => 1 } }, commented())));
            kept.push(globals);
            let mut dict = bilevel(name("JBIG2Decode"));
            dict.set("DecodeParms", globals_params(globals));
            vec![(dict, draws_on_symbols.clone())]
        });
        cases.push(("a globals stream that carries /DP", bytes, std::mem::take(&mut kept)));

        let (bytes, _) = pdf_drawing(|doc| {
            let globals = add_stream(doc, commented());
            kept.push(globals);
            let mut by_name = bilevel(name("JBIG2Decode"));
            by_name.set("DecodeParms", globals_params(globals));
            let mut by_dp = bilevel(name("JBIG2Decode"));
            by_dp.set("DP", globals_params(globals));
            vec![(by_name, draws_on_symbols.clone()), (by_dp, draws_on_symbols.clone())]
        });
        cases.push(("globals one picture names through /DecodeParms and another through /DP", bytes, std::mem::take(&mut kept)));

        for (case, bytes, globals) in cases {
            let Err(error) = strip_or_refusal(&bytes) else { panic!("{case}: Strip reported success") };
            assert!(error.to_string().contains("/DP"), "{case}: refused for another reason: {error}");
            untouched_when_not_strict(&bytes, case);
            let out = rewrite(&bytes, Mode::Fast, 0.0, 75.0, 0, None).unwrap_or_else(|e| panic!("{case}: {e}"));
            for id in globals {
                assert_eq!(stream_in(&out.data, id).content, stream_in(&bytes, id).content, "{case}: Fast changed a globals stream");
            }
        }

        let (bytes, ids) = pdf_drawing(|_| {
            let form = dictionary! {
                "Type" => name("XObject"), "Subtype" => name("Form"), "BBox" => rect(1, 1),
                "Filter" => name("FlateDecode"), "DP" => dictionary! { "Predictor" => 1 },
            };
            let mut photo = bilevel(name("DCTDecode"));
            photo.set("ColorSpace", name("DeviceRGB"));
            photo.set("BitsPerComponent", 8);
            vec![(form, zlib_stored(b"0 0 1 1 re f")), (photo, jpeg_with_exif())]
        });
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("a form that carries /DP and names no globals: {e}"));
        assert_eq!(stream_in(&out.data, ids[1]).content, SCAN_ONLY, "the picture beside the form kept its EXIF");

        let side = 128;
        let (bytes, ids) = pdf_drawing(|_| {
            let dict = dictionary! {
                "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => side as i64, "Height" => side as i64,
                "ColorSpace" => name("DeviceRGB"), "BitsPerComponent" => 8, "Filter" => name("DCTDecode"),
                "DP" => dictionary! { "ColorTransform" => 0 },
            };
            vec![(dict, detailed_jpeg(side))]
        });
        let out = rewrite(&bytes, Mode::Fast, 0.0, 40.0, 0, None).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(out.images_rewritten, 0, "Fast re-encoded a JPEG that carries /DP");
        assert_eq!(stream_in(&out.data, ids[0]).content, stream_in(&bytes, ids[0]).content, "Fast changed a JPEG that carries /DP");
    }

    /// `data` inside `layers` zlib streams, each one stored block holding
    /// the next.
    fn flate_layers(data: &[u8], layers: usize) -> Vec<u8> {
        (0..layers).fold(data.to_vec(), |inner, _| zlib_stored(&inner))
    }

    /// lopdf undoes at most `Stream::MAX_FILTERS` filters on one stream.
    /// squint undoes the filters before a picture's format, and a globals
    /// stream's, one at a time itself, so a chain of twenty thousand Flate
    /// layers was undone one by one, tens of gigabytes of copying for a file
    /// of a few megabytes. A longer chain than lopdf's is refused by Strip
    /// and left as it is otherwise.
    #[test]
    fn a_filter_chain_longer_than_lopdf_undoes_is_refused() {
        let cap = lopdf::Stream::MAX_FILTERS;
        let commented = [jb2_page(1), jb2_ascii_comment(2, 1), jb2_generic(3)].concat();
        let chain = |flate: usize, last: &[&str]| {
            Object::Array([vec![name("FlateDecode"); flate], last.iter().copied().map(name).collect()].concat())
        };

        let (bytes, _) = pdf_with_picture(chain(cap, &["JBIG2Decode"]), flate_layers(&commented, cap), |_, _| None);
        assert!(strip_or_refusal(&bytes).is_err(), "a picture under one filter more than lopdf undoes: Strip reported success");
        untouched_when_not_strict(&bytes, "a picture under one filter more than lopdf undoes");

        let (bytes, id) = pdf_with_picture(chain(cap - 1, &["JBIG2Decode"]), flate_layers(&commented, cap - 1), |_, _| None);
        assert_stripped_to(&bytes, id, &[jb2_page(1), jb2_generic(3)].concat(), "a picture under as many filters as lopdf undoes");

        let globals = [jb2_symbols(0), jb2_ascii_comment(1, 0)].concat();
        let picture = [jb2_page(2), jb2_text(3, &[0])].concat();
        let bytes = pdf_with_jbig2(&name("JBIG2Decode"), std::slice::from_ref(&picture), Some((Some(chain(cap + 1, &[])), flate_layers(&globals, cap + 1))));
        assert!(strip_or_refusal(&bytes).is_err(), "globals under one filter more than lopdf undoes: Strip reported success");
        untouched_when_not_strict(&bytes, "globals under one filter more than lopdf undoes");

        let bytes = pdf_with_jbig2(&name("JBIG2Decode"), std::slice::from_ref(&picture), Some((Some(chain(cap, &[])), flate_layers(&globals, cap))));
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("globals under as many filters as lopdf undoes: {e}"));
        let doc = Document::load_mem(&out.data).unwrap();
        let held: Vec<Vec<u8>> = doc
            .objects
            .values()
            .filter_map(|o| o.as_stream().ok())
            .filter(|s| !s.dict.has(b"Subtype") && !s.dict.has(b"Type"))
            .map(|s| s.decompressed_content().unwrap_or_else(|_| s.content.clone()))
            .collect();
        assert_eq!(held, vec![jb2_symbols(0)], "globals under as many filters as lopdf undoes: not stripped to their symbols");
    }

    /// A zlib stream ends with its Adler-32 checksum, and a writer may put
    /// an end of line after it. Every white-space byte at the end was cut
    /// off before the checksum was looked for, so a checksum whose last
    /// byte is itself white space was never found and a whole stream was
    /// refused.
    #[test]
    fn a_checksum_ending_in_a_white_space_byte_is_found() {
        let scan = [&[0xFF, 0xD8, 0xFF, 0xDA, 0x00, 0x02][..], &[0x11; 64], &[0xFF, 0xD9]].concat();
        for last in [0x09u8, 0x0A, 0x0C, 0x0D, 0x20] {
            let jpeg = (0..=255u8)
                .map(|k| {
                    let exif = [&b"Exif\0\0GPS 33.4484N 112.0740W "[..], &[k]].concat();
                    [&[0xFF, 0xD8, 0xFF, 0xE1][..], &((exif.len() + 2) as u16).to_be_bytes(), &exif, &scan[2..]].concat()
                })
                .find(|jpeg| adler(jpeg).to_be_bytes()[3] == last)
                .unwrap();
            let stored = [zlib_stored(&jpeg), b"\n".to_vec()].concat();
            assert_eq!(undone("FlateDecode", Object::Null, &stored), jpeg, "{last:#04x}: lopdf does not inflate the fixture");
            let (bytes, id) = pdf_with_picture(Object::Array(vec![name("FlateDecode"), name("DCTDecode")]), stored, |_, _| None);
            let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("a checksum ending in {last:#04x}: {e}"));
            let picture = stream_in(&out.data, id);
            let held = match picture.dict.get(b"Filter").unwrap() {
                Object::Array(_) => inflate(&picture.content),
                _ => picture.content.clone(),
            };
            assert_eq!(held, scan, "a checksum ending in {last:#04x}: the EXIF survived or the scan changed");
        }
    }

    /// A file attached to a PDF is the user's file, and no mode reads or
    /// changes it. Found by its format, an attached JPEG stored under
    /// DCTDecode lost its EXIF to Strip. Whatever a reachable /EF names is
    /// left byte for byte in every mode, and counted as it was.
    #[test]
    fn an_attached_picture_is_left_as_it_is_and_counted() {
        let mut ids = Vec::new();
        let bytes = pdf_with_filespecs(|doc| {
            let typed = doc.add_object(Object::Stream(lopdf::Stream::new(
                dictionary! { "Type" => name("EmbeddedFile"), "Filter" => name("DCTDecode") },
                jpeg_with_exif(),
            )));
            let untyped = doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! { "Filter" => name("DCTDecode") }, jpeg_with_exif())));
            ids.extend([typed, untyped]);
            vec![
                filespec(doc, dictionary! { "F" => Object::Reference(typed) }),
                filespec(doc, dictionary! { "UF" => Object::Reference(untyped) }),
            ]
        });
        for mode in [Mode::Strip, Mode::Fast] {
            let out = rewrite(&bytes, mode, 80.0, 75.0, 8, None).unwrap_or_else(|e| panic!("{mode:?}: {e}"));
            assert_eq!(out.attachments, 2, "{mode:?} did not count the attached files");
            for &id in &ids {
                let file = stream_in(&out.data, id);
                assert_eq!(file.content, jpeg_with_exif(), "{mode:?} changed an attached file");
                assert_eq!(file.dict.get(b"Filter").unwrap(), &name("DCTDecode"), "{mode:?} changed an attached file's filter");
            }
        }
    }

    /// Only a file a reader can open is an attachment. A filespec nothing
    /// reaches leaves with the save, so the drawn picture it names is still
    /// a picture and still loses its EXIF.
    #[test]
    fn a_picture_named_by_a_filespec_nothing_reaches_is_still_stripped() {
        let mut doc = Document::with_version("1.5");
        let picture = doc.add_object(Object::Stream(lopdf::Stream::new(
            dictionary! {
                "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 1, "Height" => 1,
                "ColorSpace" => name("DeviceRGB"), "BitsPerComponent" => 8, "Filter" => name("DCTDecode"),
            },
            jpeg_with_exif(),
        )));
        doc.add_object(dictionary! { "Type" => name("Filespec"), "EF" => dictionary! { "F" => Object::Reference(picture) } });
        one_page(
            &mut doc,
            dictionary! { "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => Object::Reference(picture) } } },
            dictionary! { "MediaBox" => rect(612, 792) },
        );
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        let out = strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(stream_in(&out.data, picture).content, SCAN_ONLY, "the EXIF survived");
        assert_eq!(out.attachments, 0);
    }

    /// /Filter null means no filter. Any stream whose /Filter did not read
    /// as names was taken for a picture, so a content stream or a font with
    /// /Filter null refused Strip. A stream whose filters do not read is
    /// still taken for one when it is an image or names a picture format.
    #[test]
    fn a_null_filter_is_no_filter() {
        let mut doc = Document::with_version("1.5");
        let null = doc.add_object(Object::Null);
        let contents = doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! { "Filter" => Object::Null }, b"0 0 1 1 re f".to_vec())));
        doc.add_object(Object::Stream(lopdf::Stream::new(dictionary! { "Filter" => Object::Reference(null) }, b"a font program".to_vec())));
        doc.add_object(Object::Stream(lopdf::Stream::new(
            dictionary! { "Filter" => Object::Array(vec![name("FlateDecode"), Object::Integer(5)]) },
            b"neither drawn nor a picture".to_vec(),
        )));
        let samples = doc.add_object(Object::Stream(lopdf::Stream::new(
            dictionary! {
                "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => 1, "Height" => 1,
                "ColorSpace" => name("DeviceRGB"), "BitsPerComponent" => 8, "Filter" => Object::Null,
            },
            vec![0, 0, 0],
        )));
        one_page(
            &mut doc,
            dictionary! {
                "Contents" => Object::Reference(contents),
                "Resources" => dictionary! { "XObject" => dictionary! { "Im0" => Object::Reference(samples) } },
            },
            dictionary! { "MediaBox" => rect(612, 792) },
        );
        let mut bytes = Vec::new();
        doc.save_to(&mut bytes).unwrap();
        strip_or_refusal(&bytes).unwrap_or_else(|e| panic!("streams under /Filter null: {e}"));

        for (case, dict) in [
            ("an image under a filter that is not a name", bilevel(Object::Array(vec![name("FlateDecode"), Object::Integer(5)]))),
            ("a stream naming a picture format beside one that is not a name", dictionary! { "Filter" => Object::Array(vec![Object::Integer(5), name("DCTDecode")]) }),
        ] {
            let (bytes, _) = pdf_drawing(|_| vec![(dict, jpeg_with_exif())]);
            assert!(strip_or_refusal(&bytes).is_err(), "{case}: Strip reported success");
        }
    }

    /// Fast re-encodes a picture as an RGB or grey JPEG and sets only the
    /// entries that describe one. A JPEG found under another filter, which
    /// Fast did not read before, is re-encoded only when that is all there
    /// is to it: a colour space squint reads, and nothing that maps its
    /// samples (/Decode), masks it (/Mask, /SMaskInData) or names an entry by
    /// the abbreviation a viewer reads first. A CMYK JPEG with the inverted
    /// /Decode Photoshop writes came back as DeviceRGB under an eight-entry
    /// /Decode.
    #[test]
    fn fast_leaves_a_jpeg_under_another_filter_unless_it_is_plain_rgb_or_grey() {
        let side = 128;
        let rgb = detailed_jpeg(side);
        let inverted: Vec<Object> = [1, 0, 1, 0, 1, 0, 1, 0].into_iter().map(Object::Integer).collect();
        let cases: Vec<(&str, Vec<u8>, lopdf::Dictionary, usize)> = vec![
            ("CMYK under the inverted /Decode", cmyk_jpeg(side), dictionary! { "ColorSpace" => name("DeviceCMYK"), "Decode" => inverted.clone() }, 0),
            ("CMYK", cmyk_jpeg(side), dictionary! { "ColorSpace" => name("DeviceCMYK") }, 0),
            ("RGB under /Decode", rgb.clone(), dictionary! { "ColorSpace" => name("DeviceRGB"), "Decode" => inverted[..6].to_vec() }, 0),
            ("RGB under /D", rgb.clone(), dictionary! { "ColorSpace" => name("DeviceRGB"), "D" => inverted[..6].to_vec() }, 0),
            ("RGB with a colour-key /Mask", rgb.clone(), dictionary! { "ColorSpace" => name("DeviceRGB"), "Mask" => vec![Object::Integer(0); 6] }, 0),
            ("RGB with /SMaskInData", rgb.clone(), dictionary! { "ColorSpace" => name("DeviceRGB"), "SMaskInData" => 1 }, 0),
            ("RGB sized by /W and /H", rgb.clone(), dictionary! { "ColorSpace" => name("DeviceRGB"), "W" => side as i64, "H" => side as i64 }, 0),
            ("RGB named by /CS", rgb.clone(), dictionary! { "ColorSpace" => name("DeviceRGB"), "CS" => name("DeviceRGB") }, 0),
            ("RGB with /BPC", rgb.clone(), dictionary! { "ColorSpace" => name("DeviceRGB"), "BPC" => 8 }, 0),
            ("RGB with /IM", rgb.clone(), dictionary! { "ColorSpace" => name("DeviceRGB"), "IM" => false }, 0),
            ("plain RGB", rgb, dictionary! { "ColorSpace" => name("DeviceRGB") }, 1),
        ];
        for (case, jpeg, extra, rewritten) in cases {
            let (bytes, ids) = pdf_drawing(|_| {
                let mut dict = dictionary! {
                    "Type" => name("XObject"), "Subtype" => name("Image"), "Width" => side as i64, "Height" => side as i64,
                    "BitsPerComponent" => 8, "Filter" => Object::Array(vec![name("FlateDecode"), name("DCTDecode")]),
                };
                for (key, value) in extra.iter() {
                    dict.set(key.clone(), value.clone());
                }
                vec![(dict, deflated(&jpeg))]
            });
            let out = rewrite(&bytes, Mode::Fast, 0.0, 40.0, 0, None).unwrap_or_else(|e| panic!("{case}: {e}"));
            assert_eq!(out.images_rewritten, rewritten, "{case}");
            if rewritten == 0 {
                let picture = stream_in(&out.data, ids[0]);
                for (key, value) in extra.iter() {
                    assert_eq!(picture.dict.get(key).ok(), Some(value), "{case}: Fast changed /{}", String::from_utf8_lossy(key));
                }
            }
        }
    }

    /// Bytes the current thread has allocated and not freed, and the most
    /// there have been since the peak was last set, so a test can measure
    /// what one call holds at once while other tests run on other threads.
    struct Counting;

    thread_local! {
        static HELD: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
        static PEAK: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
    }

    fn count(change: isize) {
        let _ = HELD.try_with(|held| {
            let now = held.get() + change;
            held.set(now);
            let _ = PEAK.try_with(|peak| peak.set(peak.get().max(now)));
        });
    }

    // SAFETY: every call goes to `System` with the arguments it was given,
    // so `System`'s guarantees are this allocator's.
    unsafe impl std::alloc::GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            count(layout.size() as isize);
            // SAFETY: the caller's guarantees for `layout` pass on unchanged.
            unsafe { std::alloc::System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: std::alloc::Layout) -> *mut u8 {
            count(layout.size() as isize);
            // SAFETY: the caller's guarantees for `layout` pass on unchanged.
            unsafe { std::alloc::System.alloc_zeroed(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: std::alloc::Layout) {
            count(-(layout.size() as isize));
            // SAFETY: `ptr` came from `System` with `layout`, since every
            // allocation here is `System`'s.
            unsafe { std::alloc::System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: std::alloc::Layout, new_size: usize) -> *mut u8 {
            // SAFETY: `ptr` came from `System` with `layout`, and the caller's
            // guarantees for `new_size` pass on unchanged.
            let moved = unsafe { std::alloc::System.realloc(ptr, layout, new_size) };
            if !moved.is_null() {
                count(new_size as isize - layout.size() as isize);
            }
            moved
        }
    }

    #[global_allocator]
    static ALLOCATOR: Counting = Counting;

    /// Metadata is taken out of one stream at a time. Every picture's
    /// cleaned bytes were held until all were written, so a small file of
    /// pictures that each inflate to hundreds of megabytes held all of them
    /// at once.
    #[test]
    fn pictures_are_stripped_one_at_a_time() {
        const REGION: usize = 2 << 20;
        const PICTURES: usize = 24;
        let region = jb2(&jb2_header(3, &[0x26, 0x00, 0x01]), &vec![0; REGION]);
        let picture = deflated(&[jb2_page(1), jb2_ascii_comment(2, 1), region].concat());
        let chain = Object::Array(vec![name("FlateDecode"), name("JBIG2Decode")]);
        let bytes = pdf_with_jbig2(&chain, &vec![picture; PICTURES], None);
        let mut doc = Document::load_mem(&bytes).unwrap();
        let before = HELD.with(std::cell::Cell::get);
        PEAK.with(|peak| peak.set(before));
        let removed = strip_image_metadata(&mut doc, true).unwrap_or_else(|e| panic!("{e}"));
        let held = PEAK.with(std::cell::Cell::get) - before;
        assert_eq!(removed, PICTURES, "not every picture lost its comment");
        assert!(held < (8 * REGION) as isize, "stripping held {held} bytes at once for {PICTURES} pictures of {REGION} bytes each");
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
        // One bit per pixel. A JPEG of fax-coded text is both larger and worse,
        // and JPEG 2000 is a format nothing in this tree can read.
        for filter in [&b"CCITTFaxDecode"[..], b"JPXDecode", b"JBIG2Decode"] {
            assert!(is_untouchable_filter(filter), "{filter:?} must be left alone");
        }
        for filter in [&b"DCTDecode"[..], b"FlateDecode", b"LZWDecode"] {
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
    /// a tiling pattern the page fills with, or an annotation's appearance,
    /// given directly or under an appearance state.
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

    /// Content streams, where they are drawn from, and whether Strip must
    /// refuse the document that draws them.
    fn inline_image_fixtures() -> Vec<(&'static str, &'static str, Vec<u8>, bool)> {
        let dct = inline_image("/F /DCT", &jpeg_with_exif());
        // Image data holding the bytes "EI" between white space, followed by
        // bytes that are not content, then the image's real end.
        let tricky_raw = b"BI /W 8 /H 1 /BPC 8 /CS /G\nID \nEI\n)Z(Z\nEI\n".to_vec();
        let mut fixtures = vec![
            ("dct_abbreviated", "page_contents", dct.clone(), true),
            ("dct_full_name", "page_contents", inline_image("/Filter /DCTDecode", &jpeg_with_exif()), true),
            ("dct_under_ascii_hex", "page_contents", inline_image("/F [/AHx /DCT]", &hex_data(&jpeg_with_exif())), true),
            ("dct_under_ascii_hex_full_names", "page_contents",
                inline_image("/Filter [/ASCIIHexDecode /DCTDecode]", &hex_data(&jpeg_with_exif())), true),
            ("jpx", "page_contents", inline_image("/F /JPXDecode", b"\x00\x00\x00\x0cjP  \r\n\x87\nGPS"), true),
            ("jbig2", "page_contents", inline_image("/F /JBIG2Decode", b"SQUINT-CANARY-GPS"), true),
            ("unknown_filter", "page_contents", inline_image("/F /NoSuchDecode", b"SQUINT-CANARY-GPS"), true),
            // No EI after the data: the stream cannot be read to its end.
            ("no_end_of_image", "page_contents", b"q BI /W 1 /H 1 /BPC 8 /CS /G ID x Q".to_vec(), true),
            // A sample-coded picture whose data holds "EI", then a JPEG one.
            ("dct_after_data_holding_ei", "page_contents", [&tricky_raw[..], &dct].concat(), true),
            ("flate", "page_contents", inline_image("/F /Fl", &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]), false),
            ("flate_full_name", "page_contents",
                inline_image("/Filter /FlateDecode", &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]), false),
            ("ascii_hex", "page_contents", inline_image("/F /AHx", b"FF00FF>"), false),
            ("ascii85_then_flate", "page_contents", inline_image("/F [/A85 /Fl] /DP [null null]", b"GapM<~>"), false),
            ("run_length", "page_contents", inline_image("/F /RL", b"\x02abc\x80"), false),
            ("lzw", "page_contents", inline_image("/F /LZW /DP << /EarlyChange 1 >>", b"\x80\x0b\x60\x50\x22\x0c\x0c\x85\x01"), false),
            ("ccitt", "page_contents", inline_image("/F /CCF /DP << /K -1 /Columns 1 >>", b"\x00\x10\x20"), false),
            ("unfiltered", "page_contents", inline_image("", b"\x01\x02\x03"), false),
            ("data_holding_ei", "page_contents", tricky_raw, false),
            ("data_holding_bi", "page_contents", b"BI /W 12 /H 1 /BPC 8 /CS /G ID BI /F/DCT ID\nEI\n".to_vec(), false),
            ("bi_and_ei_in_strings", "page_contents",
                b"BT /F1 12 Tf (BI /F /DCT ID x EI) Tj [(BI) 10 (EI)] TJ ET % BI /F /DCT ID\n".to_vec(), false),
            ("no_inline_image", "page_contents", b"q 1 0 0 1 0 0 cm 0 0 10 10 re f Q".to_vec(), false),
        ];
        for place in ["page_contents_array", "form_xobject", "type3_glyph", "tiling_pattern", "annotation_appearance",
            "annotation_appearance_state"]
        {
            fixtures.push(("dct_abbreviated", place, dct.clone(), true));
            fixtures.push(("flate", place, inline_image("/F /Fl", &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]), false));
        }
        fixtures
    }

    /// An inline image stored as a JPEG, JPEG 2000 or JBIG2 carries what
    /// those formats carry, EXIF and GPS included, inside its data, and
    /// Strip did not look at inline images at all.
    #[test]
    fn strip_refuses_inline_pictures_it_cannot_look_inside() {
        for (name, place, content, refused) in inline_image_fixtures() {
            let bytes = drawn_in(place, &content);
            match (rewrite(&bytes, Mode::Strip, 0.0, 0.0, 0, None), refused) {
                (Ok(_), true) => panic!("{name} in {place}: Strip reported success"),
                (Err(e), false) => panic!("{name} in {place}: refused: {e}"),
                (Err(e), true) => assert!(e.to_string().contains("inline"), "{name} in {place}: refused for another reason: {e}"),
                (Ok(_), false) => {}
            }
        }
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

    /// Only Strip claims the metadata is gone; the other modes leave inline
    /// images as they found them, as before.
    #[test]
    fn inline_pictures_do_not_refuse_the_other_modes() {
        for (name, place, content, _) in inline_image_fixtures() {
            let bytes = drawn_in(place, &content);
            for mode in [Mode::Fast, Mode::Quality] {
                rewrite(&bytes, mode, 80.0, 75.0, 8, Some(DEFAULT_MAX_DPI)).unwrap_or_else(|e| panic!("{name} in {place}: {mode:?}: {e}"));
            }
        }
    }
}
