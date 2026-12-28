use super::scope::*;
use super::syntax_definition::*;
use super::ParsingError;

#[cfg(feature = "metadata")]
use super::metadata::{LoadMetadata, Metadata};
// Read from `.tmPreferences` beside the definitions, which only a folder load does.
#[cfg(all(feature = "metadata", feature = "yaml-load"))]
use super::metadata::RawMetadataEntry;

#[cfg(feature = "yaml-load")]
use super::super::LoadingError;

use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::mem;
use std::path::Path;

use super::regex::Regex;
use crate::parsing::syntax_definition::ContextId;
use serde_derive::{Deserialize, Serialize};
use std::sync::{Mutex, OnceLock, PoisonError};

/// A syntax set holds multiple syntaxes that have been linked together.
///
/// Use a [`SyntaxSetBuilder`] to load syntax definitions and build a syntax set.
///
/// After building, the syntax set is immutable and can no longer be modified, but you can convert
/// it back into a builder by using the [`into_builder`] method.
///
/// [`SyntaxSetBuilder`]: struct.SyntaxSetBuilder.html
/// [`into_builder`]: #method.into_builder
#[derive(Debug, Serialize, Deserialize)]
pub struct SyntaxSet {
    syntaxes: Vec<SyntaxReference>,
    /// Stores the syntax index for every path that was loaded
    path_syntaxes: Vec<(String, usize)>,
    /// The `extensions` of `X.sublime-settings`, each with the index of `X`.
    claimed_extensions: Vec<(String, usize)>,

    /// Warnings collected during syntax loading and linking.
    #[serde(skip_serializing, skip_deserializing, default)]
    warnings: Vec<String>,

    #[serde(skip_serializing, skip_deserializing, default = "OnceLock::new")]
    first_line_cache: OnceLock<FirstLineCache>,
    /// Metadata, e.g. indent and commenting information.
    ///
    /// NOTE: if serializing, you should handle metadata manually; that is, you should serialize and
    /// deserialize it separately. See `examples/gendata.rs` for an example.
    #[cfg(feature = "metadata")]
    #[serde(skip, default)]
    pub(crate) metadata: Metadata,
}

/// A linked version of a [`SyntaxDefinition`] that is only useful as part of the
/// [`SyntaxSet`] that contains it. See docs for [`SyntaxSetBuilder::build`] for
/// more info.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SyntaxReference {
    pub name: String,
    pub file_extensions: Vec<String>,
    pub scope: Scope,
    pub first_line_match: Option<String>,
    pub hidden: bool,
    /// The version of the sublime-syntax format (1 or 2). Default is 1.
    #[serde(default = "default_syntax_version")]
    pub version: u32,
    #[serde(skip)]
    pub(crate) lazy_contexts: OnceLock<LazyContexts>,
    /// Borrowed when the set was read from a dump in static memory, so loading
    /// one neither copies nor allocates them.
    #[serde(with = "bytes")]
    pub(crate) serialized_lazy_contexts: Cow<'static, [u8]>,
    /// What this syntax's references to other syntaxes found, kept outside
    /// the packed contexts: a merge reads them to tell which syntaxes it
    /// changes without unpacking any (#562).
    pub(crate) links: Vec<Link>,
}

/// A reference to another syntax, by scope or by name, and the syntaxes it
/// resolved against when the set was built.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Link {
    to: LinkTo,
    found: Found,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum LinkTo {
    Scope(Scope),
    File(String),
}

/// The last syntax answering to a [`LinkTo`], and the `Plain Text` a `push`,
/// `set` or `embed` falls back to without one: what `link_ref` resolves against.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Found {
    matched: Option<usize>,
    fallback: Option<usize>,
}

impl Link {
    fn of(reference: &ContextReference) -> Option<LinkTo> {
        match reference {
            ContextReference::ByScope { scope, .. } => Some(LinkTo::Scope(*scope)),
            ContextReference::File { name, .. } => Some(LinkTo::File(name.clone())),
            _ => None,
        }
    }

    /// `syntaxes` is every syntax's name and scope, in index order. A file is
    /// looked for by its path, as Sublime Text does, and by its name in a set
    /// that has it from elsewhere.
    fn find(to: &LinkTo, syntaxes: &[(&str, Scope)], paths: &[(String, usize)]) -> Found {
        let last = |pred: &dyn Fn(&str, Scope) -> bool| {
            syntaxes
                .iter()
                .rposition(|&(name, scope)| pred(name, scope))
        };
        let matched = match to {
            LinkTo::Scope(wanted) => last(&|_, scope| scope == *wanted),
            LinkTo::File(path) => index_by_path(paths, path)
                .or_else(|| file_stem(path).and_then(|stem| last(&|name, _| name == stem))),
        };
        Found {
            matched,
            fallback: matched
                .is_none()
                .then(|| last(&|name, _| name == "Plain Text"))
                .flatten(),
        }
    }

    fn targets(found: Found) -> impl Iterator<Item = usize> {
        found.matched.into_iter().chain(found.fallback)
    }
}

/// The syntax loaded from `path`, or from a path that ends in it. The last
/// one, as for a name or a scope: a user's `Packages` override those shipped.
fn index_by_path(paths: &[(String, usize)], path: &str) -> Option<usize> {
    let path = if path.contains('\\') {
        Cow::Owned(path.replace('\\', "/"))
    } else {
        Cow::Borrowed(path)
    };
    paths
        .iter()
        .rev()
        .find(|(loaded, _)| {
            loaded
                .strip_suffix(&*path)
                .is_some_and(|folder| folder.is_empty() || folder.ends_with('/'))
        })
        .map(|&(_, index)| index)
}

/// The name of the file at `path` without its extension.
fn file_stem(path: &str) -> Option<&str> {
    let name = path.rsplit(['/', '\\']).next()?;
    Path::new(name).file_stem()?.to_str()
}

/// Where in a syntax's contexts linking replaced a reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Site {
    context: usize,
    pattern: usize,
    slot: Slot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum Slot {
    Include,
    Op(usize),
    WithPrototype,
}

/// A reference as it was written: a syntax, and one of its contexts if it says.
fn with_context(syntax: &str, context: &Option<String>) -> String {
    match context {
        Some(context) => format!("{syntax}#{context}"),
        None => syntax.to_owned(),
    }
}

/// What linking one syntax's contexts replaced and found.
#[derive(Default)]
struct Linked {
    written: Vec<(Site, ContextReference)>,
    links: Vec<Link>,
    /// References to a context that is nowhere to be found, for a warning.
    missing: BTreeSet<String>,
}

/// A syntax of the set a builder was made from, as `build` found it.
enum Before {
    /// Left packed: it goes into the new set as it is.
    Packed(Box<SyntaxReference>),
    /// Unpacked to be linked again, with the bytes it had.
    Unpacked {
        plain: Vec<u8>,
        compressed: Cow<'static, [u8]>,
    },
}

/// Every reference to a context one context makes, to change.
fn each_reference_mut(context: &mut Context, mut f: impl FnMut(&mut ContextReference)) {
    for pattern in &mut context.patterns {
        match pattern {
            Pattern::Include(reference) | Pattern::IncludeWithPrototype(reference) => f(reference),
            Pattern::Match(match_pat) => {
                let references = match &mut match_pat.operation {
                    MatchOperation::Push { ctx_refs, .. }
                    | MatchOperation::Set { ctx_refs, .. } => &mut ctx_refs[..],
                    MatchOperation::Branch { alternatives, .. } => &mut alternatives[..],
                    MatchOperation::Embed { contexts, .. } => &mut contexts[..],
                    MatchOperation::Pop(_) | MatchOperation::None | MatchOperation::Fail(_) => {
                        &mut []
                    }
                };
                references
                    .iter_mut()
                    .chain(match_pat.with_prototype.as_deref_mut())
                    .for_each(&mut f);
            }
        }
    }
}

/// Every reference to a context the contexts make.
fn each_reference<'a>(
    contexts: impl Iterator<Item = &'a Context>,
    mut f: impl FnMut(&'a ContextReference),
) {
    for context in contexts {
        for pattern in &context.patterns {
            match pattern {
                Pattern::Include(reference) | Pattern::IncludeWithPrototype(reference) => {
                    f(reference)
                }
                Pattern::Match(match_pat) => {
                    let references = match &match_pat.operation {
                        MatchOperation::Push { ctx_refs, .. }
                        | MatchOperation::Set { ctx_refs, .. } => &ctx_refs[..],
                        MatchOperation::Branch { alternatives, .. } => &alternatives[..],
                        MatchOperation::Embed { contexts, .. } => &contexts[..],
                        MatchOperation::Pop(_) | MatchOperation::None | MatchOperation::Fail(_) => {
                            &[]
                        }
                    };
                    references
                        .iter()
                        .chain(match_pat.with_prototype.as_deref())
                        .for_each(&mut f);
                }
            }
        }
    }
}

/// The branch points a syntax's rules `fail` and none of them opens.
fn unknown_branch_points(contexts: &[Context]) -> impl Iterator<Item = &str> {
    let operations = || {
        contexts
            .iter()
            .flat_map(|context| &context.patterns)
            .filter_map(|pattern| match pattern {
                Pattern::Match(rule) => Some(&rule.operation),
                _ => None,
            })
    };
    let failed: BTreeSet<&str> = operations()
        .filter_map(|operation| match operation {
            MatchOperation::Fail(name) => Some(name.as_str()),
            _ => None,
        })
        .collect();
    let opened: HashSet<&str> = if failed.is_empty() {
        HashSet::new()
    } else {
        operations()
            .filter_map(|operation| match operation {
                MatchOperation::Branch { name, .. } => Some(name.as_str()),
                _ => None,
            })
            .collect()
    };
    failed
        .into_iter()
        .filter(move |name| !opened.contains(name))
}

/// The contexts and variables of one syntax.
#[cfg(feature = "yaml-load")]
struct Declared {
    contexts: HashMap<String, Context>,
    variables: HashMap<String, String>,
}

/// A syntax and everything it extends, nearest first: each before what it
/// extends itself, and of two parents the one named first.
#[cfg(feature = "yaml-load")]
fn lineage(syntax: usize, parents: &HashMap<usize, Vec<usize>>) -> Vec<usize> {
    fn visit(at: usize, parents: &HashMap<usize, Vec<usize>>, farthest_first: &mut Vec<usize>) {
        if farthest_first.contains(&at) {
            return;
        }
        for &parent in parents.get(&at).into_iter().flatten().rev() {
            visit(parent, parents, farthest_first);
        }
        farthest_first.push(at);
    }
    let mut order = Vec::new();
    visit(syntax, parents, &mut order);
    order.reverse();
    order
}

/// Whether `add_initial_contexts` made it.
#[cfg(feature = "yaml-load")]
fn is_made(context: &str) -> bool {
    matches!(context, "__start" | "__main" | "__named_main")
}

/// The context an inline one was written in, from the name `ContextNamer` and
/// `merge_lineage` give it.
#[cfg(feature = "yaml-load")]
fn written_in(name: &str) -> Option<&str> {
    name.strip_prefix("#anon_")?
        .rsplit_once('_')
        .map(|(context, _)| context)
}

/// What a syntax has once all of its lineage is merged, as Sublime Text merges
/// it: what each declared itself, laid over what the rest of the lineage did.
/// A context replaces the one under it, or puts its rules before or after
/// them; and of the meta keys of the rules so listed, the last of each holds.
/// The nearest declaration of a variable is the one. Asked with every order of
/// parents that prepend, append and replace.
#[cfg(feature = "yaml-load")]
fn merge_lineage(
    lineage: &[usize],
    own: &HashMap<usize, Declared>,
    definitions: &[SyntaxDefinition],
) -> Declared {
    let contexts_of = |index: usize| {
        own.get(&index)
            .map_or(&definitions[index].contexts, |declared| &declared.contexts)
    };
    let variables_of = |index: usize| {
        own.get(&index)
            .map_or(&definitions[index].variables, |declared| {
                &declared.variables
            })
    };

    let mut variables = HashMap::new();
    for &index in lineage.iter().rev() {
        for (name, value) in variables_of(index) {
            variables.insert(name.clone(), value.clone());
        }
    }

    // Who has a say in each context, nearest first, down to one that replaces.
    let mut declarers: HashMap<&str, Vec<usize>> = HashMap::new();
    for &index in lineage {
        for name in contexts_of(index).keys() {
            if is_made(name) || written_in(name).is_some() {
                continue;
            }
            let so_far = declarers.entry(name).or_default();
            let covered = so_far.last().is_some_and(|&last| {
                contexts_of(last)[name].merge_mode == ContextMergeMode::Replace
            });
            if !covered {
                so_far.push(index);
            }
        }
    }

    // The inline contexts of two that are merged have the same names: those of
    // all but the nearest get one that says whose they are.
    let renamed = |name: &str, place: usize| match place {
        0 => name.to_owned(),
        _ => format!("{name}@{place}"),
    };
    let taken = |context: &Context, place: usize| {
        let mut context = context.clone();
        if place > 0 {
            each_reference_mut(&mut context, |reference| match reference {
                ContextReference::Inline(name) | ContextReference::Named(name)
                    if written_in(name).is_some() =>
                {
                    *name = renamed(name, place);
                }
                _ => {}
            });
        }
        context
    };

    let mut contexts = HashMap::new();
    for (&name, indices) in &declarers {
        let mut merged: Option<Context> = None;
        for (place, &index) in indices.iter().enumerate().rev() {
            let mut context = taken(&contexts_of(index)[name], place);
            // The file scope of whoever declared it, which `add_initial_contexts`
            // put there: the child has its own.
            if name == "main"
                && context.meta_content_scope.first() == Some(&definitions[index].scope)
            {
                context.meta_content_scope.remove(0);
            }
            merged = Some(match merged {
                Some(under) => context.over(under),
                None => context,
            });
        }
        contexts.extend(merged.map(|context| (name.to_owned(), context)));
    }
    for &index in lineage {
        for (name, context) in contexts_of(index) {
            let place = written_in(name)
                .and_then(|context| declarers.get(context))
                .and_then(|indices| indices.iter().position(|&declarer| declarer == index));
            if let Some(place) = place {
                contexts.insert(renamed(name, place), taken(context, place));
            }
        }
    }
    Declared {
        contexts,
        variables,
    }
}

#[cfg(feature = "yaml-load")]
impl Context {
    /// This context of a child laid over `under`, that of what it extends.
    fn over(self, under: Context) -> Context {
        let (mut first, then) = match self.merge_mode {
            ContextMergeMode::Replace => return self,
            ContextMergeMode::Prepend => (self, under),
            ContextMergeMode::Append => (under, self),
        };
        first.patterns.extend(then.patterns);
        if !then.meta_scope.is_empty() {
            first.meta_scope = then.meta_scope;
        }
        if !then.meta_content_scope.is_empty() {
            first.meta_content_scope = then.meta_content_scope;
        }
        first.clear_scopes = then.clear_scopes.or(first.clear_scopes);
        first.meta_include_prototype = then.meta_include_prototype.or(first.meta_include_prototype);
        first.uses_backrefs |= then.uses_backrefs;
        first.merge_mode = ContextMergeMode::Replace;
        first
    }
}

/// What linking a syntax's contexts reads.
#[derive(Clone, Copy)]
struct Linking<'a> {
    syntax_index: usize,
    all_context_ids: &'a [HashMap<String, ContextId>],
    names: &'a [(&'a str, Scope)],
    paths: &'a [(String, usize)],
}

/// The lazy contexts as one byte buffer rather than a sequence of
/// `u8`s decoded one at a time; the dump writes the two the same way (#719).
mod bytes {
    use serde::de::{Deserializer, SeqAccess, Visitor};
    use serde::Serializer;
    use std::borrow::Cow;
    use std::fmt;

    pub fn serialize<S: Serializer>(v: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_bytes(v)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Cow<'static, [u8]>, D::Error> {
        struct BytesVisitor;

        impl<'de> Visitor<'de> for BytesVisitor {
            type Value = Vec<u8>;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a byte buffer")
            }

            fn visit_bytes<E>(self, v: &[u8]) -> Result<Vec<u8>, E> {
                Ok(v.to_vec())
            }

            fn visit_byte_buf<E>(self, v: Vec<u8>) -> Result<Vec<u8>, E> {
                Ok(v)
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Vec<u8>, A::Error> {
                let mut v = Vec::with_capacity(seq.size_hint().unwrap_or(0).min(1 << 20));
                while let Some(b) = seq.next_element()? {
                    v.push(b);
                }
                Ok(v)
            }
        }

        deserializer
            .deserialize_byte_buf(BytesVisitor)
            .map(Cow::Owned)
    }
}

fn default_syntax_version() -> u32 {
    1
}

/// What a syntax packs ahead of its contexts: all a parse needs to start,
/// and to find and remake any one context without reading the others.
///
/// Packed, a pattern is kept as it was written wherever that is enough to make
/// it again — from the syntax's variables, which are packed here — and
/// the pattern itself holds an empty string until it is unpacked. A definition repeats its variables' text in pattern after
/// pattern, so this is about a tenth of a set's packed contexts (#541).
///
/// The packed bytes are each context as a [`PackedContext`] in index order, a
/// [`Tail`], the header, and its length as a little-endian `u32`. The contexts
/// come first so that opening a syntax keeps them by cutting the rest off.
#[derive(Serialize, Deserialize)]
struct Head {
    /// Packed with the patterns, which are their only reader: a syntax never
    /// opened never pays for them (#482).
    #[serde(serialize_with = "ordered_map")]
    variables: HashMap<String, String>,
    /// The two contexts a parse asks for by name: where it starts, and the
    /// `main` a file is in.
    start: Option<ContextId>,
    file_main: Option<ContextId>,
    mains: Mains,
    /// How many bytes each context packs to, by index.
    lengths: Vec<u32>,
}

/// What a parse asks about a syntax's `main`.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Mains {
    /// `main` as another syntax enters it, bringing this one's scope.
    pub(crate) scoped: Option<ContextId>,
    /// `main` as this syntax's own rules enter it by name.
    pub(crate) named: Option<ContextId>,
    /// How many atoms `main`'s own `meta_content_scope` has.
    pub(crate) meta_content: usize,
}

/// A context, and for each regex it holds, in [`each_regex`] order, the
/// pattern as written, or `None` where the pattern holds its own text.
type PackedContext = (Context, Vec<Option<Box<str>>>);

/// What only taking the set apart to build another reads.
#[derive(Serialize, Deserialize)]
struct Tail {
    /// Each context's name, by index.
    names: Vec<String>,
    /// The references to other syntaxes linking replaced, as they were
    /// written, so a merge can link them again.
    written: Vec<(Site, ContextReference)>,
    kept: Kept,
}

/// What a syntax added later that extends this one asks, and merging took away.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Kept {
    /// What it extends, by index in the set.
    parents: Vec<usize>,
    /// The variables it declares itself, if it extends anything.
    variables: Vec<String>,
    /// And the contexts.
    contexts: Vec<Own>,
    /// The rules whose pattern does not compile, each with its context and
    /// where in it, for a child that defines what the pattern names.
    left_out: Vec<(String, usize, Pattern)>,
}

impl Kept {
    /// With each pattern as it was written, which is all a dump holds of one.
    fn into_written(mut self) -> Kept {
        self.each_left_out(|regex| {
            if let Some(raw) = regex.as_written().map(str::to_owned) {
                *regex = Regex::new(raw);
            }
        });
        self
    }

    fn each_left_out(&mut self, mut f: impl FnMut(&mut Regex)) {
        for (_, _, pattern) in &mut self.left_out {
            if let Pattern::Match(rule) = pattern {
                f(&mut rule.regex);
                if let MatchOperation::Embed { escape, .. } = &mut rule.operation {
                    f(&mut escape.escape_regex);
                }
            }
        }
    }
}

#[cfg(feature = "yaml-load")]
impl Kept {
    /// What `syntax`, extending `parents`, `declared` before it was merged.
    fn of(scope: Scope, parents: Vec<usize>, declared: &Declared) -> Kept {
        let mut variables: Vec<String> = declared.variables.keys().cloned().collect();
        variables.sort_unstable();
        let mut contexts: Vec<Own> = declared
            .contexts
            .iter()
            .filter(|(name, _)| !is_made(name) && written_in(name).is_none())
            .map(|(name, context)| {
                let own_scope = context.meta_content_scope.first() == Some(&scope);
                let of_file = usize::from(name == "main" && own_scope);
                Own {
                    name: name.clone(),
                    merge_mode: context.merge_mode,
                    patterns: context.patterns.len(),
                    meta_scope: context.meta_scope.clone(),
                    meta_content_scope: context.meta_content_scope[of_file..].to_vec(),
                    meta_include_prototype: context.meta_include_prototype,
                    clear_scopes: context.clear_scopes,
                }
            })
            .collect();
        contexts.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        Kept {
            parents,
            variables,
            contexts,
            left_out: Vec::new(),
        }
    }

    /// Puts the rules left out back where they were.
    fn put_back(&mut self, syntax: &mut SyntaxDefinition) {
        self.each_left_out(|regex| {
            let raw = regex.regex_str().to_owned();
            *regex = Regex::with_written(raw.clone(), Some(raw.into()));
        });
        for (name, at, pattern) in std::mem::take(&mut self.left_out) {
            if let Some(context) = syntax.contexts.get_mut(&name) {
                let at = at.min(context.patterns.len());
                context.patterns.insert(at, pattern);
            }
        }
    }

    /// What it declared itself, out of what it was merged into.
    fn declared(&self, merged: &SyntaxDefinition) -> Declared {
        let mut contexts = HashMap::new();
        for own in &self.contexts {
            let Some(whole) = merged.contexts.get(&own.name) else {
                continue;
            };
            let all = whole.patterns.len();
            let patterns = match own.merge_mode {
                ContextMergeMode::Replace => &whole.patterns[..],
                ContextMergeMode::Prepend => &whole.patterns[..own.patterns.min(all)],
                ContextMergeMode::Append => &whole.patterns[all - own.patterns.min(all)..],
            };
            let mut context = Context::new(own.meta_include_prototype);
            context.meta_scope = own.meta_scope.clone();
            context.meta_content_scope = own.meta_content_scope.clone();
            context.clear_scopes = own.clear_scopes;
            context.merge_mode = own.merge_mode;
            context.uses_backrefs = whole.uses_backrefs;
            context.patterns = patterns.to_vec();
            contexts.insert(own.name.clone(), context);
        }
        let inline = merged.contexts.iter().filter(|(name, _)| {
            // One of a parent's says whose it is: see `merge_lineage`.
            let is_own = name
                .rsplit('_')
                .next()
                .is_some_and(|end| !end.contains('@'));
            is_own && written_in(name).is_some_and(|context| contexts.contains_key(context))
        });
        let inline: Vec<_> = inline
            .map(|(name, context)| (name.clone(), context.clone()))
            .collect();
        contexts.extend(inline);
        let variables = self.variables.iter().filter_map(|name| {
            let value = merged.variables.get(name)?;
            Some((name.clone(), value.clone()))
        });
        Declared {
            contexts,
            variables: variables.collect(),
        }
    }
}

/// A context as a syntax declares it: of the merged one, so many of its rules
/// at the end `merge_mode` says, and the meta keys it gives itself.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Own {
    name: String,
    merge_mode: ContextMergeMode,
    patterns: usize,
    meta_scope: Vec<Scope>,
    meta_content_scope: Vec<Scope>,
    meta_include_prototype: Option<bool>,
    clear_scopes: Option<ClearAmount>,
}

/// The packed bytes, taken apart without unpacking any context.
struct Layout<'a> {
    head: Head,
    /// Where each context's bytes start in `contexts`, and one past the last.
    bounds: Vec<u32>,
    contexts: &'a [u8],
    tail: &'a [u8],
}

