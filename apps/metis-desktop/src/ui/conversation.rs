//! Keep the existing GPUI scroll container and pixel anchors. Measure an
//! unfamiliar conversation once, then omit contiguous runs of history using
//! actual row positions. Never estimate a Markdown block's height.
use std::ops::Range;

use crate::state::DisplayMessage;
use metis_core::{ChatMessage, MessageRole};

pub(super) const GAP: f32 = 20.0;
const TOP: f32 = 16.0;

#[derive(Clone, Copy, PartialEq)]
pub(super) struct Geometry {
    pub width: f32,
    pub scale: f32,
}

#[derive(Default)]
pub(super) struct MessageLayout {
    geometry: Option<Geometry>,
    // Content coordinates, independent of scroll position. The final row
    // can change height freely without moving any of these top edges.
    tops: Vec<f32>,
}

pub(super) struct Plan {
    pub full: bool,
    pub padding: f32,
    visible: Range<usize>,
    pub spacer: Option<f32>,
    pub tail: Range<usize>,
}

impl Plan {
    pub fn indices(&self) -> impl Iterator<Item = usize> {
        self.visible.clone().chain(self.tail.clone())
    }
}

impl MessageLayout {
    pub fn clear(&mut self) {
        self.tops.clear();
    }

    /// Compare against the displayed text, including any live deltas since
    /// the previous snapshot. Only allocate rows whose visible data changed.
    pub fn reconcile(
        &mut self,
        rows: &mut Vec<DisplayMessage>,
        messages: &[ChatMessage],
        active: Option<&str>,
    ) {
        if rows.len() != messages.len() {
            self.clear();
            rows.truncate(messages.len());
        }
        for (i, message) in messages.iter().enumerate() {
            let streaming = message.role == MessageRole::Assistant && active == Some(&message.id);
            if let Some(row) = rows.get(i)
                && row.id == message.id
                && row.role == message.role
                && row.streaming == streaming
                && row.created_at == message.created_at
                && row.content == message.content
                && row.sources == message.sources
            {
                continue;
            }
            let row = DisplayMessage {
                id: message.id.clone(),
                role: message.role,
                content: message.content.clone(),
                sources: message.sources.clone(),
                streaming,
                created_at: message.created_at,
            };
            if let Some(existing) = rows.get_mut(i) {
                *existing = row;
                if i + 1 < messages.len() {
                    self.clear();
                }
            } else {
                rows.push(row);
            }
        }
    }

    pub fn measure(&mut self, geometry: Geometry, tops: impl Iterator<Item = f32>) {
        self.geometry = Some(geometry);
        self.tops.clear();
        self.tops.extend(tops);
    }

    pub fn top(&self, index: usize) -> Option<f32> {
        self.tops.get(index).copied()
    }

