//! Native finite-child registry and dispatcher on the pinned Cordis lifecycle.
//! Model output can request a definition, but only this typed Service creates
//! CallContext/authority. Natural-language goals are not executable definitions.
//!
//! Dispatch is claim-driven: `run_once` only reads durable candidates, performs
//! the synchronous CAS claim and spawns a bounded managed execution. Slow or
//! unknown handlers no longer hold the dispatcher pass hostage, so a finished
//! short child can project its T2/result while a long child is still running.
//! Candidates are visited in least-recent-admission order, so a wave of
//! repeatedly unresolved reconciliations cannot recapture every worker slot
//! and starve a later ready child. Worker lifetime is bound to the Cordis
//! teardown registered by `NativeChildPlugin`: shutdown closes admission and
//! signals/joins actual executions before it returns, independent of any retained
//! `Arc<NativeChildService>`.
//! Spawning never escapes the store contract: the claim fences task identity
//! before any handler code runs, a rejected/late completion only leaves a
//! durable park, and restart recovery is unchanged because a `Running` task
//! whose owner died is reconciled from its own memos, never from task handles.
use anyhow::{Result, ensure};
use async_trait::async_trait;
use cordis_core::{Context, InjectSpec, Plugin, Service};
use parking_lot::RwLock;
use shenko_store::{
    Store, TaskCancellation,
    intents::TASK_CANCEL_CONTRACT,
    child::{
        COGNITION_IMPORTED, NATIVE_ASSIGNMENT, NATIVE_CHILD, NATIVE_INPUT, NATIVE_OPERATION_ID, NATIVE_RECOVERY,
        NativeTaskClaim, memo_flag, memo_uuid, park_reason,
    },
};
use shenko_types::{
    agent::CallContext,
    ids::{EntityId, RecordRevision, RuntimeGeneration},
    object::Digest,
    effect::EffectContract,
    operation::{AuthorityRef, OperationOutcome, OperationRecord, OperationState, ResourceBindings},
    output::TaskCancelSpec,
    task::*,
};
use crate::not_executed;
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap, VecDeque},
    convert::Infallible,
    sync::{Arc, OnceLock},
};

/// A slow child may keep a bounded number of managed executions alive; the
/// dispatcher itself is never one of them.
const MAX_INFLIGHT_EXECUTIONS: usize = 8;
/// Upper bound on armed-or-queued model children swept when an interactive
/// request asks the background to yield.
const YIELD_SCAN_LIMIT: usize = 256;

enum WorkerJob {
    /// Fresh T1 claim: run the handler, then settle the resolved operation.
    Execute {
        claim: NativeTaskClaim,
        invocation: NativeTaskInvocation,
    },
    /// Recovery settlement: query the original provider handle/receipt only,
    /// then claim the same operation settlement-only. No replay happens here.
    Settle {
        task: TaskRecord,
        operation_id: EntityId,
        implementation: ImplementationRef,
    },
}

struct Worker {
    inline: bool,
    task_id: EntityId,
    claim: Arc<OnceLock<ManagedClaim>>,
    cancellation: tokio_util::sync::CancellationToken,
    handle: tokio::task::JoinHandle<()>,
}

#[derive(Debug, Clone, Copy)]
struct ManagedClaim {
    task_id: EntityId,
    invocation_id: EntityId,
    operation_id: EntityId,
}

impl From<&NativeTaskClaim> for ManagedClaim {
    fn from(claim: &NativeTaskClaim) -> Self {
        Self { task_id: claim.task.task_id, invocation_id: claim.invocation.invocation_id,
            operation_id: claim.operation_id }
    }
}

/// In-memory worker bookkeeping: live handles and shutdown state. Durable
/// claim/park records remain the only dispatch truth — nothing here survives
/// restart or decides recovery.
#[derive(Default)]
struct Executions {
    workers: HashMap<EntityId, Worker>,
    finished: VecDeque<ManagedClaim>,
    /// Once closed no new claim or worker may be created; Cordis teardown sets
    /// this before joining in-flight workers so `stop()` is the barrier.
    closed: bool,
    /// Monotonic counter bumped by every `reopen` (i.e. every `apply`). A
    /// teardown effect captured at epoch N is stale once a newer apply ran —
    /// it must not close a freshly reactivated service.
    apply_epoch: u64,
}

/// One candidate's dispatch outcome within a pass.
enum Visit {
    /// Durable state advanced (claim, park, settlement or spawn).
    Progressed,
    /// Checked but nothing to do (invisible, not-yet-eligible, fenced...).
    Skipped,
    /// Worker budget exhausted — the scan must pause HERE so the cursor
    /// stays at the last visited candidate and this one is retried first
    /// next pass. Never skip past it.
    NoCapacity,
}

/// A synchronous claim has no managed worker to finish it. Even if its
/// underlying error is fresh preparation drift, it cannot be deferred until
/// this exact claim has been durably parked or lifecycle recovery takes over.
#[derive(Debug, thiserror::Error)]
#[error("durable parking of native claim {0} was not confirmed; runtime recovery is required")]
pub(crate) struct NativeClaimNeedsRecovery(pub(crate) EntityId);

/// Why a worker admission check may refuse a candidate.
enum Admission {
    /// A slot is free and no worker owns this task.
    Open,
    /// This task already has a live managed execution — a Skip, not a global
    /// capacity failure: later candidates must still be visited.
    AlreadyManaged,
    /// Every worker slot is occupied; the scan must pause at this candidate.
    Full,
    /// Teardown closed admission; treated as capacity-blocked.
    Closed,
}

// The handler contract itself is kernel interface
// and it has exactly one owner: `shenko_kernel::task`. This module owns the
// registry that runs the contract, not the contract itself.
use shenko_kernel::task::{
    ChildToolCall, ChildToolOutcome, ChildToolRuntime, NativeTaskDescriptor, NativeTaskHandler,
    NativeEffectContractMismatch, NativeTaskDeferred, NativeTaskInvocation,
    execute_native_handler_with_contracts, validated_effect_contracts,
};

/// The runtime handle handed to a child. It is the very service that owns
/// the registry, so a child calls the same handlers the subject can call.
pub struct NativeToolRuntime {
    service: Arc<NativeChildService>,
}

#[async_trait]
impl ChildToolRuntime for NativeToolRuntime {
    fn offered_tools(
        &self,
        allowed: &[shenko_types::output::ModelChildTool],
    ) -> Vec<shenko_types::tool::OfferedTool> {
        self.service.offered_tools(Some(allowed))
    }

    fn subject_tools(&self) -> Vec<shenko_types::output::ModelChildTool> {
        let registry = self.service.registry.read();
        registry.current.iter()
            .filter(|(definition, digest)| registry.subject_calls_directly(definition, digest))
            .map(|((kind, version), _)| shenko_types::output::ModelChildTool { kind: kind.clone(), definition_version: *version })
            .collect()
    }

    fn shell_tools(
        &self,
        allowed: &[shenko_types::output::ModelChildTool],
    ) -> Vec<shenko_kernel::task::ShellTool> {
        let mut names = std::collections::HashSet::new();
        allowed
            .iter()
            .filter_map(|tool| {
                let registered = self.service.handler(&tool.kind, tool.definition_version)?;
                // A tool whose name is not free is still called by its kind.
                let command = registered.handler.shell_command().filter(|command| {
                    command.validate().is_ok() && names.insert(command.name.clone())
                });
                Some(shenko_kernel::task::ShellTool {
                    kind: tool.kind.clone(),
                    version: tool.definition_version,
                    command,
                    input_schema: registered.handler.input_schema(),
                })
            })
            .collect()
    }

    fn installed_tools(&self) -> Vec<shenko_types::output::ModelChildTool> {
        let registry = self.service.registry.read();
        registry
            .current
            .keys()
            .map(|(kind, version)| shenko_types::output::ModelChildTool {
                kind: kind.clone(),
                definition_version: *version,
            })
            .collect()
    }

    async fn call_tool(
        &self,
        call: &ChildToolCall,
        parent: &TaskRecord,
        authority: &AuthorityRef,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<ChildToolOutcome> {
        self.service.call_tool_cancellable(call, parent, authority, cancellation).await
    }
}

#[derive(Clone)]
struct RegisteredHandler {
    epoch: u64,
    /// Historical receipt reader only: never discoverable or executable.
    recovery_only: bool,
    descriptor: NativeTaskDescriptor,
    contracts: Arc<[EffectContract]>,
    handler: Arc<dyn NativeTaskHandler>,
}

#[derive(Default)]
struct RegistryState {
    revision: u64,
    handlers: BTreeMap<(String, u32, Digest), RegisteredHandler>,
    /// Only the explicitly selected installation accepts new calls. Older
    /// still-installed artifacts remain available for their frozen tasks.
    current: BTreeMap<(String, u32), Digest>,
    retained_artifacts: BTreeSet<Digest>,
}

impl RegistryState {
    /// What the subject can put into `tools` of a model child, from the
    /// registry itself. The subject has no other place to read these names,
    /// and a plugin can add one at any time.
    fn grantable_tools(&self) -> String {
        let mut list = String::new();
        for (definition @ (kind, version), digest) in &self.current {
            // The subject has the shell itself, and a child needs it as well.
            if self.subject_calls_directly(definition, digest) && kind != crate::output::SHELL_KIND { continue; }
            let Some(registered) = self.handlers.get(&(kind.clone(), *version, digest.clone())) else { continue; };
            let usage = registered.descriptor.prompt_section.as_deref().unwrap_or_default();
            let usage = usage.strip_prefix(kind.as_str()).unwrap_or(usage);
            let usage = usage.strip_prefix(&format!("/v{version}")).unwrap_or(usage);
            list.push_str(&format!("\n- {kind} {version}：{}", first_sentence(usage)));
        }
        if list.is_empty() { list } else {
            format!("\n现在已安装、可以写进 tools 的能力（kind、definition_version：用途；child 会看到完整用法）：{list}")
        }
    }

    /// What the subject calls itself, also from its own shell. Every other
    /// installed kind is reached by granting it to a model child.
    fn subject_calls_directly(&self, definition: &(String, u32), digest: &Digest) -> bool {
        let kind = definition.0.as_str();
        kind == crate::model_child::MODEL_CHILD_KIND || crate::output::subject_delegable_kind(kind)
            || self.handlers.get(&(definition.0.clone(), definition.1, digest.clone()))
                .is_some_and(|registered| registered.handler.subject_calls_directly())
    }
}

/// The first sentence of a tool's usage text, without the JSON of its input,
/// cut to a line of a list.
fn first_sentence(usage: &str) -> String {
    const MAX_CHARS: usize = 100;
    let mut line = usage.trim().lines().next().unwrap_or_default();
    // Some usages put their input before what they do.
    if line.starts_with('{') {
        let mut depth = 0_usize;
        let end = line.char_indices().find(|(_, c)| {
            match c { '{' => depth += 1, '}' => depth -= 1, _ => {} }
            depth == 0
        });
        line = end.map_or("", |(at, _)| line[at + 1..].trim_start());
    }
    let end = line.char_indices().find(|(at, c)| match c {
        '。' | '；' | '：' | '{' => true,
        '.' => line[at + 1..].starts_with(' '),
        _ => false,
    }).map_or(line.len(), |(at, _)| at);
    let sentence = line[..end].trim_end();
    match sentence.char_indices().nth(MAX_CHARS) {
        Some((cut, _)) => format!("{}…", &sentence[..cut]),
        None => sentence.to_owned(),
    }
}

/// The one native runtime registry. It is published/withdrawn by Cordis, not by
/// a model-facing tool schema or a second in-memory service locator.
pub struct NativeChildService {
    store: Arc<Store>,
    generation: RuntimeGeneration,
    instance_id: EntityId,
    registry: RwLock<RegistryState>,
    run_lock: Arc<tokio::sync::Mutex<()>>,
    /// Handles of spawned managed executions, keyed by task identity. A task
    /// with a live worker is already `Running` in the store; the handle only
    /// bounds local concurrency and drives settlement, it is never the source
    /// of truth for recovery. The same lock guards the shutdown flag.
    executions: parking_lot::Mutex<Executions>,
    /// In-memory dispatch scan over (created_at, task_id). `upper` bounds the
    /// round so arriving later work cannot postpone wraparound; neither value
    /// is a completion watermark and neither survives a restart. The cursor
    /// only advances over candidates a pass actually visited, so a full
    /// worker budget pauses the scan instead of skipping unseen work.
    scan: std::sync::Mutex<ScanState>,
    // 容量耗尽可暂停派发游标，不能同时暂停超时和交付检查。
    sweep: parking_lot::Mutex<ScanState>,
    yield_scan_cursor: parking_lot::Mutex<Option<(String, EntityId)>>,
    tool_timeout: std::time::Duration,
    worker_runtime: OnceLock<tokio::runtime::Handle>,
}

#[derive(Default)]
struct ScanState {
    cursor: Option<(String, EntityId)>,
    upper: Option<(String, EntityId)>,
}

impl Service for NativeChildService {
    const NAME: &'static str = "shenko.child.native/v1";
}

impl NativeChildService {
    pub fn new(store: Arc<Store>, generation: RuntimeGeneration) -> Self {
        Self {
            store,
            generation,
            instance_id: EntityId::new(),
            registry: RwLock::new(RegistryState::default()),
            run_lock: Arc::new(tokio::sync::Mutex::new(())),
            executions: parking_lot::Mutex::new(Executions::default()),
            scan: std::sync::Mutex::new(ScanState::default()),
            sweep: Default::default(),
            yield_scan_cursor: parking_lot::Mutex::new(None),
            tool_timeout: std::time::Duration::from_secs(std::env::var("SHENKO_NATIVE_TOOL_TIMEOUT_SECS")
                .ok().and_then(|v| v.parse().ok()).filter(|v| (1..=86400).contains(v)).unwrap_or(900)),
            worker_runtime: OnceLock::new(),
        }
    }

    pub fn with_tool_timeout(mut self, timeout: std::time::Duration) -> Self {
        self.tool_timeout = timeout;
        self
    }

