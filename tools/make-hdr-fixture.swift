// Write core/tests/fixtures/hdr-gain-map.jpg: a 640x480 picture drawn from
// arithmetic, with its highlights lifted to four times white in a float
// buffer, written by Image I/O as a JPEG with an ISO 21496-1 gain map.
//
//   swiftc -O tools/make-hdr-fixture.swift -o make-hdr-fixture
//   ./make-hdr-fixture core/tests/fixtures/hdr-gain-map.jpg
//
// The picture holds smooth ramps, edges and fixed noise so that a quality
// search on it behaves as it does on a photograph, and nothing in it is
// anyone's photograph. Needs macOS 15 or later.

import CoreGraphics
import Foundation
import ImageIO
import UniformTypeIdentifiers

let a = CommandLine.arguments
guard a.count == 2 else { print("usage: make-hdr-fixture <out.jpg>"); exit(2) }
let (w, h) = (640, 480)
let headroom: Float = 4
let cs = CGColorSpace(name: CGColorSpace.extendedLinearDisplayP3)!
let info = CGBitmapInfo.floatComponents.rawValue | CGBitmapInfo.byteOrder32Little.rawValue | CGImageAlphaInfo.noneSkipLast.rawValue
let ctx = CGContext(data: nil, width: w, height: h, bitsPerComponent: 32, bytesPerRow: 0, space: cs, bitmapInfo: info)!
let p = ctx.data!.bindMemory(to: Float.self, capacity: ctx.bytesPerRow / 4 * h)
let stride = ctx.bytesPerRow / 4
var seed: UInt32 = 0x9E3779B9
func noise() -> Float { seed = seed &* 1664525 &+ 1013904223; return Float(seed >> 8) / Float(1 << 24) }
for y in 0..<h { for x in 0..<w {
    let (fx, fy) = (Float(x) / Float(w), Float(y) / Float(h))
    let disc: Float = hypotf(fx - 0.7, fy - 0.35) < 0.18 ? 1 : 0
    let bars: Float = (x / 16 + y / 24) % 2 == 0 ? 0.08 : 0
    var rgb = [0.15 + 0.6 * fx + bars, 0.1 + 0.5 * fy + 0.3 * disc, 0.45 - 0.3 * fx * fy + 0.2 * sinf(fx * 40) * sinf(fy * 30)]
    for c in 0..<3 { rgb[c] = max(0, min(1, rgb[c] + 0.16 * (noise() - 0.5))) }
    let lift = 1 + (headroom - 1) * disc * (0.5 + 0.5 * fx)
    let i = y * stride + x * 4
    for c in 0..<3 { p[i + c] = rgb[c] * rgb[c] * lift }
    p[i + 3] = 1
} }
let hdr = CGImageCreateCopyWithContentHeadroom(headroom, ctx.makeImage()!)!
let dst = CGImageDestinationCreateWithURL(URL(fileURLWithPath: a[1]) as CFURL, UTType.jpeg.identifier as CFString, 1, nil)!
let opts: [CFString: Any] = [kCGImageDestinationLossyCompressionQuality: 0.97, kCGImageDestinationEncodeRequest: kCGImageDestinationEncodeToISOGainmap]
CGImageDestinationAddImage(dst, hdr, opts as CFDictionary)
guard CGImageDestinationFinalize(dst) else { print("Image I/O refused to write \(a[1])"); exit(1) }
print("wrote \(a[1])")
