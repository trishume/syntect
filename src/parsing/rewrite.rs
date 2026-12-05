//! How a pattern as written in a definition becomes the pattern searched with:
//! its variables expanded, POSIX classes made Unicode, free-spacing decoration
//! and isolated flags tidied, and `$` or `\n` fitted to how lines arrive.
//!
//! Loading a definition runs it, and so does unpacking a syntax whose patterns
//! were packed as written (see `LazyContexts`), which is why it is here rather
//! than behind `yaml-load`: a set read from a dump has to be able to do it.

use std::borrow::Borrow;
use std::collections::HashMap;

/// A variable that names itself, directly or through others.
#[derive(Debug)]
pub(crate) struct VariableCycle(pub(crate) String);

/// The next `{{name}}` in `text` at or after `from`, as the byte range of the
/// whole reference and of the name — the first place `\{\{([A-Za-z0-9_]+)\}\}`
/// would match, found without asking a regex engine.
fn next_variable(text: &str, mut from: usize) -> Option<((usize, usize), (usize, usize))> {
    let bytes = text.as_bytes();
    while let Some(at) = text.get(from..)?.find("{{").map(|at| from + at) {
        let name_end = at
            + 2
            + bytes[at + 2..]
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
                .count();
        if name_end > at + 2 && bytes[name_end..].starts_with(b"}}") {
            return Some(((at, name_end + 2), (at + 2, name_end)));
        }
        from = at + 1;
    }
    None
}

/// The whole of it, for one pattern: `raw` as written, `variables` the syntax's
/// own after `extends` has merged its parents'.
#[cfg(feature = "yaml-load")]
pub(crate) fn resolve(
    raw: &str,
    variables: &HashMap<String, String>,
    lines_include_newline: bool,
) -> Result<String, VariableCycle> {
    Expanded::new(variables).resolve(raw, lines_include_newline)
}

/// A syntax's variables, each expanded once however many patterns name it.
/// Borrowed while a definition loads; owned by a syntax unpacked a context at a time.
#[derive(Clone, Debug)]
pub(crate) struct Expanded<V> {
    variables: V,
    done: HashMap<String, String>,
}

impl<V: Borrow<HashMap<String, String>>> Expanded<V> {
    pub(crate) fn new(variables: V) -> Self {
        Expanded {
            variables,
            done: HashMap::new(),
        }
    }

    /// [`resolve`], for one pattern of the syntax.
    pub(crate) fn resolve(
        &mut self,
        raw: &str,
        lines_include_newline: bool,
    ) -> Result<String, VariableCycle> {
        let regex = expand(
            self.variables.borrow(),
            &mut self.done,
            raw,
            &mut Vec::new(),
        )?;
        Ok(finish(regex, lines_include_newline))
    }

    /// `raw` with each `{{name}}` replaced, and nothing else done to it.
    #[cfg(feature = "yaml-load")]
    pub(crate) fn expand_variables(&mut self, raw: &str) -> Result<String, VariableCycle> {
        expand(
            self.variables.borrow(),
            &mut self.done,
            raw,
            &mut Vec::new(),
        )
    }
}

/// A name already being expanded is a cycle.
fn expand(
    variables: &HashMap<String, String>,
    done: &mut HashMap<String, String>,
    raw: &str,
    stack: &mut Vec<String>,
) -> Result<String, VariableCycle> {
    let mut result = String::new();
    let mut index = 0;
    while let Some(((begin, end), (name_begin, name_end))) = next_variable(raw, index) {
        result.push_str(&raw[index..begin]);
        let var_name = &raw[name_begin..name_end];
        if let Some(known) = done.get(var_name) {
            result.push_str(known);
        } else if let Some((name, value)) = variables.get_key_value(var_name) {
            if stack.iter().any(|seen| seen == var_name) {
                return Err(VariableCycle(var_name.to_owned()));
            }
            stack.push(var_name.to_owned());
            let expanded = expand(variables, done, value, stack)?;
            stack.pop();
            result.push_str(&expanded);
            done.insert(name.clone(), expanded);
        }
        index = end;
    }
    result.push_str(&raw[index..]);
    Ok(result)
}

