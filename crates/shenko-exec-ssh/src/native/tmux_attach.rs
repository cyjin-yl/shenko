//! Installed native task authority for attaching existing authorized `tmux`
//! coding seats (`tmux.seat`) and submitting tasks once with live preflight
//! (`seat.submit`).
//!
//! Both handlers share the same `SeatRuntime` and at-most-once operation ledger
//! as `seat.observe`, `seat.respond` and `seat.fleet`. Existing tmux panes are
//! ALWAYS reported honestly as `adapter = "tmux"` / `control_mode = "tmux_tui"`
//! (`sdk_owned = false`), never misreported as `claude_sdk` or `omp_rpc`.

use super::*;
use crate::seat::runtime::TmuxAttachRequest;
use crate::seat::{AnswerConfirmation, SeatAdapterId};
use crate::ssh_exec::{TmuxSocket, is_shell_or_wrapper};
use shenko_types::task::TaskOwner;

const TMUX_SEAT_CONTRACT: &[u8] = b"shenko.tmux.seat/v1: attach one existing authorized tmux pane (local or pinned-SSH) to a task with a durable SeatRecord and v2 writer lease; reports honest tmux_tui capability (never claude_sdk/omp_rpc); refuses dead panes and bare shells; recovery queries original evidence only and never re-attaches or mutates the pane";
const SEAT_SUBMIT_CONTRACT: &[u8] = b"shenko.seat.submit/v1: submit one task/steer prompt to an attached writable seat after live preflight under the v2 writer fence; refuses dead, read-only, shell-returned or question-blocked seats without sending; recovery is query-only and never double-submits an already-armed prompt";

const TMUX_SEAT_PLUGIN: &str = "3a7d9f2e-8b4c-4e1a-96f8-2c7b9e3a5d7f";
const SEAT_SUBMIT_PLUGIN: &str = "4b8e0a3f-9c5d-4f2b-a709-3d8c0f4b6e80";

// ---------------------------------------------------------------------------
// tmux.seat — attach an existing authorized tmux pane (local or SSH)
// ---------------------------------------------------------------------------

/// Installed `tmux.seat` authority — bind one existing authorized tmux pane
/// (`%pane_id` or `session:window.pane`, local or SSH) to a Shenko task and v2
/// writer lease.
pub struct TmuxSeatAttachHandler {
    store: Arc<Store>,
    runtime: Arc<SeatRuntime>,
}

