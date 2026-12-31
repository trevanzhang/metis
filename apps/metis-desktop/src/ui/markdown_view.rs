//! Markdown rendering for conversation messages.
//!
//! Blocks are parsed with `crate::markdown` (pulldown-cmark GFM AST) and
//! painted with a custom `SelectableText` element so text can be selected with
//! the mouse while streaming continues to append to the same or a later
//! message. Selections are stored per message/block in `MetisView`; only
//! explicit user actions clear them.
//!
//! Every `SelectableText` consumes one `block_index`. `markdown_plain_blocks`
//! walks the same block tree in the same order (paragraph, heading, code,
//! list item blocks recursively, table cells row by row, quote blocks
//! recursively), so copied selections always match the rendered text.

use std::ops::Range;

use gpui::{
    AnyElement, App, Bounds, DispatchPhase, Element, ElementId, Entity, GlobalElementId, Hsla,
    InspectorElementId, InteractiveElement, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, SharedString, StrikethroughStyle, Style, TextAlign, TextRun,
    UnderlineStyle, Window, div, fill, point, prelude::*, px, transparent_black,
};

use super::super::markdown::{Block, StyledSpan, TableAlignment, parse_markdown};
use super::super::state::TextSelection;
use super::super::ui::theme::{
    MONO_FONT, accent, border_strong, code_bg, code_border, code_header_bg, code_inline_bg, cta_bg,
    cta_fg, divider, mono_font, quote_bg, selection_bg, surface, surface_hover, surface_subtle,
    table_border, table_head_bg, table_stripe_bg, text_muted, text_primary, text_secondary,
    ui_font,
};
use super::MetisView;
use super::text_layout::{MultiLineLayout, layout_text};

pub const BODY_FONT_SIZE: f32 = 14.0;
pub const BODY_LINE_HEIGHT: f32 = 23.5;

const TABLE_FONT_SIZE: f32 = 13.0;
const TABLE_LINE_HEIGHT: f32 = 20.0;
const TABLE_HEADER_FONT_SIZE: f32 = 12.0;
const TABLE_HEADER_LINE_HEIGHT: f32 = 18.0;

#[derive(Debug, Clone)]
pub struct LinkRange {
    pub range: Range<usize>,
    pub url: String,
}

#[derive(Debug, Clone, Default)]
pub struct InlineRuns {
    pub text: String,
    pub runs: Vec<TextRun>,
    pub links: Vec<LinkRange>,
}

fn push_run(
    out: &mut InlineRuns,
    text: &str,
    font: gpui::Font,
    color: Hsla,
    background_color: Option<Hsla>,
    underline: Option<UnderlineStyle>,
    strikethrough: Option<StrikethroughStyle>,
) {
    if text.is_empty() {
        return;
    }
    out.text.push_str(text);
    out.runs.push(TextRun {
        len: text.len(),
        font,
        color,
        background_color,
        underline,
        strikethrough,
    });
}

/// Convert flattened styled spans into GPUI runs covering the full text.
/// Bold/italic combine into weight BOLD + FontStyle::Italic, strikethrough,
/// inline code and safe links all map to real GPUI text decorations.
pub fn build_inline_runs_with_color(
    spans: &[StyledSpan],
    base_size: Pixels,
    bold_base: bool,
    base_color: Hsla,
) -> InlineRuns {
    let _ = base_size;
    let mut out = InlineRuns::default();
    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        let mut font = if span.code { mono_font() } else { ui_font() };
        if span.bold || (bold_base && !span.code) {
            font = font.bold();
        }
        if span.italic {
            font = font.italic();
        }
        let is_link = span.link.is_some();
        let color = if is_link { accent() } else { base_color };
        let background = if span.code {
            Some(code_inline_bg())
        } else {
            None
        };
        let underline = if is_link {
            Some(UnderlineStyle {
                color: Some(accent()),
                thickness: px(1.0),
                wavy: false,
            })
        } else {
            None
        };
        let strikethrough = if span.strikethrough {
            Some(StrikethroughStyle {
                thickness: px(1.0),
                color: Some(text_muted()),
            })
        } else {
            None
        };
        let start = out.text.len();
        push_run(
            &mut out,
            &span.text,
            font,
            color,
            background,
            underline,
            strikethrough,
        );
        if let Some(url) = &span.link {
            out.links.push(LinkRange {
                range: start..out.text.len(),
                url: url.clone(),
            });
        }
    }
    out
}

