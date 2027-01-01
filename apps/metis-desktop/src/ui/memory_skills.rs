//! Coordinator panel for the "记忆与技能" Settings tab.
//!
//! Owns the Home -> Detail page stack, layered back navigation, optimistic
//! skill toggles and modal overlays, delegating visual layout to
//! `memory_pages.rs` and `skills_directory.rs` (mirroring `mcp_settings.rs`).

use std::sync::Arc;

use gpui::{Div, MouseButton, Stateful};

use super::icons::{self, UiIcon};
use super::memory_pages::{
    self, MemoryActionCallback, MemoryPageAction, MemoryPagesView, render_memory_detail,
    render_memory_home_section, render_soul_detail, render_topics_detail,
};
use super::settings_ui::{NoticeTone, entry, heading, link, notice_line, row, scroll_body};
use super::skills_directory::{
    self, SkillSourceFilter, SkillViewItem, SkillsActionCallback, SkillsDirectoryAction,
    SkillsDirectoryView,
};
use super::*;
use crate::state::{MemoryHistoryItem, MemorySkillsSnapshot, SkillMenuItem, SkillSourceKind};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum Page {
    #[default]
    Home,
    Memory,
    Soul,
    Topics,
    Skills,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) enum Popup {
    #[default]
    None,
    MemoryMore,
    SkillsMore,
    SkillDetail(String),
}

pub(super) struct Panel {
    pub(super) page: Page,
    pub(super) popup: Popup,
    pub(super) source_filter: SkillSourceFilter,
    pub(super) only_enabled: bool,
    pub(super) metis_expanded: bool,
    pub(super) public_expanded: bool,
    pub(super) history_expanded: bool,
    pub(super) journals_expanded: bool,
    /// Optimistic in-flight toggle `(skill_name, target_enabled)`.
    pub(super) toggle_pending: Option<(String, bool)>,
}

impl Default for Panel {
    fn default() -> Self {
        Self {
            page: Page::Home,
            popup: Popup::None,
            source_filter: SkillSourceFilter::default(),
            only_enabled: false,
            metis_expanded: true,
            public_expanded: true,
            history_expanded: false,
            journals_expanded: false,
            toggle_pending: None,
        }
    }
}

impl Panel {
    pub(super) fn accepts(&self, field: FieldId) -> bool {
        if self.popup != Popup::None {
            return false;
        }
        match self.page {
            Page::Memory => matches!(field, FieldId::MemoryFactInput | FieldId::MemoryFilter),
            Page::Skills => field == FieldId::SkillFilter,
            _ => false,
        }
    }

    fn close_popup(&mut self) -> bool {
        if self.popup == Popup::None {
            false
        } else {
            self.popup = Popup::None;
            true
        }
    }

    fn go_home(&mut self) -> bool {
        if self.page == Page::Home {
            false
        } else {
            self.page = Page::Home;
            true
        }
    }

    fn reset(&mut self) {
        self.page = Page::Home;
        self.popup = Popup::None;
        self.toggle_pending = None;
    }
}

/// Compact source badge shared with the composer slash menu.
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

/// Whether any history entry can still be undone.
pub fn has_undoable_history(history: &[MemoryHistoryItem]) -> bool {
    memory_pages::has_undoable_history(history)
}

pub(super) fn skill_view_item(skill: &SkillMenuItem) -> SkillViewItem {
    SkillViewItem {
        name: skill.name.clone(),
        description: skill.description.clone(),
        source: skill.source,
        skill_file: skill.skill_file.clone(),
        skill_dir: skill.skill_dir.clone(),
        enabled: skill.enabled,
        version: skill.version.clone(),
        allowed_tools: skill.allowed_tools.clone(),
        has_references: skill.has_references,
        has_templates: skill.has_templates,
        has_scripts: skill.has_scripts,
    }
}

pub(super) fn skill_view_items_from_snapshot(
    snapshot: &MemorySkillsSnapshot,
) -> Vec<SkillViewItem> {
    snapshot.skills.iter().map(skill_view_item).collect()
}

fn memory_pages_view(snapshot: &MemorySkillsSnapshot) -> MemoryPagesView<'_> {
    MemoryPagesView {
        facts: &snapshot.memory_facts,
        topic_files: &snapshot.topic_files,
        journal_files: &snapshot.journal_files,
        has_soul: snapshot.has_soul,
        soul_content: snapshot.soul_content.as_deref(),
        soul_line_count: snapshot.soul_line_count,
        soul_path: &snapshot.soul_path,
        memory_path: &snapshot.memory_path,
        memory_dir: &snapshot.memory_dir,
        memory_journal_dir: &snapshot.memory_journal_dir,
        history: &snapshot.history,
    }
}

