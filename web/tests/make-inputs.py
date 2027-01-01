"""Write the golden test's small input files into web/tests/inputs.

Run by make-inputs.sh, after ImageMagick has cut the pictures from the site's
own photograph (site/media/og.jpg) and screenshot (site/media/window-full.webp).
This adds the metadata each format carries, and writes the files that need no
picture: a PDF around a JPEG, two SVG drawings, a HEIC header, a truncated PNG,
a JPEG header followed by noise, and two headers that declare pictures too
large for the browser. Stdlib only, and deterministic.
"""

import random
import struct
import sys
import zlib
from pathlib import Path

work = Path(sys.argv[1])
out = Path(sys.argv[2])
out.mkdir(parents=True, exist_ok=True)


def exif_tiff() -> bytes:
    """A little-endian TIFF block: Make, Model, DateTime and a GPS position."""
    entries0 = []
    data = bytearray()
    # IFD0 at offset 8: count(2) + 4 entries * 12 + next(4) = 54 bytes.
    ifd0_size = 2 + 4 * 12 + 4
    gps_size = 2 + 5 * 12 + 4
    data_start = 8 + ifd0_size + gps_size

    def put(blob: bytes) -> int:
        off = data_start + len(data)
        data.extend(blob)
        if len(data) % 2:
            data.append(0)
        return off

    make, model, when = b"Squint Test Camera\0", b"Golden 1\0", b"2026:12:31 12:00:00\0"
    entries0.append((0x010F, 2, len(make), put(make)))
    entries0.append((0x0110, 2, len(model), put(model)))
    entries0.append((0x0132, 2, len(when), put(when)))
    gps_offset = 8 + ifd0_size
    entries0.append((0x8825, 4, 1, gps_offset))

    def rationals(values) -> bytes:
        return b"".join(struct.pack("<II", n, d) for n, d in values)

    lat = put(rationals([(33, 1), (26, 1), (4512, 100)]))
    lon = put(rationals([(112, 1), (4, 1), (1830, 100)]))
    gps = [
        (0x0000, 1, 4, int.from_bytes(bytes([2, 3, 0, 0]), "little")),
        (0x0001, 2, 2, int.from_bytes(b"N\0\0\0", "little")),
        (0x0002, 5, 3, lat),
        (0x0003, 2, 2, int.from_bytes(b"W\0\0\0", "little")),
        (0x0004, 5, 3, lon),
    ]

    def ifd(entries, next_off=0) -> bytes:
        b = struct.pack("<H", len(entries))
        for tag, typ, count, value in entries:
            b += struct.pack("<HHII", tag, typ, count, value)
        return b + struct.pack("<I", next_off)

    return b"II*\0" + struct.pack("<I", 8) + ifd(entries0) + ifd(gps) + bytes(data)


def jpeg_with_exif(src: Path, dst: Path) -> None:
    b = src.read_bytes()
    assert b[:2] == b"\xff\xd8"
    payload = b"Exif\0\0" + exif_tiff()
    app1 = b"\xff\xe1" + struct.pack(">H", len(payload) + 2) + payload
    # After the JFIF APP0, where cameras put it.
    i = 2
    if b[2:4] == b"\xff\xe0":
        i = 4 + struct.unpack(">H", b[4:6])[0]
    dst.write_bytes(b[:i] + app1 + b[i:])


def png_chunk(kind: bytes, body: bytes) -> bytes:
    return struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))


def png_with_metadata(src: Path, dst: Path) -> None:
    b = src.read_bytes()
    assert b[:8] == b"\x89PNG\r\n\x1a\n"
    ihdr_end = 8 + 8 + 13 + 4
    extra = png_chunk(b"eXIf", exif_tiff()) + png_chunk(b"tEXt", b"Author\0Squint golden test")
    dst.write_bytes(b[:ihdr_end] + extra + b[ihdr_end:])


def webp_with_exif(src: Path, dst: Path) -> None:
    """A simple lossy WebP rewritten as an extended one carrying an EXIF chunk."""
    b = src.read_bytes()
    assert b[:4] == b"RIFF" and b[8:12] == b"WEBP" and b[12:16] == b"VP8 ", b[12:16]
    vp8_len = struct.unpack("<I", b[16:20])[0]
    vp8 = b[12 : 20 + vp8_len + (vp8_len & 1)]
    frame = b[20:]
    w = struct.unpack("<H", frame[6:8])[0] & 0x3FFF
    h = struct.unpack("<H", frame[8:10])[0] & 0x3FFF
    vp8x_body = bytes([0x08, 0, 0, 0]) + (w - 1).to_bytes(3, "little") + (h - 1).to_bytes(3, "little")
    exif = exif_tiff()
    chunks = b"VP8X" + struct.pack("<I", 10) + vp8x_body + vp8
    chunks += b"EXIF" + struct.pack("<I", len(exif)) + exif + (b"\0" if len(exif) & 1 else b"")
    dst.write_bytes(b"RIFF" + struct.pack("<I", 4 + len(chunks)) + b"WEBP" + chunks)


def gif_with_comment(src: Path, dst: Path) -> None:
    """A comment extension after the global colour table."""
    b = src.read_bytes()
    assert b[:6] in (b"GIF87a", b"GIF89a")
    packed = b[10]
    end = 13 + (3 * (1 << ((packed & 7) + 1)) if packed & 0x80 else 0)
    text = b"Squint golden test comment"
    dst.write_bytes(b"GIF89a" + b[6:end] + b"\x21\xfe" + bytes([len(text)]) + text + b"\x00" + b[end:])


