//! Find in Files (Ctrl+Shift+F): the search bar and its results, shown in
//! place of the file explorer.

mod engine;

use super::file_explorer::FileExplorer;
use super::text_editor::{
    EditorToggleFindCase, EditorToggleFindRegex, EditorToggleFindWholeWord, TextEditor,
};
use engine::{FileMatches, LineMatch, Query, Search, SearchEvent, Summary};
use futures::{channel::mpsc, StreamExt as _};
use gpui::prelude::FluentBuilder as _;
use gpui::*;
use rust_i18n::t;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use ui::{
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{InputEvent, InputState, TextInput},
    scroll::{Scrollbar, ScrollbarState},
    v_flex, ActiveTheme, IconName, Selectable as _, Sizable as _,
};

actions!(script_editor, [FindInFiles, CloseFindInFiles]);

const CONTEXT: &str = "ScriptEditorSearch";
/// How long typing pauses before the search starts.
const PAUSE: Duration = Duration::from_millis(250);

pub(crate) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("secondary-shift-f", FindInFiles, Some("ScriptEditor")),
        KeyBinding::new("secondary-shift-f", FindInFiles, Some("MockacoHost")),
        KeyBinding::new("escape", CloseFindInFiles, Some(CONTEXT)),
        KeyBinding::new("alt-c", EditorToggleFindCase, Some(CONTEXT)),
        KeyBinding::new("alt-w", EditorToggleFindWholeWord, Some(CONTEXT)),
        KeyBinding::new("alt-r", EditorToggleFindRegex, Some(CONTEXT)),
    ]);
}

#[derive(Debug)]
pub enum ProjectSearchEvent {
    /// Show this match; line and column are 1-based.
    Open {
        path: PathBuf,
        line: usize,
        column: usize,
    },
    Close,
}

/// Sets its flag when dropped, which stops the search holding the other end.
#[derive(Default)]
struct Cancel(Arc<AtomicBool>);

impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// A line of the result list.
#[derive(Clone, Copy)]
enum Row {
    File(usize),
    Match(usize, usize),
}

enum Status {
    Idle,
    Searching,
    Done(Summary),
    Failed(String),
}

pub(crate) struct ProjectSearch {
    input: Entity<InputState>,
    case_sensitive: bool,
    whole_word: bool,
    regex: bool,
    file_explorer: Entity<FileExplorer>,
    text_editor: Entity<TextEditor>,
    files: Vec<FileMatches>,
    rows: Vec<Row>,
    matches: usize,
    status: Status,
    /// The running search; replacing or dropping it stops it.
    cancel: Cancel,
    /// Waits for typing to pause, then takes the results.
    task: Option<Task<()>>,
    scroll: UniformListScrollHandle,
    scrollbar: ScrollbarState,
    _subscription: Subscription,
}

impl EventEmitter<ProjectSearchEvent> for ProjectSearch {}

