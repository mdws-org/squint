## Findings, ranked by impact

### 1. CLI flag overrides can violate the recipe’s write policy

`--recipe` stores the recipe for destination calculation, but later flags can change the effective mode, format, or maximum dimension. `--apply` then chooses the destination from the original recipe, not from those overridden settings. The recipe parser’s conflict checks do not cover this combination.

For a valid recipe containing:

```text
name = Plain
mode = fast
```

these invocations can violate its rules:

- `squint photo.jpg --recipe plain.recipe --format avif --apply`: the recipe’s destination is the original path, because it is JPEG with no suffix, while the effective output format is AVIF. The conversion can therefore replace the original instead of writing a copy beside it.
- `squint photo.jpg --recipe plain.recipe --max-dimension 1200 --apply`: the recipe’s destination is again the original path, but the effective settings now resize it in place.

This is the highest-impact policy defect. The same effective resize-to-the-source-path combination was already expressible through the CLI’s existing output option, for example with `--max-dimension 1200 --out <source-path>`; `--recipe` is not required to construct it. The conversion case likewise depends on the existing `--out` behavior if directed to the source path.

### 2. An AVIF recipe can resolve its destination to the original AVIF file

For an AVIF recipe with no suffix, `destination` forms `<source stem>.avif`. If the source is already named with that extension, the computed destination is the source itself. The CLI then exempts that path from its existing-file check because it compares the destination with the input path.

Trigger:

```text
name = AVIF
mode = quality
format = avif
target = 80
```

Apply it to `/photos/photo.avif` with `--apply`. The computed destination is `/photos/photo.avif`, despite the recipe rule that AVIF writes beside the original. If the engine accepts that source format, this can replace the original. The Swift preset destination has the same filename-alias risk for an AVIF source with no suffix; the supplied diff does not show a separate downstream guard that would rule it out.

The allowed suffix characters cannot themselves traverse out of the source folder: `/` and `\` are not accepted. Independently, a dangling symlink at the destination, or a race in which a file appears after the CLI’s `.exists()` check, can defeat a check-then-write safety policy if the writer follows or truncates the destination. Those are filesystem conditions, not recipe-value escapes.

### 3. The parser rejects an in-range number permitted by the recipe rules

The parser limits `target` to 12 bytes at `recipe.rs` lines 262–268. The rules specify digits with at most one decimal point and a value from 30 to 100; they do not impose that byte limit.

This exact file is rejected as `bad-value` on line 3 even though its target is 30:

```text
name = Leading zero target
mode = quality
target = 00000000000030
```

I found no opposite parser-versus-rules mismatch in the accepted key combinations or suffix path restrictions.

### 4. The Swift app can apply stale recipe settings and performs synchronous file I/O on the main actor

`WindowChoice` stores the parsed recipe value, so a selection captures settings from the last read. The store reloads on appearance and application activation; it does not watch files continuously. If a recipe is edited while the app remains active, dropping a file before another reload applies the old settings. If activation triggers a reload while a job is running, `reloadRecipes()` returns early; there is no shown retry when the job finishes.

Recipe directory enumeration, file opens, and reads are synchronous in `RecipeStore.read`, called from the `@MainActor` reload path. Each file read is bounded, but the number of `.recipe` files is not. A slow filesystem or a very large directory can therefore block the window.

I found no separate selection-state failure in the normal reload path: a selected recipe that is absent or whose parsed contents changed fails the equality check and falls back to Shrink.

## C interface and field handling

I found no undersized `SquintRecipe` text field for values accepted by `parse`. The maximum UTF-8 sizes are 160 bytes for a 40-character name and 480 bytes for a 120-character summary; their fields have 164 and 484 bytes respectively. Suffixes are ASCII-only and at most 32 bytes; its field has 36 bytes. Each field has room for a terminator.

`fill` copies only the value bytes and writes a zero byte after them. The message copy reserves one byte for its terminator, backs up to a UTF-8 character boundary, and is guarded for null or zero-length buffers. I found no out-of-bounds write or unterminated-field path in the shown implementation. Swift reads the zero-terminated fields as UTF-8 and maps the numeric fields consistently with the C struct.

## Tests

The recipe cases use expectations from the separate `cases.txt` fixture; the parser does not compute those expected results itself. I found one weak, self-referential check: `RecipeTests` compares the built-in recipe summary to `WindowChoice.email.summary` and `WindowChoice.social.summary`, which are themselves derived from those built-in recipes. Those equality assertions cannot detect a shared summary regression. The other shown assertions include independent expected values or exercise an output artifact.

The supplied tests do not cover the CLI override combinations, the AVIF source/destination alias, or stale settings after an on-disk edit.
