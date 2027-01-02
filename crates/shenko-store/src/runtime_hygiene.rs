//! Read-only, bounded queries for runtime execution hygiene projections:
//!
//! * [`Store::active_background_tasks`] reads currently in-flight non-terminal
//!   tasks for a subject using the existing `idx_tasks_agent_revision` index.
//! * [`Store::recent_outbound_publications`] reads recent outbound publication
//!   intents joined with durable `operations`, `evidence_receipts` and
//!   `reconciliation_cases` using existing indexes, truthfully distinguishing
//!   E1-confirmed deliveries from still-unknown or acknowledged-unknown rows
//!   (Kernel K5).
//!
//! Neither query mutates state, neither performs an unbounded table scan, and
//! neither requires any SQLite schema or index migration.

use chrono::{DateTime, NaiveDateTime, Utc};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use shenko_types::channel::{
    ChannelReceipt, ConfirmedOutboundLookup, ConfirmedOutboundMessage, OutboundLookupError,
};
use shenko_types::error::ShenkoError;
use shenko_types::evidence::EvidenceReceipt;
use shenko_types::ids::EntityId;
use shenko_types::object::Digest;
use shenko_types::operation::{EffectStatus, OperationOutcome, OperationRecord, OperationState};
use shenko_types::subject::PublicationIntent;
use shenko_types::task::{TASK_TITLE_MEMO_KEY, TaskRecord, TaskState};

use crate::store::{Store, storage_error};

/// Maximum characters retained in a single-line outbound publication preview.
const MAX_PUBLICATION_PREVIEW_CHARS: usize = 72;

/// One non-terminal background/delegated task currently active for a subject.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveBackgroundTask {
    pub task_id: EntityId,
    pub kind: String,
    pub state: String,
    pub started_at: Option<DateTime<Utc>>,
    pub created_at: String,
    pub title: Option<String>,
    pub background: bool,
    pub abort_requested: bool,
    pub waiting_on_count: usize,
    pub sleeping_until: Option<DateTime<Utc>>,
    #[serde(flatten)]
    pub facts: TaskFacts,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskFacts {
    pub has_outcome: bool,
    pub sealed_at: Option<DateTime<Utc>>,
    pub outcome: Option<shenko_types::task::TaskOutcome>,
    pub operation: Option<serde_json::Value>,
    pub parked: Option<String>,
    pub children: Vec<TaskChild>,
    pub children_truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskChild {
    pub task_id: EntityId,
    pub kind: String,
    pub state: String,
    pub elapsed_secs: Option<i64>,
    pub blocking: bool,
}

/// Bounded read-only snapshot of active in-flight tasks for one subject.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveBackgroundTasksSummary {
    pub tasks: Vec<ActiveBackgroundTask>,
    /// Total active tasks observed inside the bounded scan window (may exceed
    /// `tasks.len()` when `limit` caps the returned list).
    pub total_active_observed: usize,
    /// True when the scan hit `scan_limit` rows, so older active tasks outside
    /// the recent revision window may exist.
    pub scan_truncated: bool,
}

/// Truthful durable ledger classification of one outbound publication (K5).
///
/// Never infers confirmation from timeout, dispatch attempt, or local guesses:
/// `Confirmed` requires durable E1 `OperationState::Resolved` +
/// `OperationOutcome::Succeeded` + `EffectStatus::Complete` without conflict.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboundPublicationStatus {
    Confirmed,
    FailedNoEffect,
    CancelledNoEffect,
    Pending,
    AcknowledgedUnknown,
    Unknown,
}

/// Compact, bounded record of one recent outbound publication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundPublicationRecord {
    pub intent_id: EntityId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<EntityId>,
    pub channel: String,
    pub account: String,
    pub target_kind: String,
    pub target_id: String,
    /// First 8 hex characters of BLAKE3 over the publication content (and image
    /// locator when present) for compact deduplication reference.
    pub content_hash: String,
    pub content_preview: String,
    pub has_image: bool,
    pub status: OutboundPublicationStatus,
    pub timestamp: Option<DateTime<Utc>>,
    /// Full, untruncated provider message ID from an E1-confirmed accepted
    /// receipt (only populated for `Confirmed` records).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_message_id: Option<String>,
    /// Bounded, redacted diagnostic summary for an uncertain (`Unknown`)
    /// receipt so the subject can distinguish timeouts/5xx from restarts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diagnostic: Option<String>,
}

/// Bounded read-only summary of recent outbound publications, strictly
/// separating E1-confirmed sends from unreconciled Unknown and archived
/// acknowledged-unknown entries.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundPublicationSummary {
    pub confirmed: Vec<OutboundPublicationRecord>,
    pub unknown: Vec<OutboundPublicationRecord>,
    pub total_unknown_observed: usize,
    pub acknowledged_unknown_count: usize,
    pub pending_count: usize,
    pub failed_no_effect_count: usize,
    pub scan_truncated: bool,
}

fn parse_store_timestamp(raw: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(raw)
        .map(|dt| dt.to_utc())
        .or_else(|_| {
            NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S%.f").map(|dt| dt.and_utc())
        })
        .ok()
}

fn single_line_preview(content: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut last_space = false;
    let mut count = 0usize;
    for ch in content.trim().chars() {
        let normalized = if ch.is_whitespace() { ' ' } else { ch };
        if normalized == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        if count >= max_chars {
            out.push('…');
            break;
        }
        out.push(normalized);
        count += 1;
    }
    out
}

fn short_publication_hash(content: &str, image: Option<&str>) -> String {
    let mut material = content.as_bytes().to_vec();
    if let Some(image) = image {
        material.push(0);
        material.extend_from_slice(image.as_bytes());
    }
    let hex = Digest::blake3(&material).0;
    let stripped = hex.strip_prefix("blake3:").unwrap_or(&hex);
    stripped.chars().take(8).collect()
}

fn classify_publication_status(
    dispatch_state: &str,
    operation: Option<&OperationRecord>,
    reconciliation_state: Option<&str>,
) -> OutboundPublicationStatus {
    // Durable E1 operation resolution takes precedence over stale intent states
    // (`unknown` / `acknowledged` / `claimed`): once E1 proves a definite
    // resolved outcome without conflict, report that exact fact (K5).
    if let Some(op) = operation {
        if op.state == OperationState::Resolved && !op.outcome_conflict {
            match (op.outcome, op.effect_status) {
                (Some(OperationOutcome::Succeeded), EffectStatus::Complete) => {
                    return OutboundPublicationStatus::Confirmed;
                }
                (Some(OperationOutcome::Failed), EffectStatus::None) => {
                    return OutboundPublicationStatus::FailedNoEffect;
                }
                (Some(OperationOutcome::Cancelled), EffectStatus::None) => {
                    return OutboundPublicationStatus::CancelledNoEffect;
                }
                _ => {
                    // Resolved with Unknown/Partial effect, Interrupted, or missing
                    // outcome MUST stay Unknown (or AcknowledgedUnknown if X11).
                }
            }
        } else if matches!(op.state, OperationState::Prepared | OperationState::InFlight) {
            return OutboundPublicationStatus::Pending;
        }
    }

    if reconciliation_state == Some("acknowledged_unknown") || dispatch_state == "acknowledged" {
        return OutboundPublicationStatus::AcknowledgedUnknown;
    }

    if operation.is_none() {
        match dispatch_state {
            "blocked" => return OutboundPublicationStatus::FailedNoEffect,
            "ready" => return OutboundPublicationStatus::Pending,
            _ => return OutboundPublicationStatus::Unknown,
        }
    }

    OutboundPublicationStatus::Unknown
}

fn task_state_label(state: &TaskState) -> (&'static str, usize, Option<DateTime<Utc>>) {
    match state {
        TaskState::Pending { .. } => ("pending", 0, None),
        TaskState::Running { .. } => ("running", 0, None),
        TaskState::Waiting { on_task_ids, .. } => ("waiting", on_task_ids.len(), None),
        TaskState::Sleeping { until_utc, .. } => ("sleeping", 0, Some(*until_utc)),
        TaskState::Completing { .. } => ("completing", 0, None),
        TaskState::Terminal { .. } => ("terminal", 0, None),
    }
}

fn resolved_operation_state_label(op: &OperationRecord) -> Option<&'static str> {
    if op.state == OperationState::Reconciling {
        return Some("reconciling");
    }
    if op.state != OperationState::Resolved {
        return None;
    }
    if op.outcome_conflict || op.effect_status == EffectStatus::Unknown {
        return Some("unknown");
    }
    match op.outcome {
        Some(OperationOutcome::Succeeded) => Some("executed"),
        Some(OperationOutcome::Failed) => Some("failed"),
        Some(OperationOutcome::Cancelled) if op.effect_status == EffectStatus::None => {
            Some("cancelled")
        }
        Some(OperationOutcome::Interrupted) => Some("interrupted"),
        _ => Some("unknown"),
    }
}

fn effective_task_state_label(
    record: &TaskRecord,
    operation: Option<&OperationRecord>,
) -> &'static str {
    if record.is_terminal() {
        return "terminal";
    }
    if matches!(record.state, TaskState::Completing { .. }) {
        return "completing";
    }
    if let Some(op) = operation
        && let Some(label) = resolved_operation_state_label(op)
    {
        return label;
    }
    if operation.is_none() && crate::child::park_reason(record) == Some("handler_failed") {
        return "failed";
    }
    task_state_label(&record.state).0
}

fn read_task_operation(
    conn: &rusqlite::Connection,
    record: &TaskRecord,
) -> anyhow::Result<Option<OperationRecord>> {
    let Some(op) = crate::child::memo_uuid(record, crate::child::NATIVE_OPERATION_ID) else {
        return Ok(None);
    };
    let row: Option<String> = conn
        .query_row(
            "SELECT data FROM operations WHERE operation_id=?1",
            [op.to_string()],
            |r| r.get(0),
        )
        .optional()?;
    let Some(raw) = row else {
        return Ok(None);
    };
    let operation: OperationRecord = serde_json::from_str(&raw)?;
    anyhow::ensure!(operation.task_id == record.task_id, "task operation mismatch");
    Ok(Some(operation))
}

