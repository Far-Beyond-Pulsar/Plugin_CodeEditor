//! Real editor views in a session with a headless participant (who relays, as
//! an authority does), the two nodes wired to each other in process.

#![cfg_attr(test, expect(clippy::disallowed_methods))]

use super::*;
use mockaco_core::TextPosition;
use mockaco_gpui::intel::PositionEdit;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use ui::collab::proto::share::{Node, Outgoing};
use ui::collab::proto::{CollabDocument, DocumentRegistry, FieldRef};
use ui::collab::Shared;
// `super::*` brings in `gpui::*`, whose `test` attribute would shadow the
// built-in one that `#[gpui::test]` expands to, and recurse.
use core::prelude::v1::test;

struct Host;

impl Render for Host {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

fn registry() -> Arc<DocumentRegistry> {
    let mut registry = DocumentRegistry::default();
    registry.register(CollabDocument::text("script", &["rs"]));
    Arc::new(registry)
}

fn field() -> FieldRef {
    FieldRef::text(registry().document_id("src/a.rs").unwrap())
}

struct World<'a> {
    cx: &'a mut VisualTestContext,
    editor: Entity<TextEditor>,
    path: PathBuf,
    peer: Node,
    wire: Rc<RefCell<Vec<Outgoing>>>,
    clock: Rc<Cell<u64>>,
}

impl<'a> World<'a> {
    /// An editor with `src/a.rs` open; no session yet.
    fn new(cx: &'a mut TestAppContext, name: &str, content: &str) -> Self {
        cx.update(ui::init);
        let root =
            std::env::temp_dir().join(format!("pulsar_shared_{}_{name}", std::process::id()));
        std::fs::create_dir_all(root.join("src")).unwrap();
        let path = root.join("src").join("a.rs");
        std::fs::write(&path, content).unwrap();
        let (_host, cx) = cx.add_window_view(|_, _| Host);
        let editor = cx.update(|window, app| {
            let editor =
                app.new(|cx| TextEditor::new_with_settings(window, cx, Default::default()));
            editor.update(app, |editor, cx| {
                editor.root_override = Some(root.to_string_lossy().into_owned());
                editor.open_file(path.clone(), window, cx);
            });
            editor
        });
        cx.run_until_parked();
        let mut peer = Node::new(0, "Bea", 0xff8800, true, registry());
        peer.add_peer(1, 1_000);
        World {
            cx,
            editor,
            path,
            peer,
            wire: Rc::default(),
            clock: Rc::new(Cell::new(1_000)),
        }
    }

    fn start_session(&mut self) {
        let (wire, clock) = (self.wire.clone(), self.clock.clone());
        self.cx.update(|_, cx| {
            let node = Node::new(1, "Ana", 0x3366ff, false, registry());
            let shared = Shared::start_with_clock(
                node,
                move |out| wire.borrow_mut().extend(out),
                move || clock.get(),
                cx,
            );
            shared.peer_joined(0, cx);
        });
        self.pump();
    }

    fn pump(&mut self) {
        for _ in 0..50 {
            self.clock.set(self.clock.get() + 20);
            self.cx.run_until_parked();
            let now = self.clock.get();
            let mine: Vec<Outgoing> = self.wire.borrow_mut().drain(..).collect();
            let quiet = mine.is_empty();
            for message in mine {
                self.peer.receive(1, &message.bytes, now);
            }
            let theirs = self.peer.poll(now);
            let quiet = quiet && theirs.is_empty();
            for message in theirs {
                self.cx.update(|_, cx| {
                    if let Some(shared) = Shared::get(cx) {
                        shared.receive(0, &message.bytes, cx);
                    }
                });
            }
            // Lets the session's paced sends and timers run.
            self.cx
                .executor()
                .advance_clock(std::time::Duration::from_millis(100));
            self.cx.run_until_parked();
            if quiet && self.wire.borrow().is_empty() {
                break;
            }
        }
    }

    fn text(&mut self) -> String {
        let (editor, path) = (self.editor.clone(), self.path.clone());
        self.cx
            .update(|_, cx| editor.read(cx).view_for(&path).unwrap().read(cx).text())
    }

    fn modified(&mut self) -> bool {
        let (editor, path) = (self.editor.clone(), self.path.clone());
        self.cx.update(|_, cx| editor.read(cx).is_modified(&path))
    }

    /// Type `text` at zero-based `line`, `column`, as the view would report it.
    fn type_at(&mut self, line: usize, column: usize, text: &str) {
        let (editor, path) = (self.editor.clone(), self.path.clone());
        let at = TextPosition { line, column };
        let edit = PositionEdit {
            start: at,
            end: at,
            new_text: text.to_string(),
        };
        self.cx.update(|_, cx| {
            let view = editor.read(cx).view_for(&path).unwrap();
            view.update(cx, |view, cx| view.apply_position_edits(vec![edit], cx));
        });
        self.pump();
    }

