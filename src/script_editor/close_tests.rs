//! Closing with unsaved changes asks, and a save that fails loses nothing.

#![cfg_attr(test, expect(clippy::disallowed_methods))]

use super::follow_tests::{close, tab, type_into};
use super::*;
use std::cell::Cell;
use std::path::Path;
use std::rc::Rc;
use ui::ContextModal as _;
// `gpui::*` brings a `test` attribute that would shadow the built-in one.
use core::prelude::v1::test;

/// As the editor's root view does: the content, then the modals over it.
struct Host(Entity<ScriptEditor>);

impl Render for Host {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .relative()
            .size_full()
            .child(self.0.clone())
            .children(ui::Root::render_modal_layer(window, cx))
    }
}

fn open<'a>(
    files: &[PathBuf],
    cx: &'a mut TestAppContext,
) -> (Entity<ScriptEditor>, &'a mut VisualTestContext) {
    cx.update(ui::init);
    let slot = Rc::new(std::cell::RefCell::new(None));
    let created = slot.clone();
    let files = files.to_vec();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let editor = cx.new(|cx| ScriptEditor::new(window, cx));
        editor.update(cx, |editor, cx| {
            for path in files {
                editor.open_file(path, window, cx);
            }
        });
        *created.borrow_mut() = Some(editor.clone());
        let host = cx.new(|_| Host(editor));
        ui::Root::new(host.into(), window, cx)
    });
    let editor = slot.borrow_mut().take().expect("the editor was created");
    cx.run_until_parked();
    (editor, cx)
}

/// `names` as files holding `text`, in a fresh folder for `test`.
fn files<const N: usize>(test: &str, names: [&str; N]) -> [PathBuf; N] {
    let root = std::env::temp_dir().join(format!("pulsar_close_{}_{test}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    names.map(|name| {
        let path = root.join(name);
        std::fs::write(&path, "text\n").unwrap();
        path
    })
}

fn close_current(cx: &mut VisualTestContext) {
    cx.dispatch_action(CloseCurrentFile);
    cx.run_until_parked();
}

fn press(key: &str, cx: &mut VisualTestContext) {
    cx.simulate_keystrokes(key);
    cx.run_until_parked();
}

fn asking(cx: &mut VisualTestContext) -> bool {
    cx.update(|window, cx| window.has_active_modal(cx))
}

fn modified(editor: &Entity<ScriptEditor>, path: &Path, cx: &mut VisualTestContext) -> bool {
    editor.read_with(cx, |editor, cx| {
        editor.text_editor.read(cx).is_modified(path)
    })
}