/// Convert inline spans using the primary text colour (top-level text).
pub fn build_inline_runs(spans: &[StyledSpan], base_size: Pixels, bold_base: bool) -> InlineRuns {
    build_inline_runs_with_color(spans, base_size, bold_base, text_primary())
}

fn code_block_runs(code: &str) -> InlineRuns {
    let mut out = InlineRuns::default();
    if !code.is_empty() {
        out.text.push_str(code);
        out.runs.push(TextRun {
            len: code.len(),
            font: gpui::font(MONO_FONT),
            color: text_primary(),
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    }
    out
}

fn inline_plain_text(spans: &[StyledSpan]) -> String {
    let mut out = String::new();
    for span in spans {
        out.push_str(&span.text);
    }
    out
}

fn table_columns(
    alignments: &[TableAlignment],
    headers: &[Vec<StyledSpan>],
    rows: &[Vec<Vec<StyledSpan>>],
) -> usize {
    let row_columns = rows.iter().map(|row| row.len()).max().unwrap_or(0);
    alignments.len().max(headers.len()).max(row_columns).max(1)
}

fn collect_plain_blocks(block: &Block, out: &mut Vec<String>) {
    match block {
        Block::Paragraph(spans) => out.push(inline_plain_text(spans)),
        Block::Heading { content, .. } => out.push(inline_plain_text(content)),
        Block::CodeBlock { code, .. } => out.push(code.clone()),
        Block::List { items, .. } => {
            for item in items {
                for nested in &item.blocks {
                    collect_plain_blocks(nested, out);
                }
            }
        }
        Block::Table {
            alignments,
            headers,
            rows,
        } => {
            let columns = table_columns(alignments, headers, rows);
            for col in 0..columns {
                out.push(
                    headers
                        .get(col)
                        .map(|cell| inline_plain_text(cell))
                        .unwrap_or_default(),
                );
            }
            for row in rows {
                for col in 0..columns {
                    out.push(
                        row.get(col)
                            .map(|cell| inline_plain_text(cell))
                            .unwrap_or_default(),
                    );
                }
            }
        }
        Block::BlockQuote(blocks) => {
            for nested in blocks {
                collect_plain_blocks(nested, out);
            }
        }
        Block::ThematicBreak => {}
    }
}

/// Plain text of every selectable block, in the exact order the renderer
/// assigns `block_index` values. Used for copying a drag selection.
pub fn markdown_plain_blocks(content: &str) -> Vec<String> {
    plain_blocks_from_ast(&parse_markdown(content))
}

pub(super) fn plain_blocks_from_ast(blocks: &[Block]) -> Vec<String> {
    let mut blocks_out = Vec::new();
    for block in blocks {
        collect_plain_blocks(block, &mut blocks_out);
    }
    blocks_out
}

/// Copyable/selectable text block element.
pub struct SelectableText {
    pub view: Entity<MetisView>,
    pub message_id: SharedString,
    pub block_index: usize,
    pub inline: InlineRuns,
    pub font_size: Pixels,
    pub line_height: Pixels,
    pub wrap_width: Pixels,
    pub selection: Option<TextSelection>,
}

impl IntoElement for SelectableText {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for SelectableText {
    type RequestLayoutState = MultiLineLayout;
    type PrepaintState = MultiLineLayout;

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
        let layout = layout_text(
            window,
            self.inline.text.clone().into(),
            self.font_size,
            &self.inline.runs,
            self.wrap_width,
            self.line_height,
        );
        let mut style = Style::default();
        // Exact text width lets bubbles shrink-wrap short messages while still
        // wrapping at the available width for long ones.
        style.size.width = layout.width.max(px(1.0)).into();
        style.size.height = layout.height.into();
        (window.request_layout(style, [], cx), layout)
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        request_layout.clone()
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        layout: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let origin = bounds.origin;
        if let Some(selection) = &self.selection
            && selection.message_id == self.message_id.as_ref()
            && selection.block_index == self.block_index
        {
            let range = selection.range();
            if range.start < range.end {
                for rect in layout.selection_rects(range, origin) {
                    window.paint_quad(fill(rect, selection_bg()));
                }
            }
        }
        for entry in &layout.entries {
            let pos = point(origin.x, origin.y + entry.top);
            let _ = entry
                .line
                .paint(pos, self.line_height, TextAlign::Left, None, window, cx);
        }

        // Register window-level mouse listeners for hit testing and drag
        // selection. They are cleared and re-registered on every frame paint.
        let layout_down = layout.clone();
        let bounds_down = bounds;
        let view_down = self.view.clone();
        let message_down: SharedString = self.message_id.clone();
        let block_index = self.block_index;
        window.on_mouse_event(move |event: &MouseDownEvent, phase, _window, cx| {
            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                return;
            }
            if !bounds_down.contains(&event.position) {
                return;
            }
            let local = point(
                event.position.x - bounds_down.origin.x,
                event.position.y - bounds_down.origin.y,
            );
            let byte = layout_down.byte_for_point(local);
            let shift = event.modifiers.shift;
            let message_id = message_down.clone();
            view_down.update(cx, |view, cx| {
                view.on_text_mouse_down(&message_id, block_index, byte, shift, cx);
            });
        });

        let layout_move = layout.clone();
        let bounds_move = bounds;
        let view_move = self.view.clone();
        let message_move: SharedString = self.message_id.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
            if phase != DispatchPhase::Bubble || !event.dragging() {
                return;
            }
            let local = point(
                event.position.x - bounds_move.origin.x,
                event.position.y - bounds_move.origin.y,
            );
            let byte = layout_move.byte_for_point(local);
            let message_id = message_move.clone();
            view_move.update(cx, |view, cx| {
                view.on_text_mouse_move(&message_id, block_index, byte, cx);
            });
        });

        let layout_up = layout.clone();
        let bounds_up = bounds;
        let view_up = self.view.clone();
        let message_up: SharedString = self.message_id.clone();
        let links_up = self.inline.links.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
            if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                return;
            }
            let local = point(
                event.position.x - bounds_up.origin.x,
                event.position.y - bounds_up.origin.y,
            );
            let byte = layout_up.byte_for_point(local);
            let inside = bounds_up.contains(&event.position);
            let link = if inside {
                links_up
                    .iter()
                    .find(|link| link.range.contains(&byte))
                    .map(|link| link.url.clone())
            } else {
                None
            };
            let message_id = message_up.clone();
            view_up.update(cx, |view, cx| {
                view.on_text_mouse_up(&message_id, block_index, byte, link, cx);
            });
        });
    }
}

