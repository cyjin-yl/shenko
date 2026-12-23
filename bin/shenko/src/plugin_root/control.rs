//! Native access to the existing live WASI plugin lifecycle.
//!
//! The handle map owns Cordis teardown tokens only. Store remains the durable
//! authority and PluginRuntime remains the sole discovery/help registry.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_kernel::{
    Supervisor,
    task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation},
};
use shenko_store::Store;
use shenko_types::{
    commit::CommitRef,
    effect::{
        CancelContract, CheckpointContract, EffectActionKind, EffectContract,
        EffectContractBuilder, ExternalEffect, GuaranteeBasis, IdempotencyGuarantee,
        LifecycleContract, ResourceAccess,
    },
    evidence::{DecodeStatus, EvidenceReceipt, ObservationLevel},
    ids::{EntityId, LedgerSeq, RecordRevision},
    object::{ArtifactRef, Digest, ObjectRef, SchemaRef, VersionRef},
    operation::{
        AttemptDispatchStage, AttemptRecord, EffectStatus, OperationContractRef, OperationOutcome,
        OperationRecord, OperationState, ResourceBindings,
    },
    plugin_runtime::{CapabilityView, ModelVerification, NativeCapabilityDeclaration, PluginRootPhase, ProviderHealth},
    task::{ImplementationRef, TaskRecord},
};
use shenko_wasm::{ToolSource, WasiPluginInstallRequest};

use super::{LiveWasiPluginHandle, install_live_wasi_plugin};

const KIND: &str = "wasi.plugin.control";
const OPERATION: &str = "wasi.plugin.control.v1";
const CONTRACT: &[u8] = b"shenko.wasi.plugin.control/v1: verified artifact -> existing Node/Store/Cordis lifecycle; inspect original state; retire owned live fiber; no replay after uncertainty";
const PROMPT: &str = r#"安装、检查、撤下当前 Shenko 进程中的 WASI preview1 插件；使用既有 Node、Store 和实时 capability/help 目录。
install 输入：{"action":"install","name":"my-tool","version":"0.1.0","artifact_path":"/absolute/host/path/my-tool.wasm","expected_digest":"blake3:<64 hex>","source":{"uri":"file:///absolute/source","release":"0.1.0","provenance":"实际源码与构建证据"},"description":"用途","capabilities":{"declared":{}},"expected_sha256":"可选64位hex","license":"可选SPDX","evidence":[]}。artifact_path 必须是本机绝对路径的普通文件，最大 256 MiB；expected_digest 必须对应实际编译工件；capabilities 是需求不是授权，{ "declared":{} } 明确声明无额外需求，{} 明确表示未记录。entrypoint 固定为 /tools/<name>，安装自动激活 Node 环境。可省略 expected_sha256、license、evidence。本入口不生成或编译源码。
成功返回 installation_id、installed、record 及真实 provider/capability/help；只有 live=true 才已在当前进程发现。用 delegate:wasi.exec:2 {"tool":"my-tool@0.1.0","args":[],"mount_profile":"read_only"} 执行。安装不代表输出正确或已通过真实模型验收；status 分开报告 installed、discoverable、health 与 model_verification。
inspect 输入：{"action":"inspect","installation_id":"UUID"}。返回持久阶段、当前 runtime_state 和发现信息；runtime_absent 不能当作已就绪，重启后本接口不会盲目重新安装。
retire 输入：{"action":"retire","installation_id":"UUID","reason":"撤下原因","evidence":[]}。撤下本进程拥有的 Cordis fiber，禁用该工具并在未被后续安装替换时回滚环境；保留工件与历史回执。
安装或撤下出现 Unknown 时只检查原 operation/installation，不能自动重试；新操作不得用来猜测补做已发生的副作用。"#;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Input {
    Install {
        name: String,
        version: String,
        artifact_path: PathBuf,
        expected_digest: Digest,
        source: Box<ToolSource>,
        description: String,
        capabilities: Box<shenko_node::PackageDeclaration>,
        #[serde(default)]
        expected_sha256: Option<String>,
        #[serde(default)]
        license: Option<String>,
        #[serde(default)]
        evidence: Vec<ObjectRef>,
    },
    Inspect {
        installation_id: EntityId,
    },
    Retire {
        installation_id: EntityId,
        reason: String,
        #[serde(default)]
        evidence: Vec<ObjectRef>,
    },
}

