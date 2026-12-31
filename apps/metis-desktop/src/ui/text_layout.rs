//! Shared multi-line text layout helpers built on GPUI's text shaping.
//!
//! Both the message composer and the selectable Markdown blocks need the same
//! byte-offset <-> pixel-position mapping.
//!
//! # Line breaking
//!
//! GPUI's built-in wrapper (`shape_text(.., Some(wrap_width), ..)`) treats
//! every non-ASCII, non-space character as its own break opportunity. That
//! makes CJK punctuation such as `）`, `，` or `】` start a new visual line
//! (`（32 位上限` / `）造成的`). Inserting a Word Joiner (U+2060) does not fix
//! this on DirectWrite because the wrapper still records the joiner itself —
//! a zero-width non-word character — as a break opportunity right before the
//! punctuation.
//!
//! This module therefore performs its own CJK-aware wrapping (kinsoku shori):
//! - it shapes each explicit `\n`-delimited line once to read the real glyph
//!   advances from the platform text system,
//! - it computes visual line breaks with [`compute_wrap_breaks`], forbidding
//!   breaks before line-start-forbidden punctuation (closers, commas, full
//!   stops...) and after line-end-forbidden punctuation (openers, quotes...),
//! - it shapes each visual line separately (unwrapped) and stores one
//!   [`LineEntry`] per visual row.
//!
//! Because every row is shaped without GPUI wrapping, `LineEntry.start/end`
//! are exact original byte ranges and `byte_for_point`, `point_for_byte` and
//! `selection_rects` map directly to glyph indices with no synthetic
//! characters to strip.

use std::ops::Range;

use gpui::{Bounds, Pixels, Point, SharedString, TextRun, Window, WrappedLine, point, px, size};

/// Length in UTF-8 bytes of a legacy word joiner (U+2060), kept so
/// [`LineEntry`] can still round-trip synthetic joiner rows in tests.
const LINE_START_JOINER_LEN: usize = 3;

/// Punctuation that must never begin a visual line (kinsoku shori, 行首禁则).
///
/// Covers full-width CJK closers/commas/stops and their half-width ASCII
/// counterparts (a wrapped line must also not start with `)` or `,`).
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
            | '】'
            | '》'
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
            | '—'
            | ')'
            | ']'
            | '}'
            | '>'
            | ','
            | '.'
            | ';'
            | ':'
            | '!'
            | '?'
    )
}

/// Punctuation that must never end a visual line (行尾禁则): opening brackets
/// and opening quotes.
pub fn is_forbidden_line_end_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '（' | '('
            | '【'
            | '['
            | '《'
            | '<'
            | '「'
            | '『'
            | '〔'
            | '〈'
            | '［'
            | '｛'
            | '{'
            | '“'
            | '‘'
    )
}

/// Characters that behave like part of a word for wrapping purposes: Latin
/// letters/digits and the ASCII punctuation GPUI also keeps inside words. A
/// line break is never inserted between two of them.
fn is_wrap_word_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric()
        || matches!(
            ch,
            '-' | '_'
                | '.'
                | '\''
                | '$'
                | '%'
                | '@'
                | '#'
                | '^'
                | '~'
                | '='
                | ':'
                | ','
                | '+'
                | '/'
                | '\\'
                | '&'
                | '?'
                | '!'
                | ')'
                | ']'
                | '}'
        )
        || matches!(ch, '\u{00C0}'..='\u{024F}' | '\u{0400}'..='\u{04FF}')
}

fn is_combining_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
            | '\u{200D}'
            | '\u{FE0F}'
    )
}

/// Whether a visual line may break between `prev` and `cur`.
pub fn break_before_allowed(prev: char, cur: char) -> bool {
    if is_forbidden_line_start_punctuation(cur) {
        return false;
    }
    if is_forbidden_line_end_punctuation(prev) || is_forbidden_line_end_punctuation(cur) {
        return false;
    }
    if cur.is_whitespace() || is_combining_mark(cur) {
        return false;
    }
    if prev.is_whitespace() {
        return true;
    }
    if is_wrap_word_char(prev) && is_wrap_word_char(cur) {
        return false;
    }
    true
}

