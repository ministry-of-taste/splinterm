//! Daemon-to-frontend pane protocol bridge.

use std::future::Future;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
#[cfg(test)]
use splinterm::automation::response_protocol_error;
use splinterm::automation::{
    Connection, DaemonChange, DaemonIdentity, ImageContentLeaseSet, SharedImageContentCache,
    is_daemon_closed_connection, protocol_error,
};
use splinterm::config::AppConfig;
use splinterm::diagnostics::{DiagnosticErrorCode, DiagnosticEventCode, DiagnosticLevel};
use splinterm::endpoint::{
    ConnectionFactory, ForcedControlTransfer, ForcesInFlight, ImageTransport,
};
use splinterm::handoff_status::{HandoffStatusHub, HandoffStatusSource};
use splinterm::osc52::{Osc52Hub, QUERY_ANSWER_TIMEOUT};
use splinterm::{
    AuthorityStatus, PerfTraceCorrelation, TerminalGridLimits, WindowCommand, WindowPaneOptions,
    WindowUpdate,
};
use splinterm_core::{LayoutNode, SplintId};
use splinterm_protocol::{
    AccessGrant, AccessScope, CONTROL_RECLAIMED_BY_WINDOW, CommandOutputSpan, ControlLossReason,
    ControlMode, ControlTransferOutcome, ErrorCode, FORCED_TAKEOVER_AGENT_PROMPT_OPEN,
    FORCED_TAKEOVER_ALREADY_CONFIRMING, HandoffStatusPhase, LairAccessGrant, Request, Response,
    SearchMode, SemanticPromptEvent, ServerFrame, ServerLimits, SubscriptionEvent,
    TerminalNotification, TerminalSnapshot, TerminalUpdate,
    perf_trace::{PerfTraceEvent, emit_perf_trace, perf_trace_enabled},
    sanitize_terminal_notification,
};
use tokio::sync::mpsc;

use super::{
    notifications::DesktopNotificationHub,
    scrollback_editor::{
        MAX_CAPTURE_BYTES, MAX_CAPTURE_LINES, row_plain_text, sanitize_scrollback_text,
    },
};

pub(in crate::app) const WINDOW_UPDATE_QUEUE: usize = 4;
pub(in crate::app) const WINDOW_COMMAND_QUEUE: usize = 64;

pub(in crate::app) struct Attachment {
    pub(in crate::app) subscription_id: u64,
    pub(in crate::app) snapshot: TerminalSnapshot,
}

#[allow(
    clippy::large_enum_variant,
    reason = "subscription events already own bounded protocol snapshots"
)]
#[derive(Debug, PartialEq)]
pub(in crate::app) enum EventAction {
    Ignore,
    /// An in-order event that changes no terminal state, such as handoff
    /// status, which may ride any subscription; it only advances the sequence.
    Skip {
        sequence: u64,
    },
    Snapshot {
        sequence: u64,
        snapshot: TerminalSnapshot,
    },
    Update {
        sequence: u64,
        update: TerminalUpdate,
    },
    SemanticPrompt {
        sequence: u64,
        event: SemanticPromptEvent,
    },
    TerminalNotification {
        sequence: u64,
        notification: TerminalNotification,
    },
    Resynchronize,
    Exited,
    Shutdown,
}

pub(in crate::app) fn classify_subscription_event(
    expected_subscription: u64,
    last_sequence: u64,
    subscription_id: u64,
    sequence: u64,
    event: SubscriptionEvent,
) -> EventAction {
    if subscription_id != expected_subscription {
        return EventAction::Ignore;
    }
    match event {
        SubscriptionEvent::Exited { .. } => EventAction::Exited,
        SubscriptionEvent::AccessRevoked { .. } => EventAction::Shutdown,
        _ if last_sequence.checked_add(1) != Some(sequence) => EventAction::Resynchronize,
        SubscriptionEvent::Snapshot { snapshot } => EventAction::Snapshot { sequence, snapshot },
        SubscriptionEvent::Update { update } => EventAction::Update { sequence, update },
        SubscriptionEvent::SemanticPrompt { mark, .. } => EventAction::SemanticPrompt {
            sequence,
            event: mark,
        },
        SubscriptionEvent::TerminalNotification { notification, .. } => {
            EventAction::TerminalNotification {
                sequence,
                notification,
            }
        }
        SubscriptionEvent::ResyncRequired { .. } => EventAction::Resynchronize,
        SubscriptionEvent::HandoffStatus { .. } => EventAction::Skip { sequence },
        SubscriptionEvent::TopologyChanged { .. }
        | SubscriptionEvent::TopologyResyncRequired { .. }
        | SubscriptionEvent::ControlStatusChanged { .. }
        | SubscriptionEvent::ControlTransferRequested { .. }
        | SubscriptionEvent::ControlTransferResolved { .. }
        | SubscriptionEvent::AgentStatusChanged { .. }
        | SubscriptionEvent::ConsentOffered { .. }
        | SubscriptionEvent::ConsentOfferWithdrawn { .. }
        | SubscriptionEvent::ClipboardSet { .. }
        | SubscriptionEvent::ClipboardQuery { .. } => EventAction::Ignore,
    }
}

pub(in crate::app) fn update_advances_from(update: &TerminalUpdate, current_revision: u64) -> bool {
    update.base_revision == current_revision && update.revision > current_revision
}

pub(in crate::app) fn validate_attached_snapshot(
    snapshot: &TerminalSnapshot,
    splint_id: SplintId,
    incarnation: u64,
) -> Result<()> {
    snapshot
        .validate()
        .map_err(|error| anyhow::anyhow!(error.message.clone()))?;
    if snapshot.splint_id != splint_id || snapshot.incarnation != incarnation {
        bail!("splinterd returned a snapshot for a different live Splint identity");
    }
    Ok(())
}

pub(in crate::app) async fn attach(
    connection: &mut Connection,
    splint_id: SplintId,
    incarnation: u64,
) -> Result<Attachment> {
    let Response::Attached {
        subscription_id,
        snapshot,
        ..
    } = connection
        .request(Request::Attach {
            splint_id,
            incarnation: Some(incarnation),
            scrollback_rows: splinterm_protocol::MAX_SNAPSHOT_SCROLLBACK_ROWS,
            omit_images: false,
        })
        .await?
    else {
        bail!("splinterd did not return an attached terminal snapshot");
    };
    validate_attached_snapshot(&snapshot, splint_id, incarnation)?;
    Ok(Attachment {
        subscription_id,
        snapshot,
    })
}

pub(in crate::app) async fn resynchronize(
    connection: &mut Connection,
    old_subscription: u64,
    splint_id: SplintId,
    incarnation: u64,
) -> Result<Attachment> {
    let _ = connection
        .request(Request::Detach {
            subscription_id: old_subscription,
        })
        .await?;
    attach(connection, splint_id, incarnation).await
}

pub(in crate::app) fn authority_status(
    grants: Vec<AccessGrant>,
    lair_grants: Vec<LairAccessGrant>,
    development_bypass: bool,
) -> AuthorityStatus {
    let mut status = grants
        .into_iter()
        .filter(|grant| grant.grant_id != 0)
        .map(|grant| {
            let scopes = grant
                .scopes
                .iter()
                .map(|scope| scope.label())
                .collect::<Vec<_>>()
                .join(", ");
            (grant.grant_id, format!("{}: {scopes}", grant.requester))
        })
        .collect::<Vec<_>>();
    status.extend(
        lair_grants
            .into_iter()
            .filter(|grant| grant.grant_id != 0)
            .map(|grant| {
                let scopes = grant
                    .scopes
                    .iter()
                    .map(|scope| scope.label())
                    .collect::<Vec<_>>()
                    .join(", ");
                (
                    grant.grant_id,
                    format!("{} · Lair access: {scopes}", grant.requester),
                )
            }),
    );
    AuthorityStatus {
        grants: status,
        development_bypass,
    }
}

pub(in crate::app) async fn load_authority_status(
    connection: &mut Connection,
    splint_id: SplintId,
    incarnation: u64,
) -> Result<AuthorityStatus> {
    match connection
        .request(Request::AuthorizationStatus {
            splint_id,
            incarnation: Some(incarnation),
        })
        .await?
    {
        Response::AuthorizationStatus {
            grants,
            lair_grants,
            persistent: _,
            development_bypass,
            ..
        } => Ok(authority_status(grants, lair_grants, development_bypass)),
        _ => bail!("splinterd did not return authorization status"),
    }
}

pub(in crate::app) fn validate_scrollback_page_response(
    page: &splinterm_protocol::ScrollbackPage,
    splint_id: SplintId,
    incarnation: u64,
    terminal_revision: u64,
    history_generation: u64,
    before_row_id: u64,
) -> Result<()> {
    page.validate()
        .map_err(|error| anyhow::anyhow!(error.message))?;
    if page.splint_id != splint_id
        || page.incarnation != incarnation
        || page.terminal_revision != terminal_revision
        || page.history_generation != history_generation
        || page
            .rows
            .iter()
            .filter_map(|row| row.row_id)
            .any(|row_id| row_id >= before_row_id)
    {
        bail!("splinterd returned a scrollback page outside the requested bounds");
    }
    Ok(())
}

pub(in crate::app) async fn fetch_scrollback_pages(
    connection: &mut Connection,
    splint_id: SplintId,
    incarnation: u64,
    terminal_revision: u64,
    history_generation: u64,
    mut before_row_id: u64,
) -> Result<Option<Vec<splinterm_protocol::ScrollbackPage>>> {
    const PREFETCH_PAGE_COUNT: usize = 4;
    // Output that keeps arriving moves the terminal revision between the
    // frontend's request and each page. History rows never change within one
    // generation, so a page is re-read at the newer revision a few times
    // before the frontend resynchronizes and loses its place.
    const REVISION_RETRIES: usize = 4;
    let started = std::time::Instant::now();
    let mut pages = Vec::with_capacity(PREFETCH_PAGE_COUNT);
    let mut retries = 0;
    let mut terminal_revision = terminal_revision;
    while pages.len() < PREFETCH_PAGE_COUNT {
        let response = connection
            .request(Request::ScrollbackPage {
                splint_id,
                incarnation,
                terminal_revision,
                history_generation,
                before_row_id,
                max_rows: splinterm_protocol::MAX_SCROLLBACK_PAGE_ROWS,
            })
            .await?;
        let page = match response {
            Response::ScrollbackPage { page, .. } => page,
            Response::ScrollbackResyncRequired {
                current_revision,
                history_generation: current_generation,
                ..
            } if current_generation == history_generation
                && current_revision > terminal_revision
                && retries < REVISION_RETRIES =>
            {
                retries += 1;
                terminal_revision = current_revision;
                continue;
            }
            Response::ScrollbackResyncRequired { .. } => return Ok(None),
            _ => bail!("splinterd did not return a scrollback page"),
        };
        validate_scrollback_page_response(
            &page,
            splint_id,
            incarnation,
            terminal_revision,
            history_generation,
            before_row_id,
        )?;
        let next_before = page.rows.first().and_then(|row| row.row_id);
        let has_older = page.has_older;
        if page.rows.is_empty() {
            break;
        }
        pages.push(page);
        if !has_older {
            break;
        }
        let Some(next_before) = next_before else {
            break;
        };
        before_row_id = next_before;
    }
    if std::env::var_os("SPLINTERM_SCROLL_TRACE").is_some() {
        eprintln!(
            "scroll-trace page_batch_us={} pages={} rows={}",
            started.elapsed().as_micros(),
            pages.len(),
            pages.iter().map(|page| page.rows.len()).sum::<usize>(),
        );
    }
    Ok(Some(pages))
}

pub(in crate::app) struct ControllerOutputs {
    pub(in crate::app) updates: mpsc::Sender<WindowUpdate>,
    pub(in crate::app) resyncs: mpsc::Sender<()>,
    /// This pane's report into its Window's handoff status (Plan 0061
    /// M3.12a). The controller reports what its control subscription hears,
    /// and drops paused commands whichever pane heard the pause first.
    pub(in crate::app) handoff: HandoffStatusSource,
    /// The Window's forced takeovers in flight, which this pane's force
    /// joins while it waits (Plan 0072 M3).
    pub(in crate::app) forces: ForcesInFlight,
    /// The Window's OSC 52 requests: the controller hands its control
    /// subscription's clipboard sets and queries to the frontend (Plan 0074
    /// M2).
    pub(in crate::app) osc52: Osc52Hub,
}

type PaneResize = (u16, u16, u16, u16);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::app) struct PendingPaneResize {
    pub(in crate::app) size: PaneResize,
    pub(in crate::app) claim_control: bool,
    /// Plan 0072 M2b: the person resized the focused Window, so the pane
    /// takes control from any holder. One drag debounced into one resize
    /// takes it once.
    pub(in crate::app) reclaim: bool,
}

impl PendingPaneResize {
    fn from_command(command: WindowCommand) -> std::result::Result<Self, WindowCommand> {
        match command {
            WindowCommand::Resize {
                columns,
                rows,
                pixel_width,
                pixel_height,
            } => Ok(Self {
                size: (columns, rows, pixel_width, pixel_height),
                claim_control: true,
                reclaim: false,
            }),
            WindowCommand::PrepareResize {
                columns,
                rows,
                pixel_width,
                pixel_height,
            } => Ok(Self {
                size: (columns, rows, pixel_width, pixel_height),
                claim_control: false,
                reclaim: false,
            }),
            WindowCommand::ReclaimResize {
                columns,
                rows,
                pixel_width,
                pixel_height,
            } => Ok(Self {
                size: (columns, rows, pixel_width, pixel_height),
                claim_control: true,
                reclaim: true,
            }),
            command => Err(command),
        }
    }

    fn merge(&mut self, next: Self) {
        self.size = next.size;
        self.claim_control |= next.claim_control;
        self.reclaim |= next.reclaim;
    }

    fn into_command(self) -> WindowCommand {
        let (columns, rows, pixel_width, pixel_height) = self.size;
        if self.reclaim {
            WindowCommand::ReclaimResize {
                columns,
                rows,
                pixel_width,
                pixel_height,
            }
        } else if self.claim_control {
            WindowCommand::Resize {
                columns,
                rows,
                pixel_width,
                pixel_height,
            }
        } else {
            WindowCommand::PrepareResize {
                columns,
                rows,
                pixel_width,
                pixel_height,
            }
        }
    }
}

pub(in crate::app) fn queue_pane_resize(
    pending: &mut Option<PendingPaneResize>,
    deadline: &mut Option<tokio::time::Instant>,
    next: PendingPaneResize,
    delay: Duration,
    now: tokio::time::Instant,
) -> Option<WindowCommand> {
    if delay.is_zero() {
        return Some(next.into_command());
    }
    if let Some(pending) = pending {
        pending.merge(next);
    } else {
        *pending = Some(next);
    }
    *deadline = Some(now + delay);
    None
}

pub(in crate::app) async fn wait_for_resize_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// The bytes of a focus report this Window generated under DECSET 1004.
const fn focus_report_bytes(focused: bool) -> &'static [u8] {
    if focused { b"\x1b[I" } else { b"\x1b[O" }
}

/// Terminal input to send for a command, and whether it is a focus report
/// this Window generated rather than input from the user.
fn terminal_input(command: WindowCommand) -> Option<(Vec<u8>, bool)> {
    match command {
        WindowCommand::Input(bytes) | WindowCommand::SynchronizedInput(bytes) => {
            Some((bytes, false))
        }
        WindowCommand::FocusReport(focused) => Some((focus_report_bytes(focused).to_vec(), true)),
        _ => None,
    }
}

fn input_requests(
    controller_id: u64,
    splint_id: SplintId,
    incarnation: u64,
    bytes: &[u8],
    focus_report: bool,
    maximum_input_bytes: usize,
) -> Result<Vec<Request>> {
    if maximum_input_bytes == 0 {
        bail!("splinterd advertised a zero terminal input limit");
    }
    Ok(bytes
        .chunks(maximum_input_bytes)
        .map(|chunk| Request::Input {
            controller_id,
            splint_id,
            incarnation,
            bytes: chunk.to_vec(),
            focus_report,
        })
        .collect())
}

/// Appends the Input commands queued directly behind `first`, so they cost one
/// daemon round trip instead of one each.
///
/// Coalescing stops at the first queued command that is not Input, or at an
/// Input that would push the total past `limit`, the daemon's per-request
/// input bound. That command is returned unchanged for the caller to handle
/// next, so byte order and order relative to every other command are kept.
/// `first` alone may still exceed `limit`; `input_requests` splits it.
fn coalesce_input(
    first: Vec<u8>,
    limit: usize,
    mut next_queued: impl FnMut() -> Option<WindowCommand>,
) -> (Vec<u8>, Option<WindowCommand>) {
    let mut bytes = first;
    while bytes.len() < limit {
        match next_queued() {
            None => break,
            Some(WindowCommand::Input(more)) if more.len() <= limit - bytes.len() => {
                bytes.extend(more);
            }
            Some(barrier) => return (bytes, Some(barrier)),
        }
    }
    (bytes, None)
}

const PASTE_START: &[u8] = b"\x1b[200~";
const PASTE_END: &[u8] = b"\x1b[201~";
const PASTE_CLOSE_ATTEMPTS: usize = 10;
const PASTE_CLOSE_RETRY: Duration = Duration::from_millis(50);

