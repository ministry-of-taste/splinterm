//! Per-endpoint isolated runtime slots for mixed local+remote Windows.
//!
//! Each [`EndpointSlot`] inside [`EndpointRegistry`] owns its own isolated
//! [`ConnectionFactory`], control [`Connection`], [`EndpointObservationPool`],
//! [`TopologyManagerState`], [`AccessMonitor`], [`ExplorerObservation`],
//! [`AgentStatusObservation`], [`PresentationOfferTracker`], and per-remote
//! [`RemoteConsent`] responder. Remote slots never share local continuation
//! tickets, local focus publication, or local consent authority.

use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    time::Duration,
};

use anyhow::{Context, Result, bail};
use splinterm::{
    WindowTopologyUpdate,
    automation::{Connection, DaemonIdentity, SharedImageContentCache},
    config::{AppConfig, TopologyReloadSettings},
    endpoint::{ConnectionFactory, EndpointId},
    navigation_projection::NavigationExplorerView,
    remote::{RemoteCatalog, RemoteProfile},
    remote_session::{
        AuthEnvironment, RemoteFailure, RemoteFailureKind, RemoteSession, RemoteSessionStatus,
    },
    tab::{DojoTab, WindowTabSet},
};
use splinterm_core::{DojoId, LairId, SplintId};
use splinterm_protocol::{Request, Response};
use tokio::sync::{mpsc, watch};

use super::{
    AgentStatusObservation, ExplorerObservation, ManagedDojo, ManagedWindowOpen,
    TopologyManagerState, cancel_pane_tasks, close_unused_tabs_on_exit, create_daily_dojo,
    finish_managed_window_open, inspect_managed_topology, lair_explorer_view,
    persistent_window_open, presentation::PresentationOfferTracker, reconcile_managed_topology,
    reconnect::resnapshot_managed_tabs, reopenable_dojo, window_dojo_identity,
    window_has_tab_capacity,
};
use crate::app::{
    access_monitor::AccessMonitor,
    notifications::DesktopNotificationHub,
    observation_pool::EndpointObservationPool,
    remote_consent::spawn_remote_consent_responder,
    scrollback_editor::launch_scrollback_editor_scratchpad,
    session_catalog::{graphical_create_request, launch_parameters, recent_dojo_ids},
};

/// One remote tab recorded by a v2 `WindowResumeRecord` waiting for its SSH
/// session to reconnect non-interactively.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingRemoteTab {
    pub(super) lair_id: LairId,
    pub(super) dojo_id: DojoId,
    pub(super) focus: Option<SplintId>,
}

/// Isolated state owned by one daemon endpoint inside a single Window.
pub(super) struct EndpointSlot {
    pub(super) endpoint: EndpointId,
    pub(super) factory: ConnectionFactory,
    pub(super) connection: Option<Connection>,
    pub(super) daemon: Option<DaemonIdentity>,
    pub(super) answered_reconnect: Option<u64>,
    pub(super) lost: bool,
    pub(super) observation_pool: EndpointObservationPool,
    pub(super) state: TopologyManagerState,
    pub(super) explorer_observation: ExplorerObservation,
    pub(super) agent_status_observation: AgentStatusObservation,
    pub(super) presentation_offers: PresentationOfferTracker,
    pub(super) access: AccessMonitor,
    pub(super) remote_consent: Option<tokio::task::JoinHandle<()>>,
    pub(super) remote_status_rx: Option<watch::Receiver<RemoteSessionStatus>>,
    pub(super) pending_remote_tabs: Vec<PendingRemoteTab>,
}

impl Drop for EndpointSlot {
    fn drop(&mut self) {
        if let Some(handle) = self.remote_consent.take() {
            handle.abort();
        }
    }
}

impl EndpointSlot {
    pub(super) fn new_connected(
        factory: ConnectionFactory,
        connection: Connection,
        state: TopologyManagerState,
        image_cache: SharedImageContentCache,
        notifications: Option<DesktopNotificationHub>,
        remote_consent: Option<tokio::task::JoinHandle<()>>,
    ) -> Self {
        let endpoint = factory.endpoint_id();
        let daemon = Some(DaemonIdentity::of(&connection));
        let remote_status_rx = factory
            .remote_session()
            .map(RemoteSession::subscribe_status);
        let observation_pool =
            EndpointObservationPool::spawn(factory.clone(), image_cache, notifications);
        Self {
            endpoint,
            factory,
            connection: Some(connection),
            daemon,
            answered_reconnect: None,
            lost: false,
            observation_pool,
            state,
            explorer_observation: ExplorerObservation::default(),
            agent_status_observation: AgentStatusObservation::default(),
            presentation_offers: PresentationOfferTracker::default(),
            access: AccessMonitor::default(),
            remote_consent,
            remote_status_rx,
            pending_remote_tabs: Vec::new(),
        }
    }

