//! Binary split tree for panes and the geometry helpers that drive focus and
//! rendering.

use std::collections::HashMap;

use ratatui::layout::Rect;

use crate::config::PaneConfig;
use crate::persistence::{AxisConfig, LayoutConfig};
use crate::session::PaneId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Axis {
    /// Children are stacked top and bottom.
    Horizontal,
    /// Children are placed left and right.
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Left,
    Down,
    Up,
    Right,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Layout {
    Leaf(PaneId),
    Split {
        axis: Axis,
        /// Percentage allocated to `first`, clamped to 10..=90.
        ratio: u16,
        first: Box<Layout>,
        second: Box<Layout>,
    },
}

impl Layout {
    pub fn leaf(pane: PaneId) -> Self {
        Layout::Leaf(pane)
    }

    pub fn leaves(&self) -> Vec<PaneId> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves(&self, out: &mut Vec<PaneId>) {
        match self {
            Layout::Leaf(pane) => out.push(*pane),
            Layout::Split { first, second, .. } => {
                first.collect_leaves(out);
                second.collect_leaves(out);
            }
        }
    }

    /// Replaces `target` with a split. `new_first` puts the new pane above or
    /// to the left of the old one.
    pub fn split(&mut self, target: PaneId, axis: Axis, new_pane: PaneId, new_first: bool) -> bool {
        match self {
            Layout::Leaf(id) if *id == target => {
                let old = Layout::Leaf(*id);
                let new = Layout::Leaf(new_pane);
                let (first, second) = if new_first {
                    (Box::new(new), Box::new(old))
                } else {
                    (Box::new(old), Box::new(new))
                };
                *self = Layout::Split {
                    axis,
                    ratio: 50,
                    first,
                    second,
                };
                true
            }
            Layout::Leaf(_) => false,
            Layout::Split { first, second, .. } => {
                first.split(target, axis, new_pane, new_first)
                    || second.split(target, axis, new_pane, new_first)
            }
        }
    }

    /// Removes a leaf, collapsing its parent split into the surviving child.
    pub fn remove(self, target: PaneId) -> Option<Layout> {
        match self {
            Layout::Leaf(id) if id == target => None,
            Layout::Leaf(id) => Some(Layout::Leaf(id)),
            Layout::Split {
                axis,
                ratio,
                first,
                second,
            } => match (first.remove(target), second.remove(target)) {
                (None, None) => None,
                (None, Some(second)) => Some(second),
                (Some(first), None) => Some(first),
                (Some(first), Some(second)) => Some(Layout::Split {
                    axis,
                    ratio,
                    first: Box::new(first),
                    second: Box::new(second),
                }),
            },
        }
    }

    /// Screen rectangles for every leaf, in layout order.
    pub fn geometry(&self, area: Rect) -> Vec<(PaneId, Rect)> {
        let mut out = Vec::new();
        self.collect_geometry(area, &mut out);
        out
    }

    fn collect_geometry(&self, area: Rect, out: &mut Vec<(PaneId, Rect)>) {
        match self {
            Layout::Leaf(pane) => out.push((*pane, area)),
            Layout::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let (first_area, second_area) = split_rect(area, *axis, *ratio);
                first.collect_geometry(first_area, out);
                second.collect_geometry(second_area, out);
            }
        }
    }

    pub fn to_config(&self, panes: &HashMap<PaneId, PaneConfig>) -> LayoutConfig {
        match self {
            Layout::Leaf(pane) => LayoutConfig::Leaf {
                pane: panes.get(pane).cloned().unwrap_or_default(),
            },
            Layout::Split {
                axis,
                ratio,
                first,
                second,
            } => LayoutConfig::Split {
                axis: match axis {
                    Axis::Horizontal => AxisConfig::Horizontal,
                    Axis::Vertical => AxisConfig::Vertical,
                },
                ratio: *ratio,
                first: Box::new(first.to_config(panes)),
                second: Box::new(second.to_config(panes)),
            },
        }
    }

    pub fn from_config(
        config: &LayoutConfig,
        allocate: &mut dyn FnMut(&PaneConfig) -> PaneId,
    ) -> Option<Self> {
        match config {
            LayoutConfig::Empty => None,
            LayoutConfig::Leaf { pane } => Some(Layout::Leaf(allocate(pane))),
            LayoutConfig::Split {
                axis,
                ratio,
                first,
                second,
            } => {
                let first = Self::from_config(first, allocate);
                let second = Self::from_config(second, allocate);
                match (first, second) {
                    (Some(first), Some(second)) => Some(Layout::Split {
                        axis: match axis {
                            AxisConfig::Horizontal => Axis::Horizontal,
                            AxisConfig::Vertical => Axis::Vertical,
                        },
                        ratio: (*ratio).clamp(10, 90),
                        first: Box::new(first),
                        second: Box::new(second),
                    }),
                    (Some(only), None) | (None, Some(only)) => Some(only),
                    (None, None) => None,
                }
            }
        }
    }
}

