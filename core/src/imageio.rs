//! Decoding through the system's Image I/O, for the formats no crate reads.
//!
//! A HEIC is HEVC inside, and the only HEVC decoder on a Mac is the one macOS
//! ships. It is reached here through hand-written bindings to the dozen C
//! functions needed rather than through a bindings crate, so the dependency
//! set stays at what `Cargo.lock` already carries.
//!
//! The pixels come back in the picture's own colour space, not converted to
//! sRGB. The engine embeds the source profile in the JPEG it writes, so the
//! numbers must still mean what that profile says they mean; an iPhone shoots
//! Display P3, and converting to sRGB would clip its colours before the
//! profile could describe them.
//!
//! What is not caught here: a HEIF whose range lives in a PQ or HLG transfer
//! function rather than a gain map. An iPhone writes gain maps, so the gain
//! map is what is asked about; a single-image PQ file would be flattened to
//! 8 bits by the draw and reported as having had no range to lose.

use std::ffi::{c_void, CStr};
use std::ptr;

use crate::Error;

pub struct Decoded {
    /// width*height*3, in the colour space `icc` describes, or sRGB when `icc` is None.
    pub rgb: Vec<u8>,
    pub width: usize,
    pub height: usize,
    /// ICC profile of the source colour space, when the system could produce one.
    pub icc: Option<Vec<u8>>,
    /// EXIF orientation 1..=8, 1 if absent.
    pub orientation: u16,
    /// Whether the container declares an HDR gain map for the primary image,
    /// asked of Image I/O directly rather than guessed from the bytes.
    pub has_gain_map: bool,
}

type CFTypeRef = *const c_void;
type CFDataRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFNumberRef = *const c_void;
type CGImageSourceRef = *const c_void;
type CGImageRef = *const c_void;
type CGColorSpaceRef = *const c_void;
type CGContextRef = *const c_void;
type CFMutableDataRef = *const c_void;
type CGImageDestinationRef = *const c_void;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

const K_CF_NUMBER_SINT64_TYPE: isize = 4;
/// `kCGImageStatusComplete`. Anything else means the container is truncated,
/// unreadable or still being parsed, and a draw from it would come out black
/// or half-filled with no error raised anywhere.
const K_CG_IMAGE_STATUS_COMPLETE: i32 = 0;
const K_CG_COLOR_SPACE_MODEL_RGB: i32 = 1;
const K_CG_IMAGE_ALPHA_NONE_SKIP_LAST: u32 = 5;
const K_CG_BITMAP_BYTE_ORDER_DEFAULT: u32 = 0;

const K_CF_NUMBER_DOUBLE_TYPE: isize = 13;
const K_CF_NUMBER_SINT32_TYPE: isize = 3;
/// `kCVPixelFormatType_OneComponent8`, the four characters `L008`: one byte a
/// pixel. Every gain map measured, from an iPhone JPEG or HEIC, is stored so.
const K_PIXEL_FORMAT_ONE_COMPONENT_8: i64 = 0x4C30_3038;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    static kCFTypeDictionaryKeyCallBacks: c_void;
    static kCFTypeDictionaryValueCallBacks: c_void;

    fn CFRelease(cf: CFTypeRef);
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFDataGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFDictionaryCreateMutableCopy(allocator: CFTypeRef, capacity: isize, theDict: CFDictionaryRef) -> CFDictionaryRef;
    fn CFDictionarySetValue(theDict: CFDictionaryRef, key: *const c_void, value: *const c_void);
    fn CFDataCreate(allocator: CFTypeRef, bytes: *const u8, length: isize) -> CFDataRef;
    fn CFDataCreateMutable(allocator: CFTypeRef, capacity: isize) -> CFMutableDataRef;
    fn CFDataGetLength(theData: CFDataRef) -> isize;
    fn CFDataGetBytePtr(theData: CFDataRef) -> *const u8;
    fn CFDictionaryGetValue(theDict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFDictionaryCreate(
        allocator: CFTypeRef,
        keys: *const *const c_void,
        values: *const *const c_void,
        numValues: isize,
        keyCallBacks: *const c_void,
        valueCallBacks: *const c_void,
    ) -> CFDictionaryRef;
    fn CFNumberGetValue(number: CFNumberRef, theType: isize, valuePtr: *mut c_void) -> bool;
    fn CFNumberCreate(allocator: CFTypeRef, theType: isize, valuePtr: *const c_void) -> CFNumberRef;
    fn CFStringCreateWithCString(
        allocator: CFTypeRef,
        cStr: *const std::ffi::c_char,
        encoding: u32,
    ) -> CFStringRef;
    fn CFStringGetCString(theString: CFStringRef, buffer: *mut i8, bufferSize: isize, encoding: u32) -> bool;
}

#[link(name = "CoreServices", kind = "framework")]
extern "C" {
    static kUTTagClassFilenameExtension: CFStringRef;

    fn UTTypeCreatePreferredIdentifierForTag(
        tagClass: CFStringRef,
        tag: CFStringRef,
        conformingToUTI: CFStringRef,
    ) -> CFStringRef;
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    static kCGColorSpaceSRGB: CFStringRef;

    fn CGColorSpaceGetModel(space: CGColorSpaceRef) -> i32;
    fn CGColorSpaceCreateWithName(name: CFStringRef) -> CGColorSpaceRef;
    fn CGColorSpaceCopyICCData(space: CGColorSpaceRef) -> CFDataRef;
    fn CGColorSpaceCreateWithICCData(data: CFDataRef) -> CGColorSpaceRef;
    fn CGBitmapContextCreateImage(context: CGContextRef) -> CGImageRef;
    fn CGImageGetWidth(image: CGImageRef) -> usize;
    fn CGImageGetHeight(image: CGImageRef) -> usize;
    fn CGImageGetColorSpace(image: CGImageRef) -> CGColorSpaceRef;
    fn CGBitmapContextCreate(
        data: *mut c_void,
        width: usize,
        height: usize,
        bitsPerComponent: usize,
        bytesPerRow: usize,
        space: CGColorSpaceRef,
        bitmapInfo: u32,
    ) -> CGContextRef;
    fn CGBitmapContextGetData(context: CGContextRef) -> *mut c_void;
    fn CGBitmapContextGetBytesPerRow(context: CGContextRef) -> usize;
    fn CGContextDrawImage(c: CGContextRef, rect: CGRect, image: CGImageRef);
}

#[link(name = "ImageIO", kind = "framework")]
extern "C" {
    static kCGImagePropertyPixelWidth: CFStringRef;
    static kCGImagePropertyPixelHeight: CFStringRef;
    static kCGImagePropertyOrientation: CFStringRef;
    static kCGImagePropertyMakerAppleDictionary: CFStringRef;
    static kCGImageAuxiliaryDataTypeHDRGainMap: CFStringRef;
    static kCGImageAuxiliaryDataTypeISOGainMap: CFStringRef;
    static kCGImageAuxiliaryDataInfoData: CFStringRef;
    static kCGImageAuxiliaryDataInfoDataDescription: CFStringRef;
    static kCGImageAuxiliaryDataInfoMetadata: CFStringRef;

    fn CGImageMetadataGetTypeID() -> usize;
    fn CGImageMetadataCreateXMPData(metadata: *const c_void, options: CFDictionaryRef) -> CFDataRef;
    fn CGImageMetadataCreateFromXMPData(data: CFDataRef) -> *const c_void;
    static kCGImageDestinationLossyCompressionQuality: CFStringRef;
    static kCGImageSourceTypeIdentifierHint: CFStringRef;

    fn CGImageDestinationCreateWithData(
        data: CFMutableDataRef,
        type_: CFStringRef,
        count: usize,
        options: CFDictionaryRef,
    ) -> CGImageDestinationRef;
    fn CGImageDestinationAddImage(
        idst: CGImageDestinationRef,
        image: CGImageRef,
        properties: CFDictionaryRef,
    );
    fn CGImageDestinationFinalize(idst: CGImageDestinationRef) -> bool;
    fn CGImageDestinationAddAuxiliaryDataInfo(
        idst: CGImageDestinationRef,
        auxiliary_image_data_type: CFStringRef,
        auxiliary_data_info_dictionary: CFDictionaryRef,
    );

    fn CGImageSourceCreateWithData(data: CFDataRef, options: CFDictionaryRef) -> CGImageSourceRef;
    fn CGImageSourceGetCount(isrc: CGImageSourceRef) -> usize;
    fn CGImageSourceGetType(isrc: CGImageSourceRef) -> CFStringRef;
    fn CGImageSourceGetPrimaryImageIndex(isrc: CGImageSourceRef) -> usize;
    fn CGImageSourceGetStatus(isrc: CGImageSourceRef) -> i32;
    fn CGImageSourceGetStatusAtIndex(isrc: CGImageSourceRef, index: usize) -> i32;
    fn CGImageSourceCopyAuxiliaryDataInfoAtIndex(
        isrc: CGImageSourceRef,
        index: usize,
        auxiliary_image_data_type: CFStringRef,
    ) -> CFDictionaryRef;
    fn CGImageSourceCopyPropertiesAtIndex(
        isrc: CGImageSourceRef,
        index: usize,
        options: CFDictionaryRef,
    ) -> CFDictionaryRef;
    fn CGImageSourceCreateImageAtIndex(
        isrc: CGImageSourceRef,
        index: usize,
        options: CFDictionaryRef,
    ) -> CGImageRef;
}

