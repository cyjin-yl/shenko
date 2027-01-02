//! The S0 boundary: durable raw facts -> committed window -> native payload.
use std::{collections::HashMap, sync::Arc};

use futures::FutureExt;
use serde::{Deserialize, Serialize};
use shenko_broker::request::{InferenceMessage, InferencePart, InferencePayload, ProviderCapabilities};
use shenko_context_policy::{
    Attempt, CONTRACT_VERSION, CallBaseline, CallStatus, CommittedWindow, HistoryItem, HistorySource, ItemKind, ItemRef, ModelCaps,
    Projected, StorageError, StoreHistory, VisionCaps, WindowLedger, estimate_tokens,
};
use shenko_kernel::hooks::HookSnapshot;
use shenko_store::{Store, SubjectContextRef, SubjectHistoryInput};
use shenko_types::{error::ShenkoError, ids::EntityId, object::Digest, task::TaskResult};

use shenko_types::inbox::{InboxEvent, InboxEventKind};
use crate::cognition_hooks::{CognitionDecisions, resolve_cognition};
use crate::loop_runner::{
    SubjectLoopState, SystemPrompt, append_step_context, has_notebook_tool,
    scoped_rejected_input_limit,
    stable_system_prompt_with_frame,
};
use crate::observability::LogSite;

#[path = "subject_attachment.rs"]
pub(crate) mod subject_attachment;
pub(crate) use subject_attachment::revalidated_image_dimensions;
#[path = "native_history.rs"]
mod native_history;

/// The user turn the product adds when a step has no external event. It keeps
/// the thought loop going without inventing an instruction, and behavior
/// evaluation samples this exact sentence.
pub const IDLE_CONTINUATION_PROMPT: &str = "[此刻没有新消息，你可以接着想自己的事]";

/// Project advertised limits into the input budget left after output is reserved.
/// Unknown provider context stays unknown; callers reject an exhausted budget.
///
/// The projected budget keeps an admission margin below the advertised limit.
/// The heuristic estimator (one token per CJK character, one per four other
/// characters) systematically undercounts tool declarations, native
/// tool-call/tool-result JSON, JSON escapes and per-message framing, so a
/// payload that estimates at the advertised limit still arrives above it: the
/// production local binding admitted an estimated 155,479 budget tokens where
/// the engine counted 194,797 input tokens over a 180,000-token ceiling (and
/// an earlier step 171,808 estimated against 225,806 counted). Every budget
/// gate therefore sees only this fraction of the remaining context, and the
/// rest stays headroom the heuristic estimator cannot observe.
const INPUT_ADMISSION_MARGIN_NUM: u64 = 7;
const INPUT_ADMISSION_MARGIN_DEN: u64 = 10;

fn admit_context(available: u32) -> u32 {
    (u64::from(available) * INPUT_ADMISSION_MARGIN_NUM / INPUT_ADMISSION_MARGIN_DEN) as u32
}

pub fn input_model_caps(
    capabilities: &ProviderCapabilities,
    reserved_output_tokens: u32,
) -> Option<ModelCaps> {
    capabilities.max_context_tokens.filter(|limit| *limit > 0).map(|max_context| {
        let max_context = admit_context(max_context.saturating_sub(reserved_output_tokens));
        ModelCaps {
            model_id: capabilities.binding.model().into(),
            max_context,
            vision: capabilities.vision.map(|vision| VisionCaps {
                // The image envelope is counted from the real patch geometry,
                // not from the text heuristic, so it keeps the full room.
                max_image_context: vision.max_image_context.saturating_sub(reserved_output_tokens),
                patch_px: vision.patch_px,
                max_images_per_request: vision.max_images_per_request,
                video_clip_frames: vision.video_clip_frames,
            }),
        }
    })
}

/// The budget a step's input projection works against, with the two
/// admission gates kept distinct. The persistent rejected-input limit and
/// the admitted model budget answer different questions about different
/// quantities: mixing them would compare a calibrated charge against an
/// estimate-derived limit and reject inputs whose calibration legitimately
/// exceeds the heuristic estimate.
struct StepInputCaps {
    /// Caps the projection and the policy window fit against: the admitted
    /// model budget narrowed by the endpoint-scoped persistent rejected-input
    /// limit, when a sealed rejection narrowed this step on the same physical
    /// model endpoint.
    caps: Option<ModelCaps>,
    /// The admitted model budget without the persistent limit. The
    /// calibrated charge is bounded by this alone.
    budget: Option<ModelCaps>,
    /// The endpoint-scoped persistent rejected-input limit for this
    /// (branch, step), sealed from the smallest complete estimate in the
    /// correction chain. Bounds the complete estimate; `None` when no
    /// rejection narrowed this step for the current physical model endpoint.
    persistent_limit: Option<u32>,
    /// The limit is dropped when the input cannot be made smaller.
    best_effort: bool,
}

fn step_input_caps(
    state: &SubjectLoopState,
    capabilities: Option<&ProviderCapabilities>,
    reserved: u32,
) -> Result<StepInputCaps, ShenkoError> {
    let budget = capabilities.and_then(|provider| input_model_caps(provider, reserved));
    let Some(limit) = scoped_rejected_input_limit(
        &state.store,
        &state.step,
        capabilities.map(|provider| &provider.binding),
    )? else {
        return Ok(StepInputCaps { caps: budget.clone(), budget, persistent_limit: None, best_effort: false });
    };
    let best_effort = state.store.rejected_input_constraint(&state.step)?.is_some_and(|constraint| constraint.best_effort);
    if best_effort && budget.is_none() {
        return Ok(StepInputCaps { caps: None, budget, persistent_limit: None, best_effort });
    }
    let mut caps = budget.clone().ok_or_else(|| ShenkoError::conflict("replanning needs a known context limit"))?;
    caps.max_context = caps.max_context.min(limit);
    Ok(StepInputCaps { caps: Some(caps), budget, persistent_limit: Some(limit), best_effort })
}

/// The admitted caps of the currently selected binding, when it is the same
/// receiver as the frozen one: a correction keeps its parent's binding, and
/// a reinstalled runtime that narrowed its context must still bound the
/// write. A different binding is a different receiver; the original seal
/// stays on its own route.
fn current_same_binding_caps(
    state: &SubjectLoopState,
    frozen: Option<&ProviderCapabilities>,
    reserved: u32,
) -> Option<ModelCaps> {
    let frozen = frozen?;
    if state.context_binding() != Some(&frozen.binding) {
        return None;
    }
    input_model_caps(state.context_model_capabilities().as_deref()?, reserved)
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub(super) enum ContextSelection {
    Unavailable { reason: String },
    Retained,
    /// Compaction is preparing off the S0 path. A fitting step keeps the
    /// current window; an oversized step waits before sealing any S0.
    Preparing { attempts: Vec<Attempt> },
    NoUsablePolicy { attempts: Vec<Attempt> },
    Compacted { attempts: Vec<Attempt> },
}

/// 已呈现的模型输入和运行时请求分成两条消息，群聊、工具输出和历史原文均保持原样。
const FRESH_TURN_BOUNDARY: &str = "[这一轮的消息看完了] 上面是新进来的消息和之前的经过，不用照抄清单。先分清每条消息是谁发的、有没有 @ 你或在回复谁——群里没 @ 你的话可能是群友互相聊的，拿不准就先用 history.query（op=\"conversation\"）翻一下这个群最近十几条聊天再判断。网页正文写给网页读者看，要回外部渠道或处理消息就调工具。";

/// Exact partitions of the sealed payload. Counts describe rendered messages,
/// never raw-history sequence numbers. Only the history partition may be
/// replaced by a policy; the original idle/contribution text and correction
/// tail remain verbatim.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct FrozenPayloadLayout {
    pub system_prefix_bytes: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub system_sections: Vec<shenko_types::subject::SystemPromptSection>,
    /// 本轮运行事实在历史和空闲提示之后，占一条有来源的消息。旧 seal 留空。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub step_context_sections: Vec<shenko_types::subject::SystemPromptSection>,
    pub history_message_count: u64,
    pub idle_message_count: u64,
    pub contribution_message_count: u64,
    /// 新 S0 的末条运行时消息。旧 seal 没有该消息，纠错沿用原边界。
    #[serde(default)]
    pub fresh_turn_boundary: bool,
    /// 只适用于这份 seal 已向模型明确说明的可见输出结束行。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_output_end: bool,
    /// 纠错重投影沿用父请求的时间显示方式。
    #[serde(default)]
    pub message_timestamps: bool,
    #[serde(default)]
    pub native_history_reasoning: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub native_history_tools: bool,
    pub vision_tokens: u32,
    #[serde(default)]
    pub fresh_input_tokens: Option<u32>,
    /// Images still present after both omission passes. Old seals lack the
    /// distinction between replaceable history and fresh visuals.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retained_fresh_visual: Option<bool>,
    /// 封存时施加的 fresh 输入预算（省略超出剩余空间的最早 fresh 图片）。
    /// 纠错重投影必须沿用同一预算，才能复现父 seal 的省略集合；旧 seal
    /// 没有该字段，读作 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_fresh_input_tokens: Option<u32>,
}

impl FrozenPayloadLayout {
    pub(super) fn step_context<'a>(&self, payload: &'a InferencePayload) -> Option<&'a str> {
        if self.step_context_sections.is_empty() { return None; }
        let index = self.history_message_count.checked_add(self.idle_message_count)?;
        let message = payload.messages.get(usize::try_from(index).ok()?)?;
        match (message.role.as_str(), message.parts.as_slice()) {
            ("user", [InferencePart::Text { text }]) => Some(text),
            _ => None,
        }
    }

    pub(super) fn partitions(
        &self,
        payload: &InferencePayload,
    ) -> Result<(usize, usize, usize), ShenkoError> {
        let prefix = usize::try_from(self.system_prefix_bytes)
            .map_err(|_| ShenkoError::conflict("frozen system prefix length overflow"))?;
        let history = usize::try_from(self.history_message_count)
            .map_err(|_| ShenkoError::conflict("frozen history message count overflow"))?;
        let contribution_start = self
            .history_message_count
            .checked_add(self.idle_message_count)
            .and_then(|value| value.checked_add(u64::from(!self.step_context_sections.is_empty())))
            .and_then(|value| usize::try_from(value).ok())
            .ok_or_else(|| ShenkoError::conflict("frozen retained message count overflow"))?;
        let contribution_end = contribution_start
            .checked_add(
                usize::try_from(self.contribution_message_count).map_err(|_| {
                    ShenkoError::conflict("frozen contribution message count overflow")
                })?,
            )
            .ok_or_else(|| ShenkoError::conflict("frozen correction tail offset overflow"))?;
        let tail_start = contribution_end.checked_add(usize::from(self.fresh_turn_boundary))
            .ok_or_else(|| ShenkoError::conflict("frozen turn boundary offset overflow"))?;
        if self.idle_message_count > 1 || (self.fresh_turn_boundary && self.idle_message_count != 0)
            || (self.require_output_end && !self.fresh_turn_boundary)
            || prefix > payload.system_prompt.len()
            || !payload.system_prompt.is_char_boundary(prefix)
            || tail_start > payload.messages.len()
            || payload.messages[history..tail_start].iter().flat_map(|message| &message.parts)
                .any(|part| !matches!(part, InferencePart::Text { .. }))
            || payload.messages[tail_start..].iter().any(|message| message.parts.iter().any(|part| match part {
                InferencePart::Text { .. } => false,
                InferencePart::Thinking { .. } => !self.native_history_reasoning || message.role != "assistant",
                InferencePart::ToolCall { .. } => !self.native_history_tools || message.role != "assistant",
                InferencePart::ToolResult { .. } => !self.native_history_tools || message.role != "tool",
                _ => true,
            }))
        {
            return Err(ShenkoError::conflict("invalid frozen payload partitions"));
        }
        if !self.step_context_sections.is_empty() {
            let text = self.step_context(payload).ok_or_else(|| ShenkoError::conflict("missing frozen step context"))?;
            if !shenko_types::subject::SystemPromptSection::covers(&self.step_context_sections, text) {
                return Err(ShenkoError::conflict("invalid step context provenance"));
            }
        }
        let has_image = payload.messages[..history]
            .iter()
            .flat_map(|message| &message.parts)
            .any(InferencePart::is_visual);
        if has_image != (self.vision_tokens > 0) {
            return Err(ShenkoError::conflict(
                "frozen payload vision charge differs from its image partition",
            ));
        }
        Ok((history, contribution_start, tail_start))
    }
}

/// A correction is a new request. A policy may make a new observation of
/// execution facts within the original raw-history boundary, but that is
/// explicitly separate from what the parent seal observed.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct FrozenCorrectionObservation {
    pub parent_input_ref: shenko_types::object::ObjectRef,
    pub parent_source: SubjectContextRef,
    pub new_execution_projection: Option<SubjectContextRef>,
    pub tail_digest: Digest,
    pub tail_message_count: u64,
}

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct FrozenContextInput {
    pub source: SubjectContextRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub obligation_frontier_digest: Option<Digest>,
    pub profile_digest: Digest,
    pub capabilities: Option<Arc<ProviderCapabilities>>,
    pub observed_input_tokens: Option<u32>,
    pub estimated_input_tokens: Option<u32>,
    pub budget_input_tokens: Option<u32>,
    pub trigger_budget_input_tokens: Option<u32>,
    pub budget_provenance: String,
    pub reserved_output_tokens: u32,
    pub unfinished_call_ids: Vec<String>,
    pub token_counter: String,
    pub policy_contract: u32,
    pub selection: ContextSelection,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload_layout: Option<FrozenPayloadLayout>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub correction_observation: Option<FrozenCorrectionObservation>,
}

pub(super) struct PreparedContextInput {
    pub offered_tools: Vec<shenko_types::tool::OfferedTool>,
    pub obligations: Vec<shenko_types::subject::PendingObligation>,
    pub events: Vec<InboxEvent>,
    pub semantic_wait: Option<shenko_types::subject::SemanticWait>,
    pub payload: InferencePayload,
    pub context: FrozenContextInput,
    /// The prepared contributions collected for this step. They are sealed
    /// with the request, so each item's provenance (producer, version,
    /// artifact digest) reaches the raw call record through the seal.
    pub contributions: Vec<serde_json::Value>,
    /// Why each prepared contribution was NOT sent (conflict, expired,
    /// scope mismatch, over budget). An omission is data, not a failure.
    pub contribution_omissions: Vec<serde_json::Value>,
    /// The token cost the contributions charge against this step's budget.
    pub contribution_tokens: u64,
}

fn storage(error: impl std::fmt::Display) -> ShenkoError {
    ShenkoError::storage(error.to_string())
}

/// What the contribution registry returned for this step.
pub(super) struct CollectedContributions {
    pub plan: shenko_context_policy::ContributionPlan,
    /// One model-facing part, resolved from the verified contribution bodies.
    pub material: Option<String>,
}

/// Collect the prepared contributions for this step.
///
/// The registry merges them: identical material collapses, a disagreement is
/// reported, and a producer's failure never throws. An omission carries its
/// own reason and is DATA, not a failure of the step. A missing REQUIRED
/// contribution is the decision point: the step is not admissible without
/// it, so it fails with a typed conflict that names exactly what was
/// missing — never a silent drop.
pub(super) fn collect_contributions(
    store: &Store,
    registry: Option<&shenko_context_policy::ContributionRegistry>,
    scope: &shenko_context_policy::ContributionScope,
    hook_contributions: &[shenko_types::plugin_runtime::ContextContribution],
) -> Result<Option<CollectedContributions>, ShenkoError> {
    if registry.is_none() && hook_contributions.is_empty() {
        // Neither a prepared registry nor any context.collect hook handler
        // supplied contributions for this step.
        return Ok(None);
    }
    let now_ms = chrono::Utc::now().timestamp_millis();
    let mut plan = registry
        .map(|registry| registry.collect(scope, now_ms))
        .unwrap_or_default();
    if !hook_contributions.is_empty() {
        merge_hook_contributions(&mut plan, scope, now_ms, hook_contributions);
    }
    if !plan.missing_required.is_empty() {
        return Err(ShenkoError::conflict(format!(
            "CONTRIBUTION_REQUIRED_MISSING: {}",
            plan.missing_required.join(", ")
        )));
    }
    // The model-facing text of a contribution lives in the CAS document its
    // reference points at, not in the record itself. The document version is
    // read through the registry's own reader, so a newer document is an
    // error rather than a guess.
    let mut material = None::<String>;
    for contribution in &plan.contributions {
        let bytes = store.cas.read_object(&contribution.data.digest)?;
        if bytes.len() as u64 != contribution.data.bytes
            || Digest::blake3(&bytes) != contribution.data.digest
        {
            return Err(ShenkoError::ObjectClosureIncomplete { missing_count: 1 });
        }
        let text = shenko_context_policy::contribution::ContributionPayload::read(&bytes)
            .map_err(|error| ShenkoError::storage(format!("CONTRIBUTION_PAYLOAD_INVALID: {error}")))?;
        match &mut material {
            Some(material) => { material.push('\n'); material.push_str(&text); }
            None => { material = Some(format!("[prepared contributions]\n{text}")); }
        }
    }
    // An omitted reading is a fact about this request: an expired time
    // reading means there is no current time here, not that nothing was
    // ever prepared. The sealed plan records it; the subject reads it too.
    const MAX_LISTED_OMISSIONS: usize = 6;
    if !plan.omitted.is_empty() {
        let mut lines = String::from("[未注入的上下文材料] 以下准备好的材料本轮没有送到你这里：");
        for omission in plan.omitted.iter().take(MAX_LISTED_OMISSIONS) {
            lines.push_str(&format!("\n- {}：{}", omission.key, omission.reason));
        }
        if plan.omitted.len() > MAX_LISTED_OMISSIONS {
            lines.push_str(&format!("\n- 另有 {} 条未列出。", plan.omitted.len() - MAX_LISTED_OMISSIONS));
        }
        match &mut material {
            Some(material) => { material.push('\n'); material.push_str(&lines); }
            None => { material = Some(format!("[prepared contributions]\n{lines}")); }
        }
    }
    Ok(Some(CollectedContributions { plan, material }))
}

/// Merge contributions returned by `HookPointId::CONTEXT_COLLECT` handlers into
/// the step's contribution plan under the kernel's single conflict/scope/expiry
/// rules, without naming or coupling to any concrete plugin.
fn merge_hook_contributions(
    plan: &mut shenko_context_policy::ContributionPlan,
    scope: &shenko_context_policy::ContributionScope,
    now_ms: i64,
    hook_contributions: &[shenko_types::plugin_runtime::ContextContribution],
) {
    use shenko_context_policy::contribution::omission_record;
    use shenko_kernel::contribution::{CONTRIBUTION_CONFLICT, same_contribution};
    use shenko_types::plugin_runtime::ContributionSlot;

    let mut required_keys: Vec<(ContributionSlot, String)> = Vec::new();
    let mut conflicted_keys: Vec<(ContributionSlot, String)> = Vec::new();
    for contribution in hook_contributions {
        if contribution.scope != *scope {
            plan.omitted.push(omission_record(
                contribution,
                "scope_mismatch",
                format!(
                    "prepared for scope {:?}, requested {:?}",
                    contribution.scope, scope
                ),
            ));
            continue;
        }
        if contribution.required
            && !required_keys
                .iter()
                .any(|(slot, key)| *slot == contribution.slot && key == &contribution.key)
        {
            required_keys.push((contribution.slot, contribution.key.clone()));
        }
        if contribution.is_expired(now_ms) {
            plan.omitted.push(omission_record(
                contribution,
                "expired",
                format!("lifetime {:?} ended before collection", contribution.lifetime),
            ));
            continue;
        }
        if contribution.tokens > contribution.budget_tokens {
            plan.omitted.push(omission_record(
                contribution,
                "budget_exceeded",
                format!(
                    "occupies {} tokens but declared a budget of {}",
                    contribution.tokens, contribution.budget_tokens
                ),
            ));
            continue;
        }
        if conflicted_keys
            .iter()
            .any(|(slot, key)| *slot == contribution.slot && key == &contribution.key)
        {
            plan.omitted.push(omission_record(
                contribution,
                CONTRIBUTION_CONFLICT,
                "different prepared material shares this slot/key",
            ));
            continue;
        }
        if let Some(pos) = plan
            .contributions
            .iter()
            .position(|existing| existing.slot == contribution.slot && existing.key == contribution.key)
        {
            if same_contribution(&plan.contributions[pos], contribution) {
                continue;
            }
            let existing = plan.contributions.remove(pos);
            plan.total_tokens = plan.total_tokens.saturating_sub(existing.tokens);
            plan.omitted.push(omission_record(
                &existing,
                CONTRIBUTION_CONFLICT,
                "different prepared material shares this slot/key",
            ));
            plan.omitted.push(omission_record(
                contribution,
                CONTRIBUTION_CONFLICT,
                "different prepared material shares this slot/key",
            ));
            conflicted_keys.push((contribution.slot, contribution.key.clone()));
            continue;
        }
        let Some(next_total) = plan.total_tokens.checked_add(contribution.tokens) else {
            plan.omitted.push(omission_record(
                contribution,
                "budget_exceeded",
                "the aggregate contribution token count exceeds u64",
            ));
            continue;
        };
        plan.total_tokens = next_total;
        plan.contributions.push(contribution.clone());
    }
    plan.contributions.sort_by(|left, right| {
        let rank = |slot: ContributionSlot| {
            ContributionSlot::ALL
                .iter()
                .position(|known| *known == slot)
                .unwrap_or(usize::MAX)
        };
        rank(left.slot)
            .cmp(&rank(right.slot))
            .then_with(|| left.source.plugin_id.cmp(&right.source.plugin_id))
            .then_with(|| left.key.cmp(&right.key))
    });
    for (slot, key) in required_keys {
        if !plan
            .contributions
            .iter()
            .any(|c| c.slot == slot && c.key == key)
            && !plan.missing_required.contains(&key)
        {
            plan.missing_required.push(key);
        }
    }
}

/// A prepared window can only be adopted against the history it was cut
/// from. Staleness of any binding (source window, model generation, policy
/// epoch, leaf) means this S0's snapshot is no longer the one the candidate
/// verified — re-snapshot, never adopt against a moved source. Storage
/// failures stay storage failures.
fn adopt_error(error: shenko_context_policy::CommitError) -> ShenkoError {
    match error {
        shenko_context_policy::CommitError::Storage(error) => storage(error),
        other => ShenkoError::ResnapshotRequired {
            reason: format!("prepared context window not adoptable: {other}"),
        },
    }
}

#[derive(Clone, PartialEq, Eq)]
struct PreparationSource {
    native_history_reasoning: bool,
    window_id: EntityId,
    model_generation: u64,
    leaf: Option<u64>,
    configuration_revision: u64,
    used_tokens: u32,
    caps: ModelCaps,
    reserved: ModelCaps,
    recompactions: u32,
}

struct PreparedObservation {
    candidate: shenko_context_policy::PreparedCandidate,
    baseline: PreparationBaseline,
}

struct PreparationBaseline {
    source_commit_seq: u64,
    leaf: Option<u64>,
    calls: HashMap<EntityId, (ItemRef, CallStatus)>,
}

enum PreparationFailure {
    Cancelled,
    Policy(shenko_context_policy::PrepareError),
    /// An execution fact the worker read changed before it finished.
    ObservationMoved,
}

type PreparationResult =
    Result<Result<PreparedObservation, PreparationFailure>, tokio::task::JoinError>;

const PREPARER_QUEUED: u8 = 0;
const PREPARER_RUNNING: u8 = 1;
const PREPARER_CANCELLED: u8 = 2;
const PREPARER_FINISHED: u8 = 3;

/// One owned worker. Only the live subject publishes its result; aborting a
/// running blocking task cannot preempt strategy code, but dropping its owner
/// cannot leave a worker that later publishes into the registry.
pub(super) struct ContextPreparer {
    source: PreparationSource,
    stop: tokio_util::sync::CancellationToken,
    state: Arc<std::sync::atomic::AtomicU8>,
    task: Option<tokio::task::JoinHandle<Result<PreparedObservation, PreparationFailure>>>,
    completed: Option<PreparationResult>,
}

impl Drop for ContextPreparer {
    fn drop(&mut self) {
        self.stop.cancel();
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

/// Reports a blocking worker's completion. `JoinHandle::abort` cannot preempt a
/// `spawn_blocking` closure, so without this line a preparer that ran to the
/// end after its owner was dropped is never observed at all.
#[must_use]
struct PreparerCompletion {
    started: std::time::Instant,
    leaf: Option<u64>,
}

impl Drop for PreparerCompletion {
    fn drop(&mut self) {
        // 整段历史已随准备器的局部变量释放。阻塞池会轮换线程，glibc
        // 的不同 arena 可能各自保留一份历史大小的空闲页，直至进程耗尽内存。
        // 在阻塞线程上尽力归还这些页，成功、失败和运行中取消都走这里。
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        // SAFETY: glibc 的 malloc_trim 是线程安全的，不接收指针，仅归还空闲页。
        unsafe {
            libc::malloc_trim(0);
        }
        let elapsed_ms = self.started.elapsed().as_millis() as u64;
        tracing::info!(elapsed_ms, leaf = ?self.leaf,
            "context preparer finished on its blocking worker; an abort cannot preempt it");
    }
}

fn check_preparer_stop() -> Result<(), PreparationFailure> {
    if shenko_context_policy::preparation_cancelled() { return Err(PreparationFailure::Cancelled); }
    Ok(())
}

fn check_preparer_admission(state: &SubjectLoopState) -> Result<(), ShenkoError> {
    if state.subject_stop.is_cancelled() || state.preparation_stop.is_cancelled() {
        // S0 与纠错都已有保留原步骤、放弃本轮投影的路径。
        return Err(ShenkoError::ResnapshotRequired { reason: "context preparation stopped".into() });
    }
    Ok(())
}

fn launch_context_preparer(
    state: &SubjectLoopState,
    source: PreparationSource,
) -> Result<ContextPreparer, ShenkoError> {
    let registry = Arc::clone(&state.context_registry);
    let store = Arc::clone(&state.store);
    let cache = Arc::clone(&state.context_history_cache);
    let stop = state.subject_stop.child_token();
    let worker_stop = stop.clone();
    let host_stop = state.preparation_stop.clone();
    let worker_source = source.clone();
    check_preparer_admission(state)?;
    let state_flag = Arc::new(std::sync::atomic::AtomicU8::new(PREPARER_QUEUED));
    let worker_state = Arc::clone(&state_flag);
    let task = tokio::task::spawn_blocking(move || {
        if worker_state
            .compare_exchange(
                PREPARER_QUEUED,
                PREPARER_RUNNING,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            return Err(PreparationFailure::Cancelled);
        }
        struct FinishGuard(Arc<std::sync::atomic::AtomicU8>);
        impl Drop for FinishGuard {
            fn drop(&mut self) {
                self.0.store(PREPARER_FINISHED, std::sync::atomic::Ordering::Release);
            }
        }
        let _finish = FinishGuard(worker_state);
        shenko_context_policy::with_preparation_stop(
            move || worker_stop.is_cancelled() || host_stop.is_cancelled(),
            || run_context_preparer(&registry, store, &worker_source, cache),
        )
    });
    Ok(ContextPreparer {
        source,
        stop,
        state: state_flag,
        task: Some(task),
        completed: None,
    })
}

fn run_context_preparer(
    registry: &shenko_context_policy::PolicyRegistry,
    store: Arc<Store>,
    source: &PreparationSource,
    cache: Arc<shenko_context_policy::HistoryProjectionCache>,
) -> Result<PreparedObservation, PreparationFailure> {
    // 阻塞池可能排队很久，出队时必须在计时和任何读取之前重新检查。
    check_preparer_stop()?;
    let scope_id = registry.ledger().scope_id();
    let _work = shenko_store::timing::Phase::new("subject.preparer_work");
    let _completion = PreparerCompletion { started: std::time::Instant::now(), leaf: source.leaf };
    let policy_error = |error| {
        PreparationFailure::Policy(shenko_context_policy::PrepareError::Storage(
            storage_message(error),
        ))
    };
    let store = store.cancellable_history_view(shenko_context_policy::preparation_cancelled)
        .map_err(|error| PreparationFailure::Policy(shenko_context_policy::PrepareError::Storage(storage_message(error))))?;
    let history = StoreHistory::with_cache(Arc::clone(&store), scope_id, Arc::new(estimate_tokens), cache)
        .with_native_reasoning(source.native_history_reasoning);
    // Build the call metadata in the owned background worker before the
    // first adoption needs it on S0. Later workers advance only its tail.
    if let Some(leaf) = source.leaf {
        history.call_items(leaf).map_err(|error| PreparationFailure::Policy(
            shenko_context_policy::PrepareError::Storage(error)))?;
    }
    check_preparer_stop()?;
    let observed = RecordingHistory {
        history: BoundedHistory {
            history: &history,
            leaf: source.leaf,
        },
        calls: parking_lot::Mutex::new(HashMap::new()),
        moved: std::sync::atomic::AtomicBool::new(false),
    };
    let candidate = registry.prepare_candidate_with_target(&observed, &source.reserved, source.used_tokens, &source.caps);
    check_preparer_stop()?;
    // The prefix through `leaf` is immutable raw history; only the call
    // statuses it carries can move. Re-reading them after the run proves
    // every status the worker used still holds, so the observation is the
    // state now. Writes elsewhere in the ledger (other subjects, ingress,
    // this subject's own S0) do not touch it and must not discard it.
    if let Some(leaf) = source.leaf
        && let Err(error) = observed.call_items(leaf)
        && !observed.moved.load(std::sync::atomic::Ordering::Relaxed)
    {
        return Err(PreparationFailure::Policy(
            shenko_context_policy::PrepareError::Storage(error)));
    }
    if observed.moved.load(std::sync::atomic::Ordering::Relaxed) {
        return Err(PreparationFailure::ObservationMoved);
    }
    check_preparer_stop()?;
    let before = store.current_commit_seq().map_err(policy_error)?;
    tracing::debug!(source_commit_seq = before, leaf = ?source.leaf,
        call_observations = observed.calls.lock().len(),
        "context policy prepared against a stable execution observation");
    Ok(PreparedObservation {
        candidate: candidate.map_err(PreparationFailure::Policy)?,
        baseline: PreparationBaseline {
            source_commit_seq: before,
            leaf: source.leaf,
            calls: observed.calls.into_inner(),
        },
    })
}

/// 取消排队任务并在有界时间内等待已启动的线程释放读事务。
/// - 若原子状态转换赢得尚未开始的排队任务（QUEUED -> CANCELLED），直接返回，
///   不等待阻塞线程池空出，避免阻塞线程反过来等待主体退出时互等。
/// - 若策略已在运行且超出有界等待仍不响应取消，则转为受监督的后台回收并放弃所有
///   发布权，确保原始退出错误落盘且收件箱按约定关闭。
pub(super) async fn stop_context_preparer(state: &mut SubjectLoopState) {
    let Some(mut preparer) = state.context_preparer.take() else {
        return;
    };
    preparer.stop.cancel();
    let Some(mut task) = preparer.task.take() else {
        return;
    };
    task.abort();
    if preparer.completed.is_some() {
        return;
    }
    if preparer
        .state
        .compare_exchange(
            PREPARER_QUEUED,
            PREPARER_CANCELLED,
            std::sync::atomic::Ordering::AcqRel,
            std::sync::atomic::Ordering::Acquire,
        )
        .is_ok()
        || preparer.state.load(std::sync::atomic::Ordering::Acquire) == PREPARER_FINISHED
    {
        return;
    }
    let wait = state.context_preparer_shutdown_wait;
    match tokio::time::timeout(wait, &mut task).await {
        Ok(Ok(_)) => {}
        Ok(Err(error)) if !error.is_cancelled() => {
            tracing::warn!(%error, "context preparer failed during shutdown");
        }
        Ok(Err(_)) => {}
        Err(_) => {
            let leaf = preparer.source.leaf;
            tracing::warn!(
                timeout_ms = wait.as_millis() as u64,
                ?leaf,
                "context preparer did not yield within shutdown wait; detaching under supervision without late publication"
            );
            tokio::spawn(async move {
                if let Err(error) = task.await
                    && !error.is_cancelled()
                {
                    tracing::warn!(%error, ?leaf, "detached context preparer failed after shutdown");
                }
            });
        }
    }
}

/// Wait without an inference permit or S0 seal. Keep completion until the
/// next projection, which rechecks the live source before admitting it.
pub(super) async fn wait_for_context_preparer(
    state: &mut SubjectLoopState,
    cancel: &tokio_util::sync::CancellationToken,
) {
    if cancel.is_cancelled() {
        stop_context_preparer(state).await;
        return;
    }
    let Some(preparer) = state.context_preparer.as_mut() else {
        return;
    };
    // 投影会消费存好的结果。重复等待同一个已完成的 JoinHandle 会 panic。
    if preparer.completed.is_some() {
        return;
    }
    let Some(task) = preparer.task.as_mut() else {
        return;
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => { stop_context_preparer(state).await; }
        result = task => { preparer.completed = Some(result); }
    }
}

/// What one bounded wait for the owned context preparer concluded.
///
/// Every variant leaves the durable step exactly as it was: this wait never
/// seals an S0, never admits a request and never changes a gate.
pub(super) enum PreparerWait {
    /// The worker finished, had already finished, or was never started.
    Settled,
    /// The subject was cancelled; the worker was released, as it always is.
    Cancelled,
    /// No candidate within the watchdog deadline. The worker keeps running and
    /// stays owned, so the next projection can still adopt its result; the step
    /// is re-run after the backoff. The waited span is reported by the wait
    /// itself, which is the only place that knows it.
    Expired,
}

/// Wait for the owned context preparer under a wall-time bound.
///
/// The unbounded wait above is correct for a correction boundary that is
/// already holding a recorded result. On the S0 path it is a blind spot: the
/// heavy work runs on `spawn_blocking`, which `JoinHandle::abort` cannot
/// preempt, so nothing observes a worker that never finishes.
///
/// This adds only an ending. It never cancels the runtime, never calls
/// `request_recovery`, and never tears the subject down; it reports what it
/// waited for and returns a retryable outcome, so the outer loop runs the same
/// Planned step again.
pub(super) async fn wait_for_context_preparer_bounded(
    state: &mut SubjectLoopState,
    cancel: &tokio_util::sync::CancellationToken,
) -> PreparerWait {
    if cancel.is_cancelled() {
        stop_context_preparer(state).await;
        return PreparerWait::Cancelled;
    }
    let Some(preparer) = state.context_preparer.as_mut() else {
        return PreparerWait::Settled;
    };
    // A projection consumes a stored result; awaiting it twice would panic.
    if preparer.completed.is_some() {
        return PreparerWait::Settled;
    }
    let Some(task) = preparer.task.as_mut() else {
        return PreparerWait::Settled;
    };
    let watchdog = state.context_preparer_watchdog;
    let started = std::time::Instant::now();
    tokio::select! {
        biased;
        _ = cancel.cancelled() => { stop_context_preparer(state).await; return PreparerWait::Cancelled; }
        // The underscore prefix is the select! convention this codebase uses:
        // the macro's expansion rebinds the poll output, and an unprefixed name
        // is a redundant binding that the forced lint reports.
        _result = task => {
            preparer.completed = Some(_result);
            state.context_preparer_backoff = std::time::Duration::ZERO;
            return PreparerWait::Settled;
        }
        _ = tokio::time::sleep(watchdog.timeout) => {}
    }
    let waited = started.elapsed();
    let step_no = state.step.step_no;
    let step_id = state.step.step_id;
    let step_state = state.step.state;
    let (worker_leaf, worker_used_tokens, worker_max_context) = state
        .context_preparer
        .as_ref()
        .map(|preparer| {
            (Some(preparer.source.leaf), preparer.source.used_tokens, preparer.source.caps.max_context)
        })
        .unwrap_or((None, 0, 0));
    tracing::warn!(
        seq = step_no,
        %step_id,
        ?step_state,
        waited_ms = waited.as_millis() as u64,
        timeout_ms = watchdog.timeout.as_millis() as u64,
        ?worker_leaf,
        worker_used_tokens,
        worker_max_context,
        "context preparer exceeded its watchdog deadline; the step stays Planned and is re-run after a backoff"
    );
    // Keep the worker and its result: a candidate that arrives later is still
    // adopted against the same bounded history, so the retry makes progress
    // instead of discarding work that already ran.
    let backoff = state.context_preparer_backoff;
    state.context_preparer_backoff = watchdog.next_backoff(backoff);
    tokio::select! {
        biased;
        _ = cancel.cancelled() => { stop_context_preparer(state).await; return PreparerWait::Cancelled; }
        _ = tokio::time::sleep(backoff) => {}
    }
    PreparerWait::Expired
}

/// Bound the append-only source before selecting/projecting a window. A later
/// append is rejected by the final Store S0 CAS, never silently added here.
#[derive(Clone, Copy)]
pub(super) struct BoundedHistory<'a> {
    history: &'a StoreHistory,
    leaf: Option<u64>,
}

impl<'a> BoundedHistory<'a> {
    pub(super) fn capture(history: &'a StoreHistory) -> Result<Self, ShenkoError> {
        Ok(Self { history, leaf: history.leaf_seq().map_err(storage)? })
    }
}

impl HistorySource for BoundedHistory<'_> {
    fn call_items(&self, through: u64) -> Result<Vec<HistoryItem>, StorageError> {
        match self.leaf {
            Some(leaf) => self.history.call_items(through.min(leaf)),
            None => Ok(Vec::new()),
        }
    }

    fn call_restore_spans(&self, through: u64, baseline: CallBaseline<'_>)
        -> Result<Vec<(u64, u64)>, StorageError> {
        match self.leaf {
            Some(leaf) => self.history.call_restore_spans(through.min(leaf), baseline),
            None => Ok(Vec::new()),
        }
    }

    fn leaf_seq(&self) -> Result<Option<u64>, StorageError> {
        Ok(self.leaf)
    }

    fn read_range(&self, from: u64, to: u64) -> Result<Vec<HistoryItem>, StorageError> {
        match self.leaf {
            Some(leaf) if from <= leaf => self.history.read_range(from, to.min(leaf)),
            _ => Ok(Vec::new()),
        }
    }

    fn read_event(&self, id: EntityId) -> Result<Option<HistoryItem>, StorageError> {
        Ok(self
            .history
            .read_event(id)?
            .filter(|item| self.leaf.is_some_and(|leaf| item.at.seq <= leaf)))
    }
}

fn storage_message(error: impl std::fmt::Display) -> StorageError {
    StorageError(error.to_string())
}

// The policy already reads its required history. Retain only the mutable
// execution states it actually saw, not another copy of that text. The index
// is sized by the rows this preparation read; a fixed count would turn the
// branch's call history into a permanent refusal to ever compact again.

struct RecordingHistory<'a> {
    history: BoundedHistory<'a>,
    calls: parking_lot::Mutex<HashMap<EntityId, (ItemRef, CallStatus)>>,
    moved: std::sync::atomic::AtomicBool,
}

impl RecordingHistory<'_> {
    fn observe(&self, item: &HistoryItem) -> Result<(), StorageError> {
        if shenko_context_policy::preparation_cancelled() {
            return Err(storage_message("context preparation cancelled"));
        }
        let status = match &item.kind {
            ItemKind::ToolCall { status, .. } | ItemKind::ToolResult { status, .. } => *status,
            _ => return Ok(()),
        };
        let mut calls = self.calls.lock();
        match calls.get(&item.at.event_id) {
            Some(previous) if *previous != (item.at, status) => {
                self.moved.store(true, std::sync::atomic::Ordering::Relaxed);
                return Err(storage_message(
                    "execution state changed during policy preparation",
                ));
            }
            Some(_) => {}
            None => {
                calls.insert(item.at.event_id, (item.at, status));
            }
        }
        Ok(())
    }
}

impl HistorySource for RecordingHistory<'_> {
    fn call_items(&self, through: u64) -> Result<Vec<HistoryItem>, StorageError> {
        let items = self.history.call_items(through)?;
        for item in &items { self.observe(item)?; }
        Ok(items)
    }
    fn leaf_seq(&self) -> Result<Option<u64>, StorageError> {
        self.history.leaf_seq()
    }
    fn read_range(&self, from: u64, to: u64) -> Result<Vec<HistoryItem>, StorageError> {
        let items = self.history.read_range(from, to)?;
        for item in &items {
            self.observe(item)?;
        }
        Ok(items)
    }
    fn read_event(&self, id: EntityId) -> Result<Option<HistoryItem>, StorageError> {
        let item = self.history.read_event(id)?;
        if let Some(item) = &item {
            self.observe(item)?;
        }
        Ok(item)
    }
}

/// Adoption uses the worker's execution baseline for the prepared prefix.
/// Later raw events stay live. The final projection uses the live history and
/// the committed baseline to rehydrate any execution states that changed.
struct AdoptionHistory<'a, 'store> {
    history: &'a BoundedHistory<'store>,
    prepared: &'a PreparationBaseline,
}

impl AdoptionHistory<'_, '_> {
    fn restore(&self, item: &mut HistoryItem) -> Result<(), StorageError> {
        if self.prepared.leaf.is_none_or(|leaf| item.at.seq > leaf) {
            return Ok(());
        }
        match &mut item.kind {
            ItemKind::ToolCall { status, .. } | ItemKind::ToolResult { status, .. } => {
                let (at, observed) =
                    self.prepared.calls.get(&item.at.event_id).ok_or_else(|| {
                        storage_message("prepared prefix lacks its execution observation")
                    })?;
                if at != &item.at {
                    return Err(storage_message("prepared raw event identity changed"));
                }
                *status = *observed;
            }
            _ => {}
        }
        Ok(())
    }
}

impl HistorySource for AdoptionHistory<'_, '_> {
    fn call_items(&self, through: u64) -> Result<Vec<HistoryItem>, StorageError> {
        let mut items = self.history.call_items(through)?;
        for item in &mut items { self.restore(item)?; }
        Ok(items)
    }
    fn leaf_seq(&self) -> Result<Option<u64>, StorageError> {
        self.history.leaf_seq()
    }
    fn read_range(&self, from: u64, to: u64) -> Result<Vec<HistoryItem>, StorageError> {
        let mut items = self.history.read_range(from, to)?;
        for item in &mut items {
            self.restore(item)?;
        }
        Ok(items)
    }
    fn read_event(&self, id: EntityId) -> Result<Option<HistoryItem>, StorageError> {
        let mut item = self.history.read_event(id)?;
        if let Some(item) = &mut item {
            self.restore(item)?;
        }
        Ok(item)
    }
}

/// 按模型历史中的原样渲染 tool result。导出 formatter 让行为验收直接评测
/// 主体读取的相同字节，而不是在测试里维护一份副本。
pub fn runtime_tool_result_message(
    call_id: impl std::fmt::Display,
    status: &CallStatus,
    text: &str,
) -> String {
    format!("[runtime tool_result call_id={call_id} status={status:?}]\n{text}")
}

/// 渲染 S0 可选事件边界，按结构化来源/会话分组、使用最小无歧义短前缀（默认 8 位，
/// 同轮碰撞自动扩位）并附带紧凑的历史 deferral 标记。空选择明确禁止 `dispose`。
pub fn selectable_events_prompt<'a>(
    events: impl IntoIterator<
        Item = (
            &'a InboxEvent,
            Option<&'a shenko_store::store::PriorDeferral>,
        ),
    >,
) -> String {
    let items: Vec<_> = events.into_iter().collect();
    let universe: Vec<EntityId> = items.iter().map(|(event, _)| event.event_id).collect();
    selectable_events_prompt_with_universe(items, &universe)
}

/// 与 [`selectable_events_prompt`] 相同，但允许传入包含本轮全部可见候选事件 ID 的
/// 碰撞全集（例如 `plan.events` 中未展示但参与 `dispose` 前缀解析的 ID），保证展示出的
/// 短前缀在本轮解析器中必然唯一无歧义。
pub fn selectable_events_prompt_with_universe<'a>(
    events: impl IntoIterator<
        Item = (
            &'a InboxEvent,
            Option<&'a shenko_store::store::PriorDeferral>,
        ),
    >,
    universe: &[EntityId],
) -> String {
    let items: Vec<_> = events.into_iter().collect();
    if items.is_empty() {
        return "\n[这一轮的新消息] 没有（不用调 dispose）。\n".into();
    }

    struct SelectableBucket {
        key: String,
        label: String,
        entries: Vec<String>,
    }
    fn push_bucket(buckets: &mut Vec<SelectableBucket>, key: String, label: String, entry: String) {
        if let Some(bucket) = buckets.iter_mut().find(|b| b.key == key) {
            bucket.entries.push(entry);
        } else {
            buckets.push(SelectableBucket {
                key,
                label,
                entries: vec![entry],
            });
        }
    }
    fn append_section(out: &mut String, heading: &str, buckets: &[SelectableBucket]) {
        if buckets.is_empty() {
            return;
        }
        out.push_str(heading);
        for bucket in buckets {
            if bucket.entries.len() > 1 {
                out.push_str(&format!(
                    "  · {}（{} 条）：{}\n",
                    bucket.label,
                    bucket.entries.len(),
                    bucket.entries.join(", ")
                ));
            } else {
                out.push_str(&format!("  · {}：{}\n", bucket.label, bucket.entries.join(", ")));
            }
        }
    }

    let mut direct: Vec<SelectableBucket> = Vec::new();
    let mut group_mention_self: Vec<SelectableBucket> = Vec::new();
    let mut other: Vec<SelectableBucket> = Vec::new();
    let mut group_other: Vec<SelectableBucket> = Vec::new();
    let mut has_prior_deferral = false;

    for (event, prior) in &items {
        if prior.is_some() {
            has_prior_deferral = true;
        }
        let short_id = shenko_types::output::minimal_event_id_prefix(event.event_id, universe);
        let rendered = selectable_event_text(&short_id, *prior);
        match event.category() {
            shenko_types::inbox::InboxEventCategory::Direct {
                conversation_key,
                label,
            } => push_bucket(&mut direct, conversation_key, label, rendered),
            shenko_types::inbox::InboxEventCategory::GroupMentionSelf {
                conversation_key,
                label,
            } => push_bucket(&mut group_mention_self, conversation_key, label, rendered),
            shenko_types::inbox::InboxEventCategory::Other {
                conversation_key,
                label,
            } => push_bucket(&mut other, conversation_key, label, rendered),
            shenko_types::inbox::InboxEventCategory::GroupOther {
                conversation_key,
                label,
            } => push_bucket(&mut group_other, conversation_key, label, rendered),
        }
    }

    let mut out = format!(
        "\n[这一轮收到的消息] 共 {} 条（调 dispose 只能填下面列出的 ID，直接填这里显示的短前缀即可，也兼容完整 UUID；选进来只是给你过目，不代表都在跟你说话）：\n",
        items.len()
    );
    let direct_count: usize = direct.iter().map(|b| b.entries.len()).sum();
    if direct_count > 0 {
        append_section(&mut out, &format!("- 直聊/操作台（{direct_count} 条）：\n"), &direct);
    }
    let mention_count: usize = group_mention_self.iter().map(|b| b.entries.len()).sum();
    if mention_count > 0 {
        append_section(
            &mut out,
            &format!("- 群聊 @你（{mention_count} 条，平台结构化提及自身）：\n"),
            &group_mention_self,
        );
    }
    let other_count: usize = other.iter().map(|b| b.entries.len()).sum();
    if other_count > 0 {
        append_section(&mut out, &format!("- 其他来源（{other_count} 条）：\n"), &other);
    }
    let group_other_count: usize = group_other.iter().map(|b| b.entries.len()).sum();
    if group_other_count > 0 {
        let title = if mention_count == 0 { "群聊" } else { "其余群聊" };
        append_section(
            &mut out,
            &format!("- {title}（{group_other_count} 条，按会话分组）：\n"),
            &group_other,
        );
    }
    if has_prior_deferral {
        out.push_str("注：带 [续自/延后自 ...] 标记的是之前已看过的延后消息，不是新来的。\n");
    }
    out
}

/// 渲染一个可选事件短标识；若此 lineage 已呈现过，则附带紧凑的持久 deferral 标记。
/// `None` 表示首次呈现。
pub fn selectable_event_text(
    display_id: impl std::fmt::Display,
    prior: Option<&shenko_store::store::PriorDeferral>,
) -> String {
    let Some(prior) = prior else {
        return display_id.to_string();
    };
    let at = prior
        .step_no
        .map_or_else(|| "前序步骤".to_owned(), |n| format!("step {n}"));
    match prior.reason.as_deref() {
        Some(crate::loop_runner::AUTO_DEFER_REASON)
        | Some(crate::loop_runner::LEGACY_AUTO_DEFER_REASON) => {
            format!("{display_id}[续自 {at}]")
        }
        None => format!("{display_id}[延后自 {at}]"),
        Some(reason) => format!("{display_id}[延后自 {at}：{reason}]"),
    }
}

