//! The editor's tools for the agent chat panel.
//!
//! The chat runs tools on its own worker thread, but the open documents live
//! in GPUI entities that only the UI thread may touch. Each [`TextEditor`]
//! registers a request channel here under the paths of its open files; a tool
//! sends a [`BufferRequest`], the editor answers it on the UI thread, and the
//! tool waits for the reply.
//!
//! Tools read what the user sees (unsaved edits included) and never write to
//! disk or to the buffer directly: an edit is a *proposal* that lands as
//! Mockaco's inline review, where the user accepts or rejects each hunk.
//!
//! [`TextEditor`]: crate::script_editor::TextEditor

use super::prompt::{region_lines, splice};
use anyhow::{anyhow, bail, Result};
use engine_fs::virtual_fs as vfs;
use futures::channel::mpsc::UnboundedSender;
use plugin_editor_api::{AiToolDefinition, PluginError};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tool_registry::{DynamicTool, ToolContext, ToolEffect, ToolRegistry};

/// How long a tool waits for the UI thread before giving up.
const REPLY_TIMEOUT: Duration = Duration::from_secs(20);
/// The most lines `code_editor_read` returns at once.
const MAX_READ_LINES: usize = 2000;

/// What a tool asks of an open document.
#[derive(Debug)]
pub(crate) enum BufferOp {
    /// Open `path` as a tab in the editor holding this channel, without
    /// stealing focus. Sent through the global open handler when a tool needs
    /// a file that is not open yet (see [`request_open`]).
    Open,
    OpenFiles,
    /// Write the buffer to its file (`text_editor/save_tool.rs`). Not begun
    /// after `until`, when the tool has given up.
    Save {
        until: Instant,
    },
    Read {
        start_line: Option<usize>,
        end_line: Option<usize>,
    },
    Selection,
    Diagnostics,
    /// Replace 1-based inclusive lines `start_line..=end_line` (an
    /// `end_line` one short of `start_line` inserts before `start_line`).
    ProposeEdit {
        start_line: usize,
        end_line: usize,
        new_text: String,
    },
    ProposeFile {
        content: String,
    },
    GoTo {
        line: usize,
        column: usize,
    },
}

pub(crate) struct BufferRequest {
    pub path: PathBuf,
    pub op: BufferOp,
    pub reply: mpsc::Sender<Result<Value, String>>,
}

type Senders = HashMap<String, (PathBuf, UnboundedSender<BufferRequest>)>;

fn senders() -> &'static Mutex<Senders> {
    static SENDERS: OnceLock<Mutex<Senders>> = OnceLock::new();
    SENDERS.get_or_init(Default::default)
}

/// The working editors by their ids, also those whose files another editor
/// opened too: the tools that answer for every tab ask each.
type Editors = std::collections::BTreeMap<u64, UnboundedSender<BufferRequest>>;

fn editors() -> &'static Mutex<Editors> {
    static EDITORS: OnceLock<Mutex<Editors>> = OnceLock::new();
    EDITORS.get_or_init(Default::default)
}

pub(crate) fn register_editor(id: u64, sender: UnboundedSender<BufferRequest>) {
    if let Ok(mut editors) = editors().lock() {
        editors.insert(id, sender);
    }
}

pub(crate) fn unregister_editor(id: u64) {
    if let Ok(mut editors) = editors().lock() {
        editors.remove(&id);
    }
}

/// A tab as its editor lists it, and where to reach that editor.
struct Tab {
    editor: UnboundedSender<BufferRequest>,
    listed: Value,
}

impl Tab {
    fn path(&self) -> &str {
        self.listed["path"].as_str().unwrap_or_default()
    }

    fn unsaved(&self) -> bool {
        self.listed["unsaved_changes"] == true
    }
}

/// Every open tab of every editor.
fn open_tabs() -> Result<Vec<Tab>> {
    let senders: Vec<_> = editors()
        .lock()
        .map_err(|_| anyhow!("The editor registry is unavailable."))?
        .values()
        .cloned()
        .collect();
    let mut tabs = Vec::new();
    for sender in senders {
        let (reply, answer) = mpsc::channel();
        let request = BufferRequest {
            path: PathBuf::new(),
            op: BufferOp::OpenFiles,
            reply,
        };
        // An editor that is gone has no tabs.
        if sender.unbounded_send(request).is_err() {
            continue;
        }
        let mut listed = match answer.recv_timeout(REPLY_TIMEOUT) {
            Ok(listed) => listed.map_err(|message| anyhow!(message))?,
            Err(mpsc::RecvTimeoutError::Disconnected) => continue,
            Err(mpsc::RecvTimeoutError::Timeout) => bail!("An editor did not answer in time."),
        };
        if let Some(files) = listed.get_mut("files").and_then(Value::as_array_mut) {
            tabs.extend(std::mem::take(files).into_iter().map(|listed| Tab {
                editor: sender.clone(),
                listed,
            }));
        }
    }
    Ok(tabs)
}