/// Split one dimension into `(first, separator, second)` cells.
fn split_length(length: u16, ratio: u16) -> (u16, u16, u16) {
    match length {
        0 => (0, 0, 0),
        1 => (0, 0, 1),
        2 => (1, 0, 1),
        _ => {
            let usable = length - 1;
            let ratio = u32::from(ratio.clamp(10, 90));
            let first = ((u32::from(usable) * ratio) / 100).clamp(1, u32::from(usable - 1)) as u16;
            (first, 1, usable - first)
        }
    }
}

pub(crate) fn split_rect(area: Rect, axis: Axis, ratio: u16) -> (Rect, Rect) {
    match axis {
        Axis::Horizontal => {
            let (first_height, separator, second_height) = split_length(area.height, ratio);
            (
                Rect::new(area.x, area.y, area.width, first_height),
                Rect::new(
                    area.x,
                    area.y + first_height + separator,
                    area.width,
                    second_height,
                ),
            )
        }
        Axis::Vertical => {
            let (first_width, separator, second_width) = split_length(area.width, ratio);
            (
                Rect::new(area.x, area.y, first_width, area.height),
                Rect::new(
                    area.x + first_width + separator,
                    area.y,
                    second_width,
                    area.height,
                ),
            )
        }
    }
}

/// Sort key for neighbor scoring.
type NeighborScore = (u8, i64, i64, i64, i64);

/// Picks the nearest pane in `direction`, preferring perpendicular overlap,
/// then the shortest gap, then a stable top/left tie-break.
pub fn neighbor(rects: &[(PaneId, Rect)], current: PaneId, direction: Direction) -> Option<PaneId> {
    let (_, current_rect) = rects.iter().find(|(id, _)| *id == current)?;
    let current_center = center(*current_rect);
    let mut best: Option<(NeighborScore, PaneId)> = None;
    for (id, rect) in rects {
        if *id == current || rect.width == 0 || rect.height == 0 {
            continue;
        }
        let candidate_center = center(*rect);
        let in_direction = match direction {
            Direction::Left => candidate_center.0 < current_center.0,
            Direction::Right => candidate_center.0 > current_center.0,
            Direction::Up => candidate_center.1 < current_center.1,
            Direction::Down => candidate_center.1 > current_center.1,
        };
        if !in_direction {
            continue;
        }
        let score = distance_score(*current_rect, *rect, direction);
        if best.is_none_or(|(best_score, _)| score < best_score) {
            best = Some((score, *id));
        }
    }
    best.map(|(_, id)| id)
}

