//! Read-only task trajectories for inspection surfaces
//! ("理解或调整一项工作"; the subagent
//! trajectory view).
//!
//! A trajectory is assembled from facts the ledger already holds and nothing
//! else: the task row, the tasks it owns, its operations in ledger order, and
//! for each settled operation the normalized record its final evidence
//! receipt sealed in CAS. No plugin type is named here; a record is returned
//! as the JSON it was sealed as, so a model child's step, a native tool's
//! result or a future plugin's record all read the same way. Missing or
//! unreadable evidence is reported as such, never filled in.
use crate::Store;
use anyhow::{Context, Result};
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use shenko_types::{
    evidence::EvidenceReceipt,
    ids::EntityId,
    object::{Digest, ObjectRef},
    operation::{AttemptRecord, EffectStatus, OperationOutcome, OperationRecord, OperationState},
    subject::StepDecision,
    task::{TaskOwner, TaskRole},
};

/// Records above this size are summarized by reference instead of inlined.
pub const TRAJECTORY_RECORD_LIMIT: u64 = 64 * 1024;

#[derive(Debug, Clone, Serialize)]
pub struct TaskSummary {
    pub task_id: String,
    pub kind: String,
    pub role: TaskRole,
    pub state: String,
    pub parent_task_id: Option<String>,
    pub created_by_step_id: Option<String>,
    pub created_at: String,
    pub terminal_at: Option<String>,
    /// The name the delegator gave a delegated task, from its frozen input.
    pub name: Option<String>,
    /// The team the delegator placed it in, from its frozen input. Tasks
    /// one decision started with the same team are peers.
    pub team: Option<String>,
    /// The first line of a delegated task's goal, from its frozen input.
    pub goal: Option<String>,
    /// Human-readable title: explicitly authored on the task, taken from the
    /// delegation name/goal, or synthesized cleanly at projection time.
    pub title: String,
    /// Where `title` came from: `"authored" | "goal" | "synthesized"`.
    pub title_source: String,
    /// Concise task target / brief summary preview.
    pub summary: Option<String>,
    /// Settled outcome when known: `"succeeded" | "failed" | "cancelled" | "interrupted"`.
    pub outcome: Option<String>,
    /// Failure or rejection reason when `outcome` is `"failed"`.
    pub outcome_reason: Option<String>,
    /// Bounded preview of the settled task result or latest operation receipt.
    pub result_preview: Option<String>,
    /// Total durable operations recorded under this task.
    pub operation_count: u64,
    /// True for an ancestor branch's `subject_root`, and for a delegated task
    /// which was unfinished when a branch fork left it behind.
    pub superseded: bool,
}

/// Speaker and audience labels the classified channel envelope carried for
/// one selected input. Older or non-channel records leave it absent.
#[derive(Debug, Clone, Serialize)]
pub struct StepInputActor {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_alias: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform_id: Option<String>,
}

/// One external perturbation / inbox event selected into a subject step's S0.
#[derive(Debug, Clone, Serialize)]
pub struct StepPerturbation {
    pub event_id: String,
    pub kind: String,
    pub source: String,
    pub timestamp: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<&'static str>,
    pub preview: String,
    /// The exact message text the model received for this input, read from the
    /// sealed S0 payload (including the staged speaker/group prefix). Absent
    /// on historical seals that carry no matching fresh message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_text: Option<String>,
    /// Speaker / audience labels from the classified channel envelope, when
    /// the payload is one. Older and non-channel inputs leave it absent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actor: Option<StepInputActor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub raw: Option<Value>,
}

/// One system-injected prompt or context block sealed into a subject step's S0.
#[derive(Debug, Clone, Serialize)]
pub struct StepSystemPrompt {
    /// `"system_prompt" | "step_context" | "contribution" | "semantic_wait"`
    pub kind: String,
    pub label: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inserted_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// One durable `runtime_error` fact recorded on the subject's raw session.
#[derive(Debug, Clone, Serialize)]
pub struct StepRuntimeError {
    pub event_id: String,
    pub at: Option<String>,
    pub kind: Option<String>,
    pub source_module: Option<String>,
    pub step_no: Option<u64>,
    pub task_id: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extra: Option<Value>,
}

/// The time since the subject's last finished thought.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SinceLastThought {
    pub at: chrono::DateTime<chrono::Utc>,
    /// Another start of the program finished that thought.
    pub restarted: bool,
    /// The newest runtime error recorded after it.
    pub last_error: Option<String>,
}

