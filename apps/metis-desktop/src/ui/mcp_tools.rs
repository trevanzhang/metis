//! MCP tool directory browser for the unified settings detail page.
//!
//! Discovery and authorization are deliberately kept apart: every advertised
//! tool (raw name + description) is listed for browsing, while only the
//! tools the user explicitly checks enter `mcp_selected` and get saved into
//! the whitelist. Rendering never auto-selects anything; group batch buttons
//! only affect the currently visible (search/selected-filtered) tools of that
//! group.
//!
//! Tools whose name contains `__` are grouped by the prefix before the first
//! `__` (Magpie tools like `magpie__web_search`); all other tools are listed
//! as ordinary flat rows.

use std::collections::{HashMap, HashSet};

use gpui::prelude::*;
use gpui::{AnyElement, ClickEvent, Context, SharedString, Window, div, px};

use super::MetisView;
use super::fields::FieldId;
use super::icons::{self, UiIcon};
use super::settings_ui::{self, ButtonTone, NoticeTone};
use super::theme::{
    UI_FONT, accent, accent_border, accent_soft, border_strong, divider, surface, surface_hover,
    text_muted, text_primary, text_secondary, tooltip, tooltip_string, warning,
};

/// Descriptions are shown as one-line previews; the full text stays in the
/// row tooltip together with the full raw tool name.
const DESCRIPTION_PREVIEW_CHARS: usize = 72;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolSelectIssue {
    UnsafeName,
    CaseConflict,
}

