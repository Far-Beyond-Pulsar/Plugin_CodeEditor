//! Workspace edits that rename and delete open files, with a language server
//! (scripted, on a pipe) that has them open. The edits are the server's own
//! (`workspace/applyEdit`) where the server matters: they are applied while it
//! is being updated.

use super::*;
use mockaco_core::TextPosition;
use mockaco_gpui::intel::PositionEdit;
use plugin_editor_api::{EditorServices, EditorSettingsSnapshot};
use pulsar_language::spec::{
    LocateContext, LocateError, ReadinessRule, RootStrategy, ServerCommand, ServerContext,
    ServerHooks,
};
use pulsar_lsp::testing::{scripted_server, Reply};
use pulsar_lsp::{path_to_uri, uri_to_path, LanguageServers};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
// `super::*` brings in `gpui::*`, whose `test` attribute would shadow the
// built-in one that `#[gpui::test]` expands to, and recurse.
use core::prelude::v1::test;

static SPEC: pulsar_language::LanguageServerSpec = pulsar_language::LanguageServerSpec {
    id: "moves-test-server",
    display_name: "moves test server",
    find: |_: &LocateContext| None,
    locate: |_: &LocateContext| -> Result<ServerCommand, LocateError> {
        Err(LocateError::new("the test attaches a scripted server"))
    },
    roots: RootStrategy::ProjectRoot,
    initialization_options: |_: &ServerContext| Value::Null,
    configuration: |_: &ServerContext, _: &str| Value::Null,
    client_capabilities: || Value::Null,
    hooks: ServerHooks::DEFAULT,
    readiness: ReadinessRule::Immediate,
    max_indexing: Duration::from_secs(1),
    eager: false,
    commands: &[],
    prepare_workspace: None,
    installer: None,
    releases: None,
};

// Registered as an engine language, which is always enabled.
pulsar_plugins::inventory::submit! {
    pulsar_language::Language {
        origin: pulsar_plugins::engine_origin!(),
        id: "moves-test",
        display_name: "Moves test",
        file_extensions: &["mvt"],
        language_ids: &[],
        highlight_id: "",
        class_markers: &[],
        config_files: &[],
        compiler: None,
        server: Some(&SPEC),
    }
}

struct Host;

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

/// What the scripted server was sent, and how it talks back.
#[derive(Default)]
pub(super) struct Played {
    pub(super) messages: Vec<Value>,
    pub(super) reply: Option<Reply>,
}

pub(super) struct World<'a> {
    pub(super) cx: &'a mut VisualTestContext,
    pub(super) editor: Entity<TextEditor>,
    pub(super) root: PathBuf,
    pub(super) played: Arc<Mutex<Played>>,
}

