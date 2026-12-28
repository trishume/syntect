use super::regex::Regex;
use super::rewrite::{self, VariableCycle};
use super::scope::*;
use super::syntax_definition::*;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use yaml_rust2::yaml::Hash;
use yaml_rust2::{Yaml, YamlLoader};

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ParseSyntaxError {
    /// Invalid YAML file syntax, or at least something yaml_rust2 can't handle
    #[error("Invalid YAML file syntax: {0}")]
    InvalidYaml(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// The file must contain at least one YAML document
    #[error("The file must contain at least one YAML document")]
    EmptyFile,
    /// Some keys are required for something to be a valid `.sublime-syntax`
    #[error("Missing mandatory key in YAML file: {0}")]
    MissingMandatoryKey(&'static str),
    /// Invalid regex
    #[error("Error while compiling regex '{0}': {1}")]
    RegexCompileError(String, #[source] Box<dyn Error + Send + Sync + 'static>),
    /// A scope that syntect's scope implementation can't handle
    #[error("Invalid scope: {0}")]
    InvalidScope(ParseScopeError),
    /// A reference to another file that is invalid
    #[error("Invalid file reference")]
    BadFileRef,
    /// Syntaxes must have a context named "main"
    #[error("Context 'main' is missing")]
    MainMissing,
    /// Some part of the YAML file is the wrong type (e.g a string but should be a list)
    /// Sorry this doesn't give you any way to narrow down where this is.
    /// Maybe use Sublime Text to figure it out.
    #[error("Type mismatch")]
    TypeMismatch,
    /// A `{{variable}}` expands back to itself, directly or through other variables
    #[error("Variable '{0}' expands to itself")]
    VariableCycle(String),
}

/// What a `clear_scopes:` clears. Sublime Text, asked with a definition for
/// each, cuts a number to its whole part and refuses one that comes to 0 or
/// below, `false` and a string: here those clear nothing.
fn clear_amount(value: &Yaml) -> Option<ClearAmount> {
    let count = |whole: Option<i64>| {
        whole
            .filter(|n| *n > 0)
            .and_then(|n| usize::try_from(n).ok())
            .map(ClearAmount::TopN)
    };
    match value {
        Yaml::Boolean(true) => Some(ClearAmount::All),
        Yaml::Integer(n) => count(Some(*n)),
        Yaml::Real(text) => count(text.split('.').next().and_then(|part| part.parse().ok())),
        _ => None,
    }
}

/// A string, or a number as it was written, for a value that should have been
/// quoted.
fn text_of(value: &Yaml) -> Option<String> {
    match value {
        Yaml::String(text) | Yaml::Real(text) => Some(text.clone()),
        Yaml::Integer(number) => Some(number.to_string()),
        _ => None,
    }
}

impl From<VariableCycle> for ParseSyntaxError {
    fn from(VariableCycle(name): VariableCycle) -> Self {
        ParseSyntaxError::VariableCycle(name)
    }
}

fn pop_count_from_yaml(count: i64) -> Result<usize, ParseSyntaxError> {
    usize::try_from(count).map_err(|_| ParseSyntaxError::TypeMismatch)
}

fn get_key<'a, R, F: FnOnce(&'a Yaml) -> Option<R>>(
    map: &'a Hash,
    key: &'static str,
    f: F,
) -> Result<R, ParseSyntaxError> {
    map.get(&Yaml::String(key.to_owned()))
        .ok_or(ParseSyntaxError::MissingMandatoryKey(key))
        .and_then(|x| f(x).ok_or(ParseSyntaxError::TypeMismatch))
}

fn str_to_scopes(s: &str) -> Result<Vec<Scope>, ParseSyntaxError> {
    with_scope_repo(|repo| {
        s.split_whitespace()
            .map(|scope| repo.build(scope).map_err(ParseSyntaxError::InvalidScope))
            .collect()
    })
}

fn str_to_scope(s: &str) -> Result<Scope, ParseSyntaxError> {
    with_scope_repo(|repo| repo.build(s)).map_err(ParseSyntaxError::InvalidScope)
}

pub(crate) struct ParserState {
    variables: rewrite::Expanded<HashMap<String, String>>,
    backref_regex: Regex,
    version: u32,
    /// When true, `parse_regex` skips the `try_compile_regex` validation
    /// step. This is set for syntaxes that use `extends:`, because their
    /// regexes may reference variables from the parent that aren't available
    /// yet at load time, and for hidden ones, which may be a base naming
    /// variables only the syntax extending it defines (#607). The regexes will
    /// be re-validated by `re_resolve_all_regexes` after `resolve_extends`.
    defer_regex_validation: bool,
    /// The patterns this load has already compiled: see [`validate_once`].
    validated: HashSet<String>,
    /// Whether a pattern that does not compile refuses the definition, rather
    /// than costing the rule it is in.
    strict: bool,
    /// What Sublime Text refuses a definition for, or drops without a word,
    /// and was read here as well as it could be.
    warnings: Vec<String>,
}

impl ParserState {
    pub(crate) fn new(
        variables: HashMap<String, String>,
        version: u32,
        defer_regex_validation: bool,
    ) -> ParserState {
        ParserState {
            variables: rewrite::Expanded::new(variables),
            backref_regex: Regex::new(r"\\\d".into()),
            version,
            defer_regex_validation,
            validated: HashSet::new(),
            strict: false,
            warnings: Vec::new(),
        }
    }

    /// Goes on without what a pattern that does not compile is of.
    fn leave_out(&mut self, what: &str, err: ParseSyntaxError) -> Result<(), ParseSyntaxError> {
        let of_a_pattern = matches!(
            err,
            ParseSyntaxError::RegexCompileError(..) | ParseSyntaxError::VariableCycle(_)
        );
        if self.strict || !of_a_pattern {
            return Err(err);
        }
        self.warn(left_out(what, &err));
        Ok(())
    }

    fn warn(&mut self, warning: impl Into<String>) {
        let warning = warning.into();
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }
}

// `__start` must not include prototypes from the actual syntax definition,
// otherwise it's possible that a prototype makes us pop out of `__start`.
static START_CONTEXT: &str = "
__start:
    - meta_include_prototype: false
    - match: ''
      push: __main
__main:
    - include: main
__named_main:
    - include: main
";

const DEFINITION: &str = ".sublime-syntax";

impl SyntaxDefinition {
    /// In case you want to create your own SyntaxDefinition's in memory from strings.
    ///
    /// Generally you should use a [`SyntaxSet`].
    ///
    /// `fallback_name` is an optional name to use when the YAML doesn't provide a `name` key.
    ///
    /// The definition matches lines that end in their newline, as Sublime Text's do.
    ///
    /// [`SyntaxSet`]: ../struct.SyntaxSet.html
    ///
    /// # Errors
    ///
    /// `ParseSyntaxError` for YAML that does not parse or is not a syntax definition (`InvalidYaml`, `EmptyFile`, `MissingMandatoryKey`, `TypeMismatch`), a pattern that does not compile (`RegexCompileError`), a scope syntect cannot hold (`InvalidScope`), no `main` context (`MainMissing`), or a variable that expands to itself (`VariableCycle`).
    pub fn load_from_str(
        s: &str,
        fallback_name: Option<&str>,
    ) -> Result<SyntaxDefinition, ParseSyntaxError> {
        Self::parse(s, fallback_name, true).map(|(definition, _)| definition)
    }

    /// [`load_from_str`](Self::load_from_str), and what is wrong with a
    /// definition that loads all the same: Sublime Text refuses most of these,
    /// and this reads the rest of it. A rule whose pattern does not compile is
    /// left out, where `load_from_str` refuses the definition.
    ///
    /// # Errors
    ///
    /// Those of [`load_from_str`](Self::load_from_str) but `RegexCompileError` and `VariableCycle`.
    pub fn load_with_warnings(
        s: &str,
        fallback_name: Option<&str>,
    ) -> Result<(SyntaxDefinition, Vec<String>), ParseSyntaxError> {
        Self::parse(s, fallback_name, false)
    }

    fn parse(
        s: &str,
        fallback_name: Option<&str>,
        strict: bool,
    ) -> Result<(SyntaxDefinition, Vec<String>), ParseSyntaxError> {
        let docs = match YamlLoader::load_from_str(s) {
            Ok(x) => x,
            Err(e) => return Err(ParseSyntaxError::InvalidYaml(Box::new(e))),
        };
        if docs.is_empty() {
            return Err(ParseSyntaxError::EmptyFile);
        }
        let doc = &docs[0];
        SyntaxDefinition::parse_top_level(doc, fallback_name, strict)
    }

    fn parse_top_level(
        doc: &Yaml,
        fallback_name: Option<&str>,
        strict: bool,
    ) -> Result<(SyntaxDefinition, Vec<String>), ParseSyntaxError> {
        let h = doc.as_hash().ok_or(ParseSyntaxError::TypeMismatch)?;

        let mut variables = HashMap::new();
        if let Ok(map) = get_key(h, "variables", |x| x.as_hash()) {
            for (key, value) in map.iter() {
                if let (Some(key_str), Some(val_str)) = (key.as_str(), value.as_str()) {
                    variables.insert(key_str.to_owned(), val_str.to_owned());
                }
            }
        }
        let has_extends = get_key(h, "extends", Some).is_ok();
        let hidden = get_key(h, "hidden", |x| x.as_bool()).unwrap_or(false);
        let empty_contexts = Hash::new();
        let contexts_hash = match get_key(h, "contexts", |x| x.as_hash()) {
            Ok(hash) => hash,
            // extends-only syntaxes (e.g. "Batch File (Compound)") inherit
            // all contexts from their parent and have no `contexts:` key.
            Err(_) if has_extends => &empty_contexts,
            Err(e) => return Err(e),
        };
        let top_level_scope = str_to_scope(get_key(h, "scope", |x| x.as_str())?)?;
        let version = get_key(h, "version", |x| x.as_i64()).unwrap_or(1) as u32;

        let mut state = ParserState::new(variables, version, has_extends || hidden);
        state.strict = strict;

        if get_key(h, "version", |x| x.as_str()).is_ok() {
            state.warn("a version in quotes is not read: this is version 1, as in Sublime Text");
        }

        let mut contexts = SyntaxDefinition::parse_contexts(contexts_hash, &mut state)?;
        if !contexts.contains_key("main") && !has_extends {
            return Err(ParseSyntaxError::MainMissing);
        }

        if contexts.contains_key("main") {
            SyntaxDefinition::add_initial_contexts(&mut contexts, &mut state, top_level_scope);
        }

        let mut file_extensions = Vec::new();
        for extension_key in &["file_extensions", "hidden_file_extensions"] {
            match get_key(h, extension_key, Some) {
                Ok(Yaml::Array(several)) => {
                    file_extensions.extend(several.iter().filter_map(text_of));
                }
                Ok(one) => file_extensions.extend(text_of(one)),
                Err(_) => {}
            }
        }

        let extends = get_key(h, "extends", Some)
            .ok()
            .map(|y| {
                if let Some(s) = y.as_str() {
                    vec![s.to_owned()]
                } else if let Some(seq) = y.as_vec() {
                    seq.iter()
                        .filter_map(|v| v.as_str().map(|s| s.to_owned()))
                        .collect()
                } else {
                    vec![]
                }
            })
            .unwrap_or_default();

        // Compiled here like every other regex, since the first-line lookup
        // compiles it with `expect` (#564). A child of `extends` keeps it as
        // written, like its patterns, for `re_resolve_all_regexes` to make.
        let mut first_line_match = None;
        if let Ok(raw) = get_key(h, "first_line_match", |x| x.as_str()) {
            first_line_match = if state.defer_regex_validation {
                Some(raw.to_owned())
            } else {
                match Self::parse_regex(raw, Backrefs::Own, &mut state) {
                    Ok(regex) => Some(regex),
                    Err(err) => {
                        state.leave_out("its first_line_match", err)?;
                        None
                    }
                }
            };
        }
        let mut warnings = std::mem::take(&mut state.warnings);
        let deferred = state.defer_regex_validation;
        let (variables, unknown) = state.variables.into_parts();
        // Those of a deferred one may be its parent's, or its child's.
        if !deferred {
            warnings.extend(unknown.iter().map(|name| undefined_variable(name)));
        }

        let defn = SyntaxDefinition {
            name: get_key(h, "name", |x| x.as_str())
                .unwrap_or_else(|_| fallback_name.unwrap_or("Unnamed"))
                .to_owned(),
            scope: top_level_scope,
            file_extensions,
            first_line_match,
            hidden,
            variables,
            contexts,
            extends,
            version,
        };
        Ok((defn, warnings))
    }

    fn parse_contexts(
        map: &Hash,
        state: &mut ParserState,
    ) -> Result<HashMap<String, Context>, ParseSyntaxError> {
        let mut contexts = HashMap::new();
        for (key, value) in map.iter() {
            let Some(name) = key.as_str() else {
                state.warn(format!("a context named {key:?} is left out"));
                continue;
            };
            let items = value.as_vec().map_or_else(
                || {
                    state.warn(format!(
                        "context '{name}' is not a list of rules: read as empty"
                    ));
                    &[][..]
                },
                Vec::as_slice,
            );
            let mut namer = ContextNamer::new(name);
            SyntaxDefinition::parse_context(items, state, &mut contexts, &mut namer)?;
        }

        Ok(contexts)
    }

    fn parse_context(
        vec: &[Yaml],
        state: &mut ParserState,
        contexts: &mut HashMap<String, Context>,
        namer: &mut ContextNamer,
    ) -> Result<String, ParseSyntaxError> {
        // Every parsed context starts with `meta_include_prototype = None`
        // (unset). YAML-explicit `meta_include_prototype: <bool>` later
        // upgrades it to `Some(<bool>)`. The prototype context's own
        // self-attachment is suppressed by the `no_prototype` set in
        // `SyntaxSetBuilder::link_syntaxes`, so we don't need a distinct
        // initial value for prototype vs. non-prototype contexts.
        let mut context = Context::new(None);
        let name = namer.next();

        for y in vec.iter() {
            let map = y.as_hash().ok_or(ParseSyntaxError::TypeMismatch)?;

            let mut is_special = false;
            for key in ["meta_scope", "meta_content_scope"] {
                let Ok(value) = get_key(map, key, Some) else {
                    continue;
                };
                is_special = true;
                let Some(scopes) = value.as_str() else {
                    state.warn(format!("a {key} that is not a string is left out"));
                    continue;
                };
                let scopes = str_to_scopes(scopes)?;
                match key {
                    "meta_scope" => context.meta_scope = scopes,
                    _ => context.meta_content_scope = scopes,
                }
            }
            for (key, mode) in [
                ("meta_include_prototype", None),
                ("meta_prepend", Some(ContextMergeMode::Prepend)),
                ("meta_append", Some(ContextMergeMode::Append)),
            ] {
                let Ok(value) = get_key(map, key, Some) else {
                    continue;
                };
                is_special = true;
                match (value.as_bool(), mode) {
                    (Some(include), None) => context.meta_include_prototype = Some(include),
                    // `false` is what a context without the key is.
                    (Some(true), Some(mode)) => context.merge_mode = mode,
                    (Some(false), Some(_)) => {}
                    (None, _) => {
                        state.warn(format!("a {key} that is not true or false is left out"))
                    }
                }
            }
            if let Ok(value) = get_key(map, "clear_scopes", Some) {
                context.clear_scopes = clear_amount(value);
                if context.clear_scopes.is_none() {
                    state
                        .warn("a clear_scopes that is not true or a number above 0 clears nothing");
                }
                is_special = true;
            }
            if !is_special {
                if let Ok(x) = get_key(map, "include", Some) {
                    let reference =
                        SyntaxDefinition::parse_reference(x, state, contexts, namer, false)?;
                    let apply_prototype =
                        get_key(map, "apply_prototype", |x| x.as_bool()).unwrap_or(false);
                    if apply_prototype {
                        context
                            .patterns
                            .push(Pattern::IncludeWithPrototype(reference));
                    } else {
                        context.patterns.push(Pattern::Include(reference));
                    }
                } else if !map.contains_key(&Yaml::String("match".to_owned())) {
                    state.warn(format!(
                        "an item of context '{}' is no rule and is left out",
                        namer.name
                    ));
                } else {
                    match SyntaxDefinition::parse_match_pattern(map, state, contexts, namer) {
                        Ok(pattern) => {
                            context.uses_backrefs |= pattern.has_captures;
                            context.patterns.push(Pattern::Match(pattern));
                        }
                        Err(err) => state.leave_out("a rule", err)?,
                    }
                }
            }
        }

        contexts.insert(name.clone(), context);
        Ok(name)
    }

    fn parse_reference(
        y: &Yaml,
        state: &mut ParserState,
        contexts: &mut HashMap<String, Context>,
        namer: &mut ContextNamer,
        with_escape: bool,
    ) -> Result<ContextReference, ParseSyntaxError> {
        if let Some(s) = y.as_str() {
            // A file may have a `#` of its own, as in `C#.sublime-syntax`.
            let file_ends = s.rfind(DEFINITION).map_or(0, |at| at + DEFINITION.len());
            let (named, sub_context) = match s[file_ends..].split_once('#') {
                Some((rest, sub_context)) => (&s[..file_ends + rest.len()], Some(sub_context)),
                None => (s, None),
            };
            let sub_context =
                sub_context.map(|sub| sub.split('#').next().unwrap_or(sub).to_owned());
            if let Some(scope) = named.strip_prefix("scope:") {
                Ok(ContextReference::ByScope {
                    scope: str_to_scope(scope)?,
                    sub_context,
                    with_escape,
                })
            } else if named.ends_with(DEFINITION) {
                Ok(ContextReference::File {
                    name: named.to_owned(),
                    sub_context,
                    with_escape,
                })
            } else {
                Ok(ContextReference::Named(named.to_owned()))
            }
        } else if let Some(v) = y.as_vec() {
            let subname = SyntaxDefinition::parse_context(v, state, contexts, namer)?;
            Ok(ContextReference::Inline(subname))
        } else {
            Err(ParseSyntaxError::TypeMismatch)
        }
    }

    fn parse_match_pattern(
        map: &Hash,
        state: &mut ParserState,
        contexts: &mut HashMap<String, Context>,
        namer: &mut ContextNamer,
    ) -> Result<MatchPattern, ParseSyntaxError> {
        let raw_regex = get_key(map, "match", text_of)?;
        let pop = get_key(map, "pop", |y| {
            y.as_i64().or(match y.as_bool() {
                Some(true) => Some(1),
                _ => None,
            })
        });
        let backrefs = match pop {
            Ok(_) => Backrefs::Filled,
            Err(_) => Backrefs::Own,
        };
        let regex_str = Self::parse_regex(&raw_regex, backrefs, state)?;

        let scope = get_key(map, "scope", |x| x.as_str())
            .ok()
            .map(str_to_scopes)
            .unwrap_or_else(|| Ok(vec![]))?;

        let captures = if let Ok(map) = get_key(map, "captures", |x| x.as_hash()) {
            Some(Self::parse_captures(map)?)
        } else {
            None
        };

        let mut has_captures = false;
        let operation = if let Ok(y) = pop {
            let pop_count = pop_count_from_yaml(y)?;
            // Thanks @wbond for letting me know this is the correct way to check for captures
            has_captures = state
                .backref_regex
                .search(&regex_str, 0, regex_str.len(), None, true);
            // In Sublime Text, `pop: N` + `embed:` pops N contexts then pushes
            // the embedded syntax with escape priority.
            if get_key(map, "embed", Some).is_ok() {
                Self::parse_embed_op(map, state, contexts, namer, pop_count)?
            } else if let Ok(b) = get_key(map, "branch", |x| x.as_vec()) {
                if b.is_empty() {
                    return Err(ParseSyntaxError::TypeMismatch);
                }
                let branch_point = get_key(map, "branch_point", |x| x.as_str())?;
                let alternatives: Vec<ContextReference> = b
                    .iter()
                    .map(|item| {
                        SyntaxDefinition::parse_reference(item, state, contexts, namer, false)
                    })
                    .collect::<Result<_, _>>()?;
                MatchOperation::Branch {
                    name: branch_point.to_owned(),
                    alternatives,
                    pop_count,
                }
            } else if let Ok(s) = get_key(map, "set", Some) {
                // `pop: N + set: X` pops N contexts then pushes X.
                MatchOperation::Set {
                    ctx_refs: SyntaxDefinition::parse_pushargs(s, state, contexts, namer)?,
                    pop_count,
                }
            } else if let Ok(s) = get_key(map, "push", Some) {
                // `pop: N + push: X`, which was read as a bare
                // `Pop(N)` — the push was **silently dropped**, leaving the parser
                // on the outer context instead of the one the rule names. Four
                // rules in the definitions we ship do this: Java's
                // `pop: 2 + push: annotation-parameters-body` and
                // `pop: 1 + push: case-label-expression`, and Python's two
                // `pop: 2 + push:` parameter lists. #667's diagnosis.
                MatchOperation::Push {
                    ctx_refs: SyntaxDefinition::parse_pushargs(s, state, contexts, namer)?,
                    pop_count,
                }
            } else {
                MatchOperation::Pop(pop_count)
            }
        } else if let Ok(y) = get_key(map, "push", Some) {
            MatchOperation::Push {
                ctx_refs: SyntaxDefinition::parse_pushargs(y, state, contexts, namer)?,
                pop_count: 0,
            }
        } else if let Ok(y) = get_key(map, "set", Some) {
            MatchOperation::Set {
                ctx_refs: SyntaxDefinition::parse_pushargs(y, state, contexts, namer)?,
                pop_count: 1,
            }
        } else if let Ok(y) = get_key(map, "branch", |x| x.as_vec()) {
            if y.is_empty() {
                return Err(ParseSyntaxError::TypeMismatch);
            }
            let branch_point = get_key(map, "branch_point", |x| x.as_str())?;
            let alternatives: Vec<ContextReference> = y
                .iter()
                .map(|item| SyntaxDefinition::parse_reference(item, state, contexts, namer, false))
                .collect::<Result<_, _>>()?;
            MatchOperation::Branch {
                name: branch_point.to_owned(),
                alternatives,
                pop_count: 0,
            }
        } else if let Ok(y) = get_key(map, "fail", |x| x.as_str()) {
            MatchOperation::Fail(y.to_owned())
        } else if get_key(map, "embed", Some).is_ok() {
            Self::parse_embed_op(map, state, contexts, namer, 0)?
        } else {
            MatchOperation::None
        };
        let actions = ["push", "set", "branch", "embed", "fail"];
        let given = actions.map(|key| map.contains_key(&Yaml::String(key.to_owned())));
        if given.iter().filter(|given| **given).count() > 1 {
            state.warn(format!(
                "the rule matching {raw_regex:?} has more than one action: one is taken"
            ));
        }

        let with_prototype = if let Ok(v) = get_key(map, "with_prototype", |x| x.as_vec()) {
            // should a with_prototype include the prototype? I don't think so.
            let subname = Self::parse_context(v, state, contexts, namer)?;
            Some(ContextReference::Inline(subname))
        } else {
            None
        };

        let pattern = MatchPattern::new_with_raw(
            has_captures,
            regex_str,
            raw_regex,
            scope,
            captures,
            operation,
            with_prototype,
        );

        Ok(pattern)
    }

    fn parse_embed_op(
        map: &Hash,
        state: &mut ParserState,
        contexts: &mut HashMap<String, Context>,
        namer: &mut ContextNamer,
        pop_count: usize,
    ) -> Result<MatchOperation, ParseSyntaxError> {
        let y = get_key(map, "embed", Some)?;
        let escape = match get_key(map, "escape", Some) {
            Ok(escape) => Some(Self::parse_escape(map, escape, state)?),
            Err(_) => {
                state.warn("an embed without an escape is read as a push");
                None
            }
        };

        // Under what is embedded goes a context with no rules: once that has
        // popped, nothing matches until the escape, as in Sublime Text, rather
        // than the rules of whatever embeds it. It holds the `embed_scope`.
        let mut embed_contexts = Vec::new();
        let embed_scope = get_key(map, "embed_scope", |x| x.as_str())
            .ok()
            .map(str_to_scopes)
            .transpose()?;
        if escape.is_some() || embed_scope.is_some() {
            let mut under = Context::new(Some(false));
            // In version 2 it stands for the scope of the embedded syntax.
            under.embed_scope_replaces = embed_scope.is_some() && state.version >= 2;
            under.meta_content_scope = embed_scope.unwrap_or_default();
            if escape.is_none() {
                under.patterns.push(Pattern::Match(MatchPattern::new(
                    false,
                    String::new(),
                    vec![],
                    None,
                    MatchOperation::Pop(1),
                    None,
                )));
            }
            let name = namer.next();
            contexts.insert(name.clone(), under);
            embed_contexts.push(ContextReference::Inline(name));
        }

        embed_contexts.push(SyntaxDefinition::parse_reference(
            y, state, contexts, namer, true,
        )?);

        Ok(match escape {
            Some(escape) => MatchOperation::Embed {
                contexts: embed_contexts,
                escape: Box::new(escape),
                pop_count,
            },
            None => MatchOperation::Push {
                ctx_refs: embed_contexts,
                pop_count,
            },
        })
    }

    fn parse_escape(
        map: &Hash,
        escape: &Yaml,
        state: &mut ParserState,
    ) -> Result<EscapeInfo, ParseSyntaxError> {
        let raw = escape.as_str().ok_or(ParseSyntaxError::TypeMismatch)?;
        let regex = Self::parse_regex(raw, Backrefs::Filled, state)?;
        let has_captures = state
            .backref_regex
            .search(&regex, 0, regex.len(), None, true);
        let escape_captures = get_key(map, "escape_captures", |x| x.as_hash())
            .ok()
            .map(Self::parse_captures)
            .transpose()?;
        Ok(EscapeInfo {
            escape_regex: Regex::with_written(regex, Some(raw.into())),
            has_captures,
            escape_captures,
        })
    }

    fn parse_pushargs(
        y: &Yaml,
        state: &mut ParserState,
        contexts: &mut HashMap<String, Context>,
        namer: &mut ContextNamer,
    ) -> Result<Vec<ContextReference>, ParseSyntaxError> {
        // check for a push of multiple items
        if y.as_vec().is_some_and(|v| {
            v.is_empty()
                || v[0].as_str().is_some()
                || v[0]
                    .as_vec()
                    .is_some_and(|inner| inner.first().is_some_and(|item| item.as_hash().is_some()))
        }) {
            // this works because Result implements FromIterator to handle the errors
            y.as_vec()
                .unwrap()
                .iter()
                .map(|x| SyntaxDefinition::parse_reference(x, state, contexts, namer, false))
                .collect()
        } else {
            let reference = SyntaxDefinition::parse_reference(y, state, contexts, namer, false)?;
            Ok(vec![reference])
        }
    }

    fn parse_regex(
        raw_regex: &str,
        backrefs: Backrefs,
        state: &mut ParserState,
    ) -> Result<String, ParseSyntaxError> {
        let regex = state.variables.resolve(raw_regex)?;
        if !state.defer_regex_validation {
            validate_once(&regex, backrefs, &mut state.validated)?;
        }
        Ok(regex)
    }

    fn try_compile_regex(regex_str: &str, backrefs: Backrefs) -> Result<(), ParseSyntaxError> {
        let regex_str = match backrefs {
            Backrefs::Own => regex_str.to_owned(),
            // A placeholder value that will also appear in errors.
            Backrefs::Filled => {
                substitute_backrefs_in_regex(regex_str, |i| Some(format!("<placeholder_{}>", i)))
            }
        };

        if let Some(error) = Regex::try_compile(&regex_str) {
            Err(ParseSyntaxError::RegexCompileError(regex_str, error))
        } else {
            Ok(())
        }
    }

    // Every group's captures are kept, a lookaround's included: Sublime Text
    // colours the part of each group inside the match (`build_capture_ops`).
    #[allow(clippy::unnecessary_wraps)]
    fn parse_captures(map: &Hash) -> Result<CaptureMapping, ParseSyntaxError> {
        let mut captures = Vec::new();
        for (key, value) in map.iter() {
            // A quoted number is one too, as it is to Sublime Text.
            let group = key.as_i64().or_else(|| key.as_str()?.parse().ok());
            if let (Some(key_int), Some(val_str)) = (group, value.as_str()) {
                captures.push((key_int as usize, str_to_scopes(val_str)?));
            }
        }
        Ok(captures)
    }

    /// Sublime treats the top level context slightly differently from
    /// including the main context from other syntaxes. When main is popped
    /// it is immediately re-added and when it is `set` over the file level
    /// scope remains. This behaviour is emulated through some added contexts
    /// that are the actual top level contexts used in parsing.
    /// See <https://github.com/trishume/syntect/issues/58> for more.
    pub(crate) fn add_initial_contexts(
        contexts: &mut HashMap<String, Context>,
        state: &mut ParserState,
        top_level_scope: Scope,
    ) {
        let yaml_docs = YamlLoader::load_from_str(START_CONTEXT).unwrap();
        let yaml = &yaml_docs[0];

        let start_yaml: &[Yaml] = yaml["__start"].as_vec().unwrap();
        SyntaxDefinition::parse_context(
            start_yaml,
            state,
            contexts,
            &mut ContextNamer::new("__start"),
        )
        .unwrap();
        for name in ["__main", "__named_main"] {
            let main_yaml: &[Yaml] = yaml[name].as_vec().unwrap();
            SyntaxDefinition::parse_context(
                main_yaml,
                state,
                contexts,
                &mut ContextNamer::new(name),
            )
            .unwrap();
        }

        let meta_include_prototype = contexts["main"].meta_include_prototype;
        let meta_scope = contexts["main"].meta_scope.clone();
        let clear_scopes = contexts["main"].clear_scopes;
        // `main` already carries the file scope when `resolve_extends` re-runs this.
        let mut meta_content_scope = contexts["main"].meta_content_scope.clone();
        if meta_content_scope.first() == Some(&top_level_scope) {
            meta_content_scope.remove(0);
        }

        // The file level holds `main`'s meta scopes, so they survive the first
        // `main` being set over or popped, as they do in Sublime Text.
        if let Some(start) = contexts.get_mut("__start") {
            start.meta_content_scope = std::iter::once(top_level_scope)
                .chain(meta_scope.iter().copied())
                .chain(meta_content_scope.iter().copied())
                .collect();
        }
        if let Some(outer_main) = contexts.get_mut("__main") {
            outer_main.meta_include_prototype = meta_include_prototype;
        }
        if let Some(named_main) = contexts.get_mut("__named_main") {
            named_main.meta_include_prototype = meta_include_prototype;
            named_main.meta_scope = meta_scope;
            named_main.meta_content_scope = meta_content_scope;
            named_main.clear_scopes = clear_scopes;
        }

        // add the top_level_scope as a meta_content_scope to main so
        // pushes from other syntaxes add the file scope.
        // Idempotent so a re-run (from `resolve_extends`) doesn't
        // double-insert — see the comment on the copy above.
        // TODO: this order is not quite correct if main also has a meta_scope
        if let Some(main) = contexts.get_mut("main") {
            if main.meta_content_scope.first() != Some(&top_level_scope) {
                main.meta_content_scope.insert(0, top_level_scope);
            }
        }
    }
}

/// The `extensions` a `.sublime-settings` file claims for its syntax: JSON with
/// comments, which is YAML once those and the tabs are out of it.
pub(crate) fn claimed_extensions(
    path: &std::path::Path,
) -> Result<Vec<String>, crate::LoadingError> {
    let text = std::fs::read_to_string(path)?;
    if !text.contains("\"extensions\"") {
        return Ok(Vec::new());
    }
    let docs = YamlLoader::load_from_str(&without_comments(&text)).map_err(|err| {
        crate::LoadingError::ParseSyntax(
            ParseSyntaxError::InvalidYaml(Box::new(err)),
            path.display().to_string(),
        )
    })?;
    let claimed = docs.first().and_then(|doc| doc["extensions"].as_vec());
    Ok(claimed.into_iter().flatten().filter_map(text_of).collect())
}

fn without_comments(json: &str) -> String {
    let mut plain = String::with_capacity(json.len());
    let mut rest = json;
    while let Some(next) = rest.chars().next() {
        let length = if rest.starts_with("//") {
            rest.find('\n').unwrap_or(rest.len())
        } else if let Some(comment) = rest.strip_prefix("/*") {
            comment.find("*/").map_or(rest.len(), |end| end + 4)
        } else if next == '"' {
            let mut escaped = false;
            let end = rest[1..].find(|c| {
                let ends = c == '"' && !escaped;
                escaped = c == '\\' && !escaped;
                ends
            });
            let length = end.map_or(rest.len(), |end| end + 2);
            plain.push_str(&rest[..length]);
            length
        } else {
            plain.push(if next == '\t' { ' ' } else { next });
            next.len_utf8()
        };
        rest = &rest[length..];
    }
    plain
}

fn left_out(what: &str, err: &ParseSyntaxError) -> String {
    format!("{what} is left out: {err}")
}

fn undefined_variable(name: &str) -> String {
    format!("the variable '{name}' is not defined and stands for nothing")
}

/// Re-resolve a raw regex string with the given variables.
/// Applies the full pipeline: resolve_variables → replace_posix → tidy → newlines → try_compile.
pub(crate) fn re_resolve_regex(
    raw: &str,
    backrefs: Backrefs,
    variables: &mut rewrite::Expanded<&HashMap<String, String>>,
    validated: &mut HashSet<String>,
) -> Result<String, ParseSyntaxError> {
    let regex = variables.resolve(raw)?;
    validate_once(&regex, backrefs, validated)?;
    Ok(regex)
}

/// Compiles a pattern to see that it can be, unless `validated` says it already
/// has been. A definition repeats its patterns through its variables, and every
/// child of an `extends` re-resolves all it inherited, so one string is asked
/// many times; compiling is most of what loading a definition costs, and what
/// it finds out is thrown away.
fn validate_once(
    regex: &str,
    backrefs: Backrefs,
    validated: &mut HashSet<String>,
) -> Result<(), ParseSyntaxError> {
    let has_backref = || regex.as_bytes().windows(2).any(is_backref);
    // `validated` does not say which way a pattern with one was compiled.
    if backrefs == Backrefs::Own && has_backref() {
        return SyntaxDefinition::try_compile_regex(regex, backrefs);
    }
    if !validated.contains(regex) {
        SyntaxDefinition::try_compile_regex(regex, backrefs)?;
        validated.insert(regex.to_owned());
    }
    Ok(())
}

fn is_backref(two: &[u8]) -> bool {
    two[0] == b'\\' && two[1].is_ascii_digit()
}

/// What `\1` is in a pattern once a line is parsed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Backrefs {
    /// The text of a group of what entered the context: in a `pop` and an `escape`.
    Filled,
    /// A group of the pattern's own.
    Own,
}

/// Re-resolve all regexes in a SyntaxDefinition that have a stored raw_regex_str,
/// and its `first_line_match`. This is used after merging variables during
/// extends resolution. A rule with one that cannot be made is left out: kept,
/// it panicked the first search that reached it (#564).
pub(crate) fn re_resolve_all_regexes(
    syntax: &mut SyntaxDefinition,
    validated: &mut HashSet<String>,
) -> Resolved {
    let mut warnings = BTreeSet::new();
    let mut left = Vec::new();
    // Kept as written at load, for want of the parent's variables. Without
    // them TypeScript's `^\#! .* {{shebang_language}}` was `^\#! .*`, and
    // claimed every shebang line there is.
    let mut variables = rewrite::Expanded::new(&syntax.variables);
    if let Some(raw) = syntax.first_line_match.take() {
        match re_resolve_regex(&raw, Backrefs::Own, &mut variables, validated) {
            Ok(regex) => syntax.first_line_match = Some(regex),
            Err(err) => {
                warnings.insert(left_out("its first_line_match", &err));
            }
        }
    }
    let mut again = |regex: &mut Regex, backrefs: Backrefs| {
        if let Some(raw) = regex.as_written().map(Box::<str>::from) {
            let made = re_resolve_regex(&raw, backrefs, &mut variables, validated)?;
            *regex = Regex::with_written(made, Some(raw));
        }
        Ok(())
    };
    for (name, context) in &mut syntax.contexts {
        let mut at = 0;
        context.patterns.retain_mut(|pattern| {
            at += 1;
            let Pattern::Match(rule) = pattern else {
                return true;
            };
            let backrefs = match rule.has_captures {
                true => Backrefs::Filled,
                false => Backrefs::Own,
            };
            let made = again(&mut rule.regex, backrefs).and_then(|()| match &mut rule.operation {
                MatchOperation::Embed { escape, .. } => {
                    again(&mut escape.escape_regex, Backrefs::Filled)
                }
                _ => Ok(()),
            });
            if let Err(err) = &made {
                warnings.insert(left_out("a rule", err));
                left.push((name.clone(), at - 1, pattern.clone()));
            }
            made.is_ok()
        });
    }
    let (_, unknown) = variables.into_parts();
    warnings.extend(unknown.iter().map(|name| undefined_variable(name)));
    left.sort_by(|(a, at, _), (b, before, _)| (a, at).cmp(&(b, before)));
    Resolved {
        warnings,
        left_out: left,
    }
}

/// What [`re_resolve_all_regexes`] found wrong.
pub(crate) struct Resolved {
    pub(crate) warnings: BTreeSet<String>,
    /// The rules left out, each with its context and where in it.
    pub(crate) left_out: Vec<(String, usize, Pattern)>,
}

struct ContextNamer {
    name: String,
    anonymous_index: Option<usize>,
}

impl ContextNamer {
    fn new(name: &str) -> ContextNamer {
        ContextNamer {
            name: name.to_string(),
            anonymous_index: None,
        }
    }

    fn next(&mut self) -> String {
        let name = if let Some(index) = self.anonymous_index {
            format!("#anon_{}_{}", self.name, index)
        } else {
            self.name.clone()
        };

        self.anonymous_index = Some(self.anonymous_index.map(|i| i + 1).unwrap_or(0));
        name
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsing::rewrite::*;
    use crate::parsing::Scope;

    #[test]
    fn an_isolated_flag_stops_at_the_alternation_as_sublime_reads_it() {
        assert_eq!(tidy_regex("ab(?i)c|def".into()), "ab(?i:c)|(?i:def)");
        assert_eq!(tidy_regex("(?:x(?i)y|z)".into()), "(?:x(?i:y)|(?i:z))");
        // Every flag met so far reaches the alternatives after it, in order.
        assert_eq!(
            tidy_regex("a(?i)b|c(?-i)d|e".into()),
            "a(?i:b)|(?i:c(?-i:d))|(?i:(?-i:e))"
        );
        for (pattern, text, matches) in [
            ("ab(?i)c|def", "def", true),
            ("ab(?i)c|def", "abC", true),
            ("ab(?i)c|def", "DEF", true),
            ("ab(?i)c|def", "aBc", false),
            ("(?:x(?i)y|z)", "z", true),
        ] {
            let regex = Regex::new(tidy_regex(pattern.into()));
            assert_eq!(
                regex.search(text, 0, text.len(), None, true),
                matches,
                "{pattern} on {text}"
            );
        }
    }

    #[test]
    fn an_isolated_flag_that_reads_the_same_either_way_is_left_alone() {
        for pattern in [
            // Nothing before the flag in its alternative.
            "(?i)abc|def",
            "abc|(?i)def|ghi",
            // No alternation after it.
            "ab(?i)c",
            "(?:ab(?i)c)|def",
            // A backreference: Sublime runs those on Oniguruma, which reads it that way.
            "(q)\\1(?i)c|ghi",
            "(q)?(?(1)a(?i)b|c)|d",
            // Not a flag: a class, an escape, a comment.
            "a[(?i)]b|c",
            "a\\(?i\\)b|c",
            "a(?#(?i)b|c",
            // Not a pattern at all: a stray `)` is the engine's to refuse.
            "a)b(?i)c|d",
        ] {
            assert_eq!(tidy_regex(pattern.into()), pattern);
        }
    }

    #[test]
    fn a_pattern_is_compiled_once_and_a_bad_one_is_refused_every_time() {
        let mut validated = HashSet::new();
        assert!(validate_once("ab+", Backrefs::Own, &mut validated).is_ok());
        assert!(validated.contains("ab+"));
        assert!(validate_once("ab+", Backrefs::Own, &mut validated).is_ok());
        for _ in 0..2 {
            assert!(validate_once("a(b", Backrefs::Own, &mut validated).is_err());
        }
        assert_eq!(validated.len(), 1);
    }

    #[test]
    fn what_free_spacing_mode_only_decorates_is_one_space() {
        for (pattern, tidy) in [
            ("(?x)  a   # one | (\n  # two\n  b", "(?x) a b"),
            // A class, an escaped space and a `(?#…)` are left as written.
            ("(?x) [ #]  a\\ b (?#  c  )", "(?x) [ #] a\\ b (?#  c  )"),
            // `\1 0` is not `\10`.
            ("(?x)(a) \\1 0", "(?x)(a) \\1 0"),
            // Only where `x` is on, and only for as long as it is.
            ("a  # b", "a  # b"),
            ("(?x: a  b ) c  d", "(?x: a b ) c  d"),
            ("(?x) a  (?-x) b  c", "(?x) a (?-x) b  c"),
            ("(?x) a (?-x: b  c ) d  e", "(?x) a (?-x: b  c ) d e"),
        ] {
            assert_eq!(tidy_regex(pattern.into()), tidy, "{pattern:?}");
        }
    }

    #[test]
    fn a_tidied_pattern_matches_what_it_matched() {
        let pattern =
            "(?x)\n  (?: foo  # the first\n    | bar\\ baz  # with its space\n  ) [ ]+ \\d{2}";
        let tidy = tidy_regex(pattern.into());
        assert!(tidy.len() < pattern.len());
        for text in ["foo  12", "bar baz 34", "barbaz 34", "foo12", "qux 12"] {
            let before = Regex::new(pattern.into()).search(text, 0, text.len(), None, true);
            let after = Regex::new(tidy.clone()).search(text, 0, text.len(), None, true);
            assert_eq!(before, after, "{text:?}");
        }
    }

    #[test]
    fn an_isolated_flag_is_found_past_extended_mode_comments() {
        // In `x` mode a `#` runs to the end of the line, `|` and `(` included.
        let pattern = "(?x)\n  # a | b ( c\n  ab (?i) c\n| def";
        assert_eq!(
            tidy_regex(pattern.into()),
            "(?x: ab (?i: c ))|(?x:(?i: def))"
        );
        // Outside `x` mode the same `#` is a character, and so is the `|` after it.
        assert_eq!(tidy_regex("a#(?i)b|c".into()), "a#(?i:b)|(?i:c)");
    }

    #[test]
    fn can_parse() {
        let defn: SyntaxDefinition =
            SyntaxDefinition::load_from_str("name: C\nscope: source.c\ncontexts: {main: []}", None)
                .unwrap();
        assert_eq!(defn.name, "C");
        assert_eq!(defn.scope, Scope::new("source.c").unwrap());
        let exts_empty: Vec<String> = Vec::new();
        assert_eq!(defn.file_extensions, exts_empty);
        assert!(!defn.hidden);
        assert!(defn.variables.is_empty());
        let defn2: SyntaxDefinition = SyntaxDefinition::load_from_str(
            "
        name: C
        scope: source.c
        file_extensions: [c, h]
        hidden_file_extensions: [k, l]
        hidden: true
        variables:
          ident: '[QY]+'
        contexts:
          prototype:
            - match: lol
              scope: source.php
          main:
            - match: \\b(if|else|for|while|{{ident}})\\b
              scope: keyword.control.c keyword.looping.c
              captures:
                  1: meta.preprocessor.c++
                  2: keyword.control.include.c++
              push: [string, 'scope:source.c#main', 'CSS.sublime-syntax#rule-list-body']
              with_prototype:
                - match: wow
                  pop: true
            - match: '\"'
              push: string
          string:
            - meta_scope: string.quoted.double.c
            - meta_include_prototype: false
            - match: \\\\.
              scope: constant.character.escape.c
            - match: '\"'
              pop: true
        ",
            None,
        )
        .unwrap();
        assert_eq!(defn2.name, "C");
        let top_level_scope = Scope::new("source.c").unwrap();
        assert_eq!(defn2.scope, top_level_scope);
        let exts: Vec<String> = vec!["c", "h", "k", "l"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(defn2.file_extensions, exts);
        assert!(defn2.hidden);
        assert_eq!(defn2.variables.get("ident").unwrap(), "[QY]+");

        let n: Vec<Scope> = Vec::new();
        println!("{:?}", defn2);
        // unreachable!();
        let main = &defn2.contexts["main"];
        assert_eq!(main.meta_content_scope, vec![top_level_scope]);
        assert_eq!(main.meta_scope, n);
        assert!(main.meta_include_prototype.unwrap_or(true));

        assert_eq!(defn2.contexts["__main"].meta_content_scope, n);
        assert_eq!(
            defn2.contexts["__start"].meta_content_scope,
            vec![top_level_scope]
        );

        assert_eq!(
            defn2.contexts["string"].meta_scope,
            vec![Scope::new("string.quoted.double.c").unwrap()]
        );
        let first_pattern: &Pattern = &main.patterns[0];
        match *first_pattern {
            Pattern::Match(ref match_pat) => {
                let m: &CaptureMapping = match_pat.captures.as_ref().expect("test failed");
                assert_eq!(
                    &m[0],
                    &(1, vec![Scope::new("meta.preprocessor.c++").unwrap()])
                );
                use crate::parsing::syntax_definition::ContextReference::*;

                // this is sadly necessary because Context is not Eq because of the Regex
                let expected = MatchOperation::Push {
                    pop_count: 0,
                    ctx_refs: vec![
                        Named("string".to_owned()),
                        ByScope {
                            scope: Scope::new("source.c").unwrap(),
                            sub_context: Some("main".to_owned()),
                            with_escape: false,
                        },
                        File {
                            name: "CSS.sublime-syntax".to_owned(),
                            sub_context: Some("rule-list-body".to_owned()),
                            with_escape: false,
                        },
                    ],
                };
                assert_eq!(
                    format!("{:?}", match_pat.operation),
                    format!("{:?}", expected)
                );

                assert_eq!(
                    match_pat.scope,
                    vec![
                        Scope::new("keyword.control.c").unwrap(),
                        Scope::new("keyword.looping.c").unwrap()
                    ]
                );

                assert!(match_pat.with_prototype.is_some());
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn can_parse_embed_produces_embed_op() {
        let def = SyntaxDefinition::load_from_str(
            r#"
        name: C
        scope: source.c
        file_extensions: [c, h]
        variables:
          ident: '[QY]+'
        contexts:
          main:
            - match: '(>)\s*'
              captures:
                1: meta.tag.style.begin.html punctuation.definition.tag.end.html
              embed: scope:source.css
              embed_scope: source.css.embedded.html
              escape: (?i)(?=</style)
        "#,
            None,
        )
        .unwrap();

        // Verify the operation is Embed (not Push)
        let main_ctx = &def.contexts["main"];
        if let Pattern::Match(ref match_pattern) = main_ctx.patterns[0] {
            match match_pattern.operation {
                MatchOperation::Embed {
                    ref contexts,
                    ref escape,
                    pop_count,
                } => {
                    assert_eq!(pop_count, 0);
                    // Should have 2 contexts: wrapper for embed_scope + the embedded syntax
                    assert_eq!(contexts.len(), 2);
                    // First is the inline wrapper context
                    assert!(matches!(contexts[0], ContextReference::Inline(_)));
                    // Second is the scope reference
                    assert!(matches!(
                        contexts[1],
                        ContextReference::ByScope {
                            with_escape: true,
                            ..
                        }
                    ));
                    // Escape regex should be present
                    assert_eq!(escape.escape_regex.regex_str(), "(?i)(?=</style)");
                    assert!(!escape.has_captures);
                    assert!(escape.escape_captures.is_none());
                }
                _ => panic!(
                    "Expected Embed operation, got {:?}",
                    match_pattern.operation
                ),
            }
            // No with_prototype for embed (escape is native)
            assert!(match_pattern.with_prototype.is_none());
        } else {
            panic!("Expected Match pattern");
        }
    }

    #[test]
    fn an_embed_without_an_escape_is_a_push() {
        let (def, warnings) = SyntaxDefinition::load_with_warnings(
            r#"
        name: C
        scope: source.c
        file_extensions: [c, h]
        variables:
          ident: '[QY]+'
        contexts:
          main:
            - match: '(>)\s*'
              captures:
                1: meta.tag.style.begin.html punctuation.definition.tag.end.html
              embed: scope:source.css
              embed_scope: source.css.embedded.html
        "#,
            None,
        )
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let Pattern::Match(rule) = &def.contexts["main"].patterns[0] else {
            unreachable!("main has one rule")
        };
        // What stands for the `embed_scope`, and CSS.
        assert!(
            matches!(&rule.operation, MatchOperation::Push { ctx_refs, .. } if ctx_refs.len() == 2),
            "{:?}",
            rule.operation
        );
    }

    #[test]
    fn can_parse_pop_plus_embed() {
        let def = SyntaxDefinition::load_from_str(
            r#"
        name: Test
        scope: text.test
        file_extensions: [test]
        contexts:
          main:
            - match: '<script>'
              push: script-content
          script-content:
            - match: '>'
              pop: 1
              embed: scope:source.js
              embed_scope: source.js.embedded.html
              escape: '(?=</script>)'
        "#,
            None,
        )
        .unwrap();

        let ctx = &def.contexts["script-content"];
        if let Pattern::Match(ref match_pattern) = ctx.patterns[0] {
            match match_pattern.operation {
                MatchOperation::Embed {
                    ref contexts,
                    ref escape,
                    pop_count,
                } => {
                    assert_eq!(pop_count, 1);
                    // 2 contexts: embed_scope wrapper + scope reference
                    assert_eq!(contexts.len(), 2);
                    assert!(matches!(contexts[0], ContextReference::Inline(_)));
                    assert!(matches!(
                        contexts[1],
                        ContextReference::ByScope {
                            with_escape: true,
                            ..
                        }
                    ));
                    assert_eq!(escape.escape_regex.regex_str(), "(?=</script>)");
                }
                _ => panic!(
                    "Expected Embed operation, got {:?}",
                    match_pattern.operation
                ),
            }
        } else {
            panic!("Expected Match pattern");
        }
    }

    #[test]
    fn errors_on_regex_compile_error() {
        let def = SyntaxDefinition::load_from_str(
            r#"
        name: C
        scope: source.c
        file_extensions: [test]
        contexts:
          main:
            - match: '[a'
              scope: keyword.name
        "#,
            None,
        );
        assert!(def.is_err());
        match def.unwrap_err() {
            ParseSyntaxError::RegexCompileError(ref regex, _) => assert_eq!("[a", regex),
            _ => unreachable!("Got unexpected ParseSyntaxError"),
        }
    }

    #[test]
    fn can_parse_ugly_yaml() {
        let defn: SyntaxDefinition = SyntaxDefinition::load_from_str(
            "
        name: LaTeX
        scope: text.tex.latex
        contexts:
          main:
            - match: '((\\\\)(?:framebox|makebox))\\b'
              captures:
                1: support.function.box.latex
                2: punctuation.definition.backslash.latex
              push:
                - [{meta_scope: meta.function.box.latex}, {match: '', pop: true}]
                - argument
                - optional-arguments
          argument:
            - match: '\\{'
              scope: punctuation.definition.group.brace.begin.latex
            - match: '(?=\\S)'
              pop: true
          optional-arguments:
            - match: '(?=\\S)'
              pop: true
        ",
            None,
        )
        .unwrap();
        assert_eq!(defn.name, "LaTeX");
        let top_level_scope = Scope::new("text.tex.latex").unwrap();
        assert_eq!(defn.scope, top_level_scope);

        let first_pattern: &Pattern = &defn.contexts["main"].patterns[0];
        match *first_pattern {
            Pattern::Match(ref match_pat) => {
                let m: &CaptureMapping = match_pat.captures.as_ref().expect("test failed");
                assert_eq!(
                    &m[0],
                    &(1, vec![Scope::new("support.function.box.latex").unwrap()])
                );

                //use parsing::syntax_definition::ContextReference::*;
                // TODO: check the first pushed reference is Inline(...) and has a meta_scope of meta.function.box.latex
                // TODO: check the second pushed reference is Named("argument".to_owned())
                // TODO: check the third pushed reference is Named("optional-arguments".to_owned())

                assert!(match_pat.with_prototype.is_none());
            }
            _ => unreachable!(),
        }
    }

    #[test]
    fn names_anonymous_contexts() {
        let def = SyntaxDefinition::load_from_str(
            r#"
            scope: source.c
            contexts:
              main:
                - match: a
                  push: a
              a:
                - meta_scope: a
                - match: x
                  push:
                    - meta_scope: anonymous_x
                    - match: anything
                      push:
                        - meta_scope: anonymous_x_2
                - match: y
                  push:
                    - meta_scope: anonymous_y
                - match: z
                  escape: 'test'
            "#,
            None,
        )
        .unwrap();

        assert_eq!(def.contexts["a"].meta_scope, vec![Scope::new("a").unwrap()]);
        assert_eq!(
            def.contexts["#anon_a_0"].meta_scope,
            vec![Scope::new("anonymous_x").unwrap()]
        );
        assert_eq!(
            def.contexts["#anon_a_1"].meta_scope,
            vec![Scope::new("anonymous_x_2").unwrap()]
        );
        assert_eq!(
            def.contexts["#anon_a_2"].meta_scope,
            vec![Scope::new("anonymous_y").unwrap()]
        );
        // With native embed/escape, no synthetic escape context is created,
        // so #anon_a_3 should not exist.
        assert!(!def.contexts.contains_key("#anon_a_3"));
    }

    #[test]
    fn can_use_fallback_name() {
        let def = SyntaxDefinition::load_from_str(
            r#"
        scope: source.c
        contexts:
          main:
            - match: ''
        "#,
            Some("C"),
        );
        assert_eq!(def.unwrap().name, "C");
    }

    #[test]
    fn can_rewrite_regex_for_newlines() {
        fn rewrite(s: &str) -> String {
            regex_for_newlines(s.to_string())
        }

        assert_eq!(&rewrite(r"a"), r"a");
        assert_eq!(&rewrite(r"\b"), r"\b");
        assert_eq!(&rewrite(r"(a)"), r"(a)");
        assert_eq!(&rewrite(r"[a]"), r"[a]");
        assert_eq!(&rewrite(r"[^a]"), r"[^a]");
        assert_eq!(&rewrite(r"[]a]"), r"[]a]");
        assert_eq!(&rewrite(r"[[a]]"), r"[[a]]");

        assert_eq!(&rewrite(r"^"), r"^");
        assert_eq!(&rewrite(r"$"), r"(?m:$)");
        assert_eq!(&rewrite(r"^ab$"), r"^ab(?m:$)");
        assert_eq!(&rewrite(r"\^ab\$"), r"\^ab\$");
        assert_eq!(&rewrite(r"(//).*$"), r"(//).*(?m:$)");

        // Do not rewrite this `$` because it's in a char class and doesn't mean end of line
        assert_eq!(&rewrite(r"[a$]"), r"[a$]");
    }

    #[test]
    fn clear_scopes_is_true_or_a_count_above_zero() {
        let load = |value: &str| {
            SyntaxDefinition::load_with_warnings(
                &format!(
                    "name: C\nscope: source.c\ncontexts:\n  main:\n    - clear_scopes: {value}\n"
                ),
                None,
            )
        };
        for refused in ["0", "false", "-1", "0.5", "-0.5", "'1'"] {
            let (definition, warnings) = load(refused).unwrap();
            assert_eq!(definition.contexts["main"].clear_scopes, None, "{refused}");
            assert_eq!(warnings.len(), 1, "{refused}: {warnings:?}");
        }
        let main = |value: &str| load(value).unwrap().0.contexts["main"].clear_scopes;
        assert_eq!(main("true"), Some(ClearAmount::All));
        assert_eq!(main("2"), Some(ClearAmount::TopN(2)));
        assert_eq!(main("1.5"), Some(ClearAmount::TopN(1)));
        assert_eq!(main("2.7"), Some(ClearAmount::TopN(2)));
        assert_eq!(main("3.9"), Some(ClearAmount::TopN(3)));
    }

    #[test]
    fn error_loading_syntax_with_unescaped_backslash() {
        let load_err = SyntaxDefinition::load_from_str(
            r#"
            name: Unescaped Backslash
            scope: source.c
            file_extensions: [test]
            contexts:
              main:
                - match: '\'
            "#,
            None,
        )
        .unwrap_err();
        match load_err {
            ParseSyntaxError::RegexCompileError(bad_regex, _) => assert_eq!(bad_regex, r"\"),
            _ => panic!("Unexpected error: {load_err}"),
        }
    }

    #[test]
    fn can_parse_extends_field() {
        let defn = SyntaxDefinition::load_from_str(
            r#"
            name: C++
            scope: source.c++
            extends: Packages/C/C.sublime-syntax
            contexts:
              main:
                - match: 'class'
                  scope: keyword.c++
            "#,
            None,
        )
        .unwrap();
        assert_eq!(defn.extends, vec!["Packages/C/C.sublime-syntax".to_owned()]);
    }

    #[test]
    fn can_parse_extends_without_main() {
        // A child with extends can omit the main context
        let defn = SyntaxDefinition::load_from_str(
            r#"
            name: C++ Extra
            scope: source.c++
            extends: Packages/C/C.sublime-syntax
            contexts:
              extra:
                - match: 'extra'
                  scope: keyword.extra
            "#,
            None,
        )
        .unwrap();
        assert_eq!(defn.extends, vec!["Packages/C/C.sublime-syntax".to_owned()]);
        assert!(!defn.contexts.contains_key("main"));
    }

    #[test]
    fn can_parse_version_field() {
        let defn = SyntaxDefinition::load_from_str(
            r#"
            name: V2 Test
            scope: source.v2
            version: 2
            contexts:
              main:
                - match: 'test'
                  scope: keyword.test
            "#,
            None,
        )
        .unwrap();
        assert_eq!(defn.version, 2);
    }

    #[test]
    fn version_defaults_to_1() {
        let defn = SyntaxDefinition::load_from_str(
            "name: V1\nscope: source.v1\ncontexts: {main: []}",
            None,
        )
        .unwrap();
        assert_eq!(defn.version, 1);
    }

    #[test]
    fn can_parse_meta_prepend() {
        let defn = SyntaxDefinition::load_from_str(
            r#"
            name: Test
            scope: source.test
            extends: Packages/Base/Base.sublime-syntax
            contexts:
              main:
                - meta_prepend: true
                - match: 'prepended'
                  scope: keyword.prepended
            "#,
            None,
        )
        .unwrap();
        let main = &defn.contexts["main"];
        assert_eq!(main.merge_mode, ContextMergeMode::Prepend);
    }

    #[test]
    fn can_parse_meta_append() {
        let defn = SyntaxDefinition::load_from_str(
            r#"
            name: Test
            scope: source.test
            extends: Packages/Base/Base.sublime-syntax
            contexts:
              main:
                - meta_append: true
                - match: 'appended'
                  scope: keyword.appended
            "#,
            None,
        )
        .unwrap();
        let main = &defn.contexts["main"];
        assert_eq!(main.merge_mode, ContextMergeMode::Append);
    }

    #[test]
    fn can_parse_apply_prototype() {
        let defn = SyntaxDefinition::load_from_str(
            r#"
            name: Test
            scope: source.test
            contexts:
              main:
                - include: scope:source.other
                  apply_prototype: true
            "#,
            None,
        )
        .unwrap();
        let main = &defn.contexts["main"];
        assert_eq!(main.patterns.len(), 1);
        match &main.patterns[0] {
            Pattern::IncludeWithPrototype(_) => {}
            other => panic!("Expected IncludeWithPrototype, got {:?}", other),
        }
    }

    #[test]
    fn stores_raw_regex_str() {
        let defn = SyntaxDefinition::load_from_str(
            r#"
            name: Test
            scope: source.test
            variables:
              ident: '[a-z]+'
            contexts:
              main:
                - match: '{{ident}}'
                  scope: variable.test
            "#,
            None,
        )
        .unwrap();
        let main = &defn.contexts["main"];
        match &main.patterns[0] {
            Pattern::Match(mp) => {
                assert_eq!(mp.regex().as_written(), Some("{{ident}}"));
                assert_eq!(mp.regex().regex_str(), "[a-z]+");
            }
            _ => panic!("Expected Match pattern"),
        }
    }

    #[test]
    fn empty_inner_push_or_set_list_is_an_error() {
        for key in ["push", "set"] {
            let err = SyntaxDefinition::load_from_str(
                &format!(
                    r#"
                    name: Empty
                    scope: source.empty
                    contexts:
                      main:
                        - match: 'a'
                          {key}:
                            - []
                    "#
                ),
                None,
            );
            assert!(
                matches!(err, Err(ParseSyntaxError::TypeMismatch)),
                "{key} of an empty list panicked or loaded: {err:?}"
            );
        }
    }

    #[test]
    fn variable_that_expands_to_itself_is_an_error() {
        let err = SyntaxDefinition::load_from_str(
            r#"
            name: Cycle
            scope: source.cycle
            variables:
              loop: '{{loop}}'
            contexts:
              main:
                - match: '{{loop}}'
            "#,
            None,
        )
        .expect_err("a variable that names itself must not load");
        assert!(
            err.to_string().contains("loop"),
            "error should name the variable, got {err}"
        );
    }

    #[test]
    fn variables_that_expand_through_each_other_are_an_error() {
        let err = SyntaxDefinition::load_from_str(
            r#"
            name: Cycle
            scope: source.cycle
            variables:
              a: '{{b}}'
              b: '{{a}}'
            contexts:
              main:
                - match: '{{a}}'
            "#,
            None,
        )
        .expect_err("variables that name each other must not load");
        assert!(
            err.to_string().contains("expands to itself"),
            "expected a cycle error, got {err}"
        );
    }

    #[test]
    fn extends_cyclic_variable_does_not_hang() {
        let base = SyntaxDefinition::load_from_str(
            r#"
            name: Base
            scope: source.base
            variables:
              loop: '{{loop}}'
            contexts:
              main: []
            "#,
            None,
        )
        .unwrap();
        let child = SyntaxDefinition::load_from_str(
            r#"
            name: Child
            scope: source.child
            extends: Base.sublime-syntax
            contexts:
              main:
                - match: '{{loop}}'
            "#,
            None,
        )
        .unwrap();
        let mut builder = crate::parsing::SyntaxSetBuilder::new();
        builder.add(base);
        builder.add(child);
        let ss = builder.build();
        assert!(ss.find_syntax_by_name("Child").is_some());
        assert!(
            ss.warnings()
                .iter()
                .any(|warning| warning.contains("expands to itself")),
            "warnings: {:?}",
            ss.warnings()
        );
    }

    #[test]
    fn a_definition_with_a_hash_in_its_name_is_named_by_it() {
        let load = |text: &str| SyntaxDefinition::load_from_str(text, None).unwrap();
        let mut builder = crate::parsing::SyntaxSet::new().into_builder();
        let named = |reference: &str| {
            format!("name: By\nscope: source.by\ncontexts:\n  main:\n    - include: {reference}\n")
        };
        for (at, reference) in [
            "Odd#.sublime-syntax",
            "Packages/O/Odd#.sublime-syntax#inner",
        ]
        .iter()
        .enumerate()
        {
            let text = named(reference).replace("By", &format!("By{at}"));
            builder.add(load(&text));
        }
        let odd = "name: Odd\nscope: source.odd\ncontexts:\n  main:\n    - match: a\n      scope: main.odd\n  inner:\n    - match: a\n      scope: inner.odd\n";
        let folder = std::env::temp_dir().join(format!("syntect-hash-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("Packages/O")).unwrap();
        std::fs::write(folder.join("Packages/O/Odd#.sublime-syntax"), odd).unwrap();
        builder.add_from_folder(&folder).unwrap();
        std::fs::remove_dir_all(&folder).unwrap();
        let set = builder.build();
        for (name, scope) in [("By0", "main.odd"), ("By1", "inner.odd")] {
            let syntax = set.find_syntax_by_name(name).unwrap();
            let ops = crate::parsing::ParseState::new(syntax)
                .parse_line("a\n", &set)
                .unwrap()
                .ops;
            assert!(format!("{ops:?}").contains(scope), "{name}: {ops:?}");
        }
    }
}
