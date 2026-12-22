Ranked by expected impact:

### 1. Metadata leak via copied `info` dict and unvalidated maker-note values (Q4, High)
`read_gain_map` passes the full `CGImageSourceCopyAuxiliaryDataInfoAtIndex` dictionary straight to `CGImageDestinationAddAuxiliaryDataInfo`; for `orientation` 2..=8, `turned` calls `CFDictionaryCreateMutableCopy` (`imageio.rs:823`) and replaces only `Data` and `DataDescription`. Any other key is forwarded un-allowlisted, notably `kCGImageAuxiliaryDataInfoMetadata` (which can carry XMP/EXIF GPS, dates, camera/software fields) and any `ColorSpace`/profile metadata inside the auxiliary item. `maker_headroom` (`imageio.rs:840-878`) checks only `!value.is_null()` for tags `"33"` and `"48"`, not their type or size; a crafted source storing arbitrary strings, `CFData`, arrays, or dicts under MakerNote 33/48 emits them verbatim into the AVIF (which previously carried no MakerNote/EXIF at all).
- **Trigger:** a JPEG/HEIC whose gain map item carries GPS/date/model inside `kCGImageAuxiliaryDataInfoMetadata`, or a JPEG with a string/blob under Apple MakerNote tag `33` or `48`.

### 2. Wrong picture / misaligned HDR reported as `Hdr::Preserved` (Q3, High)
- **Stale auxiliary metadata:** `turned` rotates the pixel buffer without stripping or updating `kCGImageAuxiliaryDataInfoMetadata` or any extra layout keys in `DataDescription`. If the auxiliary item carries its own orientation tag, a reader rotates the map a second time (or leaves it unrotated when `orientation == 1`).
- **No geometry check:** `turned` never compares the turned map's `(nw, nh)` aspect ratio against `(image.width, image.height)`. A map already stored upright on a rotated primary, or from a different crop, passes and reports `Hdr::Preserved`.
- **HEIC `irot`/`imir` mismatch:** `decode` reads only `kCGImagePropertyOrientation`. On a HEIC where `irot`/`imir` and EXIF orientation disagree, or where Image I/O transforms the primary differently from the auxiliary image, the map is rotated by the wrong transform with no verification.
- **Unverified write:** `CGImageDestinationAddAuxiliaryDataInfo` (`imageio.rs:1013`) returns `void`. If macOS silently ignores `HDRGainMap` or rejects the copied dictionary on AVIF while `Finalize` returns `true`, `hdr_kept` still returns `Hdr::Preserved`.
- **Dual-map disagreement & headroom conflict:** `read_gain_map` always picks `ISOGainMap` first and ignores `HDRGainMap`—even if `ISOGainMap` is broken/unturnable (dropping HDR instead of trying Apple's map) or stale. It also attaches `maker_headroom` (tags 33/48) alongside `ISOGainMap`, so decoders disagree whenever MakerNote headroom and ISO metadata differ.
- **Trigger:** a rotated HEIC with conflicting `irot`/`imir` and EXIF orientation; a JPEG with a `4000×3000` primary and an already-upright or differently-cropped gain map; a source with an unturnable `ISOGainMap` plus a valid `HDRGainMap`; a source with conflicting ISO headroom and Apple tags 33/48.

### 3. Negative `CFIndex` cast causes UB / OOB slice, and unbounded map allocation causes OOM (Q2, High)
- In `turned` (`imageio.rs:797-806`), `len` is signed `CFIndex` (`isize`). Casting `len as usize` without checking `len < 0` turns `-1` into `usize::MAX`, bypassing `needed > len as usize` and creating UB in `std::slice::from_raw_parts(bytes, usize::MAX)` (and allowing `w * h` in `oriented` at `lib-oriented.rs:22` to overflow/panic).
- `turned` enforces no `max_pixels` cap on the gain map (`tight`, `oriented`'s `out`, and `CFDataCreate` copy hold ~3–4× `w * h` bytes simultaneously).
- **Trigger:** a hostile/corrupt input yielding negative `CFDataGetLength` (UB/OOB); a tiny 64×64 primary carrying a compressed 30,000×30,000 `L008` gain map (~2.7–3.6 GB peak allocation, OOM kill).
- **CF ownership / types:** `Cf` wrap/drop counts in `turned`, `number_at`, `read_gain_map`, and `encode_system` are balanced (`CFDictionaryCreateMutableCopy` returns +1; `CFDictionarySetValue` retains keys/values; `_data`/`_source` outlive `Finalize`; `number_at` checks `CFGetTypeID` before `CFNumberGetValue`). No leak, over-release, or use-after-free found there.

### 4. Over-broad fallback, swallowed reasons, double search, and size/score mismatch (Q5, Medium)
- `optimize_within` (`lib-optimize_as.rs:1209`) catches **every** `Err(Error::Encode(_))`, not only unturnable-map errors. Failures in `CGBitmapContextCreate`, colour space creation, `CGImageDestinationFinalize`, empty output, or encoder rejection of AVIF+gain-map are silently downgraded to `Hdr::Dropped` with the error message discarded.
- `hdr_kept` runs the full `search_as(OutputFormat::Avif, ...)` **before** inspecting the gain map. When `turned` fails (e.g. non-`L008`), `optimize_within` falls through and runs `search_as` a second time on the same pixels.
- `search_as` checks `size_to_beat` without the map. If the map pushes the file over `limit`, `hdr_kept` returns `Err(Error::NoSmallerResult)` rather than falling back to SDR or lowering quality; `score`/`probes` reflect the map-less encode, not the final file.
- **Trigger:** a portrait photo with a non-`L008` gain map (double AVIF search), a source where attaching the map pushes output from 1.98 MB to 2.13 MB against a 2.00 MB input (hard failure), or an image where `Finalize` rejects AVIF+map (silently reported as `Hdr::Dropped`).

### 5. Turn correctness (Q1, Verified)
For every EXIF orientation `o` in 2..=8, applying `oriented` to both the primary and an `L008` map aligns them—including transposing orientations 5..=8 and rounded map dimensions (pixel-center coordinates are invariant under all 8 rectangle symmetries). No `o` in 2..=8 fails inside `oriented`. Out-of-range orientations (`0`, `>=9`) are silently treated as `1` by `oriented` and `read_gain_map` (`decode` already clamps to `1`, so both match if `Source::open` clamps).

### 6. Rollback cost and invisible failures (Q6)
Already-converted AVIFs that replaced originals cannot be repaired by rolling back: any leaked auxiliary/MakerNote metadata is already in the file, and any wrong/misaligned map is permanent once the source is gone. Nobody will notice:
- Silent `CGImageDestinationAddAuxiliaryDataInfo` no-ops (reported `Hdr::Preserved`).
- Misaligned or double-rotated maps (SDR preview looks upright and normal; visible only in HDR rendering).
- Regressions where macOS stops writing gain maps to AVIF (swallowed `Error::Encode`, indistinguishable from intentional `Hdr::Dropped` because no reason string is surfaced).
- Headroom disagreement between copied MakerNote 33/48 and `ISOGainMap`.
