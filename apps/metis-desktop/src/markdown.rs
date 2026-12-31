//! GFM Markdown parser used by the message renderer.
//!
//! Parsing is delegated to `pulldown-cmark` with the GitHub Flavored Markdown
//! extensions we need (`ENABLE_TABLES`, `ENABLE_STRIKETHROUGH`,
//! `ENABLE_TASKLISTS`). Smart punctuation stays disabled so model output such
//! as code snippets, quotes and `--` flags is never rewritten.
//!
//! The parser builds a small, renderer-friendly AST:
//! - block nodes cover paragraphs, headings (H1-H6), fenced/indented code
//!   blocks, ordered/unordered lists with arbitrary nested blocks per item,
//!   GFM tables (alignments + inline-formatted cells), block quotes and
//!   thematic breaks;
//! - inline content is flattened into [`StyledSpan`] runs carrying `bold`,
//!   `italic`, `strikethrough`, `code` and safe `link` flags. Flattening lets
//!   the GPUI renderer emit exactly one `TextRun` per span while arbitrary
//!   combinations such as bold-italic links or struck-through code work.
//!
//! Bare `http(s)://` URLs are linkified after parsing (restricted to
//! `http://` / `https://`), and `<https://...>` autolinks are emitted by
//! `pulldown-cmark` natively. Malformed or still-streaming Markdown (for
//! example an unclosed fence or a half-written table) never panics: it
//! degrades to the closest valid block.

use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};
use std::collections::HashMap;
use std::rc::Rc;

/// Per-conversation syntax only. Layout, colors, selection and listeners
/// are rebuilt for the current window. The limits bound retained source
/// bytes and entry count, not the allocator footprint of the parsed tree.
#[derive(Default)]
pub struct MarkdownCache {
    entries: HashMap<String, (String, Rc<[Block]>)>,
    source_bytes: usize,
}

impl MarkdownCache {
    const MAX_ENTRIES: usize = 512;
    const MAX_SOURCE: usize = 1024 * 1024;

    pub fn blocks(&mut self, id: &str, content: &str) -> Rc<[Block]> {
        if let Some((source, blocks)) = self.entries.get(id)
            && source == content
        {
            return Rc::clone(blocks);
        }
        if let Some((old, _)) = self.entries.remove(id) {
            self.source_bytes -= old.len();
        }
        let blocks: Rc<[Block]> = parse_markdown(content).into();
        // Avoid cycling through the entire cache on each very long transcript.
        if self.entries.len() < Self::MAX_ENTRIES
            && content.len() <= Self::MAX_SOURCE - self.source_bytes
        {
            self.source_bytes += content.len();
            self.entries
                .insert(id.to_owned(), (content.to_owned(), Rc::clone(&blocks)));
        }
        blocks
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.source_bytes = 0;
    }
}

/// Text alignment of a GFM table column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableAlignment {
    Default,
    Left,
    Center,
    Right,
}

/// A single styled inline run. Adjacent runs with identical styling are
/// merged by the parser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub strikethrough: bool,
    pub code: bool,
    /// Present only for safe `http://` / `https://` links.
    pub link: Option<String>,
}

impl StyledSpan {
    #[cfg(test)]
    fn plain(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            bold: false,
            italic: false,
            strikethrough: false,
            code: false,
            link: None,
        }
    }
}

/// One item of a list, optionally a GFM task item and containing any number of
/// nested blocks (multiple paragraphs, nested lists, code blocks, quotes...).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    /// `Some(true)` for `- [x]`, `Some(false)` for `- [ ]`, `None` otherwise.
    pub checked: Option<bool>,
    pub blocks: Vec<Block>,
}

/// Block-level Markdown node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Paragraph(Vec<StyledSpan>),
    Heading {
        level: u8,
        content: Vec<StyledSpan>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<ListItem>,
    },
    Table {
        alignments: Vec<TableAlignment>,
        headers: Vec<Vec<StyledSpan>>,
        rows: Vec<Vec<Vec<StyledSpan>>>,
    },
    BlockQuote(Vec<Block>),
    ThematicBreak,
    CodeBlock {
        language: Option<String>,
        code: String,
    },
}

struct CodeBlockBuf {
    language: Option<String>,
    code: String,
}

