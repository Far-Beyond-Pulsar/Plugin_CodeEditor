//! The open documents' part in a shared editing session (`ui::collab`): each
//! file announces presence, its text is kept in step with the session's, the
//! local selection is published, and disk changes made by the session are
//! picked up. Without a session none of this does anything.

use super::{OpenFile, TextEditor};
use engine_fs::virtual_fs as vfs;
use engine_fs::{FsChangeKind, FsEvent};
use gpui::*;
use mockaco_core::TextPosition;
use mockaco_gpui::intel::PositionEdit;
use mockaco_gpui::native::{EditorEvent, WgpuiEditorView};
use std::path::Path;
use ui::collab::proto::share::{splice, PeerCursor, ShareEvent};
use ui::collab::proto::{DocumentId, FieldRef, Sharing};
use ui::collab::{project_relative, Shared, TextBuffer};

/// One open file's membership in the session.
pub(super) struct SharedFile {
    session: u64,
    doc: DocumentId,
    /// `None` when the file's text is not shared (presence only).
    buffer: Option<TextBuffer>,
    /// What is on disk, for the unsaved marker.
    pub(super) saved: Option<String>,
    /// A change waits for an inline review to end.
    stale: bool,
}

impl SharedFile {
    pub(super) fn shares_text(&self) -> bool {
        self.buffer.is_some()
    }
}

impl TextEditor {
    /// Follow the session: disk changes it makes, and its start and end.
    pub(super) fn watch_session(&mut self, cx: &mut Context<Self>) {
        cx.observe_global::<Shared>(|this, cx| this.sync_session(cx))
            .detach();
        cx.on_release(|this, cx| {
            for file in &mut this.open_files {
                leave(file, cx);
            }
        })
        .detach();
        let mut events = engine_fs::subscribe();
        self._disk_events = Some(cx.spawn(async move |this, cx| loop {
            // The bus outlives everyone, so an error means events were missed.
            let event = events.recv().await.ok();
            let alive = this.update(cx, |this, cx| match &event {
                Some(event) => this.on_disk_event(event, cx),
                None => this.recheck_disk(cx),
            });
            if alive.is_err() {
                break;
            }
        }));
    }

    fn project_root(&self) -> Option<String> {
        self.root_override
            .clone()
            .or_else(engine_state::get_project_path)
    }

    /// Join every open file to the running session, or drop what is left of
    /// one that ended.
    pub(super) fn sync_session(&mut self, cx: &mut Context<Self>) {
        if !self.shares {
            return;
        }
        let Some(shared) = Shared::get(cx) else {
            self.signal = None;
            for file in &mut self.open_files {
                if file.shared.take().is_some() {
                    file.view.update(cx, |_, cx| cx.notify());
                }
            }
            cx.notify();
            return;
        };
        if self
            .signal
            .as_ref()
            .is_none_or(|(id, _)| *id != shared.id())
        {
            let subscription = cx.subscribe(&shared.signal(), |this, _, event, cx| {
                this.on_share_event(event, cx)
            });
            self.signal = Some((shared.id(), subscription));
        }
        for index in 0..self.open_files.len() {
            if self.open_files[index]
                .shared
                .as_ref()
                .is_none_or(|file| file.session != shared.id())
            {
                self.join(index, &shared, cx);
            }
        }
    }

    fn join(&mut self, index: usize, shared: &Shared, cx: &mut Context<Self>) {
        let root = self.project_root();
        let file = &mut self.open_files[index];
        file.shared = None;
        let Some(doc) = root.and_then(|root| shared.document_at(&root, &file.path)) else {
            return;
        };
        shared.open_document(doc.clone(), cx);
        let field = FieldRef::text(doc.clone());
        // A file that could not be read must not become the shared content.
        let text = (file.loaded && shared.sharing(&field) == Sharing::Text)
            .then(|| file.view.read(cx).text());
        let saved = text.as_ref().and_then(|text| {
            if file.is_modified {
                vfs::read_to_string(&file.path).ok()
            } else {
                Some(text.clone())
            }
        });
        let buffer = text.and_then(|text| TextBuffer::open(shared, field, &text, cx));
        file.shared = Some(SharedFile {
            session: shared.id(),
            doc,
            buffer,
            saved,
            stale: false,
        });
        self.sync_shared(index, cx);
        cx.notify();
    }

