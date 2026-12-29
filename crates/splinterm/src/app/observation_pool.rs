//! Pooled multi-pane observation subscriptions per endpoint slot.
//!
//! Shares one protocol [`Connection`] across up to
//! `connection.max_subscriptions()` concurrent pane observation subscriptions
//! using [`splinterm::automation::PooledObservation`], keeping 32-tab
//! multi-pane Windows well below local `CONNECTION_LIMIT` and remote
//! `MAX_LOGICAL_CHANNELS` while keeping every pane's controller lease on its
//! own isolated connection.

use std::collections::HashMap;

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
    Request, Response, SubscriptionEvent, TerminalSnapshot, sanitize_terminal_notification,
};
use tokio::sync::{mpsc, oneshot};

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
    pub(in crate::app) subscription_id: u64,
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
        subscription_id: u64,
        reply: oneshot::Sender<()>,
    },
    Resync {
        subscription_id: u64,
        splint_id: SplintId,
        incarnation: u64,
    },
}

struct PooledPaneSink {
    splint_id: SplintId,
    incarnation: u64,
    last_revision: u64,
    updates: mpsc::Sender<WindowUpdate>,
}

/// Cloneable handle to one endpoint's pooled observation actor.
#[derive(Clone)]
pub(in crate::app) struct EndpointObservationPool {
    commands: mpsc::Sender<PoolCommand>,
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
        tokio::spawn(run_observation_pool(
            factory,
            image_cache,
            notifications,
            receiver,
        ));
        Self { commands }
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
    pub(in crate::app) async fn detach_pane(&self, subscription_id: u64) {
        let (reply, receiver) = oneshot::channel();
        if self
            .commands
            .send(PoolCommand::Detach {
                subscription_id,
                reply,
            })
            .await
            .is_ok()
        {
            let _ = receiver.await;
        }
    }

    /// Requests a fresh snapshot for one pooled pane subscription.
    pub(in crate::app) fn request_resync(
        &self,
        subscription_id: u64,
        splint_id: SplintId,
        incarnation: u64,
    ) {
        let _ = self.commands.try_send(PoolCommand::Resync {
            subscription_id,
            splint_id,
            incarnation,
        });
    }
}

