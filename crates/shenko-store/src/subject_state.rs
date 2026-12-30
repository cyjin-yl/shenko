//! Durable commitments the subject made about itself.
//!
//! Two facts live here, both written in the SAME transaction as the S1
//! decision that authored them:
//!
//! * `subject_obligations` — a promise the subject took on. It stays open
//!   until a later committed step completes or cancels it, and it is read
//!   back into every later S0. An obligation is not a scheduler: nothing
//!   here wakes the subject by itself.
//! * `subject_attention_policies` — the subject's own do-not-disturb
//!   decision. It changes input selection only: it never rewrites history,
//!   never grants authority, and an `off` decision without sources and a
//!   review time is refused at S1 admission, not here.

use rusqlite::{OptionalExtension, params};
use serde_json::json;

use shenko_types::error::ShenkoError;
use shenko_types::ids::{BranchId, EntityId};
use shenko_types::inbox::{DND_ENDED_KIND, INTERRUPTION_PAGE_SIZE, SUBJECT_ATTENTION_SOURCE, InboxEvent, InboxEventKind};
use shenko_types::subject::{AttentionPolicy, AttentionState, PendingObligation, StepDecision, SubjectBranchHead, SubjectStep, PolicyKind, ObligationTerminalChange, ObligationTerminalOutcome, ObligationTerminalReceipt, ObligationTerminalState};
use shenko_types::task::TaskResult;
use shenko_types::{commit::CommitRef, output::OutputAction};
use std::collections::HashSet;

use crate::store::Store;

struct AttentionPolicyRow {
    intent_id: String,
    state: String,
    review_after: Option<String>,
    sources: String,
    queue_cursor: Option<i64>,
    phase: Option<String>,
    tasks: Option<String>,
    penetration: Option<String>,
}

