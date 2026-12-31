//! Integration coverage for GFM Markdown parsing, plain-block alignment and
//! Chinese kinsoku (避头尾) line breaking.

use gpui::{WrappedLine, point, px};
use metis_desktop::markdown::{
    Block, StyledSpan, TableAlignment, extract_links, is_safe_link, parse_markdown, plain_text,
};
use metis_desktop::ui::markdown_view::{
    BODY_FONT_SIZE, BODY_LINE_HEIGHT, InlineRuns, build_inline_runs, markdown_plain_blocks,
};
use metis_desktop::ui::text_layout::{
    LineEntry, MultiLineLayout, break_before_allowed, clamp_to_char_boundary, compute_wrap_breaks,
    is_forbidden_line_end_punctuation, is_forbidden_line_start_punctuation,
};

const FORBIDDEN_LINE_START: [char; 27] = [
    '）', ')', '】', ']', '》', '>', '」', '』', '}', '”', '’', '、', '，', '。', '：', '；', '！',
    '？', '…', '—', '·', ',', '.', ';', ':', '!', '?',
];

const FORBIDDEN_LINE_END: [char; 10] = ['（', '(', '【', '[', '《', '「', '『', '{', '“', '‘'];

fn span_text(spans: &[StyledSpan]) -> String {
    spans.iter().map(|span| span.text.as_str()).collect()
}

fn wrap_with_synthetic_metrics(text: &str, wrap_width: f32) -> Vec<String> {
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
        assert!(byte >= start_byte, "breaks must advance monotonically");
        assert!(
            text.is_char_boundary(byte),
            "break must be on char boundary"
        );
        lines.push(text[start_byte..byte].to_string());
        start_byte = byte;
    }
    lines.push(text[start_byte..].to_string());
    lines
}

fn assert_kinsoku(lines: &[String], original: &str) {
    assert_eq!(lines.concat(), original, "wrapping must not lose text");
    for line in lines {
        if let Some(first) = line.chars().next() {
            assert!(
                !is_forbidden_line_start_punctuation(first),
                "line {line:?} starts with forbidden punctuation {first:?}: {lines:?}"
            );
        }
        if let Some(last) = line.chars().last() {
            assert!(
                !is_forbidden_line_end_punctuation(last),
                "line {line:?} ends with forbidden punctuation {last:?}: {lines:?}"
            );
        }
    }
}

fn run_slice<'a>(runs: &'a InlineRuns, target: &str) -> &'a gpui::TextRun {
    let mut cursor = 0usize;
    for run in &runs.runs {
        let end = cursor + run.len;
        if runs.text.get(cursor..end) == Some(target) {
            return run;
        }
        cursor = end;
    }
    panic!("no run for {target:?} in {:?}", runs.text);
}

#[test]
fn gfm_table_parses_alignment_headers_empty_cells_and_inline_styles() {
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
            .map(|cell| span_text(cell))
            .collect::<Vec<_>>(),
        vec!["项目", "配置", "说明"]
    );
    assert_eq!(rows.len(), 2);
    assert_eq!(
        rows[0]
            .iter()
            .map(|cell| span_text(cell))
            .collect::<Vec<_>>(),
        vec!["模型", "gpt-5", "快速"]
    );
    assert!(rows[0][0].iter().any(|s| s.bold && s.text == "模型"));
    assert!(rows[0][1].iter().any(|s| s.code && s.text == "gpt-5"));
    assert!(rows[0][2].iter().any(|s| s.italic && s.text == "快速"));
    assert!(rows[1][0].is_empty(), "empty cell must be preserved");
    assert!(
        rows[1][1]
            .iter()
            .any(|s| { s.link.as_deref() == Some("https://example.com") && s.text == "文档" })
    );
    assert!(rows[1][2].iter().any(|s| s.strikethrough && s.text == "旧"));
    assert_eq!(extract_links(&blocks), vec!["https://example.com"]);
}

#[test]
fn gfm_table_handles_mixed_cell_counts_and_plain_blocks_in_row_major_order() {
    let source = "\
| 列一 | 列二 |
| --- | --- |
| **甲** | `乙` |
| 丙 | |
";
    let blocks = parse_markdown(source);
    let Block::Table { rows, .. } = &blocks[0] else {
        panic!("expected table");
    };
    assert_eq!(rows.len(), 2);
    assert_eq!(
        markdown_plain_blocks(source),
        vec!["列一", "列二", "甲", "乙", "丙", ""]
    );
    assert_eq!(plain_text(&blocks), "列一\t列二\n甲\t乙\n丙\t");
}

