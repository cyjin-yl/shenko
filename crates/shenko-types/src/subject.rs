//! Subject step types
//! S0: fix input plan + context version.
//! S1: commit decision, event disposition, delegation intent, unique successor.
use crate::commit::CommitRef;
use crate::ids::{
    BranchId, ControllerEpoch, EntityId, RecordRevision, RuntimeGeneration, TaskRevision,
};
use crate::object::ObjectRef;
use crate::task::{NativeTaskDefinition, WaitJoinPolicy};
use serde::{Deserialize, Serialize};

/// S0 provenance for consecutive UTF-8 slices of the exact wire system prompt.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SystemPromptSection {
    pub label: String,
    pub source: String,
    pub end_byte: usize,
}

impl SystemPromptSection {
    /// 每段都可从实发文本按 UTF-8 边界截取，来源覆盖全文。
    pub fn covers(sections: &[Self], text: &str) -> bool {
        let mut start = 0;
        for section in sections {
            if section.source.trim().is_empty() || section.label.trim().is_empty()
                || section.end_byte <= start || !text.is_char_boundary(section.end_byte) {
                return false;
            }
            start = section.end_byte;
        }
        start == text.len()
    }
}

/// How a subject step handled an incoming event.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventDisposition {
    pub event_id: EntityId,
    pub disposition: Disposition,
    /// The subject's own reason for a disposition. Optional for every
    /// disposition; a non-acknowledged decision without one is recorded with
    /// a neutral default reason rather than rejected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Authored attention priority of this input. It changes selection order
    /// only: a message body never raises trusted priority, admin status or
    /// tool authority by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<EventPriority>,
    /// When a deferred input may be selected again. `None` means the subject
    /// will decide later; it never means "never".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_after: Option<chrono::DateTime<chrono::Utc>>,
}

/// Authored attention level of one input. Selection order only — never an
/// authority signal.
#[derive(schemars::JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventPriority {
    Low,
    Normal,
    High,
}

#[derive(schemars::JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Disposition {
    Acknowledged,
    Deferred,
    Delegated,
    Ignored,
    /// Read-only history. Sealed decisions written before the disposition
    /// language was fixed recorded an input that had been shown to the
    /// subject without an explicit handling as `observed`: presented and
    /// read by the subject, but neither confirmed, handled nor ignored.
    /// It is accepted only so those sealed objects deserialize; a new
    /// authored decision may never carry it.
    Observed,
}

/// Intent to delegate work to a child agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DelegationIntent {
    pub intent_id: EntityId,
    pub goal: String,
    pub system_prompt: String,
    pub model: Option<String>,
    pub capabilities: Vec<String>,
    pub budget_hint: Option<BudgetHint>,
    pub reply_grant: Option<ReplyGrant>,
    /// Frozen execution input. Historical unbound goals remain unresolved;
    /// current model delegation freezes its own model.child definition here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub definition: Option<NativeTaskDefinition>,
}

/// Budget hint for a child agent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BudgetHint {
    pub max_tokens: Option<u64>,
    pub max_duration_secs: Option<u64>,
}

/// Reply grant — allows a child to publish directly.
/// Bound to task/generation, target provider/account/conversation/thread.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReplyGrant {
    pub grant_id: EntityId,
    pub task_id: EntityId,
    pub target_provider: String,
    pub target_account: String,
    pub target_conversation: String,
    pub reply_to_event_id: EntityId,
    pub allowed_message_types: Vec<String>,
    pub expires_at: chrono::DateTime<chrono::Utc>,
}

/// Intent to save/recall/forget memory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryIntent {
    pub intent_id: EntityId,
    pub kind: MemoryIntentKind,
    pub scope: String,
    pub content_ref: Option<ObjectRef>,
    /// An earlier fact this request replaces; its bytes remain retained.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes_entry_id: Option<EntityId>,
    /// Open knowledge kind; absent legacy decisions keep the default `note`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub knowledge_kind: Option<String>,
    /// Where the subject says the fact applies; never an audience selector.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub applicability: Option<String>,
    /// Source references chosen by the subject. They preserve provenance and
    /// never participate in recall admission or filtering.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    /// The memory page the subject named; absent means the page of that day.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryIntentKind {
    Save,
    Correct,
    Forget,
    Recall,
}

/// Subject-chosen structured wakeup filter for `quiet=true`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct WakeFilter {
    /// 只被 @你（含 @全体）或私聊/网页私聊叫醒，未 @你的群消息不提前叫醒。
    #[serde(default)]
    pub mentions_only: bool,
    /// 可叫醒的会话 id（reply_target.id）列表；空则不限。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub include_chat_ids: Vec<String>,
    /// 不提前叫醒的会话 id 列表；exclude 优先。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exclude_chat_ids: Vec<String>,
    /// 只叫醒这些 inbox source（如 web_ui）；空则不限。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
}

impl WakeFilter {
    /// True when every field is at its unconstrained default, so behavior is
    /// identical to passing no `wake_filter` at all.
    pub fn is_unconstrained(&self) -> bool {
        !self.mentions_only
            && self.include_chat_ids.is_empty()
            && self.exclude_chat_ids.is_empty()
            && self.sources.is_empty()
    }
}

/// The note for going on with a wait without choosing quiet again.
pub const CONTINUED_WAIT_NOTE: &str = "这次等待照旧。这次等待里你已经选过安静的，读完消息、没有别的事就自动接着安静；没选过的，你会照常接着想，想安静就把 quiet 设为 true。condition 只是写给自己的备忘，不会自动匹配唤醒。";

/// Honest model-visible note about which quiet wakeup rule actually applies.
/// Natural-language `condition` text is a self-memo and is never auto-matched.
pub fn wakeup_rule_note(quiet: bool, filter: Option<&WakeFilter>) -> String {
    let effective = filter.filter(|f| !f.is_unconstrained());
    if !quiet {
        return "这次没开 quiet，你不会静下来，会照常接着想；condition 只是写给自己的备忘，不会自动匹配唤醒。如果想安静歇一会儿、只按条件被叫醒，把 quiet 设为 true，按需要加上 wake_filter。".to_owned();
    }
    match effective {
        None => "已经帮你静下来了（quiet=true），没设额外的 wake_filter 过滤：只要有新的未处理消息就会叫醒你（运行出错也会叫醒），到了 max_wait_secs 到点必醒。这份安静一直管到这次等待结束：醒来读完消息、没有别的事，就自动接着安静，不用再说一遍；不想安静了用 end。condition 只是写给自己的备忘，不会自动匹配；如果只想被特定会话、私聊或 @你 的消息叫醒，可以传 wake_filter（mentions_only / include_chat_ids / exclude_chat_ids / sources）。".to_owned(),
        Some(f) => {
            let mut parts = Vec::new();
            if f.mentions_only {
                parts.push("mentions_only=true（@你或 @全体成员、私聊或网页私聊可叫醒；明确未 @你的群消息不提前叫醒）".to_owned());
            }
            if !f.include_chat_ids.is_empty() {
                parts.push(format!("include_chat_ids={:?}（仅列出的会话叫醒）", f.include_chat_ids));
            }
            if !f.exclude_chat_ids.is_empty() {
                parts.push(format!("exclude_chat_ids={:?}（这些会话排除叫醒）", f.exclude_chat_ids));
            }
            if !f.sources.is_empty() {
                parts.push(format!("sources={:?}（仅列出的 inbox source 叫醒）", f.sources));
            }
            format!("已经帮你静下来了（quiet=true），按你设的 wake_filter 过滤：{}。几个条件同时满足才会叫醒，exclude 优先；信息不全的消息保险起见还是会叫醒你，运行出错或到了 max_wait_secs 也一定会醒，不会睡过头。这份安静一直管到这次等待结束：醒来读完消息、没有别的事，就自动接着安静，不用再说一遍；不想安静了用 end。condition 只是写给自己的备忘，不会自动匹配。", parts.join("；"))
        }
    }
}