    pub(super) fn has_tabs(&self) -> bool {
        !self.state.tabs.is_empty() || !self.pending_remote_tabs.is_empty()
    }

    pub(super) fn tab_count(&self) -> usize {
        self.state.tabs.len() + self.pending_remote_tabs.len()
    }
}

/// Registry holding all active local and remote endpoint slots for one Window.
pub(super) struct EndpointRegistry {
    pub(super) primary: EndpointId,
    pub(super) slots: HashMap<EndpointId, EndpointSlot>,
    pub(super) pending_profiles: HashMap<String, Vec<PendingRemoteTab>>,
    pub(super) notifications: Option<DesktopNotificationHub>,
}

impl EndpointRegistry {
    pub(super) fn new(
        primary_slot: EndpointSlot,
        notifications: Option<DesktopNotificationHub>,
    ) -> Self {
        let primary = primary_slot.endpoint.clone();
        let mut slots = HashMap::new();
        slots.insert(primary.clone(), primary_slot);
        Self {
            primary,
            slots,
            pending_profiles: HashMap::new(),
            notifications,
        }
    }

    pub(super) fn primary_slot_mut(&mut self) -> &mut EndpointSlot {
        self.slots
            .get_mut(&self.primary)
            .expect("primary endpoint slot remains present")
    }

    pub(super) fn slot_mut(&mut self, endpoint: &EndpointId) -> Option<&mut EndpointSlot> {
        self.slots.get_mut(endpoint)
    }

    pub(super) fn total_tab_count(&self) -> usize {
        self.slots
            .values()
            .map(EndpointSlot::tab_count)
            .sum::<usize>()
            + self.pending_profiles.values().map(Vec::len).sum::<usize>()
    }

    pub(super) fn has_any_tabs(&self) -> bool {
        self.slots.values().any(EndpointSlot::has_tabs)
            || self.pending_profiles.values().any(|tabs| !tabs.is_empty())
    }

    pub(super) fn record_pending_remote_tab(&mut self, profile: String, tab: PendingRemoteTab) {
        let endpoint = EndpointId::Remote(profile.clone());
        if let Some(slot) = self.slots.get_mut(&endpoint) {
            slot.pending_remote_tabs.push(tab);
        } else {
            self.pending_profiles.entry(profile).or_default().push(tab);
        }
    }

    /// Queries every connected slot and merges them into a multi-endpoint
    /// [`NavigationExplorerView`] grouped into `Local` and `Remote: <profile>`
    /// sections.
    pub(super) async fn collect_explorer_view(
        &mut self,
        focused_splint: Option<SplintId>,
    ) -> Result<NavigationExplorerView> {
        let mut endpoints: Vec<EndpointId> = self.slots.keys().cloned().collect();
        endpoints.sort_by(|left, right| match (left, right) {
            (EndpointId::Local, EndpointId::Local) => std::cmp::Ordering::Equal,
            (EndpointId::Local, EndpointId::Remote(_)) => std::cmp::Ordering::Less,
            (EndpointId::Remote(_), EndpointId::Local) => std::cmp::Ordering::Greater,
            (EndpointId::Remote(a), EndpointId::Remote(b)) => a.cmp(b),
        });
        let mut views = Vec::new();
        let mut primary_error = None;
        for endpoint in endpoints {
            let Some(slot) = self.slots.get_mut(&endpoint) else {
                continue;
            };
            let Some(connection) = slot.connection.as_mut() else {
                continue;
            };
            let slot_focus = if endpoint == self.primary {
                focused_splint
            } else {
                None
            };
            match lair_explorer_view(&slot.factory, connection, slot_focus, &slot.state.tabs).await
            {
                Ok(view) => views.push(view),
                Err(error) => {
                    if endpoint == self.primary {
                        primary_error = Some(error);
                    }
                }
            }
        }
        if views.is_empty() {
            if let Some(error) = primary_error {
                return Err(error);
            }
            bail!("no connected endpoints available for Lair Explorer");
        }
        if views.len() == 1 {
            return Ok(views.pop().expect("single view"));
        }
        NavigationExplorerView::merge_endpoints(views)
            .context("no endpoints available to build Lair Explorer view")
    }