/// Estimate column widths for a GFM table from cell display widths.
/// CJK/full-width characters count as two units; every column gets a minimum
/// width and remaining space is distributed proportionally so the table never
/// exceeds `wrap_width`.
fn table_column_widths(
    headers: &[Vec<StyledSpan>],
    rows: &[Vec<Vec<StyledSpan>>],
    columns: usize,
    wrap_width: f32,
) -> Vec<f32> {
    let columns = columns.max(1);
    let available = (wrap_width - 2.0).max(40.0);
    let min_col = 72.0_f32.min(available / columns as f32);
    let mut weights = vec![4usize; columns];
    let mut consider = |row: &[Vec<StyledSpan>]| {
        for (index, cell) in row.iter().enumerate() {
            if index < columns {
                let units: usize = inline_plain_text(cell)
                    .chars()
                    .map(|ch| if ch.is_ascii() { 1 } else { 2 })
                    .sum();
                weights[index] = weights[index].max(units.clamp(4, 48));
            }
        }
    };
    consider(headers);
    for row in rows {
        consider(row);
    }

    let mut widths = vec![0.0f32; columns];
    let mut remaining = available;
    let mut pending: Vec<usize> = (0..columns).collect();
    while !pending.is_empty() {
        let total: f32 = pending.iter().map(|&index| weights[index] as f32).sum();
        if total <= 0.0 {
            let share = remaining / pending.len() as f32;
            for &index in &pending {
                widths[index] = share.max(0.0);
            }
            break;
        }
        let below_min: Vec<usize> = pending
            .iter()
            .copied()
            .filter(|&index| remaining * weights[index] as f32 / total < min_col)
            .collect();
        if below_min.is_empty() {
            for &index in &pending {
                widths[index] = remaining * weights[index] as f32 / total;
            }
            break;
        }
        for &index in &below_min {
            widths[index] = min_col;
            remaining = (remaining - min_col).max(0.0);
        }
        pending.retain(|index| !below_min.contains(index));
        if remaining <= 0.0 {
            for &index in &pending {
                widths[index] = min_col;
            }
            break;
        }
    }
    widths
}

