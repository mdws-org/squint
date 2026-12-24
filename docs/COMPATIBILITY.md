# Compatibility

What stays the same across every 1.x release, starting with 1.0, and what does not. A change to anything in the first two sections waits for 2.0.

## Recipe files

The format is [docs/recipes.md](recipes.md).

- A recipe file that 1.0 accepts is accepted by every 1.x and means the same thing: the same keys, the same ranges, the same defaults for keys left out, and the same rule for where the result is written.
- A later 1.x may add a key, or accept a value that 1.0 refuses. A recipe that uses one is refused whole by an older Squint, as `unknown-key` or `bad-value` with the line number. No version of Squint uses part of a recipe, so the file needs no version line.
- The names of the problem kinds (`too-large`, `not-utf8`, `not-a-pair`, `unknown-key`, `duplicate-key`, `bad-value`, `missing-key`, `conflict`) do not change. A later 1.x may add a kind.
- The recipes folder stays where `docs/recipes.md` says it is on each system, and an id keeps its form.
- The built-in recipes keep their ids, `email` and `social`. Their settings can change in a release, and the release notes say so when they do.

## Command line

The flags are in the usage text (`squint --help`) and in the README.

- No flag is removed or given a different meaning. A later 1.x may add a flag.
- Each flag keeps the values it accepts, and a later 1.x may accept more. A value outside the range, a flag given twice, and a flag the mode has no use for are refused before the image is opened.
- The defaults stay at mode `fast`, format `jpeg`, `--target` 80, `--quality` 75, `--png-quality` 70 and no `--max-dimension`. The default for `--probes` may change.
- Without `--out` or `--apply` nothing is written. `--apply` writes only where the recipe says, and never over a file that is already there other than the original a recipe replaces.
- `--recipe` takes `email`, `social`, an id in the recipes folder, or a path, which is any argument containing a `/` or ending in `.recipe`.
- Exit codes: 0 when the work was done; 1 when it could not be done for this file (unreadable, refused, or the result would have replaced something it must not); 2 when the command itself is wrong (a flag, a value, or a recipe that is not valid).

## What is not promised

- The text Squint prints. The wording, the layout and the numbers in it change between releases. Do not parse it. Use the exit code.
- The bytes written. Encoders and the quality search change, so the same picture and the same settings can give a different file, a different size and a different score in a later release.
- Which files are refused. A later release may handle a file this one refuses, and may refuse a file this one handles when handling it turns out to be unsafe.
- The engine as a library. `squint-core` and its C interface exist for the application and change with it.
- The application's window, menus and Finder extension.
- The Linux and Windows builds of the command line follow the same rules, but they are tested less than the macOS build and are offered as they are.