    /// Connects or reuses a remote profile slot and attaches a Dojo tab into
    /// the current Window without disturbing existing local or remote tabs.
    #[allow(clippy::too_many_arguments)]
    pub(super) async fn open_remote_profile(
        &mut self,
        profile_name: &str,
        config: &AppConfig,
        settings: &watch::Receiver<TopologyReloadSettings>,
        image_cache: &SharedImageContentCache,
        updates: &mpsc::Sender<WindowTopologyUpdate>,
    ) -> Result<()> {
        if !window_has_tab_capacity(self.total_tab_count()) {
            bail!(
                "a Window may contain at most {} Dojo tabs",
                splinterm::tab::MAX_WINDOW_TABS
            );
        }
        let endpoint = EndpointId::remote(profile_name)?;
        if !self.slots.contains_key(&endpoint) {
            let profile = load_remote_profile(profile_name)?;
            let _ = updates
                .send(WindowTopologyUpdate::RemoteStatus {
                    endpoint: endpoint.clone(),
                    status: RemoteSessionStatus::Reconnecting {
                        epoch: 0,
                        attempt: 1,
                    },
                })
                .await;
            let factory = match ConnectionFactory::remote_with_options(
                &profile,
                config.remote_images,
            )
            .await
            {
                Ok(factory) => factory,
                Err(error) => {
                    let status = classify_connect_failure_status(0, &error);
                    let _ = updates
                        .send(WindowTopologyUpdate::RemoteStatus {
                            endpoint: endpoint.clone(),
                            status,
                        })
                        .await;
                    return Err(error);
                }
            };
            let connection = factory.connect().await?;
            let display_identity = factory.remote_display_identity(&connection);
            let consent = spawn_remote_consent_responder(
                &factory,
                display_identity.as_ref(),
                settings.clone(),
            );
            if let Some(session) = factory.remote_session() {
                let _ = updates
                    .send(WindowTopologyUpdate::RemoteStatus {
                        endpoint: endpoint.clone(),
                        status: session.status(),
                    })
                    .await;
            }
            let pending = self
                .pending_profiles
                .remove(profile_name)
                .unwrap_or_default();
            let slot_updates = endpoint_update_sender(updates, &self.primary, &endpoint);
            let mut slot = create_remote_slot_and_open_initial_tab(
                factory,
                connection,
                config,
                image_cache,
                self.notifications.clone(),
                consent,
                &slot_updates,
                pending,
            )
            .await?;
            slot.endpoint = endpoint.clone();
            self.slots.insert(endpoint, slot);
            return Ok(());
        }

        let slot = self
            .slots
            .get_mut(&endpoint)
            .context("remote endpoint slot disappeared")?;
        let connection = slot
            .connection
            .as_mut()
            .context("remote endpoint is currently disconnected")?;
        let opened: HashSet<DojoId> = slot.state.tabs.iter().map(|tab| tab.dojo_id).collect();
        let target = select_or_create_remote_dojo(&slot.factory, connection, config, &opened).await;
        let slot_updates = endpoint_update_sender(updates, &self.primary, &endpoint);
        finish_managed_window_open(
            &slot.factory,
            Some(&slot.observation_pool),
            target,
            &mut slot.state,
            config,
            image_cache,
            &slot_updates,
            None,
        )
        .await;
        Ok(())
    }