impl ToolSelectIssue {
    fn hint(self) -> &'static str {
        match self {
            Self::UnsafeName => "名称含空白或分隔符，无法安全写入白名单",
            Self::CaseConflict => "与其他工具仅大小写不同，禁止勾选以避免误授权",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolEntry {
    /// Raw tool name as advertised by the server (used in the whitelist).
    name: String,
    /// Display label: the part after the group prefix for grouped tools,
    /// otherwise the raw name.
    title: String,
    description: String,
    description_preview: String,
    issue: Option<ToolSelectIssue>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolGroup {
    key: String,
    entries: Vec<ToolEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolDirectory {
    groups: Vec<ToolGroup>,
    ungrouped: Vec<ToolEntry>,
    matched_count: usize,
    catalog_count: usize,
    selected_count: usize,
    missing_selected: Vec<String>,
    /// ASCII-lowercase tool names advertised by more than one distinct
    /// spelling in the full catalog (even when search hides one of them).
    case_conflicts: HashSet<String>,
}

/// Split `prefix__rest` at the first `__`. Empty prefixes/suffixes are treated
/// as ordinary tool names rather than groups.
fn split_tool_group(name: &str) -> Option<(&str, &str)> {
    let (prefix, rest) = name.split_once("__")?;
    if prefix.is_empty() || rest.is_empty() {
        None
    } else {
        Some((prefix, rest))
    }
}

fn query_tokens(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_lowercase).collect()
}

fn matches_tokens(name: &str, description: &str, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let name = name.to_lowercase();
    let description = description.to_lowercase();
    tokens
        .iter()
        .all(|token| name.contains(token) || description.contains(token))
}

/// Backend whitelist parsing (`parse_tool_list`) splits on comma/semicolon
/// (ASCII or fullwidth), newlines and any Unicode whitespace, then trims and
/// dedupes. A tool name is only selectable when that serialization round-trips
/// to exactly the same single tool, so checking one row can never grant extra
/// tools after saving.
fn is_roundtrip_safe_name(name: &str) -> bool {
    !name.is_empty()
        && !name.chars().any(|ch| {
            ch.is_whitespace() || ch.is_control() || matches!(ch, ',' | '，' | ';' | '；')
        })
}

fn case_key(name: &str) -> String {
    // Matches `ReadOnlyToolPolicy`'s ASCII-only lowercase lookup.
    name.to_ascii_lowercase()
}

fn description_preview(description: &str) -> String {
    let normalized = description.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = normalized.chars();
    let mut preview: String = chars.by_ref().take(DESCRIPTION_PREVIEW_CHARS).collect();
    if chars.next().is_some() {
        preview.push('…');
    }
    preview
}

/// Drop blank and duplicate tool names so element IDs stay unique and counts
/// never double-count the same advertised tool. The first entry wins.
fn clean_catalog(catalog: &[(String, String)]) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut cleaned = Vec::with_capacity(catalog.len());
    for (name, description) in catalog {
        if name.trim().is_empty() || !seen.insert(name.clone()) {
            continue;
        }
        cleaned.push((name.clone(), description.clone()));
    }
    cleaned
}

/// Distinct advertised spellings that map to the same policy lookup key.
fn case_conflict_keys(catalog: &[(String, String)]) -> HashSet<String> {
    let mut first_spelling: HashMap<String, &str> = HashMap::new();
    let mut conflicts = HashSet::new();
    for (name, _) in catalog {
        let key = case_key(name);
        match first_spelling.get(&key) {
            Some(existing) if *existing != name.as_str() => {
                conflicts.insert(key);
            }
            Some(_) => {}
            None => {
                first_spelling.insert(key, name.as_str());
            }
        }
    }
    conflicts
}

fn entry_select_issue(
    name: &str,
    case_conflicts: &HashSet<String>,
    selected_by_case: &HashMap<String, Vec<&str>>,
) -> Option<ToolSelectIssue> {
    if !is_roundtrip_safe_name(name) {
        return Some(ToolSelectIssue::UnsafeName);
    }
    let key = case_key(name);
    if case_conflicts.contains(&key)
        || selected_by_case
            .get(&key)
            .is_some_and(|names| names.iter().any(|other| *other != name))
    {
        return Some(ToolSelectIssue::CaseConflict);
    }
    None
}

fn has_selected_case_alias(selected: &[String], name: &str) -> bool {
    selected
        .iter()
        .any(|item| item.as_str() != name && item.eq_ignore_ascii_case(name))
}

fn can_add_tool(name: &str, case_conflicts: &HashSet<String>, selected: &[String]) -> bool {
    is_roundtrip_safe_name(name)
        && !case_conflicts.contains(&case_key(name))
        && !has_selected_case_alias(selected, name)
}

fn build_directory(
    catalog: &[(String, String)],
    query: &str,
    selected: &[String],
    only_selected: bool,
) -> ToolDirectory {
    let catalog = clean_catalog(catalog);
    let case_conflicts = case_conflict_keys(&catalog);
    let tokens = query_tokens(query);
    let selected_set: HashSet<&str> = selected.iter().map(String::as_str).collect();
    let mut selected_by_case: HashMap<String, Vec<&str>> = HashMap::new();
    for name in selected {
        selected_by_case
            .entry(case_key(name))
            .or_default()
            .push(name.as_str());
    }

    let mut groups: Vec<ToolGroup> = Vec::new();
    let mut group_index: HashMap<String, usize> = HashMap::new();
    let mut ungrouped: Vec<ToolEntry> = Vec::new();
    let mut matched_count = 0;

    for (name, description) in &catalog {
        if only_selected && !selected_set.contains(name.as_str()) {
            continue;
        }
        if !matches_tokens(name, description, &tokens) {
            continue;
        }
        matched_count += 1;
        let preview = description_preview(description);
        let issue = entry_select_issue(name, &case_conflicts, &selected_by_case);
        match split_tool_group(name) {
            Some((prefix, rest)) => {
                let entry = ToolEntry {
                    name: name.clone(),
                    title: rest.to_string(),
                    description: description.clone(),
                    description_preview: preview,
                    issue,
                };
                if let Some(&index) = group_index.get(prefix) {
                    groups[index].entries.push(entry);
                } else {
                    group_index.insert(prefix.to_string(), groups.len());
                    groups.push(ToolGroup {
                        key: prefix.to_string(),
                        entries: vec![entry],
                    });
                }
            }
            None => ungrouped.push(ToolEntry {
                name: name.clone(),
                title: name.clone(),
                description: description.clone(),
                description_preview: preview,
                issue,
            }),
        }
    }

    let catalog_names: HashSet<&str> = catalog.iter().map(|(name, _)| name.as_str()).collect();
    let mut seen_selected = HashSet::new();
    let mut selected_count = 0;
    let mut missing_selected = Vec::new();
    for name in selected {
        if !seen_selected.insert(name.as_str()) {
            continue;
        }
        selected_count += 1;
        if !catalog_names.contains(name.as_str()) {
            missing_selected.push(name.clone());
        }
    }

    ToolDirectory {
        groups,
        ungrouped,
        matched_count,
        catalog_count: catalog.len(),
        selected_count,
        missing_selected,
        case_conflicts,
    }
}

/// Toggle one advertised tool. Deselecting is always allowed (even for a
/// stale/blocked entry); selecting requires a round-trip-safe name that is not
/// blocked by a catalog/saved case conflict.
fn toggle_selected(selected: &mut Vec<String>, name: &str, blocked: bool) -> bool {
    if let Some(index) = selected.iter().position(|item| item == name) {
        selected.remove(index);
        return true;
    }
    if blocked || !is_roundtrip_safe_name(name) || has_selected_case_alias(selected, name) {
        return false;
    }
    selected.push(name.to_string());
    true
}

/// Batch-select or deselect exactly the provided visible names, preserving
/// existing selection order and never touching any other tool. Selecting skips
/// unsafe names and case conflicts; deselecting removes visible names only.
fn select_visible(
    selected: &mut Vec<String>,
    names: &[String],
    select: bool,
    case_conflicts: &HashSet<String>,
) -> bool {
    let mut changed = false;
    if select {
        for name in names {
            if selected.iter().any(|item| item == name) {
                continue;
            }
            if !can_add_tool(name, case_conflicts, selected) {
                continue;
            }
            selected.push(name.clone());
            changed = true;
        }
    } else {
        let before = selected.len();
        selected.retain(|item| !names.iter().any(|name| name == item));
        changed = selected.len() != before;
    }
    changed
}

fn mark_settings_dirty(this: &mut MetisView) {
    this.settings_dirty = true;
    this.settings_error = None;
    this.settings_info = None;
}

fn checkbox(selected: bool, enabled: bool) -> AnyElement {
    div()
        .flex_none()
        .size(px(16.))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .border_1()
        .border_color(if selected {
            accent_border()
        } else if enabled {
            border_strong()
        } else {
            divider()
        })
        .bg(if selected { accent_soft() } else { surface() })
        .when(selected, |box_| {
            box_.child(icons::render_ui_icon(UiIcon::Check, 12., 10., accent()))
        })
        .into_any_element()
}

impl MetisView {
    fn mcp_tool_row(
        entry: &ToolEntry,
        selected: bool,
        has_divider: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = entry.name.clone();
        let blocked = entry.issue.is_some();
        let clickable = selected || !blocked;
        let tooltip_text = if entry.description.is_empty() {
            entry.name.clone()
        } else {
            format!("{}\n{}", entry.name, entry.description)
        };
        let tooltip_text = match entry.issue {
            Some(issue) => format!("{tooltip_text}\n{}", issue.hint()),
            None => tooltip_text,
        };
        let hover_bg = if selected {
            accent_soft()
        } else {
            surface_hover()
        };
        let title_color = if selected {
            accent()
        } else if blocked {
            text_muted()
        } else {
            text_primary()
        };
        let mut row = div()
            .id(SharedString::from(format!("mcp-tool-{}", entry.name)))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .w_full()
            .min_w(px(0.))
            .px(px(12.))
            .py(px(8.))
            .when(has_divider, |row| row.border_t_1().border_color(divider()))
            .when(selected, |row| row.bg(accent_soft()))
            .tooltip(tooltip_string(tooltip_text));
        if clickable {
            row = row
                .cursor_pointer()
                .hover(move |style| style.bg(hover_bg))
                .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                    if toggle_selected(&mut this.mcp_selected, &name, blocked) {
                        mark_settings_dirty(this);
                        cx.notify();
                    }
                }));
        }
        let preview = entry.description_preview.clone();
        row.child(checkbox(selected, !blocked))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .flex_1()
                    .min_w(px(0.))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.))
                            .font_family(UI_FONT)
                            .text_color(title_color)
                            .child(entry.title.clone()),
                    )
                    .when(!preview.is_empty(), |column| {
                        column.child(
                            div()
                                .truncate()
                                .text_size(px(12.))
                                .font_family(UI_FONT)
                                .text_color(text_secondary())
                                .child(preview),
                        )
                    }),
            )
            .when(entry.issue.is_some(), |row| {
                row.child(icons::render_ui_icon(
                    UiIcon::ShieldAlert,
                    14.,
                    12.,
                    warning(),
                ))
            })
            .into_any_element()
    }

    fn mcp_removable_row(id: String, name: String, cx: &mut Context<Self>) -> AnyElement {
        let remove = name.clone();
        div()
            .id(SharedString::from(format!("{id}-row")))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .w_full()
            .px(px(12.))
            .py(px(6.))
            .border_t_1()
            .border_color(divider())
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .truncate()
                    .text_size(px(13.))
                    .font_family(UI_FONT)
                    .text_color(text_primary())
                    .child(name.clone()),
            )
            .tooltip(tooltip_string(name))
            .child(
                settings_ui::link(format!("{id}-remove"), cx, move |this, _window, _cx| {
                    this.mcp_selected.retain(|item| item != &remove);
                    mark_settings_dirty(this);
                })
                .child(icons::render_ui_icon(
                    UiIcon::Close,
                    16.,
                    12.,
                    text_secondary(),
                ))
                .tooltip(tooltip("从已选白名单移除")),
            )
            .into_any_element()
    }

    pub(super) fn render_mcp_tools(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let query = self.state(FieldId::McpAllowedTools).content.clone();
        let directory = build_directory(
            &self.mcp_catalog,
            &query,
            &self.mcp_selected,
            self.mcp_only_selected,
        );
        let selected_set: HashSet<String> = self.mcp_selected.iter().cloned().collect();
        let expanded = self.mcp_expanded.clone();
        let search_field = self.render_field(FieldId::McpAllowedTools, window, cx);

        let trim_query = query.trim();
        let filtering = !trim_query.is_empty() || self.mcp_only_selected;
        let mut children: Vec<AnyElement> = Vec::new();

        children.push(
            settings_ui::row()
                .child(settings_ui::heading("工具目录与授权"))
                .child(
                    settings_ui::caption(format!(
                        "发现 {} · 已选 {}",
                        directory.catalog_count, directory.selected_count
                    ))
                    .flex_none(),
                )
                .into_any_element(),
        );

        let only_button = settings_ui::action_button_shell(
            "mcp-only-selected",
            "仅看已选",
            true,
            if self.mcp_only_selected {
                ButtonTone::Selected
            } else {
                ButtonTone::Secondary
            },
        )
        .tooltip(tooltip("只显示已勾选的已发现工具"))
        .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
            this.mcp_only_selected = !this.mcp_only_selected;
            cx.notify();
        }));

        let group_keys: Vec<String> = directory.groups.iter().map(|g| g.key.clone()).collect();
        let has_groups = !group_keys.is_empty();
        let expand_keys = group_keys.clone();
        let expand_button = settings_ui::action_button_shell(
            "mcp-expand-all",
            "展开全部",
            has_groups,
            ButtonTone::Secondary,
        )
        .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
            for key in &expand_keys {
                this.mcp_expanded.insert(key.clone());
            }
            cx.notify();
        }));
        let collapse_button = settings_ui::action_button_shell(
            "mcp-collapse-all",
            "折叠全部",
            has_groups,
            ButtonTone::Secondary,
        )
        .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
            this.mcp_expanded.clear();
            cx.notify();
        }));

        let mut search_card = settings_ui::card().p(px(12.)).gap(px(8.));
        search_card = search_card
            .child(
                settings_ui::row()
                    .child(settings_ui::caption("搜索工具（名称或描述）").flex_1())
                    .child(
                        settings_ui::caption(format!(
                            "匹配 {} / {}",
                            directory.matched_count, directory.catalog_count
                        ))
                        .flex_none(),
                    ),
            )
            .child(search_field)
            .child(
                settings_ui::row()
                    .child(only_button)
                    .child(div().flex_1())
                    .child(expand_button)
                    .child(collapse_button),
            )
            .child(
                settings_ui::notice_line(
                    "发现不自动授权；保存后仅授权已勾选工具。",
                    NoticeTone::Info,
                )
                .flex_none(),
            );
        children.push(search_card.into_any_element());

        if directory.catalog_count == 0 {
            if !directory.missing_selected.is_empty() {
                let names = directory.missing_selected.clone();
                let mut selected_card = settings_ui::card();
                selected_card = selected_card.child(
                    settings_ui::row()
                        .px(px(12.))
                        .py(px(10.))
                        .child(
                            icon_text(
                                UiIcon::Document,
                                format!("已选工具（尚未获取目录，{} 项）", names.len()),
                                text_secondary(),
                            )
                            .flex_1(),
                        )
                        .child(
                            settings_ui::action_button_shell(
                                "mcp-undiscovered-remove-all",
                                format!("移除全部 ({})", names.len()),
                                true,
                                ButtonTone::Secondary,
                            )
                            .on_click(cx.listener(
                                move |this, _event: &ClickEvent, _window, cx| {
                                    let names = names.clone();
                                    this.mcp_selected.retain(|item| !names.contains(item));
                                    mark_settings_dirty(this);
                                    cx.notify();
                                },
                            )),
                        ),
                );
                selected_card = selected_card.child(
                    settings_ui::caption("测试连接或刷新以发现工具；也可先移除已有白名单项。")
                        .px(px(12.))
                        .pb(px(8.)),
                );
                for (index, name) in directory.missing_selected.iter().enumerate() {
                    selected_card = selected_card.child(Self::mcp_removable_row(
                        format!("mcp-undiscovered-{index}"),
                        name.clone(),
                        cx,
                    ));
                }
                children.push(selected_card.into_any_element());
            }
            children.push(
                settings_ui::card()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .items_center()
                            .gap(px(4.))
                            .w_full()
                            .px(px(12.))
                            .py(px(18.))
                            .child(icons::render_ui_icon(
                                UiIcon::Document,
                                22.,
                                16.,
                                text_muted(),
                            ))
                            .child(
                                div()
                                    .text_size(px(13.))
                                    .font_family(UI_FONT)
                                    .text_color(text_primary())
                                    .child("尚未获取到工具目录"),
                            )
                            .child(
                                settings_ui::caption("测试连接或刷新后在此勾选；发现不自动授权。")
                                    .text_color(text_secondary()),
                            ),
                    )
                    .into_any_element(),
            );
        } else if directory.matched_count == 0 {
            let message = if self.mcp_only_selected {
                if trim_query.is_empty() {
                    "当前没有已选工具；关闭「仅看已选」可查看全部发现工具。"
                } else {
                    "没有匹配搜索条件的已选工具。"
                }
            } else {
                "没有匹配的工具，请尝试其他关键词。"
            };
            children.push(
                settings_ui::card()
                    .child(
                        settings_ui::row()
                            .justify_center()
                            .px(px(12.))
                            .py(px(18.))
                            .child(settings_ui::caption(message)),
                    )
                    .into_any_element(),
            );
        } else {
            // Stale selections stay removable: tools that were selected but
            // are absent from the freshly discovered catalog.
            if !directory.missing_selected.is_empty() {
                let names = directory.missing_selected.clone();
                let mut stale_card = settings_ui::card();
                stale_card = stale_card.child(
                    settings_ui::row()
                        .px(px(12.))
                        .py(px(10.))
                        .child(
                            icon_text(
                                UiIcon::ShieldAlert,
                                format!("已选但当前目录未发现（{} 项）", names.len()),
                                warning(),
                            )
                            .flex_1(),
                        )
                        .child(
                            settings_ui::action_button_shell(
                                "mcp-stale-remove-all",
                                format!("移除全部 ({})", names.len()),
                                true,
                                ButtonTone::Secondary,
                            )
                            .on_click(cx.listener(
                                move |this, _event: &ClickEvent, _window, cx| {
                                    let names = names.clone();
                                    this.mcp_selected.retain(|item| !names.contains(item));
                                    mark_settings_dirty(this);
                                    cx.notify();
                                },
                            )),
                        ),
                );
                stale_card = stale_card.child(
                    settings_ui::caption("可能已改名或下线，仍保留至保存；可逐项移除。")
                        .px(px(12.))
                        .pb(px(8.)),
                );
                for (index, name) in directory.missing_selected.iter().enumerate() {
                    stale_card = stale_card.child(Self::mcp_removable_row(
                        format!("mcp-stale-{index}"),
                        name.clone(),
                        cx,
                    ));
                }
                children.push(stale_card.into_any_element());
            }

            for group in &directory.groups {
                let visible_names: Vec<String> = group
                    .entries
                    .iter()
                    .map(|entry| entry.name.clone())
                    .collect();
                let selected_visible = visible_names
                    .iter()
                    .filter(|name| selected_set.contains(*name))
                    .count();
                let selected_any = group
                    .entries
                    .iter()
                    .any(|entry| selected_set.contains(&entry.name));
                let pending_addable = group
                    .entries
                    .iter()
                    .any(|entry| !selected_set.contains(&entry.name) && entry.issue.is_none());
                let action_enabled = pending_addable || selected_any;
                let select_on_click = pending_addable;
                let is_expanded = filtering || expanded.contains(&group.key);
                let toggle_key = group.key.clone();
                let mut header_left = div()
                    .id(SharedString::from(format!(
                        "mcp-group-header-{}",
                        group.key
                    )))
                    .flex()
                    .flex_1()
                    .min_w(px(0.))
                    .flex_row()
                    .items_center()
                    .gap(px(6.))
                    .px(px(4.))
                    .py(px(5.))
                    .rounded(px(6.))
                    .tooltip(tooltip_string(format!("{}__*", group.key)))
                    .child(icons::render_ui_icon(
                        if is_expanded {
                            UiIcon::ChevronDown
                        } else {
                            UiIcon::ChevronRight
                        },
                        18.,
                        13.,
                        text_secondary(),
                    ))
                    .child(
                        div()
                            .truncate()
                            .text_size(px(13.))
                            .font_family(UI_FONT)
                            .text_color(text_primary())
                            .child(group.key.clone()),
                    )
                    .child(
                        settings_ui::caption(format!(
                            "已选 {}/{}",
                            selected_visible,
                            visible_names.len()
                        ))
                        .flex_none(),
                    );
                if !filtering {
                    header_left = header_left
                        .cursor_pointer()
                        .hover(|style| style.bg(surface_hover()))
                        .on_click(cx.listener(move |this, _event: &ClickEvent, _window, cx| {
                            if !this.mcp_expanded.remove(&toggle_key) {
                                this.mcp_expanded.insert(toggle_key.clone());
                            }
                            cx.notify();
                        }));
                }
                let toggle_names = visible_names.clone();
                let toggle_conflicts = directory.case_conflicts.clone();
                let toggle_tip = if action_enabled {
                    "仅作用于当前可见工具"
                } else {
                    "当前可见工具均不可勾选"
                };
                let toggle_label = if pending_addable {
                    "全选"
                } else if selected_any {
                    "取消全选"
                } else {
                    "全选"
                };
                let toggle_button = settings_ui::action_button_shell(
                    SharedString::from(format!("mcp-group-toggle-{}", group.key)),
                    toggle_label,
                    action_enabled,
                    if !select_on_click && selected_any {
                        ButtonTone::Selected
                    } else {
                        ButtonTone::Secondary
                    },
                )
                .tooltip(tooltip(toggle_tip))
                .on_click(cx.listener(
                    move |this, _event: &ClickEvent, _window, cx| {
                        if select_visible(
                            &mut this.mcp_selected,
                            &toggle_names,
                            select_on_click,
                            &toggle_conflicts,
                        ) {
                            mark_settings_dirty(this);
                        }
                        cx.notify();
                    },
                ));

                let mut group_card = settings_ui::card();
                group_card = group_card.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(8.))
                        .w_full()
                        .px(px(8.))
                        .py(px(5.))
                        .child(header_left)
                        .child(toggle_button),
                );
                if is_expanded {
                    for entry in &group.entries {
                        let selected = selected_set.contains(&entry.name);
                        group_card =
                            group_card.child(Self::mcp_tool_row(entry, selected, true, cx));
                    }
                }
                children.push(group_card.into_any_element());
            }

            if !directory.ungrouped.is_empty() {
                if !directory.groups.is_empty() {
                    children.push(
                        settings_ui::caption(format!("其他工具（{}）", directory.ungrouped.len()))
                            .flex_none()
                            .into_any_element(),
                    );
                }
                let mut flat_card = settings_ui::card();
                for (index, entry) in directory.ungrouped.iter().enumerate() {
                    let selected = selected_set.contains(&entry.name);
                    flat_card = flat_card.child(Self::mcp_tool_row(entry, selected, index > 0, cx));
                }
                children.push(flat_card.into_any_element());
            }
        }

        div()
            .flex()
            .flex_col()
            .flex_none()
            .gap(px(8.))
            .w_full()
            .min_w(px(0.))
            .children(children)
            .into_any_element()
    }
}

