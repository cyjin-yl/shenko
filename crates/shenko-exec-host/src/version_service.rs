//! Bounded finite-child version service over the managed COW branch store.
//!
//! The child chooses an operation and admitted branch identities; host paths,
//! mount bases and checkpoint mounts come only from the installed configuration.
//! Every call is one native operation with a durable receipt, and recovery never
//! replays an armed mutation.

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
use shenko_store::Store;
use shenko_types::{
    commit::CommitRef,
    effect::{
        CancelContract, CheckpointContract, EffectActionKind, EffectContract,
        EffectContractBuilder, ExternalEffect, GuaranteeBasis, IdempotencyGuarantee,
        LifecycleContract, ResourceAccess,
    },
    evidence::{DecodeStatus, EvidenceReceipt, ObservationLevel},
    ids::*,
    object::*,
    operation::*,
    plugin_runtime::NativeCapabilityDeclaration,
    task::{ImplementationRef, TaskRecord},
};
use shenko_wasm::checkpoint::HomeCheckpointStore;
use shenko_wasm::cow::{BranchStore, CommitOutcome, CowDiff, MergeCandidate};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    sync::Arc,
};

const CONTRACT: &[u8] = b"shenko.workspace.version/v1: bounded fork/checkpoint/diff/merge/promote/discard over admitted COW branches; host paths are configuration-only; conflicts remain candidates; recovery never replays armed mutations";
const MAX_INPUT_BYTES: usize = 32 * 1024;
const MAX_DISPLAY_BYTES: usize = 15 * 1024;

#[derive(Debug, Clone)]
pub struct VersionServiceConfig {
    pub home: PathBuf,
    pub workspace: String,
    pub allowed_sources: BTreeSet<String>,
    pub allowed_targets: BTreeSet<String>,
    pub fork_prefix: String,
    pub mount_bases: BTreeMap<String, PathBuf>,
    pub checkpoint_mounts: Vec<(String, PathBuf)>,
    pub installation_id: EntityId,
    pub max_candidates: usize,
    pub max_diff_entries: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
enum VersionOp {
    Fork,
    Checkpoint,
    Diff,
    Merge,
    Promote,
    Discard,
}

#[derive(Debug, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct VersionInput {
    op: VersionOp,
    branch: String,
    #[serde(default)]
    new_branch: Option<String>,
    #[serde(default)]
    source_branch: Option<String>,
    #[serde(default)]
    base: Option<String>,
    #[serde(default)]
    candidate: Option<String>,
    #[serde(default)]
    mount: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FrozenInput {
    schema_version: u32,
    op: VersionOp,
    branch: String,
    new_branch: Option<String>,
    source_branch: Option<String>,
    base: Option<Digest>,
    candidate: Option<Digest>,
    mount: Option<String>,
    reason: Option<String>,
}

pub struct VersionServiceHandler {
    store: Arc<Store>,
    config: VersionServiceConfig,
}

impl VersionServiceHandler {
    pub fn new(store: Arc<Store>, config: VersionServiceConfig) -> Result<Self> {
        ensure!(
            config.home.is_absolute() && config.home.is_dir(),
            "version-service home must be an absolute directory"
        );
        ensure!(
            !config.workspace.is_empty() && config.workspace.len() <= 128,
            "version-service workspace must be 1..=128 characters"
        );
        ensure!(
            !config.fork_prefix.is_empty() && config.fork_prefix.len() <= 64,
            "version-service fork prefix must be 1..=64 characters"
        );
        ensure!(
            config.max_candidates >= 1 && config.max_diff_entries >= 1,
            "version-service budgets must be positive"
        );
        Ok(Self { store, config })
    }

    fn plugin_id() -> EntityId {
        EntityId::derived("workspace.version/plugin", b"v1")
    }

    fn seal<T: Serialize>(&self, value: &T, schema: &str) -> Result<ObjectRef> {
        let bytes = serde_json::to_vec(value)?;
        ensure!(
            bytes.len() <= MAX_INPUT_BYTES,
            "version-service sealed object exceeds input budget"
        );
        Ok(self
            .store
            .cas
            .seal_object(
                &bytes,
                "application/json",
                "native-workspace-version",
                schema,
                1,
            )?
            .object)
    }

