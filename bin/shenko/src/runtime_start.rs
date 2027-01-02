//! Composed live startup and subject/UI supervision for desktop and embedded hosts.
use std::{path::PathBuf, sync::Arc};

use anyhow::Result;
use shenko_identity::IdentityService;
use tracing::info;

use crate::{node_sync, runtime_channels, runtime_cognition, runtime_inference, runtime_publications, update_control, update_runtime};
use crate::runtime_bootstrap::{adopt_identity, bootstrap_genesis, create_data_directory_async};
use crate::runtime_consumers::{ReplicationMode, RuntimeConsumers};
use crate::runtime_lifecycle::{StoreErrorSink, spawn_runtime_hook_pump};
use crate::runtime_plugins::{install_native_definitions, install_native_ssh, spawn_media_services};

pub(crate) struct StartConfig {
    pub(crate) port: u16,
    pub(crate) pause_at_start: Option<shenko_types::ids::EntityId>,
    pub(crate) name: Option<String>,
    pub(crate) channels: runtime_channels::ChannelConfig,
    pub(crate) ssh_targets: Option<PathBuf>,
}

pub(crate) async fn start(
    supervisor: &shenko_kernel::Supervisor,
    identity_context: &cordis_core::Context,
    identity_service: &IdentityService,
    state: &mut crate::runtime_lifecycle::RuntimeState,
    data_dir: PathBuf,
    config: StartConfig,
) -> Result<()> {
    let StartConfig { port, pause_at_start, name, channels, ssh_targets } = config;
    let host_stop = state.host_stop.clone();
    if host_stop.is_stopping() { return host_stop.wait().await; }
    let _ = channels.napcat.configured_account()?;
    info!(
        data_dir=%data_dir.display(), port,
        name=name.as_deref().unwrap_or("(unnamed)"),
        "Shenko starting"
    );

    let bootstrap = shenko_seed::Bootstrap::new(shenko_seed::SeedConfig {
        data_dir: data_dir.clone(),
        agent_name: name.clone(),
        napcat_ws_url: channels.napcat.napcat.clone(),
        recovery_max_closure_attempts: shenko_seed::DEFAULT_RECOVERY_MAX_CLOSURE_ATTEMPTS,
    });
    bootstrap.validate_target()?;

    // 1. Open persistent store and prepare the actual WASI home.
    //    The store lives in the live slot the durable pointer names
    //    (`versions/<gen>/`); a data dir without any slot published
    //    yet is itself the live slot (first run).
    create_data_directory_async(&data_dir).await?;
    let live_slot = shenko_update::slots::resolve_live_slot(&data_dir)?
        .unwrap_or_else(|| data_dir.clone());
    let store = Arc::new(crate::runtime_bootstrap::open_installation_store(&data_dir)?);
    info!(
        sqlite=%store.capabilities.sqlite_version,
        wal=store.capabilities.wal_mode,
        fts5=store.capabilities.fts5_available,
        "store ready"
    );

    let installation_id = store.installation_id_for_home()?;
    let endpoints = shenko_ui::endpoints::Endpoints::open(
        Arc::clone(&store),
        installation_id,
        &data_dir,
    )?;
    let model_profile = match endpoints.settings().selected() {
        Some(row) => shenko_seed::ModelProfile { provider: Some(row.name.clone()), model: Some(row.model.clone()),
            configured: true, capacity: shenko_seed::ModelCapacity::Unprobed },
        None => shenko_seed::ModelProfile::from_env(),
    };
    // Prepare the protected installation control channel before home
    // setup, connectors, or subject work can publish runtime effects.
    // Claiming is not a prerequisite for ordinary conversation.
    if let Some(path) = shenko_ui::owner::prepare_owner_claim(
        &store,
        &data_dir,
        installation_id,
    )? {
        info!(control_file=%path.display(), "owner claim available through the private installation control file");
    }
    let owner_state = shenko_ui::owner::OwnerState {
        store: Arc::clone(&store),
        installation_id,
        data_dir: data_dir.clone(),
    };
    let prepared_home = bootstrap.prepare_with_recovery(installation_id, &store.cas)?;
    prepared_home.record_local_provisioning(&store)?;
    info!(manifest=%prepared_home.manifest_path.display(), "WASM home ready");
    for recovery in &prepared_home.recovered {
        tracing::warn!(%recovery, "completed home recovery");
    }
    for failure in &prepared_home.recovery_failures {
        tracing::warn!(kind=?failure.kind, checkpoint=?failure.checkpoint, detail=%failure.detail, "home recovery stage failed");
    }

    // 2. Bootstrap genesis if first run. The genesis
    // closure references the actual home manifest and guest artifact.
    let agent_id = bootstrap_genesis(
        &store,
        name.as_deref(),
        &prepared_home.manifest,
        &model_profile,
    )?;
    // kernel cordis-lifecycle and hook-graph failures journal
    // into the SAME subject store journal. Genesis is the earliest
    // truthful attach point — before it no branch exists, and the
    // kernel keeps its stderr+counter record instead of manufacturing
    // one.
    supervisor.attach_error_sink(Arc::new(StoreErrorSink {
        store: Arc::clone(&store),
        agent_id,
    }));
    // The wasi.exec handler keeps the mount closure and the data dir;
    // per-execution it reopens this installation's unit inventory so
    // installs made after startup are visible.
    let wasi_mounts = prepared_home.manifest.mounts.clone();
    // record_local_provisioning has validated this installation's ready home.
    // Capture the same closure once; Files never reparses host path authority.
    let file_mounts = Arc::new(shenko_ui::files::FileMounts::from_validated_startup(&wasi_mounts)?);
    drop(prepared_home);
    let identity = adopt_identity(&store, agent_id, name.as_deref(), identity_service)?;
    info!(
        revision = identity.revision,
        name = identity.display_name.as_deref().unwrap_or("(unnamed)"),
        naming = ?identity.naming,
        "identity ready"
    );
    // On a fresh local installation (not a replicated follower), install the
    // distribution's default pluggable cognition packs (e.g. `values-compass`)
    // through the ordinary plugin lifecycle. Previously disabled or removed
    // packs are never forced back on.
    #[cfg(feature = "compat-mcp")]
    if store.cognition_subject_origin(agent_id)?.is_none() {
        match crate::plugins::install_default_plugins(&data_dir, &store) {
            Ok(installed) if !installed.is_empty() => {
                info!(plugins = ?installed, "default plugin packs installed");
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(%error, "default plugin packs were not installed");
            }
        }
    }

    let runtime_instance = shenko_types::ids::EntityId::new();
    // The launch binds this process to the durable control
    // authority (the activation selector) before any subject step.
    let launch_receipt =
        shenko_seed::LaunchService::new(Arc::clone(&store), agent_id).resolve(
            &shenko_seed::LaunchRequest {
                launch_id: runtime_instance,
                installation_id,
                agent_id,
                slot_dir: live_slot.clone(),
                reason: "start".to_string(),
                read_only: false,
            },
        )?;
    info!(
        generation = %launch_receipt.generation.0,
        selector_revision = launch_receipt.selector_revision,
        selector_epoch = launch_receipt.selector_epoch,
        "launch bound to control authority"
    );
    // Deterministic recovery services remain available without an LLM.
    let cancel = tokio_util::sync::CancellationToken::new();
    let _runtime_cancel_on_exit = cancel.clone().drop_guard();
    let model_health = tokio::select! {
        _result = crate::runtime_model_health::initial_probe(
            &model_profile, Arc::clone(&store), &cancel, Some(&endpoints),
        ) => _result?,
        _result = host_stop.wait() => {
            _result?;
            cancel.cancel();
            return Ok(());
        },
    };
    state.model_health_monitor = Some(model_health.spawn_monitor(cancel.clone()));
    // Establish the actual branch before constructing any scoped
    // registry or dispatch consumer, including model-free services.
    let (primary_fence, authority_runtime) = match node_sync::establish_runtime(
        &data_dir, &store, &cancel, runtime_instance, &model_profile, model_health.eligibility(),
        host_stop.wait(),
    ).await? {
        node_sync::RuntimeSelection::Selected { fence, authority, heartbeat } => {
            state.authority_heartbeat = Some(heartbeat);
            (fence, authority)
        },
        node_sync::RuntimeSelection::Stopped => return Ok(()),
        node_sync::RuntimeSelection::RecoveryOnly { heartbeat, reason } => {
            state.authority_heartbeat = Some(heartbeat);
            return run_deterministic_ui(supervisor, state, DeterministicUi {
                port, store, data_dir, agent_id, runtime_instance, model_profile, endpoints,
                model_health, cancel, owner: owner_state, channels, reason, file_mounts,
            }).await;
        },
    };
    state.active_authority = Some(authority_runtime.clone());
    // Take over the selected writer before enabling its new-work gate. No
    // consumer exists yet and activation still validates the real Node stamp.
    authority_runtime.activate()?;
    authority_runtime.bind_model_health(Arc::clone(&model_health), runtime_instance);
    if let Some(request_id) = pause_at_start {
        let boundary = store.pause_subject_at_start(agent_id, request_id)?;
        state.startup_pause_applied = true;
        info!(%request_id, boundary=?boundary.boundary_at,
            "startup paused at a durable subject boundary; use runtime resume to continue");
    }
    let subject_inbox = Arc::new(shenko_subject::inbox::Inbox::new(1024));
    // Typed continuous-media services first: one durable revision
    // admission + the bound subject inbox event, plus the live runtime
    // behind the reserved slots (realtime sessions against configured
    // engine bindings in data_dir/media/providers.json, recording
    // capture with CAS closure, barge-in, speech playback and speaker
    // identification). They are published before the
    // native definitions that bind to them, and the /api/media routes
    // share the same instances. No engine configured stays honest: the
    // ingress path still admits external provider facts, and an engine
    // call reports a typed refusal.
    let media = spawn_media_services(
        supervisor,
        &store,
        &data_dir,
        agent_id,
        subject_inbox.sender(),
    )
    .await?;
    // Native finite children use the same Cordis root and persistent
    // ledger. Fixed native definitions retain their original handlers;
    // the finite model handler is installed with the shared broker below.
    let installed = install_native_definitions(
        supervisor,
        &store,
        &data_dir,
        wasi_mounts.clone(),
        &media,
    )
    .await?;
    let (installed_plugins, installed_wasi_watcher) = {
        let mut node = node_sync::open_node(&data_dir, &store)?;
        // A child can choose this Node only from a published profile.
        node.capability_profile()?;
        let node = Arc::new(parking_lot::Mutex::new(node));
        crate::plugin_root::watch_installed_wasi_plugins(
            supervisor,
            Arc::clone(&store),
            node,
            cancel.clone(),
        )
        .await?
    };
    state.installed_wasi_watcher = Some(installed_wasi_watcher);
    info!(
        count = installed_plugins.len(),
        "Node-authoritative WASI runtime plugins ready"
    );
    installed.playground_state.with_inbox(subject_inbox.sender());
    if let Some(path) = ssh_targets {
        let ssh_node = node_sync::open_node(&data_dir, &store)?;
        install_native_ssh(supervisor, Arc::clone(&store), ssh_node, agent_id, &path).await?;
    }
    // The runtime's own changes become hook events from now on: the
    // installation above and every later registration are observed
    // through the live graph, not through a startup snapshot.
    state.hook_pump = Some(spawn_runtime_hook_pump(supervisor, &cancel));
    let native_child = installed.native_child.clone();
    state.native_child = Some(Arc::clone(&native_child));
    let self_knowledge = installed.self_knowledge.clone();
    let handoff_participants = Arc::clone(&installed.handoff_participants);
    // Recovery belongs to the live runtime, never to capability discovery.
    installed.artifact_services.recover_on_boot()?;
    let _update_control = update_control::spawn_control(
        data_dir.clone(),
        Arc::clone(&store),
        Arc::clone(&handoff_participants),
        channels.start_environment(),
        cancel.clone(),
    )
    .await?;
    // Resident memory worker: accepted ≠ remembered.
    // It drains the durable memory intent queue and keeps the Git
    // text knowledge repository (data_dir/memory) in sync. The
    // repository is initialized here when the seed bootstrap has
    // not run yet (a copied data dir recovers the same way).
    let memory_knowledge = Arc::new(
        shenko_memory::GitKnowledgeStore::open(data_dir.join("memory"))?,
    );
    // The document-first memory surface publishes into the same managed
    // repository: ordinary subject file operations become candidates, and
    // the worker commits them through the durable intent chain. The legacy
    // entry projection stays as readable history.
    let memory_documents = Arc::new(
        shenko_memory::MemoryDocumentStore::open(
            Arc::clone(&store),
            Arc::clone(&memory_knowledge),
        )?,
    );
    let _memory_worker_plugin = supervisor
        .spawn(
            shenko_memory::MemoryWorkerPlugin,
            (
                agent_id,
                Arc::clone(&store),
                Some(Arc::clone(&memory_knowledge)),
                Some(Arc::clone(&memory_documents)),
            ),
        )
        .await?;
    let cognition = runtime_cognition::install(
        supervisor, &store, &data_dir, &native_child, &self_knowledge,
    ).await?;
    let consumer_cancel = &tokio_util::sync::CancellationToken::new();
    let _stop_consumers_on_exit = consumer_cancel.clone().drop_guard();

    let inference = runtime_inference::install(runtime_inference::InferenceInstall {
        supervisor,
        store: &store,
        data_dir: &data_dir,
        agent_id,
        subject_inbox: &subject_inbox,
        cognition: &cognition,
        installed: &installed,
        endpoints: &endpoints,
        cancel: &cancel,
        consumer_cancel,
        model_health: &model_health,
        authority: &authority_runtime,
        host_stop: &host_stop,
    })
    .await;
    let runtime_inference::InferenceServices {
        context_registry,
        broker_handle,
        capabilities,
        task: inference_task,
    } =
        match inference {
            Ok(Some(services)) => services,
            stopped => {
                cancel.cancel();
                return stopped.map(|_| ());
            }
        };
    // The hook graph is the runtime's own service: the subject and
    // every plugin resolve the same live registry, so a handler a
    // plugin registered is visible to the subject's next step.
    state.inference = Some(inference_task);
    let hook_registry = Arc::clone(&supervisor.hooks);
    // Outbound path: subject model output → UI timeline.
    let (outbox_tx, _outbox_rx) =
        tokio::sync::broadcast::channel::<shenko_subject::outbox::OutboxMessage>(64);
    let channel_services = runtime_channels::install(runtime_channels::ChannelInstall {
        supervisor, store: &store, data_dir: &data_dir, agent_id,
        subject_inbox: &subject_inbox, self_knowledge: Some(&self_knowledge),
        consumer_cancel, config: channels,
    }).await?;
    // Archive any historical pending inbox backlog from known external channel
    // adapters that are NOT wired in this runtime before the subject loop
    // selects its first inbox page. Originals remain intact and read-only.
    {
        let archive_store = Arc::clone(&store);
        let wired_sources = channel_services.wired_sources().clone();
        tokio::task::spawn_blocking(move || {
            runtime_channels::restore_wired_channel_inbox(&archive_store, agent_id, &wired_sources)?;
            runtime_channels::archive_unwired_channel_inbox(&archive_store, agent_id, &wired_sources)
        })
        .await
        .map_err(|error| anyhow::anyhow!("unwired channel inbox archival task failed: {error}"))??;
    }

    // Last among the definitions, so that a plugin cannot take a name that
    // Shenko registers itself.
    let lenses: Option<Arc<dyn shenko_types::lens::PluginLenses>>;
    #[cfg(not(feature = "compat-mcp"))]
    {
        lenses = None;
    }
    #[cfg(feature = "compat-mcp")]
    {
        let node = Arc::new(parking_lot::Mutex::new(node_sync::open_node(&data_dir, &store)?));
        let (runtime, children) = (Arc::clone(&supervisor.runtime), Arc::clone(&native_child));
        let (knowledge, cognition_view) = (Arc::clone(&self_knowledge), Arc::clone(&cognition));
        let senses = Arc::new(shenko_compat_mcp::plugin_host::RunningPlugins::default());
        channel_services.registry.senses().connect(senses.clone());
        lenses = Some(senses.clone());
        let reconciler = shenko_compat_mcp::plugin_host::PluginReconciler::new();
        let refresh_knowledge: Arc<dyn Fn() + Send + Sync> = Arc::new({
            let (knowledge, cognition_view) = (Arc::clone(&knowledge), Arc::clone(&cognition_view));
            let (children, runtime) = (Arc::clone(&children), Arc::clone(&runtime));
            let (plugins, plugin_files) = (Arc::clone(&node), data_dir.clone());
            move || match runtime_cognition::install_from_plugins(&cognition_view, &plugins, &plugin_files)
                .and_then(|()| cognition_view.units())
            {
                Ok(units) => {
                    knowledge.install_runtime_capabilities(&children.installed_definitions(), &units);
                    knowledge.install_agent_capabilities(&runtime.agent_capabilities());
                }
                Err(error) => tracing::error!(%error, "could not refresh the capability view after a plugin change"),
            }
        });
        let _plugin_manage = supervisor
            .spawn(
                shenko_compat_mcp::plugin_manage::PluginManagePlugin,
                shenko_compat_mcp::plugin_manage::PluginManageConfig {
                    store: Arc::clone(&store),
                    node: Arc::clone(&node),
                    data_dir: data_dir.clone(),
                    reconciler: reconciler.clone(),
                    cognition: Some(Arc::clone(&cognition)),
                    on_cognition_changed: Some(Arc::clone(&refresh_knowledge)),
                },
            )
            .await?;
        refresh_knowledge();
        state.plugin_watcher = Some(
            shenko_compat_mcp::plugin_host::watch_plugins_with_reconciler(
                supervisor,
                Arc::clone(&store),
                node,
                &data_dir,
                cancel.clone(),
                shenko_compat_mcp::plugin_host::PluginHostHandles { senses, reconciler },
                move || refresh_knowledge(),
            )
            .await?,
        );
    }

    // Built after any connector-scoped handler install so the sealed
    // tool contract advertises exactly the installed definitions.
    // The provider stream: a durable journal for the stream itself
    // and the reader surface the WebUI watches. The subject keeps the
    // ordinary path when no journal is wired, and the UI then
    // honestly reports that streaming is unavailable.
    let stream_sink = shenko_ui::stream::StreamSink::new(
        Arc::clone(&store),
        agent_id,
        256,
    );
    let stream_journal = Arc::new(shenko_subject::SubjectStreamJournal::new(
        Arc::clone(&store),
        agent_id,
    ));
    let stream_public: Arc<dyn shenko_broker::stream::PublicStreamSink> = Arc::new(
        shenko_ui::stream::UiPublicStreamSink::new(Arc::clone(&stream_sink)),
    );
    // Incarnations reopen from durable facts; their failure does not own the
    // ingress, native-worker or UI lifetimes.
    let subject_broker = broker_handle.clone();
    let make_subject = {
        let preparation_stop = host_stop.preparation_stop.clone();
        let store = Arc::clone(&store);
        let inbox = Arc::clone(&subject_inbox);
        let identity_context = identity_context.clone();
        let channel_registry = channel_services.registry.clone();
        let capabilities = capabilities.clone();
        let outbox_tx = outbox_tx.clone();
        let require_output_end = std::env::var("SHENKO_SUBJECT_REQUIRE_OUTPUT_END").as_deref() == Ok("1");
        move || Ok(shenko_subject::loop_runner::SubjectLoopState::new(
            agent_id, Arc::clone(&inbox), Arc::clone(&store),
            identity_context.clone(), channel_registry.clone(),
        )?
        .with_preparation_stop(preparation_stop.clone())
        .with_output_end_required(require_output_end)
        .with_broker(subject_broker.clone())
        .with_model_capabilities(capabilities.clone())
        .with_cognition_projection(Arc::clone(&cognition))
        .with_hooks(Arc::clone(&hook_registry))
        .with_outbox(outbox_tx.clone())
        .with_stream_sinks(stream_journal.clone(), Some(stream_public.clone())))
    };
    let reserved_output_tokens = shenko_subject::loop_runner::DEFAULT_MAX_OUTPUT_TOKENS;

    // Connector/ACK storage failures also stop admission in the subject.
    let connector_failure = cancel.clone();
    let connector_stop = consumer_cancel.clone();
    tokio::spawn(async move { connector_stop.cancelled().await; connector_failure.cancel(); });
    let Some(consumers) = RuntimeConsumers::start_replication(
        state, &store, &data_dir, &cancel, ReplicationMode::Selected { consumer_cancel }, runtime_instance, agent_id,
    )? else {
        host_stop.wait().await?;
        authority_runtime.request_shutdown();
        return Ok(());
    };

    // The configuration service installed with the native definitions:
    // discover/read/preview/apply over the durable config tables, the
    // very same instance the subject's `config.manage` tool drives.
    // Namespaces register their handlers on this service; without a
    // handler a namespace is not advertised.
    let config_service = Arc::clone(&installed.config_service);

    let ui_store = store.read_view();
    let ui_memory_documents = Arc::new(
        shenko_memory::MemoryDocumentStore::open(Arc::clone(&ui_store), memory_knowledge)?,
    );
    config_service.register_cognitive_documents(Arc::new(
        crate::cognitive_documents::StoreGitCognitiveDocumentViewProvider {
            documents: ui_memory_documents,
            store: ui_store,
        },
    ));

    // 7. Start WebUI
    let ui = shenko_ui::server::UiServer::new(port)
        .with_native(Arc::clone(&native_child))
        .with_inbox(subject_inbox.sender())
        .with_outbox(outbox_tx)
        .with_stream_sink(Arc::clone(&stream_sink))
        .with_capacity(broker_handle.clone())
        .with_store(Arc::clone(&store))
        .with_media_ingress(Arc::clone(&media.ingress))
        .with_media_runtime(Arc::clone(&media.runtime))
        .with_context(Arc::clone(&context_registry), capabilities, reserved_output_tokens)
        .with_data_dir(data_dir.clone())
        .with_file_mounts(file_mounts)
        .with_lenses(lenses)
        .with_file_peers(file_peers(&data_dir).ok())
        .with_owner(owner_state)
        .with_endpoints(endpoints)
        .with_config(config_service)
        .with_artifact_services(Arc::clone(&installed.artifact_services))
        .with_playground_state(Arc::clone(&installed.playground_state))
        .with_inference_status(model_profile.model.clone(), model_profile.configured);
    println!("Shenko UI: http://{}", ui.bind);
    println!("  Subject task: supervised (durable boundary pause may be active)");
    println!(
        "  Inference: {} (configured; probe/capability evidence separate)",
        model_profile.model.as_deref().unwrap_or("not_connected")
    );

    // Supervise the actual subject task, including panics. Stop claiming
    // availability before waiting for the current durable boundary.
    let live = ui.ws_state().live;
    // Poll the same listener throughout startup recovery and live operation.
    // A stop must join any in-flight blocking recovery before releasing Store.
    let ui = ui.run();
    tokio::pin!(ui);
    let mut gate = crate::runtime_subject::ModelGate::new(model_health, runtime_instance);
    if !await_dispatcher_preparation(
        &host_stop, &cancel, consumer_cancel, &authority_runtime, &store, &mut ui,
        RuntimeConsumers::prepare(&store, &native_child, agent_id, &live, &mut gate, &cancel),
    ).await? {
        return Ok(());
    }
    if !consumers.start_dispatcher(&store, &native_child, agent_id,
        model_profile.configured.then(|| subject_inbox.sender()), crate::runtime_consumers::ConsumerControl {
            runtime: &cancel, host: &host_stop, gate: &gate,
        }) {
        host_stop.wait().await?;
        authority_runtime.request_shutdown();
        return Ok(());
    };
    let publication_consumer = runtime_publications::spawn(
        &channel_services.registry, &store, agent_id, data_dir.join("home"), consumer_cancel, &cancel, &gate,
    );
    let subject_live = Arc::clone(&live);
    let subject_stop = cancel.child_token();
    let cancel_subject = subject_stop.clone();
    let subject_store = Arc::clone(&store);
    let subject_driver = update_runtime::SubjectDriver::new(Arc::clone(&handoff_participants));
    let mut subject_task = host_stop.start_if_running(|| {
        let task = tokio::spawn(async move {
            let _subject_driver = subject_driver;
            crate::runtime_subject::supervise(make_subject, subject_store, agent_id,
                context_registry, subject_live, cancel_subject, gate).await
        });
        // The host stop latch and this ownership transfer share one admission
        // boundary. A stop during installation cannot certify prior recovery.
        state.incarnation_started = true;
        if let Ok(value) = std::env::var("SHENKO_SHUTDOWN_GC_MIN_STEPS") {
            match value.parse::<u64>() {
                Ok(0) => {}
                Ok(minimum) => state.shutdown_gc = Some((Arc::clone(&store), minimum)),
                Err(error) => tracing::warn!(%error, "invalid SHENKO_SHUTDOWN_GC_MIN_STEPS, skipping GC"),
            }
        }
        task
    });
    let started = subject_task.is_some();
    if started { spawn_object_upkeep(&store, &cancel); }
    let observation = if started {
        info!("subject loop started");
        node_sync::observe(&data_dir, &store, runtime_instance, primary_fence.as_ref())
    } else { Ok(()) };
    let mut subject_finished = false;
    let mut graceful = false;
    let runtime_result: Result<()> = if observation.is_err() { observation } else { tokio::select! {
        _result = async {
            match &mut subject_task {
                Some(task) => task.await,
                None => std::future::pending().await,
            }
        } => {
            subject_finished = true;
            match _result {
                Ok(Err(error)) => Err(error.into()),
                Err(error) => Err(error.into()),
                Ok(Ok(())) => Err(anyhow::anyhow!("subject stopped unexpectedly")),
            }
        }
        _result = &mut ui, if started => _result,
        _result = host_stop.wait() => {
            match _result {
                Ok(()) => {
                    graceful = !cancel.is_cancelled() && !consumer_cancel.is_cancelled();
                    Ok(())
                }
                Err(error) => Err(error),
            }
        }
        _ = cancel.cancelled() => {
            // 真实的重建原因由 finish_result 在所有写入者退出后统一上报。
            if authority_runtime.recovery_required().is_some() { Ok(()) }
            else { Err(anyhow::anyhow!("runtime stopped after connector failure; reopen for recovery")) }
        },
    } };
    live.set_wired(false);
    // 先停止主体发起新工作，最后一批已提交消息仍用原写者和原渠道结算。
    subject_stop.cancel();
    if let Some(inference) = &state.inference { inference.request_stop(); }
    let drained = publication_consumer.stop(graceful.then_some(std::time::Duration::from_secs(3))).await;
    if graceful { authority_runtime.request_shutdown(); }
    let runtime_result = crate::runtime_host::with_cleanup(runtime_result, drained, "publication settlement");
    // Signal expected delivery shutdown before closing the receiver.
    // Durable consumers retain their separate settlement lifetime.
    cancel.cancel();
    native_child.request_stop();
    subject_inbox.close().await;
    let result = if !subject_finished && let Some(mut subject_task) = subject_task {
        // The loop leaves its wait without abandoning the broker's receipt.
        // A slow local hook/worker remains owned: timeout is only diagnostic.
        let joined = match tokio::time::timeout(std::time::Duration::from_secs(15), &mut subject_task)
            .await
        {
            Ok(joined) => joined,
            Err(_) => {
                consumer_cancel.cancel();
                match store.load_subject(agent_id) {
                    Ok((_, step)) => tracing::warn!(step_id=%step.step_id, state=?step.state, request_id=?step.active_request_id,
                        "subject shutdown still pending after 15s; retaining actual worker ownership; remote outcome is not proven stopped"),
                    Err(error) => tracing::warn!(%error,
                        "subject shutdown still pending after 15s and durable state could not be read; retaining actual worker ownership"),
                }
                subject_task.await
            }
        };
        let settled = match joined {
            Ok(Err(error)) if shenko_store::authority::is_authority_stop(&error, store.capabilities().incarnation) => {
                tracing::warn!(%error, "subject stopped at authority fence; durable step retained for recovery");
                Ok(())
            }
            other => other.map_err(anyhow::Error::from).and_then(|result| result.map_err(anyhow::Error::from)),
        };
        crate::runtime_host::with_cleanup(runtime_result, settled, "subject settlement")
    } else { runtime_result };
    // S1 has settled or left a durable unresolved step. Do not drop the
    // consumers first. Their unfinished work remains queryable on reopen.
    result?;
    info!("subject settled; joining durable consumers and runtime services");
    Ok(())
}

