//! Committed decisions that a start read and found to hold no obligation.
//! A decision never changes, so the next start does not read it again. The
//! rows name the bytes that were read, are local, and can be rebuilt.

use std::collections::HashMap;

use rusqlite::Transaction;
use shenko_types::error::ShenkoError;

use crate::store::{Store, storage_error};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS local_obligation_free_decisions (
    step_id TEXT PRIMARY KEY,
    decision_digest TEXT NOT NULL
) WITHOUT ROWID;
";

impl Store {
    /// The digest of the decision without obligations, by step.
    pub(crate) fn obligation_free_decisions(&self) -> Result<HashMap<String, String>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut query = conn.prepare("SELECT step_id, decision_digest FROM local_obligation_free_decisions")
            .map_err(storage_error)?;
        query.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).map_err(storage_error)?
            .collect::<rusqlite::Result<_>>().map_err(storage_error)
    }
}

pub(crate) fn record(tx: &Transaction<'_>, found: &[(String, String)]) -> rusqlite::Result<()> {
    let mut insert = tx.prepare("INSERT OR REPLACE INTO local_obligation_free_decisions VALUES (?1, ?2)")?;
    for (step_id, digest) in found { insert.execute([step_id, digest])?; }
    Ok(())
}
