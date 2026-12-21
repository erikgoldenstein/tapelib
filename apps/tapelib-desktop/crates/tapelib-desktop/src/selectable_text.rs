//! Selectable, highlightable read-only text element built directly on GPUI's `ShapedText`.
//!
//! Supports click-drag selection, double-click word selection, triple-click select-all,
//! Shift+click extend, native I-beam cursor, and `Ctrl+C` / `Cmd+C` clipboard copy.
//! Uses `window.text_system().shape_text(...)` directly (avoiding `StyledText`'s internal
//! `TextLayout::measured().expect(...)` panic when layout measurement is deferred or empty).

use std::cell::RefCell;
use std::ops::Range;
use std::sync::Arc;

use gpui::{
    App, AvailableSpace, Bounds, CursorStyle, DispatchPhase, Element, ElementId, GlobalElementId,
    Hitbox, HitboxBehavior, InspectorElementId, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, SharedString, Size, Style, TextAlign, TextRun,
    Window, point, px, rgba,
};

#[derive(Debug, Clone)]
struct ActiveSelection {
    id: String,
    text: String,
    anchor: usize,
    head: usize,
    dragging: bool,
}

impl ActiveSelection {
    fn range(&self) -> Range<usize> {
        let len = self.text.len();
        let a = clamp_char_boundary(&self.text, self.anchor.min(len));
        let b = clamp_char_boundary(&self.text, self.head.min(len));
        if a <= b { a..b } else { b..a }
    }
}

thread_local! {
    static ACTIVE_SELECTION: RefCell<Option<ActiveSelection>> = const { RefCell::new(None) };
}

/// Returns the currently highlighted text slice (if non-empty) for `Ctrl+C` / `Cmd+C`.
#[must_use]
pub fn selected_text() -> Option<String> {
    ACTIVE_SELECTION.with(|cell| {
        let sel = cell.borrow();
        let sel = sel.as_ref()?;
        let range = sel.range();
        if range.is_empty() {
            None
        } else {
            Some(sel.text[range].to_owned())
        }
    })
}

/// Clears any active text selection across the window; returns whether one was cleared.
pub fn clear_selection() -> bool {
    ACTIVE_SELECTION.with(|cell| cell.borrow_mut().take().is_some())
}

fn clamp_char_boundary(text: &str, mut idx: usize) -> usize {
    idx = idx.min(text.len());
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn char_class(c: char) -> u8 {
    if c.is_whitespace() {
        0
    } else if c.is_alphanumeric() || matches!(c, '_' | '-' | '.') {
        1
    } else {
        2
    }
}

fn word_range_at(text: &str, offset: usize) -> Range<usize> {
    if text.is_empty() {
        return 0..0;
    }
    let off = clamp_char_boundary(text, offset);
    let probe = if off == text.len() {
        text[..off].char_indices().next_back().map_or(0, |(i, _)| i)
    } else {
        off
    };
    let Some(ch) = text[probe..].chars().next() else {
        return 0..0;
    };
    let cls = char_class(ch);
    let mut start = probe;
    for (i, c) in text[..probe].char_indices().rev() {
        if char_class(c) == cls {
            start = i;
        } else {
            break;
        }
    }
    let mut end = probe + ch.len_utf8();
    for (rel, c) in text[end..].char_indices() {
        if char_class(c) == cls {
            end = probe + ch.len_utf8() + rel + c.len_utf8();
        } else {
            break;
        }
    }
    start..end
}

pub struct SelectableText {
    id_key: String,
    element_id: ElementId,
    raw_text: String,
}

impl std::fmt::Debug for SelectableText {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SelectableText")
            .field("id_key", &self.id_key)
            .finish_non_exhaustive()
    }
}

impl SelectableText {
    pub fn new(id: impl Into<String>, text: impl Into<String>) -> Self {
        let id_key = id.into();
        let raw_text = text.into();
        let element_id = ElementId::Name(format!("sel-{id_key}").into());
        Self {
            id_key,
            element_id,
            raw_text,
        }
    }
}

/// Convenience constructor for a highlightable & copyable text run.
#[must_use]
pub fn selectable_text(id: impl Into<String>, text: impl Into<String>) -> SelectableText {
    SelectableText::new(id, text)
}

pub struct SelectableLayoutState {
    font_size: Pixels,
    line_height: Pixels,
    run: TextRun,
}

pub struct SelectablePrepaintState {
    hitbox: Hitbox,
    shaped: Option<Arc<gpui::ShapedText>>,
    line_height: Pixels,
}

impl Element for SelectableText {
    type RequestLayoutState = SelectableLayoutState;
    type PrepaintState = SelectablePrepaintState;

