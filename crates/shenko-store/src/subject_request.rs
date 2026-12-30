//! Durable main-request receipts —  (X03/X11/X12).
//!
//! The subject's own finite model generation uses the same durable
//! task/operation/attempt discipline as a child: before any wire send, the
//! exact request identity (request_id + attempt_id + selected send), the
//! sealed input plan and the payload/provider digests are committed in L.
//! The broker's receipt sink records the terminal provider evidence
//! independently of whether the caller is still waiting, so a late or lost
//! caller never loses the result and never gains a reason to replay. An
//! unknown outcome stays unknown: the armed quota send is never settled and
//! the step is reconciled, not blindly re-dispatched.

use rusqlite::{OptionalExtension, TransactionBehavior, params};

use shenko_types::commit::CommitRef;
use shenko_types::error::ShenkoError;
use shenko_types::ids::{EntityId, LedgerSeq};
use shenko_types::object::{Digest, ObjectRef};

use crate::store::{Store, storage_error};

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS subject_request_attempts (
    request_id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    step_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    send_id TEXT,
    state TEXT NOT NULL,
    input_plan_ref TEXT NOT NULL,
    payload_digest TEXT NOT NULL,
    provider_binding_digest TEXT NOT NULL,
    data TEXT NOT NULL,
    created_commit_seq INTEGER NOT NULL,
    updated_commit_seq INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_subject_request_step
    ON subject_request_attempts(agent_id, step_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_subject_rejected_correction
    ON subject_steps(branch_id, step_no) WHERE state='retired'
    AND json_extract(data,'$.retry_reason_ref.codec.name')='SubjectContextReselection';
"#;

/// Few steps were ever chosen anew. Start from them: from the attempts, each
/// one ever made costs a seek to its step. A request the engine was seen to
/// have ended holds nothing any more; its outcome stays unknown in its row.
pub(crate) const RETIRED_INFERENCE_DEBTS: &str = "SELECT s.data, a.data FROM subject_steps s
    CROSS JOIN subject_request_attempts a ON a.step_id=s.step_id
    WHERE a.agent_id=?1 AND s.state='retired'
      AND json_extract(s.data,'$.retry_reason_ref.codec.name') IN ('SubjectInferenceReselection','SubjectContextReselection')
      AND (json_extract(a.data,'$.state')='dispatched'
        OR COALESCE(json_extract(a.data,'$.resolved_terminal.outcome.termination.kind'), json_extract(a.data,'$.terminal.outcome.termination.kind'))='unknown')
      AND NOT EXISTS (SELECT 1 FROM local_ended_inferences e WHERE e.request_id=a.request_id)
    ORDER BY a.created_commit_seq";

pub enum InferenceReselection {
    Interrupted(&'static str),
    RejectedCorrection,
    /// The provider refused this input on a route that did not change.
    RejectedInput,
    /// The sealed input can no longer be sent under the installed hooks.
    HookGraphChanged,
}

/// Durable rejected-input constraint sealed by `SubjectContextReselection` for
/// one `(branch_id, step_no)`. Callers with broker/binding knowledge scope
/// `input_limit` to the physical model endpoint recorded in `input_plan_ref`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct RejectedInputConstraint {
    pub input_limit: u32,
    #[serde(default)]
    pub input_plan_ref: Option<ObjectRef>,
    /// The limit is a target: an input that cannot get smaller is still sent.
    #[serde(default)]
    pub best_effort: bool,
}

pub(crate) fn step_has_effects(tx: &rusqlite::Transaction<'_>, step_id: EntityId) -> Result<bool, ShenkoError> {
    tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM subject_intents WHERE step_id=?1)
             OR EXISTS(SELECT 1 FROM subject_event_dispositions WHERE step_id=?1)
             OR EXISTS(SELECT 1 FROM tasks WHERE json_extract(data,'$.created_by_step_id')=?1)",
        [step_id.to_string()], |row| row.get(0),
    ).map_err(storage_error)
}

/// The durable lifecycle of one main-request attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubjectRequestState {
    /// Committed before submission; the broker has not executed the send
    /// boundary yet. A crash here proves the request never dispatched.
    Armed,
    /// The broker's send boundary passed; the request may be in flight. A
    /// crash here leaves the outcome unknown until terminal evidence lands.
    Dispatched,
    /// Terminal provider evidence is durably recorded; `terminal` is set.
    Terminal,
}