    fn freeze(&self, value: Value) -> Result<FrozenInput> {
        let input: VersionInput = serde_json::from_value(value)?;
        let branch = normal_branch(&input.branch)?;
        let new_branch = input.new_branch.as_deref().map(normal_branch).transpose()?;
        let source_branch = input
            .source_branch
            .as_deref()
            .map(normal_branch)
            .transpose()?;
        let base = input.base.as_deref().map(parse_digest).transpose()?;
        let candidate = input.candidate.as_deref().map(parse_digest).transpose()?;
        let mount = input
            .mount
            .as_deref()
            .map(|mount| {
                ensure!(
                    self.config.mount_bases.contains_key(mount),
                    "version-service mount is not configured"
                );
                Ok(mount.to_string())
            })
            .transpose()?;
        let reason = input
            .reason
            .as_deref()
            .map(str::trim)
            .filter(|reason| !reason.is_empty())
            .map(str::to_string);
        if input.op != VersionOp::Diff {
            ensure!(
                reason.is_some(),
                "version-service mutation requires a reason"
            );
        }
        match input.op {
            VersionOp::Fork => {
                ensure!(new_branch.is_some(), "fork requires new_branch");
                ensure!(
                    source_branch.is_none()
                        && base.is_none()
                        && candidate.is_none()
                        && mount.is_none(),
                    "fork accepts only branch, new_branch and reason"
                );
            }
            VersionOp::Checkpoint => {
                ensure!(
                    new_branch.is_none()
                        && source_branch.is_none()
                        && base.is_none()
                        && candidate.is_none()
                        && mount.is_none(),
                    "checkpoint accepts only branch and reason"
                );
            }
            VersionOp::Diff => {
                ensure!(mount.is_some(), "diff requires mount");
                ensure!(
                    new_branch.is_none()
                        && source_branch.is_none()
                        && base.is_none()
                        && candidate.is_none(),
                    "diff accepts only branch, mount and optional reason"
                );
            }
            VersionOp::Merge => {
                ensure!(
                    source_branch.is_some() && base.is_some(),
                    "merge requires source_branch and base"
                );
                ensure!(
                    new_branch.is_none() && candidate.is_none() && mount.is_none(),
                    "merge accepts only branch, source_branch, base and reason"
                );
            }
            VersionOp::Promote => {
                ensure!(candidate.is_some(), "promote requires candidate");
                ensure!(
                    new_branch.is_none()
                        && source_branch.is_none()
                        && base.is_none()
                        && mount.is_none(),
                    "promote accepts only branch, candidate and reason"
                );
            }
            VersionOp::Discard => {
                ensure!(
                    new_branch.is_none()
                        && source_branch.is_none()
                        && base.is_none()
                        && candidate.is_none()
                        && mount.is_none(),
                    "discard accepts only branch and reason"
                );
            }
        }
        Ok(FrozenInput {
            schema_version: 1,
            op: input.op,
            branch,
            new_branch,
            source_branch,
            base,
            candidate,
            mount,
            reason,
        })
    }

    fn authorize_source(&self, branch: &str) -> Result<()> {
        ensure!(
            self.config.allowed_sources.contains(branch)
                || branch.starts_with(&self.config.fork_prefix),
            "VERSION_SERVICE_FORBIDDEN: source branch '{branch}' is not admitted"
        );
        Ok(())
    }

    fn authorize_target(&self, branch: &str) -> Result<()> {
        ensure!(
            self.config.allowed_targets.contains(branch)
                || branch.starts_with(&self.config.fork_prefix),
            "VERSION_SERVICE_FORBIDDEN: target branch '{branch}' is not admitted"
        );
        Ok(())
    }

    fn authorize_fork(&self, branch: &str) -> Result<()> {
        ensure!(
            branch.starts_with(&self.config.fork_prefix),
            "VERSION_SERVICE_FORBIDDEN: fork target '{branch}' is outside the admitted prefix"
        );
        Ok(())
    }

    fn branch(&self, name: &str) -> BranchStore {
        BranchStore::bind_absolute(&self.config.workspace, name)
    }

