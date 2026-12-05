use serde::de::{Deserialize, Deserializer};
use serde::ser::{Serialize, Serializer};
use std::borrow::Cow;
use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// An abstraction for regex patterns.
///
/// * Allows swapping out the regex implementation because it's only in this module.
/// * Makes regexes serializable and deserializable using just the pattern string.
/// * Lazily compiles regexes on first use to improve initialization time.
///
/// ### The literal prefilter
///
/// Colouring a line costs one regex search per pattern in the context stack,
/// and a context has tens of them. Nearly all of those searches fail, and a
/// backtracking engine is an expensive way to establish that a line does not
/// contain `struct`.
///
/// So each pattern carries a `Prefilter`: the literal text every match of it
/// must begin with, taken off the pattern by `regex-syntax`. A memchr or
/// Aho-Corasick pass over the rest of the line says whether any of those
/// literals is there at all, and a pattern whose literal is absent is not
/// searched. It is a *necessary* condition only — a hit still runs the real
/// engine — so nothing it says can add a match, and a debug build checks every
/// rejection against the engine it skipped (see [`Regex::search`]).
///
/// ### One compiled regex per pattern string
///
/// A set repeats its patterns: variables, `extends`, and families of syntaxes
/// such as JavaScript's and SQL's. Sublime's and `bat`'s definitions hold
/// about four patterns for every distinct string, and a compiled Oniguruma
/// regex is a few kilobytes. So a deserialized regex — which is every one a
/// built set holds, since contexts are kept as bytes until first used — is
/// shared with every other live one of the same string, through `interned`,
/// and is compiled once for all of them. A clone shares it too.
#[derive(Debug, Clone)]
pub struct Regex {
    inner: Arc<Compiled>,
}

#[derive(Debug)]
struct Compiled {
    /// Shared with the key it is filed under in `interned`'s table.
    regex_str: Arc<str>,
    /// The pattern before its variables were expanded, kept while a set is
    /// built so `extends` can expand them again; never on an interned regex.
    as_written: Option<Box<str>>,
    /// `None` where the engine cannot compile the pattern.
    regex: OnceLock<Option<regex_impl::Regex>>,
    prefilter: OnceLock<Option<Box<Prefilter>>>,
    /// Lazily-compiled variant that won't match zero-length strings.
    /// Used for `MatchOperation::None` patterns, where a zero-width match
    /// would stall the parser at the same position.
    ///
    /// `None` means the pattern can only ever match zero-width, so compiling with
    /// the engine's `FIND_NOT_EMPTY` option fails (fancy-regex reports
    /// `PatternCanNeverMatch`). In that case searches return no match, which is
    /// what the parser wants — a scope-only pattern that can only match
    /// zero-width would stall.
    regex_not_empty: OnceLock<Option<regex_impl::Regex>>,
}

/// Every live deserialized regex, by its string, and how many entries the
/// table held when it was last swept. Weak, so a set dropped takes its regexes
/// with it; the entries they leave are swept out whenever the table has doubled
/// since the last sweep, so it stays proportional to what is alive.
#[derive(Default)]
struct Interned {
    regexes: HashMap<Arc<str>, Weak<Compiled>>,
    swept_at: usize,
}

impl Interned {
    fn get(&mut self, regex_str: String) -> Regex {
        if let Some(inner) = self.regexes.get(regex_str.as_str()).and_then(Weak::upgrade) {
            return Regex { inner };
        }
        if self.regexes.len() >= 2 * self.swept_at.max(1024) {
            self.regexes.retain(|_, regex| regex.strong_count() > 0);
            self.swept_at = self.regexes.len();
        }
        let regex = Regex::new(regex_str);
        self.regexes
            .insert(regex.inner.regex_str.clone(), Arc::downgrade(&regex.inner));
        regex
    }
}

pub(crate) fn interned(regex_str: String) -> Regex {
    static TABLE: OnceLock<Mutex<Interned>> = OnceLock::new();
    // An entry is one insert, so a lock poisoned by a panic elsewhere still
    // guards a consistent map.
    TABLE
        .get_or_init(Mutex::default)
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .get(regex_str)
}

/// What every match of a pattern has to begin with.
///
/// Built once per pattern, on first search, from the pattern string rather
/// than from the compiled regex — the engine is Oniguruma and does not offer
/// this, and `regex-syntax` is already here to pre-test patterns.
#[derive(Debug)]
struct Prefilter {
    literals: Literals,
    /// Every match starts with one of the literals, so no match starts before
    /// the first of them; false for suffixes, and where `\G` ties a match to
    /// where the search began.
    starts: bool,
    /// The literals are in every match but an empty one, so they filter only
    /// a search that rules empty matches out.
    not_empty: bool,
}

// Boxing `One` made an editor's whole-set bench peak 2 MB higher (3c049e6); `Prefilter` is boxed whole instead.
#[allow(clippy::large_enum_variant)]
#[derive(Debug)]
enum Literals {
    /// One required prefix: the common case, and the cheapest.
    One(memchr::memmem::Finder<'static>),
    /// An alternation of them — `(?:pub|fn|let)` — searched together, leftmost first.
    Any(Box<aho_corasick::AhoCorasick>),
    /// The same with SIMD, where the CPU and the literals allow it.
    Packed(Box<aho_corasick::packed::Searcher>),
}

impl Prefilter {
    /// Where in this text a match could first start, or `None` when no match
    /// is possible there at all.
    ///
    /// Conservative in one direction only: an offset earlier than the truth
    /// only costs the engine positions it rules out itself, and `None` has to
    /// be right.
    fn first(&self, haystack: &[u8]) -> Option<usize> {
        let at = match &self.literals {
            Literals::One(finder) => finder.find(haystack),
            Literals::Any(set) => set.find(haystack).map(|m| m.start()),
            Literals::Packed(set) => set.find(haystack).map(|m| m.start()),
        }?;
        Some(if self.starts { at } else { 0 })
    }

