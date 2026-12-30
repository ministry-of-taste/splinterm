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
    tab::{WindowTabKey, WindowTabSet},
};
use splinterm_core::{DojoId, LairId, SplintId};
use splinterm_protocol::{Request, Response, TopologySnapshot};
use tokio::sync::{mpsc, watch};

use super::{
    AgentStatusObservation, ExplorerObservation, ManagedWindowOpen, TopologyManagerState,
    cancel_pane_tasks, close_unused_tabs_on_exit, create_daily_dojo, finish_managed_window_open,
    inspect_managed_topology, lair_explorer_view, persistent_window_open,
    presentation::PresentationOfferTracker, reconcile_managed_topology,
    reconnect::resnapshot_managed_tabs, remove_frontend_tab, retire_pane_tasks,
    window_dojo_identity, window_has_tab_capacity,
};
use crate::app::{
    access_monitor::AccessMonitor,
    notifications::DesktopNotificationHub,
    observation_pool::EndpointObservationPool,
    remote_consent::spawn_remote_consent_responder,
    scrollback_editor::{fetch_bounded_scrollback_text, launch_scrollback_editor_scratchpad},
    session_catalog::{launch_parameters, recent_dojo_ids},
};

/// One remote tab recorded by a v2 `WindowResumeRecord` waiting for its SSH
/// session to reconnect non-interactively.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct PendingRemoteTab {
    pub(super) active: bool,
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
    pub(super) pending_remote_tabs: Vec<PendingRemoteTab>,
}

impl Drop for EndpointSlot {
    fn drop(&mut self) {
        for tab in self.state.tabs.iter() {
            for task in tab
                .value
                .pane_tasks
                .values()
                .chain(tab.value.floating_pane_tasks.values())
            {
                task.cancellation.cancel();
            }
        }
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
            pending_remote_tabs: Vec::new(),
        }
    }

    fn new_empty(
        factory: ConnectionFactory,
        connection: Connection,
        image_cache: &SharedImageContentCache,
        notifications: Option<DesktopNotificationHub>,
    ) -> Self {
        Self::new_connected(
            factory,
            connection,
            TopologyManagerState {
                tabs: WindowTabSet::empty(),
                transient_owners: HashMap::new(),
                agent_status_republish: false,
            },
            image_cache.clone(),
            notifications,
            None,
        )
    }

    fn needs_remote_recovery(&self) -> bool {
        self.endpoint.is_remote()
            && self.has_tabs()
            && !self.lost
            && (self.connection.is_none()
                || self.factory.handoff_status().reconnect_pending().is_some()
                || self.observation_pool.lost_streams()
                || self
                    .factory
                    .remote_session()
                    .is_some_and(|session| !session.is_connected()))
    }

    fn discard_old_streams(&mut self) {
        self.connection = None;
        self.access.reset();
        if let Some(handle) = self.remote_consent.take() {
            handle.abort();
        }
        for tab in self.state.tabs.iter_mut() {
            tab.value.pending_focus = None;
            for task in tab
                .value
                .pane_tasks
                .values()
                .chain(tab.value.floating_pane_tasks.values())
            {
                task.cancellation.cancel();
            }
        }
    }

    pub(super) fn has_tabs(&self) -> bool {
        !self.state.tabs.is_empty() || !self.pending_remote_tabs.is_empty()
    }

    pub(super) fn tab_count(&self) -> usize {
        self.state.tabs.len() + self.pending_remote_tabs.len()
    }
}

/// One task owns the disconnected slot until every live pane has a new
/// subscription. The registry retains its tab count while it is away.
struct RemoteRecovery {
    endpoint: EndpointId,
    pending: Vec<PendingRemoteTab>,
    slot: Option<EndpointSlot>,
    clipboard: splinterm::osc52::Osc52Hub,
    notifications: Option<DesktopNotificationHub>,
    updates: mpsc::Sender<WindowTopologyUpdate>,
}

impl RemoteRecovery {
    fn epoch(&self) -> u64 {
        self.slot
            .as_ref()
            .and_then(|slot| slot.factory.remote_session())
            .map_or(0, RemoteSession::reconnect_epoch)
    }

    async fn report(&mut self, status: RemoteSessionStatus) {
        let _ = self
            .updates
            .send(WindowTopologyUpdate::RemoteStatus {
                endpoint: self.endpoint.clone(),
                status,
            })
            .await;
    }

