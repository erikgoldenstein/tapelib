//! Full-featured single-line GPUI text input:
//! - Click to position caret, drag to select, Shift+click to extend, double-click word, triple-click all
//! - `Ctrl/Cmd+A` (select all), `Ctrl/Cmd+C` (copy), `Ctrl/Cmd+X` (cut), `Ctrl/Cmd+V` (paste), `Ctrl/Cmd+U` (clear)
//! - `Left`/`Right`/`Home`/`End` + `Shift` (select) + `Ctrl/Alt` (word jump) + `Backspace`/`Delete`/`Ctrl+Backspace`
//! - Pixel-exact shaping, caret bar, horizontal scrolling with clipping mask, and OS IME via `EntityInputHandler`.

use std::ops::Range;
use std::sync::Arc;

use gpui::{
    App, Bounds, ClipboardItem, ContentMask, Context, Edges, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable, GlobalElementId, Hsla,
    InspectorElementId, InteractiveElement as _, IntoElement, KeyDownEvent, LayoutId, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, ParentElement as _, Pixels, Point,
    Render, ShapedText, SharedString, Style, Styled as _, TextAlign, TextRun, UTF16Selection,
    UnderlineStyle, Window, div, point, px, rgb_to_hsla, rgba, size,
};

use crate::theme::{
    ACCENT_INK, BG_INPUT, BORDER_ACCENT, BORDER_DEFAULT, INK_PRIMARY, INK_TERTIARY, c,
};

type SubmitCallback = Box<dyn Fn(&str, &mut Window, &mut Context<TextInput>) + 'static>;

pub struct TextInput {
    value: String,
    placeholder: SharedString,
    focus_handle: FocusHandle,
    on_submit: Option<SubmitCallback>,
    selected_range: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    is_selecting: bool,
    last_layout: Option<Arc<ShapedText>>,
    last_bounds: Option<Bounds<Pixels>>,
    scroll_offset_x: Pixels,
}

impl std::fmt::Debug for TextInput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TextInput")
            .field("value", &self.value)
            .finish_non_exhaustive()
    }
}

impl TextInput {
    pub fn new(
        initial: impl Into<String>,
        placeholder: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) -> Self {
        let value = initial.into();
        let len = value.len();
        Self {
            value,
            placeholder: placeholder.into(),
            focus_handle: cx.focus_handle(),
            on_submit: None,
            selected_range: len..len,
            selection_reversed: false,
            marked_range: None,
            is_selecting: false,
            last_layout: None,
            last_bounds: None,
            scroll_offset_x: px(0.0),
        }
    }

