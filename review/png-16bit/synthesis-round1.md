# Round 1 of 3: 4 lanes on the sixteen-bit PNG change (2026-12-21)

| Lane | Route | Saw | Result |
|---|---|---|---|
| DeepSeek V4.1 Flash | `council-ccx.sh deepseek-flash` | code | `review_deepseek-flash.md`: animation flattened, RGB profile on grey output, label read from the input |
| Gemini | `council-gemini.sh` (agyx) | code | `review_gemini-agyx.md`: the same three, plus `cICP` on grey and a GRAY profile on a palette |
| gpt-6-luna | `council-kagi.sh` | `png.rs.txt` only (it reported the diff missing) | `review_gpt-6-luna.md`: the same two older defects; wrong about `optimize_alpha` |
| SWE-2.1 | `council-devin.sh swe-free` | nothing | Failed: 0 bytes, a tool call was rejected in print mode. Not a finding. |

## A. Verified defects

**A1. The command line said 16-bit kept from the input's header.** 2 lanes, read in source. A sixteen-bit file whose samples all fit in eight is stored at eight by oxipng. Fixed: the label reads the output.

**A2. The resize test trusted the function under test.** 2 lanes. Fixed: it reads the decoder's colour type and requires a sample that needs sixteen bits.

**Pre-existing** (both on main, both reproduced with `probe-animated-and-profile.sh`, results in `probe-result.txt`)

- **An animated PNG was cut to its first frame.** 3 lanes. A two-frame 385 KB file came out as a 401 byte still, labelled lossless. Fixed: refused in every re-encoding mode, as animated WebP and GIF are. Strip keeps the frames. The corpus's one sixteen-bit animation (`y_apng-rgba16`) is now refused, which is why 102 files are written where 103 were.
- **An RGB profile was put back on a file oxipng had reduced to greyscale.** 3 lanes. Image I/O then reported no profile. Fixed: with an RGB profile or a `cICP` carried, greyscale reduction is off. After the fix the 16-bit file reads back as Display P3; the 8-bit one becomes a palette file, which Image I/O reads as an indexed space over Display P3.

**Exonerated**

- oxipng's presets 1 and 4 changing the colour of fully transparent pixels (gpt-6-luna): the fixture now holds transparent pixels with a colour and they come back exactly, at both presets.
- `is_sixteen_bit` disagreeing with the decoder: 104 corpus files, no disagreement; a malformed header fails in the decoder as before.
- `sips` printing `profile: <nil>` for the palette output: `sips` prints that for any indexed file; Image I/O's own property is `ProfileName Display P3`.

**Not reproduced, dropped**

- A GRAY profile left on a palette (Gemini): oxipng stored five greys as greyscale, not as a palette. No change made.

## B. Judgements not taken

- Carry `bKGD`, `sBIT`, `pHYs`, `mDCv`, `cLLi` (3 lanes). The re-encode carries only what decides how colours are read; that list is the project's existing rule.

## D. What each lane got wrong

- gpt-6-luna: `optimize_alpha` is not on at presets 1 and 4.
- SWE-2.1: no reply.

## E. State

Fixed on this branch. 322 tests pass, clippy clean. Planted-bug checks: disabling the sixteen-bit path failed 2 tests and the corpus check; disabling the profile rule and the animation refusal failed their 2 tests.