/// Run the executor until `done` holds: the server's thread and the task pool
/// are real threads.
pub(super) fn wait_for(
    cx: &mut VisualTestContext,
    what: &str,
    mut done: impl FnMut(&mut VisualTestContext) -> bool,
) {
    cx.executor().allow_parking();
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl<'a> World<'a> {
    /// A project of `files` (name and text) and an editor with none of them
    /// open, attached to the running server.
    fn new(cx: &'a mut TestAppContext, name: &str, files: &[(&str, &str)]) -> Self {
        Self::with_settings(cx, name, files, EditorSettingsSnapshot::default())
    }

    /// [`Self::new`] with the code editor's settings.
    pub(super) fn with_settings(
        cx: &'a mut TestAppContext,
        name: &str,
        files: &[(&str, &str)],
        settings: EditorSettingsSnapshot,
    ) -> Self {
        cx.update(|cx| ui::init(cx));
        let root = std::env::temp_dir().join(format!("pulsar_moves_{}_{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (file, text) in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let (_host, cx) = cx.add_window_view(|_, _| Host);
        let servers = cx.update(|_, app| app.new(LanguageServers::new));
        let server = servers
            .update(cx, |servers, cx| {
                servers.set_project(root.clone(), cx);
                servers.server_for(&root.join("any.mvt"), cx)
            })
            .expect("the test language has a server");
        // The service starts it as a process, which there is none of.
        wait_for(cx, "the process to be given up on", |cx| {
            !server.read_with(cx, |server, _| server.is_running())
        });

        let played = Arc::new(Mutex::new(Played::default()));
        let heard = played.clone();
        let script = scripted_server(move |message, reply| {
            if message["method"] == "initialize" {
                reply.result(
                    &message["id"],
                    json!({ "capabilities": { "textDocumentSync": 2 } }),
                );
            }
            let mut heard = heard.lock().unwrap();
            heard.messages.push(message.clone());
            heard.reply.get_or_insert_with(|| reply.clone());
        });
        server.update(cx, |server, cx| {
            server.attach(script.reader, script.writer, cx)
        });
        wait_for(cx, "the handshake", |cx| {
            server.read_with(cx, |server, _| server.is_initialized())
        });

        let settings = settings.with_services(EditorServices {
            language_servers: Some(servers),
            ..Default::default()
        });
        let editor = cx.update(|window, app| {
            app.new(|cx| TextEditor::new_with_settings(window, cx, settings))
        });
        World {
            cx,
            editor,
            root,
            played,
        }
    }

    pub(super) fn open(&mut self, files: &[&str]) {
        for file in files {
            let (editor, path) = (self.editor.clone(), self.root.join(file));
            self.cx.update(|window, app| {
                editor.update(app, |editor, cx| editor.open_file(path, window, cx))
            });
        }
        let names: Vec<&str> = files
            .iter()
            .map(|file| file.rsplit('/').next().unwrap())
            .collect();
        self.wait_for_documents("textDocument/didOpen", &names);
    }

    /// The files the server was told `method` about, in order.
    fn documents(&self, method: &str) -> Vec<String> {
        let played = self.played.lock().unwrap();
        played
            .messages
            .iter()
            .filter(|message| message["method"] == method)
            .filter_map(|message| {
                let path = uri_to_path(message["params"]["textDocument"]["uri"].as_str()?);
                Some(path.file_name()?.to_string_lossy().into_owned())
            })
            .collect()
    }

    /// Wait for the server to have been told `method` about exactly `files`.
    fn wait_for_documents(&mut self, method: &str, files: &[&str]) {
        let played = self.played.clone();
        wait_for(self.cx, method, |_| {
            let played = played.lock().unwrap();
            let told = played.messages.iter().filter(|m| m["method"] == method);
            told.count() >= files.len()
        });
        let mut told = self.documents(method);
        let mut expected = files.to_vec();
        told.sort();
        expected.sort();
        assert_eq!(told, expected, "{method}");
    }

    /// The text `file` was last opened with on the server.
    fn opened_text(&self, file: &str) -> Option<String> {
        let played = self.played.lock().unwrap();
        let document = played
            .messages
            .iter()
            .rev()
            .filter(|message| message["method"] == "textDocument/didOpen")
            .map(|message| &message["params"]["textDocument"])
            .find(|document| {
                document["uri"]
                    .as_str()
                    .is_some_and(|uri| uri.ends_with(&format!("/{file}")))
            })?;
        document["text"].as_str().map(str::to_owned)
    }

    /// `file` as servers write it: the drive letter in lower case.
    fn uri(&self, file: &str) -> String {
        let mut uri = path_to_uri(&self.root.join(file));
        if cfg!(windows) {
            let drive = "file:///".len();
            uri[drive..drive + 1].make_ascii_lowercase();
        }
        uri
    }

    fn rename(&self, from: &str, to: &str) -> Value {
        json!({ "kind": "rename", "oldUri": self.uri(from), "newUri": self.uri(to) })
    }

    /// Insert `text` at the start of `file`.
    fn insert(&self, file: &str, text: &str) -> Value {
        let start = json!({ "line": 0, "character": 0 });
        json!({
            "textDocument": { "uri": self.uri(file), "version": null },
            "edits": [{ "range": { "start": start, "end": start }, "newText": text }],
        })
    }

    /// The server asks for `changes` and is told they were made.
    fn server_edits(&mut self, changes: Value) {
        let reply = self.played.lock().unwrap().reply.clone().unwrap();
        reply.request(
            json!("the-edit"),
            "workspace/applyEdit",
            json!({ "edit": { "documentChanges": changes } }),
        );
        let played = self.played.clone();
        let answer = move || {
            let played = played.lock().unwrap();
            let mut messages = played.messages.iter();
            messages.find(|m| m["id"] == "the-edit").cloned()
        };
        wait_for(self.cx, "the answer to the edit", |_| answer().is_some());
        let answer = answer().unwrap();
        assert_eq!(answer["result"]["applied"], true, "{answer}");
        self.cx.run_until_parked();
    }

    fn view(&mut self, file: &str) -> Option<Entity<WgpuiEditorView>> {
        let path = self.root.join(file);
        self.editor
            .read_with(self.cx, |editor, _| editor.view_for(&path))
    }

    fn text(&mut self, file: &str) -> Option<String> {
        let view = self.view(file)?;
        Some(view.read_with(self.cx, |view, _| view.text()))
    }

    fn modified(&mut self, file: &str) -> bool {
        let path = self.root.join(file);
        self.editor
            .read_with(self.cx, |editor, _| editor.is_modified(&path))
    }

    fn open_count(&mut self) -> usize {
        self.editor
            .read_with(self.cx, |editor, _| editor.open_files.len())
    }

    fn type_into(&mut self, file: &str, text: &str) {
        let at = TextPosition { line: 0, column: 0 };
        let edit = PositionEdit {
            start: at,
            end: at,
            new_text: text.to_string(),
        };
        let view = self.view(file).expect("the file is open");
        view.update(self.cx, |view, cx| {
            view.apply_position_edits(vec![edit], cx)
        });
        self.cx.run_until_parked();
    }

    fn renamed(&mut self, from: &str, to: &str) {
        let (from, to) = (self.root.join(from), self.root.join(to));
        std::fs::rename(&from, &to).unwrap();
        self.cx.update(|_, cx| moves::renamed(&from, &to, cx));
        self.cx.run_until_parked();
    }
}

#[gpui::test]
fn a_rename_the_server_asks_for_takes_the_open_file_along(cx: &mut TestAppContext) {
    let _guard = ai_tools::lock_tests();
    let mut w = World::new(cx, "rename", &[("a.mvt", "one\n")]);
    w.open(&["a.mvt"]);
    let view = w.view("a.mvt").unwrap();

    // Edits on both sides of the rename, as a refactor makes them.
    let changes = json!([
        w.insert("a.mvt", "x"),
        w.rename("a.mvt", "b.mvt"),
        w.insert("b.mvt", "y"),
    ]);
    w.server_edits(changes);

    assert!(w.view("a.mvt").is_none(), "nothing keeps the old name");
    let moved = w.view("b.mvt").expect("open under the new name");
    assert_eq!(moved.entity_id(), view.entity_id(), "the same document");
    assert_eq!(w.text("b.mvt").as_deref(), Some("yxone\n"));
    assert!(w.modified("b.mvt"), "the edits are not saved");
    assert!(!w.root.join("a.mvt").exists());
    assert_eq!(
        std::fs::read_to_string(w.root.join("b.mvt")).unwrap(),
        "one\n"
    );

    // The server follows, and hears of what is typed under the new name.
    w.wait_for_documents("textDocument/didOpen", &["a.mvt", "b.mvt"]);
    w.wait_for_documents("textDocument/didClose", &["a.mvt"]);
    assert_eq!(w.opened_text("b.mvt").as_deref(), Some("yxone\n"));
    w.type_into("b.mvt", "z");
    w.wait_for_documents("textDocument/didChange", &["b.mvt"]);
}

#[gpui::test]
fn a_renamed_folder_and_files_that_swap_names_keep_their_text(cx: &mut TestAppContext) {
    let _guard = ai_tools::lock_tests();
    let files = [("x/a.mvt", "a\n"), ("b.mvt", "b\n"), ("c.mvt", "c\n")];
    let mut w = World::new(cx, "folder", &files);
    w.open(&["x/a.mvt", "b.mvt", "c.mvt"]);

    let changes = json!([
        w.rename("x", "y"),
        w.rename("b.mvt", "t.mvt"),
        w.rename("c.mvt", "b.mvt"),
        w.rename("t.mvt", "c.mvt"),
    ]);
    w.server_edits(changes);

    assert_eq!(w.open_count(), 3);
    assert_eq!(w.text("y/a.mvt").as_deref(), Some("a\n"));
    assert_eq!(w.text("b.mvt").as_deref(), Some("c\n"));
    assert_eq!(w.text("c.mvt").as_deref(), Some("b\n"));
    assert!(!w.modified("b.mvt") && !w.modified("c.mvt"));

    // Every old name is closed before a new one opens, or the server would
    // keep the text the other file had.
    let names = ["a.mvt", "b.mvt", "c.mvt"];
    w.wait_for_documents("textDocument/didOpen", &[names, names].concat());
    w.wait_for_documents("textDocument/didClose", &names);
    assert_eq!(w.opened_text("b.mvt").as_deref(), Some("c\n"));
    assert_eq!(w.opened_text("c.mvt").as_deref(), Some("b\n"));
}

#[gpui::test]
fn a_delete_closes_a_clean_file_and_keeps_unsaved_edits(cx: &mut TestAppContext) {
    let _guard = ai_tools::lock_tests();
    let mut w = World::new(cx, "delete", &[("a.mvt", "a\n"), ("b.mvt", "b\n")]);
    w.open(&["a.mvt", "b.mvt"]);
    w.type_into("b.mvt", "mine ");

    let changes = json!([
        { "kind": "delete", "uri": w.uri("a.mvt") },
        { "kind": "delete", "uri": w.uri("b.mvt") },
    ]);
    w.server_edits(changes);

    assert!(w.view("a.mvt").is_none());
    assert_eq!(w.text("b.mvt").as_deref(), Some("mine b\n"));
    assert!(w.modified("b.mvt"));
    w.wait_for_documents("textDocument/didClose", &["a.mvt"]);
}

#[gpui::test]
fn a_file_that_is_replaced_closes_unless_it_has_unsaved_edits(cx: &mut TestAppContext) {
    let _guard = ai_tools::lock_tests();
    let files = [("a.mvt", "a\n"), ("b.mvt", "b\n"), ("c.mvt", "c\n")];
    let mut w = World::new(cx, "replace", &files);
    w.open(&["a.mvt", "b.mvt", "c.mvt"]);
    let (a, b) = (w.view("a.mvt").unwrap(), w.view("b.mvt").unwrap());

    w.renamed("a.mvt", "b.mvt");
    assert_eq!(w.open_count(), 2);
    assert_eq!(w.view("b.mvt").unwrap().entity_id(), a.entity_id());
    // The replaced file's tab goes after that, and must not take the new one.
    let editor = w.editor.clone();
    editor.update(w.cx, |editor, cx| editor.close_view(b.entity_id(), cx));
    assert_eq!(w.text("b.mvt").as_deref(), Some("a\n"));

    // Unsaved edits hold their name: the file that would take it closes.
    w.type_into("c.mvt", "mine ");
    w.renamed("b.mvt", "c.mvt");
    assert_eq!(w.open_count(), 1);
    assert_eq!(w.text("c.mvt").as_deref(), Some("mine c\n"));
    assert!(w.modified("c.mvt"));
}

#[gpui::test]
fn a_file_renamed_while_it_is_read_is_read_under_its_new_name(cx: &mut TestAppContext) {
    let _guard = ai_tools::lock_tests();
    let mut w = World::new(cx, "loading", &[("a.mvt", "text\n")]);
    let (editor, from, to) = (w.editor.clone(), w.root.join("a.mvt"), w.root.join("b.mvt"));
    w.cx.update(|window, app| {
        editor.update(app, |editor, cx| {
            editor.open_file_deferred(from.clone(), window, cx)
        });
        std::fs::rename(&from, &to).unwrap();
        moves::renamed(&from, &to, app);
        assert!(editor.read(app).is_loading(&to));
    });
    wait_for(w.cx, "the file to be read", |cx| {
        !editor.read_with(cx, |editor, _| editor.is_loading(&to))
    });
    assert_eq!(w.text("b.mvt").as_deref(), Some("text\n"));
    assert!(!w.modified("b.mvt"));
    w.wait_for_documents("textDocument/didOpen", &["b.mvt"]);
}
