//! HEIF containers, which is what an iPhone camera writes.
//!
//! A HEIF is not a stream of segments like a JPEG or a chain of chunks like a
//! PNG. It is a tree of ISOBMFF boxes, and the picture is stored as *items*: a
//! grid of coded tiles, each declared in `iinf` and located by `iloc` as an
//! offset and a length into the `mdat` blob at the end. EXIF and XMP are items
//! too, sitting in that same blob alongside the tiles.
//!
//! That shape decides how metadata is removed here. Cutting the bytes out would
//! move everything after them, and every offset in `iloc` is absolute, so each
//! one would have to be found and rewritten — a great deal of arithmetic where a
//! single mistake produces a file that opens and shows the wrong thing.
//! Overwriting the payloads where they lie destroys them just as completely and
//! moves nothing. The file keeps a few kilobytes of dead space, which is a fair
//! price for an operation whose purpose is removal rather than size.
//!
//! ImageIO looks like it should do this and does not. Asking
//! `CGImageDestinationCopyImageSource` to drop metadata works on JPEG and, on
//! HEIF, returns success having changed nothing at all — measured on a
//! photograph whose GPS, EXIF and maker note all survived a copy that reported
//! itself as having excluded them.

/// Item types holding metadata rather than picture.
///
/// `Exif` is the EXIF block, carrying GPS, camera identity and timestamps.
/// `mime` is how XMP is stored in a HEIF.
const METADATA_ITEMS: [&[u8; 4]; 2] = [b"Exif", b"mime"];

/// Whether these bytes are a HEIF container.
///
/// The brand list is the set an Apple camera and its exports actually write.
pub fn is_heif(bytes: &[u8]) -> bool {
    if !has_ftyp(bytes) {
        return false;
    }
    matches!(
        &bytes[8..12],
        b"heic" | b"heix" | b"heim" | b"heis" | b"hevc" | b"hevx" | b"mif1" | b"msf1" | b"miaf"
    ) && !is_avif(bytes)
}

/// Whether these bytes are an AVIF container.
///
/// AVIF is the same ISOBMFF tree as a HEIF with AV1 in the tiles instead of
/// HEVC, so everything below reads one exactly as it reads the other. The two
/// are told apart only to name the format in a message and in `converted_from`.
///
/// The compatible-brand list is consulted as well as the major brand: an AVIF
/// written with `mif1` as its major brand is common, and it is matched by the
/// HEIF brand list above, so major brand alone would call it a HEIC.
pub fn is_avif(bytes: &[u8]) -> bool {
    if !has_ftyp(bytes) {
        return false;
    }
    let avif_brand = |b: &[u8]| b == b"avif" || b == b"avis";
    avif_brand(&bytes[8..12]) || compatible_brands(bytes).any(avif_brand)
}

/// Whether these bytes are one of the ISOBMFF pictures read here.
pub fn is_isobmff_image(bytes: &[u8]) -> bool {
    is_heif(bytes) || is_avif(bytes)
}

/// Brands whose files hold a sequence of pictures rather than one.
///
/// `avis` is the AVIF image sequence, the animated counterpart of `avif`.
/// `msf1` is its HEIF equivalent, and `hevc` and `hevx` are the HEVC-coded
/// sequences that sit beside the `heic` and `heix` single images. The naming
/// invites the mistake: `heic` is one picture and `hevc` is many, a letter
/// apart.
const SEQUENCE_BRANDS: [&[u8; 4]; 4] = [b"avis", b"msf1", b"hevc", b"hevx"];

/// Whether this container holds a sequence of pictures rather than one.
///
/// Image I/O will decode a sequence to its primary frame, which would quietly
/// turn it into a single JPEG — the loss an animated WebP is refused to avoid,
/// arriving by another door. A sequence is refused for re-encoding; its
/// metadata can still be stripped, which leaves the frames where they are.
pub fn is_image_sequence(bytes: &[u8]) -> bool {
    if !has_ftyp(bytes) {
        return false;
    }
    let sequence = |b: &[u8]| SEQUENCE_BRANDS.iter().any(|s| s[..] == *b);
    sequence(&bytes[8..12]) || compatible_brands(bytes).any(sequence)
}

/// The name for the container, for a message and for `converted_from`.
pub fn container_name(bytes: &[u8]) -> &'static str {
    if is_avif(bytes) {
        "AVIF"
    } else {
        "HEIC"
    }
}

fn has_ftyp(bytes: &[u8]) -> bool {
    bytes.len() >= 12 && &bytes[4..8] == b"ftyp"
}

/// The brands listed after the major brand and minor version in `ftyp`.
///
/// The `ftyp` box's declared size bounds the walk; a size that runs past the
/// bytes given yields nothing rather than reading whatever follows.
fn compatible_brands(bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    let size = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    // The list begins at sixteen, after the major brand and the minor version.
    // A file can be an `ftyp` and stop before that — twelve bytes is a whole
    // major brand — so the start is clamped as well as the end, and a range
    // that would begin past the last byte collapses to an empty one.
    let start = 16.min(bytes.len());
    let declared = if (16..=bytes.len()).contains(&size) {
        size
    } else {
        start
    };
    // `size` is the box's own declaration and a file may declare anything. A
    // declaration reaching past the header swallows whatever boxes follow and
    // scans them four bytes at a time for `avif` or `avis` — which is what
    // decides whether this picture is named an AVIF and whether it is refused
    // as a sequence. A real brand list is short, so the scan is bounded and a
    // false size cannot reach beyond the header it belongs to.
    const MAX_BRANDS: usize = 32;
    let end = declared.min(start.saturating_add(MAX_BRANDS * 4));
    bytes[start..end].as_chunks::<4>().0.iter().map(|brand| brand.as_slice())
}

/// One box: where it starts, how long it is, and how much of that is header.
struct Box {
    at: usize,
    size: usize,
    header: usize,
}

impl Box {
    fn body(&self) -> std::ops::Range<usize> {
        self.at + self.header..self.at + self.size
    }
}

/// Read the boxes laid out in `range`, without recursing.
fn boxes(bytes: &[u8], range: std::ops::Range<usize>) -> Vec<(&[u8], Box)> {
    let mut out = Vec::new();
    let mut i = range.start;
    while i + 8 <= range.end {
        let size = u32::from_be_bytes([bytes[i], bytes[i + 1], bytes[i + 2], bytes[i + 3]]) as usize;
        let kind = &bytes[i + 4..i + 8];
        let (size, header) = match size {
            // A size of one means the real size is the following 64 bits.
            1 if i + 16 <= range.end => {
                let mut wide = [0u8; 8];
                wide.copy_from_slice(&bytes[i + 8..i + 16]);
                (u64::from_be_bytes(wide) as usize, 16)
            }
            // A size of zero means the box runs to the end of its parent.
            0 => (range.end - i, 8),
            n => (n, 8),
        };
        // `size` comes from a 64-bit field a file is free to fill with anything,
        // so the sum is checked rather than taken. Left to wrap, a size near the
        // top of the address space lands `i + size` *below* `range.end`, passes
        // for a box that fits, and then moves `i` backwards — a walk that never
        // reaches the end, growing `out` until the machine gives up.
        let Some(past) = i.checked_add(size) else {
            break;
        };
        if size < header || past > range.end {
            break;
        }
        out.push((kind, Box { at: i, size, header }));
        i += size;
    }
    out
}

/// Find a box by kind inside the file-level `meta`, where HEIF puts the item
/// index (`iinf`, `iloc`).
///
/// `None` unless the file has one such box in one place. A second copy at the
/// top level, a second `meta`, or a second copy inside `meta` is an index a
/// reader may take instead of the one read here, so metadata it locates
/// could survive a strip that read the other.
///
/// `meta` is a full box, so its children start four bytes into its body, past
/// the version and flags.
fn find(bytes: &[u8], kind: &[u8]) -> Option<Box> {
    let top = boxes(bytes, 0..bytes.len());
    if top.iter().any(|(k, _)| *k == kind) {
        return None;
    }
    let mut metas = top.into_iter().filter(|(k, _)| *k == b"meta");
    let (Some((_, meta)), None) = (metas.next(), metas.next()) else {
        return None;
    };
    let children = meta.at + meta.header + 4..meta.at + meta.size;
    let mut found = boxes(bytes, children).into_iter().filter(|(k, _)| *k == kind);
    match (found.next(), found.next()) {
        (Some((_, b)), None) => Some(b),
        _ => None,
    }
}

/// One entry of `iinf`: the item's identifier, its type, and for a `mime`
/// item the content type that says what the bytes are.
struct ItemInfo {
    id: u32,
    kind: [u8; 4],
    content_type: Vec<u8>,
}

/// Every item declared in `iinf`.
///
/// Each field is read from inside its own `infe` entry. An entry too short to
/// hold the fields its version declares is skipped rather than read into the
/// next one.
fn item_types(bytes: &[u8], iinf: &Box) -> Vec<ItemInfo> {
    let body = &bytes[iinf.body()];
    if body.is_empty() {
        return Vec::new();
    }
    // A FullBox: one version byte, three flag bytes, then a count whose width
    // depends on the version.
    let mut at = if body[0] == 0 { 6 } else { 8 };
    let mut out = Vec::new();
    while at + 12 <= body.len() {
        let size = u32::from_be_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]) as usize;
        if size < 12 || at + size > body.len() {
            break;
        }
        let entry = &body[at..at + size];
        if &entry[4..8] == b"infe" {
            // After the 12-byte FullBox header: version 2 numbers items in
            // sixteen bits and version 3 in thirty-two, then two bytes of
            // protection index, then the four-byte type.
            let (id, type_at) = match entry[8] {
                2 if size >= 20 => (u16::from_be_bytes([entry[12], entry[13]]) as u32, 16),
                3 if size >= 22 => (u32::from_be_bytes([entry[12], entry[13], entry[14], entry[15]]), 18),
                _ => {
                    at += size;
                    continue;
                }
            };
            let mut kind = [0u8; 4];
            kind.copy_from_slice(&entry[type_at..type_at + 4]);
            // A `mime` item's name and content type follow as two
            // null-terminated strings.
            let mut content_type = Vec::new();
            if &kind == b"mime" {
                let rest = &entry[type_at + 4..];
                if let Some(name_end) = rest.iter().position(|b| *b == 0) {
                    let after = &rest[name_end + 1..];
                    let len = after.iter().position(|b| *b == 0).unwrap_or(after.len());
                    content_type = after[..len].to_vec();
                }
            }
            out.push(ItemInfo { id, kind, content_type });
        }
        at += size;
    }
    out
}

/// Where one item's bytes are.
struct ItemPlace {
    id: u32,
    /// Absolute ranges in this file, as (start, length). Empty for an item
    /// stored any other way.
    extents: Vec<(usize, usize)>,
    /// True only when the item lies in this file at absolute offsets:
    /// `construction_method` 0 and data reference 0. Anything else (inside
    /// `idat`, built from other items, or in another file) is not located here,
    /// and overwriting by guess risks part of the picture.
    in_place: bool,
}

/// Where each item's bytes are, by item identifier.
fn item_extents(bytes: &[u8], iloc: &Box) -> Option<Vec<ItemPlace>> {
    let body = &bytes[iloc.body()];
    if body.len() < 8 {
        return None;
    }
    let version = body[0];
    // Four bytes of version and flags, two of field widths, then the item
    // count: two bytes wide before version 2 and four from version 2 on.
    if version >= 2 && body.len() < 10 {
        return None;
    }
    let mut at = 4;

    let offset_size = (body[at] >> 4) as usize;
    let length_size = (body[at] & 0xF) as usize;
    let base_size = (body[at + 1] >> 4) as usize;
    let index_size = (body[at + 1] & 0xF) as usize;
    at += 2;

    let count = if version < 2 {
        let n = u16::from_be_bytes([body[at], body[at + 1]]) as usize;
        at += 2;
        n
    } else {
        let n = u32::from_be_bytes([body[at], body[at + 1], body[at + 2], body[at + 3]]) as usize;
        at += 4;
        n
    };

    // Widths come from the header above and are at most eight bytes each.
    let read = |width: usize, at: &mut usize| -> Option<u64> {
        if width == 0 {
            return Some(0);
        }
        if *at + width > body.len() || width > 8 {
            return None;
        }
        let mut wide = [0u8; 8];
        wide[8 - width..].copy_from_slice(&body[*at..*at + width]);
        *at += width;
        Some(u64::from_be_bytes(wide))
    };

    let mut out = Vec::new();
    for _ in 0..count {
        let id = if version < 2 { read(2, &mut at)? as u32 } else { read(4, &mut at)? as u32 };
        let mut absolute = true;
        if version >= 1 {
            let method = read(2, &mut at)? & 0xF;
            absolute = method == 0;
        }
        // Zero means this file; anything else names an external one, whose
        // offsets mean nothing here.
        let data_reference = read(2, &mut at)?;
        absolute &= data_reference == 0;
        let base = read(base_size, &mut at)?;
        let extent_count = read(2, &mut at)? as usize;
        // Each extent normally takes bytes of the box to describe, which bounds
        // how many a file of a given size can declare. With every width zero
        // it takes none, so the count is bounded only by its sixteen bits, and
        // a few kilobytes of `iloc` could declare tens of millions of empty
        // extents to walk and keep. More than one such extent says nothing
        // about where the item is, so the box is refused.
        let extent_width = offset_size + length_size + if version >= 1 { index_size } else { 0 };
        if extent_width == 0 && extent_count > 1 {
            return None;
        }

        let mut extents = Vec::new();
        for _ in 0..extent_count {
            if version >= 1 && index_size > 0 {
                read(index_size, &mut at)?;
            }
            let offset = read(offset_size, &mut at)?;
            let length = read(length_size, &mut at)?;
            let start = base.checked_add(offset)? as usize;
            let end = start.checked_add(length as usize)?;
            if end > bytes.len() {
                return None;
            }
            if absolute {
                extents.push((start, length as usize));
            }
        }
        out.push(ItemPlace { id, extents, in_place: absolute });
    }
    Some(out)
}