/// Everything [`resolve`] does after expanding the variables.
fn finish(regex: String, lines_include_newline: bool) -> String {
    let regex = replace_posix_char_classes(regex);
    let regex = replace_octal_escapes(regex);
    let regex = replace_surrogates(regex);
    let regex = tidy_regex(regex);
    if lines_include_newline {
        regex_for_newlines(regex)
    } else {
        // If the passed in strings don't include newlines (unlike Sublime) we can't match on
        // them using the original regex. So this tries to rewrite the regex in a way that
        // allows matching against lines without newlines (essentially replacing `\n` with `$`).
        regex_for_no_newlines(regex)
    }
}

/// An isolated inline flag, as Sublime Text reads it rather than as Oniguruma does.
///
/// Oniguruma reads `ab(?i)c|def` as `ab(?i:c|def)`: the flag opens a group that
/// runs to the next `)` and takes the alternatives after it along, so `def` does
/// not match on its own. Sublime's own engine reads it as Perl does — the flag
/// applies to the rest of its group, and the `|` still separates `ab(?i)c` from
/// `def` — and so does fancy-regex. Asked of Sublime Text 4206 with
/// a probe definition, `IsolatedFlag.sublime-syntax`, run inside it.
///
/// So where a flag follows something in its alternative and a `|` comes after
/// it in the same group, the flag is scoped: the rest of its alternative, and
/// every later alternative of the group, get a `(?flags:…)` of their own —
/// `ab(?i:c)|(?i:def)`, which means the same to both engines. bat's Fortran
/// (Modern) and Vue Component are definitions written for the Perl reading.
///
/// A pattern with a backreference is left as it is: Sublime hands those to
/// Oniguruma, and there it reads the flag Oniguruma's way too (the same probe).
///
/// ### And what free-spacing mode only decorates
///
/// Where `x` is on, a `#` comment and a run of whitespace are a separator and
/// nothing else, and definitions written that way carry their comments and
/// indentation into the set, the dump and every compile (#481): about an
/// eighth of all pattern text in Sublime's Packages and `bat`'s definitions.
/// Each run of them becomes one space, which still separates what it
/// separated — `\1 0` must not become `\10`. Classes, escapes and `(?#…)`
/// are left as written.
pub(crate) fn tidy_regex(regex: String) -> String {
    if !regex.contains("(?") {
        return regex;
    }
    let mut stripper = Tidier::new(&regex, false);
    let Some(stripped) = stripper.whole() else {
        return regex;
    };
    let scope = stripper.needed && !stripper.backreference;
    if !scope {
        return stripped;
    }
    Tidier::new(&stripped, true).whole().unwrap_or(stripped)
}

struct Tidier<'a> {
    parser: Parser<'a>,
    /// Whether isolated flags are scoped on this pass, or only looked for.
    scope: bool,
    /// Whether a group had a flag after something and a `|` after the flag.
    needed: bool,
    backreference: bool,
}