    /// Reconnects a remote profile slot (non-interactively or interactively
    /// after explicit user action) and restores its tabs.
    #[allow(
        clippy::too_many_arguments,
        clippy::too_many_lines,
        reason = "remote reconnect spans session setup, consent binding, and tab restoration"
    )]
    pub(super) async fn reconnect_remote_profile(
        &mut self,
        profile_name: &str,
        interactive: bool,
        config: &AppConfig,
        settings: &watch::Receiver<TopologyReloadSettings>,
        image_cache: &SharedImageContentCache,
        updates: &mpsc::Sender<WindowTopologyUpdate>,
    ) -> Result<()> {
        let endpoint = EndpointId::remote(profile_name)?;
        if !self.slots.contains_key(&endpoint) {
            let profile = load_remote_profile(profile_name)?;
            let _ = updates
                .send(WindowTopologyUpdate::RemoteStatus {
                    endpoint: endpoint.clone(),
                    status: RemoteSessionStatus::Reconnecting {
                        epoch: 0,
                        attempt: 1,
                    },
                })
                .await;
            let factory = if interactive {
                ConnectionFactory::remote_with_options(&profile, config.remote_images).await
            } else {
                connect_remote_factory_non_interactive(&profile, config.remote_images).await
            };
            let factory = match factory {
                Ok(factory) => factory,
                Err(error) => {
                    let _ = updates
                        .send(WindowTopologyUpdate::RemoteStatus {
                            endpoint: endpoint.clone(),
                            status: classify_connect_failure_status(0, &error),
                        })
                        .await;
                    return Err(error);
                }
            };
            let mut connection = factory.connect().await?;
            let display_identity = factory.remote_display_identity(&connection);
            let consent = spawn_remote_consent_responder(
                &factory,
                display_identity.as_ref(),
                settings.clone(),
            );
            if let Some(session) = factory.remote_session() {
                let _ = updates
                    .send(WindowTopologyUpdate::RemoteStatus {
                        endpoint: endpoint.clone(),
                        status: session.status(),
                    })
                    .await;
            }
            let pending = self
                .pending_profiles
                .remove(profile_name)
                .unwrap_or_default();
            let slot_updates = endpoint_update_sender(updates, &self.primary, &endpoint);
            let mut slot = if pending.is_empty() {
                create_remote_slot_and_open_initial_tab(
                    factory,
                    connection,
                    config,
                    image_cache,
                    self.notifications.clone(),
                    consent,
                    &slot_updates,
                    Vec::new(),
                )
                .await?
            } else {
                restore_pending_remote_slot(
                    factory,
                    &mut connection,
                    config,
                    image_cache,
                    self.notifications.clone(),
                    consent,
                    &slot_updates,
                    pending,
                )
                .await?
            };
            slot.endpoint = endpoint.clone();
            self.slots.insert(endpoint, slot);
            return Ok(());
        }

        let slot = self
            .slots
            .get_mut(&endpoint)
            .context("remote endpoint slot missing")?;
        if let Some(session) = slot.factory.remote_session() {
            let outcome = if interactive {
                session.reconnect_interactive(None).await
            } else {
                session.reconnect().await
            };
            let _ = updates
                .send(WindowTopologyUpdate::RemoteStatus {
                    endpoint: endpoint.clone(),
                    status: session.status(),
                })
                .await;
            outcome?;
        }
        let mut connection = slot.factory.connect().await?;
        let daemon = DaemonIdentity::of(&connection);
        let snapshot = inspect_managed_topology(&mut connection).await?;
        let slot_updates = endpoint_update_sender(updates, &self.primary, &endpoint);
        let deadline = tokio::time::Instant::now() + splinterm::handoff_status::RECONNECT_WINDOW;
        if !slot.state.tabs.is_empty() {
            let _ = resnapshot_managed_tabs(
                &slot.factory,
                Some(&slot.observation_pool),
                config,
                image_cache,
                &mut slot.state,
                &snapshot,
                &slot_updates,
                deadline,
            )
            .await?;
        }
        let pending = std::mem::take(&mut slot.pending_remote_tabs);
        for item in pending {
            open_pending_remote_tab(
                &slot.factory,
                &slot.observation_pool,
                &mut connection,
                config,
                image_cache,
                &slot_updates,
                &mut slot.state,
                item,
            )
            .await;
        }
        slot.connection = Some(connection);
        slot.daemon = Some(daemon);
        slot.lost = false;
        slot.explorer_observation = ExplorerObservation::default();
        slot.agent_status_observation = AgentStatusObservation::default();
        slot.presentation_offers = PresentationOfferTracker::default();
        slot.access.reset();
        Ok(())
    }

    /// Launches sanitized bounded scrollback from `(endpoint, splint_id)` in a
    /// **local** floating scratchpad pane, connecting `EndpointId::Local` on
    /// demand if this Window currently holds only remote tabs.
    pub(super) async fn open_scrollback_in_editor(
        &mut self,
        source_endpoint: &EndpointId,
        source_splint_id: SplintId,
        config: &AppConfig,
    ) -> Result<SplintId> {
        let local_target = self.slots.get(&EndpointId::Local).and_then(|local_slot| {
            local_slot
                .state
                .tabs
                .active()
                .or_else(|| local_slot.state.tabs.iter().next())
                .map(|tab| (local_slot.factory.clone(), tab.dojo_id))
        });

        let (local_factory, local_dojo_id) = if let Some(target) = local_target {
            target
        } else {
            // Connect EndpointId::Local on demand when viewing a remote-only Window.
            let factory = ConnectionFactory::local();
            let mut local_conn = factory.connect().await?;
            let dojo_id =
                find_or_create_local_scratchpad_dojo(&factory, &mut local_conn, config).await?;
            (factory, dojo_id)
        };

        let source_slot = self
            .slots
            .get_mut(source_endpoint)
            .with_context(|| format!("endpoint {source_endpoint} is not connected"))?;
        let source_connection = source_slot
            .connection
            .as_mut()
            .with_context(|| format!("endpoint {source_endpoint} has no active connection"))?;

        launch_scrollback_editor_scratchpad(
            source_connection,
            source_splint_id,
            &local_factory,
            local_dojo_id,
            config,
        )
        .await
    }

    /// Attempts non-interactive background reconnect for any remote profiles
    /// recorded in a v2 `WindowResumeRecord`. Never spawns unsolicited askpass.
    pub(super) async fn auto_reconnect_pending_remotes(
        &mut self,
        config: &AppConfig,
        settings: &watch::Receiver<TopologyReloadSettings>,
        image_cache: &SharedImageContentCache,
        updates: &mpsc::Sender<WindowTopologyUpdate>,
    ) {
        let profiles: Vec<String> = self.pending_profiles.keys().cloned().collect();
        for profile in profiles {
            if let Err(error) = self
                .reconnect_remote_profile(&profile, false, config, settings, image_cache, updates)
                .await
            {
                eprintln!(
                    "splinterm: remote profile {profile} pending manual reconnect after upgrade: {error:#}"
                );
            }
        }
    }

    /// Polls all non-primary endpoint slots for status changes, topology
    /// updates, floating Splint updates, and non-interactive auto-reconnect.
    #[allow(
        clippy::too_many_lines,
        reason = "secondary endpoint poll reconciles status, reconnect, topology, and explorer updates"
    )]
    pub(super) async fn poll_secondary_slots(
        &mut self,
        config: &AppConfig,
        image_cache: &SharedImageContentCache,
        updates: &mpsc::Sender<WindowTopologyUpdate>,
    ) -> bool {
        let secondary_endpoints: Vec<EndpointId> = self
            .slots
            .keys()
            .filter(|endpoint| **endpoint != self.primary)
            .cloned()
            .collect();
        for endpoint in secondary_endpoints {
            let Some(slot) = self.slots.get_mut(&endpoint) else {
                continue;
            };
            // Publish any observed RemoteSessionStatus change.
            let mut needs_auto_reconnect = false;
            if let Some(rx) = slot.remote_status_rx.as_mut()
                && rx.has_changed().unwrap_or(false)
            {
                let status = rx.borrow_and_update().clone();
                needs_auto_reconnect = matches!(status, RemoteSessionStatus::Disconnected { .. });
                if updates
                    .send(WindowTopologyUpdate::RemoteStatus {
                        endpoint: endpoint.clone(),
                        status,
                    })
                    .await
                    .is_err()
                {
                    return false;
                }
            }
            if needs_auto_reconnect && let Some(session) = slot.factory.remote_session() {
                if session.reconnect().await.is_ok()
                    && let Ok(conn) = slot.factory.connect().await
                {
                    slot.daemon = Some(DaemonIdentity::of(&conn));
                    slot.connection = Some(conn);
                }
                let _ = updates
                    .send(WindowTopologyUpdate::RemoteStatus {
                        endpoint: endpoint.clone(),
                        status: session.status(),
                    })
                    .await;
            }
            let Some(connection) = slot.connection.as_mut() else {
                continue;
            };
            let Ok(snapshot) = inspect_managed_topology(connection).await else {
                slot.connection = None;
                if endpoint.is_remote() {
                    let status = slot.factory.remote_session().map_or_else(
                        || RemoteSessionStatus::Disconnected {
                            epoch: 0,
                            reason: "remote connection lost".to_owned(),
                        },
                        RemoteSession::status,
                    );
                    let _ = updates
                        .send(WindowTopologyUpdate::RemoteStatus {
                            endpoint: endpoint.clone(),
                            status,
                        })
                        .await;
                }
                continue;
            };
            if slot.explorer_observation.observe(&snapshot)
                && updates
                    .send(WindowTopologyUpdate::LairExplorerInvalidated)
                    .await
                    .is_err()
            {
                return false;
            }
            let slot_updates = endpoint_update_sender(updates, &self.primary, &endpoint);
            if let Some(status) = slot
                .agent_status_observation
                .observe(&snapshot, &slot.state.tabs)
                && slot_updates
                    .send(WindowTopologyUpdate::AgentStatus(status))
                    .await
                    .is_err()
            {
                return false;
            }
            if !slot.state.tabs.is_empty()
                && !reconcile_managed_topology(
                    &slot.factory,
                    Some(&slot.observation_pool),
                    config,
                    image_cache,
                    &mut slot.state,
                    &snapshot,
                    &slot_updates,
                )
                .await
                .unwrap_or(true)
            {
                // Secondary slot lost all tabs; remove the empty slot while keeping the Window alive.
                if !slot.has_tabs() {
                    self.slots.remove(&endpoint);
                }
            }
        }
        true
    }

    /// Gracefully shuts down all slots on Window exit.
    pub(super) async fn shutdown(mut self, window_closing: bool, config: &AppConfig) {
        for (_, mut slot) in self.slots.drain() {
            if window_closing && let Some(connection) = slot.connection.as_mut() {
                close_unused_tabs_on_exit(connection, config, &mut slot.state).await;
            }
            let mut remaining = HashMap::new();
            for tab in slot.state.tabs.iter_mut() {
                remaining.extend(tab.value.pane_tasks.drain());
                remaining.extend(tab.value.floating_pane_tasks.drain());
            }
            cancel_pane_tasks(remaining).await;
        }
    }
}

