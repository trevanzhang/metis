//! Monochrome vector icon set rendered with GPUI [`PathBuilder`].
//!
//! Using tessellated vector strokes guarantees crisp rendering at any Windows
//! DPI scale and avoids missing-glyph tofu boxes under system UI fonts.

use gpui::prelude::*;
use gpui::{AnyElement, Bounds, Hsla, Path, PathBuilder, Pixels, Point, Window, canvas, point, px};

/// Unified 1.5px stroke icon vocabulary for the Metis G5 chrome and controls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiIcon {
    Plus,
    Pin,
    PinFilled,
    More,
    Minimize,
    Back,
    ArrowUp,
    ArrowDown,
    Lock,
    Unlock,
    Shield,
    ShieldAlert,
    Folder,
    Document,
    ChevronDown,
    ChevronRight,
    Check,
    Copy,
    Edit,
    Regenerate,
    Close,
    StopSquare,
    Eye,
    EyeOff,
    Sun,
    Moon,
    Settings,
    ExternalLink,
}

/// Build a scaled vector path centered within `bounds` using a 16×16 logical viewbox.
pub fn build_ui_icon_path(
    kind: UiIcon,
    bounds: Bounds<Pixels>,
    icon_size: f32,
) -> Option<Path<Pixels>> {
    let center = bounds.center();
    let half = icon_size * 0.5;
    let scale = icon_size / 16.0;
    let ox = f32::from(center.x) - half;
    let oy = f32::from(center.y) - half;
    let at = |x: f32, y: f32| point(px(ox + x * scale), px(oy + y * scale));
    let stroke = (1.5 * scale).max(1.25);

    match kind {
        UiIcon::StopSquare => {
            let mut b = PathBuilder::fill();
            push_rounded_rect(&mut b, &at, 4.1, 4.1, 11.9, 11.9, 2.0);
            return b.build().ok();
        }
        UiIcon::More => {
            let mut b = PathBuilder::fill();
            for cx in [3.5_f32, 8.0, 12.5] {
                push_circle(&mut b, &at, cx, 8.0, 1.25);
            }
            return b.build().ok();
        }
        UiIcon::PinFilled => {
            // Filled pushpin silhouette + needle, matching the outline `Pin`
            // geometry so pinned and unpinned states read differently at 14px.
            let mut b = PathBuilder::fill();
            trace_pin_body(&mut b, &at);
            b.move_to(at(5.56, 11.288));
            b.line_to(at(2.838, 13.162));
            b.line_to(at(4.712, 10.44));
            b.close();
            return b.build().ok();
        }
        _ => {}
    }

    let mut b = PathBuilder::stroke(px(stroke));
    match kind {
        UiIcon::Eye | UiIcon::EyeOff => {
            b.move_to(at(1., 8.));
            b.curve_to(at(15., 8.), at(8., -2.));
            b.curve_to(at(1., 8.), at(8., 18.));
            b.close();
            push_circle(&mut b, &at, 8., 8., 1.8);
            if kind == UiIcon::EyeOff {
                b.move_to(at(2., 2.));
                b.line_to(at(14., 14.));
            }
        }
        UiIcon::Plus => {
            b.move_to(at(8.0, 3.2));
            b.line_to(at(8.0, 12.8));
            b.move_to(at(3.2, 8.0));
            b.line_to(at(12.8, 8.0));
        }
        UiIcon::Pin => {
            trace_pin_body(&mut b, &at);
            // Needle extends from the centre of the flange toward the tip.
            b.move_to(at(5.136, 10.864));
            b.line_to(at(2.838, 13.162));
        }
        UiIcon::Minimize => {
            b.move_to(at(3.5, 8.0));
            b.line_to(at(12.5, 8.0));
        }
        UiIcon::Back => {
            b.move_to(at(9.8, 3.5));
            b.line_to(at(5.3, 8.0));
            b.line_to(at(9.8, 12.5));
        }
        UiIcon::ArrowUp => {
            b.move_to(at(8.0, 12.5));
            b.line_to(at(8.0, 3.8));
            b.move_to(at(4.3, 7.3));
            b.line_to(at(8.0, 3.6));
            b.line_to(at(11.7, 7.3));
        }
        UiIcon::ArrowDown => {
            b.move_to(at(8.0, 3.5));
            b.line_to(at(8.0, 12.2));
            b.move_to(at(4.5, 8.8));
            b.line_to(at(8.0, 12.3));
            b.line_to(at(11.5, 8.8));
        }
        UiIcon::ExternalLink => {
            b.move_to(at(4.5, 11.5));
            b.line_to(at(11.5, 4.5));
            b.move_to(at(6.2, 4.5));
            b.line_to(at(11.5, 4.5));
            b.line_to(at(11.5, 9.8));
        }
        UiIcon::Lock => {
            push_rounded_rect(&mut b, &at, 3.5, 7.0, 12.5, 13.5, 1.6);
            b.move_to(at(5.5, 7.0));
            b.line_to(at(5.5, 5.0));
            b.arc_to(
                point(px(2.5 * scale), px(2.5 * scale)),
                px(0.0),
                false,
                true,
                at(10.5, 5.0),
            );
            b.line_to(at(10.5, 7.0));
        }
        UiIcon::Unlock => {
            push_rounded_rect(&mut b, &at, 3.5, 7.0, 12.5, 13.5, 1.6);
            b.move_to(at(5.5, 7.0));
            b.line_to(at(5.5, 5.0));
            // Open shackle: the arc lifts away from the body on the right.
            b.arc_to(
                point(px(2.5 * scale), px(2.5 * scale)),
                px(0.0),
                false,
                true,
                at(10.3, 4.0),
            );
        }
        UiIcon::Shield => {
            trace_shield(&mut b, &at);
        }
        UiIcon::ShieldAlert => {
            trace_shield(&mut b, &at);
            // Exclamation mark: stem + dot, distinct from a check at 15px.
            b.move_to(at(8.0, 5.0));
            b.line_to(at(8.0, 8.6));
            b.move_to(at(8.0, 10.55));
            b.line_to(at(8.0, 10.95));
        }
        UiIcon::Document => {
            b.move_to(at(3., 1.5));
            b.line_to(at(9., 1.5));
            b.line_to(at(13., 5.5));
            b.line_to(at(13., 14.5));
            b.line_to(at(3., 14.5));
            b.close();
            b.move_to(at(9., 1.5));
            b.line_to(at(9., 5.5));
            b.line_to(at(13., 5.5));
            b.move_to(at(5.5, 9.));
            b.line_to(at(10.5, 9.));
        }
        UiIcon::Folder => {
            b.move_to(at(2.2, 5.1));
            b.line_to(at(2.2, 3.8));
            b.line_to(at(6.2, 3.8));
            b.line_to(at(7.4, 5.2));
            b.line_to(at(13.8, 5.2));
            b.line_to(at(13.8, 12.2));
            b.line_to(at(2.2, 12.2));
            b.close();
        }
        UiIcon::ChevronDown => {
            b.move_to(at(4.5, 6.2));
            b.line_to(at(8.0, 9.8));
            b.line_to(at(11.5, 6.2));
        }
        UiIcon::ChevronRight => {
            b.move_to(at(6.2, 4.5));
            b.line_to(at(9.8, 8.0));
            b.line_to(at(6.2, 11.5));
        }
        UiIcon::Check => {
            b.move_to(at(3.3, 8.3));
            b.line_to(at(6.4, 11.4));
            b.line_to(at(12.7, 4.7));
        }
        UiIcon::Copy => {
            push_rounded_rect(&mut b, &at, 5.5, 5.5, 13.0, 13.5, 1.6);
            // Back sheet drawn as an open outline so the front card reads clean.
            b.move_to(at(3.5, 10.5));
            b.line_to(at(3.1, 10.5));
            b.curve_to(at(2.0, 9.4), at(2.0, 10.5));
            b.line_to(at(2.0, 3.1));
            b.curve_to(at(3.1, 2.0), at(2.0, 2.0));
            b.line_to(at(8.4, 2.0));
            b.curve_to(at(9.5, 3.1), at(9.5, 2.0));
            b.line_to(at(9.5, 3.5));
        }
        UiIcon::Edit => {
            // Diagonal pencil outline + collar line in the 16x16 viewbox.
            b.move_to(at(11.0, 2.5));
            b.line_to(at(13.5, 5.0));
            b.line_to(at(6.0, 12.5));
            b.line_to(at(2.55, 13.45));
            b.line_to(at(3.5, 10.0));
            b.close();
            b.move_to(at(3.5, 10.0));
            b.line_to(at(6.0, 12.5));
        }
        UiIcon::Regenerate => {
            b.move_to(at(13.0, 8.0));
            b.arc_to(
                point(px(5.0 * scale), px(5.0 * scale)),
                px(0.0),
                true,
                true,
                at(11.7, 4.6),
            );
            // Arrow marker at the top-right gap.
            b.move_to(at(13.0, 3.0));
            b.line_to(at(13.0, 5.5));
            b.line_to(at(10.5, 5.5));
        }
        UiIcon::Close => {
            b.move_to(at(4.0, 4.0));
            b.line_to(at(12.0, 12.0));
            b.move_to(at(12.0, 4.0));
            b.line_to(at(4.0, 12.0));
        }
        UiIcon::Sun => {
            push_circle(&mut b, &at, 8.0, 8.0, 2.8);
            for angle_deg in [0.0_f32, 45.0, 90.0, 135.0, 180.0, 225.0, 270.0, 315.0] {
                let (sin, cos) = angle_deg.to_radians().sin_cos();
                b.move_to(at(8.0 + 4.7 * cos, 8.0 + 4.7 * sin));
                b.line_to(at(8.0 + 6.5 * cos, 8.0 + 6.5 * sin));
            }
        }
        UiIcon::Moon => {
            // Crescent silhouette: outer arc through the left side, then a
            // tighter inner arc back to the top cusp. Shifted slightly right so
            // the visual mass sits on the 16×16 centre.
            let r_outer = 5.6 * scale;
            let r_inner = 4.86 * scale;
            b.move_to(at(12.9, 3.15));
            b.arc_to(
                point(px(r_outer), px(r_outer)),
                px(0.0),
                true,
                false,
                at(12.9, 12.85),
            );
            b.arc_to(
                point(px(r_inner), px(r_inner)),
                px(0.0),
                false,
                true,
                at(12.9, 3.15),
            );
            b.close();
        }
        UiIcon::Settings => {
            // Eight-tooth gear outline with a centred bore, drawn on the same
            // 1.5px stroke so it stays legible at 14px.
            let polar = |deg: f32, radius: f32| {
                let (sin, cos) = deg.to_radians().sin_cos();
                at(8.0 + radius * cos, 8.0 + radius * sin)
            };
            for tooth in 0..8_u32 {
                let base = -90.0 + tooth as f32 * 45.0;
                let valley_start = polar(base - 16.0, 4.85);
                if tooth == 0 {
                    b.move_to(valley_start);
                } else {
                    b.line_to(valley_start);
                }
                b.line_to(polar(base - 10.0, 6.45));
                b.line_to(polar(base + 10.0, 6.45));
                b.line_to(polar(base + 16.0, 4.85));
            }
            b.close();
            push_circle(&mut b, &at, 8.0, 8.0, 2.25);
        }
        UiIcon::More | UiIcon::PinFilled | UiIcon::StopSquare => {}
    }

    b.build().ok()
}

