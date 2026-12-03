//! Durable, per-request context re-compaction accounting.
//!
//! A normal request is keyed by its planned step. A correction is keyed by
//! the recorded parent step and the replacement's context revision, so each
//! correction gets its own bound without changing the immutable parent seal.
//! These are local admission facts, not a second copy of S0/S1 history.

use rusqlite::{OptionalExtension, params};

use shenko_types::error::ShenkoError;
use shenko_types::ids::{BranchId, EntityId};
use shenko_types::subject::{SubjectBranchHead, SubjectStepState};

use crate::store::{Store, checked_head, read_step, storage_error};

pub(crate) const CONTEXT_RECOMPACTION_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS subject_context_recompactions (
    branch_id TEXT NOT NULL,
    step_id TEXT NOT NULL,
    correction_context_revision INTEGER NOT NULL,
    recompactions INTEGER NOT NULL,
    updated_commit_seq INTEGER NOT NULL,
    PRIMARY KEY (branch_id, step_id, correction_context_revision)
);
";

fn revision(value: u64) -> Result<i64, ShenkoError> {
    i64::try_from(value).map_err(|_| ShenkoError::conflict("correction context revision overflow"))
}

fn count(value: i64) -> Result<u32, ShenkoError> {
    u32::try_from(value).map_err(|_| ShenkoError::storage("stored context re-compaction count overflow"))
}

impl Store {
    /// Read the number of additional preparations already charged to this
    /// exact request boundary. Missing rows mean zero; reopen never resets it.
    pub fn subject_context_recompactions(
        &self,
        branch_id: &BranchId,
        step_id: EntityId,
        correction_context_revision: u64,
    ) -> Result<u32, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let stored: Option<i64> = conn
            .query_row(
                "SELECT recompactions FROM subject_context_recompactions
                 WHERE branch_id=?1 AND step_id=?2 AND correction_context_revision=?3",
                params![
                    branch_id.0.to_string(),
                    step_id.to_string(),
                    revision(correction_context_revision)?
                ],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        stored.map(count).unwrap_or(Ok(0))
    }

    /// Charge one additional preparation before its worker can be launched.
    /// The expected count makes concurrent/replayed admissions visible rather
    /// than allowing either caller to reset the bound.
    pub fn reserve_subject_context_recompaction(
        &self,
        head: &SubjectBranchHead,
        step_id: EntityId,
        correction_context_revision: u64,
        expected: u32,
        maximum: u32,
    ) -> Result<u32, ShenkoError> {
        self.ledger.with_mutation(
            || -> Result<u32, ShenkoError> {
                let mut conn = self.ledger.conn.lock();
                let tx = conn
                    .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                    .map_err(storage_error)?;
                checked_head(&tx, head)?;
                let step = read_step(&tx, &head.branch_id, step_id)?
                    .ok_or_else(|| ShenkoError::conflict("context re-compaction step is missing"))?;
                if head.next_step_id != step_id {
                    return Err(ShenkoError::conflict("context re-compaction requires the current step"));
                }
                if correction_context_revision == 0 {
                    if step.state != SubjectStepState::Planned {
                        return Err(ShenkoError::conflict(
                            "normal context re-compaction requires the current planned step",
                        ));
                    }
                } else if step.state != SubjectStepState::ResultRecorded
                    || step.context_revision.and_then(|value| value.checked_add(1))
                        != Some(correction_context_revision)
                {
                    return Err(ShenkoError::conflict(
                        "correction context re-compaction requires its recorded parent boundary",
                    ));
                }
                let branch = head.branch_id.0.to_string();
                let step = step_id.to_string();
                let correction = revision(correction_context_revision)?;
                let stored: Option<i64> = tx
                    .query_row(
                        "SELECT recompactions FROM subject_context_recompactions
                         WHERE branch_id=?1 AND step_id=?2 AND correction_context_revision=?3",
                        params![branch, step, correction],
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(storage_error)?;
                let current = stored.map(count).unwrap_or(Ok(0))?;
                if current != expected {
                    return Err(ShenkoError::conflict(format!(
                        "context re-compaction admission moved from {expected} to {current}; re-observe before retrying"
                    )));
                }
                if expected >= maximum {
                    return Err(ShenkoError::conflict(format!(
                        "context re-compaction bound {maximum} exhausted; no dispatch"
                    )));
                }
                let next = expected + 1;
                let seq = self.ledger.allocate_seq(&tx)?;
                tx.execute(
                    "INSERT INTO subject_context_recompactions
                     (branch_id,step_id,correction_context_revision,recompactions,updated_commit_seq)
                     VALUES (?1,?2,?3,?4,?5)
                     ON CONFLICT(branch_id,step_id,correction_context_revision)
                     DO UPDATE SET recompactions=excluded.recompactions,
                                   updated_commit_seq=excluded.updated_commit_seq",
                    params![
                        branch,
                        step,
                        correction,
                        next,
                        seq.0 as i64,
                    ],
                )
                .map_err(storage_error)?;
                self.ledger.record_commit(&tx, seq, 1)?;
                tx.commit().map_err(storage_error)?;
                Ok(next)
            },
            |_| true,
        )
    }
}
