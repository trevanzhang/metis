//! Metis G5 visual tokens: Obsidian Dark & Ceramic Light dual-theme system.
//!
//! All UI modules read tokens through the active [`ThemePalette`] so toggling
//! between Obsidian Dark, Ceramic Light, and OS-following appearance repaints
//! the entire window coherently without threading palette structs through every
//! helper signature.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

use gpui::{
    AnyView, App, BoxShadow, Font, Hsla, Render, SharedString, Window, WindowAppearance, div, font,
    point, prelude::*, px, rgb, rgba,
};

use crate::settings::ThemePreference;

pub const WINDOW_DEFAULT_WIDTH: f32 = 480.0;
pub const WINDOW_DEFAULT_HEIGHT: f32 = 720.0;
pub const WINDOW_MIN_WIDTH: f32 = 360.0;
pub const WINDOW_MIN_HEIGHT: f32 = 440.0;
pub const WINDOW_RADIUS: f32 = 14.0;

pub const TOP_BAR_HEIGHT: f32 = 46.0;
pub const OUTER_PADDING: f32 = 20.0;
/// Composer sits wider and lower than the message stream (single source of truth).
pub const COMPOSER_OUTER_PADDING: f32 = 10.0;
pub const COMPOSER_BOTTOM_PADDING: f32 = 10.0;
pub const COMPOSER_CAPSULE_PADDING_X: f32 = 14.0;
pub const COMPOSER_CAPSULE_PADDING_TOP: f32 = 12.0;
pub const COMPOSER_CAPSULE_PADDING_BOTTOM: f32 = 10.0;
pub const COMPOSER_CAPSULE_GAP: f32 = 10.0;
pub const COMPOSER_INPUT_MIN_HEIGHT: f32 = 38.0;
pub const INPUT_MAX_LINES: usize = 6;

pub const UI_FONT: &str = "Microsoft YaHei UI";
pub const MONO_FONT: &str = "Consolas";
/// Expressive calligraphic Chinese font for the welcome slogan (built into Windows).
pub const SLOGAN_ZH_FONT: &str = "KaiTi";
/// Graceful italic serif font for the English welcome slogan (built into Windows/macOS).
pub const SLOGAN_EN_FONT: &str = "Georgia";
/// Humanist classical serif font for the Metis title-bar wordmark (built into Windows).
pub const WORDMARK_FONT: &str = "Palatino Linotype";

/// Theme-calibrated opacity for the background Metis fox silhouette watermark.
///
/// The welcome screen renders the silhouette at an atmospheric presence behind
/// the slogan; once a conversation starts, it recedes into a subtle watermark
/// so reading stays unobstructed while screenshots retain the Metis signature.
pub fn watermark_opacity(theme: ResolvedTheme, is_conversation: bool) -> f32 {
    match (theme, is_conversation) {
        (ResolvedTheme::Obsidian, false) => 0.11,
        (ResolvedTheme::Obsidian, true) => 0.042,
        (ResolvedTheme::Ceramic, false) => 0.085,
        (ResolvedTheme::Ceramic, true) => 0.032,
    }
}

/// Concrete rendered theme after resolving [`ThemePreference::System`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ResolvedTheme {
    Obsidian = 0,
    Ceramic = 1,
}

impl ResolvedTheme {
    pub fn is_dark(self) -> bool {
        matches!(self, ResolvedTheme::Obsidian)
    }

    pub fn is_light(self) -> bool {
        matches!(self, ResolvedTheme::Ceramic)
    }

    pub fn from_window_appearance(appearance: WindowAppearance) -> Self {
        match appearance {
            WindowAppearance::Light | WindowAppearance::VibrantLight => ResolvedTheme::Ceramic,
            WindowAppearance::Dark | WindowAppearance::VibrantDark => ResolvedTheme::Obsidian,
        }
    }
}

static ACTIVE_THEME: AtomicU8 = AtomicU8::new(ResolvedTheme::Obsidian as u8);

