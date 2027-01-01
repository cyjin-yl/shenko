//! Local, non-destructive archival of pending inbox backlog from unwired
//! external channel adapters.
//!
//! When an installation stops running an external channel adapter (for example
//! migrating from one IM transport to another), historical unconsumed or
//! deferred `inbox_events` from that removed source would otherwise keep
//! entering the subject's bounded inbox page and competing with active
//! channels, even though this runtime has no capability to reply over that
//! channel.
//!
//! Design boundaries:
//!
//! * **Non-destructive**: original `inbox_events` rows are never deleted or
//!   rewritten (not even `consumed`), and no fake reply or S1 disposition is
//!   ever fabricated. Originals stay read-only queryable via
//!   [`Store::inbox_event_original`] and [`Store::inbox_events_after`].
//! * **Installation-local capability fact**: which channel adapters are wired
//!   is a property of the local node/runtime, not a global self fact. This
//!   table therefore stays local and is not replicated across peers.
//! * **Strict source guardrails**: the Store itself names no concrete channel
//!   plugins; the assembly/runtime supplies the explicit list of unwired
//!   external channel sources, and this module refuses every reserved
//!   internal/core source so internal events can never be archived.

use std::collections::BTreeMap;

use rusqlite::{TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shenko_types::{error::ShenkoError, ids::EntityId};

use crate::store::Store;

/// Durable archive reason token recorded for every archived unwired-channel row.
pub const ARCHIVED_UNWIRED_CHANNEL_REASON: &str = "archived_unwired_channel";

/// Default bounded transaction batch size for unwired-channel archival.
pub const DEFAULT_ARCHIVE_BATCH_SIZE: usize = 512;

/// Maximum allowed batch size per transaction.
const MAX_ARCHIVE_BATCH_SIZE: usize = 2048;

/// Core, internal, UI and always-wired sources that must NEVER be archived as
/// unwired external channel backlog.
pub const RESERVED_INTERNAL_INBOX_SOURCES: &[&str] = &[
    "web_ui",
    "commit-authority",
    "commit-authority-reconciliation",
    "native-child",
    "native-observation",
    "encounter",
    "system",
    "subject",
    "subject-attention",
    "subject-filter-health",
    "model-child",
    "quota",
];

pub(crate) const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS inbox_unwired_channel_archives (
    event_id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    source TEXT NOT NULL,
    state TEXT NOT NULL,
    reason TEXT NOT NULL,
    archived_at TEXT NOT NULL,
    archived_seq INTEGER NOT NULL,
    updated_seq INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_inbox_unwired_archives_agent_source
    ON inbox_unwired_channel_archives(agent_id, source, state, event_id);
"#;

/// Summary of one [`Store::archive_unwired_channel_inbox`] pass.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnwiredChannelArchiveReport {
    pub agent_id: EntityId,
    pub reason: String,
    pub archived: u64,
    pub per_source: BTreeMap<String, u64>,
    pub batches: usize,
}

/// Per-source read-only audit summary of archived unwired-channel events.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedUnwiredSourceSummary {
    pub source: String,
    pub count: u64,
    pub oldest_archived_at: String,
    pub newest_archived_at: String,
}

/// One read-only archived unwired-channel event record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArchivedUnwiredInboxEvent {
    pub event_id: EntityId,
    pub source: String,
    pub state: String,
    pub reason: String,
    pub archived_at: String,
    pub archived_seq: u64,
}

fn storage(error: impl std::fmt::Display) -> ShenkoError {
    ShenkoError::storage(error.to_string())
}

fn is_reserved_internal_source(source: &str) -> bool {
    RESERVED_INTERNAL_INBOX_SOURCES
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(source))
}

fn validate_unwired_sources(sources: &[&str]) -> Result<Vec<String>, ShenkoError> {
    let mut validated = Vec::new();
    for raw in sources {
        let source = raw.trim();
        if source.is_empty() || source != *raw {
            return Err(ShenkoError::conflict(format!(
                "invalid unwired channel source label: {raw:?}"
            )));
        }
        if is_reserved_internal_source(source) {
            return Err(ShenkoError::conflict(format!(
                "refused to archive reserved internal inbox source {source:?}"
            )));
        }
        validated.push(source.to_string());
    }
    validated.sort();
    validated.dedup();
    Ok(validated)
}

