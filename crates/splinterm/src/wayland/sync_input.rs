//! Strictly Window-local, per-Dojo-tab synchronize-panes broadcast mode.
//!
//! Broadcasts keyboard input ONLY to visible tiled panes in the active Dojo for
//! which this Window ALREADY holds the controller lease. Never steals, reclaims,
//! or forces control, never broadcasts to floating panes or hidden tabs, and
//! auto-disengages on tab switch, modal/copy/search/quick-select open, handoff
//! pause, zoom, or whenever <= 1 controlled visible tiled pane remains.

use splinterm_core::SplintId;

/// Window-local synchronize-panes broadcast state for the active Dojo tab.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(super) struct SyncInputState {
    active: bool,
    /// Number of visible tiled panes receiving broadcast on the last evaluation.
    pane_count: usize,
}

/// Snapshot of conditions that determine whether synchronize-panes mode may
/// stay engaged on the active Dojo tab.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent safety guard conditions evaluated together"
)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct SyncInputGuard {
    pub(super) controlled_tiled_panes: usize,
    pub(super) focused_is_floating: bool,
    pub(super) focused_controlled: bool,
    pub(super) zoomed: bool,
    pub(super) modal_or_search_open: bool,
    pub(super) handoff_paused: bool,
}

impl SyncInputGuard {
    /// Whether synchronize-panes broadcast may remain (or become) active.
    #[must_use]
    pub(super) const fn allows_sync(self) -> bool {
        self.controlled_tiled_panes >= 2
            && !self.focused_is_floating
            && self.focused_controlled
            && !self.zoomed
            && !self.modal_or_search_open
            && !self.handoff_paused
    }
}

impl SyncInputState {
    #[must_use]
    pub(super) const fn is_active(self) -> bool {
        self.active
    }

    #[cfg(test)]
    #[must_use]
    pub(super) const fn pane_count(self) -> usize {
        self.pane_count
    }

    /// Toggles synchronize-panes mode for the active Dojo tab.
    ///
    /// Turning on succeeds only when `guard.allows_sync()` holds (>= 2 visible
    /// controlled tiled panes, no floating focus, no zoom/modal/search/handoff).
    /// Returns `true` when the active state changed.
    pub(super) fn toggle(&mut self, guard: SyncInputGuard) -> bool {
        if self.active {
            self.disengage()
        } else if guard.allows_sync() {
            self.active = true;
            self.pane_count = guard.controlled_tiled_panes;
            true
        } else {
            false
        }
    }

    /// Immediately disengages synchronize-panes mode (for example on tab switch,
    /// modal/copy/search open, or handoff pause). Returns `true` if it was active.
    pub(super) fn disengage(&mut self) -> bool {
        if !self.active {
            return false;
        }
        self.active = false;
        self.pane_count = 0;
        true
    }

    /// Reconciles sync-input state against current Window/Dojo guards.
    ///
    /// Auto-disengages whenever any safety precondition is violated (<= 1
    /// controlled visible tiled pane, floating pane focus, zoom, modal/search,
    /// or handoff pause). Returns `true` if `active` or `pane_count` changed.
    pub(super) fn reconcile(&mut self, guard: SyncInputGuard) -> bool {
        if !self.active {
            return false;
        }
        if !guard.allows_sync() {
            return self.disengage();
        }
        let changed = self.pane_count != guard.controlled_tiled_panes;
        self.pane_count = guard.controlled_tiled_panes;
        changed
    }
}

/// Computes the exact set of Splints that should receive broadcast input.
///
/// Only visible tiled panes in the active Dojo where this Window ALREADY holds
/// the controller lease are eligible. Returns an empty vector if sync mode is
/// inactive or if fewer than two controlled tiled panes are visible.
#[must_use]
pub(super) fn broadcast_targets(
    sync_active: bool,
    focused_is_floating: bool,
    visible_tiled_panes: &[(SplintId, bool)],
) -> Vec<SplintId> {
    if !sync_active || focused_is_floating {
        return Vec::new();
    }
    let targets: Vec<SplintId> = visible_tiled_panes
        .iter()
        .filter_map(|(splint_id, controlled)| (*controlled).then_some(*splint_id))
        .collect();
    if targets.len() >= 2 {
        targets
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid_guard(controlled_tiled_panes: usize) -> SyncInputGuard {
        SyncInputGuard {
            controlled_tiled_panes,
            focused_is_floating: false,
            focused_controlled: true,
            zoomed: false,
            modal_or_search_open: false,
            handoff_paused: false,
        }
    }

    #[test]
    fn toggle_requires_at_least_two_controlled_visible_tiled_panes() {
        let mut sync = SyncInputState::default();
        assert!(!sync.toggle(valid_guard(1)));
        assert!(!sync.is_active());

        assert!(sync.toggle(valid_guard(3)));
        assert!(sync.is_active());
        assert_eq!(sync.pane_count(), 3);

        assert!(sync.toggle(valid_guard(3)));
        assert!(!sync.is_active());
        assert_eq!(sync.pane_count(), 0);
    }

    #[test]
    fn auto_disengages_on_modal_handoff_zoom_floating_or_low_controlled_count() {
        let cases = [
            SyncInputGuard {
                controlled_tiled_panes: 1,
                ..valid_guard(2)
            },
            SyncInputGuard {
                focused_is_floating: true,
                ..valid_guard(2)
            },
            SyncInputGuard {
                focused_controlled: false,
                ..valid_guard(2)
            },
            SyncInputGuard {
                zoomed: true,
                ..valid_guard(2)
            },
            SyncInputGuard {
                modal_or_search_open: true,
                ..valid_guard(2)
            },
            SyncInputGuard {
                handoff_paused: true,
                ..valid_guard(2)
            },
        ];
        for guard in cases {
            let mut sync = SyncInputState::default();
            assert!(sync.toggle(valid_guard(2)));
            assert!(sync.reconcile(guard), "guard should disengage: {guard:?}");
            assert!(!sync.is_active());
        }
    }

    #[test]
    fn broadcast_targets_includes_only_controlled_visible_tiled_panes() {
        let a = SplintId::new();
        let b = SplintId::new();
        let viewer = SplintId::new();
        let panes = [(a, true), (viewer, false), (b, true)];

        assert_eq!(broadcast_targets(true, false, &panes), vec![a, b]);
        assert!(broadcast_targets(false, false, &panes).is_empty());
        assert!(broadcast_targets(true, true, &panes).is_empty());
        assert!(broadcast_targets(true, false, &[(a, true), (viewer, false)]).is_empty());
    }
}
