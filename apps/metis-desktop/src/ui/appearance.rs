//! Metis G5 appearance primitives: theme selector options and grouped
//! macOS/Linear-style settings rows.
//!
//! Kept as a focused helper module so `ui/mod.rs` stays readable while the
//! visual appearance settings share one source of truth for labels, swatches
//! and selection state.

use gpui::prelude::*;
use gpui::{AnyElement, ClickEvent, Context, Div, SharedString, Window, div, px};

use crate::settings::ThemePreference;

use super::settings_ui;
use super::theme;
use super::theme::ResolvedTheme;

/// Compact colour dot rendered beside each theme option label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeSwatch {
    /// Half ceramic / half obsidian circle for OS-following mode.
    Split,
    /// Ceramic canvas colour dot.
    Ceramic,
    /// Obsidian canvas colour dot.
    Obsidian,
}

/// Static display metadata for one selectable theme option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemeOptionMeta {
    pub preference: ThemePreference,
    pub label: &'static str,
    pub hint: &'static str,
    pub swatch: ThemeSwatch,
}

/// Options in the exact order shown in the design prototype.
pub fn theme_options() -> [ThemeOptionMeta; 3] {
    [
        ThemeOptionMeta {
            preference: ThemePreference::System,
            label: ThemePreference::System.label(),
            hint: "自动跟随 Windows 深色或浅色外观",
            swatch: ThemeSwatch::Split,
        },
        ThemeOptionMeta {
            preference: ThemePreference::Ceramic,
            label: ThemePreference::Ceramic.label(),
            hint: "釉面银白陶瓷 · 浅色主题",
            swatch: ThemeSwatch::Ceramic,
        },
        ThemeOptionMeta {
            preference: ThemePreference::Obsidian,
            label: ThemePreference::Obsidian.label(),
            hint: "石墨黑曜石 · 深色主题",
            swatch: ThemeSwatch::Obsidian,
        },
    ]
}

/// Explicit target preference for the titlebar quick theme toggle: switches to
/// the opposite of the currently rendered theme (including when following OS).
pub fn titlebar_theme_target(resolved: ResolvedTheme) -> ThemePreference {
    match resolved {
        ResolvedTheme::Obsidian => ThemePreference::Ceramic,
        ResolvedTheme::Ceramic => ThemePreference::Obsidian,
    }
}

fn preference_key(preference: ThemePreference) -> &'static str {
    match preference {
        ThemePreference::System => "system",
        ThemePreference::Ceramic => "ceramic",
        ThemePreference::Obsidian => "obsidian",
    }
}

fn render_swatch(swatch: ThemeSwatch) -> AnyElement {
    let ceramic_canvas = theme::ThemePalette::ceramic().canvas;
    let obsidian_canvas = theme::ThemePalette::obsidian().canvas;
    let base = div()
        .flex_none()
        .size(px(14.0))
        .border_1()
        .border_color(theme::border_strong());
    match swatch {
        ThemeSwatch::Split => base
            .rounded_full()
            .bg(ceramic_canvas)
            .flex()
            .justify_end()
            .child(
                div()
                    .w(px(6.0))
                    .h(px(12.0))
                    .overflow_hidden()
                    .flex_none()
                    .relative()
                    .child(
                        div()
                            .absolute()
                            .right(px(0.0))
                            .top(px(0.0))
                            .size(px(12.0))
                            .rounded_full()
                            .bg(obsidian_canvas),
                    ),
            )
            .into_any_element(),
        ThemeSwatch::Ceramic => base.rounded_full().bg(ceramic_canvas).into_any_element(),
        ThemeSwatch::Obsidian => base.rounded_full().bg(obsidian_canvas).into_any_element(),
    }
}

/// Render the three equal-width, 40px-high G5 theme options with a compact
/// colour dot, label and thin selection outline.
pub fn render_theme_selector<V: 'static>(
    selected: ThemePreference,
    cx: &mut Context<V>,
    on_select: impl Fn(&mut V, ThemePreference, &mut Window, &mut Context<V>) + Clone + 'static,
) -> AnyElement {
    let mut cards: Vec<AnyElement> = Vec::new();
    for meta in theme_options() {
        let preference = meta.preference;
        let is_selected = preference == selected;
        let on_select = on_select.clone();
        let listener = cx.listener(
            move |this: &mut V, _event: &ClickEvent, window: &mut Window, cx: &mut Context<V>| {
                on_select(this, preference, window, cx);
            },
        );
        cards.push(
            div()
                .id(SharedString::from(format!(
                    "theme-card-{}",
                    preference_key(preference)
                )))
                .flex_1()
                .min_w(px(0.0))
                .h(px(40.0))
                .flex()
                .flex_row()
                .items_center()
                .justify_center()
                .gap(px(6.0))
                .px(px(4.0))
                .rounded(px(9.0))
                .bg(theme::surface())
                .border_1()
                .border_color(if is_selected {
                    theme::cta_bg()
                } else {
                    theme::border()
                })
                .when(!is_selected, |el| {
                    el.hover(|style| style.border_color(theme::border_strong()))
                })
                .cursor_pointer()
                .tooltip(theme::tooltip(meta.hint))
                .on_click(listener)
                .child(render_swatch(meta.swatch))
                .child(
                    div()
                        .text_size(px(13.0))
                        .whitespace_nowrap()
                        .font_family(theme::UI_FONT)
                        .text_color(if is_selected {
                            theme::text_primary()
                        } else {
                            theme::text_secondary()
                        })
                        .child(meta.label),
                )
                .into_any_element(),
        );
    }
    div()
        .flex()
        .flex_row()
        .gap(px(8.0))
        .w_full()
        .children(cards)
        .into_any_element()
}

