//! Data structures for representing syntax definitions
//!
//! Everything here is public becaues I want this library to be useful in super integrated cases
//! like text editors and I have no idea what kind of monkeying you might want to do with the data.
//! Perhaps parsing your own syntax format into this data structure?

use super::regex::{Regex, Region};
use super::{scope::*, ParsingError};
use crate::parsing::syntax_set::SyntaxSet;
use regex_syntax::escape;
use serde::ser::{Serialize, Serializer};
use serde_derive::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

pub type CaptureMapping = Vec<(usize, Vec<Scope>)>;

/// Information about the escape pattern for an `embed` operation.
/// The escape regex takes strict precedence over all other patterns,
/// unlike `with_prototype` where patterns compete equally.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct EscapeInfo {
    pub escape_regex: Regex,
    pub has_captures: bool,
    pub escape_captures: Option<CaptureMapping>,
    /// Raw escape regex string as written in YAML, before variable resolution.
    /// Stored to enable re-resolution when variables are merged via extends.
    #[serde(skip)]
    pub(crate) raw_escape_regex_str: Option<Box<str>>,
}

/// An opaque ID for a [`Context`].
///
/// Two `u32`s rather than `usize`s: a set has nowhere near four billion
/// syntaxes or contexts, and every context and stack level carries these.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct ContextId {
    /// Index into [`SyntaxSet::syntaxes`]
    syntax_index: u32,

    /// Index into [`crate::parsing::LazyContexts::contexts`] for the [`Self::syntax_index`] syntax
    context_index: u32,
}

impl ContextId {
    pub(crate) fn new(syntax_index: usize, context_index: usize) -> ContextId {
        let narrow =
            |index: usize| u32::try_from(index).expect("a set holds fewer than 2^32 of these");
        ContextId {
            syntax_index: narrow(syntax_index),
            context_index: narrow(context_index),
        }
    }

    pub(crate) fn syntax_index(self) -> usize {
        self.syntax_index as usize
    }

    pub(crate) fn context_index(self) -> usize {
        self.context_index as usize
    }
}

/// The main data structure representing a syntax definition loaded from a
/// `.sublime-syntax` file
///
/// You'll probably only need these as references to be passed around to parsing code.
///
/// Some useful public fields are the `name` field which is a human readable name to display in
/// syntax lists, and the `hidden` field which means hide this syntax from any lists because it is
/// for internal use.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct SyntaxDefinition {
    pub name: String,
    pub file_extensions: Vec<String>,
    pub scope: Scope,
    pub first_line_match: Option<String>,
    pub hidden: bool,
    #[serde(serialize_with = "ordered_map")]
    pub variables: HashMap<String, String>,
    #[serde(serialize_with = "ordered_map")]
    pub contexts: HashMap<String, Context>,
    /// The syntax(es) this definition extends (e.g., "Packages/C/C.sublime-syntax").
    /// Can be a single path or a list of paths for multiple inheritance.
    #[serde(default)]
    pub extends: Vec<String>,
    /// The version of the sublime-syntax format (1 or 2). Default is 1.
    #[serde(default = "default_version")]
    pub version: u32,
}

fn default_version() -> u32 {
    1
}

fn one() -> usize {
    1
}

