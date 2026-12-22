1. **Yes: `find_quality` can panic.** In `core/src/lib.rs` diff lines 67-77, use `first = 50`, `target = 70`, and the strictly increasing score curve `score(q) = 70 + 0.5 * (q - 50.5)`. The probes are:

   | Probe | Score | Outcome |
   |---:|---:|---|
   | 50 | 69.75 | fail |
   | 98 | 93.75 | pass |
   | 51 | 70.25 | pass |

   After probe 51, the bracket is `lo = 50`, `hi = 51`. Interpolation gives 50.5; the step calculation reaches `strode.clamp(51, 50)` at diff line 122, whose bounds are reversed and panic. This is the requested input sequence.

2. **Yes.** The sequence above reaches the clamp with `lo + 1.0 = 51` and `hi - 1.0 = 50` (diff lines 121-122). The bracket can narrow to one quality step before the next `Some(between)` path.

3. **Yes.** Take `target = 70`, `first = 20`, and this strictly increasing score curve on integer qualities:

   - `score(20) = 69.99`
   - For `21 <= q <= 59`: `score(q) = 69.9999 + 0.000001 * (q - 21)`
   - For `60 <= q <= 98`: `score(q) = 70.5 + 0.001 * (q - 60)`

   Let file size increase with quality, for example `bytes(q) = 1000 * q`.

   With the new rule, the six probes are `20, 98, 21, 22, 24, 28`; only 98 passes, so it keeps quality 98. The chord stays near the failing plateau, and the floor advances the next failing probes from the moved lower bound (diff lines 119-122). Plain bisection with the same first two probes would then probe `59, 79, 69, 64`; it keeps quality 64. That is a substantially smaller passing file. The relevant search and step logic is at diff lines 76-77 and 91-125.

4. **No, for the first bracket formed from the opener.** The probe that first supplies the opposite outcome changes `met`, so line 94 resets `run` to 1. Thus same-side slow probes made before bracketing do not carry a large run into that first bracketed step. This follows from diff lines 71-74, 91-95, and 124-125.

5. **Partly.** The accuracy assertion at diff lines 204-210 tests the intended result; according to the brief, the old behavior missed that tolerance on 14 of 40 photographs at target 70. I cannot independently verify which of those cases survive the test’s filtering because `quality-curves.csv` is not attached. The probe-count assertion at line 216 could pass with the floor removed; it does not by itself establish that the floor is needed. The test leaves non-monotone curves untested by explicitly filtering them at lines 184-195, and it does not exercise the narrow-bracket panic above.

6. **Other defect: public API removal.** Diff line 9 removes `pub mod recipe;` from `core/src/lib.rs`. If `recipe` remains part of the crate, downstream code using `squint_core::recipe` will no longer compile. This is unrelated to the search change and should be intentional or reverted.
