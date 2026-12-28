use criterion::{criterion_group, criterion_main, Criterion};
use std::hint::black_box;
use std::str::FromStr;
use syntect::highlighting::{HighlightIterator, HighlightState, Highlighter, ThemeSet};
use syntect::html::highlighted_html_for_string;
use syntect::parsing::{ParseState, Scope, ScopeStack, ScopeStackOp, SyntaxSet};
use syntect::util::LinesWithEndings;

mod highlight_utils;
mod utils;

fn highlighting_benchmark(c: &mut Criterion) {
    c.bench_function("stack_matching", |b| {
        let s = "source.js meta.group.js meta.group.js meta.block.js meta.function-call.method.js meta.group.js meta.object-literal.js meta.block.js meta.function-call.method.js meta.group.js variable.other.readwrite.js";
        let stack = ScopeStack::from_str(s).unwrap();
        let selector = ScopeStack::from_str("source meta.function-call.method").unwrap();
        b.iter(|| selector.does_match(stack.as_slice()));
    });

    c.bench_function("highlight_html", |b| {
        let ss = SyntaxSet::load_defaults_newlines();
        let ts = ThemeSet::load_defaults();
        let path = "testdata/parser.rs";
        let syntax = ss.find_syntax_for_file(path).unwrap().unwrap();
        let s = std::fs::read_to_string(path).unwrap();
        b.iter(|| highlighted_html_for_string(&s, &ss, syntax, &ts.themes["base16-ocean.dark"]));
    });

    // The highlighter alone, and the style of every stack it meets: the file is
    // parsed once, outside the loop.
    {
        let ss = SyntaxSet::load_defaults_newlines();
        let ts = ThemeSet::load_defaults();
        let theme = &ts.themes["base16-ocean.dark"];
        let path = utils::get_test_file_path("jquery.js");
        let syntax = ss.find_syntax_for_file(path).unwrap().unwrap();
        let s = std::fs::read_to_string(path).unwrap();
        let mut state = ParseState::new(syntax);
        let lines: Vec<(&str, Vec<(usize, ScopeStackOp)>)> = LinesWithEndings::from(&s)
            .map(|line| (line, state.parse_line(line, &ss).unwrap().ops))
            .collect();
        c.bench_function("highlight_ops", |b| {
            b.iter(|| {
                let highlighter = Highlighter::new(theme);
                let mut hs = HighlightState::new(&highlighter, ScopeStack::new());
                for (line, ops) in &lines {
                    for region in HighlightIterator::new(&mut hs, ops, line, &highlighter) {
                        black_box(region);
                    }
                }
            });
        });
        let mut stacks: Vec<Vec<Scope>> = Vec::new();
        let mut stack = ScopeStack::new();
        for (_, ops) in &lines {
            for (_, op) in ops {
                stack.apply(op).unwrap();
                stacks.push(stack.as_slice().to_vec());
            }
        }
        stacks.sort();
        stacks.dedup();
        let highlighter = Highlighter::new(theme);
        c.bench_function("style_mod_for_stack", |b| {
            b.iter(|| {
                for stack in &stacks {
                    black_box(highlighter.style_mod_for_stack(stack));
                }
            });
        });
    }

    let mut highlight = c.benchmark_group("highlight");
    for input in &[
        "highlight_test.erb",
        "InspiredGitHub.tmTheme",
        "Ruby.sublime-syntax",
        "jquery.js",
        "parser.rs",
        "scope.rs",
    ] {
        let path = utils::get_test_file_path(input);
        // don't load from dump so we don't count lazy regex compilation time
        let ss = SyntaxSet::load_defaults_newlines();
        let ts = ThemeSet::load_defaults();
        let syntax = ss.find_syntax_for_file(path).unwrap().unwrap();
        let s = std::fs::read_to_string(path).unwrap();
        highlight.bench_function(format!("\"{}\"", input), |b| {
            b.iter(|| {
                highlight_utils::do_highlight(&s, &ss, syntax, &ts.themes["base16-ocean.dark"])
            });
        });
    }
    highlight.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default().sample_size(10);
    targets = highlighting_benchmark
}
criterion_main!(benches);
