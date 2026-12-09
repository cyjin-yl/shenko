//! Replaceable Progress/InterruptPolicy observer.
//!
//! The policy never activates DND and never contacts the human. It turns a
//! durable no-progress interruption lineage into one merged system fact for
//! the subject's next ordinary step. The subject decides whether to accept,
//! narrow, reject, cancel or reschedule the suggested protection.

use anyhow::{Context, Result};
use shenko_broker::broker::BrokerHandle;
use shenko_store::{Store, external::MODEL_CHILD_STEP_OPERATION};
use shenko_types::{
    commit::CommitRef,
    ids::EntityId,
    inbox::{INTERRUPT_STALL_KIND, SUBJECT_ATTENTION_SOURCE, InboxEvent, InboxEventKind},
    operation::OperationState,
};
use std::collections::HashSet;

const POLICY_NAME: &str = "shenko.interrupt.stall/v1";
const PENDING_SAMPLE_LIMIT: usize = 256;
const MAX_LINEAGE_TASKS: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct InterruptPolicyConfig {
    pub stall_threshold: u32,
    pub policy_revision: u32,
}

impl Default for InterruptPolicyConfig {
    fn default() -> Self {
        Self {
            stall_threshold: 3,
            policy_revision: 1,
        }
    }
}

impl InterruptPolicyConfig {
    pub(crate) fn from_env() -> Self {
        let mut config = Self::default();
        if let Ok(value) = std::env::var("SHENKO_INTERRUPT_STALL_THRESHOLD")
            && let Ok(threshold) = value.parse::<u32>()
            && threshold > 0
        {
            config.stall_threshold = threshold;
        }
        if let Ok(value) = std::env::var("SHENKO_INTERRUPT_POLICY_REVISION")
            && let Ok(revision) = value.parse::<u32>()
            && revision > 0
        {
            config.policy_revision = revision;
        }
        config
    }
}

#[derive(Debug, Clone)]
pub(crate) struct InterruptObservation {
    pub task_id: EntityId,
    pub lineage_root: EntityId,
    pub interruptions: u32,
    pub checkpoint: Option<CommitRef>,
    pub completed_steps: u32,
    pub replay_input_bytes: u64,
    pub available_compute: Option<u64>,
    pub pending_sample_count: usize,
    pub oldest_pending_in_sample_age_ms: Option<u128>,
}

impl InterruptObservation {
    pub(crate) fn is_stalled(&self, config: InterruptPolicyConfig) -> bool {
        self.interruptions >= config.stall_threshold
            && self.checkpoint.is_some()
            && self.available_compute != Some(0)
    }
}

/// The durable work progress one continuation lineage had reached when a
/// generation yield was asked: how many child steps had resolved by then, and
/// the commit of the last one. A task's own claim/update commit is bookkeeping
/// — every continuation is a new task with new ones — so it can never show
/// whether the work advanced between two interruptions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct YieldProgress {
    steps: u32,
    checkpoint: CommitRef,
}

#[derive(Debug)]
struct LineageTask {
    yielded: bool,
    resolved_steps: u32,
    last_step_commit: Option<CommitRef>,
    created_commit: CommitRef,
}

/// Observe durable child lineages and retain at most one merged suggestion per
/// lineage checkpoint and policy revision. Replaying the observer is idempotent.
pub(crate) fn observe_and_propose(
    store: &Store,
    broker: Option<&BrokerHandle>,
    agent_id: EntityId,
    config: InterruptPolicyConfig,
) -> Result<usize> {
    let pending = store.pending_inbox_events(agent_id, PENDING_SAMPLE_LIMIT)?;
    let now = chrono::Utc::now();
    let mut oldest_pending: Option<chrono::DateTime<chrono::Utc>> = None;
    let mut pending_sample_count = 0usize;
    for (_, data) in pending {
        let Ok(event) = serde_json::from_str::<InboxEvent>(&data) else { continue };
        pending_sample_count += 1;
        oldest_pending = Some(oldest_pending.map_or(event.created_at, |current| current.min(event.created_at)));
    }
    let oldest_pending_in_sample_age_ms = oldest_pending.map(|created_at| {
        now.signed_duration_since(created_at).num_milliseconds().max(0) as u128
    });
    let available_compute = broker.and_then(|broker| broker.domain().compute_budget().available);
    let mut suggested = 0usize;
    let mut seen_lineages = HashSet::new();
    for task in store.native_generation_yield_tasks(agent_id, PENDING_SAMPLE_LIMIT)? {
        let Some(observation) = observe_lineage(store, task.task_id, available_compute,
            pending_sample_count, oldest_pending_in_sample_age_ms)? else { continue };
        if !seen_lineages.insert(observation.lineage_root) || !observation.is_stalled(config) {
            continue;
        }
        let checkpoint = observation.checkpoint.context("stalled observation has no checkpoint")?;
        let checkpoint_json = serde_json::to_string(&checkpoint)?;
        let event_id = EntityId::derived(
            "subject-attention/interrupt-stall/v1",
            format!("{agent_id}:{}:{checkpoint_json}:{}:{}",
                observation.lineage_root, config.policy_revision, config.stall_threshold).as_bytes(),
        );
        let existed = store.inbox_event_original(agent_id, event_id)?.is_some();
        if existed {
            continue;
        }
        let event = InboxEvent {
            event_id,
            kind: InboxEventKind::SystemEvent,
            payload: serde_json::json!({
                "schema_version": 1,
                "kind": INTERRUPT_STALL_KIND,
                "policy": POLICY_NAME,
                "policy_revision": config.policy_revision,
                "stall_threshold": config.stall_threshold,
                "task_id": observation.task_id,
                "lineage_root": observation.lineage_root,
                "interruptions": observation.interruptions,
                "checkpoint_commit": checkpoint,
                "completed_steps": observation.completed_steps,
                "replay_input_bytes": observation.replay_input_bytes,
                "available_compute": observation.available_compute,
                "pending_sample_count": observation.pending_sample_count,
                "pending_sample_limit": PENDING_SAMPLE_LIMIT,
                "oldest_pending_in_sample_age_ms": observation.oldest_pending_in_sample_age_ms,
                "suggestion": "Repeated external interruptions have not advanced this child's durable checkpoint. Protect the work with a bounded DND, change its duration or scope, reject, cancel it, or reschedule it.",
                "options": ["accept", "change_duration_or_scope", "reject", "cancel_task", "reschedule"],
                "cancel_control": "task_cancel",
            }),
            created_at: now,
            source: SUBJECT_ATTENTION_SOURCE.to_string(),
        };
        store.retain_inbox_event(agent_id, &event)?;
        suggested += 1;
    }
    Ok(suggested)
}