/// Plan 0074: whether input sent so far opened a bracketed paste it did not
/// close, as when the daemon's full input queue cut the paste short.
fn bracketed_paste_left_open(sent: &[u8]) -> bool {
    let last = |marker: &[u8]| {
        sent.windows(marker.len())
            .rposition(|window| window == marker)
    };
    match (last(PASTE_START), last(PASTE_END)) {
        (Some(start), Some(end)) => start > end,
        (Some(_), None) => true,
        (None, _) => false,
    }
}

/// Plan 0074: sends the closing marker of a bracketed paste the daemon's
/// full input queue cut short, so the program does not stay in paste mode.
/// The queue drains as the program reads, so a full queue is tried again
/// for a moment. `false` when the marker still could not be sent: the
/// caller then sends it ahead of the next input. A handoff refusal drops
/// it, as it drops all input.
async fn close_cut_paste(
    control: &mut Connection,
    controller_id: u64,
    splint_id: SplintId,
    incarnation: u64,
) -> Result<bool> {
    for attempt in 0..PASTE_CLOSE_ATTEMPTS {
        if attempt > 0 {
            tokio::time::sleep(PASTE_CLOSE_RETRY).await;
        }
        let request = Request::Input {
            controller_id,
            splint_id,
            incarnation,
            bytes: PASTE_END.to_vec(),
            focus_report: false,
        };
        match control.request(request).await {
            Ok(response) if terminal_action_matches(&response, splint_id, incarnation) => {
                return Ok(true);
            }
            Ok(_) => bail!("splinterd did not acknowledge a window input command"),
            Err(error) if recoverable_input_error(&error) => {}
            Err(error) if handoff_refused(&error) => return Ok(true),
            // Still owed; the control subscription ends the lost lease.
            Err(error) if lost_lease(&error).is_some() => return Ok(false),
            Err(error) => return Err(error),
        }
    }
    Ok(false)
}

/// Plan 0072 M2b: whether the daemon refused a request bearing this pane's
/// controller lease because the lease is gone, and whether a Window took it
/// by resizing (`Some(true)`) or it ended otherwise (`Some(false)`), as by
/// another Window's forced takeover. The control subscription says so too,
/// but the refusal can arrive first.
pub(in crate::app) fn lost_lease(error: &anyhow::Error) -> Option<bool> {
    protocol_error(error)
        .filter(|error| error.code == ErrorCode::Unauthorized)
        .map(|error| error.message == CONTROL_RECLAIMED_BY_WINDOW)
}

/// Plan 0072 M2b: makes a pane whose lease is gone a viewer, as its control
/// subscription would. The pane keeps working and keeps its requested size
/// for its next acquisition.
async fn forget_lost_lease(
    active_controller: &mut Option<u64>,
    updates: &mpsc::Sender<WindowUpdate>,
    reclaimed: bool,
) {
    if active_controller.take().is_none() {
        return;
    }
    let _ = updates.send(WindowUpdate::Control(false)).await;
    if reclaimed {
        let _ = updates.send(WindowUpdate::ControlReclaimed).await;
    }
}

fn recoverable_input_error(error: &anyhow::Error) -> bool {
    protocol_error(error).is_some_and(|error| error.code == ErrorCode::ResourceLimit)
}

/// A request the daemon refused because a handoff fenced it. The Window's
/// pause may not have arrived yet; the command is dropped, never retried.
pub(in crate::app) fn handoff_refused(error: &anyhow::Error) -> bool {
    protocol_error(error).is_some_and(|error| error.code == ErrorCode::HandoffInProgress)
}

/// A handshake the daemon refused because this client is not the installed
/// graphical client it trusts, as after an upgrade or a rollback replaced
/// the installed build (AGENTS.md section 4.4). Retrying cannot help; only a
/// Window reopened from the launcher runs the trusted build (Plan 0061
/// M3.12b). Window continuation (M3.14-M3.16) relaunches instead.
pub(in crate::app) fn refused_as_untrusted(error: &anyhow::Error) -> bool {
    protocol_error(error).is_some_and(|error| error.code == ErrorCode::Unauthorized)
}

/// What a Window whose client build the daemon no longer trusts reports.
pub(in crate::app) const UNTRUSTED_AFTER_UPGRADE: &str = "splinterm: splinterd no longer trusts this client build, as after an upgrade replaced it; reopen this Window from the launcher";

/// Whether the controller drops `command` while its Window's input is paused
/// for a daemon handoff: terminal input, resize, and control transfer. Reads
/// (scrollback, search, resynchronization) and the releases a fenced daemon
/// still serves (control release, access revocation) pass. Dropped commands
/// are not queued; the frontend re-sends its geometry when the pause ends.
pub(in crate::app) const fn paused_during_handoff(command: &WindowCommand) -> bool {
    match command {
        WindowCommand::Input(_)
        | WindowCommand::SynchronizedInput(_)
        | WindowCommand::FocusReport(_)
        | WindowCommand::Resize { .. }
        | WindowCommand::PrepareResize { .. }
        | WindowCommand::ReclaimResize { .. }
        | WindowCommand::RequestControlTransfer
        | WindowCommand::DecideControlTransfer { .. }
        | WindowCommand::ForceControlTransfer => true,
        WindowCommand::Resynchronize
        | WindowCommand::FetchScrollback { .. }
        | WindowCommand::RevokeAccess(_)
        | WindowCommand::CancelPendingAccess
        | WindowCommand::Search { .. }
        | WindowCommand::SearchWithMode { .. }
        | WindowCommand::JumpPrompt { .. }
        | WindowCommand::LastCommandOutput { .. }
        | WindowCommand::CancelReclaim
        | WindowCommand::ReleaseControl => false,
    }
}

/// The handoff status a control-subscription frame carries, if any.
pub(in crate::app) fn handoff_status_event(
    frame: &ServerFrame,
    subscription_id: u64,
) -> Option<(u64, HandoffStatusPhase)> {
    match frame {
        ServerFrame::Event {
            subscription_id: event_subscription,
            event:
                SubscriptionEvent::HandoffStatus {
                    daemon_generation,
                    phase,
                },
            ..
        } if *event_subscription == subscription_id => Some((*daemon_generation, *phase)),
        _ => None,
    }
}

pub(in crate::app) fn terminal_action_matches(
    response: &Response,
    splint_id: SplintId,
    incarnation: u64,
) -> bool {
    matches!(
        response,
        Response::TerminalActionAcknowledged {
            splint_id: acknowledged_splint,
            incarnation: acknowledged_incarnation,
            ..
        } if *acknowledged_splint == splint_id && *acknowledged_incarnation == incarnation
    )
}

/// Applies the pane's latest requested size once this pane controls it.
///
/// Called whenever control is (re)acquired. Another client can resize the
/// Splint while this pane does not control it, and the frontend never resends
/// a size it already sent, so every acquisition re-applies the size the pane
/// last asked for, even one the daemon already applied once.
pub(in crate::app) async fn apply_requested_pane_resize(
    control: &mut Connection,
    controller_id: Option<u64>,
    requested_resize: Option<PaneResize>,
    splint_id: SplintId,
    incarnation: u64,
) -> Result<()> {
    let (Some(controller_id), Some((columns, rows, pixel_width, pixel_height))) =
        (controller_id, requested_resize)
    else {
        return Ok(());
    };
    let response = match control
        .request(Request::Resize {
            controller_id,
            splint_id,
            incarnation,
            columns,
            rows,
            pixel_width,
            pixel_height,
        })
        .await
    {
        Ok(response) => response,
        // Fenced by a handoff: dropped, and re-sent by the frontend on resume.
        Err(error) if handoff_refused(&error) => return Ok(()),
        // Taken again at once (Plan 0072 M2b): kept for the next acquisition;
        // the control subscription ends the lost lease.
        Err(error) if lost_lease(&error).is_some() => return Ok(()),
        Err(error) => return Err(error),
    };
    if !terminal_action_matches(&response, splint_id, incarnation) {
        bail!("splinterd did not acknowledge the requested pane resize");
    }
    Ok(())
}

pub(in crate::app) async fn ensure_pane_control(
    control: &mut Connection,
    active_controller: &mut Option<u64>,
    requested_resize: &mut Option<PaneResize>,
    updates: &mpsc::Sender<WindowUpdate>,
    splint_id: SplintId,
    incarnation: u64,
    apply_requested_resize: bool,
) -> Result<Option<u64>> {
    if let Some(controller_id) = *active_controller {
        return Ok(Some(controller_id));
    }
    let Some(controller_id) = optional_pane_controller(
        control
            .acquire_control(
                splint_id,
                incarnation,
                vec![ControlMode::Input, ControlMode::Resize],
            )
            .await,
    )?
    else {
        let _ = updates.send(WindowUpdate::Control(false)).await;
        return Ok(None);
    };
    *active_controller = Some(controller_id);
    let _ = updates.send(WindowUpdate::Control(true)).await;
    if apply_requested_resize {
        apply_requested_pane_resize(
            control,
            *active_controller,
            *requested_resize,
            splint_id,
            incarnation,
        )
        .await?;
    }
    Ok(Some(controller_id))
}

pub(in crate::app) async fn handle_scrollback_fetch(
    control: &mut Connection,
    outputs: &ControllerOutputs,
    splint_id: SplintId,
    incarnation: u64,
    terminal_revision: u64,
    history_generation: u64,
    before_row_id: u64,
) -> Result<bool> {
    let pages = fetch_scrollback_pages(
        control,
        splint_id,
        incarnation,
        terminal_revision,
        history_generation,
        before_row_id,
    )
    .await?;
    // An empty batch is still delivered: it ends the frontend's pending
    // request, which otherwise blocks further history requests until the next
    // terminal update.
    if let Some(pages) = pages {
        return Ok(outputs
            .updates
            .send(WindowUpdate::ScrollbackPages(pages))
            .await
            .is_ok());
    }
    let _ = outputs
        .updates
        .send(WindowUpdate::ScrollbackResyncRequired)
        .await;
    // As for Resynchronize: one already waiting covers it.
    Ok(!matches!(
        outputs.resyncs.try_send(()),
        Err(mpsc::error::TrySendError::Closed(()))
    ))
}

pub(in crate::app) fn resolved_resize_request(
    controller_id: Option<u64>,
    requested_resize: &mut Option<PaneResize>,
    identity: (SplintId, u64),
    resize: PaneResize,
) -> Option<Request> {
    *requested_resize = Some(resize);
    let controller_id = controller_id?;
    let (splint_id, incarnation) = identity;
    Some(Request::Resize {
        controller_id,
        splint_id,
        incarnation,
        columns: resize.0,
        rows: resize.1,
        pixel_width: resize.2,
        pixel_height: resize.3,
    })
}

pub(in crate::app) async fn active_resize_request(
    control: &mut Connection,
    active_controller: &mut Option<u64>,
    requested_resize: &mut Option<PaneResize>,
    updates: &mpsc::Sender<WindowUpdate>,
    identity: (SplintId, u64),
    resize: PaneResize,
) -> Result<Option<Request>> {
    let (splint_id, incarnation) = identity;
    let controller_id = ensure_pane_control(
        control,
        active_controller,
        requested_resize,
        updates,
        splint_id,
        incarnation,
        false,
    )
    .await?;
    Ok(resolved_resize_request(
        controller_id,
        requested_resize,
        (splint_id, incarnation),
        resize,
    ))
}

/// Plan 0072 M2b: takes control of a pane the person resized in this
/// Window, from whoever holds it. Returns whether the resize goes on as a
/// `Resize` does.
///
/// It asks even when the pane believes it holds control: the daemon keeps a
/// lease this connection still holds, and a lease another Window took a
/// moment ago is taken back instead of refusing the resize.
///
/// A daemon refusal is logged, never fatal, and leaves the pane a viewer.
/// When the daemon refused the request itself, as for a client it does not
/// trust to reclaim, the resize goes on and still takes control nobody
/// holds, as before Plan 0072; that refusal is logged once per pane, since
/// it repeats on every drag. Otherwise, as for a Splint that is gone, a
/// viewer only keeps the size for its next acquisition. A handoff fence and a
/// broken connection are returned: the resize is dropped as any other is,
/// and the pane reconnects.
pub(in crate::app) async fn reclaim_pane_control(
    control: &mut Connection,
    active_controller: &mut Option<u64>,
    updates: &mpsc::Sender<WindowUpdate>,
    identity: (SplintId, u64),
    refusal_logged: &mut bool,
) -> Result<bool> {
    let (splint_id, incarnation) = identity;
    let error = match control
        .reclaim_control(
            splint_id,
            incarnation,
            vec![ControlMode::Input, ControlMode::Resize],
        )
        .await
    {
        Ok(controller_id) => {
            if active_controller.replace(controller_id) != Some(controller_id) {
                let _ = updates.send(WindowUpdate::Control(true)).await;
            }
            return Ok(true);
        }
        Err(error) => error,
    };
    if handoff_refused(&error) {
        return Err(error);
    }
    let Some(refusal) = protocol_error(&error) else {
        return Err(error);
    };
    let refused_request = matches!(
        refusal.code,
        ErrorCode::Unauthorized | ErrorCode::UnsupportedOperation
    );
    if !refused_request || !std::mem::replace(refusal_logged, true) {
        eprintln!("splinterm could not take control of the resized pane: {error:#}");
    }
    // A pane that holds control resizes with it; a lease that is gone is
    // refused there and makes it a viewer.
    Ok(refused_request || active_controller.is_some())
}

/// A program's OSC 52 query this pane waits to answer (Plan 0074 M2).
pub(in crate::app) struct PendingOsc52Answer {
    query_id: u64,
    answer: tokio::sync::oneshot::Receiver<Vec<u8>>,
    deadline: tokio::time::Instant,
}

/// Hands a control-subscription clipboard event to the Window's frontend
/// and returns `None`, or returns any other frame unchanged. A query
/// replaces one still waiting: the daemon already answered that one empty.
pub(in crate::app) fn route_osc52_event(
    frame: ServerFrame,
    subscription_id: u64,
    hub: &Osc52Hub,
    pending: &mut Option<PendingOsc52Answer>,
) -> Option<ServerFrame> {
    match frame {
        ServerFrame::Event {
            subscription_id: event_subscription,
            event: SubscriptionEvent::ClipboardSet { selection, data },
            ..
        } if event_subscription == subscription_id => {
            hub.set(selection, &data);
            None
        }
        ServerFrame::Event {
            subscription_id: event_subscription,
            event:
                SubscriptionEvent::ClipboardQuery {
                    query_id,
                    selection,
                },
            ..
        } if event_subscription == subscription_id => {
            *pending = Some(PendingOsc52Answer {
                query_id,
                answer: hub.query(selection),
                deadline: tokio::time::Instant::now() + QUERY_ANSWER_TIMEOUT,
            });
            None
        }
        frame => Some(frame),
    }
}

/// The waiting query's ID and answer: the frontend's text, or empty when
/// it dropped the query or did not answer by the deadline.
pub(in crate::app) async fn next_osc52_answer(
    pending: &mut Option<PendingOsc52Answer>,
) -> (u64, Vec<u8>) {
    let Some(waiting) = pending.as_mut() else {
        return std::future::pending().await;
    };
    let text = tokio::time::timeout_at(waiting.deadline, &mut waiting.answer)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default();
    let query_id = waiting.query_id;
    *pending = None;
    (query_id, text)
}

/// Sends the daemon a query's answer. A refused answer is no failure of the
/// pane: the program has its empty reply already.
pub(in crate::app) async fn answer_osc52_query(
    control: &mut Connection,
    query_id: u64,
    text: &[u8],
) -> Result<()> {
    let data = splinterm_protocol::encode_clipboard_data(text).unwrap_or_default();
    match control
        .request(Request::AnswerClipboardQuery { query_id, data })
        .await
    {
        Ok(_) => Ok(()),
        Err(error) if protocol_error(&error).is_some() => Ok(()),
        Err(error) => Err(error),
    }
}

pub(in crate::app) async fn handle_control_event(
    frame: ServerFrame,
    subscription_id: u64,
    active_controller: &mut Option<u64>,
    updates: &mpsc::Sender<WindowUpdate>,
) -> Result<bool> {
    let ServerFrame::Event {
        subscription_id: event_subscription,
        event,
        ..
    } = frame
    else {
        bail!("splinterd sent an unexpected control-subscription frame");
    };
    if event_subscription != subscription_id {
        return Ok(false);
    }
    let mut control_acquired = false;
    match event {
        SubscriptionEvent::ControlStatusChanged { status } => {
            if !status.locally_owned {
                *active_controller = None;
            }
            let _ = updates
                .send(WindowUpdate::Control(status.locally_owned))
                .await;
            // Plan 0072 M2b: only the connection that lost the lease hears why.
            if status.lost_reason == Some(ControlLossReason::ReclaimedByWindow) {
                let _ = updates.send(WindowUpdate::ControlReclaimed).await;
            }
        }
        SubscriptionEvent::ControlTransferRequested { transfer_id } => {
            let _ = updates
                .send(WindowUpdate::ControlTransferRequested(transfer_id))
                .await;
        }
        SubscriptionEvent::ControlTransferResolved {
            outcome,
            controller_id,
            ..
        } => {
            if outcome == ControlTransferOutcome::Granted {
                *active_controller = controller_id;
                control_acquired = controller_id.is_some();
            }
            let _ = updates
                .send(WindowUpdate::ControlTransferResolved(outcome))
                .await;
        }
        _ => {}
    }
    Ok(control_acquired)
}