/// Spawns a lightweight forwarding channel that tags updates from non-primary
/// endpoints with [`WindowTopologyUpdate::Endpoint`]. Primary endpoint updates
/// flow directly through `updates` with zero wrapping overhead.
pub(super) fn endpoint_update_sender(
    updates: &mpsc::Sender<WindowTopologyUpdate>,
    primary: &EndpointId,
    endpoint: &EndpointId,
) -> mpsc::Sender<WindowTopologyUpdate> {
    if endpoint == primary {
        return updates.clone();
    }
    let (tx, mut rx) = mpsc::channel::<WindowTopologyUpdate>(32);
    let forward = updates.clone();
    let endpoint = endpoint.clone();
    tokio::spawn(async move {
        while let Some(update) = rx.recv().await {
            let wrapped = match update {
                WindowTopologyUpdate::RemoteStatus { .. }
                | WindowTopologyUpdate::RemoteTabPending { .. }
                | WindowTopologyUpdate::ScrollbackEditorFailed { .. }
                | WindowTopologyUpdate::Endpoint { .. } => update,
                other => other.with_endpoint(endpoint.clone()),
            };
            if forward.send(wrapped).await.is_err() {
                break;
            }
        }
    });
    tx
}

fn load_remote_profile(profile_name: &str) -> Result<RemoteProfile> {
    let catalog = RemoteCatalog::load_default()?;
    catalog
        .get(profile_name)
        .cloned()
        .with_context(|| format!("remote profile {profile_name:?} is not configured"))
}