/// 只有准备成功才能继续启动。其余分支都要等原来的阻塞任务退出。
pub(crate) async fn await_dispatcher_preparation(
    host: &crate::runtime_host::HostStop,
    cancel: &tokio_util::sync::CancellationToken,
    consumer_cancel: &tokio_util::sync::CancellationToken,
    authority: &crate::runtime_authority::RuntimeAuthority,
    store: &shenko_store::Store,
    ui: impl Future<Output = Result<()>>,
    prepare: impl Future<Output = Result<()>>,
) -> Result<bool> {
    const CANCELLED: &str = "runtime stopped during dispatcher recovery";
    enum Stop {
        Host,
        Cancelled,
        Other(Result<()>),
    }
    let cancelled = || cancel.is_cancelled() || consumer_cancel.is_cancelled();
    tokio::pin!(prepare);
    let stop = tokio::select! { biased;
        _stopped = host.wait() => match _stopped {
            Ok(()) if cancelled() => Stop::Cancelled,
            Ok(()) => {
                authority.request_shutdown();
                Stop::Host
            }
            Err(error) => Stop::Other(Err(error)),
        },
        _ = consumer_cancel.cancelled() => Stop::Cancelled,
        _ = cancel.cancelled() => Stop::Cancelled,
        _result = ui => Stop::Other(_result),
        _result = &mut prepare => {
            _result?;
            anyhow::ensure!(!cancelled(), CANCELLED);
            return Ok(true);
        }
    };
    cancel.cancel();
    let joined = prepare.await;
    // 此处只关闭了运行时。正常的消费者清理在返回后才开始，ACK 故障可能还未转发。
    let failed = matches!(stop, Stop::Cancelled) || consumer_cancel.is_cancelled();
    let (result, joined) = match (stop, joined) {
        (Stop::Other(Err(error)), joined) => (Err(error), joined),
        // 保留可供 finish_result 判型的存储错误，避免把它降为取消错误的附加文本。
        (_, Err(error)) if failed && crate::runtime_authority::has_storage_failure(&error) => {
            return Err(error.context(CANCELLED));
        }
        (_, joined) if failed => (Err(anyhow::anyhow!(CANCELLED)), joined),
        // 只接受最外层的本写者关闭。穿透上下文会吞掉同时发生的清理或恢复失败。
        (Stop::Host, Err(error)) if error.chain().next()
            .and_then(|cause| cause.downcast_ref::<shenko_types::error::ShenkoError>())
            .is_some_and(|e| e.is_runtime_admission_closed_for(store.capabilities().incarnation)) => {
            return Ok(false);
        }
        (_, joined) => (Ok(()), joined),
    };
    crate::runtime_host::with_cleanup(result, joined, "dispatcher preparation")?;
    Ok(false)
}

