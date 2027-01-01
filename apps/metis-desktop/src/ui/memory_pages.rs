//! Memory subsystem settings home and detail pages (MEMORY.md, SOUL.md,
//! topic notes and monthly journals), following the Home -> Detail G5 design
//! of `model_settings.rs` and `mcp_settings.rs`.

// Wired into `memory_skills.rs` and `ui/mod.rs` in Wave 2.
#![allow(dead_code)]

use std::path::Path;
use std::sync::Arc;

use gpui::{AnyElement, App, ClickEvent, Div, SharedString, Stateful, Window, div, prelude::*, px};

use super::icons::{UiIcon, render_ui_icon};
use super::settings_ui::{self, ButtonTone, NoticeTone};
use super::theme::{
    MONO_FONT, UI_FONT, accent, divider, surface_hover, text_muted, text_primary, text_secondary,
    tooltip, tooltip_string,
};
use crate::state::{MemoryFactItem, MemoryHistoryItem, truncate_single_line};

const SOUL_PREVIEW_MAX_LINES: usize = 200;
const HISTORY_PREVIEW_MAX_ENTRIES: usize = 10;
const HISTORY_DIFF_PREVIEW_LINES: usize = 2;
const DIFF_LINE_MAX_CHARS: usize = 72;

/// Read-only snapshot rendered by the memory home and detail pages.
pub struct MemoryPagesView<'a> {
    pub facts: &'a [MemoryFactItem],
    pub topic_files: &'a [String],
    pub journal_files: &'a [String],
    pub has_soul: bool,
    pub soul_content: Option<&'a str>,
    pub soul_line_count: usize,
    pub soul_path: &'a str,
    pub memory_path: &'a str,
    pub memory_dir: &'a str,
    pub memory_journal_dir: &'a str,
    pub history: &'a [MemoryHistoryItem],
}

/// User intent emitted by the memory home and detail pages.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryPageAction {
    OpenMemoryDetail,
    OpenSoulDetail,
    OpenTopicsDetail,
    BackToHome,
    Refresh,
    OpenMemoryMoreMenu,
    AddFact,
    ForgetFact(String),
    UndoLast,
    ToggleHistoryExpanded,
    ToggleJournalsExpanded,
    OpenPath(String),
}

/// Callback invoked with the memory page action, window and app context.
pub type MemoryActionCallback = Arc<dyn Fn(MemoryPageAction, &mut Window, &mut App) + 'static>;

/// Whether any history entry can still be undone.
pub fn has_undoable_history(history: &[MemoryHistoryItem]) -> bool {
    history.iter().any(|item| item.undoable)
}

/// Compact one-line summary for a history entry: `time · actor · +N / -M`.
pub fn format_history_summary(item: &MemoryHistoryItem) -> String {
    let mut parts: Vec<String> = Vec::new();
    let time = item.time_label.trim();
    if !time.is_empty() {
        parts.push(time.to_string());
    }
    let actor = item.actor_label.trim();
    if !actor.is_empty() {
        parts.push(actor.to_string());
    }
    parts.push(format!("+{} / -{}", item.added.len(), item.removed.len()));
    parts.join(" · ")
}

/// Filter memory facts with whitespace-separated tokens (case-insensitive);
/// every token must match either the fact text or its optional date.
pub fn filter_memory_facts<'a>(
    facts: &'a [MemoryFactItem],
    query: &str,
) -> Vec<&'a MemoryFactItem> {
    let tokens: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if tokens.is_empty() {
        return facts.iter().collect();
    }
    facts
        .iter()
        .filter(|fact| {
            let text = fact.text.to_lowercase();
            let date = fact.date.as_deref().unwrap_or("").to_lowercase();
            tokens
                .iter()
                .all(|token| text.contains(token) || date.contains(token))
        })
        .collect()
}