/// The tabs as `code_editor_list_open_files` answers them. Where there are
/// several editors, `active` is the file the chat is about.
fn listed_tabs(bound: Option<&Path>) -> Result<Vec<Value>> {
    let several = editors().lock().is_ok_and(|editors| editors.len() > 1);
    let mut tabs: Vec<Value> = open_tabs()?.into_iter().map(|tab| tab.listed).collect();
    if several {
        for tab in &mut tabs {
            let active = bound.is_some_and(|bound| {
                tab["path"]
                    .as_str()
                    .is_some_and(|path| key(Path::new(path)) == key(bound))
            });
            tab["active"] = json!(active);
        }
    }
    Ok(tabs)
}

/// The tab `code_editor_save` is about: the one of `path`, which has to be
/// open, or else the only open file with unsaved edits. A file open in two
/// editors is saved from the one that has the edits.
fn save_target(args: &Value) -> Result<Tab> {
    let mut tabs = open_tabs()?;
    if let Some(path) = args.get("path").and_then(Value::as_str) {
        let path = in_project(Path::new(path), project_root().as_deref());
        let wanted = key(&path);
        let real = resolved(&path).map(|path| key(&path));
        let open: Vec<String> = tabs.iter().map(|tab| tab.path().to_owned()).collect();
        tabs.retain(|tab| {
            let tab = Path::new(tab.path());
            key(tab) == wanted
                || real.is_some() && resolved(tab).map(|tab| key(&tab)) == real
        });
        if tabs.is_empty() {
            bail!(
                "{} is not open in the code editor, so nothing was written. Open: {}.",
                path.display(),
                named(&open)
            );
        }
        if tabs.iter().any(Tab::unsaved) {
            tabs.retain(Tab::unsaved);
        }
    } else {
        tabs.retain(Tab::unsaved);
        if tabs.is_empty() {
            bail!("No open file has unsaved edits, so nothing was written.");
        }
    }
    let mut paths: Vec<String> = tabs.iter().map(|tab| tab.path().to_owned()).collect();
    paths.sort();
    paths.dedup_by_key(|path| key(Path::new(path)));
    if paths.len() > 1 {
        bail!(
            "Several open files have unsaved edits; pass `path`: {}.",
            named(&paths)
        );
    }
    if tabs.len() > 1 && tabs[0].unsaved() {
        bail!(
            "{} has unsaved edits in {} tabs, so nothing was written. The user has to choose.",
            paths[0],
            tabs.len()
        );
    }
    Ok(tabs.swap_remove(0))
}

/// The first few of `paths`, and how many there are besides.
fn named(paths: &[String]) -> String {
    const SHOWN: usize = 10;
    match paths {
        [] => "nothing".to_owned(),
        _ if paths.len() <= SHOWN => paths.join(", "),
        _ => format!(
            "{} and {} more",
            paths[..SHOWN].join(", "),
            paths.len() - SHOWN
        ),
    }
}

/// Paths compare equal across `\` / `/`, the Windows verbatim prefix and, on
/// Windows, case.
pub(crate) fn key(path: &Path) -> String {
    let path = plugin_editor_api::strip_verbatim(path.to_path_buf());
    let text = path.to_string_lossy().replace('\\', "/");
    let text = text.strip_prefix("//?/").unwrap_or(&text);
    if cfg!(windows) {
        text.to_lowercase()
    } else {
        text.to_owned()
    }
}

/// Routes tool requests for `path` to `sender` until [`unregister`].
pub(crate) fn register(path: &Path, sender: UnboundedSender<BufferRequest>) {
    if let Ok(mut map) = senders().lock() {
        map.insert(key(path), (path.to_path_buf(), sender));
    }
}

pub(crate) fn unregister(path: &Path) {
    if let Ok(mut map) = senders().lock() {
        map.remove(&key(path));
    }
}

/// Whether any editor currently holds `path` open.
fn is_open(path: &Path) -> bool {
    senders()
        .lock()
        .is_ok_and(|map| map.contains_key(&key(path)))
}

// ---- The global "open this file" handler ------------------------------------
//
// Tools that end in a review (or that show the user a location) need the file
// open, but the chat must not require the user to have opened it first. One
// slot holds the sender of the most recently created editor; it answers
// [`BufferOp::Open`] by opening the path as an unfocused tab. Several editors
// can exist at once — the newest one takes the slot, and only its own release
// clears it.

type OpenSlot = (u64, UnboundedSender<BufferRequest>);

fn open_handler_slot() -> &'static Mutex<Option<OpenSlot>> {
    static SLOT: OnceLock<Mutex<Option<OpenSlot>>> = OnceLock::new();
    SLOT.get_or_init(Default::default)
}

static NEXT_OPEN_HANDLER_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_open_handler_id() -> u64 {
    NEXT_OPEN_HANDLER_ID.fetch_add(1, Ordering::SeqCst)
}

/// Routes tool "open this file" requests to `sender` until
/// [`unregister_open_handler`].
pub(crate) fn register_open_handler(id: u64, sender: UnboundedSender<BufferRequest>) {
    if let Ok(mut slot) = open_handler_slot().lock() {
        *slot = Some((id, sender));
    }
}