fn utc(text: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::parse_from_rfc3339(text).map(|at| at.to_utc()).ok().or_else(||
        chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").map(|at| at.and_utc()).ok())
}

struct RecentStepRow {
    commit_seq: i64,
    number: u64,
    id: String,
    data: (String, i64, String, String, String, Option<String>),
    offset: u64,
}

/// Full inspect projection for one subject step, assembled strictly from durable
/// ledger rows and CAS objects (zero fabrication; reasoning kept separate from prose).
#[derive(Debug, Clone, Serialize)]
pub struct StepInspect {
    pub input_plan_pruned: bool,
    #[serde(flatten)]
    pub origin: crate::output_parts::OutputOrigin,
    pub step_id: String,
    pub branch_id: String,
    pub step_no: u64,
    pub cumulative_step_no: u64,
    pub state: String,
    pub stop_reason: Option<String>,
    pub has_reasoning: bool,
    pub reasoning: Option<String>,
    pub reasoning_bytes: usize,
    pub reasoning_source: shenko_types::subject::ReasoningSource,
    pub reasoning_status: shenko_types::subject::ReasoningStatus,
    pub visible_output: Option<String>,
    pub usage: Option<Value>,
    // 模型侧可复用同一次已校验的回执解码，保持 Web Inspect 的序列化形状。
    #[serde(skip)]
    pub tool_calls: Vec<shenko_types::output::ProviderToolCall>,
    #[serde(skip)]
    pub model: Option<String>,
    /// 模型回执超过 4 MiB 详情上限而未解码；调用方不得把空思考当作完整结果返回。
    #[serde(skip)]
    pub outcome_oversized: bool,
    pub inputs: Vec<StepPerturbation>,
    pub system_prompts: Vec<StepSystemPrompt>,
    pub controls: Vec<Value>,
    pub runtime_errors: Vec<StepRuntimeError>,
    pub created_at: String,
    pub committed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TrajectoryOperation {
    pub operation_id: String,
    pub operation_name: String,
    pub logical_key: String,
    pub state: Value,
    pub outcome: Value,
    pub attempts: usize,
    /// The sealed normalized record of the final evidence, when it is JSON
    /// and within [`TRAJECTORY_RECORD_LIMIT`].
    pub record: Option<Value>,
    /// Why `record` is absent: `unsettled`, `no_receipt`, `no_normalized`,
    /// `too_large:<bytes>`, `not_json` or `unreadable:<reason>`.
    pub record_status: String,
    /// When the final evidence was observed: the step's own time.
    pub observed_at: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskTrajectory {
    pub task: TaskSummary,
    /// The complete sealed input when it is JSON within the record limit.
    /// A subject delegation retains its whole S1 decision here.
    pub input: Option<Value>,
    /// Display text from this task's bound delegation or ordinary input.
    /// Missing, malformed or ambiguous provenance leaves it unavailable.
    pub brief: Option<String>,
    pub children: Vec<TaskSummary>,
    pub operations: Vec<TrajectoryOperation>,
    /// What each tool call of a model child returned, by its call identity.
    pub tool_results: std::collections::BTreeMap<String, TrajectoryToolResult>,
}

/// The durable answer to one tool call of a model child.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrajectoryToolResult {
    /// The subtask that ran the call; absent when nothing was executed.
    pub task_id: Option<String>,
    pub state: String,
    pub outcome: Option<String>,
    /// The result as text, cut at [`TOOL_RESULT_CHARS`].
    pub text: Option<String>,
    pub truncated: bool,
}

/// How much of one tool result a trajectory carries. The whole result stays in
/// the subtask's own record.
const TOOL_RESULT_CHARS: usize = 20_000;

impl TrajectoryToolResult {
    fn new(task_id: Option<String>, state: &str, outcome: Option<String>, result: Option<&Value>) -> Self {
        let whole = result.filter(|value| !value.is_null())
            .map(|value| value.as_str().map_or_else(|| value.to_string(), str::to_owned));
        let end = whole.as_deref().and_then(|text| text.char_indices().nth(TOOL_RESULT_CHARS)).map(|(index, _)| index);
        let text = whole.map(|text| end.map_or_else(|| text.clone(), |end| text[..end].to_owned()));
        Self { task_id, state: state.into(), outcome, text, truncated: end.is_some() }
    }
}

/// Joins every tool call of the sealed steps to its subtask, or to the answer
/// its parent kept when the call never became one.
fn tool_results(
    operations: &[TrajectoryOperation],
    children: &[(TaskSummary, Option<Value>)],
    parent: &Value,
) -> std::collections::BTreeMap<String, TrajectoryToolResult> {
    let memo = |name: &str, id: &str| parent.get("memos").and_then(|memos| memos.get(name)).and_then(|kept| kept.get(id));
    operations.iter()
        .filter(|operation| operation.operation_name == crate::external::MODEL_CHILD_STEP_OPERATION)
        .filter_map(|operation| operation.record.as_ref()?.get("tool_calls")?.as_array())
        .flatten()
        .filter_map(|call| call.get("call_id")?.as_str())
        .filter_map(|call_id| {
            let id = crate::child_tool_task_id(call_id).to_string();
            let result = if let Some((task, result)) = children.iter().find(|(task, _)| task.task_id == id) {
                let reason = task.outcome_reason.clone().map(Value::String);
                TrajectoryToolResult::new(Some(id), &task.state, task.outcome.clone(), result.as_ref().or(reason.as_ref()))
            } else if let Some(answer) = memo(crate::model_child_budget::UNEXECUTED_TOOLS, &id) {
                let outcome = answer.get("outcome").and_then(Value::as_str).map(str::to_owned);
                TrajectoryToolResult::new(None, "refused", outcome, answer.get("result"))
            } else {
                let refusal = memo(crate::model_child_budget::TOOL_REFUSALS, &id)?;
                TrajectoryToolResult::new(None, "refused", Some("failed".into()), Some(refusal))
            };
            Some((call_id.to_owned(), result))
        })
        .collect()
}

#[derive(Clone, Copy)]
enum TrajectoryInputSource {
    SubjectDecision,
    Object,
    Unavailable,
}

fn input_source(
    task: &TaskSummary,
    record: &Value,
    input_ref: Option<&ObjectRef>,
    intent_step: Option<&str>,
    intent_decision: Option<&str>,
) -> TrajectoryInputSource {
    match record.pointer("/memos/native_input") {
        Some(Value::String(encoding)) if encoding == "object" => {
            return TrajectoryInputSource::Object;
        }
        None => {}
        Some(Value::String(encoding)) if encoding == "subject_decision" => {}
        _ => return TrajectoryInputSource::Unavailable,
    }
    // A delegation without a native definition also retains its S1 input.
    // The subject-owned intent, not a definition name, binds that source.
    if task.role != TaskRole::Delegation
        || !task.created_by_step_id.as_deref().is_some_and(|step| Some(step) == intent_step)
        || record.pointer("/memos/intent_id").and_then(Value::as_str) != Some(task.task_id.as_str())
        || input_ref.is_none()
    {
        return TrajectoryInputSource::Unavailable;
    }
    let decision_ref = intent_decision
        .and_then(|data| serde_json::from_str::<ObjectRef>(data).ok());
    if input_ref.is_some_and(|reference| Some(reference) == decision_ref.as_ref()) {
        TrajectoryInputSource::SubjectDecision
    } else {
        TrajectoryInputSource::Unavailable
    }
}

fn brief_of(task: &TaskSummary, input: &Value, source: TrajectoryInputSource) -> Option<String> {
    match source {
        TrajectoryInputSource::SubjectDecision => {
            let decision = StepDecision::deserialize(input).ok()?;
            if !crate::channel::ADMITTED_DECISION_SCHEMA_VERSIONS.contains(&decision.schema_version)
                || Some(decision.step_id) != task.created_by_step_id.as_deref()?.parse::<EntityId>().ok()
            {
                return None;
            }
            let task_id = task.task_id.parse::<EntityId>().ok()?;
            let mut intents = decision.delegated_task_intents.into_iter()
                .filter(|intent| intent.intent_id == task_id);
            let intent = intents.next()?;
            if intents.next().is_some() || intent.goal.trim().is_empty() {
                return None;
            }
            Some(intent.goal)
        }
        TrajectoryInputSource::Object => ["goal", "prompt", "task", "instruction"].into_iter()
            .filter_map(|key| input.get(key).and_then(Value::as_str))
            .chain(input.pointer("/spec/goal").and_then(Value::as_str))
            .find(|text| !text.trim().is_empty()).map(str::to_owned),
        TrajectoryInputSource::Unavailable => None,
    }
}

pub(crate) fn utc_timestamp(value: &str) -> Result<String> {
    use chrono::{DateTime, NaiveDateTime, SecondsFormat, Utc};
    let time = match DateTime::parse_from_rfc3339(value) {
        Ok(time) => time.with_timezone(&Utc),
        Err(_) => NaiveDateTime::parse_from_str(value, "%Y-%m-%d %H:%M:%S%.f")?.and_utc(),
    };
    Ok(time.to_rfc3339_opts(SecondsFormat::Nanos, true))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let trimmed = text.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn compact_json_preview(value: &Value, max_chars: usize) -> Option<String> {
    match value {
        Value::Null => None,
        Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| truncate_chars(trimmed, max_chars))
        }
        Value::Object(map) => {
            for key in ["summary", "message", "status", "detail", "reason", "error", "text"] {
                if let Some(s) = map.get(key).and_then(Value::as_str)
                    && !s.trim().is_empty()
                {
                    return Some(truncate_chars(s, max_chars));
                }
            }
            let raw = serde_json::to_string(value).ok()?;
            Some(truncate_chars(&raw, max_chars))
        }
        other => {
            let raw = serde_json::to_string(other).ok()?;
            Some(truncate_chars(&raw, max_chars))
        }
    }
}

struct TaskRowExtras {
    db_title: Option<String>,
    intent_payload: Option<String>,
    intent_state: Option<String>,
    intent_result_ref: Option<String>,
    task_result_data: Option<String>,
    operation_count: u64,
}

fn summary_with_extras(
    task_id: String,
    data: &str,
    created_at: String,
    subject_root: Option<String>,
    intent_kind: Option<String>,
    extras: Option<TaskRowExtras>,
) -> Result<TaskSummary> {
    let value: Value = serde_json::from_str(data)?;
    let text = |value: Option<&Value>| value.and_then(Value::as_str).map(str::to_owned);
    let kind = text(value.get("kind")).unwrap_or_else(|| "unknown".into());
    let owner: Option<TaskOwner> = value.get("owner")
        .and_then(|owner| TaskOwner::deserialize(owner).ok());
    // The subject root owns itself; a self-owner is not a parent.
    let parent_task_id = match &owner {
        Some(TaskOwner::Task { id }) => Some(id.to_string()).filter(|id| *id != task_id),
        _ => None,
    };
    let self_owned = matches!(&owner, Some(TaskOwner::Task { .. })) && parent_task_id.is_none();
    let known_record = value.get("record_schema_version").and_then(Value::as_u64) == Some(1)
        && value.get("task_id").and_then(Value::as_str) == Some(task_id.as_str());
    let mut superseded = false;
    let role = if !known_record {
        TaskRole::Unknown
    } else if subject_root.as_deref() == Some(task_id.as_str()) && self_owned {
        TaskRole::SubjectRoot
    } else if kind == "subject_root" && self_owned {
        // An ancestor branch's subject_root superseded by a branch fork stays
        // immutable on disk; project it honestly as a superseded SubjectRoot
        // instead of `unknown` or a second active root.
        superseded = true;
        TaskRole::SubjectRoot
    } else if owner.is_some() && intent_kind.as_deref() == Some("delegation") {
        TaskRole::Delegation
    } else if owner.is_some() && intent_kind.as_deref() == Some("publication") {
        TaskRole::Publication
    } else if parent_task_id.as_deref().is_some_and(|parent| {
        value.pointer("/memos/child_tool_parent").and_then(Value::as_str) == Some(parent)
    }) {
        TaskRole::Tool
    } else {
        TaskRole::Unknown
    };
    let explicit_title = extras
        .as_ref()
        .and_then(|e| e.db_title.as_deref())
        .or_else(|| value.get("title").and_then(Value::as_str))
        .or_else(|| value.pointer("/memos/title").and_then(Value::as_str))
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    let (mut title, mut title_source) = match explicit_title {
        Some(t) => (t, "authored".to_string()),
        None if role == TaskRole::SubjectRoot => (
            if superseded {
                "旧分支主体根任务（已归档）".to_string()
            } else {
                "主体主循环".to_string()
            },
            "synthesized".to_string(),
        ),
        None => (kind.clone(), "synthesized".to_string()),
    };
    let mut task_summary: Option<String> = None;
    let mut outcome: Option<String> = None;
    let mut outcome_reason: Option<String> = None;
    let mut result_preview: Option<String> = None;
    let operation_count = extras.as_ref().map(|e| e.operation_count).unwrap_or(0);

    if let Some(extras) = extras.as_ref() {
        // Publication projection from durable PublicationIntent payload.
        if role == TaskRole::Publication
            && let Some(payload_raw) = extras.intent_payload.as_deref()
            && let Ok(pub_intent) =
                serde_json::from_str::<shenko_types::subject::PublicationIntent>(payload_raw)
        {
            if title_source != "authored" {
                let target = &pub_intent.target;
                title = format!("发送消息 · {}/{}:{}", target.channel, target.kind, target.id);
                title_source = "synthesized".to_string();
            }
            let snippet = truncate_chars(&pub_intent.content, 120);
            if !snippet.is_empty() {
                task_summary = Some(snippet);
            }
        }
        // Durable TaskResult projection (outcome + bounded result preview).
        if let Some(res_raw) = extras.task_result_data.as_deref()
            && let Ok(res) = serde_json::from_str::<shenko_types::task::TaskResult>(res_raw)
        {
            match res.outcome {
                shenko_types::task::TaskOutcome::Succeeded => {
                    outcome = Some("succeeded".to_string());
                    if let Some(val) = &res.result {
                        result_preview = compact_json_preview(val, 220);
                    }
                }
                shenko_types::task::TaskOutcome::Failed { reason } => {
                    outcome = Some("failed".to_string());
                    outcome_reason = Some(reason.clone());
                    result_preview = Some(truncate_chars(&reason, 220));
                }
                shenko_types::task::TaskOutcome::Cancelled => {
                    outcome = Some("cancelled".to_string());
                }
                shenko_types::task::TaskOutcome::Interrupted => {
                    outcome = Some("interrupted".to_string());
                }
            }
        } else if let Some(intent_state) = extras.intent_state.as_deref() {
            match intent_state {
                "settled" if role == TaskRole::Publication => {
                    outcome = Some("succeeded".to_string());
                    if let Some(ref r) = extras.intent_result_ref
                        && !r.trim().is_empty()
                    {
                        result_preview = Some(truncate_chars(r, 200));
                    }
                }
                "failed" | "blocked" | "undelivered" => {
                    outcome = Some("failed".to_string());
                    if let Some(ref r) = extras.intent_result_ref
                        && !r.trim().is_empty()
                    {
                        outcome_reason = Some(r.clone());
                        result_preview = Some(truncate_chars(r, 200));
                    }
                }
                _ => {}
            }
        }
    }

    Ok(TaskSummary {
        task_id,
        kind,
        role,
        state: text(value.pointer("/state/status")).unwrap_or_else(|| "unknown".into()),
        parent_task_id,
        created_by_step_id: text(value.get("created_by_step_id")),
        created_at: utc_timestamp(&created_at)?,
        terminal_at: value.get("terminal_at").and_then(Value::as_str).map(utc_timestamp).transpose()?,
        name: None,
        team: None,
        goal: None,
        title,
        title_source,
        summary: task_summary,
        outcome,
        outcome_reason,
        result_preview,
        operation_count,
        superseded,
    })
}

/// A fork never transfers pending execution, so the dispatcher will not touch
/// an unfinished task of an ancestor branch again. Its record stays immutable;
/// the view must not present it as work in progress. A cancelled task without
/// an open operation, or one refused by its handler before it armed any, is
/// over too, although its record stays `pending`. A task whose operation
/// conclusively settled (for example `native.not_executed`, or any settled tool
/// operation) is also over even when a fenced T2 left its row running.
fn mark_ended(store: &Store, conn: &rusqlite::Connection, summary: &mut TaskSummary, data: &str) {
    if summary.state == "terminal" || !matches!(summary.role, TaskRole::Delegation | TaskRole::Tool) {
        return;
    }
    let Ok(task) = serde_json::from_str::<shenko_types::task::TaskRecord>(data) else { return };
    if let Some(abort) = task.abort_request.as_ref().filter(|_| summary.operation_count == 0
        || matches!(crate::child::task_has_open_operation(conn, task.task_id), Ok(false))) {
        summary.state = "cancelled".into();
        summary.outcome = Some("cancelled".into());
        summary.outcome_reason = Some(abort.reason.clone());
        return;
    }
    if summary.operation_count == 0 && crate::child::park_reason(&task) == Some("handler_failed") {
        summary.state = "failed".into();
        summary.outcome = Some("failed".into());
        summary.outcome_reason = task.memos.get("native_diagnostic")
            .and_then(|diagnostic| diagnostic.get("detail")).and_then(Value::as_str).map(str::to_owned);
        return;
    }
    if let Some(ended) = settled_task_end(store, conn, summary, &task) {
        summary.state = ended.state.into();
        summary.outcome = Some(ended.outcome.into());
        if ended.outcome_reason.is_some() {
            summary.outcome_reason = ended.outcome_reason;
        }
        if ended.result_preview.is_some() {
            summary.result_preview = ended.result_preview;
        }
        return;
    }
    let current = crate::child::read_head(conn, task.agent_id)
        .and_then(|head| crate::child::task_in_current_branch(conn, &task, &head));
    if matches!(current, Ok(false)) {
        summary.superseded = true;
        summary.state = "superseded".into();
    }
}

struct SettledTaskEnd {
    state: &'static str,
    outcome: &'static str,
    outcome_reason: Option<String>,
    result_preview: Option<String>,
}

/// The sealed normalized result of a resolved operation, read without taking
/// the ledger lock the caller already holds.
fn settled_operation_record(
    store: &Store,
    conn: &rusqlite::Connection,
    operation: &OperationRecord,
) -> Option<Value> {
    let attempt_data: Option<String> = conn.query_row(
        "SELECT data FROM attempts WHERE operation_id=?1 ORDER BY rowid DESC LIMIT 1",
        [operation.operation_id.to_string()],
        |row| row.get(0),
    ).optional().ok().flatten();
    let attempt = serde_json::from_str::<AttemptRecord>(&attempt_data?).ok()?;
    let receipt_id = attempt.final_receipt_id?;
    let receipt_data: String = conn.query_row(
        "SELECT data FROM evidence_receipts WHERE receipt_id=?1",
        [receipt_id.to_string()],
        |row| row.get(0),
    ).ok()?;
    let receipt = serde_json::from_str::<EvidenceReceipt>(&receipt_data).ok()?;
    let object = receipt.normalized_ref.as_ref().unwrap_or(&receipt.raw_ref);
    let bytes = store.read_cas_verified(object, TRAJECTORY_RECORD_LIMIT)?;
    serde_json::from_slice(&bytes).ok()
}

fn settled_reason_text(record: &Value) -> Option<String> {
    match record {
        Value::Object(map) => ["error", "reason", "message", "detail"].into_iter()
            .find_map(|key| map.get(key).and_then(Value::as_str)
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(|text| text.to_string()))
            .or_else(|| compact_json_preview(record, 400)),
        Value::String(text) if !text.trim().is_empty() => Some(text.trim().to_string()),
        _ => None,
    }
}

/// What a task's resolved operation proves, when the ledger still names the
/// task as running/pending because its completion never committed. Only an
/// operation that conclusively settled (not an open one) can end it, and for
/// a delegation only `native.not_executed` is definite: a model child between
/// steps also has resolved prior operations and is still working.
fn settled_task_end(
    store: &Store,
    conn: &rusqlite::Connection,
    summary: &TaskSummary,
    task: &shenko_types::task::TaskRecord,
) -> Option<SettledTaskEnd> {
    let mut stmt = conn.prepare(
        "SELECT data FROM operations WHERE json_extract(data,'$.task_id')=?1 ORDER BY rowid",
    ).ok()?;
    let rows = stmt.query_map([task.task_id.to_string()], |row| row.get::<_, String>(0)).ok()?;
    let mut operations = Vec::new();
    for row in rows {
        let data = row.ok()?;
        operations.push(serde_json::from_str::<OperationRecord>(&data).ok()?);
    }
    if operations.is_empty() || operations.iter().any(|operation| operation.state != OperationState::Resolved) {
        return None;
    }
    let operation = operations.last()?;
    if operation.outcome_conflict || operation.effect_status == EffectStatus::Unknown {
        return None;
    }
    let outcome = operation.outcome?;
    if operation.operation_name != "native.not_executed" && summary.role != TaskRole::Tool {
        return None;
    }
    let record = settled_operation_record(store, conn, operation);
    let reason = record.as_ref().and_then(settled_reason_text);
    let (state, outcome_name) = match outcome {
        OperationOutcome::Succeeded => ("succeeded", "succeeded"),
        OperationOutcome::Failed => ("failed", "failed"),
        OperationOutcome::Cancelled => ("cancelled", "cancelled"),
        OperationOutcome::Interrupted => ("interrupted", "interrupted"),
    };
    let outcome_reason = if matches!(outcome, OperationOutcome::Succeeded) { None } else { reason.clone() };
    let result_preview = outcome_reason.as_deref().map(|text| truncate_chars(text, 220))
        .or_else(|| record.as_ref().and_then(|value| compact_json_preview(value, 220)));
    Some(SettledTaskEnd { state, outcome: outcome_name, outcome_reason, result_preview })
}

impl Store {
    /// Enrich task labels, titles and concise brief summaries from frozen input
    /// strictly via structural JSON fields (never hardcoding plugin registries).
    fn delegate_labels(&self, summary: &mut TaskSummary, data: &str) {
        if !matches!(summary.role, TaskRole::Delegation | TaskRole::Tool) {
            return;
        }
        let Ok(task) = serde_json::from_str::<shenko_types::task::TaskRecord>(data) else {
            return;
        };
        let Ok(input) = self.native_task_input(&task) else {
            return;
        };
        if let Some(spec) = input
            .get("spec")
            .cloned()
            .and_then(|spec| serde_json::from_value::<shenko_types::output::ModelChildSpec>(spec).ok())
        {
            let goal_line = spec.goal_summary();
            summary.goal = Some(goal_line.clone());
            summary.name = spec.name.clone();
            summary.team = spec.team;
            if summary.title_source != "authored" {
                if let Some(name) = spec.name.as_deref().map(str::trim).filter(|n| !n.is_empty()) {
                    summary.title = name.to_string();
                    summary.title_source = "authored".to_string();
                } else if !goal_line.trim().is_empty() {
                    summary.title = truncate_chars(&goal_line, 72);
                    summary.title_source = "goal".to_string();
                }
            }
            if summary.summary.is_none() && !goal_line.trim().is_empty() {
                summary.summary = Some(truncate_chars(&goal_line, 160));
            }
            return;
        }
        // Generic native task / tool input projection (structural keys only).
        if summary.title_source != "authored" {
            if let Some(explicit) = input
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
            {
                summary.title = explicit.to_string();
                summary.title_source = "authored".to_string();
            } else if let Some(op) = input
                .get("op")
                .or_else(|| input.get("action"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                summary.title = format!("{} · {}", summary.kind, op);
                summary.title_source = "synthesized".to_string();
            }
        }
        if summary.summary.is_none() {
            let detail = [
                "goal", "prompt", "task", "instruction", "query", "unit_id", "namespace",
                "logical_key", "path", "entry_id", "target", "artifact_id",
            ]
            .into_iter()
            .filter_map(|key| {
                input
                    .get(key)
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|val| format!("{key}: {}", truncate_chars(val, 100)))
            })
            .next();
            summary.summary = detail;
        }
    }

    /// Durable change coordinates used by live readers. Read only row revisions;
    /// expanding task results and channel conversations belongs to their views.
    pub fn trajectory_revision(&self, agent_id: EntityId) -> Result<[i64; 6]> {
        let conn = self.ledger.conn.lock();
        let revisions = conn.query_row(
            "SELECT (SELECT COALESCE(MAX(updated_commit_seq),0) FROM tasks WHERE json_extract(data,'$.agent_id')=?1),
                    (SELECT COALESCE(MAX(updated_seq),0) FROM subject_intents WHERE agent_id=?1),
                    (SELECT COALESCE(MAX(commit_seq),0) FROM task_results WHERE agent_id=?1),
                    (SELECT COALESCE(MAX((SELECT MAX(e.rowid) FROM session_events e
                     WHERE e.session_id=r.session_id AND e.event_type='user')),0)
                     FROM raw_sessions r WHERE r.agent_id=?1),
                    (SELECT COALESCE(MAX(e.updated_commit_seq),0) FROM evidence_receipts e JOIN subject_intents i
                     ON i.intent_id=e.operation_id WHERE i.agent_id=?1 AND i.kind='publication'),
                    (SELECT COALESCE(MAX(updated_commit_seq),0) FROM subject_branch_heads WHERE agent_id=?1)",
            [agent_id.to_string()], |r| Ok([r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?]),
        )?;
        Ok(revisions)
    }

    /// 这项坐标只随本主体的新渠道收件前进，消费和 S0 暂存无关。
    pub fn conversation_inbox_revision(&self, agent_id: EntityId) -> Result<i64> {
        let conn = self.ledger.conn.lock();
        Ok(conn.query_row(
            "SELECT COALESCE((SELECT rowid FROM inbox_events WHERE agent_id=?1
             AND kind IN ('message','media_priority') AND json_type(data,'$.payload.reply_target')='object'
             ORDER BY rowid DESC LIMIT 1),0)",
            [agent_id.to_string()], |row| row.get(0),
        )?)
    }

    /// The validator of [`Self::channel_conversation_messages`]. Read it before
    /// the messages. An imported row keeps the sequence of its source, so a
    /// maximum sequence can stand still while rows change; the execution clock
    /// moves with every write of an intent or a task. The incarnation covers a
    /// changed reader.
    pub fn conversation_validator(&self, agent_id: EntityId) -> Result<String> {
        let trajectory = self.trajectory_revision(agent_id)?.map(|part| part.to_string()).join(".");
        let inbox = self.conversation_inbox_revision(agent_id)?;
        let clock: i64 = self.ledger.conn.lock().query_row(
            "SELECT revision FROM context_execution_clock WHERE singleton=1", [], |row| row.get(0),
        )?;
        Ok(format!("{}-{agent_id}-{trajectory}-{inbox}-{clock}", self.capabilities.incarnation))
    }

    /// Recent tasks with their parent and creating step, newest first.
    pub fn list_task_summaries(&self, agent_id: EntityId, limit: usize) -> Result<Vec<TaskSummary>> {
        self.task_summaries(agent_id, limit, false)
    }

    /// 最近一页、所有委派及其真实祖先。页外的父节点仍是 Tree 的关系依据。
    pub fn list_task_summaries_with_delegations(&self, agent_id: EntityId, limit: usize) -> Result<Vec<TaskSummary>> {
        self.task_summaries(agent_id, limit, true)
    }

    fn task_summaries(
        &self,
        agent_id: EntityId,
        limit: usize,
        include_delegations: bool,
    ) -> Result<Vec<TaskSummary>> {
        let limit = limit.clamp(1, 500);
        let rows = {
            let conn = self.ledger.conn.lock();
            let mut stmt = conn.prepare(
                "SELECT t.task_id, t.data, t.created_at, json_extract(h.data,'$.subject_root_task_id'), \
                        i.kind, t.title, i.payload, i.state, i.result_ref, tr.data, \
                        (SELECT COUNT(*) FROM operations o WHERE json_extract(o.data,'$.task_id')=+t.task_id) \
                 FROM tasks t \
                 LEFT JOIN subject_branch_heads h ON h.agent_id=json_extract(t.data,'$.agent_id') \
                 LEFT JOIN subject_intents i ON i.intent_id=t.task_id AND i.agent_id=json_extract(t.data,'$.agent_id') \
                 LEFT JOIN task_results tr ON tr.task_id=t.task_id \
                 WHERE json_extract(t.data,'$.agent_id')=?1 \
                   AND t.task_id IN (
                     WITH RECURSIVE visible(id) AS (
                       SELECT task_id FROM (SELECT task_id FROM tasks WHERE json_extract(data,'$.agent_id')=?1
                                             ORDER BY created_at DESC, task_id DESC LIMIT ?2)
                       UNION
                       SELECT d.task_id FROM tasks d JOIN subject_intents intent ON intent.intent_id=d.task_id
                        WHERE ?3<>0 AND intent.agent_id=?1 AND intent.kind='delegation'
                          AND json_extract(d.data,'$.agent_id')=?1 AND json_extract(d.data,'$.owner') IS NOT NULL
                          AND json_extract(d.data,'$.record_schema_version')=1 AND json_extract(d.data,'$.task_id')=d.task_id
                       UNION
                       SELECT json_extract(child.data,'$.owner.id') FROM visible v JOIN tasks child ON child.task_id=v.id
                        WHERE ?3<>0 AND json_extract(child.data,'$.agent_id')=?1 AND json_extract(child.data,'$.owner.kind')='task'
                     ) SELECT id FROM visible)
                 ORDER BY t.created_at DESC, t.task_id DESC",
            )?;
            let mapped = stmt.query_map(
                rusqlite::params![agent_id.to_string(), limit as i64, i64::from(include_delegations)],
                |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    TaskRowExtras {
                        db_title: r.get::<_, Option<String>>(5)?,
                        intent_payload: r.get::<_, Option<String>>(6)?,
                        intent_state: r.get::<_, Option<String>>(7)?,
                        intent_result_ref: r.get::<_, Option<String>>(8)?,
                        task_result_data: r.get::<_, Option<String>>(9)?,
                        operation_count: u64::try_from(r.get::<_, i64>(10)?.max(0)).unwrap_or(0),
                    },
                ))
            })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut out = Vec::with_capacity(rows.len());
        for (id, data, created_at, root, intent, extras) in rows {
            let mut row = summary_with_extras(id, &data, created_at, root, intent, Some(extras))?;
            self.delegate_labels(&mut row, &data);
            out.push((row, data));
        }
        let conn = self.ledger.conn.lock();
        Ok(out.into_iter().map(|(mut row, data)| {
            mark_ended(self, &conn, &mut row, &data);
            row
        }).collect())
    }

    /// The subject's task trajectory, or `None` for an absent or foreign task.
    pub fn task_trajectory(&self, agent_id: EntityId, task_id: EntityId) -> Result<Option<TaskTrajectory>> {
        let agent_key = agent_id.to_string();
        let task_key = task_id.to_string();
        let (task, children, operations) = {
            let conn = self.ledger.conn.lock();
            let Some(task) = conn
                .query_row(
                    "SELECT t.task_id, t.data, t.created_at, json_extract(h.data,'$.subject_root_task_id'), \
                            i.kind, i.step_id, i.decision_ref, t.title, i.payload, i.state, i.result_ref, tr.data, \
                            (SELECT COUNT(*) FROM operations o WHERE json_extract(o.data,'$.task_id')=+t.task_id) \
                     FROM tasks t \
                     LEFT JOIN subject_branch_heads h ON h.agent_id=json_extract(t.data,'$.agent_id') \
                     LEFT JOIN subject_intents i ON i.intent_id=t.task_id AND i.agent_id=json_extract(t.data,'$.agent_id') \
                     LEFT JOIN task_results tr ON tr.task_id=t.task_id \
                     WHERE t.task_id=?1 AND json_extract(t.data,'$.agent_id')=?2",
                    rusqlite::params![task_key, agent_key],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, Option<String>>(3)?,
                            r.get::<_, Option<String>>(4)?,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, Option<String>>(6)?,
                            TaskRowExtras {
                                db_title: r.get::<_, Option<String>>(7)?,
                                intent_payload: r.get::<_, Option<String>>(8)?,
                                intent_state: r.get::<_, Option<String>>(9)?,
                                intent_result_ref: r.get::<_, Option<String>>(10)?,
                                task_result_data: r.get::<_, Option<String>>(11)?,
                                operation_count: u64::try_from(r.get::<_, i64>(12)?.max(0)).unwrap_or(0),
                            },
                        ))
                    },
                )
                .optional()?
            else {
                return Ok(None);
            };
            let record: Value = serde_json::from_str(&task.1)?;
            let input_ref = record.get("input_ref")
                .and_then(|reference| ObjectRef::deserialize(reference).ok());
            let mut task_summary =
                summary_with_extras(task.0, &task.1, task.2, task.3, task.4, Some(task.7))?;
            self.delegate_labels(&mut task_summary, &task.1);
            mark_ended(self, &conn, &mut task_summary, &task.1);
            let source = input_source(&task_summary, &record, input_ref.as_ref(), task.5.as_deref(), task.6.as_deref());
            let task = (task_summary, input_ref, source, record);
            let mut stmt = conn.prepare(
                "SELECT t.task_id, t.data, t.created_at, json_extract(h.data,'$.subject_root_task_id'), \
                        i.kind, t.title, i.payload, i.state, i.result_ref, tr.data, \
                        (SELECT COUNT(*) FROM operations o WHERE json_extract(o.data,'$.task_id')=+t.task_id) \
                 FROM tasks t \
                 LEFT JOIN subject_branch_heads h ON h.agent_id=json_extract(t.data,'$.agent_id') \
                 LEFT JOIN subject_intents i ON i.intent_id=t.task_id AND i.agent_id=json_extract(t.data,'$.agent_id') \
                 LEFT JOIN task_results tr ON tr.task_id=t.task_id \
                 WHERE json_extract(t.data,'$.owner.kind')='task' AND json_extract(t.data,'$.owner.id')=?1 AND t.task_id<>?1 \
                 AND json_extract(t.data,'$.agent_id')=?2 \
                 ORDER BY t.created_at, t.rowid",
            )?;
            let children_raw = stmt
                .query_map(rusqlite::params![task_key, agent_key], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        TaskRowExtras {
                            db_title: r.get::<_, Option<String>>(5)?,
                            intent_payload: r.get::<_, Option<String>>(6)?,
                            intent_state: r.get::<_, Option<String>>(7)?,
                            intent_result_ref: r.get::<_, Option<String>>(8)?,
                            task_result_data: r.get::<_, Option<String>>(9)?,
                            operation_count: u64::try_from(r.get::<_, i64>(10)?.max(0)).unwrap_or(0),
                        },
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut children = Vec::with_capacity(children_raw.len());
            for (id, data, at, root, intent, extras) in children_raw {
                let result = extras.task_result_data.as_deref()
                    .and_then(|data| serde_json::from_str::<shenko_types::task::TaskResult>(data).ok())
                    .and_then(|result| result.result);
                let mut child = summary_with_extras(id, &data, at, root, intent, Some(extras))?;
                self.delegate_labels(&mut child, &data);
                mark_ended(self, &conn, &mut child, &data);
                children.push((child, result));
            }
            let mut stmt = conn.prepare(
                "SELECT data FROM operations WHERE json_extract(data,'$.task_id')=?1 ORDER BY rowid",
            )?;
            let operations = stmt
                .query_map([task_key.as_str()], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            (task, children, operations)
        };
        let (task, input_ref, source, record) = task;
        let input = input_ref
            .filter(|object| object.bytes <= TRAJECTORY_RECORD_LIMIT)
            .and_then(|object| self.cas.read_object(&object.digest).ok().filter(|bytes| {
                bytes.len() as u64 == object.bytes
                    && Digest::blake3(bytes) == object.digest
            }))
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        let brief = input.as_ref().and_then(|input| brief_of(&task, input, source));
        let operations = operations
            .iter()
            .filter_map(|data| serde_json::from_str::<OperationRecord>(data).ok())
            .map(|operation| self.trajectory_operation(operation))
            .collect::<Vec<_>>();
        let tool_results = tool_results(&operations, &children, &record);
        let children = children.into_iter().map(|(child, _)| child).collect();
        Ok(Some(TaskTrajectory { task, input, brief, children, operations, tool_results }))
    }

    /// Real persisted `(created_at, committed_at)` RFC3339 timestamps for a step,
    /// so UI replay never stamps `Utc::now()` onto historical committed steps.
    pub fn step_timestamps(&self, step_id: EntityId) -> Result<Option<(String, Option<String>)>> {
        let conn = self.ledger.conn.lock();
        let row: Option<(String, String, Option<String>)> = conn
            .query_row(
                "SELECT s.created_at, s.state, \
                    (SELECT cl.created_at FROM commit_log cl WHERE cl.seq=json_extract(s.data,'$.commit_ref.seq') \
                         AND cl.ledger_id=json_extract(s.data,'$.commit_ref.ledger_id') LIMIT 1) \
                 FROM subject_steps s WHERE s.step_id = ?1",
                [step_id.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match row {
            None => Ok(None),
            Some((created_at, state, commit_at)) => {
                let created = utc_timestamp(&created_at)?;
                let committed = if state == "committed" {
                    commit_at.as_deref().map(utc_timestamp).transpose()?
                } else {
                    None
                };
                Ok(Some((created, committed)))
            }
        }
    }

    /// Inspect projection for a single step (across active branch lineage).
    pub fn step_inspect(&self, agent_id: EntityId, step_id: EntityId) -> Result<Option<StepInspect>> {
        let (row, offset) = {
            let conn = self.ledger.conn.lock();
            let head_branch: Option<String> = conn
                .query_row(
                    "SELECT branch_id FROM subject_branch_heads WHERE agent_id=?1",
                    [agent_id.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(head_branch) = head_branch else {
                return Ok(None);
            };
            let lineage = crate::subject_branches::branch_lineage(&conn, head_branch.parse()?)?;
            let Some(raw) = conn
                .query_row(
                    "SELECT s.branch_id, s.step_no, s.state, s.data, s.created_at, \
                        (SELECT cl.created_at FROM commit_log cl WHERE cl.seq=json_extract(s.data,'$.commit_ref.seq') \
                         AND cl.ledger_id=json_extract(s.data,'$.commit_ref.ledger_id') LIMIT 1) \
                     FROM subject_steps s WHERE s.step_id=?1",
                    [step_id.to_string()],
                    |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, String>(4)?,
                            r.get::<_, Option<String>>(5)?,
                        ))
                    },
                )
                .optional()?
            else {
                return Ok(None);
            };
            let branch_uuid: EntityId = raw.0.parse()?;
            let Some(segment) = lineage.iter().find(|seg| seg.branch_id == branch_uuid) else {
                return Ok(None);
            };
            (raw, segment.cumulative_step_offset)
        };
        Ok(Some(self.build_step_inspect(agent_id, row, offset)?))
    }

    /// Recent subject steps across the active lineage with full inspect detail.
    pub fn list_step_inspects(&self, agent_id: EntityId, limit: usize) -> Result<Vec<StepInspect>> {
        self.recent_step_rows(agent_id, limit)?.into_iter()
            .map(|row| self.build_step_inspect(agent_id, row.data, row.offset)).collect()
    }

    /// Timeline chronology uses only ledger positions and timestamps. No CAS material is read.
    pub fn list_step_chronology(&self, agent_id: EntityId, limit: usize) -> Result<Vec<Value>> {
        self.recent_step_rows(agent_id, limit)?.into_iter().map(|row| {
            let (branch, step_no, state, _, created, committed) = row.data;
            let created = utc_timestamp(&created)?;
            let committed = if state == "committed" {
                committed.as_deref().map(utc_timestamp).transpose()?
            } else { None };
            Ok(serde_json::json!({"step_id": row.id, "branch_id": branch, "step_no": step_no,
                "cumulative_step_no": row.number, "state": state, "created_at": created, "committed_at": committed}))
        }).collect()
    }

    fn recent_step_rows(&self, agent_id: EntityId, limit: usize) -> Result<Vec<RecentStepRow>> {
        let limit = limit.clamp(1, 200);
        let rows = {
            let conn = self.ledger.conn.lock();
            let head_branch: Option<String> = conn
                .query_row(
                    "SELECT branch_id FROM subject_branch_heads WHERE agent_id=?1",
                    [agent_id.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(head_branch) = head_branch else {
                return Ok(Vec::new());
            };
            let lineage = crate::subject_branches::branch_lineage(&conn, head_branch.parse()?)?;
            let mut collected = Vec::new();
            for segment in &lineage {
                let mut stmt = conn.prepare_cached(
                    "SELECT s.branch_id, s.step_no, s.state, s.data, s.created_at, \
                        (SELECT cl.created_at FROM commit_log cl WHERE cl.seq=json_extract(s.data,'$.commit_ref.seq') \
                         AND cl.ledger_id=json_extract(s.data,'$.commit_ref.ledger_id') LIMIT 1), \
                        s.updated_commit_seq, s.step_id \
                     FROM subject_steps s \
                     WHERE s.branch_id=?1 AND (s.state<>'committed' OR s.step_no<=?2) \
                     ORDER BY s.updated_commit_seq DESC, s.step_no DESC, s.step_id DESC LIMIT ?3",
                )?;
                let bound = segment.max_step_no.map_or(Ok(i64::MAX), i64::try_from)?;
                let step_rows = stmt
                    .query_map(rusqlite::params![segment.branch_id.to_string(), bound, i64::try_from(limit)?], |r| {
                        Ok((
                            (
                                r.get::<_, String>(0)?,
                                r.get::<_, i64>(1)?,
                                r.get::<_, String>(2)?,
                                r.get::<_, String>(3)?,
                                r.get::<_, String>(4)?,
                                r.get::<_, Option<String>>(5)?,
                            ),
                            r.get::<_, i64>(6)?,
                            r.get::<_, String>(7)?,
                            segment.cumulative_step_offset,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                for (row, commit_seq, step_id, offset) in step_rows {
                    let step_no = u64::try_from(row.1.max(0)).unwrap_or(0);
                    collected.push(RecentStepRow { commit_seq, number: offset.saturating_add(step_no), id: step_id, data: row, offset });
                }
            }
            collected.sort_by(|a, b| (b.commit_seq, b.number, &b.id).cmp(&(a.commit_seq, a.number, &a.id)));
            collected.truncate(limit);
            collected
        };
        Ok(rows)
    }

    /// When the subject last finished a thought, and what is known since then.
    /// `None` before its first one, and after it came here from another node:
    /// the time of that commit is not in this ledger.
    pub fn since_last_thought(&self, agent_id: EntityId) -> Result<Option<SinceLastThought>> {
        let last: Option<(String, i64)> = {
            let conn = self.ledger.conn.lock();
            conn.query_row(
                "SELECT c.incarnation, unixepoch(c.created_at) FROM subject_branch_heads h
                 JOIN subject_steps s ON s.step_id=h.committed_step_id
                 JOIN commit_log c ON c.seq=json_extract(s.data,'$.commit_ref.seq')
                 WHERE h.agent_id=?1 AND json_extract(s.data,'$.commit_ref.ledger_id')=?2",
                [agent_id.to_string(), self.ledger.ledger_id().to_string()], |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional()?
        };
        let Some((incarnation, at)) = last else { return Ok(None) };
        let at = chrono::DateTime::from_timestamp(at, 0).context("commit time is out of range")?;
        let last_error = self.recent_runtime_errors(agent_id, 1)?.pop()
            .filter(|error| error.at.as_deref().and_then(utc).is_some_and(|raised| raised >= at))
            .map(|error| error.message);
        Ok(Some(SinceLastThought { at, restarted: incarnation != self.capabilities.incarnation.to_string(), last_error }))
    }

    /// Recent durable `runtime_error` events across the subject's active branch lineage.
    pub fn recent_runtime_errors(&self, agent_id: EntityId, limit: usize) -> Result<Vec<StepRuntimeError>> {
        let limit = limit.clamp(1, 200);
        let conn = self.ledger.conn.lock();
        let head_branch: Option<String> = conn
            .query_row(
                "SELECT branch_id FROM subject_branch_heads WHERE agent_id=?1",
                [agent_id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        let Some(head_branch) = head_branch else {
            return Ok(Vec::new());
        };
        let lineage = crate::subject_branches::branch_lineage(&conn, head_branch.parse()?)?;
        let mut out = Vec::new();
        for segment in lineage.iter().rev() {
            if out.len() >= limit {
                break;
            }
            let remaining = (limit - out.len()) as i64;
            let mut stmt = conn.prepare_cached(
                "SELECT event_id, data, created_at FROM session_events \
                 WHERE session_id=?1 AND event_type='runtime_error' \
                 ORDER BY seq DESC, rowid DESC LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(rusqlite::params![segment.branch_id.to_string(), remaining], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (event_id, data, created_at) in rows {
                out.push(parse_runtime_error(event_id, &data, &created_at));
            }
        }
        Ok(out)
    }

    fn build_step_inspect(
        &self,
        agent_id: EntityId,
        row: (String, i64, String, String, String, Option<String>),
        cumulative_offset: u64,
    ) -> Result<StepInspect> {
        let (branch_id, raw_step_no, state, data, created_at_raw, commit_at_raw) = row;
        let step: shenko_types::subject::SubjectStep = serde_json::from_str(&data)?;
        let step_no = u64::try_from(raw_step_no.max(0)).unwrap_or(step.step_no);
        let cumulative_step_no = cumulative_offset.saturating_add(step_no);
        let created_at = utc_timestamp(&created_at_raw)?;
        let committed_at = if state == "committed" {
            commit_at_raw
                .as_deref()
                .map(utc_timestamp)
                .transpose()?
        } else {
            None
        };

        // 1. Model outcome -> stop_reason, usage, verbatim reasoning (separate from prose).
        const MAX_STEP_OUTCOME_INSPECT_BYTES: u64 = 4 * 1024 * 1024;
        let mut outcome_oversized = step
            .model_outcome_ref
            .as_ref()
            .is_some_and(|reference| reference.bytes > MAX_STEP_OUTCOME_INSPECT_BYTES);
        let decoded_outcome = match step.model_outcome_ref.as_ref() {
            Some(reference) if !outcome_oversized => {
                match self.cas.read_object(&reference.digest) {
                    Ok(bytes) if bytes.len() as u64 > MAX_STEP_OUTCOME_INSPECT_BYTES => {
                        outcome_oversized = true;
                        None
                    }
                    Ok(bytes)
                        if bytes.len() as u64 == reference.bytes
                            && Digest::blake3(&bytes) == reference.digest =>
                    {
                        serde_json::from_slice::<shenko_types::subject::SubjectModelOutcome>(&bytes)
                            .ok()
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let (
            stop_reason,
            usage,
            reasoning,
            reasoning_bytes,
            reasoning_source,
            reasoning_status,
            reasoning_only,
            tool_calls,
            model,
        ) = match decoded_outcome {
            Some(outcome) => {
                let obs = outcome.inspect_reasoning();
                let reasoning_status = obs.status();
                let reasoning_only = obs.text.is_some() && outcome.chat_reasoning_only();
                #[derive(Deserialize)]
                struct ModelName {
                    model: String,
                }
                let model = outcome.raw_response.lines().find_map(|line| {
                    let raw = line.strip_prefix("data:").unwrap_or(line).trim();
                    serde_json::from_str::<ModelName>(raw).ok().map(|v| v.model)
                });
                (
                    Some(outcome.stop_reason),
                    outcome.usage,
                    obs.text,
                    obs.bytes,
                    obs.source,
                    reasoning_status,
                    reasoning_only,
                    outcome.tool_calls,
                    model,
                )
            }
            None => (
                None,
                None,
                None,
                0,
                shenko_types::subject::ReasoningSource::None,
                if outcome_oversized {
                    shenko_types::subject::ReasoningStatus::OutcomeOversized
                } else {
                    shenko_types::subject::ReasoningStatus::OutcomeMissing
                },
                false,
                Vec::new(),
                None,
            ),
        };

        // 2. Decision or model_result -> visible output & structured controls.
        let (visible_output, controls) = if let Some(decision_ref) = step.decision_ref.as_ref()
            && let Some(bytes) = self.read_cas_verified(decision_ref, 2 * 1024 * 1024)
            && let Ok(decision) = serde_json::from_slice::<StepDecision>(&bytes)
        {
            let controls = decision
                .output
                .controls
                .iter()
                .filter_map(|c| serde_json::to_value(c).ok())
                .collect::<Vec<_>>();
            (Some(decision.output.text), controls)
        } else if let Some(result_ref) = step.model_result_ref.as_ref()
            && let Some(bytes) = self.read_cas_verified(result_ref, 2 * 1024 * 1024)
            && let Ok(text) = String::from_utf8(bytes)
        {
            (Some(text), Vec::new())
        } else {
            (None, Vec::new())
        };

        // 3. Frozen S0 input -> external perturbations & system-injected prompts.
        let input_plan_pruned = self.input_plan_pruned(&step)?;
        let (inputs, system_prompts) = match step.input_plan_ref.as_ref().filter(|_| !input_plan_pruned) {
            Some(reference) => {
                let bytes = self.obligation_object_bytes(reference)?;
                extract_step_s0_facts(serde_json::from_slice(&bytes)?)?
            }
            None => Default::default(),
        };

        // 4. Runtime errors tied to this branch and step_no.
        let runtime_errors = {
            let conn = self.ledger.conn.lock();
            let mut stmt = conn.prepare_cached(
                "SELECT event_id, data, created_at FROM session_events \
                 WHERE session_id=?1 AND event_type='runtime_error' \
                   AND json_extract(data,'$.step_no')=?2 \
                 ORDER BY seq ASC, rowid ASC LIMIT 32",
            )?;
            let rows = stmt
                .query_map(rusqlite::params![&branch_id, step_no as i64], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter()
                .map(|(event_id, data, created)| parse_runtime_error(event_id, &data, &created))
                .collect()
        };

        Ok(StepInspect {
            input_plan_pruned,
            origin: self.step_output_origin(agent_id, &step)?,
            step_id: step.step_id.to_string(),
            branch_id,
            step_no,
            cumulative_step_no,
            state,
            stop_reason,
            has_reasoning: reasoning.is_some(),
            reasoning,
            reasoning_bytes,
            reasoning_source,
            reasoning_status,
            visible_output: if reasoning_only { Some(String::new()) } else { visible_output },
            usage,
            tool_calls,
            model,
            outcome_oversized,
            inputs,
            system_prompts,
            controls,
            runtime_errors,
            created_at,
            committed_at,
        })
    }

    fn read_cas_verified(&self, object: &ObjectRef, max_bytes: u64) -> Option<Vec<u8>> {
        if object.bytes > max_bytes {
            return None;
        }
        let bytes = self.cas.read_object(&object.digest).ok()?;
        if bytes.len() as u64 == object.bytes && Digest::blake3(&bytes) == object.digest {
            Some(bytes)
        } else {
            None
        }
    }

    fn trajectory_operation(&self, operation: OperationRecord) -> TrajectoryOperation {
        let attempts = self.external_operation_attempts(operation.operation_id).unwrap_or_default();
        let (record, record_status, observed_at) = self.sealed_record(&operation, attempts.last());
        TrajectoryOperation {
            operation_id: operation.operation_id.to_string(),
            operation_name: operation.operation_name.clone(),
            logical_key: operation.logical_key.clone(),
            state: serde_json::to_value(operation.state).unwrap_or(Value::Null),
            outcome: serde_json::to_value(operation.outcome).unwrap_or(Value::Null),
            attempts: attempts.len(),
            record,
            record_status,
            observed_at,
        }
    }

    fn sealed_record(
        &self,
        operation: &OperationRecord,
        attempt: Option<&shenko_types::operation::AttemptRecord>,
    ) -> (Option<Value>, String, Option<String>) {
        use shenko_types::operation::OperationState;
        if operation.state != OperationState::Resolved {
            return (None, "unsettled".into(), None);
        }
        let Some(receipt_id) = attempt.and_then(|a| a.final_receipt_id) else {
            return (None, "no_receipt".into(), None);
        };
        let evidence = match self.external_evidence(receipt_id) {
            Ok(evidence) => evidence,
            Err(error) => return (None, format!("unreadable:{error}"), None),
        };
        let observed_at = evidence.observed_at.map(|at| at.to_rfc3339());
        let Some(normalized) = evidence.normalized_ref else {
            return (None, "no_normalized".into(), observed_at);
        };
        if normalized.bytes > TRAJECTORY_RECORD_LIMIT {
            return (None, format!("too_large:{}", normalized.bytes), observed_at);
        }
        match self.cas.read_object(&normalized.digest) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(value) => (Some(value), "sealed".into(), observed_at),
                Err(_) => (None, "not_json".into(), observed_at),
            },
            Err(error) => (None, format!("unreadable:{error}"), observed_at),
        }
    }
}

fn parse_runtime_error(event_id: String, data: &str, created_at: &str) -> StepRuntimeError {
    if let Ok(value) = serde_json::from_str::<Value>(data) {
        let at = value
            .get("occurred_at")
            .and_then(Value::as_str)
            .and_then(|ts| utc_timestamp(ts).ok())
            .or_else(|| utc_timestamp(created_at).ok());
        let kind = value.get("kind").and_then(Value::as_str).map(str::to_owned);
        let source_module = value.get("source_module").and_then(Value::as_str).map(str::to_owned);
        let step_no = value.get("step_no").and_then(Value::as_u64);
        let task_id = value.get("task_id").and_then(Value::as_str).map(str::to_owned);
        let message = value
            .get("message")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .unwrap_or_else(|| truncate_chars(data, 400));
        let extra = value.get("extra").cloned().filter(|v| !v.is_null());
        StepRuntimeError {
            event_id,
            at,
            kind,
            source_module,
            step_no,
            task_id,
            message,
            extra,
        }
    } else {
        StepRuntimeError {
            event_id,
            at: utc_timestamp(created_at).ok(),
            kind: None,
            source_module: None,
            step_no: None,
            task_id: None,
            message: truncate_chars(data, 400),
            extra: None,
        }
    }
}

mod historical_prompt;

fn append_prompt_sections(output: &mut Vec<StepSystemPrompt>, kind: &str, label: &str, text: &str, source: Option<&Value>) {
    use shenko_types::subject::SystemPromptSection;
    let sections = source.and_then(|s| serde_json::from_value::<Vec<SystemPromptSection>>(s.clone()).ok());
    let Some(sections) = sections.filter(|sections| SystemPromptSection::covers(sections, text)) else {
        output.push(StepSystemPrompt { kind: kind.into(), label: label.into(), text: text.into(), inserted_by: None, reason: None });
        return;
    };
    let mut start = 0;
    for section in sections {
        output.push(StepSystemPrompt { kind: kind.into(), label: section.label, inserted_by: Some(section.source),
            text: text[start..section.end_byte].into(), reason: None });
        start = section.end_byte;
    }
}

// 只解码 Inspect 展示的消息。图片和长历史留在已核验的原件里。
#[derive(Deserialize)]
struct InspectInput<'a> {
    #[serde(default)] schema_version: u32,
    #[serde(default)] identity_provider_revision: String,
    #[serde(default)] identity: Option<shenko_types::identity::IdentityProfile>,
    #[serde(default)] obligations: Vec<shenko_types::subject::PendingObligation>,
    #[serde(default)] events: Vec<Value>,
    #[serde(default, borrow)] payload: InspectPayload<'a>,
    #[serde(default)] context: InspectContext,
    #[serde(default)] semantic_wait: Option<Value>,
    #[serde(default)] contributions: Vec<Value>,
}

#[derive(Default, Deserialize)]
struct InspectPayload<'a> {
    #[serde(default)] system_prompt: String,
    #[serde(default, borrow)] messages: Vec<&'a serde_json::value::RawValue>,
}

#[derive(Default, Deserialize)]
struct InspectContext { payload_layout: Option<Value> }

impl InspectPayload<'_> {
    fn message(&self, index: u64) -> Result<Option<Value>> {
        let raw = usize::try_from(index).ok().and_then(|index| self.messages.get(index));
        Ok(raw.map(|raw| serde_json::from_str(raw.get())).transpose()?)
    }
}

/// Bound for the model-visible text shown in Inspect. Larger bodies remain
/// available through the bounded raw payload and the sealed request itself.
const INSPECT_MODEL_TEXT_MAX_CHARS: usize = 8192;

/// The `[event <id>]` marker each staged input carries. The marker is not
/// necessarily at byte zero: staged projections may lead with a time or
/// source label, so scan bracket groups from the start of the text. Returns
/// the parsed id and the byte offset just past the marker's closing `]`.
fn model_message_event_marker(text: &str) -> Option<(EntityId, usize)> {
    let bytes = text.as_bytes();
    let mut start = 0;
    while bytes.get(start) == Some(&b'[') {
        let end = text[start + 1..].find(']')? + start + 1;
        let group = &text[start + 1..end];
        if let Some(id) = group.strip_prefix("event ").and_then(|id| id.parse::<EntityId>().ok()) {
            return Some((id, end + 1));
        }
        start = end + 1;
        while bytes.get(start) == Some(&b' ') {
            start += 1;
        }
    }
    None
}

/// Streaming-only user message decoder for S0 inspection: reads `role` and text
/// content/parts while letting serde skip inline image byte arrays / media
/// payloads (`IgnoredAny`) without building a `serde_json::Value` DOM or
/// buffering untagged variants.
#[derive(serde::Deserialize)]
struct InspectUserMessage {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    parts: Option<InspectTextParts>,
    #[serde(default)]
    content: Option<InspectTextParts>,
}

struct InspectTextParts(Vec<String>);

#[derive(serde::Deserialize)]
struct InspectContentPart {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(default)]
    text: Option<String>,
}

impl<'de> serde::Deserialize<'de> for InspectTextParts {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        struct Visitor;
        impl<'de> serde::de::Visitor<'de> for Visitor {
            type Value = InspectTextParts;

            fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("a message text string or array of content parts")
            }

            fn visit_str<E>(self, value: &str) -> std::result::Result<Self::Value, E> {
                Ok(InspectTextParts(if value.is_empty() {
                    Vec::new()
                } else {
                    vec![value.to_owned()]
                }))
            }

            fn visit_string<E>(self, value: String) -> std::result::Result<Self::Value, E> {
                Ok(InspectTextParts(if value.is_empty() {
                    Vec::new()
                } else {
                    vec![value]
                }))
            }

            fn visit_seq<A>(self, mut seq: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::SeqAccess<'de>,
            {
                let mut texts = Vec::new();
                while let Some(part) = seq.next_element::<InspectContentPart>()? {
                    if part.kind.as_deref().is_none_or(|kind| kind == "text")
                        && let Some(text) = part.text
                    {
                        texts.push(text);
                    }
                }
                Ok(InspectTextParts(texts))
            }

            fn visit_map<A>(self, mut map: A) -> std::result::Result<Self::Value, A::Error>
            where
                A: serde::de::MapAccess<'de>,
            {
                while map
                    .next_entry::<serde::de::IgnoredAny, serde::de::IgnoredAny>()?
                    .is_some()
                {}
                Ok(InspectTextParts(Vec::new()))
            }

            fn visit_unit<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(InspectTextParts(Vec::new()))
            }

            fn visit_none<E>(self) -> std::result::Result<Self::Value, E> {
                Ok(InspectTextParts(Vec::new()))
            }
        }
        deserializer.deserialize_any(Visitor)
    }
}

fn model_message_text(message: InspectUserMessage) -> Option<String> {
    let parts = message.parts.or(message.content)?.0;
    let text = parts.join("\n");
    (!text.is_empty()).then_some(text)
}

/// Map each fresh input's inbox event id to the exact user message text the
/// sealed S0 request carries for it. Later messages win: a deferred input
/// repeated in history is represented by its fresh occurrence.
fn model_input_texts(
    messages: &[&serde_json::value::RawValue],
    expected_event_ids: &[String],
) -> std::collections::HashMap<EntityId, String> {
    let mut texts = std::collections::HashMap::new();
    if expected_event_ids.is_empty() {
        return texts;
    }
    for raw in messages {
        let source = raw.get();
        // Skip historical/assistant messages and unrelated turns before parsing:
        // only fresh events in this step's `events` list can match.
        if (!source.contains("\"role\":\"user\"") && !source.contains("\"role\": \"user\""))
            || !source.contains("[event ")
            || !expected_event_ids.iter().any(|id| source.contains(id.as_str()))
        {
            continue;
        }
        let Ok(message) = serde_json::from_str::<InspectUserMessage>(source) else { continue };
        if message.role.as_deref() != Some("user") {
            continue;
        }
        let Some(text) = model_message_text(message) else { continue };
        let Some((event_id, _)) = model_message_event_marker(&text) else { continue };
        texts.insert(event_id, text);
    }
    texts
}

/// Speaker and audience labels the raw event's classified channel envelope
/// states. Payloads that are not an envelope (web input, older records) yield
/// `None` instead of guessed attribution.
fn input_actor(event: &Value) -> Option<StepInputActor> {
    let payload = event.get("payload")?;
    let envelope: shenko_types::channel::ChannelEnvelope = match payload {
        Value::String(raw) => serde_json::from_str(raw).ok()?,
        other => serde_json::from_value(other.clone()).ok()?,
    };
    let non_empty = |value: Option<&str>| {
        value.map(str::trim).filter(|text| !text.is_empty()).map(str::to_owned)
    };
    let display_name = non_empty(envelope.actor.display_name.as_deref());
    let group_alias = non_empty(envelope.actor.alias.as_deref());
    let platform_id = non_empty(Some(envelope.actor.platform_id.as_str()));
    let group_name = envelope.reply_target.as_ref().and_then(|target| {
        let label = target.label.trim();
        if let Some(name) = label.strip_prefix("群「").and_then(|rest| rest.strip_suffix('」')) {
            return non_empty(Some(name));
        }
        // Unresolved channel placeholder labels ("群 <id>", "单聊 <id>", "话题 <id>",
        // "频道 <id>", "会话 <id>", or bare target.id) are not real group names;
        // omit the actor badge and keep the sealed model_text verbatim.
        let target_id = target.id.trim();
        if label.is_empty()
            || (!target_id.is_empty() && label == target_id)
            || label.starts_with("群 ")
            || label.starts_with("单聊 ")
            || label.starts_with("话题 ")
            || label.starts_with("频道 ")
            || label.starts_with("会话 ")
        {
            return None;
        }
        (target.kind == "group").then(|| non_empty(Some(label))).flatten()
    });
    (display_name.is_some() || group_alias.is_some() || group_name.is_some() || platform_id.is_some())
        .then_some(StepInputActor { display_name, group_alias, group_name, platform_id })
}

fn extract_step_s0_facts(frozen: InspectInput<'_>) -> Result<(Vec<StepPerturbation>, Vec<StepSystemPrompt>)> {
    let expected_ids: Vec<String> = frozen
        .events
        .iter()
        .filter_map(|event| event.get("event_id").and_then(Value::as_str))
        .filter(|id| !id.is_empty())
        .map(str::to_owned)
        .collect();
    let model_texts = model_input_texts(&frozen.payload.messages, &expected_ids);
    let mut inputs = Vec::new();
    for event in &frozen.events {
            let event_id = event
                .get("event_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let kind = event
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let source = event
                .get("source")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            let message_time = <shenko_types::inbox::InboxEvent as serde::Deserialize>::deserialize(event)
                .ok().and_then(|e| e.message_time());
            let timestamp = message_time.map(|(_, at)| at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true))
                .or_else(|| event
                .get("created_at")
                .or_else(|| event.get("timestamp"))
                .and_then(Value::as_str)
                .map(str::to_owned));
            // Extract human-readable preview from either JSON object or JSON string payload.
            let payload_val = event.get("payload");
            let (preview, raw) = match payload_val {
                Some(Value::String(payload_str)) => {
                    if let Ok(parsed) = serde_json::from_str::<Value>(payload_str) {
                        let text = parsed
                            .pointer("/content/text")
                            .and_then(Value::as_str)
                            .or_else(|| parsed.get("content").and_then(Value::as_str))
                            .or_else(|| parsed.get("message").and_then(Value::as_str))
                            .or_else(|| parsed.get("text").and_then(Value::as_str))
                            .or_else(|| parsed.get("reason").and_then(Value::as_str));
                        let preview = match text {
                            Some(t) if !t.trim().is_empty() => truncate_chars(t, 280),
                            _ => compact_json_preview(&parsed, 280)
                                .unwrap_or_else(|| truncate_chars(payload_str, 280)),
                        };
                        let bounded_raw = (payload_str.len() <= 8192).then_some(parsed);
                        (preview, bounded_raw)
                    } else {
                        (truncate_chars(payload_str, 280), None)
                    }
                }
                Some(parsed) => {
                    let text = parsed
                        .pointer("/content/text")
                        .and_then(Value::as_str)
                        .or_else(|| parsed.get("content").and_then(Value::as_str))
                        .or_else(|| parsed.get("message").and_then(Value::as_str))
                        .or_else(|| parsed.get("text").and_then(Value::as_str))
                        .or_else(|| parsed.get("reason").and_then(Value::as_str));
                    let serialized = serde_json::to_string(parsed).unwrap_or_default();
                    let preview = match text {
                        Some(t) if !t.trim().is_empty() => truncate_chars(t, 280),
                        _ => compact_json_preview(parsed, 280)
                            .unwrap_or_else(|| truncate_chars(&serialized, 280)),
                    };
                    let bounded_raw = (serialized.len() <= 8192).then(|| parsed.clone());
                    (preview, bounded_raw)
                }
                None => (String::new(), None),
            };
            let model_text = event_id
                .parse::<EntityId>()
                .ok()
                .and_then(|id| model_texts.get(&id))
                .map(|text| truncate_chars(text, INSPECT_MODEL_TEXT_MAX_CHARS));
            let actor = input_actor(event);
            inputs.push(StepPerturbation {
                event_id,
                kind,
                source,
                timestamp,
                label: message_time.map(|(label, _)| label),
                preview,
                model_text,
                actor,
                raw,
            });
        }

    let mut system_prompts = Vec::new();
    let sys = &frozen.payload.system_prompt;
    if !sys.is_empty() {
        let sections = frozen.context.payload_layout.as_ref().and_then(|layout| layout.get("system_sections"));
        if sections.is_none() && (1..=16).contains(&frozen.schema_version) {
            system_prompts = historical_prompt::sections(&frozen, &inputs);
        } else {
            append_prompt_sections(&mut system_prompts, "system_prompt", "系统提示", sys, sections);
        }
    }
    // A selected chat message or a correction is not the runtime's own turn boundary.
    if let Some(layout) = &frozen.context.payload_layout
        && let Some(history) = layout.get("history_message_count").and_then(Value::as_u64)
    {
        let idle = layout.get("idle_message_count").and_then(Value::as_u64).unwrap_or(0);
        let contributions = layout.get("contribution_message_count").and_then(Value::as_u64).unwrap_or(0);
        let sections = layout.get("step_context_sections").filter(|value| value.as_array().is_some_and(|array| !array.is_empty()));
        if let Some(sections) = sections
            && let Some(index) = history.checked_add(idle)
            && let Some(msg) = frozen.payload.message(index)?
            && msg["role"] == "user"
            && let Some(text) = msg.pointer("/parts/0/text").and_then(Value::as_str)
        {
            append_prompt_sections(&mut system_prompts, "step_context", "本轮运行记录", text, Some(sections));
        }
        let section = if idle == 1 {
            Some((history, "空闲续推", "shenko-subject · idle_perception"))
        } else if layout.get("fresh_turn_boundary") == Some(&Value::Bool(true)) {
            history.checked_add(u64::from(sections.is_some())).and_then(|i| i.checked_add(contributions)).map(|idx| (idx, "本轮结束边界", "shenko-subject · context_projection"))
        } else { None };
        if let Some((index, label, source)) = section
            && let Some(msg) = frozen.payload.message(index)?
            && msg.get("role").and_then(Value::as_str) == Some("user")
            && let Some(parts) = msg.get("parts").and_then(Value::as_array)
        {
            let text = parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join("\n");
            if !text.is_empty() {
                system_prompts.push(StepSystemPrompt { kind: "step_context".into(), label: label.into(),
                    text, inserted_by: Some(source.into()), reason: None });
            }
        }
    }
    if let Some(wait) = &frozen.semantic_wait
        && let Ok(pretty) = serde_json::to_string_pretty(wait)
    {
        system_prompts.push(StepSystemPrompt {
            kind: "semantic_wait".into(),
            label: "Semantic Wait".into(),
            text: pretty,
            inserted_by: Some("Store · semantic_wait".into()), reason: None,
        });
    }
    for (idx, contrib) in frozen.contributions.iter().enumerate() {
            let source = contrib.pointer("/source/plugin_id").and_then(Value::as_str)
                .zip(contrib.pointer("/source/plugin_version").and_then(Value::as_str))
                .map(|(id, version)| format!("{id}@{version}"))
                .or_else(|| contrib.get("producer").and_then(Value::as_str).map(str::to_owned));
            let label = contrib.get("key").and_then(Value::as_str).map(str::to_owned)
                .unwrap_or_else(|| format!("Contribution #{}", idx + 1));
            let text = contrib
                .get("text")
                .or_else(|| contrib.get("content"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| serde_json::to_string_pretty(contrib).unwrap_or_default());
            if !text.trim().is_empty() {
                system_prompts.push(StepSystemPrompt {
                    kind: "contribution".into(),
                    label,
                    text, inserted_by: source,
                    reason: contrib.get("reason").and_then(Value::as_str).map(str::to_owned),
                });
            }
    }
    Ok((inputs, system_prompts))
}

/// 渠道原消息中的顺序。UI 只接收已封存对象的引用，定位器由渠道插件持有。
#[derive(Debug, Clone, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ConversationPart {
    Text { text: String },
    Attachment { id: String, file: crate::web_attachment::WebAttachment },
    Unavailable {
        id: String,
        name: String,
        /// The object is recorded but its bytes are absent. They can return
        /// without a ledger change.
        #[serde(skip)]
        bytes_absent: bool,
    },
}

/// Accepted provider message ids by receipt digest. A receipt never changes,
/// so one read is enough. Bounded: when full it starts over.
static RECEIPT_MESSAGE_IDS: std::sync::LazyLock<
    parking_lot::Mutex<std::collections::HashMap<Digest, Option<String>>>,
> = std::sync::LazyLock::new(Default::default);
const RECEIPT_MESSAGE_IDS_CAPACITY: usize = 4096;

/// An uncertain receipt can carry an id for reconciliation. It cannot prove
/// that a matching inbound message is our echo, so only an accepted one counts.
fn accepted_message_id(store: &Store, receipt: &Digest) -> Result<Option<String>> {
    if let Some(known) = RECEIPT_MESSAGE_IDS.lock().get(receipt) {
        return Ok(known.clone());
    }
    let bytes = store.cas.read_object(receipt)?;
    let answer = serde_json::from_slice::<shenko_types::channel::ChannelReceipt>(&bytes)?;
    let message_id = answer.accepted.then_some(answer.provider_message_id).flatten();
    let mut known = RECEIPT_MESSAGE_IDS.lock();
    if known.len() >= RECEIPT_MESSAGE_IDS_CAPACITY {
        known.clear();
    }
    known.insert(receipt.clone(), message_id.clone());
    Ok(message_id)
}

fn conversation_parts(store: &Store, envelope: &shenko_types::channel::ChannelEnvelope) -> Vec<ConversationPart> {
    use shenko_types::channel::ChannelAttachment;
    if envelope.attachments.is_empty() && envelope.content.segments.iter().all(|part| part.attachment_id.is_none()) {
        return Vec::new();
    }
    let attachment_part = |id: &str, attachment: Option<&ChannelAttachment>| {
        let name = attachment.and_then(|item| item.name.as_deref()).filter(|name| !name.is_empty()).unwrap_or(id).to_owned();
        match attachment.and_then(|item| item.object.as_ref()) {
            Some(object) => {
                let mut media_type = crate::web_attachment::normalise_media_type(Some(&object.media_type));
                if media_type == "application/octet-stream" {
                    match store.cas.read_prefix(&object.digest, 32) {
                        Ok(bytes) => {
                            media_type = crate::web_attachment::raster_media_type(&bytes).map(str::to_owned)
                                .unwrap_or_else(|| crate::web_attachment::normalise_media_type(attachment.and_then(|a| a.mime.as_deref())));
                        }
                        Err(_) => return ConversationPart::Unavailable { id: id.to_owned(), name, bytes_absent: true },
                    }
                }
                ConversationPart::Attachment { id: id.to_owned(), file: crate::web_attachment::WebAttachment {
                    digest: object.digest.clone(), bytes: object.bytes, name, media_type,
                } }
            }
            None => ConversationPart::Unavailable { id: id.to_owned(), name, bytes_absent: false },
        }
    };
    let mut parts = Vec::new();
    let mut referenced = std::collections::HashSet::new();
    for segment in &envelope.content.segments {
        // These only describe the message; its text already shows the mention.
        if matches!(segment.kind.as_str(), "mention" | "quote_reference") {
            continue;
        }
        if let Some(id) = segment.attachment_id.as_deref() {
            referenced.insert(id);
            parts.push(attachment_part(id, envelope.attachments.iter().find(|item| item.attachment_id == id)));
        } else if let Some(text) = segment.text.as_ref().filter(|text| !text.is_empty()) {
            let text = if segment.kind == "quote" { format!("引用「{text}」") } else { text.clone() };
            parts.push(ConversationPart::Text { text });
        }
    }
    if envelope.content.segments.is_empty() && !envelope.content.text.is_empty() {
        parts.push(ConversationPart::Text { text: envelope.content.text.clone() });
    }
    for item in &envelope.attachments {
        if !referenced.contains(item.attachment_id.as_str()) {
            parts.push(attachment_part(&item.attachment_id, Some(item)));
        }
    }
    parts
}

/// One message of a channel conversation, from the subject's own records:
/// an inbound event whose payload is a classified [`ChannelEnvelope`], or a
/// committed publication the subject addressed to that audience. Threads are
/// keyed by channel, account, tenant and reply audience, the same identity a
/// publication target carries, so both directions meet in one thread.
///
/// Every channel plugin reaches this view the same way: an IM platform, a
/// relay to another Shenko on the local network or an embodied robot's
/// channel is one more provider, not a special case.
///
/// [`ChannelEnvelope`]: shenko_types::channel::ChannelEnvelope
#[derive(Debug, Clone, Serialize)]
pub struct ConversationMessage {
    pub thread_key: String,
    pub audience_id: String,
    /// The plugin's human label for the audience, when it gave one.
    pub thread_label: Option<String>,
    pub thread_kind: String,
    /// How many counterparts the audience reaches, as the plugin stated it.
    pub thread_shape: Option<shenko_types::channel::AudienceShape>,
    pub channel: String,
    /// `inbound` from an observed counterpart, `own` for observed account
    /// origin, `unknown` when attribution was not recorded, and `outbound`
    /// for the subject's publication. Account origin does not name a client.
    pub direction: &'static str,
    pub message_id: String,
    pub sender_id: Option<String>,
    pub sender_name: Option<String>,
    /// The sender holds an owner-set administrative grant on this channel.
    pub sender_admin: bool,
    pub text: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parts: Vec<ConversationPart>,
    /// When the platform says an inbound line happened; for a publication,
    /// the receipt observation, recorded task creation, or deciding step time.
    pub at: Option<String>,
    /// The publication ledger's actual state for outbound messages.
    pub state: Option<String>,
    /// Order in which this row's label was observed: `0` for the most
    /// recently arrived row, larger for older arrivals, `None` for an
    /// outbound publication that carries no inbound label. Thread titles pick
    /// by this order so a delayed message with an older event time cannot
    /// title a thread with a name an earlier arrival already superseded.
    pub arrival_rank: Option<i64>,
}

/// A publication with the facts the conversation view needs.
struct PublicationRow {
    intent_id: String,
    payload: String,
    state: String,
    recorded_at: Option<String>,
    receipt: Option<String>,
}

impl Store {
    /// The subject's recent channel conversation messages, oldest first.
    ///
    /// Publications keep their most recent `limit` rows. Original inputs are
    /// scanned newest first until `limit` unique, classified messages with a
    /// reply audience have been admitted, or the history is exhausted. An
    /// own-account line that echoes a publication in that window is omitted
    /// only when its provider and exact reply audience also match.
    pub fn channel_conversation_messages(
        &self,
        agent_id: EntityId,
        limit: usize,
    ) -> Result<Vec<ConversationMessage>> {
        use chrono::SecondsFormat;
        use shenko_types::channel::ChannelEnvelope;
        use shenko_types::evidence::EvidenceReceipt;
        let limit = limit.clamp(1, 2000);
        let agent_key = agent_id.to_string();
        let publications = {
            let conn = self.ledger.conn.lock();
            let mut stmt = conn.prepare(
                "SELECT i.intent_id, i.payload, i.state, COALESCE(t.created_at, s.created_at), \
                   (SELECT e.data FROM evidence_receipts e WHERE e.operation_id = i.intent_id \
                    ORDER BY e.updated_commit_seq DESC, e.receipt_id DESC LIMIT 1) \
                 FROM subject_intents i LEFT JOIN subject_steps s ON s.step_id = i.step_id \
                 LEFT JOIN tasks t ON t.task_id = i.intent_id AND json_extract(t.data,'$.agent_id') = i.agent_id \
                 WHERE i.agent_id = ?1 AND i.kind = 'publication' \
                 ORDER BY i.created_seq DESC, i.intent_id DESC LIMIT ?2",
            )?;
            let rows = stmt.query_map(rusqlite::params![agent_key, limit as i64], |r| {
                Ok(PublicationRow {
                    intent_id: r.get(0)?,
                    payload: r.get(1)?,
                    state: r.get(2)?,
                    recorded_at: r.get(3)?,
                    receipt: r.get(4)?,
                })
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut out = Vec::new();
        // 平台的 ID 和账号都可以含分隔符，以结构化元组作为可逆的键。
        let thread_key = |channel: &str, account: &str, tenant: Option<&str>, kind: &str, id: &str| {
            serde_json::to_string(&(channel, account, tenant, kind, id))
        };
        let mut published_targets = std::collections::HashSet::new();
        for row in publications {
            let publication: shenko_types::subject::PublicationIntent =
                serde_json::from_str(&row.payload)?;
            let evidence = row
                .receipt
                .as_deref()
                .map(serde_json::from_str::<EvidenceReceipt>)
                .transpose()?;
            // Recovery observations are also evidence, but their raw object
            // is not a provider answer. Decode only the declared channel
            // receipt schema, and propagate failures of that actual decoder.
            let provider_id = match evidence.as_ref().filter(|evidence| {
                evidence.producer_schema_version.as_deref() == Some("channel_receipt")
            }) {
                Some(evidence) => accepted_message_id(self, &evidence.raw_ref.digest)?,
                None => None,
            };
            let at = match evidence.and_then(|evidence| evidence.observed_at) {
                Some(at) => Some(at.to_rfc3339_opts(SecondsFormat::Nanos, true)),
                None => row.recorded_at.as_deref().map(utc_timestamp).transpose()?,
            };
            let target = &publication.target;
            let key = thread_key(&target.channel, &target.account, target.tenant.as_deref(), &target.kind, &target.id)?;
            if let Some(provider_id) = provider_id { published_targets.insert((provider_id, key.clone())); }
            out.push(ConversationMessage {
                thread_key: key,
                audience_id: target.id.clone(),
                thread_label: None,
                thread_kind: target.kind.clone(),
                thread_shape: None,
                channel: target.channel.clone(),
                direction: "outbound",
                message_id: row.intent_id,
                sender_id: None,
                sender_name: None,
                sender_admin: false,
                text: match &target.image {
                    Some(image) => format!("{}\n[图片 {image}]", publication.content).trim_start().to_owned(),
                    None => publication.content.clone(),
                },
                parts: Vec::new(),
                at,
                state: Some(row.state),
                arrival_rank: None,
            });
        }
        // 收件原件在 S0 之前就对会话可见。旧库可能只保留 raw session 中的暂存副本。
        // 合并时只排序行坐标，按各自持久归属读取正文；两个表的 rowid 不能互相比较。
        let conn = self.ledger.conn.lock();
        // Both are read from the newest arrival back and end with the page: a
        // subject's whole past does not fit in the page cache.
        let mut admitted_times = conn.prepare_cached(
            "SELECT julianday(created_at), rowid FROM inbox_events INDEXED BY inbox_conversation_time
             WHERE agent_id=?1 AND CASE WHEN json_valid(data) THEN json_type(data,'$.payload.reply_target') END='object'
               AND kind IN ('message','media_priority')
             ORDER BY julianday(created_at) DESC, rowid DESC")?;
        let mut staged_times = conn.prepare_cached(
            "SELECT julianday(e.created_at), e.rowid FROM session_events e INDEXED BY session_conversation_time
             WHERE e.event_type='user'
               AND CASE WHEN json_valid(e.data) THEN json_type(e.data,'$.inbox_event.payload.reply_target') END='object'
               AND EXISTS (SELECT 1 FROM raw_sessions r WHERE r.session_id=e.session_id AND r.agent_id=?1)
               AND json_extract(e.data,'$.inbox_event.kind') IN ('message','media_priority')
             ORDER BY julianday(e.created_at) DESC, e.rowid DESC")?;
        type Arrival = (Option<f64>, i64);
        let arrival = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Arrival> { Ok((row.get(0)?, row.get(1)?)) };
        let mut admitted_times = admitted_times.query_map([agent_key.as_str()], arrival)?;
        let mut staged_times = staged_times.query_map([agent_key.as_str()], arrival)?;
        let mut admitted = conn.prepare_cached("SELECT event_id, json_extract(data,'$.payload') FROM inbox_events WHERE rowid=?1 AND agent_id=?2")?;
        // Nearly every raw copy has its original. Looking for that only here
        // keeps the walk from running on to the next copy without one.
        let mut staged = conn.prepare_cached(
            "SELECT json_extract(e.data,'$.inbox_event.event_id'), json_extract(e.data,'$.inbox_event.payload')
             FROM session_events e WHERE e.rowid=?1 AND NOT EXISTS (SELECT 1 FROM inbox_events i WHERE i.agent_id=?2
               AND i.event_id=json_extract(e.data,'$.inbox_event.event_id')
               AND CASE WHEN json_valid(i.data) THEN json_type(i.data,'$.payload.reply_target') END='object')")?;
        let (mut next_admitted, mut next_staged) = (admitted_times.next().transpose()?, staged_times.next().transpose()?);
        let mut seen = std::collections::HashSet::new();
        let mut arrival_index = 0i64;
        while seen.len() < limit {
            // Of two that arrived together the original comes first.
            let original = match (&next_admitted, &next_staged) {
                (None, None) => break,
                (Some((admitted, _)), Some((staged, _))) => admitted >= staged,
                (admitted, _) => admitted.is_some(),
            };
            let next = if original {
                std::mem::replace(&mut next_admitted, admitted_times.next().transpose()?)
            } else { std::mem::replace(&mut next_staged, staged_times.next().transpose()?) };
            let Some((_, pos)) = next else { break };
            let source = if original { &mut admitted } else { &mut staged };
            let found: Option<(Option<String>, String)> =
                source.query_row(rusqlite::params![pos, agent_key], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
            let Some((Some(event_id), payload)) = found else { continue; };
            if seen.contains(&event_id) { continue; }
            // Only classified envelopes carry a reply audience; other inputs
            // (the owner's web input, unclassified frames) are not channel threads.
            let Ok(envelope) = serde_json::from_str::<ChannelEnvelope>(&payload) else {
                continue;
            };
            let Some(target) = envelope.reply_target.as_ref() else {
                continue;
            };
            let key = thread_key(&envelope.provider, &target.account, target.tenant.as_deref().or(envelope.tenant.as_deref()), &target.kind, &target.id)?;
            if envelope.actor.own_account == Some(true) && published_targets.contains(&(envelope.message_id.clone(), key.clone()))
            {
                continue;
            }
            seen.insert(event_id.clone());
            out.push(ConversationMessage {
                thread_key: key,
                audience_id: target.id.clone(),
                thread_label: Some(target.label.clone()).filter(|label| !label.is_empty()),
                thread_kind: target.kind.clone(),
                thread_shape: target.shape,
                channel: envelope.provider.clone(),
                direction: match envelope.actor.own_account {
                    Some(true) => "own",
                    Some(false) => "inbound",
                    None => "unknown",
                },
                message_id: event_id,
                sender_id: Some(envelope.actor.platform_id.clone()),
                sender_name: envelope
                    .actor
                    .display_name
                    .clone()
                    .or_else(|| envelope.actor.alias.clone()),
                sender_admin: envelope.actor.role_grant_ref.is_some(),
                text: envelope.content.text.clone(),
                parts: conversation_parts(self, &envelope),
                at: Some(
                    envelope
                        .occurred_at
                        .unwrap_or(envelope.received_at)
                        .to_rfc3339_opts(SecondsFormat::Nanos, true),
                ),
                state: None,
                arrival_rank: Some(arrival_index),
            });
            arrival_index += 1;
        }
        out.sort_unstable_by(|left, right| left.at.is_none().cmp(&right.at.is_none())
            .then_with(|| left.at.cmp(&right.at))
            .then_with(|| left.message_id.cmp(&right.message_id)));
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Context;
    use serde_json::json;
    use shenko_types::{object::SchemaRef, output::ParsedOutput, subject::DelegationIntent};

    fn reference(bytes: &[u8]) -> ObjectRef {
        let digest = Digest::blake3(bytes);
        ObjectRef {
            digest: digest.clone(), bytes: bytes.len() as u64,
            media_type: "application/json".into(), store_namespace: "trajectory-test".into(),
            locator: digest.to_string(),
            codec: SchemaRef { name: "StepDecision".into(), major: crate::channel::DECISION_SCHEMA_VERSION, digest },
        }
    }

    fn task(task_id: EntityId, step_id: EntityId) -> TaskSummary {
        TaskSummary {
            task_id: task_id.to_string(), kind: "future.plugin.observe".into(), role: TaskRole::Delegation,
            state: "running".into(), parent_task_id: None, created_by_step_id: Some(step_id.to_string()),
            created_at: "2026-11-13T00:00:00Z".into(), terminal_at: None,
            name: None, team: None, goal: None,
            title: "future.plugin.observe".into(), title_source: "synthesized".into(),
            summary: None, outcome: None, outcome_reason: None, result_preview: None,
            operation_count: 0, superseded: false,
        }
    }

    #[test]
    fn delegation_brief_matches_one_bound_intent_and_leaves_missing_or_ambiguous_goals_unavailable() -> Result<()> {
        let first_id = EntityId::new();
        let current_id = EntityId::new();
        let step_id = EntityId::new();
        let current = task(current_id, step_id);
        let goal = "  Read this task's retained source.\n`[delegate]` is literal.\n";
        let original = reference(b"retained S0 and raw output identities");
        let intent = |intent_id, goal: &str| DelegationIntent {
            intent_id, goal: goal.into(), system_prompt: "PRIVATE_SYSTEM_PROMPT".into(),
            model: None, capabilities: vec![], budget_hint: None, reply_grant: None, definition: None,
        };
        let decision = StepDecision {
            schema_version: crate::channel::DECISION_SCHEMA_VERSION, step_id,
            output: ParsedOutput {
                direct_input_ids: Vec::new(), schema_version: crate::channel::OUTPUT_SCHEMA_VERSION, step_id,
                raw_ref: original.clone(), text: "PRIVATE_OTHER_OUTPUT".into(), controls: vec![],
            },
            identity_intent: None, input_plan_ref: original, model_result_ref: None,
            applied_steering_refs: vec![], event_dispositions: vec![],
            delegated_task_intents: vec![intent(first_id, "A different task's goal"), intent(current_id, goal)],
            child_dialogue_intents: vec![], memory_intents: vec![], policy_intents: vec![],
            publication_intents: vec![], pending_obligations: vec![], unknown_acknowledgements: vec![],
            attention_policy: None, evidence_refs: vec![], successor_step_id: EntityId::new(),
        };
        let input = serde_json::to_value(&decision)?;
        let sealed = reference(&serde_json::to_vec(&input)?);
        let sealed_json = serde_json::to_string(&sealed)?;
        let step_key = step_id.to_string();
        let record = |task: &TaskSummary| json!({"memos": {
            "intent_id": task.task_id, "native_input": "subject_decision",
        }});
        let project = |task: &TaskSummary, input: &Value| {
            let source = input_source(task, &record(task), Some(&sealed), Some(&step_key), Some(&sealed_json));
            brief_of(task, input, source)
        };
        assert_eq!(project(&current, &input).as_deref(), Some(goal));
        assert_eq!(project(&task(first_id, step_id), &input).as_deref(), Some("A different task's goal"));
        assert!(project(&task(EntityId::new(), step_id), &input).is_none());

        let mut ambiguous = input.clone();
        ambiguous["delegated_task_intents"].as_array_mut()
            .context("the sealed decision must contain a delegation intent array")?
            .push(json!(decision.delegated_task_intents[1]));
        assert!(project(&current, &ambiguous).is_none());
        let mut malformed = input.clone();
        malformed["delegated_task_intents"][1]["goal"] = json!({"private": "not text"});
        assert!(project(&current, &malformed).is_none());
        let mut wrong_step = input.clone();
        wrong_step["step_id"] = json!(EntityId::new());
        assert!(project(&current, &wrong_step).is_none());
        let mut unknown_schema = input.clone();
        unknown_schema["schema_version"] = json!(99);
        assert!(project(&current, &unknown_schema).is_none());

        let unavailable = input_source(&current, &record(&current), Some(&sealed), None, Some(&sealed_json));
        assert!(brief_of(&current, &input, unavailable).is_none());
        let other_seal = serde_json::to_string(&reference(b"another decision"))?;
        let unavailable = input_source(&current, &record(&current), Some(&sealed), Some(&step_key), Some(&other_seal));
        assert!(brief_of(&current, &input, unavailable).is_none());
        let mut missing_role = current;
        missing_role.role = TaskRole::Unknown;
        assert!(project(&missing_role, &input).is_none());
        assert_eq!(input, serde_json::to_value(&decision)?, "projection retains the original decision");
        Ok(())
    }

    #[test]
    fn ordinary_task_briefs_preserve_text_shapes_without_serializing_private_input() -> Result<()> {
        let task = task(EntityId::new(), EntityId::new());
        let record = json!({"memos": {"native_input": "object"}});
        let source = input_source(&task, &record, None, None, None);
        let text = "  Keep exact input text.\r\n[reply] literal example\n";
        for key in ["goal", "prompt", "task", "instruction"] {
            let input = Value::Object(serde_json::Map::from_iter([(key.into(), json!(text))]));
            assert_eq!(brief_of(&task, &input, source).as_deref(), Some(text));
        }
        assert_eq!(brief_of(&task, &json!({"spec": {"goal": text}}), source).as_deref(), Some(text));
        let sealed = reference(&serde_json::to_vec(&json!({"goal": text}))?);
        let sealed_json = serde_json::to_string(&sealed)?;
        let explicit_object = input_source(&task, &record, Some(&sealed), task.created_by_step_id.as_deref(), Some(&sealed_json));
        assert_eq!(brief_of(&task, &json!({"goal": text}), explicit_object).as_deref(), Some(text));
        assert!(brief_of(&task, &json!({"private_context": "not a brief"}), source).is_none());
        assert!(brief_of(&task, &json!({"goal": "  ", "spec": {"goal": 17}}), source).is_none());
        assert!(brief_of(&task, &json!("PRIVATE_RAW_INPUT"), source).is_none());
        let unknown_source = input_source(&task, &json!({"memos": {"native_input": 17}}), None, None, None);
        assert!(brief_of(&task, &json!({"goal": text}), unknown_source).is_none());
        Ok(())
    }

    #[test]
    fn inspect_inputs_surface_sealed_model_text_and_actor_labels_with_historical_fallback() -> Result<()> {
        let event_id = EntityId::new();
        let old_id = EntityId::new();
        let staged = format!(
            "[平台发送时间 2026-12-30T08:00:00Z] [event {event_id}] [发言者 Alice（群名片 阿丽） · QQ 群「户外徒步群」回复目标 audience=qqo-group id=G1] 周末聚餐吗？"
        );
        let source = serde_json::to_string(&json!({
            "schema_version": 19,
            "events": [
                {
                    "event_id": event_id,
                    "kind": "message",
                    "source": "qq-official",
                    "created_at": "2026-12-30T08:00:00Z",
                    "payload": {
                        "schema_version": 1,
                        "provider": "qq-official",
                        "account": "qq:app-1",
                        "transport_identity_domain": "qq-official",
                        "message_id": "msg-1",
                        "occurred_at": "2026-12-30T08:00:00Z",
                        "received_at": "2026-12-30T08:00:00Z",
                        "actor": {"platform_id": "U1", "display_name": "Alice", "alias": "阿丽"},
                        "content": {"text": "周末聚餐吗？"},
                        "reply_target": {"kind": "group", "id": "G1", "label": "群「户外徒步群」", "account": "qq:app-1"}
                    }
                },
                {
                    "event_id": old_id,
                    "kind": "message",
                    "source": "web_ui",
                    "created_at": "2026-12-30T08:01:00Z",
                    "payload": {"content": {"text": "旧正文"}}
                }
            ],
            "payload": {
                "system_prompt": "sys",
                "messages": [
                    {"role": "user", "parts": [{"type": "text", "text": "旧历史，不含本轮事件标记"}]},
                    {"role": "user", "parts": [{"type": "text", "text": staged}]},
                    {"role": "assistant", "parts": [{"type": "text", "text": "已读"}]}
                ]
            }
        }))?;
        let frozen: InspectInput<'_> = serde_json::from_str(&source)?;
        let (inputs, _) = extract_step_s0_facts(frozen)?;
        assert_eq!(inputs.len(), 2);
        assert_eq!(inputs[0].preview, "周末聚餐吗？");
        assert_eq!(inputs[0].model_text.as_deref(), Some(staged.as_str()));
        let actor = inputs[0].actor.as_ref().context("channel actor")?;
        assert_eq!(actor.display_name.as_deref(), Some("Alice"));
        assert_eq!(actor.group_alias.as_deref(), Some("阿丽"));
        assert_eq!(actor.group_name.as_deref(), Some("户外徒步群"));
        assert_eq!(actor.platform_id.as_deref(), Some("U1"));
        assert_eq!(inputs[1].preview, "旧正文");
        assert!(inputs[1].model_text.is_none() && inputs[1].actor.is_none());
        Ok(())
    }

    #[test]
    fn inspect_model_input_texts_skips_inline_image_parts_without_dom() {
        let fresh_id = EntityId::new();
        let historic_id = EntityId::new();
        let historic_raw = serde_json::value::RawValue::from_string(format!(
            r#"{{"role":"user","parts":[{{"type":"text","text":"[event {historic_id}] old turn"}},{{"type":"image","bytes":[1,2,3,4,5,6,7,8]}}]}}"#
        )).unwrap();
        let fresh_raw = serde_json::value::RawValue::from_string(format!(
            r#"{{"role":"user","parts":[{{"type":"text","text":"[event {fresh_id}] [发言者 阿青（群名片 青）· 蓝群] 看看这张图"}},{{"type":"image","media_type":"image/png","bytes":[137,80,78,71,13,10,26,10]}},{{"type":"image_url","image_url":{{"url":"data:image/png;base64,AAAA"}}}}]}}"#
        )).unwrap();
        let refs = [historic_raw.as_ref(), fresh_raw.as_ref()];
        let expected = vec![fresh_id.to_string()];
        let map = model_input_texts(&refs, &expected);
        assert!(!map.contains_key(&historic_id), "historical image message must be skipped");
        assert_eq!(
            map.get(&fresh_id).map(String::as_str),
            Some(format!("[event {fresh_id}] [发言者 阿青（群名片 青）· 蓝群] 看看这张图").as_str())
        );
    }

    #[test]
    fn inspect_actor_omits_unresolved_group_id_placeholder_labels() -> Result<()> {
        let qq_id = EntityId::new();
        let feishu_id = EntityId::new();
        let qq_staged = format!(
            "[event {qq_id}] [发言者 小绿（群名片 绿）· 蓝群] 帮我看看这条"
        );
        let feishu_staged = format!(
            "[event {feishu_id}] [发言者 阿青 · 群 oc_group_1] 飞书消息"
        );
        let source = serde_json::to_string(&json!({
            "schema_version": 19,
            "events": [
                {
                    "event_id": qq_id,
                    "kind": "message",
                    "source": "qq-official",
                    "created_at": "2026-12-30T08:00:00Z",
                    "payload": {
                        "schema_version": 1,
                        "provider": "qq-official",
                        "account": "qq:app-1",
                        "transport_identity_domain": "qq-official",
                        "message_id": "msg-qq-1",
                        "occurred_at": "2026-12-30T08:00:00Z",
                        "received_at": "2026-12-30T08:00:00Z",
                        "actor": {"platform_id": "U1", "display_name": "小绿", "alias": "绿"},
                        "content": {"text": "帮我看看这条"},
                        "reply_target": {"kind": "qqo-group", "id": "G1", "label": "群 G1", "account": "qq:app-1"}
                    }
                },
                {
                    "event_id": feishu_id,
                    "kind": "message",
                    "source": "feishu",
                    "created_at": "2026-12-30T08:01:00Z",
                    "payload": {
                        "schema_version": 1,
                        "provider": "feishu",
                        "account": "feishu:app-1",
                        "transport_identity_domain": "feishu",
                        "message_id": "msg-fs-1",
                        "occurred_at": "2026-12-30T08:01:00Z",
                        "received_at": "2026-12-30T08:01:00Z",
                        "actor": {"platform_id": "ou_1", "display_name": "阿青"},
                        "content": {"text": "飞书消息"},
                        "reply_target": {"kind": "feishu-chat", "id": "oc_group_1", "label": "群 oc_group_1", "account": "feishu:app-1"}
                    }
                }
            ],
            "payload": {
                "system_prompt": "sys",
                "messages": [
                    {"role": "user", "parts": [{"type": "text", "text": qq_staged}]},
                    {"role": "user", "parts": [{"type": "text", "text": feishu_staged}]}
                ]
            }
        }))?;
        let frozen: InspectInput<'_> = serde_json::from_str(&source)?;
        let (inputs, _) = extract_step_s0_facts(frozen)?;
        assert_eq!(inputs.len(), 2);
        let qq_actor = inputs[0].actor.as_ref().context("qq actor")?;
        assert_eq!(qq_actor.display_name.as_deref(), Some("小绿"));
        assert_eq!(qq_actor.group_alias.as_deref(), Some("绿"));
        assert!(qq_actor.group_name.is_none(), "unresolved qqo-group placeholder label must not become group_name");
        assert_eq!(inputs[0].model_text.as_deref(), Some(qq_staged.as_str()));
        let fs_actor = inputs[1].actor.as_ref().context("feishu actor")?;
        assert_eq!(fs_actor.display_name.as_deref(), Some("阿青"));
        assert!(fs_actor.group_name.is_none(), "unresolved feishu-chat placeholder label must not become group_name");
        assert_eq!(inputs[1].model_text.as_deref(), Some(feishu_staged.as_str()));
        Ok(())
    }
}
