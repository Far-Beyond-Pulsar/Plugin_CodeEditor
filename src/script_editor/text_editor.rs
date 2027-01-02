//! Pulsar host for Mockaco.
//!
//! Mockaco owns everything about the editing surface: text layout, syntax
//! highlighting, folding, caret/selection, scrolling, scrollbars, minimap and
//! input. This module only does what is specific to Pulsar: the set of open
//! documents, file I/O, bridging the UI theme into Mockaco's theme, and
//! forwarding document events to the rest of the plugin.
//!
//! It is headless: it renders nothing. Each open document is shown by a
//! [`super::FilePanel`] living in the editor's dock, which is what gives the
//! editor real tabs, splits and drag-and-drop.

mod buffer_tools;
mod disk;
#[cfg(test)]
mod disk_tests;
mod file_style;
mod lsp;
pub(super) mod moves;
#[cfg(test)]
mod moves_tests;
mod quick_fixes;
mod save_tool;
mod shared;
#[cfg(test)]
mod shared_tests;
#[cfg(test)]
mod style_tests;

use super::ai::tools::{self as ai_tools, BufferRequest};
use editor_task_queue::{TaskDescription, TaskDuration};
use engine_fs::virtual_fs as vfs;
use engine_fs::watchers::{FileWatch, WatchFile};
use file_style::{FileStyle, Preferences};
use gpui::*;
use mockaco_diff::DiffRowKind;
use mockaco_gpui::intel::PositionEdit;
use mockaco_gpui::native::{EditorEvent, WgpuiEditorView};
use mockaco_gpui::{
    DiffSplitSurface, EditorSurface, Language, PairRules, SurfaceColor, SurfaceGeometry,
    SurfaceTheme,
};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use ui::notification::Notification;
use ui::{ActiveTheme as _, ContextModal as _};
use ui_common::appearance::{CodeFont, CodeRuler};
use ui_common::in_task::InTask as _;

actions!(
    mockaco_editor,
    [
        EditorUndo,
        EditorRedo,
        EditorCut,
        EditorCopy,
        EditorPaste,
        EditorSelectAll,
        EditorUnfoldAll,
        /// Comments or uncomments the selected lines.
        EditorToggleLineComment,
        EditorMoveLineUp,
        EditorMoveLineDown,
        EditorCopyLineUp,
        EditorCopyLineDown,
        EditorDeleteLine,
        EditorToggleWordWrap,
        EditorSave,
        EditorCopyPath,
        EditorFind,
        EditorReplace,
        EditorFindNext,
        EditorFindPrevious,
        EditorFormatDocument,
        /// Formats the selected lines (the whole document without a
        /// selection).
        EditorFormatSelection,
        EditorAddCursorAbove,
        EditorAddCursorBelow,
        /// Ctrl+D: selects the word under the caret, then adds the next
        /// occurrence of the selection.
        EditorAddNextOccurrence,
        EditorGoToLine,
        EditorGoToDefinition,
        EditorGoToReferences,
        EditorGoToSymbol,
        /// Searches the symbols of the whole workspace by name.
        EditorGoToWorkspaceSymbol,
        /// Renames the symbol under the caret (the rename bar asks for the name).
        EditorRenameSymbol,
        EditorGenerateStressFile,
        /// Closes the find, go-to-line or location bar.
        EditorCloseBar,
        /// The find bar's Match Case, Match Whole Word and Use Regular
        /// Expression switches.
        EditorToggleFindCase,
        EditorToggleFindWholeWord,
        EditorToggleFindRegex,
        /// Lists the language server's fixes at the caret (Ctrl+.).
        EditorQuickFix,
        /// The AI commands: Ctrl+I opens the inline prompt (Edit); these open
        /// it already set to one kind of request.
        EditorAiEdit,
        EditorAiFix,
        EditorAiAsk,
        EditorAiExplain,
        EditorAiDocument,
        EditorAiTests,
    ]
);

pub use lsp::{LocationItem, LocationList};
pub use quick_fixes::QuickFix;

/// Runs one of the open file's language server commands (its spec's
/// `ServerCommandSpec`: Rust's "Expand Macro Recursively"), by id.
#[derive(Clone, PartialEq, Eq, serde::Deserialize, gpui::Action)]
#[action(namespace = mockaco_editor, no_json)]
pub struct EditorServerCommand {
    pub id: String,
}

#[derive(Clone)]
pub enum TextEditorEvent {
    OpenFolderRequested(PathBuf),
    RunScriptRequested(PathBuf, String),
    DebugScriptRequested(PathBuf),
    FileOpened {
        path: PathBuf,
        content: String,
    },
    FileSaved {
        path: PathBuf,
        content: String,
    },
    FileClosed {
        path: PathBuf,
    },
    /// Go to definition landed in another file: zero-based line and UTF-16
    /// column. The panel that owns this editor opens it.
    NavigateToLocation {
        path: PathBuf,
        line: u32,
        character: u32,
    },
}

pub struct OpenFile {
    pub path: PathBuf,
    pub view: Entity<WgpuiEditorView>,
    pub is_modified: bool,
    /// Document version announced to the language server; bumped per edit.
    pub version: i32,
    /// The language server has this document open.
    lsp_open: bool,
    /// The server that claims this file (routed by language and root), once
    /// it has been found; `None` when no server handles the file.
    server: Option<Entity<pulsar_lsp::LanguageServer>>,
    /// The file's part in a shared editing session.
    shared: Option<shared::SharedFile>,
    /// The content was read from disk.
    loaded: bool,
    /// The read under way. The document is not shown, saved, shared or told
    /// to a language server until it ends.
    loading: Option<Task<()>>,
    /// What was last read from or written to the file. Saving over anything
    /// else asks first.
    disk: Option<String>,
    /// The file is there but could not be read: saving would replace it.
    unreadable: bool,
    /// Disk content being brought into the view, which leaves it unmodified.
    reloading: Option<String>,
    /// How the file stands to `disk`, as far as the watch has told.
    on_disk: disk::OnDisk,
    /// Reports changes of the file; `None` where there is nothing to watch with.
    watch: Option<FileWatch>,
    /// The subscribing of `watch`, under way.
    watching: Option<Task<()>>,
    /// The read after a change, under way.
    rereading: Option<Task<()>>,
    /// What a tool's save is writing, until it has ended.
    saving: Option<String>,
    _subscription: Subscription,
    _view_observer: Subscription,
}

