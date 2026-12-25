//! Pluggable in-flight background task visibility as a Cordis `Plugin` /
//! `ContributionProvider` (`perception.inflight-tasks`).
//!
//! Surfaces currently active (non-terminal) background/delegated tasks
//! (`task_id`, `kind`, `state`, `elapsed`) as a transient context contribution
//! bound to the subject's active branch scope. Independently installable,
//! configurable, and disableable via Node installation units (K7/K8) without
//! coupling `shenko-subject` to any concrete plugin.

use std::{borrow::Cow, convert::Infallible, sync::Arc, time::Duration};

use cordis_core::{Context, InjectSpec, Plugin, Service};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_context_policy::contribution::{ContributionPayload, scope_wide};
use shenko_context_policy::{
    ContributionError, ContributionProvider, ContributionRegistry, ContributionScope,
};
use shenko_store::Store;
use shenko_types::ids::EntityId;
use shenko_types::plugin_runtime::{
    ContextContribution, ContributionKind, ContributionLifetime, ContributionSlot,
    ContributionSource,
};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub const UNIT_ID: &str = "perception.inflight-tasks";
pub const CONTRIBUTION_KEY: &str = "perception.inflight-tasks";

fn plugin_id() -> EntityId {
    EntityId(uuid::Uuid::from_u128(
        0x7e4a9b21_5c83_4d16_a290_1f6e8d3c4b52,
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlightTasksConfig {
    /// Maximum active background tasks listed verbatim in one reading.
    pub max_tasks: usize,
    /// Bounded backward scan window over `idx_tasks_agent_revision`.
    pub scan_limit: usize,
    /// Reactive poll cadence (ms) for checking `current_commit_seq()`.
    pub refresh_interval_ms: u64,
    /// Contribution lifetime (ms); expires cleanly if the producer stops.
    pub ttl_ms: i64,
    /// Whether to emit a short empty reading when zero background tasks run.
    pub show_when_empty: bool,
}

impl Default for InFlightTasksConfig {
    fn default() -> Self {
        Self {
            max_tasks: 8,
            scan_limit: 512,
            refresh_interval_ms: 1_000,
            ttl_ms: 30_000,
            show_when_empty: false,
        }
    }
}

impl InFlightTasksConfig {
    pub fn default_config() -> Value {
        let cfg = Self::default();
        json!({
            "max_tasks": cfg.max_tasks,
            "scan_limit": cfg.scan_limit,
            "refresh_interval_ms": cfg.refresh_interval_ms,
            "ttl_ms": cfg.ttl_ms,
            "show_when_empty": cfg.show_when_empty,
        })
    }

    pub fn config_from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "inflight-tasks configuration must be an object".to_string())?;
        let def = Self::default();
        let usize_field = |key: &str, fallback: usize, min: usize, max: usize| {
            match obj.get(key) {
                None => Ok(fallback),
                Some(v) => v
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| (*n >= min) && (*n <= max))
                    .ok_or_else(|| {
                        format!("inflight-tasks {key} must be an integer in {min}..={max}")
                    }),
            }
        };
        let u64_field = |key: &str, fallback: u64, min: u64, max: u64| match obj.get(key) {
            None => Ok(fallback),
            Some(v) => v
                .as_u64()
                .filter(|n| (*n >= min) && (*n <= max))
                .ok_or_else(|| {
                    format!("inflight-tasks {key} must be an integer in {min}..={max}")
                }),
        };
        let i64_field = |key: &str, fallback: i64, min: i64, max: i64| match obj.get(key) {
            None => Ok(fallback),
            Some(v) => v
                .as_i64()
                .filter(|n| (*n >= min) && (*n <= max))
                .ok_or_else(|| {
                    format!("inflight-tasks {key} must be an integer in {min}..={max}")
                }),
        };
        let show_when_empty = match obj.get("show_when_empty") {
            None => def.show_when_empty,
            Some(v) => v
                .as_bool()
                .ok_or_else(|| "inflight-tasks show_when_empty must be a boolean".to_string())?,
        };
        Ok(Self {
            max_tasks: usize_field("max_tasks", def.max_tasks, 1, 64)?,
            scan_limit: usize_field("scan_limit", def.scan_limit, 16, 2048)?,
            refresh_interval_ms: u64_field(
                "refresh_interval_ms",
                def.refresh_interval_ms,
                100,
                60_000,
            )?,
            ttl_ms: i64_field("ttl_ms", def.ttl_ms, 5_000, 300_000)?,
            show_when_empty,
        })
    }
}

pub struct InFlightTasksContributionProvider {
    store: Arc<Store>,
    agent_id: EntityId,
    config: InFlightTasksConfig,
}

impl InFlightTasksContributionProvider {
    pub fn new(store: Arc<Store>, agent_id: EntityId, config: InFlightTasksConfig) -> Self {
        Self {
            store,
            agent_id,
            config,
        }
    }

