//! Pluggable recent outbound publication & Unknown-receipt ledger hygiene as a
//! Cordis `Plugin` / `ContributionProvider` (`perception.publication-hygiene`).
//!
//! Surfaces a compact, bounded summary of durable E1-confirmed outbound
//! publications alongside any still-unreconciled `Unknown` outbound sends (and
//! archived `acknowledged_unknown` counts) so compaction never blinds the
//! subject to replies it already delivered (Issues #27 & #28, K5/K7/K8/K9).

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

pub const UNIT_ID: &str = "perception.publication-hygiene";
pub const CONTRIBUTION_KEY: &str = "perception.publication-hygiene";

fn plugin_id() -> EntityId {
    EntityId(uuid::Uuid::from_u128(
        0x3a91c5d4_82b7_4f6e_b104_9e7c2d5a6f83,
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicationHygieneConfig {
    /// Maximum newest E1-confirmed outbound publications shown.
    pub max_confirmed: usize,
    /// Maximum newest unreconciled `Unknown` outbound publications shown.
    pub max_unknown: usize,
    /// Bounded backward scan window over `subject_intents_agent_revision`.
    pub scan_limit: usize,
    /// Reactive poll cadence (ms) for checking `current_commit_seq()`.
    pub refresh_interval_ms: u64,
    /// Contribution lifetime (ms); expires cleanly if the producer stops.
    pub ttl_ms: i64,
}

impl Default for PublicationHygieneConfig {
    fn default() -> Self {
        Self {
            max_confirmed: 8,
            max_unknown: 8,
            scan_limit: 512,
            refresh_interval_ms: 1_000,
            ttl_ms: 60_000,
        }
    }
}

impl PublicationHygieneConfig {
    pub fn default_config() -> Value {
        let cfg = Self::default();
        json!({
            "max_confirmed": cfg.max_confirmed,
            "max_unknown": cfg.max_unknown,
            "scan_limit": cfg.scan_limit,
            "refresh_interval_ms": cfg.refresh_interval_ms,
            "ttl_ms": cfg.ttl_ms,
        })
    }

    pub fn config_from_json(value: &Value) -> Result<Self, String> {
        let obj = value
            .as_object()
            .ok_or_else(|| "publication-hygiene configuration must be an object".to_string())?;
        let def = Self::default();
        let usize_field = |key: &str, fallback: usize, min: usize, max: usize| {
            match obj.get(key) {
                None => Ok(fallback),
                Some(v) => v
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .filter(|n| (*n >= min) && (*n <= max))
                    .ok_or_else(|| {
                        format!("publication-hygiene {key} must be an integer in {min}..={max}")
                    }),
            }
        };
        let u64_field = |key: &str, fallback: u64, min: u64, max: u64| match obj.get(key) {
            None => Ok(fallback),
            Some(v) => v
                .as_u64()
                .filter(|n| (*n >= min) && (*n <= max))
                .ok_or_else(|| {
                    format!("publication-hygiene {key} must be an integer in {min}..={max}")
                }),
        };
        let i64_field = |key: &str, fallback: i64, min: i64, max: i64| match obj.get(key) {
            None => Ok(fallback),
            Some(v) => v
                .as_i64()
                .filter(|n| (*n >= min) && (*n <= max))
                .ok_or_else(|| {
                    format!("publication-hygiene {key} must be an integer in {min}..={max}")
                }),
        };
        Ok(Self {
            max_confirmed: usize_field("max_confirmed", def.max_confirmed, 0, 32)?,
            max_unknown: usize_field("max_unknown", def.max_unknown, 0, 32)?,
            scan_limit: usize_field("scan_limit", def.scan_limit, 16, 2048)?,
            refresh_interval_ms: u64_field(
                "refresh_interval_ms",
                def.refresh_interval_ms,
                100,
                60_000,
            )?,
            ttl_ms: i64_field("ttl_ms", def.ttl_ms, 5_000, 300_000)?,
        })
    }
}

pub struct PublicationHygieneContributionProvider {
    store: Arc<Store>,
    agent_id: EntityId,
    config: PublicationHygieneConfig,
}

impl PublicationHygieneContributionProvider {
    pub fn new(store: Arc<Store>, agent_id: EntityId, config: PublicationHygieneConfig) -> Self {
        Self {
            store,
            agent_id,
            config,
        }
    }

    fn prepare_with_presence(
        &self,
        scope: &ContributionScope,
    ) -> Result<(Vec<ContextContribution>, bool), ContributionError> {
        let provider_error = |reason: String| ContributionError::Provider {
            provider: CONTRIBUTION_KEY.into(),
            reason,
        };
        let summary = self
            .store
            .recent_outbound_publications(
                self.agent_id,
                self.config.max_confirmed,
                self.config.max_unknown,
                self.config.scan_limit,
            )
            .map_err(|error| provider_error(error.to_string()))?;
        let now = chrono::Utc::now();
        let Some(text) = shenko_subject::outbound_publications_text(now, &summary) else {
            return Ok((Vec::new(), false));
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
                "publication-hygiene",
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
                input_revision: format!("publication-hygiene:{now_ms}"),
                lifetime: ContributionLifetime::ExpiresAtMillis {
                    expires_at_ms: now_ms + self.config.ttl_ms,
                },
                required: false,
                budget_tokens: tokens,
                tokens,
                data: sealed.object,
                prepared_at_ms: now_ms,
            }],
            true,
        ))
    }
}

