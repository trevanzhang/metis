//! Message-level interaction helpers: local timestamps, crisp vector icons
//! and the restrained hover action bar under each message.
//!
//! Icons are painted as tessellated vector paths with [`gpui::PathBuilder`]
//! instead of text glyphs, so they are sharp at any DPI and can never render
//! as missing-glyph boxes under `Microsoft YaHei UI` on Windows.

use chrono::{DateTime, Datelike, FixedOffset, Local, Timelike, Utc};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Hsla, Path, PathBuilder, Pixels, Point, SharedString,
    Window, canvas, div, point, prelude::*, px,
};

use super::theme::{
    UI_FONT, action_copied, action_hover_bg, action_hover_icon, action_icon, text_muted, tooltip,
};
use crate::state::CopyTarget;

/// Format a message timestamp relative to the current local time.
///
/// Same day: `8:41` / `0:49` / `14:05` (hour without a leading zero).
/// Yesterday: `昨天 23:12`.
/// Earlier this year: `12-30 23:12`.
/// Previous years: `2025-12-30 23:12`.
pub fn format_message_timestamp(created_at: DateTime<Utc>, now_local: DateTime<Local>) -> String {
    format_message_timestamp_in_offset(created_at, now_local.fixed_offset())
}

/// Testable variant of [`format_message_timestamp`] with an injectable local
/// timezone offset.
pub fn format_message_timestamp_in_offset(
    created_at: DateTime<Utc>,
    now_local: DateTime<FixedOffset>,
) -> String {
    let created = created_at.with_timezone(now_local.offset());
    let time = format!("{}:{:02}", created.hour(), created.minute());
    let created_date = created.date_naive();
    let today = now_local.date_naive();

    if created_date == today {
        return time;
    }
    if Some(created_date) == today.pred_opt() {
        return format!("昨天 {time}");
    }
    if created.year() == now_local.year() {
        return format!("{}-{} {}", created.month(), created.day(), time);
    }
    format!(
        "{}-{}-{} {}",
        created.year(),
        created.month(),
        created.day(),
        time
    )
}

/// Extract a concise domain (host without scheme, userinfo, port, path) from a
/// source URL for the compact source list.
pub fn url_domain(url: &str) -> String {
    let trimmed = url.trim();
    let without_scheme = trimmed
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(trimmed);
    let authority = without_scheme
        .split(['/', '?', '#'])
        .next()
        .unwrap_or_default();
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    host_port.split(':').next().unwrap_or(host_port).to_string()
}

/// Monochrome vector icons drawn by the message action buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IconKind {
    Regenerate,
    Copy,
    Edit,
    Check,
    ArrowUp,
}

/// Build the vector path for one icon, centered in the given button bounds.
pub fn build_icon_path(kind: IconKind, bounds: Bounds<Pixels>) -> Option<Path<Pixels>> {
    let center = bounds.center();
    let origin = point(center.x - px(8.0), center.y - px(8.0));
    let at = |x: f32, y: f32| point(origin.x + px(x), origin.y + px(y));
    let mut builder = PathBuilder::stroke(px(1.5));

    match kind {
        IconKind::ArrowUp => {
            builder.move_to(at(8.0, 12.5));
            builder.line_to(at(8.0, 3.8));
            builder.move_to(at(4.3, 7.3));
            builder.line_to(at(8.0, 3.6));
            builder.line_to(at(11.7, 7.3));
        }
        IconKind::Check => {
            builder.move_to(at(3.3, 8.3));
            builder.line_to(at(6.4, 11.4));
            builder.line_to(at(12.7, 4.7));
        }
        IconKind::Copy => {
            push_rounded_rect(&mut builder, &at, 5.5, 5.5, 13.0, 13.5, 1.6);
            builder.move_to(at(3.5, 10.5));
            builder.line_to(at(3.1, 10.5));
            builder.curve_to(at(2.0, 9.4), at(2.0, 10.5));
            builder.line_to(at(2.0, 3.1));
            builder.curve_to(at(3.1, 2.0), at(2.0, 2.0));
            builder.line_to(at(8.4, 2.0));
            builder.curve_to(at(9.5, 3.1), at(9.5, 2.0));
            builder.line_to(at(9.5, 3.5));
        }
        IconKind::Edit => {
            builder.move_to(at(11.0, 2.5));
            builder.line_to(at(13.5, 5.0));
            builder.line_to(at(6.0, 12.5));
            builder.line_to(at(2.55, 13.45));
            builder.line_to(at(3.5, 10.0));
            builder.close();
            builder.move_to(at(3.5, 10.0));
            builder.line_to(at(6.0, 12.5));
        }
        IconKind::Regenerate => {
            // Clockwise circular arrow with a small gap at the upper right.
            builder.move_to(at(13.0, 8.0));
            builder.arc_to(point(px(5.0), px(5.0)), px(0.0), true, true, at(11.7, 4.6));
            builder.move_to(at(13.0, 3.0));
            builder.line_to(at(13.0, 5.5));
            builder.line_to(at(10.5, 5.5));
        }
    }

    builder.build().ok()
}