    /// Workers run here even when another runtime, such as the one that serves
    /// browsers, admits the task. They outlive the request that started them.
    pub fn run_workers_on(&self, runtime: tokio::runtime::Handle) {
        let _ = self.worker_runtime.set(runtime);
    }

    /// Retain the built-in implementation before strategy discovery begins.
    /// Hashing and sealing the executable are blocking disk operations; doing
    /// them here keeps a live policy/tool installation from stalling its Tokio
    /// worker for the full size of the executable.
    pub async fn retain_builtin_artifact(self: &Arc<Self>) -> Result<()> {
        let service = Arc::clone(self);
        tokio::task::spawn_blocking(move || -> Result<()> {
            let artifact = shenko_kernel::native_artifact::running_native_artifact()?;
            if service.registry.read().retained_artifacts.contains(&artifact.digest()) {
                return Ok(());
            }
            service.retain_running_artifact(artifact)
        })
        .await?
    }

    /// Retain the executing artifact as a recovery root. A restart of the same
    /// build re-admits the object already in the CAS (verified in place)
    /// instead of copying and fsyncing the whole executable again.
    fn retain_running_artifact(
        &self,
        artifact: &shenko_kernel::native_artifact::NativeExecutableArtifact,
    ) -> Result<()> {
        let digest = artifact.digest();
        let object = artifact.object_ref();
        if !self.store.cas.readmit_existing(&digest, object.bytes)? {
            // The program is sealed straight into its compact form: an
            // install never stages a second plain copy of the whole
            // executable next to the compressed one it keeps.
            let retained = artifact.read(|file| Ok(self.store.cas.seal_reader_compact(
                file, &object,
            )?.object))?;
            ensure!(retained.digest == digest,
                "running native artifact changed while freezing its recovery object");
        }
        // Every installed version leaves one of these behind. An object an
        // older build sealed plainly is compacted once here; one already
        // stored in compact form has no plain file, so this does nothing.
        self.store.cas.compact_executable(&digest)?;
        self.registry.write().retained_artifacts.insert(digest);
        Ok(())
    }

    pub fn recover(&self) -> Result<usize> {
        let abandoned = self.store.cancel_abandoned_native_tasks()?;
        if !abandoned.is_empty() {
            tracing::info!(abandoned = abandoned.len(), "cancelled unfinished tasks of superseded branches");
        }
        // The history shows how a tool call ended. A child's result is awaited
        // for hours, long after its call left the window, so say it once.
        for task in abandoned.iter().filter(|task| task.kind == "model.child" && task.created_by_step_id.is_some()) {
            let input = self.store.native_task_input(task).unwrap_or_default();
            let name = serde_json::from_value::<shenko_types::output::ModelChildSpec>(input["spec"].clone())
                .map(|spec| spec.name.clone().unwrap_or_else(|| spec.goal_summary()))
                .unwrap_or_else(|_| task.task_id.to_string());
            self.store.journal_runtime_error(task.agent_id, shenko_store::RuntimeErrorContext {
                kind: "child_abandoned".into(),
                source_module: module_path!().into(),
                message: format!("子任务「{name}」没有完成就结束了，不会再有结果；仍然需要的话请重新委派。"),
                step_no: None,
                task_id: Some(task.task_id),
                extra: serde_json::json!({ "started_at": task.first_run_at }),
            });
        }
        self.store.recover_native_tasks()
    }

    pub fn cancel(
        &self,
        task_id: EntityId,
        reason: &str,
        scope: AbortScope,
    ) -> Result<TaskCancellation> {
        // This decision is created by the current native service, not by an old
        // owner callback or a model-supplied authority field.
        let cancelled = self.store.request_native_cancellation(
            task_id,
            EntityId::new(),
            EntityId::new(),
            reason,
            scope,
        )?;
        let executions = self.executions.lock();
        for id in &cancelled.cancelled {
            if let Some(worker) = executions.workers.get(id) { worker.cancellation.cancel(); }
        }
        Ok(cancelled)
    }

    /// Ask every running model child to yield after its current finite
    /// generation. Unlike `cancel`, this does not abandon the provider waiter:
    /// the original request keeps its inference lease until E1 exists, and the
    /// child then settles a terminal cancellation receipt at the safe boundary.
    pub fn request_model_child_yield(&self, reason: &str) -> Result<usize> {
        let mut targets: Vec<EntityId> = self
            .executions
            .lock()
            .workers
            .keys()
            .copied()
            .collect();
        // A child that is armed or queued holds a durable budget reservation
        // without a live worker. Yielding only the in-flight workers would
        // leave it parked in front of the interactive request, so the
        // interruption would be invisible exactly where it matters most.
        let cursor = self.yield_scan_cursor.lock().clone();
        let (scanned, next_cursor) = self.store.active_model_child_ids_after(
            cursor.as_ref().map(|(created, id)| (created.as_str(), *id)),
            YIELD_SCAN_LIMIT,
        )?;
        *self.yield_scan_cursor.lock() = next_cursor;
        for task_id in scanned {
            if !targets.contains(&task_id) {
                targets.push(task_id);
            }
        }
        let mut requested = 0;
        for task_id in targets {
            let task = self.store.external_task(task_id)?;
            if task.kind == crate::model_child::MODEL_CHILD_KIND
                && self.store.request_native_generation_yield(task_id, EntityId::new(), reason)?
            {
                requested += 1;
            }
        }
        Ok(requested)
    }

    /// Cancel one task through the strongest safe boundary its kind supports.
    /// A running model child first yields after its original provider E1 so the
    /// cancellation has a terminal receipt; other native tasks keep the
    /// existing abort fence and late-evidence rules.
    pub fn cancel_task(&self, task_id: EntityId, reason: &str) -> Result<TaskCancellation> {
        let task = self.store.external_task(task_id)?;
        if task.kind == crate::model_child::MODEL_CHILD_KIND {
            if task.is_running()
                && self.store.request_native_generation_yield(task_id, EntityId::new(), reason)?
            {
                return Ok(TaskCancellation {
                    cancelled: vec![task_id],
                    already_terminal: vec![],
                });
            }
            if task.is_running() && self.store.native_generation_yield_request(task_id)?.is_some() {
                return Ok(TaskCancellation {
                    cancelled: vec![task_id],
                    already_terminal: vec![],
                });
            }
        }
        self.cancel(task_id, reason, AbortScope::Task)
    }

    /// Execute task-cancel intents only after their S1 decision is durable.
    /// A crash between commit and dispatch leaves a ready intent that a later
    /// step retries; it never turns an uncommitted model output into a cancel.
    pub(crate) fn dispatch_ready_task_cancellations(
        store: &Store,
        native: Option<&Arc<NativeChildService>>,
    ) -> Result<usize> {
        let intents = store.committed_intents(Some("task_cancel"), Some("ready"), 32)?;
        let mut dispatched = 0usize;
        for intent in intents {
            if intent.contract != TASK_CANCEL_CONTRACT {
                store.settle_task_cancel_intent(
                    intent.intent_id,
                    intent.revision,
                    "blocked",
                    "task cancel contract differs from its committed intent",
                )?;
                dispatched += 1;
                continue;
            }
            let spec = match serde_json::from_value::<TaskCancelSpec>(intent.payload) {
                Ok(spec) if spec.task_id != EntityId::nil() && !spec.reason.trim().is_empty() => spec,
                _ => {
                    store.settle_task_cancel_intent(
                        intent.intent_id,
                        intent.revision,
                        "blocked",
                        "task cancel payload is invalid",
                    )?;
                    dispatched += 1;
                    continue;
                }
            };
            let task = match store.external_task(spec.task_id) {
                Ok(task) => task,
                Err(error) => {
                    store.settle_task_cancel_intent(
                        intent.intent_id,
                        intent.revision,
                        "blocked",
                        &format!("task cancellation target is unavailable: {error:#}"),
                    )?;
                    dispatched += 1;
                    continue;
                }
            };
            if task.kind == "subject_root" {
                store.settle_task_cancel_intent(
                    intent.intent_id,
                    intent.revision,
                    "blocked",
                    "the subject root task cannot be cancelled by a child-task control",
                )?;
                dispatched += 1;
                continue;
            }
            let Some(native) = native else {
                store.settle_task_cancel_intent(
                    intent.intent_id,
                    intent.revision,
                    "blocked",
                    "capability not installed: task cancellation requires the native child runtime",
                )?;
                dispatched += 1;
                continue;
            };
            match native.cancel_task(spec.task_id, &spec.reason) {
                Ok(summary) => {
                    let result = serde_json::json!({
                        "cancelled": summary.cancelled,
                        "already_terminal": summary.already_terminal,
                    }).to_string();
                    store.settle_task_cancel_intent(
                        intent.intent_id,
                        intent.revision,
                        "settled",
                        &result,
                    )?;
                }
                Err(error) => {
                    store.settle_task_cancel_intent(
                        intent.intent_id,
                        intent.revision,
                        "blocked",
                        &format!("task cancellation failed: {error:#}"),
                    )?;
                }
            }
            dispatched += 1;
        }
        Ok(dispatched)
    }

    /// Register a handler for the current Cordis generation. `pub(crate)` so
    /// the plugin entry and in-crate dispatch tests share the one path; the
    /// registry still rejects generic or duplicate definitions.
    pub(crate) fn install(
        self: &Arc<Self>,
        handler: Arc<dyn NativeTaskHandler>,
    ) -> Result<((String, u32, Digest), u64)> {
        self.install_handler(handler, false)
    }

    fn install_handler(
        self: &Arc<Self>,
        handler: Arc<dyn NativeTaskHandler>,
        recovery_only: bool,
    ) -> Result<((String, u32, Digest), u64)> {
        let descriptor = handler.descriptor()?;
        ensure!(
            descriptor.kind != "delegation"
                && !descriptor.kind.is_empty()
                && descriptor.definition_version > 0,
            "generic_or_invalid_native_definition"
        );
        ensure!(
            descriptor
                .prompt_section
                .as_ref()
                .is_none_or(|section| { !section.trim().is_empty() && section.len() <= 8192 }),
            "invalid_native_prompt_section"
        );
        // A live definition may not publish a contract for another plugin,
        // artifact, operation version or a duplicate operation identity.
        // Recovery-only readers obey the same frozen declaration boundary.
        let contracts = validated_effect_contracts(handler.as_ref())?.into();
        if !recovery_only {
            let artifact = shenko_kernel::native_artifact::running_native_artifact()?;
            if descriptor.implementation_ref.artifact_digest == artifact.digest()
                && !self.registry.read().retained_artifacts.contains(&artifact.digest())
            {
                self.retain_running_artifact(artifact)?;
            }
        }
        let definition = (descriptor.kind.clone(), descriptor.definition_version);
        let key = (definition.0.clone(), definition.1, descriptor.implementation_ref.artifact_digest.clone());
        let mut registry = self.registry.write();
        ensure!(
            !registry.handlers.contains_key(&key),
            "native_definition_already_registered"
        );
        registry.revision += 1;
        let epoch = registry.revision;
        let mut descriptor = descriptor;
        if !recovery_only {
            descriptor.implementation_ref.registry_revision = epoch;
            registry.current.insert(definition, key.2.clone());
        }
        registry.handlers.insert(
            key.clone(),
            RegisteredHandler {
                epoch,
                recovery_only,
                descriptor,
                contracts,
                handler,
            },
        );
        Ok((key, epoch))
    }

    pub(crate) fn uninstall(&self, key: &(String, u32, Digest), epoch: u64) {
        let mut registry = self.registry.write();
        if registry
            .handlers
            .get(key)
            .is_some_and(|registered| registered.epoch == epoch)
        {
            registry.handlers.remove(key);
            let definition = (key.0.clone(), key.1);
            if registry.current.get(&definition) == Some(&key.2) {
                registry.current.remove(&definition);
            }
            registry.revision += 1;
        }
    }

    fn handler(&self, kind: &str, version: u32) -> Option<RegisteredHandler> {
        let registry = self.registry.read();
        let digest = registry.current.get(&(kind.to_owned(), version))?;
        registry.handlers.get(&(kind.to_owned(), version, digest.clone())).cloned()
    }

    fn frozen_handler(&self, task: &TaskRecord) -> Option<RegisteredHandler> {
        // An update replaces the artifact. A task nobody claimed yet has no
        // attempt to replay and is started by what is installed now; waiting
        // for the offered executable would leave it unanswered forever.
        if !memo_flag(task, NATIVE_CHILD) {
            return self.handler(&task.kind, task.definition_version).filter(|registered|
                task.implementation_ref.may_start_with(&registered.descriptor.implementation_ref));
        }
        self.registry.read().handlers.get(&(task.kind.clone(), task.definition_version,
            task.implementation_ref.artifact_digest.clone())).filter(|registered|
                !registered.recovery_only
                && registered.descriptor.implementation_ref.same_implementation(&task.implementation_ref)).cloned()
    }

    /// Why a claimed task without an operation can never run: its handler
    /// failed before it armed one, or an update replaced the executable that
    /// had claimed it. A missing handler alone may still be registered later.
    fn never_runs(&self, task: &TaskRecord) -> Option<String> {
        if !memo_flag(task, NATIVE_CHILD) { return None; }
        if park_reason(task) == Some("handler_failed") {
            return Some(task.memos.get("native_diagnostic")
                .and_then(|diagnostic| diagnostic["detail"].as_str())
                .unwrap_or("the handler failed before the action started").to_owned());
        }
        (self.frozen_handler(task).is_none() && self.handler(&task.kind, task.definition_version).is_some())
            .then(|| "an update replaced the program while this was waiting or running; send the request again if it is still needed".to_owned())
    }

