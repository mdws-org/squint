#!/bin/bash
# Write every package manifest in this directory for one published release.
# usage: packaging/bump.sh <version>
#
# The sums are read from the release itself, never from a build directory, so
# a manifest can only name a file that is being served. Nothing is pushed or
# submitted: the files are written here and each channel's own step in
# docs/RELEASING.md carries them out.
set -euo pipefail
V="$1"
D="$(cd "$(dirname "$0")" && pwd)"
BASE="https://github.com/mdws-org/squint/releases/download/v$V"
SUMS="$(curl -fsSL "$BASE/squint-cli-SHA256SUMS.txt")"
sum() {
    local s
    s="$(printf '%s\n' "$SUMS" | awk -v f="$1" '{ sub(/^\*/, "", $2); if ($2 == f) print $1 }')"
    [ "${#s}" = 64 ] || { echo "no sum for $1 in the release's SHA256SUMS" >&2; exit 1; }
    printf '%s' "$s"
}
X64="$(sum "squint-cli-$V-linux-x86_64.tar.gz")"
ARM="$(sum "squint-cli-$V-linux-arm64.tar.gz")"
WIN="$(sum "squint-cli-$V-windows-x86_64.zip")"
WIN_UPPER="$(printf '%s' "$WIN" | tr 'a-f' 'A-F')"
DATE="$(curl -fsSL "https://api.github.com/repos/mdws-org/squint/releases/tags/v$V" | sed -n 's/.*"published_at": *"\([0-9-]*\)T.*/\1/p' | head -1)"
[ -n "$DATE" ] || { echo "release v$V has no published date" >&2; exit 1; }

# Homebrew formula. It goes in mdws-org/homebrew-tap as Formula/squint-cli.rb.
cat > "$D/homebrew/squint-cli.rb" <<EOF
class SquintCli < Formula
  desc "Image optimizer that targets perceived quality: the command-line tool"
  homepage "https://github.com/mdws-org/squint"
  version "$V"
  license "GPL-3.0-or-later"

  livecheck do
    url :stable
    strategy :github_latest
  end

  # On a Mac the cask installs the application, which is the supported build
  # there; this formula has no macOS archive to install.
  depends_on :linux

  on_linux do
    on_intel do
      url "$BASE/squint-cli-$V-linux-x86_64.tar.gz"
      sha256 "$X64"
    end
    on_arm do
      url "$BASE/squint-cli-$V-linux-arm64.tar.gz"
      sha256 "$ARM"
    end
  end

  def install
    bin.install "squint"
  end

  test do
    assert_match version.to_s, shell_output("#{bin}/squint --version")
  end
end
EOF

# Arch User Repository, as squint-cli-bin. The name squint is another program
# there, which installs the same /usr/bin/squint, hence the conflict.
cat > "$D/aur/PKGBUILD" <<EOF
# Maintainer: Benjamin Meadows <https://github.com/mdws-org/squint/issues>
pkgname=squint-cli-bin
pkgver=$V
pkgrel=1
pkgdesc="Image optimizer that targets perceived quality (command-line tool, prebuilt)"
arch=('x86_64' 'aarch64')
url="https://github.com/mdws-org/squint"
license=('GPL-3.0-or-later')
depends=('glibc' 'gcc-libs')
# The binary is the release's, byte for byte: not stripped again, and no debug
# package split from it.
options=('!strip' '!debug')
provides=('squint-cli')
conflicts=('squint-cli' 'squint')
source_x86_64=("\$url/releases/download/v\$pkgver/squint-cli-\$pkgver-linux-x86_64.tar.gz")
source_aarch64=("\$url/releases/download/v\$pkgver/squint-cli-\$pkgver-linux-arm64.tar.gz")
sha256sums_x86_64=('$X64')
sha256sums_aarch64=('$ARM')

package() {
  local dir="squint-cli-\$pkgver-linux-x86_64"
  [ "\$CARCH" = aarch64 ] && dir="squint-cli-\$pkgver-linux-arm64"
  install -Dm755 "\$dir/squint" "\$pkgdir/usr/bin/squint"
  install -Dm644 "\$dir/LICENSE" "\$pkgdir/usr/share/licenses/\$pkgname/LICENSE"
}
EOF
cat > "$D/aur/.SRCINFO" <<EOF
pkgbase = squint-cli-bin
	pkgdesc = Image optimizer that targets perceived quality (command-line tool, prebuilt)
	pkgver = $V
	pkgrel = 1
	url = https://github.com/mdws-org/squint
	arch = x86_64
	arch = aarch64
	license = GPL-3.0-or-later
	depends = glibc
	depends = gcc-libs
	provides = squint-cli
	conflicts = squint-cli
	conflicts = squint
	options = !strip
	options = !debug
	source_x86_64 = https://github.com/mdws-org/squint/releases/download/v$V/squint-cli-$V-linux-x86_64.tar.gz
	sha256sums_x86_64 = $X64
	source_aarch64 = https://github.com/mdws-org/squint/releases/download/v$V/squint-cli-$V-linux-arm64.tar.gz
	sha256sums_aarch64 = $ARM

