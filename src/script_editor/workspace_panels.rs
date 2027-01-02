//! Dock panels for the Script Editor.

#![cfg_attr(test, expect(clippy::disallowed_methods))]

use super::ai::{AssistKind, InlineAssist, InlineAssistEvent};
use super::text_editor::{
    EditorAddCursorAbove, EditorAddCursorBelow, EditorAddNextOccurrence, EditorAiAsk,
    EditorAiDocument, EditorAiEdit, EditorAiExplain, EditorAiFix, EditorAiTests, EditorCloseBar,
    EditorCopy, EditorCopyLineDown, EditorCopyLineUp, EditorCopyPath, EditorCut, EditorDeleteLine,
    EditorFind, EditorFindNext, EditorFindPrevious, EditorFormatDocument, EditorFormatSelection,
    EditorGenerateStressFile, EditorGoToDefinition, EditorGoToLine, EditorGoToReferences,
    EditorGoToSymbol, EditorGoToWorkspaceSymbol, EditorMoveLineDown, EditorMoveLineUp, EditorPaste,
    EditorQuickFix, EditorRedo, EditorRenameSymbol, EditorReplace, EditorSave, EditorSelectAll,
    EditorServerCommand, EditorToggleFindCase, EditorToggleFindRegex, EditorToggleFindWholeWord,
    EditorToggleLineComment, EditorToggleWordWrap, EditorUndo, EditorUnfoldAll, LocationItem,
    QuickFix, TextEditor,
};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use mockaco_core::{CaseSensitivity, SearchQuery};
use mockaco_gpui::native::{EditorEvent, WgpuiEditorView};
use mockaco_gpui::EditCommand;
use rust_i18n::t;
use std::path::PathBuf;
use ui::{
    button::{Button, ButtonVariants as _},
    context_menu::ContextMenuExt as _,
    dock::{CloseTab, Panel, PanelEvent},
    h_flex,
    input::{InputEvent, InputState, TextInput},
    popup_menu::{PopupMenu, PopupMenuItem},
    v_flex, ActiveTheme, IconName, Selectable as _, Sizable as _,
};

/// The key context of the bars above the text, for Escape.
const BAR_CONTEXT: &str = "ScriptEditorBar";
/// The key context added to a panel whose file is shared with a session.
const SHARED_CONTEXT: &str = "ScriptEditorShared";

/// The editor's key bindings for the commands its menus list. Bindings in
/// the panel's context run before the text view sees the key.
pub(crate) fn bind_editor_keys(cx: &mut App) {
    let context = Some("MockacoHost");
    cx.bind_keys([
        KeyBinding::new("ctrl-f", EditorFind, context),
        KeyBinding::new("ctrl-h", EditorReplace, context),
        KeyBinding::new("f3", EditorFindNext, context),
        KeyBinding::new("shift-f3", EditorFindPrevious, context),
        KeyBinding::new("ctrl-g", EditorGoToLine, context),
        KeyBinding::new("f2", EditorRenameSymbol, context),
        KeyBinding::new("f12", EditorGoToDefinition, context),
        KeyBinding::new("shift-f12", EditorGoToReferences, context),
        KeyBinding::new("ctrl-shift-o", EditorGoToSymbol, context),
        KeyBinding::new("shift-alt-f", EditorFormatDocument, context),
        KeyBinding::new("ctrl-k ctrl-f", EditorFormatSelection, context),
        KeyBinding::new("ctrl-d", EditorAddNextOccurrence, context),
        KeyBinding::new("secondary-/", EditorToggleLineComment, context),
        KeyBinding::new("alt-up", EditorMoveLineUp, context),
        KeyBinding::new("alt-down", EditorMoveLineDown, context),
        KeyBinding::new("shift-alt-up", EditorCopyLineUp, context),
        KeyBinding::new("shift-alt-down", EditorCopyLineDown, context),
        KeyBinding::new("secondary-shift-k", EditorDeleteLine, context),
        KeyBinding::new("alt-z", EditorToggleWordWrap, context),
        KeyBinding::new("ctrl-t", EditorGoToWorkspaceSymbol, context),
        // In a shared file, undo takes back this participant's own edits only,
        // so it must not reach the view's history.
        KeyBinding::new("secondary-z", EditorUndo, Some(SHARED_CONTEXT)),
        KeyBinding::new("secondary-shift-z", EditorRedo, Some(SHARED_CONTEXT)),
        KeyBinding::new("secondary-y", EditorRedo, Some(SHARED_CONTEXT)),
        KeyBinding::new("escape", EditorCloseBar, Some(BAR_CONTEXT)),
        KeyBinding::new("alt-c", EditorToggleFindCase, Some(BAR_CONTEXT)),
        KeyBinding::new("alt-w", EditorToggleFindWholeWord, Some(BAR_CONTEXT)),
        KeyBinding::new("alt-r", EditorToggleFindRegex, Some(BAR_CONTEXT)),
    ]);
}

/// The longest file, in bytes, searched on every key and on the UI thread.
const SHORT_FILE: usize = 200_000;

/// The bar shown above the text, if any.
enum Bar {
    Find(FindBar),
    GoToLine {
        input: Entity<InputState>,
        _subscription: Subscription,
    },
    /// Rename Symbol: the new name; Enter asks the language server for the
    /// rename and applies the edit it answers with.
    Rename {
        input: Entity<InputState>,
        _subscription: Subscription,
    },
    /// Go to References / Symbol: the list lives in [`TextEditor`], this
    /// filters it. For workspace symbols the server does the matching, so
    /// the field's text is sent as the query instead.
    Locations {
        filter: Entity<InputState>,
        workspace: bool,
        _subscription: Subscription,
    },
}

struct FindBar {
    query: Entity<InputState>,
    /// Shown for Replace.
    replacement: Option<Entity<InputState>>,
    case_sensitive: bool,
    whole_word: bool,
    regex: bool,
    _subscriptions: Vec<Subscription>,
}

impl FindBar {
    fn search_query(&self, cx: &App) -> SearchQuery {
        SearchQuery::new(self.query.read(cx).value().to_string())
            .case_sensitivity(if self.case_sensitive {
                CaseSensitivity::Sensitive
            } else {
                CaseSensitivity::Insensitive
            })
            .whole_word(self.whole_word)
            .regex(self.regex)
    }
}

/// One open document as a dock tab. The document itself (text, language
/// server sync, dirty state) stays in [`TextEditor`]; this is the part the dock
/// can place, split and drag.
pub struct FilePanel {
    text_editor: WeakEntity<TextEditor>,
    path: PathBuf,
    view: Entity<WgpuiEditorView>,
    bar: Option<Bar>,
    /// The search still waiting for typing to pause.
    find_wait: Option<Task<()>>,
    /// The inline AI prompt open in this document, if any.
    assist: Option<(Entity<InlineAssist>, Subscription)>,
    /// The question for quick fixes still waiting for the server.
    fix_wait: Option<Task<()>>,
    /// The quick fix menu, and where it opens.
    fixes: Option<(Entity<PopupMenu>, Point<Pixels>, Subscription)>,
    _subscriptions: Vec<Subscription>,
}