/// Whether every item the container declares lies inside the bytes given.
///
/// A file cut short keeps its declarations, which sit at the front, and loses
/// the tail of its picture data. Image I/O reports such a file as complete
/// and draws what it can — a black or half-filled picture with no error — so
/// completeness is judged here, from the index, before it is asked to decode.
pub fn is_complete(bytes: &[u8]) -> bool {
    if !is_isobmff_image(bytes) {
        return false;
    }
    match find(bytes, b"iloc") {
        Some(iloc) => item_extents(bytes, &iloc).is_some(),
        None => false,
    }
}

/// Remove a HEIF's metadata where it lies, leaving the picture untouched.
///
/// Besides the items below, every item's name is cleared, and metadata boxes
/// are turned into `free` boxes as `free_metadata_boxes` describes.
///
/// Returns the result and how many bytes were replaced. Zero means the file
/// carried none of the items this removes, which is a different outcome from a
/// failure and is reported as one.
///
/// Nothing moves: each payload is overwritten in place, at its own length, so
/// every absolute offset in `iloc` stays true. What is written in place of a
/// payload is a valid, empty instance of what the item declares itself to be,
/// because readers that trust the declaration parse the bytes. A zero-filled
/// `Exif` item made Pillow's `getexif()` raise "not a TIFF file", and
/// zero-filled XMP drew "Invalid XMP" from ExifTool.
///
/// - An `Exif` item becomes a minimal EXIF block: no camera, place or time,
///   and Apple's two headroom values (maker note tags 33 and 48) when the
///   original carried them. An older iPhone's gain map is applied by those two
///   values alone; measured on an iPhone 14 Pro Max HEIC, Image I/O reported
///   8.00 of headroom before and 3.48 after they were removed.
/// - A `mime` item holding XMP is kept unchanged when every property in it is
///   one an Apple auxiliary image renders by (the HDR gain map's version and
///   headroom, a segmentation matte's version). One holding those and more,
///   as a gain map's does after an edit in Photos, is written again from the
///   rendering properties alone. Any other becomes an empty packet.
/// - Any other `mime` item is zeroed, as before.
///
/// A metadata item this cannot locate in place, or whose bytes overlap the
/// declarations or another item, is a refusal: reporting success while the
/// metadata survives is worse than not stripping. So is an index that could
/// be read two ways: an item located twice, or an `iinf` or `iloc` that is
/// not the only one inside the only file-level `meta`.
pub fn strip_heif(bytes: &[u8]) -> Option<(Vec<u8>, usize)> {
    if !is_isobmff_image(bytes) {
        return None;
    }
    let iinf = find(bytes, b"iinf")?;
    let iloc = find(bytes, b"iloc")?;
    let items = item_types(bytes, &iinf);
    let places = item_extents(bytes, &iloc)?;
    // An item is located once. Located twice, one entry is the one read here
    // and the other may be the one a reader takes.
    let mut located = std::collections::HashSet::new();
    if !places.iter().all(|p| located.insert(p.id)) {
        return None;
    }
    let is_metadata = |id: u32| {
        items
            .iter()
            .any(|i| i.id == id && METADATA_ITEMS.iter().any(|m| m[..] == i.kind[..]))
    };

    let mut out = bytes.to_vec();
    let mut wiped = 0;
    for item in &items {
        if !METADATA_ITEMS.iter().any(|m| m[..] == item.kind[..]) {
            continue;
        }
        let Some(place) = places.iter().find(|p| p.id == item.id) else {
            continue;
        };
        if !place.in_place {
            return None;
        }
        for &(start, length) in &place.extents {
            let end = start.checked_add(length)?;
            let overlaps = |s: usize, e: usize| start < e && s < end;
            if overlaps(iinf.at, iinf.at + iinf.size) || overlaps(iloc.at, iloc.at + iloc.size) {
                return None;
            }
            let shared = places
                .iter()
                .filter(|p| p.id != item.id && !is_metadata(p.id))
                .flat_map(|p| p.extents.iter())
                .any(|&(s, l)| overlaps(s, s.saturating_add(l)));
            if shared {
                return None;
            }
        }

        let old: Vec<u8> =
            place.extents.iter().flat_map(|&(s, l)| bytes[s..s + l].iter().copied()).collect();
        let replacement = match &item.kind {
            b"Exif" => exif_replacement(&old),
            _ if is_xmp(&item.content_type) => {
                if xmp_is_rendering_only(&old) {
                    continue;
                }
                rendering_xmp_in_place(&old).unwrap_or_else(|| empty_xmp(old.len()))
            }
            _ => vec![0; old.len()],
        };
        let mut written = 0;
        for &(start, length) in &place.extents {
            out[start..start + length].copy_from_slice(&replacement[written..written + length]);
            written += length;
        }
        wiped += old.len();
    }
    wiped += clear_item_names(bytes, &iinf, &mut out);
    wiped += free_metadata_boxes(bytes, &mut out);
    Some((out, wiped))
}

/// Clear the name every `infe` entry carries, returning how many bytes of
/// name were cleared.
///
/// The name is free text a writer may fill with anything, a file name such as
/// `IMG_0042.HEIC` included. It is the first of the entry's null-terminated
/// strings; a `mime` item's content type and encoding, and a `uri ` item's
/// type, follow it. Those are moved up to sit after an empty name and the
/// bytes they leave are zeroed, so the entry keeps its length, nothing else in
/// the file moves, and every string after the name still reads as itself.
fn clear_item_names(bytes: &[u8], iinf: &Box, out: &mut [u8]) -> usize {
    let body = iinf.body();
    let entries = &bytes[body.clone()];
    if entries.is_empty() {
        return 0;
    }
    let mut at = if entries[0] == 0 { 6 } else { 8 };
    let mut cleared = 0;
    while at + 12 <= entries.len() {
        let size = u32::from_be_bytes([entries[at], entries[at + 1], entries[at + 2], entries[at + 3]]) as usize;
        if size < 12 || at + size > entries.len() {
            break;
        }
        let entry = &entries[at..at + size];
        // After the twelve byte FullBox header: versions 0 and 1 hold a
        // sixteen bit id and protection index before the name; version 2 adds
        // the four byte type, and version 3 widens the id to thirty-two bits.
        let name_at = match entry[8] {
            0 | 1 => Some(16),
            2 => Some(20),
            3 => Some(22),
            _ => None,
        };
        if let (b"infe", Some(name_at)) = (&entry[4..8], name_at.filter(|n| *n < size)) {
            let field = &entry[name_at..];
            let name_len = field.iter().position(|b| *b == 0).unwrap_or(field.len());
            if name_len > 0 {
                let rest = &field[(name_len + 1).min(field.len())..];
                let mut replacement = vec![0u8; field.len()];
                replacement[1..1 + rest.len()].copy_from_slice(rest);
                let start = body.start + at + name_at;
                out[start..start + field.len()].copy_from_slice(&replacement);
                cleared += name_len;
            }
        }
        at += size;
    }
    cleared
}

/// Boxes inside the file-level `meta` that hold metadata rather than anything
/// a picture is drawn from: XMP as text or binary XML (`xml `, `bxml`),
/// QuickTime metadata keys and values (`keys`, `ilst`), and user data
/// (`udta`).
const META_METADATA_BOXES: [&[u8; 4]; 5] = [b"xml ", b"bxml", b"keys", b"ilst", b"udta"];

/// `uuid` user types of top-level boxes holding metadata: C2PA content
/// credentials (author, tools, edit history) and XMP in Adobe's box form.
const METADATA_UUIDS: [[u8; 16]; 2] = [
    [0xD8, 0xFE, 0xC3, 0xD6, 0x1B, 0x0E, 0x48, 0x3C, 0x92, 0x97, 0x58, 0x28, 0x87, 0x7E, 0xC4, 0x81],
    [0xBE, 0x7A, 0xCF, 0xCB, 0x97, 0xA9, 0x42, 0xE8, 0x9C, 0x71, 0x99, 0x94, 0x91, 0xE3, 0xAF, 0xAC],
];

/// Metadata held in boxes rather than items, removed by turning each box into
/// a `free` box of the same size with a zeroed body. Every reader skips a
/// `free` box, and nothing moves, so the chunk offsets a sequence's movie box
/// records stay true.
///
/// - A top-level `uuid` box whose user type is in `METADATA_UUIDS`.
/// - A box in the file-level `meta` whose kind is in `META_METADATA_BOXES`.
/// - `udta` and `meta` anywhere inside the movie box: an animated AVIF or a
///   HEIF sequence keeps location (`©xyz`), copyright and the like there.
///
/// Returns the number of bytes zeroed.
fn free_metadata_boxes(bytes: &[u8], out: &mut [u8]) -> usize {
    let mut freed = 0;
    for (kind, b) in boxes(bytes, 0..bytes.len()) {
        let body = b.body();
        if kind == b"uuid" && body.len() >= 16 && METADATA_UUIDS.iter().any(|u| bytes[body.start..body.start + 16] == u[..]) {
            freed += free_in_place(out, &b);
        } else if kind == b"moov" {
            freed += free_movie_metadata(bytes, out, body);
        } else if kind == b"meta" && body.len() >= 4 {
            // A full box: its children start past the version and flags.
            for (inner, m) in boxes(bytes, body.start + 4..body.end) {
                if META_METADATA_BOXES.iter().any(|k| k[..] == *inner) {
                    freed += free_in_place(out, &m);
                }
            }
        }
    }
    freed
}

/// Boxes inside a movie box that hold nothing but other boxes, and so are
/// walked into. ISO 14496-12 allows `udta` and `meta` in a track, its media,
/// media information, sample table and edit list, not only in the movie and
/// its tracks.
const MOVIE_CONTAINERS: [&[u8; 4]; 7] = [b"trak", b"mdia", b"minf", b"stbl", b"edts", b"dinf", b"mvex"];

/// How deep `free_movie_metadata` walks. A real movie box nests five levels
/// (moov, trak, mdia, minf, stbl); the bound stops a file of containers
/// nested inside each other from exhausting the stack.
const MAX_MOVIE_DEPTH: usize = 8;

/// `udta` and `meta` wherever they sit in a movie box, and the creation and
/// modification times in every movie, track and media header.
fn free_movie_metadata(bytes: &[u8], out: &mut [u8], moov: std::ops::Range<usize>) -> usize {
    free_movie_metadata_at(bytes, out, moov, 0)
}

fn free_movie_metadata_at(bytes: &[u8], out: &mut [u8], range: std::ops::Range<usize>, depth: usize) -> usize {
    let mut freed = 0;
    for (kind, b) in boxes(bytes, range) {
        match kind {
            b"udta" | b"meta" => freed += free_in_place(out, &b),
            b"mvhd" | b"tkhd" | b"mdhd" => freed += zero_header_times(bytes, out, &b),
            container if depth < MAX_MOVIE_DEPTH && MOVIE_CONTAINERS.iter().any(|k| k[..] == *container) => {
                freed += free_movie_metadata_at(bytes, out, b.body(), depth + 1);
            }
            _ => {}
        }
    }
    freed
}

/// Zero the creation and modification times that open an `mvhd`, `tkhd` or
/// `mdhd` body after its version and flags: two 32-bit counts in version 0,
/// two 64-bit counts in version 1. Returns how many bytes were not zero.
fn zero_header_times(bytes: &[u8], out: &mut [u8], b: &Box) -> usize {
    let body = b.body();
    let Some(&version) = bytes.get(body.start) else {
        return 0;
    };
    let width = if version == 1 { 16 } else { 8 };
    let times = body.start + 4..body.start + 4 + width;
    if times.end > body.end {
        return 0;
    }
    let changed = bytes[times.clone()].iter().filter(|b| **b != 0).count();
    out[times].fill(0);
    changed
}

/// Rename a box to `free` and zero its body; returns the bytes zeroed.
fn free_in_place(out: &mut [u8], b: &Box) -> usize {
    out[b.at + 4..b.at + 8].copy_from_slice(b"free");
    let body = b.body();
    out[body.clone()].fill(0);
    body.len()
}

fn is_xmp(content_type: &[u8]) -> bool {
    content_type.eq_ignore_ascii_case(b"application/rdf+xml")
}

/// An EXIF block with nothing identifying in it, the same length as `old`.
///
/// Laid out as an iPhone lays one out: a four-byte offset of 6, `Exif\0\0`,
/// then a big-endian TIFF. The layout matters beyond tidiness: with an offset
/// of 0 and the TIFF straight after it, Image I/O read the maker note below
/// and reported 1.00 of headroom instead of 8.00. No directory is left empty,
/// since TIFF 6.0 asks for at least one entry: IFD0 points to an Exif
/// directory holding ExifVersion, and the maker note when there is one.
///
/// An item too short for even the plain block is zeroed, as it was before;
/// no real camera writes one.
fn exif_replacement(old: &[u8]) -> Vec<u8> {
    let headroom = apple_headroom(old);
    let mut block = exif_block(headroom, None);
    if block.len() > old.len() {
        block = exif_block(None, None);
    }
    if block.len() > old.len() {
        return vec![0; old.len()];
    }
    block.resize(old.len(), 0);
    block
}

/// Maker note tags 33 and 48 from an Apple EXIF block, each as the signed
/// numerator and denominator of its rational.
pub(crate) type Headroom = [(i32, i32); 2];

/// The EXIF segment Strip writes back into a JPEG whose gain map is applied
/// by the maker note's two values: those, and the orientation when the
/// picture is turned.
pub(crate) fn jpeg_exif_segment(headroom: Headroom, orientation: u16) -> Vec<u8> {
    exif_block(Some(headroom), (orientation != 1).then_some(orientation))[4..].to_vec()
}

/// Apple maker note tags 33 and 48 from a JPEG's EXIF segment, if it has both.
pub(crate) fn jpeg_headroom(exif_segment: &[u8]) -> Option<Headroom> {
    apple_headroom(&[&6u32.to_be_bytes()[..], exif_segment].concat())
}

