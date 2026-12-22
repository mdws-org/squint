I reviewed the supplied `rule.md` and `changes.diff.txt`. Line references for `core/src/pdf.rs` are new-file lines from the diff hunks.

## 1. A JP2 that passes the checks but can draw differently

Yes. The clearest is an `ICCBased` dictionary whose profile is not sRGB, combined with the required sRGB `colr`.

Concrete file:

- Image dictionary: `/Filter /JPXDecode`, `/Width 128`, `/Height 128`, `/BitsPerComponent 8`, `/ColorSpace [/ICCBased 5 0 R]`, where object 5 has `/N 3` and an ICC profile such as Display P3 or Adobe RGB.
- Stream: JP2 signature box; `ftyp` (`jp2 `); `jp2h` containing `ihdr` (128×128, Nc=3, BPC=7, C=7) and `colr` `[1, 0, 0, 0, 0, 0, 16]` (enumerated method, sRGB); `jp2c` containing a plain three-component 8-bit codestream.
- This passes `jp2_plain_header` and `jp2_is_plain`, and `decode_jpx` returns the three planes unchanged.
- The original JP2 says sRGB in its `colr`, while the PDF dictionary says the ICC profile. A reader that honours the JP2 colour specification draws the original as sRGB, but after the rewrite the JP2 `colr` is gone and the output JPEG has only the retained `/ICCBased` profile, so the same reader draws it through that profile. The comparison on the ten scanned PDFs does not catch this because it compares pdfium output to pdfium output, not reader against reader.

`rule.md:10` permits any `ICCBased` space over three components, and `rule.md:18` requires an enumerated sRGB `colr`; the rule never requires those two colour spaces to agree. The tests reproduce the combination without checking the profile (`a_jpeg_2000_picture_keeps_its_profile_and_may_carry_metadata`).

Two further files that pass the checks but rely on codestream features the new code never inspects:

- A codestream with a CRG marker giving a nonzero registration offset for one component. The planes still have full size and `(1,1)` sampling, so every check in `decode_jpx` passes. A reader that applies CRG and a decoder that ignores it will disagree.
- A codestream with an RGN (ROI max-shift) marker. If `j2k` 0.15 does not implement RGN and skips it, it still returns three 8-bit planes of the right size with garbage coefficients; the result passes all checks, while readers using a decoder that implements ROI draw the real picture.

## 2. Is the `/ColorSpace` + enumerated `colr` reasoning sound?

Not in general.

- **`ICCBased`:** as above, a three-component ICC profile need not be sRGB. The dictionary and `colr` disagree before conversion; the output resolves the disagreement in favour of the profile. For `DeviceRGB` and `DeviceGray`, the enumerated sRGB/greyscale agreement is much safer, but `ICCBased` is not equivalent.
- **Multiple-component transform:** the claim is sound only if `decode_native_components()` returns components *after* applying the inverse RCT/ICT named by the COD marker. The code itself performs no transform; it trusts that method. The success tests use `j2k`'s own encoder and do not explicitly test codestreams with MCT on and off, so a regression where MCT is not inverted would only surface if the encoder's default happens to enable it.
- **SIZ precision and sign:** the `ihdr` box is checked, not the codestream SIZ, so the two can disagree. `decode_jpx` catches this after decoding only if `plane.bit_depth()` and `plane.signed()` faithfully report the SIZ values. The checks at `core/src/pdf.rs:336-345` do cover per-plane precision and sign in that case, but only after the whole malicious codestream has been decoded.
- **CRG:** not inspected. Full-size, `(1,1)`-sampled planes can still have registration offsets. The code assumes pixel-aligned components; a CRG-bearing file is accepted.
- **ROI:** not inspected. The code assumes any supported ROI transform is undone perfectly by the decoder. There is no rejection of RGN or check that the decoder supports it.

## 3. Panics, overflow, indexing, unbounded allocation in `decode_jpx` / `jp2_plain_header`

No direct panic or arithmetic overflow is visible in the new code under the stated `width * height <= 250,000,000` invariant:

- `width * height` and `width * height * 3` are at most 750,000,000 on a 32-bit or larger `usize`.
- `u32::try_from(width)` and `height` are checked.
- `body[0]` is guarded by `body.len() == 7`; `body[10..12]` and `word(4)` are guarded by `body.len() == 14`.
- `data[first.clone()]` compares slices, so a short signature body produces `false`, not a panic, provided `jp2_box` itself returns an in-bounds range. `jp2_box` is unchanged and not supplied in the diff; every attacker-controlled box length goes through it, so it needs separate checking for unchecked length arithmetic.

