use criterion::{criterion_group, criterion_main, Criterion};
use std::time::Duration;
use syntect::parsing::{ParseState, SyntaxReference, SyntaxSet};
use syntect::util::LinesWithEndings;

mod utils;

fn do_parse(s: &str, ss: &SyntaxSet, syntax: &SyntaxReference) -> usize {
    let mut state = ParseState::new(syntax);
    let mut count = 0;
    for line in LinesWithEndings::from(s) {
        let output = state.parse_line(line, ss).unwrap();
        count += output.ops.len();
    }
    count
}

fn parsing_benchmark(c: &mut Criterion) {
    let mut parse = c.benchmark_group("parse");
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
        let syntax = ss.find_syntax_for_file(path).unwrap().unwrap();
        let s = std::fs::read_to_string(path).unwrap();
        parse.bench_function(format!("\"{}\"", input), |b| {
            b.iter(|| do_parse(&s, &ss, syntax));
        });
    }
    parse.finish();
}

criterion_group! {
    name = benches;
    config = Criterion::default().sample_size(50).warm_up_time(Duration::from_secs(30));
    targets = parsing_benchmark
}
criterion_main!(benches);
