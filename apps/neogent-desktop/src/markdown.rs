//! Minimal Markdown parser used by the message renderer.
//!
//! Supported constructs (Phase 1A baseline):
//! - paragraphs and soft line breaks
//! - `#` .. `######` headings
//! - unordered (`-`, `*`, `+`) and ordered (`1.`) lists
//! - fenced code blocks with optional language tag
//! - inline code, `**bold**`, `[label](url)`, `<url>` and bare `http(s)://` links
//!
//! The parser is deliberately small and dependency-free so the resulting AST
//! can be rendered directly with GPUI elements and unit tested without a window.

/// Block-level Markdown node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    Paragraph(Vec<Inline>),
    Heading {
        level: u8,
        content: Vec<Inline>,
    },
    List {
        ordered: bool,
        items: Vec<Vec<Inline>>,
    },
    CodeBlock {
        language: Option<String>,
        code: String,
    },
}

/// Inline Markdown node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inline {
    Text(String),
    Bold(String),
    Code(String),
    Link { text: String, url: String },
    LineBreak,
}

/// Parse a Markdown document into blocks.
pub fn parse_markdown(input: &str) -> Vec<Block> {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut blocks = Vec::new();
    let mut paragraph: Vec<&str> = Vec::new();
    let mut list: Option<(bool, Vec<Vec<Inline>>)> = None;

    let flush_paragraph = |paragraph: &mut Vec<&str>, blocks: &mut Vec<Block>| {
        if !paragraph.is_empty() {
            let text = paragraph.join("\n");
            let inlines = parse_inlines(&text);
            if !inlines.is_empty() {
                blocks.push(Block::Paragraph(inlines));
            }
            paragraph.clear();
        }
    };
    let flush_list = |list: &mut Option<(bool, Vec<Vec<Inline>>)>, blocks: &mut Vec<Block>| {
        if let Some((ordered, items)) = list.take()
            && !items.is_empty()
        {
            blocks.push(Block::List { ordered, items });
        }
    };

    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed_start = line.trim_start();

        // Fenced code block.
        if let Some(fence) = code_fence(trimmed_start) {
            flush_paragraph(&mut paragraph, &mut blocks);
            flush_list(&mut list, &mut blocks);
            let language = fence.language;
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                if is_closing_fence(lines[i].trim_start(), fence.marker) {
                    i += 1;
                    break;
                }
                code_lines.push(lines[i]);
                i += 1;
            }
            blocks.push(Block::CodeBlock {
                language,
                code: code_lines.join("\n"),
            });
            continue;
        }

        // Blank line ends paragraph/list.
        if line.trim().is_empty() {
            flush_paragraph(&mut paragraph, &mut blocks);
            flush_list(&mut list, &mut blocks);
            i += 1;
            continue;
        }

        // Heading (`#` .. `######` followed by space).
        if let Some((level, rest)) = heading(line) {
            flush_paragraph(&mut paragraph, &mut blocks);
            flush_list(&mut list, &mut blocks);
            blocks.push(Block::Heading {
                level,
                content: parse_inlines(rest),
            });
            i += 1;
            continue;
        }

        // List item.
        if let Some((ordered, item_text)) = list_item(line) {
            flush_paragraph(&mut paragraph, &mut blocks);
            match list.as_mut() {
                Some((list_ordered, items)) if *list_ordered == ordered => {
                    items.push(parse_inlines(item_text));
                }
                Some(_) => {
                    flush_list(&mut list, &mut blocks);
                    list = Some((ordered, vec![parse_inlines(item_text)]));
                }
                None => {
                    list = Some((ordered, vec![parse_inlines(item_text)]));
                }
            }
            i += 1;
            continue;
        }

        // Continuation line for a list item (indented), only when a list is open.
        if list.is_some() && line.starts_with("  ") {
            if let Some((_, items)) = list.as_mut()
                && let Some(last) = items.last_mut()
            {
                let continuation = parse_inlines(line.trim());
                append_inlines(last, continuation);
            }
            i += 1;
            continue;
        }

        // Anything else ends a list and starts/continues a paragraph.
        flush_list(&mut list, &mut blocks);
        paragraph.push(line);
        i += 1;
    }

    flush_paragraph(&mut paragraph, &mut blocks);
    flush_list(&mut list, &mut blocks);
    blocks
}

struct CodeFence {
    marker: char,
    language: Option<String>,
}

fn code_fence(trimmed_start: &str) -> Option<CodeFence> {
    let marker = trimmed_start.chars().next()?;
    if marker != '`' && marker != '~' {
        return None;
    }
    let count = trimmed_start.chars().take_while(|c| *c == marker).count();
    if count < 3 {
        return None;
    }
    let info = trimmed_start[count..].trim();
    let language = info
        .split_whitespace()
        .next()
        .map(|s| s.trim_matches('`').to_string())
        .filter(|s| !s.is_empty());
    Some(CodeFence { marker, language })
}

