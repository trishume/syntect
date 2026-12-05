//! Methods for dumping serializable structs to a compressed binary format,
//! used to allow fast startup times
//!
//! Currently syntect serializes [`SyntaxSet`] structs with [`dump_to_uncompressed_file`]
//! into `.packdump` files and likewise [`ThemeSet`] structs to `.themedump` files with [`dump_to_file`].
//!
//! You can use these methods to manage your own caching of compiled syntaxes and
//! themes. And even your own `serde::Serialize` structures if you want to
//! be consistent with your format.
//!
//! [`SyntaxSet`]: ../parsing/struct.SyntaxSet.html
//! [`dump_to_uncompressed_file`]: fn.dump_to_uncompressed_file.html
//! [`ThemeSet`]: ../highlighting/struct.ThemeSet.html
//! [`dump_to_file`]: fn.dump_to_file.html
#[cfg(feature = "default-themes")]
use crate::highlighting::ThemeSet;
#[cfg(feature = "default-syntaxes")]
use crate::parsing::SyntaxSet;
#[cfg(feature = "dump-load")]
use flate2::bufread::ZlibDecoder;
#[cfg(feature = "dump-create")]
use flate2::write::ZlibEncoder;
#[cfg(feature = "dump-create")]
use flate2::Compression;
#[cfg(feature = "dump-load")]
use serde::de::DeserializeOwned;
#[cfg(feature = "dump-create")]
use serde::ser::Serialize;
#[cfg(feature = "dump-create")]
use std::fs::File;
#[cfg(feature = "dump-load")]
use std::io::BufRead;
#[cfg(feature = "dump-create")]
use std::io::{BufWriter, Write};
use std::path::Path;

/// An error that can occur during dump/load operations
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum DumpError {
    /// An IO error occurred
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    /// A serialization or deserialization error occurred
    #[error("Serialization error: {0}")]
    Serialize(#[source] Box<dyn std::error::Error + Send + Sync>),
}

/// Dumps an object to the given writer in a compressed binary format
///
/// The writer is encoded with the `serde-wincode` crate and compressed with `flate2`.
#[cfg(feature = "dump-create")]
pub fn dump_to_writer<T: Serialize, W: Write>(to_dump: &T, output: W) -> Result<(), DumpError> {
    serialize_to_writer_impl(to_dump, output, true)
}

/// Dumps an object to a binary array in the same format as [`dump_to_writer`]
///
/// [`dump_to_writer`]: fn.dump_to_writer.html
#[cfg(feature = "dump-create")]
pub fn dump_binary<T: Serialize>(o: &T) -> Vec<u8> {
    let mut v = Vec::new();
    dump_to_writer(o, &mut v).unwrap();
    v
}

/// The bytes [`dump_binary`] compresses, before it does.
#[cfg(feature = "dump-create")]
pub(crate) fn plain_binary<T: Serialize>(o: &T) -> Vec<u8> {
    let mut v = Vec::new();
    serialize_to_writer_impl(o, &mut v, false).expect("writing to a Vec cannot fail");
    v
}

/// A syntax's packed contexts compressed, behind their length, so that
/// [`decompress`] makes a buffer of exactly that size and never grows one.
#[cfg(feature = "dump-create")]
pub(crate) fn compress(plain: &[u8]) -> Vec<u8> {
    let len = u32::try_from(plain.len()).expect("packed contexts are under 4 GiB");
    let mut compressed = len.to_le_bytes().to_vec();
    compress_to(plain, &mut compressed).expect("writing to a Vec cannot fail");
    compressed
}

#[cfg(feature = "dump-create")]
fn compress_to<W: Write>(plain: &[u8], output: W) -> Result<(), DumpError> {
    let mut encoder = ZlibEncoder::new(output, Compression::best());
    encoder.write_all(plain)?;
    encoder.flush()?;
    // `finish` writes the trailer with `write`, not `flush`. A
    // `BufWriter` would otherwise drop that buffer and ignore an error.
    let mut output = encoder.finish()?;
    output.flush()?;
    Ok(())
}

/// What [`compress`] made, decompressed.
#[cfg(feature = "dump-load")]
pub(crate) fn decompress(data: &[u8]) -> Result<Vec<u8>, DumpError> {
    let damaged = |why: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, why);
    let (len, stream) = data
        .split_first_chunk::<4>()
        .ok_or_else(|| damaged("no length"))?;
    let len = u32::from_le_bytes(*len) as usize;
    // Deflate expands at most 1032 to 1, so a damaged length cannot reserve more.
    let mut plain = Vec::with_capacity(len.min(stream.len().saturating_mul(1032)));
    std::io::Read::read_to_end(&mut ZlibDecoder::new(stream), &mut plain)?;
    if plain.len() != len {
        return Err(damaged("not the length it was packed with").into());
    }
    Ok(plain)
}

