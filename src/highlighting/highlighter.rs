//! Iterators and data structures for transforming parsing information into styled text.

// Code based on https://github.com/defuz/sublimate/blob/master/src/core/syntax/highlighter.rs
// released under the MIT license by @defuz

use std::iter::Iterator;
use std::ops::Range;

use super::selector::SelectorIndex;
use super::style::{Color, FontStyle, Style, StyleModifier};
use super::theme::Theme;
use crate::parsing::{atoms_at, BasicScopeStackOp, MatchPower, Scope, ScopeStack, ScopeStackOp};

/// Basically a wrapper around a [`Theme`] preparing it to be used for highlighting.
///
/// This is part of the API to preserve the possibility of caching matches of the
/// selectors of the theme on various scope paths or setting up some kind of
/// accelerator structure.
///
/// So for now this does very little but eventually if you keep it around between
/// highlighting runs it will preserve its cache.
///
/// [`Theme`]: struct.Theme.html
#[derive(Debug)]
pub struct Highlighter<'a> {
    theme: &'a Theme,
    /// The theme's selectors, filed by first atom when they are one scope:
    /// in most themes that is the majority, hence the usefulness.
    index: SelectorIndex<StyleModifier>,
}

/// Keeps a stack of scopes and styles as state between highlighting different lines.
///
/// If you are highlighting an entire file you create one of these at the start and use it
/// all the way to the end.
///
/// # Caching
///
/// One reason this is exposed is that since it implements `Clone` you can actually cache these
/// (probably along with a [`ParseState`]) and only re-start highlighting from the point of a
/// change. You could also do something fancy like only highlight a bit past the end of a user's
/// screen and resume highlighting when they scroll down on large files.
///
/// Alternatively you can save space by caching only the `path` field of this struct then re-create
/// the `HighlightState` when needed by passing that stack as the `initial_stack` parameter to the
/// [`new`] method. This takes less space but a small amount of time to re-create the style stack.
///
/// **Note:** Caching is for advanced users who have tons of time to maximize performance or want to
/// do so eventually. It is not recommended that you try caching the first time you implement
/// highlighting.
///
/// [`ParseState`]: ../parsing/struct.ParseState.html
/// [`new`]: #method.new
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HighlightState {
    styles: Vec<Style>,
    single_caches: Vec<ScoredStyle>,
    /// What the selectors of more than one scope give at each depth, apart
    /// from the others': most scopes pushed leave it as it was.
    multi_caches: Vec<ScoredStyle>,
    pub path: ScopeStack,
}

/// Highlights a line of parsed code given a [`HighlightState`] and line of changes from the parser.
///
/// Yields the [`Style`], the text and well as the `Range` of the text in the source string.
///
/// It splits a line of text into different pieces each with a [`Style`]
///
/// [`HighlightState`]: struct.HighlightState.html
/// [`Style`]: struct.Style.html
#[derive(Debug)]
pub struct RangedHighlightIterator<'a, 'b> {
    index: usize,
    pos: usize,
    changes: &'a [(usize, ScopeStackOp)],
    text: &'b str,
    highlighter: &'a Highlighter<'a>,
    state: &'a mut HighlightState,
}

/// Highlights a line of parsed code given a [`HighlightState`] and line of changes from the parser.
///
/// This is a backwards compatible shim on top of the [`RangedHighlightIterator`] which only
/// yields the [`Style`] and the text of the token, not the range.
///
/// It splits a line of text into different pieces each with a [`Style`].
///
/// [`HighlightState`]: struct.HighlightState.html
/// [`RangedHighlightIterator`]: struct.RangedHighlightIterator.html
/// [`Style`]: struct.Style.html
#[derive(Debug)]
pub struct HighlightIterator<'a, 'b> {
    ranged_iterator: RangedHighlightIterator<'a, 'b>,
}