#[test]
fn incomplete_streaming_table_degrades_gracefully_without_panicking() {
    // Header + one data row but no delimiter row: pulldown treats it as a
    // paragraph while streaming.
    let source = "| 项目 | 配置 |\n| 模型 |";
    let blocks = parse_markdown(source);
    assert_eq!(blocks.len(), 1);
    assert!(matches!(blocks[0], Block::Paragraph(_)));
    let plain = markdown_plain_blocks(source);
    assert_eq!(plain.len(), 1);
    assert!(plain[0].contains("项目"));
    assert!(plain[0].contains("模型"));

    // Header + delimiter without body rows is a valid table with zero rows.
    let blocks = parse_markdown("| 项目 | 配置 |\n| --- | --- |");
    let Block::Table { headers, rows, .. } = &blocks[0] else {
        panic!("expected table");
    };
    assert_eq!(headers.len(), 2);
    assert!(rows.is_empty());
    assert_eq!(
        markdown_plain_blocks("| 项目 | 配置 |\n| --- | --- |"),
        vec!["项目", "配置"]
    );
}

#[test]
fn nested_lists_cover_ordered_unordered_and_task_items() {
    let source = "\
1. 第一步
   - 子项 A
   - 子项 B
     1. 孙项 i
2. 第二步

- [ ] 待办
- [x] 已完成
- 普通项
";
    let blocks = parse_markdown(source);
    assert_eq!(blocks.len(), 2);

    let Block::List {
        ordered,
        start,
        items,
    } = &blocks[0]
    else {
        panic!("expected ordered list");
    };
    assert!(*ordered);
    assert_eq!(*start, 1);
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
    assert_eq!(nested_items[0].checked, None);
    let Block::List {
        ordered: third_ordered,
        items: third_items,
        ..
    } = nested_items[1]
        .blocks
        .last()
        .expect("third-level list present")
    else {
        panic!("expected third-level ordered list");
    };
    assert!(*third_ordered);
    assert_eq!(third_items.len(), 1);
    assert_eq!(
        span_text(&third_items[0].blocks[0].clone().into_spans()),
        "孙项 i"
    );
    assert_eq!(items[1].blocks.len(), 1);

    let Block::List {
        items: task_items, ..
    } = &blocks[1]
    else {
        panic!("expected task list");
    };
    assert_eq!(task_items.len(), 3);
    assert_eq!(task_items[0].checked, Some(false));
    assert_eq!(task_items[1].checked, Some(true));
    assert_eq!(task_items[2].checked, None);
    assert_eq!(
        task_items
            .iter()
            .map(|item| span_text(&item.blocks[0].clone().into_spans()))
            .collect::<Vec<_>>(),
        vec!["待办", "已完成", "普通项"]
    );
}

#[test]
fn list_items_support_multiple_paragraphs_and_code_blocks() {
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
    assert_eq!(
        markdown_plain_blocks(source),
        vec!["第一段", "第二段", "echo hi"]
    );
}