    pub fn on_submit(
        mut self,
        f: impl Fn(&str, &mut Window, &mut Context<Self>) + 'static,
    ) -> Self {
        self.on_submit = Some(Box::new(f));
        self
    }

    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }

    pub fn set_value(&mut self, next: impl Into<String>, cx: &mut Context<Self>) {
        self.value = next.into();
        let len = self.value.len();
        self.selected_range = len..len;
        self.selection_reversed = false;
        self.marked_range = None;
        self.scroll_offset_x = px(0.0);
        cx.notify();
    }

    fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    fn anchor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.end
        } else {
            self.selected_range.start
        }
    }

    fn clamp_boundary(&self, mut idx: usize) -> usize {
        idx = idx.min(self.value.len());
        while idx > 0 && !self.value.is_char_boundary(idx) {
            idx -= 1;
        }
        idx
    }

    fn prev_char(&self, offset: usize) -> usize {
        let off = self.clamp_boundary(offset);
        self.value[..off]
            .char_indices()
            .next_back()
            .map_or(0, |(i, _)| i)
    }

    fn next_char(&self, offset: usize) -> usize {
        let off = self.clamp_boundary(offset);
        self.value[off..]
            .chars()
            .next()
            .map_or(self.value.len(), |ch| off + ch.len_utf8())
    }

    fn prev_word(&self, offset: usize) -> usize {
        let off = self.clamp_boundary(offset);
        let mut iter = self.value[..off].char_indices().rev().peekable();
        while let Some(&(_, ch)) = iter.peek() {
            if ch.is_whitespace() {
                iter.next();
            } else {
                break;
            }
        }
        let mut last = 0;
        if let Some(&(idx, first)) = iter.peek() {
            let w = is_word_char(first);
            last = idx;
            for (i, ch) in iter {
                if is_word_char(ch) == w && !ch.is_whitespace() {
                    last = i;
                } else {
                    break;
                }
            }
        }
        last
    }

    fn next_word(&self, offset: usize) -> usize {
        let off = self.clamp_boundary(offset);
        let mut iter = self.value[off..].char_indices().peekable();
        while let Some(&(_, ch)) = iter.peek() {
            if ch.is_whitespace() {
                iter.next();
            } else {
                break;
            }
        }
        if let Some(&(_, first)) = iter.peek() {
            let w = is_word_char(first);
            for (i, ch) in iter {
                if is_word_char(ch) != w || ch.is_whitespace() {
                    return off + i;
                }
            }
        }
        self.value.len()
    }

    fn word_range_at(&self, offset: usize) -> Range<usize> {
        if self.value.is_empty() {
            return 0..0;
        }
        let off = self.clamp_boundary(offset);
        let probe = if off == self.value.len() {
            self.prev_char(off)
        } else {
            off
        };
        let Some(ch) = self.value[probe..].chars().next() else {
            return 0..0;
        };
        let cls = char_class(ch);
        let mut start = probe;
        for (i, c) in self.value[..probe].char_indices().rev() {
            if char_class(c) == cls {
                start = i;
            } else {
                break;
            }
        }
        let mut end = probe + ch.len_utf8();
        for (rel, c) in self.value[end..].char_indices() {
            if char_class(c) == cls {
                end = probe + ch.len_utf8() + rel + c.len_utf8();
            } else {
                break;
            }
        }
        start..end
    }

    fn move_to(&mut self, offset: usize) {
        let off = self.clamp_boundary(offset);
        self.selected_range = off..off;
        self.selection_reversed = false;
    }

    fn select_to(&mut self, offset: usize) {
        let target = self.clamp_boundary(offset);
        let anchor = self.anchor_offset();
        if target < anchor {
            self.selected_range = target..anchor;
            self.selection_reversed = true;
        } else {
            self.selected_range = anchor..target;
            self.selection_reversed = false;
        }
    }

    fn select_all(&mut self) {
        self.selected_range = 0..self.value.len();
        self.selection_reversed = false;
    }

    fn index_for_mouse_x(&self, mouse_x: Pixels) -> usize {
        if self.value.is_empty() {
            return 0;
        }
        let (Some(bounds), Some(line)) = (self.last_bounds.as_ref(), self.last_layout.as_ref())
        else {
            return self.value.len();
        };
        let rel_x = (mouse_x - bounds.left() + self.scroll_offset_x).max(px(0.0));
        let idx = match line.closest_byte_index_for_pixel_point(point(rel_x, px(0.0)), px(19.0)) {
            Ok(i) | Err(i) => i,
        };
        self.clamp_boundary(idx)
    }

    fn replace_range_bytes(&mut self, range: Range<usize>, replacement: &str) {
        let start = self.clamp_boundary(range.start);
        let end = self.clamp_boundary(range.end.max(start));
        let clean: String = replacement
            .chars()
            .filter(|&c| c != '\r' && c != '\n')
            .collect();
        self.value.replace_range(start..end, &clean);
        let caret = start + clean.len();
        self.selected_range = caret..caret;
        self.selection_reversed = false;
        self.marked_range = None;
    }

    fn offset_from_utf16(&self, utf16_offset: usize) -> usize {
        let mut utf8 = 0;
        let mut utf16 = 0;
        for ch in self.value.chars() {
            if utf16 >= utf16_offset {
                break;
            }
            utf16 += ch.len_utf16();
            utf8 += ch.len_utf8();
        }
        utf8
    }

    fn offset_to_utf16(&self, utf8_offset: usize) -> usize {
        let off = self.clamp_boundary(utf8_offset);
        self.value[..off].chars().map(char::len_utf16).sum()
    }

    fn range_to_utf16(&self, range: &Range<usize>) -> Range<usize> {
        self.offset_to_utf16(range.start)..self.offset_to_utf16(range.end)
    }

    fn range_from_utf16(&self, range_utf16: &Range<usize>) -> Range<usize> {
        self.offset_from_utf16(range_utf16.start)..self.offset_from_utf16(range_utf16.end)
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;
        let primary = mods.control || mods.platform;

        if primary && key == "a" {
            self.select_all();
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if primary && key == "c" {
            if !self.selected_range.is_empty() {
                let s = self.clamp_boundary(self.selected_range.start);
                let e = self.clamp_boundary(self.selected_range.end);
                cx.write_to_clipboard(ClipboardItem::new_string(self.value[s..e].to_owned()));
            }
            cx.stop_propagation();
            return;
        }
        if primary && key == "x" {
            if !self.selected_range.is_empty() {
                let s = self.clamp_boundary(self.selected_range.start);
                let e = self.clamp_boundary(self.selected_range.end);
                cx.write_to_clipboard(ClipboardItem::new_string(self.value[s..e].to_owned()));
                self.replace_range_bytes(s..e, "");
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }
        if primary && key == "v" {
            if let Some(item) = cx.read_from_clipboard()
                && let Some(txt) = item.text()
            {
                let range = self.selected_range.clone();
                self.replace_range_bytes(range, &txt);
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }
        if primary && key == "u" {
            self.replace_range_bytes(0..self.value.len(), "");
            cx.stop_propagation();
            cx.notify();
            return;
        }

        match key {
            "left" => {
                let target = if mods.platform {
                    0
                } else if mods.control || mods.alt {
                    self.prev_word(self.cursor_offset())
                } else if !mods.shift && !self.selected_range.is_empty() {
                    self.selected_range.start
                } else {
                    self.prev_char(self.cursor_offset())
                };
                if mods.shift {
                    self.select_to(target);
                } else {
                    self.move_to(target);
                }
                cx.stop_propagation();
                cx.notify();
            }
            "right" => {
                let target = if mods.platform {
                    self.value.len()
                } else if mods.control || mods.alt {
                    self.next_word(self.cursor_offset())
                } else if !mods.shift && !self.selected_range.is_empty() {
                    self.selected_range.end
                } else {
                    self.next_char(self.cursor_offset())
                };
                if mods.shift {
                    self.select_to(target);
                } else {
                    self.move_to(target);
                }
                cx.stop_propagation();
                cx.notify();
            }
            "home" => {
                if mods.shift {
                    self.select_to(0);
                } else {
                    self.move_to(0);
                }
                cx.stop_propagation();
                cx.notify();
            }
            "end" => {
                let end = self.value.len();
                if mods.shift {
                    self.select_to(end);
                } else {
                    self.move_to(end);
                }
                cx.stop_propagation();
                cx.notify();
            }
            "backspace" => {
                let range = if self.selected_range.is_empty() {
                    let cur = self.cursor_offset();
                    let start = if mods.platform {
                        0
                    } else if mods.control || mods.alt {
                        self.prev_word(cur)
                    } else {
                        self.prev_char(cur)
                    };
                    start..cur
                } else {
                    self.selected_range.clone()
                };
                if !range.is_empty() {
                    self.replace_range_bytes(range, "");
                    cx.notify();
                }
                cx.stop_propagation();
            }
            "delete" => {
                let range = if self.selected_range.is_empty() {
                    let cur = self.cursor_offset();
                    let end = if mods.control || mods.alt {
                        self.next_word(cur)
                    } else {
                        self.next_char(cur)
                    };
                    cur..end
                } else {
                    self.selected_range.clone()
                };
                if !range.is_empty() {
                    self.replace_range_bytes(range, "");
                    cx.notify();
                }
                cx.stop_propagation();
            }
            "enter" => {
                let val = self.value.clone();
                if let Some(cb) = self.on_submit.take() {
                    cb(&val, window, cx);
                    self.on_submit = Some(cb);
                    cx.stop_propagation();
                }
            }
            "escape" => {}
            _ => {
                if !mods.control && !mods.platform && !mods.alt {
                    let inserted = event
                        .keystroke
                        .key_char
                        .as_deref()
                        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control))
                        .or_else(|| (key.chars().count() == 1).then_some(key));
                    if let Some(text) = inserted {
                        let range = self
                            .marked_range
                            .take()
                            .unwrap_or_else(|| self.selected_range.clone());
                        self.replace_range_bytes(range, text);
                        cx.stop_propagation();
                        cx.notify();
                    }
                }
            }
        }
    }
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || matches!(ch, '_' | '-')
}