/// An EXIF item holding the maker note's two values and an orientation, each
/// only when given.
fn exif_block(headroom: Option<Headroom>, orientation: Option<u16>) -> Vec<u8> {
    let be16 = |n: u16| n.to_be_bytes();
    let be32 = |n: u32| n.to_be_bytes();
    let entry = |tag: u16, kind: u16, count: u32, value: [u8; 4]| {
        let mut e = Vec::with_capacity(12);
        e.extend_from_slice(&be16(tag));
        e.extend_from_slice(&be16(kind));
        e.extend_from_slice(&be32(count));
        e.extend_from_slice(&value);
        e
    };
    const ASCII_UNDEFINED: u16 = 7;
    const SHORT: u16 = 3;
    const LONG: u16 = 4;
    const SRATIONAL: u16 = 10;

    // The maker note's own offsets count from its first byte.
    let maker: Vec<u8> = match headroom {
        Some(values) => {
            let mut m = b"Apple iOS\0".to_vec();
            m.extend_from_slice(&be16(1));
            m.extend_from_slice(b"MM");
            m.extend_from_slice(&be16(2));
            let values_at = 16 + 2 * 12 + 4;
            for (k, tag) in [33u16, 48].into_iter().enumerate() {
                m.extend(entry(tag, SRATIONAL, 1, be32((values_at + 8 * k) as u32)));
            }
            m.extend_from_slice(&be32(0));
            for (n, d) in values {
                m.extend_from_slice(&n.to_be_bytes());
                m.extend_from_slice(&d.to_be_bytes());
            }
            m
        }
        None => Vec::new(),
    };

    // TIFF offsets count from the byte order mark.
    let ifd0_at = 8u32;
    let ifd0_entries = if orientation.is_some() { 2 } else { 1 };
    let exif_at = ifd0_at + 2 + 12 * ifd0_entries + 4;
    let exif_entries = if maker.is_empty() { 1 } else { 2 };
    let maker_at = exif_at + 2 + 12 * exif_entries + 4;

    let mut tiff = b"MM\0*".to_vec();
    tiff.extend_from_slice(&be32(ifd0_at));
    tiff.extend_from_slice(&be16(ifd0_entries as u16));
    if let Some(turned) = orientation {
        // A SHORT sits in the first two bytes of the four byte value field.
        let [high, low] = be16(turned);
        tiff.extend(entry(0x0112, SHORT, 1, [high, low, 0, 0]));
    }
    tiff.extend(entry(0x8769, LONG, 1, be32(exif_at)));
    tiff.extend_from_slice(&be32(0));
    tiff.extend_from_slice(&be16(exif_entries as u16));
    tiff.extend(entry(0x9000, ASCII_UNDEFINED, 4, *b"0232"));
    if !maker.is_empty() {
        tiff.extend(entry(0x927C, ASCII_UNDEFINED, maker.len() as u32, be32(maker_at)));
    }
    tiff.extend_from_slice(&be32(0));
    tiff.extend_from_slice(&maker);

    let mut block = be32(6).to_vec();
    block.extend_from_slice(b"Exif\0\0");
    block.extend_from_slice(&tiff);
    block
}

/// Apple maker note tags 33 and 48 from an EXIF item, if it has both.
///
/// Every read is bounds-checked against the item: this runs on bytes a file
/// supplied, and a value it cannot find is simply not carried.
fn apple_headroom(item: &[u8]) -> Option<Headroom> {
    let u16_at = |b: &[u8], at: usize, big: bool| -> Option<u16> {
        let s: [u8; 2] = b.get(at..at.checked_add(2)?)?.try_into().ok()?;
        Some(if big { u16::from_be_bytes(s) } else { u16::from_le_bytes(s) })
    };
    let u32_at = |b: &[u8], at: usize, big: bool| -> Option<u32> {
        let s: [u8; 4] = b.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if big { u32::from_be_bytes(s) } else { u32::from_le_bytes(s) })
    };
    // The value of `tag` in the directory at `dir`, as an offset or inline value.
    let find_tag = |b: &[u8], dir: usize, big: bool, tag: u16| -> Option<(u16, u32, usize)> {
        let count = u16_at(b, dir, big)? as usize;
        (0..count.min(512)).find_map(|k| {
            let e = dir + 2 + 12 * k;
            (u16_at(b, e, big)? == tag).then_some(())?;
            Some((u16_at(b, e + 2, big)?, u32_at(b, e + 4, big)?, e + 8))
        })
    };

    let header = u32_at(item, 0, true)? as usize;
    let tiff = item.get(4usize.checked_add(header)?..)?;
    let big = match tiff.get(0..2)? {
        b"MM" => true,
        b"II" => false,
        _ => return None,
    };
    let ifd0 = u32_at(tiff, 4, big)? as usize;
    let (_, _, exif_ptr) = find_tag(tiff, ifd0, big, 0x8769)?;
    let exif = u32_at(tiff, exif_ptr, big)? as usize;
    let (_, length, maker_ptr) = find_tag(tiff, exif, big, 0x927C)?;
    let maker_at = u32_at(tiff, maker_ptr, big)? as usize;
    let maker = tiff.get(maker_at..maker_at.checked_add(length as usize)?)?;
    if !maker.starts_with(b"Apple iOS\0") {
        return None;
    }
    let mbig = match maker.get(12..14)? {
        b"MM" => true,
        b"II" => false,
        _ => return None,
    };
    let rational = |tag: u16| -> Option<(i32, i32)> {
        let (kind, count, at) = find_tag(maker, 14, mbig, tag)?;
        if kind != 10 || count != 1 {
            return None;
        }
        let value_at = u32_at(maker, at, mbig)? as usize;
        let n = u32_at(maker, value_at, mbig)? as i32;
        let d = u32_at(maker, value_at.checked_add(4)?, mbig)? as i32;
        Some((n, d))
    };
    Some([rational(33)?, rational(48)?])
}

const XMP_META: &str = "adobe:ns:meta/";
const RDF: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#";
const HDR_GAIN_MAP: &str = "http://ns.apple.com/HDRGainMap/1.0/";
const SEGMENTATION_MATTE: &str = "http://ns.apple.com/semanticSegmentationMatte/1.0/";
/// Apple's description of an auxiliary image: what kind it is and how its
/// pixels are stored.
const PIXEL_DATA_INFO: &str = "http://ns.apple.com/pixeldatainfo/1.0/";
/// Google's Ultra HDR gain map parameters.
const ULTRA_HDR: &str = "http://ns.adobe.com/hdr-gain-map/1.0/";

/// The system's own description of an ISO 21496-1 gain map, which it writes
/// beside one and reads back. Not among the namespaces below, because no
/// file's XMP holds it.
pub(crate) const TONE_MAP: &str = "http://ns.apple.com/HDRToneMap/1.0/";

/// The namespaces whose properties a gain map or an Apple auxiliary image is
/// rendered by.
pub(crate) const RENDERING_NAMESPACES: [&str; 4] =
    [HDR_GAIN_MAP, SEGMENTATION_MATTE, PIXEL_DATA_INFO, ULTRA_HDR];

/// What a rendering property may hold.
#[derive(Clone, Copy)]
enum Holds {
    Number,
    TrueOrFalse,
    GainMapKind,
}

/// The properties a renderer reads, and what each holds. Anything else in
/// these namespaces is not a rendering parameter.
fn rendering_property(namespace: &str, name: &str) -> Option<Holds> {
    match (namespace, name) {
        (HDR_GAIN_MAP, "HDRGainMapVersion" | "HDRGainMapHeadroom") => Some(Holds::Number),
        (SEGMENTATION_MATTE, "SemanticSegmentationMatteVersion") => Some(Holds::Number),
        (PIXEL_DATA_INFO, "NativeFormat" | "StoredFormat") => Some(Holds::Number),
        (PIXEL_DATA_INFO, "AuxiliaryImageType") => Some(Holds::GainMapKind),
        (ULTRA_HDR, "BaseRenditionIsHDR") => Some(Holds::TrueOrFalse),
        (
            ULTRA_HDR,
            "Version" | "GainMapMin" | "GainMapMax" | "Gamma" | "OffsetSDR" | "OffsetHDR"
            | "HDRCapacityMin" | "HDRCapacityMax",
        ) => Some(Holds::Number),
        _ => None,
    }
}

fn fits(holds: Holds, value: &str) -> bool {
    let value = value.trim();
    match holds {
        Holds::Number => {
            !value.is_empty()
                && value.len() <= 32
                && value.chars().all(|c| c.is_ascii_digit() || ".+-eE".contains(c))
        }
        Holds::TrueOrFalse => value == "True" || value == "False",
        Holds::GainMapKind => value == "urn:com:apple:photo:2020:aux:hdrgainmap",
    }
}

/// A tag's attributes, or `None` unless every one is `name="value"`.
fn attributes(text: &str) -> Option<Vec<(&str, &str)>> {
    let mut out = Vec::new();
    let mut rest = text.trim_start();
    while !rest.is_empty() {
        let eq = rest.find('=')?;
        let name = rest[..eq].trim_end();
        if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || "_:.-".contains(c)) {
            return None;
        }
        let quoted = rest[eq + 1..].trim_start().strip_prefix('"')?;
        let close = quoted.find('"')?;
        out.push((name, &quoted[..close]));
        rest = quoted[close + 1..].trim_start();
    }
    Some(out)
}

/// Whether a processing instruction is the standard XMP packet wrapper.
fn is_packet_wrapper(pi: &str) -> bool {
    let Some(body) = pi.strip_prefix("xpacket").and_then(|b| b.strip_suffix('?')) else {
        return false;
    };
    let Some(attrs) = attributes(body) else {
        return false;
    };
    !attrs.is_empty()
        && attrs.iter().all(|(k, v)| match *k {
            "begin" => v.is_empty() || *v == "\u{FEFF}",
            "id" => *v == "W5M0MpCehiHzreSzNTczkc9d",
            "end" => *v == "w" || *v == "r",
            _ => false,
        })
}

/// Whether an XMP packet holds nothing but rendering properties.
///
/// Fails closed: anything not recognised makes the packet a candidate for
/// removal. That includes a namespace not in `RENDERING_NAMESPACES`, a
/// property `rendering_property` does not list, a value that is not what that
/// property holds, an attribute that is not double-quoted, a DOCTYPE, comment
/// or processing instruction other than the packet wrapper, and a non-empty
/// `rdf:about`. A packet kept by mistake can leak.
pub(crate) fn xmp_is_rendering_only(packet: &[u8]) -> bool {
    let end = packet.iter().rposition(|b| *b != 0 && !b.is_ascii_whitespace()).map_or(0, |e| e + 1);
    let Ok(text) = std::str::from_utf8(&packet[..end]) else {
        return false;
    };
    if text.contains("<!") {
        return false;
    }
    // Prefix to namespace, innermost declaration last.
    let mut namespaces: Vec<(&str, &str)> = Vec::new();
    // Open elements, each with what its text may hold (None: whitespace only).
    let mut open: Vec<(&str, Option<Holds>)> = Vec::new();
    let mut found_property = false;
    let mut rest = text;
    while let Some(lt) = rest.find('<') {
        let between = &rest[..lt];
        let holds = open.last().and_then(|(_, h)| *h);
        if !between.trim().is_empty() && !holds.is_some_and(|h| fits(h, between)) {
            return false;
        }
        let Some(gt) = rest[lt..].find('>') else {
            return false;
        };
        let tag = &rest[lt + 1..lt + gt];
        rest = &rest[lt + gt + 1..];

        if let Some(pi) = tag.strip_prefix('?') {
            if !is_packet_wrapper(pi) {
                return false;
            }
            continue;
        }
        if let Some(closing) = tag.strip_prefix('/') {
            match open.pop() {
                Some((name, _)) if name == closing.trim() => continue,
                _ => return false,
            }
        }
        let (tag, self_closing) = match tag.strip_suffix('/') {
            Some(t) => (t, true),
            None => (tag, false),
        };
        // A name follows its `<` directly.
        let Some(name) = tag.split_whitespace().next().filter(|name| tag.starts_with(name)) else {
            return false;
        };
        let Some(attrs) = attributes(&tag[name.len()..]) else {
            return false;
        };
        // Declarations first: a property may precede the namespace that names
        // it on the same tag.
        for (key, value) in &attrs {
            if let Some(prefix) = key.strip_prefix("xmlns:") {
                if *value != XMP_META && *value != RDF && !RENDERING_NAMESPACES.contains(value) {
                    return false;
                }
                namespaces.push((prefix, *value));
            } else if *key == "xmlns" {
                return false;
            }
        }
        let resolve = |qualified: &str| -> Option<(&str, String)> {
            let (prefix, local) = qualified.split_once(':')?;
            let ns = namespaces.iter().rev().find(|(p, _)| *p == prefix)?.1;
            Some((ns, local.to_string()))
        };
        let Some((ns, local)) = resolve(name) else {
            return false;
        };
        let element = match (ns, local.as_str()) {
            (XMP_META, "xmpmeta") | (RDF, "RDF" | "Description") => None,
            // A sequence holds one value per colour channel of the property
            // it sits in, and nothing outside one.
            (RDF, "Seq" | "li") => match holds {
                Some(h) => Some(h),
                None => return false,
            },
            _ => match rendering_property(ns, &local) {
                Some(h) => {
                    found_property = true;
                    Some(h)
                }
                None => return false,
            },
        };
        for (key, value) in &attrs {
            if key.starts_with("xmlns") {
                continue;
            }
            let Some((ans, alocal)) = resolve(key) else {
                return false;
            };
            match (ns, local.as_str(), ans, alocal.as_str()) {
                (XMP_META, "xmpmeta", XMP_META, "xmptk") => {}
                (RDF, "Description", RDF, "about") if value.is_empty() => {}
                // Ultra HDR writes its parameters as attributes of the description.
                (RDF, "Description", _, _) => match rendering_property(ans, &alocal) {
                    Some(h) if fits(h, value) => found_property = true,
                    _ => return false,
                },
                _ => return false,
            }
        }
        if !self_closing {
            open.push((name, element));
        }
    }
    found_property && open.is_empty() && rest.trim().is_empty()
}

/// The prefix a rewritten packet gives each rendering namespace: the one its
/// vendor writes.
fn rendering_prefix(namespace: &str) -> &'static str {
    match namespace {
        HDR_GAIN_MAP => "HDRGainMap",
        SEGMENTATION_MATTE => "semanticSegmentationMatte",
        PIXEL_DATA_INFO => "apdi",
        _ => "hdrgm",
    }
}

/// A qualified name's namespace and local part.
fn resolved<'a>(namespaces: &[(&'a str, &'a str)], qualified: &'a str) -> Option<(&'a str, &'a str)> {
    let (prefix, local) = qualified.split_once(':')?;
    let namespace = namespaces.iter().find(|(p, _)| *p == prefix)?.1;
    Some((namespace, local))
}

