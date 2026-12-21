# Review brief: sixteen-bit PNGs are recompressed, never colour-reduced

Do not edit any files. Run nothing. Write nothing. Answer in your final message.

## The program

Squint is a macOS image optimizer (Rust engine). It promises that a re-encoded picture keeps its colour profile and loses its metadata. Its PNG path decodes to 8-bit RGBA, optionally reduces colours with imagequant (Fast mode at a fixed floor, Quality mode searched against a perceptual score), encodes a PNG, and runs oxipng. It never returns a file that is not smaller than the input. Email and Social modes also resize to a longest side (`max_dimension`).

## What it does now

A PNG whose header says 16 bits a sample takes a separate path in every mode (`recompress_sixteen_bit` in `png.rs.txt`): decode, resize if a longest side is given, convert to RGBA 16, apply the `eXIf` orientation to the pixels, encode a 16-bit PNG, run oxipng's lossless preset, put the source's colour chunks (`iCCP`, `sRGB`, `gAMA`, `cHRM`, `cICP`) back after `IHDR`. No score is computed. `change.diff` is the whole change; `png.rs.txt` is the file after it.

Checked so far: unit tests in the diff; 103 valid 16-bit files of the difftest-png corpus come back with identical 16-bit pixels by the suite's reference decoder in three modes.

## Questions

1. Is there any 16-bit PNG input for which this path changes a sample value, or changes how the picture is displayed (transparency via `tRNS`, grey vs colour, gamma or profile chunks no longer matching the pixel layout, `sBIT`, `bKGD`, interlacing, animation chunks)? Give a concrete file description for each.
2. Can oxipng at presets 1 or 4, as called here, change pixel values of a 16-bit image (alpha optimisation of fully transparent pixels, bit-depth or colour-type reduction, palette creation)? State which option does it and whether the default presets enable it.
3. Is carrying `iCCP`/`gAMA`/`cHRM`/`sRGB`/`cICP` verbatim still valid when oxipng changes the colour type (for example RGB to grey with an RGB ICC profile)? This also applies to the existing 8-bit path; say whether it is new here.
4. Is `is_sixteen_bit` sound against a malformed or hostile header, and can the two paths disagree (the header says 16, the decoder returns 8, or the reverse)?
5. An animated PNG (APNG) at 16 bits: what does this path do with it, and what did the 8-bit path do?
6. Anything in the tests that cannot fail, or that computes its expected value with the code under test.

Rank findings by expected impact. For each defect give the triggering input. Say plainly where you found nothing.

## Files to read (absolute paths)

- /Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/change.diff
- /Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt
