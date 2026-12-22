//! Recipes: a named treatment read from a text file.
//!
//! The rule is `docs/recipes.md`. A recipe is used only when its whole file is
//! valid, and every problem in a file is reported with its line, so that a
//! mistyped key is an error someone reads and not a setting silently left at
//! its default.

use crate::{Mode, OutputFormat};

/// The largest recipe file read.
pub const MAX_BYTES: usize = 4096;

/// The recipes that ship inside Squint, by id.
pub const BUILT_IN: [(&str, &str); 2] = [
    ("email", include_str!("../recipes/email.recipe")),
    ("social", include_str!("../recipes/social.recipe")),
];

#[derive(Debug, Clone, PartialEq)]
pub struct Recipe {
    pub name: String,
    pub mode: Mode,
    /// `Jpeg` or `Avif`. `Jpeg` keeps a PNG a PNG and a PDF a PDF, as it does
    /// everywhere else in the engine.
    pub format: OutputFormat,
    pub max_dimension: Option<u32>,
    pub suffix: Option<String>,
    pub target: f64,
    pub quality: u8,
    /// The colour floor for a PNG, or -1 for lossless.
    pub png_quality: i8,
    pub summary: Option<String>,
}

impl Recipe {
    /// Whether the result replaces the file it was made from.
    pub fn writes_in_place(&self) -> bool {
        self.suffix.is_none() && self.format == OutputFormat::Jpeg
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    TooLarge,
    NotUtf8,
    NotAPair,
    UnknownKey,
    DuplicateKey,
    BadValue,
    MissingKey,
    Conflict,
}

impl Kind {
    /// The name `docs/recipes.md` gives this kind.
    pub fn name(self) -> &'static str {
        match self {
            Kind::TooLarge => "too-large",
            Kind::NotUtf8 => "not-utf8",
            Kind::NotAPair => "not-a-pair",
            Kind::UnknownKey => "unknown-key",
            Kind::DuplicateKey => "duplicate-key",
            Kind::BadValue => "bad-value",
            Kind::MissingKey => "missing-key",
            Kind::Conflict => "conflict",
        }
    }
}

/// One thing wrong with a recipe file. `line` counts from 1, and is 0 for a
/// problem with the file as a whole.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub line: usize,
    pub kind: Kind,
    /// The key the problem is about, where there is one.
    pub key: Option<String>,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let key = self.key.as_deref().unwrap_or("");
        match self.kind {
            Kind::TooLarge => write!(f, "the file is over {MAX_BYTES} bytes"),
            Kind::NotUtf8 => write!(f, "the file is not UTF-8 text"),
            Kind::NotAPair => write!(f, "line {}: not `key = value`", self.line),
            Kind::UnknownKey => write!(f, "line {}: `{key}` is not a key a recipe has", self.line),
            Kind::DuplicateKey => write!(f, "line {}: `{key}` is given twice", self.line),
            Kind::BadValue => write!(f, "line {}: that is not a value `{key}` takes", self.line),
            Kind::MissingKey => write!(f, "`{key}` is missing"),
            Kind::Conflict => write!(f, "line {}: `{key}` cannot go with the rest of this recipe", self.line),
        }
    }
}

const KEYS: [&str; 9] =
    ["name", "mode", "format", "max-dimension", "suffix", "target", "quality", "png-quality", "summary"];

/// Whether `id` can name a recipe: what its file is called, without `.recipe`.
pub fn valid_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !id.starts_with('-')
}

/// A built-in recipe by id.
pub fn built_in(id: &str) -> Option<Recipe> {
    let (_, text) = BUILT_IN.iter().find(|(name, _)| *name == id)?;
    parse(text.as_bytes()).ok()
}

/// The folder recipes are read from, where the platform has one.
pub fn folder() -> Option<std::path::PathBuf> {
    let var = |name: &str| std::env::var_os(name).filter(|v| !v.is_empty()).map(std::path::PathBuf::from);
    if cfg!(target_os = "macos") {
        Some(var("HOME")?.join("Library/Application Support/Squint/Recipes"))
    } else if cfg!(windows) {
        Some(var("APPDATA")?.join("Squint").join("Recipes"))
    } else {
        Some(var("XDG_CONFIG_HOME").or_else(|| Some(var("HOME")?.join(".config")))?.join("squint/recipes"))
    }
}