impl Tidier<'_> {
    fn new(regex: &str, scope: bool) -> Tidier<'_> {
        Tidier {
            parser: Parser::new(regex.as_bytes()),
            scope,
            needed: false,
            backreference: false,
        }
    }

    /// The whole pattern, or `None` where a stray `)` ends the top level before
    /// the end: a pattern this cannot read is left for the engine to refuse.
    fn whole(&mut self) -> Option<String> {
        let out = self.group(false);
        if self.parser.peek().is_some() {
            return None;
        }
        // Only ever split at ASCII bytes, so what was UTF-8 still is.
        String::from_utf8(out).ok()
    }

    /// One group's body, up to its closing `)`, which is left for the caller.
    /// `extended` is whether `x` is on where it starts.
    fn group(&mut self, mut extended: bool) -> Vec<u8> {
        let mut out = Vec::new();
        // The isolated flags met in this group so far, each as `(?flags`,
        // and whether one of them followed something in its alternative.
        let mut flags: Vec<Vec<u8>> = Vec::new();
        let mut after_content = false;
        let mut content = false;
        let mut open = 0;
        loop {
            match self.parser.peek() {
                None | Some(b')') => {
                    out.extend(std::iter::repeat_n(b')', open));
                    return out;
                }
                Some(b'|') => {
                    self.parser.next();
                    out.extend(std::iter::repeat_n(b')', open));
                    out.push(b'|');
                    self.needed |= after_content && !flags.is_empty();
                    if self.scope {
                        for flag in &flags {
                            out.extend_from_slice(flag);
                            out.push(b':');
                        }
                        open = flags.len();
                    }
                    content = false;
                }
                Some(b'\\') => {
                    self.parser.next();
                    out.push(b'\\');
                    if let Some(c) = self.parser.peek() {
                        self.parser.next();
                        self.backreference |= (c.is_ascii_digit() && c != b'0') || c == b'k';
                        out.push(c);
                    }
                    content = true;
                }
                Some(b'[') => {
                    let (class, _) = self.parser.parse_character_class();
                    out.extend(class);
                    content = true;
                }
                Some(c) if extended && (c == b'#' || c.is_ascii_whitespace()) => {
                    while let Some(c) = self.parser.peek() {
                        if c == b'#' {
                            while self.parser.peek().is_some_and(|c| c != b'\n') {
                                self.parser.next();
                            }
                        } else if c.is_ascii_whitespace() {
                            self.parser.next();
                        } else {
                            break;
                        }
                    }
                    out.push(b' ');
                }
                Some(b'(') => {
                    if let Some((flag, on, off)) = self.isolated_flag() {
                        extended = (extended || on.contains(&b'x')) && !off.contains(&b'x');
                        after_content |= content;
                        out.extend_from_slice(&flag);
                        if self.scope {
                            out.push(b':');
                            open += 1;
                        } else {
                            out.push(b')');
                        }
                        flags.push(flag);
                    } else {
                        let inner = self.opening(&mut out, extended);
                        let body = self.group(inner);
                        out.extend(body);
                        if self.parser.peek() == Some(b')') {
                            self.parser.next();
                            out.push(b')');
                        }
                    }
                    content = true;
                }
                Some(c) => {
                    self.parser.next();
                    out.push(c);
                    content = true;
                }
            }
        }
    }

    /// At `(`: an isolated flag, consumed, as `(?flags` and the letters it turns
    /// on and off. Anything else is left where it is.
    fn isolated_flag(&mut self) -> Option<(Vec<u8>, Vec<u8>, Vec<u8>)> {
        let rest = &self.parser.bytes[self.parser.index..];
        let letters = rest
            .get(2..)?
            .iter()
            .take_while(|c| c.is_ascii_alphabetic() || **c == b'-')
            .count();
        if !rest.starts_with(b"(?") || letters == 0 || rest.get(2 + letters) != Some(&b')') {
            return None;
        }
        let flag = rest[..2 + letters].to_vec();
        let mut halves = rest[2..2 + letters].split(|c| *c == b'-');
        let on = halves.next().unwrap_or_default().to_vec();
        let off = halves.next().unwrap_or_default().to_vec();
        self.parser.index += 3 + letters;
        Some((flag, on, off))
    }

    /// Copies a group's opening — `(`, `(?:`, `(?=`, `(?<name>`, `(?i-x:`, a
    /// comment whole — and says whether `x` is on inside it.
    fn opening(&mut self, out: &mut Vec<u8>, extended: bool) -> bool {
        self.parser.next();
        out.push(b'(');
        if self.parser.peek() != Some(b'?') {
            return extended;
        }
        self.parser.next();
        out.push(b'?');
        match self.parser.peek() {
            // A conditional names a group, like a backreference, and is
            // Oniguruma's in Sublime for the same reason.
            Some(b'(') => {
                self.backreference = true;
                extended
            }
            Some(b'#') => {
                // A comment: up to its `)`, which `group` then finds and copies.
                while let Some(c) = self.parser.peek() {
                    if c == b')' {
                        break;
                    }
                    self.parser.next();
                    out.push(c);
                }
                extended
            }
            Some(b'<') | Some(b'\'') => {
                let close = if self.parser.peek() == Some(b'<') {
                    b'>'
                } else {
                    b'\''
                };
                self.parser.next();
                out.push(self.parser.bytes[self.parser.index - 1]);
                if matches!(self.parser.peek(), Some(b'=') | Some(b'!')) {
                    self.parser.next();
                    out.push(self.parser.bytes[self.parser.index - 1]);
                    return extended;
                }
                while let Some(c) = self.parser.peek() {
                    self.parser.next();
                    out.push(c);
                    if c == close {
                        break;
                    }
                }
                extended
            }
            _ => {
                let mut on = true;
                let mut inner = extended;
                while let Some(c) = self.parser.peek() {
                    if c == b'-' {
                        on = false;
                    } else if c.is_ascii_alphabetic() {
                        if c == b'x' {
                            inner = on;
                        }
                    } else {
                        break;
                    }
                    self.parser.next();
                    out.push(c);
                }
                // `:`, `=`, `!` or `>`: what kind of group it is.
                if let Some(c) = self.parser.peek() {
                    if c != b')' {
                        self.parser.next();
                        out.push(c);
                    }
                }
                inner
            }
        }
    }
}