    /// The literals every match of `pattern` must start with, or else end
    /// with, or `None` when there is no useful answer.
    ///
    /// `None` is the safe result and the common one: a pattern `regex-syntax`
    /// will not parse — Oniguruma has lookaround, possessive quantifiers and
    /// `\h`, and Sublime's definitions use all three — is simply not filtered.
    /// So is one whose prefixes and suffixes both include the empty string,
    /// which is every pattern that can match nothing.
    fn extract(pattern: &str) -> Option<Prefilter> {
        use regex_syntax::hir::literal::{ExtractKind, Extractor, Seq};
        use std::cell::OnceCell;

        type Parsed = Option<(regex_syntax::hir::Hir, bool)>;
        // Read with case kept, and whether it was ignored anywhere: a word in
        // `(?i)` is then one literal, not one per spelling (see `cased`).
        fn parse(pattern: &str) -> Parsed {
            let mut ast = regex_syntax::ast::parse::Parser::new()
                .parse(pattern)
                .ok()?;
            let caseless = case_kept(&mut ast);
            let hir = regex_syntax::hir::translate::Translator::new()
                .translate(pattern, &ast)
                .ok()?;
            Some((hir, caseless))
        }
        // A pattern `regex-syntax` will not read may still *start* with one it
        // will. `(?=X)…` says that a match here requires `X` to match here
        // too, so whatever every match of `X` has to begin with, every match
        // of the whole pattern has to begin with. Around half of Sublime's
        // patterns get no prefilter because of lookaround, and a good few of
        // those are lookaround at the front.
        //
        // Still a necessary condition and nothing more: the literals are
        // required *at the match position*, so requiring them anywhere in the
        // rest of the line is weaker than the truth, which is the safe
        // direction. And it is checked either way — every rejection goes to
        // the engine it skipped under the `debug_assert` in `search`.
        //
        // Failing that, the part in front of the first lookaround: `HX` with
        // `X` a lookaround matches only where `H` does.
        //
        // And last, a reading `regex-syntax` can parse that matches wherever
        // the pattern does, and more: see `widened`.
        //
        // What every match ends with is in the rest of the line as surely as
        // what it starts with, and is the answer for `\s*::` or `\w+\s*<`.
        let spelled = spelled(pattern);
        let pattern = spelled.as_str();
        let widened = widened(pattern);
        let readings: [Option<&str>; 5] = [
            // `regex-syntax` reads no lookaround, and would only say so at the end.
            Some(pattern).filter(|pattern| !has_lookaround(pattern)),
            lookahead_head(pattern),
            lookaround_free_head(pattern),
            lookahead_head(pattern).and_then(lookaround_free_head),
            widened.as_deref(),
        ];
        // A reading the same as an earlier one can only say what that one said.
        let readings: [Option<&str>; 5] = std::array::from_fn(|i| {
            readings[i].filter(|reading| !readings[..i].contains(&Some(reading)))
        });
        // Oniguruma's `\G` matches where the search began, so moving the start moves it.
        let movable = !pattern.contains("\\G");
        // Each reading is parsed, and its literals extracted, at most once:
        // the pass for not-empty searches differs only in what `literals_of` keeps.
        let parsed: [OnceCell<Parsed>; 5] = Default::default();
        let prefixes: [OnceCell<Option<(Seq, bool)>>; 5] = Default::default();
        let suffixes: [OnceCell<Option<(Seq, bool)>>; 5] = Default::default();
        fn literals<'a>(
            cell: &'a OnceCell<Option<(Seq, bool)>>,
            parsed: &OnceCell<Parsed>,
            reading: Option<&str>,
            kind: ExtractKind,
        ) -> Option<(&'a Seq, bool)> {
            cell.get_or_init(|| {
                let parsed = parsed.get_or_init(|| reading.and_then(parse));
                parsed
                    .as_ref()
                    .map(|(hir, caseless)| (Extractor::new().kind(kind).extract(hir), *caseless))
            })
            .as_ref()
            .map(|(seq, caseless)| (seq, *caseless))
        }
        // A second pass over literals the first found nothing in finds nothing
        // either, unless an empty match was what stopped it.
        let worth = |seq: &Seq, not_empty: bool| {
            !not_empty
                || seq.literals().is_some_and(|literals| {
                    literals
                        .iter()
                        .any(|literal| literal.is_exact() && literal.is_empty())
                })
        };
        // An automaton costs more to build and to search with than SIMD, so
        // an end SIMD can search is taken before either end that needs one.
        let found = |indices: &[usize], not_empty| {
            indices.iter().find_map(|&i| {
                let narrowed: [OnceCell<Option<Vec<Vec<u8>>>>; 2] = Default::default();
                let prefilter = |end: End, automaton| {
                    let literals = narrowed[end as usize]
                        .get_or_init(|| {
                            let (cells, kind) = match end {
                                End::Start => (&prefixes, ExtractKind::Prefix),
                                End::Finish => (&suffixes, ExtractKind::Suffix),
                            };
                            let (seq, caseless) =
                                literals(&cells[i], &parsed[i], readings[i], kind)?;
                            worth(seq, not_empty)
                                .then(|| Self::literals_of(seq, end, caseless, not_empty))
                                .flatten()
                        })
                        .as_deref()?;
                    Some(Prefilter {
                        literals: Self::searcher(literals, automaton)?,
                        starts: movable && matches!(end, End::Start),
                        not_empty,
                    })
                };
                prefilter(End::Start, false)
                    .or_else(|| prefilter(End::Finish, false))
                    .or_else(|| prefilter(End::Start, true))
                    .or_else(|| prefilter(End::Finish, true))
            })
        };
        // Failing that, the same without the matches that are empty, which a
        // scope-only rule never asks for: Rust's `\b(?x: |Box|Option…)\b` is
        // filtered on its names. Not through `(?=X)`, where the empty match
        // is `X`'s and the pattern's may go on past it.
        found(&[0, 1, 2, 3, 4], false).or_else(|| found(&[0, 2, 4], true))
    }

    /// The literals of `seq` worth a searcher, those at `end` of every match. Where
    /// the pattern ignores case they are `caseless`, read with case kept: each
    /// is searched for in every spelling the engine matches (see [`cased`]),
    /// and where the engine also folds a character to several, first cut to
    /// what [`unfolded`] says a matching text has to hold.
    fn literals_of(
        seq: &regex_syntax::hir::literal::Seq,
        end: End,
        caseless: bool,
        not_empty: bool,
    ) -> Option<Vec<Vec<u8>>> {
        let kept = seq
            .literals()?
            .iter()
            // An exact empty literal is a whole match that is empty.
            .filter(|literal| !(not_empty && literal.is_exact() && literal.is_empty()));
        Some(if caseless {
            let folded: Vec<Vec<Caseless>> = kept
                .map(|literal| {
                    let bytes = match regex_impl::FOLDS_TO_SEVERAL {
                        true => unfolded(literal.as_bytes(), literal.is_exact(), end),
                        false => literal.as_bytes(),
                    };
                    whole_chars(bytes, end).chars().map(Caseless::of).collect()
                })
                .collect();
            let weight = |literal: &[Caseless]| {
                literal
                    .iter()
                    .fold(1usize, |n, c| n.saturating_mul(c.spellings))
            };
            narrowed(folded.iter().map(Vec::as_slice).collect(), end, weight)?
                .into_iter()
                .flat_map(spellings)
                .collect()
        } else {
            narrowed(kept.map(|literal| literal.as_bytes()).collect(), end, |_| 1)?
                .into_iter()
                .map(<[u8]>::to_vec)
                .collect()
        })
    }

    /// The searcher for `literals`: SIMD's, or else, given leave to build
    /// one, an `automaton`.
    fn searcher(literals: &[Vec<u8>], automaton: bool) -> Option<Literals> {
        if let [only] = literals {
            return Some(Literals::One(
                memchr::memmem::Finder::new(only).into_owned(),
            ));
        }
        if !automaton {
            let mut packed = aho_corasick::packed::Config::new().builder();
            return packed
                .extend(literals)
                .build()
                .map(|set| Literals::Packed(Box::new(set)));
        }
        // Leftmost, since the standard kind reports the match that ends first.
        let set = aho_corasick::AhoCorasick::builder()
            .match_kind(aho_corasick::MatchKind::LeftmostFirst)
            .build(literals)
            .ok()?;
        Some(Literals::Any(Box::new(set)))
    }
}

/// Which end of a match a prefilter's literals are at.
#[derive(Clone, Copy)]
enum End {
    Start,
    Finish,
}