/// Where a rewritten packet's tag walk stands.
enum Inside {
    /// `x:xmpmeta` or `rdf:RDF`.
    Wrapper,
    Description,
    /// A rendering property, by its index in the properties found.
    Property(usize),
    Sequence(usize),
    /// An item of a property's sequence, and whether its value has been read.
    Item(usize, bool),
    /// A property in another namespace, or anything within one.
    Other,
}

/// A rendering property found in a packet.
struct Found<'a> {
    namespace: &'a str,
    name: &'a str,
    /// Written as an attribute of the description, as Ultra HDR does.
    attribute: bool,
    /// Its values are the items of a sequence, one for each colour channel.
    sequence: bool,
    values: Vec<&'a str>,
}

/// A packet holding the rendering properties of `packet` and nothing else,
/// for a packet that holds those and more.
///
/// Every byte of the result is written here from a property name
/// `rendering_property` lists and a value that `fits` it, so nothing else in
/// the packet can reach it. `None` when the rendering properties cannot all be
/// carried: one of them is not a property a renderer reads, holds something
/// other than what it should, or sits anywhere but directly in a description.
/// A property in any other namespace is left out, with everything inside it,
/// except that a packet naming the system's tone map namespace is not
/// rewritten at all.
pub(crate) fn rendering_only_xmp(packet: &[u8]) -> Option<Vec<u8>> {
    let end = packet.iter().rposition(|b| *b != 0 && !b.is_ascii_whitespace()).map_or(0, |e| e + 1);
    let text = std::str::from_utf8(&packet[..end]).ok()?;
    if text.contains("<!") {
        return None;
    }
    let is_rendering = |ns: &str| RENDERING_NAMESPACES.contains(&ns);
    let mut namespaces: Vec<(&str, &str)> = Vec::new();
    let mut open: Vec<(&str, Inside)> = Vec::new();
    let mut found: Vec<Found> = Vec::new();
    let mut rest = text;
    while let Some(lt) = rest.find('<') {
        let between = rest[..lt].trim();
        if !between.is_empty() {
            match open.last_mut() {
                Some((_, inside @ (Inside::Property(_) | Inside::Item(_, false)))) => {
                    let (at, in_item) = match inside {
                        Inside::Item(at, _) => (*at, true),
                        Inside::Property(at) => (*at, false),
                        _ => return None,
                    };
                    let property = &mut found[at];
                    // A value sits in the property or in the items of its
                    // sequence, never both, and each holds one: a second
                    // piece of text is a value split by a tag between.
                    if property.sequence != in_item
                        || (!in_item && !property.values.is_empty())
                        || !fits(rendering_property(property.namespace, property.name)?, between)
                    {
                        return None;
                    }
                    property.values.push(between);
                    if in_item {
                        *inside = Inside::Item(at, true);
                    }
                }
                Some((_, Inside::Other)) => {}
                _ => return None,
            }
        }
        let gt = rest[lt..].find('>')?;
        let tag = &rest[lt + 1..lt + gt];
        rest = &rest[lt + gt + 1..];

        if let Some(pi) = tag.strip_prefix('?') {
            if !is_packet_wrapper(pi) {
                return None;
            }
            continue;
        }
        if let Some(closing) = tag.strip_prefix('/') {
            let (name, inside) = open.pop()?;
            // An item with no value would move the ones after it up a channel.
            if name != closing.trim() || matches!(inside, Inside::Item(_, false)) {
                return None;
            }
            continue;
        }
        let (tag, self_closing) = match tag.strip_suffix('/') {
            Some(t) => (t, true),
            None => (tag, false),
        };
        let name = tag.split_whitespace().next().filter(|name| tag.starts_with(name))?;
        let attrs = attributes(&tag[name.len()..])?;
        for (key, value) in &attrs {
            if let Some(prefix) = key.strip_prefix("xmlns:") {
                // One meaning for each prefix, wherever it is declared, and
                // no tone map description, which is not carried.
                if *value == TONE_MAP || namespaces.iter().any(|(p, ns)| *p == prefix && ns != value) {
                    return None;
                }
                namespaces.push((prefix, *value));
            } else if *key == "xmlns" {
                return None;
            }
        }
        let (ns, local) = resolved(&namespaces, name)?;
        let mut plain: Vec<(&str, &str, &str)> = Vec::new();
        for (key, value) in &attrs {
            if !key.starts_with("xmlns") {
                let (ans, alocal) = resolved(&namespaces, key)?;
                plain.push((ans, alocal, *value));
            }
        }
        let rendering_attribute = plain.iter().any(|(ans, _, _)| is_rendering(ans));
        let inside = match (open.last().map(|(_, i)| i), ns, local) {
            (None, XMP_META, "xmpmeta") | (None | Some(Inside::Wrapper), RDF, "RDF") if !rendering_attribute => {
                Inside::Wrapper
            }
            (Some(Inside::Wrapper), RDF, "Description") => {
                for (ans, alocal, value) in &plain {
                    if is_rendering(ans) {
                        if !fits(rendering_property(ans, alocal)?, value) {
                            return None;
                        }
                        found.push(Found {
                            namespace: ans,
                            name: alocal,
                            attribute: true,
                            sequence: false,
                            values: vec![value.trim()],
                        });
                    }
                }
                Inside::Description
            }
            (Some(Inside::Description), _, _) if is_rendering(ns) => {
                rendering_property(ns, local)?;
                if !plain.is_empty() || self_closing {
                    return None;
                }
                found.push(Found { namespace: ns, name: local, attribute: false, sequence: false, values: Vec::new() });
                Inside::Property(found.len() - 1)
            }
            (Some(Inside::Property(at)), RDF, "Seq") if plain.is_empty() && found[*at].values.is_empty() => {
                let at = *at;
                found[at].sequence = true;
                Inside::Sequence(at)
            }
            (Some(Inside::Sequence(at)), RDF, "li") if plain.is_empty() && !self_closing => Inside::Item(*at, false),
            (Some(Inside::Description | Inside::Other), _, _) if !is_rendering(ns) && !rendering_attribute => {
                Inside::Other
            }
            _ => return None,
        };
        if !self_closing {
            open.push((name, inside));
        }
    }
    if !open.is_empty() || !rest.trim().is_empty() || found.is_empty() {
        return None;
    }
    for (at, property) in found.iter().enumerate() {
        let twice = found[..at].iter().any(|f| (f.namespace, f.name) == (property.namespace, property.name));
        if property.values.is_empty() || twice {
            return None;
        }
    }

    let mut out = format!("<x:xmpmeta xmlns:x=\"{XMP_META}\">\n <rdf:RDF xmlns:rdf=\"{RDF}\">\n  <rdf:Description rdf:about=\"\"");
    for ns in RENDERING_NAMESPACES {
        if found.iter().any(|f| f.namespace == ns) {
            out.push_str(&format!("\n    xmlns:{}=\"{ns}\"", rendering_prefix(ns)));
        }
    }
    for f in found.iter().filter(|f| f.attribute) {
        out.push_str(&format!("\n    {}:{}=\"{}\"", rendering_prefix(f.namespace), f.name, f.values[0]));
    }
    out.push_str(">\n");
    for f in found.iter().filter(|f| !f.attribute) {
        let tag = format!("{}:{}", rendering_prefix(f.namespace), f.name);
        let value = if f.sequence {
            let items: String = f.values.iter().map(|v| format!("<rdf:li>{v}</rdf:li>")).collect();
            format!("<rdf:Seq>{items}</rdf:Seq>")
        } else {
            f.values[0].to_string()
        };
        out.push_str(&format!("   <{tag}>{value}</{tag}>\n"));
    }
    out.push_str("  </rdf:Description>\n </rdf:RDF>\n</x:xmpmeta>\n");
    xmp_is_rendering_only(out.as_bytes()).then(|| out.into_bytes())
}

/// The rendering properties of `packet` as a packet of the same length, for an
/// item that is overwritten where it lies.
///
/// `None` when `rendering_only_xmp` will not rewrite the packet, which
/// includes a packet with no rendering property in it, or when the rewrite is
/// longer than the item.
fn rendering_xmp_in_place(packet: &[u8]) -> Option<Vec<u8>> {
    let mut out = rendering_only_xmp(packet)?;
    if out.len() > packet.len() {
        return None;
    }
    out.resize(packet.len(), b' ');
    Some(out)
}

