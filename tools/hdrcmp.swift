// Compare two files as the system shows them on an HDR display: decode each
// to HDR, turn it upright, draw it small into a float buffer, and report the
// mean difference, the headroom and the peak of each. A second figure compares
// the first file against the second mirrored left to right, as a control: a
// comparison that cannot tell a picture from its mirror image is measuring
// nothing.
//
//   swiftc -O tools/hdrcmp.swift -o hdrcmp
//   ./hdrcmp original.jpg processed.jpg
//
// Used to check that a file keeps its HDR rendering through Strip and through
// a re-encode that carries the gain map.

import CoreGraphics
import Foundation
import ImageIO

/// The transform that draws a stored picture upright, for each of the eight
/// EXIF orientations, in a context `w` by `h` whose origin is bottom left.
///
/// Orientations 5 to 8 store the picture on its side, so those are drawn into
/// a rectangle `h` wide and `w` tall and the transform stands it up.
func upright(_ orientation: Int, _ w: CGFloat, _ h: CGFloat) -> (CGAffineTransform, CGRect) {
    let flat = CGRect(x: 0, y: 0, width: w, height: h)
    let side = CGRect(x: 0, y: 0, width: h, height: w)
    switch orientation {
    case 2: return (CGAffineTransform(a: -1, b: 0, c: 0, d: 1, tx: w, ty: 0), flat)
    case 3: return (CGAffineTransform(a: -1, b: 0, c: 0, d: -1, tx: w, ty: h), flat)
    case 4: return (CGAffineTransform(a: 1, b: 0, c: 0, d: -1, tx: 0, ty: h), flat)
    case 5: return (CGAffineTransform(a: 0, b: -1, c: -1, d: 0, tx: w, ty: h), side)
    case 6: return (CGAffineTransform(a: 0, b: -1, c: 1, d: 0, tx: 0, ty: h), side)
    case 7: return (CGAffineTransform(a: 0, b: 1, c: 1, d: 0, tx: 0, ty: 0), side)
    case 8: return (CGAffineTransform(a: 0, b: 1, c: -1, d: 0, tx: w, ty: 0), side)
    default: return (.identity, flat)
    }
}

func render(_ path: String, _ n: Int) -> (px: [Float], w: Int, h: Int, headroom: Float)? {
    guard let src = CGImageSourceCreateWithURL(URL(fileURLWithPath: path) as CFURL, nil) else { return nil }
    let i = CGImageSourceGetPrimaryImageIndex(src)
    let opts = [kCGImageSourceDecodeRequest: kCGImageSourceDecodeToHDR] as CFDictionary
    guard let img = CGImageSourceCreateImageAtIndex(src, i, opts) else { return nil }
    let props = CGImageSourceCopyPropertiesAtIndex(src, i, nil) as? [String: Any]
    let o = (props?[kCGImagePropertyOrientation as String] as? Int) ?? 1
    let (iw, ih) = (img.width, img.height)
    let (uw, uh) = o >= 5 ? (ih, iw) : (iw, ih)
    let scale = Double(n) / Double(max(uw, uh))
    let (w, h) = (Int(Double(uw) * scale), Int(Double(uh) * scale))
    let cs = CGColorSpace(name: CGColorSpace.extendedLinearDisplayP3)!
    let info = CGBitmapInfo.floatComponents.rawValue | CGBitmapInfo.byteOrder32Little.rawValue | CGImageAlphaInfo.noneSkipLast.rawValue
    guard let ctx = CGContext(data: nil, width: w, height: h, bitsPerComponent: 32, bytesPerRow: 0, space: cs, bitmapInfo: info) else { return nil }
    ctx.interpolationQuality = .high
    let (turn, rect) = upright(o, CGFloat(w), CGFloat(h))
    ctx.concatenate(turn)
    ctx.draw(img, in: rect)
    let p = ctx.data!.bindMemory(to: Float.self, capacity: w * h * 4)
    let stride = ctx.bytesPerRow / 4
    var out = [Float](); out.reserveCapacity(w * h * 3)
    for y in 0..<h { for x in 0..<w { for c in 0..<3 { out.append(p[y * stride + x * 4 + c]) } } }
    return (out, w, h, img.contentHeadroom)
}

let a = CommandLine.arguments
guard a.count == 3 else { print("usage: hdrcmp <original> <processed>"); exit(2) }
guard let s = render(a[1], 256), let d = render(a[2], 256) else { print("cannot render"); exit(1) }
let name = (a[2] as NSString).lastPathComponent
guard s.w == d.w, s.h == d.h else { print("\(name): SIZE DIFFERS \(s.w)x\(s.h) vs \(d.w)x\(d.h)"); exit(0) }
var diff: Float = 0, mirrored: Float = 0, peakS: Float = 0, peakD: Float = 0, over: Float = 0, overDiff: Float = 0
for y in 0..<s.h { for x in 0..<s.w { for c in 0..<3 {
    let i = (y * s.w + x) * 3 + c, m = (y * s.w + (s.w - 1 - x)) * 3 + c
    diff += abs(s.px[i] - d.px[i]); mirrored += abs(s.px[i] - d.px[m])
    peakS = max(peakS, s.px[i]); peakD = max(peakD, d.px[i])
    if s.px[i] > 1 { over += 1; overDiff += abs(s.px[i] - d.px[i]) }
} } }
let n = Float(s.w * s.h * 3)
print(String(format: "%@: %dx%d headroom %.2f->%.2f peak %.2f->%.2f mean diff %.4f (mirrored control %.4f) above-white samples %.0f mean diff there %.4f",
             name, s.w, s.h, s.headroom, d.headroom, peakS, peakD, diff / n, mirrored / n, over, over > 0 ? overDiff / over : 0))
