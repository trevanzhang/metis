//! Model settings keep provider drafts local until Save.
use super::settings_ui::{
    NoticeTone, caption, card, entry, footer, heading, lines, link, notice_line, row, scroll_body,
};
use super::*;
use gpui::Div;
use icons::UiIcon;

use metis_core::{MAGPIE_MODEL_URL, OPENCODE_GO_MODEL, OPENCODE_GO_URL};

// The local OpenAI-compatible gateway accepts a non-secret placeholder.
// Never replace a user key or forward the placeholder to a custom endpoint.
fn draft_key(url: &str, typed: &str, saved: bool) -> String {
    if !saved && typed.trim().is_empty() && url.trim().trim_end_matches('/') == MAGPIE_MODEL_URL {
        "metis-local-magpie".into()
    } else {
        typed.trim().into()
    }
}

const PRESETS: &[(&str, &str)] = &[
    ("Magpie", MAGPIE_MODEL_URL),
    ("OpenCode Go", OPENCODE_GO_URL),
    ("DeepSeek", "https://api.deepseek.com/v1"),
    ("OpenAI", "https://api.openai.com/v1"),
    ("OpenRouter", "https://openrouter.ai/api/v1"),
    (
        "阿里云百炼（北京）",
        "https://dashscope.aliyuncs.com/compatible-mode/v1",
    ),
];

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Popup {
    #[default]
    None,
    Providers,
    Current,
    Add,
    Options,
    Delete,
    Clear,
    Leave(bool),
}

#[derive(Default)]
pub(super) struct Panel {
    pub detail: bool,
    popup: Popup,
    pub reveal: bool,
    pub saving: bool,
    pub leave_after_save: Option<bool>,
    selected: Vec<String>,
    pub stale_test: bool,
    pub stale_fetch: bool,
    error: Option<String>,
}

impl Panel {
    pub fn accepts(&self, field: FieldId) -> bool {
        self.detail
            && !self.saving
            && match self.popup {
                Popup::None => matches!(
                    field,
                    FieldId::ModelProviderName | FieldId::ModelBaseUrl | FieldId::ModelApiKey
                ),
                Popup::Add => matches!(field, FieldId::ModelName | FieldId::ModelRemoteFilter),
                _ => false,
            }
    }
}

fn icon(kind: UiIcon) -> AnyElement {
    icons::render_ui_icon(kind, 20., 14., text_secondary())
}

fn form_label(label: &str) -> Div {
    div()
        .text_size(px(13.0))
        .font_family(UI_FONT)
        .text_color(text_primary())
        .child(label.to_string())
}

impl MetisView {
    fn provider_changed(&self) -> bool {
        let Some(p) = self
            .snapshot
            .model
            .providers
            .iter()
            .find(|p| Some(&p.id) == self.editing_provider_id.as_ref())
        else {
            return self.editing_provider_is_new;
        };
        self.state(FieldId::ModelProviderName).content != p.name
            || self.state(FieldId::ModelBaseUrl).content != p.endpoint
            || !self.state(FieldId::ModelApiKey).content.is_empty()
            || p.models != self.editing_provider_models
    }

    pub(super) fn invalidate_model_test(&mut self) {
        self.model_test_result = None;
        self.panel.stale_test = self.model_test_running;
    }

    pub(super) fn close_model_popup(&mut self) {
        self.panel.popup = Popup::None;
        self.panel.selected.clear();
        self.panel.error = None;
        self.set_field_text(FieldId::ModelName, "");
        self.set_field_text(FieldId::ModelRemoteFilter, "");
        self.remote_models_result = None;
        self.panel.stale_fetch = self.remote_models_fetching;
        self.active_field = FieldId::Composer;
    }
    fn open_model_popup(&mut self, p: Popup) {
        self.close_model_popup();
        self.panel.reveal = false;
        self.panel.popup = p;
        if p == Popup::Add {
            self.active_field = FieldId::ModelName;
        }
    }
    pub(super) fn leave_provider(&mut self, exit: bool) {
        self.close_model_popup();
        self.panel.detail = false;
        self.panel.reveal = false;
        self.editing_provider_is_new = false;
        self.editing_provider_id = None;
        self.set_field_text(FieldId::ModelApiKey, "");
        self.invalidate_model_test();
        self.settings_error = None;
        self.settings_info = None;
        if exit {
            self.close_temporary_card();
        }
    }