impl Store {
    /// Archive pending interactive `inbox_events` (`kind IN ('message', 'media_priority')`)
    /// belonging to `unwired_sources` in bounded transactions so the subject's
    /// main inbox selector skips them without deleting originals or fabricating
    /// replies.
    ///
    /// Idempotent: re-running with the same sources archives zero additional
    /// rows and writes nothing.
    pub fn archive_unwired_channel_inbox(
        &self,
        agent_id: EntityId,
        unwired_sources: &[&str],
        batch_size: usize,
    ) -> Result<UnwiredChannelArchiveReport, ShenkoError> {
        if batch_size == 0 || batch_size > MAX_ARCHIVE_BATCH_SIZE {
            return Err(ShenkoError::conflict(format!(
                "unwired inbox archive batch_size must be 1..={MAX_ARCHIVE_BATCH_SIZE}"
            )));
        }
        let sources = validate_unwired_sources(unwired_sources)?;
        let mut report = UnwiredChannelArchiveReport {
            agent_id,
            reason: ARCHIVED_UNWIRED_CHANNEL_REASON.to_string(),
            archived: 0,
            per_source: BTreeMap::new(),
            batches: 0,
        };
        if sources.is_empty() {
            return Ok(report);
        }
        let _phase = crate::timing::Phase::new("inbox.archive_unwired");
        let sources_json = serde_json::to_string(&sources)?;
        let agent_str = agent_id.to_string();
        // Capture a fixed startup snapshot upper bound (`MAX(rowid)`) so live
        // receive-only ingress arriving concurrently during startup can never
        // keep this bounded-batch archival loop running indefinitely, while
        // still draining 100% of historical backlog present at invocation time.
        let max_rowid: i64 = {
            let conn = self.ledger.conn.lock();
            conn.query_row(
                "SELECT COALESCE(MAX(rowid), 0) FROM inbox_events WHERE agent_id=?1",
                [&agent_str],
                |row| row.get(0),
            )
            .map_err(|error| ShenkoError::storage(format!("{error:#}")))?
        };
        if max_rowid == 0 {
            return Ok(report);
        }
        self.archive_unwired_channel_inbox_up_to(
            &agent_str,
            &sources_json,
            batch_size,
            max_rowid,
            &mut report,
        )?;
        Ok(report)
    }