impl FilePanel {
    pub fn new(
        text_editor: Entity<TextEditor>,
        path: PathBuf,
        view: Entity<WgpuiEditorView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut subscriptions = Vec::new();

        // The dirty marker and the name on the tab follow the document.
        subscriptions.push(cx.observe(&text_editor, |this: &mut Self, editor, cx| {
            if let Some(path) = editor.read(cx).path_of(this.document()) {
                this.path = path;
            }
            cx.notify();
        }));
        // The document is found by its view: a rename changes its path.
        let document = view.entity_id();

        // Clicking into a split group does not change that group's active tab,
        // so the focused editor is what decides the current document.
        let focus_handle = view.focus_handle(cx);
        let weak_editor = text_editor.downgrade();
        subscriptions.push(window.on_focus_in(&focus_handle, cx, move |_window, cx| {
            weak_editor
                .update(cx, |editor, cx| {
                    if let Some(path) = editor.path_of(document) {
                        editor.activate_path(&path, cx);
                        editor.set_focused(&path, true, cx);
                    }
                })
                .ok();
        }));
        let weak_editor = text_editor.downgrade();
        subscriptions.push(cx.on_focus_out(&focus_handle, window, move |_, _, _, cx| {
            weak_editor
                .update(cx, |editor, cx| {
                    if let Some(path) = editor.path_of(document) {
                        editor.set_focused(&path, false, cx);
                    }
                })
                .ok();
        }));

        // The dock drops the panel when its tab is closed, in any group.
        let weak_editor = text_editor.downgrade();
        subscriptions.push(cx.on_release(move |_this, cx| {
            weak_editor
                .update(cx, |editor, cx| editor.close_view(document, cx))
                .ok();
        }));

        // Ctrl+I in the text opens the AI prompt, Ctrl+. the quick fixes.
        subscriptions.push(cx.subscribe_in(
            &view,
            window,
            |this: &mut Self, _, event: &EditorEvent, window, cx| match event {
                EditorEvent::InlineAssistRequested => {
                    this.open_assist(AssistKind::Edit, window, cx)
                }
                EditorEvent::QuickFixRequested => this.ask_for_fixes(window, cx),
                _ => {}
            },
        ));

        Self {
            text_editor: text_editor.downgrade(),
            path,
            view,
            bar: None,
            find_wait: None,
            assist: None,
            fix_wait: None,
            fixes: None,
            _subscriptions: subscriptions,
        }
    }

    /// The view of the document this tab shows, which names it for as long as
    /// it is open.
    pub(crate) fn document(&self) -> EntityId {
        self.view.entity_id()
    }

    /// Undo or redo: the session's history for a shared file, else the view's.
    fn undo(&mut self, redo: bool, cx: &mut Context<Self>) {
        let shared = self.text_editor.upgrade().is_some_and(|editor| {
            editor.update(cx, |editor, cx| editor.shared_undo(&self.path, redo, cx))
        });
        if !shared {
            self.view.update(
                cx,
                |view, cx| {
                    if redo {
                        view.redo(cx)
                    } else {
                        view.undo(cx)
                    }
                },
            );
        }
    }

    // ---- quick fixes ---------------------------------------------------------

    /// Lists the language server's fixes at the caret; without any, opens the
    /// AI prompt.
    fn ask_for_fixes(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.text_editor.upgrade() else {
            return;
        };
        let path = self.path.clone();
        let fixes = editor.update(cx, |editor, cx| editor.quick_fixes(&path, cx));
        self.fix_wait = Some(cx.spawn_in(window, async move |this, cx| {
            let fixes = fixes.await;
            let _ = this.update_in(cx, |this, window, cx| {
                if !this.view.focus_handle(cx).is_focused(window) {
                    return;
                }
                if fixes.is_empty() {
                    this.open_assist(AssistKind::Fix, window, cx);
                } else {
                    this.show_fixes(fixes, window, cx);
                }
            });
        }));
    }

    fn show_fixes(&mut self, fixes: Vec<QuickFix>, window: &mut Window, cx: &mut Context<Self>) {
        let view = self.view.read(cx);
        let Some((left, _, bottom)) = view.byte_window_rect(view.selection_range().end) else {
            return;
        };
        let text = self.view.focus_handle(cx);
        let menu = PopupMenu::build(window, cx, |mut menu, _, _| {
            menu = menu.action_context(text);
            for fix in fixes {
                let editor = self.text_editor.clone();
                let item = PopupMenuItem::new(fix.title.clone()).on_click(move |_, _, cx| {
                    let fix = fix.clone();
                    editor
                        .update(cx, |editor, cx| editor.apply_quick_fix(fix, cx))
                        .ok();
                });
                menu = menu.item(item);
            }
            menu.separator().menu(
                t!("CodeEditor.FixWithAi").to_string(),
                Box::new(EditorAiFix),
            )
        });
        let closed = cx.subscribe(&menu, |this, _, _: &DismissEvent, cx| {
            this.fixes = None;
            cx.notify();
        });
        menu.focus_handle(cx).focus(window, cx);
        self.fixes = Some((menu, point(px(left), px(bottom)), closed));
        cx.notify();
    }

    // ---- AI ------------------------------------------------------------------

    /// Opens the inline prompt over the selection (or caret line), replacing
    /// any prompt already open. Does nothing during an inline review.
    fn open_assist(&mut self, kind: AssistKind, window: &mut Window, cx: &mut Context<Self>) {
        if self.view.read(cx).is_reviewing() {
            return;
        }
        if let Some((assist, _)) = self.assist.take() {
            assist.update(cx, |assist, cx| assist.close(cx));
        }
        let assist =
            InlineAssist::open(self.view.clone(), self.path.clone(), kind, None, window, cx);
        let subscription =
            cx.subscribe(
                &assist,
                |this, _, event: &InlineAssistEvent, cx| match event {
                    InlineAssistEvent::Closed => {
                        this.assist = None;
                        cx.notify();
                    }
                },
            );
        self.assist = Some((assist, subscription));
        cx.notify();
    }

    fn file_name(&self) -> String {
        self.path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("Untitled")
            .to_owned()
    }

    fn is_modified(&self, cx: &App) -> bool {
        self.text_editor
            .upgrade()
            .is_some_and(|editor| editor.read(cx).is_modified(&self.path))
    }