pkgname = squint-cli-bin
EOF

# Scoop, for a bucket of our own (mdws-org/scoop-bucket, as bucket/squint.json).
cat > "$D/scoop/squint.json" <<EOF
{
    "version": "$V",
    "description": "Image optimizer that targets perceived quality (command-line tool)",
    "homepage": "https://github.com/mdws-org/squint",
    "license": "GPL-3.0-or-later",
    "notes": "This build is not signed. It handles JPEG, PNG, WebP, GIF, TIFF, SVG and PDF. A HEIC or an AVIF can have its metadata stripped; decoding or writing one needs the Mac application.",
    "suggest": {
        "vcredist": "extras/vcredist2022"
    },
    "architecture": {
        "64bit": {
            "url": "$BASE/squint-cli-$V-windows-x86_64.zip",
            "hash": "$WIN",
            "extract_dir": "squint-cli-$V-windows-x86_64"
        }
    },
    "bin": "squint.exe",
    "checkver": {
        "github": "https://github.com/mdws-org/squint"
    },
    "autoupdate": {
        "architecture": {
            "64bit": {
                "url": "https://github.com/mdws-org/squint/releases/download/v\$version/squint-cli-\$version-windows-x86_64.zip",
                "extract_dir": "squint-cli-\$version-windows-x86_64"
            }
        },
        "hash": {
            "url": "\$baseurl/squint-cli-SHA256SUMS.txt"
        }
    }
}
EOF

# winget, as manifests/m/mdws/Squint/<version>/ in microsoft/winget-pkgs.
W="$D/winget/mdws.Squint"
rm -rf "$W"
mkdir -p "$W/$V"
cat > "$W/$V/mdws.Squint.yaml" <<EOF
# yaml-language-server: \$schema=https://aka.ms/winget-manifest.version.1.28.0.schema.json

PackageIdentifier: mdws.Squint
PackageVersion: $V
DefaultLocale: en-US
ManifestType: version
ManifestVersion: 1.28.0
EOF
cat > "$W/$V/mdws.Squint.installer.yaml" <<EOF
# yaml-language-server: \$schema=https://aka.ms/winget-manifest.installer.1.28.0.schema.json

PackageIdentifier: mdws.Squint
PackageVersion: $V
InstallerType: zip
NestedInstallerType: portable
NestedInstallerFiles:
- RelativeFilePath: squint-cli-$V-windows-x86_64\\squint.exe
  PortableCommandAlias: squint
Dependencies:
  PackageDependencies:
  - PackageIdentifier: Microsoft.VCRedist.2015+.x64
ReleaseDate: $DATE
Installers:
- Architecture: x64
  InstallerUrl: $BASE/squint-cli-$V-windows-x86_64.zip
  InstallerSha256: $WIN_UPPER
ManifestType: installer
ManifestVersion: 1.28.0
EOF
cat > "$W/$V/mdws.Squint.locale.en-US.yaml" <<EOF
# yaml-language-server: \$schema=https://aka.ms/winget-manifest.defaultLocale.1.28.0.schema.json

PackageIdentifier: mdws.Squint
PackageVersion: $V
PackageLocale: en-US
Publisher: mdws
PublisherUrl: https://github.com/mdws-org
PublisherSupportUrl: https://github.com/mdws-org/squint/issues
Author: Benjamin Meadows
PackageName: Squint
PackageUrl: https://github.com/mdws-org/squint
License: GPL-3.0-or-later
LicenseUrl: https://github.com/mdws-org/squint/blob/v$V/LICENSE
ShortDescription: Image optimizer that targets perceived quality (command-line tool)
Description: |-
  Squint shrinks JPEG and PNG files to a perceived-quality target, removes
  metadata without touching pixels, and converts WebP, SVG, GIF and TIFF. This
  is the command-line tool. It is not signed. A HEIC or an AVIF can have its
  metadata stripped; decoding or writing one, and carrying an HDR gain map
  through a re-encode, need the Mac application.
Moniker: squint
Tags:
- cli
- image-compression
- image-optimization
- jpeg
- png
ReleaseNotesUrl: https://github.com/mdws-org/squint/releases/tag/v$V
ManifestType: defaultLocale
ManifestVersion: 1.28.0
EOF

echo "wrote manifests for $V: linux-x86_64 $X64, linux-arm64 $ARM, windows-x86_64 $WIN"