    /// A historical reader can only query a genuine durable original attempt.
    /// Its descriptor names the old origin, not this installation's epoch.
    /// Plugin-specific contract digests and frozen payloads remain the reader's
    /// responsibility; the runtime binds the task, operation and attempt here.
    fn recovery_handler(
        &self,
        task: &TaskRecord,
        operation: &OperationRecord,
    ) -> Result<Option<RegisteredHandler>> {
        if !memo_flag(task, NATIVE_CHILD)
            || memo_uuid(task, NATIVE_OPERATION_ID) != Some(operation.operation_id)
            || operation.task_id != task.task_id
            || operation.state == OperationState::Resolved
        {
            return Ok(None);
        }
        let registered = self.registry.read().handlers.get(&(
            task.kind.clone(), task.definition_version,
            task.implementation_ref.artifact_digest.clone(),
        )).filter(|registered| registered.recovery_only).cloned();
        let Some(registered) = registered else { return Ok(None); };
        let descriptor = &registered.descriptor;
        let original = descriptor.implementation();
        if descriptor.implementation_ref.plugin_id != task.implementation_ref.plugin_id
            || operation.contract_ref.plugin_id != task.implementation_ref.plugin_id
            || operation.contract_ref.artifact_digest != task.implementation_ref.artifact_digest
            || operation.contract_ref.receipt_reader_ref != original
        {
            return Ok(None);
        }
        let Some(assignment) = task.memos.get(NATIVE_ASSIGNMENT) else { return Ok(None); };
        let assignment: ExecutionAssignment = serde_json::from_value(assignment.clone())?;
        let attempt = self.store.external_operation_attempt(operation.operation_id)?;
        // Registry revision is local to the original installation. Compare the
        // two persisted identities, never a newly installed reader's revision.
        if assignment.implementation_ref != task.implementation_ref
            || attempt.operation_id != operation.operation_id
            || attempt.implementation_ref != original
            || attempt.invocation_id != assignment.invocation_id
            || attempt.worker_id != assignment.worker_id
            || attempt.node_id != assignment.node_id
            || attempt.epoch != assignment.epoch
        {
            return Ok(None);
        }
        Ok(Some(registered))
    }

    /// Admission can report an unavailable implementation before creating new
    /// work. Dispatch still rechecks the Cordis generation when claiming it.
    pub fn has_handler(&self, kind: &str, version: u32) -> bool {
        self.registry.read().current.keys()
            .any(|(registered_kind, registered_version)| registered_kind == kind && *registered_version == version)
    }

    /// One bounded pass over durable candidates. Duplicate wakeups only reread
    /// this state; CAS determines whether a handler/attempt may be created.
    /// Finished managed executions are reclaimed first, so a completed short
    /// child projects its result even while another child keeps running.
    /// Handler waits themselves happen inside spawned executions, never under
    /// this pass's lock. The pass visits least-recently-admitted work first so
    /// jobs that keep finishing unresolved cannot re-fill every slot before a
    /// ready sibling is even seen.
    pub async fn run_once(self: &Arc<Self>) -> Result<usize> {
        // Owned, so it moves into the blocking pass below and lives exactly as
        // long as that pass, even if this future is dropped mid-await.
        let guard = Arc::clone(&self.run_lock).lock_owned().await;
        if self.executions.lock().closed {
            return Ok(0);
        }
        self.reclaim_finished().await;
        const PAGE: usize = 32;
        let (after, upper, fresh_round) = {
            let state = self.scan.lock()
                .map_err(|_| anyhow::anyhow!("native dispatch scan state poisoned"))?;
            (state.cursor.clone(), state.upper.clone(), state.cursor.is_none())
        };
        // The pass is synchronous Store work: SQLite reads, CAS seals and
        // commit admission, which can wait on a replication peer. Run it on
        // the blocking pool so a slow peer holds one blocking thread, not an
        // async worker every other task (inference streams, channels, the
        // subject loop) is scheduled on. `run_lock` still serializes passes;
        // spawned executions inherit the runtime context of the pool thread.
        let this = Arc::clone(self);
        tokio::task::spawn_blocking(move || {
            let _guard = guard;
            this.reconcile_finished()?;
            let upper = if fresh_round { this.store.native_task_scan_upper()? } else { upper };
            let recovered = this.sweep_expired(PAGE)?;
            Ok(recovered + this.scan_once(after, upper, fresh_round, PAGE)?)
        })
        .await
        .map_err(|error| anyhow::anyhow!("native dispatch pass did not complete: {error}"))?
    }

    /// 不占 worker 名额。游标独立推进，涵盖所有层级的工具和重启后转为 Pending 的原调用。
    fn sweep_expired(&self, page: usize) -> Result<usize> {
        let cursor = self.sweep.lock().cursor.clone();
        if cursor.is_none() {
            let upper = self.store.native_task_scan_upper()?;
            if upper.is_none() { return Ok(0); }
            self.sweep.lock().upper = upper;
        }
        let rows = self.store.native_task_candidates_after(cursor.as_ref().map(|(at, id)| (at.as_str(), *id)), page)?;
        let now = chrono::Utc::now();
        let mut progress = 0;
        for (created, task) in &rows {
            self.sweep.lock().cursor = Some((created.clone(), task.task_id));
            if matches!(task.state, TaskState::Completing { .. }) {
                if self.store.finish_native_completing(task.task_id)?.is_some() { progress += 1; }
                continue;
            }
            if !memo_flag(task, NATIVE_CHILD) || task.abort_request.is_some()
                || task.kind == crate::model_child::MODEL_CHILD_KIND
                || !(task.is_running() || memo_flag(task, NATIVE_RECOVERY)) { continue; }
            let Some(started) = task.first_run_at else { continue; };
            if (now - started).to_std().unwrap_or_default() < self.tool_timeout { continue; }
            let inline = task.memos.contains_key("child_tool_parent");
            let managed = self.executions.lock().workers.get(&task.task_id).map(|w| w.cancellation.clone());
            // 普通托管任务有各自的执行合同。活跃任务不按创建年龄回收。
            if !inline && (managed.is_some() || !task.is_running()) { continue; }
            if let Some(cancel) = managed { cancel.cancel(); }
            let Some(op) = memo_uuid(task, NATIVE_OPERATION_ID) else { continue; };
            let reason = format!("native handler exceeded {}s without a confirmed result", self.tool_timeout.as_secs());
            match self.store.get_operation(op)? {
                Some(operation) if operation.state == OperationState::Resolved => {
                    if task.is_running() && !self.store.park_native_task(task.task_id, task.record_revision,
                        "reconciling", "sealed operation awaits settlement", true)? { continue; }
                    if let Some(claim) = self.store.claim_native_task(task.task_id, task.implementation_ref.clone(), true)? {
                        self.settle_without_worker(&claim, &operation)?;
                        progress += 1;
                    }
                }
                Some(operation) => {
                    if not_executed::record(&self.store, &operation)?.is_some() { continue; }
                    if self.store.interrupt_native_wait(task, &operation, &reason)? { progress += 1; }
                }
                None if !self.store.task_owns_work(task.task_id)? => {
                    // 先用原修订撤销旧 invocation，再以新 claim 武装未执行回执。
                    if task.is_running() && !self.store.park_native_task(task.task_id, task.record_revision,
                        "reconciling", &reason, true)? { continue; }
                    if let Some(claim) = self.store.claim_native_task(task.task_id, task.implementation_ref.clone(), false)? {
                        settle_not_executed(&self.store, &claim, not_executed::delegation(task, &claim), &reason);
                        progress += 1;
                    }
                }
                None => {}
            }
        }
        let mut sweep = self.sweep.lock();
        if rows.len() < page || sweep.cursor >= sweep.upper { *sweep = ScanState::default(); }
        Ok(progress)
    }

    /// Fetch one page after `after`, visit candidates under the worker
    /// budget, then advance the scan state. `pub(crate)` so in-crate tests
    /// can replay the empty-upper-read → insertion race window
    /// deterministically: passing (fresh_round=true, upper=None) with real
    /// committed candidates is exactly the state the window leaves behind,
    /// and the cursor/upper bookkeeping below is the code under test.
    pub(crate) fn scan_once(
        self: &Arc<Self>,
        after: Option<(String, EntityId)>,
        upper: Option<(String, EntityId)>,
        fresh_round: bool,
        page: usize,
    ) -> Result<usize> {
        let mut upper = upper;
        let candidates = self.store.native_task_candidates_after(
            after.as_ref().map(|(created, id)| (created.as_str(), *id)),
            page,
        )?;
        // Empty-upper race closure: the boundary read observed nothing, but a
        // producer inserted candidates before this fetch. Freeze the round
        // boundary at THIS page's last key before capacity-limited visitation,
        // so a partially visited page keeps a finite upper bound and the
        // round can still wrap; a fully visited or empty page behaves exactly
        // as an upper=None round did.
        if fresh_round && upper.is_none() {
            upper = candidates
                .last()
                .map(|(created, task)| (created.clone(), task.task_id));
        }
        // Advance the scan only over candidates this pass actually visited.
        // Worker capacity is finite, so a fetched-but-unvisited candidate
        // must keep the cursor at the last visited key — the next pass
        // reclaims finished workers and resumes at the first unvisited
        // candidate, so nothing between pages is ever skipped.
        let mut progressed = 0;
        let mut last_visited: Option<(String, EntityId)> = None;
        let mut exhausted = false;
        for (created, task) in candidates.iter() {
            match self.process(task)? {
                Visit::NoCapacity => { exhausted = true; break; }
                Visit::Progressed => progressed += 1,
                Visit::Skipped => {}
            }
            last_visited = Some((created.clone(), task.task_id));
        }
        let visited_last = candidates.last().map(|(c, t)| (c.clone(), t.task_id));
        // A fully visited page completes the round when it was short or it
        // reached the round's upper bound. A partially visited page only
        // completes when the visit already reached the upper bound.
        let complete = if !exhausted {
            (fresh_round && upper.is_none())
                || candidates.len() < page
                || visited_last.as_ref().is_some_and(|last| upper.as_ref().is_some_and(|upper| last >= upper))
        } else {
            last_visited.as_ref().is_some_and(|last| upper.as_ref().is_some_and(|upper| last >= upper))
        };
        {
            let mut state = self.scan.lock()
                .map_err(|_| anyhow::anyhow!("native dispatch scan state poisoned"))?;
            if complete {
                state.cursor = None;
                state.upper = None;
            } else {
                state.cursor = last_visited.or(state.cursor.take());
                state.upper = upper;
            }
        }
        Ok(progressed)
    }

    /// Reclaim every already-finished managed execution. A panicked worker
    /// left the task `Running` without durable settlement; it is parked as
    /// reconciling so the normal recovery/reconcile path—not a blind replay—
    /// decides the original operation's fate.
    async fn reclaim_finished(&self) {
        let finished: Vec<Worker> = {
            let mut executions = self.executions.lock();
            let ids: Vec<EntityId> = executions
                .workers
                .iter()
                .filter(|(_, worker)| worker.handle.is_finished())
                .map(|(task_id, _)| *task_id)
                .collect();
            ids.into_iter()
                .filter_map(|task_id| executions.workers.remove(&task_id))
                .collect()
        };
        for worker in finished {
            if let Err(error) = worker.handle.await {
                tracing::warn!(task_id=%worker.task_id, %error, "managed native execution lost; checking its claim");
            }
            if let Some(claim) = worker.claim.get() {
                self.executions.lock().finished.push_back(*claim);
            }
        }
    }

    /// A successful join doesn't prove T2 or even the fallback park committed.
    /// Keep the exact invocation through another model fence. No live sibling
    /// or later claim is eligible for this recovery pass.
    fn reconcile_finished(&self) -> Result<()> {
        // run_lock serializes passes. Leave the front in place on error so a
        // repeated model fence cannot lose this claim or the rest of the queue.
        let count = self.executions.lock().finished.len().min(MAX_INFLIGHT_EXECUTIONS);
        for _ in 0..count {
            let claim = self.executions.lock().finished[0];
            let task = self.store.external_task(claim.task_id)?;
            let retry = task.abort_request.is_none()
                && matches!(task.state, TaskState::Running { invocation_id, .. } if invocation_id == claim.invocation_id)
                && memo_uuid(&task, NATIVE_OPERATION_ID) == Some(claim.operation_id)
                && !self.store.park_native_task(task.task_id, task.record_revision, "reconciling",
                    "managed execution ended without a durable settlement; reconcile original evidence", true)?
                // For this running invocation an unchanged revision means an
                // inactive owner. Leave its durable operation to branch recovery.
                && self.store.external_task(claim.task_id)?.record_revision != task.record_revision;
            let mut executions = self.executions.lock();
            executions.finished.pop_front();
            if retry {
                executions.finished.push_back(claim);
            }
        }
        Ok(())
    }

    /// Whether this task may own a worker right now. `AlreadyManaged` is a
    /// per-task skip (its execution is in flight); `Full`/`Closed` are global
    /// conditions that must pause the whole scan.
    fn admission(&self, task_id: EntityId) -> Admission {
        let executions = self.executions.lock();
        if executions.workers.contains_key(&task_id) {
            return Admission::AlreadyManaged;
        }
        if executions.closed {
            return Admission::Closed;
        }
        if executions.workers.values().filter(|worker| !worker.inline).count() >= MAX_INFLIGHT_EXECUTIONS {
            return Admission::Full;
        }
        Admission::Open
    }

    /// Atomically install a spawned worker. Returns false when teardown closed
    /// admission or the budget filled between the caller's pre-check and this
    /// point; the caller must then leave the already-durable claim to durable
    /// recovery, never detach a worker.
    fn spawn_execution(
        &self,
        task_id: EntityId,
        registered: RegisteredHandler,
        job: WorkerJob,
    ) -> bool {
        let mut executions = self.executions.lock();
        if executions.closed
            || executions.workers.values().filter(|worker| !worker.inline).count() >= MAX_INFLIGHT_EXECUTIONS
            || executions.workers.contains_key(&task_id)
        {
            return false;
        }
        let store = self.store.clone();
        let cancellation = match &job {
            WorkerJob::Execute { invocation, .. } => invocation.cancellation.clone(),
            WorkerJob::Settle { .. } => tokio_util::sync::CancellationToken::new(),
        };
        let worker_cancellation = cancellation.clone();
        let claim = Arc::new(OnceLock::new());
        let owned = claim.clone();
        let runtime = self.worker_runtime.get().cloned().unwrap_or_else(tokio::runtime::Handle::current);
        let handle = runtime.spawn(async move {
            drive_execution(store, registered, job, worker_cancellation, &owned).await;
        });
        executions.workers.insert(task_id, Worker { inline: false, task_id, claim, cancellation, handle });
        true
    }