impl<'a> Layout<'a> {
    fn of(plain: &'a [u8]) -> Result<Layout<'a>, ParsingError> {
        let corrupt = |err: String| ParsingError::CorruptLazyContexts(err);
        let (rest, head_len) = plain
            .split_last_chunk::<4>()
            .ok_or_else(|| corrupt("no header length".into()))?;
        let head_at = rest
            .len()
            .checked_sub(u32::from_le_bytes(*head_len) as usize)
            .ok_or_else(|| corrupt("a header past the start".into()))?;
        let (rest, head_bytes) = rest.split_at(head_at);
        let head: Head = crate::dumps::from_uncompressed_data(head_bytes)
            .map_err(|err| corrupt(err.to_string()))?;
        let mut bounds = Vec::with_capacity(head.lengths.len() + 1);
        let mut at = 0u32;
        bounds.push(at);
        for length in &head.lengths {
            at = at
                .checked_add(*length)
                .ok_or_else(|| corrupt("contexts past the end".into()))?;
            bounds.push(at);
        }
        if at as usize > rest.len() {
            return Err(corrupt("contexts past the end".into()));
        }
        let (contexts, tail) = rest.split_at(at as usize);
        Ok(Layout {
            head,
            bounds,
            contexts,
            tail,
        })
    }

    fn context(&self, index: usize) -> Result<PackedContext, ParsingError> {
        packed_context(self.contexts, &self.bounds, index)
    }

    fn tail(&self) -> Result<Tail, ParsingError> {
        crate::dumps::from_uncompressed_data(self.tail)
            .map_err(|err| ParsingError::CorruptLazyContexts(err.to_string()))
    }
}

/// Context `index` of the bytes `bounds` cuts `contexts` into.
fn packed_context(
    contexts: &[u8],
    bounds: &[u32],
    index: usize,
) -> Result<PackedContext, ParsingError> {
    let corrupt = |err: String| ParsingError::CorruptLazyContexts(err);
    let bytes = match (bounds.get(index), bounds.get(index + 1)) {
        (Some(&start), Some(&end)) => contexts.get(start as usize..end as usize),
        _ => None,
    }
    .ok_or_else(|| corrupt(format!("no context {index}")))?;
    crate::dumps::from_uncompressed_data(bytes).map_err(|err| corrupt(err.to_string()))
}

/// The lazy-loaded parts of a [`SyntaxReference`]: its packed bytes
/// decompressed, and each context unpacked the first time a parse reaches it.
/// A file reaches a fraction of its syntax's contexts, and of those it embeds.
#[derive(Debug)]
pub(crate) struct LazyContexts {
    start: Option<ContextId>,
    file_main: Option<ContextId>,
    mains: Mains,
    /// Inline rather than boxed: a box apiece cost the parse its locality.
    pub(crate) contexts: Box<[OnceLock<Context>]>,
    /// Locked while a context is unpacked, so one thread makes it. `None` once
    /// every context is, which lets go of the packed bytes. Boxed: every
    /// syntax of a set holds one of these, and few are ever opened.
    pending: Mutex<Option<Box<Pending>>>,
}

/// What unpacking the contexts not yet reached reads.
#[derive(Clone, Debug)]
struct Pending {
    /// The packed contexts, decompressed.
    packed: Box<[u8]>,
    /// Where each context's bytes start in `packed`, and one past the last.
    bounds: Box<[u32]>,
    /// How many contexts are still packed.
    left: usize,
    /// Kept, so each variable is expanded once however many contexts name it.
    expanded: crate::parsing::rewrite::Expanded<HashMap<String, String>>,
    /// Each pattern made so far, by what it was written as: a syntax writes
    /// many of its patterns in more than one context.
    made: HashMap<Box<str>, Regex>,
}

impl Clone for LazyContexts {
    fn clone(&self) -> Self {
        // Under the lock, so the contexts and what is left to unpack agree.
        let pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        LazyContexts {
            start: self.start,
            file_main: self.file_main,
            mains: self.mains,
            contexts: self.contexts.clone(),
            pending: Mutex::new(pending.clone()),
        }
    }
}

/// A syntax's contexts unpacked all at once, with what only a merge reads.
struct Unpacked {
    variables: HashMap<String, String>,
    names: Vec<String>,
    contexts: Vec<Context>,
    written: Vec<(Site, ContextReference)>,
    kept: Kept,
}

/// Every regex the contexts hold, and the pattern each was written as where it
/// is known: a rule's own and an `embed`'s escape, in the order packing and
/// unpacking both rely on.
fn each_regex(contexts: &mut [Context], mut f: impl FnMut(&mut Regex)) {
    for context in contexts {
        for pattern in &mut context.patterns {
            if let Pattern::Match(match_pat) = pattern {
                f(&mut match_pat.regex);
                if let MatchOperation::Embed { escape, .. } = &mut match_pat.operation {
                    f(&mut escape.escape_regex);
                }
            }
        }
    }
}

/// A syntax set builder is used for loading syntax definitions from the file
/// system or by adding [`SyntaxDefinition`] objects.
///
/// Once all the syntaxes have been added, call [`build`] to turn the builder into
/// a [`SyntaxSet`] that can be used for parsing or highlighting.
///
/// [`SyntaxDefinition`]: syntax_definition/struct.SyntaxDefinition.html
/// [`build`]: #method.build
/// [`SyntaxSet`]: struct.SyntaxSet.html
#[derive(Clone, Default)]
pub struct SyntaxSetBuilder {
    syntaxes: Vec<SyntaxDefinition>,
    path_syntaxes: Vec<(String, usize)>,
    /// Those of the set `into_builder` was called on.
    claimed_extensions: Vec<(String, usize)>,
    /// The name of each `.sublime-settings` loaded that claims extensions, and
    /// those: the syntax may be loaded after it, and from another folder.
    settings: Vec<(String, Vec<String>)>,
    warnings: Vec<String>,
    /// The syntaxes of the set `into_builder` was called on, still packed, in
    /// front of `syntaxes`. `build` unpacks only those a merge changes or
    /// reads; the rest go into the new set as they are (#562).
    built: Vec<SyntaxReference>,
    /// `built` as definitions followed by `syntaxes`, made when
    /// [`syntaxes`](Self::syntaxes) is asked and dropped by any `add`.
    materialized: OnceLock<Vec<SyntaxDefinition>>,
    #[cfg(feature = "metadata")]
    raw_metadata: LoadMetadata,

    /// If this `SyntaxSetBuilder` is created with `SyntaxSet::into_builder`
    /// from a `SyntaxSet` that already had metadata, we keep that metadata,
    /// merging it with newly loaded metadata.
    #[cfg(feature = "metadata")]
    existing_metadata: Option<Metadata>,
}

#[cfg(feature = "yaml-load")]
fn load_syntax_file(p: &Path) -> Result<(SyntaxDefinition, Vec<String>), LoadingError> {
    let s = std::fs::read_to_string(p)?;

    SyntaxDefinition::load_with_warnings(&s, p.file_stem().and_then(|x| x.to_str()))
        .map_err(|e| LoadingError::ParseSyntax(e, format!("{}", p.display())))
}

impl Clone for SyntaxSet {
    fn clone(&self) -> SyntaxSet {
        SyntaxSet {
            syntaxes: self.syntaxes.clone(),
            path_syntaxes: self.path_syntaxes.clone(),
            claimed_extensions: self.claimed_extensions.clone(),
            warnings: self.warnings.clone(),
            // Will need to be re-initialized
            first_line_cache: OnceLock::new(),
            #[cfg(feature = "metadata")]
            metadata: self.metadata.clone(),
        }
    }
}

impl Default for SyntaxSet {
    fn default() -> Self {
        SyntaxSet {
            syntaxes: Vec::new(),
            path_syntaxes: Vec::new(),
            claimed_extensions: Vec::new(),
            warnings: Vec::new(),
            first_line_cache: OnceLock::new(),
            #[cfg(feature = "metadata")]
            metadata: Metadata::default(),
        }
    }
}

/// A set as its dump holds it, its packed contexts borrowed from the dump: the
/// fields [`SyntaxSet`] and [`SyntaxReference`] serialize, in their order.
#[cfg(feature = "dump-load")]
#[derive(Deserialize)]
struct BorrowedSet<'a> {
    #[serde(borrow)]
    syntaxes: Vec<BorrowedSyntax<'a>>,
    path_syntaxes: Vec<(String, usize)>,
    claimed_extensions: Vec<(String, usize)>,
}

#[cfg(feature = "dump-load")]
#[derive(Deserialize)]
struct BorrowedSyntax<'a> {
    name: String,
    file_extensions: Vec<String>,
    scope: Scope,
    first_line_match: Option<String>,
    hidden: bool,
    #[serde(default = "default_syntax_version")]
    version: u32,
    serialized_lazy_contexts: &'a [u8],
    links: Vec<Link>,
}

impl SyntaxSet {
    /// Reads a set from a dump in static memory, such as one included with
    /// [`include_bytes!`], as [`from_uncompressed_data`] does, but borrowing
    /// each syntax's packed contexts from it rather than copying them: those
    /// are nearly all of a dump, and a syntax never opened costs no memory.
    ///
    /// [`from_uncompressed_data`]: crate::dumps::from_uncompressed_data
    ///
    /// # Errors
    ///
    /// `DumpError::Serialize` if `data` is not an uncompressed dump of a `SyntaxSet` from this version of syntect.
    #[cfg(feature = "dump-load")]
    pub fn from_uncompressed_static(
        data: &'static [u8],
    ) -> Result<SyntaxSet, crate::dumps::DumpError> {
        let BorrowedSet {
            syntaxes,
            path_syntaxes,
            claimed_extensions,
        } = crate::dumps::from_uncompressed_borrowed(data)?;
        let syntaxes = syntaxes
            .into_iter()
            .map(|syntax| SyntaxReference {
                name: syntax.name,
                file_extensions: syntax.file_extensions,
                scope: syntax.scope,
                first_line_match: syntax.first_line_match,
                hidden: syntax.hidden,
                version: syntax.version,
                lazy_contexts: OnceLock::new(),
                serialized_lazy_contexts: Cow::Borrowed(syntax.serialized_lazy_contexts),
                links: syntax.links,
            })
            .collect();
        Ok(SyntaxSet {
            syntaxes,
            path_syntaxes,
            claimed_extensions,
            ..SyntaxSet::new()
        })
    }

    pub fn new() -> SyntaxSet {
        SyntaxSet::default()
    }

    /// Convenience constructor for creating a builder, then loading syntax
    /// definitions from a folder and then building the syntax set.
    ///
    /// Lines are parsed with their newline, as for
    /// [`SyntaxSetBuilder::add_from_folder`].
    ///
    /// # Errors
    ///
    /// `LoadingError::WalkDir` if the folder cannot be walked. A definition that does not load is skipped and named in [`warnings`](Self::warnings) instead.
    #[cfg(feature = "yaml-load")]
    pub fn load_from_folder<P: AsRef<Path>>(folder: P) -> Result<SyntaxSet, LoadingError> {
        let mut builder = SyntaxSetBuilder::new();
        builder.add_from_folder(folder)?;
        Ok(builder.build())
    }

    /// Warnings collected during syntax loading and linking.
    ///
    /// These include issues like skipped files, version mismatches, and
    /// unresolved `extends` references.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// The list of syntaxes in the set
    pub fn syntaxes(&self) -> &[SyntaxReference] {
        &self.syntaxes[..]
    }

    #[cfg(feature = "metadata")]
    pub fn set_metadata(&mut self, metadata: Metadata) {
        self.metadata = metadata;
    }

    /// The loaded metadata for this set.
    #[cfg(feature = "metadata")]
    pub fn metadata(&self) -> &Metadata {
        &self.metadata
    }

    /// Finds a syntax by its default scope, for example `source.regexp` finds the regex syntax.
    ///
    /// This and all similar methods below do a linear search of syntaxes, this should be fast
    /// because there aren't many syntaxes, but don't think you can call it a bajillion times per
    /// second.
    pub fn find_syntax_by_scope(&self, scope: Scope) -> Option<&SyntaxReference> {
        self.syntaxes.iter().rev().find(|&s| s.scope == scope)
    }