impl ContributionProvider for PublicationHygieneContributionProvider {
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
        self.prepare_with_presence(scope).map(|(batch, _)| batch)
    }
}

pub struct PublicationHygienePluginConfig {
    pub store: Arc<Store>,
    pub agent_id: EntityId,
    pub config: PublicationHygieneConfig,
}

#[derive(Default)]
struct RuntimeState {
    closed: bool,
    scope: Option<ContributionScope>,
    last_commit_seq: Option<u64>,
    last_published_at_ms: i64,
    has_material: bool,
    worker: Option<JoinHandle<()>>,
}

pub struct PublicationHygieneContributionRuntime {
    store: Arc<Store>,
    agent_id: EntityId,
    config: PublicationHygieneConfig,
    provider: Arc<PublicationHygieneContributionProvider>,
    registry: Arc<ContributionRegistry>,
    registration: EntityId,
    stop: CancellationToken,
    state: Mutex<RuntimeState>,
}

impl Service for PublicationHygieneContributionRuntime {
    const NAME: &'static str = "shenko/publication-hygiene-contribution";
}

impl PublicationHygieneContributionRuntime {
    fn publish_if_needed(&self, force: bool) -> anyhow::Result<()> {
        let mut state = self.state.lock();
        if state.closed {
            return Ok(());
        }
        let now_ms = chrono::Utc::now().timestamp_millis();
        let commit_seq = self.store.current_commit_seq()?;
        let age_ms = now_ms.saturating_sub(state.last_published_at_ms);
        let ttl_half = (self.config.ttl_ms / 2).max(5_000);
        let needs_ttl_keepalive = state.has_material && age_ms >= ttl_half;
        if !force && state.last_commit_seq == Some(commit_seq) && !needs_ttl_keepalive {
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
        let (batch, has_material) = self.provider.prepare_with_presence(&scope)?;
        self.registry.publish(ticket, batch)?;
        state.scope = Some(scope);
        state.last_commit_seq = Some(commit_seq);
        state.last_published_at_ms = now_ms;
        state.has_material = has_material;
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
                            "publication-hygiene contribution refresh skipped"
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

pub struct PublicationHygieneContributionPlugin;

impl Plugin for PublicationHygieneContributionPlugin {
    type Config = PublicationHygienePluginConfig;
    type Input = PublicationHygienePluginConfig;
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
        let provider = Arc::new(PublicationHygieneContributionProvider::new(
            Arc::clone(&config.store),
            config.agent_id,
            config.config.clone(),
        ));
        let registration = registry.register(Arc::clone(&provider) as Arc<dyn ContributionProvider>);
        let runtime = Arc::new(PublicationHygieneContributionRuntime {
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
                "publication-hygiene contribution starts without an initial reading"
            );
        }
        let runner = Arc::clone(&runtime);
        let mut state = runtime.state.lock();
        if state.closed {
            return Err(std::io::Error::other(
                "publication-hygiene contribution closed during setup",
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
        BranchId, ControllerEpoch, LedgerSeq, RecordRevision, RuntimeGeneration,
    };
    use shenko_types::object::{ArtifactRef, Digest, ObjectRef, SchemaRef, VersionRef};
    use shenko_types::operation::{
        AuthorityRef, EffectStatus, OperationContractRef, OperationOutcome, OperationRecord,
        OperationState,
    };
    use shenko_types::output::PublicationTarget;
    use shenko_types::subject::{
        GenesisRef, PublicationIntent, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep,
        SubjectStepState,
    };
    use shenko_types::task::TaskRecord;

    struct TempRoot(std::path::PathBuf);
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn init_subject(store: &Store) -> (SubjectBranchHead, SubjectStep) {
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
        (head, first)
    }

    #[tokio::test]
    async fn publication_hygiene_plugin_separates_confirmed_and_unknown_and_unregisters_on_dispose() {
        let root = std::env::temp_dir().join(format!("shenko-pub-hygiene-plugin-{}", EntityId::new()));
        std::fs::create_dir_all(&root).unwrap();
        let _guard = TempRoot(root.clone());
        let db_path = root.join("store.db");
        let store = Arc::new(Store::open(db_path.clone(), root.join("cas")).unwrap());
        let (head, step) = init_subject(&store);
        let scope = scope_wide(EntityId(head.branch_id.0));

        let obj = ObjectRef {
            locator: "cas://p".into(),
            digest: Digest::blake3(b"p"),
            bytes: 1,
            media_type: "application/octet-stream".into(),
            store_namespace: "test".into(),
            codec: SchemaRef {
                name: "test".into(),
                major: 1,
                digest: Digest::blake3(b"test-schema"),
            },
        };
        let reader_ref = VersionRef {
            artifact: ArtifactRef {
                digest: Digest::blake3(b"reader"),
                locator: "builtin://reader".into(),
            },
            symbol: "reader".into(),
            schema: SchemaRef {
                name: "reader".into(),
                major: 1,
                digest: Digest::blake3(b"reader-schema"),
            },
        };
        let insert = |seq: i64, room: &str, content: &str, state: &str, op_state, outcome, effect| {
            let id = EntityId::new();
            let intent = PublicationIntent {
                intent_id: id,
                target: PublicationTarget::new("chat", "group", room, "bot-1"),
                content: content.into(),
                reply_grant_id: None,
            };
            let op = OperationRecord {
                record_schema_version: 1,
                operation_id: id,
                record_revision: RecordRevision(1),
                task_id: id,
                logical_key: format!("k-{id}"),
                operation_name: "channel.send".into(),
                input_schema_version: 1,
                output_schema_version: 1,
                final_input_ref: obj.clone(),
                input_digest: Digest::blake3(b"in"),
                contract_ref: OperationContractRef {
                    plugin_id: EntityId::nil(),
                    artifact_digest: Digest::blake3(b"a"),
                    contract_digest: Digest::blake3(b"c"),
                    receipt_reader_ref: reader_ref.clone(),
                },
                resource_bindings_ref: obj.clone(),
                authority_ref: AuthorityRef {
                    delegation_id: id,
                    delegation_revision: RecordRevision(1),
                    decision_ref: id,
                },
                acceptance_predicate_ref: obj.clone(),
                retry_contract_ref: obj.clone(),
                checkpoint_scope_ref: None,
                state: op_state,
                outcome,
                outcome_conflict: false,
                effect_status: effect,
                retry_of: None,
                compensates: None,
                possible_duplicate_of: vec![],
                prepared_commit: CommitRef::new(EntityId::new(), LedgerSeq(1)),
                evidence_through: Some(CommitRef::new(EntityId::new(), LedgerSeq(2))),
            };
            let conn = rusqlite::Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO subject_intents(intent_id, step_id, agent_id, kind, contract, payload, decision_ref, state, created_seq, updated_seq)
                 VALUES(?1, ?2, ?3, 'publication', 'channel.publish/v1', ?4, '{}', ?5, ?6, ?6)",
                rusqlite::params![
                    id.to_string(),
                    step.step_id.to_string(),
                    head.agent_id.to_string(),
                    serde_json::to_string(&intent).unwrap(),
                    state,
                    seq
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO operations(operation_id, record_revision, data, updated_commit_seq) VALUES(?1, 1, ?2, ?3)",
                rusqlite::params![id.to_string(), serde_json::to_string(&op).unwrap(), seq],
            )
            .unwrap();
        };

        insert(
            10,
            "room-alpha",
            "Confirmed weekly summary",
            "settled",
            OperationState::Resolved,
            Some(OperationOutcome::Succeeded),
            EffectStatus::Complete,
        );
        insert(
            11,
            "room-beta",
            "Uncertain send",
            "unknown",
            OperationState::Reconciling,
            None,
            EffectStatus::Unknown,
        );

        let registry = Arc::new(ContributionRegistry::new());
        let supervisor = shenko_kernel::Supervisor::new(RuntimeGeneration("pub-hygiene-test".into()));
        let _host = supervisor
            .spawn(shenko_context_policy::ContributionHost, Arc::clone(&registry))
            .await
            .unwrap();
        let handle = supervisor
            .spawn(
                PublicationHygieneContributionPlugin,
                PublicationHygienePluginConfig {
                    store: Arc::clone(&store),
                    agent_id: head.agent_id,
                    config: PublicationHygieneConfig::default(),
                },
            )
            .await
            .unwrap();

        let plan = registry.collect(&scope, chrono::Utc::now().timestamp_millis());
        assert_eq!(plan.contributions.len(), 1);
        assert_eq!(plan.contributions[0].key, CONTRIBUTION_KEY);
        let bytes = store.cas.read_object(&plan.contributions[0].data.digest).unwrap();
        let text = ContributionPayload::read(&bytes).unwrap();
        assert!(text.contains("[近期出站发送账本摘要]"), "{text}");
        assert!(text.contains("[confirmed] target=chat:group:room-alpha"), "{text}");
        assert!(text.contains("Confirmed weekly summary"), "{text}");
        assert!(text.contains("[Unknown] target=chat:group:room-beta"), "{text}");

        handle.dispose().await.unwrap();
        let after_dispose = registry.collect(&scope, chrono::Utc::now().timestamp_millis());
        assert!(after_dispose.contributions.is_empty());
    }
}