enum Frame {
    BlockQuote {
        blocks: Vec<Block>,
    },
    List {
        ordered: bool,
        start: u64,
        items: Vec<ListItem>,
    },
    Item {
        checked: Option<bool>,
        blocks: Vec<Block>,
    },
    Table {
        alignments: Vec<TableAlignment>,
        headers: Vec<Vec<Vec<StyledSpan>>>,
        rows: Vec<Vec<Vec<StyledSpan>>>,
    },
}

#[derive(Default)]
struct ParserState {
    frames: Vec<Frame>,
    doc: Vec<Block>,
    spans: Vec<StyledSpan>,
    bold_depth: usize,
    italic_depth: usize,
    strike_depth: usize,
    link: Option<String>,
    heading_level: Option<u8>,
    code_block: Option<CodeBlockBuf>,
    table_row: Vec<Vec<StyledSpan>>,
}

impl ParserState {
    fn push_span(&mut self, text: &str, code: bool) {
        if text.is_empty() {
            return;
        }
        let span = StyledSpan {
            text: text.to_string(),
            bold: self.bold_depth > 0,
            italic: self.italic_depth > 0,
            strikethrough: self.strike_depth > 0,
            code,
            link: self.link.clone(),
        };
        if let Some(last) = self.spans.last_mut()
            && last.bold == span.bold
            && last.italic == span.italic
            && last.strikethrough == span.strikethrough
            && last.code == span.code
            && last.link == span.link
        {
            last.text.push_str(&span.text);
            return;
        }
        self.spans.push(span);
    }

    fn emit_block(&mut self, block: Block) {
        match self.frames.last_mut() {
            Some(Frame::Item { blocks, .. }) => blocks.push(block),
            Some(Frame::BlockQuote { blocks }) => blocks.push(block),
            Some(Frame::List { .. } | Frame::Table { .. }) => {
                // Defensive: lists only accept items and tables only accept
                // cells; never drop content if pulldown emits something odd.
                self.doc.push(block);
            }
            None => self.doc.push(block),
        }
    }

    /// Flush buffered inline spans as a paragraph into the current block
    /// container (this is how tight list items and HTML blocks are captured).
    fn flush_pending_paragraph(&mut self) {
        if self.spans.is_empty() {
            return;
        }
        let spans = linkify_spans(std::mem::take(&mut self.spans));
        if !spans.is_empty() {
            self.emit_block(Block::Paragraph(spans));
        }
    }

    fn finish_item(&mut self) {
        self.flush_pending_paragraph();
        let Some(Frame::Item { checked, blocks }) = self.frames.pop() else {
            return;
        };
        let item = ListItem { checked, blocks };
        if let Some(Frame::List { items, .. }) = self.frames.last_mut() {
            items.push(item);
        }
    }
}

