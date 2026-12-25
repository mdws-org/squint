//! Malformed files the command line refuses.

use std::process::Command;

/// A PNG whose palette chunk is not whole colours is refused with exit
/// status 1 and a message naming the palette, in every mode that decodes it.
#[test]
fn a_png_palette_that_is_not_whole_colours_is_refused() {
    let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/plte-length-10.png");
    for mode in [&[][..], &["--mode", "quality"], &["--format", "avif"], &["--format", "webp"]] {
        let out = Command::new(env!("CARGO_BIN_EXE_squint")).arg(fixture).args(mode).output().expect("the squint binary runs");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{mode:?}: {stderr}");
        assert!(stderr.contains("palette is not a whole number of colours"), "{mode:?}: {stderr}");
        assert!(!stderr.contains("panicked"), "{mode:?}: {stderr}");
    }
}