    pub(super) fn settings_back(&mut self, exit: bool) {
        if self.panel.saving {
            return;
        }
        if self.panel.popup != Popup::None {
            self.close_model_popup();
            return;
        }
        if self.panel.detail && self.provider_changed() {
            self.settings_tab = SettingsTab::Model;
            self.open_model_popup(Popup::Leave(exit));
        } else {
            self.leave_provider(exit);
        }
    }

    fn begin_provider(&mut self, name: &str, url: &str) {
        self.close_model_popup();
        self.start_new_provider_editor();
        self.panel.detail = true;
        self.set_field_text(FieldId::ModelProviderName, name);
        self.set_field_text(FieldId::ModelBaseUrl, url);
        if url == OPENCODE_GO_URL {
            self.editing_provider_models.push(OPENCODE_GO_MODEL.into());
            self.editing_provider_active_model = Some(OPENCODE_GO_MODEL.into());
        }
        self.active_field = if url.is_empty() {
            FieldId::ModelProviderName
        } else {
            FieldId::ModelApiKey
        };
    }

    pub(super) fn can_reuse_key(&self) -> bool {
        let provider = self
            .snapshot
            .model
            .providers
            .iter()
            .find(|p| Some(&p.id) == self.editing_provider_id.as_ref());
        same_endpoint(
            provider.map(|p| p.endpoint.as_str()),
            &self.state(FieldId::ModelBaseUrl).content,
        )
    }
    fn save_provider(&mut self, leave: Option<bool>, cx: &mut Context<Self>) {
        self.close_model_popup();
        self.panel.reveal = false;
        self.settings_info = None;
        let input = self.model_provider_input(false);
        if input.models.is_empty() {
            self.settings_error = Some("请至少添加一个模型".into());
        } else if input.api_key.is_empty() && !self.can_reuse_key() && self.provider_has_key() {
            self.settings_error = Some("接口地址已更改，请重新输入密钥或先清除原密钥".into());
        } else if let Err(e) = self.runtime.save_model_provider(input) {
            self.settings_error = Some(e);
        } else {
            self.panel.saving = true;
            self.panel.leave_after_save = leave;
            self.settings_error = None;
        }
        cx.notify();
    }
    pub(super) fn provider_draft_key(&self) -> String {
        draft_key(
            &self.state(FieldId::ModelBaseUrl).content,
            &self.state(FieldId::ModelApiKey).content,
            self.provider_has_key(),
        )
    }

    fn provider_has_key(&self) -> bool {
        self.snapshot
            .model
            .providers
            .iter()
            .any(|p| Some(&p.id) == self.editing_provider_id.as_ref() && p.has_api_key)
    }
    fn fetch_remote(&mut self, cx: &mut Context<Self>) {
        let input = self.fetch_models_input();
        self.panel.error = None;
        self.panel.stale_fetch = false;
        self.remote_models_result = None;
        self.panel.selected.clear();
        match self.runtime.fetch_provider_models(input) {
            Err(e) => self.panel.error = Some(e),
            Ok(()) => self.remote_models_fetching = true,
        }
        cx.notify();
    }

    pub(super) fn confirm_add(&mut self, w: &Window, cx: &mut Context<Self>) {
        let selected = std::mem::take(&mut self.panel.selected);
        let mut added = self.add_draft_models_from_input(w, cx);
        for name in selected {
            if !self.editing_provider_models.contains(&name) {
                self.editing_provider_active_model
                    .get_or_insert_with(|| name.clone());
                self.editing_provider_models.push(name);
                added = true;
            }
        }
        if added {
            self.invalidate_model_test();
            self.close_model_popup();
            self.settings_info = None;
            self.settings_error = None;
        } else {
            self.panel.error = Some("请输入或选择尚未添加的模型 ID".into());
        }
        cx.notify();
    }