fn push_rounded_rect(
    builder: &mut PathBuilder,
    at: &impl Fn(f32, f32) -> Point<Pixels>,
    x0: f32,
    y0: f32,
    x1: f32,
    y1: f32,
    radius: f32,
) {
    builder.move_to(at(x0 + radius, y0));
    builder.line_to(at(x1 - radius, y0));
    builder.curve_to(at(x1, y0 + radius), at(x1, y0));
    builder.line_to(at(x1, y1 - radius));
    builder.curve_to(at(x1 - radius, y1), at(x1, y1));
    builder.line_to(at(x0 + radius, y1));
    builder.curve_to(at(x0, y1 - radius), at(x0, y1));
    builder.line_to(at(x0, y0 + radius));
    builder.curve_to(at(x0 + radius, y0), at(x0, y0));
    builder.close();
}

/// Paint one icon inside `bounds` using `color`.
pub fn paint_icon(kind: IconKind, bounds: Bounds<Pixels>, color: Hsla, window: &mut Window) {
    if let Some(path) = build_icon_path(kind, bounds) {
        window.paint_path(path, color);
    }
}

/// Circular 26x26 icon button with a transparent resting state, dual-theme
/// hover disc, symmetrically brightened/inverted icon on hover, and tooltip.
pub fn icon_button(
    id: SharedString,
    icon: IconKind,
    tooltip_text: &'static str,
    copied: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .flex_none()
        .flex()
        .items_center()
        .justify_center()
        .size(px(26.0))
        .rounded_full()
        .cursor_pointer()
        .hover(|style| style.bg(action_hover_bg()))
        .tooltip(tooltip(tooltip_text))
        .on_click(on_click)
        .child(
            canvas(
                |_bounds, _window, _cx| {},
                move |bounds, _state, window, _cx| {
                    // Resolve palette tokens per paint so a live theme switch
                    // repaints the icon with the correct contrast immediately.
                    let hovered = bounds.contains(&window.mouse_position());
                    let color = match (copied, hovered) {
                        (true, _) => action_copied(),
                        (false, true) => action_hover_icon(),
                        (false, false) => action_icon(),
                    };
                    paint_icon(icon, bounds, color, window);
                },
            )
            .size(px(26.0)),
        )
        .into_any_element()
}

/// Hover-revealed local timestamp. Keeps its layout slot at all times so
/// showing it never shifts the action bar; opacity is driven by the owning
/// message group (`group_hover`).
pub fn hover_timestamp(group_name: SharedString, timestamp: String, ml_auto: bool) -> AnyElement {
    let mut el = div()
        .flex_none()
        .text_size(px(11.5))
        .font_family(UI_FONT)
        .text_color(text_muted())
        .opacity(0.0)
        .group_hover(group_name, |style| style.opacity(1.0))
        .child(timestamp);
    if ml_auto {
        el = el.ml_auto();
    }
    el.into_any_element()
}

/// Label for the sources summary capsule, e.g. `来源 · 2`.
pub fn sources_capsule_label(count: usize) -> String {
    format!("来源 · {count}")
}