fn heading_level_u8(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn table_alignment(alignment: Alignment) -> TableAlignment {
    match alignment {
        Alignment::None => TableAlignment::Default,
        Alignment::Left => TableAlignment::Left,
        Alignment::Center => TableAlignment::Center,
        Alignment::Right => TableAlignment::Right,
    }
}

fn code_language(kind: &CodeBlockKind<'_>) -> Option<String> {
    match kind {
        CodeBlockKind::Fenced(info) => info
            .split_whitespace()
            .next()
            .map(|lang| lang.trim_matches('`').to_string())
            .filter(|lang| !lang.is_empty()),
        CodeBlockKind::Indented => None,
    }
}

/// Parse a Markdown document into blocks.
pub fn parse_markdown(input: &str) -> Vec<Block> {
    let first = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let parser = Parser::new_ext(first, options);
    let mut state = ParserState::default();

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Paragraph => {
                    state.flush_pending_paragraph();
                }
                Tag::Heading { level, .. } => {
                    state.flush_pending_paragraph();
                    state.heading_level = Some(heading_level_u8(level));
                }
                Tag::BlockQuote(_) => {
                    state.flush_pending_paragraph();
                    state.frames.push(Frame::BlockQuote { blocks: Vec::new() });
                }
                Tag::CodeBlock(kind) => {
                    state.flush_pending_paragraph();
                    state.code_block = Some(CodeBlockBuf {
                        language: code_language(&kind),
                        code: String::new(),
                    });
                }
                Tag::List(start) => {
                    state.flush_pending_paragraph();
                    state.frames.push(Frame::List {
                        ordered: start.is_some(),
                        start: start.unwrap_or(1),
                        items: Vec::new(),
                    });
                }
                Tag::Item => {
                    state.flush_pending_paragraph();
                    state.frames.push(Frame::Item {
                        checked: None,
                        blocks: Vec::new(),
                    });
                }
                Tag::Table(alignments) => {
                    state.flush_pending_paragraph();
                    state.frames.push(Frame::Table {
                        alignments: alignments.into_iter().map(table_alignment).collect(),
                        headers: Vec::new(),
                        rows: Vec::new(),
                    });
                }
                Tag::TableHead => {
                    state.table_row.clear();
                }
                Tag::TableRow => {
                    state.table_row.clear();
                }
                Tag::TableCell => {
                    state.spans.clear();
                }
                Tag::Emphasis => state.italic_depth += 1,
                Tag::Strong => state.bold_depth += 1,
                Tag::Strikethrough => state.strike_depth += 1,
                Tag::Link { dest_url, .. } => {
                    state.link = if is_safe_link(&dest_url) {
                        Some(dest_url.to_string())
                    } else {
                        None
                    };
                }
                Tag::Image { .. } => {
                    // Render the alt text as plain text (no remote fetch, no
                    // link generated from an untrusted image URL).
                    state.link = None;
                }
                Tag::HtmlBlock
                | Tag::FootnoteDefinition(_)
                | Tag::MetadataBlock(_)
                | Tag::DefinitionList
                | Tag::DefinitionListTitle
                | Tag::DefinitionListDefinition
                | Tag::Superscript
                | Tag::Subscript => {}
            },
            Event::End(end) => match end {
                TagEnd::Paragraph => state.flush_pending_paragraph(),
                TagEnd::Heading(_) => {
                    let level = state.heading_level.take().unwrap_or(1);
                    let spans = linkify_spans(std::mem::take(&mut state.spans));
                    if !spans.is_empty() {
                        state.emit_block(Block::Heading {
                            level,
                            content: spans,
                        });
                    }
                }
                TagEnd::BlockQuote(_) => {
                    state.flush_pending_paragraph();
                    if let Some(Frame::BlockQuote { blocks }) = state.frames.pop() {
                        state.emit_block(Block::BlockQuote(blocks));
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some(buf) = state.code_block.take() {
                        let code = buf.code.strip_suffix('\n').unwrap_or(&buf.code).to_string();
                        state.emit_block(Block::CodeBlock {
                            language: buf.language,
                            code,
                        });
                    }
                }
                TagEnd::List(_) => {
                    if let Some(Frame::List {
                        ordered,
                        start,
                        items,
                    }) = state.frames.pop()
                        && !items.is_empty()
                    {
                        state.emit_block(Block::List {
                            ordered,
                            start,
                            items,
                        });
                    }
                }
                TagEnd::Item => state.finish_item(),
                TagEnd::Table => {
                    if let Some(Frame::Table {
                        alignments,
                        headers,
                        rows,
                    }) = state.frames.pop()
                    {
                        let headers = headers.into_iter().next().unwrap_or_default();
                        state.emit_block(Block::Table {
                            alignments,
                            headers,
                            rows,
                        });
                    }
                }
                TagEnd::TableHead => {
                    let header = std::mem::take(&mut state.table_row);
                    if let Some(Frame::Table { headers, .. }) = state.frames.last_mut() {
                        headers.push(header);
                    }
                }
                TagEnd::TableRow => {
                    let row = std::mem::take(&mut state.table_row);
                    if let Some(Frame::Table { rows, .. }) = state.frames.last_mut() {
                        rows.push(row);
                    }
                }
                TagEnd::TableCell => {
                    let cell = linkify_spans(std::mem::take(&mut state.spans));
                    state.table_row.push(cell);
                }
                TagEnd::Emphasis => state.italic_depth = state.italic_depth.saturating_sub(1),
                TagEnd::Strong => state.bold_depth = state.bold_depth.saturating_sub(1),
                TagEnd::Strikethrough => state.strike_depth = state.strike_depth.saturating_sub(1),
                TagEnd::Link => state.link = None,
                TagEnd::Image => state.link = None,
                TagEnd::HtmlBlock => state.flush_pending_paragraph(),
                TagEnd::FootnoteDefinition
                | TagEnd::MetadataBlock(_)
                | TagEnd::DefinitionList
                | TagEnd::DefinitionListTitle
                | TagEnd::DefinitionListDefinition
                | TagEnd::Superscript
                | TagEnd::Subscript => {}
            },
            Event::Text(text) => {
                if let Some(code) = state.code_block.as_mut() {
                    code.code.push_str(&text);
                } else {
                    state.push_span(&text, false);
                }
            }
            Event::Code(code) => state.push_span(&code, true),
            Event::InlineMath(math) | Event::DisplayMath(math) => state.push_span(&math, true),
            Event::Html(html) | Event::InlineHtml(html) => state.push_span(&html, false),
            Event::FootnoteReference(label) => {
                state.push_span(&format!("[{label}]"), false);
            }
            Event::SoftBreak | Event::HardBreak => state.push_span("\n", false),
            Event::Rule => {
                state.flush_pending_paragraph();
                state.emit_block(Block::ThematicBreak);
            }
            Event::TaskListMarker(checked) => {
                if let Some(Frame::Item { checked: slot, .. }) = state
                    .frames
                    .iter_mut()
                    .rev()
                    .find(|frame| matches!(frame, Frame::Item { .. }))
                {
                    *slot = Some(checked);
                }
            }
        }
    }

    state.flush_pending_paragraph();
    // Defensive: close any frames left open by an unexpected event stream.
    while let Some(frame) = state.frames.pop() {
        match frame {
            Frame::Item { checked, blocks } => {
                if let Some(Frame::List { items, .. }) = state.frames.last_mut() {
                    items.push(ListItem { checked, blocks });
                }
            }
            Frame::List {
                ordered,
                start,
                items,
            } => {
                if !items.is_empty() {
                    state.emit_block(Block::List {
                        ordered,
                        start,
                        items,
                    });
                }
            }
            Frame::BlockQuote { blocks } => state.emit_block(Block::BlockQuote(blocks)),
            Frame::Table {
                alignments,
                headers,
                rows,
            } => {
                let headers = headers.into_iter().next().unwrap_or_default();
                state.emit_block(Block::Table {
                    alignments,
                    headers,
                    rows,
                });
            }
        }
    }
    state.doc
}

