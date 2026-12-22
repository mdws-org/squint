//! `--recipe` and `--apply` on the command line, through the built binary.

use std::path::{Path, PathBuf};
use std::process::Command;

const FIXTURE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/orientation-6.png");

/// A scratch folder holding a copy of the fixture as `pic.png`.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("squint-recipe-cli-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("a scratch folder");
    std::fs::copy(FIXTURE, dir.join("pic.png")).expect("the fixture");
    dir
}

/// Run the binary; returns whether it succeeded and everything it printed.
fn squint(args: &[&str]) -> (bool, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_squint")).args(args).output().expect("the binary runs");
    let said = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    (out.status.success(), said)
}

fn names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> =
        std::fs::read_dir(dir).expect("readable").map(|e| e.expect("entry").file_name().to_string_lossy().into_owned()).collect();
    names.sort();
    names
}

#[test]
fn a_recipe_alone_measures_and_writes_nothing() {
    let dir = scratch("measure");
    let pic = dir.join("pic.png");
    let (ok, said) = squint(&[pic.to_str().expect("utf-8"), "--recipe", "email"]);
    assert!(ok, "{said}");
    assert!(said.contains("--apply would write") && said.contains("pic-email.png"), "{said}");
    assert_eq!(names(&dir), ["pic.png"]);
    std::fs::remove_dir_all(dir).expect("cleans up");
}

#[test]
fn apply_writes_beside_the_original_and_never_over_a_file_already_there() {
    let dir = scratch("apply");
    let pic = dir.join("pic.png");
    let original = std::fs::read(&pic).expect("readable");
    let (ok, said) = squint(&[pic.to_str().expect("utf-8"), "--recipe", "email", "--apply"]);
    assert!(ok, "{said}");
    assert_eq!(names(&dir), ["pic-email.png", "pic.png"]);
    assert_eq!(std::fs::read(&pic).expect("readable"), original, "the original was changed");

    // A second run finds the copy there and leaves it alone.
    std::fs::write(dir.join("pic-email.png"), b"kept").expect("writes");
    let (ok, said) = squint(&[pic.to_str().expect("utf-8"), "--recipe", "email", "--apply"]);
    assert!(!ok, "{said}");
    assert!(said.contains("already exists"), "{said}");
    assert_eq!(std::fs::read(dir.join("pic-email.png")).expect("readable"), b"kept");
    std::fs::remove_dir_all(dir).expect("cleans up");
}

#[test]
fn a_recipe_file_named_without_a_folder_is_read_as_a_path_and_its_suffix_is_used() {
    let dir = scratch("path");
    std::fs::write(dir.join("mine.recipe"), "name = Mine\nmode = fast\npng-quality = -1\nsuffix = _s\n").expect("writes");
    // A bare `mine.recipe` is a path, relative to the folder the command runs in.
    let out = Command::new(env!("CARGO_BIN_EXE_squint"))
        .current_dir(&dir)
        .args(["pic.png", "--recipe", "mine.recipe", "--apply"])
        .output()
        .expect("the binary runs");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(names(&dir), ["mine.recipe", "pic.png", "pic_s.png"]);
    std::fs::remove_dir_all(dir).expect("cleans up");
}

#[test]
fn the_flags_a_recipe_decides_are_refused_beside_it() {
    let dir = scratch("flags");
    let pic = dir.join("pic.png");
    for (flag, value) in [
        ("--mode", "quality"),
        ("--format", "avif"),
        ("--max-dimension", "99"),
        ("--target", "70"),
        ("--quality", "50"),
        ("--png-quality", "40"),
    ] {
        for order in [["--recipe", "email", flag, value], [flag, value, "--recipe", "email"]] {
            let mut args = vec![pic.to_str().expect("utf-8")];
            args.extend(order);
            args.push("--apply");
            let (ok, said) = squint(&args);
            assert!(!ok, "{flag} was accepted beside --recipe: {said}");
            assert!(said.contains(flag) && said.contains("--recipe"), "{said}");
        }
    }
    assert_eq!(names(&dir), ["pic.png"], "something was written");
    std::fs::remove_dir_all(dir).expect("cleans up");
}

#[test]
fn a_recipe_that_would_land_on_the_original_writes_nothing() {
    let dir = scratch("alias");
    // The name is what the destination is worked out from; the engine is not
    // reached, so the file need not be an AVIF.
    let pic = dir.join("pic.AVIF");
    std::fs::rename(dir.join("pic.png"), &pic).expect("renames");
    let original = std::fs::read(&pic).expect("readable");
    let recipe = dir.join("a.recipe");
    std::fs::write(&recipe, "name = A\nmode = fast\nformat = avif\nmax-dimension = 32\n").expect("writes");
    let (ok, said) = squint(&[pic.to_str().expect("utf-8"), "--recipe", recipe.to_str().expect("utf-8"), "--apply"]);
    assert!(!ok, "{said}");
    assert!(said.contains("over the original"), "{said}");
    assert_eq!(std::fs::read(&pic).expect("readable"), original);
    std::fs::remove_dir_all(dir).expect("cleans up");
}

#[test]
fn apply_needs_a_recipe_and_will_not_take_out_as_well() {
    let dir = scratch("needs");
    let pic = dir.join("pic.png");
    let (ok, said) = squint(&[pic.to_str().expect("utf-8"), "--apply"]);
    assert!(!ok && said.contains("--recipe"), "{said}");
    let other = dir.join("x.png");
    let (ok, said) =
        squint(&[pic.to_str().expect("utf-8"), "--recipe", "email", "--apply", "--out", other.to_str().expect("utf-8")]);
    assert!(!ok && said.contains("--out"), "{said}");
    assert_eq!(names(&dir), ["pic.png"]);
    std::fs::remove_dir_all(dir).expect("cleans up");
}

#[test]
fn a_recipe_with_a_mistake_is_not_used() {
    let dir = scratch("broken");
    let pic = dir.join("pic.png");
    let recipe = dir.join("broken.recipe");
    std::fs::write(&recipe, "name = Broken\nmode = strip\nsuffix = -s\ncolour = red\n").expect("writes");
    let (ok, said) = squint(&[pic.to_str().expect("utf-8"), "--recipe", recipe.to_str().expect("utf-8"), "--apply"]);
    assert!(!ok, "{said}");
    assert!(said.contains("line 3") && said.contains("line 4") && said.contains("colour"), "{said}");
    assert_eq!(names(&dir), ["broken.recipe", "pic.png"]);
    std::fs::remove_dir_all(dir).expect("cleans up");
}