/// Up to `max_lines` compact diff lines formatted as `+ ...` / `- ...`.
pub fn history_diff_preview(item: &MemoryHistoryItem, max_lines: usize) -> Vec<String> {
    let mut preview = Vec::new();
    if max_lines == 0 {
        return preview;
    }
    for line in &item.added {
        if preview.len() >= max_lines {
            return preview;
        }
        preview.push(format!(
            "+ {}",
            truncate_single_line(line, DIFF_LINE_MAX_CHARS)
        ));
    }
    for line in &item.removed {
        if preview.len() >= max_lines {
            break;
        }
        preview.push(format!(
            "- {}",
            truncate_single_line(line, DIFF_LINE_MAX_CHARS)
        ));
    }
    preview
}

/// Join a filename onto a memory directory path.
pub fn join_child_path(dir: &str, filename: &str) -> String {
    Path::new(dir).join(filename).display().to_string()
}

/// Take up to `max_lines` lines from SOUL.md plus a truncation flag.
pub fn truncate_soul_preview(content: &str, max_lines: usize) -> (Vec<String>, bool) {
    let mut lines = content.lines();
    let shown: Vec<String> = lines.by_ref().take(max_lines).map(str::to_string).collect();
    let truncated = lines.next().is_some();
    (shown, truncated)
}

fn page_column() -> Div {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .w_full()
        .min_w(px(0.))
        .gap(px(8.))
}

fn action_link(
    id: impl Into<SharedString>,
    on_action: &MemoryActionCallback,
    action: MemoryPageAction,
) -> gpui::Stateful<Div> {
    let on_action = Arc::clone(on_action);
    settings_ui::link_shell(id).on_click(
        move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
            on_action(action.clone(), window, cx);
        },
    )
}

fn back_row(on_action: &MemoryActionCallback) -> Div {
    settings_ui::row().child(
        action_link("memory-page-back", on_action, MemoryPageAction::BackToHome)
            .child(render_ui_icon(UiIcon::Back, 20., 14., text_secondary()))
            .child("记忆与技能"),
    )
}

fn collapsible_toggle(
    id: impl Into<SharedString>,
    label: String,
    expanded: bool,
    on_action: &MemoryActionCallback,
    action: MemoryPageAction,
) -> Div {
    settings_ui::row().mt(px(4.)).child(
        action_link(id, on_action, action)
            .text_color(text_secondary())
            .child(render_ui_icon(
                if expanded {
                    UiIcon::ChevronDown
                } else {
                    UiIcon::ChevronRight
                },
                18.,
                13.,
                text_secondary(),
            ))
            .child(label),
    )
}

fn empty_card(icon: UiIcon, title: &str, description: &str) -> Div {
    settings_ui::card().child(
        div()
            .flex()
            .flex_col()
            .items_center()
            .gap(px(6.))
            .w_full()
            .px(px(12.))
            .py(px(20.))
            .child(render_ui_icon(icon, 22., 16., text_muted()))
            .child(
                div()
                    .text_size(px(13.))
                    .font_family(UI_FONT)
                    .text_color(text_primary())
                    .child(title.to_string()),
            )
            .child(
                settings_ui::caption(description.to_string())
                    .text_center()
                    .text_color(text_secondary()),
            ),
    )
}

fn home_entry_row(
    id: impl Into<SharedString>,
    title: &str,
    subtitle: String,
    first: bool,
    on_action: &MemoryActionCallback,
    action: MemoryPageAction,
) -> Stateful<Div> {
    let mut row = action_link(id, on_action, action)
        .w_full()
        .rounded(px(0.))
        .px(px(12.))
        .py(px(11.))
        .gap(px(8.))
        .hover(|s| s.bg(surface_hover()))
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(3.))
                .flex_1()
                .min_w(px(0.))
                .child(
                    div()
                        .truncate()
                        .font_family(UI_FONT)
                        .text_color(text_primary())
                        .child(title.to_string()),
                )
                .child(settings_ui::caption(subtitle).truncate()),
        )
        .child(render_ui_icon(UiIcon::ChevronRight, 18., 13., text_muted()));
    if !first {
        row = row.border_t_1().border_color(divider());
    }
    row
}

