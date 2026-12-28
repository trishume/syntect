//! Support for loading `.tmPreferences` metadata files, with information related to indentation
//! rules, comment markers, and other syntax-specific things.

use std::collections::BTreeMap;
#[cfg(feature = "yaml-load")]
use std::fs::File;
#[cfg(feature = "yaml-load")]
use std::io::BufReader;
use std::path::PathBuf;
use std::str::FromStr;

use serde::de::{Deserialize, Deserializer};
use serde::ser::{Serialize, Serializer};
use serde_derive::{Deserialize, Serialize};

use super::super::highlighting::settings::*;
use super::super::highlighting::ScopeSelectors;
#[cfg(feature = "yaml-load")]
use super::super::LoadingError;
use super::regex::Regex;
use super::scope::{MatchPower, Scope};

type Dict = serde_json::Map<String, Settings>;

/// A String representation of a [`ScopeSelectors`] instance.
///
/// [`ScopeSelectors`]: ../../highlighting/struct.ScopeSelectors.html
type SelectorString = String;

/// A collection of all loaded metadata
///
/// Of two sets whose selectors match a scope equally well, the first answers.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct Metadata {
    pub scoped_metadata: Vec<MetadataSet>,
}

/// Metadata for a particular [`ScopeSelector`]
///
/// [`ScopeSelector`]: ../../highlighting/struct.ScopeSelector.html
#[derive(Debug, Clone, PartialEq)]
pub struct MetadataSet {
    /// The raw string representation of this selector. We keep this around
    /// for serialization; it's easier than trying to rebuild it from the
    /// parsed `ScopeSelectors`.
    pub selector_string: SelectorString,
    /// The scope selector to which this metadata applies
    pub selector: ScopeSelectors,
    /// The actual metadata.
    pub items: MetadataItems,
}

/// Items loaded from `.tmPreferences` metadata files, for a particular scope.
/// For more information, see [Metadata Files](http://docs.sublimetext.info/en/latest/reference/metadata.html)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct MetadataItems {
    pub increase_indent_pattern: Option<Regex>,
    pub decrease_indent_pattern: Option<Regex>,
    pub bracket_indent_next_line_pattern: Option<Regex>,
    pub disable_indent_next_line_pattern: Option<Regex>,
    // The key in a `.tmPreferences` file is `unIndentedLinePattern`, with a
    // capital I — Sublime spells this one that way and no other. `camelCase`
    // over the field name gives `unindentedLinePattern`, so the key was dropped
    // in silence: the file still deserialises because `KEYS_WE_USE` has the
    // spelling right, and `ScopedMetadata::unindented_line` could never answer
    // `true`. Of the 145 scopes in the metadata dump built from `testdata`,
    // 0 carried this and 59 carry an increase-indent pattern.
    #[serde(rename = "unIndentedLinePattern")]
    pub unindented_line_pattern: Option<Regex>,
    pub indent_parens: Option<bool>,
    // Three keys `KEYS_WE_USE` drops before anything here can read them, and
    // so three fields that could not have existed: a key not in that list is
    // discarded while the entries are merged, whatever the struct says.
    // `indentParens` above is the odd one out — readable all along.
    //
    // They are the half of the indentation rules that is not a pattern. A
    // pattern says "a line that looks like this opens a block"; a flag says
    // "an unclosed bracket at the end of a line does", which no pattern can
    // express without counting. In `testdata/Packages` seven files carry
    // `indentSquareBrackets` and four `indentParens`; all four of the latter
    // and five of the former turn the behaviour *off* for a language whose own
    // patterns already say when a bracket matters, and the two that turn it on
    // (C++, JSON) are saying a bracket is all there is.
    //
    // `preserveIndent` and `indentOnPaste` are the same shape for text that
    // arrives in a block rather than being typed: whether a reindent may touch
    // the indentation it came with. Sublime's own `Default` package scopes
    // `preserveIndent: true` to `comment`, and of the twelve files that carry
    // it the three saying `true` are block comments and a heredoc saying that
    // too, while the other nine say `false` at the language's own scope.
    // Nothing in `testdata/Packages` carries `indentOnPaste` at all — the key
    // is Sublime's, and third-party packages use it.
    pub indent_square_brackets: Option<bool>,
    pub preserve_indent: Option<bool>,
    /// `simple` is the only value Sublime's own packages use.
    pub indent_on_paste: Option<String>,
    /// What opens and what closes a block that folds, whatever its indentation.
    pub fold_scopes: Option<Vec<FoldScope>>,
    #[serde(default)]
    pub shell_variables: BTreeMap<String, String>,
    /// For convenience; this is the first value in `shell_variables`
    /// with a key beginning: `TM_COMMENT_START` that doesn't have a
    /// corresponding `TM_COMMENT_END`.
    pub line_comment: Option<String>,
    /// The `TM_COMMENT_DISABLE_INDENT` beside `line_comment`'s marker: it goes
    /// at the margin rather than at the line's indentation.
    #[serde(default)]
    pub line_comment_disables_indent: bool,
    /// The first pair of `TM_COMMENT_START` and `TM_COMMENT_END` items in
    /// `shell_variables`, if they exist.
    pub block_comment: Option<(String, String)>,
}

