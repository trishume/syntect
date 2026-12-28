//! Rendering highlighted code as HTML+CSS
use crate::easy::{HighlightFile, HighlightLines};
use crate::escape::Escape;
use crate::highlighting::{Color, FontStyle, Style, Theme};
use crate::parsing::{
    lock_global_scope_repo, take_corrections, BasicScopeStackOp, Held, ParseState, Scope,
    ScopeStack, ScopeStackOp, SyntaxReference, SyntaxSet, CHILD,
};
use crate::util::LinesWithEndings;
use crate::Error;
use std::fmt::Write;

use std::io::BufRead;
use std::path::Path;

/// Output HTML for a line of code with `<span>` elements using class names
///
/// Because this has to keep track of open and closed `<span>` tags, it is a `struct` with
/// additional state.
///
/// There is a [`finalize()`] method that must be called in the end in order
/// to close all open `<span>` tags.
///
/// Note that because CSS classes have slightly different matching semantics
/// than Textmate themes, this may produce somewhat less accurate
/// highlighting than the other highlighting functions which directly use
/// inline colors as opposed to classes and a stylesheet.
///
/// [`finalize()`]: #method.finalize
///
/// # Example
///
/// ```
/// # #[cfg(feature = "default-syntaxes")]
/// # {
/// use syntect::html::{ClassedHTMLGenerator, ClassStyle};
/// use syntect::parsing::SyntaxSet;
/// use syntect::util::LinesWithEndings;
///
/// let current_code = r#"
/// x <- 5
/// y <- 6
/// x + y
/// "#;
///
/// let syntax_set = SyntaxSet::load_defaults_newlines();
/// let syntax = syntax_set.find_syntax_by_name("R").unwrap();
/// let mut html_generator = ClassedHTMLGenerator::new_with_class_style(syntax, &syntax_set, ClassStyle::Spaced);
/// for line in LinesWithEndings::from(current_code) {
///     html_generator.parse_html_for_line_which_includes_newline(line);
/// }
/// let output_html = html_generator.finalize();
/// # }
/// ```
///
/// A line a `branch_point` later reads differently is written again, so the
/// HTML [`finalize()`] returns is what the syntax settled on.
pub struct ClassedHTMLGenerator<'a> {
    syntax_set: &'a SyntaxSet,
    parse_state: ParseState,
    page: Page,
    /// The lines a `fail` on a later line may still revise.
    held: Vec<Held<Written>>,
}

/// The HTML written so far, and what writing the next line needs.
struct Page {
    html: String,
    scope_stack: ScopeStack,
    open_spans: isize,
    style: ClassStyle,
}

/// Where a held line's HTML starts, and what it was written from.
#[derive(Debug, Clone)]
struct Written {
    at: usize,
    scope_stack: ScopeStack,
    open_spans: isize,
}

impl Page {
    fn written(&self) -> Written {
        Written {
            at: self.html.len(),
            scope_stack: self.scope_stack.clone(),
            open_spans: self.open_spans,
        }
    }

    /// Takes the page back to where `written` was taken.
    fn rewind(&mut self, written: &Written) {
        self.html.truncate(written.at);
        self.scope_stack = written.scope_stack.clone();
        self.open_spans = written.open_spans;
    }

    fn write(&mut self, line: &str, ops: &[(usize, ScopeStackOp)]) -> Result<(), Error> {
        let (formatted_line, delta) =
            line_tokens_to_classed_spans(line, ops, self.style, &mut self.scope_stack)?;
        self.open_spans += delta;
        self.html.push_str(&formatted_line);
        Ok(())
    }
}

impl<'a> ClassedHTMLGenerator<'a> {
    /// Highlight past a pattern the regex engine cannot compile, as
    /// [`ParseState::ignore_bad_patterns`](crate::parsing::ParseState::ignore_bad_patterns)
    /// does, rather than fail the line (#564).
    pub fn ignore_bad_patterns(&mut self, ignore: bool) {
        self.parse_state.ignore_bad_patterns(ignore);
    }