/// A valid XMP packet with nothing in it, padded with spaces to `length`, as
/// the XMP specification provides for rewriting a packet in place. Shorter
/// than the packet itself, the item is zeroed instead.
fn empty_xmp(length: usize) -> Vec<u8> {
    const HEAD: &[u8] =
        "<?xpacket begin=\"\u{FEFF}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?><x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/>"
            .as_bytes();
    const TAIL: &[u8] = b"<?xpacket end=\"w\"?>";
    if length < HEAD.len() + TAIL.len() {
        return vec![0; length];
    }
    let mut out = HEAD.to_vec();
    out.resize(length - TAIL.len(), b' ');
    out.extend_from_slice(TAIL);
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn be32(n: u32) -> [u8; 4] {
        n.to_be_bytes()
    }

    /// A HEIF with one picture item and one EXIF item, laid out the way a
    /// camera lays one out: declarations in `meta`, payloads in `mdat`, and
    /// absolute offsets tying them together.
    pub(crate) fn heif_with_exif() -> (Vec<u8>, std::ops::Range<usize>) {
        // Two items: 1 is the picture, 2 is the EXIF block.
        let mut infe1 = Vec::new();
        infe1.extend_from_slice(&be32(0)); // size, filled below
        infe1.extend_from_slice(b"infe");
        infe1.extend_from_slice(&[2, 0, 0, 0]); // version 2, no flags
        infe1.extend_from_slice(&1u16.to_be_bytes()); // item id
        infe1.extend_from_slice(&0u16.to_be_bytes()); // protection
        infe1.extend_from_slice(b"hvc1");
        let n = infe1.len() as u32;
        infe1[0..4].copy_from_slice(&be32(n));

        let mut infe2 = infe1.clone();
        infe2[12..14].copy_from_slice(&2u16.to_be_bytes());
        infe2[16..20].copy_from_slice(b"Exif");

        let mut iinf = Vec::new();
        iinf.extend_from_slice(&be32(0));
        iinf.extend_from_slice(b"iinf");
        iinf.extend_from_slice(&[0, 0, 0, 0]); // version 0
        iinf.extend_from_slice(&2u16.to_be_bytes()); // two entries
        iinf.extend_from_slice(&infe1);
        iinf.extend_from_slice(&infe2);
        let n = iinf.len() as u32;
        iinf[0..4].copy_from_slice(&be32(n));

        // iloc version 1, four-byte offsets and lengths, no base, no index.
        let mut iloc = Vec::new();
        iloc.extend_from_slice(&be32(0));
        iloc.extend_from_slice(b"iloc");
        iloc.extend_from_slice(&[1, 0, 0, 0]);
        iloc.push(0x44); // offset_size 4, length_size 4
        iloc.push(0x00); // base_size 0, index_size 0
        iloc.extend_from_slice(&2u16.to_be_bytes()); // two items
        // Filled in once the payload positions are known.
        for (id, _) in [(1u16, ()), (2u16, ())] {
            iloc.extend_from_slice(&id.to_be_bytes());
            iloc.extend_from_slice(&0u16.to_be_bytes()); // construction method 0
            iloc.extend_from_slice(&0u16.to_be_bytes()); // data reference
            iloc.extend_from_slice(&1u16.to_be_bytes()); // one extent
            iloc.extend_from_slice(&be32(0)); // offset
            iloc.extend_from_slice(&be32(0)); // length
        }
        let n = iloc.len() as u32;
        iloc[0..4].copy_from_slice(&be32(n));

        let mut meta = Vec::new();
        meta.extend_from_slice(&be32(0));
        meta.extend_from_slice(b"meta");
        meta.extend_from_slice(&[0, 0, 0, 0]);
        meta.extend_from_slice(&iinf);
        let iloc_in_meta = meta.len();
        meta.extend_from_slice(&iloc);
        let n = meta.len() as u32;
        meta[0..4].copy_from_slice(&be32(n));

        let mut out = Vec::new();
        out.extend_from_slice(&be32(20));
        out.extend_from_slice(b"ftypheic");
        out.extend_from_slice(&[0; 8]);
        let meta_at = out.len();
        out.extend_from_slice(&meta);

        let mdat_at = out.len();
        out.extend_from_slice(&be32(0)); // size, patched once the payloads are in
        out.extend_from_slice(b"mdat");
        let picture_at = out.len();
        out.extend_from_slice(&[0xAA; 16]); // stands in for coded picture
        const EXIF: &[u8] = b"Exif\0\0GPS 51.5 N 0.1 W\0";
        let exif_at = out.len();
        out.extend_from_slice(EXIF);
        let exif_len = EXIF.len();
        // Sized from what it holds, so a box appended after it is found.
        let mdat_len = (out.len() - mdat_at) as u32;
        out[mdat_at..mdat_at + 4].copy_from_slice(&be32(mdat_len));

        // Patch the two extents now that the payloads have addresses.
        let base = meta_at + iloc_in_meta + 16;
        out[base + 8..base + 12].copy_from_slice(&be32(picture_at as u32));
        out[base + 12..base + 16].copy_from_slice(&be32(16));
        const ENTRY: usize = 16;
        out[base + ENTRY + 8..base + ENTRY + 12].copy_from_slice(&be32(exif_at as u32));
        out[base + ENTRY + 12..base + ENTRY + 16].copy_from_slice(&be32(exif_len as u32));

        (out, exif_at..exif_at + exif_len)
    }

    #[test]
    fn recognises_what_an_iphone_writes() {
        let (heif, _) = heif_with_exif();
        assert!(is_heif(&heif));
        assert!(!is_heif(&[0xFF, 0xD8, 0xFF, 0xE0, 0, 0, 0, 0, 0, 0, 0, 0]));
        assert!(!is_heif(b"\x89PNG\r\n\x1a\n\0\0\0\0"));
        assert!(!is_heif(b"short"));
    }

    #[test]
    fn destroys_the_exif_payload_and_leaves_the_picture_alone() {
        let (heif, exif) = heif_with_exif();
        assert!(contains(&heif, b"GPS 51.5 N"), "the fixture should carry a location");

        let (out, wiped) = strip_heif(&heif).expect("a well formed heif");

        assert_eq!(wiped, exif.len(), "the whole exif payload should go");
        assert_eq!(out.len(), heif.len(), "nothing moves, so nothing changes length");
        assert!(!contains(&out, b"GPS 51.5 N"), "the location survived");
        assert!(out[exif].iter().all(|b| *b == 0), "the payload should be zeroed");
        // The coded picture is sixteen bytes of 0xAA and must be untouched.
        assert_eq!(out.iter().filter(|b| **b == 0xAA).count(), 16);
    }

    /// `heif` with `extra` inserted at `at`, the boxes starting at each of
    /// `enclosing` grown to hold it, and every extent past it moved along, so
    /// the result is laid out as a writer would have laid it out.
    fn inserted(heif: &[u8], at: usize, extra: &[u8], enclosing: &[usize]) -> Vec<u8> {
        let mut out = [&heif[..at], extra, &heif[at..]].concat();
        for &b in enclosing {
            let size = u32::from_be_bytes([out[b], out[b + 1], out[b + 2], out[b + 3]]) as usize;
            out[b..b + 4].copy_from_slice(&be32((size + extra.len()) as u32));
        }
        // `heif_with_exif` writes a version 1 `iloc` of sixteen byte entries,
        // each holding one four byte offset at its ninth byte.
        let iloc = find(&out, b"iloc").expect("an index");
        let count = u16::from_be_bytes([out[iloc.at + 14], out[iloc.at + 15]]) as usize;
        for k in 0..count {
            let o = iloc.at + 16 + k * 16 + 8;
            let offset = u32::from_be_bytes([out[o], out[o + 1], out[o + 2], out[o + 3]]) as usize;
            if offset >= at {
                out[o..o + 4].copy_from_slice(&be32((offset + extra.len()) as u32));
            }
        }
        out
    }

    /// Where the file-level `meta` starts and ends.
    fn meta_of(heif: &[u8]) -> (usize, usize) {
        let (_, meta) = boxes(heif, 0..heif.len()).into_iter().find(|(k, _)| *k == b"meta").expect("meta");
        (meta.at, meta.at + meta.size)
    }

    #[test]
    fn xmp_and_quicktime_metadata_inside_meta_are_removed() {
        let (heif, _) = heif_with_exif();
        let (meta_at, meta_end) = meta_of(&heif);
        let extra = [
            bmff_box(b"xml ", b"\0\0\0\0<x:xmpmeta>GPS 33.4484,-112.0740</x:xmpmeta>"),
            bmff_box(b"bxml", b"\0\0\0\0binary xml naming Jane Q Roofer"),
            bmff_box(b"keys", &[&[0u8; 8][..], &bmff_box(b"mdta", b"com.apple.quicktime.author")].concat()),
            bmff_box(b"ilst", &bmff_box(&[0, 0, 0, 1], &bmff_box(b"data", b"\0\0\0\x01\0\0\0\0Jane Doe"))),
        ]
        .concat();
        let source = inserted(&heif, meta_end, &extra, &[meta_at]);
        assert!(strip_heif(&heif).is_some(), "the control must strip");

        let (out, _) = strip_heif(&source).expect("a well formed heif");
        assert_eq!(out.len(), source.len(), "nothing moves");
        for mark in [&b"GPS 33.4484"[..], b"Jane Q Roofer", b"quicktime.author", b"Jane Doe"] {
            assert!(!contains(&out, mark), "{} survived", String::from_utf8_lossy(mark));
        }
        assert!(!contains(&out, b"GPS 51.5 N"), "the EXIF item survived");
        assert_eq!(out.iter().filter(|b| **b == 0xAA).count(), 16, "the picture changed");
        let (twice, _) = strip_heif(&out).expect("still well formed");
        assert_eq!(twice, out, "a second strip changed the file again");
    }

    #[test]
    fn an_item_name_is_cleared_and_the_item_keeps_its_type() {
        let (heif, _) = heif_with_exif();
        let (meta_at, _) = meta_of(&heif);
        let iinf = find(&heif, b"iinf").expect("an item list");
        // The first entry follows the list's version, flags and count, and
        // `heif_with_exif` ends it at the type, with no name at all.
        let infe = iinf.at + 14;
        let size = u32::from_be_bytes([heif[infe], heif[infe + 1], heif[infe + 2], heif[infe + 3]]) as usize;
        let source = inserted(&heif, infe + size, b"IMG_0042.HEIC\0", &[meta_at, iinf.at, infe]);
        assert!(contains(&source, b"IMG_0042"));

        let (out, _) = strip_heif(&source).expect("a well formed heif");
        assert!(!contains(&out, b"IMG_0042"), "the item name survived");
        let items = item_types(&out, &find(&out, b"iinf").expect("an item list"));
        assert_eq!(&items[0].kind, b"hvc1");
    }

    #[test]
    fn a_mime_items_name_goes_and_its_content_type_still_reads() {
        let (heif, _) = heif_with_exif();
        let (meta_at, _) = meta_of(&heif);
        let iinf = find(&heif, b"iinf").expect("an item list");
        let first = iinf.at + 14;
        let size = u32::from_be_bytes([heif[first], heif[first + 1], heif[first + 2], heif[first + 3]]) as usize;
        let second = first + size;
        let mut source = heif;
        source[second + 16..second + 20].copy_from_slice(b"mime");
        let strings = b"photo at 51.5 N.xmp\0application/rdf+xml\0";
        let source = inserted(&source, second + size, strings, &[meta_at, iinf.at, second]);

        let (out, _) = strip_heif(&source).expect("a well formed heif");
        assert!(!contains(&out, b"photo at 51.5"), "the item name survived");
        let items = item_types(&out, &find(&out, b"iinf").expect("an item list"));
        assert_eq!(&items[1].kind, b"mime");
        assert_eq!(items[1].content_type, b"application/rdf+xml", "the content type no longer reads");
    }

    /// One ISOBMFF box with a 32-bit size.
    fn bmff_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut b = be32((body.len() + 8) as u32).to_vec();
        b.extend_from_slice(kind);
        b.extend_from_slice(body);
        b
    }

    const C2PA_UUID: [u8; 16] =
        [0xD8, 0xFE, 0xC3, 0xD6, 0x1B, 0x0E, 0x48, 0x3C, 0x92, 0x97, 0x58, 0x28, 0x87, 0x7E, 0xC4, 0x81];

    /// Content credentials sit in a top-level `uuid` box: who made the
    /// picture, with what, and its edit history. Strip read only the item index
    /// and left the box whole.
    #[test]
    fn c2pa_content_credentials_are_removed() {
        let (mut heif, _) = heif_with_exif();
        let mut body = C2PA_UUID.to_vec();
        body.extend_from_slice(b"manifest\0signed by Ben Meadows, Leica M11");
        heif.extend(bmff_box(b"uuid", &body));

        let (out, _) = strip_heif(&heif).expect("a well formed heif");
        assert_eq!(out.len(), heif.len(), "nothing moves");
        assert!(!contains(&out, b"Ben Meadows"), "the credentials survived");
        assert!(contains(&out, b"free"), "the box should stay as free space");
        assert_eq!(out.iter().filter(|b| **b == 0xAA).count(), 16, "the picture changed");
    }

    /// An animated AVIF or a HEIF sequence carries a movie box, and the movie's
    /// user data holds the location (`©xyz`) and copyright. Strip read only
    /// the item index and reported the file clean.
    #[test]
    fn location_in_a_sequences_movie_box_is_removed() {
        let (mut heif, _) = heif_with_exif();
        let udta = bmff_box(b"udta", &bmff_box(b"\xA9xyz", b"+33.4484-112.0740/"));
        let trak_udta = bmff_box(b"udta", &bmff_box(b"cprt", b"(c) Ben Meadows"));
        let trak = bmff_box(b"trak", &[bmff_box(b"tkhd", &[0; 12]), trak_udta].concat());
        heif.extend(bmff_box(b"moov", &[bmff_box(b"mvhd", &[0; 12]), udta, trak].concat()));

        let (out, _) = strip_heif(&heif).expect("a well formed heif");
        assert_eq!(out.len(), heif.len(), "nothing moves");
        assert!(!contains(&out, b"+33.4484"), "the location survived");
        assert!(!contains(&out, b"Ben Meadows"), "the copyright survived");
        assert!(contains(&out, b"mvhd") && contains(&out, b"tkhd"), "the movie structure must stay");
    }

    /// A sequence's movie, track and media headers each record when it was
    /// created and last modified: the moment the burst was taken. Version 0
    /// holds them as two 32-bit counts, version 1 as two 64-bit counts.
    #[test]
    fn a_sequences_creation_and_modification_times_are_zeroed() {
        let (mut heif, _) = heif_with_exif();
        let times32 = [0xE0, 0, 0, 1, 0xE0, 0, 0, 2];
        let times64 = [0, 0, 0, 0, 0xE0, 0, 0, 3, 0, 0, 0, 0, 0xE0, 0, 0, 4];
        let timescale = 600u32.to_be_bytes();
        let mvhd = bmff_box(b"mvhd", &[&[1, 0, 0, 0][..], &times64, &timescale, &[0; 84]].concat());
        let tkhd = bmff_box(b"tkhd", &[&[0, 0, 0, 3][..], &times32, &[0; 72]].concat());
        let mdhd = bmff_box(b"mdhd", &[&[0, 0, 0, 0][..], &times32, &timescale, &[0; 8]].concat());
        let trak = bmff_box(b"trak", &[tkhd, bmff_box(b"mdia", &mdhd)].concat());
        heif.extend(bmff_box(b"moov", &[mvhd, trak].concat()));

        let (out, wiped) = strip_heif(&heif).expect("a well formed heif");
        assert_eq!(out.len(), heif.len(), "nothing moves");
        for stamp in [&[0xE0, 0, 0, 1][..], &[0xE0, 0, 0, 2], &[0xE0, 0, 0, 3], &[0xE0, 0, 0, 4]] {
            assert!(!contains(&out, stamp), "a timestamp survived: {stamp:02X?}");
        }
        assert!(contains(&out, b"mvhd") && contains(&out, b"tkhd") && contains(&out, b"mdhd"));
        assert_eq!(out.windows(4).filter(|w| *w == timescale).count(), 2, "the timescales went too");
        assert!(wiped > 0);
        let (twice, _) = strip_heif(&out).expect("still well formed");
        assert_eq!(twice, out, "a second strip changed the file again");
    }

    /// ISO 14496-12 allows `udta` and `meta` below the track: in its media,
    /// media information, sample table and edit list. Only the movie and track
    /// levels were freed, so user data one level further down survived.
    #[test]
    fn user_data_deep_in_a_track_is_removed() {
        let (mut heif, _) = heif_with_exif();
        let udta = |tag: &str| bmff_box(b"udta", &bmff_box(b"\xA9xyz", format!("SQUINT-CANARY-GPS-{tag}").as_bytes()));
        let times32 = [0xE0, 0, 0, 5, 0xE0, 0, 0, 6];
        let mdhd = bmff_box(b"mdhd", &[&[0, 0, 0, 0][..], &times32, &[0; 12]].concat());
        let stbl = bmff_box(b"stbl", &[bmff_box(b"stsd", &[0; 8]), udta("stbl")].concat());
        let minf = bmff_box(b"minf", &[stbl, udta("minf")].concat());
        let mdia = bmff_box(b"mdia", &[mdhd, minf, bmff_box(b"meta", b"\0\0\0\0SQUINT-CANARY-GPS-mdia")].concat());
        let edts = bmff_box(b"edts", &udta("edts"));
        let trak = bmff_box(b"trak", &[bmff_box(b"tkhd", &[0; 12]), edts, mdia].concat());
        heif.extend(bmff_box(b"moov", &[bmff_box(b"mvhd", &[0; 12]), trak].concat()));

        let (out, _) = strip_heif(&heif).expect("a well formed heif");
        assert_eq!(out.len(), heif.len(), "nothing moves");
        assert!(!contains(&out, b"SQUINT-CANARY-GPS"), "user data below the track survived");
        assert!(!contains(&out, &[0xE0, 0, 0, 5]), "the media header's time survived");
        assert!(contains(&out, b"stsd") && contains(&out, b"mdhd"), "the track structure must stay");
    }

    #[test]
    fn reports_nothing_wiped_when_there_is_no_metadata() {
        let (heif, exif) = heif_with_exif();
        // Rename the item type so nothing matches what this removes.
        let mut without = heif;
        let at = find_bytes(&without, b"Exif").expect("the declaration");
        without[at..at + 4].copy_from_slice(b"hvc1");

        let (out, wiped) = strip_heif(&without).expect("still a heif");
        assert_eq!(wiped, 0, "nothing should have been removed");
        assert!(contains(&out[exif], b"GPS"), "and nothing should have been touched");
    }

    #[test]
    fn completeness_is_judged_from_the_index() {
        assert!(!is_complete(b"not a heif"));
        assert!(!is_complete(b"\0\0\0\x18ftypheic\0\0\0\0mif1heic"), "a brand alone declares nothing");
    }

    #[test]
    fn refuses_something_that_is_not_a_heif() {
        assert!(strip_heif(b"not a heif at all, not even close").is_none());
    }

    /// An `ftyp` box: major brand, minor version, then compatible brands.
    fn ftyp(major: &[u8; 4], compatible: &[&[u8; 4]]) -> Vec<u8> {
        let mut out = Vec::new();
        let size = 16 + 4 * compatible.len();
        out.extend_from_slice(&be32(size as u32));
        out.extend_from_slice(b"ftyp");
        out.extend_from_slice(major);
        out.extend_from_slice(&be32(0));
        for brand in compatible {
            out.extend_from_slice(*brand);
        }
        out
    }

    #[test]
    fn a_brand_declared_past_the_header_is_not_read_as_one() {
        // An `ftyp` claiming to be far longer than it is, with `avif` planted
        // where a following box would sit. Believing the claim reads that
        // FourCC as a compatible brand and renames the picture.
        let mut lying = ftyp(b"heic", &[b"mif1"]);
        lying.extend_from_slice(&vec![0u8; 400]);
        lying.extend_from_slice(b"avif");
        lying.extend_from_slice(&[0u8; 64]);
        let total = lying.len() as u32;
        lying[0..4].copy_from_slice(&total.to_be_bytes());

        assert!(
            !is_avif(&lying),
            "a FourCC beyond the brand list is not a brand"
        );
        assert!(!is_image_sequence(&lying));
        assert_eq!(container_name(&lying), "HEIC");
        assert!(is_heif(&lying));
    }

    #[test]
    fn a_file_too_short_to_hold_a_brand_list_is_not_read_for_one() {
        // Twelve bytes is enough to be an `ftyp` with a major brand and nothing
        // after it, and the compatible-brand list begins at sixteen. Reaching
        // for it has to yield nothing rather than index past the end: this
        // arrives from a Finder context menu on whatever the user right-clicked.
        for len in 12..=15 {
            let mut short = b"\x00\x00\x00\x0cftypmif1".to_vec();
            short.resize(len, 0);
            assert!(is_heif(&short), "the major brand still reads");
            assert!(!is_avif(&short), "and there are no compatible brands to find");
            assert_eq!(container_name(&short), "HEIC");
        }
    }

    #[test]
    fn an_avif_is_told_apart_from_a_heic() {
        let avif = ftyp(b"avif", &[b"mif1", b"miaf"]);
        assert!(is_avif(&avif));
        assert!(!is_heif(&avif), "an AVIF must not also answer to HEIC");
        assert_eq!(container_name(&avif), "AVIF");

        let heic = ftyp(b"heic", &[b"mif1"]);
        assert!(is_heif(&heic));
        assert!(!is_avif(&heic));
        assert_eq!(container_name(&heic), "HEIC");
    }

    /// The case major brand alone gets wrong: `mif1` is in the HEIF list, so an
    /// AVIF that leads with it would be called a HEIC and named as one in every
    /// message, even though the compatible brands say what it is.
    #[test]
    fn a_mif1_avif_is_recognised_by_its_compatible_brands() {
        let avif = ftyp(b"mif1", &[b"avif"]);
        assert!(is_avif(&avif));
        assert!(!is_heif(&avif));
        assert_eq!(container_name(&avif), "AVIF");

        let heif = ftyp(b"mif1", &[b"heic"]);
        assert!(is_heif(&heif), "mif1 without an AVIF brand stays a HEIF");
        assert!(!is_avif(&heif));
    }

    #[test]
    fn a_lying_ftyp_size_does_not_read_past_the_bytes() {
        // The declared size claims brands that are not there. Reading them
        // would walk into whatever follows in memory and could match `avif` by
        // accident, so an out-of-range size yields no compatible brands.
        let mut avif = ftyp(b"mif1", &[b"avif"]);
        avif[0..4].copy_from_slice(&be32(4096));
        assert!(!is_avif(&avif), "brands past the end are not read");
        assert!(is_heif(&avif), "the major brand still stands on its own");

        // A size smaller than the header cannot bound anything either.
        let mut truncated = ftyp(b"mif1", &[b"avif"]);
        truncated[0..4].copy_from_slice(&be32(8));
        assert!(!is_avif(&truncated));
    }

    #[test]
    fn every_sequence_brand_is_refused_not_only_the_avif_one() {
        // `heic` is one picture and `hevc` is many, one letter apart, and both
        // were in the brand list this reads as a still.
        for brand in [b"msf1", b"hevc", b"hevx", b"avis"] {
            let seq = ftyp(brand, &[b"mif1"]);
            assert!(is_image_sequence(&seq), "{} is a sequence", String::from_utf8_lossy(brand));
        }
        for brand in [b"heic", b"heix", b"heim", b"heis", b"mif1", b"miaf"] {
            let single = ftyp(brand, &[b"mif1"]);
            assert!(
                !is_image_sequence(&single),
                "{} holds one picture",
                String::from_utf8_lossy(brand)
            );
        }
        // Declared only among the compatible brands, which is how a real one
        // is often written.
        assert!(is_image_sequence(&ftyp(b"mif1", &[b"msf1"])));
    }

    #[test]
    fn an_image_sequence_is_not_mistaken_for_a_single_picture() {
        let sequence = ftyp(b"avis", &[b"avif", b"miaf"]);
        assert!(is_avif(&sequence), "a sequence is still an AVIF");
        assert!(is_image_sequence(&sequence));

        // Written the other way round, which is how a real one often is.
        let by_compatible = ftyp(b"avif", &[b"avis", b"miaf"]);
        assert!(is_image_sequence(&by_compatible));

        let single = ftyp(b"avif", &[b"mif1", b"miaf"]);
        assert!(!is_image_sequence(&single), "one picture is not a sequence");

        let heic = ftyp(b"heic", &[b"mif1"]);
        assert!(!is_image_sequence(&heic));

        // The same short-file case the brand walk has to survive.
        assert!(!is_image_sequence(b"\x00\x00\x00\x0cftypavif"));
    }

    #[test]
    fn a_box_size_near_the_top_of_the_address_space_stops_the_walk() {
        // A 64-bit box size the file is free to invent. Added to the offset it
        // wraps, landing below the end of the range, so an unchecked walk reads
        // it as a box that fits and then steps backwards and never finishes.
        let mut bytes = b"\x00\x00\x00\x10ftypheic\x00\x00\x00\x00".to_vec();
        bytes.extend_from_slice(&1u32.to_be_bytes()); // size 1: the real size is 64-bit
        bytes.extend_from_slice(b"meta");
        bytes.extend_from_slice(&u64::MAX.to_be_bytes());

        // Reaching an answer at all is the assertion; a walk that wrapped would
        // not return from here.
        assert!(!is_complete(&bytes), "nothing in this file locates an item");
        assert!(strip_heif(&bytes).is_none());
    }

    #[test]
    fn an_avif_is_stripped_by_the_same_walk_as_a_heif() {
        // Same tree, AVIF brand: the ISOBMFF layout is what the strip reads,
        // and the codec in the tiles is not part of it.
        let (mut bytes, exif) = heif_with_exif();
        assert!(contains(&bytes[exif.clone()], b"GPS"));
        bytes[8..12].copy_from_slice(b"avif");
        assert!(is_avif(&bytes));

        let (out, wiped) = strip_heif(&bytes).expect("an AVIF strips");
        assert!(wiped > 0, "the EXIF item should have been destroyed");
        assert!(!contains(&out[exif], b"GPS"));
        assert!(is_complete(&bytes), "and the index still describes the file");
    }

    /// Found by the fuzzer: an `iloc` box of exactly eight bytes that declares
    /// version 2, whose item count is four bytes wide. The walk read those four
    /// bytes past the end of the box and panicked. It now refuses the box.
    #[test]
    fn an_iloc_too_short_for_its_version_is_refused() {
        let hostile: [u8; 62] = [
            0x00, 0x00, 0x00, 0x2e, 0x66, 0x74, 0x79, 0x70, 0x6d, 0x73, 0x66, 0x31, 0x68, 0x65,
            0x76, 0x63, 0x6d, 0xff, 0xff, 0xff, 0xff, 0x73, 0x00, 0x2d, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x70, 0x68, 0x65, 0x0c, 0x66, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x69, 0x6c, 0x6f, 0x63, 0xa3, 0x00,
            0x00, 0x00, 0x2e, 0x66, 0x74, 0x79,
        ];
        assert!(!is_complete(&hostile));
        if let Some((out, _)) = strip_heif(&hostile) {
            assert_eq!(out.len(), hostile.len());
        }
    }

    #[test]
    fn empty_extents_without_width_are_refused_rather_than_walked() {
        // One item declaring two extents with every field width zero.
        let mut iloc = Vec::new();
        iloc.extend_from_slice(&be32(0));
        iloc.extend_from_slice(b"iloc");
        iloc.extend_from_slice(&[1, 0, 0, 0]);
        iloc.extend_from_slice(&[0, 0]);
        iloc.extend_from_slice(&1u16.to_be_bytes());
        iloc.extend_from_slice(&1u16.to_be_bytes());
        iloc.extend_from_slice(&0u16.to_be_bytes());
        iloc.extend_from_slice(&0u16.to_be_bytes());
        iloc.extend_from_slice(&2u16.to_be_bytes());
        let n = iloc.len() as u32;
        iloc[0..4].copy_from_slice(&be32(n));
        let b = Box { at: 0, size: iloc.len(), header: 8 };
        assert!(item_extents(&iloc, &b).is_none());

        // A single zero-width extent is still read.
        let last = iloc.len() - 1;
        iloc[last] = 1;
        assert_eq!(item_extents(&iloc, &b).map(|items| items.len()), Some(1));
    }

    /// The two XMP packets an iPhone 17 Pro Max writes beside its gain map
    /// and its segmentation matte, verbatim from a camera file.
    const IPHONE_GAIN_MAP_XMP: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="XMP Core 6.0.0">
   <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
      <rdf:Description rdf:about=""
            xmlns:HDRGainMap="http://ns.apple.com/HDRGainMap/1.0/">
         <HDRGainMap:HDRGainMapVersion>131072</HDRGainMap:HDRGainMapVersion>
         <HDRGainMap:HDRGainMapHeadroom>3.500636</HDRGainMap:HDRGainMapHeadroom>
      </rdf:Description>
   </rdf:RDF>