    /// Runs `f` on the text editor with this panel's path.
    fn with_editor(
        &self,
        cx: &mut Context<Self>,
        f: impl FnOnce(&mut TextEditor, &std::path::Path, &mut Context<TextEditor>),
    ) {
        if let Some(editor) = self.text_editor.upgrade() {
            let path = self.path.clone();
            editor.update(cx, |editor, cx| f(editor, &path, cx));
        }
    }

    // ---- find / replace ------------------------------------------------------

    /// Opens the find bar (with a replace field when `replace`), seeded with
    /// the selected text when it is on one line, and searches.
    fn open_find(&mut self, replace: bool, window: &mut Window, cx: &mut Context<Self>) {
        let selected = self.selected_text(cx);
        if let Some(Bar::Find(find)) = &mut self.bar {
            if let Some(text) = selected {
                find.query
                    .update(cx, |input, cx| input.set_value(text, window, cx));
            }
            if replace && find.replacement.is_none() {
                let (input, subscription) = self.replacement_input(window, cx);
                if let Some(Bar::Find(find)) = &mut self.bar {
                    find.replacement = Some(input);
                    find._subscriptions.push(subscription);
                }
            }
            if let Some(Bar::Find(find)) = &self.bar {
                let query = find.query.clone();
                query.update(cx, |input, cx| input.focus(window, cx));
            }
            self.search(cx);
            cx.notify();
            return;
        }

        let query = cx.new(|cx| {
            let mut input =
                InputState::new(window, cx).placeholder(t!("CodeEditor.FindLabel").to_string());
            if let Some(text) = &selected {
                input.set_value(text.clone(), window, cx);
            }
            input.focus(window, cx);
            input
        });
        let mut subscriptions = vec![cx.subscribe_in(
            &query,
            window,
            |this: &mut Self, _, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => this.search_typed(cx),
                InputEvent::PressEnter { secondary } => this.step(!secondary, cx),
                _ => {}
            },
        )];
        let replacement = replace.then(|| {
            let (input, subscription) = self.replacement_input(window, cx);
            subscriptions.push(subscription);
            input
        });
        self.bar = Some(Bar::Find(FindBar {
            query,
            replacement,
            case_sensitive: false,
            whole_word: false,
            regex: false,
            _subscriptions: subscriptions,
        }));
        self.search(cx);
        cx.notify();
    }

    fn replacement_input(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (Entity<InputState>, Subscription) {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("CodeEditor.ReplaceLabel").to_string())
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, _, event: &InputEvent, _window, cx| {
                if let InputEvent::PressEnter { secondary } = event {
                    if *secondary {
                        this.replace_all(cx);
                    } else {
                        this.replace_current(cx);
                    }
                }
            },
        );
        (input, subscription)
    }

    /// The selection's text, when it is non-empty and on one line.
    fn selected_text(&self, cx: &App) -> Option<String> {
        let view = self.view.read(cx);
        let range = view
            .surface
            .editor()
            .selections()
            .primary()?
            .ordered_range();
        if range.is_empty() || range.len() > 512 {
            return None;
        }
        let text = view.surface.document().text().slice(range).into_owned();
        (!text.contains('\n')).then_some(text)
    }

    fn find_query(&self, cx: &App) -> Option<SearchQuery> {
        match &self.bar {
            Some(Bar::Find(find)) => Some(find.search_query(cx)),
            _ => None,
        }
    }

    /// Searches as the query is typed: at once in a short file, once typing
    /// pauses in a long one.
    fn search_typed(&mut self, cx: &mut Context<Self>) {
        let length = self.view.read(cx).surface.document().text().len_bytes();
        if length <= SHORT_FILE {
            self.search(cx);
        } else {
            self.find_wait = Some(ui_common::after_pause(
                ui_common::TYPING_PAUSE,
                cx,
                Self::search,
            ));
        }
    }

    /// Runs a search still waiting, so that what follows uses what was typed.
    /// (The view does the same for one still running in the background.)
    fn search_pending(&mut self, cx: &mut Context<Self>) {
        if self.find_wait.take().is_some() {
            if let Some(query) = self.find_query(cx) {
                self.view.update(cx, |view, cx| view.find_query(query, cx));
                cx.notify();
            }
        }
    }

    /// Searches for what the bar says: off the UI thread in a long file.
    fn search(&mut self, cx: &mut Context<Self>) {
        self.find_wait = None;
        if let Some(query) = self.find_query(cx) {
            let long = self.view.read(cx).surface.document().text().len_bytes() > SHORT_FILE;
            self.view.update(cx, |view, cx| {
                if long {
                    view.find_query_in_background(query, cx);
                } else {
                    view.find_query(query, cx);
                }
            });
            cx.notify();
        }
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.search_pending(cx);
        self.view.update(cx, |view, cx| {
            if forward {
                view.find_next(cx)
            } else {
                view.find_previous(cx)
            }
        });
        cx.notify();
    }

    fn replacement(&self, cx: &App) -> Option<String> {
        match &self.bar {
            Some(Bar::Find(FindBar {
                replacement: Some(input),
                ..
            })) => Some(input.read(cx).value().to_string()),
            _ => None,
        }
    }

    fn replace_current(&mut self, cx: &mut Context<Self>) {
        self.search_pending(cx);
        if let Some(replacement) = self.replacement(cx) {
            self.view
                .update(cx, |view, cx| view.replace_current(&replacement, cx));
            cx.notify();
        }
    }

    fn replace_all(&mut self, cx: &mut Context<Self>) {
        self.search_pending(cx);
        if let Some(replacement) = self.replacement(cx) {
            self.view
                .update(cx, |view, cx| view.replace_all(&replacement, cx));
            cx.notify();
        }
    }

    /// Flips one of the find bar's switches and searches again.
    /// A command on the text, from its key or the menus.
    fn run(&mut self, command: EditCommand, cx: &mut Context<Self>) {
        self.view
            .update(cx, |view, cx| view.run_command(command, cx));
    }

    fn toggle_find(&mut self, switch: fn(&mut FindBar) -> &mut bool, cx: &mut Context<Self>) {
        if let Some(Bar::Find(find)) = &mut self.bar {
            let value = switch(find);
            *value = !*value;
            self.search(cx);
        }
    }

    /// Closes whichever bar is open and returns to the text.
    fn close_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match self.bar.take() {
            Some(Bar::Find(_)) => self.view.update(cx, |view, cx| view.clear_find(cx)),
            Some(Bar::Locations { .. }) => {
                self.with_editor(cx, |editor, _, cx| editor.clear_locations(cx))
            }
            _ => {}
        }
        let focus = self.view.focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    // ---- go to ---------------------------------------------------------------

    fn open_go_to_line(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            let input = InputState::new(window, cx)
                .placeholder(t!("CodeEditor.LinePlaceholder").to_string());
            input.focus(window, cx);
            input
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, input, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    let value = input.read(cx).value();
                    if let Some((line, column)) = parse_line_column(&value) {
                        this.view.update(cx, |view, cx| {
                            view.go_to(line.saturating_sub(1), column.saturating_sub(1), cx)
                        });
                        this.close_bar(window, cx);
                    }
                }
            },
        );
        self.close_other_bar(cx);
        self.bar = Some(Bar::GoToLine {
            input,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// Asks for the new name of the symbol under the caret and renames it.
    fn open_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| {
            let input =
                InputState::new(window, cx).placeholder(t!("CodeEditor.NewName").to_string());
            input.focus(window, cx);
            input
        });
        let subscription = cx.subscribe_in(
            &input,
            window,
            |this: &mut Self, input, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    let name = input.read(cx).value().trim().to_string();
                    if !name.is_empty() {
                        this.with_editor(cx, |editor, path, cx| {
                            editor.rename_symbol(path, name.clone(), cx)
                        });
                        this.close_bar(window, cx);
                    }
                }
            },
        );
        self.close_other_bar(cx);
        self.bar = Some(Bar::Rename {
            input,
            _subscription: subscription,
        });
        cx.notify();
    }

    /// Asks for references or symbols and shows the filterable list.
    fn open_locations(
        &mut self,
        request: fn(&mut TextEditor, &std::path::Path, &mut Context<TextEditor>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_location_bar(false, None, window, cx);
        self.with_editor(cx, request);
        cx.notify();
    }

    /// Searches the workspace's symbols, starting from the selected text.
    fn open_workspace_symbols(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let seed = self.selected_text(cx).unwrap_or_default();
        self.open_location_bar(true, Some(seed.clone()), window, cx);
        self.with_editor(cx, |editor, path, cx| {
            editor.workspace_symbols(path, &seed, cx)
        });
        cx.notify();
    }

    fn open_location_bar(
        &mut self,
        workspace: bool,
        seed: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_other_bar(cx);
        let filter = cx.new(|cx| {
            let placeholder = if workspace {
                t!("CodeEditor.SymbolName").to_string()
            } else {
                t!("CodeEditor.Filter").to_string()
            };
            let mut input = InputState::new(window, cx).placeholder(placeholder);
            if let Some(seed) = seed {
                input.set_value(seed, window, cx);
            }
            input.focus(window, cx);
            input
        });
        let subscription = cx.subscribe_in(
            &filter,
            window,
            move |this: &mut Self, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change if workspace => {
                    let query = input.read(cx).value().to_string();
                    this.with_editor(cx, |editor, path, cx| {
                        editor.workspace_symbols(path, &query, cx)
                    });
                    cx.notify();
                }
                InputEvent::Change => cx.notify(),
                InputEvent::PressEnter { .. } => {
                    if let Some(item) = this.filtered_locations(cx).into_iter().next() {
                        this.open_location(item, window, cx);
                    }
                }
                _ => {}
            },
        );
        self.bar = Some(Bar::Locations {
            filter,
            workspace,
            _subscription: subscription,
        });
    }

    /// Clears what the bar being replaced left behind.
    fn close_other_bar(&mut self, cx: &mut Context<Self>) {
        match self.bar.take() {
            Some(Bar::Find(_)) => self.view.update(cx, |view, cx| view.clear_find(cx)),
            Some(Bar::Locations { .. }) => {
                self.with_editor(cx, |editor, _, cx| editor.clear_locations(cx))
            }
            _ => {}
        }
    }

    /// The listed places matching the filter, when this panel asked for them.
    fn filtered_locations(&self, cx: &App) -> Vec<LocationItem> {
        let Some(Bar::Locations {
            filter, workspace, ..
        }) = &self.bar
        else {
            return Vec::new();
        };
        // The server already matched workspace symbols, fuzzily.
        let filter = if *workspace {
            String::new()
        } else {
            filter.read(cx).value().to_lowercase()
        };
        let Some(editor) = self.text_editor.upgrade() else {
            return Vec::new();
        };
        let editor = editor.read(cx);
        let Some(list) = editor.locations().filter(|list| list.origin == self.path) else {
            return Vec::new();
        };
        list.items
            .iter()
            .flatten()
            .filter(|item| {
                filter.is_empty()
                    || item.label.to_lowercase().contains(&filter)
                    || item.detail.to_lowercase().contains(&filter)
            })
            .cloned()
            .collect()
    }

    fn open_location(&mut self, item: LocationItem, window: &mut Window, cx: &mut Context<Self>) {
        self.close_bar(window, cx);
        self.with_editor(cx, |editor, _, cx| editor.open_location(&item, cx));
    }

    // ---- rendering -------------------------------------------------------------

    fn render_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let bar = self.bar.as_ref()?;
        let theme = cx.theme();
        let frame = v_flex()
            .key_context(BAR_CONTEXT)
            .w_full()
            .gap_1()
            .px_2()
            .py_1()
            .bg(theme.sidebar)
            .border_b_1()
            .border_color(theme.border);
        let muted = theme.muted_foreground;
        let element = match bar {
            Bar::Find(find) => {
                let invalid = find.search_query(cx).error().is_some();
                let status = match self.view.read(cx).find_status() {
                    _ if invalid => t!("CodeEditor.InvalidExpression").to_string(),
                    Some((_, 0)) => t!("CodeEditor.NoResults").to_string(),
                    Some((Some(current), total)) => {
                        t!("CodeEditor.MatchOf", current = current + 1, total = total).to_string()
                    }
                    Some((None, total)) => t!("CodeEditor.MatchesFound", total = total).to_string(),
                    None => String::new(),
                };
                let find_row = h_flex()
                    .gap_1()
                    .items_center()
                    .child(div().flex_1().child(TextInput::new(&find.query).small()))
                    .child(
                        Button::new("find-case")
                            .label("Aa")
                            .ghost()
                            .xsmall()
                            .selected(find.case_sensitive)
                            .tooltip(t!("CodeEditor.MatchCase").to_string())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_find(|find| &mut find.case_sensitive, cx)
                            })),
                    )
                    .child(
                        Button::new("find-whole-word")
                            .label("ab")
                            .ghost()
                            .xsmall()
                            .selected(find.whole_word)
                            .tooltip(t!("CodeEditor.MatchWholeWord").to_string())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_find(|find| &mut find.whole_word, cx)
                            })),
                    )
                    .child(
                        Button::new("find-regex")
                            .label(".*")
                            .ghost()
                            .xsmall()
                            .selected(find.regex)
                            .tooltip(t!("CodeEditor.UseRegex").to_string())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_find(|find| &mut find.regex, cx)
                            })),
                    )
                    .child(
                        div()
                            .min_w(px(64.))
                            .text_xs()
                            .text_color(muted)
                            .child(status),
                    )
                    .child(
                        Button::new("find-previous")
                            .icon(IconName::ArrowUp)
                            .ghost()
                            .xsmall()
                            .tooltip(t!("CodeEditor.PreviousMatch").to_string())
                            .on_click(cx.listener(|this, _, _, cx| this.step(false, cx))),
                    )
                    .child(
                        Button::new("find-next")
                            .icon(IconName::ArrowDown)
                            .ghost()
                            .xsmall()
                            .tooltip(t!("CodeEditor.NextMatch").to_string())
                            .on_click(cx.listener(|this, _, _, cx| this.step(true, cx))),
                    )
                    .child(
                        Button::new("find-close")
                            .icon(IconName::Close)
                            .ghost()
                            .xsmall()
                            .tooltip(t!("CodeEditor.CloseEscape").to_string())
                            .on_click(
                                cx.listener(|this, _, window, cx| this.close_bar(window, cx)),
                            ),
                    );
                let replace_row = find.replacement.as_ref().map(|input| {
                    h_flex()
                        .gap_1()
                        .items_center()
                        .child(div().flex_1().child(TextInput::new(input).small()))
                        .child(
                            Button::new("replace-one")
                                .label(t!("CodeEditor.ReplaceLabel").to_string())
                                .ghost()
                                .xsmall()
                                .on_click(cx.listener(|this, _, _, cx| this.replace_current(cx))),
                        )
                        .child(
                            Button::new("replace-all")
                                .label(t!("CodeEditor.ReplaceAll").to_string())
                                .ghost()
                                .xsmall()
                                .on_click(cx.listener(|this, _, _, cx| this.replace_all(cx))),
                        )
                });
                frame.child(find_row).children(replace_row)
            }
            Bar::GoToLine { input, .. } => frame.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("CodeEditor.GoToLine").to_string()),
                    )
                    .child(div().flex_1().child(TextInput::new(input).small())),
            ),
            Bar::Rename { input, .. } => frame.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(t!("CodeEditor.RenameSymbol").to_string()),
                    )
                    .child(div().flex_1().child(TextInput::new(input).small())),
            ),
            Bar::Locations { filter, .. } => {
                let list = self
                    .text_editor
                    .upgrade()
                    .and_then(|editor| editor.read(cx).locations().cloned())
                    .filter(|list| list.origin == self.path);
                let title = list
                    .as_ref()
                    .map(|list| location_title(&list.title))
                    .unwrap_or_default();
                let note = match &list {
                    Some(list) if list.message.is_some() => {
                        list.message.as_ref().map(|message| location_note(message))
                    }
                    Some(list) if list.items.is_none() => {
                        Some(t!("CodeEditor.AskingServer").to_string().into())
                    }
                    Some(list) if list.items.as_ref().is_some_and(Vec::is_empty) => {
                        Some(t!("CodeEditor.NothingFound").to_string().into())
                    }
                    _ => None,
                };
                let items = self.filtered_locations(cx);
                let foreground = cx.theme().foreground;
                let hover = cx.theme().list_hover;
                let rows = items.into_iter().enumerate().map(|(index, item)| {
                    let label = item.label.clone();
                    let detail = item.detail.clone();
                    h_flex()
                        .id(("location", index))
                        .w_full()
                        .gap_2()
                        .px_1()
                        .rounded_sm()
                        .cursor_pointer()
                        .hover(move |style| style.bg(hover))
                        .child(
                            div()
                                .text_xs()
                                .text_color(foreground)
                                .whitespace_nowrap()
                                .child(label),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .child(detail),
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_location(item.clone(), window, cx)
                        }))
                });
                frame
                    .child(
                        h_flex()
                            .gap_2()
                            .items_center()
                            .child(div().text_xs().text_color(muted).child(title))
                            .child(div().flex_1().child(TextInput::new(filter).small()))
                            .child(
                                Button::new("locations-close")
                                    .icon(IconName::Close)
                                    .ghost()
                                    .xsmall()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.close_bar(window, cx)
                                    })),
                            ),
                    )
                    .when_some(note, |frame, note| {
                        frame.child(div().text_xs().text_color(muted).child(note))
                    })
                    .child(
                        v_flex()
                            .id("locations")
                            .max_h(px(240.))
                            .overflow_y_scroll()
                            .children(rows),
                    )
            }
        };
        Some(element.into_any_element())
    }
}

