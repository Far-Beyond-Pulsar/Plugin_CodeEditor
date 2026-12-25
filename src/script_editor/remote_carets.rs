//! The others' carets, selections and names, painted over a Mockaco view.

use super::text_editor::TextEditor;
use gpui::*;
use mockaco_gpui::native::WgpuiEditorView;
use std::path::PathBuf;
use ui::collab::proto::share::PeerCursor;

/// Most lines of one selection painted in a frame.
const MAX_LINES: usize = 500;

/// A layer to put over the view. It takes no input.
pub(super) fn layer(
    text_editor: WeakEntity<TextEditor>,
    path: PathBuf,
    view: Entity<WgpuiEditorView>,
) -> impl IntoElement {
    canvas(
        |_, _, _| (),
        move |bounds, _, window, cx| {
            let display = project_session::prefs::display();
            if !display.cursors {
                return;
            }
            let Some(text_editor) = text_editor.upgrade() else {
                return;
            };
            let peers = text_editor.read(cx).peer_cursors(&path, cx);
            if peers.is_empty() {
                return;
            }
            let shapes: Vec<Shapes> = peers
                .iter()
                .map(|peer| shapes(view.read(cx), peer))
                .collect();
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                for (peer, shapes) in peers.iter().zip(shapes) {
                    let color = rgb(peer.color);
                    let mut fill_color = color;
                    fill_color.a = 0.25;
                    for rect in shapes.selection {
                        window.paint_quad(fill(rect, fill_color));
                    }
                    let Some(caret) = shapes.caret else { continue };
                    window.paint_quad(fill(caret, color));
                    if display.names && !peer.name.is_empty() {
                        paint_name(peer, caret.origin, bounds, window, cx);
                    }
                }
            });
        },
    )
    .absolute()
    .top_0()
    .left_0()
    .size_full()
}

struct Shapes {
    selection: Vec<Bounds<Pixels>>,
    caret: Option<Bounds<Pixels>>,
}

/// Where `peer`'s caret and selection are on screen; what is scrolled away is
/// left out.
fn shapes(view: &WgpuiEditorView, peer: &PeerCursor) -> Shapes {
    let text = view.surface.document().text();
    // Offsets from another machine: kept inside the text, on a character.
    let clamp = |mut at: usize| {
        at = at.min(text.len());
        while at > 0 && text.byte_to_utf16(at).is_err() {
            at -= 1;
        }
        at
    };
    let (anchor, head) = (clamp(peer.anchor), clamp(peer.head));
    let caret = view.byte_window_rect(head).map(|(left, top, bottom)| {
        Bounds::new(point(px(left), px(top)), size(px(2.0), px(bottom - top)))
    });
    let mut selection = Vec::new();
    let (start, end) = (anchor.min(head), anchor.max(head));
    let lines = text
        .byte_to_line(start)
        .ok()
        .zip(text.byte_to_line(end).ok());
    if let Some((first, last)) = lines.filter(|_| start < end) {
        // Skip to the first line on screen: a selection can be the whole file.
        let above = |line: usize| {
            text.line_end(line)
                .ok()
                .and_then(|at| view.surface.byte_to_text_pixel(at))
                .is_some_and(|(_, y)| y < -1.0)
        };
        let (mut low, mut high) = (first, last + 1);
        while low < high {
            let middle = low + (high - low) / 2;
            if above(middle) {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        for line in (low..=last).take(MAX_LINES) {
            let (Ok(line_start), Ok(line_end)) = (text.line_start(line), text.line_end(line))
            else {
                break;
            };
            let from = start.max(line_start).min(line_end);
            let to = end.min(line_end).max(from);
            let Some((left, top, bottom)) = view.byte_window_rect(from) else {
                // Below the viewport once something was drawn.
                if selection.is_empty() {
                    continue;
                }
                break;
            };
            let right = view
                .byte_window_rect(to)
                .filter(|to| to.1 == top)
                .map_or(left, |to| to.0);
            // The line break itself is selected too.
            let newline = if end > line_end { 6.0 } else { 0.0 };
            selection.push(Bounds::new(
                point(px(left), px(top)),
                size(px((right - left).max(0.0) + newline), px(bottom - top)),
            ));
        }
    }
    Shapes { selection, caret }
}

/// The name on a tag of the peer's colour, above the caret where there is room.
fn paint_name(
    peer: &PeerCursor,
    caret: Point<Pixels>,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let name = SharedString::from(peer.name.clone());
    let font_size = px(10.0);
    let height = px(14.0);
    let line = window.text_system().shape_line(
        name.clone(),
        font_size,
        &[TextRun {
            len: name.len(),
            font: window.text_style().font(),
            color: white().into(),
            background_color: None,
            underline: None,
            strikethrough: None,
            letter_spacing: None,
        }],
        None,
    );
    let top = if caret.y - height >= bounds.origin.y {
        caret.y - height
    } else {
        caret.y + height
    };
    let tag = Bounds::new(point(caret.x, top), size(line.width + px(6.0), height));
    window.paint_quad(fill(tag, rgb(peer.color)));
    _ = line.paint(point(caret.x + px(3.0), top), height, window, cx);
}
