//! A tab and its file on disk, and `code_editor_save`. No watcher runs here:
//! the tests hand `take_disk` what a read after a change would.

use super::disk::OnDisk;
use super::{shared, TextEditor};
use crate::script_editor::ai::tools::{execute_ai_tool, lock_tests};
use gpui::*;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
// `gpui::*` brings a `test` attribute that would shadow the built-in one that
// `#[gpui::test]` expands to.
use core::prelude::v1::test;

const SOURCE: &str = "fn a() {}\nfn b() {}\n";
const OTHER: &str = "fn a() {}\nfn c() {}\n";

struct Host;

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

fn folder(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("pulsar_disk_{}_{name}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn editor_in(cx: &mut VisualTestContext, path: &Path) -> Entity<TextEditor> {
    let editor = cx.update(|window, app| {
        let editor = app.new(|cx| TextEditor::new_with_settings(window, cx, Default::default()));
        editor.update(app, |editor, cx| {
            editor.open_file(path.to_path_buf(), window, cx)
        });
        editor
    });
    cx.run_until_parked();
    editor
}

fn open<'a>(
    cx: &'a mut TestAppContext,
    name: &str,
) -> (Entity<TextEditor>, PathBuf, &'a mut VisualTestContext) {
    cx.update(|cx| ui::init(cx));
    // A save ends on the writes thread.
    cx.executor().allow_parking();
    let path = folder(name).join("sample.rs");
    std::fs::write(&path, SOURCE).unwrap();
    let (_host, vcx) = cx.add_window_view(|_, _| Host);
    let editor = editor_in(vcx, &path);
    (editor, path, vcx)
}

fn text(editor: &Entity<TextEditor>, path: &Path, cx: &mut VisualTestContext) -> String {
    let view = editor.read_with(cx, |editor, _| editor.view_for(path).unwrap());
    view.read_with(cx, |view, _| view.text())
}

/// Types so that the file holds `target` in the view.
fn type_text(
    editor: &Entity<TextEditor>,
    path: &Path,
    target: &str,
    cx: &mut VisualTestContext,
) {
    let view = editor.read_with(cx, |editor, _| editor.view_for(path).unwrap());
    let current = view.read_with(cx, |view, _| view.text());
    cx.update(|_, app| shared::set_text(&view, &current, target, app));
    cx.run_until_parked();
}

/// Another program wrote `content`, and the editor read it.
fn written_elsewhere(
    editor: &Entity<TextEditor>,
    path: &Path,
    content: &str,
    cx: &mut VisualTestContext,
) {
    std::fs::write(path, content).unwrap();
    let view = editor.read_with(cx, |editor, _| editor.view_for(path).unwrap());
    editor.update(cx, |editor, cx| {
        editor.take_disk(view.entity_id(), Ok(content.to_owned()), cx)
    });
    cx.run_until_parked();
}

fn state(editor: &Entity<TextEditor>, cx: &mut VisualTestContext) -> (bool, OnDisk) {
    editor.read_with(cx, |editor, _| {
        let file = &editor.open_files[0];
        (file.is_modified, file.on_disk)
    })
}

fn run_tool(
    cx: &mut VisualTestContext,
    path: &Path,
    tool: &'static str,
    args: Value,
) -> Result<Value, String> {
    let path = path.to_path_buf();
    let worker = std::thread::spawn(move || {
        execute_ai_tool(&path, tool, args).map_err(|error| error.to_string())
    });
    while !worker.is_finished() {
        cx.run_until_parked();
        std::thread::yield_now();
    }
    worker.join().expect("tool thread")
}

#[gpui::test]
fn a_tab_with_no_edits_takes_what_another_program_wrote(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    let (editor, path, cx) = open(cx, "clean");
    written_elsewhere(&editor, &path, OTHER, cx);
    assert_eq!(text(&editor, &path, cx), OTHER);
    assert_eq!(state(&editor, cx), (false, OnDisk::Same));
}

