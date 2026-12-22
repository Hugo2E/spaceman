//! Derive a display layout from the user's split tree and known window sizes.
//! Never write these temporary groupings to workspace state.
use std::collections::HashMap;

use super::{Child, LayoutTree, Node, extent, sizing::required_extent};
use crate::{Axis, Rect, SlotId};

impl LayoutTree {
    /// A temporary row-based split tree for when no equal grid can meet the
    /// known minimums. Use all the remaining width in the last row.
    pub(crate) fn compact_rows(
        slots: &[SlotId],
        columns: usize,
        output: Rect,
        minimums: &HashMap<SlotId, (i32, i32)>,
    ) -> Self {
        let mut breaks = Vec::new();
        let mut start = 0;
        let mut width = 0_i64;
        for (index, id) in slots.iter().enumerate() {
            let (floor, _) = tile_minimum(*id, minimums);
            let floor = i64::from(floor);
            if index > start
                && (index - start == columns || width + floor > i64::from(output.width))
            {
                breaks.push(index);
                start = index;
                width = 0;
            }
            width += floor;
        }
        if start < slots.len() {
            breaks.push(slots.len());
        }
        let preferred = Self::from_rows(slots, &breaks);
        if required_extent(&preferred.root, Axis::Horizontal, minimums) <= output.width
            && required_extent(&preferred.root, Axis::Vertical, minimums) <= output.height
        {
            return preferred;
        }
        // Large windows split across rows can make the preferred partition too
        // tall. Try different row breaks without changing the order of tiles.
        fitting_row_breaks(slots, columns, output, minimums)
            .map_or(preferred, |breaks| Self::from_rows(slots, &breaks))
    }

    fn from_rows(slots: &[SlotId], breaks: &[usize]) -> Self {
        let children = breaks
            .iter()
            .scan(0, |start, &end| {
                let row = &slots[*start..end];
                *start = end;
                Some(Child {
                    weight: 1,
                    node: Self::flat(Axis::Horizontal, row.iter().copied()).root,
                })
            })
            .collect();
        Self {
            root: Node::Split {
                axis: Axis::Vertical,
                auto_axis: false,
                children,
            },
        }
    }

    pub(crate) fn fitted(
        &self,
        output: Rect,
        minimums: &HashMap<SlotId, (i32, i32)>,
    ) -> Option<Self> {
        if minimums.is_empty() {
            return None;
        }
        let mut candidate = self.clone();
        group_if_needed(&mut candidate.root, output, minimums);
        candidate.fit_minimums(output, minimums);
        (candidate != *self).then_some(candidate)
    }

    /// Whether this fit groups tiles that `requested` keeps apart, so it
    /// differs in more than weights and an edit to it must never be saved.
    pub(crate) fn regroups(&self, requested: &Self) -> bool {
        !same_shape(&self.root, &requested.root)
    }
}

fn tile_minimum(id: SlotId, minimums: &HashMap<SlotId, (i32, i32)>) -> (i32, i32) {
    let (width, height) = minimums.get(&id).copied().unwrap_or_default();
    let floor = super::MIN_TILE_EXTENT;
    (width.max(floor), height.max(floor))
}

/// Minimum combined row height for each suffix of the row-major order. Each
/// candidate row must fit horizontally; prohibit consuming the whole workspace
/// in one row for three or more tiles. Store the chosen break for reconstruction.
fn fitting_row_breaks(
    slots: &[SlotId],
    preferred_columns: usize,
    output: Rect,
    minimums: &HashMap<SlotId, (i32, i32)>,
) -> Option<Vec<usize>> {
    let count = slots.len();
    let mut best = vec![None; count + 1];
    best[count] = Some((0_i64, 0_usize, count));
    for start in (0..count).rev() {
        let mut width = 0_i64;
        let mut height = 0;
        for (index, id) in slots.iter().enumerate().skip(start) {
            let (tile_w, tile_h) = tile_minimum(*id, minimums);
            width += i64::from(tile_w);
            if width > i64::from(output.width) {
                break;
            }
            height = height.max(tile_h);
            let end = index + 1;
            if count >= 3 && end - start == count {
                break;
            }
            if let Some((suffix_height, _, _)) = best[end] {
                let total = i64::from(height) + suffix_height;
                if total <= i64::from(output.height) {
                    let candidate = (total, (end - start).abs_diff(preferred_columns), end);
                    if best[start].is_none_or(|current| candidate < current) {
                        best[start] = Some(candidate);
                    }
                }
            }
        }
    }
    let mut start = 0;
    let mut breaks = Vec::new();
    while start < count {
        start = best[start]?.2;
        breaks.push(start);
    }
    Some(breaks)
}

fn same_shape(left: &Node, right: &Node) -> bool {
    match (left, right) {
        (Node::Leaf(left), Node::Leaf(right)) => left == right,
        (
            Node::Split {
                axis: left_axis,
                children: left,
                ..
            },
            Node::Split {
                axis: right_axis,
                children: right,
                ..
            },
        ) => {
            left_axis == right_axis
                && left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same_shape(&left.node, &right.node))
        }
        _ => false,
    }
}

/// Grouping neighbors on the other axis saves the smaller of their two
/// required extents, and costs the sum of their cross-axis minimums. Prefer
/// the trailing pair to keep the leading tile in place.
fn group_if_needed(node: &mut Node, output: Rect, minimums: &HashMap<SlotId, (i32, i32)>) {
    let Node::Split { children, axis, .. } = node else {
        return;
    };
    let cross = match axis {
        Axis::Horizontal => Axis::Vertical,
        Axis::Vertical => Axis::Horizontal,
    };
    let sizes: Vec<_> = children
        .iter()
        .map(|child| {
            (
                i64::from(required_extent(&child.node, *axis, minimums)),
                i64::from(required_extent(&child.node, cross, minimums)),
            )
        })
        .collect();
    let shortage = sizes.iter().map(|s| s.0).sum::<i64>() - i64::from(extent(output, *axis));
    let available = i64::from(extent(output, cross));
    if shortage <= 0 || sizes.iter().any(|s| s.1 > available) {
        return;
    }
    let Some(index) = sizes.windows(2).rposition(|pair| {
        pair[0].0.min(pair[1].0) >= shortage && pair[0].1 + pair[1].1 <= available
    }) else {
        return;
    };
    let mut right = children.remove(index + 1);
    let mut left = children.remove(index);
    let weight = left.weight.saturating_add(right.weight);
    left.weight = 1;
    right.weight = 1;
    let stack = Node::Split {
        axis: cross,
        auto_axis: false,
        children: vec![left, right],
    };
    if children.is_empty() {
        *node = stack;
    } else {
        children.insert(
            index,
            Child {
                weight,
                node: stack,
            },
        );
    }
}