/// Resolve a persisted preference + OS appearance (plus optional `METIS_THEME`
/// env override used for automated dual-theme visual verification).
pub fn resolve_theme(
    preference: ThemePreference,
    appearance: WindowAppearance,
    env_override: Option<&str>,
) -> ResolvedTheme {
    let effective = env_override
        .and_then(ThemePreference::from_env_override)
        .unwrap_or(preference);
    match effective {
        ThemePreference::Obsidian => ResolvedTheme::Obsidian,
        ThemePreference::Ceramic => ResolvedTheme::Ceramic,
        ThemePreference::System => ResolvedTheme::from_window_appearance(appearance),
    }
}

pub fn set_active_theme(theme: ResolvedTheme) {
    ACTIVE_THEME.store(theme as u8, Ordering::Relaxed);
}

pub fn active_theme() -> ResolvedTheme {
    match ACTIVE_THEME.load(Ordering::Relaxed) {
        1 => ResolvedTheme::Ceramic,
        _ => ResolvedTheme::Obsidian,
    }
}

/// Complete colour palette for one resolved G5 theme.
#[derive(Debug, Clone, Copy)]
pub struct ThemePalette {
    pub canvas: Hsla,
    pub canvas_glow: Hsla,
    pub canvas_transparent: Hsla,
    pub surface: Hsla,
    pub surface_elevated: Hsla,
    pub surface_hover: Hsla,
    pub surface_subtle: Hsla,
    pub border: Hsla,
    pub border_strong: Hsla,
    pub divider: Hsla,
    pub top_highlight: Hsla,
    pub composer_bg: Hsla,
    pub composer_border: Hsla,
    pub composer_focus_border: Hsla,
    pub popup_bg: Hsla,
    pub popup_border: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub text_placeholder: Hsla,
    pub cta_bg: Hsla,
    pub cta_bg_hover: Hsla,
    pub cta_fg: Hsla,
    pub accent: Hsla,
    pub accent_soft: Hsla,
    pub accent_border: Hsla,
    pub user_bubble: Hsla,
    pub user_bubble_border: Hsla,
    pub selection_bg: Hsla,
    pub access_restricted_bg: Hsla,
    pub access_restricted_border: Hsla,
    pub access_restricted_text: Hsla,
    pub access_full_bg: Hsla,
    pub access_full_border: Hsla,
    pub access_full_text: Hsla,
    pub suggestion_bg: Hsla,
    pub suggestion_border: Hsla,
    pub suggestion_hover: Hsla,
    pub warning: Hsla,
    pub warning_bg: Hsla,
    pub danger: Hsla,
    pub danger_fg: Hsla,
    pub success: Hsla,
    pub code_bg: Hsla,
    pub code_header_bg: Hsla,
    pub code_border: Hsla,
    pub code_inline_bg: Hsla,
    pub table_head_bg: Hsla,
    pub table_border: Hsla,
    pub table_stripe_bg: Hsla,
    pub quote_bg: Hsla,
    pub tooltip_bg: Hsla,
    pub tooltip_text: Hsla,
    pub tooltip_border: Hsla,
    pub action_icon: Hsla,
    pub action_hover_bg: Hsla,
    pub action_hover_icon: Hsla,
    pub action_copied: Hsla,
    pub seg_bg: Hsla,
    pub seg_active_bg: Hsla,
    pub tile_bg: Hsla,
    pub tile_border: Hsla,
    pub backdrop_scrim: Hsla,
    pub shadow_color: Hsla,
    pub shadow_soft_color: Hsla,
}

#[inline(never)]
fn c_rgb(hex: u32) -> Hsla {
    rgb(hex).into()
}

#[inline(never)]
fn c_rgba(hex: u32) -> Hsla {
    rgba(hex).into()
}

impl ThemePalette {
    pub fn for_theme(theme: ResolvedTheme) -> Self {
        match theme {
            ResolvedTheme::Obsidian => Self::obsidian(),
            ResolvedTheme::Ceramic => Self::ceramic(),
        }
    }

