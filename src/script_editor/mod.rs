pub mod ai;
mod changed_prompt;
mod close_prompt;
#[cfg(test)]
mod close_tests;
mod file_explorer;
#[cfg(test)]
mod follow_tests;
mod project_search;
mod remote_carets;
pub mod text_editor;
mod workspace_panels;

pub use file_explorer::FileExplorer;
use project_search::{FindInFiles, ProjectSearch, ProjectSearchEvent};
pub use text_editor::{TextEditor, TextEditorEvent};
pub use workspace_panels::*;

use gpui::prelude::FluentBuilder as _;
use gpui::*;
use rust_i18n::t;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use ui::{
    button::{Button, ButtonVariants as _},
    dock::{
        CloseTab, DockArea, DockChannel, DockItem, Panel, PanelEvent, PanelStyle, PanelView,
        TabPanel,
    },
    h_flex,
    resizable::{h_resizable, resizable_panel, ResizableState},
    v_flex, ActiveTheme, Disableable as _, Sizable as _, StyledExt,
};

actions!(script_editor, [SaveCurrentFile, CloseCurrentFile]);

/// Mode for the script editor
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum ScriptEditorMode {
    /// Normal mode with single editor
    Normal,
    /// Diff mode with side-by-side editors
    Diff,
}

/// Entry for diff mode file list
#[derive(Clone)]
pub struct DiffFileEntry {
    pub path: String,
    pub before_content: String,
    pub after_content: String,
}

pub struct ScriptEditor {
    focus_handle: FocusHandle,
    file_explorer: Entity<FileExplorer>,
    /// The open documents and their language-server sync. Headless: the dock
    /// below shows them, one [`FilePanel`] per document.
    text_editor: Entity<TextEditor>,
    /// Tabs, splits and drag-and-drop for the open documents.
    dock_area: Entity<DockArea>,
    file_panels: HashMap<PathBuf, WeakEntity<FilePanel>>,
    /// Left side of diff mode (the original text)
    diff_before_editor: Entity<TextEditor>,
    /// Right side of diff mode (the changed text)
    diff_editor: Entity<TextEditor>,
    /// Find in Files, shown in place of the explorer while open.
    project_search: Option<(Entity<ProjectSearch>, Subscription)>,
    /// Resizable state for diff mode split
    diff_resizable_state: Entity<ResizableState>,
    horizontal_resizable_state: Entity<ResizableState>,
    /// The engine's language servers (LSP support), when the host gave them.
    language_servers: Option<Entity<pulsar_lsp::LanguageServers>>,
    /// Current mode (normal or diff)
    mode: ScriptEditorMode,
    /// Diff mode file list with before/after content
    diff_files: Vec<DiffFileEntry>,
    /// Currently selected diff file index
    selected_diff_index: Option<usize>,
    /// Last known scroll offset for left editor (for sync)
    last_left_scroll: Option<Point<Pixels>>,
    /// Last known scroll offset for right editor (for sync)
    last_right_scroll: Option<Point<Pixels>>,
}

