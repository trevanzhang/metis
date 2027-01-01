//! Skills directory home entry, searchable detail list and detail popover.
//!
//! Pure presentation layer mirroring `mcp_settings.rs` / `mcp_tools.rs`:
//! every interaction is emitted as a [`SkillsDirectoryAction`] through
//! [`SkillsActionCallback`] so Wave 2 can wire it into `memory_skills.rs`
//! without changing this layout.

use std::sync::Arc;

use gpui::{AnyElement, App, ClickEvent, SharedString, Window, div, prelude::*, px};

use super::icons::{self, UiIcon};
use super::settings_ui::{self, ButtonTone, NoticeTone};
use super::theme::{
    MONO_FONT, UI_FONT, border, divider, popup_bg, popup_border, shadow_popup, surface_hover,
    surface_raised, text_muted, text_primary, text_secondary, tooltip, tooltip_string,
};
use crate::state::SkillSourceKind;

const DESCRIPTION_PREVIEW_WIDTH: usize = 52;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillViewItem {
    pub name: String,
    pub description: String,
    pub source: SkillSourceKind,
    pub skill_file: String,
    pub skill_dir: String,
    pub enabled: bool,
    pub version: Option<String>,
    pub allowed_tools: Option<String>,
    pub has_references: bool,
    pub has_templates: bool,
    pub has_scripts: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum SkillSourceFilter {
    #[default]
    All,
    MetisHome,
    Public,
}

pub struct SkillsDirectoryView<'a> {
    pub skills: &'a [SkillViewItem],
    pub metis_skills_dir: &'a str,
    pub shared_skills_dir: Option<&'a str>,
    pub filter_query: &'a str,
    pub source_filter: SkillSourceFilter,
    pub only_enabled: bool,
    pub metis_expanded: bool,
    pub public_expanded: bool,
    /// Optimistic toggle target `(skill_name, target_enabled)` while backend
    /// save is in flight.
    pub toggle_pending: Option<&'a (String, bool)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillsDirectoryAction {
    OpenSkillsDetail(SkillSourceFilter),
    BackToHome,
    OpenSkillsMoreMenu,
    SetSourceFilter(SkillSourceFilter),
    ToggleOnlyEnabled,
    ExpandAllGroups,
    CollapseAllGroups,
    ToggleGroup(SkillSourceFilter), // MetisHome or Public
    ToggleSkillEnabled { name: String, enabled: bool },
    InspectSkill(String),
    DismissSkillPopover,
    UseSkill(String),
    OpenPath(String),
}

pub type SkillsActionCallback = Arc<dyn Fn(SkillsDirectoryAction, &mut Window, &mut App) + 'static>;

// ----- Pure model helpers ----------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SkillCounts {
    pub metis_enabled: usize,
    pub metis_total: usize,
    pub public_enabled: usize,
    pub public_total: usize,
}

impl SkillCounts {
    pub fn total_enabled(&self) -> usize {
        self.metis_enabled + self.public_enabled
    }

    pub fn total(&self) -> usize {
        self.metis_total + self.public_total
    }
}

/// Effective enabled state: applies the optimistic `toggle_pending` target
/// when its skill name matches case-insensitively, otherwise `skill.enabled`.
pub fn effective_skill_enabled(
    skill: &SkillViewItem,
    toggle_pending: Option<&(String, bool)>,
) -> bool {
    match toggle_pending {
        Some((name, enabled)) if name.trim().to_lowercase() == skill.name.trim().to_lowercase() => {
            *enabled
        }
        _ => skill.enabled,
    }
}

pub fn count_skills_by_source(
    skills: &[SkillViewItem],
    toggle_pending: Option<&(String, bool)>,
) -> SkillCounts {
    let mut counts = SkillCounts::default();
    for skill in skills {
        let enabled = effective_skill_enabled(skill, toggle_pending);
        match skill.source {
            SkillSourceKind::MetisHome => {
                counts.metis_total += 1;
                if enabled {
                    counts.metis_enabled += 1;
                }
            }
            SkillSourceKind::SharedAgents | SkillSourceKind::Custom => {
                counts.public_total += 1;
                if enabled {
                    counts.public_enabled += 1;
                }
            }
        }
    }
    counts
}

pub struct SkillDirectoryModel<'a> {
    pub metis: Vec<&'a SkillViewItem>,
    pub public: Vec<&'a SkillViewItem>,
    pub matched_count: usize,
    pub total_count: usize,
    pub enabled_count: usize,
}