/// Render the "记忆" group on the 记忆与技能 home page.
pub fn render_memory_home_section(
    view: &MemoryPagesView<'_>,
    on_action: &MemoryActionCallback,
) -> AnyElement {
    let facts_subtitle = if has_undoable_history(view.history) {
        format!("{} 条事实 · 可撤销", view.facts.len())
    } else {
        format!("{} 条事实", view.facts.len())
    };
    let soul_subtitle = if view.has_soul {
        format!("已配置 · {} 行", view.soul_line_count)
    } else {
        "未配置 · 点击查看或创建".to_string()
    };
    let topics_subtitle = if view.topic_files.is_empty() && view.journal_files.is_empty() {
        "暂无专题与月志".to_string()
    } else {
        format!(
            "{} 篇专题 · {} 份月志",
            view.topic_files.len(),
            view.journal_files.len()
        )
    };

    let group = settings_ui::card()
        .child(home_entry_row(
            "memory-page-home-facts",
            "长期记忆 · MEMORY.md",
            facts_subtitle,
            true,
            on_action,
            MemoryPageAction::OpenMemoryDetail,
        ))
        .child(home_entry_row(
            "memory-page-home-soul",
            "人设与偏好 · SOUL.md",
            soul_subtitle,
            false,
            on_action,
            MemoryPageAction::OpenSoulDetail,
        ))
        .child(home_entry_row(
            "memory-page-home-topics",
            "专题与日志 · memory/",
            topics_subtitle,
            false,
            on_action,
            MemoryPageAction::OpenTopicsDetail,
        ));

    page_column()
        .child(
            settings_ui::row()
                .child(settings_ui::heading("记忆"))
                .child(
                    action_link("memory-page-refresh", on_action, MemoryPageAction::Refresh)
                        .text_color(text_secondary())
                        .child(render_ui_icon(
                            UiIcon::Regenerate,
                            16.,
                            12.,
                            text_secondary(),
                        ))
                        .child("刷新"),
                ),
        )
        .child(group)
        .into_any_element()
}

fn history_full_tooltip(item: &MemoryHistoryItem) -> String {
    let mut lines = vec![format_history_summary(item)];
    for added in &item.added {
        lines.push(format!("+ {added}"));
    }
    for removed in &item.removed {
        lines.push(format!("- {removed}"));
    }
    lines.join("\n")
}

fn history_row(
    index: usize,
    item: &MemoryHistoryItem,
    newest_undoable_index: Option<usize>,
    first: bool,
    on_action: &MemoryActionCallback,
) -> Stateful<Div> {
    let mut top = settings_ui::row().child(
        settings_ui::caption(format_history_summary(item))
            .flex_1()
            .min_w(px(0.))
            .truncate(),
    );
    if item.undoable && Some(index) == newest_undoable_index {
        top = top.child(
            action_link(
                SharedString::from(format!("memory-page-undo-{index}")),
                on_action,
                MemoryPageAction::UndoLast,
            )
            .px(px(4.))
            .py(px(2.))
            .text_color(accent())
            .child("撤销"),
        );
    } else if item.undoable {
        top = top.child(settings_ui::caption("可撤销").flex_none());
    }

    let mut container = div()
        .id(SharedString::from(format!("memory-page-history-{index}")))
        .flex()
        .flex_col()
        .gap(px(4.))
        .w_full()
        .min_w(px(0.))
        .px(px(12.))
        .py(px(9.))
        .when(!first, |d| d.border_t_1().border_color(divider()))
        .tooltip(tooltip_string(history_full_tooltip(item)))
        .child(top);
    for line in history_diff_preview(item, HISTORY_DIFF_PREVIEW_LINES) {
        let color = if line.starts_with("- ") {
            text_muted()
        } else {
            text_secondary()
        };
        container = container.child(
            div()
                .w_full()
                .min_w(px(0.))
                .truncate()
                .font_family(MONO_FONT)
                .text_size(px(12.))
                .text_color(color)
                .child(line),
        );
    }
    container
}

