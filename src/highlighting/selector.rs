/// Code based on <https://github.com/defuz/sublimate/blob/master/src/core/syntax/scope.rs>
/// released under the MIT license by @defuz
use crate::parsing::{atoms_at, MatchPower, ParseScopeError, Scope, ScopeStack, CHILD};
use serde_derive::{Deserialize, Serialize};
use std::str::FromStr;

/// A single selector consisting of a stack to match and a possible stack to
/// exclude from being matched.
///
/// You probably want [`ScopeSelectors`] which is this but with union support.
///
/// A path may hold `>`, the child operator, as a scope of its own:
/// `meta.block > keyword` is a `keyword` directly inside a `meta.block`. See
/// [`ScopeStack::does_match`] for what it means at either end.
///
/// [`ScopeSelectors`]: struct.ScopeSelectors.html
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScopeSelector {
    pub path: ScopeStack,
    pub excludes: Vec<ScopeStack>,
    /// The other stacks this selector requires, from `&`.
    ///
    /// A `&` is a *conjunction*: `(source.c | source.c++) & comment.block`
    /// matches a stack that has one of the two source scopes **and**
    /// `comment.block`, in any order and at any depth — which is a different
    /// question from `source.c++ comment.block`, a descendant path, where the
    /// order is the whole point.
    ///
    /// Splitting on `,` and `|` alone left a bare ` source.c++ ` as one of the
    /// selectors of that example, so it matched a file that was not in a
    /// comment at all. Sublime Text answers 0 there and 32 with the comment on
    /// the stack (`sublime.score_selector`, asked directly).
    #[serde(default)]
    pub conjuncts: Vec<ScopeStack>,
}

/// A selector set that matches anything matched by any of its component selectors.
///
/// See [The TextMate Docs](https://manual.macromates.com/en/scope_selectors) for how these work.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScopeSelectors {
    /// The selectors, if any of them match, that this matches
    pub selectors: Vec<ScopeSelector>,
}

/// What a selector that names no scope matches with: `- comment`, or nothing at
/// all. Below what any scope named matches with, as in Sublime Text.
const ANYTHING: MatchPower = MatchPower(0.5);

impl ScopeSelector {
    /// Checks if this selector matches a given scope stack.
    ///
    /// See [`ScopeSelectors::does_match`] for more info.
    ///
    /// [`ScopeSelectors::does_match`]: struct.ScopeSelectors.html#method.does_match
    pub fn does_match(&self, stack: &[Scope]) -> Option<MatchPower> {
        // if there are any exclusions, and any one of them matches, then this selector doesn't match
        if self
            .excludes
            .iter()
            .any(|sel| sel.is_empty() || sel.does_match(stack).is_some())
        {
            return None;
        }
        let power = if self.path.is_empty() {
            ANYTHING
        } else {
            self.path.does_match(stack)?
        };
        // Every conjunct has to match as well, and the score
        // is the strongest of them rather than their sum.
        //
        // Sublime Text's own numbers say which: on `source.c++ comment.block`,
        // `source.c++` scores 4, `comment.block` scores 32, the descendant path
        // `source.c++ comment.block` scores 36 — the two added — and
        // `source.c++ & comment.block` scores 32, the larger of the two. Both
        // orders of the conjunction give 32, so it is the maximum and not the
        // last one written.
        let mut best = power;
        for conjunct in self.conjuncts.iter() {
            let power = match conjunct.is_empty() {
                true => ANYTHING,
                false => conjunct.does_match(stack)?,
            };
            if power > best {
                best = power;
            }
        }
        Some(best)
    }

    /// Every stack this selector is made of.
    fn stacks(&self) -> impl Iterator<Item = &ScopeStack> {
        std::iter::once(&self.path)
            .chain(&self.excludes)
            .chain(&self.conjuncts)
    }

    /// If this selector is really just a single scope, return it
    pub fn extract_single_scope(&self) -> Option<Scope> {
        // A conjunction is not a single scope either, and a lone `>` is a step.
        if self.path.len() > 1
            || !self.excludes.is_empty()
            || !self.conjuncts.is_empty()
            || self.path.is_empty()
        {
            return None;
        }
        Some(self.path.as_slice()[0]).filter(|&scope| scope != *CHILD)
    }

    /// Extract all selectors for generating CSS
    ///
    /// A `>` in the path comes back as the scope named `>`, which CSS reads as
    /// its own child combinator.
    pub fn extract_scopes(&self) -> Vec<Scope> {
        // Including the ones a `&` requires — they are as
        // much a part of what this selector is about as the path is.
        let mut scopes = self.path.scopes.clone();
        for conjunct in self.conjuncts.iter() {
            scopes.extend_from_slice(&conjunct.scopes);
        }
        scopes
    }
}

impl FromStr for ScopeSelector {
    type Err = ParseScopeError;

    /// Parses a scope stack followed optionally by (one or more) " -" and then a scope stack to exclude
    ///
    /// And `&` and grouping, by way of the same parser
    /// [`ScopeSelectors`] uses. A string that comes out as more than one
    /// selector — `a | b`, or a `-` over a group — keeps only the first, since
    /// this type is one selector by definition; parse it as `ScopeSelectors`
    /// when it may be a union.
    fn from_str(s: &str) -> Result<ScopeSelector, ParseScopeError> {
        let mut selectors = parse_selector_expr(s)?.into_dnf();
        match selectors.is_empty() {
            true => Ok(ScopeSelector::default()),
            false => Ok(selectors.swap_remove(0)),
        }
    }
}

