//! `code_editor_save`: the checks and the write of [`TextEditor`]'s save, with
//! the reading and writing in an editor task. It never opens a dialog.

use super::{write_checked, SaveError, TextEditor};
use editor_task_queue::writes;
use gpui::*;
use serde_json::{json, Value};
use std::path::Path;
use std::sync::mpsc::Sender;
use std::time::Instant;

impl TextEditor {
    /// Starts saving the open file at `path` and answers `reply` when it is
    /// written, or at once when it is not to be. A request taken up after
    /// `until` does nothing: the tool has told its caller that it failed.
    pub(super) fn save_for_tool(
        &mut self,
        path: &Path,
        until: Instant,
        reply: Sender<Result<Value, String>>,
        cx: &mut Context<Self>,
    ) {
        if Instant::now() >= until {
            return;
        }
        if let Err(why) = self.start_tool_save(path, reply.clone(), cx) {
            let _ = reply.send(Err(format!("{why} Nothing was written.")));
        }
    }

    fn start_tool_save(
        &mut self,
        path: &Path,
        reply: Sender<Result<Value, String>>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let name = path.display().to_string();
        let index = self
            .open_files
            .iter()
            .position(|file| file.path == path)
            .ok_or_else(|| format!("{name} is not open."))?;
        let file = &mut self.open_files[index];
        if file.loading.is_some() {
            return Err(format!("{name} is still loading; try again."));
        }
        if file.unreadable {
            return Err(format!(
                "{name} could not be read, so writing it would replace it."
            ));
        }
        if file.view.read(cx).is_reviewing() {
            return Err(format!(
                "{name} has a proposal waiting for the user's review. Wait for them to accept or \
                 reject it."
            ));
        }
        if file.saving.is_some() {
            return Err(format!("A save of {name} is already under way."));
        }
        let view = file.view.entity_id();
        let content = file.view.read(cx).text();
        let known = file.disk.clone();
        file.saving = Some(content.clone());
        let (write_path, written, expected) = (file.path.clone(), content.clone(), known.clone());
        // Behind the saves that wait, and ahead of those asked for later.
        let done = writes::write_to(vec![write_path.clone()], "Save file", move || {
            write_checked(&write_path, &written, expected.as_deref(), true)
        });
        let path = path.to_path_buf();
        cx.spawn(async move |this, cx| {
            let result = done.await;
            let answer = match result {
                Ok(Ok(())) => {
                    // The file is written, whatever became of the tab.
                    let _ = this.update(cx, |this, cx| {
                        let Some(index) = this.index_of_view(view) else {
                            return;
                        };
                        this.open_files[index].saving = None;
                        // A reload since the save began has the last word.
                        if this.open_files[index].disk != known {
                            return;
                        }
                        // Another program may have written after us, and the
                        // read of that is dropped by `wrote`.
                        let pending = this.open_files[index].rereading.is_some();
                        this.wrote(index, content.clone(), cx);
                        if pending {
                            this.reread(view, cx);
                        }
                    });
                    Ok(json!({
                        "saved": true,
                        "path": path.display().to_string(),
                        "bytes": content.len(),
                        "lines": content.lines().count(),
                    }))
                }
                failed => {
                    let _ = this.update(cx, |this, _| {
                        if let Some(index) = this.index_of_view(view) {
                            this.open_files[index].saving = None;
                        }
                    });
                    Err(match failed {
                        Ok(Err(SaveError::Changed(_))) => format!(
                            "{} has changed on disk since the editor read it, so nothing was \
                             written. The user has to choose between the two.",
                            path.display()
                        ),
                        Ok(Err(SaveError::Failed(reason))) => {
                            format!("{} could not be written: {reason}", path.display())
                        }
                        _ => format!("The save of {} did not finish.", path.display()),
                    })
                }
            };
            let _ = reply.send(answer);
        })
        .detach();
        Ok(())
    }
}
