//! A managed Window's reconnection after a daemon connection lost during a
//! handoff (Plan 0061 M3.12b).
//!
//! The topology manager coordinates it, so the Window's pieces never run
//! reconnect loops of their own. It reconnects with backoff for up to
//! [`RECONNECT_WINDOW`], checks which daemon answered, and resnapshots every
//! tab from the authoritative topology: each live Splint gets a fresh pane
//! (observation attachment, control connection and subscription) that
//! replaces the old one in the frontend, and the old pane tasks are retired.
//! Splints that exited meanwhile take the frontend's exit path. Only then
//! does the frontend end the pause, on `WindowTopologyUpdate::Reconnected`.
//!
//! Nothing is replayed: input typed while paused was dropped, and commands
//! the frontend sent before the pause are handled normally afterwards. A
//! restarted daemon (a new process) is not a continuation, so the Window
//! does not resnapshot from it; it gives up and keeps its last screen.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use splinterm::{
    WindowTopologyCommand, WindowTopologyUpdate,
    automation::{
        Connection, DaemonChange, DaemonIdentity, ReconnectBackoff, SharedImageContentCache,
    },
    config::AppConfig,
    endpoint::ConnectionFactory,
    handoff_status::RECONNECT_WINDOW,
};
use splinterm_core::{DojoId, LayoutNode, SplintId};
use splinterm_protocol::TopologySnapshot;
use tokio::{sync::mpsc, time::Instant};

use super::{
    PaneTask, TopologyManagerState, abandon_queued_commands, cancel_pane_tasks,
    inspect_managed_topology, layout_splint_ids, prepare_pane_for_slot, remove_frontend_tab,
    retire_pane_tasks, send_topology_updates, window_dojo_identity,
};
use crate::app::{
    observation_pool::EndpointObservationPool,
    pane_bridge::{UNTRUSTED_AFTER_UPGRADE, refused_as_untrusted},
};

/// How a managed Window's reconnection ended.
pub(super) enum ManagedReconnect {
    /// Every tab was resnapshotted from the daemon behind `connection`, for
    /// the reconnection `epoch`.
    Resumed {
        connection: Box<Connection>,
        daemon: DaemonIdentity,
        epoch: u64,
        /// The Window's close notice arrived while it reconnected.
        close_window: bool,
    },
    /// Reconnection failed or found a restarted daemon. The Window stays
    /// open, paused, with its last screen.
    Lost,
    /// The frontend went away, or the Window has no tab left.
    WindowGone,
}

/// One reconnection attempt's result, when it reached a daemon.
enum Attempt {
    Resumed {
        connection: Box<Connection>,
        daemon: DaemonIdentity,
        epoch: u64,
        close_window: bool,
    },
    Restarted,
    /// The daemon refused this client build as no longer the installed one.
    Untrusted,
    WindowGone,
}

/// What a reconnection's handshake found.
#[derive(Debug)]
pub(super) enum Reached {
    /// A daemon to resnapshot from: the same one, or its upgrade.
    Proceed(Box<Connection>, DaemonIdentity),
    /// A different daemon: not a continuation.
    Restarted,
    /// The daemon refused this client build as no longer the installed one.
    Untrusted,
}

/// Classifies one reconnection handshake against `before`, the daemon the
/// Window was connected to. Any other failure is retried.
///
/// # Errors
///
/// The handshake's own failure when it is worth retrying.
pub(super) fn classify_connect(
    before: DaemonIdentity,
    connected: Result<Connection>,
) -> Result<Reached> {
    let connection = match connected {
        Ok(connection) => connection,
        Err(error) if refused_as_untrusted(&error) => return Ok(Reached::Untrusted),
        Err(error) => return Err(error),
    };
    let daemon = DaemonIdentity::of(&connection);
    if before.change_to(daemon) == DaemonChange::Restarted {
        return Ok(Reached::Restarted);
    }
    Ok(Reached::Proceed(Box::new(connection), daemon))
}