/// Dumps an encodable object to a file at a given path, in the same format as [`dump_to_writer`]
///
/// If a file already exists at that path it will be overwritten. The files created are encoded with
/// the `serde-wincode` crate and then compressed with the `flate2` crate.
///
/// [`dump_to_writer`]: fn.dump_to_writer.html
#[cfg(feature = "dump-create")]
pub fn dump_to_file<T: Serialize, P: AsRef<Path>>(o: &T, path: P) -> Result<(), DumpError> {
    let out = BufWriter::new(File::create(path)?);
    dump_to_writer(o, out)
}

/// A helper function for decoding and decompressing data from a reader
#[cfg(feature = "dump-load")]
pub fn from_reader<T: DeserializeOwned, R: BufRead>(input: R) -> Result<T, DumpError> {
    deserialize_from_reader_impl(input, true)
}

/// Returns a fully loaded object from a binary dump.
///
/// This function panics if the dump is invalid.
#[cfg(feature = "dump-load")]
pub fn from_binary<T: DeserializeOwned>(v: &[u8]) -> T {
    from_reader(v).unwrap()
}

/// Returns a fully loaded object from a binary dump file.
#[cfg(feature = "dump-load")]
pub fn from_dump_file<T: DeserializeOwned, P: AsRef<Path>>(path: P) -> Result<T, DumpError> {
    let contents = std::fs::read(path)?;
    from_reader(&contents[..])
}

/// To be used when serializing a [`SyntaxSet`] to a file. A [`SyntaxSet`]
/// itself shall not be compressed, because the data for its lazy-loaded
/// syntaxes are already compressed. Compressing another time just results in
/// bad performance.
#[cfg(feature = "dump-create")]
pub fn dump_to_uncompressed_file<T: Serialize, P: AsRef<Path>>(
    o: &T,
    path: P,
) -> Result<(), DumpError> {
    let out = BufWriter::new(File::create(path)?);
    serialize_to_writer_impl(o, out, false)
}

/// The same as [`dump_to_uncompressed_file`], to a writer
/// rather than to a path: for a dump that goes somewhere other than the start
/// of a file of its own, such as after a header the caller writes first.
#[cfg(feature = "dump-create")]
pub fn dump_uncompressed_to_writer<T: Serialize, W: Write>(
    to_dump: &T,
    output: W,
) -> Result<(), DumpError> {
    serialize_to_writer_impl(to_dump, output, false)
}

/// To be used when deserializing a [`SyntaxSet`] that was previously written to
/// file using [dump_to_uncompressed_file].
#[cfg(feature = "dump-load")]
pub fn from_uncompressed_dump_file<T: DeserializeOwned, P: AsRef<Path>>(
    path: P,
) -> Result<T, DumpError> {
    let contents = std::fs::read(path)?;
    from_uncompressed_data(&contents)
}

/// To be used when deserializing a [`SyntaxSet`] from raw data, for example
/// data that has been embedded in your own binary with the [`include_bytes!`]
/// macro.
#[cfg(feature = "dump-load")]
pub fn from_uncompressed_data<T: DeserializeOwned>(v: &[u8]) -> Result<T, DumpError> {
    from_uncompressed_borrowed(v)
}