/// The visible text one accepted ingress event contributes to the model
/// history.
///
/// The header carries the speaker and the reply target the platform actually
/// reported. A local model can only emit a registered `[reply:<kind>:<id>]`
/// control with an account it has seen, so omitting it would make a control
/// that parses correctly yet can never be executed. The channel plugin that
/// owns `source` decides which payload fields name a replyable audience;
/// unknown sources keep the plain `[speaker]` header. This is a projection
/// only: `inbox_event` keeps the untrusted payload verbatim, and an event
/// that declares no account keeps the plain `[speaker]` header.
/// Resolve authoritative, verified identity facts (`admin_facts`, channel
/// `role_grant_ref`, and confirmed/operator `person_claims`) for an inbound
/// channel speaker. Model-inferred `Candidate` claims are never promoted to
/// verified badges.
fn resolve_verified_actor(
    store: &Store,
    agent_id: EntityId,
    envelope: &shenko_types::channel::ChannelEnvelope,
) -> (bool, Option<String>) {
    use shenko_types::contacts::{
        AdminSubjectKind, ClaimSource, PersonClaimKind, PersonClaimState, PlatformAccount,
    };

    let mut is_verified_admin = envelope.actor.role_grant_ref.is_some();
    let user_id = envelope.actor.platform_id.trim();
    if user_id.is_empty() {
        return (is_verified_admin, None);
    }
    let account = PlatformAccount {
        provider: envelope.provider.clone(),
        account: envelope.account.clone(),
        tenant: envelope.tenant.clone().unwrap_or_default(),
        platform_user_id: user_id.to_owned(),
    };
    let acct_key = account.key();
    if !is_verified_admin
        && store
            .admin_fact(agent_id, AdminSubjectKind::PlatformAccount, &acct_key)
            .ok()
            .flatten()
            .is_some_and(|fact| fact.granted)
    {
        is_verified_admin = true;
    }
    let views = store
        .person_by_platform_account(agent_id, &account)
        .unwrap_or_default();
    let verified_view = views.into_iter().find(|view| {
        view.claims.iter().any(|claim| {
            claim.kind == PersonClaimKind::PlatformAccount
                && claim.claim_key == acct_key
                && claim.state != PersonClaimState::Rejected
                && (claim.state == PersonClaimState::Confirmed
                    || matches!(
                        claim.provenance.source,
                        ClaimSource::Operator | ClaimSource::PlatformFact { .. }
                    ))
        })
    });
    let Some(view) = verified_view else {
        return (is_verified_admin, None);
    };
    if !is_verified_admin && view.admin.as_ref().is_some_and(|fact| fact.granted) {
        is_verified_admin = true;
    }
    let is_verified_profile = |claim: &shenko_types::contacts::PersonClaim| {
        claim.kind == PersonClaimKind::Profile
            && claim.state != PersonClaimState::Rejected
            && (claim.state == PersonClaimState::Confirmed
                || matches!(
                    claim.provenance.source,
                    ClaimSource::Operator
                        | ClaimSource::HumanStatement { .. }
                        | ClaimSource::PlatformFact { .. }
                ))
    };
    let display_name = view
        .claims
        .iter()
        .filter(|claim| is_verified_profile(claim) && claim.person_id == view.person_id)
        .max_by_key(|claim| (claim.commit_seq, claim.revision))
        .or_else(|| {
            view.claims
                .iter()
                .filter(|claim| is_verified_profile(claim))
                .max_by_key(|claim| (claim.commit_seq, claim.revision))
        })
        .and_then(|claim| claim.payload.get("display_name"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let relation = view
        .claims
        .iter()
        .filter(|claim| {
            claim.kind == PersonClaimKind::Relationship
                && claim.state != PersonClaimState::Rejected
                && (claim.state == PersonClaimState::Confirmed
                    || matches!(
                        claim.provenance.source,
                        ClaimSource::Operator | ClaimSource::HumanStatement { .. }
                    ))
        })
        .max_by_key(|claim| (claim.commit_seq, claim.revision))
        .and_then(|claim| claim.payload.get("relation"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|rel| !rel.is_empty());
    let person_label = match (display_name, relation) {
        (Some(name), Some(rel)) => Some(format!("{name}（{rel}）")),
        (Some(name), None) => Some(name.to_owned()),
        (None, Some(rel)) => Some(rel.to_owned()),
        (None, None) => None,
    };
    (is_verified_admin, person_label)
}

/// Resolve the structured original author of a quoted/replied inbound message
/// through the owning channel plugin's durable reference ledger. Returns `None`
/// whenever the message carries no structured `reply_to` reference.
pub fn staged_quoted_author(
    payload: &serde_json::Value,
    source: &str,
    channels: &shenko_types::channel::ChannelRegistry,
) -> Option<String> {
    let channel = channels.channel_for_source(source)?;
    let envelope = channel.classify(source, payload).ok()??;
    let has_reply_ref = envelope
        .content
        .reply_to
        .as_deref()
        .is_some_and(|r| !r.trim().is_empty());
    if !has_reply_ref {
        return None;
    }
    channel
        .resolve_quoted_author(&envelope)
        .ok()
        .flatten()
        .map(|author| author.trim().to_owned())
        .filter(|author| !author.is_empty())
}

/// Render an inbound event using the owning channel plugin enriched with
/// authoritative verified identity facts from `store` (without mutating the
/// persisted `InboxEvent` original).
pub fn staged_message_text_for_agent(
    store: &Store,
    agent_id: EntityId,
    payload: &serde_json::Value,
    source: &str,
    channels: &shenko_types::channel::ChannelRegistry,
) -> String {
    if let Some(channel) = channels.channel_for_source(source)
        && let Ok(Some(mut envelope)) = channel.classify(source, payload)
    {
        envelope.actor.person_ref = None;
        let (is_verified_admin, verified_person) =
            resolve_verified_actor(store, agent_id, &envelope);
        if is_verified_admin && envelope.actor.role_grant_ref.is_none() {
            envelope.actor.role_grant_ref = Some("admin-fact".to_owned());
        }
        envelope.actor.person_ref = verified_person;
        if let Ok(text) = channel.staged_text(&envelope) {
            return text;
        }
    }
    staged_message_text(payload, source, channels)
}

pub fn staged_message_text(
    payload: &serde_json::Value,
    source: &str,
    channels: &shenko_types::channel::ChannelRegistry,
) -> String {
    // The owning plugin classifies the payload and renders the model's view
    // of it. A payload that is already the normalized envelope classifies to
    // itself, so the projection is stable across admission and replay.
    if let Some(channel) = channels.channel_for_source(source) {
        // A displaced generation no longer interprets new payloads. The
        // durable raw payload keeps the plain header rather than being
        // re-read by a later plugin or by a handle whose generation is gone.
        if let Ok(Some(envelope)) = channel.classify(source, payload)
            && let Ok(text) = channel.staged_text(&envelope)
        {
            return text;
        }
    }
    let sender = payload.get("sender");
    let who = sender
        .and_then(|sender| sender.get("nickname"))
        .or_else(|| payload.get("nickname"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|who| !who.is_empty())
        .unwrap_or(source);
    let body = ["raw_message", "message", "content", "text"]
        .iter()
        .find_map(|key| payload.get(*key).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| payload.to_string());
    format!("[{who}] {body}")
}

fn stage_input(state: &SubjectLoopState, event: &InboxEvent) -> Result<SubjectHistoryInput, ShenkoError> {
    // A deferred or undisposed input may enter a later step after a projector
    // upgrade or after `contacts bind` updates verified identity / admin facts.
    // Reuse the first durable staged projection verbatim for any matching source
    // delivery so restaging never conflicts with the earlier immutable row.
    if let Some(staged) = state.store.first_subject_input(state.agent_id, event.event_id)?
        && same_source_delivery(&staged_original(&staged.data)?, event)
    {
        return Ok(SubjectHistoryInput {
            event_id: event.event_id,
            event_type: staged.event_type,
            data: serde_json::from_str(&staged.data)?,
        });
    }
    let mut data = serde_json::json!({"v":1, "inbox_event":event});
    let event_type = match (&event.kind, event.source.as_str()) {
        (InboxEventKind::TaskResult, "native-child") => {
            // An inbox claim is not execution evidence. Bind it to the actual T2
            // entry before giving it a tool-result role or an operation link.
            let claimed = TaskResult::deserialize(&event.payload)?;
            let result = state.store.native_task_result(claimed.task_id).map_err(storage)?
                .ok_or_else(|| ShenkoError::conflict("native inbox result has no T2 entry"))?;
            let task = state.store.external_task(result.task_id).map_err(storage)?;
            if task.agent_id != state.agent_id || result.result_id != event.event_id
                || result != claimed
            {
                return Err(ShenkoError::conflict("native inbox result/T2 identity mismatch"));
            }
            data["text"] = serde_json::Value::String(serde_json::to_string(&result)?);
            data["call_id"] = serde_json::json!(result.task_id);
            data["operation_id"] = serde_json::json!(result.operation_id);
            if let Some(facts) = state.store.subject_call_evidence(EntityId(state.head.branch_id.0), result.task_id)? {
                if facts.dispatch_state != "settled" {
                    return Err(ShenkoError::conflict("native task result before intent settlement"));
                }
                data["intent_id"] = serde_json::json!(result.task_id);
            }
            if let Some(call) = state.store.subject_native_call(EntityId(state.head.branch_id.0), result.task_id)? {
                for field in ["native_exchange", "call_id", "tool", "intent_id"] { data[field] = call[field].clone(); }
                data["is_error"] = serde_json::json!(result.outcome != shenko_types::task::TaskOutcome::Succeeded);
                data["evidence"] = serde_json::to_value(&result)?;
            }
            "tool_result"
        }
        (
            InboxEventKind::MediaRevision
            | InboxEventKind::MediaStream
            | InboxEventKind::MediaRecording
            | InboxEventKind::MediaPriority,
            _,
        ) => {
            // Typed media facts render through their own honest contract: the
            // stored effective observation and disposition, never the generic
            // message fallback that would paste raw JSON as chat text.
            data["text"] = serde_json::Value::String(staged_media_text(&event.payload)?);
            "user"
        }
        _ => {
            let web = event.source == shenko_store::web_input::WEB_INPUT_SOURCE;
            let attachments_only = web
                && event.payload.get("content").and_then(serde_json::Value::as_str).is_some_and(|content| content.trim().is_empty());
            // An attachment-only message has no body to quote; the generic
            // fallback would otherwise paste the raw payload.
            let mut text = if attachments_only {
                format!("[{}]", event.source)
            } else {
                staged_message_text_for_agent(
                    &state.store,
                    state.agent_id,
                    &event.payload,
                    &event.source,
                    &state.channels,
                )
            };
            if web {
                text.push_str(&web_attachment_description(&state.store, &event.payload,
                    "（图片；是否传递画面由本轮封存请求的视觉能力与栅格验证决定）")?);
            } else if let Some(quoted_author) =
                staged_quoted_author(&event.payload, &event.source, &state.channels)
            {
                data["quoted_author"] = serde_json::Value::String(quoted_author);
            }
            data["text"] = serde_json::Value::String(text);
            // Untrusted ingress kinds never acquire system/assistant authority.
            "user"
        }
    };
    // Every staged input cites the durable event identity it came from, so a
    // control or reply can bind to the exact fact and two
    // same-source deliveries can be told apart in the model history.
    // Fresh direct native tool results settle automatically as paired
    // `tool_result` messages and do not require manual `dispose`, so omit the
    // `[event <uuid>]` text prefix while keeping `data["inbox_event"]` intact.
    let omit_event_prefix = event_type == "tool_result"
        && state.store.is_direct_native_tool_result(event)
        && state
            .store
            .prior_deferrals(state.agent_id, std::slice::from_ref(&event.event_id))
            .ok()
            .is_none_or(|rows| {
                rows.iter().all(|prior| {
                    crate::loop_runner::is_system_auto_defer_reason(prior.reason.as_deref())
                })
            });
    if !omit_event_prefix {
        let text = data["text"].as_str().unwrap_or_default().to_owned();
        data["text"] = serde_json::Value::String(format!("[event {}] {text}", event.event_id));
    }
    Ok(SubjectHistoryInput { event_id: event.event_id, event_type: event_type.into(), data })
}

/// Bytes of one text attachment shown inline; the rest is reported, not shown.
const INLINE_ATTACHMENT_BYTES: usize = 24 * 1024;

/// What the subject sees of a browser submission's attachments: each one's
/// name, type, size and digest, a text attachment's leading text, and for an
/// image the fact that this inference path carries no image input. Nothing is
/// described that was not read: an image's content is not guessed.
pub fn web_attachments_text(store: &shenko_store::store::Store, payload: &serde_json::Value) -> Result<String, ShenkoError> {
    web_attachment_description(store, payload, "（图片；当前推理路径不传递图像输入，看不到画面）")
}

fn web_attachment_description(
    store: &Store,
    payload: &serde_json::Value,
    image_notice: &str,
) -> Result<String, ShenkoError> {
    use shenko_store::web_attachment::WebAttachment;
    let Some(references) = payload.get("attachment_refs").and_then(serde_json::Value::as_array) else {
        return Ok(String::new());
    };
    let mut text = String::new();
    for (index, reference) in references.iter().enumerate() {
        let attachment: WebAttachment = serde_json::from_value(reference.clone()).map_err(ShenkoError::Serde)?;
        text.push_str(&format!(
            "\n[附件 {}] {} · {} · {} 字节 · {}",
            index + 1,
            attachment.name,
            attachment.media_type,
            attachment.bytes,
            attachment.digest.0
        ));
        if attachment.is_text() {
            let prefix = store.web_attachment_prefix(&attachment, INLINE_ATTACHMENT_BYTES)?;
            let shown = match std::str::from_utf8(&prefix) {
                Ok(all) => all,
                // A cut inside a multi-byte character keeps the valid part.
                Err(error) if error.error_len().is_none() => std::str::from_utf8(&prefix[..error.valid_up_to()]).unwrap_or(""),
                Err(_) => {
                    text.push_str("\n（声明为文本，但内容不是 UTF-8，未内联）");
                    continue;
                }
            };
            text.push_str(&format!("\n```\n{shown}\n```"));
            let rest = attachment.bytes.saturating_sub(shown.len() as u64);
            if rest > 0 {
                text.push_str(&format!("\n（其后还有 {rest} 字节未内联）"));
            }
        } else if attachment.is_image() {
            text.push('\n');
            text.push_str(image_notice);
        } else {
            text.push_str("\n（非文本文件，内容未内联）");
        }
    }
    Ok(text)
}

/// The visible text one durable media ingress event contributes to the model
/// history. Revisions replace the segment's effective text explicitly:
/// superseded/correcting revisions say what they replaced or what stayed
/// effective instead of reading as a second contradictory utterance.
/// Speaker claims keep their confidence and stay provider claims — they never
/// acquire user or admin authority. No text is fabricated: every quoted line
/// is the provider's own committed revision.
fn staged_media_text(payload: &serde_json::Value) -> Result<String, ShenkoError> {
    let event: shenko_types::media::MediaIngressEvent =
        serde_json::from_value(payload.clone()).map_err(ShenkoError::Serde)?;
    Ok(match event {
        shenko_types::media::MediaIngressEvent::StreamOpened {
            stream, descriptor, ..
        } => {
            let label = stream_label(&stream);
            if descriptor.is_empty() {
                format!("[媒体流 {label} 开始]")
            } else {
                format!(
                    "[媒体流 {label} 开始] {}",
                    serde_json::to_string(&descriptor).map_err(ShenkoError::Serde)?
                )
            }
        }
        shenko_types::media::MediaIngressEvent::StreamState {
            stream, state, reason, segments, ..
        } => {
            let label = stream_label(&stream);
            let state_text = match state {
                shenko_types::media::MediaStreamState::Cancelled => "已取消",
                shenko_types::media::MediaStreamState::Disconnected => "连接已断开",
                shenko_types::media::MediaStreamState::Ended => "已结束",
                shenko_types::media::MediaStreamState::Open => "已重新打开",
            };
            let reason = reason
                .as_deref()
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .map(|reason| format!("：{reason}"))
                .unwrap_or_default();
            format!(
                "[媒体流 {label} {state_text}{reason}；已提交 {segments} 个片段，未到达的片段保持空缺]"
            )
        }
        shenko_types::media::MediaIngressEvent::Revision {
            stream, record, prior_effective, ..
        } => {
            let label = stream_label(&stream);
            let timing = record
                .captured_at_ms
                .and_then(|ms| chrono::DateTime::from_timestamp_millis(ms))
                .map(|time| format!(" 采样于{}", time.to_rfc3339()))
                .unwrap_or_default();
            let speaker = record
                .speaker
                .as_ref()
                .map(|claim| speaker_claim_text(claim))
                .unwrap_or_default();
            match record.disposition {
                shenko_types::media::MediaRevisionDisposition::Superseded => {
                    let current = prior_effective
                        .as_ref()
                        .map(|prior| {
                            format!(
                                "当前有效文本仍为第{}版：{}",
                                prior.revision, prior.text
                            )
                        })
                        .unwrap_or_else(|| "当前有效文本未返回".to_string());
                    format!(
                        "[媒体 {label} 片段{} 第{}版·迟到修订（不生效）{timing}{speaker}] {}（{current}；本条保留为原始记录）",
                        record.segment, record.revision, record.text
                    )
                }
                shenko_types::media::MediaRevisionDisposition::FinalCorrection => {
                    let prior_text = prior_effective
                        .as_ref()
                        .map(|prior| prior.text.clone())
                        .unwrap_or_default();
                    format!(
                        "[媒体 {label} 片段{} 第{}版·对已终稿文本的更正{timing}{speaker}] {}（原终稿第{}版：{}）",
                        record.segment,
                        record.revision,
                        record.text,
                        prior_effective.as_ref().map(|prior| prior.revision).unwrap_or(0),
                        prior_text
                    )
                }
                shenko_types::media::MediaRevisionDisposition::Applied
                | shenko_types::media::MediaRevisionDisposition::AppliedSupersedes => {
                    let state = if record.partial { "未定稿" } else { "定稿" };
                    let note = match (
                        record.disposition,
                        prior_effective.as_ref().map(|prior| prior.revision),
                    ) {
                        (
                            shenko_types::media::MediaRevisionDisposition::AppliedSupersedes,
                            Some(prior_revision),
                        ) => format!("，替换第{prior_revision}版"),
                        _ => String::new(),
                    };
                    format!(
                        "[媒体 {label} 片段{} 第{}版·{state}{note}{timing}{speaker}] {}",
                        record.segment, record.revision, record.text
                    )
                }
            }
        }
        // ArchMedia: recording controls and priority inputs render as
        // ordinary durable facts of the same event model. ArchSubject
        // owns this file; these arms are additive and mirror the style above.
        shenko_types::media::MediaIngressEvent::Recording {
            stream, recording, action, ..
        } => {
            let label = stream_label(&stream);
            let action_text = match action {
                shenko_types::media::MediaRecordingAction::Start => "开始",
                shenko_types::media::MediaRecordingAction::Stop => "停止",
            };
            let retention = if recording.scope.retention.is_empty() {
                String::new()
            } else {
                format!(" 保留{}", recording.scope.retention)
            };
            format!(
                "[媒体 {label} 录音{}已{action_text}{retention}；状态{}]",
                recording.recording_id,
                match recording.state {
                    shenko_types::media::MediaRecordingState::Recording => "录音中",
                    shenko_types::media::MediaRecordingState::Stopped => "已停止",
                    shenko_types::media::MediaRecordingState::Failed => "失败",
                },
            )
        }
        shenko_types::media::MediaIngressEvent::Priority { stream, input, .. } => {
            let label = stream_label(&stream);
            let kind_text = match input.kind {
                shenko_types::media::MediaPriorityKind::BargeIn => "打断",
                shenko_types::media::MediaPriorityKind::Interjection => "插话",
                shenko_types::media::MediaPriorityKind::StopPlayback => "停止播音",
                shenko_types::media::MediaPriorityKind::UrgentMessage => "紧急消息",
            };
            let text = input
                .text
                .as_deref()
                .map(str::trim)
                .filter(|text| !text.is_empty())
                .map(|text| format!("：{text}"))
                .unwrap_or_default();
            let reason = input
                .reason
                .as_deref()
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .map(|reason| format!("（{reason}）"))
                .unwrap_or_default();
            format!("[媒体 {label} 优先输入·{kind_text}{text}{reason}]")
        }
    })
}

fn stream_label(stream: &shenko_types::media::MediaStreamDescriptor) -> String {
    format!("{}:{}/{}", stream.provider, stream.account, stream.stream_id)
}

/// One provider speaker claim rendered honestly: tag, confidence, correction
/// and unknown markers, always marked as the provider's claim.
fn speaker_claim_text(claim: &shenko_types::media::MediaSpeakerClaim) -> String {
    let tag = claim
        .speaker
        .as_deref()
        .map(str::trim)
        .filter(|tag| !tag.is_empty())
        .unwrap_or("未知说话人");
    let confidence = claim
        .confidence
        .map(|value| format!(" 置信{:.2}", value))
        .unwrap_or_default();
    let corrected = if claim.corrected { "·更正" } else { "" };
    let person = claim
        .person_id
        .map(|id| format!(" 声称联系人{id}"))
        .unwrap_or_default();
    let source = claim
        .source
        .as_deref()
        .map(|source| format!(" 由{source}声称"))
        .unwrap_or_else(|| " 由提供者声称".to_string());
    format!("〔{tag}{confidence}{corrected}{person}{source}，非身份授权〕")
}

fn staged_original(data: &str) -> Result<InboxEvent, ShenkoError> {
    let mut data: serde_json::Value = serde_json::from_str(data)?;
    let original = data.get_mut("inbox_event").map(serde_json::Value::take)
        .ok_or_else(|| ShenkoError::conflict("staged original inbox event missing"))?;
    Ok(serde_json::from_value(original)?)
}

fn same_source_delivery(left: &InboxEvent, right: &InboxEvent) -> bool {
    left.event_id == right.event_id && left.kind == right.kind
        && left.payload == right.payload && left.source == right.source
}

fn json_tokens(value: &impl serde::Serialize) -> u32 {
    serde_json::to_string(value).map_or(u32::MAX, |json| estimate_tokens(&json))
}

fn tool_envelope_tokens(payload: &InferencePayload) -> u32 {
    let tools = if payload.tools.is_empty() { 0 } else { json_tokens(&payload.tools) };
    if payload.native_options.is_empty() { tools } else {
        tools.saturating_add(json_tokens(&payload.native_options))
    }
}

pub(super) fn estimate_payload_tokens(payload: &InferencePayload, vision_tokens: u32) -> Option<u32> {
    let mut estimate = estimate_tokens(&payload.system_prompt).saturating_add(tool_envelope_tokens(payload));
    let mut has_image = false;
    for part in payload.messages.iter().flat_map(|message| &message.parts) {
        match part {
            InferencePart::Text { text } | InferencePart::Thinking { text } => estimate = estimate.saturating_add(estimate_tokens(text)),
            InferencePart::Image { .. } | InferencePart::Video { .. } => has_image = true,
            InferencePart::ToolCall { .. } | InferencePart::ToolResult { .. }
            | InferencePart::Document { .. } | InferencePart::Citation { .. } | InferencePart::SearchResult { .. } => {
                estimate = estimate.saturating_add(json_tokens(part));
            }
        }
    }
    if has_image {
        (vision_tokens > 0).then(|| estimate.saturating_add(vision_tokens))
    } else {
        Some(estimate)
    }
}

pub(super) struct PayloadProjectionOptions<'a> {
    pub(super) caps: Option<&'a ModelCaps>,
    pub(super) max_tokens: Option<u64>,
    pub(super) idle_text: Option<&'a str>,
    pub(super) message_timestamps: bool,
    pub(super) native_history_reasoning: bool,
    pub(super) native_history_tools: bool,
    /// Upper bound for the complete fresh-input charge (fresh text plus
    /// retained fresh vision). `None` leaves the fresh material
    /// unconstrained beyond the per-request image count cap.
    pub(super) max_fresh_input_tokens: Option<u32>,
}

/// Reserve context headroom for model output. When `max_tokens` is explicitly
/// capped (`Some`), the reservation equals that cap; when unbounded (`None`,
/// omitted on OpenAI-compatible wire payloads), reserve `DEFAULT_MAX_OUTPUT_TOKENS`
/// (clamped below `max_context / 4` on tiny test contexts so input space never
/// underflows).
pub(super) fn reserved_output_tokens_for(
    max_tokens: Option<u64>,
    capabilities: Option<&shenko_broker::request::ProviderCapabilities>,
) -> Result<u32, ShenkoError> {
    match max_tokens {
        Some(limit) => u32::try_from(limit)
            .map_err(|_| ShenkoError::conflict("output reservation exceeds token budget type")),
        None => {
            let default_reserve = u32::try_from(crate::loop_runner::DEFAULT_MAX_OUTPUT_TOKENS)
                .unwrap_or(8192);
            Ok(match capabilities.and_then(|c| c.max_context_tokens) {
                Some(ctx) if ctx <= default_reserve => (ctx / 4).max(1),
                _ => default_reserve,
            })
        }
    }
}

struct ProjectedPayload {
    payload: InferencePayload,
    unfinished_call_ids: Vec<String>,
    payload_layout: FrozenPayloadLayout,
}

fn project_payload(
    store: &Store,
    scope: EntityId,
    (window, ledger): (&CommittedWindow, &WindowLedger),
    history: &dyn HistorySource,
    base_system_prompt: String,
    fresh_ids: &[EntityId],
    options: PayloadProjectionOptions<'_>,
) -> Result<ProjectedPayload, ShenkoError> {
    let PayloadProjectionOptions { caps, max_tokens, idle_text, message_timestamps, native_history_reasoning, native_history_tools, max_fresh_input_tokens } = options;
    let system_prefix_bytes = base_system_prompt.len() as u64;
    let mut system_prompt = base_system_prompt;
    let mut system_sections = Vec::new();
    let mut messages = Vec::new();
    let mut unfinished = std::collections::BTreeSet::new();
    let mut attachments = subject_attachment::AttachmentProjection::new(store, scope, caps);
    let mut attachment_tokens = 0_u32;
    let mut frame_tokens = 0_u32;
    let mut emitted_images: Vec<(usize, usize, bool, bool, u32)> = Vec::new();
    let mut turn_pictures: Vec<(InferencePart, bool, u32)> = Vec::new();
    // Policy derivatives may summarize old experience, but never constitute
    // first presentation of a pending input. Keep the derivative's provenance
    // and follow it with the pending raw bodies in their original order.
    // This is a subject delivery invariant, independent of installed policies.
    let mut fresh_items = std::collections::BTreeMap::new();
    for id in fresh_ids {
        let item = history.read_event(*id).map_err(storage)?
            .ok_or_else(|| ShenkoError::conflict("pending raw input missing from bounded history"))?;
        fresh_items.insert(item.at.seq, item);
    }
    let mut fresh_text_tokens = 0_u32;
    let mut fresh_vision_tokens;
    let mut counted_fresh = std::collections::BTreeSet::new();
    let mut projection = Vec::new();
    for projected in ledger.project(window, history).map_err(storage)? {
        let range = match &projected {
            Projected::Note { from, to, .. } | Projected::Frame { from, to, .. }
                if fresh_items.range(*from..=*to).next().is_some() => Some((*from, *to)),
            _ => None,
        };
        projection.push(projected);
        if let Some((from, to)) = range {
            projection.extend(fresh_items.range(from..=to).map(|(_, item)| Projected::Event(item.clone())));
        }
    }
    // Cross-step deduplication reuses an undisposed input's original raw row.
    // If a compaction/rollover window starts strictly after that original seq
    // without a covering note/frame, surface the pending raw item explicitly so
    // it remains visible until disposed.
    let mut projected_ids: std::collections::HashSet<_> = projection
        .iter()
        .filter_map(|item| match item {
            Projected::Event(event) => Some(event.at.event_id),
            _ => None,
        })
        .collect();
    for item in fresh_items.values() {
        if projected_ids.insert(item.at.event_id) {
            projection.push(Projected::Event(item.clone()));
        }
    }
    let projection = crate::own_time::fold_repeated_waiting(fold_runtime_error_facts(projection), fresh_ids);
    let fresh_set: std::collections::HashSet<_> = fresh_ids.iter().copied().collect();
    let mut missing = fresh_set.clone();
    for item in &projection {
        if let Projected::Event(item) = item { missing.remove(&item.at.event_id); }
    }
    if !missing.is_empty() {
        return Err(ShenkoError::conflict("pending raw input absent from projection; no dispatch"));
    }
    let mut native_messages = native_history::NativeMessages::collect(&projection, history, Some((store, scope)), &fresh_set, native_history_tools)?;
    fresh_text_tokens = fresh_text_tokens.saturating_add(native_messages.fresh_tokens());
    for (index, projected) in projection.into_iter().enumerate() {
        match projected {
            Projected::Event(item) => {
                let fresh = fresh_items.get(&item.at.seq).is_some_and(|fresh| fresh.at.event_id == item.at.event_id);
                let original = if matches!(&item.kind, ItemKind::User | ItemKind::ToolResult { .. }) {
                    attachments.original_input(item.at)?
                } else { None };
                let (attachment_parts, image_charges) = match (&item.kind, &original) {
                    (ItemKind::User, Some(event)) => attachments.project(event)?,
                    (_, Some(event)) => attachments.project_tool_images(event.payload.get("result"))?,
                    (_, None) => (Vec::new(), Vec::new()),
                };
                let image_tokens = image_charges
                    .iter()
                    .try_fold(0_u32, |acc, &c| acc.checked_add(c))
                    .ok_or_else(|| ShenkoError::conflict("projected attachment charge overflow"))?;
                attachment_tokens = attachment_tokens.checked_add(image_tokens)
                    .ok_or_else(|| ShenkoError::conflict("projected attachment charge overflow"))?;
                if fresh {
                    // These exact raw bodies must survive every later window.
                    counted_fresh.insert(item.at.event_id);
                }
                match &item.kind {
                    ItemKind::ToolCall { call_id, status, .. } | ItemKind::ToolResult { call_id, status }
                        if status.is_unfinished() => { unfinished.insert(call_id.clone()); }
                    _ => {}
                }
                if let Some(batch) = native_messages.take(index) {
                    // A tool message holds text. The pictures of a turn follow
                    // its last answer, where the calls and answers are complete.
                    turn_pictures.extend(attachment_parts.into_iter().scan(image_charges.into_iter(), |charges, part| {
                        let charge = if part.is_visual() { charges.next().unwrap_or(0) } else { 0 };
                        Some((part, fresh, charge))
                    }));
                    if !batch.is_empty() {
                        messages.extend(batch);
                        if !turn_pictures.is_empty() {
                            let mut parts = Vec::with_capacity(turn_pictures.len());
                            for (part, fresh, charge) in turn_pictures.drain(..) {
                                if part.is_visual() { emitted_images.push((messages.len(), parts.len(), false, fresh, charge)); }
                                parts.push(part);
                            }
                            messages.push(InferenceMessage { role: "user".into(), parts });
                        }
                    }
                    continue;
                }
                let (role, text) = match item.kind {
                    ItemKind::System => {
                        system_prompt.push_str("\n\n");
                        system_prompt.push_str(&item.text);
                        system_sections.push(shenko_types::subject::SystemPromptSection {
                            label: "历史系统事件".into(), source: item.at.event_id.to_string(), end_byte: system_prompt.len(),
                        });
                        continue;
                    }
                    ItemKind::User => {
                        let mut text = item.text;
                        if message_timestamps && let Some((label, at)) = original.as_ref().and_then(InboxEvent::message_time) {
                            let at = at.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true);
                            text = format!("[{label} {at}] {text}");
                        }
                        ("user", text)
                    }
                    ItemKind::AssistantReasoning => {
                        messages.push(InferenceMessage { role: "assistant".into(), parts: vec![InferencePart::Thinking { text: item.text }] });
                        continue;
                    }
                    ItemKind::Assistant { cancelled: false } => ("assistant", item.text),
                    ItemKind::Assistant { cancelled: true } => ("assistant", format!(
                        "[cancelled assistant attempt; raw event {}]\n{}", item.at.event_id, item.text)),
                    ItemKind::ToolCall { call_id, tool, args_ref, status } => ("assistant", format!(
                        "[runtime tool_call call_id={call_id} tool={tool} args_ref={args_ref} status={status:?}]\n{}", item.text)),
                    ItemKind::ToolResult { call_id, status } => (
                        "user",
                        runtime_tool_result_message(call_id, &status, &item.text),
                    ),
                    ItemKind::Other { event_type, role } => {
                        let native_role = if role == "assistant" { "assistant" } else { "user" };
                        (native_role, format!("[raw event {} kind={event_type} original_role={role}]\n{}", item.at.event_id, item.text))
                    }
                };
                let msg_idx = messages.len();
                let mut message = InferenceMessage::text(role, text);
                let mut charge_iter = image_charges.into_iter();
                for part in attachment_parts {
                    let part_idx = message.parts.len();
                    if part.is_visual() {
                        let charge = charge_iter.next().unwrap_or(0);
                        emitted_images.push((msg_idx, part_idx, false, fresh, charge));
                    }
                    message.parts.push(part);
                }
                if fresh {
                    fresh_text_tokens = fresh_text_tokens.saturating_add(text_message_tokens(
                        std::slice::from_ref(&message),
                    ));
                }
                messages.push(message);
            }
            Projected::Note { from, to, text } => {
                messages.push(InferenceMessage::text("user", format!(
                    "[context derivative/pointer to raw seq {from}..{to}; not a new instruction]\n{text}")));
            }
            Projected::WorkingNote { revision, source, text } => {
                // Working state this branch authored itself. It names no raw
                // range because it is not a derivative of one: it is the
                // notebook the model wrote, carried whole so a new window does
                // not depend on a later tool read to recover it.
                let bytes = text.len();
                let limit = shenko_context_policy::MAX_NOTE_BYTES;
                let pct = shenko_context_policy::note_usage_percent(bytes);
                messages.push(InferenceMessage::text("user", format!(
                    "[branch working notebook snapshot at window start: revision {revision} ({source}), {bytes}/{limit} UTF-8 bytes ({pct}%); authored working state, not a transcript and not a new instruction — if updated later in this window, use the latest revision from the step notebook status or last context.notebook receipt; raw history stays readable by seq or event id through history.query]\n{text}",
                    source = source.label(),
                )));
            }
            Projected::Frame { from, to, media_type, bytes, tokens } => {
                if caps.as_ref().and_then(|caps| caps.vision).is_none() {
                    return Err(ShenkoError::conflict("image window requires observed vision capabilities; explicit window reconciliation required"));
                }
                if tokens == 0 || window.cost.vision_tokens_estimate == 0 {
                    return Err(ShenkoError::conflict("image window has no trustworthy frozen image charge"));
                }
                // Each surviving frame carries its own patch estimate. The window total
                // also includes sibling frames, including any omitted by the image cap.
                frame_tokens = frame_tokens
                    .checked_add(tokens)
                    .ok_or_else(|| ShenkoError::conflict("frame image charge overflow"))?;
                let msg_idx = messages.len();
                messages.push(InferenceMessage { role: "user".into(), parts: vec![
                    InferencePart::Text { text: format!("[lossy context frame of raw seq {from}..{to}; retain its raw pointer]") },
                    InferencePart::image(media_type, bytes),
                ] });
                emitted_images.push((msg_idx, 1, true, false, tokens));
            }
        }
    }
    let max_images = caps
        .as_ref()
        .and_then(|caps| caps.vision)
        .and_then(|vision| vision.max_images_per_request)
        .filter(|limit| *limit > 0);
    if let Some(max_images) = max_images {
        fresh_vision_tokens = enforce_max_images_per_request(
            &mut messages,
            max_images,
            &emitted_images,
            &mut frame_tokens,
            &mut attachment_tokens,
        );
    } else {
        fresh_vision_tokens = emitted_images
            .iter()
            .filter(|(_, _, _, fresh, _)| *fresh)
            .try_fold(0_u32, |tokens, (_, _, _, _, charge)| tokens.checked_add(*charge))
            .ok_or_else(|| ShenkoError::conflict("fresh image charge overflow"))?;
    }
    if let Some(budget) = max_fresh_input_tokens {
        fresh_vision_tokens = enforce_fresh_input_token_budget(
            &mut messages,
            &emitted_images,
            fresh_text_tokens,
            fresh_vision_tokens,
            budget,
            &mut frame_tokens,
            &mut attachment_tokens,
        );
    }
    let retained_fresh_visual = emitted_images.iter().any(|&(message, part, _, fresh, _)| {
        fresh && messages[message].parts[part].is_visual()
    });
    if counted_fresh.len() != fresh_ids.len() {
        return Err(ShenkoError::conflict(
            "pending raw input image charge differs from its first presentation; no dispatch",
        ));
    }
    // A completed assistant turn is history, not an assistant prefill. Fresh
    // user inputs and tool results already end in a user-role turn; historical
    // users elsewhere in the window cannot request this next generation.
    let history_message_count = messages.len() as u64;
    if let Some(idle_text) = idle_text
        && messages.last().is_none_or(|message| message.role == "assistant")
    {
        messages.push(InferenceMessage::text("user", idle_text));
    }
    let idle_message_count = messages.len() as u64 - history_message_count;
    let payload = InferencePayload { system_prompt, messages, max_tokens,
        tools: Vec::new(), native_options: Default::default() };
    let image_charge = frame_tokens.checked_add(attachment_tokens)
        .ok_or_else(|| ShenkoError::conflict("combined image charge overflow"))?;
    let vision_tokens = if payload.messages.iter().flat_map(|message| &message.parts)
        .any(InferencePart::is_visual) { image_charge } else { 0 };
    Ok(ProjectedPayload {
        payload,
        unfinished_call_ids: unfinished.into_iter().collect(),
        payload_layout: FrozenPayloadLayout {
            system_sections, step_context_sections: Vec::new(), system_prefix_bytes, history_message_count, idle_message_count,
            contribution_message_count: 0, fresh_turn_boundary: false, require_output_end: false, message_timestamps, native_history_reasoning, native_history_tools,
            vision_tokens,
            retained_fresh_visual: Some(retained_fresh_visual),
            fresh_input_tokens: Some(fresh_text_tokens.saturating_add(fresh_vision_tokens)),
            max_fresh_input_tokens,
        },
    })
}

fn omitted_image_notice(max_images: u32, omitted: usize) -> String {
    format!(
        "[较早的图片未附上] 当前模型一次最多看 {max_images} 张图，这轮只留了最新的 {max_images} 张，更早的 {omitted} 张没传进来（文字标注还在旁边，但这轮看不到画面）。"
    )
}

/// Fresh-input budget notice: a burst of large images made the fresh
/// material alone exceed the admitted context. Unlike the per-request
/// count cap, the omitted count depends on token charge, so the notice
/// states the mechanism without counts.
fn omitted_image_budget_notice() -> &'static str {
    "[部分图片未附上] 这轮上下文篇幅不够放进全部图片，已经省掉了几张较早的图防超限（文字标注还在旁边，但这轮看不到画面）。"
}

/// Omits the oldest still-present fresh images (in place, with the same
/// notice mechanism as the per-request count cap) until the complete fresh
/// charge (`fresh_text_tokens + retained fresh vision charge`) fits
/// `budget`. Historical image charges stay with the replaceable history
/// and never count toward the budget. Returns the retained fresh vision
/// charge; each dropped charge is replaced by its notice estimate.
fn enforce_fresh_input_token_budget(
    messages: &mut [InferenceMessage],
    emitted_images: &[(usize, usize, bool, bool, u32)],
    fresh_text_tokens: u32,
    mut fresh_vision_tokens: u32,
    budget: u32,
    frame_tokens: &mut u32,
    attachment_tokens: &mut u32,
) -> u32 {
    if fresh_text_tokens.saturating_add(fresh_vision_tokens) <= budget {
        return fresh_vision_tokens;
    }
    let notice = omitted_image_budget_notice();
    let notice_tokens = estimate_tokens(notice);
    for &(msg_idx, part_idx, is_frame, fresh, charge) in emitted_images {
        if fresh_text_tokens.saturating_add(fresh_vision_tokens) <= budget {
            // Every retained fresh image is already charged; stopping here
            // keeps the newest images within the budget.
            break;
        }
        if !fresh {
            continue;
        }
        if let Some(part) = messages
            .get_mut(msg_idx)
            .and_then(|message| message.parts.get_mut(part_idx))
            && part.is_visual()
        {
            *part = InferencePart::Text { text: notice.to_string() };
            fresh_vision_tokens = fresh_vision_tokens
                .saturating_sub(charge)
                .saturating_add(notice_tokens);
            if is_frame {
                *frame_tokens = frame_tokens.saturating_sub(charge);
            } else {
                *attachment_tokens = attachment_tokens.saturating_sub(charge);
            }
        }
    }
    fresh_vision_tokens
}

/// Enforce `max_images_per_request` across all projected messages, keeping the
/// newest `max_images` `InferencePart::Image` parts and replacing older image
/// parts in-place with an explicit omission notice while subtracting their
/// exact frozen vision token charges.
fn enforce_max_images_per_request(
    messages: &mut [InferenceMessage],
    max_images: u32,
    emitted_images: &[(usize, usize, bool, bool, u32)],
    frame_tokens: &mut u32,
    attachment_tokens: &mut u32,
) -> u32 {
    let cap = max_images as usize;
    if cap == 0 || emitted_images.len() <= cap {
        return emitted_images
            .iter()
            .filter(|(_, _, _, fresh, _)| *fresh)
            .try_fold(0_u32, |tokens, (_, _, _, _, charge)| tokens.checked_add(*charge))
            .unwrap_or(u32::MAX);
    }
    let omitted = emitted_images.len() - cap;
    let notice = omitted_image_notice(max_images, omitted);
    let mut fresh_vision_tokens = 0_u32;
    for &(msg_idx, part_idx, is_frame, fresh, charge) in &emitted_images[..omitted] {
        if let Some(part) = messages
            .get_mut(msg_idx)
            .and_then(|message| message.parts.get_mut(part_idx))
            && part.is_visual()
        {
            *part = InferencePart::Text { text: notice.clone() };
            if fresh { fresh_vision_tokens = fresh_vision_tokens.saturating_add(estimate_tokens(&notice)); }
            if is_frame {
                *frame_tokens = frame_tokens.saturating_sub(charge);
            } else {
                *attachment_tokens = attachment_tokens.saturating_sub(charge);
            }
        }
    }
    for &(_, _, _, fresh, charge) in &emitted_images[omitted..] {
        if fresh {
            fresh_vision_tokens = fresh_vision_tokens.saturating_add(charge);
        }
    }
    fresh_vision_tokens
}

/// Enforce `max_images_per_request` directly on an existing sealed payload's
/// messages (used when an operator-reconciled step re-seals S0 under updated
/// image limits). Keeps the newest `max_images` images, replaces older images
/// in-place with the omission notice.
pub(super) fn enforce_max_images_on_messages(
    messages: &mut [InferenceMessage],
    max_images: u32,
) {
    let count = messages.iter().flat_map(|message| &message.parts).filter(|part| part.is_visual()).count();
    let omitted = count.saturating_sub(max_images as usize);
    if omitted == 0 { return; }
    let notice = omitted_image_notice(max_images, omitted);
    for part in messages.iter_mut().flat_map(|message| &mut message.parts).filter(|part| part.is_visual()).take(omitted) {
        *part = InferencePart::Text { text: notice.clone() };
    }
}

fn budget_tokens(current: u32, previous: Option<(u32, u32)>) -> u32 {
    match previous {
        Some((actual, estimate)) =>
            current.max(actual.saturating_add(current.saturating_sub(estimate))),
        None => current,
    }
}

pub(super) struct StableProjection {
    pub(super) payload: InferencePayload,
    unfinished_call_ids: Vec<String>,
    source_commit_seq: u64,
    /// Execution-clock revision captured before projection; the admission
    /// watermark sealed into SubjectContextRef.
    execution_revision: u64,
    payload_layout: FrozenPayloadLayout,
}

pub(super) fn project_payload_stable(
    store: &Store,
    scope: EntityId,
    window: (&CommittedWindow, &WindowLedger),
    history: &BoundedHistory<'_>,
    base_system_prompt: String,
    fresh_ids: &[EntityId],
    options: PayloadProjectionOptions<'_>,
) -> Result<StableProjection, ShenkoError> {
    // 水位线必须早于所有投影读取，准入时从同一点复查直到 CAS 事务。
    let source_commit_seq = store.current_commit_seq()?;
    let (execution_revision, _) = store.context_execution_changes(None)?;
    let ProjectedPayload {
        payload,
        unfinished_call_ids,
        payload_layout,
    } = project_payload(
        store,
        scope,
        window,
        history,
        base_system_prompt,
        fresh_ids,
        options,
    )?;
    let execution_bindings = match history.leaf {
        Some(leaf) => history.history.execution_bindings(leaf).map_err(storage)?,
        None => Default::default(),
    };
    let (current, changed) = store.context_execution_changes(Some(execution_revision))?;
    if current < execution_revision || changed.iter().any(|id| execution_bindings.contains(id)) {
        return Err(ShenkoError::ResnapshotRequired {
            reason: "execution facts changed during projection".into(),
        });
    }
    store.remember_history_bindings(scope, history.leaf, execution_bindings);
    Ok(StableProjection {
        payload,
        unfinished_call_ids,
        source_commit_seq,
        execution_revision,
        payload_layout,
    })
}

/// Bind a window to the actual subject configuration without staging input or
/// calling a model. Preparers use the same binding as the next S0; a later
/// configuration change still invalidates their window through the usual rebind.
pub(super) fn bind_context_profile(state: &SubjectLoopState, stable_prompt: &str, tools: &[serde_json::Value]) -> Result<Digest, ShenkoError> {
    let registry = &state.context_registry;
    let binding = state.context_binding();
    if state.context_model_capabilities().as_ref().is_some_and(|caps| Some(&caps.binding) != binding) {
        return Err(ShenkoError::conflict("context capabilities/provider binding mismatch"));
    }
    let mut profile_digest = Digest::blake3(&serde_json::to_vec(&(
        binding, state.context_model_capabilities(), stable_prompt, tools, state.context_output_budget(),
        "heuristic:cjk-1-other-4@1", CONTRACT_VERSION,
    ))?);
    if let Some(effort) = state.context_effort() {
        // Implicit historical profiles retain their exact digest. An explicit
        // effort is a new semantic profile before any projection/worker runs.
        profile_digest = Digest::blake3(&serde_json::to_vec(&(profile_digest, effort))?);
    }
    let current_generation = registry.ledger().model_generation().map_err(storage)?;
    let profile_matches = registry.ledger().model_profile().map_err(storage)?
        .is_some_and(|(generation, profile)|
            generation == current_generation && profile.as_str() == profile_digest.0.as_str());
    if !profile_matches {
        registry.ledger().current().map_err(storage)?;
        let generation = current_generation
            .checked_add(1).filter(|value| i64::try_from(*value).is_ok())
            .ok_or_else(|| ShenkoError::conflict("context model generation exhausted"))?;
        registry.ledger().rebind_model(generation, &profile_digest.0).map_err(storage)?;
    }
    Ok(profile_digest)
}

struct WindowSelection {
    selection: ContextSelection,
    preparation_error: Option<ShenkoError>,
    recompactions: u32,
}

use shenko_store::ContextRecompactionBoundary;

/// Reserve the stable system prefix and the material outside the policy
/// window. Historical system events are already charged inside the window.
/// Fresh inputs must be presented even when a policy covers them with a note.
fn preparation_reservation(
    payload: &InferencePayload,
    layout: &FrozenPayloadLayout,
    contribution_tokens: u32,
) -> Result<u32, ShenkoError> {
    let (history_end, contribution_start, tail_start) = layout.partitions(payload)?;
    let contribution_end = tail_start - usize::from(layout.fresh_turn_boundary);
    let rendered_contribution = text_message_tokens(&payload.messages[contribution_start..contribution_end]);
    let immutable = layout
        .fresh_input_tokens
        .unwrap_or(0)
        .saturating_add(text_message_tokens(
            &payload.messages[history_end..contribution_start],
        ))
        .saturating_add(rendered_contribution.max(contribution_tokens))
        .saturating_add(text_message_tokens(&payload.messages[contribution_end..]))
        .saturating_add(estimate_tokens(&payload.system_prompt[..layout.system_prefix_bytes as usize]))
        .saturating_add(tool_envelope_tokens(payload));
    Ok(immutable)
}

fn history_room(caps: &ModelCaps, immutable: u32, retained_fresh_visual: bool) -> ModelCaps {
    let mut preparation_caps = caps.clone();
    preparation_caps.max_context = preparation_caps.max_context.saturating_sub(immutable);
    if let Some(vision) = &mut preparation_caps.vision {
        vision.max_image_context = vision.max_image_context.saturating_sub(immutable);
        // A text-only window cannot remove an image from the fresh partition.
        if retained_fresh_visual {
            preparation_caps.max_context = preparation_caps.max_context.min(vision.max_image_context);
        }
    }
    preparation_caps
}

/// 根据已经渲染的历史与实际剩余空间按比例收紧策略容量。即便超额大于
/// 剩余历史预算，只要不可压缩材料还能装下，就允许策略尝试较小的非零窗口。
///
/// 只在额外轮次调用：首轮已经由 `history_room` 给出不可压缩
/// 材料预留后的剩余容量（策略的 mandatory keeps 就在窗口内，按比例再缩会
/// 直接否认一个装得下的窗口）。额外轮次的场景是"已采纳窗口仍使完整载荷
/// 超限"，此时才按已渲染历史与剩余空间收敛。
fn tighten_history_budget(caps: &mut ModelCaps, charged: u32, immutable: u32, limit: u32) {
    let used = u64::from(charged.saturating_sub(immutable).max(1));
    let room = u64::from(limit.saturating_sub(immutable));
    let shrink = |cap: u32| {
        if cap == 0 || room == 0 { 0 } else {
            (u64::from(cap) * room / used).clamp(1, u64::from(cap)) as u32
        }
    };
    caps.max_context = shrink(caps.max_context);
    if let Some(vision) = &mut caps.vision {
        vision.max_image_context = shrink(vision.max_image_context);
    }
}

struct WindowRequest<'a> {
    native_history_reasoning: bool,
    boundary: ContextRecompactionBoundary,
    caps: Option<&'a ModelCaps>,
    immutable: u32,
    retained_fresh_visual: bool,
    trigger: u32,
    input_limit: Option<u32>,
    additional: bool,
}

