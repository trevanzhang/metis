//! Quiet colophon popover tucked behind the top-left Metis brand medallion.

use gpui::{
    AnyElement, ClickEvent, Context, MouseButton, MouseDownEvent, TextAlign, Window, canvas, div,
    prelude::*, px,
};

use super::{MetisView, icons, text_layout};
use crate::platform::windows::window::{is_external_url_allowed, open_external_url};
use crate::ui::theme::{
    MONO_FONT, ResolvedTheme, SLOGAN_EN_FONT, SLOGAN_ZH_FONT, UI_FONT, WORDMARK_FONT,
    backdrop_scrim, border, divider, popup_bg, popup_border, shadow_popup, surface_hover,
    surface_subtle, text_muted, text_primary, text_secondary, tooltip, tooltip_string,
};

pub const PRODUCT_NAME: &str = "Metis";
pub const TAGLINE: &str = "a freehand agent";
pub const VERSION_LABEL: &str = concat!("v", env!("CARGO_PKG_VERSION"));
pub const SLOGAN_ZH: &str = "以简驭繁  随心而动";
pub const SLOGAN_EN: &str = "Minimal harness · Practical wisdom";
pub const INTRO_COPY: &str = "墨提斯（Μῆτις），寓意实践智慧与灵活应变。Metis 是一款原生轻量的桌面端 Agent，以 Rust 与 GPUI 构建：薄 Harness、强模型，将自由度交还给思考本身。";
pub const PILLARS: [&str; 3] = ["4 通用原语", "Skills / MCP", "文件优先记忆"];
pub const COLOPHON: &str = "MIT License · Rust + GPUI + yoagent";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AboutLink {
    pub id: &'static str,
    pub label: &'static str,
    pub display: &'static str,
    pub secondary: Option<&'static str>,
    pub url: &'static str,
}

pub const ABOUT_LINKS: [AboutLink; 3] = [
    AboutLink {
        id: "about-link-site",
        label: "项目主页",
        display: "metis.trevan.net",
        secondary: None,
        url: "https://metis.trevan.net",
    },
    AboutLink {
        id: "about-link-repo",
        label: "Git 仓库",
        display: "github.com/trevanzhang/metis",
        secondary: None,
        url: "https://github.com/trevanzhang/metis",
    },
    AboutLink {
        id: "about-link-author",
        label: "作者",
        display: "trevanzhang",
        secondary: Some("trevan.net"),
        url: "https://trevan.net",
    },
];

pub fn about_card_width(viewport_width: f32) -> f32 {
    (viewport_width - 40.0).clamp(300.0, 392.0)
}

/// Width budget for a URL string after reserving space for its row label and icon.
fn about_url_text_budget(card_width: f32, label: &str) -> f32 {
    let cjk_count = label.chars().filter(|c| !c.is_ascii()).count() as f32;
    let ascii_count = label.chars().filter(|c| c.is_ascii()).count() as f32;
    let label_budget = cjk_count * 11.5 + ascii_count * 7.5 + 4.0;
    // band px (48) + inset borders (2) + row px (24) + row gap (10) + icon gap (6) + icon (12).
    (card_width - 48.0 - 2.0 - 24.0 - 10.0 - 6.0 - 12.0 - label_budget).max(60.0)
}

