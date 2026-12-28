//! Every regex in a folder of TextMate grammars, compiled with whichever regex
//! engine this build has and searched over the grammar's own sample file, with
//! a digest of what was found printed per regex — so that two builds, one per
//! engine, can be compared with `diff`. Counts and time go to stderr.
//!
//! ```text
//! cargo run --release --example synregex -- --grammars DIR --samples DIR
//! ```
//!
//! syntect does not read TextMate grammars; their regexes are Oniguruma's, as
//! Sublime's are, and they are the largest body of them there is. A grammar
//! `name.json` is searched over `name.sample` where there is one. An `end` or
//! `while` that refers back to its `begin`'s captures means nothing on its own
//! and is compiled only after its references are filled with placeholders.
//!
//! A line is searched without its `\n`. The engines read `$` differently before
//! one — Oniguruma as the end of the line, fancy-regex as nothing — which
//! syntect settles by rewriting `$` when it loads a definition; at the end of
//! the text both read it the same, so that is where the line ends here.
//!
//! `make grammars` runs it twice and diffs the two.
use std::path::{Path, PathBuf};
use std::time::Instant;

use getopts::Options;
use serde_json::Value;
use syntect::parsing::{Regex, Region};

const ENGINE: &str = if cfg!(feature = "regex-onig") {
    "onig"
} else if cfg!(feature = "regex-ferroni") {
    "ferroni"
} else {
    "fancy"
};

/// How many matches a regex is followed through on one line of a sample.
const MATCHES_PER_LINE: usize = 32;

/// How many capture groups' positions go into a digest.
const GROUPS: usize = 64;

#[derive(Default)]
struct Totals {
    regexes: usize,
    refused: usize,
    searched: usize,
    unsampled: usize,
    back_references: usize,
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut opts = Options::new();
    opts.reqopt(
        "",
        "grammars",
        "a folder of TextMate grammars, as JSON",
        "DIR",
    );
    opts.reqopt("", "samples", "a folder of NAME.sample files", "DIR");
    let matches = match opts.parse(&args[1..]) {
        Ok(matches) => matches,
        Err(error) => {
            eprintln!("{error}\n{}", opts.usage("Usage: synregex [options]"));
            std::process::exit(2);
        }
    };
    let grammars = PathBuf::from(matches.opt_str("grammars").unwrap_or_default());
    let samples = PathBuf::from(matches.opt_str("samples").unwrap_or_default());

    let mut files: Vec<PathBuf> = match std::fs::read_dir(&grammars) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|e| e == "json"))
            .collect(),
        Err(error) => {
            eprintln!("cannot read {}: {error}", grammars.display());
            std::process::exit(2);
        }
    };
    files.sort();

    let start = Instant::now();
    let mut totals = Totals::default();
    for file in files {
        let name = file.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let grammar: Value = match std::fs::read_to_string(&file)
            .map_err(|e| e.to_string())
            .and_then(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
        {
            Ok(grammar) => grammar,
            Err(error) => {
                println!("unread\t{name}\t{error}");
                continue;
            }
        };
        let mut regexes = Vec::new();
        collect(&grammar, &mut regexes);
        let sample = read_sample(&samples, name);
        for (index, (key, regex)) in regexes.iter().enumerate() {
            totals.regexes += 1;
            report(name, index, key, regex, sample.as_deref(), &mut totals);
        }
    }

    eprintln!(
        "{ENGINE}: {} regexes in {:.2} s — {} searched, {} compiled only for want of a sample, {} compiled only as backreferences, {} refused",
        totals.regexes,
        start.elapsed().as_secs_f64(),
        totals.searched,
        totals.unsampled,
        totals.back_references,
        totals.refused,
    );
}