/// Keep durable ingress, configuration and diagnostics available without
/// claiming a thinking primary. No dispatcher or model request is started.
struct DeterministicUi {
    port: u16,
    store: Arc<shenko_store::Store>,
    data_dir: PathBuf,
    agent_id: shenko_types::ids::EntityId,
    runtime_instance: shenko_types::ids::EntityId,
    model_profile: shenko_seed::ModelProfile,
    endpoints: Arc<shenko_ui::endpoints::Endpoints>,
    model_health: Arc<crate::runtime_model_health::RuntimeModelHealth>,
    cancel: tokio_util::sync::CancellationToken,
    owner: shenko_ui::owner::OwnerState,
    channels: runtime_channels::ChannelConfig,
    reason: String,
    file_mounts: Arc<shenko_ui::files::FileMounts>,
}

async fn run_deterministic_ui(
    supervisor: &shenko_kernel::Supervisor, state: &mut crate::runtime_lifecycle::RuntimeState,
    input: DeterministicUi,
) -> Result<()> {
    let DeterministicUi { port, store, data_dir, agent_id, runtime_instance,
        model_profile, model_health, endpoints, cancel, owner, channels, reason, file_mounts } = input;
    let subject_inbox = Arc::new(shenko_subject::inbox::Inbox::new(1024));
    // Channel-owned native definitions use the ordinary lifecycle registry;
    // absence of a dispatch consumer prevents new effect execution here.
    let _native = supervisor.spawn(shenko_subject::NativeChildPlugin,
        (Arc::clone(&store), shenko_types::ids::RuntimeGeneration::default())).await?;
    let _channels = runtime_channels::install(runtime_channels::ChannelInstall {
        supervisor, store: &store, data_dir: &data_dir, agent_id,
        subject_inbox: &subject_inbox, self_knowledge: None,
        consumer_cancel: &cancel, config: channels,
    }).await?;
    let Some(_) = RuntimeConsumers::start_replication(
        state, &store, &data_dir, &cancel, ReplicationMode::RecoveryOnly, runtime_instance, agent_id,
    )? else {
        return state.host_stop.wait().await;
    };
    let host_stop = &state.host_stop;
    let config = Arc::new(shenko_ui::config_service::ConfigService::new(Arc::clone(&store)));
    config.register(endpoints.clone());
    crate::policy_config::register_bootstrap_cognition_namespace(&config, &store, &data_dir);
    let ui = shenko_ui::server::UiServer::new(port)
        .with_inbox(subject_inbox.sender())
        .with_store(store)
        .with_config(config)
        .with_endpoints(endpoints)
        .with_file_mounts(file_mounts)
        .with_file_peers(file_peers(&data_dir).ok())
        .with_data_dir(data_dir)
        .with_owner(owner)
        .with_inference_status(model_profile.model, model_profile.configured);
    let live = ui.ws_state().live;
    let initial_blocked = if !model_profile.configured {
        let mut blocked = shenko_ui::ws::SubjectBlockedState::new(
            "model_unconfigured",
            "warning",
            "还没配置可用模型，暂时没法回复；新消息会先收好，配好模型就能开始。",
        );
        blocked.auto_resume = false;
        blocked
    } else if let Some(facts) = model_health.refusal(runtime_instance) {
        crate::runtime_subject::model_blocked_state(&facts, None, None, None, None, None)
    } else {
        shenko_ui::ws::SubjectBlockedState::new(
            "model_unavailable",
            "warning",
            "还没确认当前模型可用，暂时没法回复；新消息照常收着，确认可用后会自动接着处理。",
        )
    };
    tracing::info!(%reason, kind = %initial_blocked.kind, "starting recovery-only UI");
    live.set_subject_blocked_state(Some(initial_blocked));
    println!("Shenko UI: http://{}", ui.bind);
    println!("  Subject: capacity blocked; durable input and recovery remain available");
    let restored = async {
        loop {
            if let Some(evidence) = model_health.restoration_evidence(runtime_instance)
                && host_stop.claim_restoration(evidence)
            { break; }
            if model_profile.configured
                && let Some(facts) = model_health.refusal(runtime_instance)
            {
                live.set_subject_blocked_state(Some(
                    crate::runtime_subject::model_blocked_state(&facts, None, None, None, None, None),
                ));
            }
            model_health.wait_for_change().await;
        }
    };
    // Recovery-only ingress does not prove a previous primary failure has
    // recovered. Only the subject's actual admission above clears that error.
    let started = host_stop.start_if_running(|| ()).is_some();
    let result = tokio::select! {
        _result = ui.run(), if started => _result,
        _ = cancel.cancelled() => Err(anyhow::anyhow!("deterministic recovery stopped; retained inputs require recovery")),
        _ = restored, if started && model_profile.configured => Err(crate::runtime_authority::AuthorityRecoveryRequired(
            "new actual model evidence permits primary selection".into()).into()),
        _result = host_stop.wait() => _result,
    };
    cancel.cancel();
    live.set_wired(false);
    subject_inbox.close().await;
    result
}

