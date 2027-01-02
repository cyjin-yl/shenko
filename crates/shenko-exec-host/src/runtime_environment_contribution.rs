//! Pluggable host runtime-environment perception contribution
//! (`perception.runtime-environment`).
//!
//! Reads the live observation cached on `CognitionCatalog` for the enabled
//! `perception.runtime-environment` unit and publishes it to
//! `ContributionRegistry` as an expiring transient reminder on the subject's
//! active branch. Disabling, uninstalling, or replacing the unit in the Node
//! authority immediately withdraws or updates the contribution without
//! coupling `shenko-subject` to any concrete plugin or deployment hostname.

use std::{borrow::Cow, convert::Infallible, sync::Arc, time::Duration};

use cordis_core::{Context, InjectSpec, Plugin, Service};
use parking_lot::Mutex;
use shenko_awareness_core::{
    CognitionCatalog, PerceptionBinding, PerceptionStatus, RUNTIME_ENVIRONMENT,
    runtime_environment_contribution_text,
};
use shenko_context_policy::contribution::{ContributionPayload, scope_wide};
use shenko_context_policy::{
    ContributionError, ContributionProvider, ContributionRegistry, ContributionScope,
};
use shenko_node::UnitKind;
use shenko_store::Store;
use shenko_types::ids::EntityId;
use shenko_types::plugin_runtime::{
    ContextContribution, ContributionKind, ContributionLifetime, ContributionSlot,
    ContributionSource,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// How often the watcher checks for Node/observation/branch changes.
/// Matches `INSTALLATION_REFRESH` (5s) to avoid unnecessary Node/Store lock
/// contention during steady-state operation while still refreshing well within
/// `KEEPALIVE_MS` / `TTL_MS`.
const POLL_INTERVAL: Duration = Duration::from_secs(5);
/// Keepalive republish cadence before TTL expires.
const KEEPALIVE_MS: i64 = 25_000;
/// Contribution lifetime; expires cleanly if the producer stops.
const TTL_MS: i64 = 60_000;

fn plugin_id() -> EntityId {
    EntityId(uuid::Uuid::from_u128(
        0x9c4e7a12_3d81_4f6b_95a2_71e0c4b8f329,
    ))
}

pub struct RuntimeEnvironmentContributionProvider {
    store: Arc<Store>,
    catalog: Arc<CognitionCatalog>,
}

impl RuntimeEnvironmentContributionProvider {
    pub fn new(store: Arc<Store>, catalog: Arc<CognitionCatalog>) -> Self {
        Self { store, catalog }
    }

    fn current_observation(&self) -> Result<Option<(String, String)>, ContributionError> {
        let provider_error = |reason: String| ContributionError::Provider {
            provider: RUNTIME_ENVIRONMENT.into(),
            reason,
        };
        let installed = self
            .catalog
            .node()
            .lock()
            .installed_unit_fact(RUNTIME_ENVIRONMENT)
            .map_err(|error| provider_error(format!("{error:#}")))?;
        let Some(unit) = installed
            .filter(|fact| fact.enabled && fact.kind == UnitKind::Perception)
        else {
            return Ok(None);
        };
        let binding = PerceptionBinding::of(&unit);
        match self.catalog.perception().cached(&binding) {
            PerceptionStatus::Observed { fact } => {
                let revision_key = format!(
                    "{}:{}",
                    fact.binding.revision,
                    fact.evidence_digest
                        .as_deref()
                        .unwrap_or(&fact.observed_at)
                );
                Ok(Some((
                    revision_key,
                    runtime_environment_contribution_text(&fact.summary),
                )))
            }
            PerceptionStatus::Unknown { .. } | PerceptionStatus::Unavailable { .. } => Ok(None),
        }
    }
}

impl ContributionProvider for RuntimeEnvironmentContributionProvider {
    fn manifest(&self) -> ContributionSource {
        ContributionSource {
            plugin_id: plugin_id(),
            plugin_version: env!("CARGO_PKG_VERSION").into(),
            artifact_digest: None,
            kind: ContributionKind::Perception,
        }
    }

    fn prepare(
        &self,
        scope: &ContributionScope,
    ) -> Result<Vec<ContextContribution>, ContributionError> {
        let provider_error = |reason: String| ContributionError::Provider {
            provider: RUNTIME_ENVIRONMENT.into(),
            reason,
        };
        let Some((revision_key, text)) = self.current_observation()? else {
            return Ok(Vec::new());
        };
        let bytes =
            ContributionPayload::seal(&text).map_err(|error| provider_error(error.to_string()))?;
        let sealed = self
            .store
            .cas
            .seal_object(
                &bytes,
                "application/json",
                "context-contribution",
                "runtime-environment",
                1,
            )
            .map_err(|error| provider_error(error.to_string()))?;
        let tokens = u64::from(shenko_context_policy::policy::estimate_tokens(&text));
        let now_ms = chrono::Utc::now().timestamp_millis();
        Ok(vec![ContextContribution {
            key: RUNTIME_ENVIRONMENT.into(),
            slot: ContributionSlot::TransientReminder,
            source: self.manifest(),
            scope: scope.clone(),
            input_revision: format!("runtime-environment:{revision_key}"),
            lifetime: ContributionLifetime::ExpiresAtMillis {
                expires_at_ms: now_ms + TTL_MS,
            },
            required: false,
            budget_tokens: tokens,
            tokens,
            data: sealed.object,
            prepared_at_ms: now_ms,
        }])
    }
}

pub struct RuntimeEnvironmentContributionConfig {
    pub store: Arc<Store>,
    pub agent_id: EntityId,
    pub catalog: Arc<CognitionCatalog>,
}

#[derive(Default)]
struct RuntimeState {
    closed: bool,
    scope: Option<ContributionScope>,
    last_signature: Option<Option<String>>,
    last_published_ms: i64,
    worker: Option<JoinHandle<()>>,
}

pub struct RuntimeEnvironmentContributionRuntime {
    store: Arc<Store>,
    agent_id: EntityId,
    provider: Arc<RuntimeEnvironmentContributionProvider>,
    registry: Arc<ContributionRegistry>,
    registration: EntityId,
    stop: CancellationToken,
    state: Mutex<RuntimeState>,
}

impl Service for RuntimeEnvironmentContributionRuntime {
    const NAME: &'static str = "shenko/runtime-environment-contribution";
}

impl RuntimeEnvironmentContributionRuntime {
    fn publish_if_changed(&self, force: bool) -> anyhow::Result<()> {
        let mut state = self.state.lock();
        if state.closed {
            return Ok(());
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        let (head, _) = self.store.load_subject(self.agent_id)?;
        let scope = scope_wide(EntityId(head.branch_id.0));
        let current_signature = self
            .provider
            .current_observation()
            .map(|opt| opt.map(|(rev, _)| rev))
            .map_err(|error| anyhow::anyhow!("{error}"))?;
        let due_keepalive = current_signature.is_some()
            && now_ms.saturating_sub(state.last_published_ms) >= KEEPALIVE_MS;
        let changed = force
            || state.scope.as_ref() != Some(&scope)
            || state.last_signature.as_ref() != Some(&current_signature)
            || due_keepalive;
        if !changed {
            return Ok(());
        }
        if let Some(previous) = state.scope.as_ref().filter(|previous| **previous != scope) {
            let ticket = self
                .registry
                .begin_publication(self.registration, previous)?;
            self.registry.publish(ticket, Vec::new())?;
        }
        let ticket = self.registry.begin_publication(self.registration, &scope)?;
        let batch = self.provider.prepare(&scope)?;
        self.registry.publish(ticket, batch)?;
        state.scope = Some(scope);
        state.last_signature = Some(current_signature);
        state.last_published_ms = now_ms;
        Ok(())
    }

    async fn run(&self) {
        let mut tick = tokio::time::interval(POLL_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => return,
                _ = tick.tick() => {
                    if let Err(error) = self.publish_if_changed(false) {
                        tracing::debug!(
                            agent_id = %self.agent_id,
                            error = %format!("{error:#}"),
                            "runtime-environment contribution refresh skipped"
                        );
                    }
                }
            }
        }
    }

    async fn close(&self) {
        self.stop.cancel();
        let worker = {
            let mut state = self.state.lock();
            state.closed = true;
            state.worker.take()
        };
        if let Some(worker) = worker {
            let _ = worker.await;
        }
        self.registry.unregister(self.registration);
    }
}

pub struct RuntimeEnvironmentContributionPlugin;

impl Plugin for RuntimeEnvironmentContributionPlugin {
    type Config = RuntimeEnvironmentContributionConfig;
    type Input = RuntimeEnvironmentContributionConfig;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("shenko-runtime-environment")
    }

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(ContributionRegistry::NAME)
    }

    fn prepare(&self, config: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(config)
    }

    async fn apply(&self, ctx: Context, config: &Self::Input) -> Result<(), Self::ApplyError> {
        let registry = ctx
            .try_service::<ContributionRegistry>()
            .map_err(std::io::Error::other)?;
        let provider = Arc::new(RuntimeEnvironmentContributionProvider::new(
            Arc::clone(&config.store),
            Arc::clone(&config.catalog),
        ));
        let registration = registry.register(provider.clone());
        let runtime = Arc::new(RuntimeEnvironmentContributionRuntime {
            store: Arc::clone(&config.store),
            agent_id: config.agent_id,
            provider,
            registry: Arc::clone(&registry),
            registration,
            stop: CancellationToken::new(),
            state: Mutex::new(RuntimeState::default()),
        });
        let cleanup = Arc::clone(&runtime);
        if let Err(error) = ctx.effect(move || async move { cleanup.close().await }) {
            registry.unregister(registration);
            return Err(std::io::Error::other(error));
        }
        if let Err(error) = runtime.publish_if_changed(true) {
            tracing::debug!(
                error = %format!("{error:#}"),
                "runtime-environment contribution starts without an initial reading"
            );
        }
        let runner = Arc::clone(&runtime);
        let mut state = runtime.state.lock();
        if state.closed {
            return Err(std::io::Error::other(
                "runtime-environment contribution closed during setup",
            ));
        }
        state.worker = Some(tokio::spawn(async move { runner.run().await }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
    use shenko_awareness_core::{
        PerceptionSourceId, RuntimeEnvironmentSource, seed_packages,
    };
    use shenko_node::{Node, UNIT_SCHEMA, UnitDescriptor, UnitExport, UnitPackage, UnitRequest};
    use shenko_types::commit::CommitRef;
    use shenko_types::ids::{
        BranchId, ControllerEpoch, LedgerSeq, RecordRevision, RuntimeGeneration,
    };
    use shenko_types::object::Digest;
    use shenko_types::subject::{
        GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState,
    };
    use shenko_types::task::TaskRecord;

    struct TempRoot(std::path::PathBuf);
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn init_subject(store: &Store) -> SubjectBranchHead {
        let agent = EntityId::new();
        let ledger_id = store.ledger.ledger_id();
        let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
        let object = store
            .cas
            .seal_object(b"seed", "text/plain", "test", "raw", 1)
            .unwrap()
            .object;
        let first_id = EntityId::new();
        let genesis = SubjectGenesis {
            genesis_id: EntityId::new(),
            subject_id: agent,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: object.clone(),
            initial_profile_ref: object.clone(),
            home_manifest_ref: object.clone(),
            bootstrap_event_ref: object.clone(),
            created_commit: precommit,
        };
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id: agent,
            branch_id: BranchId::new(),
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration("fixture-gen".into()),
            genesis_ref: GenesisRef {
                ledger_id,
                genesis_id: genesis.genesis_id,
            },
            committed_step_no: 0,
            committed_step_id: None,
            committed_at: precommit,
            next_step_id: first_id,
            mode: SubjectMode::Active,
            mode_reason_ref: None,
            record_revision: RecordRevision(0),
        };
        let first = SubjectStep {
            step_id: first_id,
            branch_id: head.branch_id.clone(),
            step_no: 1,
            expected_parent_commit: precommit,
            controller_epoch: head.controller_epoch,
            software_generation: head.software_generation.clone(),
            state: SubjectStepState::Planned,
            input_plan_ref: None,
            context_revision: None,
            active_request_id: None,
            active_attempt_id: None,
            model_result_ref: None,
            model_outcome_ref: None,
            decision_ref: None,
            commit_ref: None,
            retry_reason_ref: None,
            record_revision: RecordRevision(0),
            created_by_step_id: None,
        };
        let root_task = TaskRecord::subject_root(head.subject_root_task_id, agent, object, precommit);
        store
            .initialize_genesis(&genesis, &head, &first, &root_task)
            .unwrap();
        head
    }

    fn install_fictional_microvm_plugin(node: &mut Node, root: &std::path::Path, enabled: bool) {
        let artifact = b"{\"id\":\"microvm\"}";
        let digest = Digest::blake3(artifact);
        let export = UnitExport {
            schema: UNIT_SCHEMA,
            root_unit_id: "plugin.microvm".into(),
            root_revision: Some("0.1.0".into()),
            root_artifact_digest: Some(digest.clone()),
            origin_node: None,
            enabled,
            packages: vec![UnitPackage {
                unit: UnitDescriptor {
                    unit_id: "plugin.microvm".into(),
                    kind: UnitKind::Code,
                    revision: "0.1.0".into(),
                    artifact_digest: digest,
                    provides: vec!["tool:microvm.status".into(), "tool:microvm.exec".into()],
                    dependencies: vec![],
                    config: serde_json::json!({}),
                    applicability: None,
                },
                artifact_base64: B64.encode(artifact),
                evidence: vec![],
                resolved_dependencies: None,
            }],
        };
        node.handle_unit_request(UnitRequest::Import {
            export,
            package_root: root.join("plugin-units").to_string_lossy().into_owned(),
            enable: Some(enabled),
        })
        .unwrap();
    }

    #[tokio::test]
    async fn runtime_environment_contribution_tracks_enable_disable_and_microvm_state() {
        let root = std::env::temp_dir().join(format!("shenko-runtime-env-{}", EntityId::new()));
        std::fs::create_dir_all(&root).unwrap();
        let _guard = TempRoot(root.clone());
        let store = Arc::new(Store::open(root.join("store.db"), root.join("cas")).unwrap());
        let head = init_subject(&store);
        let scope = scope_wide(EntityId(head.branch_id.0));

        let node = Arc::new(Mutex::new(Node::open(&root.join("node")).unwrap()));
        let catalog = Arc::new(CognitionCatalog::new(Arc::clone(&node)));
        let seed = seed_packages()
            .unwrap()
            .into_iter()
            .find(|pkg| pkg.unit_id == RUNTIME_ENVIRONMENT)
            .expect("runtime-environment seed shipped");
        catalog.install(&seed, &root.join("cognition")).unwrap();

        let fact = node
            .lock()
            .installed_unit_fact(RUNTIME_ENVIRONMENT)
            .unwrap()
            .unwrap();
        let binding = PerceptionBinding::of(&fact);
        let source = Arc::new(
            RuntimeEnvironmentSource::with_host_identity(
                Arc::clone(&node),
                binding.clone(),
                Some("fictional-host-07".into()),
                Some("edge-quartz-7".into()),
            )
            .unwrap(),
        );
        catalog
            .perception()
            .bind_source(binding.clone(), PerceptionSourceId::builtin(), source)
            .unwrap();
        assert!(matches!(
            catalog.perception().observe(&binding),
            PerceptionStatus::Observed { .. }
        ));

        let registry = Arc::new(ContributionRegistry::new());
        let supervisor = shenko_kernel::Supervisor::new(RuntimeGeneration("env-test".into()));
        let _host = supervisor
            .spawn(shenko_context_policy::ContributionHost, Arc::clone(&registry))
            .await
            .unwrap();
        let handle = supervisor
            .spawn(
                RuntimeEnvironmentContributionPlugin,
                RuntimeEnvironmentContributionConfig {
                    store: Arc::clone(&store),
                    agent_id: head.agent_id,
                    catalog: Arc::clone(&catalog),
                },
            )
            .await
            .unwrap();

        // 1. Enabled without microvm plugin: host + alias + WASI sandbox present, microvm sentence absent.
        let plan = registry.collect(&scope, chrono::Utc::now().timestamp_millis());
        assert_eq!(plan.contributions.len(), 1);
        assert_eq!(plan.contributions[0].key, RUNTIME_ENVIRONMENT);
        let text = ContributionPayload::read(
            &store.cas.read_object(&plan.contributions[0].data.digest).unwrap(),
        )
        .unwrap();
        assert!(text.contains("[当前运行环境]"), "{text}");
        assert!(text.contains("fictional-host-07"), "{text}");
        assert!(text.contains("edge-quartz-7"), "{text}");
        assert!(text.contains("WASI /home"), "{text}");
        assert!(!text.contains("microvm.status"), "{text}");

        // 2. Enabling a microvm plugin updates the observed fact and contribution dynamically.
        install_fictional_microvm_plugin(&mut node.lock(), &root, true);
        assert!(matches!(
            catalog.perception().observe(&binding),
            PerceptionStatus::Observed { .. }
        ));
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                let plan = registry.collect(&scope, chrono::Utc::now().timestamp_millis());
                if let Some(item) = plan.contributions.first() {
                    let body = ContributionPayload::read(
                        &store.cas.read_object(&item.data.digest).unwrap(),
                    )
                    .unwrap();
                    if body.contains("microvm.status") && body.contains("guest VM") {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("microvm distinction should appear after plugin enable");

        // 3. Disabling perception.runtime-environment withdraws the contribution completely.
        node.lock()
            .handle_unit_request(UnitRequest::SetEnabled {
                unit_id: RUNTIME_ENVIRONMENT.into(),
                enabled: false,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(12), async {
            loop {
                let plan = registry.collect(&scope, chrono::Utc::now().timestamp_millis());
                if plan.contributions.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("disabling perception.runtime-environment must stop injection");

        handle.dispose().await.unwrap();
        supervisor.stop().await.unwrap();
    }
}