/// Semantic wait — the subject voluntarily waits on a condition it named.
/// R143: one wait lasts at most 600 seconds and keeps
/// polling the same model with prior and new context. The Store owns the
/// deadline; this type only carries the durable fact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticWait {
    pub wait_id: EntityId,
    pub condition: String,
    pub started_at: chrono::DateTime<chrono::Utc>,
    pub deadline_at: chrono::DateTime<chrono::Utc>,
    pub context_ref: ObjectRef,
    /// Digest of the original S0 provider/model binding, not an assertion
    /// about a provider's mutable alias or the model weights behind it.
    pub model_binding_digest: crate::object::Digest,
    pub status: SemanticWaitStatus,
    pub last_observed_at: chrono::DateTime<chrono::Utc>,
    pub created_step_id: EntityId,
    pub updated_commit: CommitRef,
    /// Optional structured wakeup filter for `quiet=true` chosen by the subject.
    /// Persisted inside the existing `data` JSON column with serde default so
    /// older rows and callers without it keep their exact meaning and schema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake_filter: Option<WakeFilter>,
}

impl SemanticWait {
    /// The upper bound of one semantic wait. It is a cap, never a renewal.
    pub const MAX_WAIT_SECS: u64 = 600;

    /// A wait is active only while the Store still holds it as active.
    /// Expiry is decided by the Store against its own clock bookkeeping.
    pub fn is_active(&self) -> bool {
        matches!(self.status, SemanticWaitStatus::Active)
    }
}

/// The durable state of one semantic wait.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum SemanticWaitStatus {
    Active,
    Ended { reason: String },
    Expired { reason: String },
}

/// One semantic wait change requested by a committed model result.
///
/// A start names the condition and its cap; a continue and an end address
/// the wait the model was shown. A continue never renews the deadline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum SemanticWaitChange {
    Start {
        condition: String,
        max_wait_secs: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake_filter: Option<WakeFilter>,
    },
    Continue {
        wait_id: EntityId,
        /// When provided on `continue`, replaces the active wait's wakeup
        /// filter without renewing its deadline; `None` keeps the current one.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake_filter: Option<WakeFilter>,
    },
    End {
        wait_id: EntityId,
        reason: String,
    },
    /// The subject changes attention explicitly. The old wait ends and the
    /// new condition starts in the same S1; the old deadline is not renewed.
    Replace {
        wait_id: EntityId,
        condition: String,
        max_wait_secs: u64,
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wake_filter: Option<WakeFilter>,
    },
}

/// The settled result of one step's semantic wait handling.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum SemanticWaitOutcome {
    Unchanged,
    Started,
    Replaced,
    Continued,
    Ended,
    Expired,
    Rejected { reason: String },
}

/// The exact result one committed step produced for the semantic wait.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticWaitReceipt {
    pub step_id: EntityId,
    pub intent_id: Option<EntityId>,
    pub outcome: SemanticWaitOutcome,
    pub wait: Option<SemanticWait>,
    pub committed_at: CommitRef,
}

/// Subject branch head — tracks the continuous subject loop state.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubjectBranchHead {
    /// Immutable ancestry receipt for a real fork. Original genesis branches
    /// have none; a receiver must retain the complete declared fork closure.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_origin: Option<ObjectRef>,
    pub agent_id: EntityId,
    pub branch_id: BranchId,
    pub subject_root_task_id: EntityId,
    pub controller_epoch: ControllerEpoch,
    pub software_generation: RuntimeGeneration,
    pub genesis_ref: GenesisRef,
    pub committed_step_no: u64,
    pub committed_step_id: Option<EntityId>,
    pub committed_at: CommitRef,
    pub next_step_id: EntityId,
    pub mode: SubjectMode,
    pub mode_reason_ref: Option<ObjectRef>,
    pub record_revision: RecordRevision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubjectMode {
    Active,
    Quiescing,
    Handoff,
    Paused,
    RecoveryBlocked,
}

/// Persistent genesis record — the immutable birth of a subject instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubjectGenesis {
    pub genesis_id: EntityId,
    pub subject_id: EntityId,
    pub bootstrap_id: EntityId,
    pub launch_id: EntityId,
    pub seed_manifest_ref: ObjectRef,
    pub initial_profile_ref: ObjectRef,
    pub home_manifest_ref: ObjectRef,
    pub bootstrap_event_ref: ObjectRef,
    pub created_commit: CommitRef,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GenesisRef {
    pub ledger_id: EntityId,
    pub genesis_id: EntityId,
}

/// SubjectStep state machine
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubjectStep {
    pub step_id: EntityId,
    pub branch_id: BranchId,
    pub step_no: u64,
    pub expected_parent_commit: CommitRef,
    pub controller_epoch: ControllerEpoch,
    pub software_generation: RuntimeGeneration,
    pub state: SubjectStepState,
    pub input_plan_ref: Option<ObjectRef>,
    pub context_revision: Option<u64>,
    pub active_request_id: Option<EntityId>,
    pub active_attempt_id: Option<EntityId>,
    pub model_result_ref: Option<ObjectRef>,
    pub model_outcome_ref: Option<ObjectRef>,
    pub decision_ref: Option<ObjectRef>,
    pub commit_ref: Option<CommitRef>,
    pub retry_reason_ref: Option<ObjectRef>,
    pub record_revision: RecordRevision,
    pub created_by_step_id: Option<EntityId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubjectStepState {
    Planned,
    Preparing,
    AwaitingModel,
    ResultRecorded,
    Committed,
    RetryPending,
    Retired,
}

/// The terminal provider evidence is not equivalent to its text content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubjectModelOutcome {
    pub schema_version: u32,
    pub request_id: EntityId,
    pub result_ref: ObjectRef,
    pub stop_reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<crate::output::ProviderToolCall>,
    /// Exact successful HTTP response body (or explicit offline fixture), not a text projection.
    pub raw_response: String,
    pub usage: Option<serde_json::Value>,
}