/// `literals` cut from their open `end` until few enough are left, each
/// standing for `weight` of them; `None` where that leaves none or empty ones.
///
/// A very wide alternation costs more to run than the searches it saves.
/// `(?i:...)` is what produces these: case folding turns four letters into
/// sixteen literals. Shorter literals are still at that end of every match, so
/// they are cut until few enough are left: `(@)(?i:supports)` is searched for
/// its `@`.
fn narrowed<T: Ord>(
    mut literals: Vec<&[T]>,
    end: End,
    weight: impl Fn(&[T]) -> usize,
) -> Option<Vec<&[T]>> {
    // An empty literal is in everything and rules nothing out.
    if literals.is_empty() || literals.iter().any(|literal| literal.is_empty()) {
        return None;
    }
    let total = |literals: &[&[T]]| {
        literals
            .iter()
            .fold(0usize, |sum, literal| sum.saturating_add(weight(literal)))
    };
    minimal(&mut literals, end);
    let mut keep = literals.iter().map(|literal| literal.len()).max()?;
    while total(&literals) > 64 && keep > 1 {
        keep -= 1;
        for literal in &mut literals {
            let cut = literal.len().saturating_sub(keep);
            *literal = match end {
                End::Start => &literal[..literal.len() - cut],
                End::Finish => &literal[cut..],
            };
        }
        minimal(&mut literals, end);
    }
    (total(&literals) <= 64).then_some(literals)
}

/// `literals` without the ones that hold another at `end`: a match holding
/// `ab` holds `a` there too, so searching for `ab` as well finds nothing more.
fn minimal<T: Ord>(literals: &mut Vec<&[T]>, end: End) {
    match end {
        End::Start => {
            literals.sort_unstable();
            literals.dedup_by(|literal, kept| literal.starts_with(kept));
        }
        End::Finish => {
            literals.sort_unstable_by(|a, b| a.iter().rev().cmp(b.iter().rev()));
            literals.dedup_by(|literal, kept| literal.ends_with(kept));
        }
    }
}

/// Every character `c` matches where case is ignored, smallest first: its
/// simple case folding, which is what `regex-syntax` reads `(?i)` as.
fn cased(c: char) -> Cow<'static, [char]> {
    static ASCII: [char; 128] = {
        let mut chars = ['\0'; 128];
        let mut at = 0;
        while at < 128 {
            chars[at] = at as u8 as char;
            at += 1;
        }
        chars
    };
    static LETTERS: [[char; 2]; 26] = {
        let mut letters = [['\0'; 2]; 26];
        let mut at = 0;
        while at < 26 {
            letters[at] = [(b'A' + at as u8) as char, (b'a' + at as u8) as char];
            at += 1;
        }
        letters
    };
    match c.to_ascii_lowercase() {
        // The Kelvin sign and the long s fold to these two.
        'k' => Cow::Borrowed(&['K', 'k', '\u{212a}']),
        's' => Cow::Borrowed(&['S', 's', 'ſ']),
        lower @ 'a'..='z' => Cow::Borrowed(&LETTERS[lower as usize - 'a' as usize]),
        _ if c.is_ascii() => Cow::Borrowed(std::slice::from_ref(&ASCII[c as usize])),
        _ => {
            use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};
            let mut class = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
            class.case_fold_simple();
            Cow::Owned(
                class
                    .iter()
                    .flat_map(|range| range.start()..=range.end())
                    .collect(),
            )
        }
    }
}

/// A character of a literal that ignores case: the first of its spellings,
/// so that two spellings of one word are one literal, and how many there are.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Caseless {
    first: char,
    spellings: usize,
}

impl Caseless {
    fn of(c: char) -> Self {
        let spellings = cased(c);
        Caseless {
            first: spellings[0],
            spellings: spellings.len(),
        }
    }
}

/// Every spelling of `literal` that ignoring case matches, as bytes.
fn spellings(literal: &[Caseless]) -> Vec<Vec<u8>> {
    literal.iter().fold(vec![Vec::new()], |spelled, c| {
        let variants = cased(c.first);
        spelled
            .iter()
            .flat_map(|head| {
                variants.iter().map(move |&variant| {
                    let mut longer = head.clone();
                    longer.extend_from_slice(variant.encode_utf8(&mut [0; 4]).as_bytes());
                    longer
                })
            })
            .collect()
    })
}

/// The whole characters of `literal`, which `regex-syntax` may have cut
/// inside one at its open `end`.
fn whole_chars(literal: &[u8], end: End) -> &str {
    let whole = match end {
        End::Start => match std::str::from_utf8(literal) {
            Ok(whole) => return whole,
            Err(error) => &literal[..error.valid_up_to()],
        },
        End::Finish => &literal[literal.iter().take_while(|&&b| b & 0xc0 == 0x80).count()..],
    };
    std::str::from_utf8(whole).unwrap_or_default()
}

/// Turns off ignoring case everywhere in `ast`, and says whether it was on
/// anywhere. What the result matches is then matched by the pattern in some
/// spelling, letter for letter.
fn case_kept(ast: &mut regex_syntax::ast::Ast) -> bool {
    use regex_syntax::ast::{Ast, Flag, Flags, FlagsItemKind, GroupKind};
    fn kept(flags: &mut Flags) -> bool {
        let on = flags
            .items
            .iter()
            .take_while(|item| item.kind != FlagsItemKind::Negation)
            .any(|item| item.kind == FlagsItemKind::Flag(Flag::CaseInsensitive));
        flags
            .items
            .retain(|item| item.kind != FlagsItemKind::Flag(Flag::CaseInsensitive));
        on
    }
    match ast {
        Ast::Flags(set) => kept(&mut set.flags),
        Ast::Group(group) => {
            let on = match &mut group.kind {
                GroupKind::NonCapturing(flags) => kept(flags),
                _ => false,
            };
            case_kept(&mut group.ast) | on
        }
        Ast::Repetition(repetition) => case_kept(&mut repetition.ast),
        Ast::Alternation(alternation) => alternation
            .asts
            .iter_mut()
            .fold(false, |on, ast| case_kept(ast) | on),
        Ast::Concat(concat) => concat
            .asts
            .iter_mut()
            .fold(false, |on, ast| case_kept(ast) | on),
        _ => false,
    }
}

/// What of `literal` a text matching it has to hold, where the engine ignoring
/// case matches one character against several: Oniguruma's `(?i)ss` matches
/// `ß`, and `ff`, `fi`, `fl` and `st` their ligatures, which hold none of
/// those letters. `regex-syntax` folds one character to one.
///
/// The folds that come out as plain letters are those pairs; every other one
/// holds a character that is not, with at most a letter beside it (`ŉ` is
/// `ʼn`). So a prefix is cut before the first pair, or before the first such
/// character and the letter in front of it, and a suffix after the last of
/// either and the letter behind it. `ſ` and the Kelvin sign are the letters
/// `s` and `k` here, as they are to both. A literal `regex-syntax` cut short
/// may run on into a pair, so where nothing was cut here it loses the letter
/// at its open end if that letter can be half of one.
fn unfolded(literal: &[u8], exact: bool, end: End) -> &[u8] {
    // Each character as its byte range and the ASCII letter it folds to, if any.
    let mut letters = Vec::with_capacity(literal.len());
    let mut at = 0;
    while at < literal.len() {
        let rest = &literal[at..];
        let (len, letter) = if rest.starts_with("ſ".as_bytes()) {
            (2, Some(b's'))
        } else if rest.starts_with("\u{212a}".as_bytes()) {
            (3, Some(b'k'))
        } else {
            (1, rest[0].is_ascii().then(|| rest[0].to_ascii_lowercase()))
        };
        letters.push((at, at + len, letter));
        at += len;
    }
    let letter = |index: usize| letters.get(index).and_then(|&(_, _, letter)| letter);
    let foreign = |index: usize| index < letters.len() && letter(index).is_none();
    let pair = |index: usize| {
        matches!(
            (letter(index), letter(index + 1)),
            (Some(b's'), Some(b's' | b't')) | (Some(b'f'), Some(b'f' | b'i' | b'l'))
        )
    };
    let count = letters.len();
    match end {
        End::Start => {
            let cut = (0..count).find(|&index| pair(index) || foreign(index) || foreign(index + 1));
            match cut {
                Some(index) => &literal[..letters[index].0],
                None if !exact && matches!(letter(count.wrapping_sub(1)), Some(b's' | b'f')) => {
                    &literal[..letters[count - 1].0]
                }
                None => literal,
            }
        }
        End::Finish => {
            let behind = |index: usize| index.checked_sub(1);
            let cut = (0..count).rev().find(|&index| {
                behind(index).is_some_and(|before| pair(before) || foreign(before))
                    || foreign(index)
            });
            match cut {
                Some(index) => &literal[letters[index].1..],
                None if !exact && matches!(letter(0), Some(b's' | b't' | b'f' | b'i' | b'l')) => {
                    &literal[letters[0].1..]
                }
                None => literal,
            }
        }
    }
}

