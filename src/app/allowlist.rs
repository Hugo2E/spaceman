//! The opt-in window allowlist. Incomplete rule evidence must not retire an
//! existing tile or move a window merely because we could not read its title.

use super::*;

impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    /// Before commands can use an old ownership list, release windows we can
    /// prove are now ignored. Keep their parked records for normal recovery.
    pub(super) fn release_ignored_owned_windows(&mut self) {
        if !self.config.ignore_unmatched_windows() {
            return;
        }
        let owned: HashSet<_> = WorkspaceId::all_slots()
            .flat_map(|workspace| self.workspaces.windows(workspace))
            .chain(
                self.workspaces
                    .scratchpad()
                    .entries()
                    .iter()
                    .map(|entry| entry.window.clone()),
            )
            .collect();
        for window in owned {
            let frame = self.parked.get(&window).copied().unwrap_or_default();
            if self.allowlist_ignores_unobserved(&window, frame) {
                self.release_ignored_window(&window);
            }
        }
    }

    pub(super) fn allowlist_ignores_unobserved(
        &mut self,
        window: &crate::PhysicalWindowId,
        frame: crate::Rect,
    ) -> bool {
        if !self.config.ignore_unmatched_windows() {
            return false;
        }
        if self
            .bundle_id(&window.app)
            .is_some_and(|bundle| !self.config.has_title_rules(bundle))
        {
            return self
                .bundle_disposition(window, frame)
                .is_some_and(crate::config::DispositionPatch::is_ignored);
        }
        self.stale_window_ignored(window, frame) == Some(true)
    }

    /// Release parked windows covered by the allowlist so the standard orphan
    /// recovery brings them back without discarding durable recovery records.
    pub(super) fn release_ignored_parked_windows(&mut self) {
        if !self.config.ignore_unmatched_windows() {
            return;
        }
        let parked: Vec<_> = self
            .parked
            .iter()
            .filter(|(window, _)| {
                self.workspaces.workspace_of_any(window).is_some()
                    || self.workspaces.scratchpad().contains(window)
            })
            .map(|(window, frame)| (window.clone(), *frame))
            .collect();
        for (window, frame) in parked {
            if self.allowlist_ignores_unobserved(&window, frame) {
                self.release_ignored_window(&window);
            }
        }
    }

    pub(super) fn release_ignored_window(&mut self, window: &crate::PhysicalWindowId) {
        if self.workspaces.scratchpad().contains(window) {
            self.leave_scratchpad(window);
        }
        if let Some(owner) = self.workspaces.workspace_of_any(window) {
            log_event!("release {:?} from workspace {}: ignored", window, owner);
            self.forget_window(owner, window);
        }
    }

    /// AX snapshots report both missing and temporarily unreadable titles as
    /// `None`. When the rules need the answer, check it through the rule probe
    /// and keep the app unavailable until a complete observation can decide.
    pub(super) fn resolve_allowlist_titles(&mut self, observation: &mut crate::NativeObservation) {
        if !self.config.ignore_unmatched_windows() {
            return;
        }
        use crate::AppObservation;
        for application in &mut observation.applications {
            let AppObservation::Complete { app, windows, .. } = application else {
                continue;
            };
            if !self.config.has_title_rules(&app.bundle_id) {
                continue;
            }
            for window in windows.iter_mut().filter(|window| window.title.is_none()) {
                match self.backend.window_rule_probe(&window.id) {
                    Some(probe) if probe.resolved => window.title = probe.title,
                    _ => {
                        *application = AppObservation::Unavailable {
                            app: app.id.clone(),
                            error: "could not read a window title for its rules".into(),
                        };
                        break;
                    }
                }
            }
        }
    }
}
