# Review brief: the quality search's step rule

Read files if listed. Run nothing. Write nothing. Answer in your final message.

## What this is

Squint shrinks images. In one mode it searches for the lowest encoder quality (20 to 98, whole numbers) whose perceptual score against the original meets a target, in at most six encodes, and keeps the smallest file that met it. Each encode of a photograph takes about a second, so the search is a root-finder with a very small budget over a function that is mostly, but not always, increasing in quality.

## What it did before

The loop opened at a quality predicted from the target, then interpolated linearly between the nearest failing and nearest passing probe (a chord). When the low probe missed the target by a hair, the chord to the far passing probe landed one step above it, again and again, and the budget ran out with the bracket still wide. Measured on 40 photographs at every quality step: at target 70, 14 of 40 results were more than 2% larger than the smallest passing file, the worst 51%.

## What the change does

`changes.diff.txt` (attached) moves the loop into `find_quality`, which takes the measurement as a closure, and adds a floor under the chord's step: one point, doubling each time a probe falls on the same side of the target as the last one without at least halving the bracket, measured from the end of the bracket that just moved. The result is kept strictly inside the bracket. A test replays the search against the measured curves of the 40 photographs (`quality-curves.csv`: photo, quality, bytes, score).

## Questions

1. Is there an input (a sequence of scores) on which `find_quality` panics, loops without progress, probes outside 20..98, or probes the same quality twice? Give the sequence.
2. `strode.clamp(lo + 1.0, hi - 1.0)`: can `lo + 1.0 > hi - 1.0` be reached at that line?
3. Is there a score curve, increasing in quality, on which the new rule ends on a clearly worse choice than plain bisection of the bracket would in the same six probes? Give the curve.
4. The `run` counter also counts the probes made before the target is bracketed (the opener, then the jump to the ceiling, or the steps down by 8). Does that make the first bracketed step behave badly in any case you can construct?
5. Does the new test assert anything that could pass with the step floor removed? Does it leave a behaviour of the change untested?
6. Any other defect, with the line and an input that triggers it.

Answer each question with file and line references. Say "none found" where that is the answer; do not pad.