/// Shared owned preparation/adoption. The supplied history is bounded both
/// here and inside the worker. A caller may reserve immutable material outside
/// the policy window by giving it a smaller preparation capacity.
fn select_context_window(
    state: &mut SubjectLoopState,
    history: &BoundedHistory<'_>,
    window: &mut Arc<CommittedWindow>,
    request: WindowRequest<'_>,
    mut recompactions: u32,
) -> Result<WindowSelection, ShenkoError> {
    // One phase for the whole selection: policy adoption, an existing worker's
    // result and a new worker's launch. A step that never adopted a window was
    // invisible here, so this is the first thing the subject path reports.
    let _selection = shenko_store::timing::Phase::new("subject.context_select");
    let WindowRequest { native_history_reasoning, boundary, caps, immutable, retained_fresh_visual, trigger: trigger_budget_input_tokens, input_limit, additional } = request;
    let Some(caps) = caps else {
        return Ok(WindowSelection {
            selection: ContextSelection::Unavailable {
                reason: "model_context_limit_not_observed".into(),
            },
            preparation_error: None,
            recompactions: 0,
        });
    };
    let reserved = history_room(caps, immutable, retained_fresh_visual);
    let mut preparation_caps = reserved.clone();
    if additional && let Some(limit) = input_limit {
        tighten_history_budget(&mut preparation_caps, trigger_budget_input_tokens, immutable, limit);
    }
    let registry = Arc::clone(&state.context_registry);
    registry
        .observe_pressure(caps, trigger_budget_input_tokens)
        .map_err(storage)?;
    if let Some(available) = input_limit.filter(|limit| trigger_budget_input_tokens > *limit)
        && let Some(policy_revision) = registry.revision_if_empty()
    {
        return Err(ShenkoError::ContextPoliciesMissing {
            projected: trigger_budget_input_tokens, available, policy_revision,
        });
    }
    // Keep a completed owned worker until its candidate is needed; publication
    // and adoption below share its exact execution baseline in this call.
    if !additional && !registry.needs_preparation(caps, trigger_budget_input_tokens) {
        return Ok(WindowSelection {
            selection: ContextSelection::Retained,
            preparation_error: None,
            recompactions,
        });
    }
    check_preparer_admission(state)?;
    let mut preparation_source = PreparationSource {
        native_history_reasoning,
        window_id: window.id,
        model_generation: window.model_generation,
        leaf: history.leaf,
        configuration_revision: registry.configuration_revision(),
        used_tokens: trigger_budget_input_tokens,
        caps: preparation_caps.clone(),
        reserved,
        recompactions,
    };
    // 轮询已有 worker 时核对它实际获准的容量；新一轮的上界只在派生 worker 时收紧。
    if additional && let Some(preparer) = &state.context_preparer {
        preparation_source.caps.max_context = preparation_source.caps.max_context.min(preparer.source.caps.max_context);
        if let Some(vision) = &mut preparation_source.caps.vision {
            vision.max_image_context = vision.max_image_context.min(preparation_source.caps.max_context);
        }
    }
    let completed = state.context_preparer.as_mut().and_then(|preparer| {
        preparer
            .completed
            .take()
            .or_else(|| preparer.task.as_mut().and_then(|task| task.now_or_never()))
    });
    let mut preparation_error = None;
    let mut failed_attempts = Vec::new();
    let mut published_current_source = false;
    let mut prepared_baseline = None;
    if let Some(completed) = completed {
        let preparer = state
            .context_preparer
            .take()
            .ok_or_else(|| ShenkoError::conflict("completed context preparation lost its owner"))?;
        check_preparer_admission(state)?;
        let result = match completed {
            Ok(Err(PreparationFailure::Cancelled)) => return Err(ShenkoError::ResnapshotRequired {
                reason: "context preparer cancelled".into(),
            }),
            Ok(Ok(prepared)) => {
                let result = registry
                    .publish(prepared.candidate)
                    .map_err(shenko_context_policy::PrepareError::Publish);
                published_current_source = result.is_ok() && preparer.source == preparation_source;
                if result.is_ok() {
                    prepared_baseline = Some(prepared.baseline);
                }
                result
            }
            Ok(Err(PreparationFailure::Policy(error))) => Err(error),
            Ok(Err(PreparationFailure::ObservationMoved)) => {
                // A moved call status discards the worker's candidate and the
                // step is silently re-projected. At debug level this is
                // invisible in a production `info` log, which is exactly the
                // shape of the silent spin this PR exists to make visible.
                if let Some(suppressed) =
                    state.log_throttle.admit(LogSite::ObservationMoved, std::time::Instant::now())
                {
                    tracing::info!(seq = state.step.step_no, %suppressed,
                        "context worker observed a moved call status and published no candidate; the step is re-projected");
                }
                return Err(ShenkoError::ResnapshotRequired {
                    reason: "a call status the policy worker read changed during preparation; no candidate published or request sealed".into(),
                });
            }
            Err(error) => {
                tracing::warn!(%error, "context preparer stopped without a candidate");
                if preparer.source == preparation_source {
                    preparation_error = Some(ShenkoError::other(format!(
                        "context preparer failed: {error}"
                    )));
                }
                Ok(())
            }
        };
        if let Err(error) = result {
            tracing::warn!(%error, admitted_input = caps.max_context,
                history_room = preparer.source.reserved.max_context,
                immutable, window_tokens = window.cost.window_tokens,
                window_frames = window.cost.frames, window_vision = window.cost.vision_tokens_estimate,
                correction_revision = boundary.correction_context_revision,
                offered_history = preparer.source.caps.max_context, projected_input = preparer.source.used_tokens,
                "context preparer produced no publishable candidate");
            // Stale candidates are not failures of the new projection. A
            // failed old configuration likewise cannot condemn its successor.
            let stale = matches!(
                &error,
                shenko_context_policy::PrepareError::Publish(
                    shenko_context_policy::PublishError::StaleSource { .. }
                        | shenko_context_policy::PublishError::ModelGenerationChanged { .. }
                        | shenko_context_policy::PublishError::StalePolicy { .. }
                )
            );
            if !stale && preparer.source == preparation_source {
                preparation_error = Some(match &error {
                    shenko_context_policy::PrepareError::Storage(error) => storage(error),
                    shenko_context_policy::PrepareError::Publish(
                        shenko_context_policy::PublishError::Storage(error),
                    ) => storage(error),
                    _ => ShenkoError::conflict(format!("context preparation refused: {error}")),
                });
                if let shenko_context_policy::PrepareError::NoUsablePolicy { attempts } = error {
                    failed_attempts = attempts;
                }
            }
        }
    }
    let selection = {
        // The slow strategy work (history render, policy attempts,
        // window cut) happens OFF the S0 path: a prior step's
        // preparer returned a candidate, or this step launches one.
        // A fitting request can keep the current window; otherwise
        // it waits before S0. Adoption re-verifies scope,
        // source window, model generation, policy epoch and leaf
        // against this exact bounded history.
        let adopted = if let Some(prepared) = &prepared_baseline {
            tracing::debug!(
                source_commit_seq = prepared.source_commit_seq,
                "adopting context policy with its worker execution baseline"
            );
            registry.adopt_prepared(&AdoptionHistory { history, prepared })
        } else {
            registry.adopt_prepared(history)
        }
        .map_err(adopt_error)?;
        match adopted {
            Some((adopted, attempts)) => {
                if let Some(prepared) = &prepared_baseline {
                    tracing::info!(worker_source_commit_seq = prepared.source_commit_seq,
                                worker_leaf = ?prepared.leaf, window_id = %adopted.id,
                                "context window adopted with its worker execution observation");
                }
                *window = Arc::new(adopted);
                ContextSelection::Compacted { attempts }
            }
            None => {
                if published_current_source
                    && registry.last_preparation().is_some_and(|diagnostic| {
                        diagnostic.outcome == shenko_context_policy::PreparationOutcome::Refused
                    })
                {
                    preparation_error = Some(ShenkoError::conflict(
                        "prepared context window was refused for the unchanged source",
                    ));
                }
                if preparation_error.is_some() {
                    ContextSelection::NoUsablePolicy {
                        attempts: failed_attempts,
                    }
                } else {
                    if state.context_preparer.is_none() {
                        check_preparer_admission(state)?;
                        if additional {
                            let (next, cap) = state.store.reserve_subject_context_recompaction(
                                &state.head, boundary,
                                recompactions, window.id, preparation_caps.max_context, published_current_source,
                            )?;
                            recompactions = next;
                            preparation_source.recompactions = next;
                            preparation_source.caps.max_context = cap;
                            if let Some(vision) = &mut preparation_source.caps.vision {
                                vision.max_image_context = vision.max_image_context.min(cap);
                            }
                        }
                        state.context_preparer = Some(launch_context_preparer(state, preparation_source)?);
                    }
                    ContextSelection::Preparing { attempts: Vec::new() }
                }
            }
        }
    };
    // A step that returns Preparing re-runs unchanged after the wait, so an
    // unbounded chain of them is the shape of a silent spin. Report it, bounded
    // per interval, with whether this call launched the worker or is still
    // holding the one from the previous step.
    if matches!(selection, ContextSelection::Preparing { .. })
        && let Some(suppressed) =
            state.log_throttle.admit(LogSite::Preparing, std::time::Instant::now())
    {
        tracing::info!(seq = state.step.step_no, %suppressed,
            worker_owned = state.context_preparer.is_some(),
            used_tokens = trigger_budget_input_tokens,
            "context window not adopted yet; the step waits for its preparer");
    }
    Ok(WindowSelection {
        selection,
        preparation_error,
        recompactions,
    })
}

fn correction_estimate(payload: &InferencePayload, vision_tokens: u32) -> Result<u32, ShenkoError> {
    estimate_payload_tokens(payload, vision_tokens).ok_or_else(|| {
        ShenkoError::conflict(
            "correction budget has no trustworthy frozen image charge; no dispatch",
        )
    })
}

fn text_message_tokens(messages: &[InferenceMessage]) -> u32 {
    messages
        .iter()
        .flat_map(|message| &message.parts)
        .fold(0_u32, |tokens, part| match part {
            InferencePart::Text { text } | InferencePart::Thinking { text } => tokens.saturating_add(estimate_tokens(text)),
            InferencePart::Image { .. } | InferencePart::Video { .. } => tokens,
            _ => tokens.saturating_add(json_tokens(part)),
        })
}

fn correction_limit(caps: Option<&ModelCaps>, payload: &InferencePayload) -> Option<u32> {
    caps.and_then(|caps| {
        if payload
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .any(InferencePart::is_visual)
        {
            caps.image_request_context()
        } else {
            Some(caps.max_context)
        }
    })
}

/// Materialize a policy's new observation within the parent's raw scope/leaf.
/// The caller records this observation separately from the immutable parent
/// seal. No new ingress, persona, contribution, idle text or provider is read.
struct CorrectionProjection<'a> {
    payload: &'a InferencePayload,
    context: &'a FrozenContextInput,
    layout: &'a FrozenPayloadLayout,
}

fn project_correction(
    store: &Store,
    history: &BoundedHistory<'_>,
    (window, ledger): (&CommittedWindow, &WindowLedger),
    parent: &CorrectionProjection<'_>,
    caps: Option<&ModelCaps>,
    tail: &[InferenceMessage],
) -> Result<
    (
        InferencePayload,
        FrozenPayloadLayout,
        SubjectContextRef,
        Vec<String>,
    ),
    ShenkoError,
> {
    let CorrectionProjection {
        payload: parent_payload,
        context: parent_context,
        layout: parent_layout,
    } = parent;
    let (history_end, _, tail_start) = parent_layout.partitions(parent_payload)?;
    let prefix_end = usize::try_from(parent_layout.system_prefix_bytes)
        .map_err(|_| ShenkoError::conflict("frozen system prefix overflow"))?;
    let source_commit_seq = store.current_commit_seq()?;
    let ProjectedPayload { mut payload, unfinished_call_ids: unfinished, payload_layout: mut layout, .. } = project_payload(
        store,
        parent_context.source.scope_id,
        (window, ledger),
        history,
        parent_payload.system_prompt[..prefix_end].to_owned(),
        &parent_context.source.input_raw_event_ids,
        PayloadProjectionOptions {
            caps,
            max_tokens: parent_payload.max_tokens,
            idle_text: None,
            message_timestamps: parent_layout.message_timestamps,
            native_history_reasoning: parent_layout.native_history_reasoning,
            native_history_tools: parent_layout.native_history_tools,
            max_fresh_input_tokens: parent_layout.max_fresh_input_tokens,
        },
    )?;
    if payload.system_prompt != parent_payload.system_prompt {
        return Err(ShenkoError::conflict(
            "correction policy would change frozen system material; explicit reconciliation required; no dispatch",
        ));
    }
    payload
        .messages
        .extend_from_slice(&parent_payload.messages[history_end..tail_start]);
    payload.messages.extend_from_slice(tail);
    payload.max_tokens = parent_payload.max_tokens;
    payload.tools = parent_payload.tools.clone();
    payload.native_options = parent_payload.native_options.clone();
    layout.system_sections.clone_from(&parent_layout.system_sections);
    layout.step_context_sections.clone_from(&parent_layout.step_context_sections);
    layout.fresh_turn_boundary = parent_layout.fresh_turn_boundary;
    layout.require_output_end = parent_layout.require_output_end;
    layout.idle_message_count = parent_layout.idle_message_count;
    layout.contribution_message_count = parent_layout.contribution_message_count;
    layout.partitions(&payload)?;
    if store.current_commit_seq()? != source_commit_seq {
        return Err(ShenkoError::ResnapshotRequired {
            reason: "execution facts changed during correction projection; parent result retained"
                .into(),
        });
    }
    let mut observation = parent_context.source.clone();
    observation.source_commit_seq = source_commit_seq;
    observation.window_id = window.id;
    observation.window_generation = window.generation;
    observation.model_generation = window.model_generation;
    Ok((payload, layout, observation, unfinished))
}

/// Prepare a complete new correction before the R0 replacement transaction.
/// None means the owned policy worker is still needed. The original
/// ResultRecorded step and its terminal receipt remain the only request facts
/// until this returns a fitting payload and Store accepts the replacement.
pub(super) struct CorrectionInput<'a> {
    pub parent_step_id: EntityId,
    pub parent_ref: &'a shenko_types::object::ObjectRef,
    pub parent_payload: &'a InferencePayload,
    pub parent_context: &'a FrozenContextInput,
    pub contribution_tokens: u64,
    pub observed_input_tokens: Option<u32>,
    pub raw_output: &'a str,
    pub outcome: &'a shenko_types::subject::SubjectModelOutcome,
    pub rejection: &'a shenko_types::subject::ControlOutputRejection,
}

