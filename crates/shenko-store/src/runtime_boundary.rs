//! A durable subject-only pause boundary.
//!
//! This is not an activation selector: it neither selects a copied store nor
//! fences independent stores, ingress, or previously admitted operations.
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shenko_types::{
    commit::CommitRef,
    error::ShenkoError,
    ids::{ControllerEpoch, EntityId, RecordRevision, RuntimeGeneration},
    subject::{SubjectBranchHead, SubjectMode, SubjectStep, SubjectStepState},
};

use crate::{Store, store::{checked_head, checked_head_mode, read_step, storage_error}};

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS subject_quiesce_requests (
    request_id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    state TEXT NOT NULL,
    data TEXT NOT NULL,
    updated_commit_seq INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS subject_quiesce_one_open
    ON subject_quiesce_requests(agent_id) WHERE state IN ('requested','paused');
"#;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubjectQuiesceState {
    Requested,
    Paused,
    Cancelled,
    Resumed,
}

impl SubjectQuiesceState {
    fn name(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Paused => "paused",
            Self::Cancelled => "cancelled",
            Self::Resumed => "resumed",
        }
    }
}

/// The boundary commit orders facts in this one ledger, but is not a final
/// migration watermark: other writers and admitted operations may continue.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubjectQuiesce {
    pub request_id: EntityId,
    pub agent_id: EntityId,
    pub generation: RuntimeGeneration,
    pub epoch: ControllerEpoch,
    pub state: SubjectQuiesceState,
    pub requested_at: CommitRef,
    pub boundary_at: Option<CommitRef>,
    pub closed_at: Option<CommitRef>,
}