    fn archive_unwired_channel_inbox_up_to(
        &self,
        agent_str: &str,
        sources_json: &str,
        batch_size: usize,
        max_rowid: i64,
        report: &mut UnwiredChannelArchiveReport,
    ) -> Result<(), ShenkoError> {
        struct ArchiveBatchOutcome {
            counts: BTreeMap<String, u64>,
            next_rowid: i64,
        }

        let mut cursor_rowid: i64 = 0;
        loop {
            let outcome: ArchiveBatchOutcome = self
                .ledger
                .with_mutation(
                    || -> anyhow::Result<ArchiveBatchOutcome> {
                        let mut conn = self.ledger.conn.lock();
                        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                        // LIMIT 只约束命中数。每个来源按索引取一页，最早的页尾给出
                        // 本次许可内要核对的上界。所有来源都不足一页时才扫到快照末尾。
                        let through: i64 = tx.query_row(
                            "SELECT COALESCE(MIN((
                                 SELECT i.rowid FROM inbox_events i INDEXED BY inbox_channel_source
                                 WHERE i.agent_id=?1 AND i.source=s.value
                                   AND i.kind IN ('message','media_priority')
                                   AND i.rowid > ?3 AND i.rowid <= ?4
                                 ORDER BY i.rowid LIMIT 1 OFFSET ?5
                             )), ?4) FROM json_each(?2) s",
                            params![agent_str, sources_json, cursor_rowid, max_rowid, batch_size as i64 - 1],
                            |row| row.get(0),
                        )?;
                        let mut stmt = tx.prepare_cached(
                            "WITH RECURSIVE lineage(branch_id, depth) AS (
                                 SELECT h.branch_id, 0 FROM subject_branch_heads h WHERE h.agent_id=?1
                                 UNION ALL
                                 SELECT f.parent_branch_id, l.depth + 1
                                 FROM subject_branch_forks f
                                 JOIN lineage l ON f.branch_id = l.branch_id
                                 WHERE l.depth < (SELECT COUNT(*) FROM subject_branch_forks)
                             )
                             SELECT i.rowid, i.event_id, i.source
                             FROM inbox_events i INDEXED BY inbox_channel_source
                             WHERE i.agent_id=?1
                               AND i.rowid > ?3
                               AND i.rowid <= ?4
                               AND i.kind IN ('message','media_priority')
                               AND i.source IN (SELECT value FROM json_each(?2))
                               AND NOT EXISTS (
                                   SELECT 1 FROM inbox_unwired_channel_archives u
                                   WHERE u.agent_id=i.agent_id AND u.event_id=i.event_id
                                     AND u.state='archived'
                               )
                               AND (
                                   (i.consumed=0 AND NOT EXISTS (
                                       SELECT 1 FROM lineage l
                                       JOIN subject_event_dispositions d
                                         ON d.branch_id=l.branch_id AND d.event_id=i.event_id
                                       WHERE d.disposition<>'\"deferred\"'
                                         AND COALESCE(CASE WHEN json_valid(d.disposition)
                                             THEN json_extract(d.disposition,'$.disposition') END, '')<>'deferred'
                                   ))
                                   OR (
                                       SELECT CASE
                                           WHEN d.disposition='\"deferred\"' THEN 1
                                           WHEN json_valid(d.disposition)
                                                AND json_extract(d.disposition,'$.disposition')='deferred' THEN 1
                                           ELSE 0 END
                                       FROM lineage l
                                       JOIN subject_event_dispositions d
                                         ON d.branch_id=l.branch_id AND d.event_id=i.event_id
                                       ORDER BY l.depth LIMIT 1
                                   ) = 1
                               )
                             ORDER BY i.rowid
                             LIMIT ?5",
                        )?;
                        let rows = stmt
                            .query_map(
                                params![
                                    agent_str,
                                    sources_json,
                                    cursor_rowid,
                                    through,
                                    batch_size as i64,
                                ],
                                |row| {
                                    Ok((
                                        row.get::<_, i64>(0)?,
                                        row.get::<_, String>(1)?,
                                        row.get::<_, String>(2)?,
                                    ))
                                },
                            )?
                            .collect::<rusqlite::Result<Vec<_>>>()?;
                        drop(stmt);
                        // 满批时后面可能还有其他来源的命中。未满批（包括空批）才可越过整页。
                        let next_rowid = match rows.last() {
                            Some((rowid, _, _)) if rows.len() == batch_size => *rowid,
                            _ => through,
                        };
                        if rows.is_empty() {
                            return Ok(ArchiveBatchOutcome {
                                counts: BTreeMap::new(),
                                next_rowid,
                            });
                        }
                        let seq = self.ledger.allocate_seq(&tx)?;
                        let now = chrono::Utc::now().to_rfc3339();
                        let mut counts = BTreeMap::new();
                        let mut written = 0usize;
                        for (_, event_id, source) in &rows {
                            let changed = tx.execute(
                                "INSERT INTO inbox_unwired_channel_archives
                                     (event_id, agent_id, source, state, reason, archived_at, archived_seq, updated_seq)
                                 VALUES (?1, ?2, ?3, 'archived', ?4, ?5, ?6, ?6)
                                 ON CONFLICT(event_id) DO UPDATE SET
                                     state='archived',
                                     reason=excluded.reason,
                                     archived_at=excluded.archived_at,
                                     updated_seq=excluded.updated_seq
                                 WHERE inbox_unwired_channel_archives.state<>'archived'",
                                params![
                                    event_id,
                                    agent_str,
                                    source,
                                    ARCHIVED_UNWIRED_CHANNEL_REASON,
                                    &now,
                                    seq.0 as i64,
                                ],
                            )?;
                            if changed > 0 {
                                written += changed;
                                *counts.entry(source.clone()).or_insert(0) += 1;
                            }
                        }
                        if written > 0 {
                            self.ledger.record_commit(&tx, seq, written)?;
                        }
                        tx.commit()?;
                        Ok(ArchiveBatchOutcome {
                            counts,
                            next_rowid,
                        })
                    },
                    |error| error.is::<rusqlite::Error>(),
                )
                .map_err(|error| ShenkoError::storage(format!("{error:#}")))?;
            let next_rowid = outcome.next_rowid;
            if next_rowid <= cursor_rowid {
                return Err(ShenkoError::storage(format!(
                    "unwired inbox archive cursor failed to advance past rowid {cursor_rowid}"
                )));
            }
            cursor_rowid = next_rowid;
            let batch_total: u64 = outcome.counts.values().sum();
            if batch_total > 0 {
                report.batches += 1;
                report.archived += batch_total;
                for (source, count) in outcome.counts {
                    *report.per_source.entry(source).or_insert(0) += count;
                }
            }
            if cursor_rowid >= max_rowid {
                break;
            }
        }
        Ok(())
    }

    /// Return the archived events of `wired_sources` that arrived at or after
    /// `since` to the pending inbox and count them per source. Their archive
    /// rows stay as `restored`; older events stay archived and readable.
    pub fn restore_wired_channel_inbox(
        &self,
        agent_id: EntityId,
        wired_sources: &[&str],
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<BTreeMap<String, u64>, ShenkoError> {
        let agent_str = agent_id.to_string();
        // An event is archived after it arrives, so the archive time rules out
        // an old backlog without reading its originals.
        let since = since.to_rfc3339();
        let sources_json = serde_json::to_string(wired_sources)?;
        self.ledger
            .with_mutation(
                || -> anyhow::Result<BTreeMap<String, u64>> {
                    let mut conn = self.ledger.conn.lock();
                    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    let restored = tx
                        .prepare_cached(
                            "SELECT source, COUNT(*) FROM inbox_unwired_channel_archives
                             WHERE agent_id=?1 AND state='archived'
                               AND source IN (SELECT value FROM json_each(?2))
                               AND archived_at>=?3
                               AND EXISTS(SELECT 1 FROM inbox_events event
                                 WHERE event.event_id=inbox_unwired_channel_archives.event_id
                                   AND datetime(event.created_at)>=datetime(?3))
                             GROUP BY source",
                        )?
                        .query_map(params![agent_str, sources_json, since], |row| {
                            Ok((row.get(0)?, row.get::<_, i64>(1)?.max(0) as u64))
                        })?
                        .collect::<rusqlite::Result<BTreeMap<String, u64>>>()?;
                    if restored.is_empty() {
                        return Ok(restored);
                    }
                    let seq = self.ledger.allocate_seq(&tx)?;
                    let written = tx.execute(
                        "UPDATE inbox_unwired_channel_archives SET state='restored', updated_seq=?3
                         WHERE agent_id=?1 AND state='archived'
                           AND source IN (SELECT value FROM json_each(?2))
                           AND archived_at>=?4
                           AND EXISTS(SELECT 1 FROM inbox_events event
                             WHERE event.event_id=inbox_unwired_channel_archives.event_id
                               AND datetime(event.created_at)>=datetime(?4))",
                        params![agent_str, sources_json, seq.0 as i64, since],
                    )?;
                    self.ledger.record_commit(&tx, seq, written)?;
                    tx.commit()?;
                    Ok(restored)
                },
                |error| error.is::<rusqlite::Error>(),
            )
            .map_err(|error| ShenkoError::storage(format!("{error:#}")))
    }

    /// Read-only per-source summary of archived unwired-channel inbox events.
    pub fn archived_unwired_inbox_summary(
        &self,
        agent_id: EntityId,
    ) -> Result<Vec<ArchivedUnwiredSourceSummary>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT source, COUNT(*), MIN(archived_at), MAX(archived_at)
                 FROM inbox_unwired_channel_archives
                 WHERE agent_id=?1 AND state='archived'
                 GROUP BY source
                 ORDER BY source",
            )
            .map_err(storage)?;
        let rows = stmt
            .query_map(params![agent_id.to_string()], |row| {
                Ok(ArchivedUnwiredSourceSummary {
                    source: row.get(0)?,
                    count: row.get::<_, i64>(1)?.max(0) as u64,
                    oldest_archived_at: row.get(2)?,
                    newest_archived_at: row.get(3)?,
                })
            })
            .map_err(storage)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage)?;
        Ok(rows)
    }

    /// Read-only bounded listing of archived unwired-channel inbox records.
    pub fn archived_unwired_inbox_events(
        &self,
        agent_id: EntityId,
        source: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ArchivedUnwiredInboxEvent>, ShenkoError> {
        if limit == 0 || limit > 256 {
            return Err(ShenkoError::conflict(
                "archived unwired inbox limit must be 1..=256",
            ));
        }
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT event_id, source, state, reason, archived_at, archived_seq
                 FROM inbox_unwired_channel_archives
                 WHERE agent_id=?1 AND state='archived'
                   AND (?2 IS NULL OR source=?2)
                 ORDER BY archived_seq, event_id
                 LIMIT ?3",
            )
            .map_err(storage)?;
        let rows = stmt
            .query_map(params![agent_id.to_string(), source, limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .map_err(storage)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage)?;
        rows.into_iter()
            .map(|(id, source, state, reason, archived_at, seq)| {
                Ok(ArchivedUnwiredInboxEvent {
                    event_id: id.parse().map_err(storage)?,
                    source,
                    state,
                    reason,
                    archived_at,
                    archived_seq: u64::try_from(seq).map_err(storage)?,
                })
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_types::inbox::{InboxEvent, InboxEventKind};

    fn admit_message(store: &Store, agent: EntityId, source: &str, text: &str) -> EntityId {
        let id = EntityId::new();
        let event = InboxEvent {
            event_id: id,
            kind: InboxEventKind::Message,
            payload: serde_json::json!({ "text": text }),
            created_at: chrono::Utc::now(),
            source: source.to_string(),
        };
        store.retain_inbox_event(agent, &event).unwrap();
        id
    }

    fn init_subject(store: &Store) -> EntityId {
        use shenko_types::{
            commit::CommitRef,
            ids::*,
            subject::{
                GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep,
                SubjectStepState,
            },
            task::TaskRecord,
        };
        let agent_id = EntityId::new();
        let branch_id = BranchId::new();
        let genesis_id = EntityId::new();
        let first_step_id = EntityId::new();
        let ledger_id = store.ledger.ledger_id();
        let dummy = store
            .cas
            .seal_object(b"{}", "application/json", "genesis", "json", 1)
            .unwrap()
            .object;
        let commit = CommitRef::new(ledger_id, LedgerSeq(0));
        let genesis = SubjectGenesis {
            genesis_id,
            subject_id: agent_id,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: dummy.clone(),
            initial_profile_ref: dummy.clone(),
            home_manifest_ref: dummy.clone(),
            bootstrap_event_ref: dummy.clone(),
            created_commit: commit,
        };
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id,
            branch_id: branch_id.clone(),
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration::default(),
            genesis_ref: GenesisRef { ledger_id, genesis_id },
            committed_step_no: 0,
            committed_step_id: None,
            committed_at: commit,
            next_step_id: first_step_id,
            mode: SubjectMode::Active,
            mode_reason_ref: None,
            record_revision: RecordRevision(0),
        };
        let first_step = SubjectStep {
            step_id: first_step_id,
            branch_id,
            step_no: 1,
            expected_parent_commit: commit,
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration::default(),
            state: SubjectStepState::Planned,
            input_plan_ref: None,
            context_revision: None,
            active_request_id: None,
            active_attempt_id: None,
            model_result_ref: None,
            model_outcome_ref: None,
            decision_ref: None,
            commit_ref: None,
            retry_reason_ref: None,
            record_revision: RecordRevision(0),
            created_by_step_id: None,
        };
        let root_task =
            TaskRecord::subject_root(head.subject_root_task_id, agent_id, dummy, commit);
        store
            .initialize_genesis(&genesis, &head, &first_step, &root_task)
            .unwrap();
        agent_id
    }

    #[test]
    fn archives_only_unwired_external_source_preserving_originals_and_active_sources() {
        let dir = std::env::temp_dir().join(format!("shenko-inbox-archive-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("store.db"), dir.join("cas")).unwrap();
        let agent = init_subject(&store);

        let napcat_1 = admit_message(&store, agent, "napcat", "old napcat 1");
        let napcat_2 = admit_message(&store, agent, "napcat", "old napcat 2");
        let napcat_media_priority = EntityId::new();
        store
            .retain_inbox_event(
                agent,
                &InboxEvent {
                    event_id: napcat_media_priority,
                    kind: InboxEventKind::MediaPriority,
                    payload: serde_json::json!({ "text": "stale napcat media priority" }),
                    created_at: chrono::Utc::now(),
                    source: "napcat".to_string(),
                },
            )
            .unwrap();
        let qqofficial_1 = admit_message(&store, agent, "qqofficial", "active qq official");
        let qqofficial_media_priority = EntityId::new();
        store
            .retain_inbox_event(
                agent,
                &InboxEvent {
                    event_id: qqofficial_media_priority,
                    kind: InboxEventKind::MediaPriority,
                    payload: serde_json::json!({ "text": "active qq official media priority" }),
                    created_at: chrono::Utc::now(),
                    source: "qqofficial".to_string(),
                },
            )
            .unwrap();
        let web_1 = admit_message(&store, agent, "web_ui", "active web ui");
        let encounter_1 = admit_message(&store, agent, "encounter", "active encounter");

        // Internal/core events
        let authority_id = EntityId::new();
        store
            .retain_inbox_event(
                agent,
                &InboxEvent {
                    event_id: authority_id,
                    kind: InboxEventKind::SystemEvent,
                    payload: serde_json::json!({ "kind": "reconciliation" }),
                    created_at: chrono::Utc::now(),
                    source: "commit-authority-reconciliation".to_string(),
                },
            )
            .unwrap();

        let report = store
            .archive_unwired_channel_inbox(agent, &["napcat"], 1)
            .unwrap();
        assert_eq!(report.archived, 3);
        assert_eq!(report.batches, 3);
        assert_eq!(report.per_source.get("napcat"), Some(&3));
        assert_eq!(report.reason, ARCHIVED_UNWIRED_CHANNEL_REASON);

        // Pending inbox & summary exclude archived napcat (both message and media_priority)
        // and immediately serve active sources.
        let pending = store.pending_inbox_events(agent, 32).unwrap();
        let pending_ids: Vec<EntityId> = pending.iter().map(|(id, _)| *id).collect();
        assert!(!pending_ids.contains(&napcat_1));
        assert!(!pending_ids.contains(&napcat_2));
        assert!(!pending_ids.contains(&napcat_media_priority));
        assert!(pending_ids.contains(&qqofficial_1));
        assert!(pending_ids.contains(&qqofficial_media_priority));
        assert!(pending_ids.contains(&web_1));
        assert!(pending_ids.contains(&encounter_1));
        assert!(pending_ids.contains(&authority_id));

        let summary = store.pending_inbox_summary(agent).unwrap();
        assert!(summary.iter().all(|s| s.source != "napcat"));
        assert!(summary.iter().any(|s| s.source == "qqofficial" && s.fresh == 2));
        assert!(summary.iter().any(|s| s.source == "web_ui" && s.fresh == 1));

        // Original inbox_events rows remain intact, unconsumed, read-only queryable, with no fake dispositions.
        for id in [napcat_1, napcat_2, napcat_media_priority] {
            let orig = store.inbox_event_original(agent, id).unwrap().unwrap();
            assert_eq!(orig.source, "napcat");
            assert_eq!(store.event_disposition_commit(agent, id).unwrap(), None);
            let consumed: i64 = store
                .ledger
                .conn
                .lock()
                .query_row(
                    "SELECT consumed FROM inbox_events WHERE event_id=?1",
                    [id.to_string()],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(consumed, 0, "original inbox_events.consumed must not be falsified");
        }
        let all_originals = store.inbox_events_after(agent, None, 32).unwrap();
        assert!(all_originals.iter().any(|(id, _)| *id == napcat_1));
        assert!(all_originals.iter().any(|(id, _)| *id == napcat_2));
        assert!(all_originals.iter().any(|(id, _)| *id == napcat_media_priority));

        // Audit helpers report archived napcat events.
        let archive_summary = store.archived_unwired_inbox_summary(agent).unwrap();
        assert_eq!(archive_summary.len(), 1);
        assert_eq!(archive_summary[0].source, "napcat");
        assert_eq!(archive_summary[0].count, 3);
        let archived_rows = store
            .archived_unwired_inbox_events(agent, Some("napcat"), 16)
            .unwrap();
        assert_eq!(archived_rows.len(), 3);
        assert!(archived_rows.iter().all(|row| row.reason == ARCHIVED_UNWIRED_CHANNEL_REASON));

        // Idempotent re-run writes nothing.
        let second = store
            .archive_unwired_channel_inbox(agent, &["napcat"], 16)
            .unwrap();
        assert_eq!(second.archived, 0);
        assert_eq!(second.batches, 0);

        // Snapshot upper-bound check: rows arriving after the captured
        // `MAX(rowid)` snapshot (e.g. concurrent receive-only ingress) do not
        // extend an in-progress archival pass.
        let snapshot_max_rowid: i64 = store
            .ledger
            .conn
            .lock()
            .query_row(
                "SELECT COALESCE(MAX(rowid), 0) FROM inbox_events WHERE agent_id=?1",
                [agent.to_string()],
                |r| r.get(0),
            )
            .unwrap();
        let late_napcat = admit_message(&store, agent, "napcat", "arrived after snapshot");
        let mut bounded_report = UnwiredChannelArchiveReport {
            agent_id: agent,
            reason: ARCHIVED_UNWIRED_CHANNEL_REASON.to_string(),
            archived: 0,
            per_source: BTreeMap::new(),
            batches: 0,
        };
        store
            .archive_unwired_channel_inbox_up_to(
                &agent.to_string(),
                r#"["napcat"]"#,
                1,
                snapshot_max_rowid,
                &mut bounded_report,
            )
            .unwrap();
        assert_eq!(bounded_report.archived, 0);
        assert!(
            store
                .pending_inbox_events(agent, 32)
                .unwrap()
                .iter()
                .any(|(id, _)| *id == late_napcat)
        );
        // A fresh invocation captures the new snapshot and archives it cleanly.
        let third = store
            .archive_unwired_channel_inbox(agent, &["napcat"], 1)
            .unwrap();
        assert_eq!(third.archived, 1);

        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn archive_seeks_unwired_pages_and_keeps_nearest_branch_dispositions() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("store.db"), dir.path().join("cas"))?;
        let agent = init_subject(&store);
        let settled = admit_message(&store, agent, "a", "settled on parent");
        let overridden = admit_message(&store, agent, "a", "settled here");
        let deferred = admit_message(&store, agent, "b", "deferred here");
        let sibling = admit_message(&store, agent, "a", "only settled elsewhere");
        let tail = admit_message(&store, agent, "b", "tail");
        {
            let conn = store.ledger.conn.lock();
            let (branch, step): (String, String) = conn.query_row(
                "SELECT branch_id, next_step_id FROM subject_branch_heads WHERE agent_id=?1",
                [agent.to_string()], |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            conn.execute("INSERT INTO subject_branch_forks(branch_id, agent_id, parent_branch_id, data, created_commit_seq)
                VALUES(?1,?2,'parent','{}',1)", params![branch, agent.to_string()])?;
            let done = r#"{"disposition":"accepted"}"#;
            for (event, on_branch, disposition) in [
                (settled, "parent", done),
                (overridden, "parent", r#""deferred""#),
                (overridden, branch.as_str(), done),
                (deferred, "parent", done),
                (deferred, branch.as_str(), r#"{"disposition":"deferred"}"#),
                (sibling, "sibling", done),
            ] {
                conn.execute("INSERT INTO subject_event_dispositions(branch_id,event_id,step_id,disposition,commit_seq)
                    VALUES(?1,?2,?3,?4,1)", params![on_branch, event.to_string(), step, disposition])?;
            }
            conn.execute("WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4096)
                INSERT INTO inbox_events(event_id,agent_id,kind,source,data)
                SELECT i,?1,'message','wired','{}' FROM n", [agent.to_string()])?;
            // 允许处理目标渠道的几行，但不能逐行扫描仍在线的渠道。
            conn.progress_handler(10_000, Some(|| true));
        }
        let result = store.archive_unwired_channel_inbox(agent, &["a", "b"], 2);
        store.ledger.conn.lock().progress_handler(0, None::<fn() -> bool>);
        assert_eq!(result?.archived, 3);
        let rows = store.archived_unwired_inbox_events(agent, None, 8)?;
        for expected in [deferred, sibling, tail] {
            assert!(rows.iter().any(|row| row.event_id == expected));
        }
        assert_eq!(store.archive_unwired_channel_inbox(agent, &["a", "b"], 2)?.archived, 0);
        Ok(())
    }

    #[test]
    fn refuses_reserved_internal_sources_without_modifying_store() {
        let dir = std::env::temp_dir().join(format!("shenko-inbox-guard-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("store.db"), dir.join("cas")).unwrap();
        let agent = init_subject(&store);
        let web_id = admit_message(&store, agent, "web_ui", "must stay");

        for reserved in RESERVED_INTERNAL_INBOX_SOURCES {
            let err = store
                .archive_unwired_channel_inbox(agent, &[reserved], 16)
                .expect_err("reserved internal source must be rejected");
            assert!(
                matches!(err, ShenkoError::Conflict { .. }),
                "expected Conflict for {reserved}, got {err:?}"
            );
        }
        assert!(store.archived_unwired_inbox_summary(agent).unwrap().is_empty());
        assert_eq!(store.pending_inbox_events(agent, 16).unwrap()[0].0, web_id);

        drop(store);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
