Here are the findings from reading [change.diff](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/change.diff) and [png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt), ranked by expected impact. (`Cargo.toml`/`Cargo.lock` and `lib.rs` are not in the review directory, so `oxipng`/`image` behaviour below reflects their standard documented defaults rather than verified pinned crate source in this folder.)

---

### Ranked Findings

#### 1. High — 16-bit APNGs are silently flattened to a single still frame (pre-existing, inherited)
- **Where:** `recompress_sixteen_bit` in [png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt#L316-L335); matches 8-bit `optimize_png_within` ([png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt#L261-L299)).
- **Triggering input:** Any valid 16-bit animated PNG (`acTL`, `fcTL`, `fdAT` chunks, 2+ frames).
- **Effect:** `crate::decode_limited(bytes)?` decodes only the static default image (`IDAT`). The encoder writes a single-frame PNG, and `PNG_COLOUR` ([png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt#L156)) does not include `acTL`, `fcTL`, or `fdAT`. Dropping subsequent frames makes the output much smaller, so the `optimized.len() >= bytes.len()` guard passes and replaces the animation with a still image (and `main.rs` prints `"lossless (16-bit kept)"`).
- **vs. 8-bit path:** Identical bug. `strip_png` already guards against this via `PNG_KEEP` ([png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt#L440-L445)), while neither re-encoding path checks for `acTL`/`fdAT`.

#### 2. High — Verbatim `iCCP` and `cICP` become spec-invalid when `oxipng` changes colour type (pre-existing, inherited)
- **Where:** `recompress_sixteen_bit` ([png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt#L328-L330)) and `optimize_png_within` ([png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt#L281-L284)), calling `with_colour_chunks` ([png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt#L173-L194)).
- **Triggering inputs:**
  - **RGB/RGBA → Grayscale (`iCCP`):** A 16-bit RGB (CT 2) or RGBA (CT 6) PNG with an **RGB `iCCP` profile** (e.g., Display P3, Adobe RGB, ProPhoto RGB, linear RGB) where every pixel has `R == G == B` (monochrome photo or gray UI asset). `oxipng` reduces it to CT 0/4 (grayscale), and `with_colour_chunks` re-attaches the RGB ICC profile. Per the PNG spec (§11.3.3.3), CT 0/4 requires a `GRAY` profile; colour-managed decoders may reject/ignore the mismatched profile and fall back to untagged sRGB (visibly shifting midtones for non-sRGB TRCs), or strict decoders may error.
  - **RGB/RGBA → Grayscale (`cICP`):** A 16-bit achromatic HDR PNG (CT 2/6) carrying `cICP` (e.g., BT.2020 + PQ/HLG). `oxipng` reduces it to CT 0/4 and `with_colour_chunks` re-attaches `cICP`. Per PNG 3rd Ed. §11.3.2.6, `cICP` is defined for RGB colour types (2, 3, 6), not grayscale (0, 4); decoders that ignore `cICP` on grayscale render HDR PQ/HLG as SDR gamma.
  - **Grayscale+Alpha → Indexed (`GRAY` `iCCP`):** A 16-bit CT 4 PNG with a `GRAY` `iCCP` profile whose samples are all 8-bit-exact (`v % 257 == 0`) and has few enough unique `(gray, alpha)` pairs that `oxipng` picks CT 3 (`PLTE` + `tRNS`). CT 3 requires an `RGB ` ICC profile, not `GRAY`.
- **Other chunks in `PNG_COLOUR`:** `sRGB`, `gAMA`, and `cHRM` remain valid across colour types 0, 2, 3, 4, and 6 (for `cHRM` on CT 0/4, primaries are unused while the white point still applies).
- **vs. 8-bit path:** **Not new.** Both paths run `encode` → `oxipng` (presets 1/4) → `with_colour_chunks` verbatim. (The 8-bit path can also hit the `GRAY` `iCCP` → CT 3/2/6 mismatch when `imagequant` dithering introduces slight RGB differences.)

#### 3. Medium — Display/precision ancillary chunks are dropped (`bKGD`, `sBIT`, `mDCv`/`cLLi`, `pHYs`) (pre-existing, inherited)
- **Where:** `PNG_COLOUR` ([png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt#L156)) only carries `iCCP`, `sRGB`, `gAMA`, `cHRM`, and `cICP`. Sample values themselves are untouched, but display or precision metadata can change:
  - **Triggering input (`mDCv`/`cLLi`):** A 16-bit HDR10 PNG with `cICP` plus mastering display / content light level chunks (`mDCv`, `cLLi`). Those tone-mapping hints are lost.
  - **Triggering input (`bKGD`):** A 16-bit PNG with transparency (CT 4/6 or CT 0/2 + `tRNS`) and a `bKGD` chunk. Viewers that honour `bKGD` as the default matte behind transparent pixels show a different background.
  - **Triggering input (`pHYs` with non-square aspect ratio):** A 16-bit PNG with `pHYs` where `ppu_x != ppu_y`. Dropping it changes displayed aspect ratio in `pHYs`-aware viewers (and drops DPI metadata generally).
  - **Triggering input (`sBIT`):** A 16-bit PNG storing e.g. 10/12/14-bit sensor data with `sBIT`. Standard display scaling is unchanged (PNG samples are full-range 0..65535), but workflows relying on `sBIT` to recover original precision lose it.

#### 4. Low — CLI status label lies when an 8-bit-exact 16-bit PNG is reduced to 8 bits
- **Where:** [change.diff](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/change.diff#L9-L13) (`core/src/main.rs`).
- **Triggering input:** A 16-bit PNG whose samples are all multiples of 257 (`v % 257 == 0`, e.g., 8-bit artwork saved in a 16-bit container).
- **Effect:** `oxipng`'s `bit_depth_reduction` (enabled by presets 1 and 4) losslessly stores it at 8 bits, matching the doc comment on `recompress_sixteen_bit`. However, `main.rs` checks `png::is_sixteen_bit(&bytes)` (the **input**), not `&r.data` (the **output**), so it prints `"lossless (16-bit kept)"` for an 8-bit output.

#### 5. Low — Test gaps and one assertion relying on the helper under test
- **Where:** [change.diff](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/change.diff#L86-L145) / [png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt#L541-L605).
- **`a_sixteen_bit_png_made_smaller_is_still_sixteen_bit`** ([png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt#L598-L605)): checks bit depth solely with `is_sixteen_bit(&out.data)` (code under test) and dimensions `(48, 32)`. It never inspects the decoded `DynamicImage` variant or raw header byte 24, so a broken `is_sixteen_bit` returning `true` would let an 8-bit resize pass.
- **`a_sixteen_bit_png_keeps_every_sample_in_every_mode`** ([png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt#L580-L596)): **does** generate expected `samples` independently of `optimize_png`, and because most generated samples are not multiples of 257, `back.into_rgba16().into_raw() == samples` cannot pass if the output were downgraded to 8-bit. However, it does not assert `out.score.is_none()` or `!out.quality_fallback`.
- **Untested paths:** `Effort::Thorough` (oxipng preset 4), `is_sixteen_bit` returning `false`/malformed headers, `eXIf` orientation at 16 bits, colour-chunk preservation (including `R == G == B` + RGB `iCCP`), and an 8-bit-exact 16-bit PNG reducing to 8 bits.
- **Minor doc mismatch:** `sixteen_bit_png`'s comment says *"none of whose samples fits in eight bits"*, though some individual samples do (e.g., `i % 251 == 0` yields alpha `0xFFFF`). The image as a whole still requires 16 bits.

#### 6. Informational — `is_sixteen_bit` skips header validation (safe, low impact)
- **Where:** `is_sixteen_bit` in [png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt#L303-L306).
- **Triggering input:** A truncated 25-byte buffer or malformed header with `SIGNATURE`, `b"IHDR"` at `12..16`, and byte `24 == 16`, but invalid `IHDR` length (`!= 13`), `len < 33`, invalid `color_type` (e.g., `3` or `255`), zero width/height, or bad CRC.
- **Effect:** Never panics (uses `starts_with` and `.get()`). Returns `true` for those malformed inputs, but inside `optimize_png_within`, `recompress_sixteen_bit` immediately runs `crate::decode_limited(bytes)?`, which rejects them just like the 8-bit path. Because `is_sixteen_bit` is `pub fn`, external callers on unvalidated slices can get a false positive.
- **Path disagreement (valid PNGs):** None expected — `IHDR` must be the first 13-byte chunk after the signature, so bit depth is always byte 24. The `image`/`png` decoder without `STRIP_16` preserves 16-bit depth for valid 16-bit PNGs and returns 8-bit for depth ≤ 8. (Note as a latent assumption: if the decoder ever returned 8-bit for a 16-bit file, `.into_rgba16()` would silently widen it back without failing.)

---

### Answers by Question Where Nothing Else Was Found

- **Q2 (`oxipng` presets 1 and 4 on 16-bit pixels):**
  - `optimize_alpha` **can** change RGB values of fully transparent pixels (`alpha == 0`). It is **disabled (`false`) by default** in both `Options::from_preset(1)` and `Options::from_preset(4)` (all presets 0..=6).
  - `bit_depth_reduction` (16→8 when all samples satisfy `v % 257 == 0`), `color_type_reduction` (RGBA→RGB+`tRNS` when all transparent pixels share one unused colour, or RGB/RGBA→opaque), `grayscale_reduction` (RGB/RGBA→Gray/GrayAlpha when `R == G == B`), and `palette_reduction` (≤256 colours after 16→8 reduction; PNG forbids 16-bit `PLTE`) are **enabled** in presets 1 and 4. With `optimize_alpha == false`, all four are sample-exact (no decoded pixel value changes). Only their interaction with verbatim `iCCP`/`cICP` (Finding 2) breaks display.
- **Q1 (interlacing & `tRNS`):**
  - **Interlacing:** Decoded to full raster and written non-interlaced; pixel values are unchanged (only progressive loading is lost).
  - **`tRNS`:** No sample-value bug found in this code — `tRNS` expands to alpha `0`/`65535` on decode, and without `optimize_alpha`, `oxipng` only collapses back to `tRNS` if transparent pixels share a single unused RGB/gray value.
- **Unverified outside this directory:** `crate::capped` (whether resizing happens in 16-bit for all 16-bit `DynamicImage` variants) and `crate::oriented` (assumed generic over `[u16; 4]`) live outside the provided files. I found no sample-altering bug in the visible call sites ([png.rs.txt](file:///Users/bemeadows/Projects/.lanes/squint-png16/review/png-16bit/png.rs.txt#L317-L320)).