impl Input {
    fn validate(&self) -> Result<()> {
        match self {
            Self::Install {
                name,
                version,
                artifact_path,
                expected_digest,
                description,
                capabilities,
                ..
            } => {
                shenko_wasm::validate_tool_name(name)?;
                ensure!(!version.trim().is_empty(), "plugin version cannot be empty");
                ensure!(
                    artifact_path.is_absolute(),
                    "artifact_path must be an absolute host path"
                );
                ensure!(
                    expected_digest.canonical_blake3_hex().is_some(),
                    "expected_digest must be a canonical blake3 identity"
                );
                ensure!(
                    !description.trim().is_empty(),
                    "plugin description cannot be empty"
                );
                if let Some(declared) = capabilities.capabilities() {
                    declared.validate()?;
                }
            }
            Self::Retire { reason, .. } => ensure!(
                !reason.trim().is_empty(),
                "retirement reason cannot be empty"
            ),
            Self::Inspect { .. } => {}
        }
        Ok(())
    }
}

/// Weak access to the existing host avoids registry -> handler -> registry
/// ownership cycles. Upgrading borrows exactly the original services for one
/// operation; it creates no registry or runtime generation.
struct Host {
    lifecycle: Weak<shenko_kernel::lifecycle::LifecycleState>,
    plugins: Weak<shenko_kernel::plugin::PluginRegistry>,
    runtime: Weak<shenko_kernel::runtime::PluginRuntime>,
    hooks: Weak<shenko_kernel::hooks::HookRegistry>,
    policy: Weak<shenko_kernel::policy::PluginPolicyRegistry>,
    errors: Weak<shenko_kernel::errors::ErrorObservation>,
}

impl Host {
    fn new(host: &Supervisor) -> Self {
        Self {
            lifecycle: Arc::downgrade(&host.lifecycle),
            plugins: Arc::downgrade(&host.plugins),
            runtime: Arc::downgrade(&host.runtime),
            hooks: Arc::downgrade(&host.hooks),
            policy: Arc::downgrade(&host.policy),
            errors: Arc::downgrade(&host.errors),
        }
    }

    fn upgrade(&self) -> Result<Supervisor> {
        let host = Supervisor {
            lifecycle: self
                .lifecycle
                .upgrade()
                .context("plugin host was dropped")?,
            plugins: self.plugins.upgrade().context("plugin host was dropped")?,
            runtime: self.runtime.upgrade().context("plugin host was dropped")?,
            hooks: self.hooks.upgrade().context("plugin host was dropped")?,
            policy: self.policy.upgrade().context("plugin host was dropped")?,
            errors: self.errors.upgrade().context("plugin host was dropped")?,
        };
        ensure!(!host.is_shutdown(), "plugin host is shutting down");
        Ok(host)
    }
}

struct OwnedPlugin {
    handle: LiveWasiPluginHandle,
    // Once started, a fresh operation cannot repeat an uncertain retirement.
    retirement_operation: Option<EntityId>,
}

pub struct WasiPluginControlHandler {
    store: Arc<Store>,
    data_dir: PathBuf,
    host: Host,
    // Serializes installation/environment mutations and retains the exact
    // fiber tokens needed by retire. Never used as a discovery catalog.
    owned: tokio::sync::Mutex<HashMap<EntityId, OwnedPlugin>>,
}

impl WasiPluginControlHandler {
    pub fn new(supervisor: &Supervisor, store: Arc<Store>, data_dir: PathBuf) -> Self {
        Self {
            store,
            data_dir,
            host: Host::new(supervisor),
            owned: tokio::sync::Mutex::new(HashMap::new()),
        }
    }