    pub fn plan(
        &self,
        geometry: Geometry,
        count: usize,
        scroll: f32,
        height: f32,
        dragging: bool,
    ) -> Plan {
        // Text selection uses window listeners installed by the original
        // block. Keep it mounted through mouse-up even after a wheel event.
        if dragging
            || count < 12
            || count != self.tops.len()
            || self.geometry != Some(geometry)
            || height <= 0.0
        {
            return Plan {
                full: true,
                padding: TOP,
                visible: 0..count,
                spacer: None,
                tail: count..count,
            };
        }

        // The window height bounds the conversation even when the composer
        // shrinks. Include the row crossing the start, however tall it is.
        let row_at = |y| self.tops.partition_point(|&top| top <= y).saturating_sub(1);
        let scroll = scroll.max(0.0);
        let first = row_at(scroll - GAP);
        let end = self
            .tops
            .partition_point(|&top| top < scroll + height + GAP);

        // GPUI applies scroll_to_bottom and clamps offsets *after* layout.
        // Cover the bottom even if the streamed row shrinks to zero.
        let tail = row_at(self.tops[count - 1] - height - GAP);
        let start = first.min(tail);
        if end >= tail {
            return Plan {
                full: false,
                padding: self.tops[start],
                visible: start..count,
                spacer: None,
                tail: count..count,
            };
        }

        // The spacer is itself a flex child, so one gap is supplied by GPUI.
        Plan {
            full: false,
            padding: self.tops[start],
            visible: start..end,
            spacer: Some((self.tops[tail] - self.tops[end] - GAP).max(0.0)),
            tail: tail..count,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: Geometry = Geometry {
        width: 460.0,
        scale: 1.5,
    };

    fn measured(count: usize) -> MessageLayout {
        let mut layout = MessageLayout::default();
        let mut top = TOP;
        layout.measure(
            SIZE,
            (0..count).map(|i| {
                let y = top;
                top += GAP
                    + if i % 13 == 7 {
                        2000.0
                    } else {
                        35.5 + (i % 7) as f32
                    };
                y
            }),
        );
        layout
    }

    #[test]
    fn variable_rows_preserve_coordinates_and_cover_viewport_and_bottom() {
        let layout = measured(200);
        let tops = &layout.tops;
        let last = tops[199];
        for height in [150.0, 600.0, 1440.0] {
            for offset in (-500..last as i32 + 2000).step_by(137) {
                let y = offset as f32;
                let plan = layout.plan(SIZE, 200, y, height, false);
                let rows: Vec<_> = plan.indices().collect();
                assert!(rows.len() < 60);
                assert_eq!(rows.last(), Some(&199));
                assert!(rows.windows(2).all(|w| w[0] < w[1]));
                let mut cursor = plan.padding;
                for &i in &rows {
                    if i == plan.tail.start {
                        cursor += plan.spacer.unwrap() + GAP;
                    }
                    assert_eq!(cursor, tops[i]);
                    if i < 199 {
                        cursor += tops[i + 1] - tops[i];
                    }
                }
                for (i, pair) in tops.windows(2).enumerate() {
                    if (pair[1] > y.max(0.0) && pair[0] < y.max(0.0) + height)
                        || pair[1] > last - height
                    {
                        assert!(rows.contains(&i));
                    }
                }
            }
        }
    }

    #[test]
    fn cold_layout_drag_resize_dpi_and_count_changes_measure_all_rows() {
        let layout = measured(100);
        assert!(
            MessageLayout::default()
                .plan(SIZE, 100, 0., 500., false)
                .full
        );
        for (size, count, drag) in [
            (SIZE, 100, true),
            (
                Geometry {
                    width: 800.,
                    ..SIZE
                },
                100,
                false,
            ),
            (Geometry { scale: 1., ..SIZE }, 100, false),
            (SIZE, 99, false),
            (SIZE, 101, false),
        ] {
            let plan = layout.plan(size, count, 999., 500., drag);
            assert!(plan.full);
            assert!(plan.indices().eq(0..count));
        }
    }

    #[test]
    fn snapshot_reuses_tail_changes_but_not_edits_to_history() {
        let mut layout = measured(100);
        let mut old: Vec<_> = (0..100)
            .map(|i| DisplayMessage::assistant(i.to_string(), "text"))
            .collect();
        let mut new: Vec<_> = old
            .iter()
            .map(|m| ChatMessage {
                id: m.id.clone(),
                session_id: "s".into(),
                role: m.role,
                content: m.content.clone(),
                sources: vec![],
                created_at: m.created_at,
                format_version: 1,
                provider_metadata: None,
            })
            .collect();
        let first_ptr = old[0].content.as_ptr();
        new[99].content.push_str("more");
        layout.reconcile(&mut old, &new, None);
        assert!(!layout.plan(SIZE, 100, 0., 500., false).full);
        assert!(layout.top(99).is_some());
        new[2].content = "edit".into();
        layout.reconcile(&mut old, &new, None);
        assert_eq!(layout.top(99), None);
        assert_eq!(old[0].content.as_ptr(), first_ptr);
        assert_eq!(old[2].content, "edit");
        assert_eq!(old[99].content, "textmore");
        old[99].content.push_str("local delta");
        layout.reconcile(&mut old, &new, Some("99"));
        assert!(old[99].streaming);
        assert_eq!(old[99].content, "textmore");
        layout.reconcile(&mut old, &new[..50], None);
        assert_eq!(old.len(), 50);
        layout.reconcile(&mut old, &new, None);
        assert_eq!(old.len(), 100);
        assert!(!old[99].streaming);
        assert!(layout.plan(SIZE, 100, 0., 500., false).full);
    }
}