There is, however, an important allocation issue:

- `jp2_plain_header` never looks into the `jp2c` box (`core/src/pdf.rs:393-436`). It checks only `ihdr`, which can be 64×64, while the codestream SIZ inside `jp2c` can say, for example, 65535×65535. `decode_jpx` calls `J2kDecoder::new` and `decode_native_components` at `core/src/pdf.rs:332-333` before comparing the returned planes with the dictionary at lines 336-345. The dictionary's `MAX_PIXELS` bound therefore does not bound what the decoder allocates for a small PDF image. Whether that is bounded at all depends on `j2k`'s default memory limit; even with a limit it permits a large amount of work per tiny image in a PDF.
- Even at the legitimate maximum, the JP2 path holds the decoder planes and the new `Vec::with_capacity(width * height * 3)` allocation at `core/src/pdf.rs:347` at the same time: roughly 1.5 GB for a 250-megapixel three-channel image before JPEG encoding. Allocation failure in `with_capacity` is not converted to `None`, so it does not satisfy “any decoder error leaves the picture alone” in an out-of-memory case.

## 4. Other effects of removing `JPXDecode` from `is_untouchable_filter`

In the supplied diff, the only non-test effect shown is that `JPXDecode` reaches the new arm of `decode_image` and the existing re-encode path; Strip is gated separately (`strip_does_not_reencode_a_jpeg_2000_picture`). I cannot see the unchanged call sites of `is_untouchable_filter` in this bundle, so if the full file has another caller — for example a counting or classification path — it will also start treating `JPXDecode` as ordinary; nothing in the diff shows or accounts for that.

## 5. Numbered rules not covered by tests

Several are untested or only partly covered:

- **Rule 1:** no test for the one-element-array form `[/JPXDecode]` or for a multi-filter array.
- **Rule 5:** no new test for a side below the minimum or for `width * height` exceeding `MAX_PIXELS`.
- **Rule 6:** no test for a missing `ftyp` or duplicate `ftyp`; the implementation currently accepts both.
- **Rule 8:** no test for compression type other than 7 or for a wrong `ihdr` height.
- **Rule 10:** no fixture for subsampled components, signed 8-bit SIZ samples, alpha, or a codestream whose own plane dimensions differ from `ihdr`.
- **Rule 11:** no test for the decoder's memory limit.
- **Rule 12:** no explicit test of codestreams with MCT enabled versus disabled.
- **Rule 13:** the smaller-output rule is covered, but the resolution cap on the JPX path is not specifically tested.
- **Rule 14:** the output dictionary checks do not verify that `/Width` and `/Height` are updated when the resolution cap changes them.
- **Rule 15:** no “left alone with metadata boxes present” fixture; the untouched fixtures contain no metadata to strip.

## 6. Other defects

- **Missing or duplicate `ftyp` accepted.** In `jp2_plain_header`, `b"ftyp" => {}` at `core/src/pdf.rs:406` neither requires an `ftyp` nor limits it to one, contrary to rule 6. Input: signature box followed directly by `jp2h` and `jp2c`, or two `ftyp` boxes with different brands, passes. A reader that requires a valid JP2 `ftyp` can reject the original while drawing the rewritten JPEG.
- **`ftyp` brand unchecked.** A file with major brand `jpx ` is accepted as a JP2. A JPX-branded codestream using Part 2 features can therefore pass the header checks even though the rule says only JP2.
- **`ihdr` UnkC and IPR bytes unchecked.** `jp2_plain_header` checks only bytes 10 and 11 (`core/src/pdf.rs:421`). Setting `UnkC` (byte 12) to 1 makes the JP2 colour specification officially unknown while the code still trusts the `colr`; readers may ignore the colour specification.
- **Box ordering unchecked.** `jp2h`, `jp2c`, and `ftyp` may appear in any order. A file with `jp2c` before `jp2h` passes, although strict readers may reject it.
- **`/SMaskInData` is removed for every rewritten image**, not only JPX (`core/src/pdf.rs:835-836`). Harmless for conforming PDFs because the key is JPX-specific, but the comment says it is about JPEG 2000 while the code applies it unconditionally.