impl ScriptEditor {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self::new_with_settings(
            window,
            cx,
            plugin_editor_api::EditorSettingsSnapshot::default(),
        )
    }

    pub fn new_with_settings(
        window: &mut Window,
        cx: &mut Context<Self>,
        settings: plugin_editor_api::EditorSettingsSnapshot,
    ) -> Self {
        workspace_panels::bind_editor_keys(cx);
        project_search::bind_keys(cx);
        cx.bind_keys([
            KeyBinding::new("ctrl-s", SaveCurrentFile, Some("ScriptEditor")),
            KeyBinding::new("ctrl-w", CloseCurrentFile, Some("ScriptEditor")),
        ]);

        let horizontal_resizable_state = ResizableState::new(cx);
        let diff_resizable_state = ResizableState::new(cx);

        let file_explorer = cx.new(|cx| FileExplorer::new(window, cx));
        // The host's context carries the engine's language servers. The working
        // editor attaches to them; the diff view shows historical text under real
        // file names and must never be announced to a server.
        let language_servers = settings.services().language_servers.clone();
        let diff_settings = settings
            .clone()
            .with_services(plugin_editor_api::EditorServices::default());
        let text_editor = cx.new(|cx| TextEditor::new_with_settings(window, cx, settings.clone()));
        // Diff views never claim the chat tools' open-handler slot: a proposal
        // opened there would land in an invisible dock.
        let diff_before_editor =
            cx.new(|cx| TextEditor::new_diff_view(window, cx, diff_settings.clone()));
        let diff_editor = cx.new(|cx| TextEditor::new_diff_view(window, cx, diff_settings));

        // Its own channel keeps tabs dragged here from landing in other docks.
        let dock_area = cx.new(|cx| {
            DockArea::new_with_channel("script-editor-dock", None, DockChannel(6), window, cx)
                .panel_style(PanelStyle::TabBar)
                .tab_variant(ui::tab::TabVariant::Mini)
        });
        dock_area.update(cx, |dock_area, cx| {
            dock_area.set_toggle_button_visible(false, cx);
        });
        let weak_dock = dock_area.downgrade();
        let center = DockItem::tabs(Vec::new(), None, &weak_dock, window, cx);
        dock_area.update(cx, |dock_area, cx| dock_area.set_center(center, window, cx));

        // The toolbar, the tabs and their dirty markers follow the documents.
        cx.observe_in(&text_editor, window, |this: &mut Self, _, window, cx| {
            this.follow_documents(window, cx);
            cx.notify();
        })
        .detach();

        // Forward text editor events; a go-to-definition into another file
        // opens that file in this panel.
        cx.subscribe_in(
            &text_editor,
            window,
            |this: &mut Self, _editor, event: &TextEditorEvent, window, cx| {
                if let TextEditorEvent::NavigateToLocation {
                    path,
                    line,
                    character,
                } = event
                {
                    this.open_file(path.clone(), window, cx);
                    this.go_to_line(*line as usize + 1, *character as usize + 1, window, cx);
                }
                cx.emit(event.clone());
            },
        )
        .detach();

        Self {
            focus_handle: cx.focus_handle(),
            file_explorer,
            text_editor,
            dock_area,
            file_panels: HashMap::new(),
            project_search: None,
            diff_before_editor,
            diff_editor,
            diff_resizable_state,
            horizontal_resizable_state,
            language_servers,
            mode: ScriptEditorMode::Normal,
            diff_files: Vec::new(),
            selected_diff_index: None,
            last_left_scroll: None,
            last_right_scroll: None,
        }
    }

    /// Attaches the engine's language servers. The editor never starts, stops
    /// or re-roots one: where each runs is the engine's decision. The text
    /// editor owns the document sync, diagnostics and requests from here on.
    pub fn set_language_servers(
        &mut self,
        servers: Entity<pulsar_lsp::LanguageServers>,
        cx: &mut Context<Self>,
    ) {
        self.language_servers = Some(servers.clone());
        self.text_editor.update(cx, |editor, cx| {
            editor.set_language_servers(servers, cx);
        });
    }

    /// Set the project path and load it in the file explorer
    pub fn set_project_path(
        &mut self,
        project_path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        tracing::debug!(
            "📁 ScriptEditor::set_project_path called with: {:?}",
            project_path
        );
        self.file_explorer.update(cx, |explorer, cx| {
            explorer.open_project(project_path, window, cx);
        });
    }

    /// Opens `path` as a tab in the dock, or activates its tab if it is open.
    /// A new tab joins the group of the file that was current, so a split
    /// keeps receiving files where the user is working.
    pub fn open_file(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.open_tab(path, false, window, cx);
    }

    /// [`Self::open_file`] for a panel being built or restored: the file is
    /// read off the UI thread.
    pub fn open_file_deferred(
        &mut self,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_tab(path, true, window, cx);
    }

    fn open_tab(
        &mut self,
        path: PathBuf,
        deferred: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let existing = self
            .file_panels
            .get(&path)
            .and_then(|panel| panel.upgrade());
        let target = self.target_tab_panel(cx);

        self.text_editor.update(cx, |editor, cx| {
            if deferred {
                editor.open_file_deferred(path.clone(), window, cx);
            } else {
                editor.open_file(path.clone(), window, cx);
            }
        });

        if let Some(panel) = existing {
            self.activate_panel(&panel, window, cx);
            return;
        }
        let Some(view) = self.text_editor.read(cx).view_for(&path) else {
            return;
        };

        let text_editor = self.text_editor.clone();
        let panel_path = path.clone();
        let panel = cx.new(|cx| FilePanel::new(text_editor, panel_path, view, window, cx));
        self.file_panels.insert(path, panel.downgrade());

        let view: Arc<dyn PanelView> = Arc::new(panel);
        match target {
            Some(tab_panel) => {
                tab_panel.update(cx, |tab_panel, cx| tab_panel.add_panel(view, window, cx));
            }
            // Every group was closed, which removes them from the dock.
            None => {
                let weak_dock = self.dock_area.downgrade();
                let center = DockItem::tabs(vec![view], Some(0), &weak_dock, window, cx);
                self.dock_area
                    .update(cx, |dock_area, cx| dock_area.set_center(center, window, cx));
            }
        }
        cx.notify();
    }

    /// The tab group a new file should join.
    fn target_tab_panel(&self, cx: &App) -> Option<Entity<TabPanel>> {
        let groups = self.dock_area.read(cx).tab_panels(cx);
        let current = self
            .text_editor
            .read(cx)
            .current_file_path()
            .and_then(|path| self.file_panels.get(&path)?.upgrade());
        if let Some(panel) = current {
            if let Some(group) = Self::group_of(&groups, &panel, cx) {
                return Some(group);
            }
        }
        groups.into_iter().next().map(|(_, group)| group)
    }

    /// Bring the tabs in line with the open documents: a renamed one keeps its
    /// tab under the new path, the tab of one that closed by itself goes.
    fn follow_documents(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (_, weak) in std::mem::take(&mut self.file_panels) {
            let Some(panel) = weak.upgrade() else {
                continue;
            };
            let document = panel.read(cx).document();
            match self.text_editor.read(cx).path_of(document) {
                Some(path) => {
                    self.file_panels.insert(path, weak);
                }
                None => self.remove_tab(panel, window, cx),
            }
        }
    }

    /// Take `panel`'s tab out of the dock.
    fn remove_tab(
        &mut self,
        panel: Entity<FilePanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let groups = self.dock_area.read(cx).tab_panels(cx);
        if let Some(group) = Self::group_of(&groups, &panel, cx) {
            let view: Arc<dyn PanelView> = Arc::new(panel);
            group.update(cx, |group, cx| group.remove_panel(view, window, cx));
        }
    }

    fn group_of(
        groups: &[(ui::dock::DockPlacement, Entity<TabPanel>)],
        panel: &Entity<FilePanel>,
        cx: &App,
    ) -> Option<Entity<TabPanel>> {
        let id = panel.entity_id();
        groups
            .iter()
            .find(|(_, group)| group.read(cx).index_of_panel_by_entity_id(id).is_some())
            .map(|(_, group)| group.clone())
    }

    fn activate_panel(
        &mut self,
        panel: &Entity<FilePanel>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let groups = self.dock_area.read(cx).tab_panels(cx);
        if let Some(group) = Self::group_of(&groups, panel, cx) {
            let id = panel.entity_id();
            group.update(cx, |group, cx| {
                if let Some(index) = group.index_of_panel_by_entity_id(id) {
                    group.set_active_tab(index, window, cx);
                }
            });
        }
        let handle = Focusable::focus_handle(panel.read(cx), cx);
        window.focus(&handle, cx);
    }

    pub fn get_file_explorer(&self) -> &Entity<FileExplorer> {
        &self.file_explorer
    }

    pub fn get_text_editor(&self) -> &Entity<TextEditor> {
        &self.text_editor
    }

    /// Navigate to a specific line and column in the currently open file
    pub fn go_to_line(
        &mut self,
        line: usize,
        column: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.text_editor.update(cx, |editor, cx| {
            editor.go_to_line(line, column, window, cx);
        });
    }

    fn save_current_file(
        &mut self,
        _action: &SaveCurrentFile,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.text_editor
            .update(cx, |editor, cx| editor.save_current_file_formatted(cx));
    }

    fn close_current_file(
        &mut self,
        _action: &CloseCurrentFile,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.text_editor.read(cx).current_file_path() else {
            return;
        };
        let Some(panel) = self
            .file_panels
            .get(&path)
            .and_then(|panel| panel.upgrade())
        else {
            return;
        };
        // As the tab's close button does: unsaved changes are asked about.
        let groups = self.dock_area.read(cx).tab_panels(cx);
        if let Some(group) = Self::group_of(&groups, &panel, cx) {
            let view: Arc<dyn PanelView> = Arc::new(panel);
            group.update(cx, |group, cx| group.close_panels(vec![view], window, cx));
        }
    }

    /// Shows Find in Files, or puts the cursor back in it.
    fn find_in_files(&mut self, _: &FindInFiles, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == ScriptEditorMode::Diff {
            return;
        }
        if self.project_search.is_none() {
            let explorer = self.file_explorer.clone();
            let documents = self.text_editor.clone();
            let search = cx.new(|cx| ProjectSearch::new(explorer, documents, window, cx));
            let subscription = cx.subscribe_in(
                &search,
                window,
                |this: &mut Self, _, event: &ProjectSearchEvent, window, cx| match event {
                    ProjectSearchEvent::Open { path, line, column } => {
                        this.open_file(path.clone(), window, cx);
                        this.go_to_line(*line, *column, window, cx);
                    }
                    ProjectSearchEvent::Close => {
                        this.project_search = None;
                        let text = this.text_editor.read(cx).current_view();
                        let focus = text.map_or_else(
                            || this.focus_handle.clone(),
                            |view| view.focus_handle(cx),
                        );
                        window.focus(&focus, cx);
                        cx.notify();
                    }
                },
            );
            self.project_search = Some((search, subscription));
        }
        if let Some((search, _)) = &self.project_search {
            search.update(cx, |search, cx| search.focus(window, cx));
        }
        cx.notify();
    }

    /// Enter diff mode with a list of files and their before/after content
    pub fn enter_diff_mode(
        &mut self,
        files: Vec<DiffFileEntry>,
        project_root: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.mode = ScriptEditorMode::Diff;
        // The sidebar lists the changed files.
        self.project_search = None;
        self.diff_files = files;
        self.selected_diff_index = if !self.diff_files.is_empty() {
            Some(0)
        } else {
            None
        };

        // Set up the file explorer to highlight diff files
        self.setup_diff_file_explorer(project_root, window, cx);

        // Load the first file if available
        if let Some(0) = self.selected_diff_index {
            self.load_diff_file(0, window, cx);
        }

        cx.notify();
    }

    /// Set up the file explorer with a flat list of diff files
    fn setup_diff_file_explorer(
        &mut self,
        project_root: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use std::collections::HashSet;

        // Build a HashSet of diff file paths (full paths)
        let diff_paths: HashSet<PathBuf> = self
            .diff_files
            .iter()
            .map(|entry| project_root.join(&entry.path))
            .collect();

        // Open the real project root and set diff files
        self.file_explorer.update(cx, |explorer, cx| {
            explorer.open_project(project_root, window, cx);
            explorer.set_diff_files(diff_paths, cx);
        });
    }

    /// Exit diff mode and return to normal mode
    pub fn exit_diff_mode(&mut self, cx: &mut Context<Self>) {
        self.mode = ScriptEditorMode::Normal;
        self.diff_files.clear();
        self.selected_diff_index = None;

        // Clear diff files in explorer
        self.file_explorer.update(cx, |explorer, cx| {
            explorer.clear_diff_files(cx);
        });

        cx.notify();
    }

    /// Load a diff file by index
    fn load_diff_file(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(file) = self.diff_files.get(index) {
            tracing::debug!(
                "load_diff_file: Loading file {} at index {}",
                file.path,
                index
            );

            let before_content = file.before_content.clone();
            let after_content = file.after_content.clone();
            let path = PathBuf::from(&file.path);

            // Load "before" content into main editor with diff highlighting
            self.diff_before_editor.update(cx, |editor, cx| {
                editor.load_content_with_diff_highlight(
                    path.clone(),
                    before_content.clone(),
                    Some((after_content.clone(), true)), // Compare with after, this is before
                    window,
                    cx,
                );
            });

            // Load "after" content into diff editor with diff highlighting
            self.diff_editor.update(cx, |editor, cx| {
                editor.load_content_with_diff_highlight(
                    path,
                    after_content,
                    Some((before_content, false)), // Compare with before, this is after
                    window,
                    cx,
                );
            });

            self.selected_diff_index = Some(index);
            cx.notify();
            tracing::debug!(
                "load_diff_file: Successfully loaded file at index {}",
                index
            );
        } else {
            tracing::error!("load_diff_file: No file found at index {}", index);
        }
    }

    /// Get the project root from the file explorer
    pub fn get_project_root(&self, cx: &mut Context<Self>) -> Option<PathBuf> {
        self.file_explorer
            .update(cx, |explorer, _cx| explorer.get_project_root().cloned())
    }

    /// Select a diff file by path (called when clicking in file explorer)
    fn select_diff_file_by_path(
        &mut self,
        full_path: &std::path::Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        tracing::debug!("select_diff_file_by_path: full_path = {:?}", full_path);

        // Get the project root from the file explorer
        let project_root = self
            .file_explorer
            .update(cx, |explorer, _cx| explorer.get_project_root().cloned());

        if let Some(root) = project_root {
            tracing::debug!("Project root: {:?}", root);

            // Convert full path to relative path
            if let Ok(relative_path) = full_path.strip_prefix(&root) {
                let relative_str = relative_path.to_string_lossy().replace("\\", "/");
                tracing::debug!("Relative path: {}", relative_str);

                // Find the diff file with this relative path
                if let Some(index) = self.diff_files.iter().position(|f| {
                    // Normalize both paths for comparison
                    let f_normalized = f.path.replace("\\", "/");
                    tracing::debug!("Comparing '{}' with '{}'", f_normalized, relative_str);
                    f_normalized == relative_str
                }) {
                    tracing::debug!("Found diff file at index {}", index);
                    self.selected_diff_index = Some(index);
                    self.load_diff_file(index, window, cx);
                } else {
                    tracing::warn!("Diff file not found for path: {}", relative_str);
                    tracing::warn!(
                        "Available diff files: {:?}",
                        self.diff_files.iter().map(|f| &f.path).collect::<Vec<_>>()
                    );
                }
            } else {
                tracing::error!(
                    "Failed to strip prefix. Root: {:?}, Full: {:?}",
                    root,
                    full_path
                );
            }
        } else {
            tracing::error!("No project root available");
        }
    }

    /// Update the after_content of a diff file (used when receiving file content from network)
    pub fn update_diff_file_after_content(
        &mut self,
        file_path: &str,
        content: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(file) = self.diff_files.iter_mut().find(|f| f.path == file_path) {
            file.after_content = content.clone();

            // If this is the currently selected file, reload it
            if let Some(idx) = self.selected_diff_index {
                if let Some(selected_file) = self.diff_files.get(idx) {
                    if selected_file.path == file_path {
                        self.load_diff_file(idx, window, cx);
                    }
                }
            }
        }
    }

    /// Update the before_content of a diff file
    pub fn update_diff_file_before_content(
        &mut self,
        file_path: &str,
        content: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(file) = self.diff_files.iter_mut().find(|f| f.path == file_path) {
            file.before_content = content.clone();

            // If this is the currently selected file, reload it
            if let Some(idx) = self.selected_diff_index {
                if let Some(selected_file) = self.diff_files.get(idx) {
                    if selected_file.path == file_path {
                        self.load_diff_file(idx, window, cx);
                    }
                }
            }
        }
    }
}