fn task_facts_with_operation(
    conn: &rusqlite::Connection,
    record: &TaskRecord,
    all_children: bool,
) -> anyhow::Result<(TaskFacts, Option<OperationRecord>)> {
    let id = record.task_id.to_string();
    let now = Utc::now();
    let mut facts = TaskFacts {
        has_outcome: matches!(record.state, TaskState::Completing { .. } | TaskState::Terminal { .. }),
        parked: crate::child::park_reason(record).map(str::to_owned),
        ..Default::default()
    };
    if matches!(record.state, TaskState::Completing { .. }) {
        let at: Option<String> = conn.query_row("SELECT created_at FROM commit_log WHERE seq=?1 AND ledger_id=?2",
            params![record.updated_commit.seq.0, record.updated_commit.ledger_id.to_string()], |row| row.get(0)).optional()?;
        facts.sealed_at = at.as_deref().and_then(parse_store_timestamp);
        facts.outcome = record.memos.get(crate::child::NATIVE_COMPLETION)
            .and_then(|memo| memo.get("outcome")).map(|v| serde_json::from_value(v.clone())).transpose()?;
    } else if record.is_terminal() {
        facts.outcome = crate::child::read_result_for_task(conn, record.task_id)?.map(|r| r.outcome);
    }
    let operation = read_task_operation(conn, record)?;
    if let Some(operation) = &operation {
        let mut op_json = serde_json::json!({
            "operation_id": operation.operation_id,
            "state": operation.state,
            "effect": operation.effect_status,
            "outcome": operation.outcome,
            "logical_key": single_line_preview(&operation.logical_key, 80)
        });
        if operation.outcome_conflict {
            op_json["outcome_conflict"] = serde_json::json!(true);
        }
        facts.operation = Some(op_json);
    }
    if all_children || matches!(record.state, TaskState::Completing { .. }) {
        // 与父任务结算共用阻塞条件，按原始 owner 索引读取，不扫描整张任务表。
        let mut query = conn.prepare_cached(&format!("{} LIMIT 17", crate::child::UNFINISHED_CHILDREN_SQL))?;
        let mut rows = query.query([&id])?;
        while let Some(row) = rows.next()? {
            if facts.children.len() == 16 { facts.children_truncated = true; break; }
            let child: TaskRecord = serde_json::from_str(&row.get::<_, String>(2)?)?;
            if child.agent_id != record.agent_id || child.memos.contains_key(crate::child::COGNITION_IMPORTED) { continue; }
            let blocking = !row.get::<_, bool>(1)? || crate::child::unfinished_children(conn, child.task_id)?;
            facts.children.push(TaskChild { task_id: child.task_id, kind: child.kind,
                state: task_state_label(&child.state).0.to_owned(), blocking,
                elapsed_secs: child.first_run_at.map(|at| (now-at).num_seconds().max(0)) });
        }
        if all_children && !facts.children_truncated {
            let mut ended = conn.prepare_cached("SELECT data FROM tasks WHERE json_extract(data,'$.owner.kind')='task'
                AND json_extract(data,'$.owner.id')=?1 AND json_extract(data,'$.state.status')='terminal' LIMIT 17")?;
            let mut rows = ended.query([&id])?;
            while let Some(row) = rows.next()? {
                if facts.children.len() == 16 { facts.children_truncated = true; break; }
                let child: TaskRecord = serde_json::from_str(&row.get::<_, String>(0)?)?;
                if child.agent_id != record.agent_id || child.memos.contains_key(crate::child::COGNITION_IMPORTED) { continue; }
                facts.children.push(TaskChild { task_id: child.task_id, kind: child.kind, state: "terminal".into(), blocking: false,
                    elapsed_secs: child.first_run_at.zip(child.terminal_at).map(|(start,end)| (end-start).num_seconds().max(0)) });
            }
        }
    }
    Ok((facts, operation))
}

impl Store {
    /// 直接按 ID 读主键，不受最近活动窗口影响。列表最多读 512 条同主体任务。
    pub fn inspect_tasks(&self, agent: EntityId, branch: EntityId, id: Option<EntityId>,
        state: Option<&str>, limit: usize, exclude: Option<EntityId>) -> anyhow::Result<serde_json::Value> {
        let conn = self.ledger.conn.lock();
        let head = crate::child::read_head(&conn, agent)?;
        anyhow::ensure!(head.branch_id.0 == branch.0, "subject branch changed");
        let records = if let Some(id) = id {
            crate::child::read_task(&conn, id)?.into_iter().collect::<Vec<_>>()
        } else {
            let mut query = conn.prepare_cached("SELECT data FROM tasks WHERE json_extract(data,'$.agent_id')=?1
                ORDER BY updated_commit_seq DESC LIMIT 513")?;
            let mut rows = query.query([agent.to_string()])?;
            let mut records = Vec::new();
            while let Some(row) = rows.next()? { records.push(serde_json::from_str(&row.get::<_,String>(0)?)?); }
            records
        };
        let mut truncated = records.len() > 512;
        let now = Utc::now();
        let mut tasks = Vec::new();
        for task in records.into_iter().take(512) {
            let label = task_state_label(&task.state).0;
            if task.agent_id != agent || Some(task.task_id) == exclude || state.is_some_and(|s| s != label)
                || matches!(task.kind.as_str(), "subject_root" | "subject_publication")
                || task.memos.contains_key(crate::child::COGNITION_IMPORTED)
                || !crate::child::task_in_current_branch(&conn, &task, &head)? { continue; }
            if tasks.len() == limit.clamp(1, 16) { truncated = true; break; }
            let (facts, _) = task_facts_with_operation(&conn, &task, true)?;
            let mut row = serde_json::to_value(&facts)?;
            row["task_id"] = serde_json::json!(task.task_id);
            row["kind"] = serde_json::json!(task.kind);
            row["state"] = serde_json::json!(label);
            row["abort_requested"] = serde_json::json!(task.abort_request.is_some());
            row["elapsed_secs"] = serde_json::json!(task.first_run_at.map(|at| (task.terminal_at.unwrap_or(now)-at).num_seconds().max(0)));
            if label == "completing" {
                row["delivery"] = serde_json::json!("结果已封存待交付");
                row["sealed_secs"] = serde_json::json!(facts.sealed_at.map(|at| (now-at).num_seconds().max(0)));
            }
            tasks.push(row);
        }
        Ok(serde_json::json!({"status":"ok", "op":"tasks", "as_of":now, "tasks":tasks, "truncated":truncated}))
    }

    /// Resolve a canonical lowercase `task_id` prefix `[canonical, upper)` to a
    /// visible task on `agent`'s current `branch` using keyset-paginated
    /// primary-key B-tree range scans on `tasks`. Fails closed with
    /// [`IdPrefixMatch::PrefixTooBroad`] if the bounded probe budget is hit
    /// before the prefix range is exhausted.
    pub fn resolve_inspect_task_id_prefix(
        &self,
        agent: EntityId,
        branch: EntityId,
        canonical: &str,
        upper: &str,
        exclude: Option<EntityId>,
    ) -> anyhow::Result<crate::history_inspect::IdPrefixMatch> {
        use crate::history_inspect::{IdPrefixMatch, MAX_PREFIX_CANDIDATES, PREFIX_PAGE_SIZE};

        let conn = self.ledger.conn.lock();
        let head = crate::child::read_head(&conn, agent)?;
        anyhow::ensure!(head.branch_id.0 == branch.0, "subject branch changed");
        let mut cursor: Option<String> = None;
        let mut matches = Vec::new();
        let mut examined: usize = 0;
        loop {
            let mut stmt = if cursor.is_some() {
                conn.prepare_cached(
                    "SELECT task_id, data
                     FROM tasks
                     WHERE task_id > ?1 AND task_id < ?2
                     ORDER BY task_id
                     LIMIT ?3",
                )?
            } else {
                conn.prepare_cached(
                    "SELECT task_id, data
                     FROM tasks
                     WHERE task_id >= ?1 AND task_id < ?2
                     ORDER BY task_id
                     LIMIT ?3",
                )?
            };
            let bound = cursor.as_deref().unwrap_or(canonical);
            let mut rows = stmt.query(params![bound, upper, PREFIX_PAGE_SIZE])?;
            let mut page_rows = 0usize;
            let mut last_id: Option<String> = None;
            while let Some(row) = rows.next()? {
                page_rows += 1;
                let raw_task_id: String = row.get(0)?;
                let raw_data: String = row.get(1)?;
                last_id = Some(raw_task_id);
                let task: TaskRecord = serde_json::from_str(&raw_data)?;
                if task.agent_id != agent
                    || Some(task.task_id) == exclude
                    || matches!(task.kind.as_str(), "subject_root" | "subject_publication")
                    || task.memos.contains_key(crate::child::COGNITION_IMPORTED)
                    || !crate::child::task_in_current_branch(&conn, &task, &head)?
                {
                    continue;
                }
                if !matches.contains(&task.task_id) {
                    matches.push(task.task_id);
                    if matches.len() >= 2 {
                        return Ok(IdPrefixMatch::Ambiguous(matches));
                    }
                }
            }
            drop(rows);
            drop(stmt);
            examined += page_rows;
            if (page_rows as i64) < PREFIX_PAGE_SIZE {
                break;
            }
            let Some(last_id) = last_id else {
                break;
            };
            if examined >= MAX_PREFIX_CANDIDATES {
                let has_more: bool = conn.query_row(
                    "SELECT EXISTS(
                         SELECT 1 FROM tasks
                         WHERE task_id > ?1 AND task_id < ?2
                         LIMIT 1
                     )",
                    params![&last_id, upper],
                    |row| row.get(0),
                )?;
                if has_more {
                    return Ok(IdPrefixMatch::PrefixTooBroad { observed: matches });
                }
                break;
            }
            cursor = Some(last_id);
        }
        Ok(match matches.as_slice() {
            [only] => IdPrefixMatch::Unique(*only),
            _ => IdPrefixMatch::NotFound,
        })
    }

    /// Read currently active (non-terminal) background/delegated tasks for
    /// `agent_id` using a strictly bounded scan over `idx_tasks_agent_revision`.
    pub fn active_background_tasks(
        &self,
        agent_id: EntityId,
        limit: usize,
        scan_limit: usize,
    ) -> Result<ActiveBackgroundTasksSummary, ShenkoError> {
        let limit = limit.clamp(1, 64);
        let scan_limit = scan_limit.clamp(limit, 2048);
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT data, created_at
                 FROM tasks
                 WHERE json_extract(data,'$.agent_id') = ?1
                 ORDER BY updated_commit_seq DESC
                 LIMIT ?2",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![agent_id.to_string(), scan_limit as i64], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        let scan_truncated = rows.len() >= scan_limit;
        let head = crate::child::read_head(&conn, agent_id).map_err(storage_error)?;
        let mut tasks = Vec::new();
        let mut total_active_observed = 0usize;
        for (raw, created_at) in rows {
            let record: TaskRecord = match serde_json::from_str(&raw) {
                Ok(record) => record,
                Err(_) => continue,
            };
            if record.is_terminal()
                || matches!(record.kind.as_str(), "subject_root" | "subject_publication")
                || record.memos.contains_key("cognition_imported")
                || !crate::child::task_in_current_branch(&conn, &record, &head).map_err(storage_error)?
            {
                continue;
            }
            total_active_observed += 1;
            if tasks.len() >= limit {
                continue;
            }
            let (_, waiting_on_count, sleeping_until) = task_state_label(&record.state);
            let started_at = record
                .first_run_at
                .or_else(|| parse_store_timestamp(&created_at));
            let title = record
                .memos
                .get(TASK_TITLE_MEMO_KEY)
                .and_then(serde_json::Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(|t| single_line_preview(t, 48));
            let (facts, operation) =
                task_facts_with_operation(&conn, &record, false).map_err(storage_error)?;
            let state_label = effective_task_state_label(&record, operation.as_ref());
            tasks.push(ActiveBackgroundTask {
                facts,
                task_id: record.task_id,
                kind: record.kind,
                state: state_label.to_owned(),
                started_at,
                created_at,
                title,
                background: record.background,
                abort_requested: record.abort_request.is_some(),
                waiting_on_count,
                sleeping_until,
            });
        }
        Ok(ActiveBackgroundTasksSummary {
            tasks,
            total_active_observed,
            scan_truncated,
        })
    }

    /// Read recent outbound publications for `agent_id` using a strictly
    /// bounded CTE over `subject_intents_agent_revision`, joined with durable
    /// `operations`, `evidence_receipts` and `reconciliation_cases`.
    pub fn recent_outbound_publications(
        &self,
        agent_id: EntityId,
        max_confirmed: usize,
        max_unknown: usize,
        scan_limit: usize,
    ) -> Result<OutboundPublicationSummary, ShenkoError> {
        let max_confirmed = max_confirmed.min(32);
        let max_unknown = max_unknown.min(32);
        let scan_limit = scan_limit.clamp(16, 2048);
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "WITH recent_intents AS (
                    SELECT intent_id, step_id, agent_id, kind, payload, state, updated_seq
                    FROM subject_intents
                    WHERE agent_id = ?1
                    ORDER BY updated_seq DESC
                    LIMIT ?2
                 )
                 SELECT r.intent_id, r.payload, r.state,
                        COALESCE(t.created_at, s.created_at),
                        o.data,
                        (SELECT e.data FROM evidence_receipts e
                         WHERE e.operation_id = r.intent_id
                         ORDER BY e.updated_commit_seq DESC, e.receipt_id DESC LIMIT 1),
                        (SELECT rc.state FROM reconciliation_cases rc
                         WHERE rc.operation_id = r.intent_id
                         ORDER BY rc.created_commit_seq DESC, rc.rowid DESC LIMIT 1),
                        (SELECT COUNT(*) FROM recent_intents)
                 FROM recent_intents r
                 LEFT JOIN subject_steps s ON s.step_id = r.step_id
                 LEFT JOIN tasks t ON t.task_id = r.intent_id
                     AND json_extract(t.data,'$.agent_id') = r.agent_id
                 LEFT JOIN operations o ON o.operation_id = r.intent_id
                 WHERE r.kind = 'publication'
                 ORDER BY r.updated_seq DESC, r.intent_id DESC",
            )
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![agent_id.to_string(), scan_limit as i64], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            })
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;

        let mut summary = OutboundPublicationSummary::default();
        for (
            intent_id_raw,
            payload_raw,
            dispatch_state,
            recorded_at,
            operation_raw,
            receipt_raw,
            reconciliation_state,
            scanned_total,
        ) in rows
        {
            if scanned_total as usize >= scan_limit {
                summary.scan_truncated = true;
            }
            let Ok(intent_id) = intent_id_raw.parse::<EntityId>() else {
                continue;
            };
            let Ok(publication) = serde_json::from_str::<PublicationIntent>(&payload_raw) else {
                continue;
            };
            let operation = operation_raw
                .as_deref()
                .and_then(|raw| serde_json::from_str::<OperationRecord>(raw).ok());
            let evidence = receipt_raw
                .as_deref()
                .and_then(|raw| serde_json::from_str::<EvidenceReceipt>(raw).ok());
            let status = classify_publication_status(
                &dispatch_state,
                operation.as_ref(),
                reconciliation_state.as_deref(),
            );
            let timestamp = evidence
                .as_ref()
                .and_then(|e| e.observed_at)
                .or_else(|| recorded_at.as_deref().and_then(parse_store_timestamp));
            let operation_id = operation.as_ref().map(|op| op.operation_id);

            let build_record = |provider_message_id: Option<String>, diagnostic: Option<String>| {
                OutboundPublicationRecord {
                    intent_id,
                    operation_id,
                    channel: publication.target.channel.clone(),
                    account: publication.target.account.clone(),
                    target_kind: publication.target.kind.clone(),
                    target_id: publication.target.id.clone(),
                    content_hash: short_publication_hash(
                        &publication.content,
                        publication.target.image.as_deref(),
                    ),
                    content_preview: single_line_preview(
                        &publication.content,
                        MAX_PUBLICATION_PREVIEW_CHARS,
                    ),
                    has_image: publication.target.image.is_some(),
                    status,
                    timestamp,
                    provider_message_id,
                    diagnostic,
                }
            };

            match status {
                OutboundPublicationStatus::Confirmed => {
                    if summary.confirmed.len() < max_confirmed {
                        let provider_message_id = evidence
                            .as_ref()
                            .and_then(|ev| self.confirmed_provider_message_id(ev));
                        summary
                            .confirmed
                            .push(build_record(provider_message_id, None));
                    }
                }
                OutboundPublicationStatus::Unknown => {
                    summary.total_unknown_observed += 1;
                    if summary.unknown.len() < max_unknown {
                        let diagnostic = evidence
                            .as_ref()
                            .and_then(|ev| self.receipt_diagnostic(ev))
                            .and_then(|d| d.compact_text());
                        summary.unknown.push(build_record(None, diagnostic));
                    }
                }
                OutboundPublicationStatus::AcknowledgedUnknown => {
                    summary.acknowledged_unknown_count += 1;
                }
                OutboundPublicationStatus::Pending => {
                    summary.pending_count += 1;
                }
                OutboundPublicationStatus::FailedNoEffect
                | OutboundPublicationStatus::CancelledNoEffect => {
                    summary.failed_no_effect_count += 1;
                }
            }
        }
        Ok(summary)
    }

    fn confirmed_provider_message_id(&self, evidence: &EvidenceReceipt) -> Option<String> {
        let bytes = self.cas.read_object(&evidence.raw_ref.digest).ok()?;
        let receipt: ChannelReceipt = serde_json::from_slice(&bytes).ok()?;
        receipt
            .accepted
            .then_some(receipt.provider_message_id)
            .flatten()
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty())
    }

    /// Strict fail-closed receipt reader for retract target resolution:
    /// unreadable CAS bytes or corrupt/contradictory receipt JSON MUST surface
    /// `Unavailable` rather than silently skipping a candidate.
    fn strict_confirmed_provider_message_id(
        &self,
        intent_id: &str,
        receipt_raw: Option<&str>,
    ) -> Result<Option<String>, OutboundLookupError> {
        let raw = receipt_raw.ok_or_else(|| {
            OutboundLookupError::Unavailable(format!(
                "匹配候选 {intent_id} 缺少可验证回执，无法证明撤回目标唯一"
            ))
        })?;
        let evidence: EvidenceReceipt = serde_json::from_str(raw).map_err(|_| {
            OutboundLookupError::Unavailable(format!(
                "匹配候选 {intent_id} 的回执元数据损坏，无法证明撤回目标唯一"
            ))
        })?;
        let bytes = self.cas.read_object(&evidence.raw_ref.digest).map_err(|_| {
            OutboundLookupError::Unavailable(format!(
                "匹配候选 {intent_id} 的回执证据暂时不可读，无法证明撤回目标唯一"
            ))
        })?;
        let receipt: ChannelReceipt = serde_json::from_slice(&bytes).map_err(|_| {
            OutboundLookupError::Unavailable(format!(
                "匹配候选 {intent_id} 的回执内容无法解析，无法证明撤回目标唯一"
            ))
        })?;
        if !receipt.accepted {
            return Err(OutboundLookupError::Unavailable(format!(
                "匹配候选 {intent_id} 的回执状态与已确认记录矛盾，无法证明撤回目标唯一"
            )));
        }
        Ok(receipt
            .provider_message_id
            .map(|id| id.trim().to_owned())
            .filter(|id| !id.is_empty()))
    }

    /// Build a read-only confirmed-outbound lookup scoped to one explicit subject.
    pub fn outbound_lookup_for(
        self: &std::sync::Arc<Self>,
        agent_id: EntityId,
    ) -> std::sync::Arc<dyn ConfirmedOutboundLookup> {
        std::sync::Arc::new(AgentOutboundLookup {
            store: std::sync::Arc::clone(self),
            agent_id,
        })
    }

    /// Resolve a locally confirmed outbound message for one explicit `agent_id`.
    ///
    /// Uses the existing `subject_intents_publication (agent_id, intent_id)
    /// WHERE kind='publication'` partial index (no full-table scan and no temp
    /// B-tree sort), checks uniqueness across ALL eligible durable records for
    /// this subject/channel/account (never truncating at a fixed window), and
    /// fails closed (`Unavailable`) if any matching confirmed candidate's
    /// receipt or CAS payload cannot be read.
    pub fn resolve_confirmed_outbound_for_agent(
        &self,
        agent_id: EntityId,
        query: ConfirmedOutboundQuery<'_>,
    ) -> Result<ConfirmedOutboundMessage, OutboundLookupError> {
        let ConfirmedOutboundQuery {
            channel,
            account,
            operation_id_or_prefix,
            message_hash,
            target_kind,
            target_id,
        } = query;
        let op_query = operation_id_or_prefix
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let hash_query = message_hash.map(str::trim).filter(|s| !s.is_empty());
        if op_query.is_none() && hash_query.is_none() {
            return Err(OutboundLookupError::NotFound(
                "缺少 operation_id、intent_id 或 message_hash".into(),
            ));
        }
        let hash_lower = hash_query.map(str::to_ascii_lowercase);

        struct OutboundLookupRow {
            intent_id: String,
            payload_raw: String,
            operation_raw: Option<String>,
            receipt_raw: Option<String>,
            recorded_at: Option<String>,
        }

        let evaluate_row = |row: OutboundLookupRow| -> Result<Option<ConfirmedOutboundMessage>, OutboundLookupError> {
            let publication: PublicationIntent = serde_json::from_str(&row.payload_raw)
                .map_err(|_| {
                    OutboundLookupError::Unavailable(format!(
                        "本机发送意图 {} 载荷损坏或不可读，无法确认唯一撤回目标",
                        row.intent_id
                    ))
                })?;
            if publication.target.channel != channel {
                return Ok(None);
            }
            if !account.is_empty() && publication.target.account != account {
                return Ok(None);
            }
            if let Some(kind) = target_kind
                && publication.target.kind != kind
            {
                return Ok(None);
            }
            if let Some(tid) = target_id
                && publication.target.id != tid
            {
                return Ok(None);
            }
            let content_hash = short_publication_hash(
                &publication.content,
                publication.target.image.as_deref(),
            );
            if let Some(ref hq) = hash_lower
                && !content_hash.to_ascii_lowercase().starts_with(hq)
            {
                return Ok(None);
            }
            let Some(op_raw) = row.operation_raw.as_deref() else {
                return Ok(None);
            };
            let op: OperationRecord = serde_json::from_str(op_raw).map_err(|_| {
                OutboundLookupError::Unavailable(format!(
                    "匹配候选 {} 的操作记录损坏或不可读，无法证明撤回目标唯一",
                    row.intent_id
                ))
            })?;
            if op.state != OperationState::Resolved
                || op.outcome_conflict
                || op.outcome != Some(OperationOutcome::Succeeded)
                || op.effect_status != EffectStatus::Complete
            {
                return Ok(None);
            }
            let Some(provider_message_id) =
                self.strict_confirmed_provider_message_id(&row.intent_id, row.receipt_raw.as_deref())?
            else {
                return Ok(None);
            };
            let observed_at = row
                .receipt_raw
                .as_deref()
                .and_then(|raw| serde_json::from_str::<EvidenceReceipt>(raw).ok())
                .and_then(|ev| ev.observed_at)
                .or_else(|| row.recorded_at.as_deref().and_then(parse_store_timestamp));
            Ok(Some(ConfirmedOutboundMessage {
                operation_id: op.operation_id,
                channel: publication.target.channel,
                account: publication.target.account,
                target_kind: publication.target.kind,
                target_id: publication.target.id,
                content_hash,
                provider_message_id,
                timestamp: observed_at,
            }))
        };

        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<OutboundLookupRow> {
            Ok(OutboundLookupRow {
                intent_id: row.get(0)?,
                payload_raw: row.get(1)?,
                operation_raw: row.get(2)?,
                receipt_raw: row.get(3)?,
                recorded_at: row.get(4)?,
            })
        };

        // 1. Direct indexed primary-key lookup when the caller supplies a full UUID.
        if let Some(raw_op) = op_query
            && let Ok(exact_id) = raw_op.parse::<EntityId>()
        {
            let row = {
                let conn = self.ledger.conn.lock();
                conn.query_row(
                    "SELECT i.intent_id, i.payload, o.data,
                            (SELECT e.data FROM evidence_receipts e
                             WHERE e.operation_id = i.intent_id
                             ORDER BY e.updated_commit_seq DESC, e.receipt_id DESC LIMIT 1),
                            COALESCE(t.created_at, s.created_at)
                     FROM subject_intents i
                     LEFT JOIN subject_steps s ON s.step_id = i.step_id
                     LEFT JOIN tasks t ON t.task_id = i.intent_id
                     LEFT JOIN operations o ON o.operation_id = i.intent_id
                     WHERE i.agent_id = ?1 AND i.kind = 'publication' AND i.intent_id = ?2",
                    params![agent_id.to_string(), exact_id.to_string()],
                    map_row,
                )
                .optional()
                .map_err(|e| OutboundLookupError::Unavailable(format!("读取本机发送记录失败：{e}")))?
            };
            let Some(row) = row else {
                return Err(OutboundLookupError::NotFound(format!(
                    "找不到 operation_id={exact_id} 对应的本机发送记录"
                )));
            };
            let found = evaluate_row(row)?.ok_or_else(|| {
                OutboundLookupError::NotFound(format!(
                    "operation_id={exact_id} 不是当前账号已确认送达且带平台消息 ID 的消息（或与指定的 scope/target_id 不一致）"
                ))
            })?;
            return Ok(found);
        }

        if let Some(prefix) = op_query
            && prefix.len() < 4
        {
            return Err(OutboundLookupError::Ambiguous(format!(
                "operation_id 前缀 \"{prefix}\" 过短，请至少提供 4 位以上前缀或完整 UUID"
            )));
        }
        if let Some(hash) = hash_query
            && hash.len() < 6
        {
            return Err(OutboundLookupError::Ambiguous(format!(
                "message_hash \"{hash}\" 过短，请提供 8 位 hash 或改传 operation_id"
            )));
        }

        // 2. Indexed range scan over `subject_intents_publication (agent_id, intent_id)
        //    WHERE kind='publication'`, paginated in 256-row keyset chunks with no
        //    window truncation so uniqueness is proved across ALL eligible records
        //    without holding the ledger lock while reading CAS.
        let (range_lower, range_upper) = if let Some(prefix) = op_query {
            let lower = prefix.to_ascii_lowercase();
            if !lower
                .bytes()
                .all(|b| b.is_ascii_hexdigit() || b == b'-')
            {
                return Err(OutboundLookupError::NotFound(format!(
                    "找不到与 operation_id={prefix} 匹配的本机已确认发送消息"
                )));
            }
            let upper = next_ascii_prefix(&lower).ok_or_else(|| {
                OutboundLookupError::NotFound(format!(
                    "找不到与 operation_id={prefix} 匹配的本机已确认发送消息"
                ))
            })?;
            (Some(lower), Some(upper))
        } else {
            (None, None)
        };

        const KEYSET_BATCH: i64 = 256;
        let mut cursor_id: Option<String> = None;
        let mut matches = Vec::new();
        let agent_str = agent_id.to_string();

        loop {
            let batch: Vec<OutboundLookupRow> = {
                let conn = self.ledger.conn.lock();
                if let (Some(lower), Some(upper)) = (&range_lower, &range_upper) {
                    if let Some(after) = &cursor_id {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT i.intent_id, i.payload, o.data,
                                        (SELECT e.data FROM evidence_receipts e
                                         WHERE e.operation_id = i.intent_id
                                         ORDER BY e.updated_commit_seq DESC, e.receipt_id DESC LIMIT 1),
                                        COALESCE(t.created_at, s.created_at)
                                 FROM subject_intents i
                                 LEFT JOIN subject_steps s ON s.step_id = i.step_id
                                 LEFT JOIN tasks t ON t.task_id = i.intent_id
                                 LEFT JOIN operations o ON o.operation_id = i.intent_id
                                 WHERE i.agent_id = ?1 AND i.kind = 'publication'
                                   AND i.intent_id > ?2 AND i.intent_id < ?3
                                 ORDER BY i.intent_id
                                 LIMIT ?4",
                            )
                            .map_err(|e| {
                                OutboundLookupError::Unavailable(format!("查询本机发送记录失败：{e}"))
                            })?;
                        let mapped = stmt
                            .query_map(params![&agent_str, after, upper, KEYSET_BATCH], map_row)
                            .map_err(|e| {
                                OutboundLookupError::Unavailable(format!("查询本机发送记录失败：{e}"))
                            })?;
                        mapped
                            .collect::<rusqlite::Result<Vec<_>>>()
                            .map_err(|e| {
                                OutboundLookupError::Unavailable(format!("查询本机发送记录失败：{e}"))
                            })?
                    } else {
                        let mut stmt = conn
                            .prepare_cached(
                                "SELECT i.intent_id, i.payload, o.data,
                                        (SELECT e.data FROM evidence_receipts e
                                         WHERE e.operation_id = i.intent_id
                                         ORDER BY e.updated_commit_seq DESC, e.receipt_id DESC LIMIT 1),
                                        COALESCE(t.created_at, s.created_at)
                                 FROM subject_intents i
                                 LEFT JOIN subject_steps s ON s.step_id = i.step_id
                                 LEFT JOIN tasks t ON t.task_id = i.intent_id
                                 LEFT JOIN operations o ON o.operation_id = i.intent_id
                                 WHERE i.agent_id = ?1 AND i.kind = 'publication'
                                   AND i.intent_id >= ?2 AND i.intent_id < ?3
                                 ORDER BY i.intent_id
                                 LIMIT ?4",
                            )
                            .map_err(|e| {
                                OutboundLookupError::Unavailable(format!("查询本机发送记录失败：{e}"))
                            })?;
                        let mapped = stmt
                            .query_map(params![&agent_str, lower, upper, KEYSET_BATCH], map_row)
                            .map_err(|e| {
                                OutboundLookupError::Unavailable(format!("查询本机发送记录失败：{e}"))
                            })?;
                        mapped
                            .collect::<rusqlite::Result<Vec<_>>>()
                            .map_err(|e| {
                                OutboundLookupError::Unavailable(format!("查询本机发送记录失败：{e}"))
                            })?
                    }
                } else if let Some(after) = &cursor_id {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT i.intent_id, i.payload, o.data,
                                    (SELECT e.data FROM evidence_receipts e
                                     WHERE e.operation_id = i.intent_id
                                     ORDER BY e.updated_commit_seq DESC, e.receipt_id DESC LIMIT 1),
                                    COALESCE(t.created_at, s.created_at)
                             FROM subject_intents i
                             LEFT JOIN subject_steps s ON s.step_id = i.step_id
                             LEFT JOIN tasks t ON t.task_id = i.intent_id
                             LEFT JOIN operations o ON o.operation_id = i.intent_id
                             WHERE i.agent_id = ?1 AND i.kind = 'publication'
                               AND i.intent_id > ?2
                             ORDER BY i.intent_id
                             LIMIT ?3",
                        )
                        .map_err(|e| {
                            OutboundLookupError::Unavailable(format!("查询本机发送记录失败：{e}"))
                        })?;
                    let mapped = stmt
                        .query_map(params![&agent_str, after, KEYSET_BATCH], map_row)
                        .map_err(|e| {
                            OutboundLookupError::Unavailable(format!("查询本机发送记录失败：{e}"))
                        })?;
                    mapped
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .map_err(|e| {
                            OutboundLookupError::Unavailable(format!("查询本机发送记录失败：{e}"))
                        })?
                } else {
                    let mut stmt = conn
                        .prepare_cached(
                            "SELECT i.intent_id, i.payload, o.data,
                                    (SELECT e.data FROM evidence_receipts e
                                     WHERE e.operation_id = i.intent_id
                                     ORDER BY e.updated_commit_seq DESC, e.receipt_id DESC LIMIT 1),
                                    COALESCE(t.created_at, s.created_at)
                             FROM subject_intents i
                             LEFT JOIN subject_steps s ON s.step_id = i.step_id
                             LEFT JOIN tasks t ON t.task_id = i.intent_id
                             LEFT JOIN operations o ON o.operation_id = i.intent_id
                             WHERE i.agent_id = ?1 AND i.kind = 'publication'
                             ORDER BY i.intent_id
                             LIMIT ?2",
                        )
                        .map_err(|e| {
                            OutboundLookupError::Unavailable(format!("查询本机发送记录失败：{e}"))
                        })?;
                    let mapped = stmt
                        .query_map(params![&agent_str, KEYSET_BATCH], map_row)
                        .map_err(|e| {
                            OutboundLookupError::Unavailable(format!("查询本机发送记录失败：{e}"))
                        })?;
                    mapped
                        .collect::<rusqlite::Result<Vec<_>>>()
                        .map_err(|e| {
                            OutboundLookupError::Unavailable(format!("查询本机发送记录失败：{e}"))
                        })?
                }
            };

            let batch_len = batch.len();
            if let Some(last) = batch.last() {
                cursor_id = Some(last.intent_id.clone());
            }
            for row in batch {
                if let Some(item) = evaluate_row(row)? {
                    matches.push(item);
                    if matches.len() >= 2 {
                        break;
                    }
                }
            }
            if matches.len() >= 2 || (batch_len as i64) < KEYSET_BATCH {
                break;
            }
        }

        match matches.len() {
            0 => {
                let label = op_query
                    .map(|q| format!("operation_id={q}"))
                    .or_else(|| hash_query.map(|q| format!("message_hash={q}")))
                    .unwrap_or_default();
                Err(OutboundLookupError::NotFound(format!(
                    "找不到与 {label} 匹配的本机已确认发送消息"
                )))
            }
            1 => Ok(matches.remove(0)),
            _ => {
                let candidates: Vec<String> = matches
                    .iter()
                    .take(4)
                    .map(|m| m.operation_id.to_string())
                    .collect();
                Err(OutboundLookupError::Ambiguous(format!(
                    "匹配到多条已确认发送记录（{}），请改传更具体的完整 operation_id 或 provider_message_id",
                    candidates.join("、")
                )))
            }
        }
    }
}

