# JPEG 2000 in a PDF: review round 1

## Reviewers

| Reviewer | Route | Saw | Reply |
|---|---|---|---|
| Gemini | agyx | brief, rule, diff | 14.3 KB |
| GPT-6 Luna | Kagi | brief, rule, diff | 6.4 KB |
| DeepSeek V4.1 Flash | ccx | brief, rule, diff | 8.8 KB |
| SWE-2.1 | Devin | brief, rule, diff | not arrived when this was written |
| Blind reviewer | fresh agent | the commit and the source tree | report |
| Rule-to-test reader | fresh agent | the rule and the tests only | table |

## Fixed

Each was reproduced by a test fixture that the change at the time re-encoded, or read in source.

1. **A file with no file type box, two of them, or a `jpx ` brand was accepted** (all four model reviewers). The file type box must now be the second box and carry the `jp2 ` brand.
2. **Box order was not checked** (Gemini, DeepSeek, blind reviewer). `jp2h` must come before `jp2c`, and `ihdr` must be the first box of `jp2h`.
3. **A picture under an `ICCBased` dictionary space was re-encoded** (Gemini, DeepSeek). The file names sRGB itself; a reader that went by the file would draw the output, which keeps only the profile, in other colours. Such a picture is now left alone. Cost on the ten test scans: none.
4. **A component registration marker (CRG) was not looked for** (Luna, DeepSeek, Gemini). The decoder accepts such a file and returns unshifted planes; the picture is now left alone.
5. **The codestream's own header was not read** (DeepSeek, Gemini). It must now give the same size at the origin, capabilities within the first part of the standard, and the same eight-bit, unsigned, unsubsampled components.
6. **A panic inside the decoder would have stopped the whole document** (blind reviewer, Luna). The decode runs inside `catch_unwind`.
7. **The interleaved buffer was allocated infallibly** (Gemini, DeepSeek). It is reserved with `try_reserve_exact`.
8. **Tests did not assert the written width and height, a height mismatch, or a filter written as an array** (rule-to-test reader, Luna, DeepSeek). Added.
9. **Rules 1 and 2 are judged after the metadata pass**, which stores a picture found under a filter chain bare (blind reviewer). The pixels are the same either way and a JPEG behaves the same; the rule now says so.

## Not taken

- **Region of interest (RGN) markers.** The decoder implements max-shift ROI (it also encodes it); no input was produced that decodes wrongly.
- **`UnkC` set in `ihdr`.** All 193 scanner pictures measured set it alongside enumerated sRGB or greyscale, so refusing it would refuse every real file.
- **`PREC` and `APPROX` in `colr`, contents of `res `.** Ignored by readers for the enumerated method and for sizing.
- **`/SMaskInData` removed for every rewritten picture.** The key has no meaning outside JPEG 2000 data, and `reencodable` has already required it to be 0 or absent.

## Planted bugs

Each was applied to the code alone and the tests run. Caught: exchanged channels; `/DecodeParms` ignored; any enumerated colour space; any colour method; extra header boxes ignored; extra top-level boxes ignored; `/SMaskInData` kept; a bare codestream decoded; any dictionary colour space; any brand; `ihdr` anywhere; capabilities and origin ignored; registration allowed; component count ignored; file type box optional.

Not caught, because the decoder refuses the same files on its own: a second codestream box; a depth or size in the codestream that differs from the header; `jp2c` before `jp2h`; the SIZ component checks. Those rules are enforced twice and no test tells the two apart.

## Measured

Ten scanned PDFs, 193 JPEG 2000 pictures, Apple silicon. A 16.9 MB thirty-page scan: 6.7 MB in the fast mode (39 of 172 pictures re-encoded; the rest are below the smallest side the engine scores, or would grow), 10.5 MB at a quality target. Each re-encoded picture, decoded by pdfium from the original and from the output, differs by a mean of 2 to 5 levels, with no channel average moving more than 0.5.