fn char_class(ch: char) -> u8 {
    if ch.is_whitespace() {
        0
    } else if is_word_char(ch) {
        1
    } else {
        2
    }
}

impl EntityInputHandler for TextInput {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let range = self.range_from_utf16(&range_utf16);
        adjusted_range.replace(self.range_to_utf16(&range));
        Some(self.value[range].to_owned())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        Some(UTF16Selection {
            range: self.range_to_utf16(&self.selected_range),
            reversed: self.selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        self.marked_range.as_ref().map(|r| self.range_to_utf16(r))
    }

    fn unmark_text(&mut self, _window: &mut Window, _cx: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked_range.take())
            .unwrap_or_else(|| self.selected_range.clone());
        self.replace_range_bytes(range, new_text);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = range_utf16
            .as_ref()
            .map(|r| self.range_from_utf16(r))
            .or_else(|| self.marked_range.take())
            .unwrap_or_else(|| self.selected_range.clone());
        let start = self.clamp_boundary(range.start);
        let end = self.clamp_boundary(range.end.max(start));
        let clean: String = new_text
            .chars()
            .filter(|&c| c != '\r' && c != '\n')
            .collect();
        self.value.replace_range(start..end, &clean);
        self.marked_range = (!clean.is_empty()).then_some(start..start + clean.len());
        self.selected_range = new_selected_range_utf16.as_ref().map_or(
            start + clean.len()..start + clean.len(),
            |r| {
                let rel = self.range_from_utf16(r);
                self.clamp_boundary(start + rel.start)..self.clamp_boundary(start + rel.end)
            },
        );
        self.selection_reversed = false;
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let line = self.last_layout.as_ref()?;
        let range = self.range_from_utf16(&range_utf16);
        let start_x = x_for_byte_index(line, self.clamp_boundary(range.start), px(19.0));
        let end_x = x_for_byte_index(line, self.clamp_boundary(range.end), px(19.0));
        Some(Bounds::from_corners(
            point(bounds.left() + start_x - self.scroll_offset_x, bounds.top()),
            point(
                bounds.left() + end_x - self.scroll_offset_x,
                bounds.bottom(),
            ),
        ))
    }