impl SubjectModelOutcome {
    pub fn is_complete(&self) -> bool {
        match self.schema_version {
            2 => !self.raw_response.is_empty() && self.tool_calls.is_empty()
                && matches!(self.stop_reason.as_str(), "stop" | "end_turn" | "stop_sequence"),
            3 => !self.raw_response.is_empty() && Self::native_terminal(&self.stop_reason, !self.tool_calls.is_empty()),
            _ => false,
        }
    }

    pub fn native_terminal(reason: &str, has_calls: bool) -> bool {
        match reason {
            "tool_calls" | "tool_use" | "function_call" => has_calls,
            "STOP" | "completed" => true,
            "stop" | "end_turn" | "stop_sequence" => !has_calls,
            _ => false,
        }
    }

    /// A provider terminal may be unusable as a decision while still proving
    /// that this request ended. Unknown/missing termination never permits R0.
    pub fn permits_control_correction(&self) -> bool {
        matches!(self.schema_version, 2 | 3) && !self.raw_response.is_empty()
            && matches!(self.stop_reason.as_str(), "stop" | "end_turn" | "stop_sequence"
                | "length" | "max_tokens" | "content_filter" | "refusal" | "tool_use")
            || (self.schema_version == 3 && !self.raw_response.is_empty() && matches!(self.stop_reason.as_str(),
                "tool_calls" | "function_call" | "completed" | "STOP" | "MAX_TOKENS" | "max_output_tokens"))
    }

    /// 来源明确的 Chat 回执是否只有原生思考。相同的正文与思考仍然是两个通道。
    pub fn chat_reasoning_only(&self) -> bool {
        let raw = self.raw_response.trim();
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(raw)
            && let Some(message) = value.pointer("/choices/0/message")
        {
            let blank = match message.get("content") {
                None | Some(serde_json::Value::Null) => true,
                Some(serde_json::Value::String(text)) => text.trim().is_empty(),
                Some(serde_json::Value::Array(parts)) => parts.iter().all(|part|
                    part.get("text").and_then(serde_json::Value::as_str).is_some_and(|text| text.trim().is_empty())),
                _ => false,
            };
            return blank && extract_reasoning_from_json(&value).is_some();
        }
        let mut thinking = false;
        let mut terminal = false;
        for frame in raw_response_frames(raw) {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(frame) else { return false; };
            let Some(choice) = value.pointer("/choices/0") else { continue; };
            terminal |= choice.get("finish_reason").is_some_and(serde_json::Value::is_string);
            let Some(delta) = choice.get("delta") else { continue; };
            if delta.get("content").is_some_and(|part| !part.is_null()
                && !part.as_str().is_some_and(|text| text.trim().is_empty())) {
                return false;
            }
            thinking |= ["reasoning_content", "reasoning", "reasoning_text", "thinking"].iter().any(|key|
                delta.get(*key).and_then(serde_json::Value::as_str).is_some_and(|text| !text.trim().is_empty()))
                || delta.get("reasoning_details").and_then(serde_json::Value::as_array).is_some_and(|items| {
                    items.iter().any(|item| {
                        item.get("text")
                            .or_else(|| item.get("summary"))
                            .and_then(serde_json::Value::as_str)
                            .is_some_and(|text| !text.trim().is_empty())
                    })
                });
        }
        terminal && thinking
    }

    /// 只有原回执证实正文为空，且封存文本与对应版本的写入方式一致，才恢复为思考。
    pub fn chat_reasoning_for_result(&self, sealed: &str) -> Option<String> {
        if !self.chat_reasoning_only() { return None; }
        self.extract_reasoning().filter(|text| sealed.trim().is_empty() || text == sealed)
    }

    /// Extract verbatim provider-native reasoning text from `raw_response`,
    /// keeping reasoning strictly separate from user-facing prose.
    ///
    /// Returns `None` when the provider emitted no reasoning field; never
    /// fabricates or infers reasoning.
    pub fn extract_reasoning(&self) -> Option<String> {
        extract_reasoning_from_raw_response(&self.raw_response)
    }

    /// Structured reasoning extraction from `raw_response`, reporting both the
    /// extracted text and the wire source / empty-field observation.
    pub fn inspect_reasoning(&self) -> ReasoningObservation {
        inspect_reasoning_from_raw_response(&self.raw_response)
    }
}

/// Which wire field or structured block supplied a step's reasoning text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningSource {
    None,
    ReasoningContent,
    Reasoning,
    ReasoningText,
    Thinking,
    ReasoningDetails,
    ContentThinkTag,
    OpenAiResponses,
    AnthropicThinking,
    GeminiThought,
}

impl ReasoningSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::ReasoningContent => "reasoning_content",
            Self::Reasoning => "reasoning",
            Self::ReasoningText => "reasoning_text",
            Self::Thinking => "thinking",
            Self::ReasoningDetails => "reasoning_details",
            Self::ContentThinkTag => "content_think_tag",
            Self::OpenAiResponses => "openai_responses",
            Self::AnthropicThinking => "anthropic_thinking",
            Self::GeminiThought => "gemini_thought",
        }
    }
}

/// Observability classification of a step's reasoning extraction outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningStatus {
    /// Non-whitespace reasoning was extracted from the model outcome.
    Present,
    /// The provider emitted an explicit reasoning key (`reasoning_content`,
    /// `reasoning`, `reasoning_text`, `thinking`, `reasoning_details`, or an
    /// empty thinking block), but its value was `null`, empty, or whitespace.
    ProviderEmpty,
    /// The provider response completed without emitting any reasoning field or
    /// leading `<think>...</think>` block (e.g. jumping straight to `tool_calls`).
    ProviderAbsent,
    /// The sealed model outcome exceeded the inspect decode size ceiling.
    OutcomeOversized,
    /// No readable `model_outcome_ref` is present on this step yet.
    OutcomeMissing,
}

impl ReasoningStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Present => "present",
            Self::ProviderEmpty => "provider_empty",
            Self::ProviderAbsent => "provider_absent",
            Self::OutcomeOversized => "outcome_oversized",
            Self::OutcomeMissing => "outcome_missing",
        }
    }
}

/// Structured result of inspecting a provider's raw response for reasoning.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningObservation {
    pub text: Option<String>,
    pub bytes: usize,
    pub source: ReasoningSource,
    pub raw_field_present_empty: bool,
}

impl ReasoningObservation {
    fn present(text: String, source: ReasoningSource) -> Self {
        let bytes = text.len();
        Self {
            text: Some(text),
            bytes,
            source,
            raw_field_present_empty: false,
        }
    }

    fn absent(raw_field_present_empty: bool) -> Self {
        Self {
            text: None,
            bytes: 0,
            source: ReasoningSource::None,
            raw_field_present_empty,
        }
    }

    pub const fn status(&self) -> ReasoningStatus {
        if self.text.is_some() {
            ReasoningStatus::Present
        } else if self.raw_field_present_empty {
            ReasoningStatus::ProviderEmpty
        } else {
            ReasoningStatus::ProviderAbsent
        }
    }
}