impl Panel for ScriptEditor {
    fn panel_name(&self) -> &'static str {
        "Script Editor"
    }

    fn panel_file_path(&self, cx: &App) -> Option<std::path::PathBuf> {
        self.text_editor.read(cx).current_file_path()
    }

    // The documents close with the editor, so their unsaved changes are its.
    fn tab_unsaved(&self, cx: &App) -> bool {
        !self.text_editor.read(cx).unsaved_paths().is_empty()
    }

    // Quitting and closing the window offer Save through these.
    fn can_save_tab(&self, _cx: &App) -> bool {
        true
    }

    fn save_tab(&mut self, _window: &mut Window, cx: &mut App) -> ui::dock::SaveTab {
        Task::ready(
            self.text_editor
                .update(cx, |editor, cx| editor.save_all(cx)),
        )
    }

    fn confirm_close(&mut self, close: CloseTab, window: &mut Window, cx: &mut App) -> bool {
        let names: Vec<String> = self
            .text_editor
            .read(cx)
            .unsaved_paths()
            .iter()
            .map(|path| {
                let name = path.file_name().unwrap_or(path.as_os_str());
                name.to_string_lossy().into_owned()
            })
            .collect();
        let text_editor = self.text_editor.downgrade();
        let save = move |cx: &mut App| {
            text_editor
                .update(cx, |editor, cx| editor.save_all(cx).is_ok())
                .unwrap_or(true)
        };
        close_prompt::ask(names.join(", "), save, close, window, cx);
        true
    }

    fn title(&self, _window: &Window, _cx: &App) -> AnyElement {
        div()
            .child(t!("CodeEditor.ScriptEditor").to_string())
            .into_any_element()
    }

    fn dump(&self, _cx: &App) -> ui::dock::PanelState {
        ui::dock::PanelState {
            panel_name: self.panel_name().to_string(),
            ..Default::default()
        }
    }
}