/// The selector grammar, which is more than a `split`.
///
/// Sublime documents four operators and they have a precedence:
///
/// - `,` and `|` — union, and the loosest
/// - `&` — conjunction, tighter than union
/// - ` -` — exclusion, tighter still, and written with a space in front so that
///   a scope name may contain a dash (`entity.name.function.post-blit`)
/// - `( … )` — grouping
/// - `>` — the child operator of build 4201, inside a path, with or without
///   spaces round it (`meta.block>keyword`)
///
/// The precedence was asked of Sublime Text rather than assumed:
/// `source.c | source.c++ & comment.block` matches a bare `source.c` (score 4),
/// which it could not if `|` bound tighter, and
/// `(source.c | source.c++) & comment.block` does not — so the parentheses
/// change the answer, which is what says there is a grammar here at all.
///
/// A parsed expression is flattened to a union of simple selectors — a path,
/// the conjuncts it requires and the exclusions that veto it — because that is
/// what [`ScopeSelector`] can hold and what `does_match` is written against.
/// Distributing is what makes `a - (b & c)` expressible: it is
/// `(a - b) | (a - c)`.
#[derive(Debug, Clone)]
enum SelectorExpr {
    Path(ScopeStack),
    Union(Vec<SelectorExpr>),
    Conjunction(Vec<SelectorExpr>),
    Exclusion(Box<SelectorExpr>, Vec<SelectorExpr>),
}

impl SelectorExpr {
    /// Every way this expression can match, as selectors that do not nest.
    fn into_dnf(self) -> Vec<ScopeSelector> {
        match self {
            SelectorExpr::Path(path) => vec![ScopeSelector {
                path,
                excludes: Vec::new(),
                conjuncts: Vec::new(),
            }],
            SelectorExpr::Union(parts) => {
                parts.into_iter().flat_map(|part| part.into_dnf()).collect()
            }
            SelectorExpr::Conjunction(parts) => {
                // The cross product: one selector per combination of the
                // alternatives its operands offer.
                let mut out: Vec<ScopeSelector> = vec![ScopeSelector::default()];
                for part in parts {
                    let alternatives = part.into_dnf();
                    let mut next = Vec::with_capacity(out.len() * alternatives.len());
                    for base in out.iter() {
                        for alternative in alternatives.iter() {
                            next.push(conjoin(base, alternative));
                        }
                    }
                    out = next;
                }
                out
            }
            SelectorExpr::Exclusion(of, minus) => {
                // `a - (b | c)` excludes both; `a - (b & c)` is two selectors,
                // one excluding each, because "not (b and c)" is "not b or not
                // c" and there is nowhere else to put it.
                let mut out = of.into_dnf();
                let minus: Vec<_> = minus.into_iter().map(SelectorExpr::into_dnf).collect();
                if minus.iter().any(Vec::is_empty) {
                    return Vec::new();
                }
                for excluded in minus.into_iter().flatten() {
                    // Not matching it is lacking one of the stacks it requires, or
                    // having one it excludes: `a - (b - c)` matches `a b c`.
                    // An *empty* exclusion is kept, not dropped: `a.b - `
                    // excludes everything and matches nothing, which is
                    // what `does_match` reads it as and what
                    // `empty_stack_matching_works` pins.
                    let mut ways = Vec::new();
                    for stack in std::iter::once(excluded.path).chain(excluded.conjuncts) {
                        let excludes = vec![stack];
                        ways.push(ScopeSelector {
                            excludes,
                            ..Default::default()
                        });
                    }
                    ways.extend(excluded.excludes.into_iter().map(|path| ScopeSelector {
                        path,
                        ..Default::default()
                    }));
                    let each = |base| ways.iter().map(move |way| (base, way));
                    let both = out.iter().flat_map(each);
                    out = both.map(|(base, way)| conjoin(base, way)).collect();
                }
                out
            }
        }
    }
}

/// One selector requiring everything two of them require.
fn conjoin(a: &ScopeSelector, b: &ScopeSelector) -> ScopeSelector {
    let mut out = a.clone();
    if out.path.is_empty() {
        out.path = b.path.clone();
    } else if !b.path.is_empty() {
        out.conjuncts.push(b.path.clone());
    }
    out.conjuncts.extend(b.conjuncts.iter().cloned());
    out.excludes.extend(b.excludes.iter().cloned());
    out
}

/// The selector, read from the left as Sublime Text reads it.
///
/// What it does with text that is not a selector was asked of Sublime Text
/// 4206 (`score_selector`): reading stops at the first thing that is not an
/// operator where one is expected, and the rest is ignored — `(a) z, c` is
/// `(a)`, and `a)` is `a`. A group that stops before its `)`, or never has
/// one, matches nothing, and so does anything it is part of: `(a` and
/// `c & ((a) z)` match no stack at all.
fn parse_selector_expr(s: &str) -> Result<SelectorExpr, ParseScopeError> {
    Reader { s, at: 0 }.union()
}

struct Reader<'a> {
    s: &'a str,
    at: usize,
}

impl<'a> Reader<'a> {
    fn rest(&self) -> &'a str {
        &self.s[self.at..]
    }

    /// Skips whitespace, and says whether any was there.
    fn skip_space(&mut self) -> bool {
        let rest = self.rest();
        let trimmed = rest.trim_start();
        self.at += rest.len() - trimmed.len();
        trimmed.len() < rest.len()
    }

    /// Takes `c` if it is next, after any whitespace.
    fn eat(&mut self, c: char) -> bool {
        let at = self.at;
        self.skip_space();
        if self.rest().starts_with(c) {
            self.at += c.len_utf8();
            return true;
        }
        self.at = at;
        false
    }

    /// Union: the loosest, so its operands are everything else.
    fn union(&mut self) -> Result<SelectorExpr, ParseScopeError> {
        let mut parts = vec![self.conjunction()?];
        while self.eat(',') || self.eat('|') {
            parts.push(self.conjunction()?);
        }
        // A comma too many is nothing between two, not a selector for everything.
        if parts.len() > 1 {
            parts.retain(|part| !matches!(part, SelectorExpr::Path(path) if path.is_empty()));
        }
        Ok(match parts.len() {
            1 => parts.pop().unwrap(),
            _ => SelectorExpr::Union(parts),
        })
    }

    fn conjunction(&mut self) -> Result<SelectorExpr, ParseScopeError> {
        let mut parts = vec![self.exclusion()?];
        while self.eat('&') {
            parts.push(self.exclusion()?);
        }
        Ok(match parts.len() {
            1 => parts.pop().unwrap(),
            _ => SelectorExpr::Conjunction(parts),
        })
    }

    /// A `-` is an operator after whitespace or a group, and at the start of
    /// an operand: scope names carry dashes (`meta.function.local-symbol`) and
    /// always have. `- comment` is everything that is not a comment, which
    /// Sublime Text scores 1 on `source.c++`, as it does the empty path.
    fn exclusion(&mut self) -> Result<SelectorExpr, ParseScopeError> {
        let first = self.primary()?;
        let mut minus = Vec::new();
        while self.eat('-') {
            minus.push(self.primary()?);
        }
        Ok(match minus.is_empty() {
            true => first,
            false => SelectorExpr::Exclusion(Box::new(first), minus),
        })
    }

    /// A group, or a plain descendant path.
    fn primary(&mut self) -> Result<SelectorExpr, ParseScopeError> {
        if self.eat('(') {
            let inside = self.union()?;
            // Cut short: a union of nothing, which matches nothing.
            return Ok(match self.eat(')') {
                true => inside,
                false => SelectorExpr::Union(Vec::new()),
            });
        }
        self.skip_space();
        let rest = self.rest();
        let mut end = rest.len();
        let mut after_space = true;
        for (i, c) in rest.char_indices() {
            if matches!(c, ',' | '|' | '&' | '(' | ')') || (c == '-' && after_space) {
                end = i;
                break;
            }
            after_space = c.is_whitespace();
        }
        self.at += end;
        Ok(SelectorExpr::Path(path_of(&rest[..end])?))
    }
}

