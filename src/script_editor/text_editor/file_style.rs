//! How a file is indented, marked and saved: the code editor's settings, then
//! the project's `.editorconfig`, which wins.

use ec4rs::{ConfigParser, Properties, PropertiesSource as _};
use engine_fs::virtual_fs as vfs;
use mockaco_core::{Edit, Text};
use mockaco_gpui::IndentStyle;
use plugin_editor_api::EditorSettingsSnapshot;
use std::path::Path;

/// The widest tab the editor draws (the setting's own limit).
const MAX_TAB_WIDTH: usize = 16;

/// What the settings ask for.
#[derive(Debug, Clone, Copy)]
pub(super) struct Preferences {
    pub tab_width: usize,
    pub indent_with: IndentStyle,
    pub trim_trailing_whitespace: bool,
    pub insert_final_newline: bool,
    /// The column of the ruler; 0 for none.
    pub ruler: usize,
}

impl Preferences {
    pub(super) fn from_settings(settings: &EditorSettingsSnapshot) -> Self {
        Self {
            tab_width: settings.integer("tab_width", 4).clamp(1, 16) as usize,
            indent_with: match settings.text("indent_with", "spaces").as_str() {
                "tabs" => IndentStyle::Tabs,
                _ => IndentStyle::Spaces,
            },
            trim_trailing_whitespace: settings.boolean("trim_trailing_whitespace", false),
            insert_final_newline: settings.boolean("insert_final_newline", false),
            ruler: settings.integer("ruler", 0).max(0) as usize,
        }
    }
}

/// How one file is shown and saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileStyle {
    pub tab_width: usize,
    /// The project's indentation; without one the file's own text says.
    pub indent: Option<IndentStyle>,
    pub line_ending: Option<&'static str>,
    /// The project's line width, which wins over the ruler setting.
    pub max_line_length: Option<usize>,
    pub trim_trailing_whitespace: bool,
    pub insert_final_newline: bool,
}

impl FileStyle {
    /// Reads the `.editorconfig` files above `path`.
    pub(super) fn of(path: &Path, preferences: &Preferences) -> Self {
        let properties = editorconfig_for(path);
        let value = |key: &str| {
            properties
                .get_raw_for_key(key)
                .into_option()
                .map(str::to_ascii_lowercase)
        };
        let number = |key: &str| value(key).and_then(|value| value.parse::<usize>().ok());
        let flag = |key: &str| value(key).and_then(|value| value.parse::<bool>().ok());
        let indent = match value("indent_style").as_deref() {
            Some("tab") => Some(IndentStyle::Tabs),
            Some("space") => Some(IndentStyle::Spaces),
            _ => None,
        };
        // One width is drawn and indented by. With tabs it is the tab's, with
        // spaces the indent level's.
        let (first, second) = match indent {
            Some(IndentStyle::Tabs) => ("tab_width", "indent_size"),
            _ => ("indent_size", "tab_width"),
        };
        let tab_width = number(first)
            .or_else(|| number(second))
            .filter(|width| *width > 0)
            .map_or(preferences.tab_width, |width| width.min(MAX_TAB_WIDTH));
        let markdown = path.extension().is_some_and(|extension| {
            extension.eq_ignore_ascii_case("md") || extension.eq_ignore_ascii_case("markdown")
        });
        Self {
            tab_width,
            indent,
            line_ending: match value("end_of_line").as_deref() {
                Some("lf") => Some("\n"),
                Some("crlf") => Some("\r\n"),
                // Lines that end in a lone CR are not lines to the editor.
                _ => None,
            },
            max_line_length: match value("max_line_length").as_deref() {
                Some("off") => Some(0),
                Some(value) => value.parse().ok(),
                None => None,
            },
            // Trailing spaces are line breaks in Markdown, so the setting
            // leaves them; a project that names the file in `.editorconfig`
            // has said what it wants.
            trim_trailing_whitespace: flag("trim_trailing_whitespace")
                .unwrap_or(preferences.trim_trailing_whitespace && !markdown),
            insert_final_newline: flag("insert_final_newline")
                .unwrap_or(preferences.insert_final_newline),
        }
    }

    /// The edits that make `text` what this file is saved as.
    pub(super) fn tidy(&self, text: &Text) -> Vec<Edit> {
        if !self.trim_trailing_whitespace
            && !self.insert_final_newline
            && self.line_ending.is_none()
        {
            return Vec::new();
        }
        self.tidy_str(&text.to_string(), text.line_ending())
    }