/// Compute visual line breaks for one explicit line.
///
/// `chars` holds `(byte_offset, char)` pairs in order, `x_starts[i]` and
/// `x_ends[i]` are the shaped horizontal start/end of char `i` (relative to
/// the line origin). The returned indices are char indices where a new visual
/// line starts (always `> 0`).
pub fn compute_wrap_breaks(
    chars: &[(usize, char)],
    x_starts: &[f32],
    x_ends: &[f32],
    wrap_width: f32,
) -> Vec<usize> {
    let mut breaks = Vec::new();
    if chars.is_empty() || wrap_width.is_nan() || wrap_width <= 0.0 {
        return breaks;
    }
    let mut line_start = 0usize;
    let mut k = 0usize;
    while k < chars.len() {
        let width = x_ends[k] - x_starts[line_start];
        if width <= wrap_width || k <= line_start {
            k += 1;
            continue;
        }

        // 1. Largest legal break at or before the overflowing character.
        let mut chosen = None;
        for b in (line_start + 1..=k).rev() {
            if break_before_allowed(chars[b - 1].1, chars[b].1) {
                chosen = Some(b);
                break;
            }
        }
        if let Some(b) = chosen {
            breaks.push(b);
            line_start = b;
            if k < line_start {
                k = line_start;
            }
            continue;
        }

        // 2. No legal break before `k`. Handle the kinsoku-forced cases.
        let prev = chars[k - 1].1;
        let cur = chars[k].1;
        if is_forbidden_line_start_punctuation(cur) || is_combining_mark(cur) {
            // Hanging punctuation: keep the closer on this line and break
            // after the short punctuation run that follows it.
            let lookahead_end = (k + 4).min(chars.len());
            let next_break =
                (k + 1..lookahead_end).find(|&b| break_before_allowed(chars[b - 1].1, chars[b].1));
            if let Some(b) = next_break {
                breaks.push(b);
                line_start = b;
                if k < line_start {
                    k = line_start;
                }
                continue;
            }
            // Push-out: move the preceding character down with the closer so
            // the closer still does not start the line.
            if k > line_start + 1 {
                breaks.push(k - 1);
                line_start = k - 1;
                continue;
            }
            // Single wide char followed by a closer: let it overflow instead
            // of orphaning punctuation.
            k += 1;
            continue;
        }
        if is_forbidden_line_end_punctuation(prev) {
            // Push the opening bracket/quote to the next line.
            if k > line_start + 1 {
                breaks.push(k - 1);
                line_start = k - 1;
                continue;
            }
            k += 1;
            continue;
        }
        if cur.is_whitespace() {
            // Prefer breaking after the trailing space (the overflowing space
            // stays invisible at the end of the current line).
            let next_break = (k + 1..(k + 2).min(chars.len()))
                .find(|&b| break_before_allowed(chars[b - 1].1, chars[b].1));
            if let Some(b) = next_break {
                breaks.push(b);
                line_start = b;
                if k < line_start {
                    k = line_start;
                }
            } else {
                k += 1;
            }
            continue;
        }
        // 3. Long unbreakable token: hard break before the overflowing char.
        breaks.push(k);
        line_start = k;
    }
    breaks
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
    /// Local original byte offsets (relative to `start`) of synthetic joiners
    /// present when shaping this entry (empty for rows laid out by this module).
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
    /// text. Indices inside a synthetic joiner map to the punctuation offset.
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

    /// Pick the visual row that owns `byte`. A soft-wrap boundary byte belongs
    /// to the start of the next row (the caret appears at the start of the
    /// wrapped line); a logical newline boundary stays at the end of its row.
    fn entry_for_byte(&self, byte: usize) -> Option<&LineEntry> {
        if self.entries.is_empty() {
            return None;
        }
        for (index, entry) in self.entries.iter().enumerate() {
            if byte < entry.end {
                return Some(entry);
            }
            if byte == entry.end {
                if let Some(next) = self.entries.get(index + 1)
                    && next.start == byte
                {
                    return Some(next);
                }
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

/// Slice `runs` (which cover `text[0..text_len]` byte-for-byte) to the byte
/// range `[start, end)`.
fn slice_runs(runs: &[TextRun], start: usize, end: usize) -> Vec<TextRun> {
    let mut out = Vec::new();
    let mut cursor = 0usize;
    for run in runs {
        let run_start = cursor;
        let run_end = cursor + run.len;
        cursor = run_end;
        if run.len == 0 || run_end <= start || run_start >= end {
            continue;
        }
        let overlap_start = run_start.max(start);
        let overlap_end = run_end.min(end);
        if overlap_end > overlap_start {
            let mut sliced = run.clone();
            sliced.len = overlap_end - overlap_start;
            out.push(sliced);
        }
    }
    out
}

/// Shape one unwrapped line segment through GPUI's text system.
fn shape_segment(window: &Window, text: &str, font_size: Pixels, runs: &[TextRun]) -> WrappedLine {
    let shaped =
        window
            .text_system()
            .shape_text(text.to_string().into(), font_size, runs, None, None);
    match shaped {
        Ok(mut lines) => {
            if lines.is_empty() {
                WrappedLine::default()
            } else {
                lines.remove(0)
            }
        }
        Err(_) => WrappedLine::default(),
    }
}

/// Compute char-index line breaks for an unwrapped shaped line.
fn compute_breaks_for_shaped_line(
    line: &WrappedLine,
    line_str: &str,
    wrap_width: f32,
) -> Vec<usize> {
    let line_width = f32::from(line.width());
    if line_width <= wrap_width || line_str.chars().nth(1).is_none() {
        return Vec::new();
    }
    let chars: Vec<(usize, char)> = line_str.char_indices().collect();
    let mut glyph_positions: Vec<(usize, f32)> = Vec::new();
    for run in line.runs() {
        for glyph in &run.glyphs {
            glyph_positions.push((glyph.index, f32::from(glyph.position.x)));
        }
    }
    glyph_positions.sort_by_key(|(index, _)| *index);

    let mut x_starts = Vec::with_capacity(chars.len());
    let mut glyph_cursor = 0usize;
    for &(byte_index, _) in &chars {
        while glyph_cursor < glyph_positions.len() && glyph_positions[glyph_cursor].0 < byte_index {
            glyph_cursor += 1;
        }
        let x = glyph_positions
            .get(glyph_cursor)
            .map(|(_, x)| *x)
            .unwrap_or(line_width);
        x_starts.push(x);
    }
    let mut x_ends = Vec::with_capacity(chars.len());
    for index in 0..chars.len() {
        let end = x_starts.get(index + 1).copied().unwrap_or(line_width);
        x_ends.push(end.max(x_starts[index]));
    }
    compute_wrap_breaks(&chars, &x_starts, &x_ends, wrap_width)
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
    let text_ref: &str = text.as_ref();
    let wrap_width_f = f32::from(wrap_width).max(1.0);
    let mut entries: Vec<LineEntry> = Vec::new();
    let mut top = px(0.0);
    let mut max_width = px(0.0);

    let mut line_start = 0usize;
    loop {
        let (line_end, next_start) = match text_ref[line_start..].find('\n') {
            Some(relative) => {
                let end = line_start + relative;
                (end, Some(end + 1))
            }
            None => (text_len, None),
        };
        let line_str = &text_ref[line_start..line_end];
        let line_runs = slice_runs(runs, line_start, line_end);
        if line_str.is_empty() {
            let shaped = shape_segment(window, "", font_size, &[]);
            let height = shaped.size(line_height).height;
            entries.push(LineEntry {
                start: line_start,
                end: line_end,
                line: shaped,
                top,
                height,
                joins: Vec::new(),
            });
            top += height;
        } else {
            let probe = shape_segment(window, line_str, font_size, &line_runs);
            let breaks = compute_breaks_for_shaped_line(&probe, line_str, wrap_width_f);
            if breaks.is_empty() {
                let size = probe.size(line_height);
                max_width = max_width.max(size.width);
                entries.push(LineEntry {
                    start: line_start,
                    end: line_end,
                    line: probe,
                    top,
                    height: size.height,
                    joins: Vec::new(),
                });
                top += size.height;
            } else {
                let char_bytes: Vec<usize> = line_str.char_indices().map(|(i, _)| i).collect();
                let mut segment_starts = Vec::with_capacity(breaks.len() + 1);
                segment_starts.push(0usize);
                for &char_index in &breaks {
                    if let Some(&byte_offset) = char_bytes.get(char_index)
                        && segment_starts.last().is_none_or(|last| *last < byte_offset)
                    {
                        segment_starts.push(byte_offset);
                    }
                }
                for (index, &segment_start) in segment_starts.iter().enumerate() {
                    let segment_end = segment_starts
                        .get(index + 1)
                        .copied()
                        .unwrap_or(line_str.len());
                    if segment_end <= segment_start {
                        continue;
                    }
                    let segment_text = &line_str[segment_start..segment_end];
                    let segment_runs = slice_runs(&line_runs, segment_start, segment_end);
                    let shaped = shape_segment(window, segment_text, font_size, &segment_runs);
                    let size = shaped.size(line_height);
                    max_width = max_width.max(size.width);
                    entries.push(LineEntry {
                        start: line_start + segment_start,
                        end: line_start + segment_end,
                        line: shaped,
                        top,
                        height: size.height,
                        joins: Vec::new(),
                    });
                    top += size.height;
                }
            }
        }

        match next_start {
            Some(next) => line_start = next,
            None => break,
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

    fn test_wrap(text: &str, wrap_width: f32) -> Vec<String> {
        let chars: Vec<(usize, char)> = text.char_indices().collect();
        let mut x_starts = Vec::with_capacity(chars.len());
        let mut x = 0.0f32;
        for &(_, ch) in &chars {
            x_starts.push(x);
            x += if ch.is_ascii() { 5.0 } else { 10.0 };
        }
        let x_ends: Vec<f32> = (0..chars.len())
            .map(|i| x_starts.get(i + 1).copied().unwrap_or(x).max(x_starts[i]))
            .collect();
        let breaks = compute_wrap_breaks(&chars, &x_starts, &x_ends, wrap_width);
        let mut lines = Vec::new();
        let mut start_byte = 0usize;
        for &char_index in &breaks {
            let byte = chars[char_index].0;
            lines.push(text[start_byte..byte].to_string());
            start_byte = byte;
        }
        lines.push(text[start_byte..].to_string());
        lines
    }

    fn assert_no_forbidden_line_starts(lines: &[String]) {
        for line in lines {
            if let Some(first) = line.chars().next() {
                assert!(
                    !is_forbidden_line_start_punctuation(first),
                    "line {line:?} starts with forbidden punctuation {first:?} in {lines:?}"
                );
            }
            if let Some(last) = line.chars().last() {
                assert!(
                    !is_forbidden_line_end_punctuation(last),
                    "line {line:?} ends with forbidden punctuation {last:?} in {lines:?}"
                );
            }
        }
    }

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
    fn forbidden_line_start_set_covers_every_required_punctuation() {
        for ch in [
            '）', ')', '】', ']', '》', '>', '」', '』', '}', '”', '’', '、', '，', '。', '：',
            '；', '！', '？', '…', '—', '·', ',', '.', ';', ':', '!', '?',
        ] {
            assert!(
                is_forbidden_line_start_punctuation(ch),
                "{ch:?} must not start a line"
            );
        }
        for ch in ['（', '(', '【', '[', '《', '「', '『', '{', '“', '‘'] {
            assert!(
                is_forbidden_line_end_punctuation(ch),
                "{ch:?} must not end a line"
            );
            assert!(
                !is_forbidden_line_start_punctuation(ch),
                "{ch:?} is allowed at line start"
            );
        }
        assert!(!is_forbidden_line_start_punctuation('中'));
        assert!(!is_forbidden_line_start_punctuation('a'));
        assert!(!is_forbidden_line_start_punctuation('1'));
    }

    #[test]
    fn break_rules_respect_words_and_kinsoku() {
        assert!(break_before_allowed('好', '世'));
        assert!(break_before_allowed(' ', 'a'));
        assert!(break_before_allowed('好', 'a'));
        assert!(!break_before_allowed('a', 'b'));
        assert!(!break_before_allowed('3', '.'));
        assert!(!break_before_allowed('.', '1'));
        assert!(!break_before_allowed('限', '）'));
        assert!(!break_before_allowed('）', '，'));
        assert!(!break_before_allowed('（', '3'));
        assert!(!break_before_allowed('a', ' '));
    }

    #[test]
    fn wrap_never_orphans_closing_parenthesis_to_line_start() {
        // The exact production regression: `（32 位上限` wrapped before `）`.
        let text = "WMI 字段（32 位上限）造成的";
        let lines = test_wrap(text, 100.0);
        assert!(lines.len() >= 2, "expected wrapping: {lines:?}");
        assert_no_forbidden_line_starts(&lines);
        assert!(lines.iter().any(|line| line.contains('）')), "{lines:?}");
        assert_eq!(lines.concat(), text);

        // `）` directly after digits/ASCII: no break opportunity inside `26300`,
        // so the closer hangs or pushes instead of starting a line.
        let text = "26300），系统区域";
        for width in [25.0, 30.0, 35.0, 40.0, 45.0] {
            let lines = test_wrap(text, width);
            assert_no_forbidden_line_starts(&lines);
            assert_eq!(lines.concat(), text, "width {width}");
        }

        // `（954 GB）` at the end of the text: closer must not be orphaned.
        let text = "模型参数（954 GB）";
        for width in [30.0, 45.0, 60.0, 70.0, 80.0] {
            let lines = test_wrap(text, width);
            assert_no_forbidden_line_starts(&lines);
            assert_eq!(lines.concat(), text, "width {width}");
        }
    }

    #[test]
    fn wrap_protects_all_forbidden_line_start_punctuation() {
        let punctuation = [
            '）', ')', '】', ']', '》', '>', '」', '』', '}', '”', '’', '、', '，', '。', '：',
            '；', '！', '？', '…', '—', '·', ',', '.', ';', ':', '!', '?',
        ];
        for ch in punctuation {
            let text = format!("这是一段用于测试避头尾的中文句子{ch}结束");
            for width in [30.0, 40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0] {
                let lines = test_wrap(&text, width);
                assert_no_forbidden_line_starts(&lines);
                assert_eq!(lines.concat(), text, "{ch:?} width {width}");
            }
        }
    }

    #[test]
    fn wrap_protects_opening_punctuation_at_line_end() {
        let openings = ['（', '(', '【', '[', '《', '「', '『', '{', '“', '‘'];
        for ch in openings {
            let text = format!("中文句子{ch}里面的内容还比较长需要换行");
            for width in [40.0, 50.0, 60.0, 70.0, 80.0, 90.0] {
                let lines = test_wrap(&text, width);
                assert_no_forbidden_line_starts(&lines);
                assert_eq!(lines.concat(), text, "{ch:?} width {width}");
            }
        }
    }

    #[test]
    fn wrap_keeps_words_intact_and_hard_breaks_long_tokens() {
        let lines = test_wrap("hello world, this is markdown", 80.0);
        assert_eq!(lines, vec!["hello world, ", "this is markdown"]);
        assert_no_forbidden_line_starts(&lines);

        let long = "https://example.com/very/long/path/without/spaces";
        let lines = test_wrap(long, 60.0);
        assert!(lines.len() > 1);
        assert_eq!(lines.concat(), long);
    }

    #[test]
    fn wrap_respects_explicit_short_lines() {
        let lines = test_wrap("中文内容", 500.0);
        assert_eq!(lines, vec!["中文内容"]);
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

    #[test]
    fn entry_for_byte_prefers_next_row_at_soft_wrap_boundary() {
        let row = |start: usize, end: usize, top: f32| LineEntry {
            start,
            end,
            line: WrappedLine::default(),
            top: px(top),
            height: px(20.0),
            joins: Vec::new(),
        };
        let mut layout = MultiLineLayout {
            entries: vec![row(0, 9, 0.0), row(9, 15, 20.0), row(16, 20, 40.0)],
            height: px(60.0),
            width: px(100.0),
            line_height: px(20.0),
            text_len: 20,
            text: "一二三四五\n六七八".into(),
        };
        // Byte 9 is a soft-wrap boundary: owned by the second row start.
        assert_eq!(layout.entry_for_byte(9).map(|e| e.start), Some(9));
        // Byte 15 is the end of row 2 and the next row starts at 16 (newline).
        assert_eq!(layout.entry_for_byte(15).map(|e| e.start), Some(9));
        // Byte 16 starts row 3.
        assert_eq!(layout.entry_for_byte(16).map(|e| e.start), Some(16));
        // Out-of-range clamps to the last row.
        assert_eq!(layout.entry_for_byte(99).map(|e| e.start), Some(16));
        // Adjacent-line navigation moves between visual rows.
        assert_eq!(layout.byte_on_adjacent_line(2, true), Some(11));
        assert_eq!(layout.byte_on_adjacent_line(11, false), Some(2));
        assert!(layout.byte_on_adjacent_line(2, false).is_none());
        // Selection rects over a default (empty) wrapped line stay empty.
        assert!(layout.selection_rects(0..9, Point::default()).is_empty());
        layout.entries.clear();
        assert_eq!(layout.byte_for_point(point(px(0.0), px(0.0))), 0);
        assert!(layout.point_for_byte(0).is_none());
    }
}