/// A path's scopes, and each `>` as a scope of its own.
fn path_of(s: &str) -> Result<ScopeStack, ParseScopeError> {
    let mut scopes = Vec::new();
    for word in s.split_whitespace() {
        for (i, name) in word.split('>').enumerate() {
            if i > 0 {
                scopes.push(*CHILD);
            }
            if !name.is_empty() {
                scopes.push(Scope::from_str(name)?);
            }
        }
    }
    Ok(ScopeStack::from_vec(scopes))
}

impl ScopeSelectors {
    /// Checks if any of the given selectors match the given scope stack
    ///
    /// If so, it returns a match score. Higher match scores indicate stronger matches. Scores are
    /// ordered according to the rules found at [https://manual.macromates.com/en/scope_selectors](https://manual.macromates.com/en/scope_selectors).
    ///
    /// # Examples
    ///
    /// ```
    /// use syntect::parsing::{ScopeStack, MatchPower};
    /// use syntect::highlighting::ScopeSelectors;
    /// use std::str::FromStr;
    /// assert_eq!(ScopeSelectors::from_str("a.b, a e.f - c k, e.f - a.b").unwrap()
    ///     .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
    ///     Some(MatchPower(0o2001u64 as f64)));
    /// ```
    pub fn does_match(&self, stack: &[Scope]) -> Option<MatchPower> {
        self.selectors
            .iter()
            .filter_map(|sel| sel.does_match(stack))
            .max()
    }
}

/// The selectors of a list of rules — a theme's, say — filed so that a stack
/// is asked only of the rules that can match it.
///
/// Most selectors are one scope (`comment`, `string.quoted`), and one scope is
/// a prefix only of scopes with its first atom: those are filed by it and found
/// by two binary searches per scope of the stack. The rest are asked of the
/// whole stack, as [`ScopeSelectors::does_match`] asks them.
///
/// Each selector carries its rule's `T` beside it, for a caller that walks the
/// selectors itself and would rather not look the rule up for every one.
#[derive(Debug, Clone)]
pub struct SelectorIndex<T = ()> {
    /// One-scope selectors with their rule, by first atom and then rule order.
    singles: Vec<(Scope, u32, T)>,
    others: Vec<(ScopeSelector, u32, T)>,
    /// Every scope `others` name, by first atom, but one another is a prefix of.
    named: Vec<Scope>,
    /// Whether one of `others` can change its answer on any scope at all.
    open: bool,
}

impl<T> Default for SelectorIndex<T> {
    fn default() -> Self {
        SelectorIndex {
            singles: Vec::new(),
            others: Vec::new(),
            named: Vec::new(),
            open: false,
        }
    }
}

impl<T: Copy> SelectorIndex<T> {
    /// The index of these rules' selectors, each with what it carries; a rule
    /// is its position here.
    pub fn new<'a>(rules: impl IntoIterator<Item = (&'a ScopeSelectors, T)>) -> SelectorIndex<T> {
        let mut singles = Vec::new();
        let mut others = Vec::new();
        for (rule, (selectors, carried)) in rules.into_iter().enumerate() {
            // Past `u32::MAX` rules, the last ones share a number and a tie.
            let rule = u32::try_from(rule).unwrap_or(u32::MAX);
            for selector in &selectors.selectors {
                match selector.extract_single_scope() {
                    Some(scope) => singles.push((scope, rule, carried)),
                    None => others.push((selector.clone(), rule, carried)),
                }
            }
        }
        // Stable, so one atom's selectors stay in rule order.
        singles.sort_by_key(|(scope, ..)| scope.atom_at(0));
        let mut named: Vec<Scope> = others
            .iter()
            .flat_map(|(selector, ..)| selector.stacks())
            .flat_map(|stack| stack.as_slice())
            .copied()
            .collect();
        // The empty scope is a prefix of all, and `>` counts the ones between.
        let open = named.iter().any(|s| s.is_empty() || s == &*CHILD);
        // In order, a scope comes right before those it is a prefix of.
        named.sort_unstable();
        named.dedup_by(|scope, kept| kept.is_prefix_of(*scope));
        SelectorIndex {
            singles,
            others,
            named,
            open,
        }
    }

    /// Whether pushing `scope` can change what [`others`](Self::others) answer:
    /// none does, and at the same score, where none names a scope like it.
    #[inline]
    pub(crate) fn others_name(&self, scope: Scope) -> bool {
        // The last one not after it: no other can be a prefix, or would be of it.
        let after = self.named.partition_point(|named| *named <= scope);
        self.open || after > 0 && self.named[after - 1].is_prefix_of(scope)
    }

    /// The one-scope selectors that can be a prefix of a scope whose first atom
    /// is `atom`: those filed under it, and the empty scope's, under atom 0,
    /// which is a prefix of every scope.
    #[inline]
    pub(crate) fn singles_under(&self, atom: u16) -> impl Iterator<Item = &(Scope, u32, T)> {
        let filed = |atom: u16| {
            let from = self.singles.partition_point(|s| s.0.atom_at(0) < atom);
            let to = self.singles.partition_point(|s| s.0.atom_at(0) <= atom);
            &self.singles[from..to]
        };
        let own = match atom {
            0 => &[][..],
            _ => filed(atom),
        };
        filed(0).iter().chain(own)
    }

    /// The selectors that are not one scope, each with its rule.
    #[inline]
    pub(crate) fn others(&self) -> &[(ScopeSelector, u32, T)] {
        &self.others
    }

    /// Every rule that matches `stack`, scored as [`ScopeSelectors::does_match`]
    /// scores it, weakest first and a tie in rule order: the order to apply
    /// them in, so that the strongest has the last say and, of equals, the
    /// later rule.
    pub fn matching(&self, stack: &[Scope]) -> Vec<(MatchPower, usize)> {
        let mut found: Vec<(MatchPower, u32)> = Vec::new();
        for (depth, &scope) in stack.iter().enumerate() {
            for &(single, rule, _) in self.singles_under(scope.atom_at(0)) {
                if single.is_prefix_of(scope) {
                    found.push((MatchPower(atoms_at(single.len(), depth)), rule));
                }
            }
        }
        for (selector, rule, _) in &self.others {
            if let Some(power) = selector.does_match(stack) {
                found.push((power, *rule));
            }
        }
        // A rule scores what its strongest selector does, at its deepest.
        found.sort_unstable_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)));
        found.dedup_by_key(|(_, rule)| *rule);
        found.sort_unstable();
        found
            .into_iter()
            .map(|(power, rule)| (power, rule as usize))
            .collect()
    }
}

