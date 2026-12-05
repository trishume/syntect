//! API wrappers for common use cases like highlighting strings and
//! files without caring about intermediate semantic representation
//! and caching.

use crate::highlighting::{HighlightIterator, HighlightState, Highlighter, Style, Theme};
use crate::parsing::{
    take_corrections, Held, ParseState, ScopeStack, ScopeStackOp, SyntaxReference, SyntaxSet,
};
use crate::Error;
use std::fs::File;
use std::io::{self, BufReader};
use std::ops::Range;
use std::path::Path;
// use util::debug_print_ops;

/// Simple way to go directly from lines of text to colored tokens.
///
/// Depending on how you load the syntaxes (see the [`SyntaxSet`] docs), this can either take
/// strings with trailing `\n`s or without.
///
/// [`SyntaxSet`]: ../parsing/struct.SyntaxSet.html
///
/// # Examples
///
/// Prints colored lines of a string to the terminal
///
/// ```
/// # #[cfg(all(feature = "default-syntaxes", feature = "default-themes"))]
/// # {
/// use syntect::easy::HighlightLines;
/// use syntect::parsing::SyntaxSet;
/// use syntect::highlighting::{ThemeSet, Style};
/// use syntect::util::{as_24_bit_terminal_escaped, LinesWithEndings};
///
/// // Load these once at the start of your program
/// let ps = SyntaxSet::load_defaults_newlines();
/// let ts = ThemeSet::load_defaults();
///
/// let syntax = ps.find_syntax_by_extension("rs").unwrap();
/// let mut h = HighlightLines::new(syntax, &ts.themes["base16-ocean.dark"]);
/// let s = "pub struct Wow { hi: u64 }\nfn blah() -> u64 {}";
/// for line in LinesWithEndings::from(s) { // LinesWithEndings enables use of newlines mode
///     let ranges: Vec<(Style, &str)> = h.highlight_line(line, &ps).unwrap();
///     let escaped = as_24_bit_terminal_escaped(&ranges[..], true);
///     print!("{}", escaped);
/// }
/// # }
/// ```
///
/// A syntax with `branch_point`s can find out on a later line that it read
/// earlier ones wrong. [`highlight_line`] has already handed those lines back,
/// so it gets the rest of the file right but not them; [`highlight_line_final`]
/// hands each line back only once nothing can change it.
///
/// [`highlight_line`]: Self::highlight_line
/// [`highlight_line_final`]: Self::highlight_line_final
pub struct HighlightLines<'a> {
    highlighter: Highlighter<'a>,
    parse_state: ParseState,
    highlight_state: HighlightState,
    /// The lines a `fail` on a later line may still revise.
    held: Vec<Held<HighlightState>>,
}

/// A highlighted line that no later line can change, from
/// [`HighlightLines::highlight_line_final`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinalLine {
    /// The line as it was given.
    pub text: String,
    /// Each run of `text` and its style, in order and covering all of it.
    pub ranges: Vec<(Style, Range<usize>)>,
}

/// Byte ranges for runs that follow each other from the start of their line.
fn ranges_of(regions: &[(Style, &str)]) -> Vec<(Style, Range<usize>)> {
    let mut start = 0;
    regions
        .iter()
        .map(|(style, region)| {
            let range = start..start + region.len();
            start = range.end;
            (*style, range)
        })
        .collect()
}

impl FinalLine {
    /// The runs as the other highlighting functions give them, for
    /// [`as_24_bit_terminal_escaped`](crate::util::as_24_bit_terminal_escaped) and the like.
    pub fn regions(&self) -> Vec<(Style, &str)> {
        self.ranges
            .iter()
            .map(|(style, range)| (*style, &self.text[range.clone()]))
            .collect()
    }
}

