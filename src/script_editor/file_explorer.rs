use super::text_editor::moves;
use editor_task_queue::{TaskDescription, TaskDuration};
use engine_fs::virtual_fs as vfs;
use gpui::{actions, prelude::FluentBuilder, *};
use plugin_manager::FileTypeRegistry;
use rust_i18n::t;
use schemars::JsonSchema;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use ui::{
    button::{Button, ButtonVariants as _},
    context_menu::ContextMenuExt,
    h_flex,
    input::{InputEvent, InputState, TextInput},
    scroll::Scrollbar,
    v_flex, ActiveTheme as _, Icon, IconName, Sizable as _, Size, StyledExt,
};
use ui_common::in_task::InTask as _;

#[cfg(test)]
mod tests;

/// The icon of the file type registered for `path`'s extension, else the plain
/// page. Without the editor's registry, the types this plugin brings are known.
fn file_icon(path: &Path, registry: Option<&FileTypeRegistry>) -> IconName {
    let icon = match registry {
        // By name alone: this is drawn on the UI thread, so it asks no disk.
        Some(registry) => registry
            .lookup_handle()
            .load()
            .file_type_by_extension(path)
            .and_then(|id| registry.get_file_type(&id))
            .map(|file_type| file_type.icon.clone()),
        None => path.extension().and_then(|extension| {
            crate::file_types::file_types()
                .into_iter()
                .find(|file_type| extension == file_type.extension.as_str())
                .map(|file_type| file_type.icon)
        }),
    };
    icon.unwrap_or(IconName::Page)
}

// Define actions for context menu
actions!(
    file_explorer,
    [
        CutFile,
        CopyFile,
        PasteFile,
        DeleteFile,
        RenameFile,
        CopyFilePath,
        CopyRelativePath,
        RevealInFileManager,
        CancelRename,
    ]
);

#[derive(Action, Clone, PartialEq, Deserialize, JsonSchema)]
#[action(namespace = file_explorer)]
struct NewFileHere {
    path: String,
}

#[derive(Action, Clone, PartialEq, Deserialize, JsonSchema)]
#[action(namespace = file_explorer)]
struct NewFolderHere {
    path: String,
}

// Clipboard operations
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardOperation {
    Cut,
    Copy,
}

#[derive(Clone)]
pub struct FileEntry {
    pub name: String,
    pub path: PathBuf,
    pub is_directory: bool,
    pub is_expanded: bool,
    pub depth: usize,
}

pub struct FileExplorer {
    focus_handle: FocusHandle,
    project_root: Option<PathBuf>,
    file_tree: Vec<FileEntry>,
    /// The project being listed off the UI thread.
    listing: Option<Task<()>>,
    /// Flattened list of visible entries (after applying expansion states)
    visible_entries: Vec<usize>, // Indices into file_tree
    expanded_folders: HashMap<PathBuf, bool>,
    selected_file: Option<PathBuf>,
    last_opened_file: Option<PathBuf>,
    /// Scroll state for virtualization
    scroll_handle: ScrollHandle,
    scroll_state: ui::scroll::ScrollbarState,
    /// Item height in pixels (fixed for all items)
    item_height: Pixels,
    /// Last measured viewport bounds for accurate calculations
    last_viewport_bounds: Option<Bounds<Pixels>>,
    /// Last window size to detect resizes
    last_window_size: Option<gpui::Size<Pixels>>,
    /// Dirty flag to trigger re-clamping on next render
    needs_scroll_update: bool,
    /// Clipboard state for cut/copy/paste
    clipboard_path: Option<PathBuf>,
    clipboard_operation: Option<ClipboardOperation>,
    /// Path being renamed (for inline rename)
    renaming_path: Option<PathBuf>,
    /// Inline text input for the active rename session
    rename_input: Option<Entity<InputState>>,
    /// Subscription to the rename input's events (Enter/Blur/Change)
    rename_subscription: Option<Subscription>,
    /// Whether the pending rename name failed validation (red border hint)
    rename_invalid: bool,
    /// Whether names starting with a dot are listed. `.git` never is.
    show_hidden: bool,
    /// Files that have diffs (for diff mode highlighting)
    diff_files: HashSet<PathBuf>,
}

/// The entries of `dir` and of its expanded folders, folders first.
fn scan_directory(
    dir: &Path,
    depth: usize,
    expanded: &HashMap<PathBuf, bool>,
    show_hidden: bool,
    out: &mut Vec<FileEntry>,
) {
    if depth > 10 {
        return;
    } // Prevent infinite recursion

    let Ok(entries) = vfs::list_dir(dir) else {
        return;
    };
    let mut dirs = Vec::new();
    let mut files = Vec::new();

    for entry in entries {
        let path = dir.join(&entry.name);
        let name = entry.name;

        // Skip hidden files (unless asked for) and common ignore patterns.
        let hidden = name.starts_with('.') && (!show_hidden || name == ".git");
        if hidden || name == "target" || name == "node_modules" {
            continue;
        }

        let file_entry = FileEntry {
            name,
            path: path.clone(),
            is_directory: entry.is_dir,
            is_expanded: expanded.get(&path).copied().unwrap_or(false),
            depth,
        };

        if file_entry.is_directory {
            dirs.push(file_entry);
        } else {
            files.push(file_entry);
        }
    }

    // Sort directories and files alphabetically
    dirs.sort_by(|a, b| a.name.cmp(&b.name));
    files.sort_by(|a, b| a.name.cmp(&b.name));

    // Add directories first, then files
    for dir_entry in dirs {
        let is_expanded = dir_entry.is_expanded;
        let path = dir_entry.path.clone();
        out.push(dir_entry);

        if is_expanded {
            scan_directory(&path, depth + 1, expanded, show_hidden, out);
        }
    }

    out.extend(files);
}

