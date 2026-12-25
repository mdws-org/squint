# Recipes

A recipe is a named treatment: a mode, an output format, and the numbers that go with them. Shrink for Email and Shrink for Social are recipes that ship inside Squint. A recipe of your own is a text file.

## Where they live

One file per recipe, named `<id>.recipe`, in Squint's Application Support folder:

- macOS: `~/Library/Application Support/Squint/Recipes/`
- Linux: `$XDG_CONFIG_HOME/squint/recipes/`, or `~/.config/squint/recipes/`
- Windows: `%APPDATA%\Squint\Recipes\`

The Mac App Store edition keeps its recipes at the same path inside its sandbox container, `~/Library/Containers/net.mdws.squint.appstore/Data/Library/Application Support/Squint/Recipes/`. The Recipes menu reaches it in either edition: Import Recipe copies a chosen file in after checking it, Show Recipes Folder opens the folder in Finder, and Remove Recipe deletes one. A file that fails a check is not copied, and the reason is shown.

The App Store edition uses only a recipe that replaces the file in place: one with no `suffix`, and with `format` left out or set to `jpeg`. `jpeg` is the default and does not mean JPEG only: it keeps a JPEG a JPEG, a PNG a PNG and a PDF a PDF. The App Sandbox lets it replace a file it was handed and not write a new one beside it, so a recipe with a `suffix` or `format = avif` is refused there with that reason. That edition also writes every PNG losslessly, whatever `png-quality` says.

The id is the file's name without `.recipe`: 1 to 32 characters from `a-z`, `0-9` and `-`, starting with a letter or digit. `squint photo.jpg --recipe <id>` uses it, and the window lists it after the built-in treatments (the first 24, by file name; only plain files are read, not links). `--recipe` also takes a path to a file, which is any argument containing a `/` or ending in `.recipe`. A file named `email.recipe` or `social.recipe` does not replace the built-in of that name; the built-in wins and the file is reported as shadowed.

## The file

One `key = value` per line. Blank lines and lines starting with `#` are ignored. Keys are lower case. Spaces and tabs around a line, a key and a value are dropped, so a comment may be indented; the value is everything else on the line, and nothing is quoted or escaped. The file is UTF-8, at most 4096 bytes. Lines end with a line feed; a carriage return before it is dropped. A whole number is one to six digits and nothing else; `-1` is the one negative value, and only `png-quality` takes it. A number for `target` is digits, or digits, a `.` and more digits, twelve characters at most.

| Key | Value | Needed | Meaning |
|---|---|---|---|
| `name` | 1 to 40 characters, none of them a control character | yes | What the window shows |
| `mode` | `fast`, `quality` or `strip` | yes | As on the command line |
| `format` | `jpeg` or `avif` | no, `jpeg` | `jpeg` keeps a JPEG a JPEG, a PNG a PNG and a PDF a PDF; `avif` converts |
| `max-dimension` | whole number, 16 to 65535 | no | Longest side in pixels; never enlarges |
| `suffix` | 1 to 32 characters from `A-Z a-z 0-9 - _`, starting with `-` or `_` | no | Write `name<suffix>.<ext>` beside the original |
| `target` | number, 30 to 100 | no, 80 | Perceptual target; `quality` mode only |
| `quality` | whole number, 1 to 100 | no, 75 | Fixed quality; `fast` mode only |
| `png-quality` | whole number, -1 to 100 | no, 70 | Colour floor for a PNG; -1 is lossless |
| `summary` | 1 to 120 characters, none of them a control character | no | The line under the picker |

A recipe with no `suffix` and `format = jpeg` replaces the file in place. One with `format = avif` writes `name.avif` beside the original, or `name<suffix>.avif` with a suffix. A `max-dimension` needs a `suffix` unless the format is `avif`: a resized copy never replaces the original. For the same reason a recipe that writes beside the original is refused for a file its result would land on, which is an AVIF recipe with no suffix given a file already named `.avif`.

On the command line `--recipe` measures and reports, and `--apply` writes the result where the recipe says, never over a file that is already there other than an original the recipe replaces. `--mode`, `--format`, `--max-dimension`, `--target`, `--quality` and `--png-quality` cannot be given with `--recipe`.

## What is refused

A recipe is used only if the whole file is valid. Each problem is reported with its line number and one of these kinds:

| Kind | When |
|---|---|
| `too-large` | The file is over 4096 bytes (line 0) |
| `not-utf8` | The file is not UTF-8 (line 0) |
| `not-a-pair` | A line that is not blank, not a comment, and has no `=` |
| `unknown-key` | A key not in the table |
| `duplicate-key` | A key given twice (reported on the second) |
| `bad-value` | A value outside what the table allows |
| `missing-key` | `name` or `mode` is absent (line 0) |
| `conflict` | Keys that cannot go together (reported on the later of the two lines) |

Conflicts: `strip` with any of `format = avif`, `max-dimension`, `suffix`, `target`, `quality`, `png-quality`; `target` with `mode = fast`; `quality` with `mode = quality`; `max-dimension` with `format = jpeg` and no `suffix` (reported on the `max-dimension` line).

All problems in a file are reported, in line order, with line 0 kinds last.