    fn run_operation(&self, input: &FrozenInput) -> Result<Value> {
        match input.op {
            VersionOp::Fork => {
                self.authorize_source(&input.branch)?;
                let target = input.new_branch.as_deref().context("fork target missing")?;
                self.authorize_fork(target)?;
                let forked = self.branch(&input.branch).fork_abs(
                    &self.config.home,
                    &self.store.cas,
                    target,
                )?;
                Ok(
                    json!({"status":"ok","op":"fork","branch":forked.branch,"head":forked.head_abs(&self.config.home)?}),
                )
            }
            VersionOp::Checkpoint => {
                self.authorize_target(&input.branch)?;
                let checkpoint = HomeCheckpointStore::new(
                    &self.store.cas,
                    &self.config.home,
                    self.config.installation_id,
                    self.config.checkpoint_mounts.clone(),
                )?;
                let outcome = checkpoint.capture(
                    input
                        .reason
                        .as_deref()
                        .context("checkpoint reason missing")?,
                )?;
                Ok(
                    json!({"status":"ok","op":"checkpoint","branch":input.branch,"published":outcome.published,"closure":outcome.id}),
                )
            }
            VersionOp::Diff => {
                self.authorize_target(&input.branch)?;
                let mount = input.mount.as_deref().context("diff mount missing")?;
                let base = self
                    .config
                    .mount_bases
                    .get(mount)
                    .context("diff mount is not configured")?;
                let diff: CowDiff =
                    self.branch(&input.branch)
                        .diff_abs(&self.config.home, mount, base)?;
                let entries = diff.added.len() + diff.modified.len() + diff.removed.len();
                ensure!(
                    entries <= self.config.max_diff_entries,
                    "VERSION_SERVICE_BUDGET: diff exceeds entry budget"
                );
                Ok(
                    json!({"status":"ok","op":"diff","branch":input.branch,"mount":mount,"added":diff.added,"modified":diff.modified,"removed":diff.removed,"entries":entries}),
                )
            }
            VersionOp::Merge => {
                self.authorize_target(&input.branch)?;
                let source = input
                    .source_branch
                    .as_deref()
                    .context("merge source missing")?;
                self.authorize_source(source)?;
                let base = input.base.as_ref().context("merge base missing")?;
                let target = self.branch(&input.branch);
                ensure!(
                    target.merge_candidates_abs(&self.config.home)?.len()
                        < self.config.max_candidates,
                    "VERSION_SERVICE_BUDGET: merge candidate budget exhausted"
                );
                let candidate: MergeCandidate = target.merge_abs(
                    &self.config.home,
                    &self.store.cas,
                    &self.branch(source),
                    base,
                )?;
                Ok(
                    json!({"status":"ok","op":"merge","branch":input.branch,"source_branch":source,"candidate":candidate.id()?,"conflicts":candidate.has_conflicts()}),
                )
            }
            VersionOp::Promote => {
                self.authorize_target(&input.branch)?;
                let candidate = input
                    .candidate
                    .as_ref()
                    .context("promote candidate missing")?;
                let outcome: CommitOutcome = self.branch(&input.branch).promote_abs(
                    &self.config.home,
                    &self.store.cas,
                    candidate,
                )?;
                Ok(
                    json!({"status":"ok","op":"promote","branch":input.branch,"candidate":candidate,"head":outcome.id,"published":outcome.published}),
                )
            }
            VersionOp::Discard => {
                self.authorize_target(&input.branch)?;
                let outcome = self
                    .branch(&input.branch)
                    .discard_abs(&self.config.home, &self.store.cas)?;
                Ok(
                    json!({"status":"ok","op":"discard","branch":input.branch,"head":outcome.id,"published":outcome.published}),
                )
            }
        }
    }