fn next_ascii_prefix(prefix: &str) -> Option<String> {
    let mut bytes = prefix.as_bytes().to_vec();
    while let Some(last) = bytes.pop() {
        if last < 0x7f {
            bytes.push(last + 1);
            return String::from_utf8(bytes).ok();
        }
    }
    None
}

/// Query filter for resolving one locally confirmed outbound message.
#[derive(Debug, Clone, Copy)]
pub struct ConfirmedOutboundQuery<'a> {
    pub channel: &'a str,
    pub account: &'a str,
    pub operation_id_or_prefix: Option<&'a str>,
    pub message_hash: Option<&'a str>,
    pub target_kind: Option<&'a str>,
    pub target_id: Option<&'a str>,
}

struct AgentOutboundLookup {
    store: std::sync::Arc<Store>,
    agent_id: EntityId,
}

impl ConfirmedOutboundLookup for AgentOutboundLookup {
    fn resolve_confirmed_outbound(
        &self,
        channel: &str,
        account: &str,
        operation_id_or_prefix: Option<&str>,
        message_hash: Option<&str>,
        target_kind: Option<&str>,
        target_id: Option<&str>,
    ) -> Result<ConfirmedOutboundMessage, OutboundLookupError> {
        self.store.resolve_confirmed_outbound_for_agent(
            self.agent_id,
            ConfirmedOutboundQuery {
                channel,
                account,
                operation_id_or_prefix,
                message_hash,
                target_kind,
                target_id,
            },
        )
    }
}

