use super::super::LoadingError;
#[cfg(feature = "plist-load")]
use super::settings::*;
use super::theme::Theme;
use serde_derive::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ThemeSet {
    // This is a `BTreeMap` because they're faster than hashmaps on small sets
    pub themes: BTreeMap<String, Theme>,
}

/// A set of themes, includes convenient methods for loading and discovering themes.
impl ThemeSet {
    /// Creates an empty set
    pub fn new() -> ThemeSet {
        ThemeSet::default()
    }

    /// Returns all the themes found in a folder
    ///
    /// This is good for enumerating before loading one with [`get_theme`](#method.get_theme)
    ///
    /// # Errors
    ///
    /// `LoadingError::WalkDir` if the folder cannot be walked.
    pub fn discover_theme_paths<P: AsRef<Path>>(folder: P) -> Result<Vec<PathBuf>, LoadingError> {
        let mut themes = Vec::new();
        for entry in crate::utils::walk_dir(folder) {
            let entry = entry.map_err(|e| LoadingError::WalkDir(Box::new(e)))?;
            if entry.path().is_file()
                && entry
                    .path()
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("tmTheme"))
            {
                themes.push(entry.path().to_owned());
            }
        }
        Ok(themes)
    }

    /// Loads a theme given a path to a .tmTheme file
    ///
    /// # Errors
    ///
    /// `LoadingError::Io` if the file cannot be opened, `LoadingError::ReadSettings` if it is not a property list, and `LoadingError::ParseTheme` if it is not a valid theme.
    #[cfg(feature = "plist-load")]
    pub fn get_theme<P: AsRef<Path>>(path: P) -> Result<Theme, LoadingError> {
        let file = std::fs::File::open(path)?;
        let mut file = std::io::BufReader::new(file);
        Self::load_from_reader(&mut file)
    }

    /// Loads a theme given a readable stream
    ///
    /// # Errors
    ///
    /// `LoadingError::ReadSettings` if `r` does not hold a property list, and `LoadingError::ParseTheme` if it is not a valid theme.
    #[cfg(feature = "plist-load")]
    pub fn load_from_reader<R: std::io::BufRead + std::io::Seek>(
        r: &mut R,
    ) -> Result<Theme, LoadingError> {
        Ok(Theme::parse_settings(read_plist(r)?)?)
    }

    /// Generate a `ThemeSet` from all themes in a folder
    ///
    /// # Errors
    ///
    /// `LoadingError::WalkDir` if the folder cannot be walked, the errors of [`get_theme`](Self::get_theme) for the first theme that does not load, and `LoadingError::BadPath` for a theme whose file name is not UTF-8.
    #[cfg(feature = "plist-load")]
    pub fn load_from_folder<P: AsRef<Path>>(folder: P) -> Result<ThemeSet, LoadingError> {
        let mut theme_set = Self::new();
        theme_set.add_from_folder(folder)?;
        Ok(theme_set)
    }

    /// Load all the themes in the folder into this `ThemeSet`
    ///
    /// # Errors
    ///
    /// `LoadingError::WalkDir` if the folder cannot be walked, the errors of [`get_theme`](Self::get_theme) for the first theme that does not load, and `LoadingError::BadPath` for a theme whose file name is not UTF-8. The themes before the one that failed stay added.
    #[cfg(feature = "plist-load")]
    pub fn add_from_folder<P: AsRef<Path>>(&mut self, folder: P) -> Result<(), LoadingError> {
        let paths = Self::discover_theme_paths(folder)?;
        for p in &paths {
            let theme = Self::get_theme(p)?;
            let basename = p
                .file_stem()
                .and_then(|x| x.to_str())
                .ok_or(LoadingError::BadPath)?;
            self.themes.insert(basename.to_owned(), theme);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "plist-load")]
    use crate::highlighting::{Color, CornerStyle, ThemeSet};
    #[cfg(feature = "plist-load")]
    /// Every global setting Sublime Text documents for a color scheme, in a
    /// `.tmTheme`'s camelCase. ST reads the colors under these names, asked
    /// with this theme and `view.style()`.
    #[test]
    fn reads_every_documented_global_setting() {
        let plist = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>name</key><string>All</string><key>settings</key><array>
<dict><key>settings</key><dict>
<key>shadowWidth</key><string>6</string>
<key>blockCaret</key><string>#010203</string>
<key>blockCaretBorder</key><string>#040506</string>
<key>blockCaretUnderline</key><string>#070809</string>
<key>blockCaretCornerStyle</key><string>cut</string>
<key>blockCaretCornerRadius</key><string>3</string>
<key>gutterForegroundHighlight</key><string>#0d0e0f</string>
<key>foldMarker</key><string>#0a0b0c</string>
<key>invisibles</key><string>#161718</string>
<key>rulers</key><string>#222324</string>
<key>inactiveSelectionBorder</key><string>#131415</string>
<key>implicitSelectionForeground</key><string>#101112</string>
<key>selectionBorderWidth</key><integer>2</integer>
<key>selectionCornerStyle</key><string>square</string>
<key>selectionCornerRadius</key><string>2.5</string>
<key>lineDiffAdded</key><string>#191a1b</string>
<key>lineDiffModified</key><string>#1f2021</string>
<key>lineDiffDeleted</key><string>#1c1d1e</string>
<key>lineDiffWidth</key><string>4</string>
<key>scrollHighlight</key><string>#252627</string>
<key>scrollSelectedHighlight</key><string>#28292a</string>
<key>sheetCss</key><string>body { color: red; }</string>
</dict></dict></array></dict></plist>"#;
        let theme = ThemeSet::load_from_reader(&mut std::io::Cursor::new(plist)).unwrap();
        let s = theme.settings;
        let rgb = |c: Option<Color>| c.map(|c| (c.r, c.g, c.b));
        assert_eq!(rgb(s.block_caret), Some((1, 2, 3)));
        assert_eq!(rgb(s.block_caret_border), Some((4, 5, 6)));
        assert_eq!(rgb(s.block_caret_underline), Some((7, 8, 9)));
        assert_eq!(s.block_caret_corner_style, Some(CornerStyle::Cut));
        assert_eq!(s.block_caret_corner_radius, Some(3.0));
        assert_eq!(rgb(s.gutter_foreground_highlight), Some((13, 14, 15)));
        assert_eq!(rgb(s.fold_marker), Some((10, 11, 12)));
        assert_eq!(rgb(s.invisibles), Some((22, 23, 24)));
        assert_eq!(rgb(s.rulers), Some((34, 35, 36)));
        assert_eq!(rgb(s.inactive_selection_border), Some((19, 20, 21)));
        assert_eq!(rgb(s.implicit_selection_foreground), Some((16, 17, 18)));
        assert_eq!(s.selection_border_width, Some(2.0));
        assert_eq!(s.selection_corner_style, Some(CornerStyle::Square));
        assert_eq!(s.selection_corner_radius, Some(2.5));
        assert_eq!(rgb(s.line_diff_added), Some((25, 26, 27)));
        assert_eq!(rgb(s.line_diff_modified), Some((31, 32, 33)));
        assert_eq!(rgb(s.line_diff_deleted), Some((28, 29, 30)));
        assert_eq!(s.line_diff_width, Some(4.0));
        assert_eq!(s.shadow_width, Some(6.0));
        assert_eq!(rgb(s.scroll_highlight), Some((37, 38, 39)));
        assert_eq!(rgb(s.scroll_selected_highlight), Some((40, 41, 42)));
        assert_eq!(s.sheet_css.as_deref(), Some("body { color: red; }"));
    }

    #[cfg(feature = "plist-load")]
    #[test]
    fn can_parse_common_themes() {
        let themes = ThemeSet::load_from_folder("testdata").unwrap();
        let all_themes: Vec<&str> = themes.themes.keys().map(|x| &**x).collect();
        assert!(all_themes.contains(&"base16-ocean.dark"));

        println!("{:?}", all_themes);

        let theme = ThemeSet::get_theme("testdata/spacegray/base16-ocean.dark.tmTheme").unwrap();
        assert_eq!(theme.name.unwrap(), "Base16 Ocean Dark");
        assert_eq!(
            theme.settings.selection.unwrap(),
            Color {
                r: 0x4f,
                g: 0x5b,
                b: 0x66,
                a: 0xff,
            }
        );
        assert_eq!(
            theme.scopes[0].style.foreground.unwrap(),
            Color {
                r: 0xc0,
                g: 0xc5,
                b: 0xce,
                a: 0xff,
            }
        );
        assert_eq!(
            theme.settings.gutter_foreground.unwrap(),
            Color {
                r: 0x65,
                g: 0x73,
                b: 0x7e,
                a: 0xff,
            }
        );
        assert_eq!(
            theme.settings.gutter.unwrap(),
            Color {
                r: 0x34,
                g: 0x3d,
                b: 0x46,
                a: 0xff,
            }
        );
        // unreachable!();
    }
}
