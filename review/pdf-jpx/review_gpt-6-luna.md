## 1. JP2 files that can render differently

**Yes.** `jp2_plain_header` does not inspect the codestream for a component-registration (`CRG`) marker; `decode_jpx` checks only the decoded planes’ dimensions and sampling. Those checks do not establish that the planes have the same spatial registration a PDF reader uses.

A concrete trigger is an otherwise ordinary JP2 with:

- A signature box, one `ftyp`, one `jp2h` containing an 8-bit, three-component `ihdr` and enumerated sRGB `colr`, and one `jp2c`.
- A valid codestream with three unsigned 8-bit, full-resolution components, plus a `CRG` marker (`FF63`) registering one component at a nonzero offset, for example `Xcrg = 0x8000`, `Ycrg = 0` for component 1, with zero offsets for the others.
- A PDF image dictionary with matching dimensions, `/ColorSpace /DeviceRGB`, and `/Filter /JPXDecode`, with no excluded dictionary entries.

The header checks accept this structure, and its decoded planes can satisfy the checks at `changes.diff.txt:93-101`. A decoder that ignores or handles `CRG` differently from a PDF reader that applies the registration can produce differently aligned channels. The JPEG output interleaves samples at the same pixel positions (`changes.diff.txt:104-114`), so it cannot preserve a component offset unless the decoder has already represented that registration correctly. The code does not establish that equivalence.

## 2. Claim about component values

**Not sound as stated.** A present PDF `/ColorSpace` and an enumerated sRGB or greyscale JP2 `colr` do not, by themselves, prove that the decoder’s returned planes are exactly the samples a PDF reader will use.

- **MCT:** The codestream can specify a multiple-component transform. Its inverse must be applied correctly before samples are interpreted through the PDF color space. The code calls `decode_native_components()` and assumes the result is post-transform, but the shown code does not verify that behavior (`changes.diff.txt:89-90, 81-84`).
- **SIZ precision and sign:** The JP2 `ihdr` check is not a check of the codestream’s SIZ marker. The subsequent plane checks for eight-bit unsigned samples are useful (`changes.diff.txt:93-101`), but they rely on the decoder’s reported plane properties being faithful to the codestream.
- **CRG:** Component registration is not checked, as described above. Full-size planes with `(1, 1)` sampling do not rule out registration offsets.
- **ROI:** Region-of-interest coding does not, by itself, change the component interpretation; a conforming decoder restores the decoded samples. It is not the main concern here. Decoder support or errors still need to be handled safely.

The output can be equivalent only if the decoder’s transform and registration behavior matches the PDF reader’s behavior for the accepted codestreams. The code does not demonstrate that.

## 3. Hostile-file safety

**I find no definite integer overflow or out-of-range access in the shown code under the stated pixel limit**, assuming `jp2_box` validates its returned ranges. With at most 250,000,000 pixels, `width * height * 3` is at most 750,000,000 bytes, which fits even a 32-bit `usize` (`changes.diff.txt:93-114`). The visible fixed-offset accesses in `jp2_plain_header` are guarded by the relevant box-length checks (`changes.diff.txt:174-183`).

There is a substantial bounded-allocation risk: `Vec::with_capacity` can request up to 750 MB just for the interleaved output, in addition to decoder storage (`changes.diff.txt:104`). A valid 5000-by-50000 RGB input is a concrete case at that upper bound. Allocation failure may terminate the process; this is not an unbounded allocation, but the code does not provide a smaller resource limit.

I cannot certify the decoder’s hostile-input behavior from this diff: `j2k::J2kDecoder::new` and `decode_native_components` are called without an explicit limit or panic boundary (`changes.diff.txt:89-90`), and the crate implementation is not among the attached files. Thus I find no definite line-level panic or overflow in the shown code, but the diff alone does not establish the claim that malformed codestreams cannot panic or allocate excessively inside the decoder.

## 4. Effect of removing `JPXDecode` from the untouchable-filter list

**I find no separate behavior change shown beyond re-encoding eligibility.** The predicate change is at `changes.diff.txt:41-52`; the new JPX branch handles eligible streams at `changes.diff.txt:59-67`. The added Strip test asserts that Strip leaves the JPX stream content and filter alone (`changes.diff.txt:434-443`). The supplied diff shows no independent Strip-path change caused by removing the filter from that predicate.

## 5. Test coverage gaps by rule number

The added tests do not cover several numbered rules:

- **Rule 6:** They test several forbidden boxes, but do not test the required file-type box. The parser accepts `ftyp` without counting or validating it (`changes.diff.txt:159-164`), and there is no fixture for a missing or duplicate `ftyp`.
- **Rule 10:** The tests do not exercise decoder outputs with alpha, subsampling, non-full plane dimensions, signed samples, or a plane length inconsistent with `width * height`; those are checks in `changes.diff.txt:93-101`.
- **Rule 12:** There is no test for MCT or CRG behavior, despite the assumption that native decoder samples match the PDF reader’s interpretation (`changes.diff.txt:81-84`).
- **Rule 14:** The success tests check filter, color space, bit depth, and `/SMaskInData`, but do not assert that the rewritten dictionary’s `/Width` and `/Height` are correct (`changes.diff.txt:318-321, 335-342`).

These are gaps in the added JPX tests; the diff does not establish whether pre-existing generic tests cover some related dictionary behavior.

## 6. Other defect

**The parser does not enforce Rule 6’s required file-type box.** At `changes.diff.txt:161`, every `ftyp` is accepted, but there is no flag or count requiring one. A duplicate is accepted for the same reason.

Concrete trigger: a JP2-like stream with a valid signature, `jp2h` and `jp2c` boxes, but **no `ftyp` box**, using the matching dimensions and sRGB dictionary described above. `jp2_plain_header` can accept it and the re-encode path can rewrite it, contrary to Rule 6 (`rule.md:15`). A duplicate or empty `ftyp` is also not rejected.