/// [`drive_controller`] on a command queue it owns, as the protocol tests
/// drive one controller.
#[cfg(test)]
#[allow(
    clippy::too_many_arguments,
    reason = "the controller task's whole configuration is passed through"
)]
pub(in crate::app) async fn run_controller(
    control: Connection,
    mut commands: mpsc::Receiver<WindowCommand>,
    outputs: ControllerOutputs,
    controller_id: Option<u64>,
    splint_id: SplintId,
    incarnation: u64,
    forced_control_transfer: ForcedControlTransfer,
    resize_delay_ms: u64,
    cancellation: tokio_util::sync::CancellationToken,
) -> Result<()> {
    drive_controller(
        ControllerStart::Initial(control, controller_id),
        &mut commands,
        &mut ControllerState::default(),
        outputs,
        splint_id,
        incarnation,
        forced_control_transfer,
        resize_delay_ms,
        cancellation,
    )
    .await
}

/// Only an initial connection may already hold a lease. A replacement
/// becomes visible to the Window only after its subscription succeeds.
pub(in crate::app) enum ControllerStart {
    Initial(Connection, Option<u64>),
    Reconnected(SubscribedControl),
}

pub(in crate::app) struct SubscribedControl {
    control: Connection,
    subscription_id: u64,
    locally_owned: bool,
}

async fn subscribe_pane_control(
    mut control: Connection,
    splint_id: SplintId,
    incarnation: u64,
) -> Result<SubscribedControl> {
    let Response::ControlSubscribed {
        subscription_id,
        status,
    } = control
        .request(Request::SubscribeControl {
            splint_id,
            incarnation,
        })
        .await?
    else {
        bail!("splinterd did not establish a control subscription");
    };
    if status.splint_id != splint_id || status.incarnation != incarnation {
        bail!("splinterd subscribed to a different Splint or process");
    }
    if subscription_id == 0 || status.validate().is_err() {
        bail!("splinterd returned an invalid control subscription");
    }
    Ok(SubscribedControl {
        control,
        subscription_id,
        locally_owned: status.locally_owned,
    })
}

/// Survives connection loss only for this pane and process incarnation.
/// No input bytes or controller lease survive a failed connection.
#[derive(Default)]
pub(in crate::app) struct ControllerState {
    requested_resize: Option<PaneResize>,
    paste_close_pending: bool,
    input_interrupted: bool,
}

/// Drives one controller. The supervisor retains the pane's state and
/// replaces the command queue when a new subscription is ready.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one task serializes control ownership, search, resize, input, and cancellation"
)]
pub(in crate::app) async fn drive_controller(
    start: ControllerStart,
    commands: &mut mpsc::Receiver<WindowCommand>,
    state: &mut ControllerState,
    outputs: ControllerOutputs,
    splint_id: SplintId,
    incarnation: u64,
    forced_control_transfer: ForcedControlTransfer,
    resize_delay_ms: u64,
    cancellation: tokio_util::sync::CancellationToken,
) -> Result<()> {
    let (subscribed, controller_id) = match start {
        ControllerStart::Initial(control, controller_id) => {
            let subscription = subscribe_pane_control(control, splint_id, incarnation);
            let subscribed = tokio::select! {
                biased;
                () = cancellation.cancelled() => return Ok(()),
                result = tokio::time::timeout(PANE_STREAM_ATTEMPT_DEADLINE, subscription) => {
                    result.map_err(|_| anyhow::anyhow!("control subscription timed out"))??
                }
            };
            (subscribed, controller_id)
        }
        ControllerStart::Reconnected(subscribed) => (subscribed, None),
    };
    let SubscribedControl {
        mut control,
        subscription_id: control_subscription,
        locally_owned,
    } = subscribed;
    let mut active_controller = controller_id.filter(|_| locally_owned);
    let requested_resize = &mut state.requested_resize;
    let mut pending_resize: Option<PendingPaneResize> = None;
    let mut resize_deadline = None;
    let mut deferred_command = None;
    let mut coalescing_barrier = None;
    let mut reclaim_refusal_logged = false;
    let mut osc52_answer = None;
    let mut osc52_lease = active_controller;
    let mut clipboard = outputs.osc52.for_pane(splint_id, incarnation);
    let resize_delay = Duration::from_millis(resize_delay_ms);
    tokio::select! {
        () = cancellation.cancelled() => return Ok(()),
        _ = outputs.updates.send(WindowUpdate::Control(locally_owned)) => {}
    }
    let result = async {
        loop {
                        if osc52_lease != active_controller {
                            clipboard = outputs.osc52.for_pane(splint_id, incarnation);
                            osc52_lease = active_controller;
                            osc52_answer = None;
                        }
            let (command, debounce_incoming_resize) = if let Some(command) = deferred_command.take()
            {
                (Some(command), false)
            } else {
                tokio::select! {
                    biased;
                    () = cancellation.cancelled() => break,
                    frame = control.next_server_frame() => {
                        let frame = frame?;
                        if let Some((generation, phase)) =
                            handoff_status_event(&frame, control_subscription)
                        {
                            outputs.handoff.observe(generation, phase);
                            continue;
                        }
                        let Some(frame) = route_osc52_event(
                            frame,
                            control_subscription,
                            &clipboard,
                            &mut osc52_answer,
                        ) else {
                            continue;
                        };
                        let control_acquired = handle_control_event(
                            frame,
                            control_subscription,
                            &mut active_controller,
                            &outputs.updates,
                        ).await?;
                        if control_acquired
                            && pending_resize.is_none()
                            && !outputs.handoff.input_paused()
                        {
                            apply_requested_pane_resize(
                                &mut control,
                                active_controller,
                                *requested_resize,
                                splint_id,
                                incarnation,
                            ).await?;
                        }
                        continue;
                    }
                    // A command taken from the queue while coalescing input is
                    // handled as if `recv` had just returned it, but only after
                    // cancellation and control changes, so a chain of oversized
                    // inputs cannot outrun a lost controller or a closing pane.
                    // The async block takes the barrier only when this branch wins.
                    command = async { coalescing_barrier.take() }, if coalescing_barrier.is_some() => {
                        (command, true)
                    }
                    // Plan 0074 M2: the Window's answer to a program's OSC 52
                    // query, or empty once it takes too long.
                    (query_id, text) = next_osc52_answer(&mut osc52_answer), if osc52_answer.is_some() => {
                        answer_osc52_query(&mut control, query_id, &text).await?;
                        continue;
                    }
                    command = commands.recv() => (command, true),
                    () = wait_for_resize_deadline(resize_deadline) => {
                        resize_deadline = None;
                        (
                            pending_resize.take().map(PendingPaneResize::into_command),
                            false,
                        )
                    }
                }
            };
            let (command, debounce_incoming_resize) = if let Some(command) = command {
                (command, debounce_incoming_resize)
            } else {
                resize_deadline = None;
                let Some(pending) = pending_resize.take() else {
                    break;
                };
                (pending.into_command(), false)
            };
            let command = if debounce_incoming_resize {
                match PendingPaneResize::from_command(command) {
                    Ok(next) => {
                        let Some(command) = queue_pane_resize(
                            &mut pending_resize,
                            &mut resize_deadline,
                            next,
                            resize_delay,
                            tokio::time::Instant::now(),
                        ) else {
                            continue;
                        };
                        command
                    }
                    // Plan 0072 M2b: the Window lost keyboard focus before a
                    // person's resize went out, so it does not take control.
                    Err(WindowCommand::CancelReclaim) => {
                        if let Some(pending) = &mut pending_resize {
                            pending.reclaim = false;
                        }
                        continue;
                    }
                    Err(command) => {
                        if let Some(pending) = pending_resize.take() {
                            resize_deadline = None;
                            deferred_command = Some(command);
                            pending.into_command()
                        } else {
                            command
                        }
                    }
                }
            } else {
                command
            };
            // Plan 0061 M3.12a: while the Window is paused for a daemon
            // handoff, terminal input, resize, and control transfer are
            // dropped here, not queued, even when they were queued before the
            // frontend saw the pause. The frontend re-sends its geometry once
            // the pause ends.
            if paused_during_handoff(&command) && outputs.handoff.input_paused() {
                continue;
            }
            let request = match command {
                WindowCommand::Input(_) | WindowCommand::SynchronizedInput(_) | WindowCommand::FocusReport(_) => {
                    let synchronized = matches!(command, WindowCommand::SynchronizedInput(_));
                    if synchronized && active_controller.is_none() {
                        // This tile became a viewer after the Window selected it.
                        // A broadcast must never acquire a replacement lease.
                        let _ = outputs.updates.try_send(WindowUpdate::InputDropped);
                        continue;
                    }
                    let Some((bytes, focus_report)) = terminal_input(command) else {
                        unreachable!("matched terminal input");
                    };
                    // One daemon round trip per queued keystroke makes remote
                    // input lag behind typing; send what is already queued at
                    // once. A generated focus report keeps its own flagged
                    // request, and the coalescer stops at one as a barrier.
                    let bytes = if focus_report || synchronized {
                        bytes
                    } else {
                        let (bytes, barrier) = coalesce_input(
                            bytes,
                            control.limits().maximum_input_bytes,
                            || commands.try_recv().ok(),
                        );
                        coalescing_barrier = barrier;
                        bytes
                    };
                    let controller_id = match ensure_pane_control(
                        &mut control,
                        &mut active_controller,
                        requested_resize,
                        &outputs.updates,
                        splint_id,
                        incarnation,
                        true,
                    )
                    .await
                    {
                        Ok(controller_id) => controller_id,
                        // Fenced before this pane heard the pause: dropped.
                        Err(error) if handoff_refused(&error) => continue,
                        Err(error) => {
                            state.input_interrupted = !focus_report;
                            return Err(error);
                        }
                    };
                    let Some(controller_id) = controller_id else {
                        continue;
                    };
                    // Plan 0074: the closing marker of a bracketed paste cut
                    // short earlier goes ahead of the next input.
                    let close_prepended = state.paste_close_pending && !focus_report;
                    let bytes = if close_prepended {
                        [PASTE_END, bytes.as_slice()].concat()
                    } else {
                        bytes
                    };
                    let maximum_input_bytes = control.limits().maximum_input_bytes;
                    let lengths = bytes.chunks(maximum_input_bytes.max(1)).map(<[u8]>::len);
                    let mut sent = 0;
                    let mut cut = false;
                    let mut interrupted = None;
                    for (request, length) in input_requests(
                        controller_id,
                        splint_id,
                        incarnation,
                        &bytes,
                        focus_report,
                        maximum_input_bytes,
                    )?
                    .into_iter()
                    .zip(lengths)
                    {
                        match control.request(request).await {
                            Ok(response)
                                if terminal_action_matches(&response, splint_id, incarnation) =>
                            {
                                sent += length;
                            }
                            Ok(_) => {
                                interrupted = Some((anyhow::anyhow!("splinterd did not acknowledge a window input command"), length));
                                break;
                            }
                            Err(error) if recoverable_input_error(&error) => {
                                eprintln!(
                                    "splinterm input queue saturated; dropping remaining terminal input"
                                );
                                cut = true;
                                break;
                            }
                            // Fenced before this pane heard the pause: the
                            // rest of the batch is dropped, not queued.
                            Err(error) if handoff_refused(&error) => break,
                            // Plan 0072 M2b: another Window took the lease, so
                            // the rest is dropped, as a viewer's input is.
                            Err(error) => {
                                let Some(reclaimed) = lost_lease(&error) else {
                                    interrupted = Some((error, length));
                                    break;
                                };
                                forget_lost_lease(
                                    &mut active_controller,
                                    &outputs.updates,
                                    reclaimed,
                                )
                                .await;
                                break;
                            }
                        }
                    }
                    if let Some((error, length)) = interrupted {
                        if !focus_report {
                            state.input_interrupted = true;
                            // Even an internal error can come after delivery,
                            // while the daemon builds the acknowledgement.
                            // Repair only if the paste is open both before and
                            // after the unconfirmed chunk.
                            let open_at = |end| {
                                (close_prepended && end < PASTE_END.len())
                                    || bracketed_paste_left_open(&bytes[..end])
                            };
                            state.paste_close_pending = open_at(sent) && open_at(sent + length);
                        }
                        return Err(error);
                    }
                    if focus_report {
                        continue;
                    }
                    // A refusal leaves the acknowledged prefix intact. A
                    // fenced or lost lease must wait for the next input.
                    state.paste_close_pending = close_prepended && sent < PASTE_END.len();
                    if cut {
                        let _ = outputs.updates.try_send(WindowUpdate::InputDropped);
                    }
                    if sent < bytes.len() && bracketed_paste_left_open(&bytes[..sent]) {
                        state.paste_close_pending = !cut
                            || !close_cut_paste(&mut control, controller_id, splint_id, incarnation)
                                .await?;
                    }
                    continue;
                }
                // Only a pending resize can take control; none is waiting.
                WindowCommand::CancelReclaim => continue,
                WindowCommand::Resynchronize => {
                    // A resynchronization already waiting covers this one: it
                    // starts after this request, so its snapshot is at least as
                    // new. Waiting for room instead would stall this loop
                    // behind a slow snapshot while the Window's commands pile
                    // up, and a full Window queue ends the Window.
                    match outputs.resyncs.try_send(()) {
                        Ok(()) | Err(mpsc::error::TrySendError::Full(())) => {}
                        Err(mpsc::error::TrySendError::Closed(())) => {
                            bail!("pane subscription stopped before resynchronization");
                        }
                    }
                    continue;
                }
                WindowCommand::Resize {
                    columns,
                    rows,
                    pixel_width,
                    pixel_height,
                } => {
                    let request = match active_resize_request(
                        &mut control,
                        &mut active_controller,
                        requested_resize,
                        &outputs.updates,
                        (splint_id, incarnation),
                        (columns, rows, pixel_width, pixel_height),
                    )
                    .await
                    {
                        Ok(request) => request,
                        Err(error) if handoff_refused(&error) => continue,
                        Err(error) => return Err(error),
                    };
                    let Some(request) = request else {
                        continue;
                    };
                    request
                }
                // Plan 0072 M2b: the person resized this Window, so the pane
                // takes control first, then resizes as its controller.
                WindowCommand::ReclaimResize {
                    columns,
                    rows,
                    pixel_width,
                    pixel_height,
                } => {
                    let resize = (columns, rows, pixel_width, pixel_height);
                    match reclaim_pane_control(
                        &mut control,
                        &mut active_controller,
                        &outputs.updates,
                        (splint_id, incarnation),
                        &mut reclaim_refusal_logged,
                    )
                    .await
                    {
                        Ok(true) => {}
                        Ok(false) => {
                            // Kept for the pane's next acquisition.
                            *requested_resize = Some(resize);
                            continue;
                        }
                        Err(error) if handoff_refused(&error) => continue,
                        Err(error) => return Err(error),
                    }
                    let request = match active_resize_request(
                        &mut control,
                        &mut active_controller,
                        requested_resize,
                        &outputs.updates,
                        (splint_id, incarnation),
                        resize,
                    )
                    .await
                    {
                        Ok(request) => request,
                        Err(error) if handoff_refused(&error) => continue,
                        Err(error) => return Err(error),
                    };
                    let Some(request) = request else {
                        continue;
                    };
                    request
                }
                WindowCommand::PrepareResize {
                    columns,
                    rows,
                    pixel_width,
                    pixel_height,
                } => {
                    let Some(request) = resolved_resize_request(
                        active_controller,
                        requested_resize,
                        (splint_id, incarnation),
                        (columns, rows, pixel_width, pixel_height),
                    ) else {
                        continue;
                    };
                    request
                }
                WindowCommand::FetchScrollback {
                    splint_id,
                    incarnation,
                    terminal_revision,
                    history_generation,
                    before_row_id,
                } => {
                    if !handle_scrollback_fetch(
                        &mut control,
                        &outputs,
                        splint_id,
                        incarnation,
                        terminal_revision,
                        history_generation,
                        before_row_id,
                    )
                    .await?
                    {
                        break;
                    }
                    continue;
                }
                WindowCommand::RevokeAccess(grant_id) => Request::RevokeAccess { grant_id },
                WindowCommand::CancelPendingAccess => {
                    // Best effort: a daemon that refuses it still revoked
                    // every grant this Window named, and the pane keeps
                    // serving.
                    if let Err(error) = control.request(Request::CancelAllLairAccessRequests).await {
                        eprintln!("splinterm could not cancel pending access requests: {error:#}");
                    }
                    continue;
                }
                WindowCommand::RequestControlTransfer => {
                    // A released/unowned pane has nobody to consent to a
                    // transfer. Reuse ordinary acquisition, including deferred
                    // geometry, before asking an existing owner for consent.
                    match ensure_pane_control(
                        &mut control,
                        &mut active_controller,
                        requested_resize,
                        &outputs.updates,
                        splint_id,
                        incarnation,
                        true,
                    )
                    .await
                    {
                        Ok(Some(_)) => continue,
                        Ok(None) => {}
                        Err(error) if handoff_refused(&error) => continue,
                        Err(error) => return Err(error),
                    }
                    match control
                        .request(Request::RequestControlTransfer {
                            splint_id,
                            incarnation,
                            modes: vec![ControlMode::Input, ControlMode::Resize],
                        })
                        .await
                    {
                        Ok(Response::ControlTransferPending { .. }) => {}
                        Err(error)
                            if protocol_error(&error).is_some_and(|error| {
                                matches!(
                                    error.code,
                                    ErrorCode::ControlTransferUnavailable
                                        | ErrorCode::Unauthorized
                                        | ErrorCode::HandoffInProgress
                                )
                            }) =>
                        {
                            // Ownership can change between acquisition and the
                            // consent request, or a transfer can already be
                            // pending. Stay observing; a later explicit request
                            // may retry without closing the pane or forcing it.
                            eprintln!("splinterm control request rejected: {error}");
                        }
                        Err(error) => return Err(error),
                        Ok(_) => bail!("splinterd did not queue the control transfer"),
                    }
                    continue;
                }
                WindowCommand::DecideControlTransfer {
                    transfer_id,
                    decision,
                } => Request::DecideControlTransfer {
                    transfer_id,
                    decision,
                },
                WindowCommand::ForceControlTransfer => {
                    let Some(request) =
                        forced_control_request(forced_control_transfer, splint_id, incarnation)
                    else {
                        continue;
                    };
                    // Its Window shows a confirmation only while it waits.
                    let in_flight = outputs.forces.begin(splint_id, incarnation);
                    let forced = control.request(request).await;
                    drop(in_flight);
                    active_controller = match forced {
                        Ok(Response::ControlGranted { controller_id, .. }) => Some(controller_id),
                        Err(error) if handoff_refused(&error) => continue,
                        // Plan 0072 M3: the pane stays a viewer and says why.
                        Err(error) => {
                            let notice = forced_control_refusal(&error).ok_or(error)?;
                            let _ = outputs
                                .updates
                                .send(WindowUpdate::ForceRefused(notice))
                                .await;
                            continue;
                        }
                        Ok(_) => bail!("splinterd did not grant forced control"),
                    };
                    let _ = outputs.updates.send(WindowUpdate::Control(true)).await;
                    apply_requested_pane_resize(
                        &mut control,
                        active_controller,
                        *requested_resize,
                        splint_id,
                        incarnation,
                    )
                    .await?;
                    continue;
                }
                WindowCommand::Search {
                    terminal_revision,
                    history_generation,
                    query,
                    case_sensitive,
                    cursor,
                } => {
                    execute_pane_search(
                        &mut control,
                        &outputs,
                        splint_id,
                        incarnation,
                        terminal_revision,
                        history_generation,
                        query,
                        case_sensitive,
                        SearchMode::Literal,
                        cursor,
                    )
                    .await?;
                    continue;
                }
                WindowCommand::SearchWithMode {
                    terminal_revision,
                    history_generation,
                    query,
                    case_sensitive,
                    mode,
                    cursor,
                } => {
                    execute_pane_search(
                        &mut control,
                        &outputs,
                        splint_id,
                        incarnation,
                        terminal_revision,
                        history_generation,
                        query,
                        case_sensitive,
                        mode,
                        cursor,
                    )
                    .await?;
                    continue;
                }
                WindowCommand::JumpPrompt {
                    direction,
                    from_row_id,
                } => {
                    match control
                        .request(Request::JumpPrompt {
                            splint_id,
                            incarnation: Some(incarnation),
                            from_row_id,
                            direction,
                        })
                        .await
                    {
                        Ok(Response::PromptJump { row_id, .. }) => {
                            let _ = outputs
                                .updates
                                .send(WindowUpdate::PromptJumped { row_id })
                                .await;
                        }
                        Err(error) if protocol_error(&error).is_some() => {
                            let _ = outputs
                                .updates
                                .send(WindowUpdate::PromptJumped { row_id: None })
                                .await;
                        }
                        Err(error) => return Err(error),
                        Ok(_) => bail!("splinterd returned an unexpected JumpPrompt response"),
                    }
                    continue;
                }
                WindowCommand::LastCommandOutput { prompt_row_id } => {
                    match control
                        .request(Request::LastCommandOutput {
                            splint_id,
                            incarnation: Some(incarnation),
                            prompt_row_id,
                        })
                        .await
                    {
                        Ok(Response::CommandOutput { provenance, span }) => {
                            if let Some(span) = span
                                && provenance.splint_id == splint_id
                                && provenance.incarnation == incarnation
                                && let Ok(text) = fetch_command_output_text(&mut control, &provenance, span).await
                            {
                                let _ = outputs.updates.send(WindowUpdate::LastCommandOutput {
                                    span: Some(span), text,
                                }).await;
                            }
                        }
                        Err(error) if protocol_error(&error).is_some() => {
                            let _ = outputs
                                .updates
                                .send(WindowUpdate::LastCommandOutput {
                                    span: None,
                                    text: String::new(),
                                })
                                .await;
                        }
                        Err(error) => return Err(error),
                        Ok(_) => {
                            bail!("splinterd returned an unexpected LastCommandOutput response")
                        }
                    }
                    continue;
                }
                WindowCommand::ReleaseControl => {
                    let Some(controller_id) = active_controller.take() else {
                        continue;
                    };
                    let _ = outputs.updates.send(WindowUpdate::Control(false)).await;
                    Request::ReleaseControl { controller_id }
                }
            };
            let expects_terminal_action =
                matches!(&request, Request::Input { .. } | Request::Resize { .. });
            let expects_transfer_decision =
                matches!(&request, Request::DecideControlTransfer { .. });
            let bears_lease = matches!(
                &request,
                Request::Resize { .. } | Request::ReleaseControl { .. }
            );
            let response = match control.request(request).await {
                Ok(response) => response,
                // Fenced before this pane heard the pause: dropped.
                Err(error) if handoff_refused(&error) => continue,
                // Plan 0072 M2b: another Window took the lease. The pane
                // views, and keeps its size for its next acquisition.
                Err(error) => match lost_lease(&error).filter(|_| bears_lease) {
                    Some(reclaimed) => {
                        forget_lost_lease(&mut active_controller, &outputs.updates, reclaimed)
                            .await;
                        continue;
                    }
                    None => return Err(error),
                },
            };
            let acknowledged = if expects_terminal_action {
                terminal_action_matches(&response, splint_id, incarnation)
            } else if expects_transfer_decision {
                matches!(response, Response::ControlTransferDecided { .. })
            } else {
                matches!(response, Response::Acknowledged)
            };
            if !acknowledged {
                bail!("splinterd did not acknowledge a window control command");
            }
        }
        Ok(())
    }
    .await;
    // A resize still waiting out its delay is the size the pane asked for.
    if let Some(pending) = pending_resize {
        *requested_resize = Some(pending.size);
    }
    // Commands already taken out of the queue are also lost on failure.
    if result.is_err() {
        state.input_interrupted |= matches!(
            coalescing_barrier,
            Some(WindowCommand::Input(_) | WindowCommand::SynchronizedInput(_))
        ) || matches!(
            deferred_command,
            Some(WindowCommand::Input(_) | WindowCommand::SynchronizedInput(_))
        );
    } else if let Some(controller_id) = active_controller {
        let _ = control.release_control(controller_id).await;
    }
    // A pane closed or cancelled withdraws its handoff report when `outputs`
    // drops. A failed connection while a handoff is preparing or fenced
    // instead starts the Window's reconnection: that is how a committed
    // handoff's exec looks from here, even before `Fenced` was read.
    if result.is_err() && !cancellation.is_cancelled() {
        outputs.handoff.connection_lost();
    }
    result
}