/// Render the MEMORY.md detail page (quick add, filterable facts, history).
pub fn render_memory_detail(
    view: &MemoryPagesView<'_>,
    add_fact_input: AnyElement,
    filter_input: AnyElement,
    filter_query: &str,
    history_expanded: bool,
    on_action: &MemoryActionCallback,
) -> AnyElement {
    let mut column = page_column()
        .child(back_row(on_action))
        .child(
            settings_ui::row()
                .child(settings_ui::heading("长期记忆 · MEMORY.md"))
                .child(
                    action_link(
                        "memory-page-more",
                        on_action,
                        MemoryPageAction::OpenMemoryMoreMenu,
                    )
                    .tooltip(tooltip_string(view.memory_path.to_string()))
                    .child(render_ui_icon(
                        UiIcon::More,
                        20.,
                        14.,
                        text_secondary(),
                    )),
                ),
        )
        .child(
            settings_ui::card().p(px(12.)).child(
                settings_ui::row()
                    .child(div().flex_1().min_w(px(0.)).child(add_fact_input))
                    .child(
                        settings_ui::action_button_shell(
                            "memory-page-add-fact",
                            "记住",
                            true,
                            ButtonTone::Primary,
                        )
                        .on_click({
                            let on_action = Arc::clone(on_action);
                            move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
                                on_action(MemoryPageAction::AddFact, window, cx);
                            }
                        }),
                    ),
            ),
        );

    if view.facts.is_empty() {
        column = column.child(empty_card(
            UiIcon::Document,
            "暂无长期记忆",
            "可在上方手动记住一条，或在对话中让 Metis 记住重要信息。",
        ));
    } else {
        let filtered = filter_memory_facts(view.facts, filter_query);
        let filter_card = settings_ui::card()
            .p(px(12.))
            .gap(px(8.))
            .child(
                settings_ui::row()
                    .child(settings_ui::caption("筛选记忆（内容或日期）").flex_1())
                    .child(
                        settings_ui::caption(format!(
                            "匹配 {} / {}",
                            filtered.len(),
                            view.facts.len()
                        ))
                        .flex_none(),
                    ),
            )
            .child(filter_input);
        column = column.child(filter_card);

        if filtered.is_empty() {
            column = column.child(
                settings_ui::card().child(
                    settings_ui::row()
                        .justify_center()
                        .px(px(12.))
                        .py(px(18.))
                        .child(settings_ui::caption(
                            "没有匹配的长期记忆，请尝试其他关键词。",
                        )),
                ),
            );
        } else {
            let mut list = settings_ui::card();
            for (index, fact) in filtered.iter().enumerate() {
                let raw_line = fact.raw_line.clone();
                let mut fact_row = div()
                    .id(SharedString::from(format!("memory-page-fact-{index}")))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .w_full()
                    .min_w(px(0.))
                    .px(px(12.))
                    .py(px(8.))
                    .when(index > 0, |d| d.border_t_1().border_color(divider()))
                    .tooltip(tooltip_string(fact.raw_line.clone()));
                if let Some(date) = fact.date.as_deref().filter(|d| !d.trim().is_empty()) {
                    fact_row = fact_row.child(
                        div()
                            .flex_none()
                            .font_family(MONO_FONT)
                            .text_size(px(12.))
                            .text_color(text_muted())
                            .child(date.to_string()),
                    );
                }
                fact_row = fact_row
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.))
                            .font_family(UI_FONT)
                            .text_size(px(13.))
                            .text_color(text_primary())
                            .child(fact.text.clone()),
                    )
                    .child(
                        action_link(
                            SharedString::from(format!("memory-page-forget-{index}")),
                            on_action,
                            MemoryPageAction::ForgetFact(raw_line),
                        )
                        .tooltip(tooltip("忘记这条记忆"))
                        .child(render_ui_icon(
                            UiIcon::Close,
                            16.,
                            12.,
                            text_secondary(),
                        )),
                    );
                list = list.child(fact_row);
            }
            column = column.child(list);
        }
    }

    if !view.history.is_empty() {
        column = column.child(collapsible_toggle(
            "memory-page-history-toggle",
            format!("最近变更 {}", view.history.len()),
            history_expanded,
            on_action,
            MemoryPageAction::ToggleHistoryExpanded,
        ));
        if history_expanded {
            let newest_undoable_index = view.history.iter().position(|item| item.undoable);
            let mut history_card = settings_ui::card();
            for (index, item) in view
                .history
                .iter()
                .take(HISTORY_PREVIEW_MAX_ENTRIES)
                .enumerate()
            {
                history_card = history_card.child(history_row(
                    index,
                    item,
                    newest_undoable_index,
                    index == 0,
                    on_action,
                ));
            }
            column = column.child(history_card);
        }
    }

    column.into_any_element()
}

