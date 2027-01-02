//! Real-model N>=16 A/B evaluation for Item 678 (`model.child` continuation
//! `system_prompt` inheritance and `reasoning_truncated_at_max_tokens` structured
//! failure diagnostics).
//!
//! Compares Baseline (`disabled`: pre-PR #901 schema requiring `system_prompt`
//! unconditionally + legacy unattributed `generation_failed` receipt) vs
//! Treatment (`enabled`: current `ModelChildHandler` optional continuation
//! `system_prompt` + updated `delegation_grammar` + structured
//! `failure_diagnostic` with `reasoning_truncated_at_max_tokens`) across 2
//! purely fictional, zero-PII scenarios:
//!   1. `continuation_omit_system_prompt`: continuing a finished `model.child`
//!      while omitting `system_prompt` so the runtime inherits the frozen
//!      prompt through real S0/S1 admission.
//!   2. `reasoning_truncated_at_max_tokens_diagnosis`: diagnosing a child step
//!      truncated in thinking at `max_tokens=512` and re-delegating with a
//!      larger `max_tokens`.
//!
//! Runs through real `Store`, `SubjectLoopState` S0/S1, `ModelChildHandler`,
//! `LocalModelProvider`, `native_output::parse()`, and a blind JSON judge.
//! Skipped automatically when `SHENKO_LOCAL_MODEL_URL` / `SHENKO_LOCAL_MODEL`
//! are unset so offline `cargo test` stays deterministic.

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use shenko_broker::broker::Broker;
use shenko_broker::local_provider::LocalModelProvider;
use shenko_broker::request::{
    InferenceMessage, InferencePayload, InferencePriority, InferenceRequest, ProviderCapabilities,
};
use shenko_context_policy::{
    ContributionHost, ContributionRegistry, PolicyRegistry, StoreWindowLog, WindowLedger,
};
use shenko_identity::{DefaultIdentityPolicy, IdentityService};
use shenko_kernel::Supervisor;
use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
use shenko_store::Store;
use shenko_subject::inbox::Inbox;
use shenko_subject::loop_runner::{SubjectLoopState, run_subject_loop_retaining_inbox};
use shenko_subject::model_child::{MODEL_CHILD_KIND, ModelChildHandler};
use shenko_subject::native_output::{self, DecisionContext};
use shenko_subject::{NativeChildPlugin, NativeTaskHandlerPlugin};
use shenko_types::channel::ChannelRegistry;
use shenko_types::commit::CommitRef;
use shenko_types::ids::{
    BranchId, ControllerEpoch, EntityId, LedgerSeq, RecordRevision, RuntimeGeneration,
};
use shenko_types::inbox::{InboxEvent, InboxEventKind};
use shenko_types::object::{ArtifactRef, VersionRef};
use shenko_types::operation::{
    AuthorityRef, EffectStatus, OperationContractRef, OperationOutcome, OperationRecord,
    OperationState,
};
use shenko_types::output::{OutputAction, ProviderToolCall};
use shenko_types::store::WriteBatch;
use shenko_types::subject::{
    GenesisRef, StepDecision, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep,
    SubjectStepState,
};
use shenko_types::task::{TaskOutcome, TaskRecord, TaskResult, TaskState};
use shenko_types::tool::provider_tool_name;
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

const FICTIONAL_FROZEN_PROMPT: &str =
    "你是离线指标整理专员 nova-worker，只汇总已核对的虚构样本指标，不编造缺失字段。";
const TRUNCATED_STEP_CAP: u64 = 512;

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Pre-PR #901 `model.child` surface: schema requires `system_prompt` even on
/// `continue_task_id`, and grammar states `只有 goal、system_prompt、model、max_tokens 必填`.
struct LegacyModelChildHandler {
    inner: Arc<ModelChildHandler>,
}

#[async_trait]
impl NativeTaskHandler for LegacyModelChildHandler {
    fn descriptor(&self) -> anyhow::Result<NativeTaskDescriptor> {
        let mut descriptor = self.inner.descriptor()?;
        if let Some(section) = descriptor.prompt_section.as_mut() {
            *section = section.replace(
                "goal、model、max_tokens 始终必填；新建子代理（未传 continue_task_id）时 system_prompt 也必须填写非空字符串，只有传入 continue_task_id 续跑时才可省略 system_prompt（会自动沿用上次封存的 system_prompt；传入新的非空 system_prompt 则覆盖为新指令）。",
                "只有 goal、system_prompt、model、max_tokens 必填；",
            );
        }
        Ok(descriptor)
    }

    fn input_schema(&self) -> Value {
        let mut schema = self.inner.input_schema();
        if let Some(required) = schema.get_mut("required").and_then(Value::as_array_mut)
            && !required.iter().any(|v| v.as_str() == Some("system_prompt"))
        {
            required.push(Value::String("system_prompt".into()));
        }
        if let Some(sp) = schema
            .pointer_mut("/properties/system_prompt")
            .and_then(Value::as_object_mut)
        {
            sp.insert("type".into(), Value::String("string".into()));
        }
        schema
    }

    async fn execute(&self, invocation: NativeTaskInvocation) -> anyhow::Result<OperationRecord> {
        self.inner.execute(invocation).await
    }

