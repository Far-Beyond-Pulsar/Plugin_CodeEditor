//! An open file and what is on disk: a tab follows its file when another
//! program writes it.
//!
//! Each file of a working editor is watched with the function the host handed
//! over (`EditorServices::watch_file`). After a change the file is read in an
//! editor task. A tab with no unsaved edits takes the new text. One with unsaved
//! edits, or a proposal under review, keeps its text and what it last read, so
//! that saving still asks.

use super::{read_file, shared, OpenFile, TextEditor};
use crate::script_editor::ai::tools as ai_tools;
use editor_task_queue::{TaskDescription, TaskDuration};
use engine_fs::virtual_fs as vfs;
use engine_fs::watchers::FileWatch;
use futures::channel::mpsc::UnboundedReceiver;
use futures::StreamExt as _;
use gpui::*;
use ui::collab::Shared;
use ui_common::in_task::InTask as _;

/// How the file on disk stands to what the tab last read or wrote.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub(super) enum OnDisk {
    #[default]
    Same,
    Changed,
    Removed,
}

impl OnDisk {
    /// After the tab's own read: a file that was not there is `Removed`.
    pub(super) fn of_load(loaded: bool, unreadable: bool) -> Self {
        if loaded || unreadable {
            Self::Same
        } else {
            Self::Removed
        }
    }
}

impl OpenFile {
    /// The file holds `content`, which is what the tab now goes by: saving over
    /// it needs no question.
    pub(super) fn agrees(&mut self, content: String) {
        if let Some(state) = self.shared.as_mut() {
            state.saved = Some(content.clone());
        }
        self.disk = Some(content);
        self.on_disk = OnDisk::Same;
        // A read still under way is of something older.
        self.rereading = None;
    }

    /// `same`, `changed` or `removed`; `unknown` for a file nothing reports
    /// changes of, and for one that could not be read.
    pub(super) fn on_disk_name(&self) -> &'static str {
        if self.unreadable || !self.watch.as_ref().is_some_and(FileWatch::is_watched) {
            return "unknown";
        }
        match self.on_disk {
            OnDisk::Same => "same",
            OnDisk::Changed => "changed",
            OnDisk::Removed => "removed",
        }
    }
}

impl TextEditor {
    /// Reads again each file whose watch reports a change.
    pub(super) fn follow_disk(
        &mut self,
        mut changes: UnboundedReceiver<EntityId>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            while let Some(view) = changes.next().await {
                if this.update(cx, |this, cx| this.reread(view, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Watch file `index` under its present path. A diff view shows history and
    /// watches nothing, and a cloud path has no watcher.
    ///
    /// Finding the real path reads the disk, so the subscribing is an editor
    /// task. The file is read once it is done: it may have changed meanwhile.
    pub(super) fn watch_disk(&mut self, index: usize, cx: &mut Context<Self>) {
        let (Some(watch), true) = (self.watch, self.shares) else {
            return;
        };
        let changes = self.file_changes.clone();
        let Some(file) = self.open_files.get_mut(index) else {
            return;
        };
        let view = file.view.entity_id();
        file.watch = None;
        file.watching = None;
        if vfs::is_cloud_path(&file.path) {
            return;
        }
        let path = file.path.clone();
        file.watching = Some(cx.try_in_task(
            TaskDescription::new("Watch file", "code editor", TaskDuration::Short),
            move |_| {
                // The watcher names a file by its real path.
                let path = ai_tools::resolved(&path).unwrap_or(path);
                watch(
                    path,
                    Box::new(move || {
                        // Nothing to tell once the editor is gone.
                        let _ = changes.unbounded_send(view);
                    }),
                )
            },
            move |this: &mut Self, watch, cx| {
                let Some(index) = this.index_of_view(view) else {
                    return;
                };
                if let Ok(watch) = watch {
                    this.open_files[index].watch = Some(watch);
                    this.reread(view, cx);
                }
            },
        ));
    }

    /// Read the file of `view` in an editor task after a change.
    pub(super) fn reread(&mut self, view: EntityId, cx: &mut Context<Self>) {
        let Some(index) = self.index_of_view(view) else {
            return;
        };
        // The read under way may be of the old content: start it again.
        if self.open_files[index].loading.is_some() {
            self.start_loading(index, cx);
            return;
        }
        let path = self.open_files[index].path.clone();
        self.open_files[index].rereading = Some(cx.try_in_task(
            TaskDescription::new("Read changed file", "code editor", TaskDuration::Short),
            move |ctx| {
                ctx.set_phase("Reading");
                read_file(&path)
            },
            move |this: &mut Self, read, cx| {
                // A task that did not run says nothing about the file.
                if let Ok(read) = read {
                    this.take_disk(view, read, cx);
                }
            },
        ));
    }

    /// Put what the file holds now into the tab of `view`, or note that the tab
    /// no longer has it. `Err` is the message and whether the file exists.
    pub(super) fn take_disk(
        &mut self,
        view: EntityId,
        read: Result<String, (String, bool)>,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.index_of_view(view) else {
            return;
        };
        let shared = Shared::get(cx);
        let file = &mut self.open_files[index];
        if let Some(task) = file.rereading.take() {
            task.detach();
        }
        let found = match read {
            Ok(found) => found,
            Err((error, there)) => {
                tracing::debug!("Could not read {:?} again: {}", file.path, error);
                file.on_disk = if there {
                    OnDisk::Changed
                } else {
                    OnDisk::Removed
                };
                return;
            }
        };
        // What the tab read, or what a tool is writing for it right now.
        if (file.loaded && file.disk.as_ref() == Some(&found))
            || file.saving.as_ref() == Some(&found)
        {
            file.on_disk = OnDisk::Same;
            return;
        }
        let current = file.view.read(cx).text();
        let was_modified = file.is_modified;
        let reviewing = file.view.read(cx).is_reviewing();
        if !file.loaded {
            // The tab shows nothing of the file: it was missing, or could not
            // be read.
            if was_modified || reviewing {
                file.on_disk = OnDisk::Changed;
                return;
            }
            file.loaded = true;
            file.unreadable = false;
            file.agrees(found.clone());
            // Replaced, not edited: there is nothing to undo back to.
            file.view
                .update(cx, |view, cx| view.replace_text(found, cx));
            file.version = file.version.saturating_add(1);
            shared::leave(file, cx);
            self.sync_session(cx);
            self.lsp_open_pending(cx);
            self.lsp_sync(index, cx);
            self.lsp_check(index, cx);
        } else if found == current {
            file.agrees(found);
            file.is_modified = false;
        } else if was_modified || reviewing || shared::others_typing(file, shared.as_ref()) {
            file.on_disk = OnDisk::Changed;
            return;
        } else {
            file.agrees(found.clone());
            file.reloading = Some(found.clone());
            shared::set_text(&file.view, &current, &found, cx);
        }
        cx.notify();
    }
}