impl<'a> HighlightLines<'a> {
    pub fn new(syntax: &SyntaxReference, theme: &'a Theme) -> HighlightLines<'a> {
        let highlighter = Highlighter::new(theme);
        let highlight_state = HighlightState::new(&highlighter, ScopeStack::new());
        HighlightLines {
            highlighter,
            parse_state: ParseState::new(syntax),
            highlight_state,
            held: Vec::new(),
        }
    }

    #[deprecated(
        since = "5.0.0",
        note = "Renamed to `highlight_line` to make it clear it should be passed a single line at a time"
    )]
    pub fn highlight<'b>(
        &mut self,
        line: &'b str,
        syntax_set: &SyntaxSet,
    ) -> Vec<(Style, &'b str)> {
        self.highlight_line(line, syntax_set)
            .expect("`highlight` is deprecated, use `highlight_line` instead")
    }

    /// Highlights a line of a file
    ///
    /// The line may be read differently once later lines are seen, and its
    /// ranges are not revised: see [`highlight_line_final`](Self::highlight_line_final).
    pub fn highlight_line<'b>(
        &mut self,
        line: &'b str,
        syntax_set: &SyntaxSet,
    ) -> Result<Vec<(Style, &'b str)>, Error> {
        Ok(self.step(line, syntax_set)?.0)
    }

    /// Highlights a line of a file, and hands back the lines no later line can
    /// change any more: none while a `branch_point` is open, then every line
    /// since it opened, read as it was settled, with this one last.
    ///
    /// Call [`finish`](Self::finish) after the last line for any still held.
    pub fn highlight_line_final(
        &mut self,
        line: &str,
        syntax_set: &SyntaxSet,
    ) -> Result<Vec<FinalLine>, Error> {
        let (regions, settled) = self.step(line, syntax_set)?;
        if self.parse_state.is_speculative() {
            return Ok(Vec::new());
        }
        let mut lines: Vec<FinalLine> = settled
            .into_iter()
            .map(|held| self.final_line(held))
            .collect();
        lines.push(FinalLine {
            text: line.to_owned(),
            ranges: ranges_of(&regions),
        });
        Ok(lines)
    }

    /// The lines [`highlight_line_final`](Self::highlight_line_final) still
    /// holds, as they are read now, for after the last line of the text.
    pub fn finish(&mut self) -> Vec<FinalLine> {
        std::mem::take(&mut self.held)
            .into_iter()
            .map(|held| self.final_line(held))
            .collect()
    }

    /// Parses a line, draws again any held line a `fail` revised, and returns
    /// this line's runs and the held lines this one settled.
    #[allow(clippy::type_complexity)]
    fn step<'b>(
        &mut self,
        line: &'b str,
        syntax_set: &SyntaxSet,
    ) -> Result<(Vec<(Style, &'b str)>, Vec<Held<HighlightState>>), Error> {
        let out = self.parse_state.parse_line(line, syntax_set)?;
        if let Some(from) = take_corrections(&mut self.held, out.replayed) {
            self.highlight_state = self.held[from].before.clone();
            for held in &mut self.held[from..] {
                held.before = self.highlight_state.clone();
                HighlightIterator::new(
                    &mut self.highlight_state,
                    &held.ops,
                    &held.text,
                    &self.highlighter,
                )
                .for_each(drop);
            }
        }
        // Asked after the parse: the line a branch opens on is one it revises.
        let before = self
            .parse_state
            .is_speculative()
            .then(|| self.highlight_state.clone());
        let regions =
            HighlightIterator::new(&mut self.highlight_state, &out.ops, line, &self.highlighter)
                .collect();
        let settled = match before {
            Some(before) => {
                self.held.push(Held {
                    number: self.parse_state.line_number(),
                    text: line.to_owned(),
                    before,
                    ops: out.ops,
                });
                Vec::new()
            }
            None => std::mem::take(&mut self.held),
        };
        Ok((regions, settled))
    }

    fn final_line(&self, held: Held<HighlightState>) -> FinalLine {
        let mut state = held.before;
        let regions: Vec<(Style, &str)> =
            HighlightIterator::new(&mut state, &held.ops, &held.text, &self.highlighter).collect();
        let ranges = ranges_of(&regions);
        FinalLine {
            text: held.text,
            ranges,
        }
    }

    /// This starts again from a previous state, useful for highlighting a file incrementally for
    /// which you've cached the highlight and parse state.
    ///
    /// Cache a state only where [`ParseState::is_speculative`] is false: from
    /// one taken inside a `branch_point`, a `fail` can revise lines this never
    /// saw, and those stay as they were drawn.
    pub fn from_state(
        theme: &'a Theme,
        highlight_state: HighlightState,
        parse_state: ParseState,
    ) -> HighlightLines<'a> {
        HighlightLines {
            highlighter: Highlighter::new(theme),
            parse_state,
            highlight_state,
            held: Vec::new(),
        }
    }

    /// Returns the current highlight and parse states, useful for caching and incremental highlighting.
    pub fn state(self) -> (HighlightState, ParseState) {
        (self.highlight_state, self.parse_state)
    }
}