    #[deprecated(since = "4.2.0", note = "Please use `new_with_class_style` instead")]
    pub fn new(
        syntax_reference: &'a SyntaxReference,
        syntax_set: &'a SyntaxSet,
    ) -> ClassedHTMLGenerator<'a> {
        Self::new_with_class_style(syntax_reference, syntax_set, ClassStyle::Spaced)
    }

    pub fn new_with_class_style(
        syntax_reference: &'a SyntaxReference,
        syntax_set: &'a SyntaxSet,
        style: ClassStyle,
    ) -> ClassedHTMLGenerator<'a> {
        ClassedHTMLGenerator {
            syntax_set,
            parse_state: ParseState::new(syntax_reference),
            page: Page {
                html: String::new(),
                scope_stack: ScopeStack::new(),
                open_spans: 0,
                style,
            },
            held: Vec::new(),
        }
    }

    /// Parse the line of code and update the internal HTML buffer with tagged HTML
    ///
    /// *Note:* This function requires `line` to include a newline at the end.
    ///
    /// # Errors
    ///
    /// If parsing the line fails, with the errors of [`ParseState::parse_line`](crate::parsing::ParseState::parse_line), or the ops it returns do not apply to the scope stack.
    pub fn parse_html_for_line_which_includes_newline(&mut self, line: &str) -> Result<(), Error> {
        let out = self.parse_state.parse_line(line, self.syntax_set)?;
        if let Some(from) = take_corrections(&mut self.held, out.replayed) {
            self.page.rewind(&self.held[from].before);
            for held in &mut self.held[from..] {
                held.before = self.page.written();
                self.page.write(&held.text, &held.ops)?;
            }
        }
        // Asked after the parse: the line a branch opens on is one it revises.
        if self.parse_state.is_speculative() {
            let before = self.page.written();
            self.page.write(line, &out.ops)?;
            self.held.push(Held {
                number: self.parse_state.line_number(),
                text: line.to_owned(),
                before,
                ops: out.ops,
            });
        } else {
            self.page.write(line, &out.ops)?;
        }
        let settled = self.parse_state.settled_of(&self.held);
        self.held.drain(..settled);
        Ok(())
    }

    /// Close all open `<span>` tags and return the finished HTML string
    pub fn finalize(mut self) -> String {
        for _ in 0..self.page.open_spans {
            self.page.html.push_str("</span>");
        }
        self.page.html
    }
}

#[deprecated(
    since = "4.2.0",
    note = "Please use `css_for_theme_with_class_style` instead."
)]
pub fn css_for_theme(theme: &Theme) -> String {
    css_for_theme_with_class_style(theme, ClassStyle::Spaced)
}