    /// Send what changed here, show what changed there.
    pub(super) fn sync_shared(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(shared) = Shared::get(cx) else {
            return;
        };
        let Some(file) = self.open_files.get_mut(index) else {
            return;
        };
        let Some(state) = file.shared.as_mut() else {
            return;
        };
        let Some(buffer) = state.buffer.as_mut() else {
            return;
        };
        // The view is read-only during an inline review.
        state.stale = file.view.read(cx).is_reviewing();
        if state.stale {
            return;
        }
        let current = file.view.read(cx).text();
        if let Some(target) = buffer.sync(&shared, &current, cx) {
            set_text(&file.view, &current, &target, cx);
        }
    }

    /// Called when a view repaints its state (a review may have ended).
    pub(super) fn on_view_notified(&mut self, view: EntityId, cx: &mut Context<Self>) {
        let Some(index) = self.index_of_view(view) else {
            return;
        };
        if self.open_files[index]
            .shared
            .as_ref()
            .is_some_and(|file| file.stale)
        {
            self.sync_shared(index, cx);
        }
    }

    fn on_share_event(&mut self, event: &ShareEvent, cx: &mut Context<Self>) {
        let (field, text) = match event {
            ShareEvent::Text { field, .. } => (field, true),
            ShareEvent::Cursor { field } => (field, false),
            _ => return,
        };
        for index in 0..self.open_files.len() {
            let file = &self.open_files[index];
            let shows = file
                .shared
                .as_ref()
                .and_then(|state| state.buffer.as_ref())
                .is_some_and(|buffer| buffer.field() == field);
            if !shows {
                continue;
            }
            if text {
                self.sync_shared(index, cx);
                // The panel shows a file as shared once it is live.
                cx.notify();
            } else {
                file.view.update(cx, |_, cx| cx.notify());
            }
        }
    }

    /// The panel showing `path` gained or lost the keyboard.
    pub(crate) fn set_focused(&mut self, path: &Path, focused: bool, cx: &mut Context<Self>) {
        if focused {
            self.focused = Some(path.to_path_buf());
            if let Some(index) = self.open_files.iter().position(|file| file.path == path) {
                self.publish_selection(index, cx);
            }
        } else if self.focused.as_deref() == Some(path) {
            self.focused = None;
            let Some(shared) = Shared::get(cx) else {
                return;
            };
            if let Some(field) = self.live_field(path, &shared) {
                shared.clear_focus(&field, cx);
            }
        }
    }

    /// Show the others where the caret is in the focused file.
    pub(super) fn publish_selection(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(shared) = Shared::get(cx) else {
            return;
        };
        let Some(file) = self.open_files.get(index) else {
            return;
        };
        if self.focused.as_ref() != Some(&file.path) {
            return;
        }
        let Some(field) = self.live_field(&file.path, &shared) else {
            return;
        };
        let selection = file.view.read(cx).surface.editor().selections().primary();
        if let Some(selection) = selection {
            shared.set_focus_at(field, selection.anchor, selection.head, cx);
        }
    }

    fn live_field(&self, path: &Path, shared: &Shared) -> Option<FieldRef> {
        let file = self.open_files.iter().find(|file| file.path == path)?;
        let buffer = file.shared.as_ref()?.buffer.as_ref()?;
        buffer.is_live(shared).then(|| buffer.field().clone())
    }

    /// Whether `path`'s text is shared, so undo is the session's.
    pub fn is_shared(&self, path: &Path, cx: &App) -> bool {
        Shared::get(cx).is_some_and(|shared| self.live_field(path, &shared).is_some())
    }

    /// Undo or redo this participant's own edits. `false` when the file is not
    /// shared and the view's own history applies.
    pub fn shared_undo(&mut self, path: &Path, redo: bool, cx: &mut Context<Self>) -> bool {
        let Some(shared) = Shared::get(cx) else {
            return false;
        };
        let Some(field) = self.live_field(path, &shared) else {
            return false;
        };
        let Some(index) = self.open_files.iter().position(|file| file.path == path) else {
            return false;
        };
        // What was just typed is part of the history first.
        self.sync_shared(index, cx);
        if !shared.undo_text(&field, redo, cx) {
            return false;
        }
        self.sync_shared(index, cx);
        true
    }

    /// The others' carets and selections in `path`, in bytes of its text.
    pub fn peer_cursors(&self, path: &Path, cx: &App) -> Vec<PeerCursor> {
        let Some(shared) = Shared::get(cx) else {
            return Vec::new();
        };
        self.live_field(path, &shared)
            .map(|field| shared.cursors(&field))
            .unwrap_or_default()
    }