    fn prepare_with_count(
        &self,
        scope: &ContributionScope,
    ) -> Result<(Vec<ContextContribution>, usize), ContributionError> {
        let provider_error = |reason: String| ContributionError::Provider {
            provider: CONTRIBUTION_KEY.into(),
            reason,
        };
        let summary = self
            .store
            .active_background_tasks(self.agent_id, self.config.max_tasks, self.config.scan_limit)
            .map_err(|error| provider_error(error.to_string()))?;
        let active_count = summary.total_active_observed;
        let now = chrono::Utc::now();
        let Some(text) =
            shenko_subject::inflight_tasks_text(now, &summary, self.config.show_when_empty)
        else {
            return Ok((Vec::new(), active_count));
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
                "inflight-tasks",
                1,
            )
            .map_err(|error| provider_error(error.to_string()))?;
        let tokens = u64::from(shenko_context_policy::policy::estimate_tokens(&text));
        let now_ms = now.timestamp_millis();
        Ok((
            vec![ContextContribution {
                key: CONTRIBUTION_KEY.into(),
                slot: ContributionSlot::TransientReminder,
                source: self.manifest(),
                scope: scope.clone(),
                input_revision: format!("inflight-tasks:{now_ms}"),
                lifetime: ContributionLifetime::ExpiresAtMillis {
                    expires_at_ms: now_ms + self.config.ttl_ms,
                },
                required: false,
                budget_tokens: tokens,
                tokens,
                data: sealed.object,
                prepared_at_ms: now_ms,
            }],
            active_count,
        ))
    }
}

impl ContributionProvider for InFlightTasksContributionProvider {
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
        self.prepare_with_count(scope).map(|(batch, _)| batch)
    }
}

pub struct InFlightTasksPluginConfig {
    pub store: Arc<Store>,
    pub agent_id: EntityId,
    pub config: InFlightTasksConfig,
}

#[derive(Default)]
struct RuntimeState {
    closed: bool,
    scope: Option<ContributionScope>,
    last_commit_seq: Option<u64>,
    last_published_at_ms: i64,
    last_active_count: usize,
    worker: Option<JoinHandle<()>>,
}

pub struct InFlightTasksContributionRuntime {
    store: Arc<Store>,
    agent_id: EntityId,
    config: InFlightTasksConfig,
    provider: Arc<InFlightTasksContributionProvider>,
    registry: Arc<ContributionRegistry>,
    registration: EntityId,
    stop: CancellationToken,
    state: Mutex<RuntimeState>,
}

impl Service for InFlightTasksContributionRuntime {
    const NAME: &'static str = "shenko/inflight-tasks-contribution";
}