/// How a lookaround group opens.
const LOOKAROUNDS: [&str; 4] = ["(?=", "(?!", "(?<=", "(?<!"];

/// Whether `pattern` has a lookaround anywhere.
fn has_lookaround(pattern: &str) -> bool {
    structure(pattern).into_iter().any(|(at, c)| {
        c == b'('
            && LOOKAROUNDS
                .iter()
                .any(|open| pattern[at..].starts_with(open))
    })
}

/// What is inside a leading `(?=…)`, if the pattern opens
/// with one.
///
/// Text rather than a parse, because the point is to hand a *smaller string*
/// to the parser that could not read the whole one. Only a positive lookahead
/// at the very front: `(?!…)` says what is not there and rules nothing in, and
/// one anywhere else in the pattern is a condition on a position this cannot
/// know.
///
/// The scan has to know about escapes and character classes, or `(?=[)])`
/// ends at the wrong place — and a lookahead cut short is a *different*
/// expression, which is the one way this could produce literals that are not
/// required. See [`structure`].
///
/// **And the lookahead has to govern the whole pattern.** `(?=X)|Y` is an
/// alternation whose second branch never sees `X` at all, so `X`'s literals
/// are required by one reading and by nothing else — this is the shape that
/// caught it, out of OCaml:
///
/// ```text
/// (?=\b(type|val|external|class|module|end)\b)|^\s*(?m:$)
/// ```
///
/// A blank line matches the right-hand branch and holds none of those words,
/// so filtering on them skips a search that would have matched. So a `|` left
/// at depth zero after the group means no prefilter.
fn lookahead_head(pattern: &str) -> Option<&str> {
    let rest = pattern.strip_prefix("(?=")?;
    // Where the lookahead group ends, and then whether what follows it is
    // another way for the whole pattern to match. Reading later parens as if
    // they could still close the group is how this once returned
    // `\bfn\b)(?<!\.` for `(?=\bfn\b)(?<!\.)`, which is not an expression.
    let (mut depth, mut end) = (1usize, None);
    for (at, c) in structure(rest) {
        match c {
            b'(' => depth += 1,
            b')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 && end.is_none() {
                    end = Some(at);
                    depth = 1;
                }
            }
            // A branch of the whole pattern, which never sees the lookahead.
            b'|' if depth == 1 && end.is_some() => return None,
            _ => {}
        }
    }
    match end {
        Some(end) if end > 0 => Some(&rest[..end]),
        _ => None,
    }
}

/// What comes before the first lookaround at the top level of `pattern`, if
/// there is one and something comes before it: every match of the whole
/// begins with a match of that. Not when the top level is an alternation,
/// whose other branches need not start with it.
fn lookaround_free_head(pattern: &str) -> Option<&str> {
    let (mut depth, mut cut) = (0usize, None);
    for (at, c) in structure(pattern) {
        match c {
            b'(' => {
                if depth == 0
                    && cut.is_none()
                    && LOOKAROUNDS
                        .iter()
                        .any(|open| pattern[at..].starts_with(open))
                {
                    cut = Some(at);
                }
                depth += 1;
            }
            b')' => depth = depth.checked_sub(1)?,
            b'|' if depth == 0 => return None,
            _ => {}
        }
    }
    match cut {
        Some(at) if at > 0 => Some(&pattern[..at]),
        _ => None,
    }
}

/// `pattern` read so that `regex-syntax` can parse it, matching wherever it
/// matches and possibly more, which is all a prefilter needs.
///
/// A lookaround is a condition, so dropping one only widens the pattern — but
/// a positive lookahead with nothing after it to the end of the pattern is
/// read as text, since what it requires is then in the line after the match.
/// Possessive and atomic forms widen to their backtracking ones, and `\h` is
/// Oniguruma's `[0-9a-fA-F]`. Anything without such a reading, a
/// backreference or `\G` say, gives `None`.
fn widened(pattern: &str) -> Option<String> {
    let bytes = pattern.as_bytes();
    let mut closes = HashMap::new();
    let mut open = Vec::new();
    for (at, c) in structure(pattern) {
        match c {
            b'(' => open.push(at),
            b')' => {
                closes.insert(open.pop()?, at);
            }
            _ => {}
        }
    }
    let mut out = String::with_capacity(pattern.len());
    let (mut at, mut class, mut quantified) = (0, 0usize, false);
    while at < bytes.len() {
        let rest = &pattern[at..];
        let c = bytes[at];
        if c == b'\\' {
            let next = *bytes.get(at + 1)?;
            match next {
                b'h' if class > 0 => out.push_str("0-9a-fA-F"),
                b'h' => out.push_str("[0-9a-fA-F]"),
                b'H' if class == 0 => out.push_str("[^0-9a-fA-F]"),
                b'H'
                | b'G'
                | b'K'
                | b'R'
                | b'X'
                | b'Z'
                | b'g'
                | b'k'
                | b'1'..=b'9'
                | b'y'
                | b'Y'
                | b'O' => return None,
                _ => {
                    out.push('\\');
                    // A whole character, which may be more than one byte.
                    let len = rest[1..].chars().next()?.len_utf8();
                    out.push_str(&rest[1..1 + len]);
                    at += 1 + len;
                    quantified = false;
                    continue;
                }
            }
            at += 2;
            quantified = false;
            continue;
        }
        if class > 0 {
            match c {
                b'[' => class += 1,
                b']' => class -= 1,
                _ => {}
            }
        } else if c == b'[' {
            class = 1;
            // A `]` straight after the opening bracket is a member.
            let head = if rest.starts_with("[^]") {
                3
            } else if rest.starts_with("[]") {
                2
            } else {
                1
            };
            out.push_str(&rest[..head]);
            at += head;
            quantified = false;
            continue;
        } else if c == b'(' && rest.starts_with("(?#") {
            at += rest.find(')')? + 1;
            continue;
        } else if c == b'(' {
            let close = *closes.get(&at)?;
            if rest.starts_with("(?=") && pattern[close + 1..].bytes().all(|c| c == b')') {
                out.push_str("(?:");
                at += 3;
                quantified = false;
                continue;
            }
            if LOOKAROUNDS.iter().any(|o| rest.starts_with(o)) {
                // And whatever quantified it, or that would quantify the atom before.
                at = close + 1;
                let after = &pattern[at..];
                let counted = after
                    .strip_prefix('{')
                    .and_then(|counts| counts.find('}').map(|end| (counts, end)))
                    .filter(|(counts, end)| {
                        counts[..*end]
                            .bytes()
                            .all(|c| c.is_ascii_digit() || c == b',')
                    })
                    .map_or(0, |(_, end)| end + 2);
                at += counted
                    + after[counted..]
                        .bytes()
                        .take_while(|c| b"*+?".contains(c))
                        .count();
                continue;
            }
            if rest.starts_with("(?>") {
                out.push_str("(?:");
                at += 3;
                quantified = false;
                continue;
            }
            if rest.starts_with("(?~") || rest.starts_with("(?(") || rest.starts_with("(?'") {
                return None;
            }
        } else if c == b'+' && quantified {
            // `*+`, `++` and `?+` are possessive; `{n}+` is not, in Ruby's syntax.
            at += 1;
            quantified = false;
            continue;
        }
        quantified = class == 0 && matches!(c, b'*' | b'+' | b'?') && !quantified;
        let len = rest.chars().next()?.len_utf8();
        out.push_str(&rest[..len]);
        at += len;
    }
    Some(out)
}

