//! Durable, per-request context re-compaction accounting.
//!
//! A normal request is keyed by its planned step. A correction is keyed by
//! the recorded parent step and the replacement's context revision, so each
//! correction gets its own progress record without changing the immutable parent seal.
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
    history_cap INTEGER,
    source_window TEXT,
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

#[derive(Clone, Copy)]
pub struct ContextRecompactionBoundary {
    pub step_id: EntityId,
    pub correction_context_revision: u64,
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
    /// 记录实际交给策略的历史容量。已采用的窗口仍超限时继续收紧；
    /// 崩溃后尚未采用的同一窗口可按原容量重新准备。
    pub fn reserve_subject_context_recompaction(
        &self,
        head: &SubjectBranchHead,
        boundary: ContextRecompactionBoundary,
        expected: u32,
        source_window: EntityId,
        proposed_cap: u32,
        retry_smaller: bool,
    ) -> Result<(u32, u32), ShenkoError> {
        let ContextRecompactionBoundary { step_id, correction_context_revision } = boundary;
        self.ledger.with_mutation(
            || -> Result<(u32, u32), ShenkoError> {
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
                let stored: Option<(u32, Option<u32>, Option<String>)> = tx
                    .query_row(
                        "SELECT recompactions,history_cap,source_window FROM subject_context_recompactions
                         WHERE branch_id=?1 AND step_id=?2 AND correction_context_revision=?3",
                        params![branch, step, correction],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    ).optional().map_err(storage_error)?;
                let (current, previous_cap, previous_window) = stored.unwrap_or_default();
                if current != expected {
                    return Err(ShenkoError::ResnapshotRequired {
                        reason: format!("context re-compaction admission moved from {expected} to {current}"),
                    });
                }
                let source_window = source_window.to_string();
                let cap = match previous_cap {
                    Some(previous) if retry_smaller || previous_window.as_ref() != Some(&source_window) => {
                        if previous <= 1 {
                            return Err(ShenkoError::conflict("complete input still exceeds the model limit with the minimum history capacity"));
                        }
                        proposed_cap.min(previous / 2)
                    }
                    Some(previous) => proposed_cap.min(previous),
                    None => proposed_cap,
                };
                let next = current.checked_add(1)
                    .ok_or_else(|| ShenkoError::conflict("context preparation counter overflow"))?;
                let seq = self.ledger.allocate_seq(&tx)?;
                tx.execute(
                    "INSERT INTO subject_context_recompactions
                     (branch_id,step_id,correction_context_revision,recompactions,updated_commit_seq,history_cap,source_window)
                     VALUES (?1,?2,?3,?4,?5,?6,?7)
                     ON CONFLICT(branch_id,step_id,correction_context_revision)
                     DO UPDATE SET recompactions=excluded.recompactions,
                                   updated_commit_seq=excluded.updated_commit_seq,
                                   history_cap=excluded.history_cap,source_window=excluded.source_window",
                    params![
                        branch,
                        step,
                        correction,
                        next,
                        seq.0 as i64, cap, source_window,
                    ],
                )
                .map_err(storage_error)?;
                self.ledger.record_commit(&tx, seq, 1)?;
                tx.commit().map_err(storage_error)?;
                Ok((next, cap))
            },
            |_| true,
        )
    }
}
