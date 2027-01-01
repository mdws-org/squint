#!/usr/bin/env bash
# Regenerate web/tests/inputs from the site's own pictures. Needs ImageMagick 7
# and python3. The committed inputs are what the golden expectations were taken
# from; rerunning this with another ImageMagick can write different bytes, and
# then web/tests/golden.json must be refilled from the native command line.
set -euo pipefail
tests=$(cd "$(dirname "$0")" && pwd)
root=$(dirname "$(dirname "$tests")")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
og="$root/site/media/og.jpg"
shot="$root/site/media/window-full.webp"

magick "$og" -crop 480x320+300+160 +repage -strip -quality 90 "$work/photo-base.jpg"
magick "$og" -crop 240x160+40+400 +repage -strip "PNG24:$work/water-base.png"
magick "$shot" -crop 320x200+0+0 +repage -strip "PNG32:$work/screen-base.png"
magick "$og" -crop 400x260+700+120 +repage -strip -quality 80 -define webp:lossless=false "$work/photo-base.webp"
magick "$og" -crop 120x80+330+200 +repage -strip -colors 64 "$work/comment-base.gif"
magick "$og" -crop 160x100+500+300 +repage -strip -compress lzw -set tiff:artist "Squint golden test" \
  -set comment "A description to remove" "$work/tagged.tif"
magick "$og" -crop 480x320+200+140 +repage -strip -quality 95 "$work/pdf-image.jpg"
magick -size 6000x3000 xc:gray50 -quality 50 "$work/big-flat.jpg"

python3 "$tests/make-inputs.py" "$work" "$tests/inputs"
ls -l "$tests/inputs"