    fn character_index_for_point(
        &mut self,
        pt: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.offset_to_utf16(self.index_for_mouse_x(pt.x)))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.selected_range = self.range_from_utf16(&range_utf16);
        self.selection_reversed = false;
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        Some(self.offset_to_utf16(self.value.len()))
    }
}

impl Focusable for TextInput {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

struct TextLineElement {
    input: Entity<TextInput>,
}

struct TextLinePrepaint {
    line: Arc<ShapedText>,
    line_height: Pixels,
    selection_rect: Option<Bounds<Pixels>>,
    cursor_rect: Option<Bounds<Pixels>>,
    scroll_offset_x: Pixels,
}

impl Element for TextLineElement {
    type RequestLayoutState = ();
    type PrepaintState = TextLinePrepaint;

    fn id(&self) -> Option<ElementId> {
        None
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
        let mut style = Style::default();
        style.size.width = gpui::relative(1.0).into();
        style.size.height = px(19.0).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let font_size = px(13.0);
        let line_height = px(19.0);
        let base_font = window.text_style().font();

        let (is_empty, display_text, sel_start, sel_end, cursor, marked, is_focused, prev_scroll) = {
            let inp = self.input.read(cx);
            let focused = inp.focus_handle.is_focused(window);
            let empty = inp.value.is_empty();
            let text: SharedString = if empty {
                inp.placeholder.clone()
            } else {
                inp.value.clone().into()
            };
            (
                empty,
                text,
                inp.clamp_boundary(inp.selected_range.start),
                inp.clamp_boundary(inp.selected_range.end),
                inp.clamp_boundary(inp.cursor_offset()),
                inp.marked_range.clone(),
                focused,
                inp.scroll_offset_x,
            )
        };

        let text_color: Hsla = if is_empty {
            rgb_to_hsla(c(INK_TERTIARY))
        } else {
            rgb_to_hsla(c(INK_PRIMARY))
        };

        let mut runs = Vec::new();
        if !display_text.is_empty() {
            if let Some(m_range) = marked.filter(|r| !r.is_empty() && !is_empty) {
                let ms = m_range.start.min(display_text.len());
                let me = m_range.end.min(display_text.len());
                if ms > 0 {
                    runs.push(TextRun {
                        len: ms,
                        font: base_font.clone(),
                        color: text_color,
                        ..Default::default()
                    });
                }
                if me > ms {
                    runs.push(TextRun {
                        len: me - ms,
                        font: base_font.clone(),
                        color: text_color,
                        underline: Some(UnderlineStyle {
                            thickness: px(1.0),
                            color: Some(text_color),
                            wavy: false,
                        }),
                        ..Default::default()
                    });
                }
                if me < display_text.len() {
                    runs.push(TextRun {
                        len: display_text.len() - me,
                        font: base_font,
                        color: text_color,
                        ..Default::default()
                    });
                }
            } else {
                runs.push(TextRun {
                    len: display_text.len(),
                    font: base_font,
                    color: text_color,
                    ..Default::default()
                });
            }
        }

        let shaped = window
            .text_system()
            .shape_text(display_text, font_size, &runs, None, None)
            .ok();
        let Some(line) = shaped.map(Arc::new) else {
            let empty_line = Arc::new(
                window
                    .text_system()
                    .shape_text(SharedString::default(), font_size, &[], None, None)
                    .unwrap_or_else(|_| unreachable!()),
            );
            return TextLinePrepaint {
                line: empty_line,
                line_height,
                selection_rect: None,
                cursor_rect: None,
                scroll_offset_x: px(0.0),
            };
        };

        let caret_x = if is_empty {
            px(0.0)
        } else {
            x_for_byte_index(&line, cursor, line_height)
        };
        let avail_w = bounds.size.width.max(px(1.0));
        let mut scroll_x = prev_scroll.max(px(0.0));
        let pad = px(4.0);
        if is_empty {
            scroll_x = px(0.0);
        } else {
            if caret_x < scroll_x {
                scroll_x = (caret_x - pad).max(px(0.0));
            } else if caret_x > scroll_x + avail_w - pad {
                scroll_x = (caret_x - avail_w + pad).max(px(0.0));
            }
            let max_scroll = (line.width() - avail_w + pad).max(px(0.0));
            scroll_x = scroll_x.min(max_scroll);
        }

        let selection_rect = if is_focused && !is_empty && sel_start < sel_end {
            let x0 = bounds.left() + x_for_byte_index(&line, sel_start, line_height) - scroll_x;
            let x1 = bounds.left() + x_for_byte_index(&line, sel_end, line_height) - scroll_x;
            Some(Bounds::from_corners(
                point(x0, bounds.top()),
                point(x1, bounds.bottom()),
            ))
        } else {
            None
        };

        let cursor_rect = if is_focused {
            let x = bounds.left() + caret_x - scroll_x;
            Some(Bounds::new(
                point(x, bounds.top() + px(1.0)),
                size(px(1.5), (bounds.size.height - px(2.0)).max(px(4.0))),
            ))
        } else {
            None
        };

        self.input.update(cx, |inp, _| {
            inp.last_layout = Some(line.clone());
            inp.last_bounds = Some(bounds);
            inp.scroll_offset_x = scroll_x;
        });

        TextLinePrepaint {
            line,
            line_height,
            selection_rect,
            cursor_rect,
            scroll_offset_x: scroll_x,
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
        let focus_handle = self.input.read(cx).focus_handle.clone();
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.input.clone()),
            cx,
        );