/// What every reconnection attempt of one managed Window works with.
struct AttemptContext<'a> {
    factory: &'a ConnectionFactory,
    observation_pool: Option<&'a EndpointObservationPool>,
    config: &'a AppConfig,
    image_cache: &'a SharedImageContentCache,
    state: &'a mut TopologyManagerState,
    updates: &'a mpsc::Sender<WindowTopologyUpdate>,
    commands: &'a mut mpsc::Receiver<WindowTopologyCommand>,
    before: DaemonIdentity,
    deadline: Instant,
}

/// Reconnects the Window `state` manages after its daemon connection was
/// lost during a handoff; `before` is the daemon it was connected to.
#[allow(clippy::too_many_arguments)]
pub(super) async fn reconnect_managed_window(
    factory: &ConnectionFactory,
    observation_pool: Option<&EndpointObservationPool>,
    config: &AppConfig,
    image_cache: &SharedImageContentCache,
    state: &mut TopologyManagerState,
    updates: &mpsc::Sender<WindowTopologyUpdate>,
    commands: &mut mpsc::Receiver<WindowTopologyCommand>,
    before: DaemonIdentity,
) -> ManagedReconnect {
    let hub = factory.handoff_status();
    let deadline = Instant::now() + RECONNECT_WINDOW;
    let mut context = AttemptContext {
        factory,
        observation_pool,
        config,
        image_cache,
        state,
        updates,
        commands,
        before,
        deadline,
    };
    let outcome = retry_reconnection(deadline, updates.closed(), &mut context, |context| {
        Box::pin(attempt(context))
    })
    .await;
    match outcome {
        Retry::Reached(Attempt::Resumed {
            connection,
            daemon,
            epoch,
            close_window,
        }) => {
            if let DaemonChange::Upgraded { from, to } = before.change_to(daemon) {
                eprintln!(
                    "splinterm: reconnected to upgraded splinterd (generation {from} → {to})"
                );
            }
            ManagedReconnect::Resumed {
                connection,
                daemon,
                epoch,
                close_window,
            }
        }
        Retry::Reached(Attempt::Restarted) => {
            eprintln!(
                "splinterm: splinterd restarted during the upgrade; this Window keeps its last screen"
            );
            hub.reconnect_failed();
            ManagedReconnect::Lost
        }
        Retry::Reached(Attempt::Untrusted) => {
            eprintln!("{UNTRUSTED_AFTER_UPGRADE}");
            hub.reconnect_failed();
            ManagedReconnect::Lost
        }
        Retry::Reached(Attempt::WindowGone) | Retry::Closed => ManagedReconnect::WindowGone,
        Retry::TimedOut(error) => {
            eprintln!("splinterm: could not reconnect to splinterd: {error:#}");
            hub.reconnect_failed();
            ManagedReconnect::Lost
        }
    }
}

/// How [`retry_reconnection`] ended.
#[derive(Debug)]
pub(super) enum Retry<T> {
    /// An attempt reached the daemon.
    Reached(T),
    /// Every attempt failed until the deadline; the last error.
    TimedOut(anyhow::Error),
    /// The Window closed meanwhile.
    Closed,
}

/// One reconnection attempt's future, borrowing the state it works on.
pub(super) type AttemptFuture<'a, T> =
    std::pin::Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// The reconnection loop apart from what one attempt does: backoff between
/// failed attempts, the deadline, and the Window closing. Each attempt gets
/// `context` lent to it. A Window closed meanwhile ends the loop at once;
/// panes an abandoned attempt prepared end with their dropped queues.
pub(super) async fn retry_reconnection<C, T>(
    deadline: Instant,
    closed: impl Future<Output = ()>,
    context: &mut C,
    mut attempt: impl for<'a> FnMut(&'a mut C) -> AttemptFuture<'a, T>,
) -> Retry<T> {
    tokio::pin!(closed);
    let mut backoff = ReconnectBackoff::default();
    loop {
        let error = tokio::select! {
            biased;
            () = &mut closed => return Retry::Closed,
            outcome = attempt(context) => match outcome {
                Ok(reached) => return Retry::Reached(reached),
                Err(error) => error,
            },
        };
        let resume = Instant::now() + backoff.next_delay();
        if resume >= deadline {
            return Retry::TimedOut(error);
        }
        tokio::select! {
            biased;
            () = &mut closed => return Retry::Closed,
            () = tokio::time::sleep_until(resume) => {}
        }
    }
}

