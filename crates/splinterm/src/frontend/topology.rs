//! Window-local topology commands and updates shared across runtime boundaries.

use splinterm_core::{
    Axis, DojoId, FloatingRect, FloatingSplint, LairId, LairRetention, LayoutNode, RotateDirection,
    SplintId, SplitRatio, SplitSide, TopologyRevision,
};
use splinterm_protocol::{MutationTarget, PresetDojoLaunch, PresetTarget};

use super::{
    FontUpdate, SessionPickerItem, ThemeUpdate, WindowAccessCommand, WindowAccessUpdate,
    WindowPaneOptions,
};
use crate::{
    endpoint::EndpointId,
    navigation_projection::{
        NavigationAction, NavigationExplorerSplintTarget, NavigationExplorerView, NavigationNodeId,
        WindowAgentStatus,
    },
    remote_session::RemoteSessionStatus,
    tab::WindowTabKey,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WindowDojoIdentity {
    pub topology_revision: TopologyRevision,
    pub lair_id: LairId,
    pub dojo_id: DojoId,
    pub lair_name: String,
    pub lair_retention: LairRetention,
    pub dojo_name: String,
}

impl WindowDojoIdentity {
    /// Pairs this Dojo's identity with its owning [`EndpointId`] for collision-free
    /// mixed local+remote tab indexing.
    #[must_use]
    pub const fn tab_key(&self, endpoint: EndpointId) -> WindowTabKey {
        WindowTabKey::new(endpoint, self.dojo_id)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SelectorKind {
    Dojo,
    Lair,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionPickerCreationTarget {
    pub topology_revision: TopologyRevision,
    pub action: NavigationAction,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SessionPickerTarget {
    pub topology_revision: TopologyRevision,
    pub lair_id: LairId,
    pub dojo_id: DojoId,
    pub action: NavigationAction,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LairExplorerActivationTarget {
    Dojo(SessionPickerTarget),
    Splint(NavigationExplorerSplintTarget),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SessionPickerCatalog {
    pub items: Vec<SessionPickerItem>,
    pub targets: Vec<SessionPickerTarget>,
    pub creation_enabled: bool,
    pub creation_blocker: Option<&'static str>,
    pub creation_target: Option<SessionPickerCreationTarget>,
    pub initial_row: Option<usize>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LairDirection {
    Previous,
    Next,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LairPromptKind {
    Rename,
    Preview,
    Restore,
    Terminate,
}

/// A saved layout preview row's launch column for a Splint that has no
/// recipe to restore it with; the prompt draws it in danger.
pub const NOT_RESTORABLE: &str = "not restorable";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LairPromptTarget {
    pub topology_revision: TopologyRevision,
    pub lair_id: LairId,
    pub dojo_id: Option<DojoId>,
    pub name: String,
    pub retention: LairRetention,
    pub preview: String,
    pub targets: Vec<MutationTarget>,
}

/// Exact Explorer row authority, retained through menu and confirmation dispatch.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExplorerContextTarget {
    pub topology_revision: TopologyRevision,
    pub node: NavigationNodeId,
    pub live_incarnation: Option<u64>,
}

impl ExplorerContextTarget {
    #[must_use]
    pub fn command(self, command: WindowTopologyCommand) -> WindowTopologyCommand {
        WindowTopologyCommand::ExplorerContext {
            target: self,
            command: Box::new(command),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WindowTopologyCommand {
    /// The compositor closed the Window, as opposed to an explicit detach.
    CloseWindow,
    ExplorerContext {
        target: ExplorerContextTarget,
        command: Box<WindowTopologyCommand>,
    },
    RequestDojoPrompt {
        dojo_id: DojoId,
        kind: LairPromptKind,
    },
    Split {
        dojo_id: DojoId,
        target: SplintId,
        axis: splinterm_core::Axis,
        /// Client-local placeholder already rendered for a remote split.
        pending: Option<SplintId>,
    },
    Close {
        dojo_id: DojoId,
        target: SplintId,
    },
    AdjustRatio {
        dojo_id: DojoId,
        target: SplintId,
        delta: i16,
    },
    SetRatio {
        dojo_id: DojoId,
        target: SplintId,
        ancestor: u16,
        ratio: SplitRatio,
    },
    RequestSessionPicker,
    RequestLairExplorer {
        focused_splint: Option<SplintId>,
    },
    RequestSelector {
        kind: SelectorKind,
        lair_id: LairId,
    },
    OpenDojo {
        target: SessionPickerTarget,
        explorer_target: Option<LairExplorerActivationTarget>,
    },
    FocusSplint {
        target: NavigationExplorerSplintTarget,
    },
    NewLair {
        source_splint_id: SplintId,
    },
    PickerNewLair {
        topology_revision: TopologyRevision,
        source_splint_id: SplintId,
    },
    NewDojo {
        lair_id: LairId,
        source_splint_id: SplintId,
    },
    PickerNewDojo {
        topology_revision: TopologyRevision,
        lair_id: LairId,
        source_splint_id: SplintId,
    },
    MaterializePreset {
        target: PresetTarget,
        dojos: Vec<PresetDojoLaunch>,
    },
    NavigateLair {
        current_lair_id: LairId,
        direction: LairDirection,
    },
    RequestLairPrompt {
        lair_id: LairId,
        kind: LairPromptKind,
        expected_retention: Option<LairRetention>,
    },
    RequestDojoRestorePrompt {
        dojo_id: DojoId,
    },
    RenameLair {
        lair_id: LairId,
        name: String,
    },
    TerminateLair {
        lair_id: LairId,
        targets: Vec<MutationTarget>,
    },
    SetLairRetention {
        lair_id: LairId,
        expected_retention: LairRetention,
        retention: LairRetention,
    },
    /// Only the stopped incarnations shown in the confirmed preview.
    RestoreLayout(Box<LairPromptTarget>),
    RenameDojo {
        dojo_id: DojoId,
        name: String,
    },
    TerminateDojo {
        dojo_id: DojoId,
        splints: Vec<(SplintId, u64)>,
    },
    ActivateTab {
        dojo_id: DojoId,
    },
    CloseTab {
        dojo_id: DojoId,
    },
    CloseTabs {
        retain_dojo_id: DojoId,
        targets: Vec<crate::tab::WindowTabKey>,
    },
    /// The person's explicit "Clear agent status" for one live incarnation.
    /// The trusted UI may only clear a status, never set one.
    ClearAgentStatus {
        splint_id: SplintId,
        incarnation: u64,
    },
    /// Explorer **Use app name**: undo a Splint rename so its rows show the
    /// running app's name again (Plan 0069).
    ResetSplintTitle {
        splint_id: SplintId,
    },
    /// The **Agent access** list and its revokes (ADR 0014).
    Access(WindowAccessCommand),
    /// Routes any topology command explicitly to a named local or remote endpoint.
    Endpoint {
        endpoint: EndpointId,
        command: Box<WindowTopologyCommand>,
    },
    /// Connects a configured SSH profile and attaches a remote Dojo tab into
    /// this Window (mixed local+remote Window support).
    OpenRemoteProfile {
        profile: String,
    },
    /// Reconnects an existing remote endpoint slot; `interactive = true` permits
    /// an explicit user-triggered authentication prompt.
    ReconnectRemote {
        profile: String,
        interactive: bool,
    },
    /// Swaps the layout positions of two tiled Splints in one Dojo.
    SwapSplints {
        dojo_id: DojoId,
        first: SplintId,
        second: SplintId,
    },
    /// Rotates tiled leaf Splints within one Dojo in pre-order.
    RotateDojo {
        dojo_id: DojoId,
        direction: RotateDirection,
    },
    /// Flips the split axis (`Horizontal` <-> `Vertical`) of `target`'s parent branch.
    TransposeSplit {
        dojo_id: DojoId,
        target: SplintId,
    },
    /// Proportionally rebalances split ratios across one Dojo's tiled tree.
    EqualizeDojo {
        dojo_id: DojoId,
    },
    /// Moves one tiled Splint into a new Dojo in the same Lair, keeping its PTY.
    BreakSplintToDojo {
        dojo_id: DojoId,
        target: SplintId,
        name: Option<String>,
    },
    /// Moves `source_splint_id` into the Dojo containing `target_splint_id`.
    JoinSplintIntoDojo {
        source_dojo_id: DojoId,
        source_splint_id: SplintId,
        target_dojo_id: DojoId,
        target_splint_id: SplintId,
        axis: Axis,
        side: SplitSide,
    },
    /// Launches a bounded floating / scratchpad Splint attached to `dojo_id`.
    AddFloatingSplint {
        dojo_id: DojoId,
        rect: Option<FloatingRect>,
        command: Vec<String>,
        title: Option<String>,
    },
    /// Toggles visibility of a floating Splint without stopping its PTY.
    ToggleFloatingSplint {
        dojo_id: DojoId,
        splint_id: SplintId,
    },
    /// Updates a floating Splint's normalized bounding rectangle (`0..=1000`).
    SetFloatingSplintRect {
        dojo_id: DojoId,
        splint_id: SplintId,
        rect: FloatingRect,
    },
    /// Kills (if live) and removes a floating Splint from its owning Dojo.
    CloseFloatingSplint {
        dojo_id: DojoId,
        splint_id: SplintId,
    },
    /// Captures bounded sanitized scrollback from `splint_id` on `endpoint` and
    /// opens it with `$EDITOR` in a local floating scratchpad pane.
    OpenScrollbackInEditor {
        endpoint: EndpointId,
        dojo_id: DojoId,
        splint_id: SplintId,
        incarnation: u64,
    },
}

impl WindowTopologyCommand {
    /// Wraps `self` with an explicit target [`EndpointId`].
    #[must_use]
    pub fn with_endpoint(self, endpoint: EndpointId) -> Self {
        match self {
            Self::Endpoint { command, .. } => Self::Endpoint { endpoint, command },
            other => Self::Endpoint {
                endpoint,
                command: Box::new(other),
            },
        }
    }

    /// Returns the explicit target [`EndpointId`] of this command, defaulting to
    /// [`EndpointId::Local`] for untagged commands.
    #[must_use]
    pub fn endpoint(&self) -> EndpointId {
        match self {
            Self::Endpoint { endpoint, .. } | Self::OpenScrollbackInEditor { endpoint, .. } => {
                endpoint.clone()
            }
            Self::OpenRemoteProfile { profile } | Self::ReconnectRemote { profile, .. } => {
                EndpointId::remote(profile).unwrap_or(EndpointId::Local)
            }
            _ => EndpointId::Local,
        }
    }

    /// Unwraps an outer [`Self::Endpoint`] wrapper into `(endpoint, inner_command)`.
    #[must_use]
    pub fn unwrap_endpoint(self) -> (Option<EndpointId>, Self) {
        match self {
            Self::Endpoint { endpoint, command } => (Some(endpoint), *command),
            other => (None, other),
        }
    }

    /// Bind a pane action at the point of enqueue. Registry operations already
    /// carry their own destination or apply to the entire Window.
    #[must_use]
    pub fn for_active_endpoint(self, active: &EndpointId) -> Self {
        match self {
            Self::Endpoint { .. }
            | Self::CloseWindow
            | Self::OpenRemoteProfile { .. }
            | Self::ReconnectRemote { .. }
            | Self::OpenScrollbackInEditor { .. } => self,
            other => other.with_endpoint(active.clone()),
        }
    }

    #[must_use]
    pub(crate) fn changes_tab_selection(&self) -> bool {
        match self {
            Self::Endpoint { command, .. } | Self::ExplorerContext { command, .. } => {
                command.changes_tab_selection()
            }
            Self::ActivateTab { .. }
            | Self::FocusSplint { .. }
            | Self::OpenDojo { .. }
            | Self::NewDojo { .. }
            | Self::NewLair { .. }
            | Self::OpenRemoteProfile { .. }
            | Self::PickerNewDojo { .. }
            | Self::PickerNewLair { .. }
            | Self::NavigateLair { .. } => true,
            _ => false,
        }
    }

    /// The pending frontend placeholder survives endpoint and Explorer wrappers.
    #[must_use]
    pub fn pending_split(&self) -> Option<(DojoId, SplintId, SplintId)> {
        match self {
            Self::Split {
                dojo_id,
                target,
                pending: Some(pending),
                ..
            } => Some((*dojo_id, *target, *pending)),
            Self::Endpoint { command, .. } | Self::ExplorerContext { command, .. } => {
                command.pending_split()
            }
            _ => None,
        }
    }

    /// Whether this command waits while the Window is paused for a daemon
    /// handoff (Plan 0061 M3.12a): it changes the session, opens a prompt
    /// that only leads to such a change, or attaches panes, which a fenced
    /// daemon refuses. Browsing pickers, previews, switching between this
    /// Window's tabs, and closing the Window keep working.
    #[must_use]
    pub fn paused_during_handoff(&self) -> bool {
        match self {
            Self::CloseWindow
            | Self::RequestSessionPicker
            | Self::RequestLairExplorer { .. }
            | Self::RequestSelector { .. }
            | Self::ActivateTab { .. }
            | Self::ReconnectRemote { .. }
            // Listing and revoking access only read or reduce authority, so
            // the Window never holds them for a pause. While the Window waits
            // out a handoff, the topology manager abandons them like any
            // other daemon request, and a revoke says nothing was revoked.
            | Self::Access(_) => false,
            Self::Endpoint { command, .. } | Self::ExplorerContext { command, .. } => {
                command.paused_during_handoff()
            }
            Self::OpenDojo { target, .. } => target.action != NavigationAction::ActivateDojo,
            Self::FocusSplint { target } => {
                target.capability.action != NavigationAction::FocusSplint
            }
            Self::RequestLairPrompt { kind, .. } | Self::RequestDojoPrompt { kind, .. } => {
                *kind != LairPromptKind::Preview
            }
            Self::Split { .. }
            | Self::Close { .. }
            | Self::AdjustRatio { .. }
            | Self::SetRatio { .. }
            | Self::NewLair { .. }
            | Self::PickerNewLair { .. }
            | Self::NewDojo { .. }
            | Self::PickerNewDojo { .. }
            | Self::MaterializePreset { .. }
            | Self::NavigateLair { .. }
            | Self::RequestDojoRestorePrompt { .. }
            | Self::RenameLair { .. }
            | Self::TerminateLair { .. }
            | Self::SetLairRetention { .. }
            | Self::RestoreLayout(_)
            | Self::RenameDojo { .. }
            | Self::TerminateDojo { .. }
            | Self::CloseTab { .. }
            | Self::CloseTabs { .. }
            | Self::ClearAgentStatus { .. }
            | Self::ResetSplintTitle { .. }
            | Self::OpenRemoteProfile { .. }
            | Self::SwapSplints { .. }
            | Self::RotateDojo { .. }
            | Self::TransposeSplit { .. }
            | Self::EqualizeDojo { .. }
            | Self::BreakSplintToDojo { .. }
            | Self::JoinSplintIntoDojo { .. }
            | Self::AddFloatingSplint { .. }
            | Self::ToggleFloatingSplint { .. }
            | Self::SetFloatingSplintRect { .. }
            | Self::CloseFloatingSplint { .. }
            | Self::OpenScrollbackInEditor { .. } => true,
        }
    }
}

pub enum WindowTopologyUpdate {
    /// An optimistic edit was rejected before an authoritative snapshot was available.
    SplitCancelled {
        dojo_id: DojoId,
        target: SplintId,
        pending: SplintId,
    },
    ShowExplorerPrompt {
        guard: ExplorerContextTarget,
        kind: LairPromptKind,
        target: LairPromptTarget,
    },
    Apply {
        topology_revision: TopologyRevision,
        dojo_id: DojoId,
        layout: LayoutNode,
        added: Vec<WindowPaneOptions>,
        removed: Vec<SplintId>,
        focused: Option<SplintId>,
    },
    OpenTab {
        identity: WindowDojoIdentity,
        layout: LayoutNode,
        panes: Vec<WindowPaneOptions>,
        focused: SplintId,
        acknowledged: tokio::sync::oneshot::Sender<std::result::Result<(), String>>,
        explorer_target: Option<LairExplorerActivationTarget>,
        /// `false` appends the tab without switching to it (Plan 0067 M3): the
        /// active tab, its history, and keyboard focus stay as they were.
        activate: bool,
    },
    ActivateTab {
        dojo_id: DojoId,
        explorer_target: Option<LairExplorerActivationTarget>,
    },
    ActivateSplint {
        dojo_id: DojoId,
        splint_id: SplintId,
        live_incarnation: Option<u64>,
        explorer_target: Option<LairExplorerActivationTarget>,
    },
    RemoveTab {
        dojo_id: DojoId,
        acknowledged: tokio::sync::oneshot::Sender<()>,
    },
    UpdateIdentity(WindowDojoIdentity),
    TabFailed {
        dojo_id: Option<DojoId>,
        message: String,
        explorer_target: Option<LairExplorerActivationTarget>,
    },
    ShowSessionPicker {
        catalog: SessionPickerCatalog,
    },
    ShowLairExplorer {
        view: NavigationExplorerView,
    },
    ShowSelector {
        kind: SelectorKind,
        catalog: SessionPickerCatalog,
    },
    ShowLairPrompt {
        kind: LairPromptKind,
        target: LairPromptTarget,
    },
    SessionPickerFailed(String),
    LairExplorerFailed(String),
    /// Daemon lifecycle or topology changed, including work not open in a tab.
    LairExplorerInvalidated,
    /// Agent status of this Window's attached Dojos changed. Display data only.
    AgentStatus(WindowAgentStatus),
    /// The daemon accepted a clear for one live incarnation; the next topology
    /// poll supersedes this local application.
    AgentStatusCleared {
        splint_id: SplintId,
        incarnation: u64,
    },
    Theme(ThemeUpdate),
    Font(FontUpdate),
    /// The access inventory, or the outcome of an access command.
    Access(WindowAccessUpdate),
    /// Plan 0061 M3.12b: after a daemon connection lost during a handoff, the
    /// topology manager reconnected and resnapshotted every tab (the `Apply`
    /// updates ahead of this one). `exited` names the Splints that ended
    /// meanwhile, by tab. The frontend ends the handoff pause on this update.
    Reconnected {
        daemon_generation: u64,
        /// The reconnection epoch this resnapshot answers.
        reconnect_epoch: u64,
        exited: Vec<(DojoId, SplintId)>,
    },
    Closed,
    Shutdown(String),
    /// Tags any topology update with its originating local or remote [`EndpointId`].
    Endpoint {
        endpoint: EndpointId,
        update: Box<WindowTopologyUpdate>,
    },
    /// Updates the floating scratchpad pane set for one Dojo.
    FloatingUpdated {
        endpoint: EndpointId,
        topology_revision: TopologyRevision,
        dojo_id: DojoId,
        floating: Vec<FloatingSplint>,
        added: Vec<WindowPaneOptions>,
        removed: Vec<SplintId>,
        focused: Option<SplintId>,
    },
    /// Reports live connection/reconnection status for a remote SSH endpoint slot.
    RemoteStatus {
        endpoint: EndpointId,
        status: RemoteSessionStatus,
    },
    /// Restores a remote tab placeholder in exact tab order after a local ADR 0011
    /// upgrade while non-interactive SSH reconnect is in progress.
    RemoteTabPending {
        endpoint: EndpointId,
        lair_id: LairId,
        dojo_id: DojoId,
        focus: Option<SplintId>,
        status: RemoteSessionStatus,
    },
    /// Reports a failure launching the scrollback-in-`$EDITOR` scratchpad capture.
    ScrollbackEditorFailed(String),
}

impl WindowTopologyUpdate {
    /// Wraps `self` with its originating [`EndpointId`].
    #[must_use]
    pub fn with_endpoint(self, endpoint: EndpointId) -> Self {
        match self {
            Self::Endpoint { update, .. } => Self::Endpoint { endpoint, update },
            other => Self::Endpoint {
                endpoint,
                update: Box::new(other),
            },
        }
    }

    /// Only the launch endpoint sends updates without a wrapper.
    #[must_use]
    pub fn from_stream(self, primary: &EndpointId) -> (EndpointId, Self) {
        match self {
            Self::Endpoint { endpoint, update } => (endpoint, *update),
            other => (primary.clone(), other),
        }
    }

    /// Returns the explicit originating [`EndpointId`], defaulting to
    /// [`EndpointId::Local`] for untagged updates.
    #[must_use]
    pub fn endpoint(&self) -> EndpointId {
        match self {
            Self::Endpoint { endpoint, .. }
            | Self::FloatingUpdated { endpoint, .. }
            | Self::RemoteStatus { endpoint, .. }
            | Self::RemoteTabPending { endpoint, .. } => endpoint.clone(),
            _ => EndpointId::Local,
        }
    }

    /// Flush all earlier deferred pane replacements before input resumes.
    #[must_use]
    pub fn completes_reconnection(&self) -> bool {
        match self {
            Self::Endpoint { update, .. } => update.completes_reconnection(),
            Self::Reconnected { .. } => true,
            _ => false,
        }
    }

    /// Whether this update waits while the inline Dojo picker is open, so the
    /// picker never acts on a layout it did not show. A background tab
    /// (Plan 0067 M3) changes nothing the picker shows and is never deferred:
    /// the topology manager waits for its acknowledgement.
    #[must_use]
    pub fn defers_for_inline_picker(&self) -> bool {
        match self {
            Self::Endpoint { update, .. } => update.defers_for_inline_picker(),
            Self::Apply { .. }
            | Self::FloatingUpdated { .. }
            | Self::OpenTab { activate: true, .. }
            | Self::ActivateTab { .. }
            | Self::ActivateSplint { .. }
            | Self::RemoveTab { .. }
            | Self::UpdateIdentity(_) => true,
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picker_target(action: NavigationAction) -> SessionPickerTarget {
        SessionPickerTarget {
            topology_revision: TopologyRevision::new(3),
            lair_id: LairId::new(),
            dojo_id: DojoId::new(),
            action,
        }
    }

    #[test]
    fn only_a_background_tab_opens_under_the_inline_picker() {
        let lair_id = LairId::new();
        let dojo_id = DojoId::new();
        let splint = splinterm_core::Splint::shell("/tmp".into());
        let focused = splint.id;
        let open = |activate| {
            let (acknowledged, _) = tokio::sync::oneshot::channel();
            WindowTopologyUpdate::OpenTab {
                identity: WindowDojoIdentity {
                    topology_revision: TopologyRevision::new(3),
                    lair_id,
                    dojo_id,
                    lair_name: "agent".into(),
                    lair_retention: LairRetention::default(),
                    dojo_name: "Dojo 2".into(),
                },
                layout: LayoutNode::Leaf(splint.clone()),
                panes: Vec::new(),
                focused,
                acknowledged,
                explorer_target: None,
                activate,
            }
        };
        assert!(open(true).defers_for_inline_picker());
        assert!(!open(false).defers_for_inline_picker());
        assert!(
            WindowTopologyUpdate::ActivateTab {
                dojo_id,
                explorer_target: None,
            }
            .defers_for_inline_picker()
        );
        assert!(!WindowTopologyUpdate::LairExplorerInvalidated.defers_for_inline_picker());
        assert!(
            WindowTopologyUpdate::Reconnected {
                daemon_generation: 2,
                reconnect_epoch: 4,
                exited: Vec::new(),
            }
            .with_endpoint(EndpointId::remote("beta").unwrap())
            .completes_reconnection()
        );
    }

    #[test]
    fn handoff_pause_holds_session_changes_and_lets_local_ui_through() {
        let lair_id = LairId::new();
        let dojo_id = DojoId::new();
        for command in [
            WindowTopologyCommand::CloseWindow,
            WindowTopologyCommand::RequestSessionPicker,
            WindowTopologyCommand::RequestLairExplorer {
                focused_splint: None,
            },
            WindowTopologyCommand::RequestSelector {
                kind: SelectorKind::Dojo,
                lair_id,
            },
            WindowTopologyCommand::ActivateTab { dojo_id },
            WindowTopologyCommand::OpenDojo {
                target: picker_target(NavigationAction::ActivateDojo),
                explorer_target: None,
            },
            WindowTopologyCommand::RequestLairPrompt {
                lair_id,
                kind: LairPromptKind::Preview,
                expected_retention: None,
            },
        ] {
            assert!(!command.paused_during_handoff(), "{command:?}");
        }
        for command in [
            WindowTopologyCommand::OpenDojo {
                target: picker_target(NavigationAction::AttachDojo),
                explorer_target: None,
            },
            WindowTopologyCommand::RequestLairPrompt {
                lair_id,
                kind: LairPromptKind::Rename,
                expected_retention: None,
            },
            WindowTopologyCommand::RequestDojoPrompt {
                dojo_id,
                kind: LairPromptKind::Terminate,
            },
            WindowTopologyCommand::NewDojo {
                lair_id,
                source_splint_id: SplintId::new(),
            },
            WindowTopologyCommand::CloseTab { dojo_id },
            WindowTopologyCommand::NavigateLair {
                current_lair_id: lair_id,
                direction: LairDirection::Next,
            },
            WindowTopologyCommand::AdjustRatio {
                dojo_id,
                target: SplintId::new(),
                delta: 50,
            },
        ] {
            assert!(command.paused_during_handoff(), "{command:?}");
        }
        // An Explorer menu's guarded command is classified by what it wraps.
        let target = ExplorerContextTarget {
            topology_revision: TopologyRevision::new(3),
            node: NavigationNodeId::Lair(lair_id),
            live_incarnation: None,
        };
        assert!(
            target
                .command(WindowTopologyCommand::CloseTab { dojo_id })
                .paused_during_handoff()
        );
        assert!(
            !target
                .command(WindowTopologyCommand::RequestLairPrompt {
                    lair_id,
                    kind: LairPromptKind::Preview,
                    expected_retention: None,
                })
                .paused_during_handoff()
        );
    }
}
