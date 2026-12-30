//! Shared multi-line text layout helpers built on GPUI's `shape_text`.
//!
//! Both the message composer and the selectable Markdown blocks need the same
//! byte-offset <-> pixel-position mapping. GPUI returns one `WrappedLine` per
//! explicit `\n`-separated line; this module stacks them vertically and keeps
//! the byte ranges so cursor placement, hit testing and selection highlights
//! stay consistent even when a logical line wraps into several visual lines.

use std::ops::Range;

use gpui::{Bounds, Pixels, Point, SharedString, TextRun, Window, WrappedLine, point, px, size};

/// Word joiner (U+2060, 3 UTF-8 bytes) inserted before line-start-forbidden
/// CJK punctuation so the wrapping engine keeps the punctuation glued to the
/// preceding character instead of starting a new visual line with it.
pub const LINE_START_JOINER: char = '\u{2060}';
const LINE_START_JOINER_LEN: usize = 3;

/// CJK / full-width punctuation that must not begin a visual line.
pub fn is_forbidden_line_start_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。'
            | '、'
            | '；'
            | '：'
            | '！'
            | '？'
            | '）'
            | '》'
            | '】'
            | '」'
            | '』'
            | '〕'
            | '〉'
            | '］'
            | '｝'
            | '”'
            | '’'
            | '…'
            | '·'
    )
}

/// Transformed text plus the original byte offset of every inserted joiner.
pub(crate) struct ProtectedText {
    pub shaped: String,
    pub joins: Vec<usize>,
}

/// Insert U+2060 before line-start-forbidden CJK punctuation that directly
/// follows a non-whitespace character. Punctuation at the start of the text,
/// after a newline, or after whitespace is left untouched.
pub(crate) fn protect_line_start_punctuation(text: &str) -> ProtectedText {
    let mut shaped = String::with_capacity(text.len());
    let mut joins = Vec::new();
    let mut previous = None;
    for (index, ch) in text.char_indices() {
        let should_join = is_forbidden_line_start_punctuation(ch)
            && previous
                .is_some_and(|prev: char| !prev.is_whitespace() && prev != LINE_START_JOINER);
        if should_join {
            shaped.push(LINE_START_JOINER);
            joins.push(index);
        }
        shaped.push(ch);
        previous = Some(ch);
    }
    ProtectedText { shaped, joins }
}

/// Extend original-style runs by the joiner bytes assigned to the run that
/// contains each punctuation character.
fn adjust_runs_for_joins(runs: &[TextRun], joins: &[usize], shaped_len: usize) -> Vec<TextRun> {
    let mut adjusted = Vec::with_capacity(runs.len());
    let mut start = 0usize;
    for run in runs {
        let end = start + run.len;
        let joins_in_run = joins
            .iter()
            .filter(|join| **join >= start && **join < end)
            .count();
        let mut next = run.clone();
        next.len = run.len + joins_in_run * LINE_START_JOINER_LEN;
        if next.len > 0 {
            adjusted.push(next);
        }
        start = end;
    }
    let covered: usize = adjusted.iter().map(|run| run.len).sum();
    if covered < shaped_len {
        // Defensive: append any uncovered trailing bytes with the last style.
        if let Some(last) = adjusted.last().cloned() {
            let mut tail = last;
            tail.len = shaped_len - covered;
            adjusted.push(tail);
        }
    }
    adjusted
}

#[derive(Clone)]
pub struct LineEntry {
    /// Byte offset of the line start in the full original text.
    pub start: usize,
    /// Byte offset of the line end (exclusive, excluding the newline).
    pub end: usize,
    pub line: WrappedLine,
    /// Vertical offset of the first visual row of this entry.
    pub top: Pixels,
    pub height: Pixels,
    /// Local original byte offsets (relative to `start`) of inserted joiners.
    pub joins: Vec<usize>,
}

impl LineEntry {
    pub fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Map an original-text byte boundary (local to this line) to the shaped
    /// text index used by GPUI's `WrappedLine`.
    pub fn orig_to_shaped(&self, local_orig: usize) -> usize {
        let local = local_orig.min(self.len());
        let passed = self.joins.iter().filter(|join| **join < local).count();
        local + passed * LINE_START_JOINER_LEN
    }

