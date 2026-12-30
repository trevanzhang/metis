//! Markdown rendering for conversation messages.
//!
//! Blocks are parsed with `crate::markdown` and painted with a custom
//! `SelectableText` element so text can be selected with the mouse while
//! streaming continues to append to the same or a later message. Selections
//! are stored per message/block in `MetisView`; only explicit user actions
//! clear them.

use std::ops::Range;

use gpui::{
    AnyElement, App, Bounds, DispatchPhase, Element, ElementId, Entity, GlobalElementId, Hsla,
    InspectorElementId, InteractiveElement, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, SharedString, Style, TextAlign, TextRun, UnderlineStyle, Window, div,
    fill, point, prelude::*, px, rgba,
};

use super::super::markdown::{Block, Inline, parse_markdown};
use super::super::state::TextSelection;
use super::super::ui::theme::{
    MONO_FONT, accent, code_bg, code_header_bg, code_inline_bg, divider, mono_font, selection_bg,
    surface_hover, text_muted, text_primary, text_secondary, ui_font, ui_font_bold,
};
use super::MetisView;
use super::text_layout::{MultiLineLayout, layout_text};

pub const BODY_FONT_SIZE: f32 = 15.0;
pub const BODY_LINE_HEIGHT: f32 = 23.0;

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
) {
    if text.is_empty() {
        return;
    }
    let start = out.text.len();
    out.text.push_str(text);
    out.runs.push(TextRun {
        len: text.len(),
        font,
        color,
        background_color,
        underline,
        strikethrough: None,
    });
    let _ = start;
}

/// Convert inline Markdown nodes into styled runs covering the full text.
pub fn build_inline_runs(inlines: &[Inline], base_size: Pixels, bold_base: bool) -> InlineRuns {
    let _ = base_size;
    let mut out = InlineRuns::default();
    let base_font = if bold_base { ui_font_bold() } else { ui_font() };
    for inline in inlines {
        match inline {
            Inline::Text(text) => push_run(
                &mut out,
                text,
                base_font.clone(),
                text_primary(),
                None,
                None,
            ),
            Inline::Bold(text) => {
                push_run(&mut out, text, ui_font_bold(), text_primary(), None, None)
            }
            Inline::Code(text) => push_run(
                &mut out,
                text,
                mono_font(),
                text_primary(),
                Some(code_inline_bg()),
                None,
            ),
            Inline::Link { text, url } => {
                let start = out.text.len();
                push_run(
                    &mut out,
                    text,
                    ui_font(),
                    accent(),
                    None,
                    Some(UnderlineStyle {
                        color: Some(accent()),
                        thickness: px(1.0),
                        wavy: false,
                    }),
                );
                out.links.push(LinkRange {
                    range: start..out.text.len(),
                    url: url.clone(),
                });
            }
            Inline::LineBreak => push_run(
                &mut out,
                "\n",
                base_font.clone(),
                text_primary(),
                None,
                None,
            ),
        }
    }
    out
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

fn inline_plain_text(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            Inline::Text(text) | Inline::Bold(text) | Inline::Code(text) => out.push_str(text),
            Inline::Link { text, .. } => out.push_str(text),
            Inline::LineBreak => out.push('\n'),
        }
    }
    out
}