    fn on_disk_event(&mut self, event: &FsEvent, cx: &mut Context<Self>) {
        if event.source != engine_fs::events::FsEventSource::Remote
            || event.kind == FsChangeKind::Deleted
        {
            return;
        }
        let root = self.project_root().unwrap_or_default();
        let key = |path: &Path| {
            let path = path.to_string_lossy();
            let key = project_relative(&root, &path).unwrap_or_else(|| path.replace('\\', "/"));
            if cfg!(windows) {
                key.to_lowercase()
            } else {
                key
            }
        };
        let changed = key(&event.path);
        let indices: Vec<usize> = (0..self.open_files.len())
            .filter(|&index| key(&self.open_files[index].path) == changed)
            .collect();
        for index in indices {
            self.on_disk_change(index, cx);
        }
    }

    fn recheck_disk(&mut self, cx: &mut Context<Self>) {
        if Shared::get(cx).is_none() {
            return;
        }
        for index in 0..self.open_files.len() {
            self.on_disk_change(index, cx);
        }
    }

    /// The session wrote the file. A clean buffer reloads; one that matches
    /// the disk is no longer unsaved. Never a conflict.
    fn on_disk_change(&mut self, index: usize, cx: &mut Context<Self>) {
        let shared = Shared::get(cx);
        let file = &mut self.open_files[index];
        if file.loading.is_some() {
            return;
        }
        let Ok(disk) = vfs::read_to_string(&file.path) else {
            return;
        };
        let current = file.view.read(cx).text();
        let was_modified = file.is_modified;
        // The session wrote it, so saving over it needs no question.
        file.disk = Some(disk.clone());
        // With others in the live file, its shared text is newer than a save:
        // writing the disk into it could repeat or take back their typing.
        let others_typing = match (&shared, &file.shared) {
            (Some(shared), Some(state)) => {
                state.buffer.as_ref().is_some_and(|b| b.is_live(shared))
                    && !shared.peers_in(&state.doc).is_empty()
            }
            _ => false,
        };
        if let Some(state) = file.shared.as_mut() {
            state.saved = Some(disk.clone());
        }
        if disk == current {
            file.is_modified = false;
        } else if others_typing || was_modified || file.view.read(cx).is_reviewing() {
            file.is_modified = true;
        } else {
            file.reloading = Some(disk.clone());
            file.loaded = true;
            set_text(&file.view, &current, &disk, cx);
        }
        if was_modified != file.is_modified {
            cx.notify();
        }
    }
}

/// Leave the session for a file that is closing.
pub(super) fn leave(file: &mut OpenFile, cx: &mut App) {
    let Some(state) = file.shared.take() else {
        return;
    };
    let Some(shared) = Shared::get(cx).filter(|shared| shared.id() == state.session) else {
        return;
    };
    if let Some(buffer) = state.buffer {
        shared.clear_focus(buffer.field(), cx);
        buffer.close(&shared, cx);
    }
    shared.close_document(&state.doc, cx);
}

/// Change the view from `current` to `target` touching only what differs, so
/// the caret, folds and scroll stay.
pub(super) fn set_text(view: &Entity<WgpuiEditorView>, current: &str, target: &str, cx: &mut App) {
    let edit = position_edit(current, target);
    view.update(cx, |view, cx| {
        view.apply_position_edits(vec![edit], cx);
        if view.text() != target {
            view.replace_text(target.to_string(), cx);
            cx.emit(EditorEvent::Changed);
        }
    });
}

/// The one replacement turning `old` into `new`, as line and UTF-16 column.
fn position_edit(old: &str, new: &str) -> PositionEdit {
    let (mut start, del, _) = splice(old, new);
    let mut end = start + del;
    let mut new_end = new.len() - (old.len() - end);
    // A position cannot fall between a CR and its LF.
    let splits = |at: usize| at > 0 && old.as_bytes().get(at - 1..=at) == Some(b"\r\n".as_slice());
    if splits(start) {
        start -= 1;
    }
    if splits(end) {
        end += 1;
        new_end += 1;
    }
    let position = |at: usize| {
        let before = &old[..at];
        let line_start = before.rfind('\n').map_or(0, |i| i + 1);
        TextPosition {
            line: before.bytes().filter(|&b| b == b'\n').count(),
            column: before[line_start..].encode_utf16().count(),
        }
    };
    PositionEdit {
        start: position(start),
        end: position(end),
        new_text: new[start..new_end].to_string(),
    }
}
