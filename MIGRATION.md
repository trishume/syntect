# Migrating from syntect 5 to 6

What a program built on 5.3 has to change, roughly from what touches every
user to what touches only code that builds or inspects syntax definitions by
hand. `CHANGELOG.md` lists every change; this is the subset that needs action.

## Cargo features

Optional dependencies no longer double as features (#588). Enable syntect's
own features instead:

| 5.3 feature | 6 feature |
|---|---|
| `onig` | `regex-onig` |
| `fancy-regex` | `regex-fancy` |
| `yaml-rust` | `yaml-load` |
| `plist` | `plist-load` |
| `bincode`, `flate2` | `dump-load`, `dump-create` |
| `regex-syntax`, `fnv` | `parsing` |

The parser needs a regex engine. Enabling `parsing`, `html`, `yaml-load`,
`metadata` or `default-syntaxes` without `regex-onig`, `regex-fancy` or
`regex-ferroni` (or the `default-onig` / `default-fancy` / `default-ferroni`
bundles) is now a
compile error that says so (#291, #710), where it used to fail on unresolved
items. `regex-ferroni` is new: Oniguruma ported to Rust, so no C library is
needed.

## Lines carry their newline

Lines are parsed with their `\n`, as Sublime Text parses them (#394).
`SyntaxSet::load_defaults_nonewlines` is gone, and
`SyntaxDefinition::load_from_str` and `SyntaxSetBuilder::add_from_folder` no
longer take `lines_include_newline`. `SyntaxSet::load_from_folder` used to load
for lines without their `\n`, and now loads for lines with it.

```rust
// before
builder.add_from_folder(folder, true)?;
let def = SyntaxDefinition::load_from_str(yaml, true, None)?;
// after
builder.add_from_folder(folder)?;
let def = SyntaxDefinition::load_from_str(yaml, None)?;
```

Load the newlines set and give each line with its `\n`:

```rust
// before
let ss = SyntaxSet::load_defaults_nonewlines();
for line in text.lines() {
    h.highlight_line(line, &ss)?;
}

// after
use syntect::util::LinesWithEndings;
let ss = SyntaxSet::load_defaults_newlines();
for line in LinesWithEndings::from(text) {
    h.highlight_line(line, &ss)?;
}
```

`ClassedHTMLGenerator::parse_html_for_line`, deprecated since 4.5, is gone:
use `parse_html_for_line_which_includes_newline`.

## Parsing a line

`ParseState::parse_line` returns `Result<ParseLineOutput, ParsingError>`
rather than the ops themselves:

```rust
// before
let ops = state.parse_line(line, &ss)?;
// after
let ops = state.parse_line(line, &ss)?.ops;
```

`ParseLineOutput::replayed` holds corrections to lines already returned: a
`branch_point` decided on a later line can rewrite earlier ones. Each entry is
the 1-based number of the line it replaces and that line's new ops, each line
named once. `HighlightLines` and `ClassedHTMLGenerator` apply them for you;
code that drives `ParseState` directly and keeps per-line results should too,
or highlight with `HighlightLines::highlight_line_final`, which hands back a
line only once nothing later can change it (`finish` returns the rest).

`ParseState` is `Send` and `Sync` on every engine now (#297), so a parse can
move to another thread.

## Dumps

The dump format changed, and `bincode` gave way to `serde-wincode` (#606).
Dumps written by 5.x do not load; regenerate them with this version. The dump
functions return `Result<_, syntect::dumps::DumpError>` instead of
`bincode::Result`.

## Errors

Types from dependencies are no longer part of the API (#512): they are boxed
as `Box<dyn Error + Send + Sync>` in `LoadingError::WalkDir`,
`SettingsError::Plist`, `ParseSyntaxError::InvalidYaml` and
`DumpError::Serialize`. Match on the variant and read the error through
`Error`/`Display`.

The error enums are `#[non_exhaustive]` and gained variants:
`ParsingError::{RegexCompile, CorruptLazyContexts, TokenLimitExceeded,
TimeLimitExceeded}`, `ParseSyntaxError::VariableCycle` and
`ParseThemeError::{IncorrectCornerStyle, IncorrectPixels}`.

`SyntaxDefinition::load_from_str` refuses more than it did: a variable that
expands to itself, and a `first_line_match` that does not compile. Loading a
folder leaves the rule out and says so in `warnings()`. A `push: [[]]` is refused
by both.

`ContextReference::File`'s `name` holds the path as the definition has it,
`Packages/CSS/CSS.sublime-syntax`, where it held `CSS`. Dumps have to be made
again.

## Smaller API changes

- `SyntaxReference::variables` is a method, `variables()`, returning
  `Result<HashMap<String, String>, ParsingError>`: variables are packed with a
  syntax's contexts (#540).
- `css_for_theme_with_class_style` returns `String`; it could not fail (#468).
- `SCOPE_REPO` is gone. To build or read many scopes under one lock, use
  `with_scope_repo(|repo| ...)` (#575, #626):

  ```rust
  // before
  let mut repo = SCOPE_REPO.lock().unwrap();
  let scope = repo.build("source.rust")?;
  // after
  let scope = syntect::parsing::with_scope_repo(|repo| repo.build("source.rust"))?;
  ```
- `SyntaxSetBuilder::remove` is new (#321).
- `ThemeSettings` has more fields, the global settings Sublime Text documents
  that 5.3 ignored (#515). A struct literal needs `..Default::default()`.
- `ScopeSelector` has a `conjuncts` field, the stacks an `&` requires (#36).

## Code that builds or inspects definitions

Only code that constructs `SyntaxDefinition`s by hand or walks contexts needs
this section. `MatchOperation` and `Pattern` are not `#[non_exhaustive]`, so
exhaustive matches on them need the new arms.

- `MatchOperation::Push` and `Set` are struct variants,
  `{ ctx_refs, pop_count }`; `Pop` carries a count, `Pop(usize)`; `Branch`,
  `Fail` and `Embed` are new. `Embed`'s escape is a `Box<EscapeInfo>`.
- `Pattern::IncludeWithPrototype` is new (`apply_prototype`).
- `MatchPattern::with_prototype` is `Option<Box<ContextReference>>`.
- `Context::meta_include_prototype` is `Option<bool>` (`None`: unset, read as
  `true`), and `Context::new` takes one.
- `SyntaxDefinition` gains `extends` and `version`;
  `SyntaxReference` gains `version`.
- `MatchIter` yields `Result<(&Context, usize), ParsingError>`.
- `Regex::search` takes `allow_empty: bool`.

## Behaviour without API changes

What a definition colours follows Sublime Text more closely, so output can
differ for the same input: `extends`, `branch_point`, `embed`, `version: 2`
and the Build 4075 features are supported; a `push` or `set` of a syntax the
set lacks is Plain Text, and every built set has a Plain Text syntax; a
capture inside a lookahead is coloured where it overlaps the match; and
`clear_scopes` applies on a trigger token as Sublime Text applies it.