#[test]
fn inline_styles_cover_italic_bold_bold_italic_strike_code_and_links() {
    let source = "*斜体* **加粗** ***粗斜*** ~~删除~~ `code()` [文档](https://example.com/doc) <https://example.org/a>";
    let blocks = parse_markdown(source);
    let Block::Paragraph(spans) = &blocks[0] else {
        panic!("expected paragraph");
    };
    let find = |text: &str| {
        spans
            .iter()
            .find(|span| span.text == text)
            .unwrap_or_else(|| panic!("missing span {text:?} in {spans:?}"))
    };
    let italic = find("斜体");
    assert!(italic.italic && !italic.bold && !italic.code);
    let bold = find("加粗");
    assert!(bold.bold && !bold.italic);
    let both = find("粗斜");
    assert!(both.bold && both.italic);
    let strike = find("删除");
    assert!(strike.strikethrough);
    let code = find("code()");
    assert!(code.code);
    let link = find("文档");
    assert_eq!(link.link.as_deref(), Some("https://example.com/doc"));
    assert_eq!(
        extract_links(&blocks),
        vec!["https://example.com/doc", "https://example.org/a"]
    );

    // Renderer runs carry real font style/weight/decorations.
    let runs = build_inline_runs(spans, px(BODY_FONT_SIZE), false);
    let total: usize = runs.runs.iter().map(|run| run.len).sum();
    assert_eq!(total, runs.text.len());
    let italic_run = run_slice(&runs, "斜体");
    assert_eq!(italic_run.font.style, gpui::FontStyle::Italic);
    assert_ne!(italic_run.font.weight, gpui::FontWeight::BOLD);
    let bold_run = run_slice(&runs, "加粗");
    assert_eq!(bold_run.font.weight, gpui::FontWeight::BOLD);
    let both_run = run_slice(&runs, "粗斜");
    assert_eq!(both_run.font.weight, gpui::FontWeight::BOLD);
    assert_eq!(both_run.font.style, gpui::FontStyle::Italic);
    let strike_run = run_slice(&runs, "删除");
    let strike_style = strike_run.strikethrough.expect("strikethrough style");
    assert_eq!(strike_style.thickness, px(1.0));
    let code_run = run_slice(&runs, "code()");
    assert!(code_run.background_color.is_some());
    assert_eq!(code_run.font.family.as_ref(), "Consolas");
    let link_run = run_slice(&runs, "文档");
    assert!(link_run.underline.is_some());
    assert_eq!(runs.links.len(), 2);
    assert_eq!(&runs.text[runs.links[0].range.clone()], "文档");
    assert_eq!(BODY_LINE_HEIGHT, 23.0);
}