/// Clears the open handler only when it still belongs to `id`: a newer editor
/// may have taken the slot over, and that one must survive.
pub(crate) fn unregister_open_handler(id: u64) {
    if let Ok(mut slot) = open_handler_slot().lock() {
        if slot.as_ref().is_some_and(|(owner, _)| *owner == id) {
            *slot = None;
        }
    }
}

/// Asks the editor holding the open handler to open `path` in a tab and waits
/// for it. When this returns Ok the path has a per-path sender like any file
/// the user opened, so [`call`] can reach it afterwards.
fn request_open(path: &Path) -> Result<()> {
    let sender = open_handler_slot()
        .lock()
        .map_err(|_| anyhow!("The editor registry is unavailable."))?
        .as_ref()
        .map(|(_, sender)| sender.clone())
        .ok_or_else(|| {
            anyhow!(
                "{} is not open in the code editor, and no editor panel is available to open it.",
                path.display()
            )
        })?;
    let (reply, answer) = mpsc::channel();
    sender
        .unbounded_send(BufferRequest {
            path: path.to_path_buf(),
            op: BufferOp::Open,
            reply,
        })
        .map_err(|_| anyhow!("The editor that would open {} was closed.", path.display()))?;
    answer
        .recv_timeout(REPLY_TIMEOUT)
        .map_err(|_| {
            anyhow!(
                "Opening {} in the editor did not finish in time.",
                path.display()
            )
        })?
        .map_err(|message| anyhow!(message))?;
    Ok(())
}

/// Makes sure `path` is open — and therefore reachable through [`call`] —
/// opening it first when it is not. Tools that end in a review use this so a
/// proposal never requires the user to have the file open already.
fn ensure_open(path: &Path) -> Result<()> {
    if is_open(path) {
        return Ok(());
    }
    contained(path)?;
    request_open(path)
}

/// The chat tools' open-handler slot is process-global; tests that create
/// editors serialize on this so one test's registration cannot be stolen
/// mid-request by another's. Poison-tolerant: one failing test must not cascade
/// into the others. Shared across modules (buffer_tools, lsp) for that reason.
#[cfg(test)]
pub(crate) static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn lock_tests() -> std::sync::MutexGuard<'static, ()> {
    let guard = TEST_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // An editor is released after its test let go of the lock, or never when
    // the test failed: its files are not open for the next one.
    if let Ok(mut map) = senders().lock() {
        map.clear();
    }
    if let Ok(mut map) = editors().lock() {
        map.clear();
    }
    *test_project() = None;
    guard
}

/// The project the tools keep to.
fn project_root() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(root) = test_project().clone() {
        return Some(root);
    }
    engine_state::get_project_path().map(PathBuf::from)
}

/// The project a test pretends is open, until the next [`lock_tests`].
#[cfg(test)]
pub(crate) fn test_project() -> std::sync::MutexGuard<'static, Option<PathBuf>> {
    static PROJECT: Mutex<Option<PathBuf>> = Mutex::new(None);
    PROJECT
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Refuses a closed file outside the open project, on disk or not: the tools
/// neither read nor open it. A file the user opened from outside never gets
/// here. With no project any path is allowed, matching what the editor opens;
/// a cloud project follows virtual_fs's own semantics. A path or a project
/// that cannot be resolved is refused.
fn contained(path: &Path) -> Result<()> {
    let Some(root) = project_root().filter(|root| !vfs::is_cloud_path(root)) else {
        return Ok(());
    };
    let Ok(canonical_root) = vfs::canonicalize(&root) else {
        bail!(
            "The open project root ({}) could not be resolved, so the tools cannot keep to it; \
             refusing.",
            root.display()
        );
    };
    // A plugin's mounted folder is its own canonical form, spelled like `root`.
    let inside = resolved(path)
        .filter(|path| !path.components().any(|part| part == Component::ParentDir))
        .is_some_and(|path| is_under(&path, &canonical_root) || is_under(&path, &root));
    if !inside {
        bail!(
            "{} is outside the open project ({}), so it was not read or opened. Pass the path \
             of a file in the project, or ask the user to open this one.",
            path.display(),
            root.display()
        );
    }
    Ok(())
}