fn icon_text(kind: UiIcon, label: String, color: gpui::Hsla) -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .min_w(px(0.))
        .child(icons::render_ui_icon(kind, 18., 14., color))
        .child(
            div()
                .min_w(px(0.))
                .truncate()
                .text_size(px(13.))
                .font_family(UI_FONT)
                .text_color(color)
                .child(label),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(name, description)| (name.to_string(), description.to_string()))
            .collect()
    }

    #[test]
    fn directory_groups_by_first_double_underscore_and_keeps_others_flat() {
        let directory = build_directory(
            &catalog(&[
                ("magpie__web_search", "Search the web"),
                ("web_fetch", "Fetch a URL"),
                ("magpie__notion__search", "Search pages"),
                ("__leading", "Not grouped"),
                ("trailing__", "Not grouped either"),
            ]),
            "",
            &[],
            false,
        );
        assert_eq!(directory.groups.len(), 1);
        assert_eq!(directory.groups[0].key, "magpie");
        let titles: Vec<&str> = directory.groups[0]
            .entries
            .iter()
            .map(|entry| entry.title.as_str())
            .collect();
        assert_eq!(titles, vec!["web_search", "notion__search"]);
        assert_eq!(
            directory.groups[0].entries[1].name,
            "magpie__notion__search"
        );
        let flat: Vec<&str> = directory
            .ungrouped
            .iter()
            .map(|entry| entry.title.as_str())
            .collect();
        assert_eq!(flat, vec!["web_fetch", "__leading", "trailing__"]);
        assert_eq!(directory.matched_count, 5);
        assert_eq!(directory.catalog_count, 5);
    }

    #[test]
    fn directory_searches_name_and_description_with_multi_token_queries() {
        let catalog = catalog(&[
            ("magpie__notion__search", "Find Notion pages"),
            ("web_fetch", "Download a URL"),
            ("calc", "Evaluate math expressions"),
        ]);
        let by_name = build_directory(&catalog, "NOTION", &[], false);
        assert_eq!(by_name.matched_count, 1);
        assert_eq!(by_name.groups[0].entries[0].name, "magpie__notion__search");

        let by_description = build_directory(&catalog, "download url", &[], false);
        assert_eq!(by_description.matched_count, 1);
        assert_eq!(by_description.ungrouped[0].name, "web_fetch");

        let none = build_directory(&catalog, "missing term", &[], false);
        assert_eq!(none.matched_count, 0);
        assert!(none.groups.is_empty());
        assert!(none.ungrouped.is_empty());
    }

    #[test]
    fn only_selected_filter_combines_with_search_without_widening_selection() {
        let catalog = catalog(&[
            ("magpie__web_search", "Search the web"),
            ("magpie__web_fetch", "Fetch a URL"),
            ("other_tool", "Unrelated"),
        ]);
        let selected = vec!["magpie__web_search".to_string()];
        let directory = build_directory(&catalog, "", &selected, true);
        assert_eq!(directory.matched_count, 1);
        assert_eq!(directory.groups[0].entries[0].name, "magpie__web_search");
        assert_eq!(directory.selected_count, 1);

        let filtered = build_directory(&catalog, "url", &selected, true);
        assert_eq!(filtered.matched_count, 0);
        assert!(filtered.ungrouped.is_empty());
    }

    #[test]
    fn directory_dedupes_catalog_and_skips_blank_names() {
        let directory = build_directory(
            &catalog(&[
                ("magpie__web_search", "First description"),
                ("magpie__web_search", "Duplicate"),
                ("   ", "Blank"),
            ]),
            "",
            &[],
            false,
        );
        assert_eq!(directory.catalog_count, 1);
        assert_eq!(directory.matched_count, 1);
        assert_eq!(directory.groups[0].entries.len(), 1);
        assert_eq!(
            directory.groups[0].entries[0].description,
            "First description"
        );
    }

    #[test]
    fn directory_reports_missing_selected_including_empty_catalog() {
        let selected = vec![
            "web_search".to_string(),
            "ghost".to_string(),
            "web_search".to_string(),
        ];
        let empty = build_directory(&[], "", &selected, false);
        assert_eq!(empty.selected_count, 2);
        assert_eq!(
            empty.missing_selected,
            vec!["web_search".to_string(), "ghost".to_string()]
        );

        let catalog = catalog(&[("web_search", "Search"), ("new_tool", "Added")]);
        let populated = build_directory(&catalog, "", &selected, false);
        assert_eq!(populated.selected_count, 2);
        assert_eq!(populated.missing_selected, vec!["ghost".to_string()]);
    }

    fn parse_tool_list(input: &str) -> Vec<String> {
        let mut tools = Vec::new();
        for part in input.split([',', '，', ';', '；', '\n', '\r']) {
            for token in part.split_whitespace() {
                let token = token.trim();
                if !token.is_empty() && !tools.iter().any(|existing| existing == token) {
                    tools.push(token.to_string());
                }
            }
        }
        tools
    }

    #[test]
    fn selection_helpers_toggle_single_and_batch_only_visible_names() {
        let conflicts = HashSet::new();
        let mut selected = vec!["a".to_string()];
        assert!(toggle_selected(&mut selected, "b", false));
        assert_eq!(selected, vec!["a".to_string(), "b".to_string()]);
        assert!(toggle_selected(&mut selected, "a", false));
        assert_eq!(selected, vec!["b".to_string()]);

        // Partial group selection adds only the visible names; nothing else
        // (no implicit authorization) is added.
        let visible = vec!["b".to_string(), "c".to_string(), "d".to_string()];
        assert!(select_visible(&mut selected, &visible, true, &conflicts));
        assert_eq!(
            selected,
            vec!["b".to_string(), "c".to_string(), "d".to_string()]
        );
        // Re-selecting an already selected name never duplicates it.
        assert!(!select_visible(&mut selected, &visible, true, &conflicts));
        assert_eq!(selected.len(), 3);

        // Deselect removes exactly the visible names, leaving other tools.
        selected.push("keep".to_string());
        assert!(select_visible(&mut selected, &visible, false, &conflicts));
        assert_eq!(selected, vec!["keep".to_string()]);

        // Empty visible set is a no-op in both directions.
        assert!(!select_visible(&mut selected, &[], false, &conflicts));
        assert!(!select_visible(&mut selected, &[], true, &conflicts));
        assert_eq!(selected, vec!["keep".to_string()]);
    }

    #[test]
    fn tool_names_with_separators_or_whitespace_are_not_selectable() {
        for bad in [
            "",
            "web search",
            "a,b",
            "a，b",
            "a;b",
            "a；b",
            "a\nb",
            "a\rb",
            "a\tb",
            "a\u{3000}b",
            " leading",
            "trailing ",
            "a\u{7}b",
        ] {
            assert!(!is_roundtrip_safe_name(bad), "should reject {bad:?}");
        }
        for good in [
            "web_search",
            "magpie__notion__search",
            "tool.v1",
            "中文工具",
            "a/b",
            "a:b",
        ] {
            assert!(is_roundtrip_safe_name(good), "should accept {good:?}");
        }

        let conflicts = HashSet::new();
        let mut selected = Vec::new();
        for bad in ["web search", "a,b", "a，b", "a;b", "a；b", "a\nb"] {
            assert!(!toggle_selected(&mut selected, bad, false));
            assert!(selected.is_empty());
        }
        let mixed = vec![
            "bad name".to_string(),
            "web_search".to_string(),
            "a;b".to_string(),
            "a，b".to_string(),
            "web_fetch".to_string(),
        ];
        assert!(select_visible(&mut selected, &mixed, true, &conflicts));
        assert_eq!(
            selected,
            vec!["web_search".to_string(), "web_fetch".to_string()]
        );

        let dir = build_directory(&catalog(&[("bad name", "Harmless")]), "", &[], false);
        assert_eq!(dir.ungrouped[0].issue, Some(ToolSelectIssue::UnsafeName));
        let visible: Vec<String> = dir.ungrouped.iter().map(|e| e.name.clone()).collect();
        assert!(!select_visible(
            &mut selected,
            &visible,
            true,
            &dir.case_conflicts
        ));
        assert_eq!(
            selected,
            vec!["web_search".to_string(), "web_fetch".to_string()]
        );

        // Deselecting an unsafe legacy entry stays possible.
        selected.push("legacy name".to_string());
        assert!(toggle_selected(&mut selected, "legacy name", false));
        assert!(!selected.iter().any(|name| name == "legacy name"));
    }

    #[test]
    fn safe_selection_roundtrips_through_backend_parser() {
        let conflicts = HashSet::new();
        let mut selected = Vec::new();
        let visible = vec![
            "magpie__web_search".to_string(),
            "magpie__notion__search".to_string(),
            "tool.v1".to_string(),
            "中文_工具".to_string(),
            "path/tool:action".to_string(),
        ];
        assert!(select_visible(&mut selected, &visible, true, &conflicts));
        let joined = selected.join(", ");
        assert_eq!(parse_tool_list(&joined), selected);
    }

    #[test]
    fn unsafe_legacy_selected_names_stay_listed_for_explicit_removal() {
        let directory = build_directory(
            &catalog(&[("good", "Allowed")]),
            "",
            &[
                "good".to_string(),
                "legacy name".to_string(),
                "x，y".to_string(),
            ],
            false,
        );
        assert_eq!(directory.selected_count, 3);
        assert_eq!(
            directory.missing_selected,
            vec!["legacy name".to_string(), "x，y".to_string()]
        );

        let mut selected = vec![
            "good".to_string(),
            "legacy name".to_string(),
            "x，y".to_string(),
        ];
        // Single-row removal works even for an unsafe name still selected.
        assert!(toggle_selected(&mut selected, "legacy name", false));
        assert_eq!(selected, vec!["good".to_string(), "x，y".to_string()]);
        // The stale-card "remove all" path removes every listed missing name.
        let missing = directory.missing_selected;
        selected.retain(|item| !missing.contains(item));
        assert_eq!(selected, vec!["good".to_string()]);
    }

    #[test]
    fn case_conflicts_block_new_grants_even_when_search_hides_one_alias() {
        let full = catalog(&[
            ("Search", "Upper alias"),
            ("search", "lower alias"),
            ("other", "Unrelated"),
        ]);
        // Searching "lower" only displays `search`; the hidden `Search` still
        // makes the policy key ambiguous, so batch selection must skip it.
        let directory = build_directory(&full, "lower", &[], false);
        assert_eq!(directory.matched_count, 1);
        assert_eq!(directory.ungrouped[0].name, "search");
        assert_eq!(
            directory.ungrouped[0].issue,
            Some(ToolSelectIssue::CaseConflict)
        );
        assert!(directory.case_conflicts.contains("search"));
        let visible: Vec<String> = directory
            .ungrouped
            .iter()
            .map(|entry| entry.name.clone())
            .collect();
        let mut selected = Vec::new();
        assert!(!select_visible(
            &mut selected,
            &visible,
            true,
            &directory.case_conflicts
        ));
        assert!(!toggle_selected(&mut selected, "search", true));
        assert!(selected.is_empty());

        // Even a caller that bypasses the directory issue flag cannot batch
        // add a name whose policy key is in the conflict set.
        let mut selected = Vec::new();
        let names = vec!["search".to_string(), "other".to_string()];
        assert!(select_visible(
            &mut selected,
            &names,
            true,
            &directory.case_conflicts
        ));
        assert_eq!(selected, vec!["other".to_string()]);

        // A selected saved spelling still conflicts with a fresh alias and
        // can always be removed.
        let only_upper = catalog(&[("Search", "Upper only")]);
        let saved = vec!["search".to_string()];
        let directory = build_directory(&only_upper, "", &saved, false);
        assert_eq!(
            directory.ungrouped[0].issue,
            Some(ToolSelectIssue::CaseConflict)
        );
        let mut selected = saved.clone();
        assert!(!toggle_selected(&mut selected, "Search", true));
        assert_eq!(selected, saved);
        assert!(toggle_selected(&mut selected, "search", false));
        assert!(selected.is_empty());

        // Conflict membership is computed across the whole catalog, so two
        // catalog casing variants are both blocked while either selected one
        // can still be unchecked.
        let selected = vec!["Search".to_string()];
        let directory = build_directory(&full, "", &selected, false);
        let upper = directory
            .ungrouped
            .iter()
            .find(|entry| entry.name == "Search")
            .unwrap();
        assert_eq!(upper.issue, Some(ToolSelectIssue::CaseConflict));
        let mut selected = selected;
        assert!(toggle_selected(&mut selected, "Search", true));
        assert!(selected.is_empty());
    }

    #[test]
    fn batch_select_under_search_only_adds_visible_matches() {
        let full = catalog(&[
            ("magpie__web_search", "Search the web"),
            ("magpie__web_fetch", "Fetch a URL"),
            ("other_tool", "Unrelated"),
        ]);
        let directory = build_directory(&full, "web_search", &[], false);
        assert_eq!(directory.groups.len(), 1);
        let visible: Vec<String> = directory
            .groups
            .iter()
            .flat_map(|group| group.entries.iter().map(|entry| entry.name.clone()))
            .chain(directory.ungrouped.iter().map(|entry| entry.name.clone()))
            .collect();
        assert_eq!(visible, vec!["magpie__web_search".to_string()]);
        let mut selected = Vec::new();
        assert!(select_visible(
            &mut selected,
            &visible,
            true,
            &directory.case_conflicts
        ));
        assert_eq!(selected, vec!["magpie__web_search".to_string()]);

        // Deselecting a searched group leaves unrelated selected tools alone.
        selected.push("other_tool".to_string());
        assert!(select_visible(
            &mut selected,
            &visible,
            false,
            &directory.case_conflicts
        ));
        assert_eq!(selected, vec!["other_tool".to_string()]);
    }

    #[test]
    fn long_descriptions_use_bounded_preview_and_keep_full_text() {
        let long = format!("{}尾巴", "word ".repeat(40));
        let entries = [("tool", long.as_str())];
        let directory = build_directory(
            &entries.map(|(name, desc)| (name.to_string(), desc.to_string())),
            "",
            &[],
            false,
        );
        let entry = &directory.ungrouped[0];
        assert_eq!(entry.description, long);
        assert!(entry.description_preview.chars().count() <= DESCRIPTION_PREVIEW_CHARS + 1);
        assert!(entry.description_preview.ends_with('…'));

        let short = build_directory(&catalog(&[("tool", "搜索网页")]), "", &[], false);
        assert_eq!(short.ungrouped[0].description_preview, "搜索网页");
    }
}