/// Extract a leading closed `<think>...</think>` block from OpenAI-compatible
/// `content` when no native reasoning field was emitted by the provider.
///
/// Strictly refuses Markdown fenced/indented code blocks (4+ leading spaces or
/// a leading tab), mid-prose mentions, unclosed `<think>` tags, and empty
/// `<think></think>` blocks so ordinary prose is never mistaken for reasoning.
pub fn split_leading_think_tag(content: &str) -> Option<(String, String)> {
    let mut idx = 0usize;
    let mut spaces_on_line = 0usize;
    for (pos, ch) in content.char_indices() {
        match ch {
            '\r' | '\n' => {
                spaces_on_line = 0;
                idx = pos + ch.len_utf8();
            }
            ' ' if spaces_on_line < 3 => {
                spaces_on_line += 1;
                idx = pos + 1;
            }
            _ => {
                idx = pos;
                break;
            }
        }
    }
    let rest = content.get(idx..)?;
    let after_open = rest.strip_prefix("<think>")?;
    let close_pos = after_open.find("</think>")?;
    let thought = &after_open[..close_pos];
    if thought.trim().is_empty() {
        return None;
    }
    let after_close = &after_open[close_pos + "</think>".len()..];
    let remainder = after_close.trim_start_matches(['\r', '\n']);
    Some((thought.trim().to_string(), remainder.to_string()))
}

const OPENAI_REASONING_SCALAR_KEYS: [(&str, ReasoningSource); 4] = [
    ("reasoning_content", ReasoningSource::ReasoningContent),
    ("reasoning", ReasoningSource::Reasoning),
    ("reasoning_text", ReasoningSource::ReasoningText),
    ("thinking", ReasoningSource::Thinking),
];

/// Extract verbatim native reasoning text from a provider's raw HTTP response
/// body (JSON or newline-delimited SSE frames). Supports OpenAI Chat
/// Completions (`reasoning_content` / `reasoning` / `reasoning_text` /
/// `thinking` / `reasoning_details`, plus leading `<think>...</think>` fallback
/// when native reasoning fields are absent/empty), OpenAI Responses
/// (`output[].type == "reasoning"`), Anthropic Messages (`content[].type == "thinking"`
/// and `thinking_delta` SSE), and Google Gemini (`parts[].thought == true`).
pub fn extract_reasoning_from_raw_response(raw: &str) -> Option<String> {
    inspect_reasoning_from_raw_response(raw).text
}

/// Returns true when a single parsed JSON object is an incremental SSE stream
/// frame rather than a complete non-streaming response payload.
fn is_sse_frame_json(value: &serde_json::Value) -> bool {
    if value.get("object").and_then(serde_json::Value::as_str) == Some("chat.completion.chunk") {
        return true;
    }
    if value
        .get("choices")
        .and_then(serde_json::Value::as_array)
        .is_some_and(|choices| choices.iter().any(|choice| choice.get("delta").is_some()))
    {
        return true;
    }
    matches!(
        value.get("type").and_then(serde_json::Value::as_str),
        Some(
            "content_block_delta"
                | "content_block_start"
                | "content_block_stop"
                | "message_start"
                | "message_delta"
                | "message_stop"
                | "response.reasoning_text.delta"
                | "response.reasoning_summary_text.delta"
                | "response.output_text.delta"
                | "response.output_item.added"
                | "response.output_item.done"
                | "response.function_call_arguments.delta"
                | "response.completed"
                | "response.incomplete"
        )
    )
}

#[derive(Default)]
struct SseReasoningAccumulator {
    out: String,
    source: Option<ReasoningSource>,
    saw_reasoning_field: bool,
    content_buf: String,
}

