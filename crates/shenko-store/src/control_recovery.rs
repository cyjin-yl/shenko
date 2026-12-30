//! Preserve a chosen control action without inventing a foreign Store commit.
//! Frozen S1, native T1/dispatch and native T2 may materialize their exact predecessor.
//! On its own ledger, a chosen S1, request arming, native claim or recovery of
//! running tasks is committed from its plan.
//! Other unapplied actions remain evidence for reconciliation; no replay here
//! grants permission to execute an external attempt.
use anyhow::{Context as _, Result, ensure};
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shenko_types::{
    authority::{CommitAdmission, CommitAdmissionObject, CommitAuthorityGrant},
    commit::CommitRef,
    error::ShenkoError,
    ids::{EntityId, RecordRevision},
    inbox::{InboxEvent, InboxEventKind},
    object::{Digest, ObjectRef},
    operation::EffectStatus,
    subject::{SubjectBranchHead, SubjectStep},
    task::{ImplementationRef, TaskRecord},
};

use crate::{ControlPredecessorEvidence, Store, authority::{admission_applied, admission_materialized}};

pub const CONTROL_RECONCILIATION_SOURCE: &str = "commit-authority-reconciliation";

/// A failure of a local database (this Store or the Node), not of the
/// evidence read from it.
fn local_storage_failure(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| cause.is::<rusqlite::Error>()
        || cause.downcast_ref::<ShenkoError>().is_some_and(|error| matches!(error, ShenkoError::Storage(_))))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct AdmissionEnvelope {
    schema_version: u32,
    kind: String,
    source_ledger_id: EntityId,
    head: SubjectBranchHead,
    predecessor_ref: ObjectRef,
    expected_tasks: Vec<TaskRecord>,
    snapshot_tasks: Vec<TaskRecord>,
    expected_steps: Vec<SubjectStep>,
    action: serde_json::Value,
}

/// A chosen action that [`Store::finish_chosen_action`] commits from its plan.
enum ChosenAction {
    RequestArm(Box<RequestArm>),
    NativeClaim { task_id: EntityId, implementation: ImplementationRef, settlement_only: bool },
    TaskRecovery { snapshot: serde_json::Value },
}

#[derive(Deserialize)]
struct RequestArm {
    step: SubjectStep,
    expected_head: SubjectBranchHead,
    expected_revision: RecordRevision,
    claim_send: Option<EntityId>,
    attempt: crate::SubjectRequestAttempt,
}

impl ChosenAction {
    fn read(action: &serde_json::Value) -> Option<Self> {
        if action.get("transition_ref").is_some() { return None; }
        match action["kind"].as_str()? {
            "subject.request_arm" => RequestArm::deserialize(action).ok().map(|arm| Self::RequestArm(Box::new(arm))),
            "native.claim" => Some(Self::NativeClaim {
                task_id: EntityId::deserialize(&action["task_id"]).ok()?,
                implementation: ImplementationRef::deserialize(&action["implementation"]).ok()?,
                settlement_only: action["settlement_only"].as_bool()?,
            }),
            "native.recover_batch" => Some(Self::TaskRecovery { snapshot: action.get("snapshot")?.clone() }),
            _ => None,
        }
    }
}

enum ReplayAction {
    NativeClaim,
    NativeArm,
    NativeDispatch,
    NativeCompletion,
    StepCommit,
}

impl AdmissionEnvelope {
    fn verified(bytes: &[u8], admission: &CommitAdmission) -> Result<Self> {
        ensure!(bytes.len() as u64 == admission.payload_ref.bytes
            && Digest::blake3(bytes) == admission.payload_ref.digest,
            "chosen control envelope differs from its identity");
        let envelope: Self = serde_json::from_slice(bytes)?;
        envelope.validate_identity(admission)?;
        Ok(envelope)
    }

    fn validate_identity(&self, admission: &CommitAdmission) -> Result<()> {
        ensure!(self.schema_version == 1 && self.kind == "store.control_admission"
            && self.head.agent_id == admission.subject_id
            && self.head.branch_id == admission.branch_id
            && self.head.controller_epoch == admission.controller_epoch
            && self.head.software_generation == admission.software_generation,
            "chosen control envelope disagrees with its immutable admission");
        Ok(())
    }