#[test]
fn blockquotes_dividers_headings_and_code_blocks_parse() {
    let source = "\
# 一级
## 二级
###### 六级

> 引用 **重点**
>
> - 项一

---

```rust
fn main() {
    let x = **not bold**;
}
```

```
unclosed fence
line two";
    let blocks = parse_markdown(source);
    let headings: Vec<(u8, String)> = blocks
        .iter()
        .filter_map(|block| match block {
            Block::Heading { level, content } => Some((*level, span_text(content))),
            _ => None,
        })
        .collect();
    assert_eq!(
        headings,
        vec![
            (1, "一级".to_string()),
            (2, "二级".to_string()),
            (6, "六级".to_string())
        ]
    );

    let quote = blocks
        .iter()
        .find(|block| matches!(block, Block::BlockQuote(_)))
        .expect("blockquote");
    let Block::BlockQuote(inner) = quote else {
        unreachable!()
    };
    assert_eq!(inner.len(), 2);
    let Block::Paragraph(spans) = &inner[0] else {
        panic!("quote paragraph");
    };
    assert!(spans.iter().any(|s| s.bold && s.text == "重点"));
    assert!(matches!(inner[1], Block::List { .. }));

    assert!(blocks.contains(&Block::ThematicBreak));
    assert!(blocks.iter().any(|block| matches!(
        block,
        Block::CodeBlock {
            language: Some(lang),
            code,
        } if lang == "rust" && code.contains("**not bold**") && !code.ends_with('\n')
    )));
    // Streaming unclosed fence still yields a code block without panicking.
    assert!(blocks.iter().any(|block| matches!(
        block,
        Block::CodeBlock {
            language: None,
            code,
        } if code == "unclosed fence\nline two"
    )));
}

#[test]
fn plain_blocks_match_render_order_for_complex_document() {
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

- [x] 完成
- [ ] 未完成

```rust
let a = 1;
```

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
            "完成",
            "未完成",
            "let a = 1;",
            "结尾",
        ]
    );
}

#[test]
fn plain_blocks_handle_empty_and_heading_only_documents() {
    assert!(markdown_plain_blocks("").is_empty());
    assert!(markdown_plain_blocks("\n\n").is_empty());
    assert_eq!(markdown_plain_blocks("### 只有标题"), vec!["只有标题"]);
}

#[test]
fn bare_urls_and_autolinks_are_linkified_with_http_only_filter() {
    let source = "访问 https://example.com/a?b=1。或 <https://example.org/x> 以及 [危险](javascript:alert(1))";
    let blocks = parse_markdown(source);
    assert_eq!(
        extract_links(&blocks),
        vec!["https://example.com/a?b=1", "https://example.org/x"]
    );
    assert_eq!(
        plain_text(&blocks),
        "访问 https://example.com/a?b=1。或 https://example.org/x 以及 危险"
    );
    assert!(is_safe_link("HTTP://example.com"));
    assert!(!is_safe_link("file:///C:/Windows"));
    assert!(!is_safe_link("https://example.com/a b"));
}

#[test]
fn forbidden_punctuation_sets_cover_cjk_and_ascii_variants() {
    for ch in FORBIDDEN_LINE_START {
        assert!(
            is_forbidden_line_start_punctuation(ch),
            "{ch:?} must be forbidden at line start"
        );
    }
    for ch in FORBIDDEN_LINE_END {
        assert!(
            is_forbidden_line_end_punctuation(ch),
            "{ch:?} must be forbidden at line end"
        );
        assert!(
            !is_forbidden_line_start_punctuation(ch),
            "{ch:?} is legal at line start"
        );
    }
    for ch in ['中', '文', 'a', 'Z', '1', '•', '✓'] {
        assert!(!is_forbidden_line_start_punctuation(ch));
        assert!(!is_forbidden_line_end_punctuation(ch));
    }

    assert!(break_before_allowed('好', '世'));
    assert!(break_before_allowed(' ', 'a'));
    assert!(!break_before_allowed('a', 'b'));
    assert!(!break_before_allowed('限', '）'));
    assert!(!break_before_allowed('（', '3'));
    assert!(!break_before_allowed('a', ' '));
}

#[test]
fn closing_parenthesis_regression_stays_attached_to_previous_text() {
    // Production bug: `（32 位上限` wrapped before `）造成的`.
    let cases = [
        "WMI 字段（32 位上限）造成的",
        "26300），系统区域",
        "模型参数（954 GB）",
        "这是（32 位上限）的一个很长很长很长很长很长的说明文字。",
    ];
    for text in cases {
        for width in [25.0, 30.0, 40.0, 50.0, 60.0, 80.0, 100.0, 120.0] {
            let lines = wrap_with_synthetic_metrics(text, width);
            assert_kinsoku(&lines, text);
            assert!(
                !lines.iter().any(|line| line.starts_with('）')),
                "{text:?} at width {width} orphaned `）`: {lines:?}"
            );
        }
    }

    // Pin the exact regression: at a width where the line breaks in this
    // sentence, `）` must share a line with preceding text.
    let text = "WMI 字段（32 位上限）造成的";
    let lines = wrap_with_synthetic_metrics(text, 100.0);
    assert!(lines.len() >= 2, "expected wrap: {lines:?}");
    assert_kinsoku(&lines, text);
}

#[test]
fn every_forbidden_punctuation_never_becomes_line_start() {
    for ch in FORBIDDEN_LINE_START {
        let text = format!("这是一段用于测试避头尾的中文句子{ch}结束继续写一些内容");
        for width in [30.0, 40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0, 120.0] {
            let lines = wrap_with_synthetic_metrics(&text, width);
            assert_kinsoku(&lines, &text);
            assert!(
                !lines.iter().any(|line| line.starts_with(ch)),
                "{ch:?} at width {width} started a line: {lines:?}"
            );
        }
    }
    for ch in FORBIDDEN_LINE_END {
        let text = format!("这是一段用于测试避尾的中文句子{ch}里面的内容还比较长需要换行");
        for width in [40.0, 50.0, 60.0, 70.0, 80.0, 90.0, 100.0] {
            let lines = wrap_with_synthetic_metrics(&text, width);
            assert_kinsoku(&lines, &text);
        }
    }
}

#[test]
fn wrap_breaks_land_on_utf8_boundaries_and_preserve_bytes() {
    let texts = [
        "中文English混排（32 位上限）造成的",
        "数字26300），逗号，句号。以及【括号】和《书名》还有“引号”",
        "emoji 😀 加上中文，换行应该安全。",
    ];
    for text in texts {
        for width in [20.0, 33.0, 55.0, 77.0, 101.0] {
            let lines = wrap_with_synthetic_metrics(text, width);
            assert_eq!(lines.concat(), text);
            for line in &lines {
                assert!(!line.is_empty(), "no empty visual rows: {lines:?}");
            }
            let mut offset = 0usize;
            for line in &lines {
                assert!(text.is_char_boundary(offset));
                offset += line.len();
            }
            assert!(text.is_char_boundary(offset));
        }
    }
}

#[test]
fn byte_offset_mapping_round_trips_and_never_panics_for_cjk_lines() {
    let text = "WMI 字段（32 位上限）造成的";
    let paren_offset = text.find('）').expect("full-width close paren");
    // Full-width close parenthesis is 3 UTF-8 bytes.
    assert_eq!('）'.len_utf8(), 3);
    assert!(text.is_char_boundary(paren_offset));

    // LineEntry byte mapping remains exact with and without synthetic joins.
    let entry = LineEntry {
        start: 0,
        end: text.len(),
        line: WrappedLine::default(),
        top: px(0.0),
        height: px(BODY_LINE_HEIGHT),
        joins: Vec::new(),
    };
    for (offset, _) in text.char_indices() {
        let shaped = entry.orig_to_shaped(offset);
        assert_eq!(shaped, offset);
        assert_eq!(entry.shaped_to_orig(shaped), offset);
    }
    for offset in [
        0,
        1,
        2,
        paren_offset,
        paren_offset + 1,
        paren_offset + 3,
        text.len(),
        999,
    ] {
        let clamped = clamp_to_char_boundary(text, offset);
        assert!(text.is_char_boundary(clamped));
        assert!(clamped <= text.len());
    }
    // Shaped index inside a synthetic joiner still maps back to the punctuation.
    let joined = LineEntry {
        joins: vec![paren_offset],
        ..entry
    };
    assert_eq!(joined.orig_to_shaped(paren_offset), paren_offset);
    assert_eq!(joined.orig_to_shaped(paren_offset + 3), paren_offset + 6);
    assert_eq!(joined.shaped_to_orig(paren_offset + 1), paren_offset);
    assert_eq!(joined.shaped_to_orig(paren_offset + 3), paren_offset);
    assert_eq!(joined.shaped_to_orig(paren_offset + 6), paren_offset + 3);

    // A split-row layout (one LineEntry per visual row) stays panic-free for
    // point/byte/selection queries on every row boundary.
    let row_break = text.find('）').unwrap_or(text.len());
    let entries = vec![
        LineEntry {
            start: 0,
            end: row_break,
            line: WrappedLine::default(),
            top: px(0.0),
            height: px(BODY_LINE_HEIGHT),
            joins: Vec::new(),
        },
        LineEntry {
            start: row_break,
            end: text.len(),
            line: WrappedLine::default(),
            top: px(BODY_LINE_HEIGHT),
            height: px(BODY_LINE_HEIGHT),
            joins: Vec::new(),
        },
    ];
    let layout = MultiLineLayout {
        entries,
        height: px(BODY_LINE_HEIGHT * 2.0),
        width: px(200.0),
        line_height: px(BODY_LINE_HEIGHT),
        text_len: text.len(),
        text: text.into(),
    };
    for byte in [
        0usize,
        1,
        2,
        3,
        row_break,
        row_break + 1,
        text.len(),
        text.len() + 10,
    ] {
        let _ = layout.point_for_byte(byte);
        let _ = layout.caret_rect(byte, point(px(0.0), px(0.0)));
        let _ = layout.byte_on_adjacent_line(byte, true);
        let _ = layout.byte_on_adjacent_line(byte, false);
    }
    for x in [0.0f32, 5.0, 40.0, 200.0, 500.0] {
        for y in [0.0f32, 5.0, 22.0, 23.0, 40.0, 80.0] {
            let byte = layout.byte_for_point(point(px(x), px(y)));
            assert!(byte <= text.len());
            assert!(
                text.is_char_boundary(byte),
                "byte {byte} must be on char boundary"
            );
        }
    }
    for (start, end) in [(0usize, 3usize), (0, text.len()), (row_break, text.len())] {
        let _ = layout.selection_rects(start..end, point(px(0.0), px(0.0)));
    }
    assert!(
        layout
            .selection_rects(5..5, point(px(0.0), px(0.0)))
            .is_empty()
    );
}

#[test]
fn render_helper_handles_empty_and_code_only_documents() {
    assert!(parse_markdown("").is_empty());
    assert!(parse_markdown("\n\n\n").is_empty());
    let blocks = parse_markdown("```\nline1\nline2");
    assert_eq!(
        blocks,
        vec![Block::CodeBlock {
            language: None,
            code: "line1\nline2".into()
        }]
    );
    assert_eq!(
        markdown_plain_blocks("```\nline1\nline2"),
        vec!["line1\nline2"]
    );
}

trait BlockExt {
    fn into_spans(self) -> Vec<StyledSpan>;
}

impl BlockExt for Block {
    fn into_spans(self) -> Vec<StyledSpan> {
        match self {
            Block::Paragraph(spans) => spans,
            other => panic!("expected paragraph, got {other:?}"),
        }
    }
}
