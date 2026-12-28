# Bundled assets

The `default-syntaxes` and `default-themes` features compile in the dumps in
`assets/`. They are built from the git submodules in `testdata/`, at the
commits this repository pins them to, by `make packs` and `make themes`. Each
dump carries the licences of what it was built from (#301).

`git submodule status` gives the pinned commit of each source below, and the
licence links point at that commit.

## Syntaxes

`default_newlines.packdump` and `default_metadata.packdump` hold every `.sublime-syntax` and `.tmPreferences`
file of:

- [sublimehq/Packages](https://github.com/sublimehq/Packages), Sublime Text's
  own packages, in `testdata/Packages`. Its
  [LICENSE](https://github.com/sublimehq/Packages/blob/6fc673cb84cc27d41c7eef9a0314e3657ce7e9ec/LICENSE)
  covers the repository, except files that carry their own licence or sit
  beside a `-license` file, which keep theirs. At the pinned commit those are
  [Rust](https://github.com/sublimehq/Packages/blob/6fc673cb84cc27d41c7eef9a0314e3657ce7e9ec/Rust/LICENSE.txt)
  ([MIT](https://spdx.org/licenses/MIT.html)) and
  [`YAML.sublime-syntax`](https://github.com/sublimehq/Packages/blob/6fc673cb84cc27d41c7eef9a0314e3657ce7e9ec/YAML/YAML.sublime-syntax)
  ([MIT](https://spdx.org/licenses/MIT.html), its header).
- `testdata/DefaultPackage`, two indentation preferences from Sublime Text's
  Default package, kept in this repository.
- A Plain Text syntax syntect writes itself.

## Themes

`default.themedump` holds seven themes:

- `InspiredGitHub`, from
  [sethlopezme/InspiredGitHub.tmtheme](https://github.com/sethlopezme/InspiredGitHub.tmtheme)
  in `testdata/InspiredGitHub.tmtheme`:
  [MIT](https://github.com/sethlopezme/InspiredGitHub.tmtheme/blob/18ddb271179e118cfc2dd83abf88b915b7328a25/LICENSE).
- `Solarized (dark)` and `Solarized (light)`, from
  [braver/Solarized](https://github.com/braver/Solarized) in
  `testdata/Solarized`:
  [MIT](https://github.com/braver/Solarized/blob/bcd6234b4f5f96d3fd27db079268b5757053072a/LICENSE).
- `base16-eighties.dark`, `base16-mocha.dark`, `base16-ocean.dark` and
  `base16-ocean.light`, from [kkga/spacegray](https://github.com/kkga/spacegray)
  in `testdata/spacegray`:
  [MIT](https://github.com/kkga/spacegray/blob/2703e93f559e212ef3895edd10d861a4383ce93d/LICENSE).
  The themes name Chris Kempson as their author.

## When a submodule moves

The commit in each link above is the pinned one. Moving a submodule means
rebuilding the dump from it and updating its links here, and reading its
licence again: a package that gains a licence of its own is listed under its
source.