/// Whether `a` and `b` are one file: where names ignore case, `door.rs` finds
/// itself at `Door.rs`.
fn same_file(a: &Path, b: &Path) -> bool {
    matches!((vfs::canonicalize(a), vfs::canonicalize(b)), (Ok(a), Ok(b)) if a == b)
}

/// Why `from` must not be renamed to `to`: it would replace another file, on
/// disk or with unsaved edits in a tab, or another editor has it open.
fn move_refused(from: &Path, to: &Path, cx: &App) -> Option<String> {
    if let Some(unsaved) = moves::unsaved_at(from, to, cx) {
        return Some(format!("{} has unsaved changes", unsaved.display()));
    }
    if let Some(reason) = ui_common::file_tabs::rename_refused(from, cx) {
        return Some(reason);
    }
    let taken = vfs::exists(to).unwrap_or(true) && !same_file(from, to);
    taken.then(|| format!("{} already exists", to.display()))
}

impl FileExplorer {
    pub fn new(_window: &mut Window, cx: &mut Context<Self>) -> Self {
        // Escape cancels an active inline rename (the input's own escape handler propagates here)
        cx.bind_keys([KeyBinding::new(
            "escape",
            CancelRename,
            Some("FileExplorer"),
        )]);

        Self {
            focus_handle: cx.focus_handle(),
            project_root: None,
            file_tree: Vec::new(),
            listing: None,
            visible_entries: Vec::new(),
            expanded_folders: HashMap::new(),
            selected_file: None,
            last_opened_file: None,
            scroll_handle: ScrollHandle::new(),
            scroll_state: ui::scroll::ScrollbarState::default(),
            item_height: px(28.0), // Fixed height for each item
            last_viewport_bounds: None,
            last_window_size: None,
            needs_scroll_update: false,
            clipboard_path: None,
            clipboard_operation: None,
            renaming_path: None,
            rename_input: None,
            rename_subscription: None,
            rename_invalid: false,
            show_hidden: false,
            diff_files: HashSet::new(),
        }
    }

    // Action handlers
    fn on_cut_file(&mut self, _: &CutFile, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.selected_file.clone() {
            self.cut_file(path, window, cx);
        }
    }

    fn on_copy_file(&mut self, _: &CopyFile, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.selected_file.clone() {
            self.copy_file(path, window, cx);
        }
    }

