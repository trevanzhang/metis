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

/// Root background (also the empty top-half colour).
pub fn bg_top() -> Hsla {
    rgb(0x0F0F0F).into()
}
/// Mid-lower gradient start.
pub fn gradient_start() -> Hsla {
    rgb(0x141C36).into()
}
/// Mid-lower gradient end.
pub fn gradient_end() -> Hsla {
    rgb(0x172860).into()
}
/// Window border, 1 DIP.
pub fn border() -> Hsla {
    rgb(0x383838).into()
}
/// Capsule input background.
pub fn surface() -> Hsla {
    rgb(0x1F1F1F).into()
}
pub fn surface_hover() -> Hsla {
    rgb(0x2A2A2A).into()
}
pub fn surface_raised() -> Hsla {
    rgb(0x262628).into()
}
pub fn popup_bg() -> Hsla {
    rgb(0x1B1B1E).into()
}
pub fn popup_border() -> Hsla {
    rgb(0x3A3A40).into()
}
pub fn text_primary() -> Hsla {
    rgb(0xF2F3F5).into()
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
    rgb(0x7BA7FF).into()
}
pub fn accent_soft() -> Hsla {
    rgba(0x7BA7FF26).into()
}
pub fn accent_border() -> Hsla {
    rgba(0x7BA7FF80).into()
}
pub fn user_bubble() -> Hsla {
    rgba(0xFFFFFF0D).into()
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
    rgb(0x16171B).into()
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

/// Small tooltip view used by top-bar buttons.
pub struct TooltipView {
    pub text: SharedString,
}

impl Render for TooltipView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .px(px(8.0))
            .py(px(5.0))
            .rounded(px(6.0))
            .bg(rgb(0x2B2B30))
            .border_1()
            .border_color(rgb(0x4A4A52))
            .text_size(px(12.0))
            .text_color(text_primary())
            .font_family(UI_FONT)
            .child(self.text.clone())
    }
}

/// Build a GPUI tooltip closure for a static label.
pub fn tooltip(text: &'static str) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |_window, cx| cx.new(|_| TooltipView { text: text.into() }).into()
}