/// `pattern` with the whitespace and `#` in its character classes escaped,
/// and `\<` and `\>` spelled as the brackets they are.
///
/// Under `(?x)` `regex-syntax` skips them in a class as well, and Oniguruma
/// does not: `(?x: [ \t]*` would read as tabs only, so a match starting with
/// a space would be one the prefilter put past the start. And `regex-syntax`
/// reads `\<` as the start of a word, so `\<x` would start at the `x`.
fn spelled(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut class = 0usize;
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                match chars.next() {
                    Some(bracket @ ('<' | '>')) => out.push(bracket),
                    escaped => {
                        out.push(c);
                        out.extend(escaped);
                    }
                }
                continue;
            }
            '[' => {
                class += 1;
                out.push(c);
                // A `]` first in a class, after any `^`, is a member.
                if chars.peek() == Some(&'^') {
                    out.extend(chars.next());
                }
                if chars.peek() == Some(&']') {
                    out.extend(chars.next());
                }
                continue;
            }
            ']' if class > 0 => class -= 1,
            '(' if class == 0 && chars.peek() == Some(&'?') => {
                // A `(?#…)` comment is not structure, and may hold a `[`.
                out.push(c);
                out.extend(chars.next());
                if chars.peek() == Some(&'#') {
                    for c in chars.by_ref() {
                        out.push(c);
                        if c == ')' {
                            break;
                        }
                    }
                }
                continue;
            }
            c if class > 0 && (c.is_whitespace() || c == '#') => {
                out.push_str(&format!("\\x{{{:x}}}", c as u32));
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    out
}

/// The parens and bars of `pattern` that are structure — not escaped, not in
/// a character class, not in a `(?#…)` comment — with their byte offsets.
///
/// Classes nest in Oniguruma (`[a[^b]]`), and a `]` first in a class is a
/// member: a flat reading of Julia's nested classes ended a lookahead early.
fn structure(pattern: &str) -> Vec<(usize, u8)> {
    let bytes = pattern.as_bytes();
    let (mut found, mut class, mut at) = (Vec::new(), 0usize, 0);
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => at += 1,
            b'[' => {
                class += 1;
                at += 1;
                if bytes.get(at) == Some(&b'^') {
                    at += 1;
                }
                if bytes.get(at) == Some(&b']') {
                    at += 1;
                }
                continue;
            }
            b']' if class > 0 => class -= 1,
            _ if class > 0 => {}
            b'(' if pattern[at..].starts_with("(?#") => match pattern[at..].find(')') {
                Some(close) => at += close,
                None => break,
            },
            c @ (b'(' | b')' | b'|') => found.push((at, c)),
            _ => {}
        }
        at += 1;
    }
    found
}

/// A region contains text positions for capture groups in a match result.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Region {
    region: regex_impl::Region,
}

impl Regex {
    /// Create a new regex from the pattern string.
    ///
    /// Note that the regex compilation happens on first use, which is why this method does not
    /// return a result.
    pub fn new(regex_str: String) -> Self {
        Self::with_written(regex_str, None)
    }

    /// The same, remembering what the pattern was written as.
    pub(crate) fn with_written(regex_str: String, as_written: Option<Box<str>>) -> Self {
        Self {
            inner: Arc::new(Compiled {
                regex_str: regex_str.into(),
                as_written,
                regex: OnceLock::new(),
                regex_not_empty: OnceLock::new(),
                prefilter: OnceLock::new(),
            }),
        }
    }

    /// The same, for a pattern that will be searched once
    /// and thrown away.
    ///
    /// Backreference patterns are rebuilt at every token they are tried at —
    /// `substitute_backrefs_in_regex` makes a new pattern out of what the last
    /// match captured — so working out a prefilter for one costs a
    /// `regex-syntax` parse per token to save at most a single search. That is
    /// the wrong trade, and this is how the parser says so.
    pub fn new_unfiltered(regex_str: String) -> Self {
        let prefilter = OnceLock::new();
        let _ = prefilter.set(None);
        Self {
            inner: Arc::new(Compiled {
                regex_str: regex_str.into(),
                as_written: None,
                regex: OnceLock::new(),
                regex_not_empty: OnceLock::new(),
                prefilter,
            }),
        }
    }