    fn operation_parts(
        &self,
        invocation: &NativeTaskInvocation,
        frozen: &FrozenInput,
    ) -> Result<(OperationRecord, AttemptRecord)> {
        let input_ref = self.seal(frozen, "workspace-version-input")?;
        let bindings = ResourceBindings {
            provider: "workspace.version.v1".into(),
            account_identity: String::new(),
            runtime_node: invocation.task_invocation.node_id.to_string(),
            mount_generation: 0,
            capability_level: "admitted_cow_version_service".into(),
            extra: json!({
                "home": self.config.home,
                "workspace": self.config.workspace,
                "allowed_sources": self.config.allowed_sources,
                "allowed_targets": self.config.allowed_targets,
                "fork_prefix": self.config.fork_prefix,
                "mount_bases": self.config.mount_bases,
                "max_candidates": self.config.max_candidates,
                "max_diff_entries": self.config.max_diff_entries,
            }),
        };
        let resource = self.seal(&bindings, "workspace-version-binding")?;
        let acceptance = self.seal(&"one admitted operation completes with its branch/checkpoint/candidate receipt; conflicts remain candidates; no armed mutation is replayed", "workspace-version-acceptance")?;
        let retry = self.seal(
            &"reconcile original receipts only; never replay an armed mutation",
            "workspace-version-retry",
        )?;
        let version = self.descriptor()?.implementation();
        let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
        let operation = OperationRecord {
            record_schema_version: 1,
            operation_id: invocation.operation_id,
            record_revision: RecordRevision(0),
            task_id: invocation.task_invocation.task_id,
            logical_key: "native-handler".into(),
            operation_name: "workspace.version.v1".into(),
            input_schema_version: 1,
            output_schema_version: 1,
            final_input_ref: input_ref.clone(),
            input_digest: input_ref.digest,
            contract_ref: OperationContractRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                contract_digest: Digest::blake3(CONTRACT),
                receipt_reader_ref: version.clone(),
            },
            resource_bindings_ref: resource,
            authority_ref: invocation.authority.clone(),
            acceptance_predicate_ref: acceptance,
            retry_contract_ref: retry,
            checkpoint_scope_ref: None,
            state: OperationState::InFlight,
            outcome: None,
            outcome_conflict: false,
            effect_status: EffectStatus::Unknown,
            retry_of: None,
            compensates: None,
            possible_duplicate_of: vec![],
            prepared_commit: zero,
            evidence_through: None,
        };
        let attempt = AttemptRecord {
            record_schema_version: 1,
            attempt_id: EntityId::new(),
            operation_id: invocation.operation_id,
            attempt_no: 1,
            invocation_id: invocation.task_invocation.invocation_id,
            worker_id: invocation.task_invocation.worker_id,
            node_id: invocation.task_invocation.node_id,
            epoch: invocation.task_invocation.epoch,
            implementation_ref: version,
            dispatch_stage: AttemptDispatchStage::Armed,
            armed_commit: zero,
            provider_handle: None,
            provider_idempotency: None,
            transport_ref: None,
            started_at: None,
            last_observed_at: None,
            final_receipt_id: None,
        };
        Ok((operation, attempt))
    }

    fn record(
        &self,
        operation: &OperationRecord,
        attempt: &AttemptRecord,
        value: Value,
        outcome: Option<OperationOutcome>,
        effect: EffectStatus,
        recovery: bool,
    ) -> Result<OperationRecord> {
        let raw = self.seal(&value, "workspace-version-observation")?;
        let mut display = value;
        display["raw_receipt_ref"] = json!(raw);
        if serde_json::to_vec(&display)?.len() > MAX_DISPLAY_BYTES {
            display = json!({"status":display["status"],"code":display["code"],"message":"display exceeds response budget; inspect the raw receipt","raw_receipt_ref":raw,"display_truncated":true});
        }
        let normalized = self.seal(&display, "workspace-version-result")?;
        let evidence = EvidenceReceipt {
            record_schema_version: 1,
            receipt_id: EntityId::new(),
            operation_id: Some(operation.operation_id),
            attempt_id: Some(attempt.attempt_id),
            source_id: if recovery {
                "workspace.version.recovery".into()
            } else {
                "workspace.version.v1".into()
            },
            source_instance_id: if recovery {
                self.store.capabilities.incarnation.to_string()
            } else {
                attempt.node_id.to_string()
            },
            source_event_key: if recovery {
                Some(format!("controller-recovery:{}", attempt.attempt_id))
            } else {
                None
            },
            producer_epoch: if recovery {
                None
            } else {
                Some(attempt.epoch.0)
            },
            producer_schema_version: Some("1".into()),
            raw_ref: raw,
            decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
            decode_status: DecodeStatus::Decoded,
            observation_level: if outcome == Some(OperationOutcome::Succeeded) {
                Some(ObservationLevel::PostconditionVerified)
            } else {
                None
            },
            normalized_ref: Some(normalized),
            observed_at: Some(chrono::Utc::now()),
            received_commit: operation.prepared_commit,
        };
        self.store.record_external_evidence(
            operation.operation_id,
            attempt.attempt_id,
            evidence,
            outcome,
            effect,
        )
    }
}

fn normal_branch(value: &str) -> Result<String> {
    let value = value.trim();
    ensure!(
        !value.is_empty()
            && value.len() <= 128
            && value != "."
            && value != ".."
            && !value.contains('/')
            && !value.contains('\\'),
        "version-service branch must be one normal path component"
    );
    Ok(value.to_string())
}