async fn connect_remote_factory_non_interactive(
    profile: &RemoteProfile,
    remote_images_enabled: bool,
) -> Result<ConnectionFactory> {
    let program = OsStr::new("ssh");
    let timeout = Duration::from_secs(u64::from(profile.connect_timeout_seconds()));
    let mut env = AuthEnvironment::current()
        .with_agent(profile, program)
        .await;
    env.terminal = false;
    env.user_askpass = None;
    let session =
        RemoteSession::connect_with_options(profile, program, timeout, &env, None).await?;
    Ok(ConnectionFactory::from_remote_session_with_images(
        profile.name(),
        session,
        remote_images_enabled,
    ))
}

fn classify_connect_failure_status(epoch: u64, error: &anyhow::Error) -> RemoteSessionStatus {
    let reason = format!("{error:#}");
    if let Some(failure) = error.downcast_ref::<RemoteFailure>()
        && matches!(
            failure.kind(),
            RemoteFailureKind::AuthenticationFailed
                | RemoteFailureKind::InteractiveAuthenticationUnavailable
                | RemoteFailureKind::UnknownHostKey
        )
    {
        return RemoteSessionStatus::NeedsInteractiveAuth { epoch, reason };
    }
    RemoteSessionStatus::Disconnected { epoch, reason }
}

async fn select_or_create_remote_dojo(
    factory: &ConnectionFactory,
    connection: &mut Connection,
    config: &AppConfig,
    opened: &HashSet<DojoId>,
) -> Result<ManagedWindowOpen> {
    let Response::Lairs {
        lairs,
        topology_revision,
    } = connection.request(Request::ListLairs).await?
    else {
        bail!("remote splinterd did not return its Lair catalog");
    };
    let recent = recent_dojo_ids(factory);
    for dojo_id in &recent {
        if opened.contains(dojo_id) {
            continue;
        }
        if let Some((lair, dojo)) = lairs.iter().find_map(|lair| {
            lair.dojos
                .iter()
                .find(|dojo| dojo.id == *dojo_id)
                .map(|dojo| (lair, dojo))
        }) && splinterm::session_picker::dojo_has_fully_running_pane_layout(dojo)
        {
            return persistent_window_open(Ok((
                window_dojo_identity(topology_revision, lair, dojo),
                dojo.clone(),
            )));
        }
    }
    for lair in &lairs {
        for dojo in &lair.dojos {
            if !opened.contains(&dojo.id)
                && splinterm::session_picker::dojo_has_fully_running_pane_layout(dojo)
            {
                return persistent_window_open(Ok((
                    window_dojo_identity(topology_revision, lair, dojo),
                    dojo.clone(),
                )));
            }
        }
    }
    let source_splint = lairs
        .iter()
        .flat_map(|lair| &lair.dojos)
        .map(|dojo| dojo.default_focus)
        .next()
        .unwrap_or_else(SplintId::new);
    create_daily_dojo(factory, connection, config, source_splint, None).await
}