impl TmuxSeatAttachHandler {
    pub fn new(store: Arc<Store>, runtime: Arc<SeatRuntime>) -> Self {
        Self { store, runtime }
    }
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TmuxSeatInput {
    /// Existing tmux pane selector (`%pane_id` or `session:window.pane`).
    target: String,
    /// Optional tmux socket name (`tmux -L <name>`).
    #[serde(default)]
    socket_name: Option<String>,
    /// Optional tmux socket path (`tmux -S <path>`).
    #[serde(default)]
    socket_path: Option<String>,
    /// Optional SSH binding for a remote tmux pane; omit for local tmux.
    #[serde(default)]
    ssh_binding: Option<SshBinding>,
    /// Optional owning task id. Defaults to this invocation's task; if given,
    /// must match either this task or its direct parent `TaskOwner::Task`.
    #[serde(default)]
    owning_task_id: Option<EntityId>,
    /// Pre-chosen durable seat id (required for new binding).
    #[serde(default)]
    seat_id: Option<EntityId>,
    /// Predecessor seat id when relocating existing work to a new pane.
    #[serde(default)]
    supersedes_seat_id: Option<EntityId>,
    lease_id: EntityId,
    lease_epoch: u64,
    fence_capability: String,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct TmuxSeatFrozen {
    schema_version: u32,
    target: String,
    socket: TmuxSocket,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ssh_binding: Option<SshBinding>,
    owning_task_id: EntityId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seat_id: Option<EntityId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    supersedes_seat_id: Option<EntityId>,
    lease_id: EntityId,
    lease_epoch: u64,
    fence_capability: String,
}

fn freeze_tmux_seat(
    store: &Store,
    invocation: &NativeTaskInvocation,
    input: TmuxSeatInput,
) -> Result<TmuxSeatFrozen> {
    ensure!(
        !input.target.is_empty()
            && input.target.len() <= 256
            && !input.target.chars().any(char::is_control),
        "tmux.seat target must be non-empty, <= 256 bytes, without control chars"
    );
    let socket = match (input.socket_name, input.socket_path) {
        (None, None) => TmuxSocket::Default,
        (Some(name), None) => TmuxSocket::Name { name },
        (None, Some(path)) => TmuxSocket::Path { path },
        (Some(_), Some(_)) => {
            anyhow::bail!("tmux.seat accepts at most one of socket_name or socket_path")
        }
    };
    socket.validate()?;
    if let Some(binding) = &input.ssh_binding {
        let _ = NativeSshTarget::from_binding(store, binding)?;
        ensure!(
            binding.target.key_path.is_some(),
            "tmux.seat remote ssh_binding requires an explicit key_path"
        );
        ensure!(
            !binding.target.use_agent,
            "tmux.seat does not admit use_agent bindings"
        );
    }
    ensure!(
        input.seat_id.is_some() != input.supersedes_seat_id.is_some(),
        "exactly one of seat_id (new seat) or supersedes_seat_id (relocate) is required"
    );
    ensure!(input.lease_epoch > 0, "tmux.seat lease_epoch must be > 0");
    ensure!(
        !input.fence_capability.is_empty() && input.fence_capability.len() <= 256,
        "tmux.seat fence_capability must be non-empty and <= 256 bytes"
    );
    let owning_task_id = match input.owning_task_id {
        None => invocation.task.task_id,
        Some(requested) if requested == invocation.task.task_id => requested,
        Some(requested) => {
            ensure!(
                invocation.task.owner == TaskOwner::Task { id: requested }
                    || store
                        .model_child_above(invocation.task.task_id)?
                        .is_some_and(|child| child.task_id == requested),
                "tmux.seat owning_task_id must be this task, its direct owning parent task or the model child that called it"
            );
            let owner_task = store
                .get_task(requested)?
                .ok_or_else(|| anyhow::anyhow!("owning_task_id missing: {requested}"))?;
            ensure!(
                owner_task.agent_id == invocation.task.agent_id
                    && !owner_task.is_terminal()
                    && owner_task.abort_request.is_none(),
                "owning_task_id unavailable"
            );
            requested
        }
    };
    Ok(TmuxSeatFrozen {
        schema_version: 1,
        target: input.target,
        socket,
        ssh_binding: input.ssh_binding,
        owning_task_id,
        seat_id: input.seat_id,
        supersedes_seat_id: input.supersedes_seat_id,
        lease_id: input.lease_id,
        lease_epoch: input.lease_epoch,
        fence_capability: input.fence_capability,
    })
}

#[async_trait]
impl NativeTaskHandler for TmuxSeatAttachHandler {
    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: "tmux.seat".into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: plugin_id(TMUX_SEAT_PLUGIN),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-tmux-seat/1".into(),
            authority_refs: vec!["tmux.seat.attach_existing/v1".into()],
            prompt_section: Some(
                "tmux.seat/v1 是已安装的现有 tmux 窗格接管 child。用 [delegate:tmux.seat:1] {\"target\":\"%pane_id 或 session:window.pane\",\"seat_id\":\"预选的 seat 记录 UUID\",\"lease_id\":\"预选的租约 UUID\",\"lease_epoch\":1,\"fence_capability\":\"tmux.tui:<host>:<target>\"} 将本机或已绑定 SSH 上正在运行的既有 Claude Code / OMP 等 tmux TUI 窗格持久绑定到任务与 v2 写租约。可选传 socket_name/socket_path、ssh_binding、owning_task_id 或 supersedes_seat_id。绑定结果如实声明为 control_mode=tmux_tui（sdk_owned=false），绝不虚报为 claude_sdk 或 omp_rpc；拒绝 dead pane 或裸 shell。"
                    .into(),
            ),
        })
    }

    async fn execute(&self, mut invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        support::verify_wiring(
            &self.store,
            &invocation,
            "tmux.seat",
            1,
            plugin_id(TMUX_SEAT_PLUGIN),
        )?;
        let input: TmuxSeatInput = serde_json::from_value(std::mem::take(&mut invocation.input))?;
        let frozen = freeze_tmux_seat(&self.store, &invocation, input)?;
        let input_ref = support::seal(&self.store, &frozen, "tmux-seat-frozen-input")?;
        let (mut operation, mut attempt) = support::operation_parts(
            &self.store,
            &invocation,
            plugin_id(TMUX_SEAT_PLUGIN),
            Digest::blake3(TMUX_SEAT_CONTRACT),
            "tmux.seat.v1",
            input_ref,
            serde_json::json!({
                "provider": "seat.tmux_tui.v1",
                "target": frozen.target,
                "owning_task_id": frozen.owning_task_id,
                "seat_id": frozen.seat_id,
                "supersedes_seat_id": frozen.supersedes_seat_id,
                "lease_id": frozen.lease_id,
                "remote_target_id": frozen.ssh_binding.as_ref().map(|b| &b.target_id),
            }),
            "one existing authorized tmux pane verified, durably registered with a v2 writer lease and attached as tmux_tui (never sdk_owned); complete means the pane is bound and observable, not that remote work finished",
            "read the original durable seat/lease records only; recovery never re-binds or replaces an existing pane",
        )?;
        if let Some(existing) = self
            .store
            .arm_external_operation(&invocation.task_invocation, &mut operation, &mut attempt)?
        {
            return Ok(existing);
        }
        let ssh_target = match &frozen.ssh_binding {
            Some(binding) => {
                // Re-verify the sealed CAS host-trust pin immediately before use
                // and bind its canonical immutable CAS file path so OpenSSH
                // strictly enforces UserKnownHostsFile + GlobalKnownHostsFile=none
                // and never falls back to ambient ~/.ssh/known_hosts.
                let _ = NativeSshTarget::from_binding(&self.store, binding)?;
                let pinned_known_hosts =
                    self.store.cas.verified_object_path(&binding.known_hosts)?;
                let mut target = binding.target.clone();
                target.known_hosts_path = Some(pinned_known_hosts);
                Some(target)
            }
            None => None,
        };
        let prev_before = frozen
            .supersedes_seat_id
            .and_then(|id| self.store.seat(id).ok().flatten());
        let attach_req = TmuxAttachRequest {
            task_id: frozen.owning_task_id,
            seat_id: frozen.seat_id,
            supersedes_seat_id: frozen.supersedes_seat_id,
            lease_id: frozen.lease_id,
            lease_epoch: frozen.lease_epoch,
            fence_capability: frozen.fence_capability.clone(),
            target: frozen.target.clone(),
            socket: frozen.socket.clone(),
            ssh_target,
        };
        let (payload, outcome, effect) = match self.runtime.attach_existing_tmux(attach_req).await {
            Ok(receipt) => (
                serde_json::json!({
                    "schema_version": 1,
                    "status": "attached",
                    "seat_id": receipt.seat_id,
                    "lease_id": receipt.lease_id,
                    "lease_epoch": receipt.lease_epoch,
                    "owning_task_id": receipt.task_id,
                    "location_id": receipt.location_id,
                    "location": receipt.location,
                    "adapter": receipt.adapter.as_str(),
                    "adapter_version": receipt.adapter_version,
                    "control_mode": receipt.control_mode.as_str(),
                    "sdk_owned": receipt.sdk_owned,
                    "capability": receipt.capability,
                    "observed_agent_kind": receipt.observed_agent_kind,
                    "processes": receipt.processes,
                }),
                Some(OperationOutcome::Succeeded),
                EffectStatus::Complete,
            ),
            Err(error) => {
                // Check whether ANY durable seat mutation committed before
                // runtime attachment failed (new registration OR relocation of
                // `supersedes_seat_id`) so we never claim EffectStatus::None
                // after a durable mutation.
                let committed_new = frozen
                    .seat_id
                    .and_then(|id| self.store.seat(id).ok().flatten())
                    .is_some();
                let mutated_relocate = frozen.supersedes_seat_id.is_some_and(|prev_id| {
                    match (prev_before.as_ref(), self.store.seat(prev_id).ok().flatten()) {
                        (Some(before), Some(after)) => {
                            after.status != before.status
                                || after.record_revision != before.record_revision
                        }
                        _ => false,
                    }
                });
                let effect = if committed_new || mutated_relocate {
                    EffectStatus::Unknown
                } else {
                    EffectStatus::None
                };
                (
                    serde_json::json!({
                        "schema_version": 1,
                        "status": "refused",
                        "target": frozen.target,
                        "error": format!("{error:#}"),
                        "control_mode": "tmux_tui",
                        "sdk_owned": false,
                    }),
                    Some(OperationOutcome::Failed),
                    effect,
                )
            }
        };
        support::observe_record(
            &self.store,
            &operation,
            &attempt,
            "tmux.seat.v1",
            &payload,
            outcome,
            effect,
        )
    }

    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        support::reconcile_query_only(
            &self.store,
            task,
            operation_id,
            "tmux.seat",
            1,
            plugin_id(TMUX_SEAT_PLUGIN),
            "tmux.seat.v1",
            Digest::blake3(TMUX_SEAT_CONTRACT),
            "tmux-seat-recovery",
            "controller recovered; read durable seat/lease records and reattach live panes via startup recovery — never re-bind or replace an existing pane",
        )
    }
}