    fn plugin_id() -> EntityId {
        EntityId::derived("shenko.native-definition/v1", KIND.as_bytes())
    }

    fn seal<T: Serialize>(&self, value: &T, schema: &str) -> Result<ObjectRef> {
        match self.store.cas.seal_object(
            &serde_json::to_vec(value)?,
            "application/json",
            "wasi-plugin-control",
            schema,
            1,
        ) {
            Ok(sealed) => Ok(sealed.object),
            Err(error) => {
                self.store.close_external_writer();
                Err(error.into())
            }
        }
    }

    fn snapshot(&self, host: &Supervisor, installation_id: EntityId, owned: bool) -> Result<Value> {
        let record = self
            .store
            .plugin_root_record(installation_id)?
            .context("PLUGIN_ROOT_UNKNOWN_INSTALLATION")?;
        let providers: Vec<_> = record
            .identity
            .provider_ids
            .iter()
            .filter_map(|id| host.runtime.provider(id))
            .collect();
        let capabilities: Vec<_> = record
            .identity
            .capability_ids
            .iter()
            .filter_map(|id| host.runtime.capability(id))
            .collect();
        let help: Vec<_> = record
            .identity
            .capability_ids
            .iter()
            .filter_map(|id| host.runtime.help(id))
            .collect();
        let live = record.admits_new_calls(&host.lifecycle.generation)
            && providers.len() == record.identity.provider_ids.len()
            && providers.iter().all(|p| {
                p.plugin_id == record.identity.plugin_id
                    && p.implementation == record.identity.implementation
            })
            && capabilities.len() == record.identity.capability_ids.len()
            && capabilities
                .iter()
                .all(|c| c.enabled && c.plugin_id == record.identity.plugin_id)
            && help.len() == record.identity.capability_ids.len()
            && help
                .iter()
                .all(|h| h.implementation == record.identity.implementation);
        let absent = providers.is_empty() && capabilities.is_empty() && help.is_empty();
        let runtime_state = if live {
            "live"
        } else if !absent {
            "runtime_mismatch"
        } else if record.phase == PluginRootPhase::Retired {
            "retired"
        } else {
            "runtime_absent"
        };
        let status = installation_status(record.phase, runtime_state, &capabilities);
        Ok(json!({
            "installation_id": installation_id, "record": record,
            "runtime_generation": host.lifecycle.generation, "runtime_state": runtime_state,
            "live": live, "owns_live_fiber": owned, "providers": providers,
            "capabilities": capabilities, "help": help,
            "status": status,
            "registry_revision": host.runtime.revision(),
            "recovery": if runtime_state == "runtime_absent" { Some("inspect original lifecycle and operation evidence; no automatic reinstall or replay") } else { None },
        }))
    }