    async fn run(
        &mut self,
        interactive: bool,
        config: &AppConfig,
        settings: &watch::Receiver<TopologyReloadSettings>,
        image_cache: &SharedImageContentCache,
    ) -> Result<()> {
        self.report(RemoteSessionStatus::Reconnecting {
            epoch: self.epoch(),
            attempt: 1,
        })
        .await;
        if let Some(slot) = self.slot.as_mut() {
            return recover_connected_tabs(
                slot,
                interactive,
                config,
                settings,
                image_cache,
                &self.updates,
            )
            .await;
        }

        let profile = load_remote_profile(
            self.endpoint
                .remote_profile()
                .context("expected a remote profile")?,
        )?;
        let factory = if interactive {
            ConnectionFactory::remote_with_options(&profile, config.remote_images).await?
        } else {
            connect_remote_factory_non_interactive(&profile, config.remote_images).await?
        };
        let factory = factory.with_window_clipboard(&self.clipboard);
        let mut connection = factory.connect().await?;
        let display_identity = factory.remote_display_identity(&connection);
        let snapshot = inspect_managed_topology(&mut connection).await?;
        let mut slot =
            EndpointSlot::new_empty(factory, connection, image_cache, self.notifications.clone());
        slot.pending_remote_tabs = std::mem::take(&mut self.pending);
        // Own the partial restore even when a later tab loses the transport.
        let slot = self.slot.insert(slot);
        restore_pending_remote_tabs(slot, &snapshot, config, image_cache, &self.updates).await?;
        slot.remote_consent = spawn_remote_consent_responder(
            &slot.factory,
            display_identity.as_ref(),
            settings.clone(),
        );
        Ok(())
    }
}

async fn recover_connected_tabs(
    slot: &mut EndpointSlot,
    interactive: bool,
    config: &AppConfig,
    settings: &watch::Receiver<TopologyReloadSettings>,
    image_cache: &SharedImageContentCache,
    updates: &mpsc::Sender<WindowTopologyUpdate>,
) -> Result<()> {
    let session = slot
        .factory
        .remote_session()
        .context("missing SSH session")?
        .clone();
    let epoch = if interactive {
        session.reconnect_interactive(None).await?
    } else {
        session.reconnect().await?
    };
    let mut connection = slot.factory.connect().await?;
    let daemon = DaemonIdentity::of(&connection);
    let snapshot = inspect_managed_topology(&mut connection).await?;
    let deadline = tokio::time::Instant::now() + splinterm::handoff_status::RECONNECT_WINDOW;
    // Controller and observation losses advance the handoff hub independently
    // of SSH transport replacements. Only answer the loss we resnapshot for.
    let handoff_epoch = slot.factory.handoff_status().reconnect_pending();
    slot.observation_pool = EndpointObservationPool::spawn(
        slot.factory.clone(),
        image_cache.clone(),
        slot.observation_pool.notifications.clone(),
    );
    let exited = resnapshot_managed_tabs(
        &slot.factory,
        Some(&slot.observation_pool),
        config,
        image_cache,
        &mut slot.state,
        &snapshot,
        updates,
        deadline,
    )
    .await?
    .context("Window closed while reconnecting panes")?;
    restore_pending_remote_tabs(slot, &snapshot, config, image_cache, updates).await?;
    anyhow::ensure!(
        session.is_connected()
            && session.reconnect_epoch() == epoch
            && !slot.observation_pool.lost_streams(),
        "remote connection changed during pane recovery"
    );
    if let Some(pending) = handoff_epoch {
        anyhow::ensure!(
            slot.factory
                .handoff_status()
                .reconnected(daemon.generation, pending),
            "a pane lost its connection during remote handoff recovery"
        );
    }
    anyhow::ensure!(
        slot.factory.handoff_status().reconnect_pending().is_none(),
        "remote handoff changed during pane recovery"
    );
    updates
        .send(WindowTopologyUpdate::Reconnected {
            daemon_generation: daemon.generation,
            reconnect_epoch: epoch,
            exited,
        })
        .await
        .map_err(|_| anyhow::anyhow!("Window closed while reconnecting"))?;
    slot.remote_consent = spawn_remote_consent_responder(
        &slot.factory,
        slot.factory.remote_display_identity(&connection).as_ref(),
        settings.clone(),
    );
    slot.connection = Some(connection);
    slot.daemon = Some(daemon);
    slot.lost = false;
    slot.explorer_observation = ExplorerObservation::default();
    slot.agent_status_observation = AgentStatusObservation::default();
    slot.presentation_offers = PresentationOfferTracker::default();
    slot.access.reset();
    Ok(())
}