    /// Map a shaped-text byte index (local to this line) back to the original
    /// text. Indices inside an inserted joiner map to the punctuation offset.
    pub fn shaped_to_orig(&self, local_shaped: usize) -> usize {
        let mut extra = 0usize;
        for join in &self.joins {
            let mapped = *join + extra;
            if local_shaped < mapped {
                break;
            }
            if local_shaped < mapped + LINE_START_JOINER_LEN {
                return *join;
            }
            extra += LINE_START_JOINER_LEN;
        }
        local_shaped.saturating_sub(extra).min(self.len())
    }
}

#[derive(Clone, Default)]
pub struct MultiLineLayout {
    pub entries: Vec<LineEntry>,
    pub height: Pixels,
    pub width: Pixels,
    pub line_height: Pixels,
    pub text_len: usize,
    /// Original (untransformed) text for byte-boundary clamping.
    pub text: SharedString,
}

impl MultiLineLayout {
    /// Height visible inside a viewport capped at `max_lines` visual rows.
    pub fn visible_height(&self, max_lines: usize) -> Pixels {
        let line_height = if f32::from(self.line_height) > 0.0 {
            self.line_height
        } else {
            px(20.0)
        };
        let cap = line_height * max_lines.max(1) as f32;
        let natural = if f32::from(self.height) > 0.0 {
            self.height
        } else {
            line_height
        };
        natural.min(cap).max(line_height)
    }

    fn entry_for_byte(&self, byte: usize) -> Option<&LineEntry> {
        if self.entries.is_empty() {
            return None;
        }
        for entry in &self.entries {
            if byte <= entry.end {
                return Some(entry);
            }
        }
        self.entries.last()
    }

    /// Pixel position relative to the text origin (top-left) for a byte offset.
    pub fn point_for_byte(&self, byte: usize) -> Option<Point<Pixels>> {
        let entry = self.entry_for_byte(byte)?;
        let local = byte.saturating_sub(entry.start).min(entry.len());
        let shaped = entry.orig_to_shaped(local);
        let p = entry.line.position_for_index(shaped, self.line_height)?;
        Some(point(p.x, entry.top + p.y))
    }

    /// Byte offset closest to a point relative to the text origin.
    pub fn byte_for_point(&self, position: Point<Pixels>) -> usize {
        if self.entries.is_empty() {
            return 0;
        }
        let mut chosen = self.entries.last().expect("entries checked non-empty");
        for entry in &self.entries {
            if position.y < entry.top + entry.height {
                chosen = entry;
                break;
            }
        }
        let local_y = (position.y - chosen.top).max(px(0.0));
        let local_x = position.x.max(px(0.0));
        let shaped_index = chosen
            .line
            .closest_index_for_position(point(local_x, local_y), self.line_height)
            .unwrap_or_else(|index| index);
        let mut local = chosen.shaped_to_orig(shaped_index).min(chosen.len());
        // Make sure the byte offset lands on a UTF-8 boundary of the original
        // line (joiners are transparent to callers, which only see original
        // byte offsets).
        let text = self
            .text
            .get(chosen.start..chosen.end)
            .unwrap_or(chosen.line.text.as_ref());
        while local > 0 && !text.is_char_boundary(local) {
            local -= 1;
        }
        chosen.start + local
    }

    /// Byte offset at the start of the line above / below `byte`.
    pub fn byte_on_adjacent_line(&self, byte: usize, down: bool) -> Option<usize> {
        let current_index = self
            .entries
            .iter()
            .position(|entry| byte <= entry.end)
            .unwrap_or(self.entries.len().saturating_sub(1));
        let target_index = if down {
            current_index + 1
        } else {
            current_index.checked_sub(1)?
        };
        let target = self.entries.get(target_index)?;
        let current = self.entries.get(current_index)?;
        // Preserve the horizontal column when possible.
        let column = byte.saturating_sub(current.start);
        let local = column.min(target.len());
        Some(target.start + local)
    }