    /// Reactivate a service whose Cordis Fiber restarted on the SAME sealed
    /// input. `fiber.restart()` calls `apply` again without re-running
    /// `prepare`, so the same `Arc<NativeChildService>` comes back — still
    /// `closed` from the previous teardown. Returns the apply epoch that
    /// this activation's teardown must carry; a stale epoch belongs to an
    /// old generation and is ignored.
    ///
    /// Ordering: `run_lock` serializes this behind any in-flight
    /// `close_and_join`, so reactivation only happens after the previous
    /// generation's workers were fully joined. Aborted claims are first
    /// recovered into durable query-only reconciliation
    /// (`recover_native_tasks` flips Running → NATIVE_RECOVERY + Ready),
    /// THEN admission reopens — a task aborted mid-execution can never be
    /// re-armed as a duplicate unknown effect.
    pub async fn reopen(&self) -> Result<u64> {
        let _guard = self.run_lock.lock().await;
        // Defensive: the barrier should have drained these, but a worker can
        // never be re-admitted without a clean book regardless.
        let (reactivating, leftover): (bool, Vec<Worker>) = {
            let mut executions = self.executions.lock();
            let reactivating = executions.apply_epoch != 0;
            executions.apply_epoch += 1;
            (reactivating, executions.workers.drain().map(|(_, worker)| worker).collect())
        };
        self.join_workers(leftover).await;
        // First publication only installs the catalog. A running composition
        // root explicitly recovers after it owns the dispatcher; discovery
        // must not need or acquire that durable authority.
        if reactivating {
            self.store.recover_native_tasks()?;
            self.executions.lock().finished.clear();
        }
        let mut executions = self.executions.lock();
        executions.closed = false;
        Ok(executions.apply_epoch)
    }

    /// Begin runtime retirement before the hook-quiescence barrier. A model
    /// child can own a hook lease while awaiting a nested guest; signalling
    /// only from the later Cordis teardown would deadlock those two owners.
    /// This is not a completed stop: Cordis still drains and joins the workers.
    pub fn request_stop(&self) {
        let mut executions = self.executions.lock();
        executions.closed = true;
        for worker in executions.workers.values() { worker.cancellation.cancel(); }
    }

    /// Cordis teardown: close admission, request cancellation and
    /// join them. `run_lock` is taken first so a pass already in flight
    /// finishes its synchronous CAS work before admission closes, and no pass
    /// may start once teardown owns it. `epoch` is the apply generation this
    /// effect was registered under — if a same-Fiber restart already bumped
    /// it, this stale teardown no-ops instead of killing the new generation.
    /// Executors stop their local wait or cancel and join their real worker;
    /// anything they armed stays durable
    /// (Running/claim or explicit park) and the next runtime generation
    /// reconciles it — never replays it. Runs under `stop()`, so no worker
    /// effect or T2 commit can land after shutdown reports completion; a
    /// retained `Arc` cannot keep workers alive past it, and `Drop` remains
    /// only the fallback for a service that never ran inside Cordis.
    pub async fn close_and_join(&self, epoch: u64) {
        let _guard = self.run_lock.lock().await;
        let workers: Vec<Worker> = {
            let mut executions = self.executions.lock();
            if executions.apply_epoch != epoch {
                // A newer apply already reactivated this service; aborting
                // now would kill the CURRENT generation's workers.
                return;
            }
            executions.closed = true;
            executions.workers.drain().map(|(_, worker)| worker).collect()
        };
        self.join_workers(workers).await;
    }

    /// Signal and join drained executions. Never abort an outer future that
    /// may own a blocking guest. Remote Unknown remains charged and the
    /// broker's original sink can still record late evidence. A panicked worker gets the
    /// same explicit reconciling park as a reclaimed one so no execution
    /// disappears without a durable record.
    async fn join_workers(&self, workers: Vec<Worker>) {
        for worker in &workers {
            worker.cancellation.cancel();
        }
        for worker in workers {
            match worker.handle.await {
                Ok(()) => {}
                Err(error) if error.is_cancelled() => {}
                Err(error) => {
                    tracing::warn!(task_id=%worker.task_id, %error, "managed native execution lost during teardown; parking for reconciliation");
                    if let Ok(task) = self.store.external_task(worker.task_id) {
                        self.store.journal_runtime_error(
                            task.agent_id,
                            shenko_store::RuntimeErrorContext {
                                kind: "native_worker_lost".into(),
                                source_module: module_path!().into(),
                                message: format!("managed native execution lost during teardown: {error}"),
                                step_no: None,
                                task_id: Some(worker.task_id),
                                extra: serde_json::json!({}),
                            },
                        );
                        park_managed(
                            &self.store,
                            &task,
                            "reconciling",
                            "managed execution ended without a durable settlement; reconcile original evidence",
                            true,
                        );
                    }
                }
            }
        }
    }

