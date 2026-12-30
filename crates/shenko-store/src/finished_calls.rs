//! The final outcome of tool calls in the history, in history order. After a
//! restart the context reader takes them from here instead of looking up the
//! intent, task, operation and result of every past call one by one.
//!
//! The rows are local and can be rebuilt. An outcome is only as good as the
//! execution clock it was read at: when the binding of its call changed later,
//! the reader asks for the facts again.

use std::collections::HashMap;

use rusqlite::{ErrorCode, TransactionBehavior, params};
use shenko_types::{error::ShenkoError, ids::EntityId};

use crate::store::{Store, storage_error};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS local_finished_calls (
    session_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    rules INTEGER NOT NULL,
    revision INTEGER NOT NULL,
    ok INTEGER NOT NULL,
    operation_id TEXT,
    task_kind TEXT,
    PRIMARY KEY (session_id, seq)
) WITHOUT ROWID;
";

/// The outcome of one call or result row of the history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedCall {
    pub session_id: EntityId,
    pub seq: i64,
    /// The execution clock before the facts were read.
    pub revision: u64,
    pub ok: bool,
    pub operation_id: Option<String>,
    pub task_kind: Option<String>,
}

/// Outcomes of a part of the history and the bindings that changed since the
/// oldest of them was read, each with the clock of its last change.
#[derive(Debug, Default)]
pub struct FinishedCalls {
    calls: HashMap<(EntityId, i64), FinishedCall>,
    changed: HashMap<String, u64>,
}

impl FinishedCalls {
    /// The outcome of this row, unless its binding changed after it was read.
    pub fn get(&self, session_id: EntityId, seq: i64, binding: Option<&str>) -> Option<&FinishedCall> {
        self.calls.get(&(session_id, seq)).filter(|call| binding
            .and_then(|binding| self.changed.get(binding)).is_none_or(|changed| *changed <= call.revision))
    }
}

impl Store {
    /// `rules` names the reader's way to derive an outcome; rows of another
    /// one are ignored. `ranges` are inclusive.
    pub fn finished_calls(&self, rules: u32, ranges: &[(EntityId, i64, i64)]) -> Result<FinishedCalls, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction().map_err(storage_error)?;
        let mut found = FinishedCalls::default();
        {
            let mut query = tx.prepare_cached(
                "SELECT seq, revision, ok, operation_id, task_kind FROM local_finished_calls
                 WHERE session_id=?1 AND seq BETWEEN ?2 AND ?3 AND rules=?4").map_err(storage_error)?;
            for (session_id, from, to) in ranges {
                let rows = query.query_map(params![session_id.to_string(), from, to, rules], |row| Ok(FinishedCall {
                    session_id: *session_id, seq: row.get(0)?, revision: row.get(1)?, ok: row.get(2)?,
                    operation_id: row.get(3)?, task_kind: row.get(4)?,
                })).map_err(storage_error)?;
                for call in rows {
                    let call = call.map_err(storage_error)?;
                    found.calls.insert((call.session_id, call.seq), call);
                }
            }
            if let Some(oldest) = found.calls.values().map(|call| call.revision).min() {
                let mut query = tx.prepare_cached(
                    "SELECT binding_id, revision FROM context_execution_revisions WHERE revision>?1").map_err(storage_error)?;
                found.changed = query.query_map([oldest], |row| Ok((row.get(0)?, row.get(1)?))).map_err(storage_error)?
                    .collect::<rusqlite::Result<_>>().map_err(storage_error)?;
            }
        }
        tx.commit().map_err(storage_error)?;
        Ok(found)
    }

    /// Keeps the outcomes for the next start. Losing them only costs that
    /// start the reads, so a failure is reported and does not stop the caller.
    pub fn remember_finished_calls(&self, rules: u32, calls: &[FinishedCall]) {
        if let Err(error) = self.write_finished_calls(rules, calls) {
            tracing::warn!(%error, calls = calls.len(), "outcomes of past calls were not kept");
        }
    }

    fn write_finished_calls(&self, rules: u32, calls: &[FinishedCall]) -> Result<(), ShenkoError> {
        let busy = std::cell::Cell::new(false);
        let failed = |error: rusqlite::Error| {
            busy.set(matches!(error.sqlite_error_code(), Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)));
            storage_error(error)
        };
        self.ledger.with_mutation(
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(failed)?;
                {
                    let mut insert = tx.prepare_cached(
                        "INSERT OR REPLACE INTO local_finished_calls VALUES (?1,?2,?3,?4,?5,?6,?7)").map_err(failed)?;
                    for call in calls {
                        insert.execute(params![call.session_id.to_string(), call.seq, rules, call.revision, call.ok,
                            call.operation_id, call.task_kind]).map_err(failed)?;
                    }
                }
                tx.commit().map_err(failed)
            },
            // Another writer holding the database is no reason to close this one.
            |error: &ShenkoError| matches!(error, ShenkoError::Storage(_)) && !busy.get(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outcome_is_not_used_after_its_binding_changed() {
        let root = std::env::temp_dir().join(format!("shenko-finished-calls-{}", EntityId::new()));
        let store = Store::open(root.join("shenko.db"), root.join("cas")).unwrap();
        let session_id = EntityId::new();
        let call = |seq| FinishedCall { session_id, seq, revision: 5, ok: true, operation_id: None, task_kind: None };
        store.write_finished_calls(1, &[call(1), call(2), call(9)]).unwrap();
        store.ledger.conn.lock().execute_batch(
            "INSERT INTO context_execution_revisions(binding_id,revision) VALUES('same',5),('changed',6)").unwrap();
        let known = store.finished_calls(1, &[(session_id, 1, 2)]).unwrap();
        assert_eq!(known.get(session_id, 1, Some("same")), Some(&call(1)));
        assert_eq!(known.get(session_id, 1, None), Some(&call(1)));
        assert_eq!(known.get(session_id, 2, Some("changed")), None);
        assert_eq!(known.get(session_id, 9, None), None, "outside the range");
        assert_eq!(store.finished_calls(2, &[(session_id, 1, 2)]).unwrap().get(session_id, 1, None), None);
        // A write that finds the database taken is given up; the store stays usable.
        store.ledger.conn.lock().busy_timeout(std::time::Duration::ZERO).unwrap();
        let other = rusqlite::Connection::open(root.join("shenko.db")).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        store.remember_finished_calls(1, &[call(20)]);
        other.execute_batch("ROLLBACK").unwrap();
        store.write_finished_calls(1, &[call(21)]).unwrap();
        let known = store.finished_calls(1, &[(session_id, 20, 21)]).unwrap();
        assert_eq!((known.get(session_id, 20, None), known.get(session_id, 21, None)), (None, Some(&call(21))));
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }
}
