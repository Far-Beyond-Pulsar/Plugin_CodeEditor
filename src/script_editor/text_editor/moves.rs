//! Open files that are renamed or deleted under the editor, by a workspace edit
//! (a language server's rename or refactor) or in the file explorer, which has
//! changed the disk by the time this is told.
//!
//! A renamed file keeps its view, text, history and unsaved edits under the new
//! path. A deleted one closes, unless it has unsaved edits: closing such a tab
//! asks first elsewhere too.
//!
//! The paths change at once, so the next step of the same workspace edit finds
//! the buffers. The language servers hear of it in a deferred call: a server
//! can ask for the edit itself (`workspace/applyEdit`), which is applied while
//! that server is being updated and so cannot be read. Everything is closed
//! under its old path, in every editor, before anything opens under its new
//! one, because files can swap names within one edit.

use super::{lsp, shared, TextEditor};
use crate::script_editor::ai::tools as ai_tools;
use gpui::*;
use pulsar_lsp::{path_key, LanguageServer};
use std::path::{is_separator, Path, PathBuf, MAIN_SEPARATOR};

/// What renamed and closed files have left for the deferred call.
#[derive(Default)]
pub(super) struct Moves {
    /// The paths files were open under, with the server that has them open.
    left: Vec<(PathBuf, Option<Entity<LanguageServer>>)>,
    /// The views of the files that have a new path.
    moved: Vec<EntityId>,
}

/// The open file with unsaved edits that a rename of `from` to `to` would
/// replace, if there is one: such a rename is to be refused.
pub(in crate::script_editor) fn unsaved_at(from: &Path, to: &Path, cx: &App) -> Option<PathBuf> {
    sharing_editors(cx).into_iter().find_map(|editor| {
        let files = &editor.read(cx).open_files;
        files
            .iter()
            .find(|file| file.is_modified && replaces(from, to, &file.path))
            .map(|file| file.path.clone())
    })
}

/// The open file that is `path` or, when that is a folder, in it.
pub(in crate::script_editor) fn open_in(path: &Path, cx: &App) -> Option<PathBuf> {
    sharing_editors(cx).into_iter().find_map(|editor| {
        let files = &editor.read(cx).open_files;
        files
            .iter()
            .find(|file| holds(path, &file.path))
            .map(|file| file.path.clone())
    })
}

/// `from`, a file or a folder, is now `to` on disk.
pub(in crate::script_editor) fn renamed(from: &Path, to: &Path, cx: &mut App) {
    let editors = sharing_editors(cx);
    for editor in &editors {
        editor.update(cx, |editor, cx| editor.close_replaced(from, to, cx));
    }
    for editor in &editors {
        editor.update(cx, |editor, cx| editor.follow_rename(from, to, cx));
    }
    cx.defer(finish);
}

/// `path`, a file or a folder, is gone from disk.
pub(in crate::script_editor) fn deleted(path: &Path, cx: &mut App) {
    for editor in sharing_editors(cx) {
        editor.update(cx, |editor, cx| editor.close_deleted(path, cx));
    }
    cx.defer(finish);
}

fn finish(cx: &mut App) {
    let editors = sharing_editors(cx);
    for editor in &editors {
        editor.update(cx, |editor, cx| editor.close_left(cx));
    }
    for editor in &editors {
        editor.update(cx, |editor, cx| editor.open_moved(cx));
    }
}

/// The editors whose files are the ones on disk: a diff view shows history.
fn sharing_editors(cx: &App) -> Vec<Entity<TextEditor>> {
    lsp::live_editors(cx)
        .into_iter()
        .filter(|editor| editor.read(cx).shares)
        .collect()
}

impl TextEditor {
    /// The text of `view` was changed by something other than the user.
    pub(super) fn mark_modified(&mut self, view: EntityId, cx: &mut Context<Self>) {
        if let Some(index) = self.index_of_view(view) {
            self.open_files[index].is_modified = true;
            cx.notify();
        }
    }

    /// Close the files `to` had before the rename: `from` replaced them.
    fn close_replaced(&mut self, from: &Path, to: &Path, cx: &mut Context<Self>) {
        for index in (0..self.open_files.len()).rev() {
            if replaces(from, to, &self.open_files[index].path) {
                self.close_gone(index, cx);
            }
        }
    }

