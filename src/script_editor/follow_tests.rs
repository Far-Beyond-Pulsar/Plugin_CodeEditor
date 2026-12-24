//! The dock's tabs when a workspace edit renames or deletes their files.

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

/// The tab of `path`, when the dock has one.
fn tab(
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

#[gpui::test]
fn tabs_follow_a_rename_and_close_on_a_delete(cx: &mut TestAppContext) {
    let _guard = ai::tools::lock_tests();
    cx.update(|cx| ui::init(cx));
    let root = std::env::temp_dir().join(format!("pulsar_tabs_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let [a, b, c, moved] = ["a.txt", "b.txt", "c.txt", "moved.txt"].map(|name| root.join(name));
    for path in [&a, &b, &c] {
        std::fs::write(path, "text\n").unwrap();
    }

    let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
    let created = slot.clone();
    let open = [a.clone(), b.clone(), c.clone()];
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
    let editor: Entity<ScriptEditor> = slot.borrow_mut().take().expect("the editor was created");
    cx.run_until_parked();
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

    let start = TextPosition { line: 0, column: 0 };
    let typed = PositionEdit {
        start,
        end: start,
        new_text: "mine ".to_string(),
    };
    let text_editor = editor.read_with(cx, |editor, _| editor.text_editor.clone());
    let view = text_editor
        .read_with(cx, |editor, _| editor.view_for(&c))
        .expect("the file is open");
    view.update(cx, |view, cx| view.apply_position_edits(vec![typed], cx));
    cx.run_until_parked();
    apply(cx, delete(&c));
    assert!(tab(&editor, &c, cx).is_some(), "unsaved edits keep theirs");
}