/// Find the recipe a command line names: a path when it holds a separator or
/// ends in `.recipe`, a built-in by its id, and otherwise `<id>.recipe` in the
/// recipes folder. The error is the whole of what to tell the person.
pub fn load(named: &str) -> Result<Recipe, String> {
    let is_path = named.contains(std::path::MAIN_SEPARATOR) || named.contains('/') || named.ends_with(".recipe");
    let path = if is_path {
        std::path::PathBuf::from(named)
    } else if let Some(recipe) = built_in(named) {
        return Ok(recipe);
    } else if valid_id(named) {
        folder().ok_or("there is no recipes folder on this system")?.join(format!("{named}.recipe"))
    } else {
        return Err(format!("`{named}` is not a recipe id: lower case letters, digits and `-`, at most 32"));
    };
    let shown = path.display();
    // Read one byte past the limit and no further, so that a file of any size
    // costs the same to refuse.
    let mut bytes = Vec::new();
    let file = std::fs::File::open(&path).map_err(|e| format!("could not read the recipe {shown}: {e}"))?;
    std::io::Read::read_to_end(&mut std::io::Read::take(file, MAX_BYTES as u64 + 1), &mut bytes)
        .map_err(|e| format!("could not read the recipe {shown}: {e}"))?;
    parse(&bytes).map_err(|problems| {
        let lines: Vec<String> = problems.iter().map(|p| format!("  {p}")).collect();
        format!("the recipe {shown} was not used:\n{}", lines.join("\n"))
    })
}

/// Where a recipe writes its result for the file at `source`, given the
/// extension of what was written. `None` is in place.
pub fn destination(recipe: &Recipe, source: &std::path::Path, extension: &str) -> Option<std::path::PathBuf> {
    if recipe.writes_in_place() {
        return None;
    }
    let stem = source.file_stem()?.to_string_lossy();
    let name = format!("{stem}{}.{extension}", recipe.suffix.as_deref().unwrap_or(""));
    Some(source.with_file_name(name))
}

/// Digits only, short enough that the number cannot overflow.
fn whole(value: &str) -> Option<u32> {
    ((1..=6).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())).then(|| value.parse().ok())?
}

/// Characters, none of them a control character, between `least` and `most`.
fn text(value: &str, most: usize) -> Option<String> {
    let count = value.chars().count();
    ((1..=most).contains(&count) && !value.chars().any(char::is_control)).then(|| value.to_string())
}