/// Reads the file at `path`. `Err` is the message and whether the file
/// exists.
fn read_file(path: &std::path::Path) -> Result<String, (String, bool)> {
    vfs::read_to_string(path).map_err(|error| {
        let there = vfs::exists(path).unwrap_or(true);
        (error.to_string(), there)
    })
}

/// What a tab shows for a read, and whether the file is there but unreadable.
/// A missing file opens empty, to be created by saving.
fn shown_content(path: &std::path::Path, read: Result<String, (String, bool)>) -> (String, bool) {
    match read {
        Ok(content) => (content, false),
        Err((error, there)) => {
            tracing::warn!("Could not read {:?}: {}", path, error);
            if there {
                let message = rust_i18n::t!("CodeEditor.UnreadableFile", error = error);
                (message.to_string(), true)
            } else {
                (String::new(), false)
            }
        }
    }
}

/// Why a document was not written.
enum SaveError {
    /// The file no longer holds what was read or written here. Carries what
    /// it holds now.
    Changed(String),
    Failed(String),
}

/// Writes `content` to `path` if it still holds `known`, what was read or
/// written here, or already holds `content`. A file that is not there is
/// written, unless `keep_removed` says that one the tab had read is not to come
/// back.
fn write_checked(
    path: &std::path::Path,
    content: &str,
    known: Option<&str>,
    keep_removed: bool,
) -> Result<(), SaveError> {
    match vfs::read_to_string(path) {
        Ok(found) if found != content && known != Some(found.as_str()) => {
            return Err(SaveError::Changed(found));
        }
        Ok(_) => {}
        Err(_) if !vfs::exists(path).unwrap_or(true) => {
            if keep_removed && known.is_some() {
                return Err(SaveError::Changed(String::new()));
            }
        }
        Err(error) => return Err(SaveError::Failed(error.to_string())),
    }
    vfs::save_file(path, content.as_bytes()).map_err(|error| SaveError::Failed(error.to_string()))
}

/// How long a save waits for the language server to format the file.
const FORMAT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Names the notification of a failed save, one for each file.
struct SaveFailed;

pub struct TextEditor {
    focus_handle: FocusHandle,
    /// The window the editor was made in, which shows why a save failed.
    window: AnyWindowHandle,
    /// The settings about indentation, saving and the ruler. A project's
    /// `.editorconfig` wins over them.
    preferences: Preferences,
    /// Whether an explicit save formats the file first
    /// (`code_editor.format_on_save`).
    format_on_save: bool,
    /// Whether source views show the minimap (`code_editor.minimap`).
    show_minimap: bool,
    /// Whether source views wrap long lines (`code_editor.word_wrap`, then
    /// Alt+Z).
    word_wrap: bool,
    /// Whether typing a bracket or quote closes it
    /// (`code_editor.auto_close_brackets`).
    auto_close: bool,
    open_files: Vec<OpenFile>,
    current_file_index: Option<usize>,
    applied_theme: Option<SurfaceTheme>,
    generating: bool,
    /// The engine's language servers, when this editor has them.
    lsp: Option<lsp::LspClient>,
    /// What Go to References or Go to Symbol found, shown by the panel of
    /// the file it was asked from.
    locations: Option<LocationList>,
    /// Counts location requests, so only the latest one's answer is shown
    /// (workspace symbols ask again on every keystroke).
    locations_request: u64,
    /// Where the chat panel's tools reach this editor's documents.
    ai_requests: futures::channel::mpsc::UnboundedSender<BufferRequest>,
    /// This editor's slot in the chat tools' global open handler; a newer
    /// editor takes it over, and only its own release clears it.
    ai_open_handler_id: u64,
    /// Whether the documents take part in shared sessions (diff views show
    /// history and do not).
    shares: bool,
    /// The session subscribed to, by its id.
    signal: Option<(u64, Subscription)>,
    /// The file whose panel has the keyboard.
    focused: Option<PathBuf>,
    /// What renamed and deleted files still have to do (see [`moves`]).
    moves: moves::Moves,
    /// The project root, when it is not the engine's (tests).
    root_override: Option<String>,
    _disk_events: Option<Task<()>>,
    /// The host's file watching, when it gave it.
    watch: Option<WatchFile>,
    /// Where a watch tells which file changed.
    file_changes: futures::channel::mpsc::UnboundedSender<EntityId>,
}

