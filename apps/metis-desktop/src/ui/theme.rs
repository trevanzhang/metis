//! Visual tokens from the Phase 1A reference (docs/implementation-plan.md §2).

use gpui::{
    AnyView, App, Font, Hsla, Render, SharedString, Window, div, font, prelude::*, px, rgb, rgba,
};

pub const WINDOW_DEFAULT_WIDTH: f32 = 480.0;
pub const WINDOW_DEFAULT_HEIGHT: f32 = 720.0;
pub const WINDOW_MIN_WIDTH: f32 = 360.0;
pub const WINDOW_MIN_HEIGHT: f32 = 440.0;
pub const WINDOW_RADIUS: f32 = 12.0;

pub const TOP_BAR_HEIGHT: f32 = 44.0;
pub const OUTER_PADDING: f32 = 16.0;
pub const INPUT_MAX_LINES: usize = 6;

pub const UI_FONT: &str = "Microsoft YaHei UI";
pub const MONO_FONT: &str = "Consolas";

/// Root background (solid conversation surface and gradient start).
pub fn bg_top() -> Hsla {
    rgb(0x0E0F13).into()
}
/// Bottom colour of the empty-session full-height gradient.
pub fn gradient_end() -> Hsla {
    rgb(0x131E3E).into()
}
/// Window border, 1 DIP.
pub fn border() -> Hsla {
    rgb(0x2A2D36).into()
}
/// Composer capsule background.
pub fn composer_bg() -> Hsla {
    rgb(0x1B1D23).into()
}
/// Composer capsule border.
pub fn composer_border() -> Hsla {
    rgb(0x2F323C).into()
}
/// Composer capsule focus border.
pub fn composer_focus_border() -> Hsla {
    rgb(0x5272BE).into()
}
/// Access-mode capsule: Restricted (low-saturation gray-blue).
pub fn access_restricted_bg() -> Hsla {
    rgb(0x22252E).into()
}
pub fn access_restricted_border() -> Hsla {
    rgb(0x343948).into()
}
pub fn access_restricted_text() -> Hsla {
    rgb(0xB8C0D0).into()
}
/// Access-mode capsule: FullAccess (amber).
pub fn access_full_bg() -> Hsla {
    rgb(0x2D2418).into()
}
pub fn access_full_border() -> Hsla {
    rgb(0x8F6B32).into()
}
pub fn access_full_text() -> Hsla {
    rgb(0xF3C37A).into()
}
/// Welcome suggestion pill colours.
pub fn suggestion_bg() -> Hsla {
    rgb(0x1B1D24).into()
}
pub fn suggestion_border() -> Hsla {
    rgb(0x2C2F3A).into()
}
pub fn suggestion_hover() -> Hsla {
    rgb(0x252834).into()
}
/// Capsule input background.
pub fn surface() -> Hsla {
    rgb(0x1B1D23).into()
}
pub fn surface_hover() -> Hsla {
    rgb(0x262934).into()
}
pub fn surface_raised() -> Hsla {
    rgb(0x242731).into()
}
pub fn popup_bg() -> Hsla {
    rgb(0x1A1C22).into()
}
pub fn popup_border() -> Hsla {
    rgb(0x2F323C).into()
}
pub fn text_primary() -> Hsla {
    rgb(0xF3F4F6).into()
}
pub fn text_secondary() -> Hsla {
    rgb(0xA7ACB8).into()
}
pub fn text_muted() -> Hsla {
    rgb(0x7B8090).into()
}
pub fn text_placeholder() -> Hsla {
    rgb(0x8A8F9C).into()
}
pub fn accent() -> Hsla {
    rgb(0x5B8CFF).into()
}
pub fn accent_soft() -> Hsla {
    rgba(0x5B8CFF26).into()
}
pub fn accent_border() -> Hsla {
    rgba(0x5B8CFF80).into()
}
pub fn user_bubble() -> Hsla {
    rgb(0x1E212B).into()
}
pub fn user_bubble_border() -> Hsla {
    rgb(0x2D3140).into()
}
pub fn selection_bg() -> Hsla {
    rgba(0x7BA7FF55).into()
}
pub fn warning() -> Hsla {
    rgb(0xF0B35B).into()
}
pub fn warning_bg() -> Hsla {
    rgba(0xF0B35B1F).into()
}
pub fn danger() -> Hsla {
    rgb(0xF07171).into()
}
pub fn code_bg() -> Hsla {
    rgb(0x15171B).into()
}
pub fn code_header_bg() -> Hsla {
    rgb(0x1E2129).into()
}
pub fn code_inline_bg() -> Hsla {
    rgba(0xFFFFFF14).into()
}
pub fn divider() -> Hsla {
    rgba(0xFFFFFF14).into()
}

pub fn ui_font() -> Font {
    font(UI_FONT)
}
pub fn ui_font_bold() -> Font {
    font(UI_FONT).bold()
}
pub fn mono_font() -> Font {
    font(MONO_FONT)
}

/// Light, high-contrast tooltip surface (readable against the dark window).
pub fn tooltip_bg() -> Hsla {
    rgb(0xECEEF2).into()
}
/// Tooltip text colour (dark ink on the light tooltip bubble).
pub fn tooltip_text() -> Hsla {
    rgb(0x16181D).into()
}
/// Soft 1 DIP outline around the light tooltip bubble.
pub fn tooltip_border() -> Hsla {
    rgb(0xD2D6DF).into()
}
/// Message action icon resting colour.
pub fn action_icon() -> Hsla {
    rgb(0x8B92A5).into()
}
/// Message action icon hover disc.
pub fn action_hover_bg() -> Hsla {
    rgb(0x2A2D38).into()
}
/// Message action icon colour while its button is hovered.
pub fn action_hover_icon() -> Hsla {
    rgb(0xF2F3F5).into()
}
/// Short-lived success feedback (copied check mark).
pub fn action_copied() -> Hsla {
    rgb(0x5ED08E).into()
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