fn icon(kind: UiIcon) -> AnyElement {
    icons::render_ui_icon(kind, 20., 14., text_secondary())
}

fn menu_popup_shell(
    id: &'static str,
    title: &'static str,
    width: f32,
    max_height: f32,
    cx: &mut Context<MetisView>,
) -> Stateful<Div> {
    div()
        .id(id)
        .w(px(width))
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
            row().child(heading(title)).child(
                link("dismiss-memory-skills-popup", cx, |this, _, cx| {
                    this.memory_skills_panel.popup = Popup::None;
                    cx.notify();
                })
                .child(icon(UiIcon::Close)),
            ),
        )
}

fn centered_overlay_backdrop(body: AnyElement, cx: &mut Context<MetisView>) -> AnyElement {
    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .occlude()
        .child(
            div()
                .absolute()
                .inset_0()
                .bg(backdrop_scrim())
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.memory_skills_panel.popup = Popup::None;
                        cx.notify();
                    }),
                ),
        )
        .child(body)
        .into_any_element()
}

impl MetisView {
    fn clear_memory_skills_inputs(&mut self) {
        self.set_field_text(FieldId::MemoryFactInput, "");
        self.set_field_text(FieldId::MemoryFilter, "");
        self.set_field_text(FieldId::SkillFilter, "");
    }

    pub(super) fn open_memory_skills_home(&mut self) {
        self.memory_skills_panel.page = Page::Home;
        self.memory_skills_panel.popup = Popup::None;
        self.clear_memory_skills_inputs();
        self.settings_error = None;
        self.settings_info = None;
        self.active_field = FieldId::Composer;
        self.refresh_memory_skills_state();
    }

    pub(super) fn open_memory_skills_page(
        &mut self,
        page: Page,
        source_filter: Option<SkillSourceFilter>,
    ) {
        self.memory_skills_panel.page = page;
        self.memory_skills_panel.popup = Popup::None;
        if let Some(filter) = source_filter {
            self.memory_skills_panel.source_filter = filter;
        }
        self.clear_memory_skills_inputs();
        self.settings_error = None;
        self.settings_info = None;
        self.active_field = match page {
            Page::Memory => FieldId::MemoryFactInput,
            Page::Skills => FieldId::SkillFilter,
            _ => FieldId::Composer,
        };
        self.refresh_memory_skills_state();
    }

    pub(super) fn memory_skills_reset_inactive(&mut self) {
        self.memory_skills_panel.reset();
        self.set_field_text(FieldId::MemoryFactInput, "");
        self.set_field_text(FieldId::MemoryFilter, "");
        self.set_field_text(FieldId::SkillFilter, "");
    }

    pub(super) fn memory_skills_back(&mut self, exit: bool) {
        if self.memory_skills_panel.close_popup() {
            return;
        }
        if self.memory_skills_panel.go_home() {
            self.clear_memory_skills_inputs();
            self.active_field = FieldId::Composer;
            self.settings_error = None;
            self.settings_info = None;
            return;
        }
        if exit {
            self.memory_skills_reset_inactive();
            self.close_temporary_card();
        }
    }

    pub(super) fn handle_skill_toggle_result(
        &mut self,
        _name: String,
        _enabled: bool,
        result: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        self.memory_skills_panel.toggle_pending = None;
        self.apply_memory_action_result(result, cx);
    }

    fn memory_action_callback(&self, cx: &mut Context<Self>) -> MemoryActionCallback {
        let weak = cx.entity().downgrade();
        Arc::new(move |action, window, app_cx| {
            let _ = weak.update(app_cx, |this, cx| {
                this.handle_memory_page_action(action, window, cx);
            });
        })
    }

    fn skills_action_callback(&self, cx: &mut Context<Self>) -> SkillsActionCallback {
        let weak = cx.entity().downgrade();
        Arc::new(move |action, window, app_cx| {
            let _ = weak.update(app_cx, |this, cx| {
                this.handle_skills_directory_action(action, window, cx);
            });
        })
    }