/// A Core Foundation object this module owns one retain count on.
///
/// Every `Cf` here is built by `wrap` straight from the result of a Create- or
/// Copy-rule function, never from a Get-rule one, so releasing it once on drop
/// balances the count it arrived with.
struct Cf<T>(*const T);

impl<T> Cf<T> {
    fn wrap(ptr: *const T) -> Option<Self> {
        if ptr.is_null() {
            None
        } else {
            Some(Self(ptr))
        }
    }

    fn as_ptr(&self) -> *const T {
        self.0
    }
}

impl<T> Drop for Cf<T> {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: the pointer is a live object this `Cf` owns one count
            // on (see the type), and this is the only place that count is
            // given back.
            unsafe { CFRelease(self.0 as CFTypeRef) };
        }
    }
}

/// A CFData holding a copy of `bytes`.
fn data_from(bytes: &[u8]) -> Option<Cf<c_void>> {
    // SAFETY: the pointer and length come from one live slice, whose length
    // never exceeds `isize::MAX`; CFDataCreate copies the bytes, so nothing
    // borrows `bytes` once it returns.
    Cf::wrap(unsafe { CFDataCreate(ptr::null(), bytes.as_ptr(), bytes.len() as isize) })
}

/// The text of a CFString, when it is UTF-8 and short.
///
/// # Safety
/// `s` must be null or a live CFString.
unsafe fn rust_string(s: CFStringRef) -> Option<String> {
    if s.is_null() {
        return None;
    }
    let mut buffer = [0u8; 256];
    // SAFETY: `s` is a live CFString (the caller's contract, and checked
    // non-null above), and the buffer's length goes with its pointer, so the
    // call writes only inside it.
    if !unsafe { CFStringGetCString(s, buffer.as_mut_ptr().cast(), buffer.len() as isize, K_CF_STRING_ENCODING_UTF8) } {
        return None;
    }
    CStr::from_bytes_until_nul(&buffer).ok()?.to_str().ok().map(str::to_owned)
}

/// The type identifier macOS gives a file name extension, such as
/// `com.nikon.raw-image` for `nef`. None for an extension it does not know,
/// for which it makes up a `dyn.` identifier.
pub fn type_for_extension(extension: &str) -> Option<String> {
    let tag = cf_string(&std::ffi::CString::new(extension).ok()?)?;
    // SAFETY: a framework constant, initialized before any code here runs and
    // never written.
    let class = unsafe { kUTTagClassFilenameExtension };
    // SAFETY: `class` and `tag` are live CFStrings and a null conforming type
    // is allowed; the identifier comes back under the Create rule.
    let id = Cf::wrap(unsafe { UTTypeCreatePreferredIdentifierForTag(class, tag.as_ptr(), ptr::null()) })?;
    // SAFETY: `id` is a live CFString.
    unsafe { rust_string(id.as_ptr()) }.filter(|id| !id.starts_with("dyn."))
}

/// Whether macOS reads these bytes as the camera raw `type_hint` names and
/// develops a picture from them. Told nothing, it takes many raws for plain
/// TIFFs and opens only their small preview, which says nothing about whether
/// the raw itself still develops; told the type, it opens a raw it recognises
/// as that raw, and one it no longer recognises as a TIFF.
pub fn opens_as_raw(bytes: &[u8], type_hint: &str) -> bool {
    let Some(hint) = std::ffi::CString::new(type_hint).ok().and_then(|h| cf_string(&h)) else {
        return false;
    };
    let Some(data) = data_from(bytes) else {
        return false;
    };
    // SAFETY: a framework constant, initialized before any code here runs and
    // never written.
    let key = unsafe { kCGImageSourceTypeIdentifierHint };
    // SAFETY: `key` and `hint` are live CFStrings.
    let Some(options) = (unsafe { dictionary(&[key], &[hint.as_ptr()]) }) else {
        return false;
    };
    // SAFETY: `data` is a live CFData and `options` a live CFDictionary; the
    // source retains what it needs of both.
    let Some(src) = Cf::wrap(unsafe { CGImageSourceCreateWithData(data.as_ptr() as CFDataRef, options.as_ptr() as CFDictionaryRef) })
    else {
        return false;
    };
    // SAFETY: `src` is a live image source.
    let kind = unsafe { CGImageSourceGetType(src.as_ptr() as CGImageSourceRef) };
    // SAFETY: `kind` is null or a CFString owned by `src` (Get rule, so not
    // released), and `src` outlives this read.
    match unsafe { rust_string(kind) } {
        Some(kind) if kind != "public.tiff" => {}
        _ => return false,
    }
    let primary = primary_index(&src);
    // SAFETY: `src` is a live image source, a null options dictionary is
    // allowed, and an index past the end returns null.
    let Some(image) = Cf::wrap(unsafe { CGImageSourceCreateImageAtIndex(src.as_ptr() as CGImageSourceRef, primary, ptr::null()) })
    else {
        return false;
    };
    // SAFETY: `image` is a live CGImage.
    (unsafe { CGImageGetWidth(image.as_ptr() as CGImageRef) }) > 0
}

/// The bytes a CFData holds, copied out.
fn data_bytes(data: &Cf<c_void>) -> Vec<u8> {
    // SAFETY: `data` is a live CFData.
    let len = unsafe { CFDataGetLength(data.as_ptr() as CFDataRef) } as usize;
    // SAFETY: as above.
    let bytes = unsafe { CFDataGetBytePtr(data.as_ptr() as CFDataRef) };
    if len == 0 || bytes.is_null() {
        return Vec::new();
    }
    // SAFETY: CFDataGetBytePtr points at the `len` bytes `data` owns, and
    // `data` is borrowed, so it outlives the copy made here.
    unsafe { std::slice::from_raw_parts(bytes, len) }.to_vec()
}

/// A CFString of a NUL-terminated UTF-8 string.
fn cf_string(s: &CStr) -> Option<Cf<c_void>> {
    // SAFETY: `s` is NUL-terminated by its type; CFStringCreateWithCString
    // copies it.
    Cf::wrap(unsafe { CFStringCreateWithCString(ptr::null(), s.as_ptr(), K_CF_STRING_ENCODING_UTF8) })
}

