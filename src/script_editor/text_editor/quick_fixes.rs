//! The language server's quick fixes at the caret: asked for on Ctrl+. and
//! applied as one undo step, like a rename.

use super::lsp::position_json;
use super::TextEditor;
use futures::FutureExt as _;
use gpui::*;
use mockaco_core::TextPosition;
use pulsar_lsp::{DiagnosticSource, LanguageServer};
use serde_json::{json, Value};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// How long a server may take to answer before the menu goes on without it.
const TIMEOUT: Duration = Duration::from_secs(2);

/// One fix a server offered, for the text as it was then.
#[derive(Clone)]
pub struct QuickFix {
    pub title: String,
    action: Value,
    path: PathBuf,
    version: i32,
    server: Entity<LanguageServer>,
}

impl TextEditor {
    /// The fixes of `path`'s language server at the caret, the preferred ones
    /// first. None without a server, with a selection, or when it is too slow.
    pub fn quick_fixes(&mut self, path: &Path, cx: &mut Context<Self>) -> Task<Vec<QuickFix>> {
        let Ok((index, server, view, uri)) = self.lsp_target_for(path, cx) else {
            return Task::ready(Vec::new());
        };
        let Some(caret) = view.update(cx, |view, _| view.lsp_request_at_caret()) else {
            return Task::ready(Vec::new());
        };
        let source = DiagnosticSource::Server(server.read(cx).id().clone());
        let published: Vec<Value> = self
            .servers()
            .map(|servers| servers.read(cx).diagnostics())
            .map(|store| store.read(cx).for_file(path))
            .unwrap_or_default()
            .into_iter()
            .filter(|(from, _)| *from == source)
            .filter_map(|(_, diagnostic)| diagnostic.raw_lsp_diagnostic)
            .collect();
        let params = request_params(&uri, caret.position, published);
        let Ok(response) = server
            .read(cx)
            .send_request_async("textDocument/codeAction", params)
        else {
            return Task::ready(Vec::new());
        };
        let (path, version) = (path.to_path_buf(), self.open_files[index].version);
        cx.spawn(async move |_, cx| {
            let Some(response) = answer(response.recv_async(), cx).await else {
                return Vec::new();
            };
            offered(&response)
                .into_iter()
                .map(|(title, action)| QuickFix {
                    title,
                    action,
                    path: path.clone(),
                    version,
                    server: server.clone(),
                })
                .collect()
        })
    }

    /// Applies `fix` to the open buffers and the files on disk. Nothing
    /// happens when its file changed since the server offered it.
    pub fn apply_quick_fix(&mut self, fix: QuickFix, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut action = fix.action.clone();
            if action.get("edit").is_none() {
                let request =
                    cx.update(|cx| fix.server.read(cx).resolve_code_action_async(&action));
                let Ok(request) = request else {
                    return;
                };
                let Some(resolved) = answer(request.recv_async(), cx).await else {
                    return;
                };
                action = resolved.get("result").cloned().unwrap_or(Value::Null);
            }
            let Some(edit) = action.get("edit") else {
                tracing::warn!("the quick fix `{}` has no edit", fix.title);
                return;
            };
            let unchanged = this.update(cx, |this, _| {
                this.open_files
                    .iter()
                    .any(|file| file.path == fix.path && file.version == fix.version)
            });
            if !matches!(unchanged, Ok(true)) {
                tracing::info!("the file changed before `{}` was applied", fix.title);
                return;
            }
            let outcome = pulsar_lsp::WorkspaceEdit::from_value(edit).and_then(|edit| {
                cx.update(|cx| pulsar_lsp::edit::apply_workspace_edit_in_app(&edit, cx))
            });
            if let Err(error) = outcome {
                tracing::warn!("quick fix `{}` failed: {error}", fix.title);
            }
        })
        .detach();
    }
}

/// The server's answer, unless it takes too long or goes away.
async fn answer<E>(
    response: impl Future<Output = Result<Value, E>>,
    cx: &AsyncApp,
) -> Option<Value> {
    let response = response.fuse();
    futures::pin_mut!(response);
    futures::select! {
        response = response => response.ok(),
        _ = cx.background_executor().timer(TIMEOUT).fuse() => None,
    }
}