/// Render the SOUL.md detail page (preview or create guidance).
pub fn render_soul_detail(
    view: &MemoryPagesView<'_>,
    on_action: &MemoryActionCallback,
) -> AnyElement {
    let mut column = page_column().child(back_row(on_action)).child(
        settings_ui::row()
            .child(settings_ui::heading("人设与偏好 · SOUL.md"))
            .child(
                action_link(
                    "memory-page-soul-open",
                    on_action,
                    MemoryPageAction::OpenPath(view.soul_path.to_string()),
                )
                .text_color(text_secondary())
                .child(render_ui_icon(
                    UiIcon::ExternalLink,
                    18.,
                    13.,
                    text_secondary(),
                ))
                .child("外部打开"),
            ),
    );

    match view
        .soul_content
        .filter(|content| !content.trim().is_empty())
    {
        Some(content) if view.has_soul => {
            let (lines, truncated) = truncate_soul_preview(content, SOUL_PREVIEW_MAX_LINES);
            let mut preview_card = settings_ui::card().p(px(12.)).gap(px(4.));
            for line in lines {
                preview_card = preview_card.child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .min_h(px(18.))
                        .font_family(UI_FONT)
                        .text_size(px(13.))
                        .text_color(text_primary())
                        .child(line),
                );
            }
            if truncated {
                preview_card = preview_card.child(
                    settings_ui::notice_line(
                        "内容较长，仅展示前 200 行；请点击右上角「外部打开」查看或编辑完整文件。",
                        NoticeTone::Info,
                    )
                    .pt(px(4.)),
                );
            }
            column = column
                .child(preview_card)
                .child(
                    div()
                        .id("memory-page-soul-path")
                        .w_full()
                        .min_w(px(0.))
                        .truncate()
                        .font_family(MONO_FONT)
                        .text_size(px(12.))
                        .text_color(text_muted())
                        .child(view.soul_path.to_string())
                        .tooltip(tooltip_string(view.soul_path.to_string())),
                )
                .child(settings_ui::caption(
                    "在外部编辑器修改保存后，返回点击刷新即可生效。",
                ));
        }
        _ => {
            let create_path = view.soul_path.to_string();
            let on_action = Arc::clone(on_action);
            column = column.child(
                settings_ui::card()
                    .py(px(24.))
                    .px(px(14.))
                    .items_center()
                    .gap(px(8.))
                    .child(render_ui_icon(UiIcon::Document, 24., 17., text_muted()))
                    .child(
                        div()
                            .font_family(UI_FONT)
                            .text_size(px(13.))
                            .text_color(text_primary())
                            .child("尚未配置 SOUL.md"),
                    )
                    .child(
                        settings_ui::caption("SOUL.md 用于记录你的长期工作风格、称呼与协作偏好。")
                            .text_center(),
                    )
                    .child(
                        settings_ui::action_button_shell(
                            "memory-page-soul-create",
                            "创建并打开 SOUL.md",
                            true,
                            ButtonTone::Primary,
                        )
                        .mt(px(4.))
                        .on_click(
                            move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
                                on_action(
                                    MemoryPageAction::OpenPath(create_path.clone()),
                                    window,
                                    cx,
                                );
                            },
                        ),
                    ),
            );
        }
    }

    column.into_any_element()
}

