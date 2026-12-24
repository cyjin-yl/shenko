//! Requests without a result that the engine no longer runs. The rows are
//! observations of this installation's engine and stay local.

use rusqlite::{OptionalExtension, TransactionBehavior, params};
use shenko_types::{error::ShenkoError, ids::EntityId};

use crate::store::{Store, storage_error};

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS local_ended_inferences (
    request_id TEXT PRIMARY KEY,
    engine_samples TEXT NOT NULL,
    observed_at TEXT NOT NULL
);
";

impl Store {
    pub fn record_ended_inferences(&self, ended: &[(EntityId, Vec<String>)]) -> Result<(), ShenkoError> {
        self.ledger.with_mutation(
            || {
                let mut conn = self.ledger.conn.lock();
                let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(storage_error)?;
                let now = chrono::Utc::now().to_rfc3339();
                for (request_id, samples) in ended {
                    tx.execute(
                        "INSERT OR IGNORE INTO local_ended_inferences(request_id, engine_samples, observed_at) VALUES (?1, ?2, ?3)",
                        params![request_id.to_string(), serde_json::to_string(samples)?, now],
                    ).map_err(storage_error)?;
                }
                tx.commit().map_err(storage_error)
            },
            |error: &ShenkoError| matches!(error, ShenkoError::Storage(_)),
        )
    }

    /// The engine's own lines that showed the end of this request.
    pub fn ended_inference(&self, request_id: EntityId) -> Result<Option<Vec<String>>, ShenkoError> {
        let samples: Option<String> = self.ledger.conn.lock().query_row(
            "SELECT engine_samples FROM local_ended_inferences WHERE request_id=?1",
            [request_id.to_string()], |row| row.get(0),
        ).optional().map_err(storage_error)?;
        Ok(samples.map(|samples| serde_json::from_str(&samples)).transpose()?)
    }
}