#[allow(clippy::too_many_arguments)]
async fn create_remote_slot_and_open_initial_tab(
    factory: ConnectionFactory,
    mut connection: Connection,
    config: &AppConfig,
    image_cache: &SharedImageContentCache,
    notifications: Option<DesktopNotificationHub>,
    consent: Option<tokio::task::JoinHandle<()>>,
    slot_updates: &mpsc::Sender<WindowTopologyUpdate>,
    pending: Vec<PendingRemoteTab>,
) -> Result<EndpointSlot> {
    let opened = HashSet::new();
    let open = select_or_create_remote_dojo(&factory, &mut connection, config, &opened).await?;
    let identity = open.identity.clone();
    let dojo = open.dojo.clone();
    let observation_pool =
        EndpointObservationPool::spawn(factory.clone(), image_cache.clone(), notifications.clone());
    let prepared = super::prepare_managed_dojo(
        &factory,
        Some(&observation_pool),
        config,
        image_cache,
        identity.clone(),
        dojo.clone(),
        open.requested_focus,
    )
    .await?;
    let (acknowledged, acknowledgement) = tokio::sync::oneshot::channel();
    if slot_updates
        .send(WindowTopologyUpdate::OpenTab {
            identity: prepared.identity.clone(),
            layout: prepared.dojo.root.clone(),
            panes: prepared.panes,
            focused: prepared.dojo.default_focus,
            acknowledged,
            explorer_target: None,
            activate: true,
        })
        .await
        .is_err()
    {
        cancel_pane_tasks(prepared.pane_tasks).await;
        cancel_pane_tasks(prepared.floating_pane_tasks).await;
        bail!("Wayland tab update channel closed");
    }
    match acknowledgement.await {
        Ok(Ok(())) => {}
        Ok(Err(message)) => {
            cancel_pane_tasks(prepared.pane_tasks).await;
            cancel_pane_tasks(prepared.floating_pane_tasks).await;
            bail!("Wayland rejected remote Dojo tab: {message}");
        }
        Err(_) => {
            cancel_pane_tasks(prepared.pane_tasks).await;
            cancel_pane_tasks(prepared.floating_pane_tasks).await;
            bail!("Wayland dropped remote Dojo tab acknowledgement");
        }
    }
    let mut transient_owners = HashMap::new();
    if let Some(owner) = open.transient_owner {
        transient_owners.insert(prepared.identity.lair_id, owner);
    }
    let state = TopologyManagerState {
        tabs: WindowTabSet::new(DojoTab::new(
            prepared.identity.lair_id,
            prepared.dojo.id,
            ManagedDojo {
                identity: prepared.identity,
                root: prepared.dojo.root,
                floating: Vec::new(),
                pending_focus: None,
                pane_tasks: prepared.pane_tasks,
                floating_pane_tasks: prepared.floating_pane_tasks,
            },
        )),
        transient_owners,
        agent_status_republish: false,
    };
    let mut slot = EndpointSlot::new_connected(
        factory,
        connection,
        state,
        image_cache.clone(),
        notifications,
        consent,
    );
    slot.observation_pool = observation_pool;
    slot.pending_remote_tabs = pending;
    Ok(slot)
}

