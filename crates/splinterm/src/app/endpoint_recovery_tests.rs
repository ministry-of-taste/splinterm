use std::{fs, os::unix::fs::PermissionsExt as _, path::PathBuf};

use super::super::ManagedDojo;
use super::*;
use splinterm::tab::DojoTab;
use splinterm::{WindowCommand, WindowPaneOptions, WindowUpdate};

struct TestSsh(PathBuf);

impl Drop for TestSsh {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl TestSsh {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!("splinterm-reconnect-{}", SplintId::new()));
        fs::create_dir(&path).unwrap();
        let directory = Self(path);
        let program = directory.0.join("ssh");
        let source = include_str!("../../tests/fixtures/fake_ssh.py").replace(
            "mode = os.environ.get('SPLINTERM_FAKE_SSH_MODE', 'read-only')",
            "mode = 'window-recovery'",
        );
        fs::write(&program, source).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        directory
    }

    async fn connect(&self, profile: &str) -> ConnectionFactory {
        let catalog = RemoteCatalog::parse(
            &format!("version = 1\n[remotes.{profile}]\nhost = \"fixture.invalid\"\n"),
            None,
        )
        .unwrap();
        let session = RemoteSession::connect_with_program(
            catalog.get(profile).unwrap(),
            self.0.join("ssh").as_os_str(),
        )
        .await
        .unwrap();
        ConnectionFactory::from_remote_session_with_images(profile, session, false)
    }
}

async fn slot_with_live_pane(
    factory: ConnectionFactory,
    cache: &SharedImageContentCache,
) -> (EndpointSlot, WindowPaneOptions) {
    let mut connection = factory.connect().await.unwrap();
    let snapshot = inspect_managed_topology(&mut connection).await.unwrap();
    let lair = snapshot.topology.lairs().next().unwrap();
    let dojo = &lair.dojos[0];
    let observation_pool = EndpointObservationPool::spawn(factory.clone(), cache.clone(), None);
    let pane = super::super::prepare_pane_for_slot(
        &factory,
        Some(&observation_pool),
        &AppConfig::default(),
        dojo.default_focus,
        Some(1),
        cache.clone(),
        false,
    )
    .await
    .unwrap();
    let state = TopologyManagerState {
        tabs: WindowTabSet::new(DojoTab::for_endpoint(
            factory.endpoint_id(),
            lair.id,
            dojo.id,
            ManagedDojo {
                identity: window_dojo_identity(snapshot.revision, lair, dojo),
                root: dojo.root.clone(),
                floating: Vec::new(),
                pending_focus: None,
                pane_tasks: HashMap::from([(dojo.default_focus, pane.task)]),
                floating_pane_tasks: HashMap::new(),
            },
        )),
        transient_owners: HashMap::new(),
        agent_status_republish: false,
    };
    let mut slot =
        EndpointSlot::new_connected(factory, connection, state, cache.clone(), None, None);
    slot.observation_pool = observation_pool;
    (slot, pane.options)
}

async fn check_stream(pane: &mut WindowPaneOptions, title: &str) {
    assert!(pane.snapshot.images.is_none());
    loop {
        if let WindowUpdate::Update { update, .. } =
            pane.updates.recv().await.expect("live updates")
        {
            assert!(update.images.is_none());
            assert_eq!(update.title.as_deref(), Some(title));
            return;
        }
    }
}

async fn fence_and_break_transport(slot: &mut EndpointSlot) {
    // Force the handoff epoch to differ from the SSH reconnect epoch.
    let handoff = slot.factory.handoff_status();
    let report = handoff.source();
    report.observe(1, splinterm_protocol::HandoffStatusPhase::Fenced);
    report.connection_lost();
    assert!(handoff.begin_reconnect());
    assert!(handoff.begin_reconnect());
    assert!(handoff.reconnect_pending().unwrap() > 2);
    assert!(handoff.input_paused());
    assert!(slot.needs_remote_recovery());
    assert!(
        slot.connection
            .as_mut()
            .unwrap()
            .request(Request::Ping)
            .await
            .is_err()
    );
    while !slot.needs_remote_recovery() {
        tokio::task::yield_now().await;
    }
}

