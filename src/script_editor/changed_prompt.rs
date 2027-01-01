//! The question before a save would write over a file someone else changed:
//! Overwrite, Reload or Cancel.

use super::TextEditor;
use gpui::*;
use rust_i18n::t;
use ui::{
    button::{Button, ButtonVariant, ButtonVariants as _},
    ContextModal as _,
};

/// Ask about the file `name`, shown by `view`, which now holds `found`. Only
/// Overwrite writes it. Reload takes the disk's text in place of the tab's.
/// Cancel, Escape and Enter change nothing.
pub(super) fn ask(
    name: String,
    editor: WeakEntity<TextEditor>,
    view: EntityId,
    found: String,
    window: &mut Window,
    cx: &mut App,
) {
    window.open_modal(cx, move |modal, _, _| {
        let (reload, overwrite) = (editor.clone(), editor.clone());
        let found = found.clone();
        modal
            .title(div().child(t!("CodeEditor.FileChangedTitle").to_string()))
            .child(
                div().child(t!("CodeEditor.FileChangedMessage", name = name.clone()).to_string()),
            )
            .show_close(false)
            .overlay_closable(false)
            .footer(move |_, _, _, _| {
                let (reload, overwrite) = (reload.clone(), overwrite.clone());
                let found = found.clone();
                // Each button sits in a named box, by which tests click it.
                vec![
                    div().debug_selector(|| "changed-cancel".into()).child(
                        Button::new("changed-cancel")
                            .label(t!("CodeEditor.Cancel").to_string())
                            .on_click(|_, window, cx| window.close_modal(cx)),
                    ),
                    div().debug_selector(|| "changed-reload".into()).child(
                        Button::new("changed-reload")
                            .label(t!("CodeEditor.ReloadFromDisk").to_string())
                            .on_click(move |_, window, cx| {
                                window.close_modal(cx);
                                reload
                                    .update(cx, |editor, cx| editor.reload_from_disk(view, cx))
                                    .ok();
                            }),
                    ),
                    div().debug_selector(|| "changed-overwrite".into()).child(
                        Button::new("changed-overwrite")
                            .label(t!("CodeEditor.Overwrite").to_string())
                            .with_variant(ButtonVariant::Danger)
                            .on_click(move |_, window, cx| {
                                window.close_modal(cx);
                                overwrite
                                    .update(cx, |editor, cx| {
                                        editor.overwrite(view, found.clone(), cx)
                                    })
                                    .ok();
                            }),
                    ),
                ]
            })
    });
}