/// Create a complete CSS for a given theme. Can be used inline, or written to a CSS file.
pub fn css_for_theme_with_class_style(theme: &Theme, style: ClassStyle) -> String {
    let mut css = String::new();

    css.push_str("/*\n");
    let name = theme
        .name
        .clone()
        .unwrap_or_else(|| "unknown theme".to_string());
    css.push_str(&format!(" * theme \"{}\" generated by syntect\n", name));
    css.push_str(" */\n\n");

    match style {
        ClassStyle::Spaced => {
            css.push_str(".code {\n");
        }
        ClassStyle::SpacedPrefixed { prefix } => {
            let class = escape_css_identifier(&format!("{}code", prefix));
            css.push_str(&format!(".{} {{\n", class));
        }
    };
    if let Some(fgc) = theme.settings.foreground {
        write_css_declaration(&mut css, "color", fgc);
    }
    if let Some(bgc) = theme.settings.background {
        write_css_declaration(&mut css, "background-color", bgc);
    }
    css.push_str("}\n\n");

    for i in &theme.scopes {
        // One that matches nothing, or whatever has no class, is no CSS selector.
        let selectors = i.scope.selectors.iter().map(|s| s.extract_scopes());
        let mut written = 0;
        for scopes in selectors.filter(|scopes| !scopes.is_empty()) {
            if written > 0 {
                css.push_str(", ");
            }
            written += 1;
            for (at, k) in scopes.iter().enumerate() {
                if at > 0 {
                    css.push(' ');
                }
                // `>` is CSS's child combinator too, and nested spans are the stack.
                match *k == *CHILD {
                    true => css.push('>'),
                    false => scope_to_selector(&mut css, *k, style),
                }
            }
        }
        if written == 0 {
            continue;
        }
        css.push_str(" {\n");

        if let Some(fg) = i.style.foreground {
            write_css_declaration(&mut css, "color", fg);
        }

        if let Some(bg) = i.style.background {
            write_css_declaration(&mut css, "background-color", bg);
        }

        if let Some(fs) = i.style.font_style {
            if let Some(line) = underline_css(fs) {
                css.push_str(&format!("text-decoration: {line};\n"));
            }
            if fs.contains(FontStyle::BOLD) {
                css.push_str("font-weight: bold;\n");
            }
            if fs.contains(FontStyle::ITALIC) {
                css.push_str("font-style: italic;\n");
            }
        }
        css.push_str("}\n");
    }

    css
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
#[non_exhaustive]
pub enum ClassStyle {
    /// The classes are the atoms of the scope separated by spaces
    /// (e.g `source.php` becomes `source php`).
    /// This isn't that fast since it has to use the scope repository
    /// to look up scope names.
    Spaced,
    /// Like `Spaced`, but the given prefix will be prepended to all
    /// classes. This is useful to prevent class name collisions, and
    /// can ensure that the theme's CSS applies precisely to syntect's
    /// output.
    ///
    /// The prefix must be a valid CSS class name. To help ennforce
    /// this invariant and prevent accidental foot-shooting, it must
    /// be statically known. (If this requirement is onerous, please
    /// file an issue; the HTML generator can also be forked
    /// separately from the rest of syntect, as it only uses the
    /// public API.)
    SpacedPrefixed { prefix: &'static str },
}

fn scope_to_classes(s: &mut String, scope: Scope, style: ClassStyle) {
    let repo = lock_global_scope_repo();
    for i in 0..(scope.len()) {
        let atom = scope.atom_at(i as usize);
        let atom_s = repo.atom_str(atom);
        if i != 0 {
            s.push(' ')
        }
        match style {
            ClassStyle::Spaced => {}
            ClassStyle::SpacedPrefixed { prefix } => {
                s.push_str(prefix);
            }
        }
        s.push_str(atom_s);
    }
}

fn scope_to_selector(s: &mut String, scope: Scope, style: ClassStyle) {
    let repo = lock_global_scope_repo();
    for i in 0..(scope.len()) {
        let atom = scope.atom_at(i as usize);
        let atom_s = repo.atom_str(atom);
        s.push('.');
        let mut class = String::new();
        match style {
            ClassStyle::Spaced => {}
            ClassStyle::SpacedPrefixed { prefix } => {
                class.push_str(prefix);
            }
        }
        class.push_str(atom_s);
        s.push_str(&escape_css_identifier(&class));
    }
}

/// Escape special characters in a CSS identifier.
///
/// See <https://www.w3.org/International/questions/qa-escapes#css_identifiers>.
fn escape_css_identifier(identifier: &str) -> String {
    identifier.char_indices().fold(
        String::with_capacity(identifier.len()),
        |mut output, (i, c)| {
            if c.is_ascii_alphabetic() || c == '-' || c == '_' || (i > 0 && c.is_ascii_digit()) {
                output.push(c);
            } else {
                output.push_str(&format!("\\{:x} ", c as u32));
            }
            output
        },
    )
}

/// Convenience method that combines `start_highlighted_html_snippet`, `styled_line_to_highlighted_html`
/// and `HighlightLines` from `syntect::easy` to create a full highlighted HTML snippet for
/// a string (which can contain many lines).
///
/// # Errors
///
/// If parsing or highlighting a line fails, as [`HighlightLines::highlight_line`](crate::easy::HighlightLines::highlight_line) does.
pub fn highlighted_html_for_string(
    s: &str,
    ss: &SyntaxSet,
    syntax: &SyntaxReference,
    theme: &Theme,
) -> Result<String, Error> {
    let mut highlighter = HighlightLines::new(syntax, theme);
    let (mut output, bg) = start_highlighted_html_snippet(theme);

    for line in LinesWithEndings::from(s) {
        let regions = highlighter.highlight_line(line, ss)?;
        append_highlighted_html_for_styled_line(
            &regions[..],
            IncludeBackground::IfDifferent(bg),
            &mut output,
        )?;
    }
    output.push_str("</pre>\n");
    Ok(output)
}

/// Convenience method that combines `start_highlighted_html_snippet`, `styled_line_to_highlighted_html`
/// and `HighlightFile` from `syntect::easy` to create a full highlighted HTML snippet for
/// a file.
///
/// # Errors
///
/// An I/O error if the file cannot be read, and the errors of [`highlighted_html_for_string`] for its lines.
pub fn highlighted_html_for_file<P: AsRef<Path>>(
    path: P,
    ss: &SyntaxSet,
    theme: &Theme,
) -> Result<String, Error> {
    let mut highlighter = HighlightFile::new(path, ss, theme)?;
    let (mut output, bg) = start_highlighted_html_snippet(theme);

    let mut line = String::new();
    while highlighter.reader.read_line(&mut line)? > 0 {
        {
            let regions = highlighter.highlight_lines.highlight_line(&line, ss)?;
            append_highlighted_html_for_styled_line(
                &regions[..],
                IncludeBackground::IfDifferent(bg),
                &mut output,
            )?;
        }
        line.clear();
    }
    output.push_str("</pre>\n");
    Ok(output)
}

/// Output HTML for a line of code with `<span>` elements
/// specifying classes for each token. The span elements are nested
/// like the scope stack and the scopes are mapped to classes based
/// on the `ClassStyle` (see it's docs).
///
/// See `ClassedHTMLGenerator` for a more convenient wrapper, this is the advanced
/// version of the function that gives more control over the parsing flow.
///
/// For this to work correctly you must concatenate all the lines in a `<pre>`
/// tag since some span tags opened on a line may not be closed on that line
/// and later lines may close tags from previous lines.
///
/// Returns the HTML string and the number of `<span>` tags opened
/// (negative for closed). So that you can emit the correct number of closing
/// tags at the end.
///
/// # Errors
///
/// `Error::ScopeError` if `ops` do not apply to `stack`, such as a `Restore` with nothing cleared.
pub fn line_tokens_to_classed_spans(
    line: &str,
    ops: &[(usize, ScopeStackOp)],
    style: ClassStyle,
    stack: &mut ScopeStack,
) -> Result<(String, isize), Error> {
    let mut s = String::with_capacity(line.len() + ops.len() * 8); // a guess
    let mut cur_index = 0;
    let mut span_delta = 0;

    // check and skip emty inner <span> tags
    let mut span_empty = false;
    let mut span_start = 0;

    for &(i, ref op) in ops {
        if i > cur_index {
            span_empty = false;
            write!(s, "{}", Escape(&line[cur_index..i]))?;
            cur_index = i
        }
        stack.apply_with_hook(op, |basic_op, _| match basic_op {
            BasicScopeStackOp::Push(scope) => {
                span_start = s.len();
                span_empty = true;
                s.push_str("<span class=\"");
                scope_to_classes(&mut s, scope, style);
                s.push_str("\">");
                span_delta += 1;
            }
            BasicScopeStackOp::Pop => {
                if !span_empty {
                    s.push_str("</span>");
                } else {
                    s.truncate(span_start);
                }
                span_delta -= 1;
                span_empty = false;
            }
        })?;
    }
    write!(s, "{}", Escape(&line[cur_index..line.len()]))?;
    Ok((s, span_delta))
}

/// Preserved for compatibility, always use `line_tokens_to_classed_spans`
/// and keep a `ScopeStack` between lines for correct highlighting that won't
/// sometimes crash.
#[deprecated(
    since = "4.6.0",
    note = "Use `line_tokens_to_classed_spans` instead, this can panic and highlight incorrectly"
)]
pub fn tokens_to_classed_spans(
    line: &str,
    ops: &[(usize, ScopeStackOp)],
    style: ClassStyle,
) -> (String, isize) {
    line_tokens_to_classed_spans(line, ops, style, &mut ScopeStack::new()).expect(
        "Use `line_tokens_to_classed_spans` instead, this can panic and highlight incorrectly",
    )
}