    /// Highlight rectangles for a byte range, relative to `origin`.
    pub fn selection_rects(
        &self,
        range: Range<usize>,
        origin: Point<Pixels>,
    ) -> Vec<Bounds<Pixels>> {
        let mut rects = Vec::new();
        if range.start >= range.end {
            return rects;
        }
        for entry in &self.entries {
            if range.end <= entry.start || range.start >= entry.end {
                continue;
            }
            let local_start = range.start.max(entry.start) - entry.start;
            let local_end = range.end.min(entry.end) - entry.start;
            if local_start >= local_end {
                continue;
            }
            let len = entry.len();
            let mut boundaries = vec![0usize];
            for boundary in entry.line.wrap_boundaries() {
                if let Some(run) = entry.line.runs().get(boundary.run_ix)
                    && let Some(glyph) = run.glyphs.get(boundary.glyph_ix)
                {
                    let index = entry.shaped_to_orig(glyph.index).min(len);
                    if index > *boundaries.last().unwrap_or(&0) {
                        boundaries.push(index);
                    }
                }
            }
            if *boundaries.last().unwrap_or(&0) < len {
                boundaries.push(len);
            }
            for window in boundaries.windows(2) {
                let (s_start, s_end) = (window[0], window[1]);
                let start = local_start.max(s_start);
                let end = local_end.min(s_end);
                if start >= end {
                    continue;
                }
                let (Some(p1), Some(p2)) = (
                    entry
                        .line
                        .position_for_index(entry.orig_to_shaped(start), self.line_height),
                    entry
                        .line
                        .position_for_index(entry.orig_to_shaped(end), self.line_height),
                ) else {
                    continue;
                };
                let x1 = p1.x.min(p2.x);
                let x2 = p1.x.max(p2.x);
                if x2 <= x1 && start != end {
                    continue;
                }
                rects.push(Bounds::new(
                    point(origin.x + x1, origin.y + entry.top + p1.y),
                    size(x2 - x1, self.line_height),
                ));
            }
        }
        rects
    }

    pub fn caret_rect(&self, byte: usize, origin: Point<Pixels>) -> Option<Bounds<Pixels>> {
        let p = self.point_for_byte(byte)?;
        Some(Bounds::new(
            point(origin.x + p.x, origin.y + p.y),
            size(px(2.0), self.line_height),
        ))
    }
}

/// Shape text into a stacked layout. `runs` must cover the entire text,
/// including `\n` bytes (GPUI decrements the run length when skipping a
/// newline).
pub fn layout_text(
    window: &Window,
    text: SharedString,
    font_size: Pixels,
    runs: &[TextRun],
    wrap_width: Pixels,
    line_height: Pixels,
) -> MultiLineLayout {
    let text_len = text.len();
    let protected = protect_line_start_punctuation(text.as_ref());
    let shaped_len = protected.shaped.len();
    let shaped_text: SharedString = protected.shaped.into();
    let adjusted_runs = adjust_runs_for_joins(runs, &protected.joins, shaped_len);
    let shaped = window.text_system().shape_text(
        shaped_text,
        font_size,
        &adjusted_runs,
        Some(wrap_width.max(px(1.0))),
        None,
    );
    // Original explicit line boundaries (split on `\n`).
    let mut original_lines: Vec<(usize, usize)> = Vec::new();
    let mut cursor = 0usize;
    loop {
        match text[cursor..].find('\n') {
            Some(relative) => {
                let end = cursor + relative;
                original_lines.push((cursor, end));
                cursor = end + 1;
            }
            None => {
                original_lines.push((cursor, text_len));
                break;
            }
        }
    }
    let mut entries = Vec::new();
    let mut top = px(0.0);
    let mut max_width = px(0.0);
    if let Ok(lines) = shaped {
        for (line_index, line) in lines.into_iter().enumerate() {
            let (start, end) = original_lines
                .get(line_index)
                .copied()
                .unwrap_or((text_len, text_len));
            let joins: Vec<usize> = protected
                .joins
                .iter()
                .filter(|join| **join >= start && **join < end)
                .map(|join| *join - start)
                .collect();
            let height = line.size(line_height).height;
            max_width = max_width.max(line.size(line_height).width);
            entries.push(LineEntry {
                start,
                end,
                line,
                top,
                height,
                joins,
            });
            top += height;
        }
    }
    if entries.is_empty() {
        let height = line_height;
        entries.push(LineEntry {
            start: 0,
            end: 0,
            line: WrappedLine::default(),
            top: px(0.0),
            height,
            joins: Vec::new(),
        });
        top = height;
    }
    MultiLineLayout {
        entries,
        height: top,
        width: max_width,
        line_height,
        text_len,
        text,
    }
}

