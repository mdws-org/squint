# Quality search fix: review round 1

Reviewed: the diff of `core/src/lib.rs` (the step floor, `find_quality`, the replay test) before the end-probing and non-number fixes were added. Brief: `brief.md`. The brief named no author.

## Seats

| Seat | Route | Saw | Reply |
|---|---|---|---|
| Blind reader | fresh agent, source only | `lib.rs`, `main.rs`, the fixture | 4 defects, 7 checks answered |
| Gemini | agyx | brief, diff, `lib.rs` | 11.8 KB |
| GPT-6 Luna | Kagi | brief, diff | 2.8 KB |
| DeepSeek V4.1 Flash | ccx | brief, diff | 3.2 KB |
| SWE (free) | Devin | brief, diff | no reply when this was written |

## Defects, each checked

| Claim | From | Check | Result |
|---|---|---|---|
| A target only quality 98 meets is refused when the opener is 97: the bracket closes on an end that was never measured. | blind reader | Replayed on the 40 measured curves at targets 85.0 to 91.5 in steps of 0.05: 8 photo-target pairs refused though quality 98 passes. The search before this change refuses the same 8. | Reproduced. Pre-existing. Fixed: the unmeasured end is probed before the search stops. |
| Quality 20 is skipped when everything down to 21 satisfies. | blind reader | Same cause, read in source. | Pre-existing. Fixed by the same change. |
| `--target nan` panics in `f32::clamp`. | blind reader | Ran the 0.9.11 CLI on svk: "min > max, or either was NaN. min = NaN, max = 98.0". | Reproduced. Pre-existing. Fixed: `find_quality` returns no result, and the command line rejects a target that is not a finite number. |
| `strode.clamp(lo + 1.0, hi - 1.0)` panics with `lo = 50`, `hi = 51`. | Luna | Read in source: the loop leaves at `hi - lo <= 1.0` before that line. Gemini and DeepSeek reached the same reading. | Refuted. |
| The diff removes `pub mod recipe;`. | Gemini, Luna, DeepSeek | The diff was taken against a main that had just gained the recipes module. The commit as rebased has no such line (`git diff origin/main -- core | grep -c recipe` = 0). | Refuted: an artifact of the diff, not of the change. |
| On a curve that sits flat a hair under the target and then jumps, the floor (1, 1, 2, 4) covers 8 points in four probes and the search ends on 98; bisection ends within 4 points. | Gemini, Luna, DeepSeek | Replayed a family of 73 such curves (jump at quality 25 to 97): worst result 28 points above the smallest satisfying quality, mean 6.3. The search before this change: worst 4, mean 0.7 at a miss of 0.01, and worst 32, mean 7.6 at a miss of 0.3. | Reproduced, kept. See below. |
| `--probes 0` reports a best score of -1.8e308. | blind reader | Read in source. | Pre-existing, not changed here. |

## The flat-then-jump curve

Three seats built the same curve independently, so it was tried against three more rules on the 40 measured photographs (2,346 photo-target pairs, targets 60 to 92):

| Rule | Over 2% too large | Worst | Flat-then-jump worst / mean (points) |
|---|---|---|---|
| Before this change | 16.7% | 11.30x | 4 / 0.7 |
| Step floor (this change) | 0.3% | 1.10x | 28 / 6.3 |
| Step floor, bisecting when the chord lands on an end of the bracket | 15.0% | 1.46x | 4 / 0.7 |
| Step floor, last probe bisects while stalling | 0.3% | 1.84x | 16 / 4.2 |
| Bisection only | 15.3% | 1.15x | 4 / 0.7 |

No measured photograph has that shape: a score that does not move for forty quality points and then jumps five. The rules that handle it give back most of what the floor gains on real photographs, so the floor stays as written.

## Test coverage raised by the seats

- The replay test's byte tolerance is the one assertion the floor answers for. Planted bug (floor removed): the test goes red.
- Added `a_search_that_is_converging_is_left_to_converge` for the halving condition, on scores measured through the system encoder. Planted bug (condition removed): red.
- Added `the_search_measures_the_ends_of_the_range_before_giving_up_on_them` and `a_target_that_is_not_a_number_is_not_searched_for`. Planted bugs: red.
- Not covered: curves where the score dips back under the target above the smallest satisfying quality (the replay test skips these along with targets no quality reaches, 26 of 200 pairs in all), and fewer than six probes.

## After the round: real files

Old and new command-line builds were run on the 40 photographs at targets 70, 80 and 90. With the round's fixes in, two photographs at target 90 were still refused by the new build and completed by the old. Both carry an HDR gain map and go through the system JPEG encoder, which scored quality 98 below 92 and 92 below 90. `interpolate` chose the two scores nearest the target, which stayed at the first two probes, outside the bracket. It now takes the probes at the bracket's ends. Replayed on the 2,346 pairs the change is neutral (0.8% over, worst 1.63x with dipping curves included, either way); on the real files the refusals are gone. Final counts: JPEG 120 runs, 8 more than 2% smaller, 1 more than 2% larger (7.7%, a photograph whose score at 76 is above its score at 78), none newly refused, time ratio median 0.99; AVIF 12 runs, byte-identical.