impl ConfirmedOutboundLookup for Store {
    fn resolve_confirmed_outbound(
        &self,
        channel: &str,
        account: &str,
        operation_id_or_prefix: Option<&str>,
        message_hash: Option<&str>,
        target_kind: Option<&str>,
        target_id: Option<&str>,
    ) -> Result<ConfirmedOutboundMessage, OutboundLookupError> {
        let agent_id = self
            .get_existing_agent_id()
            .map_err(|e| OutboundLookupError::Unavailable(format!("读取本机主体身份失败：{e}")))?
            .ok_or_else(|| OutboundLookupError::Unavailable("尚未初始化本地主体身份".into()))?;
        self.resolve_confirmed_outbound_for_agent(
            agent_id,
            ConfirmedOutboundQuery {
                channel,
                account,
                operation_id_or_prefix,
                message_hash,
                target_kind,
                target_id,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_types::commit::CommitRef;
    use shenko_types::ids::{
        BranchId, ControllerEpoch, LedgerSeq, RecordRevision, RuntimeGeneration, TaskRevision,
    };
    use shenko_types::object::{ArtifactRef, ObjectRef, SchemaRef, VersionRef};
    use shenko_types::operation::{AuthorityRef, OperationContractRef};
    use shenko_types::output::PublicationTarget;
    use shenko_types::subject::{
        GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState,
    };
    use shenko_types::task::{DispatchEligibility, ImplementationRef, RunMode, TaskOwner};

    struct TempRoot(std::path::PathBuf);
    impl Drop for TempRoot {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn obj_ref() -> ObjectRef {
        ObjectRef {
            locator: "cas://obj".into(),
            digest: Digest::blake3(b"obj"),
            bytes: 3,
            media_type: "application/octet-stream".into(),
            store_namespace: "test".into(),
            codec: SchemaRef {
                name: "test".into(),
                major: 1,
                digest: Digest::blake3(b"test-schema"),
            },
        }
    }

    fn reader_ref() -> VersionRef {
        VersionRef {
            artifact: ArtifactRef {
                digest: Digest::blake3(b"reader"),
                locator: "builtin://reader".into(),
            },
            symbol: "reader".into(),
            schema: SchemaRef {
                name: "reader".into(),
                major: 1,
                digest: Digest::blake3(b"reader-schema"),
            },
        }
    }

    fn init_subject(store: &Store) -> (SubjectBranchHead, SubjectStep) {
        let agent = EntityId::new();
        let ledger_id = store.ledger.ledger_id();
        let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
        let object = store
            .cas
            .seal_object(b"seed", "text/plain", "test", "raw", 1)
            .unwrap()
            .object;
        let first_id = EntityId::new();
        let genesis = SubjectGenesis {
            genesis_id: EntityId::new(),
            subject_id: agent,
            bootstrap_id: EntityId::new(),
            launch_id: EntityId::new(),
            seed_manifest_ref: object.clone(),
            initial_profile_ref: object.clone(),
            home_manifest_ref: object.clone(),
            bootstrap_event_ref: object.clone(),
            created_commit: precommit,
        };
        let head = SubjectBranchHead {
            branch_origin: None,
            agent_id: agent,
            branch_id: BranchId::new(),
            subject_root_task_id: EntityId::new(),
            controller_epoch: ControllerEpoch(1),
            software_generation: RuntimeGeneration("fixture-gen".into()),
            genesis_ref: GenesisRef {
                ledger_id,
                genesis_id: genesis.genesis_id,
            },
            committed_step_no: 0,
            committed_step_id: None,
            committed_at: precommit,
            next_step_id: first_id,
            mode: SubjectMode::Active,
            mode_reason_ref: None,
            record_revision: RecordRevision(0),
        };
        let first = SubjectStep {
            step_id: first_id,
            branch_id: head.branch_id.clone(),
            step_no: 1,
            expected_parent_commit: precommit,
            controller_epoch: head.controller_epoch,
            software_generation: head.software_generation.clone(),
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
        let root_task = TaskRecord::subject_root(head.subject_root_task_id, agent, object, precommit);
        store
            .initialize_genesis(&genesis, &head, &first, &root_task)
            .unwrap();
        (head, first)
    }

    fn make_task(
        agent_id: EntityId,
        kind: &str,
        state: TaskState,
        title: Option<&str>,
    ) -> TaskRecord {
        let mut memos = serde_json::Map::new();
        if let Some(title) = title {
            memos.insert(TASK_TITLE_MEMO_KEY.into(), serde_json::json!(title));
        }
        TaskRecord {
            record_schema_version: 1,
            task_id: EntityId::new(),
            task_revision: TaskRevision(1),
            record_revision: RecordRevision(1),
            agent_id,
            conversation_id: agent_id,
            owner: TaskOwner::Conversation { id: agent_id },
            background: true,
            kind: kind.into(),
            definition_version: 1,
            implementation_ref: ImplementationRef {
                plugin_id: EntityId::nil(),
                artifact_digest: Digest::blake3(b"impl"),
                registry_revision: 1,
            },
            input_ref: obj_ref(),
            state,
            abort_request: None,
            memos,
            residual_case_ids: vec![],
            created_by_step_id: None,
            dispatch_eligibility: DispatchEligibility::Ready,
            no_progress_crashes: 0,
            first_run_at: Some(Utc::now() - chrono::Duration::seconds(42)),
            terminal_at: None,
            created_commit: CommitRef::new(EntityId::new(), LedgerSeq(1)),
            updated_commit: CommitRef::new(EntityId::new(), LedgerSeq(1)),
        }
    }

    fn make_op(
        id: EntityId,
        state: OperationState,
        outcome: Option<OperationOutcome>,
        effect: EffectStatus,
    ) -> OperationRecord {
        OperationRecord {
            record_schema_version: 1,
            operation_id: id,
            record_revision: RecordRevision(1),
            task_id: id,
            logical_key: format!("pub-{id}"),
            operation_name: "channel.send".into(),
            input_schema_version: 1,
            output_schema_version: 1,
            final_input_ref: obj_ref(),
            input_digest: Digest::blake3(b"in"),
            contract_ref: OperationContractRef {
                plugin_id: EntityId::nil(),
                artifact_digest: Digest::blake3(b"a"),
                contract_digest: Digest::blake3(b"c"),
                receipt_reader_ref: reader_ref(),
            },
            resource_bindings_ref: obj_ref(),
            authority_ref: AuthorityRef {
                delegation_id: id,
                delegation_revision: RecordRevision(1),
                decision_ref: id,
            },
            acceptance_predicate_ref: obj_ref(),
            retry_contract_ref: obj_ref(),
            checkpoint_scope_ref: None,
            state,
            outcome,
            outcome_conflict: false,
            effect_status: effect,
            retry_of: None,
            compensates: None,
            possible_duplicate_of: vec![],
            prepared_commit: CommitRef::new(EntityId::new(), LedgerSeq(1)),
            evidence_through: Some(CommitRef::new(EntityId::new(), LedgerSeq(2))),
        }
    }

    #[test]
    fn bounded_hygiene_queries_report_inflight_tasks_and_truthful_e1_publications() {
        let root = std::env::temp_dir().join(format!("shenko-hygiene-store-{}", EntityId::new()));
        std::fs::create_dir_all(&root).unwrap();
        let _guard = TempRoot(root.clone());
        let store = Store::open(root.join("store.db"), root.join("cas")).unwrap();
        let (head, step) = init_subject(&store);
        let agent = head.agent_id;

        // Insert active & terminal tasks via SQL to test bounded query directly.
        let running_bash = make_task(
            agent,
            "bash",
            TaskState::Running {
                checkpoint_ref: None,
                invocation_id: EntityId::new(),
                mode: RunMode::Run,
                epoch: ControllerEpoch(1),
            },
            Some("render svg"),
        );
        let pending_child = make_task(
            agent,
            "model.child",
            TaskState::Pending { checkpoint_ref: None },
            None,
        );
        let done_bash = make_task(
            agent,
            "bash",
            TaskState::Terminal {
                outcome_ref: obj_ref(),
            },
            Some("already done"),
        );
        {
            let conn = store.ledger.conn.lock();
            for (seq, task) in [(10i64, &running_bash), (11, &pending_child), (12, &done_bash)] {
                conn.execute(
                    "INSERT INTO tasks(task_id, record_revision, data, updated_commit_seq) VALUES(?1, 1, ?2, ?3)",
                    params![task.task_id.to_string(), serde_json::to_string(task).unwrap(), seq],
                )
                .unwrap();
            }

            // Insert 4 publications: Confirmed, Unknown (Reconciling), Partial-Fail (MUST stay Unknown), AcknowledgedUnknown.
            let insert_pub = |seq: i64, room: &str, text: &str, intent_state: &str, op: OperationRecord| {
                let intent_id = op.operation_id;
                let intent = PublicationIntent {
                    intent_id,
                    target: PublicationTarget::new("chat", "group", room, "bot-1"),
                    content: text.into(),
                    reply_grant_id: None,
                };
                conn.execute(
                    "INSERT INTO subject_intents(intent_id, step_id, agent_id, kind, contract, payload, decision_ref, state, created_seq, updated_seq)
                     VALUES(?1, ?2, ?3, 'publication', 'channel.publish/v1', ?4, '{}', ?5, ?6, ?6)",
                    params![
                        intent_id.to_string(),
                        step.step_id.to_string(),
                        agent.to_string(),
                        serde_json::to_string(&intent).unwrap(),
                        intent_state,
                        seq
                    ],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO operations(operation_id, record_revision, data, updated_commit_seq)
                     VALUES(?1, 1, ?2, ?3)",
                    params![intent_id.to_string(), serde_json::to_string(&op).unwrap(), seq],
                )
                .unwrap();
            };

            insert_pub(
                20,
                "room-1",
                "Report delivered",
                "settled",
                make_op(
                    EntityId::new(),
                    OperationState::Resolved,
                    Some(OperationOutcome::Succeeded),
                    EffectStatus::Complete,
                ),
            );
            insert_pub(
                21,
                "room-2",
                "Ambiguous send",
                "unknown",
                make_op(
                    EntityId::new(),
                    OperationState::Reconciling,
                    None,
                    EffectStatus::Unknown,
                ),
            );
            insert_pub(
                22,
                "room-3",
                "Partial failure send",
                "unknown",
                make_op(
                    EntityId::new(),
                    OperationState::Resolved,
                    Some(OperationOutcome::Failed),
                    EffectStatus::Partial,
                ),
            );
            insert_pub(
                23,
                "room-4",
                "Archived unknown send",
                "acknowledged",
                make_op(
                    EntityId::new(),
                    OperationState::Reconciling,
                    None,
                    EffectStatus::Unknown,
                ),
            );
        }

        let active = store.active_background_tasks(agent, 8, 64).unwrap();
        assert_eq!(active.total_active_observed, 2);
        assert_eq!(active.tasks.len(), 2);
        assert!(active.tasks.iter().any(|t| t.task_id == running_bash.task_id && t.kind == "bash" && t.state == "running" && t.title.as_deref() == Some("render svg")));
        assert!(active.tasks.iter().any(|t| t.task_id == pending_child.task_id && t.kind == "model.child" && t.state == "pending"));
        assert!(!active.tasks.iter().any(|t| t.task_id == done_bash.task_id));

        let pubs = store.recent_outbound_publications(agent, 8, 8, 64).unwrap();
        assert_eq!(pubs.confirmed.len(), 1);
        assert_eq!(pubs.confirmed[0].target_id, "room-1");
        assert_eq!(pubs.confirmed[0].content_preview, "Report delivered");
        assert_eq!(pubs.confirmed[0].content_hash.len(), 8);
        assert_eq!(pubs.confirmed[0].status, OutboundPublicationStatus::Confirmed);
        // Both Reconciling/Unknown and Resolved/Failed/Partial stay Unknown (K5).
        assert_eq!(pubs.total_unknown_observed, 2);
        assert_eq!(pubs.unknown.len(), 2);
        assert_eq!(pubs.acknowledged_unknown_count, 1);
    }

    #[test]
    fn confirmed_outbound_exposes_full_provider_message_id_lookup_and_unknown_diagnostic() {
        let root = std::env::temp_dir().join(format!("shenko-hygiene-lookup-{}", EntityId::new()));
        std::fs::create_dir_all(&root).unwrap();
        let _guard = TempRoot(root.clone());
        let store = Store::open(root.join("store.db"), root.join("cas")).unwrap();
        let (head, step) = init_subject(&store);
        let agent = head.agent_id;

        let full_mid = "ROBOT1.0_AcC6FK6.ozchTTP.fSNqdMWSEKSV89YeF5QnZNGplKRWtvzCCAfvUywsMA4aISNnvxwhxvG.VwLT68YPL6-wYA!!";
        let confirmed_id: EntityId = "6b326343-7bae-914d-77a2-5e871a6f1afc".parse().unwrap();
        let dup_a = EntityId::new();
        let dup_b = EntityId::new();
        let unknown_id = EntityId::new();

        let seal_receipt = |store: &Store, op_id: EntityId, seq: i64, receipt_json: serde_json::Value| {
            let raw_ref = store
                .cas
                .seal_object(
                    &serde_json::to_vec(&receipt_json).unwrap(),
                    "application/json",
                    "channel_publication_receipts",
                    "json",
                    1,
                )
                .unwrap()
                .object;
            let evidence = EvidenceReceipt {
                record_schema_version: 1,
                receipt_id: EntityId::new(),
                operation_id: Some(op_id),
                attempt_id: Some(EntityId::new()),
                source_id: "qq:app-1".into(),
                source_instance_id: "qq:app-1".into(),
                source_event_key: None,
                producer_epoch: Some(1),
                producer_schema_version: Some("channel_receipt".into()),
                raw_ref,
                decoder_ref: None,
                decode_status: shenko_types::evidence::DecodeStatus::Decoded,
                observation_level: None,
                normalized_ref: None,
                observed_at: Some(Utc::now()),
                received_commit: CommitRef::new(store.ledger.ledger_id(), LedgerSeq(seq as u64)),
            };
            let conn = store.ledger.conn.lock();
            conn.execute(
                "INSERT INTO evidence_receipts(receipt_id, operation_id, data, updated_commit_seq)
                 VALUES(?1, ?2, ?3, ?4)",
                params![
                    evidence.receipt_id.to_string(),
                    op_id.to_string(),
                    serde_json::to_string(&evidence).unwrap(),
                    seq
                ],
            )
            .unwrap();
        };

        let insert_pub = |store: &Store,
                          seq: i64,
                          id: EntityId,
                          text: &str,
                          intent_state: &str,
                          op: OperationRecord| {
            let intent = PublicationIntent {
                intent_id: id,
                target: PublicationTarget::new("qq-official", "qqo-group", "group-open-1", "qq:app-1"),
                content: text.into(),
                reply_grant_id: None,
            };
            let conn = store.ledger.conn.lock();
            conn.execute(
                "INSERT INTO subject_intents(intent_id, step_id, agent_id, kind, contract, payload, decision_ref, state, created_seq, updated_seq)
                 VALUES(?1, ?2, ?3, 'publication', 'channel.publish/v1', ?4, '{}', ?5, ?6, ?6)",
                params![
                    id.to_string(),
                    step.step_id.to_string(),
                    agent.to_string(),
                    serde_json::to_string(&intent).unwrap(),
                    intent_state,
                    seq
                ],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO operations(operation_id, record_revision, data, updated_commit_seq)
                 VALUES(?1, 1, ?2, ?3)",
                params![id.to_string(), serde_json::to_string(&op).unwrap(), seq],
            )
            .unwrap();
        };

        insert_pub(
            &store,
            30,
            confirmed_id,
            "unique confirmed message",
            "settled",
            make_op(
                confirmed_id,
                OperationState::Resolved,
                Some(OperationOutcome::Succeeded),
                EffectStatus::Complete,
            ),
        );
        seal_receipt(
            &store,
            confirmed_id,
            30,
            serde_json::to_value(ChannelReceipt {
                status: "200".into(),
                retcode: 0,
                accepted: true,
                provider_message_id: Some(full_mid.into()),
                detail: None,
                raw: serde_json::json!({"id": full_mid}),
                observed_at: Utc::now(),
            })
            .unwrap(),
        );

        for (seq, id, mid) in [(31, dup_a, "mid-dup-a"), (32, dup_b, "mid-dup-b")] {
            insert_pub(
                &store,
                seq,
                id,
                "duplicate content",
                "settled",
                make_op(
                    id,
                    OperationState::Resolved,
                    Some(OperationOutcome::Succeeded),
                    EffectStatus::Complete,
                ),
            );
            seal_receipt(
                &store,
                id,
                seq,
                serde_json::to_value(ChannelReceipt {
                    status: "200".into(),
                    retcode: 0,
                    accepted: true,
                    provider_message_id: Some(mid.into()),
                    detail: None,
                    raw: serde_json::json!({"id": mid}),
                    observed_at: Utc::now(),
                })
                .unwrap(),
            );
        }

        insert_pub(
            &store,
            33,
            unknown_id,
            "unknown retract attempt",
            "unknown",
            make_op(
                unknown_id,
                OperationState::Reconciling,
                None,
                EffectStatus::Unknown,
            ),
        );
        seal_receipt(
            &store,
            unknown_id,
            33,
            serde_json::to_value(ChannelReceipt {
                status: "unknown".into(),
                retcode: -1,
                accepted: false,
                provider_message_id: None,
                detail: Some("channel qq-official outcome unknown: Retract HTTP 503".into()),
                raw: serde_json::json!({
                    "http_status": 503,
                    "detail": "channel qq-official outcome unknown: Retract HTTP 503",
                    "response": {"err_code": 50001, "message": "backend busy"}
                }),
                observed_at: Utc::now(),
            })
            .unwrap(),
        );

        let pubs = store.recent_outbound_publications(agent, 8, 8, 64).unwrap();
        let confirmed = pubs
            .confirmed
            .iter()
            .find(|r| r.intent_id == confirmed_id)
            .expect("confirmed record present");
        assert_eq!(confirmed.operation_id, Some(confirmed_id));
        assert_eq!(confirmed.provider_message_id.as_deref(), Some(full_mid));
        assert_eq!(
            confirmed.provider_message_id.as_ref().unwrap().len(),
            full_mid.len()
        );

        let unknown = pubs
            .unknown
            .iter()
            .find(|r| r.intent_id == unknown_id)
            .expect("unknown record present");
        let diag = unknown.diagnostic.as_deref().unwrap_or_default();
        assert!(
            diag.contains("http=503") && diag.contains("code=50001") && diag.contains("backend busy"),
            "unknown diagnostic missing fields: {diag}"
        );

        // ConfirmedOutboundLookup: full UUID, prefix, unique hash succeed; duplicate hash is Ambiguous; unknown op is NotFound.
        let by_full = store
            .resolve_confirmed_outbound(
                "qq-official",
                "qq:app-1",
                Some(&confirmed_id.to_string()),
                None,
                None,
                None,
            )
            .expect("lookup by full UUID");
        assert_eq!(by_full.provider_message_id, full_mid);
        assert_eq!(by_full.target_kind, "qqo-group");
        assert_eq!(by_full.target_id, "group-open-1");

        let by_prefix = store
            .resolve_confirmed_outbound("qq-official", "qq:app-1", Some("6b326343"), None, None, None)
            .expect("lookup by UUID prefix");
        assert_eq!(by_prefix.operation_id, confirmed_id);

        let by_hash = store
            .resolve_confirmed_outbound(
                "qq-official",
                "qq:app-1",
                None,
                Some(&confirmed.content_hash),
                None,
                None,
            )
            .expect("lookup by unique content hash");
        assert_eq!(by_hash.operation_id, confirmed_id);

        let dup_hash = short_publication_hash("duplicate content", None);
        assert!(matches!(
            store.resolve_confirmed_outbound("qq-official", "qq:app-1", None, Some(&dup_hash), None, None),
            Err(OutboundLookupError::Ambiguous(_))
        ));
        assert!(matches!(
            store.resolve_confirmed_outbound("qq-official", "qq:app-1", Some(&unknown_id.to_string()), None, None, None),
            Err(OutboundLookupError::NotFound(_))
        ));

        // Explicit agent_id scoping: another subject never sees `agent`'s outbound messages.
        let other_agent = EntityId::new();
        assert!(matches!(
            store.resolve_confirmed_outbound_for_agent(
                other_agent,
                ConfirmedOutboundQuery {
                    channel: "qq-official",
                    account: "qq:app-1",
                    operation_id_or_prefix: Some(&confirmed_id.to_string()),
                    message_hash: None,
                    target_kind: None,
                    target_id: None,
                },
            ),
            Err(OutboundLookupError::NotFound(_))
        ));

        // Verify EXPLAIN QUERY PLAN uses `subject_intents_publication` with zero full-table scan
        // and zero temp B-tree for exact UUID, prefix range, and keyset-paginated hash scans.
        {
            let conn = store.ledger.conn.lock();
            for (label, require_pub_idx, sql) in [
                (
                    "exact",
                    false,
                    "EXPLAIN QUERY PLAN SELECT i.intent_id FROM subject_intents i
                     WHERE i.agent_id = 'a' AND i.kind = 'publication' AND i.intent_id = '6b326343-7bae-914d-77a2-5e871a6f1afc'",
                ),
                (
                    "prefix",
                    true,
                    "EXPLAIN QUERY PLAN SELECT i.intent_id FROM subject_intents i
                     WHERE i.agent_id = 'a' AND i.kind = 'publication' AND i.intent_id >= '6b32' AND i.intent_id < '6b33'
                     ORDER BY i.intent_id LIMIT 256",
                ),
                (
                    "keyset",
                    true,
                    "EXPLAIN QUERY PLAN SELECT i.intent_id FROM subject_intents i
                     WHERE i.agent_id = 'a' AND i.kind = 'publication' AND i.intent_id > '0000'
                     ORDER BY i.intent_id LIMIT 256",
                ),
            ] {
                let mut stmt = conn.prepare(sql).unwrap();
                let plan: Vec<String> = stmt
                    .query_map([], |row| row.get::<_, String>(3))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap();
                let joined = plan.join(" | ");
                let uses_expected_index = if require_pub_idx {
                    joined.contains("subject_intents_publication")
                } else {
                    joined.contains("sqlite_autoindex_subject_intents_1")
                        || joined.contains("subject_intents_publication")
                };
                assert!(
                    joined.contains("SEARCH i USING")
                        && uses_expected_index
                        && !joined.contains("SCAN subject_intents")
                        && !joined.contains("USE TEMP B-TREE"),
                    "query plan ({label}) regressed: {joined}"
                );
            }
        }

        // Fail-closed uniqueness on unreadable CAS: two same-hash rows where ONE receipt's CAS
        // object is deleted/unreadable MUST return `Unavailable` (never treat the readable twin as unique).
        let corrupt_a = EntityId::new();
        let corrupt_b = EntityId::new();
        let corrupt_text = "same hash one unreadable receipt";
        let corrupt_hash = short_publication_hash(corrupt_text, None);
        for (seq, id, mid) in [(40, corrupt_a, "mid-corrupt-a"), (41, corrupt_b, "mid-corrupt-b")] {
            insert_pub(
                &store,
                seq,
                id,
                corrupt_text,
                "settled",
                make_op(
                    id,
                    OperationState::Resolved,
                    Some(OperationOutcome::Succeeded),
                    EffectStatus::Complete,
                ),
            );
            seal_receipt(
                &store,
                id,
                seq,
                serde_json::to_value(ChannelReceipt {
                    status: "200".into(),
                    retcode: 0,
                    accepted: true,
                    provider_message_id: Some(mid.into()),
                    detail: None,
                    raw: serde_json::json!({"id": mid}),
                    observed_at: Utc::now(),
                })
                .unwrap(),
            );
        }
        // Delete the CAS object backing `corrupt_a`'s receipt so reading it fails.
        {
            let ev_raw: String = {
                let conn = store.ledger.conn.lock();
                conn.query_row(
                    "SELECT data FROM evidence_receipts WHERE operation_id = ?1 LIMIT 1",
                    params![corrupt_a.to_string()],
                    |row| row.get(0),
                )
                .unwrap()
            };
            let ev: EvidenceReceipt = serde_json::from_str(&ev_raw).unwrap();
            let hex = ev.raw_ref.digest.0.strip_prefix("blake3:").unwrap();
            let cas_path = root.join("cas").join(&hex[..2]).join(&hex[2..4]).join(hex);
            std::fs::remove_file(&cas_path).expect("remove CAS blob to simulate unreadable receipt");
        }
        assert!(
            matches!(
                store.resolve_confirmed_outbound_for_agent(
                    agent,
                    ConfirmedOutboundQuery {
                        channel: "qq-official",
                        account: "qq:app-1",
                        operation_id_or_prefix: None,
                        message_hash: Some(&corrupt_hash),
                        target_kind: None,
                        target_id: None,
                    },
                ),
                Err(OutboundLookupError::Unavailable(_))
            ),
            "unreadable CAS on one same-hash candidate must fail closed as Unavailable"
        );

        // No 512-row truncation: insert 515 filler confirmed rows plus two same-hash rows whose
        // UUIDs sort at opposite ends (well over 512 rows apart), and assert Ambiguous.
        let wide_text = "wide-window-513-uniqueness";
        let wide_hash = short_publication_hash(wide_text, None);
        let wide_first: EntityId = "00000000-0000-7000-8000-000000000001".parse().unwrap();
        let wide_last: EntityId = "ffffffff-ffff-7fff-bfff-ffffffffffff".parse().unwrap();
        for (seq, id, mid) in [(100, wide_first, "mid-wide-1"), (700, wide_last, "mid-wide-515")] {
            insert_pub(
                &store,
                seq,
                id,
                wide_text,
                "settled",
                make_op(
                    id,
                    OperationState::Resolved,
                    Some(OperationOutcome::Succeeded),
                    EffectStatus::Complete,
                ),
            );
            seal_receipt(
                &store,
                id,
                seq,
                serde_json::to_value(ChannelReceipt {
                    status: "200".into(),
                    retcode: 0,
                    accepted: true,
                    provider_message_id: Some(mid.into()),
                    detail: None,
                    raw: serde_json::json!({"id": mid}),
                    observed_at: Utc::now(),
                })
                .unwrap(),
            );
        }
        {
            let mut conn = store.ledger.conn.lock();
            let tx = conn.transaction().unwrap();
            for i in 0..515u32 {
                let filler_id: EntityId = format!("55555555-0000-7000-8000-{i:012x}").parse().unwrap();
                let seq = 101 + i64::from(i);
                let intent = PublicationIntent {
                    intent_id: filler_id,
                    target: PublicationTarget::new("qq-official", "qqo-group", "group-open-1", "qq:app-1"),
                    content: format!("filler-content-{i}"),
                    reply_grant_id: None,
                };
                let op = make_op(
                    filler_id,
                    OperationState::Resolved,
                    Some(OperationOutcome::Succeeded),
                    EffectStatus::Complete,
                );
                tx.execute(
                    "INSERT INTO subject_intents(intent_id, step_id, agent_id, kind, contract, payload, decision_ref, state, created_seq, updated_seq)
                     VALUES(?1, ?2, ?3, 'publication', 'channel.publish/v1', ?4, '{}', 'settled', ?5, ?5)",
                    params![
                        filler_id.to_string(),
                        step.step_id.to_string(),
                        agent.to_string(),
                        serde_json::to_string(&intent).unwrap(),
                        seq
                    ],
                )
                .unwrap();
                tx.execute(
                    "INSERT INTO operations(operation_id, record_revision, data, updated_commit_seq)
                     VALUES(?1, 1, ?2, ?3)",
                    params![filler_id.to_string(), serde_json::to_string(&op).unwrap(), seq],
                )
                .unwrap();
            }
            tx.commit().unwrap();
        }
        assert!(
            matches!(
                store.resolve_confirmed_outbound_for_agent(
                    agent,
                    ConfirmedOutboundQuery {
                        channel: "qq-official",
                        account: "qq:app-1",
                        operation_id_or_prefix: None,
                        message_hash: Some(&wide_hash),
                        target_kind: None,
                        target_id: None,
                    },
                ),
                Err(OutboundLookupError::Ambiguous(_))
            ),
            "513th+ same-hash record must still be detected as Ambiguous without 512-row truncation"
        );
    }

    #[test]
    fn active_background_tasks_aligns_state_with_resolved_operation_and_keeps_unknown_honest() {
        let root = std::env::temp_dir().join(format!("shenko-hygiene-op-sync-{}", EntityId::new()));
        std::fs::create_dir_all(&root).unwrap();
        let _guard = TempRoot(root.clone());
        let store = Store::open(root.join("store.db"), root.join("cas")).unwrap();
        let (head, _step) = init_subject(&store);
        let agent = head.agent_id;

        let make_running_with_op = |kind: &str, op_state: OperationState, outcome: Option<OperationOutcome>, effect: EffectStatus| {
            let mut task = make_task(
                agent,
                kind,
                TaskState::Running {
                    checkpoint_ref: None,
                    invocation_id: EntityId::new(),
                    mode: RunMode::Run,
                    epoch: ControllerEpoch(1),
                },
                None,
            );
            let mut op = make_op(EntityId::new(), op_state, outcome, effect);
            op.task_id = task.task_id;
            task.memos.insert(
                crate::child::NATIVE_OPERATION_ID.into(),
                serde_json::json!(op.operation_id),
            );
            (task, op)
        };

        let (failed_task, failed_op) = make_running_with_op(
            "bash",
            OperationState::Resolved,
            Some(OperationOutcome::Failed),
            EffectStatus::None,
        );
        let (ok_task, ok_op) = make_running_with_op(
            "web.read",
            OperationState::Resolved,
            Some(OperationOutcome::Succeeded),
            EffectStatus::Complete,
        );
        let (reconciling_task, reconciling_op) = make_running_with_op(
            "github.read",
            OperationState::Reconciling,
            None,
            EffectStatus::Unknown,
        );
        let (unknown_effect_task, unknown_effect_op) = make_running_with_op(
            "bash",
            OperationState::Resolved,
            Some(OperationOutcome::Failed),
            EffectStatus::Unknown,
        );
        let (inflight_task, inflight_op) = make_running_with_op(
            "microvm.status",
            OperationState::InFlight,
            None,
            EffectStatus::Unknown,
        );

        {
            let conn = store.ledger.conn.lock();
            for (seq, (task, op)) in [
                (10i64, (&failed_task, &failed_op)),
                (11, (&ok_task, &ok_op)),
                (12, (&reconciling_task, &reconciling_op)),
                (13, (&unknown_effect_task, &unknown_effect_op)),
                (14, (&inflight_task, &inflight_op)),
            ] {
                conn.execute(
                    "INSERT INTO tasks(task_id, record_revision, data, updated_commit_seq) VALUES(?1, 1, ?2, ?3)",
                    params![task.task_id.to_string(), serde_json::to_string(task).unwrap(), seq],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO operations(operation_id, record_revision, data, updated_commit_seq) VALUES(?1, 1, ?2, ?3)",
                    params![op.operation_id.to_string(), serde_json::to_string(op).unwrap(), seq],
                )
                .unwrap();
            }
        }

        let active = store.active_background_tasks(agent, 16, 64).unwrap();
        let state_of = |id: EntityId| {
            active
                .tasks
                .iter()
                .find(|t| t.task_id == id)
                .map(|t| t.state.as_str())
                .unwrap()
        };
        assert_eq!(state_of(failed_task.task_id), "failed");
        assert_eq!(state_of(ok_task.task_id), "executed");
        assert_eq!(state_of(reconciling_task.task_id), "reconciling");
        assert_eq!(state_of(unknown_effect_task.task_id), "unknown");
        assert_eq!(state_of(inflight_task.task_id), "running");

        let branch = EntityId(head.branch_id.0);
        // `inspect_tasks` preserves the documented 6-value `TaskState` contract
        // (`pending/running/waiting/sleeping/completing/terminal`) while surfacing
        // the resolved operation facts alongside it.
        let inspected = store
            .inspect_tasks(agent, branch, Some(failed_task.task_id), None, 1, None)
            .unwrap();
        assert_eq!(inspected["tasks"][0]["state"], "running");
        assert_eq!(inspected["tasks"][0]["operation"]["outcome"], "failed");
        let only_running = store
            .inspect_tasks(agent, branch, None, Some("running"), 16, None)
            .unwrap();
        assert_eq!(only_running["tasks"].as_array().unwrap().len(), 5);
    }
}