/// Convenience struct containing everything you need to highlight a file
///
/// Use the `reader` to get the lines of the file and the `highlight_lines` to highlight them. See
/// the [`new`] method docs for more information.
///
/// [`new`]: #method.new
pub struct HighlightFile<'a> {
    pub reader: BufReader<File>,
    pub highlight_lines: HighlightLines<'a>,
}

impl<'a> HighlightFile<'a> {
    /// Constructs a file reader and a line highlighter to get you reading files as fast as possible.
    ///
    /// This auto-detects the syntax from the extension and constructs a [`HighlightLines`] with the
    /// correct syntax and theme.
    ///
    /// [`HighlightLines`]: struct.HighlightLines.html
    ///
    /// # Examples
    ///
    /// Using the `newlines` mode is a bit involved but yields more robust and glitch-free highlighting,
    /// as well as being slightly faster since it can re-use a line buffer.
    ///
    /// ```
    /// # #[cfg(all(feature = "default-syntaxes", feature = "default-themes"))]
    /// # {
    /// use syntect::parsing::SyntaxSet;
    /// use syntect::highlighting::{ThemeSet, Style};
    /// use syntect::util::as_24_bit_terminal_escaped;
    /// use syntect::easy::HighlightFile;
    /// use std::io::BufRead;
    ///
    /// # use std::io;
    /// # fn foo() -> io::Result<()> {
    /// let ss = SyntaxSet::load_defaults_newlines();
    /// let ts = ThemeSet::load_defaults();
    ///
    /// let mut highlighter = HighlightFile::new("testdata/parser.rs", &ss, &ts.themes["base16-ocean.dark"]).unwrap();
    /// let mut line = String::new();
    /// while highlighter.reader.read_line(&mut line)? > 0 {
    ///     {
    ///         let regions: Vec<(Style, &str)> = highlighter.highlight_lines.highlight_line(&line, &ss).unwrap();
    ///         print!("{}", as_24_bit_terminal_escaped(&regions[..], true));
    ///     } // until NLL this scope is needed so we can clear the buffer after
    ///     line.clear(); // read_line appends so we need to clear between lines
    /// }
    /// # Ok(())
    /// # }
    /// # }
    /// ```
    ///
    /// This example uses `reader.lines()` to get lines without a newline character, it's simpler but may break on rare tricky cases.
    ///
    /// ```
    /// # #[cfg(all(feature = "default-syntaxes", feature = "default-themes"))]
    /// # {
    /// use syntect::parsing::SyntaxSet;
    /// use syntect::highlighting::{ThemeSet, Style};
    /// use syntect::util::as_24_bit_terminal_escaped;
    /// use syntect::easy::HighlightFile;
    /// use std::io::BufRead;
    ///
    /// let ss = SyntaxSet::load_defaults_nonewlines();
    /// let ts = ThemeSet::load_defaults();
    ///
    /// let mut highlighter = HighlightFile::new("testdata/parser.rs", &ss, &ts.themes["base16-ocean.dark"]).unwrap();
    /// for maybe_line in highlighter.reader.lines() {
    ///     let line = maybe_line.unwrap();
    ///     let regions: Vec<(Style, &str)> = highlighter.highlight_lines.highlight_line(&line, &ss).unwrap();
    ///     println!("{}", as_24_bit_terminal_escaped(&regions[..], true));
    /// }
    /// # }
    /// ```
    pub fn new<P: AsRef<Path>>(
        path_obj: P,
        ss: &SyntaxSet,
        theme: &'a Theme,
    ) -> io::Result<HighlightFile<'a>> {
        let path: &Path = path_obj.as_ref();
        let f = File::open(path)?;
        let syntax = ss
            .find_syntax_for_file(path)?
            .unwrap_or_else(|| ss.find_syntax_plain_text());

