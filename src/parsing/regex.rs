use serde::de::{Deserialize, Deserializer};
use serde::ser::{Serialize, Serializer};
use std::borrow::Cow;
use std::collections::HashMap;
use std::error::Error;
use std::sync::{Arc, Mutex, OnceLock, Weak};

/// A search the engine stopped before it had an answer, at its limit on
/// backtracking: the pattern may or may not match there, and nobody knows which.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct GaveUp;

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
/// So each pattern carries what is `Known` of it, a `Prefilter` above all: the literal text every match of it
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
    known: OnceLock<Option<Box<Known>>>,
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

/// Which bytes a text holds: a bit for each ASCII one, the last of them, which
/// hardly any text has, for all the rest, and the first for every text.
///
/// Taken once for a line, it turns away most patterns there: nine searches in
/// ten find nothing, and most of those for a letter the line does not have.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ByteSet(u128);

impl ByteSet {
    pub(crate) fn of(bytes: &[u8]) -> ByteSet {
        ByteSet(bytes.iter().fold(1, |set, &b| set | 1 << b.min(0x7f)))
    }
}

/// What a text has to hold for a pattern to match in it: one of the literals
/// of its prefilter, as far as a [`ByteSet`] tells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Needs {
    /// Bytes every one of the literals has.
    all: ByteSet,
    /// The bytes they start with, of which one has to be there.
    any: ByteSet,
}

/// Nothing: every text meets it.
impl Default for Needs {
    fn default() -> Needs {
        Needs {
            all: ByteSet(0),
            any: ByteSet(!0),
        }
    }
}

impl Needs {
    fn of(literals: &[Vec<u8>]) -> Needs {
        let sets = literals.iter().map(|literal| ByteSet::of(literal).0);
        let firsts = literals.iter().filter_map(|literal| literal.first());
        Needs {
            all: ByteSet(sets.fold(!0, |all, set| all & set)),
            any: ByteSet(firsts.fold(0, |any, &b| any | 1 << b.min(0x7f))),
        }
    }

    fn one_of(any: ByteSet) -> Needs {
        Needs {
            all: ByteSet(0),
            any,
        }
    }

    #[inline]
    pub(crate) fn met_by(&self, held: ByteSet) -> bool {
        self.all.0 & !held.0 == 0 && self.any.0 & held.0 != 0
    }
}

/// What reading a pattern says of its matches without the engine.
#[derive(Debug)]
struct Known {
    prefilter: Option<Prefilter>,
    /// Where it has no prefilter, and the whole of it is as simple as this.
    plain: Option<Plain>,
    needs: Needs,
    /// `needs` is of every match but an empty one, as `Prefilter::not_empty` is.
    needs_not_empty: bool,
}

impl Known {
    fn of(pattern: &str) -> Option<Known> {
        let plain = Plain::of(pattern);
        if plain.is_some() {
            let needs = match plain {
                Some(Plain::One { set, .. }) => Needs::one_of(set),
                _ => Needs::default(),
            };
            return Some(Known {
                prefilter: None,
                plain,
                needs,
                needs_not_empty: false,
            });
        }
        let readings = Readings::of(pattern)?;
        if let Some(mut prefilter) = Prefilter::extract(&readings) {
            prefilter.exact = Exact::of(pattern)
                .filter(|_| prefilter.starts)
                .map(Box::new);
            return Some(Known {
                needs: prefilter.needs,
                needs_not_empty: prefilter.not_empty,
                prefilter: Some(prefilter),
                plain: None,
            });
        }
        let (set, needs_not_empty) = readings.first_bytes()?;
        Some(Known {
            prefilter: None,
            plain: None,
            needs: Needs::one_of(set),
            needs_not_empty,
        })
    }
}

/// A pattern the prefilter has no literal for and the engine nothing to add to:
/// the empty one, and one character of a class, or that as a lookahead —
/// `(?=\S)`, which half of Sublime Text's contexts end on.
#[derive(Clone, Copy, Debug)]
enum Plain {
    Empty,
    /// The class's ASCII characters are `set`'s; whether it holds a character
    /// past ASCII is the engine's to say, whose Unicode may be another version.
    One {
        set: ByteSet,
        zero_width: bool,
    },
}

/// Where a [`Plain`] pattern first matches.
enum Spot {
    At(usize, usize),
    Nowhere,
    /// Nowhere before here, where the engine has to look.
    From(usize),
}

impl Plain {
    fn of(pattern: &str) -> Option<Plain> {
        if pattern.is_empty() {
            return Some(Plain::Empty);
        }
        let (body, zero_width) = match lookahead_head(pattern) {
            Some(inside) if pattern.len() == inside.len() + "(?=)".len() => (inside, true),
            _ => (pattern, false),
        };
        // One item: a class whole, or an escape. Not a POSIX class, whose
        // punctuation the two read differently.
        let classlike = body.starts_with('[') || (body.starts_with('\\') && body.len() == 2);
        if !classlike || body.contains("[:") {
            return None;
        }
        let (hir, caseless) = parse(&spelled(body)?)?;
        let regex_syntax::hir::HirKind::Class(_) = hir.kind() else {
            return None;
        };
        let mut set = ByteSet(0);
        let empty = first_bytes_of(&hir, &mut set);
        (!caseless && !empty).then_some(Plain::One { set, zero_width })
    }

    /// Whether a search with `allow_empty` can be answered: one that rules
    /// empty matches out leaves the zero-width ones nothing.
    fn answers(self, allow_empty: bool) -> bool {
        let zero_width = !matches!(
            self,
            Plain::One {
                zero_width: false,
                ..
            }
        );
        allow_empty || !zero_width
    }

    fn find(self, text: &[u8], begin: usize) -> Spot {
        let Plain::One { set, zero_width } = self else {
            return Spot::At(begin, begin);
        };
        let past_ascii = |b: u8| b >= 0x7f;
        let found = text[begin..]
            .iter()
            .position(|&b| past_ascii(b) || set.0 >> b & 1 != 0);
        match found.map(|at| begin + at) {
            None => Spot::Nowhere,
            Some(at) if past_ascii(text[at]) => Spot::From(at),
            Some(at) => Spot::At(at, at + usize::from(!zero_width)),
        }
    }
}

/// The ways `regex-syntax` can read a pattern, each matching wherever the
/// pattern does; `None` where it cannot read it so, or an earlier one is the same.
struct Readings {
    /// The pattern as `spelled` has it, which says whether it holds `\G`.
    pattern: String,
    texts: [Option<String>; 5],
    parsed: [std::cell::OnceCell<Parsed>; 5],
}

/// A reading, with case kept, and whether it was ignored anywhere.
type Parsed = Option<(regex_syntax::hir::Hir, bool)>;

/// What of a match the readings are: of the whole of it, or of the text at its
/// start, which a match may be shorter than.
const WHOLE: [usize; 2] = [0, 4];
const AHEAD: [usize; 2] = [1, 3];