    fn peer_edit(&mut self, at: usize, del: usize, ins: &str) {
        assert!(self.peer.edit(&field(), at, del, ins), "peer edit refused");
        self.pump();
    }

    fn peer_text(&self) -> String {
        self.peer.text(&field()).unwrap_or_default()
    }
}

#[gpui::test]
fn a_file_open_before_the_session_joins_and_merges_both_ways(cx: &mut TestAppContext) {
    let _guard = crate::script_editor::ai::tools::lock_tests();
    let mut w = World::new(cx, "merge", "fn a() {}\r\nfn b() {}\r\n");
    let doc = field().doc;
    w.peer.open_document(doc.clone());
    w.start_session();
    assert_eq!(w.peer.peers_in(&doc).len(), 1, "presence announced");
    w.peer.bind_text(&field(), "", w.clock.get());
    w.pump();
    assert_eq!(w.peer_text(), "fn a() {}\r\nfn b() {}\r\n");

    w.type_at(1, 0, "// é\r\n");
    assert_eq!(w.peer_text(), "fn a() {}\r\n// é\r\nfn b() {}\r\n");
    assert!(w.modified());

    // Theirs arrives, between a CR and its LF too, and is not sent back.
    let end = w.peer_text().find('\r').unwrap();
    w.peer_edit(end, 0, " // x");
    assert_eq!(w.text(), "fn a() {} // x\r\n// é\r\nfn b() {}\r\n");
    assert_eq!(w.peer_text(), w.text());

    // Undo takes back this participant's typing only.
    let (editor, path) = (w.editor.clone(), w.path.clone());
    w.cx.update(|_, cx| {
        assert!(editor.update(cx, |editor, cx| editor.shared_undo(&path, false, cx)));
    });
    w.pump();
    assert_eq!(w.text(), "fn a() {} // x\r\nfn b() {}\r\n");
    assert_eq!(w.peer_text(), w.text());

    w.cx.update(|_, cx| editor.update(cx, |editor, cx| editor.close_path(&path, cx)));
    w.pump();
    assert!(w.peer.peers_in(&doc).is_empty(), "presence withdrawn");
}

#[gpui::test]
fn a_remote_save_reloads_a_clean_buffer_and_marks_it_unmodified(cx: &mut TestAppContext) {
    let _guard = crate::script_editor::ai::tools::lock_tests();
    let mut w = World::new(cx, "save", "one\n");
    w.start_session();

    // Alone in the file: the disk's content is taken.
    std::fs::write(&w.path, "one\ntwo\n").unwrap();
    engine_fs::events::emit_remote(&w.path, engine_fs::FsChangeKind::Modified);
    w.pump();
    assert_eq!(w.text(), "one\ntwo\n");
    assert!(!w.modified());

    // Typing makes it unsaved; a save of exactly that text clears it.
    w.type_at(0, 0, ">");
    assert!(w.modified());
    std::fs::write(&w.path, ">one\ntwo\n").unwrap();
    engine_fs::events::emit_remote(&w.path, engine_fs::FsChangeKind::Modified);
    w.pump();
    assert!(!w.modified());

    // An older save does not overwrite what has been typed since.
    w.type_at(0, 0, "!");
    std::fs::write(&w.path, "one\n").unwrap();
    engine_fs::events::emit_remote(&w.path, engine_fs::FsChangeKind::Modified);
    w.pump();
    assert_eq!(w.text(), "!>one\ntwo\n");
    assert!(w.modified());

    // The session ends: the buffer keeps its text.
    w.cx.update(|_, cx| Shared::stop(cx));
    w.cx.run_until_parked();
    assert_eq!(w.text(), "!>one\ntwo\n");
}

#[gpui::test]
fn a_renamed_file_leaves_its_shared_document_for_the_new_one(cx: &mut TestAppContext) {
    let _guard = crate::script_editor::ai::tools::lock_tests();
    let mut w = World::new(cx, "rename", "one\n");
    let old = field().doc;
    let new = registry().document_id("src/b.rs").unwrap();
    w.peer.open_document(old.clone());
    w.peer.open_document(new.clone());
    w.start_session();
    w.type_at(0, 0, ">");
    assert_eq!(w.peer.peers_in(&old).len(), 1);

    let (from, to) = (w.path.clone(), w.path.with_file_name("b.rs"));
    std::fs::rename(&from, &to).unwrap();
    w.cx.update(|_, cx| moves::renamed(&from, &to, cx));
    w.path = to;
    w.pump();
    assert!(w.peer.peers_in(&old).is_empty(), "left the old name");
    assert_eq!(w.peer.peers_in(&new).len(), 1, "joined under the new one");
    assert_eq!(w.text(), ">one\n");
    assert!(w.modified(), "still unsaved");
}