#[allow(
    clippy::too_many_arguments,
    reason = "search request parameters mirror the protocol SearchScrollback wire frame"
)]
async fn execute_pane_search(
    control: &mut Connection,
    outputs: &ControllerOutputs,
    splint_id: SplintId,
    incarnation: u64,
    terminal_revision: u64,
    history_generation: u64,
    query: String,
    case_sensitive: bool,
    mode: SearchMode,
    cursor: Option<String>,
) -> Result<()> {
    match control
        .request(Request::SearchScrollback {
            splint_id,
            incarnation,
            terminal_revision,
            history_generation,
            query,
            case_sensitive,
            mode,
            cursor,
            max_results: splinterm_protocol::MAX_SEARCH_RESULTS,
        })
        .await?
    {
        Response::SearchResults { page, .. } => {
            let _ = outputs
                .updates
                .send(WindowUpdate::SearchResults(page))
                .await;
        }
        Response::SearchResyncRequired { .. } => {
            let _ = outputs
                .updates
                .send(WindowUpdate::SearchResyncRequired)
                .await;
            let _ = outputs.resyncs.try_send(());
        }
        _ => bail!("splinterd did not return search results"),
    }
    Ok(())
}

/// Walk backwards from the newest visible row, then through older pages.
/// An ID is stable within a generation, but newer visible rows can have
/// smaller IDs than rows just moved into history.
#[derive(Default)]
struct CommandOutputCapture {
    seen: std::collections::HashSet<u64>,
    newest_first: Vec<String>,
    bytes: usize,
}

impl CommandOutputCapture {
    fn prepend(
        &mut self,
        rows: &[splinterm_protocol::TerminalRow],
        span: CommandOutputSpan,
    ) -> Result<bool> {
        for row in rows.iter().rev() {
            let Some(id) = row.row_id else {
                continue;
            };
            anyhow::ensure!(
                self.seen.len() < MAX_CAPTURE_LINES && self.seen.insert(id),
                "command output is beyond retained history or repeats a row"
            );
            if self.newest_first.is_empty() && id != span.end_row_id {
                continue;
            }
            let mut text = row_plain_text(row);
            if !self.newest_first.is_empty() {
                if row.linebreak || row.cells.iter().all(|cell| cell.content.is_empty()) {
                    text.push('\n');
                } else {
                    text = super::scrollback_editor::wrapped_row_text(row);
                }
            }
            self.bytes = self.bytes.saturating_add(text.len());
            anyhow::ensure!(
                self.bytes <= MAX_CAPTURE_BYTES,
                "command output exceeds the copy limit"
            );
            self.newest_first.push(text);
            if self.newest_first.len() == span.row_count {
                anyhow::ensure!(id == span.start_row_id, "command output start is stale");
                return Ok(true);
            }
            anyhow::ensure!(id != span.start_row_id, "command output length is stale");
        }
        Ok(false)
    }

    fn finish(self) -> String {
        let text: String = self.newest_first.into_iter().rev().collect();
        sanitize_scrollback_text(&text)
    }
}

async fn fetch_command_output_text(
    control: &mut Connection,
    provenance: &splinterm_protocol::TerminalProvenance,
    span: CommandOutputSpan,
) -> Result<String> {
    span.validate()
        .map_err(|error| anyhow::anyhow!(error.message))?;
    anyhow::ensure!(
        span.row_count <= MAX_CAPTURE_LINES,
        "command output exceeds the copy limit"
    );
    let splint_id = provenance.splint_id;
    let incarnation = provenance.incarnation;
    let Attachment {
        subscription_id,
        snapshot,
    } = attach(control, splint_id, incarnation).await?;
    anyhow::ensure!(
        matches!(
            control.request(Request::Detach { subscription_id }).await?,
            Response::Acknowledged
        ),
        "command output snapshot did not detach"
    );
    anyhow::ensure!(
        snapshot.history_generation == provenance.history_generation
            && snapshot.revision == provenance.terminal_revision
            && snapshot.active_screen == splinterm_protocol::ActiveScreen::Normal,
        "command output changed before the copy"
    );
    let mut capture = CommandOutputCapture::default();
    if capture.prepend(&snapshot.visible_rows, span)?
        || capture.prepend(&snapshot.scrollback_rows, span)?
    {
        return Ok(capture.finish());
    }
    let mut earliest = snapshot.scrollback_rows.first().and_then(|row| row.row_id);
    while let Some(before_row_id) = earliest {
        let max_rows = splinterm_protocol::MAX_SCROLLBACK_PAGE_ROWS
            .min(MAX_CAPTURE_LINES.saturating_sub(capture.seen.len()));
        if max_rows == 0 {
            break;
        }
        let Response::ScrollbackPage { page, .. } = control
            .request(Request::ScrollbackPage {
                splint_id,
                incarnation,
                terminal_revision: snapshot.revision,
                history_generation: snapshot.history_generation,
                before_row_id,
                max_rows,
            })
            .await?
        else {
            bail!("command output history changed during the copy");
        };
        validate_scrollback_page_response(
            &page,
            splint_id,
            incarnation,
            snapshot.revision,
            snapshot.history_generation,
            before_row_id,
        )?;
        if capture.prepend(&page.rows, span)? {
            return Ok(capture.finish());
        }
        if !page.has_older {
            break;
        }
        earliest = page.rows.first().and_then(|row| row.row_id);
    }
    bail!("command output is no longer retained")
}

fn forced_control_request(
    capability: ForcedControlTransfer,
    splint_id: SplintId,
    incarnation: u64,
) -> Option<Request> {
    (capability == ForcedControlTransfer::Enabled).then_some(Request::ForceControlTransfer {
        splint_id,
        incarnation,
    })
}

/// The Window's notice for a forced takeover the daemon refused, or whose
/// confirmation was denied, expired, or could not be shown (Plan 0072 M3);
/// `None` for an error that still ends the pane, as `ControllerUnavailable`
/// does: the daemon and this pane disagree about its lease.
fn forced_control_refusal(error: &anyhow::Error) -> Option<&'static str> {
    let error = protocol_error(error)?;
    Some(match error.code {
        ErrorCode::ConsentDenied => "Force control: not confirmed",
        // The open prompt is an agent's: it must not pass for this one.
        ErrorCode::ConsentUnavailable if error.message == FORCED_TAKEOVER_AGENT_PROMPT_OPEN => {
            FORCE_BLOCKED_BY_AGENT_PROMPT
        }
        ErrorCode::ConsentUnavailable if error.message == FORCED_TAKEOVER_ALREADY_CONFIRMING => {
            "Force control: answer the confirmation this Window already shows"
        }
        ErrorCode::ConsentUnavailable => "Force control: this Window cannot show the confirmation",
        ErrorCode::Unauthorized => "Force control: not allowed from here",
        ErrorCode::ControlTransferUnavailable => "Force control: nobody else holds this pane",
        _ => return None,
    })
}

/// The notice for a force refused while an agent's access prompt is open
/// in the Window, which a person might take for the confirmation.
const FORCE_BLOCKED_BY_AGENT_PROMPT: &str =
    "Force control: deny the agent's prompt open in this Window first; it isn't the confirmation";

/// Bounds the explicit detach a closing tab waits for.
const PANE_DETACH_DEADLINE: Duration = Duration::from_secs(2);

pub(in crate::app) struct PaneTask {
    pub(in crate::app) cancellation: tokio_util::sync::CancellationToken,
    pub(in crate::app) task: tokio::task::JoinHandle<Result<()>>,
    /// Set before cancelling to detach explicitly, so the daemon has released
    /// the attachment by the time the task ends.
    pub(in crate::app) detach_on_cancel: Arc<AtomicBool>,
}

impl PaneTask {
    fn new(
        cancellation: tokio_util::sync::CancellationToken,
        task: tokio::task::JoinHandle<Result<()>>,
        detach_on_cancel: Arc<AtomicBool>,
    ) -> Self {
        Self {
            cancellation,
            task,
            detach_on_cancel,
        }
    }
}

pub(in crate::app) struct PreparedPane {
    pub(in crate::app) options: WindowPaneOptions,
    pub(in crate::app) task: PaneTask,
}

pub(in crate::app) fn pane_claims_initial_control(
    splint_id: SplintId,
    default_focus: SplintId,
) -> bool {
    splint_id == default_focus
}

pub(in crate::app) fn layout_splint_ids(root: &LayoutNode, ids: &mut Vec<SplintId>) {
    match root {
        LayoutNode::Leaf(splint) => ids.push(splint.id),
        LayoutNode::Branch { first, second, .. } => {
            layout_splint_ids(first, ids);
            layout_splint_ids(second, ids);
        }
    }
}