fn is_under(path: &Path, root: &Path) -> bool {
    key(path)
        .strip_prefix(key(root).trim_end_matches('/'))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// Reads a file that is not open in any editor straight from disk. A closed
/// file has no unsaved edits, so the disk is exactly what the user sees.
fn read_from_disk(path: &Path) -> Result<String> {
    contained(path)?;
    vfs::read_to_string(path)
        .map_err(|error| anyhow!("{} could not be read from disk: {error}", path.display()))
}

/// Sends `op` to the editor holding `path` and waits for its answer.
fn call(path: &Path, op: BufferOp) -> Result<Value> {
    let sender = senders()
        .lock()
        .map_err(|_| anyhow!("The editor registry is unavailable."))?
        .get(&key(path))
        .map(|(_, sender)| sender.clone())
        .ok_or_else(|| {
            anyhow!(
                "{} is not open in the code editor. Use code_editor_list_open_files to see what is.",
                path.display()
            )
        })?;
    call_editor(&sender, path, op)
}

/// [`call`] to a chosen editor.
fn call_editor(
    editor: &UnboundedSender<BufferRequest>,
    path: &Path,
    op: BufferOp,
) -> Result<Value> {
    let (reply, answer) = mpsc::channel();
    editor
        .unbounded_send(BufferRequest {
            path: path.to_path_buf(),
            op,
            reply,
        })
        .map_err(|_| anyhow!("The editor holding {} was closed.", path.display()))?;
    answer
        .recv_timeout(REPLY_TIMEOUT)
        .map_err(|_| anyhow!("The editor did not answer in time."))?
        .map_err(|message| anyhow!(message))
}

/// The text of a closed file, for a tool about to open it. A file that cannot
/// be read would open as an empty document, and saving that loses the file.
fn closed_text(path: &Path) -> Result<String> {
    contained(path)?;
    vfs::read_to_string(path).map_err(|error| {
        anyhow!(
            "{} could not be read, so it was not opened: {error}",
            path.display()
        )
    })
}

/// `path` with links resolved. A file may not be on disk (yet), nor its
/// folders: then the nearest folder that is gets resolved. None for a link that
/// leads nowhere.
pub(crate) fn resolved(path: &Path) -> Option<PathBuf> {
    let mut missing = Vec::new();
    let mut existing = path;
    loop {
        if let Ok(found) = vfs::canonicalize(existing) {
            return Some(missing.iter().rev().fold(found, |at, name| at.join(name)));
        }
        if vfs::is_symlink(existing).unwrap_or(false) {
            return None;
        }
        missing.push(existing.file_name()?);
        existing = existing.parent()?;
    }
}

/// The path under which an editor holds the file `path`, which may be spelled
/// another way (through a junction or link).
fn open_as(path: &Path) -> Option<PathBuf> {
    let open: Vec<PathBuf> = {
        let map = senders().lock().ok()?;
        if let Some((open, _)) = map.get(&key(path)) {
            return Some(open.clone());
        }
        map.values().map(|(open, _)| open.clone()).collect()
    };
    let wanted = key(&resolved(path)?);
    open.into_iter()
        .find(|open| resolved(open).is_some_and(|open| key(&open) == wanted))
}

/// `path` as a tool means it: a relative one is in the project at `root`. What
/// comes back still has to pass [`contained`] before a closed file is touched.
fn in_project(path: &Path, root: Option<&Path>) -> PathBuf {
    match root {
        Some(root) if path.is_relative() && !vfs::is_cloud_path(path) => root.join(path),
        _ => path.to_path_buf(),
    }
}

/// The file `path` binds a call to, open or not. Callers that have none pass a
/// path all the same: a folder (the tool panel, the project's `root`) or a name
/// without extension that does not exist (the MCP server). A missing file with
/// an extension counts, so the call does not land in another file.
fn bound_file(path: &Path, root: Option<&Path>) -> Option<PathBuf> {
    let path = in_project(path, root);
    if let Some(open) = open_as(&path) {
        return Some(open);
    }
    // Not every provider knows the root itself, and its name may have a dot.
    if root.is_some_and(|root| root == path) {
        return None;
    }
    let is_file = match vfs::metadata(&path) {
        Ok(meta) => !meta.is_dir,
        Err(_) => path.extension().is_some(),
    };
    is_file.then(|| plugin_editor_api::strip_verbatim(path))
}

/// The file a call is about: its `path` argument, else the file the chat is
/// bound to (open or not), else the only open file.
fn target(ctx: &ToolContext, args: &Value) -> Result<PathBuf> {
    if let Some(path) = args.get("path").and_then(Value::as_str) {
        let path = in_project(Path::new(path), project_root().as_deref());
        return Ok(open_as(&path).unwrap_or(path));
    }
    if let Some(path) = &ctx.current_file {
        let root = project_root();
        if let Some(bound) = bound_file(path, root.as_deref()) {
            return Ok(bound);
        }
    }
    let map = senders()
        .lock()
        .map_err(|_| anyhow!("The editor registry is unavailable."))?;
    let mut paths = map.values().map(|(path, _)| path);
    match (paths.next(), paths.next()) {
        (Some(only), None) => Ok(only.clone()),
        (None, _) => bail!("No file is open in the code editor."),
        _ => bail!("Several files are open; pass `path` (see code_editor_list_open_files)."),
    }
}

fn line_arg(args: &Value, name: &str) -> Result<Option<usize>> {
    match args.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .filter(|&line| line >= 1)
            .map(|line| Some(line as usize))
            .ok_or_else(|| anyhow!("`{name}` must be a line number, counting from 1.")),
    }
}

fn path_schema() -> Value {
    json!({
        "type": "string",
        "description": "File to act on, as a full path or one relative to the project. Defaults to the \
            file the chat is about, or the only open file."
    })
}