fn table_cell(
    ctx: &mut RenderCtx<'_>,
    spans: &[StyledSpan],
    width: f32,
    align: TableAlignment,
    header: bool,
    is_last_column: bool,
    base_color: Hsla,
) -> AnyElement {
    let (font_size, line_height) = if header {
        (TABLE_HEADER_FONT_SIZE, TABLE_HEADER_LINE_HEIGHT)
    } else {
        (TABLE_FONT_SIZE, TABLE_LINE_HEIGHT)
    };
    let mut inline = build_inline_runs_with_color(
        spans,
        px(font_size),
        header,
        if header { text_secondary() } else { base_color },
    );
    if header {
        for run in &mut inline.runs {
            run.font.weight = gpui::FontWeight::SEMIBOLD;
        }
    }
    let inner_width = (width - 24.0).max(24.0);
    let selector = ctx.selectable(inline, font_size, line_height, inner_width);
    let cell = div()
        .flex_none()
        .w(px(width))
        .px(px(12.0))
        .py(px(9.0))
        .flex()
        .flex_row()
        .items_start();
    let cell = match align {
        TableAlignment::Center => cell.justify_center(),
        TableAlignment::Right => cell.justify_end(),
        _ => cell.justify_start(),
    };
    let cell = if is_last_column {
        cell
    } else {
        cell.border_r_1().border_color(table_border())
    };
    cell.child(selector).into_any_element()
}

struct RenderCtx<'a> {
    view: &'a Entity<MetisView>,
    message_id: &'a str,
    selection: Option<&'a TextSelection>,
    copied_key: Option<&'a str>,
    block_index: usize,
}

impl RenderCtx<'_> {
    fn next_index(&mut self) -> usize {
        let index = self.block_index;
        self.block_index += 1;
        index
    }

    fn selectable(
        &mut self,
        inline: InlineRuns,
        font_size: f32,
        line_height: f32,
        wrap_width: f32,
    ) -> AnyElement {
        let block_index = self.next_index();
        SelectableText {
            view: self.view.clone(),
            message_id: self.message_id.to_string().into(),
            block_index,
            inline,
            font_size: px(font_size),
            line_height: px(line_height),
            wrap_width: px(wrap_width.max(1.0)),
            selection: self.selection.cloned(),
        }
        .into_any_element()
    }
}

fn render_blocks(
    ctx: &mut RenderCtx<'_>,
    blocks: &[Block],
    wrap_width: f32,
    base_color: Hsla,
    list_depth: usize,
) -> Vec<AnyElement> {
    blocks
        .iter()
        .filter_map(|block| render_block(ctx, block, wrap_width, base_color, list_depth))
        .collect()
}