/// A grouped settings card with rounded corners and hairline border.
pub fn preference_group(rows: impl IntoIterator<Item = AnyElement>) -> AnyElement {
    settings_ui::card().children(rows).into_any_element()
}

fn row_label(title: SharedString, description: Option<&str>) -> Div {
    let mut main = div()
        .flex()
        .flex_col()
        .gap(px(3.0))
        .flex_1()
        .min_w(px(0.0))
        .child(
            div()
                .text_size(px(13.0))
                .font_family(theme::UI_FONT)
                .text_color(theme::text_primary())
                .truncate()
                .child(title),
        );
    if let Some(description) = description {
        main = main.child(
            div()
                .text_size(px(12.0))
                .font_family(theme::UI_FONT)
                .text_color(theme::text_secondary())
                .child(description.to_string()),
        );
    }
    main
}

fn preference_row_shell(
    title: SharedString,
    description: Option<&str>,
    control: AnyElement,
    has_divider: bool,
) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .w_full()
        .px(px(12.0))
        .py(px(11.0))
        .when(has_divider, |el| {
            el.border_b_1().border_color(theme::divider())
        })
        .child(row_label(title, description))
        .child(div().flex_none().child(control))
}

/// A single settings row: title + optional muted description on the left and
/// a control on the right. Set `has_divider` for every row except the last.
pub fn preference_row(
    title: impl Into<SharedString>,
    description: Option<&str>,
    control: AnyElement,
    has_divider: bool,
) -> AnyElement {
    preference_row_shell(title.into(), description, control, has_divider).into_any_element()
}

/// A whole-row toggle: the entire row (including the shared switch) is the
/// single click target, so the action fires exactly once per click.
pub fn preference_toggle_row<V: 'static>(
    id: impl Into<SharedString>,
    title: impl Into<SharedString>,
    description: Option<&str>,
    checked: bool,
    has_divider: bool,
    cx: &mut Context<V>,
    on_toggle: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> AnyElement {
    let listener = cx.listener(
        move |this: &mut V, _event: &ClickEvent, window: &mut Window, cx: &mut Context<V>| {
            on_toggle(this, window, cx);
        },
    );
    preference_row_shell(
        title.into(),
        description,
        settings_ui::toggle_switch(checked),
        has_divider,
    )
    .id(id.into())
    .rounded(px(10.0))
    .cursor_pointer()
    .hover(|style| style.bg(theme::surface_hover()))
    .on_click(listener)
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_options_match_display_metadata() {
        assert_eq!(
            theme_options().map(|option| option.preference),
            [
                ThemePreference::System,
                ThemePreference::Ceramic,
                ThemePreference::Obsidian,
            ]
        );
        let options = theme_options();
        assert_eq!(options[0].label, "跟随系统");
        assert_eq!(options[1].label, "银白陶瓷");
        assert_eq!(options[2].label, "黑曜石");
        for option in options {
            assert_eq!(option.label, option.preference.label());
            assert!(!option.hint.is_empty());
        }
        assert_eq!(options[0].swatch, ThemeSwatch::Split);
        assert_eq!(options[1].swatch, ThemeSwatch::Ceramic);
        assert_eq!(options[2].swatch, ThemeSwatch::Obsidian);
        let ceramic = theme::ThemePalette::ceramic();
        let obsidian = theme::ThemePalette::obsidian();
        assert_eq!(ceramic.canvas, gpui::rgb(0xF3F4F6).into());
        assert_eq!(ceramic.text_primary, gpui::rgb(0x111419).into());
        assert_eq!(obsidian.canvas, gpui::rgb(0x0D0F12).into());
        assert_eq!(obsidian.text_primary, gpui::rgb(0xECEEF2).into());
    }

    #[test]
    fn titlebar_theme_target_inverts_rendered_theme_including_system() {
        use gpui::WindowAppearance;

        assert_eq!(
            titlebar_theme_target(ResolvedTheme::Ceramic),
            ThemePreference::Obsidian
        );
        assert_eq!(
            titlebar_theme_target(ResolvedTheme::Obsidian),
            ThemePreference::Ceramic
        );

        let system_light =
            theme::resolve_theme(ThemePreference::System, WindowAppearance::Light, None);
        let system_dark =
            theme::resolve_theme(ThemePreference::System, WindowAppearance::Dark, None);
        assert_eq!(system_light, ResolvedTheme::Ceramic);
        assert_eq!(system_dark, ResolvedTheme::Obsidian);
        assert_eq!(
            titlebar_theme_target(system_light),
            ThemePreference::Obsidian
        );
        assert_eq!(titlebar_theme_target(system_dark), ThemePreference::Ceramic);
    }
}