    fn model_home(&self, cx: &mut Context<Self>) -> AnyElement {
        let m = &self.snapshot.model;
        let mut body = div().flex().flex_col().gap(px(8.)).w_full();
        if !m.selectable.is_empty() {
            body = body.child(heading("当前模型")).child(
                card().child(
                    entry("current-model", cx, |s, _, _| {
                        s.open_model_popup(Popup::Current)
                    })
                    .child(
                        div()
                            .min_w(px(0.))
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap(px(3.))
                            .child(caption(m.active_provider_name.clone()).truncate())
                            .child(div().truncate().child(m.model_name.clone())),
                    )
                    .tooltip(tooltip_string(m.model_name.clone()))
                    .child(icon(UiIcon::ChevronDown)),
                ),
            );
        }
        let add = link("add-provider", cx, |s, _, _| {
            s.open_model_popup(Popup::Providers)
        })
        .child(icon(UiIcon::Plus))
        .child("添加服务商");
        let mut list = card();
        for (i, p) in m.providers.iter().enumerate() {
            let id = p.id.clone();
            let domain = p.endpoint.split_once("://").map_or("", |(_, rest)| {
                rest.split(['/', '?', '#'])
                    .next()
                    .unwrap_or("")
                    .rsplit('@')
                    .next()
                    .unwrap_or("")
            });
            list = list.child(
                entry(format!("provider-{i}"), cx, move |s, _, _| {
                    s.load_provider_into_editor(&id);
                    s.panel.detail = true;
                    s.active_field = FieldId::Composer;
                })
                .when(i > 0, |d| d.border_t_1().border_color(divider()))
                .child(lines(p.name.clone(), domain.to_owned()))
                .child(caption(
                    if p.endpoint == OPENCODE_GO_URL && !p.has_api_key {
                        "待填写 API Key".to_string()
                    } else if p.models.is_empty() {
                        "未启用".to_string()
                    } else {
                        format!("{} 个模型", p.models.len())
                    },
                ))
                .child(icon(UiIcon::ChevronRight)),
            );
        }
        if m.providers.is_empty() {
            list = list.child(caption("添加服务商后即可配置接口和模型").p(px(18.)));
        }
        body.child(
            row()
                .mt(px(8.))
                .child(heading(format!("服务商  {}", m.providers.len())))
                .child(add),
        )
        .child(list)
        .into_any_element()
    }

