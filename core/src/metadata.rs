//! JPEG marker parsing, for the metadata squint must preserve or deliberately drop.
//!
//! squint re-encodes from decoded pixels, so every marker in the source is dropped
//! unless it is carried across on purpose. That strips GPS, camera identity, and
//! timestamps by construction, which is the behaviour we want. Two things must
//! survive it: the colour profile, and the orientation.

/// Segments of a JPEG file, as `(marker_byte, payload)`, up to the end of image.
///
/// A JPEG is `FFD8` followed by segments of `FF <marker> <len:2> <payload>`.
/// Scan data follows `FFDA` and is not a segment, so it is skipped the way
/// `strip_jpeg` skips it. A progressive file has several scans and may carry
/// APPn segments before any of them, so the orientation and the profile are
/// looked for everywhere `strip_jpeg` looks.
fn segments(jpeg: &[u8]) -> Vec<(u8, &[u8])> {
    let mut out = Vec::new();
    if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return out;
    }
    let mut i = 2;
    while i + 4 <= jpeg.len() {
        if jpeg[i] != 0xFF {
            break;
        }
        let marker = jpeg[i + 1];
        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            i += 2; // standalone, no length
            continue;
        }
        if marker == 0xD9 {
            break; // end of image
        }
        if marker == 0xDA {
            match scan_end(jpeg, i) {
                Some(next) => {
                    i = next;
                    continue;
                }
                None => break,
            }
        }
        let len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
        if len < 2 || i + 2 + len > jpeg.len() {
            break;
        }
        out.push((marker, &jpeg[i + 4..i + 2 + len]));
        i += 2 + len;
    }
    out
}

/// Where the scan whose `FFDA` header starts at `i` ends: the index of the
/// marker after its entropy-coded data. `None` when the header runs past the
/// end of the file or no marker follows the data.
///
/// Inside entropy-coded data a literal FF is stored as FF00, restart markers
/// FFD0 through FFD7 and the arithmetic coder's TEM, FF01, may appear, and any
/// marker may be preceded by FF fill bytes. Everything else is a marker that
/// ends the scan.
fn scan_end(jpeg: &[u8], i: usize) -> Option<usize> {
    if i + 4 > jpeg.len() {
        return None;
    }
    let len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
    if len < 2 || i + 2 + len > jpeg.len() {
        return None;
    }
    let mut j = i + 2 + len;
    while j + 1 < jpeg.len() {
        let next = jpeg[j + 1];
        let in_scan = matches!(next, 0x00 | 0x01 | 0xFF | 0xD0..=0xD7);
        if jpeg[j] == 0xFF && !in_scan {
            return Some(j);
        }
        j += 1;
    }
    None
}

const ICC_TAG: &[u8] = b"ICC_PROFILE\0";

/// One APP2 chunk of an ICC profile, as `(sequence, count, data)`, or `None`
/// for a segment that is not one.
fn icc_chunk(marker: u8, payload: &[u8]) -> Option<(u8, u8, &[u8])> {
    if marker != 0xE2 || payload.len() < ICC_TAG.len() + 2 || !payload.starts_with(ICC_TAG) {
        return None;
    }
    Some((payload[ICC_TAG.len()], payload[ICC_TAG.len() + 1], &payload[ICC_TAG.len() + 2..]))
}

/// Reassemble an ICC profile from its APP2 chunks.
///
/// ICC profiles larger than a segment are split across numbered APP2 markers,
/// each carrying the tag `ICC_PROFILE\0` then a 1-based sequence number and a
/// total count. Chunks must be concatenated in sequence order, not file order.
///
/// `None` unless the chunks are exactly 1 to N of the N each one declares and
/// join into one profile: the `acsp` signature, a declared size equal to the
/// bytes present or short of them by at most three zero bytes of padding, and
/// a tag table that fits inside the declared size. Anything else is not
/// a profile, and an APP2 segment that only opens with the tag is a place to
/// carry other data through a Strip.
pub fn extract_icc(jpeg: &[u8]) -> Option<Vec<u8>> {
    let mut chunks: Vec<(u8, u8, &[u8])> =
        segments(jpeg).into_iter().filter_map(|(marker, payload)| icc_chunk(marker, payload)).collect();
    let count = chunks.first()?.1;
    if count == 0 || chunks.len() != count as usize || chunks.iter().any(|c| c.1 != count) {
        return None;
    }
    chunks.sort_by_key(|(seq, _, _)| *seq);
    if chunks.iter().zip(1u8..).any(|(c, expected)| c.0 != expected) {
        return None;
    }
    let mut icc = Vec::new();
    for (_, _, data) in chunks {
        icc.extend_from_slice(data);
    }
    is_icc_profile(&icc).then_some(icc)
}