    fn follow_rename(&mut self, from: &Path, to: &Path, cx: &mut Context<Self>) {
        for index in (0..self.open_files.len()).rev() {
            let Some(path) = renamed_path(&self.open_files[index].path, from, to) else {
                continue;
            };
            let key = path_key(&path);
            let taken = self
                .open_files
                .iter()
                .enumerate()
                .any(|(other, file)| other != index && path_key(&file.path) == key);
            if taken {
                // Unsaved edits hold the new name in this editor, and two tabs
                // cannot share a path.
                self.close_gone(index, cx);
            } else {
                self.move_file(index, path, cx);
            }
        }
        let listed = self.locations.as_mut().and_then(|list| list.items.as_mut());
        for item in listed.into_iter().flatten() {
            if let Some(path) = renamed_path(&item.path, from, to) {
                item.path = path;
            }
        }
    }

    fn close_deleted(&mut self, path: &Path, cx: &mut Context<Self>) {
        for index in (0..self.open_files.len()).rev() {
            if contains(path, &self.open_files[index].path) {
                self.close_gone(index, cx);
            }
        }
    }

    /// File `index` is no longer on disk under its path: close it, unless that
    /// would lose unsaved edits.
    fn close_gone(&mut self, index: usize, cx: &mut Context<Self>) {
        let file = &mut self.open_files[index];
        if file.is_modified {
            // No text it can come back to is a saved one any more.
            if let Some(state) = file.shared.as_mut() {
                state.saved = None;
            }
            return;
        }
        let file = self.take_file(index, cx);
        let server = file.server.clone().filter(|_| file.lsp_open);
        self.moves.left.push((file.path.clone(), server));
    }

    fn move_file(&mut self, index: usize, path: PathBuf, cx: &mut Context<Self>) {
        let file = &mut self.open_files[index];
        let old = std::mem::replace(&mut file.path, path.clone());
        let server = file.server.take().filter(|_| file.lsp_open);
        file.lsp_open = false;
        // A read under way is of the old path.
        file.rereading = None;
        shared::leave(file, cx);
        let view = file.view.clone();
        let loading = file.loading.is_some();

        ai_tools::unregister(&old);
        ai_tools::register(&path, self.ai_requests.clone());
        self.watch_disk(index, cx);
        view.update(cx, |view, cx| {
            view.set_language(ui_common::code_language::language_for(&path), cx);
            view.set_pair_rules(super::pair_rules(&path), cx);
            // Until a server has it under the new name.
            view.set_language_intelligence(false, cx);
            view.set_diagnostics(Vec::new(), cx);
        });
        // The new name may fall under other `.editorconfig` sections.
        self.apply_style(&path, &view, cx);
        if self.focused.as_ref() == Some(&old) {
            self.focused = Some(path.clone());
        }
        if let Some(list) = self.locations.as_mut().filter(|list| list.origin == old) {
            list.origin = path;
        }
        self.moves.left.push((old, server));
        self.moves.moved.push(view.entity_id());
        if loading {
            // The read under way is of the old path.
            self.start_loading(index, cx);
        }
        cx.notify();
    }

    fn close_left(&mut self, cx: &mut Context<Self>) {
        for (path, server) in std::mem::take(&mut self.moves.left) {
            self.lsp_close_document(&path, server.as_ref(), cx);
        }
    }

    fn open_moved(&mut self, cx: &mut Context<Self>) {
        let moved = std::mem::take(&mut self.moves.moved);
        if moved.is_empty() {
            return;
        }
        self.sync_session(cx);
        self.lsp_open_pending(cx);
        for view in moved {
            let Some(index) = self.index_of_view(view) else {
                continue;
            };
            if self.open_files[index].loading.is_none() {
                self.lsp_check(index, cx);
            }
            self.publish_selection(index, cx);
        }
    }
}

/// The parts of `path` between its separators. `None` for a path that is not
/// Unicode, which no server can name.
fn segments(path: &Path) -> Option<Vec<&str>> {
    let path = path.to_str()?.trim_end_matches(is_separator);
    (!path.is_empty()).then(|| path.split(is_separator).collect())
}

/// Whether `path` is `root` or in it, by their segments: a server spells both
/// its own way (`c:/a/b.rs` for `C:\a\b.rs`).
fn starts_with(path: &[&str], root: &[&str]) -> bool {
    path.len() >= root.len() && path.iter().zip(root).all(|(a, b)| same_name(a, b))
}