    async fn apply(
        &self,
        host: &Supervisor,
        input: &Input,
        input_ref: &ObjectRef,
        operation_id: EntityId,
        owned: &mut HashMap<EntityId, OwnedPlugin>,
        mutating_started: &mut bool,
    ) -> Result<Value> {
        match input {
            Input::Install {
                name,
                version,
                artifact_path,
                expected_digest,
                source,
                description,
                capabilities,
                expected_sha256,
                license,
                evidence,
            } => {
                if let Some(entry) = owned.values().find(|h| h.handle.installed.name == *name) {
                    ensure!(entry.retirement_operation.is_none(), "WASI_PLUGIN_RETIRE_PENDING: inspect original retirement operation {:?}", entry.retirement_operation);
                    let handle = &entry.handle;
                    ensure!(
                        handle.installed.version == *version
                            && handle.installed.digest == *expected_digest
                            && handle.installed.capabilities.normalized()
                                == capabilities.normalized(),
                        "WASI_PLUGIN_LIVE_CONFLICT: retire the existing installation before changing its artifact or declaration"
                    );
                    let mut result = self.snapshot(host, handle.installation_id, true)?;
                    ensure!(
                        result["live"] == true,
                        "WASI_PLUGIN_RUNTIME_ABSENT: inspect the original installation; do not reinstall blindly"
                    );
                    result["installed"] = serde_json::to_value(&handle.installed)?;
                    result["reused_live_installation"] = json!(true);
                    return Ok(result);
                }
                let capability_id = format!("wasi.tool.{name}");
                ensure!(
                    host.runtime.provider(&capability_id).is_none()
                        && host.runtime.capability(&capability_id).is_none(),
                    "WASI_PLUGIN_LIVE_CONFLICT: capability is already owned by another live fiber"
                );
                if let Some(existing) = self
                    .store
                    .active_plugin_root_for_unit(&format!("tool.{name}"))?
                {
                    anyhow::bail!(
                        "WASI_PLUGIN_RECONCILIATION_REQUIRED: installation {} is {:?}; inspect original evidence instead of repeating installation",
                        existing.installation_id,
                        existing.phase
                    );
                }
                // Node opening may repair a projection. From this point any
                // failure can have durable effects and must stay Unknown.
                *mutating_started = true;
                let mut node = crate::node_sync::open_node(&self.data_dir, &self.store)?;
                ensure!(
                    !node
                        .tool_unit_facts()?
                        .iter()
                        .any(|fact| fact.unit_id == format!("tool.{name}")
                            && fact.current
                            && fact.enabled),
                    "WASI_PLUGIN_RECONCILIATION_REQUIRED: an enabled Node unit has no owned live fiber; inspect the original install operation before adopting it"
                );
                let mut evidence = evidence.clone();
                evidence.push(input_ref.clone());
                let handle = install_live_wasi_plugin(
                    host,
                    &self.store,
                    &mut node,
                    &self.data_dir.join("tools"),
                    &WasiPluginInstallRequest {
                        name: name.clone(),
                        version: version.clone(),
                        entrypoint: format!("/tools/{name}"),
                        source: source.as_ref().clone(),
                        license: license.clone(),
                        expected_digest: Some(expected_digest.clone()),
                        expected_sha256: expected_sha256.clone(),
                        artifact_path: artifact_path.clone(),
                        capabilities: capabilities.as_ref().clone(),
                        sync_environment: true,
                    },
                    description.clone(),
                    evidence,
                )
                .await?;
                let installation_id = handle.installation_id;
                let installed = serde_json::to_value(&handle.installed)?;
                owned.insert(installation_id, OwnedPlugin { handle, retirement_operation: None });
                let mut result = self.snapshot(host, installation_id, true)?;
                ensure!(
                    result["live"] == true,
                    "WASI_PLUGIN_ATTACH_UNOBSERVED: preserve original installation and reconcile"
                );
                result["installed"] = installed;
                result["reused_live_installation"] = json!(false);
                Ok(result)
            }
            Input::Inspect { installation_id } => {
                let mut result = self.snapshot(host, *installation_id, owned.contains_key(installation_id))?;
                if let Some(original) = owned.get(installation_id).and_then(|entry| entry.retirement_operation) {
                    result["retirement_operation_id"] = json!(original);
                    result["recovery"] = json!("inspect the original retirement operation; a fresh operation cannot repeat uncertain cleanup");
                }
                Ok(result)
            }
            Input::Retire {
                installation_id,
                reason,
                evidence,
            } => {
                let before =
                    self.snapshot(host, *installation_id, owned.contains_key(installation_id))?;
                if before["runtime_state"] == "retired" && !owned.contains_key(installation_id) {
                    return Ok(before);
                }
                let entry = owned.get_mut(installation_id).context("WASI_PLUGIN_FIBER_NOT_OWNED: this process cannot claim a previous process's cleanup; inspect original lifecycle evidence")?;
                ensure!(entry.retirement_operation.is_none(), "WASI_PLUGIN_RETIRE_PENDING: inspect original retirement operation {:?}", entry.retirement_operation);
                entry.retirement_operation = Some(operation_id);
                *mutating_started = true;
                let mut node = crate::node_sync::open_node(&self.data_dir, &self.store)?;
                let mut evidence = evidence.clone();
                evidence.push(input_ref.clone());
                entry.handle
                    .retire_and_rollback(host, &self.store, &mut node, reason.clone(), evidence)
                    .await?;
                owned.remove(installation_id);
                let result = self.snapshot(host, *installation_id, false)?;
                ensure!(
                    result["runtime_state"] == "retired"
                        && result["providers"].as_array().is_some_and(Vec::is_empty)
                        && result["capabilities"].as_array().is_some_and(Vec::is_empty)
                        && result["help"].as_array().is_some_and(Vec::is_empty),
                    "WASI_PLUGIN_RETIRE_UNOBSERVED: preserve original retirement and reconcile"
                );
                Ok(result)
            }
        }
    }