fn skill_matches_tokens(skill: &SkillViewItem, tokens: &[String]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let name = skill.name.to_lowercase();
    let description = skill.description.to_lowercase();
    tokens
        .iter()
        .all(|token| name.contains(token) || description.contains(token))
}

fn sort_skills_for_scan(items: &mut Vec<&SkillViewItem>, toggle_pending: Option<&(String, bool)>) {
    items.sort_by(|a, b| {
        let a_enabled = effective_skill_enabled(a, toggle_pending);
        let b_enabled = effective_skill_enabled(b, toggle_pending);
        b_enabled
            .cmp(&a_enabled)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
}

pub fn build_skill_directory<'a>(
    skills: &'a [SkillViewItem],
    query: &str,
    source_filter: SkillSourceFilter,
    only_enabled: bool,
    toggle_pending: Option<&(String, bool)>,
) -> SkillDirectoryModel<'a> {
    let tokens: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    let counts = count_skills_by_source(skills, toggle_pending);
    let mut metis = Vec::new();
    let mut public = Vec::new();

    for skill in skills {
        let is_metis = skill.source == SkillSourceKind::MetisHome;
        let in_source = match source_filter {
            SkillSourceFilter::All => true,
            SkillSourceFilter::MetisHome => is_metis,
            SkillSourceFilter::Public => !is_metis,
        };
        if !in_source {
            continue;
        }
        if only_enabled && !effective_skill_enabled(skill, toggle_pending) {
            continue;
        }
        if !skill_matches_tokens(skill, &tokens) {
            continue;
        }
        if is_metis {
            metis.push(skill);
        } else {
            public.push(skill);
        }
    }

    sort_skills_for_scan(&mut metis, toggle_pending);
    sort_skills_for_scan(&mut public, toggle_pending);
    let matched_count = metis.len() + public.len();

    SkillDirectoryModel {
        metis,
        public,
        matched_count,
        total_count: skills.len(),
        enabled_count: counts.total_enabled(),
    }
}

pub fn skill_description_preview(description: &str) -> String {
    let normalized = description.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut width = 0;
    let mut preview = String::new();
    for ch in normalized.chars() {
        let char_width = if ch.is_ascii() { 1 } else { 2 };
        if width + char_width > DESCRIPTION_PREVIEW_WIDTH {
            preview.push('…');
            return preview;
        }
        width += char_width;
        preview.push(ch);
    }
    preview
}

fn full_description_or_fallback(description: &str) -> String {
    let normalized = description.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        "暂无描述".to_string()
    } else {
        normalized
    }
}

// ----- Small shared visual pieces ---------------------------------------------

fn source_badge(source: SkillSourceKind) -> AnyElement {
    div()
        .flex_none()
        .px(px(6.0))
        .py(px(1.0))
        .rounded_full()
        .bg(surface_raised())
        .border_1()
        .border_color(border())
        .text_size(px(10.0))
        .font_family(UI_FONT)
        .text_color(text_secondary())
        .child(source.badge_label())
        .into_any_element()
}

fn meta_badge(label: impl Into<SharedString>) -> AnyElement {
    div()
        .flex_none()
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(5.0))
        .bg(surface_raised())
        .border_1()
        .border_color(border())
        .text_size(px(11.0))
        .font_family(MONO_FONT)
        .text_color(text_secondary())
        .child(label.into())
        .into_any_element()
}

fn action_button(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    enabled: bool,
    tone: ButtonTone,
    on_action: &SkillsActionCallback,
    action: SkillsDirectoryAction,
) -> AnyElement {
    let on_action = Arc::clone(on_action);
    let mut button = settings_ui::action_button_shell(id, label, enabled, tone);
    if enabled {
        button = button.on_click(
            move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
                on_action(action.clone(), window, cx);
            },
        );
    }
    button.into_any_element()
}

fn link_button(
    id: impl Into<SharedString>,
    on_action: &SkillsActionCallback,
    action: SkillsDirectoryAction,
) -> gpui::Stateful<gpui::Div> {
    let on_action = Arc::clone(on_action);
    settings_ui::link_shell(id).on_click(
        move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
            on_action(action.clone(), window, cx);
        },
    )
}

fn icon(kind: UiIcon) -> AnyElement {
    icons::render_ui_icon(kind, 20., 14., text_secondary())
}

fn divider_line() -> gpui::Div {
    div().w_full().h(px(1.)).bg(divider())
}

// ----- Home section ----------------------------------------------------------