impl FromStr for ScopeSelectors {
    type Err = ParseScopeError;

    /// Parses a series of selectors separated by commas or pipes
    ///
    /// And `&`, and `( … )`. See `SelectorExpr` for the
    /// grammar and where its precedence comes from.
    fn from_str(s: &str) -> Result<ScopeSelectors, ParseScopeError> {
        Ok(ScopeSelectors {
            selectors: parse_selector_expr(s)?.into_dnf(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A comma too many selects nothing more: not everything, which would paint
    /// a whole file in the colour of `comment,, string`.
    #[test]
    fn an_empty_member_of_a_list_selects_nothing() {
        for list in ["comment,, string", ", comment, string", "comment, string,"] {
            let selectors: ScopeSelectors = list.parse().unwrap();
            for (scope, is_match) in [
                ("comment", true),
                ("string.quoted", true),
                ("source", false),
            ] {
                let stack: ScopeStack = scope.parse().unwrap();
                let found = selectors.does_match(stack.as_slice());
                assert_eq!(found.is_some(), is_match, "{list:?} on {scope}");
            }
        }
    }

    /// The index answers what asking every rule's `does_match` answers, rule
    /// by rule, ordered weakest first with a tie going to the later rule.
    #[test]
    fn the_index_agrees_with_asking_every_rule() {
        let rules: Vec<ScopeSelectors> = [
            "comment",
            "comment.line",
            "source comment",
            "string, comment.line.double-slash",
            "comment - comment.block",
            "source.rust & comment",
            "meta.block > comment",
            "",
            "comment",
            "keyword",
        ]
        .iter()
        .map(|s| s.parse().unwrap())
        .collect();
        let index = SelectorIndex::new(rules.iter().map(|rule| (rule, ())));
        for stack in [
            "source.rust meta.block comment.line.double-slash.rust",
            "source.rust comment.block.rust",
            "source.rust string.quoted.rust",
            "text.plain",
            "",
        ] {
            let stack: ScopeStack = stack.parse().unwrap();
            let stack = stack.as_slice();
            let mut expected: Vec<(MatchPower, usize)> = rules
                .iter()
                .enumerate()
                .filter_map(|(rule, sel)| sel.does_match(stack).map(|power| (power, rule)))
                .collect();
            expected.sort_by_key(|(power, _)| *power);
            assert_eq!(index.matching(stack), expected, "{stack:?}");
        }
    }

    /// What Sublime Text 4206's `score_selector` answers, asked by a plugin
    /// run inside it. Its scores
    /// are on a scale of its own, so what is compared is whether a selector
    /// matches, and how the selectors that match one scope rank.
    const SUBLIME_SCORES: &[(&str, &str, u64)] = &[
        ("b", "- (b | a)", 0),
        ("a.b b-x", "a - c -(b-x | a.b.c)", 0),
        ("a b c", "a - (b - c)", 2),
        ("a b", "a - (b - c)", 0),
        ("a b", "- c", 1),
        ("a b", "a", 2),
        ("source.c++", "(source.c | source.c++) & comment.block", 0),
        (
            "source.c++ comment.block",
            "(source.c | source.c++) & comment.block",
            32,
        ),
        (
            "source.c++ comment.line",
            "(source.c | source.c++) & comment.block",
            0,
        ),
        ("source.c++", "source.c++ & comment.block", 0),
        ("source.c++ comment.block", "source.c++ & comment.block", 32),
        ("source.c++ comment.block", "comment.block & source.c++", 32),
        ("source.c++", "source.c | source.c++", 4),
        ("source.c++", "source.c, source.c++", 4),
        ("source.c++", "source.d | source.e", 0),
        ("source.c++ comment.block", "source.c++ - comment.block", 0),
        ("source.c++ string.quoted", "source.c++ - comment.block", 4),
        ("source.c++ comment.block", "source.c++ comment.block", 36),
        ("source.c++ comment.block", "comment.block source.c++", 0),
        (
            "source.c++ comment.block",
            "source.c++ & comment.block - string.quoted",
            32,
        ),
        (
            "source.c++ comment.block string.quoted",
            "source.c++ & comment.block - string.quoted",
            0,
        ),
        ("source.c", "source.c | source.c++ & comment.block", 4),
        (
            "source.c++ comment.block",
            "source.c | source.c++ & comment.block",
            32,
        ),
        ("source.c", "(source.c | source.c++) & comment.block", 0),
        (
            "source.c++ meta.class meta.block entity.name",
            "(source.c++ | source.objc++) & (meta.class | meta.struct) & meta.block entity.name",
            2304,
        ),
        (
            "source.c++ meta.enum meta.block entity.name",
            "(source.c++ | source.objc++) & (meta.class | meta.struct) & meta.block entity.name",
            0,
        ),
        ("source.c++ comment.block", "source.c++", 4),
        ("source.c++ comment.block", "comment.block", 32),
        ("source.c++", "", 1),
        ("source.c++", "- comment.block", 1),
        ("source.c++", "source.c", 0),
        ("source.c.embedded", "source.c", 4),
        ("comment.line", "comm", 0),
        ("comment.line.double-slash", "comment.line", 4),
        (
            "comment.line.double-slash",
            "comment.line.double-slash.c",
            0,
        ),
        (
            "source.js meta.function string.quoted",
            "source string",
            130,
        ),
        (
            "source.js meta.function string.quoted",
            "source.js string.quoted",
            260,
        ),
        ("source.js meta.function string.quoted", "string source", 0),
        ("source.js meta.function string.quoted", "meta.function", 32),
        (
            "source.js meta.function string.quoted",
            "source.js meta.function",
            36,
        ),
        ("source.js string.quoted", "string - source", 0),
        (
            "source.js string.quoted comment.line",
            "string - string comment",
            0,
        ),
        ("source.js string.quoted", "string - string comment", 16),
        (
            "source.js comment.line string.quoted",
            "string - comment",
            0,
        ),
        (
            "source.js string.quoted",
            "string - comment - source.ts",
            16,
        ),
        ("source.js string.quoted.double", "string", 16),
        ("source.js string.quoted.double", "string.quoted", 32),
        ("source.js string.quoted.double", "string.quoted.double", 48),
        ("source.js string.quoted.double", "source string", 18),
        ("source.js string.quoted.double", "source.js string", 20),
        ("source.js string.quoted.double", "source", 2),
        ("source.js string.quoted.double", "source.js", 4),
        (
            "source.js meta.function.js entity.name.function.js",
            "entity",
            128,
        ),
        (
            "source.js meta.function.js entity.name.function.js",
            "meta.function.js",
            48,
        ),
        (
            "source.js meta.function.js entity.name.function.js",
            "meta entity",
            144,
        ),
        (
            "source.js meta.function.js entity.name.function.js",
            "source.js meta.function.js",
            52,
        ),
        (
            "source.js meta.function.js entity.name.function.js",
            "meta.function.js entity.name",
            304,
        ),
        (
            "source.js meta.function.js entity.name.function.js",
            "entity, meta.function.js",
            128,
        ),
        (
            "source.js meta.function.js entity.name.function.js",
            "entity - comment",
            128,
        ),
        (
            "source.js meta.function.js entity.name.function.js",
            "comment, entity.name",
            256,
        ),
        ("source.js string.quoted", "  string  ", 16),
        ("source.js string.quoted", "source.js   string", 20),
        // The child operator, `>`, and which alignment of a path counts.
        (
            "source.php meta.block.php keyword.control.php",
            "source > keyword",
            0,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "meta.block > keyword",
            288,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "source.php > > keyword.control",
            404,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "meta.block keyword",
            160,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "source.php > meta.block > keyword",
            308,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "source.php > > > keyword",
            0,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "source.php > keyword.control",
            0,
        ),
        (
            "source.x meta.block.x string.x meta.block.x keyword.x",
            "meta.block > keyword",
            18432,
        ),
        (
            "source.x meta.block.x string.x keyword.x",
            "meta.block > keyword",
            0,
        ),
        (
            "source.x meta.block.x string.x keyword.x",
            "meta.block > > keyword",
            2208,
        ),
        (
            "source.x meta.block.x string.x keyword.x",
            "meta.block > > > keyword",
            0,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "> source",
            0,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "> meta.block",
            48,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "> > meta.block",
            0,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "keyword >",
            0,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "meta.block >",
            160,
        ),
        ("source.php meta.block.php keyword.control.php", ">", 128),
        (
            "source.php meta.block.php keyword.control.php",
            "meta.block>keyword",
            288,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "meta.block >keyword",
            288,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "meta.block>> keyword",
            0,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "source > keyword, meta.block > keyword",
            288,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "meta.block > keyword - source",
            0,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "keyword - meta.block > keyword",
            0,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "keyword - source > keyword",
            128,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "source & meta.block > keyword",
            288,
        ),
        (
            "source.php meta.block.php keyword.control.php",
            "(meta.block > keyword) & source",
            288,
        ),
        ("a.x b.x c.x d.x", "b >", 144),
        ("a.x b.x c.x d.x", "b > >", 1168),
        ("a.x b.x c.x d.x", "b > > >", 0),
        ("a.x b.x c.x d.x", "c > >", 0),
        ("a.x b.x c.x d.x", "> > c", 272),
        ("a.x b.x c.x d.x", "> b > c", 288),
        ("a.x b.x c.x d.x", "> c", 256),
        ("a.x", ">", 0),
        ("a.x", "> >", 0),
        ("a.x b.x", "> >", 0),
        ("a.x b.x c.x d.x", "> >", 1152),
        ("a.x b.x c.x d.x", ">", 1024),
        ("a.x b.x c.x d.x", "> > > > >", 0),
        ("a.x b.x a.x b.x", "a > b", 2176),
        ("a.x b.x a.x b.x", "a b", 1152),
        ("a.x b.x c.x a.x b.x c.x", "a > b c", 82944),
        // What is not a selector: where reading stops, and a group cut short.
        (
            "source.php meta.block.php keyword.control.php",
            "(source.php > meta.block) keyword",
            52,
        ),
        ("a.x b.x c.x", "(a) c", 2),
        ("a.x b.x c.x", "(a) b", 2),
        ("a.x b.x c.x", "(a) z", 2),
        ("a.x b.x c.x", "(z) c", 0),
        ("a.x b.x c.x", "(a b) c", 18),
        ("a.x b.x c.x", "(b) a", 16),
        ("a.x b.x c.x", "a (c)", 2),
        ("a.x b.x c.x", "a (z)", 2),
        ("a.x b.x c.x", "z (c)", 0),
        ("a.x b.x c.x", "(a | z) c", 2),
        ("a.x b.x c.x", "(a) (c)", 2),
        ("a.x b.x c.x", "(a) c - b", 2),
        ("a.x b.x c.x", "(a) - b", 0),
        ("a.x b.x c.x", "(a)c", 2),
        ("a.x b.x c.x", "(a) > b", 2),
        ("a.x b.x c.x", "a", 2),
        ("a.x b.x c.x", "c", 128),
        ("a.x b.x c.x", "a c", 130),
        ("a.x b.x c.x", "(a) z, c", 2),
        ("a.x b.x c.x", "(a) z | c", 2),
        ("a.x b.x c.x", "(a) z & c", 2),
        ("a.x b.x c.x", "a (z), c", 2),
        ("a.x b.x c.x", "c, (a) z", 128),
        ("a.x b.x c.x", "(z) a, c", 0),
        ("a.x b.x c.x", "((a) z) | c", 0),
        ("a.x b.x c.x", "c & ((a) z)", 0),
        ("a.x b.x c.x", "(a) c)", 2),
        ("a.x b.x c.x", "(a", 0),
        ("a.x b.x c.x", "a)", 2),
    ];

    #[test]
    fn selectors_match_and_rank_as_sublime_text_does() {
        use std::str::FromStr;
        let ours: Vec<Option<MatchPower>> = SUBLIME_SCORES
            .iter()
            .map(|(scope, selector, _)| {
                let stack = ScopeStack::from_str(scope).unwrap();
                ScopeSelectors::from_str(selector)
                    .unwrap()
                    .does_match(stack.as_slice())
            })
            .collect();
        for ((scope, selector, theirs), ours) in SUBLIME_SCORES.iter().zip(&ours) {
            assert_eq!(
                ours.is_some(),
                *theirs > 0,
                "{selector:?} on {scope:?}: {ours:?}"
            );
        }
        for (i, (scope, a, a_theirs)) in SUBLIME_SCORES.iter().enumerate() {
            for (j, (other_scope, b, b_theirs)) in SUBLIME_SCORES.iter().enumerate().skip(i + 1) {
                let (Some(a_ours), Some(b_ours)) = (ours[i], ours[j]) else {
                    continue;
                };
                if scope != other_scope {
                    continue;
                }
                assert_eq!(
                    a_ours.partial_cmp(&b_ours),
                    Some(a_theirs.cmp(b_theirs)),
                    "{a:?} against {b:?} on {scope:?}"
                );
            }
        }
    }
    /// Sublime Text scores `a b` on `a b a b` 1152: one atom at depth 2 and one
    /// at depth 3, so the second pair, not the first one found.
    #[test]
    fn a_path_counts_where_it_is_deepest() {
        use std::str::FromStr;
        let stack = ScopeStack::from_str("a.x b.x a.x b.x").unwrap();
        let atom = |depth: u16| f64::from(crate::parsing::ATOM_LEN_BITS * depth).exp2();
        assert_eq!(
            ScopeStack::from_str("a b")
                .unwrap()
                .does_match(stack.as_slice()),
            Some(MatchPower(atom(2) + atom(3)))
        );
        // And `>` on top: `b` and the step onto it, at depth 3.
        assert_eq!(
            ScopeSelector::from_str("a > b")
                .unwrap()
                .does_match(stack.as_slice()),
            Some(MatchPower(atom(2) + 2.0 * atom(3)))
        );
    }

    /// A lone `>` is a step, not a scope a theme can file a style under.
    #[test]
    fn a_lone_child_operator_is_not_a_single_scope() {
        use std::str::FromStr;
        let lone = ScopeSelector::from_str(">").unwrap();
        assert_eq!(lone.extract_single_scope(), None);
        let stack = ScopeStack::from_str("a.x b.x").unwrap();
        assert!(lone.does_match(stack.as_slice()).is_some());
        assert_eq!(
            ScopeSelector::from_str("keyword")
                .unwrap()
                .extract_single_scope(),
            Some(Scope::new("keyword").unwrap())
        );
    }

    #[test]
    fn selectors_work() {
        use std::str::FromStr;
        let sels = ScopeSelectors::from_str(
            "source.php meta.preprocessor - string.quoted, \
                                             source string",
        )
        .unwrap();
        assert_eq!(sels.selectors.len(), 2);
        let first_sel = &sels.selectors[0];
        assert_eq!(format!("{:?}", first_sel),
                   "ScopeSelector { path: ScopeStack { clear_stack: [], scopes: [<source.php>, <meta.preprocessor>] }, excludes: [ScopeStack { clear_stack: [], scopes: [<string.quoted>] }], conjuncts: [] }");

        let sels = ScopeSelectors::from_str(
            "source.php meta.preprocessor -string.quoted|\
                                             source string",
        )
        .unwrap();
        assert_eq!(sels.selectors.len(), 2);
        let first_sel = &sels.selectors[0];
        assert_eq!(format!("{:?}", first_sel),
                   "ScopeSelector { path: ScopeStack { clear_stack: [], scopes: [<source.php>, <meta.preprocessor>] }, excludes: [ScopeStack { clear_stack: [], scopes: [<string.quoted>] }], conjuncts: [] }");

        let sels = ScopeSelectors::from_str(
            "text.xml meta.tag.preprocessor.xml punctuation.separator.key-value.xml",
        )
        .unwrap();
        assert_eq!(sels.selectors.len(), 1);
        let first_sel = &sels.selectors[0];
        assert_eq!(format!("{:?}", first_sel),
                   "ScopeSelector { path: ScopeStack { clear_stack: [], scopes: [<text.xml>, <meta.tag.preprocessor.xml>, <punctuation.separator.key-value.xml>] }, excludes: [], conjuncts: [] }");

        let sels = ScopeSelectors::from_str("text.xml meta.tag.preprocessor.xml punctuation.separator.key-value.xml - text.html - string")
            .unwrap();
        assert_eq!(sels.selectors.len(), 1);
        let first_sel = &sels.selectors[0];
        assert_eq!(format!("{:?}", first_sel),
                   "ScopeSelector { path: ScopeStack { clear_stack: [], scopes: [<text.xml>, <meta.tag.preprocessor.xml>, <punctuation.separator.key-value.xml>] }, excludes: [ScopeStack { clear_stack: [], scopes: [<text.html>] }, ScopeStack { clear_stack: [], scopes: [<string>] }], conjuncts: [] }");

        let sels = ScopeSelectors::from_str("text.xml meta.tag.preprocessor.xml punctuation.separator.key-value.xml - text.html - string, source - comment")
            .unwrap();
        assert_eq!(sels.selectors.len(), 2);
        let first_sel = &sels.selectors[0];
        assert_eq!(format!("{:?}", first_sel),
                   "ScopeSelector { path: ScopeStack { clear_stack: [], scopes: [<text.xml>, <meta.tag.preprocessor.xml>, <punctuation.separator.key-value.xml>] }, excludes: [ScopeStack { clear_stack: [], scopes: [<text.html>] }, ScopeStack { clear_stack: [], scopes: [<string>] }], conjuncts: [] }");
        let second_sel = &sels.selectors[1];
        assert_eq!(format!("{:?}", second_sel),
                   "ScopeSelector { path: ScopeStack { clear_stack: [], scopes: [<source>] }, excludes: [ScopeStack { clear_stack: [], scopes: [<comment>] }], conjuncts: [] }");

        let sels = ScopeSelectors::from_str(" -a.b|j.g").unwrap();
        assert_eq!(sels.selectors.len(), 2);
        let first_sel = &sels.selectors[0];
        assert_eq!(format!("{:?}", first_sel),
                   "ScopeSelector { path: ScopeStack { clear_stack: [], scopes: [] }, excludes: [ScopeStack { clear_stack: [], scopes: [<a.b>] }], conjuncts: [] }");
        let second_sel = &sels.selectors[1];
        assert_eq!(
            format!("{:?}", second_sel),
            "ScopeSelector { path: ScopeStack { clear_stack: [], scopes: [<j.g>] }, excludes: [], conjuncts: [] }"
        );
    }
    #[test]
    fn matching_works() {
        use crate::parsing::{MatchPower, ScopeStack};
        use std::str::FromStr;
        assert_eq!(
            ScopeSelectors::from_str("a.b, a e, e.f")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b e.f").unwrap().as_slice()),
            Some(MatchPower(0o20u64 as f64))
        );
        assert_eq!(
            ScopeSelectors::from_str("a.b, a e.f, e.f")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b e.f").unwrap().as_slice()),
            Some(MatchPower(0o21u64 as f64))
        );
        assert_eq!(
            ScopeSelectors::from_str("a.b, a e.f - c j, e.f")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(MatchPower(0o2000u64 as f64))
        );
        assert_eq!(
            ScopeSelectors::from_str("a.b, a e.f - c j, e.f - a.b")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(MatchPower(0o2u64 as f64))
        );
        assert_eq!(
            ScopeSelectors::from_str("a.b, a e.f - c k, e.f - a.b")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(MatchPower(0o2001u64 as f64))
        );
        assert_eq!(
            ScopeSelectors::from_str("a.b|a e.f -d, e.f -a.b")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d e.f").unwrap().as_slice()),
            Some(MatchPower(0o201u64 as f64))
        );
    }

    /// The operators, and Sublime Text's own answers for them.
    ///
    /// `sublime.score_selector(scope_string, selector)` is the oracle: it takes
    /// a scope string and a selector and answers with an integer, 0 for no
    /// match and higher for a better one. Every number in the table below came
    /// from ST 4206 rather than from a reading of the documentation, which does
    /// not give the precedence at all.
    ///
    /// | scope | selector | ST |
    /// |---|---|---|
    /// | `source.c++` | `(source.c \| source.c++) & comment.block` | **0** |
    /// | `source.c++ comment.block` | the same | 32 |
    /// | `source.c++ comment.line` | the same | 0 |
    /// | `source.c` | `source.c \| source.c++ & comment.block` | 4 |
    /// | `source.c++ comment.block` | `source.c++ & comment.block - string.quoted` | 32 |
    /// | `source.c++ comment.block string.quoted` | the same | 0 |
    /// | `source.c++ comment.block` | `comment.block source.c++` | 0 |
    ///
    /// Three things follow, and each of them was a guess before it was asked:
    /// `&` is a conjunction and not a second way of writing a descendant path;
    /// `|` binds *looser* than `&`, which is why a bare `source.c` matches
    /// `source.c | source.c++ & comment.block`; and a parenthesis changes the
    /// answer, which is what says there is a grammar here rather than a split.
    ///
    /// The scores themselves are ST's scale and not `MatchPower`'s, so what is
    /// asserted is the *ordering* — which selector beats which — and never the
    /// number.
    #[test]
    fn conjunction_and_grouping_answer_as_sublime_text_does() {
        use std::str::FromStr;
        let matches = |scope: &str, selector: &str| -> bool {
            ScopeSelectors::from_str(selector)
                .unwrap()
                .does_match(ScopeStack::from_str(scope).unwrap().as_slice())
                .is_some()
        };

        // A conjunction is not satisfied by one of its halves.
        let both = "(source.c | source.c++) & comment.block";
        assert!(!matches("source.c++", both), "ST: 0");
        assert!(matches("source.c++ comment.block", both), "ST: 32");
        assert!(!matches("source.c++ comment.line", both), "ST: 0");
        assert!(!matches("source.c", both), "ST: 0");

        // Without the grouping, and in both orders.
        assert!(!matches("source.c++", "source.c++ & comment.block"));
        assert!(matches(
            "source.c++ comment.block",
            "source.c++ & comment.block"
        ));
        assert!(matches(
            "source.c++ comment.block",
            "comment.block & source.c++"
        ));

        // `|` binds looser than `&`: this is `a | (b & c)`, so `a` alone
        // matches. ST scores it 4.
        let mixed = "source.c | source.c++ & comment.block";
        assert!(matches("source.c", mixed));
        assert!(matches("source.c++ comment.block", mixed));

        // Exclusion applies to the conjunction as a whole.
        let minus = "source.c++ & comment.block - string.quoted";
        assert!(matches("source.c++ comment.block", minus), "ST: 32");
        assert!(
            !matches("source.c++ comment.block string.quoted", minus),
            "ST: 0"
        );

        // A descendant path is ordered; a conjunction is not.
        assert!(matches(
            "source.c++ comment.block",
            "source.c++ comment.block"
        ));
        assert!(!matches(
            "source.c++ comment.block",
            "comment.block source.c++"
        ));

        // Three conjuncts and a group on the right, which is the shape of
        // Sublime's own `Symbol List` selectors.
        let three =
            "(source.c++ | source.objc++) & (meta.class | meta.struct) & meta.block entity.name";
        assert!(
            matches("source.c++ meta.class meta.block entity.name", three),
            "ST: 2304"
        );
        assert!(
            !matches("source.c++ meta.enum meta.block entity.name", three),
            "ST: 0"
        );

        // The score of a conjunction is the strongest of its operands, not
        // their sum: ST scores `source.c++` 4 and `comment.block` 32 on this
        // stack, the path `source.c++ comment.block` 36, and the conjunction
        // 32. So the conjunction ranks with `comment.block` and below the path.
        let stack = ScopeStack::from_str("source.c++ comment.block").unwrap();
        let power = |selector: &str| {
            ScopeSelectors::from_str(selector)
                .unwrap()
                .does_match(stack.as_slice())
                .unwrap()
        };
        assert_eq!(power("source.c++ & comment.block"), power("comment.block"));
        assert!(power("source.c++ comment.block") > power("source.c++ & comment.block"));
        assert!(power("source.c++ & comment.block") > power("source.c++"));
    }

    #[test]
    fn empty_stack_matching_works() {
        use crate::parsing::{MatchPower, ScopeStack};
        use std::str::FromStr;
        assert_eq!(
            ScopeSelector::from_str(" - a.b")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelector::from_str("")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(ANYTHING)
        );
        assert_eq!(
            ScopeSelector::from_str("")
                .unwrap()
                .does_match(ScopeStack::from_str("").unwrap().as_slice()),
            Some(ANYTHING)
        );
        assert_eq!(
            ScopeSelector::from_str(" - a.b")
                .unwrap()
                .does_match(ScopeStack::from_str("").unwrap().as_slice()),
            Some(ANYTHING)
        );
        assert_eq!(
            ScopeSelector::from_str("a.b - ")
                .unwrap()
                .does_match(ScopeStack::from_str("").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelector::from_str("a.b - ")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelector::from_str(" - ")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelector::from_str(" - a.b")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelector::from_str(" - g.h")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(ANYTHING)
        );

        assert_eq!(
            ScopeSelector::from_str(" -a.b")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelector::from_str("")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(ANYTHING)
        );
        assert_eq!(
            ScopeSelector::from_str(" -a.b")
                .unwrap()
                .does_match(ScopeStack::from_str("").unwrap().as_slice()),
            Some(ANYTHING)
        );
        assert_eq!(
            ScopeSelector::from_str("a.b -")
                .unwrap()
                .does_match(ScopeStack::from_str("").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelector::from_str("a.b -")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelector::from_str(" -")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelector::from_str(" -a.b")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelector::from_str(" -g.h")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(ANYTHING)
        );
    }

    #[test]
    fn multiple_excludes_matching_works() {
        use crate::parsing::{MatchPower, ScopeStack};
        use std::str::FromStr;
        assert_eq!(
            ScopeSelector::from_str(" - a.b - c.d")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelector::from_str(" - a.b - c.d")
                .unwrap()
                .does_match(ScopeStack::from_str("").unwrap().as_slice()),
            Some(ANYTHING)
        );
        assert_eq!(
            ScopeSelector::from_str("a.b - c.d -e.f")
                .unwrap()
                .does_match(ScopeStack::from_str("").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelector::from_str("a.b - c.d -")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelector::from_str(" -g.h - h.i")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(ANYTHING)
        );
        assert_eq!(
            ScopeSelector::from_str("a.b")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(MatchPower(0o2u64 as f64))
        );
        assert_eq!(
            ScopeSelector::from_str("a.b -g.h - h.i")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(MatchPower(0o2u64 as f64))
        );
        assert_eq!(
            ScopeSelector::from_str("c.d")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(MatchPower(0o20u64 as f64))
        );
        assert_eq!(
            ScopeSelector::from_str("c.d - j.g - h.i")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(MatchPower(0o20u64 as f64))
        );
        assert_eq!(
            ScopeSelectors::from_str("j.g| -a.b")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelectors::from_str(" -a.b|j.g")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            None
        );
        assert_eq!(
            ScopeSelectors::from_str(" -a.b,c.d - j.g - h.i")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(MatchPower(0o20u64 as f64))
        );
        assert_eq!(
            ScopeSelectors::from_str(" -a.b, -d.c -f.e")
                .unwrap()
                .does_match(ScopeStack::from_str("a.b c.d j e.f").unwrap().as_slice()),
            Some(MatchPower(0o01u64 as f64))
        );
    }

    /// Sublime Text 4201's child operator, `>`, and the forms around it,
    /// against `source.php meta.block.php keyword.control.php`: each answer is `view.match_selector`'s (#647).
    #[test]
    fn the_child_operator_matches_as_sublime_text_does() {
        let stack = ScopeStack::from_str("source.php meta.block.php keyword.control.php").unwrap();
        for (selector, matches) in [
            ("source > keyword", false),
            ("meta.block > keyword", true),
            ("source.php > > keyword.control", true),
            ("source.php > keyword.control", false),
            ("source.php > > > keyword.control", false),
            ("source > meta.block > keyword", true),
            ("source > meta", true),
            ("meta.block keyword", true),
            ("source keyword", true),
            ("> keyword", true),
            ("source.php >> keyword.control", true),
            ("source.php > meta.block - keyword", false),
            ("(source > meta.block) keyword", true),
            ("source > (meta.block keyword)", true),
            ("source.php > meta.block > keyword.control.php", true),
            ("source.php > > >", false),
        ] {
            let selectors = ScopeSelectors::from_str(selector).unwrap();
            assert_eq!(
                selectors.does_match(stack.as_slice()).is_some(),
                matches,
                "{selector}"
            );
        }
    }
}