/// Connects, checks the daemon, and resnapshots every tab. Each daemon wait
/// is bounded by the deadline; panes prepared before a failure are
/// cancelled.
async fn attempt(context: &mut AttemptContext<'_>) -> Result<Attempt> {
    let hub = context.factory.handoff_status();
    let epoch = hub.reconnect_pending().unwrap_or_default();
    // For remote endpoints whose outer SSH transport dropped, perform a
    // single-flight non-interactive SSH reconnect before opening a new
    // control channel.
    if let Some(session) = context.factory.remote_session()
        && matches!(
            session.status(),
            splinterm::remote_session::RemoteSessionStatus::Disconnected { .. }
        )
    {
        let _ = tokio::time::timeout_at(context.deadline, session.reconnect())
            .await
            .context("remote SSH session did not reconnect before deadline")??;
    }
    let connected = tokio::time::timeout_at(context.deadline, context.factory.connect())
        .await
        .context("splinterd did not answer before the reconnection deadline")?;
    let (mut connection, daemon) = match classify_connect(context.before, connected)? {
        Reached::Proceed(connection, daemon) => (connection, daemon),
        Reached::Restarted => return Ok(Attempt::Restarted),
        Reached::Untrusted => return Ok(Attempt::Untrusted),
    };
    let snapshot =
        tokio::time::timeout_at(context.deadline, inspect_managed_topology(&mut connection))
            .await
            .context("splinterd did not return topology before the reconnection deadline")??;
    let Some(exited) = resnapshot_managed_tabs(
        context.factory,
        context.observation_pool,
        context.config,
        context.image_cache,
        context.state,
        &snapshot,
        context.updates,
        context.deadline,
    )
    .await?
    else {
        return Ok(Attempt::WindowGone);
    };
    // Commands that arrived meanwhile (only a close notice or a tab switch
    // while disconnected) are settled before the resume, so none sent after
    // it is mistaken for one from before (review N5).
    let (pending, close_window) = abandon_queued_commands(None, context.commands, context.state);
    send_topology_updates(pending, context.updates).await;
    // A connection lost again meanwhile, as when a pane just attached dies
    // too, needs another pass before the resume (review N2).
    anyhow::ensure!(
        hub.reconnect_pending() == Some(epoch),
        "a connection was lost again while the Window resnapshotted"
    );
    if context
        .updates
        .send(WindowTopologyUpdate::Reconnected {
            daemon_generation: daemon.generation,
            reconnect_epoch: epoch,
            exited,
        })
        .await
        .is_err()
    {
        return Ok(Attempt::WindowGone);
    }
    Ok(Attempt::Resumed {
        connection,
        daemon,
        epoch,
        close_window,
    })
}

/// What resnapshotting one tab's layout needs: fresh panes for the live
/// Splints, and the Splints that exited while the connection was lost.
#[derive(Debug, Default, Eq, PartialEq)]
pub(super) struct TabResnapshotPlan {
    /// Live Splints with the incarnation to attach, in layout order.
    pub(super) attach: Vec<(SplintId, u64)>,
    /// Splints the frontend already shows that have no live process now:
    /// their pane is kept and takes the exit path.
    pub(super) exited: Vec<SplintId>,
    /// Splints whose frontend pane is replaced or dropped.
    pub(super) removed: Vec<SplintId>,
}

/// Plans one tab's resnapshot from its previous and authoritative layouts.
///
/// # Errors
///
/// When the authoritative layout holds a Splint the tab never showed that
/// has no live process: no pane can show it.
pub(super) fn plan_tab_resnapshot(
    previous: &LayoutNode,
    next: &LayoutNode,
    live: &HashMap<SplintId, u64>,
) -> Result<TabResnapshotPlan> {
    let mut previous_ids = Vec::new();
    layout_splint_ids(previous, &mut previous_ids);
    let mut next_ids = Vec::new();
    layout_splint_ids(next, &mut next_ids);
    let shown = previous_ids.iter().copied().collect::<HashSet<_>>();
    let mut plan = TabResnapshotPlan::default();
    for splint_id in next_ids {
        match live.get(&splint_id) {
            Some(incarnation) => plan.attach.push((splint_id, *incarnation)),
            None if shown.contains(&splint_id) => plan.exited.push(splint_id),
            None => anyhow::bail!("a Splint added during the upgrade has no live process"),
        }
    }
    plan.removed = previous_ids
        .into_iter()
        .filter(|splint_id| !plan.exited.contains(splint_id))
        .collect();
    Ok(plan)
}