#[allow(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "restores ordered pending remote tabs into a freshly connected EndpointSlot"
)]
async fn restore_pending_remote_slot(
    factory: ConnectionFactory,
    connection: &mut Connection,
    config: &AppConfig,
    image_cache: &SharedImageContentCache,
    notifications: Option<DesktopNotificationHub>,
    consent: Option<tokio::task::JoinHandle<()>>,
    slot_updates: &mpsc::Sender<WindowTopologyUpdate>,
    pending: Vec<PendingRemoteTab>,
) -> Result<EndpointSlot> {
    let observation_pool =
        EndpointObservationPool::spawn(factory.clone(), image_cache.clone(), notifications.clone());
    let mut pending_iter = pending.into_iter();
    let mut initial_tab = None;
    for item in pending_iter.by_ref() {
        let Ok((identity, dojo)) = reopenable_dojo(connection, item.lair_id, item.dojo_id).await
        else {
            continue;
        };
        let requested_focus = item
            .focus
            .filter(|focus| dojo.root.find_splint(*focus).is_some())
            .map(|focus| (focus, None));
        let prepared = super::prepare_managed_dojo(
            &factory,
            Some(&observation_pool),
            config,
            image_cache,
            identity,
            dojo,
            requested_focus,
        )
        .await?;
        let (acknowledged, acknowledgement) = tokio::sync::oneshot::channel();
        if slot_updates
            .send(WindowTopologyUpdate::OpenTab {
                identity: prepared.identity.clone(),
                layout: prepared.dojo.root.clone(),
                panes: prepared.panes,
                focused: requested_focus
                    .map_or(prepared.dojo.default_focus, |(splint_id, _)| splint_id),
                acknowledged,
                explorer_target: None,
                activate: false,
            })
            .await
            .is_err()
        {
            cancel_pane_tasks(prepared.pane_tasks).await;
            cancel_pane_tasks(prepared.floating_pane_tasks).await;
            bail!("Wayland tab update channel closed");
        }
        match acknowledgement.await {
            Ok(Ok(())) => {}
            Ok(Err(message)) => {
                cancel_pane_tasks(prepared.pane_tasks).await;
                cancel_pane_tasks(prepared.floating_pane_tasks).await;
                bail!("Wayland rejected restored remote Dojo tab: {message}");
            }
            Err(_) => {
                cancel_pane_tasks(prepared.pane_tasks).await;
                cancel_pane_tasks(prepared.floating_pane_tasks).await;
                bail!("Wayland dropped restored remote Dojo tab acknowledgement");
            }
        }
        initial_tab = Some(DojoTab::for_endpoint(
            factory.endpoint_id(),
            prepared.identity.lair_id,
            prepared.dojo.id,
            ManagedDojo {
                identity: prepared.identity,
                root: prepared.dojo.root,
                floating: Vec::new(),
                pending_focus: None,
                pane_tasks: prepared.pane_tasks,
                floating_pane_tasks: prepared.floating_pane_tasks,
            },
        ));
        break;
    }
    let Some(first_tab) = initial_tab else {
        let fresh_conn = factory.connect().await?;
        return create_remote_slot_and_open_initial_tab(
            factory,
            fresh_conn,
            config,
            image_cache,
            notifications,
            consent,
            slot_updates,
            Vec::new(),
        )
        .await;
    };
    let mut state = TopologyManagerState {
        tabs: WindowTabSet::new(first_tab),
        transient_owners: HashMap::new(),
        agent_status_republish: false,
    };
    for item in pending_iter {
        open_pending_remote_tab(
            &factory,
            &observation_pool,
            connection,
            config,
            image_cache,
            slot_updates,
            &mut state,
            item,
        )
        .await;
    }
    let fresh_conn = factory.connect().await?;
    let mut slot = EndpointSlot::new_connected(
        factory,
        fresh_conn,
        state,
        image_cache.clone(),
        notifications,
        consent,
    );
    slot.observation_pool = observation_pool;
    Ok(slot)
}

#[allow(clippy::too_many_arguments)]
async fn open_pending_remote_tab(
    factory: &ConnectionFactory,
    observation_pool: &EndpointObservationPool,
    connection: &mut Connection,
    config: &AppConfig,
    image_cache: &SharedImageContentCache,
    slot_updates: &mpsc::Sender<WindowTopologyUpdate>,
    state: &mut TopologyManagerState,
    item: PendingRemoteTab,
) {
    let target = reopenable_dojo(connection, item.lair_id, item.dojo_id)
        .await
        .map(|(identity, dojo)| {
            let requested_focus = item
                .focus
                .filter(|focus| dojo.root.find_splint(*focus).is_some())
                .map(|focus| (focus, None));
            ManagedWindowOpen {
                identity,
                dojo,
                transient_owner: None,
                remember: false,
                requested_focus,
            }
        });
    finish_managed_window_open(
        factory,
        Some(observation_pool),
        target,
        state,
        config,
        image_cache,
        slot_updates,
        None,
    )
    .await;
}

async fn find_or_create_local_scratchpad_dojo(
    factory: &ConnectionFactory,
    connection: &mut Connection,
    config: &AppConfig,
) -> Result<DojoId> {
    let Response::Lairs { lairs, .. } = connection.request(Request::ListLairs).await? else {
        bail!("local splinterd did not return its Lairs");
    };
    for lair in &lairs {
        if let Some(dojo) = lair.dojos.first() {
            return Ok(dojo.id);
        }
    }
    let expected = connection.topology_revision().await?;
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
    let (request, _) = graphical_create_request(
        factory,
        expected,
        "scratchpad".to_owned(),
        false,
        Some(cwd),
        Vec::new(),
        config,
    )?;
    let Response::LairCreated { lair, .. } = connection.request(request).await? else {
        bail!("local splinterd did not create a Dojo for scrollback editor");
    };
    let _ = launch_parameters;
    lair.dojos
        .first()
        .map(|dojo| dojo.id)
        .context("local Lair contained no Dojo")
}