async fn check_window_during_recovery(
    registry: &mut EndpointRegistry,
    healthy: &EndpointId,
    config: &AppConfig,
    cache: &SharedImageContentCache,
) {
    use splinterm::{WindowTopologyCommand, tab::MAX_WINDOW_TABS};

    let view = registry.collect_explorer_view(healthy, None).await.unwrap();
    let sections = view.effective_sections();
    assert_eq!(sections.len(), 1);
    assert_eq!(&sections[0].endpoint, healthy);
    assert!(view.current.is_some());
    let background = registry.slots[healthy].state.tabs.active().unwrap();
    let lair_id = background.lair_id;
    let dojo_id = background.dojo_id;
    let source_splint_id = *background.value.pane_tasks.keys().next().unwrap();
    for _ in registry.total_tab_count()..MAX_WINDOW_TABS {
        registry.record_pending_remote_tab(
            "gamma".into(),
            PendingRemoteTab {
                active: false,
                lair_id: LairId::new(),
                dojo_id: DojoId::new(),
                focus: None,
            },
        );
    }
    assert_eq!(registry.total_tab_count(), MAX_WINDOW_TABS);
    assert!(registry.activate_tab(healthy, dojo_id).is_some());
    let slot = registry.slot_mut(healthy).unwrap();
    assert_eq!(slot.state.tabs.window_tab_count(), MAX_WINDOW_TABS);
    let (updates, mut front) = mpsc::channel(4);
    for command in [
        WindowTopologyCommand::NewLair { source_splint_id },
        WindowTopologyCommand::NewDojo {
            lair_id,
            source_splint_id,
        },
    ] {
        super::super::handle_session_manager_command(
            &slot.factory,
            command,
            slot.connection.as_mut().unwrap(),
            config,
            cache,
            &updates,
            &mut slot.state,
        )
        .await;
        let WindowTopologyUpdate::TabFailed { message, .. } = front.try_recv().unwrap() else {
            panic!("tab capacity must be checked before creating a workspace");
        };
        assert!(message.contains(&format!("at most {MAX_WINDOW_TABS}")));
    }
    assert_eq!(slot.state.tabs.len(), 1);
    registry.pending_profiles.remove("gamma");
    assert_eq!(
        registry
            .slot_mut(healthy)
            .unwrap()
            .state
            .tabs
            .window_tab_count(),
        2
    );
}