/// Every byte a match of `hir` can start with, added to `bytes`; whether it can
/// match empty, when what follows it starts the match.
fn first_bytes_of(hir: &regex_syntax::hir::Hir, bytes: &mut ByteSet) -> bool {
    use regex_syntax::hir::{Class, HirKind};
    let past_ascii = 1 << 0x7f;
    let range = |from: u32, to: u32| match from {
        0x80.. => past_ascii,
        _ => {
            let to = to.min(0x7f);
            let past = if to < 0x7f { 0 } else { past_ascii };
            (from..=to).fold(past, |set, b| set | 1u128 << b)
        }
    };
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => true,
        HirKind::Literal(literal) => {
            bytes.0 |= literal.0.first().map_or(0, |&b| 1 << b.min(0x7f));
            false
        }
        HirKind::Class(Class::Unicode(class)) => {
            for r in class.ranges() {
                bytes.0 |= range(r.start().into(), r.end().into());
            }
            false
        }
        HirKind::Class(Class::Bytes(class)) => {
            for r in class.ranges() {
                bytes.0 |= range(r.start().into(), r.end().into());
            }
            false
        }
        HirKind::Repetition(repetition) => {
            first_bytes_of(&repetition.sub, bytes) || repetition.min == 0
        }
        HirKind::Capture(capture) => first_bytes_of(&capture.sub, bytes),
        HirKind::Concat(parts) => parts.iter().all(|part| first_bytes_of(part, bytes)),
        HirKind::Alternation(parts) => parts
            .iter()
            .fold(false, |empty, part| first_bytes_of(part, bytes) | empty),
    }
}

/// What every match of a pattern has to begin with.
///
/// Built once per pattern, on first search, from the pattern string rather
/// than from the compiled regex — the engine is Oniguruma and does not offer
/// this, and `regex-syntax` is already here to pre-test patterns.
#[derive(Debug)]
struct Prefilter {
    literals: Literals,
    needs: Needs,
    /// Every match starts with one of the literals, so no match starts before
    /// the first of them; false for suffixes, and where `\G` ties a match to
    /// where the search began.
    starts: bool,
    /// The literals are in every match but an empty one, so they filter only
    /// a search that rules empty matches out.
    not_empty: bool,
    /// The whole pattern, where it is nothing but a literal: see [`Exact`].
    exact: Option<Box<Exact>>,
    /// The bytes every match is made of before the literal it holds, where the
    /// literal is not among them: see [`Prefilter::anchored`].
    run: Option<Box<[u64; 4]>>,
    /// The prefilter the pattern had before it was anchored, kept to say a line
    /// has no match: what every match ends with is often rarer than the
    /// literal in the middle, and a line without it never reaches the engine.
    veto: Option<Box<Prefilter>>,
}

/// A pattern that is one literal, or one of a set of ASCII characters, or
/// either as a lookahead: `\(`, `;`, `[:;,]`, `(?=\))`. Where the prefilter
/// finds one, that is the match, and the engine has nothing to add.
#[derive(Debug)]
struct Exact {
    what: Spelled,
    /// A lookahead, whose match is empty.
    zero_width: bool,
}

#[derive(Debug)]
enum Spelled {
    Literal(Box<[u8]>),
    /// One byte, out of a set of ASCII ones.
    Byte([u64; 4]),
}

impl Exact {
    /// Read conservatively: anything but plain characters, punctuation
    /// escaped, `\n` and `\t` is not exact.
    fn of(pattern: &str) -> Option<Exact> {
        let (body, zero_width) = match pattern.strip_prefix("(?=") {
            Some(rest) => (rest.strip_suffix(')')?, true),
            None => (pattern, false),
        };
        let mut chars = body.chars();
        let mut unescaped = || -> Option<Option<char>> {
            Some(match chars.next() {
                None => None,
                Some('\\') => Some(match chars.next()? {
                    'n' => '\n',
                    't' => '\t',
                    c if c.is_ascii_punctuation() => c,
                    _ => return None,
                }),
                Some('.' | '^' | '$' | '|' | '?' | '*' | '+' | '(' | ')' | '[' | ']' | '{') => {
                    return None
                }
                Some(c) => Some(c),
            })
        };
        let what = if let Some(set) = body.strip_prefix('[').and_then(|b| b.strip_suffix(']')) {
            if set.is_empty() || set.starts_with('^') {
                return None;
            }
            let mut bytes = [0u64; 4];
            let mut chars = set.chars();
            while let Some(c) = chars.next() {
                let c = match c {
                    '\\' => chars.next().filter(char::is_ascii_punctuation)?,
                    '-' | '[' | ']' | '&' => return None,
                    c if c.is_ascii() => c,
                    _ => return None,
                };
                bytes[usize::from(c as u8 >> 6)] |= 1 << (c as u8 & 63);
            }
            Spelled::Byte(bytes)
        } else {
            let mut literal = String::new();
            while let Some(c) = unescaped()? {
                literal.push(c);
            }
            if literal.is_empty() {
                return None;
            }
            Spelled::Literal(literal.into_bytes().into_boxed_slice())
        };
        Some(Exact { what, zero_width })
    }

    /// How long the match at `at` is, if there is one there.
    fn at(&self, text: &[u8], at: usize) -> Option<usize> {
        let rest = text.get(at..)?;
        let len = match &self.what {
            Spelled::Literal(literal) => rest.starts_with(literal).then_some(literal.len())?,
            Spelled::Byte(set) => {
                let b = *rest.first()?;
                (set[usize::from(b >> 6)] >> (b & 63) & 1 != 0).then_some(1)?
            }
        };
        Some(if self.zero_width { 0 } else { len })
    }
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
    Packed(Box<Packed>),
}

/// A packed searcher, and the bytes its literals start with.
#[derive(Debug)]
struct Packed {
    searcher: aho_corasick::packed::Searcher,
    first: [u64; 4],
}

impl Packed {
    fn new(searcher: aho_corasick::packed::Searcher, literals: &[Vec<u8>]) -> Packed {
        let mut first = [0; 4];
        for &b in literals.iter().filter_map(|literal| literal.first()) {
            first[usize::from(b >> 6)] |= 1 << (b & 63);
        }
        Packed { searcher, first }
    }

    /// A haystack too short for SIMD is searched by Rabin-Karp, which pays for
    /// a hash at every byte: a line's tail with none of the first bytes is not.
    fn find(&self, haystack: &[u8]) -> Option<usize> {
        if haystack.len() >= self.searcher.minimum_len() {
            return self.searcher.find(haystack).map(|m| m.start());
        }
        let at = haystack
            .iter()
            .position(|&b| self.first[usize::from(b >> 6)] >> (b & 63) & 1 != 0)?;
        self.searcher.find(&haystack[at..]).map(|m| at + m.start())
    }
}

