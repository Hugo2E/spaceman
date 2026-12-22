//! A display projection of the persistent split tree. Grid reuses the tree's
//! tile order, not its geometry, so switching modes leaves saved splits intact.

use std::collections::HashMap;

use crate::{
    Model, Placement, Rect, Settings, SlotId, config::LayoutMode, geometry::Grid,
    layout_tree::LayoutTree,
};

use super::{Engine, WindowMinimums};

#[derive(Clone, Debug)]
pub(super) struct DisplayFit {
    output: Rect,
    minimums: HashMap<SlotId, (i32, i32)>,
    pub(super) mode: LayoutMode,
    pub(super) layout: Option<FittedLayout>,
}

impl DisplayFit {
    pub(super) fn for_mode(&self, mode: LayoutMode) -> Option<&FittedLayout> {
        (self.mode.is_grid() == mode.is_grid())
            .then_some(self.layout.as_ref())
            .flatten()
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum FittedLayout {
    Split(LayoutTree),
    Grid(Grid),
}

impl FittedLayout {
    fn new(
        layout: &LayoutTree,
        settings: &Settings,
        minimums: &HashMap<SlotId, (i32, i32)>,
    ) -> Option<Self> {
        let output = settings.canvas();
        if settings.layout != LayoutMode::Grid {
            return layout.fitted(output, minimums).map(Self::Split);
        }
        if minimums.is_empty() {
            return None;
        }
        let slots = layout.slots();
        let max_minimum = minimums.values().fold((0, 0), |(max_w, max_h), &(w, h)| {
            (max_w.max(w), max_h.max(h))
        });
        let preferred = Grid::for_count(slots.len());
        if let Some(grid) = Grid::fitting(slots.len(), output, max_minimum) {
            return (grid != preferred).then_some(Self::Grid(grid));
        }
        let compact = LayoutTree::compact_rows(&slots, preferred.columns, output, minimums);
        if !compact.accommodates(output, minimums) {
            // Some saved splits can fit a constrained workspace that neither
            // an equal grid nor the row-based fallback can accommodate.
            let saved = layout
                .fitted(output, minimums)
                .unwrap_or_else(|| layout.clone());
            if saved.accommodates(output, minimums) {
                return Some(Self::Split(saved));
            }
        }
        Some(Self::Split(
            compact.fitted(output, minimums).unwrap_or(compact),
        ))
    }

    pub(super) const fn split(&self) -> Option<&LayoutTree> {
        match self {
            Self::Split(tree) => Some(tree),
            Self::Grid(_) => None,
        }
    }

    pub(super) const fn split_mut(&mut self) -> Option<&mut LayoutTree> {
        match self {
            Self::Split(tree) => Some(tree),
            Self::Grid(_) => None,
        }
    }
}

impl Engine {
    pub(super) fn fitted(&self, mode: LayoutMode) -> Option<&FittedLayout> {
        self.fit.as_ref()?.for_mode(mode)
    }

    pub(super) fn display_layout(&self) -> &LayoutTree {
        self.fit
            .as_ref()
            .and_then(|fit| fit.layout.as_ref())
            .and_then(FittedLayout::split)
            .unwrap_or(&self.layout)
    }

    pub(super) fn slot_minimums(
        &self,
        settings: &Settings,
        minimums: &WindowMinimums,
    ) -> HashMap<SlotId, (i32, i32)> {
        if minimums.is_empty() {
            return HashMap::new();
        }
        // Every cell gives one whole gap to the space around its window.
        let gap = settings.spacing.inner;
        self.model
            .workspace
            .slots
            .iter()
            .filter_map(|slot| {
                let (width, height) = *minimums.get(slot.bound_window()?)?;
                Some((slot.id, (width + gap, height + gap)))
            })
            .collect()
    }

    /// Compute placements for a candidate without mutating the committed layout.
    pub(crate) fn placements_for_tree(
        &self,
        layout: &LayoutTree,
        settings: &Settings,
        minimums: &WindowMinimums,
    ) -> Vec<Placement> {
        let slots = self.slot_minimums(settings, minimums);
        let fitted = FittedLayout::new(layout, settings, &slots);
        placements_for(layout, &self.model, settings, fitted.as_ref())
    }

    /// Re-evaluate even without a new refusal: a removed sibling, layout change
    /// or larger display can make the original cells usable again.
    pub(crate) fn fit_minimums(&mut self, settings: &Settings, minimums: &WindowMinimums) -> bool {
        let output = settings.canvas();
        let slots = self.slot_minimums(settings, minimums);
        if slots.is_empty() {
            return self.fit.take().is_some_and(|fit| fit.layout.is_some());
        }
        if self.fit.as_ref().is_some_and(|fit| {
            fit.output == output
                && fit.minimums == slots
                && fit.mode.is_grid() == settings.layout.is_grid()
        }) {
            return false;
        }
        let layout = FittedLayout::new(&self.layout, settings, &slots);
        let changed = self.fitted(settings.layout) != layout.as_ref();
        self.fit = Some(DisplayFit {
            output,
            minimums: slots,
            mode: settings.layout,
            layout,
        });
        changed
    }

    /// Each tile's slot, window and frame in `output`, in layout order.
    pub(crate) fn preview_placements(&self, output: Rect, mode: LayoutMode) -> Vec<Placement> {
        placements_for(
            &self.layout,
            &self.model,
            &Settings::for_output(output).with_layout(mode),
            self.fitted(mode),
        )
    }

    pub(crate) fn preview(&self, output: Rect, mode: LayoutMode) -> Vec<Rect> {
        cells(&self.layout, mode, output, self.fitted(mode))
            .into_iter()
            .map(|(_, frame)| frame)
            .collect()
    }
}

fn cells(
    layout: &LayoutTree,
    mode: LayoutMode,
    output: Rect,
    fit: Option<&FittedLayout>,
) -> Vec<(SlotId, Rect)> {
    if let Some(FittedLayout::Split(tree)) = fit {
        return tree.placements(output);
    }
    if mode != LayoutMode::Grid {
        return layout.placements(output);
    }
    let slots = layout.slots();
    let grid = match fit {
        Some(FittedLayout::Grid(grid)) => *grid,
        _ => Grid::for_count(slots.len()),
    };
    let count = slots.len();
    slots.into_iter().zip(grid.cells(count, output)).collect()
}

pub(super) fn placements_for(
    layout: &LayoutTree,
    model: &Model,
    settings: &Settings,
    fit: Option<&FittedLayout>,
) -> Vec<Placement> {
    settings
        .spacing
        .place(
            settings.usable(),
            cells(layout, settings.layout, settings.canvas(), fit),
        )
        .into_iter()
        .filter_map(|(id, frame)| {
            let slot = model.slot(id)?;
            Some(Placement {
                slot: id,
                window: slot.bound_window().cloned(),
                frame,
            })
        })
        .collect()
}