    // Classify by kind alone. An S1 without a transition may still recover
    // from its original plan after the full predecessor checks.
    fn replay_action(&self) -> Option<ReplayAction> {
        match self.action["kind"].as_str()? {
            "native.claim" => Some(ReplayAction::NativeClaim),
            "native.arm" => Some(ReplayAction::NativeArm),
            "native.dispatch" => Some(ReplayAction::NativeDispatch),
            "native.complete" | "native.finish" | "native.interrupt_wait" => Some(ReplayAction::NativeCompletion),
            "subject.step_commit" => Some(ReplayAction::StepCommit),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestArmingPredecessor {
    schema_version: u32,
    kind: String,
    head: SubjectBranchHead,
    previous_step: SubjectStep,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestDispatchPredecessor {
    schema_version: u32,
    kind: String,
    head: SubjectBranchHead,
    previous_step: SubjectStep,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StepCommitPredecessor {
    schema_version: u32,
    kind: String,
    head: SubjectBranchHead,
    previous_step: SubjectStep,
}

fn step_commit_predecessor(
    store: &Store, reference: &ObjectRef, envelope: &AdmissionEnvelope, admission: &CommitAdmission,
) -> Result<StepCommitPredecessor> {
    ensure!(envelope.predecessor_ref == *reference
        && reference.codec.name == "store-control-step-commit-predecessor"
        && reference.codec.major == 1 && reference.media_type == "application/json"
        && reference.store_namespace == "commit-authority",
        "invalid S1 predecessor binding");
    let bytes = store.cas.read_object(&reference.digest)?;
    ensure!(bytes.len() as u64 == reference.bytes && Digest::blake3(&bytes) == reference.digest,
        "S1 predecessor differs from its identity");
    let predecessor: StepCommitPredecessor = serde_json::from_slice(&bytes)?;
    ensure!(predecessor.schema_version == 1
        && predecessor.kind == "store.control_step_commit_predecessor"
        && serde_json::to_value(&predecessor.head)? == serde_json::to_value(&envelope.head)?
        && envelope.expected_steps.len() == 1
        && serde_json::to_value(&predecessor.previous_step)? == serde_json::to_value(&envelope.expected_steps[0])?,
        "S1 predecessor disagrees with its envelope");
    ensure!(predecessor.head.agent_id == admission.subject_id
        && predecessor.head.branch_id == admission.branch_id
        && predecessor.head.controller_epoch == admission.controller_epoch
        && predecessor.head.software_generation == admission.software_generation
        && admission.expected_parent.is_none_or(|parent| parent == predecessor.head.committed_at)
        && admission.expected_head_revision.is_none_or(|revision| revision == predecessor.head.record_revision),
        "S1 predecessor does not bind the original ordered action");
    Ok(predecessor)
}

fn request_dispatch_predecessor(
    store: &Store, reference: &ObjectRef, envelope: &AdmissionEnvelope,
) -> Result<RequestDispatchPredecessor> {
    ensure!(envelope.predecessor_ref == *reference
        && reference.codec.name == "store-control-request-dispatch-predecessor"
        && reference.codec.major == 1 && reference.media_type == "application/json"
        && reference.store_namespace == "commit-authority",
        "invalid request dispatch predecessor binding");
    let bytes = store.cas.read_object(&reference.digest)?;
    ensure!(bytes.len() as u64 == reference.bytes && Digest::blake3(&bytes) == reference.digest,
        "request dispatch predecessor differs from its identity");
    let predecessor: RequestDispatchPredecessor = serde_json::from_slice(&bytes)?;
    ensure!(predecessor.schema_version == 1
        && predecessor.kind == "store.control_request_dispatch_predecessor"
        && serde_json::to_value(&predecessor.head)? == serde_json::to_value(&envelope.head)?,
        "request dispatch predecessor disagrees with its envelope");
    Ok(predecessor)
}

fn request_arming_predecessor(
    store: &Store, reference: &ObjectRef, envelope: &AdmissionEnvelope,
) -> Result<RequestArmingPredecessor> {
    ensure!(envelope.predecessor_ref == *reference
        && reference.codec.name == "store-control-request-arming-predecessor"
        && reference.codec.major == 1 && reference.media_type == "application/json"
        && reference.store_namespace == "commit-authority",
        "invalid request arming predecessor binding");
    let bytes = store.cas.read_object(&reference.digest)?;
    ensure!(bytes.len() as u64 == reference.bytes && Digest::blake3(&bytes) == reference.digest,
        "request arming predecessor differs from its identity");
    let predecessor: RequestArmingPredecessor = serde_json::from_slice(&bytes)?;
    ensure!(predecessor.schema_version == 1
        && predecessor.kind == "store.control_request_arming_predecessor"
        && serde_json::to_value(&predecessor.head)? == serde_json::to_value(&envelope.head)?,
        "request arming predecessor disagrees with its envelope");
    Ok(predecessor)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ControlRecoveryOutcome {
    Applied,
    RecoveredOriginal,
    RecoveredCanonical,
    ReconciliationRequired,
}

/// Startup must resolve these before it activates fresh branch consumers.
/// A missing grant is explicitly a local preparation, never quorum evidence.
#[derive(Debug, Clone)]
pub struct PreparedStepDebt {
    pub action_id: EntityId,
    pub grant_id: Option<String>,
}

#[derive(Debug, Default)]
pub struct PreparedStepRecovery {
    pub applied: usize,
    /// Plans the ordered log can no longer choose. Their preparation is gone,
    /// so the owning task plans again from its current records.
    pub superseded: usize,
    pub unresolved: Vec<PreparedStepDebt>,
}

fn reconciliation_event_id(grant: &CommitAuthorityGrant) -> EntityId {
    EntityId::derived("control-reconciliation-v1", grant.grant_id.as_bytes())
}

/// Whether this exact chosen grant already has its durable debt. A different
/// grant or admission under the same identity is a conflict, never absence.
fn reconciliation_retained(conn: &rusqlite::Connection, grant: &CommitAuthorityGrant) -> Result<bool> {
    let event_id = reconciliation_event_id(grant);
    let old: Option<(String, String, String, String)> = conn.query_row(
        "SELECT agent_id,kind,source,data FROM inbox_events WHERE event_id=?1",
        [event_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional()?;
    let Some((agent, kind, source, data)) = old else { return Ok(false) };
    let event: InboxEvent = serde_json::from_str(&data)?;
    let original: CommitAuthorityGrant = serde_json::from_value(event.payload["grant"].clone())?;
    ensure!(agent == grant.admission.subject_id.to_string() && kind == "system_event"
        && source == CONTROL_RECONCILIATION_SOURCE && event.source == source
        && event.kind == InboxEventKind::SystemEvent && event.event_id == event_id
        && event.payload["kind"] == "authority.reconciliation_required"
        && original.grant_id == grant.grant_id && original.admission == grant.admission && original.proof == grant.proof,
        "chosen action reconciliation identity conflicts with its retained fact");
    Ok(true)
}

impl Store {
    /// 只选择封存的首次领取。实际应用时仍须核对完整信封、前驱和本地出生记录。
    pub(crate) fn chosen_claim_reference(&self, admission: &CommitAdmission) -> Result<Option<ObjectRef>, ShenkoError> {
        let bytes = self.cas.read_object(&admission.payload_ref.digest)?;
        let envelope: AdmissionEnvelope = serde_json::from_slice(&bytes)?;
        if matches!(envelope.replay_action(), Some(ReplayAction::NativeClaim))
            && let Some(reference) = envelope.action.get("transition_ref")
        {
            return Ok(Some(ObjectRef::deserialize(reference)?));
        }
        Ok(None)
    }

    fn control_recovery_predecessor_evidence(
        &self, envelope: &AdmissionEnvelope, admission: &CommitAdmission,
    ) -> Result<ControlPredecessorEvidence> {
        // The request transitions are admitted with the complete control
        // predecessor; only a predecessor sealed in its own typed codec takes
        // the typed reader, and every other action keeps the full snapshot.
        if envelope.action["kind"] == "subject.request_dispatch"
            && envelope.predecessor_ref.codec.name == "store-control-request-dispatch-predecessor"
        {
            let predecessor = request_dispatch_predecessor(self, &envelope.predecessor_ref, envelope)?;
            let attempt: crate::SubjectRequestAttempt = serde_json::from_value(
                envelope.action["attempt"].clone())?;
            ensure!(attempt.state == crate::subject_request::SubjectRequestState::Armed
                && predecessor.previous_step.step_id == attempt.step_id
                && predecessor.previous_step.active_request_id == Some(attempt.request_id),
                "request dispatch predecessor differs from its admitted attempt");
            ensure!(predecessor.head.agent_id == admission.subject_id
                && predecessor.head.branch_id == admission.branch_id
                && predecessor.head.controller_epoch == admission.controller_epoch
                && predecessor.head.software_generation == admission.software_generation
                && admission.expected_parent.is_none_or(|parent| parent == predecessor.head.committed_at)
                && admission.expected_head_revision.is_none_or(|revision| revision == predecessor.head.record_revision),
                "request dispatch predecessor does not bind the original ordered action");
            Ok(ControlPredecessorEvidence {
                fingerprint: Digest::blake3(serde_json::to_vec(&predecessor)?.as_slice()),
                source_ledger_id: envelope.source_ledger_id,
                original_source: envelope.source_ledger_id == self.ledger.ledger_id(),
                original_head: predecessor.head,
            })
        } else if envelope.action["kind"] == "subject.request_arm"
            && envelope.predecessor_ref.codec.name == "store-control-request-arming-predecessor"
        {
            let predecessor = request_arming_predecessor(self, &envelope.predecessor_ref, envelope)?;
            let previous: SubjectStep = serde_json::from_value(
                envelope.action["expected_revision_previous"].clone())?;
            ensure!(serde_json::to_value(&predecessor.previous_step)? == serde_json::to_value(&previous)?,
                "request arming predecessor differs from its admitted prior step");
            ensure!(predecessor.head.agent_id == admission.subject_id
                && predecessor.head.branch_id == admission.branch_id
                && predecessor.head.controller_epoch == admission.controller_epoch
                && predecessor.head.software_generation == admission.software_generation
                && admission.expected_parent.is_none_or(|parent| parent == predecessor.head.committed_at)
                && admission.expected_head_revision.is_none_or(|revision| revision == predecessor.head.record_revision),
                "request arming predecessor does not bind the original ordered action");
            Ok(ControlPredecessorEvidence {
                fingerprint: Digest::blake3(serde_json::to_vec(&predecessor)?.as_slice()),
                source_ledger_id: envelope.source_ledger_id,
                original_source: envelope.source_ledger_id == self.ledger.ledger_id(),
                original_head: predecessor.head,
            })
        } else if envelope.action["kind"] == "subject.step_commit"
            && envelope.predecessor_ref.codec.name == "store-control-step-commit-predecessor"
        {
            let predecessor = step_commit_predecessor(self, &envelope.predecessor_ref, envelope, admission)?;
            Ok(ControlPredecessorEvidence {
                fingerprint: Digest::blake3(serde_json::to_vec(&predecessor)?.as_slice()),
                source_ledger_id: envelope.source_ledger_id,
                original_source: envelope.source_ledger_id == self.ledger.ledger_id(),
                original_head: predecessor.head,
            })
        } else {
            // A scoped predecessor proves this action's own read scope, and
            // the sealed envelope names the typed rows that scope was frozen
            // from: the same task and creator dependencies the writer used.
            Ok(self.inspect_control_predecessor_for_recovery(
                &envelope.predecessor_ref, admission,
                &envelope.expected_tasks, &envelope.expected_steps,
            )?)
        }
    }

    pub(crate) fn retain_prepared_step_debt(
        &self, admission: &CommitAdmission, grant: Option<&CommitAuthorityGrant>, reason: &str,
    ) -> Result<()> {
        let envelope: AdmissionEnvelope = serde_json::from_slice(&self.cas.read_object(&admission.payload_ref.digest)?)?;
        let evidence = self.control_recovery_predecessor_evidence(&envelope, admission)?;
        if let Some(grant) = grant {
            ensure!(&grant.admission == admission, "prepared recovery grant changed");
            return self.retain_control_reconciliation(grant, &envelope, &evidence.fingerprint);
        }
        let event_id = EntityId::derived("control-preparation-reconciliation-v1", admission.action_id.to_string().as_bytes());
        self.ledger.with_mutation(|| -> Result<()> {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if admission_materialized(&tx, admission)? { return Ok(()); }
            let old: Option<(String, String, String, String)> = tx.query_row(
                "SELECT agent_id,kind,source,data FROM inbox_events WHERE event_id=?1",
                [event_id.to_string()], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
            ).optional()?;
            if let Some((agent, kind, source, data)) = old {
                let event: InboxEvent = serde_json::from_str(&data)?;
                ensure!(agent == admission.subject_id.to_string() && kind == "system_event"
                    && source == CONTROL_RECONCILIATION_SOURCE && event.source == source
                    && event.event_id == event_id && event.kind == InboxEventKind::SystemEvent
                    && event.payload["kind"] == "authority.prepared_transition_blocked"
                    && event.payload["admission"] == serde_json::to_value(admission)?,
                    "prepared action debt conflicts with retained source fact");
                return Ok(());
            }
            let commit = CommitRef::new(self.ledger.ledger_id(), self.ledger.allocate_seq(&tx)?);
            let event = InboxEvent { event_id, kind: InboxEventKind::SystemEvent,
                source: CONTROL_RECONCILIATION_SOURCE.into(), created_at: chrono::Utc::now(),
                payload: serde_json::json!({"kind":"authority.prepared_transition_blocked", "reason":reason,
                    "admission":admission, "original_branch":admission.branch_id,
                    "payload_ref":admission.payload_ref, "predecessor_ref":envelope.predecessor_ref,
                    "predecessor_fingerprint":evidence.fingerprint, "source_ledger_id":envelope.source_ledger_id,
                    "chosen_grant":null, "recorded_at":commit}),
            };
            tx.execute("INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data) VALUES(?1,?2,'system_event',?3,0,?4)",
                params![event_id.to_string(),admission.subject_id.to_string(),CONTROL_RECONCILIATION_SOURCE,serde_json::to_string(&event)?])?;
            self.record_subject_commit(&tx,commit,1)?;
            tx.commit()?;
            Ok(())
        }, |error| error.is::<rusqlite::Error>()
            || error.downcast_ref::<ShenkoError>().is_some_and(|error| matches!(error, ShenkoError::Storage(_))))
    }

    /// Exact facts win before current authority checks, including after a
    /// newer branch or epoch has replaced the source runtime.
    pub fn control_admission_applied(&self, admission: &CommitAdmission) -> Result<bool, ShenkoError> {
        admission_applied(&self.ledger.conn.lock(), admission)
    }

    /// Imported source facts describe that source's commit, not a local
    /// canonical materialization. Ordinary cognition does not supply that
    /// stronger guarantee.
    pub fn control_admission_applied_here(&self, admission: &CommitAdmission) -> Result<bool, ShenkoError> {
        admission_materialized(&self.ledger.conn.lock(), admission)
    }

    /// The outcome no closure, verification or retry can change: an exact
    /// local materialization, or the retained debt of a chosen action whose
    /// branch this Store no longer runs. Startup asks this before reading the
    /// admission's object closure, which can span the subject's whole state.
    /// A debt on the live branch stays open: canonical recovery may still win.
    pub fn settled_control_recovery(&self, grant: &CommitAuthorityGrant) -> Result<Option<ControlRecoveryOutcome>> {
        if self.control_admission_applied_here(&grant.admission)? { return Ok(Some(ControlRecoveryOutcome::Applied)); }
        if self.load_subject(grant.admission.subject_id)?.0.branch_id == grant.admission.branch_id { return Ok(None); }
        let retained = self.control_reconciliation_retained(grant)?;
        Ok(retained.then_some(ControlRecoveryOutcome::ReconciliationRequired))
    }

    /// 精确债务是 follower 已保留原事实的证据，在当前分支上仍须由当选者复核。
    pub fn control_reconciliation_retained(&self, grant: &CommitAuthorityGrant) -> Result<bool> {
        reconciliation_retained(&self.ledger.conn.lock(), grant)
    }

    /// The last control entry up to which every chosen action has its final
    /// outcome here, with that entry's identity in the Node's log.
    pub fn control_recovery_progress(&self) -> Result<Option<(u64, String)>> {
        let row: Option<(i64, String)> = self.ledger.conn.lock().query_row(
            "SELECT through_index,grant_id FROM control_recovery_progress WHERE singleton=1", [],
            |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
        row.map(|(index, grant)| Ok((u64::try_from(index)?, grant))).transpose()
    }

    /// Final outcomes never change, so the next start continues after them.
    pub fn record_control_recovery_progress(&self, through_index: u64, grant_id: &str) -> Result<()> {
        let index = i64::try_from(through_index)?;
        self.ledger.with_mutation(|| -> Result<()> {
            self.ledger.conn.lock().execute("INSERT INTO control_recovery_progress(singleton,through_index,grant_id)
                VALUES(1,?1,?2) ON CONFLICT(singleton) DO UPDATE SET through_index=excluded.through_index,
                grant_id=excluded.grant_id", params![index, grant_id])?;
            Ok(())
        }, local_storage_failure)
    }

    /// The Node could not supply this admission's closure. A historical-branch
    /// action keeps its single outcome as retained debt with that error; any
    /// other action, and a local storage failure, returns the error.
    pub fn retain_unreadable_control_admission(
        &self, grant: &CommitAuthorityGrant, error: anyhow::Error,
    ) -> Result<ControlRecoveryOutcome> {
        let historical = self.load_subject(grant.admission.subject_id)?.0.branch_id != grant.admission.branch_id;
        self.retain_unverifiable_admission(grant, historical, None, error)
    }

    /// A historical action whose evidence cannot be verified still has only
    /// one outcome. Retain that debt with the actual error, so later starts
    /// skip it instead of failing on it every time. Local storage failures,
    /// and every failure on the live branch, stay failures.
    fn retain_unverifiable_admission(
        &self, grant: &CommitAuthorityGrant, historical: bool, envelope: Option<&AdmissionEnvelope>, error: anyhow::Error,
    ) -> Result<ControlRecoveryOutcome> {
        if !historical || local_storage_failure(&error) { return Err(error); }
        self.retain_reconciliation_debt(grant, envelope, None,
            "historical admission evidence unverifiable", Some(format!("{error:#}")))?;
        Ok(ControlRecoveryOutcome::ReconciliationRequired)
    }

    pub fn recover_control_admission(
        &self, grant: &CommitAuthorityGrant, objects: &[CommitAdmissionObject], try_original: bool,
    ) -> Result<ControlRecoveryOutcome> {
        if let Some(outcome) = self.settled_control_recovery(grant)? { return Ok(outcome); }
        // Learned log entries also retain historical branches. They are
        // evidence, not requests to acquire authority for the live branch,
        // and their only outcome is retained debt.
        let historical = self.load_subject(grant.admission.subject_id)?.0.branch_id != grant.admission.branch_id;
        let mut envelope: Option<AdmissionEnvelope> = None;
        let checked = (|| -> Result<_> {
            // Acceptor-retained bytes are checked again at the receiving CAS.
            // They are immutable evidence, never imported control rows.
            for object in objects {
                ensure!(object.bytes.len() as u64 == object.reference.bytes
                    && Digest::blake3(&object.bytes) == object.reference.digest,
                    "chosen control object does not match its declared identity");
                self.cas.seal_object(&object.bytes, &object.reference.media_type,
                    &object.reference.store_namespace, &object.reference.codec.name, object.reference.codec.major)?;
            }
            self.verify_admission_objects(&grant.admission.payload_ref)?;
            let bytes = self.cas.read_object(&grant.admission.payload_ref.digest)?;
            let read: &AdmissionEnvelope = envelope.insert(serde_json::from_slice(&bytes)?);
            read.validate_identity(&grant.admission)?;
            // A narrowed predecessor (frozen S1, request arming/dispatch) is
            // verified by its own action-specific reader here too: this closure
            // is the first validation after a crash, and the generic reader
            // refuses those codecs, which would turn a recoverable chosen S1
            // into reconciliation debt.
            let evidence = self.control_recovery_predecessor_evidence(read, &grant.admission)?;
            ensure!(evidence.source_ledger_id == read.source_ledger_id
                && serde_json::to_value(&evidence.original_head)? == serde_json::to_value(&read.head)?,
                "chosen control predecessor disagrees with its source envelope");
            Ok(evidence)
        })();
        let evidence = match checked {
            Ok(evidence) => evidence,
            Err(error) => return self.retain_unverifiable_admission(grant, historical, envelope.as_ref(), error),
        };
        let envelope = envelope.context("verified control admission has no envelope")?;
        // The real Node provider correctly refuses a reservation for a
        // historical branch; keep the original debt instead of turning that
        // refusal into startup loss.
        if historical {
            self.retain_control_reconciliation(grant, &envelope, &evidence.fingerprint)?;
            return Ok(ControlRecoveryOutcome::ReconciliationRequired);
        }
        let replay = envelope.replay_action();
        if let Some(action) = &replay
            && let Some(reference) = envelope.action.get("transition_ref")
        {
            let reference = ObjectRef::deserialize(reference)?;
            let outcome = match action {
                ReplayAction::NativeClaim => self.recover_claim_transition(grant, &reference).map(|_| ()),
                ReplayAction::NativeArm => self.recover_arm_transition(grant, &reference).map(|_| ()),
                ReplayAction::NativeDispatch => self.recover_dispatch_transition(grant, &reference).map(|_| ()),
                ReplayAction::NativeCompletion => self.recover_native_transition(grant, &reference).map(|_| ()),
                ReplayAction::StepCommit => {
                    let step = SubjectStep::deserialize(&envelope.action["step"])?;
                    let expected_head = SubjectBranchHead::deserialize(&envelope.action["expected_head"])?;
                    let next = EntityId::deserialize(&envelope.action["next_step_id"])?;
                    ensure!(serde_json::to_value(&expected_head)? == serde_json::to_value(&envelope.head)?,
                        "canonical S1 head differs from its admitted envelope");
                    self.recover_step_transition(grant, &reference, &step, &expected_head, next).map(|_| ())
                }
            };
            match outcome {
                Ok(()) => return Ok(ControlRecoveryOutcome::RecoveredCanonical),
                Err(ShenkoError::Conflict(_) | ShenkoError::NotFound(_) | ShenkoError::ResnapshotRequired { .. }) => {}
                Err(error) => return Err(error.into()),
            }
            self.retain_control_reconciliation(grant, &envelope, &evidence.fingerprint)?;
            return Ok(ControlRecoveryOutcome::ReconciliationRequired);
        }
        let current = self.load_subject(grant.admission.subject_id)?.0;
        let compatible = evidence.original_source && !self.control_admission_applied(&grant.admission)?
            && serde_json::to_value(&current)? == serde_json::to_value(&envelope.head)?;
        if try_original && compatible && matches!(replay, Some(ReplayAction::StepCommit)) {
            let step: SubjectStep = serde_json::from_value(envelope.action["step"].clone())?;
            let expected_head: SubjectBranchHead = serde_json::from_value(envelope.action["expected_head"].clone())?;
            let next_step_id: EntityId = serde_json::from_value(envelope.action["next_step_id"].clone())?;
            ensure!(serde_json::to_value(&expected_head)? == serde_json::to_value(&envelope.head)?,
                "chosen S1 original head was replaced inside its action");
            let reservation = self.reserve_recovered_admission(grant.clone(),
                envelope.expected_tasks.clone(), envelope.expected_steps.clone())?;
            let outcome = reservation.with_mutation(&self.ledger,
                || self.try_commit_step_and_advance_head(&step, &expected_head, next_step_id, &reservation),
                |error| matches!(error, ShenkoError::Storage(_)),
            );
            match outcome {
                Ok(_) => return Ok(ControlRecoveryOutcome::RecoveredOriginal),
                Err(ShenkoError::Conflict(_) | ShenkoError::NotFound(_) | ShenkoError::ResnapshotRequired { .. }) => {}
                Err(error) => return Err(error.into()),
            }
        }
        self.retain_control_reconciliation(grant, &envelope, &evidence.fingerprint)?;
        Ok(ControlRecoveryOutcome::ReconciliationRequired)
    }

    /// Resolve an unapplied action kind that has no canonical replay path
    /// from its small admission envelope alone. Reading and verifying a
    /// legacy whole-snapshot predecessor closure cannot change the outcome:
    /// the action always becomes retained reconciliation debt. Returning
    /// `None` leaves recoverable action kinds to the full recovery path.
    pub fn reconcile_unreplayable_control_admission(
        &self, grant: &CommitAuthorityGrant, load_root: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<Option<ControlRecoveryOutcome>> {
        if let Some(outcome) = self.settled_control_recovery(grant)? {
            return Ok(Some(outcome));
        }
        // 仅当接收端 CAS 已持有根对象时才能走快速路径；空 CAS 接收端需退回完整路径
        // 从 Node 封存归档所需的闭包对象，避免导出认知归档时命中 missing_object。
        if !self.cas.object_exists(&grant.admission.payload_ref.digest) {
            return Ok(None);
        }
        // 由调用方核验排序日志的根对象，避免本地 CAS 副本掩盖日志证据损坏。
        let envelope = AdmissionEnvelope::verified(&load_root()?, &grant.admission)?;
        // 所有可重放动作种类（含无冻结结果的 native.claim）都走完整路径核验前驱。
        if envelope.replay_action().is_some() {
            return Ok(None);
        }
        if !self.cas.object_exists(&envelope.predecessor_ref.digest) {
            return Ok(None);
        }
        self.retain_reconciliation_debt(grant, Some(&envelope), None,
            "selected-plan recovery unavailable",
            Some("full predecessor closure not read: no applicable replay path".into()))?;
        Ok(Some(ControlRecoveryOutcome::ReconciliationRequired))
    }

    /// Finish a chosen action on the ledger that planned it, for the kinds that
    /// read nothing beyond the rows their commit compares with the live ones.
    /// None of them has an effect outside this Store: the process that chose the
    /// action stopped before it could go on, so the rows are those of a process
    /// that stopped just after the commit.
    ///
    /// `false` leaves the action to the other recovery paths: it is of another
    /// kind, its evidence is not readable here, or it no longer fits. A failed
    /// write or a refused authority is an error, so that a later start tries
    /// again instead of giving up the branch.
    pub fn finish_chosen_action(
        &self, grant: &CommitAuthorityGrant, load_root: impl FnOnce() -> Result<Vec<u8>>,
    ) -> Result<bool> {
        let Ok(envelope) = load_root().and_then(|bytes| AdmissionEnvelope::verified(&bytes, &grant.admission)) else {
            return Ok(false);
        };
        if envelope.source_ledger_id != self.ledger.ledger_id() || !self.cas.object_exists(&envelope.predecessor_ref.digest) {
            return Ok(false);
        }
        let Some(action) = ChosenAction::read(&envelope.action) else { return Ok(false) };
        let reservation = self.reserve_recovered_admission(grant.clone(),
            envelope.expected_tasks.clone(), envelope.expected_steps.clone())?;
        let finished = reservation.with_mutation(&self.ledger, || match &action {
            // The subject settles the armed request as never sent.
            ChosenAction::RequestArm(arm) => {
                self.try_upsert_step(&arm.step, &arm.expected_head, arm.expected_revision, arm.claim_send,
                    Some(&arm.attempt), &reservation)?;
                Ok(true)
            }
            // Recovery of running tasks puts the claimed one back in the queue.
            ChosenAction::NativeClaim { task_id, implementation, settlement_only } =>
                Ok(self.apply_native_claim(*task_id, implementation, *settlement_only, &reservation)?.is_some()),
            ChosenAction::TaskRecovery { snapshot } => {
                self.apply_native_recovery(snapshot, &reservation)?;
                Ok(true)
            }
        }, local_storage_failure);
        match finished {
            Err(error) if !local_storage_failure(&error) && error.downcast_ref::<ShenkoError>().is_none_or(|error|
                matches!(error, ShenkoError::Conflict(_) | ShenkoError::NotFound(_) | ShenkoError::ResnapshotRequired { .. })) => {
                tracing::warn!(grant_id = %grant.grant_id, ?error, "chosen action no longer fits its ledger");
                Ok(false)
            }
            finished => finished,
        }
    }

    fn retain_control_reconciliation(
        &self, grant: &CommitAuthorityGrant, envelope: &AdmissionEnvelope, predecessor_fingerprint: &Digest,
    ) -> Result<()> {
        self.retain_reconciliation_debt(grant, Some(envelope), Some(predecessor_fingerprint),
            "selected-plan recovery unavailable", None)
    }

    /// One durable `authority.reconciliation_required` debt per chosen grant.
    /// Evidence that could not be read or verified is null, and
    /// `evidence_error` carries why.
    fn retain_reconciliation_debt(
        &self, grant: &CommitAuthorityGrant, envelope: Option<&AdmissionEnvelope>,
        predecessor_fingerprint: Option<&Digest>, reason: &str, evidence_error: Option<String>,
    ) -> Result<()> {
        let event_id = reconciliation_event_id(grant);
        self.ledger.with_mutation(|| -> Result<()> {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            if admission_materialized(&tx, &grant.admission)? || reconciliation_retained(&tx, grant)? {
                return Ok(());
            }
            let original_effect_observation = if let Some(operation_id) = grant.admission.operation_id {
                let data: Option<String> = tx.query_row("SELECT data FROM operations WHERE operation_id=?1",
                    [operation_id.to_string()], |row| row.get(0)).optional()?;
                data.map(|data| -> Result<serde_json::Value> {
                    let operation: shenko_types::operation::OperationRecord = serde_json::from_str(&data)?;
                    Ok(serde_json::json!({"operation_id":operation.operation_id,
                        "effect_status": operation.effect_status,
                        "outcome": operation.outcome, "record_revision": operation.record_revision,
                        "needs_effect_reconciliation": operation.effect_status == EffectStatus::Unknown}))
                }).transpose()?
            } else if let Some(attempt_id) = grant.admission.attempt_id {
                let data: Option<String> = tx.query_row("SELECT data FROM subject_request_attempts WHERE attempt_id=?1",
                    [attempt_id.to_string()], |row| row.get(0)).optional()?;
                data.map(|data| -> Result<serde_json::Value> {
                    let attempt: crate::SubjectRequestAttempt = serde_json::from_str(&data)?;
                    Ok(serde_json::json!({"request_id":attempt.request_id,"attempt_id":attempt.attempt_id,
                        "state":attempt.state,"terminal":attempt.terminal,"resolved_terminal":attempt.resolved_terminal}))
                }).transpose()?
            } else { None };
            let commit = CommitRef::new(self.ledger.ledger_id(), self.ledger.allocate_seq(&tx)?);
            let event = InboxEvent { event_id, kind: InboxEventKind::SystemEvent,
                source: CONTROL_RECONCILIATION_SOURCE.into(), created_at: chrono::Utc::now(),
                payload: serde_json::json!({"kind":"authority.reconciliation_required",
                    "reason":reason, "evidence_error":evidence_error,
                    "grant_id":grant.grant_id, "grant":grant, "original_branch":grant.admission.branch_id,
                    "payload_ref":grant.admission.payload_ref,
                    "predecessor_ref":envelope.map(|envelope| &envelope.predecessor_ref),
                    "predecessor_fingerprint":predecessor_fingerprint,
                    "source_ledger_id":envelope.map(|envelope| envelope.source_ledger_id),
                    "action_kind":envelope.map(|envelope| &envelope.action["kind"]),
                    "operation_id":grant.admission.operation_id, "attempt_id":grant.admission.attempt_id,
                    "original_effect_observation":original_effect_observation,
                    "recorded_at":commit}),
            };
            tx.execute("INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data)
                VALUES(?1,?2,'system_event',?3,0,?4)", params![event_id.to_string(),
                    grant.admission.subject_id.to_string(), CONTROL_RECONCILIATION_SOURCE, serde_json::to_string(&event)?])?;
            self.record_subject_commit(&tx, commit, 1)?;
            tx.commit()?;
            Ok(())
        }, |error| error.is::<rusqlite::Error>())
    }

    /// Durable debts stay visible after their ordinary inbox notification is
    /// consumed. A later exact applied marker closes only that chosen action.
    pub fn pending_control_reconciliations(&self, agent_id: EntityId) -> Result<Vec<InboxEvent>> {
        let rows: Vec<(String, String)> = {
            let conn = self.ledger.conn.lock();
            // Literal terms: only they select the index of the retained debts.
            let mut statement = conn.prepare(&format!("SELECT event_id,data FROM inbox_events INDEXED BY inbox_reconciliations
                WHERE agent_id=?1 AND kind='system_event' AND source='{CONTROL_RECONCILIATION_SOURCE}' ORDER BY rowid"))?;
            statement.query_map(params![agent_id.to_string()],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut debts = Vec::new();
        for (id, data) in rows {
            let event: InboxEvent = serde_json::from_str(&data)?;
            ensure!(event.event_id.to_string() == id && event.kind == InboxEventKind::SystemEvent
                && event.source == CONTROL_RECONCILIATION_SOURCE,
                "control reconciliation event identity mismatch");
            let admission = reconciling_admission(&event)?;
            // Each materialization lookup may be a cold index read on a large
            // store; release the writer connection between rows so recovery
            // and live readers are not blocked for the whole scan.
            let materialized = {
                let conn = self.ledger.conn.lock();
                admission_materialized(&conn, &admission)?
            };
            if !materialized { debts.push(event); }
        }
        Ok(debts)
    }

    /// The decision positions which this subject's retained debts still hold.
    /// No other action can take one before its original is reconciled.
    pub(crate) fn reconciling_positions(&self, agent_id: EntityId) -> Result<std::collections::HashSet<String>> {
        let mut held = std::collections::HashSet::new();
        for event in self.pending_control_reconciliations(agent_id)? {
            let admission = reconciling_admission(&event)?;
            held.insert(admission.conflict_key);
            held.extend(admission.conflict_aliases);
        }
        Ok(held)
    }
}

fn reconciling_admission(event: &InboxEvent) -> Result<CommitAdmission> {
    match event.payload["kind"].as_str() {
        Some("authority.reconciliation_required") => {
            let grant: CommitAuthorityGrant = serde_json::from_value(event.payload.get("grant")
                .cloned().context("control reconciliation grant missing")?)?;
            Ok(grant.admission)
        },
        Some("authority.prepared_transition_blocked") => Ok(serde_json::from_value(event.payload["admission"].clone())?),
        _ => anyhow::bail!("unknown control reconciliation kind"),
    }
}
