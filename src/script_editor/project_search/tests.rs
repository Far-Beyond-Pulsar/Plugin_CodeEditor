//! Find in Files through the editor: the key, the results and opening one.

#![expect(clippy::disallowed_methods, reason = "the test makes its own files")]

use super::*;
use crate::script_editor::follow_tests::{open_tabs, tab};
use crate::script_editor::ScriptEditor;
// `gpui::*` brings a `test` attribute that would shadow the built-in one.
use core::prelude::v1::test;

#[gpui::test]
fn the_key_opens_the_search_and_a_match_opens_its_file(cx: &mut TestAppContext) {
    let _guard = crate::script_editor::ai::tools::lock_tests();
    cx.update(ui::init);
    let root = std::env::temp_dir().join(format!("pulsar_find_ui_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let open = root.join("a.txt");
    let other = root.join("b.txt");
    std::fs::write(&open, "nothing here\n").unwrap();
    std::fs::write(&other, "first\n  the needle\n").unwrap();

    let (editor, cx) = open_tabs(std::slice::from_ref(&open), cx);
    editor.update_in(cx, |editor, window, cx| {
        editor.set_project_path(root.clone(), window, cx);
    });
    cx.run_until_parked();
    // The focus is in the open file's text.
    cx.simulate_keystrokes("secondary-shift-f");
    let search = editor
        .read_with(cx, |editor: &ScriptEditor, _| {
            editor
                .project_search
                .as_ref()
                .map(|(search, _)| search.clone())
        })
        .expect("the search is shown");
    cx.simulate_input("needle");

    // The files are read on a thread of the search's own.
    let mut done = false;
    for _ in 0..500 {
        cx.executor().advance_clock(PAUSE);
        cx.run_until_parked();
        done = search.read_with(cx, |search, _| matches!(search.status, Status::Done(_)));
        if done {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(done);
    search.update(cx, |search, cx| {
        assert_eq!((search.matches, search.files.len()), (1, 1));
        search.open(0, 0, cx);
    });
    cx.run_until_parked();
    assert!(tab(&editor, &other, cx).is_some());
    // Escape, from the search bar, closes it.
    search.update_in(cx, |search, window, cx| search.focus(window, cx));
    cx.run_until_parked();
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(editor.read_with(cx, |editor: &ScriptEditor, _| editor
        .project_search
        .is_none()));
    std::fs::remove_dir_all(&root).unwrap();
}