/// The heading of a list of places, from the title `TextEditor` files it under.
fn location_title(title: &str) -> SharedString {
    match title {
        "References" => t!("CodeEditor.LocationsReferences").to_string().into(),
        "Symbols" => t!("CodeEditor.LocationsSymbols").to_string().into(),
        "Workspace Symbols" => t!("CodeEditor.LocationsWorkspaceSymbols")
            .to_string()
            .into(),
        other => other.to_owned().into(),
    }
}

/// Why a list of places is empty, as `TextEditor` words it.
fn location_note(note: &str) -> SharedString {
    let key = match note {
        "The file is not open" => "CodeEditor.NoteNotOpen",
        "No language server for this file" => "CodeEditor.NoteNoServer",
        "The language server is not ready" => "CodeEditor.NoteServerNotReady",
        "No caret" => "CodeEditor.NoteNoCaret",
        "The language server did not take the request" => "CodeEditor.NoteRequestRefused",
        "Type a name to search the workspace" => "CodeEditor.NoteTypeName",
        other => return other.to_owned().into(),
    };
    t!(key).to_string().into()
}

/// `line` or `line:column` (1-based; a missing column is 1).
fn parse_line_column(text: &str) -> Option<(usize, usize)> {
    let mut parts = text.trim().splitn(2, [':', ',']);
    let line = parts.next()?.trim().parse::<usize>().ok()?;
    let column = match parts.next() {
        Some(column) => column.trim().parse::<usize>().ok()?,
        None => 1,
    };
    Some((line.max(1), column.max(1)))
}