// ---------------------------------------------------------------------------
// seat.submit — at-most-once task/prompt submission with live preflight
// ---------------------------------------------------------------------------

/// Installed `seat.submit` authority — submit one prompt/instruction to an
/// attached writable seat with live preflight and at-most-once operation
/// fencing (V1-09: never double-submits across restarts).
pub struct SeatSubmitHandler {
    store: Arc<Store>,
    runtime: Arc<SeatRuntime>,
}

impl SeatSubmitHandler {
    pub fn new(store: Arc<Store>, runtime: Arc<SeatRuntime>) -> Self {
        Self { store, runtime }
    }
}

fn default_require_no_open_questions() -> bool {
    true
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SeatSubmitInput {
    location_id: String,
    seat_id: EntityId,
    text: String,
    #[serde(default)]
    expected_command: Option<String>,
    #[serde(default = "default_require_no_open_questions")]
    require_no_open_questions: bool,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct SeatSubmitFrozen {
    schema_version: u32,
    location_id: String,
    seat_id: EntityId,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expected_command: Option<String>,
    require_no_open_questions: bool,
}

#[async_trait]
impl NativeTaskHandler for SeatSubmitHandler {
    fn descriptor(&self) -> Result<NativeTaskDescriptor> {
        Ok(NativeTaskDescriptor {
            kind: "seat.submit".into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: plugin_id(SEAT_SUBMIT_PLUGIN),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "native-seat-submit/1".into(),
            authority_refs: vec!["seat.submit.at_most_once/v1".into()],
            prompt_section: Some(
                "seat.submit/v1 是已安装的 seat 任务提交 child。用 [delegate:seat.submit:1] {\"location_id\":\"%pane_id\",\"seat_id\":\"seat 记录 UUID\",\"text\":\"任务说明\",\"expected_command\":\"可选期望前台程序\",\"require_no_open_questions\":true} 在核验现场和 v2 写租约后向已挂接的可写 seat 提交一次任务。退回 shell、只读挂接或存在未决提问时拒绝写入（not_sent）；提交后未收到远端确认时保持 submitted_unconfirmed/unknown，重启恢复绝不重复提交同一任务。"
                    .into(),
            ),
        })
    }

    async fn execute(&self, mut invocation: NativeTaskInvocation) -> Result<OperationRecord> {
        support::verify_wiring(
            &self.store,
            &invocation,
            "seat.submit",
            1,
            plugin_id(SEAT_SUBMIT_PLUGIN),
        )?;
        let input: SeatSubmitInput =
            serde_json::from_value(std::mem::take(&mut invocation.input))?;
        ensure!(
            !input.text.is_empty() && input.text.len() <= 64 * 1024 && !input.text.contains('\0'),
            "seat.submit text must be non-empty, <= 64KiB, without NUL"
        );
        let frozen = SeatSubmitFrozen {
            schema_version: 1,
            location_id: input.location_id,
            seat_id: input.seat_id,
            text: input.text,
            expected_command: input.expected_command,
            require_no_open_questions: input.require_no_open_questions,
        };
        let input_ref = support::seal(&self.store, &frozen, "seat-submit-frozen-input")?;
        let text_digest = Digest::blake3(frozen.text.as_bytes()).0;
        let (mut operation, mut attempt) = support::operation_parts(
            &self.store,
            &invocation,
            plugin_id(SEAT_SUBMIT_PLUGIN),
            Digest::blake3(SEAT_SUBMIT_CONTRACT),
            "seat.submit.v1",
            input_ref,
            serde_json::json!({
                "provider": "seat.runtime.v1",
                "location_id": frozen.location_id,
                "seat_id": frozen.seat_id,
                "text_digest": text_digest,
            }),
            "one live-checked task submission under the v2 writer fence; unconfirmed terminal writes stay unknown and are never replayed",
            "query the original operation receipt and observe live seat state; never double-submit an already-armed prompt",
        )?;
        if let Some(existing) = self
            .store
            .arm_external_operation(&invocation.task_invocation, &mut operation, &mut attempt)?
        {
            return Ok(existing);
        }

        // Live preflight BEFORE sending any bytes: verify seat identity,
        // writability, foreground program, and absence of blocking questions.
        let preflight_error: Option<String> = match self.runtime.seat_metadata(&frozen.location_id).await {
            Err(error) => Some(format!("seat 未挂接到运行时：{error:#}")),
            Ok((adapter_id, _mode, _cap, attachment)) => {
                if attachment.seat_record_id != frozen.seat_id {
                    Some(format!(
                        "location {} 当前绑定的是 seat {}，而非请求的 {}",
                        frozen.location_id, attachment.seat_record_id, frozen.seat_id
                    ))
                } else if self
                    .store
                    .seat(frozen.seat_id)?
                    .is_some_and(|record| record.read_only_operation.is_some())
                {
                    Some("seat_read_only: 只读挂接拒绝提交输入".into())
                } else {
                    match self.runtime.observe(&frozen.location_id).await {
                        Err(error) => Some(format!("提交前现场观测失败：{error:#}")),
                        Ok(obs) => {
                            if let Some(expected_cmd) = frozen.expected_command.as_deref()
                                && obs.seat.current_command.as_deref() != Some(expected_cmd)
                            {
                                Some(format!(
                                    "前台程序不匹配：期望 {expected_cmd}，实际 {:?}",
                                    obs.seat.current_command
                                ))
                            } else if adapter_id == SeatAdapterId::Tmux
                                && obs
                                    .seat
                                    .current_command
                                    .as_deref()
                                    .is_some_and(is_shell_or_wrapper)
                            {
                                Some(format!(
                                    "pane 已退回 shell（{:?}），拒绝提交任务",
                                    obs.seat.current_command
                                ))
                            } else if frozen.require_no_open_questions && !obs.questions.is_empty()
                            {
                                Some(format!(
                                    "现场仍有 {} 个未决提问，拒绝盲目提交新任务",
                                    obs.questions.len()
                                ))
                            } else {
                                None
                            }
                        }
                    }
                }
            }
        };

        let (payload, outcome, effect) = if let Some(reason) = preflight_error {
            (
                serde_json::json!({
                    "schema_version": 1,
                    "status": "not_sent",
                    "location_id": frozen.location_id,
                    "seat_id": frozen.seat_id,
                    "text_digest": text_digest,
                    "refusal": reason,
                }),
                Some(OperationOutcome::Succeeded),
                EffectStatus::None,
            )
        } else {
            match self.runtime.submit(&frozen.location_id, &frozen.text).await {
                Ok(response) => {
                    let (status, outcome, effect) = match &response.confirmation {
                        AnswerConfirmation::Confirmed => (
                            "submitted",
                            Some(OperationOutcome::Succeeded),
                            EffectStatus::Complete,
                        ),
                        AnswerConfirmation::Unconfirmed => (
                            "submitted_unconfirmed",
                            Some(OperationOutcome::Succeeded),
                            EffectStatus::Unknown,
                        ),
                        AnswerConfirmation::Unknown { .. } => (
                            "unknown",
                            Some(OperationOutcome::Succeeded),
                            EffectStatus::Unknown,
                        ),
                        AnswerConfirmation::NotSent { .. } => (
                            "not_sent",
                            Some(OperationOutcome::Succeeded),
                            EffectStatus::None,
                        ),
                        AnswerConfirmation::Rejected { .. } => (
                            "rejected",
                            Some(OperationOutcome::Failed),
                            EffectStatus::None,
                        ),
                    };
                    (
                        serde_json::json!({
                            "schema_version": 1,
                            "status": status,
                            "location_id": frozen.location_id,
                            "seat_id": frozen.seat_id,
                            "text_digest": text_digest,
                            "response": response,
                        }),
                        outcome,
                        effect,
                    )
                }
                Err(error) => (
                    serde_json::json!({
                        "schema_version": 1,
                        "status": "unknown",
                        "location_id": frozen.location_id,
                        "seat_id": frozen.seat_id,
                        "text_digest": text_digest,
                        "error": format!("{error:#}"),
                    }),
                    None,
                    EffectStatus::Unknown,
                ),
            }
        };

        support::observe_record(
            &self.store,
            &operation,
            &attempt,
            "seat.submit.v1",
            &payload,
            outcome,
            effect,
        )
    }

    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> Result<OperationRecord> {
        support::reconcile_query_only(
            &self.store,
            task,
            operation_id,
            "seat.submit",
            1,
            plugin_id(SEAT_SUBMIT_PLUGIN),
            "seat.submit.v1",
            Digest::blake3(SEAT_SUBMIT_CONTRACT),
            "seat-submit-recovery",
            "controller recovered; do not double-submit an already-armed prompt — inspect the live seat before deciding any new submission",
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use shenko_store::child::NATIVE_INPUT;
    use shenko_types::{
        agent::CallContext,
        commit::CommitRef,
        operation::AuthorityRef,
        store::WriteBatch,
        subject::{GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState},
        task::{DispatchEligibility, TaskState},
    };

    struct FixtureEnv {
        dir: std::path::PathBuf,
        store: Arc<Store>,
        agent: EntityId,
        step_id: EntityId,
        owned_task_id: EntityId,
        seed: ObjectRef,
    }

    impl FixtureEnv {
        fn new(prefix: &str) -> Result<Self> {
            let dir = std::env::temp_dir().join(format!("shenko-{prefix}-{}", EntityId::new()));
            std::fs::create_dir_all(&dir)?;
            let store = Arc::new(Store::open(dir.join("ledger.db"), dir.join("cas"))?);
            let zero = CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO);
            let agent = EntityId::new();
            let genesis_id = EntityId::new();
            let seed = store
                .cas
                .seal_object(b"tmux-seat-fixture", "text/plain", "fixture", "raw", 1)?
                .object;
            let head = SubjectBranchHead {
                branch_origin: None,
                agent_id: agent,
                branch_id: BranchId::new(),
                subject_root_task_id: EntityId::new(),
                controller_epoch: ControllerEpoch(1),
                software_generation: RuntimeGeneration::new("tmux-attach-fixture"),
                genesis_ref: GenesisRef {
                    ledger_id: store.ledger.ledger_id(),
                    genesis_id,
                },
                committed_step_no: 0,
                committed_step_id: None,
                committed_at: zero,
                next_step_id: EntityId::new(),
                mode: SubjectMode::Active,
                mode_reason_ref: None,
                record_revision: RecordRevision(0),
            };
            let genesis = SubjectGenesis {
                genesis_id,
                subject_id: agent,
                bootstrap_id: EntityId::new(),
                launch_id: EntityId::new(),
                seed_manifest_ref: seed.clone(),
                initial_profile_ref: seed.clone(),
                home_manifest_ref: seed.clone(),
                bootstrap_event_ref: seed.clone(),
                created_commit: zero,
            };
            let step = SubjectStep {
                step_id: head.next_step_id,
                branch_id: head.branch_id.clone(),
                step_no: 1,
                expected_parent_commit: zero,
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
            let root_task =
                TaskRecord::subject_root(head.subject_root_task_id, agent, seed.clone(), zero);
            store.initialize_genesis(&genesis, &head, &step, &root_task)?;
            store.start_subject_dispatcher()?;
            Ok(Self {
                dir,
                store,
                agent,
                step_id: step.step_id,
                owned_task_id: head.subject_root_task_id,
                seed,
            })
        }

        fn claim_invocation(
            &self,
            descriptor: NativeTaskDescriptor,
            input: serde_json::Value,
        ) -> Result<NativeTaskInvocation> {
            let zero = CommitRef::new(self.store.ledger.ledger_id(), LedgerSeq::ZERO);
            let task_id = EntityId::new();
            let mut memos = serde_json::Map::new();
            memos.insert(NATIVE_INPUT.into(), input.clone());
            let task = TaskRecord {
                record_schema_version: 1,
                task_id,
                task_revision: TaskRevision(1),
                record_revision: RecordRevision(1),
                agent_id: self.agent,
                conversation_id: self.agent,
                owner: TaskOwner::Task {
                    id: self.owned_task_id,
                },
                background: false,
                kind: descriptor.kind.clone(),
                definition_version: descriptor.definition_version,
                implementation_ref: descriptor.implementation_ref.clone(),
                input_ref: self.seed.clone(),
                state: TaskState::Pending {
                    checkpoint_ref: None,
                },
                abort_request: None,
                memos,
                residual_case_ids: vec![],
                created_by_step_id: Some(self.step_id),
                dispatch_eligibility: DispatchEligibility::Ready,
                no_progress_crashes: 0,
                first_run_at: None,
                terminal_at: None,
                created_commit: zero,
                updated_commit: zero,
            };
            let mut batch = WriteBatch::new();
            batch.task_upserts.push(task);
            self.store.commit(batch)?;
            let claim = self
                .store
                .claim_native_task(task_id, descriptor.implementation_ref.clone(), false)?
                .context("native task must be claimable")?;
            Ok(NativeTaskInvocation {
                child_tools: None,
                cancellation: Default::default(),
                context: CallContext {
                    caller_instance_id: self.store.capabilities.incarnation,
                    role_revision: descriptor.role_revision,
                    task_id: Some(task_id),
                    expected_task_revision: Some(claim.invocation.task_revision.0),
                    invocation_id: Some(claim.invocation.invocation_id),
                    controller_epoch: claim.invocation.epoch,
                    software_generation: claim.software_generation.clone(),
                    authority_refs: descriptor.authority_refs,
                    trace_id: EntityId::new(),
                },
                task_invocation: claim.invocation.clone(),
                task: claim.task.clone(),
                operation_id: claim.operation_id,
                authority: AuthorityRef {
                    delegation_id: task_id,
                    delegation_revision: RecordRevision(claim.invocation.task_revision.0),
                    decision_ref: self.step_id,
                },
                input,
            })
        }

        fn read_evidence_json(&self, op: &OperationRecord) -> Result<serde_json::Value> {
            let attempt = self.store.external_operation_attempt(op.operation_id)?;
            let receipt_id = attempt
                .final_receipt_id
                .context("operation missing final_receipt_id")?;
            let receipt = self.store.external_evidence(receipt_id)?;
            let bytes = self.store.cas.read_object(&receipt.raw_ref.digest)?;
            Ok(serde_json::from_slice(&bytes)?)
        }
    }

    impl Drop for FixtureEnv {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[cfg(unix)]
    struct TmuxSocketGuard {
        socket_name: String,
    }

    #[cfg(unix)]
    impl TmuxSocketGuard {
        fn new() -> Self {
            Self {
                socket_name: format!("shenko-test-{}", EntityId::new()),
            }
        }

        fn tmux(&self, args: &[&str]) -> Result<std::process::Output> {
            let out = std::process::Command::new("tmux")
                .arg("-L")
                .arg(&self.socket_name)
                .args(args)
                .output()
                .context("running isolated tmux command")?;
            Ok(out)
        }
    }

    #[cfg(unix)]
    impl Drop for TmuxSocketGuard {
        fn drop(&mut self) {
            let _ = std::process::Command::new("tmux")
                .arg("-L")
                .arg(&self.socket_name)
                .args(["kill-server"])
                .output();
            if let Ok(uid_out) = std::process::Command::new("id").arg("-u").output() {
                let uid = String::from_utf8_lossy(&uid_out.stdout).trim().to_string();
                let base = std::env::var_os("TMUX_TMPDIR")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(|| std::path::PathBuf::from("/tmp"));
                let _ = std::fs::remove_file(base.join(format!("tmux-{uid}")).join(&self.socket_name));
            }
        }
    }

    #[cfg(unix)]
    fn tmux_available() -> bool {
        std::process::Command::new("tmux")
            .arg("-V")
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tmux_seat_attach_and_submit_journey_on_isolated_socket() -> Result<()> {
        if !tmux_available() {
            return Ok(());
        }
        let env = FixtureEnv::new("tmux-journey")?;
        let guard = TmuxSocketGuard::new();
        let sink_path = env.dir.join("cat-sink.log");

        // Pane 1: bare shell (MUST be refused). Pass two args so tmux execvp's
        // `/bin/sh -s` directly without wrapping in the host's `$SHELL -c`.
        let start_shell = guard.tmux(&[
            "new-session",
            "-d",
            "-s",
            "shell-only",
            "-P",
            "-F",
            "#{pane_id}",
            "/bin/sh",
            "-s",
        ])?;
        ensure!(start_shell.status.success(), "tmux new-session shell failed");
        let shell_pane = String::from_utf8_lossy(&start_shell.stdout).trim().to_string();

        // Pane 2: active non-shell foreground (`exec cat >> sink_path`) to
        // verify honest `tmux_tui` binding + single at-most-once submission.
        let cat_cmd = format!("exec cat >> '{}'", sink_path.display());
        let start_worker = guard.tmux(&[
            "new-session",
            "-d",
            "-s",
            "worker",
            "-P",
            "-F",
            "#{pane_id}",
            "sh",
            "-c",
            &cat_cmd,
        ])?;
        ensure!(start_worker.status.success(), "tmux new-session worker failed");
        let worker_pane = String::from_utf8_lossy(&start_worker.stdout).trim().to_string();

        // Wait briefly until `exec cat` replaces `sh` as pane foreground.
        for _ in 0..30 {
            let out = guard.tmux(&["display-message", "-p", "-t", &worker_pane, "#{pane_current_command}"])?;
            if String::from_utf8_lossy(&out.stdout).trim() == "cat" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        let runtime = Arc::new(SeatRuntime::new(Arc::clone(&env.store)));
        let attach_handler = TmuxSeatAttachHandler::new(Arc::clone(&env.store), Arc::clone(&runtime));
        let submit_handler = SeatSubmitHandler::new(Arc::clone(&env.store), Arc::clone(&runtime));

        // 1. Bare shell pane is refused with EffectStatus::None and honest tmux_tui facts.
        let shell_inv = env.claim_invocation(
            attach_handler.descriptor()?,
            serde_json::json!({
                "target": shell_pane,
                "socket_name": guard.socket_name,
                "owning_task_id": env.owned_task_id,
                "seat_id": EntityId::new(),
                "lease_id": EntityId::new(),
                "lease_epoch": 1,
                "fence_capability": "tmux.tui:local:shell-refuse"
            }),
        )?;
        let shell_op = attach_handler.execute(shell_inv).await?;
        assert_eq!(shell_op.outcome, Some(OperationOutcome::Failed));
        assert_eq!(shell_op.effect_status, EffectStatus::None);
        let shell_ev = env.read_evidence_json(&shell_op)?;
        assert_eq!(shell_ev["status"], "refused");
        assert_eq!(shell_ev["control_mode"], "tmux_tui");
        assert_eq!(shell_ev["sdk_owned"], false);

        // 2. Nonexistent/dead pane selector is refused cleanly with EffectStatus::None.
        let missing_inv = env.claim_invocation(
            attach_handler.descriptor()?,
            serde_json::json!({
                "target": "%99999",
                "socket_name": guard.socket_name,
                "owning_task_id": env.owned_task_id,
                "seat_id": EntityId::new(),
                "lease_id": EntityId::new(),
                "lease_epoch": 1,
                "fence_capability": "tmux.tui:local:missing"
            }),
        )?;
        let missing_op = attach_handler.execute(missing_inv).await?;
        assert_eq!(missing_op.outcome, Some(OperationOutcome::Failed));
        assert_eq!(missing_op.effect_status, EffectStatus::None);

        // 3. Live non-shell pane attaches cleanly with durable SeatRecord + v2 SeatLease
        //    and honest `tmux_tui` (`sdk_owned == false`, V1-03).
        let seat_id = EntityId::new();
        let lease_id = EntityId::new();
        let attach_inv = env.claim_invocation(
            attach_handler.descriptor()?,
            serde_json::json!({
                "target": worker_pane,
                "socket_name": guard.socket_name,
                "owning_task_id": env.owned_task_id,
                "seat_id": seat_id,
                "lease_id": lease_id,
                "lease_epoch": 1,
                "fence_capability": "tmux.tui:local:worker"
            }),
        )?;
        let attach_op = attach_handler.execute(attach_inv).await?;
        assert_eq!(attach_op.outcome, Some(OperationOutcome::Succeeded));
        assert_eq!(attach_op.effect_status, EffectStatus::Complete);
        let attach_ev = env.read_evidence_json(&attach_op)?;
        assert_eq!(attach_ev["status"], "attached");
        assert_eq!(attach_ev["adapter"], "tmux");
        assert_eq!(attach_ev["control_mode"], "tmux_tui");
        assert_eq!(attach_ev["sdk_owned"], false);
        assert_eq!(attach_ev["seat_id"], serde_json::json!(seat_id));
        let durable_lease = env
            .store
            .seat_current_lease(seat_id)?
            .context("v2 writer lease must be persisted")?;
        assert!(durable_lease.is_writer_fence());
        assert_eq!(durable_lease.lease_id, lease_id);

        // 4. Submit once via `seat.submit`; replay & reconcile must NOT double-submit (V1-09).
        let marker = format!("SHENKO_SUBMIT_ONCE_{}", EntityId::new());
        let submit_inv = env.claim_invocation(
            submit_handler.descriptor()?,
            serde_json::json!({
                "location_id": worker_pane,
                "seat_id": seat_id,
                "text": marker,
                "expected_command": "cat",
                "require_no_open_questions": true
            }),
        )?;
        let submit_task = submit_inv.task.clone();
        let submit_op_id = submit_inv.operation_id;
        let submit_inv_replay = NativeTaskInvocation {
            child_tools: None,
            cancellation: Default::default(),
            context: submit_inv.context.clone(),
            task_invocation: submit_inv.task_invocation.clone(),
            task: submit_inv.task.clone(),
            operation_id: submit_inv.operation_id,
            authority: submit_inv.authority.clone(),
            input: submit_inv.input.clone(),
        };
        let submit_op = submit_handler.execute(submit_inv).await?;
        assert_eq!(submit_op.outcome, Some(OperationOutcome::Succeeded));
        // Terminal input over tmux cannot prove acceptance -> stays Unknown (honest!).
        assert_eq!(submit_op.effect_status, EffectStatus::Unknown);
        let submit_ev = env.read_evidence_json(&submit_op)?;
        assert_eq!(submit_ev["status"], "submitted_unconfirmed");

        // Re-executing the same armed invocation returns the original receipt
        // without re-sending bytes; reconcile is strictly query-only.
        let replayed = submit_handler.execute(submit_inv_replay).await?;
        assert_eq!(replayed.operation_id, submit_op.operation_id);
        let reconciled = submit_handler.reconcile(&submit_task, submit_op_id).await?;
        assert_eq!(reconciled.operation_id, submit_op.operation_id);

        // Wait briefly for cat to flush stdin to disk and assert exact single delivery.
        let mut delivered = String::new();
        for _ in 0..30 {
            if let Ok(content) = std::fs::read_to_string(&sink_path)
                && content.contains(&marker)
            {
                delivered = content;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            delivered.matches(&marker).count(),
            1,
            "prompt must be delivered once and never duplicated across replay/reconcile; got: {delivered:?}"
        );

        runtime.close().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tmux_seat_remote_ssh_binding_pins_cas_known_hosts_and_refuses_tamper() -> Result<()> {
        let env = FixtureEnv::new("tmux-ssh-pin")?;
        let id_dir = env.dir.join("identity");
        let identity = crate::ensure_node_identity(&id_dir, "tmux-ssh-pin-test")?;
        let kh_file = env.dir.join("known_hosts");
        std::fs::write(
            &kh_file,
            format!("[127.0.0.1]:2222 {}\n", identity.public_key_openssh.trim()),
        )?;

        let binding = SshBinding::register(
            &env.store,
            "remote-pin-test".into(),
            crate::SshTarget {
                host: "127.0.0.1".into(),
                port: 2222,
                user: "tester".into(),
                key_path: Some(identity.private_key_file.clone()),
                use_agent: false,
                known_hosts_path: Some(kh_file),
                password: None,
            },
            "/tmp/shenko-receipts".into(),
        )?;

        // B5: verified_object_path resolves the immutable CAS file and matches its digest.
        let pinned_path = env.store.cas.verified_object_path(&binding.known_hosts)?;
        assert!(pinned_path.is_file());
        assert_eq!(
            std::fs::read(&pinned_path)?,
            env.store.cas.read_object(&binding.known_hosts.digest)?
        );

        // `freeze_tmux_seat` rejects `use_agent: true` bindings fail-closed.
        let runtime = Arc::new(SeatRuntime::new(Arc::clone(&env.store)));
        let handler = TmuxSeatAttachHandler::new(Arc::clone(&env.store), Arc::clone(&runtime));
        let mut agent_binding = binding.clone();
        agent_binding.target.use_agent = true;
        let bad_inv = env.claim_invocation(
            handler.descriptor()?,
            serde_json::json!({
                "target": "%1",
                "ssh_binding": agent_binding,
                "owning_task_id": env.owned_task_id,
                "seat_id": EntityId::new(),
                "lease_id": EntityId::new(),
                "lease_epoch": 1,
                "fence_capability": "tmux.tui:remote:agent-denied"
            }),
        )?;
        let err = handler.execute(bad_inv).await.unwrap_err();
        assert!(
            format!("{err:#}").contains("use_agent"),
            "use_agent remote binding must be refused: {err:#}"
        );

        // Tampering with the CAS object on disk MUST cause verified_object_path
        // (and NativeSshTarget::from_binding) to fail closed instead of falling back.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&pinned_path)?.permissions();
            perms.set_mode(0o644);
            std::fs::set_permissions(&pinned_path, perms)?;
        }
        std::fs::write(&pinned_path, b"127.0.0.1 tampered-host-key\n")?;
        assert!(
            env.store.cas.verified_object_path(&binding.known_hosts).is_err(),
            "tampered CAS known_hosts must fail closed"
        );
        assert!(
            NativeSshTarget::from_binding(&env.store, &binding).is_err(),
            "tampered CAS known_hosts must fail NativeSshTarget verification"
        );

        runtime.close().await?;
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tmux_seat_relocate_failure_after_durable_mutation_reports_unknown_effect() -> Result<()> {
        if !tmux_available() {
            return Ok(());
        }
        let env = FixtureEnv::new("tmux-relocate-unknown")?;
        let guard = TmuxSocketGuard::new();

        // Start a real live non-shell pane (`cat`) on isolated socket.
        let started = guard.tmux(&[
            "new-session",
            "-d",
            "-s",
            "relocate-test",
            "-P",
            "-F",
            "#{pane_id}",
            "sh",
            "-c",
            "exec cat >/dev/null",
        ])?;
        ensure!(started.status.success(), "tmux new-session failed");
        let pane_id = String::from_utf8_lossy(&started.stdout).trim().to_string();
        for _ in 0..30 {
            let out = guard.tmux(&["display-message", "-p", "-t", &pane_id, "#{pane_current_command}"])?;
            if String::from_utf8_lossy(&out.stdout).trim() == "cat" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // Predecessor durable seat at a distinct location so `relocate_seat`
        // succeeds durably (retiring `prev_seat` and inserting a successor),
        // while `pane_id` is ALREADY occupied in the in-memory `SeatRuntime`
        // so `attach_handle` returns an error AFTER the durable mutation.
        let prev_seat = env.store.register_seat(
            EntityId::new(),
            env.owned_task_id,
            "tmux",
            crate::seat::tmux::TMUX_ADAPTER_VERSION,
            shenko_store::SeatLocation::Tmux {
                host: "local".into(),
                session: "old-session".into(),
                window: 0,
                pane: 0,
                pane_id: "%777".into(),
                cwd: "/tmp".into(),
                current_command: "cat".into(),
                local_identity: None, remote_identity: None,
            },
        )?;

        let runtime = Arc::new(SeatRuntime::new(Arc::clone(&env.store)));
        // Occupy `pane_id` in `runtime` using a dummy adapter handle so
        // `attach_existing_tmux` fails right at `attach_handle` AFTER
        // `store.relocate_seat` already committed!
        let blocking_seat = env.store.register_seat(
            EntityId::new(),
            env.owned_task_id,
            "omp_rpc",
            "omp-rpc-v1",
            shenko_store::SeatLocation::OmpRpc {
                host: "local".into(),
                remote_session_id: "occupy-pane-key".into(),
            },
        )?;
        let blocking_adapter = Arc::new(
            crate::seat::tmux::TmuxSeatAdapter::local_socket(TmuxSocket::Name {
                name: guard.socket_name.clone(),
            })?,
        );
        let blocking_handle = SeatHandle {
            location_id: pane_id.clone(),
            adapter: SeatAdapterId::Tmux,
            adapter_version: crate::seat::tmux::TMUX_ADAPTER_VERSION.into(),
            host: "local".into(),
            cwd: Some("/tmp".into()),
            remote_session_id: None,
            current_command: Some("cat".into()),
            process_identity: None,
        };
        runtime
            .attach_handle(
                blocking_adapter,
                blocking_handle,
                SeatAttachment {
                    task_id: env.owned_task_id,
                    seat_record_id: blocking_seat.seat_id,
                    lease_id: EntityId::nil(),
                },
            )
            .await?;

        let handler = TmuxSeatAttachHandler::new(Arc::clone(&env.store), Arc::clone(&runtime));
        let relocate_inv = env.claim_invocation(
            handler.descriptor()?,
            serde_json::json!({
                "target": pane_id,
                "socket_name": guard.socket_name,
                "owning_task_id": env.owned_task_id,
                "supersedes_seat_id": prev_seat.seat_id,
                "lease_id": EntityId::new(),
                "lease_epoch": 1,
                "fence_capability": "tmux.tui:local:relocate"
            }),
        )?;
        let op = handler.execute(relocate_inv).await?;
        // Predecessor was durably retired before attach_handle failed -> B6 requires EffectStatus::Unknown!
        assert_eq!(
            env.store.seat(prev_seat.seat_id)?.map(|s| s.status),
            Some(shenko_store::SeatStatus::Retired),
            "predecessor seat should have been durably retired"
        );
        assert_eq!(op.outcome, Some(OperationOutcome::Failed));
        assert_eq!(
            op.effect_status,
            EffectStatus::Unknown,
            "failed relocate after durable seat mutation MUST report EffectStatus::Unknown, never None"
        );

        runtime.close().await?;
        Ok(())
    }
}
