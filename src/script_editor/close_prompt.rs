//! The question a tab asks before it closes with unsaved changes: Save,
//! Discard or Cancel.

use gpui::*;
use rust_i18n::t;
use std::cell::RefCell;
use std::rc::Rc;
use ui::{
    button::{Button, ButtonVariant, ButtonVariants as _},
    dock::CloseTab,
    ContextModal as _,
};

/// Ask about the unsaved changes to `names`. Save runs `save` and closes the
/// tab only if it returns `true`; Discard closes it; Cancel (and Escape) does
/// neither. Enter saves.
pub(super) fn ask(
    names: String,
    save: impl Fn(&mut App) -> bool + 'static,
    close: CloseTab,
    window: &mut Window,
    cx: &mut App,
) {
    let close = RefCell::new(Some(close));
    let answer: Rc<dyn Fn(bool, &mut Window, &mut App)> = Rc::new(move |save_first, window, cx| {
        if save_first && !save(cx) {
            return;
        }
        if let Some(close) = close.borrow_mut().take() {
            // Deferred: the modal closes itself first.
            window.defer(cx, close);
        }
    });
    window.open_modal(cx, move |modal, _, _| {
        let on_enter = answer.clone();
        let answer = answer.clone();
        modal
            .title(div().child(t!("CodeEditor.SaveChangesTitle").to_string()))
            .child(
                div().child(t!("CodeEditor.SaveChangesMessage", names = names.clone()).to_string()),
            )
            .show_close(false)
            .overlay_closable(false)
            .on_ok(move |_, window, cx| {
                on_enter(true, window, cx);
                true
            })
            .footer(move |_, _, _, _| {
                let discard = answer.clone();
                let save = answer.clone();
                // Each button sits in a named box, by which tests click it.
                vec![
                    div().debug_selector(|| "close-cancel".into()).child(
                        Button::new("close-cancel")
                            .label(t!("CodeEditor.Cancel").to_string())
                            .on_click(|_, window, cx| window.close_modal(cx)),
                    ),
                    div().debug_selector(|| "close-discard".into()).child(
                        Button::new("close-discard")
                            .label(t!("CodeEditor.Discard").to_string())
                            .with_variant(ButtonVariant::Danger)
                            .on_click(move |_, window, cx| {
                                window.close_modal(cx);
                                discard(false, window, cx);
                            }),
                    ),
                    div().debug_selector(|| "close-save".into()).child(
                        Button::new("close-save")
                            .label(t!("CodeEditor.SaveLabel").to_string())
                            .primary()
                            .on_click(move |_, window, cx| {
                                window.close_modal(cx);
                                save(true, window, cx);
                            }),
                    ),
                ]
            })
    });
}