        Ok(HighlightFile {
            reader: BufReader::new(f),
            highlight_lines: HighlightLines::new(syntax, theme),
        })
    }
}

/// Iterator over the ranges of a line which a given the operation from the parser applies.
///
/// Use [`ScopeRegionIterator`] to obtain directly regions (`&str`s) from the line.
///
/// To use, just keep your own [`ScopeStack`] and then `ScopeStack.apply(op)` the operation that is
/// yielded at the top of your `for` loop over this iterator. Now you have a substring of the line
/// and the scope stack for that token.
///
/// See the `synstats.rs` example for an example of using this iterator.
///
/// **Note:** This will often return empty ranges, just `continue` after applying the op if you
/// don't want them.
///
/// [`ScopeStack`]: ../parsing/struct.ScopeStack.html
/// [`ScopeRegionIterator`]: ./struct.ScopeRegionIterator.html
#[derive(Debug)]
pub struct ScopeRangeIterator<'a> {
    ops: &'a [(usize, ScopeStackOp)],
    line: &'a str,
    index: usize,
    last_str_index: usize,
}

impl<'a> ScopeRangeIterator<'a> {
    pub fn new(ops: &'a [(usize, ScopeStackOp)], line: &'a str) -> ScopeRangeIterator<'a> {
        ScopeRangeIterator {
            ops,
            line,
            index: 0,
            last_str_index: 0,
        }
    }
}

static NOOP_OP: ScopeStackOp = ScopeStackOp::Noop;

impl<'a> Iterator for ScopeRangeIterator<'a> {
    type Item = (std::ops::Range<usize>, &'a ScopeStackOp);
    fn next(&mut self) -> Option<Self::Item> {
        if self.index > self.ops.len() {
            return None;
        }

        // region extends up to next operation (ops[index]) or string end if there is none
        // note the next operation may be at, last_str_index, in which case the region is empty
        let next_str_i = if self.index == self.ops.len() {
            self.line.len()
        } else {
            self.ops[self.index].0
        };
        let range = self.last_str_index..next_str_i;
        self.last_str_index = next_str_i;

        // the first region covers everything before the first op, which may be empty
        let op = if self.index == 0 {
            &NOOP_OP
        } else {
            &self.ops[self.index - 1].1
        };

        self.index += 1;
        Some((range, op))
    }
}

/// A convenience wrapper over [`ScopeRangeIterator`] to return `&str`s directly.
///
/// To use, just keep your own [`ScopeStack`] and then `ScopeStack.apply(op)` the operation that is
/// yielded at the top of your `for` loop over this iterator. Now you have a substring of the line
/// and the scope stack for that token.
///
/// See the `synstats.rs` example for an example of using this iterator.
///
/// **Note:** This will often return empty regions, just `continue` after applying the op if you
/// don't want them.
///
/// [`ScopeStack`]: ../parsing/struct.ScopeStack.html
/// [`ScopeRangeIterator`]: ./struct.ScopeRangeIterator.html
#[derive(Debug)]
pub struct ScopeRegionIterator<'a> {
    range_iter: ScopeRangeIterator<'a>,
}