impl HighlightState {
    /// Note that the [`Highlighter`] is not stored; it is used to construct the initial stack
    /// of styles.
    ///
    /// Most of the time you'll want to pass an empty stack as `initial_stack`, but see the docs for
    /// [`HighlightState`] for a discussion of advanced caching use cases.
    ///
    /// [`Highlighter`]: struct.Highlighter.html
    /// [`HighlightState`]: struct.HighlightState.html
    pub fn new(highlighter: &Highlighter<'_>, initial_stack: ScopeStack) -> HighlightState {
        let mut styles = vec![highlighter.get_default()];
        let mut single_caches = vec![ScoredStyle::from_style(styles[0])];
        let mut multi_caches = vec![highlighter.multis(&[])];
        for i in 0..initial_stack.len() {
            let prefix = initial_stack.bottom_n(i + 1);
            let single = highlighter.update_single_cache_for_push(&single_caches[i], prefix);
            let multi = highlighter.update_multi_cache_for_push(&multi_caches[i], prefix);
            styles.push(single.with(&multi).to_style());
            single_caches.push(single);
            multi_caches.push(multi);
        }

        HighlightState {
            styles,
            single_caches,
            multi_caches,
            path: initial_stack,
        }
    }
}

impl<'a, 'b> RangedHighlightIterator<'a, 'b> {
    pub fn new(
        state: &'a mut HighlightState,
        changes: &'a [(usize, ScopeStackOp)],
        text: &'b str,
        highlighter: &'a Highlighter<'_>,
    ) -> RangedHighlightIterator<'a, 'b> {
        RangedHighlightIterator {
            index: 0,
            pos: 0,
            changes,
            text,
            highlighter,
            state,
        }
    }
}

impl<'b> Iterator for RangedHighlightIterator<'_, 'b> {
    type Item = (Style, &'b str, Range<usize>);

    /// Yields the next token of text and the associated `Style` to render that text with.
    /// the concatenation of the strings in each token will make the original string.
    fn next(&mut self) -> Option<(Style, &'b str, Range<usize>)> {
        if self.pos == self.text.len() && self.index >= self.changes.len() {
            return None;
        }
        let (end, command) = if self.index < self.changes.len() {
            self.changes[self.index].clone()
        } else {
            (self.text.len(), ScopeStackOp::Noop)
        };
        // println!("{} - {:?}   {}:{}", self.index, self.pos, self.state.path.len(), self.state.styles.len());
        let style = *self.state.styles.last().unwrap_or(&Style::default());
        let text = &self.text[self.pos..end];
        let range = Range {
            start: self.pos,
            end,
        };
        {
            // closures mess with the borrow checker's ability to see different struct fields
            let m_path = &mut self.state.path;
            let m_styles = &mut self.state.styles;
            let m_caches = &mut self.state.single_caches;
            let m_multis = &mut self.state.multi_caches;
            let highlighter = &self.highlighter;
            m_path
                .apply_with_hook(&command, |op, cur_stack| {
                    // println!("{:?} - {:?}", op, cur_stack);
                    match op {
                        BasicScopeStackOp::Push(_) => {
                            // we can push multiple times so this might have changed
                            let new_cache = {
                                if let Some(prev_cache) = m_caches.last() {
                                    highlighter.update_single_cache_for_push(prev_cache, cur_stack)
                                } else {
                                    highlighter.update_single_cache_for_push(
                                        &ScoredStyle::from_style(highlighter.get_default()),
                                        cur_stack,
                                    )
                                }
                            };
                            let new_multi = match m_multis.last() {
                                Some(prev) => {
                                    highlighter.update_multi_cache_for_push(prev, cur_stack)
                                }
                                None => highlighter.multis(cur_stack),
                            };
                            m_styles.push(new_cache.with(&new_multi).to_style());
                            m_caches.push(new_cache);
                            m_multis.push(new_multi);
                        }
                        BasicScopeStackOp::Pop => {
                            m_styles.pop();
                            m_caches.pop();
                            m_multis.pop();
                        }
                    }
                })
                .ok()?;
        }
        self.pos = end;
        self.index += 1;
        if text.is_empty() {
            self.next()
        } else {
            Some((style, text, range))
        }
    }
}
impl<'a, 'b> HighlightIterator<'a, 'b> {
    pub fn new(
        state: &'a mut HighlightState,
        changes: &'a [(usize, ScopeStackOp)],
        text: &'b str,
        highlighter: &'a Highlighter<'_>,
    ) -> HighlightIterator<'a, 'b> {
        HighlightIterator {
            ranged_iterator: RangedHighlightIterator {
                index: 0,
                pos: 0,
                changes,
                text,
                highlighter,
                state,
            },
        }
    }
}

