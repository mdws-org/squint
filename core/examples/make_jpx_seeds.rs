//! Writes the seed corpus for the `jpx` fuzz target into fuzz/seeds/jpx/.
//!
//! Without seeds the fuzzer rarely builds the box chain a JP2 file opens
//! with, so the codestream checks and the decoder behind them are barely
//! reached. Each seed is a 16 by 16 lossless JP2 file that squint decodes:
//! three sRGB components, and one of greyscale. The output is the same on
//! every run. Run from `core` with `cargo run --example make_jpx_seeds`.

fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
    let mut b = ((body.len() + 8) as u32).to_be_bytes().to_vec();
    b.extend_from_slice(kind);
    b.extend_from_slice(body);
    b
}

fn jp2(components: u16) -> Vec<u8> {
    const SIDE: u32 = 16;
    let samples: Vec<u8> = (0..SIDE * SIDE * u32::from(components)).map(|i| (i * 7 % 251) as u8).collect();
    let picture = j2k::J2kLosslessSamples { data: &samples, width: SIDE, height: SIDE, components, bit_depth: 8, signed: false };
    let codestream = j2k::encode_j2k_lossless(picture, &j2k::J2kLosslessEncodeOptions::default()).expect("a codestream").codestream;

    let mut ihdr = [SIDE.to_be_bytes(), SIDE.to_be_bytes()].concat();
    ihdr.extend(components.to_be_bytes());
    ihdr.extend([7, 7, 0, 0]);
    let colr = [1, 0, 0, 0, 0, 0, if components == 3 { 16 } else { 17 }];

    let mut file = b"\x00\x00\x00\x0cjP  \r\n\x87\n".to_vec();
    file.extend(boxed(b"ftyp", b"jp2 \x00\x00\x00\x00jp2 "));
    file.extend(boxed(b"jp2h", &[boxed(b"ihdr", &ihdr), boxed(b"colr", &colr)].concat()));
    file.extend(boxed(b"jp2c", &codestream));
    file
}

fn main() {
    let out = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("fuzz/seeds/jpx");
    std::fs::create_dir_all(&out).expect("the seed folder");
    for (name, components) in [("rgb.jp2", 3), ("grey.jp2", 1)] {
        let file = jp2(components);
        assert!(squint_core::pdf::fuzz_jpx(&file).is_some(), "{name} is not read");
        std::fs::write(out.join(name), file).expect("the seed");
    }
}