/// Replaces every managed tab's panes with ones attached to the serving
/// daemon and reconciles tab identity and layout with `snapshot`. Returns
/// the Splints that exited meanwhile, by tab, or `None` once the frontend
/// went away or no tab is left.
#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one transactional resnapshot owns identity, layout, panes, and task cleanup per tab"
)]
pub(super) async fn resnapshot_managed_tabs(
    factory: &ConnectionFactory,
    observation_pool: Option<&EndpointObservationPool>,
    config: &AppConfig,
    image_cache: &SharedImageContentCache,
    state: &mut TopologyManagerState,
    snapshot: &TopologySnapshot,
    updates: &mpsc::Sender<WindowTopologyUpdate>,
    deadline: Instant,
) -> Result<Option<Vec<(DojoId, SplintId)>>> {
    let authoritative = snapshot
        .topology
        .lairs()
        .flat_map(|lair| {
            lair.dojos.iter().map(move |dojo| {
                (
                    dojo.id,
                    (
                        window_dojo_identity(snapshot.revision, lair, dojo),
                        dojo.root.clone(),
                        snapshot.topology.floating_splints(dojo.id).to_vec(),
                    ),
                )
            })
        })
        .collect::<HashMap<_, _>>();
    let live = snapshot
        .runtimes
        .iter()
        .filter_map(|runtime| {
            runtime
                .live_incarnation
                .map(|incarnation| (runtime.splint_id, incarnation))
        })
        .collect::<HashMap<_, _>>();
    let mut exited = Vec::new();
    let dojo_ids = state.tabs.iter().map(|tab| tab.dojo_id).collect::<Vec<_>>();
    for dojo_id in dojo_ids {
        let Some((identity, root, floating)) = authoritative.get(&dojo_id).cloned() else {
            // The Dojo closed meanwhile: its tab goes, as in reconciliation.
            if let Some(removed) = state.tabs.close(dojo_id) {
                let acknowledged = remove_frontend_tab(updates, dojo_id).await;
                retire_pane_tasks(removed.value.pane_tasks);
                retire_pane_tasks(removed.value.floating_pane_tasks);
                if !acknowledged {
                    return Ok(None);
                }
            }
            continue;
        };
        let managed = &mut state
            .tabs
            .get_mut(dojo_id)
            .context("managed Dojo disappeared during reconnection")?
            .value;
        if managed.identity != identity {
            if updates
                .send(WindowTopologyUpdate::UpdateIdentity(identity.clone()))
                .await
                .is_err()
            {
                return Ok(None);
            }
            managed.identity = identity;
        }
        let plan = plan_tab_resnapshot(&managed.root, &root, &live)?;
        let mut added = Vec::with_capacity(plan.attach.len());
        let mut new_tasks: HashMap<SplintId, PaneTask> = HashMap::with_capacity(plan.attach.len());
        for (splint_id, incarnation) in plan.attach {
            let prepared = tokio::time::timeout_at(
                deadline,
                prepare_pane_for_slot(
                    factory,
                    observation_pool,
                    config,
                    splint_id,
                    Some(incarnation),
                    image_cache.clone(),
                    false,
                ),
            )
            .await
            .context("a pane did not reattach before the reconnection deadline")
            .and_then(|result| result);
            match prepared {
                Ok(pane) => {
                    added.push(pane.options);
                    new_tasks.insert(splint_id, pane.task);
                }
                Err(error) => {
                    cancel_pane_tasks(new_tasks).await;
                    return Err(error);
                }
            }
        }
        exited.extend(plan.exited.iter().map(|splint_id| (dojo_id, *splint_id)));
        if updates
            .send(WindowTopologyUpdate::Apply {
                topology_revision: snapshot.revision,
                dojo_id,
                layout: root.clone(),
                added,
                removed: plan.removed,
                focused: None,
            })
            .await
            .is_err()
        {
            cancel_pane_tasks(new_tasks).await;
            return Ok(None);
        }
        retire_pane_tasks(std::mem::replace(&mut managed.pane_tasks, new_tasks));
        managed.root = root;
        managed.pending_focus = None;

        // Resnapshot floating Splints attached to this Dojo.
        if !floating.is_empty() || !managed.floating.is_empty() {
            let mut floating_added = Vec::new();
            let mut new_floating_tasks = HashMap::new();
            let removed_floating: Vec<SplintId> = managed
                .floating
                .iter()
                .map(|entry| entry.splint.id)
                .collect();
            for entry in &floating {
                if let Some(&incarnation) = live.get(&entry.splint.id) {
                    let prepared = tokio::time::timeout_at(
                        deadline,
                        prepare_pane_for_slot(
                            factory,
                            observation_pool,
                            config,
                            entry.splint.id,
                            Some(incarnation),
                            image_cache.clone(),
                            false,
                        ),
                    )
                    .await
                    .context("a floating pane did not reattach before the reconnection deadline")
                    .and_then(|result| result);
                    match prepared {
                        Ok(pane) => {
                            floating_added.push(pane.options);
                            new_floating_tasks.insert(entry.splint.id, pane.task);
                        }
                        Err(error) => {
                            cancel_pane_tasks(new_floating_tasks).await;
                            return Err(error);
                        }
                    }
                }
            }
            if updates
                .send(WindowTopologyUpdate::FloatingUpdated {
                    endpoint: factory.endpoint_id(),
                    topology_revision: snapshot.revision,
                    dojo_id,
                    floating: floating.clone(),
                    added: floating_added,
                    removed: removed_floating,
                    focused: None,
                })
                .await
                .is_err()
            {
                cancel_pane_tasks(new_floating_tasks).await;
                return Ok(None);
            }
            retire_pane_tasks(std::mem::replace(
                &mut managed.floating_pane_tasks,
                new_floating_tasks,
            ));
            managed.floating = floating;
        }
    }
    if state.tabs.is_empty() {
        let _ = updates.send(WindowTopologyUpdate::Closed).await;
        return Ok(None);
    }
    Ok(Some(exited))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use splinterm_core::{Axis, Splint, SplitRatio};

    use super::*;

    fn leaf(id: SplintId) -> LayoutNode {
        let mut splint = Splint::shell(PathBuf::from("/tmp"));
        splint.id = id;
        LayoutNode::Leaf(splint)
    }

    fn split(first: LayoutNode, second: LayoutNode) -> LayoutNode {
        LayoutNode::Branch {
            axis: Axis::Horizontal,
            ratio: SplitRatio::new(500).unwrap(),
            first: Box::new(first),
            second: Box::new(second),
        }
    }

    /// A Window whose only pane lost its connection while `phase` was heard.
    fn reconnecting_window(
        phase: splinterm_protocol::HandoffStatusPhase,
    ) -> splinterm::handoff_status::HandoffStatusHub {
        let hub = splinterm::handoff_status::HandoffStatusHub::default();
        let pane = hub.source();
        pane.observe(4, phase);
        pane.connection_lost();
        assert!(hub.reconnect_pending().is_some());
        hub
    }

    #[tokio::test(start_paused = true)]
    async fn retries_back_off_until_the_daemon_answers_then_the_window_resumes() {
        use splinterm::handoff_status::WindowHandoffPhase;
        let hub = reconnecting_window(splinterm_protocol::HandoffStatusPhase::Fenced);
        let started = Instant::now();
        let mut attempts = 0_u32;
        let outcome = retry_reconnection(
            started + RECONNECT_WINDOW,
            std::future::pending(),
            &mut attempts,
            |attempts| {
                Box::pin(async move {
                    *attempts += 1;
                    // The new image is still adopting: the first two attempts fail.
                    anyhow::ensure!(*attempts > 2, "connection refused");
                    Ok(5_u64)
                })
            },
        )
        .await;
        let Retry::Reached(generation) = outcome else {
            panic!("the third attempt reaches the daemon: {outcome:?}");
        };
        assert_eq!(attempts, 3);
        assert_eq!(started.elapsed(), std::time::Duration::from_millis(300));
        // Still paused until the frontend applied the resnapshot.
        assert_eq!(hub.view().phase, WindowHandoffPhase::Reconnecting);
        assert!(hub.reconnected(generation, hub.reconnect_pending().unwrap()));
        assert_eq!(hub.view().phase, WindowHandoffPhase::Idle);
        assert!(!hub.input_paused());
    }

    /// A connection whose daemon handshake reports `generation`, over a
    /// relayed transport (no process identity), as a fake daemon serves it.
    async fn connection_at(generation: u64) -> Result<Connection> {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (client, server) = tokio::io::duplex(65_536);
        tokio::spawn(async move {
            let (mut reader, mut writer) = tokio::io::split(server);
            let mut length = [0_u8; 4];
            reader.read_exact(&mut length).await.unwrap();
            let mut hello = vec![0_u8; u32::from_be_bytes(length) as usize];
            reader.read_exact(&mut hello).await.unwrap();
            let frame = if generation == 0 {
                splinterm_protocol::ServerFrame::Error {
                    request_id: None,
                    error: splinterm_protocol::ProtocolError::new(
                        splinterm_protocol::ErrorCode::Unauthorized,
                        "trusted UI role requires the installed graphical client",
                    ),
                }
            } else {
                splinterm_protocol::ServerFrame::Hello {
                    version: splinterm_protocol::PROTOCOL_VERSION,
                    limits: splinterm_protocol::ServerLimits::default(),
                    development_terminal_access: false,
                    daemon_hostname: None,
                    daemon_generation: generation,
                }
            };
            writer
                .write_all(&splinterm_protocol::encode_frame(&frame).unwrap())
                .await
                .unwrap();
            // Hold the transport open while the client classifies it.
            let mut rest = Vec::new();
            let _ = reader.read_to_end(&mut rest).await;
        });
        let (reader, writer) = tokio::io::split(client);
        Connection::connect_remote_interactive_transport(reader, writer).await
    }

    /// Review S5: the exec race through the real handshake classification.
    /// The loss came after only Preparing; the same daemon generation
    /// answers, so the Window resnapshots from it and simply resumes.
    #[tokio::test]
    async fn the_exec_race_reconnects_and_a_same_generation_daemon_simply_resumes() {
        use splinterm::handoff_status::WindowHandoffPhase;
        let hub = reconnecting_window(splinterm_protocol::HandoffStatusPhase::Preparing);
        let before = DaemonIdentity {
            generation: 4,
            pid: None,
        };
        let Reached::Proceed(_, daemon) = classify_connect(before, connection_at(4).await).unwrap()
        else {
            panic!("the same daemon is a continuation");
        };
        assert_eq!(before.change_to(daemon), DaemonChange::Same);
        assert!(hub.reconnected(daemon.generation, hub.reconnect_pending().unwrap()));
        assert_eq!(hub.view().phase, WindowHandoffPhase::Idle);
        assert!(hub.view().notice.is_none());
    }

    /// Review S5: an upgraded daemon is resnapshotted from; an older
    /// generation (a restart) and a refused client build are not, and a
    /// connection that fails otherwise is retried.
    #[tokio::test]
    async fn the_handshake_tells_an_upgrade_from_a_restart_and_an_untrusted_client() {
        let before = DaemonIdentity {
            generation: 4,
            pid: None,
        };
        let Reached::Proceed(_, daemon) = classify_connect(before, connection_at(5).await).unwrap()
        else {
            panic!("an upgrade is a continuation");
        };
        assert_eq!(
            before.change_to(daemon),
            DaemonChange::Upgraded { from: 4, to: 5 }
        );
        assert!(matches!(
            classify_connect(before, connection_at(1).await).unwrap(),
            Reached::Restarted
        ));
        assert!(matches!(
            classify_connect(before, connection_at(0).await).unwrap(),
            Reached::Untrusted
        ));
        let refused =
            anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused));
        assert!(classify_connect(before, Err(refused)).is_err(), "retried");
    }

    #[test]
    fn a_generation_change_is_told_from_a_restart() {
        let before = DaemonIdentity {
            generation: 4,
            pid: Some(40),
        };
        assert_eq!(
            before.change_to(DaemonIdentity {
                generation: 5,
                pid: Some(40),
            }),
            DaemonChange::Upgraded { from: 4, to: 5 }
        );
        // A restarted daemon is not a continuation: the Window gives up
        // instead of resnapshotting from it.
        assert_eq!(
            before.change_to(DaemonIdentity {
                generation: 1,
                pid: Some(77),
            }),
            DaemonChange::Restarted
        );
    }

    #[tokio::test(start_paused = true)]
    async fn timing_out_leaves_the_window_open_lost_and_paused() {
        use splinterm::handoff_status::WindowHandoffPhase;
        let hub = reconnecting_window(splinterm_protocol::HandoffStatusPhase::Fenced);
        let started = Instant::now();
        let outcome: Retry<()> = retry_reconnection(
            started + RECONNECT_WINDOW,
            std::future::pending(),
            &mut (),
            |()| Box::pin(async { anyhow::bail!("connection refused") }),
        )
        .await;
        let Retry::TimedOut(error) = outcome else {
            panic!("every attempt fails: {outcome:?}");
        };
        assert!(error.to_string().contains("connection refused"));
        assert!(started.elapsed() <= RECONNECT_WINDOW);
        assert!(started.elapsed() >= RECONNECT_WINDOW - std::time::Duration::from_secs(2));
        // What the coordinator does on a timeout.
        hub.reconnect_failed();
        assert_eq!(hub.view().phase, WindowHandoffPhase::Lost);
        assert!(hub.input_paused(), "nothing typed reaches the daemon");
    }

    #[tokio::test(start_paused = true)]
    async fn a_window_closed_meanwhile_ends_the_reconnection_at_once() {
        let started = Instant::now();
        let outcome: Retry<()> = retry_reconnection(
            started + RECONNECT_WINDOW,
            tokio::time::sleep(std::time::Duration::from_secs(1)),
            &mut (),
            |()| Box::pin(async { anyhow::bail!("connection refused") }),
        )
        .await;
        assert!(matches!(outcome, Retry::Closed));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn every_live_splint_is_reattached_and_every_old_pane_replaced() {
        let (left, right) = (SplintId::new(), SplintId::new());
        let layout = split(leaf(left), leaf(right));
        let live = HashMap::from([(left, 3), (right, 5)]);
        let plan = plan_tab_resnapshot(&layout, &layout, &live).unwrap();
        assert_eq!(plan.attach, vec![(left, 3), (right, 5)]);
        assert!(plan.exited.is_empty());
        assert_eq!(plan.removed, vec![left, right]);
    }

    #[test]
    fn a_splint_that_exited_meanwhile_keeps_its_pane_for_the_exit_path() {
        let (left, right) = (SplintId::new(), SplintId::new());
        let layout = split(leaf(left), leaf(right));
        let plan = plan_tab_resnapshot(&layout, &layout, &HashMap::from([(left, 3)])).unwrap();
        assert_eq!(plan.attach, vec![(left, 3)]);
        assert_eq!(plan.exited, vec![right]);
        assert_eq!(plan.removed, vec![left], "the exited pane stays shown");
    }

    #[test]
    fn a_closed_splint_is_dropped_and_a_new_live_one_attached() {
        let (kept, closed, added) = (SplintId::new(), SplintId::new(), SplintId::new());
        let previous = split(leaf(kept), leaf(closed));
        let next = split(leaf(kept), leaf(added));
        let live = HashMap::from([(kept, 1), (added, 1)]);
        let plan = plan_tab_resnapshot(&previous, &next, &live).unwrap();
        assert_eq!(plan.attach, vec![(kept, 1), (added, 1)]);
        assert_eq!(plan.removed, vec![kept, closed]);
    }

    #[test]
    fn an_unseen_splint_without_a_process_cannot_be_shown() {
        let (kept, ghost) = (SplintId::new(), SplintId::new());
        let previous = leaf(kept);
        let next = split(leaf(kept), leaf(ghost));
        assert!(plan_tab_resnapshot(&previous, &next, &HashMap::from([(kept, 1)])).is_err());
    }
}
