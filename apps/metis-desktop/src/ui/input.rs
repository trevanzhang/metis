//! Message composer state, layout and custom GPUI paint element.
//!
//! The composer is a single custom element because GPUI 0.2.2 has no
//! multi-line text input widget. It integrates with the native Windows IME
//! through `EntityInputHandler` (implemented on `MetisView`) and renders up
//! to six visible lines, scrolling internally afterwards.

use std::ops::Range;

use gpui::{
    App, Bounds, ContentMask, Element, ElementId, ElementInputHandler, Entity, FocusHandle,
    GlobalElementId, InspectorElementId, IntoElement, LayoutId, Pixels, Point, SharedString, Style,
    TextAlign, TextRun, UnderlineStyle, Window, fill, point, px, relative, size,
};
use unicode_segmentation::UnicodeSegmentation;

use super::MetisView;
use super::fields::{FieldId, display_byte_for_content, display_text};
use super::text_layout::{MultiLineLayout, clamp_to_char_boundary, layout_text};
use super::theme::{
    INPUT_MAX_LINES, OUTER_PADDING, selection_bg, text_placeholder, text_primary, text_secondary,
    ui_font,
};
use crate::state::ImeCommitGuard;

pub const INPUT_FONT_SIZE: f32 = 14.0;
pub const INPUT_LINE_HEIGHT: f32 = 21.0;
/// Fixed horizontal budget (DIP) outside the full-width input row inside the
/// two-row capsule: outer margins 2*20 + capsule horizontal padding 2*14.
pub const INPUT_HORIZONTAL_BUDGET: f32 = OUTER_PADDING * 2.0 + 28.0;

#[derive(Clone)]
pub struct InputState {
    pub content: String,
    /// UTF-8 byte range of the selected text.
    pub selected_range: Range<usize>,
    pub selection_reversed: bool,
    /// UTF-8 byte range of the active IME composition, if any.
    pub marked_range: Option<Range<usize>>,
    pub is_selecting: bool,
    pub scroll_offset: Pixels,
    pub commit_guard: ImeCommitGuard,
}

impl Default for InputState {
    fn default() -> Self {
        Self {
            content: String::new(),
            selected_range: 0..0,
            selection_reversed: false,
            marked_range: None,
            is_selecting: false,
            scroll_offset: px(0.0),
            commit_guard: ImeCommitGuard::default(),
        }
    }
}