async fn check_recovery(primary_drops: bool) {
    let first = TestSsh::new();
    let second = TestSsh::new();
    let cache = SharedImageContentCache::with_maximum_bytes(1024 * 1024).unwrap();
    let (a, mut a_pane) = slot_with_live_pane(first.connect("alpha").await, &cache).await;
    let (b, mut b_pane) = slot_with_live_pane(second.connect("beta").await, &cache).await;
    check_stream(&mut a_pane, "live-1").await;
    check_stream(&mut b_pane, "live-1").await;
    let a_key = a.endpoint.clone();
    let b_key = b.endpoint.clone();
    let mut registry = EndpointRegistry::new(a, None);
    registry.slots.insert(b_key.clone(), b);
    let (lost, healthy, old_pane, fixture) = if primary_drops {
        (&a_key, &b_key, a_pane, &first)
    } else {
        (&b_key, &a_key, b_pane, &second)
    };
    let config = AppConfig::default();
    let (_settings, settings) = watch::channel(TopologyReloadSettings::from_config(&config));
    let (updates, mut front) = mpsc::channel(32);
    let slot = registry.slot_mut(lost).unwrap();
    let dojo_id = slot.state.tabs.active().unwrap().dojo_id;
    let handoff = slot.factory.handoff_status().clone();
    fence_and_break_transport(slot).await;
    registry
        .service_remote_recovery(&config, &settings, &cache, &updates)
        .await
        .unwrap();
    assert!(registry.recovering.contains_key(lost));
    assert!(
        matches!(registry.activate_tab(lost, dojo_id), Some(WindowTopologyUpdate::ActivateTab { dojo_id: activated, .. }) if activated == dojo_id)
    );
    assert!(registry.activate_tab(lost, DojoId::new()).is_none());
    assert_eq!(registry.total_tab_count(), 2);
    // The good endpoint is available while the other endpoint is still away.
    assert!(
        !registry.slots[healthy]
            .factory
            .handoff_status()
            .input_paused()
    );
    check_window_during_recovery(&mut registry, healthy, &config, &cache).await;
    let mut resumed = None;
    let mut reconnected = false;
    loop {
        registry
            .service_remote_recovery(&config, &settings, &cache, &updates)
            .await
            .unwrap();
        let raw = tokio::select! {
            next = front.recv() => next.unwrap(),
            () = tokio::time::sleep(Duration::from_millis(5)) => continue,
        };
        let (source, event) = raw.from_stream(&registry.primary);
        match event {
            WindowTopologyUpdate::Apply {
                dojo_id: id,
                mut added,
                removed,
                ..
            } => {
                assert_eq!(source, *lost);
                assert_eq!(id, dojo_id);
                assert_eq!(removed, [old_pane.snapshot.splint_id]);
                assert_eq!(added.len(), 1);
                resumed = added.pop();
            }
            WindowTopologyUpdate::Reconnected {
                reconnect_epoch, ..
            } => {
                assert_eq!(source, *lost);
                assert_eq!(reconnect_epoch, 2);
                reconnected = true;
            }
            WindowTopologyUpdate::RemoteStatus { endpoint, status } => {
                assert_eq!(endpoint, *lost);
                match status {
                    RemoteSessionStatus::Connected { epoch: 2, .. } => break,
                    RemoteSessionStatus::Reconnecting { .. } => {}
                    other => panic!("unexpected remote status {other:?}"),
                }
            }
            WindowTopologyUpdate::Closed | WindowTopologyUpdate::Shutdown(_) => {
                panic!("unrelated Window closed")
            }
            _ => {}
        }
    }
    assert!(reconnected);
    assert_eq!(handoff.reconnect_pending(), None);
    assert!(!handoff.input_paused());
    let mut pane = resumed.unwrap();
    assert!(!pane.commands.same_channel(&old_pane.commands));
    old_pane.commands.closed().await;
    check_stream(&mut pane, "live-2").await;
    assert!(registry.slot_mut(lost).unwrap().remote_consent.is_some());
    check_fresh_input(&pane, fixture).await;
    check_both_closures(&mut registry, lost, healthy, dojo_id).await;
    registry.shutdown(false, &config).await;
}

