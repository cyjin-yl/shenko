//! The final outcome of tool calls in the history, in history order. After a
//! restart the context reader takes them from here instead of looking up the
//! intent, task, operation and result of every past call one by one.
//!
//! The rows are local and can be rebuilt. An outcome is only as good as the
//! execution clock it was read at: when the binding of its call changed later,
//! the reader asks for the facts again.

use std::{collections::HashMap, io::Read, sync::Arc};

use rusqlite::{OptionalExtension, Transaction, params};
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
CREATE TABLE IF NOT EXISTS local_call_pages (
    session_id TEXT NOT NULL,
    first_seq INTEGER NOT NULL,
    last_seq INTEGER NOT NULL,
    rules INTEGER NOT NULL,
    body BLOB NOT NULL,
    PRIMARY KEY (session_id, first_seq)
);
";

/// More than a page of call identities ever holds; a larger one is not read.
const MAX_CALL_PAGE_BYTES: u64 = 16 << 20;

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

/// Outcomes of a part of the history and the clock of the last change of each
/// binding in it.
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
    /// one are ignored. `ranges` are inclusive, `bindings` are those of the
    /// calls in them.
    pub fn finished_calls(&self, rules: u32, ranges: &[(EntityId, i64, i64)], bindings: &[String])
        -> Result<FinishedCalls, ShenkoError> {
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
            if !found.calls.is_empty() {
                let mut query = tx.prepare_cached("SELECT binding_id, revision FROM context_execution_revisions
                    WHERE binding_id IN (SELECT value FROM json_each(?1))").map_err(storage_error)?;
                found.changed = query.query_map([serde_json::to_string(bindings)?], |row| Ok((row.get(0)?, row.get(1)?)))
                    .map_err(storage_error)?.collect::<rusqlite::Result<_>>().map_err(storage_error)?;
            }
        }
        tx.commit().map_err(storage_error)?;
        Ok(found)
    }

    /// The kept page of calls that starts at `from`, if it ends by `through`,
    /// and its last seq. The history of a branch only grows at its end, so a
    /// full page stays as it is.
    pub fn call_page(&self, rules: u32, session_id: EntityId, from: i64, through: i64)
        -> Result<Option<(i64, Vec<u8>)>, ShenkoError> {
        let page: Option<(i64, Vec<u8>)> = self.ledger.conn.lock().prepare_cached(
            "SELECT last_seq, body FROM local_call_pages
             WHERE session_id=?1 AND first_seq=?2 AND last_seq<=?3 AND rules=?4").map_err(storage_error)?
            .query_row(params![session_id.to_string(), from, through, rules], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional().map_err(storage_error)?;
        // An unreadable page is read from the history again.
        Ok(page.and_then(|(last, body)| {
            let mut plain = Vec::new();
            zstd::stream::read::Decoder::new(body.as_slice()).ok()?.take(MAX_CALL_PAGE_BYTES)
                .read_to_end(&mut plain).ok()?;
            Some((last, plain))
        }))
    }

    /// Keeps full pages of calls (first seq, last seq, body) for the next
    /// start. Returns false when the store is busy.
    pub fn remember_call_pages(&self, rules: u32, session_id: EntityId, pages: &[(i64, i64, Vec<u8>)]) -> bool {
        let packed = pages.iter().map(|(first, last, body)| Ok((first, last, zstd::encode_all(body.as_slice(), 3)?)))
            .collect::<std::io::Result<Vec<_>>>();
        let packed = match packed {
            Ok(packed) => packed,
            Err(error) => { tracing::warn!(%error, "pages of past calls were not kept"); return true; }
        };
        self.remember("pages of past calls", |tx| {
            let mut insert = tx.prepare_cached("INSERT OR REPLACE INTO local_call_pages VALUES (?1,?2,?3,?4,?5)")?;
            for (first, last, body) in &packed {
                insert.execute(params![session_id.to_string(), first, last, rules, body])?;
            }
            Ok(())
        })
    }

    /// Keeps the outcomes for the next start. Returns false when the store is
    /// busy: the caller has them still and can try again.
    pub fn remember_finished_calls(&self, rules: u32, calls: &[FinishedCall]) -> bool {
        self.remember("outcomes of past calls", |tx| {
            let mut insert = tx.prepare_cached(
                "INSERT OR REPLACE INTO local_finished_calls VALUES (?1,?2,?3,?4,?5,?6,?7)")?;
            for call in calls {
                insert.execute(params![call.session_id.to_string(), call.seq, rules, call.revision, call.ok,
                    call.operation_id, call.task_kind])?;
            }
            Ok(())
        })
    }

    /// Writes local rows that can be rebuilt, without waiting. Losing them
    /// only costs another read, so a failure is reported and does not stop the
    /// caller. A read view hands them to the store that it was opened from.
    pub(crate) fn remember(&self, what: &str, write: impl FnOnce(&Transaction<'_>) -> rusqlite::Result<()>) -> bool {
        let ledger = match &self.writer {
            None => Arc::clone(&self.ledger),
            Some(writer) => match writer.upgrade() { Some(ledger) => ledger, None => return true },
        };
        ledger.try_local_mutation(write).unwrap_or_else(|error| {
            tracing::warn!(%error, "{what} were not kept");
            true
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outcome_is_not_used_after_its_binding_changed() {
        let root = std::env::temp_dir().join(format!("shenko-finished-calls-{}", EntityId::new()));
        let store = std::sync::Arc::new(Store::open(root.join("shenko.db"), root.join("cas")).unwrap());
        let session_id = EntityId::new();
        let call = |seq| FinishedCall { session_id, seq, revision: 5, ok: true, operation_id: None, task_kind: None };
        store.remember_finished_calls(1, &[call(1), call(2), call(9)]);
        store.ledger.conn.lock().execute_batch(
            "INSERT INTO context_execution_revisions(binding_id,revision) VALUES('same',5),('changed',6)").unwrap();
        let bindings = ["same".to_owned(), "changed".to_owned()];
        let known = store.finished_calls(1, &[(session_id, 1, 2)], &bindings).unwrap();
        assert_eq!(known.get(session_id, 1, Some("same")), Some(&call(1)));
        assert_eq!(known.get(session_id, 1, None), Some(&call(1)));
        assert_eq!(known.get(session_id, 2, Some("changed")), None);
        assert_eq!(known.get(session_id, 9, None), None, "outside the range");
        assert_eq!(store.finished_calls(2, &[(session_id, 1, 2)], &bindings).unwrap().get(session_id, 1, None), None);
        // A write that finds the store taken does not wait; the store stays usable.
        let reclaiming = crate::roots::CasWriteFence::acquire(store.cas.base(), 0).unwrap();
        assert!(!store.cancellable_history_view(|| false).unwrap().remember_finished_calls(1, &[call(20)]));
        drop(reclaiming);
        let other = rusqlite::Connection::open(root.join("shenko.db")).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(!store.remember_finished_calls(1, &[call(20)]));
        other.execute_batch("ROLLBACK").unwrap();
        assert!(store.remember_finished_calls(1, &[call(21)]));
        let known = store.finished_calls(1, &[(session_id, 20, 21)], &[]).unwrap();
        assert_eq!((known.get(session_id, 20, None), known.get(session_id, 21, None)), (None, Some(&call(21))));
        // So is one that the database refuses.
        store.ledger.conn.lock().execute_batch("CREATE TRIGGER refuse BEFORE INSERT ON local_finished_calls
            BEGIN SELECT RAISE(ABORT, 'refused'); END").unwrap();
        store.remember_finished_calls(1, &[call(22)]);
        assert!(store.finished_calls(1, &[(session_id, 22, 22)], &[]).unwrap().get(session_id, 22, None).is_none());
        assert!(store.ledger.writer_is_open());
        store.commit(shenko_types::store::WriteBatch::new()).unwrap();
        drop(store);
        let _ = std::fs::remove_dir_all(root);
    }
}