/// [`from_uncompressed_data`] for a `T` that may borrow from `v`.
#[cfg(feature = "dump-load")]
pub(crate) fn from_uncompressed_borrowed<'a, T: serde::Deserialize<'a>>(
    v: &'a [u8],
) -> Result<T, DumpError> {
    // From the slice, which reads a byte buffer in one copy (#719).
    T::deserialize(serde_wincode::Deserializer::<_>::new(v))
        .map_err(|e| DumpError::Serialize(Box::new(e)))
}

/// Private low level helper function used to implement the public API.
#[cfg(feature = "dump-create")]
fn serialize_to_writer_impl<T: Serialize, W: Write>(
    to_dump: &T,
    mut output: W,
    use_compression: bool,
) -> Result<(), DumpError> {
    // `serde-wincode` writes what `bincode` 1.3 wrote, which is not
    // maintained (RUSTSEC-2025-0141, #694); dumps already on disk still load.
    let mut buf = Vec::new();
    to_dump
        .serialize(serde_wincode::Serializer::<_>::new(&mut buf))
        .map_err(|e| DumpError::Serialize(Box::new(e)))?;
    if use_compression {
        compress_to(&buf, output)
    } else {
        output.write_all(&buf)?;
        output.flush()?;
        Ok(())
    }
}

/// Private low level helper function used to implement the public API.
#[cfg(feature = "dump-load")]
fn deserialize_from_reader_impl<T: DeserializeOwned, R: BufRead>(
    input: R,
    use_compression: bool,
) -> Result<T, DumpError> {
    let mut buf = Vec::new();
    if use_compression {
        std::io::Read::read_to_end(&mut ZlibDecoder::new(input), &mut buf)?;
    } else {
        let mut input = input;
        std::io::Read::read_to_end(&mut input, &mut buf)?;
    }
    from_uncompressed_data(&buf)
}

#[cfg(feature = "default-syntaxes")]
impl SyntaxSet {
    /// Instantiates a new syntax set from a binary dump of Sublime Text's default open source
    /// syntax definitions.
    ///
    /// These dumps are included in this library's binary for convenience.
    ///
    /// This method loads the version for parsing line strings with no `\n` characters at the end.
    /// If you're able to efficiently include newlines at the end of strings, use
    /// [`load_defaults_newlines`] since it works better. See [`SyntaxSetBuilder::add_from_folder`]
    /// for more info on this issue.
    ///
    /// This is the recommended way of creating a syntax set for non-advanced use cases. It is also
    /// significantly faster than loading the YAML files.
    ///
    /// Note that you can load additional syntaxes after doing this. If you want you can even use
    /// the fact that SyntaxDefinitions are serializable with the serde-wincode crate to cache dumps of
    /// additional syntaxes yourself.
    ///
    /// [`load_defaults_newlines`]: #method.load_defaults_nonewlines
    /// [`SyntaxSetBuilder::add_from_folder`]: struct.SyntaxSetBuilder.html#method.add_from_folder
    pub fn load_defaults_nonewlines() -> SyntaxSet {
        #[cfg(feature = "metadata")]
        {
            let mut ps: SyntaxSet = SyntaxSet::from_uncompressed_static(include_bytes!(
                "../assets/default_nonewlines.packdump"
            ))
            .unwrap();
            let metadata = from_binary(include_bytes!("../assets/default_metadata.packdump"));
            ps.metadata = metadata;
            ps
        }
        #[cfg(not(feature = "metadata"))]
        {
            SyntaxSet::from_uncompressed_static(include_bytes!(
                "../assets/default_nonewlines.packdump"
            ))
            .unwrap()
        }
    }

    /// Same as [`load_defaults_nonewlines`] but for parsing line strings with newlines at the end.
    ///
    /// These are separate methods because thanks to linker garbage collection, only the serialized
    /// dumps for the method(s) you call will be included in the binary (each is ~200kb for now).
    ///
    /// [`load_defaults_nonewlines`]: #method.load_defaults_nonewlines
    pub fn load_defaults_newlines() -> SyntaxSet {
        #[cfg(feature = "metadata")]
        {
            let mut ps: SyntaxSet = SyntaxSet::from_uncompressed_static(include_bytes!(
                "../assets/default_newlines.packdump"
            ))
            .unwrap();
            let metadata = from_binary(include_bytes!("../assets/default_metadata.packdump"));
            ps.metadata = metadata;
            ps
        }
        #[cfg(not(feature = "metadata"))]
        {
            SyntaxSet::from_uncompressed_static(include_bytes!(
                "../assets/default_newlines.packdump"
            ))
            .unwrap()
        }
    }
}