impl Store {
    /// Inspect the subject at a clean pause in this copy. The local pause
    /// receipt and its successor are checked in the same snapshot. Selection
    /// and writer authority still belong to the installation's other gates.
    pub fn inspect_paused_subject(&self) -> Result<Option<(SubjectBranchHead, SubjectStep)>, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction().map_err(storage_error)?;
        let agent = {
            let mut query = tx.prepare("SELECT agent_id FROM subject_quiesce_requests WHERE state='paused' LIMIT 2")
                .map_err(storage_error)?;
            let mut rows = query.query([]).map_err(storage_error)?;
            let Some(first) = rows.next().map_err(storage_error)? else { return Ok(None); };
            let agent: String = first.get(0).map_err(storage_error)?;
            if rows.next().map_err(storage_error)?.is_some() {
                return Err(ShenkoError::conflict("the copy has more than one paused subject"));
            }
            agent.parse::<EntityId>().map_err(storage_error)?
        };
        let (head, step) = crate::store::read_subject(&tx, agent)?;
        if head.mode != SubjectMode::Paused || step.state != SubjectStepState::Planned
            || step.input_plan_ref.is_some() || step.active_request_id.is_some() || step.active_attempt_id.is_some()
        {
            return Err(ShenkoError::conflict("the copied pause has no clean planned successor"));
        }
        tx.commit().map_err(storage_error)?;
        Ok(Some((head, step)))
    }

    /// Stable request IDs make an uncertain commit queryable on reopen. This
    /// does not claim that a candidate is ready or stop an in-flight step.
    pub fn request_subject_quiesce(
        &self,
        agent_id: EntityId,
        request_id: EntityId,
    ) -> Result<SubjectQuiesce, ShenkoError> {
        let publication = crate::StorePublication::acquire(self.cas.base().to_owned()).map_err(storage_error)?;
        self.request_subject_quiesce_under(agent_id, request_id, &publication, None)
    }

    pub fn request_subject_quiesce_under(&self, agent_id: EntityId, request_id: EntityId,
        publication: &crate::StorePublication,
        permit: Option<&shenko_types::installation::InstallationPermit>) -> Result<SubjectQuiesce, ShenkoError> {
        let custody = publication.retain_cas(&self.cas).map_err(storage_error)?;
        self.ledger.with_owned_installation_mutation(custody.as_ref(), permit, true, || {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(storage_error)?;
            if let Some(old) = read_request(&tx, request_id)? {
                if old.agent_id != agent_id {
                    return Err(ShenkoError::conflict("quiesce request identity already belongs to another subject"));
                }
                return Ok(old);
            }
            let head = read_head(&tx, agent_id)?;
            let head = checked_head(&tx, &head)?;
            if open_request(&tx, agent_id)?.is_some() {
                return Err(ShenkoError::conflict("subject already has an open quiesce request"));
            }
            let seq = self.ledger.allocate_seq(&tx)?;
            let commit = CommitRef::new(self.ledger.ledger_id(), seq);
            let record = SubjectQuiesce {
                request_id, agent_id, generation: head.software_generation,
                epoch: head.controller_epoch, state: SubjectQuiesceState::Requested,
                requested_at: commit, boundary_at: None, closed_at: None,
            };
            tx.execute(
                "INSERT INTO subject_quiesce_requests(request_id,agent_id,state,data,updated_commit_seq) VALUES(?1,?2,?3,?4,?5)",
                params![request_id.to_string(), agent_id.to_string(), record.state.name(), serde_json::to_string(&record)?, seq.0 as i64],
            ).map_err(storage_error)?;
            log_commit(&tx, self, commit, 1)?;
            tx.commit().map_err(storage_error)?;
            Ok(record)
        }, |e| matches!(e, ShenkoError::Storage(_)))
    }

    pub fn subject_quiesce(&self, request_id: EntityId) -> Result<Option<SubjectQuiesce>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        read_request(&conn, request_id)
    }

    /// Startup has no consumers yet. Publish its stable request and the clean
    /// paused boundary in one SQLite transaction, so a crash cannot leave an unbound
    /// `requested` record between requesting and accepting the pause.
    ///
    /// This uses the ordinary subject-only quiesce record. It neither stops
    /// previously admitted operations nor skips an unresolved subject step.
    pub fn pause_subject_at_start(
        &self,
        agent_id: EntityId,
        request_id: EntityId,
    ) -> Result<SubjectQuiesce, ShenkoError> {
        let authority = self.reserve_authority()?;
        authority.with_mutation(&self.ledger, || {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(storage_error)?;
            authority.check(&tx, self.capabilities.incarnation, Some(agent_id))?;
            let mut head = read_head(&tx, agent_id)?;
            head = checked_head_mode(&tx, &head, false)?;
            let step = read_step(&tx, &head.branch_id, head.next_step_id)?
                .ok_or_else(|| ShenkoError::conflict("startup pause successor missing"))?;
            crate::store::validate_step_binding(&head, &step)?;
            if step.state != SubjectStepState::Planned || step.active_request_id.is_some() || step.active_attempt_id.is_some() {
                return Err(ShenkoError::conflict("startup pause cannot skip an unresolved step; reconcile its original request"));
            }
            let old = read_request(&tx, request_id)?;
            if let Some(record) = &old {
                if record.agent_id != agent_id || record.epoch != head.controller_epoch
                    || record.generation != head.software_generation
                {
                    return Err(ShenkoError::conflict("startup pause does not bind the current subject controller"));
                }
                match record.state {
                    SubjectQuiesceState::Paused if head.mode == SubjectMode::Paused
                        && record.boundary_at.is_some() && record.closed_at.is_none() => {
                            validate_paused_head(&tx, &head)?;
                            return Ok(record.clone());
                        }
                    SubjectQuiesceState::Requested if head.mode == SubjectMode::Active
                        && record.boundary_at.is_none() && record.closed_at.is_none() => {}
                    SubjectQuiesceState::Resumed | SubjectQuiesceState::Cancelled => {
                        return Err(ShenkoError::conflict("startup pause is already closed; use a new request UUID"));
                    }
                    _ => return Err(ShenkoError::conflict("startup pause state/head mismatch")),
                }
            } else if head.mode != SubjectMode::Active || open_request(&tx, agent_id)?.is_some() {
                return Err(ShenkoError::conflict("subject already has a pause or is not active"));
            }
            // Retain the existing two ordered ledger facts. Both become
            // durable together; no reader can observe the intermediate
            // Requested state created by this startup action.
            let mut record = match old {
                Some(record) => record,
                None => {
                    let seq = self.ledger.allocate_seq(&tx)?;
                    let commit = CommitRef::new(self.ledger.ledger_id(), seq);
                    let record = SubjectQuiesce {
                        request_id, agent_id, generation: head.software_generation.clone(),
                        epoch: head.controller_epoch, state: SubjectQuiesceState::Requested,
                        requested_at: commit, boundary_at: None, closed_at: None,
                    };
                    tx.execute(
                        "INSERT INTO subject_quiesce_requests(request_id,agent_id,state,data,updated_commit_seq) VALUES(?1,?2,?3,?4,?5)",
                        params![request_id.to_string(), agent_id.to_string(), record.state.name(), serde_json::to_string(&record)?, seq.0 as i64],
                    ).map_err(storage_error)?;
                    log_commit(&tx, self, commit, 1)?;
                    record
                }
            };
            let seq = self.ledger.allocate_seq(&tx)?;
            let commit = CommitRef::new(self.ledger.ledger_id(), seq);
            let old_revision = head.record_revision;
            head.record_revision = next_revision(old_revision)?;
            head.mode = SubjectMode::Paused;
            write_head(&tx, &head, old_revision, seq.0)?;
            record.state = SubjectQuiesceState::Paused;
            record.boundary_at = Some(commit);
            write_request(&tx, &record, "requested", seq.0)?;
            log_commit(&tx, self, commit, 2)?;
            validate_paused_head(&tx, &head)?;
            tx.commit().map_err(storage_error)?;
            Ok(record)
        }, |e| matches!(e, ShenkoError::Storage(_)))
    }

    /// The single open request of a subject, if any.
    ///
    /// The partial unique index keeps at most one `requested`/`paused` row per
    /// subject, so this is a lookup of the boundary that exists, never a
    /// choice among candidates. A process that lost the boundary's private
    /// request id can still find the durable record the pause was made under.
    /// This is a read-only projection, not a second source of truth: a runtime
    /// uses it to honour a human-requested pause at a retry boundary, where no
    /// model request is in flight, instead of continuing inference the
    /// operator already stopped.
    pub fn open_subject_quiesce(&self, agent_id: EntityId) -> Result<Option<SubjectQuiesce>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        open_request(&conn, agent_id)
    }

    /// Called by the real loop before admitting a new step. The head, the
    /// planned successor and this receipt change in one SQLite transaction.
    pub fn pause_subject_at_boundary(
        &self,
        expected: &SubjectBranchHead,
    ) -> Result<Option<SubjectBranchHead>, ShenkoError> {
        let publication = crate::StorePublication::acquire(self.cas.base().to_owned()).map_err(storage_error)?;
        self.pause_subject_at_boundary_under(expected, &publication, None)
    }

    pub fn pause_subject_at_boundary_under(&self, expected: &SubjectBranchHead,
        publication: &crate::StorePublication,
        permit: Option<&shenko_types::installation::InstallationPermit>) -> Result<Option<SubjectBranchHead>, ShenkoError> {
        let custody = publication.retain_cas(&self.cas).map_err(storage_error)?;
        // A request arriving just after this read is handled at the following
        // boundary; no write transaction is needed for the normal case.
        {
            let conn = self.ledger.conn.lock();
            if open_request(&conn, expected.agent_id)?.is_none() {
                return Ok(None);
            }
        }
        self.ledger.with_owned_installation_mutation(custody.as_ref(), permit, true, || {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(storage_error)?;
            let mut head = checked_head(&tx, expected)?;
            let Some(mut record) = open_request(&tx, head.agent_id)? else { return Ok(None) };
            if record.state != SubjectQuiesceState::Requested
                || record.epoch != head.controller_epoch
                || record.generation != head.software_generation
            {
                return Err(ShenkoError::conflict("quiesce request does not bind the current controller"));
            }
            let step = read_step(&tx, &head.branch_id, head.next_step_id)?
                .ok_or_else(|| ShenkoError::conflict("quiesce successor missing"))?;
            crate::store::validate_step_binding(&head, &step)?;
            if step.state != SubjectStepState::Planned || step.active_request_id.is_some() || step.active_attempt_id.is_some() {
                return Ok(None);
            }
            let seq = self.ledger.allocate_seq(&tx)?;
            let commit = CommitRef::new(self.ledger.ledger_id(), seq);
            let old_revision = head.record_revision;
            head.record_revision = next_revision(old_revision)?;
            head.mode = SubjectMode::Paused;
            write_head(&tx, &head, old_revision, seq.0)?;
            record.state = SubjectQuiesceState::Paused;
            record.boundary_at = Some(commit);
            write_request(&tx, &record, "requested", seq.0)?;
            log_commit(&tx, self, commit, 2)?;
            tx.commit().map_err(storage_error)?;
            Ok(Some(head))
        }, |e| matches!(e, ShenkoError::Storage(_)))
    }

    /// Cancel an unaccepted request or resume this same controller. This does
    /// not switch generation/epoch, delete B, or replay any operation.
    pub fn resume_subject_quiesce(
        &self,
        agent_id: EntityId,
        request_id: EntityId,
    ) -> Result<SubjectQuiesce, ShenkoError> {
        let publication = crate::StorePublication::acquire(self.cas.base().to_owned()).map_err(storage_error)?;
        let permit = self.ledger.acquire_installation(true)?;
        self.resume_subject_quiesce_under(agent_id, request_id, &publication, permit.as_ref())
    }

    /// Handoff recovery proves the original selection was never committed
    /// before borrowing its cutover reservation to resume this exact boundary.
    pub fn resume_subject_quiesce_under(&self, agent_id: EntityId, request_id: EntityId,
        publication: &crate::StorePublication, permit: Option<&shenko_types::installation::InstallationPermit>) -> Result<SubjectQuiesce, ShenkoError> {
        let custody = publication.retain_cas(&self.cas).map_err(storage_error)?;
        self.ledger.with_owned_installation_mutation(custody.as_ref(), permit, true, || {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(storage_error)?;
            let mut record = read_request(&tx, request_id)?
                .ok_or_else(|| ShenkoError::not_found("quiesce request"))?;
            if record.agent_id != agent_id {
                return Err(ShenkoError::conflict("quiesce request subject mismatch"));
            }
            let old_state = record.state;
            if matches!(old_state, SubjectQuiesceState::Cancelled | SubjectQuiesceState::Resumed) {
                return Ok(record);
            }
            let mut head = read_head(&tx, agent_id)?;
            head = checked_head_mode(&tx, &head, false)?;
            // An unaccepted request can be explicitly withdrawn after a same-generation takeover.
            // It never paused the subject. Resuming an accepted boundary still requires its exact owner.
            let stale_request = old_state == SubjectQuiesceState::Requested && record.boundary_at.is_none()
                && record.closed_at.is_none() && head.controller_epoch.0 > record.epoch.0;
            if head.software_generation != record.generation || (head.controller_epoch != record.epoch && !stale_request) {
                return Err(ShenkoError::conflict("quiesce controller changed; explicit reconciliation required"));
            }
            let seq = self.ledger.allocate_seq(&tx)?;
            let commit = CommitRef::new(self.ledger.ledger_id(), seq);
            match old_state {
                SubjectQuiesceState::Requested if head.mode == SubjectMode::Active => {
                    record.state = SubjectQuiesceState::Cancelled;
                }
                SubjectQuiesceState::Paused if head.mode == SubjectMode::Paused => {
                    let step = read_step(&tx, &head.branch_id, head.next_step_id)?
                        .ok_or_else(|| ShenkoError::conflict("paused successor missing"))?;
                    crate::store::validate_step_binding(&head, &step)?;
                    if step.state != SubjectStepState::Planned || step.active_request_id.is_some() || step.active_attempt_id.is_some() {
                        return Err(ShenkoError::conflict("paused successor is not a clean boundary"));
                    }
                    let old_revision = head.record_revision;
                    head.record_revision = next_revision(old_revision)?;
                    head.mode = SubjectMode::Active;
                    write_head(&tx, &head, old_revision, seq.0)?;
                    record.state = SubjectQuiesceState::Resumed;
                }
                _ => return Err(ShenkoError::conflict("quiesce state/head mismatch")),
            }
            record.closed_at = Some(commit);
            write_request(&tx, &record, old_state.name(), seq.0)?;
            log_commit(&tx, self, commit, if old_state == SubjectQuiesceState::Paused { 2 } else { 1 })?;
            tx.commit().map_err(storage_error)?;
            Ok(record)
        }, |e| matches!(e, ShenkoError::Storage(_)))
    }
}