struct RecoveringTabs {
    count: usize,
    /// Only existing views can be selected while the job owns the slot.
    attached: HashSet<DojoId>,
    selected: Option<DojoId>,
}

/// Registry holding all active local and remote endpoint slots for one Window.
pub(super) struct EndpointRegistry {
    pub(super) primary: EndpointId,
    pub(super) slots: HashMap<EndpointId, EndpointSlot>,
    pub(super) pending_profiles: HashMap<String, Vec<PendingRemoteTab>>,
    pub(super) notifications: Option<DesktopNotificationHub>,
    clipboard: splinterm::osc52::Osc52Hub,
    /// Persistent per-secondary-endpoint FIFO forwarders wrapping updates with
    /// `WindowTopologyUpdate::Endpoint` without reordering across operations.
    /// Stores `(downstream_updates, endpoint_sender)` so a replaced downstream
    /// channel gets a fresh forwarder rather than sending into a dropped channel.
    update_senders: HashMap<
        EndpointId,
        (
            mpsc::Sender<WindowTopologyUpdate>,
            mpsc::Sender<WindowTopologyUpdate>,
        ),
    >,
    recovering: HashMap<EndpointId, RecoveringTabs>,
    recoveries: tokio::task::JoinSet<(RemoteRecovery, Result<()>)>,
}

impl EndpointRegistry {
    pub(super) fn new(
        primary_slot: EndpointSlot,
        notifications: Option<DesktopNotificationHub>,
    ) -> Self {
        let clipboard = primary_slot.factory.osc52().clone();
        let primary = primary_slot.endpoint.clone();
        let mut slots = HashMap::new();
        slots.insert(primary.clone(), primary_slot);
        Self {
            primary,
            slots,
            clipboard,
            update_senders: HashMap::new(),
            pending_profiles: HashMap::new(),
            recovering: HashMap::new(),
            recoveries: tokio::task::JoinSet::new(),
            notifications,
        }
    }

    /// Returns the persistent FIFO update sender for `endpoint`. Primary
    /// endpoint updates go straight to `updates`; each secondary endpoint
    /// reuses one forwarder task so sequential updates never overtake one another.
    pub(super) fn update_sender_for(
        &mut self,
        endpoint: &EndpointId,
        updates: &mpsc::Sender<WindowTopologyUpdate>,
    ) -> mpsc::Sender<WindowTopologyUpdate> {
        if endpoint == &self.primary {
            return updates.clone();
        }
        if let Some((downstream, existing)) = self.update_senders.get(endpoint)
            && downstream.same_channel(updates)
            && !existing.is_closed()
        {
            return existing.clone();
        }
        let sender = endpoint_update_sender(updates, &self.primary, endpoint);
        self.update_senders
            .insert(endpoint.clone(), (updates.clone(), sender.clone()));
        sender
    }

    pub(super) fn primary_slot_mut(&mut self) -> &mut EndpointSlot {
        self.slot_mut(&self.primary.clone())
            .expect("launch endpoint present during initial restore")
    }

    pub(super) fn slot_mut(&mut self, endpoint: &EndpointId) -> Option<&mut EndpointSlot> {
        let total = self.total_tab_count();
        let slot = self.slots.get_mut(endpoint)?;
        slot.state
            .tabs
            .set_external_tab_count(total - slot.state.tabs.len());
        Some(slot)
    }

    pub(super) fn total_tab_count(&self) -> usize {
        self.slots
            .values()
            .map(EndpointSlot::tab_count)
            .sum::<usize>()
            + self.pending_profiles.values().map(Vec::len).sum::<usize>()
            + self
                .recovering
                .values()
                .map(|tabs| tabs.count)
                .sum::<usize>()
    }

    pub(super) fn has_any_tabs(&self) -> bool {
        self.total_tab_count() != 0
    }

    pub(super) fn retire_empty_slots(&mut self) {
        // No idle SSH slot, including the launch profile, should leave a
        // disconnected factory behind for the next explicit profile open.
        // Keep the local launch factory available to Explorer, without polling it.
        self.slots
            .retain(|key, slot| slot.has_tabs() || (key.is_local() && key == &self.primary));
        self.update_senders.retain(|endpoint, _| {
            self.slots.contains_key(endpoint)
                || self.recovering.contains_key(endpoint)
                || endpoint
                    .remote_profile()
                    .is_some_and(|profile| self.pending_profiles.contains_key(profile))
        });
    }

