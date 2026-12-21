cd ~/squint-avifhdr/probe && cat > craft.py <<'PY'
# Insert a GPS property into the XMP packet of a JPEG's gain-map secondary, fixing
# the segment length and the MPF index, so the map's own metadata says where it was taken.
import struct, sys
src, dst = sys.argv[1], sys.argv[2]
b = bytearray(open(src, 'rb').read())
m = b.find(b'MPF\x00'); tiff = m + 4
le = b[tiff:tiff+2] == b'II'; E = '<' if le else '>'
ifd = tiff + struct.unpack(E+'I', b[tiff+4:tiff+8])[0]
n = struct.unpack(E+'H', b[ifd:ifd+2])[0]
entries = None
for i in range(n):
    e = ifd + 2 + 12*i
    tag, typ, cnt, val = struct.unpack(E+'HHII', b[e:e+12])
    if tag == 0xB002: entries = tiff + val; count = cnt // 16
size2_at = entries + 16 + 4
size2, off2 = struct.unpack(E+'II', b[size2_at:size2_at+8])
sec = tiff + off2
assert b[sec:sec+2] == b'\xff\xd8', 'secondary not found'
x = b.find(b'http://ns.adobe.com/xap/1.0/\x00', sec)
seg = x - 4; assert b[seg:seg+2] == b'\xff\xe1'
seglen = struct.unpack('>H', b[seg+2:seg+4])[0]
packet = bytes(b[x:seg+2+seglen])
anchor = b'xmlns:apdi=' if b'xmlns:apdi=' in packet else b'xmlns:HDRGainMap='
at = b.find(anchor, x); assert at > 0 and at < seg+2+seglen, 'no anchor'
ins = b'xmlns:exif="http://ns.adobe.com/exif/1.0/" exif:GPSLatitude="51,30.4N" exif:GPSLongitude="0,7.6W" xmlns:dc="http://purl.org/dc/elements/1.1/" dc:creator="PLANTED-OWNER-NAME" '
b[at:at] = ins
b[seg+2:seg+4] = struct.pack('>H', seglen + len(ins))
b[size2_at:size2_at+4] = struct.pack(E+'I', size2 + len(ins))
open(dst, 'wb').write(b)
print('images', count, 'secondary at', sec, 'xmp packet', len(packet), '->', len(packet)+len(ins))
PY
PYB=$(ls /opt/homebrew/bin/python3* | head -1)
$PYB -I craft.py ~/squint-assets/img/sample.jpg planted-iso.jpg
$PYB -I craft.py ~/squint-hdr/hdrexp/IMG_0110.JPG planted-apple.jpg
~/squint-hdr/hdrexp/hdrcheck planted-iso.jpg planted-apple.jpg
B=$HOME/squint-099-rel/core/target/release/squint
for n in iso apple; do
  $B planted-$n.jpg --format avif --mode fast --out planted-$n.avif 2>&1 | grep -o 'hdr[^w]*' | head -1
  cp planted-$n.jpg inplace-$n.jpg; $B inplace-$n.jpg --mode fast --out inplace-$n.jpg 2>&1 | grep -o 'hdr[^w]*' | head -1
  $B planted-$n.jpg --mode strip --out strip-$n.jpg 2>&1 | tail -1 | cut -c1-160
  for f in planted-$n.avif inplace-$n.jpg; do echo "$f: planted strings=$(grep -c -a -e PLANTED-OWNER -e '51,30.4N' $f) exiftool=$(/opt/homebrew/bin/exiftool -a -G1 -s $f | grep -i -e gps -e creator | tr -s ' ' | tr '\n' ';')"; done
done