pub fn render_skills_home_section(
    skills: &[SkillViewItem],
    shared_skills_dir: Option<&str>,
    toggle_pending: Option<&(String, bool)>,
    on_action: &SkillsActionCallback,
) -> AnyElement {
    let counts = count_skills_by_source(skills, toggle_pending);
    let metis_sub = format!(
        "~/.metis/skills · 已启用 {}/{} · 出现在 / 菜单",
        counts.metis_enabled, counts.metis_total
    );
    let public_sub = match shared_skills_dir {
        Some(dir) if !dir.trim().is_empty() => format!(
            "~/.agents/skills · 已启用 {}/{} · 按需触发 /skills",
            counts.public_enabled, counts.public_total
        ),
        _ => "未配置公共技能目录（~/.agents/skills）".to_string(),
    };

    let metis_row = link_button(
        "skills-open-metis-home",
        on_action,
        SkillsDirectoryAction::OpenSkillsDetail(SkillSourceFilter::MetisHome),
    )
    .w_full()
    .rounded(px(0.))
    .px(px(12.))
    .py(px(11.))
    .gap(px(8.))
    .child(settings_ui::lines("Metis 专属技能".to_string(), metis_sub))
    .child(icons::render_ui_icon(
        UiIcon::ChevronRight,
        18.,
        14.,
        text_secondary(),
    ));

    let public_row = link_button(
        "skills-open-public",
        on_action,
        SkillsDirectoryAction::OpenSkillsDetail(SkillSourceFilter::Public),
    )
    .w_full()
    .rounded(px(0.))
    .px(px(12.))
    .py(px(11.))
    .gap(px(8.))
    .child(settings_ui::lines("公共技能库".to_string(), public_sub))
    .child(icons::render_ui_icon(
        UiIcon::ChevronRight,
        18.,
        14.,
        text_secondary(),
    ));

    div()
        .flex()
        .flex_col()
        .gap(px(8.))
        .w_full()
        .child(settings_ui::row().child(settings_ui::heading(format!(
            "技能  {}/{}",
            counts.total_enabled(),
            counts.total()
        ))))
        .child(
            settings_ui::card()
                .child(metis_row)
                .child(divider_line())
                .child(public_row),
        )
        .into_any_element()
}

// ----- Detail directory ------------------------------------------------------

fn render_skill_row(
    skill: &SkillViewItem,
    group_slug: &str,
    index: usize,
    has_divider: bool,
    view: &SkillsDirectoryView<'_>,
    on_action: &SkillsActionCallback,
) -> AnyElement {
    let toggle_pending = view.toggle_pending;
    let toggle_busy = toggle_pending.is_some();
    let show_source_badge =
        view.source_filter == SkillSourceFilter::All || skill.source == SkillSourceKind::Custom;
    let effective_enabled = effective_skill_enabled(skill, toggle_pending);
    let preview = skill_description_preview(&skill.description);
    let preview = if preview.is_empty() {
        "暂无描述".to_string()
    } else {
        preview
    };
    let description_full = if skill.description.trim().is_empty() {
        "暂无描述".to_string()
    } else {
        skill.description.clone()
    };
    let tooltip_text = format!(
        "/{} ({})\n{}\n{}",
        skill.name,
        skill.source.badge_label(),
        description_full,
        skill.skill_file
    );
    let title_color = if effective_enabled {
        text_primary()
    } else {
        text_muted()
    };
    let desc_color = if effective_enabled {
        text_secondary()
    } else {
        text_muted()
    };

    let toggle_name = skill.name.clone();
    let toggle_next = !effective_enabled;
    let on_switch = Arc::clone(on_action);
    let switch = div()
        .id(SharedString::from(format!(
            "skill-switch-{group_slug}-{index}"
        )))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .p(px(4.))
        .rounded(px(6.))
        .when(!toggle_busy, |el| {
            el.cursor_pointer().hover(|s| s.bg(surface_hover()))
        })
        .on_click(
            move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
                cx.stop_propagation();
                if !toggle_busy {
                    on_switch(
                        SkillsDirectoryAction::ToggleSkillEnabled {
                            name: toggle_name.clone(),
                            enabled: toggle_next,
                        },
                        window,
                        cx,
                    );
                }
            },
        )
        .child(settings_ui::toggle_switch(effective_enabled));

    let mut title_line = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .min_w(px(0.))
        .w_full()
        .child(
            div()
                .min_w(px(0.))
                .truncate()
                .text_size(px(13.))
                .font_family(MONO_FONT)
                .text_color(title_color)
                .child(format!("/{}", skill.name)),
        );
    if show_source_badge {
        title_line = title_line.child(source_badge(skill.source));
    }

    let inspect_name = skill.name.clone();
    let on_inspect = Arc::clone(on_action);
    div()
        .id(SharedString::from(format!(
            "skill-row-{group_slug}-{index}"
        )))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.))
        .w_full()
        .min_w(px(0.))
        .px(px(12.))
        .py(px(8.))
        .when(has_divider, |row| row.border_t_1().border_color(divider()))
        .cursor_pointer()
        .hover(|s| s.bg(surface_hover()))
        .tooltip(tooltip_string(tooltip_text))
        .on_click(
            move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
                on_inspect(
                    SkillsDirectoryAction::InspectSkill(inspect_name.clone()),
                    window,
                    cx,
                );
            },
        )
        .child(
            div()
                .flex()
                .flex_col()
                .gap(px(2.))
                .flex_1()
                .min_w(px(0.))
                .child(title_line)
                .child(
                    div()
                        .truncate()
                        .text_size(px(12.))
                        .font_family(UI_FONT)
                        .text_color(desc_color)
                        .child(preview),
                ),
        )
        .child(switch)
        .into_any_element()
}