/// A CFDictionary of the given pairs, retaining each key and value.
///
/// # Safety
/// Every pointer in `keys` and `values` must be a live Core Foundation object.
unsafe fn dictionary(keys: &[*const c_void], values: &[*const c_void]) -> Option<Cf<c_void>> {
    assert_eq!(keys.len(), values.len());
    // SAFETY: both arrays hold `keys.len()` live CF objects (the caller's
    // contract, and the lengths are asserted equal above); the
    // CFType callbacks retain each one, so the dictionary does not borrow
    // the arrays or the objects past this call. Taking the address of the
    // callback constants reads nothing.
    Cf::wrap(unsafe {
        CFDictionaryCreate(
            ptr::null(),
            keys.as_ptr(),
            values.as_ptr(),
            keys.len() as isize,
            &raw const kCFTypeDictionaryKeyCallBacks,
            &raw const kCFTypeDictionaryValueCallBacks,
        )
    })
}

/// The sRGB colour space.
fn srgb() -> Option<Cf<c_void>> {
    // SAFETY: a framework constant, initialized before any code here runs and
    // never written.
    let name = unsafe { kCGColorSpaceSRGB };
    // SAFETY: `name` is a live CFString.
    Cf::wrap(unsafe { CGColorSpaceCreateWithName(name) })
}

/// The two auxiliary data types a gain map is stored under, the ISO 21496-1
/// one first.
fn gain_map_kinds() -> [CFStringRef; 2] {
    // SAFETY: framework constants, initialized before any code here runs and
    // never written.
    let iso = unsafe { kCGImageAuxiliaryDataTypeISOGainMap };
    // SAFETY: as above.
    let apple = unsafe { kCGImageAuxiliaryDataTypeHDRGainMap };
    [iso, apple]
}

/// The gain map description an image source holds at `index` under `kind`.
///
/// # Safety
/// `kind` must be a live CFString.
unsafe fn auxiliary_data(src: &Cf<c_void>, index: usize, kind: CFStringRef) -> Option<Cf<c_void>> {
    // SAFETY: `src` is a live image source and `kind` a live CFString (the
    // caller's contract); an index past the end returns null rather than
    // reading out of bounds.
    Cf::wrap(unsafe { CGImageSourceCopyAuxiliaryDataInfoAtIndex(src.as_ptr() as CGImageSourceRef, index, kind) })
}

/// An image source over `data`.
fn image_source(data: &Cf<c_void>) -> Option<Cf<c_void>> {
    // SAFETY: `data` is a live CFData, which the source retains; a null
    // options dictionary is allowed.
    Cf::wrap(unsafe { CGImageSourceCreateWithData(data.as_ptr() as CFDataRef, ptr::null()) })
}

/// The index of the image the container names as its picture.
fn primary_index(src: &Cf<c_void>) -> usize {
    // SAFETY: `src` is a live image source.
    unsafe { CGImageSourceGetPrimaryImageIndex(src.as_ptr() as CGImageSourceRef) }
}

/// The properties dictionary of the image at `index`.
fn properties(src: &Cf<c_void>, index: usize) -> Option<Cf<c_void>> {
    // SAFETY: `src` is a live image source, a null options dictionary is
    // allowed, and an index past the end returns null.
    Cf::wrap(unsafe { CGImageSourceCopyPropertiesAtIndex(src.as_ptr() as CGImageSourceRef, index, ptr::null()) })
}

/// The value under `key`, borrowed from `dict`: valid only while `dict` is.
///
/// # Safety
/// `dict` must be a live CFDictionary and `key` a live CFString.
unsafe fn lookup(dict: CFDictionaryRef, key: CFStringRef) -> *const c_void {
    // SAFETY: the caller's contract; a missing key returns null.
    unsafe { CFDictionaryGetValue(dict, key) }
}