/// The terminal evidence of one main-request attempt.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SubjectRequestTerminal {
    /// `provider_terminal` keeps the stop reason; `never_dispatched` proves
    /// no wire send happened; `transport_rejected` keeps the failure class;
    /// `unknown` stays recoverable debt and is never renamed to failure.
    pub outcome: serde_json::Value,
    /// Sealed original `InferenceResult`, when a result object exists.
    pub result_ref: Option<ObjectRef>,
    pub recorded_commit: CommitRef,
}

/// One durable main-request attempt (schema 1). The same request_id is the
/// single identity of the sealed step's wire request; a new attempt of the
/// same step uses a new request_id under a new attempt row.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SubjectRequestAttempt {
    pub schema_version: u32,
    pub request_id: EntityId,
    pub attempt_id: EntityId,
    pub agent_id: EntityId,
    pub step_id: EntityId,
    pub send_id: Option<EntityId>,
    pub state: SubjectRequestState,
    pub input_plan_ref: ObjectRef,
    pub payload_digest: Digest,
    pub provider_binding_digest: Digest,
    pub terminal: Option<SubjectRequestTerminal>,
    /// 同一 request 在 Unknown 之后收到的确定回执。两次观察各有自己的提交。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_terminal: Option<SubjectRequestTerminal>,
    pub created_commit: CommitRef,
}

impl SubjectRequestAttempt {
    pub(crate) fn validate_arm(&self) -> Result<(), ShenkoError> {
        if self.schema_version != 1 || self.request_id == EntityId::nil() || self.attempt_id == EntityId::nil()
            || self.state != SubjectRequestState::Armed || self.terminal.is_some() || self.resolved_terminal.is_some()
        {
            return Err(ShenkoError::conflict("invalid subject request attempt"));
        }
        Ok(())
    }

    fn same_request(&self, other: &Self) -> bool {
        self.attempt_id == other.attempt_id && self.agent_id == other.agent_id
            && self.step_id == other.step_id && self.send_id == other.send_id
            && self.input_plan_ref == other.input_plan_ref && self.payload_digest == other.payload_digest
            && self.provider_binding_digest == other.provider_binding_digest
    }

    pub fn latest_terminal(&self) -> Option<&SubjectRequestTerminal> {
        self.resolved_terminal.as_ref().or(self.terminal.as_ref())
    }
}

pub(crate) fn request_owns_step(
    attempt: &SubjectRequestAttempt,
    step: &shenko_types::subject::SubjectStep,
) -> bool {
    // The immutable request row owns the canonical attempt identity. The
    // ordinary subject loop leaves the step's optional attempt pointer empty;
    // a retained explicit pointer must still name this exact original attempt.
    step.state == shenko_types::subject::SubjectStepState::AwaitingModel
        && step.step_id == attempt.step_id
        && step.active_request_id == Some(attempt.request_id)
        && step.active_attempt_id.is_none_or(|id| id == attempt.attempt_id)
        && step.input_plan_ref.as_ref() == Some(&attempt.input_plan_ref)
}

