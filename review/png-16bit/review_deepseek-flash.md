## Findings, ranked

### 1. A 16-bit APNG is silently turned into a still of its default frame
**Trigger:** a valid 16-bit APNG: `IHDR` bit depth 16, colour type 6, `acTL`, `fcTL`, `IDAT`, further `fcTL`/`fdAT` frames.

`decode_limited` decodes only the default image. `recompress_sixteen_bit` encodes that single frame, and `colour_chunks` copies only `iCCP`/`sRGB`/`gAMA`/`cHRM`/`cICP`, so `acTL`, `fcTL` and `fdAT` are dropped. The smaller still is returned with `quantized: false`, and `main` labels it "lossless (16-bit kept)". With `max_dimension`, only that first frame is resized; the rest are still dropped.

The existing **8-bit path did the same thing**: it decoded the default image to `RgbaImage`, re-encoded one frame, and restored only colour chunks. This is inherited rather than introduced, but it is still a real loss of picture data in both paths. `strip_png` intentionally keeps these chunks; the optimize path does not.

### 2. An RGB ICC profile can be reattached to a greyscale PNG (and the converse is possible)
**Trigger:** a 16-bit RGB PNG (colour type 2 or 6) in which every pixel has R = G = B, carrying an `iCCP` chunk with an RGB ICC profile (for example a custom RGB profile with a non-sRGB transfer curve). Make the image compress smaller than the source.

`recompress_sixteen_bit` always encodes RGBA16. With oxipng's colour-type/grayscale reductions enabled by default, oxipng can rewrite it as greyscale (colour type 0 or 4, possibly also 8-bit). `with_colour_chunks` then unconditionally puts the original RGB `iCCP` chunk back after `IHDR`. That violates PNG's rule that an `iCCP` profile's data colour space must match the colour type: GRAY for types 0 and 4, RGB for types 2, 3 and 6. A colour-managed reader may reject or ignore the profile, so the picture can display differently from the source. The stored samples are unchanged; the display is not guaranteed to be.

The same mechanism can in principle produce a GRAY profile on colour output if a grayscale source is not reduced back from the encoder's RGBA form, or if oxipng chooses a colour representation for it. I did not establish a concrete oxipng path that does the reverse conversion, so the definite example is colour-to-grey.

The other carried chunks do not have this hard colour-space requirement: `gAMA` and `sRGB` are valid for greyscale as well as colour; `cHRM` primaries are largely unused for greyscale but the chunk is not made invalid in the same way; `cICP` describes primaries/transfer rather than an ICC data colour space. The hard mismatch is `iCCP`. Bit-depth reduction 16→8 does not invalidate any of them.

This is **not new**: the 8-bit path already did `optimize_lossless` followed by `with_colour_chunks` in exactly this order. The 16-bit path duplicates the bug. A fix in both paths would inspect the optimized PNG's colour type and refuse to copy a mismatched `iCCP`, or prevent colour-type reduction when an ICC profile is present.

### 3. `bKGD` is dropped, which can change presentation
**Trigger:** a 16-bit RGBA PNG with transparency and a `bKGD` chunk giving a specific suggested background (white or black, say), displayed in a viewer that honours `bKGD`.

Both paths re-encode to a bare image, so `bKGD` is lost along with metadata. Where the source tells the viewer what background to composite over, the output leaves that to the viewer's default. That is a rendering hint, not ordinary metadata. It is pre-existing in the 8-bit path.

`sBIT` is also dropped, but that is only advisory precision metadata; conforming decoders do not rescale samples from it, so I found no display change there. `tRNS` is not lost: the decoder expands it to explicit alpha, and the output stores that alpha; 16-bit palette PNGs are invalid, so the palette-`tRNS` case does not arise on this path. Interlacing is decoded and rewritten non-interlaced with the same pixels, so no defect there.

### 4. `main` reports "16-bit kept" using the input's header, not the output's
**Trigger:** a 16-bit PNG whose samples are all exact 8-bit values (every sample is a multiple of 257, e.g. a 16-bit file made by scaling an 8-bit image). oxipng's `bit_depth_reduction` writes an 8-bit PNG.

In `core/src/main.rs`, the label checks `png::is_sixteen_bit(&bytes)`, where `bytes` is the original input, not `r.data`. It prints `lossless (16-bit kept)` even though the returned file is now 8-bit. The comment in `recompress_sixteen_bit` explicitly acknowledges that such a picture "comes out at eight". The check should be on `&r.data`. Low severity, but it is a new inaccuracy introduced by this diff and happens for a common class of 16-bit inputs.