    fn on_paste_file(&mut self, _: &PasteFile, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selected) = self.selected_file.clone() {
            let target_dir = if vfs::is_dir(&selected) {
                selected
            } else {
                selected.parent().unwrap_or(&selected).to_path_buf()
            };
            self.paste_file(target_dir, window, cx);
        }
    }

    fn on_delete_file(&mut self, _: &DeleteFile, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.selected_file.clone() {
            self.delete_file(path, window, cx);
        }
    }

    fn on_rename_file(&mut self, _: &RenameFile, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.selected_file.clone() {
            self.start_rename(path, window, cx);
        }
    }

    fn on_copy_file_path(
        &mut self,
        _: &CopyFilePath,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = &self.selected_file {
            self.copy_path_to_clipboard(path, cx);
        }
    }

    fn on_copy_relative_path(
        &mut self,
        _: &CopyRelativePath,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = &self.selected_file {
            self.copy_relative_path_to_clipboard(path, cx);
        }
    }

    fn on_reveal_in_file_manager(
        &mut self,
        _: &RevealInFileManager,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        if let Some(path) = &self.selected_file {
            self.reveal_in_file_manager(path);
        }
    }

    fn on_new_file_here(
        &mut self,
        action: &NewFileHere,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = PathBuf::from(&action.path);
        self.create_file_in_directory(path, window, cx);
    }

    fn on_new_folder_here(
        &mut self,
        action: &NewFolderHere,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = PathBuf::from(&action.path);
        self.create_folder_in_directory(path, window, cx);
    }

    /// Show the project at `path`, listed in an editor task.
    pub fn open_project(&mut self, path: PathBuf, _window: &mut Window, cx: &mut Context<Self>) {
        let expanded = self.expanded_folders.clone();
        let show_hidden = self.show_hidden;
        self.listing = Some(cx.in_task(
            TaskDescription::new("List project files", "code editor", TaskDuration::Short),
            move |ctx| {
                ctx.set_phase("Listing");
                vfs::is_dir(&path).then(|| {
                    let mut tree = Vec::new();
                    scan_directory(&path, 0, &expanded, show_hidden, &mut tree);
                    (path, tree)
                })
            },
            |this: &mut Self, listed, cx| {
                this.listing = None;
                if let Some((root, tree)) = listed {
                    this.project_root = Some(root);
                    this.file_tree = tree;
                    this.rebuild_visible_entries();
                    cx.notify();
                }
            },
        ));
        cx.notify();
    }

    fn refresh_file_tree(&mut self, _cx: &mut Context<Self>) {
        self.file_tree.clear();
        self.visible_entries.clear();

        if let Some(root) = self.project_root.clone() {
            scan_directory(
                &root,
                0,
                &self.expanded_folders,
                self.show_hidden,
                &mut self.file_tree,
            );
            self.rebuild_visible_entries();
        }

        // Mark that scroll needs updating
        self.needs_scroll_update = true;
    }

    /// Rebuild the flat list of visible entries based on expansion states
    fn rebuild_visible_entries(&mut self) {
        self.visible_entries.clear();

        for (idx, _entry) in self.file_tree.iter().enumerate() {
            // Check if this entry should be visible based on parent expansion
            if self.is_entry_visible(idx) {
                self.visible_entries.push(idx);
            }
        }

        // Mark that scroll needs updating after tree structure change
        self.needs_scroll_update = true;
    }

    /// Check if an entry is visible (all parents are expanded)
    fn is_entry_visible(&self, entry_idx: usize) -> bool {
        let entry = &self.file_tree[entry_idx];

        // Root level is always visible
        if entry.depth == 0 {
            return true;
        }

        // Check if parent is expanded
        if let Some(parent_path) = entry.path.parent() {
            // Find parent in file tree
            for (idx, potential_parent) in self.file_tree.iter().enumerate() {
                if idx >= entry_idx {
                    break; // Parent must come before child
                }

                if potential_parent.path == parent_path {
                    return potential_parent.is_expanded && self.is_entry_visible(idx);
                }
            }
        }

        false
    }

    fn toggle_folder(&mut self, path: &Path, _window: &mut Window, cx: &mut Context<Self>) {
        let is_expanded = self.expanded_folders.get(path).copied().unwrap_or(false);
        self.expanded_folders
            .insert(path.to_path_buf(), !is_expanded);

        // Update the file tree entry
        for entry in &mut self.file_tree {
            if entry.path == path {
                entry.is_expanded = !is_expanded;
                break;
            }
        }

        // Rebuild the file tree to reflect expansion changes
        self.refresh_file_tree(cx);

        cx.notify();
    }

    fn select_file(&mut self, path: PathBuf, _window: &mut Window, cx: &mut Context<Self>) {
        self.selected_file = Some(path);
        cx.notify();
    }

    fn open_file_in_editor(&mut self, path: PathBuf, _window: &mut Window, cx: &mut Context<Self>) {
        tracing::debug!(
            "FileExplorer: open_file_in_editor called with path: {:?}",
            path
        );
        self.selected_file = Some(path.clone());
        self.last_opened_file = Some(path.clone());
        cx.notify();
        tracing::debug!("FileExplorer: Set last_opened_file to {:?}", path);
    }

    pub fn get_last_opened_file(&mut self) -> Option<PathBuf> {
        let file = self.last_opened_file.take();
        if file.is_some() {
            tracing::debug!("FileExplorer: get_last_opened_file returning {:?}", file);
        }
        file
    }

    /// Get the current project root
    /// Whether names starting with a dot are listed.
    pub(crate) fn shows_hidden(&self) -> bool {
        self.show_hidden
    }

    pub fn get_project_root(&self) -> Option<&PathBuf> {
        self.project_root.as_ref()
    }

    /// Set which files have diffs for diff mode highlighting
    pub fn set_diff_files(&mut self, diff_paths: HashSet<PathBuf>, cx: &mut Context<Self>) {
        self.diff_files = diff_paths;
        cx.notify();
    }

    /// Clear diff files (exit diff mode)
    pub fn clear_diff_files(&mut self, cx: &mut Context<Self>) {
        self.diff_files.clear();
        cx.notify();
    }

    /// Check if a folder contains any diff files (recursively)
    fn folder_contains_diff_files(&self, folder_path: &Path) -> bool {
        self.diff_files
            .iter()
            .any(|diff_path| diff_path.starts_with(folder_path))
    }

    fn create_new_file(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(root) = &self.project_root {
            let new_path = free_name_in(root, "new_file.rs", cx);

            // Create the file
            if vfs::create_file(&new_path, b"").is_ok() {
                self.refresh_file_tree(cx);
                self.selected_file = Some(new_path);
                cx.notify();
            }
        }
    }

    fn create_new_folder(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(root) = &self.project_root {
            let new_path = root.join("new_folder");

            // Create the directory
            if vfs::create_dir_all(&new_path).is_ok() {
                self.refresh_file_tree(cx);
                cx.notify();
            }
        }
    }

    fn get_file_icon(&self, entry: &FileEntry) -> IconName {
        if entry.is_directory {
            if entry.is_expanded {
                IconName::FolderOpen
            } else {
                IconName::Folder
            }
        } else {
            // `try_read`: the manager's lock is held while an editor is created.
            let manager = plugin_manager::global().and_then(|manager| manager.try_read());
            file_icon(
                &entry.path,
                manager.as_ref().map(|manager| manager.file_type_registry()),
            )
        }
    }

    // Clipboard operations
    fn cut_file(&mut self, path: PathBuf, _window: &mut Window, cx: &mut Context<Self>) {
        self.clipboard_path = Some(path);
        self.clipboard_operation = Some(ClipboardOperation::Cut);
        tracing::debug!("📋 Cut: {:?}", self.clipboard_path);
        cx.notify();
    }

    fn copy_file(&mut self, path: PathBuf, _window: &mut Window, cx: &mut Context<Self>) {
        self.clipboard_path = Some(path);
        self.clipboard_operation = Some(ClipboardOperation::Copy);
        tracing::debug!("📋 Copy: {:?}", self.clipboard_path);
        cx.notify();
    }

    fn paste_file(&mut self, target_dir: PathBuf, _window: &mut Window, cx: &mut Context<Self>) {
        if let (Some(source_path), Some(operation)) =
            (&self.clipboard_path, &self.clipboard_operation)
        {
            let file_name = source_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file");
            let dest_path = target_dir.join(file_name);

            match operation {
                ClipboardOperation::Cut => {
                    if let Some(reason) = move_refused(source_path, &dest_path, cx) {
                        tracing::warn!("⚠️ Move refused: {}", reason);
                        ui_common::file_tabs::say_refused(reason, cx);
                    } else if let Err(e) = vfs::rename(source_path, &dest_path) {
                        tracing::error!("Failed to move file: {}", e);
                    } else {
                        tracing::debug!("✓ Moved: {:?} -> {:?}", source_path, dest_path);
                        moves::renamed(source_path, &dest_path, cx);
                        ui_common::file_tabs::renamed(source_path, &dest_path, cx);
                        self.clipboard_path = None;
                        self.clipboard_operation = None;
                        self.refresh_file_tree(cx);
                    }
                }
                ClipboardOperation::Copy => {
                    let dest_path = free_name_in(&target_dir, file_name, cx);
                    if target_dir.starts_with(source_path) {
                        // The copy would be in the folder being copied, without end.
                        tracing::warn!("⚠️ Cannot paste {:?} into itself", source_path);
                    } else if vfs::is_dir(source_path) {
                        // Recursive directory copy
                        if let Err(e) = self.copy_dir_recursive(source_path, &dest_path) {
                            tracing::error!("Failed to copy directory: {}", e);
                        } else {
                            tracing::debug!(
                                "✓ Copied directory: {:?} -> {:?}",
                                source_path,
                                dest_path
                            );
                            self.refresh_file_tree(cx);
                        }
                    } else {
                        if let Err(e) = vfs::copy(source_path, &dest_path) {
                            tracing::error!("Failed to copy file: {}", e);
                        } else {
                            tracing::debug!("✓ Copied: {:?} -> {:?}", source_path, dest_path);
                            self.refresh_file_tree(cx);
                        }
                    }
                }
            }
        }
        cx.notify();
    }

    fn copy_dir_recursive(&self, src: &Path, dst: &Path) -> std::io::Result<()> {
        vfs::create_dir_all(dst).map_err(std::io::Error::other)?;
        for entry in vfs::list_dir(src).map_err(std::io::Error::other)? {
            let path = src.join(&entry.name);
            let dest_path = dst.join(&entry.name);

            if entry.is_dir {
                self.copy_dir_recursive(&path, &dest_path)?;
            } else {
                vfs::copy(&path, &dest_path).map_err(std::io::Error::other)?;
            }
        }
        Ok(())
    }

    fn delete_file(&mut self, path: PathBuf, _window: &mut Window, cx: &mut Context<Self>) {
        let result = vfs::delete_path(&path);

        match result {
            Ok(_) => {
                tracing::debug!("✓ Deleted: {:?}", path);
                moves::deleted(&path, cx);
                self.refresh_file_tree(cx);
            }
            Err(e) => {
                tracing::error!("Failed to delete: {}", e);
            }
        }
        cx.notify();
    }

    fn start_rename(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        // Bail out gracefully when the entry vanished before the action ran
        if !vfs::exists(&path).unwrap_or(false) {
            tracing::warn!("⚠️ Rename aborted, path no longer exists: {:?}", path);
            self.finish_rename_session(cx);
            return;
        }

        // Close any in-flight rename session first
        self.finish_rename_session(cx);

        let initial_name = path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_default();

        let input = cx.new(|cx| {
            let mut state = InputState::new(window, cx);
            state.set_value(initial_name.as_str(), window, cx);
            state.focus(window, cx);
            state
        });

        let subscription = cx.subscribe(
            &input,
            |this: &mut Self, _: Entity<InputState>, event: &InputEvent, cx: &mut Context<Self>| {
                match event {
                    InputEvent::PressEnter { .. } => this.commit_rename(cx),
                    InputEvent::Blur => {
                        tracing::debug!("✗ Rename cancelled (input lost focus)");
                        this.finish_rename_session(cx);
                    }
                    InputEvent::Change if this.rename_invalid => {
                        this.rename_invalid = false;
                        cx.notify();
                    }
                    _ => {}
                }
            },
        );

        self.rename_input = Some(input);
        self.rename_subscription = Some(subscription);
        self.renaming_path = Some(path.clone());
        self.scroll_to_entry(&path, cx);
        cx.notify();
    }

    /// Tear down the current rename session (drops input + subscription, no fs change)
    fn finish_rename_session(&mut self, cx: &mut Context<Self>) {
        self.rename_subscription.take();
        self.rename_input.take();
        self.renaming_path = None;
        self.rename_invalid = false;
        cx.notify();
    }

    fn commit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(old_path) = self.renaming_path.clone() else {
            return;
        };
        let raw_value = self
            .rename_input
            .as_ref()
            .map(|input| input.read(cx).value().to_string())
            .unwrap_or_default();
        let new_name = raw_value.trim().to_string();

        if !Self::is_valid_entry_name(&new_name) {
            self.rename_invalid = true;
            tracing::warn!(
                "⚠️ Invalid name for rename, keeping editor open: {:?}",
                new_name
            );
            cx.notify();
            return;
        }

        if old_path
            .file_name()
            .map(|name| name.to_string_lossy().as_ref() == new_name.as_str())
            .unwrap_or(false)
        {
            tracing::debug!("Rename: name unchanged, closing editor");
            self.finish_rename_session(cx);
            return;
        }

        let was_directory = vfs::is_dir(&old_path);
        let new_path = match old_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(&new_name),
            _ => PathBuf::from(&new_name),
        };

        if let Some(reason) = move_refused(&old_path, &new_path, cx) {
            self.rename_invalid = true;
            tracing::warn!("⚠️ Rename refused: {}", reason);
            ui_common::file_tabs::say_refused(reason, cx);
            cx.notify();
            return;
        }

        match vfs::rename(&old_path, &new_path) {
            Ok(_) => {
                tracing::debug!("✓ Renamed: {:?} -> {:?}", old_path, new_path);
                moves::renamed(&old_path, &new_path, cx);
                ui_common::file_tabs::renamed(&old_path, &new_path, cx);
                if was_directory {
                    // Keep expansion state under the new folder path
                    if let Some(expanded) = self.expanded_folders.remove(&old_path) {
                        self.expanded_folders.insert(new_path.clone(), expanded);
                    }
                }
                if self.selected_file.as_ref() == Some(&old_path) {
                    self.selected_file = Some(new_path.clone());
                }
                self.finish_rename_session(cx);
                self.refresh_file_tree(cx);
                self.scroll_to_entry(&new_path, cx);
            }
            Err(e) => {
                tracing::error!("Failed to rename {:?} -> {:?}: {}", old_path, new_path, e);
                self.finish_rename_session(cx);
            }
        }
    }

    /// A name is valid when non-empty, free of path separators, and not a dot segment
    fn is_valid_entry_name(name: &str) -> bool {
        !name.is_empty()
            && name != "."
            && name != ".."
            && !name.contains('/')
            && !name.contains('\\')
    }

    fn on_cancel_rename(&mut self, _: &CancelRename, _window: &mut Window, cx: &mut Context<Self>) {
        if self.renaming_path.is_some() {
            tracing::debug!("✗ Rename cancelled");
            self.finish_rename_session(cx);
        } else {
            cx.propagate();
        }
    }

    /// Inline rename editor rendered in place of the entry's label
    fn render_inline_rename(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(input) = self.rename_input.clone() else {
            return div().into_any_element();
        };

        h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .px_1()
            // Reserve the border space up front so validation state changes don't shift layout
            .border_1()
            .border_color(if self.rename_invalid {
                cx.theme().danger
            } else {
                cx.theme().transparent
            })
            .rounded_md()
            .child(TextInput::new(&input).with_size(Size::Small))
            // Swallow clicks inside the editor so outer handlers don't cancel the rename
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.stop_propagation()),
            )
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(|_, _, _, cx| cx.stop_propagation()),
            )
            .into_any_element()
    }

    fn copy_path_to_clipboard(&self, path: &Path, cx: &mut App) {
        let path_str = path.to_string_lossy().to_string();
        cx.write_to_clipboard(ClipboardItem::new_string(path_str.clone()));
        tracing::debug!("📋 Copied path to clipboard: {}", path_str);
    }

    fn copy_relative_path_to_clipboard(&self, path: &Path, cx: &mut App) {
        if let Some(root) = &self.project_root {
            if let Ok(relative) = path.strip_prefix(root) {
                let path_str = relative.to_string_lossy().to_string();
                cx.write_to_clipboard(ClipboardItem::new_string(path_str.clone()));
                tracing::debug!("📋 Copied relative path to clipboard: {}", path_str);
                return;
            }
        }
        // Fallback to absolute path
        self.copy_path_to_clipboard(path, cx);
    }

    fn reveal_in_file_manager(&self, path: &Path) {
        #[cfg(target_os = "windows")]
        {
            let _ = std::process::Command::new("explorer")
                .arg("/select,")
                .arg(path)
                .spawn();
        }
        #[cfg(target_os = "macos")]
        {
            let _ = std::process::Command::new("open")
                .arg("-R")
                .arg(path)
                .spawn();
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(parent) = path.parent() {
                let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
            }
        }
        tracing::debug!("📂 Revealed in file manager: {:?}", path);
    }

    fn create_file_in_directory(
        &mut self,
        dir_path: PathBuf,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_path = free_name_in(&dir_path, "new_file.txt", cx);

        // Create the file
        if vfs::create_file(&new_path, b"").is_ok() {
            self.refresh_file_tree(cx);
            self.selected_file = Some(new_path.clone());
            self.start_rename(new_path, _window, cx);
        }
    }

    fn create_folder_in_directory(
        &mut self,
        dir_path: PathBuf,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let new_path = dir_path.join("new_folder");

        // Create the directory
        if vfs::create_dir_all(&new_path).is_ok() {
            self.refresh_file_tree(cx);
            self.selected_file = Some(new_path.clone());
            self.start_rename(new_path, _window, cx);
        }
    }

    /// Calculate which entries are visible in the viewport (virtualization)
    fn calculate_visible_range(
        &self,
        scroll_offset: Pixels,
        viewport_height: Pixels,
    ) -> (usize, usize) {
        // Ensure we have a minimum viewport height
        let safe_viewport_height = viewport_height.max(px(100.0));

        // Convert to float for division
        let scroll_f = -scroll_offset;
        let item_height_f = self.item_height;

        let start_index = ((scroll_f / item_height_f).floor().max(0.0)) as usize;
        let visible_count = ((safe_viewport_height / item_height_f).ceil() as usize) + 4; // +4 for buffer
        let end_index = (start_index + visible_count).min(self.visible_entries.len());

        (start_index, end_index)
    }

    /// Get viewport height from last measured bounds, or use fallback
    fn get_viewport_height(&self) -> Pixels {
        let height = self
            .last_viewport_bounds
            .map(|bounds| bounds.size.height)
            .unwrap_or(px(600.0)); // Fallback for first render

        // Debug: print when using fallback
        if self.last_viewport_bounds.is_none() {
            tracing::debug!("⚠️  Using fallback viewport height: 600px");
        }

        height
    }

    /// Get viewport width from last measured bounds, or use fallback
    fn get_viewport_width(&self) -> Pixels {
        self.last_viewport_bounds
            .map(|bounds| bounds.size.width)
            .unwrap_or(px(250.0)) // Fallback for first render
    }

    fn render_file_tree_content(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // Check for window size changes
        let window_size = window.viewport_size();
        let size_changed = self
            .last_window_size
            .map(|last_size| last_size != window_size)
            .unwrap_or(true);

        if size_changed {
            self.last_window_size = Some(window_size);
            // Estimate viewport bounds based on window size
            // Account for header (~37px) and footer (~31px) chrome
            let estimated_height = (window_size.height - px(68.0)).max(px(200.0));
            let estimated_width = px(250.0); // Typical sidebar width

            self.last_viewport_bounds = Some(Bounds {
                origin: gpui::point(px(0.0), px(0.0)),
                size: gpui::size(estimated_width, estimated_height),
            });

            // Mark scroll for update with new bounds
            self.needs_scroll_update = true;
        }

        // Use last known viewport bounds or fallback
        let viewport_height = self.get_viewport_height();
        let viewport_width = self.get_viewport_width();

        // Create bounds from stored values
        let bounds = self.last_viewport_bounds.unwrap_or(Bounds {
            origin: gpui::point(px(0.0), px(0.0)),
            size: gpui::size(viewport_width, viewport_height),
        });

        // Apply any pending scroll updates
        if self.needs_scroll_update {
            let current_offset = self.scroll_handle.offset();
            self.set_scroll_offset_clamped(current_offset, bounds.size.height);
            self.needs_scroll_update = false;
        }

        let scroll_offset = self.scroll_handle.offset();
        let (start_idx, end_idx) =
            self.calculate_visible_range(scroll_offset.y, bounds.size.height);

        // Total height of all items
        let total_height = self.item_height * self.visible_entries.len() as f32;

        // Offset for virtualization
        let offset_y = self.item_height * start_idx as f32;

        div()
            .id("file_tree_viewport")
            .relative()
            .size_full()
            .overflow_hidden()
            .font_family("JetBrains Mono")
            .font(gpui::Font {
                family: "JetBrains Mono".to_string().into(),
                weight: gpui::FontWeight::NORMAL,
                style: gpui::FontStyle::Normal,
                features: gpui::FontFeatures::default(),
                fallbacks: Some(gpui::FontFallbacks::from_fonts(vec![
                    "monospace".to_string()
                ])),
            })
            .child(
                // Visible items container with absolute positioning for virtualization
                div()
                    .absolute()
                    .top(offset_y + scroll_offset.y)
                    .left(scroll_offset.x)
                    .w_full()
                    .flex()
                    .flex_col()
                    .children((start_idx..end_idx).filter_map(|visible_idx| {
                        self.visible_entries
                            .get(visible_idx)
                            .and_then(|&tree_idx| self.file_tree.get(tree_idx))
                            .map(|entry| self.render_file_item(entry, cx))
                    })),
            )
            .child(
                // Scrollbar overlay
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(px(12.0))
                    .child(
                        Scrollbar::vertical(&self.scroll_state, &self.scroll_handle).scroll_size(
                            gpui::Size {
                                width: bounds.size.width,
                                height: total_height,
                            },
                        ),
                    ),
            )
    }

    /// Update viewport bounds when window is resized or layout changes
    pub fn update_viewport_bounds(&mut self, bounds: Bounds<Pixels>, cx: &mut Context<Self>) {
        let bounds_changed = self
            .last_viewport_bounds
            .map(|old_bounds| old_bounds.size != bounds.size)
            .unwrap_or(true);

        if bounds_changed {
            self.last_viewport_bounds = Some(bounds);
            // Re-clamp scroll with new viewport size
            let current_offset = self.scroll_handle.offset();
            self.set_scroll_offset_clamped(current_offset, bounds.size.height);
            cx.notify();
        }
    }

    fn render_file_item(&self, entry: &FileEntry, cx: &mut Context<Self>) -> impl IntoElement {
        let is_selected = self.selected_file.as_ref() == Some(&entry.path);
        let is_renaming = self.renaming_path.as_ref() == Some(&entry.path);
        let path = entry.path.clone();
        let is_directory = entry.is_directory;
        let icon = self.get_file_icon(entry);
        let indent = px(entry.depth as f32 * 16.0); // 16px per depth level
        let has_clipboard = self.clipboard_path.is_some();

        // Check if this is a diff file or if we're in normal mode
        let in_diff_mode = !self.diff_files.is_empty();
        let is_diff_file = self.diff_files.contains(&entry.path);
        let folder_has_diff_files = if is_directory {
            self.folder_contains_diff_files(&entry.path)
        } else {
            false
        };

        // Files: only clickable if diff file or not in diff mode
        // Folders: always clickable, but grey if no diff files
        let is_clickable = !in_diff_mode || is_directory || is_diff_file;
        let should_grey =
            in_diff_mode && !is_diff_file && (!is_directory || !folder_has_diff_files);

        // Create a valid ID by hashing the path
        let item_id = SharedString::from(format!("file-{:x}", {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            let mut hasher = DefaultHasher::new();
            entry.path.hash(&mut hasher);
            hasher.finish()
        }));

        div()
            .id(item_id)
            .relative()
            .flex()
            .items_center()
            .gap_2()
            .h(self.item_height)
            .pl(indent + px(12.0))
            .pr_3()
            .rounded_md()
            .when(is_selected, |style| style.bg(cx.theme().list_active))
            .when(!is_selected && is_clickable && !should_grey, |style| {
                style.hover(|style| style.bg(cx.theme().list_hover))
            })
            .when(is_clickable, |style| style.cursor_pointer())
            .when(!is_clickable, |style| style.cursor_default())
            .when(should_grey, |style| style.opacity(0.45))
            .child(Icon::new(icon).size_4())
            .child(if is_renaming {
                self.render_inline_rename(cx)
            } else {
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_sm()
                    .text_color(cx.theme().foreground)
                    .child(entry.name.clone())
                    .into_any_element()
            })
            // Accent bar marking the selected entry
            .when(is_selected && !is_renaming, |row| {
                row.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(2.0))
                        .bg(cx.theme().accent)
                )
            })
            .when(is_clickable && !is_renaming, |div| {
                div.on_mouse_down(gpui::MouseButton::Left, {
                    let path = path.clone();
                    let is_dir = is_directory;
                    cx.listener(move |this, _, window, cx| {
                        tracing::debug!("FileExplorer: Click on {:?}, is_directory: {}", path, is_dir);
                        if is_dir {
                            this.toggle_folder(&path, window, cx);
                        } else {
                            tracing::debug!("FileExplorer: Calling select_file and open_file_in_editor for {:?}", path);
                            this.select_file(path.clone(), window, cx);
                            this.open_file_in_editor(path.clone(), window, cx);
                        }
                    })
                })
            })
            // Select the item on right-click to ensure context menu actions work on it
            .when(!is_renaming, |div| {
                div.on_mouse_down(gpui::MouseButton::Right, {
                    let path = path.clone();
                    cx.listener(move |this, _, window, cx| {
                        this.select_file(path.clone(), window, cx);
                    })
                })
            })
            .when(!is_renaming, |div| {
                div.context_menu({
                    let path_for_menu = path.clone();
                    let path_str = path_for_menu.to_string_lossy().to_string();
                    move |menu, _window, _cx| {
                        let mut menu = menu;

                        // File/Folder specific actions
                        if is_directory {
                            menu = menu
                                .menu(t!("CodeEditor.NewFileHere").to_string(), Box::new(NewFileHere { path: path_str.clone() }))
                                .menu(t!("CodeEditor.NewFolderHere").to_string(), Box::new(NewFolderHere { path: path_str.clone() }))
                                .separator();
                        }

                        // Common actions
                        menu = menu
                            .menu(t!("CodeEditor.Cut").to_string(), Box::new(CutFile))
                            .menu(t!("CodeEditor.Copy").to_string(), Box::new(CopyFile));

                        // Paste (only if we have something in clipboard)
                        if has_clipboard {
                            menu = menu.menu(t!("CodeEditor.Paste").to_string(), Box::new(PasteFile));
                        }

                        menu = menu
                            .separator()
                            .menu(t!("CodeEditor.Rename").to_string(), Box::new(RenameFile))
                            .menu(t!("CodeEditor.Delete").to_string(), Box::new(DeleteFile))
                            .separator()
                            .menu(t!("CodeEditor.CopyPath").to_string(), Box::new(CopyFilePath))
                            .menu(t!("CodeEditor.CopyRelativePath").to_string(), Box::new(CopyRelativePath))
                            .separator()
                            .menu(t!("CodeEditor.RevealInFileManager").to_string(), Box::new(RevealInFileManager));

                        menu
                    }
                })
            })
    }

    fn on_scroll_wheel(
        &mut self,
        event: &ScrollWheelEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = event.delta.pixel_delta(px(20.0));
        let current_offset = self.scroll_handle.offset();
        let new_offset = current_offset + delta;

        let viewport_height = self.get_viewport_height();
        self.set_scroll_offset_clamped(new_offset, viewport_height);
        if self.scroll_handle.offset() != current_offset {
            cx.stop_propagation();
            cx.notify();
        }
    }

    /// Set scroll offset with bounds checking to prevent out-of-bounds scrolling
    /// Uses actual measured viewport height for accurate bounds
    fn set_scroll_offset_clamped(&mut self, offset: gpui::Point<Pixels>, viewport_height: Pixels) {
        // Calculate bounds for scrolling
        let total_height = self.item_height * self.visible_entries.len() as f32;

        // Clamp scroll offset to valid range
        // Y: Can scroll from 0 (top) to -(total_height - viewport_height) (bottom)
        let max_scroll_y = px(0.0);
        let min_scroll_y = -(total_height - viewport_height).max(px(0.0));

        // X: No horizontal scrolling needed, keep at 0
        let clamped_offset = gpui::point(
            px(0.0), // No horizontal scroll
            offset.y.max(min_scroll_y).min(max_scroll_y),
        );

        self.scroll_handle.set_offset(clamped_offset);
    }

    /// Scroll to ensure a specific entry is visible
    pub fn scroll_to_entry(&mut self, entry_path: &Path, cx: &mut Context<Self>) {
        // Find the entry index in visible_entries
        let entry_index = self.visible_entries.iter().position(|&idx| {
            self.file_tree
                .get(idx)
                .map(|e| e.path == entry_path)
                .unwrap_or(false)
        });

        if let Some(visible_idx) = entry_index {
            let viewport_height = self.get_viewport_height();
            let item_position = self.item_height * visible_idx as f32;
            let current_offset = self.scroll_handle.offset();

            // Check if item is already visible
            let scroll_top = -current_offset.y;
            let scroll_bottom = scroll_top + viewport_height;
            let item_bottom = item_position + self.item_height;

            if item_position < scroll_top {
                // Item is above viewport, scroll to show it at top
                self.set_scroll_offset_clamped(
                    gpui::point(px(0.0), -item_position),
                    viewport_height,
                );
                cx.notify();
            } else if item_bottom > scroll_bottom {
                // Item is below viewport, scroll to show it at bottom
                let target_scroll = -(item_bottom - viewport_height);
                self.set_scroll_offset_clamped(
                    gpui::point(px(0.0), target_scroll),
                    viewport_height,
                );
                cx.notify();
            }
        }
    }
}

