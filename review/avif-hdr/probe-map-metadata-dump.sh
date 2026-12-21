cd ~/squint-avifhdr/probe && cat > xmp.swift <<'SW'
import Foundation
import ImageIO
for path in CommandLine.arguments.dropFirst() {
    guard let src = CGImageSourceCreateWithURL(URL(fileURLWithPath: path) as CFURL, nil) else { continue }
    for (n, k) in [("iso", kCGImageAuxiliaryDataTypeISOGainMap), ("apple", kCGImageAuxiliaryDataTypeHDRGainMap)] {
        guard let d = CGImageSourceCopyAuxiliaryDataInfoAtIndex(src, CGImageSourceGetPrimaryImageIndex(src), k) as? [String: Any] else { continue }
        print("=====", (path as NSString).lastPathComponent, n)
        guard let m = d[kCGImageAuxiliaryDataInfoMetadata as String] else { print("no metadata"); continue }
        let md = m as! CGImageMetadata
        if let x = CGImageMetadataCreateXMPData(md, nil) as Data? { print(String(decoding: x, as: UTF8.self)) } else { print("no xmp data") }
    }
}
SW
swiftc -O xmp.swift -o xmp 2>&1 | grep -v warning | head -3
./xmp ~/squint-assets/img/sample.jpg ~/squint-hdr/hdrexp/IMG_0172.HEIC planted-apple.jpg 2>&1 | grep -v '^ *$' | cut -c1-400 | head -90