pub fn decode(bytes: &[u8], max_pixels: usize) -> Result<Decoded, Error> {
    let cf_data = data_from(bytes).ok_or_else(|| Error::Decode("Image I/O could not create data buffer".into()))?;

    let src = image_source(&cf_data).ok_or_else(|| Error::Decode("Image I/O could not open this file".into()))?;

    // `CGContextDrawImage` returns nothing. A stream that dies part way
    // through decoding leaves the context zero-filled and the draw reports
    // success, so the container's own status is the only place a
    // truncated file can be caught before it becomes a black photograph.
    // SAFETY: `src` is a live image source.
    if unsafe { CGImageSourceGetStatus(src.as_ptr() as CGImageSourceRef) } != K_CG_IMAGE_STATUS_COMPLETE {
        return Err(Error::Decode("Image I/O could not read this file to the end".into()));
    }
    // SAFETY: as above.
    let count = unsafe { CGImageSourceGetCount(src.as_ptr() as CGImageSourceRef) };
    if count < 1 {
        return Err(Error::Decode("Image I/O found no images in file".into()));
    }
    // A HEIF holds several items: the picture, its thumbnail, a gain map, a
    // depth map. Which one is the picture is declared by the container, and
    // it is not always the first.
    let primary = primary_index(&src);
    // SAFETY: `src` is a live image source; an index past the end reports a
    // failure status rather than reading out of bounds.
    if unsafe { CGImageSourceGetStatusAtIndex(src.as_ptr() as CGImageSourceRef, primary) } != K_CG_IMAGE_STATUS_COMPLETE {
        return Err(Error::Decode("Image I/O could not read the picture to the end".into()));
    }

    // The declared size is read from the header before the picture is
    // created, so a file lying about its size costs a dictionary lookup
    // rather than an allocation. A file that declares no size at all is
    // refused for the same reason: the check cannot be made, so the
    // allocation must not be either.
    let props = properties(&src, primary)
        .ok_or_else(|| Error::Decode("Image I/O reported no properties for this file".into()))?;
    let dict = props.as_ptr() as CFDictionaryRef;
    let number = |key: CFStringRef| -> Option<i64> {
        // SAFETY: `dict` is borrowed from `props`, which outlives this
        // closure, and every key passed is a framework constant.
        let num = unsafe { lookup(dict, key) };
        if num.is_null() {
            return None;
        }
        let mut value: i64 = 0;
        // SAFETY: `num` is a live value borrowed from `props`, which outlives
        // this closure. Image I/O stores the size and orientation properties
        // as CFNumbers, and `value` is an i64, the size SInt64 writes.
        unsafe { CFNumberGetValue(num as CFNumberRef, K_CF_NUMBER_SINT64_TYPE, (&raw mut value).cast::<c_void>()) }
            .then_some(value)
    };
    // SAFETY: framework constants, initialized before any code here runs and
    // never written.
    let width_key = unsafe { kCGImagePropertyPixelWidth };
    // SAFETY: as above.
    let height_key = unsafe { kCGImagePropertyPixelHeight };
    // SAFETY: as above.
    let orientation_key = unsafe { kCGImagePropertyOrientation };
    let (dw, dh) = match (number(width_key), number(height_key)) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w as usize, h as usize),
        _ => return Err(Error::Decode("Image I/O reported no dimensions for this file".into())),
    };
    if dw.saturating_mul(dh) > max_pixels {
        return Err(Error::TooLarge { width: dw, height: dh });
    }
    let orientation = number(orientation_key).unwrap_or(1);

    // Asked of the container rather than guessed from its bytes. Apple's
    // map and the ISO 21496-1 map are separate auxiliary types; a
    // photograph carries one or the other.
    // SAFETY: each kind is a framework constant.
    let has_gain_map = gain_map_kinds().into_iter().any(|kind| unsafe { auxiliary_data(&src, primary, kind) }.is_some());

    // SAFETY: `src` is a live image source, a null options dictionary is
    // allowed, and an index past the end returns null.
    let image = Cf::wrap(unsafe {
        CGImageSourceCreateImageAtIndex(src.as_ptr() as CGImageSourceRef, primary, ptr::null())
    })
    .ok_or_else(|| Error::Decode("Image I/O could not decode the picture".into()))?;

    // SAFETY: `image` is a live CGImage.
    let w = unsafe { CGImageGetWidth(image.as_ptr() as CGImageRef) };
    // SAFETY: as above.
    let h = unsafe { CGImageGetHeight(image.as_ptr() as CGImageRef) };
    if w == 0 || h == 0 {
        return Err(Error::Decode("Image I/O decoded a picture with no pixels".into()));
    }
    if w.saturating_mul(h) > max_pixels {
        return Err(Error::TooLarge { width: w, height: h });
    }

    // The pixels are kept in the picture's own space only when its profile
    // can travel with them. A wide-gamut picture written without its
    // profile is read as sRGB and comes out dull, so when the system has
    // no profile to give, the picture is converted to sRGB here and left
    // untagged, which is the one untagged interpretation every reader
    // agrees on. `cs` is owned by `image` (Get rule) and is not released.
    // SAFETY: `image` is a live CGImage.
    let cs = unsafe { CGImageGetColorSpace(image.as_ptr() as CGImageRef) };
    // SAFETY: `cs` is checked non-null first and is kept alive by `image`.
    let icc = if !cs.is_null() && unsafe { CGColorSpaceGetModel(cs) } == K_CG_COLOR_SPACE_MODEL_RGB {
        // SAFETY: `cs` is a live colour space, kept alive by `image`.
        Cf::wrap(unsafe { CGColorSpaceCopyICCData(cs) })
            .map(|d| data_bytes(&d))
            .filter(|profile| !profile.is_empty())
    } else {
        None
    };
    let srgb_space;
    let ctx_cs = if icc.is_some() {
        cs
    } else {
        srgb_space = srgb().ok_or_else(|| Error::Decode("could not create the sRGB colour space".into()))?;
        srgb_space.as_ptr() as CGColorSpaceRef
    };

    let total_bytes = w.checked_mul(h)
        .and_then(|px| px.checked_mul(4))
        .ok_or(Error::TooLarge { width: w, height: h })?;

    let bytes_per_row = w.checked_mul(4)
        .ok_or(Error::TooLarge { width: w, height: h })?;

    // SAFETY: with a null data pointer Quartz allocates and owns the buffer
    // itself; `ctx_cs` is a live colour space (kept alive by `image` or
    // `srgb_space`, both of which outlive `ctx`).
    let ctx = Cf::wrap(unsafe {
        CGBitmapContextCreate(
            ptr::null_mut(),
            w,
            h,
            8,
            bytes_per_row,
            ctx_cs,
            K_CG_IMAGE_ALPHA_NONE_SKIP_LAST | K_CG_BITMAP_BYTE_ORDER_DEFAULT,
        )
    })
    .ok_or_else(|| Error::Decode("Could not create bitmap context".into()))?;

    // SAFETY: `ctx` and `image` are live; the draw writes only into the
    // context's own buffer.
    unsafe {
        CGContextDrawImage(
            ctx.as_ptr() as CGContextRef,
            CGRect {
                origin: CGPoint { x: 0.0, y: 0.0 },
                size: CGSize { width: w as f64, height: h as f64 },
            },
            image.as_ptr() as CGImageRef,
        )
    };

    // SAFETY: `ctx` is a live bitmap context.
    let data_ptr = unsafe { CGBitmapContextGetData(ctx.as_ptr() as CGContextRef) } as *const u8;
    if data_ptr.is_null() {
        return Err(Error::Decode("Bitmap context data is null".into()));
    }

    // The stride asked for is a request. With no buffer supplied, Quartz
    // allocates its own and may pad each row to an alignment it prefers,
    // so the rows are walked at the stride it reports rather than the one
    // that was requested. Reading at the requested stride stays inside the
    // buffer and shears the picture diagonally, with nothing to say so.
    // SAFETY: `ctx` is a live bitmap context.
    let stride = unsafe { CGBitmapContextGetBytesPerRow(ctx.as_ptr() as CGContextRef) };
    if stride < bytes_per_row {
        return Err(Error::Decode("bitmap context rows are narrower than the picture".into()));
    }
    // SAFETY: the buffer Quartz allocated for `ctx` holds `h` rows of the
    // `stride` bytes it reports, and the draw above initialized it. `ctx`
    // owns it and outlives `raw_slice`. If `stride * h` overflowed no such
    // buffer could exist, and `total_bytes` is no larger than it.
    let raw_slice = unsafe { std::slice::from_raw_parts(data_ptr, stride.checked_mul(h).unwrap_or(total_bytes)) };
    let mut rgb = Vec::with_capacity(total_bytes / 4 * 3);
    for row in raw_slice.chunks_exact(stride) {
        for px in row[..bytes_per_row].as_chunks::<4>().0 {
            rgb.extend_from_slice(&px[..3]);
        }
    }

    let orient_u16 = if (1..=8).contains(&orientation) {
        orientation as u16
    } else {
        1
    };

    Ok(Decoded {
        rgb,
        width: w,
        height: h,
        icc,
        orientation: orient_u16,
        has_gain_map,
    })
}

/// Encode as AVIF through the system, carrying the colour profile across.
///
/// The encoder is the system's for one reason: no pure-Rust AVIF encoder can
/// embed an ICC profile. `ravif` has no colour handling at all, and the
/// container writer beneath it, `avif-serialize`, writes only an `nclx` colour
/// box — its `ColrBox` hardcodes the four bytes. Measured against a Display P3
/// photograph, `ravif` produced roughly 30% smaller files than JPEG at the same
/// perceptual score and every one of them was untagged, which is the failure
/// this project exists to avoid: read as sRGB, a wide-gamut picture comes out
/// flat. Image I/O writes a `colr` box of type `prof` with the profile inside.
///
/// The cost is that AVIF is written only on macOS, which is the same bargain
/// already struck for reading HEIC.
pub fn encode_avif(image: &crate::Image, quality: f32, icc: Option<&[u8]>) -> Result<Vec<u8>, Error> {
    encode_system(image, quality, icc, c"public.avif", "AVIF", None, None)
}

/// A source's gain map made ready to be written into an AVIF of the picture,
/// or the reason it cannot be.
///
/// `orientation` is the turn the source's pixels were given to stand upright
/// and `width` and `height` the upright picture's size. The map is turned the
/// same way, and it must then lie over the picture: no larger than it and of
/// its shape. The ISO 21496-1 map is tried first and Apple's own kind second,
/// so a source whose first map cannot be carried still keeps its range when
/// the other can.
pub fn gain_map_for_avif(source: &[u8], orientation: u16, width: usize, height: usize) -> Result<GainMap, Error> {
    read_gain_map(source, orientation, Some((width, height)))
}

/// Encode as AVIF through the system, carrying a gain map made ready by
/// `gain_map_for_avif`.
///
/// The map is the source's as the system read it, as on the JPEG path, with
/// one difference. There the picture keeps the source's layout and says how to
/// turn it in a tag. An AVIF is turned by a property of its container, which
/// Image I/O does not write: given the tag it stores it as EXIF, which a
/// reader of an AVIF ignores, and a portrait photograph measured this way
/// opened on its side. So `image` is upright, no tag is written, and the map
/// was turned to match.
///
/// Attaching a map reports nothing, so the result is read back: an AVIF the
/// system wrote without the map, or with one of another size, is an error
/// here and not a file that claims a range it does not have.
pub fn encode_avif_with_gain_map(
    image: &crate::Image,
    quality: f32,
    icc: Option<&[u8]>,
    map: &GainMap,
) -> Result<Vec<u8>, Error> {
    let encoded = encode_system(image, quality, icc, c"public.avif", "AVIF", None, Some(map))?;
    let written = || -> Option<(usize, usize)> {
        let data = data_from(&encoded)?;
        let src = image_source(&data)?;
        // SAFETY: `map.kind` is a framework constant.
        let info = unsafe { auxiliary_data(&src, primary_index(&src), map.kind) }?;
        let layout = layout_of(&info)?;
        Some((layout.width, layout.height))
    };
    if written() != Some(map.size) {
        return Err(Error::Encode("the system wrote the AVIF without its gain map".into()));
    }
    Ok(encoded)
}

/// Encode a JPEG through the system encoder, without a gain map.
pub fn encode_jpeg(image: &crate::Image, quality: f32, icc: Option<&[u8]>) -> Result<Vec<u8>, Error> {
    encode_system(image, quality, icc, c"public.jpeg", "JPEG", None, None)
}

