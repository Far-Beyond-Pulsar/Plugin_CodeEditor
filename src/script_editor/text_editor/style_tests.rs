//! Saving: what is tidied, what `.editorconfig` asks for and formatting by a
//! language server (scripted, as in [`super::moves_tests`]).

use super::moves_tests::{wait_for, World};
use super::*;
use mockaco_core::{Selection, SelectionSet};
use mockaco_gpui::IndentStyle;
use plugin_editor_api::{EditorSettingValue, EditorSettingsSnapshot};
use serde_json::{json, Value};
use std::time::Duration;
// `super::*` brings in `gpui::*`, whose `test` attribute would shadow the
// built-in one that `#[gpui::test]` expands to, and recurse.
use core::prelude::v1::test;

fn settings(on: &[&str]) -> EditorSettingsSnapshot {
    EditorSettingsSnapshot::new(
        on.iter()
            .map(|key| (key.to_string(), EditorSettingValue::Boolean(true)))
            .collect(),
    )
}

impl World<'_> {
    fn view_of(&mut self, file: &str) -> Entity<WgpuiEditorView> {
        let path = self.root.join(file);
        self.editor
            .read_with(self.cx, |editor, _| editor.view_for(&path))
            .unwrap()
    }

    fn save_formatted(&mut self, file: &str) {
        let (editor, path) = (self.editor.clone(), self.root.join(file));
        editor.update(self.cx, |editor, cx| editor.save_path_formatted(&path, cx));
        self.cx.run_until_parked();
    }

    fn on_disk(&self, file: &str) -> String {
        std::fs::read_to_string(self.root.join(file)).unwrap()
    }

    fn is_modified(&mut self, file: &str) -> bool {
        let path = self.root.join(file);
        self.editor
            .read_with(self.cx, |editor, _| editor.is_modified(&path))
    }

    /// The id of the formatting request the server was sent.
    fn formatting_request(&mut self) -> Value {
        let played = self.played.clone();
        let find = move || {
            let played = played.lock().unwrap();
            played
                .messages
                .iter()
                .find(|message| message["method"] == "textDocument/formatting")
                .map(|message| message["id"].clone())
        };
        wait_for(self.cx, "the formatting request", |_| find().is_some());
        find().unwrap()
    }
}

#[gpui::test]
fn a_save_tidies_in_one_undo_step_and_keeps_the_caret(cx: &mut TestAppContext) {
    let mut world = World::with_settings(
        cx,
        "tidy",
        &[("a.mvt", "one  \ntwo"), (".editorconfig", "root = true\n")],
        settings(&["trim_trailing_whitespace", "insert_final_newline"]),
    );
    world.open(&["a.mvt"]);
    let view = world.view_of("a.mvt");
    view.update(world.cx, |view, cx| view.go_to(1, 3, cx));

    world.save_formatted("a.mvt");

    assert_eq!(world.on_disk("a.mvt"), "one\ntwo\n");
    assert!(!world.is_modified("a.mvt"));
    let caret: Option<SelectionSet> = Some(view.read_with(world.cx, |view, _| {
        view.surface.editor().selections().clone()
    }));
    // The end of "two", before the new line.
    assert_eq!(caret, Some(SelectionSet::new([Selection::caret(7)])));
    view.update(world.cx, |view, _| assert!(view.surface.undo()));
    assert_eq!(
        view.read_with(world.cx, |view, _| view.text()),
        "one  \ntwo"
    );
}

#[gpui::test]
fn editorconfig_sets_the_ruler_the_tabs_and_the_line_endings(cx: &mut TestAppContext) {
    let config = "root = true\n[*]\nindent_style = tab\ntab_width = 8\n\
                  max_line_length = 90\nend_of_line = crlf\n";
    let mut world = World::with_settings(
        cx,
        "style",
        &[("a.mvt", "a\n    b\n"), (".editorconfig", config)],
        EditorSettingsSnapshot::default(),
    );
    world.open(&["a.mvt"]);
    let view = world.view_of("a.mvt");
    view.read_with(world.cx, |view, _| {
        assert_eq!(view.ruler(), 90);
        assert_eq!(view.surface.display().config().tab_width, 8);
        assert_eq!(view.surface.indent_style(), IndentStyle::Tabs);
        assert_eq!(view.surface.line_ending(), "\r\n");
    });

    world.save_formatted("a.mvt");

    assert_eq!(world.on_disk("a.mvt"), "a\r\n    b\r\n");
    assert!(!world.is_modified("a.mvt"));
}

#[gpui::test]
fn format_on_save_writes_what_the_server_formats(cx: &mut TestAppContext) {
    let mut world = World::with_settings(
        cx,
        "format",
        &[("a.mvt", "x=1\n"), (".editorconfig", "root = true\n")],
        settings(&["format_on_save"]),
    );
    world.open(&["a.mvt"]);

    world.save_formatted("a.mvt");
    let id = world.formatting_request();
    assert_eq!(world.on_disk("a.mvt"), "x=1\n", "not before the answer");
    let reply = world.played.lock().unwrap().reply.clone().unwrap();
    let at = |character: usize| json!({ "line": 0, "character": character });
    reply.result(
        &id,
        json!([{ "range": { "start": at(1), "end": at(2) }, "newText": " = " }]),
    );
    let path = world.root.join("a.mvt");
    wait_for(world.cx, "the formatted save", |_| {
        std::fs::read_to_string(&path).is_ok_and(|text| text == "x = 1\n")
    });
    assert!(!world.is_modified("a.mvt"));
}

#[gpui::test]
fn a_server_that_does_not_answer_does_not_stop_the_save(cx: &mut TestAppContext) {
    let mut world = World::with_settings(
        cx,
        "timeout",
        &[("a.mvt", "x=1  \n"), (".editorconfig", "root = true\n")],
        settings(&["format_on_save", "trim_trailing_whitespace"]),
    );
    world.open(&["a.mvt"]);

    world.save_formatted("a.mvt");
    world.formatting_request();
    world.cx.executor().advance_clock(Duration::from_secs(3));
    world.cx.run_until_parked();

    assert_eq!(world.on_disk("a.mvt"), "x=1\n");
}