/// The nodes this node syncs with, read without taking the node's writer
/// role, for the file view. An installation with no node database has none.
fn file_peers(data_dir: &std::path::Path) -> Result<Vec<shenko_ui::files::FilePeer>> {
    let Some(node) = shenko_node::Node::open_inspect(&data_dir.join("node"))? else {
        return Ok(Vec::new());
    };
    Ok(node.sync_peers()?
        .into_iter()
        .map(|state| shenko_ui::files::FilePeer {
            node_id: state.peer.node_id.to_string(),
            ssh_target: state.peer.ssh_target,
            workspaces: state.peer.workspaces,
            remote_data_dir: state.peer.remote_data_dir,
            confirmed_at: state.confirmation.map(|confirmation| confirmation.confirmed_at.to_rfc3339()),
            failure: state.failure.map(|failure| failure.reason),
        })
        .collect())
}

/// Once the subject is running, read the history that its first results need,
/// then convert objects left by older versions. The task stops with the runtime
/// and resumes at the next start.
fn spawn_object_upkeep(store: &Arc<shenko_store::store::Store>, cancel: &tokio_util::sync::CancellationToken) {
    let store = Arc::clone(store);
    let cancel = cancel.clone();
    tokio::spawn(async move {
        let warmed = tokio::task::spawn_blocking({
            let (store, cancel) = (Arc::clone(&store), cancel.clone());
            move || store.warm_native_history(&|| cancel.is_cancelled())
        }).await;
        match warmed {
            Ok(Ok(checked)) => tracing::debug!(checked, "native history read ahead"),
            Ok(Err(error)) => info!(%error, "native history not read ahead; the first result reads it"),
            Err(error) => tracing::warn!(%error, "native history task failed"),
        }
        tokio::select! {
            () = cancel.cancelled() => return,
            () = tokio::time::sleep(std::time::Duration::from_secs(120)) => {}
        }
        match tokio::task::spawn_blocking(move || store.convert_stored_objects(&|| cancel.is_cancelled())).await {
            Ok(Ok(None)) => {}
            Ok(Ok(Some(report))) => info!(?report, "stored objects converted"),
            Ok(Err(error)) => tracing::warn!(%error, "stored object conversion stopped; it resumes at the next start"),
            Err(error) => tracing::warn!(%error, "stored object conversion task failed"),
        }
    });
}

