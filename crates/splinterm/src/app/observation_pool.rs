//! Pooled multi-pane observation subscriptions per endpoint slot.
//!
//! Shares one protocol [`Connection`] across up to
//! `connection.max_subscriptions()` concurrent pane observation subscriptions
//! using [`splinterm::automation::PooledObservation`], keeping 32-tab
//! multi-pane Windows well below local `CONNECTION_LIMIT` and remote
//! `MAX_LOGICAL_CHANNELS` while keeping every pane's controller lease on its
//! own isolated connection.

use std::{
    collections::HashMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::Poll,
};

use anyhow::{Context, Result, bail};
use splinterm::{
    AuthorityStatus, TerminalGridLimits, WindowUpdate,
    automation::{
        Connection, ImageContentLeaseSet, PooledObservation, PooledObservationEvent,
        SharedImageContentCache,
    },
    endpoint::{ConnectionFactory, EndpointId},
};
use splinterm_core::SplintId;
use splinterm_protocol::{
    Request, Response, SubscriptionEvent, TerminalSnapshot, TerminalUpdate,
    sanitize_terminal_notification,
};
use tokio::sync::{
    mpsc::{self, error::TrySendError},
    oneshot,
};

use tokio_util::sync::PollSender;

use super::{
    notifications::DesktopNotificationHub,
    pane_bridge::{
        lease_snapshot_images, lease_update_images, load_authority_status, pane_access_scopes,
        resolve_image_contents_for_endpoint, resolve_update_images_for_endpoint,
        terminal_grid_limits,
    },
};

const POOL_COMMAND_QUEUE: usize = 64;

/// Initial snapshot and lease returned when attaching a pane to a shared
/// observation pool.
pub(in crate::app) struct PooledPaneAttachment {
    /// Stable pool-local handle ID that remains valid across daemon resyncs.
    pub(in crate::app) handle_id: u64,
    pub(in crate::app) snapshot: TerminalSnapshot,
    pub(in crate::app) image_sources: ImageContentLeaseSet,
    pub(in crate::app) terminal_grid_limits: TerminalGridLimits,
    pub(in crate::app) authority: AuthorityStatus,
}

enum PoolCommand {
    Attach {
        splint_id: SplintId,
        expected_incarnation: Option<u64>,
        updates: mpsc::Sender<WindowUpdate>,
        reply: oneshot::Sender<Result<PooledPaneAttachment>>,
    },
    Detach {
        handle_id: u64,
        reply: oneshot::Sender<()>,
    },
    Resync {
        handle_id: u64,
        splint_id: SplintId,
        incarnation: u64,
    },
}

struct PooledPaneSink {
    splint_id: SplintId,
    incarnation: u64,
    last_revision: u64,
    updates: mpsc::Sender<WindowUpdate>,
    // One final notice must be deliverable even if a hidden pane has a full
    // queue. Awaiting capacity here would suspend every other subscription.
    final_notice: mpsc::OwnedPermit<WindowUpdate>,
}

/// Bidirectional registry mapping stable pool-local handle IDs to the current
/// daemon `subscription_id` (which changes across resync detach/re-attach).
#[derive(Default)]
struct PooledSinkTable {
    next_handle_id: u64,
    handle_to_sub: HashMap<u64, u64>,
    sub_to_handle: HashMap<u64, u64>,
    sinks: HashMap<u64, PooledPaneSink>,
    // Keep a single capacity waiter per pane across cancellations of the
    // router select. No task per pane, no timeout and no unbounded retries.
    resyncs: HashMap<u64, PollSender<WindowUpdate>>,
}

impl PooledSinkTable {
    fn new() -> Self {
        Self {
            next_handle_id: 1,
            ..Self::default()
        }
    }

    fn insert(&mut self, subscription_id: u64, sink: PooledPaneSink) -> u64 {
        let handle_id = self.next_handle_id;
        self.next_handle_id = self.next_handle_id.saturating_add(1).max(1);
        self.handle_to_sub.insert(handle_id, subscription_id);
        self.sub_to_handle.insert(subscription_id, handle_id);
        self.sinks.insert(handle_id, sink);
        handle_id
    }

    fn subscription_for_handle(&self, handle_id: u64) -> Option<u64> {
        self.handle_to_sub.get(&handle_id).copied()
    }

    fn handle_for_subscription(&self, subscription_id: u64) -> Option<u64> {
        self.sub_to_handle.get(&subscription_id).copied()
    }

    fn get_by_handle(&self, handle_id: u64) -> Option<&PooledPaneSink> {
        self.sinks.get(&handle_id)
    }

    fn get_mut_by_handle(&mut self, handle_id: u64) -> Option<&mut PooledPaneSink> {
        self.sinks.get_mut(&handle_id)
    }

