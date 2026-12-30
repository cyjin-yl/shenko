//! Ledger — single mutation line per local store.
use anyhow::Result;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::sync::Arc;
use tracing::instrument;

use shenko_types::commit::{CommitReceipt, CommitRef, DurabilityProfile, UpdatedEntity};
use shenko_types::error::ShenkoError;
use shenko_types::ids::{EntityId, LedgerSeq};
use shenko_types::store::WriteBatch;
use shenko_types::installation::{InstallationCommit, InstallationDomain, InstallationPermit};
use std::path::PathBuf;
use std::cell::RefCell;

thread_local! {
    /// The owned installation permit armed by
    /// [`Ledger::with_owned_installation_mutation`] for a commit-phase
    /// release. A slow write closure takes it via
    /// [`Ledger::release_permit_for_commit`] immediately before its durable
    /// commit, so the exclusive file permit does not block the bounded
    /// renewal while SQLite finishes the fsync. Mutations are serialized by
    /// `mutation_open`, so one thread never nests two armed mutations.
    static ARMED_COMMIT_PERMIT: RefCell<Option<InstallationPermit>> =
        const { RefCell::new(None) };
}

/// Clears the thread-local armed permit on both normal return and unwinding,
/// so a panicking write closure cannot leak the physical permit on a surviving
/// worker thread.
struct ArmedCommitPermitCleanup;

impl Drop for ArmedCommitPermitCleanup {
    fn drop(&mut self) {
        ARMED_COMMIT_PERMIT.with(|slot| drop(slot.borrow_mut().take()));
    }
}

pub struct Ledger {
    pub(crate) conn: Arc<Mutex<Connection>>,
    /// Shared CAS directory; acquire its publication lease before any mutation.
    cas_base: PathBuf,
    incarnation: EntityId,
    ledger_id: EntityId,
    mutation_open: Mutex<bool>,
    pub(crate) authority: crate::authority::AuthorityRuntime,
    pub(crate) installation: Option<(InstallationDomain, PathBuf, PathBuf)>,
}

/// One line per commit, and there are millions of them. The ledger and the
/// writer are named once in `commit_writers`; `commit_log` is the same facts
/// with their full names, for reading and for writing.
const COMMIT_LOG_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS commit_writers (
    writer INTEGER PRIMARY KEY, ledger_id TEXT NOT NULL, incarnation TEXT NOT NULL, UNIQUE (ledger_id, incarnation)
);
CREATE TABLE IF NOT EXISTS commit_lines (
    seq INTEGER PRIMARY KEY, writer INTEGER NOT NULL, entity_count INTEGER NOT NULL, at INTEGER NOT NULL
);
CREATE VIEW IF NOT EXISTS commit_log(id, ledger_id, seq, incarnation, entity_count, created_at) AS
    SELECT l.seq, (SELECT ledger_id FROM commit_writers w WHERE w.writer=l.writer), l.seq,
        (SELECT incarnation FROM commit_writers w WHERE w.writer=l.writer), l.entity_count, datetime(l.at,'unixepoch')
    FROM commit_lines l;
CREATE TRIGGER IF NOT EXISTS commit_log_insert INSTEAD OF INSERT ON commit_log BEGIN
    INSERT INTO commit_writers(ledger_id, incarnation) SELECT NEW.ledger_id, NEW.incarnation
        WHERE NOT EXISTS (SELECT 1 FROM commit_writers WHERE ledger_id=NEW.ledger_id AND incarnation=NEW.incarnation);
    INSERT INTO commit_lines(seq, writer, entity_count, at)
        SELECT NEW.seq, writer, COALESCE(NEW.entity_count, 0), CAST(strftime('%s', COALESCE(NEW.created_at, 'now')) AS INTEGER)
        FROM commit_writers WHERE ledger_id=NEW.ledger_id AND incarnation=NEW.incarnation;
END;
";

/// Create the commit log, moving a table that spelled both ids on every line.
pub(crate) fn initialize_commit_log(conn: &Connection) -> Result<()> {
    let spelled: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='commit_log')", [], |row| row.get(0))?;
    if !spelled { return Ok(conn.execute_batch(COMMIT_LOG_SCHEMA)?); }
    let started = std::time::Instant::now();
    let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    tx.execute_batch("ALTER TABLE commit_log RENAME TO spelled_commit_log;")?;
    tx.execute_batch(COMMIT_LOG_SCHEMA)?;
    tx.execute_batch("INSERT INTO commit_writers(ledger_id, incarnation)
            SELECT ledger_id, incarnation FROM spelled_commit_log GROUP BY ledger_id, incarnation ORDER BY MIN(id);
        INSERT INTO commit_lines(seq, writer, entity_count, at)
            SELECT c.seq, (SELECT writer FROM commit_writers w WHERE w.ledger_id=c.ledger_id AND w.incarnation=c.incarnation),
                c.entity_count, CAST(strftime('%s', c.created_at) AS INTEGER)
            FROM spelled_commit_log c ORDER BY c.id;")?;
    let (before, after): (i64, i64) = tx.query_row(
        "SELECT (SELECT count(*) FROM spelled_commit_log), (SELECT count(*) FROM commit_lines)", [], |row| Ok((row.get(0)?, row.get(1)?)))?;
    anyhow::ensure!(before == after, "commit log move kept {after} of {before} lines");
    tx.execute_batch("DROP TABLE spelled_commit_log;")?;
    tx.commit()?;
    tracing::info!(lines = after, elapsed_ms = started.elapsed().as_millis() as u64, "commit log names each writer once");
    Ok(())
}

