# Changelog

## Unreleased

### Breaking changes
- `MatchOperation::Embed`'s `escape` is a `Box<EscapeInfo>`, which takes a pattern from 1024 bytes to 272 with the prefilter boxed too
- `MatchPattern::with_prototype` is an `Option<Box<ContextReference>>`
- `css_for_theme_with_class_style` returns a `String`: it was made fallible in [#432] and has no way to fail ([#468])
- `SyntaxReference::variables()` reads a syntax's variables from its packed contexts, in place of the field [#540] removes
- `ParsingError` enum: new `RegexCompile` variant, for a pattern the engine cannot compile reached by a search (as [#564] asked)
- `MatchIter` yields `Result<(&Context, usize), ParsingError>`: a context that cannot be unpacked ends the walk with its error
- The dump format changed: a syntax packs its patterns as written ([#541]), each context's length, and its packed contexts' length ahead of their compressed bytes, so a dump written by an earlier version does not load

- `ParseState::parse_line` now returns `Result<ParseLineOutput, ParsingError>` instead of a bare `Vec` [#614]
- `MatchOperation` enum: new `Branch`, `Fail` [#614], and `Embed` [#615] variants
- `Pattern` enum: new `IncludeWithPrototype` variant [#610]
- `SyntaxDefinition` struct: new `extends` and `version` fields [#610]
- `SyntaxReference` struct: new `version` field [#610]
- `SCOPE_REPO` is no longer public: `with_scope_repo(|repo| ...)` runs a closure with the scope repository held, without exposing how it is shared ([#575], [#626])
- Remove external dependency types from the public API ([#512])
- Drop `once_cell` dependency, replaced by `std::sync::{LazyLock, OnceLock}` ([#576])
- `ParseLineOutput::replayed` is now `Vec<(usize, Vec<(usize, ScopeStackOp)>)>`: each correction carries the line it is for [#705]
- `MatchOperation::Push` is now `Push { ctx_refs, pop_count }`, so `pop: N` with `push:` keeps the push, as [#687] proposed [#705]
- `ScopeSelector` gains `conjuncts`, the stacks a `&` requires [#705]
- The non-consuming loop guard from [#706] is replaced by Sublime Text's own limit: 33 zero-width `push`, `set`, `branch` or `embed` actions at one position, without counting the entry into the file's `main`, then the rest of the line is left unread but for the `escape` of an `embed` [#705]
- A rule naming `main` no longer repeats the file scope, and the file level holds `main`'s `meta_content_scope` [#705]
- A `push`, `set` or `embed` of a syntax the set does not have is Plain Text, and an `include` of one is skipped, as Sublime Text does ([#248], [#449]); a built set always has a Plain Text syntax
- A `captures:` group is coloured where it overlaps the match, a lookaround's included, rather than dropped at load ([#648])
- A version 2 target's `clear_scopes` clears its trigger once for itself and once for each context after it up to the next that clears, every target in turn, pop counts included, as Sublime Text does ([#670])
- `ParseLineOutput::replayed` names each line once, with its last reading ([#655])
- A `clear_scopes` of 0 or below, `false` or a string clears nothing, with a warning; a fraction is cut to its whole part
- `ThemeSettings` gains the 22 global settings Sublime Text documents that it did not read, among them `gutter_foreground_highlight` ([#515]); `CornerStyle` and two `ParseThemeError` variants are new
- The dump format changed again: a syntax's links to other syntaxes, and a theme's settings
- Lines are parsed with their `\n`, as Sublime Text parses them: `SyntaxSet::load_defaults_nonewlines`, its dump, `ClassedHTMLGenerator::parse_html_for_line` and the rewriting of patterns for lines without one are removed, and `SyntaxDefinition::load_from_str` and `SyntaxSetBuilder::add_from_folder` lose their `lines_include_newline` argument ([#394]). `SyntaxSet::load_from_folder` loads for lines with their `\n`, where it loaded for lines without
- `ScoredStyle`'s fields carry the rule's place in the theme beside its score, `(MatchPower, u32, T)`, so that of two equal scores the later rule wins
- `Theme` gains `warnings`, and `ThemeItem` gains `selection_foreground`; the theme dump format changed
- `MetadataItems` gains `line_comment_disables_indent` and `fold_scopes`; the metadata dump format changed

### Fixes

- A branch that opens itself again where it was, after failing further on, ends the line instead of hanging
- A rule whose `branch` runs out of alternatives keeps its `pop: N`, instead of leaving its contexts open
- As many contexts can be open as in Sublime Text, two and a half times those before; a rule past that keeps its scopes and enters what fits, instead of not matching
- `pop: N` in an embedded syntax stops at the `embed`, which only its `escape` leaves
- The scope of an embedded syntax is outside the `meta_scope` of its `main`, as in a file of its own, and stays on a match that pops or sets that `main`
- An alternative taken after another of its `branch` failed can refer back to what the branch matched, where the parse of the line ended in an error, and gives that match the scopes the first one would
- `- (b | c)` in a selector excludes both, and `- (b - c)` what has `b` without `c`; an empty member of a list, as in `comment,, string`, no longer matches everything, and a selector that names no scope is weaker than any that does
- `captures` that took the same text nest by number, however the definition lists them
- `pop: N` with several targets or with an `embed` keeps the `meta_content_scope` it fires from on its match in version 1 too
- Alternatives of a branch that failed on a line are not read again there when what holds the branch is: nested branches, as arrow functions in the defaults of one another, took twice as long with every level
- Metadata merged into a built set answers before the set's own where both selectors match a scope equally, rather than by alphabetical order
- A reference to a definition whose file name has a `#`, as `C#.sublime-syntax`, finds it
- `ScopedMetadata::comments` gives every comment declared for a scope, each variable from the best match that has it as Sublime Text merges them, and not only the first of each kind
- A CDATA section in a `.tmPreferences` or `.tmTheme` is read as its text rather than as nothing; the default metadata has the comment markers and indentation rules written that way, HTML's and XML's among them
- A pattern was skipped on lines it matches where the literal prefilter read it more narrowly than the engine: a class with `--` or `~~` (`[+--]`), a POSIX class matching past ASCII (`[[:space:]]`), and an optional start in front of a lookaround (`(?:0x)?(?<!\w)\d+`)
- `Regex::is_match` matches at the start of the text with every engine, as it did with Oniguruma; with the others an indentation rule such as Go's `\s*\)` was true of any line holding a `)`
- A theme rule with a `fontStyle` word or a colour that does not read keeps the rest of its style, as in Sublime Text
- `css_for_theme_with_class_style` leaves out a rule no CSS selector can stand for, which used to break the rules round it, and writes a colour's alpha
- Metadata merged into a built set through `into_builder` adds to what the set says of a scope rather than replacing it, and what of a `.tmPreferences` cannot be read is in `warnings()` rather than on stderr
- `find_syntax_by_first_line` passes over a pattern the engine cannot compile rather than panicking, and `find_syntax_for_file` reads a first line that is not UTF-8
- A version 1 syntax that leaves its `main` by a `set`, where a version 2 host's `embed_scope` stands in for its scope, no longer takes the host's root scope with it: Rails HTML after Ruby's `__END__`
- A `fail` rewinds as far as 4096 lines rather than 128, which Sublime Text does not stop at whatever its documentation says; `ParseState::rewind_lines` sets how far
- A file's syntax is looked for by its whole name, then by what follows each of its dots, in the case it is written in first, as in Sublime Text: `a.css.erb` is CSS (Rails) and `main.C` is C++. `SyntaxSet::find_syntax_by_file_name` asks for a name alone
- `extends` with several parents merges what each syntax of the lineage declares itself, child, first parent, second parent and base: every `meta_prepend` and `meta_append` met on the way applies, and the first parent has a variable or a context two of them declare. A meta key both sides give is the later rule's, and `main` keeps its parent's `meta_content_scope`
- An inline context of a parent is no longer replaced by the child's where a context is prepended or appended to
- `Packages/A/B.sublime-syntax` in a `push`, `set`, `embed` or `include` finds that file, whatever its `name`, and `ContextReference::File`'s `name` is the path as written
- What is embedded and pops before its `escape` leaves nothing to match until that, rather than the rules of what embeds it
- A branch point that runs out keeps the scopes of what it matched, and may match again right after it; one that failed while an earlier line was read again left the scopes of the alternative given up on for the rest of the file
- Lines are read again at most a few hundred times for one line: a definition whose replays asked for more replays never ended, and took all memory
- A `pop` with a `push`, `embed` or `branch`, or `pop: 2` with a `set`, out of a context with `clear_scopes` no longer takes a scope of the context under it, the file's own included
- `pop: 0` takes no scopes away
- A syntax added through `SyntaxSet::into_builder` that extends several, or a hidden base with patterns only its child completes, gets what one build of them all gives it
- The prefilter reads `[]-k]` and `[\--x]` as the engine does, and a search that ends before the text does finds nothing starting there
- `pop: N` past the bottom of the stack leaves the file's scope; with an `embed` it panicked
- `main` named by a rule of a syntax entered from another brings that syntax's scope, and a file's first `main` keeps its `meta_scope`
- The trigger of a version 1 `pop: N` with a `push` keeps the `meta_content_scope` it is in, and a version 1 escape in a file's `main` the file's scope
- The `extensions` of an `X.sublime-settings` beside the definitions claim files for `X` before any `file_extensions`: `.h` is C++
- A capture's number may be in quotes; `[[:space:]]`, `[[:blank:]]`, `[[:word:]]`, `[[:cntrl:]]` and `[[:punct:]]` match past ASCII on fancy-regex, and `$` in a `first_line_match` before the newline
- A backreference to a group the pattern does not have, in a rule that is not a `pop` or an `escape`, is a mistake found on loading; every line that reached the rule failed with an error
- A mistake Sublime Text refuses a definition for costs only the rule it is in, with a warning in `SyntaxSet::warnings` or from the new `SyntaxDefinition::load_with_warnings`: a pattern that does not compile, which `load_from_str` still refuses, a context, variable or branch point there is not, an empty `meta_scope` or context, a `clear_scopes` of nothing, an `embed` with no `escape`, an item that is no rule, a child of another version than its parent
- `syntest` runs the scope assertions of a file with options in its header, such as `reindent`, rather than skipping it
- A panic inside `with_scope_repo` no longer makes every later use of a scope panic
- `as_latex_escaped` of no runs is empty rather than a lone `}`

### Improvements

- Implement sublime-syntax Build 4075 features: `extends` (single and multiple inheritance), `meta_prepend`/`meta_append`, `apply_prototype`, `version: 2`, and `first_line_match` variable resolution [#610] [#612]
- Implement `branch_point`/`branch`/`fail` backtracking with cross-line replay support [#614]
- Implement native `embed`/`escape` support, fixing cases where embedded context patterns could consume escape characters first [#615]
- Gracefully skip syntax files that fail to load and hide syntaxes with unresolved `extends` parents [#610]
- Add `warnings()` API on `SyntaxSetBuilder` and `SyntaxSet` to replace `eprintln!` warnings with programmatic access [#619]
- Add `ParseState::parse_line_with_limit` and `ParseState::parse_line_with_timeout`, which return an error instead of continuing once a line has taken more than the given number of tokens or time [#202]
- Add `ParseState::is_equivalent_to`, which tells whether two states will parse further input identically regardless of how many lines each has consumed [#731]
- Add `ParseState::is_inert`, which tells that no further line can change a state or have any operations, so a cache of states by line can skip to any later one
- Add `SyntaxSet::forget_contexts`, `SyntaxSet::forget_all_contexts` and `SyntaxSet::is_materialized`, so a long-running process can drop the unpacked contexts and compiled regexes of syntaxes it no longer uses
- Pass every syntax test in `testdata/Packages`, bumped to v4206-2, on both regex engines: 414 failing columns and eight panics before. Fixes [#59] and [#631] [#705]
- Fix the parser's `branch`/`fail` and cross-line replay, `extends` and prototypes, `pop: N` combined with `set`, `push`, `branch` or `embed`, the order of `clear_scopes`, `embed`/`escape`, and the `version: 1` behaviours [#705]
- Fix hangs on Perl POD sections ([#650]), non-consuming multi-context `push` and `set` ([#656], [#712]) and include cycles ([#709]) [#705]
- Fix panics in cross-line branch replay ([#721]) [#705]
- Scope selectors support `&` and parentheses ([#36]) [#705]
- Read `unIndentedLinePattern`, `indentSquareBrackets`, `preserveIndent` and `indentOnPaste` from `.tmPreferences` [#705]
- Refuse at load what used to panic later: a `first_line_match` that does not compile, an `extends` child whose regexes do not compile, and a refused `extends` (as [#564] asked) [#705]
- Skip a regex search when the literals every match must begin with are not on the line [#705]
- A pattern whose every match holds a literal after characters that cannot include it, such as `(?=\w+\s*=\s*function)`, is tried only in the run of those characters before each place the literal is
- Parse long lines in linear time, and add `ParseState::parse_line_pausable` to parse a line a slice at a time [#705]
- `ParseState::parse_line_pausable` hands its `pause` how far the line is settled, and `ParseState::paused_line` gives the ops of that part, so a caller can colour a long line only as far as it is shown
- `ParseState::parse_line_packed` is `parse_line_pausable` with the ops packed (`LineOps`): a line of a megabyte comes to a million of them, at thirty-two bytes each as a list
- Add `dumps::dump_uncompressed_to_writer` [#705]
- Load the syntax set faster: lazy contexts are read as bytes ([#719]) and the search cache hashes a pointer with one multiply ([#720]) [#705]
- `syntest`: an assertion past the end of a line applies to the next line ([#175], [#654]), only a line that is nothing but an assertion is one ([#674]), and the tail of a shebang header is the closing testtoken ([#678]) [#705]
- Pops that cannot move the parser stop instead of looping; an empty `branch` list and a negative `pop` are load errors [#725]
- Reject metadata whose indent pattern does not compile, and skip a comment marker that is not a string instead of panicking [#726]
- `dump_to_file` returns the error from flushing a compressed dump [#727]
- `ScopeStack::does_match` on an empty stack returns a score instead of panicking [#729]
- Expand three-digit theme colours (`#abc` is `#aabbcc`) [#723]
- `fancy-regex` searches in seek mode [#714]
- Keep the parser's per-line search cache, and the match regions in it, from one line to the next instead of allocating and freeing them on every line
- Search for an `embed`'s `escape` once per match instead of once per token, so lines inside embedded code parse faster [#735]
- The search cache files each context's patterns side by side rather than hashing every pattern, passes over a pattern whose last answer cannot beat the best match so far without reading it, and lends the best match out of the cache rather than copying each candidate's region ([#718])
- A search an `embed`'s `escape` cut short is cached, under the cut it was made in: minified HTML with inline scripts parses about a quarter faster
- A pattern with backreferences is compiled once while the captures it refers to stay the same, not once per token
- A pattern that is only a literal, such as `\(`, `;` or `(?=\))`, is answered by its prefilter without running the engine
- So are the empty pattern and a lookahead for one character of a class, such as the `(?=\S)` most contexts of Sublime's definitions end on, up to a line's first character past ASCII
- Building a set takes about a third less time, for a dump a fortieth larger: contexts are compressed at zlib's default level rather than its best
- What characters a line holds is worked out once, and a pattern whose every match needs one it does not have is passed over without being read: parsing takes about a fifth fewer cycles
- A highlighter asks a theme's selectors of more than one scope again only when a scope one of them names is pushed: highlighting with Solarized takes a third of the time
- `SyntaxDefinition::load_from_str` no longer holds the scope repository while it compiles patterns, so definitions load in parallel
- The lines kept for a `fail` to read again are those since the oldest branch still open, not since there was last none; `HighlightLines::highlight_line_final` hands lines back as soon
- A run of patterns looks its context up only when one of them has to be read, and a version 2 `push`, `set` or `branch` builds no throwaway list or pattern
- Ferroni is built without its default `dfa-prefilter`, which only its `RegSet` and scanner read, so the automata it builds there are not compiled in
- Of two theme rules that score the same, the later wins in `Highlighter`, as it already did in `style_mod_for_stack` and as Sublime Text does: the first won when both were one scope, and a one-scope rule beat a selector with an exclusion whichever came later
- Add `SelectorIndex`, the selectors of a list of rules filed by first atom, and `SelectorIndex::matching`, every rule a stack matches in the order to apply them; `Highlighter` files its theme through it, and `style_mod_for_stack` is about two thirds faster
- A `.tmTheme` reads the font styles `stippled_underline`, `squiggly_underline` and `glow` (new `FontStyle` flags), colours written as CSS (`rgb()`, `hsl()`, a name, `#rgba`) and a rule's `selectionForeground`; a rule or setting it cannot read is named in `Theme::warnings` instead of dropped in silence
- `.tmPreferences` comment markers are read as Sublime Text's `comment.py` reads them: suffixes `_1` to `_9` as well as `_2` and `_3`, an empty start is no comment, and an empty end makes a line comment; add `ScopedMetadata::line_comment_disables_indent`, the `TM_COMMENT_DISABLE_INDENT` beside the line comment given
- Ferroni's compiled program is boxed, so the slot a pattern holds for the variant it never searches with is a pointer, and each syntax's unpacking state is boxed, so a set that is only loaded is smaller
- A syntax unpacks each context when a parse first reaches it, so first colours come sooner; `SyntaxSet::materialize` unpacks the rest
- A merge into a built set (`into_builder`, `add_from_folder`, `build`) unpacks, links and compresses again only the syntaxes it changes [#562]
- Hold less memory per unpacked syntax: each distinct pattern string is compiled once and shared, and patterns, rules and context ids are smaller
- Prefilter more patterns: on the part before a first lookaround, on what every match ends with, on a widened reading of a pattern `regex-syntax` cannot parse, and, for the searches that rule an empty match out, on the other literals of a pattern with an empty alternative; several literals are searched with SIMD, a prefiltered search starts at its first literal, and a set of too many literals is cut shorter rather than dropped
- A pattern that ignores case is read for its literals with case kept, and each reading of a pattern is parsed once: a language's first colours no longer wait on long case-insensitive keyword lists
- The prefilter reads `\<` and `\>` as the literal brackets Oniguruma reads, not as word boundaries
- A `\xHH` above `\x7f` is the code point, as Sublime Text reads it: Batch File's `\xFF` delimiter and Vue Component's C1 controls match, where Oniguruma read a byte
- Add `SyntaxSet::warm` and `Regex::compile_for`, which unpack a syntax and compile its patterns, the escapes of its embeds among them, ahead of use, so a caller that knows a syntax is coming can pay for its first colours from another thread
- The prefilter folds case as Oniguruma does (`(?i)ss` matches `ß`), and a cloned `ParseState` keeps its search cache's line numbering
- A pushed scope's style reads only the theme selectors filed under its first atom
- A matched rule runs its own operation instead of a clone of it
- Free-spacing patterns lose their comments and indentation at load [#481]
- A pattern is compiled once to validate it, not once per place it appears
- An isolated inline flag stops at the alternation, as Sublime Text reads it: `ab(?i)c|def` is `ab(?i:c)|(?i:def)`
- A scope selector that is only an exclusion matches what it does not exclude, as Sublime Text does
- A child's `first_line_match` reads the variables it inherits through `extends`
- A pattern the engine cannot compile, reached by a search, is `ParsingError::RegexCompile` rather than a panic [#564]
- A context whose packed bytes are damaged is `ParsingError::CorruptLazyContexts` wherever a parse first reaches it, not a panic
- `HighlightLines` and `ClassedHTMLGenerator` apply the corrections a cross-line `fail` sends back in `ParseLineOutput::replayed`: they dropped them, and drew the lines after a revised one from the reading the parser had abandoned
- Add `HighlightLines::highlight_line_final` and `HighlightLines::finish`, which hand back each line as a `FinalLine` only once no later line can change it ([#617])
- Scope selectors read `>`, Sublime Text's child operator: `meta.block > keyword` is a `keyword` directly inside a `meta.block` ([#647])
- A selector path that can match a stack more than one way scores the deepest way, as Sublime Text does: `source string` on `source.html source.js string` counts `source.js`
- A selector is read from the left as Sublime Text reads it: reading stops at the first thing that is not an operator where one is expected, and a group cut short matches nothing — `(a) b` is `(a)`, and `(a` matches no stack
- A pattern that spells surrogate code points, which no text holds, loads with fancy-regex too: an item made only of them becomes `\p{Cs}`, and a range reaching into them stops at their edge ([#607])
- A hidden syntax is loaded without compiling its patterns alone, as a child of `extends` is: a base naming variables only the syntax extending it defines loads, its child colours, and it is not warned about ([#607])
- Add `SyntaxSet::from_uncompressed_static`, which reads a dump in static memory without copying its packed contexts; `load_defaults_newlines` uses it
- Dumps are compressed and read with flate2's `zlib-rs` backend instead of `miniz_oxide`: a syntax opens about a third faster and the bundled dumps are 2% smaller
- `ParseState`, and the highlighters holding one, are `Send` and `Sync` on every engine ([#297])
- Add `SyntaxSetBuilder::remove`, which reaches the syntaxes of a set taken back by `into_builder` and keeps `path_syntaxes` right ([#321], [#322])
- Building the parser with no regex engine fails with an error naming the engines ([#291], [#710])
- Add a third regex engine, `regex-ferroni`, and `default-ferroni`, the default set with it: [Ferroni](https://crates.io/crates/ferroni), Oniguruma ported to Rust, given Oniguruma's own syntax; it reads the same scope operations as Oniguruma on every file of the test corpus
- Add `ignore_bad_patterns` on `ParseState`, `HighlightLines` and `ClassedHTMLGenerator`: a pattern the regex engine cannot compile matches nothing, and the line's `warnings` name it, instead of the line failing ([#564])
- `css_for_theme_with_class_style` skips empty selectors, so a theme scope with a trailing comma no longer produces an invalid CSS rule [#738]

### Dependencies

- Update `fancy-regex` to `0.21`, which compiles regexes faster and parses faster
- Update `yaml-rust2` to `0.13` ([#609])
- `regex-onig`, `regex-fancy` and `regex-ferroni` enable `parsing`, which they cannot build without
- Add `ferroni` 2.9 as an optional dependency, behind `regex-ferroni`
- Add `csscolorparser` 0.9 as an optional dependency, behind `plist-load`, for theme colours written as CSS
- Replace `bincode` with `serde-wincode`; dumps already on disk still load. Fixes [#606] and [#623] ([#694], [#705])
- Require `plist` 1.11, which reads a CDATA section as its text ([#703], [#705])
- Drop `fnv` [#705]
- Raise the floors to versions syntect builds with: `regex-syntax` 0.8.5, `serde` and `serde_derive` 1.0.228, `serde_json` 1.0.70; CI checks the library at its direct minimal versions ([#446])

### Docs

- Document the regex feature a parser documentation build needs [#730]
- Every public function that returns a `Result` says when it fails, and CI denies `clippy::missing_errors_doc` ([#440])
- `MIGRATION.md` says what moving from 5.3 asks of a program ([#622])
- `ASSETS.md` says where each bundled syntax and theme comes from, and under which licence ([#301])
- Remove the codecov badge and config: no job uploads coverage ([#496])
- `parse_line` and `highlight_line` say a line keeps its `\n`

## [Version 5.3.0](https://github.com/trishume/syntect/compare/v5.2.0...v5.3.0)

### Improvements

- Add `HighlightLines::from_state()` constructor [#569]

### Fixes

- Ignore UTF-8 BOM on syntax detection [#530]
- Escape CSS class names [#539]
- Avoid an infinite loop when a syntax definition continually pushes contexts without consuming any input [#597]
- Return an error when a syntax definition contains an unescaped trailing backslash instead of panicking at runtime [#548]

### Dependencies

- Replace `bitflags` with a manual implementation [#590]
- Update `public-api` to work with new lockfile versions [#591]
- Update `thiserror` to v2 [#594]
- Update `fancy-regex` to `0.16.2` [#596]
- Bump `rust_onig` version to avoid build failures on newer GCC versions [#584]

## Docs

- Add various projects to the README showcase:
  - `BugStalker` [#533]
  - `Yazi` [#543]
  - `bingus-blog` [#534]
  - `CodeSnap.nvim` [#553]
  - `television` [#571]
  - `code-to-pdf` [#579]
  - `Comrak` [#581]
- Deprecate `syntect::parsing::SCOPE_REPO` for removal [#580]

### Other

- Format with `rustfmt` [#528]
- Bump nightly toolchain version to fix a test build failure [#542]
- Remove unused import in yaml load test [#531]
- Use `BufWriter` to improve unoptimized serialization perf [#554]
- Commit `Cargo.lock` to avoid flaky CI issues [#567]
- Switch from `expect-test` to `insta` [#568] then later to `public-api`'s `snapshot-testing` support [#595]
- Speed up unittest runtime [#577] [#598]
- Fix new clippy lints [#585]
- Use `cargo-hack` to check many different features in CI [#593]

[#36]: https://github.com/trishume/syntect/issues/36
[#59]: https://github.com/trishume/syntect/issues/59
[#175]: https://github.com/trishume/syntect/issues/175
[#202]: https://github.com/trishume/syntect/issues/202
[#248]: https://github.com/trishume/syntect/issues/248
[#291]: https://github.com/trishume/syntect/issues/291
[#297]: https://github.com/trishume/syntect/issues/297
[#301]: https://github.com/trishume/syntect/issues/301
[#321]: https://github.com/trishume/syntect/issues/321
[#322]: https://github.com/trishume/syntect/pull/322
[#394]: https://github.com/trishume/syntect/issues/394
[#432]: https://github.com/trishume/syntect/pull/432
[#440]: https://github.com/trishume/syntect/issues/440
[#446]: https://github.com/trishume/syntect/issues/446
[#449]: https://github.com/trishume/syntect/issues/449
[#468]: https://github.com/trishume/syntect/issues/468
[#481]: https://github.com/trishume/syntect/issues/481
[#496]: https://github.com/trishume/syntect/issues/496
[#512]: https://github.com/trishume/syntect/issues/512
[#515]: https://github.com/trishume/syntect/issues/515
[#528]: https://github.com/trishume/syntect/pull/528
[#530]: https://github.com/trishume/syntect/pull/530
[#531]: https://github.com/trishume/syntect/pull/531
[#533]: https://github.com/trishume/syntect/pull/533
[#534]: https://github.com/trishume/syntect/pull/534
[#539]: https://github.com/trishume/syntect/pull/539
[#540]: https://github.com/trishume/syntect/pull/540
[#541]: https://github.com/trishume/syntect/issues/541
[#542]: https://github.com/trishume/syntect/pull/542
[#543]: https://github.com/trishume/syntect/pull/543
[#548]: https://github.com/trishume/syntect/pull/548
[#553]: https://github.com/trishume/syntect/pull/553
[#554]: https://github.com/trishume/syntect/pull/554
[#562]: https://github.com/trishume/syntect/issues/562
[#564]: https://github.com/trishume/syntect/pull/564
[#567]: https://github.com/trishume/syntect/pull/567
[#568]: https://github.com/trishume/syntect/pull/568
[#569]: https://github.com/trishume/syntect/pull/569
[#571]: https://github.com/trishume/syntect/pull/571
[#575]: https://github.com/trishume/syntect/issues/575
[#576]: https://github.com/trishume/syntect/pull/576
[#577]: https://github.com/trishume/syntect/pull/577
[#579]: https://github.com/trishume/syntect/pull/579
[#580]: https://github.com/trishume/syntect/pull/580
[#581]: https://github.com/trishume/syntect/pull/581
[#584]: https://github.com/trishume/syntect/pull/584
[#585]: https://github.com/trishume/syntect/pull/585
[#590]: https://github.com/trishume/syntect/pull/590
[#591]: https://github.com/trishume/syntect/pull/591
[#593]: https://github.com/trishume/syntect/pull/593
[#594]: https://github.com/trishume/syntect/pull/594
[#595]: https://github.com/trishume/syntect/pull/595
[#596]: https://github.com/trishume/syntect/pull/596
[#597]: https://github.com/trishume/syntect/pull/597
[#598]: https://github.com/trishume/syntect/pull/598
[#606]: https://github.com/trishume/syntect/issues/606
[#607]: https://github.com/trishume/syntect/issues/607
[#609]: https://github.com/trishume/syntect/pull/609
[#610]: https://github.com/trishume/syntect/pull/610
[#612]: https://github.com/trishume/syntect/pull/612
[#614]: https://github.com/trishume/syntect/pull/614
[#615]: https://github.com/trishume/syntect/pull/615
[#617]: https://github.com/trishume/syntect/issues/617
[#619]: https://github.com/trishume/syntect/issues/619
[#622]: https://github.com/trishume/syntect/issues/622
[#623]: https://github.com/trishume/syntect/issues/623
[#626]: https://github.com/trishume/syntect/issues/626
[#631]: https://github.com/trishume/syntect/issues/631
[#647]: https://github.com/trishume/syntect/issues/647
[#648]: https://github.com/trishume/syntect/pull/648
[#650]: https://github.com/trishume/syntect/issues/650
[#654]: https://github.com/trishume/syntect/pull/654
[#655]: https://github.com/trishume/syntect/pull/655
[#656]: https://github.com/trishume/syntect/issues/656
[#670]: https://github.com/trishume/syntect/pull/670
[#674]: https://github.com/trishume/syntect/pull/674
[#678]: https://github.com/trishume/syntect/pull/678
[#687]: https://github.com/trishume/syntect/pull/687
[#694]: https://github.com/trishume/syntect/pull/694
[#703]: https://github.com/trishume/syntect/pull/703
[#705]: https://github.com/trishume/syntect/pull/705
[#706]: https://github.com/trishume/syntect/pull/706
[#709]: https://github.com/trishume/syntect/pull/709
[#710]: https://github.com/trishume/syntect/issues/710
[#712]: https://github.com/trishume/syntect/issues/712
[#714]: https://github.com/trishume/syntect/pull/714
[#718]: https://github.com/trishume/syntect/issues/718
[#719]: https://github.com/trishume/syntect/pull/719
[#720]: https://github.com/trishume/syntect/pull/720
[#721]: https://github.com/trishume/syntect/issues/721
[#723]: https://github.com/trishume/syntect/pull/723
[#725]: https://github.com/trishume/syntect/pull/725
[#726]: https://github.com/trishume/syntect/pull/726
[#727]: https://github.com/trishume/syntect/pull/727
[#729]: https://github.com/trishume/syntect/pull/729
[#730]: https://github.com/trishume/syntect/pull/730
[#731]: https://github.com/trishume/syntect/pull/731
[#735]: https://github.com/trishume/syntect/pull/735
[#738]: https://github.com/trishume/syntect/pull/738

## [Version 5.2.0](https://github.com/trishume/syntect/compare/v5.1.0...v5.2.0) (2024-02-07)

### Improvements

- Eliminate syntect library's dependency on serde's "derive" feature. Increases build parallelism.
- Add parsing of gutterSettings.

### Dependencies

- Update `regex-syntax` to 0.8.

## [Version 5.1.0](https://github.com/trishume/syntect/compare/v5.0.0...v5.1.0) (2023-08-01)

### Improvements

- Fix how `syntect::util::split_at()` handles multi-byte characters
- Allow case insensitive search for .tmtheme paths
- impl `PartialEq` for `Theme`

### Dependencies

- Upgrade `fancy-regex` to 0.11
- Upgrade `regex-syntax` to 0.7
- Replace `lazy_static` with `once_cell`

### Other

- Change MSRV policy to "last three stable versions"
- Make `Debug` impl of `syntect::highlighting::Color` less verbose

## [Version 5.0.0](https://github.com/trishume/syntect/compare/v4.6.0...v5.0.0) (2022-05-03)

Breaking changes

- Lazy-load syntaxes to significantly improve startup time. This changes the binary format of syntax dump files.
- Remove `ContextId::new()` from public API to support lazy-loading of syntaxes
- Rename `HighlightLines::highlight()` to `HighlightLines::highlight_line()` to make it clear that the function takes one line at a time
- Make `plist` dependency (used for loading themes) optional via new `plist-load` feature
- Remove obsolete `dump-load-rs` and `dump-create-rs` features that has been identical to `dump-load` and `dump-create` for two years
- Remove deprecated items `ThemeSettings::highlight_foreground`, `ThemeSettings::selection_background`, `ClassedHTMLGenerator::new`, `ClassedHTMLGenerator::parse_html_for_line`, `html::css_for_theme`, `html::tokens_to_classed_html` and `html::tokens_to_classed_spans`
- Mark all error enums as `#[non_exhaustive]`
- These functions have been changed to return a `Result` to allow propagation of errors:
  - `html::ClassedHTMLGenerator::parse_html_for_line_which_includes_newline`
  - `html::append_highlighted_html_for_styled_line`
  - `html::css_for_theme_with_class_style`
  - `html::highlighted_html_for_string`
  - `html::line_tokens_to_classed_spans`
  - `html::styled_line_to_highlighted_html`
  - `parsing::ParseState::parse_line`
  - `parsing::ScopeStack::apply`
  - `parsing::ScopeStack::apply_with_hook`
  - `parsing::syntax_definition::Context::match_at`
  - `parsing::syntax_definition::ContextReference::id`
  - `parsing::syntax_definition::ContextReference::resolve`

Other changes

- Fall back to `Plain Text` if a referenced syntax is missing
- Add support for `hidden_file_extensions` key in syntaxes.
- Implement `Error` and `Display` for all error enums by using `thiserror`
- Replace `lazycell` with `once_cell` to fix crash on lazy initialization
- Add `ScopeRangeIterator`
- Add CI check for Minimum Supported Rust Version. This is currently Rust 1.53.
- Make looking up a syntax by extension use case-insensitive comparison
- Make `from_dump_file()` ~15% faster
- Blend alpha value on converting colors to ANSI color sequences
- Fix sample code in documentation to avoid double newlines
- Fix lots of build warnings and lints
- Add Criterion benchmarks for a whole syntect pipeline and for `from_dump_file()`

## [Version 4.7.1](https://github.com/trishume/syntect/compare/v4.7.0...v4.7.1) (2022-01-03)

This version was yanked from crates.io due to a semver violation issue.

## [Version 4.7.0](https://github.com/trishume/syntect/compare/v4.6.0...v4.7.0) (2021-12-25)

This version was yanked from crates.io due to a semver violation issue.

## [Version 4.6.0](https://github.com/trishume/syntect/compare/v4.5.0...v4.6.0) (2021-08-01)

- Add `html::line_tokens_to_classed_spans` to also take a mutable ScopeStack, deprecate `tokens_to_classed_spans`, to avoid panics and incorrect highlighting.
- Derive Hash for Color and Style
- Add `find_unlinked_contexts` to `SyntaxSet`
- Add `syntaxes` method to `SyntaxSetBuilder`
- Bump `fancy-regex` to v0.7 and `yaml-rust` to v0.4.5

## [Version 4.5.0](https://github.com/trishume/syntect/compare/v4.4.0...v4.5.0) (2020-12-09)

- Added a new function for producing classed HTML which handles newlines correctly and deprecated old one. [#307](https://github.com/trishume/syntect/pull/307)

## [Version 4.4.0](https://github.com/trishume/syntect/compare/v4.3.0...v4.4.0) (2020-08-19)

- Errors are now `Send + Sync + 'static` [#304](https://github.com/trishume/syntect/pull/304)

## [Version 4.3.0](https://github.com/trishume/syntect/compare/v4.2.0...v4.3.0) (2020-08-01)

- Fixes unnecesary dependency of the `html` feature on the `assets` feature. [#300](https://github.com/trishume/syntect/pull/300)
- Adds ability to add prefixes to `html` module CSS class names. [#296](https://github.com/trishume/syntect/pull/296)

## [Version 4.2.0](https://github.com/trishume/syntect/compare/v4.1.1...v4.2.0) (2020-04-20)

- Updates to new versions of `onig` and `plist`. The new `onig` version doesn't require `bindgen` thus making compilation easier. [#293](https://github.com/trishume/syntect/pull/293)

## [Version 4.1.1](https://github.com/trishume/syntect/compare/v4.1.0...v4.1.1) (2020-04-20)

- Properly handle backreferences in included contexts [#288](https://github.com/trishume/syntect/pull/288)

## [Version 4.1.0](https://github.com/trishume/syntect/compare/v4.0.0...v4.1.0) (2020-03-30)

- Make sure errors implement `Send` [#285](https://github.com/trishume/syntect/pull/285)
- Fix errors to not use the deprecated `description()` [#286](https://github.com/trishume/syntect/pull/286)

Thanks @sharkdp for the bug fixes! Bumping second part of semver since `Send` is adding functionality (back).

## [Version 4.0.0](https://github.com/trishume/syntect/compare/v3.3.0...v4.0.0) (2020-03-29)

### Headline feature: pure-Rust `fancy-regex` engine option

Users can now opt in to a pure-Rust regex engine using Cargo features, making
compilation easier in general. People experiencing difficulty compiling for
Windows and Wasm should try switching to `fancy-regex`. Note this currently
approximately halves highlighting speed.

See the Readme and [#270](https://github.com/trishume/syntect/pull/270) for details.
Thanks to @robinst for implementing this!

### Other changes

- Ability to generate CSS for a theme for use with classed HTML generation (won't always be correct) [#274](https://github.com/trishume/syntect/pull/274/files)
- Don't generate empty spans in classed HTML [#276](https://github.com/trishume/syntect/pull/276)
- Miscellaneous dependency bumps and cleanup

### Breaking changes and upgrading

Upgrading should cause no errors for nearly all users. Users using more unusual APIs may have a small amount of tweaking to do.

- If you use `default-features = false` you may need to update your features to choose a regex engine
- A bunch of technically public APIs that I don't know if anyone uses changed due to the regex engine refactor, common uses shouldn't break

## [Version 3.3.0](https://github.com/trishume/syntect/compare/v3.2.1...v3.3.0) (2019-09-22)

> Bug fixes and new utilities

- Fixes multiple bugs
- Add RangedHighlightIterator
- Add `as_latex_escaped` util

## [Version 3.2.1](https://github.com/trishume/syntect/compare/v3.2.0...v3.2.1) (2019-08-10)

- Bump onig dependency
- inconsequential patches

## [Version 3.2.0](https://github.com/trishume/syntect/compare/v3.1.0...v3.2.0) (2019-03-09)

- Actually make `tokens_to_classed_spans` public like intended

## [Version 3.1.0](https://github.com/trishume/syntect/compare/v3.0.2...v3.1.0) (2019-02-24)

> Metadata and new classed HTML generation

- Add support for loading metadata ([#223](https://github.com/trishume/syntect/pull/223) [#225](https://github.com/trishume/syntect/pull/225) [#230](https://github.com/trishume/syntect/pull/230))
- Improve support for generating classed HTML and fix a bug, old function is deprecated because it's impossible to use correctly ([#235](https://github.com/trishume/syntect/pull/235))
- Update `plist` to `v0.4` and `pretty_assertions` to `v0.6` ([#232](https://github.com/trishume/syntect/pull/232) [#236](https://github.com/trishume/syntect/pull/236))

## [Version 3.0.2](https://github.com/trishume/syntect/compare/v3.0.1...v3.0.2) (2018-11-11)

> Bug fixes

- Fix application of multiple `with_prototype`s ([#220](https://github.com/trishume/syntect/pull/220), fixes [#160](https://github.com/trishume/syntect/issues/160), [#178](https://github.com/trishume/syntect/issues/178), ASP highlighting)
- Fix prototype marking logic ([#221](https://github.com/trishume/syntect/pull/221), fixes [#219](https://github.com/trishume/syntect/issues/219))

## [Version 3.0.1](https://github.com/trishume/syntect/compare/v3.0.0...v3.0.1) (2018-10-16)

> Minor bug fixes

- Fix a bug with syntaxes that used captures in lookarounds ([#176](https://github.com/trishume/syntect/issues/176) [#215](https://github.com/trishume/syntect/pull/215))
- Fix the precedence order of syntaxes to match Sublime ([#217](https://github.com/trishume/syntect/pull/217) [#216](https://github.com/trishume/syntect/pull/216))

## [Version 3.0.0](https://github.com/trishume/syntect/compare/v2.1.0...v3.0.0) (2018-10-09)

> Breaking changes and major new features

This is a major release with multiple breaking API changes, although upgrading shouldn't be too difficult. It fixes bugs and comes with some nice new features.

### Breaking changes and upgrading

- The `SyntaxSet` API has been revamped to use a builder and an arena of contexts. See [example usage](https://github.com/trishume/syntect/blob/51208d35a6d98c07468fbe044d5c6f37eb129205/examples/gendata.rs#L25-L28).
- Many functions now need to be passed the `SyntaxSet` that goes with the rest of their arguments because of this new arena.
- Filename added to `LoadingError::ParseSyntax`
- Many functions in the `html` module now take the `newlines` version of syntaxes.
  - These methods have also been renamed, partially so that code that needs updating doesn't break without a compile error.
  - The HTML they output also treats newlines slightly differently and I think more correctly but uglier when you look at the HTML.

#### Breaking rename upgrade guide

- `SyntaxSet::add_syntax -> SyntaxSetBuilder::add`
- `SyntaxSet::load_syntaxes -> SyntaxSetBuilder::add_from_folder`
- `SyntaxSet::load_plain_text_syntax -> SyntaxSetBuilder::add_plain_text_syntax`
- `html::highlighted_snippet_for_string -> html::highlighted_html_for_string`: also change to `newlines` `SyntaxSet`
- `html::highlighted_snippet_for_file -> html::highlighted_html_for_file`: also change to `newlines` `SyntaxSet`
- `html::styles_to_coloured_html -> html::styled_line_to_highlighted_html`: also change to `newlines` `SyntaxSet`
- `html::start_coloured_html_snippet -> html::start_highlighted_html_snippet`: return type also changed

### Major changes and new features

- Use arena for contexts ([#182](https://github.com/trishume/syntect/pull/182) [#186](https://github.com/trishume/syntect/pull/186) [#187](https://github.com/trishume/syntect/pull/187) [#190](https://github.com/trishume/syntect/pull/190) [#195](https://github.com/trishume/syntect/pull/195)): This makes the code cleaner, enables use of syntaxes from multiple threads, and prevents accidental misuse.
  - This involves a new `SyntaxSetBuilder` API for constructing new `SyntaxSet`s
  - See the revamped [parsyncat example](https://github.com/trishume/syntect/blob/51208d35a6d98c07468fbe044d5c6f37eb129205/examples/parsyncat.rs).
- Encourage use of newlines ([#197](https://github.com/trishume/syntect/pull/197) [#207](https://github.com/trishume/syntect/pull/207) [#196](https://github.com/trishume/syntect/issues/196)): The `nonewlines` mode is often buggy so we made it easier to use the `newlines` mode.
  - Added a `LinesWithEndings` utility for iterating over the lines of a string with `\n` characters.
  - Reengineer the `html` module to use `newlines` syntaxes.
- Add helpers for modifying highlighted lines ([#198](https://github.com/trishume/syntect/pull/198)): For use cases like highlighting a piece of text in a blog code snippet or debugger. This allows you to reach into the highlighted spans and add styles.
  - Check out `split_at` and `modify_range` in the `util` module.
- New `ThemeSet::add_from_folder` function ([#200](https://github.com/trishume/syntect/pull/200)): For modifying existing theme sets.

### Bug Fixes

- Improve nonewlines regex rewriting: [#212](https://github.com/trishume/syntect/pull/212) [#211](https://github.com/trishume/syntect/issues/211)
- Reengineer theme application to match Sublime: [#209](https://github.com/trishume/syntect/pull/209)
- Also mark contexts referenced by name as "no prototype" (same as ST): [#180](https://github.com/trishume/syntect/pull/180)
- keep with_prototype when switching contexts with `set`: [#177](https://github.com/trishume/syntect/pull/177) [#166](https://github.com/trishume/syntect/pull/166)
- Fix unused import warning: [#174](https://github.com/trishume/syntect/pull/174)
- Ignore trailing dots in selectors: [#173](https://github.com/trishume/syntect/pull/173)
- Fix `embed` to not include prototypes: [#172](https://github.com/trishume/syntect/pull/172) [#160](https://github.com/trishume/syntect/issues/160)

### Upgraded dependencies

- plist: `0.2 -> 0.3`
- regex: `0.2 -> 1.0`
- onig: `3.2.1 -> 4.1`

## [Version 2.1.0](https://github.com/trishume/syntect/compare/v2.0.1...v2.1.0) (2018-05-31)

> Regex checking and plain file names

* Check regexes compile upon loading from YAML (There's technically a small breaking change here if you match on the previously unused regex error, but I don't think anyone does)
* Can detect the correct syntax on full file names like `CMakeLists.txt`
* Make `nonewlines` mode marginally less buggy (still prefer using `newlines` mode)
* Better error types
* Better examples and tests

## [Version 2.0.1](https://github.com/trishume/syntect/compare/v2.0.0...v2.0.1) (2018-04-28)

> More robust parsing

* Parsing now abandons a regex after reaching a recursion depth limit instead of taking forever
* Loop detection better matches Sublime Text
* Parsing is faster!
* Dependency upgrades
* Other minor tweaks

Thanks to [@robinst](https://github.com/ronbinst) for the headline features of this release!

## [Version 2.0.0](https://github.com/trishume/syntect/compare/v1.8.2...v2.0.0) (2018-01-02)

> Breaking Changes and New Stuff

### Breaking changes

* The `static-onig` feature was removed, static linking is now the default
* Font styles and color constants now use associated consts because of bitflags upgrade
* `SyntaxDefinition::load_from_str` now has an extra parameter

### Other notable changes

* Support for new `embed` syntax, see [#124](https://github.com/trishume/syntect/issues/124)
* Updates to many dependencies
* Updated dumps
* More compact HTML output

## [Version 1.8.2](https://github.com/trishume/syntect/compare/v1.8.0...v1.8.2) (2017-11-11)

> New Inspired GitHub and libonig

## [Version 1.8.0](https://github.com/trishume/syntect/compare/v1.7.3...v1.8.0) (2017-10-14)

> Update bitflags & packages

This release changes how the constants for `FontStyle` and `Color`, relying on the new associated consts feature in `Rust 1.20`. The old constants are still available but are deprecated and will be removed in `v2.0`.

Packages were also updated to newer versions.

## [Version 1.7.3](https://github.com/trishume/syntect/compare/v1.7.2...v1.7.3) (2017-09-15)

> Enable comparison of parse states

Fixes comparisons of parse states so they are fast and don't recurse infinitely. Thanks [@raphlinus](https://github.com/raphlinus)

## [Version 1.7.2](https://github.com/trishume/syntect/compare/v1.7.0...v1.7.2) (2017-09-05)

> Bug fixes and package updates

* Fixes [#101](https://github.com/trishume/syntect/issues/101), which caused some syntaxes like PHP to behave incorrectly.
* Updates Packages with new syntax versions
* Adds new handy flags to the `syncat` example

## [Version 1.7.0](https://github.com/trishume/syntect/compare/v1.6.0...v1.7.0) (2017-06-30)

> Pure Rust dump loading / creation features

## [Version 1.6.0](https://github.com/trishume/syntect/compare/v1.5.0...v1.6.0) (2017-06-21)

> Helper methods and more theme attributes

## [Version 1.5.0](https://github.com/trishume/syntect/compare/v1.4.0...v1.5.0) (2017-05-31)

> Highlighting stacks

Small release, adds a convenience method for highlighting an entire stack, and derives some more things on `Scope`.

## [Version 1.4.0](https://github.com/trishume/syntect/compare/v1.3.0...v1.4.0) (2017-05-25)

> Serde and optional parsing

This release switches the dump format from `rustc-serialize` to `Serde`, anyone using custom dumps will have to update them.

It also makes the parsing part of the library optional behind a feature flag, anyone not using the default feature flags probably will want to add the `parsing` flag.

## [Version 1.3.0](https://github.com/trishume/syntect/tree/v1.3.0) (2017-04-05)

> Bug fixes, tests, updates and feature flags

* Syntax tests: there is a new `syntest` example for running Sublime Text syntax tests
* Bug fixes: there's a ton of bugs fixed in this release, mostly found via the syntax tests. These mostly affected certain syntaxes which pushed/set multiple contexts at once.
* Updated packages: The Sublime packages have been updated to the latest version
* Feature flags: there's now Cargo feature flags for disabling some parts of syntect if you don't want unnecessary binary and dependency bloat.