struct CurrentAttentionRow {
    intent_id: String,
    step_id: String,
    state: String,
    sources: String,
    review_after: Option<String>,
    reason: String,
    phase: Option<String>,
    tasks: Option<String>,
    penetration: Option<String>,
}

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS subject_obligations(
 obligation_id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, step_id TEXT NOT NULL,
 origin_event_id TEXT, description TEXT NOT NULL, depends_on_task_id TEXT,
 resume_condition TEXT NOT NULL, due_at TEXT, state TEXT NOT NULL,
 decision_ref TEXT NOT NULL, created_seq INTEGER NOT NULL, updated_seq INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS subject_obligations_open
 ON subject_obligations(agent_id,state,created_seq,obligation_id);
CREATE INDEX IF NOT EXISTS subject_obligations_due
 ON subject_obligations(agent_id,julianday(due_at),obligation_id)
 WHERE state='open' AND due_at IS NOT NULL;
CREATE TABLE IF NOT EXISTS subject_attention_policies(
 intent_id TEXT PRIMARY KEY, agent_id TEXT NOT NULL, step_id TEXT NOT NULL,
 state TEXT NOT NULL, sources TEXT NOT NULL, reason TEXT NOT NULL,
 review_after TEXT, decision_ref TEXT NOT NULL, queue_cursor INTEGER,
 phase TEXT, tasks TEXT, penetration TEXT,
 created_seq INTEGER NOT NULL, updated_seq INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS subject_attention_agent
 ON subject_attention_policies(agent_id,created_seq,intent_id);
-- Rebuildable execution invalidation index, never an execution authority.
-- Only the newest revision per binding is retained; no duplicate event log.
CREATE TABLE IF NOT EXISTS context_execution_clock(
 singleton INTEGER PRIMARY KEY CHECK(singleton=1), revision INTEGER NOT NULL);
INSERT OR IGNORE INTO context_execution_clock(singleton,revision) VALUES(1,0);
CREATE TABLE IF NOT EXISTS context_execution_revisions(
 binding_id TEXT PRIMARY KEY NOT NULL, revision INTEGER NOT NULL);
CREATE INDEX IF NOT EXISTS context_execution_revision
 ON context_execution_revisions(revision,binding_id);
CREATE TRIGGER IF NOT EXISTS context_revision_subject_intents_insert AFTER INSERT ON subject_intents BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT NEW.intent_id,revision FROM context_execution_clock WHERE singleton=1 AND NEW.intent_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_subject_intents_update AFTER UPDATE ON subject_intents BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT NEW.intent_id,revision FROM context_execution_clock WHERE singleton=1 AND NEW.intent_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_subject_intents_delete AFTER DELETE ON subject_intents BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT OLD.intent_id,revision FROM context_execution_clock WHERE singleton=1 AND OLD.intent_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_tasks_insert AFTER INSERT ON tasks BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT NEW.task_id,revision FROM context_execution_clock WHERE singleton=1 AND NEW.task_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_tasks_update AFTER UPDATE ON tasks BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT NEW.task_id,revision FROM context_execution_clock WHERE singleton=1 AND NEW.task_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_tasks_delete AFTER DELETE ON tasks BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT OLD.task_id,revision FROM context_execution_clock WHERE singleton=1 AND OLD.task_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_memory_intents_insert AFTER INSERT ON memory_intents BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT NEW.intent_id,revision FROM context_execution_clock WHERE singleton=1 AND NEW.intent_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_memory_intents_update AFTER UPDATE ON memory_intents BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT NEW.intent_id,revision FROM context_execution_clock WHERE singleton=1 AND NEW.intent_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_memory_intents_delete AFTER DELETE ON memory_intents BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT OLD.intent_id,revision FROM context_execution_clock WHERE singleton=1 AND OLD.intent_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_task_results_insert AFTER INSERT ON task_results BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT NEW.task_id,revision FROM context_execution_clock WHERE singleton=1 AND NEW.task_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_task_results_update AFTER UPDATE ON task_results BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT NEW.task_id,revision FROM context_execution_clock WHERE singleton=1 AND NEW.task_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_task_results_delete AFTER DELETE ON task_results BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT OLD.task_id,revision FROM context_execution_clock WHERE singleton=1 AND OLD.task_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_operations_insert AFTER INSERT ON operations BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT NEW.operation_id,revision FROM context_execution_clock WHERE singleton=1 AND NEW.operation_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT json_extract(NEW.data,'$.task_id'),revision FROM context_execution_clock WHERE singleton=1 AND json_extract(NEW.data,'$.task_id') IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_operations_update AFTER UPDATE ON operations BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT NEW.operation_id,revision FROM context_execution_clock WHERE singleton=1 AND NEW.operation_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT json_extract(NEW.data,'$.task_id'),revision FROM context_execution_clock WHERE singleton=1 AND json_extract(NEW.data,'$.task_id') IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
CREATE TRIGGER IF NOT EXISTS context_revision_operations_delete AFTER DELETE ON operations BEGIN
 UPDATE context_execution_clock SET revision=revision+1 WHERE singleton=1;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT OLD.operation_id,revision FROM context_execution_clock WHERE singleton=1 AND OLD.operation_id IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
 INSERT INTO context_execution_revisions(binding_id,revision)
 SELECT json_extract(OLD.data,'$.task_id'),revision FROM context_execution_clock WHERE singleton=1 AND json_extract(OLD.data,'$.task_id') IS NOT NULL
 ON CONFLICT(binding_id) DO UPDATE SET revision=excluded.revision;
END;
"#;

fn normalize_trigger_sql(sql: &str) -> String {
    let normalized = sql.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = normalized.trim_end_matches(';').trim_end();
    if let Some(rest) = trimmed.strip_prefix("CREATE TRIGGER IF NOT EXISTS ") {
        format!("CREATE TRIGGER {rest}")
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn canonical_projection_trigger(name: &str, tbl_name: &str, sql: &str) -> bool {
    let target = normalize_trigger_sql(sql);
    SCHEMA.split("END;").any(|chunk| {
        let Some(pos) = chunk.find("CREATE TRIGGER ") else {
            return false;
        };
        let canonical = normalize_trigger_sql(&format!("{}END;", &chunk[pos..]));
        let mut parts = canonical.split_whitespace();
        matches!(
            (
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
                parts.next(),
            ),
            (
                Some("CREATE"),
                Some("TRIGGER"),
                Some(trig_name),
                Some("AFTER"),
                Some(_),
                Some("ON"),
            ) if trig_name == name && parts.next() == Some(tbl_name) && canonical == target
        )
    })
}

fn storage(error: impl std::fmt::Display) -> ShenkoError {
    ShenkoError::storage(error.to_string())
}

fn parse_entity_id(value: &str) -> Result<EntityId, ShenkoError> {
    value.parse().map_err(storage)
}

/// Stable keyset coordinate for complete obligation retrieval.
#[derive(schemars::JsonSchema, Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObligationCursor {
    pub created_seq: u64,
    pub obligation_id: EntityId,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ObligationPage {
    pub total_open: u64,
    pub obligations: Vec<PendingObligation>,
    pub next: Option<ObligationCursor>,
}

/// A bounded local due scan keeps its initial row watermark, so newly
/// created/imported promises cannot prevent this sweep from reaching its end.
/// It is transient scan state, never a replicated fact or acknowledgement.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct DueObligationCursor {
    pub due_at: chrono::DateTime<chrono::Utc>,
    pub obligation_id: EntityId,
    pub through_rowid: i64,
}

#[derive(Debug, Clone)]
pub struct DueObligationPage {
    pub obligations: Vec<PendingObligation>,
    pub next: Option<DueObligationCursor>,
}

#[derive(Debug, Clone)]
pub struct ObligationFrontier {
    pub total_open: u64,
    pub rotation_start: u64,
    pub obligations: Vec<PendingObligation>,
}

impl ObligationFrontier {
    /// Bind the bounded page before the prompt budget removes any tail items.
    pub fn digest(&self) -> Result<shenko_types::object::Digest, ShenkoError> {
        Ok(shenko_types::object::Digest::blake3(&serde_json::to_vec(&(
            self.total_open, self.rotation_start, &self.obligations,
        ))?))
    }
}

/// Default bounded page for the obligation frontier sealed into S0. The seal's
/// admission check re-reads through the same constant so projection and CAS
/// compare the identical page.
pub const OBLIGATION_FRONTIER_ITEMS: usize = 12;

/// Structured references only affect presentation of already-owned facts.
/// They neither execute an action nor grant authority. Native task results
/// have already been authenticated against T2 by stage_input above.
pub fn obligation_references(events: &[InboxEvent]) -> Vec<EntityId> {
    let mut ids = Vec::new();
    for event in events {
        let id = match (&event.kind, event.source.as_str()) {
            (InboxEventKind::SelfWake, shenko_types::inbox::SUBJECT_WAKE_SOURCE) =>
                event.payload.get("obligation_id").cloned(),
            (InboxEventKind::TaskResult, "native-child") => serde_json::from_value::<TaskResult>(event.payload.clone()).ok()
                .and_then(|result| result.result).and_then(|result| result.get("obligation_id").cloned()),
            _ => None,
        };
        if let Some(id) = id.and_then(|id| serde_json::from_value::<EntityId>(id).ok())
            && !ids.contains(&id) { ids.push(id); }
    }
    ids
}

type ObligationRow = (ObligationCursor, PendingObligation);

fn obligation_rows(conn: &rusqlite::Connection, suffix: &str, params: impl rusqlite::Params)
    -> Result<Vec<ObligationRow>, ShenkoError> {
    let sql = format!("SELECT obligation_id,description,depends_on_task_id,resume_condition,origin_event_id,due_at,created_seq FROM subject_obligations {suffix}");
    let mut statement = conn.prepare(&sql).map_err(storage)?;
    let raw = statement.query_map(params, |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
        row.get::<_, Option<String>>(2)?, row.get::<_, String>(3)?, row.get::<_, Option<String>>(4)?,
        row.get::<_, Option<String>>(5)?, row.get::<_, u64>(6)?)))
        .map_err(storage)?.collect::<rusqlite::Result<Vec<_>>>().map_err(storage)?;
    raw.into_iter().map(|(id, description, depends, resume_condition, origin, due, created_seq)| {
        let obligation_id = parse_entity_id(&id)?;
        Ok((ObligationCursor { created_seq, obligation_id }, PendingObligation {
            obligation_id, description, resume_condition,
            depends_on_task_id: depends.as_deref().map(parse_entity_id).transpose()?,
            origin_event_id: origin.as_deref().map(parse_entity_id).transpose()?,
            due_at: due.as_deref().map(parse_timestamp).transpose()?,
        }))
    }).collect()
}

impl Store {
    /// A local invalidation watermark and the bindings changed since it.
    /// This index follows actual SQLite writes (including imported/recovered
    /// rows); callers still read authoritative execution facts for each hit.
    /// `None` starts a fresh cache without scanning historical invalidations.
    pub fn context_execution_changes(
        &self,
        since: Option<u64>,
    ) -> Result<(u64, Vec<String>), ShenkoError> {
        let conn = self.ledger.conn.lock();
        Self::execution_changes(&conn, since, false)
    }

    /// Admission-grade watermark read for the seal's CAS transaction, where
    /// locking the connection directly would deadlock. Unlike the cache read,
    /// a sealed watermark ABOVE the live clock fails closed: the execution
    /// facts regressed (for example the database was restored from an older
    /// copy), so the seal cannot be trusted to describe current facts.
    pub fn context_execution_changes_tx(
        &self,
        tx: &rusqlite::Transaction<'_>,
        since: Option<u64>,
    ) -> Result<(u64, Vec<String>), ShenkoError> {
        Self::execution_changes(tx, since, true)
    }

    fn execution_changes(
        conn: &rusqlite::Connection,
        since: Option<u64>,
        fail_closed_on_rollback: bool,
    ) -> Result<(u64, Vec<String>), ShenkoError> {
        let revision: u64 = conn.query_row(
            "SELECT revision FROM context_execution_clock WHERE singleton=1", [], |row| row.get(0),
        ).map_err(storage)?;
        let Some(since) = since.filter(|since| *since != revision) else {
            return Ok((revision, Vec::new()));
        };
        if since > revision {
            if fail_closed_on_rollback {
                return Err(ShenkoError::ResnapshotRequired {
                    reason: format!("execution clock rolled back below sealed watermark {since} (current {revision})"),
                });
            }
            return Ok((revision, Vec::new()));
        }
        let mut statement = conn.prepare(
            "SELECT binding_id FROM context_execution_revisions WHERE revision>?1 AND revision<=?2 ORDER BY revision,binding_id"
        ).map_err(storage)?;
        let changed = statement.query_map(params![since, revision], |row| row.get(0))
            .map_err(storage)?.collect::<rusqlite::Result<Vec<String>>>().map_err(storage)?;
        Ok((revision, changed))
    }

    /// The obligations this subject is still carrying. They are read back
    /// into every later S0 until a later committed step completes or
    /// cancels them.
    pub fn open_subject_obligations(
        &self,
        agent_id: EntityId,
    ) -> Result<Vec<PendingObligation>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT obligation_id,description,depends_on_task_id,resume_condition,
                        origin_event_id,due_at
                 FROM subject_obligations WHERE agent_id=?1 AND state='open'
                 ORDER BY created_seq,obligation_id",
            )
            .map_err(storage)?;
        let rows = stmt
            .query_map(params![agent_id.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            })
            .map_err(storage)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage)?;
        rows.into_iter()
            .map(
                |(id, description, depends, resume, origin, due)| {
                    Ok(PendingObligation {
                        obligation_id: parse_entity_id(&id)?,
                        description,
                        depends_on_task_id: depends
                            .as_deref()
                            .map(parse_entity_id)
                            .transpose()?,
                        resume_condition: resume,
                        origin_event_id: origin.as_deref().map(parse_entity_id).transpose()?,
                        due_at: due
                            .as_deref()
                            .map(parse_timestamp)
                            .transpose()?,
                    })
                },
            )
            .collect()
    }

    /// Complete, bounded live read. A cursor is a keyset coordinate, so
    /// completing an earlier obligation cannot make the next page skip one.
    pub fn subject_obligations_page(&self, agent_id: EntityId, after: Option<&ObligationCursor>, limit: usize)
        -> Result<ObligationPage, ShenkoError> {
        let limit = limit.clamp(1, 50);
        let conn = self.ledger.conn.lock();
        let total_open = conn.query_row("SELECT COUNT(*) FROM subject_obligations WHERE agent_id=?1 AND state='open'",
            [agent_id.to_string()], |row| row.get(0)).map_err(storage)?;
        let mut rows = obligation_rows(&conn,
            "WHERE agent_id=?1 AND state='open' AND (?2 IS NULL OR created_seq>?2 OR (created_seq=?2 AND obligation_id>?3)) ORDER BY created_seq,obligation_id LIMIT ?4",
            params![agent_id.to_string(), after.map(|cursor| cursor.created_seq),
                after.map(|cursor| cursor.obligation_id.to_string()), (limit + 1) as i64])?;
        let next = (rows.len() > limit).then(|| rows[limit - 1].0.clone());
        rows.truncate(limit);
        Ok(ObligationPage { total_open, obligations: rows.into_iter().map(|(_, item)| item).collect(), next })
    }

    /// Only due, open obligations reach the bounded page. The partial date
    /// index avoids loading every undated/future promise on dispatcher ticks;
    /// a keyset range avoids rescanning the earlier pages of a long sweep.
    pub fn due_subject_obligations_page(&self, agent_id: EntityId,
        now: chrono::DateTime<chrono::Utc>, after: Option<&DueObligationCursor>, limit: usize)
        -> Result<DueObligationPage, ShenkoError> {
        let limit = limit.clamp(1, 50);
        let conn = self.ledger.conn.lock();
        let through = match after {
            Some(cursor) => cursor.through_rowid,
            None => conn.query_row("SELECT COALESCE(MAX(rowid),0) FROM subject_obligations", [],
                |row| row.get::<_, i64>(0)).map_err(storage)?,
        };
        let rows = match after {
            Some(cursor) => {
                // SQLite does not turn an expression tuple comparison into
                // the full index lower bound. Split the equal-instant suffix
                // and later-instant range so even many identical due times
                // seek past earlier pages instead of scanning them again.
                let mut rows = obligation_rows(&conn,
                    "WHERE agent_id=?1 AND state='open' AND due_at IS NOT NULL
                       AND julianday(due_at)<=julianday(?2) AND rowid<=?3
                       AND julianday(due_at)=julianday(?4) AND obligation_id>?5
                     ORDER BY obligation_id LIMIT ?6",
                    params![agent_id.to_string(), now.to_rfc3339(), through,
                        cursor.due_at.to_rfc3339(), cursor.obligation_id.to_string(), limit as i64])?;
                let remaining = limit - rows.len();
                if remaining > 0 {
                    rows.extend(obligation_rows(&conn,
                        "WHERE agent_id=?1 AND state='open' AND due_at IS NOT NULL
                           AND julianday(due_at)<=julianday(?2) AND rowid<=?3
                           AND julianday(due_at)>julianday(?4)
                         ORDER BY julianday(due_at),obligation_id LIMIT ?5",
                        params![agent_id.to_string(), now.to_rfc3339(), through,
                            cursor.due_at.to_rfc3339(), remaining as i64])?);
                }
                rows
            },
            None => obligation_rows(&conn,
                "WHERE agent_id=?1 AND state='open' AND due_at IS NOT NULL
                   AND julianday(due_at)<=julianday(?2) AND rowid<=?3
                 ORDER BY julianday(due_at),obligation_id LIMIT ?4",
                params![agent_id.to_string(), now.to_rfc3339(), through, limit as i64])?,
        };
        let next = if rows.len() == limit {
            let body = &rows[limit - 1].1;
            Some(DueObligationCursor { due_at: body.due_at
                .ok_or_else(|| ShenkoError::conflict("due query returned an undated obligation"))?,
                obligation_id: body.obligation_id, through_rowid: through })
        } else { None };
        Ok(DueObligationPage { obligations: rows.into_iter().map(|(_, body)| body).collect(), next })
    }

    /// Full retained body and state, including completed/cancelled records.
    pub fn subject_obligation(&self, agent_id: EntityId, id: EntityId)
        -> Result<Option<(PendingObligation, String)>, ShenkoError> {
        Ok(read_obligation(&self.ledger.conn.lock(), id)?
            .filter(|(owner, _, _)| *owner == agent_id).map(|(_, body, state)| (body, state)))
    }

    /// A bounded working frontier. Explicit references get at most one
    /// quarter of the slots; the durable turn rotates the remaining slots.
    /// Every body stays intact in storage and available through keyset reads.
    pub fn subject_obligation_frontier(&self, agent_id: EntityId, turn: u64,
        preferred: &[EntityId], limit: usize) -> Result<ObligationFrontier, ShenkoError> {
        let conn = self.ledger.conn.lock();
        Self::subject_obligation_frontier_conn(&conn, agent_id, turn, preferred, limit)
    }

    /// Readable from an open transaction so the S0 seal can re-compare the
    /// frontier without deadlocking on the connection.
    pub(crate) fn subject_obligation_frontier_conn(
        conn: &rusqlite::Connection,
        agent_id: EntityId,
        turn: u64,
        preferred: &[EntityId], limit: usize) -> Result<ObligationFrontier, ShenkoError> {
        let limit = limit.clamp(1, 50);
        let total_open: u64 = conn.query_row("SELECT COUNT(*) FROM subject_obligations WHERE agent_id=?1 AND state='open'",
            [agent_id.to_string()], |row| row.get(0)).map_err(storage)?;
        let rotation_start = if total_open == 0 { 0 } else { turn % total_open };
        let mut obligations = Vec::new();
        let mut seen = HashSet::new();
        for id in preferred.iter().take((limit / 4).max(1)) {
            if let Some((owner, body, state)) = read_obligation(conn, *id)?
                && owner == agent_id && state == "open" && seen.insert(*id) {
                obligations.push(body);
            }
        }
        let mut rows = obligation_rows(conn,
            "WHERE agent_id=?1 AND state='open' ORDER BY created_seq,obligation_id LIMIT ?2 OFFSET ?3",
            params![agent_id.to_string(), limit as i64, rotation_start])?;
        if rows.len() < limit && rotation_start > 0 {
            rows.extend(obligation_rows(conn,
                "WHERE agent_id=?1 AND state='open' ORDER BY created_seq,obligation_id LIMIT ?2",
                params![agent_id.to_string(), (limit - rows.len()) as i64])?);
        }
        for (_, body) in rows {
            if obligations.len() == limit { break; }
            if seen.insert(body.obligation_id) { obligations.push(body); }
        }
        Ok(ObligationFrontier { total_open, rotation_start, obligations })
    }

    /// The attention (免打扰) decision currently in force. The newest
    /// committed decision wins; it is never overwritten by arrival order.
    pub fn current_subject_attention(
        &self,
        agent_id: EntityId,
    ) -> Result<Option<AttentionPolicy>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        Self::current_subject_attention_conn(&conn, agent_id)
    }

    /// Readable from an open transaction so the S0 seal can re-compare the
    /// attention decision without deadlocking on the connection.
    pub(crate) fn current_subject_attention_conn(
        conn: &rusqlite::Connection,
        agent_id: EntityId,
    ) -> Result<Option<AttentionPolicy>, ShenkoError> {
        let row: Option<CurrentAttentionRow> = conn
            .query_row(
                "SELECT intent_id,step_id,state,sources,review_after,reason,phase,tasks,penetration
                 FROM subject_attention_policies WHERE agent_id=?1
                 ORDER BY created_seq DESC, intent_id DESC LIMIT 1",
                params![agent_id.to_string()],
                |row| Ok(CurrentAttentionRow {
                    intent_id: row.get(0)?,
                    step_id: row.get(1)?,
                    state: row.get(2)?,
                    sources: row.get(3)?,
                    review_after: row.get(4)?,
                    reason: row.get(5)?,
                    phase: row.get(6)?,
                    tasks: row.get(7)?,
                    penetration: row.get(8)?,
                }),
            )
            .optional()
            .map_err(storage)?;
        let Some(row) = row else {
            return Ok(None);
        };
        let CurrentAttentionRow { intent_id, step_id, state, sources, review_after, reason, phase, tasks, penetration } = row;
        let state: AttentionState = serde_json::from_str(&state).map_err(ShenkoError::Serde)?;
        let sources: Vec<String> =
            serde_json::from_str(&sources).map_err(ShenkoError::Serde)?;
        let phase = phase.as_deref().map(serde_json::from_str).transpose().map_err(ShenkoError::Serde)?;
        let tasks: Vec<EntityId> = tasks.as_deref().map(serde_json::from_str).transpose().map_err(ShenkoError::Serde)?.unwrap_or_default();
        let penetration = penetration.as_deref().map(serde_json::from_str).transpose().map_err(ShenkoError::Serde)?;
        let mut policy = AttentionPolicy {
            intent_id: parse_entity_id(&intent_id)?,
            state,
            phase,
            sources,
            tasks,
            penetration,
            reason,
            review_after: review_after.as_deref().map(parse_timestamp).transpose()?,
            created_step_id: parse_entity_id(&step_id)?,
        };
        if policy.effective_phase() == shenko_types::subject::AttentionPhase::Active
            && policy.review_after.is_some_and(|review_after| review_after <= chrono::Utc::now())
        {
            policy.phase = Some(shenko_types::subject::AttentionPhase::Off);
            policy.state = AttentionState::Active;
        }
        Ok(Some(policy))
    }

    /// Materialize the one recoverable `dnd.ended` notice for an expired
    /// subject attention decision. The notice is a snapshot of the originals
    /// queued between the decision's durable inbox cursor and its review time;
    /// it never acknowledges those originals or advances their handled cursor.
    pub fn ensure_subject_attention_expiry(
        &self,
        agent_id: EntityId,
    ) -> Result<bool, ShenkoError> {
        let now = chrono::Utc::now();
        let event = {
            let conn = self.ledger.conn.lock();
            let row: Option<AttentionPolicyRow> = conn
                .query_row(
                    "SELECT intent_id,state,review_after,sources,queue_cursor,phase,tasks,penetration
                     FROM subject_attention_policies WHERE agent_id=?1
                     ORDER BY created_seq DESC,intent_id DESC LIMIT 1",
                    params![agent_id.to_string()],
                    |row| Ok(AttentionPolicyRow {
                        intent_id: row.get(0)?,
                        state: row.get(1)?,
                        review_after: row.get(2)?,
                        sources: row.get(3)?,
                        queue_cursor: row.get(4)?,
                        phase: row.get(5)?,
                        tasks: row.get(6)?,
                        penetration: row.get(7)?,
                    }),
                )
                .optional()
                .map_err(storage)?;
            let Some(row) = row else {
                return Ok(false);
            };
            let AttentionPolicyRow { intent_id, state, review_after, sources, queue_cursor, phase, tasks, penetration } = row;
            let state: AttentionState = serde_json::from_str(&state).map_err(ShenkoError::Serde)?;
            if state != AttentionState::Off {
                return Ok(false);
            }
            let Some(review_after) = review_after else {
                return Ok(false);
            };
            let review_after = parse_timestamp(&review_after)?;
            if review_after > now {
                return Ok(false);
            }
            let event_id = EntityId::derived(
                "subject-attention/dnd-ended/v1",
                format!("{agent_id}:{intent_id}").as_bytes(),
            );
            let exists: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM inbox_events WHERE agent_id=?1 AND event_id=?2)",
                    params![agent_id.to_string(), event_id.to_string()],
                    |row| row.get(0),
                )
                .map_err(storage)?;
            if exists {
                return Ok(false);
            }
            let sources: Vec<String> = serde_json::from_str(&sources).map_err(ShenkoError::Serde)?;
            let phase = phase.as_deref().map(serde_json::from_str::<shenko_types::subject::AttentionPhase>)
                .transpose().map_err(ShenkoError::Serde)?.unwrap_or(shenko_types::subject::AttentionPhase::Active);
            let tasks: Vec<EntityId> = tasks.as_deref().map(serde_json::from_str)
                .transpose().map_err(ShenkoError::Serde)?.unwrap_or_default();
            let penetration = penetration.as_deref().map(serde_json::from_str::<shenko_types::subject::AttentionPenetration>)
                .transpose().map_err(ShenkoError::Serde)?;
            let sources_json = serde_json::to_string(&sources)?;
            let tasks_json = serde_json::to_string(&tasks)?;
            let penetration_json = serde_json::to_string(&penetration)?;
            let mut stmt = conn
                .prepare_cached(
                    "WITH RECURSIVE
                     lineage(branch_id,depth) AS (
                         SELECT h.branch_id,0 FROM subject_branch_heads h WHERE h.agent_id=?1
                         UNION ALL
                         SELECT f.parent_branch_id,l.depth+1 FROM subject_branch_forks f
                         JOIN lineage l ON l.branch_id=f.branch_id WHERE l.depth<64
                     ),
                     effective_disp AS (
                         SELECT d.event_id,d.disposition,d.commit_seq
                         FROM subject_event_dispositions d
                         JOIN lineage l ON l.branch_id=d.branch_id
                         WHERE l.depth=(
                             SELECT MIN(l2.depth) FROM subject_event_dispositions d2
                             JOIN lineage l2 ON l2.branch_id=d2.branch_id
                             WHERE d2.event_id=d.event_id
                         )
                     )
                     SELECT i.source,COUNT(*),
                            COALESCE(SUM(CASE
                                WHEN json_type(i.data,'$.attachments')='array'
                                  THEN json_array_length(i.data,'$.attachments')
                                WHEN json_type(i.data,'$.payload.attachments')='array'
                                  THEN json_array_length(i.data,'$.payload.attachments')
                                ELSE 0 END),0),
                            COALESCE(SUM(CASE
                                WHEN json_type(i.data,'$.attachments')='array'
                                  AND json_array_length(i.data,'$.attachments')>0 THEN 1
                                WHEN json_type(i.data,'$.payload.attachments')='array'
                                  AND json_array_length(i.data,'$.payload.attachments')>0 THEN 1
                                ELSE 0 END),0),
                            MIN(i.rowid),MAX(i.rowid)
                     FROM inbox_events i
                     LEFT JOIN effective_disp d ON d.event_id=i.event_id
                     WHERE i.agent_id=?1 AND i.rowid>?2
                       AND julianday(i.created_at)<=julianday(?3)
                       AND (json_array_length(?4)=0 OR EXISTS (
                           SELECT 1 FROM json_each(?4) s WHERE s.value=i.source))
                       AND (json_array_length(?5)=0 OR EXISTS (
                           SELECT 1 FROM json_each(?5) t WHERE t.value=COALESCE(
                               json_extract(i.data,'$.task_id'), json_extract(i.data,'$.sender_task_id'),
                               json_extract(i.data,'$.target_task_id'),
                               json_extract(i.data,'$.payload.task_id'), json_extract(i.data,'$.payload.sender_task_id'),
                               json_extract(i.data,'$.payload.target_task_id'))))
                       AND NOT (
                           EXISTS (SELECT 1 FROM json_each(json_extract(?6,'$.sources')) p
                                   WHERE p.value=i.source)
                           OR EXISTS (SELECT 1 FROM json_each(json_extract(?6,'$.tasks')) p
                                      WHERE p.value=COALESCE(json_extract(i.data,'$.task_id'),
                                          json_extract(i.data,'$.sender_task_id'), json_extract(i.data,'$.target_task_id'),
                                          json_extract(i.data,'$.payload.task_id'), json_extract(i.data,'$.payload.sender_task_id'),
                                          json_extract(i.data,'$.payload.target_task_id')))
                       )
                       AND (i.kind<>'system_event' OR i.source<>'commit-authority')
                       AND NOT EXISTS (
                           SELECT 1 FROM inbox_unwired_channel_archives u
                           WHERE u.agent_id=i.agent_id AND u.event_id=i.event_id
                             AND u.state='archived')
                       AND NOT EXISTS (
                           SELECT 1 FROM web_input_withdrawals w
                           WHERE w.agent_id=i.agent_id AND w.event_id=i.event_id
                             AND w.result='\"withdrawn_before_presentation\"')
                       AND (i.consumed=0 OR d.disposition='\"deferred\"'
                            OR json_extract(d.disposition,'$.disposition')='deferred')
                       AND (d.disposition IS NULL OR d.disposition='\"deferred\"'
                            OR json_extract(d.disposition,'$.disposition')='deferred')
                       AND (json_extract(d.disposition,'$.review_after') IS NULL
                            OR julianday(json_extract(d.disposition,'$.review_after'))<=julianday(?3))
                     GROUP BY i.source",
                )
                .map_err(storage)?;
            let rows = stmt
                .query_map(
                    params![agent_id.to_string(), queue_cursor.unwrap_or(0), review_after.to_rfc3339(),
                        sources_json, tasks_json, penetration_json],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?, row.get::<_, i64>(4)?, row.get::<_, i64>(5)?)),
                )
                .map_err(storage)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage)?;
            let mut total = 0i64;
            let mut attachment_count = 0i64;
            let mut attachment_events = 0i64;
            let mut source_counts = std::collections::BTreeMap::new();
            let mut oldest_rowid = None;
            let mut newest_rowid = None;
            for (source, count, attachments, attachment_rows, min_rowid, max_rowid) in rows {
                total += count;
                attachment_count += attachments;
                attachment_events += attachment_rows;
                source_counts.insert(source, count);
                oldest_rowid = Some(oldest_rowid.map_or(min_rowid, |current: i64| current.min(min_rowid)));
                newest_rowid = Some(newest_rowid.map_or(max_rowid, |current: i64| current.max(max_rowid)));
            }
            let (oldest_event_id, newest_event_id) = match (oldest_rowid, newest_rowid) {
                (Some(oldest), Some(newest)) => {
                    let (oldest_id, newest_id): (String, String) = conn
                        .query_row(
                            "SELECT (SELECT event_id FROM inbox_events WHERE rowid=?1),
                                    (SELECT event_id FROM inbox_events WHERE rowid=?2)",
                            params![oldest, newest],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .map_err(storage)?;
                    (Some(oldest_id), Some(newest_id))
                }
                _ => (None, None),
            };
            InboxEvent {
                event_id,
                kind: InboxEventKind::SystemEvent,
                payload: json!({
                    "schema_version": 1,
                    "kind": DND_ENDED_KIND,
                    "policy_intent_id": intent_id,
                    "phase": phase,
                    "review_after": review_after,
                    "sources": sources,
                    "tasks": tasks,
                    "penetration": penetration,
                    "count": total,
                    "source_counts": source_counts,
                    "attachment_count": attachment_count,
                    "attachment_events": attachment_events,
                    "range": {
                        "after_event_id": null,
                        "limit": INTERRUPTION_PAGE_SIZE,
                        "oldest_event_id": oldest_event_id,
                        "newest_event_id": newest_event_id,
                    },
                }),
                created_at: now,
                source: SUBJECT_ATTENTION_SOURCE.to_string(),
            }
        };
        self.retain_inbox_event(agent_id, &event)?;
        Ok(true)
    }
}