/// How a child context should merge with its parent during extends resolution.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum ContextMergeMode {
    /// Replace the parent context entirely (default behavior).
    #[default]
    Replace,
    /// Prepend child patterns before parent patterns.
    #[cfg(feature = "yaml-load")]
    Prepend,
    /// Append child patterns after parent patterns.
    #[cfg(feature = "yaml-load")]
    Append,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Context {
    pub meta_scope: Vec<Scope>,
    pub meta_content_scope: Vec<Scope>,
    /// Whether this context includes its syntax's prototype. `Some(bool)` carries the value
    /// set by the YAML (or inherited from a parent on an `extends:` / `meta_append` /
    /// `meta_prepend` merge). `None` means the field was never set explicitly and callers
    /// should treat it as `true` (Sublime's default — use `.unwrap_or(true)` at consumption
    /// points). Tracking unset separately lets an `extends` merge inherit the parent's
    /// value when the child doesn't restate it — the case that was miscompiling TSQL's
    /// `inside-like-single-quoted-string` `meta_append` against the SQL base that sets
    /// `meta_include_prototype: false`.
    pub meta_include_prototype: Option<bool>,
    pub clear_scopes: Option<ClearAmount>,
    /// This is filled in by the linker at link time
    /// for contexts that have `meta_include_prototype==true`
    /// and are not included from the prototype.
    pub prototype: Option<ContextId>,
    pub uses_backrefs: bool,

    pub patterns: Vec<Pattern>,

    /// How this context should be merged with a parent context during extends resolution.
    #[serde(skip)]
    pub(crate) merge_mode: ContextMergeMode,

    /// When true, this context's `meta_content_scope` (from embed_scope) should replace
    /// the embedded syntax's top-level scope rather than stacking with it. (v2 behavior)
    #[serde(default)]
    pub(crate) embed_scope_replaces: bool,

    /// The patterns in the order a parser tries them, includes
    /// followed. See `pattern_runs`.
    #[serde(skip)]
    pub(crate) runs: PatternRuns,
}

/// A run of consecutive match patterns in one context, in the
/// order `MatchIter` reaches them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PatternRun {
    pub(crate) context: ContextId,
    pub(crate) from: u32,
    pub(crate) to: u32,
}

/// A context's [`PatternRun`]s, worked out the first time a
/// parser asks. Derived from the patterns, so it has no say in equality.
#[derive(Clone, Debug, Default)]
pub(crate) struct PatternRuns(std::sync::OnceLock<Box<[PatternRun]>>);