/// Encode a JPEG through the system encoder, carrying the source's gain map.
///
/// Only the system encoder is used here. Measured on an iPhone photograph,
/// macOS refuses to decode a file whose primary came from any libjpeg-family
/// encoder once a gain map is attached (`CMPhotoJFIFUtilities` error -17102),
/// whatever the settings, tables, headers or restart interval; the index and
/// the map were not the cause, since the same ones attached to Apple's own
/// primary decode. So the system writes the whole file and the map is copied
/// across from the source as the system read it.
///
/// `image` must be laid out as the source's pixels were, with `orientation`
/// saying how to turn it, because the map is laid out that way too.
pub fn encode_jpeg_with_gain_map(
    image: &crate::Image,
    quality: f32,
    icc: Option<&[u8]>,
    orientation: u16,
    source: &[u8],
) -> Result<Vec<u8>, Error> {
    encode_jpeg_with(image, quality, icc, orientation, &gain_map_for_jpeg(source)?)
}

/// A JPEG's gain map as it is laid out in the source, ready to be written
/// beside each encode of a quality search without being read again.
pub fn gain_map_for_jpeg(source: &[u8]) -> Result<GainMap, Error> {
    read_gain_map(source, 1, None)
}

/// Encode a JPEG through the system encoder beside a gain map already read.
///
/// The system does not write the same picture beside a map as it writes alone.
/// Measured on macOS 27.3 at the same quality setting, on four 1920x1080
/// photographs carrying either kind of map, the picture beside the map scored
/// 1.3 to 2.7 points lower at 40, 60 and 80 and 0.04 to 0.23 lower at 95, with
/// a mean difference of 1.7 to 2.9 counts per sample at 40 to 80. So a score
/// measured on `encode_jpeg` says nothing exact about this file, and a search
/// has to measure the file this writes.
pub fn encode_jpeg_with(
    image: &crate::Image,
    quality: f32,
    icc: Option<&[u8]>,
    orientation: u16,
    map: &GainMap,
) -> Result<Vec<u8>, Error> {
    encode_system(image, quality, icc, c"public.jpeg", "JPEG", Some(orientation), Some(map))
}

/// A source's gain map as the system reads it.
///
/// The ISO 21496-1 map is preferred and Apple's own kind is the fallback; an
/// iPhone writes both, describing the same map. Apple's kind is applied by two
/// values that live in the maker note rather than beside the map, tags 33 and
/// 48; without them a photograph measured at 4.00 of headroom came back at
/// 3.48. They say how bright the picture may go and nothing about who took it
/// or where, so they are carried and the rest of the maker note is not.
pub struct GainMap {
    _data: Cf<c_void>,
    _source: Cf<c_void>,
    kind: CFStringRef,
    info: Cf<c_void>,
    headroom: Option<Cf<c_void>>,
    /// The map's width and height as it will be written.
    size: (usize, usize),
}

/// Read the source's gain map, turned by `turn`.
///
/// With `fits` given, each kind of map is tried in turn and the first that can
/// be carried is taken: turned, and lying over an upright picture of that
/// size. Without it the first kind the source holds is the one, as it is laid
/// out.
///
/// Either way the map's own metadata must hold nothing but the parameters that
/// apply it. The system writes that metadata out beside the map, and a source
/// measured with a place and a name planted in it had both in the result.
fn read_gain_map(source: &[u8], turn: u16, fits: Option<(usize, usize)>) -> Result<GainMap, Error> {
    let data = data_from(source).ok_or_else(|| Error::Encode("Image I/O could not read the source".into()))?;
    let src = image_source(&data).ok_or_else(|| Error::Encode("Image I/O could not read the source".into()))?;
    let index = primary_index(&src);
    let mut refusal = Error::Encode("the source's gain map could not be read".into());
    for kind in gain_map_kinds() {
        // SAFETY: each kind is a framework constant.
        let Some(info) = (unsafe { auxiliary_data(&src, index, kind) }) else {
            continue;
        };
        match carried(info, turn, fits) {
            Ok((info, size)) => {
                let headroom = maker_headroom(&src, index);
                return Ok(GainMap { _data: data, _source: src, kind, info, headroom, size });
            }
            Err(e) if fits.is_some() => refusal = e,
            Err(e) => return Err(e),
        }
    }
    Err(refusal)
}

/// One kind of gain map, checked and turned for writing, with its final size.
fn carried(info: Cf<c_void>, turn: u16, fits: Option<(usize, usize)>) -> Result<(Cf<c_void>, (usize, usize)), Error> {
    let info = if metadata_is_rendering_only(&info) {
        info
    } else {
        with_rendering_metadata_only(&info)
            .filter(metadata_is_rendering_only)
            .ok_or_else(|| Error::Encode("the gain map's XMP holds more than its rendering parameters".into()))?
    };
    let unreadable = || Error::Encode("the source's gain map is stored in a layout that cannot be read".into());
    let layout = layout_of(&info).ok_or_else(unreadable)?;
    let turns = (2..=8).contains(&turn);
    let size = if turns && turn >= 5 { (layout.height, layout.width) } else { (layout.width, layout.height) };
    if let Some((width, height)) = fits {
        // Checked before the map is copied, so a map far larger than its
        // picture is refused rather than turned. A map is a whole fraction of
        // the picture, give or take a rounded pixel.
        let same_shape = (size.0 * height).abs_diff(size.1 * width) <= 2 * width.max(height);
        if size.0 > width || size.1 > height || !same_shape {
            return Err(Error::Encode("the source's gain map does not lie over its picture".into()));
        }
    }
    let info = if turns { turned(&info, &layout, turn)? } else { info };
    Ok((info, size))
}

/// The XMP the system will write for the metadata beside a gain map:
/// `Ok(None)` when there is no metadata, `Err` when it cannot be read.
fn metadata_xmp(info: &Cf<c_void>) -> Result<Option<Vec<u8>>, ()> {
    // SAFETY: a framework constant, initialized before any code here runs and
    // never written.
    let key = unsafe { kCGImageAuxiliaryDataInfoMetadata };
    // SAFETY: `info` is a live dictionary and `key` a framework constant.
    let metadata = unsafe { lookup(info.as_ptr() as CFDictionaryRef, key) };
    if metadata.is_null() {
        return Ok(None);
    }
    // SAFETY: `metadata` is a live CF object borrowed from `info`.
    let metadata_type = unsafe { CFGetTypeID(metadata) };
    // SAFETY: takes no arguments and returns a constant.
    if metadata_type != unsafe { CGImageMetadataGetTypeID() } {
        return Err(());
    }
    // SAFETY: `metadata` was checked to be a CGImageMetadata; a null options
    // dictionary is allowed.
    let xmp = Cf::wrap(unsafe { CGImageMetadataCreateXMPData(metadata, ptr::null()) }).ok_or(())?;
    Ok(Some(data_bytes(&xmp)))
}

/// A copy of a gain map's description whose metadata holds its rendering
/// parameters and nothing else, for metadata that holds those and more.
fn with_rendering_metadata_only(info: &Cf<c_void>) -> Option<Cf<c_void>> {
    let kept = crate::heif::rendering_only_xmp(&metadata_xmp(info).ok()??)?;
    let data = data_from(&kept)?;
    // SAFETY: `data` is a live CFData.
    let metadata = Cf::wrap(unsafe { CGImageMetadataCreateFromXMPData(data.as_ptr() as CFDataRef) })?;
    // SAFETY: `info` is a live dictionary; a zero capacity lets the copy grow.
    let copy = Cf::wrap(unsafe { CFDictionaryCreateMutableCopy(ptr::null(), 0, info.as_ptr() as CFDictionaryRef) })?;
    // SAFETY: `copy` is a mutable dictionary this function owns; it retains
    // the value, and the key is a framework constant.
    unsafe {
        CFDictionarySetValue(copy.as_ptr() as CFDictionaryRef, kCGImageAuxiliaryDataInfoMetadata, metadata.as_ptr())
    };
    Some(copy)
}