fn parse_timestamp(value: &str) -> Result<chrono::DateTime<chrono::Utc>, ShenkoError> {
    chrono::DateTime::parse_from_rfc3339(value)
        .map(|parsed| parsed.with_timezone(&chrono::Utc))
        .map_err(storage)
}


pub(crate) const OBLIGATION_TERMINAL_CONTRACT: &str = "subject/obligation-terminal/1";
/// Marks a step whose intents and obligations its own S1 wrote.
pub(crate) const NATIVE_S1: &str = "S1-native-v1";

/// Bind the parsed action to exactly one policy, rejecting duplicate targets.
pub(crate) fn obligation_requests(
    decision: &StepDecision,
) -> Result<Vec<(EntityId, &ObligationTerminalChange)>, ShenkoError> {
    let mut requests = Vec::new();
    let mut targets = HashSet::new();
    let mut ids = HashSet::new();
    for control in &decision.output.controls {
        let OutputAction::ObligationTerminal { change } = &control.action else { continue };
        if control.action_id == EntityId::nil() || change.obligation_id == EntityId::nil()
            || change.reason.trim().is_empty() || !targets.insert(change.obligation_id)
            || !ids.insert(control.action_id)
        {
            return Err(ShenkoError::conflict("invalid or duplicate obligation terminal control"));
        }
        let mut policies = decision.policy_intents.iter().filter(|intent| intent.intent_id == control.action_id);
        let Some(policy) = policies.next() else {
            return Err(ShenkoError::conflict("obligation control has no matching policy"));
        };
        if policies.next().is_some()
            || !matches!(&policy.kind, PolicyKind::ObligationTerminal { change: policy_change } if policy_change == change)
            || policy.target_revision.is_some()
            || decision.output.controls.iter().filter(|other| other.action_id == control.action_id).count() != 1
        {
            return Err(ShenkoError::conflict("obligation policy differs from its parsed control"));
        }
        requests.push((control.action_id, change));
    }
    for policy in &decision.policy_intents {
        if matches!(policy.kind, PolicyKind::ObligationTerminal { .. }) && !ids.contains(&policy.intent_id) {
            return Err(ShenkoError::conflict("obligation policy has no matching parsed control"));
        }
    }
    Ok(requests)
}