pub(super) fn prepare_corrected_context(
    state: &mut SubjectLoopState,
    correction: CorrectionInput<'_>,
) -> Result<Option<(InferencePayload, FrozenContextInput)>, ShenkoError> {
    let CorrectionInput {
        parent_step_id,
        parent_ref,
        parent_payload,
        parent_context,
        contribution_tokens,
        observed_input_tokens,
        raw_output,
        outcome,
        rejection,
    } = correction;
    let layout = parent_context.payload_layout.as_ref();
    let feedback_messages = shenko_store::control_correction_messages(outcome, raw_output,
        layout.is_some_and(|l| l.native_history_tools), layout.is_some_and(|l| l.native_history_reasoning), rejection)
        .into_iter().map(serde_json::from_value::<InferenceMessage>).collect::<Result<Vec<_>, _>>()?;
    if let Some(max_tokens) = parent_payload.max_tokens
        && max_tokens != u64::from(parent_context.reserved_output_tokens)
    {
        return Err(ShenkoError::conflict(
            "correction output reservation differs from its frozen payload; no dispatch",
        ));
    }
    let StepInputCaps { caps, budget: budget_caps, persistent_limit, .. } = {
        let mut step = step_input_caps(state, parent_context.capabilities.as_deref(), parent_context.reserved_output_tokens)?;
        // The provider accepted the parent of this correction.
        if step.best_effort {
            step.caps.clone_from(&step.budget);
            step.persistent_limit = None;
        }
        // The correction keeps its parent's frozen binding; when the
        // currently selected binding is that same receiver, its current
        // admitted budget also bounds the write.
        if let Some(current) = current_same_binding_caps(state, parent_context.capabilities.as_deref(), parent_context.reserved_output_tokens) {
            for admitted in [step.caps.as_mut(), step.budget.as_mut()].into_iter().flatten() {
                admitted.max_context = admitted.max_context.min(current.max_context);
            }
        }
        step
    };
    let mut payload = parent_payload.clone();
    let Some(parent_layout) = parent_context.payload_layout.as_ref() else {
        // Old plans have no trustworthy boundary for their image/contribution
        // charge or policy projection. Plain text can be fully recounted;
        // never extrapolate the stale estimate produced by the old bug.
        if contribution_tokens != 0 {
            return Err(ShenkoError::conflict(
                "legacy correction contribution charge requires explicit layout migration; no dispatch",
            ));
        }
        payload.messages.extend(feedback_messages);
        let previous = correction_estimate(parent_payload, 0)?;
        let estimate = correction_estimate(&payload, 0)?;
        let budget = budget_tokens(estimate, observed_input_tokens.zip(Some(previous)));
        let charge_exceeds = budget_caps.as_ref()
            .zip(correction_limit(budget_caps.as_ref(), &payload))
            .is_some_and(|(_, limit)| budget > limit);
        let estimate_exceeds = persistent_limit.is_some_and(|limit| estimate > limit);
        if charge_exceeds || estimate_exceeds {
            return Err(ShenkoError::conflict(format!(
                "legacy correction input budget {budget} exceeds available context; policy projection requires explicit layout migration; original result retained; no dispatch"
            )));
        }
        let mut context = parent_context.clone();
        context.observed_input_tokens = observed_input_tokens;
        context.estimated_input_tokens = Some(estimate);
        context.budget_input_tokens = Some(budget);
        context.trigger_budget_input_tokens = Some(budget);
        context.budget_provenance = format!(
            "complete legacy text heuristic with immediate parent provider/estimate calibration; reserved output {}; no policy projection identity inferred",
            context.reserved_output_tokens
        );
        context.selection = ContextSelection::Unavailable {
            reason: "legacy_frozen_payload_layout_not_recorded".into(),
        };
        context.correction_observation = None;
        return Ok(Some((payload, context)));
    };
    let (_, contribution_start, tail_start) = parent_layout.partitions(parent_payload)?;
    payload.messages.extend(feedback_messages);
    let mut context = parent_context.clone();
    let parent_projection = CorrectionProjection {
        payload: parent_payload,
        context: parent_context,
        layout: parent_layout,
    };
    let tail = payload.messages[tail_start..].to_vec();
    let contribution_estimate =
        text_message_tokens(&parent_payload.messages[contribution_start..tail_start - usize::from(parent_layout.fresh_turn_boundary)]);
    let declared = u32::try_from(contribution_tokens).map_err(|_| {
        ShenkoError::conflict("frozen contribution charge exceeds token budget type")
    })?;
    let contribution_extra = declared.saturating_sub(contribution_estimate);
    let parent_estimate = correction_estimate(parent_payload, parent_layout.vision_tokens)?;
    let parent_charged = parent_estimate.saturating_add(contribution_extra);
    let mut layout = parent_layout.clone();
    let mut estimate = correction_estimate(&payload, layout.vision_tokens)?;
    let mut budget = budget_tokens(
        estimate.saturating_add(contribution_extra),
        observed_input_tokens.zip(Some(parent_charged)),
    );
    let trigger_budget = budget;
    let mut new_observation = None;
    let selection = if let Some(caps) = caps.as_ref() {
        let store = Arc::clone(&state.store);
        let registry = Arc::clone(&state.context_registry);
        if registry.ledger().scope_id() != parent_context.source.scope_id
            || registry.ledger().model_generation().map_err(storage)?
                != parent_context.source.model_generation
            || registry.ledger().model_profile().map_err(storage)?
                != Some((
                    parent_context.source.model_generation,
                    parent_context.profile_digest.0.clone(),
                ))
        {
            return Err(ShenkoError::conflict(
                "correction scope/model profile changed; original result retained; no dispatch",
            ));
        }
        let source = StoreHistory::with_cache(Arc::clone(&store), parent_context.source.scope_id,
            Arc::new(estimate_tokens), Arc::clone(&state.context_history_cache))
            .with_native_reasoning(parent_layout.native_history_reasoning);
        let history = BoundedHistory {
            history: &source,
            leaf: parent_context.source.leaf_seq,
        };
        let mut window = registry.ledger().current().map_err(storage)?;
        if window.model_generation != parent_context.source.model_generation
            || window.generation < parent_context.source.window_generation
            || window
                .covers_through
                .is_some_and(|through| history.leaf.is_none_or(|leaf| through > leaf))
        {
            return Err(ShenkoError::conflict(
                "correction window is outside its original raw-history boundary; no dispatch",
            ));
        }
        let boundary = ContextRecompactionBoundary {
            step_id: parent_step_id,
            correction_context_revision: state.step.context_revision.and_then(|revision| revision.checked_add(1))
                .ok_or_else(|| ShenkoError::conflict("correction context revision exhausted/missing"))?,
        };
        let mut recompactions = store.subject_context_recompactions(&state.head.branch_id,
            boundary.step_id, boundary.correction_context_revision)?;
        let mut reproject = window.id != parent_context.source.window_id;
        let mut selection = ContextSelection::Retained;
        loop {
            if reproject {
                let (next_payload, next_layout, observation, unfinished) = project_correction(
                    &store, &history, (&window, registry.ledger()), &parent_projection, Some(caps), &tail)?;
                payload = next_payload;
                layout = next_layout;
                new_observation = Some(observation);
                context.unfinished_call_ids = unfinished;
                estimate = correction_estimate(&payload, layout.vision_tokens)?;
                budget = estimate.saturating_add(contribution_extra);
            }
            // Gate B: the calibrated charge fits the admitted model budget.
            // Gate A: the complete estimate fits the persistent rejected-input
            // limit; the two answer different questions about different
            // quantities.
            let limit = correction_limit(Some(caps), &payload).unwrap_or(caps.max_context);
            let charge_limit = correction_limit(budget_caps.as_ref(), &payload)
                .or_else(|| budget_caps.as_ref().map(|admitted| admitted.max_context));
            let oversized = charge_limit.is_some_and(|limit| budget > limit)
                || persistent_limit.is_some_and(|limit| estimate > limit);
            if reproject && !oversized { break selection; }
            // 旧 seal 的冻结载荷能装下时直接沿用。只有策略需要准备时才重算
            // fresh 预留；历史工具状态会随回执变化，不参与原始输入的身份核验。
            if layout.fresh_input_tokens.is_none() {
                if !oversized && !registry.needs_preparation(caps, budget) {
                    registry.observe_pressure(caps, budget).map_err(storage)?;
                    break selection;
                }
                let prefix_end = usize::try_from(parent_layout.system_prefix_bytes)
                    .map_err(|_| ShenkoError::conflict("frozen system prefix overflow"))?;
                let fresh = project_payload(
                    &store, parent_context.source.scope_id, (&window, registry.ledger()), &history,
                    parent_payload.system_prompt[..prefix_end].to_owned(),
                    &parent_context.source.input_raw_event_ids,
                    PayloadProjectionOptions { caps: Some(caps), max_tokens: parent_payload.max_tokens, idle_text: None, message_timestamps: parent_layout.message_timestamps, native_history_reasoning: parent_layout.native_history_reasoning, native_history_tools: parent_layout.native_history_tools, max_fresh_input_tokens: None },
                )?;
                if fresh.payload.system_prompt != parent_payload.system_prompt
                    || fresh.payload_layout.history_message_count != parent_layout.history_message_count
                    || fresh.payload_layout.vision_tokens != parent_layout.vision_tokens
                {
                    return Err(ShenkoError::conflict("legacy correction fresh-input charge differs from sealed layout; explicit reconciliation required; no dispatch"));
                }
                layout.fresh_input_tokens = fresh.payload_layout.fresh_input_tokens;
                layout.retained_fresh_visual = fresh.payload_layout.retained_fresh_visual;
            }
            let immutable = preparation_reservation(&payload, &layout, declared)?;
            if oversized && immutable >= limit {
                return Err(ShenkoError::conflict(format!("correction immutable input budget {immutable} exhausts available context {limit}; original result retained; no dispatch")));
            }
            // The first attempt gets the room the immutable material leaves;
            // only an additional round tightens proportionally.
            let additional = oversized && (reproject || recompactions > 0);
            let selected = select_context_window(state, &history, &mut window, WindowRequest {
                native_history_reasoning: parent_layout.native_history_reasoning,
                retained_fresh_visual: layout.retained_fresh_visual.unwrap_or(
                    layout.vision_tokens > 0 && !parent_context.source.input_raw_event_ids.is_empty()),
                boundary, caps: Some(caps), immutable, trigger: budget, input_limit: Some(limit), additional,
            }, recompactions)?;
            selection = selected.selection;
            recompactions = selected.recompactions;
            reproject = matches!(selection, ContextSelection::Compacted { .. });
            if reproject { continue; }
            if !oversized { break selection; }
            if matches!(selection, ContextSelection::Preparing { .. }) { return Ok(None); }
            return Err(selected.preparation_error.unwrap_or_else(|| ShenkoError::conflict(format!(
                "corrected input budget {budget} exceeds available context {limit}; original result retained; no dispatch"
            ))));
        }
    } else {
        ContextSelection::Unavailable { reason: "model_context_limit_not_observed".into() }
    };
    layout.partitions(&payload)?;
    if let Some(observation) = &new_observation {
        context.source = observation.clone();
    }
    context.observed_input_tokens = observed_input_tokens;
    context.estimated_input_tokens = Some(estimate);
    context.budget_input_tokens = Some(budget);
    context.trigger_budget_input_tokens = Some(trigger_budget);
    context.budget_provenance = format!(
        "complete correction heuristic; {}; contribution max(rendered {contribution_estimate}, declared {declared}); reserved output {}",
        if new_observation.is_some() {
            "new execution projection within the parent's raw scope/leaf; parent seal retained separately"
        } else {
            "immediate parent provider/complete-estimate calibration; original frozen projection retained"
        },
        context.reserved_output_tokens,
    );
    context.selection = selection;
    context.payload_layout = Some(layout);
    tracing::info!(parent_estimate, ?observed_input_tokens, correction_estimate = estimate,
        charged_input = budget, reserved_output = context.reserved_output_tokens,
        context_limit = ?context.capabilities.as_ref().and_then(|caps| caps.max_context_tokens),
        input_limit = ?correction_limit(caps.as_ref(), &payload), "prepared complete correction payload");
    context.correction_observation = Some(FrozenCorrectionObservation {
        parent_input_ref: parent_ref.clone(),
        parent_source: parent_context.source.clone(),
        new_execution_projection: new_observation,
        tail_digest: Digest::blake3(&serde_json::to_vec(&serde_json::to_value(&tail)?)?),
        tail_message_count: tail.len() as u64,
    });
    Ok(Some((payload, context)))
}

const OBLIGATION_FRONTIER_BYTES: usize = 8 * 1024;

// The frontier page size and reference extraction live in the store, so the
// S0 seal's CAS transaction re-reads through the exact same criterion.

/// The seal retains each selected original body. The model receives bounded
/// previews with exact identities/digests and can retrieve the whole record;
/// an omitted record is never reported as completed or forgotten.
fn obligation_frontier_text(frontier: &shenko_store::subject_state::ObligationFrontier)
    -> Result<String, ShenkoError> {
    let mut text = format!("\n\n还没做完的事：一共 {} 件，这轮先列 {} 件（从第 {} 件起，以下是简略预览）。想看全部可用 history.query（op=obligations，limit=20，翻页把 page.next 传给 after），看单条完整内容用 op=read_obligation 并传 obligation_id。做完了或决定不做了，记得调用工具说清结果和原因。\n",
        frontier.total_open, frontier.obligations.len(), frontier.rotation_start);
    let budget = OBLIGATION_FRONTIER_BYTES.saturating_sub(text.len() + frontier.obligations.len())
        / frontier.obligations.len().max(1);
    for obligation in &frontier.obligations {
        let body = serde_json::to_vec(obligation)?;
        let mut description: String = obligation.description.chars().take(128).collect();
        let mut resume: String = obligation.resume_condition.chars().take(64).collect();
        loop {
            let preview = serde_json::to_string(&serde_json::json!({
                "obligation_id": obligation.obligation_id,
                "body_digest": Digest::blake3(&body),
                "description_preview": description,
                "resume_condition_preview": resume,
                "truncated": description != obligation.description || resume != obligation.resume_condition,
                "depends_on_task_id": obligation.depends_on_task_id,
                "due_at": obligation.due_at,
            }))?;
            if preview.len() <= budget {
                text.push_str(&preview);
                text.push('\n');
                break;
            }
            if description.len() >= resume.len() && !description.is_empty() { description.pop(); }
            else if !resume.is_empty() { resume.pop(); }
            else { return Err(ShenkoError::conflict("obligation frontier identity exceeds its projection budget")); }
        }
    }
    Ok(text)
}

/// Highest raw sequence covered by any compacted (`Pointer` / `Text` / `Image`)
/// entry in `window`, or `None` when the window is uncompacted.
fn window_compacted_through(window: &CommittedWindow) -> Option<u64> {
    window
        .entries
        .iter()
        .filter_map(|entry| match entry {
            shenko_context_policy::WindowEntry::Pointer { to, .. }
            | shenko_context_policy::WindowEntry::Text { to, .. }
            | shenko_context_policy::WindowEntry::Image { to, .. } => Some(*to),
            shenko_context_policy::WindowEntry::Verbatim { .. }
            | shenko_context_policy::WindowEntry::Note { .. } => None,
        })
        .max()
}

fn attached_numbers(payload: &serde_json::Value) -> Vec<String> {
    let mut numbers: Vec<String> =
        shenko_store::attached_files(payload).map(|(number, _)| number.to_owned()).collect();
    numbers.sort_unstable();
    numbers.dedup();
    numbers
}

/// The other side of a channel message, when the channel says it is one: not
/// the subject's own account, and not a line of unknown origin.
fn sender(payload: &serde_json::Value) -> Option<shenko_types::plugin_runtime::EventSender> {
    let actor: shenko_types::channel::ChannelActor = serde_json::from_value(payload.get("actor")?.clone()).ok()?;
    if actor.own_account != Some(false) {
        return None;
    }
    let names = [actor.display_name, actor.alias].into_iter().flatten().collect();
    let domain = ["provider", "tenant", "transport_identity_domain"]
        .map(|key| payload.get(key).and_then(serde_json::Value::as_str).unwrap_or_default())
        .join("/");
    Some(shenko_types::plugin_runtime::EventSender { domain, account: actor.platform_id, names })
}

/// Extract the message body from a staged line (`[metadata header] body`)
/// before applying a length cap, so a long speaker/audience/mention header
/// cannot consume the preview budget and truncate keywords from the body.
fn strip_staged_header(staged: &str) -> &str {
    let Some(rest) = staged.strip_prefix('[') else {
        return staged;
    };
    let mut depth = 1usize;
    for (idx, b) in rest.bytes().enumerate() {
        match b {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    if let Some(after) = rest[idx + 1..].strip_prefix(' ') {
                        return after;
                    }
                    break;
                }
            }
            _ => {}
        }
    }
    rest.split_once("] ").map_or(staged, |(_, body)| body)
}

fn selected_event_text_preview(staged: &str, max_chars: usize) -> String {
    let body = strip_staged_header(staged).trim();
    let source = if body.is_empty() { staged } else { body };
    shenko_context_policy::bounded_excerpt(source, max_chars)
}

/// Dispatch `HookPointId::CONTEXT_COLLECT` under the leased hook graph with
/// neutral structural step facts so any installed continuity/recall plugin can
/// contribute bounded context material without coupling to `shenko-subject`.
async fn dispatch_context_collect(
    state: &SubjectLoopState,
    recovered: &[InboxEvent],
    input_raw_event_ids: &[EntityId],
    hooks: Option<&HookSnapshot>,
) -> Vec<shenko_types::plugin_runtime::ContextContribution> {
    let Some(hooks) = hooks else {
        return Vec::new();
    };
    let scope_id = EntityId(state.head.branch_id.0);
    let Ok(window) = state.context_registry.ledger().current() else {
        return Vec::new();
    };
    let leaf_seq = state
        .store
        .branch_history_leaf_seq(scope_id)
        .ok()
        .flatten()
        .and_then(|seq| u64::try_from(seq).ok());
    let selected_events = recovered
        .iter()
        .zip(input_raw_event_ids)
        .map(|(event, &raw_event_id)| {
            let staged = staged_message_text(&event.payload, &event.source, &state.channels);
            let preview = selected_event_text_preview(&staged, 320);
            shenko_types::plugin_runtime::SelectedEventSummary {
                event_id: event.event_id,
                raw_event_id: Some(raw_event_id),
                source: event.source.clone(),
                conversation_key: shenko_context_policy::conversation_key_for_inbox_event(event),
                text_preview: preview,
                attached: attached_numbers(&event.payload),
                sender: sender(&event.payload),
            }
        })
        .collect();
    let request = shenko_types::plugin_runtime::ContextCollectRequest {
        agent_id: state.agent_id,
        scope_id,
        step_no: state.step.step_no,
        window_id: window.id,
        window_generation: window.generation,
        window_covers_through: window.covers_through,
        compacted_through: window_compacted_through(&window),
        leaf_seq,
        selected_events,
    };
    let Ok(value) = serde_json::to_value(&request) else {
        return Vec::new();
    };
    let dispatch = hooks
        .dispatch(&shenko_kernel::hooks::HookPayload::Custom {
            point: shenko_kernel::hooks::HookPointId::CONTEXT_COLLECT,
            value,
        })
        .await;
    if !dispatch.point_declared {
        return Vec::new();
    }
    for outcome in &dispatch.results {
        if let Some(error) = &outcome.error {
            tracing::warn!(
                hook = %outcome.hook_id,
                %error,
                "context.collect handler reported an error; continuing with remaining contributions"
            );
        }
    }
    dispatch.contributions
}

fn observe_wait_and_stage_inputs(
    state: &mut SubjectLoopState,
    events: &[InboxEvent],
    decisions: &CognitionDecisions,
) -> Result<(Vec<InboxEvent>, Vec<EntityId>), ShenkoError> {
    // Observe the durable cap before taking this new S0 snapshot. New input is
    // evidence for the model, not an automatic semantic-wait exit.
    state.semantic_wait = state.store.observe_semantic_wait(&state.head)?;
    if let Some(wait) = state.semantic_wait.as_ref().filter(|wait| wait.is_active()) {
        let binding = serde_json::to_value(state.context_binding())?;
        let digest = Digest::blake3(&serde_json::to_vec(&binding)?);
        if digest != wait.model_binding_digest {
            return Err(ShenkoError::conflict(
                "semantic wait model binding changed; preserve the wait and reconcile the real provider before continuing",
            ));
        }
    }
    // Delivery timestamps describe each volatile replay, not a new source
    // fact. Recover the first durable original and never overwrite it with a
    // replay's Utc::now(). Every stable source field still has to match.
    let already_staged = state.store.stage_subject_inputs(&state.head, &state.step, &[])?;
    let mut originals = std::collections::HashMap::new();
    let mut source_ids = std::collections::HashMap::new();
    for record in already_staged {
        let original = staged_original(&record.data)?;
        source_ids.insert(original.event_id, record.event_id);
        originals.insert(record.event_id, original);
    }
    // 该 Planned 步重新投影时，已耐久暂存的原件仍占本轮席位。
    // 后到的消息留在入站队列，避免每次等待压缩都给同一步再加一整批。
    let remaining = state
        .attention_budget_with(decisions.attention.as_ref())
        .max_events_per_step
        .saturating_sub(originals.len());
    let mut pending = std::collections::HashMap::new();
    let mut inputs = Vec::new();
    for event in events {
        let duplicate = source_ids.get(&event.event_id)
            .is_some_and(|raw| same_source_delivery(&originals[raw], event))
            || pending.get(&event.event_id)
                .is_some_and(|original| same_source_delivery(*original, event));
        if !duplicate && (inputs.len() < remaining || source_ids.contains_key(&event.event_id)
            || pending.contains_key(&event.event_id)) {
            pending.insert(event.event_id, event);
            inputs.push(stage_input(state, event)?);
        }
    }
    let records = state.store.stage_subject_inputs(&state.head, &state.step, &inputs)?;
    let mut recovered = Vec::with_capacity(records.len());
    let mut input_raw_event_ids = Vec::with_capacity(records.len());
    for record in records {
        recovered.push(match originals.remove(&record.event_id) {
            Some(original) => original,
            None => staged_original(&record.data)?,
        });
        input_raw_event_ids.push(record.event_id);
    }
    Ok((recovered, input_raw_event_ids))
}

#[cfg(test)]
pub(super) fn prepare_context(
    state: &mut SubjectLoopState,
    events: &[InboxEvent],
) -> Result<Option<PreparedContextInput>, ShenkoError> {
    let decisions = CognitionDecisions::default();
    let staged = observe_wait_and_stage_inputs(state, events, &decisions)?;
    prepare_context_inner(state, staged, &decisions, &[])
}

