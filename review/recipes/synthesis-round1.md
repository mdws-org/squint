# Recipes review, round 1

| Reviewer | Route | Saw | Reply |
|---|---|---|---|
| Gemini | agyx | brief + 4 files by path | 13.1 KB |
| GPT-6 Luna | Kagi | brief + 4 attachments | 5.6 KB |
| DeepSeek V4.1 Flash | ccx | brief + 4 files inline | 9.7 KB |
| SWE-2.1 | Devin | brief + 4 files | 11.9 KB, after the first fixes were made |

After the fixes a fresh reader mapped each rule in `recipes.md` to a test from the test files alone. The gaps it found were filled: seven command-line tests (`core/tests/recipe_cli.rs`), eleven boundary cases, and two application tests. Still without a test: the recipes folder's location on each platform, and recipes being absent from the store edition.

Planted bugs, each caught: the resize-in-place rule and the control-character rule (3 cases fail); the refused-flags rule, the lands-on-original rule and the existing-destination rule on the command line (3 tests fail); the plain-file rule and the recipe's own target in the application (2 tests fail).

## Defects reproduced and fixed

1. **A flag beside `--recipe` changed what was written without changing where** (4 of 4). `--recipe plain --format avif --apply` wrote AVIF bytes over the original `.jpg`; `--max-dimension` resized in place. Fixed: `--mode`, `--format`, `--max-dimension`, `--target`, `--quality`, `--png-quality` are refused with `--recipe`. Checked on the built binary: "--max-dimension cannot be given with --recipe: the recipe Email decides it".
2. **An AVIF recipe with no suffix landed on an original named `.avif`** (4 of 4). Fixed on the command line (refused when a beside-the-original recipe's destination is the source, compared without case); checked on the built binary and by `a_recipe_that_would_land_on_the_original_writes_nothing`. Refuted for the application: its existing guard already refuses this ("the AVIF would be written over the original"), shown by `testARecipeThatWouldLandOnTheOriginalWritesNothing` passing with no new code; a second guard added for it made no test fail when removed, so it was taken out.
3. **The destination check followed links**, so a dangling link at the destination counted as absent (Gemini, Luna). Fixed with `symlink_metadata`. Checked on the built binary.
4. **The application read recipe files on the main thread**, and a pipe named `x.recipe` would block it (4 of 4). Fixed: read in a detached task, plain files only, at most 64 files examined, at most 4 refusal lines shown.
5. **A selected recipe edited on disk fell back to Shrink silently** (Gemini). Shrink replaces originals and the recipe may not have. Fixed: an edited recipe stays selected with its new contents; one that is gone or invalid falls back and the window says so. A reload held off by a run happens when the run ends.
6. **The parser's length limits were not in the rule** (4 of 4): six digits for a whole number, twelve characters for a target. Fixed in the rule's wording; a target may no longer begin or end with a point. Five cases added to the case file under a dated comment; no existing case changed.
7. **The application could take a short read as the whole recipe** (SWE-2.1). Fixed: a file over 4096 bytes is refused by its size before it is read, and a file within the limit is read whole.
8. **The rule did not say tabs are trimmed or that a comment may be indented** (SWE-2.1, Gemini). Fixed in the rule's wording.

## Not taken

- `fill` on an empty slice, truncation off a character boundary (Gemini): unreachable at the fixed sizes, which a test pins at the longest accepted values.
- A recipe edited while the application stays in front is applied as last read (4 of 4): a job carries the settings it was queued with by design; the folder is read again on activation and after a run.
- An exclusive create for the destination instead of check-then-write (Gemini, Luna): the same pattern as `--out` everywhere else in the command line.
- A copy from an earlier run of the same recipe is replaced in the application (DeepSeek): existing behaviour of the Email and Social entries, kept the same for recipes.
- An unknown key containing a zero byte truncates the message shown (DeepSeek): the text shown is shorter, nothing else.

## Refuted

- "The summary assertions compare a value with itself" (Luna): `WindowChoice.email.summary` is a literal in the application and the other side is the recipe file compiled into the engine, so the test fails when the two copies differ.
