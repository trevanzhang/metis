//! "记忆与技能" Settings panel component.
//!
//! Self-contained GPUI presentation layer driven by
//! [`MemorySkillsSnapshot`]. Every user interaction is routed through an
//! [`ActionCallback`] so the view can wire backend calls in Wave 2 without
//! touching this file's layout.

use std::sync::Arc;

use gpui::{AnyElement, App, ClickEvent, SharedString, Window, div, prelude::*, px};

use super::settings_ui::{self, ButtonTone, NoticeTone};
use super::theme::{
    MONO_FONT, UI_FONT, accent, border, divider, surface_raised, text_muted, text_primary,
    text_secondary, tooltip_string,
};
use crate::state::{
    MemoryHistoryItem, MemorySkillsSnapshot, SkillMenuItem, SkillSourceKind, truncate_single_line,
};

/// User intent emitted by the Memory & Skills panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemorySkillsAction {
    Refresh,
    AddFact,
    ForgetFact(String),
    UndoLast,
    OpenPath(String),
    UseSkill(String),
}

/// Callback invoked with the panel action, window and app context.
pub type ActionCallback = Arc<dyn Fn(MemorySkillsAction, &mut Window, &mut App) + 'static>;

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

/// Per-source skill counts derived from the discovered skill list.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SkillSourceCounts {
    pub metis_home: usize,
    pub shared_agents: usize,
    pub custom: usize,
}

/// Count discovered skills by their source directory.
pub fn skill_source_counts(skills: &[SkillMenuItem]) -> SkillSourceCounts {
    let mut counts = SkillSourceCounts::default();
    for skill in skills {
        match skill.source {
            SkillSourceKind::MetisHome => counts.metis_home += 1,
            SkillSourceKind::SharedAgents => counts.shared_agents += 1,
            SkillSourceKind::Custom => counts.custom += 1,
        }
    }
    counts
}

/// Render the full Memory & Skills panel: memory section followed by the
/// Metis-home and public skill subsections.
pub fn render_memory_skills_panel(
    snapshot: &MemorySkillsSnapshot,
    add_fact_input: AnyElement,
    info_message: Option<&str>,
    error_message: Option<&str>,
    on_action: ActionCallback,
) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .child(render_memory_section(
            snapshot,
            add_fact_input,
            info_message,
            error_message,
            &on_action,
        ))
        .child(div().flex_none().h(px(1.0)).w_full().bg(divider()))
        .child(render_skills_section(snapshot, &on_action))
        .into_any_element()
}

fn panel_button(
    id: String,
    label: impl Into<SharedString>,
    tone: ButtonTone,
    on_action: &ActionCallback,
    action: MemorySkillsAction,
) -> AnyElement {
    let label: SharedString = label.into();
    let on_action = Arc::clone(on_action);
    settings_ui::action_button_shell(SharedString::from(id), label, true, tone)
        .on_click(
            move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
                on_action(action.clone(), window, cx);
            },
        )
        .into_any_element()
}

fn panel_link(
    id: String,
    label: impl Into<SharedString>,
    muted: bool,
    on_action: &ActionCallback,
    action: MemorySkillsAction,
) -> AnyElement {
    let on_action = Arc::clone(on_action);
    settings_ui::link_shell(SharedString::from(id))
        .when(muted, |link| link.text_color(text_muted()))
        .child(label.into())
        .on_click(
            move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
                on_action(action.clone(), window, cx);
            },
        )
        .into_any_element()
}