    pub fn obsidian() -> Self {
        static OBSIDIAN: OnceLock<ThemePalette> = OnceLock::new();
        *OBSIDIAN.get_or_init(|| Self {
            canvas: c_rgb(0x0D0F12),
            canvas_glow: c_rgb(0x141820),
            canvas_transparent: c_rgba(0x0D0F1200),
            surface: c_rgb(0x14171C),
            surface_elevated: c_rgb(0x1A1E25),
            surface_hover: c_rgb(0x21262F),
            surface_subtle: c_rgba(0xFFFFFF09),
            border: c_rgba(0xFFFFFF14),
            border_strong: c_rgba(0xFFFFFF24),
            divider: c_rgba(0xFFFFFF14),
            top_highlight: c_rgba(0xFFFFFF10),
            composer_bg: c_rgb(0x14171C),
            composer_border: c_rgba(0xFFFFFF22),
            composer_focus_border: c_rgba(0xECEEF24C),
            popup_bg: c_rgb(0x161920),
            popup_border: c_rgba(0xFFFFFF22),
            text_primary: c_rgb(0xECEEF2),
            text_secondary: c_rgb(0x98A0AC),
            text_muted: c_rgb(0x646C79),
            text_placeholder: c_rgb(0x6E7685),
            cta_bg: c_rgb(0xECEEF2),
            cta_bg_hover: c_rgb(0xFFFFFF),
            cta_fg: c_rgb(0x111419),
            accent: c_rgb(0xD8DDE6),
            accent_soft: c_rgba(0xECEEF218),
            accent_border: c_rgba(0xECEEF238),
            user_bubble: c_rgb(0x1B1F27),
            user_bubble_border: c_rgba(0xFFFFFF12),
            selection_bg: c_rgba(0x9EB6E648),
            access_restricted_bg: c_rgba(0xFFFFFF0C),
            access_restricted_border: c_rgba(0xFFFFFF16),
            access_restricted_text: c_rgb(0xA3ABB7),
            access_full_bg: c_rgba(0xD99B4E24),
            access_full_border: c_rgba(0xD99B4E5C),
            access_full_text: c_rgb(0xE9BA78),
            suggestion_bg: c_rgb(0x14171C),
            suggestion_border: c_rgba(0xFFFFFF14),
            suggestion_hover: c_rgb(0x1A1E25),
            warning: c_rgb(0xE9BA78),
            warning_bg: c_rgba(0xD99B4E20),
            danger: c_rgb(0xE06C6C),
            danger_fg: c_rgb(0xFFFFFF),
            success: c_rgb(0x4BB782),
            code_bg: c_rgb(0x111419),
            code_header_bg: c_rgb(0x171B22),
            code_border: c_rgba(0xFFFFFF14),
            code_inline_bg: c_rgba(0xFFFFFF13),
            table_head_bg: c_rgb(0x171B22),
            table_border: c_rgba(0xFFFFFF16),
            table_stripe_bg: c_rgba(0xFFFFFF05),
            quote_bg: c_rgba(0xFFFFFF08),
            tooltip_bg: c_rgb(0xECEEF2),
            tooltip_text: c_rgb(0x111419),
            tooltip_border: c_rgb(0xD2D6DF),
            action_icon: c_rgb(0x6E7685),
            action_hover_bg: c_rgb(0x21262F),
            action_hover_icon: c_rgb(0xECEEF2),
            action_copied: c_rgb(0x4BB782),
            seg_bg: c_rgb(0x111419),
            seg_active_bg: c_rgb(0x20252E),
            tile_bg: c_rgb(0x23272F),
            tile_border: c_rgba(0xFFFFFF24),
            backdrop_scrim: c_rgba(0x0000008C),
            shadow_color: c_rgba(0x00000078),
            shadow_soft_color: c_rgba(0x00000052),
        })
    }