fn render_block(
    ctx: &mut RenderCtx<'_>,
    block: &Block,
    wrap_width: f32,
    base_color: Hsla,
    list_depth: usize,
) -> Option<AnyElement> {
    match block {
        Block::Paragraph(spans) => {
            let inline = build_inline_runs_with_color(spans, px(BODY_FONT_SIZE), false, base_color);
            Some(ctx.selectable(inline, BODY_FONT_SIZE, BODY_LINE_HEIGHT, wrap_width))
        }
        Block::Heading { level, content } => {
            let (font_size, line_height) = match level {
                1 => (20.0, 28.0),
                2 => (18.0, 26.0),
                3 => (17.0, 25.0),
                _ => (16.0, 24.0),
            };
            let inline = build_inline_runs_with_color(content, px(font_size), true, text_primary());
            Some(ctx.selectable(inline, font_size, line_height, wrap_width))
        }
        Block::CodeBlock { language, code } => {
            let block_index = ctx.next_index();
            let key = format!("{}:{}", ctx.message_id, block_index);
            let copied = ctx.copied_key.is_some_and(|k| k == key);
            let copy_key = key.clone();
            let copy_code = code.clone();
            let copy_view = ctx.view.clone();
            let lang_label = language
                .clone()
                .filter(|l| !l.trim().is_empty())
                .unwrap_or_else(|| "code".to_string());
            let code_preview_key = format!("code-block-{key}");
            let card_width = wrap_width.max(80.0);
            let selector = SelectableText {
                view: ctx.view.clone(),
                message_id: ctx.message_id.to_string().into(),
                block_index,
                inline: code_block_runs(code),
                font_size: px(13.0),
                line_height: px(20.0),
                wrap_width: px((card_width - 24.0).max(60.0)),
                selection: ctx.selection.cloned(),
            };
            Some(
                div()
                    .id(gpui::ElementId::Name(code_preview_key.into()))
                    .flex()
                    .flex_col()
                    .w(px(card_width))
                    .rounded(px(12.0))
                    .bg(code_bg())
                    .border_1()
                    .border_color(code_border())
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px(px(12.0))
                            .py(px(6.0))
                            .bg(code_header_bg())
                            .border_b_1()
                            .border_color(code_border())
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(text_muted())
                                    .font_family(MONO_FONT)
                                    .child(lang_label),
                            )
                            .child(
                                div()
                                    .px(px(9.0))
                                    .py(px(3.0))
                                    .rounded(px(6.0))
                                    .bg(surface_subtle())
                                    .border_1()
                                    .border_color(code_border())
                                    .text_size(px(11.0))
                                    .text_color(if copied { accent() } else { text_secondary() })
                                    .hover(|style| {
                                        style.bg(surface_hover()).text_color(text_primary())
                                    })
                                    .cursor_pointer()
                                    .id(gpui::ElementId::Name(
                                        format!("copy-code-{}-{block_index}", ctx.message_id)
                                            .into(),
                                    ))
                                    .on_click(move |_event, _window, cx| {
                                        let key = copy_key.clone();
                                        let code = copy_code.clone();
                                        copy_view.update(cx, |view, cx| {
                                            view.copy_code_block(key, code, cx);
                                        });
                                    })
                                    .child(if copied { "已复制" } else { "复制" }),
                            ),
                    )
                    .child(div().px(px(13.0)).py(px(10.0)).child(selector))
                    .into_any_element(),
            )
        }
        Block::List {
            ordered,
            start,
            items,
        } => {
            let marker_width = if *ordered {
                let digits = (start + items.len().saturating_sub(1) as u64)
                    .to_string()
                    .len();
                (digits as f32 * 8.0 + 4.0).max(20.0)
            } else {
                14.0
            };
            let gap = 6.0;
            let content_width = (wrap_width - marker_width - gap).max(60.0);
            let mut rows: Vec<AnyElement> = Vec::new();
            for (index, item) in items.iter().enumerate() {
                let marker: AnyElement = if let Some(checked) = item.checked {
                    let (box_bg, box_border, mark_color): (Hsla, Hsla, Hsla) = if checked {
                        (cta_bg(), cta_bg(), cta_fg())
                    } else {
                        (transparent_black(), text_muted(), text_muted())
                    };
                    div()
                        .flex_none()
                        .w(px(marker_width))
                        .pt(px(4.5))
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .w(px(14.0))
                                .h(px(14.0))
                                .rounded(px(3.5))
                                .border_1()
                                .border_color(box_border)
                                .bg(box_bg)
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_size(px(10.0))
                                .text_color(mark_color)
                                .font_family("Microsoft YaHei UI")
                                .child(if checked { "✓" } else { "" }),
                        )
                        .into_any_element()
                } else {
                    let marker_text = if *ordered {
                        format!("{}.", start + index as u64)
                    } else {
                        match list_depth % 3 {
                            0 => "•".to_string(),
                            1 => "◦".to_string(),
                            _ => "▪".to_string(),
                        }
                    };
                    div()
                        .flex_none()
                        .w(px(marker_width))
                        .text_size(px(BODY_FONT_SIZE - 1.0))
                        .line_height(px(BODY_LINE_HEIGHT))
                        .text_color(text_secondary())
                        .font_family("Microsoft YaHei UI")
                        .child(marker_text)
                        .into_any_element()
                };
                let content_children =
                    render_blocks(ctx, &item.blocks, content_width, base_color, list_depth + 1);
                let content = div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w(px(0.0))
                    .gap(px(3.0))
                    .children(content_children);
                rows.push(
                    div()
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(gap))
                        .child(marker)
                        .child(content)
                        .into_any_element(),
                );
            }
            Some(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(5.0))
                    .w(px(wrap_width.max(80.0)))
                    .children(rows)
                    .into_any_element(),
            )
        }
        Block::Table {
            alignments,
            headers,
            rows,
        } => {
            let columns = table_columns(alignments, headers, rows);
            let widths = table_column_widths(headers, rows, columns, wrap_width);
            let table_width: f32 = widths.iter().sum::<f32>() + 2.0;
            let header_cells: Vec<AnyElement> = (0..columns)
                .map(|col| {
                    let spans: &[StyledSpan] =
                        headers.get(col).map(|cell| cell.as_slice()).unwrap_or(&[]);
                    let align = alignments
                        .get(col)
                        .copied()
                        .unwrap_or(TableAlignment::Default);
                    table_cell(
                        ctx,
                        spans,
                        widths[col],
                        align,
                        true,
                        col + 1 == columns,
                        base_color,
                    )
                })
                .collect();
            let header_row = div()
                .flex()
                .flex_row()
                .w(px(table_width))
                .bg(table_head_bg())
                .border_b_1()
                .border_color(table_border())
                .children(header_cells);
            let mut row_elements: Vec<AnyElement> = Vec::new();
            for (row_index, row) in rows.iter().enumerate() {
                let cells: Vec<AnyElement> = (0..columns)
                    .map(|col| {
                        let spans: &[StyledSpan] =
                            row.get(col).map(|cell| cell.as_slice()).unwrap_or(&[]);
                        let align = alignments
                            .get(col)
                            .copied()
                            .unwrap_or(TableAlignment::Default);
                        table_cell(
                            ctx,
                            spans,
                            widths[col],
                            align,
                            false,
                            col + 1 == columns,
                            base_color,
                        )
                    })
                    .collect();
                let row_div = div().flex().flex_row().w(px(table_width)).children(cells);
                let row_div = if row_index % 2 == 1 {
                    row_div.bg(table_stripe_bg())
                } else {
                    row_div
                };
                let row_div = if row_index + 1 == rows.len() {
                    row_div
                } else {
                    row_div.border_b_1().border_color(table_border())
                };
                row_elements.push(row_div.into_any_element());
            }
            Some(
                div()
                    .flex()
                    .flex_col()
                    .w(px(table_width))
                    .rounded(px(12.0))
                    .border_1()
                    .border_color(table_border())
                    .bg(surface())
                    .overflow_hidden()
                    .child(header_row)
                    .children(row_elements)
                    .into_any_element(),
            )
        }
        Block::BlockQuote(blocks) => {
            // Left accent bar + subtle quote wash, with roomy inner padding.
            let horizontal_padding = 24.0;
            let inner_width = (wrap_width - horizontal_padding).max(60.0);
            let inner = render_blocks(ctx, blocks, inner_width, text_secondary(), list_depth);
            Some(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .w(px(wrap_width.max(80.0)))
                    .border_l_2()
                    .border_color(border_strong())
                    .rounded_r(px(8.0))
                    .bg(quote_bg())
                    .pl(px(12.0))
                    .pr(px(12.0))
                    .py(px(8.0))
                    .children(inner)
                    .into_any_element(),
            )
        }
        Block::ThematicBreak => Some(
            div()
                .w(px(wrap_width.max(40.0)))
                .py(px(4.0))
                .child(div().w_full().h(px(1.0)).bg(divider()))
                .into_any_element(),
        ),
    }
}