/// Whether the metadata beside a gain map holds only what applies the map.
///
/// The metadata is serialized the way the system will write it and held to
/// the rule Strip holds a map's XMP to. A description with no metadata passes.
fn metadata_is_rendering_only(info: &Cf<c_void>) -> bool {
    match metadata_xmp(info) {
        Ok(None) => true,
        Ok(Some(xmp)) => crate::heif::xmp_is_rendering_only(&xmp) || is_tone_map_only(&xmp),
        Err(()) => false,
    }
}

/// Whether a serialized metadata packet is the system's own description of an
/// ISO 21496-1 gain map and nothing else.
///
/// An ISO map's parameters are binary in the file. The system hands them back
/// as properties in a namespace of its own, `HDRToneMap`, which no file holds
/// and Strip's rule therefore does not know. This is the same rule for that
/// one shape, and it fails closed the same way: every element must be one the
/// system writes here, every attribute one of the six it writes, and every
/// value a number or a truth value.
fn is_tone_map_only(packet: &[u8]) -> bool {
    const ELEMENTS: [&str; 15] = [
        "x:xmpmeta",
        "rdf:RDF",
        "rdf:Description",
        "rdf:Seq",
        "rdf:li",
        "HDRToneMap:Version",
        "HDRToneMap:BaseHeadroom",
        "HDRToneMap:AlternateHeadroom",
        "HDRToneMap:ChannelMetadata",
        "HDRToneMap:GainMapMin",
        "HDRToneMap:GainMapMax",
        "HDRToneMap:Gamma",
        "HDRToneMap:BaseOffset",
        "HDRToneMap:AlternateOffset",
        "HDRToneMap:BaseColorIsWorkingColor",
    ];
    // Each prefix is bound to one namespace and no other is declared, so a
    // name above can only mean what it means here.
    const ATTRIBUTES: [(&str, Option<&str>); 6] = [
        ("xmlns:x", Some("adobe:ns:meta/")),
        ("x:xmptk", None),
        ("xmlns:rdf", Some("http://www.w3.org/1999/02/22-rdf-syntax-ns#")),
        ("rdf:about", Some("")),
        ("xmlns:HDRToneMap", Some("http://ns.apple.com/HDRToneMap/1.0/")),
        ("rdf:parseType", Some("Resource")),
    ];
    let Ok(text) = std::str::from_utf8(packet) else {
        return false;
    };
    if text.contains("<!") || text.contains("<?") || text.contains('&') {
        return false;
    }
    let is_value = |v: &str| {
        v.is_empty()
            || v == "True"
            || v == "False"
            || (v.len() <= 32 && v.chars().all(|c| c.is_ascii_digit() || ".+-eE".contains(c)))
    };
    let mut found = false;
    let mut rest = text;
    while let Some(lt) = rest.find('<') {
        if !is_value(rest[..lt].trim()) {
            return false;
        }
        let Some(gt) = rest[lt..].find('>') else {
            return false;
        };
        let tag = rest[lt + 1..lt + gt].trim_start_matches('/').trim_end_matches('/');
        rest = &rest[lt + gt + 1..];
        let name = tag.split_whitespace().next().unwrap_or("");
        if !ELEMENTS.contains(&name) {
            return false;
        }
        found |= name.starts_with("HDRToneMap:");
        let mut attrs = tag[name.len()..].trim_start();
        while !attrs.is_empty() {
            let Some((key, after)) = attrs.split_once("=\"") else {
                return false;
            };
            let Some((value, after)) = after.split_once('"') else {
                return false;
            };
            let known = ATTRIBUTES.iter().any(|(k, v)| *k == key.trim() && v.is_none_or(|v| v == value));
            if !known || value.len() > 64 {
                return false;
            }
            attrs = after.trim_start();
        }
    }
    found && rest.trim().is_empty()
}

/// How a gain map's bytes are laid out, as its description says.
struct Layout {
    width: usize,
    height: usize,
    row: usize,
    format: i64,
}

fn layout_of(info: &Cf<c_void>) -> Option<Layout> {
    // SAFETY: a framework constant, initialized before any code here runs and
    // never written.
    let key = unsafe { kCGImageAuxiliaryDataInfoDataDescription };
    // SAFETY: `info` is a live dictionary and `key` a framework constant.
    let description = unsafe { lookup(info.as_ptr() as CFDictionaryRef, key) };
    if description.is_null() {
        return None;
    }
    // The value comes from the file by way of the system, so it is checked to
    // be the type it is about to be read as.
    // SAFETY: `description` is a live CF object borrowed from `info`.
    let description_type = unsafe { CFGetTypeID(description) };
    // SAFETY: takes no arguments and returns a constant.
    if description_type != unsafe { CFDictionaryGetTypeID() } {
        return None;
    }
    // SAFETY: `description` was checked to be a dictionary and is borrowed
    // from `info`, which outlives this function.
    let read = |key: &CStr| unsafe { number_at(description as CFDictionaryRef, key) };
    let size = |key: &CStr| read(key).and_then(|n| usize::try_from(n).ok()).filter(|n| *n > 0);
    // Sizes whose products fit a usize with room to spare, so the arithmetic
    // on them cannot overflow.
    let small = |n: &usize| *n <= 1 << 24;
    Some(Layout {
        width: size(c"Width").filter(small)?,
        height: size(c"Height").filter(small)?,
        row: size(c"BytesPerRow").filter(small)?,
        format: read(c"PixelFormat")?,
    })
}

/// The whole number a description holds under `key`, if it holds one.
///
/// # Safety
/// `dict` must be a live CFDictionary.
unsafe fn number_at(dict: CFDictionaryRef, key: &CStr) -> Option<i64> {
    let key = cf_string(key)?;
    // SAFETY: `dict` is live (the caller's contract) and `key` a live CFString.
    let value = unsafe { lookup(dict, key.as_ptr() as CFStringRef) };
    if value.is_null() {
        return None;
    }
    // SAFETY: `value` is a live CF object borrowed from `dict`.
    let value_type = unsafe { CFGetTypeID(value) };
    // SAFETY: takes no arguments and returns a constant.
    if value_type != unsafe { CFNumberGetTypeID() } {
        return None;
    }
    let mut n = 0_i64;
    // SAFETY: `value` is a live CFNumber and `n` an i64, the size
    // kCFNumberSInt64Type writes.
    unsafe { CFNumberGetValue(value as CFNumberRef, K_CF_NUMBER_SINT64_TYPE, (&raw mut n).cast::<c_void>()) }.then_some(n)
}