    pub fn ceramic() -> Self {
        static CERAMIC: OnceLock<ThemePalette> = OnceLock::new();
        *CERAMIC.get_or_init(|| Self {
            canvas: c_rgb(0xF3F4F6),
            canvas_glow: c_rgb(0xFFFFFF),
            canvas_transparent: c_rgba(0xF3F4F600),
            surface: c_rgb(0xFFFFFF),
            surface_elevated: c_rgb(0xEAECEF),
            surface_hover: c_rgb(0xE3E6EB),
            surface_subtle: c_rgba(0x11141908),
            border: c_rgba(0x11141916),
            border_strong: c_rgba(0x11141926),
            divider: c_rgba(0x11141914),
            top_highlight: c_rgba(0xFFFFFFE6),
            composer_bg: c_rgb(0xFFFFFF),
            composer_border: c_rgba(0x11141922),
            composer_focus_border: c_rgba(0x11141957),
            popup_bg: c_rgb(0xFFFFFF),
            popup_border: c_rgba(0x11141922),
            text_primary: c_rgb(0x111419),
            text_secondary: c_rgb(0x525965),
            text_muted: c_rgb(0x848C99),
            text_placeholder: c_rgb(0x8A92A0),
            cta_bg: c_rgb(0x111419),
            cta_bg_hover: c_rgb(0x252A34),
            cta_fg: c_rgb(0xF6F7F9),
            accent: c_rgb(0x1E242E),
            accent_soft: c_rgba(0x11141912),
            accent_border: c_rgba(0x11141930),
            user_bubble: c_rgb(0xE7E9EE),
            user_bubble_border: c_rgba(0x1114190F),
            selection_bg: c_rgba(0x3B66B838),
            access_restricted_bg: c_rgba(0x1114190C),
            access_restricted_border: c_rgba(0x11141918),
            access_restricted_text: c_rgb(0x4D5562),
            access_full_bg: c_rgba(0xB4690E1A),
            access_full_border: c_rgba(0xB4690E47),
            access_full_text: c_rgb(0x9A5809),
            suggestion_bg: c_rgb(0xFFFFFF),
            suggestion_border: c_rgba(0x11141916),
            suggestion_hover: c_rgb(0xEAECEF),
            warning: c_rgb(0x9A5809),
            warning_bg: c_rgba(0xB4690E16),
            danger: c_rgb(0xC53A3A),
            danger_fg: c_rgb(0xFFFFFF),
            success: c_rgb(0x1D8653),
            code_bg: c_rgb(0xFAFAFB),
            code_header_bg: c_rgb(0xF0F2F5),
            code_border: c_rgba(0x11141916),
            code_inline_bg: c_rgba(0x11141910),
            table_head_bg: c_rgb(0xF5F6F8),
            table_border: c_rgba(0x11141916),
            table_stripe_bg: c_rgba(0x11141905),
            quote_bg: c_rgba(0x11141907),
            tooltip_bg: c_rgb(0x111419),
            tooltip_text: c_rgb(0xF6F7F9),
            tooltip_border: c_rgb(0x282E38),
            action_icon: c_rgb(0x7A8290),
            action_hover_bg: c_rgb(0xE3E6EB),
            action_hover_icon: c_rgb(0x111419),
            action_copied: c_rgb(0x1D8653),
            seg_bg: c_rgb(0xE8EAEE),
            seg_active_bg: c_rgb(0xFFFFFF),
            tile_bg: c_rgb(0xEFEFF1),
            tile_border: c_rgba(0x11141918),
            backdrop_scrim: c_rgba(0x11141942),
            shadow_color: c_rgba(0x11141922),
            shadow_soft_color: c_rgba(0x11141914),
        })
    }
}

pub fn palette() -> ThemePalette {
    ThemePalette::for_theme(active_theme())
}

// ── Active theme colour accessors ───────────────────────────────────────────