fn distance_score(current: Rect, candidate: Rect, direction: Direction) -> NeighborScore {
    let vertical_overlap = ranges_overlap(current.y, current.height, candidate.y, candidate.height);
    let horizontal_overlap = ranges_overlap(current.x, current.width, candidate.x, candidate.width);

    match direction {
        Direction::Left | Direction::Right => {
            let gap = if direction == Direction::Right {
                i64::from(candidate.x) - i64::from(current.x + current.width)
            } else {
                i64::from(current.x) - i64::from(candidate.x + candidate.width)
            }
            .max(0);
            (
                u8::from(!vertical_overlap),
                gap,
                range_gap(current.y, current.height, candidate.y, candidate.height),
                i64::from(candidate.y),
                i64::from(candidate.x),
            )
        }
        Direction::Up | Direction::Down => {
            let gap = if direction == Direction::Down {
                i64::from(candidate.y) - i64::from(current.y + current.height)
            } else {
                i64::from(current.y) - i64::from(candidate.y + candidate.height)
            }
            .max(0);
            (
                u8::from(!horizontal_overlap),
                gap,
                range_gap(current.x, current.width, candidate.x, candidate.width),
                i64::from(candidate.x),
                i64::from(candidate.y),
            )
        }
    }
}

fn ranges_overlap(start: u16, length: u16, other_start: u16, other_length: u16) -> bool {
    let end = u32::from(start) + u32::from(length);
    let other_end = u32::from(other_start) + u32::from(other_length);
    u32::from(start) < other_end && u32::from(other_start) < end
}

fn range_gap(start: u16, length: u16, other_start: u16, other_length: u16) -> i64 {
    let end = u32::from(start) + u32::from(length);
    let other_end = u32::from(other_start) + u32::from(other_length);
    if end <= u32::from(other_start) {
        i64::from(other_start) - i64::from(end)
    } else if other_end <= u32::from(start) {
        i64::from(start) - i64::from(other_end)
    } else {
        0
    }
}