    fn queue_resync(&mut self, handle_id: u64) {
        if let Some(sink) = self.sinks.get(&handle_id) {
            self.resyncs
                .entry(handle_id)
                .or_insert_with(|| PollSender::new(sink.updates.clone()));
        }
    }

    async fn ready_resync(&mut self) -> (u64, PollSender<WindowUpdate>) {
        let handle = std::future::poll_fn(|cx| {
            for (&id, sender) in &mut self.resyncs {
                if sender.poll_reserve(cx).is_ready() {
                    return Poll::Ready(id);
                }
            }
            Poll::Pending
        })
        .await;
        (
            handle,
            self.resyncs.remove(&handle).expect("polled queued handle"),
        )
    }

    fn deliver_resync(
        &mut self,
        handle_id: u64,
        subscription_id: u64,
        mut permit: PollSender<WindowUpdate>,
        snapshot: TerminalSnapshot,
        image_sources: ImageContentLeaseSet,
    ) -> bool {
        let revision = snapshot.revision;
        if permit
            .send_item(WindowUpdate::Snapshot {
                snapshot,
                image_sources,
                authoritative: true,
            })
            .is_err()
        {
            return false;
        }
        // Only a queued authoritative snapshot establishes the next delta's base.
        self.rebind_subscription(handle_id, subscription_id, revision);
        true
    }

    fn remove_by_handle(&mut self, handle_id: u64) -> Option<(u64, PooledPaneSink)> {
        let sub_id = self.handle_to_sub.remove(&handle_id)?;
        self.sub_to_handle.remove(&sub_id);
        self.resyncs.remove(&handle_id);
        let sink = self.sinks.remove(&handle_id)?;
        Some((sub_id, sink))
    }

    fn remove_by_subscription(&mut self, subscription_id: u64) -> Option<(u64, PooledPaneSink)> {
        let handle_id = self.sub_to_handle.remove(&subscription_id)?;
        self.handle_to_sub.remove(&handle_id);
        self.resyncs.remove(&handle_id);
        let sink = self.sinks.remove(&handle_id)?;
        Some((handle_id, sink))
    }

    /// Rebinds a stable `handle_id` to a new daemon `subscription_id` after
    /// resync and updates its tracked `last_revision`.
    fn rebind_subscription(
        &mut self,
        handle_id: u64,
        new_subscription_id: u64,
        new_revision: u64,
    ) -> Option<u64> {
        let old_sub_id = self.handle_to_sub.insert(handle_id, new_subscription_id)?;
        self.sub_to_handle.remove(&old_sub_id);
        self.sub_to_handle.insert(new_subscription_id, handle_id);
        if let Some(sink) = self.sinks.get_mut(&handle_id) {
            sink.last_revision = new_revision;
        }
        Some(old_sub_id)
    }