impl Store {
    pub(crate) fn sealed_obligations(&self, decision: &StepDecision) -> Result<Vec<PendingObligation>, ShenkoError> {
        self.sealed_obligations_with(decision, &|object| self.obligation_object_bytes(object))
    }

    pub(crate) fn sealed_obligations_with(
        &self,
        decision: &StepDecision,
        read: &impl Fn(&shenko_types::object::ObjectRef) -> anyhow::Result<Vec<u8>>,
    ) -> Result<Vec<PendingObligation>, ShenkoError> {
        #[derive(serde::Deserialize)]
        struct Snapshot {
            schema_version: u32,
            step_id: EntityId,
            obligations: Vec<PendingObligation>,
        }
        // Deserialize the owned vector once. The payload and other large S0
        // fields are skipped rather than copied into an intermediate Value.
        // P6: authenticate the sealed bytes (digest + length) before
        // deserializing, so a pathname swap cannot inject a different S0.
        let bytes = read(&decision.input_plan_ref)
            .map_err(|error| ShenkoError::storage(error.to_string()))?;
        let input: Snapshot = serde_json::from_slice(&bytes)?;
        // The obligation snapshot rides the sealed S0 plan. Which plan
        // schemas this store still reads is decided in one place
        // (`admitted_input_plan_schema`), because a reader that pins its own
        // version silently refuses every obligation the subject settled
        // after the plan schema moved on. 13 adds the reconciliation docket
        // and leaves the obligation body untouched, so a 13 plan carries the
        // same obligations a 12 plan did; old bytes keep their old meaning.
        if !crate::store::admitted_input_plan_schema(Some(u64::from(input.schema_version)))
            || input.step_id != decision.step_id
        {
            return Err(ShenkoError::conflict("obligation change is not bound to its actual S0"));
        }
        let obligations = input.obligations;
        let mut ids = HashSet::new();
        if obligations.iter().any(|item| item.obligation_id == EntityId::nil() || !ids.insert(item.obligation_id)) {
            return Err(ShenkoError::conflict("invalid obligation identities in S0"));
        }
        Ok(obligations)
    }