// Plugin-related methods (called by ScriptEditorWrapper)
impl ScriptEditor {
    pub fn plugin_save(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), plugin_editor_api::PluginError> {
        // Delegate save to the text editor
        let failed = self.text_editor.update(cx, |editor, cx| {
            !editor.save_current_file(window, cx) && editor.current_is_modified()
        });
        if failed {
            return Err(plugin_editor_api::PluginError::Other {
                message: "The file could not be saved".into(),
            });
        }
        Ok(())
    }

    pub fn plugin_reload(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), plugin_editor_api::PluginError> {
        // Get current file path from text editor and reload it
        let current_file = self
            .text_editor
            .update(cx, |editor, _cx| editor.current_file_path());

        if let Some(file_path) = current_file {
            self.text_editor.update(cx, |editor, cx| {
                editor.open_file(file_path, window, cx);
            });
            Ok(())
        } else {
            Err(plugin_editor_api::PluginError::Other {
                message: "No file currently open".into(),
            })
        }
    }
}

impl Focusable for ScriptEditor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<PanelEvent> for ScriptEditor {}
impl EventEmitter<text_editor::TextEditorEvent> for ScriptEditor {}

impl ScriptEditor {
    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let editor = self.text_editor.read(cx);
        let path = editor
            .current_file_path()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let dirty = editor.current_is_modified();
        let generating = editor.is_generating();
        let status = editor.lsp_status(cx);
        let view_focus = editor.current_view().map(|view| view.focus_handle(cx));
        let commands = editor
            .current_file_path()
            .map(|path| editor.language_commands(&path, cx))
            .unwrap_or_default();