/// Whether `data` is one whole ICC profile: the header checks the GIF reader
/// makes, and a tag count whose table fits inside the declared size.
fn is_icc_profile(data: &[u8]) -> bool {
    let Some(size) = crate::gif::icc_profile_size(data) else {
        return false;
    };
    if size < 132 {
        return false;
    }
    let tags = u32::from_be_bytes([data[128], data[129], data[130], data[131]]) as usize;
    tags.checked_mul(12).and_then(|t| t.checked_add(132)).is_some_and(|end| end <= size)
}

/// Read the EXIF orientation tag from APP1. Returns 1 (normal) when absent.
pub fn extract_orientation(jpeg: &[u8]) -> u16 {
    const EXIF: &[u8] = b"Exif\0\0";
    for (marker, payload) in segments(jpeg) {
        if marker != 0xE1 || !payload.starts_with(EXIF) {
            continue;
        }
        if let Some(orientation) = orientation_in_tiff(&payload[EXIF.len()..]) {
            return orientation;
        }
    }
    1
}

/// Read the orientation tag out of a bare TIFF block.
///
/// A JPEG carries one inside an APP1 segment behind an `Exif\0\0` marker; a
/// WebP carries the same block in an `EXIF` chunk, usually with no marker at
/// all. The block itself is identical either way, so the walk lives here and
/// each format hands over the bytes it found.
///
/// `None` distinguishes "this is not a TIFF block, or it has no orientation"
/// from an orientation of 1, which is a picture that is already upright.
///
/// An orientation is read only as Image I/O reads one: typed SHORT, as EXIF
/// defines it, and from 1 to 8. A field of any other type or value is no
/// orientation at all. Measured on macOS 27.2: Image I/O draws a JPEG whose
/// orientation is a LONG 6, in either byte order, unturned and reports no
/// orientation, so turning it here would turn a picture its viewers show
/// upright, and writing the value back would write a tag no reader accepts.
pub(crate) fn orientation_in_tiff(tiff: &[u8]) -> Option<u16> {
    // Some writers put the JPEG marker on the WebP chunk too. Skipping it here
    // costs nothing and saves the caller from having to know.
    const EXIF: &[u8] = b"Exif\0\0";
    let tiff = tiff.strip_prefix(EXIF).unwrap_or(tiff);
    if tiff.len() < 8 {
        return None;
    }
    let big = match &tiff[0..2] {
        b"MM" => true,
        b"II" => false,
        _ => return None,
    };
    let u16at = |b: &[u8], o: usize| -> u16 {
        let (x, y) = (b[o], b[o + 1]);
        if big { u16::from_be_bytes([x, y]) } else { u16::from_le_bytes([x, y]) }
    };
    let u32at = |b: &[u8], o: usize| -> u32 {
        let s = [b[o], b[o + 1], b[o + 2], b[o + 3]];
        if big { u32::from_be_bytes(s) } else { u32::from_le_bytes(s) }
    };

    let ifd = u32at(tiff, 4) as usize;
    if ifd + 2 > tiff.len() {
        return None;
    }
    let count = u16at(tiff, ifd) as usize;
    for e in 0..count {
        let off = ifd + 2 + e * 12;
        if off + 12 > tiff.len() {
            break;
        }
        if u16at(tiff, off) == 0x0112 {
            // A SHORT sits in the first two bytes of the four byte value field.
            const SHORT: u16 = 3;
            let value = (u16at(tiff, off + 2) == SHORT).then(|| u16at(tiff, off + 8));
            return value.filter(|v| (1..=8).contains(v));
        }
    }
    None
}


/// Build an APP1 payload carrying nothing but the EXIF orientation.
///
/// Strip copies the pixels through untouched, which means the tag saying which
/// way up they go has to survive with them. Left out, a portrait photograph
/// comes back on its side: the pixels are identical and the picture is wrong.
/// The re-encoding modes have no such problem, because they turn the pixels
/// themselves and then need no tag.
///
/// Everything else EXIF carries is left behind. Which way up a picture goes
/// identifies nobody.
pub fn orientation_segment(orientation: u16) -> Vec<u8> {
    let mut p = Vec::with_capacity(32);
    p.extend_from_slice(b"Exif\0\0");
    p.extend_from_slice(&orientation_tiff(orientation));
    p
}