impl Ledger {
    pub(crate) fn new(conn: Arc<Mutex<Connection>>, incarnation: EntityId, cas_base: PathBuf,
        installation: Option<(InstallationDomain, PathBuf, PathBuf)>) -> Result<Self> {
        let ledger_id = {
            let mut c = conn.lock();
            let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
            // 旧库沿用第一条真实提交的身份；新库在首笔业务写入前固定身份。
            let previous: Option<String> = tx
                .query_row(
                    "SELECT ledger_id FROM commit_log ORDER BY id LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let candidate = previous.unwrap_or_else(|| EntityId::new().to_string());
            tx.execute(
                "INSERT OR IGNORE INTO ledger_identity (singleton, ledger_id) VALUES (1, ?1)",
                [&candidate],
            )?;
            let id: String = tx.query_row(
                "SELECT ledger_id FROM ledger_identity WHERE singleton=1",
                [],
                |r| r.get(0),
            )?;
            let id = id.parse::<EntityId>()?;
            tx.commit()?;
            id
        };
        Ok(Self {
            conn,
            cas_base,
            incarnation,
            ledger_id,
            mutation_open: Mutex::new(true),
            authority: crate::authority::AuthorityRuntime::default(),
            installation,
        })
    }

    /// The same ledger over a connection that can only read. It admits no mutation.
    pub(crate) fn read_view(&self, conn: Connection) -> Self {
        Self {
            conn: Arc::new(Mutex::new(conn)),
            cas_base: self.cas_base.clone(),
            incarnation: self.incarnation,
            ledger_id: self.ledger_id,
            mutation_open: Mutex::new(false),
            authority: crate::authority::AuthorityRuntime::default(),
            installation: None,
        }
    }

    // 必须在同一 IMMEDIATE 写事务内调用，不能先分配再等待写锁。
    pub(crate) fn allocate_seq(
        &self,
        tx: &rusqlite::Transaction<'_>,
    ) -> Result<LedgerSeq, ShenkoError> {
        let seq: i64 = tx
            .query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM commit_log",
                [],
                |r| r.get(0),
            )
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        Ok(LedgerSeq(seq as u64))
    }