impl TextEditor {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_with_settings(
            window,
            cx,
            plugin_editor_api::EditorSettingsSnapshot::default(),
        )
    }

    pub fn new_with_settings(
        _window: &mut Window,
        cx: &mut Context<Self>,
        settings: plugin_editor_api::EditorSettingsSnapshot,
    ) -> Self {
        Self::new_inner(_window, cx, settings, true)
    }

    /// A diff view: shows historical text under real file names and is normally
    /// invisible. It must never take part in the chat tools' open routing — a
    /// proposal opened here would land where the user cannot see or act on it —
    /// so it does not claim the global open-handler slot.
    pub fn new_diff_view(
        _window: &mut Window,
        cx: &mut Context<Self>,
        settings: plugin_editor_api::EditorSettingsSnapshot,
    ) -> Self {
        Self::new_inner(_window, cx, settings, false)
    }

    fn new_inner(
        _window: &mut Window,
        cx: &mut Context<Self>,
        settings: plugin_editor_api::EditorSettingsSnapshot,
        claim_open_slot: bool,
    ) -> Self {
        let (ai_requests, receiver) = futures::channel::mpsc::unbounded();
        let (file_changes, changes) = futures::channel::mpsc::unbounded();
        let background = ui_common::code_background::entity(cx);
        cx.observe(&background, |this: &mut Self, _, cx| {
            this.apply_theme(cx);
            cx.notify();
        })
        .detach();
        cx.observe_global::<CodeFont>(|this, cx| {
            let font = cx.global::<CodeFont>().clone();
            for file in &this.open_files {
                file.view.update(cx, |view, cx| {
                    view.set_font(font.family.clone(), font.size, font.line_height);
                    cx.notify();
                });
            }
        })
        .detach();
        cx.observe_global::<CodeRuler>(|this, cx| {
            this.preferences.ruler = cx.global::<CodeRuler>().0;
            for file in &this.open_files {
                this.apply_style(&file.path, &file.view, cx);
            }
        })
        .detach();
        let mut preferences = Preferences::from_settings(&settings);
        // The setting as it is now, which may have changed since the host took
        // its snapshot.
        if let Some(ruler) = cx.try_global::<CodeRuler>() {
            preferences.ruler = ruler.0;
        }
        let mut editor = Self {
            focus_handle: cx.focus_handle(),
            window: _window.window_handle(),
            preferences,
            format_on_save: settings.boolean("format_on_save", false),
            show_minimap: settings.boolean("minimap", true),
            // Diff views keep one row per line, so the two sides stay level.
            word_wrap: claim_open_slot && settings.boolean("word_wrap", false),
            auto_close: settings.boolean("auto_close_brackets", true),
            open_files: Vec::new(),
            current_file_index: None,
            applied_theme: None,
            generating: false,
            lsp: None,
            locations: None,
            locations_request: 0,
            ai_requests,
            ai_open_handler_id: 0,
            shares: claim_open_slot,
            signal: None,
            focused: None,
            moves: Default::default(),
            root_override: None,
            _disk_events: None,
            watch: settings.services().watch_file,
            file_changes,
        };
        // The id also names this editor to the chat tools.
        if claim_open_slot {
            editor.ai_open_handler_id = ai_tools::next_open_handler_id();
        }
        editor.serve_ai_requests(receiver, cx);
        editor.follow_disk(changes, cx);
        if claim_open_slot {
            editor.watch_session(cx);
        }
        if claim_open_slot {
            // This editor answers the chat tools' "open this file" requests until
            // it is released; a newer working editor takes the slot over when one
            // appears. Diff views never claim it (see [`Self::new_diff_view`]).
            ai_tools::register_open_handler(editor.ai_open_handler_id, editor.ai_requests.clone());
            ai_tools::register_editor(editor.ai_open_handler_id, editor.ai_requests.clone());
        }
        // Workspace edits reach this editor's buffers.
        lsp::register_editor(cx.entity().downgrade(), cx);
        // The language servers arrive through the plugin API's context.
        if let Some(servers) = settings.services().language_servers.clone() {
            editor.set_language_servers(servers, cx);
        }
        editor
    }

    fn create_view(
        &mut self,
        path: &std::path::Path,
        content: String,
        cx: &mut Context<Self>,
    ) -> Entity<WgpuiEditorView> {
        let show_minimap = self.show_minimap;
        let (word_wrap, auto_close) = (self.word_wrap, self.auto_close);
        let font = cx.try_global::<CodeFont>().cloned().unwrap_or_default();
        let theme = surface_theme(cx.theme(), ui_common::code_background::has_image(cx));
        let language = ui_common::code_language::language_for(path);
        let mut surface = EditorSurface::with_language(
            content,
            mockaco_renderer::DisplayConfig::unwrapped(),
            SurfaceGeometry::default(),
            language,
        );
        surface.set_indent_fallback(self.preferences.indent_with);
        surface.set_pair_rules(pair_rules(path));
        surface.set_auto_close(auto_close);
        let view = cx.new(|cx| {
            let mut view = WgpuiEditorView::new(surface, cx);
            view.set_font(font.family, font.size, font.line_height);
            view.set_show_minimap(show_minimap, cx);
            view.set_word_wrap(word_wrap, cx);
            view
        });
        view.update(cx, |view, cx| view.set_theme(theme, cx));
        self.apply_style(path, &view, cx);
        view
    }

    /// Gives `view`, which shows `path`, the indentation, line ending and
    /// ruler it should have.
    fn apply_style(&self, path: &std::path::Path, view: &Entity<WgpuiEditorView>, cx: &mut App) {
        let style = FileStyle::of(path, &self.preferences);
        self.show_style(&style, view, cx);
    }

    fn show_style(&self, style: &FileStyle, view: &Entity<WgpuiEditorView>, cx: &mut App) {
        let ruler = style.max_line_length.unwrap_or(self.preferences.ruler);
        view.update(cx, |view, cx| {
            view.surface.set_tab_width(style.tab_width);
            view.surface.set_indent_override(style.indent);
            view.surface.set_line_ending_override(style.line_ending);
            view.set_ruler(ruler, cx);
            cx.notify();
        });
    }

    fn push_file(
        &mut self,
        path: PathBuf,
        view: Entity<WgpuiEditorView>,
        loaded: bool,
        cx: &mut Context<Self>,
    ) {
        // By view, not by path: a rename changes the path of an open file.
        let subscription = cx.subscribe(
            &view,
            |this: &mut Self, view: Entity<WgpuiEditorView>, event: &EditorEvent, cx| {
                this.on_editor_event(&view, event, cx);
            },
        );
        let view_observer = cx.observe(&view, |this: &mut Self, view, cx| {
            this.on_view_notified(view.entity_id(), cx);
        });
        ai_tools::register(&path, self.ai_requests.clone());
        self.open_files.push(OpenFile {
            path,
            view,
            is_modified: false,
            version: 1,
            lsp_open: false,
            server: None,
            shared: None,
            loaded,
            loading: None,
            unreadable: false,
            reloading: None,
            disk: None,
            on_disk: Default::default(),
            watch: None,
            watching: None,
            rereading: None,
            saving: None,
            _subscription: subscription,
            _view_observer: view_observer,
        });
        self.current_file_index = Some(self.open_files.len() - 1);
        self.sync_session(cx);
    }

    fn on_editor_event(
        &mut self,
        view: &Entity<WgpuiEditorView>,
        event: &EditorEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.index_of_view(view.entity_id()) else {
            return;
        };
        match event {
            EditorEvent::Changed => {
                let file = &mut self.open_files[index];
                let was_modified = file.is_modified;
                // A shared or reloaded buffer can come to match the disk.
                let reloaded = file.reloading.take();
                let saved = file
                    .shared
                    .as_ref()
                    .filter(|state| state.shares_text())
                    .and_then(|state| state.saved.as_ref())
                    .or(reloaded.as_ref());
                file.is_modified = saved.is_none_or(|saved| view.read(cx).text() != *saved);
                file.version = file.version.saturating_add(1);
                let is_modified = file.is_modified;
                // The server is told what changed, not the whole file: the
                // editor logged the edits and this drains them.
                self.lsp_sync(index, cx);
                self.lsp_check(index, cx);
                // Only the tab's dirty marker depends on this.
                if was_modified != is_modified {
                    cx.notify();
                }
                self.sync_shared(index, cx);
                self.publish_selection(index, cx);
            }
            EditorEvent::SelectionChanged => {
                self.publish_selection(index, cx);
                self.on_lsp_event(index, event, cx);
            }
            EditorEvent::SaveRequested => {
                self.save_formatted(index, cx);
            }
            lsp_event => self.on_lsp_event(index, lsp_event, cx),
        }
    }

    pub fn open_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(index) = self.open_files.iter().position(|file| file.path == path) {
            self.current_file_index = Some(index);
            self.focus_current(window, cx);
            cx.notify();
            return;
        }

        let content = self.load_into_new_tab(path.clone(), cx);
        self.focus_current(window, cx);
        cx.emit(TextEditorEvent::FileOpened { path, content });
        cx.notify();
    }

    /// [`Self::open_file`] for a tab being built or restored: the file is read
    /// in an editor task, and the tab says it is loading until then.
    pub fn open_file_deferred(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.open_files.iter().any(|file| file.path == path) {
            self.open_file(path, window, cx);
            return;
        }
        let view = self.create_view(&path, String::new(), cx);
        self.push_file(path, view, false, cx);
        self.start_loading(self.open_files.len() - 1, cx);
        self.watch_disk(self.open_files.len() - 1, cx);
        self.focus_current(window, cx);
        cx.notify();
    }

    /// Read file `index` in an editor task. A read already under way is
    /// dropped: a renamed file is read again under its new name.
    fn start_loading(&mut self, index: usize, cx: &mut Context<Self>) {
        let file = &mut self.open_files[index];
        let read_path = file.path.clone();
        let view = file.view.entity_id();
        file.loading = Some(cx.try_in_task(
            TaskDescription::new("Read file", "code editor", TaskDuration::Short),
            move |ctx| {
                ctx.set_phase("Reading");
                read_file(&read_path)
            },
            move |this: &mut Self, read, cx| {
                // A file that was not read is not one to write over.
                let read = read.unwrap_or_else(|failed| Err((failed.to_string(), true)));
                this.finish_load(view, read, cx)
            },
        ));
    }

    /// Whether the file at `path` is still being read.
    pub fn is_loading(&self, path: &std::path::Path) -> bool {
        self.open_files
            .iter()
            .any(|file| file.path == path && file.loading.is_some())
    }

    /// Put what was read into the document shown by `view`. `Err` is the
    /// message and whether the file exists.
    fn finish_load(
        &mut self,
        view: EntityId,
        read: Result<String, (String, bool)>,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.index_of_view(view) else {
            return;
        };
        let file = &mut self.open_files[index];
        // Already finished, by a caller that could not wait.
        let Some(task) = file.loading.take() else {
            return;
        };
        let path = file.path.clone();
        task.detach();
        file.loaded = read.is_ok();
        let (content, unreadable) = shown_content(&path, read);
        file.unreadable = unreadable;
        file.disk = file.loaded.then(|| content.clone());
        file.on_disk = disk::OnDisk::of_load(file.loaded, unreadable);
        file.rereading = None;
        // Replaced, not edited: there is nothing to undo back to.
        file.view
            .update(cx, |view, cx| view.replace_text(content.clone(), cx));
        // Whatever reached the hidden view while it was loading is gone.
        file.is_modified = false;
        // Join a shared session again, now with the text.
        shared::leave(file, cx);
        self.sync_session(cx);
        self.lsp_open_pending(cx);
        self.lsp_check(index, cx);
        cx.emit(TextEditorEvent::FileOpened { path, content });
        cx.notify();
    }

    /// Opens `path` in a new tab without taking focus. The chat tools' open
    /// handler uses this: it runs on a task with no Window, and an edit
    /// proposal should not steal the keyboard — its review is revealed by
    /// scrolling instead.
    pub fn open_new_tab(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let content = self.load_into_new_tab(path.clone(), cx);
        cx.emit(TextEditorEvent::FileOpened { path, content });
        cx.notify();
    }

    /// Reads `path` and pushes it as a new tab; returns its content. The
    /// caller decides what happens around the open (focus, events).
    fn load_into_new_tab(&mut self, path: PathBuf, cx: &mut Context<Self>) -> String {
        let read = read_file(&path);
        let loaded = read.is_ok();
        let (content, unreadable) = shown_content(&path, read);
        let view = self.create_view(&path, content.clone(), cx);
        self.push_file(path.clone(), view, loaded, cx);
        if let Some(file) = self.open_files.last_mut() {
            file.unreadable = unreadable;
            file.disk = loaded.then(|| content.clone());
            file.on_disk = disk::OnDisk::of_load(loaded, unreadable);
        }
        self.watch_disk(self.open_files.len() - 1, cx);
        self.lsp_open_pending(cx);
        self.lsp_check(self.open_files.len() - 1, cx);
        content
    }

    pub fn load_content_with_diff_highlight(
        &mut self,
        path: PathBuf,
        content: String,
        other_content: Option<(String, bool)>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (diff_lines, diff_removed) = match other_content {
            Some((other, current_is_original)) => {
                let (original, modified) = if current_is_original {
                    (content.clone(), other)
                } else {
                    (other, content.clone())
                };
                let original = mockaco_core::Document::new(original);
                let mut diff = DiffSplitSurface::new(&original.snapshot(), modified);
                let diff_row_count = diff.diff().rows().len().max(1);
                diff.set_viewport(diff_row_count);
                let lines: HashSet<usize> = diff
                    .diff()
                    .rows()
                    .iter()
                    .filter(|row| row.kind != DiffRowKind::Equal)
                    .filter_map(|row| {
                        if current_is_original {
                            row.original.as_ref().map(|line| line.line)
                        } else {
                            row.modified.as_ref().map(|line| line.line)
                        }
                    })
                    .collect();
                (lines, current_is_original)
            }
            None => (HashSet::new(), false),
        };

        let tint = {
            let theme = cx.theme();
            let base = if diff_removed {
                theme.danger
            } else {
                theme.success
            };
            with_alpha(surface_color_from_hsla(base), 115)
        };
        let backgrounds: HashMap<usize, SurfaceColor> =
            diff_lines.into_iter().map(|line| (line, tint)).collect();

        if let Some(index) = self.open_files.iter().position(|file| file.path == path) {
            let file = &mut self.open_files[index];
            file.is_modified = false;
            file.view.update(cx, |view, cx| {
                view.replace_text(content, cx);
                view.set_line_backgrounds(backgrounds, cx);
            });
            self.current_file_index = Some(index);
            self.lsp_sync(index, cx);
        } else {
            let view = self.create_view(&path, content, cx);
            view.update(cx, |view, cx| view.set_line_backgrounds(backgrounds, cx));
            self.push_file(path, view, true, cx);
        }
        cx.notify();
    }

    /// Writes file `index`. A file changed on disk since it was read is not
    /// written: the person is asked what to do.
    fn save_file_at(&mut self, index: usize, cx: &mut Context<Self>) -> bool {
        self.try_save(index, cx).is_ok()
    }

    /// [`Self::save_file_at`], with why it did not write. What the person
    /// needs to know or answer is shown.
    fn try_save(&mut self, index: usize, cx: &mut Context<Self>) -> Result<(), String> {
        self.try_save_with(index, Vec::new(), cx)
    }

    /// [`Self::try_save`], applying a formatter's edits on the way.
    fn try_save_with(
        &mut self,
        index: usize,
        formatted: Vec<PositionEdit>,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let Some(file) = self.open_files.get(index) else {
            return Err(rust_i18n::t!("CodeEditor.NoteNotOpen").to_string());
        };
        if file.loading.is_some() {
            return Err(rust_i18n::t!("CodeEditor.LoadingEllipsis").to_string());
        }
        let path = file.path.clone();
        match self.write_to_disk(index, formatted, cx) {
            Ok(()) => Ok(()),
            Err(SaveError::Failed(reason)) => {
                tracing::error!("Could not save {:?}: {}", path, reason);
                self.report_save_failure(&path, &reason, cx);
                Err(reason)
            }
            Err(SaveError::Changed(found)) => {
                let view = self.open_files[index].view.entity_id();
                self.ask_about_changed(view, found, cx);
                Err(rust_i18n::t!("CodeEditor.ChangedOnDisk").to_string())
            }
        }
    }

    fn write_to_disk(
        &mut self,
        index: usize,
        formatted: Vec<PositionEdit>,
        cx: &mut Context<Self>,
    ) -> Result<(), SaveError> {
        let file = &self.open_files[index];
        if file.unreadable {
            let reason = rust_i18n::t!("CodeEditor.NotSavedUnreadable").to_string();
            return Err(SaveError::Failed(reason));
        }
        // A tool's save is queued or running: writing now could be overtaken by
        // it, and waiting for it could freeze the editor behind a large copy.
        if file.saving.is_some() {
            let reason = rust_i18n::t!("CodeEditor.NotSavedBusy").to_string();
            return Err(SaveError::Failed(reason));
        }
        let path = file.path.clone();
        let view = file.view.clone();
        let content = view.read(cx).text();
        match vfs::read_to_string(&path) {
            Ok(found) if found != content && file.disk.as_ref() != Some(&found) => {
                return Err(SaveError::Changed(found));
            }
            Ok(_) => {}
            // A file that is not there is written.
            Err(_) if !vfs::exists(&path).unwrap_or(true) => {}
            Err(error) => return Err(SaveError::Failed(error.to_string())),
        }
        // Read again: `.editorconfig` may have changed since the file opened.
        let style = FileStyle::of(&path, &self.preferences);
        self.show_style(&style, &view, cx);
        let changed = view.update(cx, |view, cx| {
            view.apply_save_edits(formatted, |text| style.tidy(text), cx)
        });
        let content = match changed {
            true => {
                // The server hears of the edits before it hears of the save.
                self.open_files[index].version += 1;
                self.lsp_sync(index, cx);
                view.read(cx).text()
            }
            false => content,
        };
        vfs::save_file(&path, content.as_bytes())
            .map_err(|error| SaveError::Failed(error.to_string()))?;
        if changed {
            // The edits' change event comes later, and must find them saved.
            self.open_files[index].reloading = Some(content.clone());
        }
        self.wrote(index, content, cx);
        Ok(())
    }

    /// File `index` was written with `content`.
    fn wrote(&mut self, index: usize, content: String, cx: &mut Context<Self>) {
        let file = &mut self.open_files[index];
        let path = file.path.clone();
        file.agrees(content.clone());
        // Also a file that was not there when the tab opened.
        file.loaded = true;
        // Typing may have gone on while a tool's save was under way.
        file.is_modified = file.view.read(cx).text() != content;
        self.lsp_saved(index, &content, cx);
        cx.emit(TextEditorEvent::FileSaved { path, content });
        cx.notify();
    }

    /// The file of `view` holds `found`, which someone else wrote: ask
    /// whether to overwrite it, take it, or leave both as they are.
    fn ask_about_changed(&self, view: EntityId, found: String, cx: &mut Context<Self>) {
        let Some(index) = self.index_of_view(view) else {
            return;
        };
        let path = &self.open_files[index].path;
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned();
        let editor = cx.weak_entity();
        self.in_a_window(cx, move |window, cx| {
            super::changed_prompt::ask(
                name.clone(),
                editor.clone(),
                view,
                found.clone(),
                window,
                cx,
            )
        });
    }

    /// Write over `found`, which the person agreed to lose.
    pub(super) fn overwrite(&mut self, view: EntityId, found: String, cx: &mut Context<Self>) {
        if let Some(index) = self.index_of_view(view) {
            self.open_files[index].disk = Some(found);
            self.save_file_at(index, cx);
        }
    }

    /// Replace the document of `view` with what is on disk now.
    pub(super) fn reload_from_disk(&mut self, view: EntityId, cx: &mut Context<Self>) {
        let Some(index) = self.index_of_view(view) else {
            return;
        };
        let file = &mut self.open_files[index];
        let path = file.path.clone();
        match vfs::read_to_string(&path) {
            Ok(disk) => {
                let current = file.view.read(cx).text();
                file.agrees(disk.clone());
                if current == disk {
                    file.is_modified = false;
                } else {
                    file.reloading = Some(disk.clone());
                    shared::set_text(&file.view, &current, &disk, cx);
                }
                cx.notify();
            }
            Err(error) => self.report_save_failure(&path, &error.to_string(), cx),
        }
    }

    /// Run `show` in the editor's window, or the one in use when that has
    /// closed. Deferred: a save often runs inside an update of that window.
    fn in_a_window(&self, cx: &mut Context<Self>, show: impl Fn(&mut Window, &mut App) + 'static) {
        let own = self.window;
        cx.defer(move |cx| {
            for window in std::iter::once(own).chain(cx.active_window()) {
                let shown = window.update(cx, |_, window, cx| {
                    if window.root::<ui::Root>().flatten().is_none() {
                        return false;
                    }
                    show(window, cx);
                    true
                });
                if matches!(shown, Ok(true)) {
                    return;
                }
            }
            tracing::warn!("no window can show a question or message about a file");
        });
    }

    /// Tell the person that `path` was not saved, and why. The notification
    /// stays until it is dismissed.
    fn report_save_failure(&self, path: &std::path::Path, reason: &str, cx: &mut Context<Self>) {
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy();
        let message = rust_i18n::t!("CodeEditor.SaveFailed", name = name, error = reason);
        let message = message.to_string();
        tracing::warn!("{message}");
        let key = SharedString::from(path.to_string_lossy().into_owned());
        self.in_a_window(cx, move |window, cx| {
            let note = Notification::error(message.clone())
                .id1::<SaveFailed>(key.clone())
                .autohide(false);
            window.push_notification(note, cx);
        });
    }

    /// The open files with unsaved changes.
    pub(crate) fn unsaved_paths(&self) -> Vec<PathBuf> {
        self.open_files
            .iter()
            .filter(|file| file.is_modified)
            .map(|file| file.path.clone())
            .collect()
    }

    /// Whether lines are wrapped.
    pub fn word_wrap(&self) -> bool {
        self.word_wrap
    }

    /// Turns word wrap on or off for this editor's open files, and those it
    /// opens next.
    pub fn toggle_word_wrap(&mut self, cx: &mut Context<Self>) {
        self.word_wrap = !self.word_wrap;
        let wrap = self.word_wrap;
        for file in &self.open_files {
            file.view
                .update(cx, |view, cx| view.set_word_wrap(wrap, cx));
        }
        cx.notify();
    }

    /// Saves every file with unsaved changes. Every one is tried, and each
    /// that fails is named with why.
    pub(crate) fn save_all(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        self.save_paths(&self.unsaved_paths(), cx)
    }

    pub(crate) fn save_paths(
        &mut self,
        paths: &[PathBuf],
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let mut failed = Vec::new();
        for path in paths {
            let Some(index) = self.open_files.iter().position(|file| &file.path == path) else {
                continue;
            };
            if let Err(why) = self.try_save(index, cx) {
                let name = path.file_name().unwrap_or(path.as_os_str());
                failed.push(format!("{}: {why}", name.to_string_lossy()));
            }
        }
        if failed.is_empty() {
            Ok(())
        } else {
            Err(failed.join("; "))
        }
    }

    /// A save the person asked for: with `format_on_save` the language server
    /// formats the file first. The write then happens when it answers, or
    /// after [`FORMAT_TIMEOUT`] without formatting.
    pub fn save_current_file_formatted(&mut self, cx: &mut Context<Self>) {
        if let Some(index) = self.current_file_index {
            self.save_formatted(index, cx);
        }
    }

    /// [`Self::save_current_file_formatted`] for the document at `path`.
    pub fn save_path_formatted(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        if let Some(index) = self.open_files.iter().position(|file| file.path == path) {
            self.save_formatted(index, cx);
        }
    }

    fn save_formatted(&mut self, index: usize, cx: &mut Context<Self>) {
        if !self.format_on_save || !self.format_then_save(index, cx) {
            self.save_file_at(index, cx);
        }
    }

    pub fn save_current_file(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> bool {
        match self.current_file_index {
            Some(index) => self.save_file_at(index, cx),
            None => false,
        }
    }

    pub fn close_current_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.current_file_index else {
            return;
        };
        if self.open_files[index].is_modified {
            return;
        }
        self.close_at(index, cx);
        self.focus_current(window, cx);
    }

    /// Moves the caret to a 1-based line/column and centers it.
    pub fn go_to_line(
        &mut self,
        line: usize,
        column: usize,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(file) = self.current_file() {
            file.view.update(cx, |view, cx| {
                view.go_to(line.saturating_sub(1), column.saturating_sub(1), cx)
            });
        }
    }

    pub fn current_file_path(&self) -> Option<PathBuf> {
        self.current_file().map(|file| file.path.clone())
    }

    pub fn get_current_scroll_offset(&self, cx: &mut Context<Self>) -> Option<Point<Pixels>> {
        let file = self.current_file()?;
        let (x, y) = file.view.read(cx).scroll_offset();
        Some(point(px(x), px(y)))
    }

    pub fn set_scroll_offset(&mut self, offset: Point<Pixels>, cx: &mut Context<Self>) {
        if let Some(file) = self.current_file() {
            file.view.update(cx, |view, cx| {
                view.set_scroll_offset(offset.x.to_f32(), offset.y.to_f32(), cx)
            });
        }
    }

    /// The editor view of the document at `path`, if it is open.
    pub fn view_for(&self, path: &std::path::Path) -> Option<Entity<WgpuiEditorView>> {
        self.open_files
            .iter()
            .find(|file| file.path == path)
            .map(|file| file.view.clone())
    }

    /// The editor view of the current document, if any.
    pub fn current_view(&self) -> Option<Entity<WgpuiEditorView>> {
        self.current_file().map(|file| file.view.clone())
    }

    pub fn has_open_files(&self) -> bool {
        !self.open_files.is_empty()
    }

    pub fn is_generating(&self) -> bool {
        self.generating
    }

    pub fn is_modified(&self, path: &std::path::Path) -> bool {
        self.open_files
            .iter()
            .any(|file| file.path == path && file.is_modified)
    }

    pub fn current_is_modified(&self) -> bool {
        self.current_file().is_some_and(|file| file.is_modified)
    }

    /// Makes the document at `path` the current one (the dock activated or
    /// focused its tab).
    pub fn activate_path(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        let Some(index) = self.open_files.iter().position(|file| file.path == path) else {
            return;
        };
        if self.current_file_index != Some(index) {
            self.current_file_index = Some(index);
            cx.notify();
        }
    }

    pub fn save_path(&mut self, path: &std::path::Path, cx: &mut Context<Self>) -> bool {
        match self.open_files.iter().position(|file| file.path == path) {
            Some(index) => self.save_file_at(index, cx),
            None => false,
        }
    }

    /// Drops the document at `path` (its dock tab was closed) and tells the
    /// language server. Idempotent.
    pub fn close_path(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        if let Some(index) = self.open_files.iter().position(|file| file.path == path) {
            self.close_at(index, cx);
        }
    }

    /// [`Self::close_path`] for the document shown by `view`, whatever it is
    /// called by now.
    pub(crate) fn close_view(&mut self, view: EntityId, cx: &mut Context<Self>) {
        if let Some(index) = self.index_of_view(view) {
            self.close_at(index, cx);
        }
    }

    fn close_at(&mut self, index: usize, cx: &mut Context<Self>) {
        let file = self.take_file(index, cx);
        self.lsp_close(&file, cx);
    }

    /// Removes file `index`. Its language server still has the document: the
    /// caller closes it there.
    fn take_file(&mut self, index: usize, cx: &mut Context<Self>) -> OpenFile {
        let mut file = self.open_files.remove(index);
        shared::leave(&mut file, cx);
        ai_tools::unregister(&file.path);
        cx.emit(TextEditorEvent::FileClosed {
            path: file.path.clone(),
        });
        self.current_file_index = match self.current_file_index {
            _ if self.open_files.is_empty() => None,
            Some(current) if current > index => Some(current - 1),
            Some(current) => Some(current.min(self.open_files.len() - 1)),
            None => None,
        };
        cx.notify();
        file
    }

    fn index_of_view(&self, view: EntityId) -> Option<usize> {
        self.open_files
            .iter()
            .position(|file| file.view.entity_id() == view)
    }

    /// The path of the document shown by `view`, if it is still open. A
    /// rename changes it.
    pub(crate) fn path_of(&self, view: EntityId) -> Option<PathBuf> {
        self.index_of_view(view)
            .map(|index| self.open_files[index].path.clone())
    }

    fn current_file(&self) -> Option<&OpenFile> {
        self.current_file_index
            .and_then(|index| self.open_files.get(index))
    }

    fn focus_current(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(file) = self.current_file() {
            let handle = file.view.focus_handle(cx);
            window.focus(&handle, cx);
        }
    }

    /// Writes a ~1,000,000-line Rust file to the temp directory on a
    /// background thread and opens it, to stress-test the editor.
    pub fn generate_stress_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.generating {
            return;
        }
        self.generating = true;
        cx.notify();
        let task = cx.background_spawn(async move {
            let path = std::env::temp_dir().join("pulsar_mockaco_1m_lines.rs");

            write_stress_file(&path, 1_000_000).map(|_| path)
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.generating = false;
                match result {
                    Ok(path) => this.open_file(path, window, cx),
                    Err(error) => {
                        tracing::error!("Could not generate stress file: {}", error);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Pushes the active UI theme into every open editor when it changes.
    pub(crate) fn apply_theme(&mut self, cx: &mut Context<Self>) {
        let theme = surface_theme(cx.theme(), ui_common::code_background::has_image(cx));
        if self.applied_theme.as_ref() == Some(&theme) {
            return;
        }
        for file in &self.open_files {
            file.view
                .update(cx, |view, cx| view.set_theme(theme.clone(), cx));
        }
        self.applied_theme = Some(theme);
    }
}

/// Generates varied, realistic Rust (structs, impls, enums, traits, tests,
/// comments, strings, numbers) so highlighting and folding have real work.
fn write_stress_file(path: &std::path::Path, target_lines: usize) -> std::io::Result<()> {
    use std::io::Write;
    let mut out: Vec<u8> = Vec::with_capacity(1 << 20);
    let mut lines = 0usize;
    let mut module = 0usize;
    writeln!(out, "//! Generated stress file: {target_lines} lines.\n")?;
    lines += 2;
    while lines < target_lines {
        let m = module;
        module += 1;
        let chunk = format!(
            r#"/// Module {m} documentation.
pub mod module_{m} {{
    use std::collections::HashMap;

    #[derive(Debug, Clone, PartialEq)]
    pub struct Item{m} {{
        pub id: u64,
        pub name: String,
        pub weight: f32,
        pub tags: Vec<&'static str>,
    }}

    #[derive(Debug, Clone, Copy)]
    pub enum Kind{m} {{
        Small,
        Large {{ factor: u32 }},
        Custom(i64),
    }}

    pub trait Describe{m} {{
        fn describe(&self) -> String;
    }}

    impl Describe{m} for Item{m} {{
        fn describe(&self) -> String {{
            // Build a human readable description.
            format!("item {{}} ({{}}) weighs {{:.2}}", self.id, self.name, self.weight)
        }}
    }}

    impl Item{m} {{
        pub fn new(id: u64, name: &str) -> Self {{
            Self {{
                id,
                name: name.to_string(),
                weight: {m} as f32 * 0.5 + 1.25,
                tags: vec!["generated", "stress"],
            }}
        }}

        pub fn classify(&self) -> Kind{m} {{
            match self.id % 3 {{
                0 => Kind{m}::Small,
                1 => Kind{m}::Large {{ factor: {m} }},
                _ => Kind{m}::Custom(-(self.id as i64)),
            }}
        }}

        /* Sum weights across a lookup table. */
        pub fn total(table: &HashMap<u64, Item{m}>) -> f32 {{
            let mut sum = 0.0;
            for (key, item) in table {{
                if *key % 2 == 0 {{
                    sum += item.weight;
                }} else {{
                    sum -= 0.5;
                }}
            }}
            sum
        }}
    }}

    #[cfg(test)]
    mod tests {{
        use super::*;

        #[test]
        fn builds_item() {{
            let item = Item{m}::new({m}, "sample");
            assert_eq!(item.id, {m});
            assert!(item.describe().contains("sample"));
        }}
    }}
}}

"#
        );
        out.write_all(chunk.as_bytes())?;
        lines += chunk.bytes().filter(|b| *b == b'\n').count();
    }
    vfs::save_file(path, &out).map_err(std::io::Error::other)
}

/// The brackets and quotes of the file at `path`. Quotes are left out where
/// they often stand alone: Rust's lifetimes, and apostrophes in prose.
fn pair_rules(path: &std::path::Path) -> PairRules {
    let brackets = vec![('(', ')'), ('[', ']'), ('{', '}')];
    let extension = path
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let quotes: &[char] = match ui_common::code_language::language_for(path) {
        Language::Plain => &[],
        _ => match extension.as_str() {
            "md" | "markdown" => &[],
            "rs" => &['"'],
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => &['"', '\'', '`'],
            _ => &['"', '\''],
        },
    };
    let mut auto_close = brackets.clone();
    auto_close.extend(quotes.iter().map(|&quote| (quote, quote)));
    PairRules {
        brackets,
        auto_close,
    }
}

fn surface_color_from_hsla(color: Hsla) -> SurfaceColor {
    let rgba: Rgba = color.into();
    SurfaceColor::rgba(
        (rgba.r.clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgba.g.clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgba.b.clamp(0.0, 1.0) * 255.0).round() as u8,
        (rgba.a.clamp(0.0, 1.0) * 255.0).round() as u8,
    )
}

fn with_alpha(color: SurfaceColor, alpha: u8) -> SurfaceColor {
    SurfaceColor { alpha, ..color }
}

/// Mockaco token kinds mapped to the UI theme's syntax names, first match
/// wins. Kinds the theme does not style keep Mockaco's built-in color.
const SYNTAX_MAP: &[(&str, &[&str])] = &[
    ("keyword", &["keyword"]),
    ("keyword.operator", &["keyword", "operator"]),
    ("function", &["function"]),
    ("function.method", &["function"]),
    ("function.macro", &["function", "preproc"]),
    ("type", &["type", "enum"]),
    ("type.builtin", &["type"]),
    ("constructor", &["constructor", "type"]),
    ("string", &["string"]),
    ("character", &["string"]),
    ("escape", &["string.escape", "string"]),
    ("comment", &["comment"]),
    ("comment.documentation", &["comment.doc", "comment"]),
    ("constant", &["constant", "boolean"]),
    ("constant.builtin", &["constant", "boolean"]),
    ("number", &["number"]),
    ("attribute", &["attribute"]),
    ("property", &["property"]),
    ("variable", &["variable"]),
    ("variable.parameter", &["variable"]),
    ("variable.builtin", &["variable.special", "variable"]),
    ("operator", &["operator"]),
    (
        "punctuation.bracket",
        &["punctuation.bracket", "punctuation"],
    ),
    (
        "punctuation.delimiter",
        &["punctuation.delimiter", "punctuation"],
    ),
    (
        "punctuation.list_marker",
        &["punctuation.list_marker", "punctuation"],
    ),
    ("label", &["label"]),
    ("tag", &["tag"]),
    ("title", &["title"]),
    ("link_text", &["link_text"]),
    ("link_uri", &["link_uri"]),
    ("emphasis", &["emphasis"]),
    ("emphasis.strong", &["emphasis.strong"]),
];

fn syntax_theme(theme: &ui::Theme) -> mockaco_language::Theme {
    let mut syntax = SurfaceTheme::default().syntax;
    for (kind, names) in SYNTAX_MAP {
        for name in *names {
            let Some(style) = theme.highlight_theme.style(name) else {
                continue;
            };
            let Some(color) = style.color else {
                continue;
            };
            let color = surface_color_from_hsla(color.solid);
            syntax.set_token_style(
                *kind,
                mockaco_language::TokenStyle {
                    foreground: mockaco_language::Rgba {
                        red: color.red,
                        green: color.green,
                        blue: color.blue,
                        alpha: color.alpha,
                    },
                    background: None,
                    font: mockaco_language::FontStyle {
                        bold: style
                            .font_weight
                            .is_some_and(|weight| weight >= FontWeight::SEMIBOLD),
                        italic: matches!(style.font_style, Some(FontStyle::Italic)),
                        underline: false,
                    },
                },
            );
            break;
        }
    }
    syntax
}

fn surface_theme(theme: &ui::Theme, has_background_image: bool) -> SurfaceTheme {
    let editor = &theme.highlight_theme.style;
    let active_line = editor
        .editor_active_line
        .map(surface_color_from_hsla)
        .unwrap_or_else(|| with_alpha(surface_color_from_hsla(theme.list_active), 90));
    let gutter_foreground = editor
        .editor_line_number
        .map(surface_color_from_hsla)
        .unwrap_or_else(|| surface_color_from_hsla(theme.muted_foreground));
    let background = surface_color_from_hsla(theme.background);
    let background = if has_background_image {
        with_alpha(background, 0)
    } else {
        background
    };
    SurfaceTheme {
        background,
        gutter_background: background,
        foreground: surface_color_from_hsla(theme.foreground),
        gutter_foreground,
        selection: surface_color_from_hsla(theme.selection),
        primary_selection: surface_color_from_hsla(theme.selection),
        caret: surface_color_from_hsla(theme.caret),
        decoration: surface_color_from_hsla(theme.warning),
        active_line,
        syntax: syntax_theme(theme),
    }
}

impl EventEmitter<TextEditorEvent> for TextEditor {}

impl Focusable for TextEditor {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        match self.current_file() {
            Some(file) => file.view.focus_handle(cx),
            None => self.focus_handle.clone(),
        }
    }
}