impl SseReasoningAccumulator {
    fn feed(&mut self, frame: &serde_json::Value) {
        // OpenAI Chat Completions SSE: choices[].delta.{reasoning_content, reasoning, reasoning_text, thinking, reasoning_details}
        if let Some(choices) = frame.get("choices").and_then(serde_json::Value::as_array) {
            for choice in choices {
                if let Some(delta) = choice.get("delta") {
                    if let Some(text) = delta.get("content").and_then(serde_json::Value::as_str) {
                        self.content_buf.push_str(text);
                    }
                    let mut extracted_scalar = false;
                    for (key, key_source) in OPENAI_REASONING_SCALAR_KEYS {
                        if let Some(val) = delta.get(key) {
                            self.saw_reasoning_field = true;
                            if let Some(text) = val.as_str()
                                && !text.is_empty()
                            {
                                self.out.push_str(text);
                                if self.source.is_none() {
                                    self.source = Some(key_source);
                                }
                                extracted_scalar = true;
                                break;
                            }
                        }
                    }
                    if !extracted_scalar
                        && let Some(details_val) = delta.get("reasoning_details")
                    {
                        self.saw_reasoning_field = true;
                        if let Some(details) = details_val.as_array() {
                            for item in details {
                                if let Some(text) = item
                                    .get("text")
                                    .or_else(|| item.get("summary"))
                                    .and_then(serde_json::Value::as_str)
                                    && !text.is_empty()
                                {
                                    self.out.push_str(text);
                                    if self.source.is_none() {
                                        self.source = Some(ReasoningSource::ReasoningDetails);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        // Anthropic Messages SSE: content_block_delta / thinking_delta
        if frame.get("type").and_then(serde_json::Value::as_str) == Some("content_block_delta")
            && let Some(delta) = frame.get("delta")
            && delta.get("type").and_then(serde_json::Value::as_str) == Some("thinking_delta")
        {
            self.saw_reasoning_field = true;
            if let Some(text) = delta.get("thinking").and_then(serde_json::Value::as_str)
                && !text.is_empty()
            {
                self.out.push_str(text);
                if self.source.is_none() {
                    self.source = Some(ReasoningSource::AnthropicThinking);
                }
            }
        }
        // OpenAI Responses SSE: response.reasoning_summary_text.delta / response.reasoning_text.delta
        if matches!(
            frame.get("type").and_then(serde_json::Value::as_str),
            Some("response.reasoning_text.delta" | "response.reasoning_summary_text.delta")
        ) {
            self.saw_reasoning_field = true;
            if let Some(text) = frame.get("delta").and_then(serde_json::Value::as_str)
                && !text.is_empty()
            {
                self.out.push_str(text);
                if self.source.is_none() {
                    self.source = Some(ReasoningSource::OpenAiResponses);
                }
            }
        }
        // Google Gemini SSE: candidates[0].content.parts[].{thought: true, text}
        if let Some(parts) = frame
            .pointer("/candidates/0/content/parts")
            .and_then(serde_json::Value::as_array)
        {
            for part in parts {
                if part.get("thought").and_then(serde_json::Value::as_bool) == Some(true) {
                    self.saw_reasoning_field = true;
                    if let Some(text) = part.get("text").and_then(serde_json::Value::as_str)
                        && !text.is_empty()
                    {
                        self.out.push_str(text);
                        if self.source.is_none() {
                            self.source = Some(ReasoningSource::GeminiThought);
                        }
                    }
                }
            }
        }
    }

    fn finish(self) -> ReasoningObservation {
        if !self.out.trim().is_empty() {
            return ReasoningObservation::present(
                self.out,
                self.source.unwrap_or(ReasoningSource::None),
            );
        }
        if let Some((thought, _)) = split_leading_think_tag(&self.content_buf) {
            return ReasoningObservation::present(thought, ReasoningSource::ContentThinkTag);
        }
        ReasoningObservation::absent(self.saw_reasoning_field)
    }
}

/// Inspect a provider's raw HTTP response body (JSON or SSE frames) and return
/// both the extracted reasoning text and structured observability metadata.
pub fn inspect_reasoning_from_raw_response(raw: &str) -> ReasoningObservation {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return ReasoningObservation::absent(false);
    }
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(trimmed) {
        if !is_sse_frame_json(&value) {
            return inspect_reasoning_from_json(&value);
        }
        let mut acc = SseReasoningAccumulator::default();
        acc.feed(&value);
        return acc.finish();
    }
    // 兼容 HTTP SSE 和 broker 在 CAS 中保存的逐行 frame.data。
    let mut acc = SseReasoningAccumulator::default();
    for payload in raw_response_frames(trimmed) {
        let Ok(frame) = serde_json::from_str::<serde_json::Value>(payload) else {
            continue;
        };
        acc.feed(&frame);
    }
    acc.finish()
}

/// 返回逐行封存的 JSON 帧，同时接受带 HTTP SSE `data:` 前缀的历史记录。
pub fn raw_response_frames(raw: &str) -> impl DoubleEndedIterator<Item = &str> {
    raw.lines().map(str::trim).map(|line| {
        line.strip_prefix("data:").map_or(line, str::trim)
    }).filter(|line| line.starts_with('{'))
}

fn extract_reasoning_from_json(value: &serde_json::Value) -> Option<String> {
    inspect_reasoning_from_json(value).text
}

fn inspect_reasoning_from_json(value: &serde_json::Value) -> ReasoningObservation {
    let mut saw_reasoning_field = false;
    // 1. Direct top-level reasoning string (e.g. fixture or explicit projection).
    if let Some(val) = value.get("reasoning") {
        saw_reasoning_field = true;
        if let Some(text) = val.as_str()
            && !text.trim().is_empty()
        {
            return ReasoningObservation::present(text.to_string(), ReasoningSource::Reasoning);
        }
    }
    // 2. OpenAI Chat Completions: choices[0].message.{reasoning_content, reasoning, reasoning_text, thinking, reasoning_details}
    if let Some(message) = value
        .pointer("/choices/0/message")
        .or_else(|| value.get("message"))
    {
        for (key, source) in OPENAI_REASONING_SCALAR_KEYS {
            if let Some(val) = message.get(key) {
                saw_reasoning_field = true;
                if let Some(text) = val.as_str()
                    && !text.trim().is_empty()
                {
                    return ReasoningObservation::present(text.to_string(), source);
                }
            }
        }
        if let Some(details_val) = message.get("reasoning_details") {
            saw_reasoning_field = true;
            if let Some(details) = details_val.as_array() {
                let mut buf = String::new();
                for item in details {
                    if let Some(text) = item
                        .get("text")
                        .or_else(|| item.get("summary"))
                        .and_then(serde_json::Value::as_str)
                    {
                        if !buf.is_empty() {
                            buf.push('\n');
                        }
                        buf.push_str(text);
                    }
                }
                if !buf.trim().is_empty() {
                    return ReasoningObservation::present(buf, ReasoningSource::ReasoningDetails);
                }
            }
        }
        // Fallback: leading closed <think>...</think> inside content when native fields were absent/empty.
        let content_text = match message.get("content") {
            Some(serde_json::Value::String(s)) => Some(s.clone()),
            Some(serde_json::Value::Array(parts)) => {
                let mut combined = String::new();
                for part in parts {
                    if let Some(text) = part.get("text").and_then(serde_json::Value::as_str) {
                        combined.push_str(text);
                    }
                }
                Some(combined)
            }
            _ => None,
        };
        if let Some(content) = content_text
            && let Some((thought, _)) = split_leading_think_tag(&content)
        {
            return ReasoningObservation::present(thought, ReasoningSource::ContentThinkTag);
        }
    }
    // 3. OpenAI Responses API: output[].{type: "reasoning", summary/content}
    if let Some(outputs) = value.get("output").and_then(serde_json::Value::as_array) {
        let mut buf = String::new();
        for item in outputs {
            if item.get("type").and_then(serde_json::Value::as_str) != Some("reasoning") {
                continue;
            }
            saw_reasoning_field = true;
            for field in ["content", "summary"] {
                if let Some(parts) = item.get(field).and_then(serde_json::Value::as_array) {
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(serde_json::Value::as_str) {
                            if !buf.is_empty() {
                                buf.push('\n');
                            }
                            buf.push_str(text);
                        }
                    }
                }
            }
        }
        if !buf.trim().is_empty() {
            return ReasoningObservation::present(buf, ReasoningSource::OpenAiResponses);
        }
    }
    // 4. Anthropic Messages API: content[].{type: "thinking", thinking}
    if let Some(blocks) = value.get("content").and_then(serde_json::Value::as_array) {
        let mut buf = String::new();
        for block in blocks {
            if block.get("type").and_then(serde_json::Value::as_str) == Some("thinking") {
                saw_reasoning_field = true;
                if let Some(text) = block.get("thinking").and_then(serde_json::Value::as_str) {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(text);
                }
            }
        }
        if !buf.trim().is_empty() {
            return ReasoningObservation::present(buf, ReasoningSource::AnthropicThinking);
        }
    }
    // 5. Google Gemini: candidates[0].content.parts[].{thought: true, text}
    if let Some(parts) = value
        .pointer("/candidates/0/content/parts")
        .and_then(serde_json::Value::as_array)
    {
        let mut buf = String::new();
        for part in parts {
            if part.get("thought").and_then(serde_json::Value::as_bool) == Some(true) {
                saw_reasoning_field = true;
                if let Some(text) = part.get("text").and_then(serde_json::Value::as_str) {
                    if !buf.is_empty() {
                        buf.push('\n');
                    }
                    buf.push_str(text);
                }
            }
        }
        if !buf.trim().is_empty() {
            return ReasoningObservation::present(buf, ReasoningSource::GeminiThought);
        }
    }
    ReasoningObservation::absent(saw_reasoning_field)
}

/// A complete result rejected before any S1 action admission. R0 retains its
/// evidence and registers a new step/request; it never retries the old seal.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ControlOutputRejection {
    pub schema_version: u32,
    pub supersedes_step_id: EntityId,
    pub replacement_step_id: EntityId,
    pub request_id: EntityId,
    pub input_plan_ref: ObjectRef,
    pub model_result_ref: ObjectRef,
    pub model_outcome_ref: ObjectRef,
    pub error: crate::error::ProtocolError,
    /// Version 3 explicitly distinguishes another pinned correction from a
    /// new input-selection boundary. Version 2 must leave this absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correction: Option<ControlCorrectionDisposition>,
}

pub const MAX_PINNED_CONTROL_CORRECTIONS: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ControlCorrectionDisposition {
    /// Saturated at the budget: a bounded traversal of actual parent seals,
    /// independent of transient provider retry reasons or a process restart.
    pub prior_pinned_corrections: u32,
    pub replacement: ControlOutputReplacement,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ControlOutputReplacement {
    PinnedCorrection,
    ReselectInput { cause: ControlInputReselection },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum ControlInputReselection {
    CorrectionLimit,
    FreshInteractive { event_id: EntityId },
    /// Legacy seals have no trustworthy correction-parent boundary. Keep
    /// their actual bytes and select a new current-format S0 after rejection.
    LegacyProjection,
}

/// A sealed observation of the original attempt. An uncertain dispatch remains pending until reconciled.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubjectRetryEvidence {
    pub request_id: EntityId,
    pub fact: InferenceRetryFact,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InferenceRetryFact {
    NeverDispatched,
    ProviderRejected { http_status: u16 },
    /// The provider may still be running. Keep the original identity and charge until reconciliation.
    DispatchLost { reason: String },
    /// An operator explicitly confirmed the original uncertain request
    /// terminated and authorized a new attempt of the same sealed step.
    /// The original request attempt and its `Unknown` evidence remain
    /// immutable; only a fresh request identity may be armed.
    OperatorReconciled { reason: String },
    /// 运行时核对了原派发及当前步骤。旧请求的 provider 结果和配额记账独立保留。
    RuntimeReconciled { attempt_id: EntityId, dispatch_lost_ref: ObjectRef },
}

/// The provider refused what was sent: the same input would be refused again.
pub fn refusal_is_about_input(http_status: u16) -> bool {
    matches!(http_status, 400 | 413 | 415 | 422)
}

/// The provider had no capacity at that moment.
fn refusal_is_capacity(http_status: u16) -> bool {
    matches!(http_status, 429 | 502 | 503 | 504)
}

/// Every other refusal: the credential, the route, the account or the server
/// itself. The same sealed input may be sent again once that is repaired, but
/// not in quick succession. The three classes cover every status, so no
/// refusal can leave a step without a way on.
pub fn refusal_needs_repair(http_status: u16) -> bool {
    !refusal_is_about_input(http_status) && !refusal_is_capacity(http_status)
}

impl SubjectRetryEvidence {
    pub fn reconciled(&self, request_id: Option<EntityId>) -> bool {
        request_id == Some(self.request_id) && match &self.fact {
            InferenceRetryFact::OperatorReconciled { reason } => !reason.trim().is_empty(),
            InferenceRetryFact::RuntimeReconciled { .. } => true,
            _ => false,
        }
    }

    pub fn valid_for_pending(&self, request_id: Option<EntityId>) -> bool {
        self.permits_retry(request_id)
            || (request_id == Some(self.request_id) && matches!(self.fact, InferenceRetryFact::DispatchLost { .. }))
    }

    /// A retry has to wait for a repair rather than for capacity.
    pub fn awaits_repair(&self) -> bool {
        matches!(self.fact, InferenceRetryFact::ProviderRejected { http_status } if refusal_needs_repair(http_status))
    }

    pub fn permits_retry(&self, request_id: Option<EntityId>) -> bool {
        self.reconciled(request_id) || request_id == Some(self.request_id) && match self.fact {
            InferenceRetryFact::NeverDispatched => true,
            InferenceRetryFact::ProviderRejected { http_status } => !refusal_is_about_input(http_status),
            _ => false,
        }
    }
}

/// TaskWait — child wait record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskWait {
    pub waiting_task_id: EntityId,
    pub expected_task_revision: TaskRevision,
    pub on_task_ids: Vec<EntityId>,
    pub policy: WaitJoinPolicy,
    pub resume_checkpoint_ref: Option<ObjectRef>,
    pub created_commit: CommitRef,
}

/// StepDecision — the committed decision for one subject step.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepDecision {
    pub schema_version: u32,
    pub step_id: EntityId,
    pub output: crate::output::ParsedOutput,
    pub identity_intent: Option<crate::identity::IdentityIntent>,
    pub input_plan_ref: ObjectRef,
    pub model_result_ref: Option<ObjectRef>,
    pub applied_steering_refs: Vec<ObjectRef>,
    pub event_dispositions: Vec<EventDisposition>,
    pub delegated_task_intents: Vec<DelegationIntent>,
    pub child_dialogue_intents: Vec<DialogueIntent>,
    pub memory_intents: Vec<MemoryIntent>,
    pub policy_intents: Vec<PolicyIntent>,
    pub publication_intents: Vec<PublicationIntent>,
    pub pending_obligations: Vec<PendingObligation>,
    /// The subject's explicit decisions about external effects whose
    /// outcome is unknown (X11). Each one names a case that was
    /// carried into this step's S0; the Store refuses a case the step never
    /// saw. Absent in decisions committed before schema 9.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unknown_acknowledgements: Vec<crate::evidence::ReconciliationAcknowledgement>,
    /// The subject's own attention decision (免打扰). off →
    /// active → off, with the applicable sources and the end/review
    /// condition kept durable. It changes selection, not history.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_policy: Option<AttentionPolicy>,
    pub evidence_refs: Vec<ObjectRef>,
    pub successor_step_id: EntityId,
}

/// The direction of one dialogue message between the subject and a child.
#[derive(schemars::JsonSchema, Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DialogueDirection {
    /// The subject asks a child, or answers a child's question.
    #[default]
    ToChild,
    /// A child asked the subject; the question waits for a subject step.
    ToSubject,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DialogueIntent {
    pub intent_id: EntityId,
    pub target_task_id: EntityId,
    pub message: String,
    pub in_reply_to: Option<EntityId>,
    pub direction: DialogueDirection,
}

/// The subject's own attention decision.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttentionPolicy {
    pub intent_id: EntityId,
    pub state: AttentionState,
    /// Lifecycle phase. Older rows omit this and derive it from `state`:
    /// `Off` meant active DND and `Active` meant no DND.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<AttentionPhase>,
    /// Ingress sources this decision applies to. Empty means every source.
    pub sources: Vec<String>,
    /// Child tasks this decision applies to. Empty means every task.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<EntityId>,
    /// Explicit exceptions chosen by the subject. An empty/absent rule
    /// penetrates nothing; urgency never grants authority.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub penetration: Option<AttentionPenetration>,
    pub reason: String,
    /// End or review condition of this decision. `None` means the subject
    /// ends it explicitly later; it is never an unbounded silent switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_after: Option<chrono::DateTime<chrono::Utc>>,
    pub created_step_id: EntityId,
}

impl AttentionPolicy {
    pub fn effective_phase(&self) -> AttentionPhase {
        self.phase.unwrap_or(if self.state == AttentionState::Off {
            AttentionPhase::Active
        } else {
            AttentionPhase::Off
        })
    }

    pub fn holds_source(&self, source: &str) -> bool {
        self.effective_phase() == AttentionPhase::Active
            && (self.sources.is_empty() || self.sources.iter().any(|held| held == source))
    }

    pub fn applies_to_task(&self, task_id: Option<EntityId>) -> bool {
        self.tasks.is_empty() || task_id.is_some_and(|task| self.tasks.contains(&task))
    }

    pub fn penetrates(&self, source: &str, task_id: Option<EntityId>) -> bool {
        self.penetration.as_ref().is_some_and(|rule| {
            rule.sources.iter().any(|allowed| allowed == source)
                || task_id.is_some_and(|task| rule.tasks.contains(&task))
        })
    }
}

#[derive(schemars::JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionPhase {
    Off,
    Proposed,
    Active,
    Ending,
}

#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttentionPenetration {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<EntityId>,
}

#[derive(schemars::JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionState {
    Off,
    Active,
}

/// The sealed per-steer record behind one entry of `applied_steering_refs`.
/// Each applied steer is sealed as its own object so S1 can verify, per
/// steer, that the decision cites a real admitted steer submission and the
/// event that carried it was actually selected into this step's S0.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppliedSteeringRecord {
    pub schema_version: u32,
    /// The steer submission key as admitted (`web_input_submissions`).
    pub steer_submission_id: String,
    /// The InboxEvent that carried the steer; must be one of the sealed
    /// plan's selected events.
    pub steer_event_id: EntityId,
    /// The mode read from the steer payload at seal time; S1 re-checks it
    /// against the sealed event payload.
    pub mode: String,
    pub decided_at_step_id: EntityId,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyIntent {
    pub intent_id: EntityId,
    pub kind: PolicyKind,
    pub description: String,
    pub target_revision: Option<u64>,
    /// Typed automatic-KV preferences for a resource-share request. The
    /// description remains the subject's semantic rationale; execution never
    /// infers weights from prose.
    #[serde(default)]
    pub resource_share: Option<ResourceShareChange>,
}

/// The subject's typed input to the automatic KV allocator. Weights are
/// relative rebuild costs, not a fixed main/child ratio or an owner limit.
#[derive(schemars::JsonSchema, Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResourceShareChange {
    #[serde(default)]
    #[schemars(range(min = 1, max = 1000))]
    pub subject_rebuild_weight: Option<u16>,
    #[serde(default)]
    #[schemars(range(min = 1, max = 1000))]
    pub children_rebuild_weight: Option<u16>,
    #[serde(default)]
    pub reset: bool,
}