    fn handle_memory_page_action(
        &mut self,
        action: MemoryPageAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            MemoryPageAction::OpenMemoryDetail => {
                self.open_memory_skills_page(Page::Memory, None);
            }
            MemoryPageAction::OpenSoulDetail => {
                self.open_memory_skills_page(Page::Soul, None);
            }
            MemoryPageAction::OpenTopicsDetail => {
                self.open_memory_skills_page(Page::Topics, None);
            }
            MemoryPageAction::BackToHome => {
                self.memory_skills_back(false);
            }
            MemoryPageAction::Refresh => {
                self.refresh_memory_skills_state();
                self.settings_error = None;
                self.settings_info = Some("已刷新记忆与技能".to_string());
            }
            MemoryPageAction::OpenMemoryMoreMenu => {
                self.memory_skills_panel.popup = Popup::MemoryMore;
            }
            MemoryPageAction::AddFact => {
                if self.memory_skills_panel.page == Page::Memory
                    && self.memory_skills_panel.popup == Popup::None
                {
                    self.submit_memory_fact(window, cx);
                    return;
                }
            }
            MemoryPageAction::ForgetFact(target) => {
                if let Err(error) = self.runtime.forget_memory_fact(target) {
                    self.apply_memory_action_result(Err(error), cx);
                    return;
                }
                self.settings_error = None;
            }
            MemoryPageAction::UndoLast => {
                if let Err(error) = self.runtime.undo_memory_change() {
                    self.apply_memory_action_result(Err(error), cx);
                    return;
                }
                self.settings_error = None;
            }
            MemoryPageAction::ToggleHistoryExpanded => {
                self.memory_skills_panel.history_expanded =
                    !self.memory_skills_panel.history_expanded;
            }
            MemoryPageAction::ToggleJournalsExpanded => {
                self.memory_skills_panel.journals_expanded =
                    !self.memory_skills_panel.journals_expanded;
            }
            MemoryPageAction::OpenPath(path) => {
                if let Err(error) = self.runtime.open_local_asset_path(path) {
                    self.apply_memory_action_result(Err(error), cx);
                    return;
                }
                self.settings_error = None;
            }
        }
        cx.notify();
    }

    fn handle_skills_directory_action(
        &mut self,
        action: SkillsDirectoryAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            SkillsDirectoryAction::OpenSkillsDetail(filter) => {
                self.open_memory_skills_page(Page::Skills, Some(filter));
            }
            SkillsDirectoryAction::BackToHome => {
                self.memory_skills_back(false);
            }
            SkillsDirectoryAction::OpenSkillsMoreMenu => {
                self.memory_skills_panel.popup = Popup::SkillsMore;
            }
            SkillsDirectoryAction::SetSourceFilter(filter) => {
                self.memory_skills_panel.source_filter = filter;
            }
            SkillsDirectoryAction::ToggleOnlyEnabled => {
                self.memory_skills_panel.only_enabled = !self.memory_skills_panel.only_enabled;
            }
            SkillsDirectoryAction::ExpandAllGroups => {
                self.memory_skills_panel.metis_expanded = true;
                self.memory_skills_panel.public_expanded = true;
            }
            SkillsDirectoryAction::CollapseAllGroups => {
                self.memory_skills_panel.metis_expanded = false;
                self.memory_skills_panel.public_expanded = false;
            }
            SkillsDirectoryAction::ToggleGroup(filter) => match filter {
                SkillSourceFilter::MetisHome => {
                    self.memory_skills_panel.metis_expanded =
                        !self.memory_skills_panel.metis_expanded;
                }
                SkillSourceFilter::Public => {
                    self.memory_skills_panel.public_expanded =
                        !self.memory_skills_panel.public_expanded;
                }
                SkillSourceFilter::All => {}
            },
            SkillsDirectoryAction::ToggleSkillEnabled { name, enabled } => {
                self.toggle_skill_enabled(name, enabled, cx);
                return;
            }
            SkillsDirectoryAction::InspectSkill(name) => {
                self.memory_skills_panel.popup = Popup::SkillDetail(name);
            }
            SkillsDirectoryAction::DismissSkillPopover => {
                self.memory_skills_panel.close_popup();
            }
            SkillsDirectoryAction::UseSkill(name) => {
                self.use_skill_in_composer(name, window, cx);
                return;
            }
            SkillsDirectoryAction::OpenPath(path) => {
                if let Err(error) = self.runtime.open_local_asset_path(path) {
                    self.apply_memory_action_result(Err(error), cx);
                    return;
                }
                self.settings_error = None;
            }
        }
        cx.notify();
    }

    fn toggle_skill_enabled(&mut self, name: String, enabled: bool, cx: &mut Context<Self>) {
        if self.memory_skills_panel.toggle_pending.is_some() {
            return;
        }
        self.settings_error = None;
        self.settings_info = None;
        if self.demo_mode {
            self.apply_memory_action_result(Err("演示模式未连接后台".to_string()), cx);
            return;
        }
        match self.runtime.set_skill_enabled(name.clone(), enabled) {
            Ok(()) => {
                self.memory_skills_panel.toggle_pending = Some((name, enabled));
                cx.notify();
            }
            Err(error) => {
                self.apply_memory_action_result(Err(error), cx);
            }
        }
    }

    fn use_skill_in_composer(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        self.memory_skills_reset_inactive();
        self.input.set_content(format!("/{name} "));
        self.command_dismissed = false;
        self.command_selected = 0;
        self.close_temporary_card();
        self.active_field = FieldId::Composer;
        self.after_field_changed(FieldId::Composer, window, cx);
        window.focus(&self.focus_handle);
        cx.notify();
    }

    pub(super) fn render_memory_skills_panel(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let page = self.memory_skills_panel.page;
        let add_fact_input = self.render_field(FieldId::MemoryFactInput, window, cx);
        let memory_filter_input = self.render_field(FieldId::MemoryFilter, window, cx);
        let skill_filter_input = self.render_field(FieldId::SkillFilter, window, cx);
        let memory_cb = self.memory_action_callback(cx);
        let skills_cb = self.skills_action_callback(cx);

        let snapshot = &self.snapshot.memory_skills;
        let panel = &self.memory_skills_panel;
        let memory_view = memory_pages_view(snapshot);
        let skill_items = skill_view_items_from_snapshot(snapshot);
        let toggle_pending = panel.toggle_pending.as_ref();

        let content = match page {
            Page::Home => div()
                .flex()
                .flex_col()
                .gap(px(8.))
                .w_full()
                .child(render_memory_home_section(&memory_view, &memory_cb))
                .child(div().w_full().h(px(1.)).flex_none().bg(divider()))
                .child(skills_directory::render_skills_home_section(
                    &skill_items,
                    snapshot.shared_skills_dir.as_deref(),
                    toggle_pending,
                    &skills_cb,
                ))
                .into_any_element(),
            Page::Memory => render_memory_detail(
                &memory_view,
                add_fact_input,
                memory_filter_input,
                &self.state(FieldId::MemoryFilter).content,
                panel.history_expanded,
                &memory_cb,
            ),
            Page::Soul => render_soul_detail(&memory_view, &memory_cb),
            Page::Topics => render_topics_detail(&memory_view, panel.journals_expanded, &memory_cb),
            Page::Skills => {
                let view = SkillsDirectoryView {
                    skills: &skill_items,
                    metis_skills_dir: &snapshot.metis_skills_dir,
                    shared_skills_dir: snapshot.shared_skills_dir.as_deref(),
                    filter_query: &self.state(FieldId::SkillFilter).content,
                    source_filter: panel.source_filter,
                    only_enabled: panel.only_enabled,
                    metis_expanded: panel.metis_expanded,
                    public_expanded: panel.public_expanded,
                    toggle_pending,
                };
                skills_directory::render_skills_detail(&view, skill_filter_input, &skills_cb)
            }
        };

        let scroll_id = match page {
            Page::Home => "memory-skills-home-scroll",
            Page::Memory => "memory-skills-memory-scroll",
            Page::Soul => "memory-skills-soul-scroll",
            Page::Topics => "memory-skills-topics-scroll",
            Page::Skills => "memory-skills-skills-scroll",
        };
        let mut body = scroll_body(scroll_id);
        if let Some(error) = self.settings_error.clone() {
            body = body.child(notice_line(error, NoticeTone::Error).flex_none());
        } else if let Some(info) = self.settings_info.clone() {
            body = body.child(notice_line(info, NoticeTone::Info).flex_none());
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .child(body.child(div().flex_none().w_full().child(content)))
            .into_any_element()
    }

    pub(super) fn memory_skills_overlay(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let popup = self.memory_skills_panel.popup.clone();
        let viewport = window.viewport_size();
        let width = f32::from(viewport.width);
        let height = f32::from(viewport.height);
        match popup {
            Popup::None => None,
            Popup::MemoryMore => {
                let mut body = menu_popup_shell(
                    "memory-more-popover",
                    "记忆选项",
                    (width - 32.).min(364.),
                    (height - 44.).max(220.),
                    cx,
                )
                .child(
                    entry("memory-more-open-file", cx, |this, _window, cx| {
                        this.memory_skills_panel.close_popup();
                        let path = this.snapshot.memory_skills.memory_path.clone();
                        if let Err(error) = this.runtime.open_local_asset_path(path) {
                            this.apply_memory_action_result(Err(error), cx);
                        } else {
                            this.settings_error = None;
                            cx.notify();
                        }
                    })
                    .child("打开 MEMORY.md"),
                );
                if has_undoable_history(&self.snapshot.memory_skills.history) {
                    body = body.child(
                        entry("memory-more-undo", cx, |this, _window, cx| {
                            this.memory_skills_panel.close_popup();
                            if let Err(error) = this.runtime.undo_memory_change() {
                                this.apply_memory_action_result(Err(error), cx);
                            } else {
                                this.settings_error = None;
                                cx.notify();
                            }
                        })
                        .child("撤销最近一次变更"),
                    );
                }
                body = body.child(
                    entry("memory-more-refresh", cx, |this, _window, cx| {
                        this.memory_skills_panel.close_popup();
                        this.refresh_memory_skills_state();
                        this.settings_error = None;
                        this.settings_info = Some("已刷新记忆与技能".to_string());
                        cx.notify();
                    })
                    .child("刷新记忆与技能"),
                );
                Some(centered_overlay_backdrop(body.into_any_element(), cx))
            }
            Popup::SkillsMore => {
                let mut body = menu_popup_shell(
                    "skills-more-popover",
                    "技能目录选项",
                    (width - 32.).min(364.),
                    (height - 44.).max(220.),
                    cx,
                )
                .child(
                    entry("skills-more-open-metis", cx, |this, _window, cx| {
                        this.memory_skills_panel.close_popup();
                        let path = this.snapshot.memory_skills.metis_skills_dir.clone();
                        if let Err(error) = this.runtime.open_local_asset_path(path) {
                            this.apply_memory_action_result(Err(error), cx);
                        } else {
                            this.settings_error = None;
                            cx.notify();
                        }
                    })
                    .child("打开 ~/.metis/skills"),
                );
                if let Some(shared) = self
                    .snapshot
                    .memory_skills
                    .shared_skills_dir
                    .as_deref()
                    .filter(|dir| !dir.trim().is_empty())
                {
                    let shared = shared.to_string();
                    body = body.child(
                        entry("skills-more-open-shared", cx, move |this, _window, cx| {
                            this.memory_skills_panel.close_popup();
                            if let Err(error) = this.runtime.open_local_asset_path(shared.clone()) {
                                this.apply_memory_action_result(Err(error), cx);
                            } else {
                                this.settings_error = None;
                                cx.notify();
                            }
                        })
                        .child("打开 ~/.agents/skills"),
                    );
                }
                body = body.child(
                    entry("skills-more-refresh", cx, |this, _window, cx| {
                        this.memory_skills_panel.close_popup();
                        this.refresh_memory_skills_state();
                        this.settings_error = None;
                        this.settings_info = Some("已刷新记忆与技能".to_string());
                        cx.notify();
                    })
                    .child("刷新记忆与技能"),
                );
                Some(centered_overlay_backdrop(body.into_any_element(), cx))
            }
            Popup::SkillDetail(skill_name) => {
                let Some(item) = self
                    .snapshot
                    .memory_skills
                    .skills
                    .iter()
                    .find(|skill| skill.name == skill_name)
                    .map(skill_view_item)
                else {
                    self.memory_skills_panel.popup = Popup::None;
                    return None;
                };
                let pending = self.memory_skills_panel.toggle_pending.as_ref();
                let effective = skills_directory::effective_skill_enabled(&item, pending);
                let toggle_pending = pending.is_some_and(|(name, _)| {
                    name.trim().to_lowercase() == item.name.trim().to_lowercase()
                });
                let skills_cb = self.skills_action_callback(cx);
                let popover = skills_directory::render_skill_detail_popover(
                    &item,
                    effective,
                    toggle_pending,
                    (width - 32.).min(380.),
                    (height - 44.).max(220.),
                    &skills_cb,
                );
                Some(centered_overlay_backdrop(popover, cx))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn menu_skill(name: &str, source: SkillSourceKind, enabled: bool) -> SkillMenuItem {
        SkillMenuItem {
            name: name.to_string(),
            description: format!("desc {name}"),
            source,
            skill_file: format!("/skills/{name}/SKILL.md"),
            skill_dir: format!("/skills/{name}"),
            enabled,
            version: Some("1.2.0".to_string()),
            allowed_tools: Some("read_file".to_string()),
            has_references: true,
            has_templates: false,
            has_scripts: true,
        }
    }

    #[test]
    fn panel_defaults_expand_both_skill_groups() {
        let panel = Panel::default();
        assert_eq!(panel.page, Page::Home);
        assert_eq!(panel.popup, Popup::None);
        assert_eq!(panel.source_filter, SkillSourceFilter::All);
        assert!(!panel.only_enabled);
        assert!(panel.metis_expanded);
        assert!(panel.public_expanded);
        assert!(!panel.history_expanded);
        assert!(!panel.journals_expanded);
        assert!(panel.toggle_pending.is_none());
    }

    #[test]
    fn panel_accepts_fields_by_page_and_rejects_when_popup_open() {
        let mut panel = Panel::default();
        for page in [Page::Home, Page::Soul, Page::Topics] {
            panel.page = page;
            assert!(!panel.accepts(FieldId::MemoryFactInput));
            assert!(!panel.accepts(FieldId::MemoryFilter));
            assert!(!panel.accepts(FieldId::SkillFilter));
            assert!(!panel.accepts(FieldId::Composer));
        }

        panel.page = Page::Memory;
        assert!(panel.accepts(FieldId::MemoryFactInput));
        assert!(panel.accepts(FieldId::MemoryFilter));
        assert!(!panel.accepts(FieldId::SkillFilter));
        assert!(!panel.accepts(FieldId::Composer));

        panel.page = Page::Skills;
        assert!(panel.accepts(FieldId::SkillFilter));
        assert!(!panel.accepts(FieldId::MemoryFactInput));
        assert!(!panel.accepts(FieldId::MemoryFilter));

        for popup in [
            Popup::MemoryMore,
            Popup::SkillsMore,
            Popup::SkillDetail("pdf".to_string()),
        ] {
            panel.popup = popup;
            assert!(!panel.accepts(FieldId::MemoryFactInput));
            assert!(!panel.accepts(FieldId::MemoryFilter));
            assert!(!panel.accepts(FieldId::SkillFilter));
        }
    }

    #[test]
    fn panel_layered_back_transitions_unwind_popup_then_page_then_home() {
        let mut panel = Panel {
            page: Page::Skills,
            popup: Popup::SkillDetail("pdf".to_string()),
            toggle_pending: Some(("pdf".to_string(), false)),
            ..Panel::default()
        };

        assert!(panel.close_popup());
        assert_eq!(panel.popup, Popup::None);
        assert_eq!(panel.page, Page::Skills);
        assert!(!panel.close_popup());

        assert!(panel.go_home());
        assert_eq!(panel.page, Page::Home);
        assert!(!panel.go_home());
        // In-flight toggle survives page-to-home navigation until reset/result.
        assert!(panel.toggle_pending.is_some());

        panel.popup = Popup::MemoryMore;
        panel.toggle_pending = Some(("docx".to_string(), true));
        panel.reset();
        assert_eq!(panel.page, Page::Home);
        assert_eq!(panel.popup, Popup::None);
        assert!(panel.toggle_pending.is_none());
    }

    #[test]
    fn skill_view_items_from_snapshot_maps_every_field() {
        let snapshot = MemorySkillsSnapshot {
            skills: vec![
                menu_skill("pdf", SkillSourceKind::MetisHome, true),
                menu_skill("docx", SkillSourceKind::SharedAgents, false),
                menu_skill("custom", SkillSourceKind::Custom, true),
            ],
            ..MemorySkillsSnapshot::default()
        };
        let items = skill_view_items_from_snapshot(&snapshot);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].name, "pdf");
        assert_eq!(items[0].source, SkillSourceKind::MetisHome);
        assert!(items[0].enabled);
        assert_eq!(items[1].source, SkillSourceKind::SharedAgents);
        assert!(!items[1].enabled);
        assert_eq!(items[2].source, SkillSourceKind::Custom);
        for (item, original) in items.iter().zip(snapshot.skills.iter()) {
            assert_eq!(item.description, original.description);
            assert_eq!(item.skill_file, original.skill_file);
            assert_eq!(item.skill_dir, original.skill_dir);
            assert_eq!(item.version, original.version);
            assert_eq!(item.allowed_tools, original.allowed_tools);
            assert_eq!(item.has_references, original.has_references);
            assert_eq!(item.has_templates, original.has_templates);
            assert_eq!(item.has_scripts, original.has_scripts);
        }
        assert!(skill_view_items_from_snapshot(&MemorySkillsSnapshot::default()).is_empty());
    }
}