    /// Tab selection is local presentation state. An authentication failure
    /// or a resnapshot in progress must not hide the reconnect controls.
    pub(super) fn activate_tab(
        &mut self,
        endpoint: &EndpointId,
        dojo_id: DojoId,
    ) -> Option<WindowTopologyUpdate> {
        if let Some(slot) = self.slots.get_mut(endpoint) {
            return super::tab_switch_update(&mut slot.state, dojo_id);
        }
        let tabs = self.recovering.get_mut(endpoint)?;
        if !tabs.attached.contains(&dojo_id) {
            return None;
        }
        tabs.selected = Some(dojo_id);
        Some(WindowTopologyUpdate::ActivateTab {
            dojo_id,
            explorer_target: None,
        })
    }

    /// A captured batch is scoped by whole keys, even if a different host
    /// assigned a Dojo the same UUID as the one being retained.
    pub(super) async fn close_other_tabs(
        &mut self,
        retain: &WindowTabKey,
        targets: Vec<WindowTabKey>,
        config: &AppConfig,
        updates: &mpsc::Sender<WindowTopologyUpdate>,
    ) -> bool {
        let present = self
            .slots
            .get(&retain.endpoint)
            .is_some_and(|slot| slot.state.tabs.get_by_key(retain).is_some());
        let Some(targets) = super::close_other_tab_targets(retain, present, targets) else {
            return true;
        };
        if targets
            .iter()
            .any(|key| self.recovering.contains_key(&key.endpoint))
        {
            return updates
                .send(WindowTopologyUpdate::TabFailed {
                    explorer_target: None,
                    dojo_id: None,
                    message:
                        "Wait for the remote tabs to finish reconnecting before closing other tabs"
                            .into(),
                })
                .await
                .is_ok();
        }
        for key in targets {
            let destination = self.update_sender_for(&key.endpoint, updates);
            if self.remove_offline_tab(&key.endpoint, key.dojo_id) {
                if !remove_frontend_tab(&destination, key.dojo_id).await {
                    return false;
                }
            } else if let Some(slot) = self.slots.get_mut(&key.endpoint)
                && let Some(connection) = slot.connection.as_mut()
                && let Some(removed) = slot.state.tabs.close_key(&key)
            {
                let acknowledged = remove_frontend_tab(&destination, key.dojo_id).await;
                super::release_managed_tab(connection, config, &mut slot.state, removed).await;
                if !acknowledged {
                    return false;
                }
            }
        }
        true
    }