/// Trace the closed diagonal pushpin body in a 16×16 viewbox: rounded head,
/// narrow neck and flared flange. Shared by the outline and filled variants.
/// Trace the outline shield silhouette shared by `Shield` and `ShieldAlert`.
fn trace_shield(builder: &mut PathBuilder, at: &impl Fn(f32, f32) -> Point<Pixels>) {
    builder.move_to(at(8.0, 2.2));
    builder.line_to(at(12.8, 4.1));
    builder.line_to(at(12.8, 7.6));
    builder.line_to(at(11.9, 9.7));
    builder.line_to(at(10.3, 11.4));
    builder.line_to(at(8.0, 13.4));
    builder.line_to(at(5.7, 11.4));
    builder.line_to(at(4.1, 9.7));
    builder.line_to(at(3.2, 7.6));
    builder.line_to(at(3.2, 4.1));
    builder.close();
}

fn trace_pin_body(builder: &mut PathBuilder, at: &impl Fn(f32, f32) -> Point<Pixels>) {
    builder.move_to(at(9.8, 2.5));
    builder.line_to(at(13.5, 6.2));
    builder.line_to(at(11.7, 8.0));
    builder.line_to(at(11.055, 7.349));
    builder.line_to(at(7.929, 10.475));
    builder.line_to(at(8.537, 12.355));
    builder.line_to(at(7.582, 13.310));
    builder.line_to(at(2.690, 8.418));
    builder.line_to(at(3.645, 7.463));
    builder.line_to(at(5.525, 8.071));
    builder.line_to(at(8.651, 4.945));
    builder.line_to(at(8.0, 4.294));
    builder.close();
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

fn push_circle(
    builder: &mut PathBuilder,
    at: &impl Fn(f32, f32) -> Point<Pixels>,
    cx: f32,
    cy: f32,
    r: f32,
) {
    let k = r * 0.552_284_8;
    builder.move_to(at(cx, cy - r));
    builder.cubic_bezier_to(at(cx + r, cy), at(cx + k, cy - r), at(cx + r, cy - k));
    builder.cubic_bezier_to(at(cx, cy + r), at(cx + r, cy + k), at(cx + k, cy + r));
    builder.cubic_bezier_to(at(cx - r, cy), at(cx - k, cy + r), at(cx - r, cy + k));
    builder.cubic_bezier_to(at(cx, cy - r), at(cx - r, cy - k), at(cx - k, cy - r));
    builder.close();
}

pub fn paint_ui_icon(
    kind: UiIcon,
    bounds: Bounds<Pixels>,
    icon_size: f32,
    color: Hsla,
    window: &mut Window,
) {
    if let Some(path) = build_ui_icon_path(kind, bounds, icon_size) {
        window.paint_path(path, color);
    }
}

/// Render an icon inside a square `box_size × box_size` canvas.
pub fn render_ui_icon(kind: UiIcon, box_size: f32, icon_size: f32, color: Hsla) -> AnyElement {
    canvas(
        |_bounds, _window, _cx| {},
        move |bounds, _state, window, _cx| {
            paint_ui_icon(kind, bounds, icon_size, color, window);
        },
    )
    .size(px(box_size))
    .into_any_element()
}

/// Render an icon that switches from `rest_color` to `hover_color` when its
/// own box is hovered.
pub fn render_hover_ui_icon(
    kind: UiIcon,
    box_size: f32,
    icon_size: f32,
    rest_color: Hsla,
    hover_color: Hsla,
) -> AnyElement {
    canvas(
        |_bounds, _window, _cx| {},
        move |bounds, _state, window, _cx| {
            let hovered = bounds.contains(&window.mouse_position());
            let color = if hovered { hover_color } else { rest_color };
            paint_ui_icon(kind, bounds, icon_size, color, window);
        },
    )
    .size(px(box_size))
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Bounds, point, px, size};

    const ALL_ICONS: [UiIcon; 28] = [
        UiIcon::Plus,
        UiIcon::Pin,
        UiIcon::PinFilled,
        UiIcon::More,
        UiIcon::Minimize,
        UiIcon::Back,
        UiIcon::ArrowUp,
        UiIcon::ArrowDown,
        UiIcon::Lock,
        UiIcon::Unlock,
        UiIcon::Shield,
        UiIcon::ShieldAlert,
        UiIcon::Document,
        UiIcon::Folder,
        UiIcon::ChevronDown,
        UiIcon::ChevronRight,
        UiIcon::Check,
        UiIcon::Copy,
        UiIcon::Edit,
        UiIcon::Regenerate,
        UiIcon::Close,
        UiIcon::StopSquare,
        UiIcon::Eye,
        UiIcon::EyeOff,
        UiIcon::Sun,
        UiIcon::Moon,
        UiIcon::Settings,
        UiIcon::ExternalLink,
    ];

    #[test]
    fn every_icon_builds_a_valid_path_at_common_sizes() {
        let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(24.0), px(24.0)));
        for icon_size in [11.5_f32, 13.5, 14.0, 16.0] {
            for kind in ALL_ICONS {
                let path = build_ui_icon_path(kind, bounds, icon_size);
                assert!(
                    path.is_some(),
                    "icon {kind:?} failed to build at {icon_size}px"
                );
            }
        }
    }

    #[test]
    fn pin_and_access_icons_build_in_compact_pill_sizes() {
        for icon_size in [11.5_f32, 12.0, 13.5, 14.0] {
            let bounds = Bounds::new(point(px(4.0), px(6.0)), size(px(20.0), px(20.0)));
            for kind in [
                UiIcon::Pin,
                UiIcon::PinFilled,
                UiIcon::Lock,
                UiIcon::Unlock,
                UiIcon::Shield,
                UiIcon::ShieldAlert,
                UiIcon::Document,
                UiIcon::Folder,
            ] {
                let path = build_ui_icon_path(kind, bounds, icon_size);
                assert!(
                    path.is_some(),
                    "icon {kind:?} failed to build at {icon_size}px"
                );
            }
        }
    }

    #[test]
    fn external_link_icon_builds_at_compact_sizes() {
        for icon_size in [11.0_f32, 12.0] {
            let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(12.0), px(12.0)));
            assert!(
                build_ui_icon_path(UiIcon::ExternalLink, bounds, icon_size).is_some(),
                "external link icon failed to build at {icon_size}px"
            );
        }
    }

    #[test]
    fn titlebar_theme_and_settings_icons_build_at_compact_sizes() {
        for icon_size in [12.0_f32, 13.5, 14.0, 16.0] {
            let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(28.0), px(28.0)));
            for kind in [UiIcon::Sun, UiIcon::Moon, UiIcon::Settings] {
                assert!(
                    build_ui_icon_path(kind, bounds, icon_size).is_some(),
                    "icon {kind:?} failed to build at {icon_size}px"
                );
            }
        }
    }
}