pub(in crate::app) fn optional_pane_controller(result: Result<u64>) -> Result<Option<u64>> {
    match result {
        Ok(controller_id) => Ok(Some(controller_id)),
        Err(error)
            if protocol_error(&error).is_some_and(|error| {
                matches!(
                    error.code,
                    ErrorCode::ControllerUnavailable | ErrorCode::Unauthorized
                )
            }) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Presents a relaunched Window's resume ticket once for this pane's Splint
/// on its control connection (Plan 0061 M3.16), when the Window holds one.
///
/// Returns the restored controller, or `None` when the Window holds no
/// ticket for the Splint or the daemon restored nothing: the pane then takes
/// control the ordinary way. Any daemon refusal is a fallback with a short
/// notice, never a failure; only a broken connection fails the pane, as it
/// would at `AcquireControl`.
pub(in crate::app) async fn restore_handoff_control(
    restore: &splinterm::handoff_control::HandoffControlRestore,
    control: &mut Connection,
    splint_id: SplintId,
    incarnation: u64,
) -> Result<Option<u64>> {
    let Some(ticket) = restore.take(splint_id) else {
        return Ok(None);
    };
    match control
        .claim_handoff_control(ticket, splint_id, incarnation)
        .await
    {
        Ok(restored) => Ok(restored),
        Err(error) => match protocol_error(&error) {
            Some(refusal) => {
                eprintln!(
                    "splinterm: this pane's control was not restored after the upgrade ({:?}); it takes control the ordinary way",
                    refusal.code
                );
                Ok(None)
            }
            None => Err(error),
        },
    }
}

/// A new pane's controller: in a Window relaunched across a daemon upgrade,
/// the pane's pre-upgrade controller restored with the Window's ticket
/// first; otherwise, when the pane claims control at start, an ordinary
/// `AcquireControl`.
async fn initial_pane_controller(
    factory: &ConnectionFactory,
    control: &mut Connection,
    splint_id: SplintId,
    incarnation: u64,
    claim_control: bool,
) -> Result<Option<u64>> {
    let restored =
        restore_handoff_control(factory.handoff_control(), control, splint_id, incarnation).await?;
    if restored.is_some() || !claim_control {
        return Ok(restored);
    }
    optional_pane_controller(
        control
            .acquire_control(
                splint_id,
                incarnation,
                vec![ControlMode::Input, ControlMode::Resize],
            )
            .await,
    )
}

pub(in crate::app) fn pane_access_scopes() -> Vec<AccessScope> {
    vec![AccessScope::Observe, AccessScope::Scrollback]
}

pub(in crate::app) const fn terminal_grid_limits(
    server_limits: ServerLimits,
) -> TerminalGridLimits {
    TerminalGridLimits {
        maximum_columns: server_limits.maximum_columns,
        maximum_rows: server_limits.maximum_rows,
    }
}

/// Prepares a live pane whose observation subscription is pooled over one shared
/// endpoint [`super::observation_pool::EndpointObservationPool`] connection while
/// its controller lease stays strictly isolated on its own per-Splint connection.
///
/// Falls back cleanly to a dedicated observation connection if the shared pool
/// reaches its negotiated subscription limit or rejects the attach.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "pooled pane setup takes the endpoint pool, config, image cache, and control policy with cleanup on failure"
)]
pub(in crate::app) async fn prepare_live_pane_pooled(
    factory: &ConnectionFactory,
    pool: &super::observation_pool::EndpointObservationPool,
    config: &AppConfig,
    splint_id: SplintId,
    expected_incarnation: Option<u64>,
    image_cache: SharedImageContentCache,
    claim_control: bool,
) -> Result<PreparedPane> {
    // Preserve the normal update budget alongside the pool's reserved final notice.
    let (updates, receiver) = mpsc::channel(WINDOW_UPDATE_QUEUE + 1);
    let Ok(attached) = pool
        .attach_pane(splint_id, expected_incarnation, updates.clone())
        .await
    else {
        return Box::pin(prepare_live_pane_at_incarnation(
            factory,
            config,
            splint_id,
            expected_incarnation,
            image_cache,
            claim_control,
            pool.notifications.clone(),
        ))
        .await;
    };
    let incarnation = attached.snapshot.incarnation;
    let handle_id = attached.handle_id;
    let mut control = match factory.connect().await {
        Ok(control) => control,
        Err(error) => {
            pool.detach_pane(handle_id).await;
            return Err(error);
        }
    };
    let live_incarnation = match control.live_incarnation(splint_id).await {
        Ok(live) => live,
        Err(error) => {
            pool.detach_pane(handle_id).await;
            return Err(error);
        }
    };
    if live_incarnation != incarnation {
        pool.detach_pane(handle_id).await;
        bail!("control connection observed a different process incarnation");
    }
    let controller_id =
        match initial_pane_controller(factory, &mut control, splint_id, incarnation, claim_control)
            .await
        {
            Ok(controller_id) => controller_id,
            Err(error) => {
                pool.detach_pane(handle_id).await;
                return Err(error);
            }
        };
    let (command_sender, commands) = mpsc::channel(WINDOW_COMMAND_QUEUE);
    let (resync_sender, mut resyncs) = mpsc::channel(1);
    let cancellation = tokio_util::sync::CancellationToken::new();
    let pane_control = PaneControl {
        updates: updates.clone(),
        resyncs: resync_sender,
        handoff: factory.handoff_status().clone(),
        forces: factory.forces_in_flight().clone(),
        osc52: factory.osc52().clone(),
        splint_id,
        incarnation,
        daemon: DaemonIdentity::of(&control),
        forced_control_transfer: factory.capabilities().forced_control_transfer,
        resize_delay_ms: config.resize_delay_ms,
        cancellation: cancellation.clone(),
    };
    let mut controller =
        spawn_pane_controller(factory, control, commands, controller_id, pane_control);
    let detach_on_cancel = Arc::new(AtomicBool::new(false));
    let task_cancel = cancellation.clone();
    let pool_clone = pool.clone();
    let task = tokio::spawn(async move {
        let mut controller_done = false;
        loop {
            tokio::select! {
                () = task_cancel.cancelled() => {
                    pool_clone.detach_pane(handle_id).await;
                    if !controller_done {
                        let _ = (&mut controller).await;
                    }
                    return Ok(());
                }
                result = &mut controller, if !controller_done => {
                    controller_done = true;
                    report_pane_controller_result(splint_id, !task_cancel.is_cancelled(), result);
                    let _ = updates.try_send(WindowUpdate::Control(false));
                }
                Some(()) = resyncs.recv() => {
                    pool_clone.request_resync(handle_id, splint_id, incarnation).await;
                }
            }
        }
    });
    Ok(PreparedPane {
        options: WindowPaneOptions {
            snapshot: attached.snapshot,
            terminal_grid_limits: attached.terminal_grid_limits,
            updates: receiver,
            commands: command_sender,
            authority: attached.authority,
            controlled: controller_id.is_some(),
            image_sources: attached.image_sources,
        },
        task: PaneTask::new(cancellation, task, detach_on_cancel),
    })
}

pub(in crate::app) async fn prepare_live_pane_at_incarnation(
    factory: &ConnectionFactory,
    config: &AppConfig,
    splint_id: SplintId,
    expected_incarnation: Option<u64>,
    image_cache: SharedImageContentCache,
    claim_control: bool,
    notifications: Option<DesktopNotificationHub>,
) -> Result<PreparedPane> {
    let mut connection = factory.connect().await?;
    let terminal_grid_limits = terminal_grid_limits(connection.limits());
    let incarnation = connection.live_incarnation(splint_id).await?;
    anyhow::ensure!(
        expected_incarnation.is_none_or(|expected| expected == incarnation),
        "selected Splint incarnation changed before attachment"
    );
    let scopes = pane_access_scopes();
    if !matches!(
        connection
            .request(Request::RequestAccess {
                splint_id,
                incarnation,
                scopes,
            })
            .await?,
        Response::AccessGranted { .. }
    ) {
        bail!("splinterd did not grant requested terminal access");
    }
    let authority = load_authority_status(&mut connection, splint_id, incarnation).await?;
    let attachment = attach(&mut connection, splint_id, incarnation).await?;
    let snapshot = attachment.snapshot.clone();
    resolve_image_contents_for_endpoint(
        factory.capabilities().image_transport,
        Some(factory),
        &mut connection,
        &snapshot,
        &image_cache,
    )
    .await?;
    let image_sources = lease_snapshot_images(&image_cache, &snapshot)?;
    let mut control = factory.connect().await?;
    if control.live_incarnation(splint_id).await? != incarnation {
        bail!("control connection observed a different process incarnation");
    }
    // After the pane's own resnapshot above.
    let controller_id =
        initial_pane_controller(factory, &mut control, splint_id, incarnation, claim_control)
            .await?;
    let (updates, receiver) = mpsc::channel(WINDOW_UPDATE_QUEUE);
    let (command_sender, commands) = mpsc::channel(WINDOW_COMMAND_QUEUE);
    let (resync_sender, resyncs) = mpsc::channel(1);
    let controller_updates = updates.clone();
    let resize_delay_ms = config.resize_delay_ms;
    let cancellation = tokio_util::sync::CancellationToken::new();
    let pane_control = PaneControl {
        updates: controller_updates,
        resyncs: resync_sender,
        handoff: factory.handoff_status().clone(),
        forces: factory.forces_in_flight().clone(),
        osc52: factory.osc52().clone(),
        splint_id,
        incarnation,
        daemon: DaemonIdentity::of(&control),
        forced_control_transfer: factory.capabilities().forced_control_transfer,
        resize_delay_ms,
        cancellation: cancellation.clone(),
    };
    let controller = spawn_pane_controller(factory, control, commands, controller_id, pane_control);
    let detach_on_cancel = Arc::new(AtomicBool::new(false));
    let task = spawn_pane_subscription(
        factory,
        PaneStream {
            connection,
            attachment,
        },
        PaneSubscription {
            controller,
            controller_completed: false,
            resyncs,
            updates,
            splint_id,
            incarnation,
            image_transport: factory.capabilities().image_transport,
            factory: Some(factory.clone()),
            notifications,
            image_cache: image_cache.clone(),
            cancellation: cancellation.clone(),
            detach_on_cancel: Arc::clone(&detach_on_cancel),
            lagged: false,
            control_lost_owed: false,
            retry: StreamRetry::default(),
        },
    );
    Ok(PreparedPane {
        options: WindowPaneOptions {
            snapshot,
            terminal_grid_limits,
            updates: receiver,
            commands: command_sender,
            authority,
            controlled: controller_id.is_some(),
            image_sources,
        },
        task: PaneTask::new(cancellation, task, detach_on_cancel),
    })
}

/// Starts a pane's controller supervisor, which connects again through
/// `factory` when a controller fails.
fn spawn_pane_controller(
    factory: &ConnectionFactory,
    control: Connection,
    commands: mpsc::Receiver<WindowCommand>,
    controller_id: Option<u64>,
    pane: PaneControl,
) -> tokio::task::JoinHandle<Result<()>> {
    let factory = factory.clone();
    tokio::spawn(run_pane_controller(
        control,
        commands,
        controller_id,
        pane,
        move || {
            let factory = factory.clone();
            async move { factory.connect().await }
        },
    ))
}

/// Starts a pane's display subscription, which reattaches through
/// `factory` to the daemon `stream` is connected to when the stream fails
/// (Plan 0073).
fn spawn_pane_subscription(
    factory: &ConnectionFactory,
    stream: PaneStream,
    pane: PaneSubscription,
) -> tokio::task::JoinHandle<Result<()>> {
    let daemon = DaemonIdentity::of(&stream.connection);
    let (splint_id, incarnation) = (pane.splint_id, pane.incarnation);
    let image_transport = pane.image_transport;
    let image_cache = pane.image_cache.clone();
    let reconnect_factory = factory.clone();
    tokio::spawn(run_pane_subscription(
        stream,
        pane,
        factory.handoff_status().clone(),
        move || {
            let factory = reconnect_factory.clone();
            let image_cache = image_cache.clone();
            async move {
                let connected = factory.connect().await;
                reattach_pane_stream_with_factory(
                    connected,
                    Some(&factory),
                    daemon,
                    splint_id,
                    incarnation,
                    image_transport,
                    &image_cache,
                )
                .await
            }
        },
    ))
}

pub(in crate::app) fn lease_snapshot_images(
    cache: &SharedImageContentCache,
    snapshot: &TerminalSnapshot,
) -> Result<ImageContentLeaseSet> {
    snapshot.images.as_ref().map_or_else(
        || Ok(ImageContentLeaseSet::default()),
        |images| cache.lease(&images.contents),
    )
}

pub(in crate::app) fn lease_update_images(
    cache: &SharedImageContentCache,
    update: &TerminalUpdate,
) -> Result<Option<ImageContentLeaseSet>> {
    update
        .images
        .as_ref()
        .map(|images| cache.lease(&images.contents))
        .transpose()
}

fn ensure_image_transport(transport: ImageTransport, metadata_present: bool) -> Result<()> {
    if transport == ImageTransport::Unavailable && metadata_present {
        bail!("remote endpoint supplied forbidden terminal image metadata");
    }
    Ok(())
}

pub(in crate::app) async fn resolve_image_contents_for_endpoint(
    transport: ImageTransport,
    factory: Option<&ConnectionFactory>,
    connection: &mut Connection,
    snapshot: &TerminalSnapshot,
    cache: &SharedImageContentCache,
) -> Result<()> {
    ensure_image_transport(transport, snapshot.images.is_some())?;
    let Some(images) = &snapshot.images else {
        return Ok(());
    };
    let cancellation = tokio_util::sync::CancellationToken::new();
    for metadata in &images.contents {
        if !cache.contains(metadata)? {
            let source = fetch_image_source(
                transport,
                factory,
                connection,
                snapshot.splint_id,
                snapshot.incarnation,
                metadata,
                &cancellation,
            )
            .await?;
            cache.insert_source(metadata, source)?;
        }
    }
    Ok(())
}

pub(in crate::app) async fn resolve_update_images_for_endpoint(
    transport: ImageTransport,
    factory: Option<&ConnectionFactory>,
    connection: &mut Connection,
    update: &TerminalUpdate,
    splint_id: SplintId,
    incarnation: u64,
    cache: &SharedImageContentCache,
) -> Result<()> {
    ensure_image_transport(transport, update.images.is_some())?;
    let Some(images) = &update.images else {
        return Ok(());
    };
    let cancellation = tokio_util::sync::CancellationToken::new();
    for metadata in &images.contents {
        if !cache.contains(metadata)? {
            let source = fetch_image_source(
                transport,
                factory,
                connection,
                splint_id,
                incarnation,
                metadata,
                &cancellation,
            )
            .await?;
            cache.insert_source(metadata, source)?;
        }
    }
    Ok(())
}

async fn fetch_image_source(
    transport: ImageTransport,
    factory: Option<&ConnectionFactory>,
    connection: &mut Connection,
    splint_id: SplintId,
    incarnation: u64,
    metadata: &splinterm_protocol::ImageContentMetadata,
    cancellation: &tokio_util::sync::CancellationToken,
) -> Result<splinterm::automation::ImageContentSource> {
    match transport {
        ImageTransport::RemoteBinaryChunks => {
            let factory = factory.ok_or_else(|| {
                anyhow::anyhow!("remote binary-chunk image transport requires an endpoint factory")
            })?;
            connection
                .image_content_source_over_stream(
                    splint_id,
                    incarnation,
                    metadata,
                    cancellation,
                    |_transfer| async move { factory.open_remote_image_channel().await },
                )
                .await
        }
        ImageTransport::LocalTrusted => {
            connection
                .image_content_source(splint_id, incarnation, metadata, cancellation)
                .await
        }
        ImageTransport::Unavailable => {
            bail!("terminal image transport is unavailable for this endpoint")
        }
    }
}

/// Says why one of a pane's controllers failed, when it fails. stderr gets
/// the error; a desktop launch discards stderr, so while the pane is `live`
/// (not closing) the diagnostic log also keeps the failure's category and
/// the daemon's refusal code, without the error's text.
fn report_pane_controller_failure(splint_id: SplintId, live: bool, error: &anyhow::Error) {
    eprintln!("splinterm pane {splint_id}: controller stopped: {error:#}");
    let (error_code, daemon_error) = pane_controller_failure_codes(error);
    emit_pane_controller_failure(splint_id, live, error_code, daemon_error);
}

/// Says why a pane's controller supervisor ended, when its task failed. The
/// supervisor reports each of its controllers' failures itself, as it
/// happens, so an error it returns is not reported again.
fn report_pane_controller_result(
    splint_id: SplintId,
    live: bool,
    result: Result<Result<()>, tokio::task::JoinError>,
) {
    let Err(error) = result else {
        return;
    };
    eprintln!("splinterm pane {splint_id}: controller task failed: {error}");
    emit_pane_controller_failure(splint_id, live, DiagnosticErrorCode::InternalError, None);
}

fn emit_pane_controller_failure(
    splint_id: SplintId,
    live: bool,
    error_code: DiagnosticErrorCode,
    daemon_error: Option<ErrorCode>,
) {
    if live && let Some(diagnostics) = splinterm::diagnostics::global() {
        diagnostics.emit_for_pane(
            DiagnosticLevel::Warn,
            DiagnosticEventCode::PaneControllerFailure,
            Some(error_code),
            splint_id,
            daemon_error,
        );
    }
}

/// What the diagnostic log keeps of a controller's failure: the daemon's
/// refusal code for a refused request, a lost connection as I/O, and
/// anything else as the client's own error.
fn pane_controller_failure_codes(
    error: &anyhow::Error,
) -> (DiagnosticErrorCode, Option<ErrorCode>) {
    if let Some(refusal) = protocol_error(error) {
        return (DiagnosticErrorCode::Protocol, Some(refusal.code));
    }
    if is_daemon_closed_connection(error)
        || error
            .chain()
            .any(<dyn std::error::Error>::is::<std::io::Error>)
    {
        return (DiagnosticErrorCode::Io, None);
    }
    (DiagnosticErrorCode::InternalError, None)
}