impl ResourceShareChange {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.reset
            && (self.subject_rebuild_weight.is_some() || self.children_rebuild_weight.is_some())
        {
            return Err("resource_share reset cannot be combined with explicit weights");
        }
        if !self.reset
            && self.subject_rebuild_weight.is_none()
            && self.children_rebuild_weight.is_none()
        {
            return Err("resource_share requires at least one weight or reset=true");
        }
        for weight in [self.subject_rebuild_weight, self.children_rebuild_weight]
            .into_iter()
            .flatten()
        {
            if !(1..=1000).contains(&weight) {
                return Err("resource_share weights must be in 1..=1000");
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyKind {
    ResourceShare,
    UpdatePolicy,
    NetworkPolicy,
    RetentionPolicy,
    InterruptPolicy,
    Participation { spec: crate::output::ParticipationSpec, target: crate::output::PublicationTarget },
    /// The subject's own semantic wait decision.
    SemanticWait { change: SemanticWaitChange },
    /// Explicit retirement of an obligation present in this step’s S0.
    ObligationTerminal { change: ObligationTerminalChange },
}

#[derive(schemars::JsonSchema, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ObligationTerminalState {
    Completed,
    Cancelled,
}

impl ObligationTerminalState {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(schemars::JsonSchema, Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObligationTerminalChange {
    pub obligation_id: EntityId,
    pub state: ObligationTerminalState,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
pub enum ObligationTerminalOutcome {
    Applied,
    Rejected { current_state: ObligationTerminalState, reason: String },
}

/// The exact S1 settlement, stored as JSON in the policy intent’s result_ref.
/// A request or a rejected settlement is never evidence of applied state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObligationTerminalReceipt {
    pub schema_version: u32,
    pub step_id: EntityId,
    pub intent_id: EntityId,
    pub input_plan_ref: ObjectRef,
    pub change: ObligationTerminalChange,
    pub sealed_obligation: PendingObligation,
    pub outcome: ObligationTerminalOutcome,
    pub committed_at: CommitRef,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PublicationIntent {
    pub intent_id: EntityId,
    pub target: crate::output::PublicationTarget,
    pub content: String,
    pub reply_grant_id: Option<EntityId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingObligation {
    pub obligation_id: EntityId,
    pub description: String,
    pub depends_on_task_id: Option<EntityId>,
    pub resume_condition: String,
    /// The input that created this obligation, when it came from one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_event_id: Option<EntityId>,
    /// When the obligation should be looked at again. The subject decides;
    /// this is never a scheduler that wakes the subject by itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub due_at: Option<chrono::DateTime<chrono::Utc>>,
}

#[cfg(test)]
mod reasoning_tests {
    use super::*;

    #[test]
    fn extract_reasoning_reads_openai_sse_json_anthropic_and_absent() {
        let sse = concat!(
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"先检查\"}}]}\n",
            "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"上下文\",\"content\":\"你好\"}}]}\n",
            "data: [DONE]\n"
        );
        assert_eq!(
            extract_reasoning_from_raw_response(sse).as_deref(),
            Some("先检查上下文")
        );
        let stored = concat!(
            r#"{"choices":[{"delta":{"reasoning":"先","reasoning_content":"先"}}]}"#, "\n",
            r#"{"choices":[{"delta":{"reasoning":"想","content":"答复"}}]}"#, "\n",
            r#"{"choices":[],"usage":{"prompt_tokens":18}}"#, "\n[DONE]"
        );
        assert_eq!(extract_reasoning_from_raw_response(stored).as_deref(), Some("先想"));
        let openai_json = r#"{"choices":[{"message":{"content":"ok","reasoning_content":"step 1 -> step 2"}}]}"#;
        assert_eq!(
            extract_reasoning_from_raw_response(openai_json).as_deref(),
            Some("step 1 -> step 2")
        );
        let anthropic = r#"{"content":[{"type":"thinking","thinking":"verify facts"},{"type":"text","text":"answer"}]}"#;
        assert_eq!(
            extract_reasoning_from_raw_response(anthropic).as_deref(),
            Some("verify facts")
        );
        let plain = r#"{"choices":[{"message":{"content":"plain prose only"}}]}"#;
        assert_eq!(extract_reasoning_from_raw_response(plain), None);

        let req = EntityId::new();
        for status in [401u16, 402, 403, 404, 408, 429, 500, 502, 503, 504, 529] {
            let ev = SubjectRetryEvidence {
                request_id: req,
                fact: InferenceRetryFact::ProviderRejected { http_status: status },
            };
            assert!(ev.permits_retry(Some(req)));
        }
        for status in [400u16, 413, 422] {
            let ev = SubjectRetryEvidence {
                request_id: req,
                fact: InferenceRetryFact::ProviderRejected { http_status: status },
            };
            assert!(!ev.permits_retry(Some(req)));
        }
    }

    #[test]
    fn extract_reasoning_handles_variant_fields_sse_details_and_empty_shadowing() {
        // Empty reasoning_content in SSE must not shadow populated `reasoning` or `thinking`.
        let shadowed_sse = concat!(
            r#"{"choices":[{"delta":{"reasoning_content":"","reasoning":"先查台账"}}]}"#, "\n",
            r#"{"choices":[{"delta":{"thinking":"再决定回复"}}]}"#, "\n",
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"lookup","arguments":"{}"}}]}}]}"#, "\n",
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        );
        let obs = inspect_reasoning_from_raw_response(shadowed_sse);
        assert_eq!(obs.text.as_deref(), Some("先查台账再决定回复"));
        assert_eq!(obs.source, ReasoningSource::Reasoning);
        assert_eq!(obs.status(), ReasoningStatus::Present);