    fn model_detail(&mut self, w: &Window, cx: &mut Context<Self>) -> AnyElement {
        let back = link("provider-back", cx, |s, _, _| s.settings_back(false))
            .child(icon(UiIcon::Back))
            .child("服务商列表");
        let mut title = row().child(heading("接口配置"));
        if self.editing_provider_id.is_some() {
            title = title.child(
                link("provider-options", cx, |s, _, _| {
                    s.open_model_popup(Popup::Options)
                })
                .child(icon(UiIcon::More)),
            );
        }
        let mut fields = card().p(px(12.)).gap(px(7.));
        for (field, label) in [
            (FieldId::ModelProviderName, "服务商名称"),
            (FieldId::ModelBaseUrl, "Base URL"),
        ] {
            fields = fields
                .child(form_label(label))
                .child(self.render_field(field, w, cx));
        }
        let saved = self.provider_has_key();
        let mut label = row().child(form_label("API Key").flex_1());
        if !saved
            && self
                .state(FieldId::ModelBaseUrl)
                .content
                .trim()
                .trim_end_matches('/')
                == MAGPIE_MODEL_URL
        {
            label = label.child(caption("本机 Magpie 可留空"));
        }
        if saved {
            label = label.child(caption("已配置"));
        }
        let key = row().child(div().min_w(px(0.)).flex_1().child(self.render_field(
            FieldId::ModelApiKey,
            w,
            cx,
        )));
        if !self.state(FieldId::ModelApiKey).content.is_empty() {
            label = label.child(
                link("reveal-key", cx, |s, _, _| s.panel.reveal = !s.panel.reveal).child(icon(
                    if self.panel.reveal {
                        UiIcon::EyeOff
                    } else {
                        UiIcon::Eye
                    },
                )),
            );
        }
        fields = fields.child(label).child(key);
        if saved {
            fields = fields.child(caption(if self.can_reuse_key() {
                "留空以保留当前密钥"
            } else {
                "接口地址已更改，请重新输入密钥"
            }));
        }
        let mut list = card();
        if self.editing_provider_models.is_empty() {
            list = list.child(
                row()
                    .justify_center()
                    .py(px(22.))
                    .child(caption("暂无模型")),
            );
        }
        for (i, name) in self.editing_provider_models.iter().enumerate() {
            let selected = self.editing_provider_active_model.as_ref() == Some(name);
            let test = name.clone();
            let remove = name.clone();
            list = list.child(
                row()
                    .px(px(8.))
                    .py(px(3.))
                    .when(i > 0, |d| d.border_t_1().border_color(divider()))
                    .child(
                        link(format!("test-target-{i}"), cx, move |s, _, _| {
                            s.editing_provider_active_model = Some(test.clone());
                            s.invalidate_model_test();
                        })
                        .min_w(px(0.))
                        .flex_1()
                        .child(div().truncate().child(name.clone()))
                        .tooltip(tooltip_string(name.clone())),
                    )
                    .when(selected, |r| r.child(caption("测试目标")))
                    .child(
                        link(format!("remove-{i}"), cx, move |s, _, _| {
                            s.remove_draft_model(&remove);
                            s.invalidate_model_test();
                        })
                        .child(icon(UiIcon::Close))
                        .tooltip(tooltip("移除模型，保存后生效")),
                    ),
            );
        }
        let add = link("add-model", cx, |s, _, _| s.open_model_popup(Popup::Add))
            .child(icon(UiIcon::Plus))
            .child("添加模型");
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(px(8.))
            .child(row().child(back))
            .child(title)
            .child(fields)
            .child(
                row()
                    .mt(px(6.))
                    .child(heading(format!(
                        "模型  {}",
                        self.editing_provider_models.len()
                    )))
                    .child(add),
            )
            .child(list)
            .into_any_element()
    }
    fn model_footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let running = self.model_test_running && !self.panel.stale_test;
        let (color, label) = match &self.model_test_result {
            _ if running => (text_secondary(), "测试中…"),
            Some(r) if r.ok => (success(), "连接正常"),
            Some(_) => (danger(), "连接失败"),
            None => (text_muted(), "未测试"),
        };
        footer()
            .child(div().size(px(8.)).rounded_full().bg(color))
            .child(div().flex_1().text_size(px(13.)).child(label))
            .child(Self::action_button(
                "model-test",
                "测试连接",
                !self.model_test_running && !self.editing_provider_models.is_empty(),
                false,
                cx,
                |s, _, cx| {
                    let input = s.test_provider_model_input();
                    s.model_test_result = None;
                    s.panel.stale_test = false;
                    s.settings_error = None;
                    s.settings_info = None;
                    match s.runtime.test_provider_model(input) {
                        Ok(()) => s.model_test_running = true,
                        Err(e) => s.settings_error = Some(e),
                    }
                    cx.notify();
                },
            ))
            .child(Self::action_button(
                "provider-save",
                "保存",
                true,
                true,
                cx,
                |s, _, cx| s.save_provider(None, cx),
            ))
            .into_any_element()
    }

    pub(super) fn render_model_settings(
        &mut self,
        w: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let detail = self.panel.detail;
        let content = if detail {
            self.model_detail(w, cx)
        } else {
            self.model_home(cx)
        };
        let mut body = scroll_body(if detail {
            "detail-scroll"
        } else {
            "providers-scroll"
        });
        if let Some(error) = self.settings_error.clone() {
            body = body.child(notice_line(error, NoticeTone::Error).flex_none());
        } else if let Some(info) = self.settings_info.clone() {
            body = body.child(notice_line(info, NoticeTone::Info).flex_none());
        }
        if let Some(r) = &self.model_test_result {
            let elapsed = Self::format_elapsed(r.elapsed_ms);
            let msg = if r.ok {
                format!("连接成功 · {elapsed}")
            } else {
                format!(
                    "{} {} · {elapsed} · {}",
                    r.kind.map(connection_kind_label).unwrap_or("连接失败"),
                    r.http_status.map(|v| v.to_string()).unwrap_or_default(),
                    r.message
                )
            };
            body = body.child(
                notice_line(
                    msg,
                    if r.ok {
                        NoticeTone::Info
                    } else {
                        NoticeTone::Error
                    },
                )
                .flex_none(),
            );
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h(px(0.))
            .child(body.child(div().flex_none().child(content)))
            .when(detail, |d| d.child(self.model_footer(cx)))
            .into_any_element()
    }

    fn add_content(&mut self, w: &Window, cx: &mut Context<Self>) -> AnyElement {
        let mut content = div()
            .flex()
            .flex_col()
            .gap(px(9.))
            .flex_none()
            .child(self.render_field(FieldId::ModelName, w, cx));
        if let Some(r) = self.remote_models_result.clone() {
            if r.ok {
                content = content.child(self.render_field(FieldId::ModelRemoteFilter, w, cx));
                let query = self
                    .state(FieldId::ModelRemoteFilter)
                    .content
                    .trim()
                    .to_lowercase();
                let mut list = div()
                    .id("remote-model-list")
                    .flex_none()
                    .max_h(px(
                        (f32::from(w.viewport_size().height) - 330.).clamp(72., 235.)
                    ))
                    .overflow_y_scroll();
                let mut count = 0;
                for (i, name) in r
                    .models
                    .iter()
                    .filter(|s| s.to_lowercase().contains(&query))
                    .enumerate()
                {
                    count += 1;
                    if i >= REMOTE_MODELS_VISIBLE_LIMIT {
                        continue;
                    }
                    let exists = self.editing_provider_models.contains(name);
                    let selected = self.panel.selected.contains(name);
                    let target = name.clone();
                    list = list.child(
                        entry(format!("remote-{i}"), cx, move |s, _, _| {
                            if exists {
                                return;
                            }
                            if s.panel.selected.contains(&target) {
                                s.panel.selected.retain(|n| n != &target);
                            } else {
                                s.panel.selected.push(target.clone());
                            }
                        })
                        .py(px(6.))
                        .px(px(4.))
                        .child(div().flex_1().truncate().child(name.clone()))
                        .when(exists, |d| d.child(caption("已添加")))
                        .when(selected, |d| d.child(icon(UiIcon::Check)))
                        .tooltip(tooltip_string(name.clone())),
                    );
                }
                content = content.child(list);
                if count == 0 {
                    content = content.child(caption("没有匹配的模型"));
                }
                if count > REMOTE_MODELS_VISIBLE_LIMIT {
                    content =
                        content.child(caption(format!("共 {count} 项，请输入关键词缩小范围")));
                }
            } else {
                content = content.child(caption(r.message).text_color(danger()));
            }
        }
        let count = self.panel.selected.len();
        let add = if count > 0 {
            format!("添加 ({count})")
        } else {
            "添加".into()
        };
        content
            .child(
                row()
                    .justify_between()
                    .child(Self::action_button(
                        "fetch-models",
                        if self.remote_models_fetching {
                            "拉取中…"
                        } else {
                            "拉取列表"
                        },
                        !self.remote_models_fetching,
                        false,
                        cx,
                        |s, _, cx| s.fetch_remote(cx),
                    ))
                    .child(Self::action_button(
                        "confirm-add",
                        &add,
                        true,
                        true,
                        cx,
                        |s, w, cx| s.confirm_add(w, cx),
                    )),
            )
            .into_any_element()
    }

    pub(super) fn model_overlay(
        &mut self,
        w: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let popup = self.panel.popup;
        if popup == Popup::None && !self.panel.saving {
            return None;
        }
        let title = match popup {
            Popup::None => "正在保存…",
            Popup::Add => "添加模型",
            Popup::Current => "当前模型",
            Popup::Providers => "添加服务商",
            Popup::Options => "服务商选项",
            Popup::Delete => "删除服务商？",
            Popup::Clear => "清除密钥？",
            Popup::Leave(_) => "有未保存的更改",
        };
        let mut body = div()
            .id("model-popover")
            .w(px((f32::from(w.viewport_size().width) - 32.).min(364.)))
            .max_h(px(f32::from(w.viewport_size().height) - 44.))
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
            .child(row().child(heading(title)).when(!self.panel.saving, |d| {
                d.child(
                    link("dismiss-model-popup", cx, |s, _, _| s.close_model_popup())
                        .child(icon(UiIcon::Close)),
                )
            }));
        match popup {
            Popup::None => {}
            Popup::Providers => {
                body = body.child(caption("选择预设"));
                let mut list = card();
                let providers = &self.snapshot.model.providers;
                for (i, &(name, url)) in PRESETS
                    .iter()
                    .filter(|(_, url)| {
                        !matches!(*url, MAGPIE_MODEL_URL | OPENCODE_GO_URL)
                            || !providers.iter().any(|p| p.endpoint == *url)
                    })
                    .enumerate()
                {
                    list = list.child(
                        entry(format!("preset-{i}"), cx, move |s, _, _| {
                            s.begin_provider(name, url)
                        })
                        .when(i > 0, |d| d.border_t_1().border_color(divider()))
                        .justify_between()
                        .child(name)
                        .child(icon(UiIcon::ChevronRight)),
                    );
                }
                body = body.child(list).child(
                    link("custom-provider", cx, |s, _, _| s.begin_provider("", ""))
                        .child(icon(UiIcon::Plus))
                        .child("自定义服务商"),
                );
            }
            Popup::Current => {
                for (i, m) in self.snapshot.model.selectable.iter().enumerate() {
                    let id = m.provider_id.clone();
                    let model = m.model_name.clone();
                    body = body.child(
                        entry(format!("pick-model-{i}"), cx, move |s, w, cx| {
                            s.close_model_popup();
                            s.select_model(id.clone(), model.clone(), w, cx);
                        })
                        .child(lines(m.model_name.clone(), m.provider_name.clone()))
                        .when(m.active, |d| d.child(icon(UiIcon::Check)))
                        .tooltip(tooltip_string(m.model_name.clone())),
                    );
                }
            }
            Popup::Add => body = body.child(self.add_content(w, cx)),
            Popup::Options => {
                if self.provider_has_key() {
                    body = body.child(
                        entry("clear-provider-key", cx, |s, _, _| {
                            s.open_model_popup(Popup::Clear)
                        })
                        .child("清除 API Key"),
                    );
                }
                body = body.child(
                    entry("delete-provider", cx, |s, _, _| {
                        s.open_model_popup(Popup::Delete)
                    })
                    .text_color(danger())
                    .child("删除服务商"),
                );
            }
            Popup::Clear | Popup::Delete => {
                let delete = popup == Popup::Delete;
                let name = self
                    .snapshot
                    .model
                    .providers
                    .iter()
                    .find(|p| Some(&p.id) == self.editing_provider_id.as_ref())
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
                body = body
                    .child(caption(if delete {
                        format!("将删除「{name}」及其模型配置，此操作无法撤销。")
                    } else {
                        format!("将清除「{name}」已保存的 API Key，此操作无法撤销。")
                    }))
                    .child(row().justify_end().child(Self::action_button(
                        "confirm-provider-action",
                        if delete {
                            "确认删除"
                        } else {
                            "确认清除"
                        },
                        true,
                        true,
                        cx,
                        move |s, _, cx| {
                            if let Some(id) = s.editing_provider_id.clone() {
                                let result = if delete {
                                    s.runtime.delete_model_provider(id)
                                } else {
                                    s.runtime.clear_provider_key(id)
                                };
                                s.close_model_popup();
                                match result {
                                    Ok(()) => s.panel.saving = true,
                                    Err(e) => s.settings_error = Some(e),
                                }
                                cx.notify();
                            }
                        },
                    )));
            }
            Popup::Leave(exit) => {
                body = body
                    .child(Self::action_button(
                        "keep-editing",
                        "继续编辑",
                        true,
                        false,
                        cx,
                        |s, _, cx| {
                            s.close_model_popup();
                            cx.notify();
                        },
                    ))
                    .child(Self::action_button(
                        "discard-provider",
                        "放弃更改",
                        true,
                        false,
                        cx,
                        move |s, _, cx| {
                            s.leave_provider(exit);
                            cx.notify();
                        },
                    ))
                    .child(Self::action_button(
                        "save-and-leave",
                        "保存并返回",
                        true,
                        true,
                        cx,
                        move |s, _, cx| s.save_provider(Some(exit), cx),
                    ));
            }
        }
        if let Some(e) = self.panel.error.clone() {
            body = body.child(caption(e).text_color(danger()));
        }
        let compact_add = popup == Popup::Add
            && self.remote_models_result.is_none()
            && self.panel.error.is_none()
            && f32::from(w.viewport_size().height) > 560.;
        Some(
            div()
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .when(compact_add, |d| {
                    d.justify_end().items_end().pr(px(18.)).pb(px(80.))
                })
                .occlude()
                .child(
                    div()
                        .absolute()
                        .inset_0()
                        .bg(backdrop_scrim())
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(|s, _, _, cx| {
                                if !s.panel.saving {
                                    s.close_model_popup();
                                    cx.notify();
                                }
                            }),
                        ),
                )
                .child(body)
                .into_any_element(),
        )
    }
}