#[deprecated(
    since = "3.1.0",
    note = "Use `line_tokens_to_classed_spans` instead to avoid incorrect highlighting and panics"
)]
pub fn tokens_to_classed_html(
    line: &str,
    ops: &[(usize, ScopeStackOp)],
    style: ClassStyle,
) -> String {
    line_tokens_to_classed_spans(line, ops, style, &mut ScopeStack::new())
        .expect(
            "Use `line_tokens_to_classed_spans` instead to avoid incorrect highlighting and panics",
        )
        .0
}

/// Determines how background color attributes are generated
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum IncludeBackground {
    /// Don't include `background-color`, for performance or so that you can use your own background.
    No,
    /// Set background color attributes on every node
    Yes,
    /// Only set the `background-color` if it is different than the default (presumably set on a parent element)
    IfDifferent(Color),
}

/// The CSS `text-decoration` for a font style's underline, if it has one.
fn underline_css(style: FontStyle) -> Option<&'static str> {
    if style.contains(FontStyle::SQUIGGLY_UNDERLINE) {
        Some("underline wavy")
    } else if style.contains(FontStyle::STIPPLED_UNDERLINE) {
        Some("underline dotted")
    } else if style.contains(FontStyle::UNDERLINE) {
        Some("underline")
    } else {
        None
    }
}

