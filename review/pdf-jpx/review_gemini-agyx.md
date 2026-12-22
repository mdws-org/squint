Review based on [rule.md](rule.md) and [changes.diff.txt](changes.diff.txt) only. I did not run commands or inspect files outside those two (so `is_untouchable_filter` call sites, `jp2_box`, `JP2_DROP`, `filter_names`, `reencodable`, the JPEG encoder, and `j2k` 0.15 internals are outside what I could verify directly).

---

### 1. JP2 files that pass `jp2_plain_header` and dictionary checks yet can draw differently across PDF readers

1. **Non-sRGB (or non-RGB) 3-component `ICCBased` dictionary `/ColorSpace` paired with `colr = 16` (sRGB)** (`core/src/pdf.rs:374-383`, `rule.md:10,17,22`)
   - **Structure:** A plain 3-component 8-bit JP2 with `colr = [1, 0, 0, 0, 0, 0, 16]` (enumerated sRGB), inside a PDF image dictionary with `/ColorSpace [/ICCBased <stream with /N 3>]` whose ICC profile is Adobe RGB, Display P3, ProPhoto RGB, or even a non-RGB 3-channel space such as `Lab ` or `XYZ `.
   - **Why it diverges:** `rule.md` #9 rejects sYCC and embedded JP2 `colr` profiles specifically because readers disagree on whether the PDF dictionary's `/ColorSpace` overrides `colr`. The exact same disagreement occurs when `/ColorSpace` is a non-sRGB `ICCBased` profile and `colr` is enumerated sRGB: a reader that honors JP2 `colr` draws the original as sRGB, whereas the rewritten `DCTDecode` JPEG has no JP2 `colr` and is drawn strictly through the preserved `ICCBased` profile. If the 3-component profile is non-RGB (`Lab `, `XYZ `), the rewritten JPEG path also applies RGB→YCbCr conversion and chroma subsampling to non-RGB coordinates.

