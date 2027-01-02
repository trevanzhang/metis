//! Shared pure-visual helpers for the unified settings pages.
//!
//! Extracted from the model settings home/detail so General, Memory & Skills
//! and MCP share the same card, row, typography, button and scroll tokens
//! without changing model settings behaviour.

use gpui::{
    AnyElement, ClickEvent, Context, Div, SharedString, Stateful, Window, div, prelude::*, px,
};

use super::theme::{
    UI_FONT, accent, accent_border, accent_soft, border, cta_bg, cta_bg_hover, cta_fg, danger,
    divider, surface, surface_hover, surface_raised, text_muted, text_primary, text_secondary,
    ui_font_semibold, warning,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum NoticeTone {
    Info,
    Error,
    Warning,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ButtonTone {
    Primary,
    Secondary,
    Danger,
    Selected,
}

pub(super) fn row() -> Div {
    div().flex().items_center().gap(px(8.)).w_full().flex_none()
}

pub(super) fn card() -> Div {
    div()
        .flex()
        .flex_col()
        .flex_none()
        .w_full()
        .bg(surface())
        .border_1()
        .border_color(border())
        .rounded(px(11.))
        .overflow_hidden()
}

pub(super) fn heading(label: impl Into<String>) -> Div {
    div()
        .flex_1()
        .font(ui_font_semibold())
        .text_size(px(14.))
        .child(label.into())
}

/// Shared 30x18 sliding switch: accent track when on, neutral muted track
/// when off, with a high-contrast circular knob. Purely visual; the enclosing
/// row owns the click so a tap fires exactly once.
pub(super) fn toggle_switch(checked: bool) -> AnyElement {
    let track_color = if checked { accent() } else { text_muted() };
    let knob_color = if checked { cta_fg() } else { surface() };
    div()
        .relative()
        .flex_none()
        .w(px(30.))
        .h(px(18.))
        .rounded_full()
        .bg(track_color)
        .child(
            div()
                .absolute()
                .top(px(2.))
                .size(px(14.))
                .rounded_full()
                .bg(knob_color)
                .when(checked, |d| d.right(px(2.)))
                .when(!checked, |d| d.left(px(2.))),
        )
        .into_any_element()
}

pub(super) fn caption(label: impl Into<String>) -> Div {
    div()
        .text_size(px(12.))
        .text_color(text_secondary())
        .child(label.into())
}

pub(super) fn lines(title: String, sub: String) -> Div {
    div()
        .min_w(px(0.))
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(3.))
        .child(div().truncate().child(title))
        .child(caption(sub).truncate())
}

pub(super) fn link_shell(id: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex_none()
        .flex()
        .items_center()
        .gap(px(4.))
        .px(px(5.))
        .py(px(5.))
        .rounded(px(6.))
        .text_size(px(13.))
        .cursor_pointer()
        .hover(|s| s.bg(surface_hover()))
}

pub(super) fn link<V: 'static>(
    id: impl Into<SharedString>,
    cx: &mut Context<V>,
    action: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Stateful<Div> {
    link_shell(id).on_click(cx.listener(move |this, _: &ClickEvent, w, cx| {
        cx.stop_propagation();
        action(this, w, cx);
        cx.notify();
    }))
}

pub(super) fn entry<V: 'static>(
    id: impl Into<SharedString>,
    cx: &mut Context<V>,
    action: impl Fn(&mut V, &mut Window, &mut Context<V>) + 'static,
) -> Stateful<Div> {
    link(id, cx, action)
        .w_full()
        .rounded(px(0.))
        .px(px(12.))
        .py(px(11.))
        .text_size(px(13.))
        .gap(px(8.))
}

pub(super) fn scroll_body(id: impl Into<SharedString>) -> Stateful<Div> {
    div()
        .id(id.into())
        .flex_1()
        .min_h(px(0.))
        .overflow_y_scroll()
        .px(px(16.))
        .py(px(12.))
        .flex()
        .flex_col()
        .gap(px(8.))
        .text_size(px(14.))
}

pub(super) fn footer() -> Div {
    row().border_t_1().border_color(divider()).p(px(14.))
}

pub(super) fn notice_line(label: impl Into<String>, tone: NoticeTone) -> Div {
    let line = div().min_w(px(0.)).text_size(px(12.)).child(label.into());
    match tone {
        NoticeTone::Info => line.text_color(text_secondary()),
        NoticeTone::Error => line.text_color(danger()),
        NoticeTone::Warning => line.text_color(warning()),
    }
}

pub(super) fn action_button_shell(
    id: impl Into<SharedString>,
    label: impl Into<SharedString>,
    enabled: bool,
    tone: ButtonTone,
) -> Stateful<Div> {
    let (border_color, bg, text_color) = if !enabled {
        (border(), surface(), text_muted())
    } else {
        match tone {
            ButtonTone::Primary => (cta_bg(), cta_bg(), cta_fg()),
            ButtonTone::Secondary | ButtonTone::Danger => {
                (border(), surface_raised(), text_primary())
            }
            ButtonTone::Selected => (accent_border(), accent_soft(), accent()),
        }
    };
    let text_color = if enabled && tone == ButtonTone::Danger {
        danger()
    } else {
        text_color
    };
    let mut button = div()
        .id(id.into())
        .flex()
        .items_center()
        .justify_center()
        .flex_none()
        .px(px(11.))
        .py(px(6.))
        .rounded(px(7.))
        .border_1()
        .border_color(border_color)
        .bg(bg)
        .text_size(px(12.))
        .font_family(UI_FONT)
        .text_color(text_color);
    if enabled {
        let (hover_bg, hover_text) = match tone {
            ButtonTone::Primary => (cta_bg_hover(), cta_fg()),
            ButtonTone::Secondary | ButtonTone::Danger => (surface_hover(), text_color),
            ButtonTone::Selected => (surface_hover(), accent()),
        };
        button = button
            .hover(move |style| style.bg(hover_bg).text_color(hover_text))
            .cursor_pointer();
    }
    button.child(label.into())
}
