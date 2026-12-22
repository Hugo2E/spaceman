use super::*;
use crate::config::DispositionPatch;
use crate::journal::PlacementSource;
use crate::workspace::{FloatCause, Residency};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum FrozenWindowAffinity {
    Owned(WorkspaceId),
    PendingReplacement(WorkspaceId),
    AmbiguousReplacement,
    Floating,
    ExplicitRoute(WorkspaceId),
    /// The window a `move-tab` detach opened, sent to its target ahead of any
    /// route rule, or the tab an app's own detach moved out of its group (#756).
    DetachedTab(WorkspaceId),
    /// The app's existing workspace, or a remembered placement a relaunched
    /// application's window claimed.
    Inferred(WorkspaceId),
    /// Newly opened window adopted onto the currently focused empty monitor.
    FocusedEmptyDisplay(WorkspaceId),
    CurrentDisplay,
    /// Never tiled, owned, or parked (ignore rule or parking exemption).
    Ignored,
}

/// A float sent to `workspace` from wherever it opened (`observed`).
pub(super) struct FloatHome {
    pub(super) window: crate::PhysicalWindowId,
    pub(super) workspace: WorkspaceId,
    pub(super) observed: crate::Rect,
    pub(super) resizable: bool,
    /// Where a recalled floating placement had it.
    pub(super) remembered: Option<crate::Rect>,
    /// Roll back hidden-workspace float residency when the initial park fails
    /// (false for detached tabs, whose one-shot target was already consumed).
    pub(super) rollback_on_fail: bool,
}