/// Read a recipe, or say everything that is wrong with it.
///
/// Problems come in line order, with those about the file as a whole last.
pub fn parse(bytes: &[u8]) -> Result<Recipe, Vec<Problem>> {
    let whole_file = |kind| vec![Problem { line: 0, kind, key: None }];
    if bytes.len() > MAX_BYTES {
        return Err(whole_file(Kind::TooLarge));
    }
    let Ok(file) = std::str::from_utf8(bytes) else {
        return Err(whole_file(Kind::NotUtf8));
    };

    let mut problems: Vec<Problem> = Vec::new();
    // The line each key was first given on, whether or not its value was good.
    let mut given: Vec<(&str, usize)> = Vec::new();
    let line_of = |given: &[(&str, usize)], key: &str| given.iter().find(|(k, _)| *k == key).map(|(_, n)| *n);

    let mut name = None;
    let mut mode = None;
    let mut format = None;
    let mut max_dimension = None;
    let mut suffix = None;
    let mut target = None;
    let mut quality = None;
    let mut png_quality = None;
    let mut summary = None;

    for (index, raw) in file.split('\n').enumerate() {
        let line = index + 1;
        let content = raw.strip_suffix('\r').unwrap_or(raw).trim_matches([' ', '\t']);
        if content.is_empty() || content.starts_with('#') {
            continue;
        }
        let Some((key, value)) = content.split_once('=') else {
            problems.push(Problem { line, kind: Kind::NotAPair, key: None });
            continue;
        };
        let (key, value) = (key.trim_matches([' ', '\t']), value.trim_matches([' ', '\t']));
        let Some(key) = KEYS.iter().copied().find(|k| *k == key) else {
            problems.push(Problem { line, kind: Kind::UnknownKey, key: Some(key.to_string()) });
            continue;
        };
        if line_of(&given, key).is_some() {
            problems.push(Problem { line, kind: Kind::DuplicateKey, key: Some(key.to_string()) });
            continue;
        }
        given.push((key, line));

        let good = match key {
            "name" => {
                name = text(value, 40);
                name.is_some()
            }
            "summary" => {
                summary = text(value, 120);
                summary.is_some()
            }
            "mode" => {
                mode = match value {
                    "fast" => Some(Mode::Fast),
                    "quality" => Some(Mode::Quality),
                    "strip" => Some(Mode::Strip),
                    _ => None,
                };
                mode.is_some()
            }
            "format" => {
                format = match value {
                    "jpeg" => Some(OutputFormat::Jpeg),
                    "avif" => Some(OutputFormat::Avif),
                    _ => None,
                };
                format.is_some()
            }
            "max-dimension" => {
                max_dimension = whole(value).filter(|n| (16..=65535).contains(n));
                max_dimension.is_some()
            }
            "quality" => {
                quality = whole(value).filter(|n| (1..=100).contains(n)).map(|n| n as u8);
                quality.is_some()
            }
            "png-quality" => {
                png_quality = match value {
                    "-1" => Some(-1),
                    _ => whole(value).filter(|n| *n <= 100).map(|n| n as i8),
                };
                png_quality.is_some()
            }
            "target" => {
                let plain = value.starts_with(|c: char| c.is_ascii_digit())
                    && value.ends_with(|c: char| c.is_ascii_digit())
                    && value.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                    && value.bytes().filter(|b| *b == b'.').count() <= 1
                    && value.len() <= 12;
                target = plain.then(|| value.parse::<f64>().ok()).flatten().filter(|t| (30.0..=100.0).contains(t));
                target.is_some()
            }
            _ => {
                let allowed = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '_';
                let fits = (1..=32).contains(&value.len())
                    && value.chars().all(allowed)
                    && (value.starts_with('-') || value.starts_with('_'));
                suffix = fits.then(|| value.to_string());
                fits
            }
        };
        if !good {
            problems.push(Problem { line, kind: Kind::BadValue, key: Some(key.to_string()) });
        }
    }

    // Keys that cannot go together, each reported once, on the later line.
    let mut conflict = |key: &str, line: usize| {
        problems.push(Problem { line, kind: Kind::Conflict, key: Some(key.to_string()) });
    };
    let mode_line = line_of(&given, "mode").unwrap_or(0);
    let with_mode = |key: &str| line_of(&given, key).map(|line| line.max(mode_line));
    let avif = format == Some(OutputFormat::Avif);
    match mode {
        Some(Mode::Strip) => {
            for key in ["max-dimension", "suffix", "target", "quality", "png-quality"] {
                if let Some(line) = with_mode(key) {
                    conflict(key, line);
                }
            }
            if avif {
                if let Some(line) = with_mode("format") {
                    conflict("format", line);
                }
            }
        }
        Some(Mode::Fast) => {
            if let Some(line) = with_mode("target") {
                conflict("target", line);
            }
        }
        Some(Mode::Quality) => {
            if let Some(line) = with_mode("quality") {
                conflict("quality", line);
            }
        }
        None => {}
    }
    // A resized copy never replaces the original. Strip has already refused
    // the size above.
    let in_place = !avif && line_of(&given, "suffix").is_none();
    if in_place && mode != Some(Mode::Strip) && max_dimension.is_some() {
        if let Some(line) = line_of(&given, "max-dimension") {
            conflict("max-dimension", line);
        }
    }

    for key in ["name", "mode"] {
        if line_of(&given, key).is_none() {
            problems.push(Problem { line: 0, kind: Kind::MissingKey, key: Some(key.to_string()) });
        }
    }

    if !problems.is_empty() {
        // Line order, the file's own problems last; a stable sort keeps the
        // order above within a line.
        problems.sort_by_key(|p| if p.line == 0 { usize::MAX } else { p.line });
        return Err(problems);
    }
    match (name, mode) {
        (Some(name), Some(mode)) => Ok(Recipe {
            name,
            mode,
            format: format.unwrap_or(OutputFormat::Jpeg),
            max_dimension,
            suffix,
            target: target.unwrap_or(80.0),
            quality: quality.unwrap_or(75),
            png_quality: png_quality.unwrap_or(70),
            summary,
        }),
        // Unreachable: a missing or bad name or mode is a problem above.
        _ => Err(whole_file(Kind::MissingKey)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cases the validator was written to, in the form their file's own
    /// header describes.
    const CASES: &str = include_str!("../tests/recipes/cases.txt");

    /// A case's recipe as the bytes of a file.
    fn recipe_bytes(lines: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for line in lines {
            let line = match line.strip_prefix("@repeat ").and_then(|rest| rest.split_once(' ')) {
                Some((count, text)) => text.repeat(count.parse().expect("a repeat count")),
                None => line.to_string(),
            };
            let mut bytes = line.replace("\\r", "\r").replace("\\x01", "\u{1}").into_bytes();
            while let Some(at) = bytes.windows(4).position(|w| w == b"\\xff") {
                bytes.splice(at..at + 4, [0xFF]);
            }
            out.extend(bytes);
            out.push(b'\n');
        }
        out
    }

    /// What the validator said, in the form the cases expect.
    fn said(result: &Result<Recipe, Vec<Problem>>) -> Vec<String> {
        let or_dash = |v: Option<String>| v.unwrap_or_else(|| "-".to_string());
        match result {
            Ok(r) => vec![
                format!(
                    "ok mode={} format={} max-dimension={} suffix={} target={} quality={} png-quality={}",
                    match r.mode {
                        Mode::Fast => "fast",
                        Mode::Quality => "quality",
                        Mode::Strip => "strip",
                    },
                    if r.format == OutputFormat::Avif { "avif" } else { "jpeg" },
                    or_dash(r.max_dimension.map(|n| n.to_string())),
                    or_dash(r.suffix.clone()),
                    r.target,
                    r.quality,
                    r.png_quality,
                ),
                format!("name={}", r.name),
                format!("summary={}", or_dash(r.summary.clone())),
            ],
            Err(problems) => problems.iter().map(|p| format!("error {} {}", p.line, p.kind.name())).collect(),
        }
    }

    #[test]
    fn every_case_in_the_case_file_comes_out_as_written() {
        let mut cases = 0;
        let mut wrong = Vec::new();
        for block in CASES.split("\n=== ").skip(1) {
            let (title, rest) = block.split_once('\n').expect("a title line");
            let lines: Vec<&str> = rest.lines().collect();
            let split = lines.iter().position(|l| *l == "---").expect("a --- line");
            let expected: Vec<String> =
                lines[split + 1..].iter().filter(|l| !l.is_empty() && !l.starts_with('#')).map(|l| l.to_string()).collect();
            let got = said(&parse(&recipe_bytes(&lines[..split])));
            if got != expected {
                wrong.push(format!("{title}\n  expected {expected:?}\n  got      {got:?}"));
            }
            cases += 1;
        }
        assert_eq!(cases, 57, "the case file was not read whole");
        assert!(wrong.is_empty(), "{} of {cases} cases:\n{}", wrong.len(), wrong.join("\n"));
    }

    #[test]
    fn the_built_in_recipes_are_valid_and_are_what_the_application_did_before() {
        let email = built_in("email").expect("valid");
        assert_eq!((email.mode, email.max_dimension, email.suffix.as_deref()), (Mode::Fast, Some(2048), Some("-email")));
        let social = built_in("social").expect("valid");
        assert_eq!((social.mode, social.max_dimension, social.suffix.as_deref()), (Mode::Fast, Some(1440), Some("-social")));
        assert!(BUILT_IN.iter().all(|(id, _)| valid_id(id)));
        assert!(built_in("avif").is_none());
    }

    #[test]
    fn a_recipe_names_where_its_result_goes() {
        let source = std::path::Path::new("/photos/IMG_1234.HEIC");
        let email = built_in("email").expect("valid");
        assert_eq!(destination(&email, source, "jpg"), Some("/photos/IMG_1234-email.jpg".into()));
        let avif = parse(b"name = A\nmode = quality\nformat = avif\n").expect("valid");
        assert_eq!(destination(&avif, source, "avif"), Some("/photos/IMG_1234.avif".into()));
        let both = parse(b"name = B\nmode = quality\nformat = avif\nsuffix = -web\n").expect("valid");
        assert_eq!(destination(&both, source, "avif"), Some("/photos/IMG_1234-web.avif".into()));
        let plain = parse(b"name = P\nmode = fast\n").expect("valid");
        assert_eq!(destination(&plain, source, "jpg"), None);
    }

    #[test]
    fn a_recipe_is_found_by_path_or_built_in_id_and_a_bad_one_says_why() {
        assert_eq!(load("email").expect("built in").name, "Email");
        assert!(load("Not An Id").expect_err("refused").contains("not a recipe id"));
        let dir = std::env::temp_dir().join(format!("squint-recipe-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a scratch folder");
        let good = dir.join("web.recipe");
        std::fs::write(&good, "name = Web\nmode = quality\ntarget = 70\n").expect("writes");
        assert_eq!(load(good.to_str().expect("utf-8")).expect("valid").target, 70.0);
        let bad = dir.join("bad.recipe");
        std::fs::write(&bad, "name = Bad\nmode = fast\nmax-dimention = 9\n").expect("writes");
        let said = load(bad.to_str().expect("utf-8")).expect_err("refused");
        assert!(said.contains("line 3") && said.contains("max-dimention"), "{said}");
        let big = dir.join("big.recipe");
        std::fs::write(&big, vec![b'#'; MAX_BYTES * 4]).expect("writes");
        assert!(load(big.to_str().expect("utf-8")).expect_err("refused").contains("4096"));
        std::fs::remove_dir_all(&dir).expect("cleans up");
    }

    #[test]
    fn an_id_is_a_plain_file_name() {
        for good in ["email", "web-hero", "2x", "a"] {
            assert!(valid_id(good), "{good}");
        }
        for bad in ["", "-x", "Email", "a b", "a/b", "..", "a.recipe", "ééé", &"a".repeat(33)] {
            assert!(!valid_id(bad), "{bad}");
        }
    }
}