    /// Upgrade handoff quiesce — upgrade seam: close admission and
    /// drain every managed execution EXCEPT the excluded orchestration
    /// workers (the caller runs inside one of them and must not join
    /// itself). Admission stays closed until `resume_after_handoff_abort`
    /// (same-generation reopen on abort) or the service is torn down /
    /// reopened by the succeeding generation.
    ///
    /// Do not abort outer futures: an outer future can own a spawn_blocking
    /// guest whose JoinHandle drop does NOT stop that guest or its receipt
    /// writer. Await actual finite workers; on timeout retain their handles
    /// and ownership so the same runtime can resume without replay.
    pub async fn quiesce_for_handoff(
        &self,
        excluded_task_ids: &[EntityId],
    ) -> Result<serde_json::Value> {
        let _guard = self.run_lock.lock().await;
        let excluded: std::collections::HashSet<EntityId> =
            excluded_task_ids.iter().copied().collect();
        for task in excluded_task_ids {
            let task = self.store.external_task(*task)?;
            anyhow::ensure!(task.kind == "update.control",
                "only an explicit update.control continuation can be excluded from handoff drain");
        }
        let apply_epoch = {
            let mut executions = self.executions.lock();
            executions.closed = true;
            executions.apply_epoch
        };
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
        loop {
            let ready = {
                let executions = self.executions.lock();
                executions.workers.iter().filter(|(id, _)| !excluded.contains(id))
                    .all(|(_, worker)| worker.handle.is_finished())
            };
            if ready { break; }
            anyhow::ensure!(tokio::time::Instant::now() < deadline,
                "NATIVE_HANDOFF_INCOMPLETE: actual workers still own execution; no cancellation/termination claimed");
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let drained = {
            let mut executions = self.executions.lock();
            let ids = executions.workers.keys().filter(|id| !excluded.contains(id)).copied().collect::<Vec<_>>();
            ids.into_iter().filter_map(|id| executions.workers.remove(&id)).collect::<Vec<_>>()
        };
        // All handles are finished. The shared join path cannot abandon a
        // live guest here, and still parks panics with their original debt.
        self.join_workers(drained).await;
        let executions = self.executions.lock();
        Ok(serde_json::json!({
            "v": 1,
            "kind": "native_child_handoff_quiesce",
            "instance_id": self.instance_id,
            "apply_epoch": apply_epoch,
            "closed": executions.closed,
            "retained_task_ids": executions.workers.keys().collect::<Vec<_>>(),
            "excluded_task_ids": excluded_task_ids,
        }))
    }

    /// Reopen admission after a handoff was aborted. Unlike `reopen()` this
    /// does NOT bump `apply_epoch`: no new Cordis apply ran, so a pending
    /// teardown effect of this generation must not be made stale by the
    /// resume. The excluded orchestration worker is still live and stayed in
    /// the map; durable recovery reconciles the debt the quiesce left.
    pub async fn resume_after_handoff_abort(&self) -> Result<()> {
        let _guard = self.run_lock.lock().await;
        // A timeout retained live handles: do not reclassify those durable
        // claims as recovery work while their original workers still run.
        self.executions.lock().closed = false;
        Ok(())
    }

    /// Deterministic guidance from currently installed handlers, ordered by
    /// frozen kind/version. The registry supplies the callable address even
    /// when the handler's usage text omits it.
    pub fn installed_prompt_sections(&self) -> Vec<String> {
        self.prompt_definitions().into_iter().map(|(_, section)| section).collect()
    }

    pub(crate) fn prompt_definitions(&self) -> Vec<(String, String)> {
        let registry = self.registry.read();
        registry.current.iter().filter_map(|((kind, version), digest)| {
                let registered = registry.handlers.get(&(kind.clone(), *version, digest.clone()))?;
                let descriptor = &registered.descriptor;
                descriptor.prompt_section.as_ref().map(|section| {
                    let source = format!("{}@{}", descriptor.kind, descriptor.definition_version);
                    (source, format!("[delegate:{}:{}] 后接该定义的 JSON 输入。\n{section}",
                        descriptor.kind, descriptor.definition_version))
                })
            })
            .collect()
    }

    /// The registered `(kind, definition_version)` pairs, ordered. This is the
    /// same registry the prompt sections come from, surfaced so self-knowledge
    /// can report what this instance can actually execute.
    pub fn installed_definitions(&self) -> Vec<(String, u32)> {
        self.registry
            .read()
            .current
            .keys()
            .cloned()
            .collect()
    }

    /// The exact registered descriptors, including implementation and role
    /// identity, for self-knowledge contract answers.
    pub fn installed_descriptors(&self) -> Vec<NativeTaskDescriptor> {
        let registry = self.registry.read();
        registry
            .current
            .iter()
            .filter_map(|((kind, version), digest)| {
                let registered = registry.handlers.get(&(kind.clone(), *version, digest.clone()))?;
                Some(registered.descriptor.clone())
            })
            .collect()
    }

    /// 只用于解释主体直接调用被拒的原因。实际授权仍由封存的工具目录决定。
    pub fn child_only_tools(&self) -> Vec<(String, u32)> {
        let registry = self.registry.read();
        registry
            .current
            .iter()
            .filter(|(definition, digest)| !registry.subject_calls_directly(definition, digest))
            .map(|((kind, version), _)| (kind.clone(), *version))
            .collect()
    }

    /// 一次读取同一注册快照的当前条目。历史 reader 不向模型授予新调用。
    pub(crate) fn offered_tools(&self, allowed: Option<&[shenko_types::output::ModelChildTool]>) -> Vec<shenko_types::tool::OfferedTool> {
        use shenko_types::tool::{OfferedTool, ToolExecutor, provider_tool_name};
        let registry = self.registry.read();
        registry.current.iter().filter_map(|(definition @ (kind, version), digest)| {
            let offered = match allowed {
                Some(grants) => grants.iter().any(|grant| grant.kind == *kind && grant.definition_version == *version),
                None => registry.subject_calls_directly(definition, digest),
            };
            if !offered { return None; }
            let registered = registry.handlers.get(&(kind.clone(), *version, digest.clone()))?;
            let descriptor = &registered.descriptor;
            let mut description = descriptor.prompt_section.as_ref().map_or_else(|| kind.clone(), |section| format!("{kind} v{version}\n{section}"));
            if allowed.is_none() && kind == crate::model_child::MODEL_CHILD_KIND {
                description.push_str(&registry.grantable_tools());
            }
            Some(OfferedTool {
                name: provider_tool_name("task", kind, *version),
                description,
                parameters: registered.handler.input_schema(),
                executor: ToolExecutor::Native { kind: kind.clone(), definition_version: *version, implementation: descriptor.implementation_ref.clone() },
            })
        }).collect()
    }

    /// The runtime handle a finite model child receives. It is this very
    /// service, so a child calls the same registered handlers the subject
    /// can delegate to, with the same authority and the same ledger.
    pub fn tool_runtime(self: &Arc<Self>) -> Arc<dyn ChildToolRuntime> {
        Arc::new(NativeToolRuntime {
            service: self.clone(),
        })
    }

    /// Execute one tool call of a finite model child as a durable native
    /// subtask.
    ///
    /// The tool runs the very handler the subject could delegate to; its own
    /// operation, attempt, evidence and T2 land on the same ledger, and the
    /// subtask is owned by the child task, so cancelling the child fences it.
    /// The call is never executed twice: an existing subtask id is read, not
    /// re-run.
    pub async fn call_tool(
        self: &Arc<Self>,
        call: &ChildToolCall,
        parent: &TaskRecord,
        authority: &AuthorityRef,
    ) -> anyhow::Result<ChildToolOutcome> {
        self.call_tool_cancellable(call, parent, authority, Default::default()).await
    }

    fn read_tool_outcome(&self, call: &ChildToolCall, existing: &TaskRecord) -> Result<ChildToolOutcome> {
        let result = self.store.native_task_result(call.task_id)?;
        if result.is_none() && existing.abort_request.is_none() {
            if let Some(operation_id) = memo_uuid(existing, NATIVE_OPERATION_ID) {
                if let Some(operation) = self.store.get_operation(operation_id)? {
                    return Self::unsettled_tool_outcome(&self.store, call, &operation);
                }
            }
        }
        let outcome = match &result {
            Some(result) => match result.outcome {
                TaskOutcome::Succeeded => "succeeded",
                TaskOutcome::Cancelled => "cancelled",
                TaskOutcome::Failed { .. } => "failed",
                TaskOutcome::Interrupted => "unknown",
            },
            None => {
                if existing.abort_request.is_some() {
                    "cancelled"
                } else {
                    "unknown"
                }
            }
        };
        Ok(ChildToolOutcome {
            call_id: call.call_id.clone(),
            kind: call.kind.clone(),
            definition_version: call.definition_version,
            task_id: call.task_id,
            operation_id: result
                .as_ref()
                .map(|result| result.operation_id)
                .unwrap_or_else(EntityId::nil),
            outcome: outcome.into(),
            result: result.as_ref().and_then(|result| result.result.clone()),
            evidence_ref: result.map(|result| result.evidence_ref),
        })
    }

    /// 调用方只等待结果。必须 join 的宿主工作由服务持有，即使调用方丢弃 future，
    /// 原处理器仍能收尾、提交迟到 E1，并参与停机和交接的 join 屏障。
    async fn execute_tool(
        &self,
        registered: &RegisteredHandler,
        invocation: NativeTaskInvocation,
    ) -> Result<OperationRecord> {
        if !registered.handler.joins_execution_on_cancel() {
            return execute_native_handler_with_contracts(
                registered.handler.as_ref(), invocation, registered.contracts.clone(),
            ).await;
        }
        let task_id = invocation.task.task_id;
        let cancellation = invocation.cancellation.clone();
        let (send, receive) = tokio::sync::oneshot::channel();
        {
            let mut executions = self.executions.lock();
            // 嵌套调用不能排在等待它的父 worker 后面。独立限制仍在清理的工具数量。
            ensure!(!executions.closed && !executions.workers.contains_key(&task_id), "tool execution closed");
            ensure!(executions.workers.values().filter(|w| w.inline && !w.handle.is_finished()).count()
                < MAX_INFLIGHT_EXECUTIONS, "native tool execution capacity exhausted");
            let handler = registered.handler.clone();
            let contracts = registered.contracts.clone();
            let runtime = self.worker_runtime.get().cloned().unwrap_or_else(tokio::runtime::Handle::current);
            let handle = runtime.spawn(async move {
                let result = execute_native_handler_with_contracts(handler.as_ref(), invocation, contracts).await;
                let _ = send.send(result);
            });
            executions.workers.insert(task_id, Worker {
                inline: true, task_id, claim: Default::default(), cancellation, handle,
            });
        }
        receive.await?
    }

    async fn call_tool_cancellable(
        self: &Arc<Self>,
        call: &ChildToolCall,
        parent: &TaskRecord,
        authority: &AuthorityRef,
        cancellation: tokio_util::sync::CancellationToken,
    ) -> anyhow::Result<ChildToolOutcome> {
        ensure!(!cancellation.is_cancelled(), "child tool execution is stopping");
        let unavailable = |reason: String, result: serde_json::Value| ChildToolOutcome {
            call_id: call.call_id.clone(),
            kind: call.kind.clone(),
            definition_version: call.definition_version,
            task_id: call.task_id,
            operation_id: EntityId::nil(),
            outcome: reason,
            result: Some(result),
            evidence_ref: None,
        };
        // An existing subtask is read, never re-run, also when its tool was
        // updated or removed since.
        if let Some(existing) = self.store.get_task(call.task_id)? {
            return self.read_tool_outcome(call, &existing);
        }
        let model_child = parent.kind == crate::model_child::MODEL_CHILD_KIND;
        if model_child && let Some(answer) = self.store.unexecuted_child_tool(parent.task_id, call.task_id)? {
            let outcome = answer["outcome"].as_str().unwrap_or("unavailable").to_owned();
            return Ok(unavailable(outcome, answer["result"].clone()));
        }
        let Some(registered) = self.handler(&call.kind, call.definition_version) else {
            // The child was granted an exact version. Another version may
            // behave differently, so the call ends here instead.
            let installed = self.installed_definitions().into_iter()
                .filter(|(kind, _)| *kind == call.kind).map(|(_, version)| version).collect::<Vec<_>>();
            let (outcome, reason) = if installed.is_empty() {
                ("unavailable", "no registered native definition for this tool")
            } else {
                ("failed", "this version of the tool was replaced; nothing was executed. A new child can use an installed version")
            };
            let result = serde_json::json!({
                "reason": reason,
                "kind": call.kind,
                "definition_version": call.definition_version,
                "installed_versions": installed,
            });
            // A model child reads its results back from the ledger.
            if model_child {
                self.store.record_unexecuted_child_tool(parent, call.task_id, &serde_json::json!({"outcome": outcome, "result": result}))?;
            }
            return Ok(unavailable(outcome.into(), result));
        };
        // Freeze the tool input as the subtask's sealed input object.
        let bytes = serde_json::to_vec(&call.input)?;
        let sealed = self
            .store
            .cas
            .seal_object(
                &bytes,
                "application/json",
                "model-child-tool",
                "model-child-tool-input",
                1,
            )
            .map_err(|error| {
                self.store.close_external_writer();
                error
            })?;
        let admitted = self.store.claim_child_tool_task(
            parent,
            call.task_id,
            &call.kind,
            call.definition_version,
            sealed.object,
            registered.descriptor.implementation_ref.clone(),
        );
        let Some(claim) = (match admitted {
            Ok(claim) => claim,
            Err(error) if error.is::<shenko_store::ModelChildBudgetExceeded>() => {
                return Ok(unavailable("failed".into(), serde_json::json!({"reason": error.to_string()})));
            }
            Err(error) => return Err(error),
        })
        else {
            return Ok(unavailable(
                "unknown".into(),
                serde_json::json!({
                    "reason": "the tool subtask already exists; read its durable result",
                    "kind": call.kind,
                }),
            ));
        };
        let context = CallContext {
            caller_instance_id: self.instance_id,
            role_revision: registered.descriptor.role_revision.clone(),
            task_id: Some(call.task_id),
            expected_task_revision: Some(claim.invocation.task_revision.0),
            invocation_id: Some(claim.invocation.invocation_id),
            controller_epoch: claim.invocation.epoch,
            software_generation: claim.software_generation.clone(),
            authority_refs: registered.descriptor.authority_refs.clone(),
            trace_id: EntityId::new(),
        };
        let invocation = NativeTaskInvocation {
            context,
            task_invocation: claim.invocation.clone(),
            task: claim.task.clone(),
            operation_id: claim.operation_id,
            authority: authority.clone(),
            input: call.input.clone(),
            child_tools: Some(self.tool_runtime()),
            cancellation: cancellation.child_token(),
        };
        let stop = invocation.cancellation.clone();
        let _cancel_on_drop = stop.clone().drop_guard();
        let executed = match tokio::time::timeout(self.tool_timeout, self.execute_tool(&registered, invocation)).await {
            Ok(result) => result,
            Err(_) => {
                stop.cancel();
                let current = self.store.external_task(call.task_id)?;
                if current.is_running() && let Some(operation) = self.store.get_operation(claim.operation_id)? {
                    let reason = format!("native handler exceeded {}s without a confirmed result", self.tool_timeout.as_secs());
                    self.store.interrupt_native_wait(&current, &operation, &reason)?;
                }
                // 巡检也可能已经结算，或需要撤销未武装的 invocation。只披露账本事实。
                return self.read_tool_outcome(call, &self.store.external_task(call.task_id)?);
            }
        };
        let operation = match executed {
            Ok(operation) => operation,
            Err(error) => {
                let current = self.store.external_task(claim.task.task_id)?;
                if self.store.find_external_operation(claim.operation_id)?.is_some() {
                    park_managed(&self.store, &current, "reconciling",
                        &format!("tool handler did not produce a settled result: {error}"), true);
                    return Ok(unavailable("unknown".into(), serde_json::json!({
                        "reason": format!("tool handler failed after it started: {error}"), "kind": call.kind,
                    })));
                }
                if retry_unarmed(&error, current.agent_id) {
                    park_managed(&self.store, &current, "reconciling", &error.to_string(), true);
                    // This is local scheduling information, not an invented
                    // Failed/Unknown operation or a terminal tool result.
                    return Ok(unavailable("unavailable".into(), serde_json::json!({
                        "reason": error.to_string(), "kind": call.kind, "retry_pending": true,
                    })));
                }
                let reason = if error.is::<shenko_kernel::task::NativeInputError>() {
                    error.to_string()
                } else { format!("tool handler failed: {error:#}") };
                let settled = settle_not_executed(&self.store, &claim, authority.clone(), &reason);
                return Ok(ChildToolOutcome {
                    evidence_ref: settled.map(|result| result.evidence_ref),
                    ..unavailable("failed".into(), serde_json::json!({"reason": reason, "kind": call.kind}))
                });
            }
        };
        ensure!(operation.operation_id == claim.operation_id && operation.task_id == claim.task.task_id,
            "handler returned a different task/operation identity");
        if let Err(error) = validate_native_resource_binding(
            &self.store,
            &registered.contracts,
            &operation,
            claim.invocation.node_id,
        ) {
            park_managed(
                &self.store,
                &claim.task,
                "reconciling",
                &format!("native resource binding rejected: {error}"),
                true,
            );
            return Ok(unavailable(
                "unknown".into(),
                serde_json::json!({
                    "reason": format!("native resource binding rejected: {error}"),
                    "kind": call.kind,
                }),
            ));
        }
        if operation.state != OperationState::Resolved {
            // Tool calls use the same unresolved-operation boundary as the
            // managed dispatcher. An observed-but-unsettled attempt is not
            // eligible for T2, and must not become a generic completion error
            // that hides its original evidence or encourages a new attempt.
            park_managed(&self.store, &claim.task, "reconciling",
                "armed tool operation is unresolved; query original evidence without replay", true);
            return Self::unsettled_tool_outcome(&self.store, call, &operation);
        }
        let outcome = match operation.outcome {
            Some(OperationOutcome::Succeeded) => "succeeded",
            Some(OperationOutcome::Cancelled) => "cancelled",
            Some(OperationOutcome::Failed) | Some(OperationOutcome::Interrupted) => "failed",
            None => "unknown",
        };
        // T2 binds the resolved operation to the durable result entry.
        let settled = self.store.complete_native_task(&claim, &operation)?;
        Ok(ChildToolOutcome {
            call_id: call.call_id.clone(),
            kind: call.kind.clone(),
            definition_version: call.definition_version,
            task_id: call.task_id,
            operation_id: operation.operation_id,
            outcome: outcome.into(),
            result: settled.as_ref().and_then(|result| result.result.clone()),
            evidence_ref: settled.as_ref().map(|result| result.evidence_ref.clone()),
        })
    }

    /// An unresolved operation can have genuine E1 without an accepted T2.
    /// Return its original observation on both first delivery and later reads;
    /// never imply that missing T2 means no request ran or no evidence exists.
    /// This read needs only the durable Store, not an installed handler or a
    /// live runtime, so transcript reconstruction cannot replay an effect.
    pub(crate) fn unsettled_tool_outcome(
        store: &Store,
        call: &ChildToolCall,
        operation: &OperationRecord,
    ) -> Result<ChildToolOutcome> {
        ensure!(operation.task_id == call.task_id, "unresolved tool operation belongs to another task");
        let attempt = store.external_operation_attempt(operation.operation_id)?;
        let evidence = attempt.final_receipt_id.map(|id| store.external_evidence(id)).transpose()?;
        if let Some(evidence) = &evidence {
            ensure!(evidence.operation_id == Some(operation.operation_id) && evidence.attempt_id == Some(attempt.attempt_id),
                "unresolved tool receipt belongs to another operation/attempt");
        }
        let result = match evidence.as_ref().and_then(|receipt| receipt.normalized_ref.as_ref()) {
            Some(object) if object.bytes <= 512 * 1024 => {
                let bytes = store.cas.read_object(&object.digest)?;
                ensure!(bytes.len() as u64 == object.bytes && Digest::blake3(&bytes) == object.digest,
                    "unresolved native evidence identity mismatch");
                Some(serde_json::from_slice(&bytes)?)
            }
            Some(object) => Some(serde_json::json!({"status":"unknown","normalized_result_ref":object,
                "content_included":false,"reason":"normalized observation exceeds the inline result bound"})),
            None => None,
        };
        Ok(ChildToolOutcome { call_id: call.call_id.clone(), kind: call.kind.clone(), definition_version: call.definition_version,
            task_id: call.task_id, operation_id: operation.operation_id, outcome: "unknown".into(),
            result, evidence_ref: evidence.map(|receipt| receipt.raw_ref) })
    }

    /// Crate-visible view of the in-memory scan position for tests and
    /// diagnostics. It is scheduling state only — never a completion
    /// watermark and never consulted for durable truth.
    pub(crate) fn scan_snapshot(
        &self,
    ) -> (Option<(String, EntityId)>, Option<(String, EntityId)>) {
        match self.scan.lock() {
            Ok(state) => (state.cursor.clone(), state.upper.clone()),
            Err(_) => (None, None),
        }
    }

    /// Advance one durable candidate by at most one synchronous CAS step. Any
    /// handler wait (fresh `execute` or recovery `reconcile`) is delegated to a
    /// spawned managed execution; this pass itself never awaits a handler.
    /// `NoCapacity` means the worker budget ran out BEFORE this candidate was
    /// touched — the caller must stop the scan without advancing the cursor
    /// past it, so it is retried first on the next pass.
    fn process(self: &Arc<Self>, task: &TaskRecord) -> Result<Visit> {
        if task.memos.contains_key(COGNITION_IMPORTED) {
            // Do not even rewrite the import into an ordinary retryable park.
            // Only an explicit local continuation may remove this marker.
            return Ok(Visit::Skipped);
        }
        if matches!(task.state, TaskState::Completing { .. }) {
            return Ok(if self.store.finish_native_completing(task.task_id)?.is_some() {
                Visit::Progressed
            } else {
                Visit::Skipped
            });
        }
        if task.is_terminal() || task.is_running() {
            return Ok(Visit::Skipped);
        }
        if !task.memos.contains_key(NATIVE_INPUT) {
            if park_reason(task) != Some("definition_unavailable") {
                self.store.park_native_task(
                    task.task_id,
                    task.record_revision,
                    "definition_unavailable",
                    "natural-language delegation has no deterministic native definition",
                    false,
                )?;
                return Ok(Visit::Progressed);
            }
            return Ok(Visit::Skipped);
        }
        if task.abort_request.is_some() {
            // Cancellation already fenced new claims. EvidenceIngress remains
            // independent; no current result/outbox is derived from late facts.
            return Ok(Visit::Skipped);
        }
        if let DispatchEligibility::Parked {
            until_utc: Some(until),
            ..
        } = &task.dispatch_eligibility
        {
            if until > &chrono::Utc::now() {
                return Ok(Visit::Skipped);
            }
        }
        let operation_id = memo_uuid(task, NATIVE_OPERATION_ID);
        let existing = match operation_id {
            Some(id) => self.store.get_operation(id)?,
            None => None,
        };
        if memo_flag(task, NATIVE_CHILD)
            && let Some(operation) = existing.as_ref().filter(|operation| operation.state == OperationState::Resolved)
        {
                // E1 already owns the conclusive result. Generic T2 does not
                // execute a handler or need to reinterpret its old receipt.
                // Keep the ORIGINAL implementation identity through settlement.
                let Some(claim) = self.store.claim_native_task(task.task_id, task.implementation_ref.clone(), true)? else {
                    return Ok(Visit::Skipped);
                };
                return self.settle_without_worker(&claim, operation);
        }
        if let Some(operation) = &existing
            && operation.state == OperationState::Reconciling
            && operation.outcome == Some(OperationOutcome::Interrupted)
            && self.store.interrupt_native_wait(task, operation, "handler interrupted; external effect unconfirmed")?
        {
            return Ok(Visit::Progressed);
        }
        if let Some(operation) = &existing
            && not_executed::record(&self.store, operation)?.is_some()
        {
            return Ok(Visit::Progressed);
        }
        if existing.is_none() && let Some(reason) = self.never_runs(task) {
            let Some(claim) = self.store.claim_native_task(task.task_id, task.implementation_ref.clone(), false)? else {
                return Ok(Visit::Skipped);
            };
            settle_not_executed(&self.store, &claim, not_executed::delegation(task, &claim), &reason);
            return Ok(Visit::Progressed);
        }
        // 换版导致的运行终止由上面的 never_runs 独立结算。原实现等待步骤 E1
        // 时只读账本，不重新领取并重置停放期限。迟到的结果在下轮扫描可见。
        if existing.is_none() && task.kind == crate::model_child::MODEL_CHILD_KIND
            && memo_flag(task, NATIVE_CHILD) && self.store.has_unresolved_model_child_step(task.task_id)?
        {
            return Ok(Visit::Skipped);
        }
        let registered = match self.frozen_handler(task) {
            Some(registered) => Some(registered),
            None => match existing.as_ref() {
                Some(operation) => self.recovery_handler(task, operation)?,
                None => None,
            },
        };
        let registered = match registered {
            Some(registered) => registered,
            None => {
                self.store.park_native_task(
                    task.task_id,
                    task.record_revision,
                    if memo_flag(task, NATIVE_CHILD) { "implementation_unavailable" } else { "handler_unavailable" },
                    "the exact frozen executable is not installed; retain its original operations and recovery artifact",
                    true,
                )?;
                return Ok(Visit::Progressed);
            }
        };
        if memo_flag(task, NATIVE_CHILD)
            && (task.implementation_ref.plugin_id
                != registered.descriptor.implementation_ref.plugin_id
                || task.implementation_ref.artifact_digest
                    != registered.descriptor.implementation_ref.artifact_digest)
        {
            self.park_current(
                task.task_id,
                "implementation_unavailable",
                "the frozen native implementation is not registered; install the original artifact",
                false,
            )?;
            return Ok(Visit::Progressed);
        }
        let recovery = memo_flag(task, NATIVE_RECOVERY) || existing.is_some();
        if recovery && existing.is_some() {
            let operation_id = operation_id.expect("checked above");
            let operation = existing.expect("checked above");
            if operation.state != OperationState::Resolved {
                // The original provider query runs in a managed execution so a
                // slow or unreachable handle cannot hold the dispatcher pass.
                match self.admission(task.task_id) {
                    // An in-flight reconciliation already owns this task; the
                    // candidate is visited and the scan must continue.
                    Admission::AlreadyManaged => return Ok(Visit::Skipped),
                    Admission::Full | Admission::Closed => return Ok(Visit::NoCapacity),
                    Admission::Open => {}
                }
                let implementation = if memo_flag(task, NATIVE_CHILD) {
                    task.implementation_ref.clone()
                } else {
                    registered.descriptor.implementation_ref.clone()
                };
                if !self.spawn_execution(
                    task.task_id,
                    registered,
                    WorkerJob::Settle {
                        task: task.clone(),
                        operation_id,
                        implementation,
                    },
                ) {
                    return Ok(Visit::NoCapacity);
                }
                return Ok(Visit::Progressed);
            }
            let Some(claim) = self.store.claim_native_task(
                task.task_id,
                registered.descriptor.implementation_ref.clone(),
                true,
            )?
            else {
                return Ok(Visit::Skipped);
            };
            return self.settle_without_worker(&claim, &operation);
        }
        if matches!(park_reason(task), Some(reason) if !matches!(reason,
            "handler_unavailable" | "reconciling") && !recovery)
        {
            return Ok(Visit::Skipped);
        }
        // The claim must never be created without a spawned owner to settle
        // it; capacity is checked before the CAS transitions Pending→Running.
        match self.admission(task.task_id) {
            Admission::AlreadyManaged => return Ok(Visit::Skipped),
            Admission::Full | Admission::Closed => return Ok(Visit::NoCapacity),
            Admission::Open => {}
        }
        let Some(claim) = self.store.claim_native_task(
            task.task_id,
            registered.descriptor.implementation_ref.clone(),
            false,
        )?
        else {
            return Ok(Visit::Skipped);
        };
        if claim.software_generation != self.generation {
            self.park_unowned_claim(
                task.task_id,
                claim.task.record_revision,
                "generation_unavailable",
                "registered runtime generation does not match the sealed task head",
                false,
            )?;
            return Ok(Visit::Progressed);
        }
        let input = match self.native_input(&claim.task) {
            Ok(input) => input,
            Err(error) => {
                self.park_unowned_claim(
                    task.task_id,
                    claim.task.record_revision,
                    "input_unavailable",
                    &format!("frozen native input cannot be resolved: {error}"),
                    false,
                )?;
                return Ok(Visit::Progressed);
            }
        };
        let context = CallContext {
            caller_instance_id: self.instance_id,
            role_revision: registered.descriptor.role_revision.clone(),
            task_id: Some(task.task_id),
            expected_task_revision: Some(claim.invocation.task_revision.0),
            invocation_id: Some(claim.invocation.invocation_id),
            controller_epoch: claim.invocation.epoch,
            software_generation: claim.software_generation.clone(),
            authority_refs: registered.descriptor.authority_refs.clone(),
            trace_id: EntityId::new(),
        };
        let authority = AuthorityRef {
            delegation_id: task.task_id,
            delegation_revision: RecordRevision(claim.invocation.task_revision.0),
            decision_ref: claim
                .task
                .created_by_step_id
                .unwrap_or(claim.invocation.invocation_id),
        };
        let invocation = NativeTaskInvocation {
            context,
            task_invocation: claim.invocation.clone(),
            task: claim.task.clone(),
            operation_id: claim.operation_id,
            authority,
            input,
            child_tools: Some(self.tool_runtime()),
            cancellation: Default::default(),
        };
        let task_id = claim.task.task_id;
        let claim_revision = claim.task.record_revision;
        if !self.spawn_execution(
            task_id,
            registered,
            WorkerJob::Execute { claim, invocation },
        ) {
            // Teardown closed admission between the pre-check and the spawn,
            // or the budget filled. The claim is already durable; park it as
            // reconciling so the armed operation is recovered from evidence,
            // never replayed or left unowned without a durable record.
            self.park_unowned_claim(
                task_id,
                claim_revision,
                "reconciling",
                "durable claim exists but admission closed before a managed execution owned it; reconcile on recovery",
                true,
            )?;
            return Ok(Visit::Progressed);
        }
        Ok(Visit::Progressed)
    }

    fn settle_without_worker(&self, claim: &NativeTaskClaim, operation: &OperationRecord) -> Result<Visit> {
        let settled = match self.store.complete_native_task(claim, operation) {
            Ok(settled) => settled,
            Err(error) if crate::dispatch::deferred_by_model_gate(&error) => {
                self.executions.lock().finished.push_back(claim.into());
                return Err(error);
            }
            Err(error) if error.downcast_ref::<shenko_types::error::ShenkoError>()
                .is_some_and(|error| error.is_control_preparation_changed_for(claim.task.agent_id)
                    || shenko_store::authority::is_superseded_plan(error)) =>
            {
                // The current T2 was not chosen, but its preceding claim WAS
                // committed. Return that exact claim to durable reconciliation
                // before allowing another pass; preserve its operation and E1.
                self.park_unowned_claim(claim.task.task_id, claim.task.record_revision,
                    "reconciling", "fresh settlement preparation changed; reconcile the original evidence", true)
                    .map_err(|parking| parking.context(format!("settlement preparation failed: {error:#}")))?;
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        Ok(if settled.is_some() { Visit::Progressed } else { Visit::Skipped })
    }

    fn park_unowned_claim(
        &self, task_id: EntityId, revision: RecordRevision, reason: &str, detail: &str, retry: bool,
    ) -> Result<()> {
        let parked = self.store.park_native_task(task_id, revision, reason, detail, retry)
            .map_err(|error| error.context(NativeClaimNeedsRecovery(task_id)))?;
        if !parked {
            return Err(NativeClaimNeedsRecovery(task_id).into());
        }
        Ok(())
    }

    fn park_current(
        &self,
        task_id: EntityId,
        reason: &str,
        detail: &str,
        retry: bool,
    ) -> Result<()> {
        let current = self.store.external_task(task_id)?;
        park_or_report(&self.store, task_id, current.record_revision, reason, detail, retry)
    }

    fn native_input(&self, task: &TaskRecord) -> Result<serde_json::Value> {
        self.store.native_task_input(task)
    }
}

/// Park from inside a managed execution where errors cannot propagate. The
/// park CAS is retried once against the current record revision; if even that
/// fails the durable state is untouched and normal recovery decides.
/// A task that committed an abort_request keeps its `cancel_requested`
/// disposition: a late worker outcome never relabels a cancelled task.
fn park_managed(store: &Store, task: &TaskRecord, reason: &str, detail: &str, retry: bool) {
    if task.abort_request.is_some() {
        return;
    }
    if let Err(error) = park_or_report(store, task.task_id, task.record_revision, reason, detail, retry) {
        // 旧授权已关闭时不能再用刷新后的修订覆盖新的持有者。保留原 claim 供恢复。
        if reason == "reconciling" && error.downcast_ref::<shenko_types::error::ShenkoError>()
            .is_some_and(|cause| shenko_store::authority::is_authority_stop(cause, store.capabilities().incarnation))
        {
            tracing::warn!(task_id=%task.task_id, %error, reason, "managed park fenced; recovery decides");
            return;
        }
        // A rejected park CAS is itself a runtime error the subject can read.
        store.journal_runtime_error(
            task.agent_id,
            shenko_store::RuntimeErrorContext {
                kind: "native_park".into(),
                source_module: module_path!().into(),
                message: format!("managed park rejected for {reason}: {error}"),
                step_no: None,
                task_id: Some(task.task_id),
                extra: serde_json::json!({ "reason": reason }),
            },
        );
        tracing::warn!(task_id=%task.task_id, %error, reason, "managed park rejected; recovery decides");
        if let Ok(current) = store.external_task(task.task_id) {
            if current.abort_request.is_some() {
                return;
            }
            if let Err(error) = park_or_report(store, task.task_id, current.record_revision, reason, detail, retry) {
                tracing::warn!(task_id=%task.task_id, %error, reason, "managed park retry rejected; recovery decides");
            }
        }
    }
}

fn park_or_report(
    store: &Store,
    task_id: EntityId,
    expected_revision: RecordRevision,
    reason: &str,
    detail: &str,
    retry: bool,
) -> Result<()> {
    store.park_native_task(task_id, expected_revision, reason, detail, retry)?;
    Ok(())
}

fn validate_native_resource_binding(
    store: &Store,
    contracts: &[EffectContract],
    operation: &OperationRecord,
    expected_node: EntityId,
) -> Result<()> {
    if contracts.is_empty() {
        return Ok(());
    }
    let mismatch = |field: &'static str, expected: String, actual: String| {
        NativeEffectContractMismatch {
            operation_name: operation.operation_name.clone(),
            field,
            expected,
            actual,
        }
    };
    let bytes = store.cas.read_object(&operation.resource_bindings_ref.digest)?;
    ensure!(
        bytes.len() as u64 == operation.resource_bindings_ref.bytes
            && Digest::blake3(&bytes) == operation.resource_bindings_ref.digest,
        mismatch(
            "resource_bindings_ref bytes",
            "the sealed object length and blake3 digest".into(),
            format!(
                "{} bytes, {}",
                operation.resource_bindings_ref.bytes, operation.resource_bindings_ref.digest
            ),
        )
    );
    let bindings: ResourceBindings = serde_json::from_slice(&bytes).map_err(|error| {
        mismatch(
            "resource_bindings_ref codec",
            "a ResourceBindings JSON object".into(),
            error.to_string(),
        )
    })?;
    ensure!(
        !bindings.provider.trim().is_empty(),
        mismatch(
            "resource_bindings.provider",
            "a non-empty provider identity".into(),
            bindings.provider,
        )
    );
    ensure!(
        bindings.runtime_node == expected_node.to_string(),
        mismatch(
            "resource_bindings.runtime_node",
            expected_node.to_string(),
            bindings.runtime_node,
        )
    );
    ensure!(
        !bindings.capability_level.trim().is_empty(),
        mismatch(
            "resource_bindings.capability_level",
            "a non-empty capability level".into(),
            bindings.capability_level,
        )
    );
    Ok(())
}

/// One managed execution lifetime: exactly one durable claim or settlement,
/// one handler wait, then a single settlement attempt. Every outcome that is
/// not a committed T2 leaves an explicit durable park; a lost worker is
/// reclaimed by `reclaim_finished` and a lost process by startup recovery.
async fn drive_execution(
    store: Arc<Store>,
    registered: RegisteredHandler,
    job: WorkerJob,
    cancellation: tokio_util::sync::CancellationToken,
    owned: &OnceLock<ManagedClaim>,
) {
    match job {
        WorkerJob::Execute { claim, invocation } => {
            owned.get_or_init(|| (&claim).into());
            let task_id = invocation.task.task_id;
            let agent_id = invocation.task.agent_id;
            let authority = invocation.authority.clone();
            let operation = match execute_native_handler_with_contracts(
                registered.handler.as_ref(),
                invocation,
                registered.contracts.clone(),
            ).await
                .and_then(|operation| {
                    validate_native_resource_binding(
                        &store,
                        &registered.contracts,
                        &operation,
                        claim.invocation.node_id,
                    )?;
                    Ok(operation)
                }) {
                Ok(operation) => operation,
                Err(error) => {
                    // 整次运行尚无结果 operation，并不能证明它没有武装步骤。
                    let has_operation = match store.find_external_operation(claim.operation_id).and_then(|operation| {
                        if operation.is_none() && claim.task.kind == crate::model_child::MODEL_CHILD_KIND {
                            return store.has_unresolved_model_child_step(task_id);
                        }
                        Ok(operation.is_some())
                    }) {
                        Ok(armed) => armed,
                        Err(read_error) => {
                            tracing::warn!(task_id=%task_id, %read_error,
                                "cannot prove that nothing was armed; retaining the durable claim for recovery");
                            return;
                        }
                    };
                    if !has_operation && (cancellation.is_cancelled() || retry_unarmed(&error, agent_id)) {
                        if let Some(current) = fetch_task(&store, task_id) {
                            // The existing durable retry timer and scan
                            // cursor release this worker without T1/T2.
                            // A retry reclaims the same operation ID;
                            // an actual operation always uses Settle.
                            park_managed(&store, &current, "reconciling", &error.to_string(), true);
                        }
                        return;
                    }
                    // 只有能证明从未启动的参数错误才能直接结算，已有操作仍须记录并对账。
                    if !has_operation && error.is::<shenko_kernel::task::NativeInputError>() {
                        settle_not_executed(&store, &claim, authority, &error.to_string());
                        return;
                    }
                    // the handler failure is also a runtime fact
                    // the owning subject can read; journaling is fail-soft.
                    store.journal_runtime_error(
                        agent_id,
                        shenko_store::RuntimeErrorContext {
                            kind: "native_execute".into(),
                            source_module: module_path!().into(),
                            message: format!("native handler did not produce a settled result: {error}"),
                            step_no: None,
                            task_id: Some(task_id),
                            extra: serde_json::json!({}),
                        },
                    );
                    let current = match store.external_task(task_id) {
                        Ok(task) => task,
                        Err(read_error) => {
                            tracing::warn!(task_id=%task_id, %read_error, "task read failed; recovery decides");
                            return;
                        }
                    };
                    let detail = format!("native handler did not produce a settled result: {error}");
                    if has_operation {
                        park_managed(&store, &current, "reconciling", &detail, true);
                    } else {
                        settle_not_executed(&store, &claim, authority, &error.to_string());
                    }
                    return;
                }
            };
            let Some(task) = fetch_task(&store, task_id) else { return };
            if operation.task_id != task_id || operation.operation_id != claim.operation_id {
                store.journal_runtime_error(
                    agent_id,
                    shenko_store::RuntimeErrorContext {
                        kind: "native_handler_contract".into(),
                        source_module: module_path!().into(),
                        message: "handler returned an operation with a different task/operation identity".into(),
                        step_no: None,
                        task_id: Some(task_id),
                        extra: serde_json::json!({}),
                    },
                );
                park_managed(
                    &store,
                    &task,
                    "handler_contract_violation",
                    "handler returned an operation with a different task/operation identity",
                    false,
                );
                return;
            }
            if operation.state == OperationState::Resolved {
                settle_claim(&store, &task, &claim, operation);
            } else {
                park_managed(
                    &store,
                    &task,
                    "reconciling",
                    "armed native operation is unresolved; query original evidence before any replay",
                    true,
                );
            }
        }
        WorkerJob::Settle {
            task,
            operation_id,
            implementation,
        } => {
            // The handler owns propagation and joining. An outer select would
            // drop a reader that still owns a guest or an E1 writer.
            let result = registered.handler.reconcile_with_cancellation(
                &task, operation_id, cancellation,
            ).await;
            let operation = match result {
                Ok(Some(operation)) => operation,
                Ok(None) => return,
                Err(error) => {
                    store.journal_runtime_error(
                        task.agent_id,
                        shenko_store::RuntimeErrorContext {
                            kind: "native_reconcile".into(),
                            source_module: module_path!().into(),
                            message: format!("original operation remains unresolved: {error}"),
                            step_no: None,
                            task_id: Some(task.task_id),
                            extra: serde_json::json!({ "operation_id": operation_id.to_string() }),
                        },
                    );
                    park_managed(
                        &store,
                        &task,
                        "reconciling",
                        &format!("original operation remains unresolved: {error}"),
                        true,
                    );
                    return;
                }
            };
            if operation.task_id != task.task_id || operation.operation_id != operation_id {
                park_managed(
                    &store, &task, "handler_contract_violation",
                    "reconciliation returned a different task/operation identity", false,
                );
                return;
            }
            if operation.state != OperationState::Resolved {
                park_managed(
                    &store,
                    &task,
                    "reconciling",
                    "original armed operation has no conclusive outcome; no replay",
                    true,
                );
                return;
            }
            let claim = match store.claim_native_task(task.task_id, implementation, true) {
                Ok(Some(claim)) => claim,
                Ok(None) => return,
                Err(error) => {
                    store.journal_runtime_error(
                        task.agent_id,
                        shenko_store::RuntimeErrorContext {
                            kind: "native_settlement".into(),
                            source_module: module_path!().into(),
                            message: format!("settlement-only claim could not be made: {error}"),
                            step_no: None,
                            task_id: Some(task.task_id),
                            extra: serde_json::json!({ "operation_id": operation_id.to_string() }),
                        },
                    );
                    tracing::warn!(task_id=%task.task_id, %error, "settlement-only claim failed; recovery decides");
                    if let Some(task) = fetch_task(&store, task.task_id) {
                        park_managed(
                            &store,
                            &task,
                            "reconciling",
                            "settlement-only claim could not be made; reconcile again",
                            true,
                        );
                    }
                    return;
                }
            };
            owned.get_or_init(|| (&claim).into());
            match store.complete_native_task(&claim, &operation) {
                Ok(Some(_)) | Ok(None) => {}
                Err(error) => {
                    store.journal_runtime_error(
                        task.agent_id,
                        shenko_store::RuntimeErrorContext {
                            kind: "native_settlement".into(),
                            source_module: module_path!().into(),
                            message: format!("resolved operation could not be committed: {error}"),
                            step_no: None,
                            task_id: Some(task.task_id),
                            extra: serde_json::json!({ "operation_id": operation_id.to_string() }),
                        },
                    );
                    tracing::warn!(task_id=%task.task_id, %error, "native settlement failed; recovery decides");
                    if let Some(task) = fetch_task(&store, task.task_id) {
                        park_managed(
                            &store,
                            &task,
                            "reconciling",
                            "resolved operation could not be committed; reconcile evidence and retry",
                            true,
                        );
                    }
                }
            }
        }
    }
}

/// An ordinary change of the subject head, or a handler that has to wait, says
/// nothing about the action: with no operation it starts again later.
fn retry_unarmed(error: &anyhow::Error, agent_id: EntityId) -> bool {
    error.is::<NativeTaskDeferred>()
        || error.downcast_ref::<shenko_types::error::ShenkoError>()
            .is_some_and(|error| error.is_control_preparation_changed_for(agent_id)
                || shenko_store::authority::is_superseded_plan(error))
}

/// Give the owner a definite failure for a claim that armed no operation.
/// When the result itself cannot be recorded, the task is tried again.
pub(crate) fn settle_not_executed(
    store: &Store, claim: &NativeTaskClaim, authority: AuthorityRef, reason: &str,
) -> Option<TaskResult> {
    let error = match not_executed::settle(store, claim, authority, reason) {
        Ok(result) => return result,
        Err(error) => error,
    };
    tracing::warn!(task_id=%claim.task.task_id, %error, "the result of an action that did not run was not recorded; it will be retried");
    if let Some(current) = fetch_task(store, claim.task.task_id) {
        park_managed(store, &current, "reconciling", &format!("{reason}; its result was not recorded: {error}"), true);
    }
    None
}

/// Settle the stable claim of a fresh execution. `complete_native_task`
/// compares claim identity (task revision, invocation, epoch) against the
/// CURRENT task record, so a cancelled or superseded claim silently keeps the
/// parked state instead of writing a late T2.
fn settle_claim(store: &Store, task: &TaskRecord, claim: &NativeTaskClaim, operation: OperationRecord) {
    match store.complete_native_task(claim, &operation) {
        Ok(Some(_)) | Ok(None) => {}
        Err(error) => {
            tracing::warn!(task_id=%task.task_id, %error, "native settlement failed; recovery decides");
            park_managed(
                store,
                task,
                "reconciling",
                "resolved operation could not be committed; reconcile evidence and retry",
                true,
            );
        }
    }
}

fn fetch_task(store: &Store, task_id: EntityId) -> Option<TaskRecord> {
    match store.external_task(task_id) {
        Ok(task) => Some(task),
        Err(error) => {
            tracing::warn!(task_id=%task_id, %error, "task read failed; recovery decides");
            None
        }
    }
}

impl Drop for NativeChildService {
    /// A destructor cannot await a guest. Signal cancellation but retain the
    /// worker future so it can join the real executor and preserve late E1.
    /// Only `close_and_join` is a completed shutdown barrier; dropping this
    /// fallback does not claim that effects have stopped.
    fn drop(&mut self) {
        let executions = self.executions.get_mut();
        executions.closed = true;
        for (_, worker) in executions.workers.drain() {
            worker.cancellation.cancel();
        }
    }
}

pub struct NativeChildPlugin;
impl Plugin for NativeChildPlugin {
    type Config = (Arc<Store>, RuntimeGeneration);
    type Input = Arc<NativeChildService>;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("shenko-native-child-runtime")
    }

    fn prepare(
        &self,
        (store, generation): Self::Config,
    ) -> Result<Self::Input, Self::PrepareError> {
        Ok(Arc::new(NativeChildService::new(store, generation)))
    }

    async fn apply(&self, ctx: Context, service: &Self::Input) -> Result<(), Self::ApplyError> {
        // Freeze the built-in implementation during runtime startup, before
        // policy discovery can install a tool on a Tokio worker. The hashing
        // and sealing stay blocking, but run off the async executor.
        service
            .retain_builtin_artifact()
            .await
            .map_err(std::io::Error::other)?;
        // Same-Fiber restart reuses this sealed service: reactivate only after
        // any in-flight close barrier and after aborted Running claims were
        // recovered into query-only reconciliation. On first publication,
        // recovery belongs to the owning composition root, not catalog discovery.
        let epoch = service
            .reopen()
            .await
            .map_err(std::io::Error::other)?;
        let _publication = ctx
            .provide(service.clone())
            .map_err(std::io::Error::other)?;
        // Worker lifetime is bound to the runtime, not to the service Arc:
        // shutdown closes admission and signals/joins every real execution
        // before `stop()` returns, so a retained service handle can never let
        // a worker commit effects after teardown reported complete.
        let teardown = service.clone();
        ctx.effect(move || async move {
            teardown.close_and_join(epoch).await;
        })
        .map_err(std::io::Error::other)?;
        Ok(())
    }
}

/// Each handler has a real Cordis generation lifetime. Removal prevents new
/// claims while the original operation/reader remains durable for reconciliation.
pub struct NativeTaskHandlerPlugin;
impl NativeTaskHandlerPlugin {
    /// Install only the historical origin's receipt reader in this Cordis
    /// generation. It grants no fresh definition, capability, help or tool.
    /// The handler must reject execute and validate its original contract and
    /// frozen payload before querying; only Settle can select this entry.
    pub fn install_recovery(
        ctx: Context,
        handler: Arc<dyn NativeTaskHandler>,
    ) -> Result<(), std::io::Error> {
        let service = ctx
            .try_service::<NativeChildService>()
            .map_err(std::io::Error::other)?;
        let (key, epoch) = service
            .install_handler(handler, true)
            .map_err(std::io::Error::other)?;
        ctx.effect_sync(move || service.uninstall(&key, epoch))
            .map_err(std::io::Error::other)?;
        Ok(())
    }
}

impl Plugin for NativeTaskHandlerPlugin {
    type Config = Arc<dyn NativeTaskHandler>;
    type Input = Arc<dyn NativeTaskHandler>;
    type PrepareError = Infallible;
    type ApplyError = std::io::Error;

