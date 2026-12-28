//! This program is mainly intended for generating the dumps that are compiled in to
//! syntect, not as a helpful example for beginners.
//! Although it is a valid example for serializing syntaxes, you probably won't need
//! to do this yourself unless you want to cache your own compiled grammars.
//!
//! An example of how this script is used to generate the pack files included
//! with syntect can be found under `make packs` in the Makefile.
use std::env;
use syntect::dumps::*;
use syntect::highlighting::ThemeSet;
use syntect::parsing::SyntaxSetBuilder;

fn usage_and_exit() -> ! {
    println!(
        "USAGE: gendata synpack source-dir newlines.packdump \
              [metadata.packdump] [metadata extra-source-dir]\n       \
              gendata themepack source-dir... themepack.themedump"
    );
    ::std::process::exit(2);
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    // The theme folders are named one by one: `testdata` also holds other
    // packages' themes, which are not syntect's defaults.
    if let [cmd, theme_dirs @ .., packpath] = args.as_slice() {
        if cmd == "themepack" && !theme_dirs.is_empty() {
            let mut ts = ThemeSet::new();
            for dir in theme_dirs {
                ts.add_from_folder(dir).unwrap();
            }
            dump_to_file(&ts, packpath).unwrap();
            return;
        }
    }
    let mut a = args.into_iter();
    match (a.next(), a.next(), a.next(), a.next(), a.next()) {
        (
            Some(ref cmd),
            Some(ref package_dir),
            Some(ref packpath),
            ref _option_metapath,
            ref _option_metasource,
        ) if cmd == "synpack" => {
            let mut builder = SyntaxSetBuilder::new();
            builder.add_plain_text_syntax();
            builder.add_from_folder(package_dir).unwrap();
            let ss = builder.build();
            dump_to_uncompressed_file(&ss, packpath).unwrap();

            // The metadata also reads the extra folder, whose syntaxes stay out of the pack.
            #[cfg(feature = "metadata")]
            {
                if let Some(metapath) = _option_metapath {
                    let mut builder = ss.into_builder();
                    if let Some(metasource) = _option_metasource {
                        builder.add_from_folder(metasource).unwrap();
                    }
                    dump_to_file(&builder.build().metadata(), metapath).unwrap();
                }
            }
        }
        _ => usage_and_exit(),
    }
}
