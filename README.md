# Squint

[![OpenSSF Scorecard](https://api.scorecard.dev/projects/github.com/mdws-org/squint/badge)](https://scorecard.dev/viewer/?uri=github.com/mdws-org/squint)

A macOS image optimizer that compresses to a perceptual target instead of a fixed quality number.

Site: https://squint.thebenmeadows.com/

https://github.com/user-attachments/assets/e6c185ab-6be8-4cdf-8642-b2fa1c214af0

Most optimizers ask you to choose a quality setting once and then apply it to every image forever. A flat interface screenshot and a noisy photograph do not tolerate the same setting, so one number wastes bytes on the first and visibly damages the second. Squint measures perceived difference per image and finds the smallest file that stays above the threshold you set.

## Status

Working. JPEG and PNG are read and written in place. HEIC, AVIF, WebP and SVG are read and re-encoded beside the original, as a JPEG or an AVIF; GIF and TIFF are read far enough to remove their metadata; a PDF has the pictures inside it re-encoded and its own record of who wrote it removed. Builds on the releases page are signed with a Developer ID and notarized from 0.7.1, so they open like any other application. From 0.4.0 the application can update itself: Squint menu, Check for Updates. It asks once whether to check on a schedule, and every update it installs is verified against a key compiled into the build.

What runs today: a drag and drop window, six Finder Services entries, in-place replacement that preserves Finder tags, and a command line harness for measurement.

What does not exist yet: a GIF and a TIFF can only have their metadata removed; an SVG is rasterized, never optimized as a drawing; WebP is written from the command line only, and only losslessly, since lossy WebP would mean a C dependency; AVIF is written only on macOS; inside a PDF, a fax-coded page or a CMYK image is left exactly as it was, and so is a JPEG 2000 image that is not plain (the rule is under Open); an HDR gain map in the copies Shrink for Email and Shrink for Social make, which report it as removed. Balanced mode is built and parked, for the reason given under Modes.

The claims on this page about what is removed and what is kept can be checked with ExifTool; [docs/VERIFY.md](docs/VERIFY.md) shows the commands and what they returned. [SECURITY.md](SECURITY.md) describes what the engine is exposed to, how it is fuzzed, and how to report a defect privately.

## Why this exists

[ImageOptim](https://imageoptim.com) has been the reference tool in this space for over a decade, and Squint owes its interaction model to it: drop files on a window, or right-click them in Finder, and they get smaller. That part is worth preserving exactly.

Three things are missing from it. It cannot write WebP or AVIF. It produces exactly one output per input, because its job model tracks a single result per file. And its quality is a fixed number applied uniformly, so the result varies in perceived quality from image to image.

One behaviour is worth correcting rather than copying. With strip-metadata enabled, ImageOptim passes `-copy none` to jpegtran and `--strip-all` to jpegoptim. Both drop every marker, including the ICC colour profile. A Display P3 photograph from an iPhone then gets interpreted as sRGB, and its colours shift.

## Measured against ImageOptim

One 4032x3024 Display P3 photograph, on an Apple M1, with ImageOptim in lossy mode at its author's habitual quality of 74.5.

| | bytes | of original | SSIMULACRA2 | colour profile | HDR gain map |
|---|---|---|---|---|---|
| source | 1,465,453 | | | Display P3 | yes |
| Squint 0.9, fast mode | 735,751 | 50.2% | 79.14 | **Display P3** | **kept** |
| Squint before 0.9, fast mode | 401,879 | 27.4% | 76.95 | **Display P3** | dropped |
| ImageOptim | 400,965 | 27.4% | 76.95 | sRGB | dropped |

With the gain map dropped, Squint is not smaller than ImageOptim. It compresses to the same size at the same perceived quality, spends 914 bytes carrying the colour profile across, and reports the score rather than leaving you to guess. From 0.9 it keeps the gain map as well, which costs the rest: macOS only decodes a gain map beside a picture its own encoder wrote, and that encoder needs about 30% more bytes than mozjpeg for the same score. High dynamic range, below, has the detail.

One hundred files through fast mode, eight at a time, took 9 seconds on an 8 core machine.

## Install

Download the `.dmg` from [Releases](https://github.com/mdws-org/squint/releases), or with Homebrew:

```
brew install mdws-org/tap/squint
```

Or build it from source below. Either way it needs an Apple silicon Mac running macOS 14 or later; there is no Intel build.

From 0.7.1 the build is signed with a Developer ID and notarized, so it opens on first launch like any other application. Builds before that were not, and macOS refused them until allowed through System Settings, Privacy and Security, **Open Anyway**; an installed earlier build updates itself to a signed one through Check for Updates.

**Launch it once before looking for it in Finder.** The right-click entries are registered by the application itself, and they do not appear until it has run.

### Building from source

Needs Xcode, [XcodeGen](https://github.com/yonaskolb/XcodeGen), and a Rust toolchain. The Xcode build invokes `cargo` to build the engine.

```
git clone https://github.com/mdws-org/squint.git
cd squint/app
xcodegen generate
xcodebuild -scheme Squint -configuration Release -derivedDataPath build build
cp -R build/Build/Products/Release/Squint.app /Applications
open /Applications/Squint.app
```

Without `-derivedDataPath` the built application lands somewhere under `~/Library/Developer/Xcode/DerivedData` and is easy to lose.

The edition on the releases page is unsandboxed. Shrink for Email, Shrink for Social and Convert to AVIF write a new file beside the original, and the App Sandbox grants an application the file it was handed but not the folder around it. Replacing a file in place does work under the sandbox, so `app/project.yml` also defines `SquintStore`, a sandboxed edition for the Mac App Store. It offers Shrink, Shrink to a Quality Target, Remove Location Data and the recipes that replace a file in place ([docs/recipes.md](docs/recipes.md)), has no Sparkle, and is built without libimagequant, so it optimizes every PNG losslessly. Build it with `-scheme SquintStore`; the result lands in `build/Build/Products/Release-AppStore/`.

## Use

Drop images on the window, or right-click them in Finder and choose **Services**, then one of the six below. The window's picker offers the same six, so a file in a folder where Finder shows no Services entries can still be sent through any of them:

- **Squint: Shrink** does the everyday job. It encodes once at a fixed quality and measures nothing. It also takes a PDF, and rewrites it in place with the pictures inside it re-encoded and any downscaled to 150 dpi.
- **Squint: Shrink for Email** writes `name-email.jpg`, resizing to 2048 pixels on the long edge. It accepts JPEG, PNG, HEIC, AVIF, WebP and SVG, since the copy is a new file and the original's format does not matter. The original is not touched: the cap throws resolution away, and a photograph kept as documentation should not lose it because a copy was being made for an email. Measured on a 4032x3024 photograph, the copy is 129 KB, so about thirty fit under any provider's attachment limit.
- **Squint: Shrink for Social** does the same at 1440 pixels and writes `name-social.jpg`, from the same six formats. Smaller because the destinations are different: Instagram shows a feed picture 1080 pixels wide, X recompresses whatever it is given, and a Nostr client recompresses nothing at all, so what is posted is what everyone downloads. Measured on a 5712x4284 photograph, the copy is 331 KB.
- **Squint: Shrink to a Quality Target** searches for the smallest file that still meets a perceptual score. It takes a PDF as Shrink does, searching each picture inside it to the target.
- **Squint: Convert to AVIF** writes `name.avif` beside the original, at the picture's own size, searched to the quality target. It accepts JPEG, PNG, HEIC and WebP; the original is not touched. An AVIF that would be larger than the original is not written, and the entry says so.
- **Squint: Remove Location Data** takes out where and when a photograph was taken, and what took it, without touching the pixels. On a PDF it drops the document's own record of who wrote it, with what, and when.

**Squint: Remove Location Data** also accepts HEIC, which is what an iPhone camera writes by default, AVIF and WebP, which are what a browser hands you, TIFF, GIF, and PDF. It does not accept SVG, because a drawing carries no metadata block this removes. The two in-place shrinking entries do not accept HEIC because squint writes JPEG, and a JPEG must not overwrite a `.heic`; Shrink for Email, Shrink for Social and Convert to AVIF do accept it, since each writes a new file beside it.

The entries show only when everything selected is a type that entry accepts. Select a folder, or mix a HEIC into a batch for the in-place entries, and Squint is absent from the Services menu with nothing to say why. That is Finder filtering on declared types, not a broken install.

Files are replaced in place. Keep copies until you trust it.

Note that an already-open Get Info window will keep showing camera and location data after a file is processed. Finder caches that panel and does not re-read the file. Close the window and open it again.

### From Shortcuts

Squint adds one action to the Shortcuts app, **Shrink Images**. It takes pictures and PDFs, applies one treatment, and passes the results to the next action. The treatment is chosen in the action: the six above and each recipe the window lists. In the Mac App Store edition those are the recipes that replace a file in place.

The action works on copies. The files it is given are not replaced and nothing is written beside them, so the next action decides where the results go, for example **Save File**. Because nothing is written to the original's folder, the Mac App Store edition offers all six treatments here, including the three its window leaves out.

- A result keeps the name it would have in Finder: `name-email.jpg`, `name.avif`, or the original name for the treatments that replace in place.
- Shrink and Shrink to a Quality Target accept HEIC, AVIF and WebP here and return a JPEG, since no original is at risk of being overwritten.
- A file that is already as small as it will go, or has nothing to remove, is passed on unchanged.
- A file the engine refuses stops the shortcut with the file's name and the reason. So does an AVIF that would be larger than the original.
- Shrink to a Quality Target and Convert to AVIF search to a score of 80. A recipe uses its own target.
- Files are processed one at a time.

## Modes

**Fast** is the default. It encodes once at a fixed quality and evaluates no metric, which matches ImageOptim's speed.

**Quality** searches at full resolution and returns the smallest file that still meets the perceptual target. For JPEG the lever is the encoder's quality setting; for PNG it is the number of colours, since that is what PNG trades away. Neither scale predicts a perceptual score, so both are searched rather than assumed.

PNG has an option JPEG does not: leaving the pixels alone, which is identical to the source and so meets any target by construction. A perceptual target on a PNG is never unreachable, only expensive: where no reduction in colours will meet it, the result is the lossless one. Measured on a 400x300 Display P3 screenshot, a target of 80 returns 55 KB scoring 88.3, smaller than fast mode's 61 KB. A target of 90 finds no reduction that qualifies, and the answer is the 121 KB lossless file.

A PNG stored at sixteen bits a sample is never reduced in colour, in any mode. Reducing colours works at eight bits, and a file kept at sixteen is usually kept that way on purpose (a scan, a height map, a master for print), so it is recompressed and every sample comes back as it went in. The command line says `lossless (16-bit kept)`. Shrink for Email and Shrink for Social still make it smaller in pixels, at sixteen bits. Checked against the 102 valid, still sixteen-bit files of the [difftest-png](https://github.com/MrMetric/difftest-png) corpus in Lossless, Fast and Quality: the suite's reference decoder reads back the original pixels from every one.

An animated PNG is refused by every mode that re-encodes, as an animated WebP and a GIF are: the decoder hands back the first frame, and a 385 KB two-frame test file came out as a 401 byte still labelled lossless. Strip keeps the frames.

A colour profile stays valid for the file it is put back on. oxipng stores a picture whose pixels are all grey as greyscale, and PNG does not allow an RGB profile on a greyscale file: Image I/O, given one, reported no profile at all. When the source carries an RGB profile or a `cICP`, that one reduction is turned off, and the same test file reads back as Display P3.

Squint is not a PNG validator, and a PNG that breaks the format's rules is not always refused. The decoder tolerates some errors a strict one rejects, and Strip copies chunks without decoding the pixels. Of the 55 invalid files in the [difftest-png](https://github.com/MrMetric/difftest-png) corpus, the lossless path writes a valid PNG from 2 (an unknown critical chunk after the image data, and a bad checksum on trailing image data), and Strip writes one from 8, each an error in which chunks are present or in what order. A `tRNS` chunk of the wrong length is applied the way the decoder reads it, so one RGB test file with a seven-byte `tRNS` comes out with an alpha channel. A file that must be rejected when it is malformed should go through a validator first.

**An SVG** is rasterized rather than optimized: it has no pixels of its own, so the engine draws it at whatever size was asked for and writes a JPEG. That is a conversion, not an optimization, so the result goes beside the original and never over it — a drawing and a picture of a drawing are not the same file, and the drawing is the one you can still edit. Two things worth knowing. The renderer is told to ignore any file a document names, so an `<image href="file:///...">` fetches nothing: a picture handed to this program must not be able to make it read the disk. And the drawing is composited onto white before the alpha is dropped, because JPEG has none and a transparent background over black looks like a mistake. In Finder, Shrink for Email and Shrink for Social accept an SVG, since both write beside the original; the in-place entries and Remove Location Data do not.

**Strip** removes metadata and nothing else, and is the only mode that reads GIF or TIFF; HEIC is read by every mode. From a GIF it takes out comments and every application block it was not told to keep, which is how XMP and anything a future encoder invents leave without being named. It keeps the frame timing (the four bytes of each graphic control block and nothing after them), the animation loop count, the text a viewer draws into the frame (as many characters as its grid has cells), and the colour profile. The pixels are copied unchanged, so the result is identical to the input image, and only the container shrinks. An HDR gain map is kept, because it is part of the picture rather than a record of where it was taken.

What it takes out includes **the date the photograph was taken**. That is deliberate, since when a photograph was taken discloses about as much as where. But it is worth naming, because it is the one field a photograph kept as documentation cannot do without, and it is not recoverable once the file has been overwritten. Strip a copy, not the master.

**Balanced** was built and is not shipped. The design searches a downscaled proxy for the quality setting and then encodes once at full resolution. Measured on 2026-09-13, the proxy's score did not predict the full-resolution score closely enough for the result to be trusted to meet the target, so the mode is parked rather than offered.

## Metadata

Fast and Quality remove metadata as a consequence of re-encoding: the file is rebuilt from pixels, so nothing survives that is not deliberately written. Strip removes the same things without re-encoding.

For JPEG, every `APPn` segment is dropped except the ICC colour profile, along with comment segments. That covers EXIF and its embedded thumbnail, XMP, IPTC, Apple's rotation block, and C2PA content credentials. None of them are recognised individually. Anything not deliberately kept is removed, which is why provenance formats that did not exist when this was written will also go. The exception is the HDR gain map, which is put back afterwards: see below.

For PNG, only the chunks needed to render are kept: `IHDR`, `PLTE`, `IDAT`, `IEND`, `tRNS`, the colour chunks `iCCP`, `sRGB`, `gAMA`, `cHRM` and `cICP`, and the animation chunks `acTL`, `fcTL` and `fdAT`. Dropped chunks include `tEXt`, `iTXt` and `zTXt`, where image generators write prompts and seeds, along with `eXIf`, `tIME` and the `caBX` chunk carrying C2PA. Animation frames are kept because they are picture rather than provenance: dropping them leaves a still image and calls it unchanged.

The colour profile is always kept, on every path. That is worth stating precisely, because it was not true until recently: PNG re-encoding went out through an encoder that writes no colour chunks at all, so a Display P3 screenshot came back untagged and was read as sRGB. The profile is now carried over from the source, whole, after the lossless pass. It carries no personal information, and discarding it shifts the colours of every photograph taken on a modern phone. The same reasoning covers `cHRM`: a file that keeps its gamma and loses its primaries has had its colours altered just as surely.

Both strippers refuse rather than return what they managed to copy. A JPEG segment length wrong by a single byte desynchronises the walk, and returning the bytes gathered up to that point produced a headers-only file, smaller than the original and therefore passing every check downstream, which was then written over the photograph. Apple's decoder resynchronises where this one cannot, so the files that triggered it were files that still opened. A malformed image now leaves with a typed error and its original untouched.

Strip also writes back a 32 byte EXIF block holding the orientation and nothing else. Since it copies the pixels through untouched, that tag is the only thing saying which way up they go, and a portrait photograph stripped without it comes back on its side. Which way up a picture goes identifies nobody; GPS, camera identity and Apple's maker note are still gone. A JPEG with a gain map is the one exception to the last: two numbers from the maker note go back with the orientation, for the reason given under High dynamic range. A WebP's `EXIF` chunk and a PNG's `eXIf` chunk are replaced the same way, by one holding the same block without its `Exif` marker. Fast and Quality need no such block, because they turn the pixels themselves. An orientation is read only as Image I/O reads one, a SHORT from 1 to 8; a field of any other type or value is treated as no orientation.

Measured on a 4032x3024 iPhone photograph: 1,465,453 bytes to 1,442,452, with the colour profile and the gain map surviving and nothing else. Scoring the result against the original returns exactly 100, confirming the pixels are untouched.

A TIFF is a header pointing at a chain of directories, and its pixels sit wherever `StripOffsets` says. Removing a tag has two halves and needs both: the entry has to leave the directory, because a reader given a tag pointing at nothing rejects the whole file, and the bytes it pointed at have to be destroyed, because an unreferenced location is still a location to anyone reading rather than parsing. The directory is rewritten shorter in place, so nothing moves. Measured on a 4032x3024 scan: 1,496 bytes destroyed, the EXIF, GPS and maker-note groups gone, the colour profile and the picture untouched.

One trap is worth naming. A tag's declared size cannot be trusted to stay inside the metadata: on a real file the Exif directory sits at offset 8 and one of its entries reaches past 2606, which is where the first image strip begins. Zeroing on the strength of the declaration destroyed the picture. Every region the picture occupies is now collected before anything is written, and anything overlapping one is left alone. A raw file's embedded preview is a JPEG inside those regions, so its own EXIF, XMP and comments cannot be cut out either: they are overwritten where they lie, at the same length, and the EXIF is replaced with a block that holds only the orientation.

A camera raw is a TIFF as well, and what names the camera is also what tells a raw developer how to read the sensor: the Make, the Model and the maker note decide which decoder applies. Stripped of them, the pixels are intact and nothing develops them. 0.9.6 stripped one sample of each of 325 camera models other than DNGs; of the 318 whose originals LibRaw could read, it read the same sensor data back from 56 copies, different data from 153, and nothing from 109. A stripped raw is now opened again before it is written. On macOS it is opened as the kind of raw its extension names, and when the original opened and the copy does not, the file is left as it was and the message says why. A raw that macOS does not open as a raw cannot be checked that way, and neither can any raw on Linux, so a file recognised as a camera raw, by a page of sensor samples or a maker's signature, is refused there unless it is a DNG. DNG puts everything a developer needs in tags of its own, and those files strip as before: all 143 that LibRaw could read came back with the same sensor data. Converting a raw to DNG gives a file Strip can clean.

An iPhone's ProRAW is a DNG, and Strip takes the maker note and every XMP packet out of it, the ones beside its semantic mattes included. Apple's maker note holds identifiers for the photograph and the burst it belongs to beside the two headroom values, and a DNG is developed from its own tags, so nothing in it is carried. The mattes keep their pixels and the DNG tags that name them. On three ProRAW files, the original and the stripped copy decoded to HDR through Image I/O with the same headroom and peak, and a mean difference of at most 0.0016.

Two more things sit outside the tags. Samsung's phones append a trailer after a DNG that no directory names, holding the capture time to the millisecond and the mobile network's country code; it is overwritten whole, and a trailer that cannot be read leaves the file refused. Kodak's DCS cameras keep a directory of their own with the capture time, a GPS string and the original file name; it goes whole, like the Exif directory.

A HEIC is a tree of boxes rather than a stream of segments, and its EXIF and XMP sit in the same blob as the coded picture, addressed by absolute offsets. Cutting them out would move every byte after them and invalidate every one of those offsets, so their contents are overwritten where they lie instead. The file keeps a few kilobytes of dead space and loses what it was asked to lose. XMP or QuickTime metadata held in boxes inside the file's `meta` (`xml `, `bxml`, `keys`, `ilst`, `udta`) becomes `free` boxes of the same size, and the name each item carries in `iinf`, which a writer can fill with a file name, is cleared. Measured on a 4032x3024 photograph: 3,417 bytes destroyed across two items, the colour profile and HDR headroom intact, and the picture byte-identical everywhere else.

An XMP item is judged by what it holds. One holding only the properties an auxiliary image is rendered by, which is what an iPhone writes beside a gain map or a segmentation matte, is left as it is. One holding those and more, as a gain map's does after an edit in Photos, is written again in the same space from the rendering properties alone, each with the number it had. Any other XMP item becomes an empty packet, and so does one whose rendering properties cannot be told from the rest or whose rewrite would not fit in the item.

ImageIO looks like it should do this and does not. `CGImageDestinationCopyImageSource`, asked to exclude GPS and XMP, works on a JPEG and on a HEIC returns success having changed nothing — the GPS, EXIF and maker note all survive a copy that reports itself as having excluded them. That is why this is done by hand.

An AVIF is the same tree of boxes with AV1 in the tiles instead of HEVC, so it is stripped the same way: the EXIF and XMP items are overwritten where they lie and nothing moves. A file whose brand names a sequence rather than a still is refused.

A WebP is a RIFF file, a chain of chunks that nothing points into by offset, so a dropped chunk genuinely leaves and the file shrinks. The strip keeps the chunks that carry picture (`VP8 `, `VP8L`, `VP8X`, `ALPH`, `ANIM`, `ANMF`) and the colour profile (`ICCP`), and drops everything else, which is how `EXIF`, `XMP ` and anything a future encoder invents leave without being named. A chunk whose declared length runs past the end of the file is a refusal, not a best effort.

A PDF says who wrote it, with what, and when, twice: in its `/Info` dictionary and again in an XMP packet that `/Metadata` points at. Both go, and the pages are untouched. Every JavaScript action goes too, wherever a reader would run it from: the `/JavaScript` name tree, `/OpenAction`, the `/AA` trigger actions on the document, its pages, annotations and fields, and a link's `/A` and `/Next`. The result says how many scripts were removed. Comment authors and dates are removed from every annotation a reader can reach, including a form field's widgets reached through `/Fields` and `/Kids` and a comment reached only as the one another replies to. The same strip runs after a compression pass, so a document that has been shrunk has also lost its author and its scripts.

Apple writes trailing data past the end-of-image marker, where the gain map and further XMP live. Stripping stops at that marker rather than copying to the end of the file. A first implementation did not, and XMP survived.

## High dynamic range

A photograph from a recent iPhone is two images in one file. The primary is the standard range picture; behind it sits a smaller greyscale gain map saying how far to lift each pixel on a display that can show more. The two are bound together by a Multi Picture Format index. On the sample photograph above the map is 2016x1512 and 96,772 bytes, about a fifteenth of the file.

Losing it is quiet. The file still opens, still looks right on an ordinary display, and looks flat on the display it was taken for. That is the same failure as dropping the colour profile, so it is tracked and reported on every result: the window says `HDR kept` or `HDR removed`, and the command line harness prints the same.

**Strip keeps the map.** It is picture data, not a record of where the picture was taken. Its own EXIF is removed and the parameters describing how to apply it are kept, since without those it is an unreadable grey picture. The map's XMP is kept as it is only when it holds nothing but those parameters, as Apple and Google write them. When it holds more, as it does after an edit in Photos, which adds the picture's size and the time of the edit, the packet is written again from the parameters alone. Strip refuses the file and leaves it unchanged only when a parameter cannot be told from the rest: a property the renderer does not read in a rendering namespace, or a value that is not what the property holds. Any other picture in the index loses its XMP.

An iPhone does not write the headroom into the map's XMP. It is in the primary picture's EXIF, as tags 33 and 48 of Apple's maker note, and macOS shows the picture without its map when they are missing. So Strip writes those two numbers back into a JPEG that has a gain map, in an EXIF block holding them and the orientation and nothing else, as it has always done for a HEIC. Before 0.10 it did not, and a stripped iPhone JPEG kept its map, was reported as `HDR kept`, and was shown flat. The result was checked by decoding the original and the stripped file to HDR through ImageIO and comparing the pixels: on 47 photographs the two are identical.

**Shrink and Shrink to a Quality Target keep it too, when they replace the file.** The system encoder writes the picture and the map is copied across from the original as macOS read it, because macOS will not decode a gain map beside a picture any other encoder wrote. That was measured on an iPhone photograph with every other part of the file held fixed: mozjpeg's defaults, its libjpeg-turbo settings, baseline and progressive scans, the quantization tables swapped both ways, the JFIF and EXIF headers, a restart interval, and a primary as large as the original's were each refused, while the same index and map beside Apple's own primary decoded. The system encoder costs about 30% more bytes than mozjpeg at the same score, so it is used only for a photograph that has a map. It also writes a different picture beside a map than it writes alone at the same setting, so Shrink to a Quality Target measures each candidate with the map attached and returns the one it measured. Searched on the picture alone, the file written fell 0.2 to 2.5 points short of the target in all 35 runs on seven gain-map pictures made from system images on macOS 27.3; measured with the map, all 35 met it, at 1.5% to 11% more bytes (5.9% on average). The picture keeps the layout its map was drawn for and says which way up it goes with an orientation tag. An older iPhone's map is applied by two values in the maker note, tags 33 and 48, which say how bright the picture may go; those two are kept and the rest of the maker note is not. Measured on a 4032x3024 photograph from an iPhone 12, a portrait: 3,995 KB to 1,505 KB with Shrink, the headroom 4.00 before and after, and no location, camera or date left in the file.

**Convert to AVIF keeps it.** The system encoder writes the AVIF either way, so the map costs only its own bytes: on the sample photograph, 550 KB with the map against 491 KB without, from a 1,431 KB original. An AVIF is turned by a property of its container, which the system encoder does not write, so the picture is written upright and the map is turned with it. The map is carried only when it lies over the picture, its own metadata holds nothing but the numbers that apply it, and the finished AVIF reads back with the map in it. Otherwise it is left out and the row says `HDR removed`: in a test file with a place and a name planted in the map's metadata, neither reached the AVIF. A photograph from an older iPhone carries only Apple's own kind of map, and its AVIF shows its range in Apple's software and as a standard picture elsewhere. Measured on three iPhone photographs, a JPEG, a portrait JPEG from an older iPhone and a portrait HEIC: ImageIO reads each AVIF back upright with the original's headroom (2.84, 4.00 and 3.50), and each renders on an HDR display as its original does.

**Shrink for Email and Shrink for Social drop it.** They make a smaller copy to send, the original beside them keeps its range, and the copy's row says `HDR removed`.

## Design rules

These hold across every release.

**Never strip the colour profile.** Remove GPS, camera, and timestamp metadata. Keep ICC. Where the pixels are re-encoded, turn them the right way up and write no orientation tag; where they are copied through untouched, keep the tag, because it is the only thing saying which way up they go.

**Never change how a picture looks without saying so.** Colour profiles and gain maps both decide appearance rather than describe origin. Where one cannot be carried across, the result says which, rather than leaving it to be noticed on a better display months later.

**Never grow a file.** A source that is already compressed can require more bytes to match at a high target. When that happens the original is kept.

**In-place writes require a single same-format output.** A run producing two or more outputs, or a different format, must write beside the original and must not modify it.

**Complexity belongs in the preset, not at the point of use.** The Finder menu offers named destinations. It does not offer settings.

**Fail loudly.** Every refusal returns a typed error that explains itself. This domain produces failures that look like success, and a metric that returns a plausible number when it has no valid answer is worse than one that stops. Nothing is allowed to unwind out of the engine into the application: a panic crossing that boundary aborts the process, so a defect in one file would take every other file in the batch with it.

**Refuse what cannot be opened safely.** A small file can declare an enormous picture. The declared size is checked before anything is allocated, and a decoder allocation ceiling sits behind that, so a forty kilobyte file claiming sixty thousand pixels square is a typed error rather than fourteen gigabytes of allocation.

## Engine

| Component | Library | License |
|---|---|---|
| Perceptual metric | [fast-ssim2](https://github.com/imazen/fast-ssim2) | BSD-2-Clause AND BSD-3-Clause AND MIT |
| PNG quantization | [libimagequant](https://github.com/ImageOptim/libimagequant) | GPL-3.0-or-later |
| PNG optimization | [oxipng](https://github.com/shssoichiro/oxipng) | MIT |
| JPEG encoding | [mozjpeg](https://github.com/mozilla/mozjpeg) | BSD-3-Clause |
| JPEG, PNG and WebP decoding; lossless WebP encoding | [image](https://github.com/image-rs/image) | MIT OR Apache-2.0 |
| SVG rasterization | [resvg](https://github.com/linebender/resvg) | Apache-2.0 OR MIT |
| PDF object model | [lopdf](https://github.com/J-F-Liu/lopdf) | MIT |
| JPEG 2000 decoding, for the pictures inside a PDF | [j2k](https://github.com/frames-sg/j2k) | MIT OR Apache-2.0 |
| HEIC and AVIF decoding, AVIF encoding | Image I/O | Apple system framework, macOS only |

Squint is GPL-3.0 because it links libimagequant, which is the only PNG quantizer implementing a quality floor. GPL-3 rather than GPL-2 is required, because resvg is Apache-2.0 and Apache-2.0 is incompatible with GPL-2.

Three metrics were measured on the same 12 megapixel photograph, on an Apple M1, median of five runs:

| metric | time | score | licence |
|---|---|---|---|
| dssim | 0.381 s | uncalibrated | AGPL-3.0 |
| **fast-ssim2** | **0.810 s** | 87.81 | BSD-2-Clause |
| rust-av/ssimulacra2 | 1.606 s | 87.75 | BSD-2-Clause |

fast-ssim2 runs about twice as fast as `rust-av/ssimulacra2` and agrees with it to within 0.07. It is pure Rust with `#![forbid(unsafe_code)]` and dispatches NEON at runtime.

dssim is faster still and remains a candidate for search bracketing, but it is not the primary metric: its `1/SSIM-1` output is uncalibrated and carries no published visually-lossless threshold, so a target expressed in it would mean nothing to a person.

A GPU implementation was evaluated and rejected. Its own documentation disables macOS Metal testing because 12 megapixel images wedge the GPU on unified memory, and reports that the score silently becomes zero when that happens.

## Search

The search opens at a quality predicted from the target, interpolates between the probes bracketing it, and collapses its bracket rather than stopping as soon as a probe lands within tolerance. Stopping early was measured to cost 13 to 45 percent in file size, because the goal is the smallest file above a bar rather than a result near a number.

It returns the best satisfying probe rather than the bracket endpoint. Quality is not monotonic in the encoder setting for synthetic content: text and interface screenshots have been measured to invert by up to 3.5 points.

Perceptual targeting is refused below 113 pixels on the shorter side. SSIMULACRA2 misindexes its internal weight table below that size, and a visibly degraded image can score above 90.

Both sides of a comparison must be interpreted in the same colour space. Comparing a Display P3 reference against an untagged candidate shifts the score by 1.5 to 4.4 points, which exceeds the difference between any two implementations.

## Concurrency

Fast mode is bounded by core count. It peaks at 167 MB per file.

Quality mode is bounded by memory, and exceeding that bound is not merely wasteful but harmful. A 12 megapixel comparison peaks at 2.84 GB, and a whole 12 megapixel search at 3.16 GB, measured on 2026-11-07. A search's peak grows with the pixel count, about 300 bytes a pixel, so a picture whose search would need more than half of the Mac's memory is not searched (about 14 megapixels on 8 GB, 28 on 16 GB, 57 on 32 GB): it is encoded once at the fixed quality, as Shrink does, and the result says so. Sixteen files on an 8 core, 8 GB machine took 36 seconds at two concurrent, 60 at four, and 116 at eight, against about 63 seconds run one at a time.

## Command line

The engine ships with a harness, built by `cargo build --release` in `core/` and left at `core/target/release/squint`. It exists for measurement: every number on this page came from it, and the Finder entries call the same functions.

```
squint <image> [--mode fast|quality|strip] [--target <score>] [--quality <n>] [--probes <n>]

  fast     encode once at a fixed quality, measure nothing (the default)
  quality  search for the smallest file scoring at or above the target
  strip    remove metadata, leaving the pixels exactly as they were

  --target         perceptual target from 30 to 100: 70 general web, 80 high, 90 visually lossless (default 80)
  --quality        fixed quality, 1 to 100 (default 75); fast mode only
  --probes         maximum encodes during a search, 1 or more (default 6);
                   quality mode only, as is --target
  --png-quality    palette quality floor for PNG, 0 to 100, or -1 for lossless (default 70)
  --max-dimension  cap the long edge in pixels, 16 to 65535; never enlarges (default none)
  --out            write the result to this path
  --format         jpeg (default), avif, or webp; avif and webp are conversions, written beside the original
  --recipe         a named treatment: email, social, or one of your own
  --apply          with --recipe, write the result where the recipe says
  --against        score this image against another instead of encoding
  --help, -h       print this and exit
  --version, -V    print the version and exit
```

It reads every format the application reads, including a PDF, and reports what it wrote, the score where one was measured, and whether the colour profile and the HDR gain map survived. Without `--out` it writes nothing and reports what it would have done, which is how a result is measured before a file is touched. The flags, the exit codes and the recipe format are kept as they are across 1.x; [docs/COMPATIBILITY.md](docs/COMPATIBILITY.md) says what is promised and what is not.

A recipe is a treatment with a name: a mode, a format and their numbers, in a text file of `key = value` lines. Shrink for Email and Shrink for Social are the two built in (`--recipe email`, `--recipe social`); one of your own goes in `~/Library/Application Support/Squint/Recipes/` as `<id>.recipe` and is used as `--recipe <id>`; the window lists it in its picker after the built-in treatments. `--recipe` alone measures, and `--apply` writes the result where the recipe says. A file with a mistake in it is not used, and every mistake is reported with its line. The format is in [docs/recipes.md](docs/recipes.md).

### On Linux and Windows

The same harness is built for Linux (x86-64 and arm64) and Windows (x86-64) and attached to each release as `squint-cli-<version>-<platform>`, with the SHA-256 of each archive in `squint-cli-SHA256SUMS.txt`. Compare the sum before running one:

```
sha256sum -c squint-cli-SHA256SUMS.txt --ignore-missing
```

There is also a package for the systems below. Each installs the same binary as the archive, as `squint`. The `.deb` is attached to releases after 1.0.0:

| System | Command |
|---|---|
| Debian 12 or later, Ubuntu 22.04 or later | download `squint-cli_<version>_amd64.deb` or `_arm64.deb` from the release, then `sudo apt install ./squint-cli_<version>_amd64.deb` |
| Linux with Homebrew | `brew install mdws-org/tap/squint-cli` |

The Linux binary is linked against glibc 2.35, so it does not run on Debian 11, RHEL 9 or anything older. The Windows binary needs the Visual C++ runtime. On a Mac, `brew install mdws-org/tap/squint` installs the application, and `squint-cli` is not offered there.

These builds are not signed. Windows SmartScreen will say so the first time the program runs, and nothing but the sum ties the file to this repository. They are command-line only: there is no window and nothing in a file manager's menu.

They do everything that does not go through Apple's Image I/O. JPEG, PNG, WebP, GIF, TIFF, SVG and PDF behave as on a Mac. A HEIC or an AVIF can have its metadata stripped but is not decoded or written, an HDR gain map is not carried through a re-encode (Strip keeps one, since it copies the file's own bytes), and Strip does not make its check that a camera raw still opens, so it refuses those files.

## Shipped

Formats are tracked separately for reading and writing. Squint reads anything a person is likely to have, because Strip is useful on a file it cannot re-encode, while writing a format is a larger commitment.

- **0.1** — the perceptual engine, JPEG and PNG read and written in place, the colour profile kept, the Finder entries, and Strip.
- **0.2** — Shrink for Email, the first preset written beside the original with a size cap. Remove Location Data reads HEIC and TIFF.
- **0.4** — Shrink for Social. The application updates itself through Sparkle. GIF is read far enough to strip it; SVG is read and rasterized beside the original.
- **0.5** — WebP and AVIF are read, for stripping and for re-encoding beside the original.
- **0.6** — AVIF and lossless WebP are written, named on the command line with `--format`. AVIF goes through the system encoder because no pure-Rust one can embed a colour profile, so it is macOS only; WebP is lossless, because the pure-Rust encoder has no other kind, and suits what a PNG suits rather than photographs.
- **0.7** — PDF, both compression and metadata removal. The pictures inside a document are lifted out, re-encoded through the same perceptual search a standalone JPEG gets, and put back; the text, the vectors and the structure are untouched, so the document stays selectable and searchable. Resolution is capped at 150 dpi, which is where nearly all of the saving is: a 14 MB thirty-page scan comes out at 3.0 MB and an 11 MB sheet holding one uncompressed image at 183 KB. From 0.7.1 the build is signed and notarized.
- **0.8** — PDF and AVIF reach the Finder menu: Shrink and Shrink to a Quality Target take a PDF, Convert to AVIF is an entry, and Remove Location Data takes a PDF.
- **0.9** — Shrink and Shrink to a Quality Target keep an iPhone photograph's HDR gain map. The window offers all six Finder treatments. From 0.9.1, Remove Location Data leaves a HEIC with a valid, empty EXIF block, keeping the HDR range of photographs from older iPhones, and says so when there is nothing to remove. From 0.9.2, Remove Location Data also strips XMP and comments between the scans of a progressive JPEG, the EXIF in a PDF's JPEG pictures, PDF comment authors, every page of a multi-page TIFF, C2PA credentials and capture times in HEIF and AVIF, and anything in a gain map's XMP that its renderer does not read. A file it cannot read all the way through is refused, not half stripped, and a Strip that would make a file larger says so. From 0.9.3, it also removes a GeoTIFF's georeferencing and the tags in a raw file's sub-images, refuses a digitally signed PDF rather than break its signature, and says when a PDF carries attached files it does not read. From 0.9.4, it refuses a TIFF whose metadata lies where it cannot be wiped, and a raw file, such as an iPhone ProRAW DNG, whose embedded preview carries location or camera data of its own. From 0.9.5, it removes that data from the preview where it lies, keeping the preview's orientation and HDR gain map, and refuses only a preview whose gain map's XMP holds more than its rendering parameters. From 0.9.6, it strips a Blackmagic Pocket Cinema Camera 6K Pro DNG it used to refuse, and removes the time of day a cinema camera's DNG records for each frame. From 0.9.7, Window › Squint (⌘0) or a click on the Dock icon brings the window back after it is closed. From 0.9.8, it removes data hidden after the loop count or colour profile in a GIF and in a TIFF directory linked only from its Exif directory, and refuses a HEIC or AVIF whose item index sits outside its metadata box. From 0.9.9, it removes data hidden in a GIF's frame timing and text blocks, XMP and item names inside a HEIC or AVIF, and a PDF's JavaScript, keeps a WebP's and a PNG's orientation, and Shrink to a Quality Target encodes a picture too large to search in this Mac's memory once at the fixed quality, and says so. From 0.9.10, every mode refuses an encrypted PDF, which earlier versions could write out empty or without its password. Remove Location Data also removes metadata from JPEG 2000 pictures inside a PDF, from user data deeper in a HEIF movie and from the later scans of a progressive JPEG, drops data stored behind a false colour-profile tag, and refuses a PDF holding a JBIG2 picture or a JPEG, JPEG 2000 or JBIG2 picture drawn inline, which it cannot yet look inside. A file dropped twice is queued once. From 0.9.11, Remove Location Data strips a scanned PDF whose JBIG2 pictures hold no comment segment, leaving those pictures byte for byte, and refuses a PDF only when an inline picture is stored as JPEG, JPEG 2000, JBIG2 or a format it does not know. Shrink leaves alone pictures whose colours a re-encode would change: CMYK, single-ink, grey with an ICC profile, and pictures with a decode array, colour key or matte mask.
- **0.10** — Convert to AVIF keeps an HDR gain map. A 16-bit PNG stays 16-bit and is always written losslessly. Recipes: a text file naming a treatment and its settings, chosen in the window or with `squint --recipe`. Inside a PDF, a plain JPEG 2000 picture is re-encoded as a JPEG. The command line is built for Linux (x86_64, arm64) and Windows (x86_64), unsigned, with SHA-256 sums on the release page. The quality search no longer stops on a near miss with a far larger file than the target needs, and measures qualities 20 and 98 before giving up on them. Strip on an iPhone JPEG writes back the two maker note values its gain map is applied by, so the stripped photograph is no longer shown flat. A gain map whose XMP holds more than its rendering parameters, as after an edit in Photos, has that XMP rewritten from the parameters alone where it was refused before.
- **1.0** — The recipe file format and the command line are kept as they are across 1.x ([docs/COMPATIBILITY.md](docs/COMPATIBILITY.md)). The command line refuses a value outside a flag's range, a flag given twice and a flag the mode has no use for, where 0.10 clamped or ignored them, and answers `--help` and `--version`. SVG files are drawn with resvg 0.51.

## Open

- Lossy WebP, which would mean a C dependency.
- AVIF written anywhere but macOS, which would mean a pure-Rust encoder that can embed a colour profile.
- Inside a PDF, a fax-coded page and a CMYK image are left as they were. A JPEG 2000 image is re-encoded as a JPEG when it is plain: eight bits a channel, sRGB or grey, with no palette, alpha or embedded profile inside the JPEG 2000 data, and no colour profile named for it in the PDF. Any other JPEG 2000 image is left as it was. The 150 dpi cap is not a control.
- Balanced mode, parked for the reason under Modes.
- A Finder Sync extension, so the presets are a submenu rather than six entries under Services.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE). The copyright holders add one permission under section 7, for conveying Squint through an application store such as the Mac App Store; [LICENSE-APP-STORE.md](LICENSE-APP-STORE.md) states it and its conditions. Contributions are accepted under both.

What Squint does and does not send over the network is in [PRIVACY.md](PRIVACY.md).