    fn observe(
        &self,
        operation: &OperationRecord,
        attempt: &AttemptRecord,
        value: &Value,
        outcome: Option<OperationOutcome>,
        effect: EffectStatus,
    ) -> Result<OperationRecord> {
        let raw = self.seal(value, "wasi-plugin-control-result")?;
        let verified = outcome == Some(OperationOutcome::Succeeded);
        self.store.record_external_evidence(
            operation.operation_id,
            attempt.attempt_id,
            EvidenceReceipt {
                record_schema_version: 1,
                receipt_id: EntityId::new(),
                operation_id: Some(operation.operation_id),
                attempt_id: Some(attempt.attempt_id),
                source_id: OPERATION.into(),
                source_instance_id: attempt.node_id.to_string(),
                source_event_key: Some(format!("wasi-plugin-control:{}", attempt.attempt_id)),
                producer_epoch: Some(attempt.epoch.0),
                producer_schema_version: Some("1".into()),
                raw_ref: raw.clone(),
                decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
                decode_status: DecodeStatus::Decoded,
                observation_level: verified.then_some(ObservationLevel::PostconditionVerified),
                normalized_ref: Some(raw),
                observed_at: Some(chrono::Utc::now()),
                received_commit: operation.prepared_commit,
            },
            outcome,
            effect,
        )
    }