pub fn bg_top() -> Hsla {
    palette().canvas
}
pub fn gradient_end() -> Hsla {
    palette().canvas_glow
}
pub fn canvas_transparent() -> Hsla {
    palette().canvas_transparent
}
pub fn border() -> Hsla {
    palette().border
}
pub fn border_strong() -> Hsla {
    palette().border_strong
}
pub fn top_highlight() -> Hsla {
    palette().top_highlight
}
pub fn composer_bg() -> Hsla {
    palette().composer_bg
}
pub fn composer_border() -> Hsla {
    palette().composer_border
}
pub fn composer_focus_border() -> Hsla {
    palette().composer_focus_border
}
pub fn access_restricted_bg() -> Hsla {
    palette().access_restricted_bg
}
pub fn access_restricted_border() -> Hsla {
    palette().access_restricted_border
}
pub fn access_restricted_text() -> Hsla {
    palette().access_restricted_text
}
pub fn access_full_bg() -> Hsla {
    palette().access_full_bg
}
pub fn access_full_border() -> Hsla {
    palette().access_full_border
}
pub fn access_full_text() -> Hsla {
    palette().access_full_text
}
pub fn suggestion_bg() -> Hsla {
    palette().suggestion_bg
}
pub fn suggestion_border() -> Hsla {
    palette().suggestion_border
}
pub fn suggestion_hover() -> Hsla {
    palette().suggestion_hover
}
pub fn surface() -> Hsla {
    palette().surface
}
pub fn surface_hover() -> Hsla {
    palette().surface_hover
}
pub fn surface_raised() -> Hsla {
    palette().surface_elevated
}
pub fn surface_subtle() -> Hsla {
    palette().surface_subtle
}
pub fn popup_bg() -> Hsla {
    palette().popup_bg
}
pub fn popup_border() -> Hsla {
    palette().popup_border
}
pub fn text_primary() -> Hsla {
    palette().text_primary
}
pub fn text_secondary() -> Hsla {
    palette().text_secondary
}
pub fn text_muted() -> Hsla {
    palette().text_muted
}
pub fn text_placeholder() -> Hsla {
    palette().text_placeholder
}
pub fn cta_bg() -> Hsla {
    palette().cta_bg
}
pub fn cta_bg_hover() -> Hsla {
    palette().cta_bg_hover
}
pub fn cta_fg() -> Hsla {
    palette().cta_fg
}
pub fn accent() -> Hsla {
    palette().accent
}
pub fn accent_soft() -> Hsla {
    palette().accent_soft
}
pub fn accent_border() -> Hsla {
    palette().accent_border
}
pub fn user_bubble() -> Hsla {
    palette().user_bubble
}
pub fn user_bubble_border() -> Hsla {
    palette().user_bubble_border
}
pub fn selection_bg() -> Hsla {
    palette().selection_bg
}
pub fn warning() -> Hsla {
    palette().warning
}
pub fn warning_bg() -> Hsla {
    palette().warning_bg
}
pub fn danger() -> Hsla {
    palette().danger
}
pub fn danger_fg() -> Hsla {
    palette().danger_fg
}
pub fn success() -> Hsla {
    palette().success
}
pub fn code_bg() -> Hsla {
    palette().code_bg
}
pub fn code_header_bg() -> Hsla {
    palette().code_header_bg
}
pub fn code_border() -> Hsla {
    palette().code_border
}
pub fn code_inline_bg() -> Hsla {
    palette().code_inline_bg
}
pub fn table_head_bg() -> Hsla {
    palette().table_head_bg
}
pub fn table_border() -> Hsla {
    palette().table_border
}
pub fn table_stripe_bg() -> Hsla {
    palette().table_stripe_bg
}
pub fn quote_bg() -> Hsla {
    palette().quote_bg
}
pub fn divider() -> Hsla {
    palette().divider
}
pub fn tooltip_bg() -> Hsla {
    palette().tooltip_bg
}
pub fn tooltip_text() -> Hsla {
    palette().tooltip_text
}
pub fn tooltip_border() -> Hsla {
    palette().tooltip_border
}
pub fn action_icon() -> Hsla {
    palette().action_icon
}
pub fn action_hover_bg() -> Hsla {
    palette().action_hover_bg
}
pub fn action_hover_icon() -> Hsla {
    palette().action_hover_icon
}
pub fn action_copied() -> Hsla {
    palette().action_copied
}
pub fn seg_bg() -> Hsla {
    palette().seg_bg
}
pub fn seg_active_bg() -> Hsla {
    palette().seg_active_bg
}
pub fn tile_bg() -> Hsla {
    palette().tile_bg
}
pub fn tile_border() -> Hsla {
    palette().tile_border
}
pub fn backdrop_scrim() -> Hsla {
    palette().backdrop_scrim
}