2. **Missing, duplicate, reordered, or non-`jp2 ` `ftyp`; out-of-order `jp2h`/`jp2c`/`ihdr`** (`core/src/pdf.rs:396-431`)
   - **Structure examples that all pass `jp2_plain_header`:**
     - No `ftyp` box at all: `[jP  ][jp2h (ihdr, colr)][jp2c]`. (Also violates `rule.md` #6, which requires *"a file type box"*.)
     - Duplicate `ftyp` boxes: `[jP  ][ftyp][ftyp][jp2h][jp2c]`.
     - `ftyp` with non-`jp2 ` brand/compatibility list: `[jP  ][ftyp ("jpx \0\0\0\0jpx ")][jp2h][jp2c]` (signals JPX Part 2, not JP2).
     - `jp2c` before `jp2h` (or `ftyp` after `jp2c`): `[jP  ][jp2c][jp2h][ftyp]`.
     - `colr` before `ihdr` inside `jp2h`: `[jP  ][ftyp][jp2h (colr, ihdr)][jp2c]`. ISO/IEC 15444-1 §I.5.3 requires `ihdr` to be the first box in `jp2h`.
   - **Why it diverges:** `j2k` may tolerate relaxed box presence/ordering while strict JP2 decoders reject the stream (drawing blank/error).

3. **`ihdr` with `UnkC = 1` (unknown colourspace) or `IPR = 1`** (`core/src/pdf.rs:417-424`)
   - **Structure:** Valid plain JP2 whose 14-byte `ihdr` ends with `[7, 7, 1, 0]` (`UnkC = 1`) or `[7, 7, 0, 1]` (`IPR = 1`).
   - **Why it diverges:** Only `body[10..12] == [7, 7]` (`BPC`, `C`) is checked; `body[12]` (`UnkC`) and `body[13]` (`IPR`) are ignored. `UnkC = 1` explicitly says the colourspace in `colr` is unknown/unreliable; readers that respect `UnkC` can treat the components differently than the rewritten sRGB/greyscale JPEG. (`IPR = 1` promises an `ipr ` box, which is rejected at top level.)

4. **JPX Part 2 codestream markers or non-zero canvas origin (`XOsiz`, `YOsiz`) inside `jp2c`** (`core/src/pdf.rs:396-409`, `332-346`)
   - **Structure:** A plain JP2 wrapper (even with `ftyp` brand `jpx `, since `ftyp` is unchecked) whose `jp2c` codestream contains:
     - `SIZ` with non-zero canvas offsets (`XOsiz = 10, YOsiz = 10, Xsiz = 138, Ysiz = 138`, so `Xsiz - XOsiz = 128` still matches `plane.dimensions()`), or
     - Part 2 extensions (e.g., `MCT`/`MCC`/`MCO` multi-component transform, or scaling-based `RGN` style 1).
   - **Why it diverges:** `jp2_plain_header` never inspects the codestream. If `j2k` ignores rather than rejects an unsupported Part 2 marker, or if readers differ on non-zero canvas offsets, pixel values/placement differ.

5. **Minor / spec-note:** `colr` ignores `body[1]` (`PREC`) and `body[2]` (`APPROX`) (`core/src/pdf.rs:425`), and `res ` body contents are unchecked (`core/src/pdf.rs:428`). Per ISO/IEC 15444-1 §I.5.3.3, `PREC`/`APPROX` are ignored when `METH = 1`, and PDF ignores `res ` for sizing, so these only affect unusually strict parsers. `JP2_DROP` (`core/src/pdf.rs:405`) also allows `asoc`, `lbl `, `nlst` (JPX Part 2 metadata boxes) per `rule.md` #6; their bodies are not inspected.

---

### 2. Is the native-component claim sound with `/ColorSpace` present and enumerated sRGB/greyscale `colr`?

**Partially sound — sound for standard Part 1 codestreams under matching RGB/greyscale `/ColorSpace`, with these caveats:**

- **Multiple-component transform (`COD` MCT flag):**
  - For 3-component Part 1 sRGB, inverse RCT (5/3) or ICT (9/7) converts internal decorrelated components back to R, G, B. If `j2k::J2kDecoder::decode_native_components()` applies inverse RCT/ICT and skips JP2-level colour conversion (as claimed at `core/src/pdf.rs:324-327`; unverified here without `j2k` source), those values match R, G, B.
  - Gaps: `jp2_plain_header` does not check for (a) **1-component codestreams with `MCT = 1`** (invalid per ISO/IEC 15444-1, handled inconsistently by readers), (b) **tile-header `COD` overrides** toggling `MCT`, or (c) **Part 2 `MCT`/`MCC`/`MCO` markers**.
  - On the PDF dictionary side, the claim does **not** hold reliably when `/ColorSpace` is a non-sRGB 3-component `ICCBased` profile while `colr` says sRGB (see Question 1 #1).

- **Component precision and sign (`SIZ` `Ssiz`):**
  - `decode_jpx` checks `bit_depth() == 8`, `!signed()`, `bytes_per_sample() == 1`, `sampling() == (1, 1)`, and `dimensions() == (width, height)` on every returned plane (`core/src/pdf.rs:336-344`).
  - That catches 16-bit, 12-bit, sub-8-bit, subsampled, and signed components **provided** `j2k` reports `SIZ` values faithfully without normalizing/clamping signed samples to unsigned `u8` (unverified without `j2k` source). For irreversible 9/7 ICT, small ±1 rounding/clamping differences between decoders are expected.

- **Component registration (`CRG` marker, `0xFF63`):**
  - Neither `jp2_plain_header` nor `decode_jpx` checks for `CRG`. In ISO/IEC 15444-1 §A.9.1, `CRG` records sub-pixel horizontal/vertical sample offsets per component; most PDF readers (including OpenJPEG-based PDFium and Poppler) ignore `CRG` and render unshifted planes, matching the rewritten JPEG. Any reader that *does* apply non-zero `CRG` offsets will shift channels relative to the rewritten JPEG.

- **Region of interest (`RGN` marker, `0xFF5E`):**
  - For **Part 1** max-shift ROI (`SPcod` shift `SPrgn`), `RGN` is inverted during coefficient decoding and yields the same full-frame, same-dimension component samples — it does **not** introduce a reader disagreement (assuming `j2k` implements max-shift `RGN` and does not silently skip it, which would leave ROI coefficients shifted and blown out).
  - For **Part 2** scaling-based ROI, if `j2k` ignores the marker instead of returning an error, the decoded ROI values will be wrong.

---

### 3. Panics, overflow, out-of-bounds indexing, or unbounded allocation in `decode_jpx` / `jp2_plain_header`

Given `width * height <= 250_000_000`:

- **No arithmetic overflow** in `decode_jpx` (`width * height` ≤ 250M; `width * height * 3` ≤ 750M, fits in `u32` and `usize`).
- **No out-of-bounds indexing in the diff's code itself:**
  - `ihdr` indexing is guarded by `body.len() == 14` (`core/src/pdf.rs:417-423`).
  - `colr` indexing is guarded by `body.len() == 7` (`core/src/pdf.rs:425-426`).
  - `decode_jpx` plane slicing/zipping is guarded by `planes.len() != components`, `whole` checking `plane.data().len() == width * height`, and `_ => return None` (`core/src/pdf.rs:342-355`).
  - `jp2_plain_header` does zero heap allocations and no recursion.
- **Infallible large allocation (OOM abort) in `decode_jpx`** (`core/src/pdf.rs:347`):
  - `let mut rgb = Vec::with_capacity(width * height * 3);` allocates up to **750,000,000 bytes (~715 MiB)** *while* `j2k`'s decoded component planes are still live (another 250–750 MiB, plus whatever `Image::from_rgb8` allocates at line 357).
  - Trigger: a small, highly compressed JP2 (e.g., solid/near-solid `15811 × 15811` or `250000000 × 1`) that stays under `j2k`'s memory limit. Because `Vec::with_capacity` is infallible, OOM aborts the process rather than returning `None` (contrary to `rule.md` #11's intent). Using `try_reserve_exact` avoids this.
- **No early exit / theoretical `i32` overflow on `codestreams`** (`core/src/pdf.rs:396,403`):
  - `codestreams` is inferred as `i32` and incremented for every `jp2c` box without returning early once `codestreams > 1`. A hostile stream filled with empty 8-byte `jp2c` boxes forces a full linear scan (overflow itself requires >16 GiB).
- **Unverified external boundaries (not in diff):**
  - `jp2_box` (`core/src/pdf.rs:392,399,413`) must guarantee `body.start <= body.end <= buf.len()` and `body.end > at`, or `jp2_plain_header` can panic on slicing or loop forever.
  - `j2k` 0.15 internals (`decode_jpx`, `core/src/pdf.rs:332-333`) cannot be audited for panics, stack overflow, or excessive allocation on hostile codestreams from the diff.

---

### 4. Does removing `JPXDecode` from `is_untouchable_filter` change behaviour outside the re-encode loop?

**Cannot be verified from the provided files.** [changes.diff.txt](changes.diff.txt) contains only the definition of `is_untouchable_filter` (`core/src/pdf.rs:152-154`) and its unit test (`core/src/pdf.rs:4496-4505`), with no call sites shown, and the full `core/src/pdf.rs` is not in the review directory. Any caller outside the re-encode loop (e.g. `reencodable`, Strip, downsampling, skip accounting) now receives `false` instead of `true` for `JPXDecode`; every call site of `is_untouchable_filter` must be inspected in the full repo to confirm.

---

### 5. Numbered rules in `rule.md` not covered by the tests

- **Rule 1:** Neither a one-element array `/Filter [/JPXDecode]` (positive) nor a multi-filter array such as `/Filter [/FlateDecode /JPXDecode]` (negative; `bare` check at `core/src/pdf.rs:290`) is tested.
- **Rule 3:** Only `/SMaskInData` (absent, `0`, `1`) is tested for `JPXDecode`. `/Decode`, `/ImageMask`, colour-key `/Mask`, soft mask with `/Matte`, inline abbreviations, and `/SMaskInData` values other than `0`/`1` are not tested on a `JPXDecode` stream.
- **Rule 5:** Missing `/Width` or `/Height`, sides below the smallest scored size, and `width * height > MAX_PIXELS` are not tested for `JPXDecode`.
- **Rule 6:** Missing/corrupt `jP  ` signature box (other than bare codestream), **missing `ftyp`**, **missing `jp2h`**, **duplicate `jp2h`**, and **zero `jp2c`** are not tested. On the positive side, only `xml ` is tested among the allowed metadata boxes (`uuid`, `uinf`, `jp2i`, `free`, `asoc`, `lbl `, `nlst` are untested).
- **Rule 7:** `res ` inside `jp2h` (allowed), **`cmap`** inside `jp2h` (explicitly named in Rule 7), missing/duplicate `ihdr`, missing `colr`, and unknown box inside `jp2h` are not tested.
- **Rule 8:** **Height mismatch** (only width is tested), **wrong compression type** (`body[11] != 7`), **signed 8-bit `BPC`** (`0x87`), and wrong `ihdr` length (`!= 14`) are not tested.
- **Rule 9:** 3-component JP2 named greyscale (`17`), `colr` with `METH = 1` and wrong body length (`!= 7`), and `METH = 3` are not tested. In addition, `one_component_named_srgb` is paired with `DeviceRGB` rather than `DeviceGray` (see Question 6), so it does not actually isolate the Rule 9 `colr` mismatch for 1 component.
- **Rule 10:** Signed 8-bit codestream under an unsigned 8-bit `ihdr` (`!plane.signed()`), subsampled codestream (`plane.sampling() == (1, 1)`), codestream dimensions differing from `ihdr` (`plane.dimensions() == size`; `width_differs` is rejected earlier by `jp2_is_plain`), and `decoded.has_alpha()` are not tested.
- **Rule 11:** Decoder memory-limit rejection is not tested (only a truncated codestream is tested).
- **Rule 12:** Only `j2k::encode_j2k_lossless` defaults are tested — no lossy (9/7 ICT) codestream, and `a_jpeg_2000_picture_keeps_its_profile_and_may_carry_metadata` does not verify the decoded pixel values of its output.
- **Rule 13:** The **resolution cap** (downscaling) is not tested for `JPXDecode`; the test fixture places 128×128 in 612 pt (~15 dpi, well below `DEFAULT_MAX_DPI`).
- **Rule 14:** `a_jpeg_2000_picture_is_reencoded_as_a_jpeg_of_the_same_picture` never asserts the rewritten dictionary's `/Width` and `/Height` (only the decoded image's dimensions), and because no test downscales, updated dimensions are never tested. The greyscale test omits checks on `/Filter`, `/BitsPerComponent`, and `/SMaskInData`; the `ICCBased` test omits `/BitsPerComponent` and `/SMaskInData`.
- **Rule 15:** Untouched fixtures are tested only under `Mode::Fast` (not `Mode::Quality`), and no untouched fixture with a metadata box (e.g. `xml `) verifies that the codestream stays identical while only metadata is stripped.