    fn name(&self) -> Cow<'_, str> {
        Cow::Borrowed("shenko-native-task-handler")
    }

    fn inject(&self) -> InjectSpec {
        InjectSpec::none().require(NativeChildService::NAME)
    }

    fn prepare(&self, handler: Self::Config) -> Result<Self::Input, Self::PrepareError> {
        Ok(handler)
    }

    async fn apply(&self, ctx: Context, handler: &Self::Input) -> Result<(), Self::ApplyError> {
        let service = ctx
            .try_service::<NativeChildService>()
            .map_err(std::io::Error::other)?;
        let (key, epoch) = service
            .install(handler.clone())
            .map_err(std::io::Error::other)?;
        ctx.effect_sync(move || service.uninstall(&key, epoch))
            .map_err(std::io::Error::other)?;
        // Live registration: while this definition is installed the runtime's
        // discovery view names it, its effect contracts and its capabilities.
        // The withdrawal runs in the same generation teardown, so an
        // uninstall cannot leave a stale provider or capability behind.
        register_native_definition(&ctx, handler.as_ref())?;
        Ok(())
    }
}

/// Publish one installed native definition in the live runtime registry.
///
/// The provider view names the exact implementation, the effect
/// contracts of the definition's operations, the capabilities it offers and
/// the usability package of every capability. Everything registered
/// here is withdrawn in the same generation teardown, so an uninstall cannot
/// leave a stale provider, capability or help document behind.
fn register_native_definition(
    ctx: &Context,
    handler: &dyn NativeTaskHandler,
) -> Result<(), std::io::Error> {
    let descriptor = handler.descriptor().map_err(std::io::Error::other)?;
    let runtime = match ctx.try_service::<shenko_kernel::runtime::PluginRuntime>() {
        Ok(runtime) => runtime,
        Err(error) => {
            // The definition itself is installed; the live discovery view is
            // not. This is an assembly fact, not a silent success.
            tracing::warn!(
                kind = %descriptor.kind,
                %error,
                "native definition installed without a live runtime registry"
            );
            return Ok(());
        }
    };
    let implementation = descriptor.implementation();
    let provider_id = format!("native.{}", descriptor.kind);
    let declarations = handler.capabilities();
    let operations = validated_effect_contracts(handler)
        .map_err(std::io::Error::other)?
        .into_iter()
        .map(|contract| shenko_types::plugin_runtime::OperationEffectView {
            operation_name: contract.operation_name.clone(),
            effect_contract: contract,
        })
        .collect();
    let provider = runtime
        .register_provider(shenko_kernel::runtime::ProviderRegistration {
            provider_id: provider_id.clone(),
            kind: "native.task".into(),
            version: descriptor.definition_version.to_string(),
            plugin_id: descriptor.implementation_ref.plugin_id,
            implementation: implementation.clone(),
            description: descriptor.prompt_section.clone().unwrap_or_else(|| {
                format!("native task definition {}", descriptor.kind)
            }),
            operations,
            capabilities: declarations
                .iter()
                .map(|declaration| declaration.capability_id.clone())
                .collect(),
            health: shenko_types::plugin_runtime::ProviderHealth::Installed,
        })
        .map_err(std::io::Error::other)?;
    let mut capability_handles = Vec::new();
    let mut help_handles = Vec::new();
    for declaration in &declarations {
        let handle = runtime
            .register_capability(shenko_kernel::runtime::CapabilityRegistration {
                capability_id: declaration.capability_id.clone(),
                version: declaration.version.clone(),
                description: declaration.description.clone(),
                plugin_id: descriptor.implementation_ref.plugin_id,
                provider_id: Some(provider_id.clone()),
                enabled: true,
            })
            .map_err(std::io::Error::other)?;
        capability_handles.push(handle);
        // usability package: what the capability is for, when it
        // applies and where its own limits are. The text comes from the
        // installed implementation, not from a product feature list.
        let (applies_when, does_not_apply_when, mut limitations, recovery) =
            match handler.capability_usability(&declaration.capability_id) {
                Some(usability) => (
                    usability.applies_when,
                    usability.does_not_apply_when,
                    usability.limitations,
                    usability.recovery,
                ),
                None => (
                    vec![format!(
                        "the definition {}@{} is installed in this runtime",
                        descriptor.kind, descriptor.definition_version
                    )],
                    vec![format!("the definition {} is not installed", descriptor.kind)],
                    Vec::new(),
                    None,
                ),
            };
        limitations.push(
            "registration and successful example calls do not prove natural-task model usability; model_verification stays unverified until rubric evidence exists".into(),
        );
        let help = runtime
            .register_help(shenko_kernel::runtime::HelpRegistration {
                capability_id: declaration.capability_id.clone(),
                version: declaration.version.clone(),
                purpose: declaration.description.clone(),
                key_methods: declaration.usage.clone().into_iter().collect(),
                applies_when,
                does_not_apply_when,
                schema_help: Some(format!(
                    "native task definition {} schema version {}",
                    descriptor.kind, descriptor.definition_version
                )),
                limitations,
                recovery: recovery.or(Some(
                    "inspect the original operation and implementation evidence; never replay an unknown external effect".into(),
                )),
                implementation: implementation.clone(),
            })
            .map_err(std::io::Error::other)?;
        help_handles.push(help);
    }
    let teardown_runtime = runtime.clone();
    let teardown_provider = provider.clone();
    ctx.effect_sync(move || {
        for handle in &capability_handles {
            teardown_runtime.withdraw_capability(handle);
        }
        for handle in &help_handles {
            teardown_runtime.withdraw_help(handle);
        }
        teardown_runtime.withdraw_provider(&teardown_provider);
    })
    .map_err(std::io::Error::other)?;
    bind_egress_declarations(ctx, handler, &descriptor)
}

/// Register the egress one native definition's implementation declared.
///
/// The draft names the capability and the scope; the installing definition
/// supplies its own plugin identity, so a handler cannot declare reachability
/// under another plugin. Registering, handing the authority to the handler and
/// withdrawing on teardown all happen in this generation, so a retired
/// definition cannot keep using the scope it used to have.
///
/// A missing root policy does not fail the installation: the definition is
/// still a fact of this runtime, but it has no declaration in force, so every
/// egress attempt it makes is refused. That is the same fail-closed outcome as
/// a declaration that was never written, and the warning says which it was.
fn bind_egress_declarations(
    ctx: &Context,
    handler: &dyn NativeTaskHandler,
    descriptor: &NativeTaskDescriptor,
) -> Result<(), std::io::Error> {
    let drafts = handler.egress_declarations();
    if drafts.is_empty() {
        return Ok(());
    }
    let policy = match ctx.try_service::<shenko_kernel::policy::PluginPolicyRegistry>() {
        Ok(policy) => policy,
        Err(error) => {
            tracing::warn!(
                kind = %descriptor.kind,
                %error,
                "native definition declares egress but no root policy registry is published; its egress is refused"
            );
            return Ok(());
        }
    };
    let offered: std::collections::BTreeSet<String> = handler
        .capabilities()
        .into_iter()
        .map(|capability| capability.capability_id)
        .collect();
    let plugin_id = descriptor.implementation_ref.plugin_id;
    let mut handles = Vec::new();
    for draft in drafts {
        let capability_id = draft.capability_id.clone();
        if !offered.contains(&capability_id) {
            for handle in &handles {
                policy.withdraw_declaration(handle);
            }
            return Err(std::io::Error::other(format!(
                "native definition {} declares egress for capability {} it does not offer",
                descriptor.kind, capability_id
            )));
        }
        let handle = match policy.declare(draft.bind(plugin_id)) {
            Ok(handle) => handle,
            Err(error) => {
                for handle in &handles {
                    policy.withdraw_declaration(handle);
                }
                return Err(std::io::Error::other(format!(
                    "native definition {} egress declaration for {} was refused: {error}",
                    descriptor.kind, capability_id
                )));
            }
        };
        if let Err(error) = handler.bind_egress(plugin_id, &handle.authority()) {
            policy.withdraw_declaration(&handle);
            for registered in &handles {
                policy.withdraw_declaration(registered);
            }
            return Err(std::io::Error::other(format!(
                "native definition {} did not bind the egress authority of {}: {error}",
                descriptor.kind, capability_id
            )));
        }
        handles.push(handle);
    }
    let teardown_policy = policy.clone();
    let teardown_handles = handles.clone();
    if let Err(error) = ctx.effect_sync(move || {
        for handle in &teardown_handles {
            teardown_policy.withdraw_declaration(handle);
        }
    }) {
        for handle in &handles {
            policy.withdraw_declaration(handle);
        }
        return Err(std::io::Error::other(error));
    }
    Ok(())
}

#[cfg(test)]
mod subject_prompt_tests {
    use super::*;
    use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
    use shenko_kernel::Supervisor;
    use shenko_types::commit::CommitRef;
    use shenko_types::effect::{
        EffectContract, EffectContractBuilder, GuaranteeBasis, IdempotencyGuarantee,
        ResourceAccess,
    };
    use shenko_types::{
        ids::LedgerSeq,
        object::{ObjectRef, SchemaRef},
        operation::{
            EffectStatus, OperationContractRef, OperationOutcome, OperationRecord, OperationState,
            ResourceBindings,
        },
        task::ImplementationRef,
    };