/// One of the `foldScopes` of a `.tmPreferences`: a block from a token the first
/// selector matches to one the second does.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
#[non_exhaustive]
pub struct FoldScope {
    pub begin: String,
    pub end: String,
    /// Whether the line breaks before the end stay on screen.
    #[serde(default)]
    pub exclude_trailing_newlines: bool,
}

impl MetadataItems {
    /// These, and what `under` says where they say nothing.
    fn over(self, under: MetadataItems) -> MetadataItems {
        let mut shell_variables = under.shell_variables;
        shell_variables.extend(self.shell_variables);
        let mut items = MetadataItems {
            increase_indent_pattern: self
                .increase_indent_pattern
                .or(under.increase_indent_pattern),
            decrease_indent_pattern: self
                .decrease_indent_pattern
                .or(under.decrease_indent_pattern),
            bracket_indent_next_line_pattern: self
                .bracket_indent_next_line_pattern
                .or(under.bracket_indent_next_line_pattern),
            disable_indent_next_line_pattern: self
                .disable_indent_next_line_pattern
                .or(under.disable_indent_next_line_pattern),
            unindented_line_pattern: self
                .unindented_line_pattern
                .or(under.unindented_line_pattern),
            indent_parens: self.indent_parens.or(under.indent_parens),
            indent_square_brackets: self.indent_square_brackets.or(under.indent_square_brackets),
            preserve_indent: self.preserve_indent.or(under.preserve_indent),
            indent_on_paste: self.indent_on_paste.or(under.indent_on_paste),
            fold_scopes: self.fold_scopes.or(under.fold_scopes),
            shell_variables: BTreeMap::new(),
            line_comment: None,
            line_comment_disables_indent: false,
            block_comment: None,
        };
        items.read_comments(|key| shell_variables.get(key).map(|value| Some(value.as_str())));
        items.shell_variables = shell_variables;
        items
    }

    /// Fills in the comments the shell variables declare. `var` is as for `comments`.
    fn read_comments<'a>(&mut self, var: impl Fn(&str) -> Option<Option<&'a str>>) {
        let line = comments(&var).find(|comment| comment.end.is_none());
        self.line_comment_disables_indent = line.as_ref().is_some_and(|c| c.disable_indent);
        self.line_comment = line.map(|c| c.start.to_string());
        self.block_comment =
            comments(&var).find_map(|c| Some((c.start.to_string(), c.end?.to_string())));
    }
}

/// A type that can be deserialized from a `.tmPreferences` file.
/// Since multiple files can refer to the same scope, we merge them while loading.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct RawMetadataEntry {
    path: PathBuf,
    scope: SelectorString,
    settings: Dict,
}

/// Convenience type for loading heterogeneous metadata.
#[derive(Debug, Default, Clone)]
pub(crate) struct LoadMetadata {
    loaded: Vec<RawMetadataEntry>,
}

// all of these are optional, but we don't want to deserialize if
// we don't have at least _one_ of them present
const KEYS_WE_USE: &[&str] = &[
    "increaseIndentPattern",
    "decreaseIndentPattern",
    "bracketIndentNextLinePattern",
    "disableIndentNextLinePattern",
    "unIndentedLinePattern",
    "indentParens",
    "indentSquareBrackets",
    "preserveIndent",
    "indentOnPaste",
    "foldScopes",
    "shellVariables",
];

impl LoadMetadata {
    /// Adds the provided `RawMetadataEntry`
    ///
    /// When creating the final [`Metadata`] object, all [`RawMetadataEntry`] items are sorted by
    /// path, and items that share a scope selector are merged; last writer wins.
    ///
    /// [`Metadata`]: struct.Metadata.html
    /// [`RawMetadataEntry`]: struct.RawMetadataEntry.html
    #[cfg(feature = "yaml-load")]
    pub fn add_raw(&mut self, raw: RawMetadataEntry) {
        self.loaded.push(raw);
    }

    /// Generates a [`MetadataSet`] from a single file
    ///
    /// [`MetadataSet`]: struct.MetadataSet.html
    #[cfg(all(test, feature = "yaml-load"))]
    pub(crate) fn quick_load(path: &str) -> Result<MetadataSet, LoadingError> {
        let mut loaded = Self::default();
        let raw = RawMetadataEntry::load(path)?;
        loaded.add_raw(raw);
        let mut metadata = loaded.into_metadata(&mut Vec::new());
        Ok(metadata.scoped_metadata.pop().unwrap())
    }
}

impl LoadMetadata {
    /// The metadata of every file added, with what could not be read said in
    /// `warnings`.
    pub(crate) fn into_metadata(self, warnings: &mut Vec<String>) -> Metadata {
        let LoadMetadata { mut loaded } = self;
        // Most `.tmPreferences` are symbol lists, which are not read.
        loaded.retain(|raw| {
            KEYS_WE_USE
                .iter()
                .any(|key| raw.settings.contains_key(*key))
        });
        loaded.sort_unstable_by(|a, b| a.path.cmp(&b.path));

        let mut scoped_metadata: BTreeMap<SelectorString, Dict> = BTreeMap::new();

        for RawMetadataEntry {
            scope,
            settings,
            path,
        } in loaded
        {
            let scoped_settings = scoped_metadata.entry(scope.clone()).or_insert_with(|| {
                let mut d = Dict::new();
                d.insert(
                    "source_file_path".to_string(),
                    path.to_string_lossy().into(),
                );
                d
            });

            for (key, value) in settings {
                if !KEYS_WE_USE.contains(&key.as_str()) {
                    continue;
                }

                if key.as_str() == "shellVariables" {
                    append_vars(scoped_settings, value, &scope, warnings);
                } else {
                    scoped_settings.insert(key, value);
                }
            }
        }

        let scoped_metadata = scoped_metadata
            .into_iter()
            .filter_map(|r| MetadataSet::from_raw(r).map_err(|e| warnings.push(e)).ok())
            .collect();
        Metadata { scoped_metadata }
    }
}

