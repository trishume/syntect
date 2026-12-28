SUBMODULES = testdata/Packages/.git
# bat's curated third-party definitions and its sample files: fetched only for
# the targets that read them, since `update = none` keeps it out of the above.
BAT = testdata/bat/.git
# Shiki's collection of TextMate grammars and a sample per language: their
# regexes are Oniguruma's, as Sublime's are, and there are 35,000 of them.
GRAMMARS = testdata/tm-grammars/.git
GRAMMAR_CORPUS = --grammars testdata/tm-grammars/packages/tm-grammars/grammars \
	--samples testdata/tm-grammars/samples
CORPUS = --syntaxes testdata/Packages --syntaxes testdata/bat/assets/syntaxes/02_Extra \
	--tests testdata/Packages --samples testdata/bat/tests/syntax-tests/source

info:
	$(info Targets)
	$(info -----------------------------------------------------------------------)
	$(info assets      | generate default theme packs and syntax)
	$(info - OTHER TARGETS -------------------------------------------------------)
	$(info themes      | generate default theme pack)
	$(info packs       | generate default syntax pack)
	$(info syntest     | run syntax test summary)
	$(info engines     | parse every corpus with both regex engines and diff them)
	$(info update-known-engine-differences | record where the engines part)
	$(info grammars    | every regex of the TextMate grammars, with both engines, diffed)
	$(info syntaxes-check | every syntax test and engine comparison above, on both engines)
	$(info syntaxes-update | move the syntaxes to their upstreams' latest, then syntaxes-check)
	$(info update-known-grammar-differences | record where the engines part on them)
	$(info bench-engines | run the benchmarks with both regex engines)


$(SUBMODULES):
	git submodule update --init --recursive

$(GRAMMARS):
	git submodule update --init --checkout testdata/tm-grammars

$(BAT):
	git submodule update --init --checkout testdata/bat
	git -C testdata/bat submodule update --init --depth 1 -- assets/syntaxes/02_Extra

assets: packs themes

packs: $(SUBMODULES)
	cargo run --features=metadata --example gendata -- synpack testdata/Packages assets/default_newlines.packdump assets/default_metadata.packdump testdata/DefaultPackage

themes: $(SUBMODULES)
	cargo run --example gendata -- themepack testdata/InspiredGitHub.tmtheme testdata/Solarized testdata/spacegray assets/default.themedump

syntest: $(SUBMODULES)
	@echo Tip: Run make update-known-failures to update the known failures file.
	cargo run --release --example syntest -- testdata/Packages testdata/Packages --summary | diff -U 1000000 testdata/known_syntest_failures.txt -
	@echo No new failures!

syntest-fancy: $(SUBMODULES)
	@echo Tip: Run make update-known-failures to update the known failures file.
	cargo run --features default-fancy --no-default-features --release --example syntest -- testdata/Packages testdata/Packages --summary | diff -U 1000000 testdata/known_syntest_failures_fancy.txt -
	@echo No new failures!

syntest-ferroni: $(SUBMODULES)
	@echo Tip: Run make update-known-failures-ferroni to update the known failures file.
	cargo run --features default-ferroni --no-default-features --release --example syntest -- testdata/Packages testdata/Packages --summary | diff -U 1000000 testdata/known_syntest_failures_ferroni.txt -
	@echo No new failures!

update-known-failures: $(SUBMODULES)
	cargo run --release --example syntest -- testdata/Packages testdata/Packages --summary | tee testdata/known_syntest_failures.txt

update-known-failures-fancy: $(SUBMODULES)
	cargo run --features default-fancy --no-default-features --release --example syntest -- testdata/Packages testdata/Packages --summary | tee testdata/known_syntest_failures_fancy.txt

update-known-failures-ferroni: $(SUBMODULES)
	cargo run --features default-ferroni --no-default-features --release --example syntest -- testdata/Packages testdata/Packages --summary | tee testdata/known_syntest_failures_ferroni.txt

# Where the two engines part, as `diff` says it: the known ones are written
# down, like syntest's known failures, so that only a new one fails.
engine-differences: $(SUBMODULES) $(BAT)
	mkdir -p target
	cargo run --release --example synops -- $(CORPUS) > target/synops-onig.txt
	cargo run --features default-fancy --no-default-features --release --example synops -- $(CORPUS) > target/synops-fancy.txt
	diff target/synops-onig.txt target/synops-fancy.txt > target/engine-differences.txt || [ $$? -eq 1 ]

engines: engine-differences
	@echo Tip: Run make update-known-engine-differences to update the known differences file.
	diff -U 1000000 testdata/known_engine_differences.txt target/engine-differences.txt
	@echo No new differences between the engines!

update-known-engine-differences: engine-differences
	cp target/engine-differences.txt testdata/known_engine_differences.txt

bench-engines: $(SUBMODULES)
	cargo bench
	cargo bench --features default-fancy --no-default-features

# The same for the regexes of the TextMate grammars, each searched over its
# language's sample: what both engines find, compared.
grammar-differences: $(GRAMMARS)
	mkdir -p target
	cargo run --release --example synregex -- $(GRAMMAR_CORPUS) > target/synregex-onig.txt
	cargo run --features default-fancy --no-default-features --release --example synregex -- $(GRAMMAR_CORPUS) > target/synregex-fancy.txt
	diff target/synregex-onig.txt target/synregex-fancy.txt > target/grammar-differences.txt || [ $$? -eq 1 ]

grammars: grammar-differences
	@echo Tip: Run make update-known-grammar-differences to update the known differences file.
	diff -U 1000000 testdata/known_grammar_differences.txt target/grammar-differences.txt
	@echo No new differences between the engines on the grammars!

update-known-grammar-differences: grammar-differences
	cp target/grammar-differences.txt testdata/known_grammar_differences.txt

# Everything that tests definitions, on each engine: Packages' own syntax
# tests, the engines compared on Packages and bat, and on the TextMate grammars.
# `-k` so that one failing does not hide what the others say.
syntaxes-check:
	$(MAKE) -k syntest syntest-fancy syntest-ferroni engines grammars

# Each set of definitions moved to its upstream's latest commit, and checked.
# Nothing is committed: what moved is in `git status`, and a new failure or a
# new difference is the upstream's change to read before it is recorded with
# the update-known-* targets. Packages is also what `make packs` builds the
# bundled dumps from.
syntaxes-update: $(SUBMODULES) $(BAT) $(GRAMMARS)
	git submodule update --remote --checkout --depth 1 testdata/Packages testdata/bat testdata/tm-grammars
	git -C testdata/bat submodule update --init --depth 1 -- assets/syntaxes/02_Extra
	git submodule status testdata/Packages testdata/bat testdata/tm-grammars
	$(MAKE) syntaxes-check
	@echo Testdata moved: see git status. If Packages moved, make packs regenerates the bundled dumps from it.