/// Only http(s) links are opened externally; everything else is rendered as text.
pub fn is_safe_link(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && !lower.contains(char::is_whitespace)
}

/// Linkify bare `http(s)://` URLs inside plain spans. Spans that are already
/// code or already inside a link are left untouched. The URL stops at
/// whitespace or CJK/ASCII delimiters and drops trailing ASCII punctuation
/// that is far more likely to be sentence punctuation than part of the URL.
fn linkify_spans(spans: Vec<StyledSpan>) -> Vec<StyledSpan> {
    let mut out: Vec<StyledSpan> = Vec::with_capacity(spans.len());
    let mut push = |span: StyledSpan| {
        if span.text.is_empty() {
            return;
        }
        if let Some(last) = out.last_mut()
            && last.bold == span.bold
            && last.italic == span.italic
            && last.strikethrough == span.strikethrough
            && last.code == span.code
            && last.link == span.link
        {
            last.text.push_str(&span.text);
            return;
        }
        out.push(span);
    };
    for span in spans {
        if span.code || span.link.is_some() {
            push(span);
            continue;
        }
        let text = span.text.as_str();
        let mut cursor = 0usize;
        while cursor < text.len() {
            let rest = &text[cursor..];
            let Some(rel) = find_url_start(rest) else {
                push(StyledSpan {
                    text: rest.to_string(),
                    ..span.clone()
                });
                break;
            };
            if rel > 0 {
                push(StyledSpan {
                    text: rest[..rel].to_string(),
                    ..span.clone()
                });
            }
            let url_start = &rest[rel..];
            let scheme_len = if url_start.starts_with("https://") {
                "https://".len()
            } else {
                "http://".len()
            };
            let end = url_start
                .find(|c: char| is_url_terminator(c))
                .unwrap_or(url_start.len());
            let mut url = &url_start[..end];
            while let Some(last) = url.chars().last() {
                if matches!(last, '.' | ',' | ')' | ']' | ';' | ':' | '!' | '?') {
                    url = &url[..url.len() - last.len_utf8()];
                } else {
                    break;
                }
            }
            if url.len() > scheme_len {
                push(StyledSpan {
                    text: url.to_string(),
                    link: Some(url.to_string()),
                    ..span.clone()
                });
                cursor += rel + url.len();
            } else {
                // Not a usable URL; keep the scheme text verbatim and keep
                // scanning right after it.
                let keep = rel + scheme_len;
                push(StyledSpan {
                    text: rest[..keep].to_string(),
                    ..span.clone()
                });
                cursor += keep;
            }
        }
    }
    out
}

