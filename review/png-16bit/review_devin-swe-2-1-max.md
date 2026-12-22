I read both files. The corpus result is believable — for ordinary static files the decoded pixels can round-trip exactly — but pixel equality does not cover the defects below.

## Findings, ranked by expected impact

### 1. A 16-bit APNG becomes a still image

Trigger: a valid 16-bit APNG, colour type 6, with `acTL` declaring two frames and `fcTL`/`fdAT` data for two different full-frame images, compressed poorly enough that the result is smaller.

`recompress_sixteen_bit` decodes with the still-image decoder, re-encodes one `ImageBuffer`, and writes one ordinary PNG. No `acTL`, `fcTL`, or `fdAT` chunk can survive. The still retained is the initial/default image returned by the decoder; when the default image is not part of the animation, that is not necessarily the first animation frame. [png.rs.txt:316-334](file:///Users/bemeadows/Projects/.lanes/council-png-16bit-160432-71602/png.rs.txt#L316-L334)

This is especially inconsistent because `strip_png` explicitly treats animation frames as picture data rather than metadata: its comment says dropping them “leaves a still image and calls it unchanged”. [png.rs.txt:442-453](file:///Users/bemeadows/Projects/.lanes/council-png-16bit-160432-71602/png.rs.txt#L442-L453)

The old 8-bit re-encode path did the same thing: it also decoded one still image and discarded the animation. Before this change a 16-bit APNG additionally lost precision and could be quantized. So animation loss is not new, but the new path preserves it.

### 2. An RGB ICC profile can be reattached to a grayscale PNG

Trigger: a poorly compressed valid 16-bit truecolour PNG, colour type 2, containing only neutral pixels, for example every pixel `(0x1234, 0x1234, 0x1234)`, with a valid RGB ICC profile in `iCCP` — a linear-light RGB profile makes the visible consequence large.

The path always encodes RGBA. oxipng sees that the three colour channels are equal and reduces the image to grayscale or grayscale-alpha; if the added alpha channel is all opaque it can then be removed. Squint subsequently inserts the source’s RGB `iCCP` verbatim. [png.rs.txt:322-330](file:///Users/bemeadows/Projects/.lanes/council-png-16bit-160432-71602/png.rs.txt#L322-L330)

That output is not valid PNG colour metadata: PNG requires an RGB ICC profile for colour types 2, 3 and 6, but a grayscale ICC profile for colour types 0 and 4. libpng-class readers warn and ignore such a profile; others may apply it differently. Since the source profile was valid and was applied to the source, the displayed grey ramp can change.

The reverse shape is also possible when evaluation chooses indexed output: a byte-duplicable 16-bit grayscale file with few distinct shades and a grayscale ICC profile can become a colour-type-3 palette PNG, which requires an RGB profile.

This defect is not new. The existing 8-bit path has the same ordering — encode RGBA, let oxipng reduce the colour type, then blindly reinsert the source colour chunks. [png.rs.txt:276-283](file:///Users/bemeadows/Projects/.lanes/council-png-16bit-160432-71602/png.rs.txt#L276-L283) Indeed, before this change 16-bit inputs took that path too.

### 3. “Recompressed, never colour-reduced” is only true in the quantization sense

If “colour-reduced” means imagequant quantization, the bypass does hold. If it means the colour type and channel layout are not reduced, it is false.

Concrete examples:

- The neutral RGB16 file above comes back grayscale or grayscale-alpha.
- A 16-bit RGBA file whose alpha is everywhere `0xffff` can come back without an alpha channel.
- A 16-bit file in which every sample is byte-duplicable (`v = n * 257`) can come back as an 8-bit file.
- If that byte-duplicable image has at most 256 distinct colours, oxipng can additionally make it indexed/palette-based.

These transformations are intended to be value-exact when decoded, so I am not counting them as decoded-pixel corruption. But they are observable to editors, scientific consumers, and anything relying on channel layout — and, as above, the reinserted profile may no longer be valid.

### 4. Display-affecting ancillary data is dropped: `bKGD`, and HDR luminance metadata

Trigger for `bKGD`: a poorly compressed 16-bit RGBA PNG, or RGB16 PNG with `tRNS`, containing transparent pixels and a `bKGD` chunk specifying a red background.

The output preserves the transparency but not `bKGD`. A viewer that honours the PNG background guidance composites the source against red and the output against its own default. Web browsers generally override `bKGD`, so the practical impact is viewer-dependent, but it is a real display difference in the PNG model.

Only `iCCP`, `sRGB`, `gAMA`, `cHRM`, and `cICP` are carried. [png.rs.txt:152-171](file:///Users/bemeadows/Projects/.lanes/council-png-16bit-160432-71602/png.rs.txt#L152-L171) Thus a BT.2100-style HDR PNG keeps its `cICP` transfer signalling but loses `mDCV` and `cLLI`; tone-mapping decisions can change on HDR renderers that use those chunks.

### 5. `sBIT` precision information is lost

Trigger: a 16-bit grayscale or RGB PNG whose samples are 12-bit source data scaled into 16 bits, with `sBIT` recording 12 significant bits.

The output drops `sBIT`. Ordinary display normally uses the stored full-range samples and is unchanged, but a scientific or archival consumer can no longer recover or even know the original precision. If the consumer rescales according to `sBIT`, its interpretation changes. This is not just provenance metadata in the way a text comment is.

This also happened in the existing 8-bit path.

### 6. Adam7 interlacing is removed

Trigger: a valid 16-bit PNG with IHDR interlace byte 1.

The decoder deinterlaces it, the `image` encoder writes a non-interlaced PNG, and current oxipng defaults also force interlacing off. Final pixels are unchanged, but progressive display during loading is lost. I would call this a display-behaviour change, not final-image corruption.

### 7. The UI can say “16-bit kept” when the output is 8-bit

The status label is chosen by testing the input bytes. [change.diff:9-14](file:///Users/bemeadows/Projects/.lanes/council-png-16bit-160432-71602/change.diff#L9-L14) But oxipng may exactly reduce the output to 8 bits when every 16-bit sample is byte-duplicable, a possibility the implementation comment itself acknowledges. [png.rs.txt:308-315](file:///Users/bemeadows/Projects/.lanes/council-png-16bit-160432-71602/png.rs.txt#L308-L315) The file is not corrupt, but the label is false for that case.

## oxipng at presets 1 and 4

As called through `Options::from_preset(1)` and `from_preset(4)`: [png.rs.txt:210-218](file:///Users/bemeadows/Projects/.lanes/council-png-16bit-160432-71602/png.rs.txt#L210-L218)

- `optimize_alpha` is false. Neither preset enables it. Therefore oxipng does not zero or otherwise rewrite the colour channels of fully transparent pixels.
- `scale_16` is false. Neither preset enables it. Therefore oxipng does not perform the lossy scaled 16-to-8 conversion.
- `bit_depth_reduction` is true. It reduces 16 bits to 8 only when every byte pair has equal high and low bytes — `0x0101` becomes `0x01`, which is exactly invertible in PNG sample scaling.
- `color_type_reduction`, `grayscale_reduction`, and `palette_reduction` are true. These can remove opaque alpha, convert exactly neutral RGB to grayscale, convert indexed images back to channels, or create a palette from an image with at most 256 exact colours.
- Direct palette creation requires an 8-bit image, so for a 16-bit input it can happen only after the exact byte-duplicable 16-to-8 reduction.

So, interpreting “pixel value” as the decoded normalized sample value, oxipng as configured should not change it. Interpreting it as the literal integer stored in the file, bit-depth reduction does change the units, but without changing the decoded intensity.

## Colour-chunk validity after a colour-type change

The hard violation is `iCCP`: its profile colour space must match the grayscale/colour class of the final PNG. The code does not inspect the embedded profile or the final IHDR before copying it.

The other chunks are not all equally invalid merely because grayscale/colour representation changed:

- `gAMA` is a transfer characteristic and is not channel-count keyed in the same way.
- `cHRM` remains syntactically permissible; for grayscale its white-point information is the part that matters.
- PNG’s treatment of `cICP` includes grayscale luminance transfer signalling, so the exact neutral-RGB-to-grayscale transformation is not the same clear-cut violation as RGB `iCCP`.
- Whether `sRGB` is meaningful on grayscale is contested among implementers; it is not as clean a violation as `iCCP`.

This problem already exists in the 8-bit path. It is not introduced by this diff.

## `is_sixteen_bit` robustness

`is_sixteen_bit` reads the correct byte for a conforming PNG: signature bytes 0–7, first-chunk type at 12–15, IHDR data at 16, bit depth at 24. [png.rs.txt:302-306](file:///Users/bemeadows/Projects/.lanes/council-png-16bit-160432-71602/png.rs.txt#L302-L306)

It is not a PNG validator. It does not check:

- that the IHDR length is 13;
- the IHDR CRC;
- width/height validity;
- compression, filter, or interlace-method validity;
- whether the colour type permits depth 16.

Nevertheless, I did not find an accepted input where the two paths disagree. Malformed length/combination cases are rejected by the PNG decoder before either branch emits anything. The closest hostile case — depth 16 with indexed colour type 3 — is an invalid combination and is rejected. The decoder transformation used by `image` preserves 16-bit samples; it does not silently strip them to 8, and there is no transformation that would turn a valid 8-bit input into a 16-bit decoded image.

So: unsound as a validator, adequate as a routing hint for files the decoder actually accepts.

## `tRNS`

I found no static-image compositing loss for valid `tRNS` input when no resize is requested. The PNG decoder expands grayscale/RGB `tRNS` into an alpha channel at the original bit depth, and the original colour samples are retained. Since oxipng alpha optimization is off, fully transparent pixels’ hidden colour values are not normalized away.

The representation does change: a `tRNS`-encoded file generally comes back with an explicit alpha channel or, after exact reductions, possibly another equivalent representation. That is not a displayed-pixel loss by itself.

## Tests

No added test is literally incapable of failing, but two important weaknesses are present:

1. `is_sixteen_bit` is used as its own oracle in the new tests. In the first test, the independent comparison against the original sample vector largely compensates. In the resize test it does not: that test checks only dimensions plus the production predicate. [png.rs.txt:598-605](file:///Users/bemeadows/Projects/.lanes/council-png-16bit-160432-71602/png.rs.txt#L598-L605) An implementation that decoded to 8 bits, resized at 8 bits, and then re-expanded to 16-bit output would pass. It therefore cannot fail for precisely the defect it is meant to exclude.

2. The fixture is only colour type 6, with near-opaque alpha throughout. It does not cover grayscale, RGB without alpha, `tRNS`, zero-alpha hidden colours, byte-duplicable samples, palette conversion, interlacing, APNG, colour profiles, `sBIT`, `bKGD`, or `Effort::Thorough`. The quality-mode case also does not assert that the score is absent or that the target was bypassed.

Two nearby pre-existing tests have similar oracle problems:

- The strip test computes the expected `eXIf` payload with `crate::metadata::orientation_tiff`, the same production function used to write it. Consistently malformed output passes. [png.rs.txt:515-524](file:///Users/bemeadows/Projects/.lanes/council-png-16bit-160432-71602/png.rs.txt#L515-L524)
- The re-encoded-orientation test checks only dimensions, not the transformed pixel positions, so a wrong rotation direction or transposition can pass. [png.rs.txt:526-539](file:///Users/bemeadows/Projects/.lanes/council-png-16bit-160432-71602/png.rs.txt#L526-L539)

## Where I found nothing

- Apart from the explicitly requested `max_dimension` resampling, I found no valid static 16-bit input whose decoded sample values are unintentionally altered by this path as oxipng is currently configured.
- I found no valid static `tRNS` case whose compositing is lost.
- I found no accepted malformed-header case where the header predicate and decoder disagree about the decoded bit depth.

Scope decisions I made: resize-induced sample changes were treated as intentional mode behaviour, and “same sample” above means the decoded normalized sample rather than the literal storage width or colour-type representation.