fn is_closing_fence(trimmed_start: &str, marker: char) -> bool {
    let count = trimmed_start.chars().take_while(|c| *c == marker).count();
    count >= 3 && trimmed_start[count..].trim().is_empty()
}

fn heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let rest = &line[hashes..];
    if let Some(after_space) = rest.strip_prefix(' ') {
        Some((hashes as u8, after_space.trim()))
    } else if rest.is_empty() {
        Some((hashes as u8, ""))
    } else {
        None
    }
}

fn list_item(line: &str) -> Option<(bool, &str)> {
    // Unordered: `- `, `* `, `+ ` with no leading whitespace (single level).
    for marker in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(marker) {
            return Some((false, rest));
        }
    }
    // Ordered: digits followed by `. `.
    let digits = line.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits > 0 && line[digits..].starts_with(". ") {
        return Some((true, &line[digits + 2..]));
    }
    None
}

fn append_inlines(target: &mut Vec<Inline>, addition: Vec<Inline>) {
    if !target.is_empty() && !addition.is_empty() {
        target.push(Inline::Text(" ".to_string()));
    }
    target.extend(addition);
}

/// Parse inline formatting within a block of text.
pub fn parse_inlines(text: &str) -> Vec<Inline> {
    let mut out = Vec::new();
    let mut text_buf = String::new();
    let mut i = 0;
    let len = text.len();

    let flush_text = |buf: &mut String, out: &mut Vec<Inline>| {
        if !buf.is_empty() {
            out.push(Inline::Text(std::mem::take(buf)));
        }
    };

    while i < len {
        let rest = &text[i..];

        if rest.starts_with('\n') {
            flush_text(&mut text_buf, &mut out);
            out.push(Inline::LineBreak);
            i += 1;
            continue;
        }

        if rest.starts_with('`')
            && let Some(end_rel) = rest[1..].find('`')
        {
            let content = &rest[1..1 + end_rel];
            if !content.is_empty() {
                flush_text(&mut text_buf, &mut out);
                out.push(Inline::Code(content.to_string()));
                i += 1 + end_rel + 1;
                continue;
            }
        }

        if rest.starts_with("**")
            && let Some(end_rel) = rest[2..].find("**")
        {
            let content = &rest[2..2 + end_rel];
            if !content.is_empty() {
                flush_text(&mut text_buf, &mut out);
                out.push(Inline::Bold(content.to_string()));
                i += 2 + end_rel + 2;
                continue;
            }
        }

        if rest.starts_with('[')
            && let Some((label, url, consumed)) = parse_link(rest)
        {
            flush_text(&mut text_buf, &mut out);
            out.push(Inline::Link {
                text: label.to_string(),
                url: url.to_string(),
            });
            i += consumed;
            continue;
        }

        if rest.starts_with('<')
            && let Some(end_rel) = rest[1..].find('>')
        {
            let inside = &rest[1..1 + end_rel];
            if is_safe_link(inside) {
                flush_text(&mut text_buf, &mut out);
                out.push(Inline::Link {
                    text: inside.to_string(),
                    url: inside.to_string(),
                });
                i += 1 + end_rel + 1;
                continue;
            }
        }

        if rest.starts_with("http://") || rest.starts_with("https://") {
            let end = rest
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '<' | '>' | '"' | '，' | '。' | '；')
                })
                .unwrap_or(rest.len());
            let mut url = &rest[..end];
            while let Some(last) = url.chars().last() {
                if matches!(last, '.' | ',' | ')' | ']' | ';' | ':' | '!' | '?') {
                    url = &url[..url.len() - last.len_utf8()];
                } else {
                    break;
                }
            }
            if url.len() > "https://".len() {
                flush_text(&mut text_buf, &mut out);
                out.push(Inline::Link {
                    text: url.to_string(),
                    url: url.to_string(),
                });
                i += url.len();
                continue;
            }
        }

        // Advance one UTF-8 character.
        let ch = rest.chars().next().unwrap();
        let ch_len = ch.len_utf8();
        text_buf.push(ch);
        i += ch_len;
    }

    flush_text(&mut text_buf, &mut out);
    out
}

/// Parses `[label](url)` at the start of `s`; returns `(label, url, bytes_consumed)`.
fn parse_link(s: &str) -> Option<(&str, &str, usize)> {
    let close_label = s[1..].find(']')? + 1;
    if s.as_bytes().get(close_label + 1) != Some(&b'(') {
        return None;
    }
    let label = &s[1..close_label];
    let url_start = close_label + 2;
    let close_url = s[url_start..].find(')')?;
    let url = &s[url_start..url_start + close_url];
    if label.is_empty() || url.is_empty() {
        return None;
    }
    Some((label, url, url_start + close_url + 1))
}

/// Only http(s) links are opened externally; everything else is rendered as text.
pub fn is_safe_link(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && !lower.contains(char::is_whitespace)
}