fn on_disk(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[gpui::test]
fn closing_an_unsaved_file_asks_and_cancel_keeps_it(cx: &mut TestAppContext) {
    let _guard = ai::tools::lock_tests();
    let [a] = files("cancel", ["a.txt"]);
    let (editor, cx) = open(std::slice::from_ref(&a), cx);
    type_into(&editor, &a, "mine ", cx);

    close_current(cx);
    assert!(asking(cx));
    press("escape", cx);
    assert!(!asking(cx));
    assert!(tab(&editor, &a, cx).is_some());
    assert!(modified(&editor, &a, cx));
    assert_eq!(on_disk(&a), "text\n");

    // Enter saves, then closes.
    close_current(cx);
    press("enter", cx);
    assert_eq!(tab(&editor, &a, cx), None);
    assert_eq!(on_disk(&a), "mine text\n");
    close(editor, cx);
}

#[gpui::test]
fn discard_closes_without_saving(cx: &mut TestAppContext) {
    let _guard = ai::tools::lock_tests();
    let [a] = files("discard", ["a.txt"]);
    let (editor, cx) = open(std::slice::from_ref(&a), cx);
    type_into(&editor, &a, "mine ", cx);

    close_current(cx);
    let discard = cx.debug_bounds("close-discard").expect("a Discard button");
    cx.simulate_click(discard.center(), Modifiers::default());
    cx.run_until_parked();
    assert_eq!(tab(&editor, &a, cx), None);
    assert!(!modified(&editor, &a, cx));
    assert_eq!(on_disk(&a), "text\n");
    close(editor, cx);
}

#[gpui::test]
fn a_failed_save_says_so_and_keeps_the_file_open(cx: &mut TestAppContext) {
    let _guard = ai::tools::lock_tests();
    let [a] = files("failed", ["a.txt"]);
    let (editor, cx) = open(std::slice::from_ref(&a), cx);
    type_into(&editor, &a, "mine ", cx);
    // A folder where the file was: no save can write it.
    std::fs::remove_file(&a).unwrap();
    std::fs::create_dir(&a).unwrap();

    close_current(cx);
    press("enter", cx);
    assert!(tab(&editor, &a, cx).is_some());
    assert!(modified(&editor, &a, cx));
    let notes = cx.update(|window, cx| window.notifications(cx).len());
    assert_eq!(notes, 1);
    close(editor, cx);
}

#[gpui::test]
fn closing_the_editor_asks_and_save_writes_every_file(cx: &mut TestAppContext) {
    let _guard = ai::tools::lock_tests();
    let [a, b] = files("editor", ["a.txt", "b.txt"]);
    let (editor, cx) = open(&[a.clone(), b.clone()], cx);
    assert!(!editor.read_with(cx, |editor, cx| editor.tab_unsaved(cx)));
    type_into(&editor, &a, "one ", cx);
    type_into(&editor, &b, "two ", cx);
    assert!(editor.read_with(cx, |editor, cx| editor.tab_unsaved(cx)));

    let closed = Rc::new(Cell::new(false));
    let on_close = closed.clone();
    editor.update_in(cx, |editor, window, cx| {
        let close: CloseTab = Box::new(move |_, _| on_close.set(true));
        assert!(editor.confirm_close(close, window, cx));
    });
    cx.run_until_parked();
    assert!(asking(cx));
    press("enter", cx);
    assert!(closed.get());
    assert_eq!(on_disk(&a), "one text\n");
    assert_eq!(on_disk(&b), "two text\n");
    close(editor, cx);
}

/// Both ways of opening mark a file that is there but cannot be read, so that
/// saving the message shown in its place does not replace it.
#[gpui::test]
fn an_unreadable_file_is_never_saved_over(cx: &mut TestAppContext) {
    let _guard = crate::script_editor::ai::tools::lock_tests();
    let [opened, added] = files("unreadable", ["opened.rs", "added.rs"]);
    // Not UTF-8, so reading it as text fails.
    let bytes = [0xff, 0xfe, 0x00];
    std::fs::write(&opened, bytes).unwrap();
    std::fs::write(&added, bytes).unwrap();
    let (editor, cx) = open(&[opened.clone()], cx);
    let text_editor = editor.read_with(cx, |editor, _| editor.text_editor.clone());
    text_editor.update(cx, |editor, cx| editor.open_new_tab(added.clone(), cx));
    cx.run_until_parked();
    for path in [&opened, &added] {
        let saved = text_editor.update(cx, |editor, cx| editor.save_path(path, cx));
        cx.run_until_parked();
        assert!(!saved, "{path:?}");
        assert_eq!(std::fs::read(path).unwrap(), bytes, "{path:?}");
    }
}

fn click(button: &'static str, cx: &mut VisualTestContext) {
    let bounds = cx.debug_bounds(button).expect("the button is shown");
    cx.simulate_click(bounds.center(), Modifiers::default());
    cx.run_until_parked();
}

/// Someone else writes `path` while its tab has unsaved changes.
fn change_behind_the_editor(
    editor: &Entity<ScriptEditor>,
    path: &Path,
    cx: &mut VisualTestContext,
) {
    type_into(editor, path, "mine ", cx);
    std::fs::write(path, "theirs\n").unwrap();
    press("ctrl-s", cx);
}

#[gpui::test]
fn saving_over_a_file_changed_on_disk_asks_first(cx: &mut TestAppContext) {
    let _guard = crate::script_editor::ai::tools::lock_tests();
    let [file] = files("changed", ["a.txt"]);
    let (editor, cx) = open(&[file.clone()], cx);
    let read = || std::fs::read_to_string(&file).unwrap();

    change_behind_the_editor(&editor, &file, cx);
    assert!(asking(cx));
    assert_eq!(read(), "theirs\n");
    press("escape", cx);
    assert!(!asking(cx));
    assert_eq!(read(), "theirs\n");
    assert!(modified(&editor, &file, cx));

    press("ctrl-s", cx);
    click("changed-overwrite", cx);
    assert_eq!(read(), "mine text\n");
    assert!(!modified(&editor, &file, cx));

    change_behind_the_editor(&editor, &file, cx);
    click("changed-reload", cx);
    assert_eq!(read(), "theirs\n");
    assert!(!modified(&editor, &file, cx));
    close(editor, cx);
}

#[gpui::test]
fn the_panel_saves_for_a_caller_that_waits(cx: &mut TestAppContext) {
    let _guard = crate::script_editor::ai::tools::lock_tests();
    let [a, b] = files("save_tab", ["a.txt", "b.txt"]);
    let (editor, cx) = open(&[a.clone(), b.clone()], cx);
    type_into(&editor, &a, "one ", cx);
    type_into(&editor, &b, "two ", cx);
    std::fs::write(&b, "theirs\n").unwrap();

    let saved = cx.update(|window, cx| {
        editor.update(cx, |editor, cx| {
            assert!(editor.can_save_tab(cx));
            editor.save_tab(window, cx)
        })
    });
    let error = futures::executor::block_on(saved).unwrap_err();
    assert!(error.contains("b.txt"), "{error}");
    cx.run_until_parked();
    // The other file is written, the changed one is left and asked about.
    assert_eq!(std::fs::read_to_string(&a).unwrap(), "one text\n");
    assert_eq!(std::fs::read_to_string(&b).unwrap(), "theirs\n");
    assert!(asking(cx));
    press("escape", cx);
    close(editor, cx);
}

#[gpui::test]
fn the_line_commands_have_keys(cx: &mut TestAppContext) {
    let _guard = crate::script_editor::ai::tools::lock_tests();
    let [file] = files("line_keys", ["a.rs"]);
    let (editor, cx) = open(&[file.clone()], cx);
    let text = |cx: &mut VisualTestContext| {
        editor.read_with(cx, |editor, cx| {
            let view = editor.text_editor.read(cx).view_for(&file).unwrap();
            view.read(cx).text()
        })
    };
    press("ctrl-/", cx);
    assert_eq!(text(cx), "// text\n");
    press("shift-alt-down", cx);
    assert_eq!(text(cx), "// text\n// text\n");
    press("ctrl-shift-k", cx);
    assert_eq!(text(cx), "// text\n");
    // The caret is on the empty last line now.
    press("up", cx);
    press("alt-down", cx);
    assert_eq!(text(cx), "\n// text");
    press("alt-up", cx);
    assert_eq!(text(cx), "// text\n");
    press("alt-z", cx);
    editor.read_with(cx, |editor, cx| {
        let editor = editor.text_editor.read(cx);
        assert!(editor.word_wrap());
        let view = editor.view_for(&file).unwrap();
        assert!(view.read(cx).word_wrap());
        // The painted view wraps at its own width.
        assert!(view.read(cx).surface.wrap_width().is_some());
    });
    close(editor, cx);
}
