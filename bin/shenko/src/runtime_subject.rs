//! A model incarnation may stop without taking ingress and recovery with it.
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;
use crate::runtime_model_health::RuntimeModelHealth;

use shenko_store::Store;
use shenko_subject::loop_runner::{SubjectLoopState, run_subject_loop_retaining_inbox};
use shenko_types::{error::ShenkoError, ids::EntityId};
use tokio_util::sync::CancellationToken;

/// One owner from dispatcher startup through all subject incarnations.
/// Only this owner waits on the health Notify. The durable budget must
/// survive a short recovery followed by another refusal.
pub(crate) struct ModelGate {
    pub(crate) health: Arc<RuntimeModelHealth>,
    pub(crate) runtime: EntityId,
    last_journal: Option<Instant>,
}

impl ModelGate {
    pub(crate) fn new(health: Arc<RuntimeModelHealth>, runtime: EntityId) -> Self {
        Self { health, runtime, last_journal: None }
    }

    pub(crate) async fn wait_until_eligible(&mut self, store: &Store, agent: EntityId,
        live: &shenko_ui::ws::LiveStatus, cancel: &CancellationToken) -> Result<(), ShenkoError> {
        check_writer(store)?;
        let Some(mut facts) = self.health.refusal(self.runtime) else { return Ok(()); };
        let mut fingerprint = recovery_fingerprint(store, agent)?;
        let mut observed_changes = 0_u64;
        let mut checks = 0_u64;
        let watchdog = Duration::from_secs(600);
        let mut diagnostic = Instant::now() + watchdog;
        let mut poll = tokio::time::interval_at(Instant::now() + Duration::from_millis(250), Duration::from_millis(250));
        poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut entry = true;
        loop {
            let now = Instant::now();
            if now >= diagnostic { checks += 1; }
            use shenko_store::runtime_boundary::SubjectQuiesceState;
            use shenko_types::subject::{SubjectMode, SubjectStepState};
            let (head, step) = store.load_subject(agent)?;
            let mut pause = store.open_subject_quiesce(agent)?.map(|p| p.state);
            if pause == Some(SubjectQuiesceState::Requested) && head.mode == SubjectMode::Active
                && step.state == SubjectStepState::Planned {
                match store.pause_subject_at_boundary(&head) {
                    Ok(Some(_)) => pause = Some(SubjectQuiesceState::Paused),
                    Ok(None) => pause = store.open_subject_quiesce(agent)?.map(|p| p.state),
                    Err(ShenkoError::Conflict(_)) if recovery_fingerprint(store, agent)? != fingerprint => {
                        fingerprint = recovery_fingerprint(store, agent)?;
                        continue;
                    }
                    Err(error) => return Err(error),
                }
            }
            let reason = format!("模型缺少当前可用证据，不能发起新工作。仍接收消息，可用 CLI pause/resume。资格恢复后自动继续，只有既有 DispatchLost 债务可人工对账。步骤 {}，修订 {}，暂停请求 {pause:?}，已观察到 {observed_changes} 次持久状态变化，十分钟复查 {checks} 次。{facts}", step.step_no, step.record_revision.0);
            live.set_subject_blocked(Some(reason.clone()));
            if entry && self.last_journal.is_none_or(|last| now.duration_since(last) >= Duration::from_secs(60)) {
                self.last_journal = Some(now);
                store.journal_runtime_error(agent, shenko_store::RuntimeErrorContext {
                    kind: "subject_incarnation_blocked".into(), source_module: module_path!().into(),
                    message: reason.clone(), step_no: Some(step.step_no),
                    extra: serde_json::json!({"model_eligibility":facts,"step_id":step.step_id,"ingress_available":true}),
                    ..Default::default()
                });
            }
            if now >= diagnostic {
                tracing::warn!(%agent, %reason, "model evidence still unavailable after ten minutes");
                diagnostic = now + watchdog;
            } else if entry {
                tracing::info!(%agent, %reason, "model evidence unavailable");
            }
            entry = false;
            loop {
                // The durable poll also bounds a check/Notify race. Neither a
                // changed fingerprint nor a deadline permits another make().
                let notified = tokio::select! { biased;
                    _ = cancel.cancelled() => return Ok(()),
                    _ = poll.tick() => false,
                    _ = self.health.wait_for_change() => true,
                };
                check_writer(store)?;
                if self.health.is_eligible(self.runtime) {
                    live.set_subject_blocked(None);
                    return Ok(());
                }
                let mut changed = false;
                if !notified {
                    let next = recovery_fingerprint(store, agent)?;
                    if next != fingerprint {
                        fingerprint = next;
                        observed_changes += 1;
                        changed = true;
                    }
                }
                if notified || changed || Instant::now() >= diagnostic {
                    let Some(next) = self.health.refusal(self.runtime) else {
                        live.set_subject_blocked(None);
                        return Ok(());
                    };
                    if next != facts || changed || Instant::now() >= diagnostic {
                        facts = next;
                        break;
                    }
                }
            }
        }
    }
}

fn check_writer(store: &Store) -> Result<(), ShenkoError> {
    if !store.ledger.writer_is_open() {
        return Err(ShenkoError::storage("Store writer closed while waiting for model evidence"));
    }
    Ok(())
}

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
        // A refusal that awaits a repair takes the ordinary backoff.
        return Ok(!evidence.awaits_repair() && evidence.permits_retry(step.active_request_id) && store.open_subject_quiesce(agent)?.is_none());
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
    mut gate: ModelGate,
) -> Result<(), ShenkoError> {
    let mut last_original_recovery = None;
    let mut retry_delay = std::time::Duration::from_secs(1);
    loop {
        if cancel.is_cancelled() { return Ok(()); }
        crate::disk_room::wait(store.cas.base(), |reason| live.set_subject_blocked(reason),
            || check_writer(&store).map(|()| cancel.is_cancelled())).await?;
        gate.wait_until_eligible(&store, agent, &live, &cancel).await?;
        if cancel.is_cancelled() { return Ok(()); }
        let result = match make() {
            Ok(state) => {
                live.set_subject_blocked(None);
                let stop = cancel.clone();
                let health = gate.health.clone();
                let runtime = gate.runtime;
                let folder = store.cas.base().to_owned();
                match tokio::spawn(run_subject_loop_retaining_inbox(state, stop,
                    move || health.is_eligible(runtime) && crate::disk_room::enough(&folder))).await {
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
        // A cancelled, never-dispatched receipt can surface as Other here.
        // Eligibility, not the shape of the last error, decides whether to park.
        if shenko_types::authority::is_model_evidence_fenced(&error)
            || !gate.health.is_eligible(gate.runtime)
            || !crate::disk_room::enough(store.cas.base()) { continue; }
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
            "第 {round} 轮（分支步骤 {}）未完成。新消息继续接收。", step.step_no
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
            if !gate.health.is_eligible(gate.runtime)
                || missing_policy_revision.is_some_and(|revision| policies.configuration_revision() != revision)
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