</x:xmpmeta>"#;
    const IPHONE_MATTE_XMP: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="XMP Core 6.0.0">
   <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
      <rdf:Description rdf:about=""
            xmlns:semanticSegmentationMatte="http://ns.apple.com/semanticSegmentationMatte/1.0/">
         <semanticSegmentationMatte:SemanticSegmentationMatteVersion>65536</semanticSegmentationMatte:SemanticSegmentationMatteVersion>
      </rdf:Description>
   </rdf:RDF>
</x:xmpmeta>"#;
    /// The XMP an iPhone writes into the gain map of a JPEG, verbatim from a
    /// camera file. Beside the HEIF packet it names the auxiliary image's kind
    /// and pixel format, and the kind is a word rather than a number.
    pub(crate) const IPHONE_JPEG_GAIN_MAP_XMP: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="XMP Core 6.0.0">
   <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
      <rdf:Description rdf:about=""
            xmlns:apdi="http://ns.apple.com/pixeldatainfo/1.0/"
            xmlns:HDRGainMap="http://ns.apple.com/HDRGainMap/1.0/">
         <apdi:AuxiliaryImageType>urn:com:apple:photo:2020:aux:hdrgainmap</apdi:AuxiliaryImageType>
         <apdi:NativeFormat>1278226488</apdi:NativeFormat>
         <apdi:StoredFormat>1278226488</apdi:StoredFormat>
         <HDRGainMap:HDRGainMapVersion>131072</HDRGainMap:HDRGainMapVersion>
         <HDRGainMap:HDRGainMapHeadroom>2.839412</HDRGainMap:HDRGainMapHeadroom>
      </rdf:Description>
   </rdf:RDF>
</x:xmpmeta>"#;
    /// The XMP of an Ultra HDR gain map, verbatim from a file. Google writes
    /// its parameters as attributes of the description, not as elements.
    pub(crate) const ULTRA_HDR_GAIN_MAP_XMP: &str = r#"<x:xmpmeta
  xmlns:x="adobe:ns:meta/"
  x:xmptk="Adobe XMP Core 5.1.2">
  <rdf:RDF
    xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
    <rdf:Description
      xmlns:hdrgm="http://ns.adobe.com/hdr-gain-map/1.0/"
      hdrgm:Version="1.0"
      hdrgm:GainMapMin="0"
      hdrgm:GainMapMax="15.9993"
      hdrgm:Gamma="1"
      hdrgm:OffsetSDR="0.015625"
      hdrgm:OffsetHDR="0.015625"
      hdrgm:HDRCapacityMin="0"
      hdrgm:HDRCapacityMax="15.9993"
      hdrgm:BaseRenditionIsHDR="False"/>
  </rdf:RDF>
</x:xmpmeta>
"#;

    #[test]
    fn rendering_xmp_is_kept_and_anything_else_is_not() {
        assert!(xmp_is_rendering_only(IPHONE_GAIN_MAP_XMP.as_bytes()));
        assert!(xmp_is_rendering_only(IPHONE_MATTE_XMP.as_bytes()));
        // Trailing NULs and padding, as an item can carry, do not change that.
        let mut padded = IPHONE_GAIN_MAP_XMP.as_bytes().to_vec();
        padded.extend_from_slice(b"   \n\0\0\0");
        assert!(xmp_is_rendering_only(&padded));

        let with_location = IPHONE_GAIN_MAP_XMP.replace(
            "<HDRGainMap:HDRGainMapVersion>",
            "<exif:GPSLatitude>51,30.4N</exif:GPSLatitude><HDRGainMap:HDRGainMapVersion>",
        );
        let other_namespace = IPHONE_GAIN_MAP_XMP.replace(
            "http://ns.apple.com/HDRGainMap/1.0/",
            "http://ns.adobe.com/exif/1.0/",
        );
        let text_value = IPHONE_GAIN_MAP_XMP.replace("3.500636", "Ben's iPhone");
        let commented = IPHONE_GAIN_MAP_XMP.replace("</rdf:RDF>", "<!-- 51.5 N --></rdf:RDF>");
        let named = IPHONE_GAIN_MAP_XMP.replace("rdf:about=\"\"", "rdf:about=\"uuid:faf5bdd5\"");
        for refused in [&with_location, &other_namespace, &text_value, &commented, &named] {
            assert!(!xmp_is_rendering_only(refused.as_bytes()), "kept: {refused}");
        }
        assert!(!xmp_is_rendering_only(b""));
        assert!(!xmp_is_rendering_only(&[0xFF, 0xFE, 0x3C]));
        // White space before a tag's name, with letters of more than one byte.
        assert!(!xmp_is_rendering_only("< \u{e9}\u{e9}>".as_bytes()));
    }

    /// What Photos writes into the gain map of an edited JPEG: the camera's
    /// packet with the picture's size and the time of the edit beside it.
    const EDITED_JPEG_GAIN_MAP_XMP: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="XMP Core 6.0.0">
   <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
      <rdf:Description rdf:about=""
            xmlns:exif="http://ns.adobe.com/exif/1.0/"
            xmlns:apdi="http://ns.apple.com/pixeldatainfo/1.0/"
            xmlns:HDRGainMap="http://ns.apple.com/HDRGainMap/1.0/"
            xmlns:xmp="http://ns.adobe.com/xap/1.0/">
         <exif:PixelYDimension>2266</exif:PixelYDimension>
         <exif:PixelXDimension>4032</exif:PixelXDimension>
         <apdi:NativeFormat>1278226488</apdi:NativeFormat>
         <apdi:AuxiliaryImageType>urn:com:apple:photo:2020:aux:hdrgainmap</apdi:AuxiliaryImageType>
         <apdi:StoredFormat>1278226488</apdi:StoredFormat>
         <HDRGainMap:HDRGainMapVersion>65536</HDRGainMap:HDRGainMapVersion>
         <xmp:MetadataDate>2031-02-03T04:05:06-07:00</xmp:MetadataDate>
      </rdf:Description>
   </rdf:RDF>