pub(crate) fn source_badge(source: SkillSourceKind) -> AnyElement {
    div()
        .flex_none()
        .px(px(8.0))
        .py(px(2.0))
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

fn render_memory_section(
    snapshot: &MemorySkillsSnapshot,
    add_fact_input: AnyElement,
    info_message: Option<&str>,
    error_message: Option<&str>,
    on_action: &ActionCallback,
) -> AnyElement {
    let mut children: Vec<AnyElement> = Vec::new();

    // Section header: title, count and compact link actions.
    let header = settings_ui::row()
        .child(settings_ui::heading("记忆 · MEMORY.md"))
        .child(settings_ui::caption(format!("{} 条", snapshot.memory_facts.len())).flex_none());
    let mut actions = settings_ui::row()
        .flex_wrap()
        .gap(px(4.0))
        .child(panel_link(
            "memory-refresh".to_string(),
            "刷新",
            false,
            on_action,
            MemorySkillsAction::Refresh,
        ));
    if has_undoable_history(&snapshot.history) {
        actions = actions.child(panel_link(
            "memory-undo".to_string(),
            "撤销",
            false,
            on_action,
            MemorySkillsAction::UndoLast,
        ));
    }
    actions = actions
        .child(panel_link(
            "memory-open-file".to_string(),
            "打开记忆",
            false,
            on_action,
            MemorySkillsAction::OpenPath(snapshot.memory_path.clone()),
        ))
        .child(panel_link(
            "memory-open-soul".to_string(),
            "SOUL.md",
            !snapshot.has_soul,
            on_action,
            MemorySkillsAction::OpenPath(snapshot.soul_path.clone()),
        ));
    children.push(
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .w_full()
            .child(header)
            .child(actions)
            .into_any_element(),
    );

    // Quick add row: caller-provided input (flex_1) + remember button.
    children.push(
        settings_ui::card()
            .p(px(12.0))
            .child(
                settings_ui::row()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(add_fact_input),
                    )
                    .child(panel_button(
                        "memory-add-fact".to_string(),
                        "记住",
                        ButtonTone::Primary,
                        on_action,
                        MemorySkillsAction::AddFact,
                    )),
            )
            .into_any_element(),
    );

    if let Some(error) = error_message.filter(|message| !message.trim().is_empty()) {
        children.push(
            settings_ui::notice_line(error, NoticeTone::Error)
                .flex_none()
                .into_any_element(),
        );
    }
    if let Some(info) = info_message.filter(|message| !message.trim().is_empty()) {
        children.push(
            settings_ui::notice_line(info, NoticeTone::Info)
                .flex_none()
                .into_any_element(),
        );
    }

    // Fact list inside one grouped card.
    if snapshot.memory_facts.is_empty() {
        children.push(
            settings_ui::card()
                .child(
                    settings_ui::caption(
                        "暂无长期记忆。可在上方手动记住一条，或在对话中让 Metis 记住重要信息。",
                    )
                    .p(px(18.0)),
                )
                .into_any_element(),
        );
    } else {
        let total = snapshot.memory_facts.len();
        let mut list = settings_ui::card();
        for (index, fact) in snapshot.memory_facts.iter().enumerate() {
            let mut row = settings_ui::row().items_start().px(px(12.0)).py(px(11.0));
            if index + 1 < total {
                row = row.border_b_1().border_color(divider());
            }
            if let Some(date) = fact
                .date
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty())
            {
                row = row.child(
                    div()
                        .flex_none()
                        .pt(px(1.0))
                        .text_size(px(12.0))
                        .font_family(MONO_FONT)
                        .text_color(text_muted())
                        .child(date.to_string()),
                );
            }
            row = row
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(13.0))
                        .font_family(UI_FONT)
                        .text_color(text_primary())
                        .child(fact.text.clone()),
                )
                .child(panel_button(
                    format!("memory-forget-{index}"),
                    "忘记",
                    ButtonTone::Danger,
                    on_action,
                    MemorySkillsAction::ForgetFact(fact.raw_line.clone()),
                ));
            list = list.child(row);
        }
        children.push(list.into_any_element());
    }

    // Topic chips open the memory directory.
    if !snapshot.topic_files.is_empty() {
        let mut topics = settings_ui::row()
            .flex_wrap()
            .gap(px(4.0))
            .child(settings_ui::caption("专题："));
        for (index, topic) in snapshot.topic_files.iter().enumerate() {
            topics = topics.child(panel_link(
                format!("memory-topic-{index}"),
                truncate_single_line(topic, 28),
                false,
                on_action,
                MemorySkillsAction::OpenPath(snapshot.memory_dir.clone()),
            ));
        }
        children.push(topics.into_any_element());
    }

    // Recent history: up to three latest entries in a grouped card.
    if !snapshot.history.is_empty() {
        children.push(settings_ui::heading("最近变更").into_any_element());
        let shown: Vec<&MemoryHistoryItem> = snapshot.history.iter().take(3).collect();
        let total = shown.len();
        let mut list = settings_ui::card();
        for (index, item) in shown.into_iter().enumerate() {
            let mut row = settings_ui::row().px(px(12.0)).py(px(11.0));
            if index + 1 < total {
                row = row.border_b_1().border_color(divider());
            }
            row = row.child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(settings_ui::caption(format_history_summary(item))),
            );
            if item.undoable {
                row = row.child(
                    settings_ui::caption("可撤销")
                        .flex_none()
                        .text_color(accent()),
                );
            }
            list = list.child(row);
        }
        children.push(list.into_any_element());
    }

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .children(children)
        .into_any_element()
}

