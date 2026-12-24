//! The definite result of an action that ended before it armed an operation.
//!
//! Every external effect follows a committed T1, so a missing operation
//! proves that the action had no effect. Its owner waits for a `TaskResult`;
//! a parked task never sends one.
use anyhow::{Context as _, Result};
use shenko_store::{Store, child::NativeTaskClaim};
use shenko_types::{
    commit::CommitRef,
    evidence::{DecodeStatus, EvidenceReceipt, ObservationLevel},
    ids::{EntityId, LedgerSeq, RecordRevision},
    object::{Digest, ObjectRef, SchemaRef, VersionRef, ArtifactRef},
    operation::*,
    task::{TaskRecord, TaskResult},
};

use shenko_store::external::NATIVE_NOT_EXECUTED_OPERATION as OPERATION;

/// The owner reads this text; the full error stays in the runtime journal.
const MAX_REASON_CHARS: usize = 2000;

fn seal(store: &Store, value: &serde_json::Value, schema: &str) -> Result<ObjectRef> {
    match store.cas.seal_object(&serde_json::to_vec(value)?, "application/json", "native-not-executed", schema, 1) {
        Ok(sealed) => Ok(sealed.object),
        Err(error) => {
            store.close_external_writer();
            Err(error.into())
        }
    }
}

/// Settle a current claim whose handler armed nothing: outcome failed, no
/// effect, with the reason. `None` means that the claim was fenced meanwhile.
pub(crate) fn settle(
    store: &Store, claim: &NativeTaskClaim, authority: AuthorityRef, reason: &str,
) -> Result<Option<TaskResult>> {
    let invocation = &claim.invocation;
    let reason: String = reason.chars().take(MAX_REASON_CHARS).collect();
    // A model child sends steps of its own before its result operation.
    let executed = claim.task.memos.contains_key("external:last_operation");
    let result = seal(store, &serde_json::json!({"error": reason, "executed": executed}), "native-not-executed-result")?;
    let rule = seal(store, &serde_json::json!("nothing ran; a new request is a new action"), "native-not-executed-rule")?;
    let digest = claim.task.implementation_ref.artifact_digest.clone();
    let version = VersionRef {
        artifact: ArtifactRef { digest: digest.clone(), locator: "builtin:native-not-executed-v1".into() },
        symbol: OPERATION.into(),
        schema: SchemaRef {
            name: "native-not-executed-result".into(),
            major: 1,
            digest: Digest::blake3(b"native-not-executed-result-v1"),
        },
    };
    let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
    let mut operation = OperationRecord {
        record_schema_version: 1,
        operation_id: claim.operation_id,
        record_revision: RecordRevision(0),
        task_id: claim.task.task_id,
        logical_key: "native-not-executed".into(),
        operation_name: OPERATION.into(),
        input_schema_version: 1,
        output_schema_version: 1,
        final_input_ref: result.clone(),
        input_digest: result.digest.clone(),
        contract_ref: OperationContractRef {
            plugin_id: claim.task.implementation_ref.plugin_id,
            artifact_digest: digest,
            contract_digest: Digest::blake3(OPERATION.as_bytes()),
            receipt_reader_ref: version.clone(),
        },
        resource_bindings_ref: rule.clone(),
        authority_ref: authority,
        acceptance_predicate_ref: rule.clone(),
        retry_contract_ref: rule,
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
        attempt_id: EntityId::derived("native-not-executed-attempt-v1", invocation.invocation_id.to_string().as_bytes()),
        operation_id: claim.operation_id,
        attempt_no: 1,
        invocation_id: invocation.invocation_id,
        worker_id: invocation.worker_id,
        node_id: invocation.node_id,
        epoch: invocation.epoch,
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
    let operation = match store.arm_external_operation(invocation, &mut operation, &mut attempt)? {
        Some(existing) => existing,
        None => operation,
    };
    let operation = record(store, &operation)?.context("another operation owns this action")?;
    store.complete_native_task(claim, &operation)
}

/// Record the result that an armed record of this kind already names. A crash
/// between its two commits needs no provider query. `None`: another kind.
pub(crate) fn record(store: &Store, operation: &OperationRecord) -> Result<Option<OperationRecord>> {
    if operation.operation_name != OPERATION {
        return Ok(None);
    }
    if operation.state == OperationState::Resolved {
        return Ok(Some(operation.clone()));
    }
    let attempt = store.external_operation_attempt(operation.operation_id)?;
    let evidence = EvidenceReceipt {
        record_schema_version: 1,
        receipt_id: EntityId::derived("native-not-executed-receipt-v1", attempt.attempt_id.to_string().as_bytes()),
        operation_id: Some(operation.operation_id),
        attempt_id: Some(attempt.attempt_id),
        source_id: OPERATION.into(),
        source_instance_id: attempt.node_id.to_string(),
        source_event_key: None,
        producer_epoch: Some(attempt.epoch.0),
        producer_schema_version: Some("1".into()),
        raw_ref: operation.final_input_ref.clone(),
        decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
        decode_status: DecodeStatus::Decoded,
        observation_level: Some(ObservationLevel::RemoteCompleted),
        normalized_ref: Some(operation.final_input_ref.clone()),
        observed_at: Some(chrono::Utc::now()),
        received_commit: operation.prepared_commit,
    };
    store.record_external_evidence(operation.operation_id, attempt.attempt_id, evidence,
        Some(OperationOutcome::Failed), EffectStatus::None).map(Some)
}

/// The authority of a task that its owner's step created.
pub(crate) fn delegation(task: &TaskRecord, claim: &NativeTaskClaim) -> AuthorityRef {
    AuthorityRef {
        delegation_id: task.task_id,
        delegation_revision: RecordRevision(claim.invocation.task_revision.0),
        decision_ref: task.created_by_step_id.unwrap_or(claim.invocation.invocation_id),
    }
}