impl Prefilter {
    /// Where the first of the literals is in `haystack`.
    fn find(&self, haystack: &[u8]) -> Option<usize> {
        match &self.literals {
            Literals::One(finder) => finder.find(haystack),
            Literals::Any(set) => set.find(haystack).map(|m| m.start()),
            Literals::Packed(set) => set.find(haystack),
        }
    }

    /// Where in this text a match could first start, or `None` when no match
    /// is possible there at all.
    ///
    /// Conservative in one direction only: an offset earlier than the truth
    /// only costs the engine positions it rules out itself, and `None` has to
    /// be right.
    fn first(&self, haystack: &[u8]) -> Option<usize> {
        let at = self.find(haystack)?;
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
    fn extract(readings: &Readings) -> Option<Prefilter> {
        use regex_syntax::hir::literal::{ExtractKind, Extractor, Seq};
        use std::cell::OnceCell;

        // Oniguruma's `\G` matches where the search began, so moving the start moves it.
        let movable = !readings.pattern.contains("\\G");
        // Each reading's literals are extracted at most once: the pass for
        // not-empty searches differs only in what `literals_of` keeps.
        let prefixes: [OnceCell<Option<(Seq, bool)>>; 5] = Default::default();
        let suffixes: [OnceCell<Option<(Seq, bool)>>; 5] = Default::default();
        let literals = |i: usize, end: End| {
            let (cells, kind) = match end {
                End::Start => (&prefixes, ExtractKind::Prefix),
                End::Finish => (&suffixes, ExtractKind::Suffix),
            };
            cells[i]
                .get_or_init(|| {
                    let (hir, caseless) = readings.parsed(i)?;
                    Some((Extractor::new().kind(kind).extract(hir), *caseless))
                })
                .as_ref()
        };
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
                            let (seq, caseless) = literals(i, end)?;
                            worth(seq, not_empty)
                                .then(|| Self::literals_of(seq, end, *caseless, not_empty))
                                .flatten()
                        })
                        .as_deref()?;
                    Some(Prefilter {
                        literals: Self::searcher(literals, automaton)?,
                        needs: Needs::of(literals),
                        starts: movable && matches!(end, End::Start),
                        not_empty,
                        exact: None,
                        run: None,
                        veto: None,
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
        // filtered on its names. Only on a reading of the whole pattern: an
        // empty match of its start may be the start of a longer one.
        let found = found(&[0, 1, 2, 3, 4], false).or_else(|| found(&WHOLE, true));
        if found.as_ref().is_some_and(|prefilter| prefilter.starts) || !movable {
            return found;
        }
        // A literal in the middle bounds where a match starts better than one
        // at its end, which says only whether there is a match on the line.
        let anchored = (0..readings.texts.len()).find_map(|i| {
            let (hir, caseless) = readings.parsed(i)?;
            let (literal, run) = Self::anchored(hir).filter(|_| !caseless)?;
            let literal = [literal];
            Some((Self::searcher(&literal, false)?, Needs::of(&literal), run))
        });
        let Some((literals, needs, run)) = anchored else {
            return found;
        };
        Some(Prefilter {
            literals,
            needs,
            starts: false,
            not_empty: false,
            exact: None,
            run: Some(Box::new(run)),
            veto: found.map(Box::new),
        })
    }

    /// A literal every match of `hir` holds, and every byte the match can hold
    /// before it — where the literal's first byte is not one of them.
    ///
    /// Then a match holding the first place the literal is after the search
    /// begins starts in the run of those bytes that ends there, and one holding
    /// a later place starts past it: the run to it would cross the literal's
    /// first byte. So the engine is asked only from the start of each run, as
    /// far as its literal, where it used to try every position on the way to
    /// one — a lookahead like `(?=\w+\s*=\s*function)` on a line of minified
    /// code was most of the time it took to read it.
    fn anchored(hir: &regex_syntax::hir::Hir) -> Option<(Vec<u8>, [u64; 4])> {
        use regex_syntax::hir::HirKind;
        let mut hir = hir;
        while let HirKind::Capture(capture) = hir.kind() {
            hir = &capture.sub;
        }
        let HirKind::Concat(parts) = hir.kind() else {
            return None;
        };
        let mut run = [0u64; 4];
        for part in parts {
            let mut literal = part;
            while let HirKind::Capture(capture) = literal.kind() {
                literal = &capture.sub;
            }
            if let HirKind::Literal(literal) = literal.kind() {
                let first = *literal.0.first()?;
                if run[usize::from(first >> 6)] >> (first & 63) & 1 == 0 {
                    return Some((literal.0.to_vec(), run));
                }
            }
            bytes_of(part, &mut run);
        }
        None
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
                .map(|set| Literals::Packed(Box::new(Packed::new(set, literals))));
        }
        // Leftmost, since the standard kind reports the match that ends first.
        let set = aho_corasick::AhoCorasick::builder()
            .match_kind(aho_corasick::MatchKind::LeftmostFirst)
            .build(literals)
            .ok()?;
        Some(Literals::Any(Box::new(set)))
    }
}

impl Readings {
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
    // the engine it skipped under the `debug_assert` in `find`.
    //
    // Failing that, the part in front of the first lookaround: `HX` with
    // `X` a lookaround matches only where `H` does.
    //
    // And last, a reading `regex-syntax` can parse that matches wherever
    // the pattern does, and more: see `widened`.
    //
    // What every match ends with is in the rest of the line as surely as
    // what it starts with, and is the answer for `\s*::` or `\w+\s*<`.
    fn of(pattern: &str) -> Option<Readings> {
        let pattern = spelled(pattern)?;
        let read = pattern.as_str();
        let mut texts = [
            // `regex-syntax` reads no lookaround, and would only say so at the end.
            Some(read)
                .filter(|read| !has_lookaround(read))
                .map(str::to_owned),
            lookahead_head(read).map(str::to_owned),
            lookaround_free_head(read).map(str::to_owned),
            lookahead_head(read)
                .and_then(lookaround_free_head)
                .map(str::to_owned),
            widened(read),
        ];
        // A reading the same as an earlier one can only say what that one said.
        for i in 1..texts.len() {
            if texts[..i].contains(&texts[i]) {
                texts[i] = None;
            }
        }
        Some(Readings {
            pattern,
            texts,
            parsed: Default::default(),
        })
    }

    fn parsed(&self, i: usize) -> Option<&(regex_syntax::hir::Hir, bool)> {
        self.parsed[i]
            .get_or_init(|| parse(self.texts[i].as_deref()?))
            .as_ref()
    }

