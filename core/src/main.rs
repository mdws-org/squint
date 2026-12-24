//! Development harness for the squint engine.
//!
//! This drives the engine without a user interface so that quality and speed can
//! be measured against real photographs before any application exists.

use squint_core::{score, optimize, optimize_as, png, strip_typed, Hdr, Mode, OutputFormat, Source, JPEG_SCORE_CEILING, max_quality_pixels};
use std::time::Instant;

/// How the gain map fared, for the line the harness prints.
fn hdr_note(hdr: Hdr) -> &'static str {
    match hdr {
        Hdr::Absent => "",
        Hdr::Preserved => "  hdr gain map preserved",
        Hdr::Dropped => "  HDR GAIN MAP DROPPED",
    }
}

/// The type macOS gives the file's extension, which Strip uses to check that
/// a camera raw still opens once stripped. None elsewhere.
fn type_hint(path: &str) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        std::path::Path::new(path).extension().and_then(|e| e.to_str()).and_then(squint_core::imageio::type_for_extension)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        None
    }
}

/// Files attached inside a PDF, which no mode reads, for the same line.
fn attachments_note(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => "  1 attached file kept unread".into(),
        n => format!("  {n} attached files kept unread"),
    }
}

/// Scripts removed from a PDF, for the same line.
fn scripts_note(n: usize) -> String {
    match n {
        0 => String::new(),
        1 => "  1 script removed".into(),
        n => format!("  {n} scripts removed"),
    }
}

/// A quality search skipped because the picture is too large to search.
fn fallback_note(fell_back: bool) -> String {
    if fell_back {
        format!(
            "  over {} MP, so encoded once at the fixed quality rather than searched",
            max_quality_pixels() / 1_000_000
        )
    } else {
        String::new()
    }
}

/// What a file looked like when it was read: its length and when it was last
/// written. A file whose stamp has changed since is not the file that was read.
type Stamp = Option<(u64, std::time::SystemTime)>;

fn stamp(path: &str) -> Stamp {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.len(), meta.modified().ok()?))
}

/// Write a result to `out`, unless `out` is the source and the source has
/// changed since it was read: the result was made from the old bytes, and
/// writing it would replace whatever was written in the meantime.
fn try_write_out(out: &str, data: &[u8], source: &str, read_at: Stamp) -> Result<(), String> {
    let same = std::fs::canonicalize(out).ok().is_some_and(|o| std::fs::canonicalize(source).ok() == Some(o));
    if same && (read_at.is_none() || stamp(source) != read_at) {
        return Err(format!("{source} changed while squint was working on it, so nothing was written"));
    }
    std::fs::write(out, data).map_err(|e| format!("write failed: {e}"))
}

fn write_out(out: &str, data: &[u8], source: &str, read_at: Stamp) {
    if let Err(e) = try_write_out(out, data, source, read_at) {
        eprintln!("{e}");
        std::process::exit(1)
    }
}

const USAGE: &str = "usage: squint <image> [--mode fast|quality|strip] [--target <score>] [--quality <n>] [--probes <n>]

  fast     encode once at a fixed quality, measure nothing (the default)
  quality  search for the smallest file scoring at or above the target
  strip    remove metadata, leaving the pixels exactly as they were

  --target       perceptual target from 30 to 100: 70 general web, 80 high,
                 90 visually lossless (default 80)
  --quality      fixed quality, 1 to 100 (default 75); fast mode only
  --probes       maximum encodes during a search, 1 or more (default 6);
                 quality mode only, as is --target
  --png-quality  palette quality floor for PNG, 0 to 100, or -1 for lossless
                 (default 70)
  --max-dimension  cap the long edge in pixels, 16 to 65535; never enlarges
                 (default none)
  --out          write the result to this path
  --format       jpeg (default), avif, or webp. avif and webp are conversions:
                 the result is a different kind of file and goes beside the
                 original, never over it. webp is lossless and suits what a PNG
                 suits; on a photograph it will be refused for growing the file
  --recipe       a named treatment: email, social, or <id> for <id>.recipe in
                 the recipes folder, or a path to a recipe file (docs/recipes.md);
                 takes the place of --mode, --format, --max-dimension, --target,
                 --quality and --png-quality
  --apply        with --recipe, write the result where the recipe says
  --against      score this image against another instead of encoding
  --help, -h     print this and exit
  --version, -V  print the version and exit";