</x:xmpmeta>"#;

    fn rewritten(packet: &str) -> Option<String> {
        rendering_only_xmp(packet.as_bytes()).map(|p| String::from_utf8(p).unwrap())
    }

    /// A packet with rendering parameters and more comes back holding the
    /// parameters, each with the value it had, and none of the rest.
    #[test]
    fn a_rewritten_packet_holds_the_rendering_parameters_and_nothing_else() {
        let out = rewritten(EDITED_JPEG_GAIN_MAP_XMP).expect("an edited photo's packet is rewritten");
        assert!(xmp_is_rendering_only(out.as_bytes()), "{out}");
        for kept in [
            "<apdi:NativeFormat>1278226488</apdi:NativeFormat>",
            "<apdi:StoredFormat>1278226488</apdi:StoredFormat>",
            "<apdi:AuxiliaryImageType>urn:com:apple:photo:2020:aux:hdrgainmap</apdi:AuxiliaryImageType>",
            "<HDRGainMap:HDRGainMapVersion>65536</HDRGainMap:HDRGainMapVersion>",
        ] {
            assert!(out.contains(kept), "lost {kept}: {out}");
        }
        for gone in ["exif", "MetadataDate", "2031", "2266", "4032", "XMP Core"] {
            assert!(!out.contains(gone), "kept {gone}: {out}");
        }

        // Ultra HDR's attributes and per-channel sequence, with a location
        // written three ways and a structure nested beside them.
        let google = ULTRA_HDR_GAIN_MAP_XMP
            .replace("hdrgm:GainMapMax=\"15.9993\"", "")
            .replace(
                "hdrgm:Version=\"1.0\"",
                "xmlns:exif=\"http://ns.adobe.com/exif/1.0/\" exif:GPSLatitude=\"51,30.4N\" hdrgm:Version=\"1.0\"",
            )
            .replace(
                "/>\n  </rdf:RDF>",
                "><exif:GPSLongitude>0,7.5W</exif:GPSLongitude>\
                 <hdrgm:GainMapMax><rdf:Seq><rdf:li>15.9</rdf:li><rdf:li>14.2</rdf:li><rdf:li>13.0</rdf:li></rdf:Seq></hdrgm:GainMapMax>\
                 <exif:Where><rdf:Description exif:GPSAltitude=\"331\"><exif:Place>home</exif:Place></rdf:Description></exif:Where>\
                 </rdf:Description>\n  </rdf:RDF>",
            );
        assert!(!xmp_is_rendering_only(google.as_bytes()));
        let out = rewritten(&google).expect("an Ultra HDR packet with a location is rewritten");
        assert!(xmp_is_rendering_only(out.as_bytes()), "{out}");
        for kept in [
            "hdrgm:Version=\"1.0\"",
            "hdrgm:HDRCapacityMax=\"15.9993\"",
            "hdrgm:BaseRenditionIsHDR=\"False\"",
            "<hdrgm:GainMapMax><rdf:Seq><rdf:li>15.9</rdf:li><rdf:li>14.2</rdf:li><rdf:li>13.0</rdf:li></rdf:Seq></hdrgm:GainMapMax>",
        ] {
            assert!(out.contains(kept), "lost {kept}: {out}");
        }
        for gone in ["exif", "GPS", "51,30", "0,7.5W", "331", "home", "Where"] {
            assert!(!out.contains(gone), "kept {gone}: {out}");
        }
    }

    /// A packet is not rewritten when a rendering parameter cannot be carried
    /// as it stands, or when the packet is not read with certainty.
    #[test]
    fn a_packet_is_not_rewritten_when_its_rendering_parameters_are_in_doubt() {
        let edited = EDITED_JPEG_GAIN_MAP_XMP;
        let google = ULTRA_HDR_GAIN_MAP_XMP;
        let refused = [
            // A property the renderer does not read, in a rendering namespace.
            edited.replace("<apdi:NativeFormat>", "<HDRGainMap:Latitude>33.4484</HDRGainMap:Latitude><apdi:NativeFormat>"),
            google.replace("hdrgm:Gamma=\"1\"", "hdrgm:Gamma=\"1\" hdrgm:DeviceID=\"8675309\" xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\" xmp:Rating=\"5\""),
            // A value that is not what the property holds.
            edited.replace("65536", "Ben's iPhone"),
            edited.replace("aux:hdrgainmap<", "aux:hdrgainmap at home<"),
            // A rendering parameter inside another property, on another
            // element, given twice, or holding a value and a sequence.
            edited.replace("<apdi:StoredFormat>1278226488</apdi:StoredFormat>", "<exif:Inner><apdi:StoredFormat>1278226488</apdi:StoredFormat></exif:Inner>"),
            edited.replace("<exif:PixelYDimension>", "<exif:PixelYDimension apdi:StoredFormat=\"7\">"),
            edited.replace("<apdi:StoredFormat>", "<apdi:NativeFormat>7</apdi:NativeFormat><apdi:StoredFormat>"),
            edited.replace("<apdi:StoredFormat>1278226488", "<apdi:StoredFormat>1278226488<rdf:Seq><rdf:li>7</rdf:li></rdf:Seq>"),
            edited.replace("<apdi:StoredFormat>1278226488", "<apdi:StoredFormat><rdf:Seq><rdf:li>7</rdf:li></rdf:Seq>1278226488"),
            edited.replace("<apdi:StoredFormat>1278226488</apdi:StoredFormat>", "<apdi:StoredFormat></apdi:StoredFormat>"),
            // A prefix that means two things, one nobody declared, a default
            // namespace, single quotes, a comment, a processing instruction,
            // and a tag left open.
            edited.replace("<exif:PixelYDimension>", "<exif:PixelYDimension xmlns:apdi=\"http://ns.adobe.com/exif/1.0/\">"),
            edited.replace("<xmp:MetadataDate>2031-02-03T04:05:06-07:00</xmp:MetadataDate>", "<dc:creator>Ben</dc:creator>"),
            edited.replace("rdf:about=\"\"", "rdf:about=\"\" xmlns=\"http://ns.adobe.com/exif/1.0/\""),
            edited.replace("rdf:about=\"\"", "rdf:about=''"),
            edited.replace("</rdf:RDF>", "<!-- 51.5 N --></rdf:RDF>"),
            edited.replace("</rdf:RDF>", "<?shot at home?></rdf:RDF>"),
            edited.replace("</rdf:Description>", ""),
            // Words outside any property.
            edited.replace("</rdf:RDF>", "at home</rdf:RDF>"),
            // A value split in two by the packet wrapper.
            edited.replace("<apdi:StoredFormat>1278226488", "<apdi:StoredFormat>12<?xpacket end=\"w\"?>78226488"),
            // The system's tone map description beside the rest.
            edited.replace("<exif:PixelYDimension>", "<HDRToneMap:Version xmlns:HDRToneMap=\"http://ns.apple.com/HDRToneMap/1.0/\">1</HDRToneMap:Version><exif:PixelYDimension>"),
            // White space before a tag's name.
            edited.replace("<exif:PixelYDimension>", "< \u{e9}\u{e9}><exif:PixelYDimension>"),
        ];
        for packet in &refused {
            assert!(!xmp_is_rendering_only(packet.as_bytes()), "the case is rendering-only already: {packet}");
            assert_eq!(rewritten(packet), None, "rewritten: {packet}");
        }
        // A sequence with an item left empty, or split in two, would put a
        // value in another channel's place.
        let per_channel = |items: &str| {
            ULTRA_HDR_GAIN_MAP_XMP.replace("hdrgm:GainMapMax=\"15.9993\"", "xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\" xmp:Rating=\"5\"").replace(
                "/>\n  </rdf:RDF>",
                &format!("><hdrgm:GainMapMax><rdf:Seq>{items}</rdf:Seq></hdrgm:GainMapMax></rdf:Description>\n  </rdf:RDF>"),
            )
        };
        assert!(rewritten(&per_channel("<rdf:li>15.9</rdf:li><rdf:li>14.2</rdf:li><rdf:li>13.0</rdf:li>")).is_some());
        for items in [
            "<rdf:li>15.9</rdf:li><rdf:li></rdf:li><rdf:li>13.0</rdf:li>",
            "<rdf:li>15.9</rdf:li><rdf:li> </rdf:li><rdf:li>13.0</rdf:li>",
            "<rdf:li>15.9</rdf:li><rdf:li>14<?xpacket end=\"w\"?>.2</rdf:li><rdf:li>13.0</rdf:li>",
            "",
        ] {
            assert_eq!(rewritten(&per_channel(items)), None, "rewritten: {items}");
        }
        // Nothing to carry.
        let no_parameters = edited
            .lines()
            .filter(|line| !line.contains("<apdi:") && !line.contains("<HDRGainMap:"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(rewritten(&no_parameters), None);
        assert_eq!(rendering_only_xmp(b""), None);
        assert_eq!(rendering_only_xmp(&[0xFF, 0xFE, 0x3C]), None);
    }

    /// The gain maps inside JPEGs, from both vendors, are rendering parameters
    /// too, and the same packets with anything personal added are not.
    #[test]
    fn jpeg_gain_map_xmp_is_kept_and_anything_added_to_it_is_not() {
        assert!(xmp_is_rendering_only(IPHONE_JPEG_GAIN_MAP_XMP.as_bytes()));
        assert!(xmp_is_rendering_only(ULTRA_HDR_GAIN_MAP_XMP.as_bytes()));
        // Ultra HDR writes one value per colour channel as a sequence.
        let per_channel = ULTRA_HDR_GAIN_MAP_XMP.replace(
            "/>\n  </rdf:RDF>",
            "><hdrgm:GainMapMax><rdf:Seq><rdf:li>15.9</rdf:li><rdf:li>14.2</rdf:li>\
             <rdf:li>13.0</rdf:li></rdf:Seq></hdrgm:GainMapMax></rdf:Description>\n  </rdf:RDF>",
        );
        assert!(xmp_is_rendering_only(per_channel.as_bytes()), "{per_channel}");

        let apple = IPHONE_JPEG_GAIN_MAP_XMP;
        let google = ULTRA_HDR_GAIN_MAP_XMP;
        let refused = [
            // A different word where the auxiliary image's kind goes.
            apple.replace("aux:hdrgainmap<", "aux:hdrgainmap Ben's iPhone<"),
            // Location written as an attribute, in its own namespace.
            google.replace(
                "hdrgm:Version=\"1.0\"",
                "xmlns:exif=\"http://ns.adobe.com/exif/1.0/\" exif:GPSLatitude=\"51.5\" hdrgm:Version=\"1.0\"",
            ),
            // A prefix nobody declared.
            google.replace("hdrgm:Gamma=", "exif:Gamma="),
            // Words where numbers go, as an attribute and inside a sequence.
            google.replace("hdrgm:Gamma=\"1\"", "hdrgm:Gamma=\"Ben\""),
            per_channel.replace("<rdf:li>14.2</rdf:li>", "<rdf:li>Ben</rdf:li>"),
            // An attribute without a namespace at all.
            google.replace("hdrgm:Gamma=", "Gamma="),
            // A rendering attribute somewhere other than the description.
            per_channel.replace("<rdf:li>15.9", "<rdf:li hdrgm:Gamma=\"1\">15.9"),
        ];
        for packet in &refused {
            assert!(!xmp_is_rendering_only(packet.as_bytes()), "kept: {packet}");
        }
    }

    /// Ways to carry text or numbers through a packet that otherwise looks
    /// like rendering parameters: single quotes, a processing instruction, a
    /// property name the renderer does not use, a word where a number goes,
    /// and a sequence that belongs to no property.
    #[test]
    fn rendering_xmp_smuggling_shapes_are_refused() {
        let apple = IPHONE_JPEG_GAIN_MAP_XMP;
        let google = ULTRA_HDR_GAIN_MAP_XMP;
        let wrapped = format!(
            "<?xpacket begin=\"\u{FEFF}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>{apple}<?xpacket end=\"w\"?>"
        );
        assert!(xmp_is_rendering_only(wrapped.as_bytes()), "the standard wrapper was refused");

        let refused = [
            google.replace("hdrgm:Version=\"1.0\"", "hdrgm:Version='1.0' hdrgm:Gamma='Ben Meadows 33.4484'"),
            wrapped.replace("id=\"W5M0MpCehiHzreSzNTczkc9d\"", "id=\"W5M0MpCehiHzreSzNTczkc9d\" note=\"shot at home\""),
            wrapped.replace("<?xpacket end=\"w\"?>", "<?xpacket shot by Ben Meadows?>"),
            apple.replace(
                "<HDRGainMap:HDRGainMapVersion>",
                "<HDRGainMap:Latitude>33.4484</HDRGainMap:Latitude><HDRGainMap:HDRGainMapVersion>",
            ),
            google.replace("hdrgm:Gamma=\"1\"", "hdrgm:Gamma=\"1\" hdrgm:DeviceID=\"8675309\""),
            google.replace("hdrgm:Gamma=\"1\"", "hdrgm:Gamma=\"True\""),
            apple.replace(
                "<apdi:NativeFormat>",
                "<rdf:Seq><rdf:li>1609459200</rdf:li></rdf:Seq><apdi:NativeFormat>",
            ),
        ];
        for packet in &refused {
            assert!(!xmp_is_rendering_only(packet.as_bytes()), "kept: {packet}");
        }
    }

    /// `heif_with_exif` with its second item turned into an XMP item holding
    /// `packet`, and where that packet lies.
    fn heif_with_xmp(packet: &[u8]) -> (Vec<u8>, std::ops::Range<usize>) {
        let (heif, exif) = heif_with_exif();
        assert!(packet.len() >= exif.len(), "the helper only grows the item");
        let (meta_at, _) = meta_of(&heif);
        let iinf = find(&heif, b"iinf").expect("an item list");
        let first = iinf.at + 14;
        let size = u32::from_be_bytes([heif[first], heif[first + 1], heif[first + 2], heif[first + 3]]) as usize;
        let second = first + size;
        let mut source = heif;
        source[second + 16..second + 20].copy_from_slice(b"mime");
        let strings = b"\0application/rdf+xml\0";
        let source = inserted(&source, second + size, strings, &[meta_at, iinf.at, second]);

        let start = exif.start + strings.len();
        let grown = packet.len() - exif.len();
        let (_, mdat) = boxes(&source, 0..source.len()).into_iter().find(|(k, _)| *k == b"mdat").expect("mdat");
        let mut source = inserted(&source, start + exif.len(), &vec![0; grown], &[mdat.at]);
        source[start..start + packet.len()].copy_from_slice(packet);
        let iloc = find(&source, b"iloc").expect("an index");
        let length = iloc.at + 16 + 16 + 12;
        source[length..length + 4].copy_from_slice(&be32(packet.len() as u32));
        (source, start..start + packet.len())
    }

    /// A gain map's XMP as an editor might leave it: the camera's rendering
    /// properties, and beside them dates, the editing program, the document's
    /// identifiers, a place and a name.
    fn edited_heic_gain_map_xmp() -> String {
        IPHONE_GAIN_MAP_XMP.replace(
            "</rdf:Description>",
            "<xmp:MetadataDate xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\">2031-02-03T04:05:06-07:00</xmp:MetadataDate>\
             <exif:GPSLatitude xmlns:exif=\"http://ns.adobe.com/exif/1.0/\">51,30.4N</exif:GPSLatitude>\
             <xmp:CreateDate xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\">2030-11-12T13:14:15-07:00</xmp:CreateDate>\
             <xmp:CreatorTool xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\">PLANTED-TOOL 9.9</xmp:CreatorTool>\
             <xmpMM:DocumentID xmlns:xmpMM=\"http://ns.adobe.com/xap/1.0/mm/\">xmp.did:0123456789abcdef</xmpMM:DocumentID>\
             <xmpMM:InstanceID xmlns:xmpMM=\"http://ns.adobe.com/xap/1.0/mm/\">xmp.iid:fedcba9876543210</xmpMM:InstanceID>\
             <dc:creator xmlns:dc=\"http://purl.org/dc/elements/1.1/\">PLANTED-OWNER</dc:creator></rdf:Description>",
        )
    }

    /// An XMP item holding rendering properties and more keeps the properties,
    /// each with its value, loses the rest, and nothing else in the file moves
    /// or changes.
    #[test]
    fn a_heic_items_mixed_xmp_keeps_its_rendering_properties_and_nothing_else() {
        let packet = edited_heic_gain_map_xmp();
        assert!(!xmp_is_rendering_only(packet.as_bytes()), "the packet must hold more than rendering properties");
        let (source, at) = heif_with_xmp(packet.as_bytes());
        let (out, wiped) = strip_heif(&source).expect("a well formed heif");

        assert_eq!(out.len(), source.len());
        assert_eq!(out[..at.start], source[..at.start], "bytes before the item changed");
        assert_eq!(out[at.end..], source[at.end..], "bytes after the item changed");
        assert_eq!(wiped, packet.len());
        let kept = std::str::from_utf8(&out[at]).expect("UTF-8");
        assert!(xmp_is_rendering_only(kept.as_bytes()), "{kept}");
        for (property, value) in rendering_values(IPHONE_GAIN_MAP_XMP) {
            assert!(kept.contains(&format!("<{property}>{value}</{property}>")), "lost {property}: {kept}");
        }
        for gone in [
            "MetadataDate", "2031", "CreateDate", "2030", "CreatorTool", "PLANTED", "DocumentID", "xmp.did", "0123456789abcdef",
            "InstanceID", "xmp.iid", "fedcba9876543210", "xmpMM", "GPS", "51,30", "creator", "exif", "XMP Core",
        ] {
            assert!(!kept.contains(gone), "kept {gone}: {kept}");
        }

        let (twice, again) = strip_heif(&out).expect("still well formed");
        assert_eq!(twice, out, "a second strip changed the file");
        assert_eq!(again, 0);
    }

    /// Each rendering property written as an element in `packet`, with its
    /// value, read by its tag rather than through the code under test.
    fn rendering_values(packet: &str) -> Vec<(String, String)> {
        let mut found = Vec::new();
        for prefix in ["HDRGainMap:", "apdi:"] {
            let mut rest = packet;
            while let Some(at) = rest.find(&format!("<{prefix}")) {
                let tag_end = at + rest[at..].find('>').expect("a closed tag");
                let name = &rest[at + 1..tag_end];
                let value_end = tag_end + rest[tag_end..].find("</").expect("a closing tag");
                found.push((name.to_string(), rest[tag_end + 1..value_end].to_string()));
                rest = &rest[value_end..];
            }
        }
        assert!(!found.is_empty(), "the camera's packet names no rendering property");
        found
    }

    /// An item that was emptied: still `length` bytes, a packet wrapper around
    /// an `x:xmpmeta` element with nothing inside, and spaces between.
    fn assert_emptied(item: &[u8], length: usize) {
        assert_eq!(item.len(), length);
        let text = std::str::from_utf8(item).expect("UTF-8");
        let body = text
            .strip_prefix("<?xpacket begin=\"\u{FEFF}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>")
            .and_then(|rest| rest.strip_suffix("<?xpacket end=\"w\"?>"))
            .unwrap_or_else(|| panic!("no packet wrapper: {text}"));
        assert_eq!(body.trim_end_matches(' '), "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"/>", "not emptied: {text}");
    }

    /// XMP with no rendering property in it, or with one that cannot be told
    /// from the rest, becomes an empty packet as it always did.
    #[test]
    fn a_heic_items_xmp_is_emptied_when_there_is_nothing_certain_to_keep() {
        let located = "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\
            <rdf:Description rdf:about=\"\" xmlns:exif=\"http://ns.adobe.com/exif/1.0/\" exif:GPSLatitude=\"51,30.4N\"/></rdf:RDF></x:xmpmeta>"
            .to_string();
        let doubtful = edited_heic_gain_map_xmp().replace("3.500636", "Field Camera");
        assert_ne!(doubtful, edited_heic_gain_map_xmp(), "the camera's packet no longer holds that headroom");
        for packet in [located, doubtful] {
            let (source, at) = heif_with_xmp(packet.as_bytes());
            let (out, _) = strip_heif(&source).expect("a well formed heif");
            assert_emptied(&out[at], packet.len());
        }
    }

    /// The rewrite fills the item exactly, and a rewrite that would not fit
    /// is not made.
    #[test]
    fn a_rewritten_packet_is_the_length_of_its_item_or_is_not_written() {
        let packet = edited_heic_gain_map_xmp();
        let fitted = rendering_xmp_in_place(packet.as_bytes()).expect("a mixed packet is rewritten");
        assert_eq!(fitted.len(), packet.len());

        // Terse prefixes and attribute form: the rewrite spells the namespace
        // prefix out and comes out longer than this.
        let terse = "<x:xmpmeta xmlns:x=\"adobe:ns:meta/\"><rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\
            <rdf:Description rdf:about=\"\" xmlns:a=\"http://ns.apple.com/HDRGainMap/1.0/\" a:HDRGainMapVersion=\"65536\" \
            xmlns:d=\"http://purl.org/dc/elements/1.1/\" d:t=\"x\"/></rdf:RDF></x:xmpmeta>";
        let rewrite = rendering_only_xmp(terse.as_bytes()).expect("the terse packet is rewritten");
        assert!(rewrite.len() > terse.len(), "the terse packet is no longer shorter than its rewrite");
        assert!(rendering_xmp_in_place(terse.as_bytes()).is_none());
        let (source, at) = heif_with_xmp(terse.as_bytes());
        let (out, _) = strip_heif(&source).expect("a well formed heif");
        assert_emptied(&out[at], terse.len());
    }

    #[test]
    fn an_empty_xmp_packet_fills_its_item_exactly() {
        for length in [127, 445, 4096] {
            let packet = empty_xmp(length);
            assert_eq!(packet.len(), length);
            let text = std::str::from_utf8(&packet).expect("UTF-8");
            assert!(text.starts_with("<?xpacket begin="));
            assert!(text.ends_with("<?xpacket end=\"w\"?>"));
        }
        assert_eq!(empty_xmp(40), vec![0; 40], "too short for a packet");
    }

    #[test]
    fn the_exif_written_back_keeps_apples_headroom_and_nothing_else() {
        let values = [(41767, 25207), (0, 1)];
        // An Apple-shaped EXIF item to read from: the block this module writes,
        // carrying the two maker note values, is one.
        let source = exif_block(Some(values), None);
        assert_eq!(apple_headroom(&source), Some(values));

        let mut original = source;
        original.resize(2596, 0x55);
        let written = exif_replacement(&original);
        assert_eq!(written.len(), original.len(), "the item keeps its length");
        assert_eq!(&written[..10], b"\0\0\0\x06Exif\0\0", "laid out as an iPhone lays it out");
        assert_eq!(&written[10..14], b"MM\0*");
        assert_eq!(apple_headroom(&written), Some(values));

        // Without Apple's values the block is the plain one, and an item too
        // short even for that is zeroed.
        let plain = exif_replacement(&[0x55; 200]);
        assert_eq!(apple_headroom(&plain), None);
        assert_eq!(&plain[4..10], b"Exif\0\0");
        assert_eq!(exif_replacement(&[0x55; 20]), vec![0; 20]);
    }

    #[test]
    fn a_version_3_item_entry_is_read_at_its_own_offsets() {
        // infe version 3: four-byte item id, two-byte protection index, type.
        let mut infe = Vec::new();
        infe.extend_from_slice(&be32(22));
        infe.extend_from_slice(b"infe");
        infe.extend_from_slice(&[3, 0, 0, 0]);
        infe.extend_from_slice(&be32(70_000));
        infe.extend_from_slice(&0u16.to_be_bytes());
        infe.extend_from_slice(b"Exif");
        let mut iinf = Vec::new();
        iinf.extend_from_slice(&be32(0));
        iinf.extend_from_slice(b"iinf");
        iinf.extend_from_slice(&[1, 0, 0, 0]);
        iinf.extend_from_slice(&be32(1));
        iinf.extend_from_slice(&infe);
        let n = iinf.len() as u32;
        iinf[0..4].copy_from_slice(&be32(n));
        let items = item_types(&iinf, &Box { at: 0, size: iinf.len(), header: 8 });
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, 70_000);
        assert_eq!(&items[0].kind, b"Exif");
    }

    #[test]
    fn metadata_stored_where_it_cannot_be_overwritten_is_a_refusal() {
        let (mut heif, exif) = heif_with_exif();
        // Point the EXIF item at a data reference other than this file.
        let iloc = find(&heif, b"iloc").expect("iloc");
        let second_entry = iloc.at + iloc.header + 4 + 2 + 2 + 16;
        heif[second_entry + 4..second_entry + 6].copy_from_slice(&1u16.to_be_bytes());
        assert!(strip_heif(&heif).is_none(), "an EXIF item not in this file was reported as removed");
        assert!(contains(&heif[exif], b"GPS"));
    }

    /// One box as `(kind, start, end)`.
    type Child = ([u8; 4], usize, usize);

    /// The top-level `meta` box of a fixture and its body's children.
    fn meta_children(heif: &[u8]) -> (std::ops::Range<usize>, Vec<Child>) {
        let (_, meta) = boxes(heif, 0..heif.len()).into_iter().find(|(k, _)| *k == b"meta").expect("meta");
        let children = boxes(heif, meta.at + meta.header + 4..meta.at + meta.size)
            .into_iter()
            .map(|(k, b)| ([k[0], k[1], k[2], k[3]], b.at, b.at + b.size))
            .collect();
        (meta.at..meta.at + meta.size, children)
    }

    #[test]
    fn a_decoy_index_outside_meta_does_not_hide_the_exif() {
        let (heif, _) = heif_with_exif();
        let (_, children) = meta_children(&heif);
        let child = |kind: &[u8; 4]| children.iter().find(|c| &c.0 == kind).map(|c| heif[c.1..c.2].to_vec()).expect("child");
        // A top-level copy of the index in which the EXIF item is declared a
        // picture: read first, it says there is no metadata to remove.
        let mut decoy_iinf = child(b"iinf");
        let exif_type = find_bytes(&decoy_iinf, b"Exif").expect("the EXIF item");
        decoy_iinf[exif_type..exif_type + 4].copy_from_slice(b"hvc1");
        let mut decoyed = heif.clone();
        decoyed.extend_from_slice(&decoy_iinf);
        decoyed.extend_from_slice(&child(b"iloc"));
        if let Some((out, _)) = strip_heif(&decoyed) {
            assert!(!contains(&out, b"GPS 51.5 N"), "a top-level decoy index kept the location");
        }

        // Two file-level `meta` boxes: which one a reader takes is its own
        // choice, so neither is trusted.
        let (meta, _) = meta_children(&heif);
        let mut twice = heif.clone();
        twice.extend_from_slice(&heif[meta]);
        assert!(strip_heif(&twice).is_none(), "a second meta box was not refused");
    }

    #[test]
    fn an_item_located_twice_is_refused() {
        // The picture's entry renumbered as the EXIF item: the first entry
        // for that item then names the picture, and the EXIF goes unread.
        let (mut heif, _) = heif_with_exif();
        let (_, children) = meta_children(&heif);
        let iloc = children.iter().find(|c| &c.0 == b"iloc").expect("iloc");
        let first_entry = iloc.1 + 8 + 4 + 2 + 2;
        assert_eq!(&heif[first_entry..first_entry + 2], &1u16.to_be_bytes(), "the test is aimed at the first item id");
        heif[first_entry..first_entry + 2].copy_from_slice(&2u16.to_be_bytes());
        if let Some((out, _)) = strip_heif(&heif) {
            assert!(!contains(&out, b"GPS 51.5 N"), "a repeated item id kept the location");
        }
    }

    fn contains(haystack: &[u8], needle: &[u8]) -> bool {
        haystack.windows(needle.len()).any(|w| w == needle)
    }

    fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack.windows(needle.len()).position(|w| w == needle)
    }
}
