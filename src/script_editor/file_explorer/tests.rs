//! The editor's open tabs when the explorer renames, moves or deletes their
//! files.

use super::*;
use crate::script_editor::ai::tools::lock_tests;
use crate::script_editor::follow_tests::{close, open_tabs, tab, type_into};
use crate::script_editor::ScriptEditor;
// `gpui::*` brings a `test` attribute that would shadow the built-in one.
use core::prelude::v1::test;

/// A fresh folder holding `files`, each with its own name as text.
fn project(name: &str, files: &[&str]) -> PathBuf {
    let root = std::env::temp_dir().join(format!("pulsar_explorer_{}_{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    for file in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, file).unwrap();
    }
    root
}

/// Do `act` with the explorer of `editor`, as its actions do.
fn explore(
    editor: &Entity<ScriptEditor>,
    cx: &mut VisualTestContext,
    act: impl FnOnce(&mut FileExplorer, &mut Window, &mut Context<FileExplorer>),
) {
    let explorer = editor.read_with(cx, |editor, _| editor.get_file_explorer().clone());
    cx.update(|window, cx| explorer.update(cx, |explorer, cx| act(explorer, window, cx)));
    cx.run_until_parked();
}

/// Rename `path` to `name` through the inline input.
fn rename(editor: &Entity<ScriptEditor>, path: &Path, name: &str, cx: &mut VisualTestContext) {
    explore(editor, cx, |explorer, window, cx| {
        explorer.start_rename(path.to_path_buf(), window, cx);
        let input = explorer.rename_input.clone().expect("a rename started");
        input.update(cx, |input, cx| input.set_value(name, window, cx));
    });
    explore(editor, cx, |explorer, _, cx| explorer.commit_rename(cx));
}

fn cut_and_paste(
    editor: &Entity<ScriptEditor>,
    path: &Path,
    folder: &Path,
    cx: &mut VisualTestContext,
) {
    explore(editor, cx, |explorer, window, cx| {
        explorer.cut_file(path.to_path_buf(), window, cx);
        explorer.paste_file(folder.to_path_buf(), window, cx);
    });
}

fn save(editor: &Entity<ScriptEditor>, path: &Path, cx: &mut VisualTestContext) {
    let text_editor = editor.read_with(cx, |editor, _| editor.get_text_editor().clone());
    assert!(text_editor.update(cx, |editor, cx| editor.save_path(path, cx)));
    cx.run_until_parked();
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[gpui::test]
fn a_tab_follows_its_file_and_saves_under_the_new_name(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    cx.update(|cx| ui::init(cx));
    let root = project("rename", &["a.txt"]);
    let (a, b) = (root.join("a.txt"), root.join("b.txt"));
    let (editor, cx) = open_tabs(&[a.clone()], cx);
    let tab_a = tab(&editor, &a, cx).expect("a tab for the file");
    type_into(&editor, &a, "mine ", cx);

    rename(&editor, &a, "b.txt", cx);
    assert_eq!(tab(&editor, &b, cx), Some(tab_a), "the same tab");
    save(&editor, &b, cx);
    assert_eq!(read(&b), "mine a.txt");
    assert!(!a.exists(), "the old file is not written again");
    close(editor, cx);
}

/// The tabs of the other editors, `kept.txt` open in one.
struct OtherTabs(std::rc::Rc<std::cell::RefCell<Vec<(PathBuf, PathBuf)>>>);

impl ui_common::file_tabs::FileTabs for OtherTabs {
    fn rename_refused(&self, path: &Path, _: &App) -> Option<String> {
        path.ends_with("kept.txt").then(|| "open".to_string())
    }

    fn update_refused(&self, _: &[PathBuf], _: &App) -> Option<String> {
        None
    }

    fn renamed(&self, from: &Path, to: &Path, _: &mut App) {
        self.0
            .borrow_mut()
            .push((from.to_path_buf(), to.to_path_buf()));
    }
}

#[gpui::test]
fn the_other_editors_are_asked_before_and_told_after(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    cx.update(|cx| ui::init(cx));
    let told = std::rc::Rc::default();
    let root = project("others", &["a.txt", "kept.txt", "x/c.txt"]);
    let (a, b, kept, x) = (
        root.join("a.txt"),
        root.join("b.txt"),
        root.join("kept.txt"),
        root.join("x"),
    );
    let (editor, cx) = open_tabs(&[], cx);
    let other = OtherTabs(std::rc::Rc::clone(&told));
    cx.update(|window, cx| ui_common::file_tabs::install(other, window.window_handle(), cx));

    rename(&editor, &kept, "new.txt", cx);
    cut_and_paste(&editor, &kept, &x, cx);
    assert!(kept.exists(), "neither renamed nor moved");
    rename(&editor, &a, "b.txt", cx);
    cut_and_paste(&editor, &b, &x, cx);
    let moved = x.join("b.txt");
    assert_eq!(*told.borrow(), [(a, b.clone()), (b, moved)]);
    close(editor, cx);
}

#[gpui::test]
fn tabs_follow_a_renamed_folder(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    cx.update(|cx| ui::init(cx));
    let root = project("folder", &["x/a.txt"]);
    let a = root.join("x").join("a.txt");
    let (editor, cx) = open_tabs(&[a.clone()], cx);
    let tab_a = tab(&editor, &a, cx).expect("a tab for the file");

    rename(&editor, &root.join("x"), "y", cx);
    let moved = root.join("y").join("a.txt");
    assert_eq!(tab(&editor, &moved, cx), Some(tab_a));
    close(editor, cx);
}

#[gpui::test]
fn a_tab_follows_a_cut_and_paste(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    cx.update(|cx| ui::init(cx));
    let root = project("cut", &["a.txt", "x/b.txt"]);
    let (a, x) = (root.join("a.txt"), root.join("x"));
    let (editor, cx) = open_tabs(&[a.clone()], cx);
    let tab_a = tab(&editor, &a, cx).expect("a tab for the file");

    cut_and_paste(&editor, &a, &x, cx);
    assert_eq!(tab(&editor, &x.join("a.txt"), cx), Some(tab_a));
    assert_eq!(tab(&editor, &a, cx), None);
    close(editor, cx);
}

#[gpui::test]
fn a_delete_closes_a_clean_tab_and_keeps_unsaved_edits(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    cx.update(|cx| ui::init(cx));
    let root = project("delete", &["a.txt", "b.txt"]);
    let (a, b) = (root.join("a.txt"), root.join("b.txt"));
    let (editor, cx) = open_tabs(&[a.clone(), b.clone()], cx);
    type_into(&editor, &b, "mine ", cx);

    for path in [&a, &b] {
        explore(&editor, cx, |explorer, window, cx| {
            explorer.delete_file(path.clone(), window, cx)
        });
        assert!(!path.exists());
    }
    assert_eq!(tab(&editor, &a, cx), None);
    assert!(tab(&editor, &b, cx).is_some());
    close(editor, cx);
}

#[gpui::test]
fn new_and_pasted_files_take_no_name_of_an_open_tab(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    cx.update(|cx| ui::init(cx));
    let files = ["new_file.rs", "x/new_file.txt", "x/a.txt", "x/y/b.txt"];
    let root = project("held", &files);
    for file in ["a.txt", "y/b.txt"] {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "other").unwrap();
    }
    let x = root.join("x");
    let open: Vec<PathBuf> = files
        .iter()
        .map(|file| {
            file.split('/')
                .fold(root.clone(), |path, name| path.join(name))
        })
        .collect();
    let (editor, cx) = open_tabs(&open, cx);
    for path in &open {
        type_into(&editor, path, "mine ", cx);
        std::fs::remove_file(path).unwrap();
    }
    std::fs::remove_dir(x.join("y")).unwrap();

    explore(&editor, cx, |explorer, window, cx| {
        explorer.project_root = Some(root.clone());
        explorer.create_new_file(window, cx);
        explorer.create_file_in_directory(x.clone(), window, cx);
        explorer.finish_rename_session(cx);
        for source in ["a.txt", "y"] {
            explorer.copy_file(root.join(source), window, cx);
            explorer.paste_file(x.clone(), window, cx);
        }
    });
    for path in &open {
        assert!(!path.exists(), "{path:?} is held by its tab");
        assert!(tab(&editor, path, cx).is_some());
    }
    for (file, text) in [
        ("new_file copy.rs", ""),
        ("x/new_file copy.txt", ""),
        ("x/a copy.txt", "other"),
        ("x/y copy/b.txt", "other"),
    ] {
        assert_eq!(read(&root.join(file)), text, "{file}");
    }
    close(editor, cx);
}

/// A rename to `name` is refused: the input stays open, marked.
fn assert_rename_refused(
    editor: &Entity<ScriptEditor>,
    path: &Path,
    name: &str,
    cx: &mut VisualTestContext,
) {
    rename(editor, path, name, cx);
    explore(editor, cx, |explorer, _, cx| {
        assert!(explorer.rename_invalid, "{name} is refused");
        explorer.finish_rename_session(cx);
    });
    assert!(path.exists() && tab(editor, path, cx).is_some());
}

#[gpui::test]
fn a_file_that_is_there_is_not_replaced(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    cx.update(|cx| ui::init(cx));
    let root = project("taken", &["a.txt", "b.txt", "x/b.txt"]);
    let (a, b, x) = (root.join("a.txt"), root.join("b.txt"), root.join("x"));
    let (editor, cx) = open_tabs(&[a.clone(), b.clone()], cx);

    assert_rename_refused(&editor, &a, "b.txt", cx);
    cut_and_paste(&editor, &b, &x, cx);
    assert_eq!(
        (read(&b), read(&x.join("b.txt"))),
        ("b.txt".into(), "x/b.txt".into())
    );
    assert!(tab(&editor, &b, cx).is_some());

    // A file is not in its own way when only the case of its name changes.
    rename(&editor, &b, "B.txt", cx);
    assert!(tab(&editor, &root.join("B.txt"), cx).is_some());
    close(editor, cx);
}

#[gpui::test]
fn a_tab_with_unsaved_edits_keeps_its_name_without_a_file(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    cx.update(|cx| ui::init(cx));
    let root = project("unsaved", &["a.txt", "b.txt"]);
    let (a, b) = (root.join("a.txt"), root.join("b.txt"));
    let (editor, cx) = open_tabs(&[a.clone(), b.clone()], cx);
    type_into(&editor, &b, "mine ", cx);
    std::fs::remove_file(&b).unwrap();

    assert_rename_refused(&editor, &a, "b.txt", cx);
    // Its own unsaved edits don't hold a file in place.
    type_into(&editor, &a, "mine ", cx);
    rename(&editor, &a, "c.txt", cx);
    assert!(tab(&editor, &root.join("c.txt"), cx).is_some());
    close(editor, cx);
}

#[test]
fn a_file_shows_the_icon_of_its_registered_type() {
    let mut registry = FileTypeRegistry::new();
    let mut file_type = crate::file_types::file_types().remove(0);
    file_type.extension = "zzz".into();
    file_type.icon = IconName::Notes;
    registry.register(file_type, plugin_editor_api::PluginId::new("test"));

    let icon = |name: &str| file_icon(Path::new(name), Some(&registry));
    assert!(matches!(icon("a.zzz"), IconName::Notes));
    // Nothing registers these here, whatever the explorer once listed.
    assert!(matches!(icon("a.rs"), IconName::Page));
    assert!(matches!(icon("a.html"), IconName::Page));
    assert!(matches!(icon("Makefile"), IconName::Page));

    // Without the editor's registry, the plugin's own types.
    assert!(matches!(file_icon(Path::new("a.rs"), None), IconName::Code));
    assert!(matches!(
        file_icon(Path::new("a.png"), None),
        IconName::Page
    ));
}