    /// Check whether the pattern compiles as a valid regex or not.
    pub fn try_compile(regex_str: &str) -> Option<Box<dyn Error + Send + Sync + 'static>> {
        regex_impl::Regex::new(regex_str).err()
    }

    /// Return the regex pattern.
    pub fn regex_str(&self) -> &str {
        &self.inner.regex_str
    }

    /// The pattern as written, before its variables were expanded, where it is known.
    pub(crate) fn as_written(&self) -> Option<&str> {
        self.inner.as_written.as_deref()
    }

    /// Check if the regex matches the given text.
    pub fn is_match(&self, text: &str) -> bool {
        self.engine()
            .ok_or_else(|| self.why())
            .expect("regex string should be pre-tested")
            .is_match(text)
    }

    /// Search for the pattern in the given text from begin/end positions.
    ///
    /// If a region is passed, it is used for storing match group positions. The argument allows
    /// the [`Region`] to be reused between searches, which makes a significant performance
    /// difference.
    ///
    /// When `allow_empty` is `false`, zero-length matches are rejected by the engine itself.
    /// Pass `false` for match patterns whose operation does not push, set, pop, or embed a
    /// context, to prevent the parser from stalling at the same position. Pass `true` in every
    /// other situation (lookaheads used with branch/fail, empty patterns used with pop/set,
    /// escape patterns, variable-substitution helpers, etc.).
    ///
    /// Panics if the engine cannot compile the pattern: [`try_compile`] says.
    ///
    /// [`Region`]: struct.Region.html
    /// [`try_compile`]: Self::try_compile
    pub fn search(
        &self,
        text: &str,
        begin: usize,
        end: usize,
        region: Option<&mut Region>,
        allow_empty: bool,
    ) -> bool {
        self.find(text, begin, end, region, allow_empty)
            .ok_or_else(|| self.why())
            .expect("regex string should be pre-tested")
    }

    /// [`search`](Self::search), for the parser: a pattern the engine cannot
    /// compile — one a dump carried from a build with the other engine, or a
    /// definition made in code — is an error of the line, not a panic (#564).
    #[cfg(feature = "parsing")]
    pub(crate) fn try_search(
        &self,
        text: &str,
        begin: usize,
        end: usize,
        region: Option<&mut Region>,
        allow_empty: bool,
    ) -> Result<bool, Box<crate::parsing::ParsingError>> {
        self.find(text, begin, end, region, allow_empty)
            .ok_or_else(|| {
                Box::new(crate::parsing::ParsingError::RegexCompile {
                    pattern: self.inner.regex_str.to_string(),
                    error: self.why().to_string(),
                })
            })
    }

    /// The search both of those are, or `None` where the pattern does not
    /// compile. Small answers on purpose: this is asked per pattern per token.
    fn find(
        &self,
        text: &str,
        begin: usize,
        end: usize,
        region: Option<&mut Region>,
        allow_empty: bool,
    ) -> Option<bool> {
        // The prefilter, in front of whichever engine is
        // about to be asked. It is a necessary condition on the *pattern*, so
        // it holds for the not-empty variant too — that one is this pattern
        // with zero-width matches ruled out, which can only ever match less.
        let mut from = begin;
        let prefilter = self
            .prefilter()
            .filter(|prefilter| !(prefilter.not_empty && allow_empty));
        if let Some(prefilter) = prefilter {
            // To the end of the text and not of the range: a match starting
            // inside the range may end, and hold its suffix, beyond it.
            let skip = begin.min(text.len());
            match prefilter.first(&text.as_bytes()[skip..]) {
                // Past the range, Oniguruma would read the start as a backward search.
                Some(at) if skip + at <= end => from = skip + at,
                _ => {
                    // The whole safety argument for the prefilter, checked rather
                    // than argued, on every debug build and every test run: what
                    // it turned away must be what the engine would have turned
                    // away. `regex-syntax` and Oniguruma are two readings of one
                    // pattern string, and this is where they would disagree.
                    debug_assert!(
                        !match allow_empty {
                            true => self.engine(),
                            false => self.regex_not_empty(),
                        }
                        .is_some_and(|regex| regex.search(text, begin, end, None)),
                        "prefilter rejected a line the engine matches: {:?}",
                        self.inner.regex_str
                    );
                    return Some(false);
                }
            }
        }
        let regex = if allow_empty {
            self.engine()?
        } else {
            match self.regex_not_empty() {
                Some(regex) => regex,
                // A pattern that can only match empty, unless it does not compile at all.
                None => return self.engine().map(|_| false),
            }
        };
        // Skipping to the first literal is what Oniguruma does not do for a
        // pattern like `(//+)?\n`, which it tries at every position instead.
        #[cfg(debug_assertions)]
        if from != begin {
            debug_assert!(text.is_char_boundary(from));
            let mut whole = regex_impl::new_region();
            let mut skipped = regex_impl::new_region();
            let positions =
                |region: &regex_impl::Region| (0..100).map(|i| region.pos(i)).collect::<Vec<_>>();
            let a = regex.search(text, begin, end, Some(&mut whole));
            let b = regex.search(text, from, end, Some(&mut skipped));
            debug_assert!(
                a == b && (!a || positions(&whole) == positions(&skipped)),
                "prefilter moved the start past a match: {:?}",
                self.inner.regex_str
            );
        }
        Some(regex.search(text, from, end, region.map(|r| &mut r.region)))
    }

    /// Whether this pattern got a prefilter at all.
    ///
    /// The prefilter is invisible when it stops working. If `extract` began
    /// answering `None` for everything — a `regex-syntax` upgrade that parses
    /// one construct differently, a guard clause that grew too strict — every
    /// test would still pass, every file would still be coloured correctly,
    /// and colouring a line would quietly cost twice what it costs now. So
    /// there is a test that a pattern which *can* be filtered is, and this is
    /// the only thing it needs to see. Nothing in the parser calls it.
    pub fn has_prefilter(&self) -> bool {
        self.prefilter().is_some()
    }

    fn prefilter(&self) -> Option<&Prefilter> {
        self.inner
            .prefilter
            .get_or_init(|| Prefilter::extract(&self.inner.regex_str).map(Box::new))
            .as_deref()
    }

    /// The compiled regex, or `None` where the engine cannot compile it.
    fn engine(&self) -> Option<&regex_impl::Regex> {
        self.inner
            .regex
            .get_or_init(|| regex_impl::Regex::new(&self.inner.regex_str).ok())
            .as_ref()
    }

    /// Why the engine cannot compile the pattern: compiled again for the
    /// reason, which is only ever wanted once.
    #[cold]
    fn why(&self) -> Box<dyn Error + Send + Sync + 'static> {
        Self::try_compile(&self.inner.regex_str).unwrap_or_else(|| "does not compile".into())
    }

    fn regex_not_empty(&self) -> Option<&regex_impl::Regex> {
        self.inner
            .regex_not_empty
            .get_or_init(|| regex_impl::Regex::new_find_not_empty(&self.inner.regex_str).ok())
            .as_ref()
    }
}

impl PartialEq for Regex {
    fn eq(&self, other: &Regex) -> bool {
        self.inner.regex_str == other.inner.regex_str
    }
}

impl Eq for Regex {}

impl Serialize for Regex {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(&self.inner.regex_str)
    }
}

impl<'de> Deserialize<'de> for Regex {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let regex_str = String::deserialize(deserializer)?;
        Ok(interned(regex_str))
    }
}

impl Region {
    pub fn new() -> Self {
        Self {
            region: regex_impl::new_region(),
        }
    }

    /// Get the start/end positions of the capture group with given index.
    ///
    /// If there is no match for that group or the index does not correspond to a group, `None` is
    /// returned. The index 0 returns the whole match.
    pub fn pos(&self, index: usize) -> Option<(usize, usize)> {
        self.region.pos(index)
    }
}

impl Default for Region {
    fn default() -> Self {
        Self::new()
    }
}

// With both engines on, Oniguruma is the one searched with, and fancy-regex is
// built for nothing: the `regex_impl` below says so.
#[cfg(all(feature = "regex-fancy", feature = "regex-onig"))]
use fancy_regex as _;

#[cfg(feature = "regex-onig")]
mod regex_impl {
    pub use onig::Region;
    use onig::{MatchParam, RegexOptions, SearchOptions, Syntax};
    use std::error::Error;

    #[derive(Debug)]
    pub struct Regex {
        regex: onig::Regex,
    }

    /// `(?i)ss` matches `ß`: see `unfolded`.
    pub const FOLDS_TO_SEVERAL: bool = true;

    pub fn new_region() -> Region {
        Region::with_capacity(8)
    }

    impl Regex {
        pub fn new(regex_str: &str) -> Result<Regex, Box<dyn Error + Send + Sync + 'static>> {
            let result = onig::Regex::with_options(
                regex_str,
                RegexOptions::REGEX_OPTION_CAPTURE_GROUP,
                Syntax::default(),
            );
            match result {
                Ok(regex) => Ok(Regex { regex }),
                Err(error) => Err(Box::new(error)),
            }
        }

        pub fn new_find_not_empty(
            regex_str: &str,
        ) -> Result<Regex, Box<dyn Error + Send + Sync + 'static>> {
            let result = onig::Regex::with_options(
                regex_str,
                RegexOptions::REGEX_OPTION_CAPTURE_GROUP
                    | RegexOptions::REGEX_OPTION_FIND_NOT_EMPTY,
                Syntax::default(),
            );
            match result {
                Ok(regex) => Ok(Regex { regex }),
                Err(error) => Err(Box::new(error)),
            }
        }

        pub fn is_match(&self, text: &str) -> bool {
            self.regex
                .match_with_options(text, 0, SearchOptions::SEARCH_OPTION_NONE, None)
                .is_some()
        }

        pub fn search(
            &self,
            text: &str,
            begin: usize,
            end: usize,
            region: Option<&mut Region>,
        ) -> bool {
            let matched = self.regex.search_with_param(
                text,
                begin,
                end,
                SearchOptions::SEARCH_OPTION_NONE,
                region,
                MatchParam::default(),
            );

            // If there's an error during search, treat it as non-matching.
            // For example, in case of catastrophic backtracking, onig should
            // fail with a "retry-limit-in-match over" error eventually.
            matches!(matched, Ok(Some(_)))
        }
    }
}