fn center(rect: Rect) -> (i64, i64) {
    (
        i64::from(rect.x) * 2 + i64::from(rect.width),
        i64::from(rect.y) * 2 + i64::from(rect.height),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(value: u64) -> PaneId {
        PaneId::new(value)
    }

    #[test]
    fn split_and_remove_round_trip() {
        let mut layout = Layout::leaf(id(1));
        assert!(layout.split(id(1), Axis::Vertical, id(2), false));
        assert_eq!(layout.leaves(), vec![id(1), id(2)]);
        layout.split(id(1), Axis::Horizontal, id(3), true);
        assert_eq!(layout.leaves(), vec![id(3), id(1), id(2)]);
        layout = layout.remove(id(3)).unwrap();
        assert_eq!(layout.leaves(), vec![id(1), id(2)]);
        layout = layout.remove(id(1)).unwrap();
        assert_eq!(layout.leaves(), vec![id(2)]);
        assert!(layout.remove(id(2)).is_none());
    }

    #[test]
    fn geometry_partitions_without_overlap() {
        let mut layout = Layout::leaf(id(1));
        layout.split(id(1), Axis::Vertical, id(2), false);
        layout.split(id(2), Axis::Horizontal, id(3), false);
        let rects = layout.geometry(Rect::new(0, 0, 80, 24));
        assert_eq!(rects.len(), 3);
        assert_eq!(rects[0].1, Rect::new(0, 0, 39, 24));
        assert_eq!(rects[1].1, Rect::new(40, 0, 40, 11));
        assert_eq!(rects[2].1, Rect::new(40, 12, 40, 12));
    }

    #[test]
    fn tiny_areas_still_produce_rectangles() {
        let mut layout = Layout::leaf(id(1));
        layout.split(id(1), Axis::Horizontal, id(2), false);
        let rects = layout.geometry(Rect::new(0, 0, 5, 2));
        assert_eq!(rects[0].1, Rect::new(0, 0, 5, 1));
        assert_eq!(rects[1].1, Rect::new(0, 1, 5, 1));
    }

    #[test]
    fn neighbor_respects_direction() {
        let mut layout = Layout::leaf(id(1));
        layout.split(id(1), Axis::Vertical, id(2), false);
        layout.split(id(2), Axis::Horizontal, id(3), false);
        let rects = layout.geometry(Rect::new(0, 0, 80, 24));
        assert_eq!(neighbor(&rects, id(1), Direction::Right), Some(id(2)));
        assert_eq!(neighbor(&rects, id(2), Direction::Down), Some(id(3)));
        assert_eq!(neighbor(&rects, id(3), Direction::Up), Some(id(2)));
        assert_eq!(neighbor(&rects, id(3), Direction::Left), Some(id(1)));
        assert_eq!(neighbor(&rects, id(1), Direction::Left), None);
    }

    #[test]
    fn neighbor_ignores_zero_area_candidates() {
        let horizontal = [
            (id(1), Rect::new(0, 0, 4, 4)),
            (id(2), Rect::new(4, 0, 0, 4)),
            (id(3), Rect::new(5, 0, 4, 4)),
        ];
        assert_eq!(neighbor(&horizontal, id(1), Direction::Right), Some(id(3)));

        let vertical = [
            (id(1), Rect::new(0, 0, 4, 4)),
            (id(2), Rect::new(0, 4, 4, 0)),
            (id(3), Rect::new(0, 5, 4, 4)),
        ];
        assert_eq!(neighbor(&vertical, id(1), Direction::Down), Some(id(3)));
    }

    #[test]
    fn neighbor_handles_nested_tiny_layouts() {
        let mut layout = Layout::leaf(id(1));
        layout.split(id(1), Axis::Vertical, id(2), false);
        layout.split(id(2), Axis::Horizontal, id(3), false);
        layout.split(id(3), Axis::Vertical, id(4), false);
        let rects = layout.geometry(Rect::new(0, 0, 2, 1));
        assert_eq!(
            rects,
            vec![
                (id(1), Rect::new(0, 0, 1, 1)),
                (id(2), Rect::new(1, 0, 1, 0)),
                (id(3), Rect::new(1, 0, 0, 1)),
                (id(4), Rect::new(1, 0, 1, 1)),
            ]
        );

        assert_eq!(neighbor(&rects, id(1), Direction::Right), Some(id(4)));
        assert_eq!(neighbor(&rects, id(4), Direction::Up), None);
        assert_eq!(neighbor(&rects, id(2), Direction::Down), Some(id(4)));
        assert_eq!(neighbor(&rects, id(3), Direction::Right), Some(id(4)));
    }

    #[test]
    fn config_round_trip() {
        let layout = Layout::Split {
            axis: Axis::Vertical,
            ratio: 65,
            first: Box::new(Layout::leaf(id(1))),
            second: Box::new(Layout::Split {
                axis: Axis::Horizontal,
                ratio: 30,
                first: Box::new(Layout::leaf(id(2))),
                second: Box::new(Layout::leaf(id(3))),
            }),
        };
        let mut panes = HashMap::new();
        panes.insert(
            id(1),
            PaneConfig {
                command: vec!["sh".into(), "-c".into(), "exec $SHELL".into()],
                ..Default::default()
            },
        );
        panes.insert(
            id(2),
            PaneConfig {
                command: vec!["example-agent".into(), "--resume".into()],
                metadata: [("session_id".into(), "session-123".into())]
                    .into_iter()
                    .collect(),
                ..Default::default()
            },
        );
        panes.insert(id(3), PaneConfig::default());

        let config = layout.to_config(&panes);
        let mut restored_panes = HashMap::new();
        let mut next = 4;
        let restored = Layout::from_config(&config, &mut |pane| {
            let pane_id = id(next);
            next += 1;
            restored_panes.insert(pane_id, pane.clone());
            pane_id
        })
        .unwrap();

        assert_eq!(
            restored,
            Layout::Split {
                axis: Axis::Vertical,
                ratio: 65,
                first: Box::new(Layout::leaf(id(4))),
                second: Box::new(Layout::Split {
                    axis: Axis::Horizontal,
                    ratio: 30,
                    first: Box::new(Layout::leaf(id(5))),
                    second: Box::new(Layout::leaf(id(6))),
                }),
            }
        );
        assert_eq!(restored.to_config(&restored_panes), config);
    }
}