    /// The bytes of which every match starts with one, or, when the answer
    /// comes with `true`, every match that is not empty.
    fn first_bytes(&self) -> Option<(ByteSet, bool)> {
        let of = |i: usize| {
            let (hir, caseless) = self.parsed(i)?;
            let mut set = ByteSet(0);
            let empty = first_bytes_of(hir, &mut set);
            if *caseless {
                // Both cases, and whatever past ASCII folds to them. What
                // folds from past ASCII to a letter is not worked out.
                let past_ascii = 1 << 0x7f;
                if set.0 & past_ascii != 0 {
                    return None;
                }
                let letters = |first: u8| (0x3ff_ffffu128) << first;
                let (upper, lower) = (set.0 & letters(b'A'), set.0 & letters(b'a'));
                set.0 |= upper << 32 | lower >> 32 | past_ascii;
            }
            Some((set, empty))
        };
        let nonempty = |i: usize| of(i).filter(|(_, empty)| !empty);
        nonempty(0)
            .or_else(|| AHEAD.into_iter().find_map(nonempty))
            .or_else(|| nonempty(2))
            .or_else(|| WHOLE.into_iter().find_map(of))
    }
}

/// `pattern` as `regex-syntax` reads it, with case kept, and whether it was
/// ignored anywhere: a word in `(?i)` is then one literal, not one per
/// spelling (see `cased`).
fn parse(pattern: &str) -> Parsed {
    let mut ast = regex_syntax::ast::parse::Parser::new()
        .parse(pattern)
        .ok()?;
    let caseless = case_kept(&mut ast);
    let hir = regex_syntax::hir::translate::TranslatorBuilder::new()
        // To Oniguruma `m` is of `.`, which then matches a newline too.
        .dot_matches_new_line(may_set_m(pattern))
        .build()
        .translate(pattern, &ast)
        .ok()?;
    Some((hir, caseless))
}

