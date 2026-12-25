#!/bin/sh
# Build a .deb around an already built squint binary.
# usage: tools/build-deb.sh <binary> <version> <amd64|arm64> <out dir>
#
# The package is named squint-cli, holds /usr/bin/squint and a copyright file, and
# depends on the C library the binary was linked against: the newest GLIBC
# symbol version the binary asks for is read from it, so the dependency cannot
# drift from the build image.
set -eu
BIN="$1"; V="$2"; ARCH="$3"; OUT="$4"
case "$ARCH" in amd64|arm64) ;; *) echo "architecture must be amd64 or arm64, not $ARCH" >&2; exit 2 ;; esac
GLIBC="$(objdump -T "$BIN" | grep -o 'GLIBC_[0-9][0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)"
[ -n "$GLIBC" ] || { echo "no GLIBC symbol version found in $BIN" >&2; exit 1; }
ROOT="$(mktemp -d)"
trap 'rm -rf "$ROOT"' EXIT
install -Dm755 "$BIN" "$ROOT/usr/bin/squint"
mkdir -p "$ROOT/usr/share/doc/squint-cli"
# Debian keeps one copy of the GPL for every package, so the licence is named
# and pointed at, not repeated.
cat > "$ROOT/usr/share/doc/squint-cli/copyright" <<COPYRIGHT
Format: https://www.debian.org/doc/packaging-manuals/copyright-format/1.0/
Upstream-Name: squint
Source: https://github.com/mdws-org/squint

Files: *
Copyright: Benjamin Meadows
License: GPL-3+
 This program is free software: you can redistribute it and/or modify it
 under the terms of the GNU General Public License as published by the Free
 Software Foundation, either version 3 of the License, or (at your option)
 any later version.
 .
 On Debian systems, the complete text of the GNU General Public License
 version 3 can be found in /usr/share/common-licenses/GPL-3.
COPYRIGHT
mkdir -p "$ROOT/DEBIAN"
SIZE="$(du -sk "$ROOT/usr" | cut -f1)"
cat > "$ROOT/DEBIAN/control" <<CONTROL
Package: squint-cli
Version: $V
Architecture: $ARCH
Maintainer: Benjamin Meadows <https://github.com/mdws-org/squint/issues>
Installed-Size: $SIZE
Depends: libc6 (>= $GLIBC), libgcc-s1
Section: graphics
Priority: optional
Homepage: https://github.com/mdws-org/squint
Description: Image optimizer that targets perceived quality (command-line tool)
 Squint shrinks JPEG and PNG files to a perceived-quality target, removes
 metadata without touching pixels, and converts WebP, SVG, GIF and TIFF.
 This build is not signed. A HEIC or an AVIF can have its metadata stripped;
 decoding or writing one needs the Mac application.
CONTROL
mkdir -p "$OUT"
DEB="$OUT/squint-cli_${V}_${ARCH}.deb"
dpkg-deb --root-owner-group --build "$ROOT" "$DEB" >/dev/null
echo "$DEB"