/// Every regex a grammar holds, with the key it was under, in document order.
fn collect<'a>(value: &'a Value, out: &mut Vec<(&'a str, &'a str)>) {
    match value {
        Value::Object(map) => {
            for (key, value) in map {
                match (key.as_str(), value) {
                    ("match" | "begin" | "end" | "while", Value::String(regex)) => {
                        out.push((key, regex))
                    }
                    _ => collect(value, out),
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                collect(value, out);
            }
        }
        _ => {}
    }
}

fn read_sample(folder: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(folder.join(format!("{name}.sample"))).ok()
}

/// Whether an `end` or `while` refers to its `begin`'s captures: `\1` to `\9`
/// or a named one, outside a class. Those are filled in per match, and a
/// placeholder stands in for them here.
fn back_references(regex: &str) -> bool {
    let bytes = regex.as_bytes();
    let mut at = 0;
    let mut class = 0usize;
    while at < bytes.len() {
        match bytes[at] {
            b'\\'
                if class == 0
                    && bytes
                        .get(at + 1)
                        .is_some_and(|c| (b'1'..=b'9').contains(c) || *c == b'k') =>
            {
                return true;
            }
            b'\\' => at += 1,
            b'[' => class += 1,
            b']' => class = class.saturating_sub(1),
            _ => {}
        }
        at += 1;
    }
    false
}

fn report(
    name: &str,
    index: usize,
    key: &str,
    regex: &str,
    sample: Option<&str>,
    totals: &mut Totals,
) {
    let filled;
    let (pattern, searchable) = if matches!(key, "end" | "while") && back_references(regex) {
        totals.back_references += 1;
        filled = fill_back_references(regex);
        (filled.as_str(), false)
    } else {
        (regex, true)
    };
    if let Some(error) = Regex::try_compile(pattern) {
        totals.refused += 1;
        // The engine's own words differ between engines; that it refused does not.
        let first_line = error.to_string().lines().next().unwrap_or("").to_owned();
        println!("refused\t{name}\t{index}\t{key}\t{first_line}");
        return;
    }
    let Some(sample) = sample.filter(|_| searchable) else {
        if searchable {
            totals.unsampled += 1;
        }
        println!("compiled\t{name}\t{index}\t{key}");
        return;
    };
    totals.searched += 1;
    let regex = Regex::new(pattern.to_owned());
    let mut region = Region::new();
    let mut digest = FNV_OFFSET;
    for line in sample.lines() {
        let mut from = 0;
        for _ in 0..MATCHES_PER_LINE {
            if from > line.len() || !regex.search(line, from, line.len(), Some(&mut region), true) {
                break;
            }
            let Some((begin, end)) = region.pos(0) else {
                break;
            };
            for group in 0..GROUPS {
                digest = fnv1a(digest, format!("{:?}", region.pos(group)).as_bytes());
            }
            from = if end > begin { end } else { end + 1 };
            // Never inside a character: the next search starts on a boundary.
            while from < line.len() && !line.is_char_boundary(from) {
                from += 1;
            }
        }
        digest = fnv1a(digest, b"\n");
    }
    println!("searched\t{name}\t{index}\t{key}\t{digest:016x}");
}

/// `\1`, `\k<name>` and the like, outside a class, filled with a literal that
/// cannot clash with what the pattern means around it.
fn fill_back_references(regex: &str) -> String {
    let bytes = regex.as_bytes();
    let mut out = String::with_capacity(regex.len());
    let mut copied = 0;
    let mut at = 0;
    let mut class = 0usize;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' if class == 0 && bytes.get(at + 1).is_some_and(|c| (b'1'..=b'9').contains(c)) => {
                out.push_str(&regex[copied..at]);
                out.push_str("placeholder");
                at += 2;
                copied = at;
                continue;
            }
            b'\\' if class == 0 && bytes.get(at + 1) == Some(&b'k') => {
                let close = regex[at..]
                    .find('>')
                    .map(|i| at + i + 1)
                    .unwrap_or(bytes.len());
                out.push_str(&regex[copied..at]);
                out.push_str("placeholder");
                at = close;
                copied = at;
                continue;
            }
            b'\\' => at += 1,
            b'[' => class += 1,
            b']' => class = class.saturating_sub(1),
            _ => {}
        }
        at += 1;
    }
    out.push_str(&regex[copied.min(regex.len())..]);
    out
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