    pub(super) fn remove_offline_tab(&mut self, endpoint: &EndpointId, dojo_id: DojoId) -> bool {
        let Some(profile) = endpoint.remote_profile() else {
            return false;
        };
        let pending = if let Some(slot) = self.slots.get_mut(endpoint) {
            // A failed reconnect cannot perform a daemon mutation. Closing
            // its view still retires exactly this endpoint's pane tasks.
            if slot.connection.is_none()
                && let Some(tab) = slot.state.tabs.close(dojo_id)
            {
                retire_pane_tasks(tab.value.pane_tasks);
                retire_pane_tasks(tab.value.floating_pane_tasks);
                return true;
            }
            &mut slot.pending_remote_tabs
        } else if let Some(tabs) = self.pending_profiles.get_mut(profile) {
            tabs
        } else {
            return false;
        };
        let Some(index) = pending.iter().position(|tab| tab.dojo_id == dojo_id) else {
            return false;
        };
        pending.remove(index);
        if pending.is_empty() {
            self.pending_profiles.remove(profile);
        }
        true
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
        active_endpoint: &EndpointId,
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
            let active = *active_endpoint == endpoint;
            let Some(slot) = self.slot_mut(&endpoint) else {
                continue;
            };
            let Some(connection) = slot.connection.as_mut() else {
                continue;
            };
            let slot_focus = if active { focused_splint } else { None };
            match lair_explorer_view(&slot.factory, connection, slot_focus, &slot.state.tabs).await
            {
                Ok(mut view) => {
                    anyhow::ensure!(
                        view.endpoint == endpoint,
                        "Explorer endpoint identity changed"
                    );
                    if !active {
                        view.current = None;
                        for lair in &mut view.lairs {
                            lair.current_here = false;
                            for dojo in &mut lair.dojos {
                                dojo.active_here = false;
                                for splint in &mut dojo.splints {
                                    splint.focused_here = false;
                                }
                            }
                        }
                    }
                    views.push(view);
                }
                Err(error) => {
                    if active {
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
        // Include the trusted profile in flat lists as well as section headers.
        let multiple = views.len() > 1;
        for view in &mut views {
            if multiple || view.endpoint != *active_endpoint {
                let label =
                    splinterm::navigation_projection::explorer_section_label(&view.endpoint);
                for lair in &mut view.lairs {
                    lair.label = format!("{label} · {}", lair.label);
                }
            }
        }
        NavigationExplorerView::merge_endpoints(views)
            .context("no endpoints available to build Lair Explorer view")
    }

    async fn connect_remote_profile(
        profile_name: &str,
        endpoint: &EndpointId,
        config: &AppConfig,
        updates: &mpsc::Sender<WindowTopologyUpdate>,
    ) -> Result<ConnectionFactory> {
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
        match ConnectionFactory::remote_with_options(&profile, config.remote_images).await {
            Ok(factory) => Ok(factory),
            Err(error) => {
                let status = classify_connect_failure_status(0, &error);
                let _ = updates
                    .send(WindowTopologyUpdate::RemoteStatus {
                        endpoint: endpoint.clone(),
                        status,
                    })
                    .await;
                Err(error)
            }
        }
    }

    /// Connects or reuses a remote profile slot and attaches a Dojo tab into
    /// the current Window without disturbing existing local or remote tabs.
    pub(super) async fn open_remote_profile(
        &mut self,
        profile_name: &str,
        config: &AppConfig,
        settings: &watch::Receiver<TopologyReloadSettings>,
        image_cache: &SharedImageContentCache,
        updates: &mpsc::Sender<WindowTopologyUpdate>,
    ) -> Result<()> {
        let endpoint = EndpointId::remote(profile_name)?;
        anyhow::ensure!(
            !self.recovering.contains_key(&endpoint),
            "remote connection is still recovering"
        );
        if self.pending_profiles.contains_key(profile_name)
            || self.slots.get(&endpoint).is_some_and(|slot| slot.lost)
        {
            return self.start_remote_recovery(
                profile_name,
                true,
                config,
                settings,
                image_cache,
                updates,
            );
        }
        if !window_has_tab_capacity(self.total_tab_count()) {
            bail!(
                "a Window may contain at most {} Dojo tabs",
                splinterm::tab::MAX_WINDOW_TABS
            );
        }
        if !self.slots.contains_key(&endpoint) {
            let slot_updates = self.update_sender_for(&endpoint, updates);
            let factory =
                Self::connect_remote_profile(profile_name, &endpoint, config, &slot_updates)
                    .await?;
            let factory = factory.with_window_clipboard(&self.clipboard);
            let mut connection = factory.connect().await?;
            let display_identity = factory.remote_display_identity(&connection);
            let target =
                select_or_create_remote_dojo(&factory, &mut connection, config, &HashSet::new())
                    .await?;
            let mut slot = EndpointSlot::new_empty(
                factory,
                connection,
                image_cache,
                self.notifications.clone(),
            );
            finish_managed_window_open(
                &slot.factory,
                Some(&slot.observation_pool),
                Ok(target),
                &mut slot.state,
                config,
                image_cache,
                &slot_updates,
                None,
            )
            .await;
            anyhow::ensure!(slot.has_tabs(), "could not open initial remote tab");
            slot.remote_consent = spawn_remote_consent_responder(
                &slot.factory,
                display_identity.as_ref(),
                settings.clone(),
            );
            if let Some(session) = slot.factory.remote_session() {
                let _ = slot_updates
                    .send(WindowTopologyUpdate::RemoteStatus {
                        endpoint: endpoint.clone(),
                        status: session.status(),
                    })
                    .await;
            }
            self.slots.insert(endpoint, slot);
            return Ok(());
        }

        let slot_updates = self.update_sender_for(&endpoint, updates);
        let slot = self
            .slot_mut(&endpoint)
            .context("remote endpoint slot disappeared")?;
        let connection = slot
            .connection
            .as_mut()
            .context("remote endpoint is currently disconnected")?;
        let opened: HashSet<DojoId> = slot.state.tabs.iter().map(|tab| tab.dojo_id).collect();
        let target = select_or_create_remote_dojo(&slot.factory, connection, config, &opened).await;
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

    /// Move the endpoint into a bounded, Window-owned task. The manager keeps
    /// processing other endpoints while SSH authenticates and the panes attach.
    /// No input receiver or mutation queue crosses the connection boundary.
    pub(super) fn start_remote_recovery(
        &mut self,
        profile_name: &str,
        interactive: bool,
        config: &AppConfig,
        settings: &watch::Receiver<TopologyReloadSettings>,
        image_cache: &SharedImageContentCache,
        updates: &mpsc::Sender<WindowTopologyUpdate>,
    ) -> Result<()> {
        let endpoint = EndpointId::remote(profile_name)?;
        if self.recovering.contains_key(&endpoint) {
            return Ok(());
        }
        let pending = self
            .pending_profiles
            .remove(profile_name)
            .unwrap_or_default();
        let mut slot = self.slots.remove(&endpoint);
        let count = slot.as_ref().map_or(0, EndpointSlot::tab_count) + pending.len();
        if count == 0 && slot.is_none() {
            bail!("remote profile has no tab to reconnect");
        }
        if let Some(slot) = slot.as_mut() {
            let handoff = slot.factory.handoff_status();
            if handoff.reconnect_pending().is_none() {
                // The topology channel may see the loss before any pane does.
                let _ = handoff.begin_reconnect();
            }
            slot.discard_old_streams();
            // This job already owns its pending reservations. Filling them
            // cannot consume any additional Window capacity.
            slot.state
                .tabs
                .set_external_tab_count(self.total_tab_count());
        }
        let slot_updates = self.update_sender_for(&endpoint, updates);
        let mut job = RemoteRecovery {
            clipboard: self.clipboard.clone(),
            endpoint: endpoint.clone(),
            pending,
            slot,
            notifications: self.notifications.clone(),
            updates: slot_updates,
        };
        let settings = settings.clone();
        let config = config.clone();
        let image_cache = image_cache.clone();
        let attached = job
            .slot
            .iter()
            .flat_map(|slot| slot.state.tabs.iter().map(|tab| tab.dojo_id))
            .collect();
        self.recovering.insert(
            endpoint,
            RecoveringTabs {
                count,
                attached,
                selected: None,
            },
        );
        self.recoveries.spawn(async move {
            let result = job.run(interactive, &config, &settings, &image_cache).await;
            if let Err(error) = &result {
                if let Some(slot) = &mut job.slot {
                    slot.discard_old_streams();
                    slot.lost = true;
                }
                job.report(classify_connect_failure_status(job.epoch(), error))
                    .await;
            }
            (job, result)
        });
        Ok(())
    }

    pub(super) async fn service_remote_recovery(
        &mut self,
        config: &AppConfig,
        settings: &watch::Receiver<TopologyReloadSettings>,
        image_cache: &SharedImageContentCache,
        updates: &mpsc::Sender<WindowTopologyUpdate>,
    ) -> Result<()> {
        while let Some(completed) = self.recoveries.try_join_next() {
            let (mut job, result) = completed.context("remote recovery task failed")?;
            if let Some(tabs) = self.recovering.remove(&job.endpoint)
                && let Some(selected) = tabs.selected
                && let Some(slot) = job.slot.as_mut()
            {
                slot.state.tabs.activate(selected);
            }
            if result.is_ok()
                && let Some(session) = job
                    .slot
                    .as_ref()
                    .and_then(|slot| slot.factory.remote_session())
            {
                job.report(session.status()).await;
            }
            if let Some(slot) = job.slot {
                self.slots.insert(job.endpoint.clone(), slot);
            }
            if !job.pending.is_empty()
                && let EndpointId::Remote(profile) = &job.endpoint
            {
                self.pending_profiles.insert(profile.clone(), job.pending);
            }
            if let Err(error) = result {
                eprintln!(
                    "splinterm: {} awaits manual reconnect: {error:#}",
                    job.endpoint
                );
            }
        }
        let lost: Vec<_> = self
            .slots
            .values()
            .filter(|slot| slot.needs_remote_recovery())
            .filter_map(|slot| slot.endpoint.remote_profile().map(str::to_owned))
            .collect();
        for profile in lost {
            self.start_remote_recovery(&profile, false, config, settings, image_cache, updates)?;
        }
        Ok(())
    }

    /// Local captures stay on their exact originating tab. Remote captures get a
    /// fresh client-bound local Lair owned by this Window, even if other Windows
    /// have open local shells. No capture file exists until `OpenTab` is acknowledged.
    pub(super) async fn open_scrollback_in_editor(
        &mut self,
        key: WindowTabKey,
        splint_id: SplintId,
        incarnation: u64,
        config: &AppConfig,
        image_cache: &SharedImageContentCache,
        updates: &mpsc::Sender<WindowTopologyUpdate>,
    ) -> Result<()> {
        if key.endpoint.is_remote() && !window_has_tab_capacity(self.total_tab_count()) {
            bail!("no free tab for a local scrollback scratchpad");
        }
        let source = self
            .slots
            .get(&key.endpoint)
            .context("scrollback endpoint is not connected")?;
        let tab = source
            .state
            .tabs
            .get_by_key(&key)
            .context("scrollback source tab closed")?;
        let pane = tab.value.root.find_splint(splint_id).or_else(|| {
            tab.value
                .floating
                .iter()
                .map(|entry| &entry.splint)
                .find(|pane| pane.id == splint_id)
        });
        anyhow::ensure!(
            pane.is_some_and(|pane| pane.last_incarnation == Some(incarnation)),
            "scrollback source pane has changed"
        );
        let mut connection = source.factory.connect().await?;
        let text =
            fetch_bounded_scrollback_text(&mut connection, key.dojo_id, splint_id, incarnation)
                .await?;
        drop(connection);
        let dojo_id = if key.endpoint.is_local() {
            key.dojo_id
        } else {
            self.open_local_scratchpad(config, image_cache, updates)
                .await?
        };
        let local = self
            .slots
            .get_mut(&EndpointId::Local)
            .context("local endpoint is not connected")?;
        let managed = &mut local
            .state
            .tabs
            .get_mut(dojo_id)
            .context("scratchpad tab closed")?
            .value;
        let (editor, revision) =
            launch_scrollback_editor_scratchpad(&text, &local.factory, dojo_id, config).await?;
        managed.pending_focus = Some(super::PendingTopologyFocus {
            splint_id: editor,
            revision,
            placeholder: None,
        });
        Ok(())
    }

    async fn open_local_scratchpad(
        &mut self,
        config: &AppConfig,
        image_cache: &SharedImageContentCache,
        updates: &mpsc::Sender<WindowTopologyUpdate>,
    ) -> Result<DojoId> {
        let key = EndpointId::Local;
        if self.slots.get(&key).is_none_or(|slot| !slot.has_tabs()) {
            let factory = self.slots.get(&key).map_or_else(
                || ConnectionFactory::local().with_window_clipboard(&self.clipboard),
                |slot| slot.factory.clone(),
            );
            let connection = factory.connect().await?;
            let slot = EndpointSlot::new_empty(
                factory,
                connection,
                image_cache,
                self.notifications.clone(),
            );
            self.slots.insert(key.clone(), slot);
        }
        let destination = self.update_sender_for(&key, updates);
        let local = self.slot_mut(&key).context("missing local endpoint")?;
        let mut owner = local.factory.connect().await?;
        let expected = owner.topology_revision().await?;
        let request = scratchpad_request(expected, config)?;
        let Response::LairCreated {
            lair,
            topology_revision,
            ..
        } = owner.request(request).await?
        else {
            bail!("local daemon did not create a scrollback scratchpad");
        };
        let dojo = lair
            .dojos
            .first()
            .context("scratchpad Lair has no Dojo")?
            .clone();
        let dojo_id = dojo.id;
        let open = ManagedWindowOpen {
            identity: window_dojo_identity(topology_revision, &lair, &dojo),
            dojo,
            transient_owner: Some(owner),
            remember: false,
            activate: true,
            requested_focus: None,
        };
        finish_managed_window_open(
            &local.factory,
            Some(&local.observation_pool),
            Ok(open),
            &mut local.state,
            config,
            image_cache,
            &destination,
            None,
        )
        .await;
        anyhow::ensure!(
            local.state.transient_owners.contains_key(&lair.id)
                && local
                    .state
                    .tabs
                    .active()
                    .is_some_and(|tab| tab.lair_id == lair.id && tab.dojo_id == dojo_id),
            "local scratchpad tab was not acknowledged"
        );
        Ok(dojo_id)
    }

    /// Attempts non-interactive background reconnect for any remote profiles
    /// recorded in a v2 `WindowResumeRecord`. Never spawns unsolicited askpass.
    pub(super) fn auto_reconnect_pending_remotes(
        &mut self,
        config: &AppConfig,
        settings: &watch::Receiver<TopologyReloadSettings>,
        image_cache: &SharedImageContentCache,
        updates: &mpsc::Sender<WindowTopologyUpdate>,
    ) {
        let profiles: Vec<String> = self.pending_profiles.keys().cloned().collect();
        for profile in profiles {
            if let Err(error) =
                self.start_remote_recovery(&profile, false, config, settings, image_cache, updates)
            {
                eprintln!(
                    "splinterm: remote profile {profile} pending manual reconnect after upgrade: {error:#}"
                );
            }
        }
    }

    /// Poll connected secondary endpoints. Recovery runs independently for all slots.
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
            let slot_updates = self.update_sender_for(&endpoint, updates);
            let Some(slot) = self.slots.get_mut(&endpoint) else {
                continue;
            };
            let Some(connection) = slot.connection.as_mut() else {
                continue;
            };
            let Ok(snapshot) = inspect_managed_topology(connection).await else {
                slot.connection = None;
                continue;
            };
            if std::mem::take(&mut slot.state.agent_status_republish) {
                slot.explorer_observation = ExplorerObservation::default();
                slot.agent_status_observation = AgentStatusObservation::default();
            }
            if slot.explorer_observation.observe(&snapshot)
                && slot_updates
                    .send(WindowTopologyUpdate::LairExplorerInvalidated)
                    .await
                    .is_err()
            {
                return false;
            }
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
            if slot.access.due(std::time::Instant::now())
                && !slot.access.poll(connection, &slot_updates).await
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
                return false;
            }
        }
        true
    }

    /// Gracefully shuts down all slots on Window exit.
    pub(super) async fn shutdown(mut self, window_closing: bool, config: &AppConfig) {
        self.recoveries.shutdown().await;
        self.update_senders.clear();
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
    let session = RemoteSession::connect_non_interactive(profile, program, timeout, &env).await?;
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

/// Only restore the recorded workspace. A vanished tab has no replacement
/// and must release its placeholder and its slot in the Window's tab budget.
async fn restore_pending_remote_tabs(
    slot: &mut EndpointSlot,
    snapshot: &TopologySnapshot,
    config: &AppConfig,
    image_cache: &SharedImageContentCache,
    updates: &mpsc::Sender<WindowTopologyUpdate>,
) -> Result<()> {
    while let Some(item) = slot.pending_remote_tabs.first().cloned() {
        let target = snapshot
            .topology
            .lairs()
            .find(|lair| lair.id == item.lair_id)
            .and_then(|lair| {
                lair.dojos
                    .iter()
                    .find(|dojo| dojo.id == item.dojo_id)
                    .map(|dojo| (lair, dojo))
            });
        if let Some((lair, dojo)) = target {
            let open = ManagedWindowOpen {
                identity: window_dojo_identity(snapshot.revision, lair, dojo),
                dojo: dojo.clone(),
                transient_owner: None,
                remember: false,
                activate: false,
                requested_focus: item
                    .focus
                    .filter(|focus| dojo.root.find_splint(*focus).is_some())
                    .map(|focus| (focus, None)),
            };
            finish_managed_window_open(
                &slot.factory,
                Some(&slot.observation_pool),
                Ok(open),
                &mut slot.state,
                config,
                image_cache,
                updates,
                None,
            )
            .await;
            anyhow::ensure!(
                slot.state.tabs.get(item.dojo_id).is_some(),
                "could not restore remote tab {}",
                item.dojo_id
            );
            if item.active || slot.state.tabs.len() == 1 {
                slot.state.tabs.activate(item.dojo_id);
            }
        } else {
            anyhow::ensure!(
                remove_frontend_tab(updates, item.dojo_id).await,
                "Window closed while retiring a missing remote tab"
            );
        }
        slot.pending_remote_tabs.remove(0);
    }
    Ok(())
}

fn scratchpad_request(
    expected_topology_revision: splinterm_core::TopologyRevision,
    config: &AppConfig,
) -> Result<Request> {
    Ok(Request::CreateTransientLair {
        expected_topology_revision,
        name: format!("scrollback-{}", uuid::Uuid::new_v4()),
        generated_name: true,
        launch: launch_parameters(std::env::current_dir()?, Vec::new(), config),
    })
}

#[cfg(test)]
#[path = "endpoint_recovery_tests.rs"]
mod tests;