fn same_name(a: &str, b: &str) -> bool {
    path_key(Path::new(a)) == path_key(Path::new(b))
}

fn contains(root: &Path, path: &Path) -> bool {
    segments(path)
        .zip(segments(root))
        .is_some_and(|(path, root)| starts_with(&path, &root))
}

/// Whether `open` is `path` or in it. A path that is not Unicode is only found by
/// its own name.
fn holds(path: &Path, open: &Path) -> bool {
    contains(path, open) || path_key(path) == path_key(open)
}

/// Whether a rename of `from` to `to` puts something else at `path`. A rename
/// that only changes case does not: `path` is then in both.
fn replaces(from: &Path, to: &Path, path: &Path) -> bool {
    contains(to, path) && !contains(from, path)
}

/// What the file `open` is called after `from`, it or a folder it is in, became
/// `to`; `None` when it is neither. The folders both share keep the spelling of
/// `open`, which other parts of the editor look it up by.
fn renamed_path(open: &Path, from: &Path, to: &Path) -> Option<PathBuf> {
    let separator = open
        .to_str()?
        .chars()
        .find(|c| is_separator(*c))
        .unwrap_or(MAIN_SEPARATOR);
    let (open, from, to) = (segments(open)?, segments(from)?, segments(to)?);
    if !starts_with(&open, &from) {
        return None;
    }
    // The new name itself is never taken from the old path: the rename may be
    // of its case only.
    let (name, parents) = to.split_last()?;
    let shared = parents
        .iter()
        .zip(&open)
        .take_while(|(new, old)| same_name(new, old))
        .count();
    let mut path = open[..shared].to_vec();
    path.extend(&parents[shared..]);
    path.push(*name);
    path.extend(&open[from.len()..]);
    Some(PathBuf::from(path.join(&separator.to_string())))
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui::*` brings a `test` attribute that would shadow the built-in one.
    use core::prelude::v1::test;

    fn renamed(open: &str, from: &str, to: &str) -> Option<String> {
        renamed_path(Path::new(open), Path::new(from), Path::new(to))
            .map(|path| path.to_string_lossy().into_owned())
    }

    #[test]
    fn a_renamed_file_and_the_files_of_a_renamed_folder_get_their_new_path() {
        assert_eq!(
            renamed("/p/src/a.rs", "/p/src/a.rs", "/p/src/b.rs").as_deref(),
            Some("/p/src/b.rs")
        );
        assert_eq!(
            renamed("/p/src/a/mod.rs", "/p/src/a/", "/p/lib/b").as_deref(),
            Some("/p/lib/b/mod.rs")
        );
        assert_eq!(renamed("/p/src/ab.rs", "/p/src/a", "/p/src/c"), None);
        assert_eq!(renamed("/p/src/a.rs", "/", "/q"), None);
        assert!(contains(Path::new("/p/src"), Path::new("/p/src/a.rs")));
        assert!(!contains(Path::new("/p/sr"), Path::new("/p/src/a.rs")));
    }

    #[cfg(windows)]
    #[test]
    fn an_open_file_whose_name_is_not_unicode_holds_that_name() {
        use std::os::windows::ffi::OsStringExt as _;
        let name = std::ffi::OsString::from_wide(&[0xD800, 0x61]);
        let open = Path::new(r"C:\p").join(name);
        assert!(open.to_str().is_none());
        assert!(holds(&open, &open));
        assert!(!holds(Path::new(r"C:\p\a"), &open));
    }

    #[cfg(windows)]
    #[test]
    fn a_renamed_path_keeps_the_spelling_of_the_folders_it_had() {
        assert_eq!(
            renamed(r"C:\Game\Src\a.rs", "c:/game/src/a.rs", "c:/game/src/b.rs").as_deref(),
            Some(r"C:\Game\Src\b.rs")
        );
        assert_eq!(
            renamed(r"C:\Game\a\x.rs", "c:/game/a", "c:/game/New/b").as_deref(),
            Some(r"C:\Game\New\b\x.rs")
        );
        // Only the case changes: the new one is what was asked for.
        assert_eq!(
            renamed(r"C:\Game\Door.rs", "c:/game/door.rs", "c:/game/door.rs").as_deref(),
            Some(r"C:\Game\door.rs")
        );
    }
}