    fn id(&self) -> Option<ElementId> {
        Some(self.element_id.clone())
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let text_style = window.text_style();
        let rem_size = window.rem_size();
        let font_size = text_style.font_size.to_pixels(rem_size);
        let line_height = text_style.line_height_in_pixels(rem_size);
        let run = TextRun {
            len: self.raw_text.len(),
            font: text_style.font(),
            color: text_style.color,
            ..Default::default()
        };

        if self.raw_text.is_empty() {
            let layout_id = window.request_layout(Style::default(), [], cx);
            return (
                layout_id,
                SelectableLayoutState {
                    font_size,
                    line_height,
                    run,
                },
            );
        }

        let text_for_measure: SharedString = self.raw_text.clone().into();
        let run_for_measure = run.clone();

        let layout_id = window.request_measured_layout(
            Style::default(),
            move |known_dims, available, window, _cx| {
                let wrap_width = known_dims.width.or(match available.width {
                    AvailableSpace::Definite(w) => Some(w),
                    AvailableSpace::MinContent => Some(px(1.0)),
                    AvailableSpace::MaxContent => None,
                });
                window
                    .text_system()
                    .shape_text(
                        text_for_measure.clone(),
                        font_size,
                        std::slice::from_ref(&run_for_measure),
                        wrap_width,
                        None,
                    )
                    .ok()
                    .map_or_else(Size::default, |doc| doc.size(line_height))
            },
        );

        (
            layout_id,
            SelectableLayoutState {
                font_size,
                line_height,
                run,
            },
        )
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let shaped = if self.raw_text.is_empty() {
            None
        } else {
            let wrap_width = (bounds.size.width > px(0.0)).then_some(bounds.size.width);
            window
                .text_system()
                .shape_text(
                    SharedString::from(self.raw_text.clone()),
                    state.font_size,
                    std::slice::from_ref(&state.run),
                    wrap_width,
                    None,
                )
                .ok()
                .map(Arc::new)
        };
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        SelectablePrepaintState {
            hitbox,
            shaped,
            line_height: state.line_height,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let Some(shaped) = prepaint.shaped.clone() else {
            return;
        };
        let line_height = prepaint.line_height;

        // Paint active selection highlight behind glyphs.
        let highlight_range = ACTIVE_SELECTION.with(|cell| {
            let sel = cell.borrow();
            sel.as_ref()
                .filter(|s| s.id == self.id_key && s.text == self.raw_text)
                .map(ActiveSelection::range)
                .filter(|r| !r.is_empty())
        });
        if let Some(range) = highlight_range {
            let sel_bg = rgba(0x3a6fa366);
            for rect in shaped.selection_bounds(range, line_height) {
                let shifted = Bounds::new(
                    point(
                        bounds.origin.x + rect.origin.x,
                        bounds.origin.y + rect.origin.y,
                    ),
                    rect.size,
                );
                window.paint_quad(PaintQuad::new(shifted).background(sel_bg));
            }
        }

        let _ = shaped.paint(
            bounds.origin,
            line_height,
            TextAlign::Left,
            Some(bounds),
            window,
            cx,
        );

        if prepaint.hitbox.is_hovered(window) {
            window.set_cursor_style(CursorStyle::IBeam, &prepaint.hitbox);
        }

        let id_down = self.id_key.clone();
        let text_down = self.raw_text.clone();
        let hitbox_down = prepaint.hitbox.clone();
        let shaped_down = shaped.clone();

        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble
                || event.button != MouseButton::Left
                || !hitbox_down.is_hovered(window)
            {
                return;
            }
            let local_pt = event.position - bounds.origin;
            let raw_ix = match shaped_down.closest_byte_index_for_pixel_point(local_pt, line_height)
            {
                Ok(ix) | Err(ix) => ix,
            };
            let ix = clamp_char_boundary(&text_down, raw_ix);
            ACTIVE_SELECTION.with(|cell| {
                let (anchor, head, dragging) = if event.click_count >= 3 {
                    (0, text_down.len(), false)
                } else if event.click_count == 2 {
                    let wr = word_range_at(&text_down, ix);
                    (wr.start, wr.end, false)
                } else if event.modifiers.shift {
                    let prev_anchor = cell
                        .borrow()
                        .as_ref()
                        .filter(|s| s.id == id_down && s.text == text_down)
                        .map_or(ix, |s| s.anchor);
                    (prev_anchor, ix, true)
                } else {
                    (ix, ix, true)
                };
                *cell.borrow_mut() = Some(ActiveSelection {
                    id: id_down.clone(),
                    text: text_down.clone(),
                    anchor,
                    head,
                    dragging,
                });
            });
            cx.stop_propagation();
            window.refresh();
        });

        let is_dragging_this = ACTIVE_SELECTION.with(|cell| {
            cell.borrow()
                .as_ref()
                .is_some_and(|s| s.id == self.id_key && s.dragging)
        });

        if is_dragging_this {
            let id_move = self.id_key.clone();
            let shaped_move = shaped;
            window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                let local_pt = event.position - bounds.origin;
                let raw_ix =
                    match shaped_move.closest_byte_index_for_pixel_point(local_pt, line_height) {
                        Ok(ix) | Err(ix) => ix,
                    };
                let mut changed = false;
                ACTIVE_SELECTION.with(|cell| {
                    if let Some(sel) = cell.borrow_mut().as_mut()
                        && sel.id == id_move
                        && sel.dragging
                    {
                        let ix = clamp_char_boundary(&sel.text, raw_ix);
                        if sel.head != ix {
                            sel.head = ix;
                            changed = true;
                        }
                    }
                });
                if changed {
                    cx.stop_propagation();
                    window.refresh();
                }
            });

            let id_up = self.id_key.clone();
            window.on_mouse_event(move |event: &MouseUpEvent, phase, window, _| {
                if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                    return;
                }
                ACTIVE_SELECTION.with(|cell| {
                    if let Some(sel) = cell.borrow_mut().as_mut()
                        && sel.id == id_up
                        && sel.dragging
                    {
                        sel.dragging = false;
                    }
                });
                window.refresh();
            });
        }
    }
}

impl gpui::IntoElement for SelectableText {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_and_slice_selection_work() {
        let s = "C0001__vl-0123456789abcdef.mov (128 MiB)";
        let r = word_range_at(s, 8);
        assert_eq!(&s[r], "C0001__vl-0123456789abcdef.mov");

        ACTIVE_SELECTION.with(|cell| {
            *cell.borrow_mut() = Some(ActiveSelection {
                id: "k1".into(),
                text: s.into(),
                anchor: 0,
                head: 30,
                dragging: false,
            });
        });
        assert_eq!(
            selected_text().as_deref(),
            Some("C0001__vl-0123456789abcdef.mov")
        );
        assert!(clear_selection());
        assert_eq!(selected_text(), None);
    }
}