        h_flex()
            .w_full()
            .h(px(36.0))
            .px_2()
            .items_center()
            .justify_between()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(Self::render_menus(view_focus, commands))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(path),
                    ),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(status),
            )
            .child(
                h_flex()
                    .gap_1()
                    // A test tool, for developers.
                    .when(cfg!(debug_assertions), |this| {
                        this.child(
                            Button::new("generate-stress-file")
                                .label(if generating {
                                    t!("CodeEditor.Generating").to_string()
                                } else {
                                    t!("CodeEditor.GenerateStressButton").to_string()
                                })
                                .ghost()
                                .small()
                                .disabled(generating)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.text_editor.update(cx, |editor, cx| {
                                        editor.generate_stress_file(window, cx)
                                    });
                                })),
                        )
                    })
                    .child(
                        Button::new("save-file")
                            .label(if dirty {
                                t!("CodeEditor.SaveDirty").to_string()
                            } else {
                                t!("CodeEditor.SaveLabel").to_string()
                            })
                            .ghost()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.text_editor.update(cx, |editor, cx| {
                                    editor.save_current_file_formatted(cx)
                                });
                            })),
                    ),
            )
    }

    /// The editor's menu strip (Pulsar-Native#1012). Its items dispatch to
    /// the open file's view, whose panel handles them as it does for the
    /// context menu and the keys.
    fn render_menus(
        view_focus: Option<FocusHandle>,
        commands: Vec<(&'static str, &'static str)>,
    ) -> impl IntoElement {
        use plugin_editor_api::EditorMenu;
        use text_editor::*;
        let open = view_focus.is_some();
        let strip = plugin_editor_api::EditorMenuStrip::new("script-editor-menus")
            .menu(
                EditorMenu::new(t!("CodeEditor.MenuFile").to_string())
                    .action_if(t!("CodeEditor.SaveLabel").to_string(), EditorSave, open)
                    .action_if(
                        t!("CodeEditor.CopyFilePath").to_string(),
                        EditorCopyPath,
                        open,
                    ),
            )
            .menu(
                EditorMenu::new(t!("CodeEditor.Edit").to_string())
                    .action_if(t!("CodeEditor.Undo").to_string(), EditorUndo, open)
                    .action_if(t!("CodeEditor.Redo").to_string(), EditorRedo, open)
                    .separator()
                    .action_if(t!("CodeEditor.Cut").to_string(), EditorCut, open)
                    .action_if(t!("CodeEditor.Copy").to_string(), EditorCopy, open)
                    .action_if(t!("CodeEditor.Paste").to_string(), EditorPaste, open)
                    .separator()
                    .action_if(t!("CodeEditor.FindLabel").to_string(), EditorFind, open)
                    .action_if(
                        t!("CodeEditor.ReplaceLabel").to_string(),
                        EditorReplace,
                        open,
                    )
                    .action_if(t!("CodeEditor.FindNext").to_string(), EditorFindNext, open)
                    .action_if(
                        t!("CodeEditor.FindPrevious").to_string(),
                        EditorFindPrevious,
                        open,
                    )
                    .action_if(t!("CodeEditor.FindInFiles").to_string(), FindInFiles, open)
                    .separator()
                    .action_if(
                        t!("CodeEditor.FormatDocument").to_string(),
                        EditorFormatDocument,
                        open,
                    )
                    .action_if(
                        t!("CodeEditor.FormatSelection").to_string(),
                        EditorFormatSelection,
                        open,
                    )
                    .separator()
                    .action_if(
                        t!("CodeEditor.RenameSymbol").to_string(),
                        EditorRenameSymbol,
                        open,
                    )
                    .separator()
                    .action_if(
                        t!("CodeEditor.ToggleLineComment").to_string(),
                        EditorToggleLineComment,
                        open,
                    )
                    .action_if(
                        t!("CodeEditor.MoveLineUp").to_string(),
                        EditorMoveLineUp,
                        open,
                    )
                    .action_if(
                        t!("CodeEditor.MoveLineDown").to_string(),
                        EditorMoveLineDown,
                        open,
                    )
                    .action_if(
                        t!("CodeEditor.CopyLineUp").to_string(),
                        EditorCopyLineUp,
                        open,
                    )
                    .action_if(
                        t!("CodeEditor.CopyLineDown").to_string(),
                        EditorCopyLineDown,
                        open,
                    )
                    .action_if(
                        t!("CodeEditor.DeleteLine").to_string(),
                        EditorDeleteLine,
                        open,
                    ),
            )
            .menu(
                EditorMenu::new(t!("CodeEditor.MenuSelection").to_string())
                    .action_if(
                        t!("CodeEditor.SelectAll").to_string(),
                        EditorSelectAll,
                        open,
                    )
                    .separator()
                    .action_if(
                        t!("CodeEditor.AddCursorAbove").to_string(),
                        EditorAddCursorAbove,
                        open,
                    )
                    .action_if(
                        t!("CodeEditor.AddCursorBelow").to_string(),
                        EditorAddCursorBelow,
                        open,
                    )
                    .action_if(
                        t!("CodeEditor.AddNextOccurrence").to_string(),
                        EditorAddNextOccurrence,
                        open,
                    ),
            )
            .menu(
                EditorMenu::new(t!("CodeEditor.MenuView").to_string())
                    .action_if(
                        t!("CodeEditor.WordWrap").to_string(),
                        EditorToggleWordWrap,
                        open,
                    )
                    .action_if(
                        t!("CodeEditor.UnfoldAll").to_string(),
                        EditorUnfoldAll,
                        open,
                    ),
            )
            .menu(
                EditorMenu::new(t!("CodeEditor.MenuGo").to_string())
                    .action_if(
                        t!("CodeEditor.GoToLineEllipsis").to_string(),
                        EditorGoToLine,
                        open,
                    )
                    .action_if(
                        t!("CodeEditor.GoToSymbolInFile").to_string(),
                        EditorGoToSymbol,
                        open,
                    )
                    .action_if(
                        t!("CodeEditor.GoToSymbolInWorkspace").to_string(),
                        EditorGoToWorkspaceSymbol,
                        open,
                    )
                    .separator()
                    .action_if(
                        t!("CodeEditor.GoToDefinition").to_string(),
                        EditorGoToDefinition,
                        open,
                    )
                    .action_if(
                        t!("CodeEditor.GoToReferences").to_string(),
                        EditorGoToReferences,
                        open,
                    ),
            );
        // The stress file is a test tool, for developers.
        let strip = if cfg!(debug_assertions) {
            strip.menu(
                EditorMenu::new(t!("CodeEditor.MenuTools").to_string()).action_if(
                    t!("CodeEditor.GenerateStressMenu").to_string(),
                    EditorGenerateStressFile,
                    open,
                ),
            )
        } else {
            strip
        };
        // What the open file's language server offers beyond the standard
        // requests (Rust: expand macro, open Cargo.toml, ...).
        let strip = if commands.is_empty() {
            strip
        } else {
            let mut language = EditorMenu::new(t!("CodeEditor.MenuLanguage").to_string());
            for (id, label) in commands {
                language =
                    language.action_if(label, EditorServerCommand { id: id.to_string() }, open);
            }
            strip.menu(language)
        };
        match view_focus {
            Some(focus) => strip.action_context(focus),
            None => strip,
        }
    }

    /// Synchronize scroll positions between left and right editors in diff mode
    fn sync_diff_editor_scrolls(&mut self, cx: &mut Context<Self>) {
        if self.mode != ScriptEditorMode::Diff {
            return;
        }

        // Get current scroll positions
        let left_scroll = self
            .diff_before_editor
            .update(cx, |editor, cx| editor.get_current_scroll_offset(cx));

        let right_scroll = self
            .diff_editor
            .update(cx, |editor, cx| editor.get_current_scroll_offset(cx));

        // Check if left editor scrolled
        if self.last_left_scroll != left_scroll {
            // Left editor changed, sync right to match
            if let Some(offset) = left_scroll {
                self.diff_editor.update(cx, |editor, cx| {
                    editor.set_scroll_offset(offset, cx);
                });
                self.last_right_scroll = Some(offset);
            }
            self.last_left_scroll = left_scroll;
        }
        // Check if right editor scrolled (and left didn't)
        else if self.last_right_scroll != right_scroll {
            // Right editor changed, sync left to match
            if let Some(offset) = right_scroll {
                self.diff_before_editor.update(cx, |editor, cx| {
                    editor.set_scroll_offset(offset, cx);
                });
                self.last_left_scroll = Some(offset);
            }
            self.last_right_scroll = right_scroll;
        }
    }
}