        let sel_bg = rgba(0x3a6fa366);
        let caret_color = c(ACCENT_INK);

        window.with_content_mask(
            Some(ContentMask {
                bounds,
                fade_out: Edges::default(),
            }),
            |window| {
                if let Some(sel) = prepaint.selection_rect {
                    window.paint_quad(PaintQuad::new(sel).background(sel_bg));
                }
                let origin = point(bounds.left() - prepaint.scroll_offset_x, bounds.top());
                let _ = prepaint.line.paint(
                    origin,
                    prepaint.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
                if let Some(cur) = prepaint.cursor_rect {
                    window.paint_quad(PaintQuad::new(cur).background(caret_color));
                }
            },
        );
    }
}

fn x_for_byte_index(line: &ShapedText, idx: usize, line_height: Pixels) -> Pixels {
    line.visual_position_for_byte_index(idx, line_height)
        .map_or_else(|| line.width(), |p| p.x)
}

impl IntoElement for TextLineElement {
    type Element = Self;
    fn into_element(self) -> Self::Element {
        self
    }
}

impl Render for TextInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        let entity = cx.entity();

        div()
            .id("text-input")
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::handle_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    cx.stop_propagation();
                    crate::selectable_text::clear_selection();
                    window.focus(&this.focus_handle, cx);
                    let idx = this.index_for_mouse_x(event.position.x);
                    if event.click_count >= 3 {
                        this.select_all();
                        this.is_selecting = false;
                    } else if event.click_count == 2 {
                        this.selected_range = this.word_range_at(idx);
                        this.selection_reversed = false;
                        this.is_selecting = false;
                    } else if event.modifiers.shift {
                        this.select_to(idx);
                        this.is_selecting = true;
                    } else {
                        this.move_to(idx);
                        this.is_selecting = true;
                    }
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
                if this.is_selecting {
                    if event.dragging() {
                        let idx = this.index_for_mouse_x(event.position.x);
                        this.select_to(idx);
                        cx.notify();
                    } else {
                        this.is_selecting = false;
                    }
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _event: &MouseUpEvent, _, _| {
                    this.is_selecting = false;
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _event: &MouseUpEvent, _, _| {
                    this.is_selecting = false;
                }),
            )
            .flex_1()
            .min_w(px(160.0))
            .px(px(10.0))
            .py(px(7.0))
            .rounded(px(6.0))
            .bg(c(BG_INPUT))
            .border_1()
            .border_color(if focused {
                c(BORDER_ACCENT)
            } else {
                c(BORDER_DEFAULT)
            })
            .overflow_hidden()
            .cursor_text()
            .child(TextLineElement { input: entity })
    }
}