fn find_url_start(text: &str) -> Option<usize> {
    let http = text.find("http://");
    let https = text.find("https://");
    match (http, https) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn is_url_terminator(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '<' | '>'
                | '"'
                | '`'
                | '\''
                | '，'
                | '。'
                | '；'
                | '、'
                | '！'
                | '？'
                | '：'
                | '）'
                | '】'
                | '》'
                | '」'
                | '』'
                | '”'
                | '’'
                | '…'
        )
}

fn spans_plain_text(spans: &[StyledSpan]) -> String {
    let mut out = String::new();
    for span in spans {
        out.push_str(&span.text);
    }
    out
}

/// Flatten blocks to plain text (used for copy/selection and tests).
pub fn plain_text(blocks: &[Block]) -> String {
    let mut out = String::new();
    for (block_idx, block) in blocks.iter().enumerate() {
        if block_idx > 0 {
            out.push('\n');
        }
        out.push_str(&block_plain_text(block));
    }
    out
}

fn block_plain_text(block: &Block) -> String {
    match block {
        Block::Paragraph(spans) | Block::Heading { content: spans, .. } => spans_plain_text(spans),
        Block::List { items, .. } => {
            let mut out = String::new();
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push('\n');
                }
                for (block_idx, nested) in item.blocks.iter().enumerate() {
                    if block_idx > 0 {
                        out.push('\n');
                    }
                    out.push_str(&block_plain_text(nested));
                }
            }
            out
        }
        Block::Table { headers, rows, .. } => {
            let mut out = String::new();
            let mut first = true;
            for row in std::iter::once(headers).chain(rows) {
                if !first {
                    out.push('\n');
                }
                first = false;
                for (cell_idx, cell) in row.iter().enumerate() {
                    if cell_idx > 0 {
                        out.push('\t');
                    }
                    out.push_str(&spans_plain_text(cell));
                }
            }
            out
        }
        Block::BlockQuote(blocks) => plain_text(blocks),
        Block::ThematicBreak => String::new(),
        Block::CodeBlock { code, .. } => code.clone(),
    }
}

/// Collect every external link in document order.
pub fn extract_links(blocks: &[Block]) -> Vec<String> {
    let mut links = Vec::new();
    collect_links(blocks, &mut links);
    links
}