async fn run_observation_pool(
    factory: ConnectionFactory,
    image_cache: SharedImageContentCache,
    notifications: Option<DesktopNotificationHub>,
    mut commands: mpsc::Receiver<PoolCommand>,
) {
    let mut connection: Option<Connection> = None;
    let mut pool = PooledObservation::new();
    let mut sinks: HashMap<u64, PooledPaneSink> = HashMap::new();
    let endpoint = factory.endpoint_id();
    let image_transport = factory.capabilities().image_transport;
    let handoff = factory.handoff_status().source();

    loop {
        if let Some(conn) = connection.as_mut()
            && !pool.is_empty()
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
                        &mut sinks,
                    ).await.is_err() {
                        reset_pool_on_loss(
                            &mut connection,
                            &mut pool,
                            &mut sinks,
                            factory.handoff_status(),
                        );
                    }
                }
                event = pool.next_event(conn) => {
                    match event {
                        Ok(routed) => {
                            if dispatch_pooled_event(
                                routed,
                                conn,
                                &factory,
                                &endpoint,
                                image_transport,
                                &image_cache,
                                notifications.as_ref(),
                                &handoff,
                                &mut sinks,
                            ).await.is_err() {
                                reset_pool_on_loss(
                                    &mut connection,
                                    &mut pool,
                                    &mut sinks,
                                    factory.handoff_status(),
                                );
                            }
                        }
                        Err(_) => {
                            reset_pool_on_loss(
                                &mut connection,
                                &mut pool,
                                &mut sinks,
                                factory.handoff_status(),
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
                &mut sinks,
            )
            .await
            .is_err()
            {
                reset_pool_on_loss(
                    &mut connection,
                    &mut pool,
                    &mut sinks,
                    factory.handoff_status(),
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
    sinks: &mut HashMap<u64, PooledPaneSink>,
) -> Result<()> {
    match command {
        PoolCommand::Attach {
            splint_id,
            expected_incarnation,
            updates,
            reply,
        } => {
            let result = attach_into_pool(
                factory,
                image_cache,
                connection,
                pool,
                sinks,
                splint_id,
                expected_incarnation,
                updates,
            )
            .await;
            let _ = reply.send(result);
            Ok(())
        }
        PoolCommand::Detach {
            subscription_id,
            reply,
        } => {
            sinks.remove(&subscription_id);
            if let Some(conn) = connection.as_mut()
                && pool.contains_subscription(subscription_id)
            {
                let _ = pool.detach(conn, subscription_id).await;
            }
            let _ = reply.send(());
            Ok(())
        }
        PoolCommand::Resync {
            subscription_id,
            splint_id,
            incarnation,
        } => {
            let Some(conn) = connection.as_mut() else {
                return Ok(());
            };
            let Some(old_sink) = sinks.remove(&subscription_id) else {
                return Ok(());
            };
            if pool.contains_subscription(subscription_id) {
                let _ = pool.detach(conn, subscription_id).await;
            }
            let (new_sub_id, _provenance, snapshot) = pool
                .attach(
                    conn,
                    splint_id,
                    Some(incarnation),
                    splinterm_protocol::MAX_SNAPSHOT_SCROLLBACK_ROWS,
                )
                .await?;
            resolve_image_contents_for_endpoint(
                factory.capabilities().image_transport,
                Some(factory),
                conn,
                &snapshot,
                image_cache,
            )
            .await?;
            let image_sources = lease_snapshot_images(image_cache, &snapshot)?;
            let revision = snapshot.revision;
            let _ = old_sink
                .updates
                .send(WindowUpdate::Snapshot {
                    snapshot,
                    image_sources,
                    authoritative: true,
                })
                .await;
            sinks.insert(
                new_sub_id,
                PooledPaneSink {
                    splint_id,
                    incarnation,
                    last_revision: revision,
                    updates: old_sink.updates,
                },
            );
            Ok(())
        }
    }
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
    sinks: &mut HashMap<u64, PooledPaneSink>,
    splint_id: SplintId,
    expected_incarnation: Option<u64>,
    updates: mpsc::Sender<WindowUpdate>,
) -> Result<PooledPaneAttachment> {
    if connection.is_none() {
        *connection = Some(factory.connect().await?);
    }
    let conn = connection
        .as_mut()
        .context("observation pool connection unavailable")?;
    let limits = terminal_grid_limits(conn.limits());
    let incarnation = conn.live_incarnation(splint_id).await?;
    anyhow::ensure!(
        expected_incarnation.is_none_or(|expected| expected == incarnation),
        "selected Splint incarnation changed before pooled attachment"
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
    resolve_image_contents_for_endpoint(
        factory.capabilities().image_transport,
        Some(factory),
        conn,
        &snapshot,
        image_cache,
    )
    .await?;
    let image_sources = lease_snapshot_images(image_cache, &snapshot)?;
    let revision = snapshot.revision;
    sinks.insert(
        subscription_id,
        PooledPaneSink {
            splint_id,
            incarnation,
            last_revision: revision,
            updates,
        },
    );
    Ok(PooledPaneAttachment {
        subscription_id,
        snapshot,
        image_sources,
        terminal_grid_limits: limits,
        authority,
    })
}

#[allow(
    clippy::too_many_arguments,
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
    sinks: &mut HashMap<u64, PooledPaneSink>,
) -> Result<()> {
    let sub_id = routed.subscription_id;
    match routed.event {
        SubscriptionEvent::HandoffStatus {
            daemon_generation,
            phase,
        } => {
            handoff.observe(daemon_generation, phase);
        }
        SubscriptionEvent::Exited { .. } => {
            if let Some(sink) = sinks.remove(&sub_id) {
                let _ = sink
                    .updates
                    .send(WindowUpdate::Exited {
                        splint_id: sink.splint_id,
                    })
                    .await;
            }
        }
        SubscriptionEvent::AccessRevoked { .. } => {
            if let Some(sink) = sinks.remove(&sub_id) {
                let _ = sink.updates.send(WindowUpdate::Shutdown).await;
            }
        }
        SubscriptionEvent::Snapshot { snapshot } => {
            if let Some(sink) = sinks.get_mut(&sub_id) {
                sink.last_revision = snapshot.revision;
                resolve_image_contents_for_endpoint(
                    image_transport,
                    Some(factory),
                    connection,
                    &snapshot,
                    image_cache,
                )
                .await?;
                let image_sources = lease_snapshot_images(image_cache, &snapshot)?;
                let _ = sink.updates.try_send(WindowUpdate::Snapshot {
                    snapshot,
                    image_sources,
                    authoritative: false,
                });
            }
        }
        SubscriptionEvent::Update { update } => {
            if let Some(sink) = sinks.get_mut(&sub_id)
                && update.base_revision == sink.last_revision
                && update.revision > sink.last_revision
            {
                sink.last_revision = update.revision;
                resolve_update_images_for_endpoint(
                    image_transport,
                    Some(factory),
                    connection,
                    &update,
                    sink.splint_id,
                    sink.incarnation,
                    image_cache,
                )
                .await?;
                let image_sources = lease_update_images(image_cache, &update)?;
                let _ = sink.updates.try_send(WindowUpdate::Update {
                    update,
                    image_sources,
                    trace: None,
                });
            }
        }
        SubscriptionEvent::SemanticPrompt { mark, .. } => {
            if let Some(sink) = sinks.get(&sub_id) {
                let _ = sink
                    .updates
                    .try_send(WindowUpdate::SemanticPrompt { event: mark });
            }
        }
        SubscriptionEvent::TerminalNotification { notification, .. } => {
            if let Some(sink) = sinks.get(&sub_id)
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
            if let Some(sink) = sinks.get(&sub_id) {
                let _ = sink
                    .updates
                    .try_send(WindowUpdate::StreamLost { reconnecting: true });
            }
        }
        _ => {}
    }
    Ok(())
}

fn reset_pool_on_loss(
    connection: &mut Option<Connection>,
    pool: &mut PooledObservation,
    sinks: &mut HashMap<u64, PooledPaneSink>,
    handoff: &splinterm::handoff_status::HandoffStatusHub,
) {
    *connection = None;
    *pool = PooledObservation::new();
    handoff.source().connection_lost();
    for (_, sink) in sinks.drain() {
        let _ = sink
            .updates
            .try_send(WindowUpdate::StreamLost { reconnecting: true });
    }
}
