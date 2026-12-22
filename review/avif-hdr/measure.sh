set -u
B=$HOME/squint-099-rel/core/target/release/squint
H=$HOME/squint-hdr/hdrexp; P=$HOME/squint-avifhdr/probe
O=$HOME/squint-avifhdr/out; rm -rf "$O"; mkdir -p "$O"
for f in $HOME/squint-assets/img/sample.jpg $H/IMG_0110.JPG $H/IMG_0172.HEIC $HOME/squint-assets/img/d.jpg; do
  n=$(basename "$f"); n=${n%.*}
  for m in fast quality; do
    $B "$f" --format avif --mode $m --target 80 --out "$O/$n-$m.avif" 2>&1 | tr '\n' ' ' | sed -E 's/ +/ /g; s/^[^ ]+ //' | cut -c1-330; echo
  done
done
echo "== readback"
$H/hdrcheck $H/IMG_0110.JPG $H/IMG_0172.HEIC "$O"/*.avif
echo "== rendered as HDR, source vs output"
for n in sample IMG_0110 IMG_0172; do
  s=$(ls $HOME/squint-assets/img/$n.* $H/$n.* 2>/dev/null | head -1)
  for m in fast quality; do $P/hdrcmp "$s" "$O/$n-$m.avif"; done
done
echo "== tags"
for f in "$O"/IMG_0110-fast.avif "$O"/IMG_0172-fast.avif; do /opt/homebrew/bin/exiftool -a -G1 -s "$f" | grep -e Rotation -e IFD0 -e Apple -e GPS -e Make -e Model -e Date -e ProfileDescription | grep -v "^\[System\]" | tr -s ' ' | tr '\n' ';'; echo; done
echo "== planted metadata in the map"
cd $P
for n in iso apple; do
  rm -f planted-$n.avif; $B planted-$n.jpg --format avif --mode fast --out planted-$n.avif 2>&1 | grep -o 'hdr gain map [a-zA-Z ]*' | head -1
  cp planted-$n.jpg inplace-$n.jpg; $B inplace-$n.jpg --mode fast --out inplace-$n.jpg 2>&1 | tail -1 | cut -c1-150
  echo "planted-$n.avif planted strings=$(grep -c -a -e PLANTED-OWNER -e '51,30.4N' planted-$n.avif)  inplace-$n.jpg planted strings=$(grep -c -a -e PLANTED-OWNER -e '51,30.4N' inplace-$n.jpg) (source has $(grep -c -a -e PLANTED-OWNER -e '51,30.4N' planted-$n.jpg))"
done
echo "== in-place JPEG on the real photos (unchanged path)"
for f in $HOME/squint-assets/img/sample.jpg $H/IMG_0110.JPG; do cp $f $O/inplace.jpg; $B $O/inplace.jpg --mode fast --out $O/inplace.jpg 2>&1 | grep -o '[0-9]* KB  (no metric.*preserved'; $H/hdrcheck $O/inplace.jpg; done