/// Plan 0073: the first pause before a pane's lost display stream
/// reconnects. Each failed attempt doubles it, up to
/// [`PANE_STREAM_RETRY_MAX`].
const PANE_STREAM_RETRY_INITIAL: Duration = Duration::from_millis(250);
/// Plan 0073: the longest pause between a pane's display reconnections.
const PANE_STREAM_RETRY_MAX: Duration = Duration::from_secs(5);
/// Bounds one display or control attempt, including the subscription.
const PANE_STREAM_ATTEMPT_DEADLINE: Duration = Duration::from_secs(15);
/// Plan 0073: how long a pane's display may stay lost before the pane says so.
const PANE_STREAM_NOTICE_DELAY: Duration = Duration::from_secs(2);
/// Plan 0073: how long a reattached display stream must stay up before its
/// next loss starts a new outage. One lost sooner continues the outage
/// before it, so a stream that fails again at once backs off.
const PANE_STREAM_STABLE: Duration = Duration::from_secs(30);
/// Plan 0073: how long the subscription waits for room in its pane's update
/// queue. A Window that leaves it full longer (a stalled Window, or a pane
/// held back while the Dojo picker is open) would stop this task reading its
/// connection until splinterd drops the connection for a stalled write. The
/// subscription keeps reading instead, drops what it reads, and gives the
/// Window an authoritative snapshot once the queue has room.
const PANE_UPDATE_SEND_GRACE: Duration = Duration::from_secs(1);

/// A pane's display subscription: its connection and its attachment.
pub(in crate::app) struct PaneStream {
    pub(in crate::app) connection: Connection,
    pub(in crate::app) attachment: Attachment,
}

/// What one attempt to reattach a pane's display found.
pub(in crate::app) enum StreamReconnect {
    Attached(Box<PaneStream>),
    /// The pane's process ended or another took its place meanwhile: the
    /// Window takes the exit path the lost stream would have started.
    Exited,
    /// Retrying cannot help, for the reason given: the Splint is gone,
    /// splinterd restarted, or it refuses this client. The Window's topology
    /// and lifecycle paths handle the pane from here.
    Stop(&'static str),
    /// splinterd was upgraded: the handoff's coordinator replaces the pane,
    /// so it stops trying without a word.
    Handoff,
}

/// Plan 0073: a pane's reconnection backoff, which outlives each outage.
/// Its display stream and its controller each keep one.
#[derive(Debug)]
pub(in crate::app) struct StreamRetry {
    /// The pause before the next reconnection attempt.
    delay: Duration,
    /// When the current outage began, counting reattachments it outlived.
    outage_since: Option<tokio::time::Instant>,
    /// When the stream was last reattached.
    reattached_at: Option<tokio::time::Instant>,
}

impl Default for StreamRetry {
    fn default() -> Self {
        Self {
            delay: PANE_STREAM_RETRY_INITIAL,
            outage_since: None,
            reattached_at: None,
        }
    }
}

impl StreamRetry {
    /// The stream was lost at `now`; returns when the Window is to be told.
    /// A stream lost within [`PANE_STREAM_STABLE`] of its reattachment
    /// continues the outage before it: the pause grows, and the notice
    /// counts from that outage's start.
    fn lost(&mut self, now: tokio::time::Instant) -> tokio::time::Instant {
        let continued = self
            .reattached_at
            .take()
            .is_some_and(|at| now.duration_since(at) < PANE_STREAM_STABLE);
        if continued {
            self.backed_off();
        } else {
            self.delay = PANE_STREAM_RETRY_INITIAL;
            self.outage_since = None;
        }
        let since = *self.outage_since.get_or_insert(now);
        (since + PANE_STREAM_NOTICE_DELAY).max(now)
    }

    fn backed_off(&mut self) {
        self.delay = self.delay.saturating_mul(2).min(PANE_STREAM_RETRY_MAX);
    }
}

/// What became of one update given to the Window.
enum Delivery {
    Sent,
    /// The Window left its queue full past [`PANE_UPDATE_SEND_GRACE`]; the
    /// update was dropped.
    Lagged,
    /// The Window is gone, or the pane is closing.
    Closed,
}

/// The pane-lifetime half of a display subscription, which outlives each
/// of its connections (Plan 0073): the controller, the resynchronization
/// requests the controller forwards, and the Window's update queue.
pub(in crate::app) struct PaneSubscription {
    /// The pane's controller supervisor ([`run_pane_controller`]), which
    /// ends only when the pane closes or its controller cannot come back.
    /// One that ended with an error has already reported the failure and
    /// told the Window the pane lost control.
    pub(in crate::app) controller: tokio::task::JoinHandle<Result<()>>,
    pub(in crate::app) controller_completed: bool,
    pub(in crate::app) resyncs: mpsc::Receiver<()>,
    pub(in crate::app) updates: mpsc::Sender<WindowUpdate>,
    pub(in crate::app) splint_id: SplintId,
    pub(in crate::app) incarnation: u64,
    pub(in crate::app) image_transport: ImageTransport,
    pub(in crate::app) factory: Option<ConnectionFactory>,
    pub(in crate::app) notifications: Option<DesktopNotificationHub>,
    pub(in crate::app) image_cache: SharedImageContentCache,
    pub(in crate::app) cancellation: tokio_util::sync::CancellationToken,
    pub(in crate::app) detach_on_cancel: Arc<AtomicBool>,
    /// An update was dropped while the Window's queue stayed full: the
    /// Window is owed an authoritative snapshot once the queue has room.
    pub(in crate::app) lagged: bool,
    /// The controller ended while the Window's queue was full: the Window
    /// is owed `Control(false)` once the queue has room.
    pub(in crate::app) control_lost_owed: bool,
    pub(in crate::app) retry: StreamRetry,
}

impl PaneSubscription {
    async fn deliver(&mut self, update: WindowUpdate) -> Delivery {
        let delivery = tokio::select! {
            biased;
            () = self.cancellation.cancelled() => Delivery::Closed,
            sent = tokio::time::timeout(PANE_UPDATE_SEND_GRACE, self.updates.send(update)) => {
                match sent {
                    Ok(Ok(())) => Delivery::Sent,
                    Ok(Err(_)) => Delivery::Closed,
                    Err(_) => Delivery::Lagged,
                }
            }
        };
        if matches!(delivery, Delivery::Lagged) {
            self.lagged = true;
        }
        delivery
    }

    /// Gives the Window `update`; returns whether the pane goes on.
    async fn deliver_or_lag(&mut self, update: WindowUpdate) -> bool {
        !matches!(self.deliver(update).await, Delivery::Closed)
    }

    /// Gives the Window its pane's last notice, however long that takes.
    async fn deliver_final(&self, update: WindowUpdate) {
        tokio::select! {
            biased;
            () = self.cancellation.cancelled() => {}
            _ = self.updates.send(update) => {}
        }
    }

    /// Gives the Window `snapshot` as authoritative, which ends any hold or
    /// resynchronization it waits on; returns whether the pane goes on.
    async fn deliver_snapshot(&mut self, snapshot: &TerminalSnapshot) -> Result<bool> {
        let image_sources = lease_snapshot_images(&self.image_cache, snapshot)?;
        self.lagged = false;
        let snapshot = WindowUpdate::Snapshot {
            snapshot: snapshot.clone(),
            image_sources,
            authoritative: true,
        };
        if !self.deliver_or_lag(snapshot).await {
            return Ok(false);
        }
        if self.control_lost_owed && !self.lagged {
            return Ok(self.deliver_control_lost().await);
        }
        Ok(true)
    }

    /// Tells the Window its pane's controller ended, or owes it that once
    /// the queue has room; returns whether the pane goes on.
    async fn deliver_control_lost(&mut self) -> bool {
        match self.deliver(WindowUpdate::Control(false)).await {
            Delivery::Sent => self.control_lost_owed = false,
            Delivery::Lagged => self.control_lost_owed = true,
            Delivery::Closed => return false,
        }
        true
    }

    /// Attaches again on `stream`'s connection and gives the Window that
    /// snapshot; returns whether the pane goes on.
    async fn resnapshot(&mut self, stream: &mut PaneStream) -> Result<bool> {
        stream.attachment = resynchronize(
            &mut stream.connection,
            stream.attachment.subscription_id,
            self.splint_id,
            self.incarnation,
        )
        .await?;
        resolve_image_contents_for_endpoint(
            self.image_transport,
            self.factory.as_ref(),
            &mut stream.connection,
            &stream.attachment.snapshot,
            &self.image_cache,
        )
        .await?;
        self.deliver_snapshot(&stream.attachment.snapshot).await
    }

    async fn detach_if_closing(&self, stream: &mut PaneStream) {
        if self.detach_on_cancel.load(Ordering::Acquire) {
            let _ = stream
                .connection
                .request_with_deadline(
                    Request::Detach {
                        subscription_id: stream.attachment.subscription_id,
                    },
                    PANE_DETACH_DEADLINE,
                )
                .await;
        }
    }

    /// The controller supervisor ended with `result`: says why when its task
    /// failed; returns whether the Window is still to be told the pane lost
    /// control.
    fn controller_ended(&mut self, result: Result<Result<()>, tokio::task::JoinError>) -> bool {
        let live = !self.cancellation.is_cancelled();
        let told = matches!(result, Ok(Err(_)));
        report_pane_controller_result(self.splint_id, live, result);
        self.controller_completed = true;
        !told
    }

    async fn finish(mut self) -> Result<()> {
        if !self.controller_completed {
            let live = !self.cancellation.is_cancelled();
            report_pane_controller_result(self.splint_id, live, (&mut self.controller).await);
        }
        Ok(())
    }

    /// Follows `stream` until the pane closes, its Splint exits, or the
    /// Window goes (`Ok`), or until the stream fails. A `fresh` stream's
    /// attachment is given to the Window first, as authoritative.
    #[allow(
        clippy::too_many_lines,
        reason = "subscription ordering and resynchronization form one loop"
    )]
    async fn follow(&mut self, stream: &mut PaneStream, fresh: bool) -> Result<()> {
        if fresh && !self.deliver_snapshot(&stream.attachment.snapshot).await? {
            return Ok(());
        }
        let mut last_revision = stream.attachment.snapshot.revision;
        let mut last_sequence = 0_u64;
        loop {
            tokio::select! {
                () = self.cancellation.cancelled() => return Ok(()),
                result = &mut self.controller, if !self.controller_completed => {
                    if self.controller_ended(result) && !self.deliver_control_lost().await {
                        return Ok(());
                    }
                }
                Some(()) = self.resyncs.recv() => {
                    if !self.resnapshot(stream).await? {
                        return Ok(());
                    }
                    last_revision = stream.attachment.snapshot.revision;
                    last_sequence = 0;
                }
                // Room again: the Window takes the snapshot it is owed.
                open = async { self.updates.reserve().await.is_ok() }, if self.lagged => {
                    if !open || !self.resnapshot(stream).await? {
                        return Ok(());
                    }
                    last_revision = stream.attachment.snapshot.revision;
                    last_sequence = 0;
                }
                frame = stream.connection.next_server_frame() => {
                    let ServerFrame::Event { subscription_id, sequence, event } = frame? else {
                        bail!("splinterd sent an unexpected frame while subscribed");
                    };
                    let action = classify_subscription_event(
                        stream.attachment.subscription_id, last_sequence, subscription_id, sequence, event,
                    );
                    // Read and dropped while the Window's queue stays full:
                    // the snapshot it is owed covers it.
                    if self.lagged && !matches!(action, EventAction::Exited | EventAction::Shutdown) {
                        continue;
                    }
                    match action {
                        EventAction::Exited => {
                            self.deliver_final(WindowUpdate::Exited { splint_id: self.splint_id }).await;
                            return Ok(());
                        }
                        EventAction::Shutdown => {
                            self.deliver_final(WindowUpdate::Shutdown).await;
                            return Ok(());
                        }
                        EventAction::Ignore => {}
                        EventAction::Skip { sequence } => last_sequence = sequence,
                        EventAction::SemanticPrompt { sequence, event } => {
                            if !self
                                .deliver_or_lag(WindowUpdate::SemanticPrompt { event })
                                .await
                            {
                                return Ok(());
                            }
                            last_sequence = sequence;
                        }
                        EventAction::TerminalNotification {
                            sequence,
                            notification,
                        } => {
                            if let Some(sanitized) = sanitize_terminal_notification(
                                &notification.title,
                                &notification.body,
                            ) {
                                if let Some(hub) = &self.notifications {
                                    let endpoint = self
                                        .factory
                                        .as_ref()
                                        .map_or(splinterm::endpoint::EndpointId::Local, ConnectionFactory::endpoint_id);
                                    hub.notify(&endpoint, self.splint_id, &sanitized);
                                }
                                if !self
                                    .deliver_or_lag(WindowUpdate::TerminalNotification(sanitized))
                                    .await
                                {
                                    return Ok(());
                                }
                            }
                            last_sequence = sequence;
                        }
                        EventAction::Snapshot { sequence, snapshot } => {
                            validate_attached_snapshot(&snapshot, self.splint_id, self.incarnation)?;
                            last_revision = snapshot.revision;
                            resolve_image_contents_for_endpoint(
                                self.image_transport,
                                self.factory.as_ref(),
                                &mut stream.connection,
                                &snapshot,
                                &self.image_cache,
                            )
                            .await?;
                            let image_sources = lease_snapshot_images(&self.image_cache, &snapshot)?;
                            if !self.deliver_or_lag(WindowUpdate::Snapshot {
                                snapshot,
                                image_sources,
                                authoritative: false,
                            }).await {
                                return Ok(());
                            }
                            last_sequence = sequence;
                        }
                        EventAction::Update { sequence, update }
                            if update_advances_from(&update, last_revision) => {
                            let splint_id = self.splint_id;
                            let incarnation = self.incarnation;
                            let subscription_id = stream.attachment.subscription_id;
                            if perf_trace_enabled() {
                                emit_perf_trace(
                                    "splinterm",
                                    "client_receive",
                                    PerfTraceEvent {
                                        splint_id: Some(splint_id),
                                        incarnation: Some(incarnation),
                                        base_revision: Some(update.base_revision),
                                        revision: Some(update.revision),
                                        subscription_id: Some(subscription_id),
                                        transaction_sequence: Some(sequence),
                                        rows: Some(u64::try_from(update.rows.len()).unwrap_or(u64::MAX)),
                                        count: Some(1),
                                        ..PerfTraceEvent::default()
                                    },
                                );
                            }
                            last_revision = update.revision;
                            resolve_update_images_for_endpoint(
                                self.image_transport,
                                self.factory.as_ref(),
                                &mut stream.connection,
                                &update,
                                splint_id,
                                incarnation,
                                &self.image_cache,
                            ).await?;
                            let image_sources = lease_update_images(&self.image_cache, &update)?;
                            let base_revision = update.base_revision;
                            let revision = update.revision;
                            let queue_depth =
                                self.updates.max_capacity().saturating_sub(self.updates.capacity());
                            let enqueue_started = perf_trace_enabled().then(Instant::now);
                            if !self
                                .deliver_or_lag(WindowUpdate::Update {
                                    update,
                                    image_sources,
                                    trace: perf_trace_enabled().then_some(PerfTraceCorrelation {
                                        base_revision,
                                        revision,
                                        subscription_id,
                                        transaction_sequence: sequence,
                                    }),
                                })
                                .await
                            {
                                return Ok(());
                            }
                            if let Some(started) = enqueue_started {
                                emit_perf_trace(
                                    "splinterm",
                                    "client_enqueue",
                                    PerfTraceEvent {
                                        splint_id: Some(splint_id),
                                        incarnation: Some(incarnation),
                                        base_revision: Some(base_revision),
                                        revision: Some(revision),
                                        subscription_id: Some(subscription_id),
                                        transaction_sequence: Some(sequence),
                                        duration_ns: Some(
                                            u64::try_from(started.elapsed().as_nanos())
                                                .unwrap_or(u64::MAX),
                                        ),
                                        queue_depth: Some(
                                            u64::try_from(queue_depth).unwrap_or(u64::MAX),
                                        ),
                                        ..PerfTraceEvent::default()
                                    },
                                );
                            }
                            last_sequence = sequence;
                        }
                        EventAction::Update { .. } | EventAction::Resynchronize => {
                            if !self.resnapshot(stream).await? {
                                return Ok(());
                            }
                            last_revision = stream.attachment.snapshot.revision;
                            last_sequence = 0;
                        }
                    }
                }
            }
        }
    }

    /// Waits out a lost display stream, reconnecting through `reconnect`
    /// with backoff until it is back (`Some`) or the pane closes (`None`).
    /// Meanwhile the controller's resynchronization requests are taken and
    /// coalesced (the reattachment answers them), the Window is told once
    /// the display stays lost for [`PANE_STREAM_NOTICE_DELAY`], and no
    /// attempt is made while a daemon handoff pauses the Window: its
    /// coordinator replaces the pane. A process that ended meanwhile is
    /// delivered as an exit, so the Window takes its usual exit path. A
    /// reconnection that cannot succeed stops the attempts; the pane then
    /// waits to be closed. The backoff outlives the outage (see
    /// [`StreamRetry`]).
    #[allow(
        clippy::too_many_lines,
        reason = "an outage's notice, attempts and pane lifetime form one loop"
    )]
    async fn recover<R, F>(
        &mut self,
        error: &anyhow::Error,
        hub: &HandoffStatusHub,
        reconnect: &mut R,
    ) -> Option<PaneStream>
    where
        R: FnMut() -> F,
        F: Future<Output = Result<StreamReconnect>>,
    {
        let splint_id = self.splint_id;
        let lost_at = tokio::time::Instant::now();
        let mut notice_at = Some(self.retry.lost(lost_at));
        let mut next_attempt = Some(lost_at + self.retry.delay);
        // Reported with the first attempt's outcome, not now: a loss during
        // a handoff is expected (its coordinator replaces the pane), and the
        // connection can end just before the Window learns of the handoff.
        let mut loss = Some(error);
        let mut attempts = 0_u32;
        let mut reconnecting = true;
        loop {
            tokio::select! {
                biased;
                () = self.cancellation.cancelled() => return None,
                () = self.updates.closed() => return None,
                result = &mut self.controller, if !self.controller_completed => {
                    if self.controller_ended(result) {
                        self.control_lost_owed = true;
                    }
                }
                // Room again: the Window learns its controller ended.
                open = async { self.updates.reserve().await.is_ok() }, if self.control_lost_owed => {
                    if !open {
                        return None;
                    }
                    if self.updates.try_send(WindowUpdate::Control(false)).is_ok() {
                        self.control_lost_owed = false;
                    }
                }
                // The reattachment's snapshot answers it.
                Some(()) = self.resyncs.recv() => {}
                // The handoff banner speaks for the Window while it is paused.
                () = sleep_until_some(notice_at) => {
                    let later = Some(tokio::time::Instant::now() + PANE_STREAM_RETRY_INITIAL);
                    notice_at = if hub.input_paused() {
                        later
                    } else {
                        match self.updates.try_send(WindowUpdate::StreamLost { reconnecting }) {
                            Err(mpsc::error::TrySendError::Full(_)) => later,
                            _ => None,
                        }
                    };
                }
                () = sleep_until_some(next_attempt) => {
                    if hub.input_paused() {
                        next_attempt = Some(tokio::time::Instant::now() + self.retry.delay);
                        continue;
                    }
                    attempts += 1;
                    let attempt = tokio::select! {
                        biased;
                        () = self.cancellation.cancelled() => return None,
                        attempt = tokio::time::timeout(PANE_STREAM_ATTEMPT_DEADLINE, reconnect()) => {
                            attempt.unwrap_or_else(|_| {
                                Err(anyhow::anyhow!("splinterd did not answer in time"))
                            })
                        }
                    };
                    if !hub.input_paused()
                        && !matches!(attempt, Ok(StreamReconnect::Handoff))
                        && let Some(error) = loss.take()
                    {
                        report_pane_stream_loss(splint_id, error);
                    }
                    match attempt {
                        Ok(StreamReconnect::Attached(stream)) => {
                            eprintln!(
                                "splinterm pane {splint_id}: display stream reconnected after {attempts} attempt(s)"
                            );
                            self.retry.reattached_at = Some(tokio::time::Instant::now());
                            return Some(*stream);
                        }
                        Ok(StreamReconnect::Exited) => {
                            eprintln!(
                                "splinterm pane {splint_id}: its process ended while the display was lost"
                            );
                            self.deliver_final(WindowUpdate::Exited { splint_id }).await;
                            return None;
                        }
                        Ok(StreamReconnect::Stop(reason)) => {
                            eprintln!("splinterm pane {splint_id}: display stream not reconnected: {reason}");
                            next_attempt = None;
                            // The pane stops saying it is reconnecting.
                            reconnecting = false;
                            notice_at = Some(tokio::time::Instant::now());
                        }
                        // The handoff's coordinator replaces the pane.
                        Ok(StreamReconnect::Handoff) => {
                            next_attempt = None;
                            notice_at = None;
                        }
                        Err(error) => {
                            if attempts.is_power_of_two() {
                                eprintln!(
                                    "splinterm pane {splint_id}: display reconnection attempt {attempts} failed: {error:#}"
                                );
                            }
                            self.retry.backed_off();
                            next_attempt = Some(tokio::time::Instant::now() + self.retry.delay);
                        }
                    }
                }
            }
        }
    }
}