#[gpui::test]
fn a_tab_with_edits_keeps_them_and_saving_still_asks(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    let (editor, path, cx) = open(cx, "edited");
    type_text(&editor, &path, "fn mine() {}\n", cx);
    written_elsewhere(&editor, &path, OTHER, cx);
    assert_eq!(text(&editor, &path, cx), "fn mine() {}\n");
    assert_eq!(state(&editor, cx), (true, OnDisk::Changed));

    let error = run_tool(cx, &path, "code_editor_save", json!({})).unwrap_err();
    assert!(error.contains("changed on disk"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), OTHER);

    // The file is put back as the tab read it.
    written_elsewhere(&editor, &path, SOURCE, cx);
    assert_eq!(state(&editor, cx), (true, OnDisk::Same));
}

#[gpui::test]
fn a_removed_file_leaves_the_tab_and_is_not_written_back(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    let (editor, path, cx) = open(cx, "removed");
    type_text(&editor, &path, OTHER, cx);
    std::fs::remove_file(&path).unwrap();
    let view = editor.read_with(cx, |editor, _| editor.view_for(&path).unwrap());
    editor.update(cx, |editor, cx| {
        editor.take_disk(view.entity_id(), Err(("gone".to_owned(), false)), cx)
    });
    assert_eq!(state(&editor, cx), (true, OnDisk::Removed));
    assert_eq!(text(&editor, &path, cx), OTHER);
    assert!(run_tool(cx, &path, "code_editor_save", json!({})).is_err());
    assert!(!path.exists());
}

#[gpui::test]
fn a_tab_of_a_missing_file_takes_it_when_it_appears(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    let (_first, path, cx) = open(cx, "appears");
    let missing = path.with_file_name("later.rs");
    let _ = std::fs::remove_file(&missing);
    let editor = editor_in(cx, &missing);
    assert_eq!(state(&editor, cx), (false, OnDisk::Removed));
    written_elsewhere(&editor, &missing, OTHER, cx);
    assert_eq!(text(&editor, &missing, cx), OTHER);
    assert_eq!(state(&editor, cx), (false, OnDisk::Same));
}

#[gpui::test]
fn save_writes_the_only_unsaved_file_of_all_the_tabs(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    let (first, path, cx) = open(cx, "save");
    let other = path.with_file_name("other.rs");
    std::fs::write(&other, SOURCE).unwrap();
    let second = editor_in(cx, &other);

    let listed = run_tool(cx, &path, "code_editor_list_open_files", json!({})).unwrap();
    let files = listed["files"].as_array().unwrap();
    assert_eq!(files.len(), 2);
    assert!(files.iter().all(|file| file["on_disk"] == "unknown"));

    let error = run_tool(cx, &path, "code_editor_save", json!({})).unwrap_err();
    assert!(error.contains("No open file has unsaved edits"), "{error}");

    type_text(&second, &other, OTHER, cx);
    let saved = run_tool(cx, Path::new(""), "code_editor_save", json!({})).unwrap();
    assert_eq!(saved["saved"], true);
    assert_eq!(saved["bytes"], OTHER.len());
    assert_eq!(std::fs::read_to_string(&other).unwrap(), OTHER);
    assert_eq!(state(&second, cx), (false, OnDisk::Same));

    type_text(&first, &path, OTHER, cx);
    type_text(&second, &other, SOURCE, cx);
    let error = run_tool(cx, &path, "code_editor_save", json!({})).unwrap_err();
    assert!(error.contains("Several open files"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), SOURCE);
}

#[gpui::test]
fn save_refuses_a_closed_file_and_one_under_review(cx: &mut TestAppContext) {
    let _guard = lock_tests();
    let (_editor, path, cx) = open(cx, "refused");
    let closed = path.with_file_name("closed.rs");
    std::fs::write(&closed, SOURCE).unwrap();
    let args = json!({ "path": closed.display().to_string() });
    let error = run_tool(cx, &path, "code_editor_save", args).unwrap_err();
    assert!(error.contains("is not open"), "{error}");

    run_tool(
        cx,
        &path,
        "code_editor_propose_edit",
        json!({ "start_line": 2, "end_line": 2, "new_text": "fn c() {}" }),
    )
    .unwrap();
    let args = json!({ "path": path.display().to_string() });
    let error = run_tool(cx, &path, "code_editor_save", args).unwrap_err();
    assert!(error.contains("waiting for the user's review"), "{error}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), SOURCE);
}
