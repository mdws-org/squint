# Review brief: JPEG 2000 pictures inside a PDF

Do not edit any files. Run nothing. Write nothing. Read the files listed if you have a file tool, and answer in your final message.

## The project

Squint is an image-shrinking tool: a Rust engine with a Mac app and a command line. Given a PDF, its two shrink modes re-encode the pictures inside as JPEG and leave the text and structure alone. Its rule throughout is that a picture is rewritten only when the result draws the same thing in every reader; anything it cannot vouch for keeps the bytes it arrived with. A third mode, Strip, removes metadata and never touches pixels.

## What it does now

Until this change, a picture stored under the `JPXDecode` filter (JPEG 2000) was always left alone, because nothing in the tree decoded JPEG 2000. This change adds the `j2k` crate (0.15, pure Rust) and decodes such a picture to RGB, passes it through the existing JPEG encode path, and writes it back under `DCTDecode`, when the conditions in `rule.md` hold. The decode takes the decoder's native component planes with no colour conversion, on the reasoning that a PDF reader interprets the components through the dictionary's `/ColorSpace`.

Measured on ten scanned PDFs holding 193 JPEG 2000 pictures: a 16.9 MB thirty-page scan comes out at 6.7 MB; each rewritten picture, decoded by pdfium from the original and from the output, differs by a mean of 2 to 5 levels with no channel-average shift above 0.5.

## Files

1. `rule.md`: the rule, written before the code.
2. `changes.diff.txt`: the diff against main (`core/src/pdf.rs` including tests, `Cargo.toml`, README).

## Questions

1. Is there a JP2 file that passes `jp2_plain_header` and the dictionary checks, yet that a mainstream PDF reader (pdf.js, PDFium, Poppler, Acrobat, Apple Preview) would draw differently from the JPEG this writes? Give the concrete file structure.
2. Is the claim sound that, with `/ColorSpace` present in the dictionary and an enumerated sRGB or greyscale `colr`, the decoder's component values are what a reader uses? Consider the codestream's multiple-component transform, component precision and sign in the SIZ marker, component registration (CRG), and region of interest.
3. Does anything in `decode_jpx` or `jp2_plain_header` panic, overflow, index out of range, or allocate without bound on a hostile file? `width * height` is at most 250,000,000 where `decode_jpx` is called.
4. Does removing `JPXDecode` from `is_untouchable_filter` change behaviour anywhere other than the re-encode loop?
5. Do the tests fail to cover any numbered rule in `rule.md`? Name the rule.
6. Any other defect, with the line and an input that triggers it.

Give each finding a line reference and a concrete triggering input. Say plainly when you find nothing for a question.