/// Tooltip for a copy button, switching to the short feedback label while the
/// copied state is active.
pub fn copy_tooltip(copied: bool, target: CopyTarget) -> &'static str {
    if copied {
        return "已复制";
    }
    match target {
        CopyTarget::Answer => "复制回答",
        CopyTarget::Question => "复制提问",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use gpui::{Bounds, point, px, size};

    fn offset_east8() -> FixedOffset {
        FixedOffset::east_opt(8 * 3600).expect("valid offset")
    }

    fn local_at(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<FixedOffset> {
        offset_east8()
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .expect("valid local time")
    }

    #[test]
    fn timestamp_same_day_keeps_hour_without_leading_zero() {
        let now = local_at(2026, 12, 31, 14, 5);
        // 2026-12-31 08:41 at UTC+8.
        let created = Utc.with_ymd_and_hms(2026, 12, 31, 0, 41, 0).unwrap();
        assert_eq!(format_message_timestamp_in_offset(created, now), "8:41");

        let created = Utc.with_ymd_and_hms(2026, 12, 30, 16, 49, 0).unwrap();
        assert_eq!(format_message_timestamp_in_offset(created, now), "0:49");

        let created = Utc.with_ymd_and_hms(2026, 12, 31, 6, 5, 0).unwrap();
        assert_eq!(format_message_timestamp_in_offset(created, now), "14:05");
    }

    #[test]
    fn timestamp_yesterday_uses_relative_prefix() {
        let now = local_at(2026, 12, 31, 14, 5);
        // 2026-12-30 23:12 at UTC+8.
        let created = Utc.with_ymd_and_hms(2026, 12, 30, 15, 12, 0).unwrap();
        assert_eq!(
            format_message_timestamp_in_offset(created, now),
            "昨天 23:12"
        );

        // Cross-year yesterday still wins over the absolute year format:
        // 2026-01-01 08:00 local, message from 2025-12-31 23:12 local.
        let new_year = local_at(2026, 1, 1, 8, 0);
        let last_night = Utc.with_ymd_and_hms(2025, 12, 31, 15, 12, 0).unwrap();
        assert_eq!(
            format_message_timestamp_in_offset(last_night, new_year),
            "昨天 23:12"
        );
    }

    #[test]
    fn timestamp_same_year_uses_month_day() {
        let now = local_at(2026, 12, 31, 14, 5);
        let created = Utc.with_ymd_and_hms(2026, 12, 28, 15, 12, 0).unwrap();
        assert_eq!(
            format_message_timestamp_in_offset(created, now),
            "12-28 23:12"
        );
    }

    #[test]
    fn timestamp_previous_year_includes_full_year() {
        let now = local_at(2026, 12, 31, 14, 5);
        let created = Utc.with_ymd_and_hms(2025, 12, 28, 15, 12, 0).unwrap();
        assert_eq!(
            format_message_timestamp_in_offset(created, now),
            "2025-12-28 23:12"
        );
    }

    #[test]
    fn url_domain_strips_scheme_path_port_and_userinfo() {
        assert_eq!(url_domain("https://example.com/a/b?c=1"), "example.com");
        assert_eq!(
            url_domain("http://user@docs.example.org:8080/path"),
            "docs.example.org"
        );
        assert_eq!(url_domain("example.net/x"), "example.net");
        assert_eq!(url_domain(""), "");
    }

    #[test]
    fn icon_paths_build_for_every_kind() {
        let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(28.0), px(28.0)));
        for kind in [
            IconKind::Regenerate,
            IconKind::Copy,
            IconKind::Edit,
            IconKind::Check,
            IconKind::ArrowUp,
        ] {
            let path = build_icon_path(kind, bounds);
            assert!(path.is_some(), "icon path should build for {kind:?}");
        }
    }

    #[test]
    fn capsule_label_and_copy_tooltip() {
        assert_eq!(sources_capsule_label(2), "来源 · 2");
        assert_eq!(copy_tooltip(false, CopyTarget::Answer), "复制回答");
        assert_eq!(copy_tooltip(false, CopyTarget::Question), "复制提问");
        assert_eq!(copy_tooltip(true, CopyTarget::Answer), "已复制");
        assert_eq!(copy_tooltip(true, CopyTarget::Question), "已复制");
    }
}