/// Asks for the fixes of the problems under the caret, or else of those on
/// its line: a missing colon is marked after the place one looks at.
fn request_params(uri: &str, caret: TextPosition, published: Vec<Value>) -> Value {
    let caret = (caret.line as u64, caret.column as u64);
    let (on_line, mut asked): (Vec<_>, Vec<_>) = published
        .into_iter()
        .filter_map(|diagnostic| Some((range_of(&diagnostic)?, diagnostic)))
        .filter(|((start, end), _)| start.0 <= caret.0 && caret.0 <= end.0)
        .partition(|((start, end), _)| caret < *start || *end < caret);
    if asked.is_empty() {
        asked = on_line;
    }
    let start = asked.iter().map(|((start, _), _)| *start).min();
    let end = asked.iter().map(|((_, end), _)| *end).max();
    let position = |at: (u64, u64)| {
        position_json(TextPosition {
            line: at.0 as usize,
            column: at.1 as usize,
        })
    };
    json!({
        "textDocument": { "uri": uri },
        "range": {
            "start": position(start.unwrap_or(caret)),
            "end": position(end.unwrap_or(caret)),
        },
        "context": {
            "diagnostics": asked.into_iter().map(|(_, diagnostic)| diagnostic).collect::<Vec<_>>(),
            "only": ["quickfix"],
            "triggerKind": 1,
        },
    })
}

type Position = (u64, u64);

fn range_of(diagnostic: &Value) -> Option<(Position, Position)> {
    let position = |name: &str| {
        let position = diagnostic.get("range")?.get(name)?;
        Some((
            position.get("line")?.as_u64()?,
            position.get("character")?.as_u64()?,
        ))
    };
    Some((position("start")?, position("end")?))
}

/// The actions of a response that can be applied: they carry an edit, or the
/// `data` to ask for it. Preferred ones come first.
fn offered(response: &Value) -> Vec<(String, Value)> {
    let preferred = |action: &Value| action.get("isPreferred") == Some(&Value::Bool(true));
    let mut actions: Vec<&Value> = response
        .get("result")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|action| action.get("disabled").is_none())
        .filter(|action| action.get("edit").is_some() || action.get("data").is_some())
        .collect();
    actions.sort_by_key(|action| !preferred(action));
    actions
        .into_iter()
        .filter_map(|action| Some((action.get("title")?.as_str()?.to_owned(), action.clone())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui::*` brings a `test` attribute that would shadow the built-in one.
    use core::prelude::v1::test;

    fn problem(line: u64, start: u64, end: u64) -> Value {
        json!({
            "message": format!("{line}:{start}"),
            "range": {
                "start": { "line": line, "character": start },
                "end": { "line": line, "character": end },
            },
        })
    }

    fn at(line: usize, column: usize) -> TextPosition {
        TextPosition { line, column }
    }

    #[test]
    fn the_problem_under_the_caret_is_asked_about() {
        let problems = vec![problem(2, 0, 4), problem(2, 15, 19), problem(3, 0, 1)];
        let params = request_params("file:///a.json", at(2, 15), problems);
        assert_eq!(
            params["context"]["diagnostics"],
            json!([problem(2, 15, 19)])
        );
        assert_eq!(params["range"], problem(2, 15, 19)["range"]);
    }

    #[test]
    fn beside_a_problem_its_line_is_asked_about() {
        let problems = vec![problem(2, 15, 19), problem(3, 0, 1)];
        let params = request_params("file:///a.json", at(2, 4), problems);
        assert_eq!(
            params["context"]["diagnostics"],
            json!([problem(2, 15, 19)])
        );
        assert_eq!(params["range"], problem(2, 15, 19)["range"]);
    }

    #[test]
    fn without_a_problem_the_caret_is_asked_about() {
        let params = request_params("file:///a.json", at(1, 4), vec![problem(2, 0, 1)]);
        assert_eq!(params["context"]["diagnostics"], json!([]));
        assert_eq!(params["range"], problem(1, 4, 4)["range"]);
    }

    #[test]
    fn preferred_fixes_come_first_and_those_without_an_edit_are_left_out() {
        let response = json!({ "result": [
            { "title": "other", "edit": {} },
            { "title": "a command", "command": "x" },
            { "title": "not now", "edit": {}, "disabled": { "reason": "no" } },
            { "title": "later", "data": 1 },
            { "title": "best", "edit": {}, "isPreferred": true },
        ]});
        let titles: Vec<String> = offered(&response).into_iter().map(|fix| fix.0).collect();
        assert_eq!(titles, ["best", "other", "later"]);
        assert!(offered(&json!({ "result": null })).is_empty());
        assert!(offered(&json!({ "error": {} })).is_empty());
    }
}