fn write_css_color(s: &mut String, c: Color) {
    if c.a != 0xFF {
        write!(s, "#{:02x}{:02x}{:02x}{:02x}", c.r, c.g, c.b, c.a).unwrap();
    } else {
        write!(s, "#{:02x}{:02x}{:02x}", c.r, c.g, c.b).unwrap();
    }
}

fn write_css_declaration(css: &mut String, property: &str, color: Color) {
    write!(css, " {property}: ").unwrap();
    write_css_color(css, color);
    css.push_str(";\n");
}

/// Output HTML for a line of code with `<span>` elements using inline
/// `style` attributes to set the correct font attributes.
/// The `bg` attribute determines if the spans will have the `background-color`
/// attribute set. See the `IncludeBackground` enum's docs.
///
/// The lines returned don't include a newline at the end.
/// # Examples
///
/// ```
/// # #[cfg(all(feature = "default-syntaxes", feature = "default-themes"))]
/// # {
/// use syntect::easy::HighlightLines;
/// use syntect::parsing::SyntaxSet;
/// use syntect::highlighting::{ThemeSet, Style};
/// use syntect::html::{styled_line_to_highlighted_html, IncludeBackground};
///
/// // Load these once at the start of your program
/// let ps = SyntaxSet::load_defaults_newlines();
/// let ts = ThemeSet::load_defaults();
///
/// let syntax = ps.find_syntax_by_name("Ruby").unwrap();
/// let mut h = HighlightLines::new(syntax, &ts.themes["base16-ocean.dark"]);
/// let regions = h.highlight_line("5", &ps).unwrap();
/// let html = styled_line_to_highlighted_html(&regions[..], IncludeBackground::No).unwrap();
/// assert_eq!(html, "<span style=\"color:#d08770;\">5</span>");
/// # }
/// ```
///
/// # Errors
///
/// Only if formatting into the string fails, which writing to a `String` does not.
pub fn styled_line_to_highlighted_html(
    v: &[(Style, &str)],
    bg: IncludeBackground,
) -> Result<String, Error> {
    let mut s: String = String::new();
    append_highlighted_html_for_styled_line(v, bg, &mut s)?;
    Ok(s)
}

/// Like `styled_line_to_highlighted_html` but appends to a `String` for increased efficiency.
/// In fact `styled_line_to_highlighted_html` is just a wrapper around this function.
///
/// # Errors
///
/// Only if formatting into the string fails, which writing to a `String` does not.
pub fn append_highlighted_html_for_styled_line(
    v: &[(Style, &str)],
    bg: IncludeBackground,
    s: &mut String,
) -> Result<(), Error> {
    let mut prev_style: Option<&Style> = None;
    for &(ref style, text) in v.iter() {
        let unify_style = if let Some(ps) = prev_style {
            style == ps || (style.background == ps.background && text.trim().is_empty())
        } else {
            false
        };
        if unify_style {
            write!(s, "{}", Escape(text))?;
        } else {
            if prev_style.is_some() {
                write!(s, "</span>")?;
            }
            prev_style = Some(style);
            write!(s, "<span style=\"")?;
            let include_bg = match bg {
                IncludeBackground::Yes => true,
                IncludeBackground::No => false,
                IncludeBackground::IfDifferent(c) => style.background != c,
            };
            if include_bg {
                write!(s, "background-color:")?;
                write_css_color(s, style.background);
                write!(s, ";")?;
            }
            if let Some(line) = underline_css(style.font_style) {
                write!(s, "text-decoration:{line};")?;
            }
            if style.font_style.contains(FontStyle::BOLD) {
                write!(s, "font-weight:bold;")?;
            }
            if style.font_style.contains(FontStyle::ITALIC) {
                write!(s, "font-style:italic;")?;
            }
            write!(s, "color:")?;
            write_css_color(s, style.foreground);
            write!(s, ";\">{}", Escape(text))?;
        }
    }
    if prev_style.is_some() {
        write!(s, "</span>")?;
    }

    Ok(())
}

/// Returns a `<pre style="...">\n` tag with the correct background color for the given theme.
/// This is for if you want to roll your own HTML output, you probably just want to use
/// `highlighted_html_for_string`.
///
/// If you don't care about the background color you can just prefix the lines from
/// `styled_line_to_highlighted_html` with a `<pre>`. This is meant to be used with
/// `IncludeBackground::IfDifferent`.
///
/// As of `v3.0` this method also returns the background color to be passed to `IfDifferent`.
///
/// You're responsible for creating the string `</pre>` to close this, I'm not gonna provide a
/// helper for that :-)
pub fn start_highlighted_html_snippet(t: &Theme) -> (String, Color) {
    let c = t.settings.background.unwrap_or(Color::WHITE);
    (
        format!(
            "<pre style=\"background-color:#{:02x}{:02x}{:02x};\">\n",
            c.r, c.g, c.b
        ),
        c,
    )
}