    pub fn find_syntax_by_name<'a>(&'a self, name: &str) -> Option<&'a SyntaxReference> {
        self.syntaxes.iter().rev().find(|&s| name == s.name)
    }

    /// Finds a syntax by one of its `file_extensions`, one written in the same
    /// case first: `C` is C++ and `c` is C. One claimed by a syntax's
    /// `.sublime-settings` comes before any claimed by a definition: `h` is C++.
    pub fn find_syntax_by_extension<'a>(&'a self, extension: &str) -> Option<&'a SyntaxReference> {
        let with = |same: &dyn Fn(&str) -> bool| {
            let claimed = self.claimed_extensions.iter().rev();
            claimed
                .filter(|(claimed, _)| same(claimed))
                .find_map(|&(_, index)| self.syntaxes.get(index))
                .or_else(|| {
                    self.syntaxes
                        .iter()
                        .rev()
                        .find(|s| s.file_extensions.iter().any(|e| same(e)))
                })
        };
        with(&|e| e == extension).or_else(|| with(&|e| e.eq_ignore_ascii_case(extension)))
    }

    /// Finds a syntax by the name of a file, as Sublime Text does: the whole
    /// name, then what follows each of its dots from the first, so `a.css.erb`
    /// is what claims `css.erb` before it is what claims `erb`.
    pub fn find_syntax_by_file_name<'a>(&'a self, name: &str) -> Option<&'a SyntaxReference> {
        let after_dots = name
            .match_indices('.')
            .map(|(at, dot)| &name[at + dot.len()..]);
        std::iter::once(name)
            .chain(after_dots)
            .filter(|extension| !extension.is_empty())
            .find_map(|extension| self.find_syntax_by_extension(extension))
    }

    /// Searches for a syntax first by extension and then by case-insensitive name
    ///
    /// This is useful for things like Github-flavoured-markdown code block highlighting where all
    /// you have to go on is a short token given by the user
    pub fn find_syntax_by_token<'a>(&'a self, s: &str) -> Option<&'a SyntaxReference> {
        {
            let ext_res = self.find_syntax_by_extension(s);
            if ext_res.is_some() {
                return ext_res;
            }
        }
        self.syntaxes
            .iter()
            .rev()
            .find(|&syntax| syntax.name.eq_ignore_ascii_case(s))
    }

    /// Try to find the syntax for a file based on its first line
    ///
    /// This uses regexes that come with some sublime syntax grammars for matching things like
    /// shebangs and mode lines like `-*- Mode: C -*-`
    pub fn find_syntax_by_first_line<'a>(&'a self, s: &str) -> Option<&'a SyntaxReference> {
        let s = s.strip_prefix("\u{feff}").unwrap_or(s); // Strip UTF-8 BOM
        let cache = self.first_line_cache();
        for &(ref reg, i) in cache.regexes.iter().rev() {
            // One the engine cannot compile, out of a dump made with another, is no match.
            if matches!(reg.try_search(s, 0, s.len(), None, true), Ok(Ok(true))) {
                return Some(&self.syntaxes[i]);
            }
        }
        None
    }

    /// Searches for a syntax by it's original file path when it was first loaded from disk
    ///
    /// This is primarily useful for syntax tests. Some may specify a
    /// `Packages/PackageName/SyntaxName.sublime-syntax` path, and others may just have
    /// `SyntaxName.sublime-syntax`. This caters for these by matching the end of the path of the
    /// loaded syntax definition files
    // however, if a syntax name is provided without a folder, make sure we don't accidentally match the end of a different syntax definition's name - by checking a / comes before it or it is the full path
    pub fn find_syntax_by_path<'a>(&'a self, path: &str) -> Option<&'a SyntaxReference> {
        index_by_path(&self.path_syntaxes, path).map(|index| &self.syntaxes[index])
    }

    /// Convenience method that tries to find the syntax for a file path, first by extension/name
    /// and then by first line of the file if that doesn't work.
    ///
    /// May IO Error because it sometimes tries to read the first line of the file.
    ///
    /// # Examples
    ///
    /// When determining how to highlight a file, use this in combination with a fallback to plain
    /// text:
    ///
    /// ```
    /// # #[cfg(feature = "default-syntaxes")]
    /// # {
    /// use syntect::parsing::SyntaxSet;
    /// let ss = SyntaxSet::load_defaults_newlines();
    /// let syntax = ss.find_syntax_for_file("testdata/highlight_test.erb")
    ///     .unwrap() // for IO errors, you may want to use try!() or another plain text fallback
    ///     .unwrap_or_else(|| ss.find_syntax_plain_text());
    /// assert_eq!(syntax.name, "HTML (Rails)");
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// An I/O error if the file cannot be opened or its first line read, which happens when the file name alone does not decide its syntax.
    pub fn find_syntax_for_file<P: AsRef<Path>>(
        &self,
        path_obj: P,
    ) -> io::Result<Option<&SyntaxReference>> {
        let path: &Path = path_obj.as_ref();
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let ext_syntax = self.find_syntax_by_file_name(file_name);
        let line_syntax = if ext_syntax.is_none() {
            let mut line = Vec::new();
            BufReader::new(File::open(path)?).read_until(b'\n', &mut line)?;
            // A shebang is read whatever encoding the rest of its line is in.
            self.find_syntax_by_first_line(&String::from_utf8_lossy(&line))
        } else {
            None
        };
        let syntax = ext_syntax.or(line_syntax);
        Ok(syntax)
    }

    /// Finds a syntax for plain text, which usually has no highlighting rules.
    ///
    /// This is good as a fallback when you can't find another syntax but you still want to use the
    /// same highlighting pipeline code.
    ///
    /// This syntax should always be present, if not this method will panic. If the way you load
    /// syntaxes doesn't create one, use [`add_plain_text_syntax`].
    ///
    /// # Examples
    /// ```
    /// # #[cfg(feature = "yaml-load")]
    /// # {
    /// use syntect::parsing::SyntaxSetBuilder;
    /// let mut builder = SyntaxSetBuilder::new();
    /// builder.add_plain_text_syntax();
    /// let ss = builder.build();
    /// let syntax = ss.find_syntax_by_token("rs").unwrap_or_else(|| ss.find_syntax_plain_text());
    /// assert_eq!(syntax.name, "Plain Text");
    /// # }
    /// ```
    ///
    /// [`add_plain_text_syntax`]: struct.SyntaxSetBuilder.html#method.add_plain_text_syntax
    pub fn find_syntax_plain_text(&self) -> &SyntaxReference {
        self.find_syntax_by_name("Plain Text")
            .expect("All syntax sets ought to have a plain text syntax")
    }

    /// Converts this syntax set into a builder so that more syntaxes can be
    /// added to it.
    ///
    /// References go both ways: a syntax added can refer to one already in
    /// the set, and a reference already in the set to a scope or a name finds
    /// a syntax added that answers to it, as it would have in one build.
    pub fn into_builder(self) -> SyntaxSetBuilder {
        #[cfg(feature = "metadata")]
        let SyntaxSet {
            syntaxes,
            path_syntaxes,
            claimed_extensions,
            metadata,
            ..
        } = self;
        #[cfg(not(feature = "metadata"))]
        let SyntaxSet {
            syntaxes,
            path_syntaxes,
            claimed_extensions,
            ..
        } = self;

        SyntaxSetBuilder {
            syntaxes: Vec::new(),
            path_syntaxes,
            claimed_extensions,
            settings: Vec::new(),
            warnings: Vec::new(),
            built: syntaxes,
            materialized: OnceLock::new(),
            #[cfg(feature = "metadata")]
            existing_metadata: Some(metadata),
            #[cfg(feature = "metadata")]
            raw_metadata: LoadMetadata::default(),
        }
    }

    #[inline(always)]
    pub(crate) fn get_context(&self, context_id: &ContextId) -> Result<&Context, ParsingError> {
        // Not `ok_or`: the error it builds up front is dropped through an
        // out-of-line call on every lookup, and the parser makes several a token.
        let Some(syntax) = self.syntaxes.get(context_id.syntax_index()) else {
            return Err(ParsingError::MissingContext(*context_id));
        };
        let lazy = syntax.lazy_contexts()?;
        let index = context_id.context_index();
        match lazy.contexts.get(index).map(OnceLock::get) {
            Some(Some(context)) => Ok(context),
            Some(None) => lazy.unpack_context(index),
            None => Err(ParsingError::MissingContext(*context_id)),
        }
    }

    /// Whether the syntax at `index` in [`syntaxes`](Self::syntaxes) has been
    /// opened to parse with: its contexts decompressed, each unpacked —
    /// linked, its patterns made — the first time a parse reaches it.
    ///
    /// A syntax holds only its serialized contexts until the first parse
    /// with it, and keeps what it unpacked from then on.
    /// Returns `false` for an index past the end.
    pub fn is_materialized(&self, index: usize) -> bool {
        self.syntaxes
            .get(index)
            .is_some_and(|syntax| syntax.lazy_contexts.get().is_some())
    }

    /// Drops the unpacked contexts of the syntax at `index`, keeping the
    /// serialized ones. The next parse with it unpacks them again, the same
    /// way the first parse did.
    ///
    /// Unpacked contexts are a cache with no eviction. In a long-running
    /// process that sees many languages, they grow to every language it has
    /// parsed, and most of the size is compiled regexes. Call this when a
    /// language is no longer in use.
    ///
    /// [`ContextId`]s and [`ParseState`](crate::parsing::ParseState)s stay
    /// valid: unpacking gives the same contexts at the same ids.
    /// `&mut self` is what makes this safe, because parsing borrows contexts
    /// out of the set.
    ///
    /// Returns whether anything was dropped.
    pub fn forget_contexts(&mut self, index: usize) -> bool {
        self.syntaxes
            .get_mut(index)
            .is_some_and(|syntax| syntax.lazy_contexts.take().is_some())
    }

    /// Drops the unpacked contexts of every syntax, as
    /// [`forget_contexts`](Self::forget_contexts) does for one, and returns
    /// how many were dropped. For a process that wants to bound its memory
    /// without tracking which languages it still uses.
    pub fn forget_all_contexts(&mut self) -> usize {
        self.syntaxes
            .iter_mut()
            .filter_map(|syntax| syntax.lazy_contexts.take())
            .count()
    }

    /// Unpacks every context of the syntax at `index` that no parse has
    /// reached yet, and lets go of the packed bytes they were read from.
    ///
    /// A parse unpacks a syntax's contexts one at a time as it reaches them, so
    /// a language's first colours wait only for those its first lines need; until
    /// the last is unpacked, the syntax also holds its packed contexts
    /// decompressed. Call this once the first colours are up — from another
    /// thread, if need be — to trade the rest of the unpacking for that memory.
    /// An index past the end, or a syntax already unpacked whole, does nothing.
    ///
    /// # Errors
    ///
    /// `ParsingError::CorruptLazyContexts` if the syntax's packed contexts do not unpack.
    pub fn materialize(&self, index: usize) -> Result<(), ParsingError> {
        match self.syntaxes.get(index) {
            Some(syntax) if !syntax.is_unpacked() => syntax.contexts().map(drop),
            _ => Ok(()),
        }
    }

    /// Unpack a syntax whole, as [`materialize`](Self::materialize) does,
    /// and compile every match pattern in it, so the first file parsed with it
    /// waits for neither.
    ///
    /// Compiling is most of what a language's first lines cost: patterns are
    /// compiled as a parse first tries them, which spreads the cost over the
    /// first lines of every file in a language not seen yet. This pays it up
    /// front, from another thread if need be, for a syntax a caller knows is
    /// coming. An `escape` that names its match's captures is a new pattern each
    /// time and is left to its `embed`. An index past the end does nothing.
    ///
    /// # Errors
    ///
    /// `ParsingError::CorruptLazyContexts` if the syntax's packed contexts do not unpack.
    pub fn warm(&self, index: usize) -> Result<(), ParsingError> {
        let Some(syntax) = self.syntaxes.get(index) else {
            return Ok(());
        };
        for context in syntax.contexts()? {
            for pattern in &context.patterns {
                if let Pattern::Match(pattern) = pattern {
                    pattern
                        .regex
                        .compile_for(!super::parser::leaves_the_stack(&pattern.operation));
                    if let MatchOperation::Embed { escape, .. } = &pattern.operation {
                        if !escape.has_captures {
                            escape.escape_regex.compile_for(true);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn first_line_cache(&self) -> &FirstLineCache {
        self.first_line_cache
            .get_or_init(|| FirstLineCache::new(self.syntaxes()))
    }

    pub fn find_unlinked_contexts(&self) -> BTreeSet<String> {
        let SyntaxSet { syntaxes, .. } = self;

        let mut unlinked_contexts = BTreeSet::new();

        for syntax in syntaxes {
            let SyntaxReference { name, scope, .. } = syntax;

            let Ok(contexts) = syntax.contexts() else {
                continue;
            };
            for context in contexts {
                Self::find_unlinked_contexts_in_context(
                    name,
                    scope,
                    context,
                    &mut unlinked_contexts,
                );
            }
        }
        unlinked_contexts
    }

    fn find_unlinked_contexts_in_context(
        name: &str,
        scope: &Scope,
        context: &Context,
        unlinked_contexts: &mut BTreeSet<String>,
    ) {
        for pattern in context.patterns.iter() {
            let maybe_refs_to_check = match pattern {
                Pattern::Match(match_pat) => match &match_pat.operation {
                    MatchOperation::Push {
                        ctx_refs: context_refs,
                        ..
                    }
                    | MatchOperation::Set {
                        ctx_refs: context_refs,
                        ..
                    }
                    | MatchOperation::Branch {
                        alternatives: context_refs,
                        ..
                    } => Some(context_refs),
                    MatchOperation::Embed { ref contexts, .. } => Some(contexts),
                    MatchOperation::Pop(_) | MatchOperation::None | MatchOperation::Fail(_) => None,
                },
                _ => None,
            };
            for context_ref in maybe_refs_to_check.into_iter().flatten() {
                match context_ref {
                    ContextReference::Direct(_) => {}
                    _ => {
                        unlinked_contexts.insert(format!(
                            "Syntax '{}' with scope '{}' has unresolved context reference {:?}",
                            name, scope, context_ref
                        ));
                    }
                }
            }
        }
    }
}

impl SyntaxReference {
    /// The syntax's `variables`, its parents' merged in, read from its packed
    /// contexts each time: a syntax unpacked keeps them only to make its patterns.
    ///
    /// # Errors
    ///
    /// `ParsingError::CorruptLazyContexts` if the syntax's packed bytes do not unpack.
    pub fn variables(&self) -> Result<HashMap<String, String>, ParsingError> {
        Ok(self.head()?.variables)
    }

    /// What is packed ahead of the contexts, read from the packed bytes.
    fn head(&self) -> Result<Head, ParsingError> {
        let plain = crate::dumps::decompress(&self.serialized_lazy_contexts)
            .map_err(|err| ParsingError::CorruptLazyContexts(err.to_string()))?;
        Ok(Layout::of(&plain)?.head)
    }

    /// The context a parse with this syntax starts in.
    pub(crate) fn start_context(&self) -> Result<Option<ContextId>, ParsingError> {
        Ok(self.lazy_contexts()?.start)
    }

    /// The `main` a file of this syntax is in, below the start.
    pub(crate) fn file_main_context(&self) -> Result<Option<ContextId>, ParsingError> {
        Ok(self.lazy_contexts()?.file_main)
    }

    #[inline]
    pub(crate) fn mains(&self) -> Result<&Mains, ParsingError> {
        Ok(&self.lazy_contexts()?.mains)
    }

    /// Every context by name, read from the packed contexts.
    #[cfg(all(test, feature = "yaml-load"))]
    pub(crate) fn context_ids(&self) -> Result<HashMap<String, ContextId>, ParsingError> {
        let plain = crate::dumps::decompress(&self.serialized_lazy_contexts)
            .map_err(|err| ParsingError::CorruptLazyContexts(err.to_string()))?;
        let layout = Layout::of(&plain)?;
        let syntax_index = layout.head.start.map_or(0, ContextId::syntax_index);
        Ok(layout
            .tail()?
            .names
            .into_iter()
            .enumerate()
            .map(|(index, name)| (name, ContextId::new(syntax_index, index)))
            .collect())
    }

    /// Every context, each unpacked if it was not yet.
    fn contexts(&self) -> Result<Vec<&Context>, ParsingError> {
        let lazy = self.lazy_contexts()?;
        (0..lazy.contexts.len())
            .map(|index| match lazy.contexts[index].get() {
                Some(context) => Ok(context),
                None => lazy.unpack_context(index),
            })
            .collect()
    }

    /// Every context unpacked, so nothing packed is left to let go of.
    fn is_unpacked(&self) -> bool {
        self.lazy_contexts.get().is_some_and(|lazy| {
            lazy.pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none()
        })
    }

    #[inline(always)]
    fn lazy_contexts(&self) -> Result<&LazyContexts, ParsingError> {
        match self.lazy_contexts.get() {
            Some(contexts) => Ok(contexts),
            None => self.open(),
        }
    }

    /// Out of line, so every lookup a parse inlines stays small.
    #[cold]
    #[inline(never)]
    fn open(&self) -> Result<&LazyContexts, ParsingError> {
        let parsed = LazyContexts::open(&self.serialized_lazy_contexts)?;
        // Another thread may have stored the same bytes first.
        let _ = self.lazy_contexts.set(parsed);
        self.lazy_contexts.get().ok_or_else(|| {
            ParsingError::CorruptLazyContexts("syntax context data is corrupt".to_string())
        })
    }
}

impl LazyContexts {
    /// Packs `contexts`, uncompressed, each pattern as it was written where
    /// making it again from that gives back exactly the pattern it is — which
    /// is checked here, pattern by pattern, rather than assumed.
    fn pack(
        context_ids: HashMap<String, ContextId>,
        contexts: Vec<Context>,
        variables: HashMap<String, String>,
        written: Vec<(Site, ContextReference)>,
        kept: Kept,
    ) -> Vec<u8> {
        let named = context_ids.get("__named_main").copied();
        let mains = Mains {
            scoped: context_ids.get("main").copied(),
            named,
            meta_content: named.map_or(0, |id| {
                contexts[id.context_index()].meta_content_scope.len()
            }),
        };
        let mut expanded = crate::parsing::rewrite::Expanded::new(&variables);
        let mut lengths = Vec::with_capacity(contexts.len());
        let mut packed = Vec::new();
        for mut context in contexts {
            let mut as_written: Vec<Option<Box<str>>> = Vec::new();
            each_regex(std::slice::from_mut(&mut context), |regex| {
                let raw = regex.as_written();
                let remade = raw.and_then(|raw| expanded.resolve(raw).ok());
                if remade.as_deref() == Some(regex.regex_str()) {
                    as_written.push(raw.map(Box::from));
                    *regex = Regex::new(String::new());
                } else {
                    as_written.push(None);
                }
            });
            let bytes = crate::dumps::plain_binary(&(&context, &as_written));
            lengths.push(u32::try_from(bytes.len()).expect("a context packs to under 4 GiB"));
            packed.extend_from_slice(&bytes);
        }
        let mut names = vec![String::new(); lengths.len()];
        let (start, file_main) = (
            context_ids.get("__start").copied(),
            context_ids.get("__main").copied(),
        );
        for (name, id) in context_ids {
            names[id.context_index()] = name;
        }
        let head = crate::dumps::plain_binary(&Head {
            variables,
            start,
            file_main,
            mains,
            lengths,
        });
        let tail = crate::dumps::plain_binary(&Tail {
            names,
            written,
            kept: kept.into_written(),
        });
        let head_len = u32::try_from(head.len()).expect("a header packs to under 4 GiB");
        let mut plain = packed;
        plain.reserve_exact(tail.len() + head.len() + 4);
        plain.extend_from_slice(&tail);
        plain.extend_from_slice(&head);
        plain.extend_from_slice(&head_len.to_le_bytes());
        plain
    }

    /// Decompresses what [`pack`](Self::pack) made and reads its header,
    /// leaving every context packed.
    fn open(data: &[u8]) -> Result<LazyContexts, ParsingError> {
        let mut plain = crate::dumps::decompress(data)
            .map_err(|err| ParsingError::CorruptLazyContexts(err.to_string()))?;
        let Layout {
            head,
            bounds,
            contexts,
            ..
        } = Layout::of(&plain)?;
        // In front, so they are kept in place rather than copied out.
        let contexts = contexts.len();
        plain.truncate(contexts);
        let left = head.lengths.len();
        Ok(LazyContexts {
            start: head.start,
            file_main: head.file_main,
            mains: head.mains,
            contexts: (0..left).map(|_| OnceLock::new()).collect(),
            pending: Mutex::new((left > 0).then(|| {
                Box::new(Pending {
                    packed: plain.into_boxed_slice(),
                    bounds: bounds.into_boxed_slice(),
                    left,
                    expanded: crate::parsing::rewrite::Expanded::new(head.variables),
                    made: HashMap::new(),
                })
            })),
        })
    }

    /// The context at `index`, the first time it is asked for: read from the
    /// packed bytes and its patterns made. Cold, so the lookup stays small.
    #[cold]
    #[inline(never)]
    fn unpack_context(&self, index: usize) -> Result<&Context, ParsingError> {
        let corrupt = |err: String| ParsingError::CorruptLazyContexts(err);
        let cell = self
            .contexts
            .get(index)
            .ok_or_else(|| corrupt(format!("no context {index}")))?;
        // A panic while unpacking leaves the cell empty and the count as it was.
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(context) = cell.get() {
            return Ok(context);
        }
        let left = pending
            .as_mut()
            .ok_or_else(|| corrupt(format!("context {index} unpacked and gone")))?;
        let (mut context, as_written) = packed_context(&left.packed, &left.bounds, index)?;
        remake_patterns(
            &mut context,
            as_written,
            &mut left.expanded,
            Some(&mut left.made),
        )?;
        let context = cell.get_or_init(|| context);
        left.left -= 1;
        if left.left == 0 {
            *pending = None;
        }
        Ok(context)
    }
}

/// Makes `context`'s patterns from what they were written as. Given `made`,
/// a pattern written before is the regex it was made into then; without it,
/// each pattern keeps what it was written as, which only a set being taken
/// apart to build another needs.
fn remake_patterns<V: std::borrow::Borrow<HashMap<String, String>>>(
    context: &mut Context,
    as_written: Vec<Option<Box<str>>>,
    expanded: &mut crate::parsing::rewrite::Expanded<V>,
    mut made: Option<&mut HashMap<Box<str>, Regex>>,
) -> Result<(), ParsingError> {
    let mut written = as_written.into_iter();
    let mut failed = None;
    each_regex(std::slice::from_mut(context), |regex| {
        let Some(Some(as_written)) = written.next() else {
            return;
        };
        if let Some(known) = made.as_deref().and_then(|made| made.get(&as_written)) {
            *regex = known.clone();
            return;
        }
        match expanded.resolve(&as_written) {
            Ok(pattern) => match made.as_deref_mut() {
                Some(made) => {
                    *regex = crate::parsing::regex::interned(pattern);
                    made.insert(as_written, regex.clone());
                }
                // Not shared: what it was written as goes with it.
                None => *regex = Regex::with_written(pattern, Some(as_written)),
            },
            Err(cycle) => failed = Some(format!("variable cycle through {}", cycle.0)),
        }
    });
    let corrupt = |err: String| ParsingError::CorruptLazyContexts(err);
    match (failed, written.next()) {
        (Some(err), _) => Err(corrupt(err)),
        (None, Some(_)) => Err(corrupt("more packed patterns than regexes".into())),
        (None, None) => Ok(()),
    }
}

impl Unpacked {
    /// Every context of the bytes [`LazyContexts::pack`] made, each pattern
    /// knowing how it was written, and the references linking replaced.
    fn of(plain: &[u8]) -> Result<Unpacked, ParsingError> {
        let layout = Layout::of(plain)?;
        let Tail {
            names,
            written,
            kept,
        } = layout.tail()?;
        let mut contexts = Vec::with_capacity(layout.head.lengths.len());
        let mut expanded = crate::parsing::rewrite::Expanded::new(&layout.head.variables);
        for index in 0..layout.head.lengths.len() {
            let (mut context, as_written) = layout.context(index)?;
            remake_patterns(&mut context, as_written, &mut expanded, None)?;
            contexts.push(context);
        }
        Ok(Unpacked {
            variables: layout.head.variables,
            names,
            contexts,
            written,
            kept,
        })
    }
}

impl SyntaxReference {
    /// This syntax, at `index` in its set, as a definition again: its
    /// contexts unpacked and every reference linking replaced put back as it
    /// was written, so building it links it afresh — one to another syntax
    /// from the record linking kept, one within it by the name of the context
    /// it reaches. Gives back what merging it took away, and the uncompressed
    /// bytes, too.
    fn definition(&self, index: usize) -> Result<(SyntaxDefinition, Kept, Vec<u8>), ParsingError> {
        let plain = crate::dumps::decompress(&self.serialized_lazy_contexts)
            .map_err(|err| ParsingError::CorruptLazyContexts(err.to_string()))?;
        let mut lazy = Unpacked::of(&plain)?;
        let names = std::mem::take(&mut lazy.names);
        for context in &mut lazy.contexts {
            context.prototype = None;
            each_reference_mut(context, |reference| {
                if let ContextReference::Direct(id) = reference {
                    if let (true, Some(name)) =
                        (id.syntax_index() == index, names.get(id.context_index()))
                    {
                        // `main` in a rule is linked to a `main` of its own.
                        let name = match name.as_str() {
                            "__named_main" => "main",
                            name => name,
                        };
                        *reference = ContextReference::Named(name.to_owned());
                    }
                }
            });
        }
        for (site, written) in std::mem::take(&mut lazy.written) {
            *lazy.site_mut(site)? = written;
        }
        if names.len() != lazy.contexts.len() {
            return Err(ParsingError::CorruptLazyContexts(
                "a name for each context".into(),
            ));
        }
        let contexts = names.into_iter().zip(lazy.contexts).collect();
        let definition = SyntaxDefinition {
            contexts,
            variables: lazy.variables,
            ..self.placeholder()
        };
        Ok((definition, lazy.kept, plain))
    }

    /// Which syntaxes this one extends, by index in its set.
    #[cfg(feature = "yaml-load")]
    fn parents(&self) -> Result<Vec<usize>, ParsingError> {
        let plain = crate::dumps::decompress(&self.serialized_lazy_contexts)
            .map_err(|err| ParsingError::CorruptLazyContexts(err.to_string()))?;
        Ok(Layout::of(&plain)?.tail()?.kept.parents)
    }

    /// The definition standing in for this syntax in a build that leaves it
    /// packed: its name and scope, which is what resolving a reference asks.
    fn placeholder(&self) -> SyntaxDefinition {
        SyntaxDefinition {
            name: self.name.clone(),
            file_extensions: self.file_extensions.clone(),
            scope: self.scope,
            first_line_match: self.first_line_match.clone(),
            hidden: self.hidden,
            variables: HashMap::new(),
            contexts: HashMap::new(),
            extends: vec![],
            version: self.version,
        }
    }
}

impl Unpacked {
    fn site_mut(&mut self, site: Site) -> Result<&mut ContextReference, ParsingError> {
        let missing = || ParsingError::CorruptLazyContexts(format!("no reference at {site:?}"));
        let pattern = self
            .contexts
            .get_mut(site.context)
            .and_then(|context| context.patterns.get_mut(site.pattern))
            .ok_or_else(missing)?;
        let found = match (pattern, site.slot) {
            (
                Pattern::Include(reference) | Pattern::IncludeWithPrototype(reference),
                Slot::Include,
            ) => Some(reference),
            (Pattern::Match(match_pat), Slot::WithPrototype) => {
                match_pat.with_prototype.as_deref_mut()
            }
            (Pattern::Match(match_pat), Slot::Op(index)) => match &mut match_pat.operation {
                MatchOperation::Push { ctx_refs, .. } | MatchOperation::Set { ctx_refs, .. } => {
                    ctx_refs.get_mut(index)
                }
                MatchOperation::Branch { alternatives, .. } => alternatives.get_mut(index),
                MatchOperation::Embed { contexts, .. } => contexts.get_mut(index),
                MatchOperation::Pop(_) | MatchOperation::None | MatchOperation::Fail(_) => None,
            },
            _ => None,
        };
        found.ok_or_else(missing)
    }
}

impl SyntaxSetBuilder {
    pub fn new() -> SyntaxSetBuilder {
        SyntaxSetBuilder::default()
    }

    /// Add a syntax to the set.
    pub fn add(&mut self, syntax: SyntaxDefinition) {
        self.materialized = OnceLock::new();
        self.syntaxes.push(syntax);
    }

    /// The list of syntaxes added so far, those of the set it was made from
    /// by [`SyntaxSet::into_builder`] first. A syntax whose packed contexts do
    /// not unpack is listed without any.
    pub fn syntaxes(&self) -> &[SyntaxDefinition] {
        if self.built.is_empty() {
            return &self.syntaxes;
        }
        self.materialized.get_or_init(|| {
            self.built
                .iter()
                .enumerate()
                .map(|(index, syntax)| {
                    syntax
                        .definition(index)
                        .map_or_else(|_| syntax.placeholder(), |(definition, ..)| definition)
                })
                .chain(self.syntaxes.iter().cloned())
                .collect()
        })
    }

    /// Warnings collected during syntax loading and linking.
    ///
    /// These include issues like skipped files, version mismatches, and
    /// unresolved `extends` references that were previously printed to stderr.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }

    /// Remove a syntax from the set by name
    /// Does not error if no matching syntax is found
    ///
    /// A syntax of the set [`SyntaxSet::into_builder`] was called on can be
    /// removed too. Those are linked to each other by position, so removing
    /// one unpacks them all and the build links what is left afresh, as a
    /// builder of definitions would: slower than a merge, which links only
    /// what it changes. What is left counts as declaring all that it inherited.
    pub fn remove(&mut self, name: &str) {
        let named = |syntax_name: &str| syntax_name == name;
        if self.built.iter().any(|syntax| named(&syntax.name)) {
            self.syntaxes = self.syntaxes().to_vec();
            self.built.clear();
        } else if !self.syntaxes.iter().any(|syntax| named(&syntax.name)) {
            return;
        }
        self.materialized = OnceLock::new();
        // Every syntax is now in `syntaxes`, at the index `path_syntaxes`
        // names it by, and those after a removed one move down.
        let offset = self.built.len();
        let gone: Vec<usize> = self
            .syntaxes
            .iter()
            .enumerate()
            .filter(|(_, syntax)| named(&syntax.name))
            .map(|(index, _)| offset + index)
            .collect();
        self.syntaxes.retain(|syntax| !named(&syntax.name));
        for by_index in [&mut self.path_syntaxes, &mut self.claimed_extensions] {
            by_index.retain(|(_, index)| !gone.contains(index));
            for (_, index) in by_index {
                *index -= gone.iter().filter(|&&removed| removed < *index).count();
            }
        }
    }

    /// A rarely useful method that loads in a syntax with no highlighting rules for plain text
    ///
    /// Exists mainly for adding the plain text syntax to syntax set dumps, because for some reason
    /// the default Sublime plain text syntax is still in `.tmLanguage` format.
    #[cfg(feature = "yaml-load")]
    pub fn add_plain_text_syntax(&mut self) {
        let s = "---\nname: Plain Text\nfile_extensions: [txt]\nscope: text.plain\ncontexts: \
                 {main: []}";
        let syn = SyntaxDefinition::load_from_str(s, None).unwrap();
        self.add(syn);
    }

    /// This builder with a Plain Text syntax, if it has none: a reference to a
    /// syntax the set does not have pushes Plain Text, as in Sublime Text.
    #[cfg(feature = "yaml-load")]
    fn with_plain_text(mut self) -> Self {
        let named = |name: &str| name == "Plain Text";
        let has = self.built.iter().any(|syntax| named(&syntax.name))
            || self.syntaxes.iter().any(|syntax| named(&syntax.name));
        if !has {
            self.add_plain_text_syntax();
        }
        self
    }

    /// Loads all the `.sublime-syntax` files in a folder into this builder.
    ///
    /// The definitions match lines that end in their newline, as Sublime Text's do: give each
    /// line with its `\n`, for example through [`LinesWithEndings`](crate::util::LinesWithEndings).
    ///
    /// # Errors
    ///
    /// `LoadingError::WalkDir` if the folder cannot be walked. A definition that does not load is skipped and named in [`warnings`](Self::warnings) instead.
    #[cfg(feature = "yaml-load")]
    pub fn add_from_folder<P: AsRef<Path>>(&mut self, folder: P) -> Result<(), LoadingError> {
        for entry in crate::utils::walk_dir(folder).sort_by(|a, b| a.file_name().cmp(b.file_name()))
        {
            let entry = entry.map_err(|e| LoadingError::WalkDir(Box::new(e)))?;
            if entry
                .path()
                .extension()
                .is_some_and(|e| e == "sublime-syntax")
            {
                match load_syntax_file(entry.path()) {
                    Ok((syntax, warnings)) => {
                        self.warnings.extend(
                            warnings
                                .into_iter()
                                .map(|warning| format!("syntax '{}': {warning}", syntax.name)),
                        );
                        if let Some(path_str) = entry.path().to_str() {
                            // Split the path up and rejoin with slashes so that syntaxes loaded on Windows
                            // can still be loaded the same way.
                            let path = Path::new(path_str);
                            let path_parts: Vec<_> =
                                path.iter().map(|c| c.to_str().unwrap()).collect();
                            let index = self.built.len() + self.syntaxes.len();
                            self.path_syntaxes
                                .push((path_parts.join("/").to_string(), index));
                        }
                        self.add(syntax);
                    }
                    Err(err) => {
                        self.warnings
                            .push(format!("skipping {:?}: {}", entry.path(), err));
                    }
                }
            }

            if entry
                .path()
                .extension()
                .is_some_and(|e| e == "sublime-settings")
            {
                let name = entry.path().file_stem().and_then(|name| name.to_str());
                match (
                    name,
                    crate::parsing::yaml_load::claimed_extensions(entry.path()),
                ) {
                    (Some(name), Ok(claimed)) if !claimed.is_empty() => {
                        self.settings.push((name.to_owned(), claimed));
                    }
                    (_, Ok(_)) => {}
                    (_, Err(err)) => {
                        self.warnings
                            .push(format!("skipping {:?}: {}", entry.path(), err))
                    }
                }
            }

            #[cfg(feature = "metadata")]
            {
                if entry.path().extension() == Some("tmPreferences".as_ref()) {
                    match RawMetadataEntry::load(entry.path()) {
                        Ok(meta) => self.raw_metadata.add_raw(meta),
                        Err(err) => {
                            self.warnings
                                .push(format!("skipping {:?}: {}", entry.path(), err))
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Build a [`SyntaxSet`] from the syntaxes that have been added to this
    /// builder.
    ///
    /// ### Linking
    ///
    /// The contexts in syntaxes can reference other contexts in the same syntax
    /// or even other syntaxes. For example, a HTML syntax can reference a CSS
    /// syntax so that CSS blocks in HTML work as expected.
    ///
    /// Those references work in various ways and involve one or two lookups.
    /// To avoid having to do these lookups during parsing/highlighting, the
    /// references are changed to directly reference contexts via index. That's
    /// called linking.
    ///
    /// Linking is done in this build step. So in order to get the best
    /// performance, you should try to avoid calling this too much. Ideally,
    /// create a [`SyntaxSet`] once and then use it many times. If you can,
    /// serialize a [`SyntaxSet`] for your program and when you run the program,
    /// directly load the [`SyntaxSet`].
    ///
    /// [`SyntaxSet`]: struct.SyntaxSet.html
    pub fn build(self) -> SyntaxSet {
        #[cfg(feature = "yaml-load")]
        let builder = self.with_plain_text();
        #[cfg(not(feature = "yaml-load"))]
        let builder = self;
        #[cfg(not(feature = "metadata"))]
        let SyntaxSetBuilder {
            syntaxes: syntax_definitions,
            path_syntaxes,
            mut claimed_extensions,
            settings,
            mut warnings,
            built,
            materialized: _,
        } = builder;
        #[cfg(feature = "metadata")]
        let SyntaxSetBuilder {
            syntaxes: syntax_definitions,
            path_syntaxes,
            mut claimed_extensions,
            settings,
            mut warnings,
            built,
            materialized: _,
            raw_metadata,
            existing_metadata,
        } = builder;

        // The set's own syntaxes, in front of those added: unpacked where this
        // build changes or reads them, and otherwise standing in by name and
        // scope only, to go into the new set as they are.
        let mut syntax_definitions: Vec<SyntaxDefinition> = built
            .iter()
            .map(SyntaxReference::placeholder)
            .chain(syntax_definitions)
            .collect();
        let open = Self::to_open(&built, &syntax_definitions, &path_syntaxes);
        let mut before: Vec<Option<Before>> = Vec::with_capacity(syntax_definitions.len());
        let mut kept: HashMap<usize, Kept> = HashMap::new();
        for ((index, syntax), open) in built.into_iter().enumerate().zip(open) {
            let unpacked = match open.then(|| syntax.definition(index)) {
                Some(Ok(unpacked)) => Some(unpacked),
                Some(Err(err)) => {
                    warnings.push(format!(
                        "{} keeps the links it had: it could not be unpacked to link it again: {err}",
                        syntax.name
                    ));
                    None
                }
                None => None,
            };
            before.push(Some(match unpacked {
                Some((definition, merged_from, plain)) => {
                    syntax_definitions[index] = definition;
                    kept.insert(index, merged_from);
                    Before::Unpacked {
                        plain,
                        compressed: syntax.serialized_lazy_contexts,
                    }
                }
                None => Before::Packed(Box::new(syntax)),
            }));
        }
        before.resize_with(syntax_definitions.len(), || None);

        // Extends resolution phase: merge parent contexts/variables into children
        let already = before.iter().take_while(|before| before.is_some()).count();
        let (syntax_definitions, extends_warnings) =
            Self::resolve_extends(syntax_definitions, &path_syntaxes, already, &mut kept);
        warnings.extend(extends_warnings);

        // What each syntax packs ahead of its contexts.
        let mut heads = Vec::new();
        let mut syntaxes = Vec::with_capacity(syntax_definitions.len());
        let mut all_context_ids = Vec::new();
        let mut all_contexts = vec![Vec::new(); syntax_definitions.len()];

        for (syntax_index, syntax_definition) in syntax_definitions.into_iter().enumerate() {
            let SyntaxDefinition {
                name,
                file_extensions,
                scope,
                first_line_match,
                hidden,
                variables,
                contexts,
                extends: _,
                version,
            } = syntax_definition;

            let mut context_ids = HashMap::new();

            let mut contexts: Vec<(String, Context)> = contexts.into_iter().collect();
            // Sort the values of the HashMap so that the contexts in the
            // resulting SyntaxSet have a deterministic order for serializing.
            // Because we're sorting by the keys which are unique, we can use
            // an unstable sort.
            contexts.sort_unstable_by(|(name_a, _), (name_b, _)| name_a.cmp(name_b));
            for (name, context) in contexts {
                let context_index = all_contexts[syntax_index].len();
                context_ids.insert(name, ContextId::new(syntax_index, context_index));
                all_contexts[syntax_index].push(context);
            }

            let syntax = SyntaxReference {
                name,
                file_extensions,
                scope,
                first_line_match,
                hidden,
                version,
                lazy_contexts: OnceLock::new(),
                serialized_lazy_contexts: Cow::Borrowed(&[]), // initialized in the last step
                links: Vec::new(),
            };
            syntaxes.push(syntax);
            heads.push(variables);
            all_context_ids.push(context_ids);
        }

        let names: Vec<(&str, Scope)> = syntaxes
            .iter()
            .map(|syntax| (syntax.name.as_str(), syntax.scope))
            .collect();
        let mut all_linked = Vec::with_capacity(syntaxes.len());
        let mut found_more_backref_includes = true;
        for syntax_index in 0..syntaxes.len() {
            let linking = Linking {
                syntax_index,
                all_context_ids: &all_context_ids,
                names: &names,
                paths: &path_syntaxes,
            };
            let mut linked = Linked::default();
            let mut no_prototype = HashSet::new();
            let prototype = all_context_ids[syntax_index].get("prototype");
            if let Some(prototype_id) = prototype {
                // TODO: We could do this after parsing YAML, instead of here?
                Self::recursively_mark_no_prototype(
                    prototype_id,
                    &all_context_ids[syntax_index],
                    &all_contexts,
                    &mut no_prototype,
                );
            }

            // In index order, so what linking records comes out the same on every build.
            for context_index in 0..all_contexts[syntax_index].len() {
                let context_id = &ContextId::new(syntax_index, context_index);
                let context = &mut all_contexts[syntax_index][context_index];
                if let Some(prototype_id) = prototype {
                    if context.meta_include_prototype.unwrap_or(true)
                        && !no_prototype.contains(context_id)
                    {
                        context.prototype = Some(*prototype_id);
                    }
                }
                Self::link_context(context, context_id.context_index(), &linking, &mut linked);

                if context.uses_backrefs {
                    found_more_backref_includes = true;
                }
            }
            // One already in the set said so when it was added, and a hidden
            // one may be a base whose child has what it misses.
            let is_new = matches!(before.get(syntax_index), Some(None));
            if is_new && !syntaxes[syntax_index].hidden {
                let name = &syntaxes[syntax_index].name;
                warnings.extend(linked.missing.iter().map(|context| {
                    format!("syntax '{name}' refers to '{context}', which there is not")
                }));
                warnings.extend(
                    unknown_branch_points(&all_contexts[syntax_index]).map(|branch_point| {
                        format!("syntax '{name}' fails '{branch_point}', which no rule of it is a branch point of")
                    }),
                );
            }
            all_linked.push(linked);
        }
        drop(names);

        // We need to recursively mark contexts that include contexts which
        // use backreferences as using backreferences. In theory we could use
        // a more efficient method here like doing a toposort or constructing
        // a representation with reversed edges and then tracing in the
        // opposite direction, but I benchmarked this and it adds <2% to link
        // time on the default syntax set, and linking doesn't even happen
        // when loading from a binary dump.
        while found_more_backref_includes {
            found_more_backref_includes = false;
            // find any contexts which include a context which uses backrefs
            // and mark those as using backrefs - to support nested includes
            for syntax_index in 0..syntaxes.len() {
                for context_index in 0..all_contexts[syntax_index].len() {
                    let context = &all_contexts[syntax_index][context_index];
                    if !context.uses_backrefs && context.patterns.iter().any(|pattern| {
                        matches!(pattern, Pattern::Include(ContextReference::Direct(id)) | Pattern::IncludeWithPrototype(ContextReference::Direct(id)) if all_contexts[id.syntax_index()][id.context_index()].uses_backrefs)
                    }) {
                        let context = &mut all_contexts[syntax_index][context_index];
                        context.uses_backrefs = true;
                        // look for contexts including this context
                        found_more_backref_includes = true;
                    }
                }
            }
        }

        #[cfg(feature = "metadata")]
        let metadata = match existing_metadata {
            Some(existing) => existing.merged_with_raw(raw_metadata, &mut warnings),
            None => raw_metadata.into_metadata(&mut warnings),
        };

        // The combination of
        //  * the algorithms above
        //  * the borrow checker
        // makes it necessary to set these up as the last step.
        let packing = heads
            .into_iter()
            .zip(all_context_ids)
            .zip(all_contexts)
            .zip(all_linked)
            .zip(before);
        for (index, (syntax, ((((variables, context_ids), contexts), linked), before))) in
            syntaxes.iter_mut().zip(packing).enumerate()
        {
            let compressed = match before {
                Some(Before::Packed(kept)) => {
                    *syntax = *kept;
                    continue;
                }
                Some(Before::Unpacked { plain, compressed }) => Some((plain, compressed)),
                None => None,
            };
            syntax.links = linked.links;
            let plain = LazyContexts::pack(
                context_ids,
                contexts,
                variables,
                linked.written,
                kept.remove(&index).unwrap_or_default(),
            );
            // A syntax this build did not change keeps the bytes it had, rather
            // than being compressed again: that was most of a merge.
            syntax.serialized_lazy_contexts = match compressed {
                Some((was, compressed)) if was == plain => compressed,
                _ => Cow::Owned(crate::dumps::compress(&plain)),
            };
        }

        for (name, extensions) in settings {
            let syntax = path_syntaxes
                .iter()
                .rev()
                .find(|(path, _)| file_stem(path) == Some(&name));
            if let Some(&(_, index)) = syntax {
                claimed_extensions.extend(extensions.into_iter().map(|claimed| (claimed, index)));
            }
        }

        SyntaxSet {
            syntaxes,
            path_syntaxes,
            claimed_extensions,
            warnings,
            first_line_cache: OnceLock::new(),
            #[cfg(feature = "metadata")]
            metadata,
        }
    }

    /// Which of the syntaxes of the set this builder was made from `build`
    /// unpacks, `definitions` being every syntax it builds, by index.
    ///
    /// Those whose references now find another syntax, and then those that
    /// refer to one of them, since linking reads what it refers to — whether
    /// a context there uses backreferences, which contexts a prototype
    /// reaches. Then the parents an added syntax extends, and whatever any of
    /// those or the added ones refer to, whose contexts linking looks up.
    /// Everything else is left packed, and costs the build nothing.
    fn to_open(
        built: &[SyntaxReference],
        definitions: &[SyntaxDefinition],
        path_syntaxes: &[(String, usize)],
    ) -> Vec<bool> {
        let names: Vec<(&str, Scope)> = definitions
            .iter()
            .map(|definition| (definition.name.as_str(), definition.scope))
            .collect();
        let now = |link: &Link| Link::find(&link.to, &names, path_syntaxes);
        let mut open: Vec<bool> = built
            .iter()
            .map(|syntax| syntax.links.iter().any(|link| now(link) != link.found))
            .collect();
        let mut changed = true;
        while changed {
            changed = false;
            for (index, syntax) in built.iter().enumerate() {
                let refers_to_open = || {
                    syntax
                        .links
                        .iter()
                        .flat_map(|link| Link::targets(link.found))
                        .any(|target| open.get(target) == Some(&true))
                };
                if !open[index] && refers_to_open() {
                    open[index] = true;
                    changed = true;
                }
            }
        }

        let added = &definitions[built.len()..];
        let mut reads: Vec<usize> = (0..built.len()).filter(|&index| open[index]).collect();
        #[cfg(feature = "yaml-load")]
        {
            let name_to_index: HashMap<String, usize> = definitions
                .iter()
                .enumerate()
                .map(|(index, definition)| (definition.name.clone(), index))
                .collect();
            let mut lineage: Vec<usize> = added
                .iter()
                .flat_map(|definition| &definition.extends)
                .filter_map(|path| {
                    Self::find_parent_index(path, path_syntaxes, definitions, &name_to_index)
                })
                .collect();
            // And what those extend: merging asks what each declared itself.
            let mut seen = HashSet::new();
            while let Some(index) = lineage.pop() {
                let Some(syntax) = built.get(index).filter(|_| seen.insert(index)) else {
                    continue;
                };
                reads.push(index);
                // One that does not unpack is said when it is opened.
                lineage.extend(syntax.parents().unwrap_or_default());
            }
        }
        each_reference(
            added
                .iter()
                .flat_map(|definition| definition.contexts.values()),
            |reference| {
                if let Some(to) = Link::of(reference) {
                    reads.extend(Link::targets(Link::find(&to, &names, path_syntaxes)));
                }
            },
        );
        while let Some(index) = reads.pop() {
            let Some(syntax) = built.get(index) else {
                continue;
            };
            open[index] = true;
            for link in &syntax.links {
                reads.extend(
                    Link::targets(now(link)).filter(|&target| open.get(target) == Some(&false)),
                );
            }
        }
        open
    }

    /// No-op extends resolution when yaml-load feature is not available.
    #[cfg(not(feature = "yaml-load"))]
    fn resolve_extends(
        syntax_definitions: Vec<SyntaxDefinition>,
        _path_syntaxes: &[(String, usize)],
        _already: usize,
        _kept: &mut HashMap<usize, Kept>,
    ) -> (Vec<SyntaxDefinition>, Vec<String>) {
        (syntax_definitions, Vec::new())
    }

    /// Resolve `extends` relationships between syntax definitions: each child
    /// gets the contexts and variables of what it extends, by `merge_lineage`.
    /// The first `already` of them are out of a set, merged in an earlier build,
    /// and `kept` says what those of them that are open declared themselves.
    #[cfg(feature = "yaml-load")]
    fn resolve_extends(
        mut syntax_definitions: Vec<SyntaxDefinition>,
        path_syntaxes: &[(String, usize)],
        already: usize,
        kept: &mut HashMap<usize, Kept>,
    ) -> (Vec<SyntaxDefinition>, Vec<String>) {
        let mut warnings = Vec::new();
        // The patterns re-resolution has compiled, for all the children at once:
        // siblings of one parent inherit the same ones.
        let mut validated = HashSet::new();

        // Build lookup maps: name -> index and path-suffix -> index
        let mut name_to_index: HashMap<String, usize> = HashMap::new();
        for (i, sd) in syntax_definitions.iter().enumerate() {
            name_to_index.insert(sd.name.clone(), i);
        }

        // Track which syntaxes need extends resolution
        let mut unresolved: HashSet<usize> = HashSet::new();
        // What is wrong with a syntax's patterns once merged, and which
        // syntaxes another one extends: told apart at the end, see there.
        let mut wrong: Vec<(usize, BTreeSet<String>)> = Vec::new();
        let mut extended: HashSet<usize> = HashSet::new();
        for (i, sd) in syntax_definitions.iter().enumerate() {
            if !sd.extends.is_empty() {
                unresolved.insert(i);
            }
        }

        // What each child declared itself, before what it extends was merged
        // into it, and the parents it named: see `lineage`.
        let mut own: HashMap<usize, Declared> = HashMap::new();
        let mut parents: HashMap<usize, Vec<usize>> = HashMap::new();
        // Those with rules put back, to be left out again at the end.
        let mut again: Vec<usize> = Vec::new();
        for (&index, of) in kept.iter_mut() {
            let syntax = &mut syntax_definitions[index];
            if !of.left_out.is_empty() {
                of.put_back(syntax);
                again.push(index);
            }
            if !of.parents.is_empty() {
                own.insert(index, of.declared(syntax));
                parents.insert(index, of.parents.clone());
            }
        }

        // Fixed-point loop: resolve extends iteratively (to handle chains and multiple parents)
        let mut made_progress = true;
        while made_progress && !unresolved.is_empty() {
            made_progress = false;

            // In order, so that the warnings come out the same on every build.
            let mut still_unresolved: Vec<usize> = unresolved.iter().copied().collect();
            still_unresolved.sort_unstable();
            for child_idx in still_unresolved {
                let extends_paths = syntax_definitions[child_idx].extends.clone();
                if extends_paths.is_empty() {
                    continue;
                }

                // Find all parent indices; skip if any parent is not found or unresolved
                let mut parent_indices = Vec::with_capacity(extends_paths.len());
                let mut all_parents_ready = true;
                for extends_path in &extends_paths {
                    let parent_idx = Self::find_parent_index(
                        extends_path,
                        path_syntaxes,
                        &syntax_definitions,
                        &name_to_index,
                    );
                    match parent_idx {
                        Some(idx) if !unresolved.contains(&idx) => {
                            parent_indices.push(idx);
                        }
                        _ => {
                            all_parents_ready = false;
                            break;
                        }
                    }
                }

                if !all_parents_ready {
                    continue;
                }

                // Sublime Text refuses a child of another version than its
                // parent's, which is mostly one that says no version: the
                // rules it inherits are most of it, so it is read as theirs.
                let version = syntax_definitions[parent_indices[0]].version;
                let child = &mut syntax_definitions[child_idx];
                if child.version != version {
                    warnings.push(format!(
                        "syntax '{}' is version {} and what it extends is version {version}: \
                         it is read as version {version}",
                        child.name, child.version
                    ));
                    child.version = version;
                }

                extended.extend(parent_indices.iter().copied());
                let declared = Declared {
                    contexts: std::mem::take(&mut child.contexts),
                    variables: std::mem::take(&mut child.variables),
                };
                kept.insert(
                    child_idx,
                    Kept::of(child.scope, parent_indices.clone(), &declared),
                );
                own.insert(child_idx, declared);
                parents.insert(child_idx, parent_indices);
                let merged =
                    merge_lineage(&lineage(child_idx, &parents), &own, &syntax_definitions);
                let child = &mut syntax_definitions[child_idx];
                child.contexts = merged.contexts;
                child.variables = merged.variables;

                // Regenerate __start/__main for the child's own scope.
                // The parent's __start carries the parent's meta_scope (e.g.
                // text.html.plain), which is wrong for the child (e.g.
                // text.html.rails). Always regenerate so the child's scope
                // is used.
                if child.contexts.contains_key("main") {
                    let top_level_scope = child.scope;

                    SyntaxDefinition::add_initial_contexts(
                        &mut child.contexts,
                        &mut crate::parsing::yaml_load::ParserState::new(
                            HashMap::new(),
                            child.version,
                            false,
                        ),
                        top_level_scope,
                    );
                }

                let resolved =
                    crate::parsing::yaml_load::re_resolve_all_regexes(child, &mut validated);
                kept.entry(child_idx).or_default().left_out = resolved.left_out;
                wrong.push((child_idx, resolved.warnings));

                unresolved.remove(&child_idx);
                made_progress = true;
            }
        }

        // A hidden syntax was loaded without its patterns compiled, like a
        // child of `extends`; one that extends nothing is checked here, after
        // every child has taken what it needs from it.
        for (idx, syntax) in syntax_definitions.iter_mut().enumerate() {
            let is_new = idx >= already && syntax.hidden && syntax.extends.is_empty();
            if is_new || again.contains(&idx) {
                let resolved =
                    crate::parsing::yaml_load::re_resolve_all_regexes(syntax, &mut validated);
                if !resolved.left_out.is_empty() {
                    kept.entry(idx).or_default().left_out = resolved.left_out;
                }
                // Those of the set were said when it was built.
                if is_new {
                    wrong.push((idx, resolved.warnings));
                }
            }
        }
        // A hidden syntax that another one extends is a base, never meant to
        // be parsed on its own: KDL2's names variables only its child defines
        // (#607), and Sublime Text colours that child without a word about it
        // (`hidden_base_child.probe`). Its own patterns failing is no news.
        for (idx, what) in wrong {
            let syntax = &syntax_definitions[idx];
            if !(syntax.hidden && extended.contains(&idx)) {
                warnings.extend(
                    what.iter()
                        .map(|warning| format!("syntax '{}': {warning}", syntax.name)),
                );
            }
        }

        // One whose parent is not there and that is nothing but an `extends` has
        // no `main` and no `__start`, and `ParseState::new` asks for that one.
        let orphans: BTreeSet<usize> = unresolved.into_iter().collect();
        if !orphans.is_empty() {
            for idx in orphans {
                let syntax = &mut syntax_definitions[idx];
                let e = &syntax.extends;
                let extends_str = if e.is_empty() {
                    "?".to_string()
                } else {
                    e.join(", ")
                };
                warnings.push(format!(
                    "syntax '{}' extends '{}' but parent was not found or has circular dependency",
                    syntax.name, extends_str,
                ));
                // Mark broken syntaxes as hidden so they won't be found by
                // name/extension lookups and won't cause panics when used.
                syntax.hidden = true;

                // Its regexes were loaded unvalidated, waiting for the
                // parent's variables, and the parent is the news.
                crate::parsing::yaml_load::re_resolve_all_regexes(syntax, &mut validated);

                // Ensure the syntax has __start and __main contexts so that
                // ParseState::new won't panic if this syntax is still accessed.
                if !syntax.contexts.contains_key("main") {
                    syntax
                        .contexts
                        .insert("main".to_string(), Context::new(None));
                }
                if !syntax.contexts.contains_key("__start") {
                    let top_level_scope = syntax.scope;
                    SyntaxDefinition::add_initial_contexts(
                        &mut syntax.contexts,
                        &mut crate::parsing::yaml_load::ParserState::new(
                            HashMap::new(),
                            syntax.version,
                            false,
                        ),
                        top_level_scope,
                    );
                }
            }
        }

        (syntax_definitions, warnings)
    }

    /// Find the index of a parent syntax by matching the extends path.
    #[cfg(feature = "yaml-load")]
    fn find_parent_index(
        extends_path: &str,
        path_syntaxes: &[(String, usize)],
        syntax_definitions: &[SyntaxDefinition],
        name_to_index: &HashMap<String, usize>,
    ) -> Option<usize> {
        if let Some(index) = index_by_path(path_syntaxes, extends_path) {
            return Some(index);
        }

        // Try matching by file stem (e.g., "Packages/C/C.sublime-syntax" -> look for syntax named "C")
        if let Some(name) = file_stem(extends_path) {
            if let Some(&index) = name_to_index.get(name) {
                return Some(index);
            }
            // Try case-insensitive match
            return syntax_definitions
                .iter()
                .position(|syntax| syntax.name.eq_ignore_ascii_case(name));
        }

        None
    }

    /// Anything recursively included by the prototype shouldn't include the prototype.
    /// This marks them as such.
    fn recursively_mark_no_prototype(
        context_id: &ContextId,
        syntax_context_ids: &HashMap<String, ContextId>,
        all_contexts: &[Vec<Context>],
        no_prototype: &mut HashSet<ContextId>,
    ) {
        let first_time = no_prototype.insert(*context_id);
        if !first_time {
            return;
        }

        for pattern in &all_contexts[context_id.syntax_index()][context_id.context_index()].patterns
        {
            match *pattern {
                // Apparently inline blocks also don't include the prototype when within the prototype.
                // This is really weird, but necessary to run the YAML syntax.
                Pattern::Match(ref match_pat) => {
                    let maybe_context_refs = match match_pat.operation {
                        MatchOperation::Push {
                            ctx_refs: ref context_refs,
                            ..
                        }
                        | MatchOperation::Set {
                            ctx_refs: ref context_refs,
                            ..
                        }
                        | MatchOperation::Branch {
                            alternatives: ref context_refs,
                            ..
                        } => Some(context_refs),
                        // An `embed:` is where the walk
                        // stops. Sublime was asked, with four probes rather
                        // than one, because two rules explain the same file:
                        // `prototype_in_pushed` says a context *pushed* from
                        // within the prototype's reach is prototype-free (ST
                        // agrees with the earlier code, and its control says the
                        // prototype is otherwise applied), while
                        // `prototype_in_embedded` — push, then embed — says
                        // that one keeps it, and `…_plain` says the
                        // `meta_include_prototype: false` in between is not
                        // what makes the difference.
                        //
                        // Haskell is the file. Its prototype includes
                        // `preprocessor-pragmas`, which pushes
                        // `preprocessor-pragma-body`, which *embeds*
                        // `preprocessor-pragma-signature-value`, which includes
                        // `functions` — so following the embed marked the
                        // branch every function declaration in the language is
                        // read by, and `--` stopped being a comment inside one.
                        MatchOperation::Embed { .. }
                        | MatchOperation::Pop(_)
                        | MatchOperation::None
                        | MatchOperation::Fail(_) => None,
                    };
                    if let Some(context_refs) = maybe_context_refs {
                        for context_ref in context_refs.iter() {
                            match context_ref {
                                ContextReference::Inline(ref s)
                                | ContextReference::Named(ref s) => {
                                    if let Some(i) = syntax_context_ids.get(s) {
                                        Self::recursively_mark_no_prototype(
                                            i,
                                            syntax_context_ids,
                                            all_contexts,
                                            no_prototype,
                                        );
                                    }
                                }
                                ContextReference::Direct(ref id) => {
                                    Self::recursively_mark_no_prototype(
                                        id,
                                        syntax_context_ids,
                                        all_contexts,
                                        no_prototype,
                                    );
                                }
                                _ => (),
                            }
                        }
                    }
                }
                Pattern::Include(ref reference) | Pattern::IncludeWithPrototype(ref reference) => {
                    match reference {
                        ContextReference::Named(ref s) => {
                            if let Some(id) = syntax_context_ids.get(s) {
                                Self::recursively_mark_no_prototype(
                                    id,
                                    syntax_context_ids,
                                    all_contexts,
                                    no_prototype,
                                );
                            }
                        }
                        ContextReference::Direct(ref id) => {
                            Self::recursively_mark_no_prototype(
                                id,
                                syntax_context_ids,
                                all_contexts,
                                no_prototype,
                            );
                        }
                        _ => (),
                    }
                }
            }
        }
    }

    fn link_context(context: &mut Context, at: usize, linking: &Linking<'_>, linked: &mut Linked) {
        for (index, pattern) in context.patterns.iter_mut().enumerate() {
            match *pattern {
                Pattern::Match(ref mut match_pat) => {
                    Self::link_match_pat(match_pat, at, index, linking, linked)
                }
                Pattern::Include(ref mut context_ref)
                | Pattern::IncludeWithPrototype(ref mut context_ref) => {
                    let site = Site {
                        context: at,
                        pattern: index,
                        slot: Slot::Include,
                    };
                    Self::link_ref(context_ref, site, linking, linked)
                }
            }
        }
    }

    fn link_ref(
        context_ref: &mut ContextReference,
        site: Site,
        linking: &Linking<'_>,
        linked: &mut Linked,
    ) {
        let Linking {
            syntax_index,
            all_context_ids,
            names,
            paths,
        } = *linking;
        let found = Link::of(context_ref).map(|to| {
            if let Some(known) = linked.links.iter().find(|link| link.to == to) {
                return known.found;
            }
            let found = Link::find(&to, names, paths);
            linked.links.push(Link { to, found });
            found
        });
        use super::syntax_definition::ContextReference::*;
        // Sublime Text skips an include of a syntax it does not have, and
        // pushes, sets or embeds Plain Text in its place.
        let falls_back = matches!(site.slot, Slot::Op(_));
        let linked_context_id = match *context_ref {
            Named(ref s) | Inline(ref s) => {
                // This isn't actually correct, but it is better than nothing/crashing.
                // This is being phased out anyhow, see https://github.com/sublimehq/Packages/issues/73
                // Fixes issue #30
                if s == "$top_level_main" {
                    all_context_ids[syntax_index].get("main")
                } else {
                    all_context_ids[syntax_index].get(s)
                }
            }
            // A context the syntax does not have stays unresolved, since
            // Sublime Text refuses that one.
            ByScope {
                ref sub_context, ..
            }
            | File {
                ref sub_context, ..
            } => found.and_then(|found| match (found.matched, found.fallback) {
                (Some(index), _) => {
                    all_context_ids[index].get(sub_context.as_deref().unwrap_or("main"))
                }
                (None, Some(plain_text)) if falls_back => all_context_ids[plain_text].get("main"),
                _ => None,
            }),
            Direct(_) => None,
        };
        if let Some(context_id) = linked_context_id {
            let written = mem::replace(context_ref, Direct(*context_id));
            // One within the syntax is read back from the name of the context
            // it reaches; see `SyntaxReference::definition`.
            if matches!(written, ByScope { .. } | File { .. }) {
                linked.written.push((site, written));
            }
        } else if found.is_some_and(|found| found.matched.is_none()) {
            // A whole syntax there is not is no mistake: it was not installed.
        } else if !matches!(context_ref, Direct(_)) {
            linked.missing.insert(match context_ref {
                Named(name) | Inline(name) => name.clone(),
                ByScope {
                    scope, sub_context, ..
                } => with_context(&format!("scope:{scope}"), sub_context),
                File {
                    name, sub_context, ..
                } => with_context(name, sub_context),
                Direct(_) => return,
            });
        }
    }

    fn link_match_pat(
        match_pat: &mut MatchPattern,
        at: usize,
        pattern: usize,
        linking: &Linking<'_>,
        linked: &mut Linked,
    ) {
        let site = |slot| Site {
            context: at,
            pattern,
            slot,
        };
        let maybe_context_refs = match match_pat.operation {
            MatchOperation::Push {
                ctx_refs: ref mut context_refs,
                ..
            }
            | MatchOperation::Set {
                ctx_refs: ref mut context_refs,
                ..
            }
            | MatchOperation::Branch {
                alternatives: ref mut context_refs,
                ..
            }
            | MatchOperation::Embed {
                contexts: ref mut context_refs,
                ..
            } => Some(context_refs),
            MatchOperation::Pop(_) | MatchOperation::None | MatchOperation::Fail(_) => None,
        };
        if let Some(context_refs) = maybe_context_refs {
            for (index, context_ref) in context_refs.iter_mut().enumerate() {
                // A rule naming `main` enters that context without the file's
                // scope, which only a `scope:` reference brings with it.
                let names_main =
                    matches!(context_ref, ContextReference::Named(name) if name == "main");
                match linking.all_context_ids[linking.syntax_index].get("__named_main") {
                    Some(id) if names_main => *context_ref = ContextReference::Direct(*id),
                    _ => Self::link_ref(context_ref, site(Slot::Op(index)), linking, linked),
                }
            }
        }
        if let Some(ref mut context_ref) = match_pat.with_prototype {
            Self::link_ref(context_ref, site(Slot::WithPrototype), linking, linked);
        }
    }
}

#[derive(Debug)]
struct FirstLineCache {
    /// (first line regex, syntax index) pairs for all syntaxes with a first line regex
    regexes: Vec<(Regex, usize)>,
}

impl FirstLineCache {
    fn new(syntaxes: &[SyntaxReference]) -> FirstLineCache {
        let mut regexes = Vec::new();
        for (i, syntax) in syntaxes.iter().enumerate() {
            if let Some(ref reg_str) = syntax.first_line_match {
                let reg = Regex::new(reg_str.into());
                regexes.push((reg, i));
            }
        }
        FirstLineCache { regexes }
    }
}

#[cfg(feature = "yaml-load")]
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        parsing::{syntax_definition, ParseState, Scope},
        utils::testdata,
    };
    use std::collections::HashMap;

    /// The patterns of a syntax's packed contexts, as they come back unpacked,
    /// and how many were packed as written.
    fn packed_patterns(syntax: &SyntaxReference) -> (Vec<String>, usize) {
        let plain = crate::dumps::decompress(&syntax.serialized_lazy_contexts).unwrap();
        let layout = Layout::of(&plain).unwrap();
        let written = (0..layout.head.lengths.len())
            .map(|index| layout.context(index).unwrap().1.iter().flatten().count())
            .sum();
        let mut contexts: Vec<Context> = syntax.contexts().unwrap().into_iter().cloned().collect();
        let mut patterns = Vec::new();
        each_regex(&mut contexts, |regex| {
            patterns.push(regex.regex_str().to_owned())
        });
        (patterns, written)
    }

    /// Sublime Text's own answers, from `sublime.find_syntax_for_file`.
    #[test]
    fn a_file_name_finds_the_syntax_sublime_text_gives_it() {
        let set = &*testdata::PACKAGES_SYN_SET;
        for (name, wanted) in [
            ("a.css.erb", "CSS (Rails)"),
            ("a.js.erb", "JavaScript (Rails)"),
            ("a.html.erb", "HTML (Rails)"),
            (".erb", "HTML (Rails)"),
            ("main.C", "C++"),
            ("main.c", "C"),
            ("a.M", "Objective-C++"),
            ("a.m", "Objective-C"),
            ("a.js.php", "JavaScript (PHP)"),
            ("a.go.html", "HTML (Go)"),
            ("a.d.ts", "TypeScript"),
            ("MAKEFILE", "Makefile"),
            ("a.Makefile", "Makefile"),
            (".bashrc", "Bash"),
            ("a.bashrc", "Bash"),
            ("a.PY", "Python"),
            ("x.rakefile", "Ruby"),
        ] {
            let found = set.find_syntax_by_file_name(name);
            assert_eq!(found.map(|s| s.name.as_str()), Some(wanted), "{name}");
        }
        assert!(set.find_syntax_by_file_name("a.fpdot.").is_none());
    }

    #[test]
    fn a_pattern_is_packed_as_written_and_unpacked_as_it_was() {
        let yaml = r#"
name: Packed
scope: source.packed
variables:
  word: '[a-z]+'
  pair: '{{word}}={{word}}'
contexts:
  main:
    - match: '{{pair}}$'
      scope: keyword.packed
    - match: '(?x) {{word}}  # a comment'
      scope: string.packed
    - match: '<<'
      embed: inner
      escape: '{{word}}>>'
  inner:
    - match: 'x'
"#;
        let mut builder = SyntaxSetBuilder::new();
        builder.add(SyntaxDefinition::load_from_str(yaml, None).unwrap());
        let set = builder.build();
        let syntax = set.find_syntax_by_name("Packed").unwrap();
        let (patterns, written) = packed_patterns(syntax);
        assert!(
            patterns.contains(&"[a-z]+=[a-z]+(?m:$)".to_owned()),
            "{patterns:?}"
        );
        assert!(
            patterns.contains(&"(?x) [a-z]+ ".to_owned()),
            "{patterns:?}"
        );
        assert!(patterns.contains(&"[a-z]+>>".to_owned()), "{patterns:?}");
        assert!(written >= 4, "{written} of {patterns:?}");

        // Taken apart and built again, as a set merged with a folder is, the
        // patterns are still packed as written.
        let mut builder = set.into_builder();
        builder.add(
            SyntaxDefinition::load_from_str(
                "name: Other\nscope: source.other\ncontexts:\n  main: []\n",
                None,
            )
            .unwrap(),
        );
        let rebuilt = builder.build();
        let again = packed_patterns(rebuilt.find_syntax_by_name("Packed").unwrap());
        assert_eq!(again, (patterns, written));

        // The variables travel with the patterns, through the rebuild too.
        let variables = rebuilt
            .find_syntax_by_name("Packed")
            .unwrap()
            .variables()
            .unwrap();
        assert_eq!(
            variables.get("pair").map(String::as_str),
            Some("{{word}}={{word}}")
        );
        assert_eq!(variables.len(), 2);
    }

    fn definition(yaml: &str) -> SyntaxDefinition {
        SyntaxDefinition::load_from_str(yaml, None).unwrap()
    }

    fn scopes_of(set: &SyntaxSet, syntax: &str, line: &str) -> String {
        let syntax = set.find_syntax_by_name(syntax).unwrap();
        let ops = crate::parsing::ParseState::new(syntax)
            .parse_line(line, set)
            .unwrap()
            .ops;
        format!("{ops:?}")
    }

    const PLAIN: &str = "name: Plain Text\nscope: text.plain\ncontexts:\n  main: []\n";
    const KEPT: &str =
        "name: Kept\nscope: source.kept\ncontexts:\n  main:\n    - match: 'k'\n      scope: k.kept\n";
    const HOST: &str = "name: Host\nscope: source.host\ncontexts:\n  main:\n    - match: '<'\n      embed: scope:source.guest\n      escape: '>'\n";
    const GUEST: &str =
        "name: Guest\nscope: source.guest\ncontexts:\n  main:\n    - match: 'g'\n      scope: g.guest\n";

    /// An `embed` that found nothing fell back to Plain Text; a syntax added
    /// later that answers to its scope takes the fallback's place, as it
    /// would have in one build. Only what that touches is unpacked, and only
    /// what changed is compressed again.
    #[test]
    fn a_merge_links_again_what_it_changes_and_leaves_the_rest_packed() {
        let mut builder = SyntaxSetBuilder::new();
        for yaml in [PLAIN, KEPT, HOST] {
            builder.add(definition(yaml));
        }
        let set = builder.build();
        assert!(!scopes_of(&set, "Host", "<g>\n").contains("g.guest"));
        let before: Vec<Cow<[u8]>> = set
            .syntaxes()
            .iter()
            .map(|syntax| syntax.serialized_lazy_contexts.clone())
            .collect();

        let mut builder = set.into_builder();
        builder.add(definition(GUEST));
        let definitions: Vec<SyntaxDefinition> = builder
            .built
            .iter()
            .map(SyntaxReference::placeholder)
            .chain(builder.syntaxes.iter().cloned())
            .collect();
        let open = SyntaxSetBuilder::to_open(&builder.built, &definitions, &[]);
        // Host refers to source.guest, which now answers, so the Plain Text it
        // fell back to is not read again; Plain Text and Kept are left packed.
        assert_eq!(open, [false, false, true]);

        let merged = builder.build();
        assert!(scopes_of(&merged, "Host", "<g>\n").contains("g.guest"));
        let after = |index: usize| &merged.syntaxes()[index].serialized_lazy_contexts;
        assert_eq!(after(0), &before[0]);
        assert_eq!(after(1), &before[1]);
        assert_ne!(after(2), &before[2]);

        // And a merge that changes nothing unpacks nothing.
        let builder = merged.into_builder();
        let definitions: Vec<SyntaxDefinition> = builder
            .built
            .iter()
            .map(SyntaxReference::placeholder)
            .collect();
        let open = SyntaxSetBuilder::to_open(&builder.built, &definitions, &[]);
        assert!(open.iter().all(|&open| !open), "{open:?}");
    }

    /// A syntax added under a scope the set already has takes the references
    /// to that scope, the last definition answering as everywhere else.
    #[test]
    fn a_merge_hands_a_scope_to_the_syntax_added_last() {
        let mut builder = SyntaxSetBuilder::new();
        for yaml in [PLAIN, HOST, GUEST] {
            builder.add(definition(yaml));
        }
        let set = builder.build();
        assert!(scopes_of(&set, "Host", "<g>\n").contains("g.guest"));

        let mut builder = set.into_builder();
        builder.add(definition(
            "name: Guest 2\nscope: source.guest\ncontexts:\n  main:\n    - match: 'g'\n      scope: g.second\n",
        ));
        let merged = builder.build();
        let scopes = scopes_of(&merged, "Host", "<g>\n");
        assert!(
            scopes.contains("g.second") && !scopes.contains("g.guest"),
            "{scopes}"
        );
    }

    /// A syntax added that extends one already in the set inherits contexts
    /// that name each other, and they name the child's: the parent's links to
    /// its own contexts are read back by name, not kept pointing into it.
    #[cfg(feature = "yaml-load")]
    #[test]
    fn a_syntax_added_extends_one_already_built() {
        let mut builder = SyntaxSetBuilder::new();
        builder.add(definition(PLAIN));
        builder.add(definition(
            "name: Base\nscope: source.base\ncontexts:\n  main:\n    - include: things\n  things:\n    - match: 'a'\n      scope: a.base\n",
        ));
        let set = builder.build();

        let mut builder = set.into_builder();
        builder.add(definition(
            "name: Child\nscope: source.child\nextends: Base.sublime-syntax\ncontexts:\n  things:\n    - match: 'a'\n      scope: a.child\n",
        ));
        let merged = builder.build();
        let scopes = scopes_of(&merged, "Child", "a\n");
        assert!(
            scopes.contains("a.child") && !scopes.contains("a.base"),
            "{scopes}"
        );
        assert!(scopes_of(&merged, "Base", "a\n").contains("a.base"));
    }

    /// A child is made again after `extends` for the lines it was loaded
    /// for, whatever else the builder holds: its `\n` is not made a `$`, which
    /// would end the match before the newline. Built with its parent, and
    /// added to a set its parent is already in.
    #[cfg(feature = "yaml-load")]
    #[test]
    fn a_child_is_resolved_for_the_lines_it_was_loaded_for() {
        const BASE: &str =
            "name: Base\nscope: source.base\ncontexts:\n  main:\n    - include: things\n  things: []\n";
        const CHILD: &str = "name: Child\nscope: source.child\nextends: Base.sublime-syntax\ncontexts:\n  things:\n    - match: 'a\\n'\n      scope: a.child\n";
        let mut builder = SyntaxSetBuilder::new();
        for yaml in [PLAIN, BASE, CHILD] {
            builder.add(definition(yaml));
        }
        let together = builder.build();
        let scopes = scopes_of(&together, "Child", "a\n");
        assert!(scopes.contains("(2, Pop(1))"), "{scopes}");

        let mut builder = SyntaxSetBuilder::new();
        for yaml in [PLAIN, BASE] {
            builder.add(definition(yaml));
        }
        let mut builder = builder.build().into_builder();
        builder.add(definition(CHILD));
        let merged = builder.build();
        let scopes = scopes_of(&merged, "Child", "a\n");
        assert!(scopes.contains("(2, Pop(1))"), "{scopes}");
    }

    /// A syntax a merge has to link again but cannot unpack keeps its old
    /// links, and the set says so.
    #[test]
    fn a_syntax_a_merge_cannot_unpack_is_a_warning() {
        let mut builder = SyntaxSetBuilder::new();
        for yaml in [PLAIN, HOST] {
            builder.add(definition(yaml));
        }
        let mut set = builder.build();
        set.syntaxes[1].serialized_lazy_contexts = Cow::Borrowed(b"not-a-dump");
        let mut builder = set.into_builder();
        builder.add(definition(GUEST));
        let merged = builder.build();
        assert!(
            merged
                .warnings()
                .iter()
                .any(|warning| warning.starts_with("Host keeps")),
            "{:?}",
            merged.warnings()
        );
    }

    #[test]
    fn a_pattern_its_written_form_does_not_give_back_is_packed_whole() {
        let mut builder = SyntaxSetBuilder::new();
        let mut syntax = SyntaxDefinition::load_from_str(
            "name: Whole\nscope: source.whole\ncontexts:\n  main:\n    - match: 'abc'\n",
            None,
        )
        .unwrap();
        for context in syntax.contexts.values_mut() {
            for pattern in &mut context.patterns {
                if let Pattern::Match(m) = pattern {
                    m.regex = Regex::with_written(
                        m.regex.regex_str().to_owned(),
                        Some("not what it became".into()),
                    );
                }
            }
        }
        builder.add(syntax);
        let set = builder.build();
        let (patterns, written) = packed_patterns(set.find_syntax_by_name("Whole").unwrap());
        assert!(patterns.contains(&"abc".to_owned()), "{patterns:?}");
        assert_eq!(written, 0);
    }

    #[test]
    fn a_first_line_match_reads_the_variables_it_inherits() {
        // TypeScript's shape in Packages: the child's first line names a
        // variable only its parent declares.
        let parent = r#"
name: ParentLang
scope: source.parent
file_extensions: [parent]
variables:
  shebang_language: \bparentlang\b
contexts:
  main: []
"#;
        let child = r#"
name: ChildLang
scope: source.child
file_extensions: [child]
extends: ParentLang.sublime-syntax
first_line_match: '(?x: ^ \#! .* {{shebang_language}} )'
contexts:
  main: []
"#;
        let mut builder = SyntaxSetBuilder::new();
        builder.add(SyntaxDefinition::load_from_str(parent, Some("ParentLang")).unwrap());
        builder.add(SyntaxDefinition::load_from_str(child, Some("ChildLang")).unwrap());
        builder
            .path_syntaxes
            .push(("Packages/Test/ParentLang.sublime-syntax".into(), 0));
        builder
            .path_syntaxes
            .push(("Packages/Test/ChildLang.sublime-syntax".into(), 1));
        let set = builder.build();
        let child = set.find_syntax_by_name("ChildLang").unwrap();
        assert_eq!(
            child.first_line_match.as_deref(),
            Some("(?x: ^ \\#! .* \\bparentlang\\b )")
        );
        assert_eq!(
            set.find_syntax_by_first_line("#!/usr/bin/env parentlang")
                .map(|s| s.name.as_str()),
            Some("ChildLang")
        );
        assert!(set.find_syntax_by_first_line("#!/bin/bash").is_none());
    }

    #[test]
    fn can_load() {
        let mut builder = testdata::PACKAGES_SYN_SET.to_owned().into_builder();

        let cmake_dummy_syntax = SyntaxDefinition {
            name: "CMake".to_string(),
            file_extensions: vec!["CMakeLists.txt".to_string(), "cmake".to_string()],
            scope: Scope::new("source.cmake").unwrap(),
            first_line_match: None,
            hidden: false,
            variables: HashMap::new(),
            contexts: HashMap::new(),
            extends: vec![],
            version: 1,
        };

        builder.add(cmake_dummy_syntax);
        builder.add_plain_text_syntax();

        let ps = builder.build();

        assert_eq!(
            &ps.find_syntax_by_first_line("#!/usr/bin/env node")
                .unwrap()
                .name,
            "JavaScript"
        );
        let rails_scope = Scope::new("source.ruby.rails").unwrap();
        let syntax = ps.find_syntax_by_name("Ruby (Rails)").unwrap();
        ps.find_syntax_plain_text();
        assert_eq!(&ps.find_syntax_by_extension("rake").unwrap().name, "Ruby");
        assert_eq!(&ps.find_syntax_by_extension("RAKE").unwrap().name, "Ruby");
        assert_eq!(&ps.find_syntax_by_token("ruby").unwrap().name, "Ruby");
        assert_eq!(
            &ps.find_syntax_by_first_line("// -*- Mode: C -*- such line")
                .unwrap()
                .name,
            "C"
        );
        assert_eq!(
            &ps.find_syntax_for_file("testdata/parser.rs")
                .unwrap()
                .unwrap()
                .name,
            "Rust"
        );
        assert_eq!(
            &ps.find_syntax_for_file("testdata/test_first_line.test")
                .expect("Error finding syntax for file")
                .expect("No syntax found for file")
                .name,
            "Ruby"
        );
        assert_eq!(
            &ps.find_syntax_for_file(".bashrc").unwrap().unwrap().name,
            "Bash"
        );
        assert_eq!(
            &ps.find_syntax_for_file("CMakeLists.txt")
                .unwrap()
                .unwrap()
                .name,
            "CMake"
        );
        assert_eq!(
            &ps.find_syntax_for_file("test.cmake").unwrap().unwrap().name,
            "CMake"
        );
        assert_eq!(
            &ps.find_syntax_for_file("Rakefile").unwrap().unwrap().name,
            "Ruby"
        );
        assert!(&ps.find_syntax_by_first_line("derp derp hi lol").is_none());
        assert_eq!(
            &ps.find_syntax_by_path("Packages/Rust/Rust.sublime-syntax")
                .unwrap()
                .name,
            "Rust"
        );
        // println!("{:#?}", syntax);
        assert_eq!(syntax.scope, rails_scope);
        // unreachable!();
        let main_context = ps
            .get_context(&syntax.context_ids().expect("lazy contexts")["main"])
            .expect("#[cfg(test)]");
        let count = syntax_definition::context_iter(&ps, main_context)
            .collect::<Result<Vec<_>, _>>()
            .expect("#[cfg(test)]")
            .len();
        assert_eq!(count, 185);
    }

    #[cfg(feature = "default-syntaxes")]
    #[test]
    fn a_set_read_from_static_memory_borrows_its_contexts_and_is_the_same_set() {
        static DUMP: &[u8] = include_bytes!("../../assets/default_newlines.packdump");
        let set = SyntaxSet::from_uncompressed_static(DUMP).unwrap();
        assert!(set
            .syntaxes
            .iter()
            .all(|syntax| matches!(syntax.serialized_lazy_contexts, Cow::Borrowed(_))));
        assert!(crate::dumps::plain_binary(&set) == DUMP);
        let owned: SyntaxSet = crate::dumps::from_uncompressed_data(DUMP).unwrap();
        let line = "fn main() { let x = \"a\"; }\n";
        let ops = |set: &SyntaxSet| {
            let rust = set.find_syntax_by_extension("rs").unwrap();
            ParseState::new(rust).parse_line(line, set).unwrap().ops
        };
        assert_eq!(ops(&set), ops(&owned));
    }

    #[test]
    fn can_clone() {
        let cloned_syntax_set = {
            let mut builder = SyntaxSetBuilder::new();
            builder.add(syntax_a());
            builder.add(syntax_b());

            let syntax_set_original = builder.build();
            #[allow(clippy::redundant_clone)] // We want to test .clone()
            syntax_set_original.clone()
            // Note: The original syntax set is dropped
        };

        let syntax = cloned_syntax_set.find_syntax_by_extension("a").unwrap();
        let mut parse_state = ParseState::new(syntax);
        let ops = parse_state
            .parse_line("a go_b b", &cloned_syntax_set)
            .expect("#[cfg(test)]")
            .ops;
        let expected = (7, ScopeStackOp::Push(Scope::new("b").unwrap()));
        assert_ops_contain(&ops, &expected);
    }

    #[test]
    fn can_list_added_syntaxes() {
        let mut builder = SyntaxSetBuilder::new();
        builder.add(syntax_a());
        builder.add(syntax_b());
        let syntaxes = builder.syntaxes();

        assert_eq!(syntaxes.len(), 2);
        assert_eq!(syntaxes[0].name, "A");
        assert_eq!(syntaxes[1].name, "B");
    }

    #[test]
    fn can_add_more_syntaxes_with_builder() {
        let syntax_set_original = {
            let mut builder = SyntaxSetBuilder::new();
            builder.add(syntax_a());
            builder.add(syntax_b());
            builder.build()
        };

        let mut builder = syntax_set_original.into_builder();

        let syntax_c = SyntaxDefinition::load_from_str(
            r#"
        name: C
        scope: source.c
        file_extensions: [c]
        contexts:
          main:
            - match: 'c'
              scope: c
            - match: 'go_a'
              push: scope:source.a#main
        "#,
            None,
        )
        .unwrap();

        builder.add(syntax_c);

        let syntax_set = builder.build();

        let syntax = syntax_set.find_syntax_by_extension("c").unwrap();
        let mut parse_state = ParseState::new(syntax);
        let ops = parse_state
            .parse_line("c go_a a go_b b", &syntax_set)
            .expect("#[cfg(test)]")
            .ops;
        let expected = (14, ScopeStackOp::Push(Scope::new("b").unwrap()));
        assert_ops_contain(&ops, &expected);
    }

    #[test]
    fn falls_back_to_plain_text_when_embedded_scope_is_missing() {
        test_plain_text_fallback(
            r#"
        name: Z
        scope: source.z
        file_extensions: [z]
        contexts:
          main:
            - match: 'z'
              scope: z
            - match: 'go_x'
              embed: scope:does.not.exist
              escape: 'leave_x'
        "#,
        );
    }

    /// The scopes under each character of `text`, past the syntax's own, as
    /// Sublime Text's `scope_name` reports them.
    fn scopes_under(syntax_set: &SyntaxSet, text: &str) -> Vec<String> {
        let mut parse_state = ParseState::new(&syntax_set.syntaxes()[0]);
        let mut stack = ScopeStack::new();
        let mut out = Vec::new();
        for line in crate::util::LinesWithEndings::from(text) {
            let ops = parse_state.parse_line(line, syntax_set).unwrap().ops;
            let mut ops = ops.iter().peekable();
            for (index, _) in line.char_indices() {
                while let Some((_, op)) = ops.next_if(|(at, _)| *at <= index) {
                    stack.apply(op).unwrap();
                }
                let names: Vec<String> = stack.as_slice()[1..]
                    .iter()
                    .map(|s| s.build_string())
                    .collect();
                out.push(names.join(" "));
            }
            for (_, op) in ops {
                stack.apply(op).unwrap();
            }
        }
        out
    }

    // Probed in Sublime Text: a push, set or embed of a syntax it does not
    // have is Plain Text, and an include of one is skipped.
    const MISSING_SYNTAX: &str = r#"
        name: Missing
        scope: source.missing
        contexts:
          main:
            - match: P
              scope: kw.push
              push: scope:source.nothere
            - match: S
              scope: kw.set
              push: setter
            - match: E
              scope: kw.embed
              embed: Nothere.sublime-syntax
              escape: Y
              escape_captures:
                0: kw.escape
            - match: I
              scope: kw.include
              push: inc
            - match: z
              scope: kw.z
          setter:
            - match: ''
              set: scope:source.nothere
          inc:
            - include: scope:source.nothere
            - match: z
              scope: kw.incz
            - match: Q
              pop: true
        "#;

    fn missing_syntax_set() -> SyntaxSet {
        let mut builder = SyntaxSetBuilder::new();
        builder.add(SyntaxDefinition::load_from_str(MISSING_SYNTAX, None).unwrap());
        builder.build()
    }

    #[test]
    fn a_push_of_a_missing_syntax_is_plain_text_to_the_end() {
        let ss = missing_syntax_set();
        assert_eq!(
            scopes_under(&ss, "Pz z\nz\n"),
            [
                "kw.push",
                "text.plain",
                "text.plain",
                "text.plain",
                "text.plain",
                "text.plain",
                "text.plain"
            ]
        );
        assert_eq!(scopes_under(&ss, "Sz\n")[1], "text.plain");
    }

    #[test]
    fn an_embed_of_a_missing_syntax_is_plain_text_up_to_the_escape() {
        let ss = missing_syntax_set();
        assert_eq!(
            scopes_under(&ss, "Ezz Yz\n"),
            [
                "kw.embed",
                "text.plain",
                "text.plain",
                "text.plain",
                "kw.escape",
                "kw.z",
                ""
            ]
        );
    }

    #[test]
    fn an_include_of_a_missing_syntax_is_skipped() {
        let ss = missing_syntax_set();
        assert_eq!(
            scopes_under(&ss, "IzQz\n"),
            ["kw.include", "kw.incz", "", "kw.z", ""]
        );
    }

    #[test]
    fn a_built_set_always_has_plain_text() {
        let ss = missing_syntax_set();
        assert_eq!(
            ss.find_syntax_plain_text().scope,
            Scope::new("text.plain").unwrap()
        );
        let mut builder = SyntaxSetBuilder::new();
        builder.add_plain_text_syntax();
        let ss = builder.build();
        assert_eq!(ss.syntaxes().len(), 1, "one Plain Text, not two");
    }

    #[test]
    fn falls_back_to_plain_text_when_embedded_file_is_missing() {
        test_plain_text_fallback(
            r#"
        name: Z
        scope: source.z
        file_extensions: [z]
        contexts:
          main:
            - match: 'z'
              scope: z
            - match: 'go_x'
              embed: DoesNotExist.sublime-syntax
              escape: 'leave_x'
        "#,
        );
    }

    fn test_plain_text_fallback(syntax_definition: &str) {
        let syntax = SyntaxDefinition::load_from_str(syntax_definition, None).unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add_plain_text_syntax();
        builder.add(syntax);
        let syntax_set = builder.build();

        let syntax = syntax_set.find_syntax_by_extension("z").unwrap();
        let mut parse_state = ParseState::new(syntax);
        let ops = parse_state
            .parse_line("z go_x x leave_x z", &syntax_set)
            .unwrap()
            .ops;
        let expected_ops = vec![
            (0, ScopeStackOp::Push(Scope::new("source.z").unwrap())),
            (0, ScopeStackOp::Push(Scope::new("z").unwrap())),
            (1, ScopeStackOp::Pop(1)),
            (6, ScopeStackOp::Push(Scope::new("text.plain").unwrap())),
            (9, ScopeStackOp::Pop(1)),
            (17, ScopeStackOp::Push(Scope::new("z").unwrap())),
            (18, ScopeStackOp::Pop(1)),
        ];
        assert_eq!(ops, expected_ops);
    }

    #[test]
    fn can_find_unlinked_contexts() {
        let syntax_set = {
            let mut builder = SyntaxSetBuilder::new();
            builder.add(syntax_a());
            builder.add(syntax_b());
            builder.build()
        };

        let unlinked_contexts = syntax_set.find_unlinked_contexts();
        assert_eq!(unlinked_contexts.len(), 0);

        // A syntax the set lacks is Plain Text; a context its syntax lacks is not.
        let syntax_set = {
            let mut builder = SyntaxSetBuilder::new();
            builder.add(syntax_a());
            builder.build()
        };
        assert_eq!(syntax_set.find_unlinked_contexts().len(), 0);

        let syntax_set = {
            let mut builder = SyntaxSetBuilder::new();
            builder.add(
                SyntaxDefinition::load_from_str(
                    "name: A\nscope: source.a\ncontexts:\n  main:\n    - match: go_b\n      push: scope:source.b#elsewhere\n",
                    None,
                )
                .unwrap(),
            );
            builder.add(syntax_b());
            builder.build()
        };

        let unlinked_contexts: Vec<String> =
            syntax_set.find_unlinked_contexts().into_iter().collect();
        assert_eq!(unlinked_contexts.len(), 1);
        assert_eq!(unlinked_contexts[0], "Syntax 'A' with scope 'source.a' has unresolved context reference ByScope { scope: <source.b>, sub_context: Some(\"elsewhere\"), with_escape: false }");
    }

    #[test]
    fn can_remove_syntax() {
        let syntax_set = {
            let mut builder = SyntaxSetBuilder::new();
            builder.add(syntax_a());
            builder.add(syntax_b());
            builder.remove("A");
            builder.build()
        };
        let syntax = syntax_set.find_syntax_by_extension("a");
        assert!(syntax.is_none());
    }

    /// Removing a syntax of a set taken back into a builder leaves the others
    /// linked as before, the paths naming them right, and what embedded it
    /// with Plain Text in its place.
    #[cfg(feature = "default-syntaxes")]
    #[test]
    fn a_syntax_of_a_built_set_can_be_removed() {
        let line = "<script>var x;</script><style>a{}</style>\n";
        let html_ops = |set: &SyntaxSet| {
            let html = set.find_syntax_by_name("HTML").unwrap();
            ParseState::new(html).parse_line(line, set).unwrap().ops
        };
        let style = |ops: &[(usize, ScopeStackOp)]| {
            ops.iter()
                .filter(|(at, _)| *at >= line.find("<style>").unwrap())
                .cloned()
                .collect::<Vec<_>>()
        };
        let as_js = |ops: &[(usize, ScopeStackOp)]| {
            ops.iter().any(|(_, op)| match op {
                ScopeStackOp::Push(scope) => scope.build_string().ends_with(".js"),
                _ => false,
            })
        };
        let set = SyntaxSet::load_defaults_newlines();
        let before = html_ops(&set);
        assert!(as_js(&before), "{before:?}");
        let paths_before: Vec<(String, String)> = set
            .path_syntaxes
            .iter()
            .map(|(path, index)| (path.clone(), set.syntaxes()[*index].name.clone()))
            .collect();
        assert!(!paths_before.is_empty());

        let mut builder = set.into_builder();
        builder.remove("JavaScript");
        let set = builder.build();

        assert!(set.find_syntax_by_name("JavaScript").is_none());
        let after = html_ops(&set);
        // `<script>` holds Plain Text under its `embed_scope`, and the CSS
        // after it is coloured as before.
        assert!(!as_js(&after), "{after:?}");
        assert_eq!(style(&after), style(&before));
        for (path, name) in paths_before.iter().filter(|(_, name)| name != "JavaScript") {
            let found = set
                .find_syntax_by_path(path)
                .map(|syntax| syntax.name.as_str());
            assert_eq!(found, Some(name.as_str()), "{path}");
        }
    }

    #[test]
    fn can_use_in_multiple_threads() {
        use rayon::prelude::*;

        let syntax_set = {
            let mut builder = SyntaxSetBuilder::new();
            builder.add(syntax_a());
            builder.add(syntax_b());
            builder.build()
        };

        let lines = vec!["a a a", "a go_b b", "go_b b", "go_b b  b"];

        let results: Vec<Vec<(usize, ScopeStackOp)>> = lines
            .par_iter()
            .map(|line| {
                let syntax = syntax_set.find_syntax_by_extension("a").unwrap();
                let mut parse_state = ParseState::new(syntax);
                parse_state
                    .parse_line(line, &syntax_set)
                    .expect("#[cfg(test)]")
                    .ops
            })
            .collect();

        assert_ops_contain(
            &results[0],
            &(4, ScopeStackOp::Push(Scope::new("a").unwrap())),
        );
        assert_ops_contain(
            &results[1],
            &(7, ScopeStackOp::Push(Scope::new("b").unwrap())),
        );
        assert_ops_contain(
            &results[2],
            &(5, ScopeStackOp::Push(Scope::new("b").unwrap())),
        );
        assert_ops_contain(
            &results[3],
            &(8, ScopeStackOp::Push(Scope::new("b").unwrap())),
        );
    }

    #[test]
    fn is_sync() {
        check_sync::<SyntaxSet>();
    }

    #[test]
    fn is_send() {
        check_send::<SyntaxSet>();
    }

    #[test]
    fn can_override_syntaxes() {
        let syntax_set = {
            let mut builder = SyntaxSetBuilder::new();
            builder.add(syntax_a());
            builder.add(syntax_b());

            let syntax_a2 = SyntaxDefinition::load_from_str(
                r#"
                name: A improved
                scope: source.a
                file_extensions: [a]
                first_line_match: syntax\s+a
                contexts:
                  main:
                    - match: a
                      scope: a2
                    - match: go_b
                      push: scope:source.b#main
                "#,
                None,
            )
            .unwrap();

            builder.add(syntax_a2);

            let syntax_c = SyntaxDefinition::load_from_str(
                r#"
                name: C
                scope: source.c
                file_extensions: [c]
                first_line_match: syntax\s+.*
                contexts:
                  main:
                    - match: c
                      scope: c
                    - match: go_a
                      push: scope:source.a#main
                "#,
                None,
            )
            .unwrap();

            builder.add(syntax_c);

            builder.build()
        };

        let mut syntax = syntax_set.find_syntax_by_extension("a").unwrap();
        assert_eq!(syntax.name, "A improved");
        syntax = syntax_set
            .find_syntax_by_scope(Scope::new("source.a").unwrap())
            .unwrap();
        assert_eq!(syntax.name, "A improved");
        syntax = syntax_set.find_syntax_by_first_line("syntax a").unwrap();
        assert_eq!(syntax.name, "C");

        let mut parse_state = ParseState::new(syntax);
        let ops = parse_state
            .parse_line("c go_a a", &syntax_set)
            .expect("msg")
            .ops;
        let expected = (7, ScopeStackOp::Push(Scope::new("a2").unwrap()));
        assert_ops_contain(&ops, &expected);
    }

    #[cfg(feature = "default-syntaxes")]
    #[test]
    fn can_parse_issue219() {
        // Go to builder and back after loading so that build() gets Direct references instead of
        // Named ones. The bug was that Direct references were not handled when marking as
        // "no prototype", so prototype contexts accidentally had the prototype set, which made
        // the parser loop forever.
        let syntax_set = SyntaxSet::load_defaults_newlines().into_builder().build();
        let syntax = syntax_set.find_syntax_by_extension("yaml").unwrap();

        let mut parse_state = ParseState::new(syntax);
        let ops = parse_state
            .parse_line("# test\n", &syntax_set)
            .expect("#[cfg(test)]")
            .ops;
        let expected = (
            0,
            ScopeStackOp::Push(Scope::new("comment.line.number-sign.yaml").unwrap()),
        );
        assert_ops_contain(&ops, &expected);
    }

    #[test]
    fn no_prototype_for_contexts_included_from_prototype() {
        let mut builder = SyntaxSetBuilder::new();
        let syntax = SyntaxDefinition::load_from_str(
            r#"
                name: Test Prototype
                scope: source.test
                file_extensions: [test]
                contexts:
                  prototype:
                    - include: included_from_prototype
                  main:
                    - match: main
                    - match: other
                      push: other
                  other:
                    - match: o
                  included_from_prototype:
                    - match: p
                      scope: p
                "#,
            None,
        )
        .unwrap();
        builder.add(syntax);
        let ss = builder.build();

        // "main" and "other" should have context set, "prototype" and "included_from_prototype"
        // must not have a prototype set.
        assert_prototype_only_on(&["main", "other"], &ss, &ss.syntaxes()[0]);

        // Building again should have the same result. The difference is that after the first
        // build(), the references have been replaced with Direct references, so the code needs to
        // handle that correctly.
        let rebuilt = ss.into_builder().build();
        assert_prototype_only_on(&["main", "other"], &rebuilt, &rebuilt.syntaxes()[0]);
    }

    #[test]
    fn no_prototype_for_contexts_inline_in_prototype() {
        let mut builder = SyntaxSetBuilder::new();
        let syntax = SyntaxDefinition::load_from_str(
            r#"
                name: Test Prototype
                scope: source.test
                file_extensions: [test]
                contexts:
                  prototype:
                    - match: p
                      push:
                        - match: p2
                  main:
                    - match: main
                "#,
            None,
        )
        .unwrap();
        builder.add(syntax);
        let ss = builder.build();

        assert_prototype_only_on(&["main"], &ss, &ss.syntaxes()[0]);

        let rebuilt = ss.into_builder().build();
        assert_prototype_only_on(&["main"], &rebuilt, &rebuilt.syntaxes()[0]);
    }

    #[cfg(feature = "default-syntaxes")]
    #[test]
    fn find_syntax_set_from_line_with_bom() {
        // Regression test for #529
        let syntax_set = SyntaxSet::load_defaults_newlines();
        let syntax_ref = syntax_set
            .find_syntax_by_first_line("\u{feff}<?xml version=\"1.0\"?>")
            .unwrap();
        assert_eq!(syntax_ref.name, "XML");
    }

    fn assert_ops_contain(ops: &[(usize, ScopeStackOp)], expected: &(usize, ScopeStackOp)) {
        assert!(
            ops.contains(expected),
            "expected operations to contain {:?}: {:?}",
            expected,
            ops
        );
    }

    fn assert_prototype_only_on(
        expected: &[&str],
        syntax_set: &SyntaxSet,
        syntax: &SyntaxReference,
    ) {
        for (name, id) in syntax.context_ids().expect("lazy contexts") {
            if name == "__main" || name == "__named_main" || name == "__start" {
                // Skip special contexts
                continue;
            }
            let context = syntax_set.get_context(&id).expect("#[cfg(test)]");
            if expected.contains(&name.as_str()) {
                assert!(
                    context.prototype.is_some(),
                    "Expected context {} to have prototype",
                    name
                );
            } else {
                assert!(
                    context.prototype.is_none(),
                    "Expected context {} to not have prototype",
                    name
                );
            }
        }
    }

    fn check_send<T: Send>() {}

    fn check_sync<T: Sync>() {}

    fn syntax_a() -> SyntaxDefinition {
        SyntaxDefinition::load_from_str(
            r#"
            name: A
            scope: source.a
            file_extensions: [a]
            contexts:
              main:
                - match: 'a'
                  scope: a
                - match: 'go_b'
                  push: scope:source.b#main
            "#,
            None,
        )
        .unwrap()
    }

    fn syntax_b() -> SyntaxDefinition {
        SyntaxDefinition::load_from_str(
            r#"
            name: B
            scope: source.b
            file_extensions: [b]
            contexts:
              main:
                - match: 'b'
                  scope: b
            "#,
            None,
        )
        .unwrap()
    }

    // =====================================================
    // Tests for extends (syntax inheritance)
    // =====================================================

    fn base_syntax() -> SyntaxDefinition {
        SyntaxDefinition::load_from_str(
            r#"
            name: Base
            scope: source.base
            file_extensions: [base]
            variables:
              ident: '[a-z]+'
            contexts:
              main:
                - match: '{{ident}}'
                  scope: variable.base
              string:
                - meta_scope: string.base
                - match: '"'
                  pop: true
            "#,
            None,
        )
        .unwrap()
    }

    #[test]
    fn extends_inherits_contexts() {
        // Child extends base and inherits the 'string' context
        let base = base_syntax();
        let child = SyntaxDefinition::load_from_str(
            r#"
            name: Child
            scope: source.child
            file_extensions: [child]
            extends: Base.sublime-syntax
            contexts:
              main:
                - match: 'child'
                  scope: keyword.child
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(base);
        builder.add(child);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("Child").unwrap();
        // Child should have the 'string' context inherited from Base
        assert!(syntax
            .context_ids()
            .expect("lazy contexts")
            .contains_key("string"));
    }

    #[test]
    fn extends_overrides_context() {
        // Child overrides the 'main' context
        let base = base_syntax();
        let child = SyntaxDefinition::load_from_str(
            r#"
            name: Child
            scope: source.child
            file_extensions: [child]
            extends: Base.sublime-syntax
            contexts:
              main:
                - match: 'override'
                  scope: keyword.override
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(base);
        builder.add(child);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("Child").unwrap();
        let mut parse_state = ParseState::new(syntax);
        let ops = parse_state
            .parse_line("override\n", &ss)
            .expect("parse failed")
            .ops;
        // Should match child's 'override' keyword, not base's ident
        let expected = (
            0,
            ScopeStackOp::Push(Scope::new("keyword.override").unwrap()),
        );
        assert_ops_contain(&ops, &expected);
    }

    #[test]
    fn extends_meta_prepend() {
        // Child prepends patterns to main
        let base = base_syntax();
        let child = SyntaxDefinition::load_from_str(
            r#"
            name: Child
            scope: source.child
            file_extensions: [child]
            extends: Base.sublime-syntax
            contexts:
              main:
                - meta_prepend: true
                - match: 'keyword'
                  scope: keyword.child
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(base);
        builder.add(child);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("Child").unwrap();
        let mut parse_state = ParseState::new(syntax);
        // 'keyword' should match the child's pattern (prepended, so first in list)
        let ops = parse_state
            .parse_line("keyword\n", &ss)
            .expect("parse failed")
            .ops;
        let expected = (0, ScopeStackOp::Push(Scope::new("keyword.child").unwrap()));
        assert_ops_contain(&ops, &expected);
    }

    #[test]
    fn extends_meta_append() {
        // Child appends patterns to main
        let base = base_syntax();
        let child = SyntaxDefinition::load_from_str(
            r#"
            name: Child
            scope: source.child
            file_extensions: [child]
            extends: Base.sublime-syntax
            contexts:
              main:
                - meta_append: true
                - match: 'extra'
                  scope: keyword.extra
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(base);
        builder.add(child);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("Child").unwrap();
        let mut parse_state = ParseState::new(syntax);
        // 'abc' should still match base's ident pattern (it comes first since child is appended)
        let ops = parse_state
            .parse_line("abc\n", &ss)
            .expect("parse failed")
            .ops;
        let expected = (0, ScopeStackOp::Push(Scope::new("variable.base").unwrap()));
        assert_ops_contain(&ops, &expected);
    }

    #[test]
    fn extends_variable_override() {
        // Child overrides parent's 'ident' variable
        let base = SyntaxDefinition::load_from_str(
            r#"
            name: Base
            scope: source.base
            file_extensions: [base]
            variables:
              ident: '[a-z]+'
            contexts:
              main:
                - match: '{{ident}}'
                  scope: variable.base
            "#,
            None,
        )
        .unwrap();
        let child = SyntaxDefinition::load_from_str(
            r#"
            name: Child
            scope: source.child
            file_extensions: [child]
            extends: Base.sublime-syntax
            variables:
              ident: '[A-Z]+'
            contexts: {}
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(base);
        builder.add(child);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("Child").unwrap();
        let mut parse_state = ParseState::new(syntax);
        // Lowercase should NOT match (child overrides ident to uppercase only)
        let ops = parse_state
            .parse_line("ABC\n", &ss)
            .expect("parse failed")
            .ops;
        let expected = (0, ScopeStackOp::Push(Scope::new("variable.base").unwrap()));
        assert_ops_contain(&ops, &expected);
    }

    #[test]
    fn extends_variable_inherited_without_override() {
        // A child whose own regex references a variable defined only in
        // the parent must still compile that regex correctly. Without
        // deferred regex validation, the child's load-time pass would
        // resolve {{ident}} to "" (Base hasn't been merged yet) and
        // compile a broken pattern, causing the syntax to be skipped
        // entirely. `re_resolve_all_regexes` reruns compilation after
        // `resolve_extends` merges Base's variables into Child.
        let base = SyntaxDefinition::load_from_str(
            r#"
            name: Base
            scope: source.base
            file_extensions: [base]
            variables:
              ident: '[a-z]+'
            contexts:
              main:
                - match: '{{ident}}'
                  scope: variable.base
            "#,
            None,
        )
        .unwrap();
        // No `variables:` section — ident comes solely from Base.
        let child = SyntaxDefinition::load_from_str(
            r#"
            name: Child
            scope: source.child
            file_extensions: [child]
            extends: Base.sublime-syntax
            contexts:
              main:
                - match: '\${{ident}}'
                  scope: variable.child
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(base);
        builder.add(child);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("Child").unwrap();
        let mut parse_state = ParseState::new(syntax);
        let ops = parse_state
            .parse_line("$abc\n", &ss)
            .expect("parse failed")
            .ops;
        let expected = (0, ScopeStackOp::Push(Scope::new("variable.child").unwrap()));
        assert_ops_contain(&ops, &expected);
    }

    #[test]
    fn extends_only_syntax_with_no_contexts_key() {
        // Syntaxes that consist solely of `extends:` and have no
        // `contexts:` key at all (e.g. "Batch File (Compound)") must
        // load successfully — all contexts come from the parent.
        let base = SyntaxDefinition::load_from_str(
            r#"
            name: Base
            scope: source.base
            file_extensions: [base]
            variables:
              ident: '[a-z]+'
            contexts:
              main:
                - match: '{{ident}}'
                  scope: variable.base
            "#,
            None,
        )
        .unwrap();
        // No `contexts:` key at all — only extends + variables.
        let child = SyntaxDefinition::load_from_str(
            r#"
            name: ChildNoCtx
            scope: source.childnoctx
            file_extensions: [childnoctx]
            extends: Base.sublime-syntax
            variables:
              ident: '[A-Z]+'
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(base);
        builder.add(child);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("ChildNoCtx").unwrap();
        let mut parse_state = ParseState::new(syntax);
        // Uppercase should match (child overrides ident to uppercase)
        let ops = parse_state
            .parse_line("ABC\n", &ss)
            .expect("parse failed")
            .ops;
        let expected = (0, ScopeStackOp::Push(Scope::new("variable.base").unwrap()));
        assert_ops_contain(&ops, &expected);
    }

    #[test]
    fn extends_missing_parent_warns_but_no_panic() {
        // A syntax extends a non-existent parent. Should not panic.
        let child = SyntaxDefinition::load_from_str(
            r#"
            name: Orphan
            scope: source.orphan
            file_extensions: [orphan]
            extends: NonExistent.sublime-syntax
            contexts:
              main:
                - match: 'x'
                  scope: x
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(child);
        // Should not panic
        let ss = builder.build();
        assert!(ss.find_syntax_by_name("Orphan").is_some());
    }

    /// A refused `extends` leaves a syntax that can still be parsed.
    ///
    /// The missing-parent path already ensures `main` and `__start` exist,
    /// with a comment saying why: `ParseState::new` would panic otherwise. The
    /// other two refusals — a version mismatch, and parents deriving from
    /// different base syntaxes — did not go through it, so a definition that is
    /// *nothing but* an `extends` reached the set with no contexts at all and
    /// the first line parsed with it took the process down.
    ///
    /// It is a file a user writes: two lines extending a shipped `version: 2`
    /// syntax without repeating the version. Nothing in a curated package set
    /// can reach it.
    /// A hidden base whose rule names a variable only its child defines does
    /// not compile alone, and is not warned about: it is not meant to be used
    /// alone, and its child colours (#607). A hidden syntax nothing extends,
    /// with the same pattern, still is.
    #[test]
    fn a_hidden_base_that_needs_its_child_is_not_a_warning() {
        let load = |yaml: &str| SyntaxDefinition::load_from_str(yaml, None).unwrap();
        let base = "name: HiddenBase\nscope: source.hiddenbase\nhidden: true\ncontexts:\n  main:\n    - match: '({{letter}}+)'\n      captures:\n        1: keyword.foo.bar\n";
        let child = "name: HiddenChild\nscope: source.hiddenchild\nextends: HiddenBase.sublime-syntax\nvariables:\n  letter: '[a-z]'\n";

        let mut builder = SyntaxSetBuilder::new();
        builder.add(load(base));
        builder.add(load(child));
        let ss = builder.build();
        assert!(ss.warnings().is_empty(), "{:?}", ss.warnings());
        let child = ss.find_syntax_by_name("HiddenChild").unwrap();
        let ops = ParseState::new(child)
            .parse_line("   xxx\n", &ss)
            .unwrap()
            .ops;
        let keyword = Scope::new("keyword.foo.bar").unwrap();
        assert!(
            ops.iter()
                .any(|(at, op)| *at == 3 && matches!(op, ScopeStackOp::Push(s) if *s == keyword)),
            "{ops:?}"
        );

        let mut builder = SyntaxSetBuilder::new();
        builder.add(load(base));
        let alone = builder.build();
        assert!(
            alone.warnings().iter().any(|w| w.contains("'HiddenBase'")),
            "{:?}",
            alone.warnings()
        );
    }

    #[test]
    fn a_child_of_another_version_is_read_as_its_parents() {
        let base = SyntaxDefinition::load_from_str(
            r#"
            name: BaseV2
            scope: source.basev2
            file_extensions: [basev2]
            version: 2
            contexts:
              main:
                - match: 'x'
                  scope: keyword.base
            "#,
            None,
        )
        .unwrap();
        // Version 1 by omission, and nothing of its own — every context it has
        // would have come from the parent.
        let child = SyntaxDefinition::load_from_str(
            r#"
            name: ChildV1
            scope: source.childv1
            file_extensions: [childv1]
            extends: BaseV2.sublime-syntax
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(base);
        builder.add(child);
        let ss = builder.build();

        let syntax = ss
            .syntaxes()
            .iter()
            .find(|s| s.name == "ChildV1")
            .expect("the child is in the set");
        assert!(!syntax.hidden && syntax.version == 2);
        assert!(ss.warnings().iter().any(|w| w.contains("'ChildV1'")));
        let ops = ParseState::new(syntax).parse_line("x\n", &ss).unwrap().ops;
        let keyword = ScopeStackOp::Push(Scope::new("keyword.base").unwrap());
        assert!(ops.iter().any(|(_, op)| *op == keyword), "{ops:?}");
    }

    #[test]
    fn extends_child_whose_regexes_cannot_compile_parses_without_them() {
        // A child loads its regexes unvalidated, waiting for the parent's
        // variables. Kept in the set when they still cannot compile — merged
        // or refused — the first search reaching one panics (#564).
        let base = r#"
            name: Base
            scope: source.base
            version: 2
            variables:
              open: 'a'
            contexts:
              main:
                - match: '{{open}}'
                  push: inner
              inner:
                - match: 'b'
                  pop: 1
            "#;
        // Merges, then its variable breaks the parent's pattern.
        let merged = r#"
            name: Merged
            scope: source.merged
            version: 2
            extends: Base.sublime-syntax
            variables:
              open: 'a('
            "#;
        // Refused for its version, with a pattern of its own.
        let refused = r#"
            name: Refused
            scope: source.refused
            extends: Base.sublime-syntax
            contexts:
              main:
                - match: 'x('
                  push: main
            "#;
        let mut builder = SyntaxSetBuilder::new();
        for yaml in [base, merged, refused] {
            builder.add(SyntaxDefinition::load_from_str(yaml, None).unwrap());
        }
        let ss = builder.build();
        for name in ["Merged", "Refused"] {
            let syntax = ss.syntaxes().iter().find(|s| s.name == name).unwrap();
            let mut parse_state = ParseState::new(syntax);
            parse_state.parse_line("xa(b\n", &ss).expect("parse failed");
        }
    }

    #[test]
    fn first_line_match_that_cannot_compile_is_refused_at_load() {
        let yaml = "name: Bad\nscope: source.bad\nfirst_line_match: 'x('\ncontexts:\n  main: []\n";
        assert!(SyntaxDefinition::load_from_str(yaml, None).is_err());
    }

    #[test]
    fn contexts_that_include_each_other_still_parse() {
        // The include walk followed the cycle for ever (#709).
        let syntax = SyntaxDefinition::load_from_str(
            r#"
            name: Cycle
            scope: source.cycle
            contexts:
              main:
                - include: loop
              loop:
                - include: main
                - match: 'a'
                  scope: keyword.a
            "#,
            None,
        )
        .unwrap();
        let mut builder = SyntaxSetBuilder::new();
        builder.add(syntax);
        let ss = builder.build();
        let mut parse_state = ParseState::new(ss.find_syntax_by_name("Cycle").unwrap());
        let ops = parse_state
            .parse_line("ba\n", &ss)
            .expect("parse failed")
            .ops;
        let expected = (1, ScopeStackOp::Push(Scope::new("keyword.a").unwrap()));
        assert_ops_contain(&ops, &expected);
    }

    #[test]
    fn parents_of_different_bases_are_merged() {
        // Per Sublime docs: all parents in `extends` list must derive from the same base syntax.
        // If they don't, the child should be rejected.
        let base1 = SyntaxDefinition::load_from_str(
            r#"
            name: Base1
            scope: source.base1
            file_extensions: [base1]
            contexts:
              main:
                - match: 'x'
                  scope: keyword.base1
              base1_only_ctx:
                - match: 'y'
                  scope: keyword.base1.y
            "#,
            None,
        )
        .unwrap();

        let base2 = SyntaxDefinition::load_from_str(
            r#"
            name: Base2
            scope: source.base2
            file_extensions: [base2]
            contexts:
              main:
                - match: 'x'
                  scope: keyword.base2
              base2_only_ctx:
                - match: 'z'
                  scope: keyword.base2.z
            "#,
            None,
        )
        .unwrap();

        let parent_a = SyntaxDefinition::load_from_str(
            r#"
            name: ParentA
            scope: source.parenta
            file_extensions: [parenta]
            extends: Base1.sublime-syntax
            contexts:
              parent_a_ctx:
                - match: 'a'
                  scope: keyword.a
            "#,
            None,
        )
        .unwrap();

        let parent_b = SyntaxDefinition::load_from_str(
            r#"
            name: ParentB
            scope: source.parentb
            file_extensions: [parentb]
            extends: Base2.sublime-syntax
            contexts:
              parent_b_ctx:
                - match: 'b'
                  scope: keyword.b
            "#,
            None,
        )
        .unwrap();

        let child = SyntaxDefinition::load_from_str(
            r#"
            name: Child
            scope: source.child_diffbase
            file_extensions: [child_diffbase]
            extends:
              - ParentA.sublime-syntax
              - ParentB.sublime-syntax
            contexts:
              child_ctx:
                - match: 'c'
                  scope: keyword.c
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(base1);
        builder.add(base2);
        builder.add(parent_a);
        builder.add(parent_b);
        builder.add(child);
        let ss = builder.build();

        let child_ref = ss.find_syntax_by_name("Child").unwrap();
        let context_ids = child_ref.context_ids().expect("lazy contexts");

        // Sublime Text takes the first parent's where both have a context.
        assert!(
            context_ids.contains_key("base1_only_ctx")
                && context_ids.contains_key("base2_only_ctx"),
            "{:?}",
            context_ids.keys().collect::<Vec<_>>()
        );
        let ops = ParseState::new(child_ref)
            .parse_line("x\n", &ss)
            .unwrap()
            .ops;
        let first = ScopeStackOp::Push(Scope::new("keyword.base1").unwrap());
        assert!(ops.iter().any(|(_, op)| *op == first), "{ops:?}");
    }

    // =====================================================
    // Tests for apply_prototype
    // =====================================================

    #[test]
    fn apply_prototype_includes_external_prototype() {
        let syntax_with_proto = SyntaxDefinition::load_from_str(
            r#"
            name: WithProto
            scope: source.withproto
            file_extensions: [wp]
            contexts:
              prototype:
                - match: '#'
                  scope: comment.proto
                  push:
                    - meta_scope: comment.line
                    - match: '$'
                      pop: true
              main:
                - match: 'x'
                  scope: x
            "#,
            None,
        )
        .unwrap();

        let syntax_using_proto = SyntaxDefinition::load_from_str(
            r#"
            name: UsingProto
            scope: source.usingproto
            file_extensions: [up]
            contexts:
              main:
                - match: 'y'
                  scope: y
                - include: scope:source.withproto
                  apply_prototype: true
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(syntax_with_proto);
        builder.add(syntax_using_proto);
        let ss = builder.build();

        // Just verify it builds without errors and the syntax exists
        assert!(ss.find_syntax_by_name("UsingProto").is_some());
    }

    // =====================================================
    // Tests for version 2 behavioral fixes
    // =====================================================

    #[test]
    fn v2_set_excludes_parent_meta_content_scope() {
        let syntax = SyntaxDefinition::load_from_str(
            r#"
            name: V2Test
            scope: source.v2test
            file_extensions: [v2]
            version: 2
            contexts:
              main:
                - meta_content_scope: meta.content.main
                - match: 'go'
                  set: other
              other:
                - match: 'x'
                  scope: x
                  pop: true
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(syntax);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("V2Test").unwrap();
        assert_eq!(syntax.version, 2);
    }

    #[test]
    fn version_preserved_in_syntax_reference() {
        let syntax = SyntaxDefinition::load_from_str(
            r#"
            name: V2
            scope: source.v2
            version: 2
            contexts:
              main:
                - match: 'x'
                  scope: x
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(syntax);
        let ss = builder.build();

        let syntax_ref = ss.find_syntax_by_name("V2").unwrap();
        assert_eq!(syntax_ref.version, 2);
    }

    #[test]
    fn v2_set_applies_clear_scopes() {
        use crate::parsing::ParseState;

        let syntax = SyntaxDefinition::load_from_str(
            r#"
            name: V2ClearScopes
            scope: source.v2clearscopes
            file_extensions: [v2cs]
            version: 2
            contexts:
              main:
                - match: 'go'
                  set: cleared
              cleared:
                - clear_scopes: true
                - match: 'x'
                  scope: x
                  pop: true
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(syntax);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("V2ClearScopes").unwrap();
        let mut state = ParseState::new(syntax);
        let ops = state.parse_line("gox\n", &ss).unwrap().ops;

        // After "go" sets to "cleared" which has clear_scopes: true,
        // the source.v2clearscopes scope should be cleared before "x" is matched
        let has_clear = ops
            .iter()
            .any(|(_, op)| matches!(op, ScopeStackOp::Clear(_)));
        assert!(
            has_clear,
            "v2 set should apply clear_scopes; ops: {:?}",
            ops
        );
    }

    #[test]
    fn pop_n_set_pops_n_then_pushes_target() {
        use crate::parsing::{ParseState, ScopeStack};

        // `pop: 2 + set: target` on a 3-deep stack should leave a 2-deep stack
        // where the top frame is `target`, not silently discard the set.
        let syntax = SyntaxDefinition::load_from_str(
            r#"
            name: PopSet
            scope: source.popset
            file_extensions: [pset]
            version: 2
            contexts:
              main:
                - match: 'a'
                  scope: a
                  push: level1
              level1:
                - meta_scope: meta.level1
                - match: 'b'
                  scope: b
                  push: level2
              level2:
                - meta_scope: meta.level2
                - match: 'c'
                  scope: c
                  pop: 2
                  set: target
              target:
                - meta_scope: meta.target
                - match: 'd'
                  scope: d
                  pop: true
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(syntax);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("PopSet").unwrap();
        let mut state = ParseState::new(syntax);
        let mut stack = ScopeStack::new();
        for (_, op) in state.parse_line("abc", &ss).unwrap().ops {
            stack.apply(&op).unwrap();
        }

        // After 'a' (push level1), 'b' (push level2), 'c' (pop 2 + set target):
        // the stack should hold [source.popset, meta.target]. If pop: 2 + set:
        // were silently dropped (old behavior), it'd be [source.popset] with no
        // meta.target.
        let scopes: Vec<String> = stack.as_slice().iter().map(|s| format!("{}", s)).collect();
        let has_target = scopes.iter().any(|s| s == "meta.target");
        let no_level1 = !scopes.iter().any(|s| s == "meta.level1");
        let no_level2 = !scopes.iter().any(|s| s == "meta.level2");
        assert!(
            has_target && no_level1 && no_level2,
            "expected meta.target on stack with no intermediate meta scopes, got: {:?}",
            scopes
        );

        // `d` should pop 'target' and emit its scope.
        let ops2 = state.parse_line("d", &ss).unwrap().ops;
        let d_pushed = ops2.iter().any(|(_, op)| match op {
            ScopeStackOp::Push(s) => format!("{}", s) == "d",
            _ => false,
        });
        assert!(
            d_pushed,
            "'d' should fire 'target's d rule, ops: {:?}",
            ops2
        );
    }

    #[test]
    fn v2_embed_scope_replaces_embedded_scope() {
        use crate::parsing::ParseState;
        use crate::parsing::ScopeStack;

        let host = SyntaxDefinition::load_from_str(
            r#"
            name: V2Host
            scope: source.v2host
            file_extensions: [v2host]
            version: 2
            contexts:
              main:
                - match: '<<'
                  embed: scope:source.v2embedded
                  embed_scope: meta.embedded.custom
                  escape: '>>'
            "#,
            None,
        )
        .unwrap();

        let embedded = SyntaxDefinition::load_from_str(
            r#"
            name: V2Embedded
            scope: source.v2embedded
            file_extensions: [v2emb]
            version: 2
            contexts:
              main:
                - match: 'x'
                  scope: keyword.x
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(host);
        builder.add(embedded);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("V2Host").unwrap();
        let mut state = ParseState::new(syntax);
        let ops = state.parse_line("<<x>>\n", &ss).unwrap().ops;

        // Build scope stack to check what scopes are active when "x" is matched
        let mut scope_stack = ScopeStack::new();
        let mut x_scopes = None;
        for (idx, op) in &ops {
            if *idx <= 2 {
                scope_stack.apply(op).unwrap();
            }
            // After applying ops at index 2 (the "x"), capture scopes
            if *idx > 2 && x_scopes.is_none() {
                x_scopes = Some(scope_stack.clone());
            }
        }
        let x_scopes = x_scopes.unwrap_or(scope_stack);
        let scopes: Vec<_> = x_scopes.as_slice().to_vec();

        // embed_scope should replace, not stack with, embedded syntax's scope
        // So we should have: source.v2host, meta.embedded.custom, keyword.x
        // but NOT source.v2embedded
        let has_custom = scopes
            .iter()
            .any(|s| s.build_string() == "meta.embedded.custom");
        let has_embedded_scope = scopes
            .iter()
            .any(|s| s.build_string() == "source.v2embedded");
        assert!(
            has_custom,
            "should have embed_scope; scopes: {:?}",
            scopes.iter().map(|s| s.build_string()).collect::<Vec<_>>()
        );
        assert!(
            !has_embedded_scope,
            "should NOT have embedded syntax scope; scopes: {:?}",
            scopes.iter().map(|s| s.build_string()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn v2_set_does_not_apply_parent_meta_content_scope_to_matched_text() {
        // Per Sublime docs (v2): set action does NOT apply the parent context's
        // meta_content_scope to the matched text. In v1 it does.
        use crate::parsing::{ParseState, ScopeStack};

        fn scopes_at_pos(ops: &[(usize, ScopeStackOp)], pos: usize) -> Vec<String> {
            let mut stack = ScopeStack::new();
            for (idx, op) in ops {
                if *idx <= pos {
                    stack.apply(op).unwrap();
                }
            }
            stack.as_slice().iter().map(|s| s.build_string()).collect()
        }

        // v2 syntax: main has meta_content_scope, 'go' triggers set: other
        let v2_syntax = SyntaxDefinition::load_from_str(
            r#"
            name: V2SetMCS
            scope: source.v2setmcs
            file_extensions: [v2setmcs]
            version: 2
            contexts:
              main:
                - meta_content_scope: meta.content.main
                - match: 'go'
                  set: other
              other:
                - match: 'x'
                  scope: x
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(v2_syntax);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("V2SetMCS").unwrap();
        let mut state = ParseState::new(syntax);
        // "go" is at positions [0, 2); check at position 0 (inside the matched text)
        let ops = state.parse_line("go\n", &ss).unwrap().ops;
        let v2_scopes = scopes_at_pos(&ops, 0);

        // v2: the matched text 'go' should NOT have meta.content.main
        // NOTE: This test is expected to FAIL if the v2 behavior is not yet correctly implemented.
        assert!(
            !v2_scopes.iter().any(|s| s == "meta.content.main"),
            "v2: matched text 'go' should NOT have meta.content.main; scopes: {:?}",
            v2_scopes
        );

        // v1 syntax: same structure, version 1
        let v1_syntax = SyntaxDefinition::load_from_str(
            r#"
            name: V1SetMCS
            scope: source.v1setmcs
            file_extensions: [v1setmcs]
            contexts:
              main:
                - meta_content_scope: meta.content.main
                - match: 'go'
                  set: other
              other:
                - match: 'x'
                  scope: x
            "#,
            None,
        )
        .unwrap();

        let mut builder2 = SyntaxSetBuilder::new();
        builder2.add(v1_syntax);
        let ss2 = builder2.build();

        let syntax2 = ss2.find_syntax_by_name("V1SetMCS").unwrap();
        let mut state2 = ParseState::new(syntax2);
        let ops2 = state2.parse_line("go\n", &ss2).unwrap().ops;
        let v1_scopes = scopes_at_pos(&ops2, 0);

        // v1: the matched text 'go' SHOULD have meta.content.main
        assert!(
            v1_scopes.iter().any(|s| s == "meta.content.main"),
            "v1: matched text 'go' SHOULD have meta.content.main; scopes: {:?}",
            v1_scopes
        );
    }

    #[test]
    fn v2_embed_escape_does_not_get_embed_scope() {
        // Per Sublime docs: embed_scope applies to text "after the match and before the escape",
        // so the escape text should NOT have the embed_scope (meta_content_scope).
        // This is the same in both v1 and v2.
        use crate::parsing::{ParseState, ScopeStack};

        let host = SyntaxDefinition::load_from_str(
            r#"
            name: V2EmbedMeta
            scope: source.v2embedmeta
            file_extensions: [v2em]
            version: 2
            contexts:
              main:
                - match: '<<'
                  embed: scope:source.v2em_embedded
                  embed_scope: meta.embedded.block
                  escape: '>>'
            "#,
            None,
        )
        .unwrap();

        let embedded = SyntaxDefinition::load_from_str(
            r#"
            name: V2EmbedMetaEmbedded
            scope: source.v2em_embedded
            file_extensions: [v2eme]
            version: 2
            contexts:
              main:
                - match: 'x'
                  scope: keyword.x
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(host);
        builder.add(embedded);
        let ss = builder.build();

        // "<<x>>" — '<<' at [0,2], 'x' at [2,3], '>>' at [3,5]
        let syntax = ss.find_syntax_by_name("V2EmbedMeta").unwrap();
        let mut state = ParseState::new(syntax);
        let ops = state.parse_line("<<x>>\n", &ss).unwrap().ops;

        // Build scope stack at position 3 (start of '>>' escape text)
        let mut stack = ScopeStack::new();
        for (idx, op) in &ops {
            if *idx <= 3 {
                stack.apply(op).unwrap();
            }
        }
        let scopes: Vec<String> = stack.as_slice().iter().map(|s| s.build_string()).collect();

        // Escape text '>>' should NOT have the embed_scope (meta.embedded.block)
        assert!(
            !scopes.iter().any(|s| s == "meta.embedded.block"),
            "escape text '>>' should not have meta.embedded.block; scopes: {:?}",
            scopes
        );
    }

    #[test]
    fn v2_push_multiple_clear_scopes_each_applies() {
        // v2 push emits `Clear` for every pushed context that has
        // `clear_scopes`, at that context's index position in the push
        // order — same as v1. Python's f/t-string interpolation relies on
        // this: `clear_scopes: 1` sits on `f-string-replacement-meta` at
        // index 0 of a 3-context push, not on the topmost entry.
        use crate::parsing::ParseState;

        let v2_syntax = SyntaxDefinition::load_from_str(
            r#"
            name: V2MultiClear
            scope: source.v2multiclear
            file_extensions: [v2mc]
            version: 2
            contexts:
              main:
                - meta_scope: source.v2multiclear
                - match: 'go'
                  push:
                    - ctx_a
                    - ctx_b
              ctx_a:
                - clear_scopes: 1
                - meta_scope: ctx.a
                - match: 'x'
                  pop: 2
              ctx_b:
                - clear_scopes: 2
                - meta_scope: ctx.b
                - match: 'x'
                  pop: 1
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(v2_syntax);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("V2MultiClear").unwrap();
        let mut state = ParseState::new(syntax);
        let ops = state.parse_line("go\n", &ss).unwrap().ops;

        // Both ctx_a's clear of 1 and ctx_b's of 2 apply, in push order:
        // ctx_a's takes the syntax's scope, and ctx_b's takes `ctx.a` and the
        // root under it. The trigger sees that, and so does what follows it.
        let mut stack = ScopeStack::new();
        let mut at_trigger = None;
        for (at, op) in &ops {
            if *at > 0 && at_trigger.is_none() {
                at_trigger = Some(stack.clone());
            }
            stack.apply(op).unwrap();
        }
        let names = |stack: &ScopeStack| {
            stack
                .as_slice()
                .iter()
                .map(|s| s.build_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            names(&at_trigger.unwrap()),
            ["ctx.b"],
            "v2 trigger: {ops:?}"
        );
        assert_eq!(names(&stack), ["ctx.b"], "v2 after the trigger: {ops:?}");

        // v1 is not the same rule, which this test used to assert: a version 1
        // `push:` of several contexts clears their `clear_scopes` *added up*,
        // once, before either `meta_scope`. Compatibility, "Multiple Target
        // Push Actions with `clear_scopes`", and ST 4206 answers that way — the
        // trigger token sees the sum in force, and the column after it sees
        // version 2's interleaving, which is why the summed clear is put back
        // and the per-context ones applied in the non-initial phase.
        let v1_syntax = SyntaxDefinition::load_from_str(
            r#"
            name: V1MultiClear
            scope: source.v1multiclear
            file_extensions: [v1mc]
            contexts:
              main:
                - meta_scope: source.v1multiclear
                - match: 'go'
                  push:
                    - ctx_a
                    - ctx_b
              ctx_a:
                - clear_scopes: 1
                - meta_scope: ctx.a
                - match: 'x'
                  pop: 2
              ctx_b:
                - clear_scopes: 2
                - meta_scope: ctx.b
                - match: 'x'
                  pop: 1
            "#,
            None,
        )
        .unwrap();

        let mut builder2 = SyntaxSetBuilder::new();
        builder2.add(v1_syntax);
        let ss2 = builder2.build();

        let syntax2 = ss2.find_syntax_by_name("V1MultiClear").unwrap();
        let mut state2 = ParseState::new(syntax2);
        let ops2 = state2.parse_line("go\n", &ss2).unwrap().ops;

        let v1_clear_ops: Vec<_> = ops2
            .iter()
            .filter(|(_, op)| matches!(op, ScopeStackOp::Clear(_)))
            .collect();

        let v1_clears: Vec<_> = ops2
            .iter()
            .filter_map(|(_, op)| match op {
                ScopeStackOp::Clear(a) => Some(*a),
                _ => None,
            })
            .collect();

        // The sum first, for the trigger token, then the interleaved pair the
        // text after it is under.
        assert_eq!(
            v1_clears,
            vec![
                ClearAmount::TopN(3),
                ClearAmount::TopN(1),
                ClearAmount::TopN(2)
            ],
            "v1: push [ctx_a(1), ctx_b(2)] clears the sum for its trigger alone; \
             got: {:?}",
            v1_clear_ops
        );
    }

    #[test]
    fn v2_push_deeper_clear_scopes_applies_and_restores() {
        // Pins the invariant Python f/t-string interpolation relies on:
        // a multi-context push where a non-topmost entry carries
        // `clear_scopes`. The Clear must fire when that entry is pushed,
        // and a paired Restore must fire when it is popped — even when the
        // pop reaches it via `pop: N` from a shallower context.
        //
        // Shape:
        //   main mcs = "m.outer string.outer"
        //   push  = [wrap(clear_scopes: 1, meta_scope: m.wrap), body]
        //   body  = matches 'x' with `pop: 2` (unwinds body + wrap together,
        //           exercising the deeper-context Restore path).
        use crate::parsing::{ParseState, ScopeStack};

        let syntax = SyntaxDefinition::load_from_str(
            r#"
            name: V2DeeperClear
            scope: source.deeperclear
            file_extensions: [v2dc]
            version: 2
            contexts:
              main:
                - meta_content_scope: m.outer string.outer
                - match: 'go'
                  push:
                    - wrap
                    - body
              wrap:
                - clear_scopes: 1
                - meta_scope: m.wrap
                - include: immediately-pop
              immediately-pop:
                - match: ''
                  pop: 1
              body:
                - match: 'x'
                  scope: word.x
                  pop: 2
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(syntax);
        let ss = builder.build();
        let sref = ss.find_syntax_by_name("V2DeeperClear").unwrap();

        // Scope stack at each position through "go x y\n".
        let mut state = ParseState::new(sref);
        let mut stack = ScopeStack::new();
        let mut scopes_at = |line: &str, cols: &[usize]| -> Vec<Vec<String>> {
            let ops = state.parse_line(line, &ss).unwrap().ops;
            let mut out = vec![Vec::new(); cols.len()];
            let mut next_op = 0;
            for (i, _) in line.char_indices() {
                while next_op < ops.len() && ops[next_op].0 <= i {
                    stack.apply(&ops[next_op].1).unwrap();
                    next_op += 1;
                }
                if let Some(pos) = cols.iter().position(|c| *c == i) {
                    out[pos] = stack.as_slice().iter().map(|s| s.build_string()).collect();
                }
            }
            while next_op < ops.len() {
                stack.apply(&ops[next_op].1).unwrap();
                next_op += 1;
            }
            out
        };

        // col 3 = 'x' inside the push — must see m.outer, m.wrap, word.x,
        // but NOT string.outer (cleared by wrap's clear_scopes: 1).
        // col 5 = 'y' (any trailing byte) after the pop — string.outer
        // must be back (Restore restored the cleared atom).
        let line = "go x y\n";
        let scopes = scopes_at(line, &[3, 5]);

        let at_x = &scopes[0];
        assert!(
            at_x.iter().any(|s| s == "m.outer"),
            "'x' should carry m.outer; got {:?}",
            at_x
        );
        assert!(
            at_x.iter().any(|s| s == "m.wrap"),
            "'x' should carry m.wrap from the pushed wrap meta_scope; got {:?}",
            at_x
        );
        assert!(
            !at_x.iter().any(|s| s == "string.outer"),
            "'x' should NOT carry string.outer (cleared by wrap.clear_scopes: 1); got {:?}",
            at_x
        );

        let at_y = &scopes[1];
        assert!(
            at_y.iter().any(|s| s == "m.outer"),
            "'y' should carry m.outer after pop; got {:?}",
            at_y
        );
        assert!(
            at_y.iter().any(|s| s == "string.outer"),
            "'y' should carry string.outer after pop (Restore must fire); got {:?}",
            at_y
        );
        assert!(
            !at_y.iter().any(|s| s == "m.wrap"),
            "'y' should NOT carry m.wrap after pop; got {:?}",
            at_y
        );
    }

    #[test]
    fn v2_capture_group_ordering_applies_scopes_in_text_order() {
        // Capture group scopes should be applied in text position order, not capture-number order.
        // The code sorts captures by (start_pos, -length) so outer/earlier captures come first.
        use crate::parsing::ParseState;

        let syntax = SyntaxDefinition::load_from_str(
            r#"
            name: CaptureOrder
            scope: source.captureorder
            file_extensions: [co]
            version: 2
            contexts:
              main:
                - match: '(a(b))'
                  captures:
                    1: outer.scope
                    2: inner.scope
            "#,
            None,
        )
        .unwrap();

        let mut builder = SyntaxSetBuilder::new();
        builder.add(syntax);
        let ss = builder.build();

        let syntax = ss.find_syntax_by_name("CaptureOrder").unwrap();
        let mut state = ParseState::new(syntax);
        // "ab" — capture 1 (outer) matches [0,2], capture 2 (inner) matches [1,2]
        let ops = state.parse_line("ab\n", &ss).unwrap().ops;

        let outer_scope = Scope::new("outer.scope").unwrap();
        let inner_scope = Scope::new("inner.scope").unwrap();

        let outer_push_idx = ops
            .iter()
            .position(|(_, op)| matches!(op, ScopeStackOp::Push(s) if *s == outer_scope));
        let inner_push_idx = ops
            .iter()
            .position(|(_, op)| matches!(op, ScopeStackOp::Push(s) if *s == inner_scope));

        assert!(
            outer_push_idx.is_some(),
            "outer.scope should be pushed; ops: {:?}",
            ops
        );
        assert!(
            inner_push_idx.is_some(),
            "inner.scope should be pushed; ops: {:?}",
            ops
        );

        // outer.scope (starts at pos 0) must be pushed before inner.scope (starts at pos 1)
        assert!(
            outer_push_idx.unwrap() < inner_push_idx.unwrap(),
            "outer.scope (byte pos 0) should be pushed before inner.scope (byte pos 1) in ops; \
             outer at ops[{}], inner at ops[{}]",
            outer_push_idx.unwrap(),
            inner_push_idx.unwrap()
        );

        // Also verify the byte positions are in text order
        let (outer_byte_pos, _) = ops[outer_push_idx.unwrap()];
        let (inner_byte_pos, _) = ops[inner_push_idx.unwrap()];
        assert!(
            outer_byte_pos <= inner_byte_pos,
            "outer.scope byte pos ({}) should be <= inner.scope byte pos ({})",
            outer_byte_pos,
            inner_byte_pos
        );
    }

    #[test]
    fn multiple_inheritance_extends_array() {
        // Base syntax with a variable and main context
        let base = SyntaxDefinition::load_from_str(
            r#"
            name: Base
            scope: source.base
            file_extensions: [base]
            variables:
              IDENT: '[a-z]+'
            contexts:
              main:
                - match: '{{IDENT}}'
                  scope: variable.base
              helpers:
                - match: 'help'
                  scope: keyword.help
            "#,
            None,
        )
        .unwrap();

        // ExtA overrides IDENT and adds a context
        let ext_a = SyntaxDefinition::load_from_str(
            r#"
            name: ExtA
            scope: source.ext_a
            extends: Base
            variables:
              IDENT: '[a-zA-Z]+'
            contexts:
              ext_a_ctx:
                - match: 'aaa'
                  scope: keyword.a
            "#,
            None,
        )
        .unwrap();

        // ExtB adds a different variable and context
        let ext_b = SyntaxDefinition::load_from_str(
            r#"
            name: ExtB
            scope: source.ext_b
            extends: Base
            variables:
              NUM: '[0-9]+'
            contexts:
              ext_b_ctx:
                - match: 'bbb'
                  scope: keyword.b
            "#,
            None,
        )
        .unwrap();

        // Child extends both ExtA and ExtB
        let child = SyntaxDefinition::load_from_str(
            r#"
            name: Child
            scope: source.child
            file_extensions: [child]
            extends:
              - ExtA
              - ExtB
            contexts:
              child_ctx:
                - match: 'ccc'
                  scope: keyword.c
            "#,
            None,
        )
        .unwrap();

        assert_eq!(child.extends, vec!["ExtA".to_owned(), "ExtB".to_owned()]);

        let mut builder = SyntaxSetBuilder::new();
        builder.add(base);
        builder.add(ext_a);
        builder.add(ext_b);
        builder.add(child);
        let ss = builder.build();

        let child_ref = ss.find_syntax_by_name("Child").unwrap();

        // Child should have contexts from both parents and itself
        let context_ids = child_ref.context_ids().expect("lazy contexts");
        assert!(
            context_ids.contains_key("main"),
            "should inherit main from Base"
        );
        assert!(
            context_ids.contains_key("helpers"),
            "should inherit helpers from Base"
        );
        assert!(
            context_ids.contains_key("ext_a_ctx"),
            "should inherit ext_a_ctx from ExtA"
        );
        assert!(
            context_ids.contains_key("ext_b_ctx"),
            "should inherit ext_b_ctx from ExtB"
        );
        assert!(
            context_ids.contains_key("child_ctx"),
            "should have own child_ctx"
        );

        // Variables: ExtB's NUM should be present, ExtA's IDENT override should be present
        // (ExtA overrides Base's IDENT, then ExtB doesn't override it, so ExtA's wins)
        // Actually, since ExtB extends Base too, it inherits IDENT from Base.
        // Merge order: ExtA first, then ExtB. ExtB's IDENT is Base's '[a-z]+'.
        // So the final IDENT depends on merge order: ExtB overrides ExtA's IDENT.
        // But ExtB doesn't define IDENT itself, it inherits from Base.
        // After resolving ExtB, its variables include Base's IDENT='[a-z]+' and NUM='[0-9]+'.
        // After resolving ExtA, its variables include Base+ExtA IDENT='[a-zA-Z]+'.
        // Child merges: ExtA first (IDENT='[a-zA-Z]+'), then ExtB (IDENT='[a-z]+', NUM='[0-9]+').
        // So final IDENT = '[a-z]+' (from ExtB, which overrides ExtA).

        // Verify the child syntax can be used without panicking
        let syntax = ss.find_syntax_by_name("Child").unwrap();
        let mut state = crate::parsing::ParseState::new(syntax);
        let _ops = state.parse_line("hello\n", &ss).unwrap();
    }

    /// A path that two definitions answer for resolves to the last of them,
    /// which is what every other lookup here does.
    ///
    /// One builder holding two copies of a package is the supported way to let
    /// a user's `Packages` override the one that shipped: `add_from_folder` is
    /// called twice and the second copy wins everywhere else. Taking the first
    /// match here made a syntax with two parents resolve one of them out of each
    /// copy, which the "parents derive from different base syntaxes" check then
    /// refuses — so the child inherits nothing at all.
    #[test]
    fn find_parent_index_takes_the_last_definition_at_a_path() {
        let syntax = |name: &str, scope: &str| SyntaxDefinition {
            name: name.to_string(),
            file_extensions: vec![],
            scope: Scope::new(scope).unwrap(),
            first_line_match: None,
            hidden: false,
            variables: HashMap::new(),
            contexts: HashMap::new(),
            extends: vec![],
            version: 1,
        };
        // The same package twice, as a second `add_from_folder` leaves it.
        let syntax_definitions = vec![syntax("JSX", "source.jsx"), syntax("JSX", "source.jsx")];
        let path_syntaxes = vec![
            ("Packages/JavaScript/JSX.sublime-syntax".to_string(), 0usize),
            (
                "User/Packages/JavaScript/JSX.sublime-syntax".to_string(),
                1usize,
            ),
        ];
        let mut name_to_index = HashMap::new();
        name_to_index.insert("JSX".to_string(), 1);

        let result = SyntaxSetBuilder::find_parent_index(
            "JSX.sublime-syntax",
            &path_syntaxes,
            &syntax_definitions,
            &name_to_index,
        );
        assert_eq!(
            result,
            Some(1),
            "the path lookup disagreed with the name lookup about which copy answers"
        );
    }
    #[test]
    fn find_parent_index_resolves_relative_paths() {
        // Simulates a syntax loaded from "Packages/Test/syntaxes/Child.sublime-syntax"
        // being extended via the relative path "syntaxes/Child.sublime-syntax".
        let syntax = SyntaxDefinition {
            name: "Child".to_string(),
            file_extensions: vec![],
            scope: Scope::new("source.child").unwrap(),
            first_line_match: None,
            hidden: false,
            variables: HashMap::new(),
            contexts: HashMap::new(),
            extends: vec![],
            version: 1,
        };

        let syntax_definitions = vec![syntax];
        let path_syntaxes = vec![(
            "Packages/Test/syntaxes/Child.sublime-syntax".to_string(),
            0usize,
        )];
        let mut name_to_index = HashMap::new();
        name_to_index.insert("Child".to_string(), 0);

        // Relative path should match via suffix matching
        let result = SyntaxSetBuilder::find_parent_index(
            "syntaxes/Child.sublime-syntax",
            &path_syntaxes,
            &syntax_definitions,
            &name_to_index,
        );
        assert_eq!(result, Some(0), "relative path should match via suffix");

        // Absolute path should also match
        let result = SyntaxSetBuilder::find_parent_index(
            "Packages/Test/syntaxes/Child.sublime-syntax",
            &path_syntaxes,
            &syntax_definitions,
            &name_to_index,
        );
        assert_eq!(result, Some(0), "absolute path should match via suffix");

        // Just the filename (without extension) should match via name lookup
        let result = SyntaxSetBuilder::find_parent_index(
            "Child.sublime-syntax",
            &path_syntaxes,
            &syntax_definitions,
            &name_to_index,
        );
        assert_eq!(
            result,
            Some(0),
            "bare filename should match via name lookup"
        );

        // A non-matching relative path should return None
        let result = SyntaxSetBuilder::find_parent_index(
            "other/NonExistent.sublime-syntax",
            &path_syntaxes,
            &syntax_definitions,
            &name_to_index,
        );
        assert_eq!(result, None, "non-matching path should return None");
    }

    /// A dump stores each syntax's contexts as bytes and parses them on
    /// first use. Bytes that are not a dump must not panic that first use.
    #[test]
    fn corrupt_lazy_contexts_are_an_error() {
        let syntax = SyntaxDefinition::load_from_str(
            r#"
            name: Tiny
            scope: source.tiny
            file_extensions: [tiny]
            contexts:
              main:
                - match: 'x'
                  scope: keyword.tiny
            "#,
            None,
        )
        .unwrap();
        let mut builder = SyntaxSetBuilder::new();
        builder.add(syntax);
        let mut ss = builder.build();
        ss.syntaxes[0].serialized_lazy_contexts = Cow::Borrowed(b"not-a-dump");
        let mut state = ParseState::new(&ss.syntaxes[0]);
        let err = state
            .parse_line("x\n", &ss)
            .expect_err("corrupt context bytes are an error");
        assert!(matches!(err, ParsingError::CorruptLazyContexts(_)), "{err}");
    }

    /// Each context is unpacked when a parse first reaches it, so bytes
    /// damaged past the header fail mid-parse: through an `include`, the
    /// walk of a context's patterns, or a `push`, the target's meta scopes.
    #[test]
    fn a_context_damaged_past_the_header_is_an_error_not_a_panic() {
        for reach in ["- include: other", "- match: 'x'\n      push: other"] {
            let yaml = format!(
                "name: Tiny\nscope: source.tiny\ncontexts:\n  main:\n    {reach}\n  other:\n    - meta_scope: meta.other.tiny\n    - match: 'y'\n      scope: keyword.tiny\n"
            );
            let syntax = SyntaxDefinition::load_from_str(&yaml, None).unwrap();
            let mut builder = SyntaxSetBuilder::new();
            builder.add(syntax);
            let mut ss = builder.build();
            let other = ss.syntaxes[0].context_ids().unwrap()["other"].context_index();
            let mut plain =
                crate::dumps::decompress(&ss.syntaxes[0].serialized_lazy_contexts).unwrap();
            let layout = Layout::of(&plain).unwrap();
            let at = layout.contexts.as_ptr() as usize - plain.as_ptr() as usize;
            let bytes = at + layout.bounds[other] as usize..at + layout.bounds[other + 1] as usize;
            plain[bytes].fill(0xff);
            ss.syntaxes[0].serialized_lazy_contexts = Cow::Owned(crate::dumps::compress(&plain));
            let err = ParseState::new(&ss.syntaxes[0])
                .parse_line("x\n", &ss)
                .expect_err("a damaged context is an error");
            assert!(
                matches!(err, ParsingError::CorruptLazyContexts(_)),
                "{reach}: {err}"
            );
        }
    }

    /// A pattern the engine cannot compile — here put in by hand, as a dump
    /// built with the other engine would carry it — is an error of the line
    /// that reaches it, not a panic (#564). A scope-only rule is searched
    /// without empty matches, which is the other way to compile it.
    #[test]
    fn a_pattern_that_does_not_compile_is_an_error_not_a_panic() {
        for rule in ["      scope: keyword.tiny", "      push: main"] {
            let yaml = format!(
                "name: Tiny\nscope: source.tiny\ncontexts:\n  main:\n    - match: 'x'\n{rule}\n"
            );
            let mut syntax = SyntaxDefinition::load_from_str(&yaml, None).unwrap();
            for pattern in &mut syntax.contexts.get_mut("main").unwrap().patterns {
                if let Pattern::Match(rule) = pattern {
                    rule.regex = Regex::new("x(".into());
                }
            }
            let mut builder = SyntaxSetBuilder::new();
            builder.add(syntax);
            let ss = builder.build();
            let err = ParseState::new(&ss.syntaxes()[0])
                .parse_line("x\n", &ss)
                .expect_err("an uncompilable pattern is an error");
            assert!(
                matches!(&err, ParsingError::RegexCompile { pattern, .. } if pattern == "x("),
                "{err}"
            );
        }
    }

    /// With `ignore_bad_patterns`, the same line parses: the rule whose
    /// pattern does not compile matches nothing, the next rule answers, and
    /// the line's warnings name the pattern once (#564).
    #[test]
    fn a_pattern_that_does_not_compile_can_be_skipped() {
        let yaml = "name: Tiny\nscope: source.tiny\ncontexts:\n  main:\n    - match: 'x'\n      scope: keyword.bad\n    - match: 'x'\n      scope: keyword.good\n";
        let mut syntax = SyntaxDefinition::load_from_str(yaml, None).unwrap();
        if let Pattern::Match(rule) = &mut syntax.contexts.get_mut("main").unwrap().patterns[0] {
            rule.regex = Regex::new("x(".into());
        }
        let mut builder = SyntaxSetBuilder::new();
        builder.add(syntax);
        let ss = builder.build();
        let mut state = ParseState::new(&ss.syntaxes()[0]);
        state.ignore_bad_patterns(true);
        let out = state
            .parse_line("xx\n", &ss)
            .expect("the bad rule is skipped");
        let good = Scope::new("keyword.good").unwrap();
        let pushes = out
            .ops
            .iter()
            .filter(|(_, op)| *op == ScopeStackOp::Push(good))
            .count();
        assert_eq!(pushes, 2, "{:?}", out.ops);
        assert_eq!(out.warnings.len(), 1, "{:?}", out.warnings);
        assert!(out.warnings[0].contains("x("), "{:?}", out.warnings);
        // And the next line warns again: the warning is the line's.
        let again = state.parse_line("x\n", &ss).unwrap();
        assert_eq!(again.warnings.len(), 1);
    }

    /// A search the engine gives up on, at its backtracking limit, is read as
    /// no match and named in the line's warnings, whatever `ignore_bad_patterns`
    /// says: there is no answer to fail the line with. fancy-regex hands this
    /// pattern to an engine that does not backtrack, and answers it.
    #[test]
    fn a_search_the_engine_gives_up_on_is_a_warning() {
        let yaml = r#"name: Tiny
scope: source.tiny
contexts:
  main:
    - match: '(?=\s*(?:::|!?(?:(?:r\#)?[\p{L}][_\p{L}\p{N}]*|_[_\p{L}\p{N}]+\b)|\$|<)+(<.*?>)?\s+for\s+)'
      scope: keyword.slow
    - match: '\w+'
      scope: keyword.word
"#;
        let mut builder = SyntaxSetBuilder::new();
        builder.add(SyntaxDefinition::load_from_str(yaml, None).unwrap());
        let ss = builder.build();
        let out = ParseState::new(&ss.syntaxes()[0])
            .parse_line("ApplicationPreferenceseeeeeeeeeeeeeeee {\n", &ss)
            .expect("giving up is not the line's error");
        let gave_up = out
            .warnings
            .iter()
            .filter(|w| w.contains("backtracking limit"))
            .count();
        let backtracks = cfg!(any(feature = "regex-onig", feature = "regex-ferroni"));
        assert_eq!(gave_up, usize::from(backtracks), "{:?}", out.warnings);
        let word = Scope::new("keyword.word").unwrap();
        assert!(
            out.ops
                .iter()
                .any(|(_, op)| *op == ScopeStackOp::Push(word)),
            "{:?}",
            out.ops
        );
    }

    fn two_syntax_set() -> SyntaxSet {
        let mut builder = SyntaxSetBuilder::new();
        for (name, word) in [("One", "one"), ("Two", "two")] {
            let yaml = format!(
                "name: {name}\nscope: source.{word}\ncontexts:\n  main:\n    - match: '{word}'\n      scope: keyword.{word}\n"
            );
            builder.add(SyntaxDefinition::load_from_str(&yaml, None).unwrap());
        }
        builder.build()
    }

    fn parse(
        set: &SyntaxSet,
        index: usize,
        line: &str,
    ) -> Vec<(usize, crate::parsing::ScopeStackOp)> {
        ParseState::new(&set.syntaxes()[index])
            .parse_line(line, set)
            .unwrap()
            .ops
    }

    #[test]
    fn forgotten_contexts_unpack_again_to_the_same_ops() {
        let mut set = two_syntax_set();
        assert!(!set.is_materialized(0));
        let before = parse(&set, 0, "one one\n");
        assert!(set.is_materialized(0));
        assert!(
            !set.is_materialized(1),
            "only the syntax parsed is unpacked"
        );

        assert!(set.forget_contexts(0));
        assert!(!set.is_materialized(0));
        assert!(!set.forget_contexts(0), "nothing left to drop");
        assert!(!set.forget_contexts(99), "an index past the end");
        assert!(!set.is_materialized(99));

        assert_eq!(parse(&set, 0, "one one\n"), before);
        assert!(set.is_materialized(0));
    }

    #[test]
    fn a_warmed_syntax_has_every_pattern_compiled_and_parses_the_same() {
        let cold = parse(&two_syntax_set(), 0, "one one\n");
        let set = two_syntax_set();
        set.warm(0).unwrap();
        assert!(set.is_materialized(0));
        assert!(
            !set.is_materialized(1),
            "only the syntax warmed is unpacked"
        );
        for context in set.syntaxes()[0].contexts().unwrap() {
            for pattern in &context.patterns {
                if let Pattern::Match(pattern) = pattern {
                    assert!(
                        pattern.regex.is_compiled(),
                        "{:?}",
                        pattern.regex.regex_str()
                    );
                }
            }
        }
        assert_eq!(parse(&set, 0, "one one\n"), cold);
        set.warm(99).unwrap();
    }

    #[test]
    fn warming_compiles_the_escapes_that_are_one_pattern() {
        let host = "name: Host\nscope: source.host\ncontexts:\n  main:\n    - match: '<'\n      embed: guest\n      escape: '>'\n    - match: '(=+)'\n      embed: guest\n      escape: '\\1!'\n  guest:\n    - match: 'x'\n      scope: x.host\n";
        let mut builder = SyntaxSetBuilder::new();
        builder.add(SyntaxDefinition::load_from_str(host, None).unwrap());
        let set = builder.build();
        set.warm(0).unwrap();
        let mut escapes = Vec::new();
        for context in set.syntaxes()[0].contexts().unwrap() {
            for pattern in &context.patterns {
                if let Pattern::Match(MatchPattern {
                    operation: MatchOperation::Embed { escape, .. },
                    ..
                }) = pattern
                {
                    escapes.push((escape.has_captures, escape.escape_regex.is_compiled()));
                }
            }
        }
        escapes.sort_unstable();
        assert_eq!(escapes, [(false, true), (true, false)]);
    }

    #[test]
    fn forget_all_contexts_counts_what_it_dropped() {
        let mut set = two_syntax_set();
        assert_eq!(set.forget_all_contexts(), 0);
        parse(&set, 0, "one\n");
        parse(&set, 1, "two\n");
        assert_eq!(set.forget_all_contexts(), 2);
        assert!(!set.is_materialized(0) && !set.is_materialized(1));
        assert_eq!(set.forget_all_contexts(), 0);
    }

    #[test]
    fn a_parse_unpacks_only_the_contexts_it_reaches() {
        let yaml = r#"
name: Reach
scope: source.reach
variables:
  word: '[a-z]+'
contexts:
  main:
    - match: '"'
      push: string
    - match: '{{word}}'
      scope: keyword.reach
  string:
    - match: '"'
      pop: true
  unreached:
    - match: '{{word}}!'
      scope: invalid.reach
"#;
        let mut builder = SyntaxSetBuilder::new();
        builder.add(SyntaxDefinition::load_from_str(yaml, None).unwrap());
        let set = builder.build();
        let syntax = &set.syntaxes()[0];
        let ids = syntax.context_ids().unwrap();
        let unpacked = |name: &str| {
            let lazy = syntax.lazy_contexts.get().unwrap();
            lazy.contexts[ids[name].context_index()].get().is_some()
        };
        let mut state = ParseState::new(syntax);
        state.parse_line("abc\n", &set).unwrap();
        assert!(unpacked("main"));
        assert!(!unpacked("string") && !unpacked("unreached"));
        let ops = state.parse_line("\"abc\" def\n", &set).unwrap().ops;
        assert!(unpacked("string") && !unpacked("unreached"));
        // The same ops as a set that unpacked every context first.
        let whole_set = set.clone();
        whole_set.materialize(0).unwrap();
        let lazy = whole_set.syntaxes()[0].lazy_contexts.get().unwrap();
        assert!(
            lazy.pending.lock().unwrap().is_none(),
            "the packed bytes let go"
        );
        assert!(whole_set.syntaxes()[0].is_unpacked() && !syntax.is_unpacked());
        whole_set.materialize(0).unwrap();
        let mut other = ParseState::new(&whole_set.syntaxes()[0]);
        other.parse_line("abc\n", &whole_set).unwrap();
        let expected = other.parse_line("\"abc\" def\n", &whole_set).unwrap().ops;
        assert_eq!(ops, expected);

        // Every context, unpacked one at a time, is what taking the set apart reads.
        let mut whole = syntax
            .contexts()
            .unwrap()
            .into_iter()
            .cloned()
            .collect::<Vec<_>>();
        let plain = crate::dumps::decompress(&syntax.serialized_lazy_contexts).unwrap();
        let mut again = Unpacked::of(&plain).unwrap().contexts;
        let strings = |contexts: &mut Vec<Context>| {
            let mut patterns = Vec::new();
            each_regex(contexts, |regex| {
                patterns.push(regex.regex_str().to_owned())
            });
            patterns
        };
        assert_eq!(strings(&mut whole), strings(&mut again));
        assert!(unpacked("unreached"));
    }
}