impl<'b> Iterator for HighlightIterator<'_, 'b> {
    type Item = (Style, &'b str);

    /// Yields the next token of text and the associated `Style` to render that text with.
    /// the concatenation of the strings in each token will make the original string.
    fn next(&mut self) -> Option<(Style, &'b str)> {
        self.ranged_iterator.next().map(|e| (e.0, e.1))
    }
}

/// Each part of a style with the rank of the rule that gave it: the rule's
/// score, then its place in the theme, since of two equal scores the later
/// rule wins, as in Sublime Text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScoredStyle {
    pub foreground: (MatchPower, u32, Color),
    pub background: (MatchPower, u32, Color),
    pub font_style: (MatchPower, u32, FontStyle),
}

#[inline]
fn update_scored<T: Clone>(
    scored: &mut (MatchPower, u32, T),
    update: &Option<T>,
    (score, rule): (MatchPower, u32),
) {
    // On the floats: `MatchPower`'s `Ord` unwraps, which this loop is too hot for.
    if score.0 > scored.0 .0 || (score.0 == scored.0 .0 && rule > scored.1) {
        if let Some(u) = update {
            *scored = (score, rule, u.clone());
        }
    }
}

impl ScoredStyle {
    fn apply(&mut self, other: &StyleModifier, rank: (MatchPower, u32)) {
        update_scored(&mut self.foreground, &other.foreground, rank);
        update_scored(&mut self.background, &other.background, rank);
        update_scored(&mut self.font_style, &other.font_style, rank);
    }

    /// The stronger of the two, part by part.
    fn with(&self, other: &ScoredStyle) -> ScoredStyle {
        fn stronger<T: Copy>(
            a: &(MatchPower, u32, T),
            b: &(MatchPower, u32, T),
        ) -> (MatchPower, u32, T) {
            let b_wins = b.0 .0 > a.0 .0 || (b.0 .0 == a.0 .0 && b.1 > a.1);
            *if b_wins { b } else { a }
        }
        ScoredStyle {
            foreground: stronger(&self.foreground, &other.foreground),
            background: stronger(&self.background, &other.background),
            font_style: stronger(&self.font_style, &other.font_style),
        }
    }

    fn to_style(&self) -> Style {
        Style {
            foreground: self.foreground.2,
            background: self.background.2,
            font_style: self.font_style.2,
        }
    }

    fn from_style(style: Style) -> ScoredStyle {
        ScoredStyle {
            foreground: (MatchPower(-1.0), 0, style.foreground),
            background: (MatchPower(-1.0), 0, style.background),
            font_style: (MatchPower(-1.0), 0, style.font_style),
        }
    }
}

impl<'a> Highlighter<'a> {
    pub fn new(theme: &'a Theme) -> Highlighter<'a> {
        Highlighter {
            theme,
            index: SelectorIndex::new(theme.scopes.iter().map(|item| (&item.scope, item.style))),
        }
    }

    /// Access the highlighter's theme
    #[inline]
    pub fn theme(&self) -> &'a Theme {
        self.theme
    }

    /// The default style in the absence of any matched rules.
    /// Basically what plain text gets highlighted as.
    pub fn get_default(&self) -> Style {
        Style {
            foreground: self.theme.settings.foreground.unwrap_or(Color::BLACK),
            background: self.theme.settings.background.unwrap_or(Color::WHITE),
            font_style: FontStyle::empty(),
        }
    }

    fn update_single_cache_for_push(&self, cur: &ScoredStyle, path: &[Scope]) -> ScoredStyle {
        let mut new_style = cur.clone();

        let last_scope = path[path.len() - 1];
        let candidates = self.index.singles_under(last_scope.atom_at(0));
        for &(scope, rule, ref style) in candidates.filter(|a| a.0.is_prefix_of(last_scope)) {
            let single_score = atoms_at(scope.len(), path.len() - 1);
            new_style.apply(style, (MatchPower(single_score), rule));
        }

        new_style
    }