#[cfg(all(feature = "default-syntaxes", feature = "default-themes",))]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::highlighting::{HighlightIterator, HighlightState, Highlighter, Style, ThemeSet};
    use crate::parsing::{ParseState, ScopeStack, SyntaxDefinition, SyntaxSet, SyntaxSetBuilder};
    use crate::util::LinesWithEndings;
    #[test]
    fn tokens() {
        let ss = SyntaxSet::load_defaults_newlines();
        let syntax = ss.find_syntax_by_name("Markdown").unwrap();
        let mut state = ParseState::new(syntax);
        let line = "[w](t.co) *hi* **five**";
        let ops = state.parse_line(line, &ss).expect("#[cfg(test)]").ops;
        let mut stack = ScopeStack::new();

        // use util::debug_print_ops;
        // debug_print_ops(line, &ops);

        let (html, _) =
            line_tokens_to_classed_spans(line, &ops[..], ClassStyle::Spaced, &mut stack)
                .expect("#[cfg(test)]");
        println!("{}", html);
        assert_eq!(html, include_str!("../testdata/test2.html").trim_end());

        let ts = ThemeSet::load_defaults();
        let highlighter = Highlighter::new(&ts.themes["InspiredGitHub"]);
        let mut highlight_state = HighlightState::new(&highlighter, ScopeStack::new());
        let iter = HighlightIterator::new(&mut highlight_state, &ops[..], line, &highlighter);
        let regions: Vec<(Style, &str)> = iter.collect();

        let html2 = styled_line_to_highlighted_html(&regions[..], IncludeBackground::Yes)
            .expect("#[cfg(test)]");
        println!("{}", html2);
        assert_eq!(html2, include_str!("../testdata/test1.html").trim_end());
    }

    #[test]
    fn strings() {
        let ss = SyntaxSet::load_defaults_newlines();
        let ts = ThemeSet::load_defaults();
        let s = include_str!("../testdata/highlight_test.erb");
        let syntax = ss.find_syntax_by_extension("erb").unwrap();
        let html = highlighted_html_for_string(s, &ss, syntax, &ts.themes["base16-ocean.dark"])
            .expect("#[cfg(test)]");
        // println!("{}", html);
        assert_eq!(html, include_str!("../testdata/test3.html"));
        let html2 = highlighted_html_for_file(
            "testdata/highlight_test.erb",
            &ss,
            &ts.themes["base16-ocean.dark"],
        )
        .unwrap();
        assert_eq!(html2, html);

        // YAML is a tricky syntax and InspiredGitHub is a fancy theme, this is basically an integration test
        let html3 = highlighted_html_for_file(
            "testdata/Packages/Rust/Cargo.sublime-syntax",
            &ss,
            &ts.themes["InspiredGitHub"],
        )
        .unwrap();
        println!("{}", html3);
        assert_eq!(html3, include_str!("../testdata/test4.html"));
    }

    #[test]
    fn tricky_test_syntax() {
        // This syntax I wrote tests edge cases of prototypes
        // I verified the output HTML against what ST3 does with the same syntax and file
        let mut builder = SyntaxSetBuilder::new();
        builder.add_from_folder("testdata").unwrap();
        let ss = builder.build();
        let ts = ThemeSet::load_defaults();
        let html = highlighted_html_for_file(
            "testdata/testing-syntax.testsyntax",
            &ss,
            &ts.themes["base16-ocean.dark"],
        )
        .unwrap();
        println!("{}", html);
        assert_eq!(html, include_str!("../testdata/test5.html"));
    }

    #[test]
    fn test_classed_html_generator_doesnt_panic() {
        let current_code = "{\n    \"headers\": [\"Number\", \"Title\"],\n    \"records\": [\n        [\"1\", \"Gutenberg\"],\n        [\"2\", \"Printing\"]\n    ],\n}\n";
        let syntax_def =
            SyntaxDefinition::load_from_str(include_str!("../testdata/JSON.sublime-syntax"), None)
                .unwrap();
        let mut syntax_set_builder = SyntaxSetBuilder::new();
        syntax_set_builder.add(syntax_def);
        let syntax_set = syntax_set_builder.build();
        let syntax = syntax_set.find_syntax_by_name("JSON").unwrap();

        let mut html_generator =
            ClassedHTMLGenerator::new_with_class_style(syntax, &syntax_set, ClassStyle::Spaced);
        for line in LinesWithEndings::from(current_code) {
            html_generator
                .parse_html_for_line_which_includes_newline(line)
                .expect("#[cfg(test)]");
        }
        html_generator.finalize();
    }

    #[test]
    fn test_classed_html_generator() {
        let current_code = "x + y\n";
        let syntax_set = SyntaxSet::load_defaults_newlines();
        let syntax = syntax_set.find_syntax_by_name("R").unwrap();

        let mut html_generator =
            ClassedHTMLGenerator::new_with_class_style(syntax, &syntax_set, ClassStyle::Spaced);
        for line in LinesWithEndings::from(current_code) {
            html_generator
                .parse_html_for_line_which_includes_newline(line)
                .expect("#[cfg(test)]");
        }
        let html = html_generator.finalize();
        assert_eq!(html, "<span class=\"source r\">x <span class=\"keyword operator arithmetic r\">+</span> y\n</span>");
    }

    #[test]
    fn test_classed_html_generator_prefixed() {
        let current_code = "x + y\n";
        let syntax_set = SyntaxSet::load_defaults_newlines();
        let syntax = syntax_set.find_syntax_by_name("R").unwrap();
        let mut html_generator = ClassedHTMLGenerator::new_with_class_style(
            syntax,
            &syntax_set,
            ClassStyle::SpacedPrefixed { prefix: "foo-" },
        );
        for line in LinesWithEndings::from(current_code) {
            html_generator
                .parse_html_for_line_which_includes_newline(line)
                .expect("#[cfg(test)]");
        }
        let html = html_generator.finalize();
        assert_eq!(html, "<span class=\"foo-source foo-r\">x <span class=\"foo-keyword foo-operator foo-arithmetic foo-r\">+</span> y\n</span>");
    }

    #[test]
    fn test_classed_html_generator_no_empty_span() {
        let code = "// Rust source
fn main() {
    println!(\"Hello World!\");
}
";
        let syntax_set = SyntaxSet::load_defaults_newlines();
        let syntax = syntax_set.find_syntax_by_extension("rs").unwrap();
        let mut html_generator =
            ClassedHTMLGenerator::new_with_class_style(syntax, &syntax_set, ClassStyle::Spaced);
        for line in LinesWithEndings::from(code) {
            html_generator
                .parse_html_for_line_which_includes_newline(line)
                .expect("#[cfg(test)]");
        }
        let html = html_generator.finalize();
        assert_eq!(html, "<span class=\"source rust\"><span class=\"comment line double-slash rust\"><span class=\"punctuation definition comment rust\">//</span> Rust source\n</span><span class=\"meta function rust\"><span class=\"keyword declaration function rust\">fn</span> <span class=\"entity name function rust\">main</span></span><span class=\"meta function rust\"><span class=\"meta function parameters rust\"><span class=\"punctuation section parameters begin rust\">(</span></span><span class=\"meta function rust\"><span class=\"meta function parameters rust\"><span class=\"punctuation section parameters end rust\">)</span></span></span></span><span class=\"meta function rust\"> <span class=\"meta function rust\"><span class=\"meta block rust\"><span class=\"punctuation section block begin rust\">{</span></span></span></span><span class=\"meta function rust\"><span class=\"meta block rust\">\n    <span class=\"support macro rust\">println!</span><span class=\"meta group rust\"><span class=\"punctuation section group begin rust\">(</span></span><span class=\"meta group rust\"><span class=\"string quoted double rust\"><span class=\"punctuation definition string begin rust\">&quot;</span>Hello World!<span class=\"punctuation definition string end rust\">&quot;</span></span></span><span class=\"meta group rust\"><span class=\"punctuation section group end rust\">)</span></span><span class=\"punctuation terminator rust\">;</span>\n<span class=\"punctuation section block end rust\">}</span></span></span>\n</span>");
    }

    #[test]
    fn test_escape_css_identifier() {
        assert_eq!(&escape_css_identifier("abc"), "abc");
        assert_eq!(&escape_css_identifier("123"), "\\31 23");
        assert_eq!(&escape_css_identifier("c++"), "c\\2b \\2b ");
    }

    /// See issue [syntect#308](<https://github.com/trishume/syntect/issues/308>).
    #[test]
    fn test_css_for_theme_with_class_style_issue_308() {
        let theme_set = ThemeSet::load_defaults();
        let theme = theme_set.themes.get("Solarized (dark)").unwrap();
        let css = css_for_theme_with_class_style(theme, ClassStyle::Spaced);
        assert!(!css.contains(".c++"));
        assert!(css.contains(".c\\2b \\2b "));
    }

    #[test]
    fn test_css_for_theme_skips_empty_selectors() {
        use crate::highlighting::{ScopeSelectors, StyleModifier, ThemeItem};
        use std::str::FromStr;

        let item = |scope: &str, foreground: Color| ThemeItem {
            scope: ScopeSelectors::from_str(scope).unwrap(),
            style: StyleModifier {
                foreground: Some(foreground),
                background: None,
                font_style: None,
            },
            selection_foreground: None,
        };
        let theme = Theme {
            scopes: vec![
                item("keyword", Color::BLACK),
                // a trailing comma leaves an empty selector behind
                item("comment, ", Color::WHITE),
                item("", Color::WHITE),
                item("string", Color::BLACK),
            ],
            ..Theme::default()
        };

        let css = css_for_theme_with_class_style(&theme, ClassStyle::Spaced);
        let rules = css.split_once(".code {\n}\n\n").unwrap().1;
        assert_eq!(
            rules,
            ".keyword {\n color: #000000;\n}\n\
             .comment {\n color: #ffffff;\n}\n\
             .string {\n color: #000000;\n}\n"
        );
    }
}