    fn tidy_str(&self, text: &str, own_ending: &str) -> Vec<Edit> {
        let mut edits = Vec::new();
        let mut start = 0;
        // Whether the tidied text ends inside a line.
        let mut unfinished = false;
        for line in text.split_inclusive('\n') {
            let ending = if line.ends_with("\r\n") {
                "\r\n"
            } else if line.ends_with('\n') {
                "\n"
            } else {
                ""
            };
            let content = &line[..line.len() - ending.len()];
            let kept = if self.trim_trailing_whitespace {
                content.trim_end_matches([' ', '\t']).len()
            } else {
                content.len()
            };
            let wanted = match self.line_ending {
                Some(wanted) if !ending.is_empty() => wanted,
                _ => ending,
            };
            if wanted != ending {
                edits.push(Edit::replace(
                    start + kept..start + line.len(),
                    wanted.to_owned(),
                ));
            } else if kept < content.len() {
                edits.push(Edit::replace(
                    start + kept..start + content.len(),
                    String::new(),
                ));
            }
            unfinished = ending.is_empty() && kept > 0;
            start += line.len();
        }
        if self.insert_final_newline && unfinished {
            let ending = self.line_ending.unwrap_or(own_ending);
            match edits.last_mut() {
                // Trailing spaces of the last line, which go as it is ended.
                Some(last) if last.range.end == text.len() => last.replacement.push_str(ending),
                _ => edits.push(Edit::insert(text.len(), ending)),
            }
        }
        edits
    }
}

/// The properties the `.editorconfig` files above `path` give it: the nearest
/// wins, and one that says `root = true` ends the search.
fn editorconfig_for(path: &Path) -> Properties {
    let mut found = Vec::new();
    for folder in path.ancestors().skip(1) {
        let Ok(source) = vfs::read_to_string(&folder.join(".editorconfig")) else {
            continue;
        };
        let root = ConfigParser::new_buffered(source.as_bytes()).map(|parser| parser.is_root);
        found.push((folder, source));
        if matches!(root, Ok(true)) {
            break;
        }
    }
    let mut properties = Properties::new();
    for (folder, source) in found.iter().rev() {
        let (Ok(parser), Ok(relative)) = (
            ConfigParser::new_buffered(source.as_bytes()),
            path.strip_prefix(folder),
        ) else {
            continue;
        };
        // A line that does not parse ends what this file adds.
        for section in parser.map_while(Result::ok) {
            if let Err(error) = section.apply_to(&mut properties, relative) {
                tracing::debug!("Could not apply {folder:?}/.editorconfig: {error}");
            }
        }
    }
    properties
}

#[cfg(test)]
mod tests {
    use super::*;

    fn preferences() -> Preferences {
        Preferences::from_settings(&EditorSettingsSnapshot::default())
    }

    fn tidied(style: &FileStyle, text: &str) -> String {
        let mut result = text.to_owned();
        for edit in style.tidy(&Text::new(text)).into_iter().rev() {
            result.replace_range(edit.range, &edit.replacement);
        }
        result
    }

    #[test]
    fn nothing_changes_unless_asked() {
        let style = FileStyle::of(Path::new("/nowhere/a.rs"), &preferences());
        assert!(style.tidy(&Text::new("a  \r\nb\nc")).is_empty());
    }

    #[test]
    fn trailing_spaces_the_final_newline_and_line_endings() {
        let mut style = FileStyle::of(Path::new("/nowhere/a.rs"), &preferences());
        style.trim_trailing_whitespace = true;
        style.insert_final_newline = true;
        assert_eq!(tidied(&style, "a \t\r\n\t\nlast  "), "a\r\n\nlast\n");
        assert_eq!(tidied(&style, "a\n   "), "a\n", "no second empty line");
        assert_eq!(tidied(&style, ""), "");
        style.line_ending = Some("\r\n");
        assert_eq!(tidied(&style, "a \nb\r\nc"), "a\r\nb\r\nc\r\n");
    }

    #[test]
    fn editorconfig_wins_and_the_nearest_one_wins() {
        let folder =
            std::env::temp_dir().join(format!("ce-editorconfig-{}", uuid::Uuid::new_v4()));
        let inner = folder.join("inner");
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(
            folder.join(".editorconfig"),
            "root = true\n[*]\nindent_style = tab\ntab_width = 8\nmax_line_length = 100\n\
             trim_trailing_whitespace = true\nend_of_line = crlf\n",
        )
        .unwrap();
        std::fs::write(
            inner.join(".editorconfig"),
            "[*.rs]\nindent_style = space\nindent_size = 2\ninsert_final_newline = true\n",
        )
        .unwrap();

        let rust = FileStyle::of(&inner.join("a.rs"), &preferences());
        assert_eq!(rust.indent, Some(IndentStyle::Spaces));
        assert_eq!(rust.tab_width, 2);
        assert_eq!(rust.max_line_length, Some(100));
        assert_eq!(rust.line_ending, Some("\r\n"));
        assert!(rust.trim_trailing_whitespace && rust.insert_final_newline);

        let markdown = FileStyle::of(&folder.join("a.md"), &preferences());
        assert_eq!(markdown.indent, Some(IndentStyle::Tabs));
        assert_eq!(markdown.tab_width, 8);
        assert!(!markdown.insert_final_newline);
        std::fs::remove_dir_all(&folder).ok();
    }

    #[test]
    fn the_trim_setting_leaves_markdown_alone() {
        let mut preferences = preferences();
        preferences.trim_trailing_whitespace = true;
        let of = |name: &str| FileStyle::of(&Path::new("/nowhere").join(name), &preferences);
        assert!(of("a.rs").trim_trailing_whitespace);
        assert!(!of("a.md").trim_trailing_whitespace);
    }
}
