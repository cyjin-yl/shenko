//! A model incarnation may stop without taking ingress and recovery with it.
use std::sync::Arc;

use shenko_store::Store;
use shenko_subject::loop_runner::{SubjectLoopState, run_subject_loop_retaining_inbox};
use shenko_types::{error::ShenkoError, ids::EntityId};
use tokio_util::sync::CancellationToken;

fn recovery_fingerprint(store: &Store, agent: EntityId) -> Result<Vec<u8>, ShenkoError> {
    let (head, step) = store.load_subject(agent)?;
    let attempt = step.active_request_id.map(|id| store.subject_request_attempt(id)).transpose()?;
    let pause = store.open_subject_quiesce(agent)?;
    Ok(serde_json::to_vec(&(head, step, attempt, pause))?)
}

fn original_ready(store: &Store, agent: EntityId) -> Result<bool, ShenkoError> {
    use shenko_types::subject::{SubjectRetryEvidence, SubjectStepState};
    let (_, step) = store.load_subject(agent)?;
    if step.state == SubjectStepState::ResultRecorded {
        return Ok(true);
    }
    if step.state == SubjectStepState::RetryPending {
        let object = step.retry_reason_ref.as_ref()
            .ok_or_else(|| ShenkoError::conflict("recovery_blocked: missing retry evidence"))?;
        let evidence: SubjectRetryEvidence = serde_json::from_slice(
            &store.cas.read_object(&object.digest)?,
        )?;
        // Match the live loop's resource-wait classification. DispatchLost
        // retains uncertain debt; reopening it is not original-result recovery.
        return Ok(evidence.permits_retry(step.active_request_id) && store.open_subject_quiesce(agent)?.is_none());
    }
    let Some(request) = step.active_request_id else { return Ok(false); };
    let Some(attempt) = store.subject_request_attempt(request)? else { return Ok(false); };
    let Some(terminal) = attempt.latest_terminal() else { return Ok(false); };
    let Some(result_ref) = terminal.result_ref.as_ref() else { return Ok(false); };
    let result: shenko_broker::request::InferenceResult = serde_json::from_slice(
        &store.cas.read_object(&result_ref.digest)?,
    )?;
    Ok(matches!(result.status, shenko_broker::request::InferenceStatus::Success))
}

/// Reconstruct only after a durable subject/request fact changed. A timer is
/// only an observation cadence, never permission to resend an Unknown request.
/// The fresh state constructor and the ordinary S0/S1 recovery path still check
/// every original seal, authority epoch and request receipt.
pub(crate) async fn supervise(
    mut make: impl FnMut() -> Result<SubjectLoopState, ShenkoError> + Send,
    store: Arc<Store>,
    agent: EntityId,
    policies: Arc<shenko_context_policy::PolicyRegistry>,
    live: Arc<shenko_ui::ws::LiveStatus>,
    cancel: CancellationToken,
) -> Result<(), ShenkoError> {
    let mut last_original_recovery = None;
    let mut retry_delay = std::time::Duration::from_secs(1);
    loop {
        if cancel.is_cancelled() { return Ok(()); }
        let result = match make() {
            Ok(state) => {
                live.set_subject_blocked(None);
                let stop = cancel.clone();
                match tokio::spawn(run_subject_loop_retaining_inbox(state, stop)).await {
                    Ok(result) => result,
                    Err(error) => Err(ShenkoError::other(format!("subject incarnation terminated: {error}"))),
                }
            }
            // Construction can also cross the owner's stop boundary. A
            // running loop classifies its own closure, including secondary
            // recovery errors, so never reinterpret its returned failure here.
            Err(error) if cancel.is_cancelled()
                && error.is_runtime_admission_closed_for(store.capabilities().incarnation) => return Ok(()),
            Err(error) => Err(error),
        };
        if cancel.is_cancelled() { return result; }
        let error = match result {
            Ok(()) => ShenkoError::other("subject incarnation stopped unexpectedly"),
            Err(error) => error,
        };
        // Loss of persistence or authority belongs to installation recovery.
        // A model/request refusal belongs to this supervised incarnation.
        if matches!(&error, ShenkoError::Storage(_) | ShenkoError::Io(_)
                | ShenkoError::RuntimeAdmissionClosed { .. })
            || matches!(&error, ShenkoError::Protocol(p) if p.scope == shenko_types::error::ErrorScope::Writer)
        {
            return Err(error);
        }
        // A late original may have arrived between the failed reader and this
        // supervisor. Give that exact new fact one recovery pass; never loop
        // on the same result or mistake a timer for replay permission.
        let before = recovery_fingerprint(&store, agent)?;
        let missing_policy_revision = match &error {
            ShenkoError::ContextPoliciesMissing { policy_revision, .. } => Some(*policy_revision),
            _ => None,
        };
        if missing_policy_revision.is_none() && original_ready(&store, agent)?
            && last_original_recovery.as_ref() != Some(&before) {
            last_original_recovery = Some(before);
            retry_delay = std::time::Duration::from_secs(1);
            continue;
        }
        let (head, step) = store.load_subject(agent)?;
        let round = store.cumulative_committed_step_no(agent)?
            .saturating_sub(head.committed_step_no).saturating_add(step.step_no);
        store.journal_runtime_error(agent, shenko_store::RuntimeErrorContext {
            kind: "subject_incarnation_blocked".into(),
            source_module: module_path!().into(),
            message: error.to_string(),
            step_no: Some(step.step_no),
            extra: serde_json::json!({"ingress_available":true,"automatic_replay":false,
                "step_id": step.step_id, "branch_id": step.branch_id, "cumulative_step_no": round}),
            ..Default::default()
        });
        live.set_subject_blocked(Some(format!(
            "第 {round} 轮（分支步骤 {}）暂时无法推进。新消息继续接收，运行时正在核对恢复条件。", step.step_no
        )));
        let deadline = tokio::time::Instant::now() + retry_delay;
        let paused = store.open_subject_quiesce(agent)?.is_some();
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = tokio::time::sleep(std::time::Duration::from_millis(250)) => {},
            }
            // A missing context policy waits for the configuration itself to
            // change; every other blocked state retries on the deadline.
            if missing_policy_revision.is_some_and(|revision| policies.configuration_revision() != revision)
                || recovery_fingerprint(&store, agent)? != before {
                retry_delay = std::time::Duration::from_secs(1);
                break;
            }
            if missing_policy_revision.is_none() && !paused && tokio::time::Instant::now() >= deadline {
                retry_delay = (retry_delay * 2).min(std::time::Duration::from_secs(30));
                break;
            }
        }
    }
}