fn parse_digest(value: &str) -> Result<Digest> {
    let digest = Digest(value.trim().to_string());
    ensure!(
        digest.canonical_blake3_hex().is_some(),
        "version-service digest must be canonical blake3"
    );
    Ok(digest)
}

#[async_trait]
impl NativeTaskHandler for VersionServiceHandler {
    fn input_schema(&self) -> serde_json::Value {
        shenko_types::tool::parameters_for::<VersionInput>()
    }

    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: "workspace.version".into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-workspace-version/1".into(),
            authority_refs: vec!["workspace.version/v1".into()],
            prompt_section: Some(
                "workspace.version/v1 是受配置授权的 COW 版本 child。输入 {\"op\":\"fork|checkpoint|diff|merge|promote|discard\",\"branch\":\"...\",\"reason\":\"...\"}；fork 另给 new_branch，diff 另给 mount，merge 另给 source_branch/base，promote 另给 candidate。路径与挂载基底由宿主配置，child 不能传绝对路径。merge 冲突保留为 candidate，promote 是显式动作；recovery 不重放已 armed 的修改。"
                    .into(),
            ),
        })
    }

    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        let descriptor = self.descriptor()?;
        let mut contracts = Vec::new();
        for (op, writes) in [
            ("fork", true),
            ("checkpoint", true),
            ("diff", false),
            ("merge", true),
            ("promote", true),
            ("discard", true),
        ] {
            let mut builder = EffectContractBuilder::new(
                Self::plugin_id(),
                descriptor.implementation(),
                format!("workspace.version.{op}.v1"),
                1,
            )
            .resource("managed_home", self.config.home.display().to_string(), if writes { ResourceAccess::ReadWrite } else { ResourceAccess::Read })
            .action(EffectActionKind::Cancel)
            .idempotency(IdempotencyGuarantee::None)
            .cancel(CancelContract {
                can_cancel_before_start: true,
                can_cancel_in_flight: false,
                cancel_confirms_stopped: false,
                may_have_partial_effect: writes,
            })
            .checkpoint(CheckpointContract {
                capturable: vec!["frozen input and committed receipts".into()],
                excluded: vec!["other branch writers and external effects".into()],
                coordinated: false,
                consistency: "receipt evidence only".into(),
            })
            .lifecycle(LifecycleContract {
                on_upgrade: "withdraw the old definition; freeze the new configured branch/mount admission; never replay old writes".into(),
                on_uninstall: "withdraw new calls; retained branch history and receipts remain readable".into(),
                on_crash: "reconcile original receipts; an armed mutation without conclusive evidence remains unknown".into(),
                receipt_readable_after_removal: true,
            })
            .basis(GuaranteeBasis::RuntimeConstrained);
            if writes {
                builder = builder.external_effect(ExternalEffect {
                    kind: format!("cow_branch_{op}"),
                    description: "appends or prepares managed branch/checkpoint state; external effects and other writers are not reversed".into(),
                    reversible: false,
                    compensation_possible: false,
                });
            }
            contracts.push(builder.build());
        }
        Ok(contracts)
    }

    fn capabilities(&self) -> Vec<NativeCapabilityDeclaration> {
        vec![NativeCapabilityDeclaration {
            capability_id: "native.workspace.version".into(),
            version: "1".into(),
            description:
                "Bounded fork/checkpoint/diff/merge/promote/discard over admitted COW branches"
                    .into(),
            usage: Some("delegate:workspace.version:1 with one documented operation object".into()),
        }]
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        ensure!(
            invocation.task.kind == "workspace.version" && invocation.task.definition_version == 1,
            "workspace_version_task_identity_mismatch"
        );
        let frozen = self.freeze(invocation.input.clone())?;
        let (mut operation, mut attempt) = self.operation_parts(&invocation, &frozen)?;
        if let Some(existing) = self.store.arm_external_operation(
            &invocation.task_invocation,
            &mut operation,
            &mut attempt,
        )? {
            return Ok(existing);
        }
        match self.run_operation(&frozen) {
            Ok(value) => self.record(&operation, &attempt, value, Some(OperationOutcome::Succeeded), if frozen.op == VersionOp::Diff { EffectStatus::None } else { EffectStatus::Complete }, false),
            Err(error) => self.record(
                &operation,
                &attempt,
                json!({"status":"rejected","code":"version_service_rejected","message":format!("{error:#}")}),
                Some(OperationOutcome::Failed),
                if frozen.op == VersionOp::Diff { EffectStatus::None } else { EffectStatus::Unknown },
                false,
            ),
        }
    }

    async fn reconcile(
        &self,
        task: &TaskRecord,
        operation_id: EntityId,
    ) -> Result<OperationRecord> {
        let operation = self.store.external_operation(operation_id)?;
        ensure!(
            operation.task_id == task.task_id && operation.operation_name == "workspace.version.v1",
            "original_workspace_version_operation_contract_mismatch"
        );
        if operation.state == OperationState::InFlight {
            let attempt = self.store.external_operation_attempt(operation_id)?;
            if attempt.dispatch_stage != AttemptDispatchStage::Ended {
                return self.record(
                    &operation,
                    &attempt,
                    json!({"status":"unknown","code":"receipt_unavailable","operation_id":operation_id,"message":"controller recovered without conclusive original evidence; the version operation was not replayed"}),
                    None,
                    EffectStatus::Unknown,
                    true,
                );
            }
        }
        Ok(operation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_wasm::HOME_GUEST_PATH;

    fn must<T, E: std::fmt::Display>(result: std::result::Result<T, E>) -> T {
        match result {
            Ok(value) => value,
            Err(error) => panic!("{error:#}"),
        }
    }

    fn fixture() -> (PathBuf, Arc<Store>, VersionServiceHandler) {
        let dir = std::env::temp_dir().join(format!("shenko-version-service-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap());
        let handler = VersionServiceHandler::new(
            store.clone(),
            VersionServiceConfig {
                home: dir.clone(),
                workspace: "main".into(),
                allowed_sources: BTreeSet::from(["main".into()]),
                allowed_targets: BTreeSet::new(),
                fork_prefix: "child-".into(),
                mount_bases: BTreeMap::new(),
                checkpoint_mounts: vec![(HOME_GUEST_PATH.into(), dir.clone())],
                installation_id: EntityId::new(),
                max_candidates: 4,
                max_diff_entries: 100,
            },
        )
        .unwrap();
        (dir, store, handler)
    }

    #[test]
    fn unauthorized_branch_and_fork_target_are_refused_before_access() {
        let (_dir, _store, handler) = fixture();
        let discard = handler
            .freeze(json!({
                "op": "discard",
                "branch": "main",
                "reason": "test"
            }))
            .unwrap();
        let error = handler.run_operation(&discard).unwrap_err();
        assert!(format!("{error:#}").contains("VERSION_SERVICE_FORBIDDEN"));

        let fork = handler
            .freeze(json!({
                "op": "fork",
                "branch": "main",
                "new_branch": "main",
                "reason": "test"
            }))
            .unwrap();
        let error = handler.run_operation(&fork).unwrap_err();
        assert!(format!("{error:#}").contains("VERSION_SERVICE_FORBIDDEN"));
        handler.authorize_target("child-admitted").unwrap();
        handler.authorize_source("child-admitted").unwrap();
    }

    #[test]
    fn mutations_require_a_reason_and_unknown_mounts_are_rejected() {
        let (_dir, _store, handler) = fixture();
        assert!(
            handler
                .freeze(json!({"op":"discard","branch":"main"}))
                .is_err()
        );
        assert!(
            handler
                .freeze(json!({"op":"diff","branch":"main","mount":"../escape"}))
                .is_err()
        );
    }

    #[tokio::test]
    async fn discard_writes_one_durable_receipt_and_reconcile_does_not_replay() {
        use shenko_types::{
            agent::CallContext,
            operation::AuthorityRef,
            store::WriteBatch,
            task::{DispatchEligibility, RunMode, TaskInvocation, TaskOwner, TaskState},
        };
        use shenko_wasm::mount::OwnedDir;

        let dir = std::env::temp_dir().join(format!("shenko-version-receipt-{}", EntityId::new()));
        must(std::fs::create_dir_all(&dir));
        let base = dir.join("base");
        must(std::fs::create_dir_all(&base));
        must(std::fs::write(base.join("state.txt"), b"base"));
        let store = Arc::new(must(Store::open(dir.join("shenko.db"), dir.join("cas"))));
        let owned = must(OwnedDir::admit_absolute(&dir));
        let branch = must(BranchStore::open(&owned, "main", "main"));
        let key = shenko_wasm::mount_key("/work");
        must(branch.mount(&owned, &key));
        let bases = BTreeMap::from([(key, base)]);
        let before = must(branch.commit_abs(&dir, &store.cas, &bases));
        let handler = must(VersionServiceHandler::new(
            store.clone(),
            VersionServiceConfig {
                home: dir.clone(),
                workspace: "main".into(),
                allowed_sources: BTreeSet::from(["main".into()]),
                allowed_targets: BTreeSet::from(["main".into()]),
                fork_prefix: "child-".into(),
                mount_bases: bases,
                checkpoint_mounts: vec![(HOME_GUEST_PATH.into(), dir.clone())],
                installation_id: EntityId::new(),
                max_candidates: 4,
                max_diff_entries: 100,
            },
        ));
        let input = json!({"op":"discard","branch":"main","reason":"receipt regression"});
        let input_ref = must(handler.seal(&input, "test-input"));
        let task_id = EntityId::new();
        let operation_id = EntityId::new();
        let invocation_id = EntityId::new();
        let agent_id = EntityId::new();
        let epoch = ControllerEpoch(1);
        let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
        let task = TaskRecord {
            record_schema_version: 1,
            task_id,
            task_revision: shenko_types::ids::TaskRevision(0),
            record_revision: RecordRevision(0),
            agent_id,
            conversation_id: agent_id,
            owner: TaskOwner::Task {
                id: EntityId::new(),
            },
            background: false,
            kind: "workspace.version".into(),
            definition_version: 1,
            implementation_ref: must(handler.descriptor()).implementation_ref,
            input_ref: input_ref.clone(),
            state: TaskState::Running {
                checkpoint_ref: None,
                invocation_id,
                mode: RunMode::Run,
                epoch,
            },
            abort_request: None,
            memos: serde_json::Map::new(),
            residual_case_ids: vec![],
            created_by_step_id: None,
            dispatch_eligibility: DispatchEligibility::Ready,
            no_progress_crashes: 0,
            first_run_at: None,
            terminal_at: None,
            created_commit: zero,
            updated_commit: zero,
        };
        let mut batch = WriteBatch::new();
        batch.task_upserts.push(task.clone());
        must(store.commit(batch));
        let invocation = TaskInvocation {
            task_id,
            task_revision: shenko_types::ids::TaskRevision(0),
            record_revision: RecordRevision(0),
            invocation_id,
            epoch,
            software_generation: RuntimeGeneration::default(),
            worker_id: EntityId::new(),
            node_id: EntityId::new(),
        };
        let mut context = CallContext::new_system(RuntimeGeneration::default());
        context.task_id = Some(task_id);
        context.invocation_id = Some(invocation_id);
        context.controller_epoch = epoch;
        let operation = must(
            handler
                .execute(NativeTaskInvocation {
                    context,
                    task_invocation: invocation,
                    task: task.clone(),
                    operation_id,
                    authority: AuthorityRef {
                        delegation_id: task_id,
                        delegation_revision: RecordRevision(0),
                        decision_ref: EntityId::new(),
                    },
                    input,
                    child_tools: None,
                    cancellation: Default::default(),
                })
                .await,
        );
        assert_eq!(operation.outcome, Some(OperationOutcome::Succeeded));
        let evidence = must(store.external_operation_evidence(operation_id));
        assert_eq!(evidence.len(), 1);
        let normalized = evidence[0]
            .normalized_ref
            .as_ref()
            .context("normalized receipt");
        let normalized = must(normalized);
        let receipt_bytes = must(store.cas.read_object(&normalized.digest));
        let receipt: Value = match serde_json::from_slice(&receipt_bytes) {
            Ok(value) => value,
            Err(error) => panic!("{error:#}"),
        };
        assert_eq!(receipt["status"], "ok");
        assert_eq!(receipt["op"], "discard");
        assert_ne!(must(branch.head_abs(&dir)), Some(before.id));
        let reconciled = must(handler.reconcile(&task, operation_id).await);
        assert_eq!(reconciled.operation_id, operation_id);
        let evidence_after = must(store.external_operation_evidence(operation_id));
        if evidence_after.len() != 1 {
            std::process::exit(1);
        }
    }
}