impl EventEmitter<PanelEvent> for FilePanel {}

impl Render for FilePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bar = self.render_bar(cx);
        let shared = self
            .text_editor
            .upgrade()
            .is_some_and(|editor| editor.read(cx).is_shared(&self.path, cx));
        v_flex()
            .id("editor-context-area")
            .size_full()
            .bg(cx.theme().background)
            .key_context(if shared {
                "MockacoHost ScriptEditorShared"
            } else {
                "MockacoHost"
            })
            .on_action(cx.listener(|this, _: &EditorUndo, _, cx| this.undo(false, cx)))
            .on_action(cx.listener(|this, _: &EditorRedo, _, cx| this.undo(true, cx)))
            .on_action(cx.listener(|this, _: &EditorCut, _, cx| {
                this.view.update(cx, |view, cx| view.cut(cx))
            }))
            .on_action(cx.listener(|this, _: &EditorCopy, _, cx| {
                this.view.update(cx, |view, cx| view.copy(cx))
            }))
            .on_action(cx.listener(|this, _: &EditorPaste, _, cx| {
                this.view.update(cx, |view, cx| view.paste(cx))
            }))
            .on_action(cx.listener(|this, _: &EditorSelectAll, _, cx| {
                this.view.update(cx, |view, cx| view.select_all(cx))
            }))
            .on_action(cx.listener(|this, _: &EditorUnfoldAll, _, cx| {
                this.view.update(cx, |view, cx| view.unfold_all(cx))
            }))
            .on_action(cx.listener(|this, _: &EditorToggleLineComment, _, cx| {
                this.run(EditCommand::ToggleLineComment, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorMoveLineUp, _, cx| {
                this.run(EditCommand::MoveLineUp, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorMoveLineDown, _, cx| {
                this.run(EditCommand::MoveLineDown, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorCopyLineUp, _, cx| {
                this.run(EditCommand::CopyLineUp, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorCopyLineDown, _, cx| {
                this.run(EditCommand::CopyLineDown, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorDeleteLine, _, cx| {
                this.run(EditCommand::DeleteLine, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorToggleWordWrap, _, cx| {
                if let Some(editor) = this.text_editor.upgrade() {
                    editor.update(cx, |editor, cx| editor.toggle_word_wrap(cx));
                }
            }))
            .on_action(cx.listener(|this, _: &EditorSave, _, cx| {
                this.with_editor(cx, |editor, path, cx| {
                    editor.save_path(path, cx);
                });
            }))
            .on_action(cx.listener(|this, _: &EditorCopyPath, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(
                    this.path.to_string_lossy().into_owned(),
                ));
            }))
            .on_action(
                cx.listener(|this, _: &EditorFind, window, cx| this.open_find(false, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &EditorReplace, window, cx| this.open_find(true, window, cx)),
            )
            .on_action(
                cx.listener(|this, _: &EditorFindNext, window, cx| match this.bar {
                    Some(Bar::Find(_)) => this.step(true, cx),
                    _ => this.open_find(false, window, cx),
                }),
            )
            .on_action(
                cx.listener(|this, _: &EditorFindPrevious, window, cx| match this.bar {
                    Some(Bar::Find(_)) => this.step(false, cx),
                    _ => this.open_find(false, window, cx),
                }),
            )
            .on_action(
                cx.listener(|this, _: &EditorCloseBar, window, cx| this.close_bar(window, cx)),
            )
            .on_action(cx.listener(|this, _: &EditorFormatDocument, _, cx| {
                this.with_editor(cx, |editor, path, cx| editor.format_document(path, cx))
            }))
            .on_action(cx.listener(|this, _: &EditorFormatSelection, _, cx| {
                this.with_editor(cx, |editor, path, cx| editor.format_selection(path, cx))
            }))
            .on_action(cx.listener(|this, _: &EditorAddNextOccurrence, _, cx| {
                this.view
                    .update(cx, |view, cx| view.add_next_occurrence(cx));
            }))
            .on_action(
                cx.listener(|this, _: &EditorQuickFix, window, cx| this.ask_for_fixes(window, cx)),
            )
            .on_action(cx.listener(|this, _: &EditorAiEdit, window, cx| {
                this.open_assist(AssistKind::Edit, window, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorAiFix, window, cx| {
                this.open_assist(AssistKind::Fix, window, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorAiAsk, window, cx| {
                this.open_assist(AssistKind::Ask, window, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorAiExplain, window, cx| {
                this.open_assist(AssistKind::Explain, window, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorAiDocument, window, cx| {
                this.open_assist(AssistKind::Document, window, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorAiTests, window, cx| {
                this.open_assist(AssistKind::Tests, window, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorToggleFindCase, _, cx| {
                this.toggle_find(|find| &mut find.case_sensitive, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorToggleFindWholeWord, _, cx| {
                this.toggle_find(|find| &mut find.whole_word, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorToggleFindRegex, _, cx| {
                this.toggle_find(|find| &mut find.regex, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorAddCursorAbove, _, cx| {
                this.view.update(cx, |view, cx| view.add_cursor(true, cx))
            }))
            .on_action(cx.listener(|this, _: &EditorAddCursorBelow, _, cx| {
                this.view.update(cx, |view, cx| view.add_cursor(false, cx))
            }))
            .on_action(
                cx.listener(|this, _: &EditorGoToLine, window, cx| {
                    this.open_go_to_line(window, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &EditorGoToDefinition, _, cx| {
                this.with_editor(cx, |editor, path, cx| editor.go_to_definition(path, cx))
            }))
            .on_action(cx.listener(|this, _: &EditorGoToReferences, window, cx| {
                this.open_locations(TextEditor::find_references, window, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorGoToSymbol, window, cx| {
                this.open_locations(TextEditor::document_symbols, window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &EditorGoToWorkspaceSymbol, window, cx| {
                    this.open_workspace_symbols(window, cx)
                }),
            )
            .on_action(
                cx.listener(|this, _: &EditorRenameSymbol, window, cx| {
                    this.open_rename(window, cx)
                }),
            )
            .on_action(cx.listener(|this, action: &EditorServerCommand, _, cx| {
                let id = action.id.clone();
                this.with_editor(cx, |editor, path, cx| {
                    editor.run_language_command(path, &id, cx)
                })
            }))
            .on_action(
                cx.listener(|this, _: &EditorGenerateStressFile, window, cx| {
                    if let Some(editor) = this.text_editor.upgrade() {
                        editor.update(cx, |editor, cx| editor.generate_stress_file(window, cx));
                    }
                }),
            )
            .children(bar)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .children(ui_common::code_background::layer(cx))
                    .map(|this| {
                        // Nothing to edit until the file has been read.
                        let loading = self
                            .text_editor
                            .upgrade()
                            .is_some_and(|editor| editor.read(cx).is_loading(&self.path));
                        if loading {
                            this.child(
                                div()
                                    .p_4()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(t!("CodeEditor.LoadingEllipsis").to_string()),
                            )
                        } else {
                            this.child(self.view.clone())
                        }
                    })
                    .when(shared, |this| {
                        this.child(super::remote_carets::layer(
                            self.text_editor.clone(),
                            self.path.clone(),
                            self.view.clone(),
                        ))
                    }),
            )
            .children(self.fixes.as_ref().map(|(menu, at, _)| {
                deferred(
                    anchored()
                        .snap_to_window_with_margin(px(8.0))
                        .position(*at)
                        .child(menu.clone()),
                )
            }))
            .context_menu(move |menu, _window, _cx| {
                menu.menu(t!("CodeEditor.Undo").to_string(), Box::new(EditorUndo))
                    .menu(t!("CodeEditor.Redo").to_string(), Box::new(EditorRedo))
                    .separator()
                    .menu(t!("CodeEditor.Cut").to_string(), Box::new(EditorCut))
                    .menu(t!("CodeEditor.Copy").to_string(), Box::new(EditorCopy))
                    .menu(t!("CodeEditor.Paste").to_string(), Box::new(EditorPaste))
                    .separator()
                    .menu(
                        t!("CodeEditor.QuickFix").to_string(),
                        Box::new(EditorQuickFix),
                    )
                    .menu(
                        t!("CodeEditor.EditWithAi").to_string(),
                        Box::new(EditorAiEdit),
                    )
                    .menu(
                        t!("CodeEditor.FixWithAi").to_string(),
                        Box::new(EditorAiFix),
                    )
                    .menu(t!("CodeEditor.AskAi").to_string(), Box::new(EditorAiAsk))
                    .menu(
                        t!("CodeEditor.ExplainWithAi").to_string(),
                        Box::new(EditorAiExplain),
                    )
                    .menu(
                        t!("CodeEditor.DocumentWithAi").to_string(),
                        Box::new(EditorAiDocument),
                    )
                    .menu(
                        t!("CodeEditor.WriteTestsWithAi").to_string(),
                        Box::new(EditorAiTests),
                    )
                    .separator()
                    .menu(
                        t!("CodeEditor.GoToDefinition").to_string(),
                        Box::new(EditorGoToDefinition),
                    )
                    .menu(
                        t!("CodeEditor.GoToReferences").to_string(),
                        Box::new(EditorGoToReferences),
                    )
                    .menu(
                        t!("CodeEditor.FormatDocument").to_string(),
                        Box::new(EditorFormatDocument),
                    )
                    .menu(
                        t!("CodeEditor.FormatSelection").to_string(),
                        Box::new(EditorFormatSelection),
                    )
                    .separator()
                    .menu(
                        t!("CodeEditor.SelectAll").to_string(),
                        Box::new(EditorSelectAll),
                    )
                    .menu(
                        t!("CodeEditor.UnfoldAll").to_string(),
                        Box::new(EditorUnfoldAll),
                    )
                    .separator()
                    .menu(t!("CodeEditor.SaveLabel").to_string(), Box::new(EditorSave))
                    .menu(
                        t!("CodeEditor.CopyFilePath").to_string(),
                        Box::new(EditorCopyPath),
                    )
            })
    }
}

impl Focusable for FilePanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.view.focus_handle(cx)
    }
}

impl Panel for FilePanel {
    fn panel_name(&self) -> &'static str {
        "Script File"
    }

    fn tab_name(&self, _cx: &App) -> Option<SharedString> {
        Some(self.file_name().into())
    }

    fn tab_icon(&self, _cx: &App) -> Option<IconName> {
        Some(IconName::Code)
    }

    fn tab_unsaved(&self, cx: &App) -> bool {
        self.is_modified(cx)
    }

    fn can_save_tab(&self, _cx: &App) -> bool {
        true
    }

    fn save_tab(&mut self, _window: &mut Window, cx: &mut App) -> ui::dock::SaveTab {
        let document = self.document();
        let saved = self.text_editor.update(cx, |editor, cx| {
            let paths: Vec<_> = editor.path_of(document).into_iter().collect();
            editor.save_paths(&paths, cx)
        });
        // Without its editor there is nothing to write it.
        Task::ready(saved.unwrap_or_else(|error| Err(error.to_string())))
    }

    fn panel_file_path(&self, _cx: &App) -> Option<PathBuf> {
        Some(self.path.clone())
    }

    fn title(&self, _window: &Window, _cx: &App) -> AnyElement {
        self.file_name().into_any_element()
    }

    fn confirm_close(&mut self, close: CloseTab, window: &mut Window, cx: &mut App) -> bool {
        let text_editor = self.text_editor.clone();
        let document = self.document();
        // By its view: a rename while the question is open changes the path.
        let save = move |cx: &mut App| {
            text_editor
                .update(cx, |editor, cx| {
                    editor
                        .path_of(document)
                        .is_none_or(|path| editor.save_path(&path, cx))
                })
                .unwrap_or(true)
        };
        super::close_prompt::ask(self.file_name(), save, close, window, cx);
        true
    }

    // The document goes with its tab at once, even while something still
    // holds the panel.
    fn on_removed(&mut self, _window: &mut Window, cx: &mut App) {
        let document = self.document();
        self.text_editor
            .update(cx, |editor, cx| editor.close_view(document, cx))
            .ok();
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }

    fn set_active(&mut self, active: bool, _window: &mut Window, cx: &mut App) {
        if !active {
            return;
        }
        let path = self.path.clone();
        self.text_editor
            .update(cx, |editor, cx| editor.activate_path(&path, cx))
            .ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui::*` brings a `test` attribute that would shadow the built-in one.
    use core::prelude::v1::test;

    #[test]
    fn go_to_line_reads_line_and_column() {
        assert_eq!(parse_line_column("12"), Some((12, 1)));
        assert_eq!(parse_line_column(" 3:7 "), Some((3, 7)));
        assert_eq!(parse_line_column("3,7"), Some((3, 7)));
        assert_eq!(parse_line_column("0"), Some((1, 1)));
        assert_eq!(parse_line_column("x"), None);
        assert_eq!(parse_line_column("4:"), None);
    }

    /// The menus' commands as the keys reach them: Ctrl+F finds and Enter
    /// steps, Alt+W and Alt+R switch to whole words and regular
    /// expressions, Escape closes the bar, Ctrl+D selects occurrences,
    /// Ctrl+G moves the caret, Add Cursor adds one, and the symbol lists
    /// open.
    #[gpui::test]
    fn find_go_to_line_and_add_cursor_through_the_panel(cx: &mut TestAppContext) {
        // An editor claims the chat tools' global open-handler slot.
        let _guard = crate::script_editor::ai::tools::lock_tests();
        cx.update(|cx| {
            ui::init(cx);
            bind_editor_keys(cx);
        });
        let path =
            std::env::temp_dir().join(format!("pulsar_script_panel_{}.rs", std::process::id()));
        std::fs::write(&path, "fn a() {}\nfn b() { a(); a(); }\n").unwrap();
        let panel_path = path.clone();
        // As in the editor: the window's root is `ui::Root` (inputs paint
        // through it), and the script editor holds the text editor, which
        // the panel only refers to.
        let slot = std::rc::Rc::new(std::cell::RefCell::new(None));
        let created = slot.clone();
        let (_root, cx) = cx.add_window_view(move |window, cx| {
            let editor = cx.new(|cx| TextEditor::new(window, cx));
            editor.update(cx, |editor, cx| {
                editor.open_file(panel_path.clone(), window, cx)
            });
            let view = editor.read(cx).view_for(&panel_path).unwrap();
            let panel = cx.new(|cx| FilePanel::new(editor.clone(), panel_path, view, window, cx));
            *created.borrow_mut() = Some((editor, panel.clone()));
            ui::Root::new(panel.into(), window, cx)
        });
        let (_editor, panel) = slot.borrow_mut().take().expect("the panel was created");
        let view = panel.read_with(cx, |panel, _| panel.view.clone());
        cx.update(|window, app| {
            let handle = view.focus_handle(app);
            window.focus(&handle, app);
        });
        cx.run_until_parked();
        let status = |cx: &mut VisualTestContext| view.read_with(cx, |view, _| view.find_status());
        let caret = |cx: &mut VisualTestContext| {
            view.read_with(cx, |view, _| {
                view.surface
                    .editor()
                    .selections()
                    .selections()
                    .iter()
                    .map(|selection| selection.cursor())
                    .collect::<Vec<_>>()
            })
        };

        // The test platform delivers a typed character to a text input twice
        // (key down and simulated IME) and turns Enter into a newline, which
        // the desktop platforms do not. So the bars' fields are filled, and
        // their Enter raised, as the input does; the shortcuts go through
        // the keys.
        let bar_input = |cx: &mut VisualTestContext| {
            panel.read_with(cx, |panel, _| match &panel.bar {
                Some(Bar::Find(find)) => find.query.clone(),
                Some(Bar::GoToLine { input, .. }) => input.clone(),
                Some(Bar::Rename { input, .. }) => input.clone(),
                Some(Bar::Locations { filter, .. }) => filter.clone(),
                None => panic!("no bar is open"),
            })
        };
        let type_into_bar = |cx: &mut VisualTestContext, text: &str| {
            let input = bar_input(cx);
            let text = text.to_owned();
            cx.update(|window, app| {
                input.update(app, |input, cx| input.set_value(text, window, cx));
            });
            cx.run_until_parked();
        };
        let press_enter = |cx: &mut VisualTestContext| {
            let input = bar_input(cx);
            cx.update(|_, app| {
                input.update(app, |_, cx| {
                    cx.emit(InputEvent::PressEnter { secondary: false })
                });
            });
            cx.run_until_parked();
        };

        cx.simulate_keystrokes("ctrl-f");
        type_into_bar(cx, "a(");
        cx.run_until_parked();
        assert!(panel.read_with(cx, |panel, _| matches!(panel.bar, Some(Bar::Find(_)))));
        assert_eq!(status(cx), Some((Some(0), 3)));
        press_enter(cx);
        assert_eq!(status(cx), Some((Some(1), 3)));
        cx.simulate_keystrokes("f3");
        assert_eq!(status(cx), Some((Some(2), 3)));
        cx.simulate_keystrokes("shift-f3");
        assert_eq!(status(cx), Some((Some(1), 3)));
        cx.simulate_keystrokes("shift-f3");
        assert_eq!(status(cx), Some((Some(0), 3)));

        // The switches, by their keys while the field has focus: whole
        // word, then a regular expression, and an invalid one.
        let switches = |cx: &mut VisualTestContext| {
            panel.read_with(cx, |panel, _| match &panel.bar {
                Some(Bar::Find(find)) => (find.case_sensitive, find.whole_word, find.regex),
                _ => panic!("the find bar is open"),
            })
        };
        type_into_bar(cx, "a");
        assert_eq!(status(cx).map(|(_, total)| total), Some(3));
        cx.simulate_keystrokes("alt-w");
        assert_eq!(switches(cx), (false, true, false));
        assert_eq!(
            status(cx).map(|(_, total)| total),
            Some(3),
            "a is a word each time"
        );
        cx.simulate_keystrokes("alt-w alt-r");
        assert_eq!(switches(cx), (false, false, true));
        type_into_bar(cx, r"\w\(\)");
        assert_eq!(
            status(cx).map(|(_, total)| total),
            Some(4),
            "a(), b(), a(), a()"
        );
        type_into_bar(cx, "(");
        assert_eq!(status(cx).map(|(_, total)| total), Some(0));
        let invalid = panel.read_with(cx, |panel, cx| match &panel.bar {
            Some(Bar::Find(find)) => find.search_query(cx).error().is_some(),
            _ => false,
        });
        assert!(invalid, "the bar says the expression is invalid");

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(panel.read_with(cx, |panel, _| panel.bar.is_none()));
        assert_eq!(status(cx), None, "closing the bar clears the highlights");

        // Ctrl+D: the word under the caret, then its next occurrence.
        view.update(cx, |view, cx| view.go_to(1, 9, cx));
        cx.simulate_keystrokes("ctrl-d ctrl-d");
        cx.run_until_parked();
        let selected = view.read_with(cx, |view, _| {
            view.surface
                .editor()
                .selections()
                .selections()
                .iter()
                .map(|selection| selection.ordered_range())
                .collect::<Vec<_>>()
        });
        assert_eq!(selected, vec![19..20, 24..25], "both calls to a");

        cx.simulate_keystrokes("ctrl-g");
        type_into_bar(cx, "2:4");
        press_enter(cx);
        cx.run_until_parked();
        assert!(panel.read_with(cx, |panel, _| panel.bar.is_none()));
        assert_eq!(caret(cx), vec![10 + 3], "line 2, column 4");

        cx.dispatch_action(EditorAddCursorAbove);
        cx.run_until_parked();
        assert_eq!(
            caret(cx).len(),
            2,
            "Add Cursor Above reached the focused view"
        );

        // Without a language server the Go menu's lists say so, and do not hang.
        cx.simulate_keystrokes("ctrl-shift-o");
        cx.run_until_parked();

        let note = panel.read_with(cx, |panel, cx| {
            panel
                .text_editor
                .upgrade()
                .and_then(|editor| editor.read(cx).locations().cloned())
                .and_then(|list| list.message)
        });
        assert!(note.is_some());

        // Go to Symbol in Workspace opens a list the server fills as you
        // type; without a server it says so.
        cx.simulate_keystrokes("escape ctrl-t");
        cx.run_until_parked();
        assert!(panel.read_with(cx, |panel, _| matches!(
            panel.bar,
            Some(Bar::Locations {
                workspace: true,
                ..
            })
        )));
        type_into_bar(cx, "fn");
        let list = panel.read_with(cx, |panel, cx| {
            panel
                .text_editor
                .upgrade()
                .and_then(|editor| editor.read(cx).locations().cloned())
        });
        let list = list.expect("a list for the panel");
        assert_eq!(list.title.as_ref(), "Workspace Symbols");
        assert!(list.message.is_some());
        let _ = std::fs::remove_file(&path);
    }
}