/// Build a single-style run list covering `text` byte-for-byte.
pub fn uniform_runs(text: &str, font: gpui::Font, color: gpui::Hsla) -> Vec<TextRun> {
    if text.is_empty() {
        return Vec::new();
    }
    vec![TextRun {
        len: text.len(),
        font,
        color,
        background_color: None,
        underline: None,
        strikethrough: None,
    }]
}

/// Normalize a byte offset into the given text to a char boundary.
pub fn clamp_to_char_boundary(text: &str, offset: usize) -> usize {
    let mut offset = offset.min(text.len());
    while offset > 0 && !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn byte_boundary_clamping_is_safe() {
        let text = "你好a";
        assert_eq!(clamp_to_char_boundary(text, 0), 0);
        assert_eq!(clamp_to_char_boundary(text, 1), 0);
        assert_eq!(clamp_to_char_boundary(text, 3), 3);
        assert_eq!(clamp_to_char_boundary(text, 4), 3);
        assert_eq!(clamp_to_char_boundary(text, 6), 6);
        assert_eq!(clamp_to_char_boundary(text, 99), text.len());
    }

    #[test]
    fn empty_layout_still_has_one_line_height() {
        let layout = MultiLineLayout::default();
        assert_eq!(layout.visible_height(6), px(20.0));
        assert_eq!(layout.byte_for_point(point(px(10.0), px(5.0))), 0);
        assert!(layout.point_for_byte(0).is_none());
        assert!(layout.caret_rect(0, Point::default()).is_none());
        assert!(layout.selection_rects(0..3, Point::default()).is_empty());
    }

    #[test]
    fn punctuation_protection_glues_mid_line_cjk_punctuation() {
        let protected = protect_line_start_punctuation("你好，世界。");
        assert_eq!(protected.shaped, "你好\u{2060}，世界\u{2060}。");
        // Original byte offsets of the comma and full stop.
        assert_eq!(protected.joins, vec![6, 15]);

        let consecutive = protect_line_start_punctuation("真的吗？！……");
        assert!(consecutive.shaped.contains("\u{2060}？"));
        assert!(consecutive.shaped.contains("\u{2060}！"));
        assert!(consecutive.shaped.contains("\u{2060}…"));
        assert_eq!(consecutive.joins.len(), 4);

        // A leading ellipsis is left alone; the second ellipsis in a run is
        // glued to the first so it cannot start a wrapped line.
        assert_eq!(protect_line_start_punctuation("……").joins, vec![3]);

        // Line-leading punctuation (start of text or right after a newline or
        // ASCII space) is not glued, and ASCII punctuation is untouched.
        for text in [
            "，开头不应处理",
            "上一行\n，下一行开头",
            "hello, world.",
            "你好 ，世界",
        ] {
            assert!(
                protect_line_start_punctuation(text).joins.is_empty(),
                "expected no joiner for {text:?}"
            );
        }
    }

    #[test]
    fn joiner_offsets_round_trip_between_original_and_shaped_text() {
        // "你好，世界" -> bytes: 你 0..3, 好 3..6, ， 6..9, 世 9..12, 界 12..15
        let entry = LineEntry {
            start: 0,
            end: 15,
            line: WrappedLine::default(),
            top: px(0.0),
            height: px(20.0),
            joins: vec![6],
        };
        assert_eq!(entry.orig_to_shaped(0), 0);
        assert_eq!(entry.orig_to_shaped(6), 6);
        assert_eq!(entry.orig_to_shaped(9), 12);
        assert_eq!(entry.orig_to_shaped(15), 18);

        assert_eq!(entry.shaped_to_orig(0), 0);
        assert_eq!(entry.shaped_to_orig(6), 6);
        // Inside the inserted joiner maps to the punctuation byte offset.
        assert_eq!(entry.shaped_to_orig(7), 6);
        assert_eq!(entry.shaped_to_orig(8), 6);
        // After the punctuation maps back to the original byte offset.
        assert_eq!(entry.shaped_to_orig(12), 9);
        assert_eq!(entry.shaped_to_orig(18), 15);

        for original in [0usize, 3, 6, 9, 12, 15] {
            let shaped = entry.orig_to_shaped(original);
            assert_eq!(
                entry.shaped_to_orig(shaped),
                original,
                "round trip failed at {original}"
            );
        }
    }
}