// If both regex-fancy and regex-onig are requested, this condition makes regex-onig win.
#[cfg(all(feature = "regex-fancy", not(feature = "regex-onig")))]
mod regex_impl {
    use std::error::Error;

    #[derive(Debug)]
    pub struct Regex {
        regex: fancy_regex::Regex,
    }

    #[derive(Clone, Debug, Eq, PartialEq)]
    pub struct Region {
        positions: Vec<Option<(usize, usize)>>,
    }

    /// The `regex` crate folds one character to one.
    pub const FOLDS_TO_SEVERAL: bool = false;

    pub fn new_region() -> Region {
        Region {
            positions: Vec::with_capacity(8),
        }
    }

    impl Regex {
        /// Every pattern's builder: Oniguruma's reading, searched from a position.
        ///
        /// The size limit is the `regex` crate's on what fancy-regex hands it,
        /// and its default refuses a counted repetition of a Unicode class —
        /// `bat`'s `hosts` has `[\w.-]{254,}`, which is 254 copies of `\w`.
        /// Raised so that every definition loads: that pattern then takes about
        /// 70 ms and 25 MB to compile, paid only where it is searched.
        fn builder(regex_str: &str) -> fancy_regex::RegexBuilder {
            let mut builder = fancy_regex::RegexBuilder::new(regex_str);
            builder
                .oniguruma_mode(true)
                .seek(true)
                .delegate_size_limit(32 << 20);
            builder
        }

        pub fn new(regex_str: &str) -> Result<Regex, Box<dyn Error + Send + Sync + 'static>> {
            match Self::builder(regex_str).build() {
                Ok(regex) => Ok(Regex { regex }),
                Err(error) => Err(Box::new(error)),
            }
        }