fn usage() -> ! {
    eprintln!("{USAGE}");
    std::process::exit(2)
}

/// A flag whose value was understood and cannot be used, or that was given
/// twice: a usage error that says which flag and what it takes.
fn refuse(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(2)
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.is_empty() {
        usage();
    }
    if args.iter().any(|a| a == "--help" || a == "-h") {
        println!("{USAGE}");
        return;
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("squint {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let path = &args[0];
    let mut mode = "fast".to_string();
    let mut target = 80.0f64;
    let mut fixed_quality = 75.0f32;
    let mut probes = 6usize;
    let mut against: Option<String> = None;
    let mut out_path: Option<String> = None;
    let mut format = OutputFormat::Jpeg;
    let mut max_dimension: Option<u32> = None;
    // The same default the application sends. It used to be lossless here and
    // quantized there, so every PNG number ever measured on this harness
    // described something the application does not do.
    let mut png_min_quality: Option<u8> = Some(70);
    let mut recipe: Option<squint_core::recipe::Recipe> = None;
    let mut apply = false;

    // The ranges are the ones a recipe file is held to (docs/recipes.md), so
    // a number means the same thing in both places.
    let mut given: Vec<&str> = Vec::new();
    let mut i = 1;
    while i < args.len() {
        let next = args.get(i + 1);
        if given.contains(&args[i].as_str()) {
            refuse(&format!("{} was given twice", args[i]))
        }
        given.push(&args[i]);
        match args[i].as_str() {
            "--mode" => {
                mode = next.unwrap_or_else(|| usage()).clone();
                if !["fast", "quality", "strip"].contains(&mode.as_str()) {
                    refuse(&format!("--mode takes fast, quality or strip, not {mode}"))
                }
            }
            "--target" => {
                target = next.and_then(|v| v.parse().ok()).filter(|t: &f64| t.is_finite()).unwrap_or_else(|| usage());
                if !(30.0..=100.0).contains(&target) {
                    refuse(&format!("--target takes a number from 30 to 100, not {target}"))
                }
            }
            "--quality" => {
                fixed_quality = next.and_then(|v| v.parse().ok()).unwrap_or_else(|| usage());
                if !(1.0..=100.0).contains(&fixed_quality) {
                    refuse(&format!("--quality takes a number from 1 to 100, not {fixed_quality}"))
                }
            }
            "--probes" => {
                probes = next.and_then(|v| v.parse().ok()).unwrap_or_else(|| usage());
                if probes == 0 {
                    refuse("--probes takes a whole number, 1 or more, not 0")
                }
            }
            "--against" => against = Some(next.unwrap_or_else(|| usage()).clone()),
            "--out" => out_path = Some(next.unwrap_or_else(|| usage()).clone()),
            // A recipe stands for the flags it holds. Those flags are refused
            // beside it, below: where the result goes is decided from the
            // recipe, and a flag that changed what is written without changing
            // where would put a resized or converted file over an original.
            "--recipe" => {
                let named = next.unwrap_or_else(|| usage());
                let r = squint_core::recipe::load(named).unwrap_or_else(|e| {
                    eprintln!("{e}");
                    std::process::exit(2)
                });
                mode = match r.mode {
                    Mode::Fast => "fast",
                    Mode::Quality => "quality",
                    Mode::Strip => "strip",
                }
                .to_string();
                format = r.format;
                max_dimension = r.max_dimension;
                target = r.target;
                fixed_quality = f32::from(r.quality);
                png_min_quality = u8::try_from(r.png_quality).ok();
                recipe = Some(r);
            }
            // Takes no value: write where the recipe says.
            "--apply" => {
                apply = true;
                i += 1;
                continue;
            }
            "--format" => {
                format = OutputFormat::parse(next.unwrap_or_else(|| usage())).unwrap_or_else(|| usage())
            }
            "--max-dimension" => {
                let v: u32 = next.and_then(|v| v.parse().ok()).unwrap_or_else(|| usage());
                if !(16..=65535).contains(&v) {
                    refuse(&format!("--max-dimension takes a whole number from 16 to 65535, not {v}"))
                }
                max_dimension = Some(v);
            }
            // -1 means lossless. A value that does not parse is a mistake
            // worth stopping for, not a silent switch to a different kind of
            // compression.
            "--png-quality" => {
                let v: i32 = next.and_then(|v| v.parse().ok()).unwrap_or_else(|| usage());
                if !(-1..=100).contains(&v) {
                    refuse(&format!("--png-quality takes a whole number from -1 to 100, not {v}"))
                }
                png_min_quality = u8::try_from(v).ok();
            }
            _ => usage(),
        }
        i += 2;
    }

    // A flag the mode has no use for is refused, as the same key is in a
    // recipe file: ignored, it would look as if it had been obeyed. Beside a
    // recipe only `--probes` is looked at, against the recipe's mode: the
    // recipe's own keys have been through this, and the flags that stand for
    // those keys are refused beside it below.
    {
        let given_any = |flags: &[&'static str]| {
            flags.iter().copied().find(|f| given.contains(f) && (recipe.is_none() || *f == "--probes"))
        };
        let clash = match mode.as_str() {
            // `--format jpeg` is the default said aloud, and is let through.
            "strip" => given_any(&["--target", "--quality", "--probes", "--png-quality", "--max-dimension"])
                .or((recipe.is_none() && format != OutputFormat::Jpeg).then_some("--format"))
                .map(|f| format!("{f} cannot be given with --mode strip, which changes no pixels")),
            "quality" => given_any(&["--quality"])
                .map(|f| format!("{f} goes with --mode fast; quality mode searches for the quality itself")),
            _ => given_any(&["--target", "--probes"])
                .map(|f| format!("{f} goes with --mode quality; fast mode measures nothing")),
        };
        if let Some(message) = clash {
            refuse(&message)
        }
    }

    // Taken before the read, so that a write landing between the two is seen.
    let read_at = stamp(path);
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("could not read {path}: {e}");
            std::process::exit(1)
        }
    };
    if let Some(r) = &recipe {
        const DECIDED: [&str; 6] = ["--mode", "--format", "--max-dimension", "--target", "--quality", "--png-quality"];
        if let Some(flag) = args.iter().find(|a| DECIDED.contains(&a.as_str())) {
            eprintln!("{flag} cannot be given with --recipe: the recipe {} decides it", r.name);
            std::process::exit(2)
        }
    }

    // A recipe says where its result goes: over the original, or beside it
    // under the recipe's suffix. The extension is the kind of file the engine
    // will write for this input, which for anything but AVIF is the input's
    // own kind when it is a PNG or a PDF and a JPEG otherwise.
    match (&recipe, apply) {
        (Some(r), _) => {
            let extension = if r.format == OutputFormat::Avif {
                "avif"
            } else if bytes.starts_with(&[0x89, b'P', b'N', b'G']) {
                "png"
            } else if squint_core::pdf::is_pdf(&bytes) {
                "pdf"
            } else {
                "jpg"
            };
            let destination = squint_core::recipe::destination(r, std::path::Path::new(path), extension)
                .map_or_else(|| path.clone(), |d| d.to_string_lossy().into_owned());
            if apply {
                if out_path.is_some() {
                    eprintln!("--apply writes where the recipe says, and --out names somewhere else; give one of them");
                    std::process::exit(2)
                }
                // A recipe that writes beside the original must not land on
                // it, which an AVIF recipe does for a file already named
                // `.avif`. Compared without regard to case, because the volume
                // very likely does not regard it either.
                let on_source = destination.to_lowercase() == path.to_lowercase();
                if on_source && !r.writes_in_place() {
                    eprintln!("the result would be written over the original, so nothing was written");
                    std::process::exit(1)
                }
                // Never over a file that is already there, unless it is the
                // original the recipe replaces. Asked of the name itself, so a
                // link that points nowhere still counts as there.
                if !on_source && std::fs::symlink_metadata(&destination).is_ok() {
                    eprintln!("{destination} already exists, so nothing was written");
                    std::process::exit(1)
                }
                out_path = Some(destination);
            } else if out_path.is_none() {
                println!("recipe {}: --apply would write {destination}", r.name);
            }
        }
        (None, true) => {
            eprintln!("--apply needs a --recipe to say where the result goes");
            std::process::exit(2)
        }
        (None, false) => {}
    }

    // Scoring one file against another, which is how a fixed-quality result
    // gets a perceptual number attached to it. Handled before any mode is
    // dispatched, so that a PNG can be the reference: the PNG branch below
    // returns without looking at this flag.
    if let Some(other) = &against {
        let ob = std::fs::read(other).unwrap_or_else(|e| { eprintln!("could not read {other}: {e}"); std::process::exit(1) });
        let reference = Source::open(&bytes, None).unwrap_or_else(|e| { eprintln!("{e}"); std::process::exit(1) }).image;
        let candidate = Source::open(&ob, None).unwrap_or_else(|e| { eprintln!("{e}"); std::process::exit(1) }).image;
        let t0 = Instant::now();
        match score(&reference, &candidate) {
            Ok(s) => println!("compare {} vs {}  score {:.4}  {:.0} KB -> {:.0} KB  {:.3}s",
                path, other, s, bytes.len() as f64 / 1024.0, ob.len() as f64 / 1024.0, t0.elapsed().as_secs_f64()),
            Err(e) => { eprintln!("{e}"); std::process::exit(1) }
        }
        return;
    }
    if mode == "strip" {
        let t0 = Instant::now();
        match strip_typed(&bytes, type_hint(path).as_deref()) {
            Ok(r) => {
                println!(
                    "{}  {:>7.0} KB -> {:>7.0} KB  {:>5.1}%  metadata removed, pixels untouched{}{}{}  {:.3}s",
                    path,
                    bytes.len() as f64 / 1024.0,
                    r.data.len() as f64 / 1024.0,
                    100.0 * r.data.len() as f64 / bytes.len() as f64,
                    hdr_note(r.hdr),
                    scripts_note(r.scripts),
                    attachments_note(r.attachments),
                    t0.elapsed().as_secs_f64()
                );
                if let Some(o) = &out_path {
                    write_out(o, &r.data, path, read_at);
                    println!("         wrote {o}");
                }
            }
            Err(e) => { eprintln!("{e}"); std::process::exit(1) }
        }
        return;
    }

    // PNG takes a different path: palette quantization rather than a quality dial,
    // and an alpha channel the metric cannot see directly.
    //
    // Only when a PNG is what was asked for. This branch writes PNG bytes to
    // whatever `--out` names, so reaching it with another format requested
    // produces a file whose contents do not match its name — a worse outcome
    // than refusing, because nothing reports it.
    if bytes.starts_with(&[0x89, b'P', b'N', b'G']) && format == OutputFormat::Jpeg {
        let t0 = Instant::now();
        let measure = mode == "quality";
        let effort = if mode == "quality" { png::Effort::Thorough } else { png::Effort::Quick };
        match png::optimize_png(&bytes, png_min_quality, measure.then_some(target), effort, max_dimension) {
            Ok(r) => {
                println!(
                    "{}  {:>7.0} KB -> {:>7.0} KB  {:>5.1}%  {}{}{}  {:.3}s",
                    path,
                    bytes.len() as f64 / 1024.0,
                    r.data.len() as f64 / 1024.0,
                    100.0 * r.data.len() as f64 / bytes.len() as f64,
                    // By what was written: a sixteen-bit file none of whose
                    // samples needs the low byte is stored at eight.
                    match (r.quantized, png::is_sixteen_bit(&r.data)) {
                        (true, _) => "quantized",
                        (false, true) => "lossless (16-bit kept)",
                        (false, false) => "lossless",
                    },
                    match r.score { Some(s) => format!("  score {s:.3}"), None => String::new() },
                    fallback_note(r.quality_fallback),
                    t0.elapsed().as_secs_f64()
                );
                if let Some(o) = &out_path {
                    write_out(o, &r.data, path, read_at);
                    println!("         wrote {o}");
                }
            }
            Err(e) => { eprintln!("{e}"); std::process::exit(1) }
        }
        return;
    }

    // Reported before decoding, because neither can be decoded here at all and
    // the reason should be the one the engine gives rather than a decoder's
    // complaint about a format it was never taught.
    if squint_core::tiff::is_tiff(&bytes) || squint_core::gif::is_gif(&bytes) {
        match optimize(&bytes, Mode::Fast, target, fixed_quality, png_min_quality, probes, None) {
            Ok(_) => unreachable!("neither a TIFF nor a GIF can be re-encoded"),
            Err(e) => { eprintln!("{e}"); std::process::exit(1) }
        }
    }

    // A PDF is not a picture, so it never reaches `Source::open`. It goes
    // through `optimize_as` with the format that was asked for, like
    // everything else, rather than being rewritten here: the engine is what
    // refuses a format a PDF cannot become, and a private copy of the work in
    // the harness is how this tool once came to measure something the
    // application does not do.
    if squint_core::pdf::is_pdf(&bytes) {
        let requested = if mode == "quality" { Mode::Quality } else { Mode::Fast };
        let pages = squint_core::pdf::page_count(&bytes);
        let t0 = Instant::now();
        match optimize_as(&bytes, format, requested, target, fixed_quality, png_min_quality, probes, None) {
            Ok(r) => {
                println!(
                    "{}  {} {:>7.0} KB -> {:>7.0} KB  {:>5.1}%  images re-encoded in place{}{}{}  {:.3}s",
                    path,
                    match pages {
                        Some(n) => format!("{n} pages "),
                        None => String::new(),
                    },
                    bytes.len() as f64 / 1024.0,
                    r.data.len() as f64 / 1024.0,
                    100.0 * r.data.len() as f64 / bytes.len() as f64,
                    scripts_note(r.scripts),
                    attachments_note(r.attachments),
                    fallback_note(r.quality_fallback),
                    t0.elapsed().as_secs_f64()
                );
                if let Some(o) = &out_path {
                    write_out(o, &r.data, path, read_at);
                    println!("         wrote {o}");
                }
            }
            Err(e) => { eprintln!("{e}"); std::process::exit(1) }
        }
        return;
    }

    let src = match Source::open(&bytes, None) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(1)
        }
    };
    let image = src.image;

    println!(
        "{}  {}x{} = {:.2} MP  {:.0} KB{}",
        path,
        image.width,
        image.height,
        image.megapixels(),
        bytes.len() as f64 / 1024.0,
        match src.converted_from {
            Some(f) => format!("  converted from {f}"),
            None => "".into(),
        }
    );
    println!(
        "         icc {}  orientation {}{}",
        match &src.icc { Some(p) => format!("{} bytes preserved", p.len()), None => "absent".into() },
        src.orientation,
        if src.orientation != 1 { " (baked into pixels)" } else { "" }
    );

    let started = Instant::now();
    match mode.as_str() {
        // Both encoding modes run through `optimize`, the same call the
        // application makes. Running a private copy of the work here is how the
        // harness came to measure something the application does not do: its
        // fast path had no never-grow check, so it would happily write a file
        // larger than its input where the application refused.
        "fast" | "quality" => {
            let requested = if mode == "quality" { Mode::Quality } else { Mode::Fast };
            if requested == Mode::Quality && format == OutputFormat::Jpeg && target > JPEG_SCORE_CEILING {
                eprintln!(
                    "target {target:.0} is above the JPEG ceiling of about {JPEG_SCORE_CEILING:.0}; \
                     the search cannot converge"
                );
                std::process::exit(1)
            }
            let r = optimize_as(&bytes, format, requested, target, fixed_quality, png_min_quality, probes, max_dimension)
                .unwrap_or_else(|e| { eprintln!("{e}"); std::process::exit(1) });
            let elapsed = started.elapsed().as_secs_f64();

            for p in &r.probes {
                println!(
                    "  probe   q{:<5.1} score {:>7.3}  {:>7.0} KB{}",
                    p.quality,
                    p.score,
                    p.bytes as f64 / 1024.0,
                    if Some(p.quality) == r.quality { "   <- chosen" } else { "" }
                );
            }
            // A percentage of the source says nothing once the format has
            // changed: a vector drawing is a few hundred bytes and any raster
            // of it is thousands, which prints as "3466% of original" and
            // invites a reader to think something went wrong.
            let against_source = match r.converted_from {
                Some(_) => String::new(),
                None => format!("  {:>5.1}% of original", 100.0 * r.data.len() as f64 / bytes.len() as f64),
            };
            println!(
                "{:<8} {:<6} {:>7.0} KB{}{}  {} probes  {:.3}s{}{}{}{}",
                mode,
                r.quality.map_or("-".to_string(), |q| format!("q{q:.1}")),
                r.data.len() as f64 / 1024.0,
                against_source,
                match r.score { Some(s) => format!("  score {s:.3}"), None => "  (no metric evaluated)".into() },
                r.probes.len(),
                elapsed,
                hdr_note(r.hdr),
                match r.converted_from {
                    Some(f) => format!("  written as {} (from {f})", format.extension().to_uppercase()),
                    None => "".into(),
                },
                attachments_note(r.attachments),
                fallback_note(r.quality_fallback)
            );
            if let Some(o) = &out_path {
                // A converted result is a different kind of file from its
                // source, so writing it back over that source destroys the
                // original and leaves a name that lies about its contents.
                // The application refuses this from the bytes; the harness has
                // to refuse it too, since it writes wherever it is pointed.
                if r.converted_from.is_some() && std::fs::canonicalize(o).ok() == std::fs::canonicalize(path).ok() {
                    eprintln!(
                        "{} became {}, which must not be written over the original; choose another --out path",
                        r.converted_from.unwrap_or("this file"),
                        format.extension().to_uppercase()
                    );
                    std::process::exit(1)
                }
                write_out(o, &r.data, path, read_at);
                println!("         wrote {o}");
            }
        }
        "score" => {
            let s = score(&image, &image).unwrap_or_else(|e| { eprintln!("score failed: {e}"); std::process::exit(1) });
            println!("self-score {s:.4} (sanity check, expect 100)");
        }
        _ => usage(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file edited while squint worked on it was replaced by a result made
    /// from the bytes it held before the edit.
    #[test]
    fn a_source_that_changed_since_it_was_read_is_not_written_over() {
        let dir = std::env::temp_dir().join(format!("squint-write-out-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("photo.jpg");
        let path = file.to_str().unwrap();
        std::fs::write(&file, b"the original").unwrap();

        let read_at = stamp(path);
        try_write_out(path, b"the result", path, read_at).expect("an unchanged source is written over");
        assert_eq!(std::fs::read(&file).unwrap(), b"the result");

        let read_at = stamp(path);
        std::fs::write(&file, b"an edit made while squint was working").unwrap();
        assert!(try_write_out(path, b"the result", path, read_at).is_err(), "the edit was written over");
        assert_eq!(std::fs::read(&file).unwrap(), b"an edit made while squint was working");

        // Written somewhere else, the result goes regardless.
        let other = dir.join("copy.jpg");
        try_write_out(other.to_str().unwrap(), b"the result", path, read_at).expect("a copy is written");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