    struct FakeHandler {
        kind: &'static str,
    }

    #[async_trait]
    impl NativeTaskHandler for FakeHandler {
        fn descriptor(&self) -> Result<NativeTaskDescriptor> {
            Ok(NativeTaskDescriptor {
                kind: self.kind.into(),
                definition_version: 1,
                implementation_ref: ImplementationRef {
                    plugin_id: EntityId::derived("native-plugin", self.kind.as_bytes()),
                    artifact_digest: Digest::blake3(self.kind.as_bytes()),
                    registry_revision: 0,
                },
                role_revision: "fixture".into(),
                authority_refs: vec![],
                prompt_section: Some(format!("fixture help for {}", self.kind)),
            })
        }

        fn subject_calls_directly(&self) -> bool { self.kind == "plugin.look" }

        fn effect_contracts(&self) -> Result<Vec<EffectContract>> {
            let descriptor = self.descriptor()?;
            Ok(vec![EffectContractBuilder::new(
                descriptor.implementation_ref.plugin_id,
                descriptor.implementation(),
                format!("{}.v1", self.kind),
                descriptor.definition_version,
            )
            .resource("fixture_resource", "fixture_selector", ResourceAccess::Read)
            .idempotency(IdempotencyGuarantee::BestEffort)
            .basis(GuaranteeBasis::ClaimOnly)
            .build()])
        }