/// Plain text of every selectable block, in the exact order the renderer
/// assigns `block_index` values. Used for copying a drag selection.
pub fn markdown_plain_blocks(content: &str) -> Vec<String> {
    let mut blocks_out = Vec::new();
    for block in parse_markdown(content) {
        match block {
            Block::Paragraph(inlines) => blocks_out.push(inline_plain_text(&inlines)),
            Block::Heading { content, .. } => blocks_out.push(inline_plain_text(&content)),
            Block::List { items, .. } => {
                for item in items {
                    blocks_out.push(inline_plain_text(&item));
                }
            }
            Block::CodeBlock { code, .. } => blocks_out.push(code),
        }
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

/// Render a Markdown document as a column of GPUI elements.
///
/// `wrap_width` is the available content width for paragraphs and headings.
/// `copied_key` is the code block key currently showing "已复制".
pub fn render_markdown_blocks(
    view: &Entity<MetisView>,
    message_id: &str,
    content: &str,
    wrap_width: f32,
    selection: Option<&TextSelection>,
    copied_key: Option<&str>,
) -> AnyElement {
    let blocks = parse_markdown(content);
    let mut block_index = 0usize;
    let mut children: Vec<AnyElement> = Vec::new();

    for block in blocks {
        match block {
            Block::Paragraph(inlines) => {
                let inline = build_inline_runs(&inlines, px(BODY_FONT_SIZE), false);
                children.push(
                    SelectableText {
                        view: view.clone(),
                        message_id: message_id.to_string().into(),
                        block_index,
                        inline,
                        font_size: px(BODY_FONT_SIZE),
                        line_height: px(BODY_LINE_HEIGHT),
                        wrap_width: px(wrap_width),
                        selection: selection.cloned(),
                    }
                    .into_any_element(),
                );
                block_index += 1;
            }
            Block::Heading { level, content } => {
                let (font_size, line_height) = match level {
                    1 => (20.0, 28.0),
                    2 => (18.0, 26.0),
                    _ => (16.0, 24.0),
                };
                let inline = build_inline_runs(&content, px(font_size), true);
                children.push(
                    SelectableText {
                        view: view.clone(),
                        message_id: message_id.to_string().into(),
                        block_index,
                        inline,
                        font_size: px(font_size),
                        line_height: px(line_height),
                        wrap_width: px(wrap_width),
                        selection: selection.cloned(),
                    }
                    .into_any_element(),
                );
                block_index += 1;
            }
            Block::List { ordered, items } => {
                let marker_width = if ordered { 24.0 } else { 14.0 };
                let item_wrap = (wrap_width - marker_width - 6.0).max(60.0);
                let mut rows: Vec<AnyElement> = Vec::new();
                for (index, item) in items.into_iter().enumerate() {
                    let inline = build_inline_runs(&item, px(BODY_FONT_SIZE), false);
                    let marker = if ordered {
                        format!("{}.", index + 1)
                    } else {
                        "•".to_string()
                    };
                    let selector = SelectableText {
                        view: view.clone(),
                        message_id: message_id.to_string().into(),
                        block_index,
                        inline,
                        font_size: px(BODY_FONT_SIZE),
                        line_height: px(BODY_LINE_HEIGHT),
                        wrap_width: px(item_wrap),
                        selection: selection.cloned(),
                    };
                    rows.push(
                        div()
                            .flex()
                            .flex_row()
                            .items_start()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .flex_none()
                                    .w(px(marker_width))
                                    .text_size(px(BODY_FONT_SIZE - 1.0))
                                    .line_height(px(BODY_LINE_HEIGHT))
                                    .text_color(text_secondary())
                                    .font_family("Microsoft YaHei UI")
                                    .child(marker),
                            )
                            .child(selector)
                            .into_any_element(),
                    );
                    block_index += 1;
                }
                children.push(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .children(rows)
                        .into_any_element(),
                );
            }
            Block::CodeBlock { language, code } => {
                let key = format!("{message_id}:{block_index}");
                let copied = copied_key.is_some_and(|k| k == key);
                let copy_key = key.clone();
                let copy_code = code.clone();
                let copy_view = view.clone();
                let lang_label = language
                    .clone()
                    .filter(|l| !l.trim().is_empty())
                    .unwrap_or_else(|| "code".to_string());
                let code_preview_key = format!("code-block-{key}");
                let selector = SelectableText {
                    view: view.clone(),
                    message_id: message_id.to_string().into(),
                    block_index,
                    inline: code_block_runs(&code),
                    font_size: px(13.0),
                    line_height: px(20.0),
                    wrap_width: px((wrap_width - 24.0).max(60.0)),
                    selection: selection.cloned(),
                };
                children.push(
                    div()
                        .id(gpui::ElementId::Name(code_preview_key.into()))
                        .flex()
                        .flex_col()
                        .w(px(wrap_width.max(80.0)))
                        .rounded(px(8.0))
                        .bg(code_bg())
                        .border_1()
                        .border_color(divider())
                        .overflow_hidden()
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .px(px(10.0))
                                .py(px(5.0))
                                .bg(code_header_bg())
                                .border_b_1()
                                .border_color(divider())
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(text_muted())
                                        .font_family(MONO_FONT)
                                        .child(lang_label),
                                )
                                .child(
                                    div()
                                        .px(px(8.0))
                                        .py(px(3.0))
                                        .rounded(px(6.0))
                                        .bg(rgba(0xFFFFFF0D))
                                        .text_size(px(11.0))
                                        .text_color(if copied {
                                            accent()
                                        } else {
                                            text_secondary()
                                        })
                                        .hover(|style| style.bg(surface_hover()))
                                        .cursor_pointer()
                                        .id(gpui::ElementId::Name(
                                            format!("copy-code-{message_id}-{block_index}").into(),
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
                        .child(div().px(px(12.0)).py(px(9.0)).child(selector))
                        .into_any_element(),
                );
                block_index += 1;
            }
        }
    }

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

    #[test]
    fn inline_runs_cover_every_byte_and_track_links() {
        let inlines = parse_markdown("你好 **世界** `code` [链接](https://example.com/a)")
            .into_iter()
            .next()
            .map(|block| match block {
                Block::Paragraph(inlines) => inlines,
                _ => panic!("expected paragraph"),
            })
            .unwrap();
        let runs = build_inline_runs(&inlines, px(15.0), false);
        let total: usize = runs.runs.iter().map(|run| run.len).sum();
        assert_eq!(total, runs.text.len());
        assert_eq!(runs.text, "你好 世界 code 链接");
        assert_eq!(runs.links.len(), 1);
        assert_eq!(&runs.text[runs.links[0].range.clone()], "链接");
        assert!(runs.links[0].url.starts_with("https://example.com"));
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
}
