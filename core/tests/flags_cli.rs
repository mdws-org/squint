//! What the command line does with a flag value it cannot use, and with
//! `--help` and `--version`. Every case is answered before the image is
//! opened, so none of them needs one.

use std::process::Command;

fn run(args: &[&str]) -> (Option<i32>, String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_squint")).args(args).output().expect("the squint binary runs");
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

/// Arguments after the image name, and what the one line on standard error
/// must begin with. All of them exit 2.
const REFUSED: &[(&[&str], &str)] = &[
    (&["--mode", "bogus"], "--mode takes fast, quality or strip"),
    (&["--mode", "quality", "--target", "29.9"], "--target takes a number from 30 to 100"),
    (&["--mode", "quality", "--target", "100.1"], "--target takes a number from 30 to 100"),
    (&["--quality", "0"], "--quality takes a number from 1 to 100"),
    (&["--quality", "100.5"], "--quality takes a number from 1 to 100"),
    (&["--quality", "-3"], "--quality takes a number from 1 to 100"),
    (&["--quality", "nan"], "--quality takes a number from 1 to 100"),
    (&["--mode", "quality", "--probes", "0"], "--probes takes a whole number, 1 or more"),
    (&["--png-quality", "-2"], "--png-quality takes a whole number from -1 to 100"),
    (&["--png-quality", "101"], "--png-quality takes a whole number from -1 to 100"),
    (&["--max-dimension", "0"], "--max-dimension takes a whole number from 16 to 65535"),
    (&["--max-dimension", "15"], "--max-dimension takes a whole number from 16 to 65535"),
    (&["--max-dimension", "65536"], "--max-dimension takes a whole number from 16 to 65535"),
    (&["--quality", "60", "--quality", "90"], "--quality was given twice"),
    (&["--out", "a.jpg", "--out", "b.jpg"], "--out was given twice"),
    (&["--mode", "fast", "--mode", "strip"], "--mode was given twice"),
    (&["--max-dimension", "2048", "--max-dimension", "2048"], "--max-dimension was given twice"),
];

/// A value that is not a number of the kind the flag takes gets the usage
/// text, as a `--target` that is not a number does.
#[test]
fn a_value_that_is_not_a_whole_number_is_a_usage_error() {
    for flags in [["--probes", "1.5"], ["--png-quality", "50.5"], ["--max-dimension", "16.5"], ["--probes", "-1"]] {
        let (code, _, stderr) = run(&["no-such-image.jpg", flags[0], flags[1]]);
        assert_eq!(code, Some(2), "{flags:?}: {stderr}");
        assert!(stderr.starts_with("usage:"), "{flags:?}: {stderr}");
    }
}

#[test]
fn a_value_a_flag_cannot_use_is_refused_by_name() {
    for (flags, message) in REFUSED {
        let mut args = vec!["no-such-image.jpg"];
        args.extend_from_slice(flags);
        let (code, _, stderr) = run(&args);
        assert_eq!(code, Some(2), "{flags:?}: {stderr}");
        assert!(stderr.starts_with(message), "{flags:?}: {stderr}");
        assert_eq!(stderr.lines().count(), 1, "{flags:?}: {stderr}");
    }
}

/// A flag the chosen mode has no use for, and what standard error must
/// begin with. The mode is the default, fast, where none is given.
const NOT_FOR_THIS_MODE: &[(&[&str], &str)] = &[
    (&["--target", "80"], "--target goes with --mode quality"),
    (&["--mode", "fast", "--target", "80"], "--target goes with --mode quality"),
    (&["--target", "80", "--mode", "fast"], "--target goes with --mode quality"),
    (&["--probes", "4"], "--probes goes with --mode quality"),
    (&["--mode", "quality", "--quality", "60"], "--quality goes with --mode fast"),
    (&["--quality", "60", "--mode", "quality"], "--quality goes with --mode fast"),
    (&["--mode", "strip", "--target", "80"], "--target cannot be given with --mode strip"),
    (&["--mode", "strip", "--quality", "60"], "--quality cannot be given with --mode strip"),
    (&["--mode", "strip", "--probes", "4"], "--probes cannot be given with --mode strip"),
    (&["--mode", "strip", "--png-quality", "40"], "--png-quality cannot be given with --mode strip"),
    (&["--mode", "strip", "--max-dimension", "2048"], "--max-dimension cannot be given with --mode strip"),
    (&["--mode", "strip", "--format", "avif"], "--format cannot be given with --mode strip"),
    (&["--format", "webp", "--mode", "strip"], "--format cannot be given with --mode strip"),
    (&["--mode", "fast", "--probes", "4"], "--probes goes with --mode quality"),
    (&["--probes", "4", "--mode", "fast"], "--probes goes with --mode quality"),
    (&["--target", "80", "--mode", "strip"], "--target cannot be given with --mode strip"),
    (&["--quality", "60", "--mode", "strip"], "--quality cannot be given with --mode strip"),
    (&["--probes", "4", "--mode", "strip"], "--probes cannot be given with --mode strip"),
    (&["--png-quality", "40", "--mode", "strip"], "--png-quality cannot be given with --mode strip"),
    (&["--max-dimension", "2048", "--mode", "strip"], "--max-dimension cannot be given with --mode strip"),
    (&["--format", "avif", "--mode", "strip"], "--format cannot be given with --mode strip"),
    (&["--mode", "strip", "--format", "webp"], "--format cannot be given with --mode strip"),
    // Both built-in recipes are fast mode.
    (&["--recipe", "email", "--probes", "4"], "--probes goes with --mode quality"),
    (&["--probes", "4", "--recipe", "social"], "--probes goes with --mode quality"),
];

#[test]
fn a_flag_the_mode_has_no_use_for_is_refused() {
    for (flags, message) in NOT_FOR_THIS_MODE {
        let mut args = vec!["no-such-image.jpg"];
        args.extend_from_slice(flags);
        let (code, _, stderr) = run(&args);
        assert_eq!(code, Some(2), "{flags:?}: {stderr}");
        assert!(stderr.starts_with(message), "{flags:?}: {stderr}");
        assert_eq!(stderr.lines().count(), 1, "{flags:?}: {stderr}");
    }
}

/// Every flag with the mode it belongs to gets as far as the image.
#[test]
fn a_flag_with_its_own_mode_is_accepted() {
    let accepted: &[&[&str]] = &[
        &["--quality", "60"],
        &["--mode", "fast", "--quality", "60", "--png-quality", "40", "--max-dimension", "2048", "--format", "avif"],
        &["--mode", "quality", "--target", "70", "--probes", "4", "--png-quality", "40", "--max-dimension", "2048"],
        &["--mode", "quality", "--format", "webp"],
        &["--mode", "strip", "--out", "elsewhere.jpg"],
        &["--mode", "strip", "--format", "jpeg"],
        &["--format", "jpeg", "--mode", "strip"],
        &["--target", "70", "--probes", "4", "--mode", "quality"],
        &["--out", "elsewhere.jpg", "--mode", "strip"],
        &["--recipe", "email"],
        &["--recipe", "social", "--out", "elsewhere.jpg"],
    ];
    for flags in accepted {
        let mut args = vec!["no-such-image.jpg"];
        args.extend_from_slice(flags);
        let (code, _, stderr) = run(&args);
        assert_eq!(code, Some(1), "{flags:?}: {stderr}");
        assert!(stderr.starts_with("could not read no-such-image.jpg"), "{flags:?}: {stderr}");
    }
}

/// The ends of each range are inside it: these get as far as the image,
/// which is not there.
#[test]
fn the_ends_of_each_range_are_accepted() {
    let accepted: &[&[&str]] = &[
        &["--mode", "quality", "--target", "30"],
        &["--mode", "quality", "--target", "100"],
        &["--quality", "1"],
        &["--quality", "100"],
        &["--mode", "quality", "--probes", "1"],
        &["--png-quality", "-1"],
        &["--png-quality", "100"],
        &["--max-dimension", "16"],
        &["--max-dimension", "65535"],
        &["--mode", "strip"],
        &["--mode", "fast"],
        &["--mode", "quality"],
    ];
    for flags in accepted {
        let mut args = vec!["no-such-image.jpg"];
        args.extend_from_slice(flags);
        let (code, _, stderr) = run(&args);
        assert_eq!(code, Some(1), "{flags:?}: {stderr}");
        assert!(stderr.starts_with("could not read no-such-image.jpg"), "{flags:?}: {stderr}");
    }
}

#[test]
fn help_goes_to_standard_output_and_succeeds() {
    for args in [&["--help"][..], &["-h"], &["no-such-image.jpg", "--help"], &["no-such-image.jpg", "-h"]] {
        let (code, stdout, stderr) = run(args);
        assert_eq!(code, Some(0), "{args:?}: {stderr}");
        assert!(stdout.starts_with("usage: squint <image> [--mode fast|quality|strip]"), "{args:?}: {stdout}");
        assert!(stderr.is_empty(), "{args:?}: {stderr}");
    }
}

#[test]
fn version_prints_the_version_and_succeeds() {
    for flag in ["--version", "-V"] {
        let (code, stdout, stderr) = run(&[flag]);
        assert_eq!(code, Some(0), "{flag}: {stderr}");
        assert_eq!(stdout, format!("squint {}\n", env!("CARGO_PKG_VERSION")), "{flag}");
    }
}