/// Whether a group of `pattern` may turn the flag `m` on.
fn may_set_m(pattern: &str) -> bool {
    pattern.match_indices("(?").any(|(at, open)| {
        pattern[at + open.len()..]
            .bytes()
            .take_while(u8::is_ascii_alphabetic)
            .any(|flag| flag == b'm')
    })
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

/// Add to `bytes` every byte a match of `hir` can hold: every byte from 0x80
/// on for a class with a character past ASCII, since which of them a
/// character's encoding uses is not worth working out.
fn bytes_of(hir: &regex_syntax::hir::Hir, bytes: &mut [u64; 4]) {
    use regex_syntax::hir::{Class, HirKind};
    let mut add = |from: u8, to: u8| {
        // A class is hundreds of ranges past ASCII, and each one is all of them.
        if from >= 0x80 {
            bytes[2] = !0;
            bytes[3] = !0;
            return;
        }
        for b in from..=to {
            bytes[usize::from(b >> 6)] |= 1 << (b & 63);
        }
    };
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => {}
        HirKind::Literal(literal) => literal.0.iter().for_each(|&b| add(b, b)),
        HirKind::Class(Class::Unicode(class)) => {
            for range in class.ranges() {
                let (start, end) = (u32::from(range.start()), u32::from(range.end()));
                if start < 0x80 {
                    add(start as u8, end.min(0x7f) as u8);
                }
                if end >= 0x80 {
                    add(0x80, 0xff);
                }
            }
        }
        HirKind::Class(Class::Bytes(class)) => class
            .ranges()
            .iter()
            .for_each(|range| add(range.start(), range.end())),
        HirKind::Repetition(repetition) => bytes_of(&repetition.sub, bytes),
        HirKind::Capture(capture) => bytes_of(&capture.sub, bytes),
        HirKind::Concat(parts) | HirKind::Alternation(parts) => {
            parts.iter().for_each(|part| bytes_of(part, bytes))
        }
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
///
/// `[:space:]` is spelled `\s`, which holds what is past ASCII, as Oniguruma's
/// does and `regex-syntax`'s does not.
///
/// `None` for a class holding another of those, or `--` or `~~`, which
/// `regex-syntax` reads as set operators where Oniguruma's `[+--]` is the range
/// from `+` to `-`.
fn spelled(pattern: &str) -> Option<String> {
    const SPACE: &str = "[:space:]";
    let spaced;
    let pattern = match pattern.contains(SPACE) {
        true => {
            spaced = pattern.replace(SPACE, "\\s");
            &spaced
        }
        false => pattern,
    };
    let mut out = String::with_capacity(pattern.len());
    let mut class = 0usize;
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' => {
                match chars.next() {
                    Some(bracket @ ('<' | '>')) => out.push(bracket),
                    // A range from it, which `regex-syntax` reads as an operator.
                    Some('-') if class > 0 && chars.peek() == Some(&'-') => return None,
                    escaped => {
                        out.push(c);
                        out.extend(escaped);
                    }
                }
                continue;
            }
            '[' if class > 0 && chars.peek() == Some(&':') => return None,
            '[' => {
                class += 1;
                out.push(c);
                // A `]` first in a class, after any `^`, is a member.
                if chars.peek() == Some(&'^') {
                    out.extend(chars.next());
                }
                if chars.peek() == Some(&']') {
                    out.extend(chars.next());
                    // A range from it, where `regex-syntax` reads two members.
                    if chars.peek() == Some(&'-') {
                        return None;
                    }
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
            '-' | '~' if class > 0 && chars.peek() == Some(&c) => return None,
            c if class > 0 && (c.is_whitespace() || c == '#') => {
                out.push_str(&format!("\\x{{{:x}}}", c as u32));
                continue;
            }
            _ => {}
        }
        out.push(c);
    }
    Some(out)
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
                known: OnceLock::new(),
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
        let known = OnceLock::new();
        let _ = known.set(None);
        Self {
            inner: Arc::new(Compiled {
                regex_str: regex_str.into(),
                as_written: None,
                regex: OnceLock::new(),
                regex_not_empty: OnceLock::new(),
                known,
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

    /// Check if the regex matches the given text at its start, as Sublime Text
    /// asks an indentation pattern of a line: Go's `\s*\)` is about one that
    /// starts with the `)`.
    ///
    /// Panics if the engine cannot compile the pattern: [`try_compile`](Self::try_compile) says.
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
    /// A search the engine gives up on, at its backtracking limit, answers
    /// `false`; the parser names it in [`ParseLineOutput::warnings`].
    ///
    /// Panics if the engine cannot compile the pattern: [`try_compile`] says.
    ///
    /// [`Region`]: struct.Region.html
    /// [`try_compile`]: Self::try_compile
    /// [`ParseLineOutput::warnings`]: crate::parsing::ParseLineOutput::warnings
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
            .unwrap_or(false)
    }

    /// [`search`](Self::search), for the parser: a pattern the engine cannot
    /// compile — one a dump carried from a build with the other engine, or a
    /// definition made in code — is an error of the line, not a panic (#564),
    /// and a search the engine gave up on is [`GaveUp`] rather than `false`.
    #[cfg(feature = "parsing")]
    pub(crate) fn try_search(
        &self,
        text: &str,
        begin: usize,
        end: usize,
        region: Option<&mut Region>,
        allow_empty: bool,
    ) -> Result<Result<bool, GaveUp>, Box<crate::parsing::ParsingError>> {
        self.find(text, begin, end, region, allow_empty)
            .ok_or_else(|| {
                Box::new(crate::parsing::ParsingError::RegexCompile {
                    pattern: self.inner.regex_str.to_string(),
                    error: self.why().to_string(),
                })
            })
    }

    /// What a text has to hold for a search with `allow_empty` to match.
    #[cfg(feature = "parsing")]
    pub(crate) fn needs(&self, allow_empty: bool) -> Needs {
        self.known()
            .filter(|known| !(known.needs_not_empty && allow_empty))
            .map_or_else(Needs::default, |known| known.needs)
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
    ) -> Option<Result<bool, GaveUp>> {
        // The prefilter, in front of whichever engine is
        // about to be asked. It is a necessary condition on the *pattern*, so
        // it holds for the not-empty variant too — that one is this pattern
        // with zero-width matches ruled out, which can only ever match less.
        let mut from = begin;
        let known = self.known();
        if let Some(plain) = known
            .and_then(|known| known.plain)
            // The engine knows what else a range before the end means.
            .filter(|plain| end == text.len() && begin <= end && plain.answers(allow_empty))
        {
            match plain.find(text.as_bytes(), begin) {
                Spot::At(start, stop) => {
                    return self.answered(text, (begin, end), region, (start, stop), allow_empty)
                }
                Spot::Nowhere => return self.nowhere(text, (begin, end), allow_empty),
                Spot::From(at) => from = at,
            }
        }
        let prefilter = known
            .and_then(|known| known.prefilter.as_ref())
            .filter(|prefilter| !(prefilter.not_empty && allow_empty));
        if let Some((prefilter, run)) =
            prefilter.and_then(|prefilter| Some((prefilter, prefilter.run.as_deref()?)))
        {
            return self.anchored(text, (begin, end), region, allow_empty, prefilter, run);
        }
        if let Some(prefilter) = prefilter {
            // To the end of the text and not of the range: a match starting
            // inside the range may end, and hold its suffix, beyond it.
            let skip = begin.min(text.len());
            match prefilter.first(&text.as_bytes()[skip..]) {
                // Past the range, Oniguruma would read the start as a backward search.
                // Nor is one starting where a range before the text's end does.
                Some(at)
                    if skip + at < end
                        || skip + at == end && (end == text.len() || begin == end) =>
                {
                    from = skip + at;
                    // The first place the literal is, is where the match is.
                    let exact = prefilter.exact.as_ref().and_then(|exact| {
                        exact
                            .at(text.as_bytes(), from)
                            .filter(|&len| allow_empty || len > 0)
                    });
                    if let Some(len) = exact {
                        let found = (from, from + len);
                        return self.answered(text, (begin, end), region, found, allow_empty);
                    }
                }
                _ => {
                    return self.nowhere(text, (begin, end), allow_empty);
                }
            }
        }
        let Some(regex) = self.engine_for(allow_empty)? else {
            return Some(Ok(false));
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
                a == b && (a != Ok(true) || positions(&whole) == positions(&skipped)),
                "prefilter moved the start past a match: {:?}",
                self.inner.regex_str
            );
        }
        Some(regex.search(text, from, end, region.map(|r| &mut r.region)))
    }

    /// No match, told without the engine.
    fn nowhere(
        &self,
        text: &str,
        (begin, end): (usize, usize),
        allow_empty: bool,
    ) -> Option<Result<bool, GaveUp>> {
        // The whole safety argument for the prefilter, checked rather than
        // argued, on every debug build and every test run: what it turned away
        // must be what the engine would have turned away. `regex-syntax` and
        // Oniguruma are two readings of one pattern string, and this is where
        // they would disagree.
        debug_assert!(
            self.engine_for(allow_empty)
                .flatten()
                .is_none_or(|regex| regex.search(text, begin, end, None) != Ok(true)),
            "prefilter rejected a line the engine matches: {:?}",
            self.inner.regex_str
        );
        Some(Ok(false))
    }

    /// The engine a search with `allow_empty` runs: `None` where the pattern
    /// does not compile, and `Some(None)` where it can only match empty and
    /// the search rules that out.
    fn engine_for(&self, allow_empty: bool) -> Option<Option<&regex_impl::Regex>> {
        if allow_empty {
            return self.engine().map(Some);
        }
        match self.regex_not_empty() {
            Some(regex) => Some(Some(regex)),
            None => self.engine().map(|_| None),
        }
    }

    /// The search of a pattern with a [`Prefilter::run`]: at each place its
    /// literal is, from the start of the run before it to there, and nowhere
    /// else. See [`Prefilter::anchored`].
    fn anchored(
        &self,
        text: &str,
        (begin, end): (usize, usize),
        mut region: Option<&mut Region>,
        allow_empty: bool,
        prefilter: &Prefilter,
        run: &[u64; 4],
    ) -> Option<Result<bool, GaveUp>> {
        let bytes = text.as_bytes();
        let mut from = begin.min(bytes.len());
        // To the end of the text, as the prefilter it was reads it.
        let vetoed = prefilter
            .veto
            .as_deref()
            .filter(|veto| !(veto.not_empty && allow_empty))
            .is_some_and(|veto| veto.first(&bytes[from..]).is_none());
        let mut engine = None;
        // A position the engine gave up on is passed over, and a match later
        // on the line still answers; only a line with none is the give-up.
        let mut gave_up = false;
        let found = match vetoed {
            true => Ok(false),
            false => loop {
                let Some(at) = prefilter.find(&bytes[from..]).map(|at| from + at) else {
                    break Ok(false);
                };
                let mut start = at;
                while start > from
                    && run[usize::from(bytes[start - 1] >> 6)] >> (bytes[start - 1] & 63) & 1 != 0
                {
                    start -= 1;
                }
                // Past the range, Oniguruma would read the start as a backward search.
                if start > end {
                    break Ok(false);
                }
                // Compiled only now: a line the literal is not on never needs it.
                let regex = match engine {
                    Some(regex) => regex,
                    None => *engine.insert(self.engine_for(allow_empty)?),
                };
                let Some(regex) = regex else {
                    break Ok(false);
                };
                // A match at one position reads the text to its end, as a search
                // does only when its range does: the range bounds where a match ends.
                let tried = match end == bytes.len() {
                    true => (start..=at)
                        .filter(|&at| text.is_char_boundary(at))
                        .map(|at| {
                            regex
                                .match_at(text, at, region.as_deref_mut().map(|r| &mut r.region))
                                .unwrap_or_else(|GaveUp| {
                                    gave_up = true;
                                    Some(false)
                                })
                        })
                        .find(|matched| *matched != Some(false)),
                    false => Some(None),
                };
                match tried {
                    Some(Some(matched)) => break Ok(matched),
                    // The engine has no match at one position: a search from the
                    // run finds the same first match, and looks past it for one.
                    Some(None) => {
                        break regex.search(
                            text,
                            start,
                            end,
                            region.as_deref_mut().map(|r| &mut r.region),
                        )
                    }
                    // The literal's first byte is ASCII, so the next one is a character's start.
                    None => from = at + 1,
                }
            },
        };
        let found = match found {
            Ok(false) if gave_up => Err(GaveUp),
            found => found,
        };
        // The argument above, checked rather than argued, as for the prefilter.
        #[cfg(debug_assertions)]
        {
            let mut whole = regex_impl::new_region();
            let matched = self
                .engine_for(allow_empty)
                .flatten()
                .map_or(Ok(false), |regex| {
                    regex.search(text, begin, end, Some(&mut whole))
                });
            let positions =
                |region: &regex_impl::Region| (0..100).map(|i| region.pos(i)).collect::<Vec<_>>();
            // A search stops at the first position it gives up on, where this
            // passes over it: the two only have to agree where the engine answered.
            debug_assert!(
                matched.is_err()
                    || matched == found
                        && (found != Ok(true)
                            || region.as_ref().is_none_or(
                                |region| positions(&whole) == positions(&region.region)
                            )),
                "an anchored search disagrees with the engine: {:?}",
                self.inner.regex_str
            );
        }
        Some(found)
    }

    /// The match an [`Exact`] or [`Plain`] pattern has, written into
    /// `region` as the engine would have.
    fn answered(
        &self,
        text: &str,
        (begin, end): (usize, usize),
        region: Option<&mut Region>,
        found: (usize, usize),
        allow_empty: bool,
    ) -> Option<Result<bool, GaveUp>> {
        #[cfg(debug_assertions)]
        {
            let mut engine = regex_impl::new_region();
            let regex = match allow_empty {
                true => self.engine(),
                false => self.regex_not_empty(),
            };
            debug_assert!(
                regex.is_some_and(|regex| regex.search(text, begin, end, Some(&mut engine))
                    == Ok(true)
                    && engine.pos(0) == Some(found)
                    && engine.pos(1).is_none()),
                "an exact pattern's answer disagrees with the engine: {:?}",
                self.inner.regex_str
            );
        }
        let _ = (text, begin, end, allow_empty);
        if let Some(region) = region {
            region.region.set_whole(found);
        }
        Some(Ok(true))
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

    fn known(&self) -> Option<&Known> {
        self.inner
            .known
            .get_or_init(|| Known::of(&self.inner.regex_str).map(Box::new))
            .as_deref()
    }

    fn prefilter(&self) -> Option<&Prefilter> {
        self.known()?.prefilter.as_ref()
    }

    /// Compile now what a search with `allow_empty` compiles on its first
    /// use — the prefilter and the engine's program — so that first search
    /// does not pay for it. A pattern that does not compile stays as it was,
    /// for the search to report.
    pub fn compile_for(&self, allow_empty: bool) {
        self.known();
        if allow_empty || self.regex_not_empty().is_none() {
            self.engine();
        }
    }

    /// Whether either of the engine's programs has been compiled.
    #[cfg(all(test, feature = "yaml-load"))]
    pub(crate) fn is_compiled(&self) -> bool {
        self.inner.regex.get().is_some() || self.inner.regex_not_empty.get().is_some()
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

// With more than one engine on, Oniguruma is the one searched with, then
// Ferroni, and the others are built for nothing: the `regex_impl`s below say so.
#[cfg(all(
    feature = "regex-fancy",
    any(feature = "regex-onig", feature = "regex-ferroni")
))]
use fancy_regex as _;
#[cfg(all(feature = "regex-ferroni", feature = "regex-onig"))]
use ferroni as _;

#[cfg(feature = "regex-onig")]
mod regex_impl {
    use super::GaveUp;
    use onig::{MatchParam, RegexOptions, SearchOptions, Syntax};
    use std::error::Error;

    /// Oniguruma's match positions. `onig::Region` is neither `Send` nor
    /// `Sync` only because it holds raw pointers, which kept a `ParseState`
    /// on the thread that made it (#297).
    ///
    /// `whole` is a match told without the engine, which Oniguruma's own
    /// region cannot be made to hold: the only group, until the next search.
    #[derive(Clone, Debug)]
    pub struct Region {
        groups: onig::Region,
        whole: Option<(usize, usize)>,
    }

    impl PartialEq for Region {
        fn eq(&self, other: &Self) -> bool {
            match (self.whole, other.whole) {
                (None, None) => self.groups == other.groups,
                (Some(a), Some(b)) => a == b,
                (Some(whole), None) | (None, Some(whole)) => {
                    let groups = match self.whole {
                        Some(_) => &other.groups,
                        None => &self.groups,
                    };
                    groups.len() == 1 && groups.pos(0) == Some(whole)
                }
            }
        }
    }

    impl Eq for Region {}

    // SAFETY: the pointers are to the region's own arrays and capture tree,
    // which it allocates, owns outright and frees in `Drop`; Oniguruma keeps
    // no reference to them and nothing thread-local about them, and `&self`
    // only reads them. So it moves and is shared like any owned buffer.
    unsafe impl Send for Region {}
    // SAFETY: as for `Send`; there is no interior mutability behind `&self`.
    unsafe impl Sync for Region {}

    impl Region {
        pub fn set_whole(&mut self, whole: (usize, usize)) {
            self.whole = Some(whole);
        }

        pub fn pos(&self, index: usize) -> Option<(usize, usize)> {
            match self.whole {
                Some(whole) => (index == 0).then_some(whole),
                None => self.groups.pos(index),
            }
        }

        /// The groups for a search to write into.
        fn written(&mut self) -> &mut onig::Region {
            self.whole = None;
            &mut self.groups
        }
    }

    #[derive(Debug)]
    pub struct Regex {
        regex: onig::Regex,
    }

    /// `(?i)ss` matches `ß`: see `unfolded`.
    pub const FOLDS_TO_SEVERAL: bool = true;

    pub fn new_region() -> Region {
        Region {
            groups: onig::Region::with_capacity(8),
            whole: None,
        }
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
        ) -> Result<bool, GaveUp> {
            // A search can only fail at a limit, as on catastrophic backtracking.
            self.regex
                .search_with_param(
                    text,
                    begin,
                    end,
                    SearchOptions::SEARCH_OPTION_NONE,
                    region.map(Region::written),
                    MatchParam::default(),
                )
                .map(|found| found.is_some())
                .map_err(|_| GaveUp)
        }

        /// Whether a match starts at `at`, the one a search would find there.
        pub fn match_at(
            &self,
            text: &str,
            at: usize,
            region: Option<&mut Region>,
        ) -> Result<Option<bool>, GaveUp> {
            self.regex
                .match_with_param(
                    text,
                    at,
                    SearchOptions::SEARCH_OPTION_NONE,
                    region.map(Region::written),
                    MatchParam::default(),
                )
                .map(|found| Some(found.is_some()))
                .map_err(|_| GaveUp)
        }
    }
}

// Oniguruma ported to Rust: the C library's own entry points, so a search
// reads its subject and its range exactly as `regex-onig`'s does.
#[cfg(all(feature = "regex-ferroni", not(feature = "regex-onig")))]
mod regex_impl {
    use super::GaveUp;
    use ferroni::encodings::utf8::ONIG_ENCODING_UTF8;
    use ferroni::oniguruma::{
        OnigOptionType, OnigRegion, RegexType, ONIG_MISMATCH, ONIG_OPTION_CAPTURE_GROUP,
        ONIG_OPTION_FIND_NOT_EMPTY, ONIG_OPTION_NONE,
    };
    use ferroni::regcomp::onig_new;
    use ferroni::regexec::{onig_match, onig_search};
    use ferroni::regsyntax::OnigSyntaxOniguruma;
    use std::error::Error;
    use std::fmt;

    /// Boxed: a compiled program is about half a kilobyte inline, and every
    /// pattern holds two slots for one, of which a search compiles at most one.
    pub struct Regex {
        regex: Box<RegexType>,
    }

    impl fmt::Debug for Regex {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("Regex").finish_non_exhaustive()
        }
    }

    #[derive(Clone)]
    pub struct Region {
        region: OnigRegion,
    }

    /// `(?i)ss` matches `ß`, as in Oniguruma: see `unfolded`.
    pub const FOLDS_TO_SEVERAL: bool = true;

    pub fn new_region() -> Region {
        Region {
            region: OnigRegion::new(),
        }
    }

    impl Regex {
        // `onig::Syntax::default()` is C's `OnigDefaultSyntax`, Oniguruma's own
        // syntax, whatever its doc comment says: Ruby's has no variable-length look-behind.
        fn compile(
            regex_str: &str,
            options: OnigOptionType,
        ) -> Result<Regex, Box<dyn Error + Send + Sync + 'static>> {
            match onig_new(
                regex_str.as_bytes(),
                options,
                &ONIG_ENCODING_UTF8,
                &OnigSyntaxOniguruma,
            ) {
                Ok(regex) => Ok(Regex {
                    regex: Box::new(regex),
                }),
                Err(error) => Err(Box::new(error)),
            }
        }

        pub fn new(regex_str: &str) -> Result<Regex, Box<dyn Error + Send + Sync + 'static>> {
            Self::compile(regex_str, ONIG_OPTION_CAPTURE_GROUP)
        }

        pub fn new_find_not_empty(
            regex_str: &str,
        ) -> Result<Regex, Box<dyn Error + Send + Sync + 'static>> {
            Self::compile(
                regex_str,
                ONIG_OPTION_CAPTURE_GROUP | ONIG_OPTION_FIND_NOT_EMPTY,
            )
        }

        /// A search the engine gave up on answers no match, as `regex-onig`'s does.
        pub fn is_match(&self, text: &str) -> bool {
            self.match_at(text, 0, None) == Ok(Some(true))
        }

        pub fn search(
            &self,
            text: &str,
            begin: usize,
            end: usize,
            region: Option<&mut Region>,
        ) -> Result<bool, GaveUp> {
            let found = match region {
                None => {
                    let (found, _) = onig_search(
                        &self.regex,
                        text.as_bytes(),
                        text.len(),
                        begin,
                        end,
                        None,
                        ONIG_OPTION_NONE,
                    );
                    found
                }
                Some(region) => {
                    let lent = std::mem::replace(&mut region.region, OnigRegion::new());
                    let (found, back) = onig_search(
                        &self.regex,
                        text.as_bytes(),
                        text.len(),
                        begin,
                        end,
                        Some(lent),
                        ONIG_OPTION_NONE,
                    );
                    if let Some(back) = back {
                        region.region = back;
                    }
                    found
                }
            };
            answer(found)
        }

        /// Whether a match starts at `at`, the one a search would find there.
        pub fn match_at(
            &self,
            text: &str,
            at: usize,
            region: Option<&mut Region>,
        ) -> Result<Option<bool>, GaveUp> {
            let bytes = text.as_bytes();
            let found = match region {
                None => onig_match(&self.regex, bytes, bytes.len(), at, None, ONIG_OPTION_NONE).0,
                Some(region) => {
                    let lent = std::mem::replace(&mut region.region, OnigRegion::new());
                    let (found, back) = onig_match(
                        &self.regex,
                        bytes,
                        bytes.len(),
                        at,
                        Some(lent),
                        ONIG_OPTION_NONE,
                    );
                    if let Some(back) = back {
                        region.region = back;
                    }
                    found
                }
            };
            answer(found).map(Some)
        }
    }

    /// What the engine returned: a position, no match, or an error, which at
    /// search time is only ever a limit it stopped at.
    fn answer(found: i32) -> Result<bool, GaveUp> {
        match found {
            ONIG_MISMATCH => Ok(false),
            found if found >= 0 => Ok(true),
            _ => Err(GaveUp),
        }
    }

    impl Region {
        /// One group, the whole match, as a search of a pattern without groups leaves it.
        pub fn set_whole(&mut self, (start, end): (usize, usize)) {
            self.region.resize(1);
            self.region.beg[0] = start as i32;
            self.region.end[0] = end as i32;
        }

        pub fn pos(&self, i: usize) -> Option<(usize, usize)> {
            if i >= self.region.num_regs as usize {
                return None;
            }
            let (beg, end) = (self.region.beg[i], self.region.end[i]);
            if beg < 0 {
                return None;
            }
            Some((beg as usize, end as usize))
        }

        fn used(&self) -> (&[i32], &[i32]) {
            let n = self.region.num_regs.max(0) as usize;
            (&self.region.beg[..n], &self.region.end[..n])
        }
    }

    impl PartialEq for Region {
        fn eq(&self, other: &Self) -> bool {
            self.used() == other.used()
        }
    }

    impl Eq for Region {}

    impl fmt::Debug for Region {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            let n = self.region.num_regs.max(0) as usize;
            f.debug_list().entries((0..n).map(|i| self.pos(i))).finish()
        }
    }
}