fn append_vars(obj: &mut Dict, vars: Settings, scope: &str, warnings: &mut Vec<String>) {
    #[derive(Deserialize)]
    struct KeyPair {
        name: String,
        value: Settings,
    }
    #[derive(Deserialize)]
    struct ShellVars(Vec<KeyPair>);

    let shell_vars = obj
        .entry(String::from("shellVariables"))
        .or_insert_with(|| Dict::new().into())
        .as_object_mut()
        .unwrap();
    match serde_json::from_value::<ShellVars>(vars) {
        Ok(vars) => {
            for KeyPair { name, value } in vars.0 {
                shell_vars.insert(name, value);
            }
        }
        Err(e) => warnings.push(format!("malformed shell variables for scope {scope}, {e}")),
    }
}

impl Metadata {
    /// For a given stack of scopes, returns a [`ScopedMetadata`] object which provides convenient
    /// access to metadata items which match the stack.
    ///
    /// [`ScopedMetadata`]: struct.ScopedMetadata.html
    pub fn metadata_for_scope(&self, scope: &[Scope]) -> ScopedMetadata<'_> {
        let mut metadata_matches = self
            .scoped_metadata
            .iter()
            .filter_map(|meta_set| {
                meta_set
                    .selector
                    .does_match(scope)
                    .map(|score| (score, meta_set))
            })
            .collect::<Vec<_>>();

        metadata_matches.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        ScopedMetadata {
            items: metadata_matches,
        }
    }

    /// These with `raw` over them, setting by setting where both speak of one
    /// scope, as files loaded together merge, and set by set where both match one
    /// equally: what `raw` holds goes first.
    pub(crate) fn merged_with_raw(self, raw: LoadMetadata, warnings: &mut Vec<String>) -> Metadata {
        let mut under = self.scoped_metadata;
        let mut scoped_metadata = raw.into_metadata(warnings).scoped_metadata;
        for item in &mut scoped_metadata {
            let is_same = |held: &MetadataSet| held.selector_string == item.selector_string;
            if let Some(at) = under.iter().position(is_same) {
                item.items = item.items.clone().over(under.remove(at).items);
            }
        }
        scoped_metadata.append(&mut under);
        Metadata { scoped_metadata }
    }
}

/// One comment the shell variables declare.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Comment<'a> {
    pub start: &'a str,
    /// `None` for a line comment.
    pub end: Option<&'a str>,
    /// `TM_COMMENT_DISABLE_INDENT`: the marker goes at the margin, not at the
    /// line's indentation.
    pub disable_indent: bool,
}

/// The comments shell variables declare, in the order Sublime Text's
/// `Default/comment.py` reads them: the suffixes `""` and `_1` to `_9`, each a
/// non-empty `TM_COMMENT_START`, a block comment when a non-empty
/// `TM_COMMENT_END` is beside it and a line comment otherwise. `var` answers
/// `Some(None)` for a variable that is there but not a string, which is
/// neither.
fn comments<'a>(
    var: impl Fn(&str) -> Option<Option<&'a str>>,
) -> impl Iterator<Item = Comment<'a>> {
    (0..10).filter_map(move |n| {
        let suffix = match n {
            0 => String::new(),
            n => format!("_{n}"),
        };
        let start = var(&format!("TM_COMMENT_START{suffix}"))??;
        if start.is_empty() {
            return None;
        }
        let end = match var(&format!("TM_COMMENT_END{suffix}")) {
            None | Some(Some("")) => None,
            Some(Some(end)) => Some(end),
            Some(None) => return None,
        };
        let disable_indent =
            var(&format!("TM_COMMENT_DISABLE_INDENT{suffix}")) == Some(Some("yes"));
        Some(Comment {
            start,
            end,
            disable_indent,
        })
    })
}

