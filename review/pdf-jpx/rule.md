# JPEG 2000 pictures inside a PDF: the rule

Written before the code. Shrink and Shrink to a Quality Target (the fast and quality modes) decode a picture stored under `JPXDecode` and write it back as a JPEG under `DCTDecode`, when every condition below holds. A picture that fails any of them keeps the bytes it arrived with. Strip does not change: it removes a JPEG 2000 picture's metadata and leaves its codestream alone.

## The picture's dictionary

1. `/Filter` names `JPXDecode` and nothing else, as a name or a one-element array.
2. There is no `/DecodeParms` and no `/DecodeParams`.
3. The picture passes the conditions every re-encoded picture passes (`reencodable`): no `/Decode`, no `/ImageMask`, no colour-key `/Mask`, `/SMaskInData` absent or 0, no soft mask with `/Matte`, none of the inline abbreviations.
4. `/ColorSpace` is present and is `DeviceRGB`, `DeviceGray`, or `ICCBased` over three components. A picture with no `/ColorSpace` takes its colour from the JPEG 2000 data, and one in any other space would change colour; both are left alone.
5. `/Width` and `/Height` are present, each at least the smallest side the engine scores, and their product is within `MAX_PIXELS`.

## The JPEG 2000 data

6. It is a JP2 file: it opens with the signature box, and holds at the top level exactly one `jp2h` box, exactly one `jp2c` box, a file type box, and otherwise only the metadata boxes Strip removes (`xml `, `uuid`, `uinf`, `jp2i`, `free`, `asoc`, `lbl `, `nlst`). Any other box, a JPX compositing or reader-requirements box included, leaves the picture alone. A bare codestream is left alone, because nothing in it says what its components are.
7. `jp2h` holds exactly one `ihdr`, exactly one `colr`, and otherwise only resolution boxes (`res `). Any other box leaves the picture alone: no per-component depths (`bpcc`), palette (`pclr`), channel mapping (`cmap`) or channel definitions (`cdef`), and no second colour specification.
8. `ihdr` gives the width and height the dictionary gives, a component count equal to the colour space's (3, or 1 for `DeviceGray`), and a depth byte of 7 (eight bits, unsigned) and a compression type of 7.
9. The `colr` box uses the enumerated method (1) and names sRGB (16) for three components or greyscale (17) for one. sYCC, an embedded profile and every other value are left alone: readers disagree about whether the dictionary's colour space overrides them.

## The decode

10. The decoder returns exactly as many component planes as the colour space has, with no alpha, each plane the picture's full width and height, eight bits, unsigned, one byte a sample, not subsampled.
11. Any decoder error, including its own memory limit, leaves the picture alone. It never stops the document from being rewritten.
12. The samples are taken as the decoder's component values (after the codestream's own colour transform) with no colour conversion: a reader interprets them through the dictionary's colour space, and so does the JPEG written back.

## What is written

13. The picture goes through the same encoder a `DCTDecode` or raw picture goes through, including the resolution cap, and is kept only when the result is smaller than the JPEG 2000 data.
14. The dictionary then says `/Filter /DCTDecode`, the new width and height, `/BitsPerComponent 8`, and has no `/SMaskInData`. An `ICCBased` space over three components is kept; `DeviceGray` becomes `DeviceRGB`.
15. A picture that is left alone is byte for byte what it was, apart from the metadata removal every mode already performs.