def pdf_around_jpeg(jpeg: Path, dst: Path, width: int, height: int) -> None:
    """One page the size of the picture at 72 dpi, with an info dictionary and an /ID."""
    img = jpeg.read_bytes()
    content = f"q {width} 0 0 {height} 0 0 cm /Im0 Do Q".encode()
    objects = [
        b"<< /Type /Catalog /Pages 2 0 R >>",
        b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
        f"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 {width} {height}] "
        f"/Resources << /XObject << /Im0 5 0 R >> >> /Contents 4 0 R >>".encode(),
        b"<< /Length " + str(len(content)).encode() + b" >>\nstream\n" + content + b"\nendstream",
        f"<< /Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace /DeviceRGB "
        f"/BitsPerComponent 8 /Filter /DCTDecode /Length {len(img)} >>\nstream\n".encode() + img + b"\nendstream",
        b"<< /Author (Squint golden test) /Creator (make-inputs.py) /Producer (make-inputs.py) "
        b"/CreationDate (D:20261231120000Z) >>",
    ]
    body = bytearray(b"%PDF-1.4\n%\xe2\xe3\xcf\xd3\n")
    offsets = []
    for n, obj in enumerate(objects, start=1):
        offsets.append(len(body))
        body += f"{n} 0 obj\n".encode() + obj + b"\nendobj\n"
    xref = len(body)
    body += f"xref\n0 {len(objects) + 1}\n0000000000 65535 f \n".encode()
    for off in offsets:
        body += f"{off:010d} 00000 n \n".encode()
    file_id = "5157494e54474f4c44454e5445535431"
    body += (
        f"trailer\n<< /Size {len(objects) + 1} /Root 1 0 R /Info 6 0 R /ID [<{file_id}> <{file_id}>] >>\n"
        f"startxref\n{xref}\n%%EOF\n"
    ).encode()
    dst.write_bytes(bytes(body))


DRAWING = """<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" width="360" height="240" viewBox="0 0 360 240">
  <metadata>Squint golden test drawing</metadata>
  <defs>
    <linearGradient id="sky" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0" stop-color="#1b4f8a"/><stop offset="1" stop-color="#9fd3ff"/>
    </linearGradient>
    <radialGradient id="sun" cx="0.5" cy="0.5" r="0.5">
      <stop offset="0" stop-color="#fff6c2"/><stop offset="1" stop-color="#ffb000"/>
    </radialGradient>
  </defs>
  <rect width="360" height="240" fill="url(#sky)"/>
  <circle cx="270" cy="70" r="38" fill="url(#sun)"/>
  <path d="M0 190 Q90 120 180 180 T360 170 V240 H0 Z" fill="#2f6b3a"/>
  <path d="M0 210 Q120 170 240 215 T360 205 V240 H0 Z" fill="#1f4a28" opacity="0.9"/>
  <g stroke="#0b2410" stroke-width="3" fill="none">
    <path d="M60 200 l0 -40 M60 170 l-12 -10 M60 178 l12 -12"/>
    <path d="M300 205 l0 -34 M300 180 l-10 -9 M300 186 l10 -10"/>
  </g>
</svg>
"""

WITH_TEXT = """<?xml version="1.0" encoding="UTF-8"?>
<svg xmlns="http://www.w3.org/2000/svg" width="320" height="200" viewBox="0 0 320 200">
  <rect width="320" height="200" fill="#20324a"/>
  <text x="24" y="110" font-family="sans-serif" font-size="40" fill="#ffffff">Squint</text>
</svg>
"""


def main() -> None:
    jpeg_with_exif(work / "photo-base.jpg", out / "photo.jpg")
    png_with_metadata(work / "water-base.png", out / "water.png")
    png_with_metadata(work / "screen-base.png", out / "screen.png")
    webp_with_exif(work / "photo-base.webp", out / "photo.webp")
    gif_with_comment(work / "comment-base.gif", out / "comment.gif")
    (out / "tagged.tif").write_bytes((work / "tagged.tif").read_bytes())
    pdf_around_jpeg(work / "pdf-image.jpg", out / "scan.pdf", 480, 320)
    (out / "drawing.svg").write_text(DRAWING)
    (out / "text.svg").write_text(WITH_TEXT)

    # Damaged and refused files.
    water = (out / "water.png").read_bytes()
    (out / "truncated.png").write_bytes(water[: len(water) // 2])
    noise = random.Random(20261231).randbytes(4096)
    (out / "garbage.jpg").write_bytes(b"\xff\xd8\xff\xe0\x00\x10JFIF\x00\x01\x01\x00\x00\x01\x00\x01\x00\x00" + noise)
    ftyp = b"ftyp" + b"heic" + struct.pack(">I", 0) + b"mif1heic"
    (out / "header.heic").write_bytes(struct.pack(">I", 4 + len(ftyp)) + ftyp + bytes(64))
    # 12000 x 12000 declared, with no picture data behind it.
    ihdr = struct.pack(">IIBBBBB", 12000, 12000, 8, 2, 0, 0, 0)
    sig = b"\x89PNG\r\n\x1a\n"
    (out / "huge-header.png").write_bytes(sig + png_chunk(b"IHDR", ihdr) + png_chunk(b"IEND", b""))
    # The headers of a 6000 x 3000 JPEG, cut off where its scan begins.
    big = (work / "big-flat.jpg").read_bytes()
    sos = big.index(b"\xff\xda")
    (out / "huge-header.jpg").write_bytes(big[: sos + 2 + struct.unpack(">H", big[sos + 2 : sos + 4])[0]])


main()
