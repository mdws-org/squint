mkdir -p ~/lanes/pngprobe && cd ~/lanes/pngprobe && cat > mk.py <<'PY'
import struct, zlib, sys
def ch(k, d): return struct.pack('>I', len(d)) + k + d + struct.pack('>I', zlib.crc32(k + d))
SIG = b'\x89PNG\r\n\x1a\n'
def png(w, h, depth, ctype, rows, extra=b'', level=0):
    raw = b''.join(b'\x00' + r for r in rows)
    return SIG + ch(b'IHDR', struct.pack('>IIBBBBB', w, h, depth, ctype, 0, 0, 0)) + extra + ch(b'IDAT', zlib.compress(raw, level)) + ch(b'IEND', b'')
icc = open('/System/Library/ColorSync/Profiles/Display P3.icc', 'rb').read()
iccp = ch(b'iCCP', b'Display P3\x00\x00' + zlib.compress(icc))
W, H = 256, 256
# grey content stored as RGB, with an RGB profile, at 16 and at 8 bits
open('grey-rgb16-p3.png', 'wb').write(png(W, H, 16, 2, [b''.join(struct.pack('>H', (x * 251 + y * 7) & 0xFFFF) * 3 for x in range(W)) for y in range(H)], iccp))
open('grey-rgb8-p3.png', 'wb').write(png(W, H, 8, 2, [b''.join(bytes([(x + y) & 255]) * 3 for x in range(W)) for y in range(H)], iccp))
# two-frame animated PNG, 8 and 16 bit
def apng(depth):
    px = (lambda v: struct.pack(">H", (v * 257 + 1) & 0xFFFF) * 3) if depth == 16 else (lambda v: bytes([v]) * 3)
    f = lambda k: zlib.compress(b''.join(b'\x00' + b''.join(px((x * k + y) & 255) for x in range(W)) for y in range(H)), 0)
    fctl = lambda seq: ch(b'fcTL', struct.pack('>IIIIIHHBB', seq, W, H, 0, 0, 1, 2, 0, 0))
    return SIG + ch(b'IHDR', struct.pack('>IIBBBBB', W, H, depth, 2, 0, 0, 0)) + ch(b'acTL', struct.pack('>II', 2, 0)) + fctl(0) + ch(b'IDAT', f(1)) + fctl(1) + ch(b'fdAT', struct.pack('>I', 2) + f(3)) + ch(b'IEND', b'')
open('anim8.png', 'wb').write(apng(8)); open('anim16.png', 'wb').write(apng(16))
PY
cat > look.py <<'PY'
import struct, sys, zlib
for p in sys.argv[1:]:
    try: b = open(p, 'rb').read()
    except OSError: print(p, 'NOT WRITTEN'); continue
    i = 8; kinds = []; prof = ''
    while i < len(b):
        n, k = struct.unpack('>I4s', b[i:i+8]); kinds.append(k.decode())
        if k == b'iCCP':
            d = b[i+8:i+8+n]; z = d.index(b'\x00') + 2; prof = zlib.decompress(d[z:])[16:20].decode()
        i += 12 + n
    seen = []
    [seen.append(k) for k in kinds if k not in seen]
    print(p, len(b), "bytes depth", b[24] if len(b) > 25 else "-", 'colour type', b[25], 'profile space', repr(prof), 'chunks', ' '.join(seen))
PY
PY3=$(ls /opt/homebrew/bin/python3* | head -1); $PY3 -I mk.py
B=$HOME/squint-099-rel/core/target/release/squint
for f in grey-rgb16-p3 grey-rgb8-p3 anim8 anim16; do
  rm -f out-$f.png; $B $f.png --mode fast --png-quality -1 --out out-$f.png 2>&1 | head -1 | cut -c1-150
done
$PY3 -I look.py grey-rgb16-p3.png out-grey-rgb16-p3.png grey-rgb8-p3.png out-grey-rgb8-p3.png anim8.png out-anim8.png anim16.png out-anim16.png
sips -g space -g profile -g bitsPerSample out-grey-rgb16-p3.png out-grey-rgb8-p3.png 2>&1 | grep -v '^/'
