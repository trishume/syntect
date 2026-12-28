//! Parses a corpus with whichever regex engine this build has, and prints a
//! digest of every file's scope operations — so that two builds, one per
//! engine, can be compared with `diff`. Load time, parse time and peak memory
//! go to stderr, which is the part that is *expected* to differ.
//!
//! ```text
//! cargo run --release --example synops -- [--syntaxes DIR]... [--tests DIR]... [--samples DIR]...
//! ```
//!
//! `--syntaxes` folders are loaded into one set. `--tests` takes the
//! `syntax_test_*` files under a folder and parses each with the syntax its
//! header names. `--samples` takes every file under a folder, with the syntax
//! its name, its first line or its folder's name picks — the last being how
//! `bat`'s `tests/syntax-tests/source/` is laid out.
//!
//! `--lines` adds a digest per line under each file, to find where two runs
//! part. `--cold` parses every file a second time and says what the first
//! parse cost beyond the second: compiling the regexes the file reached,
//! working out their prefilters and loading its syntax's contexts — what
//! somebody pays to see a language's first colours. The slowest files listed
//! are then the costliest to open. `make engines` runs it twice and diffs the two.
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use getopts::Options;
use regex::Regex;
use syntect::parsing::{ParseState, SyntaxReference, SyntaxSet, SyntaxSetBuilder};
use walkdir::WalkDir;

const ENGINE: &str = if cfg!(feature = "regex-onig") {
    "onig"
} else if cfg!(feature = "regex-ferroni") {
    "ferroni"
} else {
    "fancy"
};

struct Totals {
    files: usize,
    lines: usize,
    parsing: Duration,
    /// Every file's parse time — or under `--cold`, what its first parse cost
    /// beyond its second — so the slowest can be named.
    times: Vec<(Duration, PathBuf)>,
    /// The second parses' time, under `--cold`.
    again: Option<Duration>,
}

/// How many of the slowest files stderr names.
const SLOWEST: usize = 10;

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut opts = Options::new();
    opts.optmulti(
        "",
        "syntaxes",
        "a folder of syntax definitions to load",
        "DIR",
    );
    opts.optmulti(
        "",
        "tests",
        "syntax tests under DIR, parsed with the syntax their header names",
        "DIR",
    );
    opts.optmulti(
        "",
        "samples",
        "every file under DIR, parsed with the syntax it matches",
        "DIR",
    );
    opts.optflag("", "lines", "print a digest of every line's operations too");
    opts.optflag(
        "",
        "cold",
        "parse each file twice, and say what the first parse cost beyond the second",
    );
    let matches = match opts.parse(&args[1..]) {
        Ok(matches) => matches,
        Err(error) => {
            eprintln!("{error}\n{}", opts.usage("Usage: synops [options]"));
            std::process::exit(2);
        }
    };

    let start = Instant::now();
    let mut builder = SyntaxSetBuilder::new();
    for folder in matches.opt_strs("syntaxes") {
        if let Err(error) = builder.add_from_folder(&folder) {
            eprintln!("cannot load {folder}: {error}");
            std::process::exit(2);
        }
    }
    // The built set carries the builder's warnings too.
    let set = builder.build();
    for warning in set.warnings() {
        println!("warning\t{warning}");
    }
    let loading = start.elapsed();
    // The definitions each engine kept are the first thing to differ.
    let mut names: Vec<&str> = set.syntaxes().iter().map(|s| s.name.as_str()).collect();
    names.sort_unstable();
    for name in names {
        println!("syntax\t{name}");
    }

    let mut totals = Totals {
        files: 0,
        lines: 0,
        parsing: Duration::ZERO,
        times: Vec::new(),
        again: matches.opt_present("cold").then_some(Duration::ZERO),
    };
    let header = Regex::new(r#"SYNTAX TEST[^"]*"([^"]+)""#).expect("the header pattern compiles");
    for folder in matches.opt_strs("tests") {
        for path in files_under(&folder) {
            let is_test = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("syntax_test_"));
            if !is_test {
                continue;
            }
            let Some(text) = read(&path) else { continue };
            let first_line = text.lines().next().unwrap_or("");
            let syntax = header
                .captures(first_line)
                .and_then(|captures| set.find_syntax_by_path(&captures[1]));
            report(
                &set,
                &path,
                &text,
                syntax,
                matches.opt_present("lines"),
                &mut totals,
            );
        }
    }
    for folder in matches.opt_strs("samples") {
        for path in files_under(&folder) {
            let Some(text) = read(&path) else { continue };
            let syntax = sample_syntax(&set, &path, &text);
            report(
                &set,
                &path,
                &text,
                syntax,
                matches.opt_present("lines"),
                &mut totals,
            );
        }
    }

    let micros = totals.parsing.as_secs_f64() * 1e6 / totals.lines.max(1) as f64;
    eprintln!(
        "{ENGINE}: {} definitions loaded in {:.2} s; {} files, {} lines parsed in {:.2} s, {micros:.1} us/line; peak memory {}",
        set.syntaxes().len(),
        loading.as_secs_f64(),
        totals.files,
        totals.lines,
        totals.parsing.as_secs_f64(),
        peak_memory().unwrap_or_else(|| "not reported on this platform".to_owned()),
    );
    if let Some(again) = totals.again {
        eprintln!(
            "{ENGINE}: parsed again in {:.2} s, so first use cost {:.2} s",
            again.as_secs_f64(),
            totals.parsing.saturating_sub(again).as_secs_f64()
        );
    }
    totals
        .times
        .sort_unstable_by_key(|(time, _)| std::cmp::Reverse(*time));
    for (time, path) in totals.times.iter().take(SLOWEST) {
        eprintln!(
            "{ENGINE}: {:8.1} ms  {}",
            time.as_secs_f64() * 1e3,
            path.display()
        );
    }
}

