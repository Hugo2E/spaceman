mod edits;
mod view;
use view::{DisplayFit, FittedLayout, placements_for};
mod space_snapshot;
pub(crate) use space_snapshot::EngineSpaceSnapshot;

use crate::{
    Model, NativeObservation, PhysicalWindowId, Placement, Reconciliation, ReconciliationEvidence,
    Settings, Slot, config::LayoutMode, layout_tree::LayoutTree, reconcile,
};

/// Each window's known minimum `(width, height)`, learned from size refusals.
pub(crate) type WindowMinimums = std::collections::HashMap<PhysicalWindowId, (i32, i32)>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CycleTicket {
    pub cycle: u64,
    pub revision: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StaleCycle {
    pub ticket: CycleTicket,
    pub current_revision: u64,
}

#[derive(Clone, Debug, Default)]
pub struct Engine {
    model: Model,
    layout: LayoutTree,
    // Only the requested layout above is persisted. The fit is shared by
    // placement, navigation and HUD previews until its inputs change.
    fit: Option<DisplayFit>,
    insertion_focus: Option<crate::SlotId>,
    /// Slots in the order they last had focus, most recent first, kept only in
    /// memory. A native tab keeps its slot, so it keeps its place here.
    focus_order: Vec<crate::SlotId>,
    evidence: ReconciliationEvidence,
    recalled_tiles:
        std::collections::HashMap<PhysicalWindowId, crate::window_memory::RememberedTile>,
    known_bundles: std::collections::HashMap<crate::AppInstanceId, String>,
    revision: u64,
    next_cycle: u64,
    pending: Option<CycleTicket>,
}

/// An engine's layout before an edit ([`Engine::layout_snapshot`]).
#[derive(Clone, Debug)]
pub(crate) struct LayoutSnapshot {
    layout: LayoutTree,
    fit: Option<DisplayFit>,
}

impl Engine {
    pub fn invalidate(&mut self) {
        self.pending = None;
        self.revision = self.revision.saturating_add(1);
    }

    pub fn begin_cycle(&mut self) -> CycleTicket {
        self.next_cycle = self.next_cycle.saturating_add(1);
        let ticket = CycleTicket {
            cycle: self.next_cycle,
            revision: self.revision,
        };
        self.pending = Some(ticket);
        ticket
    }

    pub fn accept(
        &mut self,
        ticket: CycleTicket,
        observation: &NativeObservation,
        settings: &Settings,
    ) -> Result<Reconciliation, StaleCycle> {
        if self.pending != Some(ticket) || observation.cycle != ticket.cycle {
            return Err(StaleCycle {
                ticket,
                current_revision: self.revision,
            });
        }
        self.pending = None;

        let mut result = reconcile(&self.model, observation, &self.evidence, settings);
        self.evidence.non_tab_windows.clear();
        let recalled_tiles = std::mem::take(&mut self.recalled_tiles);
        let mut known_bundles = std::mem::take(&mut self.known_bundles);
        if !recalled_tiles.is_empty() {
            for app in &observation.applications {
                if let crate::AppObservation::Complete { app, .. } = app {
                    known_bundles.insert(app.id.clone(), app.bundle_id.clone());
                }
            }
        }
        let slot_recalled: std::collections::HashMap<
            crate::SlotId,
            &crate::window_memory::RememberedTile,
        > = if recalled_tiles.is_empty() {
            std::collections::HashMap::new()
        } else {
            result
                .model
                .workspace
                .slots
                .iter()
                .filter_map(|slot| {
                    let window = slot.bound_window()?;
                    Some((slot.id, recalled_tiles.get(window)?))
                })
                .collect()
        };
        let slot_bundles: std::collections::HashMap<crate::SlotId, &str> =
            if slot_recalled.is_empty() {
                std::collections::HashMap::new()
            } else {
                result
                    .model
                    .workspace
                    .slots
                    .iter()
                    .filter_map(|slot| {
                        let bundle = known_bundles.get(&slot.identity_window().app)?;
                        Some((slot.id, bundle.as_str()))
                    })
                    .collect()
            };
        let shown = self
            .fit
            .as_ref()
            .and_then(|fit| fit.for_mode(settings.layout))
            .and_then(FittedLayout::split);
        if self.layout.sync_shown_with_recalled(
            self.layout.root_axis(),
            &result.model.workspace.slots,
            self.insertion_focus,
            settings.layout,
            settings.canvas(),
            shown,
            &slot_recalled,
            &slot_bundles,
        ) {
            self.fit = None;
            self.insertion_focus = self
                .insertion_focus
                .filter(|&id| result.model.slot(id).is_some());
        }
        result.placements = placements_for(
            &self.layout,
            &result.model,
            settings,
            self.fitted(settings.layout),
        );
        self.evidence.record(observation, &result);
        self.model = result.model.clone();
        self.prune_focus_order();
        Ok(result)
    }

    #[must_use]
    pub const fn model(&self) -> &Model {
        &self.model
    }

    #[must_use]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    #[must_use]
    pub fn bound_windows(&self) -> Vec<PhysicalWindowId> {
        self.layout
            .slots()
            .into_iter()
            .filter_map(|id| self.model.slot(id)?.bound_window().cloned())
            .collect()
    }

    #[must_use]
    pub fn placements(&self, settings: &Settings) -> Vec<Placement> {
        placements_for(
            &self.layout,
            &self.model,
            settings,
            self.fitted(settings.layout),
        )
    }

    /// Whether this workspace's reconciliation would bind the app's focused window to its
    /// one missing tile as a native-tab replacement
    /// ([`crate::reconcile::replaces_native_tab`]).
    pub(crate) fn replaces_native_tab(
        &self,
        settings: &Settings,
        windows: &[crate::ObservedWindow],
        unbound: &[PhysicalWindowId],
        focused: Option<&PhysicalWindowId>,
    ) -> bool {
        crate::reconcile::replaces_native_tab(
            &self.model,
            &self.evidence,
            settings,
            windows,
            unbound,
            focused,
        )
    }

    /// Whether `candidate` sits at one of its app's tiles here mid native-tab handoff
    /// ([`crate::reconcile::native_tab_handoff_pending`]).
    pub(crate) fn native_tab_handoff_pending(
        &self,
        settings: &Settings,
        candidate: &crate::ObservedWindow,
        windows: &[crate::ObservedWindow],
    ) -> bool {
        crate::reconcile::native_tab_handoff_pending(
            &self.model,
            &self.evidence,
            settings,
            candidate,
            windows,
        )
    }

    /// The bound window of the tile `candidate` sits at mid native-tab handoff
    /// ([`crate::reconcile::native_tab_handoff_target`]).
    pub(crate) fn native_tab_handoff_target(
        &self,
        settings: &Settings,
        candidate: &crate::ObservedWindow,
        windows: &[crate::ObservedWindow],
    ) -> Option<PhysicalWindowId> {
        crate::reconcile::native_tab_handoff_target(
            &self.model,
            &self.evidence,
            settings,
            candidate,
            windows,
        )
    }

    pub(crate) fn set_non_tab_windows(
        &mut self,
        windows: std::collections::HashSet<PhysicalWindowId>,
    ) {
        self.evidence.non_tab_windows = windows;
    }

    pub(crate) fn set_recalled_tiles(
        &mut self,
        tiles: std::collections::HashMap<PhysicalWindowId, crate::window_memory::RememberedTile>,
        bundles: std::collections::HashMap<crate::AppInstanceId, String>,
    ) {
        self.recalled_tiles = tiles;
        self.known_bundles = bundles;
    }

    pub(crate) fn record_placement_target(&mut self, slot: crate::SlotId, frame: crate::Rect) {
        self.evidence.previous_placements.insert(slot, frame);
    }

    /// Remember `frame` as where the slot's window was last seen, as a cycle would.
    pub(crate) fn record_observed_frame(&mut self, slot: crate::SlotId, frame: crate::Rect) {
        self.evidence.previous_frames.insert(slot, frame);
    }

    #[cfg(test)]
    pub(crate) fn take_slot(&mut self, window: &PhysicalWindowId) -> Option<Slot> {
        self.take_slot_with(window, LayoutMode::Columns, crate::Rect::default())
    }

    pub(crate) fn take_all_slots(&mut self, mode: LayoutMode, output: crate::Rect) -> Vec<Slot> {
        if self.model.workspace.slots.is_empty() {
            return Vec::new();
        }
        let slots = std::mem::take(&mut self.model.workspace.slots);
        self.model.continuity.clear();
        self.evidence.previous_placements.clear();
        self.evidence.previous_frames.clear();
        self.sync_layout(None, mode, output);
        self.invalidate_layout();
        slots
    }

    pub(crate) fn take_slot_with(
        &mut self,
        window: &PhysicalWindowId,
        mode: LayoutMode,
        output: crate::Rect,
    ) -> Option<Slot> {
        let index = self
            .model
            .workspace
            .slots
            .iter()
            .position(|slot| slot.bound_window() == Some(window))?;
        let slot = self.model.workspace.slots.remove(index);
        self.sync_layout(None, mode, output);
        self.evidence.previous_placements.remove(&slot.id);
        self.evidence.previous_frames.remove(&slot.id);
        self.invalidate_layout();
        Some(slot)
    }

    /// Remove every slot, bound or unresolved, whose identity belongs to `app`.
    pub(crate) fn forget_app_with(
        &mut self,
        app: &crate::AppInstanceId,
        mode: LayoutMode,
        output: crate::Rect,
    ) -> bool {
        let before = self.model.workspace.slots.len();
        self.model
            .workspace
            .slots
            .retain(|slot| !slot.belongs_to(app));
        self.model.continuity.remove(app);
        if self.model.workspace.slots.len() == before {
            return false;
        }
        let slots = &self.model.workspace.slots;
        self.evidence
            .previous_placements
            .retain(|id, _| slots.iter().any(|slot| slot.id == *id));
        self.evidence
            .previous_frames
            .retain(|id, _| slots.iter().any(|slot| slot.id == *id));
        self.sync_layout(None, mode, output);
        self.invalidate_layout();
        true
    }

    pub(crate) fn insert_slot(&mut self, slot: Slot) {
        self.insert_slot_with(slot, LayoutMode::Columns, crate::Rect::default(), None);
    }

    pub(crate) fn insert_slot_with(
        &mut self,
        slot: Slot,
        mode: LayoutMode,
        output: crate::Rect,
        anchor: Option<crate::SlotId>,
    ) {
        self.insert_recalled_slot_with(
            slot,
            mode,
            output,
            anchor,
            None,
            &std::collections::HashMap::new(),
        );
    }

    pub(crate) fn insert_recalled_slot_with(
        &mut self,
        mut slot: Slot,
        mode: LayoutMode,
        output: crate::Rect,
        anchor: Option<crate::SlotId>,
        recalled: Option<&crate::window_memory::RememberedTile>,
        slot_bundles: &std::collections::HashMap<crate::SlotId, &str>,
    ) {
        if self
            .model
            .workspace
            .slots
            .iter()
            .any(|existing| existing.id == slot.id)
        {
            slot.id = crate::SlotId(self.model.next_slot_id);
        }
        self.model.next_slot_id = self.model.next_slot_id.max(slot.id.0.saturating_add(1));
        let slot_id = slot.id;
        // A tile arriving here has not had focus here, whatever its ID ranked before.
        self.focus_order.retain(|&id| id != slot_id);
        self.model.workspace.slots.push(slot);
        if let Some(tile) = recalled
            && self.layout.insert_remembered(slot_id, tile, slot_bundles)
        {
            self.fit = None;
        } else {
            self.sync_layout(anchor, mode, output);
        }
        self.invalidate_layout();
    }

    /// The slot a newly adopted window is inserted next to.
    pub(crate) const fn insertion_focus(&self) -> Option<crate::SlotId> {
        self.insertion_focus
    }

    pub(crate) fn remember_insertion_focus(&mut self, window: &PhysicalWindowId) {
        self.insertion_focus = self.slot_for_window(window);
        if let Some(slot) = self.insertion_focus {
            self.focus_order.retain(|&id| id != slot);
            self.focus_order.insert(0, slot);
        }
        self.prune_focus_order();
    }

    /// Drops closed or moved-out tiles, so an ID reused later starts unranked.
    fn prune_focus_order(&mut self) {
        let model = &self.model;
        self.focus_order.retain(|&id| model.slot(id).is_some());
    }

    /// How recently `window`'s tile had focus: 0 for the most recent, None for
    /// a tile not focused since Spaceman started (or not on this workspace).
    #[must_use]
    pub(crate) fn focus_recency(&self, window: &PhysicalWindowId) -> Option<usize> {
        let slot = self.slot_for_window(window)?;
        self.focus_order.iter().position(|&id| id == slot)
    }

    /// The requested layout and the fit on display, to make an edit again from the same start.
    pub(crate) fn layout_snapshot(&self) -> LayoutSnapshot {
        LayoutSnapshot {
            layout: self.layout.clone(),
            fit: self.fit.clone(),
        }
    }

    /// Put back a [`Self::layout_snapshot`]; slots and bindings are untouched.
    pub(crate) fn restore_layout_snapshot(&mut self, snapshot: LayoutSnapshot) {
        self.layout = snapshot.layout;
        self.fit = snapshot.fit;
        self.invalidate();
    }

    /// Commit an already-edited layout tree as the workspace's requested layout.
    pub(crate) fn commit_layout_tree(&mut self, layout: LayoutTree) {
        self.layout = layout;
        self.commit_layout();
    }

    pub(crate) fn layout(&self) -> &LayoutTree {
        &self.layout
    }

    pub(crate) fn root_axis(&self) -> crate::Axis {
        self.display_layout().root_axis()
    }

    pub(crate) fn restore_layout(&mut self, mut layout: LayoutTree) {
        layout.sync(layout.root_axis(), &self.model.workspace.slots);
        self.layout = layout;
        self.commit_layout();
    }

    /// Hands `from`'s slot (its id, weight and place) to `to`: the window a tab
    /// group shows once the tab `from` was is moved out of it.
    pub(crate) fn rebind_window(&mut self, from: &PhysicalWindowId, to: &PhysicalWindowId) -> bool {
        let Some(slot) = self
            .model
            .workspace
            .slots
            .iter_mut()
            .find(|slot| slot.bound_window() == Some(from))
        else {
            return false;
        };
        slot.binding = crate::BindingState::Bound(to.clone());
        self.invalidate_layout();
        true
    }

    /// Where `window`'s tile here was last asked to go and last seen.
    pub(crate) fn known_frames(&self, window: &PhysicalWindowId) -> Vec<crate::Rect> {
        let Some(slot) = self.slot_for_window(window) else {
            return Vec::new();
        };
        [
            self.evidence.previous_placements.get(&slot),
            self.evidence.previous_frames.get(&slot),
        ]
        .into_iter()
        .flatten()
        .copied()
        .collect()
    }

    pub(crate) fn slot_for_window(&self, window: &PhysicalWindowId) -> Option<crate::SlotId> {
        self.model
            .workspace
            .slots
            .iter()
            .find(|slot| slot.bound_window() == Some(window))
            .map(|slot| slot.id)
    }

    fn invalidate_layout(&mut self) {
        self.fit = None;
        self.insertion_focus = self
            .insertion_focus
            .filter(|&id| self.model.slot(id).is_some());
        self.prune_focus_order();
        self.invalidate();
    }

    fn commit_layout(&mut self) {
        self.invalidate_layout();
    }

    /// Bring the layout's leaves in step with the model's slots after one was
    /// added or removed. The layout alone holds the split axis and weights.
    fn sync_layout(
        &mut self,
        anchor: Option<crate::SlotId>,
        mode: LayoutMode,
        output: crate::Rect,
    ) {
        let shown = self
            .fit
            .as_ref()
            .and_then(|fit| fit.for_mode(mode))
            .and_then(FittedLayout::split);
        self.layout.sync_shown(
            self.layout.root_axis(),
            &self.model.workspace.slots,
            anchor,
            mode,
            output,
            shown,
        );
    }
}

#[cfg(test)]
mod tests {
    use crate::{
        AppInstanceId, AppObservation, NativeObservation, ObservedApplication, ObservedWindow,
        PhysicalWindowId, Rect,
    };

    use super::*;

    fn slot(id: u64) -> Slot {
        Slot {
            id: crate::SlotId(id),
            binding: crate::BindingState::Bound(PhysicalWindowId {
                app: AppInstanceId {
                    pid: 1,
                    launched_at: 1,
                },
                window_id: id as u32,
            }),
        }
    }

    #[test]
    fn new_window_joins_the_focused_nested_split() {
        let mut engine = Engine::default();
        for i in 1..=3 {
            engine.insert_slot(slot(i));
        }
        let windows = engine.bound_windows();
        assert!(engine.move_window_relative(&windows[0], &windows[1], crate::Direction::Up));
        engine.remember_insertion_focus(&windows[0]);
        let ticket = engine.begin_cycle();
        let columns = settings().with_layout(LayoutMode::Columns);
        engine
            .accept(ticket, &observation(ticket.cycle, 4), &columns)
            .unwrap();
        let output = crate::Rect {
            width: 1200,
            height: 800,
            ..crate::Rect::default()
        };
        let tiles = engine.layout.placements(output);
        assert_eq!(
            tiles.iter().map(|(s, _)| s.0).collect::<Vec<_>>(),
            [1, 4, 2, 3]
        );
        assert_eq!(tiles[0].1.width, 600);
        assert_eq!(tiles[1].1.width, 600);
        assert_eq!(
            tiles[3].1,
            crate::Rect {
                x: 600,
                width: 600,
                ..output
            }
        );
    }

    #[test]
    fn focus_recency_orders_tiles_and_ignores_floats() {
        let mut engine = Engine::default();
        for i in 1..=3 {
            engine.insert_slot(slot(i));
        }
        let windows = engine.bound_windows();
        assert_eq!(engine.focus_recency(&windows[1]), None);
        engine.remember_insertion_focus(&windows[2]);
        engine.remember_insertion_focus(&windows[1]);
        engine.remember_insertion_focus(&windows[0]);
        let float = PhysicalWindowId {
            app: AppInstanceId {
                pid: 9,
                launched_at: 1,
            },
            window_id: 99,
        };
        engine.remember_insertion_focus(&float);
        assert_eq!(engine.focus_recency(&windows[0]), Some(0));
        assert_eq!(engine.focus_recency(&windows[1]), Some(1));
        assert_eq!(engine.focus_recency(&windows[2]), Some(2));
        engine.remember_insertion_focus(&windows[2]);
        assert_eq!(engine.focus_recency(&windows[2]), Some(0));
        assert_eq!(engine.focus_recency(&windows[0]), Some(1));
    }

    #[test]
    fn a_reused_slot_id_starts_unranked() {
        let mut engine = Engine::default();
        for i in 1..=2 {
            engine.insert_slot(slot(i));
        }
        let windows = engine.bound_windows();
        engine.remember_insertion_focus(&windows[1]);
        engine.remember_insertion_focus(&windows[0]);
        assert_eq!(engine.focus_recency(&windows[1]), Some(1));
        assert!(engine.take_slot(&windows[1]).is_some());

        // A tile moved in from another workspace keeps its ID, here the closed tile's.
        let arriving = Slot {
            id: crate::SlotId(2),
            binding: crate::BindingState::Bound(PhysicalWindowId {
                app: AppInstanceId {
                    pid: 7,
                    launched_at: 1,
                },
                window_id: 70,
            }),
        };
        let window = arriving.bound_window().cloned().unwrap();
        engine.insert_slot(arriving);
        assert_eq!(engine.slot_for_window(&window), Some(crate::SlotId(2)));
        assert_eq!(engine.focus_recency(&window), None);
        assert_eq!(engine.focus_recency(&windows[0]), Some(0));
    }

    #[test]
    fn dwindle_splits_the_focused_tile_along_its_longer_side() {
        let mut engine = Engine::default();
        for i in 1..=3 {
            engine.insert_slot(slot(i));
        }
        let windows = engine.bound_windows();
        assert!(engine.move_window_relative(&windows[0], &windows[1], crate::Direction::Up));
        engine.remember_insertion_focus(&windows[0]);
        let output = crate::Rect {
            width: 1200,
            height: 800,
            ..crate::Rect::default()
        };
        let ticket = engine.begin_cycle();
        engine
            .accept(
                ticket,
                &observation(ticket.cycle, 4),
                &Settings::for_output(output),
            )
            .unwrap();
        // Tile 1 was 600x400 (wider than tall), so window 4 splits it horizontally.
        let tiles = engine.layout.placements(output);
        assert_eq!(
            tiles.iter().map(|(s, _)| s.0).collect::<Vec<_>>(),
            [1, 4, 2, 3]
        );
        assert_eq!(
            tiles[0].1,
            crate::Rect {
                x: 0,
                y: 0,
                width: 300,
                height: 400,
            }
        );
        assert_eq!(
            tiles[1].1,
            crate::Rect {
                x: 300,
                y: 0,
                width: 300,
                height: 400,
            }
        );
    }

    #[test]
    fn structural_layout_edits_commit_axis_and_slot_weights() {
        let mut engine = Engine::default();
        let slots = [slot(1), slot(2), slot(3)];
        let windows = slots
            .iter()
            .map(|slot| slot.bound_window().unwrap().clone())
            .collect::<Vec<_>>();
        for slot in slots {
            engine.insert_slot(slot);
        }
        let output = Rect {
            width: 1000,
            height: 800,
            ..Rect::default()
        };
        assert!(engine.resize_focused_tile(
            &windows[0],
            crate::ResizeDirection::Grow,
            50,
            &Settings::for_output(output),
            &WindowMinimums::new(),
        ));
        assert!(engine.create_implicit_split(&windows[1], crate::Direction::Up));
        assert_eq!(engine.layout().root_axis(), crate::Axis::Vertical);
        assert_eq!(engine.layout().weight(crate::SlotId(2)), Some(1));

        assert!(engine.move_window_relative(&windows[2], &windows[0], crate::Direction::Right));
        assert_eq!(engine.layout().weight(crate::SlotId(3)), Some(1));
    }

    #[test]
    fn implicit_split_returns_false_when_saved_shape_is_unchanged() {
        let output = Rect {
            width: 1000,
            height: 800,
            ..Rect::default()
        };
        for mode in [LayoutMode::Columns, LayoutMode::Dwindle] {
            let mut engine = Engine::default();
            engine.insert_slot_with(slot(1), mode, output, None);
            engine.insert_slot_with(slot(2), mode, output, Some(crate::SlotId(1)));
            let windows = engine.bound_windows();
            let before = engine.layout().clone();
            let revision = engine.revision();

            assert!(!engine.create_implicit_split(&windows[0], crate::Direction::Left));
            assert!(!engine.create_implicit_split(&windows[1], crate::Direction::Right));
            assert_eq!(engine.layout(), &before);
            assert_eq!(engine.revision(), revision);

            // Reversing the pair or re-orienting vertically changes the shape.
            assert!(engine.create_implicit_split(&windows[0], crate::Direction::Up));
            assert_eq!(engine.layout().root_axis(), crate::Axis::Vertical);
        }
    }

    #[test]
    fn grid_reflows_after_insert_and_remove_with_odd_gaps() {
        let mut engine = Engine::default();
        let output = Rect {
            width: 1203,
            height: 803,
            ..Rect::default()
        };
        let settings = Settings::for_output(output)
            .with_layout(LayoutMode::Grid)
            .spaced(crate::spacing::Spacing {
                inner: 7,
                ..crate::spacing::Spacing::NONE
            });
        for id in 1..=4 {
            engine.insert_slot_with(slot(id), LayoutMode::Grid, settings.canvas(), None);
        }
        let before = engine.placements(&settings);
        assert_eq!(
            before[1].frame.x - before[0].frame.x - before[0].frame.width,
            7
        );
        assert_eq!(before[2].frame.y - before[0].frame.height, 7);
        let ticket = engine.begin_cycle();
        let result = engine
            .accept(ticket, &observation(ticket.cycle, 5), &settings)
            .unwrap();
        let after = result.placements;
        assert_eq!(
            after.iter().map(|p| p.slot.0).collect::<Vec<_>>(),
            [1, 2, 3, 4, 5]
        );
        assert!(
            after
                .iter()
                .all(|p| p.frame.size_approximately_equals(after[0].frame, 0))
        );
        assert_eq!(after[4].frame.x, after[1].frame.x);
        let fifth = after[4].window.as_ref().unwrap();
        assert!(
            engine
                .take_slot_with(fifth, LayoutMode::Grid, settings.canvas())
                .is_some()
        );
        assert_eq!(engine.placements(&settings), before);
        assert!(!engine.resize_focused_tile(
            before[0].window.as_ref().unwrap(),
            crate::ResizeDirection::Grow,
            50,
            &settings,
            &WindowMinimums::new(),
        ));
    }

    #[test]
    fn grid_fit_uses_equal_cells_when_possible_and_never_changes_requested_layout() {
        let mut engine = Engine::default();
        let output = Rect {
            width: 1200,
            height: 800,
            ..Rect::default()
        };
        let settings = Settings::for_output(output).with_layout(LayoutMode::Grid);
        for id in 1..=4 {
            engine.insert_slot(slot(id));
        }
        let requested = engine.layout().clone();
        let first = engine.bound_windows()[0].clone();
        let mut minimums = WindowMinimums::from([(first.clone(), (850, 150))]);
        assert!(engine.fit_minimums(&settings, &minimums));
        assert!(
            engine
                .placements(&settings)
                .iter()
                .all(|p| p.frame.width == 1200 && p.frame.height == 200)
        );
        minimums.insert(first, (850, 500));
        assert!(engine.fit_minimums(&settings, &minimums));
        let fallback = engine.placements(&settings);
        assert_eq!(
            (fallback[0].frame.width, fallback[0].frame.height),
            (850, 500)
        );
        assert_eq!(engine.layout(), &requested);
        assert!(engine.fit_minimums(&settings, &WindowMinimums::new()));
        assert_eq!(engine.placements(&settings)[0].frame.width, 600);
    }

    #[test]
    fn grid_fallback_breaks_a_row_before_its_minimum_width_would_overflow() {
        let mut engine = Engine::default();
        let output = Rect {
            width: 1200,
            height: 800,
            ..Rect::default()
        };
        let settings = Settings::for_output(output).with_layout(LayoutMode::Grid);
        for id in 1..=3 {
            engine.insert_slot(slot(id));
        }
        let windows = engine.bound_windows();
        let minimums = WindowMinimums::from([
            (windows[0].clone(), (700, 300)),
            (windows[1].clone(), (700, 300)),
        ]);
        assert!(engine.fit_minimums(&settings, &minimums));
        let frames: Vec<_> = engine
            .placements(&settings)
            .into_iter()
            .map(|p| p.frame)
            .collect();
        assert_eq!((frames[0].width, frames[0].height), (1200, 400));
        assert_eq!((frames[1].width, frames[1].height), (700, 400));
        assert_eq!((frames[2].x, frames[2].y), (700, 400));
    }

    #[test]
    fn grid_uses_multiple_rows_when_a_tall_window_would_have_forced_columns() {
        let output = Rect {
            width: 1800,
            height: 1065,
            ..Rect::default()
        };
        let settings = Settings::for_output(output).with_layout(LayoutMode::Grid);
        let mut engine = Engine::default();
        for id in 1..=3 {
            engine.insert_slot(slot(id));
        }
        let windows = engine.bound_windows();
        let mut minimums = WindowMinimums::from([(windows[0].clone(), (400, 650))]);
        assert!(engine.fit_minimums(&settings, &minimums));
        let frames: Vec<_> = engine
            .placements(&settings)
            .into_iter()
            .map(|p| p.frame)
            .collect();
        assert_eq!(frames[0].height, 650);
        assert_eq!(frames[2].y, 650);

        // The minima now cannot all fit vertically. A best-effort projection
        // still has multiple rows rather than silently switching modes.
        minimums.extend(windows.into_iter().map(|window| (window, (400, 650))));
        assert!(engine.fit_minimums(&settings, &minimums));
        let frames: Vec<_> = engine
            .placements(&settings)
            .into_iter()
            .map(|p| p.frame)
            .collect();
        assert!(frames[2].y > frames[0].y);
    }

    #[test]
    fn grid_fallback_regroups_tall_windows_in_the_same_row_to_fit_vertically() {
        let output = Rect {
            width: 1800,
            height: 1065,
            ..Rect::default()
        };
        let settings = Settings::for_output(output).with_layout(LayoutMode::Grid);
        let mut engine = Engine::default();
        for id in 1..=4 {
            engine.insert_slot(slot(id));
        }
        let windows = engine.bound_windows();
        let minimums = WindowMinimums::from([
            (windows[1].clone(), (450, 650)),
            (windows[2].clone(), (450, 650)),
        ]);
        assert!(engine.fit_minimums(&settings, &minimums));
        let frames: Vec<_> = engine
            .placements(&settings)
            .into_iter()
            .map(|p| p.frame)
            .collect();
        assert_eq!(frames[1].y, frames[2].y);
        assert!(frames[1].y > frames[0].y);
        assert!(
            frames[1..3]
                .iter()
                .all(|f| f.width >= 450 && f.height >= 650)
        );
    }

    fn observation(cycle: u64, window_id: u32) -> NativeObservation {
        let app = AppInstanceId {
            pid: 10,
            launched_at: 1,
        };
        let window = PhysicalWindowId {
            app: app.clone(),
            window_id,
        };
        NativeObservation {
            cycle,
            mouse_down: false,
            applications: vec![AppObservation::Complete {
                app: ObservedApplication {
                    id: app,
                    bundle_id: "com.example.Editor".into(),
                },
                focused: Some(window.clone()),
                windows: vec![ObservedWindow {
                    id: window,
                    frame: Rect {
                        width: 100,
                        height: 100,
                        ..Rect::default()
                    },
                    resizable: true,
                    title: None,
                    document: None,
                }],
            }],
        }
    }

    fn settings() -> Settings {
        Settings {
            output: Rect {
                width: 100,
                height: 100,
                ..Rect::default()
            },
            frame_tolerance: 2,
            spacing: crate::spacing::Spacing::NONE,
            layout: LayoutMode::default(),
        }
    }

    #[test]
    fn accepted_cycle_commits_model_and_evidence() {
        let mut engine = Engine::default();
        engine.invalidate();
        let ticket = engine.begin_cycle();
        let result = engine.accept(ticket, &observation(ticket.cycle, 1), &settings());

        assert_eq!(result.unwrap().model.workspace.slots.len(), 1);
        assert_eq!(engine.model().workspace.slots.len(), 1);
    }

    #[test]
    fn invalidation_rejects_an_in_flight_cycle_without_mutation() {
        let mut engine = Engine::default();
        engine.invalidate();
        let ticket = engine.begin_cycle();
        engine.invalidate();

        let error = engine
            .accept(ticket, &observation(ticket.cycle, 1), &settings())
            .unwrap_err();
        assert_eq!(error.current_revision, 2);
        assert!(engine.model().workspace.slots.is_empty());
    }

    #[test]
    fn mismatched_observation_cycle_is_rejected() {
        let mut engine = Engine::default();
        let ticket = engine.begin_cycle();

        assert!(
            engine
                .accept(ticket, &observation(ticket.cycle + 1, 1), &settings())
                .is_err()
        );
    }

    #[test]
    fn newer_cycle_supersedes_an_older_ticket_in_the_same_revision() {
        let mut engine = Engine::default();
        let older = engine.begin_cycle();
        let current = engine.begin_cycle();

        assert!(
            engine
                .accept(older, &observation(older.cycle, 1), &settings())
                .is_err()
        );
        assert!(
            engine
                .accept(current, &observation(current.cycle, 1), &settings())
                .is_ok()
        );
    }

    #[test]
    fn accepted_ticket_cannot_be_committed_twice() {
        let mut engine = Engine::default();
        let ticket = engine.begin_cycle();
        let observation = observation(ticket.cycle, 1);

        assert!(engine.accept(ticket, &observation, &settings()).is_ok());
        assert!(engine.accept(ticket, &observation, &settings()).is_err());
    }

    #[test]
    fn reordering_a_window_invalidates_pending_work() {
        let first = PhysicalWindowId {
            app: AppInstanceId {
                pid: 1,
                launched_at: 1,
            },
            window_id: 1,
        };
        let second = PhysicalWindowId {
            window_id: 2,
            ..first.clone()
        };
        let mut engine = Engine::default();
        engine.insert_slot(Slot {
            id: crate::SlotId(1),
            binding: crate::BindingState::Bound(first.clone()),
        });
        engine.insert_slot(Slot {
            id: crate::SlotId(2),
            binding: crate::BindingState::Bound(second.clone()),
        });
        let pending = engine.begin_cycle();

        assert!(engine.swap_windows(&second, &first));
        assert_eq!(engine.bound_windows(), vec![second, first]);
        assert!(
            engine
                .accept(pending, &observation(pending.cycle, 1), &settings())
                .is_err()
        );
    }

    #[test]
    fn taking_a_slot_invalidates_pending_work() {
        let window = PhysicalWindowId {
            app: AppInstanceId {
                pid: 1,
                launched_at: 1,
            },
            window_id: 1,
        };
        let mut engine = Engine::default();
        engine.insert_slot(Slot {
            id: crate::SlotId(1),
            binding: crate::BindingState::Bound(window.clone()),
        });
        let pending = engine.begin_cycle();

        assert!(engine.take_slot(&window).is_some());
        assert!(
            engine
                .accept(pending, &observation(pending.cycle, 1), &settings())
                .is_err()
        );
        assert!(engine.model().workspace.slots.is_empty());
    }

    #[test]
    fn inserting_a_slot_invalidates_pending_work() {
        let mut engine = Engine::default();
        let pending = engine.begin_cycle();
        engine.insert_slot(Slot {
            id: crate::SlotId(1),
            binding: crate::BindingState::Bound(PhysicalWindowId {
                app: AppInstanceId {
                    pid: 1,
                    launched_at: 1,
                },
                window_id: 1,
            }),
        });

        assert!(
            engine
                .accept(pending, &observation(pending.cycle, 1), &settings())
                .is_err()
        );
        assert_eq!(engine.model().workspace.slots.len(), 1);
    }
}
