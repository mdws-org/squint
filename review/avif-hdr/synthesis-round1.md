# Round 1 of 3: 4 lanes on the AVIF gain map change (2026-12-21)

| Lane | Route | Saw | Result |
|---|---|---|---|
| DeepSeek V4.1 Flash | `council-ccx.sh deepseek-flash` | code | `review_deepseek-flash.md`: unchecked map geometry, wholesale dictionary copy |
| Gemini | `council-gemini.sh` (agyx) | code | `review_gemini-agyx.md`: metadata carried beside the map, search run twice |
| SWE-2.1 | `council-devin.sh swe-free` | code | `review_devin-swe-2-1-max.md`: no proof the written file holds a map, CFNumberType declared `i32` |
| Codex gpt-5.6-terra | `council-ccx.sh` | nothing | Failed: free-plan cap (429, `usage_limit_reached`). No reply, not a finding. |

## A. Verified defects

**A1. The map's own metadata reached the AVIF.** 3 of 3 lanes. Probe `probe-planted-map-metadata.sh`: a place and a name written into the gain map's XMP of an Apple-kind JPEG came out in the AVIF (exiftool listed `GPSLatitude`, `GPSLongitude`, `Creator`). Fixed: the metadata is serialized as the system will write it and held to Strip's rendering-only rule, plus the same rule for the `HDRToneMap` shape the system returns for an ISO map (`probe-map-metadata-dump.sh` shows that shape). After the fix: 0 planted strings, row says HDR removed.

**A2. Nothing checked that the map lies over the picture.** 3 of 3 lanes, read in source. Fixed: turned size must be no larger than the picture and of its shape, checked before the map is copied, which also bounds the allocation (the 30,000 px map on a small picture case).

**A3. Nothing checked that the written file holds the map.** 3 of 3 lanes, read in source (`CGImageDestinationAddAuxiliaryDataInfo` returns nothing). Fixed: the AVIF is read back and must hold a map of the expected kind and size.

**A4. An unusable first kind dropped a usable second.** 2 of 3 lanes. Reproduced by accident: before the `HDRToneMap` rule existed the ISO map was refused and the Apple kind was written instead. Fixed for AVIF: kinds are tried in order.

**A5. The description of a turned map kept every old key.** 3 of 3 lanes, read in source. Fixed: the turned map's description is built from its size, row length and format alone.

**A6. A map that cannot be carried cost a second search.** 1 lane, read in source. Fixed: the map is made ready before the search.

**Pre-existing**

- The in-place JPEG path carried the same planted metadata (measured: 2 planted strings in the output on main's logic). It now refuses the file with the message Strip uses.
- `CFNumberType` was declared `i32`; it is `CFIndex`. Corrected to `isize`.
- Maker-note tags 33 and 48 were copied without a type check (read in source, not reproduced). Now numbers only.

**Exonerated**

- Negative `CFDataGetLength`: not reachable from a file; the cast is now `try_from` regardless.
- Turn arithmetic for orientations 2 to 8: all three lanes agree it is right. Planted-bug check: turning the map by 8 where 6 was asked raised the HDR render difference from 0.0013 and 0.0022 to 0.026 and 0.138 on the two portrait photographs.
- The size check runs on the file with the map in it.

**Inconclusive**

- A HEIC whose container rotation and EXIF orientation disagree, or whose map item has its own rotation: no such file to hand. The shape check refuses the transposed cases; a 180 degree disagreement would pass.

## B. Judgements not taken

- Narrow the fallback to map errors only (3 lanes). Kept broad: any failure to write the map falls back to the picture alone with HDR removed, which is what the tool did before this change. The row says so.
- Re-search at lower quality when the map pushes the file over the source's size (2 lanes). Kept as a refusal.
- Compare the ISO and Apple maps and refuse on disagreement (2 lanes). The ISO map is preferred, as on the JPEG path.
- Re-score the final file. The score is of the picture; the map does not change the picture.

## D. What each lane got wrong

- Gemini: negative-length undefined behaviour (not reachable).
- DeepSeek: "orientation 1 bypasses all checks" was true and is fixed by A1 to A3; its `PixelAspectRatio` trigger is not a key these descriptions carry.

## E. State

All of A fixed in this branch. 320 tests pass; clippy clean. Planted-bug check: both planted bugs caught (`measure-after-fixes.txt` holds the clean run).
