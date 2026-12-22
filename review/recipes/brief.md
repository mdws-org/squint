# Review brief: recipes, a named treatment read from a text file

Do not edit any files. Run nothing. Write nothing. Answer in your final message.

## The program

Squint is an image optimizer: a Rust engine (`core/`), a command line (`core/src/main.rs`) and a macOS SwiftUI application (`app/`) that calls the engine through a C interface (`core/src/ffi.rs`, `core/include/squint.h`). It replaces a picture in place only when the result is smaller, and writes a resized or converted copy beside the original, never over it.

## What it does now

A recipe is a text file of `key = value` lines naming a mode, an output format and their numbers. The rule is `recipes.md`. `recipe.rs` parses and validates a file and reports every problem with its line; it was written to the cases in `cases.txt`, which predate it. Two recipes (`email`, `social`) are compiled in. The command line takes `--recipe <id or path>` and `--apply` (write where the recipe says, never over an existing file other than the original). The application reads `~/Library/Application Support/Squint/Recipes/*.recipe` each time it comes forward and lists valid ones in the window's picker after the built-in treatments; refused files are named in the window with the reason.

Attached: `recipes.md`, `cases.txt`, `recipe.rs`, and `changes.diff` (everything else: `ffi.rs`, `main.rs`, the header, the Swift files and their tests).

Checked so far: the 41 cases pass; the engine's tests pass on Linux; removing the resize-in-place rule and the control-character rule made 3 cases fail.

## Questions

1. Is there a recipe file that `parse` accepts and `recipes.md` says must be refused, or the reverse? Give the exact file text.
2. Can a recipe, by any accepted value, make the command line or the application write outside the source file's folder, overwrite a file other than the original, or replace an original with a resized or converted copy? Follow `suffix`, `destination`, `--apply` and the Swift `Preset.destination`.
3. The C interface: is any buffer in `SquintRecipe` too small for a value `parse` accepts (count bytes, not characters), can `fill` or the message copy write out of bounds or leave a field unterminated, and does the Swift side read the fields correctly?
4. `--recipe` on the command line sets several flags at once, and later flags override it. Is there an order of flags that produces a combination the recipe rule forbids (for example a resize written in place)? Say whether that combination was already reachable without `--recipe`.
5. The Swift side: `WindowChoice` changed from an enum to a struct; the picker becomes a menu when recipes exist; a selected recipe that disappears falls back to Shrink. Any state bug, any path where a recipe edited on disk between selection and drop applies stale settings in a way that could surprise, any main-thread file reading that could hang the window?
6. Tests that cannot fail, or that compute their expected value with the code under test.

Rank findings by expected impact. For each defect give the triggering input. Say plainly where you found nothing.
