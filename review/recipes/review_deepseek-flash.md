## Findings, highest impact first

### 1. Flags after `--recipe --apply` write a resized or converted result over the original
`main.rs` copies the recipe's settings into the flag variables, but leaves `recipe = Some(r)` holding the original recipe. The destination is later computed from `r`, not from the final flag values. The trigger is any in-place recipe followed by an overriding flag:

```
name = Plain
mode = fast
```

```
squint photo.jpg --recipe plain.recipe --apply --max-dimension 100
```

`r.writes_in_place()` is true because `r` has no suffix and is JPEG, so `destination()` returns `None` and `out_path` is set to the original path. `max_dimension` is then `100`, and the resized result is written in place. This is the combination `recipes.md` refuses as `conflict`.

The same happens for a format override:

```
squint photo.jpg --recipe plain.recipe --apply --format avif
```

The final encoder format is AVIF, but the destination was computed from `r.format == Jpeg`, so the converted bytes replace `photo.jpg`. In the other direction, a copy recipe followed by `--format jpeg` still gets the `.avif` destination from `r`, producing a misnamed file.

Was this reachable without `--recipe`? The conflicting flags themselves were already expressible, and `--max-dimension ... --out photo.jpg` could already name the source. What is new is that `--recipe --apply` pins `out_path` from the stale recipe before the final flags are considered, bypassing whatever output-naming rule the pre-recipe CLI used. `--recipe` also bypasses the validator's conflict rule entirely.

### 2. An AVIF recipe with no suffix overwrites the original when the input is already named `name.avif`
Recipe:

```
name = Convert
mode = fast
format = avif
max-dimension = 800
```

Input: `/photos/photo.avif` (including JPEG or PNG bytes under that filename, since the CLI chooses by content). `destination()` computes `stem + "" + ".avif"`, which is `/photos/photo.avif`, exactly the input path. In `main.rs`, the existing-file guard is:

```
if destination != *path && Path::new(&destination).exists()
```

Because `destination == path`, the guard is skipped, and `--apply` writes the resized/converted AVIF over the original. This contradicts both "writes `name.avif` beside the original" and "a resized copy never replaces the original."

The Swift side has the same collision: `Preset.destination` for `format == .avif`, no suffix, and input `photo.avif` yields the same URL as the source, so the application replaces the original too. The trigger recipe needs only `format = avif`, `mode = fast`; adding `max-dimension` makes it the explicitly forbidden resized-copy-replacing-original case.

### 3. The application reads recipe files synchronously on the main thread
`ContentView.reloadRecipes()` is called directly from `.onAppear` and from the `didBecomeActiveNotification` handler. It calls `RecipeStore.reload()`, which on the main actor calls `RecipeStore.read(folder)` synchronously. `read` calls `FileManager.contentsOfDirectory`, then for each `.recipe` file calls `FileHandle(forReadingFrom:)` and `read(upToCount: 4097)`.

A FIFO named `hang.recipe` in the Recipes folder makes the `open` block until a writer exists, freezing the window on launch or activation. A symlink to a slow network volume, a stalled cloud-backed home directory, or a device file can also block. Even ordinary files produce a main-thread hitch on every activation.

### 4. A recipe edited or deleted while a run is in progress remains selected and is applied stale
`ContentView.reloadRecipes()` begins with:

```
guard !queue.isRunning else { return }
```

If the app becomes active while a job is running, the reload is dropped and there is no later callback when `queue.isRunning` becomes false. The picker and `queue.choice` retain the old snapshot; a deleted or changed recipe can subsequently be applied with its old settings, including its old destination suffix or in-place decision.

Independently, even when no run is in progress, the selected `WindowChoice` stores the parsed `Engine.Recipe` value. The file is never re-read at drop time. If the user edits `web.recipe` while Squint stays active (for example `target = 61` to `target = 90`), or the drop occurs before `didBecomeActive` runs, the drop uses the old settings and old label. The fallback only fires when `reload()` actually runs and the changed recipe compares unequal.

### 5. Undocumented length limits reject numbers the rule permits
This is the concrete reverse mismatch for question 1. `whole()` requires at most six digits, and the `target` parser requires at most twelve bytes. `recipes.md` specifies no such limit; leading zeroes are digits and do not change the numeric range.

Trigger for `quality`:

```
name = Padded
mode = fast
quality = 00000000000000000075
```

`parse` reports `line 3 bad-value` because `value.len() > 6`, although the value is the digits-only whole number 75, within 1 to 100. Same for:

```
name = Padded target
mode = quality
target = 00000000000000000080
```

The value is 80, within 30 to 100, but `value.len() <= 12` fails and line 3 is reported as `bad-value`. `max-dimension` and `png-quality` have the same six-digit limit.

I found no parser-accepted recipe that the prose clearly requires refused, apart from the ambiguous edge of `target = 80.` if `f64::parse` accepts the trailing dot. The leading-zero cases are definite.

### 6. The application side has no visible guard against overwriting an existing non-original destination
The CLI refuses `--apply` when `destination != path` and the destination already exists. The changed Swift code has no equivalent check: `Preset.destination` constructs `name<suffix>.<ext>` and `JobQueue` passes that URL to the engine. If the unchanged queue code writes directly there, this valid recipe:

```
name = Thumb
mode = fast
suffix = -thumb
quality = 40
```

overwrites a pre-existing `photo-thumb.jpg` beside `photo.jpg`. The CLI refuses the same case. The only path through accepted suffix values that can leave the folder is a filesystem race/symlink case: a dangling symlink `photo-thumb.jpg -> /elsewhere/file` makes `Path::exists()` return false, and if the engine creates through the symlink it writes outside the folder. Accepted suffix characters themselves (`A-Z a-z 0-9 - _`, starting `-` or `_`) prevent lexical traversal.

### 7. Low: an unknown key containing NUL truncates the C error message in Swift
Trigger:

```
name = X
mode = fast
foo\0bar = 1
```

The unknown-key display includes the raw key, so the FFI copies an embedded zero byte into `message`. The copy itself is in bounds and is NUL-terminated at the end, but Swift's `String(cString: message)` stops at the embedded zero and shows only the prefix. This is a display defect, not memory corruption.

## Direct answers

1. **Yes, the reverse direction** (the parser refuses files the rule permits), because of the undocumented digit-count caps above. Exact files are shown in finding 5. I found no accepted file that the prose unambiguously requires refused.

2. **Yes.** Accepted suffixes cannot contain `/`, `.`, or `\`, so there is no lexical escape from the source folder. However, an AVIF recipe with no suffix and input already named `name.avif` computes the source path as its destination and overwrites the original with the converted/resized copy, in both CLI and the Swift path. The CLI's `--apply` refuses a different existing destination, but the Swift side has no existence guard in the visible code and can overwrite an existing `name<suffix>` file. A dangling symlink or TOCTOU race can also defeat the CLI's existence check.

3. **No buffer-size or bounds defect found.** Counting bytes: `name` is at most 40 Unicode scalar values × 4 bytes = 160 bytes plus NUL, fitting 164; `suffix` is ASCII-only, at most 32 bytes plus NUL, fitting 36; `summary` is at most 120 × 4 = 480 bytes plus NUL, fitting 484. `fill` caps `bytes.len()` at `field.len() - 1` and writes the terminator within the slice. `message` handles `message_len == 0`, truncates on a UTF-8 boundary, and always terminates. The Swift `Engine.text` reads the fixed arrays as bytes up to the first zero and decodes correctly. The only related issue is the embedded-NUL truncation in finding 7.

4. **Yes.** Flag order `--recipe <in-place recipe> --apply --format avif` converts in place; `--recipe <in-place recipe> --apply --max-dimension N` resizes in place. Both violate the recipe conflicts. The same raw flag combinations were already expressible without `--recipe` (and `--out` naming the source could already force output over it), but pinning the destination from the pre-override recipe is new behavior introduced by the `--apply` block.

5. **State/reload bugs and a main-thread hang exist.** The reload guard drops reloads during a run with no catch-up, stale snapshots remain selected after edits or deletion, and synchronous directory and file reads happen on the main thread. Reset-to-Shrink for a changed recipe itself works as intended because `WindowChoice` equality includes the parsed recipe payload.

6. **No test computes its expected result wholly from the code under test.** The validator cases and FFI tests use literal expected values, and the Swift tests assert literals such as `2048`, `1440`, `90`, `-1`, and `61`. Two minor test-quality notes: `choices.allSatisfy { $0.isRecipe && !$0.usesTarget }` is close to tautological given the current `usesTarget` implementation, and `testARecipesTargetIsTheOneSearchedFor` changes the global `JobQueue.shared.target` to `85` and restores a hard-coded `80` rather than the previous value, so a failure before the restore leaks state.