/// Plan 0073: says that a pane's display stream was lost and is reconnecting.
fn report_pane_stream_loss(splint_id: SplintId, error: &anyhow::Error) {
    eprintln!("splinterm pane {splint_id}: display stream lost: {error:#}; reconnecting");
    if let Some(diagnostics) = splinterm::diagnostics::global() {
        diagnostics.emit(
            DiagnosticLevel::Warn,
            DiagnosticEventCode::PaneStreamFailure,
            Some(DiagnosticErrorCode::PaneStream),
        );
    }
}

async fn sleep_until_some(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending().await,
    }
}

/// Plan 0073: a pane's display subscription. It follows `stream`, and when
/// the stream fails it reattaches through `reconnect` with backoff for as
/// long as the pane lives, so a dropped connection never leaves the pane
/// frozen: the Window gets the reattachment's snapshot as authoritative and
/// live updates after it. The controller's resynchronization requests stay
/// taken across outages, so the controller never finds them refused.
pub(in crate::app) async fn run_pane_subscription<R, F>(
    mut stream: PaneStream,
    mut pane: PaneSubscription,
    hub: HandoffStatusHub,
    mut reconnect: R,
) -> Result<()>
where
    R: FnMut() -> F,
    F: Future<Output = Result<StreamReconnect>>,
{
    let mut fresh = false;
    loop {
        let followed = pane.follow(&mut stream, fresh).await;
        if pane.cancellation.is_cancelled() {
            pane.detach_if_closing(&mut stream).await;
            return pane.finish().await;
        }
        let Err(error) = followed else {
            return pane.finish().await;
        };
        // Closed first: a remote Window's relay counts this channel.
        drop(stream);
        let Some(next) = pane.recover(&error, &hub, &mut reconnect).await else {
            return pane.finish().await;
        };
        stream = next;
        fresh = true;
    }
}

/// Plan 0073: attaches a pane's Splint again on `connected`, a new
/// connection to the daemon `before` served it from, as
/// [`prepare_live_pane_at_incarnation`] first did: access, attachment and
/// images. A process that ended or was replaced is reported as exited; a
/// Splint that is gone, a restarted daemon, and refused access or trust stop
/// the reconnection, and an upgraded daemon leaves the pane to its handoff;
/// any other failure is retried.
#[cfg(test)]
pub(in crate::app) async fn reattach_pane_stream(
    connected: Result<Connection>,
    before: DaemonIdentity,
    splint_id: SplintId,
    incarnation: u64,
    image_transport: ImageTransport,
    image_cache: &SharedImageContentCache,
) -> Result<StreamReconnect> {
    reattach_pane_stream_with_factory(
        connected,
        None,
        before,
        splint_id,
        incarnation,
        image_transport,
        image_cache,
    )
    .await
}

pub(in crate::app) async fn reattach_pane_stream_with_factory(
    connected: Result<Connection>,
    factory: Option<&ConnectionFactory>,
    before: DaemonIdentity,
    splint_id: SplintId,
    incarnation: u64,
    image_transport: ImageTransport,
    image_cache: &SharedImageContentCache,
) -> Result<StreamReconnect> {
    let mut connection = match connected {
        Err(error) if refused_as_untrusted(&error) => {
            return Ok(StreamReconnect::Stop(
                "splinterd no longer trusts this client build",
            ));
        }
        connected => connected?,
    };
    match before.change_to(DaemonIdentity::of(&connection)) {
        DaemonChange::Same => {}
        DaemonChange::Upgraded { .. } => return Ok(StreamReconnect::Handoff),
        DaemonChange::Restarted => return Ok(StreamReconnect::Stop("splinterd restarted")),
    }
    let Some(inspected) = unless_splint_gone(
        connection
            .request(Request::InspectSplint { splint_id })
            .await,
    )?
    else {
        return Ok(StreamReconnect::Stop("the Splint is gone"));
    };
    let Response::Splint { runtime, .. } = inspected else {
        bail!("splinterd did not return the selected Splint identity");
    };
    if runtime.splint_id != splint_id {
        bail!("splinterd returned a different Splint");
    }
    // Ended since, or ending now: the process this pane showed is gone.
    let ended = StreamReconnect::Exited;
    if runtime.live_incarnation != Some(incarnation) {
        return Ok(ended);
    }
    match connection
        .request(Request::RequestAccess {
            splint_id,
            incarnation,
            scopes: pane_access_scopes(),
        })
        .await
    {
        Ok(Response::AccessGranted { .. }) => {}
        Ok(_) => bail!("splinterd did not grant requested terminal access"),
        Err(error) if refused_as_untrusted(&error) => {
            return Ok(StreamReconnect::Stop("splinterd refused terminal access"));
        }
        Err(error) if splint_gone(&error) => return Ok(ended),
        Err(error) => return Err(error),
    }
    let Some(attachment) =
        unless_splint_gone(attach(&mut connection, splint_id, incarnation).await)?
    else {
        return Ok(ended);
    };
    resolve_image_contents_for_endpoint(
        image_transport,
        factory,
        &mut connection,
        &attachment.snapshot,
        image_cache,
    )
    .await?;
    Ok(StreamReconnect::Attached(Box::new(PaneStream {
        connection,
        attachment,
    })))
}

/// What a pane's controller supervisor starts each controller with: the
/// pane's identity, the daemon its first control connection reached, and
/// its Window's queues and shared state.
pub(in crate::app) struct PaneControl {
    pub(in crate::app) updates: mpsc::Sender<WindowUpdate>,
    /// Shared by every controller, so the display subscription's receiver
    /// stays open across them.
    pub(in crate::app) resyncs: mpsc::Sender<()>,
    pub(in crate::app) handoff: HandoffStatusHub,
    pub(in crate::app) forces: ForcesInFlight,
    pub(in crate::app) osc52: Osc52Hub,
    pub(in crate::app) splint_id: SplintId,
    pub(in crate::app) incarnation: u64,
    pub(in crate::app) daemon: DaemonIdentity,
    pub(in crate::app) forced_control_transfer: ForcedControlTransfer,
    pub(in crate::app) resize_delay_ms: u64,
    pub(in crate::app) cancellation: tokio_util::sync::CancellationToken,
}

impl PaneControl {
    /// One controller's outputs, with its own report into the Window's
    /// handoff status.
    fn outputs(&self) -> ControllerOutputs {
        ControllerOutputs {
            updates: self.updates.clone(),
            resyncs: self.resyncs.clone(),
            handoff: self.handoff.source(),
            forces: self.forces.clone(),
            osc52: self.osc52.clone(),
        }
    }
}

/// What one attempt to give a pane a new control connection found.
enum ControlReconnect {
    Connected(Box<SubscribedControl>),
    /// Retrying cannot help, for the reason given: the Splint is gone or
    /// runs another process, splinterd restarted, or it refuses this client.
    Stop(&'static str),
    /// splinterd was upgraded: the handoff's coordinator replaces the pane.
    Handoff,
}

/// Checks `connected`, a new control connection for a pane whose first one
/// reached `before`: it must reach the same daemon, and the pane's Splint
/// must still run the pane's process. Any other failure is retried.
async fn reconnect_pane_control(
    connected: Result<Connection>,
    before: DaemonIdentity,
    splint_id: SplintId,
    incarnation: u64,
) -> Result<ControlReconnect> {
    let mut control = match connected {
        Err(error) if refused_as_untrusted(&error) => {
            return Ok(ControlReconnect::Stop(
                "splinterd no longer trusts this client build",
            ));
        }
        connected => connected?,
    };
    match before.change_to(DaemonIdentity::of(&control)) {
        DaemonChange::Same => {}
        DaemonChange::Upgraded { .. } => return Ok(ControlReconnect::Handoff),
        DaemonChange::Restarted => return Ok(ControlReconnect::Stop("splinterd restarted")),
    }
    let Some(inspected) =
        unless_splint_gone(control.request(Request::InspectSplint { splint_id }).await)?
    else {
        return Ok(ControlReconnect::Stop("the Splint is gone"));
    };
    let Response::Splint { runtime, .. } = inspected else {
        bail!("splinterd did not return the selected Splint identity");
    };
    if runtime.splint_id != splint_id {
        bail!("splinterd returned a different Splint");
    }
    if runtime.live_incarnation != Some(incarnation) {
        return Ok(ControlReconnect::Stop("the pane's process ended"));
    }
    let subscribed = subscribe_pane_control(control, splint_id, incarnation).await?;
    if subscribed.locally_owned {
        bail!("splinterd reported control on a new connection without a lease");
    }
    Ok(ControlReconnect::Connected(Box::new(subscribed)))
}

/// A pane's command queue while it has no controller. Every command is
/// dropped, never sent later, and the Window is told once when typed input
/// was among them. Taking them at once keeps the queue from filling, which
/// would end the Window. The size of a dropped resize is kept for the
/// pane's next acquisition.
struct ControlOutage<'a> {
    commands: &'a mut mpsc::Receiver<WindowCommand>,
    updates: &'a mpsc::Sender<WindowUpdate>,
    cancellation: &'a tokio_util::sync::CancellationToken,
    requested_resize: &'a mut Option<PaneResize>,
    /// The Window is owed `Control(false)` once its update queue has room.
    control_lost_owed: bool,
    /// Typed input was dropped in this outage.
    input_dropped: bool,
    /// The Window is owed `InputDropped`, after `Control(false)`.
    input_dropped_owed: bool,
}

impl ControlOutage<'_> {
    /// Runs `work` while dropping the pane's commands and telling the
    /// Window what it is owed as its update queue has room; `None` when the
    /// pane closes or its Window goes first.
    async fn meanwhile<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        let updates = self.updates;
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                () = self.cancellation.cancelled() => return None,
                permit = updates.reserve(), if self.owes() => self.send_owed(permit.ok()?),
                command = self.commands.recv() => self.drop_command(command?),
                done = &mut work => return Some(done),
            }
        }
    }

    fn owes(&self) -> bool {
        self.control_lost_owed || self.input_dropped_owed
    }

    /// Sends the notice the Window is owed first.
    fn send_owed(&mut self, permit: mpsc::Permit<'_, WindowUpdate>) {
        if std::mem::take(&mut self.control_lost_owed) {
            permit.send(WindowUpdate::Control(false));
        } else if std::mem::take(&mut self.input_dropped_owed) {
            permit.send(WindowUpdate::InputDropped);
        }
    }

    fn drop_command(&mut self, command: WindowCommand) {
        // Its size is applied when the person next takes control. A dropped
        // plain `Resize` therefore no longer takes control by itself.
        let command = match PendingPaneResize::from_command(command) {
            Ok(resize) => {
                *self.requested_resize = Some(resize.size);
                return;
            }
            Err(command) => command,
        };
        let typed = terminal_input(command).is_some_and(|(_, focus_report)| !focus_report);
        if typed && !self.input_dropped {
            self.input_dropped = true;
            self.input_dropped_owed = true;
        }
    }

    /// Drops every command still queued, as a new controller starts.
    fn drop_queued(&mut self) {
        while let Ok(command) = self.commands.try_recv() {
            self.drop_command(command);
        }
    }

    /// Tells the Window, after what it is owed, that the pane has a new
    /// controller; `false` when the pane closes or its Window goes first.
    /// Retire the old queue before publishing the replacement. Even a
    /// frontend flush racing this notice can only reach the old queue.
    async fn restart(&mut self) -> bool {
        let updates = self.updates;
        let Some(Ok(mut permit)) = self.meanwhile(updates.reserve()).await else {
            return false;
        };
        self.commands.close();
        self.drop_queued();
        while self.owes() {
            self.send_owed(permit);
            permit = tokio::select! {
                () = self.cancellation.cancelled() => return false,
                next = updates.reserve() => match next {
                    Ok(next) => next,
                    Err(_) => return false,
                }
            };
        }
        let (sender, receiver) = mpsc::channel(self.commands.max_capacity());
        *self.commands = receiver;
        permit.send(WindowUpdate::ControlRestarted(sender));
        true
    }
}

/// How a pane's controller outage ended.
enum ControlOutcome {
    Reconnected(Box<SubscribedControl>),
    /// The pane closed, or its Window or command queue went.
    Closed,
    /// The controller cannot come back.
    Stopped,
}