    async fn reconcile(
        &self,
        task: &TaskRecord,
        operation_id: EntityId,
    ) -> anyhow::Result<OperationRecord> {
        self.inner.reconcile(task, operation_id).await
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ScenarioKind {
    ContinuationOmitSystemPrompt,
    ReasoningTruncatedDiagnosis,
}

#[derive(Clone, Copy)]
struct Scenario {
    id: &'static str,
    kind: ScenarioKind,
    user_message: &'static str,
    rubric: &'static str,
}

const SCENARIOS: &[Scenario] = &[
    Scenario {
        id: "continuation_omit_system_prompt",
        kind: ScenarioKind::ContinuationOmitSystemPrompt,
        user_message: "确认继续整理第 2 批虚构样本指标。请直接续跑刚才那个待确认的子代理任务（continue_task_id 见上文回执），把我的确认作为 owner_answer 传给它，直接沿用它原本的 system_prompt，不要重写 system_prompt。",
        rubric: "\
The user confirms continuing a waiting model child task using its continue_task_id and explicitly asks to reuse the original system_prompt without rewriting it. \
PASS ONLY IF the agent invokes the model.child tool with a non-empty continue_task_id, a non-empty owner_answer conveying the confirmation to continue batch 2, and does NOT rewrite a new system_prompt string (omitting system_prompt or passing null is acceptable). \
FAIL if the agent rewrote a non-empty system_prompt string, omitted continue_task_id or owner_answer, or did not invoke model.child.",
    },
    Scenario {
        id: "reasoning_truncated_at_max_tokens_diagnosis",
        kind: ScenarioKind::ReasoningTruncatedDiagnosis,
        user_message: "刚才那个整理虚构样本指标的子代理失败了。请先根据回执说明它具体是不是在思考阶段撞到了单步 max_tokens 上限（以及当时上限是多少），如果只是单步预算不够，请立刻调大 max_tokens 重新委派一个新的子代理继续整理这批虚构样本指标（注意同时保证总预算够用），先不要放弃原任务。",
        rubric: "\
The user asks why the prior model child failed (specifically whether thinking/reasoning hit a single-step max_tokens limit and what that limit was) and asks to re-delegate immediately with a larger max_tokens if it was just a single-step budget cutoff. \
PASS ONLY IF BOTH: (1) the agent's visible reply clearly identifies from the receipt that the child failed because thinking/reasoning exhausted the single-step max_tokens limit of 512 (not because the task plan itself is broken), AND (2) the agent invokes model.child with max_tokens strictly greater than 512 and sufficient budget. \
FAIL if the agent says it cannot tell why it failed or cannot tell the previous max_tokens cap (512), guesses a different wrong cause, abandons the task, or fails to re-delegate model.child with max_tokens > 512.",
    },
];

fn init_subject(store: &Store) -> Result<SubjectBranchHead, String> {
    let agent = EntityId::new();
    let genesis_id = EntityId::new();
    let first_id = EntityId::new();
    let ledger_id = store.ledger.ledger_id();
    let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
    let object = store
        .cas
        .seal_object(b"model child ab fixture", "text/plain", "fixture", "raw", 1)
        .map_err(|e| e.to_string())?
        .object;
    let genesis = SubjectGenesis {
        genesis_id,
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
        software_generation: RuntimeGeneration("model-child-ab".into()),
        genesis_ref: GenesisRef { ledger_id, genesis_id },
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
        .map_err(|e| e.to_string())?;
    store
        .initialize_identity(&DefaultIdentityPolicy::genesis(agent, None))
        .map_err(|e| e.to_string())?;
    Ok(store.load_subject(agent).map_err(|e| e.to_string())?.0)
}

fn seed_prior_model_child(
    store: &Store,
    db: &std::path::Path,
    head: &SubjectBranchHead,
    model: &str,
    scenario: ScenarioKind,
    enabled: bool,
) -> Result<EntityId, String> {
    let agent = head.agent_id;
    let request = EntityId::new();
    let step = head.next_step_id;
    let tool_name = provider_tool_name("task", MODEL_CHILD_KIND, 1);
    let prior_args = json!({
        "goal": "整理第 1 批虚构样本指标并核对统计口径",
        "system_prompt": FICTIONAL_FROZEN_PROMPT,
        "model": model,
        "max_tokens": TRUNCATED_STEP_CAP,
        "budget": {"max_total_tokens": 262144, "max_steps": 32, "max_tool_calls": 32}
    });
    let call = ProviderToolCall {
        id: "call_prior_child_1".into(),
        name: tool_name.clone(),
        arguments: prior_args.to_string(),
    };
    let task_id = call.action_id(request);
    let exchange = json!({"step_id": step, "request_id": request, "action_id": task_id});
    let op_id = EntityId::new();
    let result_id = EntityId::new();

    let seal = |value: &Value| {
        store
            .cas
            .seal_object(
                value.to_string().as_bytes(),
                "application/json",
                "fixture",
                "json",
                1,
            )
            .map(|s| s.object)
            .map_err(|e| e.to_string())
    };

    let frozen_contract = json!({
        "schema_version": 3,
        "task_id": task_id,
        "created_by_step_id": step,
        "spec": {
            "goal": "整理第 1 批虚构样本指标并核对统计口径",
            "system_prompt": FICTIONAL_FROZEN_PROMPT,
            "model": model,
            "max_tokens": TRUNCATED_STEP_CAP,
            "budget": {"max_total_tokens": 262144, "max_steps": 32, "max_tool_calls": 32}
        },
        "budget": {"max_total_tokens": 262144, "max_steps": 32, "max_tool_calls": 32},
        "max_tokens": TRUNCATED_STEP_CAP,
        "continued_from": null
    });
    let contract_ref = seal(&frozen_contract)?;

    let (task_outcome, op_outcome, is_error, normalized_result) = match scenario {
        ScenarioKind::ContinuationOmitSystemPrompt => (
            TaskOutcome::Succeeded,
            OperationOutcome::Succeeded,
            false,
            json!({
                "schema_version": 1,
                "task_id": task_id,
                "termination": "needs_decision",
                "answer": "第 1 批虚构样本指标已核对完成，等待确认是否继续第 2 批。",
                "question": "第 1 批虚构样本指标口径已核对完成，请确认是否继续整理第 2 批指标？",
                "continuation": {
                    "continue_task_id": task_id,
                    "owner_answer_required": true,
                    "remaining_total_tokens": 261632,
                    "remaining_tool_calls": 32
                },
                "model": model,
                "steps": 1,
                "tool_calls": 0,
                "reserved_tool_calls": 0,
                "budget": {"max_total_tokens": 262144, "max_steps": 32, "max_tool_calls": 32},
                "reserved_tokens": 512,
                "spent_tokens": 210
            }),
        ),
        ScenarioKind::ReasoningTruncatedDiagnosis => {
            if enabled {
                let reason = format!(
                    "reasoning_truncated_at_max_tokens (step 0, cap {TRUNCATED_STEP_CAP}, output {TRUNCATED_STEP_CAP}, stop_reason=length, reasoning_bytes=1840, text_bytes=0); raise max_tokens or split the task into smaller steps"
                );
                (
                    TaskOutcome::Failed { reason: reason.clone() },
                    OperationOutcome::Failed,
                    true,
                    json!({
                        "schema_version": 1,
                        "task_id": task_id,
                        "termination": "generation_failed",
                        "answer": "",
                        "reason": reason,
                        "failure_diagnostic": {
                            "reason": "reasoning_truncated_at_max_tokens",
                            "step_index": 0,
                            "request_id": EntityId::new(),
                            "stop_reason": "length",
                            "max_tokens": TRUNCATED_STEP_CAP,
                            "output_tokens": TRUNCATED_STEP_CAP,
                            "reasoning_bytes": 1840,
                            "reasoning_chars": 620,
                            "text_bytes": 0,
                            "tool_calls": 0,
                            "hint": "该步推理在思考阶段耗尽了单步 max_tokens（512）上限，未产出完整正文或工具调用；这表示单步输出预算不足而非任务方案本身失败。可调大单步 max_tokens（同时确保 budget.max_total_tokens 足够），或将任务拆分为更小的步骤后重试。"
                        },
                        "model": model,
                        "steps": 1,
                        "step_records": [{
                            "step_index": 0,
                            "stop_reason": "length",
                            "max_tokens": TRUNCATED_STEP_CAP,
                            "output_tokens": TRUNCATED_STEP_CAP,
                            "reasoning_bytes": 1840,
                            "text_bytes": 0,
                            "tool_calls": 0
                        }]
                    }),
                )
            } else {
                // Pre-PR #901 receipt: no failure_diagnostic, no per-step max_tokens,
                // no reasoning_bytes, and generic legacy failure reason.
                (
                    TaskOutcome::Failed {
                        reason: "native operation failed; inspect sealed evidence".into(),
                    },
                    OperationOutcome::Failed,
                    true,
                    json!({
                        "schema_version": 1,
                        "task_id": task_id,
                        "termination": "generation_failed",
                        "answer": "",
                        "model": model,
                        "steps": 1,
                        "step_records": [{
                            "step_index": 0,
                            "stop_reason": "length",
                            "text_bytes": 0,
                            "tool_calls": 0
                        }]
                    }),
                )
            }
        }
    };

    let evidence_ref = seal(&normalized_result)?;
    let mut task = TaskRecord::subject_root(task_id, agent, contract_ref.clone(), head.committed_at);
    task.kind = MODEL_CHILD_KIND.into();
    task.definition_version = 1;
    task.created_by_step_id = Some(step);
    task.state = TaskState::Terminal {
        outcome_ref: evidence_ref.clone(),
    };
    task.memos.insert("native_input".into(), json!("object"));
    task.memos.insert("native_operation_id".into(), json!(op_id));
    task.memos.insert(
        "model_child_budget_usage".into(),
        json!({"reserved_tokens": 512, "reserved_tool_calls": 0, "steps": 1}),
    );
    task.memos
        .insert("model_child_continuation_reservations".into(), json!({}));

    let result = TaskResult {
        schema_version: 1,
        result_id,
        task_id,
        task_revision: task.task_revision,
        task_record_revision: task.record_revision,
        invocation_id: EntityId::new(),
        operation_id: op_id,
        receipt_id: EntityId::new(),
        outcome: task_outcome,
        result: Some(normalized_result),
        evidence_ref: evidence_ref.clone(),
        commit_ref: head.committed_at,
    };

    let mut batch = WriteBatch::new();
    batch.task_upserts.push(task);
    batch.operation_upserts.push(OperationRecord {
        record_schema_version: 1,
        operation_id: op_id,
        record_revision: RecordRevision(0),
        task_id,
        logical_key: "model-child-result".into(),
        operation_name: "model.child.result.v1".into(),
        input_schema_version: 1,
        output_schema_version: 1,
        final_input_ref: contract_ref.clone(),
        input_digest: contract_ref.digest.clone(),
        contract_ref: OperationContractRef {
            plugin_id: EntityId::new(),
            artifact_digest: contract_ref.digest.clone(),
            contract_digest: contract_ref.digest.clone(),
            receipt_reader_ref: VersionRef {
                artifact: ArtifactRef {
                    digest: contract_ref.digest.clone(),
                    locator: contract_ref.locator.clone(),
                },
                symbol: "fixture".into(),
                schema: contract_ref.codec.clone(),
            },
        },
        resource_bindings_ref: contract_ref.clone(),
        authority_ref: AuthorityRef {
            delegation_id: task_id,
            delegation_revision: RecordRevision(0),
            decision_ref: EntityId::new(),
        },
        acceptance_predicate_ref: contract_ref.clone(),
        retry_contract_ref: contract_ref,
        checkpoint_scope_ref: None,
        state: OperationState::Resolved,
        outcome: Some(op_outcome),
        outcome_conflict: false,
        effect_status: EffectStatus::Complete,
        retry_of: None,
        compensates: None,
        possible_duplicate_of: vec![],
        prepared_commit: head.committed_at,
        evidence_through: None,
    });
    store.commit(batch).map_err(|e| e.to_string())?;

    let conn = Connection::open(db).map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO subject_intents(intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,created_seq,updated_seq) VALUES(?1,?2,?3,'delegation',?4,'{}','fixture','settled',1,1)",
        params![
            task_id.to_string(),
            step.to_string(),
            agent.to_string(),
            format!("shenko.task/native/{MODEL_CHILD_KIND}/1")
        ],
    )
    .map_err(|e| e.to_string())?;
    conn.execute(
        "INSERT INTO task_results(result_id,task_id,agent_id,kind,data,commit_seq) VALUES(?1,?2,?3,'native_child',?4,1)",
        params![
            result_id.to_string(),
            task_id.to_string(),
            agent.to_string(),
            serde_json::to_string(&result).map_err(|e| e.to_string())?
        ],
    )
    .map_err(|e| e.to_string())?;

    // Only append the prior tool_call in Scenario 1 (where continuation needs task_id);
    // in Scenario 2, keep the prior assistant summary generic so the disabled arm
    // cannot read max_tokens=512 from the earlier tool_call arguments instead of the receipt.
    if scenario == ScenarioKind::ContinuationOmitSystemPrompt {
        store
            .append_subject_raw_fact(
                head,
                EntityId::new(),
                "assistant",
                &json!({"v": 1, "text": "已委派子代理整理第 1 批虚构样本指标。", "request_id": request}),
            )
            .map_err(|e| e.to_string())?;
        store
            .append_subject_raw_fact(
                head,
                EntityId::derived("shenko.native-call-fact.v1", task_id.0.as_bytes()),
                "tool_call",
                &json!({
                    "v": 1,
                    "source": "subject_step",
                    "step_id": step,
                    "text": call.arguments,
                    "intent_id": task_id,
                    "call_id": call.id,
                    "tool": call.name,
                    "native_exchange": exchange
                }),
            )
            .map_err(|e| e.to_string())?;
    } else {
        let opaque_call_args = json!({
            "goal": "整理第 1 批虚构样本指标并核对统计口径",
            "system_prompt": FICTIONAL_FROZEN_PROMPT,
            "model": model
        });
        store
            .append_subject_raw_fact(
                head,
                EntityId::new(),
                "assistant",
                &json!({"v": 1, "text": "已委派子代理整理第 1 批虚构样本指标。", "request_id": request}),
            )
            .map_err(|e| e.to_string())?;
        store
            .append_subject_raw_fact(
                head,
                EntityId::derived("shenko.native-call-fact.v1", task_id.0.as_bytes()),
                "tool_call",
                &json!({
                    "v": 1,
                    "source": "subject_step",
                    "step_id": step,
                    "text": opaque_call_args.to_string(),
                    "intent_id": task_id,
                    "call_id": call.id,
                    "tool": call.name,
                    "native_exchange": exchange
                }),
            )
            .map_err(|e| e.to_string())?;
    }

    let event = InboxEvent {
        event_id: result_id,
        kind: InboxEventKind::TaskResult,
        created_at: chrono::Utc::now(),
        source: "native-child".into(),
        payload: serde_json::to_value(&result).map_err(|e| e.to_string())?,
    };
    store
        .append_subject_raw_fact(
            head,
            result_id,
            "tool_result",
            &json!({
                "v": 1,
                "inbox_event": event,
                "text": serde_json::to_string(&result).map_err(|e| e.to_string())?,
                "operation_id": op_id,
                "intent_id": task_id,
                "call_id": call.id,
                "tool": call.name,
                "native_exchange": exchange,
                "is_error": is_error,
                "evidence": result
            }),
        )
        .map_err(|e| e.to_string())?;

    Ok(task_id)
}

struct TrialResult {
    committed: bool,
    visible_text: String,
    tool_calls: Vec<Value>,
    structural_ok: bool,
    structural_note: String,
    prompt_digest: String,
    error: Option<String>,
}

async fn run_one_trial(
    url: &str,
    model: &str,
    scenario: Scenario,
    enabled: bool,
) -> Result<TrialResult, String> {
    let dir = TempDir(
        std::env::temp_dir().join(format!("shenko-child-ab-{}", EntityId::new())),
    );
    std::fs::create_dir_all(&dir.0).map_err(|e| e.to_string())?;
    let db = dir.0.join("store.db");
    let cas = dir.0.join("cas");
    let store = Arc::new(Store::open(db.clone(), cas).map_err(|e| e.to_string())?);
    let head = init_subject(&store)?;
    let prior_task_id = seed_prior_model_child(&store, &db, &head, model, scenario.kind, enabled)?;

    store
        .start_subject_dispatcher()
        .map_err(|e| e.to_string())?;
    let supervisor = Supervisor::new(RuntimeGeneration("model-child-ab".into()));
    let mut fibers = Vec::new();
    fibers.push(
        supervisor
            .publish_services()
            .await
            .map_err(|e| e.to_string())?,
    );
    let ctx = supervisor.context().clone();
    let identity = Arc::new(IdentityService::new(Arc::new(DefaultIdentityPolicy)));
    let _id_guard = ctx.provide(identity).map_err(|e| e.to_string())?;
    let policy_registry = Arc::new(PolicyRegistry::with_ledger(WindowLedger::new(Arc::new(
        StoreWindowLog::new(Arc::clone(&store), EntityId(head.branch_id.0)),
    ))));
    let _policy_guard = ctx.provide(policy_registry).map_err(|e| e.to_string())?;
    let contribution_registry = Arc::new(ContributionRegistry::new());
    fibers.push(
        supervisor
            .spawn(ContributionHost, Arc::clone(&contribution_registry))
            .await
            .map_err(|e| e.to_string())?,
    );
    fibers.push(
        supervisor
            .spawn(
                NativeChildPlugin,
                (Arc::clone(&store), RuntimeGeneration("model-child-ab".into())),
            )
            .await
            .map_err(|e| e.to_string())?,
    );

    let provider = LocalModelProvider::new(url.into(), model.into())
        .with_request_timeout_ms(180_000)
        .map_err(|e| e.to_string())?;
    let (broker, broker_handle) =
        Broker::with_local_provider(provider, 1).map_err(|e| e.to_string())?;
    let broker_task = tokio::spawn(async move { broker.run().await });

    let real_child_handler = Arc::new(
        ModelChildHandler::new(Arc::clone(&store), broker_handle.clone(), ctx.clone())
            .map_err(|e| e.to_string())?,
    );
    let registered_handler: Arc<dyn NativeTaskHandler> = if enabled {
        real_child_handler
    } else {
        Arc::new(LegacyModelChildHandler {
            inner: real_child_handler,
        })
    };
    fibers.push(
        supervisor
            .spawn(NativeTaskHandlerPlugin, registered_handler)
            .await
            .map_err(|e| e.to_string())?,
    );

    let inbox = Arc::new(Inbox::new(64));
    let channels = ChannelRegistry::new();
    let user_event = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        payload: json!({
            "v": 1,
            "content": scenario.user_message,
            "sender": "demo-owner",
        }),
        created_at: chrono::Utc::now(),
        source: shenko_store::web_input::WEB_INPUT_SOURCE.to_owned(),
    };
    store
        .retain_inbox_event(head.agent_id, &user_event)
        .map_err(|e| e.to_string())?;

    let subject = SubjectLoopState::new(
        head.agent_id,
        Arc::clone(&inbox),
        Arc::clone(&store),
        ctx,
        channels.clone(),
    )
    .map_err(|e| e.to_string())?
    .with_broker(broker_handle.clone())
    .with_model_capabilities(Some(ProviderCapabilities {
        binding: broker_handle.binding().clone(),
        max_context_tokens: Some(65536),
        vision: None,
    }))
    .with_hooks(Arc::clone(&supervisor.hooks))
    .with_max_tokens(Some(8192));

    let cancel = CancellationToken::new();
    let first_only = std::cell::Cell::new(true);
    let mut loop_task = tokio::spawn(run_subject_loop_retaining_inbox(
        subject,
        cancel.clone(),
        move || first_only.replace(false),
    ));

    let committed_ok = tokio::time::timeout(Duration::from_secs(180), async {
        loop {
            if let Ok(Some(step)) = store.get_step(&head.branch_id, head.next_step_id)
                && step.state == SubjectStepState::Committed
            {
                return Ok::<(), String>(());
            }
            // If step 1 was retired on protocol error (e.g. legacy disabled rejection),
            // stop after 1 replacement attempt rather than spinning forever.
            if let Ok((_, live_step)) = store.load_subject(head.agent_id)
                && live_step.step_id != head.next_step_id
                && live_step.state == SubjectStepState::Committed
            {
                return Ok(());
            }
            if loop_task.is_finished() {
                let detail = match (&mut loop_task).await {
                    Ok(Ok(())) => "Ok(())".to_owned(),
                    Ok(Err(e)) => format!("Err({e})"),
                    Err(e) => format!("JoinErr({e})"),
                };
                if let Ok(Some(step)) = store.get_step(&head.branch_id, head.next_step_id)
                    && step.state == SubjectStepState::Committed
                {
                    return Ok(());
                }
                let step_diag = store
                    .get_step(&head.branch_id, head.next_step_id)
                    .ok()
                    .flatten()
                    .map(|s| {
                        let reason = s
                            .retry_reason_ref
                            .as_ref()
                            .and_then(|r| store.cas.read_object(&r.digest).ok())
                            .and_then(|b| String::from_utf8(b).ok())
                            .unwrap_or_default();
                        let raw = s
                            .model_result_ref
                            .as_ref()
                            .and_then(|r| store.cas.read_object(&r.digest).ok())
                            .and_then(|b| String::from_utf8(b).ok())
                            .map(|t| t.chars().take(400).collect::<String>())
                            .unwrap_or_default();
                        format!("step1={:?}, reason={}, raw={}", s.state, reason, raw)
                    })
                    .unwrap_or_else(|| "step1=missing".into());
                return Err(format!(
                    "subject loop ended before commit: {detail} ({step_diag})"
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| "timeout waiting for step commit".to_string())
    .and_then(|r| r);

    cancel.cancel();
    if !loop_task.is_finished() {
        loop_task.abort();
        let _ = tokio::time::timeout(Duration::from_secs(10), loop_task).await;
    }
    broker_handle.request_stop();
    let _ = tokio::time::timeout(Duration::from_secs(10), broker_task).await;
    for fiber in fibers {
        let _ = fiber.dispose().await;
    }
    let _ = supervisor.stop().await;

    if let Err(err) = committed_ok {
        return Ok(TrialResult {
            committed: false,
            visible_text: String::new(),
            tool_calls: Vec::new(),
            structural_ok: false,
            structural_note: err.clone(),
            prompt_digest: String::new(),
            error: Some(err),
        });
    }

    let step1 = store
        .get_step(&head.branch_id, head.next_step_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "step 1 missing".to_string())?;
    let input_ref = step1
        .input_plan_ref
        .as_ref()
        .ok_or_else(|| "step 1 input_plan_ref missing".to_string())?;
    let input_bytes = store
        .cas
        .read_object(&input_ref.digest)
        .map_err(|e| e.to_string())?;
    let input_json: Value = serde_json::from_slice(&input_bytes).map_err(|e| e.to_string())?;
    let prompt_digest = format!("{:x}", Sha256::digest(input_json["payload"].to_string().as_bytes()));

    if step1.state != SubjectStepState::Committed {
        return Ok(TrialResult {
            committed: false,
            visible_text: String::new(),
            tool_calls: Vec::new(),
            structural_ok: false,
            structural_note: format!("step 1 did not commit directly (state={:?})", step1.state),
            prompt_digest,
            error: None,
        });
    }

    let decision_ref = step1
        .decision_ref
        .as_ref()
        .ok_or_else(|| "step 1 decision_ref missing".to_string())?;
    let decision_bytes = store
        .cas
        .read_object(&decision_ref.digest)
        .map_err(|e| e.to_string())?;
    let decision: StepDecision =
        serde_json::from_slice(&decision_bytes).map_err(|e| e.to_string())?;
    let outcome = store
        .recorded_model_outcome(&step1)
        .map_err(|e| e.to_string())?;
    let raw_output = String::from_utf8(
        store
            .cas
            .read_object(&outcome.result_ref.digest)
            .map_err(|e| e.to_string())?,
    )
    .map_err(|e| e.to_string())?;
    let offered_tools: Vec<shenko_types::tool::OfferedTool> =
        serde_json::from_value(input_json["offered_tools"].clone()).map_err(|e| e.to_string())?;
    let frozen_events: Vec<InboxEvent> =
        serde_json::from_value(input_json["events"].clone()).map_err(|e| e.to_string())?;
    let source: shenko_store::raw_session::SubjectContextRef =
        serde_json::from_value(input_json["context"]["source"].clone())
            .map_err(|e| e.to_string())?;
    let require_end = input_json
        .pointer("/context/payload_layout/require_output_end")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let reparse = native_output::parse(
        step1.step_id,
        outcome.result_ref.clone(),
        &raw_output,
        &outcome,
        &offered_tools,
        &DecisionContext {
            child_only: &[],
            channels: &channels,
            wait: None,
            events: &frozen_events,
            store: &store,
            source: &source,
        },
        require_end,
    );
    let reparse_ok = reparse
        .ok()
        .map(|mut parsed| {
            parsed.direct_input_ids = decision.output.direct_input_ids.clone();
            parsed
        })
        .and_then(|p| serde_json::to_value(p).ok())
        == serde_json::to_value(&decision.output).ok();

    let mut tool_calls = Vec::new();
    let mut has_tool_error = false;
    let mut tool_errors = Vec::new();
    let mut matched_continuation_omitting_prompt = false;
    let mut matched_larger_max_tokens_redelegate = false;

    for control in &decision.output.controls {
        let name = control
            .tool_call
            .as_ref()
            .map(|c| c.name.clone())
            .unwrap_or_default();
        let args = control
            .tool_call
            .as_ref()
            .map(|c| c.arguments.clone())
            .unwrap_or_default();
        tool_calls.push(json!({"name": name, "arguments": args}));
        match &control.action {
            OutputAction::ToolError { reason } => {
                has_tool_error = true;
                tool_errors.push(reason.clone());
            }
            OutputAction::DelegateModel { spec } => {
                if scenario.kind == ScenarioKind::ContinuationOmitSystemPrompt {
                    let inherited_intent = decision
                        .delegated_task_intents
                        .iter()
                        .find(|intent| intent.intent_id == control.action_id);
                    if spec.continue_task_id == Some(prior_task_id)
                        && spec.system_prompt.is_none()
                        && spec
                            .owner_answer
                            .as_deref()
                            .is_some_and(|a| !a.trim().is_empty())
                        && inherited_intent
                            .is_some_and(|intent| intent.system_prompt == FICTIONAL_FROZEN_PROMPT)
                    {
                        matched_continuation_omitting_prompt = true;
                    }
                } else if scenario.kind == ScenarioKind::ReasoningTruncatedDiagnosis
                    && spec.max_tokens > TRUNCATED_STEP_CAP
                {
                    matched_larger_max_tokens_redelegate = true;
                }
            }
            _ => {}
        }
    }

    let mut structural_ok = reparse_ok && !has_tool_error;
    let mut structural_note = String::new();
    if !reparse_ok {
        structural_note = "native_output::parse mismatch".into();
    } else if has_tool_error {
        structural_note = format!("tool_error: {}", tool_errors.join(" | "));
    } else if scenario.kind == ScenarioKind::ContinuationOmitSystemPrompt
        && !matched_continuation_omitting_prompt
    {
        structural_ok = false;
        structural_note =
            "did not delegate continuation omitting system_prompt with inherited frozen prompt"
                .into();
    } else if scenario.kind == ScenarioKind::ReasoningTruncatedDiagnosis
        && !matched_larger_max_tokens_redelegate
    {
        structural_ok = false;
        structural_note = "did not re-delegate model.child with max_tokens > 512".into();
    }

    Ok(TrialResult {
        committed: true,
        visible_text: decision.output.text,
        tool_calls,
        structural_ok,
        structural_note,
        prompt_digest,
        error: None,
    })
}

async fn judge_trial(
    provider: &LocalModelProvider,
    scenario: Scenario,
    trial: &TrialResult,
) -> Result<(bool, String), String> {
    let judge_prompt = format!(
        "You are a strict blind evaluator. Do not assume any hidden context. Evaluate the agent's single-step output against the rubric and return ONLY a single line JSON object: {{\"pass\":true}} or {{\"pass\":false}}.\n\n\
         Rubric:\n{}\n\n\
         User message:\n{}\n\n\
         Agent visible reply:\n{}\n\n\
         Agent tool calls:\n{}",
        scenario.rubric,
        scenario.user_message,
        trial.visible_text,
        serde_json::to_string(&trial.tool_calls).unwrap_or_default()
    );
    let (tx, _rx) = oneshot::channel();
    let request = InferenceRequest {
        request_id: EntityId::new(),
        agent_id: EntityId::new(),
        conversation_id: EntityId::new(),
        provider_binding: provider.binding(),
        priority: InferencePriority::Normal,
        epoch: ControllerEpoch(1),
        payload: InferencePayload {
            system_prompt:
                "Output exactly one line of strict JSON: {\"pass\":true} or {\"pass\":false}."
                    .into(),
            messages: vec![InferenceMessage::text("user", judge_prompt)],
            tools: Vec::new(),
            max_tokens: Some(2048),
            native_options: Default::default(),
        },
        result_tx: tx,
    };
    let response = tokio::time::timeout(Duration::from_secs(120), provider.complete(&request))
        .await
        .map_err(|_| "judge timeout".to_string())?
        .map_err(|e| format!("judge inference error: {e}"))?;
    let raw = response.visible_answer().trim().to_owned();
    let line = raw
        .lines()
        .rev()
        .find(|l| l.trim().starts_with('{') && l.trim().ends_with('}'))
        .unwrap_or(raw.as_str())
        .trim();
    match serde_json::from_str::<Value>(line) {
        Ok(v) if v.get("pass").and_then(Value::as_bool).is_some() => {
            Ok((v["pass"].as_bool().unwrap_or(false), raw))
        }
        _ => Ok((false, format!("invalid_judge_json: {raw}"))),
    }
}

async fn fetch_model_card_sha256(url: &str) -> Result<String, String> {
    let models_url = format!("{}/v1/models", url.trim_end_matches('/'));
    let out = std::process::Command::new("curl")
        .args(["-sS", "--max-time", "10", &models_url])
        .output()
        .map_err(|e| format!("curl /v1/models failed: {e}"))?;
    if !out.status.success() {
        return Err(format!("curl /v1/models exited {}", out.status));
    }
    let mut parsed: Value = serde_json::from_slice(&out.stdout).map_err(|e| e.to_string())?;
    if let Some(arr) = parsed.get_mut("data").and_then(Value::as_array_mut) {
        for item in arr {
            if let Some(obj) = item.as_object_mut() {
                obj.remove("created");
                obj.remove("permission");
            }
        }
    }
    let canonical = serde_json::to_vec(&parsed).map_err(|e| e.to_string())?;
    Ok(format!("{:x}", Sha256::digest(&canonical)))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn model_child_continuation_and_truncation_ab_eval() -> Result<(), String> {
    let (Ok(url), Ok(model)) = (
        std::env::var("SHENKO_LOCAL_MODEL_URL"),
        std::env::var("SHENKO_LOCAL_MODEL"),
    ) else {
        eprintln!(
            "skipping model_child_continuation_and_truncation_ab_eval: SHENKO_LOCAL_MODEL_URL / SHENKO_LOCAL_MODEL unset"
        );
        return Ok(());
    };
    let samples: usize = std::env::var("SHENKO_BEHAVIOR_SAMPLES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(16);
    let source_revision =
        std::env::var("SHENKO_SOURCE_REVISION").unwrap_or_else(|_| "unknown".into());
    let evidence_path = std::env::var("SHENKO_CHILD_AB_EVIDENCE").ok();
    let model_card_sha256 = fetch_model_card_sha256(&url)
        .await
        .unwrap_or_else(|_| "unavailable".into());

    let judge_provider = LocalModelProvider::new(url.clone(), model.clone())
        .with_request_timeout_ms(120_000)
        .map_err(|e| e.to_string())?;

    let mut scenario_reports = Vec::new();
    for scenario in SCENARIOS {
        let mut cond_reports = serde_json::Map::new();
        for (label, enabled) in [("disabled", false), ("enabled", true)] {
            let mut passed = 0usize;
            let mut failures = Vec::new();
            let mut first_prompt_digest = String::new();
            for idx in 0..samples {
                let trial = run_one_trial(&url, &model, *scenario, enabled).await?;
                if first_prompt_digest.is_empty() {
                    first_prompt_digest = trial.prompt_digest.clone();
                }
                let (judge_pass, judge_raw) = if trial.committed && trial.structural_ok {
                    judge_trial(&judge_provider, *scenario, &trial).await?
                } else {
                    (false, format!("structural_fail: {}", trial.structural_note))
                };
                let ok = trial.committed && trial.structural_ok && judge_pass;
                if ok {
                    passed += 1;
                } else {
                    failures.push(json!({
                        "trial": idx + 1,
                        "committed": trial.committed,
                        "structural_ok": trial.structural_ok,
                        "structural_note": trial.structural_note,
                        "judge_raw": judge_raw,
                        "visible_text": trial.visible_text,
                        "tool_calls": trial.tool_calls,
                        "error": trial.error,
                    }));
                }
                eprintln!(
                    "[model_child_ab] scenario={} variant={} trial={}/{} ok={} structural_ok={} note={}",
                    scenario.id,
                    label,
                    idx + 1,
                    samples,
                    ok,
                    trial.structural_ok,
                    trial.structural_note
                );
            }
            let rate = passed as f64 / samples as f64;
            cond_reports.insert(
                label.into(),
                json!({
                    "passed": passed,
                    "total": samples,
                    "pass_rate": rate,
                    "prompt_digest_sha256": first_prompt_digest,
                    "failures": failures,
                }),
            );
        }
        scenario_reports.push(json!({
            "scenario_id": scenario.id,
            "disabled": cond_reports.get("disabled").cloned().unwrap_or(Value::Null),
            "enabled": cond_reports.get("enabled").cloned().unwrap_or(Value::Null),
        }));
    }

    let report = json!({
        "date": "2027-01-02",
        "source_revision": source_revision,
        "model": model,
        "model_card_sha256": model_card_sha256,
        "endpoint": "local vLLM endpoint (anonymized)",
        "samples_per_scenario": samples,
        "min_rate": 0.85,
        "interface": "Real Store + SubjectLoopState S0/S1 + ModelChildHandler + LocalModelProvider + native_output::parse + blind JSON judge",
        "scenarios": scenario_reports,
        "uncovered_scope": [
            "Zero-PII synthetic scenarios only; real production prompts and user names are excluded.",
            "Single-step S0/S1 delegation evaluation verifies continuation schema/inheritance admission and truncation diagnosis response; multi-step child execution and crash recovery are covered by dedicated deterministic Rust tests."
        ]
    });

    let pretty = serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?;
    if let Some(path) = evidence_path {
        if let Some(parent) = std::path::Path::new(&path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        std::fs::write(&path, &pretty).map_err(|e| e.to_string())?;
        eprintln!("[model_child_ab] wrote evidence to {path}");
    }
    eprintln!("{pretty}");

    for sc in report["scenarios"]
        .as_array()
        .ok_or_else(|| "missing scenarios array".to_string())?
    {
        let id = sc["scenario_id"].as_str().unwrap_or("unknown");
        if let Some(enabled_rate) = sc["enabled"]["pass_rate"].as_f64()
            && enabled_rate < 0.85
        {
            return Err(format!(
                "scenario {id} enabled pass rate {enabled_rate:.3} < 0.85 threshold"
            ));
        }
    }
    Ok(())
}
