# Packaging

Manifests for the command-line tool on Linux and Windows. Every file here except `bump.sh` and this one is written by `sh packaging/bump.sh <version>` from the sums a published release serves, so edit `bump.sh`, not the manifests.

| File | Read by | Lives at |
|---|---|---|
| `homebrew/squint-cli.rb` | Homebrew on Linux | `Formula/squint-cli.rb` in `mdws-org/homebrew-tap` |
| `scoop/squint.json` | Scoop | `bucket/squint.json` in `mdws-org/scoop-bucket` |
| `aur/PKGBUILD`, `aur/.SRCINFO` | Arch Linux | the AUR repository `squint-cli-bin` |
| `winget/mdws.Squint/<version>/` | winget | `manifests/m/mdws/Squint/<version>/` in `microsoft/winget-pkgs` |

The `.deb` is not here: `tools/build-deb.sh` builds it in the `cli` workflow, which attaches it to the release.

The steps for a release are in [docs/RELEASING.md](../docs/RELEASING.md).

The names differ because `squint` is taken in two places. In the AUR it is an unrelated screen-mirroring program that also installs `/usr/bin/squint`, so the package here is `squint-cli-bin` and declares the conflict. In the Homebrew tap it is the cask for the Mac application.
