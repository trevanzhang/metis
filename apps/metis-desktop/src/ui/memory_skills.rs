//! "记忆与技能" Settings panel component.
//!
//! Self-contained GPUI presentation layer driven by
//! [`MemorySkillsSnapshot`]. Every user interaction is routed through an
//! [`ActionCallback`] so the view can wire backend calls in Wave 2 without
//! touching this file's layout.

use std::sync::Arc;

use gpui::{AnyElement, App, ClickEvent, SharedString, Window, div, prelude::*, px};

use super::theme::{
    MONO_FONT, UI_FONT, accent, accent_border, accent_soft, danger, divider, surface,
    surface_hover, text_muted, text_primary, text_secondary, warning, warning_bg,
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
#[allow(dead_code)]
pub fn has_undoable_history(history: &[MemoryHistoryItem]) -> bool {
    history.iter().any(|item| item.undoable)
}

/// Compact one-line summary for a history entry: `time · actor · +N / -M`.
#[allow(dead_code)]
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
#[allow(dead_code)]
pub struct SkillSourceCounts {
    pub metis_home: usize,
    pub shared_agents: usize,
    pub custom: usize,
}

/// Count discovered skills by their source directory.
#[allow(dead_code)]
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

/// Render the full Memory & Skills panel: memory section followed by skills.
#[allow(dead_code)]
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
        .gap(px(12.0))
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ButtonTone {
    Normal,
    Accent,
    Danger,
    Muted,
}

fn panel_button(
    id: String,
    label: impl Into<SharedString>,
    tone: ButtonTone,
    on_action: &ActionCallback,
    action: MemorySkillsAction,
) -> AnyElement {
    let (bg, border, text) = match tone {
        ButtonTone::Normal => (surface(), divider(), text_secondary()),
        ButtonTone::Accent => (accent_soft(), accent_border(), accent()),
        ButtonTone::Danger => (surface(), divider(), danger()),
        ButtonTone::Muted => (surface(), divider(), text_muted()),
    };
    let label: SharedString = label.into();
    let on_action = Arc::clone(on_action);
    div()
        .id(SharedString::from(id))
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .px(px(9.0))
        .py(px(4.0))
        .rounded(px(6.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(px(11.0))
        .font_family(UI_FONT)
        .text_color(text)
        .hover(|style| style.bg(surface_hover()))
        .cursor_pointer()
        .on_click(
            move |_event: &ClickEvent, window: &mut Window, cx: &mut App| {
                on_action(action.clone(), window, cx);
            },
        )
        .child(label)
        .into_any_element()
}

fn count_badge(label: String) -> AnyElement {
    div()
        .flex_none()
        .px(px(7.0))
        .py(px(1.0))
        .rounded_full()
        .bg(surface())
        .border_1()
        .border_color(divider())
        .text_size(px(10.0))
        .font_family(UI_FONT)
        .text_color(text_muted())
        .child(label)
        .into_any_element()
}

fn source_badge(source: SkillSourceKind) -> AnyElement {
    let (bg, border, text) = match source {
        SkillSourceKind::MetisHome => (accent_soft(), accent_border(), accent()),
        SkillSourceKind::SharedAgents => (surface(), divider(), text_secondary()),
        SkillSourceKind::Custom => (surface(), divider(), warning()),
    };
    div()
        .flex_none()
        .px(px(6.0))
        .py(px(1.0))
        .rounded(px(5.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(px(10.0))
        .font_family(UI_FONT)
        .text_color(text)
        .child(source.badge_label())
        .into_any_element()
}

fn status_banner(message: &str, is_error: bool) -> AnyElement {
    let (bg, border, text) = if is_error {
        (warning_bg(), danger().opacity(0.4), danger())
    } else {
        (accent_soft(), accent_border(), accent())
    };
    div()
        .w_full()
        .px(px(10.0))
        .py(px(6.0))
        .rounded(px(8.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(px(11.0))
        .font_family(UI_FONT)
        .text_color(text)
        .child(message.to_string())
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

    // Header: title, count badge and compact actions.
    let mut header = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(px(6.0))
        .w_full()
        .child(
            div()
                .flex_none()
                .text_size(px(13.0))
                .font_family(UI_FONT)
                .text_color(text_primary())
                .child("记忆 · MEMORY.md"),
        )
        .child(count_badge(format!("{} 条", snapshot.memory_facts.len())))
        .child(panel_button(
            "memory-refresh".to_string(),
            "刷新",
            ButtonTone::Normal,
            on_action,
            MemorySkillsAction::Refresh,
        ));
    if has_undoable_history(&snapshot.history) {
        header = header.child(panel_button(
            "memory-undo".to_string(),
            "撤销",
            ButtonTone::Accent,
            on_action,
            MemorySkillsAction::UndoLast,
        ));
    }
    header = header
        .child(panel_button(
            "memory-open-file".to_string(),
            "打开记忆",
            ButtonTone::Normal,
            on_action,
            MemorySkillsAction::OpenPath(snapshot.memory_path.clone()),
        ))
        .child(panel_button(
            "memory-open-soul".to_string(),
            "SOUL.md",
            if snapshot.has_soul {
                ButtonTone::Normal
            } else {
                ButtonTone::Muted
            },
            on_action,
            MemorySkillsAction::OpenPath(snapshot.soul_path.clone()),
        ));
    children.push(header.into_any_element());

    // Quick add row: caller-provided input (flex_1) + remember button.
    children.push(
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .w_full()
            .child(div().flex_1().min_w(px(0.0)).child(add_fact_input))
            .child(panel_button(
                "memory-add-fact".to_string(),
                "记住",
                ButtonTone::Accent,
                on_action,
                MemorySkillsAction::AddFact,
            ))
            .into_any_element(),
    );

    if let Some(error) = error_message.filter(|message| !message.trim().is_empty()) {
        children.push(status_banner(error, true));
    }
    if let Some(info) = info_message.filter(|message| !message.trim().is_empty()) {
        children.push(status_banner(info, false));
    }

    // Fact list.
    if snapshot.memory_facts.is_empty() {
        children.push(
            div()
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .bg(surface())
                .text_size(px(12.0))
                .font_family(UI_FONT)
                .text_color(text_muted())
                .child("暂无长期记忆。可在上方手动记住一条，或在对话中让 Metis 记住重要信息。")
                .into_any_element(),
        );
    } else {
        let mut rows: Vec<AnyElement> = Vec::with_capacity(snapshot.memory_facts.len());
        for (index, fact) in snapshot.memory_facts.iter().enumerate() {
            let mut row = div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(8.0))
                .w_full()
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .bg(surface())
                .border_1()
                .border_color(divider());
            if let Some(date) = fact
                .date
                .as_deref()
                .map(str::trim)
                .filter(|d| !d.is_empty())
            {
                row = row.child(
                    div()
                        .flex_none()
                        .text_size(px(10.0))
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
                        .text_size(px(12.0))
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
            rows.push(row.into_any_element());
        }
        children.push(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .w_full()
                .children(rows)
                .into_any_element(),
        );
    }

    // Topic chips open the memory directory.
    if !snapshot.topic_files.is_empty() {
        let mut chips: Vec<AnyElement> = Vec::with_capacity(snapshot.topic_files.len() + 1);
        chips.push(
            div()
                .flex_none()
                .text_size(px(11.0))
                .font_family(UI_FONT)
                .text_color(text_muted())
                .child("专题：")
                .into_any_element(),
        );
        for (index, topic) in snapshot.topic_files.iter().enumerate() {
            chips.push(panel_button(
                format!("memory-topic-{index}"),
                truncate_single_line(topic, 28),
                ButtonTone::Normal,
                on_action,
                MemorySkillsAction::OpenPath(snapshot.memory_dir.clone()),
            ));
        }
        children.push(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(6.0))
                .w_full()
                .children(chips)
                .into_any_element(),
        );
    }

    // Recent history strip: up to three latest entries.
    if !snapshot.history.is_empty() {
        let mut strip: Vec<AnyElement> = Vec::new();
        strip.push(
            div()
                .flex_none()
                .text_size(px(11.0))
                .font_family(UI_FONT)
                .text_color(text_muted())
                .child("最近变更")
                .into_any_element(),
        );
        for item in snapshot.history.iter().take(3) {
            let mut row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .w_full()
                .px(px(8.0))
                .py(px(4.0))
                .rounded(px(6.0))
                .bg(surface())
                .text_size(px(11.0))
                .font_family(UI_FONT)
                .text_color(text_secondary())
                .child(format_history_summary(item));
            if item.undoable {
                row = row.child(
                    div()
                        .flex_none()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(accent_soft())
                        .text_size(px(10.0))
                        .font_family(UI_FONT)
                        .text_color(accent())
                        .child("可撤销"),
                );
            }
            strip.push(row.into_any_element());
        }
        children.push(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .w_full()
                .children(strip)
                .into_any_element(),
        );
    }

    div()
        .flex()
        .flex_col()
        .gap(px(8.0))
        .w_full()
        .children(children)
        .into_any_element()
}

fn render_skills_section(
    snapshot: &MemorySkillsSnapshot,
    on_action: &ActionCallback,
) -> AnyElement {
    let mut children: Vec<AnyElement> = Vec::new();

    let mut header = div()
        .flex()
        .flex_row()
        .items_center()
        .flex_wrap()
        .gap(px(6.0))
        .w_full()
        .child(
            div()
                .flex_none()
                .text_size(px(13.0))
                .font_family(UI_FONT)
                .text_color(text_primary())
                .child("技能 · Skills"),
        )
        .child(count_badge(format!("{} 个", snapshot.skills.len())))
        .child(panel_button(
            "skills-open-metis".to_string(),
            "~/.metis/skills",
            ButtonTone::Normal,
            on_action,
            MemorySkillsAction::OpenPath(snapshot.metis_skills_dir.clone()),
        ));
    if let Some(shared) = snapshot
        .shared_skills_dir
        .as_ref()
        .filter(|path| !path.trim().is_empty())
    {
        header = header.child(panel_button(
            "skills-open-shared".to_string(),
            "~/.agents/skills",
            ButtonTone::Normal,
            on_action,
            MemorySkillsAction::OpenPath(shared.clone()),
        ));
    }
    children.push(header.into_any_element());

    if snapshot.skills.is_empty() {
        children.push(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .w_full()
                .px(px(10.0))
                .py(px(8.0))
                .rounded(px(8.0))
                .bg(surface())
                .border_1()
                .border_color(divider())
                .text_size(px(11.0))
                .font_family(UI_FONT)
                .text_color(text_muted())
                .child("尚未发现技能。")
                .child("将包含 SKILL.md 的技能目录放入 ~/.metis/skills 或 ~/.agents/skills 后点击刷新。")
                .into_any_element(),
        );
    } else {
        let mut rows: Vec<AnyElement> = Vec::with_capacity(snapshot.skills.len());
        for (index, skill) in snapshot.skills.iter().enumerate() {
            let description = truncate_single_line(&skill.description, 96);
            let description = if description.is_empty() {
                "暂无描述".to_string()
            } else {
                description
            };
            let row = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.0))
                .w_full()
                .px(px(10.0))
                .py(px(6.0))
                .rounded(px(8.0))
                .bg(surface())
                .border_1()
                .border_color(divider())
                .child(
                    div()
                        .flex_none()
                        .text_size(px(12.0))
                        .font_family(MONO_FONT)
                        .text_color(accent())
                        .child(format!("/{}", skill.name)),
                )
                .child(source_badge(skill.source))
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .truncate()
                        .text_size(px(11.0))
                        .font_family(UI_FONT)
                        .text_color(text_secondary())
                        .child(description),
                )
                .child(panel_button(
                    format!("skill-use-{index}"),
                    "使用",
                    ButtonTone::Accent,
                    on_action,
                    MemorySkillsAction::UseSkill(skill.name.clone()),
                ));
            rows.push(row.into_any_element());
        }
        children.push(
            div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .w_full()
                .children(rows)
                .into_any_element(),
        );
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