        async fn execute(&self, _invocation: NativeTaskInvocation) -> Result<OperationRecord> {
            Err(anyhow::anyhow!("prompt fixture never executes"))
        }

        async fn reconcile(&self, _task: &TaskRecord, _operation_id: EntityId) -> Result<OperationRecord> {
            Err(anyhow::anyhow!("prompt fixture never reconciles"))
        }
    }

    #[test]
    fn subject_prompt_hides_execution_definitions_but_children_keep_them() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-subject-prompt-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
        let service = Arc::new(NativeChildService::new(store.clone(), RuntimeGeneration::new("fixture")));
        service.install(Arc::new(FakeHandler { kind: "history.query" }))?;
        service.install(Arc::new(FakeHandler { kind: "wasi.exec" }))?;
        service.install(Arc::new(FakeHandler { kind: "model.child" }))?;
        service.install(Arc::new(FakeHandler { kind: "plugin.look" }))?;
        use shenko_types::tool::provider_tool_name;
        let subject = service.offered_tools(None);
        let names: Vec<_> = subject.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(names, [provider_tool_name("task", "history.query", 1),
                           provider_tool_name("task", "model.child", 1),
                           provider_tool_name("task", "plugin.look", 1)]);
        assert!(!subject[1].description.contains("plugin.look"), "what it calls itself is not in the grant list");
        assert!(subject[1].description.contains("- wasi.exec 1"), "the subject reads what it can grant");
        let grants = [shenko_types::output::ModelChildTool { kind: "wasi.exec".into(), definition_version: 1 }];
        let child = service.offered_tools(Some(&grants));
        assert_eq!(child.len(), 1);
        assert_eq!(child[0].name, provider_tool_name("task", "wasi.exec", 1));
        assert!(service.offered_tools(Some(&[])).is_empty());
        drop(service);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn installed_effect_contract_is_disclosed_and_withdrawn_with_its_handler() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-contract-view-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
        let generation = RuntimeGeneration::new("fixture");
        let supervisor = Supervisor::new(generation.clone());
        supervisor.publish_services().await?;
        supervisor
            .spawn(NativeChildPlugin, (store.clone(), generation))
            .await?;
        let handler = Arc::new(FakeHandler { kind: "history.query" });
        let expected = handler.effect_contracts()?.remove(0);
        let fiber = supervisor
            .spawn(NativeTaskHandlerPlugin, handler)
            .await?;
        let provider = supervisor
            .runtime
            .provider("native.history.query")
            .expect("installed provider");
        assert_eq!(provider.operations.len(), 1);
        assert_eq!(provider.operations[0].effect_contract, expected);
        supervisor.uninstall(&fiber).await?;
        assert!(supervisor.runtime.provider("native.history.query").is_none());
        supervisor.stop().await?;
        drop(supervisor);
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }

    #[test]
    fn a_sealed_resource_binding_for_another_node_is_refused() -> Result<()> {
        let dir = std::env::temp_dir().join(format!("shenko-contract-binding-{}", EntityId::new()));
        std::fs::create_dir_all(&dir)?;
        let store = Store::open(dir.join("store.db"), dir.join("cas"))?;
        let handler = FakeHandler {
            kind: "history.query",
        };
        let wrong = ResourceBindings {
            provider: "fixture".into(),
            account_identity: String::new(),
            runtime_node: "another-node".into(),
            mount_generation: 0,
            capability_level: "fixture".into(),
            extra: serde_json::json!({}),
        };
        let sealed = store.cas.seal_object(
            &serde_json::to_vec(&wrong)?,
            "application/json",
            "test",
            "resource-binding",
            1,
        )?;
        let empty = ObjectRef {
            digest: Digest::blake3(b"empty"),
            bytes: 0,
            media_type: "application/json".into(),
            store_namespace: "test".into(),
            locator: "test".into(),
            codec: SchemaRef {
                name: "test/v1".into(),
                major: 1,
                digest: Digest::blake3(b"test-schema"),
            },
        };
        let descriptor = handler.descriptor()?;
        let operation = OperationRecord {
            record_schema_version: 1,
            operation_id: EntityId::new(),
            record_revision: RecordRevision(0),
            task_id: EntityId::new(),
            logical_key: "fixture".into(),
            operation_name: "history.query.v1".into(),
            input_schema_version: 1,
            output_schema_version: 1,
            final_input_ref: empty.clone(),
            input_digest: empty.digest.clone(),
            contract_ref: OperationContractRef {
                plugin_id: descriptor.implementation_ref.plugin_id,
                artifact_digest: descriptor.implementation_ref.artifact_digest.clone(),
                contract_digest: Digest::blake3(b"fixture-contract"),
                receipt_reader_ref: descriptor.implementation(),
            },
            resource_bindings_ref: sealed.object,
            authority_ref: AuthorityRef {
                delegation_id: EntityId::new(),
                delegation_revision: RecordRevision(0),
                decision_ref: EntityId::new(),
            },
            acceptance_predicate_ref: empty.clone(),
            retry_contract_ref: empty,
            checkpoint_scope_ref: None,
            state: OperationState::Resolved,
            outcome: Some(OperationOutcome::Succeeded),
            outcome_conflict: false,
            effect_status: EffectStatus::None,
            retry_of: None,
            compensates: None,
            possible_duplicate_of: vec![],
            prepared_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
            evidence_through: None,
        };
        let contracts = validated_effect_contracts(&handler)?;
        let error = validate_native_resource_binding(&store, &contracts, &operation, EntityId::new())
            .unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<NativeEffectContractMismatch>()
                .expect("typed binding refusal")
                .field,
            "resource_bindings.runtime_node"
        );
        drop(store);
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