impl<'a> ScopeRegionIterator<'a> {
    pub fn new(ops: &'a [(usize, ScopeStackOp)], line: &'a str) -> ScopeRegionIterator<'a> {
        ScopeRegionIterator {
            range_iter: ScopeRangeIterator::new(ops, line),
        }
    }
}

impl<'a> Iterator for ScopeRegionIterator<'a> {
    type Item = (&'a str, &'a ScopeStackOp);
    fn next(&mut self) -> Option<Self::Item> {
        let (range, op) = self.range_iter.next()?;
        Some((&self.range_iter.line[range], op))
    }
}

// Every test here reads the default syntaxes.
#[cfg(all(test, feature = "default-syntaxes"))]
mod tests {
    use super::*;
    #[cfg(feature = "default-themes")]
    use crate::highlighting::ThemeSet;
    use crate::parsing::{ParseState, ScopeStack, SyntaxSet};
    use std::str::FromStr;

    #[cfg(all(feature = "default-syntaxes", feature = "default-themes"))]
    #[test]
    fn can_highlight_lines() {
        let ss = SyntaxSet::load_defaults_nonewlines();
        let ts = ThemeSet::load_defaults();
        let syntax = ss.find_syntax_by_extension("rs").unwrap();
        let mut h = HighlightLines::new(syntax, &ts.themes["base16-ocean.dark"]);
        let ranges = h
            .highlight_line("pub struct Wow { hi: u64 }", &ss)
            .expect("#[cfg(test)]");
        assert!(ranges.len() > 4);
    }

    #[cfg(all(feature = "default-syntaxes", feature = "default-themes"))]
    #[test]
    fn can_highlight_file() {
        let ss = SyntaxSet::load_defaults_nonewlines();
        let ts = ThemeSet::load_defaults();
        HighlightFile::new(
            "testdata/highlight_test.erb",
            &ss,
            &ts.themes["base16-ocean.dark"],
        )
        .unwrap();
    }

    #[cfg(feature = "default-syntaxes")]
    #[test]
    fn can_find_regions() {
        let ss = SyntaxSet::load_defaults_nonewlines();
        let mut state = ParseState::new(ss.find_syntax_by_extension("rb").unwrap());
        let line = "lol =5+2";
        let ops = state.parse_line(line, &ss).expect("#[cfg(test)]").ops;

        let mut stack = ScopeStack::new();
        let mut token_count = 0;
        for (s, op) in ScopeRegionIterator::new(&ops, line) {
            stack.apply(op).expect("#[cfg(test)]");
            if s.is_empty() {
                // in this case we don't care about blank tokens
                continue;
            }
            if token_count == 1 {
                assert_eq!(
                    stack,
                    ScopeStack::from_str("source.ruby keyword.operator.assignment.ruby").unwrap()
                );
                assert_eq!(s, "=");
            }
            token_count += 1;
            println!("{:?} {}", s, stack);
        }
        assert_eq!(token_count, 5);
    }

    #[cfg(feature = "default-syntaxes")]
    #[test]
    fn can_find_regions_with_trailing_newline() {
        let ss = SyntaxSet::load_defaults_newlines();
        let mut state = ParseState::new(ss.find_syntax_by_extension("rb").unwrap());
        let lines = ["# hello world\n", "lol=5+2\n"];
        let mut stack = ScopeStack::new();

        for line in lines.iter() {
            let ops = state.parse_line(line, &ss).expect("#[cfg(test)]").ops;
            println!("{:?}", ops);

            let mut iterated_ops: Vec<&ScopeStackOp> = Vec::new();
            for (_, op) in ScopeRegionIterator::new(&ops, line) {
                stack.apply(op).expect("#[cfg(test)]");
                iterated_ops.push(op);
                println!("{:?}", op);
            }

            let all_ops = ops.iter().map(|t| &t.1);
            assert_eq!(all_ops.count(), iterated_ops.len() - 1); // -1 because we want to ignore the NOOP
        }
    }