/// Split discovered skills into the two Settings subsections:
/// `(~/.metis/skills, public ~/.agents/skills and custom roots)`.
pub fn partition_skills(skills: &[SkillMenuItem]) -> (Vec<&SkillMenuItem>, Vec<&SkillMenuItem>) {
    let mut metis_home = Vec::new();
    let mut public = Vec::new();
    for skill in skills {
        if skill.source == SkillSourceKind::MetisHome {
            metis_home.push(skill);
        } else {
            public.push(skill);
        }
    }
    (metis_home, public)
}

fn render_skill_group(
    title: &'static str,
    subtitle: &'static str,
    skills: &[&SkillMenuItem],
    empty_hint: &'static str,
    id_prefix: &'static str,
    open_button: Option<(String, &'static str, String)>,
    on_action: &ActionCallback,
) -> AnyElement {
    let mut header =
        settings_ui::row().child(settings_ui::heading(format!("{title}  {}", skills.len())));
    if let Some((id, label, path)) = open_button {
        header = header.child(panel_link(
            id,
            label,
            false,
            on_action,
            MemorySkillsAction::OpenPath(path),
        ));
    }
    let header_block = div()
        .flex()
        .flex_col()
        .gap(px(6.0))
        .w_full()
        .child(header)
        .child(settings_ui::caption(subtitle));

    let body = if skills.is_empty() {
        settings_ui::card()
            .child(settings_ui::caption(empty_hint).p(px(18.0)))
            .into_any_element()
    } else {
        let total = skills.len();
        let mut list = settings_ui::card();
        for (index, skill) in skills.iter().enumerate() {
            let description = truncate_single_line(&skill.description, 96);
            let description = if description.is_empty() {
                "暂无描述".to_string()
            } else {
                description
            };
            let mut row = settings_ui::row().px(px(12.0)).py(px(11.0));
            if index + 1 < total {
                row = row.border_b_1().border_color(divider());
            }
            row = row
                .child(
                    div()
                        .min_w(px(0.0))
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap(px(3.0))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .min_w(px(0.0))
                                .child(
                                    div()
                                        .id(SharedString::from(format!(
                                            "skill-name-{id_prefix}-{index}"
                                        )))
                                        .min_w(px(0.0))
                                        .truncate()
                                        .text_size(px(13.0))
                                        .font_family(MONO_FONT)
                                        .text_color(accent())
                                        .child(format!("/{}", skill.name))
                                        .tooltip(tooltip_string(skill.name.clone())),
                                )
                                .child(source_badge(skill.source)),
                        )
                        .child(settings_ui::caption(description).truncate()),
                )
                .child(panel_button(
                    format!("skill-use-{id_prefix}-{index}"),
                    "使用",
                    ButtonTone::Primary,
                    on_action,
                    MemorySkillsAction::UseSkill(skill.name.clone()),
                ));
            list = list.child(row);
        }
        list.into_any_element()
    };

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .child(header_block)
        .child(body)
        .into_any_element()
}