fn observe_lineage(
    store: &Store,
    task_id: EntityId,
    available_compute: Option<u64>,
    pending_sample_count: usize,
    oldest_pending_in_sample_age_ms: Option<u128>,
) -> Result<Option<InterruptObservation>> {
    let mut lineage = Vec::new();
    let mut completed_steps = 0u32;
    let mut replay_input_bytes = 0u64;
    let mut seen = HashSet::new();
    let mut current = Some(task_id);
    let mut lineage_root = task_id;
    while let Some(id) = current {
        if !seen.insert(id) || seen.len() > MAX_LINEAGE_TASKS {
            tracing::warn!(task_id=%id, "interrupt policy found a cyclic or overlong child lineage");
            return Ok(None);
        }
        let task = store.external_task(id)?;
        if task.kind != crate::model_child::MODEL_CHILD_KIND {
            break;
        }
        lineage_root = id;
        let yielded = store.native_generation_yield_checkpoint(id)?.is_some();
        let mut resolved_steps = 0u32;
        let mut last_step_commit = None;
        for operation in store.external_task_operations(id, MODEL_CHILD_STEP_OPERATION)? {
            replay_input_bytes = replay_input_bytes.saturating_add(operation.final_input_ref.bytes);
            if operation.state == OperationState::Resolved {
                completed_steps = completed_steps.saturating_add(1);
                resolved_steps = resolved_steps.saturating_add(1);
                if let Some(commit) = operation.evidence_through {
                    last_step_commit = Some(commit);
                }
            }
        }
        lineage.push(LineageTask { yielded, resolved_steps, last_step_commit, created_commit: task.created_commit });
        let input = store.native_task_input(&task)?;
        current = input.get("continued_from")
            .and_then(|value| serde_json::from_value::<EntityId>(value.clone()).ok());
    }
    // Oldest first: a yield's progress is everything the lineage had resolved
    // up to and including that task. A run of consecutive yields at the same
    // progress is a stall; the longest such run is what the policy reports.
    lineage.reverse();
    let Some(root) = lineage.first() else { return Ok(None) };
    let mut progress = YieldProgress { steps: 0, checkpoint: root.created_commit };
    let mut run: Option<(u32, YieldProgress)> = None;
    let mut longest: Option<(u32, YieldProgress)> = None;
    for task in &lineage {
        if task.resolved_steps > 0 {
            progress.steps = progress.steps.saturating_add(task.resolved_steps);
            if let Some(commit) = task.last_step_commit {
                progress.checkpoint = commit;
            }
        }
        if !task.yielded {
            continue;
        }
        run = match run {
            Some((count, at)) if at == progress => Some((count.saturating_add(1), at)),
            _ => Some((1, progress)),
        };
        if let Some((count, at)) = run
            && longest.as_ref().is_none_or(|(longest, _)| count >= *longest)
        {
            longest = Some((count, at));
        }
    }
    let Some((interruptions, at)) = longest else { return Ok(None) };
    Ok(Some(InterruptObservation {
        task_id,
        lineage_root,
        interruptions,
        checkpoint: Some(at.checkpoint),
        completed_steps,
        replay_input_bytes,
        available_compute,
        pending_sample_count,
        oldest_pending_in_sample_age_ms,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation(interruptions: u32, checkpoint: bool, available_compute: Option<u64>) -> InterruptObservation {
        InterruptObservation {
            task_id: EntityId::new(),
            lineage_root: EntityId::new(),
            interruptions,
            checkpoint: checkpoint.then(|| CommitRef::new(EntityId::new(), shenko_types::ids::LedgerSeq::ZERO)),
            completed_steps: 0,
            replay_input_bytes: 1024,
            available_compute,
            pending_sample_count: 2,
            oldest_pending_in_sample_age_ms: Some(50),
        }
    }

    #[test]
    fn stall_requires_the_configured_interruption_count_and_a_checkpoint() {
        let config = InterruptPolicyConfig { stall_threshold: 3, policy_revision: 1 };
        assert!(!observation(2, true, Some(1)).is_stalled(config));
        assert!(!observation(3, false, Some(1)).is_stalled(config));
        assert!(observation(3, true, Some(1)).is_stalled(config));
        assert!(observation(3, true, None).is_stalled(config));
        assert!(!observation(3, true, Some(0)).is_stalled(config));
    }
}