    async fn run(&self, mut invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        let input: Input = serde_json::from_value(std::mem::take(&mut invocation.input))?;
        input.validate()?;
        let input_ref = self.seal(&input, "wasi-plugin-control-input")?;
        let resource = self.seal(
            &ResourceBindings {
                provider: KIND.into(),
                account_identity: String::new(),
                runtime_node: invocation.task_invocation.node_id.to_string(),
                mount_generation: 0,
                capability_level: "installation_lifecycle".into(),
                extra: json!({"data_dir": self.data_dir}),
            },
            "wasi-plugin-control-binding",
        )?;
        let acceptance = self.seal(&"observe original durable root and exact live provider/capability/help; retirement retains history", "wasi-plugin-control-acceptance")?;
        let retry = self.seal(
            &"no automatic replay after T1; inspect original operation and plugin root",
            "wasi-plugin-control-retry",
        )?;
        let version = VersionRef {
            artifact: ArtifactRef {
                digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                locator: "builtin:wasi-plugin-control-v1".into(),
            },
            symbol: KIND.into(),
            schema: SchemaRef {
                name: "wasi-plugin-control-result".into(),
                major: 1,
                digest: shenko_kernel::native_artifact::native_schema_digest(
                    "wasi-plugin-control-result",
                    1,
                ),
            },
        };
        let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
        let mut operation = OperationRecord {
            record_schema_version: 1,
            operation_id: invocation.operation_id,
            record_revision: RecordRevision(0),
            task_id: invocation.task_invocation.task_id,
            logical_key: "native-handler".into(),
            operation_name: OPERATION.into(),
            input_schema_version: 1,
            output_schema_version: 1,
            final_input_ref: input_ref.clone(),
            input_digest: input_ref.digest.clone(),
            contract_ref: OperationContractRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: version.artifact.digest.clone(),
                contract_digest: Digest::blake3(CONTRACT),
                receipt_reader_ref: version.clone(),
            },
            resource_bindings_ref: resource,
            authority_ref: invocation.authority,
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
        let mut attempt = AttemptRecord {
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
        if let Some(existing) = self.store.arm_native_operation_for_dispatch(
            &invocation.task_invocation,
            &mut operation,
            &mut attempt,
        )? {
            return Ok(existing);
        }
        let mut owned = self.owned.lock().await;
        if invocation.cancellation.is_cancelled() {
            return self.observe(
                &operation,
                &attempt,
                &json!({"error":"cancelled before lifecycle mutation","effect_started":false}),
                Some(OperationOutcome::Interrupted),
                EffectStatus::None,
            );
        }
        let mut started = false;
        let result = match self.host.upgrade() {
            Ok(host) => {
                self.apply(&host, &input, &input_ref, invocation.operation_id, &mut owned, &mut started)
                    .await
            }
            Err(error) => Err(error),
        };
        match result {
            Ok(value) => self.observe(&operation, &attempt, &value, Some(OperationOutcome::Succeeded), if started { EffectStatus::Complete } else { EffectStatus::None }),
            Err(error) => self.observe(&operation, &attempt, &json!({"error":format!("{error:#}"),"effect_started":started,
                "recovery":"inspect original operation and plugin-root evidence; never automatically reinstall or repeat retirement"}),
                if started { None } else { Some(OperationOutcome::Failed) }, if started { EffectStatus::Unknown } else { EffectStatus::None }),
        }
    }
}

fn installation_status(
    phase: PluginRootPhase,
    runtime_state: &str,
    capabilities: &[CapabilityView],
) -> Value {
    let health = match runtime_state {
        "live" => ProviderHealth::Healthy,
        "retired" => ProviderHealth::Unavailable,
        _ => ProviderHealth::Degraded,
    };
    let model_verification = if capabilities.is_empty() {
        ModelVerification::Unverified
    } else {
        let first = &capabilities[0].model_verification;
        if capabilities.iter().all(|capability| &capability.model_verification == first) {
            first.clone()
        } else {
            ModelVerification::Unverified
        }
    };
    json!({
        "installed": matches!(phase, PluginRootPhase::Published | PluginRootPhase::Attached),
        "discoverable": runtime_state == "live",
        "health": health.as_str(),
        "model_verification": model_verification,
    })
}

#[async_trait]
impl NativeTaskHandler for WasiPluginControlHandler {
    fn purpose(&self) -> Option<&'static str> { Some("学习与补全能力") }
    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: KIND.into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-child/1".into(),
            authority_refs: vec!["wasi.plugin.lifecycle/v1".into()],
            prompt_section: Some(PROMPT.into()),
        })
    }

    // Once T1 has committed, cancellation must not drop a future between
    // Node import and live publication, or between fiber cleanup and receipt.
    fn joins_execution_on_cancel(&self) -> bool {
        true
    }

    fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
        let descriptor = self.descriptor()?;
        Ok(vec![EffectContractBuilder::new(Self::plugin_id(), descriptor.implementation(), OPERATION, 1)
            .resource("node_installation", self.data_dir.to_string_lossy(), ResourceAccess::ReadWrite)
            .resource("wasm_artifact", "frozen artifact_path", ResourceAccess::Read)
            .resource("plugin_runtime", "current Supervisor", ResourceAccess::ReadWrite)
            .action(EffectActionKind::Cancel).idempotency(IdempotencyGuarantee::None)
            .external_effect(ExternalEffect { kind: "plugin_lifecycle".into(), description: "seals WASI bytes, imports/enables a Node unit and attaches or retires its real Cordis fiber".into(), reversible: false, compensation_possible: true })
            .cancel(CancelContract { can_cancel_before_start: true, can_cancel_in_flight: false, cancel_confirms_stopped: false, may_have_partial_effect: true })
            .checkpoint(CheckpointContract { capturable: vec!["durable plugin-root admissions and operation evidence".into()], excluded: vec!["process-local Cordis fiber".into()], coordinated: false, consistency: "committed lifecycle facts".into() })
            .lifecycle(LifecycleContract { on_upgrade: "inspect retained roots and actual runtime; never replay installation".into(), on_uninstall: "Cordis withdraws generation-owned providers and help; durable receipts remain readable".into(), on_crash: "partial Node/Store/live publication stays Unknown until original evidence resolves it".into(), receipt_readable_after_removal: true })
            .basis(GuaranteeBasis::ClaimOnly).build()])
    }

    fn capabilities(&self) -> Vec<NativeCapabilityDeclaration> {
        vec![NativeCapabilityDeclaration { capability_id: "native.wasi.plugin.control".into(), version: "1".into(),
            description: "Install, inspect and retire verified WASI plugins through the current runtime lifecycle".into(),
            usage: Some(format!("delegate:{KIND}:1 {{\"action\":\"install|inspect|retire\",...}}; inspect this definition's schema help for exact fields")) }]
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        self.run(invocation).await
    }

    async fn reconcile(
        &self,
        task: &TaskRecord,
        operation_id: EntityId,
    ) -> Result<OperationRecord> {
        let operation = self.store.external_operation(operation_id)?;
        ensure!(
            operation.task_id == task.task_id && operation.operation_name == OPERATION,
            "original_operation_contract_mismatch"
        );
        // Even Attached is not proof this attempt published it, and an absent
        // runtime is not proof Node import never happened. Return the original
        // E1 (or unresolved T1) without manufacturing a second lifecycle action.
        Ok(operation)
    }
}

