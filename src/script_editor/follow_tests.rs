//! The dock's tabs when a workspace edit renames or deletes their files.

#![cfg_attr(test, expect(clippy::disallowed_methods))]

use super::*;
use mockaco_core::TextPosition;
use mockaco_gpui::intel::PositionEdit;
use pulsar_lsp::edit::{apply_workspace_edit_in_app, FileChange, WorkspaceEdit};
// `gpui::*` brings a `test` attribute that would shadow the built-in one.
use core::prelude::v1::test;

fn apply(cx: &mut VisualTestContext, change: FileChange) {
    let edit = WorkspaceEdit {
        changes: vec![change],
    };
    cx.update(|_, cx| apply_workspace_edit_in_app(&edit, cx))
        .expect("the edit applies");
    cx.run_until_parked();
}

#[gpui::test]
fn the_edit_host_finds_an_open_file_by_its_folder(cx: &mut TestAppContext) {
    let _guard = crate::script_editor::ai::tools::lock_tests();
    cx.update(ui::init);
    let root = std::env::temp_dir().join(format!("pulsar_open_in_{}", std::process::id()));
    let folder = root.join("x");
    std::fs::create_dir_all(&folder).unwrap();
    let file = folder.join("a.txt");
    std::fs::write(&file, "a").unwrap();
    let (editor, cx) = open_tabs(&[file.clone()], cx);
    let mut open_in = |path: &std::path::Path| {
        cx.update(|_, cx| {
            let host = cx.global::<pulsar_lsp::EditHost>().0.clone();
            host.open_in(path, cx)
        })
    };
    assert_eq!(open_in(&file), Some(file.clone()));
    assert_eq!(open_in(&folder), Some(file.clone()));
    assert_eq!(open_in(&root.join("x2")), None);
    close(editor, cx);
}

/// The tab of `path`, when the dock has one.
pub(super) fn tab(
    editor: &Entity<ScriptEditor>,
    path: &std::path::Path,
    cx: &mut VisualTestContext,
) -> Option<EntityId> {
    editor.read_with(cx, |editor, cx| {
        let panel = editor.file_panels.get(path)?.upgrade()?;
        assert_eq!(panel.read(cx).panel_file_path(cx).as_deref(), Some(path));
        let groups = editor.dock_area.read(cx).tab_panels(cx);
        ScriptEditor::group_of(&groups, &panel, cx)?;
        Some(panel.entity_id())
    })
}

/// An editor with a tab for each of `files`.
pub(super) fn open_tabs<'a>(
    files: &[PathBuf],
    cx: &'a mut TestAppContext,
) -> (Entity<ScriptEditor>, &'a mut VisualTestContext) {
    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let created = slot.clone();
    let open = files.to_vec();
    let (_root, cx) = cx.add_window_view(move |window, cx| {
        let editor = cx.new(|cx| ScriptEditor::new(window, cx));
        editor.update(cx, |editor, cx| {
            for path in open {
                editor.open_file(path, window, cx);
            }
        });
        *created.borrow_mut() = Some(editor.clone());
        ui::Root::new(editor.into(), window, cx)
    });
    let editor = slot.borrow_mut().take().expect("the editor was created");
    cx.run_until_parked();
    (editor, cx)
}

/// Close the window at the end of a test, still under the tests' lock: the chat
/// tools of another test would find the files open here.
pub(super) fn close(editor: Entity<ScriptEditor>, cx: &mut VisualTestContext) {
    let released = editor.downgrade();
    drop(editor);
    cx.update(|window, _| window.remove_window());
    cx.run_until_parked();
    assert!(released.upgrade().is_none(), "nothing keeps the editor");
}

/// Type `text` at the start of the open file `path`.
pub(super) fn type_into(
    editor: &Entity<ScriptEditor>,
    path: &std::path::Path,
    text: &str,
    cx: &mut VisualTestContext,
) {
    let start = TextPosition { line: 0, column: 0 };
    let typed = PositionEdit {
        start,
        end: start,
        new_text: text.to_string(),
    };
    let text_editor = editor.read_with(cx, |editor, _| editor.text_editor.clone());
    let view = text_editor
        .read_with(cx, |editor, _| editor.view_for(path))
        .expect("the file is open");
    view.update(cx, |view, cx| view.apply_position_edits(vec![typed], cx));
    cx.run_until_parked();
}

#[gpui::test]
fn tabs_follow_a_rename_and_close_on_a_delete(cx: &mut TestAppContext) {
    let _guard = ai::tools::lock_tests();
    cx.update(ui::init);
    let root = std::env::temp_dir().join(format!("pulsar_tabs_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let [a, b, c, moved] = ["a.txt", "b.txt", "c.txt", "moved.txt"].map(|name| root.join(name));
    for path in [&a, &b, &c] {
        std::fs::write(path, "text\n").unwrap();
    }

    let (editor, cx) = open_tabs(&[a.clone(), b.clone(), c.clone()], cx);
    let tab_a = tab(&editor, &a, cx).expect("a tab for the file");

    let rename = |from: &PathBuf, to: &PathBuf| FileChange::Rename {
        from: from.clone(),
        to: to.clone(),
        overwrite: true,
        ignore_if_exists: false,
    };
    apply(cx, rename(&a, &moved));
    assert_eq!(tab(&editor, &moved, cx), Some(tab_a), "the same tab");
    assert_eq!(tab(&editor, &a, cx), None);

    // Onto a file that is open: its tab goes, without taking the other along.
    apply(cx, rename(&moved, &b));
    assert_eq!(tab(&editor, &b, cx), Some(tab_a));
    assert_eq!(editor.read_with(cx, |e, _| e.file_panels.len()), 2);

    let delete = |path: &PathBuf| FileChange::Delete {
        path: path.clone(),
        ignore_if_not_exists: false,
    };
    apply(cx, delete(&b));
    assert_eq!(tab(&editor, &b, cx), None, "a clean file's tab closes");

    type_into(&editor, &c, "mine ", cx);
    apply(cx, delete(&c));
    assert!(tab(&editor, &c, cx).is_some(), "unsaved edits keep theirs");
    close(editor, cx);
}