    /// Only the projection state changes. Creation provenance is immutable.
    pub(crate) fn apply_obligation_changes(
        &self,
        tx: &rusqlite::Transaction<'_>,
        head: &SubjectBranchHead,
        step: &SubjectStep,
        decision: &StepDecision,
        commit: CommitRef,
    ) -> Result<Vec<ObligationTerminalReceipt>, ShenkoError> {
        let requests = obligation_requests(decision)?;
        if requests.is_empty() { return Ok(Vec::new()); }
        let sealed = self.sealed_obligations(decision)?;
        let mut receipts = Vec::with_capacity(requests.len());
        for (intent_id, change) in requests {
            let snapshot = sealed.iter().find(|item| item.obligation_id == change.obligation_id)
                .ok_or_else(|| ShenkoError::conflict("obligation target was not shown in S0"))?;
            let current = read_obligation(tx, change.obligation_id)?
                .ok_or_else(|| ShenkoError::conflict("obligation target no longer exists"))?;
            if current.0 != head.agent_id || &current.1 != snapshot {
                return Err(ShenkoError::conflict("obligation target is foreign or differs from its sealed body"));
            }
            let outcome = match current.2.as_str() {
                "open" => {
                    let changed = tx.execute(
                        "UPDATE subject_obligations SET state=?2,updated_seq=?3 WHERE obligation_id=?1 AND state='open'",
                        params![change.obligation_id.to_string(), change.state.as_str(), commit.seq.0 as i64],
                    ).map_err(storage)?;
                    if changed != 1 { return Err(ShenkoError::conflict("obligation state changed during S1")); }
                    ObligationTerminalOutcome::Applied
                }
                "completed" | "cancelled" => ObligationTerminalOutcome::Rejected {
                    current_state: if current.2 == "completed" { ObligationTerminalState::Completed } else { ObligationTerminalState::Cancelled },
                    reason: "the sealed obligation is already terminal; terminal states are sticky".into(),
                },
                _ => return Err(ShenkoError::conflict("invalid stored obligation state")),
            };
            receipts.push(ObligationTerminalReceipt {
                schema_version: 1, step_id: step.step_id, intent_id,
                input_plan_ref: decision.input_plan_ref.clone(), change: change.clone(),
                sealed_obligation: snapshot.clone(), outcome, committed_at: commit,
            });
        }
        Ok(receipts)
    }