pub(super) async fn prepare_context_with_hooks(
    state: &mut SubjectLoopState,
    events: &[InboxEvent],
    hooks: Option<&HookSnapshot>,
) -> Result<Option<PreparedContextInput>, ShenkoError> {
    use shenko_store::timing::{Binding, Phase, Span};
    let binding = Binding {
        subject_id: Some(state.agent_id),
        operation_id: Some(state.step.step_id),
        ..Default::default()
    };
    let decisions = {
        let _resolve = Span::bound("subject.resolve_cognition", binding);
        resolve_cognition(hooks).await
    };
    let staged = {
        let _stage = Phase::bound("subject.stage_inputs", binding);
        observe_wait_and_stage_inputs(state, events, &decisions)?
    };
    let hook_contributions = {
        let _collect = Span::bound("subject.context_hooks", binding);
        dispatch_context_collect(state, &staged.0, &staged.1, hooks).await
    };
    let _projection = Phase::bound("subject.context_projection", binding);
    prepare_context_inner(state, staged, &decisions, &hook_contributions)
}

fn prepare_context_inner(
    state: &mut SubjectLoopState,
    (recovered, input_raw_event_ids): (Vec<InboxEvent>, Vec<EntityId>),
    decisions: &CognitionDecisions,
    hook_contributions: &[shenko_types::plugin_runtime::ContextContribution],
) -> Result<Option<PreparedContextInput>, ShenkoError> {
    let setup = shenko_store::timing::Phase::new("subject.context_setup");
    // Cognition units are installed material, not a keyword lookup: the model
    // receives a bounded, step-rotated page of cards and decides what, if
    // anything, it means here. A word-matching gate would withhold the unit
    // precisely when the message names a symptom instead of the concept.
    // Unit bodies never travel whole; the model reads the body it actually
    // wants at an exact version through cognition.unit.read.
    let awareness: Vec<String> = state
        .cognition_projection()
        .map(|projection| {
            projection
                .disclosure_at(state.step.step_no)
                .map(|text| text.into_iter().collect())
        })
        .transpose()
        .map_err(|error| {
            ShenkoError::storage(format!("cognition disclosure failed: {error:#}"))
        })?
        .unwrap_or_default();
    // §51 attitude application: the subject's own ledger decides how the
    // material above reads at this step. It is bounded, rotated by the durable
    // step number and carries its own provenance receipt; with nothing
    // applicable it adds no text at all.
    let attitude_application = crate::attitude_application::prepare(state, state.step.step_no)?;
    let mut frontier = state.store.subject_obligation_frontier(state.agent_id, state.step.step_no,
        &shenko_store::subject_state::obligation_references(&recovered),
        shenko_store::subject_state::OBLIGATION_FRONTIER_ITEMS)?;
    let obligation_frontier_digest = frontier.digest()?;
    let offered_tools = crate::native_output::catalog(state)?;
    let notebook_tool_offered = has_notebook_tool(&offered_tools);
    // The once-per-window reminder is READ here and answered by the commit of
    // the request that carries it. Reading it twice is idempotent; do not read
    // or spend it on a step that does not actually offer `context.notebook`.
    state.pending_reminder = notebook_tool_offered
        .then(|| state.context_registry.pending_rollover_reminder())
        .flatten();
    let stable = stable_system_prompt_with_frame(
        state,
        decisions.frame.as_ref(),
        decisions.constitution.as_ref(),
    );
    let tools: Vec<_> = offered_tools.iter().map(shenko_types::tool::OfferedTool::declaration).collect();
    let mut prompt = SystemPrompt::default();
    prompt.text.push_str("[这一轮的现场情况]");
    prompt.finish_section("本轮运行记录", "shenko-subject · context_projection");
    append_step_context(state, &awareness, &[], notebook_tool_offered, &mut prompt);
    // About its own time, so only when nothing new came in: next to a group
    // conversation the same words read as a push to join it.
    if recovered.is_empty() && let Some(text) = state.recent_rounds.text(chrono::Utc::now()) {
        prompt.text.push_str(&text);
        prompt.finish_section("最近的时间", "SubjectLoopState · recent_rounds");
    }
    let listening = state.store.listening_conversations(state.agent_id, EntityId(state.head.branch_id.0)).map_err(storage)?;
    if !listening.is_empty() {
        prompt.text.push_str("\n下面这些会话目前约好了只听不说，除非对方重新招呼你：\n");
        for policy in listening {
            if let shenko_types::subject::PolicyKind::Participation { spec, target } = policy.kind {
                prompt.text.push_str(&serde_json::to_string(&serde_json::json!({"channel":target.channel,"account":target.account,
                    "audience":target.kind,"id":target.id,"reason":spec.reason,"event_id":spec.event_id}))?);
                prompt.text.push('\n');
            }
        }
        prompt.finish_section("会话参与约定", "Store · listening_conversations");
    }
    prompt.text.push_str(&state.cognition_ambiguity_text([
        decisions.frame.as_ref(),
        decisions.idle.as_ref(),
        decisions.attention.as_ref(),
    ]));
    prompt.finish_section("认知歧义", "shenko-subject · cognition_ambiguity_text");
    prompt.text.push_str(&attitude_application.text);
    prompt.finish_section("本轮态度", "shenko-subject · attitude_application");
    // Leave three quarters of the remaining known input budget to raw input,
    // recovery controls and working history. The normal final budget check
    // still accounts for the whole payload, including this frontier.
    let max_tokens = state.context_output_budget();
    let reserved_output_tokens = reserved_output_tokens_for(
        max_tokens,
        state.context_model_capabilities().as_deref(),
    )?;
    let StepInputCaps { mut caps, budget: budget_caps, mut persistent_limit, mut best_effort } =
        step_input_caps(state, state.context_model_capabilities().as_deref(), reserved_output_tokens)?;
    let frontier_tokens = caps.as_ref()
        .map(|caps| caps.max_context.saturating_sub(estimate_tokens(&stable.text)).saturating_sub(estimate_tokens(&prompt.text)) / 4);
    let mut obligation_text = obligation_frontier_text(&frontier)?;
    while frontier_tokens.is_some_and(|budget| estimate_tokens(&obligation_text) > budget)
        && !frontier.obligations.is_empty() {
        frontier.obligations.pop();
        obligation_text = obligation_frontier_text(&frontier)?;
    }
    if frontier_tokens.is_some_and(|budget| estimate_tokens(&obligation_text) > budget) {
        obligation_text = format!("\n还有 {} 件没做完的事；这轮篇幅紧张没展开，想看可以用 history.query 的 obligations 或 read_obligation 来查。\n", frontier.total_open);
    }
    let obligations = frontier.obligations;
    prompt.text.push_str(&obligation_text);
    prompt.finish_section("义务摘要", "Store · subject_obligation_frontier");
    // Unmistakable S0 selectable-event boundary: prevents models from guessing
    // historical event IDs in `[dispose]` and triggering CONTROL_PROTOCOL_INVALID.
    // deferred 事件回来时看起来与新输入相同。说明哪些以前见过；读取失败
    // 只会丢掉标记，不改变事件本身。
    // Direct native tool results (context.notebook, bash, memory.query, etc.)
    // are already delivered as native `tool_result` messages paired with their
    // `tool_call` and settle automatically on S1 commit; do not advertise fresh
    // deliveries as pending inbound events that require manual `dispose`.
    // Preserve visibility whenever the subject explicitly deferred one earlier.
    let all_event_ids: Vec<EntityId> = recovered.iter().map(|event| event.event_id).collect();
    let prior = if all_event_ids.is_empty() {
        Vec::new()
    } else {
        state.store.prior_deferrals(state.agent_id, &all_event_ids).unwrap_or_else(|error| {
            tracing::warn!(%error, "prior deferrals unavailable for the selectable-event line");
            Vec::new()
        })
    };
    let explicit_prior_deferrals: std::collections::HashSet<EntityId> = prior
        .iter()
        .filter(|deferral| {
            !crate::loop_runner::is_system_auto_defer_reason(deferral.reason.as_deref())
        })
        .map(|deferral| deferral.event_id)
        .collect();
    let selectable_events: Vec<&InboxEvent> = recovered
        .iter()
        .filter(|event| {
            !state.store.is_direct_native_tool_result(event)
                || explicit_prior_deferrals.contains(&event.event_id)
        })
        .collect();
    prompt.text.push_str(&selectable_events_prompt_with_universe(
        selectable_events.iter().map(|event| {
            (
                *event,
                prior.iter().find(|prior| prior.event_id == event.event_id),
            )
        }),
        &all_event_ids,
    ));
    prompt.finish_section("本轮事件边界", "shenko-subject · context_projection");
    let registry = Arc::clone(&state.context_registry);
    let binding = state.context_binding();
    let native_history_reasoning = match binding {
        Some(shenko_broker::request::ProviderBinding::Local { .. }) => true,
        Some(shenko_broker::request::ProviderBinding::Profile { profile, .. }) => {
            shenko_broker::compat::ApiProtocol::from_profile(profile) == shenko_broker::compat::ApiProtocol::OpenAiCompletions
        }
        _ => false,
    };
    let profile_digest = bind_context_profile(state, &stable.text, &tools)?;
    let model_generation = registry.ledger().model_generation().map_err(storage)?;
    let scope_id = EntityId(state.head.branch_id.0);
    let source = StoreHistory::with_cache(Arc::clone(&state.store), scope_id, Arc::new(estimate_tokens),
        Arc::clone(&state.context_history_cache)).with_native_reasoning(native_history_reasoning);
    let history = BoundedHistory::capture(&source)?;
    if caps.as_ref().is_some_and(|caps| caps.max_context == 0) {
        return Err(ShenkoError::conflict("output reservation leaves no input context"));
    }
    let mut window = registry.ledger().current().map_err(storage)?;
    let observed_input_tokens = state.previous_input_tokens.filter(|_|
        binding.is_some() && state.previous_input_binding.as_ref() == binding);
    let previous_anchor = observed_input_tokens.zip(state.previous_estimated_input_tokens);
    let switched = state.previous_window_id.is_some_and(|previous| previous != window.id);
    let boundary = ContextRecompactionBoundary { step_id: state.step.step_id, correction_context_revision: 0 };
    // The idle observation is content too: the installed unit
    // that provides `cap.idle-perception` words what "no new input" means to
    // this subject. The compiled sentence stays as the fallback.
    let idle_text = state.idle_perception_with(decisions.idle.as_ref());
    let turn_boundary = if !recovered.is_empty() && state.require_output_end {
        format!("{FRESH_TURN_BOUNDARY}\n本轮可见正文的最后一行必须是单独一行 {} ：先写完正文，单独一行给出结束行，再发起本轮的工具调用。同一次回复的正文总是排在工具调用之前，结束行也写在调用之前。结束行从行首开始，放在代码块和引用之外。", shenko_types::output::TURN_END)
    } else {
        FRESH_TURN_BOUNDARY.to_owned()
    };
    let mut recompactions = state.store.subject_context_recompactions(
        &state.head.branch_id,
        state.step.step_id,
        0,
    )?;
    // Freeze selected contributions for the whole preparation sequence. Every
    // re-projection starts from raw history; recollecting inside the loop would
    // duplicate material or admit it after the budget check.
    let collected = collect_contributions(
        &state.store, state.contribution_registry.as_deref(),
        &shenko_context_policy::contribution::scope_wide(scope_id),
        hook_contributions,
    )?;
    let raw_boundary_notices = state.store.boundary_notices(scope_id, state.step.step_no)?;
    let boundary_notices = format_bounded_boundary_notices(
        &raw_boundary_notices,
        caps.as_ref().map(|c| c.max_context),
    );
    let mut contribution_estimate = 0;
    let (contribution_material, contributions, contribution_omissions, contribution_tokens) =
        match collected {
        Some(collected) => {
            if let Some(text) = &collected.material {
                contribution_estimate = estimate_tokens(text);
            }
            (
                collected.material,
                collected.plan.contributions.iter().map(serde_json::to_value)
                    .collect::<Result<Vec<_>, _>>()?,
                collected.plan.omitted.iter().map(serde_json::to_value)
                    .collect::<Result<Vec<_>, _>>()?,
                collected.plan.total_tokens,
            )
        }
        None => (None, Vec::new(), Vec::new(), 0),
    };
    let mut selection = ContextSelection::Retained;
    let mut adopted = switched && window.is_adopted();
    let mut trigger_at_entry = None;
    // A burst of large images can make the fresh input exceed the admitted
    // context by itself: the policy window replaces history but never the
    // fresh raw bodies, so when the immutable material alone exhausts the
    // budget the first recovery reprojects with the oldest fresh images
    // beyond the remaining room omitted. Every budget quantity is
    // re-derived from the current projection on each iteration, so store
    // movement (window adoption, appended inputs) recomputes it.
    let mut max_fresh_input_tokens = None;
    let mut immutable_stall = None;
    drop(setup);
    let (payload, estimated_input_tokens, selected_budget_input_tokens,
        budget_provenance, unfinished_call_ids, source_commit_seq, execution_revision,
        payload_layout) = loop {
        let projection = shenko_store::timing::Phase::new("subject.project_and_budget");
        let StableProjection { mut payload, unfinished_call_ids,
            source_commit_seq, execution_revision, mut payload_layout } = project_payload_stable(
            &state.store, scope_id, (&window, registry.ledger()), &history, stable.text.clone(), &input_raw_event_ids,
            PayloadProjectionOptions { caps: caps.as_ref(), max_tokens, idle_text: recovered.is_empty().then_some(idle_text.as_str()), message_timestamps: true, native_history_reasoning, native_history_tools: true, max_fresh_input_tokens },
        )?;
        payload.tools.clone_from(&tools);
        payload.messages.push(InferenceMessage::text("user", prompt.text.clone()));
        payload_layout.step_context_sections.clone_from(&prompt.sections);
        if let Some(effort) = state.context_effort() {
            effort.apply(&mut payload.native_options).map_err(|error|
                ShenkoError::conflict(format!("selected effort cannot enter the request: {error}")))?;
        }
        if let Some(text) = &contribution_material {
            payload.messages.push(InferenceMessage::text("user", text.clone()));
            payload_layout.contribution_message_count += 1;
        }
        for notice in &boundary_notices {
            payload.messages.push(InferenceMessage::text("user", notice.clone()));
            payload_layout.contribution_message_count += 1;
        }
        let declared = u32::try_from(contribution_tokens).unwrap_or(u32::MAX);
        if !recovered.is_empty() {
            payload.messages.push(InferenceMessage::text("user", turn_boundary.as_str()));
            payload_layout.fresh_turn_boundary = true;
            payload_layout.require_output_end = state.require_output_end;
        }
        let final_estimate = correction_estimate(&payload, payload_layout.vision_tokens)?;
        let charged = final_estimate.saturating_add(declared.saturating_sub(contribution_estimate));
        let anchor = if adopted || switched { None } else { previous_anchor };
        let budget = budget_tokens(charged, anchor);
        let trigger = budget;
        trigger_at_entry.get_or_insert(trigger);
        let limit = correction_limit(caps.as_ref(), &payload);
        // Two distinct gates. The calibrated charge answers to the admitted
        // model budget alone; the complete estimate answers to the
        // persistent rejected-input limit. Comparing the charge against an
        // estimate-derived limit would reject inputs whose calibration
        // legitimately exceeds the heuristic estimate.
        let charge_exceeds = budget_caps.as_ref()
            .zip(correction_limit(budget_caps.as_ref(), &payload))
            .is_some_and(|(_, limit)| budget > limit);
        let estimate_exceeds = persistent_limit.is_some_and(|limit| final_estimate > limit);
        let oversized = charge_exceeds || estimate_exceeds;
        // An input that cannot shrink below a target is prepared without it.
        macro_rules! drop_target { () => {
            if best_effort && persistent_limit.is_some() {
                best_effort = false;
                persistent_limit = None;
                caps.clone_from(&budget_caps);
                max_fresh_input_tokens = None;
                immutable_stall = None;
                continue;
            }
        } }
        if !adopted || oversized {
            // The policy window is the only compressible part of this
            // request, so the capacity offered to a strategy is the admitted
            // context minus the immutable material the sealed payload keeps
            // outside the window (system prompt, tool envelope, fresh input,
            // contributions and the live tail): whatever the installed trigger
            // says, the payload that follows an adoption is that material plus
            // the new window plus the tail, and offering the whole admitted
            // context instead asks for a window that cannot fit once the
            // material is charged again.
            let immutable = if let Some(limit) = limit {
                let immutable = preparation_reservation(&payload, &payload_layout, declared)?;
                if immutable >= limit {
                    let fresh = payload_layout.fresh_input_tokens.unwrap_or(0);
                    let stalled = immutable_stall.is_some_and(|previous| immutable >= previous);
                    if !stalled && fresh > 0 {
                        // Omit the oldest fresh images beyond the room that
                        // remains after the non-fresh material, then reproject:
                        // the next iteration recomputes immutable, the window
                        // capacity and every budget quantity from the current
                        // projection instead of refusing before any window is
                        // adopted. A retry that does not reduce the immutable
                        // material stalls and keeps the hard-conflict verdict.
                        max_fresh_input_tokens = Some(
                            limit.saturating_sub(immutable.saturating_sub(fresh).saturating_add(1)),
                        );
                        immutable_stall = Some(immutable);
                        continue;
                    }
                    drop_target!();
                    return Err(ShenkoError::conflict(format!("immutable input budget {immutable} exhausts available context {limit}; no dispatch")));
                }
                immutable
            } else { 0 };
            let additional = limit.is_some() && (adopted || recompactions > 0);
            drop(projection);
            let selected = match select_context_window(state, &history, &mut window, WindowRequest {
                retained_fresh_visual: payload_layout.retained_fresh_visual.unwrap_or(false),
                native_history_reasoning, boundary, caps: caps.as_ref(), immutable, trigger, input_limit: limit, additional,
            }, recompactions) {
                Err(error @ (ShenkoError::ContextPoliciesMissing { .. } | ShenkoError::Conflict(_))) => { drop_target!(); return Err(error); }
                selected => selected?,
            };
            selection = selected.selection;
            recompactions = selected.recompactions;
            if matches!(selection, ContextSelection::Compacted { .. }) {
                adopted = true;
                continue;
            }
            if oversized {
                if matches!(selection, ContextSelection::Preparing { .. }) { return Ok(None); }
                drop_target!();
                return Err(selected.preparation_error.unwrap_or_else(|| ShenkoError::conflict(format!(
                    "projected input budget {budget} exceeds available context {limit:?}; no dispatch"))));
            }
        }
        let provenance = match anchor {
            Some((actual, previous)) => format!("max(final charged estimate, previous provider input {actual} + positive delta from previous heuristic {previous})"),
            None if adopted => "selected compacted heuristic".to_string(),
            None => "final charged estimate; no matching previous provider/estimate anchor".to_string(),
        };
        let mut sections = stable.sections;
        sections.append(&mut payload_layout.system_sections);
        payload_layout.system_sections = sections;
        break (payload, Some(final_estimate), budget, provenance, unfinished_call_ids, source_commit_seq, execution_revision, payload_layout);
    };
    Ok(Some(PreparedContextInput {
        offered_tools,
        obligations,
        events: recovered, semantic_wait: state.semantic_wait.clone(),
        payload,
        contributions,
        contribution_omissions,
        contribution_tokens,
        context: FrozenContextInput {
            source: SubjectContextRef { scope_id, source_commit_seq,
                leaf_seq: history.leaf, input_raw_event_ids,
                window_id: window.id, window_generation: window.generation, model_generation,
                execution_revision: Some(execution_revision), execution_bindings: None },
            obligation_frontier_digest: Some(obligation_frontier_digest),
            profile_digest, capabilities: state.context_model_capabilities().clone(),
            observed_input_tokens,
            estimated_input_tokens,
            budget_input_tokens: Some(selected_budget_input_tokens),
            trigger_budget_input_tokens: trigger_at_entry,
            budget_provenance: format!("{budget_provenance}; contribution max(rendered {contribution_estimate}, declared {contribution_tokens}); reserved output {reserved_output_tokens}"),
            reserved_output_tokens,
            unfinished_call_ids,
            token_counter: "heuristic:cjk-1-other-4@1; not a provider tokenizer".into(),
            policy_contract: CONTRACT_VERSION, selection,
            payload_layout: Some(payload_layout), correction_observation: None,
        },
    }))
}

/// Consecutive retry-journal facts become one bounded observation. The raw
/// rows are untouched and addressable by the printed range; only their repeated
/// request payload is folded, so a refusal loop cannot enlarge the immutable
/// live tail without bound.
fn fold_runtime_error_facts(projection: Vec<Projected>) -> Vec<Projected> {
    let mut folded = Vec::with_capacity(projection.len());
    let mut errors = Vec::<HistoryItem>::new();
    let flush = |folded: &mut Vec<Projected>, errors: &mut Vec<HistoryItem>| {
        let Some(first) = errors.first() else { return };
        let Some(last) = errors.last() else { return };
        let item = first.clone();
        if errors.len() == 1 {
            folded.push(Projected::Event(item));
        } else {
            let text = format!(
                "[{} consecutive runtime_error facts, seq {}..={}; raw rows remain readable through history tools; latest fact follows]\n{}",
                errors.len(), first.at.seq, last.at.seq, last.text
            );
            folded.push(Projected::Note { from: first.at.seq, to: last.at.seq, text });
        }
        errors.clear();
    };
    for projected in projection {
        match projected {
            Projected::Event(item)
                if matches!(&item.kind, ItemKind::Other { event_type, .. } if event_type == "runtime_error") =>
            {
                errors.push(item);
            }
            other => {
                flush(&mut folded, &mut errors);
                folded.push(other);
            }
        }
    }
    flush(&mut folded, &mut errors);
    folded
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

fn compact_boundary_notice_value(raw: &str, reason_chars: usize, max_unknown: usize) -> serde_json::Value {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(raw) else {
        return serde_json::json!({
            "raw_preview": truncate_chars(raw, reason_chars.max(48)),
            "omitted_for_budget": true,
        });
    };
    let maint = value.get("owner_maintenance");
    let committed = value.get("committed");
    let operator_uid = maint.and_then(|m| m.get("operator_uid")).cloned();
    let operation_id = maint.and_then(|m| m.get("operation_id")).cloned();
    let path = maint.and_then(|m| m.get("path")).cloned();
    let reason = maint
        .and_then(|m| m.get("reason"))
        .and_then(|v| v.as_str())
        .map(|s| truncate_chars(s, reason_chars));
    let old_version = maint.and_then(|m| m.get("old_version")).cloned();
    let new_version = committed
        .and_then(|c| c.get("tree_revision"))
        .or_else(|| value.get("tree_revision"))
        .cloned();
    let outcome = value
        .get("outcome")
        .and_then(|v| v.as_str())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            if committed.is_some_and(|c| !c.is_null()) {
                "committed".to_owned()
            } else {
                "failed".to_owned()
            }
        });
    let failure_reason = value
        .get("failure_reason")
        .and_then(|v| v.as_str())
        .map(|s| truncate_chars(s, reason_chars));
    let (unknown_preview, unknown_total) = match maint.and_then(|m| m.get("unknown_effects")).and_then(|v| v.as_array()) {
        Some(items) => (
            items.iter().take(max_unknown).cloned().collect::<Vec<_>>(),
            items.len(),
        ),
        None => (Vec::new(), 0),
    };
    let diff_digest = maint
        .and_then(|m| m.get("diff_ref"))
        .and_then(|d| d.get("digest"))
        .cloned();
    let diff_object_path = maint.and_then(|m| m.get("diff_object_path")).cloned();
    let diff_ref = maint.and_then(|m| m.get("diff_ref")).cloned();
    let mut obj = serde_json::json!({
        "operation_id": operation_id,
        "operator_uid": operator_uid,
        "subject_authored": false,
        "path": path,
        "reason": reason,
        "old_version": old_version,
        "version": new_version,
        "outcome": outcome,
        "unknown_effects": unknown_preview,
        "unknown_effects_total": unknown_total,
    });
    if let Some(reason_err) = failure_reason {
        obj["failure_reason"] = serde_json::json!(reason_err);
    }
    if let Some(ref_val) = diff_ref {
        obj["diff_ref"] = ref_val;
    } else if let Some(digest) = diff_digest {
        obj["diff_digest"] = digest;
    }
    if let Some(object_path) = diff_object_path {
        obj["diff_object_path"] = object_path;
    }
    obj
}

