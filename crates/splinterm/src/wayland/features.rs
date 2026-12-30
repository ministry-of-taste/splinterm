//! Wave 4 Wayland UI feature wiring: floating scratchpad panes, layout surgery,
//! synchronize-panes broadcast, Quick-Select hints, OSC 133/9;4 integration,
//! GNOME CSD & status bar, cursor-shape pointer polish, remote reconnect banner,
//! and hybrid GPU presentation.

use std::time::{Duration, Instant};

use anyhow::Result;
use smithay_client_toolkit::reexports::protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;
use smithay_client_toolkit::seat::{
    keyboard::{KeyEvent, Keysym},
    pointer::{BTN_LEFT, PointerEvent, PointerEventKind},
};
use splinterm_core::{Axis, DojoId, FloatingSplint, RotateDirection, SplintId, SplitSide};
use splinterm_protocol::{PromptJumpDirection, SearchMode, TerminalProgressState};
use tokio::sync::mpsc::Sender;
use wayland_client::QueueHandle;

use crate::{
    chrome_template::TemplateContext,
    endpoint::EndpointId,
    frontend::{BoundedTextEditor, WindowCommand, WindowPaneOptions, WindowTopologyCommand},
    geometry::{Rect, logical_extent_to_buffer},
    keymap::ActionId,
    pane::{FloatingPaneLayout, PaneSplit},
    remote_session::RemoteSessionStatus,
    renderer::{
        ChromeSurface, ChromeText, ChromeTextStyle, CursorPresentation, FloatingPaneFrame,
        HintBadgePalette, ProgressBarEdge, ProgressBarPalette, RemoteOriginPill,
        RemoteOriginPillPalette, SnapshotOverlays, SyncPanesBanner, chrome_panel_palette,
        fill_rect, paint_floating_pane_frame, paint_hint_badges, paint_progress_bar,
        paint_remote_origin_pill, paint_snapshot_overlays, paint_snapshot_region_presented,
        paint_sync_pane_border_tint, paint_sync_panes_banner, strip_bounds, sync_pane_border_color,
    },
    tab::WindowTabKey,
};

use super::{
    App, PaneView, apply_theme, csd, encode_bracketed_paste, quick_select, rect_contains,
    selection_display_bounds, sync_input, tabs,
};

/// Maximum interval between two clicks on the same pane divider to equalize to `500/500`.
pub(super) const DIVIDER_DOUBLE_CLICK_WINDOW: Duration = Duration::from_millis(400);

/// Outcome of attempting GPU frame presentation for one `App::draw` pass.
#[cfg(feature = "gpu")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum GpuFrameResult {
    /// GPU swapchain presented and committed the `wl_surface`.
    Presented,
    /// Transient swapchain condition (`SurfaceOutdated`/`SurfaceTimeout`);
    /// swapchain was reconfigured without committing and a redraw is queued.
    RetryAfterReconfigure,
    /// Caller should render and commit via CPU SHM on this frame.
    UseCpuShm,
}

/// Resolves an ASCII alphanumeric Quick-Select hint key from Wayland XKB state.
///
/// Inspects `keysym` first so `Ctrl+<label>` works even when XKB translates
/// `utf8` into a control character (`\x01`..`\x1a`), and accepts both ASCII
/// letters and digits (`0`–`9`) for custom `[hints] alphabet` configurations.
/// Returns `(lowercase_ascii, uppercase_shifted)`.
pub(super) fn quick_select_char_from_key(
    keysym: Keysym,
    utf8: Option<&str>,
) -> Option<(char, bool)> {
    let raw = keysym.raw();
    if let Ok(byte) = u8::try_from(raw) {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() {
            return Some((char::from(byte), false));
        }
        if byte.is_ascii_uppercase() {
            return Some((char::from(byte).to_ascii_lowercase(), true));
        }
    }
    utf8.and_then(|text| text.chars().next())
        .filter(char::is_ascii_alphanumeric)
        .map(|ch| (ch.to_ascii_lowercase(), ch.is_ascii_uppercase()))
}

/// In-copy-mode `/` (forward) and `?` (backward) search input state.
#[derive(Clone, Debug)]
pub(super) struct CopyModeSearchState {
    pub(super) editor: Option<BoundedTextEditor>,
    pub(super) forward: bool,
    pub(super) last_query: String,
    pub(super) last_forward: bool,
}

impl CopyModeSearchState {
    pub(super) fn begin(forward: bool) -> Self {
        Self {
            editor: Some(BoundedTextEditor::new(
                String::new(),
                splinterm_protocol::MAX_SEARCH_QUERY_BYTES,
                splinterm_protocol::MAX_SEARCH_QUERY_BYTES,
                false,
            )),
            forward,
            last_query: String::new(),
            last_forward: forward,
        }
    }

    pub(super) fn editing(&self) -> bool {
        self.editor.is_some()
    }
}

/// Checks whether a second click on `split` qualifies as a double-click equalize gesture.
pub(super) fn divider_double_click_equalize(
    last: &mut Option<(Instant, PaneSplit)>,
    split: PaneSplit,
    now: Instant,
) -> bool {
    if let Some((previous_at, previous_split)) = *last
        && previous_split == split
        && now.saturating_duration_since(previous_at) <= DIVIDER_DOUBLE_CLICK_WINDOW
    {
        *last = None;
        return true;
    }
    *last = Some((now, split));
    false
}

/// Resolves the desired Wayland `wp_cursor_shape_v1` shape from pointer context.
pub(super) const fn resolve_cursor_shape(
    over_divider: Option<Axis>,
    over_clickable: bool,
    over_terminal: bool,
) -> Shape {
    if let Some(axis) = over_divider {
        return match axis {
            Axis::Horizontal => Shape::ColResize,
            Axis::Vertical => Shape::RowResize,
        };
    }
    if over_clickable {
        return Shape::Pointer;
    }
    if over_terminal {
        return Shape::Text;
    }
    Shape::Default
}

/// Collects tiled leaf Splint IDs in pre-order.
fn collect_layout_splint_ids(node: &splinterm_core::LayoutNode, out: &mut Vec<SplintId>) {
    match node {
        splinterm_core::LayoutNode::Leaf(splint) => out.push(splint.id),
        splinterm_core::LayoutNode::Branch { first, second, .. } => {
            collect_layout_splint_ids(first, out);
            collect_layout_splint_ids(second, out);
        }
    }
}

/// Picks the next or previous tiled leaf Splint relative to `focused` in pre-order.
pub(super) fn adjacent_tiled_splint(
    layout: &splinterm_core::LayoutNode,
    focused: SplintId,
    forward: bool,
) -> Option<SplintId> {
    let mut leaves = Vec::new();
    collect_layout_splint_ids(layout, &mut leaves);
    if leaves.len() < 2 {
        return None;
    }
    let index = leaves.iter().position(|&id| id == focused)?;
    let target = if forward {
        (index + 1) % leaves.len()
    } else {
        index.checked_sub(1).unwrap_or(leaves.len() - 1)
    };
    Some(leaves[target])
}

/// Alpha-blends a straight RGBA tint over a premultiplied BGRA8 canvas rectangle.
fn blend_tint_rect(
    canvas: &mut [u8],
    canvas_width: u32,
    canvas_height: u32,
    rect: Rect,
    rgba: [u8; 4],
) {
    let alpha = u32::from(rgba[3]);
    if alpha == 0 || rect.width == 0 || rect.height == 0 {
        return;
    }
    let inv = 255 - alpha;
    let x_end = rect.x.saturating_add(rect.width).min(canvas_width);
    let y_end = rect.y.saturating_add(rect.height).min(canvas_height);
    for y in rect.y.min(canvas_height)..y_end {
        let row = usize::try_from(y).unwrap_or(0) * usize::try_from(canvas_width).unwrap_or(0);
        for x in rect.x.min(canvas_width)..x_end {
            let offset = (row + usize::try_from(x).unwrap_or(0)) * 4;
            if offset + 4 > canvas.len() {
                break;
            }
            canvas[offset] =
                u8::try_from((u32::from(rgba[2]) * alpha + u32::from(canvas[offset]) * inv) / 255)
                    .unwrap_or(u8::MAX);
            canvas[offset + 1] = u8::try_from(
                (u32::from(rgba[1]) * alpha + u32::from(canvas[offset + 1]) * inv) / 255,
            )
            .unwrap_or(u8::MAX);
            canvas[offset + 2] = u8::try_from(
                (u32::from(rgba[0]) * alpha + u32::from(canvas[offset + 2]) * inv) / 255,
            )
            .unwrap_or(u8::MAX);
            canvas[offset + 3] =
                u8::try_from((alpha + (u32::from(canvas[offset + 3]) * inv) / 255).min(255))
                    .unwrap_or(u8::MAX);
        }
    }
}