async fn check_fresh_input(pane: &WindowPaneOptions, fixture: &TestSsh) {
    pane.commands
        .send(WindowCommand::Input(b"fresh".to_vec()))
        .await
        .unwrap();
    loop {
        let log = fs::read_to_string(fixture.0.join("requests.jsonl")).unwrap();
        if log.contains("\"type\":\"input\"")
            && log.contains("\"type\":\"subscribe_consent_offers\"")
        {
            assert_eq!(log.matches("\"type\":\"input\"").count(), 1);
            assert_eq!(log.matches("\"type\":\"attach\"").count(), 2);
            assert!(!log.contains("request_image_content"));
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn check_both_closures(
    registry: &mut EndpointRegistry,
    lost: &EndpointId,
    healthy: &EndpointId,
    dojo_id: DojoId,
) {
    // Both servers deliberately have the same Dojo UUID. A batch must
    // retain just the chosen key and send the remove event to its sibling.
    let primary = registry.primary.clone();
    let keep = WindowTabKey::new(healthy.clone(), dojo_id);
    let close = WindowTabKey::new(lost.clone(), dojo_id);
    let mut config = AppConfig::default();
    config.multiplexer_lifetime.close_unused = false;
    let (updates, mut front) = mpsc::channel::<WindowTopologyUpdate>(4);
    let frontend = async {
        let (source, event) = front.recv().await.unwrap().from_stream(&primary);
        assert_eq!(source, *lost);
        let WindowTopologyUpdate::RemoveTab {
            dojo_id: removed,
            acknowledged,
        } = event
        else {
            panic!("expected a single tab removal");
        };
        assert_eq!(removed, dojo_id);
        acknowledged.send(()).unwrap();
    };
    let (ok, ()) = tokio::join!(
        registry.close_other_tabs(
            &keep,
            vec![keep.clone(), close.clone(), close],
            &config,
            &updates
        ),
        frontend,
    );
    assert!(ok && front.try_recv().is_err());
    registry.retire_empty_slots();
    assert!(registry.has_any_tabs());
    assert!(!registry.slots.contains_key(lost));
    assert!(registry.slot_mut(healthy).unwrap().has_tabs());
    let removed = registry
        .slot_mut(healthy)
        .unwrap()
        .state
        .tabs
        .close(dojo_id)
        .unwrap();
    cancel_pane_tasks(removed.value.pane_tasks).await;
    let pending = PendingRemoteTab {
        active: true,
        lair_id: removed.lair_id,
        dojo_id,
        focus: None,
    };
    registry.record_pending_remote_tab("gamma".to_owned(), pending);
    registry.retire_empty_slots();
    assert!(registry.has_any_tabs());
    assert!(registry.remove_offline_tab(&EndpointId::remote("gamma").unwrap(), dojo_id));
    assert!(!registry.has_any_tabs());
}

#[tokio::test]
async fn primary_and_secondary_ssh_loss_rebind_unchanged_panes_and_preserve_other_tabs() {
    for primary in [true, false] {
        tokio::time::timeout(Duration::from_secs(10), check_recovery(primary))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn restoring_remote_tabs_retires_missing_entries_and_keeps_the_saved_selection() {
    let fixture = TestSsh::new();
    let cache = SharedImageContentCache::with_maximum_bytes(1024 * 1024).unwrap();
    let factory = fixture.connect("alpha").await;
    let mut connection = factory.connect().await.unwrap();
    let snapshot = inspect_managed_topology(&mut connection).await.unwrap();
    let lair = snapshot.topology.lairs().next().unwrap();
    let dojo = &lair.dojos[0];
    let mut slot = EndpointSlot::new_empty(factory, connection, &cache, None);
    let missing = DojoId::new();
    slot.pending_remote_tabs = vec![
        PendingRemoteTab {
            active: false,
            lair_id: lair.id,
            dojo_id: missing,
            focus: None,
        },
        PendingRemoteTab {
            active: true,
            lair_id: lair.id,
            dojo_id: dojo.id,
            focus: Some(dojo.default_focus),
        },
    ];
    let (updates, mut front) = mpsc::channel::<WindowTopologyUpdate>(4);
    let frontend = async {
        let Some(WindowTopologyUpdate::RemoveTab {
            dojo_id,
            acknowledged,
        }) = front.recv().await
        else {
            panic!("missing workspace must release its placeholder");
        };
        assert_eq!(dojo_id, missing);
        acknowledged.send(()).unwrap();
        let Some(WindowTopologyUpdate::OpenTab {
            identity,
            focused,
            acknowledged,
            activate,
            panes,
            ..
        }) = front.recv().await
        else {
            panic!("saved workspace was not restored");
        };
        assert_eq!(identity.dojo_id, dojo.id);
        assert_eq!(focused, dojo.default_focus);
        assert!(!activate, "the frontend owns the deferred selection");
        acknowledged.send(Ok(())).unwrap();
        panes
    };
    let config = AppConfig::default();
    let (result, panes) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            restore_pending_remote_tabs(&mut slot, &snapshot, &config, &cache, &updates),
            frontend
        )
    })
    .await
    .unwrap();
    result.unwrap();
    assert_eq!(panes.len(), 1);
    assert!(slot.pending_remote_tabs.is_empty());
    assert_eq!(slot.state.tabs.active().unwrap().dojo_id, dojo.id);
    let key = slot.endpoint.clone();
    let mut registry = EndpointRegistry::new(slot, None);
    assert!(!registry.remove_offline_tab(&key, dojo.id));
    let slot = registry.slot_mut(&key).unwrap();
    slot.discard_old_streams();
    slot.lost = true;
    assert!(
        matches!(registry.activate_tab(&key, dojo.id), Some(WindowTopologyUpdate::ActivateTab { dojo_id, .. }) if dojo_id == dojo.id)
    );
    assert!(registry.remove_offline_tab(&key, dojo.id));
    assert!(!registry.has_any_tabs());
}

#[tokio::test]
#[ignore = "requires matching workspace splinterd and splinterm-pty-child development binaries"]
async fn remote_scrollback_waits_for_the_requesting_window_before_launching_the_editor() {
    let client = std::env::current_exe().unwrap();
    if client.file_name().unwrap() != "splinterm" {
        let status = std::process::Command::new("python3")
            .arg(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/scrollback_window.py"
            ))
            .arg(client)
            .arg(std::thread::current().name().unwrap())
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    // The child runs next to an isolated development daemon, without changing
    // process-wide environment in the parent test runner.
    let root = client.parent().unwrap().parent().unwrap();
    assert_eq!(
        std::env::var_os("SPLINTERM_SOCKET").unwrap(),
        root.join("test.sock")
    );
    assert_eq!(std::env::var_os("XDG_RUNTIME_DIR").unwrap(), root);
    let config = AppConfig::default();
    let mut other = ConnectionFactory::local().connect().await.unwrap();
    let revision = other.topology_revision().await.unwrap();
    let Response::LairCreated { lair: existing, .. } = other
        .request(scratchpad_request(revision, &config).unwrap())
        .await
        .unwrap()
    else {
        panic!("missing witness workspace");
    };
    let fixture = TestSsh::new();
    let cache = SharedImageContentCache::with_maximum_bytes(1024 * 1024).unwrap();
    let (remote, source) = slot_with_live_pane(fixture.connect("alpha").await, &cache).await;
    let key = remote.state.tabs.active().unwrap().key();
    let mut registry = EndpointRegistry::new(remote, None);
    let primary = registry.primary.clone();
    let (updates, mut front) = mpsc::channel::<WindowTopologyUpdate>(8);
    let frontend = async {
        let (endpoint, event) = front.recv().await.unwrap().from_stream(&primary);
        assert_eq!(endpoint, EndpointId::Local);
        let WindowTopologyUpdate::OpenTab {
            identity,
            activate,
            acknowledged,
            panes,
            ..
        } = event
        else {
            panic!("missing local scratchpad");
        };
        assert!(activate);
        assert_ne!(identity.lair_id, existing.id);
        assert!(!root.join("splinterm/capture").exists());
        assert!(!root.join("seen").exists());
        acknowledged.send(Ok(())).unwrap();
        (identity, panes)
    };
    let (result, (opened, panes)) = tokio::join!(
        registry.open_scrollback_in_editor(
            key,
            source.snapshot.splint_id,
            source.snapshot.incarnation,
            &config,
            &cache,
            &updates,
        ),
        frontend,
    );
    result.unwrap();
    assert_eq!(panes.len(), 1);
    let local = registry.slot_mut(&EndpointId::Local).unwrap();
    let target = local.state.tabs.active().unwrap();
    assert_eq!(target.dojo_id, opened.dojo_id);
    let focused = target.value.pending_focus.unwrap().splint_id;
    let snapshot = inspect_managed_topology(&mut other).await.unwrap();
    let for_dojo = |id| snapshot.topology.floating_splints(id);
    assert!(for_dojo(existing.dojos[0].id).is_empty());
    let floats = for_dojo(opened.dojo_id);
    assert_eq!(floats.len(), 1);
    assert_eq!(floats[0].splint.id, focused);
    assert!(floats[0].visible);
    tokio::time::timeout(Duration::from_secs(10), async {
        while !root.join("seen").is_file()
            || fs::read_dir(root.join("splinterm/capture"))
                .unwrap()
                .next()
                .is_some()
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(fs::read(root.join("seen")).unwrap(), b"R");
    registry.shutdown(false, &config).await;
}

#[test]
fn remote_scrollback_uses_a_fresh_client_bound_dojo_even_with_existing_local_tabs() {
    use splinterm_core::{Lair, Topology};
    let mut topology = Topology::new();
    let existing = topology
        .create_lair("other window", "/tmp".into())
        .unwrap()
        .clone();
    let Request::CreateTransientLair {
        expected_topology_revision,
        name,
        launch,
        ..
    } = scratchpad_request(topology.revision(), &AppConfig::default()).unwrap()
    else {
        panic!("editor destination must be a new Window-owned Lair");
    };
    assert!(
        launch.command.is_empty(),
        "capture must wait for tab acknowledgement"
    );
    let scratch = Lair::transient(name, launch.cwd);
    let scratch_id = scratch.dojos[0].id;
    topology
        .insert_lair_at(expected_topology_revision, scratch)
        .unwrap();
    assert_ne!(scratch_id, existing.dojos[0].id);
    assert_eq!(
        topology.lairs().find(|lair| lair.id == existing.id),
        Some(&existing)
    );
    assert!(topology.floating_splints(existing.dojos[0].id).is_empty());
}

#[tokio::test]
async fn disconnected_split_cancels_only_the_originating_endpoints_placeholder() {
    use splinterm::WindowTopologyCommand;
    use splinterm_core::Axis;
    let primary = EndpointId::Local;
    let remote = EndpointId::remote("alpha").unwrap();
    let (updates, mut front) = mpsc::channel(4);
    let wrapped = endpoint_update_sender(&updates, &primary, &remote);
    let dojo_id = DojoId::new();
    let target = SplintId::new();
    let pending = SplintId::new();
    let split = WindowTopologyCommand::Split {
        dojo_id,
        target,
        axis: Axis::Vertical,
        pending: Some(pending),
    };
    super::super::reject_unavailable_command(&wrapped, &remote, &split).await;
    let (key, update) = front.recv().await.unwrap().from_stream(&primary);
    assert_eq!(key, remote);
    let WindowTopologyUpdate::SplitCancelled {
        dojo_id: id,
        target: before,
        pending: placeholder,
    } = update
    else {
        panic!("missing split cancellation");
    };
    assert_eq!((id, before, placeholder), (dojo_id, target, pending));
    assert!(matches!(
        front.recv().await.unwrap().from_stream(&primary).1,
        WindowTopologyUpdate::TabFailed { .. }
    ));
}

#[tokio::test]
#[allow(
    clippy::too_many_lines,
    reason = "verifies persistent FIFO forwarding, secondary AccessMonitor polling, and republish handling end to end"
)]
async fn persistent_endpoint_update_sender_preserves_fifo_order_and_secondary_poll_republishes() {
    let ssh = TestSsh::new();
    let cache = SharedImageContentCache::default();
    let primary_factory = ssh.connect("primary").await;
    let secondary_factory = ssh.connect("secondary").await;
    let (primary_slot, _p_pane) = slot_with_live_pane(primary_factory, &cache).await;
    let (secondary_slot, _s_pane) = slot_with_live_pane(secondary_factory, &cache).await;
    let primary = primary_slot.endpoint.clone();
    let secondary = secondary_slot.endpoint.clone();
    let mut registry = EndpointRegistry::new(primary_slot, None);
    registry.slots.insert(secondary.clone(), secondary_slot);

    let (updates, mut front) = mpsc::channel(32);
    // Repeated lookups for the same secondary endpoint must reuse the single
    // persistent FIFO forwarder channel rather than racing independent tasks.
    let first_tx = registry.update_sender_for(&secondary, &updates);
    let second_tx = registry.update_sender_for(&secondary, &updates);
    assert!(first_tx.same_channel(&second_tx));
    let id1 = DojoId::new();
    let id2 = DojoId::new();
    first_tx
        .send(WindowTopologyUpdate::ActivateTab {
            dojo_id: id1,
            explorer_target: None,
        })
        .await
        .unwrap();
    second_tx
        .send(WindowTopologyUpdate::RemoveTab {
            dojo_id: id2,
            acknowledged: tokio::sync::oneshot::channel().0,
        })
        .await
        .unwrap();
    let (ep1, u1) = front.recv().await.unwrap().from_stream(&primary);
    let (ep2, u2) = front.recv().await.unwrap().from_stream(&primary);
    assert_eq!(ep1, secondary);
    assert_eq!(ep2, secondary);
    assert!(matches!(
        u1,
        WindowTopologyUpdate::ActivateTab { dojo_id, .. } if dojo_id == id1
    ));
    assert!(matches!(
        u2,
        WindowTopologyUpdate::RemoveTab { dojo_id, .. } if dojo_id == id2
    ));

    // Poll secondary slots once (populates observations and polls AccessMonitor).
    let config = AppConfig::default();
    assert!(
        registry
            .poll_secondary_slots(&config, &cache, &updates)
            .await
    );
    // Use a FIFO barrier on the persistent sender so all forwarded updates
    // from `poll_secondary_slots` are guaranteed to arrive before inspection.
    let barrier1 = DojoId::new();
    first_tx
        .send(WindowTopologyUpdate::RemoveTab {
            dojo_id: barrier1,
            acknowledged: tokio::sync::oneshot::channel().0,
        })
        .await
        .unwrap();
    let mut saw_access = false;
    loop {
        let (ep, update) = front.recv().await.unwrap().from_stream(&primary);
        if ep == secondary
            && matches!(
                update,
                WindowTopologyUpdate::RemoveTab { dojo_id, .. } if dojo_id == barrier1
            )
        {
            break;
        }
        if ep == secondary && matches!(update, WindowTopologyUpdate::Access(_)) {
            saw_access = true;
        }
    }
    assert!(
        saw_access,
        "secondary slot poll must poll AccessMonitor and tag updates with its endpoint"
    );

    // Flagging agent_status_republish on a secondary slot must republish Explorer
    // invalidation + AgentStatus on the very next poll even without topology changes.
    registry
        .slots
        .get_mut(&secondary)
        .unwrap()
        .state
        .agent_status_republish = true;
    assert!(
        registry
            .poll_secondary_slots(&config, &cache, &updates)
            .await
    );
    let barrier2 = DojoId::new();
    first_tx
        .send(WindowTopologyUpdate::RemoveTab {
            dojo_id: barrier2,
            acknowledged: tokio::sync::oneshot::channel().0,
        })
        .await
        .unwrap();
    let mut republished_explorer = false;
    loop {
        let (ep, update) = front.recv().await.unwrap().from_stream(&primary);
        if ep == secondary
            && matches!(
                update,
                WindowTopologyUpdate::RemoveTab { dojo_id, .. } if dojo_id == barrier2
            )
        {
            break;
        }
        if ep == secondary && matches!(update, WindowTopologyUpdate::LairExplorerInvalidated) {
            republished_explorer = true;
        }
    }
    assert!(
        republished_explorer,
        "secondary slot must republish LairExplorerInvalidated"
    );
    assert!(
        !registry
            .slots
            .get(&secondary)
            .unwrap()
            .state
            .agent_status_republish,
        "secondary slot must consume agent_status_republish"
    );

    registry.shutdown(false, &config).await;
}