impl ProjectSearch {
    pub fn new(
        file_explorer: Entity<FileExplorer>,
        text_editor: Entity<TextEditor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(t!("CodeEditor.SearchInFiles").to_string())
        });
        let subscription =
            cx.subscribe(
                &input,
                |this: &mut Self, _, event: &InputEvent, cx| match event {
                    InputEvent::Change => this.search(PAUSE, cx),
                    InputEvent::PressEnter { .. } => this.search(Duration::ZERO, cx),
                    _ => {}
                },
            );
        Self {
            input,
            case_sensitive: false,
            whole_word: false,
            regex: false,
            file_explorer,
            text_editor,
            files: Vec::new(),
            rows: Vec::new(),
            matches: 0,
            status: Status::Idle,
            cancel: Cancel::default(),
            task: None,
            scroll: UniformListScrollHandle::new(),
            scrollbar: ScrollbarState::default(),
            _subscription: subscription,
        }
    }

    pub fn focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.focus(window, cx));
    }

    fn query(&self, cx: &App) -> Query {
        Query {
            pattern: self.input.read(cx).value().to_string(),
            case_sensitive: self.case_sensitive,
            whole_word: self.whole_word,
            regex: self.regex,
        }
    }

    /// Drops the results and the running search, and starts over after `pause`.
    fn search(&mut self, pause: Duration, cx: &mut Context<Self>) {
        self.cancel = Cancel::default();
        self.task = None;
        self.files.clear();
        self.rows.clear();
        self.matches = 0;
        self.status = Status::Idle;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();

        let query = self.query(cx);
        if query.pattern.is_empty() {
            return;
        }
        let regex = match query.compile() {
            Ok(regex) => regex,
            Err(_) => {
                self.status = Status::Failed(t!("CodeEditor.InvalidExpression").to_string());
                return;
            }
        };
        self.status = Status::Searching;
        self.task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(pause).await;
            let Ok(Some(mut events)) = this.update(cx, |this, cx| this.start(regex, cx)) else {
                return;
            };
            while let Some(event) = events.next().await {
                if this.update(cx, |this, cx| this.take(event, cx)).is_err() {
                    break;
                }
            }
        }));
    }

    /// Starts the search on a thread of its own.
    fn start(
        &mut self,
        regex: regex::bytes::Regex,
        cx: &mut Context<Self>,
    ) -> Option<mpsc::Receiver<SearchEvent>> {
        let explorer = self.file_explorer.read(cx);
        let show_hidden = explorer.shows_hidden();
        let Some(root) = explorer.get_project_root().cloned() else {
            self.status = Status::Failed(t!("CodeEditor.NoFolderOpened").to_string());
            cx.notify();
            return None;
        };
        let editor = self.text_editor.read(cx);
        let unsaved: HashMap<PathBuf, String> = editor
            .unsaved_paths()
            .into_iter()
            .filter_map(|path| {
                let text = editor.view_for(&path)?.read(cx).text();
                Some((path, text))
            })
            .collect();
        let search = Search {
            root,
            regex,
            show_hidden,
            unsaved,
            cancel: self.cancel.0.clone(),
        };
        // Short, so a fast search waits for the list and holds little.
        let (sender, receiver) = mpsc::channel(8);
        if let Err(error) = std::thread::Builder::new()
            .name("find-in-files".into())
            .spawn(move || search.run(sender))
        {
            self.status = Status::Failed(error.to_string());
            cx.notify();
            return None;
        }
        Some(receiver)
    }

    fn take(&mut self, event: SearchEvent, cx: &mut Context<Self>) {
        match event {
            SearchEvent::File(file) => {
                let index = self.files.len();
                self.rows.push(Row::File(index));
                self.rows
                    .extend((0..file.matches.len()).map(|found| Row::Match(index, found)));
                self.matches += file.matches.len();
                self.files.push(file);
            }
            SearchEvent::Done(summary) => self.status = Status::Done(summary),
            SearchEvent::Failed(error) => self.status = Status::Failed(error),
        }
        cx.notify();
    }

    fn open(&mut self, file: usize, found: usize, cx: &mut Context<Self>) {
        let Some((path, found)) = self
            .files
            .get(file)
            .and_then(|file| Some((file.path.clone(), file.matches.get(found)?)))
        else {
            return;
        };
        cx.emit(ProjectSearchEvent::Open {
            path,
            line: found.line,
            column: found.column,
        });
    }

    fn toggle(&mut self, switch: fn(&mut Self) -> &mut bool, cx: &mut Context<Self>) {
        let on = switch(self);
        *on = !*on;
        self.search(Duration::ZERO, cx);
    }

    fn status_text(&self) -> String {
        let summary = match &self.status {
            Status::Idle => return String::new(),
            Status::Failed(why) => return why.clone(),
            Status::Searching if self.matches == 0 => {
                return t!("CodeEditor.Searching").to_string()
            }
            Status::Searching => None,
            Status::Done(summary) => Some(summary),
        };
        let mut text = if self.matches == 0 {
            t!("CodeEditor.NoResults").to_string()
        } else {
            t!(
                "CodeEditor.SearchCount",
                matches = self.matches,
                files = self.files.len()
            )
            .to_string()
        };
        let Some(summary) = summary else {
            return format!("{text} {}", t!("CodeEditor.Searching"));
        };
        if summary.limit_reached {
            text = format!("{text} · {}", t!("CodeEditor.SearchLimit"));
        }
        let skipped = summary.too_large + summary.unreadable;
        if skipped > 0 {
            let note = t!("CodeEditor.SearchSkipped", count = skipped);
            text = format!("{text} · {note}");
        }
        text
    }

    fn render_row(&self, row: Row, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let line = h_flex()
            .id(("search-row", index))
            .w_full()
            .h(px(22.))
            .px_2()
            .gap_2()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_xs();
        match row {
            Row::File(file) => line
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(theme.foreground)
                .child(self.files[file].relative.clone())
                .child(
                    div()
                        .text_color(theme.muted_foreground)
                        .child(self.files[file].matches.len().to_string()),
                )
                .into_any_element(),
            Row::Match(file, found) => {
                let LineMatch {
                    line: number,
                    preview,
                    highlight,
                    ..
                } = &self.files[file].matches[found];
                let style = HighlightStyle {
                    background_color: Some(theme.selection),
                    ..HighlightStyle::default()
                };
                let text = StyledText::new(preview.replace('\t', " "))
                    .with_highlights([(highlight.clone(), style)]);
                let hover = theme.list_hover;
                line.pl_4()
                    .cursor_pointer()
                    .hover(move |style| style.bg(hover))
                    .text_color(theme.foreground)
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .child(number.to_string()),
                    )
                    .child(text)
                    .on_click(cx.listener(move |this, _, _, cx| this.open(file, found, cx)))
                    .into_any_element()
            }
        }
    }
}