/// A gain map description with the map turned by an EXIF orientation.
///
/// The description is the system's: the map's bytes, how they are laid out,
/// and beside them the parameters that apply the map, which say nothing about
/// its layout and are carried across untouched. Only a map of one byte a pixel
/// is turned. Any other layout is refused, and the caller writes the picture
/// without the map and says so. The turned map is described from nothing, by
/// its size, row length and format alone, so that no key describing the old
/// layout outlives it.
fn turned(info: &Cf<c_void>, layout: &Layout, orientation: u16) -> Result<Cf<c_void>, Error> {
    let unreadable = || Error::Encode("the source's gain map is stored in a layout that cannot be turned".into());
    if layout.format != K_PIXEL_FORMAT_ONE_COMPONENT_8 {
        return Err(unreadable());
    }
    let (w, h, row) = (layout.width, layout.height, layout.row);
    let dict = info.as_ptr() as CFDictionaryRef;
    // SAFETY: a framework constant, initialized before any code here runs and
    // never written.
    let data_key = unsafe { kCGImageAuxiliaryDataInfoData };
    // SAFETY: as above.
    let description_key = unsafe { kCGImageAuxiliaryDataInfoDataDescription };
    // SAFETY: `dict` is a live dictionary and the key a framework constant.
    let data = unsafe { lookup(dict, data_key) };
    if data.is_null() {
        return Err(unreadable());
    }
    // SAFETY: `data` is a live CF object borrowed from `info`.
    let data_type = unsafe { CFGetTypeID(data) };
    // SAFETY: takes no arguments and returns a constant.
    if data_type != unsafe { CFDataGetTypeID() } {
        return Err(unreadable());
    }
    // SAFETY: `data` was checked to be a CFData and is borrowed from `info`.
    let len = usize::try_from(unsafe { CFDataGetLength(data as CFDataRef) }).map_err(|_| unreadable())?;
    // SAFETY: as above.
    let bytes = unsafe { CFDataGetBytePtr(data as CFDataRef) };
    // Rows may be padded past the width; the last one need not be. The sizes
    // are small enough (see `layout_of`) that this cannot overflow.
    let needed = (h - 1) * row + w;
    if row < w || bytes.is_null() || needed > len {
        return Err(unreadable());
    }
    // SAFETY: `bytes` points at the `len` bytes `data` owns, and `data` is
    // borrowed from `info`, which outlives the copy made below.
    let stored = unsafe { std::slice::from_raw_parts(bytes, len) };
    let tight: Vec<u8> = (0..h).flat_map(|y| stored[y * row..y * row + w].iter().copied()).collect();
    let (map, nw, nh) = crate::oriented(&tight, w, h, orientation);

    let number = |n: i64| {
        // SAFETY: `n` is an i64, the size kCFNumberSInt64Type reads, and
        // CFNumberCreate copies it.
        Cf::wrap(unsafe { CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT64_TYPE, (&raw const n).cast::<c_void>()) })
    };
    let made = || Error::Encode("Image I/O could not describe the turned gain map".into());
    let new_data = data_from(&map).ok_or_else(made)?;
    let mut names = Vec::new();
    let mut numbers = Vec::new();
    for (key, n) in [(c"Width", nw as i64), (c"Height", nh as i64), (c"BytesPerRow", nw as i64), (c"PixelFormat", layout.format)] {
        names.push(cf_string(key).ok_or_else(made)?);
        numbers.push(number(n).ok_or_else(made)?);
    }
    let keys: Vec<*const c_void> = names.iter().map(Cf::as_ptr).collect();
    let values: Vec<*const c_void> = numbers.iter().map(Cf::as_ptr).collect();
    // SAFETY: the keys are CFStrings and the values CFNumbers, held in `names`
    // and `numbers` until this function returns.
    let new_description = unsafe { dictionary(&keys, &values) }.ok_or_else(made)?;
    // A copy, so that the parameters beside the map are carried across.
    // SAFETY: `dict` is a live dictionary; a zero capacity lets the copy grow.
    let new_info = Cf::wrap(unsafe { CFDictionaryCreateMutableCopy(ptr::null(), 0, dict) }).ok_or_else(made)?;
    // SAFETY: `new_info` is a mutable dictionary this function owns; it
    // retains the value, and the key is a framework constant.
    unsafe { CFDictionarySetValue(new_info.as_ptr() as CFDictionaryRef, data_key, new_data.as_ptr()) };
    // SAFETY: as above.
    unsafe { CFDictionarySetValue(new_info.as_ptr() as CFDictionaryRef, description_key, new_description.as_ptr()) };
    Ok(new_info)
}

/// Maker-note tags 33 and 48 from the source, alone in a dictionary of their
/// own, or nothing if the source has neither.
fn maker_headroom(src: &Cf<c_void>, index: usize) -> Option<Cf<c_void>> {
    let props = properties(src, index)?;
    // SAFETY: a framework constant, initialized before any code here runs and
    // never written.
    let maker_key = unsafe { kCGImagePropertyMakerAppleDictionary };
    // SAFETY: `props` is a live dictionary and `maker_key` a framework constant.
    let maker = unsafe { lookup(props.as_ptr() as CFDictionaryRef, maker_key) };
    if maker.is_null() {
        return None;
    }
    // The value comes from the file, so it is whatever type the file made it.
    // Looking a key up in something that is not a dictionary reads memory as
    // a dictionary's.
    // SAFETY: `maker` is a live CF object borrowed from `props`.
    let maker_type = unsafe { CFGetTypeID(maker) };
    // SAFETY: takes no arguments and returns a constant.
    if maker_type != unsafe { CFDictionaryGetTypeID() } {
        return None;
    }
    // SAFETY: takes no arguments and returns a constant.
    let number_type = unsafe { CFNumberGetTypeID() };
    let mut names = Vec::new();
    let (mut keys, mut values) = (Vec::new(), Vec::new());
    for tag in [c"33", c"48"] {
        let name = cf_string(tag)?;
        // SAFETY: `maker` is the maker-note dictionary, borrowed from
        // `props`, which lives to the end of this function; `name` is a live
        // CFString.
        let value = unsafe { lookup(maker as CFDictionaryRef, name.as_ptr() as CFStringRef) };
        // The two values are numbers. Anything else under those tags is not
        // headroom, and carrying it would write the file's own bytes out.
        // SAFETY: `value` is read only once it is known not to be null.
        let is_number = !value.is_null() && unsafe { CFGetTypeID(value) } == number_type;
        if is_number {
            keys.push(name.as_ptr());
            values.push(value);
        }
        names.push(name);
    }
    if keys.is_empty() {
        return None;
    }
    // SAFETY: the keys are CFStrings held in `names` and the values are
    // borrowed from `props`; both live until this function returns.
    unsafe { dictionary(&keys, &values) }
}

