# Review: Squint, keeping the HDR gain map in AVIF conversion — round 1 of 3

You are reviewing a change to a macOS image optimizer's Rust engine. Answer as a senior engineer who knows Core Foundation memory rules, Apple's Image I/O, HEIF/AVIF containers and EXIF orientation. Be specific; give a concrete triggering input for every defect; no compliments; do not restate the change. Rank findings by expected impact. Under 900 words. Read files if listed; run nothing; write nothing; do not edit any files; answer in your final message.

## The target

Squint converts a photograph (JPEG, PNG, HEIC, WebP) to AVIF through Apple's Image I/O (`CGImageDestination`), keeping the ICC colour profile and writing no EXIF beyond what is needed. An iPhone photograph carries an HDR gain map (ISO 21496-1 or Apple's own kind) as auxiliary data. "Right" means: the AVIF opens upright in every reader, the gain map is laid exactly over the picture, HDR headroom is what the source had, no location/camera/date metadata reaches the output, no file is ever reported as a success when the picture is wrong, and nothing crashes or reads out of bounds on a hostile input file.

## What it does now

- Before the change, AVIF conversion wrote the picture alone and reported the map as dropped.
- After it, when the output is AVIF, no size cap was asked for, and the source has a gain map, `hdr_kept` (lib.rs) runs: the quality search runs on the picture without the map, then `imageio::encode_avif_with_gain_map` encodes once with the map copied from the source via `CGImageSourceCopyAuxiliaryDataInfoAtIndex` and `CGImageDestinationAddAuxiliaryDataInfo`.
- The JPEG in-place path (already shipped, not under review except where this change touches it) keeps the source's pixel layout and writes an orientation tag. For AVIF the picture is written upright with no tag, and the map is turned by the same EXIF orientation (`turned` in imageio.rs, using `oriented` from lib.rs), because Image I/O was observed to store the tag as EXIF in an AVIF without writing an `irot` property.
- `turned` only handles maps whose `PixelFormat` is `L008` (one byte per pixel, rows possibly padded to `BytesPerRow`). Anything else returns `Error::Encode`, and for AVIF the caller then falls through to the old path: picture alone, reported as HDR dropped. Other errors (for example the result not being smaller than the source) are returned.
- Maker-note tags 33 and 48 (Apple headroom values) are still carried, as on the JPEG path.

Settled and not under review: using the system encoder at all, the perceptual search itself, the decision that capped copies (email/social) drop the map.

## Attached from our side

- `change.diff`: the unit under review (core/src/imageio.rs and core/src/lib.rs).
- `imageio.rs.txt`: the whole Image I/O module after the change (hand-written `extern "C"` bindings; `Cf<T>` is an owning wrapper that calls `CFRelease` on drop).
- `lib-optimize_as.rs.txt`: `optimize_as` and `hdr_kept` after the change.
- `lib-oriented.rs.txt`: `oriented`, the function that applies an EXIF orientation to a pixel grid.

## Questions

1. **Correctness of the turn.** For each EXIF orientation 2 to 8: the source pixels were turned upright by applying orientation `o` with `oriented`; the map is turned by applying the same `o` with the same function. Is the map then laid over the picture for every `o`, including the transposing ones (5 to 8) and maps whose aspect differs slightly from the picture's by rounding? Name any `o` where it is not.
2. **Memory safety and Core Foundation ownership** in `turned`, `number_at`, `read_gain_map` and the changed part of `encode_system`: over-release, leak, use after free, a borrowed value outliving its owner, a type confusion on a value that came from the file, an out-of-bounds read on `stored` for any `Width`/`Height`/`BytesPerRow`/data length combination, integer overflow, an allocation a hostile file can make huge.
3. **Wrong picture reported as success.** Any input for which the AVIF is written and reported `Hdr::Preserved` while the map is misaligned, mirrored, the wrong map, or unreadable to a decoder. Consider: a source whose map has its own orientation or a different aspect from the primary; a HEIC with `irot`/`imir` rather than EXIF orientation; a source with both map kinds that disagree; orientation values outside 1 to 8; a mutable copy of the info dictionary keeping a stale key that describes the old layout.
4. **Metadata.** Anything from the source that can now reach the AVIF that could not before (through the copied auxiliary dictionary, its metadata, its colour space, or the maker-note dictionary).
5. **Fallback and errors.** Is falling back to "picture alone, HDR dropped" on `Error::Encode` sound, and can it mask an error that should have been reported? Is there any path where the search result and the final encode disagree in a way the user is not told about (size check, quality, score)?
6. **Rollback cost and error visibility.** What cannot be undone after this ships, and which failure would nobody notice?

The attached files, by absolute path: /Users/bemeadows/Projects/.lanes/squint-avif-hdr/review/avif-hdr/change.diff, /Users/bemeadows/Projects/.lanes/squint-avif-hdr/review/avif-hdr/imageio.rs.txt, /Users/bemeadows/Projects/.lanes/squint-avif-hdr/review/avif-hdr/lib-optimize_as.rs.txt, /Users/bemeadows/Projects/.lanes/squint-avif-hdr/review/avif-hdr/lib-oriented.rs.txt