/// Oniguruma's `\o`, in a form both engines read.
///
/// `\o{17}` is the code point written in octal, and any other `\o` is a
/// literal `o` — measured, not documented: `a\o{[0-7]+}` matches `ao{12}`.
/// fancy-regex refuses `\o` outright, which cost it `bat`'s Elixir regex
/// syntax. `\x{f}` and `o` mean to Oniguruma what those meant.
pub(crate) fn replace_octal_escapes(regex: String) -> String {
    if !regex.contains("\\o") {
        return regex;
    }
    let bytes = regex.as_bytes();
    let mut out = String::with_capacity(regex.len());
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] != b'\\' {
            at += 1;
            continue;
        }
        if bytes.get(at + 1) != Some(&b'o') {
            // Some other escape, `\\` included: skipped whole.
            at += 2;
            continue;
        }
        out.push_str(&regex[copied..at]);
        let digits = bytes[at + 2..]
            .strip_prefix(b"{")
            .map(|rest| {
                rest.iter()
                    .take_while(|b| (b'0'..=b'7').contains(b))
                    .count()
            })
            .filter(|&digits| digits > 0 && bytes.get(at + 3 + digits) == Some(&b'}'));
        let code_point =
            digits.and_then(|digits| u32::from_str_radix(&regex[at + 3..at + 3 + digits], 8).ok());
        match (digits, code_point) {
            (Some(digits), Some(code_point)) => {
                out.push_str(&format!("\\x{{{code_point:x}}}"));
                at += 4 + digits;
            }
            _ => {
                out.push('o');
                at += 2;
            }
        }
        copied = at;
    }
    out.push_str(&regex[copied..]);
    out
}

/// Surrogate code points, which no text holds, in a form both engines read.
///
/// Oniguruma takes `\x{D800}` and matches nothing with it; fancy-regex refuses
/// the whole pattern, which cost it KDL's definitions (#607). So an item made
/// only of surrogates becomes `\p{Cs}` — the surrogates, which match nothing
/// on either engine — and a range reaching into them stops at their edge.
pub(crate) fn replace_surrogates(regex: String) -> String {
    if !regex.contains("\\x{") && !regex.contains("\\u") {
        return regex;
    }
    let bytes = regex.as_bytes();
    let mut out = String::with_capacity(regex.len());
    let mut copied = 0;
    let mut at = 0;
    let mut depth = 0usize;
    while at < bytes.len() {
        match bytes[at] {
            b'\\' => {
                let Some((code_point, len)) = code_point_escape(&regex[at..]) else {
                    // Some other escape, `\\` included: skipped whole.
                    at += 2;
                    continue;
                };
                let in_class = depth > 0;
                // The end of a range whose start is written plainly: left alone.
                if in_class && at > 0 && bytes[at - 1] == b'-' {
                    at += len;
                    continue;
                }
                let range_end = match (in_class, bytes.get(at + len)) {
                    (true, Some(b'-')) => class_atom(&regex[at + len + 1..])
                        .map(|(end, end_len)| (end, at + len + 1 + end_len)),
                    _ => None,
                };
                let (replacement, upto) = match range_end {
                    Some((end, upto)) => (range_without_surrogates(code_point, end), upto),
                    None => (
                        is_surrogate(code_point).then(|| "\\p{Cs}".to_owned()),
                        at + len,
                    ),
                };
                if let Some(replacement) = replacement {
                    out.push_str(&regex[copied..at]);
                    out.push_str(&replacement);
                    copied = upto;
                }
                at = upto;
            }
            b'[' => {
                depth += 1;
                at += 1;
            }
            b']' if depth > 0 => {
                depth -= 1;
                at += 1;
            }
            _ => at += 1,
        }
    }
    out.push_str(&regex[copied..]);
    out
}

fn is_surrogate(code_point: u32) -> bool {
    (0xD800..=0xDFFF).contains(&code_point)
}