    fn update_multi_cache_for_push(&self, cur: &ScoredStyle, path: &[Scope]) -> ScoredStyle {
        match self.index.others_name(path[path.len() - 1]) {
            true => self.multis(path),
            false => cur.clone(),
        }
    }

    /// What the selectors of more than one scope give `path`.
    fn multis(&self, path: &[Scope]) -> ScoredStyle {
        let mut given = ScoredStyle::from_style(self.get_default());
        for (sel, rule, style) in self.index.others() {
            if let Some(score) = sel.does_match(path) {
                given.apply(style, (score, *rule));
            }
        }
        given
    }

    /// Returns the fully resolved style for the given stack.
    ///
    /// This operation is convenient but expensive. For reasonable performance,
    /// the caller should be caching results.
    pub fn style_for_stack(&self, stack: &[Scope]) -> Style {
        let mut single_cache = ScoredStyle::from_style(self.get_default());
        for i in 0..stack.len() {
            single_cache = self.update_single_cache_for_push(&single_cache, &stack[0..i + 1]);
        }
        single_cache.with(&self.multis(stack)).to_style()
    }

    /// Returns a [`StyleModifier`] which, if applied to the default style,
    /// would generate the fully resolved style for this stack.
    ///
    /// This is made available to applications that are using syntect styles
    /// in combination with style information from other sources.
    ///
    /// This operation is convenient but expensive. For reasonable performance,
    /// the caller should be caching results. It's likely slower than [`style_for_stack`].
    ///
    /// [`StyleModifier`]: struct.StyleModifier.html
    /// [`style_for_stack`]: #method.style_for_stack
    pub fn style_mod_for_stack(&self, path: &[Scope]) -> StyleModifier {
        let mut modifier = StyleModifier {
            background: None,
            foreground: None,
            font_style: None,
        };
        for (_, rule) in self.index.matching(path) {
            modifier = modifier.apply(self.theme.scopes[rule].style);
        }
        modifier
    }
}