    fn clear_and_notify_lost(&mut self) {
        self.handle_to_sub.clear();
        self.sub_to_handle.clear();
        self.resyncs.clear();
        for (_, sink) in self.sinks.drain() {
            sink.final_notice
                .send(WindowUpdate::StreamLost { reconnecting: true });
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PooledDelivery {
    Delivered,
    IgnoredStale,
    NeedsResync,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PooledEventOutcome {
    None,
    ResyncHandle(u64),
    DetachHandle(u64),
}

fn deliver_pooled_update(
    sink: &mut PooledPaneSink,
    update: TerminalUpdate,
    image_sources: Option<ImageContentLeaseSet>,
) -> PooledDelivery {
    if update.revision <= sink.last_revision {
        return PooledDelivery::IgnoredStale;
    }
    if update.base_revision != sink.last_revision {
        return PooledDelivery::NeedsResync;
    }
    let next_revision = update.revision;
    match sink.updates.try_send(WindowUpdate::Update {
        update,
        image_sources,
        trace: None,
    }) {
        Ok(()) => {
            sink.last_revision = next_revision;
            PooledDelivery::Delivered
        }
        Err(TrySendError::Full(_)) => PooledDelivery::NeedsResync,
        Err(TrySendError::Closed(_)) => PooledDelivery::Closed,
    }
}

fn deliver_pooled_snapshot(
    sink: &mut PooledPaneSink,
    snapshot: TerminalSnapshot,
    image_sources: ImageContentLeaseSet,
) -> PooledDelivery {
    let next_revision = snapshot.revision;
    match sink.updates.try_send(WindowUpdate::Snapshot {
        snapshot,
        image_sources,
        authoritative: false,
    }) {
        Ok(()) => {
            sink.last_revision = next_revision;
            PooledDelivery::Delivered
        }
        Err(TrySendError::Full(_)) => PooledDelivery::NeedsResync,
        Err(TrySendError::Closed(_)) => PooledDelivery::Closed,
    }
}

/// Cloneable handle to one endpoint's pooled observation actor.
#[derive(Clone)]
pub(in crate::app) struct EndpointObservationPool {
    commands: mpsc::Sender<PoolCommand>,
    lost: Arc<AtomicBool>,
    pub(super) notifications: Option<DesktopNotificationHub>,
}

impl EndpointObservationPool {
    /// Spawns a pooled observation router bound to `factory`.
    #[must_use]
    pub(in crate::app) fn spawn(
        factory: ConnectionFactory,
        image_cache: SharedImageContentCache,
        notifications: Option<DesktopNotificationHub>,
    ) -> Self {
        let (commands, receiver) = mpsc::channel(POOL_COMMAND_QUEUE);
        let lost = Arc::new(AtomicBool::new(false));
        tokio::spawn(run_observation_pool(
            factory,
            image_cache,
            notifications.clone(),
            receiver,
            Arc::clone(&lost),
        ));
        Self {
            commands,
            lost,
            notifications,
        }
    }

    /// A healthy topology socket cannot replace subscriptions lost on the separate
    /// observation socket. Only a new pool and a full reattach clear this flag.
    pub(super) fn lost_streams(&self) -> bool {
        self.lost.load(Ordering::Acquire)
    }

    /// Attaches one pane's observation stream onto the shared connection.
    pub(in crate::app) async fn attach_pane(
        &self,
        splint_id: SplintId,
        expected_incarnation: Option<u64>,
        updates: mpsc::Sender<WindowUpdate>,
    ) -> Result<PooledPaneAttachment> {
        let (reply, receiver) = oneshot::channel();
        self.commands
            .send(PoolCommand::Attach {
                splint_id,
                expected_incarnation,
                updates,
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("observation pool stopped before attach"))?;
        receiver
            .await
            .context("observation pool dropped attach reply")?
    }

    /// Detaches one pooled pane subscription without affecting sibling panes.
    pub(in crate::app) async fn detach_pane(&self, handle_id: u64) {
        let (reply, receiver) = oneshot::channel();
        if self
            .commands
            .send(PoolCommand::Detach { handle_id, reply })
            .await
            .is_ok()
        {
            let _ = receiver.await;
        }
    }

    /// Requests a fresh snapshot for one pooled pane subscription.
    pub(in crate::app) async fn request_resync(
        &self,
        handle_id: u64,
        splint_id: SplintId,
        incarnation: u64,
    ) {
        let _ = self
            .commands
            .send(PoolCommand::Resync {
                handle_id,
                splint_id,
                incarnation,
            })
            .await;
    }
}

#[allow(
    clippy::too_many_lines,
    reason = "pooled observation select loop coordinates commands, events, resyncs, and connection loss"
)]
async fn run_observation_pool(
    factory: ConnectionFactory,
    image_cache: SharedImageContentCache,
    notifications: Option<DesktopNotificationHub>,
    mut commands: mpsc::Receiver<PoolCommand>,
    lost: Arc<AtomicBool>,
) {
    let mut connection: Option<Connection> = None;
    let mut pool = PooledObservation::new();
    let mut table = PooledSinkTable::new();
    let endpoint = factory.endpoint_id();
    let image_transport = factory.capabilities().image_transport;
    let mut handoff = factory.handoff_status().source();

    loop {
        if let Some(conn) = connection.as_mut()
            && (!pool.is_empty() || !table.resyncs.is_empty())
        {
            tokio::select! {
                biased;
                maybe_command = commands.recv() => {
                    let Some(command) = maybe_command else { break };
                    if handle_pool_command(
                        command,
                        &factory,
                        &image_cache,
                        &mut connection,
                        &mut pool,
                        &mut table,
                    ).await.is_err() {
                        reset_pool_on_loss(
                            &mut connection,
                            &mut pool,
                            &mut table,
                            factory.handoff_status(), &mut handoff,
                            &lost,
                        );
                    }
                }
                (handle_id, permit) = table.ready_resync() => {
                    if resync_pooled_handle(handle_id, permit, &factory, &image_cache, conn, &mut pool, &mut table).await.is_err() {
                        reset_pool_on_loss(&mut connection, &mut pool, &mut table, factory.handoff_status(), &mut handoff, &lost);
                    }
                }
                frame = conn.next_server_frame(), if !pool.is_empty() => {
                    // Once an event is selected the terminal Detach transaction
                    // must finish before a select branch can cancel the read.
                    let event = match frame {
                        Ok(frame) => pool.route_and_release(conn, frame).await,
                        Err(error) => Err(error),
                    };
                    match event {
                        Ok(routed) => {
                            let outcome = dispatch_pooled_event(
                                routed,
                                conn,
                                &factory,
                                &endpoint,
                                image_transport,
                                &image_cache,
                                notifications.as_ref(),
                                &handoff,
                                &mut table,
                            ).await;
                            match outcome {
                                Ok(PooledEventOutcome::None) => {}
                                Ok(PooledEventOutcome::ResyncHandle(handle_id)) => table.queue_resync(handle_id),
                                Ok(PooledEventOutcome::DetachHandle(handle_id)) => {
                                    if let Some((sub_id, _)) = table.remove_by_handle(handle_id)
                                        && pool.contains_subscription(sub_id)
                                        && pool.detach(conn, sub_id).await.is_err()
                                    {
                                        reset_pool_on_loss(
                                            &mut connection,
                                            &mut pool,
                                            &mut table,
                                            factory.handoff_status(),
                                            &mut handoff,
                                            &lost,
                                        );
                                    }
                                }
                                Err(_) => {
                                    reset_pool_on_loss(
                                        &mut connection,
                                        &mut pool,
                                        &mut table,
                                        factory.handoff_status(), &mut handoff,
                                        &lost,
                                    );
                                }
                            }
                        }
                        Err(_) => {
                            reset_pool_on_loss(
                                &mut connection,
                                &mut pool,
                                &mut table,
                                factory.handoff_status(), &mut handoff,
                                &lost,
                            );
                        }
                    }
                }
            }
        } else {
            let Some(command) = commands.recv().await else {
                break;
            };
            if handle_pool_command(
                command,
                &factory,
                &image_cache,
                &mut connection,
                &mut pool,
                &mut table,
            )
            .await
            .is_err()
            {
                reset_pool_on_loss(
                    &mut connection,
                    &mut pool,
                    &mut table,
                    factory.handoff_status(),
                    &mut handoff,
                    &lost,
                );
            }
        }
    }
}

async fn handle_pool_command(
    command: PoolCommand,
    factory: &ConnectionFactory,
    image_cache: &SharedImageContentCache,
    connection: &mut Option<Connection>,
    pool: &mut PooledObservation,
    table: &mut PooledSinkTable,
) -> Result<()> {
    match command {
        PoolCommand::Attach {
            splint_id,
            expected_incarnation,
            updates,
            reply,
        } => {
            let mut reset_required = false;
            let result = attach_into_pool(
                factory,
                image_cache,
                connection,
                pool,
                table,
                splint_id,
                expected_incarnation,
                updates,
                &mut reset_required,
            )
            .await;
            let connection_lost =
                reset_required || connection.as_ref().is_some_and(|conn| !conn.is_usable());
            if let Err(Ok(attachment)) = reply.send(result)
                && let Some((sub_id, _)) = table.remove_by_handle(attachment.handle_id)
                && let Some(conn) = connection.as_mut()
                && conn.is_usable()
            {
                pool.detach(conn, sub_id).await?;
            }
            if connection_lost {
                bail!("observation pool connection became unusable during attach");
            }
            Ok(())
        }
        PoolCommand::Detach { handle_id, reply } => {
            if let Some((sub_id, _)) = table.remove_by_handle(handle_id)
                && let Some(conn) = connection.as_mut()
                && pool.contains_subscription(sub_id)
            {
                pool.detach(conn, sub_id).await?;
            }
            let _ = reply.send(());
            Ok(())
        }
        PoolCommand::Resync {
            handle_id,
            splint_id,
            incarnation,
        } => {
            if table
                .get_by_handle(handle_id)
                .is_some_and(|sink| sink.splint_id == splint_id && sink.incarnation == incarnation)
            {
                table.queue_resync(handle_id);
            }
            Ok(())
        }
    }
}

async fn resync_pooled_handle(
    handle_id: u64,
    permit: PollSender<WindowUpdate>,
    factory: &ConnectionFactory,
    image_cache: &SharedImageContentCache,
    conn: &mut Connection,
    pool: &mut PooledObservation,
    table: &mut PooledSinkTable,
) -> Result<()> {
    let Some(old_sub_id) = table.subscription_for_handle(handle_id) else {
        return Ok(());
    };
    if pool.contains_subscription(old_sub_id) {
        pool.detach(conn, old_sub_id).await?;
    }
    let Some(sink) = table.get_by_handle(handle_id) else {
        return Ok(());
    };
    if permit.is_closed() || sink.updates.is_closed() {
        table.remove_by_handle(handle_id);
        return Ok(());
    }
    let (splint_id, incarnation) = (sink.splint_id, sink.incarnation);
    let (new_sub_id, _provenance, snapshot) = match pool
        .attach(
            conn,
            splint_id,
            Some(incarnation),
            splinterm_protocol::MAX_SNAPSHOT_SCROLLBACK_ROWS,
        )
        .await
    {
        Ok(attached) => attached,
        Err(error) => {
            use splinterm_protocol::ErrorCode;
            let notice =
                match splinterm::automation::protocol_error(&error).map(|failure| &failure.code) {
                    Some(ErrorCode::Unauthorized) => WindowUpdate::Shutdown,
                    Some(ErrorCode::NotFound | ErrorCode::StaleIncarnation) => {
                        WindowUpdate::Exited { splint_id }
                    }
                    _ => return Err(error),
                };
            if let Some((_, sink)) = table.remove_by_handle(handle_id) {
                sink.final_notice.send(notice);
            }
            return Ok(());
        }
    };
    resolve_image_contents_for_endpoint(
        factory.capabilities().image_transport,
        Some(factory),
        conn,
        &snapshot,
        image_cache,
    )
    .await?;
    let image_sources = lease_snapshot_images(image_cache, &snapshot)?;
    if !table.deliver_resync(handle_id, new_sub_id, permit, snapshot, image_sources)
        || table
            .get_by_handle(handle_id)
            .is_none_or(|sink| sink.updates.is_closed())
    {
        table.remove_by_handle(handle_id);
        pool.detach(conn, new_sub_id).await?;
    }
    Ok(())
}

#[allow(
    clippy::too_many_arguments,
    reason = "pooled attachment validates access, authority, images, and sink registration together"
)]
async fn attach_into_pool(
    factory: &ConnectionFactory,
    image_cache: &SharedImageContentCache,
    connection: &mut Option<Connection>,
    pool: &mut PooledObservation,
    table: &mut PooledSinkTable,
    splint_id: SplintId,
    expected_incarnation: Option<u64>,
    updates: mpsc::Sender<WindowUpdate>,
    reset_required: &mut bool,
) -> Result<PooledPaneAttachment> {
    let final_notice = updates
        .clone()
        .try_reserve_owned()
        .map_err(|_| anyhow::anyhow!("cannot reserve a pooled pane's final update"))?;
    if connection.is_none() {
        *connection = Some(factory.connect().await?);
    }
    let conn = connection
        .as_mut()
        .context("observation pool connection unavailable")?;
    // A terminal ResyncRequired has already released the wire subscription.
    // Its stable handle still owns this slot until it is rebound or detached.
    anyhow::ensure!(
        table.sinks.len() < conn.max_subscriptions(),
        "observation pool is full"
    );
    let limits = terminal_grid_limits(conn.limits());
    let incarnation = conn.live_incarnation(splint_id).await?;
    anyhow::ensure!(
        expected_incarnation.is_none_or(|expected| expected == incarnation),
        "selected Splint incarnation changed before pooled attachment"
    );
    anyhow::ensure!(
        !table
            .sinks
            .values()
            .any(|sink| sink.splint_id == splint_id && sink.incarnation == incarnation),
        "Splint incarnation is already subscribed in this observation pool"
    );
    if !matches!(
        conn.request(Request::RequestAccess {
            splint_id,
            incarnation,
            scopes: pane_access_scopes(),
        })
        .await?,
        Response::AccessGranted { .. }
    ) {
        bail!("splinterd did not grant requested terminal access");
    }
    let authority = load_authority_status(conn, splint_id, incarnation).await?;
    let (subscription_id, _provenance, snapshot) = pool
        .attach(
            conn,
            splint_id,
            Some(incarnation),
            splinterm_protocol::MAX_SNAPSHOT_SCROLLBACK_ROWS,
        )
        .await?;
    if let Err(error) = resolve_image_contents_for_endpoint(
        factory.capabilities().image_transport,
        Some(factory),
        conn,
        &snapshot,
        image_cache,
    )
    .await
    {
        if pool.detach(conn, subscription_id).await.is_err() {
            *reset_required = true;
        }
        return Err(error);
    }
    let image_sources = match lease_snapshot_images(image_cache, &snapshot) {
        Ok(sources) => sources,
        Err(error) => {
            if pool.detach(conn, subscription_id).await.is_err() {
                *reset_required = true;
            }
            return Err(error);
        }
    };
    let revision = snapshot.revision;
    let handle_id = table.insert(
        subscription_id,
        PooledPaneSink {
            splint_id,
            incarnation,
            last_revision: revision,
            updates,
            final_notice,
        },
    );
    Ok(PooledPaneAttachment {
        handle_id,
        snapshot,
        image_sources,
        terminal_grid_limits: limits,
        authority,
    })
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "pooled event routing updates images, notifications, handoff state, and pane sinks"
)]
async fn dispatch_pooled_event(
    routed: PooledObservationEvent,
    connection: &mut Connection,
    factory: &ConnectionFactory,
    endpoint: &EndpointId,
    image_transport: splinterm::endpoint::ImageTransport,
    image_cache: &SharedImageContentCache,
    notifications: Option<&DesktopNotificationHub>,
    handoff: &splinterm::handoff_status::HandoffStatusSource,
    table: &mut PooledSinkTable,
) -> Result<PooledEventOutcome> {
    let sub_id = routed.subscription_id;
    if matches!(
        &routed.event,
        SubscriptionEvent::Update { .. } | SubscriptionEvent::Snapshot { .. }
    ) && table
        .handle_for_subscription(sub_id)
        .is_some_and(|id| table.resyncs.contains_key(&id))
    {
        return Ok(PooledEventOutcome::None);
    }
    match routed.event {
        SubscriptionEvent::HandoffStatus {
            daemon_generation,
            phase,
        } => {
            handoff.observe(daemon_generation, phase);
        }
        SubscriptionEvent::Exited { .. } => {
            if let Some((_, sink)) = table.remove_by_subscription(sub_id) {
                sink.final_notice.send(WindowUpdate::Exited {
                    splint_id: sink.splint_id,
                });
            }
        }
        SubscriptionEvent::AccessRevoked { .. } => {
            if let Some((_, sink)) = table.remove_by_subscription(sub_id) {
                sink.final_notice.send(WindowUpdate::Shutdown);
            }
        }
        SubscriptionEvent::Snapshot { snapshot } => {
            if let Some(handle_id) = table.handle_for_subscription(sub_id) {
                resolve_image_contents_for_endpoint(
                    image_transport,
                    Some(factory),
                    connection,
                    &snapshot,
                    image_cache,
                )
                .await?;
                let image_sources = lease_snapshot_images(image_cache, &snapshot)?;
                if let Some(sink) = table.get_mut_by_handle(handle_id) {
                    return Ok(
                        match deliver_pooled_snapshot(sink, snapshot, image_sources) {
                            PooledDelivery::Delivered | PooledDelivery::IgnoredStale => {
                                PooledEventOutcome::None
                            }
                            PooledDelivery::NeedsResync => {
                                PooledEventOutcome::ResyncHandle(handle_id)
                            }
                            PooledDelivery::Closed => PooledEventOutcome::DetachHandle(handle_id),
                        },
                    );
                }
            }
        }
        SubscriptionEvent::Update { update } => {
            if let Some(handle_id) = table.handle_for_subscription(sub_id) {
                let (splint_id, incarnation, last_revision) = {
                    let Some(sink) = table.get_by_handle(handle_id) else {
                        return Ok(PooledEventOutcome::None);
                    };
                    (sink.splint_id, sink.incarnation, sink.last_revision)
                };
                if update.revision <= last_revision {
                    return Ok(PooledEventOutcome::None);
                }
                if update.base_revision != last_revision {
                    return Ok(PooledEventOutcome::ResyncHandle(handle_id));
                }
                resolve_update_images_for_endpoint(
                    image_transport,
                    Some(factory),
                    connection,
                    &update,
                    splint_id,
                    incarnation,
                    image_cache,
                )
                .await?;
                let image_sources = lease_update_images(image_cache, &update)?;
                if let Some(sink) = table.get_mut_by_handle(handle_id) {
                    return Ok(match deliver_pooled_update(sink, update, image_sources) {
                        PooledDelivery::Delivered | PooledDelivery::IgnoredStale => {
                            PooledEventOutcome::None
                        }
                        PooledDelivery::NeedsResync => PooledEventOutcome::ResyncHandle(handle_id),
                        PooledDelivery::Closed => PooledEventOutcome::DetachHandle(handle_id),
                    });
                }
            }
        }
        SubscriptionEvent::SemanticPrompt { mark, .. } => {
            if let Some(handle_id) = table.handle_for_subscription(sub_id)
                && let Some(sink) = table.get_by_handle(handle_id)
            {
                let _ = sink
                    .updates
                    .try_send(WindowUpdate::SemanticPrompt { event: mark });
            }
        }
        SubscriptionEvent::TerminalNotification { notification, .. } => {
            if let Some(handle_id) = table.handle_for_subscription(sub_id)
                && let Some(sink) = table.get_by_handle(handle_id)
                && let Some(sanitized) =
                    sanitize_terminal_notification(&notification.title, &notification.body)
            {
                if let Some(hub) = notifications {
                    hub.notify(endpoint, sink.splint_id, &sanitized);
                }
                let _ = sink
                    .updates
                    .try_send(WindowUpdate::TerminalNotification(sanitized));
            }
        }
        SubscriptionEvent::ResyncRequired { .. } => {
            if let Some(handle_id) = table.handle_for_subscription(sub_id) {
                return Ok(PooledEventOutcome::ResyncHandle(handle_id));
            }
        }
        _ => {}
    }
    Ok(PooledEventOutcome::None)
}