    pub(crate) fn settle_obligation_intents(
        &self,
        tx: &rusqlite::Transaction<'_>,
        receipts: &[ObligationTerminalReceipt],
        seq: u64,
    ) -> Result<(), ShenkoError> {
        for receipt in receipts {
            let changed = tx.execute(
                "UPDATE subject_intents SET state='settled',result_ref=?2,revision=revision+1,updated_seq=?3
                 WHERE intent_id=?1 AND step_id=?4 AND kind='policy' AND contract=?5 AND state='ready'",
                params![receipt.intent_id.to_string(), serde_json::to_string(receipt)?, seq as i64,
                    receipt.step_id.to_string(), OBLIGATION_TERMINAL_CONTRACT],
            ).map_err(storage)?;
            if changed != 1 { return Err(ShenkoError::conflict("missing obligation terminal materialization")); }
        }
        Ok(())
    }
}

fn read_obligation(
    conn: &rusqlite::Connection,
    id: EntityId,
) -> Result<Option<(EntityId, PendingObligation, String)>, ShenkoError> {
    let row: Option<(String, String, Option<String>, String, Option<String>, Option<String>, String)> = conn.query_row(
        "SELECT agent_id,description,depends_on_task_id,resume_condition,origin_event_id,due_at,state
         FROM subject_obligations WHERE obligation_id=?1", [id.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?)),
    ).optional().map_err(storage)?;
    row.map(|(agent, description, depends, resume, origin, due, state)| Ok((parse_entity_id(&agent)?, PendingObligation {
        obligation_id: id, description, depends_on_task_id: depends.as_deref().map(parse_entity_id).transpose()?,
        resume_condition: resume, origin_event_id: origin.as_deref().map(parse_entity_id).transpose()?,
        due_at: due.as_deref().map(parse_timestamp).transpose()?,
    }, state))).transpose()
}


/// Required recovery facts are checked for every supported wire schema. The
/// legacy label never supplies evidence that the sender did not retain.
impl Store {
    pub(crate) fn validate_obligation_rows(
        &self,
        rows: &[crate::cognition_archive::CognitionRow],
    ) -> anyhow::Result<()> {
        self.validate_obligations(rows, |_| true)
    }

    /// The same facts for this store's own rows at a start. S1 writes a
    /// step's obligations, their settlements and its marker in one
    /// transaction, so a marked step that no obligation row names made none,
    /// and its decision is not read again. Rows from elsewhere get no such
    /// credit.
    pub(crate) fn validate_own_obligation_rows(
        &self,
        rows: &[crate::cognition_archive::CognitionRow],
    ) -> anyhow::Result<()> {
        let mut complete: HashSet<&str> = rows.iter()
            .filter(|row| row.table == "subject_intent_steps" && row.value("migration") == Some(NATIVE_S1))
            .map(|row| row.key.as_str()).collect();
        for row in rows {
            if row.table == "subject_obligations" || (row.table == "subject_intents"
                && row.value("contract") == Some(OBLIGATION_TERMINAL_CONTRACT))
            {
                complete.remove(row.value("step_id").unwrap_or_default());
            }
        }
        self.validate_obligations(rows, |step| !complete.contains(step))
    }