fn file_entry_row(
    id: String,
    filename: &str,
    full_path: String,
    first: bool,
    on_action: &MemoryActionCallback,
) -> Stateful<Div> {
    action_link(id, on_action, MemoryPageAction::OpenPath(full_path.clone()))
        .w_full()
        .min_w(px(0.))
        .rounded(px(0.))
        .px(px(12.))
        .py(px(9.))
        .gap(px(8.))
        .when(!first, |d| d.border_t_1().border_color(divider()))
        .tooltip(tooltip_string(full_path))
        .child(render_ui_icon(UiIcon::Document, 18., 14., text_secondary()))
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .font_family(UI_FONT)
                .text_color(text_primary())
                .child(filename.to_string()),
        )
        .child(render_ui_icon(UiIcon::ExternalLink, 18., 13., text_muted()))
}

/// Render the topic notes and monthly journals detail page.
pub fn render_topics_detail(
    view: &MemoryPagesView<'_>,
    journals_expanded: bool,
    on_action: &MemoryActionCallback,
) -> AnyElement {
    let mut column = page_column()
        .child(back_row(on_action))
        .child(
            settings_ui::row()
                .child(settings_ui::heading("专题与日志 · memory/"))
                .child(
                    action_link(
                        "memory-page-topics-open-dir",
                        on_action,
                        MemoryPageAction::OpenPath(view.memory_dir.to_string()),
                    )
                    .text_color(text_secondary())
                    .child(render_ui_icon(UiIcon::Folder, 18., 14., text_secondary()))
                    .child("打开目录"),
                ),
        )
        .child(settings_ui::caption(format!("专题笔记  {}", view.topic_files.len())).flex_none());

    if view.topic_files.is_empty() {
        column = column.child(
            settings_ui::card().child(
                settings_ui::caption(
                    "暂无专题笔记。较长的背景信息可拆分为 memory/<topic>.md，按需读取。",
                )
                .p(px(12.)),
            ),
        );
    } else {
        let mut topics_card = settings_ui::card();
        for (index, topic) in view.topic_files.iter().enumerate() {
            let full_path = join_child_path(view.memory_dir, topic);
            topics_card = topics_card.child(file_entry_row(
                format!("memory-page-topic-{index}"),
                topic,
                full_path,
                index == 0,
                on_action,
            ));
        }
        column = column.child(topics_card);
    }

    if !view.journal_files.is_empty() {
        column = column.child(collapsible_toggle(
            "memory-page-journals-toggle",
            format!("月度日志 {}", view.journal_files.len()),
            journals_expanded,
            on_action,
            MemoryPageAction::ToggleJournalsExpanded,
        ));
        if journals_expanded {
            let mut journals_card = settings_ui::card();
            for (index, file) in view.journal_files.iter().enumerate() {
                let full_path = join_child_path(view.memory_journal_dir, file);
                journals_card = journals_card.child(file_entry_row(
                    format!("memory-page-journal-{index}"),
                    file,
                    full_path,
                    index == 0,
                    on_action,
                ));
            }
            column = column.child(journals_card);
        }
    }

    column.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(date: Option<&str>, text: &str) -> MemoryFactItem {
        MemoryFactItem {
            raw_line: format!("- {text}"),
            date: date.map(str::to_string),
            text: text.to_string(),
        }
    }

    fn history(
        id: &str,
        time: &str,
        actor: &str,
        added: &[&str],
        removed: &[&str],
        undoable: bool,
    ) -> MemoryHistoryItem {
        MemoryHistoryItem {
            id: id.to_string(),
            time_label: time.to_string(),
            actor_label: actor.to_string(),
            added: added.iter().map(|s| s.to_string()).collect(),
            removed: removed.iter().map(|s| s.to_string()).collect(),
            undoable,
        }
    }

    #[test]
    fn undoable_history_detection() {
        assert!(!has_undoable_history(&[]));
        let locked = vec![history("h1", "10:00", "用户", &["a"], &[], false)];
        assert!(!has_undoable_history(&locked));
        let mixed = vec![
            history("h1", "10:00", "用户", &["a"], &[], false),
            history("h2", "10:05", "Agent", &["b"], &["c"], true),
        ];
        assert!(has_undoable_history(&mixed));
    }

    #[test]
    fn history_summary_formats_time_actor_and_counts() {
        let item = history("h1", "12-31 10:00", "Agent", &["a", "b"], &["c"], true);
        assert_eq!(
            format_history_summary(&item),
            "12-31 10:00 · Agent · +2 / -1"
        );

        let bare = history("h2", "", " ", &[], &[], false);
        assert_eq!(format_history_summary(&bare), "+0 / -0");

        let only_time = history("h3", "昨天 09:30", "", &["x"], &[], false);
        assert_eq!(format_history_summary(&only_time), "昨天 09:30 · +1 / -0");
    }

    #[test]
    fn filter_facts_matches_tokens_across_text_and_date_case_insensitively() {
        let facts = vec![
            fact(Some("2027-01-03"), "Prefers concise Rust code"),
            fact(Some("2026-11-20"), "喜欢简体中文回复"),
            fact(None, "Uses Windows PowerShell"),
        ];

        assert_eq!(filter_memory_facts(&facts, "").len(), 3);
        assert_eq!(filter_memory_facts(&facts, "  \t\n ").len(), 3);
        assert_eq!(filter_memory_facts(&facts, "RUST").len(), 1);
        assert_eq!(filter_memory_facts(&facts, "2026").len(), 1);
        assert_eq!(filter_memory_facts(&facts, "中文").len(), 1);

        // One token from text, another from date: still one match.
        let cross = filter_memory_facts(&facts, "rust 2027-01");
        assert_eq!(cross.len(), 1);
        assert_eq!(cross[0].text, "Prefers concise Rust code");

        assert!(filter_memory_facts(&facts, "rust 中文").is_empty());
        assert!(filter_memory_facts(&facts, "nonexistent").is_empty());
    }

    #[test]
    fn diff_preview_formats_prefixes_limits_and_truncates() {
        let item = history(
            "h1",
            "10:00",
            "用户",
            &["first added", "second added"],
            &["old removed", "extra removed"],
            false,
        );
        assert_eq!(
            history_diff_preview(&item, 2),
            vec!["+ first added", "+ second added"]
        );
        assert_eq!(history_diff_preview(&item, 3)[2], "- old removed");
        assert_eq!(history_diff_preview(&item, 0), Vec::<String>::new());

        let removed_only = history("h2", "10:00", "用户", &[], &["gone"], false);
        assert_eq!(history_diff_preview(&removed_only, 2), vec!["- gone"]);

        let long = "word ".repeat(60);
        let long_item = history("h3", "10:00", "", &[&long], &[], false);
        let preview = history_diff_preview(&long_item, 2);
        assert_eq!(preview.len(), 1);
        assert!(preview[0].starts_with("+ "));
        assert!(preview[0].ends_with('…'));
        assert!(!preview[0].contains('\n'));
    }

    #[test]
    fn join_child_path_uses_path_join() {
        let joined = join_child_path("C:\\Users\\metis\\memory", "rust.md");
        assert_eq!(
            Path::new(&joined),
            Path::new("C:\\Users\\metis\\memory").join("rust.md")
        );
    }

    #[test]
    fn soul_preview_truncates_after_max_lines() {
        let (lines, truncated) = truncate_soul_preview("a\r\nb\nc\n", 2);
        assert_eq!(lines, vec!["a".to_string(), "b".to_string()]);
        assert!(truncated);

        let (exact, truncated) = truncate_soul_preview("a\nb", 2);
        assert_eq!(exact.len(), 2);
        assert!(!truncated);

        let (empty, truncated) = truncate_soul_preview("", 200);
        assert!(empty.is_empty());
        assert!(!truncated);

        let (zero, truncated) = truncate_soul_preview("only line", 0);
        assert!(zero.is_empty());
        assert!(truncated);
    }
}