/// Enforce an explicit total token budget across all owner-maintenance boundary
/// notices placed in the first-request uncompressible section so large documents
/// or repeated maintenance operations on the same step never exhaust small model
/// windows while preserving operator, reason, version, outcome, unresolved
/// effects, and exact CAS diff references.
fn format_bounded_boundary_notices(raw_notices: &[String], max_context: Option<u32>) -> Vec<String> {
    if raw_notices.is_empty() {
        return Vec::new();
    }
    let total_budget: u32 = max_context
        .map(|limit| (limit / 5).clamp(160, 1536))
        .unwrap_or(1536);
    let raw_tokens: u32 = raw_notices.iter().map(|n| estimate_tokens(n)).sum();
    if raw_tokens <= total_budget {
        return raw_notices.to_vec();
    }
    for (reason_chars, max_unknown, full_diff_ref) in [
        (240usize, 8usize, true),
        (96, 4, true),
        (48, 2, false),
        (24, 1, false),
    ] {
        let items: Vec<serde_json::Value> = raw_notices
            .iter()
            .map(|raw| {
                let mut item = compact_boundary_notice_value(raw, reason_chars, max_unknown);
                if !full_diff_ref
                    && let Some(map) = item.as_object_mut()
                    && let Some(digest) = map
                        .remove("diff_ref")
                        .and_then(|v| v.get("digest").cloned())
                {
                    map.insert("diff_digest".into(), digest);
                }
                item
            })
            .collect();
        let combined = serde_json::json!({
            "owner_maintenance_notices": items,
            "total_notices": raw_notices.len(),
            "truncated_for_budget": true,
        })
        .to_string();
        if estimate_tokens(&combined) <= total_budget {
            return vec![combined];
        }
    }
    // Extreme multi-notice fallback: retain as many compact head+tail entries as fit
    // and list the exact count so the prompt strictly respects total_budget.
    let mut kept = Vec::new();
    for raw in raw_notices {
        let mut entry = compact_boundary_notice_value(raw, 20, 1);
        if let Some(map) = entry.as_object_mut()
            && let Some(digest) = map
                .remove("diff_ref")
                .and_then(|v| v.get("digest").cloned())
        {
            map.insert("diff_digest".into(), digest);
        }
        kept.push(entry);
        let probe = serde_json::json!({
            "owner_maintenance_notices": kept,
            "total_notices": raw_notices.len(),
            "omitted_notices": raw_notices.len().saturating_sub(kept.len()),
            "truncated_for_budget": true,
        })
        .to_string();
        if estimate_tokens(&probe) > total_budget {
            kept.pop();
            break;
        }
    }
    let summary = serde_json::json!({
        "owner_maintenance_notices": kept,
        "total_notices": raw_notices.len(),
        "omitted_notices": raw_notices.len().saturating_sub(kept.len()),
        "truncated_for_budget": true,
    })
    .to_string();
    vec![summary]
}

#[cfg(test)]
mod auto_defer_reason_compat_tests {
    use super::{
        selectable_event_text, selectable_events_prompt, selectable_events_prompt_with_universe,
    };
    use shenko_store::store::PriorDeferral;
    use shenko_types::ids::EntityId;
    use shenko_types::inbox::{InboxEvent, InboxEventKind, WEB_INPUT_SOURCE};

    #[test]
    fn selectable_event_text_matches_both_current_and_legacy_auto_defer_reason() {
        let id: EntityId = "12345678-aaaa-4aaa-8aaa-aaaaaaaaaaaa".parse().unwrap();
        for reason in [
            crate::loop_runner::AUTO_DEFER_REASON,
            "本轮未明确处置；系统保留待复查，未推定主体决定忽略",
        ] {
            let rendered = selectable_event_text(
                "12345678",
                Some(&PriorDeferral {
                    event_id: id,
                    step_no: Some(7),
                    reason: Some(reason.to_owned()),
                }),
            );
            assert_eq!(rendered, "12345678[续自 step 7]");
        }
        let explicit = selectable_event_text(
            "12345678",
            Some(&PriorDeferral {
                event_id: id,
                step_no: Some(9),
                reason: Some("等对方补充".to_owned()),
            }),
        );
        assert_eq!(explicit, "12345678[延后自 step 9：等对方补充]");
        let no_reason = selectable_event_text(
            "12345678",
            Some(&PriorDeferral {
                event_id: id,
                step_no: Some(3),
                reason: None,
            }),
        );
        assert_eq!(no_reason, "12345678[延后自 step 3]");
    }

    #[test]
    fn selectable_events_prompt_groups_by_origin_uses_short_prefixes_and_expands_collisions() {
        let now = chrono::Utc::now();
        let make_group = |id: &str, group_id: &str, label: &str, mentions: &[&str]| InboxEvent {
            event_id: id.parse().unwrap(),
            kind: InboxEventKind::Message,
            source: "napcat".into(),
            created_at: now,
            payload: serde_json::json!({
                "account": "qq:10000",
                "actor": {"platform_id": "20001", "own_account": false},
                "content": {"text": "普通群消息", "mentions": mentions},
                "reply_target": {
                    "kind": "group",
                    "id": group_id,
                    "label": label,
                    "account": "qq:10000",
                    "shape": "group"
                }
            }),
        };
        let web = InboxEvent {
            event_id: "aa112233-0001-4000-8000-000000000001".parse().unwrap(),
            kind: InboxEventKind::Message,
            source: WEB_INPUT_SOURCE.into(),
            created_at: now,
            payload: serde_json::json!({"content": "请检查状态"}),
        };
        let dm = InboxEvent {
            event_id: "bb112233-0002-4000-8000-000000000002".parse().unwrap(),
            kind: InboxEventKind::Message,
            source: "napcat".into(),
            created_at: now,
            payload: serde_json::json!({
                "account": "qq:10000",
                "actor": {"platform_id": "30001", "own_account": false},
                "content": {"text": "私聊测试", "mentions": []},
                "reply_target": {
                    "kind": "private",
                    "id": "30001",
                    "label": "私聊 QQ 30001",
                    "account": "qq:10000",
                    "shape": "one_to_one"
                }
            }),
        };
        let mention_self = make_group(
            "cc112233-0003-4000-8000-000000000003",
            "8001",
            "群 8001",
            &["10000"],
        );
        let child_msg = InboxEvent {
            event_id: "dd112233-0004-4000-8000-000000000004".parse().unwrap(),
            kind: InboxEventKind::SystemEvent,
            source: "model-child".into(),
            created_at: now,
            payload: serde_json::json!({"text": "子任务汇报"}),
        };
        let g1_collide_a = make_group(
            "ee112233-1111-4000-8000-000000000005",
            "8001",
            "群 8001",
            &[],
        );
        let g1_collide_b = make_group(
            "ee112233-2222-4000-8000-000000000006",
            "8001",
            "群 8001",
            &["20099"],
        );
        let g2_deferred = make_group(
            "ff112233-0007-4000-8000-000000000007",
            "8002",
            "群 8002",
            &["all"],
        );
        // Feed in deliberately scrambled order to verify deterministic priority grouping.
        let prior_g2 = PriorDeferral {
            event_id: g2_deferred.event_id,
            step_no: Some(12),
            reason: Some(crate::loop_runner::AUTO_DEFER_REASON.to_owned()),
        };
        let hidden_universe_collider: EntityId =
            "aa112233-9999-4000-8000-000000000099".parse().unwrap();
        let events = [
            (&g1_collide_a, None),
            (&g2_deferred, Some(&prior_g2)),
            (&mention_self, None),
            (&child_msg, None),
            (&web, None),
            (&g1_collide_b, None),
            (&dm, None),
        ];
        let mut universe: Vec<EntityId> = events.iter().map(|(e, _)| e.event_id).collect();
        universe.push(hidden_universe_collider);

        let rendered = selectable_events_prompt_with_universe(events, &universe);
        // Verify section ordering: Direct < GroupMentionSelf < Other < GroupOther.
        let pos_direct = rendered.find("- 直聊/操作台（2 条）").expect("direct section");
        let pos_mention = rendered.find("- 群聊 @你（1 条").expect("mention section");
        let pos_other = rendered.find("- 其他来源（1 条）").expect("other section");
        let pos_group = rendered.find("- 其余群聊（3 条").expect("group section");
        assert!(pos_direct < pos_mention && pos_mention < pos_other && pos_other < pos_group, "{rendered}");

        // Verify short prefixes, collision auto-expansion (including against hidden universe),
        // and compact deferral marker without repeating verbose boilerplate.
        assert!(rendered.contains("网页直聊：aa112233-0"), "{rendered}");
        assert!(rendered.contains("私聊 QQ 30001：bb112233"), "{rendered}");
        assert!(rendered.contains("群 8001：cc112233"), "{rendered}");
        assert!(rendered.contains("子任务消息：dd112233"), "{rendered}");
        assert!(rendered.contains("群 8001（2 条）：ee112233-1, ee112233-2"), "{rendered}");
        assert!(rendered.contains("群 8002：ff112233[续自 step 12]"), "{rendered}");
        assert!(rendered.contains("注：带 [续自/延后自 ...] 标记的是之前已看过的延后消息"), "{rendered}");
        assert!(!rendered.contains("就算前面聊天里找不到了"), "{rendered}");

        // Verify every rendered short prefix resolves cleanly via authored_controls dispose parser.
        let spec = crate::authored_controls::parse_disposition_with_candidates(
            &serde_json::json!({
                "event_ids": ["ee112233-1", "ee112233-2", "ff112233"],
                "disposition": "ignored",
            })
            .to_string(),
            1,
            &universe,
        )
        .expect("short prefixes resolve cleanly");
        assert_eq!(
            spec.target_event_ids(),
            vec![g1_collide_a.event_id, g1_collide_b.event_id, g2_deferred.event_id]
        );

        // Without hidden collider, `web` uses default 8-char prefix.
        let plain = selectable_events_prompt([(&web, None)]);
        assert!(plain.contains("网页直聊：aa112233\n"), "{plain}");
        assert!(!plain.contains("注：带 [续自/延后自"), "{plain}");
    }

    #[tokio::test]
    async fn long_metadata_header_does_not_truncate_tail_keywords_for_related_recall() {
        use super::selected_event_text_preview;
        use shenko_channel_adapters::common::{StagedMessageOptions, staged_message_with_options};
        use shenko_kernel::Supervisor;
        use shenko_kernel::hooks::{HookPayload, HookPointId};
        use shenko_memory::recall_contribution::{
            MemoryRecallConfig, MemoryRecallContributionPlugin, MemoryRecallPluginConfig,
        };
        use shenko_store::{MemoryEntry, Store};
        use shenko_types::channel::{
            AudienceShape, ChannelActor, ChannelContent, ChannelEnvelope, ChannelReplyTarget,
        };
        use shenko_types::commit::CommitRef;
        use shenko_types::ids::{
            BranchId, ControllerEpoch, LedgerSeq, RecordRevision, RuntimeGeneration,
        };
        use shenko_types::plugin_runtime::{ContextCollectRequest, SelectedEventSummary};
        use shenko_types::subject::{
            GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep,
            SubjectStepState,
        };
        use shenko_types::task::TaskRecord;
        use std::sync::Arc;

        // Build a synthetic channel envelope whose rendered metadata header exceeds 180 chars.
        let envelope = ChannelEnvelope {
            schema_version: 1,
            provider: "qq-official".into(),
            account: "bot_acct_demo_001".into(),
            tenant: None,
            transport_identity_domain: "qq-official:demo".into(),
            conversation: Some("GROUP_DEMO_ABCDEF1234567890ABCDEF1234567890".into()),
            thread: None,
            message_id: "msg-demo-001".into(),
            source_event_revision: None,
            occurred_at: None,
            received_at: chrono::Utc::now(),
            actor: ChannelActor {
                platform_id: "OPENID_DEMO_1234567890ABCDEF1234567890ABCDEF".into(),
                display_name: Some("星海观测站值班员[甲组]".into()),
                alias: Some("南岸灯塔守望者".into()),
                group_role: None,
                own_account: Some(false),
                person_ref: Some("林小舟".into()),
                role_grant_ref: Some("grant-admin-demo".into()),
            },
            content: ChannelContent {
                text: format!(
                    "{}，顺便问一下上次记的秘制红烧鱼头做法里最后要不要放紫苏叶？",
                    "今天整理厨房清单的时候顺手核对了采购单和火候记录，顺路记下几个备选菜谱并和朋友确认周末聚餐的菜单安排与时间表".repeat(2)
                ),
                segments: Vec::new(),
                reply_to: None,
                mentions: vec!["bot_acct_demo_001".into()],
            },
            reply_target: Some(ChannelReplyTarget {
                kind: "group".into(),
                id: "GROUP_DEMO_ABCDEF1234567890ABCDEF1234567890".into(),
                label: "周末厨房实验交流大群".into(),
                account: "bot_acct_demo_001".into(),
                tenant: None,
                conversation: Some("GROUP_DEMO_ABCDEF1234567890ABCDEF1234567890".into()),
                shape: Some(AudienceShape::Group),
            }),
            attachments: Vec::new(),
            raw_ref: None,
        };
        let staged = staged_message_with_options(
            &envelope,
            &StagedMessageOptions {
                audience: Some("周末厨房实验交流大群（每周六晚开灶）"),
                verified_identity: Some("林小舟"),
                quoted_author: None,
                bot_mention_identity: None,
            },
        );
        let header_chars = staged
            .find("] ")
            .map(|idx| staged[..idx + 2].chars().count())
            .expect("staged line has header");
        assert!(
            header_chars >= 180,
            "expected synthetic header >= 180 chars, got {header_chars}: {staged}"
        );

        let preview = selected_event_text_preview(&staged, 320);
        assert!(
            preview.contains("红烧鱼头") && preview.contains("紫苏叶"),
            "tail keywords must survive preview extraction: {preview}"
        );
        assert!(
            !preview.contains("OPENID_DEMO_"),
            "metadata header must not pollute text_preview: {preview}"
        );

        // Verify the extracted preview hits [翻到的相关笔记] via MemoryRecallContributionPlugin.
        let dir = std::env::temp_dir().join(format!("shenko-ctx-preview-recall-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let agent_id = EntityId::new();
        let genesis_id = EntityId::new();
        let first_id = EntityId::new();
        let ledger_id = store.ledger.ledger_id();
        let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
        let obj = store
            .cas
            .seal_object(b"preview recall fixture", "text/plain", "fixture", "raw", 1)
            .unwrap()
            .object;
        let genesis = SubjectGenesis {
            genesis_id,
            subject_id: agent_id,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: obj.clone(),
            initial_profile_ref: obj.clone(),
            home_manifest_ref: obj.clone(),
            bootstrap_event_ref: obj.clone(),
            created_commit: precommit,
        };
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id,
            branch_id: BranchId::new(),
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration("preview-recall-test".into()),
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
        let root = TaskRecord::subject_root(head.subject_root_task_id, agent_id, obj, precommit);
        store.initialize_genesis(&genesis, &head, &first, &root).unwrap();

        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut old_recipe = MemoryEntry::new(
            agent_id,
            "秘制红烧鱼头做法：出锅前三分钟放几片新鲜紫苏叶提香，不要加料酒。",
        );
        old_recipe.created_at_ms = now_ms - 5 * 86_400_000;
        store.insert_memory_entry(&old_recipe).unwrap();

        let supervisor = Supervisor::new(RuntimeGeneration("preview-recall-test".into()));
        supervisor.publish_services().await.unwrap();
        let fiber = supervisor
            .spawn(
                MemoryRecallContributionPlugin,
                MemoryRecallPluginConfig {
                    store: Arc::clone(&store),
                    config: MemoryRecallConfig::default(),
                },
            )
            .await
            .unwrap();

        let request = ContextCollectRequest {
            agent_id,
            scope_id: EntityId(head.branch_id.0),
            step_no: 2,
            window_id: EntityId::new(),
            window_generation: 1,
            window_covers_through: None,
            compacted_through: None,
            leaf_seq: None,
            selected_events: vec![SelectedEventSummary {
                event_id: EntityId::new(),
                raw_event_id: None,
                source: "qq-official".into(),
                conversation_key: Some("qq-official:group:demo".into()),
                text_preview: preview,
                attached: Vec::new(),
                sender: None,
            }],
        };
        let dispatch = supervisor
            .hooks
            .snapshot()
            .dispatch(&HookPayload::Custom {
                point: HookPointId::CONTEXT_COLLECT,
                value: serde_json::to_value(&request).unwrap(),
            })
            .await;
        assert_eq!(dispatch.contributions.len(), 1);
        let bytes = store
            .cas
            .read_object(&dispatch.contributions[0].data.digest)
            .unwrap();
        let contribution = shenko_context_policy::contribution::ContributionPayload::read(&bytes).unwrap();
        assert!(
            contribution.contains("[翻到的相关笔记]") && contribution.contains("秘制红烧鱼头做法"),
            "RELATED recall must hit tail keyword after stripping 180+ char header: {contribution}"
        );

        fiber.dispose().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn bracketed_message_body_prefix_survives_preview_and_hits_related_recall() {
        use super::selected_event_text_preview;
        use shenko_kernel::Supervisor;
        use shenko_kernel::hooks::{HookPayload, HookPointId};
        use shenko_memory::recall_contribution::{
            MemoryRecallConfig, MemoryRecallContributionPlugin, MemoryRecallPluginConfig,
        };
        use shenko_store::{MemoryEntry, Store};
        use shenko_types::commit::CommitRef;
        use shenko_types::ids::{
            BranchId, ControllerEpoch, LedgerSeq, RecordRevision, RuntimeGeneration,
        };
        use shenko_types::plugin_runtime::{ContextCollectRequest, SelectedEventSummary};
        use shenko_types::subject::{
            GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep,
            SubjectStepState,
        };
        use shenko_types::task::TaskRecord;
        use std::sync::Arc;

        // Real staged message whose user body legitimately starts with `[红烧鱼头] `.
        let staged = "[qq-official:group:demo 小明] [红烧鱼头] 怎么做";
        let preview = selected_event_text_preview(staged, 320);
        assert_eq!(
            preview, "[红烧鱼头] 怎么做",
            "only the outer staged header may be stripped; user bracket prefix must remain intact"
        );

        let dir = std::env::temp_dir().join(format!("shenko-ctx-bracket-body-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
        let agent_id = EntityId::new();
        let genesis_id = EntityId::new();
        let first_id = EntityId::new();
        let ledger_id = store.ledger.ledger_id();
        let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
        let obj = store
            .cas
            .seal_object(b"bracket body recall fixture", "text/plain", "fixture", "raw", 1)
            .unwrap()
            .object;
        let genesis = SubjectGenesis {
            genesis_id,
            subject_id: agent_id,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: obj.clone(),
            initial_profile_ref: obj.clone(),
            home_manifest_ref: obj.clone(),
            bootstrap_event_ref: obj.clone(),
            created_commit: precommit,
        };
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id,
            branch_id: BranchId::new(),
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration("bracket-body-test".into()),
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
        let root = TaskRecord::subject_root(head.subject_root_task_id, agent_id, obj, precommit);
        store.initialize_genesis(&genesis, &head, &first, &root).unwrap();

        let now_ms = chrono::Utc::now().timestamp_millis();
        let mut old_recipe = MemoryEntry::new(
            agent_id,
            "家常红烧鱼头：先煎至两面金黄，再加葱姜炖十五分钟。",
        );
        old_recipe.created_at_ms = now_ms - 5 * 86_400_000;
        store.insert_memory_entry(&old_recipe).unwrap();

        let supervisor = Supervisor::new(RuntimeGeneration("bracket-body-test".into()));
        supervisor.publish_services().await.unwrap();
        let fiber = supervisor
            .spawn(
                MemoryRecallContributionPlugin,
                MemoryRecallPluginConfig {
                    store: Arc::clone(&store),
                    config: MemoryRecallConfig::default(),
                },
            )
            .await
            .unwrap();

        let request = ContextCollectRequest {
            agent_id,
            scope_id: EntityId(head.branch_id.0),
            step_no: 2,
            window_id: EntityId::new(),
            window_generation: 1,
            window_covers_through: None,
            compacted_through: None,
            leaf_seq: None,
            selected_events: vec![SelectedEventSummary {
                event_id: EntityId::new(),
                raw_event_id: None,
                source: "qq-official".into(),
                conversation_key: Some("qq-official:group:demo".into()),
                text_preview: preview,
                attached: Vec::new(),
                sender: None,
            }],
        };
        let dispatch = supervisor
            .hooks
            .snapshot()
            .dispatch(&HookPayload::Custom {
                point: HookPointId::CONTEXT_COLLECT,
                value: serde_json::to_value(&request).unwrap(),
            })
            .await;
        assert_eq!(dispatch.contributions.len(), 1);
        let bytes = store
            .cas
            .read_object(&dispatch.contributions[0].data.digest)
            .unwrap();
        let contribution =
            shenko_context_policy::contribution::ContributionPayload::read(&bytes).unwrap();
        assert!(
            contribution.contains("[翻到的相关笔记]") && contribution.contains("家常红烧鱼头"),
            "bracketed body prefix [红烧鱼头] must not be double-stripped before RELATED recall: {contribution}"
        );

        fiber.dispose().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