    fn validate_obligations(
        &self,
        rows: &[crate::cognition_archive::CognitionRow],
        reads_decision_of: impl Fn(&str) -> bool,
    ) -> anyhow::Result<()> {
        let read = |object: &shenko_types::object::ObjectRef| self.obligation_object_bytes(object);
        use anyhow::{Context, ensure};
        use std::collections::HashMap;
        use shenko_types::object::ObjectRef;
        use shenko_types::subject::SubjectStepState;
        use crate::cognition_archive::CognitionRow;

        let projections: HashMap<&str, &CognitionRow> = rows.iter()
            .filter(|row| row.table == "subject_obligations")
            .map(|row| (row.key.as_str(), row)).collect();
        let steps: HashMap<&str, &CognitionRow> = rows.iter()
            .filter(|row| row.table == "subject_steps")
            .map(|row| (row.key.as_str(), row)).collect();
        let intents: HashMap<&str, &CognitionRow> = rows.iter()
            .filter(|row| row.table == "subject_intents")
            .map(|row| (row.key.as_str(), row)).collect();
        let mut bodies = HashMap::new();
        for row in projections.values() {
            ensure!(matches!(row.value("state"), Some("open" | "completed" | "cancelled")),
                "invalid obligation projection state: {}", row.key);
            let body = obligation_row_body(row)?;
            ensure!(body.obligation_id != EntityId::nil() && body.obligation_id.to_string() == row.key,
                "invalid obligation projection identity");
            if let Some(origin) = body.origin_event_id {
                ensure!(rows.iter().any(|event| matches!(event.table.as_str(), "inbox_events" | "session_events") && event.key == origin.to_string()),
                    "obligation origin event is missing");
            }
            let creator_row = steps.get(row.value("step_id").context("obligation creation step missing")?)
                .context("obligation creation step is absent")?;
            let creator: SubjectStep = serde_json::from_str(creator_row.value("data").context("creation step body missing")?)?;
            let decision_ref: ObjectRef = serde_json::from_str(row.value("decision_ref").context("creation decision missing")?)?;
            validate_obligation_step(creator_row, &creator)?;
            ensure!(creator.commit_ref.context("creation commit missing")?.seq.0.to_string() == row.value("created_seq").unwrap_or_default(),
                "obligation creation provenance differs from its committed step");
            let original = read(&decision_ref)?;
            let decision: StepDecision = if creator.decision_ref.as_ref() == Some(&decision_ref) {
                serde_json::from_slice(&original)?
            } else {
                let current = creator.decision_ref.as_ref().context("migrated creation decision missing")?;
                ensure!(rows.iter().any(|migration| migration.table == "channel_record_migrations"
                    && migration.value("record_kind") == Some("subject_step")
                    && migration.value("record_id") == Some(creator_row.key.as_str())
                    && migration.value("from_version").and_then(|version| version.parse::<u32>().ok())
                        == Some(crate::channel::LEGACY_DECISION_SCHEMA_VERSION)
                    // The rewrite produced decision schema 8 (it added the
                    // versioned publication target, not an acknowledgement).
                    // The record must name the version it actually produced,
                    // not the schema this build writes today.
                    && migration.value("to_version").and_then(|version| version.parse::<u32>().ok())
                        == Some(crate::channel::PUBLICATION_TARGET_DECISION_VERSION)
                    && migration.value("source_digest") == Some(decision_ref.digest.0.as_str())
                    && migration.value("target_digest") == Some(current.digest.0.as_str())),
                    "obligation creation has no recorded publication migration");
                let mut migrated: serde_json::Value = serde_json::from_slice(&original)?;
                ensure!(crate::channel::decision_has_legacy_target(&migrated),
                    "obligation creation migration has no legacy publication target");
                crate::channel::rewrite_legacy_targets(&mut migrated);
                let actual: serde_json::Value = serde_json::from_slice(&read(current)?)?;
                ensure!(actual == migrated, "obligation creation migration changes non-publication facts");
                serde_json::from_value(migrated)?
            };
            ensure!(decision.step_id == creator.step_id
                && Some(&decision.input_plan_ref) == creator.input_plan_ref.as_ref()
                && decision.model_result_ref == creator.model_result_ref
                && decision.pending_obligations.iter().filter(|item| item.obligation_id == body.obligation_id).count() == 1
                && decision.pending_obligations.iter().any(|item| item == &body),
                "obligation creation body is not bound to its decision");
            let head = rows.iter().find(|head| matches!(head.table.as_str(), "subject_branch_heads" | "subject_head_history")
                && head.value("branch_id") == Some(creator.branch_id.0.to_string().as_str()))
                .context("obligation creator has no subject head")?;
            ensure!(head.value("agent_id") == row.value("agent_id"), "foreign obligation creation");
            bodies.insert(row.key.as_str(), (body, creator));
        }

        // A recovery fork continues the same subject. An obligation created
        // before the fork stays the subject's own, and S1 settles it on the
        // child; "earlier" is therefore a position on the step's lineage.
        let forks = if rows.iter().any(|row| row.table == "subject_branch_forks") {
            crate::subject_branches::validate_branch_ancestry(rows)?.forks
        } else {
            HashMap::new()
        };
        // Many settlements can share a frozen prefix in this transaction.
        let mut checked_forks = HashSet::new();
        let mut applied: HashMap<String, (ObligationTerminalState, BranchId, u64)> = HashMap::new();
        let mut rejected = Vec::new();
        let mut bound_intents = HashSet::new();
        for step_row in steps.values().filter(|row| reads_decision_of(&row.key)) {
            // Unrelated legacy steps may predate the typed decision shape.
            // Only decisions claiming an obligation fact enter this contract.
            let step: SubjectStep = match step_row.value("data").map(serde_json::from_str).transpose() {
                Ok(Some(step)) => step,
                _ => continue,
            };
            if step.state != SubjectStepState::Committed { continue; }
            let Some(decision_ref) = &step.decision_ref else { continue };
            // A historical step may still hold a decision this store cannot
            // read: the object was never retained, and recovery keeps that
            // step degraded with its own blocked marker. That absence cannot
            // silently waive a present obligation fact either: creations are
            // bound from their projection above (a mandatory read), terminal
            // projections require an applied fact below, and every terminal
            // settlement intent must be bound by an actual request. So an
            // unreadable decision is skipped here instead of aborting the
            // whole dispatcher and rolling back those retained markers.
            let Ok(bytes) = read(decision_ref) else { continue };
            let value: serde_json::Value = match serde_json::from_slice(&bytes) { Ok(value) => value, Err(_) => continue };
            let has_creation = value.get("pending_obligations").and_then(serde_json::Value::as_array)
                .is_some_and(|items| items.iter().any(|item| item.get("obligation_id")
                    .and_then(serde_json::Value::as_str).is_some_and(|id| id != EntityId::nil().to_string())));
            let has_terminal = value.get("policy_intents").and_then(serde_json::Value::as_array)
                .is_some_and(|items| items.iter().any(|item| item.pointer("/kind/obligation_terminal").is_some()))
                || value.pointer("/output/controls").and_then(serde_json::Value::as_array)
                    .is_some_and(|items| items.iter().any(|item| item.pointer("/action/kind")
                        .and_then(serde_json::Value::as_str) == Some("obligation_terminal")));
            if !has_creation && !has_terminal { continue; }
            let decision: StepDecision = serde_json::from_value(value)?;
            for created in &decision.pending_obligations {
                if created.obligation_id != EntityId::nil() {
                    let (_, creator) = bodies.get(created.obligation_id.to_string().as_str())
                        .context("creation decision is missing its obligation projection")?;
                    ensure!(creator.step_id == step.step_id, "obligation identity is reused by another creation");
                }
            }
            let requests = obligation_requests(&decision)?;
            if requests.is_empty() { continue; }
            validate_obligation_step(step_row, &step)?;
            // Which decision schemas this build still admits is decided in
            // one place (`ADMITTED_DECISION_SCHEMA_VERSIONS`): a reader that
            // pins one version silently refuses every obligation the subject
            // settled after the decision schema moved on. 9 adds the
            // subject's acknowledgements of unknown external effects and
            // leaves the obligation body untouched, so an 8 decision and a 9
            // decision carry the same obligation requests; old bytes keep
            // their old meaning.
            ensure!(crate::channel::ADMITTED_DECISION_SCHEMA_VERSIONS.contains(&decision.schema_version)
                && decision.output.schema_version == crate::channel::output_schema_for(&decision.input_plan_ref)
                && decision.step_id == step.step_id && decision.output.step_id == step.step_id
                && decision.output.raw_ref == step.model_result_ref.clone().context("terminal step result missing")?
                && decision.model_result_ref == step.model_result_ref
                && Some(&decision.input_plan_ref) == step.input_plan_ref.as_ref(),
                "terminal decision is not bound to its committed result and S0");
            let committed_at = step.commit_ref.context("terminal step commit missing")?;
            let marker = rows.iter().find(|row| row.table == "subject_intent_steps" && row.key == step_row.key)
                .context("terminal step is missing intent materialization")?;
            ensure!(marker.value("migration") == Some(NATIVE_S1), "terminal step has no native S1 materialization");
            let sealed = self.sealed_obligations_with(&decision, &read)?;
            for (id, change) in requests {
                let target = change.obligation_id.to_string();
                let projection = projections.get(target.as_str()).context("terminal policy has no obligation projection")?;
                let (body, creator) = bodies.get(target.as_str()).context("terminal target has no creation body")?;
                ensure!(lineage_precedes(&forks, &steps, &mut checked_forks,
                    (&creator.branch_id, creator.step_no), (&step.branch_id, step.step_no))?,
                    "terminal target is not an earlier obligation of this subject");
                let snapshot = sealed.iter().find(|item| item.obligation_id == change.obligation_id)
                    .context("terminal target is absent from its actual S0")?;
                ensure!(snapshot == body, "terminal S0 body differs from immutable creation");
                let intent_key = id.to_string();
                let intent = intents.get(intent_key.as_str()).context("terminal policy is missing its exact settlement")?;
                let policy = decision.policy_intents.iter().find(|policy| policy.intent_id == id).expect("requests binds policy");
                ensure!(intent.value("kind") == Some("policy")
                    && intent.value("contract") == Some(OBLIGATION_TERMINAL_CONTRACT)
                    && intent.value("step_id") == Some(step_row.key.as_str())
                    && intent.value("agent_id") == projection.value("agent_id")
                    && intent.value("state") == Some("settled")
                    && serde_json::from_str::<serde_json::Value>(intent.value("payload").context("terminal payload missing")?)? == serde_json::to_value(policy)?
                    && serde_json::from_str::<ObjectRef>(intent.value("decision_ref").context("terminal intent decision missing")?)? == *decision_ref,
                    "terminal policy materialization differs from its committed decision");
                let receipt: ObligationTerminalReceipt = serde_json::from_str(intent.value("result_ref")
                    .context("required terminal settlement is missing")?)?;
                ensure!(receipt.schema_version == 1 && receipt.step_id == step.step_id && receipt.intent_id == id
                    && receipt.change == *change && receipt.sealed_obligation == *snapshot
                    && receipt.input_plan_ref == decision.input_plan_ref && receipt.committed_at == committed_at,
                    "terminal settlement differs from its action, original seal or S1");
                bound_intents.insert(intent_key);
                match receipt.outcome {
                    ObligationTerminalOutcome::Applied => {
                        ensure!(projection.value("state") == Some(change.state.as_str())
                            && applied.insert(target, (change.state, step.branch_id.clone(), step.step_no)).is_none(),
                            "applied terminal fact conflicts with its projection or another applied fact");
                    }
                    ObligationTerminalOutcome::Rejected { current_state, reason } => {
                        ensure!(!reason.trim().is_empty() && projection.value("state") == Some(current_state.as_str()),
                            "rejected terminal request is not an applied projection");
                        rejected.push((target, current_state, step.branch_id.clone(), step.step_no));
                    }
                }
            }
        }
        for row in projections.values() {
            ensure!((row.value("state") == Some("open")) == !applied.contains_key(row.key.as_str()),
                "terminal obligation projection requires its applied S1 fact: {}", row.key);
        }
        for (id, state, branch, step_no) in rejected {
            let (applied_state, applied_branch, applied_step) = applied.get(&id)
                .context("rejected terminal request lacks the earlier applied terminal fact")?;
            ensure!(*applied_state == state && lineage_precedes(&forks, &steps, &mut checked_forks,
                (applied_branch, *applied_step), (&branch, step_no))?,
                "rejected terminal request lacks the earlier applied terminal fact");
        }
        for intent in intents.values().filter(|intent| intent.value("contract") == Some(OBLIGATION_TERMINAL_CONTRACT)
            || intent.value("payload").is_some_and(|payload| serde_json::from_str::<serde_json::Value>(payload)
                .ok().is_some_and(|value| value.pointer("/kind/obligation_terminal").is_some())))
        {
            ensure!(bound_intents.contains(intent.key.as_str()), "unbound required terminal settlement");
        }
        Ok(())
    }