/// Truncate with `…` using measured glyph advances so narrow cards never hard-clip
/// (GPUI's `.truncate()` cache skips re-truncating nowrap text measured under MaxContent).
fn ellipsize_url_to_width(window: &Window, text: &str, budget: f32) -> String {
    let width_of = |s: &str| -> f32 {
        let runs = text_layout::uniform_runs(s, gpui::font(MONO_FONT), text_primary());
        window
            .text_system()
            .shape_text(s.to_string().into(), px(12.0), &runs, None, None)
            .ok()
            .and_then(|mut lines| {
                if lines.is_empty() {
                    None
                } else {
                    Some(lines.remove(0))
                }
            })
            .map(|line| f32::from(line.width()))
            .unwrap_or(0.0)
    };
    if width_of(text) <= budget {
        return text.to_string();
    }
    let boundaries: Vec<usize> = text
        .char_indices()
        .map(|(ix, _)| ix)
        .chain(std::iter::once(text.len()))
        .collect();
    let (mut lo, mut hi) = (0usize, boundaries.len() - 1);
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if width_of(&format!("{}…", &text[..boundaries[mid]])) <= budget {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    format!("{}…", &text[..boundaries[lo]])
}

fn about_watermark_opacity(theme: ResolvedTheme) -> f32 {
    match theme {
        ResolvedTheme::Obsidian => 0.045,
        ResolvedTheme::Ceramic => 0.04,
    }
}

impl MetisView {
    pub(super) fn render_about_overlay(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        if !self.about_open {
            return Vec::new();
        }
        let viewport_width = f32::from(window.viewport_size().width);
        let viewport_height = f32::from(window.viewport_size().height);
        let card_width = about_card_width(viewport_width);
        let max_height = (viewport_height - 32.0).max(240.0);

        let intro_width = (card_width - 48.0).max(120.0);
        let intro_runs =
            text_layout::uniform_runs(INTRO_COPY, gpui::font(UI_FONT), text_secondary());
        let intro_layout = text_layout::layout_text(
            window,
            INTRO_COPY.into(),
            px(12.0),
            &intro_runs,
            px(intro_width),
            px(19.5),
        );
        let intro_height = intro_layout.height;

        let hero = div()
            .w_full()
            .px(px(24.0))
            .pt(px(24.0))
            .pb(px(16.0))
            .flex()
            .flex_col()
            .items_center()
            .child(Self::brand_medallion(self.resolved_theme, 48.0, 30.0, true))
            .child(
                div()
                    .mt(px(12.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_center()
                    .gap(px(8.0))
                    .child(
                        div()
                            .font_family(WORDMARK_FONT)
                            .text_size(px(23.0))
                            .text_color(text_primary())
                            .child(PRODUCT_NAME),
                    )
                    .child(
                        div()
                            .px(px(7.0))
                            .py(px(1.5))
                            .rounded_full()
                            .bg(surface_subtle())
                            .border_1()
                            .border_color(border())
                            .font_family(MONO_FONT)
                            .text_size(px(10.5))
                            .text_color(text_muted())
                            .child(VERSION_LABEL),
                    ),
            )
            .child(
                div()
                    .mt(px(2.0))
                    .font_family(SLOGAN_EN_FONT)
                    .italic()
                    .text_size(px(12.0))
                    .text_color(text_muted())
                    .child(TAGLINE),
            )
            .child(
                div()
                    .mt(px(14.0))
                    .flex()
                    .flex_col()
                    .items_center()
                    .child(
                        div()
                            .font_family(SLOGAN_ZH_FONT)
                            .text_size(px(18.5))
                            .line_height(px(25.0))
                            .text_color(text_primary())
                            .child(SLOGAN_ZH),
                    )
                    .child(
                        div()
                            .mt(px(3.0))
                            .font_family(SLOGAN_EN_FONT)
                            .italic()
                            .text_size(px(11.5))
                            .text_color(text_muted())
                            .child(SLOGAN_EN),
                    ),
            );

        let pillars = div()
            .w_full()
            .pb(px(14.0))
            .flex()
            .flex_row()
            .items_center()
            .justify_center()
            .gap(px(6.0))
            .children(PILLARS.map(|label| {
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(px(8.0))
                    .bg(surface_subtle())
                    .border_1()
                    .border_color(divider())
                    .font_family(UI_FONT)
                    .text_size(px(11.0))
                    .text_color(text_secondary())
                    .whitespace_nowrap()
                    .text_center()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(label)
                    .into_any_element()
            }));

        let essence = div()
            .w_full()
            .px(px(24.0))
            .child(div().w_full().h(px(1.0)).bg(divider()))
            .child(
                div().w_full().py(px(13.0)).child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, (), window, cx| {
                            for entry in &intro_layout.entries {
                                let mut pos = bounds.origin;
                                pos.y += entry.top;
                                let _ = entry.line.paint(
                                    pos,
                                    intro_layout.line_height,
                                    TextAlign::Left,
                                    None,
                                    window,
                                    cx,
                                );
                            }
                        },
                    )
                    .w_full()
                    .h(intro_height),
                ),
            )
            .child(pillars);

        let mut link_rows: Vec<AnyElement> = Vec::with_capacity(ABOUT_LINKS.len());
        for (index, link) in ABOUT_LINKS.into_iter().enumerate() {
            let url = link.url;
            let display: AnyElement = if let Some(secondary) = link.secondary {
                div()
                    .min_w(px(0.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        div()
                            .min_w(px(0.0))
                            .truncate()
                            .font_family(UI_FONT)
                            .text_size(px(12.0))
                            .text_color(text_primary())
                            .child(link.display),
                    )
                    .child(
                        div()
                            .flex_none()
                            .font_family(MONO_FONT)
                            .text_size(px(11.0))
                            .text_color(text_muted())
                            .child(secondary),
                    )
                    .into_any_element()
            } else {
                div()
                    .flex_none()
                    .font_family(MONO_FONT)
                    .text_size(px(12.0))
                    .text_color(text_primary())
                    .child(ellipsize_url_to_width(
                        window,
                        link.display,
                        about_url_text_budget(card_width, link.label),
                    ))
                    .into_any_element()
            };
            link_rows.push(
                div()
                    .id(link.id)
                    .w_full()
                    .h(px(36.0))
                    .px(px(12.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(10.0))
                    .cursor_pointer()
                    .when(index + 1 < ABOUT_LINKS.len(), |el| {
                        el.border_b_1().border_color(divider())
                    })
                    .hover(|s| s.bg(surface_hover()))
                    .active(|s| s.opacity(0.85))
                    .tooltip(tooltip_string(format!("在浏览器中打开 {url}")))
                    .on_click(
                        cx.listener(move |_this, _event: &ClickEvent, _window, _cx| {
                            if is_external_url_allowed(url) {
                                let _ = open_external_url(url);
                            }
                        }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .font_family(UI_FONT)
                            .text_size(px(11.5))
                            .text_color(text_muted())
                            .child(link.label),
                    )
                    .child(
                        div()
                            .min_w(px(0.0))
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(6.0))
                            .child(display)
                            .child(div().flex_none().child(icons::render_ui_icon(
                                icons::UiIcon::ExternalLink,
                                12.0,
                                11.0,
                                text_muted(),
                            ))),
                    )
                    .into_any_element(),
            );
        }

        let links = div().w_full().px(px(24.0)).pb(px(14.0)).child(
            div()
                .rounded(px(12.0))
                .bg(surface_subtle())
                .border_1()
                .border_color(divider())
                .overflow_hidden()
                .flex()
                .flex_col()
                .children(link_rows),
        );

        let footer = div()
            .w_full()
            .px(px(24.0))
            .pb(px(16.0))
            .flex()
            .justify_center()
            .child(
                div()
                    .font_family(MONO_FONT)
                    .text_size(px(10.5))
                    .text_color(text_muted())
                    .child(COLOPHON),
            );

        let body = div()
            .id("about-card-body")
            .w_full()
            .min_h(px(0.0))
            .flex()
            .flex_col()
            .overflow_y_scroll()
            .child(hero)
            .child(essence)
            .child(links)
            .child(footer);

        let card = div()
            .id("about-card")
            .relative()
            .w(px(card_width))
            .max_h(px(max_height))
            .rounded(px(20.0))
            .bg(popup_bg())
            .border_1()
            .border_color(popup_border())
            .shadow(shadow_popup())
            .overflow_hidden()
            .occlude()
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Left,
                |_event: &MouseDownEvent, _window, _cx| {},
            )
            .child(
                div()
                    .absolute()
                    .top(px(-26.0))
                    .right(px(-22.0))
                    .opacity(about_watermark_opacity(self.resolved_theme))
                    .child(Self::render_brand_mark(self.resolved_theme, 168.0)),
            )
            .child(body)
            .child(
                div()
                    .id("about-close")
                    .absolute()
                    .top(px(14.0))
                    .right(px(14.0))
                    .size(px(26.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded_full()
                    .cursor_pointer()
                    .hover(|s| s.bg(surface_hover()))
                    .tooltip(tooltip("关闭（Esc）"))
                    .on_click(cx.listener(|this, _event: &ClickEvent, _window, cx| {
                        this.about_open = false;
                        cx.notify();
                    }))
                    .child(icons::render_hover_ui_icon(
                        icons::UiIcon::Close,
                        26.0,
                        11.5,
                        text_muted(),
                        text_primary(),
                    )),
            );

        vec![
            div()
                .id("about-backdrop")
                .absolute()
                .top(px(0.0))
                .left(px(0.0))
                .right(px(0.0))
                .bottom(px(0.0))
                .bg(backdrop_scrim())
                .occlude()
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _event: &MouseDownEvent, _window, cx| {
                        this.about_open = false;
                        cx.notify();
                    }),
                )
                .into_any_element(),
            div()
                .id("about-overlay")
                .absolute()
                .top(px(0.0))
                .left(px(0.0))
                .right(px(0.0))
                .bottom(px(0.0))
                .flex()
                .items_center()
                .justify_center()
                .child(card)
                .into_any_element(),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_width_clamps_to_editorial_and_compact_bounds() {
        assert_eq!(about_card_width(480.0), 392.0);
        assert_eq!(about_card_width(360.0), 320.0);
        assert_eq!(about_card_width(320.0), 300.0);
        assert_eq!(about_card_width(600.0), 392.0);
    }

    #[test]
    fn metadata_matches_project_and_all_links_are_safe_external_urls() {
        assert_eq!(PRODUCT_NAME, "Metis");
        assert_eq!(TAGLINE, "a freehand agent");
        assert!(VERSION_LABEL.starts_with('v'));
        assert_eq!(VERSION_LABEL, format!("v{}", env!("CARGO_PKG_VERSION")));
        assert_eq!(
            ABOUT_LINKS.map(|link| link.id),
            ["about-link-site", "about-link-repo", "about-link-author"]
        );
        for link in ABOUT_LINKS {
            assert!(
                is_external_url_allowed(link.url),
                "url rejected: {}",
                link.url
            );
        }
        assert_eq!(about_watermark_opacity(ResolvedTheme::Obsidian), 0.045);
        assert_eq!(about_watermark_opacity(ResolvedTheme::Ceramic), 0.04);
    }
}