/// Flatten blocks to plain text (used for copy/selection and tests).
pub fn plain_text(blocks: &[Block]) -> String {
    let mut out = String::new();
    for (block_idx, block) in blocks.iter().enumerate() {
        if block_idx > 0 {
            out.push('\n');
        }
        match block {
            Block::Paragraph(inlines)
            | Block::Heading {
                content: inlines, ..
            } => {
                out.push_str(&inlines_plain_text(inlines));
            }
            Block::List { items, .. } => {
                for (idx, item) in items.iter().enumerate() {
                    if idx > 0 {
                        out.push('\n');
                    }
                    out.push_str(&inlines_plain_text(item));
                }
            }
            Block::CodeBlock { code, .. } => out.push_str(code),
        }
    }
    out
}

fn inlines_plain_text(inlines: &[Inline]) -> String {
    let mut out = String::new();
    for inline in inlines {
        match inline {
            Inline::Text(s) | Inline::Bold(s) | Inline::Code(s) => out.push_str(s),
            Inline::Link { text, .. } => out.push_str(text),
            Inline::LineBreak => out.push('\n'),
        }
    }
    out
}

/// Collect every external link in document order.
pub fn extract_links(blocks: &[Block]) -> Vec<String> {
    let mut links = Vec::new();
    let collect = |inlines: &[Inline], links: &mut Vec<String>| {
        for inline in inlines {
            if let Inline::Link { url, .. } = inline {
                links.push(url.clone());
            }
        }
    };
    for block in blocks {
        match block {
            Block::Paragraph(inlines)
            | Block::Heading {
                content: inlines, ..
            } => collect(inlines, &mut links),
            Block::List { items, .. } => {
                for item in items {
                    collect(item, &mut links);
                }
            }
            Block::CodeBlock { .. } => {}
        }
    }
    links
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paragraphs_are_split_by_blank_lines() {
        let blocks = parse_markdown("第一段\n继续\n\n第二段");
        assert_eq!(blocks.len(), 2);
        assert_eq!(
            blocks[0],
            Block::Paragraph(vec![
                Inline::Text("第一段".into()),
                Inline::LineBreak,
                Inline::Text("继续".into()),
            ])
        );
        assert_eq!(
            blocks[1],
            Block::Paragraph(vec![Inline::Text("第二段".into())])
        );
    }

    #[test]
    fn parses_bold_inline_code_and_links() {
        let blocks =
            parse_markdown("请查看 **重点** 和 `code()`，详见 [文档](https://example.com/doc)。");
        let Block::Paragraph(inlines) = &blocks[0] else {
            panic!("expected paragraph");
        };
        assert!(inlines.contains(&Inline::Bold("重点".into())));
        assert!(inlines.contains(&Inline::Code("code()".into())));
        assert!(inlines.contains(&Inline::Link {
            text: "文档".into(),
            url: "https://example.com/doc".into()
        }));
        assert_eq!(extract_links(&blocks), vec!["https://example.com/doc"]);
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
        assert!(blocks[2] == Block::Paragraph(vec![Inline::Text("后文".into())]));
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
                items: vec![
                    vec![Inline::Text("问个问题".into())],
                    vec![Inline::Text("翻译文本".into())]
                ]
            }
        );
        assert_eq!(
            blocks[1],
            Block::List {
                ordered: true,
                items: vec![
                    vec![Inline::Text("第一".into())],
                    vec![Inline::Text("第二".into())]
                ]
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
                content: vec![Inline::Text("标题".into())]
            }
        );
        assert_eq!(
            blocks[1],
            Block::Paragraph(vec![Inline::Text("正文".into())])
        );
    }

    #[test]
    fn unclosed_inline_markers_stay_literal() {
        let inlines = parse_inlines("a **b and `c");
        let text: String = plain_text(&[Block::Paragraph(inlines.clone())]);
        assert_eq!(text, "a **b and `c");
        assert!(matches!(inlines[0], Inline::Text(_)));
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
    fn only_http_links_are_safe() {
        assert!(is_safe_link("https://example.com"));
        assert!(is_safe_link("HTTP://example.com"));
        assert!(!is_safe_link("javascript:alert(1)"));
        assert!(!is_safe_link("file:///C:/Windows"));
        assert!(!is_safe_link("https://example.com/a b"));
    }

    #[test]
    fn empty_input_has_no_blocks() {
        assert!(parse_markdown("").is_empty());
        assert!(parse_markdown("\n\n").is_empty());
    }

    #[test]
    fn fictional_demo_document_plain_text_roundtrip() {
        let source = "**结论**：可以分两步。\n\n1. 先检索\n2. 再对照\n\n```bash\ncargo test -p neogent-desktop\n```\n\n来源：[示例](https://example.com)";
        let blocks = parse_markdown(source);
        let text = plain_text(&blocks);
        assert!(text.contains("结论：可以分两步。"));
        assert!(text.contains("先检索"));
        assert!(text.contains("cargo test -p neogent-desktop"));
        assert_eq!(extract_links(&blocks), vec!["https://example.com"]);
    }
}