impl MetadataSet {
    /// # Errors
    ///
    /// A message naming the file, when its settings hold none of the keys syntect reads.
    pub fn from_raw(tuple: (SelectorString, Dict)) -> Result<MetadataSet, String> {
        let (selector_string, mut settings) = tuple;
        // we just use this for more useful debug messages
        let path = settings
            .remove("source_file_path")
            .map(|v| v.to_string())
            .unwrap_or_else(|| String::from("(path missing)"));

        if !KEYS_WE_USE.iter().any(|key| settings.contains_key(*key)) {
            return Err(format!("skipping {}", path));
        }

        // Read before the values that are not strings go, which say that a
        // comment is neither kind.
        let declared = settings.get("shellVariables").cloned();
        // `shell_variables` is a string map. A number or bool is not a
        // marker; drop it here so that one value does not reject the set.
        if let Some(vars) = settings
            .get_mut("shellVariables")
            .and_then(|value| value.as_object_mut())
        {
            // Nor is a start whose end is not one, which would read as a line comment.
            let is_unended = |key: &str| {
                let suffix = key.strip_prefix("TM_COMMENT_START");
                let end = suffix.and_then(|n| declared.as_ref()?.get(format!("TM_COMMENT_END{n}")));
                end.is_some_and(|end| end.as_str().is_none())
            };
            vars.retain(|key, value| value.as_str().is_some() && !is_unended(key));
        }

        // Nor does one pair that is not two selectors.
        if let Some(scopes) = settings
            .get_mut("foldScopes")
            .and_then(|value| value.as_array_mut())
        {
            scopes.retain(|scope| FoldScope::deserialize(scope).is_ok());
        }

        let mut items: MetadataItems =
            serde_json::from_value(settings.into()).map_err(|e| format!("{}: {:?}", path, e))?;
        items.read_comments(|key| Some(declared.as_ref()?.get(key)?.as_str()));
        for pattern in [
            items.increase_indent_pattern.as_ref(),
            items.decrease_indent_pattern.as_ref(),
            items.bracket_indent_next_line_pattern.as_ref(),
            items.disable_indent_next_line_pattern.as_ref(),
            items.unindented_line_pattern.as_ref(),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(err) = Regex::try_compile(pattern.regex_str()) {
                return Err(format!(
                    "{}: regex {:?} does not compile: {}",
                    path,
                    pattern.regex_str(),
                    err
                ));
            }
        }

        let selector =
            ScopeSelectors::from_str(&selector_string).map_err(|e| format!("{}, {:?}", path, e))?;
        Ok(MetadataSet {
            selector_string,
            selector,
            items,
        })
    }
}

/// A collection of [`MetadataSet`]s which match a given scope selector, sorted by the strength of
/// the match
///
/// # Examples
///
/// ```
/// # #[macro_use] extern crate serde_json;
/// # use syntect::parsing::*;
/// # use syntect::highlighting::ScopeSelectors;
/// # use std::str::FromStr;
/// #
/// // given the following two scoped metadata collections:
///
/// let one_selector = "source.my_lang";
/// let one_items = json!({
///     "increaseIndentPattern": "one increase",
///     "decreaseIndentPattern": "one decrease",
/// });
/// # let one_items = one_items.as_object().cloned().unwrap();
///
/// let two_selector = "other.thing";
/// let two_items = json!({
///     "increaseIndentPattern": "two increase",
/// });
/// # let two_items = two_items.as_object().cloned().unwrap();
/// #
/// # let one = MetadataSet::from_raw((one_selector.into(), one_items)).unwrap();
/// # let two = MetadataSet::from_raw((two_selector.into(), two_items)).unwrap();
/// #
/// # let scoped_metadata = vec![one, two];
/// # let metadata = Metadata { scoped_metadata };
///
/// // both of which match this scope stack:
///
/// let query_scope = ScopeStack::from_str("source.my_lang other.thing").unwrap();
/// let scoped = metadata.metadata_for_scope(query_scope.as_slice());
///
/// // the better match is used when it has a field,
/// assert!(scoped.increase_indent("two increase"));
///
/// // and the other match is used when it does not.
/// assert!(scoped.decrease_indent("one decrease"));
/// ```
///
/// [`MetadataSet`]: struct.MetadataSet.html
#[derive(Debug, Clone)]
pub struct ScopedMetadata<'a> {
    pub items: Vec<(MatchPower, &'a MetadataSet)>,
}

impl<'a> ScopedMetadata<'a> {
    pub fn unindented_line(&self, line: &str) -> bool {
        self.best_match(|ind| {
            ind.unindented_line_pattern
                .as_ref()
                .map(|p| p.is_match(line))
        })
        .unwrap_or(false)
    }

    pub fn decrease_indent(&self, line: &str) -> bool {
        self.best_match(|ind| {
            ind.decrease_indent_pattern
                .as_ref()
                .map(|p| p.is_match(line))
        })
        .unwrap_or(false)
    }

    pub fn increase_indent(&self, line: &str) -> bool {
        self.best_match(|ind| {
            ind.increase_indent_pattern
                .as_ref()
                .map(|p| p.is_match(line))
        })
        .unwrap_or(false)
    }

    pub fn bracket_increase(&self, line: &str) -> bool {
        self.best_match(|ind| {
            ind.bracket_indent_next_line_pattern
                .as_ref()
                .map(|p| p.is_match(line))
        })
        .unwrap_or(false)
    }

    /// Whether an unclosed `(` at the end of a line indents the next one.
    ///
    /// `None` when the language does not say, which is not the same as
    /// `false`: Sublime's `Default` package sets it `true` for bare `source`,
    /// so what a definition that never mentions the key gets is decided by a
    /// `.tmPreferences` and not by a default written into a library.
    pub fn indent_parens(&self) -> Option<bool> {
        self.best_match(|ind| ind.indent_parens)
    }

    /// The same question for `[`, which that fallback does *not* turn on.
    pub fn indent_square_brackets(&self) -> Option<bool> {
        self.best_match(|ind| ind.indent_square_brackets)
    }

    /// Whether a reindent leaves the indentation this text arrived with alone.
    pub fn preserve_indent(&self) -> Option<bool> {
        self.best_match(|ind| ind.preserve_indent)
    }

    /// What a paste into this scope does about indentation, if it says.
    pub fn indent_on_paste(&self) -> Option<&str> {
        let idx = self
            .items
            .iter()
            .position(|m| m.1.items.indent_on_paste.is_some())?;
        self.items[idx].1.items.indent_on_paste.as_deref()
    }

