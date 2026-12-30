//! Wire differences for peers that negotiated v51. Project only per-connection
//! copies, before calculating encoded lengths or reserving event sequences.
use crate::{
    AuditOperation, ErrorCode, MutationPreflight, ProtocolError, Request, Response, SearchMode,
    SubscriptionEvent, TerminalRow, TerminalSnapshot, TopologyChangeKind, TopologySnapshot,
};

fn unsupported() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::UnsupportedOperation,
        "this operation requires Splinterm protocol v52 or newer",
    )
}

impl Request {
    /// Rejects features a legacy peer cannot implement. In particular an old
    /// decoder would silently ignore a regex mode and search for a literal.
    ///
    /// # Errors
    /// Returns an explicit unsupported-operation error before dispatch.
    pub fn check_version(&self, version: u16) -> Result<(), ProtocolError> {
        use MutationPreflight as M;
        if version < 52
            && matches!(
                self,
                Self::Attach {
                    omit_images: true,
                    ..
                } | Self::SwapSplints { .. }
                    | Self::RotateDojo { .. }
                    | Self::TransposeSplit { .. }
                    | Self::EqualizeDojo { .. }
                    | Self::BreakSplintToDojo { .. }
                    | Self::JoinSplintIntoDojo { .. }
                    | Self::AddFloatingSplint { .. }
                    | Self::AddFloatingSplintAutomation { .. }
                    | Self::ToggleFloatingSplint { .. }
                    | Self::SetFloatingSplintRect { .. }
                    | Self::CloseFloatingSplint { .. }
                    | Self::JumpPrompt { .. }
                    | Self::LastCommandOutput { .. }
                    | Self::StartSearchScrollback {
                        mode: SearchMode::Regex,
                        ..
                    }
                    | Self::SearchScrollback {
                        mode: SearchMode::Regex,
                        ..
                    }
                    | Self::PrepareMutation {
                        mutation: M::SwapSplints { .. }
                            | M::RotateDojo { .. }
                            | M::TransposeSplit { .. }
                            | M::EqualizeDojo { .. }
                            | M::BreakSplintToDojo { .. }
                            | M::JoinSplintIntoDojo { .. }
                            | M::AddFloatingSplint { .. }
                            | M::ToggleFloatingSplint { .. }
                            | M::SetFloatingSplintRect { .. }
                            | M::CloseFloatingSplint { .. }
                    }
            )
        {
            return Err(unsupported());
        }
        Ok(())
    }
}

fn tiled_only(snapshot: &mut TopologySnapshot) {
    snapshot.runtimes.retain(|runtime| {
        snapshot
            .topology
            .find_floating_splint(runtime.splint_id)
            .is_none()
    });
    snapshot.topology.project_tiled_only();
}

fn plain_row(row: &mut TerminalRow) {
    row.prompt_mark = None;
    row.hyperlinks.clear();
}

fn plain_snapshot(snapshot: &mut TerminalSnapshot) {
    snapshot.prompt_state = None;
    snapshot.cwd = None;
    snapshot.progress = None;
    snapshot.hyperlinks.clear();
    snapshot
        .visible_rows
        .iter_mut()
        .chain(&mut snapshot.scrollback_rows)
        .for_each(plain_row);
}

impl Response {
    /// Restricts a response to the data representable at the negotiated version.
    ///
    /// # Errors
    /// Refuses a response when projecting it would misrepresent its identity
    /// or silently omit an audit record.
    pub fn project_for_version(&mut self, version: u16) -> Result<(), ProtocolError> {
        use AuditOperation as A;
        if version >= 52 {
            return Ok(());
        }
        match self {
            Self::Topology { snapshot } | Self::TopologySubscribed { snapshot, .. } => {
                tiled_only(snapshot);
            }
            Self::Attached { snapshot, .. } => plain_snapshot(snapshot),
            Self::ScrollbackPage { page, .. } => {
                page.hyperlinks.clear();
                page.rows.iter_mut().for_each(plain_row);
            }
            Self::Splint {
                floating: Some(_), ..
            } => return Err(unsupported()),
            Self::AuditPage { page }
                if page.records.iter().any(|record| {
                    matches!(
                        record.operation,
                        A::SwapSplints
                            | A::RotateDojo
                            | A::TransposeSplit
                            | A::EqualizeDojo
                            | A::BreakSplintToDojo
                            | A::JoinSplintIntoDojo
                            | A::AddFloatingSplint
                            | A::ToggleFloatingSplint
                            | A::SetFloatingSplintRect
                            | A::CloseFloatingSplint
                            | A::JumpPrompt
                            | A::LastCommandOutput
                            | A::TerminalNotification
                    )
                }) =>
            {
                return Err(unsupported());
            }
            _ => {}
        }
        Ok(())
    }
}

impl SubscriptionEvent {
    /// Returns whether to send this event. Assign a sequence number only when
    /// this returns true, so legacy peers never see a gap from a skipped event.
    #[must_use]
    pub fn project_for_version(&mut self, version: u16) -> bool {
        use TopologyChangeKind as K;
        if version >= 52 {
            return true;
        }
        match self {
            Self::SemanticPrompt { .. } | Self::TerminalNotification { .. } => return false,
            Self::Snapshot { snapshot } => plain_snapshot(snapshot),
            Self::Update { update } => {
                update.prompt_state = None;
                update.cwd = None;
                update.progress = None;
                update.hyperlinks = None;
                for patch in &mut update.rows {
                    plain_row(&mut patch.row);
                }
                if let Some(history) = &mut update.scrollback {
                    history.rows.iter_mut().for_each(plain_row);
                }
            }
            Self::TopologyChanged { change } => {
                tiled_only(&mut change.snapshot);
                if matches!(
                    change.kind,
                    K::SplintsSwapped
                        | K::DojoRotated
                        | K::SplitTransposed
                        | K::DojoEqualized
                        | K::SplintBrokenToDojo
                        | K::SplintJoinedIntoDojo
                        | K::FloatingSplintAdded
                        | K::FloatingSplintToggled
                        | K::FloatingSplintRectChanged
                        | K::FloatingSplintClosed
                ) {
                    // v51 consumes the complete snapshot on a generic refresh.
                    change.kind = K::RuntimeChanged;
                }
            }
            _ => {}
        }
        true
    }
}