fn registry() -> &'static ToolRegistry {
    static REGISTRY: OnceLock<ToolRegistry> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut registry = ToolRegistry::new();
        let mut add = |tool: DynamicTool| registry.register(Arc::new(tool));

        add(DynamicTool::builder("code_editor_list_open_files")
            .description(
                "List the files open in the code editor, every tab, with whether each has unsaved \
                 edits, and `on_disk`: whether the file still holds what the tab last read or \
                 wrote (`same`, `changed`, `removed`, or `unknown` for a file that is not \
                 watched, such as one outside the project). A tab with no unsaved edits reloads \
                 by itself when another program writes its file. The first step when the user \
                 refers to \"the file\" or \"this code\".",
            )
            .category("code_editor")
            .effect(ToolEffect::ReadOnly)
            .parameters(json!({ "type": "object", "properties": {} }))
            .handler(|_, ctx| {
                let files = listed_tabs(ctx.current_file.as_deref())?;
                if files.is_empty() {
                    bail!("No file is open in the code editor.");
                }
                Ok(json!({ "files": files }))
            })
            .build());

        add(DynamicTool::builder("code_editor_save")
            .description(
                "Write one open file to disk as the editor shows it, which includes what the user \
                 typed and had not saved. Pass `path`, or none when only one open file has unsaved \
                 edits. There is no undo. Nothing is written for a file that is not open, is still \
                 loading or could not be read, has a proposal under review, or has changed on disk \
                 since the editor read it. An accepted proposal changes only the editor's text, so \
                 save before building or running it.",
            )
            .category("code_editor")
            .effect(ToolEffect::Destructive)
            .parameters(json!({
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Open file to save. Defaults to the only one with unsaved edits."
                    }
                }
            }))
            .handler(|args, _| {
                let tab = save_target(&args)?;
                let until = Instant::now() + REPLY_TIMEOUT;
                let path = PathBuf::from(tab.path());
                call_editor(&tab.editor, &path, BufferOp::Save { until })
            })
            .build());

        add(DynamicTool::builder("code_editor_read")
            .description(
                "Read a file as the user sees it in the editor, unsaved edits included. Lines \
                 are returned numbered from 1. Pass start_line/end_line to read a range; at most \
                 2000 lines come back at once. A file that is not open is read from disk instead \
                 — a closed file has no unsaved edits — and the result says which.",
            )
            .category("code_editor")
            .effect(ToolEffect::ReadOnly)
            .parameters(json!({
                "type": "object",
                "properties": {
                    "path": path_schema(),
                    "start_line": { "type": "integer", "description": "First line to return (1-based)." },
                    "end_line": { "type": "integer", "description": "Last line to return, inclusive." }
                }
            }))
            .handler(|args, ctx| {
                let path = target(ctx, &args)?;
                let start_line = line_arg(&args, "start_line")?;
                let end_line = line_arg(&args, "end_line")?;
                if is_open(&path) {
                    return call(
                        &path,
                        BufferOp::Read {
                            start_line,
                            end_line,
                        },
                    );
                }
                let text = read_from_disk(&path)?;
                let mut result = read_lines(&text, start_line, end_line);
                if let Some(object) = result.as_object_mut() {
                    object.insert("source".into(), json!("disk"));
                }
                Ok(result)
            })
            .build());

        add(DynamicTool::builder("code_editor_get_selection")
            .description(
                "The user's current selection and caret in a file: the selected text, its line \
                 range, and the caret position. Use it when the user says \"this\" or \"the selected code\".",
            )
            .category("code_editor")
            .effect(ToolEffect::ReadOnly)
            .parameters(json!({ "type": "object", "properties": { "path": path_schema() } }))
            .handler(|args, ctx| call(&target(ctx, &args)?, BufferOp::Selection))
            .build());

        add(DynamicTool::builder("code_editor_get_diagnostics")
            .description(
                "The current errors and warnings for a file, with line numbers, from every \
                 language server and compiler that reports on it. A file that is not open has no \
                 servers attached; the answer says so instead of opening it.",
            )
            .category("code_editor")
            .effect(ToolEffect::ReadOnly)
            .parameters(json!({ "type": "object", "properties": { "path": path_schema() } }))
            .handler(|args, ctx| {
                let path = target(ctx, &args)?;
                if !is_open(&path) {
                    return Ok(json!({
                        "count": 0,
                        "diagnostics": [],
                        "note": format!(
                            "{} is not open in the code editor; language servers only report on \
                             open files. Proposing an edit opens it and starts the server, or ask \
                             the user to open it.",
                            path.display()
                        ),
                    }));
                }
                call(&path, BufferOp::Diagnostics)
            })
            .build());

        add(DynamicTool::builder("code_editor_propose_edit")
            .description(
                "Propose replacing lines start_line..=end_line of a file with new_text. Nothing \
                 is changed yet: the edit appears in the editor as an inline diff and the user \
                 accepts or rejects each change. Prefer small, targeted edits over rewriting the \
                 whole file. To insert without replacing, pass end_line = start_line - 1. Line \
                 numbers refer to the file as code_editor_read shows it now; after a proposal is \
                 accepted they shift, so re-read before the next edit. Only one proposal can be \
                 pending per file.",
            )
            .category("code_editor")
            .effect(ToolEffect::Writes)
            .parameters(json!({
                "type": "object",
                "properties": {
                    "path": path_schema(),
                    "start_line": { "type": "integer", "description": "First line to replace (1-based)." },
                    "end_line": { "type": "integer", "description": "Last line to replace, inclusive." },
                    "new_text": { "type": "string", "description": "The replacement lines, without line numbers." }
                },
                "required": ["start_line", "end_line", "new_text"]
            }))
            .handler(|args, ctx| {
                let path = target(ctx, &args)?;
                let start_line = line_arg(&args, "start_line")?
                    .ok_or_else(|| anyhow!("`start_line` is required."))?;
                let end_line = args
                    .get("end_line")
                    .and_then(Value::as_u64)
                    .ok_or_else(|| anyhow!("`end_line` is required."))?
                    as usize;
                if end_line + 1 < start_line {
                    bail!("`end_line` must be at least start_line - 1.");
                }
                let new_text = args
                    .get("new_text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("`new_text` is required."))?
                    .to_owned();
                // Open first so the review has a view to land in; validated
                // arguments above mean a bad proposal never pops a tab.
                if !is_open(&path) {
                    contained(&path)?;
                    if !vfs::exists(&path).unwrap_or(true) {
                        bail!(
                            "{} does not exist. Use code_editor_replace_file to propose a new file.",
                            path.display()
                        );
                    }
                    apply_line_edit(&closed_text(&path)?, start_line, end_line, &new_text)
                        .map_err(|message| anyhow!(message))?;
                }
                ensure_open(&path)?;
                call(
                    &path,
                    BufferOp::ProposeEdit {
                        start_line,
                        end_line,
                        new_text,
                    },
                )
            })
            .build());

        add(DynamicTool::builder("code_editor_replace_file")
            .description(
                "Propose a new full content for a file. Like code_editor_propose_edit, the user \
                 reviews it as an inline diff. Use only when most of the file changes; otherwise \
                 propose targeted edits. A file that is not open is opened in a tab first so the \
                 review can be shown; focus is not stolen.",
            )
            .category("code_editor")
            .effect(ToolEffect::Writes)
            .parameters(json!({
                "type": "object",
                "properties": {
                    "path": path_schema(),
                    "content": { "type": "string", "description": "The complete new file." }
                },
                "required": ["content"]
            }))
            .handler(|args, ctx| {
                let path = target(ctx, &args)?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or_else(|| anyhow!("`content` is required."))?
                    .to_owned();
                // A file that does not exist yet is created by the review.
                if !is_open(&path) && vfs::exists(&path).unwrap_or(true) {
                    closed_text(&path)?;
                }
                ensure_open(&path)?;
                call(&path, BufferOp::ProposeFile { content })
            })
            .build());

        add(DynamicTool::builder("code_editor_go_to")
            .description("Scroll the editor to a line and put the caret there.")
            .category("code_editor")
            .effect(ToolEffect::Writes)
            .parameters(json!({
                "type": "object",
                "properties": {
                    "path": path_schema(),
                    "line": { "type": "integer", "description": "Line (1-based)." },
                    "column": { "type": "integer", "description": "Column (1-based). Default 1." }
                },
                "required": ["line"]
            }))
            .handler(|args, ctx| {
                let path = target(ctx, &args)?;
                let line = line_arg(&args, "line")?.ok_or_else(|| anyhow!("`line` is required."))?;
                let column = line_arg(&args, "column")?.unwrap_or(1);
                if !is_open(&path) {
                    closed_text(&path)?;
                }
                ensure_open(&path)?;
                call(&path, BufferOp::GoTo { line, column })
            })
            .build());

        registry
    })
}