/// The TIFF block inside `orientation_segment`, with no `Exif\0\0` marker in
/// front: the form a WebP `EXIF` chunk and a PNG `eXIf` chunk hold it in.
pub(crate) fn orientation_tiff(orientation: u16) -> Vec<u8> {
    let mut p = Vec::with_capacity(26);
    p.extend_from_slice(b"MM\x00\x2a\x00\x00\x00\x08"); // big endian, first entry at 8
    p.extend_from_slice(&1u16.to_be_bytes()); // one field
    p.extend_from_slice(&0x0112u16.to_be_bytes()); // orientation
    p.extend_from_slice(&3u16.to_be_bytes()); // SHORT
    p.extend_from_slice(&1u32.to_be_bytes());
    // A SHORT sits in the first two bytes of the four byte value field.
    p.extend_from_slice(&orientation.to_be_bytes());
    p.extend_from_slice(&[0, 0]);
    p.extend_from_slice(&0u32.to_be_bytes()); // no further block
    p
}

/// Remove every metadata container from a JPEG without touching the pixels.
///
/// The entropy-coded scan is copied byte for byte, so the result is
/// pixel-identical to the input. This is the difference between shrinking a file
/// and sanitising one: a photograph being delivered as finished work should lose
/// its location data without being re-encoded.
///
/// Every `APPn` segment is dropped except the ICC colour profile and Adobe's
/// colour-transform flag (APP14). That covers
/// EXIF and its embedded thumbnail (APP1), XMP (APP1), IPTC (APP13), Multi
/// Picture Format and HDR gain maps (APP2), Apple's rotation block (APP10), and
/// C2PA content credentials (APP11), without needing to recognise any of them:
/// anything not deliberately kept is removed.
///
/// Refuses rather than returning what it managed to copy. A segment length that
/// is wrong by one byte desynchronises the walk, and returning the bytes
/// gathered up to that point produces a headers-only file that is smaller than
/// the original and therefore passes every check downstream — which the caller
/// then writes over the photograph. Apple's decoder resynchronises where this
/// one cannot, so the files that trigger it are files the user can still open.
pub fn strip_jpeg(jpeg: &[u8]) -> Option<Vec<u8>> {
    if jpeg.len() < 4 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return None;
    }
    // The profile's chunks are kept only when together they are one profile;
    // otherwise every one of them goes.
    let profile_is_whole = extract_icc(jpeg).is_some();
    let mut out = Vec::with_capacity(jpeg.len());
    out.extend_from_slice(&jpeg[0..2]); // SOI

    let mut i = 2;
    while i + 2 <= jpeg.len() {
        if jpeg[i] != 0xFF {
            return None; // the walk has lost the marker boundary
        }
        let marker = jpeg[i + 1];

        if marker == 0xD8 || (0xD0..=0xD7).contains(&marker) || marker == 0x01 {
            out.extend_from_slice(&jpeg[i..i + 2]);
            i += 2;
            continue;
        }
        if marker == 0xDA {
            // Start of scan: copy the scan header, then the entropy-coded data up
            // to the next real marker, and hand that marker back to this walk. A
            // progressive file has several scans, and APPn or comment segments may
            // sit before any of them, so they are filtered here like the ones
            // before the first scan. The walk still stops at the end of image
            // rather than the end of file: Apple writes the Multi Picture Format
            // secondary image and its XMP past EOI.
            //
            // No marker after the scan means the pixels cannot be shown to have
            // survived, so the original is left as it is.
            let j = scan_end(jpeg, i)?;
            out.extend_from_slice(&jpeg[i..j]);
            i = j;
            continue;
        }
        if marker == 0xD9 {
            out.extend_from_slice(&jpeg[i..i + 2]);
            return Some(out);
        }

        if i + 4 > jpeg.len() {
            return None;
        }
        let len = u16::from_be_bytes([jpeg[i + 2], jpeg[i + 3]]) as usize;
        if len < 2 || i + 2 + len > jpeg.len() {
            return None; // a segment claiming to end past the end of the file
        }
        let payload = &jpeg[i + 4..i + 2 + len];
        let is_app = (0xE0..=0xEF).contains(&marker);
        let is_comment = marker == 0xFE;
        // The profile lives in APP2 and is read from APP2, so it is kept only
        // there. Without the marker test, any segment at all that opened with
        // the tag would survive a strip.
        let is_profile = profile_is_whole && icc_chunk(marker, payload).is_some();
        // Adobe's APP14 says whether a four-component scan is CMYK or YCCK and
        // whether it is inverted: a version and flags, nothing identifying.
        // Without it a CMYK JPEG decodes as a colour negative. The segment is
        // exactly twelve bytes, "Adobe" and seven of version and flags, so one
        // of any other length is not it.
        let is_adobe_transform =
            marker == 0xEE && payload.len() == 12 && payload.starts_with(b"Adobe");
        let keep = (!is_app && !is_comment) || is_profile || is_adobe_transform;

        if keep {
            out.extend_from_slice(&jpeg[i..i + 2 + len]);
        }
        i += 2 + len;
    }
    // Ran out of file without reaching the scan or the end marker.
    None
}