// ── Elevation shadow presets ────────────────────────────────────────────────

pub fn shadow_composer() -> Vec<BoxShadow> {
    let p = palette();
    vec![BoxShadow {
        color: p.shadow_soft_color,
        blur_radius: px(22.0),
        spread_radius: px(0.0),
        offset: point(px(0.0), px(8.0)),
    }]
}

pub fn shadow_float() -> Vec<BoxShadow> {
    let p = palette();
    vec![BoxShadow {
        color: p.shadow_soft_color,
        blur_radius: px(14.0),
        spread_radius: px(0.0),
        offset: point(px(0.0), px(4.0)),
    }]
}

pub fn shadow_popup() -> Vec<BoxShadow> {
    let p = palette();
    vec![BoxShadow {
        color: p.shadow_color,
        blur_radius: px(24.0),
        spread_radius: px(0.0),
        offset: point(px(0.0), px(8.0)),
    }]
}

pub fn ui_font() -> Font {
    font(UI_FONT)
}
pub fn ui_font_bold() -> Font {
    font(UI_FONT).bold()
}
pub fn ui_font_semibold() -> Font {
    let mut face = font(UI_FONT);
    face.weight = gpui::FontWeight::SEMIBOLD;
    face
}
pub fn mono_font() -> Font {
    font(MONO_FONT)
}

/// Small tooltip view used by top-bar and message action buttons.
pub struct TooltipView {
    pub text: SharedString,
}

impl Render for TooltipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(10.0))
            .py(px(5.0))
            .rounded(px(8.0))
            .bg(tooltip_bg())
            .border_1()
            .border_color(tooltip_border())
            .shadow(shadow_float())
            .text_size(px(12.0))
            .text_color(tooltip_text())
            .font_family(UI_FONT)
            .child(self.text.clone())
    }
}

/// Build a GPUI tooltip closure for a static label.
pub fn tooltip(text: &'static str) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |_window, cx| cx.new(|_| TooltipView { text: text.into() }).into()
}