fn next_revision(revision: RecordRevision) -> Result<RecordRevision, ShenkoError> {
    revision.0.checked_add(1).map(RecordRevision)
        .ok_or_else(|| ShenkoError::conflict("subject revision exhausted"))
}

fn read_head(conn: &Connection, agent_id: EntityId) -> Result<SubjectBranchHead, ShenkoError> {
    let data: String = conn.query_row("SELECT data FROM subject_branch_heads WHERE agent_id=?1", [agent_id.to_string()], |row| row.get(0)).map_err(storage_error)?;
    let head: SubjectBranchHead = serde_json::from_str(&data)?;
    if head.agent_id != agent_id { return Err(ShenkoError::conflict("subject identity mismatch")); }
    Ok(head)
}

fn read_request(conn: &Connection, request_id: EntityId) -> Result<Option<SubjectQuiesce>, ShenkoError> {
    let row: Option<(String, String, String, String)> = conn.query_row(
        "SELECT request_id,agent_id,state,data FROM subject_quiesce_requests WHERE request_id=?1",
        [request_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional().map_err(storage_error)?;
    row.map(decode_request).transpose()
}

pub(crate) fn open_request(conn: &Connection, agent_id: EntityId) -> Result<Option<SubjectQuiesce>, ShenkoError> {
    let row: Option<(String, String, String, String)> = conn.query_row(
        "SELECT request_id,agent_id,state,data FROM subject_quiesce_requests WHERE agent_id=?1 AND state IN ('requested','paused')",
        [agent_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
    ).optional().map_err(storage_error)?;
    row.map(decode_request).transpose()
}

fn decode_request((id, agent, state, data): (String, String, String, String)) -> Result<SubjectQuiesce, ShenkoError> {
    let record: SubjectQuiesce = serde_json::from_str(&data)?;
    if record.request_id.to_string() != id || record.agent_id.to_string() != agent || record.state.name() != state {
        return Err(ShenkoError::conflict("quiesce request index/data mismatch"));
    }
    Ok(record)
}

/// A copied/imported paused head without its local control record is not a
/// resumable boundary. Read both in the same snapshot as the successor.
pub(crate) fn validate_paused_head(conn: &Connection, head: &SubjectBranchHead) -> Result<(), ShenkoError> {
    let record = open_request(conn, head.agent_id)?
        .ok_or_else(|| ShenkoError::conflict("paused subject has no local boundary record; explicit recovery required"))?;
    let boundary = record.boundary_at.ok_or_else(|| ShenkoError::conflict("paused subject has no boundary commit"))?;
    let ledger: String = conn.query_row("SELECT ledger_id FROM ledger_identity WHERE singleton=1", [], |row| row.get(0)).map_err(storage_error)?;
    let head_seq: i64 = conn.query_row(
        "SELECT updated_commit_seq FROM subject_branch_heads WHERE agent_id=?1 AND branch_id=?2",
        params![head.agent_id.to_string(), head.branch_id.0.to_string()], |row| row.get(0),
    ).map_err(storage_error)?;
    let boundary_seq = i64::try_from(boundary.seq.0).map_err(|_| ShenkoError::conflict("invalid boundary sequence"))?;
    let request_seq = i64::try_from(record.requested_at.seq.0).map_err(|_| ShenkoError::conflict("invalid request sequence"))?;
    let commits: i64 = conn.query_row(
        "SELECT count(*) FROM commit_log WHERE ledger_id=?1 AND seq IN (?2,?3)",
        params![ledger, request_seq, boundary_seq], |row| row.get(0),
    ).map_err(storage_error)?;
    if record.agent_id != head.agent_id || record.state != SubjectQuiesceState::Paused
        || record.closed_at.is_some() || record.epoch != head.controller_epoch
        || record.generation != head.software_generation || request_seq >= boundary_seq
        || head_seq != boundary_seq || record.requested_at.ledger_id != boundary.ledger_id
        || boundary.ledger_id.to_string() != ledger || commits != 2
    {
        return Err(ShenkoError::conflict("paused subject boundary binding mismatch"));
    }
    Ok(())
}

pub(crate) fn write_request(tx: &Transaction<'_>, record: &SubjectQuiesce, old_state: &str, seq: u64) -> Result<(), ShenkoError> {
    let changed = tx.execute("UPDATE subject_quiesce_requests SET state=?1,data=?2,updated_commit_seq=?3 WHERE request_id=?4 AND agent_id=?5 AND state=?6", params![record.state.name(), serde_json::to_string(record)?, seq as i64, record.request_id.to_string(), record.agent_id.to_string(), old_state]).map_err(storage_error)?;
    if changed != 1 { return Err(ShenkoError::conflict("stale quiesce request")); }
    Ok(())
}

fn write_head(tx: &Transaction<'_>, head: &SubjectBranchHead, old: RecordRevision, seq: u64) -> Result<(), ShenkoError> {
    let mode = match head.mode { SubjectMode::Active => "active", SubjectMode::Paused => "paused", _ => return Err(ShenkoError::conflict("invalid boundary mode")) };
    let changed = tx.execute("UPDATE subject_branch_heads SET mode=?1,record_revision=?2,data=?3,updated_commit_seq=?4 WHERE agent_id=?5 AND branch_id=?6 AND record_revision=?7 AND next_step_id=?8", params![mode, head.record_revision.0 as i64, serde_json::to_string(head)?, seq as i64, head.agent_id.to_string(), head.branch_id.0.to_string(), old.0 as i64, head.next_step_id.to_string()]).map_err(storage_error)?;
    if changed != 1 { return Err(ShenkoError::conflict("stale subject head")); }
    Ok(())
}

fn log_commit(tx: &Transaction<'_>, store: &Store, commit: CommitRef, count: i64) -> Result<(), ShenkoError> {
    tx.execute("INSERT INTO commit_log(ledger_id,seq,incarnation,entity_count) VALUES(?1,?2,?3,?4)", params![commit.ledger_id.to_string(), commit.seq.0 as i64, store.capabilities.incarnation.to_string(), count]).map_err(storage_error)?;
    Ok(())
}
