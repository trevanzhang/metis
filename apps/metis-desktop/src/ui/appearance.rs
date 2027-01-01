//! Metis G5 appearance primitives: theme swatch cards and grouped
//! macOS/Linear-style settings rows.
//!
//! Kept as a focused helper module so `ui/mod.rs` stays readable while the
//! visual appearance settings share one source of truth for labels, swatches
//! and selection state.

use gpui::prelude::*;
use gpui::{AnyElement, ClickEvent, Context, SharedString, Window, div, px, rgb};

use crate::settings::ThemePreference;

use super::theme;
use super::theme::ResolvedTheme;

/// Canonical swatch colours used by the theme selector previews.
pub const CERAMIC_CANVAS: u32 = 0xF3F4F6;
pub const CERAMIC_DOT: u32 = 0x111419;
pub const OBSIDIAN_CANVAS: u32 = 0x0D0F12;
pub const OBSIDIAN_DOT: u32 = 0xECEEF2;

/// Miniature preview swatch rendered inside a theme selector card.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThemeSwatch {
    /// Split light (ceramic) / dark (obsidian) halves for OS-following mode.
    Split,
    /// Ceramic light tile: silver-white canvas with an obsidian dot.
    Ceramic,
    /// Obsidian dark tile: graphite canvas with a silver dot.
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

fn swatch_dot(color: u32) -> AnyElement {
    div()
        .absolute()
        .right(px(7.0))
        .bottom(px(7.0))
        .size(px(11.0))
        .rounded_full()
        .bg(rgb(color))
        .into_any_element()
}

fn render_swatch(swatch: ThemeSwatch) -> AnyElement {
    let base = div()
        .relative()
        .w_full()
        .h(px(44.0))
        .rounded(px(8.0))
        .border_1()
        .border_color(theme::border_strong())
        .overflow_hidden();
    match swatch {
        ThemeSwatch::Split => base
            .flex()
            .flex_row()
            .child(div().flex_1().h_full().bg(rgb(CERAMIC_CANVAS)))
            .child(div().flex_1().h_full().bg(rgb(OBSIDIAN_CANVAS)))
            .into_any_element(),
        ThemeSwatch::Ceramic => base
            .bg(rgb(CERAMIC_CANVAS))
            .child(swatch_dot(CERAMIC_DOT))
            .into_any_element(),
        ThemeSwatch::Obsidian => base
            .bg(rgb(OBSIDIAN_CANVAS))
            .child(swatch_dot(OBSIDIAN_DOT))
            .into_any_element(),
    }
}

/// Render the three side-by-side G5 theme cards with a high-contrast
/// `cta_bg()` selection ring.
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
                .flex()
                .flex_col()
                .gap(px(8.0))
                .p(px(9.0))
                .rounded(px(12.0))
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
                        .text_size(px(12.0))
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
        .gap(px(10.0))
        .w_full()
        .children(cards)
        .into_any_element()
}

/// A grouped settings card with rounded corners and hairline border.
pub fn preference_group(rows: impl IntoIterator<Item = AnyElement>) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .w_full()
        .rounded(px(12.0))
        .bg(theme::surface())
        .border_1()
        .border_color(theme::border())
        .overflow_hidden()
        .children(rows)
        .into_any_element()
}

/// A single settings row: title + optional muted description on the left and
/// a control on the right. Set `has_divider` for every row except the last.
pub fn preference_row(
    title: impl Into<SharedString>,
    description: Option<&str>,
    control: AnyElement,
    has_divider: bool,
) -> AnyElement {
    let title: SharedString = title.into();
    let mut main = div()
        .flex()
        .flex_col()
        .gap(px(2.0))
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
                .text_size(px(11.5))
                .font_family(theme::UI_FONT)
                .text_color(theme::text_muted())
                .truncate()
                .child(description.to_string()),
        );
    }
    div()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(12.0))
        .w_full()
        .px(px(14.0))
        .py(px(12.0))
        .when(has_divider, |el| {
            el.border_b_1().border_color(theme::border())
        })
        .child(main)
        .child(div().flex_none().child(control))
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
        assert_eq!(CERAMIC_CANVAS, 0xF3F4F6);
        assert_eq!(CERAMIC_DOT, 0x111419);
        assert_eq!(OBSIDIAN_CANVAS, 0x0D0F12);
        assert_eq!(OBSIDIAN_DOT, 0xECEEF2);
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