        pub fn new_find_not_empty(
            regex_str: &str,
        ) -> Result<Regex, Box<dyn Error + Send + Sync + 'static>> {
            match Self::builder(regex_str).find_not_empty(true).build() {
                Ok(regex) => Ok(Regex { regex }),
                Err(error) => Err(Box::new(error)),
            }
        }

        pub fn is_match(&self, text: &str) -> bool {
            // Errors are treated as non-matches
            self.regex.is_match(text).unwrap_or(false)
        }

        pub fn search(
            &self,
            text: &str,
            begin: usize,
            end: usize,
            region: Option<&mut Region>,
        ) -> bool {
            // If there's an error during search, treat it as non-matching.
            // For example, in case of catastrophic backtracking, fancy-regex should
            // fail with an error eventually.
            if let Ok(Some(captures)) = self.regex.captures_from_pos(&text[..end], begin) {
                if let Some(region) = region {
                    region.init_from_captures(&captures);
                }
                true
            } else {
                false
            }
        }
    }

    impl Region {
        fn init_from_captures(&mut self, captures: &fancy_regex::Captures<str>) {
            self.positions.clear();
            for i in 0..captures.len() {
                let pos = captures.get(i).map(|m| (m.start(), m.end()));
                self.positions.push(pos);
            }
        }

        pub fn pos(&self, i: usize) -> Option<(usize, usize)> {
            if i < self.positions.len() {
                self.positions[i]
            } else {
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caches_compiled_regex() {
        let regex = Regex::new(String::from(r"\w+"));

        assert!(regex.inner.regex.get().is_none());
        assert!(regex.is_match("test"));
        assert!(regex.inner.regex.get().is_some());
    }

    #[test]
    fn deserialized_regexes_of_one_string_are_compiled_once() {
        let first: Regex = serde_json::from_str(r#""interned\\d+""#).unwrap();
        let second: Regex = serde_json::from_str(r#""interned\\d+""#).unwrap();
        let other: Regex = serde_json::from_str(r#""interned\\w+""#).unwrap();
        assert!(Arc::ptr_eq(&first.inner, &second.inner));
        assert!(!Arc::ptr_eq(&first.inner, &other.inner));

        assert!(first.is_match("interned7"));
        assert!(second.inner.regex.get().is_some());
    }

    #[test]
    fn the_table_sheds_what_dropped_sets_left_behind() {
        let mut table = Interned::default();
        let kept: Vec<Regex> = (0..100).map(|i| table.get(format!("kept{i}"))).collect();
        for round in 0..20 {
            let dropped: Vec<Regex> = (0..1000)
                .map(|i| table.get(format!("round{round}-{i}")))
                .collect();
            drop(dropped);
        }
        assert!(table.regexes.len() < 3 * 1024, "{}", table.regexes.len());
        for (i, regex) in kept.iter().enumerate() {
            assert!(Arc::ptr_eq(
                &regex.inner,
                &table.get(format!("kept{i}")).inner
            ));
        }
    }

    #[test]
    fn a_regex_whose_last_holder_is_gone_is_not_kept() {
        let first: Regex = serde_json::from_str(r#""dropped\\d+""#).unwrap();
        let weak = Arc::downgrade(&first.inner);
        drop(first);
        assert!(weak.upgrade().is_none());
        let again: Regex = serde_json::from_str(r#""dropped\\d+""#).unwrap();
        assert_eq!(again.regex_str(), "dropped\\d+");
    }

    #[test]
    fn a_class_reads_its_whitespace_as_oniguruma_does() {
        for (pattern, reading) in [
            ("(?x: [ \\t]* a )", "(?x: [\\x{20}\\t]* a )"),
            ("[]# ]x", "[]\\x{23}\\x{20}]x"),
            (r"\[ ]", r"\[ ]"),
            ("(?#[) [ ]", "(?#[) [\\x{20}]"),
            (r"\<x\>", "<x>"),
            (r"\\<", r"\\<"),
        ] {
            assert_eq!(spelled(pattern), reading, "{pattern}");
        }
    }

    #[test]
    fn a_search_starts_at_the_first_literal_and_finds_what_the_engine_does() {
        let mut region = Region::new();
        for (pattern, text, found) in [
            (r"(//+)?\n", "x // y //\n", Some(((7, 10), Some((7, 9))))),
            (r"(//+)?\n", "x y\n", Some(((3, 4), None))),
            (
                "(?x: [ \t]* (`{3}) )",
                "  ```",
                Some(((0, 5), Some((2, 5)))),
            ),
            (r"ab(?=c|\G)", "xabc", Some(((1, 3), None))),
            (r"\<x", "a<x", Some(((1, 3), None))),
        ] {
            let regex = Regex::new(pattern.to_string());
            let matched = regex.search(text, 0, text.len(), Some(&mut region), true);
            assert_eq!(
                matched.then(|| (region.pos(0).unwrap(), region.pos(1))),
                found,
                "{pattern} in {text:?}"
            );
        }
        assert!(Regex::new(r"(//+)?\n".into()).prefilter().unwrap().starts);
        assert!(!Regex::new(r"ab(?=c|\G)".into()).prefilter().unwrap().starts);
    }

    #[test]
    fn a_wide_set_of_literals_is_cut_short_rather_than_dropped() {
        let mut region = Region::new();
        for (pattern, text, found) in [
            ("(@)(?i:supports)", "x @SuPpOrTs", Some((2, 11))),
            ("(@)(?i:supports)", "x supports", None),
            ("(?i:import|export)ed", "x ExPoRTed", Some((2, 10))),
            ("(?i:import|export)ed", "x EXPORTED", None),
        ] {
            let regex = Regex::new(pattern.to_string());
            assert!(regex.prefilter().is_some(), "{pattern}");
            let matched = regex.search(text, 0, text.len(), Some(&mut region), true);
            assert_eq!(matched.then(|| region.pos(0).unwrap()), found, "{pattern}");
        }
    }

    #[test]
    fn an_empty_alternative_filters_only_a_search_that_rules_empty_out() {
        let regex = Regex::new(r"\b(?:|Box|Option)\b".to_string());
        assert!(regex.prefilter().unwrap().not_empty);
        let mut region = Region::new();
        for (text, allow_empty, found) in [
            ("let x: Option", false, Some((7, 13))),
            ("let x", false, None),
            ("let x", true, Some((0, 0))),
        ] {
            let matched = regex.search(text, 0, text.len(), Some(&mut region), allow_empty);
            assert_eq!(matched.then(|| region.pos(0).unwrap()), found, "{text}");
        }
        // The empty match of a lookahead is not the pattern's.
        let regex = Regex::new(r"(?=|a)\w+".to_string());
        assert!(regex.prefilter().is_none());
        assert!(regex.search("bcd", 0, 3, None, false));
    }

    #[test]
    fn a_widened_pattern_matches_wherever_the_pattern_does() {
        for (pattern, reading) in [
            ("a++b*+c?+", Some("a+b*c?")),
            ("x{2}+", Some("x{2}+")),
            (r"[^\h_]\h", Some(r"[^0-9a-fA-F_][0-9a-fA-F]")),
            (r"\H", Some(r"[^0-9a-fA-F]")),
            (r"[\H]", None),
            (r"(a)\1", None),
            ("(?=a)b(?<!c)d", Some("bd")),
            ("b(?=a(?=c))", Some("b(?:a(?:c))")),
            ("b(?=a)+", Some("b")),
            ("(?:b(?=a)|c)", Some("(?:b|c)")),
            ("(?:c|b(?=a))", Some("(?:c|b(?:a))")),
            ("(?>a|b)(?#x)", Some("(?:a|b)")),
            (r"[(?=]\(?=", Some(r"[(?=]\(?=")),
        ] {
            assert_eq!(widened(pattern).as_deref(), reading, "{pattern}");
        }
    }

    #[test]
    fn a_character_the_engine_folds_to_several_is_not_filtered_away() {
        for (pattern, text) in [
            ("(?i)ss", "ß"),
            ("(?i)ff", "ﬀ"),
            ("(?i)st", "ﬆ"),
            ("(?i)ffi", "ﬃ"),
            ("(?i)(?:foo|bass)", "baß"),
            ("(?i)xclass\\b", "a xclaß"),
            ("(?i)\\bfirst", "ﬁrst"),
            ("(?i)ab\u{2bc}n", "abŉ"),
            ("(?i)\u{2bc}nab", "ŉab"),
            ("(?i:I\u{307})x", "İx"),
            ("(?i)ß", "SS"),
            ("(?i)ſt", "ﬅ"),
            ("(?i)\\bselect", "ſelect"),
        ] {
            let regex = Regex::new(pattern.to_string());
            let engine = regex.engine().unwrap().search(text, 0, text.len(), None);
            assert_eq!(
                regex.search(text, 0, text.len(), None, true),
                engine,
                "{pattern} in {text:?}"
            );
        }
    }

    #[test]
    fn a_literal_keeps_what_no_fold_can_hold() {
        for (literal, exact, end, kept) in [
            ("select", true, End::Start, "select"),
            ("select", false, End::Start, "select"),
            ("class", true, End::Start, "cla"),
            ("class", true, End::Finish, ""),
            ("glass_x", true, End::Finish, "_x"),
            ("stuff", true, End::Start, ""),
            ("ifs", false, End::Start, "if"),
            ("lid", false, End::Finish, "id"),
            ("abé", true, End::Start, "a"),
            ("éab", true, End::Finish, "b"),
            ("ſelect", true, End::Start, "ſelect"),
            ("\u{212a}ey", true, End::Start, "\u{212a}ey"),
            ("aſt", true, End::Start, "a"),
        ] {
            let got = unfolded(literal.as_bytes(), exact, end);
            assert_eq!(got, kept.as_bytes(), "{literal}");
        }
        // A word without a pair keeps its prefilter.
        for pattern in [
            "(?i)\\bwhere\\b",
            "(?i)\\bkey\\b",
            "(?i)\\b(?:begin|end)\\b",
        ] {
            assert!(Regex::new(pattern.into()).has_prefilter(), "{pattern}");
        }
        let first = Regex::new("(?i)\\bfirst\\b".into());
        assert_eq!(first.has_prefilter(), !regex_impl::FOLDS_TO_SEVERAL);
    }

    #[test]
    fn a_letter_is_spelled_as_regex_syntax_folds_it() {
        use regex_syntax::hir::{ClassUnicode, ClassUnicodeRange};
        for c in (0..=0x7f_u8)
            .map(char::from)
            .chain(['ſ', '\u{212a}', 'é', 'θ'])
        {
            let mut class = ClassUnicode::new([ClassUnicodeRange::new(c, c)]);
            class.case_fold_simple();
            let folded: Vec<char> = class
                .iter()
                .flat_map(|range| range.start()..=range.end())
                .collect();
            assert_eq!(cased(c)[..], folded[..], "{c:?}");
        }
    }

    #[test]
    fn a_pattern_that_ignores_case_is_filtered_on_every_spelling() {
        for (pattern, text) in [
            ("(?i)\\bkey\\b", "a \u{212a}EY"),
            ("(?i:select)", "x ſELECT"),
            ("\\b(?i:translateZ)", "TRANSLATEz"),
            ("(?i:caf\u{e9})", "CAF\u{c9}"),
            ("(?i:a(?-i)b)", "Ab"),
            ("(?i:a(?-i)b)", "AB"),
            ("(?-i:x)(?i:y)", "xY"),
            (
                "(</?)((?xi: html | head | body )(?=[\\t\\n\\f /<>]))",
                "</HeAd>",
            ),
        ] {
            let regex = Regex::new(pattern.to_string());
            assert!(regex.has_prefilter(), "{pattern}");
            let engine = regex.engine().unwrap().search(text, 0, text.len(), None);
            assert_eq!(
                regex.search(text, 0, text.len(), None, true),
                engine,
                "{pattern} in {text:?}"
            );
        }
        let mut ast = regex_syntax::ast::parse::Parser::new()
            .parse("(?-i)x(?s-i:y)")
            .unwrap();
        assert!(!case_kept(&mut ast));
        let mut ast = regex_syntax::ast::parse::Parser::new()
            .parse("x(?:y(?mi)z)")
            .unwrap();
        assert!(case_kept(&mut ast));
    }

    #[test]
    fn serde_as_string() {
        let pattern: Regex = serde_json::from_str("\"just a string\"").unwrap();
        assert_eq!(pattern.regex_str(), "just a string");
        let back_to_str = serde_json::to_string(&pattern).unwrap();
        assert_eq!(back_to_str, "\"just a string\"");
    }
}