pub(super) struct FrozenAffinityPolicy {
    pub(super) windows: HashMap<crate::PhysicalWindowId, FrozenWindowAffinity>,
    /// Floats this observation gave a workspace (a route, a recall, a detached tab); routing
    /// brings each onto its workspace's display before reconciliation.
    pub(super) float_homes: Vec<FloatHome>,
    pub(super) visible_workspaces: HashSet<WorkspaceId>,
    /// A visible Fullscreen Layout workspace that gained a tiled window during
    /// affinity healing or pre-reconcile routing.
    pub(super) fullscreen_hud: Option<WorkspaceId>,
    /// Apps with an incoming native tab held mid-handoff: every display skips them this
    /// cycle, so neither the tile it is replacing nor its focus history changes (#706).
    pub(super) held_apps: HashSet<crate::AppInstanceId>,
    /// When a held handoff gives up and routes the window as new, or an omitted float rechecks.
    pub(super) handoff_recheck: Option<Instant>,
    /// `settings.float_new_windows` candidates deferred into `reconcile_display` because their
    /// app had a missing or `Unresolved` tiled slot on that workspace: if reconciliation binds or
    /// reserves them as a native-tab replacement they stay tiled; if it emits `WindowInserted`,
    /// `reconcile_display` converts them to manual floats before any frame is written (#905).
    pub(super) deferred_default_floats: HashSet<crate::PhysicalWindowId>,
    /// `(bundle_id, claimant_window, target)` triples settled after `route_before_reconcile`.
    pub(super) launch_candidates: Vec<(String, crate::PhysicalWindowId, WorkspaceId)>,
}

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    pub(super) fn freeze_window_affinities(
        &mut self,
        observation: &crate::NativeObservation,
        visible: &[ResolvedWorkspace],
        outputs: &macos::DisplayOutputs,
        server_snapshot: Option<&HashMap<u32, crate::Rect>>,
        parked_before: &HashSet<crate::PhysicalWindowId>,
    ) -> Result<FrozenAffinityPolicy, String> {
        let empty_server_frames = HashMap::new();
        let server_frames = server_snapshot.unwrap_or(&empty_server_frames);
        // Read once, and shared across absent-app floats, Complete snapshots, and hidden tiles.
        let mut onscreen_frames = None;
        if self.workspaces.floating_entries().next().is_some() {
            let observed_apps: HashSet<_> = observation
                .applications
                .iter()
                .map(crate::AppObservation::app_id)
                .collect();
            let floating_apps = self
                .workspaces
                .floating_entries()
                .map(|(window, _)| window.app.clone())
                .collect::<HashSet<_>>();
            for app in floating_apps {
                if !self.backend.is_process_running(&app) {
                    let windows = self.workspaces.floating_windows_for_app(&app);
                    if self.window_server_lists_app_window(&windows) {
                        log_event!(
                            "keeping floating {app:?}: incarnation lookup failed but \
                             the window server still lists its windows"
                        );
                        continue;
                    }
                    let mut parked = Vec::new();
                    for window in windows {
                        log_event!("forget floating {:?}: app exited", window);
                        if self.parked.contains_key(&window) {
                            parked.push(window.clone());
                        }
                        self.retire_floating_window(&window);
                    }
                    if !parked.is_empty() {
                        self.restore_windows(parked);
                    }
                } else if !observed_apps.contains(&app) {
                    // Resident apps (1Password, menu-bar utilities) stay running with zero
                    // on-screen windows after their last window closes, so `snapshot` stops
                    // listing them. A live minimized, hidden, parked, or other-Space float is
                    // still listed by `OptionAll`; one the window server dropped is closed.
                    for window in self.workspaces.floating_windows_for_app(&app) {
                        if self.parked.contains_key(&window) {
                            if self.parked.summon_destination(&window).is_none() {
                                self.omitted_windows.remove(&window);
                            }
                        } else if let Some(frames) = server_snapshot {
                            if frames.contains_key(&window.window_id) {
                                if self
                                    .omitted_windows
                                    .get(&window)
                                    .is_some_and(Omission::is_off_desktop)
                                    || (self.space_slide_just_settled()
                                        && !self.backend.confirms_set_aside(&window)
                                        && self.omitted_float_is_on_another_desktop(
                                            &window,
                                            frames,
                                            &mut onscreen_frames,
                                        ))
                                {
                                    // Left on another macOS desktop (#768).
                                } else {
                                    self.omitted_windows.remove(&window);
                                }
                            } else {
                                log_event!(
                                    "forget floating {:?}: not in window server and not parked",
                                    window
                                );
                                self.retire_floating_window(&window);
                            }
                        }
                    }
                }
            }
        }
        let has_floating = self.workspaces.floating_entries().next().is_some();
        self.forget_exited_apps_on_hidden_workspaces(visible);

        self.close_recalls();
        // Before any new instance below is considered: a relaunch's new
        // process can appear in the same observation that reports the old
        // one terminated.
        self.note_absent_departures(observation);
        let empty_adoption = self.focused_empty_adoption_target(observation, visible);
        let mut affinities = HashMap::new();
        let mut float_homes = Vec::new();
        let mut fullscreen_hud = None;
        let mut holds = super::tab_handoff::HandoffHolds::default();
        let mut deferred_default_floats = HashSet::new();
        let mut launch_candidates = Vec::new();
        if let Some(frames) = server_snapshot {
            let workspaces = &self.workspaces;
            self.released_set_aside_tiles.retain(|window| {
                frames.contains_key(&window.window_id) && workspaces.residency(window).is_none()
            });
        }
        let hidden_tabs = super::hidden_tab::HiddenTabEvidence {
            visible,
            server_frames,
            parked_before,
        };
        for application in &observation.applications {
            let crate::AppObservation::Complete {
                app,
                focused,
                windows,
            } = application
            else {
                if let crate::AppObservation::Terminated { app } = application {
                    self.clear_pending_launch_claimant_for_app(app);
                }
                continue;
            };
            if has_floating {
                let floating_windows = self.workspaces.floating_windows_for_app(&app.id);
                for window in floating_windows {
                    let pending_summon = self.parked.summon_destination(&window).is_some();
                    if windows.iter().any(|observed| observed.id == window)
                        || (self.parked.contains_key(&window) && !pending_summon)
                    {
                        self.omitted_windows.remove(&window);
                    } else if server_frames.contains_key(&window.window_id)
                        && self.backend.confirms_set_aside(&window)
                    {
                        // Minimized (⌘M) or its app hidden (⌘H): set aside, not closed. It
                        // keeps its float, so restoring it brings it back floating (#699).
                        self.note_set_aside_app(&window.app);
                        self.omitted_windows.remove(&window);
                    } else if self.hand_float_to_incoming_tab(
                        &app.bundle_id,
                        &window,
                        windows,
                        server_frames,
                    ) {
                        // The tab group now shows another tab, which keeps the float (#747).
                        self.omitted_windows.remove(&window);
                    } else if pending_summon {
                        // Summon still awaiting window-server confirmation: keep its
                        // Scratchpad residency until confirmed or handed off (#765).
                        self.omitted_windows.remove(&window);
                    } else if self.omitted_float_is_on_another_desktop(
                        &window,
                        server_frames,
                        &mut onscreen_frames,
                    ) {
                        // Left on the desktop a Space slide left; its omission entry
                        // remembers that until the window is observed again (#768).
                    } else if self.omitted_float_awaits_incoming_tab(
                        &window,
                        server_frames,
                        &mut holds.recheck,
                    ) {
                        // Ordered out while another tab of its group is still settling (#765).
                    } else if server_snapshot.is_some()
                        && !self.omitted_float_is_settling(
                            &window,
                            &mut onscreen_frames,
                            &mut holds.recheck,
                        )
                    {
                        log_event!("forget floating {:?}: not observed and not parked", window);
                        self.retire_floating_window(&window);
                    }
                }
            }
            self.prepare_recall(app, windows, visible);
            let detached_tab = self
                .claim_detached_tab(app, windows)
                .or_else(|| self.claim_app_detached_tab(app, focused.as_ref(), windows, visible));
            let mut app_owns_window = self.workspaces.app_owns_windows(&app.id);
            let mut app_owns_tiled = self.workspaces.app_holds_route(&app.id);
            let mut app_launch_satisfied = false;
            let mut launch_claimant = self.sync_pending_launch_claimant(&app.bundle_id, windows);
            for window in windows {
                if let Some(ws) = self.heal_reappeared_window(window, visible, server_frames) {
                    fullscreen_hud = Some(ws);
                }
                if self.parked.contains_key(&window.id)
                    && matches!(
                        self.workspaces.residency(&window.id),
                        Some(Residency::Scratchpad { shown_on: None, .. })
                    )
                {
                    // Still hidden in the scratchpad (re-parked or settling); only an
                    // honored reappearance clears its parked record and lets it adopt.
                    affinities.insert(window.id.clone(), FrozenWindowAffinity::Ignored);
                    continue;
                }
                // A window that already holds a tile keeps it while it temporarily looks
                // non-resizable (an attached window-modal sheet), and a tile rule tiles it
                // whatever it looks like: user rule ⊕ built-in default ⊕ window traits.
                let tiled = self.workspaces.workspace_of(&window.id).is_some();
                let launch = self.resolve_launch_disposition(
                    &app.bundle_id,
                    window,
                    app_owns_window,
                    app_owns_tiled,
                    app_launch_satisfied,
                    &mut launch_claimant,
                );
                let rules = launch.rules;
                let patch = rules.over(DispositionPatch::traits(window.resizable, tiled));
                if patch.is_ignored() {
                    self.release_ignored_window(&window.id);
                    affinities.insert(window.id.clone(), FrozenWindowAffinity::Ignored);
                    continue;
                }
                // An agent restart restores every float without saying why it floated, so its
                // first observation hands it to a matching float rule (removing the rule then
                // tiles it again, #160) or keeps it floating by hand. A float set by hand this
                // session stays manual whatever its rules say (#493). A window no workspace owns
                // yet floats by hand when the setup tour or a recalled placement floated it.
                self.workspaces
                    .settle_restored_float(&window.id, rules.floats());
                let recalled = self.memory.recalled(&window.id).cloned();
                let recalled_float = rules.management.is_none()
                    && recalled
                        .as_ref()
                        .is_some_and(|placement| placement.floating);
                let float_blocked = if self.config.float_new_windows() {
                    patch.floats()
                } else {
                    rules.floats()
                };
                let by_hand = self.workspaces.is_manual_float(&window.id)
                    || (self.workspaces.residency(&window.id).is_none()
                        && !float_blocked
                        && (self.arranged_float(&window.id) || recalled_float));
                let mut floating = patch.floats() || by_hand;
                let recalled_tile = recalled
                    .as_ref()
                    .is_some_and(|placement| !placement.floating);
                let was_released_tile = self.is_released_tile(&window.id) || recalled_tile;
                let default_float = self.should_default_float(
                    &window.id,
                    rules.management,
                    floating,
                    recalled.is_some(),
                );
                let mut cause = if by_hand || default_float {
                    FloatCause::Manual
                } else {
                    FloatCause::Automatic
                };
                if floating {
                    if let Some(owner) = self.workspaces.workspace_of(&window.id) {
                        self.forget_window(owner, &window.id);
                        self.workspaces
                            .float_former_tile(window.id.clone(), owner, cause);
                    }
                } else if let Some(prev_ws) = self.workspaces.floating_workspace_of(&window.id) {
                    if self.config.float_new_windows()
                        && rules.management.is_none()
                        && !recalled_tile
                        && self.arranged_target(&window.id).is_none()
                        && !self.workspaces.is_former_tile(&window.id)
                    {
                        self.workspaces
                            .float(window.id.clone(), prev_ws, FloatCause::Manual);
                        app_owns_tiled = true;
                        floating = true;
                        cause = FloatCause::Manual;
                    } else {
                        self.workspaces.forget_floating(&window.id);
                    }
                }
                let mut float_home = |runtime: &mut Self, target, frame, rollback_on_fail| {
                    runtime.workspaces.float(window.id.clone(), target, cause);
                    float_homes.push(FloatHome {
                        window: window.id.clone(),
                        workspace: target,
                        observed: window.frame,
                        resizable: window.resizable,
                        remembered: frame,
                        rollback_on_fail,
                    });
                    FrozenWindowAffinity::Floating
                };
                // Routed or empty-display adopted only from a managed display holding its center:
                // a window on an unmanaged display or centered between displays stays out (#730).
                let on_managed_display = visible.iter().any(|resolved| {
                    self.scope.manages_selector(&resolved.selector)
                        && resolved.screen.contains_center(window.frame)
                });
                let mut routed_launch_target = None;
                let affinity = if let Some(owner) = self.workspaces.workspace_of(&window.id) {
                    FrozenWindowAffinity::Owned(owner)
                } else if let Some((_, target)) = detached_tab
                    .as_ref()
                    .filter(|(detached, _)| *detached == window.id)
                {
                    app_owns_window = true;
                    if floating || default_float {
                        app_owns_tiled |= cause == FloatCause::Manual;
                        float_home(self, *target, None, false)
                    } else {
                        app_owns_tiled = true;
                        FrozenWindowAffinity::DetachedTab(*target)
                    }
                } else if !launch.force_route
                    && let Some(deadline) =
                        self.hold_float_tab_handoff(&app.bundle_id, window, windows)
                {
                    // Opened over its app's float that is still listed: a native tab
                    // mid-handoff, held until the outgoing tab hands its float over (#747).
                    holds.record(&window.id, deadline)
                } else if !floating
                    && let Some(owner) = self.claim_moved_tab_tile(
                        &app.bundle_id,
                        window,
                        windows,
                        server_frames,
                        &mut onscreen_frames,
                    )
                {
                    // The tab its group shows in place of a tile just moved away (#759).
                    app_owns_window = true;
                    app_owns_tiled = true;
                    FrozenWindowAffinity::Owned(owner)
                } else if !floating
                    && let Some(owner) = self.claim_hidden_tab_tile(
                        &app.bundle_id,
                        window,
                        windows,
                        &hidden_tabs,
                        &mut onscreen_frames,
                    )
                {
                    // The selected tab of a group whose tile is on a hidden workspace (#753).
                    app_owns_window = true;
                    app_owns_tiled = true;
                    FrozenWindowAffinity::Owned(owner)
                } else if !floating
                    && let Some(affinity) = {
                        let mut reserved = self.workspaces.replacement_workspaces(&window.id);
                        reserved.next().map(|workspace| {
                            if reserved.next().is_some() {
                                FrozenWindowAffinity::AmbiguousReplacement
                            } else {
                                FrozenWindowAffinity::PendingReplacement(workspace)
                            }
                        })
                    }
                {
                    if default_float {
                        deferred_default_floats.insert(window.id.clone());
                    }
                    affinity
                } else if floating && self.workspaces.floating_workspace_of(&window.id).is_some() {
                    FrozenWindowAffinity::Floating
                } else if floating && let Some(placement) = recalled.as_ref() {
                    app_owns_window = true;
                    app_owns_tiled |= cause == FloatCause::Manual;
                    let source = if patch.home.is_some() {
                        PlacementSource::Rule
                    } else {
                        PlacementSource::Recall
                    };
                    self.note_placement(&window.id, source, placement.workspace);
                    float_home(
                        self,
                        placement.workspace,
                        placement.floating.then_some(placement.frame),
                        true,
                    )
                } else if default_float && !on_managed_display {
                    FrozenWindowAffinity::CurrentDisplay
                } else if default_float
                    && !launch.force_route
                    && app_owns_tiled
                    && let Some(tab_affinity) = self.defer_default_float_for_tab(
                        app,
                        window,
                        patch.home,
                        focused.as_ref(),
                        windows,
                        visible,
                        &mut onscreen_frames,
                        &mut holds,
                        &mut deferred_default_floats,
                    )
                {
                    tab_affinity
                } else if floating || default_float {
                    let routes_all = self.config.routes_every_window(&app.bundle_id, window);
                    let route_taken = !launch.force_route
                        && if default_float {
                            app_owns_tiled
                        } else {
                            app_owns_window
                        };
                    let resolved_home = patch.home.map(|raw| {
                        self.resolve_route_workspace(raw, window.frame, visible, outputs)
                    });
                    let routed = resolved_home.filter(|target| {
                        on_managed_display
                            && (!route_taken || routes_all)
                            && self
                                .scope
                                .manages_selector(self.workspaces.assignment(*target))
                    });
                    if let Some(target) = routed {
                        routed_launch_target = launch.routed_target(target);
                        app_owns_window = true;
                        app_owns_tiled |= cause == FloatCause::Manual;
                        log_event!("route floating {:?} -> workspace {}", window.id, target);
                        self.note_placement(&window.id, PlacementSource::Rule, target);
                        float_home(self, target, None, true)
                    } else if let Some(empty_ws) = self.adopt_on_focused_empty(
                        empty_adoption.as_ref(),
                        on_managed_display,
                        true,
                        &app.bundle_id,
                        &app.id,
                        window,
                        focused.as_ref(),
                        windows,
                        visible,
                    ) {
                        app_owns_window = true;
                        app_owns_tiled |= cause == FloatCause::Manual;
                        log_event!(
                            "adopt floating {:?} -> focused empty workspace {}",
                            window.id,
                            empty_ws
                        );
                        self.note_placement(&window.id, PlacementSource::Active, empty_ws);
                        self.focus.set_empty_choice(None);
                        self.record_focused_workspace(empty_ws);
                        let affinity = float_home(self, empty_ws, None, true);
                        let reported = self.backend.focused_window();
                        if reported.as_ref() == Some(&window.id)
                            || self.request_focus(&window.id, [reported])
                        {
                            self.focus.note_shown_focus(window.id.clone(), empty_ws);
                        }
                        affinity
                    } else if let Some(resolved) = visible
                        .iter()
                        .find(|resolved| resolved.screen.contains_center(window.frame))
                    {
                        app_owns_window = true;
                        app_owns_tiled |= cause == FloatCause::Manual;
                        log_event!(
                            "adopt floating {:?} -> workspace {}",
                            window.id,
                            resolved.workspace
                        );
                        self.workspaces
                            .float(window.id.clone(), resolved.workspace, cause);
                        self.note_placement(
                            &window.id,
                            PlacementSource::Active,
                            resolved.workspace,
                        );
                        FrozenWindowAffinity::Floating
                    } else {
                        FrozenWindowAffinity::CurrentDisplay
                    }
                } else if let Some(target) = self.arranged_target(&window.id) {
                    // The setup tour's plan placed this open window: a route for it alone.
                    app_owns_window = true;
                    app_owns_tiled = true;
                    FrozenWindowAffinity::ExplicitRoute(target)
                } else if let Some(raw_target) = patch.home {
                    let target = if self.config.per_display_workspaces()
                        && raw_target.pool() == Some(0)
                        && let Some(recalled_ws) = recalled
                            .as_ref()
                            .map(|placement| placement.workspace)
                            .filter(|&ws| {
                                ws.canonical() == raw_target
                                    && self.workspaces.is_enabled(ws)
                                    && self.scope.manages_selector(self.workspaces.assignment(ws))
                            }) {
                        recalled_ws
                    } else {
                        self.resolve_route_workspace(raw_target, window.frame, visible, outputs)
                    };
                    if !self
                        .scope
                        .manages_selector(self.workspaces.assignment(target))
                    {
                        return Err(format!(
                            "window rule routes to unmanaged workspace {}",
                            target
                        ));
                    }
                    let routes_all = self.config.routes_every_window(&app.bundle_id, window);
                    if !launch.force_route
                        && app_owns_tiled
                        && routes_all
                        && self.replaces_native_tab(
                            &app.bundle_id,
                            window,
                            focused.as_ref(),
                            windows,
                            visible,
                        )
                    {
                        FrozenWindowAffinity::CurrentDisplay
                    } else if !launch.force_route
                        && app_owns_tiled
                        && routes_all
                        && let Some(deadline) =
                            self.hold_tab_handoff(window, focused.as_ref(), windows, visible)
                    {
                        holds.record(&window.id, deadline)
                    } else if !app_owns_tiled || routes_all || launch.force_route {
                        routed_launch_target = launch.routed_target(target);
                        app_owns_window = true;
                        app_owns_tiled = true;
                        FrozenWindowAffinity::ExplicitRoute(target)
                    } else if let Some(deadline) = self.hold_non_routed_tab_handoff(
                        window,
                        focused.as_ref(),
                        windows,
                        visible,
                        &mut onscreen_frames,
                    ) {
                        holds.record(&window.id, deadline)
                    } else if let Some(empty_ws) = self.adopt_on_focused_empty(
                        empty_adoption.as_ref(),
                        on_managed_display,
                        false,
                        &app.bundle_id,
                        &app.id,
                        window,
                        focused.as_ref(),
                        windows,
                        visible,
                    ) {
                        app_owns_window = true;
                        app_owns_tiled = true;
                        FrozenWindowAffinity::FocusedEmptyDisplay(empty_ws)
                    } else {
                        FrozenWindowAffinity::CurrentDisplay
                    }
                } else if app_owns_tiled
                    && let Some(deadline) = self.hold_non_routed_tab_handoff(
                        window,
                        focused.as_ref(),
                        windows,
                        visible,
                        &mut onscreen_frames,
                    )
                {
                    // Mid native-tab handoff on a non-routed app (#763).
                    holds.record(&window.id, deadline)
                } else {
                    app_owns_window = true;
                    app_owns_tiled = true;
                    if let Some(placement) = recalled.as_ref() {
                        FrozenWindowAffinity::Inferred(placement.workspace)
                    } else if let Some(home) = self.fullscreen_home(&window.id) {
                        // Back from native fullscreen: home to the workspace it
                        // left, not whichever one is active now (#884).
                        FrozenWindowAffinity::Inferred(home)
                    } else if let Some(empty_ws) = self.adopt_on_focused_empty(
                        empty_adoption.as_ref(),
                        on_managed_display,
                        false,
                        &app.bundle_id,
                        &app.id,
                        window,
                        focused.as_ref(),
                        windows,
                        visible,
                    ) {
                        FrozenWindowAffinity::FocusedEmptyDisplay(empty_ws)
                    } else {
                        FrozenWindowAffinity::CurrentDisplay
                    }
                };
                let floated = self.workspaces.floating_workspace_of(&window.id).is_some();
                if was_released_tile && floated {
                    self.workspaces.mark_former_tile(window.id.clone());
                }
                self.workspaces.set_rule_pinned(&window.id, patch.pins());
                let (claimed_affinity, expected_target) = match affinity {
                    FrozenWindowAffinity::ExplicitRoute(ws) => (true, Some(ws)),
                    FrozenWindowAffinity::DetachedTab(ws) => (false, Some(ws)),
                    _ => ((rules.floats() || default_float) && floated, None),
                };
                app_launch_satisfied |= !app_launch_satisfied
                    && self.note_pending_launch_window(
                        app,
                        &window.id,
                        launch.target,
                        routed_launch_target,
                        expected_target,
                        claimed_affinity,
                        &mut launch_claimant,
                        &mut launch_candidates,
                    );
                affinities.insert(window.id.clone(), affinity);
            }
        }
        self.tab_handoffs
            .retain(|window, _| holds.windows.contains(window));
        Ok(FrozenAffinityPolicy {
            held_apps: holds.windows.iter().map(|w| w.app.clone()).collect(),
            handoff_recheck: holds.recheck,
            deferred_default_floats,
            launch_candidates,
            windows: affinities,
            float_homes,
            visible_workspaces: visible.iter().map(|resolved| resolved.workspace).collect(),
            fullscreen_hud,
        })
    }

    /// Whether `window` is the incoming native tab of one of its app's tiles on the visible
    /// workspace it opened over, so reconciling that workspace binds it to the tile's slot.
    /// A rule that routes every new window leaves it there instead of sending it to the
    /// rule's workspace (#509).
    #[expect(
        clippy::too_many_arguments,
        reason = "checks managed-display, app-focus, and native-tab invariants together"
    )]
    fn adopt_on_focused_empty(
        &mut self,
        empty_adoption: Option<&(WorkspaceId, Option<AppInstanceId>)>,
        on_managed_display: bool,
        floating: bool,
        bundle_id: &str,
        app_id: &AppInstanceId,
        window: &crate::ObservedWindow,
        focused: Option<&crate::PhysicalWindowId>,
        windows: &[crate::ObservedWindow],
        visible: &[ResolvedWorkspace],
    ) -> Option<WorkspaceId> {
        let (empty_ws, only_app) = empty_adoption?;
        if !on_managed_display
            || only_app
                .as_ref()
                .is_some_and(|target_app| target_app != app_id)
        {
            return None;
        }
        if !floating && self.replaces_native_tab(bundle_id, window, focused, windows, visible) {
            return None;
        }
        Some(*empty_ws)
    }

    /// Hidden workspaces are not reconciled, so an app that quit while its
    /// windows were parked would otherwise keep their tiles until the
    /// workspace was shown again.
    fn forget_exited_apps_on_hidden_workspaces(&mut self, visible: &[ResolvedWorkspace]) {
        let mut running = HashMap::new();
        for workspace in WorkspaceId::all_slots() {
            if visible
                .iter()
                .any(|resolved| resolved.workspace == workspace)
            {
                continue;
            }
            let apps = self
                .workspaces
                .app_instances(workspace)
                .cloned()
                .collect::<HashSet<_>>();
            for app in apps {
                let alive = *running
                    .entry(app.clone())
                    .or_insert_with(|| self.backend.is_process_running(&app));
                if alive {
                    continue;
                }
                let windows = self
                    .workspaces
                    .engine(workspace)
                    .model()
                    .workspace
                    .slots
                    .iter()
                    .filter(|slot| slot.belongs_to(&app))
                    .map(|slot| slot.identity_window().clone())
                    .collect::<Vec<_>>();
                // A failed incarnation lookup is not proof of exit (#735). A window ID
                // belongs to the process that created it and dies with it, so the window
                // server itself (read directly, without asking `NSRunningApplication`)
                // still listing one of these windows under the app's pid means the app
                // is alive.
                if self.window_server_lists_app_window(&windows) {
                    log_event!(
                        "workspace {workspace}: keeping {app:?}: incarnation lookup failed but \
                         the window server still lists its windows"
                    );
                    running.insert(app, true);
                    continue;
                }
                self.note_departure(&app);
                let canvas = self.known_workspace_canvas(workspace);
                self.workspaces
                    .forget_app_with(workspace, &app, self.config.layout(), canvas);
                for window in &windows {
                    self.forget_window(workspace, window);
                }
                self.known_apps[workspace.index()].remove(&app);
                log_event!(
                    "workspace {workspace}: forgot {app:?}: app exited while hidden ({} tile(s))",
                    windows.len()
                );
                let parked = windows
                    .into_iter()
                    .filter(|window| self.parked.contains_key(window))
                    .collect();
                self.restore_windows(parked);
            }
        }
    }

    fn retire_floating_window(&mut self, window: &crate::PhysicalWindowId) {
        self.workspaces.forget_floating(window);
        self.omitted_windows.remove(window);
        self.parked.forget_heals(window);
        self.inaccessible_since.remove(window);
        self.float_frames.remove(window);
    }

    /// Whether the window server lists any of `windows` under its app's pid.
    fn window_server_lists_app_window(&mut self, windows: &[crate::PhysicalWindowId]) -> bool {
        windows
            .iter()
            .any(|window| self.backend.window_server_frame(window).is_some())
    }
}