### 5. `is_sixteen_bit` is a header sniff, not validation, though decodable files do not disagree
**Trigger for a false positive:** signature + four bytes that are not length 13 + `IHDR` + padding with byte 24 equal to 16 (including an invalid combination such as bit depth 16 with colour type 3).

`is_sixteen_bit` checks only the signature, bytes 12..16 and byte 24. It does not check the `IHDR` length field, `IHDR` length 13, CRC, or colour-type/bit-depth validity. It cannot panic (all accesses are `get`/`starts_with`), and a false positive just sends a malformed file into `recompress_sixteen_bit`, which fails in `decode_limited` just as the 8-bit path would. There is no fallback between paths.

For any valid PNG, `IHDR` is first and its bit depth is byte 24, so there is no false negative. I found no decodable input where the two disagree: the image/png decoder reads the same IHDR bit depth, and it does not silently strip 16-bit output to 8-bit or promote 8-bit output to 16-bit. A 16-bit header with an invalid colour type is rejected. The reverse disagreement would require a malformed file the decoder rejects. `is_sixteen_bit` is therefore sound as a cheap prefilter for well-formed inputs, but not a validator; if it is public API, callers should not treat it as one.

## Question 2: oxipng's effect on 16-bit pixels

At presets 1 and 4, called through `Options::from_preset`, **no option that changes a displayed sample value is enabled**:

- **`optimize_alpha`** is the option that alters sample values: it rewrites the colour channels of fully transparent pixels to improve compression. It is off by default and is not enabled by `from_preset(1)` or `from_preset(4)`; it requires the explicit option (and the top preset / `--alpha`). So the hidden RGB of alpha-zero pixels is preserved here.
- **`bit_depth_reduction`** is enabled by default and can rewrite a 16-bit PNG as 8-bit, but only when every sample is exactly representable as 8-bit (all low/high bytes agree). It does not alter the displayed values; it just stores them in fewer bits. It also does not turn a genuinely 16-bit image into an 8-bit approximation.
- **`color_type_reduction` / greyscale reduction** are enabled by default. They can remove unused alpha, change RGB to greyscale when R = G = B, and similar representation changes. They do not change displayed values, but they are what creates the `iCCP` mismatch in finding 2.
- **`palette_reduction`** is enabled by default, but can create a palette only when the colours and alpha map exactly into the 8-bit palette/tRNS form (and, for a 16-bit source, only after an exact 16→8 reduction). It is lossless with respect to displayed values.
- Interlacing, filters and deflate settings only change representation/compression.

So: no sample-value change from presets 1 or 4 as used here; only representation reduction, with the profile-mismatch side effect. The test fixture is also never fully transparent, so even if `optimize_alpha` were enabled it would not be exercised.

## Question 5: APNG summary

The 16-bit path decodes the default frame, re-encodes one still, and drops `acTL`/`fcTL`/`fdAT`; the result is labelled lossless. The 8-bit path did exactly the same before this diff. The APNG's first/default frame pixels are preserved, but the animation is not.

## Question 6: test gaps and circularity

Not circular in the important place: the fixture's expected `samples` are built from the formula, and the fixture is decoded independently to check that formula. The `chunk`/`crc32` helper under test is used to build the fixture, but decoding it and the separate hard-coded IEND CRC test validate the checksum.

Problems:

- `a_sixteen_bit_png_made_smaller_is_still_sixteen_bit` only checks dimensions and `is_sixteen_bit(&out.data)` — the production predicate under test. It never checks sample values or precision. If resizing truncated to 8-bit and the encoder still wrote a 16-bit header (or the lower bits were otherwise lost), the test would still pass. It cannot fail for the precision loss its name suggests it tests. It also has no `eXIf`, so 16-bit orientation is untested.
- `a_sixteen_bit_png_keeps_every_sample_in_every_mode` only uses `Effort::Quick`; preset 4 (`Effort::Thorough`) is never exercised. Its "every mode" claim does not include Thorough.
- The single fixture is RGBA16 with alpha values between about 65285 and 65535: never zero, never fully transparent, and varying enough to prevent colour-type reduction. There are no tests for 16-bit RGB, grayscale, grey+alpha, `tRNS`, interlaced, `iCCP`/`gAMA`/`cHRM`/`sRGB`/`cICP` carrying, `bKGD`, `eXIf` orientation, APNG, malformed headers, or `is_sixteen_bit`'s header-length/CRC assumptions.
- The colour-chunk restore step in `recompress_sixteen_bit` is not tested at all: no fixture has any colour chunks, let alone a colour-type change between input and output.
- Using `is_sixteen_bit(&out.data)` as the bit-depth oracle in the resize test means a bug in `is_sixteen_bit` is invisible there (the first test's sample comparison would mostly catch an 8-bit output, but the resize test alone would not).