fn render_skills_section(
    snapshot: &MemorySkillsSnapshot,
    on_action: &ActionCallback,
) -> AnyElement {
    let (metis_skills, public_skills) = partition_skills(&snapshot.skills);

    let mut children: Vec<AnyElement> = Vec::new();
    children.push(
        settings_ui::row()
            .child(settings_ui::heading("技能 · Skills"))
            .child(settings_ui::caption(format!("{} 个", snapshot.skills.len())).flex_none())
            .into_any_element(),
    );

    children.push(render_skill_group(
        "Metis 专属技能",
        "~/.metis/skills · 直接出现在 / 斜杠菜单中",
        &metis_skills,
        "尚未发现 Metis 专属技能。将包含 SKILL.md 的目录放入 ~/.metis/skills 后点击刷新。",
        "metis",
        Some((
            "skills-open-metis".to_string(),
            "~/.metis/skills",
            snapshot.metis_skills_dir.clone(),
        )),
        on_action,
    ));

    match snapshot
        .shared_skills_dir
        .as_ref()
        .filter(|path| !path.trim().is_empty())
    {
        Some(shared) => children.push(render_skill_group(
            "公共技能库",
            "~/.agents/skills · 按需调用，不占用 / 菜单，可在 /skills 中浏览与搜索",
            &public_skills,
            "尚未发现公共技能。将包含 SKILL.md 的目录放入 ~/.agents/skills 后点击刷新。",
            "public",
            Some((
                "skills-open-shared".to_string(),
                "~/.agents/skills",
                shared.clone(),
            )),
            on_action,
        )),
        None => children.push(render_skill_group(
            "公共技能库",
            "未配置公共技能目录（~/.agents/skills）",
            &public_skills,
            "未找到公共技能目录。配置 ~/.agents/skills 后点击刷新即可按需使用公共技能。",
            "public",
            None,
            on_action,
        )),
    }

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .children(children)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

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

    fn skill(name: &str, source: SkillSourceKind) -> SkillMenuItem {
        SkillMenuItem {
            name: name.to_string(),
            description: String::new(),
            source,
            skill_file: format!("/skills/{name}/SKILL.md"),
            skill_dir: format!("/skills/{name}"),
            enabled: true,
            version: None,
            allowed_tools: None,
            has_references: false,
            has_templates: false,
            has_scripts: false,
        }
    }

    #[test]
    fn undoable_history_detection() {
        assert!(!has_undoable_history(&[]));
        let locked = vec![history("h1", "10:00", "用户", &["a"], &[], false)];
        assert!(!has_undoable_history(&locked));
        let mixed = vec![
            history("h1", "10:00", "用户", &["a"], &[], false),
            history("h2", "10:05", "Metis", &["b"], &["c"], true),
        ];
        assert!(has_undoable_history(&mixed));
    }

    #[test]
    fn history_summary_formats_time_actor_and_counts() {
        let item = history("h1", "12-31 10:00", "Metis", &["a", "b"], &["c"], true);
        assert_eq!(
            format_history_summary(&item),
            "12-31 10:00 · Metis · +2 / -1"
        );

        let bare = history("h2", "", " ", &[], &[], false);
        assert_eq!(format_history_summary(&bare), "+0 / -0");

        let only_time = history("h3", "昨天 09:30", "", &["x"], &[], false);
        assert_eq!(format_history_summary(&only_time), "昨天 09:30 · +1 / -0");
    }

    #[test]
    fn partition_skills_splits_metis_home_from_public() {
        let skills = vec![
            skill("metis-a", SkillSourceKind::MetisHome),
            skill("shared-b", SkillSourceKind::SharedAgents),
            skill("metis-c", SkillSourceKind::MetisHome),
            skill("custom-d", SkillSourceKind::Custom),
        ];
        let (metis_home, public) = partition_skills(&skills);
        let metis_names: Vec<&str> = metis_home.iter().map(|s| s.name.as_str()).collect();
        let public_names: Vec<&str> = public.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(metis_names, vec!["metis-a", "metis-c"]);
        assert_eq!(public_names, vec!["shared-b", "custom-d"]);
        assert!(partition_skills(&[]).0.is_empty());
        assert!(partition_skills(&[]).1.is_empty());
    }

    #[test]
    fn skill_source_counts_groups_each_source() {
        assert_eq!(skill_source_counts(&[]), SkillSourceCounts::default());

        let skills = vec![
            skill("a", SkillSourceKind::MetisHome),
            skill("b", SkillSourceKind::MetisHome),
            skill("c", SkillSourceKind::SharedAgents),
            skill("d", SkillSourceKind::Custom),
            skill("e", SkillSourceKind::Custom),
            skill("f", SkillSourceKind::Custom),
        ];
        assert_eq!(
            skill_source_counts(&skills),
            SkillSourceCounts {
                metis_home: 2,
                shared_agents: 1,
                custom: 3,
            }
        );
    }
}