// Oniguruma wins over both when more than one engine is requested, then Ferroni.
#[cfg(all(
    feature = "regex-fancy",
    not(feature = "regex-onig"),
    not(feature = "regex-ferroni")
))]
mod regex_impl {
    use super::GaveUp;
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
            // The leftmost match is at the start if any is. An error is no match.
            matches!(self.regex.find(text), Ok(Some(found)) if found.start() == 0)
        }

        pub fn search(
            &self,
            text: &str,
            begin: usize,
            end: usize,
            region: Option<&mut Region>,
        ) -> Result<bool, GaveUp> {
            // A search can only fail at a limit, as on catastrophic backtracking.
            match self.regex.captures_from_pos(&text[..end], begin) {
                Ok(Some(captures)) => {
                    if let Some(region) = region {
                        region.init_from_captures(&captures);
                    }
                    Ok(true)
                }
                Ok(None) => Ok(false),
                Err(_) => Err(GaveUp),
            }
        }

        /// fancy-regex matches at one position only by searching from it, so
        /// it does not say; the caller searches instead.
        pub fn match_at(
            &self,
            _: &str,
            _: usize,
            _: Option<&mut Region>,
        ) -> Result<Option<bool>, GaveUp> {
            Ok(None)
        }
    }

    impl Region {
        pub fn set_whole(&mut self, whole: (usize, usize)) {
            self.positions.clear();
            self.positions.push(Some(whole));
        }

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

    /// What is read as exact is answered without the engine, so it has to be
    /// exactly what the engine would say; the debug build checks every answer.
    #[test]
    fn an_exact_pattern_is_answered_as_the_engine_would() {
        for exact in [r"\(", ";", "[:;,]", r"(?=\))", r"\.\.\.", "=>", r"\n", "ü"] {
            assert!(Exact::of(exact).is_some(), "{exact} is exact");
        }
        for not in [
            r"\w", "a|b", "(a)", "[a-z]", "[^a]", "a+", r"\b", "(?i)a", "(?=a", "", "[]", "a{2}",
        ] {
            assert!(Exact::of(not).is_none(), "{not} is not exact");
        }
        let text = "fn f(a, b); // ü\n";
        for pattern in [r"\(", ";", "[:;,]", r"(?=\))", r"\n", "ü", "//"] {
            let regex = Regex::new(pattern.to_owned());
            for begin in 0..text.len() {
                if !text.is_char_boundary(begin) {
                    continue;
                }
                let mut ours = Region::new();
                let matched = regex.search(text, begin, text.len(), Some(&mut ours), true);
                let mut engine = regex_impl::new_region();
                let expected =
                    regex
                        .engine()
                        .unwrap()
                        .search(text, begin, text.len(), Some(&mut engine));
                assert_eq!(Ok(matched), expected, "{pattern} from {begin}");
                if matched {
                    assert_eq!(ours.pos(0), engine.pos(0), "{pattern} from {begin}");
                }
            }
        }
    }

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
            assert_eq!(spelled(pattern).as_deref(), Some(reading), "{pattern}");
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
    fn a_literal_in_the_middle_bounds_where_a_match_starts() {
        let mut region = Region::new();
        for (pattern, text, found) in [
            (
                r"(?=\w+\s*=\s*function)",
                "a = 1, b=2; cc = function",
                Some((12, 12)),
            ),
            (r"(?=\w+\s*=\s*function)", "a = 1, b=2; cc", None),
            (r"(\w+)\s*(:)", "x, y : 1", Some((3, 6))),
            (r"(\w+)\s*(:)", "x, : y", None),
            (r"(?=(?:\w+\s*)?`)", "f(a) + tag `x`", Some((7, 7))),
            (r"(?=(?:\w+\s*)?`)", "`", Some((0, 0))),
            (r"(?=(?:\w+\s*)?`)", "é `", Some((0, 0))),
        ] {
            let regex = Regex::new(pattern.to_string());
            assert!(regex.prefilter().unwrap().run.is_some(), "{pattern}");
            let matched = regex.search(text, 0, text.len(), Some(&mut region), true);
            assert_eq!(
                matched.then(|| region.pos(0).unwrap()),
                found,
                "{pattern} in {text:?}"
            );
        }
        // Where the literal can be part of the run, nothing bounds the start.
        assert!(Regex::new(r"(?=[\w=]+=x)".into())
            .prefilter()
            .is_none_or(|p| p.run.is_none()));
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
                Ok(regex.search(text, 0, text.len(), None, true)),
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
                Ok(regex.search(text, 0, text.len(), None, true)),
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

    /// A prefilter reads a pattern with `regex-syntax`, which has other ideas
    /// than Oniguruma about these: what it turns away the engine must too.
    #[test]
    fn a_reading_is_never_narrower_than_the_engines() {
        for (pattern, text) in [
            // A range up to `-`, not a difference of two sets.
            ("[+--]x", ",x"),
            ("[ --]=", "+="),
            ("[a~~a]x", "~x"),
            // What starts a match here is not what is in front of the lookaround.
            (r"(?:foo)?(?=\w)\w+", "bar"),
            (r"(?:0x)?(?<!\w)\d+", "12"),
            // POSIX classes hold what is past ASCII.
            ("%[[:space:]]", "%\u{3000}"),
            ("[[:space:]]+", "\u{3000}"),
            // Which character class a letter ends up in when case is ignored.
            ("(?i)[k]", "\u{212a}"),
            (r"\S", "é"),
            (r"(?=\S)", " é"),
            ("[^a]", "a\0"),
        ] {
            for allow_empty in [true, false] {
                let find = |regex: Regex| {
                    let mut region = Region::new();
                    regex
                        .search(text, 0, text.len(), Some(&mut region), allow_empty)
                        .then(|| region.pos(0))
                };
                assert_eq!(
                    find(Regex::new(pattern.into())),
                    find(Regex::new_unfiltered(pattern.into())),
                    "{pattern:?} on {text:?}"
                );
            }
        }
    }

    #[test]
    fn a_line_without_the_letters_is_turned_away_unsearched() {
        let needs = |pattern: &str| Regex::new(pattern.into()).needs(true);
        let line = ByteSet::of(b"let x = 1;\n");
        assert!(needs("let").met_by(line));
        for missing in ["function", r"\b(async|await)\b", "[A-Z]+", r"(?=[$A-Z])\w+"] {
            assert!(!needs(missing).met_by(line), "{missing}");
        }
        // Nothing is known of these, or an empty match will do.
        for open in ["", "x*", r"(?!a)", r"(a)\1"] {
            assert!(needs(open).met_by(ByteSet::of(b"")), "{open}");
        }
        // `ß` and the long s are `ss` and `s` where case is ignored.
        assert!(needs("(?i)[s]x").met_by(ByteSet::of("ſx".as_bytes())));
    }

    /// Go's dedent rule is `\s*\)`, which Sublime Text asks of a line's start.
    #[test]
    fn a_range_from_a_leading_bracket_or_an_escaped_dash_is_the_engines() {
        for (pattern, text) in [("[]-k]", "ae"), ("[^]-k]", "ka"), (r"[0-9\--[^a]]", "-K")] {
            let regex = Regex::new(pattern.into());
            let unfiltered = regex_impl::Regex::new(pattern).unwrap();
            assert_eq!(
                regex.search(text, 0, text.len(), None, true),
                unfiltered.search(text, 0, text.len(), None) == Ok(true),
                "{pattern} on {text:?}"
            );
        }
    }

    #[test]
    fn no_match_starts_where_a_range_before_the_texts_end_does() {
        let regex = Regex::new("0".into());
        assert!(!regex.search("k0", 0, 1, None, true));
        assert!(regex.search("k0", 0, 2, None, true));
    }

    #[test]
    fn a_match_is_of_the_start_of_the_text_on_every_engine() {
        let regex = Regex::new(r"\s*\)".into());
        assert!(regex.is_match("  )"));
        assert!(!regex.is_match("foo()"));
    }
}