    /// Record one committed mutation line in commit_log inside the caller's
    /// transaction. Dedicated state mutations (e.g. media ingress) and the
    /// generic WriteBatch share this line so commit_ref means the same thing.
    pub(crate) fn record_commit(
        &self,
        tx: &rusqlite::Transaction<'_>,
        seq: LedgerSeq,
        entity_count: usize,
    ) -> Result<(), ShenkoError> {
        tx.execute(
            "INSERT INTO commit_log (ledger_id, seq, incarnation, entity_count)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                self.ledger_id.to_string(),
                seq.0 as i64,
                self.incarnation.to_string(),
                entity_count as i64,
            ],
        )
        .map_err(|e| ShenkoError::storage(e.to_string()))?;
        Ok(())
    }

    #[instrument(skip(self, batch))]
    pub fn commit(&self, mut batch: WriteBatch) -> Result<CommitReceipt, ShenkoError> {
        let factual = batch.task_upserts.is_empty() && batch.operation_upserts.is_empty()
            && batch.attempt_upserts.is_empty();
        self.with_installation_mutation(None, !factual,
            || match self.try_commit(&mut batch) {
                // The batch is refused whole, so nothing it carried is
                // durable. The receipt it contradicted is preserved on its
                // own committed line before the caller learns of the
                // conflict; a rollback must not erase that evidence.
                Err(error) if crate::receipt_admission::is_key_conflict(&error) => {
                    self.preserve_receipt_key_conflicts(&batch)?;
                    Err(error)
                }
                other => other,
            },
            // A contradiction inside the caller's own facts is not storage
            // damage: the single writer stays usable so the caller can record
            // the correct fact instead of reopening the ledger.
            |error| !crate::receipt_admission::is_key_conflict(error)
                && !shenko_types::authority::is_authority_fenced(error)
                && !matches!(error, ShenkoError::RuntimeAdmissionClosed { .. }),
        )
    }

    /// Preserve every receipt of a refused batch that still contradicts a
    /// durable original. Runs after the batch rolled back, so the conflict
    /// fact never depends on the refused write's atomicity (SPEC X04).
    fn preserve_receipt_key_conflicts(&self, batch: &WriteBatch) -> Result<(), ShenkoError> {
        if batch.evidence_upserts.is_empty() {
            return Ok(());
        }
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|error| ShenkoError::storage(error.to_string()))?;
        let mut refused = Vec::new();
        for receipt in &batch.evidence_upserts {
            if let crate::receipt_admission::Admission::Conflict(conflict) =
                crate::receipt_admission::decide(&tx, receipt)
                    .map_err(|error| ShenkoError::storage(error.to_string()))?
            {
                refused.push((receipt, conflict));
            }
        }
        if refused.is_empty() {
            return Ok(());
        }
        let seq = self.allocate_seq(&tx)?;
        let mut staged = 0usize;
        for (receipt, conflict) in &refused {
            if crate::receipt_admission::stage(&tx, self, seq, receipt, conflict)?.is_some() {
                staged += 1;
            }
        }
        if staged > 0 {
            self.record_commit(&tx, seq, staged)?;
        }
        tx.commit()
            .map_err(|error| ShenkoError::storage(error.to_string()))?;
        Ok(())
    }

    fn try_commit(&self, batch: &mut WriteBatch) -> Result<CommitReceipt, ShenkoError> {
        let mut conn = self.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        let bound: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM commit_authority_policy)", [], |row| row.get(0))
            .map_err(|error| ShenkoError::storage(error.to_string()))?;
        if bound {
            // Generic ingestion preserves immutable replay and independent
            // terminal facts. It cannot bypass the dedicated quorum-bound
            // claim/T1/T2 transitions, even when a local source is attached.
            let identical = |table: &str, column: &str, id: EntityId, value: serde_json::Value| -> Result<Option<bool>, ShenkoError> {
                let raw: Option<String> = tx.query_row(&format!("SELECT data FROM {table} WHERE {column}=?1"),
                    [id.to_string()], |row| row.get(0)).optional().map_err(crate::store::storage_error)?;
                raw.map(|raw| Ok(serde_json::from_str::<serde_json::Value>(&raw)? == value)).transpose()
            };
            for task in &batch.task_upserts {
                let existing = identical("tasks", "task_id", task.task_id, serde_json::to_value(task)?)?;
                if existing != Some(true) && !(existing.is_none() && task.is_terminal()) {
                    return Err(shenko_types::authority::authority_fenced(
                        "task control requires its dedicated ordered Store boundary"));
                }
            }
            for operation in &batch.operation_upserts {
                if matches!(operation.state, shenko_types::operation::OperationState::Prepared | shenko_types::operation::OperationState::InFlight)
                    && identical("operations", "operation_id", operation.operation_id, serde_json::to_value(operation)?)? != Some(true)
                { return Err(shenko_types::authority::authority_fenced("new effects require the original operation admission boundary")); }
            }
            for attempt in &batch.attempt_upserts {
                if attempt.dispatch_stage == shenko_types::operation::AttemptDispatchStage::Armed
                    && identical("attempts", "attempt_id", attempt.attempt_id, serde_json::to_value(attempt)?)? != Some(true)
                { return Err(shenko_types::authority::authority_fenced("armed attempts require the original operation admission boundary")); }
            }
        }
        let seq = self.allocate_seq(&tx)?;
        let commit_ref = CommitRef::new(self.ledger_id, seq);
        let mut updated = vec![];

        // A record-revision row admits only the successor of the stored
        // revision: the caller builds its update on the revision it read, so
        // anything else is a stale or foreign writer — a typed conflict,
        // never a silent overwrite (generic write path).
        for task in &batch.task_upserts {
            let json =
                serde_json::to_string(task).map_err(|e| ShenkoError::storage(e.to_string()))?;
            let stored: Option<(i64, String)> = tx
                .query_row(
                    "SELECT record_revision, data FROM tasks WHERE task_id=?1",
                    params![task.task_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|e| ShenkoError::storage(e.to_string()))?;
            match stored {
                None => {
                    tx.execute(
                        "INSERT INTO tasks (task_id, record_revision, data, updated_commit_seq, title)
                         VALUES (?1, ?2, ?3, ?4, ?5)",
                        params![
                            task.task_id.to_string(),
                            task.record_revision.0 as i64,
                            json,
                            seq.0 as i64,
                            task.title(),
                        ],
                    )
                    .map_err(|e| ShenkoError::storage(e.to_string()))?;
                }
                Some((_, stored_json)) if stored_json == json => {
                    // An identical replay admits nothing new; the original
                    // fact stays the truth of record.
                }
                Some((stored_revision, stored_json)) => {
                    // A terminal task is never rewritten by any writer; a
                    // live one only by the revision its writer read.
                    let stored_terminal = serde_json::from_str::<
                        shenko_types::task::TaskRecord,
                    >(&stored_json)
                    .map(|stored| stored.is_terminal())
                    .unwrap_or(false);
                    if stored_terminal {
                        return Err(ShenkoError::conflict(format!(
                            "terminal task {} is never rewritten",
                            task.task_id
                        )));
                    }
                    if task.record_revision.0 as i64 != stored_revision + 1 {
                        return Err(ShenkoError::conflict(format!(
                            "task {} revision conflict: stored {stored_revision}, incoming {}",
                            task.task_id, task.record_revision.0
                        )));
                    }
                    tx.execute(
                        "UPDATE tasks SET record_revision=?2, data=?3, updated_commit_seq=?4, title=?6
                         WHERE task_id=?1 AND record_revision=?5",
                        params![
                            task.task_id.to_string(),
                            task.record_revision.0 as i64,
                            json,
                            seq.0 as i64,
                            stored_revision,
                            task.title(),
                        ],
                    )
                    .map_err(|e| ShenkoError::storage(e.to_string()))?;
                }
            }
            updated.push(UpdatedEntity {
                entity_id: task.task_id,
                record_revision: task.record_revision,
            });
        }

        for op in &batch.operation_upserts {
            let json =
                serde_json::to_string(op).map_err(|e| ShenkoError::storage(e.to_string()))?;
            let stored: Option<(i64, String)> = tx
                .query_row(
                    "SELECT record_revision, data FROM operations WHERE operation_id=?1",
                    params![op.operation_id.to_string()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|e| ShenkoError::storage(e.to_string()))?;
            match stored {
                None => {
                    tx.execute(
                        "INSERT INTO operations (operation_id, record_revision, data, updated_commit_seq)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![
                            op.operation_id.to_string(),
                            op.record_revision.0 as i64,
                            json,
                            seq.0 as i64,
                        ],
                    )
                    .map_err(|e| ShenkoError::storage(e.to_string()))?;
                }
                Some((_, stored_json)) if stored_json == json => {}
                Some((stored_revision, stored_json)) => {
                    // An operation whose effect outcome is already recorded
                    // is terminal: never rewritten, even by a successor
                    // revision (the recorded effect is final).
                    let stored_resolved = serde_json::from_str::<
                        shenko_types::operation::OperationRecord,
                    >(&stored_json)
                    .map(|stored| {
                        stored.outcome.is_some()
                            && stored.state == shenko_types::operation::OperationState::Resolved
                    })
                    .unwrap_or(false);
                    if stored_resolved {
                        return Err(ShenkoError::conflict(format!(
                            "resolved operation {} is never rewritten",
                            op.operation_id
                        )));
                    }
                    if op.record_revision.0 as i64 != stored_revision + 1 {
                        return Err(ShenkoError::conflict(format!(
                            "operation {} revision conflict: stored {stored_revision}, incoming {}",
                            op.operation_id, op.record_revision.0
                        )));
                    }
                    tx.execute(
                        "UPDATE operations SET record_revision=?2, data=?3, updated_commit_seq=?4
                         WHERE operation_id=?1 AND record_revision=?5",
                        params![
                            op.operation_id.to_string(),
                            op.record_revision.0 as i64,
                            json,
                            seq.0 as i64,
                            stored_revision,
                        ],
                    )
                    .map_err(|e| ShenkoError::storage(e.to_string()))?;
                }
            }
        }

        for att in &batch.attempt_upserts {
            let json =
                serde_json::to_string(att).map_err(|e| ShenkoError::storage(e.to_string()))?;
            let stored: Option<String> = tx
                .query_row(
                    "SELECT data FROM attempts WHERE attempt_id=?1",
                    params![att.attempt_id.to_string()],
                    |row| row.get(0),
                )
                .optional()
                .map_err(|e| ShenkoError::storage(e.to_string()))?;
            match stored {
                None => {
                    // Append-only: the armed/dispatch fact keeps its original
                    // identity; a later observation is new evidence, not an
                    // edit of the attempt fact.
                    tx.execute(
                        "INSERT INTO attempts (attempt_id, operation_id, data, updated_commit_seq)
                         VALUES (?1, ?2, ?3, ?4)",
                        params![
                            att.attempt_id.to_string(),
                            att.operation_id.to_string(),
                            json,
                            seq.0 as i64,
                        ],
                    )
                    .map_err(|e| ShenkoError::storage(e.to_string()))?;
                }
                Some(stored_json) if stored_json == json => {}
                Some(_) => {
                    return Err(ShenkoError::conflict(format!(
                        "attempt {} already holds a different fact",
                        att.attempt_id
                    )));
                }
            }
        }

        for ev in &mut batch.evidence_upserts {
            // Receipt admission (SPEC X04): one fact per receipt
            // identity and per producer-declared source event scope. An
            // identical replay binds to the first durable receipt, never a
            // competing fact; a different original under either identity is
            // RECEIPT_KEY_CONFLICT and is preserved by `commit`, never folded
            // into this operation's evidence.
            match crate::receipt_admission::decide(&tx, ev)
                .map_err(|e| ShenkoError::storage(e.to_string()))?
            {
                crate::receipt_admission::Admission::New => {}
                crate::receipt_admission::Admission::Replay { receipt_id } => {
                    updated.push(UpdatedEntity {
                        entity_id: receipt_id,
                        record_revision: shenko_types::ids::RecordRevision(0),
                    });
                    continue;
                }
                crate::receipt_admission::Admission::Conflict(conflict) => {
                    return Err(crate::receipt_admission::key_conflict_error(ev, &conflict));
                }
            }
            // Receipts are append-only; the admission above already refused a
            // different fact under an existing identity. The admission commit
            // belongs to this Store, never to the caller. Replay continued
            // above, preserving the first receipt's coordinate unchanged.
            ev.received_commit = commit_ref;
            let json =
                serde_json::to_string(ev).map_err(|e| ShenkoError::storage(e.to_string()))?;
            tx.execute(
                "INSERT INTO evidence_receipts (receipt_id, operation_id, data, updated_commit_seq)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    ev.receipt_id.to_string(),
                    ev.operation_id.map(|id| id.to_string()),
                    json,
                    seq.0 as i64,
                ],
            )
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
            // E1 closure: the owning operation's evidence cursor advances with
            // the receipt in the same commit.
            if let Some(operation_id) = ev.operation_id {
                let op_row: Option<(i64, String)> = tx
                    .query_row(
                        "SELECT record_revision, data FROM operations WHERE operation_id=?1",
                        params![operation_id.to_string()],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(|e| ShenkoError::storage(e.to_string()))?;
                if let Some((op_revision, op_json)) = op_row {
                    let mut operation: shenko_types::operation::OperationRecord =
                        serde_json::from_str(&op_json)
                            .map_err(|e| ShenkoError::storage(e.to_string()))?;
                    // The cursor marks the commit through which this
                    // operation's evidence is folded; the newest admission
                    // advances it monotonically. A resolved operation already
                    // holds its final fact: its evidence cursor is never
                    // rewritten, the receipt itself stays durable.
                    let resolved = operation.outcome.is_some()
                        && operation.state == shenko_types::operation::OperationState::Resolved;
                    if !resolved && operation.evidence_through != Some(commit_ref) {
                        operation.evidence_through = Some(commit_ref);
                        operation.record_revision = operation.record_revision.next();
                        let operation_json = serde_json::to_string(&operation)
                            .map_err(|e| ShenkoError::storage(e.to_string()))?;
                        tx.execute(
                            "UPDATE operations SET record_revision=?2, data=?3, updated_commit_seq=?4
                             WHERE operation_id=?1 AND record_revision=?5",
                            params![
                                operation_id.to_string(),
                                operation.record_revision.0 as i64,
                                operation_json,
                                seq.0 as i64,
                                op_revision,
                            ],
                        )
                        .map_err(|e| ShenkoError::storage(e.to_string()))?;
                    }
                }
            }
        }

        for ie in &batch.inbox_event_upserts {
            // Raw deliveries are append-only facts: an identical replay is a
            // no-op, a different fact under an existing event identity is a
            // typed conflict — never a silently ignored row.
            let insert = tx.execute(
                "INSERT INTO inbox_events (event_id, agent_id, kind, source, consumed, data)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5)",
                params![
                    ie.event_id.to_string(),
                    ie.agent_id.to_string(),
                    ie.kind,
                    ie.source,
                    ie.payload_json,
                ],
            );
            match insert {
                Ok(_) => {}
                Err(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error {
                        code: rusqlite::ErrorCode::ConstraintViolation,
                        ..
                    },
                    _,
                )) => {
                    let stored: Option<(String, String, String, String)> = tx
                        .query_row(
                            "SELECT agent_id, kind, source, data FROM inbox_events WHERE event_id=?1",
                            params![ie.event_id.to_string()],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                        )
                        .optional()
                        .map_err(|e| ShenkoError::storage(e.to_string()))?;
                    if stored
                        .as_ref()
                        .is_none_or(|(agent, kind, source, data)| {
                            agent != &ie.agent_id.to_string()
                                || kind != &ie.kind
                                || source != &ie.source
                                || data != &ie.payload_json
                        })
                    {
                        return Err(ShenkoError::conflict(format!(
                            "inbox event {} already holds a different fact",
                            ie.event_id
                        )));
                    }
                }
                Err(error) => return Err(ShenkoError::storage(error.to_string())),
            }
            updated.push(UpdatedEntity {
                entity_id: ie.event_id,
                record_revision: shenko_types::ids::RecordRevision(0),
            });
        }

        // Raw session truth is append-only: a replay of the same fact is a
        // no-op, a different fact under an existing id or seq is a conflict
        // that rolls the whole batch back, never a silently ignored row.
        for rs in &batch.raw_session_upserts {
            crate::raw_session::write_raw_session(&tx, rs)?;
            updated.push(UpdatedEntity {
                entity_id: rs.session_id,
                record_revision: shenko_types::ids::RecordRevision(0),
            });
        }

        for se in &batch.session_event_upserts {
            crate::raw_session::write_session_event(&tx, se)?;
            updated.push(UpdatedEntity {
                entity_id: se.event_id,
                record_revision: shenko_types::ids::RecordRevision(0),
            });
        }

        // record commit in ledger log
        self.record_commit(&tx, seq, updated.len())?;

        tx.commit()
            .map_err(|e| ShenkoError::storage(e.to_string()))?;

        Ok(CommitReceipt {
            commit_ref,
            durability_profile: DurabilityProfile::PowerLossLocal,
            store_incarnation: self.incarnation,
            updated,
            sealed_objects: Vec::new(),
        })
    }

    /// One admission line for ordinary commits, subject/memory writes and T1/E1.
    /// Failure is published before queued writers can enter. Pessimistic closure
    /// also leaves the handle failed if a writer unwinds. Never hold over I/O.
    pub(crate) fn with_mutation<T, E: From<ShenkoError>>(
        &self,
        write: impl FnOnce() -> Result<T, E>,
        storage_failure: impl FnOnce(&E) -> bool,
    ) -> Result<T, E> {
        self.with_mutation_under(None, write, storage_failure)
    }

    pub(crate) fn acquire_cas_publication(&self) -> Result<crate::roots::CasWriteLease, ShenkoError> {
        crate::roots::CasWriteLease::acquire(&self.cas_base)
            .map_err(|error| ShenkoError::storage(format!("CAS write lease: {error}")))
    }

    pub(crate) fn acquire_installation(&self, selected: bool) -> Result<Option<InstallationPermit>, ShenkoError> {
        let Some((domain, _, _)) = &self.installation else { return Ok(None); };
        let permit = domain.acquire().map_err(crate::store::storage_error)?;
        if selected { self.check_selected_installation(&permit)?; }
        Ok(Some(permit))
    }

    pub(crate) fn check_selected_installation(&self, permit: &InstallationPermit) -> Result<(), ShenkoError> {
        self.check_installation_selection(permit, true)
    }

    fn check_installation_selection(&self, permit: &InstallationPermit, runtime: bool) -> Result<(), ShenkoError> {
        let Some((domain, db, cas)) = &self.installation else { return Ok(()); };
        permit.validate(domain).map_err(crate::store::storage_error)?;
        let validate = || -> anyhow::Result<()> {
            let physical_db = db.canonicalize()?;
            let slot = physical_db.parent().ok_or_else(|| anyhow::anyhow!("database slot is absent"))?;
            let root = domain.root();
            if slot != root && slot.parent() != Some(root.join("versions").as_path()) {
                anyhow::ensure!(runtime, "availability fork requires a physical runtime slot");
                // A data-only store can share a CAS before any software slot
                // exists. It still holds the SAME physical permit; location
                // alone must never demote a copied/retired runtime to data-only.
                for name in ["shenko.db", "versions", "current-slot"] {
                    match std::fs::symlink_metadata(root.join(name)) {
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error.into()),
                        Ok(_) => anyhow::bail!("detached database belongs to a managed installation"),
                    }
                }
                let conn = self.conn.lock();
                let bound: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM activation_selectors)
                         OR EXISTS(SELECT 1 FROM activation_records)
                         OR EXISTS(SELECT 1 FROM subject_branch_heads)
                         OR EXISTS(SELECT 1 FROM subject_genesis)
                         OR EXISTS(SELECT 1 FROM bootstrap_records)
                         OR EXISTS(SELECT 1 FROM local_installation_provisioning)",
                    [], |row| row.get(0),
                )?;
                anyhow::ensure!(!bound, "detached database retains runtime installation bindings");
                return Ok(());
            }
            let selected = match std::fs::read(root.join("current-slot")) {
                Ok(bytes) => {
                    let pointer: serde_json::Value = serde_json::from_slice(&bytes)?;
                    anyhow::ensure!(pointer["schema_version"] == 1, "unsupported installed route pointer");
                    let path = pointer["slot_dir"].as_str().ok_or_else(|| anyhow::anyhow!("invalid installed route pointer"))?;
                    std::path::Path::new(path).canonicalize()?
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => root.to_path_buf(),
                Err(error) => return Err(error.into()),
            };
            anyhow::ensure!(selected == root || selected.parent() == Some(root.join("versions").as_path()),
                "selected writer is outside this installation");
            anyhow::ensure!(slot == selected, "writer belongs to a retired or unselected installation slot");
            if !runtime { return Ok(()); }
            let conn = self.conn.lock();
            let agents = {
                let mut statement = conn.prepare("SELECT agent_id FROM activation_selectors")?;
                statement.query_map([], |row| row.get::<_, String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for agent in agents {
                let agent = agent.parse()?;
                crate::context_windows::verify_selected_context_slot(&conn, agent, db, root, cas)?;
                let (head, _) = crate::store::read_subject(&conn, agent)?;
                anyhow::ensure!(head.mode != shenko_types::subject::SubjectMode::Handoff,
                    "retired handoff writer cannot admit fresh work");
            }
            Ok(())
        };
        validate().map_err(|error| shenko_types::authority::authority_fenced(format!("installation writer is not current: {error:#}")))
    }

    /// Only the exact first imported-subject fork may replace its foreign
    /// bootstrap route. The caller must verify that proof in its transaction;
    /// physical selection is still required under the original source permit.
    pub(crate) fn with_imported_fork_mutation_under<T, E: From<ShenkoError>>(
        &self, permit: &InstallationPermit, write: impl FnOnce() -> Result<T, E>,
        storage_failure: impl FnOnce(&E) -> bool,
    ) -> Result<T, E> {
        if self.installation.is_none() {
            return Err(shenko_types::authority::authority_fenced(
                "imported fork requires a real installed Store").into());
        }
        self.check_installation_selection(permit, false)?;
        self.with_installation_mutation(Some(permit), false, write, storage_failure)
    }

    /// Borrow the source reservation's original physical permit. Acquiring a
    /// second descriptor here would deadlock behind our own Node transaction.
    pub(crate) fn with_mutation_under<T, E: From<ShenkoError>>(
        &self, permit: Option<&InstallationPermit>, write: impl FnOnce() -> Result<T, E>,
        storage_failure: impl FnOnce(&E) -> bool,
    ) -> Result<T, E> {
        self.with_installation_mutation(permit, true, write, storage_failure)
    }

    /// Write local rows that can be rebuilt, if nothing else holds the store
    /// now. It keeps every exclusion of an ordinary mutation and waits for
    /// none of them, so a caller that may be cancelled can use it. Returns
    /// false when the store was busy; nothing was written then.
    pub(crate) fn try_local_mutation(
        &self, write: impl FnOnce(&rusqlite::Transaction<'_>) -> rusqlite::Result<()>,
    ) -> Result<bool, ShenkoError> {
        let lease = |error| ShenkoError::storage(format!("CAS write lease: {error:#}"));
        let Some(_publication) = crate::roots::CasWriteLease::try_acquire(&self.cas_base).map_err(lease)? else {
            return Ok(false);
        };
        let _permit = match &self.installation {
            None => None,
            Some((domain, _, _)) => match domain.try_acquire().map_err(crate::store::storage_error)? {
                Some(permit) => Some(permit),
                None => return Ok(false),
            },
        };
        let Some(mut open) = self.mutation_open.try_lock() else { return Ok(false) };
        if !*open {
            return Err(ShenkoError::storage("writer closed; reopen and query original operation"));
        }
        let Some(mut conn) = self.conn.try_lock() else { return Ok(false) };
        // Another process may hold the database.
        let waited: std::time::Duration = std::time::Duration::from_millis(
            conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0)).map_err(crate::store::storage_error)?);
        conn.busy_timeout(std::time::Duration::ZERO).map_err(crate::store::storage_error)?;
        *open = false;
        let result = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .and_then(|tx| { write(&tx)?; tx.commit() });
        let restored = conn.busy_timeout(waited);
        use rusqlite::ErrorCode;
        let code = result.as_ref().err().and_then(rusqlite::Error::sqlite_error_code);
        // The writer closes only when the database itself is in doubt, not
        // for rows that were taken back completely.
        *open = conn.is_autocommit() && restored.is_ok() && !matches!(code,
            Some(ErrorCode::SystemIoFailure | ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase));
        if *open && matches!(code, Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)) { return Ok(false); }
        result.map(|()| true).map_err(crate::store::storage_error)
    }

    /// Historical receipts and same-installation migration still serialize,
    /// but selection is not a prerequisite for preserving original facts.
    pub(crate) fn with_factual_mutation<T, E: From<ShenkoError>>(
        &self, write: impl FnOnce() -> Result<T, E>, storage_failure: impl FnOnce(&E) -> bool,
    ) -> Result<T, E> {
        self.with_installation_mutation(None, false, write, storage_failure)
    }

    /// The caller retains this exact, physically bound CAS lease before its
    /// physical/import/SQL exclusions. Never acquire another lease here.
    pub(crate) fn with_maintenance_mutation_owned_under<T, E: From<ShenkoError>>(
        &self, publication: &crate::roots::CasWriteLease,
        permit: Option<&InstallationPermit>, write: impl FnOnce() -> Result<T, E>,
        storage_failure: impl FnOnce(&E) -> bool,
    ) -> Result<T, E> {
        self.with_owned_installation_mutation(publication, permit, false, write, storage_failure)
    }

    fn with_installation_mutation<T, E: From<ShenkoError>>(
        &self, borrowed: Option<&InstallationPermit>, selected: bool,
        write: impl FnOnce() -> Result<T, E>, storage_failure: impl FnOnce(&E) -> bool,
    ) -> Result<T, E> {
        let write_lease = crate::roots::CasWriteLease::acquire(&self.cas_base)
            .map_err(|error| ShenkoError::storage(format!("CAS write lease: {error}")))?;
        self.with_owned_installation_mutation(&write_lease, borrowed, selected, write, storage_failure)
    }

    pub(crate) fn with_owned_installation_mutation<T, E: From<ShenkoError>>(
        &self, publication: &crate::roots::CasWriteLease,
        borrowed: Option<&InstallationPermit>, selected: bool,
        write: impl FnOnce() -> Result<T, E>, storage_failure: impl FnOnce(&E) -> bool,
    ) -> Result<T, E> {
        publication.validate_cas(&self.cas_base)
            .map_err(|error| ShenkoError::storage(format!("CAS publication custody: {error:#}")))?;
        let owned = if borrowed.is_none() { self.acquire_installation(selected)? } else { None };
        {
            let permit = borrowed.or(owned.as_ref());
            if let Some((domain, _, _)) = &self.installation {
                let permit = permit.ok_or_else(|| ShenkoError::storage("installed mutation requires its physical permit"))?;
                permit.validate(domain).map_err(crate::store::storage_error)?;
                // A permit acquired just above was already checked against the
                // selection under the same lock; only a borrowed one needs it.
                if selected && owned.is_none() { self.check_selected_installation(permit)?; }
            }
        }
        let mut open = self.mutation_open.lock();
        if !*open {
            return Err(
                ShenkoError::storage("writer closed; reopen and query original operation").into(),
            );
        }
        *open = false;
        // Arm the owned permit so a slow closure can release it during its
        // durable commit. A closure that does not release it keeps the permit
        // until this mutation completes; the cleanup guard below drops any
        // remainder on both normal return and unwinding.
        ARMED_COMMIT_PERMIT.with(|slot| *slot.borrow_mut() = owned);
        let cleanup = ArmedCommitPermitCleanup;
        let result = write();
        drop(cleanup);
        if result.as_ref().err().is_none_or(|e| !storage_failure(e)) {
            *open = true;
        }
        result
    }

    /// Release the armed owned installation permit during a durable commit. A
    /// slow write closure calls this immediately before `tx.commit()` so the
    /// exclusive file permit does not block the bounded renewal while SQLite
    /// finishes the fsync. Hold the returned guard until the commit completes.
    /// The SQLite transaction still excludes other writers on this database,
    /// and ownership, expiry and cancellation semantics are unchanged.
    pub(crate) fn release_permit_for_commit(&self) -> Option<InstallationCommit> {
        ARMED_COMMIT_PERMIT.with(|slot| slot.borrow_mut().take().map(InstallationPermit::release_for_commit))
    }

    pub(crate) fn close_writer(&self) {
        *self.mutation_open.lock() = false;
    }

    pub fn writer_is_open(&self) -> bool { *self.mutation_open.lock() }

    pub fn ledger_id(&self) -> EntityId {
        self.ledger_id
    }
}