pub fn ai_tools() -> Vec<AiToolDefinition> {
    registry()
        .definitions()
        .into_iter()
        .map(|def| {
            let mut tool = AiToolDefinition::new(def.name, def.description, def.parameters_schema);
            if let Some(category) = def.category {
                tool = tool.with_category(category);
            }
            if let Some(effect) = def.effect {
                tool = tool.with_effect(effect);
            }
            tool
        })
        .collect()
}

/// The tools for `file_path`: all of them for the files the editor opens,
/// that is the file types it registers (the languages' among them) and any
/// file that is open in it now.
pub fn capabilities_for_file(file_path: &Path) -> Vec<String> {
    let registered = || {
        file_path.extension().is_some_and(|extension| {
            crate::file_types::file_types()
                .iter()
                .any(|file_type| extension == file_type.extension.as_str())
        })
    };
    if !is_open(file_path) && !registered() {
        return Vec::new();
    }
    registry().names().into_iter().map(str::to_owned).collect()
}

pub fn execute_ai_tool(
    file_path: &Path,
    tool_name: &str,
    tool_args: Value,
) -> Result<Value, PluginError> {
    let ctx = ToolContext::new().with_current_file(file_path);
    registry()
        .execute(tool_name, tool_args, &ctx)
        .map_err(|error| PluginError::Other {
            message: error.to_string(),
        })
}