impl Store {
    /// Commit the armed attempt before any wire send. Idempotent on
    /// `request_id`: an existing identical row replays its commit; the same
    /// request_id with different facts is a conflict that never rewrites the
    /// original record. The arm commits in the SAME transaction as the step's
    /// transition into `AwaitingModel` when called inside one; the standalone
    /// form is the recovery path that re-arms a retried attempt.
    pub fn arm_subject_request(
        &self,
        attempt: &SubjectRequestAttempt,
    ) -> Result<CommitRef, ShenkoError> {
        let authority = self.reserve_authority()?;
        authority.with_mutation(&self.ledger,
            || self.try_arm_subject_request(attempt, &authority),
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    fn try_arm_subject_request(
        &self,
        attempt: &SubjectRequestAttempt,
        authority: &crate::authority::AuthorityReservation,
    ) -> Result<CommitRef, ShenkoError> {
        attempt.validate_arm()?;
        let mut conn = self.ledger.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        if let Some(existing) = self.read_subject_request_tx(&tx, attempt.request_id)? {
            // Idempotency compares the durable identity of the request: the
            // sealed plan, payload/binding digests and the attempt binding.
            // `created_commit` is assigned by this store and never part of it.
            if existing.same_request(attempt) {
                tx.commit().map_err(storage_error)?;
                return Ok(existing.created_commit);
            }
            return Err(ShenkoError::conflict(
                "subject request identity reused with different facts",
            ));
        }
        authority.check(&tx, self.capabilities.incarnation, Some(attempt.agent_id))?;
        let ordered: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM commit_authority_policy)", [], |row| row.get(0))
            .map_err(storage_error)?;
        if ordered { return Err(shenko_types::authority::authority_fenced(
            "new subject requests require the atomic ordered S0 boundary")); }
        let seq = self.ledger.allocate_seq(&tx)?;
        let commit = CommitRef::new(self.ledger.ledger_id(), seq);
        let mut stored = attempt.clone();
        stored.created_commit = commit;
        self.insert_subject_request_tx(&tx, &stored, seq)?;
        self.record_subject_commit(&tx, commit, 1)?;
        tx.commit().map_err(storage_error)?;
        Ok(commit)
    }

    pub(crate) fn subject_request_exists(
        &self, tx: &rusqlite::Transaction<'_>, attempt: &SubjectRequestAttempt,
    ) -> Result<bool, ShenkoError> {
        let Some(existing) = self.read_subject_request_tx(tx, attempt.request_id)? else { return Ok(false) };
        if !existing.same_request(attempt) || existing.state != SubjectRequestState::Armed {
            return Err(ShenkoError::conflict("subject request identity already used"));
        }
        Ok(true)
    }

    /// Tx-scoped insert of one armed attempt. The step transition that
    /// admits a request uses it, so the `AwaitingModel` transition and the
    /// armed request identity commit in ONE transaction: a request can never
    /// be visible without its receipt identity, and the identity can never
    /// be visible without the step that owns it.
    pub(crate) fn insert_subject_request_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        attempt: &SubjectRequestAttempt,
        seq: LedgerSeq,
    ) -> Result<(), ShenkoError> {
        if self.subject_request_exists(tx, attempt)? { return Ok(()); }
        let stored = attempt;
        tx.execute(
            "INSERT INTO subject_request_attempts
                (request_id, agent_id, step_id, attempt_id, send_id, state,
                 input_plan_ref, payload_digest, provider_binding_digest,
                 data, created_commit_seq, updated_commit_seq)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11)",
            params![
                stored.request_id.to_string(),
                stored.agent_id.to_string(),
                stored.step_id.to_string(),
                stored.attempt_id.to_string(),
                stored.send_id.map(|id| id.to_string()),
                serde_json::to_string(&stored.state)?,
                serde_json::to_string(&stored.input_plan_ref)?,
                stored.payload_digest.0.as_str(),
                stored.provider_binding_digest.0.as_str(),
                serde_json::to_string(&stored)?,
                seq.0 as i64,
            ],
        )
        .map_err(storage_error)?;
        Ok(())
    }

    /// The durable send boundary, called by the broker receipt sink exactly
    /// once per armed attempt. A second call for the same request is a
    /// conflict: the request may already be in flight and its identity must
    /// not be re-marked.
    pub fn mark_subject_request_dispatched(
        &self,
        request_id: EntityId,
    ) -> Result<CommitRef, ShenkoError> {
        let attempt = self.subject_request_attempt(request_id)?
            .ok_or_else(|| ShenkoError::not_found("subject request attempt"))?;
        if attempt.state != SubjectRequestState::Armed {
            return Err(ShenkoError::conflict("subject request already crossed its dispatch boundary"));
        }
        let (head, step) = self.load_subject(attempt.agent_id)?;
        if head.mode != shenko_types::subject::SubjectMode::Active
            || !request_owns_step(&attempt, &step)
        {
            return Err(shenko_types::authority::authority_fenced("request no longer owns the registered step"));
        }
        let authority = self.reserve_admission(&head, crate::authority::AdmissionPosition {
            key: format!("attempt/{}/dispatch", attempt.attempt_id),
            reads: vec![format!("step/{}/revision/{}", step.step_id, step.record_revision.0)],
            attempt_id: Some(attempt.attempt_id), expected_steps: vec![step], ..Default::default()
        },
            &serde_json::json!({"kind": "subject.request_dispatch", "attempt": attempt}))?;
        authority.with_mutation(&self.ledger,
            || self.try_transition_subject_request(
                request_id,
                None,
                Some(&authority),
            ),
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// Record terminal provider evidence independently of the caller. This
    /// is the durable receipt: it runs even when the waiting task is gone, so
    /// the result survives a crash between the wire answer and the step's S1.
    pub fn record_subject_request_terminal(
        &self,
        request_id: EntityId,
        terminal: &SubjectRequestTerminal,
    ) -> Result<CommitRef, ShenkoError> {
        self.ledger.with_factual_mutation(
            || self.try_transition_subject_request(request_id, Some(terminal), None),
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    fn try_transition_subject_request(
        &self,
        request_id: EntityId,
        terminal: Option<&SubjectRequestTerminal>,
        authority: Option<&crate::authority::AuthorityReservation>,
    ) -> Result<CommitRef, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        let mut attempt = self
            .read_subject_request_tx(&tx, request_id)?
            .ok_or_else(|| ShenkoError::not_found("subject request attempt"))?;
        let late = attempt.state == SubjectRequestState::Terminal;
        if let Some(incoming) = terminal {
            if late {
                for recorded in [attempt.terminal.as_ref(), attempt.resolved_terminal.as_ref()].into_iter().flatten() {
                    if incoming.outcome == recorded.outcome && incoming.result_ref == recorded.result_ref {
                        return Ok(recorded.recorded_commit);
                    }
                }
                let original_unknown = attempt.terminal.as_ref().and_then(|t| t.outcome.pointer("/termination/kind"))
                    .and_then(|kind| kind.as_str()) == Some("unknown");
                if !original_unknown || attempt.resolved_terminal.is_some()
                    || incoming.outcome.pointer("/termination/kind").and_then(|v| v.as_str()) != Some("provider_terminal")
                    || incoming.outcome["status"] != "success" {
                    return Err(ShenkoError::conflict("conflicting terminal evidence for subject request"));
                }
                let reference = incoming.result_ref.as_ref().ok_or_else(|| ShenkoError::conflict("late provider result is absent"))?;
                let bytes = self.cas.read_object(&reference.digest)?;
                let result: serde_json::Value = serde_json::from_slice(&bytes)?;
                if reference.bytes != bytes.len() as u64 || Digest::blake3(&bytes) != reference.digest
                    || result["request_id"] != serde_json::to_value(request_id)?
                    || result["status"] != incoming.outcome["status"] || result["termination"] != incoming.outcome["termination"]
                    || !result["response"].is_object() {
                    return Err(ShenkoError::conflict("late provider result differs from original request"));
                }
            }
        } else if attempt.state != SubjectRequestState::Armed {
            return Err(ShenkoError::conflict("subject request already crossed its dispatch boundary"));
        }
        if let Some(authority) = authority {
            authority.check(&tx, self.capabilities.incarnation, Some(attempt.agent_id))?;
            let (head, step) = crate::store::read_subject(&tx, attempt.agent_id)?;
            if head.mode != shenko_types::subject::SubjectMode::Active
                || !request_owns_step(&attempt, &step)
            {
                return Err(shenko_types::authority::authority_fenced("request lost its active step before dispatch"));
            }
        }
        let seq = self.ledger.allocate_seq(&tx)?;
        let commit = CommitRef::new(self.ledger.ledger_id(), seq);
        if let Some(mut terminal) = terminal.cloned() {
            // The commit that records this terminal IS the terminal's commit:
            // the receipt and its commit reference are one fact.
            terminal.recorded_commit = commit;
            if late {
                attempt.resolved_terminal = Some(terminal);
            } else {
                attempt.terminal = Some(terminal);
            }
            attempt.state = SubjectRequestState::Terminal;
        } else {
            attempt.state = SubjectRequestState::Dispatched;
        }
        let changed = tx
            .execute(
                "UPDATE subject_request_attempts SET state=?2, data=?3, updated_commit_seq=?4
                 WHERE request_id=?1",
                params![
                    request_id.to_string(),
                    serde_json::to_string(&attempt.state)?,
                    serde_json::to_string(&attempt)?,
                    seq.0 as i64,
                ],
            )
            .map_err(storage_error)?;
        if changed != 1 {
            return Err(ShenkoError::conflict("stale subject request row"));
        }
        let replayed = authority.map(|authority| authority.record_admission(&tx, commit)).transpose()?.unwrap_or(false);
        self.record_subject_commit(&tx, commit, 1 + i64::from(authority.is_some()))?;
        tx.commit().map_err(storage_error)?;
        if let Some(authority) = authority { authority.materialized(); }
        if replayed {
            return Err(shenko_types::authority::authority_fenced("historical dispatch grant remains an original unknown attempt"));
        }
        Ok(commit)
    }

    /// 旧请求的未结额度跨输入修订保留，后来的确定回执仍归旧请求。
    pub fn retired_inference_debts(
        &self,
        agent: EntityId,
    ) -> Result<Vec<(shenko_types::subject::SubjectStep, SubjectRequestAttempt)>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut query = conn.prepare_cached(RETIRED_INFERENCE_DEBTS).map_err(storage_error)?;
        let rows = query.query_map([agent.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        }).map_err(storage_error)?;
        rows.map(|row| {
            let (step, attempt) = row.map_err(storage_error)?;
            Ok((serde_json::from_str(&step)?, serde_json::from_str(&attempt)?))
        }).collect()
    }

    /// Survives restart and additional R0 replacements at this logical step.
    pub fn rejected_input_constraint(
        &self,
        step: &shenko_types::subject::SubjectStep,
    ) -> Result<Option<RejectedInputConstraint>, ShenkoError> {
        let reference: Option<String> = self.ledger.conn.lock().query_row(
            "SELECT json_extract(data,'$.retry_reason_ref') FROM subject_steps
             WHERE branch_id=?1 AND step_no=?2 AND state='retired'
             AND json_extract(data,'$.retry_reason_ref.codec.name')='SubjectContextReselection'",
            params![step.branch_id.0.to_string(), step.step_no], |row| row.get(0),
        ).optional().map_err(storage_error)?;
        let Some(reference) = reference else { return Ok(None) };
        let bytes = self.obligation_object_bytes(&serde_json::from_str(&reference)?).map_err(storage_error)?;
        Ok(Some(serde_json::from_slice(&bytes)?))
    }

    /// Survives restart and additional R0 replacements at this logical step.
    pub fn rejected_input_limit(
        &self,
        step: &shenko_types::subject::SubjectStep,
    ) -> Result<Option<u32>, ShenkoError> {
        Ok(self.rejected_input_constraint(step)?.map(|constraint| constraint.input_limit))
    }

    /// 在单次写事务中重读全部原请求。有正文终局时让原接收路径优先处理。
    pub fn reselect_inference_input(&self, expected: &shenko_types::subject::SubjectBranchHead,
        step: &shenko_types::subject::SubjectStep, cause: InferenceReselection) -> Result<(), ShenkoError> {
        use shenko_types::subject::SubjectStepState;
        use shenko_types::ids::RecordRevision;
        let authority = self.reserve_authority()?;
        authority.with_mutation(&self.ledger, || {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(storage_error)?;
            authority.check(&tx, self.capabilities.incarnation, Some(expected.agent_id))?;
            let mut head = crate::store::checked_head(&tx, expected)?;
            let current = crate::store::read_step(&tx, &head.branch_id, head.next_step_id)?
                .ok_or_else(|| ShenkoError::not_found("registered inference step"))?;
            crate::store::validate_step_binding(&head, &current)?;
            if current.step_id != step.step_id || current.record_revision != step.record_revision
                || current.active_request_id != step.active_request_id || current.input_plan_ref != step.input_plan_ref
                || !matches!(current.state, SubjectStepState::AwaitingModel | SubjectStepState::RetryPending | SubjectStepState::Preparing)
                || current.model_result_ref.is_some() || current.model_outcome_ref.is_some()
                || current.commit_ref.is_some() || current.decision_ref.is_some() {
                return Err(ShenkoError::conflict("inference input already advanced"));
            }
            let attempts = Self::subject_request_attempts_tx(&tx, head.agent_id, current.step_id)?;
            let active = current.active_request_id.map(|request| attempts.iter().find(|a| a.request_id == request)
                .ok_or_else(|| ShenkoError::conflict("registered request is missing"))).transpose()?;
            for attempt in &attempts {
                if let Some(terminal) = attempt.latest_terminal()
                    && terminal.outcome["status"] == "success" {
                    return Err(ShenkoError::ResnapshotRequired { reason: "original request has a result".into() });
                }
                if Some(&attempt.input_plan_ref) == current.input_plan_ref.as_ref() {
                    continue;
                }
                // The current plan may be a later reseal of the same step
                // (a reconciliation re-bind keeps the earlier attempts). A
                // historical attempt keeps its own sealed identity: verify
                // it against the plan it was actually sealed from, while
                // the active attempt stays strictly on the current plan.
                if Some(&attempt.request_id) == current.active_request_id.as_ref() {
                    return Err(ShenkoError::conflict("active request belongs to a different input"));
                }
                #[derive(serde::Deserialize)]
                struct SealedRequestPlan<'a> {
                    step_id: EntityId,
                    step_no: u64,
                    #[serde(borrow)]
                    payload: &'a serde_json::value::RawValue,
                    #[serde(borrow)]
                    provider_binding: &'a serde_json::value::RawValue,
                }
                let plan_bytes = self.obligation_object_bytes(&attempt.input_plan_ref).map_err(storage_error)?;
                let plan: SealedRequestPlan = serde_json::from_slice(&plan_bytes).map_err(storage_error)?;
                if plan.step_id != current.step_id || plan.step_no != current.step_no
                    || Digest::blake3(plan.payload.get().as_bytes()) != attempt.payload_digest
                    || Digest::blake3(plan.provider_binding.get().as_bytes()) != attempt.provider_binding_digest
                {
                    return Err(ShenkoError::conflict("historical request differs from its sealed input"));
                }
            }
            let terminal = active.and_then(SubjectRequestAttempt::latest_terminal);
            let rejected = terminal.is_some_and(|t| t.outcome.pointer("/status/rejected/http_status")
                .and_then(|v| v.as_u64()).and_then(|status| u16::try_from(status).ok())
                .is_some_and(shenko_types::subject::refusal_is_about_input));
            // A refused input is planned again only after its refusal was
            // reconciled with a changed route or capability.
            let reconciled = |step: &shenko_types::subject::SubjectStep| -> Result<bool, ShenkoError> {
                let Some(reference) = step.retry_reason_ref.as_ref() else { return Ok(false) };
                let evidence: shenko_types::subject::SubjectRetryEvidence =
                    serde_json::from_slice(&self.obligation_object_bytes(reference).map_err(storage_error)?)?;
                Ok(evidence.reconciled(step.active_request_id))
            };
            let (reason, codec, limit) = match cause {
                InferenceReselection::HookGraphChanged if !rejected || reconciled(&current)? =>
                    ("the hook graph changed before the send", "SubjectInferenceReselection", None),
                InferenceReselection::Interrupted(reason) if !rejected => (reason, "SubjectInferenceReselection", None),
                InferenceReselection::RejectedCorrection | InferenceReselection::RejectedInput if rejected && current.state == SubjectStepState::RetryPending
                    && active.is_some_and(|a| a.state == SubjectRequestState::Terminal)
                    && terminal.is_some_and(|t| t.result_ref.is_some() && t.outcome["termination"]["kind"] == "transport_rejected") => {
                    if step_has_effects(&tx, current.step_id)? {
                        return Err(ShenkoError::conflict("rejected step already has effects"));
                    }
                    // A position keeps its first limit; a later selection adds none.
                    let limited: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM subject_steps
                        WHERE branch_id=?1 AND step_no=?2 AND state='retired'
                        AND json_extract(data,'$.retry_reason_ref.codec.name')='SubjectContextReselection')",
                        params![current.branch_id.0.to_string(), current.step_no], |row| row.get(0)).map_err(storage_error)?;
                    match cause {
                        InferenceReselection::RejectedInput if limited =>
                            ("new input joined a refused one", "SubjectInferenceReselection", None),
                        InferenceReselection::RejectedInput =>
                            ("provider rejected the input", "SubjectContextReselection", Some(self.rejected_input_target(&current)?)),
                        _ => ("provider rejected pinned correction", "SubjectContextReselection", Some(self.rejected_correction_limit(&current)?)),
                    }
                }
                _ => return Err(ShenkoError::conflict("inference reselection differs from terminal evidence")),
            };
            let mut next = current.clone();
            next.step_id = EntityId::new();
            next.state = SubjectStepState::Planned;
            next.record_revision = RecordRevision(0);
            next.input_plan_ref = None;
            next.context_revision = None;
            next.active_request_id = None;
            next.active_attempt_id = None;
            next.retry_reason_ref = None;
            let mut retired = current.clone();
            retired.state = SubjectStepState::Retired;
            retired.record_revision = RecordRevision(current.record_revision.0 + 1);
            let mut evidence = serde_json::json!({"schema_version":1,"reason":reason,
                "step_id":current.step_id,"next_step_id":next.step_id,"input_plan_ref":current.input_plan_ref,
                "prior_retry_reason_ref":current.retry_reason_ref,
                "requests":attempts.iter().map(|a| (a.request_id,a.attempt_id,&a.terminal,&a.resolved_terminal)).collect::<Vec<_>>()});
            if let Some(limit) = limit { evidence["input_limit"] = limit.into(); }
            if limit.is_some() && matches!(cause, InferenceReselection::RejectedInput) { evidence["best_effort"] = true.into(); }
            evidence["inbox_mark"] = tx.query_row("SELECT COALESCE(MAX(rowid),0) FROM inbox_events", [],
                |row| row.get::<_, i64>(0)).map_err(storage_error)?.into();
            retired.retry_reason_ref = Some(self.cas.seal_object(&serde_json::to_vec(&evidence)?,
                "application/json", "inference_recovery", codec, 1)?.object);
            self.requeue_rejected_inputs(&tx, &head, &current)?;
            self.replace_subject_step(&tx, &mut head, &current, &retired, &next)?;
            tx.commit().map_err(storage_error)?;
            authority.materialized();
            Ok(())
        }, |error| matches!(error, ShenkoError::Storage(_)))
    }

    /// Read one attempt by its exact request identity.
    pub fn subject_request_attempt(
        &self,
        request_id: EntityId,
    ) -> Result<Option<SubjectRequestAttempt>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        self.read_subject_request_tx(&conn, request_id)
    }

    /// All attempts of one step, oldest first. Resume uses this to find an
    /// armed attempt whose terminal receipt may have landed while the caller
    /// was gone — the durable receipt, never a blind replay, decides.
    pub fn subject_request_attempts_for_step(
        &self,
        agent_id: EntityId,
        step_id: EntityId,
    ) -> Result<Vec<SubjectRequestAttempt>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        Self::subject_request_attempts_tx(&conn, agent_id, step_id)
    }

    pub(crate) fn subject_request_attempts_tx(
        conn: &rusqlite::Connection, agent_id: EntityId, step_id: EntityId,
    ) -> Result<Vec<SubjectRequestAttempt>, ShenkoError> {
        let mut stmt = conn
            .prepare_cached(
                "SELECT data FROM subject_request_attempts
                 WHERE agent_id=?1 AND step_id=?2
                 ORDER BY created_commit_seq",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![agent_id.to_string(), step_id.to_string()], |row| {
                row.get::<_, String>(0)
            })
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        rows.into_iter()
            .map(|data| serde_json::from_str(&data).map_err(ShenkoError::Serde))
            .collect()
    }

    pub(crate) fn read_subject_request_tx(
        &self,
        conn: &rusqlite::Connection,
        request_id: EntityId,
    ) -> Result<Option<SubjectRequestAttempt>, ShenkoError> {
        let data: Option<String> = conn
            .query_row(
                "SELECT data FROM subject_request_attempts WHERE request_id=?1",
                params![request_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        data.map(|data| serde_json::from_str(&data).map_err(ShenkoError::Serde))
            .transpose()
    }
}