fn reset_pool_on_loss(
    connection: &mut Option<Connection>,
    pool: &mut PooledObservation,
    table: &mut PooledSinkTable,
    handoff: &splinterm::handoff_status::HandoffStatusHub,
    source: &mut splinterm::handoff_status::HandoffStatusSource,
    lost: &AtomicBool,
) {
    if !table.sinks.is_empty() {
        lost.store(true, Ordering::Release);
    }
    *connection = None;
    *pool = PooledObservation::new();
    // Withdraw the actual report from the lost connection. A synthetic
    // source would leave its stale Fenced status alive at the same generation.
    std::mem::replace(source, handoff.source()).connection_lost();
    table.clear_and_notify_lost();
}

#[cfg(test)]
mod tests {
    use super::*;
    use splinterm_protocol::{
        ActiveScreen, MouseTracking, TerminalInputModes, TerminalSnapshot, TerminalUpdate,
    };

    fn sample_snapshot(splint_id: SplintId, revision: u64) -> TerminalSnapshot {
        TerminalSnapshot {
            splint_id,
            incarnation: 1,
            revision,
            columns: 80,
            rows: 24,
            cursor_column: 0,
            cursor_row: 0,
            cursor_deferred_wrap: false,
            active_screen: ActiveScreen::Normal,
            input_modes: TerminalInputModes {
                application_cursor: false,
                application_keypad: false,
                kitty_keyboard: 0,
                focus_reporting: false,
                bracketed_paste: false,
                cursor_visible: true,
                cursor_blink: false,
                mouse_tracking: MouseTracking::None,
                sgr_mouse: false,
            },
            palette: Vec::new(),
            default_colors: [0, 0, 0],
            title: String::new(),
            visible_rows: Vec::new(),
            history_generation: 1,
            oldest_available_scrollback_row_id: None,
            newest_available_scrollback_row_id: None,
            scrollback_rows: Vec::new(),
            available_scrollback_rows: 0,
            omitted_oldest_scrollback_rows: 0,
            images: None,
            exited_code: None,
            exited_signal: None,
            prompt_state: None,
            cwd: None,
            progress: None,
            hyperlinks: Vec::new(),
        }
    }