// ---- UI-thread side -----------------------------------------------------------

/// Numbered lines `start..=end` (1-based) of `text`.
pub(crate) fn read_lines(text: &str, start: Option<usize>, end: Option<usize>) -> Value {
    let lines: Vec<&str> = text.split('\n').collect();
    // A final newline is not a line of its own.
    let total = if text.ends_with('\n') {
        lines.len() - 1
    } else {
        lines.len()
    };
    let start = start.unwrap_or(1).max(1);
    let end = end.unwrap_or(total).min(total);
    let capped = end.min(start.saturating_add(MAX_READ_LINES - 1));
    let body: String = (start..=capped)
        .map(|number| format!("{number:>5}  {}\n", lines[number - 1]))
        .collect();
    json!({
        "total_lines": total,
        "start_line": start,
        "end_line": capped,
        "truncated": capped < end,
        "text": body,
    })
}

/// The whole-file text after replacing 1-based inclusive lines.
pub(crate) fn apply_line_edit(
    text: &str,
    start_line: usize,
    end_line: usize,
    new_text: &str,
) -> Result<String, String> {
    let total = if text.ends_with('\n') {
        text.split('\n').count() - 1
    } else {
        text.split('\n').count()
    };
    if start_line > total + 1 {
        return Err(format!(
            "start_line {start_line} is past the end of the file ({total} lines)."
        ));
    }
    if end_line > total {
        return Err(format!(
            "end_line {end_line} is past the end of the file ({total} lines)."
        ));
    }
    // An insertion is an empty region before `start_line`.
    if end_line + 1 == start_line {
        let region = start_line - 1..start_line - 1;
        let mut insertion = new_text.replace("\r\n", "\n");
        if !insertion.ends_with('\n') && !insertion.is_empty() {
            insertion.push('\n');
        }
        let at = super::prompt::region_bytes(text, &region).start;
        return Ok(format!("{}{insertion}{}", &text[..at], &text[at..]));
    }
    Ok(splice(text, &(start_line - 1..end_line), new_text))
}

/// 1-based `(line, column)` of byte `offset` in `text`; columns count chars.
pub(crate) fn line_column(text: &str, offset: usize) -> (usize, usize) {
    let offset = offset.min(text.len());
    let before = &text[..offset];
    let line = before.matches('\n').count() + 1;
    let column = before
        .rsplit('\n')
        .next()
        .map_or(0, |tail| tail.chars().count())
        + 1;
    (line, column)
}