    #[cfg(all(feature = "default-syntaxes", feature = "default-themes"))]
    #[test]
    fn can_start_again_from_previous_state() {
        let ss = SyntaxSet::load_defaults_nonewlines();
        let ts = ThemeSet::load_defaults();
        let mut highlighter = HighlightLines::new(
            ss.find_syntax_by_extension("py").unwrap(),
            &ts.themes["base16-ocean.dark"],
        );

        let lines = ["\"\"\"", "def foo():", "\"\"\""];

        let highlighted_first_line = highlighter
            .highlight_line(lines[0], &ss)
            .expect("#[cfg(test)]");

        let (highlight_state, parse_state) = highlighter.state();

        let mut other_highlighter = HighlightLines::from_state(
            &ts.themes["base16-ocean.dark"],
            highlight_state,
            parse_state,
        );

        let highlighted_second_line = other_highlighter
            .highlight_line(lines[1], &ss)
            .expect("#[cfg(test)]");

        // Check that the second line is highlighted correctly (i.e. as a docstring)
        // using the first line's previous state
        assert!(highlighted_second_line.len() == 1);
        assert!(highlighted_second_line[0].0 == highlighted_first_line[0].0);
    }
}

#[cfg(all(test, feature = "yaml-load"))]
mod revised_tests {
    use super::*;
    use crate::highlighting::{Color, ScopeSelectors, StyleModifier, ThemeItem};
    use crate::parsing::revised_line_set;
    use std::str::FromStr;

    fn theme() -> Theme {
        let rule = |selector: &str, blue: u8| ThemeItem {
            scope: ScopeSelectors::from_str(selector).expect("#[cfg(test)]"),
            style: StyleModifier {
                foreground: Some(Color {
                    r: 0,
                    g: 0,
                    b: blue,
                    a: 255,
                }),
                background: None,
                font_style: None,
            },
        };
        Theme {
            scopes: vec![rule("meta.try", 1), rule("fallback.content", 2)],
            ..Theme::default()
        }
    }

    /// The branch line is taken back on the next, and the lines after it are
    /// drawn from the reading the syntax settled on, not the one it dropped.
    #[test]
    fn a_line_a_fail_takes_back_does_not_colour_the_lines_after_it() {
        let ss = revised_line_set();
        let theme = theme();
        let mut h = HighlightLines::new(&ss.syntaxes()[0], &theme);
        for line in ["TRY\n", "FAIL\n", "x\n"] {
            h.highlight_line(line, &ss).expect("#[cfg(test)]");
        }
        let (state, _) = h.state();
        assert_eq!(state.path, ScopeStack::from_str("source.revised").unwrap());
    }

    /// Lines come back only once settled, as the syntax settled them.
    #[test]
    fn final_lines_come_back_settled() {
        let ss = revised_line_set();
        let theme = theme();
        let mut h = HighlightLines::new(&ss.syntaxes()[0], &theme);
        assert_eq!(h.highlight_line_final("TRY\n", &ss).unwrap(), Vec::new());
        let lines = h.highlight_line_final("FAIL\n", &ss).unwrap();
        assert_eq!(
            lines.iter().map(|l| l.text.as_str()).collect::<Vec<_>>(),
            ["TRY\n", "FAIL\n"]
        );
        let blues: Vec<u8> = lines[0]
            .regions()
            .iter()
            .filter(|(_, text)| !text.trim().is_empty())
            .map(|(style, _)| style.foreground.b)
            .collect();
        assert_eq!(blues, [2], "{:?}", lines[0]);
        assert!(h.finish().is_empty());
    }

    /// A branch still open at the end of the text is read as it stands.
    #[test]
    fn finish_hands_back_what_is_still_held() {
        let ss = revised_line_set();
        let theme = theme();
        let mut h = HighlightLines::new(&ss.syntaxes()[0], &theme);
        assert!(h.highlight_line_final("TRY\n", &ss).unwrap().is_empty());
        let rest = h.finish();
        assert_eq!(rest.len(), 1);
        assert_eq!(rest[0].text, "TRY\n");
    }
}