/// Render a markdown document as a column of GPUI elements.
///
/// `wrap_width` is the available content width for paragraphs and headings.
/// `copied_key` is the code block key currently showing "复制成功".
pub fn render_markdown_blocks(
    view: &Entity<MetisView>,
    message_id: &str,
    content: &str,
    wrap_width: f32,
    selection: Option<&TextSelection>,
    copied_key: Option<&str>,
) -> AnyElement {
    render_parsed_blocks(
        view,
        message_id,
        &parse_markdown(content),
        wrap_width,
        selection,
        copied_key,
    )
}

pub(super) fn render_parsed_blocks(
    view: &Entity<MetisView>,
    message_id: &str,
    blocks: &[Block],
    wrap_width: f32,
    selection: Option<&TextSelection>,
    copied_key: Option<&str>,
) -> AnyElement {
    let mut ctx = RenderCtx {
        view,
        message_id,
        selection,
        copied_key,
        block_index: 0,
    };
    let mut children = render_blocks(&mut ctx, blocks, wrap_width.max(40.0), text_primary(), 0);
    if children.is_empty() {
        children.push(
            div()
                .text_size(px(BODY_FONT_SIZE))
                .text_color(text_muted())
                .child("")
                .into_any_element(),
        );
    }
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .items_start()
        .children(children)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paragraph_spans(content: &str) -> Vec<StyledSpan> {
        parse_markdown(content)
            .into_iter()
            .next()
            .map(|block| match block {
                Block::Paragraph(spans) => spans,
                _ => panic!("expected paragraph"),
            })
            .unwrap()
    }

    #[test]
    fn cached_selection_indices_follow_streaming_markup_changes() {
        let mut cache = crate::markdown::MarkdownCache::default();
        let mut content = String::new();
        for chunk in [
            "首段 **中文",
            "**。\n\n|甲|乙|\n",
            "|---|---|\n|1|2|\n\n",
            "> - 嵌套\n\n",
            "```rust\nlet a=1;",
            "\n```",
        ] {
            content.push_str(chunk);
            let parsed = cache.blocks("assistant", &content);
            assert_eq!(
                plain_blocks_from_ast(&parsed),
                markdown_plain_blocks(&content)
            );
        }
    }

    fn run_for_text<'a>(runs: &'a InlineRuns, text: &str) -> &'a TextRun {
        let mut cursor = 0usize;
        for run in &runs.runs {
            let end = cursor + run.len;
            if runs.text.get(cursor..end) == Some(text) {
                return run;
            }
            cursor = end;
        }
        panic!("no run for {text:?} in {:?}", runs.text);
    }

    #[test]
    fn inline_runs_cover_every_byte_and_track_links() {
        let spans = paragraph_spans("你好 **世界** `code` [链接](https://example.com/a)");
        let runs = build_inline_runs(&spans, px(15.0), false);
        let run_total: usize = runs.runs.iter().map(|run| run.len).sum();
        assert_eq!(run_total, runs.text.len());
        assert_eq!(runs.text, "你好 世界 code 链接");
        assert_eq!(runs.links.len(), 1);
        assert_eq!(&runs.text[runs.links[0].range.clone()], "链接");
        assert!(runs.links[0].url.starts_with("https://example.com"));
    }

    #[test]
    fn inline_runs_carry_italic_bold_strike_and_code_decorations() {
        let spans = paragraph_spans("*斜体* **加粗** ***粗斜*** ~~删除~~ `code`");
        let runs = build_inline_runs(&spans, px(15.0), false);
        let italic = run_for_text(&runs, "斜体");
        assert_eq!(italic.font.style, gpui::FontStyle::Italic);
        assert_ne!(italic.font.weight, gpui::FontWeight::BOLD);
        assert!(italic.strikethrough.is_none());

        let bold = run_for_text(&runs, "加粗");
        assert_eq!(bold.font.weight, gpui::FontWeight::BOLD);
        assert_eq!(bold.font.style, gpui::FontStyle::Normal);

        let bold_italic = run_for_text(&runs, "粗斜");
        assert_eq!(bold_italic.font.weight, gpui::FontWeight::BOLD);
        assert_eq!(bold_italic.font.style, gpui::FontStyle::Italic);

        let strike = run_for_text(&runs, "删除");
        assert!(strike.strikethrough.is_some());

        let code = run_for_text(&runs, "code");
        assert_eq!(code.font.family.as_ref(), MONO_FONT);
        assert!(code.background_color.is_some());
    }

    #[test]
    fn plain_blocks_match_render_order() {
        let blocks = markdown_plain_blocks(
            "段落\n\n# 标题\n\n- 第一项\n- 第二项\n\n```rust\nlet a = 1;\n```",
        );
        assert_eq!(
            blocks,
            vec!["段落", "标题", "第一项", "第二项", "let a = 1;"]
        );
    }

    #[test]
    fn plain_blocks_cover_nested_lists_quotes_tables_and_dividers() {
        let source = "\
开头 **加粗**

## 标题

1. 第一步
   - 嵌套 A
   - 嵌套 B
2. 第二步

> 引用内容
>
> - 引用列表项

| 列一 | 列二 |
| :--- | ---: |
| **甲** | `乙` |

---

结尾";
        let blocks = markdown_plain_blocks(source);
        assert_eq!(
            blocks,
            vec![
                "开头 加粗",
                "标题",
                "第一步",
                "嵌套 A",
                "嵌套 B",
                "第二步",
                "引用内容",
                "引用列表项",
                "列一",
                "列二",
                "甲",
                "乙",
                "结尾",
            ]
        );
    }

    #[test]
    fn plain_blocks_include_task_list_items_and_code_inside_items() {
        let source = "- [x] 完成\n- [ ] 未完成\n- 带代码\n\n  ```sh\n  echo ok\n  ```";
        let blocks = markdown_plain_blocks(source);
        assert_eq!(blocks, vec!["完成", "未完成", "带代码", "echo ok"]);
    }

    #[test]
    fn table_column_widths_are_positive_bounded_and_favour_long_columns() {
        let headers = vec![
            vec![StyledSpan {
                text: "短".into(),
                strikethrough: false,
                bold: false,
                italic: false,
                code: false,
                link: None,
            }],
            vec![StyledSpan {
                text: "很长的说明列内容".into(),
                strikethrough: false,
                bold: false,
                italic: false,
                code: false,
                link: None,
            }],
        ];
        let rows: Vec<Vec<Vec<StyledSpan>>> = Vec::new();
        let widths = table_column_widths(&headers, &rows, 2, 400.0);
        assert_eq!(widths.len(), 2);
        assert!(widths.iter().all(|w| *w >= 48.0));
        assert!(widths[1] > widths[0]);
        assert!((widths.iter().sum::<f32>() - 398.0).abs() < 1.0);

        // Many columns at a narrow width still stay positive and sum to the
        // available width.
        let widths = table_column_widths(&headers, &rows, 6, 200.0);
        assert_eq!(widths.len(), 6);
        assert!(widths.iter().all(|w| *w > 0.0));
        assert!(widths.iter().sum::<f32>() <= 198.5);
    }
}