/// Shared by startup and the native-entry lifecycle test.
pub async fn install(supervisor: &Supervisor, store: &Arc<Store>, data_dir: &Path) -> Result<()> {
    let handler: Arc<dyn NativeTaskHandler> = Arc::new(WasiPluginControlHandler::new(
        supervisor,
        Arc::clone(store),
        data_dir.to_path_buf(),
    ));
    supervisor
        .spawn(shenko_subject::NativeTaskHandlerPlugin, handler)
        .await?;
    Ok(())
}

#[cfg(test)]
mod installation_status_tests {
    use super::*;

    fn capability(verification: ModelVerification) -> CapabilityView {
        CapabilityView {
            capability_id: "test.wasi.capability".into(),
            version: "1".into(),
            description: "test".into(),
            plugin_id: EntityId::new(),
            provider_id: None,
            enabled: true,
            model_verification: verification,
        }
    }

    fn evidence() -> ObjectRef {
        let digest = Digest::blake3(b"wasi-model-verification-evidence");
        ObjectRef {
            digest: digest.clone(),
            bytes: 1,
            media_type: "application/json".into(),
            store_namespace: "test".into(),
            locator: "evidence:rubric".into(),
            codec: SchemaRef {
                name: "model-verification-v1".into(),
                major: 1,
                digest,
            },
        }
    }

    #[test]
    fn installation_is_not_model_verification() {
        let installed = installation_status(PluginRootPhase::Attached, "live", &[]);
        assert_eq!(installed["installed"], json!(true));
        assert_eq!(installed["discoverable"], json!(true));
        assert_eq!(installed["health"], json!("healthy"));
        assert_eq!(installed["model_verification"], json!({"state":"unverified"}));

        let absent = installation_status(PluginRootPhase::Attached, "runtime_absent", &[]);
        assert_eq!(absent["health"], json!("degraded"));
        assert_eq!(absent["discoverable"], json!(false));

        let verified = installation_status(
            PluginRootPhase::Attached,
            "live",
            &[capability(ModelVerification::Verified {
                evidence_ref: evidence(),
                rubric_version: 1,
            })],
        );
        assert_eq!(verified["model_verification"], json!({
            "state":"verified", "evidence_ref":serde_json::to_value(evidence()).unwrap(), "rubric_version":1
        }));
    }
}
