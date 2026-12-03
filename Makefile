SUBMODULES = testdata/Packages/.git
# bat's curated third-party definitions and its sample files: fetched only for
# the targets that read them, since `update = none` keeps it out of the above.
BAT = testdata/bat/.git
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
	$(info bench-engines | run the benchmarks with both regex engines)


$(SUBMODULES):
	git submodule update --init --recursive

$(BAT):
	git submodule update --init --checkout testdata/bat
	git -C testdata/bat submodule update --init --depth 1 -- assets/syntaxes/02_Extra

assets: packs themes

packs: $(SUBMODULES)
	cargo run --features=metadata --example gendata -- synpack testdata/Packages assets/default_newlines.packdump assets/default_nonewlines.packdump assets/default_metadata.packdump testdata/DefaultPackage

themes: $(SUBMODULES)
	cargo run --example gendata -- themepack testdata assets/default.themedump

syntest: $(SUBMODULES)
	@echo Tip: Run make update-known-failures to update the known failures file.
	cargo run --release --example syntest -- testdata/Packages testdata/Packages --summary | diff -U 1000000 testdata/known_syntest_failures.txt -
	@echo No new failures!

syntest-fancy: $(SUBMODULES)
	@echo Tip: Run make update-known-failures to update the known failures file.
	cargo run --features default-fancy --no-default-features --release --example syntest -- testdata/Packages testdata/Packages --summary | diff -U 1000000 testdata/known_syntest_failures_fancy.txt -
	@echo No new failures!

update-known-failures: $(SUBMODULES)
	cargo run --release --example syntest -- testdata/Packages testdata/Packages --summary | tee testdata/known_syntest_failures.txt

update-known-failures-fancy: $(SUBMODULES)
	cargo run --features default-fancy --no-default-features --release --example syntest -- testdata/Packages testdata/Packages --summary | tee testdata/known_syntest_failures_fancy.txt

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