fn collect_links(blocks: &[Block], links: &mut Vec<String>) {
    fn collect_spans(spans: &[StyledSpan], links: &mut Vec<String>) {
        for span in spans {
            if let Some(url) = &span.link {
                links.push(url.clone());
            }
        }
    }
    for block in blocks {
        match block {
            Block::Paragraph(spans) | Block::Heading { content: spans, .. } => {
                collect_spans(spans, links)
            }
            Block::List { items, .. } => {
                for item in items {
                    collect_links(&item.blocks, links);
                }
            }
            Block::Table { headers, rows, .. } => {
                for cell in headers {
                    collect_spans(cell, links);
                }
                for row in rows {
                    for cell in row {
                        collect_spans(cell, links);
                    }
                }
            }
            Block::BlockQuote(blocks) => collect_links(blocks, links),
            Block::ThematicBreak | Block::CodeBlock { .. } => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_requires_exact_content_and_discards_old_trees() {
        let mut cache = MarkdownCache::default();
        let first = cache.blocks("m", "**甲**");
        assert!(Rc::ptr_eq(&first, &cache.blocks("m", "**甲**")));
        let replacement = cache.blocks("m", "**乙**");
        assert_eq!(&*replacement, parse_markdown("**乙**"));
        assert!(!Rc::ptr_eq(&first, &replacement));
        assert_eq!(cache.source_bytes, "**乙**".len());
        cache.clear();
        assert_eq!(cache.source_bytes, 0);
        assert!(!Rc::ptr_eq(&replacement, &cache.blocks("m", "**乙**")));
    }

    #[test]
    fn over_budget_documents_still_render_without_retaining_or_reusing_stale_text() {
        let mut cache = MarkdownCache::default();
        for i in 0..MarkdownCache::MAX_ENTRIES {
            cache.blocks(&i.to_string(), "a");
        }
        assert_eq!(&*cache.blocks("extra", "new"), parse_markdown("new"));
        assert!(!cache.entries.contains_key("extra"));
        let large = "x".repeat(MarkdownCache::MAX_SOURCE + 1);
        assert_eq!(&*cache.blocks("0", &large), parse_markdown(&large));
        assert!(!cache.entries.contains_key("0"));
        assert_eq!(cache.source_bytes, MarkdownCache::MAX_ENTRIES - 1);
    }

    fn paragraph_text(blocks: &[Block]) -> Vec<String> {
        blocks
            .iter()
            .filter_map(|block| match block {
                Block::Paragraph(spans) => Some(spans_plain_text(spans)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn paragraphs_are_split_by_blank_lines_and_soft_breaks_kept() {
        let blocks = parse_markdown("第一段\n继续\n\n第二段");
        assert_eq!(blocks.len(), 2);
        let Block::Paragraph(inlines) = &blocks[0] else {
            panic!("expected paragraph");
        };
        assert_eq!(inlines.len(), 1);
        assert_eq!(inlines[0].text, "第一段\n继续");
        assert_eq!(
            blocks[1],
            Block::Paragraph(vec![StyledSpan::plain("第二段")])
        );
    }

    #[test]
    fn parses_bold_inline_code_and_links() {
        let blocks =
            parse_markdown("请查看 **重点** 和 `code()`，详见 [文档](https://example.com/doc)。");
        let Block::Paragraph(inlines) = &blocks[0] else {
            panic!("expected paragraph");
        };
        assert!(
            inlines
                .iter()
                .any(|span| span.text == "重点" && span.bold && !span.italic)
        );
        assert!(
            inlines
                .iter()
                .any(|span| span.text == "code()" && span.code)
        );
        assert!(inlines.iter().any(|span| {
            span.text == "文档" && span.link.as_deref() == Some("https://example.com/doc")
        }));
        assert_eq!(extract_links(&blocks), vec!["https://example.com/doc"]);
    }

    #[test]
    fn parses_italic_bold_italic_and_strikethrough_combinations() {
        let blocks = parse_markdown("*斜体* **加粗** ***粗斜*** ~~删除~~ **粗~~删~~**");
        let Block::Paragraph(inlines) = &blocks[0] else {
            panic!("expected paragraph");
        };
        let find = |text: &str| {
            inlines
                .iter()
                .find(|span| span.text == text)
                .unwrap_or_else(|| panic!("missing span {text:?} in {inlines:?}"))
        };
        let italic = find("斜体");
        assert!(italic.italic && !italic.bold && !italic.strikethrough);
        let bold = find("加粗");
        assert!(bold.bold && !bold.italic);
        let both = find("粗斜");
        assert!(both.bold && both.italic);
        let strike = find("删除");
        assert!(strike.strikethrough && !strike.bold);
        let bold_strike = find("删");
        assert!(bold_strike.bold && bold_strike.strikethrough);
    }

    #[test]
    fn parses_fenced_code_block_with_language_and_no_inline_parsing() {
        let source = "前文\n\n```rust\nfn main() {\n    let x = **not bold**;\n}\n```\n\n后文";
        let blocks = parse_markdown(source);
        assert_eq!(blocks.len(), 3);
        assert_eq!(
            blocks[1],
            Block::CodeBlock {
                language: Some("rust".into()),
                code: "fn main() {\n    let x = **not bold**;\n}".into(),
            }
        );
        assert!(blocks[2] == Block::Paragraph(vec![StyledSpan::plain("后文")]));
    }

    #[test]
    fn unclosed_fence_consumes_rest_as_code() {
        let blocks = parse_markdown("```\nline1\nline2");
        assert_eq!(
            blocks,
            vec![Block::CodeBlock {
                language: None,
                code: "line1\nline2".into()
            }]
        );
    }

    #[test]
    fn parses_unordered_and_ordered_lists() {
        let blocks = parse_markdown("- 问个问题\n- 翻译文本\n\n1. 第一\n2. 第二");
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0],
            Block::List {
                ordered: false,
                start: 1,
                items: vec![
                    ListItem {
                        checked: None,
                        blocks: vec![Block::Paragraph(vec![StyledSpan::plain("问个问题")])]
                    },
                    ListItem {
                        checked: None,
                        blocks: vec![Block::Paragraph(vec![StyledSpan::plain("翻译文本")])]
                    }
                ]
            }
        );
        assert_eq!(
            blocks[1],
            Block::List {
                ordered: true,
                start: 1,
                items: vec![
                    ListItem {
                        checked: None,
                        blocks: vec![Block::Paragraph(vec![StyledSpan::plain("第一")])]
                    },
                    ListItem {
                        checked: None,
                        blocks: vec![Block::Paragraph(vec![StyledSpan::plain("第二")])]
                    }
                ]
            }
        );
    }

    #[test]
    fn parses_ordered_start_number() {
        let blocks = parse_markdown("3. 第三\n4. 第四");
        let Block::List { ordered, start, .. } = &blocks[0] else {
            panic!("expected list");
        };
        assert!(*ordered);
        assert_eq!(*start, 3);
    }

    #[test]
    fn parses_nested_lists_with_multiple_levels() {
        let source = "1. 第一步\n   - 子项 A\n   - 子项 B\n     1. 孙项 i\n2. 第二步";
        let blocks = parse_markdown(source);
        assert_eq!(blocks.len(), 1);
        let Block::List { ordered, items, .. } = &blocks[0] else {
            panic!("expected ordered list");
        };
        assert!(*ordered);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].blocks.len(), 2);
        assert!(matches!(items[0].blocks[0], Block::Paragraph(_)));
        let Block::List {
            ordered: nested_ordered,
            items: nested_items,
            ..
        } = &items[0].blocks[1]
        else {
            panic!("expected nested unordered list");
        };
        assert!(!*nested_ordered);
        assert_eq!(nested_items.len(), 2);
        assert!(matches!(
            nested_items[1].blocks.last(),
            Some(Block::List { ordered: true, .. })
        ));
        assert_eq!(items[1].blocks.len(), 1);
    }

    #[test]
    fn parses_task_list_items() {
        let blocks = parse_markdown("- [ ] 待办\n- [x] 已完成\n- 普通项");
        let Block::List { items, .. } = &blocks[0] else {
            panic!("expected list");
        };
        assert_eq!(items[0].checked, Some(false));
        assert_eq!(items[1].checked, Some(true));
        assert_eq!(items[2].checked, None);
        assert_eq!(
            items[0].blocks,
            vec![Block::Paragraph(vec![StyledSpan::plain("待办")])]
        );
    }

    #[test]
    fn parses_gfm_table_with_alignment_and_inline_styles() {
        let source = "\
| 项目 | 配置 | 说明 |
| :--- | :---: | ---: |
| **模型** | `gpt-5` | *快速* |
|  | [文档](https://example.com) | ~~旧~~ |
";
        let blocks = parse_markdown(source);
        assert_eq!(blocks.len(), 1);
        let Block::Table {
            alignments,
            headers,
            rows,
        } = &blocks[0]
        else {
            panic!("expected table, got {blocks:?}");
        };
        assert_eq!(
            alignments,
            &[
                TableAlignment::Left,
                TableAlignment::Center,
                TableAlignment::Right
            ]
        );
        assert_eq!(
            headers
                .iter()
                .map(|c| spans_plain_text(c))
                .collect::<Vec<_>>(),
            vec!["项目", "配置", "说明"]
        );
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0]
                .iter()
                .map(|c| spans_plain_text(c))
                .collect::<Vec<_>>(),
            vec!["模型", "gpt-5", "快速"]
        );
        assert!(rows[0][0].iter().any(|s| s.bold && s.text == "模型"));
        assert!(rows[0][1].iter().any(|s| s.code && s.text == "gpt-5"));
        assert!(rows[0][2].iter().any(|s| s.italic && s.text == "快速"));
        assert!(rows[1][0].is_empty(), "empty cell preserved");
        assert!(
            rows[1][1]
                .iter()
                .any(|s| s.link.as_deref() == Some("https://example.com"))
        );
        assert!(rows[1][2].iter().any(|s| s.strikethrough && s.text == "旧"));
    }

    #[test]
    fn incomplete_streaming_table_degrades_to_paragraph() {
        let blocks = parse_markdown("| 项目 | 配置 |\n| 模型 |");
        assert_eq!(blocks.len(), 1);
        assert!(matches!(blocks[0], Block::Paragraph(_)));
        assert!(plain_text(&blocks).contains("项目"));
        assert!(plain_text(&blocks).contains("模型"));

        // Header + delimiter without body rows is still a valid table.
        let blocks = parse_markdown("| 项目 | 配置 |\n| --- | --- |");
        assert!(matches!(blocks[0], Block::Table { .. }));
    }

    #[test]
    fn parses_block_quotes_and_thematic_breaks() {
        let source = "> 引用 **重点**\n>\n> - 项一\n\n---\n\n后文";
        let blocks = parse_markdown(source);
        assert_eq!(blocks.len(), 3);
        let Block::BlockQuote(inner) = &blocks[0] else {
            panic!("expected blockquote");
        };
        assert_eq!(inner.len(), 2);
        assert!(matches!(inner[0], Block::Paragraph(_)));
        assert!(matches!(inner[1], Block::List { .. }));
        assert_eq!(blocks[1], Block::ThematicBreak);
        assert_eq!(blocks[2], Block::Paragraph(vec![StyledSpan::plain("后文")]));
    }

    #[test]
    fn list_item_contains_multiple_blocks_including_code() {
        let source = "- 第一段\n\n  第二段\n\n  ```bash\n  echo hi\n  ```\n";
        let blocks = parse_markdown(source);
        let Block::List { items, .. } = &blocks[0] else {
            panic!("expected list");
        };
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].blocks.len(), 3);
        assert!(matches!(items[0].blocks[0], Block::Paragraph(_)));
        assert!(matches!(items[0].blocks[1], Block::Paragraph(_)));
        assert_eq!(
            items[0].blocks[2],
            Block::CodeBlock {
                language: Some("bash".into()),
                code: "echo hi".into()
            }
        );
    }

    #[test]
    fn heading_levels_and_crlf_normalization() {
        let blocks = parse_markdown("## 标题\r\n\r\n正文");
        assert_eq!(
            blocks[0],
            Block::Heading {
                level: 2,
                content: vec![StyledSpan::plain("标题")]
            }
        );
        assert_eq!(blocks[1], Block::Paragraph(vec![StyledSpan::plain("正文")]));

        let heading = parse_markdown("###### 六级");
        assert_eq!(
            heading[0],
            Block::Heading {
                level: 6,
                content: vec![StyledSpan::plain("六级")]
            }
        );
    }

    #[test]
    fn unclosed_inline_markers_stay_literal() {
        let blocks = parse_markdown("a **b and `c");
        let text = plain_text(&blocks);
        assert_eq!(text, "a **b and `c");
    }

    #[test]
    fn bare_urls_and_autolinks_become_links() {
        let blocks = parse_markdown("访问 https://example.com/a?b=1。或 <https://example.org/x>");
        let links = extract_links(&blocks);
        assert_eq!(
            links,
            vec!["https://example.com/a?b=1", "https://example.org/x"]
        );
        assert_eq!(
            plain_text(&blocks),
            "访问 https://example.com/a?b=1。或 https://example.org/x"
        );
    }

    #[test]
    fn bare_url_inside_formatted_text_keeps_style() {
        let blocks = parse_markdown("**看 https://example.com/x.**");
        let Block::Paragraph(spans) = &blocks[0] else {
            panic!("expected paragraph");
        };
        let link = spans.iter().find(|s| s.link.is_some()).expect("link span");
        assert_eq!(link.text, "https://example.com/x");
        assert!(link.bold);
        assert_eq!(extract_links(&blocks), vec!["https://example.com/x"]);
    }

    #[test]
    fn only_http_links_are_safe() {
        assert!(is_safe_link("https://example.com"));
        assert!(is_safe_link("HTTP://example.com"));
        assert!(!is_safe_link("javascript:alert(1)"));
        assert!(!is_safe_link("file:///C:/Windows"));
        assert!(!is_safe_link("https://example.com/a b"));

        let blocks = parse_markdown("[点我](javascript:alert(1))");
        assert!(extract_links(&blocks).is_empty());
        assert_eq!(plain_text(&blocks), "点我");
    }

    #[test]
    fn empty_input_has_no_blocks() {
        assert!(parse_markdown("").is_empty());
        assert!(parse_markdown("\n\n").is_empty());
    }

    #[test]
    fn fictional_demo_document_plain_text_roundtrip() {
        let source = "**结论**：可以分两步。\n\n1. 先检索\n2. 再对照\n\n```bash\ncargo test -p metis-desktop\n```\n\n来源：[示例](https://example.com)";
        let blocks = parse_markdown(source);
        let text = plain_text(&blocks);
        assert!(text.contains("结论：可以分两步。"));
        assert!(text.contains("先检索"));
        assert!(text.contains("cargo test -p metis-desktop"));
        assert_eq!(extract_links(&blocks), vec!["https://example.com"]);
        assert_eq!(paragraph_text(&blocks)[0], "结论：可以分两步。");
    }
}