    /// Read a sealed object only when its bytes authenticate the reference
    /// that names them. Obligation validation must never decide membership,
    /// binding or terminal facts from bytes a swapped pathname supplied under
    /// an unrelated digest.
    pub(crate) fn obligation_object_bytes(&self, object: &shenko_types::object::ObjectRef) -> anyhow::Result<Vec<u8>> {
        let bytes = self.cas.read_object(&object.digest)?;
        anyhow::ensure!(bytes.len() as u64 == object.bytes && shenko_types::object::Digest::blake3(&bytes) == object.digest,
            "obligation recovery object does not match its sealed reference");
        Ok(bytes)
    }
}

fn validate_obligation_step(row: &crate::cognition_archive::CognitionRow, step: &SubjectStep) -> anyhow::Result<()> {
    crate::subject_branches::validate_step_identity(row, step)?;
    anyhow::ensure!(step.state == shenko_types::subject::SubjectStepState::Committed
        && row.value("state") == Some("committed")
        && row.value("step_no").and_then(|value| value.parse::<u64>().ok()) == Some(step.step_no),
        "obligation step position or committed state differs from its row");
    Ok(())
}

/// Whether `earlier` lies before `later` on `later`'s branch lineage: on the
/// same branch at a lower step, or on an ancestor branch at or before the
/// step that branch was forked at.
fn lineage_precedes(
    forks: &std::collections::HashMap<EntityId, crate::subject_branches::SubjectBranchFork>,
    steps: &std::collections::HashMap<&str, &crate::cognition_archive::CognitionRow>,
    checked_forks: &mut HashSet<EntityId>,
    earlier: (&BranchId, u64),
    later: (&BranchId, u64),
) -> anyhow::Result<bool> {
    let target = EntityId(earlier.0.0);
    let mut branch = EntityId(later.0.0);
    if branch == target { return Ok(earlier.1 < later.1); }
    let mut visited = HashSet::new();
    while let Some(fork) = forks.get(&branch) {
        anyhow::ensure!(visited.insert(branch), "cyclic subject branch ancestry");
        if checked_forks.insert(branch) {
            fork.validate_steps(steps)?;
        }
        branch = EntityId(fork.parent_head.branch_id.0);
        if branch == target { return Ok(earlier.1 <= fork.parent_head.committed_step_no); }
    }
    Ok(false)
}

fn obligation_row_body(row: &crate::cognition_archive::CognitionRow) -> anyhow::Result<PendingObligation> {
    use anyhow::Context;
    Ok(PendingObligation {
        obligation_id: parse_entity_id(row.value("obligation_id").context("obligation id missing")?)?,
        description: row.value("description").context("obligation description missing")?.to_owned(),
        depends_on_task_id: row.value("depends_on_task_id").map(parse_entity_id).transpose()?,
        resume_condition: row.value("resume_condition").context("obligation resume condition missing")?.to_owned(),
        origin_event_id: row.value("origin_event_id").map(parse_entity_id).transpose()?,
        due_at: row.value("due_at").map(parse_timestamp).transpose()?,
    })
}