#[cfg(all(feature = "default-syntaxes", feature = "default-themes"))]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::highlighting::{Color, FontStyle, Style, ThemeItem};
    // The tests that parse read the YAML in `testdata/Packages`.
    #[cfg(feature = "yaml-load")]
    use crate::{
        highlighting::ThemeSet,
        parsing::{ParseState, ScopeStack},
        utils::testdata,
    };

    /// Of two rules that score the same, the later wins, whichever of them is
    /// one scope and whichever has an exclusion — Sublime Text's answers for
    /// these rules (`MurciSchemeTies` in the murci-oracle probes).
    #[test]
    fn of_equal_scores_the_later_rule_wins() {
        use crate::highlighting::ScopeSelectors;
        use crate::parsing::ScopeStack;
        use std::str::FromStr;
        let rule = |selector: &str, red: u8| ThemeItem {
            scope: ScopeSelectors::from_str(selector).unwrap(),
            style: StyleModifier {
                foreground: Some(Color {
                    r: red,
                    g: 0,
                    b: 0,
                    a: 255,
                }),
                background: None,
                font_style: None,
            },
            selection_foreground: None,
        };
        let theme = Theme {
            scopes: vec![
                rule("probe.tie", 0x11),
                rule("probe.tie", 0x22),
                rule("probe.mix - nothing", 0x33),
                rule("probe.mix", 0x44),
                rule("probe.mix2", 0x55),
                rule("probe.mix2 - nothing", 0x66),
                rule("probe.deep", 0x77),
                rule("probe.deep", 0x88),
            ],
            ..Theme::default()
        };
        let highlighter = Highlighter::new(&theme);
        for (stack, red) in [
            ("probe.tie", 0x22),
            ("probe.mix", 0x44),
            ("probe.mix2", 0x66),
            ("source.x probe.deep", 0x88),
        ] {
            let stack = ScopeStack::from_str(stack).unwrap();
            let style = highlighter.style_for_stack(stack.as_slice());
            assert_eq!(style.foreground.r, red, "{stack:?}");
            let modifier = highlighter.style_mod_for_stack(stack.as_slice());
            assert_eq!(modifier.foreground.map(|c| c.r), Some(red), "{stack:?}");
        }
    }

    #[test]
    #[cfg(feature = "yaml-load")]
    fn can_parse() {
        let ps = &*testdata::PACKAGES_SYN_SET;
        let mut state = {
            let syntax = ps.find_syntax_by_name("Ruby (Rails)").unwrap();
            ParseState::new(syntax)
        };
        let ts = ThemeSet::load_defaults();
        let highlighter = Highlighter::new(&ts.themes["base16-ocean.dark"]);

        let mut highlight_state = HighlightState::new(&highlighter, ScopeStack::new());
        let line = "module Bob::Wow::Troll::Five; 5; end";
        let ops = state.parse_line(line, ps).expect("#[cfg(test)]").ops;
        let iter = HighlightIterator::new(&mut highlight_state, &ops[..], line, &highlighter);
        let regions: Vec<(Style, &str)> = iter.collect();
        // println!("{:#?}", regions);
        assert_eq!(
            regions[11],
            (
                Style {
                    foreground: Color {
                        r: 208,
                        g: 135,
                        b: 112,
                        a: 0xFF,
                    },
                    background: Color {
                        r: 43,
                        g: 48,
                        b: 59,
                        a: 0xFF,
                    },
                    font_style: FontStyle::empty(),
                },
                "5"
            )
        );
    }

    #[test]
    #[cfg(feature = "yaml-load")]
    fn can_parse_with_highlight_state_from_cache() {
        let ps = &*testdata::PACKAGES_SYN_SET;
        let mut state = {
            let syntax = ps
                .find_syntax_by_scope(Scope::new("source.python").unwrap())
                .unwrap();
            ParseState::new(syntax)
        };
        let ts = ThemeSet::load_defaults();
        let highlighter = Highlighter::new(&ts.themes["base16-ocean.dark"]);

        // We start by parsing a python multiline-comment: """
        let mut highlight_state = HighlightState::new(&highlighter, ScopeStack::new());
        let line = r#"""""#;
        let ops = state.parse_line(line, ps).expect("#[cfg(test)]").ops;
        let iter = HighlightIterator::new(&mut highlight_state, &ops[..], line, &highlighter);
        assert_eq!(1, iter.count());
        let path = highlight_state.path;

        // We then parse the next line with a highlight state built from the previous state
        let mut highlight_state = HighlightState::new(&highlighter, path);
        let line = "multiline comment";
        let ops = state.parse_line(line, ps).expect("#[cfg(test)]").ops;
        let iter = HighlightIterator::new(&mut highlight_state, &ops[..], line, &highlighter);
        let regions: Vec<(Style, &str)> = iter.collect();

        // We expect the line to be styled as a comment.
        assert_eq!(
            regions[0],
            (
                Style {
                    foreground: Color {
                        // (Comment: #65737E)
                        r: 101,
                        g: 115,
                        b: 126,
                        a: 0xFF,
                    },
                    background: Color {
                        r: 43,
                        g: 48,
                        b: 59,
                        a: 0xFF,
                    },
                    font_style: FontStyle::empty(),
                },
                "multiline comment"
            )
        );
    }

    // see issues #133 and #203, this test tests the fixes for those issues
    #[test]
    fn tricky_cases() {
        use crate::highlighting::{ScopeSelectors, ThemeSettings};
        use crate::parsing::ScopeStack;
        use std::str::FromStr;
        let c1 = Color {
            r: 1,
            g: 1,
            b: 1,
            a: 255,
        };
        let c2 = Color {
            r: 2,
            g: 2,
            b: 2,
            a: 255,
        };
        let def_bg = Color {
            r: 255,
            g: 255,
            b: 255,
            a: 255,
        };
        let test_color_scheme = Theme {
            name: None,
            author: None,
            settings: ThemeSettings::default(),
            warnings: Vec::new(),
            scopes: vec![
                ThemeItem {
                    scope: ScopeSelectors::from_str("comment.line").unwrap(),
                    style: StyleModifier {
                        foreground: Some(c1),
                        background: None,
                        font_style: None,
                    },
                    selection_foreground: None,
                },
                ThemeItem {
                    scope: ScopeSelectors::from_str("comment").unwrap(),
                    style: StyleModifier {
                        foreground: Some(c2),
                        background: None,
                        font_style: Some(FontStyle::ITALIC),
                    },
                    selection_foreground: None,
                },
                ThemeItem {
                    scope: ScopeSelectors::from_str("comment.line.rs - keyword").unwrap(),
                    style: StyleModifier {
                        foreground: None,
                        background: Some(c1),
                        font_style: None,
                    },
                    selection_foreground: None,
                },
                ThemeItem {
                    scope: ScopeSelectors::from_str("no.match").unwrap(),
                    style: StyleModifier {
                        foreground: None,
                        background: Some(c2),
                        font_style: Some(FontStyle::UNDERLINE),
                    },
                    selection_foreground: None,
                },
            ],
        };
        let highlighter = Highlighter::new(&test_color_scheme);

        use crate::parsing::ScopeStackOp::*;
        let ops = [
            // three rules apply at once here, two singles and one multi
            (0, Push(Scope::new("comment.line.rs").unwrap())),
            // multi un-applies
            (1, Push(Scope::new("keyword.control.rs").unwrap())),
            (2, Pop(1)),
        ];

        let mut highlight_state = HighlightState::new(&highlighter, ScopeStack::new());
        let iter = HighlightIterator::new(&mut highlight_state, &ops[..], "abcdef", &highlighter);
        let regions: Vec<Style> = iter.map(|(s, _)| s).collect();

        // println!("{:#?}", regions);
        assert_eq!(
            regions,
            vec![
                Style {
                    foreground: c1,
                    background: c1,
                    font_style: FontStyle::ITALIC
                },
                Style {
                    foreground: c1,
                    background: def_bg,
                    font_style: FontStyle::ITALIC
                },
                Style {
                    foreground: c1,
                    background: c1,
                    font_style: FontStyle::ITALIC
                },
            ]
        );

        let full_stack = ScopeStack::from_str("comment.line.rs keyword.control.rs").unwrap();
        let full_style = highlighter.style_for_stack(full_stack.as_slice());
        assert_eq!(
            full_style,
            Style {
                foreground: c1,
                background: def_bg,
                font_style: FontStyle::ITALIC
            }
        );
        let full_mod = highlighter.style_mod_for_stack(full_stack.as_slice());
        assert_eq!(
            full_mod,
            StyleModifier {
                foreground: Some(c1),
                background: None,
                font_style: Some(FontStyle::ITALIC)
            }
        );
    }

    #[test]
    #[cfg(feature = "yaml-load")]
    fn test_ranges() {
        let ps = &*testdata::PACKAGES_SYN_SET;
        let mut state = {
            let syntax = ps.find_syntax_by_name("Ruby (Rails)").unwrap();
            ParseState::new(syntax)
        };
        let ts = ThemeSet::load_defaults();
        let highlighter = Highlighter::new(&ts.themes["base16-ocean.dark"]);

        let mut highlight_state = HighlightState::new(&highlighter, ScopeStack::new());
        let line = "module Bob::Wow::Troll::Five; 5; end";
        let ops = state.parse_line(line, ps).expect("#[cfg(test)]").ops;
        let iter = RangedHighlightIterator::new(&mut highlight_state, &ops[..], line, &highlighter);
        let regions: Vec<(Style, &str, Range<usize>)> = iter.collect();
        // println!("{:#?}", regions);
        assert_eq!(
            regions[11],
            (
                Style {
                    foreground: Color {
                        r: 208,
                        g: 135,
                        b: 112,
                        a: 0xFF,
                    },
                    background: Color {
                        r: 43,
                        g: 48,
                        b: 59,
                        a: 0xFF,
                    },
                    font_style: FontStyle::empty(),
                },
                "5",
                Range { start: 30, end: 31 }
            )
        );
    }
}
