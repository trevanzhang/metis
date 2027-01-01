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
    COMPOSER_CAPSULE_PADDING_X, COMPOSER_OUTER_PADDING, INPUT_MAX_LINES, accent, accent_soft,
    selection_bg, text_placeholder, text_primary, text_secondary, ui_font,
};
use crate::state::ImeCommitGuard;

pub const INPUT_FONT_SIZE: f32 = 14.0;
pub const INPUT_LINE_HEIGHT: f32 = 21.0;
/// Fixed horizontal budget (DIP) outside the full-width input row inside the
/// two-row capsule: outer margins 2*10 + capsule horizontal padding 2*14.
pub const INPUT_HORIZONTAL_BUDGET: f32 =
    COMPOSER_OUTER_PADDING * 2.0 + COMPOSER_CAPSULE_PADDING_X * 2.0;

/// An atomic inline reference such as `#图片1`. Caret movement, selection,
/// replacement, backspace/delete all treat its byte range as one unit, and
/// the token is only registered when inserted from an attachment — hand typed
/// lookalike text never becomes a token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AtomicToken {
    pub id: String,
    pub label: String,
    pub range: Range<usize>,
}

/// A stable insertion point for asynchronous edits (for example a clipboard
/// image still decoding). Every `replace_range` keeps it anchored to the same
/// text boundary; deleting across it cancels the pending insertion.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputAnchor {
    pub id: String,
    pub offset: usize,
}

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
    pub atomic_tokens: Vec<AtomicToken>,
    pub anchors: Vec<InputAnchor>,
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
            atomic_tokens: Vec::new(),
            anchors: Vec::new(),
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
        self.atomic_tokens.clear();
        self.anchors.clear();
    }

    /// Snap an offset that falls strictly inside an atomic token to the
    /// nearer token boundary.
    pub fn snap_offset(&self, offset: usize) -> usize {
        let offset = clamp_to_char_boundary(&self.content, offset);
        for token in &self.atomic_tokens {
            if token.range.start < offset && offset < token.range.end {
                let to_start = offset - token.range.start;
                let to_end = token.range.end - offset;
                return if to_start <= to_end {
                    token.range.start
                } else {
                    token.range.end
                };
            }
        }
        offset
    }

    pub fn token_containing(&self, offset: usize) -> Option<&AtomicToken> {
        self.atomic_tokens
            .iter()
            .find(|token| token.range.start < offset && offset < token.range.end)
    }

    pub fn token_starting_at(&self, offset: usize) -> Option<&AtomicToken> {
        self.atomic_tokens
            .iter()
            .find(|token| token.range.start == offset)
    }

    pub fn token_ending_at(&self, offset: usize) -> Option<&AtomicToken> {
        self.atomic_tokens
            .iter()
            .find(|token| token.range.end == offset)
    }

    pub fn tokens_sorted(&self) -> Vec<AtomicToken> {
        let mut tokens = self.atomic_tokens.clone();
        tokens.sort_by_key(|token| token.range.start);
        tokens
    }

    pub fn move_to(&mut self, offset: usize) {
        let offset = self.snap_offset(offset);
        self.selected_range = offset..offset;
        self.selection_reversed = false;
    }

    pub fn select_to(&mut self, offset: usize) {
        let offset = self.snap_offset(offset);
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
    /// Clears the marked (IME composition) range. Any atomic token touched by
    /// the range is expanded and deleted whole; a collapsed insertion inside a
    /// token is snapped past it instead of splitting the reference.
    pub fn replace_range(&mut self, range: Range<usize>, text: &str) -> Range<usize> {
        let mut start = clamp_to_char_boundary(&self.content, range.start);
        let mut end = clamp_to_char_boundary(&self.content, range.end).max(start);
        if start == end {
            if let Some(token) = self.token_containing(start) {
                start = token.range.end;
                end = token.range.end;
            }
        } else {
            for token in &self.atomic_tokens {
                if token.range.start < end && token.range.end > start {
                    start = start.min(token.range.start);
                    end = end.max(token.range.end);
                }
            }
        }
        let old_len = end - start;
        let new_len = text.len();
        self.content.replace_range(start..end, text);
        self.atomic_tokens
            .retain(|token| !(token.range.start < end && token.range.end > start));
        let delta = new_len as isize - old_len as isize;
        for token in &mut self.atomic_tokens {
            if token.range.start >= end {
                let shifted = token.range.start as isize + delta;
                let shifted_end = token.range.end as isize + delta;
                token.range = (shifted.max(0) as usize)..(shifted_end.max(0) as usize);
            }
        }
        self.atomic_tokens.sort_by_key(|token| token.range.start);
        self.anchors.retain_mut(|anchor| {
            if start == end {
                // A collapsed insertion at the anchor keeps the anchor before
                // the newly typed text; insertions before it shift it.
                if anchor.offset > start {
                    anchor.offset = (anchor.offset as isize + delta).max(0) as usize;
                }
                true
            } else if anchor.offset >= end {
                anchor.offset = (anchor.offset as isize + delta).max(0) as usize;
                true
            } else if anchor.offset <= start {
                true
            } else {
                // The edit deleted/replaced text spanning this anchor.
                false
            }
        });
        let cursor = start + text.len();
        self.selected_range = cursor..cursor;
        self.selection_reversed = false;
        self.marked_range = None;
        self.selected_range.clone()
    }

    /// Create a stable insertion anchor at `offset` (clamped to the content
    /// and snapped outside any atomic token).
    pub fn add_anchor(&mut self, id: impl Into<String>, offset: usize) -> usize {
        let offset = self.snap_offset(offset.min(self.content.len()));
        self.anchors.push(InputAnchor {
            id: id.into(),
            offset,
        });
        offset
    }

    pub fn anchor_offset(&self, id: &str) -> Option<usize> {
        self.anchors
            .iter()
            .find(|anchor| anchor.id == id)
            .map(|anchor| anchor.offset)
    }

    pub fn remove_anchor(&mut self, id: &str) -> bool {
        let before = self.anchors.len();
        self.anchors.retain(|anchor| anchor.id != id);
        self.anchors.len() != before
    }

    /// Insert `text` at `offset` without replacing the user's current
    /// selection: the selection is shifted past the insertion when it was at
    /// or after `offset`. Anchors at the same offset shift past the inserted
    /// text so earlier pastes stay ahead of later ones.
    fn insert_at(&mut self, offset: usize, text: &str) -> Option<Range<usize>> {
        let len = self.content.len();
        let mut offset = clamp_to_char_boundary(&self.content, offset.min(len));
        if let Some(token) = self.token_containing(offset) {
            offset = token.range.end;
        }
        let selection = self.selected_range.clone();
        let reversed = self.selection_reversed;
        let inserted = self.replace_range(offset..offset, text);
        let delta = text.len();
        for anchor in &mut self.anchors {
            if anchor.offset == offset {
                anchor.offset = anchor.offset.saturating_add(delta);
            }
        }
        let adjust = |value: usize| {
            if value >= offset {
                value.saturating_add(delta)
            } else {
                value
            }
        };
        self.selected_range = adjust(selection.start)..adjust(selection.end);
        self.selection_reversed = reversed;
        Some(inserted)
    }

    /// Insert plain text at a specific offset while preserving the user's
    /// cursor/selection. Used by async paste fallbacks.
    pub fn insert_text_at(&mut self, offset: usize, text: &str) -> Option<Range<usize>> {
        self.insert_at(offset, text)
    }

    /// Insert an atomic token at a specific content offset (not the current
    /// selection), preserving the user's cursor/selection and shifting it
    /// past the inserted token when it was at or after `offset`.
    pub fn insert_token_at(
        &mut self,
        offset: usize,
        id: impl Into<String>,
        label: impl Into<String>,
    ) -> Option<Range<usize>> {
        let label = label.into();
        let cursor = self.insert_at(offset, &label)?;
        let range = (cursor.end - label.len())..cursor.end;
        self.atomic_tokens.push(AtomicToken {
            id: id.into(),
            label,
            range: range.clone(),
        });
        self.atomic_tokens.sort_by_key(|token| token.range.start);
        Some(range)
    }

    /// Replace the current selection with an atomic token reference. Returns
    /// the inserted token's range.
    pub fn insert_token(
        &mut self,
        id: impl Into<String>,
        label: impl Into<String>,
    ) -> Range<usize> {
        let label = label.into();
        let selection = self.selected_range.clone();
        let inserted = self.replace_range(selection, &label);
        let range = (inserted.start - label.len())..inserted.end;
        self.atomic_tokens.push(AtomicToken {
            id: id.into(),
            label,
            range: range.clone(),
        });
        self.atomic_tokens.sort_by_key(|token| token.range.start);
        range
    }

    /// Remove an atomic token (and its text) by id. Returns whether found.
    pub fn remove_token(&mut self, id: &str) -> bool {
        let Some(token) = self
            .atomic_tokens
            .iter()
            .find(|token| token.id == id)
            .cloned()
        else {
            return false;
        };
        self.replace_range(token.range, "");
        true
    }

    /// Restore validated token spans after `set_content`, e.g. when loading a
    /// persisted draft. Spans whose text no longer matches the label, fall
    /// outside the content, or overlap earlier tokens are discarded.
    pub fn restore_tokens(&mut self, tokens: Vec<AtomicToken>) {
        self.atomic_tokens.clear();
        let len = self.content.len();
        let mut accepted: Vec<AtomicToken> = Vec::new();
        for token in tokens {
            if token.range.start >= token.range.end || token.range.end > len {
                continue;
            }
            if !self.content.is_char_boundary(token.range.start)
                || !self.content.is_char_boundary(token.range.end)
            {
                continue;
            }
            if self.content.get(token.range.clone()) != Some(token.label.as_str()) {
                continue;
            }
            if accepted.iter().any(|existing| {
                token.range.start < existing.range.end && token.range.end > existing.range.start
            }) {
                continue;
            }
            accepted.push(token);
        }
        accepted.sort_by_key(|token| token.range.start);
        self.atomic_tokens = accepted;
    }

    pub fn replace_selection(&mut self, text: &str) {
        let range = self.selected_range.clone();
        self.replace_range(range, text);
    }

    pub fn previous_boundary(&self, offset: usize) -> usize {
        let offset = clamp_to_char_boundary(&self.content, offset);
        if let Some(token) = self
            .atomic_tokens
            .iter()
            .find(|token| token.range.start < offset && offset <= token.range.end)
        {
            return token.range.start;
        }
        self.content
            .grapheme_indices(true)
            .rev()
            .find_map(|(idx, _)| (idx < offset).then_some(idx))
            .unwrap_or(0)
    }

    pub fn next_boundary(&self, offset: usize) -> usize {
        let offset = clamp_to_char_boundary(&self.content, offset);
        if let Some(token) = self
            .atomic_tokens
            .iter()
            .find(|token| token.range.start <= offset && offset < token.range.end)
        {
            return token.range.end;
        }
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
            if let Some(token) = self.token_ending_at(cursor) {
                let range = token.range.clone();
                self.replace_range(range, "");
                return;
            }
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
            if let Some(token) = self.token_starting_at(cursor) {
                let range = token.range.clone();
                self.replace_range(range, "");
                return;
            }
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
        self.selected_range = self.snap_offset(start.min(end))..self.snap_offset(start.max(end));
        if self.selected_range.end < self.selected_range.start {
            self.selected_range = self.selected_range.end..self.selected_range.start;
        }
        if let Some(marked) = self.marked_range.clone() {
            let s = clamp_to_char_boundary(&self.content, marked.start.min(len));
            let e = clamp_to_char_boundary(&self.content, marked.end.max(s).min(len));
            self.marked_range = (s < e).then_some(s..e);
        }
        let tokens = self.atomic_tokens.clone();
        self.restore_tokens(tokens);
        let len = self.content.len();
        for anchor in &mut self.anchors {
            anchor.offset = clamp_to_char_boundary(&self.content, anchor.offset.min(len));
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
        let token_ranges: Vec<Range<usize>> = if masked {
            Vec::new()
        } else {
            input
                .atomic_tokens
                .iter()
                .filter(|token| {
                    token.range.start < token.range.end && token.range.end <= display.len()
                })
                .map(|token| token.range.clone())
                .collect()
        };
        if token_ranges.is_empty() {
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
        } else {
            let underline = marked_range
                .as_ref()
                .filter(|marked| marked.start < marked.end && marked.end <= display.len())
                .map(|_| UnderlineStyle {
                    color: Some(text_secondary()),
                    thickness: px(1.0),
                    wavy: false,
                });
            let mut cursor = 0usize;
            let push_segment = |runs: &mut Vec<TextRun>, start: usize, end: usize| {
                if end <= start {
                    return;
                }
                let in_token = token_ranges
                    .iter()
                    .any(|range| start >= range.start && end <= range.end);
                let is_marked = marked_range.as_ref().is_some_and(|marked| {
                    start < marked.end && end > marked.start && marked.start < marked.end
                });
                runs.push(TextRun {
                    len: end - start,
                    font: font.clone(),
                    color: if in_token { accent() } else { color },
                    background_color: in_token.then(accent_soft),
                    underline: if is_marked { underline } else { None },
                    strikethrough: None,
                });
            };
            for range in &token_ranges {
                if range.start > cursor {
                    push_segment(&mut runs, cursor, range.start);
                }
                push_segment(&mut runs, range.start, range.end);
                cursor = range.end;
            }
            if cursor < display.len() {
                push_segment(&mut runs, cursor, display.len());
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
    // `input_wrap` can be taller than the laid-out text (min_h 38px vs a single
    // 21px line). Clicks in that lower blank band belong to the last line's end
    // rather than feeding an out-of-line `y` into GPUI, which returns index 0
    // for unwrapped lines.
    if let Some(last) = layout.layout.entries.last()
        && local.y >= last.top + last.height
    {
        return clamp_to_char_boundary(content, last.end.min(content.len()));
    }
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
        assert_eq!(COMPOSER_OUTER_PADDING, 10.0);
        assert_eq!(COMPOSER_CAPSULE_PADDING_X, 14.0);
        assert_eq!(INPUT_HORIZONTAL_BUDGET, 48.0);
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

    #[test]
    fn clicks_in_lower_blank_band_below_single_line_map_to_text_end() {
        use super::super::text_layout::LineEntry;

        let text = "你好世界";
        let row = LineEntry {
            start: 0,
            end: text.len(),
            line: gpui::WrappedLine::default(),
            top: px(0.0),
            height: px(INPUT_LINE_HEIGHT),
            joins: Vec::new(),
        };
        let layout = InputLayout {
            layout: MultiLineLayout {
                entries: vec![row],
                height: px(INPUT_LINE_HEIGHT),
                width: px(120.0),
                line_height: px(INPUT_LINE_HEIGHT),
                text_len: text.len(),
                text: text.into(),
            },
            is_placeholder: false,
            visible_height: px(INPUT_LINE_HEIGHT),
            text_width: px(432.0),
            masked: false,
        };
        // `input_wrap` is 38px tall while text and InputElement are 21px tall.
        let wrap_bounds = Bounds::new(point(px(100.0), px(500.0)), size(px(432.0), px(38.0)));
        for y in [21.0, 24.0, 30.0, 37.5] {
            for x in [0.0, 30.0, 200.0] {
                assert_eq!(
                    byte_offset_for_mouse(
                        text,
                        &layout,
                        Some(wrap_bounds),
                        px(0.0),
                        point(px(100.0 + x), px(500.0 + y)),
                    ),
                    text.len(),
                    "click at ({x}, {y}) in lower blank band must land at text end"
                );
            }
        }
    }

    fn token(id: &str, label: &str, range: Range<usize>) -> AtomicToken {
        AtomicToken {
            id: id.into(),
            label: label.into(),
            range,
        }
    }

    fn token_ids(input: &InputState) -> Vec<String> {
        input
            .tokens_sorted()
            .into_iter()
            .map(|token| token.id)
            .collect()
    }

    #[test]
    fn atomic_reference_tokens_navigate_and_delete_as_whole_units() {
        let mut input = InputState::new();
        input.set_content("请对比 ");
        let first = input.insert_token("img-1", "#图片1");
        assert_eq!(first, 10..18);
        input.replace_selection(" ");
        input.insert_token("img-2", "#图片2");
        input.replace_selection(" ");
        input.insert_token("img-3", "#图片3");
        input.replace_selection(" 的差异");
        assert_eq!(input.content, "请对比 #图片1 #图片2 #图片3 的差异");
        assert_eq!(token_ids(&input), ["img-1", "img-2", "img-3"]);

        // Caret snaps to the nearer boundary when placed inside a token.
        input.move_to(first.start + 1);
        assert_eq!(input.cursor_offset(), first.start);
        input.move_to(first.start + 7);
        assert_eq!(input.cursor_offset(), first.end);
        // Navigation boundaries skip the entire token.
        assert_eq!(input.next_boundary(first.start + 1), first.end);
        assert_eq!(input.previous_boundary(first.end - 1), first.start);
        assert_eq!(input.next_boundary(first.start), first.end);
        assert_eq!(input.previous_boundary(first.end), first.start);

        // Deleting the middle reference removes its text and keeps the third
        // image's token aligned — never renumbering or reusing its slot.
        assert!(input.remove_token("img-2"));
        assert_eq!(input.content, "请对比 #图片1  #图片3 的差异");
        assert_eq!(token_ids(&input), ["img-1", "img-3"]);
        for token in input.tokens_sorted() {
            assert_eq!(
                input.content.get(token.range.clone()),
                Some(token.label.as_str())
            );
        }
        assert!(!input.remove_token("img-2"));

        // Backspace at a token end and Delete at a token start both remove
        // the whole atomic reference.
        let third_range = input
            .tokens_sorted()
            .into_iter()
            .find(|token| token.id == "img-3")
            .unwrap()
            .range;
        input.move_to(third_range.end);
        input.backspace();
        assert_eq!(input.content, "请对比 #图片1   的差异");
        assert_eq!(token_ids(&input), ["img-1"]);
        let first_range = input.tokens_sorted()[0].range.clone();
        input.move_to(first_range.start);
        input.delete_forward();
        assert_eq!(input.content, "请对比    的差异");
        assert!(input.atomic_tokens.is_empty());
    }

    #[test]
    fn selection_touching_a_token_expands_to_remove_it_whole() {
        let mut input = InputState::new();
        input.set_content("ab #图片1 cd");
        input.restore_tokens(vec![token("img-1", "#图片1", 3..11)]);
        input.move_to(1);
        // Endpoint inside the token snaps to the nearest boundary, then the
        // replacement range expands across the token it touches.
        input.select_to(10);
        assert_eq!(input.selected_range, 1..11);
        input.replace_selection("x");
        assert_eq!(input.content, "ax cd");
        assert!(input.atomic_tokens.is_empty());
    }

    #[test]
    fn collapsed_insert_inside_token_snaps_past_without_splitting() {
        let mut input = InputState::new();
        input.set_content("a #图片1 b");
        input.restore_tokens(vec![token("img-1", "#图片1", 2..10)]);
        let cursor = input.replace_range(5..5, "X");
        assert_eq!(cursor, 11..11);
        assert_eq!(input.content, "a #图片1X b");
        assert_eq!(input.atomic_tokens[0].range, 2..10);
    }

    #[test]
    fn ime_replace_range_keeps_later_tokens_aligned() {
        let mut input = InputState::new();
        input.set_content("请对比 #图片1");
        input.restore_tokens(vec![token("img-1", "#图片1", 10..18)]);
        let cursor = input.replace_range(0..10, "看图 ");
        assert_eq!(input.content, "看图 #图片1");
        assert_eq!(cursor, 7..7);
        assert_eq!(input.atomic_tokens[0].range, 7..15);
        assert_eq!(
            input.content.get(input.atomic_tokens[0].range.clone()),
            Some("#图片1")
        );
    }

    #[test]
    fn hand_typed_lookalikes_and_invalid_restored_spans_never_become_tokens() {
        let mut input = InputState::new();
        input.set_content("我手打了 #图片1 和 #图片2");
        assert!(
            input.atomic_tokens.is_empty(),
            "set_content must not tokenize"
        );
        input.replace_selection(" #图片2");
        assert!(input.atomic_tokens.is_empty());

        // Restore accepts only exact, in-bounds, non-overlapping spans.
        input.set_content("#图片1 #图片2");
        input.restore_tokens(vec![
            token("ok-1", "#图片1", 0..8),
            token("overlap", "#图片2", 4..15),
            token("wrong", "#图片1", 9..19),
            token("out-of-bounds", "#图片9", 9..40),
            token("not-boundary", "#图片2", 9..12),
        ]);
        assert_eq!(token_ids(&input), ["ok-1"]);

        input.set_content("#图片1 #图片2");
        input.restore_tokens(vec![
            token("img-1", "#图片1", 0..8),
            token("img-2", "#图片2", 9..17),
        ]);
        assert_eq!(token_ids(&input), ["img-1", "img-2"]);
    }

    #[test]
    fn anchor_survives_typing_and_cursor_moves_and_inserts_at_original_position() {
        let mut input = InputState::new();
        input.set_content("AB");
        input.move_to(1);
        let anchor = input.add_anchor("paste-1", input.cursor_offset());
        assert_eq!(anchor, 1);

        // Typing at the anchor keeps the anchor before the typed text.
        input.replace_selection("X");
        assert_eq!(input.content, "AXB");
        assert_eq!(input.anchor_offset("paste-1"), Some(1));

        // Typing before the anchor shifts it; the user's cursor is preserved
        // when the async paste inserts at the anchor.
        input.move_to(0);
        input.replace_selection("前");
        assert_eq!(input.content, "前AXB");
        assert_eq!(input.anchor_offset("paste-1"), Some(4));
        // Caret after the typed prefix (byte 3, before the anchor at byte 4)
        // stays put when the async paste lands after it.
        assert_eq!(input.selected_range, 3..3);
        let token_range = input
            .insert_token_at(4, "img-1", "#图片1")
            .expect("insert token at anchor");
        assert_eq!(input.content, "前A#图片1XB");
        assert_eq!(token_range, 4..12);
        assert_eq!(
            input
                .content
                .get(token_range)
                .map(str::to_string)
                .as_deref(),
            Some("#图片1")
        );
        assert_eq!(input.selected_range, 3..3);
        assert_eq!(input.atomic_tokens[0].range, 4..12);
    }

    #[test]
    fn anchors_preserve_paste_order_and_cancel_on_spanning_edits() {
        let mut input = InputState::new();
        input.set_content("cd");
        input.move_to(0);
        input.add_anchor("paste-1", 0);
        input.add_anchor("paste-2", 0);

        // First paste inserts, shifting the second anchor at the same offset.
        input.insert_token_at(0, "img-1", "#图片1");
        assert_eq!(input.anchor_offset("paste-2"), Some(8));
        input.insert_text_at(8, " ");
        input.insert_token_at(9, "img-2", "#图片2");
        assert_eq!(input.content, "#图片1 #图片2cd");
        assert_eq!(token_ids(&input), ["img-1", "img-2"]);
        // The caret was at the paste anchor, so it shifts past both pasted
        // references to the end of the inserted run.
        assert_eq!(input.selected_range, 17..17);

        // Deleting a range spanning an anchor cancels that pending paste;
        // deleting adjacent text keeps the anchor alive and shifted.
        input.set_content("abcd");
        input.add_anchor("drop", 2);
        input.add_anchor("keep", 2);
        input.replace_range(1..3, "X");
        assert_eq!(input.anchor_offset("drop"), None);
        assert_eq!(input.content, "aXd");
        // Backspace immediately before an anchor shifts it; Delete right after
        // it leaves it in place.
        input.set_content("abcd");
        input.add_anchor("back", 2);
        input.replace_range(1..2, "");
        assert_eq!(input.anchor_offset("back"), Some(1));
        input.add_anchor("fwd", 1);
        input.replace_range(1..2, "");
        assert_eq!(input.anchor_offset("fwd"), Some(1));
    }
}
