No files were edited and no commands were run. Below are the findings ranked by expected impact, followed by direct answers for the areas where nothing defective was found.

### Findings (ranked by expected impact)

#### 1. High — `--recipe` + `--apply` replaces an existing `.avif` original with a resized/re-encoded copy (Q2)
- Where: [recipe.rs.txt](recipe.rs.txt#L147-L155), [changes.diff.txt](changes.diff.txt#L951-L977) (`core/src/main.rs`).
- Triggering recipe:
  ```
  name = Small AVIF
  mode = quality
  format = avif
  max-dimension = 1600
  ```
- Triggering input: `squint photo.avif --recipe small-avif.recipe --apply`.
- Cause: `writes_in_place()` returns `false` because `format == OutputFormat::Avif`, and `destination()` computes `photo.avif` (no suffix, extension `.avif`). `main.rs` skips its overwrite guard because `if destination != *path && std::path::Path::new(&destination).exists()` is `false` when `destination == *path`, so `out_path` is set to `photo.avif` and overwrites the original with a resized copy.
- Note: the body of `Preset.destination(for:outputExtension:)` and `JobQueue`'s file-write code are not in [changes.diff.txt](changes.diff.txt), so I cannot verify whether the Swift app has the same collision for `photo.avif`. The `main.rs` write implementation after `out_path = Some(destination)` is also outside the diff.

#### 2. High — CLI flags after `--recipe` desync encode settings from `--apply`'s destination/extension and allow forbidden combinations (Q4, Q2)
- Where: [changes.diff.txt](changes.diff.txt#L899-L978) (`core/src/main.rs`).
- Triggering inputs (using `--format`, which is visible in the diff):
  - `squint photo.jpg --recipe plain.recipe --format avif --apply` (with `plain.recipe` = `name = Plain\nmode = fast\n`): `format` becomes `OutputFormat::Avif` while `recipe` remains `plain` (`writes_in_place() == true`). `extension` is computed from `r.format` (`"jpg"`), `destination` is `photo.jpg`, `destination != *path` is skipped, and AVIF bytes overwrite the original `photo.jpg` with a `.jpg` extension.
  - `squint photo.jpg --recipe email --format avif --apply`: writes AVIF bytes to `photo-email.jpg`.
  - `squint photo.jpg --recipe small-avif.recipe --format jpeg --apply`: writes JPEG bytes to `photo.avif` (and with `photo.avif` as input, replaces the original with a resized JPEG).
  - `squint photo.jpg --recipe strip.recipe --format avif --apply`: combines `mode = strip` with `format = avif`, which `recipes.md` forbids.
- General mechanism: `--recipe` writes into independent mutable CLI variables (`mode`, `format`, `max_dimension`, `target`, `fixed_quality`, `png_min_quality`) and saves the unmodified `r` in `recipe` without re-validating after parsing completes. Any overriding flag placed after `--recipe` (for example the max-dimension flag after `plain.recipe --apply`, or mode/quality/target flags after `strip.recipe` / `email`) produces a combination the recipe rule forbids. (Only `--probes`, `--against`, `--out`, `--recipe`, `--apply`, and `--format` are visible in the diff; the remaining match arms of `main.rs` are not included.)
- Reachable without `--recipe`? Because `main.rs` uses separate mutable variables, the incompatible parameter combinations themselves were already structurally representable without `--recipe` (I cannot confirm whether unseen lines in `main.rs` previously rejected any of them). However, `--apply` requires `--recipe`, so the destination/extension mismatch — encoding with overridden flags while writing to the unmodified recipe's destination and bypassing the overwrite check — is newly reachable with `--recipe` + `--apply`.

#### 3. High — Synchronous main-thread file reads in `RecipeStore.reload()` can hang the window (Q5)
- Where: [changes.diff.txt](changes.diff.txt#L32-L47) (`ContentView.swift`), [changes.diff.txt](changes.diff.txt#L285-L346) (`RecipeStore.swift`).
- Triggering input: a FIFO (named pipe) named `hang.recipe`, a symlink to a slow/network/dataless iCloud file, or many invalid `.recipe` files in `~/Library/Application Support/Squint/Recipes/`.
- Cause: `RecipeStore` is `@MainActor`, and `reload()` calls `nonisolated static func read(_:)` synchronously on the main thread during `.onAppear` and every `NSApplication.didBecomeActiveNotification`. `FileHandle(forReadingFrom:)` + `handle.read(upToCount: 4097)` blocks indefinitely on a FIFO and stalls on slow filesystems. Also, `limit = 24` only stops accepting new choices once 24 valid recipes are collected — every invalid or extra `.recipe` file is still opened, read, and parsed on the main thread.
- Related UI edge case: `recipes.refused` is uncapped and rendered directly in a `VStack` without a `ScrollView` or line limit, and `RecipeStore.read` joins up to 2047 bytes of error text per file with `"; "`.

#### 4. Medium — `main.rs` overwrite guard uses `.exists()`, missing dangling symlinks (Q2)
- Where: [changes.diff.txt](changes.diff.txt#L969-L973) (`core/src/main.rs`).
- Triggering input: `photo-email.jpg` is a dangling symlink pointing outside the source folder (for example `/tmp/outside.jpg`), then `squint photo.jpg --recipe email --apply`.
- Cause: `std::path::Path::new(&destination).exists()` follows symlinks and returns `false` for a dangling symlink, so the guard does not stop it (whether the write follows the symlink depends on `main.rs`'s unseen write code). It is also a TOCTOU check rather than an exclusive create.

#### 5. Medium — Stale recipe execution and silent fallback to in-place `Shrink` (Q5)
- Where: [changes.diff.txt](changes.diff.txt#L38-L47) (`ContentView.swift`), [changes.diff.txt](changes.diff.txt#L363-L386) (`WindowChoice.swift`).
- Triggering inputs:
  - **Silent fallback to in-place overwrite**: select a copy-beside-original recipe (e.g. `max-dimension = 1600, suffix = -web`), edit *any* field on disk (even `summary` or `max-dimension = 1200`), then reactivate Squint. Because `WindowChoice`'s synthesized `Equatable`/`Hashable` includes the entire `Engine.Recipe`, `recipes.choices.contains(queue.choice)` is `false` and `queue.choice` silently resets to `.shrink` (replace in place) with no banner or warning. Deleting the selected recipe does the same.
  - **Stale settings**: edit, break, or delete the selected `.recipe` file while Squint remains active, while `queue.isRunning` is `true` (nothing triggers `reloadRecipes()` when the queue finishes), or before dragging from Finder without activating the app first. `queue.choice` still embeds and applies the previous `Engine.Recipe` snapshot.

#### 6. Low — `parse` vs `recipes.md` mismatches on numeric length limits, `png-quality = -0`, and trailing `.` in `target` (Q1)
- Where: [recipe.rs.txt](recipe.rs.txt#L158-L161), [recipe.rs.txt](recipe.rs.txt#L245-L259), [recipes.md.txt](recipes.md.txt#L18-L32).
- `recipes.md` allows, `parse` refuses (`error 3 bad-value`):
  - `target` longer than 12 bytes (`value.len() <= 12`):
    ```
    name = Long target
    mode = quality
    target = 75.0000000000
    ```
  - `max-dimension`, `quality`, or `png-quality` longer than 6 digits via leading zeros (`(1..=6).contains(&value.len())`):
    ```
    name = Padded size
    mode = fast
    max-dimension = 0001024
    suffix = -p
    ```
    (Same for `quality = 0000075` and `png-quality = 0000070`.)
  - `png-quality = -0` (or `-01`), because `parse` only special-cases literal `"-1"` while `recipes.md` says "a leading `-` allowed for `png-quality`" with range `-1` to `100`:
    ```
    name = Neg zero
    mode = fast
    png-quality = -0
    ```
- Borderline: `parse` accepts a trailing dot (`80.` parses as `80.0`), which is arguably excluded by "digits with at most one `.` among them":
  ```
  name = Trailing dot
  mode = quality
  target = 80.
  ```
- Minor wording differences (not parser bugs): `recipes.md` says "Spaces around the key and the value are dropped" and "lines starting with `#`", while `parse` also trims `\t` and allows indented comments (matching [cases.txt](cases.txt#L51-L54)). `recipes.md` also does not mention `RecipeStore`'s 24-recipe picker limit.

#### 7. Low — Minor defensive gaps in the C/Swift interface (Q3)
- Where: [changes.diff.txt](changes.diff.txt#L649-L657) (`fill` in `ffi.rs`), [changes.diff.txt](changes.diff.txt#L126-L137) (`Engine.swift`).
- `fill()` writes `field[bytes.len()] = 0` (would panic on an empty slice) and does not check UTF-8 char boundaries when truncating. Neither is reachable with the current fixed buffer sizes (`164`, `36`, `484`).
- In `Engine.recipe(_:)`, if `squint_recipe_parse` returns `-1` (null pointer or panic) or `Recipe(raw)` returns `nil`, `message` stays zero-initialized, so `RecipeProblems.message` is `""`.

#### 8. Low — Test coverage gaps (Q6)
- No test literally cannot fail, and no test computes its expected value with the code under test.
- Gaps where bugs would slip through:
  - `said()` in [recipe.rs.txt](recipe.rs.txt#L384) only checks `line` and `kind.name()` for errors, not `p.key` (e.g. a wrong blamed key or reporting `name` missing twice would pass [cases.txt](cases.txt)).
  - [cases.txt](cases.txt) has no validation cases for `summary` (empty, > 120 chars, control char, multi-byte length), nor for `target` > 12 bytes, `whole` > 6 digits, `png-quality = -0`, or `target = 80.`.
  - `a_bad_recipe_crosses_as_its_problems_and_leaves_the_output_alone` in [changes.diff.txt](changes.diff.txt#L788-L802) only truncates ASCII error text, so the `is_char_boundary` loop is never exercised.
  - `testARecipeIsAppliedByTheQueue` in [changes.diff.txt](changes.diff.txt#L503-L518) sets `quality = 40` but only checks dimensions (`32x32`) and that the original is untouched; dropping `fixedQuality` would still pass. `pngMinQuality` is never tested through `JobQueue`.
  - `testARecipesTargetIsTheOneSearchedFor` resets `JobQueue.shared.target = 80` at the end instead of in `defer`/`tearDown`.
  - Missing tests for `photo.avif` with `format = avif` and no suffix, `reloadRecipes()` fallback to `.shrink`, and the 24-recipe picker limit.

### Where I found nothing

- **Q2 (`suffix` path traversal):** An accepted `suffix` can only contain `A-Z`, `a-z`, `0-9`, `-`, `_` (1–32 bytes, starting with `-` or `_`). It cannot introduce `/`, `\`, `.`, or `\0`, and `recipe::destination` uses `source.with_file_name(...)`, so `suffix` cannot make the engine write outside the source folder or change the extension. (For non-UTF-8 source filenames on Unix, `to_string_lossy()` substitutes `U+FFFD`, which stays in the same folder.)
- **Q3 (`SquintRecipe` buffers, bounds, termination, Swift decoding):** Every buffer fits the maximum byte length `parse` accepts:
  - `name`: 40 × 4 + 1 = 161 ≤ 164 bytes.
  - `suffix`: 32 + 1 = 33 ≤ 36 bytes.
  - `summary`: 120 × 4 + 1 = 481 ≤ 484 bytes.
  - `#[repr(C)]` field types and order match `squint.h`.
  - `fill` and the `squint_recipe_parse` message copy cannot write out of bounds or leave a field unterminated; `squint_recipe_built_in` and `squint_recipe_valid_id` handle null and out-of-range inputs safely.
  - Swift's `Engine.text(_:)` bounds-reads up to the first zero byte and decodes UTF-8 safely; `Engine.Recipe.init?(_:)` maps every field accurately, and `JobQueue.add` applies `preset.target`, `preset.fixedQuality`, and `preset.pngMinQuality`.
- **Q5 (`WindowChoice` IDs and picker state):** Built-in IDs and `"recipe:" + id` cannot collide; lowercase-only recipe IDs ensure uniqueness within a single directory; `Edition.isStore` keeps recipes disabled; and when `recipes.choices` is empty while `recipes.refused` is non-empty, the segmented picker remains and the refusal banner displays.
