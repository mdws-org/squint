## Findings, ranked

### 1. High: later command-line flags desynchronize the treatment from the recipe destination

`--recipe` copies the recipe into the ordinary mutable flag variables, but also keeps the original recipe object unchanged. Later flags change the former and not the latter. `--apply` then computes the destination from the original recipe while encoding with the overridden flags. [changes.diff.txt:947-967](file://changes.diff.txt#L947-L967) [changes.diff.txt:985-1012](file://changes.diff.txt#L985-L1012)

Triggering recipe, as `plain.recipe`:

```text
name = Plain
mode = fast
```

This is valid: JPEG format is the default, and no suffix means an ordinary in-place treatment.

Triggering command:

```sh
squint --recipe plain.recipe --format avif --apply photo.jpg
```

The encoder sees `format = avif`, but `r.format` is still JPEG and `r.suffix` is still absent, so `writes_in_place()` remains true and `destination` is `photo.jpg`. When the converted result is smaller, the original JPEG is replaced by an AVIF conversion.

The same shape gives a resize in place:

```sh
squint --recipe plain.recipe --max-dimension 1000 --apply photo.jpg
```

There is also a deterministic wrong-extension result even when the output is beside the original:

```sh
squint --recipe email --format avif --apply photo.jpg
```

The encoder produces AVIF, but destination selection still uses the original JPEG recipe and chooses `photo-email.jpg`, so an AVIF bitstream is written under a `.jpg` name.

The underlying encoder setting combinations were already expressible without recipes, because the flags already existed. The forbidden write outcome was not part of the ordinary documented path: the visible `--format` help says a conversion goes beside the original, never over it. Thus, apart from a user explicitly naming the source through `--out` if that is permitted, conversion/resize-in-place is newly reachable through this recipe/flag mismatch.

---

### 2. Medium-high: an AVIF recipe’s “copy” destination can be the source path itself

`destination` mechanically concatenates the source stem, optional suffix, and output extension. [recipe.rs.txt:151-160](file://recipe.rs.txt#L151-L160)

Triggering recipe:

```text
name = Small AVIF
mode = fast
format = avif
max-dimension = 1000
```

This is valid: AVIF may resize without a suffix.

For a source named exactly:

```text
/photos/photo.avif
```

the computed destination is also:

```text
/photos/photo.avif
```

The command-line overwrite exemption treats equality with the source as permission to replace it, so the resize-beside-the-original rule collapses into resize-in-place.

The path arithmetic is definite. Reachability depends on what input decoders the build accepts: obviously an actual AVIF input if supported, or a content-sniffed JPEG/PNG merely named `.avif`. The supplied material does not establish that AVIF input is refused.

For Swift, the supplied diff stops in the documentation comment immediately before the unchanged body of `Preset.destination`, so I cannot honestly certify its collision handling. If it uses the same stem-plus-extension construction and its overwrite exemption is also based on equality with the source, the same defect exists there.

Separately, the command-line existence test is only a precheck:

```rust
if destination != *path && std::path::Path::new(&destination).exists()
```

The supplied diff does not show the final writer using an atomic create-without-replace operation. If it uses an ordinary truncating write, this is a time-of-check/time-of-use overwrite race. I am not counting that as a confirmed defect from the supplied code alone.

---

### 3. Medium: recipe loading performs blocking file I/O on the main thread

`RecipeStore` is `@MainActor`; `reload()` synchronously calls `Self.read(folder)`. Marking `read` `nonisolated` does not move it to a background thread when invoked synchronously from the main actor. [changes.diff.txt:292-335](file://changes.diff.txt#L292-L335)

Trigger:

```sh
mkfifo "$HOME/Library/Application Support/Squint/Recipes/block.recipe"
```

Then activate the application with no writer attached to that FIFO. Opening or reading it can block indefinitely, freezing the window during `reload()`.

Less exotic triggers are a very large number of `.recipe` files or files backed by a slow/network/dataless filesystem. Invalid files are particularly relevant because the 24-recipe cap counts only valid choices; an unlimited number of invalid files are still opened and read.

---

### 4. Medium-low: a reload skipped while the queue is running is never made up

`reloadRecipes` returns without reloading whenever `queue.isRunning` is true. [changes.diff.txt:33-42](file://changes.diff.txt#L33-L42)

Triggering sequence:

1. Select a recipe.
2. Drop enough work that the queue is still running.
3. Edit or delete that recipe in another application.
4. Bring Squint forward before the queue finishes. The activation reload is skipped.
5. Let the queue finish. No later activation or completion-triggered reload occurs.
6. Drop another file in the same activation.

The embedded snapshot in the old `WindowChoice` is still used. If the file was deleted, the selection also fails to fall back to Shrink. This cannot exceed the safety envelope of the originally valid recipe, but it can absolutely surprise the user: they edited or removed a treatment and Squint continues applying the old one.

The same stale snapshot can occur while Squint remains active if the file is changed by a shell, sync process, or another program; the design only reloads on activation. The `isRunning` hole is worse because even the promised activation refresh is lost permanently for that activation.

---

### 5. Low-medium: the application can accept a short read as a complete recipe

`RecipeStore.read` performs one `read(upToCount: 4097)`. That API is not a loop-until-EOF-or-limit primitive. [changes.diff.txt:322-328](file://changes.diff.txt#L322-L328)

A controlled trigger is a FIFO whose writer first writes:

```text
name = Web
mode = fast
```

pauses, and only later writes garbage or enough extra bytes to pass 4096. The first read can return only the valid prefix, which is then parsed as though it were the complete file. The command-line loader does not have this problem because it uses `read_to_end` underneath `take(4097)`. [recipe.rs.txt:139-145](file://recipe.rs.txt#L139-L145)

This also means the application and command line can disagree about the same directory entry.

---

### 6. Low: `parse` rejects numeric spellings that `recipes.md` allows

The specification says a whole number is digits only, with a leading `-` allowed for `png-quality`; it does not prohibit leading zeroes or impose a digit-count cap. [recipes.md.txt:17-29](file://recipes.md.txt#L17-L29)

The implementation silently imposes a six-byte cap in `whole()` and a twelve-byte cap for `target`. [recipe.rs.txt:162-165](file://recipe.rs.txt#L162-L165) [recipe.rs.txt:262-268](file://recipe.rs.txt#L262-L268)

This file should be valid under the written rule because the value is numerically 75, but `parse` rejects it:

```text
name = Plain
mode = fast
quality = 000000075
```

Likewise, this denotes -1 but is rejected because only the exact string `"-1"` receives negative handling:

```text
name = Lossless
mode = fast
png-quality = -01
```

And this denotes 80 but is rejected by the undocumented target-length cap:

```text
name = Web
mode = quality
target = 000000000000000000000000000000000000000080
```

---

### 7. Low/spec ambiguity: the parser accepts indentation the document does not literally allow

The implementation trims both spaces and tabs before comment detection and again around keys and values. [recipe.rs.txt:200-214](file://recipe.rs.txt#L200-L214)

Under the literal wording of `recipes.md`, only lines “starting with `#`” are comments and only “spaces” are dropped. On that reading, `parse` accepts this file even though line 3 is a nonblank, non-comment line without `=` and should be `not-a-pair`:

```text
name = Plain
mode = fast
  # indented comment
```

It also accepts this file, where the second line begins with one literal tab:

```text
name = Plain
	mode = fast
```

The cases intentionally expect indented comments and tab spacing, so this may simply mean the document meant “whitespace” rather than U+0020 spaces. As written, however, the document and implementation disagree.

I did not count acceptance of an unterminated final line as a definite mismatch: “lines end with a line feed” suggests one is required, but the refusal table provides no suitable error kind for that condition.

---

## Direct answers to the remaining questions

### C interface

I found no out-of-bounds write, unterminated field, or too-small buffer.

Byte budgets, counting UTF-8 bytes rather than characters:

- `name`: 40 Unicode scalar values × at most 4 bytes = 160 bytes, plus NUL = 161; buffer is 164.
- `suffix`: 32 ASCII bytes plus NUL = 33; buffer is 36.
- `summary`: 120 × 4 = 480 bytes, plus NUL = 481; buffer is 484.

`fill` can index at most `field.len() - 1` and then writes the terminating zero there. The message copy clamps to `message_len - 1`, backs up to a UTF-8 boundary, and writes the zero inside the buffer. [changes.diff.txt:709-795](file://changes.diff.txt#L709-L795)

One latent fragility: `fill` truncates by byte count without requiring a character boundary. That is unreachable with the current size margins, so it is not a present defect, but the invariant depends entirely on the validator’s character limits.

The Swift field reader scans the fixed field up to the first zero, which matches the C representation. [changes.diff.txt:141-158](file://changes.diff.txt#L141-L158)

### Writes outside the folder

I found no accepted `suffix` that can escape the source folder. Its alphabet excludes `/` and `.`, it must begin with `-` or `_`, and the Rust destination replaces only the final file name. The output extension is internally supplied, not recipe-controlled.

### Overwriting a different existing file

For the command line, the straightforward case is refused when the destination already exists and is not the source. I found no deterministic recipe-only bypass of that check in the visible code. The race and the same-path AVIF collision are the exceptions discussed above.

For the application, the unchanged overwrite logic and the body of `Preset.destination` are not present in the supplied diff, so I cannot verify them rather than merely assume them.

### Swift state

The struct conversion itself is basically sound: recipe identity is distinct from built-in identity, equality includes the recipe contents, and an unchanged recipe survives a reload while a changed or removed one falls back to Shrink. The defects are the skipped-never-rescheduled reload and synchronous blocking I/O described above.

### Tests

I found no test that is literally incapable of failing.

One weak oracle does stand out:

```swift
XCTAssertEqual(email.summary, WindowChoice.email.summary)
XCTAssertEqual(social.summary, WindowChoice.social.summary)
```

Both sides are production behavior. The assertions can detect drift between the recipe files and the window strings, but not the case where both are wrong in the same way. [changes.diff.txt:518-533](file://changes.diff.txt#L518-L533)

Also, `testARecipesTargetIsTheOneSearchedFor` does not test that anything is actually searched; it only checks the target stored on a queued job. That is still a meaningful assertion, but the test name overstates the coverage. [changes.diff.txt:590-602](file://changes.diff.txt#L590-L602)

Notably missing tests are for `--recipe` followed by overriding flags with `--apply`, AVIF destination/source collision, blocking or short-reading recipe files, and the stale-after-running reload path.