impl PartialEq for PatternRuns {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for PatternRuns {}

impl Context {
    pub fn new(meta_include_prototype: Option<bool>) -> Context {
        Context {
            meta_scope: Vec::new(),
            meta_content_scope: Vec::new(),
            meta_include_prototype,
            clear_scopes: None,
            uses_backrefs: false,
            patterns: Vec::new(),
            prototype: None,
            merge_mode: ContextMergeMode::default(),
            embed_scope_replaces: false,
            runs: PatternRuns::default(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Pattern {
    Match(MatchPattern),
    Include(ContextReference),
    /// Like `Include`, but also applies the target syntax's `prototype` context.
    /// Created when `apply_prototype: true` is used with an `include` directive.
    IncludeWithPrototype(ContextReference),
}

/// Used to iterate over all the match patterns in a context
///
/// Basically walks the tree of patterns and include directives in the correct order.
#[derive(Debug)]
pub struct MatchIter<'a> {
    syntax_set: &'a SyntaxSet,
    // With each context's id, for `pattern_runs`; the one it
    // started from has none, since `context_iter` is handed only the context.
    ctx_stack: Vec<(Option<ContextId>, &'a Context)>,
    index_stack: Vec<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct MatchPattern {
    pub has_captures: bool,
    pub regex: Regex,
    pub scope: Vec<Scope>,
    pub captures: Option<CaptureMapping>,
    pub operation: MatchOperation,
    /// Boxed, since few rules have one and every rule would carry its size.
    pub with_prototype: Option<Box<ContextReference>>,
    /// Raw regex string as written in YAML, before variable resolution and transforms.
    /// Stored to enable re-resolution when variables are overridden via extends.
    #[serde(skip)]
    pub(crate) raw_regex_str: Option<Box<str>>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum ContextReference {
    #[non_exhaustive]
    Named(String),
    #[non_exhaustive]
    ByScope {
        scope: Scope,
        sub_context: Option<String>,
        /// `true` if this reference by scope is part of an `embed` for which
        /// there is an `escape`. In other words a reference for a context for
        /// which there "always is a way out". Enables falling back to `Plain
        /// Text` syntax in case the referenced scope is missing.
        with_escape: bool,
    },
    #[non_exhaustive]
    File {
        name: String,
        sub_context: Option<String>,
        /// Same semantics as for [`Self::ByScope::with_escape`].
        with_escape: bool,
    },
    #[non_exhaustive]
    Inline(String),
    #[non_exhaustive]
    Direct(ContextId),
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum MatchOperation {
    /// Pushes `ctx_refs`, after first popping `pop_count` contexts.
    ///
    /// `pop_count` is new, and it is not a `Set`. Sublime
    /// documents the difference — "for `push`, `embed` and `branch` actions, the
    /// pop treats the match as if it were a lookahead, which means the match
    /// will not receive the `meta_scope` of the contexts that are popped",
    /// whereas a `set` gives the match the meta scopes of both. The stack effect
    /// is identical, so only the trigger token's scopes tell them apart, which
    /// is why they need to be different variants rather than one with a count.
    /// `pop_count == 0` is an ordinary `push:`.
    Push {
        ctx_refs: Vec<ContextReference>,
        #[serde(default)]
        pop_count: usize,
    },
    /// Pops `pop_count` contexts off the stack, then pushes `ctx_refs`.
    /// A plain `set:` is `pop_count == 1`; `pop: N + set:` is `pop_count == N`.
    Set {
        ctx_refs: Vec<ContextReference>,
        #[serde(default = "one")]
        pop_count: usize,
    },
    Pop(usize),
    None,
    /// Branch with backtracking.
    /// Acts like Push for the first alternative, saving a checkpoint.
    /// If a `Fail` with the same name fires later, the next alternative is tried.
    Branch {
        name: String,
        alternatives: Vec<ContextReference>,
        /// Number of contexts to pop before pushing the branch alternative.
        /// In Sublime Text, `pop: N` combined with `branch:` pops N contexts
        /// then sets up the branch point.
        #[serde(default)]
        pop_count: usize,
    },
    /// Trigger backtracking to the named branch point.
    Fail(String),
    /// Embed contexts with a prioritized escape pattern.
    /// Unlike Push+with_prototype, the escape regex takes strict precedence
    /// over all other patterns — it is checked first and truncates the search
    /// region for normal patterns.
    Embed {
        contexts: Vec<ContextReference>,
        escape: Box<EscapeInfo>,
        /// Number of contexts to pop before pushing the embedded contexts.
        /// In Sublime Text, `pop: N` combined with `embed:` pops N contexts
        /// then pushes the embedded syntax with escape priority.
        #[serde(default)]
        pop_count: usize,
    },
}

impl<'a> Iterator for MatchIter<'a> {
    type Item = (&'a Context, usize);

    fn next(&mut self) -> Option<(&'a Context, usize)> {
        self.next_with_id()
            .map(|(_, context, index)| (context, index))
    }
}

impl<'a> MatchIter<'a> {
    /// An `include` of a context the walk is already inside adds only
    /// patterns the walk yields anyway, and following it never ends (#709).
    fn enter(&mut self, id: ContextId, context: &'a Context) {
        if self
            .ctx_stack
            .iter()
            .any(|(_, open)| std::ptr::eq(*open, context))
        {
            return;
        }
        self.ctx_stack.push((Some(id), context));
        self.index_stack.push(0);
    }

    fn next_with_id(&mut self) -> Option<(Option<ContextId>, &'a Context, usize)> {
        loop {
            if self.ctx_stack.is_empty() {
                return None;
            }
            // uncomment for debugging infinite recursion
            // println!("{:?}", self.index_stack);
            // use std::thread::sleep_ms;
            // sleep_ms(500);
            let last_index = self.ctx_stack.len() - 1;
            let (id, context) = self.ctx_stack[last_index];
            let index = self.index_stack[last_index];
            self.index_stack[last_index] = index + 1;
            if index < context.patterns.len() {
                match context.patterns[index] {
                    Pattern::Match(_) => {
                        return Some((id, context, index));
                    }
                    Pattern::Include(ref ctx_ref) => {
                        let (context_id, ctx_ptr) = match *ctx_ref {
                            ContextReference::Direct(ref context_id) => (
                                *context_id,
                                self.syntax_set.get_context(context_id).unwrap(),
                            ),
                            _ => return self.next_with_id(), // skip this and move onto the next one
                        };
                        self.enter(context_id, ctx_ptr);
                    }
                    Pattern::IncludeWithPrototype(ref ctx_ref) => {
                        let context_id = match *ctx_ref {
                            ContextReference::Direct(ref id) => id,
                            _ => return self.next_with_id(),
                        };
                        let ctx_ptr = self.syntax_set.get_context(context_id).unwrap();
                        // The included context goes on first,
                        // and the prototype on top of it. `ctx_stack` is a
                        // stack — `next` reads its *last* entry — so whatever
                        // is pushed last is iterated first, and pushing the
                        // prototype first put its patterns after every one of
                        // the included context's. A prototype outranks the
                        // context it is attached to (`find_best_match` chains
                        // `cur_prototype` before `cur_context` for exactly
                        // that reason), and at an equal start position the
                        // earlier pattern wins, so the order was the whole
                        // difference: HAML's `- include:
                        // scope:source.ruby.rails.embedded.haml` with
                        // `apply_prototype: true` never saw that syntax's
                        // prototype rule for a line-ending `|`, and Ruby's
                        // bitwise-or rule took it instead.
                        //
                        // Also include the external syntax's prototype if the context allows it
                        self.enter(*context_id, ctx_ptr);
                        if ctx_ptr.meta_include_prototype.unwrap_or(true) {
                            if let Some(ref proto_id) = ctx_ptr.prototype {
                                let proto_ctx = self.syntax_set.get_context(proto_id).unwrap();
                                self.enter(*proto_id, proto_ctx);
                            }
                        }
                    }
                }
            } else {
                self.ctx_stack.pop();
                self.index_stack.pop();
            }
        }
    }
}

/// Returns an iterator over all the match patterns in this context.
///
/// It recursively follows include directives. Can only be run on contexts that have already been
/// linked up.
pub fn context_iter<'a>(syntax_set: &'a SyntaxSet, context: &'a Context) -> MatchIter<'a> {
    MatchIter {
        syntax_set,
        ctx_stack: vec![(None, context)],
        index_stack: vec![0],
    }
}

/// What [`context_iter`] would walk from the context at `id`,
/// as runs of consecutive patterns, worked out once and kept on the context.
///
/// Walking it again for every token was a fifth of the parse: two `Vec`s and
/// a lookup per `include`, for an order that cannot change once linked.
pub(crate) fn pattern_runs(
    syntax_set: &SyntaxSet,
    id: ContextId,
) -> Result<&[PatternRun], ParsingError> {
    let context = syntax_set.get_context(&id)?;
    Ok(context.runs.0.get_or_init(|| {
        let mut walk = MatchIter {
            syntax_set,
            ctx_stack: vec![(Some(id), context)],
            index_stack: vec![0],
        };
        let mut runs: Vec<PatternRun> = Vec::new();
        while let Some((at, _, index)) = walk.next_with_id() {
            // Only the context the walk started from has no id, and it is `id`.
            let at = at.unwrap_or(id);
            let index = index as u32;
            match runs.last_mut() {
                Some(run) if run.context == at && run.to == index => run.to += 1,
                _ => runs.push(PatternRun {
                    context: at,
                    from: index,
                    to: index + 1,
                }),
            }
        }
        runs.into_boxed_slice()
    }))
}

impl Context {
    /// Returns the match pattern at an index
    pub fn match_at(&self, index: usize) -> Result<&MatchPattern, ParsingError> {
        match self.patterns[index] {
            Pattern::Match(ref match_pat) => Ok(match_pat),
            _ => Err(ParsingError::BadMatchIndex(index)),
        }
    }
}

impl ContextReference {
    /// find the pointed to context
    pub fn resolve<'a>(&self, syntax_set: &'a SyntaxSet) -> Result<&'a Context, ParsingError> {
        match *self {
            ContextReference::Direct(ref context_id) => syntax_set.get_context(context_id),
            _ => Err(ParsingError::UnresolvedContextReference(self.clone())),
        }
    }

    /// get the context ID this reference points to
    pub fn id(&self) -> Result<ContextId, ParsingError> {
        match *self {
            ContextReference::Direct(ref context_id) => Ok(*context_id),
            _ => Err(ParsingError::UnresolvedContextReference(self.clone())),
        }
    }
}

pub(crate) fn substitute_backrefs_in_regex<F>(regex_str: &str, substituter: F) -> String
where
    F: Fn(usize) -> Option<String>,
{
    let mut reg_str = String::with_capacity(regex_str.len());

    let mut last_was_escape = false;
    for c in regex_str.chars() {
        if last_was_escape && c.is_ascii_digit() {
            let val = c.to_digit(10).unwrap() as usize;
            if let Some(sub) = substituter(val) {
                reg_str.push_str(&sub);
            }
        } else if last_was_escape {
            reg_str.push('\\');
            reg_str.push(c);
        } else if c != '\\' {
            reg_str.push(c);
        }

        last_was_escape = c == '\\' && !last_was_escape;
    }
    if last_was_escape {
        reg_str.push('\\');
    }
    reg_str
}

impl MatchPattern {
    pub fn new(
        has_captures: bool,
        regex_str: String,
        scope: Vec<Scope>,
        captures: Option<CaptureMapping>,
        operation: MatchOperation,
        with_prototype: Option<ContextReference>,
    ) -> MatchPattern {
        MatchPattern {
            has_captures,
            regex: Regex::new(regex_str),
            scope,
            captures,
            operation,
            with_prototype: with_prototype.map(Box::new),
            raw_regex_str: None,
        }
    }

    #[cfg(feature = "yaml-load")]
    pub(crate) fn new_with_raw(
        has_captures: bool,
        regex_str: String,
        raw_regex_str: String,
        scope: Vec<Scope>,
        captures: Option<CaptureMapping>,
        operation: MatchOperation,
        with_prototype: Option<ContextReference>,
    ) -> MatchPattern {
        MatchPattern {
            has_captures,
            regex: Regex::new(regex_str),
            scope,
            captures,
            operation,
            with_prototype: with_prototype.map(Box::new),
            raw_regex_str: Some(raw_regex_str.into()),
        }
    }

    /// Used by the parser to compile a regex which needs to reference
    /// regions from another matched pattern.
    pub fn regex_with_refs(&self, region: &Region, text: &str) -> Regex {
        let new_regex = substitute_backrefs_in_regex(self.regex.regex_str(), |i| {
            region.pos(i).map(|(start, end)| escape(&text[start..end]))
        });

        // No prefilter. This pattern is rebuilt at every
        // token it is tried at, so working one out costs a `regex-syntax`
        // parse per token to save at most a single search.
        Regex::new_unfiltered(new_regex)
    }

    pub fn regex(&self) -> &Regex {
        &self.regex
    }
}

/// Serialize the provided map in natural key order, so that it's deterministic when dumping.
pub(crate) fn ordered_map<K, V, S>(map: &HashMap<K, V>, serializer: S) -> Result<S::Ok, S::Error>
where
    S: Serializer,
    K: Eq + Hash + Ord + Serialize,
    V: Serialize,
{
    let ordered: BTreeMap<_, _> = map.iter().collect();
    ordered.serialize(serializer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn can_compile_refs() {
        let pat = MatchPattern {
            has_captures: true,
            regex: Regex::new(r"lol \\ \2 \1 '\9' \wz".into()),
            scope: vec![],
            captures: None,
            operation: MatchOperation::None,
            with_prototype: None,
            raw_regex_str: None,
        };
        let r = Regex::new(r"(\\\[\]\(\))(b)(c)(d)(e)".into());
        let s = r"\[]()bcde";
        let mut region = Region::new();
        let matched = r.search(s, 0, s.len(), Some(&mut region), true);
        assert!(matched);

        let regex_with_refs = pat.regex_with_refs(&region, s);
        assert_eq!(regex_with_refs.regex_str(), r"lol \\ b \\\[\]\(\) '' \wz");
    }
}