impl InFlightTasksContributionRuntime {
    fn publish_if_needed(&self, force: bool) -> anyhow::Result<()> {
        let mut state = self.state.lock();
        if state.closed {
            return Ok(());
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        let commit_seq = self.store.current_commit_seq()?;
        let age_ms = now_ms.saturating_sub(state.last_published_at_ms);
        let ttl_half = (self.config.ttl_ms / 2).max(2_000);
        let needs_elapsed_tick = state.last_active_count > 0 && age_ms >= 5_000;
        let needs_ttl_keepalive =
            (state.last_active_count > 0 || self.config.show_when_empty) && age_ms >= ttl_half;
        if !force
            && state.last_commit_seq == Some(commit_seq)
            && !needs_elapsed_tick
            && !needs_ttl_keepalive
        {
            return Ok(());
        }
        let (head, _) = self.store.load_subject(self.agent_id)?;
        let scope = scope_wide(EntityId(head.branch_id.0));
        if let Some(previous) = state.scope.as_ref().filter(|previous| **previous != scope) {
            let ticket = self
                .registry
                .begin_publication(self.registration, previous)?;
            self.registry.publish(ticket, Vec::new())?;
        }
        let ticket = self.registry.begin_publication(self.registration, &scope)?;
        let (batch, active_count) = self.provider.prepare_with_count(&scope)?;
        self.registry.publish(ticket, batch)?;
        state.scope = Some(scope);
        state.last_commit_seq = Some(commit_seq);
        state.last_published_at_ms = now_ms;
        state.last_active_count = active_count;
        Ok(())
    }

    async fn run(&self) {
        let mut tick = tokio::time::interval(Duration::from_millis(self.config.refresh_interval_ms));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                biased;
                _ = self.stop.cancelled() => return,
                _ = tick.tick() => {
                    if let Err(error) = self.publish_if_needed(false) {
                        tracing::debug!(
                            agent_id = %self.agent_id,
                            error = %format!("{error:#}"),
                            "inflight-tasks contribution refresh skipped"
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

pub struct InFlightTasksContributionPlugin;

impl Plugin for InFlightTasksContributionPlugin {
    type Config = InFlightTasksPluginConfig;
    type Input = InFlightTasksPluginConfig;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed(UNIT_ID)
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
        let provider = Arc::new(InFlightTasksContributionProvider::new(
            Arc::clone(&config.store),
            config.agent_id,
            config.config.clone(),
        ));
        let registration = registry.register(Arc::clone(&provider) as Arc<dyn ContributionProvider>);
        let runtime = Arc::new(InFlightTasksContributionRuntime {
            store: Arc::clone(&config.store),
            agent_id: config.agent_id,
            config: config.config.clone(),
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
        if let Err(error) = runtime.publish_if_needed(true) {
            tracing::debug!(
                error = %format!("{error:#}"),
                "inflight-tasks contribution starts without an initial reading"
            );
        }
        let runner = Arc::clone(&runtime);
        let mut state = runtime.state.lock();
        if state.closed {
            return Err(std::io::Error::other(
                "inflight-tasks contribution closed during setup",
            ));
        }
        state.worker = Some(tokio::spawn(async move { runner.run().await }));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_types::commit::CommitRef;
    use shenko_types::ids::{
        BranchId, ControllerEpoch, LedgerSeq, RecordRevision, RuntimeGeneration, TaskRevision,
    };
    use shenko_types::object::{Digest, ObjectRef, SchemaRef};
    use shenko_types::subject::{
        GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState,
    };
    use shenko_types::task::{
        DispatchEligibility, ImplementationRef, RunMode, TaskOwner, TaskRecord, TaskState,
    };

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

    #[tokio::test]
    async fn inflight_tasks_plugin_publishes_active_tasks_and_withdraws_when_done_or_disabled() {
        let root = std::env::temp_dir().join(format!("shenko-inflight-plugin-{}", EntityId::new()));
        std::fs::create_dir_all(&root).unwrap();
        let _guard = TempRoot(root.clone());
        let db_path = root.join("store.db");
        let store = Arc::new(Store::open(db_path.clone(), root.join("cas")).unwrap());
        let head = init_subject(&store);
        let scope = scope_wide(EntityId(head.branch_id.0));

        let task_id = EntityId::new();
        let obj = ObjectRef {
            locator: "cas://t".into(),
            digest: Digest::blake3(b"t"),
            bytes: 1,
            media_type: "application/octet-stream".into(),
            store_namespace: "test".into(),
            codec: SchemaRef {
                name: "test".into(),
                major: 1,
                digest: Digest::blake3(b"test-schema"),
            },
        };
        let task = TaskRecord {
            record_schema_version: 1,
            task_id,
            task_revision: TaskRevision(1),
            record_revision: RecordRevision(1),
            agent_id: head.agent_id,
            conversation_id: head.agent_id,
            owner: TaskOwner::Conversation { id: head.agent_id },
            background: true,
            kind: "bash".into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: EntityId::nil(),
                artifact_digest: Digest::blake3(b"b"),
                registry_revision: 1,
            },
            input_ref: obj.clone(),
            state: TaskState::Running {
                checkpoint_ref: None,
                invocation_id: EntityId::new(),
                mode: RunMode::Run,
                epoch: ControllerEpoch(1),
            },
            abort_request: None,
            memos: serde_json::Map::new(),
            residual_case_ids: vec![],
            created_by_step_id: None,
            dispatch_eligibility: DispatchEligibility::Ready,
            no_progress_crashes: 0,
            first_run_at: Some(chrono::Utc::now() - chrono::Duration::seconds(15)),
            terminal_at: None,
            created_commit: CommitRef::new(EntityId::new(), LedgerSeq(1)),
            updated_commit: CommitRef::new(EntityId::new(), LedgerSeq(1)),
        };
        {
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO tasks(task_id, record_revision, data, updated_commit_seq) VALUES(?1, 1, ?2, 5)",
                rusqlite::params![task_id.to_string(), serde_json::to_string(&task).unwrap()],
            )
            .unwrap();
        }

        let registry = Arc::new(ContributionRegistry::new());
        let supervisor = shenko_kernel::Supervisor::new(RuntimeGeneration("inflight-test".into()));
        let _host = supervisor
            .spawn(shenko_context_policy::ContributionHost, Arc::clone(&registry))
            .await
            .unwrap();
        let handle = supervisor
            .spawn(
                InFlightTasksContributionPlugin,
                InFlightTasksPluginConfig {
                    store: Arc::clone(&store),
                    agent_id: head.agent_id,
                    config: InFlightTasksConfig::default(),
                },
            )
            .await
            .unwrap();

        let plan = registry.collect(&scope, chrono::Utc::now().timestamp_millis());
        assert_eq!(plan.contributions.len(), 1);
        assert_eq!(plan.contributions[0].key, CONTRIBUTION_KEY);
        let bytes = store.cas.read_object(&plan.contributions[0].data.digest).unwrap();
        let text = ContributionPayload::read(&bytes).unwrap();
        assert!(text.contains("[运行中后台任务]"), "{text}");
        assert!(text.contains(&task_id.to_string()), "{text}");
        assert!(text.contains("kind=bash state=running"), "{text}");

        // Disposing the Fiber removes the provider and its prepared material cleanly.
        handle.dispose().await.unwrap();
        let after_dispose = registry.collect(&scope, chrono::Utc::now().timestamp_millis());
        assert!(after_dispose.contributions.is_empty());
    }
}