---

### 6. Other defects

1. **`jp2_plain_header` violates `rule.md` #6 on `ftyp` requirement** (`core/src/pdf.rs:404`)
   - Input: `[jP  ][jp2h (ihdr, colr)][jp2c]` (no `ftyp` box) or `[jP  ][ftyp][ftyp][jp2h][jp2c]` (two `ftyp` boxes).
   - Both return `Some(...)` instead of `None`.

2. **`one_component_named_srgb` test masks the `colr` check** (`changes.diff.txt`, `untouched_jpx_fixtures`: `let one_named_srgb = Jp2 { colr: vec![1, 0, 0, 0, 0, 0, 16], ..Jp2::plain(1) }; add("one_component_named_srgb", &|_| rgb(), one_named_srgb.bytes());`)
   - Trigger/problem: Pairing a 1-component JP2 with `DeviceRGB` (3 components) causes `jp2_is_plain` (`core/src/pdf.rs:381`) to reject it on `count (1) != components (3)` regardless of `colr`. It would still pass if `JP2_GREYSCALE` were changed to `16`. It should use `DeviceGray` (and a separate fixture can pair 3 components with `colr = 17` under `DeviceRGB`).

3. **`codestreams` missing early exit** (`core/src/pdf.rs:396,403`)
   - Input: A JP2 containing multiple empty 8-byte `jp2c` boxes. Unlike `jp2h` (guarded by `if header.is_none()`), `jp2c` keeps scanning the whole file before rejecting at line 409.