/// `lo-hi` with the surrogates taken out, or `None` where it holds none.
fn range_without_surrogates(lo: u32, hi: u32) -> Option<String> {
    if !is_surrogate(lo) && !is_surrogate(hi) {
        return None;
    }
    let lo = if is_surrogate(lo) { 0xE000 } else { lo };
    let hi = if is_surrogate(hi) { 0xD7FF } else { hi };
    Some(match lo <= hi {
        true => format!("\\x{{{lo:x}}}-\\x{{{hi:x}}}"),
        false => "\\p{Cs}".to_owned(),
    })
}

/// `\x{…}` or `\uHHHH` at the start of `s`: the code point, and how long it is written.
fn code_point_escape(s: &str) -> Option<(u32, usize)> {
    let (digits, len) = if let Some(rest) = s.strip_prefix("\\x{") {
        let digits = rest.find('}')?;
        (&rest[..digits], 3 + digits + 1)
    } else {
        let rest = s.strip_prefix("\\u")?;
        (rest.get(..4)?, 6)
    };
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((u32::from_str_radix(digits, 16).ok()?, len))
}

/// The code point a class item at the start of `s` stands for, if it is one
/// character, and how long it is written.
fn class_atom(s: &str) -> Option<(u32, usize)> {
    if s.starts_with('\\') {
        return code_point_escape(s);
    }
    let c = s.chars().next().filter(|&c| c != ']')?;
    Some((u32::from(c), c.len_utf8()))
}

/// In fancy-regex, POSIX character classes only match ASCII characters.
///
/// Sublime's syntaxes expect them to match Unicode characters as well, so transform them to
/// corresponding Unicode character classes.
pub(crate) fn replace_posix_char_classes(regex: String) -> String {
    if !regex.contains("[:") {
        return regex;
    }
    regex
        .replace("[:alpha:]", r"\p{L}")
        .replace("[:alnum:]", r"\p{L}\p{N}")
        .replace("[:lower:]", r"\p{Ll}")
        .replace("[:upper:]", r"\p{Lu}")
        .replace("[:digit:]", r"\p{Nd}")
}

/// Some of the regexes include `$` and expect it to match end of line,
/// e.g. *before* the `\n` in `test\n`.
///
/// In fancy-regex, `$` means end of text by default, so that would
/// match *after* `\n`. Using `(?m:$)` instead means it matches end of line.
///
/// Note that we don't want to add a `(?m)` in the beginning to change the
/// whole regex because that would also change the meaning of `^`. In
/// fancy-regex, that also matches at the end of e.g. `test\n` which is
/// different from onig. It would also change `.` to match more.
pub(crate) fn regex_for_newlines(regex: String) -> String {
    if !regex.contains('$') {
        return regex;
    }

    let rewriter = RegexRewriterForNewlines {
        parser: Parser::new(regex.as_bytes()),
    };
    rewriter.rewrite()
}

struct RegexRewriterForNewlines<'a> {
    parser: Parser<'a>,
}

impl RegexRewriterForNewlines<'_> {
    fn rewrite(mut self) -> String {
        let mut result = Vec::new();

        while let Some(c) = self.parser.peek() {
            match c {
                b'$' => {
                    self.parser.next();
                    result.extend_from_slice(br"(?m:$)");
                }
                b'\\' => {
                    self.parser.next();
                    result.push(c);
                    if let Some(c2) = self.parser.peek() {
                        self.parser.next();
                        result.push(c2);
                    }
                }
                b'[' => {
                    let (mut content, _) = self.parser.parse_character_class();
                    result.append(&mut content);
                }
                _ => {
                    self.parser.next();
                    result.push(c);
                }
            }
        }
        String::from_utf8(result).unwrap()
    }
}

/// Rewrite a regex that matches `\n` to one that matches `$` (end of line) instead.
/// That allows the regex to be used to match lines that don't include a trailing newline character.
///
/// The reason we're doing this is because the regexes in the syntax definitions assume that the
/// lines that are being matched on include a trailing newline.
///
/// Note that the rewrite is just an approximation and there's a couple of cases it can not handle,
/// due to `$` being an anchor whereas `\n` matches a character.
pub(crate) fn regex_for_no_newlines(regex: String) -> String {
    if !regex.contains(r"\n") {
        return regex;
    }

    // A special fix to rewrite a pattern from the `Rd` syntax that the RegexRewriter can not
    // handle properly.
    let regex = regex.replace("(?:\\n)?", "(?:$|)");

    let rewriter = RegexRewriterForNoNewlines {
        parser: Parser::new(regex.as_bytes()),
    };
    rewriter.rewrite()
}