// Never pass the active provider's credential to a new or changed endpoint.
fn same_endpoint(saved: Option<&str>, draft: &str) -> bool {
    saved.is_some_and(|v| {
        !v.is_empty() && v.trim_end_matches('/') == draft.trim().trim_end_matches('/')
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn magpie_placeholder_is_local_only() {
        assert_eq!(draft_key(MAGPIE_MODEL_URL, "", false), "metis-local-magpie");
        assert_eq!(draft_key(MAGPIE_MODEL_URL, "custom", false), "custom");
        assert_eq!(draft_key(MAGPIE_MODEL_URL, "", true), "");
        assert_eq!(draft_key("http://127.0.0.1:3425/v1/other", "", false), "");
        assert_eq!(draft_key("https://example.test/v1", "", false), "");
    }
    #[test]
    fn credentials_stay_with_the_saved_endpoint() {
        let url = "https://example.test/v1";
        assert!(same_endpoint(Some(url), " https://example.test/v1/ "));
        assert!(!same_endpoint(None, url));
        assert!(!same_endpoint(Some(url), "https://example.test/v2"));
        assert!(!same_endpoint(Some(url), "https://other.test/v1"));
    }
    #[test]
    fn only_visible_fields_accept_input() {
        let mut state = Panel::default();
        assert!(!state.accepts(FieldId::ModelBaseUrl));
        state.detail = true;
        assert!(state.accepts(FieldId::ModelApiKey));
        assert!(!state.accepts(FieldId::ModelName));
        state.popup = Popup::Add;
        assert!(state.accepts(FieldId::ModelName));
        assert!(state.accepts(FieldId::ModelRemoteFilter));
        assert!(!state.accepts(FieldId::ModelApiKey));
        state.popup = Popup::Leave(false);
        assert!(!state.accepts(FieldId::ModelName));
        state.popup = Popup::None;
        state.saving = true;
        assert!(!state.accepts(FieldId::ModelApiKey));
    }
    #[test]
    fn presets_have_distinct_secure_endpoints() {
        let urls: HashSet<_> = PRESETS.iter().map(|(_, url)| url).collect();
        assert_eq!(urls.len(), PRESETS.len());
        assert!(PRESETS.iter().all(|(name, url)| !name.is_empty()
            && (url.starts_with("https://")
                || (*name == "Magpie" && *url == "http://127.0.0.1:3425/v1"))
            && url.ends_with("/v1")));
    }
}