impl Focusable for FileExplorer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

/// `name` in `folder`, or `<stem> copy[ n].<ext>` there when `name` is taken: by
/// a file, or by a tab that outlived its file and would replace it when saved.
fn free_name_in(folder: &Path, name: &str, cx: &App) -> PathBuf {
    let (stem, ext) = match name.rsplit_once('.') {
        Some((stem, ext)) if !stem.is_empty() => (stem, format!(".{ext}")),
        _ => (name, String::new()),
    };
    let copies = (1..).map(|n| match n {
        1 => format!("{stem} copy{ext}"),
        n => format!("{stem} copy {n}{ext}"),
    });
    std::iter::once(name.to_string())
        .chain(copies)
        .map(|name| folder.join(name))
        .find(|path| !vfs::exists(path).unwrap_or(false) && moves::open_in(path, cx).is_none())
        .expect("some copy name is free")
}

impl Render for FileExplorer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let file_tree_empty = self.file_tree.is_empty() && self.listing.is_none();
        let focus_handle = self.focus_handle.clone();

        div()
            .key_context("FileExplorer")
            .track_focus(&focus_handle)
            .on_action(cx.listener(Self::on_cut_file))
            .on_action(cx.listener(Self::on_copy_file))
            .on_action(cx.listener(Self::on_paste_file))
            .on_action(cx.listener(Self::on_delete_file))
            .on_action(cx.listener(Self::on_rename_file))
            .on_action(cx.listener(Self::on_copy_file_path))
            .on_action(cx.listener(Self::on_copy_relative_path))
            .on_action(cx.listener(Self::on_reveal_in_file_manager))
            .on_action(cx.listener(Self::on_new_file_here))
            .on_action(cx.listener(Self::on_new_folder_here))
            .on_action(cx.listener(Self::on_cancel_rename))
            .size_full()
            .flex()
            .flex_col()
            .child(
                // Header
                div()
                    .w_full()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(cx.theme().sidebar_border)
                    .child(
                        h_flex()
                            .w_full()
                            .justify_between()
                            .child(
                                div()
                                    .text_xs()
                                    .font_medium()
                                    .tracking_wider()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(t!("CodeEditor.Explorer").to_string().to_uppercase()),
                            )
                            .child(
                                h_flex()
                                    .gap_0p5()
                                    .child(
                                        Button::new("new_file")
                                            .icon(IconName::Plus)
                                            .tooltip(t!("CodeEditor.NewFile").to_string())
                                            .ghost()
                                            .xsmall()
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.create_new_file(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("new_folder")
                                            .icon(IconName::Folder)
                                            .tooltip(t!("CodeEditor.NewFolder").to_string())
                                            .ghost()
                                            .xsmall()
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.create_new_folder(window, cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("show_hidden")
                                            .icon(if self.show_hidden {
                                                IconName::Eye
                                            } else {
                                                IconName::EyeOff
                                            })
                                            .tooltip(
                                                if self.show_hidden {
                                                    t!("CodeEditor.HideHiddenFiles")
                                                } else {
                                                    t!("CodeEditor.ShowHiddenFiles")
                                                }
                                                .to_string(),
                                            )
                                            .ghost()
                                            .xsmall()
                                            .on_click(cx.listener(|this, _, _window, cx| {
                                                this.show_hidden = !this.show_hidden;
                                                this.refresh_file_tree(cx);
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Button::new("refresh")
                                            .icon(IconName::Asterisk)
                                            .tooltip(t!("CodeEditor.Refresh").to_string())
                                            .ghost()
                                            .xsmall()
                                            .on_click(cx.listener(|this, _, _window, cx| {
                                                this.refresh_file_tree(cx);
                                            })),
                                    )
                                    .child(
                                        Button::new("open_folder")
                                            .icon(IconName::FolderOpen)
                                            .tooltip(t!("CodeEditor.OpenFolder").to_string())
                                            .ghost()
                                            .xsmall()
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                // Open current working directory as fallback
                                                if let Ok(cwd) = std::env::current_dir() {
                                                    this.open_project(cwd, window, cx);
                                                }
                                            })),
                                    ),
                            ),
                    ),
            )
            .child(
                // Scrollable content area with virtualization
                div()
                    .id("file-explorer-content")
                    .flex_1()
                    .overflow_hidden()
                    .on_scroll_wheel(cx.listener(Self::on_scroll_wheel))
                    // Clicking anywhere else in the tree cancels an active rename
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            if this.renaming_path.is_some() {
                                this.finish_rename_session(cx);
                            }
                        }),
                    )
                    .on_mouse_down(
                        gpui::MouseButton::Right,
                        cx.listener(|this, _, _, cx| {
                            if this.renaming_path.is_some() {
                                this.finish_rename_session(cx);
                            }
                        }),
                    )
                    .when(file_tree_empty, |content| {
                        content.child(
                            v_flex()
                                .size_full()
                                .items_center()
                                .justify_center()
                                .gap_3()
                                .child(
                                    Icon::new(IconName::FolderOpen)
                                        .size_8()
                                        .text_color(cx.theme().muted_foreground.opacity(0.6)),
                                )
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(t!("CodeEditor.ExplorerEmptyHint").to_string()),
                                )
                                .child(
                                    h_flex()
                                        .gap_2()
                                        .px_3()
                                        .py_1p5()
                                        .rounded_md()
                                        .border_1()
                                        .border_color(cx.theme().border)
                                        .cursor_pointer()
                                        .hover(|style| style.bg(cx.theme().list_hover))
                                        .child(
                                            Icon::new(IconName::FolderOpen)
                                                .size_4()
                                                .text_color(cx.theme().foreground),
                                        )
                                        .child(
                                            div()
                                                .text_sm()
                                                .text_color(cx.theme().foreground)
                                                .child(t!("CodeEditor.OpenFolder").to_string()),
                                        )
                                        .on_mouse_down(
                                            gpui::MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                if let Ok(cwd) = std::env::current_dir() {
                                                    this.open_project(cwd, window, cx);
                                                }
                                            }),
                                        ),
                                ),
                        )
                    })
                    .when(!file_tree_empty, |content| {
                        // Render virtualized content
                        content.child(self.render_file_tree_content(_window, cx))
                    }),
            )
            .when_some(self.project_root.clone(), |container, root| {
                container.child(
                    // Footer
                    div()
                        .w_full()
                        .px_4()
                        .py_1p5()
                        .border_t_1()
                        .border_color(cx.theme().sidebar_border)
                        .child(
                            h_flex()
                                .w_full()
                                .min_w_0()
                                .gap_1p5()
                                .child(
                                    Icon::new(IconName::FolderOpen)
                                        .size_3()
                                        .flex_none()
                                        .text_color(cx.theme().muted_foreground),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .min_w_0()
                                        .truncate()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(
                                            root.file_name()
                                                .unwrap_or_default()
                                                .to_string_lossy()
                                                .to_string(),
                                        ),
                                ),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod copy_tests;

#[cfg(test)]
mod listing_tests {
    use super::*;
    use core::prelude::v1::test;

    #[test]
    fn folders_come_first_and_only_expanded_ones_are_entered() {
        let dir = std::env::temp_dir().join(format!("explorer_{}", std::process::id()));
        std::fs::create_dir_all(dir.join("open/.hidden")).unwrap();
        std::fs::create_dir_all(dir.join("shut")).unwrap();
        std::fs::write(dir.join("a.rs"), "").unwrap();
        std::fs::write(dir.join("open/b.rs"), "").unwrap();
        std::fs::write(dir.join("shut/c.rs"), "").unwrap();

        let expanded = HashMap::from([(dir.join("open"), true)]);
        let mut tree = Vec::new();
        scan_directory(&dir, 0, &expanded, false, &mut tree);
        let names: Vec<&str> = tree.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["open", "b.rs", "shut", "a.rs"]);
        let _ = std::fs::remove_dir_all(dir);
    }
}