struct RegexRewriterForNoNewlines<'a> {
    parser: Parser<'a>,
}

impl RegexRewriterForNoNewlines<'_> {
    fn rewrite(mut self) -> String {
        let mut result = Vec::new();
        while let Some(c) = self.parser.peek() {
            match c {
                b'\\' => {
                    self.parser.next();
                    if let Some(c2) = self.parser.peek() {
                        self.parser.next();
                        // Replacing `\n` with `$` in `\n?` or `\n+` would make parsing later fail
                        // with "target of repeat operator is invalid"
                        if c2 == b'n' && !self.parser.at_repeat() {
                            result.extend_from_slice(b"$");
                        } else {
                            result.push(c);
                            result.push(c2);
                        }
                    } else {
                        result.push(c);
                    }
                }
                b'[' => {
                    let (mut content, matches_newline) = self.parser.parse_character_class();
                    // Repeated, `(?:[…]|$)*` is refused like `$*` is, so the class stays.
                    if matches_newline && !self.parser.at_repeat() {
                        result.extend_from_slice(b"(?:");
                        result.append(&mut content);
                        result.extend_from_slice(br"|$)");
                    } else {
                        result.append(&mut content);
                    }
                }
                _ => {
                    self.parser.next();
                    result.push(c);
                }
            }
        }
        String::from_utf8(result).unwrap()
    }
}
pub(crate) struct Parser<'a> {
    bytes: &'a [u8],
    index: usize,
}

