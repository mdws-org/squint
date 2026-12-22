//! The command line's `--target` flag.

use std::process::Command;

/// A target that is not a finite number is a usage error, answered before
/// the image is opened.
#[test]
fn a_target_that_is_not_a_finite_number_is_a_usage_error() {
    for target in ["nan", "inf", "-inf"] {
        let out = Command::new(env!("CARGO_BIN_EXE_squint"))
            .args(["no-such-image.jpg", "--mode", "quality", "--target", target])
            .output()
            .expect("the squint binary runs");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(2), "--target {target}: {stderr}");
        assert!(stderr.starts_with("usage:"), "--target {target}: {stderr}");
    }
}