fn files_under(folder: &str) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = WalkDir::new(folder)
        .into_iter()
        .filter_map(|entry| match entry {
            Ok(entry) => entry.file_type().is_file().then(|| entry.into_path()),
            Err(error) => {
                eprintln!("skipping: {error}");
                None
            }
        })
        .collect();
    paths.sort();
    paths
}

/// Files that are not UTF-8 are said to be skipped, not parsed as something else.
fn read(path: &Path) -> Option<String> {
    match std::fs::read_to_string(path) {
        Ok(text) => Some(text),
        Err(error) => {
            println!("unread\t{}\t{error}", path.display());
            None
        }
    }
}

fn sample_syntax<'a>(set: &'a SyntaxSet, path: &Path, text: &str) -> Option<&'a SyntaxReference> {
    let by_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| {
            let extension = path.extension().and_then(|e| e.to_str()).unwrap_or(name);
            set.find_syntax_by_extension(name)
                .or_else(|| set.find_syntax_by_extension(extension))
        });
    by_name
        .or_else(|| set.find_syntax_by_first_line(text.lines().next().unwrap_or("")))
        .or_else(|| {
            let folder = path.parent()?.file_name()?.to_str()?;
            set.find_syntax_by_name(folder)
        })
}

/// One line per file: its path, the syntax it was parsed with, its line count
/// and a digest of every operation the parser produced for it.
fn report(
    set: &SyntaxSet,
    path: &Path,
    text: &str,
    syntax: Option<&SyntaxReference>,
    per_line: bool,
    totals: &mut Totals,
) {
    let Some(syntax) = syntax else {
        println!("unmatched\t{}", path.display());
        return;
    };
    let start = Instant::now();
    let parsed = parse(set, syntax, text, per_line);
    let time = start.elapsed();
    totals.parsing += time;
    let cost = match &mut totals.again {
        Some(again) => {
            let start = Instant::now();
            parse(set, syntax, text, false);
            let second = start.elapsed();
            *again += second;
            time.saturating_sub(second)
        }
        None => time,
    };
    totals.times.push((cost, path.to_owned()));
    totals.files += 1;
    totals.lines += parsed.lines;
    let Parsed {
        lines,
        digest,
        outcome,
        line_digests,
    } = parsed;
    println!(
        "file\t{}\t{}\t{lines}\t{:016x}{outcome}",
        path.display(),
        syntax.name,
        digest
    );
    for (number, digest) in line_digests.iter().enumerate() {
        println!("line\t{}\t{digest:016x}", number + 1);
    }
}

struct Parsed {
    lines: usize,
    digest: u64,
    /// Empty, or where the parse stopped and why.
    outcome: String,
    line_digests: Vec<u64>,
}

fn parse(set: &SyntaxSet, syntax: &SyntaxReference, text: &str, per_line: bool) -> Parsed {
    let mut state = ParseState::new(syntax);
    let mut parsed = Parsed {
        lines: 0,
        digest: FNV_OFFSET,
        outcome: String::new(),
        line_digests: Vec::new(),
    };
    for line in text.split_inclusive('\n') {
        parsed.lines += 1;
        match state.parse_line(line, set) {
            Ok(ops) => {
                let ops = format!("{ops:?}");
                parsed.digest = fnv1a(parsed.digest, ops.as_bytes());
                if per_line {
                    parsed.line_digests.push(fnv1a(FNV_OFFSET, ops.as_bytes()));
                }
            }
            Err(error) => {
                parsed.outcome = format!("\terror at line {}: {error}", parsed.lines);
                break;
            }
        }
    }
    parsed
}

/// FNV-1a, because `DefaultHasher` may change between Rust releases and the
/// known differences file holds digests.
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;

fn fnv1a(mut digest: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        digest ^= u64::from(*byte);
        digest = digest.wrapping_mul(0x0100_0000_01b3);
    }
    digest
}

/// The high-water mark of resident memory, where the platform says it.
fn peak_memory() -> Option<String> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let line = status.lines().find(|line| line.starts_with("VmHWM:"))?;
    Some(line["VmHWM:".len()..].trim().to_owned())
}