        // SSE delta.reasoning_details must be preserved on re-extraction.
        let details_sse = concat!(
            r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.text","text":"步骤A"}]}}]}"#, "\n",
            r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.summary","summary":"->步骤B"}]},"finish_reason":"stop"}]}"#,
        );
        let details_obs = inspect_reasoning_from_raw_response(details_sse);
        assert_eq!(details_obs.text.as_deref(), Some("步骤A->步骤B"));
        assert_eq!(details_obs.source, ReasoningSource::ReasoningDetails);

        // Explicit null/empty reasoning_content vs completely absent field.
        let explicit_null = r#"{"choices":[{"message":{"content":null,"reasoning_content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"dispose","arguments":"{}"}}]}}]}"#;
        let null_obs = inspect_reasoning_from_raw_response(explicit_null);
        assert_eq!(null_obs.text, None);
        assert_eq!(null_obs.status(), ReasoningStatus::ProviderEmpty);

        let absent_sse = concat!(
            r#"{"choices":[{"delta":{"role":"assistant"}}]}"#, "\n",
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"lookup","arguments":"{}"}}]}}]}"#, "\n",
            r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
        );
        let absent_obs = inspect_reasoning_from_raw_response(absent_sse);
        assert_eq!(absent_obs.text, None);
        assert_eq!(absent_obs.status(), ReasoningStatus::ProviderAbsent);

        // Single-frame SSE JSON (no `data:` prefix, single line) must route through SSE delta extraction,
        // while non-streaming `choices[].message` with empty reasoning_content remains ProviderEmpty.
        let single_openai_rc = r#"{"choices":[{"delta":{"reasoning_content":"单帧推理"}}]}"#;
        let obs_s1 = inspect_reasoning_from_raw_response(single_openai_rc);
        assert_eq!(obs_s1.text.as_deref(), Some("单帧推理"));
        assert_eq!(obs_s1.source, ReasoningSource::ReasoningContent);

        let single_openai_details = r#"{"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.text","text":"单帧细节"}]}}]}"#;
        let obs_s2 = inspect_reasoning_from_raw_response(single_openai_details);
        assert_eq!(obs_s2.text.as_deref(), Some("单帧细节"));
        assert_eq!(obs_s2.source, ReasoningSource::ReasoningDetails);

        let single_openai_think = r#"{"choices":[{"delta":{"content":"<think>单帧标签</think>\n正文"}}]}"#;
        let obs_s3 = inspect_reasoning_from_raw_response(single_openai_think);
        assert_eq!(obs_s3.text.as_deref(), Some("单帧标签"));
        assert_eq!(obs_s3.source, ReasoningSource::ContentThinkTag);

        let single_anthropic = r#"{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"单帧A思考"}}"#;
        let obs_s4 = inspect_reasoning_from_raw_response(single_anthropic);
        assert_eq!(obs_s4.text.as_deref(), Some("单帧A思考"));
        assert_eq!(obs_s4.source, ReasoningSource::AnthropicThinking);

        let single_responses = r#"{"type":"response.reasoning_summary_text.delta","delta":"单帧R摘要"}"#;
        let obs_s5 = inspect_reasoning_from_raw_response(single_responses);
        assert_eq!(obs_s5.text.as_deref(), Some("单帧R摘要"));
        assert_eq!(obs_s5.source, ReasoningSource::OpenAiResponses);

        let non_stream_empty = r#"{"choices":[{"message":{"content":"ok","reasoning_content":""}}]}"#;
        let obs_empty_msg = inspect_reasoning_from_raw_response(non_stream_empty);
        assert_eq!(obs_empty_msg.text, None);
        assert_eq!(obs_empty_msg.status(), ReasoningStatus::ProviderEmpty);
    }

    #[test]
    fn split_leading_think_tag_extracts_thought_without_touching_markdown_or_prose() {
        // Leading <think>...</think> with null reasoning_content alongside tool_calls.
        let json_think = r#"{"choices":[{"message":{"content":"<think>\n先核对编号\n</think>\n已查核。","reasoning_content":null,"tool_calls":[{"id":"c1","type":"function","function":{"name":"lookup","arguments":"{}"}}]}}]}"#;
        let obs = inspect_reasoning_from_raw_response(json_think);
        assert_eq!(obs.text.as_deref(), Some("先核对编号"));
        assert_eq!(obs.source, ReasoningSource::ContentThinkTag);
        assert_eq!(
            split_leading_think_tag("<think>\n先核对编号\n</think>\n已查核。"),
            Some(("先核对编号".into(), "已查核。".into()))
        );

        // Streamed <think>...</think> inside delta.content when reasoning_content is absent.
        let sse_think = concat!(
            r#"{"choices":[{"delta":{"content":"<think>先想"}}]}"#, "\n",
            r#"{"choices":[{"delta":{"content":"一步</think>\n"}}]}"#, "\n",
            r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c1","function":{"name":"lookup","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}"#,
        );
        let sse_obs = inspect_reasoning_from_raw_response(sse_think);
        assert_eq!(sse_obs.text.as_deref(), Some("先想一步"));
        assert_eq!(sse_obs.source, ReasoningSource::ContentThinkTag);

        // Never treat Markdown code blocks, inline prose mentions, unclosed tags, or empty tags as reasoning.
        for literal in [
            "这里演示 `<think>示例</think>` 标签写法。",
            "```xml\n<think>code block</think>\n```",
            "    <think>four-space indented code block</think>",
            "\t<think>tab indented code block</think>",
            "<think>unclosed tag without end",
            "<think>\n   \n</think>\n正文不受影响",
        ] {
            assert_eq!(split_leading_think_tag(literal), None, "must ignore: {literal}");
        }

        // Native reasoning_content always wins over literal <think> in content.
        let native_wins = r#"{"choices":[{"message":{"content":"<think>literal</think> prose","reasoning_content":"native thought"}}]}"#;
        let native_obs = inspect_reasoning_from_raw_response(native_wins);
        assert_eq!(native_obs.text.as_deref(), Some("native thought"));
        assert_eq!(native_obs.source, ReasoningSource::ReasoningContent);
    }
}