struct GroupCardSpec<'a> {
    title: &'a str,
    filter_kind: SkillSourceFilter,
    group_slug: &'a str,
    items: &'a [&'a SkillViewItem],
    dir_path: Option<&'a str>,
    expanded: bool,
}

fn render_group_card(
    spec: GroupCardSpec<'_>,
    view: &SkillsDirectoryView<'_>,
    on_action: &SkillsActionCallback,
) -> AnyElement {
    let GroupCardSpec {
        title,
        filter_kind,
        group_slug,
        items,
        dir_path,
        expanded,
    } = spec;
    let group_total = items.len();
    let group_enabled = items
        .iter()
        .filter(|skill| effective_skill_enabled(skill, view.toggle_pending))
        .count();

    let header_left = div()
        .id(SharedString::from(format!(
            "skill-group-header-{group_slug}"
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
        .cursor_pointer()
        .hover(|s| s.bg(surface_hover()))
        .on_click({
            let on_action = Arc::clone(on_action);
            move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
                on_action(SkillsDirectoryAction::ToggleGroup(filter_kind), window, cx);
            }
        })
        .child(icons::render_ui_icon(
            if expanded {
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
                .child(title.to_string()),
        )
        .child(settings_ui::caption(format!("已启用 {group_enabled}/{group_total}")).flex_none());

    let clean_dir = dir_path.map(str::trim).filter(|p| !p.is_empty());
    let mut folder_link = settings_ui::link_shell(SharedString::from(format!(
        "skill-group-folder-{group_slug}"
    )))
    .tooltip(tooltip("打开目录"))
    .child(icons::render_ui_icon(
        UiIcon::Folder,
        18.,
        14.,
        if clean_dir.is_some() {
            text_secondary()
        } else {
            text_muted()
        },
    ));
    if let Some(path) = clean_dir {
        let path = path.to_string();
        let on_open = Arc::clone(on_action);
        folder_link = folder_link.on_click(
            move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
                cx.stop_propagation();
                on_open(SkillsDirectoryAction::OpenPath(path.clone()), window, cx);
            },
        );
    } else {
        folder_link =
            folder_link.on_click(|_event: &ClickEvent, _window: &mut Window, cx: &mut App| {
                cx.stop_propagation();
            });
    }

    let mut card = settings_ui::card().child(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(8.))
            .w_full()
            .px(px(8.))
            .py(px(5.))
            .child(header_left)
            .child(folder_link),
    );
    if expanded {
        card = card.child(divider_line());
        if items.is_empty() {
            let hint = match filter_kind {
                SkillSourceFilter::MetisHome => {
                    "该分组暂无 Metis 专属技能。将包含 SKILL.md 的目录放入 ~/.metis/skills 后点击刷新。"
                }
                _ => "该分组暂无公共技能。将包含 SKILL.md 的目录放入 ~/.agents/skills 后点击刷新。",
            };
            card = card.child(
                settings_ui::caption(hint)
                    .px(px(12.))
                    .py(px(14.))
                    .text_color(text_muted()),
            );
        } else {
            for (index, skill) in items.iter().enumerate() {
                card = card.child(render_skill_row(
                    skill,
                    group_slug,
                    index,
                    index > 0,
                    view,
                    on_action,
                ));
            }
        }
    }
    card.into_any_element()
}

fn render_centered_empty_card(
    icon_kind: Option<UiIcon>,
    title: Option<&str>,
    message: &str,
) -> AnyElement {
    let mut content = div()
        .flex()
        .flex_col()
        .items_center()
        .gap(px(6.))
        .w_full()
        .px(px(14.))
        .py(px(18.));
    if let Some(kind) = icon_kind {
        content = content.child(icons::render_ui_icon(kind, 22., 16., text_muted()));
    }
    if let Some(title) = title {
        content = content.child(
            div()
                .text_size(px(13.))
                .font_family(UI_FONT)
                .text_color(text_primary())
                .child(title.to_string()),
        );
    }
    content = content.child(settings_ui::caption(message.to_string()).text_color(text_secondary()));
    settings_ui::card().child(content).into_any_element()
}

pub fn render_skills_detail(
    view: &SkillsDirectoryView<'_>,
    search_input: AnyElement,
    on_action: &SkillsActionCallback,
) -> AnyElement {
    let dir = build_skill_directory(
        view.skills,
        view.filter_query,
        view.source_filter,
        view.only_enabled,
        view.toggle_pending,
    );
    let trim_query = view.filter_query.trim();
    let filtering = !trim_query.is_empty() || view.only_enabled;

    let back = link_button(
        "skills-detail-back",
        on_action,
        SkillsDirectoryAction::BackToHome,
    )
    .child(icon(UiIcon::Back))
    .child("记忆与技能");

    let more = link_button(
        "skills-detail-more",
        on_action,
        SkillsDirectoryAction::OpenSkillsMoreMenu,
    )
    .tooltip(tooltip("技能目录更多操作"))
    .child(icon(UiIcon::More));

    let show_metis_group = matches!(
        view.source_filter,
        SkillSourceFilter::All | SkillSourceFilter::MetisHome
    );
    let show_public_group = matches!(
        view.source_filter,
        SkillSourceFilter::All | SkillSourceFilter::Public
    );
    let has_groups = show_metis_group || show_public_group;

    let source_button = |id: &'static str, label: &'static str, filter: SkillSourceFilter| {
        action_button(
            id.to_string(),
            label,
            true,
            if view.source_filter == filter {
                ButtonTone::Selected
            } else {
                ButtonTone::Secondary
            },
            on_action,
            SkillsDirectoryAction::SetSourceFilter(filter),
        )
    };

    let source_controls = settings_ui::row()
        .flex_wrap()
        .gap(px(6.))
        .child(source_button(
            "skills-filter-all",
            "全部",
            SkillSourceFilter::All,
        ))
        .child(source_button(
            "skills-filter-metis",
            "Metis 专属",
            SkillSourceFilter::MetisHome,
        ))
        .child(source_button(
            "skills-filter-public",
            "公共技能",
            SkillSourceFilter::Public,
        ));

    let view_controls = settings_ui::row()
        .gap(px(6.))
        .child(action_button(
            "skills-only-enabled",
            "仅看已启用",
            true,
            if view.only_enabled {
                ButtonTone::Selected
            } else {
                ButtonTone::Secondary
            },
            on_action,
            SkillsDirectoryAction::ToggleOnlyEnabled,
        ))
        .child(div().flex_1())
        .child(action_button(
            "skills-expand-all",
            "展开全部",
            has_groups,
            ButtonTone::Secondary,
            on_action,
            SkillsDirectoryAction::ExpandAllGroups,
        ))
        .child(action_button(
            "skills-collapse-all",
            "折叠全部",
            has_groups,
            ButtonTone::Secondary,
            on_action,
            SkillsDirectoryAction::CollapseAllGroups,
        ));

    let search_card = settings_ui::card()
        .p(px(12.))
        .gap(px(8.))
        .child(
            settings_ui::row()
                .child(settings_ui::caption("搜索技能（名称或描述）").flex_1())
                .child(
                    settings_ui::caption(format!(
                        "匹配 {} / {}",
                        dir.matched_count, dir.total_count
                    ))
                    .flex_none(),
                ),
        )
        .child(search_input)
        .child(source_controls)
        .child(view_controls)
        .child(
            settings_ui::notice_line(
                "新发现的技能默认启用；停用后不再注入对话上下文与 / 菜单。",
                NoticeTone::Info,
            )
            .flex_none(),
        );

    let mut body: Vec<AnyElement> = Vec::new();
    if view.skills.is_empty() {
        body.push(render_centered_empty_card(
            Some(UiIcon::Document),
            Some("尚未发现可用技能"),
            "将包含 SKILL.md 的目录放入 ~/.metis/skills 或 ~/.agents/skills 后点击刷新。",
        ));
    } else if dir.matched_count == 0 {
        let message = if view.only_enabled {
            if trim_query.is_empty() {
                "当前没有已启用的技能；关闭「仅看已启用」可查看全部技能。"
            } else {
                "没有匹配搜索条件的已启用技能。"
            }
        } else if trim_query.is_empty() {
            "当前筛选范围内没有技能。"
        } else {
            "没有匹配的技能，请尝试其他关键词。"
        };
        body.push(render_centered_empty_card(None, None, message));
    } else {
        let hide_empty_when_filtering_all =
            filtering && view.source_filter == SkillSourceFilter::All;
        if show_metis_group && !(hide_empty_when_filtering_all && dir.metis.is_empty()) {
            body.push(render_group_card(
                GroupCardSpec {
                    title: "Metis 专属技能",
                    filter_kind: SkillSourceFilter::MetisHome,
                    group_slug: "metis",
                    items: &dir.metis,
                    dir_path: Some(view.metis_skills_dir),
                    expanded: filtering || view.metis_expanded,
                },
                view,
                on_action,
            ));
        }
        if show_public_group && !(hide_empty_when_filtering_all && dir.public.is_empty()) {
            body.push(render_group_card(
                GroupCardSpec {
                    title: "公共技能库",
                    filter_kind: SkillSourceFilter::Public,
                    group_slug: "public",
                    items: &dir.public,
                    dir_path: view.shared_skills_dir,
                    expanded: filtering || view.public_expanded,
                },
                view,
                on_action,
            ));
        }
    }

    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .child(settings_ui::row().child(back))
        .child(
            settings_ui::row()
                .child(settings_ui::heading("技能目录"))
                .child(
                    settings_ui::caption(format!(
                        "已启用 {} / {}",
                        dir.enabled_count, dir.total_count
                    ))
                    .flex_none(),
                )
                .child(more),
        )
        .child(search_card)
        .children(body)
        .into_any_element()
}

// ----- Detail popover --------------------------------------------------------

pub fn render_skill_detail_popover(
    skill: &SkillViewItem,
    effective_enabled: bool,
    toggle_pending: bool,
    max_width: f32,
    max_height: f32,
    on_action: &SkillsActionCallback,
) -> AnyElement {
    let close = link_button(
        "skill-popover-close",
        on_action,
        SkillsDirectoryAction::DismissSkillPopover,
    )
    .child(icon(UiIcon::Close));

    let toggle_name = skill.name.clone();
    let toggle_next = !effective_enabled;
    let on_toggle = Arc::clone(on_action);
    let switch = div()
        .id("skill-popover-switch")
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .p(px(4.))
        .rounded(px(6.))
        .when(!toggle_pending, |el| {
            el.cursor_pointer().hover(|s| s.bg(surface_hover()))
        })
        .on_click(
            move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
                cx.stop_propagation();
                if !toggle_pending {
                    on_toggle(
                        SkillsDirectoryAction::ToggleSkillEnabled {
                            name: toggle_name.clone(),
                            enabled: toggle_next,
                        },
                        window,
                        cx,
                    );
                }
            },
        )
        .child(settings_ui::toggle_switch(effective_enabled));

    let status_sub = if effective_enabled {
        "启用后自动注入上下文并可在 / 菜单触发"
    } else {
        "已停用：不注入上下文，不出现在 / 菜单"
    };
    let status_card = settings_ui::card().child(
        settings_ui::row()
            .px(px(12.))
            .py(px(10.))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap(px(3.))
                    .child(
                        div()
                            .text_size(px(13.))
                            .font_family(UI_FONT)
                            .text_color(text_primary())
                            .child("启用状态"),
                    )
                    .child(settings_ui::caption(status_sub)),
            )
            .child(switch),
    );

    let allowed_tools = skill
        .allowed_tools
        .as_deref()
        .map(str::trim)
        .filter(|tools| !tools.is_empty());
    let has_version = skill
        .version
        .as_deref()
        .is_some_and(|v| !v.trim().is_empty());
    let has_meta = has_version
        || skill.has_references
        || skill.has_templates
        || skill.has_scripts
        || allowed_tools.is_some();

    let mut popover = div()
        .id("skill-detail-popover")
        .w(px(max_width))
        .max_h(px(max_height))
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap(px(12.))
        .p(px(16.))
        .rounded(px(12.))
        .border_1()
        .border_color(popup_border())
        .bg(popup_bg())
        .shadow(shadow_popup())
        .occlude()
        .child(
            settings_ui::row()
                .child(
                    settings_ui::heading(format!("/{}", skill.name))
                        .font_family(MONO_FONT)
                        .truncate(),
                )
                .child(source_badge(skill.source))
                .child(close),
        )
        .child(status_card)
        .child(
            div()
                .flex_none()
                .w_full()
                .text_size(px(13.))
                .font_family(UI_FONT)
                .text_color(text_primary())
                .child(full_description_or_fallback(&skill.description)),
        );

    if has_meta {
        let mut badges = settings_ui::row().flex_wrap().gap(px(6.));
        if let Some(version) = skill
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            badges = badges.child(meta_badge(format!("v{version}")));
        }
        if skill.has_references {
            badges = badges.child(meta_badge("references"));
        }
        if skill.has_templates {
            badges = badges.child(meta_badge("templates"));
        }
        if skill.has_scripts {
            badges = badges.child(meta_badge("scripts"));
        }
        let mut meta_block = div()
            .flex_none()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(badges);
        if let Some(tools) = allowed_tools {
            meta_block = meta_block.child(settings_ui::caption(format!("allowed-tools: {tools}")));
        }
        popover = popover.child(meta_block);
    }

    popover = popover
        .child(
            div()
                .flex_none()
                .w_full()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .gap(px(4.))
                .child(settings_ui::caption("SKILL.md 路径"))
                .child(
                    div()
                        .id("skill-popover-file-path")
                        .w_full()
                        .min_w(px(0.))
                        .text_size(px(12.))
                        .font_family(MONO_FONT)
                        .text_color(text_secondary())
                        .child(skill.skill_file.clone())
                        .tooltip(tooltip_string(skill.skill_file.clone())),
                ),
        )
        .when(!effective_enabled, |el| {
            el.child(settings_ui::notice_line(
                "停用状态的技能无法直接调用，请先开启上方开关。",
                NoticeTone::Warning,
            ))
        })
        .child(
            settings_ui::row()
                .flex_wrap()
                .justify_end()
                .gap(px(8.))
                .child(action_button(
                    "skill-popover-open-dir",
                    "打开目录",
                    true,
                    ButtonTone::Secondary,
                    on_action,
                    SkillsDirectoryAction::OpenPath(skill.skill_dir.clone()),
                ))
                .child(action_button(
                    "skill-popover-open-file",
                    "打开 SKILL.md",
                    true,
                    ButtonTone::Secondary,
                    on_action,
                    SkillsDirectoryAction::OpenPath(skill.skill_file.clone()),
                ))
                .child(action_button(
                    "skill-popover-use",
                    "在对话中使用",
                    effective_enabled,
                    ButtonTone::Primary,
                    on_action,
                    SkillsDirectoryAction::UseSkill(skill.name.clone()),
                )),
        );

    popover.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(
        name: &str,
        description: &str,
        source: SkillSourceKind,
        enabled: bool,
    ) -> SkillViewItem {
        SkillViewItem {
            name: name.to_string(),
            description: description.to_string(),
            source,
            skill_file: format!("/skills/{name}/SKILL.md"),
            skill_dir: format!("/skills/{name}"),
            enabled,
            version: None,
            allowed_tools: None,
            has_references: false,
            has_templates: false,
            has_scripts: false,
        }
    }

    #[test]
    fn counts_split_metis_and_public_and_apply_optimistic_toggle() {
        let skills = vec![
            skill("a", "", SkillSourceKind::MetisHome, true),
            skill("b", "", SkillSourceKind::MetisHome, false),
            skill("c", "", SkillSourceKind::SharedAgents, true),
            skill("d", "", SkillSourceKind::Custom, false),
        ];
        let counts = count_skills_by_source(&skills, None);
        assert_eq!(
            counts,
            SkillCounts {
                metis_enabled: 1,
                metis_total: 2,
                public_enabled: 1,
                public_total: 2,
            }
        );
        assert_eq!(counts.total_enabled(), 2);
        assert_eq!(counts.total(), 4);

        // Case-insensitive pending match overrides `skill.enabled` and
        // never touches other skills.
        let pending = ("  a ".to_string(), false);
        let next = count_skills_by_source(&skills, Some(&pending));
        assert_eq!(next.metis_enabled, 0);
        assert_eq!(next.total_enabled(), 1);
        assert!(!effective_skill_enabled(&skills[0], Some(&pending)));
        assert!(effective_skill_enabled(&skills[2], Some(&pending)));
        let unicode_pending = ("ÉDIT".to_string(), false);
        let unicode_skill = skill("édit", "", SkillSourceKind::Custom, true);
        assert!(!effective_skill_enabled(
            &unicode_skill,
            Some(&unicode_pending)
        ));
    }

    #[test]
    fn directory_filters_source_enabled_and_multi_token_query() {
        let skills = vec![
            skill(
                "pdf-tools",
                "Extract PDF tables",
                SkillSourceKind::MetisHome,
                true,
            ),
            skill(
                "pdf-merge",
                "Merge PDF pages",
                SkillSourceKind::MetisHome,
                false,
            ),
            skill(
                "docx",
                "Edit Word documents",
                SkillSourceKind::SharedAgents,
                true,
            ),
            skill(
                "web-pdf",
                "Download PDF from web",
                SkillSourceKind::Custom,
                true,
            ),
        ];
        let all = build_skill_directory(&skills, "", SkillSourceFilter::All, false, None);
        assert_eq!(all.total_count, 4);
        assert_eq!(all.enabled_count, 3);
        assert_eq!(all.matched_count, 4);
        assert_eq!(all.metis.len(), 2);
        assert_eq!(all.public.len(), 2);

        // Multi-token case-insensitive query over name and description.
        let matched = build_skill_directory(
            &skills,
            "PDF  download",
            SkillSourceFilter::All,
            false,
            None,
        );
        assert_eq!(matched.matched_count, 1);
        assert_eq!(matched.public[0].name, "web-pdf");

        let metis_only =
            build_skill_directory(&skills, "", SkillSourceFilter::MetisHome, false, None);
        assert_eq!(metis_only.metis.len(), 2);
        assert!(metis_only.public.is_empty());
        assert_eq!(metis_only.total_count, 4);

        let public_only =
            build_skill_directory(&skills, "", SkillSourceFilter::Public, false, None);
        assert!(public_only.metis.is_empty());
        assert_eq!(public_only.public.len(), 2);

        let only_on = build_skill_directory(&skills, "", SkillSourceFilter::All, true, None);
        assert_eq!(only_on.matched_count, 3);
        assert!(only_on.metis.iter().all(|s| s.enabled));

        // Optimistic disable removes a skill from `only_enabled` immediately.
        let pending = ("docx".to_string(), false);
        let optimistic =
            build_skill_directory(&skills, "", SkillSourceFilter::All, true, Some(&pending));
        assert_eq!(optimistic.matched_count, 2);
        assert!(optimistic.public.iter().all(|s| s.name != "docx"));
    }

    #[test]
    fn directory_sorts_enabled_first_then_lowercase_name() {
        let skills = vec![
            skill("zeta", "", SkillSourceKind::MetisHome, true),
            skill("Alpha", "", SkillSourceKind::MetisHome, true),
            skill("beta", "", SkillSourceKind::MetisHome, false),
            skill("Gamma", "", SkillSourceKind::MetisHome, false),
        ];
        let dir = build_skill_directory(&skills, "", SkillSourceFilter::All, false, None);
        let names: Vec<&str> = dir.metis.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "zeta", "beta", "Gamma"]);

        // Pending toggle reorders optimistically as well.
        let pending = ("beta".to_string(), true);
        let dir = build_skill_directory(&skills, "", SkillSourceFilter::All, false, Some(&pending));
        let names: Vec<&str> = dir.metis.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "beta", "zeta", "Gamma"]);
    }

    #[test]
    fn description_preview_collapses_whitespace_and_truncates_by_display_width() {
        assert_eq!(skill_description_preview("  多行\n\t描述  "), "多行 描述");
        assert_eq!(skill_description_preview(""), "");
        let long = "字".repeat(40);
        let preview = skill_description_preview(&long);
        assert_eq!(preview.chars().count(), DESCRIPTION_PREVIEW_WIDTH / 2 + 1);
        assert!(preview.ends_with('…'));
        assert_eq!(
            skill_description_preview(&"a".repeat(DESCRIPTION_PREVIEW_WIDTH)),
            "a".repeat(DESCRIPTION_PREVIEW_WIDTH)
        );
        assert_eq!(
            skill_description_preview(&"a".repeat(DESCRIPTION_PREVIEW_WIDTH + 1)),
            format!("{}…", "a".repeat(DESCRIPTION_PREVIEW_WIDTH))
        );
        // Mixed ASCII + CJK never exceeds the width budget before `…`.
        let mixed = skill_description_preview("ab整理每日工作要点与待办清单输出结构化简报");
        let mixed_width: usize = mixed
            .chars()
            .filter(|ch| *ch != '…')
            .map(|ch| if ch.is_ascii() { 1 } else { 2 })
            .sum();
        assert!(mixed_width <= DESCRIPTION_PREVIEW_WIDTH);
        assert_eq!(
            skill_description_preview("整理每日工作要点与待办清单，输出结构化简报"),
            "整理每日工作要点与待办清单，输出结构化简报"
        );
    }
}