#[cfg(test)]
#[tokio::test]
async fn deterministic_replication_records_only_admitted_roles() -> Result<()> {
    use shenko_node::NodeRole;
    use shenko_types::ids::EntityId;

    let dir = std::env::temp_dir().join(format!("shenko-recovery-roles-{}", EntityId::new()));
    std::fs::create_dir(&dir)?;
    let store = Arc::new(shenko_store::Store::open(dir.join("shenko.db"), dir.join("cas"))?);
    let mut host = crate::runtime_host::RuntimeHost::new(false)?;
    let cancel = tokio_util::sync::CancellationToken::new();
    let agent = EntityId::new();
    let admitted = EntityId::new();
    node_sync::observe_follower(&dir, &store, EntityId::new(), "waiting for authority")?;
    let mut state = crate::runtime_lifecycle::RuntimeState { host_stop: host.stop.clone(), ..Default::default() };
    RuntimeConsumers::start_replication(
        &mut state, &store, &dir, &cancel, ReplicationMode::RecoveryOnly, admitted, agent,
    )?.ok_or_else(|| anyhow::anyhow!("recovery worker refused before stop"))?;
    state.consumers.take().unwrap().stop(Ok(())).await?;
    assert_eq!(Arc::strong_count(&store), 1);
    let status = node_sync::open_node(&dir, &store)?.role_status()?;
    let observed = &status["last_runtime_observation"];
    assert_eq!(observed["runtime_instance_id"], serde_json::json!(admitted));
    assert_eq!(observed["subject_id"], serde_json::json!(agent));
    assert_eq!(observed["roles"], serde_json::json!([NodeRole::Replica, NodeRole::Recovery]));

    let evidence = shenko_types::object::Digest::blake3(b"restored");
    assert!(host.stop.claim_restoration(evidence.clone()));
    assert!(!state.host_stop.claim_restoration(evidence));
    assert!(state.host_stop.claim_restoration(shenko_types::object::Digest::blake3(b"renewed")));
    host.stop.request();
    assert!(!host.stop.claim_restoration(shenko_types::object::Digest::blake3(b"late")));
    let refused = RuntimeConsumers::start_replication(
        &mut state, &store, &dir, &tokio_util::sync::CancellationToken::new(),
        ReplicationMode::RecoveryOnly, EntityId::new(), agent,
    )?;
    assert!(refused.is_none());
    assert!(state.consumers.is_none());
    host.finish(Ok(()))?;
    assert_eq!(node_sync::open_node(&dir, &store)?.role_status()?["last_runtime_observation"], *observed);
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[cfg(test)]
mod file_peer_tests {
    #[test]
    fn unknown_peer_inventory_is_distinct_from_no_installation() -> anyhow::Result<()> {
        let root = std::env::temp_dir().join(format!("shenko-file-peers-{}", shenko_types::ids::EntityId::new()));
        std::fs::create_dir_all(root.join("node"))?;
        let absent = super::file_peers(&root);
        std::fs::write(root.join("node/node.sqlite3"), b"invalid node database")?;
        let unavailable = super::file_peers(&root);
        std::fs::remove_dir_all(root)?;
        assert!(absent?.is_empty());
        assert!(unavailable.is_err());
        Ok(())
    }
}