impl InputState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    pub fn cursor_offset(&self) -> usize {
        if self.selection_reversed {
            self.selected_range.start
        } else {
            self.selected_range.end
        }
    }

    pub fn selected_text(&self) -> Option<&str> {
        if self.selected_range.is_empty() {
            None
        } else {
            self.content.get(self.selected_range.clone())
        }
    }

    pub fn is_composing(&self) -> bool {
        self.marked_range.is_some()
    }

    pub fn set_content(&mut self, text: impl Into<String>) {
        self.content = text.into();
        let end = self.content.len();
        self.selected_range = end..end;
        self.selection_reversed = false;
        self.marked_range = None;
        self.is_selecting = false;
        self.scroll_offset = px(0.0);
    }

    pub fn move_to(&mut self, offset: usize) {
        let offset = clamp_to_char_boundary(&self.content, offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
    }

    pub fn select_to(&mut self, offset: usize) {
        let offset = clamp_to_char_boundary(&self.content, offset);
        if self.selection_reversed {
            self.selected_range.start = offset;
        } else {
            self.selected_range.end = offset;
        }
        if self.selected_range.end < self.selected_range.start {
            self.selection_reversed = !self.selection_reversed;
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
    }

    pub fn select_all(&mut self) {
        self.selected_range = 0..self.content.len();
        self.selection_reversed = false;
    }

    /// Replace a byte range with `text`, returning the new cursor range.
    /// Clears the marked (IME composition) range.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str) -> Range<usize> {
        let start = clamp_to_char_boundary(&self.content, range.start);
        let end = clamp_to_char_boundary(&self.content, range.end).max(start);
        self.content.replace_range(start..end, text);
        let cursor = start + text.len();
        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.marked_range = None;
        self.selected_range.clone()
    }

    pub fn replace_selection(&mut self, text: &str) {
        let range = self.selected_range.clone();
        self.replace_range(range, text);
    }

    pub fn previous_boundary(&self, offset: usize) -> usize {
        let offset = clamp_to_char_boundary(&self.content, offset);
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    pub fn next_boundary(&self, offset: usize) -> usize {
        let offset = clamp_to_char_boundary(&self.content, offset);
        self.content
            .grapheme_indices(true)
            .find_map(|(idx, _)| (idx > offset).then_some(idx))
            .unwrap_or(self.content.len())
    }

    /// Byte range of the explicit line containing `offset`.
    pub fn line_bounds(&self, offset: usize) -> (usize, usize) {
        let offset = clamp_to_char_boundary(&self.content, offset);
        let start = self.content[..offset]
            .rfind('\n')
            .map(|index| index + 1)
            .unwrap_or(0);
        let end = self.content[offset..]
            .find('\n')
            .map(|index| offset + index)
            .unwrap_or(self.content.len());
        (start, end)
    }

    pub fn backspace(&mut self) {
        if self.selected_range.is_empty() {
            let cursor = self.cursor_offset();
            let prev = self.previous_boundary(cursor);
            if prev < cursor {
                self.replace_range(prev..cursor, "");
            }
        } else {
            self.replace_selection("");
        }
    }

    pub fn delete_forward(&mut self) {
        if self.selected_range.is_empty() {
            let cursor = self.cursor_offset();
            let next = self.next_boundary(cursor);
            if next > cursor {
                self.replace_range(cursor..next, "");
            }
        } else {
            self.replace_selection("");
        }
    }

    pub fn clamp_state(&mut self) {
        let len = self.content.len();
        let start = clamp_to_char_boundary(&self.content, self.selected_range.start.min(len));
        let end = clamp_to_char_boundary(&self.content, self.selected_range.end.min(len));
        self.selected_range = start.min(end)..start.max(end);
        if let Some(marked) = self.marked_range.clone() {
            let s = clamp_to_char_boundary(&self.content, marked.start.min(len));
            let e = clamp_to_char_boundary(&self.content, marked.end.max(s).min(len));
            self.marked_range = (s < e).then_some(s..e);
        }
    }
}

/// UTF-16 code unit offset for a UTF-8 byte offset.
pub fn utf16_from_utf8(text: &str, byte_offset: usize) -> usize {
    let mut offset = clamp_to_char_boundary(text, byte_offset);
    if offset > text.len() {
        offset = text.len();
    }
    text[..offset].encode_utf16().count()
}

/// UTF-8 byte offset for a UTF-16 code unit offset.
pub fn utf8_from_utf16(text: &str, utf16_offset: usize) -> usize {
    if utf16_offset == 0 {
        return 0;
    }
    let mut utf16_count = 0usize;
    for (byte_index, ch) in text.char_indices() {
        if utf16_count >= utf16_offset {
            return byte_index;
        }
        utf16_count += ch.len_utf16();
    }
    text.len()
}

#[derive(Clone)]
pub struct InputLayout {
    pub layout: MultiLineLayout,
    pub is_placeholder: bool,
    pub visible_height: Pixels,
    pub text_width: Pixels,
    pub masked: bool,
}

pub fn input_text_width(window_width: Pixels) -> Pixels {
    (f32::from(window_width) - INPUT_HORIZONTAL_BUDGET)
        .max(80.0)
        .into()
}

/// Shape the composer content (or placeholder) for this frame.
pub fn build_input_layout(
    window: &Window,
    input: &InputState,
    placeholder: &str,
    text_width: Pixels,
) -> InputLayout {
    build_field_layout(
        window,
        input,
        placeholder,
        false,
        INPUT_MAX_LINES,
        text_width,
    )
}

/// Shape a form/composer field, optionally masking the displayed text.
pub fn build_field_layout(
    window: &Window,
    input: &InputState,
    placeholder: &str,
    masked: bool,
    max_lines: usize,
    text_width: Pixels,
) -> InputLayout {
    let font_size = px(INPUT_FONT_SIZE);
    let line_height = px(INPUT_LINE_HEIGHT);
    let is_placeholder = input.content.is_empty();
    let (display, color) = if is_placeholder {
        (placeholder.to_string(), text_placeholder())
    } else {
        (display_text(&input.content, masked), text_primary())
    };
    let marked_range = if is_placeholder || masked {
        None
    } else {
        input.marked_range.clone()
    };
    let mut runs: Vec<TextRun> = Vec::new();
    if !is_placeholder {
        let font = ui_font();
        match marked_range {
            Some(marked) if marked.start < marked.end && marked.end <= display.len() => {
                let underline = UnderlineStyle {
                    color: Some(text_secondary()),
                    thickness: px(1.0),
                    wavy: false,
                };
                if marked.start > 0 {
                    runs.push(TextRun {
                        len: marked.start,
                        font: font.clone(),
                        color,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    });
                }
                runs.push(TextRun {
                    len: marked.end - marked.start,
                    font: font.clone(),
                    color,
                    background_color: None,
                    underline: Some(underline),
                    strikethrough: None,
                });
                if marked.end < display.len() {
                    runs.push(TextRun {
                        len: display.len() - marked.end,
                        font: font.clone(),
                        color,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    });
                }
            }
            _ => {
                if !display.is_empty() {
                    runs.push(TextRun {
                        len: display.len(),
                        font,
                        color,
                        background_color: None,
                        underline: None,
                        strikethrough: None,
                    });
                }
            }
        }
    } else if !display.is_empty() {
        runs.push(TextRun {
            len: display.len(),
            font: ui_font(),
            color,
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }
    let layout = layout_text(
        window,
        display.into(),
        font_size,
        &runs,
        text_width,
        line_height,
    );
    let visible_height = layout.visible_height(max_lines.max(1));
    InputLayout {
        layout,
        is_placeholder,
        visible_height,
        text_width,
        masked,
    }
}

impl InputState {
    /// Keep the caret inside the visible viewport while adjusting internal scroll.
    pub fn ensure_cursor_visible(&mut self, layout: &InputLayout) {
        let cursor = display_byte_for_content(&self.content, self.cursor_offset(), layout.masked);
        self.ensure_cursor_visible_at(layout, cursor);
    }

    pub fn ensure_cursor_visible_at(&mut self, layout: &InputLayout, cursor: usize) {
        let visible = layout.visible_height;
        let max_scroll = (layout.layout.height - visible).max(px(0.0));
        if f32::from(max_scroll) <= 0.0 {
            self.scroll_offset = px(0.0);
            return;
        }
        let Some(caret) = layout.layout.point_for_byte(cursor) else {
            return;
        };
        let top = caret.y;
        let bottom = caret.y + layout.layout.line_height;
        if top < self.scroll_offset {
            self.scroll_offset = top;
        } else if bottom > self.scroll_offset + visible {
            self.scroll_offset = bottom - visible;
        }
        self.scroll_offset = px(f32::from(self.scroll_offset).clamp(0.0, f32::from(max_scroll)));
    }

    pub fn scroll_by(&mut self, delta_y: f32, layout: &InputLayout) {
        let visible = layout.visible_height;
        let max_scroll = (layout.layout.height - visible).max(px(0.0));
        if f32::from(max_scroll) <= 0.0 {
            self.scroll_offset = px(0.0);
            return;
        }
        self.scroll_offset =
            px((f32::from(self.scroll_offset) + delta_y).clamp(0.0, f32::from(max_scroll)));
    }
}

pub struct InputElement {
    pub view: Entity<MetisView>,
    pub focus_handle: FocusHandle,
    pub field: FieldId,
    pub active: bool,
    pub layout: InputLayout,
    pub content: SharedString,
    pub selected_range: Range<usize>,
    pub cursor: usize,
    pub scroll_offset: Pixels,
    pub is_placeholder: bool,
    pub focused: bool,
}

impl IntoElement for InputElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for InputElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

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
        style.size.width = relative(1.0).into();
        style.size.height = self.layout.visible_height.into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if self.active {
            window.handle_input(
                &self.focus_handle,
                ElementInputHandler::new(bounds, self.view.clone()),
                cx,
            );
        }
        let origin = point(bounds.left(), bounds.top() - self.scroll_offset);
        let mask = Bounds::new(
            bounds.origin,
            size(bounds.size.width, self.layout.visible_height),
        );
        window.with_content_mask(Some(ContentMask { bounds: mask }), |window| {
            if !self.is_placeholder
                && self.selected_range.start < self.selected_range.end
                && self.selected_range.end <= self.content.len()
            {
                for rect in self
                    .layout
                    .layout
                    .selection_rects(self.selected_range.clone(), origin)
                {
                    window.paint_quad(fill(rect, selection_bg()));
                }
            }
            for entry in &self.layout.layout.entries {
                let pos = point(origin.x, origin.y + entry.top);
                let _ = entry.line.paint(
                    pos,
                    self.layout.layout.line_height,
                    TextAlign::Left,
                    None,
                    window,
                    cx,
                );
            }
            if self.focused
                && let Some(rect) = self.layout.layout.caret_rect(self.cursor, origin)
            {
                // Only paint the caret while it is inside the visible viewport.
                if rect.origin.y >= bounds.top() - px(1.0)
                    && rect.origin.y <= bounds.top() + self.layout.visible_height
                {
                    window.paint_quad(fill(rect, text_primary()));
                }
            }
        });
        let field = self.field;
        self.view.update(cx, |view, _cx| {
            view.record_field_bounds(field, bounds);
        });
    }
}

/// Convert a window-space mouse position into a byte offset inside the input.
pub fn byte_offset_for_mouse(
    content: &str,
    layout: &InputLayout,
    input_bounds: Option<Bounds<Pixels>>,
    scroll_offset: Pixels,
    position: Point<Pixels>,
) -> usize {
    let Some(bounds) = input_bounds else {
        return content.len();
    };
    let local = point(
        position.x - bounds.left(),
        position.y - bounds.top() + px(f32::from(scroll_offset)),
    );
    let byte = layout.layout.byte_for_point(local);
    clamp_to_char_boundary(content, byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_roundtrip_handles_cjk_and_surrogates() {
        let text = "你好a😀b";
        for (byte, _) in text
            .char_indices()
            .chain(std::iter::once((text.len(), ' ')))
        {
            let utf16 = utf16_from_utf8(text, byte);
            assert_eq!(utf8_from_utf16(text, utf16), byte);
        }
        // Surrogate pair counts as two UTF-16 code units.
        let emoji_byte = text.find('😀').unwrap();
        assert_eq!(
            utf16_from_utf8(text, emoji_byte + '😀'.len_utf8()) - utf16_from_utf8(text, emoji_byte),
            2
        );
    }

    #[test]
    fn editing_helpers_respect_graphemes_and_newlines() {
        let mut input = InputState::new();
        input.set_content("第一行\n第二行");
        let newline = input.content.find('\n').unwrap();
        input.move_to(newline);
        let (start, end) = input.line_bounds(input.cursor_offset());
        assert_eq!((start, end), (0, newline));

        // Backspace at the start of the second line removes the newline.
        input.move_to(newline + 1);
        input.backspace();
        let content = input.content.clone();
        assert_eq!(content, "第一行第二行");

        // Selection replacement clears the marked range.
        input.select_all();
        input.replace_selection("新草稿");
        assert_eq!(input.content, "新草稿");
        assert_eq!(input.selected_range, 9..9);
        assert!(input.marked_range.is_none());

        // Delete forward removes one grapheme cluster.
        input.set_content("e\u{301}x");
        input.move_to(0);
        input.delete_forward();
        assert_eq!(input.content, "x");
    }

    #[test]
    fn composer_metrics_follow_g5_scale_and_outer_padding() {
        assert_eq!(INPUT_FONT_SIZE, 14.0);
        assert_eq!(INPUT_LINE_HEIGHT, 21.0);
        assert_eq!(INPUT_HORIZONTAL_BUDGET, 68.0);
        assert_eq!(
            f32::from(input_text_width(px(480.0))),
            480.0 - INPUT_HORIZONTAL_BUDGET
        );
    }

    #[test]
    fn byte_offset_for_mouse_without_bounds_falls_back_to_end() {
        let input = InputState::new();
        let _ = input;
        let layout = InputLayout {
            layout: MultiLineLayout::default(),
            is_placeholder: false,
            visible_height: px(22.0),
            text_width: px(200.0),
            masked: false,
        };
        assert_eq!(
            byte_offset_for_mouse("abc", &layout, None, px(0.0), point(px(10.0), px(10.0))),
            3
        );
    }
}