#[cfg(test)]
mod commit_log_tests {
    use super::*;

    #[test]
    fn a_spelled_commit_log_reads_the_same_after_the_move() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE commit_log (id INTEGER PRIMARY KEY AUTOINCREMENT, ledger_id TEXT NOT NULL, seq INTEGER NOT NULL,
                incarnation TEXT NOT NULL, entity_count INTEGER NOT NULL DEFAULT 0, created_at TEXT NOT NULL DEFAULT (datetime('now')), UNIQUE (ledger_id, seq));
            CREATE INDEX idx_commit_sequence ON commit_log(seq);
            INSERT INTO commit_log(ledger_id,seq,incarnation,entity_count,created_at) VALUES
                ('L',1,'a',1,'2026-12-01 10:00:00'),('L',2,'a',4,'2026-12-01 10:00:01'),('L',3,'b',0,'2026-12-24 08:03:20');").unwrap();
        let read = || conn.prepare("SELECT ledger_id||' '||seq||' '||incarnation||' '||entity_count||' '||created_at FROM commit_log ORDER BY id").unwrap()
            .query_map([], |row| row.get::<_, String>(0)).unwrap().collect::<rusqlite::Result<Vec<_>>>().unwrap();
        let before = read();
        initialize_commit_log(&conn).unwrap();
        initialize_commit_log(&conn).unwrap();
        assert_eq!(read(), before);
        conn.execute("INSERT INTO commit_log (ledger_id, seq, incarnation, entity_count) VALUES ('L',4,'c',2)", []).unwrap();
        assert!(conn.execute("INSERT INTO commit_log (ledger_id, seq, incarnation, entity_count) VALUES ('L',4,'c',2)", []).is_err());
        // The next sequence is read before every write: it must stay one seek.
        let plan: Vec<String> = conn.prepare("EXPLAIN QUERY PLAN SELECT COALESCE(MAX(seq),0)+1 FROM commit_log").unwrap()
            .query_map([], |row| row.get(3)).unwrap().collect::<rusqlite::Result<_>>().unwrap();
        assert!(plan.iter().all(|step| step.starts_with("SEARCH")), "{plan:?}");
    }
}

