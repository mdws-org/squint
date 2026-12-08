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
        // The stream is a JPEG exactly as it would be on disk, so it goes
        // through the same decoder every other JPEG here does.
        Some(b"DCTDecode") => Image::decode(&stream.content).ok(),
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
        let is_image = stream
            .dict
            .get(b"Subtype")
            .and_then(|o| o.as_name())
            .map(|n| n == b"Image")
            .unwrap_or(false);
        if !is_image {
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
    let metadata_removed = orphaned
        + scripts
        + strip_document_metadata(&mut doc)
        + strip_image_metadata(&mut doc, mode == Mode::Strip)?;

    // Strip means the pixels are not touched, in a PDF as anywhere else. The
    // document's own metadata has already gone, and so has the EXIF inside its
    // JPEG pictures; their scans keep every byte they arrived with.
    if mode == Mode::Strip {
        // Removing metadata must not have changed or removed a JBIG2 stream
        // or a globals stream one draws on.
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
        if filter.as_deref().map(is_untouchable_filter).unwrap_or(false) {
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
/// first. Outer filters are undone and the stripped JPEG is stored bare.
///
/// JPEG 2000 pictures lose their XML, UUID and other non-picture boxes and
/// their codestream comments the same way.
///
/// With `strict`, which Strip asks for, a picture whose filters cannot be
/// undone, whose JPEG or JPEG 2000 data does not walk, or which is stored
/// under a filter this does not know refuses the document, because what it
/// carries cannot be shown to be gone. A JBIG2 picture is left as it is:
/// Strip has checked it already (`jbig2_streams`). Returns the number of
/// pictures that lost metadata.
fn strip_image_metadata(doc: &mut Document, strict: bool) -> Result<usize, Error> {
    let unreadable = || Error::Decode("a picture inside this PDF could not be read, so its metadata cannot be shown to be removed".into());
    let mut work = Vec::new();
    for (id, object) in &doc.objects {
        let Ok(stream) = object.as_stream() else { continue };
        let is_image = stream.dict.get(b"Subtype").and_then(|o| o.as_name()).map(|n| n == b"Image").unwrap_or(false);
        if !is_image || !stream.dict.has(b"Filter") {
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
    for (id, filters) in work {
        let Ok(stream) = doc.get_object_mut(id).and_then(Object::as_stream_mut) else { continue };
        let outer = &filters[..filters.len() - 1];
        let jpeg = if outer.is_empty() {
            stream.content.clone()
        } else {
            let mut wrapper = lopdf::Dictionary::new();
            wrapper.set("Filter", Object::Array(outer.iter().map(|n| Object::Name(n.clone())).collect()));
            if let (1, Ok(Object::Array(params))) = (outer.len(), stream.dict.get(b"DecodeParms")) {
                if let Some(Object::Dictionary(first)) = params.first() {
                    wrapper.set("DecodeParms", first.clone());
                }
            }
            match lopdf::Stream::new(wrapper, stream.content.clone()).decompressed_content_with_limit(MAX_DECODED) {
                Ok(bytes) => bytes,
                Err(_) if strict => return Err(unreadable()),
                Err(_) => continue,
            }
        };
        let last = &filters[filters.len() - 1];
        let clean = if last == b"JPXDecode" {
            match strip_jpx(&jpeg) {
                Some(clean) => clean,
                None if strict => return Err(unreadable()),
                None => continue,
            }
        } else {
            match crate::strip_jpeg_file(&jpeg, 1) {
                Ok(Some((clean, _))) => clean,
                Ok(None) if strict => return Err(unreadable()),
                Err(e) if strict => return Err(e),
                _ => continue,
            }
        };
        if clean == jpeg {
            continue;
        }
        let inner_params = match stream.dict.get(b"DecodeParms") {
            Ok(Object::Array(params)) => params.last().filter(|p| p.as_dict().is_ok()).cloned(),
            Ok(params @ Object::Dictionary(_)) if outer.is_empty() => Some(params.clone()),
            _ => None,
        };
        stream.dict.set("Filter", Object::Name(last.clone()));
        match inner_params {
            Some(params) => stream.dict.set("DecodeParms", params),
            None => {
                stream.dict.remove(b"DecodeParms");
            }
        }
        stream.set_content(clean);
        stripped += 1;
    }
    Ok(stripped)
}

/// Decoded size allowed for one picture's outer filters, against a stream
/// built to expand without limit.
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

/// Refuse, for Strip, a document with a stream whose /F holds a name or an
/// array, through references, or that has /DP at all. pdf.js and MuPDF read
/// these as /Filter and /DecodeParms, pdf.js even ahead of /Filter, where the
/// standard gives /F a file specification (a string or a dictionary), so
/// which filter decodes such a stream depends on the viewer.
fn refuse_abbreviated_filters(doc: &Document) -> Result<(), Error> {
    let filter_like = |dict: &lopdf::Dictionary| {
        dict.has(b"DP")
            || dict
                .get(b"F")
                .and_then(|f| doc.dereference(f))
                .is_ok_and(|(_, f)| matches!(f, Object::Name(_) | Object::Array(_)))
    };
    if doc.objects.values().filter_map(|o| o.as_stream().ok()).any(|s| filter_like(&s.dict)) {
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
    let is_jbig2 = |o: &Object| doc.dereference(o).is_ok_and(|(_, o)| o.as_name().is_ok_and(|n| n == b"JBIG2Decode"));
    match dict.get(b"Filter").and_then(|f| doc.dereference(f)) {
        Ok((_, Object::Array(filters))) => filters.iter().any(is_jbig2),
        Ok((_, filter)) => is_jbig2(filter),
        Err(_) => false,
    }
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
    let inflated = inflate_whole(&stream.content, *budget)?;
    *budget = budget.saturating_sub(inflated.len());
    Some(inflated)
}

/// `stored` inflated, when it is a whole zlib stream (`zlib_intact`) that
/// inflates to at most `limit` bytes.
fn inflate_whole(stored: &[u8], limit: usize) -> Option<Vec<u8>> {
    let mut dict = lopdf::Dictionary::new();
    dict.set("Filter", Object::Name(b"FlateDecode".to_vec()));
    let inflated = lopdf::Stream::new(dict, stored.to_vec()).decompressed_content_with_limit(limit).ok()?;
    zlib_intact(stored, &inflated).then_some(inflated)
}

/// Whether `stored` is a zlib stream (RFC 1950) that ends with the checksum
/// of `inflated`, which is what lopdf made of it: a header naming deflate,
/// a window zlib allows and no preset dictionary, and the Adler-32 of
/// `inflated` as its last four bytes, or as four bytes followed only by
/// white space. lopdf hands back whatever it inflated before an error or
/// the end of the input, so a stream cut off before its final block, or
/// damaged, fails here unless its last four bytes happen to be the checksum
/// of what came out. The checksum's own bytes may be white space, so each
/// length of trailing white space is tried.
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

    /// `content` under Flate, as lopdf compresses it.
    fn deflated(content: &[u8]) -> Vec<u8> {
        let mut stream = lopdf::Stream::new(dictionary! {}, content.to_vec());
        stream.compress().unwrap();
        assert!(stream.dict.has(b"Filter"), "lopdf did not compress the fixture");
        stream.content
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