/// The selection as the tool reports it.
pub(crate) fn selection_json(text: &str, selection: std::ops::Range<usize>) -> Value {
    let (start_line, start_column) = line_column(text, selection.start);
    let (end_line, end_column) = line_column(text, selection.end);
    let lines = region_lines(text, selection.clone());
    json!({
        "empty": selection.is_empty(),
        "start": { "line": start_line, "column": start_column },
        "end": { "line": end_line, "column": end_column },
        "lines": { "first": lines.start + 1, "last": lines.end },
        "text": text.get(selection).unwrap_or_default(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_canonical_path_has_the_key_of_the_plain_one() {
        for (canonical, plain) in [
            (r"\\?\C:\Game\a.rs", r"C:\Game\a.rs"),
            (r"\\?\UNC\server\share\a.rs", r"\\server\share\a.rs"),
        ] {
            assert_eq!(key(Path::new(canonical)), key(Path::new(plain)));
        }
    }

    #[test]
    fn reads_are_numbered_and_bounded() {
        let result = read_lines("a\nb\nc\n", Some(2), None);
        assert_eq!(result["total_lines"], 3);
        assert_eq!(result["text"], "    2  b\n    3  c\n");
        assert_eq!(result["truncated"], false);
        let long: String = (0..3000).map(|n| format!("{n}\n")).collect();
        let result = read_lines(&long, None, None);
        assert_eq!(result["end_line"], 2000);
        assert_eq!(result["truncated"], true);
    }

    #[test]
    fn line_edits_replace_insert_and_reject_bad_ranges() {
        let text = "a\nb\nc\n";
        assert_eq!(apply_line_edit(text, 2, 2, "B").unwrap(), "a\nB\nc\n");
        assert_eq!(
            apply_line_edit(text, 2, 3, "x\ny\nz").unwrap(),
            "a\nx\ny\nz\n"
        );
        // Insert before line 2 (end_line = start_line - 1).
        assert_eq!(
            apply_line_edit(text, 2, 1, "new").unwrap(),
            "a\nnew\nb\nc\n"
        );
        // Append after the last line.
        assert_eq!(apply_line_edit(text, 4, 3, "d").unwrap(), "a\nb\nc\nd\n");
        // Delete.
        assert_eq!(apply_line_edit(text, 1, 1, "").unwrap(), "\nb\nc\n");
        assert!(apply_line_edit(text, 9, 9, "x").is_err());
        assert!(apply_line_edit(text, 2, 9, "x").is_err());
    }

    #[test]
    fn positions_are_one_based_and_count_characters() {
        let text = "fn é() {}\nlet x = 1;\n";
        assert_eq!(line_column(text, 0), (1, 1));
        assert_eq!(line_column(text, text.find('x').unwrap()), (2, 5));
        let selection = selection_json(text, 11..17);
        assert_eq!(selection["start"]["line"], 2);
        assert_eq!(selection["text"], "let x ");
        assert_eq!(selection["lines"]["first"], 2);
        assert_eq!(selection["lines"]["last"], 2);
    }

    #[test]
    fn paths_match_across_separators_and_case_on_windows() {
        assert_eq!(
            key(Path::new(r"\\?\C:\Proj\src\lib.rs")),
            key(Path::new("C:/Proj/src/lib.rs"))
        );
        if cfg!(windows) {
            assert_eq!(key(Path::new("C:/A/B.rs")), key(Path::new("c:/a/b.rs")));
        }
    }

    #[test]
    fn tools_fail_clearly_without_an_editor() {
        let _guard = lock_tests();
        // A closed file is read from disk now, so a missing path fails with the
        // disk error rather than "not open".
        let error = execute_ai_tool(
            Path::new("/nowhere/never_opened.rs"),
            "code_editor_read",
            json!({ "path": "/nowhere/never_opened.rs" }),
        )
        .unwrap_err();
        assert!(
            error.to_string().contains("could not be read from disk"),
            "{error}"
        );
        assert!(ai_tools()
            .iter()
            .any(|tool| tool.name == "code_editor_propose_edit"));
        assert!(capabilities_for_file(Path::new("x.rs")).len() >= 7);
        assert!(capabilities_for_file(Path::new("x.png")).is_empty());
    }

    #[test]
    fn every_file_the_editor_opens_gets_the_tools() {
        let _guard = lock_tests();
        let all = registry().names().len();
        for file_type in crate::file_types::file_types() {
            let path = PathBuf::from(format!("x.{}", file_type.extension));
            assert_eq!(capabilities_for_file(&path).len(), all, "{path:?}");
        }
        // A language a plugin registers (`moves_tests`).
        assert_eq!(capabilities_for_file(Path::new("x.mvt")).len(), all);
        assert!(capabilities_for_file(Path::new("Makefile")).is_empty());

        // A type nothing registers counts while it is open.
        let json = Path::new("/nowhere/open.json");
        assert!(capabilities_for_file(json).is_empty());
        let (sender, _receiver) = futures::channel::mpsc::unbounded();
        register(json, sender);
        assert_eq!(capabilities_for_file(json).len(), all);
        unregister(json);
        assert!(capabilities_for_file(json).is_empty());
    }

    #[test]
    fn a_bound_path_is_a_file_of_the_project_or_nothing() {
        let _guard = lock_tests();
        let root = std::env::temp_dir().join("pulsar_ai_tools_no_such.project");
        let bound = |path: &Path| bound_file(path, Some(&root));
        assert_eq!(bound(Path::new("src/a.rs")), Some(root.join("src/a.rs")));
        assert_eq!(bound(&root), None);
        assert_eq!(bound(Path::new("")), None);
        assert_eq!(bound(&root.join(".pulsar").join("mcp-call")), None);
        if cfg!(windows) {
            assert_eq!(
                bound(Path::new(r"\\?\C:\Game\a.rs")),
                Some(PathBuf::from(r"C:\Game\a.rs"))
            );
        }
    }

    #[test]
    fn with_nothing_bound_or_open_the_tools_say_so() {
        let _guard = lock_tests();
        let unbound = std::env::temp_dir().join(".pulsar").join("mcp-call");
        let error = execute_ai_tool(&unbound, "code_editor_read", json!({})).unwrap_err();
        assert!(error.to_string().contains("No file is open"), "{error}");
    }

    #[test]
    fn closed_files_are_read_from_disk() {
        let _guard = lock_tests();
        let dir = std::env::temp_dir().join(format!("pulsar_ai_tools_{}_disk", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.rs");
        std::fs::write(&path, "fn a() {}\nfn b() {}\n").unwrap();
        let result = execute_ai_tool(
            &path,
            "code_editor_read",
            json!({ "path": path.display().to_string(), "start_line": 2 }),
        )
        .unwrap();
        assert_eq!(result["source"], "disk");
        assert_eq!(result["text"], "    2  fn b() {}\n");
    }

    #[test]
    fn diagnostics_for_a_closed_file_explain_themselves() {
        let dir = std::env::temp_dir().join(format!("pulsar_ai_tools_{}_diag", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sample.rs");
        std::fs::write(&path, "fn a() {}\n").unwrap();
        let result = execute_ai_tool(
            &path,
            "code_editor_get_diagnostics",
            json!({ "path": path.display().to_string() }),
        )
        .unwrap();
        assert_eq!(result["count"], 0);
        assert!(result["note"].as_str().unwrap().contains("not open"));
    }
}