#[cfg(test)]
mod release_commit_tests {
    use super::*;
    use crate::store::Store;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// The production mutation path (`with_mutation`, which the slow output-part
    /// writes use) arms its owned physical permit and releases it for the
    /// durable commit, so a bounded renewal observer acquires it meanwhile
    /// instead of blocking behind the fsync for the whole window.
    #[test]
    fn production_mutation_releases_its_permit_for_a_bounded_observer() {
        let dir = std::env::temp_dir().join(format!("shenko-release-{}", EntityId::new()));
        std::fs::create_dir_all(dir.join("cas")).unwrap();
        let store = Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap();
        let observer = InstallationDomain::open(&dir).unwrap();
        let ledger = Arc::clone(&store.ledger);
        let observed = Arc::new(AtomicBool::new(false));
        let probe = Arc::clone(&observed);
        let armed_ledger = Arc::clone(&ledger);
        let result: Result<(), ShenkoError> = ledger.with_mutation(
            move || {
                // The same call the slow write closures make right before commit.
                let guard = armed_ledger.release_permit_for_commit();
                assert!(guard.is_some(), "the owned mutation permit must be armed");
                let guard = guard.unwrap();
                // A bounded observer (the renewal) must acquire while the phase is open.
                if observer.try_acquire().unwrap().is_some() {
                    probe.store(true, Ordering::SeqCst);
                }
                drop(guard);
                Ok(())
            },
            |_| true,
        );
        result.unwrap();
        assert!(observed.load(Ordering::SeqCst),
            "bounded renewal must acquire the permit during the commit phase");
        drop(ledger);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// A panicking owned mutation must not leave the armed physical permit in
    /// the thread-local slot: the cleanup guard clears it during unwinding.
    #[test]
    fn panicking_mutation_clears_the_armed_permit() {
        let dir = std::env::temp_dir().join(format!("shenko-panic-{}", EntityId::new()));
        std::fs::create_dir_all(dir.join("cas")).unwrap();
        let store = Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap();
        let observer = InstallationDomain::open(&dir).unwrap();
        let ledger = Arc::clone(&store.ledger);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = ledger.with_mutation(
                || -> Result<(), ShenkoError> { panic!("write closure panicked") },
                |_| true,
            );
        }));
        assert!(panicked.is_err(), "the write closure must unwind");
        assert!(
            observer.try_acquire().unwrap().is_some(),
            "armed permit must be released during unwinding"
        );
        drop(ledger);
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
