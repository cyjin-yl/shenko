//! Subject outbox — the outbound half of the subject timeline.
//!
//! The subject loop publishes each completed model output here so transports
//! (the Web UI, other channels) can render it without reaching into loop state.
use serde::{Deserialize, Serialize};

/// The text part identity shared by the committed projection and the
/// streamed surface: `message_id` is the step id, `part_id` names the part
/// inside it. One identity means a client that watched the stream absorbs
/// the committed message instead of appending the same text twice
///
pub const TEXT_PART_ID: &str = "text/0";

/// One outbound subject message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboxMessage {
    /// What kind of output this is, e.g. `"thought"` or `"reply"`.
    pub kind: String,
    /// The subject step number that produced it.
    pub step: u64,
    pub step_id: shenko_types::ids::EntityId,
    #[serde(flatten)]
    pub origin: shenko_store::output_parts::OutputOrigin,
    pub commit_ref: shenko_types::commit::CommitRef,
    /// Receiver-local commit sequence used only for durable replay. Together
    /// with `step_id` it pages steps imported in one commit without confusing
    /// that position with the immutable source `commit_ref` above.
    pub replay_seq: u64,
    /// The model output text.
    pub text: String,
    /// Already validated and committed publication actions; never reparse text.
    pub publications: Vec<shenko_types::subject::PublicationIntent>,
    /// Identity revision in effect after this step, so transports
    /// can refresh the displayed name/soul when it changes.
    pub identity_revision: Option<u64>,
}

/// 输入选择和任务出生都由账本确定。只有正在继续的工具回合继承上一轮的直聊来源。
pub(super) fn direct_inputs(store: &shenko_store::Store, head: &shenko_types::subject::SubjectBranchHead,
    events: &[shenko_types::inbox::InboxEvent]) -> Result<Vec<shenko_types::ids::EntityId>, shenko_types::error::ShenkoError> {
    use shenko_types::{error::ShenkoError, inbox::{InboxEventKind, WEB_INPUT_SOURCE}, subject::StepDecision, task::TaskResult};
    let mut ids: std::collections::BTreeSet<_> = events.iter().filter(|event| event.source == WEB_INPUT_SOURCE
        && event.kind == InboxEventKind::Message && event.payload.get("submission_id").is_some())
        .map(|event| event.event_id).collect();
    let mut parents = std::collections::BTreeSet::new();
    if let Some(step) = head.committed_step_id { parents.insert((head.branch_id.0, step)); }
    else if let Some(fork) = store.subject_branch_fork(head.branch_id.clone())? && let Some(step) = fork.parent_head.committed_step_id {
        parents.insert((fork.parent_head.branch_id.0, step));
    }
    for event in events.iter().filter(|e| e.source == "native-child" && e.kind == InboxEventKind::TaskResult) {
        let result: TaskResult = serde_json::from_value(event.payload.clone())?;
        let task = store.external_task(result.task_id).map_err(|err| ShenkoError::storage(err.to_string()))?;
        if task.agent_id == head.agent_id && let Some(step) = task.created_by_step_id { parents.insert((head.branch_id.0, step)); }
    }
    for (branch, id) in parents {
        if let Some(step) = store.get_step(&shenko_types::ids::BranchId(branch), id)?
            && let Some(reference) = step.decision_ref {
            let decision: StepDecision = serde_json::from_slice(&store.cas.read_object(&reference.digest)?)?;
            if decision.step_id != id || !matches!(decision.input_plan_ref.codec.major, 17..=20) { continue; }
            let waits_for_result = decision.output.controls.iter().any(|control| matches!(control.action,
                shenko_types::output::OutputAction::Delegate { .. } | shenko_types::output::OutputAction::DelegateModel { .. }
                | shenko_types::output::OutputAction::Remember { .. } | shenko_types::output::OutputAction::Reply { .. }));
            if waits_for_result || decision.output.text.trim().is_empty() && !decision.output.controls.is_empty() {
                ids.extend(decision.output.direct_input_ids);
            }
        }
    }
    Ok(ids.into_iter().collect())
}

pub(super) fn content_kind(output: &shenko_types::output::ParsedOutput) -> &'static str {
    match (output.schema_version, output.direct_input_ids.is_empty()) {
        (6, false) => "web_content",
        (6, true) => "inspect_content",
        _ => "thought",
    }
}

/// Replayable committed-only projection. Stable IDs let transports de-duplicate
/// a repeated snapshot independently of effect dispatch.
pub fn committed_after(
    store: &shenko_store::Store,
    subject_id: shenko_types::ids::EntityId,
    seq: u64,
    after_step_id: Option<shenko_types::ids::EntityId>,
    limit: usize,
) -> anyhow::Result<Vec<OutboxMessage>> {
    store
        .committed_decisions_after(subject_id, seq, after_step_id, limit)?
        .into_iter()
        .map(|decision| committed_message(store, subject_id, decision))
        .collect()
}

/// The committed steps at these positions, in the given order.
pub fn committed_at(
    store: &shenko_store::Store,
    subject_id: shenko_types::ids::EntityId,
    positions: &[shenko_store::intents::CommittedPosition],
) -> anyhow::Result<Vec<OutboxMessage>> {
    positions
        .iter()
        .map(|at| committed_message(store, subject_id, store.committed_decision_at(*at)?))
        .collect()
}

fn committed_message(
    store: &shenko_store::Store,
    subject_id: shenko_types::ids::EntityId,
    (replay_seq, step, decision): (u64, shenko_types::subject::SubjectStep, shenko_types::subject::StepDecision),
) -> anyhow::Result<OutboxMessage> {
    let identity_revision = store
        .identity_receipt(step.step_id)?
        .and_then(|r| r.outcome.revision());
    Ok(OutboxMessage {
        kind: content_kind(&decision.output).into(),
        step: step.step_no,
        step_id: step.step_id,
        origin: store.step_output_origin(subject_id, &step)?,
        commit_ref: step
            .commit_ref
            .ok_or_else(|| anyhow::anyhow!("missing committed ref"))?,
        replay_seq,
        text: decision.output.text,
        publications: decision.publication_intents,
        identity_revision,
    })
}
