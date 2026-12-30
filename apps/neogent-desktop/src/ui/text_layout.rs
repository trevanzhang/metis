//! Shared multi-line text layout helpers built on GPUI's `shape_text`.
//!
//! Both the message composer and the selectable Markdown blocks need the same
//! byte-offset <-> pixel-position mapping. GPUI returns one `WrappedLine` per
//! explicit `\n`-separated line; this module stacks them vertically and keeps
//! the byte ranges so cursor placement, hit testing and selection highlights
//! stay consistent even when a logical line wraps into several visual lines.

use std::ops::Range;

use gpui::{Bounds, Pixels, Point, SharedString, TextRun, Window, WrappedLine, point, px, size};

#[derive(Clone)]
pub struct LineEntry {
    /// Byte offset of the line start in the full text.
    pub start: usize,
    /// Byte offset of the line end (exclusive, excluding the newline).
    pub end: usize,
    pub line: WrappedLine,
    /// Vertical offset of the first visual row of this entry.
    pub top: Pixels,
    pub height: Pixels,
}

impl LineEntry {
    pub fn len(&self) -> usize {
        self.end.saturating_sub(self.start)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Default)]
pub struct MultiLineLayout {
    pub entries: Vec<LineEntry>,
    pub height: Pixels,
    pub width: Pixels,
    pub line_height: Pixels,
    pub text_len: usize,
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
        let p = entry.line.position_for_index(local, self.line_height)?;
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
        let local = chosen
            .line
            .closest_index_for_position(point(local_x, local_y), self.line_height)
            .unwrap_or_else(|index| index)
            .min(chosen.len());
        // Make sure the byte offset lands on a UTF-8 boundary of the line.
        let text = &chosen.line.text;
        let mut local = local.min(text.len());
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
                    let index = glyph.index.min(len);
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
                    entry.line.position_for_index(start, self.line_height),
                    entry.line.position_for_index(end, self.line_height),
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
    let shaped =
        window
            .text_system()
            .shape_text(text, font_size, runs, Some(wrap_width.max(px(1.0))), None);
    let mut entries = Vec::new();
    let mut top = px(0.0);
    let mut max_width = px(0.0);
    let mut offset = 0usize;
    if let Ok(lines) = shaped {
        for line in lines {
            let line_len = line.text.len();
            let start = offset;
            let end = start + line_len;
            let height = line.size(line_height).height;
            max_width = max_width.max(line.size(line_height).width);
            entries.push(LineEntry {
                start,
                end,
                line,
                top,
                height,
            });
            top += height;
            // Skip the `\n` byte between explicit lines.
            offset = end + 1;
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
        });
        top = height;
    }
    MultiLineLayout {
        entries,
        height: top,
        width: max_width,
        line_height,
        text_len,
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
}