#[cfg(all(test, feature = "yaml-load"))]
mod revised_tests {
    use super::*;
    use crate::parsing::revised_line_set;

    /// A line a `fail` takes back is written again, and the HTML is what
    /// the syntax settled on: every span closed, none of the dropped reading.
    #[test]
    fn a_line_a_fail_takes_back_is_written_again() {
        let ss = revised_line_set();
        {
            let mut h = ClassedHTMLGenerator::new_with_class_style(
                &ss.syntaxes()[0],
                &ss,
                ClassStyle::Spaced,
            );
            for line in ["TRY\n", "FAIL\n", "x\n"] {
                h.parse_html_for_line_which_includes_newline(line).unwrap();
            }
            let html = h.finalize();
            assert!(html.contains("fallback content"), "{html}");
            assert!(!html.contains("meta try"), "{html}");
            assert_eq!(
                html.matches("<span").count(),
                html.matches("</span>").count(),
                "{html}"
            );
            assert!(
                html.starts_with("<span class=\"source revised\">"),
                "{html}"
            );
            assert_eq!(html.matches("source revised").count(), 1, "{html}");
        }
    }
}

#[cfg(test)]
mod child_css_tests {
    use super::*;
    use crate::highlighting::{ScopeSelectors, StyleModifier, ThemeItem};
    use std::str::FromStr;