/// Waits out a pane's lost controller, giving it a new control connection
/// through `connect` with backoff (see [`StreamRetry`]). The Window is told
/// that the pane lost control as soon as its update queue has room, every
/// command it sends meanwhile is dropped, and no attempt is made while a
/// daemon handoff pauses the Window: its coordinator replaces the pane.
/// After [`ControlReconnect::Handoff`], from an upgraded daemon, no further
/// attempt is made either: the pane waits for that coordinator to replace it.
///
/// Once a connection is back, the Window hears that the pane has a new
/// controller ([`WindowUpdate::ControlRestarted`]) and the commands queued
/// until then are dropped. Commands that come after are served by the new
/// controller as any viewer's are: typing can resume mid-line after a blip,
/// and a focus report or a plain resize then takes control when the Splint
/// is unowned, exactly as on a first connection.
async fn wait_out_control_outage<C, F>(
    pane: &PaneControl,
    commands: &mut mpsc::Receiver<WindowCommand>,
    state: &mut ControllerState,
    retry: &mut StreamRetry,
    connect: &mut C,
) -> ControlOutcome
where
    C: FnMut() -> F,
    F: Future<Output = Result<Connection>>,
{
    let splint_id = pane.splint_id;
    let interrupted = std::mem::take(&mut state.input_interrupted);
    let mut outage = ControlOutage {
        commands,
        updates: &pane.updates,
        cancellation: &pane.cancellation,
        requested_resize: &mut state.requested_resize,
        control_lost_owed: true,
        input_dropped: interrupted,
        input_dropped_owed: interrupted,
    };
    let lost_at = tokio::time::Instant::now();
    retry.lost(lost_at);
    let mut next_attempt = Some(lost_at + retry.delay);
    let mut attempts = 0_u32;
    loop {
        if outage
            .meanwhile(sleep_until_some(next_attempt))
            .await
            .is_none()
        {
            return ControlOutcome::Closed;
        }
        if pane.handoff.input_paused() {
            next_attempt = Some(tokio::time::Instant::now() + retry.delay);
            continue;
        }
        attempts += 1;
        let connecting = connect();
        let attempt = tokio::time::timeout(PANE_STREAM_ATTEMPT_DEADLINE, async {
            reconnect_pane_control(connecting.await, pane.daemon, splint_id, pane.incarnation).await
        });
        let Some(attempt) = outage.meanwhile(attempt).await else {
            return ControlOutcome::Closed;
        };
        match attempt.unwrap_or_else(|_| Err(anyhow::anyhow!("splinterd did not answer in time"))) {
            Ok(ControlReconnect::Connected(control)) => {
                eprintln!(
                    "splinterm pane {splint_id}: controller reconnected after {attempts} attempt(s)"
                );
                // Nothing from before the new controller is sent; it then
                // tells the Window whether the pane controls its Splint.
                if !outage.restart().await {
                    return ControlOutcome::Closed;
                }
                retry.reattached_at = Some(tokio::time::Instant::now());
                return ControlOutcome::Reconnected(control);
            }
            Ok(ControlReconnect::Stop(reason)) => {
                eprintln!("splinterm pane {splint_id}: controller not reconnected: {reason}");
                if outage.control_lost_owed {
                    let _ = pane.updates.try_send(WindowUpdate::Control(false));
                }
                return ControlOutcome::Stopped;
            }
            Ok(ControlReconnect::Handoff) => next_attempt = None,
            Err(error) => {
                if attempts.is_power_of_two() {
                    eprintln!(
                        "splinterm pane {splint_id}: controller reconnection attempt {attempts} failed: {error:#}"
                    );
                }
                retry.backed_off();
                next_attempt = Some(tokio::time::Instant::now() + retry.delay);
            }
        }
    }
}

/// A pane's controller supervisor. It serves each controller's command
/// queue with [`drive_controller`]. When a
/// controller fails, as when its control connection drops or the daemon
/// refuses a request, the failure is reported and the pane gets a new
/// controller on a new connection from `connect` (see
/// [`wait_out_control_outage`]). The new controller starts as a viewer: it
/// never takes control, presents a handoff ticket, or forces a transfer on
/// its own, and sends the daemon nothing more than any viewer does; the
/// person takes control back as from any viewer. The size the pane last
/// asked for, even in an outage, outlives each controller and is applied
/// the next time the pane takes control.
///
/// It ends with `Ok` when the pane closes or its queue does, and with the
/// failure when the controller cannot come back; the queue's receiver then
/// drops, so the Window stops sending to the pane.
pub(in crate::app) async fn run_pane_controller<C, F>(
    control: Connection,
    mut commands: mpsc::Receiver<WindowCommand>,
    controller_id: Option<u64>,
    pane: PaneControl,
    mut connect: C,
) -> Result<()>
where
    C: FnMut() -> F,
    F: Future<Output = Result<Connection>>,
{
    let mut retry = StreamRetry::default();
    let mut state = ControllerState::default();
    let mut start = ControllerStart::Initial(control, controller_id);
    loop {
        let Err(error) = drive_controller(
            start,
            &mut commands,
            &mut state,
            pane.outputs(),
            pane.splint_id,
            pane.incarnation,
            pane.forced_control_transfer,
            pane.resize_delay_ms,
            pane.cancellation.clone(),
        )
        .await
        else {
            return Ok(());
        };
        let closing = pane.cancellation.is_cancelled();
        report_pane_controller_failure(pane.splint_id, !closing, &error);
        // A closing pane needs no controller. Nor does one whose process
        // ended: the reconnection's check of the Splint stops the attempts,
        // or else the Window's cancellation does when it closes the pane.
        if closing {
            return Err(error);
        }
        match wait_out_control_outage(&pane, &mut commands, &mut state, &mut retry, &mut connect)
            .await
        {
            ControlOutcome::Reconnected(next) => {
                start = ControllerStart::Reconnected(*next);
            }
            ControlOutcome::Closed => return Ok(()),
            ControlOutcome::Stopped => return Err(error),
        }
    }
}

/// Whether the daemon says the Splint is gone or its process changed, as
/// when it was removed during an upgrade (review S8).
pub(in crate::app) fn splint_gone(error: &anyhow::Error) -> bool {
    protocol_error(error).is_some_and(|error| {
        matches!(
            error.code,
            ErrorCode::NotFound | ErrorCode::StaleIncarnation
        )
    })
}

/// `Some` value, `None` when the Splint is gone, or the other error.
pub(in crate::app) fn unless_splint_gone<T>(result: Result<T>) -> Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if splint_gone(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
#[path = "pane_control_tests.rs"]
mod control_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_output_follows_display_order_across_history_pages_and_refuses_stale_spans() {
        let row = |id, content: &str| {
            splinterm_protocol::TerminalRow::new(
                Some(id),
                true,
                vec![splinterm_protocol::TerminalCell {
                    content: content.to_owned(),
                    spacer_remaining: None,
                    attributes: splinterm_protocol::CellAttributes::default(),
                }],
            )
        };
        let span = CommandOutputSpan {
            start_row_id: 31,
            end_row_id: 28,
            row_count: 3,
            exit_code: Some(0),
            finished: true,
            truncated: false,
        };
        span.validate().unwrap();
        let live = [row(27, "y"), row(28, "z"), row(29, "next prompt")];
        let history = [row(30, "previous command"), row(31, "x")];
        let mut capture = CommandOutputCapture::default();
        assert!(!capture.prepend(&live, span).unwrap());
        assert!(capture.prepend(&history, span).unwrap());
        assert_eq!(capture.finish(), "x\ny\nz");

        let paged = CommandOutputSpan {
            start_row_id: 7,
            row_count: 6,
            ..span
        };
        let mut capture = CommandOutputCapture::default();
        for rows in [&live[..], &history, &[row(8, "middle")]] {
            assert!(!capture.prepend(rows, paged).unwrap());
        }
        assert!(capture.prepend(&[row(7, "first")], paged).unwrap());
        assert_eq!(capture.finish(), "first\nmiddle\nprevious command\nx\ny\nz");

        let mut stale = CommandOutputCapture::default();
        assert!(!stale.prepend(&live, span).unwrap());
        assert!(stale.prepend(&[row(99, "unrelated")], span).is_err());
    }

    #[test]
    fn unavailable_image_transport_fails_closed_on_metadata() {
        assert!(ensure_image_transport(ImageTransport::Unavailable, false).is_ok());
        assert!(ensure_image_transport(ImageTransport::Unavailable, true).is_err());
        assert!(ensure_image_transport(ImageTransport::LocalTrusted, true).is_ok());
    }

    /// The diagnostic log keeps why a controller ended as closed codes: the
    /// daemon's refusal code, a lost connection, or the client's own error.
    #[test]
    fn controller_failures_are_recorded_as_closed_codes() {
        let refused = response_protocol_error(splinterm_protocol::ProtocolError::new(
            ErrorCode::StaleIncarnation,
            "process text that must not be recorded",
        ));
        assert_eq!(
            pane_controller_failure_codes(&refused),
            (
                DiagnosticErrorCode::Protocol,
                Some(ErrorCode::StaleIncarnation)
            )
        );
        let lost = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::BrokenPipe))
            .context("write request");
        assert_eq!(
            pane_controller_failure_codes(&lost),
            (DiagnosticErrorCode::Io, None)
        );
        assert_eq!(
            pane_controller_failure_codes(&anyhow::anyhow!(
                "splinterd did not acknowledge a window control command"
            )),
            (DiagnosticErrorCode::InternalError, None)
        );
    }

    #[test]
    fn pane_attachment_access_does_not_preemptively_require_interactive_policy() {
        assert_eq!(
            pane_access_scopes(),
            vec![AccessScope::Observe, AccessScope::Scrollback]
        );
    }

    #[test]
    fn endpoint_terminal_limits_preserve_smaller_negotiated_dimensions() {
        let limits = terminal_grid_limits(ServerLimits {
            maximum_columns: 120,
            maximum_rows: 64,
            ..ServerLimits::default()
        });
        assert_eq!(limits.maximum_columns, 120);
        assert_eq!(limits.maximum_rows, 64);
    }

    #[test]
    fn terminal_input_is_chunked_to_the_negotiated_server_limit() {
        let splint_id = SplintId::new();
        let bytes = vec![7; 17];
        let requests = input_requests(3, splint_id, 9, &bytes, false, 8).unwrap();

        assert_eq!(requests.len(), 3);
        let chunks = requests
            .into_iter()
            .map(|request| match request {
                Request::Input {
                    controller_id,
                    splint_id: request_splint_id,
                    incarnation,
                    bytes,
                    focus_report,
                } => {
                    assert_eq!(controller_id, 3);
                    assert_eq!(request_splint_id, splint_id);
                    assert_eq!(incarnation, 9);
                    assert!(!focus_report);
                    bytes
                }
                _ => panic!("expected an input request"),
            })
            .collect::<Vec<_>>();
        assert_eq!(chunks.iter().map(Vec::len).collect::<Vec<_>>(), [8, 8, 1]);
        assert_eq!(chunks.concat(), bytes);
        assert!(input_requests(3, splint_id, 9, &bytes, false, 0).is_err());
    }

    #[test]
    fn only_generated_focus_reports_are_flagged() {
        assert_eq!(
            terminal_input(WindowCommand::FocusReport(true)),
            Some((b"\x1b[I".to_vec(), true))
        );
        assert_eq!(
            terminal_input(WindowCommand::FocusReport(false)),
            Some((b"\x1b[O".to_vec(), true))
        );
        assert_eq!(
            terminal_input(WindowCommand::Input(b"\x1b[I".to_vec())),
            Some((b"\x1b[I".to_vec(), false))
        );
        assert_eq!(terminal_input(WindowCommand::Resynchronize), None);
    }

    fn coalesce_from(
        first: &[u8],
        limit: usize,
        queued: Vec<WindowCommand>,
    ) -> (Vec<u8>, Option<WindowCommand>, Vec<WindowCommand>) {
        let mut queue = std::collections::VecDeque::from(queued);
        let (bytes, barrier) = coalesce_input(first.to_vec(), limit, || queue.pop_front());
        (bytes, barrier, queue.into())
    }

    #[test]
    fn single_input_passes_through_unchanged() {
        assert_eq!(
            coalesce_from(b"x", 8, Vec::new()),
            (b"x".to_vec(), None, Vec::new())
        );
    }

    #[test]
    fn consecutive_input_is_coalesced_in_order_and_stops_at_a_barrier() {
        let resize = WindowCommand::Resize {
            columns: 80,
            rows: 24,
            pixel_width: 800,
            pixel_height: 480,
        };
        let (bytes, barrier, rest) = coalesce_from(
            b"a",
            64,
            vec![
                WindowCommand::Input(b"bc".to_vec()),
                WindowCommand::Input(Vec::new()),
                WindowCommand::Input(b"d".to_vec()),
                resize.clone(),
                WindowCommand::Input(b"e".to_vec()),
            ],
        );
        assert_eq!(bytes, b"abcd");
        assert_eq!(barrier, Some(resize));
        assert_eq!(rest, vec![WindowCommand::Input(b"e".to_vec())]);

        for barrier_command in [
            WindowCommand::Resynchronize,
            WindowCommand::ReleaseControl,
            WindowCommand::RequestControlTransfer,
        ] {
            let (bytes, barrier, rest) = coalesce_from(
                b"a",
                64,
                vec![barrier_command.clone(), WindowCommand::Input(b"b".to_vec())],
            );
            assert_eq!(bytes, b"a");
            assert_eq!(barrier, Some(barrier_command));
            assert_eq!(rest, vec![WindowCommand::Input(b"b".to_vec())]);
        }
    }

    #[test]
    fn coalescing_fills_exactly_to_the_input_bound_and_never_past_it() {
        // Exactly reaching the bound is allowed and stops further reads.
        let (bytes, barrier, rest) = coalesce_from(
            b"abc",
            8,
            vec![
                WindowCommand::Input(b"defgh".to_vec()),
                WindowCommand::Input(b"i".to_vec()),
            ],
        );
        assert_eq!(bytes, b"abcdefgh");
        assert_eq!(barrier, None);
        assert_eq!(rest, vec![WindowCommand::Input(b"i".to_vec())]);

        // One byte over the bound is handed back intact for its own request.
        let (bytes, barrier, rest) = coalesce_from(
            b"abc",
            8,
            vec![
                WindowCommand::Input(b"defghi".to_vec()),
                WindowCommand::Input(b"j".to_vec()),
            ],
        );
        assert_eq!(bytes, b"abc");
        assert_eq!(barrier, Some(WindowCommand::Input(b"defghi".to_vec())));
        assert_eq!(rest, vec![WindowCommand::Input(b"j".to_vec())]);

        // An oversized first command is not merged; input_requests splits it.
        let (bytes, barrier, rest) =
            coalesce_from(&[7; 9], 8, vec![WindowCommand::Input(b"z".to_vec())]);
        assert_eq!(bytes, vec![7; 9]);
        assert_eq!(barrier, None);
        assert_eq!(rest, vec![WindowCommand::Input(b"z".to_vec())]);
        let requests = input_requests(1, SplintId::new(), 1, &bytes, false, 8).unwrap();
        assert_eq!(requests.len(), 2);
    }

    #[test]
    fn empty_input_coalesces_without_sending_bytes() {
        let (bytes, barrier, rest) = coalesce_from(b"", 8, vec![WindowCommand::Input(Vec::new())]);
        assert!(bytes.is_empty());
        assert_eq!(barrier, None);
        assert!(rest.is_empty());
        assert!(
            input_requests(1, SplintId::new(), 1, &bytes, false, 8)
                .unwrap()
                .is_empty()
        );
        // A zero bound reads nothing; input_requests still rejects the bound.
        let (bytes, barrier, rest) =
            coalesce_from(b"a", 0, vec![WindowCommand::Input(b"b".to_vec())]);
        assert_eq!((bytes, barrier), (b"a".to_vec(), None));
        assert_eq!(rest.len(), 1);
    }

    #[test]
    fn input_resource_saturation_is_recoverable() {
        let error = response_protocol_error(splinterm_protocol::ProtocolError::new(
            ErrorCode::ResourceLimit,
            "input queue limit exceeded",
        ));
        assert!(recoverable_input_error(&error));

        let error = response_protocol_error(splinterm_protocol::ProtocolError::new(
            ErrorCode::Internal,
            "operation failed",
        ));
        assert!(!recoverable_input_error(&error));
    }

    /// Plan 0061 M3.12b: a reconnecting Window gives up at once when the
    /// daemon no longer trusts its client build, rather than retrying.
    #[test]
    fn only_an_unauthorized_handshake_marks_the_client_untrusted() {
        let untrusted = response_protocol_error(splinterm_protocol::ProtocolError::new(
            ErrorCode::Unauthorized,
            "trusted UI role requires the installed graphical client",
        ));
        assert!(refused_as_untrusted(&untrusted));
        let fenced = response_protocol_error(splinterm_protocol::ProtocolError::new(
            ErrorCode::HandoffInProgress,
            "daemon handoff in progress",
        ));
        assert!(!refused_as_untrusted(&fenced));
        let refused =
            anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        assert!(
            !refused_as_untrusted(&refused),
            "an adopting daemon is retried"
        );
    }

    /// Plan 0072 M3: a force refused while an agent's prompt is open in the
    /// Window says that prompt is not the confirmation, told apart by the
    /// protocol's own reason, never by other text.
    #[test]
    fn a_force_blocked_by_an_agents_prompt_says_it_is_not_the_confirmation() {
        use splinterm_protocol::ProtocolError;

        let refusal = |code, message: &str| {
            forced_control_refusal(&response_protocol_error(ProtocolError::new(code, message)))
        };
        let unavailable = ErrorCode::ConsentUnavailable;
        assert_eq!(
            refusal(unavailable, FORCED_TAKEOVER_AGENT_PROMPT_OPEN),
            Some(FORCE_BLOCKED_BY_AGENT_PROMPT)
        );
        assert_eq!(
            refusal(unavailable, FORCED_TAKEOVER_ALREADY_CONFIRMING),
            Some("Force control: answer the confirmation this Window already shows")
        );
        for other in ["no route", "an agent's prompt is open in this Window"] {
            assert_eq!(
                refusal(unavailable, other),
                Some("Force control: this Window cannot show the confirmation")
            );
        }
        // A lease the daemon and the pane disagree about still ends it.
        assert_eq!(refusal(ErrorCode::ControllerUnavailable, "held"), None);
    }

    #[test]
    fn a_disabled_force_capability_builds_no_request() {
        let splint_id = SplintId::new();
        assert_eq!(
            forced_control_request(ForcedControlTransfer::Disabled, splint_id, 7),
            None
        );
        assert_eq!(
            forced_control_request(ForcedControlTransfer::Enabled, splint_id, 7),
            Some(Request::ForceControlTransfer {
                splint_id,
                incarnation: 7,
            })
        );
    }
}