impl Render for ProjectSearch {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let switch = |id: &'static str,
                      label: &'static str,
                      tip: String,
                      on: bool,
                      field: fn(&mut Self) -> &mut bool,
                      cx: &mut Context<Self>| {
            Button::new(id)
                .label(label)
                .ghost()
                .xsmall()
                .selected(on)
                .tooltip(tip)
                .on_click(cx.listener(move |this, _, _, cx| this.toggle(field, cx)))
        };
        let case = switch(
            "search-case",
            "Aa",
            t!("CodeEditor.MatchCase").to_string(),
            self.case_sensitive,
            |this| &mut this.case_sensitive,
            cx,
        );
        let word = switch(
            "search-whole-word",
            "ab",
            t!("CodeEditor.MatchWholeWord").to_string(),
            self.whole_word,
            |this| &mut this.whole_word,
            cx,
        );
        let regex = switch(
            "search-regex",
            ".*",
            t!("CodeEditor.UseRegex").to_string(),
            self.regex,
            |this| &mut this.regex,
            cx,
        );
        let status = self.status_text();
        let list = uniform_list(
            "search-results",
            self.rows.len(),
            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                range
                    .filter_map(|index| {
                        let row = *this.rows.get(index)?;
                        Some(this.render_row(row, index, cx))
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .size_full()
        .track_scroll(&self.scroll);

        v_flex()
            .key_context(CONTEXT)
            .size_full()
            .on_action(
                cx.listener(|_, _: &CloseFindInFiles, _, cx| cx.emit(ProjectSearchEvent::Close)),
            )
            .on_action(cx.listener(|this, _: &EditorToggleFindCase, _, cx| {
                this.toggle(|this| &mut this.case_sensitive, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorToggleFindWholeWord, _, cx| {
                this.toggle(|this| &mut this.whole_word, cx)
            }))
            .on_action(cx.listener(|this, _: &EditorToggleFindRegex, _, cx| {
                this.toggle(|this| &mut this.regex, cx)
            }))
            .child(
                v_flex()
                    .p_2()
                    .gap_1()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(TextInput::new(&self.input).small())
                    .child(
                        h_flex()
                            .gap_1()
                            .items_center()
                            .child(case)
                            .child(word)
                            .child(regex)
                            .child(div().flex_1())
                            .child(
                                Button::new("search-close")
                                    .icon(IconName::Close)
                                    .ghost()
                                    .xsmall()
                                    .tooltip(t!("CodeEditor.CloseEscape").to_string())
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(ProjectSearchEvent::Close)
                                    })),
                            ),
                    )
                    .when(!status.is_empty(), |this| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(status),
                        )
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .child(list)
                    .child(Scrollbar::uniform_scroll(&self.scrollbar, &self.scroll)),
            )
    }
}

#[cfg(test)]
mod tests;