    fn sample_update(base_revision: u64, revision: u64) -> TerminalUpdate {
        TerminalUpdate {
            base_revision,
            revision,
            rows: Vec::new(),
            scrolls: Vec::new(),
            cursor: None,
            title: None,
            input_modes: None,
            active_screen: None,
            palette: None,
            default_colors: None,
            columns: None,
            row_count: None,
            scrollback: None,
            images: None,
            prompt_state: None,
            cwd: None,
            progress: None,
            hyperlinks: None,
        }
    }

    #[tokio::test]
    async fn stalled_resync_waits_for_capacity_while_a_sibling_keeps_advancing() {
        let mut table = PooledSinkTable::new();
        let mut add = |sub| {
            let (updates, rx) = mpsc::channel(2);
            let handle = table.insert(
                sub,
                PooledPaneSink {
                    splint_id: SplintId::new(),
                    incarnation: 1,
                    last_revision: 10,
                    final_notice: updates.clone().try_reserve_owned().unwrap(),
                    updates,
                },
            );
            (handle, rx)
        };
        let (slow, mut rx) = add(1);
        let (sibling, mut other) = add(2);
        let sink = table.get_by_handle(slow).unwrap();
        let id = sink.splint_id;
        sink.updates.try_send(WindowUpdate::Control(true)).unwrap();
        table.queue_resync(slow);
        table.queue_resync(slow);
        assert_eq!(table.resyncs.len(), 1);
        // Cancellation by unrelated traffic must preserve the reservation.
        tokio::select! {
            biased;
            _ = table.ready_resync() => panic!("full pane became ready"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(table.get_by_handle(slow).unwrap().last_revision, 10);
        assert_eq!(
            deliver_pooled_update(
                table.get_mut_by_handle(sibling).unwrap(),
                sample_update(10, 11),
                None
            ),
            PooledDelivery::Delivered
        );
        assert!(matches!(other.try_recv(), Ok(WindowUpdate::Update { .. })));
        assert!(matches!(rx.try_recv(), Ok(WindowUpdate::Control(true))));
        let (ready, permit) = table.ready_resync().await;
        assert_eq!(ready, slow);
        assert!(table.deliver_resync(
            ready,
            3,
            permit,
            sample_snapshot(id, 20),
            ImageContentLeaseSet::default()
        ));
        assert_eq!(table.subscription_for_handle(slow), Some(3));
        assert!(
            matches!(rx.try_recv(), Ok(WindowUpdate::Snapshot { snapshot, authoritative: true, .. }) if snapshot.revision == 20)
        );
        assert_eq!(
            deliver_pooled_update(
                table.get_mut_by_handle(slow).unwrap(),
                sample_update(20, 21),
                None
            ),
            PooledDelivery::Delivered
        );
        table.queue_resync(slow);
        table.remove_by_subscription(3).unwrap();
        assert!(table.resyncs.is_empty());
        assert_eq!(table.get_by_handle(sibling).unwrap().last_revision, 11);
    }

    #[test]
    fn stable_handle_survives_multiple_resync_rebinds_and_detaches_latest_subscription() {
        let splint_id = SplintId::new();
        let (tx, _rx) = mpsc::channel(4);
        let mut table = PooledSinkTable::new();
        let handle = table.insert(
            10,
            PooledPaneSink {
                splint_id,
                incarnation: 1,
                last_revision: 5,
                final_notice: tx.clone().try_reserve_owned().unwrap(),
                updates: tx,
            },
        );
        assert_eq!(table.subscription_for_handle(handle), Some(10));
        assert_eq!(table.handle_for_subscription(10), Some(handle));

        // First resync replaces daemon subscription 10 -> 21.
        assert_eq!(table.rebind_subscription(handle, 21, 9), Some(10));
        assert_eq!(table.subscription_for_handle(handle), Some(21));
        assert_eq!(table.handle_for_subscription(10), None);
        assert_eq!(table.handle_for_subscription(21), Some(handle));
        assert_eq!(table.get_by_handle(handle).unwrap().last_revision, 9);

        // Second resync replaces daemon subscription 21 -> 37.
        assert_eq!(table.rebind_subscription(handle, 37, 14), Some(21));
        assert_eq!(table.subscription_for_handle(handle), Some(37));
        assert_eq!(table.handle_for_subscription(21), None);
        assert_eq!(table.handle_for_subscription(37), Some(handle));

        // Detaching by the original stable handle resolves the latest daemon sub ID (37).
        let (detached_sub, _) = table.remove_by_handle(handle).unwrap();
        assert_eq!(detached_sub, 37);
        assert_eq!(table.subscription_for_handle(handle), None);
        assert_eq!(table.handle_for_subscription(37), None);
    }

    #[test]
    fn a_full_queue_still_receives_its_final_notice_without_blocking_siblings() {
        let mut table = PooledSinkTable::new();
        let (updates, mut rx) = mpsc::channel(2);
        let sink = PooledPaneSink {
            splint_id: SplintId::new(),
            incarnation: 1,
            last_revision: 5,
            final_notice: updates.clone().try_reserve_owned().unwrap(),
            updates,
        };
        sink.updates.try_send(WindowUpdate::Control(true)).unwrap();
        assert_eq!(sink.updates.capacity(), 0);
        table.insert(10, sink);
        table.clear_and_notify_lost();
        assert!(matches!(rx.try_recv(), Ok(WindowUpdate::Control(true))));
        assert!(matches!(
            rx.try_recv(),
            Ok(WindowUpdate::StreamLost { reconnecting: true })
        ));
    }

    #[test]
    fn revision_gap_and_full_queue_trigger_resync_without_advancing_last_revision() {
        let splint_id = SplintId::new();
        let (tx, mut rx) = mpsc::channel(2);
        let mut sink = PooledPaneSink {
            final_notice: tx.clone().try_reserve_owned().unwrap(),
            splint_id,
            incarnation: 1,
            last_revision: 10,
            updates: tx,
        };

        // Revision gap (base_revision 12 != last_revision 10) must request resync, not freeze.
        assert_eq!(
            deliver_pooled_update(&mut sink, sample_update(12, 13), None),
            PooledDelivery::NeedsResync
        );
        assert_eq!(sink.last_revision, 10);

        // Contiguous update fills the 1-slot channel and advances last_revision.
        assert_eq!(
            deliver_pooled_update(&mut sink, sample_update(10, 11), None),
            PooledDelivery::Delivered
        );
        assert_eq!(sink.last_revision, 11);

        // Next contiguous update hits a full queue: must request resync and NOT advance last_revision.
        assert_eq!(
            deliver_pooled_update(&mut sink, sample_update(11, 12), None),
            PooledDelivery::NeedsResync
        );
        assert_eq!(sink.last_revision, 11);

        // Snapshot on a full queue also triggers resync without advancing last_revision.
        assert_eq!(
            deliver_pooled_snapshot(
                &mut sink,
                sample_snapshot(splint_id, 20),
                ImageContentLeaseSet::default()
            ),
            PooledDelivery::NeedsResync
        );
        assert_eq!(sink.last_revision, 11);

        // Draining and dropping receiver yields Closed so the pool detaches cleanly.
        assert!(rx.try_recv().is_ok());
        drop(rx);
        assert_eq!(
            deliver_pooled_update(&mut sink, sample_update(11, 12), None),
            PooledDelivery::Closed
        );
    }
}