/// Build a GPUI tooltip closure for dynamic text.
pub fn tooltip_string(
    text: impl Into<SharedString>,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let text: SharedString = text.into();
    move |_window, cx| cx.new(|_| TooltipView { text: text.clone() }).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Rgba, WindowAppearance};

    fn relative_luminance(color: Hsla) -> f32 {
        let rgba = Rgba::from(color);
        let channel = |value: f32| {
            if value <= 0.039_28 {
                value / 12.92
            } else {
                ((value + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * channel(rgba.r) + 0.7152 * channel(rgba.g) + 0.0722 * channel(rgba.b)
    }

    fn contrast_ratio(foreground: Hsla, background: Hsla) -> f32 {
        let a = relative_luminance(foreground);
        let b = relative_luminance(background);
        let (lighter, darker) = if a >= b { (a, b) } else { (b, a) };
        (lighter + 0.05) / (darker + 0.05)
    }

    fn assert_aaa(label: &str, foreground: Hsla, background: Hsla) {
        let ratio = contrast_ratio(foreground, background);
        assert!(
            ratio >= 7.0,
            "{label} contrast {ratio:.2}:1 is below WCAG AAA 7.0:1"
        );
    }

    #[test]
    fn resolve_theme_maps_system_appearances() {
        assert_eq!(
            resolve_theme(ThemePreference::System, WindowAppearance::Light, None),
            ResolvedTheme::Ceramic
        );
        assert_eq!(
            resolve_theme(ThemePreference::System, WindowAppearance::Dark, None),
            ResolvedTheme::Obsidian
        );
        assert_eq!(
            resolve_theme(
                ThemePreference::System,
                WindowAppearance::VibrantLight,
                None
            ),
            ResolvedTheme::Ceramic
        );
        assert_eq!(
            resolve_theme(ThemePreference::System, WindowAppearance::VibrantDark, None),
            ResolvedTheme::Obsidian
        );
        assert!(ResolvedTheme::Obsidian.is_dark());
        assert!(!ResolvedTheme::Obsidian.is_light());
        assert!(ResolvedTheme::Ceramic.is_light());
        assert!(!ResolvedTheme::Ceramic.is_dark());
    }

    #[test]
    fn resolve_theme_respects_explicit_preferences() {
        assert_eq!(
            resolve_theme(ThemePreference::Obsidian, WindowAppearance::Light, None),
            ResolvedTheme::Obsidian
        );
        assert_eq!(
            resolve_theme(ThemePreference::Ceramic, WindowAppearance::Dark, None),
            ResolvedTheme::Ceramic
        );
    }

    #[test]
    fn resolve_theme_env_override_takes_precedence() {
        // METIS_THEME wins over both the persisted preference and OS appearance.
        for raw in ["obsidian", "dark", "DARK", " Obsidian "] {
            assert_eq!(
                resolve_theme(ThemePreference::Ceramic, WindowAppearance::Light, Some(raw)),
                ResolvedTheme::Obsidian,
                "override {raw:?}"
            );
        }
        for raw in ["ceramic", "light", "Light", " CERAMIC "] {
            assert_eq!(
                resolve_theme(ThemePreference::Obsidian, WindowAppearance::Dark, Some(raw)),
                ResolvedTheme::Ceramic,
                "override {raw:?}"
            );
        }
        assert_eq!(
            resolve_theme(
                ThemePreference::Obsidian,
                WindowAppearance::Dark,
                Some("system")
            ),
            ResolvedTheme::Obsidian
        );
        assert_eq!(
            resolve_theme(
                ThemePreference::Obsidian,
                WindowAppearance::Light,
                Some("system")
            ),
            ResolvedTheme::Ceramic
        );
        assert_eq!(
            resolve_theme(
                ThemePreference::Ceramic,
                WindowAppearance::Light,
                Some("auto")
            ),
            ResolvedTheme::Ceramic
        );
        // Invalid overrides fall back to the persisted preference + appearance.
        for raw in ["", "   ", "midnight", "128"] {
            assert_eq!(
                resolve_theme(ThemePreference::Ceramic, WindowAppearance::Dark, Some(raw)),
                ResolvedTheme::Ceramic,
                "invalid override {raw:?} should fall back"
            );
            assert_eq!(
                resolve_theme(ThemePreference::System, WindowAppearance::Dark, Some(raw)),
                ResolvedTheme::Obsidian,
                "invalid override {raw:?} should fall back to appearance"
            );
        }
    }

    #[test]
    fn active_theme_and_palette_switch_cleanly() {
        set_active_theme(ResolvedTheme::Obsidian);
        assert_eq!(active_theme(), ResolvedTheme::Obsidian);
        assert_eq!(palette().canvas, ThemePalette::obsidian().canvas);
        assert_eq!(palette().text_primary, rgb(0xECEEF2).into());
        assert_eq!(text_primary(), palette().text_primary);
        assert_eq!(cta_bg(), palette().cta_bg);

        set_active_theme(ResolvedTheme::Ceramic);
        assert_eq!(active_theme(), ResolvedTheme::Ceramic);
        assert_eq!(palette().canvas, ThemePalette::ceramic().canvas);
        assert_eq!(palette().text_primary, rgb(0x111419).into());
        assert_eq!(text_primary(), palette().text_primary);
        assert_eq!(cta_bg(), palette().cta_bg);

        // Leave the process-wide atomic in the default Obsidian state.
        set_active_theme(ResolvedTheme::Obsidian);
        assert_eq!(active_theme(), ResolvedTheme::Obsidian);
    }

    #[test]
    fn g5_palette_tokens_match_approved_hex_values() {
        let obsidian = ThemePalette::obsidian();
        assert_eq!(obsidian.canvas, rgb(0x0D0F12).into());
        assert_eq!(obsidian.canvas_glow, rgb(0x141820).into());
        assert_eq!(obsidian.surface, rgb(0x14171C).into());
        assert_eq!(obsidian.surface_elevated, rgb(0x1A1E25).into());
        assert_eq!(obsidian.surface_hover, rgb(0x21262F).into());
        assert_eq!(obsidian.text_primary, rgb(0xECEEF2).into());
        assert_eq!(obsidian.text_secondary, rgb(0x98A0AC).into());
        assert_eq!(obsidian.text_muted, rgb(0x646C79).into());
        assert_eq!(obsidian.cta_bg, rgb(0xECEEF2).into());
        assert_eq!(obsidian.cta_fg, rgb(0x111419).into());
        assert_eq!(obsidian.composer_focus_border, rgba(0xECEEF24C).into());
        assert_eq!(obsidian.access_full_text, rgb(0xE9BA78).into());
        assert_eq!(obsidian.access_full_bg, rgba(0xD99B4E24).into());
        assert_eq!(obsidian.tooltip_bg, rgb(0xECEEF2).into());
        assert_eq!(obsidian.tooltip_text, rgb(0x111419).into());

        let ceramic = ThemePalette::ceramic();
        assert_eq!(ceramic.canvas, rgb(0xF3F4F6).into());
        assert_eq!(ceramic.canvas_glow, rgb(0xFFFFFF).into());
        assert_eq!(ceramic.surface, rgb(0xFFFFFF).into());
        assert_eq!(ceramic.surface_elevated, rgb(0xEAECEF).into());
        assert_eq!(ceramic.surface_hover, rgb(0xE3E6EB).into());
        assert_eq!(ceramic.text_primary, rgb(0x111419).into());
        assert_eq!(ceramic.text_secondary, rgb(0x525965).into());
        assert_eq!(ceramic.text_muted, rgb(0x848C99).into());
        assert_eq!(ceramic.cta_bg, rgb(0x111419).into());
        assert_eq!(ceramic.cta_fg, rgb(0xF6F7F9).into());
        assert_eq!(ceramic.composer_focus_border, rgba(0x11141957).into());
        assert_eq!(ceramic.access_full_text, rgb(0x9A5809).into());
        assert_eq!(ceramic.access_full_bg, rgba(0xB4690E1A).into());
        assert_eq!(ceramic.tooltip_bg, rgb(0x111419).into());
        assert_eq!(ceramic.tooltip_text, rgb(0xF6F7F9).into());
    }

    #[test]
    fn dual_theme_palettes_meet_wcag_aaa_contrast() {
        for (name, palette) in [
            ("obsidian", ThemePalette::obsidian()),
            ("ceramic", ThemePalette::ceramic()),
        ] {
            assert_aaa(
                &format!("{name} text_primary on canvas"),
                palette.text_primary,
                palette.canvas,
            );
            assert_aaa(
                &format!("{name} cta_fg on cta_bg"),
                palette.cta_fg,
                palette.cta_bg,
            );
            assert_aaa(
                &format!("{name} tooltip_text on tooltip_bg"),
                palette.tooltip_text,
                palette.tooltip_bg,
            );
        }
    }

    #[test]
    fn resolved_theme_mirrors_dark_and_light() {
        let observed = ResolvedTheme::from_window_appearance(WindowAppearance::Dark);
        let inverse = ResolvedTheme::from_window_appearance(WindowAppearance::Light);
        assert_eq!(observed, ResolvedTheme::Obsidian);
        assert_eq!(inverse, ResolvedTheme::Ceramic);
        assert_ne!(observed, inverse);
    }

    #[test]
    fn watermark_opacity_recedes_from_welcome_to_conversation() {
        for theme in [ResolvedTheme::Obsidian, ResolvedTheme::Ceramic] {
            let welcome = watermark_opacity(theme, false);
            let conversation = watermark_opacity(theme, true);
            assert!(conversation > 0.0 && conversation < welcome);
            assert!(welcome < 0.2);
        }
    }
}