impl Parser<'_> {
    pub(crate) fn new(bytes: &[u8]) -> Parser<'_> {
        Parser { bytes, index: 0 }
    }

    pub(crate) fn peek(&self) -> Option<u8> {
        self.bytes.get(self.index).copied()
    }

    pub(crate) fn next(&mut self) {
        self.index += 1;
    }

    /// Whether a quantifier follows: what a `$` put here could not take.
    fn at_repeat(&self) -> bool {
        matches!(self.peek(), Some(b'?' | b'*' | b'+' | b'{'))
    }

    pub(crate) fn parse_character_class(&mut self) -> (Vec<u8>, bool) {
        let mut content = Vec::new();
        let mut negated = false;
        let mut nesting = 0;
        let mut matches_newline = false;

        self.next();
        content.push(b'[');
        if let Some(b'^') = self.peek() {
            self.next();
            content.push(b'^');
            negated = true;
        }

        // An unescaped `]` is allowed after `[` or `[^` and doesn't mean the end of the class.
        if let Some(b']') = self.peek() {
            self.next();
            content.push(b']');
        }

        while let Some(c) = self.peek() {
            match c {
                b'\\' => {
                    self.next();
                    content.push(c);
                    if let Some(c2) = self.peek() {
                        self.next();
                        if c2 == b'n' && !negated && nesting == 0 {
                            matches_newline = true;
                        }
                        content.push(c2);
                    }
                }
                b'[' => {
                    self.next();
                    content.push(b'[');
                    nesting += 1;
                }
                b']' => {
                    self.next();
                    content.push(b']');
                    if nesting == 0 {
                        break;
                    }
                    nesting -= 1;
                }
                _ => {
                    self.next();
                    content.push(c);
                }
            }
        }

        (content, matches_newline)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsing::Regex;

    #[test]
    fn a_variable_is_found_where_the_pattern_for_one_finds_it() {
        let regex = Regex::new(r"\{\{([A-Za-z0-9_]+)\}\}".into());
        for text in [
            "{{a}}",
            "x{{a_1}}y{{B2}}z",
            "{{{a}}",
            "{{{{a}}}}",
            "{{a}",
            "{{}}",
            "{{a b}}",
            "{{a}}}}",
            "é{{a}}ü",
            "{",
            "",
        ] {
            let mut found = Vec::new();
            let mut from = 0;
            while let Some((whole, name)) = next_variable(text, from) {
                found.push((whole, name));
                from = whole.1;
            }
            let mut expected = Vec::new();
            let mut region = crate::parsing::Region::new();
            let mut from = 0;
            while regex.search(text, from, text.len(), Some(&mut region), true) {
                let whole = region.pos(0).unwrap();
                expected.push((whole, region.pos(1).unwrap()));
                from = whole.1;
            }
            assert_eq!(found, expected, "{text:?}");
        }
    }

    #[test]
    fn a_surrogate_means_to_both_engines_what_it_meant_to_oniguruma() {
        let surrogate_free = ["a", "\u{d7ff}", "\u{e000}", "\u{feff}", "\u{10ffff}"];
        for (pattern, rewritten) in [
            (r"\x{D800}", r"\p{Cs}"),
            (r"[\x{D800}-\x{DBFF}]", r"[\p{Cs}]"),
            (r"[\x{0}-\x{DBFF}]", r"[\x{0}-\x{d7ff}]"),
            (r"[\uDC00-\uFFFF]", r"[\x{e000}-\x{ffff}]"),
            (r"[a\x{DFFF}]", r"[a\p{Cs}]"),
            (r"[a-\x{DBFF}]", r"[a-\x{DBFF}]"),
            (r"\\x{D800}", r"\\x{D800}"),
            (
                r"[\x{0000}-\x{D7FF}\x{E000}-\x{10FFFF}]",
                r"[\x{0000}-\x{D7FF}\x{E000}-\x{10FFFF}]",
            ),
            // KDL2's, which fancy-regex refused whole.
            (
                r"[[\x{FEFF}][\x{0000}-\x{0008}][[\x{D800}-\x{DBFF}][\x{DC00}-\x{DFFF}]]]",
                r"[[\x{FEFF}][\x{0000}-\x{0008}][[\p{Cs}][\p{Cs}]]]",
            ),
        ] {
            assert_eq!(replace_surrogates(pattern.into()), rewritten, "{pattern}");
        }
        // What the rewritten patterns match, on whichever engine this is.
        for (pattern, matching) in [
            (r"\x{D800}", &[][..]),
            (r"[\x{D800}-\x{DBFF}]", &[][..]),
            (r"[\x{0}-\x{DBFF}]", &["a", "\u{d7ff}"][..]),
            (r"[\uDC00-\uFFFF]", &["\u{e000}", "\u{feff}"][..]),
            (r"[a\x{DFFF}]", &["a"][..]),
            (
                r"[[\x{FEFF}][\x{0000}-\x{0008}][[\x{D800}-\x{DBFF}][\x{DC00}-\x{DFFF}]]]",
                &["\u{feff}"][..],
            ),
        ] {
            let regex = Regex::new(replace_surrogates(pattern.into()));
            for text in surrogate_free {
                assert_eq!(
                    regex.search(text, 0, text.len(), None, true),
                    matching.contains(&text),
                    "{pattern} on {text:?}"
                );
            }
        }
    }

    #[test]
    fn an_octal_escape_means_to_both_engines_what_it_meant_to_oniguruma() {
        for (pattern, rewritten, texts) in [
            (r"\o{17}", r"\x{f}", &["\u{f}", "o{17}"][..]),
            (
                r"a\o{[0-7]+}",
                r"ao{[0-7]+}",
                &["ao{12}", "a\\o{12}", "a\u{f}"][..],
            ),
            (r"x\ob", "xob", &["xob", "x\\ob"][..]),
            (r"\\o{17}", r"\\o{17}", &["\\o{17}", "\u{f}"][..]),
            (
                r"[\o{101}-\o{132}]+",
                r"[\x{41}-\x{5a}]+",
                &["QZ", "qz"][..],
            ),
        ] {
            assert_eq!(replace_octal_escapes(pattern.into()), rewritten);
            if cfg!(feature = "regex-onig") {
                let before = Regex::new(pattern.into());
                let after = Regex::new(rewritten.into());
                for text in texts {
                    assert_eq!(
                        before.search(text, 0, text.len(), None, true),
                        after.search(text, 0, text.len(), None, true),
                        "{pattern} on {text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_pattern_without_posix_classes_is_not_copied() {
        let pattern = String::from("[a-z]+");
        let at = pattern.as_ptr();
        let back = replace_posix_char_classes(pattern);
        assert_eq!(back.as_ptr(), at);
        assert_eq!(replace_posix_char_classes("[[:alpha:]]".into()), r"[\p{L}]");
    }
}