    /// `>` in a theme's selector is CSS's child combinator, which is what nested
    /// spans make of a scope directly inside another.
    #[test]
    fn the_child_operator_is_written_as_the_css_combinator() {
        let theme = Theme {
            scopes: vec![ThemeItem {
                scope: ScopeSelectors::from_str("meta.block>keyword").unwrap(),
                style: StyleModifier {
                    foreground: Some(Color::BLACK),
                    background: None,
                    font_style: None,
                },
                selection_foreground: None,
            }],
            ..Theme::default()
        };
        let css = css_for_theme_with_class_style(&theme, ClassStyle::Spaced);
        assert!(css.contains(".meta.block > .keyword {"), "{css}");
    }

    /// Sublime Text reads a group never closed as matching nothing, and the
    /// empty selector as matching all: neither is a CSS selector, and the rules
    /// round them are still whole.
    #[test]
    fn a_rule_css_cannot_select_is_left_out() {
        let rule = |selectors: &str| ThemeItem {
            scope: ScopeSelectors::from_str(selectors).unwrap(),
            style: StyleModifier {
                foreground: Some(Color {
                    r: 1,
                    g: 2,
                    b: 3,
                    a: 0x80,
                }),
                ..StyleModifier::default()
            },
            selection_foreground: None,
        };
        let theme = Theme {
            scopes: vec![
                rule("string"),
                rule("(a"),
                rule(""),
                rule("comment, , keyword"),
            ],
            ..Theme::default()
        };
        let css = css_for_theme_with_class_style(&theme, ClassStyle::Spaced);
        let rules = css.split_once(".code {\n}\n\n").unwrap().1;
        assert_eq!(
            rules,
            ".string {\n color: #01020380;\n}\n.comment, .keyword {\n color: #01020380;\n}\n"
        );
    }
}