#[cfg(feature = "default-themes")]
impl ThemeSet {
    /// Loads the set of default themes
    /// Currently includes (these are the keys for the map):
    ///
    /// - `base16-ocean.dark`,`base16-eighties.dark`,`base16-mocha.dark`,`base16-ocean.light`
    /// - `InspiredGitHub` from [here](https://github.com/sethlopezme/InspiredGitHub.tmtheme)
    /// - `Solarized (dark)` and `Solarized (light)`
    pub fn load_defaults() -> ThemeSet {
        from_binary(include_bytes!("../assets/default.themedump"))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(all(
        feature = "yaml-load",
        feature = "dump-create",
        feature = "dump-load",
        feature = "parsing"
    ))]
    #[test]
    fn can_dump_and_load() {
        use super::*;
        use crate::parsing::SyntaxSet;
        use crate::utils::testdata;

        let ss = &*testdata::PACKAGES_SYN_SET;

        let bin = dump_binary(&ss);
        println!("{:?}", bin.len());
        let ss2: SyntaxSet = from_binary(&bin[..]);
        assert_eq!(ss.syntaxes().len(), ss2.syntaxes().len());
    }

    #[cfg(all(feature = "yaml-load", feature = "dump-create", feature = "dump-load"))]
    #[test]
    fn dump_is_deterministic() {
        use super::*;
        use crate::parsing::SyntaxSetBuilder;
        use crate::utils::testdata;

        let ss1 = &*testdata::PACKAGES_SYN_SET;
        let bin1 = dump_binary(&ss1);

        let mut builder2 = SyntaxSetBuilder::new();
        builder2
            .add_from_folder("testdata/Packages", false)
            .unwrap();
        let ss2 = builder2.build();
        let bin2 = dump_binary(&ss2);
        // This is redundant, but assert_eq! can be really slow on a large
        // vector, so check the length first to fail faster.
        assert_eq!(bin1.len(), bin2.len());
        assert_eq!(bin1, bin2);
    }

    #[cfg(feature = "default-themes")]
    #[test]
    fn has_default_themes() {
        use crate::highlighting::ThemeSet;
        let themes = ThemeSet::load_defaults();
        assert!(themes.themes.len() > 4);
    }

    /// `dump_to_file` hands a `BufWriter` to the compressed writer. The
    /// zlib trailer is written into that buffer after the encoder has
    /// already flushed, and dropping the buffer must not hide a flush
    /// error from the file.
    #[cfg(feature = "dump-create")]
    #[test]
    fn buffered_dump_flush_error_is_returned() {
        use super::*;
        use std::io::{self, BufWriter, Write};

        /// `write` accepts bytes. The second `flush` fails, which is the
        /// one after the compressed trailer.
        struct FailAfterFirstFlush {
            flushes: u8,
        }

        impl Write for FailAfterFirstFlush {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                Ok(buf.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushes = self.flushes.saturating_add(1);
                if self.flushes > 1 {
                    Err(io::Error::other("flush failed"))
                } else {
                    Ok(())
                }
            }
        }

        let err = dump_to_writer(
            &String::from("hello"),
            BufWriter::new(FailAfterFirstFlush { flushes: 0 }),
        )
        .expect_err("a flush after the compressed trailer is an error");
        assert!(matches!(err, DumpError::Io(_)), "{}", err);
    }

    #[cfg(all(feature = "dump-create", feature = "dump-load"))]
    #[test]
    fn buffered_dump_flush_round_trip() {
        use super::*;
        let path =
            std::env::temp_dir().join(format!("syntect-dump-flush-{}.dump", std::process::id()));
        dump_to_file(&String::from("hello"), &path).unwrap();
        let loaded: String = from_dump_file(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(loaded, "hello");
    }
}