    pub fn disable_indent_next_line(&self, line: &str) -> bool {
        self.best_match(|ind| {
            ind.disable_indent_next_line_pattern
                .as_ref()
                .map(|p| p.is_match(line))
        })
        .unwrap_or(false)
    }

    pub fn line_comment(&self) -> Option<&str> {
        let idx = self
            .items
            .iter()
            .position(|m| m.1.items.line_comment.is_some())?;
        self.items[idx].1.items.line_comment.as_deref()
    }

    /// Whether the line comment [`line_comment`](Self::line_comment) gives goes
    /// at the margin rather than at the line's indentation: the
    /// `TM_COMMENT_DISABLE_INDENT` beside that marker, not beside another.
    pub fn line_comment_disables_indent(&self) -> bool {
        self.items
            .iter()
            .find(|m| m.1.items.line_comment.is_some())
            .is_some_and(|m| m.1.items.line_comment_disables_indent)
    }

    /// Every comment declared for this scope, in the order Sublime Text tries
    /// them. Each shell variable is the best match's that has it, as in Sublime
    /// Text: a scope that declares one comment keeps the others of its language.
    pub fn comments(&self) -> impl Iterator<Item = Comment<'_>> {
        comments(|key| {
            let mut sets = self.items.iter().map(|(_, set)| &set.items.shell_variables);
            sets.find_map(|vars| vars.get(key))
                .map(|value| Some(value.as_str()))
        })
    }

    pub fn block_comment(&self) -> Option<(&str, &str)> {
        let idx = self
            .items
            .iter()
            .position(|m| m.1.items.block_comment.is_some())?;
        self.items[idx]
            .1
            .items
            .block_comment
            .as_ref()
            .map(|(a, b)| (a.as_str(), b.as_str()))
    }

    fn best_match<T, F>(&self, f: F) -> Option<T>
    where
        F: FnMut(&MetadataItems) -> Option<T>,
    {
        self.items
            .iter()
            .map(|(_, meta_set)| &meta_set.items)
            .flat_map(f)
            .next()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

impl RawMetadataEntry {
    #[cfg(feature = "yaml-load")]
    pub fn load<P: Into<PathBuf>>(path: P) -> Result<Self, LoadingError> {
        let path: PathBuf = path.into();
        let file = File::open(&path)?;
        let file = BufReader::new(file);
        let mut contents = read_plist(file)?;
        // we stash the path because we use it to determine parse order
        // when generating the final metadata object; to_string_lossy
        // is adequate for this purpose.
        contents
            .as_object_mut()
            .and_then(|obj| obj.insert("path".into(), path.to_string_lossy().into()));
        serde_json::from_value(contents).map_err(|e| LoadingError::ParseMetadata(Box::new(e)))
    }
}

#[derive(Serialize, Deserialize)]
struct MetaSetSerializable {
    selector_string: String,
    items: Option<MetadataItems>,
}

impl Serialize for MetadataSet {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let MetadataSet {
            selector_string,
            items,
            ..
        } = self.clone();
        let inner = MetaSetSerializable {
            selector_string,
            items: Some(items),
        };
        inner.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for MetadataSet {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        use serde::de::Error;
        let inner = MetaSetSerializable::deserialize(deserializer)?;
        let MetaSetSerializable {
            selector_string,
            items,
        } = inner;
        let selector = ScopeSelectors::from_str(&selector_string)
            .map_err(|e| Error::custom(format!("{:?}", e)))?;
        let items = items.ok_or_else(|| Error::custom("no metadata items".to_string()))?;
        Ok(MetadataSet {
            selector_string,
            selector,
            items,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "yaml-load")]
    use crate::parsing::SyntaxSet;
    #[cfg(feature = "yaml-load")]
    use std::path::Path;

    #[test]
    #[cfg(feature = "yaml-load")]
    fn load_raw() {
        let comments_file: &str = "testdata/Packages/Go/Comments.tmPreferences";
        assert!(Path::new(comments_file).exists());

        let r = RawMetadataEntry::load(comments_file);
        assert!(r.is_ok());

        let indent_file: &str = "testdata/Packages/Go/Indentation Rules.tmPreferences";
        assert!(Path::new(indent_file).exists());

        let r = RawMetadataEntry::load(indent_file).unwrap();
        assert_eq!(r.scope, "source.go");

        let indent_file: &str = "testdata/Packages/Rust/Indentation Rules.tmPreferences";
        assert!(Path::new(indent_file).exists());

        let r = RawMetadataEntry::load(indent_file).unwrap();
        assert_eq!(r.scope, "source.rust");
    }

    #[test]
    #[cfg(feature = "yaml-load")]
    fn load_groups() {
        let mut loaded = LoadMetadata::default();
        let indent_file: &str = "testdata/Packages/Rust/Indentation Rules.tmPreferences";
        let raw = RawMetadataEntry::load(indent_file).expect("failed to load indent metadata");
        loaded.add_raw(raw);
        let comment_file: &str = "testdata/Packages/Rust/Comments.tmPreferences";
        let raw = RawMetadataEntry::load(comment_file).expect("failed to load comment metadata");
        loaded.add_raw(raw);

        let metadata = loaded.into_metadata(&mut Vec::new());
        assert_eq!(metadata.scoped_metadata.len(), 1);

        let rust_meta = metadata.scoped_metadata.first().unwrap();
        assert!(rust_meta.selector_string == "source.rust");
        assert!(rust_meta.items.increase_indent_pattern.is_some());
        assert!(rust_meta.items.line_comment.is_some());
    }

    /// `unIndentedLinePattern` is spelled with a capital I in every
    /// `.tmPreferences` file that has one, which `rename_all = "camelCase"`
    /// cannot produce.
    ///
    /// The failure is silent in both directions: the file loads, because
    /// `KEYS_WE_USE` names the key correctly, and every other item in it is
    /// read — only this one is dropped, and `unindented_line` then answers
    /// `false` for every line of every language.
    #[test]
    #[cfg(feature = "yaml-load")]
    fn unindented_line_pattern_is_spelled_the_way_the_files_spell_it() {
        let path = "testdata/Packages/C++/Indentation Rules.tmPreferences";
        let metadata = LoadMetadata::quick_load(path).unwrap();
        assert!(
            metadata.items.unindented_line_pattern.is_some(),
            "the `unIndentedLinePattern` in {} was dropped",
            path
        );
        // The rest of the file reads either way, which is why nothing noticed.
        assert!(metadata.items.increase_indent_pattern.is_some());
    }

    /// The three indentation keys `KEYS_WE_USE` did not list.
    ///
    /// Dropped where the entries are merged, so a field for one of them would
    /// have read `None` for every file that has it and nothing would have
    /// looked wrong. They are flags rather than patterns because what they say
    /// — an unclosed bracket at the end of a line indents the next one, a
    /// pasted block keeps the indentation it came with — cannot be written as
    /// one.
    #[test]
    #[cfg(feature = "yaml-load")]
    fn the_indentation_flags_are_read() {
        let go = LoadMetadata::quick_load("testdata/Packages/Go/Indentation Rules.tmPreferences")
            .unwrap();
        assert_eq!(go.items.indent_parens, Some(false));
        assert_eq!(go.items.indent_square_brackets, Some(false));
        assert_eq!(go.items.preserve_indent, Some(false));
        // A file that turns one of them on, so `Some(false)` above cannot be a
        // deserializer that answers `false` for everything.
        let json =
            LoadMetadata::quick_load("testdata/Packages/JSON/Indentation Rules.tmPreferences")
                .unwrap();
        assert_eq!(json.items.indent_square_brackets, Some(true));
        // And one that mentions none of them: not said is not `false`.
        let rust =
            LoadMetadata::quick_load("testdata/Packages/Rust/Indentation Rules.tmPreferences")
                .unwrap();
        assert_eq!(rust.items.indent_parens, None);
        assert_eq!(rust.items.indent_square_brackets, None);
        assert_eq!(rust.items.preserve_indent, None);
        assert_eq!(rust.items.indent_on_paste, None);
    }

    #[test]
    #[cfg(feature = "yaml-load")]
    fn parse_yaml_meta() {
        let path = "testdata/Packages/YAML/Indentation Rules.tmPreferences";
        let metaset = LoadMetadata::quick_load(path).unwrap();
        assert!(metaset.items.increase_indent_pattern.is_some());
        assert!(metaset.items.decrease_indent_pattern.is_some());
        assert!(metaset.items.bracket_indent_next_line_pattern.is_none());
    }

    #[test]
    #[cfg(feature = "yaml-load")]
    fn load_shell_vars() {
        let path = "testdata/Packages/AppleScript/Comments.tmPreferences";
        let metadata = LoadMetadata::quick_load(path).unwrap();
        assert!(metadata
            .items
            .shell_variables
            .contains_key("TM_COMMENT_START"));
        assert!(!metadata
            .items
            .shell_variables
            .contains_key("TM_COMMENT_END"));
        assert!(metadata
            .items
            .shell_variables
            .contains_key("TM_COMMENT_START_2"));
        assert!(metadata
            .items
            .shell_variables
            .contains_key("TM_COMMENT_START_3"));
        assert!(metadata
            .items
            .shell_variables
            .contains_key("TM_COMMENT_END_3"));
        assert!(metadata
            .items
            .shell_variables
            .contains_key("TM_COMMENT_DISABLE_INDENT_3"));
        assert!(metadata.items.line_comment.is_some());
        assert!(metadata.items.block_comment.is_some());
        assert!(metadata.items.increase_indent_pattern.is_none());
    }

    #[test]
    #[cfg(feature = "yaml-load")]
    fn indent_rust() {
        let ps = SyntaxSet::load_from_folder("testdata/Packages/Rust").unwrap();

        let rust_scopes = [Scope::new("source.rust").unwrap()];
        let indent_ctx = ps.metadata.metadata_for_scope(&rust_scopes);

        assert_eq!(indent_ctx.items.len(), 1, "failed to load rust metadata");
        assert!(indent_ctx.increase_indent("struct This {"));
        assert!(!indent_ctx.increase_indent("struct This }"));
        assert!(indent_ctx.decrease_indent("     }"));
        assert!(!indent_ctx.decrease_indent("struct This {"));
        assert!(!indent_ctx.decrease_indent("struct This {}"));
        assert!(!indent_ctx.increase_indent("struct This {}"));
    }

    /// Indent patterns are stored as text and compiled on first use.
    /// A pattern the engine rejects has to fail this load. A bad set is
    /// already dropped here, so `increase_indent` is never handed it.
    #[test]
    fn metadata_load_rejects_invalid_indent_pattern() {
        let items = serde_json::json!({
            "increaseIndentPattern": "(",
        });
        let items = items.as_object().cloned().unwrap();
        let err = MetadataSet::from_raw(("source.example".into(), items))
            .expect_err("an unclosed group is not a pattern");
        assert!(err.contains('('), "error should name the pattern: {}", err);
    }

    /// Comment markers are strings. A number is not one, and it must not
    /// stop a later string marker from loading.
    #[test]
    fn fold_scopes_are_read_and_a_malformed_one_is_left_out() {
        let settings = serde_json::json!({
            "indentParens": true,
            "foldScopes": [
                { "begin": "a.begin", "end": "a.end", "excludeTrailingNewlines": true },
                { "begin": "b.begin" },
                { "begin": "c.begin", "end": "c.end" },
            ],
        });
        let set =
            MetadataSet::from_raw(("source.x".into(), settings.as_object().cloned().unwrap()))
                .unwrap();
        let scopes = set.items.fold_scopes.unwrap();
        let read: Vec<_> = scopes
            .iter()
            .map(|s| {
                (
                    s.begin.as_str(),
                    s.end.as_str(),
                    s.exclude_trailing_newlines,
                )
            })
            .collect();
        assert_eq!(
            read,
            [("a.begin", "a.end", true), ("c.begin", "c.end", false)]
        );
        assert_eq!(set.items.indent_parens, Some(true));
    }

    #[test]
    fn metadata_load_skips_non_string_comment_marker() {
        let items = serde_json::json!({
            "shellVariables": {
                "TM_COMMENT_START": 1,
                "TM_COMMENT_START_2": "#",
            },
        });
        let items = items.as_object().cloned().unwrap();
        let set = MetadataSet::from_raw(("source.example".into(), items))
            .expect("a non-string marker is skipped");
        assert_eq!(set.items.line_comment.as_deref(), Some("#"));
        assert!(!set.items.shell_variables.contains_key("TM_COMMENT_START"));
    }

    /// A block pair is both ends. One non-string end is not a pair, and
    /// it is not a line marker either, because the end key is present.
    #[test]
    fn metadata_load_skips_non_string_block_comment_marker() {
        let items = serde_json::json!({
            "shellVariables": {
                "TM_COMMENT_START": "/*",
                "TM_COMMENT_END": true,
            },
        });
        let items = items.as_object().cloned().unwrap();
        let set = MetadataSet::from_raw(("source.example".into(), items))
            .expect("a non-string block marker is skipped");
        assert!(set.items.block_comment.is_none());
        assert!(set.items.line_comment.is_none());
    }

    /// As Sublime Text's `comment.py` reads them: an empty start is no
    /// comment, an empty end makes a line comment, any suffix up to `_9`
    /// counts, and the margin flag is the one beside the marker given.
    #[test]
    fn comment_markers_are_read_as_sublime_reads_them() {
        let set = |vars: serde_json::Value| {
            let items = serde_json::json!({ "shellVariables": vars });
            MetadataSet::from_raw(("source.example".into(), items.as_object().cloned().unwrap()))
                .unwrap()
        };
        let read = set(serde_json::json!({
            "TM_COMMENT_START": "",
            "TM_COMMENT_START_1": "/*",
            "TM_COMMENT_END_1": "*/",
            "TM_COMMENT_START_4": "# ",
            "TM_COMMENT_END_4": "",
            "TM_COMMENT_DISABLE_INDENT_4": "yes",
        }));
        assert_eq!(read.items.line_comment.as_deref(), Some("# "));
        assert_eq!(read.items.block_comment, Some(("/*".into(), "*/".into())));
        let all = |set: &MetadataSet| {
            let metadata = Metadata {
                scoped_metadata: vec![set.clone()],
            };
            let scoped = metadata.metadata_for_scope(&[Scope::new("source.example").unwrap()]);
            let comments = scoped
                .comments()
                .map(|c| format!("{}…{}", c.start, c.end.unwrap_or("")));
            comments.collect::<Vec<_>>()
        };
        assert_eq!(all(&read), ["/*…*/", "# …"]);
        let metadata = Metadata {
            scoped_metadata: vec![read],
        };
        let scope = Scope::new("source.example").unwrap();
        assert!(metadata
            .metadata_for_scope(&[scope])
            .line_comment_disables_indent());

        let read = set(serde_json::json!({
            "TM_COMMENT_START": "// ",
            "TM_COMMENT_START_2": "/*",
            "TM_COMMENT_END_2": "*/",
            "TM_COMMENT_DISABLE_INDENT_2": "yes",
        }));
        let metadata = Metadata {
            scoped_metadata: vec![read],
        };
        assert!(
            !metadata
                .metadata_for_scope(&[scope])
                .line_comment_disables_indent(),
            "the flag beside the block comment is not the line comment's"
        );

        // A start whose end is not a string is neither comment, and its flag
        // is not the one beside the marker given.
        let read = set(serde_json::json!({
            "TM_COMMENT_START": "#",
            "TM_COMMENT_END": true,
            "TM_COMMENT_DISABLE_INDENT": "yes",
            "TM_COMMENT_START_2": "# ",
        }));
        assert_eq!(read.items.line_comment.as_deref(), Some("# "));
        assert_eq!(all(&read), ["# …"]);
        let metadata = Metadata {
            scoped_metadata: vec![read],
        };
        assert!(!metadata
            .metadata_for_scope(&[scope])
            .line_comment_disables_indent());
    }

    /// Sublime's definitions write a marker holding a `<` as a CDATA section.
    #[test]
    #[cfg(all(feature = "default-syntaxes", feature = "metadata"))]
    fn the_default_metadata_reads_cdata_markers() {
        let set = crate::parsing::SyntaxSet::load_defaults_newlines();
        let html = [Scope::new("text.html.basic").unwrap()];
        let metadata = set.metadata().metadata_for_scope(&html);
        assert_eq!(metadata.block_comment(), Some(("<!-- ", " -->")));
    }

    #[test]
    fn metadata_load_keeps_a_string_comment_marker() {
        let items = serde_json::json!({
            "shellVariables": { "TM_COMMENT_START": "//" },
        });
        let items = items.as_object().cloned().unwrap();
        let set = MetadataSet::from_raw(("source.example".into(), items)).unwrap();
        assert_eq!(set.items.line_comment.as_deref(), Some("//"));
    }

    /// A file added to a built set speaks over what it had, not instead of it.
    /// Asked of Sublime Text's `meta_info` with these three.
    #[test]
    fn the_comments_of_a_scope_are_merged_variable_by_variable() {
        let set = |scope: &str, vars: serde_json::Value| {
            let items = serde_json::json!({ "shellVariables": vars });
            MetadataSet::from_raw((scope.into(), items.as_object().cloned().unwrap())).unwrap()
        };
        let language = serde_json::json!({ "TM_COMMENT_START": "// ", "TM_COMMENT_START_2": "/*", "TM_COMMENT_END_2": "*/" });
        let metadata = Metadata {
            scoped_metadata: vec![
                set("source.pp", language),
                set(
                    "source.pp meta.inner",
                    serde_json::json!({ "TM_COMMENT_START": "# " }),
                ),
                set(
                    "source.pp meta.wrap",
                    serde_json::json!({ "TM_COMMENT_START": "{/*", "TM_COMMENT_END": "*/}" }),
                ),
            ],
        };
        for (inside, expected) in [
            ("meta.other", vec![("// ", None), ("/*", Some("*/"))]),
            ("meta.inner", vec![("# ", None), ("/*", Some("*/"))]),
            ("meta.wrap", vec![("{/*", Some("*/}")), ("/*", Some("*/"))]),
        ] {
            let scope = ["source.pp", inside].map(|name| Scope::new(name).unwrap());
            let scoped = metadata.metadata_for_scope(&scope);
            let read: Vec<_> = scoped.comments().map(|c| (c.start, c.end)).collect();
            assert_eq!(read, expected, "{inside}");
        }
    }

    /// Whatever the alphabet says of the selectors: what is loaded over a set is
    /// there to change what it answers.
    #[test]
    fn metadata_merged_into_a_set_answers_where_both_match_equally() {
        let raw = |scope: &str, start: &str| {
            RawMetadataEntry {
            path: PathBuf::from("a.tmPreferences"),
            scope: scope.to_string(),
            settings: serde_json::json!({ "shellVariables": [{ "name": "TM_COMMENT_START", "value": start }] })
                .as_object()
                .cloned()
                .unwrap(),
        }
        };
        let mut warnings = Vec::new();
        for held in ["source.a, source.x", "source.x, source.z", "source.x"] {
            let of = |loaded| LoadMetadata { loaded };
            let merged = of(vec![raw(held, "held")])
                .into_metadata(&mut warnings)
                .merged_with_raw(
                    of(vec![raw("source.x", "added"), raw("source", "vaguer")]),
                    &mut warnings,
                );
            let scope = [Scope::new("source.x").unwrap()];
            assert_eq!(
                merged.metadata_for_scope(&scope).line_comment(),
                Some("added"),
                "{held}"
            );
        }
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn metadata_merged_into_a_set_keeps_what_it_does_not_say() {
        let raw = |settings: serde_json::Value| {
            let settings = settings.as_object().cloned().unwrap();
            let (path, scope) = (PathBuf::from("a.tmPreferences"), "source.x".to_string());
            let loaded = vec![RawMetadataEntry {
                path,
                scope,
                settings,
            }];
            LoadMetadata { loaded }
        };
        let mut warnings = Vec::new();
        let built = raw(serde_json::json!({
            "increaseIndentPattern": "one",
            "shellVariables": [{ "name": "TM_COMMENT_START", "value": "# " }],
        }));
        let added = raw(serde_json::json!({
            "decreaseIndentPattern": "two",
            "shellVariables": [
                { "name": "TM_COMMENT_START_2", "value": "/*" },
                { "name": "TM_COMMENT_END_2", "value": "*/" },
            ],
        }));
        let merged = built
            .into_metadata(&mut warnings)
            .merged_with_raw(added, &mut warnings);
        let items = &merged.scoped_metadata[0].items;
        assert!(items.increase_indent_pattern.is_some() && items.decrease_indent_pattern.is_some());
        assert_eq!(items.line_comment.as_deref(), Some("# "));
        assert_eq!(items.block_comment, Some(("/*".into(), "*/".into())));
        // One with nothing to read, as a symbol list is, is no news.
        raw(serde_json::json!({ "showInSymbolList": 1 })).into_metadata(&mut warnings);
        assert_eq!(warnings, Vec::<String>::new());
    }
}