/// Formats the search mode indicator badges (`[Aa]` / `[.*]`) shown in the search strip.
pub(super) fn search_mode_badge(case_sensitive: bool, mode: SearchMode) -> Option<String> {
    let mut parts = Vec::with_capacity(2);
    if case_sensitive {
        parts.push("[Aa]");
    }
    if mode == SearchMode::Regex {
        parts.push("[.*]");
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

/// Formats a remote reconnect banner message and whether an explicit interactive
/// `"Reconnect"` trigger button should be offered.
pub(super) fn remote_status_banner(
    endpoint: &EndpointId,
    status: &RemoteSessionStatus,
) -> Option<(String, Option<String>)> {
    let profile = endpoint.remote_profile()?;
    match status {
        RemoteSessionStatus::Connected { .. } => None,
        RemoteSessionStatus::Reconnecting { attempt, .. } => Some((
            format!("Remote ({profile}): reconnecting (attempt {attempt})…"),
            None,
        )),
        RemoteSessionStatus::NeedsInteractiveAuth { reason, .. } => Some((
            format!("Remote ({profile}): authentication required — {reason} [Reconnect]"),
            Some(profile.to_owned()),
        )),
        RemoteSessionStatus::Disconnected { reason, .. } => Some((
            format!("Remote ({profile}): disconnected — {reason} [Reconnect]"),
            Some(profile.to_owned()),
        )),
    }
}

impl App {
    /// Returns whether `splint_id` is a floating scratchpad pane in the active tab.
    pub(super) fn is_floating_splint(&self, splint_id: SplintId) -> bool {
        self.panes
            .floating
            .iter()
            .any(|item| item.splint.id == splint_id)
    }

    /// Computes z-ordered visible floating pane rectangles inside the active terminal content area.
    pub(super) fn computed_floating_layout(&self) -> Option<FloatingPaneLayout> {
        if self.panes.floating.is_empty() || self.modal.trusted_consent.is_some() {
            return None;
        }
        let area = self.content_rect();
        let (cell_w, cell_h) = self
            .panes
            .pane
            .snapshot_frame
            .as_ref()
            .and_then(|frame| {
                Some((
                    super::buffer_to_logical_ceil(frame.cell_width(), self.surface.scale_120)
                        .ok()?,
                    super::buffer_to_logical_ceil(frame.cell_height(), self.surface.scale_120)
                        .ok()?,
                ))
            })
            .unwrap_or((8, 16));
        let frame_pad = 6_u32;
        let min_w = cell_w.saturating_mul(16).max(64);
        let min_h = cell_h.saturating_mul(4).max(48);
        FloatingPaneLayout::compute(
            &self.panes.floating,
            area,
            frame_pad,
            frame_pad,
            min_w,
            min_h,
        )
        .ok()
        .filter(|layout| !layout.is_empty())
    }

    /// Returns the topmost visible floating pane covering `point` in logical pixels.
    pub(super) fn floating_pane_at_point(&self, point: (f64, f64)) -> Option<SplintId> {
        self.computed_floating_layout()?.hit_test(point)
    }

    /// Returns the logical content rectangle for `splint_id`, checking floating panes
    /// above tiled panes.
    pub(super) fn pane_rect_for_splint(&self, splint_id: SplintId) -> Option<Rect> {
        if let Some(floating) = self.computed_floating_layout()
            && let Some(rect) = floating.rect(splint_id)
        {
            return Some(rect);
        }
        self.computed_pane_layout()?.rect(splint_id)
    }

    /// Handles pointer events on the GNOME/Mutter CSD fallback titlebar.
    pub(super) fn handle_csd_pointer(&mut self, event: &PointerEvent) -> bool {
        let Some(layout) = self.surface.csd.titlebar_layout(self.surface.logical_width) else {
            return false;
        };
        let hit = layout.hit_test(event.position);
        match event.kind {
            PointerEventKind::Press {
                button: BTN_LEFT,
                serial,
                ..
            } => match hit {
                Some(csd::CsdHitTarget::CloseButton) => {
                    self.surface.csd.close_pressed = true;
                    true
                }
                Some(csd::CsdHitTarget::DragArea) => {
                    let is_double = self.surface.csd.note_drag_click(Instant::now());
                    if is_double {
                        if self.surface.csd.maximized {
                            self.surface.window.unset_maximized();
                        } else {
                            self.surface.window.set_maximized();
                        }
                    } else if let Some(seat) = &self.input.pointer_seat {
                        self.surface.window.move_(seat, serial);
                    }
                    true
                }
                None => false,
            },
            PointerEventKind::Release {
                button: BTN_LEFT, ..
            } => {
                if self.surface.csd.close_pressed {
                    self.surface.csd.close_pressed = false;
                    if hit == Some(csd::CsdHitTarget::CloseButton) {
                        if let Some(commands) = &self.tab_state.topology_commands {
                            let _ = commands.try_send(WindowTopologyCommand::CloseWindow);
                        }
                        self.scheduling
                            .request_exit(crate::diagnostics::ExitClass::CleanUserClose);
                    }
                    return true;
                }
                hit.is_some()
            }
            PointerEventKind::Motion { .. } | PointerEventKind::Enter { .. } => {
                let hovered = hit == Some(csd::CsdHitTarget::CloseButton);
                if let Some(serial) = self.input.last_pointer_serial
                    && hit.is_some()
                {
                    self.set_cursor_shape(
                        serial,
                        if hovered {
                            Shape::Pointer
                        } else {
                            Shape::Default
                        },
                    );
                }
                hit.is_some()
            }
            PointerEventKind::Leave { .. } => {
                if self.surface.csd.close_pressed {
                    self.surface.csd.close_pressed = false;
                    self.presentation.full_redraw = true;
                }
                false
            }
            PointerEventKind::Press { .. }
            | PointerEventKind::Release { .. }
            | PointerEventKind::Axis { .. } => hit.is_some(),
        }
    }

    /// Handles clicks on the remote reconnect banner's explicit `"Reconnect"` button.
    pub(super) fn handle_remote_reconnect_pointer(&mut self, event: &PointerEvent) -> bool {
        let Some((profile, rect)) = self.tab_state.remote_reconnect_button.clone() else {
            return false;
        };
        if !rect_contains(rect, event.position) {
            return false;
        }
        // Status and tab selection can change before the next frame.
        // Consume a stale click without prompting for the previous host.
        let active = &self.tab_state.active_endpoint;
        if active.remote_profile() != Some(profile.as_str())
            || !matches!(
                self.tab_state.remote_status(active),
                Some(
                    RemoteSessionStatus::NeedsInteractiveAuth { .. }
                        | RemoteSessionStatus::Disconnected { .. }
                )
            )
        {
            self.tab_state.remote_reconnect_button = None;
            return true;
        }
        match event.kind {
            PointerEventKind::Press {
                button: BTN_LEFT, ..
            } => {
                let _ = self.send_topology_command(WindowTopologyCommand::ReconnectRemote {
                    profile,
                    interactive: true,
                });
                self.presentation.full_redraw = true;
                true
            }
            PointerEventKind::Motion { .. } | PointerEventKind::Enter { .. } => {
                if let Some(serial) = self.input.last_pointer_serial {
                    self.set_cursor_shape(serial, Shape::Pointer);
                }
                true
            }
            _ => true,
        }
    }

    /// Handles keyboard `"Reconnect"` (`Enter` or `r`) when the active remote tab
    /// is paused awaiting explicit interactive authentication.
    pub(super) fn handle_remote_reconnect_key(&mut self, event: &KeyEvent) -> bool {
        let Some(profile) = self
            .tab_state
            .active_endpoint
            .remote_profile()
            .map(str::to_owned)
        else {
            return false;
        };
        let needs_auth = matches!(
            self.tab_state
                .remote_status(&self.tab_state.active_endpoint),
            Some(
                RemoteSessionStatus::NeedsInteractiveAuth { .. }
                    | RemoteSessionStatus::Disconnected { .. }
            )
        );
        if !needs_auth || self.explorer.focused() || self.panes.pane.search.input.is_some() {
            return false;
        }
        let plain =
            !self.input.modifiers.ctrl && !self.input.modifiers.alt && !self.input.modifiers.logo;
        if plain
            && matches!(
                event.keysym,
                Keysym::Return | Keysym::KP_Enter | Keysym::r | Keysym::R
            )
        {
            let _ = self.send_topology_command(WindowTopologyCommand::ReconnectRemote {
                profile,
                interactive: true,
            });
            self.presentation.full_redraw = true;
            return true;
        }
        false
    }

    /// Sets the `wp_cursor_shape_v1` pointer cursor shape if it changed.
    pub(super) fn set_cursor_shape(&mut self, serial: u32, shape: Shape) {
        if self.input.last_cursor_shape == Some(shape) {
            return;
        }
        if let Some(device) = &self.input.cursor_shape_device {
            device.set_shape(serial, shape);
            self.input.last_cursor_shape = Some(shape);
        }
    }

    /// Updates the pointer cursor shape based on what currently sits under `position`.
    pub(super) fn update_pointer_cursor(&mut self, position: (f64, f64), serial: u32) {
        if self.input.cursor_shape_device.is_none() {
            return;
        }
        if let Some(drag) = self.input.divider_drag {
            self.set_cursor_shape(
                serial,
                resolve_cursor_shape(Some(drag.split.axis), false, false),
            );
            return;
        }
        let floating_covers = self.floating_pane_at_point(position).is_some();
        let over_divider = if !floating_covers && !self.modal.input_modal_open() {
            self.computed_pane_layout()
                .and_then(|layout| layout.split_at(position, 6))
                .map(|split| split.axis)
        } else {
            None
        };
        let over_tab_strip = self
            .tab_state
            .tab_strip_layout
            .as_ref()
            .is_some_and(|layout| tabs::tab_strip_hit_test_key(layout, position).is_some());
        let over_reconnect = self
            .tab_state
            .remote_reconnect_button
            .as_ref()
            .is_some_and(|(_, rect)| rect_contains(*rect, position));
        let over_ctrl_url = self.input.modifiers.ctrl && self.panes.pane.hovered_url.is_some();
        let over_clickable = over_tab_strip || over_reconnect || over_ctrl_url;
        let over_terminal = !over_clickable && rect_contains(self.content_rect(), position);
        self.set_cursor_shape(
            serial,
            resolve_cursor_shape(over_divider, over_clickable, over_terminal),
        );
    }

    /// Computes the current synchronize-panes safety guard snapshot.
    pub(super) fn sync_input_guard(&self) -> sync_input::SyncInputGuard {
        let visible_tiled_ids: std::collections::HashSet<SplintId> = self
            .computed_pane_layout()
            .map(|layout| layout.panes.into_iter().map(|p| p.splint_id).collect())
            .unwrap_or_default();
        let controlled_tiled_panes = std::iter::once(&self.panes.pane)
            .chain(self.panes.inactive_panes.iter())
            .filter(|pane| {
                pane.controller_active
                    && pane
                        .commands
                        .as_ref()
                        .is_some_and(|commands| !commands.is_closed())
                    && pane.snapshot.as_ref().is_some_and(|s| {
                        visible_tiled_ids.contains(&s.splint_id)
                            && !self.is_floating_splint(s.splint_id)
                    })
            })
            .count();
        let focused_is_floating = self
            .panes
            .focused_splint()
            .is_some_and(|id| self.is_floating_splint(id));
        sync_input::SyncInputGuard {
            controlled_tiled_panes,
            focused_is_floating,
            focused_controlled: self.panes.pane.controller_active
                && self
                    .panes
                    .pane
                    .commands
                    .as_ref()
                    .is_some_and(|commands| !commands.is_closed()),
            zoomed: self.presentation.zoomed_splint.is_some(),
            modal_or_search_open: self.modal.input_modal_open()
                || self.modal.copy_mode.is_some()
                || self.modal.quick_select.is_some()
                || self.modal.trusted_consent.is_some()
                || self.panes.pane.search.input.is_some(),
            handoff_paused: self.handoff_paused(),
        }
    }

    /// Sends synthetic Kitty key-up events to controlled background tiled panes
    /// before synchronize-panes mode disengages so none remain stuck with held keys.
    fn settle_sync_input_receivers(&mut self) {
        if !self.input.sync_input.is_active() || self.pty_input_blocked() {
            return;
        }
        let targets: Vec<_> = self
            .panes
            .inactive_panes
            .iter()
            .filter_map(|pane| {
                if !pane.controller_active {
                    return None;
                }
                let commands = pane
                    .commands
                    .as_ref()
                    .filter(|commands| !commands.is_closed())?
                    .clone();
                let modes = pane.snapshot.as_ref()?.input_modes;
                Some((commands, modes))
            })
            .collect();
        let mut delivered = true;
        for (commands, modes) in targets {
            delivered &= self.input.terminal_keys.settle_receiver(
                self.input.modifiers,
                &super::input::terminal_keys::Target {
                    commands: &commands,
                    generation: self.input.input_generation,
                    modes,
                },
            );
        }
        if !delivered {
            self.window_notice(super::INPUT_DROPPED_NOTICE);
        }
    }

    /// Disengages synchronize-panes mode, settling any held Kitty keys on
    /// background receivers first while PTY input is still permitted.
    pub(super) fn disengage_sync_input(&mut self) -> bool {
        if !self.input.sync_input.is_active() {
            return false;
        }
        self.settle_sync_input_receivers();
        self.input.sync_input.disengage()
    }

    /// Reconciles synchronize-panes mode against all auto-disengage invariants.
    pub(super) fn reconcile_sync_input(&mut self) -> bool {
        let guard = self.sync_input_guard();
        if self.input.sync_input.is_active() && !guard.allows_sync() {
            self.settle_sync_input_receivers();
        }
        if self.input.sync_input.reconcile(guard) {
            self.presentation.full_redraw = true;
            return true;
        }
        false
    }

    /// Toggles synchronize-panes mode for the active Dojo tab.
    pub(super) fn toggle_sync_input(&mut self) -> bool {
        let guard = self.sync_input_guard();
        if self.input.sync_input.is_active() {
            self.settle_sync_input_receivers();
        }
        let _ = self.input.sync_input.toggle(guard);
        self.presentation.full_redraw = true;
        true
    }

    /// Returns the list of visible tiled pane command senders that should receive
    /// broadcast input when synchronize-panes mode is active (NEVER steals control,
    /// NEVER includes floating panes or uncontrolled panes).
    pub(super) fn sync_broadcast_targets(
        &self,
    ) -> Vec<(
        SplintId,
        Sender<WindowCommand>,
        splinterm_protocol::TerminalInputModes,
    )> {
        let visible_tiled_ids: std::collections::HashSet<SplintId> = self
            .computed_pane_layout()
            .map(|layout| layout.panes.into_iter().map(|p| p.splint_id).collect())
            .unwrap_or_default();
        let focused_is_floating = self
            .panes
            .focused_splint()
            .is_some_and(|id| self.is_floating_splint(id));
        let panes: Vec<(SplintId, bool)> = std::iter::once(&self.panes.pane)
            .chain(self.panes.inactive_panes.iter())
            .filter_map(|pane| {
                let id = pane.snapshot.as_ref()?.splint_id;
                if !visible_tiled_ids.contains(&id) || self.is_floating_splint(id) {
                    return None;
                }
                Some((
                    id,
                    pane.controller_active
                        && pane
                            .commands
                            .as_ref()
                            .is_some_and(|commands| !commands.is_closed()),
                ))
            })
            .collect();
        let ids = sync_input::broadcast_targets(
            self.input.sync_input.is_active(),
            focused_is_floating,
            &panes,
        );
        ids.into_iter()
            .filter_map(|id| {
                let pane = self.pane_for_splint(id)?;
                Some((
                    id,
                    pane.commands.as_ref()?.clone(),
                    pane.snapshot.as_ref()?.input_modes,
                ))
            })
            .collect()
    }

    /// Opens the Quick-Select / Hint modal over the currently displayed snapshot.
    pub(super) fn open_quick_select(&mut self) -> bool {
        if self.modal.input_modal_open()
            || self.modal.trusted_consent.is_some()
            || self.modal.copy_mode.is_some()
        {
            return false;
        }
        let Some(display) = self.panes.display_snapshot_cow() else {
            return false;
        };
        let Some(state) =
            quick_select::QuickSelectState::scan(&display, &self.presentation.hints_config)
        else {
            return false;
        };
        self.disengage_sync_input();
        self.input.prefix_state.clear();
        self.modal.quick_select = Some(state);
        self.presentation.full_redraw = true;
        true
    }

    /// Closes the Quick-Select / Hint modal if open.
    pub(super) fn close_quick_select(&mut self) -> bool {
        if self.modal.quick_select.take().is_some() {
            self.presentation.full_redraw = true;
            return true;
        }
        false
    }

    /// Handles one keyboard press inside the Quick-Select / Hint modal.
    pub(super) fn handle_quick_select_key(
        &mut self,
        event: &KeyEvent,
        queue_handle: &QueueHandle<Self>,
        serial: u32,
    ) {
        if self.modal.quick_select.is_none() {
            return;
        }
        match event.keysym {
            Keysym::Escape => {
                self.close_quick_select();
                return;
            }
            Keysym::BackSpace => {
                if let Some(state) = self.modal.quick_select.as_mut()
                    && state.backspace()
                {
                    self.presentation.full_redraw = true;
                }
                return;
            }
            _ => {}
        }
        if self.input.modifiers.alt || self.input.modifiers.logo {
            return;
        }
        let Some((ch, uppercase)) = quick_select_char_from_key(event.keysym, event.utf8.as_deref())
        else {
            return;
        };
        let paste_requested = self.input.modifiers.shift || uppercase;
        let open_requested = self.input.modifiers.ctrl;
        let outcome = self
            .modal
            .quick_select
            .as_mut()
            .map_or(quick_select::QuickSelectOutcome::Cancel, |state| {
                state.push_char(ch, paste_requested, open_requested)
            });
        match outcome {
            quick_select::QuickSelectOutcome::Redraw => {
                self.presentation.full_redraw = true;
            }
            quick_select::QuickSelectOutcome::Cancel => {
                self.close_quick_select();
            }
            quick_select::QuickSelectOutcome::Copy(text) => {
                self.close_quick_select();
                self.publish_text_to_clipboard(text, queue_handle, serial);
            }
            quick_select::QuickSelectOutcome::Paste(text) => {
                self.close_quick_select();
                self.paste_text_to_controlled_pane(&text);
            }
            quick_select::QuickSelectOutcome::OpenUrl(url) => {
                self.close_quick_select();
                Self::open_validated_url(&url);
            }
        }
    }

    /// Publishes an explicit UTF-8 string (e.g. from Quick-Select or OSC 133 command output)
    /// to the Wayland clipboard.
    pub(super) fn publish_text_to_clipboard(
        &mut self,
        text: String,
        queue_handle: &QueueHandle<Self>,
        serial: u32,
    ) {
        if text.is_empty() {
            return;
        }
        self.panes.pane.selected_text = Some(text.into_bytes());
        self.publish_clipboard(queue_handle, serial, false);
    }

    /// Pastes text into the focused pane ONLY if this Window currently holds the
    /// controller lease and PTY input is not blocked.
    pub(super) fn paste_text_to_controlled_pane(&mut self, text: &str) {
        if text.is_empty() || !self.panes.pane.controller_active || self.pty_input_blocked() {
            return;
        }
        let bytes =
            encode_bracketed_paste(text.as_bytes(), self.panes.input_modes().bracketed_paste);
        self.send_input(bytes);
    }

    /// Opens a URL with `xdg-open` ONLY if it passes `crate::hints::is_allowed_url`
    /// (`http://`, `https://`, `mailto:`).
    pub(super) fn open_validated_url(url: &str) {
        if !crate::hints::is_allowed_url(url) {
            return;
        }
        let _ =
            crate::child_spawn::spawn(|| std::process::Command::new("xdg-open").arg(url).spawn());
    }

    /// Sends an OSC 133 `JumpPrompt` command for the focused pane.
    pub(super) fn jump_prompt(&mut self, direction: PromptJumpDirection) {
        let from_row_id = self
            .panes
            .display_snapshot_cow()
            .and_then(|display| display.visible_rows.first().and_then(|row| row.row_id));
        self.send_command(WindowCommand::JumpPrompt {
            direction,
            from_row_id,
        });
    }

    /// Requests the last OSC 133 command output for clipboard copy.
    pub(super) fn request_copy_last_command_output(&mut self) {
        self.send_command(WindowCommand::LastCommandOutput {
            prompt_row_id: None,
        });
    }

    /// Opens the focused pane's scrollback in `$EDITOR` inside a local floating scratchpad.
    pub(super) fn open_scrollback_in_editor(&mut self) -> Result<()> {
        let Some(snapshot) = self.panes.pane.snapshot.as_ref() else {
            return Ok(());
        };
        let command = WindowTopologyCommand::OpenScrollbackInEditor {
            endpoint: self.tab_state.active_endpoint.clone(),
            dojo_id: self.tab_state.active_dojo_id(),
            splint_id: snapshot.splint_id,
            incarnation: snapshot.incarnation,
        };
        self.send_topology_command(command)
    }

    /// Opens the inline remote profile chooser configured to attach the chosen
    /// remote profile as a tab inside this Window (`OpenRemoteProfile`).
    pub(super) fn open_remote_tab_chooser(&mut self) -> Result<()> {
        if self.modal.input_modal_open() || self.modal.trusted_consent.is_some() {
            return Ok(());
        }
        self.disengage_sync_input();
        self.show_remote_profiles()?;
        self.modal.remote_profile_open_in_tab = true;
        Ok(())
    }

    /// Dispatches all 8 layout surgery actions and all 3 floating scratchpad actions.
    #[allow(clippy::too_many_lines)]
    pub(super) fn dispatch_layout_or_floating_action(&mut self, action: ActionId) -> Result<()> {
        if self.tab_state.topology_commands.is_none() {
            return Ok(());
        }
        let endpoint = self.tab_state.active_endpoint.clone();
        let dojo_id = self.tab_state.active_dojo_id();
        let focused = self.panes.focused_splint();
        let command = match action {
            ActionId::SwapPanePrev | ActionId::SwapPaneNext => {
                let (Some(layout), Some(first)) = (&self.panes.layout, focused) else {
                    return Ok(());
                };
                let Some(second) =
                    adjacent_tiled_splint(layout, first, action == ActionId::SwapPaneNext)
                else {
                    return Ok(());
                };
                WindowTopologyCommand::SwapSplints {
                    dojo_id,
                    first,
                    second,
                }
            }
            ActionId::RotateDojoForward => WindowTopologyCommand::RotateDojo {
                dojo_id,
                direction: RotateDirection::Forward,
            },
            ActionId::RotateDojoBackward => WindowTopologyCommand::RotateDojo {
                dojo_id,
                direction: RotateDirection::Backward,
            },
            ActionId::TransposeSplit => {
                let Some(target) = focused else {
                    return Ok(());
                };
                WindowTopologyCommand::TransposeSplit { dojo_id, target }
            }
            ActionId::EqualizeDojo => WindowTopologyCommand::EqualizeDojo { dojo_id },
            ActionId::BreakPaneToDojo => {
                let Some(target) = focused else {
                    return Ok(());
                };
                WindowTopologyCommand::BreakSplintToDojo {
                    dojo_id,
                    target,
                    name: None,
                }
            }
            ActionId::JoinPaneIntoDojo => {
                let Some(source_splint_id) = focused else {
                    return Ok(());
                };
                // Pick the next open tab on the same endpoint as the join destination.
                let target_tab = self.tab_state.tabs.iter().find(|tab| {
                    tab.endpoint == endpoint
                        && tab.dojo_id != dojo_id
                        && tab
                            .value
                            .as_ref()
                            .and_then(tabs::DojoTabView::focused_splint)
                            .is_some()
                });
                let Some(target_tab) = target_tab else {
                    return Ok(());
                };
                let Some(target_splint_id) = target_tab
                    .value
                    .as_ref()
                    .and_then(tabs::DojoTabView::focused_splint)
                else {
                    return Ok(());
                };
                WindowTopologyCommand::JoinSplintIntoDojo {
                    source_dojo_id: dojo_id,
                    source_splint_id,
                    target_dojo_id: target_tab.dojo_id,
                    target_splint_id,
                    axis: Axis::Horizontal,
                    side: SplitSide::Second,
                }
            }
            ActionId::ToggleScratchpad => {
                // Toggle focused floating pane if one is focused, else the topmost
                // existing floating pane, else create a new scratchpad pane.
                if let Some(target) = focused
                    .filter(|id| self.is_floating_splint(*id))
                    .or_else(|| self.panes.floating.last().map(|item| item.splint.id))
                {
                    WindowTopologyCommand::ToggleFloatingSplint {
                        dojo_id,
                        splint_id: target,
                    }
                } else {
                    WindowTopologyCommand::AddFloatingSplint {
                        dojo_id,
                        rect: None,
                        command: Vec::new(),
                        title: Some("scratchpad".to_owned()),
                    }
                }
            }
            ActionId::NewFloatingPane => WindowTopologyCommand::AddFloatingSplint {
                dojo_id,
                rect: None,
                command: Vec::new(),
                title: Some("scratchpad".to_owned()),
            },
            ActionId::CloseFloatingPane => {
                let Some(target) =
                    focused
                        .filter(|id| self.is_floating_splint(*id))
                        .or_else(|| {
                            self.panes
                                .floating
                                .iter()
                                .rev()
                                .find(|item| item.visible)
                                .map(|item| item.splint.id)
                        })
                else {
                    return Ok(());
                };
                WindowTopologyCommand::CloseFloatingSplint {
                    dojo_id,
                    splint_id: target,
                }
            }
            _ => return Ok(()),
        };
        self.send_topology_command(command.with_endpoint(endpoint))
    }

    /// Reconciles `WindowTopologyUpdate::FloatingUpdated` for the active or a hidden tab.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn apply_floating_updated(
        &mut self,
        endpoint: EndpointId,
        dojo_id: DojoId,
        floating: Vec<FloatingSplint>,
        added: Vec<WindowPaneOptions>,
        removed: Vec<SplintId>,
        focused: Option<SplintId>,
    ) -> Result<bool> {
        let key = WindowTabKey::new(endpoint, dojo_id);
        let removed_set: std::collections::HashSet<SplintId> = removed.into_iter().collect();
        let theme = self.presentation.theme;
        let scale_120 = self.surface.scale_120;
        let mut prepared = Vec::with_capacity(added.len());
        for mut pane in added {
            apply_theme(&mut pane.snapshot, theme);
            prepared.push(PaneView::from_inactive_options_with_context(
                pane,
                scale_120,
                &self.presentation.render_context,
            )?);
        }
        let focused = focused.filter(|id| {
            floating
                .iter()
                .any(|item| item.splint.id == *id && item.visible)
        });
        if key == self.tab_state.active_tab_key() {
            let changed = tabs::refresh_floating_views(
                &mut self.panes.pane,
                &mut self.panes.inactive_panes,
                &mut self.panes.floating_panes,
                &self.panes.floating,
                &floating,
                &removed_set,
                prepared,
            )?;
            self.panes.floating = floating;
            let moved = focused.is_some_and(|id| self.focus_splint(id));
            if changed && !moved {
                self.focused_pane_changed();
            }
            self.panes.restored_frontend_needs_resize = true;
            self.presentation.full_redraw = true;
            self.reconcile_sync_input();
            return Ok(true);
        }
        if let Some(view) = self
            .tab_state
            .tabs
            .get_by_key_mut(&key)
            .and_then(|tab| tab.value.as_mut())
        {
            tabs::refresh_floating_views(
                &mut view.pane,
                &mut view.inactive_panes,
                &mut view.floating_panes,
                &view.floating,
                &floating,
                &removed_set,
                prepared,
            )?;
            view.floating = floating;
            if let Some(focus_id) = focused {
                let _ = view.focus_splint(focus_id);
            }
        }
        Ok(false)
    }

    /// Computes the optional `[status]` bar layout for the current Window size.
    pub(super) fn status_bar_layout(&self) -> Option<csd::StatusBarLayout> {
        if self.modal.trusted_consent.is_some() || !self.tab_state.managed_tabs {
            return None;
        }
        let top_occupied =
            self.surface
                .csd
                .titlebar_height()
                .saturating_add(super::tab_strip_height(
                    self.tab_state.managed_tabs,
                    self.tab_state.tab_strip_visible,
                    self.active_remote_header_label().is_some(),
                    self.tab_strip_logical_height(),
                    self.surface.logical_height,
                ));
        csd::StatusBarLayout::compute(
            &self.presentation.status_bar,
            self.surface.logical_width,
            self.surface.logical_height,
            top_occupied,
        )
    }

    /// Returns whether any visible pane or tab has an active indeterminate OSC 9;4 progress bar.
    pub(super) fn has_indeterminate_progress(&self) -> bool {
        if self.input.reduced_motion {
            return false;
        }
        let active_has = std::iter::once(&self.panes.pane)
            .chain(self.panes.inactive_panes.iter())
            .chain(self.panes.floating_panes.iter())
            .any(|pane| {
                pane.snapshot
                    .as_ref()
                    .and_then(|s| s.progress)
                    .is_some_and(|p| matches!(p.state, TerminalProgressState::Indeterminate))
            });
        active_has
            || self.tab_state.tabs.iter().any(|tab| {
                tab.value.as_ref().is_some_and(|view| {
                    view.progress_state()
                        .is_some_and(|p| matches!(p.state, TerminalProgressState::Indeterminate))
                })
            })
    }

    /// Returns the elapsed animation phase in milliseconds for indeterminate OSC 9;4 progress bars.
    pub(super) fn progress_phase_millis(&self) -> u32 {
        if self.input.reduced_motion {
            return 400;
        }
        u32::try_from(self.presentation.progress_started_at.elapsed().as_millis() % 1_600)
            .unwrap_or(0)
    }

    /// Returns the OSC 9;4 progress bar state for `key` (active or hidden tab).
    pub(super) fn tab_progress_state(
        &self,
        key: &WindowTabKey,
    ) -> Option<crate::renderer::ProgressBarState> {
        let phase = self.progress_phase_millis();
        if *key == self.tab_state.active_tab_key() {
            let state = std::iter::once(&self.panes.pane)
                .chain(self.panes.inactive_panes.iter())
                .chain(self.panes.floating_panes.iter())
                .filter_map(|p| p.snapshot.as_ref().and_then(|s| s.progress))
                .find(|p| !p.is_hidden())?;
            return tabs::progress_bar_state_from_protocol(state, phase);
        }
        let view = self
            .tab_state
            .tabs
            .get_by_key(key)
            .and_then(|tab| tab.value.as_ref())?;
        tabs::progress_bar_state_from_protocol(view.progress_state()?, phase)
    }

    /// Paints OSC 9;4 progress bars along the top edge of every visible tiled pane
    /// that reports progress.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_tiled_progress_bars_parts(
        panes: &super::PanesState,
        theme: crate::config::ResolvedTheme,
        scale_120: u32,
        phase: u32,
        content_rect: Rect,
        canvas: &mut [u8],
        width: u32,
        height: u32,
        pane_layout: Option<&crate::pane::PaneLayout>,
    ) -> Result<()> {
        let palette = ProgressBarPalette::from_roles(theme.roles);
        if let Some(layout) = pane_layout {
            for pane in std::iter::once(&panes.pane).chain(panes.inactive_panes.iter()) {
                let Some(snapshot) = pane.snapshot.as_ref() else {
                    continue;
                };
                if panes
                    .floating
                    .iter()
                    .any(|item| item.splint.id == snapshot.splint_id)
                {
                    continue;
                }
                let Some(progress) = snapshot.progress else {
                    continue;
                };
                let Some(state) = tabs::progress_bar_state_from_protocol(progress, phase) else {
                    continue;
                };
                let Some(logical_rect) = layout.rect(snapshot.splint_id) else {
                    continue;
                };
                let bounds = Self::buffer_rect(logical_rect, scale_120)?;
                let _ = paint_progress_bar(
                    canvas,
                    width,
                    height,
                    bounds,
                    ProgressBarEdge::Top,
                    state,
                    scale_120,
                    palette,
                );
            }
        } else if let Some(progress) = panes.pane.snapshot.as_ref().and_then(|s| s.progress)
            && let Some(state) = tabs::progress_bar_state_from_protocol(progress, phase)
        {
            let bounds = Self::buffer_rect(content_rect, scale_120)?;
            let _ = paint_progress_bar(
                canvas,
                width,
                height,
                bounds,
                ProgressBarEdge::Top,
                state,
                scale_120,
                palette,
            );
        }
        Ok(())
    }

    /// Paints all visible floating scratchpad panes in bottom-to-top z-order above
    /// tiled panes, returning their buffer-pixel outer bounds for exact damage.
    #[allow(clippy::too_many_arguments, clippy::too_many_lines)]
    pub(super) fn paint_floating_panes_parts(
        panes: &super::PanesState,
        presentation: &mut super::PresentationState,
        floating_layout: Option<&FloatingPaneLayout>,
        scale_120: u32,
        phase: u32,
        canvas: &mut [u8],
        width: u32,
        height: u32,
        terminal_cursor_blink: bool,
        terminal_keyboard_focused: bool,
        resolved_selection: Option<((usize, usize), (usize, usize))>,
        hovered_url: Option<((usize, usize), (usize, usize))>,
    ) -> Result<Vec<Rect>> {
        let Some(floating_layout) = floating_layout else {
            return Ok(Vec::new());
        };
        let palette = chrome_panel_palette(presentation.theme, ChromeSurface::Popup);
        let progress_palette = ProgressBarPalette::from_roles(presentation.theme.roles);
        let active_id = panes.focused_splint();
        let mut bounds = Vec::with_capacity(floating_layout.panes.len());

        for geom in &floating_layout.panes {
            let frame_rect = Self::buffer_rect(geom.allocation, scale_120)?;
            let focused = active_id == Some(geom.splint_id);
            let title = panes
                .floating
                .iter()
                .find(|item| item.splint.id == geom.splint_id)
                .map_or("scratchpad", |item| {
                    if item.splint.title.is_empty() {
                        "scratchpad"
                    } else {
                        item.splint.title.as_str()
                    }
                })
                .to_owned();
            let frame_layout = paint_floating_pane_frame(
                &mut presentation.floating_text_cache,
                &presentation.render_context,
                canvas,
                width,
                height,
                frame_rect,
                scale_120,
                presentation.renderer_generation,
                palette,
                FloatingPaneFrame {
                    title: &title,
                    focused,
                    right_label: Some("floating"),
                    legend: &[],
                },
            )?;
            let Some(frame_layout) = frame_layout else {
                continue;
            };
            bounds.push(frame_layout.outer_bounds);

            let pane_ref = if focused {
                Some(&panes.pane)
            } else {
                panes.floating_panes.iter().find(|p| {
                    p.snapshot
                        .as_ref()
                        .is_some_and(|s| s.splint_id == geom.splint_id)
                })
            };
            let Some(pane) = pane_ref else {
                continue;
            };
            let Some(snapshot_frame) = pane.snapshot_frame.as_ref() else {
                continue;
            };
            let Some(pane_geometry) = Self::pane_geometry(pane, geom.rect, scale_120)? else {
                continue;
            };
            let cursor_presentation = if focused {
                CursorPresentation::for_keyboard_focus(terminal_keyboard_focused)
            } else {
                CursorPresentation::INACTIVE_PANE
            };
            paint_snapshot_region_presented(
                canvas,
                width,
                height,
                snapshot_frame,
                &pane_geometry,
                frame_layout.content,
                terminal_cursor_blink,
                presentation.cursor_style,
                cursor_presentation,
            );
            if focused {
                let block_selection = panes
                    .pane
                    .selection
                    .is_some_and(|s| s.kind == super::selection::SelectionKind::Block);
                paint_snapshot_overlays(
                    canvas,
                    width,
                    height,
                    snapshot_frame,
                    &pane_geometry,
                    SnapshotOverlays {
                        selection: if block_selection {
                            None
                        } else {
                            resolved_selection
                        },
                        hovered_url,
                        dirty_rows: None,
                        focused: terminal_keyboard_focused,
                        selection_color: presentation.theme.selection,
                        selection_foreground: presentation.theme.selection_foreground,
                        url_color: presentation.theme.url,
                        accent_color: presentation.theme.roles.accent,
                        search_match: panes
                            .pane
                            .search
                            .selects_current_match(panes.pane.selection),
                    },
                );
                if block_selection {
                    Self::paint_block_selection_overlay_parts(
                        panes,
                        presentation.theme,
                        canvas,
                        width,
                        height,
                        &pane_geometry,
                    );
                }
            }
            if let Some(progress) = pane.snapshot.as_ref().and_then(|s| s.progress)
                && let Some(bar_state) = tabs::progress_bar_state_from_protocol(progress, phase)
            {
                let _ = paint_progress_bar(
                    canvas,
                    width,
                    height,
                    frame_layout.content,
                    ProgressBarEdge::Top,
                    bar_state,
                    scale_120,
                    progress_palette,
                );
            }
        }
        Ok(bounds)
    }

    /// Paints synchronize-panes border tints on every synced controlled tiled pane
    /// and the persistent high-contrast broadcast warning banner.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_sync_overlays_parts(
        presentation: &mut super::PresentationState,
        sync_target_ids: &[SplintId],
        active_id: Option<SplintId>,
        toggle_key: Option<&str>,
        scale_120: u32,
        canvas: &mut [u8],
        width: u32,
        height: u32,
        pane_layout: Option<&crate::pane::PaneLayout>,
        terminal_buffer_rect: Rect,
        avoid: Option<Rect>,
    ) -> Result<Option<Rect>> {
        if sync_target_ids.len() < 2 {
            return Ok(None);
        }
        if let Some(layout) = pane_layout {
            for &splint_id in sync_target_ids {
                let Some(rect) = layout.rect(splint_id) else {
                    continue;
                };
                let buffer_rect = Self::buffer_rect(rect, scale_120)?;
                let focused = active_id == Some(splint_id);
                let color = sync_pane_border_color(presentation.theme.roles, focused, false);
                paint_sync_pane_border_tint(
                    canvas,
                    width,
                    height,
                    buffer_rect,
                    scale_120,
                    color,
                    focused,
                );
            }
        }
        let panel = paint_sync_panes_banner(
            &mut presentation.sync_banner_text_cache,
            &presentation.render_context,
            canvas,
            width,
            height,
            terminal_buffer_rect,
            avoid,
            scale_120,
            presentation.renderer_generation,
            chrome_panel_palette(presentation.theme, ChromeSurface::Popup),
            SyncPanesBanner {
                pane_count: sync_target_ids.len(),
                toggle_key,
                danger_emphasis: false,
            },
        )?;
        Ok(panel.map(|p| strip_bounds(p, scale_120)))
    }

    /// Paints the remote connection/reconnect banner (with clickable `"Reconnect"`
    /// hit rect when `NeedsInteractiveAuth` or `Disconnected`) for an active remote tab.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_remote_reconnect_banner_parts(
        tab_state: &mut super::TabsState,
        presentation: &super::PresentationState,
        scale_120: u32,
        canvas: &mut [u8],
        width: u32,
        height: u32,
        content_rect: Rect,
    ) -> Result<Option<Rect>> {
        tab_state.remote_reconnect_button = None;
        let Some(status) = tab_state.remote_status(&tab_state.active_endpoint).cloned() else {
            return Ok(None);
        };
        let Some((message, reconnect_profile)) =
            remote_status_banner(&tab_state.active_endpoint, &status)
        else {
            return Ok(None);
        };
        let banner_h = 26_u32.min(content_rect.height);
        if banner_h == 0 || content_rect.width == 0 {
            return Ok(None);
        }
        let logical = Rect {
            x: content_rect.x,
            y: content_rect.y,
            width: content_rect.width,
            height: banner_h,
        };
        if let Some(profile) = reconnect_profile {
            tab_state.remote_reconnect_button = Some((profile, logical));
        }
        let rect = Self::buffer_rect(logical, scale_120)?;
        let theme = presentation.theme;
        let [_, r, g, b] = theme.roles.warning.to_be_bytes();
        fill_rect(
            canvas,
            width,
            height,
            (
                i32::try_from(rect.x).unwrap_or(i32::MAX),
                i32::try_from(rect.y).unwrap_or(i32::MAX),
                rect.width,
                rect.height,
            ),
            [r, g, b, u8::MAX],
        );
        let text_color = crate::color::contrast_corrected(theme.roles.surface, theme.roles.warning);
        if let Ok(text) = ChromeText::load_styled_with_context(
            &message,
            scale_120,
            ChromeTextStyle::Bold,
            &presentation.render_context,
        ) {
            let pad = logical_extent_to_buffer(8, scale_120).unwrap_or(8);
            let ty = rect
                .y
                .saturating_add(rect.height.saturating_sub(text.pixel_height()) / 2);
            text.paint(
                canvas,
                width,
                height,
                (rect.x.saturating_add(pad), ty),
                rect,
                text_color,
            );
        }
        Ok(Some(rect))
    }

    /// Paints Quick-Select / Hint badges over the active pane geometry.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_quick_select_overlay_parts(
        quick_select: Option<&quick_select::QuickSelectState>,
        presentation: &mut super::PresentationState,
        scale_120: u32,
        canvas: &mut [u8],
        width: u32,
        height: u32,
        window_geometry: Option<&crate::geometry::WindowGeometry>,
    ) -> Result<()> {
        let (Some(state), Some(geometry)) = (quick_select, window_geometry) else {
            return Ok(());
        };
        let badges = state.badges();
        if badges.is_empty() {
            return Ok(());
        }
        let _ = paint_hint_badges(
            &mut presentation.hint_text_cache,
            &presentation.render_context,
            canvas,
            width,
            height,
            geometry,
            scale_120,
            presentation.renderer_generation,
            HintBadgePalette::from_roles(presentation.theme.roles),
            &badges,
        )?;
        Ok(())
    }

    /// Paints optional `[status]` bar segments via `ChromeTemplate`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_status_bar_parts(
        status_layout: Option<csd::StatusBarLayout>,
        panes: &super::PanesState,
        tab_state: &super::TabsState,
        presentation: &super::PresentationState,
        modal: &super::ModalState,
        sync_active: bool,
        scale_120: u32,
        canvas: &mut [u8],
        width: u32,
        height: u32,
    ) -> Result<bool> {
        let Some(layout) = status_layout else {
            return Ok(false);
        };
        let snapshot = panes.pane.snapshot.as_ref();
        let title = snapshot
            .map(|s| s.title.as_str())
            .filter(|t| !t.is_empty())
            .unwrap_or(&tab_state.active_identity.dojo_name);
        let cwd = snapshot
            .and_then(|s| s.cwd.as_ref())
            .map_or("", |c| c.path.as_str());
        let progress_label = snapshot
            .and_then(|s| s.progress)
            .and_then(|p| match p.state {
                TerminalProgressState::Hidden => None,
                TerminalProgressState::Normal => Some(format!("{}%", p.progress.unwrap_or(0))),
                TerminalProgressState::Error => Some(format!("err {}%", p.progress.unwrap_or(100))),
                TerminalProgressState::Indeterminate => Some("…".to_owned()),
                TerminalProgressState::Paused => {
                    Some(format!("paused {}%", p.progress.unwrap_or(0)))
                }
            });
        let active_key = tab_state.active_tab_key();
        let index = tab_state
            .tabs
            .iter()
            .position(|tab| tab.key() == active_key)
            .map_or(1, |pos| pos.saturating_add(1));
        let mode_label = if modal.copy_mode.is_some() {
            Some("COPY")
        } else if modal.quick_select.is_some() {
            Some("HINTS")
        } else {
            None
        };
        let ctx = TemplateContext {
            index,
            dojo: &tab_state.active_identity.dojo_name,
            lair: &tab_state.active_identity.lair_name,
            title,
            cwd,
            panes: 1 + panes.inactive_panes.len() + panes.floating_panes.len(),
            zoom: presentation.zoomed_splint.is_some(),
            sync: sync_active,
            remote: tab_state.active_endpoint.remote_profile(),
            progress: progress_label.as_deref(),
            mode: mode_label,
            host: Some(
                tab_state
                    .active_endpoint
                    .remote_profile()
                    .unwrap_or("local"),
            ),
            ..TemplateContext::default()
        };
        csd::paint_status_bar(
            canvas,
            width,
            height,
            layout,
            scale_120,
            presentation.theme,
            &presentation.status_bar,
            &ctx,
            &presentation.render_context,
        )?;
        Ok(true)
    }

    /// Paints a non-overridable `"Remote profile: <profile>"` badge on a trusted
    /// consent or force-control dialog when acting on a remote endpoint.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_remote_consent_badge_parts(
        trusted_consent_open: bool,
        tab_state: &mut super::TabsState,
        presentation: &super::PresentationState,
        scale_120: u32,
        canvas: &mut [u8],
        width: u32,
        height: u32,
    ) -> Result<()> {
        if !trusted_consent_open {
            return Ok(());
        }
        let Some(profile) = tab_state
            .active_endpoint
            .remote_profile()
            .map(str::to_owned)
            .or_else(|| {
                tab_state
                    .remote_display_identity
                    .as_ref()
                    .map(crate::endpoint::RemoteDisplayIdentity::label)
            })
        else {
            return Ok(());
        };
        let label = format!("Remote profile: {profile}");
        let bounds = Rect {
            x: 8,
            y: 4,
            width: width.saturating_sub(16),
            height: logical_extent_to_buffer(24, scale_120)
                .unwrap_or(24)
                .min(height),
        };
        let _ = paint_remote_origin_pill(
            &mut tab_state.pill_text_cache,
            &presentation.render_context,
            canvas,
            width,
            height,
            bounds,
            scale_120,
            presentation.renderer_generation,
            RemoteOriginPillPalette::from_roles(presentation.theme.roles),
            RemoteOriginPill {
                profile: &label,
                active: true,
                reconnecting: false,
            },
            false,
        )?;
        Ok(())
    }

    /// Paints endpoint section indicator pills (`Local` / `Remote: <profile>`)
    /// along the top of the Lair Explorer when multiple endpoints are present.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_explorer_endpoint_sections_parts(
        explorer: &crate::frontend::LairExplorerUi,
        tab_state: &mut super::TabsState,
        presentation: &super::PresentationState,
        scale_120: u32,
        canvas: &mut [u8],
        width: u32,
        height: u32,
        explorer_layout: &crate::renderer::LairExplorerLayout,
    ) -> Result<()> {
        let sections = explorer.sectioned_rows();
        let has_remote = sections.iter().any(|s| s.endpoint.is_remote());
        if !has_remote || sections.is_empty() {
            return Ok(());
        }
        let panel = Self::buffer_rect(explorer_layout.panel, scale_120)?;
        let strip_h = logical_extent_to_buffer(20, scale_120)?.min(panel.height);
        let summary = sections
            .iter()
            .map(|section| format!("{} ({})", section.label, section.rows.len()))
            .collect::<Vec<_>>()
            .join(" · ");
        let palette = RemoteOriginPillPalette::from_roles(presentation.theme.roles);
        let bounds = Rect {
            x: panel.x.saturating_add(4),
            y: panel.y.saturating_add(2),
            width: panel.width.saturating_sub(8),
            height: strip_h,
        };
        let _ = paint_remote_origin_pill(
            &mut tab_state.pill_text_cache,
            &presentation.render_context,
            canvas,
            width,
            height,
            bounds,
            scale_120,
            presentation.renderer_generation,
            palette,
            RemoteOriginPill {
                profile: &summary,
                active: explorer.focused(),
                reconnecting: false,
            },
            false,
        )?;
        Ok(())
    }

    /// Paints the `[Aa]` / `[.*]` search mode badge beside an open search strip.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn paint_search_mode_indicator_parts(
        case_sensitive: bool,
        mode: SearchMode,
        presentation: &super::PresentationState,
        scale_120: u32,
        canvas: &mut [u8],
        width: u32,
        height: u32,
        search_panel: Rect,
    ) {
        let Some(badge) = search_mode_badge(case_sensitive, mode) else {
            return;
        };
        if let Ok(text) = ChromeText::load_styled_with_context(
            &badge,
            scale_120,
            ChromeTextStyle::Bold,
            &presentation.render_context,
        ) {
            let pad = logical_extent_to_buffer(6, scale_120).unwrap_or(6);
            let x = search_panel
                .x
                .saturating_add(search_panel.width)
                .saturating_sub(text.pixel_width().saturating_add(pad));
            let y = search_panel.y.saturating_add(pad / 2);
            text.paint(
                canvas,
                width,
                height,
                (x, y),
                search_panel,
                presentation.theme.roles.accent,
            );
        }
    }

    /// Paints block-selection per-row rectangular highlights on top of the active
    /// pane when `SelectionKind::Block` is active.
    pub(super) fn paint_block_selection_overlay_parts(
        panes: &super::PanesState,
        theme: crate::config::ResolvedTheme,
        canvas: &mut [u8],
        width: u32,
        height: u32,
        geometry: &crate::geometry::WindowGeometry,
    ) {
        let Some(selection) = panes.pane.selection else {
            return;
        };
        if selection.kind != super::selection::SelectionKind::Block {
            return;
        }
        let (Some(snapshot), Some(screen), Some(display)) = (
            panes.pane.snapshot.as_ref(),
            panes.pane.selection_screen(),
            panes.display_snapshot_cow(),
        ) else {
            return;
        };
        let Some((start, end)) = selection_display_bounds(snapshot, screen, &display, selection)
        else {
            return;
        };
        let (min_col, max_col) = if start.column <= end.column {
            (start.column, end.column)
        } else {
            (end.column, start.column)
        };
        let [_, r, g, b] = theme.selection.to_be_bytes();
        let tint = [r, g, b, 96];
        for row in start.row..=end.row {
            let Some(left_cell) = geometry.cell_rect(
                u32::try_from(min_col).unwrap_or(u32::MAX),
                u32::try_from(row).unwrap_or(u32::MAX),
            ) else {
                continue;
            };
            let span_cols =
                u32::try_from(max_col.saturating_sub(min_col).saturating_add(1)).unwrap_or(1);
            let span_w = left_cell.width.saturating_mul(span_cols);
            blend_tint_rect(
                canvas,
                width,
                height,
                Rect {
                    x: left_cell.x,
                    y: left_cell.y,
                    width: span_w,
                    height: left_cell.height,
                },
                tint,
            );
        }
    }

    /// Presents the current frame via `splinterm_gpu::GpuPresenter` when the GPU
    /// backend is active, returning [`GpuFrameResult::Presented`],
    /// [`GpuFrameResult::RetryAfterReconfigure`], or [`GpuFrameResult::UseCpuShm`]
    /// (after permanently dropping the GPU backend so `wl_shm` is never mixed
    /// onto an active swapchain surface).
    #[cfg(feature = "gpu")]
    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "hybrid GPU frame presentation takes viewport dimensions, pane layout, cursor state, and optional CPU overlay"
    )]
    pub(super) fn try_present_gpu_frame(
        &mut self,
        width: u32,
        height: u32,
        pane_layout: Option<&crate::pane::PaneLayout>,
        window_geometry: Option<&crate::geometry::WindowGeometry>,
        active_rect: Option<Rect>,
        terminal_cursor_blink: bool,
        terminal_keyboard_focused: bool,
        resolved_selection: Option<((usize, usize), (usize, usize))>,
        hovered_url: Option<((usize, usize), (usize, usize))>,
        overlay_bgra: Option<&[u8]>,
    ) -> Result<GpuFrameResult> {
        if !self.surface.backend.is_gpu() {
            return Ok(GpuFrameResult::UseCpuShm);
        }
        if self.presentation.capture.is_some() || self.modal.trusted_consent.is_some() {
            self.surface
                .backend
                .fallback_to_cpu("CPU canvas required for capture or trusted consent");
            self.presentation.full_redraw = true;
            return Ok(GpuFrameResult::UseCpuShm);
        }
        let scale_120 = self.surface.scale_120;
        let selection_block = self
            .panes
            .pane
            .selection
            .is_some_and(|s| s.kind == super::selection::SelectionKind::Block);
        let selection_color = self.presentation.theme.selection;
        let url_color = self.presentation.theme.url;
        let cursor_style = self.presentation.cursor_style;

        // Precompute owned geometries for tiled inactive + floating panes so
        // `GpuPaneInput` can borrow them cleanly.
        let mut owned_entries: Vec<(
            &crate::renderer::SnapshotFrame,
            crate::geometry::WindowGeometry,
            Rect,
            CursorPresentation,
            bool,
        )> = Vec::new();
        if let Some(layout) = pane_layout {
            for pane in &self.panes.inactive_panes {
                let Some(splint_id) = pane.snapshot.as_ref().map(|s| s.splint_id) else {
                    continue;
                };
                let Some(rect) = layout.rect(splint_id) else {
                    continue;
                };
                let (Some(frame), Some(geom)) = (
                    pane.snapshot_frame.as_ref(),
                    Self::pane_geometry(pane, rect, scale_120)?,
                ) else {
                    continue;
                };
                let region = Self::buffer_rect(rect, scale_120)?;
                owned_entries.push((
                    frame,
                    geom,
                    region,
                    CursorPresentation::INACTIVE_PANE,
                    false,
                ));
            }
            if let (Some(frame), Some(geom), Some(rect)) = (
                self.panes.pane.snapshot_frame.as_ref(),
                window_geometry.copied(),
                active_rect,
            ) && !self
                .panes
                .focused_splint()
                .is_some_and(|id| self.is_floating_splint(id))
            {
                let region = Self::buffer_rect(rect, scale_120)?;
                owned_entries.push((
                    frame,
                    geom,
                    region,
                    CursorPresentation::for_keyboard_focus(terminal_keyboard_focused),
                    true,
                ));
            }
        } else if let (Some(frame), Some(geom)) = (
            self.panes.pane.snapshot_frame.as_ref(),
            window_geometry.copied(),
        ) {
            let region = Self::buffer_rect(self.content_rect(), scale_120)?;
            owned_entries.push((
                frame,
                geom,
                region,
                CursorPresentation::for_keyboard_focus(terminal_keyboard_focused),
                true,
            ));
        }

        // Floating panes render after tiled panes in bottom-to-top z-order.
        if let Some(floating_layout) = self.computed_floating_layout() {
            let active_id = self.panes.focused_splint();
            for geom_entry in &floating_layout.panes {
                let focused = active_id == Some(geom_entry.splint_id);
                let pane_ref = if focused {
                    Some(&self.panes.pane)
                } else {
                    self.panes.floating_panes.iter().find(|p| {
                        p.snapshot
                            .as_ref()
                            .is_some_and(|s| s.splint_id == geom_entry.splint_id)
                    })
                };
                let Some(pane) = pane_ref else {
                    continue;
                };
                let Some(frame) = pane.snapshot_frame.as_ref() else {
                    continue;
                };
                let Some(pane_geom) = Self::pane_geometry(pane, geom_entry.rect, scale_120)? else {
                    continue;
                };
                let region = Self::buffer_rect(geom_entry.rect, scale_120)?;
                let presentation = if focused {
                    CursorPresentation::for_keyboard_focus(terminal_keyboard_focused)
                } else {
                    CursorPresentation::INACTIVE_PANE
                };
                owned_entries.push((frame, pane_geom, region, presentation, focused));
            }
        }

        // Even if `owned_entries` is temporarily empty (e.g. SurfaceTooSmall
        // during a tiny resize), keep presenting on GPU (clear color +
        // overlays) instead of attaching a `wl_shm` buffer onto a surface that
        // still owns a Vulkan swapchain (`wp_linux_drm_syncobj_surface_v1`).
        let gpu_panes: Vec<super::gpu::GpuPaneInput<'_>> = owned_entries
            .iter()
            .map(
                |(frame, geom, region, presentation, is_focused)| super::gpu::GpuPaneInput {
                    frame,
                    geometry: geom,
                    region: *region,
                    cursor_visible: terminal_cursor_blink,
                    cursor_style,
                    presentation: *presentation,
                    selection: if *is_focused {
                        resolved_selection
                    } else {
                        None
                    },
                    selection_block: *is_focused && selection_block,
                    selection_color,
                    hovered_url: if *is_focused { hovered_url } else { None },
                    url_color,
                },
            )
            .collect();

        let clear_rgba = crate::renderer::premultiplied_theme_rgba(
            self.presentation.theme.background,
            self.presentation.render_context.background_alpha(),
        );
        let outcome = match &mut self.surface.backend {
            super::gpu::SurfaceBackend::Gpu(backend) => backend.present_frame(
                width,
                height,
                scale_120,
                clear_rgba,
                &gpu_panes,
                overlay_bgra,
            ),
            super::gpu::SurfaceBackend::CpuShm => return Ok(GpuFrameResult::UseCpuShm),
        };
        match outcome {
            super::gpu::GpuPresentOutcome::Presented => Ok(GpuFrameResult::Presented),
            super::gpu::GpuPresentOutcome::RetryAfterReconfigure => {
                self.scheduling.redraw_pending = true;
                Ok(GpuFrameResult::RetryAfterReconfigure)
            }
            super::gpu::GpuPresentOutcome::FallbackToCpu(reason) => {
                eprintln!("splinterm gpu: falling back to CPU SHM ({reason})");
                self.surface.backend.fallback_to_cpu(&reason);
                self.presentation.full_redraw = true;
                Ok(GpuFrameResult::UseCpuShm)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use splinterm_core::{
        Axis, FloatingRect, FloatingSplint, LayoutNode, Splint, SplintId, SplitRatio,
    };
    use splinterm_protocol::{ActiveScreen, SearchMode};
    use wayland_protocols::wp::cursor_shape::v1::client::wp_cursor_shape_device_v1::Shape;

    use crate::{
        endpoint::EndpointId,
        geometry::Rect,
        pane::{FloatingPaneLayout, PaneSplit},
        remote_session::RemoteSessionStatus,
        wayland::{
            SearchUiState,
            selection::{CopyModeState, SelectionEndpoint, SelectionKind},
        },
    };

    use super::{
        CopyModeSearchState, DIVIDER_DOUBLE_CLICK_WINDOW, adjacent_tiled_splint,
        divider_double_click_equalize, remote_status_banner, resolve_cursor_shape,
        search_mode_badge,
    };

    #[test]
    fn floating_pane_hit_test_prefers_topmost_visible_above_tiled_area() {
        let area = Rect {
            x: 0,
            y: 0,
            width: 1000,
            height: 800,
        };
        let bottom = Splint::shell(PathBuf::from("/tmp"));
        let top = Splint::shell(PathBuf::from("/tmp"));
        let hidden = Splint::shell(PathBuf::from("/tmp"));
        let bottom_id = bottom.id;
        let top_id = top.id;

        let floating = vec![
            FloatingSplint::new(bottom, true, FloatingRect::new(100, 100, 500, 500).unwrap()),
            FloatingSplint::new(top, true, FloatingRect::new(300, 200, 500, 500).unwrap()),
            FloatingSplint::new(hidden, false, FloatingRect::new(0, 0, 1000, 1000).unwrap()),
        ];

        let layout = FloatingPaneLayout::compute(&floating, area, 4, 4, 120, 80).unwrap();
        assert_eq!(layout.panes.len(), 2, "hidden floating pane is excluded");
        // Overlap region (x=400, y=300) hits the topmost visible floating pane.
        assert_eq!(layout.hit_test((400.0, 300.0)), Some(top_id));
        // Region covered only by the lower floating pane (x=150, y=150) hits bottom.
        assert_eq!(layout.hit_test((150.0, 150.0)), Some(bottom_id));
        // Region outside all visible floating panes (x=20, y=20) falls through to tiled panes.
        assert_eq!(layout.hit_test((20.0, 20.0)), None);
    }

    #[test]
    fn copy_mode_search_forward_backward_and_jump_to_match() {
        let mut forward = CopyModeSearchState::begin(true);
        assert!(forward.editing());
        assert!(forward.forward);
        assert!(forward.last_forward);
        forward.editor.as_mut().unwrap().insert("error");
        forward.last_query = forward.editor.as_ref().unwrap().text().to_owned();
        forward.editor = None;
        assert!(!forward.editing());
        assert_eq!(forward.last_query, "error");

        let backward = CopyModeSearchState::begin(false);
        assert!(backward.editing());
        assert!(!backward.forward);
        assert!(!backward.last_forward);

        let mut copy = CopyModeState {
            splint_id: SplintId::new(),
            incarnation: 1,
            cursor: SelectionEndpoint {
                active_screen: ActiveScreen::Normal,
                history_generation: 1,
                row_id: 2,
                column: 0,
            },
            anchor: None,
            kind: SelectionKind::Character,
            pending_g: true,
        };
        assert!(copy.jump_to(42, 7));
        assert_eq!(copy.cursor.row_id, 42);
        assert_eq!(copy.cursor.column, 7);
        assert!(!copy.pending_g);
    }

    #[test]
    fn search_mode_toggles_and_badges_format_case_and_regex() {
        let mut search = SearchUiState::default();
        assert!(!search.case_sensitive);
        assert_eq!(search.mode, SearchMode::Literal);
        assert_eq!(search_mode_badge(search.case_sensitive, search.mode), None);

        search.toggle_case_sensitive();
        assert!(search.case_sensitive);
        assert_eq!(
            search_mode_badge(search.case_sensitive, search.mode).as_deref(),
            Some("[Aa]")
        );

        search.toggle_regex();
        assert_eq!(search.mode, SearchMode::Regex);
        assert_eq!(
            search_mode_badge(search.case_sensitive, search.mode).as_deref(),
            Some("[Aa] [.*]")
        );

        search.toggle_case_sensitive();
        assert!(!search.case_sensitive);
        assert_eq!(
            search_mode_badge(search.case_sensitive, search.mode).as_deref(),
            Some("[.*]")
        );
    }

    #[test]
    fn divider_double_click_equalizes_only_same_divider_within_window() {
        let a = PaneSplit {
            axis: Axis::Horizontal,
            area: Rect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            boundary: 480,
            separator: 2,
            target: Splint::shell(PathBuf::from("/tmp")).id,
            ancestor: 0,
        };
        let b = PaneSplit {
            target: Splint::shell(PathBuf::from("/tmp")).id,
            ..a
        };
        let t0 = Instant::now();
        let mut last = None;

        // First click arms state.
        assert!(!divider_double_click_equalize(&mut last, a, t0));
        // Second click on same divider within window triggers equalize and resets state.
        assert!(divider_double_click_equalize(
            &mut last,
            a,
            t0 + Duration::from_millis(200)
        ));
        assert!(last.is_none());

        // Different divider does not trigger equalize.
        assert!(!divider_double_click_equalize(&mut last, a, t0));
        assert!(!divider_double_click_equalize(
            &mut last,
            b,
            t0 + Duration::from_millis(100)
        ));

        // Expired window does not trigger equalize.
        assert!(!divider_double_click_equalize(
            &mut last,
            b,
            t0 + DIVIDER_DOUBLE_CLICK_WINDOW + Duration::from_millis(200)
        ));
    }

    #[test]
    fn cursor_shape_resolution_maps_dividers_urls_and_text() {
        assert_eq!(
            resolve_cursor_shape(Some(Axis::Horizontal), true, true),
            Shape::ColResize
        );
        assert_eq!(
            resolve_cursor_shape(Some(Axis::Vertical), true, true),
            Shape::RowResize
        );
        assert_eq!(resolve_cursor_shape(None, true, true), Shape::Pointer);
        assert_eq!(resolve_cursor_shape(None, false, true), Shape::Text);
        assert_eq!(resolve_cursor_shape(None, false, false), Shape::Default);
    }

    #[test]
    fn adjacent_tiled_splint_cycles_leaves_forward_and_backward() {
        let a = Splint::shell(PathBuf::from("/tmp"));
        let b = Splint::shell(PathBuf::from("/tmp"));
        let c = Splint::shell(PathBuf::from("/tmp"));
        let (aid, bid, cid) = (a.id, b.id, c.id);
        let layout = LayoutNode::Branch {
            axis: Axis::Horizontal,
            ratio: SplitRatio::new(500).unwrap(),
            first: Box::new(LayoutNode::Leaf(a)),
            second: Box::new(LayoutNode::Branch {
                axis: Axis::Vertical,
                ratio: SplitRatio::new(500).unwrap(),
                first: Box::new(LayoutNode::Leaf(b)),
                second: Box::new(LayoutNode::Leaf(c)),
            }),
        };

        assert_eq!(adjacent_tiled_splint(&layout, aid, true), Some(bid));
        assert_eq!(adjacent_tiled_splint(&layout, cid, true), Some(aid));
        assert_eq!(adjacent_tiled_splint(&layout, aid, false), Some(cid));
        assert_eq!(adjacent_tiled_splint(&layout, bid, false), Some(aid));
    }

    #[test]
    fn remote_status_banner_requires_explicit_reconnect_on_interactive_auth() {
        let local = EndpointId::Local;
        let remote = EndpointId::Remote("wintermute".to_owned());

        assert!(
            remote_status_banner(
                &local,
                &RemoteSessionStatus::NeedsInteractiveAuth {
                    epoch: 1,
                    reason: "passphrase required".to_owned(),
                },
            )
            .is_none()
        );
        assert!(
            remote_status_banner(
                &remote,
                &RemoteSessionStatus::Connected {
                    epoch: 1,
                    protocol_version: 2,
                },
            )
            .is_none()
        );

        let (progress, button) = remote_status_banner(
            &remote,
            &RemoteSessionStatus::Reconnecting {
                epoch: 2,
                attempt: 1,
            },
        )
        .expect("a background attempt is informational");
        assert!(!progress.contains("[Reconnect]"));
        assert!(button.is_none());

        let (auth_msg, auth_profile) = remote_status_banner(
            &remote,
            &RemoteSessionStatus::NeedsInteractiveAuth {
                epoch: 2,
                reason: "SSH passphrase needed".to_owned(),
            },
        )
        .expect("interactive auth shows reconnect banner");
        assert!(auth_msg.contains("wintermute"));
        assert!(auth_msg.contains("Reconnect"));
        assert_eq!(auth_profile.as_deref(), Some("wintermute"));

        let (disc_msg, disc_profile) = remote_status_banner(
            &remote,
            &RemoteSessionStatus::Disconnected {
                epoch: 2,
                reason: "transport closed".to_owned(),
            },
        )
        .expect("disconnected shows reconnect banner");
        assert!(disc_msg.contains("disconnected"));
        assert_eq!(disc_profile.as_deref(), Some("wintermute"));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn quick_select_key_decoding_handles_ctrl_open_url_shift_paste_and_digit_alphabet() {
        use smithay_client_toolkit::seat::keyboard::Keysym;
        use splinterm_protocol::{
            CellAttributes, ColorSource, TerminalCell, TerminalInputModes, TerminalRow,
            TerminalSnapshot, UnderlineStyle,
        };

        use super::quick_select_char_from_key;
        use crate::{
            hints::HintScannerConfig,
            wayland::quick_select::{QuickSelectOutcome, QuickSelectState},
        };

        // Wayland/XKB sends control byte "\x01" for Ctrl+a alongside Keysym::a.
        assert_eq!(
            quick_select_char_from_key(Keysym::a, Some("\x01")),
            Some(('a', false))
        );
        // Shift+A carries uppercase flag from keysym.
        assert_eq!(
            quick_select_char_from_key(Keysym::A, Some("A")),
            Some(('a', true))
        );
        // Digit keysym and utf8 fallback both work for digit-alphabet labels.
        assert_eq!(
            quick_select_char_from_key(Keysym::_0, Some("0")),
            Some(('0', false))
        );
        assert_eq!(
            quick_select_char_from_key(Keysym::_7, Some("")),
            Some(('7', false))
        );
        // Non-alphanumeric keysyms are ignored.
        assert_eq!(quick_select_char_from_key(Keysym::Return, Some("\r")), None);

        // End-to-end QuickSelectState with digit alphabet + Ctrl+<label> URL open.
        let line = "open https://splinterm.dev/docs now";
        let cells: Vec<TerminalCell> = line
            .chars()
            .map(|ch| TerminalCell {
                content: ch.to_string(),
                spacer_remaining: None,
                attributes: CellAttributes {
                    bold: false,
                    dim: false,
                    italic: false,
                    underline: UnderlineStyle::None,
                    underline_color_source: ColorSource::Default,
                    underline_color: 0,
                    strikethrough: false,
                    blink: false,
                    conceal: false,
                    reverse: false,
                    foreground_source: ColorSource::Default,
                    foreground: 0,
                    background_source: ColorSource::Default,
                    background: 0,
                },
            })
            .collect();
        let snapshot = TerminalSnapshot {
            splint_id: SplintId::new(),
            incarnation: 1,
            revision: 1,
            columns: cells.len(),
            rows: 1,
            cursor_column: 0,
            cursor_row: 0,
            cursor_deferred_wrap: false,
            title: String::new(),
            input_modes: TerminalInputModes {
                application_cursor: false,
                application_keypad: false,
                kitty_keyboard: 0,
                focus_reporting: false,
                bracketed_paste: false,
                cursor_visible: true,
                cursor_blink: true,
                mouse_tracking: splinterm_protocol::MouseTracking::None,
                sgr_mouse: false,
            },
            active_screen: ActiveScreen::Normal,
            palette: vec![0; 256],
            default_colors: [0x00ff_ffff, 0, 0x00ff_ffff],
            visible_rows: vec![TerminalRow {
                row_id: Some(1),
                linebreak: true,
                cells,
                prompt_mark: None,
                hyperlinks: Vec::new(),
            }],
            history_generation: 1,
            oldest_available_scrollback_row_id: None,
            newest_available_scrollback_row_id: None,
            available_scrollback_rows: 0,
            omitted_oldest_scrollback_rows: 0,
            scrollback_rows: Vec::new(),
            images: None,
            prompt_state: None,
            cwd: None,
            progress: None,
            hyperlinks: Vec::new(),
            exited_code: None,
            exited_signal: None,
        };

        let digit_config = HintScannerConfig::default()
            .with_alphabet("0123456789")
            .expect("digit alphabet");
        let mut digit_state =
            QuickSelectState::scan(&snapshot, &digit_config).expect("digit hint scan");
        let digit_label = digit_state.hints[0].label.clone();
        assert!(digit_label.chars().all(|c| c.is_ascii_digit()));
        let first_digit = digit_label.chars().next().unwrap();
        let digit_keysym = Keysym::new(u32::from(first_digit));
        let (decoded, upper) =
            quick_select_char_from_key(digit_keysym, Some("\x00")).expect("digit decoded");
        assert!(!upper);
        assert_eq!(
            digit_state.push_char(decoded, false, true),
            QuickSelectOutcome::OpenUrl("https://splinterm.dev/docs".to_owned())
        );

        // Default alphabetic label with Ctrl+<label> (control byte utf8) opens URL.
        let mut alpha_state = QuickSelectState::scan(&snapshot, &HintScannerConfig::default())
            .expect("alpha hint scan");
        let alpha_char = alpha_state.hints[0].label.chars().next().unwrap();
        let alpha_keysym = Keysym::new(u32::from(alpha_char));
        let (decoded, upper) =
            quick_select_char_from_key(alpha_keysym, Some("\x01")).expect("ctrl+letter decoded");
        assert!(!upper);
        assert_eq!(
            alpha_state.push_char(decoded, false, true),
            QuickSelectOutcome::OpenUrl("https://splinterm.dev/docs".to_owned())
        );
    }
}