fn encode_system(
    image: &crate::Image,
    quality: f32,
    icc: Option<&[u8]>,
    uti: &CStr,
    what: &str,
    orientation: Option<u16>,
    carried: Option<&GainMap>,
) -> Result<Vec<u8>, Error> {
    // Four bytes per pixel with the last ignored: the only RGB layout
    // `CGBitmapContextCreate` accepts at eight bits per component.
    let (w, h) = (image.width, image.height);
    let mut rgbx = Vec::with_capacity(w * h * 4);
    for px in &image.pixels {
        rgbx.extend_from_slice(&[px[0], px[1], px[2], 0xFF]);
    }
    // The bitmap context below reads `h` rows of `w * 4` bytes from `rgbx`.
    // `Image` does not tie its pixel count to its size, so the buffer is
    // checked here rather than read past its end.
    if w.checked_mul(h).and_then(|px| px.checked_mul(4)) != Some(rgbx.len()) {
        return Err(Error::Encode(format!("the picture's pixels do not fill its size; no {what} was written")));
    }

    let profile_data = icc.and_then(data_from);
    // A profile the system will not parse is not a reason to write an
    // untagged file; sRGB is what an untagged picture is read as anyway,
    // and saying so explicitly is the closest honest answer.
    let space = profile_data
        .as_ref()
        // SAFETY: `d` is a live CFData holding the profile bytes.
        .and_then(|d| Cf::wrap(unsafe { CGColorSpaceCreateWithICCData(d.as_ptr() as CFDataRef) }))
        .or_else(srgb)
        .ok_or_else(|| Error::Encode("Image I/O could not make a colour space".into()))?;

    // SAFETY: `rgbx` holds exactly `h` rows of `w * 4` bytes (checked above)
    // and is declared before `ctx`, so it outlives the context and every
    // image made from it; `space` is a live colour space.
    let ctx = Cf::wrap(unsafe {
        CGBitmapContextCreate(
            rgbx.as_mut_ptr() as *mut c_void,
            w,
            h,
            8,
            w * 4,
            space.as_ptr() as CGColorSpaceRef,
            K_CG_BITMAP_BYTE_ORDER_DEFAULT | K_CG_IMAGE_ALPHA_NONE_SKIP_LAST,
        )
    })
    .ok_or_else(|| Error::Encode("Image I/O could not make a bitmap context".into()))?;

    // SAFETY: `ctx` is a live bitmap context.
    let cg_image = Cf::wrap(unsafe { CGBitmapContextCreateImage(ctx.as_ptr() as CGContextRef) })
        .ok_or_else(|| Error::Encode("Image I/O could not make a picture".into()))?;

    // SAFETY: a zero capacity means the buffer may grow without limit.
    let out_data = Cf::wrap(unsafe { CFDataCreateMutable(ptr::null(), 0) })
        .ok_or_else(|| Error::Encode("Image I/O could not make an output buffer".into()))?;
    let uti = cf_string(uti).ok_or_else(|| Error::Encode(format!("Image I/O could not name the {what} type")))?;

    // SAFETY: `out_data` is a live mutable CFData and `uti` a live CFString,
    // both retained by the destination; a null options dictionary is allowed.
    let dest = Cf::wrap(unsafe {
        CGImageDestinationCreateWithData(
            out_data.as_ptr() as CFMutableDataRef,
            uti.as_ptr() as CFStringRef,
            1,
            ptr::null(),
        )
    })
    .ok_or_else(|| Error::Encode(format!("this system cannot write {what}")))?;

    // Image I/O takes quality as a fraction, where the engine and every
    // other encoder here count from zero to a hundred.
    let fraction = (quality as f64 / 100.0).clamp(0.0, 1.0);
    // SAFETY: `fraction` is an f64, the size kCFNumberDoubleType reads, and
    // CFNumberCreate copies it.
    let number = Cf::wrap(unsafe {
        CFNumberCreate(ptr::null(), K_CF_NUMBER_DOUBLE_TYPE, (&raw const fraction).cast::<c_void>())
    })
    .ok_or_else(|| Error::Encode("Image I/O could not carry the quality".into()))?;

    // The orientation, when given, is written as a tag rather than applied
    // to the pixels: a gain map copied from the source is laid out the way
    // the source's pixels were, and the picture must stay laid out the same.
    let turn = match orientation {
        Some(o) => {
            let o = i32::from(o);
            // SAFETY: `o` is an i32, the size kCFNumberSInt32Type reads, and
            // CFNumberCreate copies it.
            Some(
                Cf::wrap(unsafe { CFNumberCreate(ptr::null(), K_CF_NUMBER_SINT32_TYPE, (&raw const o).cast::<c_void>()) })
                    .ok_or_else(|| Error::Encode("Image I/O could not carry the orientation".into()))?,
            )
        }
        None => None,
    };
    // SAFETY: framework constants, initialized before any code here runs and
    // never written.
    let quality_key = unsafe { kCGImageDestinationLossyCompressionQuality };
    let mut keys = vec![quality_key];
    let mut values = vec![number.as_ptr()];
    if let Some(t) = &turn {
        // SAFETY: as above.
        keys.push(unsafe { kCGImagePropertyOrientation });
        values.push(t.as_ptr());
    }
    if let Some(h) = carried.and_then(|g| g.headroom.as_ref()) {
        // SAFETY: as above.
        keys.push(unsafe { kCGImagePropertyMakerAppleDictionary });
        values.push(h.as_ptr());
    }
    // SAFETY: the keys are framework constants and the values are CFNumbers
    // and a dictionary this function holds until it returns.
    let props = unsafe { dictionary(&keys, &values) }.ok_or_else(|| Error::Encode("Image I/O could not carry the options".into()))?;

    // SAFETY: `dest`, `cg_image` and `props` are live; the destination
    // retains what it keeps.
    unsafe {
        CGImageDestinationAddImage(
            dest.as_ptr() as CGImageDestinationRef,
            cg_image.as_ptr() as CGImageRef,
            props.as_ptr() as CFDictionaryRef,
        )
    };
    if let Some(g) = carried {
        // SAFETY: `dest` is live, `g.kind` is a framework constant and
        // `g.info` a dictionary `g` owns; the destination retains it.
        unsafe {
            CGImageDestinationAddAuxiliaryDataInfo(
                dest.as_ptr() as CGImageDestinationRef,
                g.kind,
                g.info.as_ptr() as CFDictionaryRef,
            )
        };
    }
    // Finalize is the only place a refused encode is reported. Skipping the
    // check would hand back whatever the buffer happened to hold, which for
    // a refusal is nothing at all.
    // SAFETY: `dest` is a live image destination, finalized once.
    if !unsafe { CGImageDestinationFinalize(dest.as_ptr() as CGImageDestinationRef) } {
        return Err(Error::Encode(format!("Image I/O refused to write this {what}")));
    }

    let encoded = data_bytes(&out_data);
    if encoded.is_empty() {
        return Err(Error::Encode(format!("Image I/O wrote an empty {what}")));
    }
    Ok(encoded)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the system serializes for an iPhone photograph's ISO gain map.
    const TONE_MAP: &str = r#"<x:xmpmeta xmlns:x="adobe:ns:meta/" x:xmptk="XMP Core 6.0.0">
   <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
      <rdf:Description rdf:about=""
            xmlns:HDRToneMap="http://ns.apple.com/HDRToneMap/1.0/">
         <HDRToneMap:Version>1</HDRToneMap:Version>
         <HDRToneMap:BaseHeadroom>0.000000</HDRToneMap:BaseHeadroom>
         <HDRToneMap:AlternateHeadroom>1.505592</HDRToneMap:AlternateHeadroom>
         <HDRToneMap:ChannelMetadata>
            <rdf:Seq>
               <rdf:li rdf:parseType="Resource">
                  <HDRToneMap:GainMapMin>-0.708984</HDRToneMap:GainMapMin>
                  <HDRToneMap:GainMapMax>1.505592</HDRToneMap:GainMapMax>
                  <HDRToneMap:Gamma>1.086914</HDRToneMap:Gamma>
                  <HDRToneMap:BaseOffset>0.000010</HDRToneMap:BaseOffset>
                  <HDRToneMap:AlternateOffset>0.000010</HDRToneMap:AlternateOffset>
               </rdf:li>
            </rdf:Seq>
         </HDRToneMap:ChannelMetadata>
         <HDRToneMap:BaseColorIsWorkingColor>True</HDRToneMap:BaseColorIsWorkingColor>
      </rdf:Description>
   </rdf:RDF>
</x:xmpmeta>
"#;

    #[test]
    fn the_systems_tone_map_description_is_carried() {
        assert!(is_tone_map_only(TONE_MAP.as_bytes()));
    }

    #[test]
    fn a_tone_map_description_holding_anything_else_is_not() {
        let with = |from: &str, to: &str| {
            assert!(TONE_MAP.contains(from), "{from}");
            TONE_MAP.replacen(from, to, 1)
        };
        for planted in [
            // A place, as a property in another namespace.
            with(
                "xmlns:HDRToneMap=",
                "xmlns:exif=\"http://ns.adobe.com/exif/1.0/\" xmlns:HDRToneMap=",
            ),
            with("<HDRToneMap:Version>", "<exif:GPSLatitude>51,30.4N</exif:GPSLatitude><HDRToneMap:Version>"),
            // A name where a number belongs.
            with(">1.086914<", ">PLANTED-OWNER-NAME<"),
            // A name as an attribute, and as the value of one that is allowed.
            with("rdf:about=\"\"", "rdf:about=\"PLANTED-OWNER-NAME\""),
            with("rdf:parseType=\"Resource\"", "rdf:parseType=\"Resource\" owner=\"PLANTED\""),
            // The prefix bound to another namespace.
            with("http://ns.apple.com/HDRToneMap/1.0/", "http://example.com/"),
            // Text outside any property, a comment, and an entity.
            with("</x:xmpmeta>", "</x:xmpmeta>PLANTED"),
            with("<rdf:Seq>", "<!-- PLANTED --><rdf:Seq>"),
            with(">True<", ">&planted;<"),
            // An element the system does not write here.
            with("<HDRToneMap:Version>1</HDRToneMap:Version>", "<HDRToneMap:Owner>1</HDRToneMap:Owner>"),
        ] {
            assert!(!is_tone_map_only(planted.as_bytes()), "{planted}");
        }
        // A packet with no tone map property at all says nothing to carry.
        assert!(!is_tone_map_only(br#"<x:xmpmeta xmlns:x="adobe:ns:meta/"></x:xmpmeta>"#));
    }
}