impl Render for ScriptEditor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The editors render nothing themselves, so they pick up a theme
        // change here.
        for editor in [
            &self.text_editor,
            &self.diff_before_editor,
            &self.diff_editor,
        ] {
            editor.update(cx, |editor, cx| editor.apply_theme(cx));
        }

        // Synchronize scroll positions in diff mode
        self.sync_diff_editor_scrolls(cx);

        // Handle file opening based on mode
        if let Some(path) = self
            .file_explorer
            .update(cx, |explorer, _| explorer.get_last_opened_file())
        {
            tracing::debug!("Render: File clicked: {:?}, mode: {:?}", path, self.mode);
            if self.mode == ScriptEditorMode::Diff {
                // In diff mode, select the diff file
                tracing::debug!("Render: Calling select_diff_file_by_path for {:?}", path);
                self.select_diff_file_by_path(&path, window, cx);
            } else {
                // In normal mode, open the file normally
                self.open_file(path, window, cx);
            }
        }

        let editor_panel = match self.mode {
            ScriptEditorMode::Normal => {
                let body = if self.text_editor.read(cx).has_open_files() {
                    div()
                        .size_full()
                        .child(self.dock_area.clone())
                        .into_any_element()
                } else {
                    v_flex()
                        .size_full()
                        .items_center()
                        .justify_center()
                        .text_color(cx.theme().muted_foreground)
                        .child(t!("CodeEditor.OpenFileHint").to_string())
                        .into_any_element()
                };
                v_flex()
                    .size_full()
                    .bg(cx.theme().background)
                    .child(self.render_toolbar(cx))
                    .child(div().flex_1().min_h_0().child(body))
                    .into_any_element()
            }
            ScriptEditorMode::Diff => {
                // Side-by-side editors with headers
                v_flex()
                    .size_full()
                    .child(
                        // Headers: BEFORE | AFTER
                        h_flex()
                            .w_full()
                            .bg(cx.theme().secondary)
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .child(
                                div()
                                    .flex_1()
                                    .px_3()
                                    .py_1p5()
                                    .border_r_1()
                                    .border_color(cx.theme().border)
                                    .child(
                                        div()
                                            .text_xs()
                                            .font_medium()
                                            .tracking_wider()
                                            .text_color(cx.theme().danger)
                                            .child(
                                                t!("CodeEditor.BeforeLocal")
                                                    .to_string()
                                                    .to_uppercase(),
                                            ),
                                    ),
                            )
                            .child(
                                div().flex_1().px_3().py_1p5().child(
                                    div()
                                        .text_xs()
                                        .font_medium()
                                        .tracking_wider()
                                        .text_color(cx.theme().success)
                                        .child(
                                            t!("CodeEditor.AfterRemote").to_string().to_uppercase(),
                                        ),
                                ),
                            ),
                    )
                    .child(
                        // Side-by-side editors
                        div().flex_1().child(
                            h_resizable("diff-editors-split")
                                .state(self.diff_resizable_state.clone())
                                .child(
                                    resizable_panel().child(
                                        div()
                                            .size_full()
                                            .relative()
                                            .bg(cx.theme().background)
                                            .border_r_1()
                                            .border_color(cx.theme().border)
                                            .children(ui_common::code_background::layer(cx))
                                            .children(
                                                self.diff_before_editor.read(cx).current_view(),
                                            ),
                                    ),
                                )
                                .child(
                                    resizable_panel().child(
                                        div()
                                            .size_full()
                                            .relative()
                                            .bg(cx.theme().background)
                                            .children(ui_common::code_background::layer(cx))
                                            .children(self.diff_editor.read(cx).current_view()),
                                    ),
                                ),
                        ),
                    )
                    .into_any_element()
            }
        };

        h_flex()
            .size_full()
            .bg(cx.theme().background)
            .key_context("ScriptEditor")
            .on_action(cx.listener(Self::save_current_file))
            .on_action(cx.listener(Self::close_current_file))
            .on_action(cx.listener(Self::find_in_files))
            .child(
                h_resizable("script-editor-horizontal")
                    .state(self.horizontal_resizable_state.clone())
                    .child(
                        resizable_panel()
                            .size(px(300.))
                            .size_range(px(200.)..px(500.))
                            .child(
                                div()
                                    .size_full()
                                    .bg(cx.theme().sidebar)
                                    .border_r_1()
                                    .border_color(cx.theme().border)
                                    .child(match &self.project_search {
                                        Some((search, _)) => search.clone().into_any_element(),
                                        None => self.file_explorer.clone().into_any_element(),
                                    }),
                            ),
                    )
                    .child(resizable_panel().child(div().size_full().child(editor_panel))),
            )
    }
}
