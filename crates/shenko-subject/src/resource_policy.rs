//! Durable dispatch of subject resource-share intents into the broker's typed
//! automatic-KV preference contract. Prose is never converted into weights.

use anyhow::Result;
use shenko_broker::{
    broker::BrokerHandle,
    kv::{AllocationPreferenceError, AutomaticAllocationPreferences},
};
use shenko_store::{Store, intents::{IntentDispatchEvidence, RESOURCE_SHARE_CONTRACT}};
use shenko_types::{
    error::ShenkoError,
    subject::{PolicyIntent, PolicyKind, ResourceShareChange},
};

/// Settle one resource-share intent. `attempted` says whether an external
/// effect was really attempted: a refusal observed before any broker apply
/// leaves the intent never-dispatched (the capability gap stays visible as
/// such), while an apply that was tried and refused keeps its dispatch
/// evidence and its real reason (#248).
fn settle(
    store: &Store,
    intent: &shenko_store::intents::CommittedIntent,
    state: &str,
    result: String,
    dispatch_evidence: IntentDispatchEvidence,
) -> Result<()> {
    store.settle_resource_policy_intent(
        intent.intent_id,
        intent.revision,
        state,
        &result,
        dispatch_evidence,
    )
}

fn preferences(
    change: &ResourceShareChange,
    current: AutomaticAllocationPreferences,
) -> AutomaticAllocationPreferences {
    if change.reset {
        return AutomaticAllocationPreferences::default();
    }
    AutomaticAllocationPreferences {
        subject_rebuild_weight: change
            .subject_rebuild_weight
            .unwrap_or(current.subject_rebuild_weight),
        children_rebuild_weight: change
            .children_rebuild_weight
            .unwrap_or(current.children_rebuild_weight),
    }
}

/// Dispatch every ready typed resource-share intent. The broker apply and
/// Store settlement are deliberately separate: identical accepted preferences
/// are an idempotent broker read, so a crash between them can be retried
/// without advancing the policy revision twice.
pub(crate) fn dispatch_ready_resource_policies(
    store: &Store,
    broker: Option<&BrokerHandle>,
) -> Result<usize> {
    let intents = store.committed_intents(Some("policy"), Some("ready"), 32)?;
    let mut dispatched = 0usize;
    for intent in intents {
        if intent.contract != RESOURCE_SHARE_CONTRACT {
            continue;
        }
        let payload: PolicyIntent =
            serde_json::from_value(intent.payload.clone()).map_err(|error| {
                ShenkoError::conflict(format!("invalid resource-share payload: {error}"))
            })?;
        if payload.intent_id != intent.intent_id
            || !matches!(payload.kind, PolicyKind::ResourceShare)
        {
            settle(
                store,
                &intent,
                "blocked",
                "resource-share payload identity or kind differs from its committed intent".into(),
                IntentDispatchEvidence::PreDispatchRefused,
            )?;
            dispatched += 1;
            continue;
        }
        let Some(change) = payload.resource_share else {
            settle(
                store,
                &intent,
                "blocked",
                "resource-share intent has no typed preferences; prose is not executable policy"
                    .into(),
                IntentDispatchEvidence::PreDispatchRefused,
            )?;
            dispatched += 1;
            continue;
        };
        if let Err(reason) = change.validate() {
            settle(store, &intent, "blocked", reason.to_string(), IntentDispatchEvidence::PreDispatchRefused)?;
            dispatched += 1;
            continue;
        }
        let Some(broker) = broker else {
            settle(
                store,
                &intent,
                "blocked",
                "capability not installed: resource-share dispatch requires an inference broker"
                    .into(),
                IntentDispatchEvidence::Unbound,
            )?;
            dispatched += 1;
            continue;
        };

        let mut snapshot = broker.kv_allocation_snapshot();
        if let Some(expected) = payload.target_revision
            && expected != snapshot.revision
        {
            settle(
                store,
                &intent,
                "blocked",
                format!(
                    "resource-share target revision changed: expected {expected}, actual {}",
                    snapshot.revision
                ),
                IntentDispatchEvidence::PreDispatchRefused,
            )?;
            dispatched += 1;
            continue;
        }
        let requested = preferences(&change, snapshot.preferences);
        let mut outcome = None;
        for _ in 0..4 {
            match broker.compare_and_apply_kv_preferences(
                &snapshot.domain,
                snapshot.revision,
                requested,
            ) {
                Ok(applied) => {
                    outcome = Some(Ok(applied));
                    break;
                }
                Err(AllocationPreferenceError::RevisionChanged { .. }) => {
                    snapshot = broker.kv_allocation_snapshot();
                    if let Some(expected) = payload.target_revision
                        && expected != snapshot.revision
                    {
                        outcome = Some(Err(format!(
                            "resource-share target revision changed: expected {expected}, actual {}",
                            snapshot.revision
                        )));
                        break;
                    }
                }
                Err(error) => {
                    outcome = Some(Err(error.to_string()));
                    break;
                }
            }
        }
        match outcome {
            Some(Ok(applied)) => {
                let result = format!(
                    "resource-share:revision:{}:domain:{}:subject_weight:{}:children_weight:{}:applicable:{}",
                    applied.revision,
                    applied.domain.domain_id,
                    applied.preferences.subject_rebuild_weight,
                    applied.preferences.children_rebuild_weight,
                    applied.applicable
                );
                settle(store, &intent, "settled", result, IntentDispatchEvidence::DispatchedRefused)?;
            }
            Some(Err(reason)) => {
                let (evidence, detail) = if reason.starts_with("resource-share target revision changed:") {
                    (IntentDispatchEvidence::PreDispatchRefused, reason)
                } else {
                    (IntentDispatchEvidence::DispatchedRefused, format!("resource-share refused: {reason}"))
                };
                settle(store, &intent, "blocked", detail, evidence)?;
            }
            None => settle(
                store,
                &intent,
                "blocked",
                "resource-share remained contended across bounded CAS retries".into(),
                IntentDispatchEvidence::DispatchedRefused,
            )?,
        }
        dispatched += 1;
    }
    Ok(dispatched)
}
