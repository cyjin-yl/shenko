//! Durable raw conversation facts of a subject branch.
//!
//! The raw session is the evidence of what the subject actually received and
//! produced: append-only rows with a stable id, a monotonic order and a
//! source. One write policy serves every path — the legacy `WriteBatch`
//! writer and the subject staging path below share it, so there is never a
//! second rule: a replayed fact is a no-op, a different fact under a taken
//! id or seq is a conflict that rolls the whole transaction back, and a
//! committed row is never rewritten.
//!
//! Staging is a durable input fact BEFORE projection and the final S0 seal,
//! never an S1 acknowledgement. A crash between staging and sealing can
//! therefore recover the same inputs through the same API without losing,
//! duplicating or acknowledging them.

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};
use std::sync::atomic::Ordering;

use shenko_types::commit::CommitRef;
use shenko_types::error::ShenkoError;
use shenko_types::ids::{BranchId, EntityId};
use shenko_types::object::ObjectRef;
use shenko_types::store::{RawSession, RawSessionEvent};
use shenko_types::subject::{
    ControlOutputRejection, MemoryIntentKind, StepDecision, SubjectBranchHead, SubjectMode,
    SubjectStep, SubjectStepState,
};

use crate::session_events::{COLUMNS, StoredSessionEvent, parse_row, row};
use crate::store::{Store, checked_head, checked_head_mode, read_step, storage_error, validate_step_binding};

/// One read-only input projection for both durable selection and volatile
/// native-result wakes. Its time comes from the original T2 task fact, never
/// from the current dispatcher/restart clock.
fn inbox_projection(
    conn: &Connection, agent_id: EntityId, event_id: EntityId,
    kind: &str, source: &str, data: &str,
) -> Result<shenko_types::inbox::InboxEvent, ShenkoError> {
    use shenko_types::{inbox::{InboxEvent, InboxEventKind}, task::TaskResult};
    if kind != "task_result" || source != "native-child" {
        return serde_json::from_str(data).map_err(ShenkoError::from);
    }
    let result: TaskResult = serde_json::from_str(data)?;
    if result.schema_version != 1 || result.result_id != event_id {
        return Err(ShenkoError::conflict("native result original identity differs"));
    }
    let task = crate::child::read_task(conn, result.task_id).map_err(storage_error)?
        .ok_or_else(|| ShenkoError::conflict("native result original task is absent"))?;
    if task.agent_id != agent_id || task.task_id != result.task_id {
        return Err(ShenkoError::conflict("native result original owner differs"));
    }
    let created_at = task.terminal_at
        .ok_or_else(|| ShenkoError::conflict("native result has no original terminal time"))?;
    Ok(InboxEvent {
        event_id, kind: InboxEventKind::TaskResult, source: source.to_owned(),
        created_at, payload: serde_json::to_value(result)?,
    })
}

/// One structured runtime-error journal entry.
///
/// A runtime error is a fact of the subject's own history, not a diagnostic
/// lost to stderr: it commits as a `runtime_error` raw session event of the
/// subject's CURRENT branch. The write never joins the failing operation's
/// transaction and never depends on the caller's possibly stale head copy,
/// so it stays possible exactly when the original work could not commit.
#[derive(Debug, Clone, Default)]
pub struct RuntimeErrorContext {
    /// Stable machine-readable site, e.g. `subject_loop`, `native_execute`.
    pub kind: String,
    /// Rust module path of the reporting site.
    pub source_module: String,
    /// Human-readable summary; credentials are redacted before commit and
    /// the text is bounded. The caller passes its best message.
    pub message: String,
    /// Subject step number when the error belongs to a step, else None.
    pub step_no: Option<u64>,
    /// Finite task when the error belongs to a native dispatch, else None.
    pub task_id: Option<EntityId>,
    /// Bounded extra fields; unknown/failed values stay inside the object.
    pub extra: serde_json::Value,
}

/// The event_type (and role) of committed runtime-error facts.
/// Observed receipt state for an unanswered `CallStatus::Executed` native tool
/// call on a branch, resolved via O(1) indexed lookups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeToolReceiptLookup {
    /// A `tool_result` event already exists on this branch within
    /// `(call_seq, leaf_seq]`, meaning it was delivered in an earlier step and
    /// is outside or compacted out of the current context window.
    DeliveredInHistory {
        result_seq: u64,
        failed_reason: Option<String>,
    },
    /// The `TaskResult` is persisted and genuinely queued in `inbox_events` for
    /// delivery on this branch's lineage.
    QueuedOnBranch { failed_reason: Option<String> },
    /// Settled without a pending delivery on this branch (e.g. already
    /// consumed/disposed on this branch or an ancestor, created on another
    /// branch before/after fork, or refused/parked before arming).
    SettledWithoutQueuedDelivery,
}

fn is_deliverable_deferred_disposition(disposition: &str) -> bool {
    if disposition == "\"deferred\"" {
        return true;
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(disposition) else {
        return false;
    };
    let Some(obj) = value.as_object() else {
        return false;
    };
    if obj.get("disposition").and_then(serde_json::Value::as_str) != Some("deferred") {
        return false;
    }
    let reason = obj.get("reason").and_then(serde_json::Value::as_str);
    !matches!(
        reason,
        Some(
            crate::input_disposition::SYSTEM_DEFERRED_REASON
                | crate::input_disposition::LEGACY_SYSTEM_DEFERRED_REASON
        )
    )
}

pub const RUNTIME_ERROR_EVENT_TYPE: &str = "runtime_error";

const RUNTIME_ERROR_MESSAGE_MAX_CHARS: usize = 4096;
const RUNTIME_ERROR_EXTRA_MAX_BYTES: usize = 4096;

/// Mechanical, best-effort redaction of assignments and bearer tokens.
/// Quoted keys and values honor escapes; unrelated text is retained.
pub(crate) fn redact_journal_text(text: &str) -> String {
    redact_bearer(redact_assignments(text))
}

fn credential_key(key: &str) -> bool {
    const KEYS: [&str; 10] = [
        "token", "secret", "password", "passwd", "apikey", "api_key", "api-key",
        "authorization", "auth", "credential",
    ];
    KEYS.iter().any(|key_part| key.as_bytes().windows(key_part.len())
        .any(|part| part.eq_ignore_ascii_case(key_part.as_bytes())))
}

fn escaped_quote(text: &str, index: usize) -> bool {
    text.as_bytes()[..index].iter().rev().take_while(|&&byte| byte == b'\\').count() % 2 != 0
}

fn credential_assignment(head: &str) -> bool {
    let head = head.trim_end();
    if let Some(quote @ ('"' | '\'')) = head.chars().next_back() {
        let Some((start, _)) = head[..head.len() - 1].rmatch_indices(quote)
            .find(|(index, _)| !escaped_quote(head, *index)) else { return false; };
        let key = &head[start + 1..head.len() - 1];
        if quote == '"' && key.contains('\\') {
            return serde_json::from_str::<String>(&head[start..]).ok()
                .is_some_and(|key| credential_key(&key));
        }
        return credential_key(key);
    }
    let start = head.rfind(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '.'))
        .map_or(0, |index| index + head[index..].chars().next().unwrap().len_utf8());
    credential_key(&head[start..])
}

fn redact_assignments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(index) = rest.find(['=', ':']) {
        let (head, tail) = rest.split_at(index);
        out.push_str(&rest[..index + 1]);
        if credential_assignment(head) {
            let after = &tail[1..];
            let spaced = after.len() - after.trim_start_matches([' ', '\t']).len();
            let value = &after[spaced..];
            out.push_str(&after[..spaced]);
            let value_len = if let Some(quote @ ('"' | '\'')) = value.chars().next() {
                let end = value.char_indices().skip(1)
                    .find(|(index, c)| *c == quote && !escaped_quote(value, *index));
                out.push(quote);
                out.push_str("<redacted>");
                if let Some((index, _)) = end {
                    out.push(quote);
                    index + 1
                } else { value.len() }
            } else {
                out.push_str("<redacted>");
                if tail.starts_with(':') {
                    value.find([',', '}', ']', '\r', '\n']).unwrap_or(value.len())
                } else {
                    let first = value.find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '}' | ']' | '"' | '\''))
                        .unwrap_or(value.len());
                    // An unquoted authorization assignment can still carry
                    // a scheme and token, rather than just the first word.
                    if value[..first].eq_ignore_ascii_case("bearer") || value[..first].eq_ignore_ascii_case("basic") {
                        let token = value[first..].trim_start_matches([' ', '\t']);
                        value.len() - token.len() + token.find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '}' | ']' | '"' | '\''))
                            .unwrap_or(token.len())
                    } else { first }
                }
            };
            rest = &value[value_len..];
        } else {
            rest = &rest[index + 1..];
        }
    }
    out.push_str(rest);
    out
}

fn redact_bearer(text: String) -> String {
    let mut out = String::new();
    let mut rest = text.as_str();
    loop {
        let Some(pos) = rest.as_bytes().windows(7).position(|word|
            word[..6].eq_ignore_ascii_case(b"bearer") && word[6].is_ascii_whitespace()) else { break; };
        if out.capacity() == 0 { out.reserve(text.len()); }
        let word_boundary = pos == 0
            || !rest[..pos]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if !word_boundary {
            out.push_str(&rest[..pos + 7]);
            rest = &rest[pos + 7..];
            continue;
        }
        let after = &rest[pos + 6..];
        let trimmed = after.trim_start();
        out.push_str(&rest[..pos + 6 + after.len() - trimmed.len()]);
        let end = trimmed.find(|c: char| c.is_whitespace() || matches!(c, ',' | ';' | '}' | ']' | '"' | '\''))
            .unwrap_or(trimmed.len());
        out.push_str("<redacted>");
        rest = &trimmed[end..];
    }
    if out.capacity() == 0 { return text; }
    out.push_str(rest);
    out
}

fn bound_chars(text: &str, max_chars: usize) -> (String, bool) {
    let mut chars = text.char_indices();
    let last = chars.nth(max_chars.saturating_sub(1));
    if max_chars != 0 && chars.next().is_none() {
        return (text.to_owned(), false);
    }
    if max_chars == 0 { return (String::new(), !text.is_empty()); }
    let mut cut = text[..last.expect("truncated text has a final character").0].to_owned();
    cut.push('…');
    (cut, true)
}

fn journal_message(text: &str) -> (String, bool) {
    // Bound work before redaction. An unfinished quoted secret consumes the
    // remaining prefix; its unseen suffix is never copied into the journal.
    let prefix_end = text.char_indices().nth(RUNTIME_ERROR_MESSAGE_MAX_CHARS)
        .map_or(text.len(), |(index, _)| index);
    let redacted = redact_journal_text(&text[..prefix_end]);
    let (mut message, truncated) = bound_chars(&redacted, RUNTIME_ERROR_MESSAGE_MAX_CHARS);
    if prefix_end != text.len() && !truncated {
        if let Some((index, _)) = message.char_indices().nth(RUNTIME_ERROR_MESSAGE_MAX_CHARS - 1) {
            message.truncate(index);
        }
        message.push('…');
    }
    (message, truncated || prefix_end != text.len())
}

fn redact_journal_value(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::String(text) => redact_journal_text(text).into(),
        serde_json::Value::Array(values) => values.iter().map(redact_journal_value).collect(),
        serde_json::Value::Object(values) => values.iter().map(|(key, value)| (
            key.clone(), if credential_key(key) { serde_json::Value::String("<redacted>".into()) }
                else { redact_journal_value(value) },
        )).collect(),
        _ => value.clone(),
    }
}

fn journal_extra(value: &serde_json::Value) -> serde_json::Value {
    let mut buffer = [0u8; RUNTIME_ERROR_EXTRA_MAX_BYTES];
    // Keep the original whole-object byte admission: redaction must not
    // turn an oversized input into an apparently complete journal object.
    if serde_json::to_writer(buffer.as_mut_slice(), value).is_ok() {
        let redacted = redact_journal_value(value);
        if serde_json::to_writer(buffer.as_mut_slice(), &redacted).is_ok() { return redacted; }
    }
    serde_json::json!({"journal_extra_dropped": "context extra exceeded 4096 bytes or was not serializable"})
}

/// Link rows from a subject step to the raw rows it staged.
///
/// The link rows are an index over raw events, never a second truth store:
/// the raw row stays the only record of what was staged, and the link only
/// says which step selected which source event. A fork may select the same
/// immutable raw fact through its receipt; it does not take over its origin.
pub(crate) const RAW_SESSION_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS subject_raw_inputs (
    step_id TEXT NOT NULL REFERENCES subject_steps(step_id),
    source_event_id TEXT NOT NULL,
    raw_event_id TEXT NOT NULL REFERENCES session_events(event_id),
    session_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    commit_seq INTEGER NOT NULL,
    PRIMARY KEY (step_id, source_event_id)
);
CREATE INDEX IF NOT EXISTS idx_subject_raw_inputs_raw
    ON subject_raw_inputs(raw_event_id);
CREATE INDEX IF NOT EXISTS idx_subject_raw_inputs_step_seq
    ON subject_raw_inputs(step_id, seq);
CREATE INDEX IF NOT EXISTS idx_subject_raw_inputs_source_session
    ON subject_raw_inputs(source_event_id, session_id, seq);
";

/// One durable input fact of a subject step, before projection and the final
/// S0 seal.
#[derive(Debug, Clone, PartialEq)]
pub struct SubjectHistoryInput {
    /// Stable id of the original inbox event.
    pub event_id: EntityId,
    /// The conversation kind of the fact, e.g. `user` or `system`.
    pub event_type: String,
    /// The v1 payload: the visible text plus the original event.
    pub data: serde_json::Value,
}

// 正常 S0 与 R0 的补写判断共用同一页；?3 是退休时恢复投递资格的原事件，?4 是页大小。
// summary 只取完整 eligible，不经过分页 CTE，避免无界读数被 selector 的页大小截断。
// 实时交互输入有独立优先道：仅未消费（含 ?3 恢复投递资格的原件）、未处置的
// message/media_priority 且 created_at 不早于 ?2 当前 UTC 整秒减 3600 秒
// （含边界）进入 priority 0；
// 其余未处置交互与 attention/model-child 留在 priority 1；推迟与其他非交互
// 保持原顺序在 priority 2。旧积压永不删除，只是落到较低优先道继续轮转。
pub(super) const PENDING_INBOX_ELIGIBLE: &str = "WITH RECURSIVE
             lineage(branch_id, depth) AS (
                 SELECT h.branch_id, 0 FROM subject_branch_heads h WHERE h.agent_id=?1
                 UNION ALL
                 SELECT f.parent_branch_id, l.depth + 1
                 FROM subject_branch_forks f
                 JOIN lineage l ON f.branch_id = l.branch_id
                 WHERE l.depth < (SELECT COUNT(*) FROM subject_branch_forks)
             ),
             -- Only three kinds of original can be on the page: unconsumed
             -- ones, a retiring batch handed back in ?3, and ones whose
             -- nearest lineage disposition is a deferral. Seek exactly those,
             -- then resolve each one's nearest disposition, instead of
             -- joining the whole inbox to every disposition on every pass.
             -- Settled channel input stays unconsumed, so it is left out here;
             -- the last arm brings back what a nearer branch deferred.
             candidates(event_id) AS (
                 SELECT i.event_id FROM inbox_events i INDEXED BY inbox_selectable
                 WHERE i.agent_id=?1 AND i.consumed=0
                   AND (i.kind<>'system_event' OR i.source<>'commit-authority')
                   AND NOT EXISTS (
                       SELECT 1 FROM subject_event_dispositions s JOIN lineage l ON l.branch_id=s.branch_id
                       WHERE s.event_id=i.event_id AND s.disposition<>'\"deferred\"'
                         AND COALESCE(CASE WHEN json_valid(s.disposition)
                             THEN json_extract(s.disposition,'$.disposition') END,'')<>'deferred'
                   )
                   AND NOT EXISTS (
                       SELECT 1 FROM inbox_unwired_channel_archives u
                       WHERE u.agent_id=i.agent_id AND u.event_id=i.event_id AND u.state='archived'
                   )
                 UNION
                 SELECT value FROM json_each(?3)
                 UNION
                 SELECT d.event_id FROM lineage l
                 JOIN subject_event_dispositions d ON d.branch_id=l.branch_id
                 WHERE (d.disposition='\"deferred\"' OR CASE WHEN json_valid(d.disposition)
                     THEN json_extract(d.disposition,'$.disposition') END='deferred')
             ),
             effective_disp AS (
                 SELECT c.event_id,
                     (SELECT d.disposition FROM lineage l
                      JOIN subject_event_dispositions d ON d.branch_id=l.branch_id AND d.event_id=c.event_id
                      ORDER BY l.depth LIMIT 1) AS disposition,
                     (SELECT d.commit_seq FROM lineage l
                      JOIN subject_event_dispositions d ON d.branch_id=l.branch_id AND d.event_id=c.event_id
                      ORDER BY l.depth LIMIT 1) AS commit_seq
                 FROM candidates c
             ),
             attention AS (
                 SELECT state,sources,review_after,phase,tasks,penetration FROM subject_attention_policies
                 WHERE agent_id=?1 ORDER BY created_seq DESC,intent_id DESC LIMIT 1
             ), eligible AS (
                 SELECT i.event_id, i.rowid AS queued, i.source, d.commit_seq,
                        CASE
                            WHEN i.kind IN ('message','media_priority')
                                 AND (i.consumed=0 OR i.event_id IN (SELECT value FROM json_each(?3)))
                                 AND d.disposition IS NULL
                                 AND CAST(strftime('%s', i.created_at) AS INTEGER)
                                     >= CAST(strftime('%s', ?2) AS INTEGER) - 3600
                                THEN 0
                            WHEN (i.kind IN ('message','media_priority')
                                  OR (i.kind='system_event' AND i.source IN ('subject-attention','model-child')))
                                 AND d.disposition IS NULL
                                THEN 1
                            ELSE 2 END AS priority
                 FROM effective_disp d CROSS JOIN inbox_events i ON i.event_id=d.event_id
             WHERE i.agent_id=?1
               AND (i.kind<>'system_event' OR i.source<>'commit-authority')
               AND NOT (i.kind='system_event' AND i.source='model-child' AND EXISTS (
                   SELECT 1 FROM child_subject_dialogue d
                   WHERE d.message_id=i.event_id AND d.agent_id=i.agent_id AND d.state='superseded'
               ))
               AND NOT EXISTS (
                   SELECT 1 FROM message_filter_events f
                   WHERE f.agent_id=i.agent_id AND f.event_id=i.event_id AND f.state='quarantined'
               )
               AND NOT EXISTS (
                   SELECT 1 FROM inbox_unwired_channel_archives u
                   WHERE u.agent_id=i.agent_id AND u.event_id=i.event_id AND u.state='archived'
               )
               AND NOT EXISTS (
                   SELECT 1 FROM web_input_withdrawals w
                   WHERE w.agent_id=i.agent_id AND w.event_id=i.event_id
                     AND w.result='\"withdrawn_before_presentation\"')
               AND NOT (
                   i.kind='task_result' AND i.source='native-child'
                   AND COALESCE(
                       json_type(d.disposition)='object'
                       AND json_extract(d.disposition,'$.disposition')='deferred'
                       AND json_extract(d.disposition,'$.reason') IN (
                           '上一轮没来得及处理，先替你留着，不算忽略',
                           '本轮未明确处置；系统保留待复查，未推定主体决定忽略'
                       ),
                       0
                   )
                   AND EXISTS (
                       SELECT 1 FROM tasks t
                       WHERE t.task_id=json_extract(i.data,'$.task_id')
                         AND COALESCE(json_extract(t.data,'$.kind'),'')<>'model.child'
                   )
               )
               AND (i.consumed=0 OR i.event_id IN (SELECT value FROM json_each(?3)) OR d.disposition='\"deferred\"'
                    OR json_extract(d.disposition,'$.disposition')='deferred')
               AND (d.disposition IS NULL OR d.disposition='\"deferred\"'
                    OR json_extract(d.disposition,'$.disposition')='deferred')
               AND (json_extract(d.disposition,'$.review_after') IS NULL
                    OR julianday(json_extract(d.disposition,'$.review_after'))<=julianday(?2))
               AND NOT EXISTS (
                   SELECT 1 FROM attention a WHERE a.state='\"off\"'
                     AND COALESCE(a.phase,'\"active\"')='\"active\"'
                     AND (a.review_after IS NULL OR julianday(a.review_after)>julianday(?2))
                     AND (json_array_length(a.sources)=0 OR EXISTS (
                         SELECT 1 FROM json_each(a.sources) s WHERE s.value=i.source
                     ))
                     AND (COALESCE(json_array_length(a.tasks),0)=0 OR EXISTS (
                         SELECT 1 FROM json_each(a.tasks) t WHERE t.value=COALESCE(
                             json_extract(i.data,'$.task_id'), json_extract(i.data,'$.sender_task_id'),
                             json_extract(i.data,'$.target_task_id'),
                             json_extract(i.data,'$.payload.task_id'), json_extract(i.data,'$.payload.sender_task_id'),
                             json_extract(i.data,'$.payload.target_task_id'))
                     ))
                     AND NOT (
                         EXISTS (SELECT 1 FROM json_each(json_extract(a.penetration,'$.sources')) p
                                 WHERE p.value=i.source)
                         OR EXISTS (SELECT 1 FROM json_each(json_extract(a.penetration,'$.tasks')) p
                                    WHERE p.value=COALESCE(json_extract(i.data,'$.task_id'),
                                        json_extract(i.data,'$.sender_task_id'), json_extract(i.data,'$.target_task_id'),
                                        json_extract(i.data,'$.payload.task_id'), json_extract(i.data,'$.payload.sender_task_id'),
                                        json_extract(i.data,'$.payload.target_task_id')))
                     )
               )
             )
";

pub(super) const PENDING_INBOX_PAGE_SUFFIX: &str = ", ranked AS (
                 SELECT *, CASE WHEN priority<=1 THEN
                     ROW_NUMBER() OVER (PARTITION BY priority,source ORDER BY queued)
                 ELSE 0 END AS source_round FROM eligible
             ), page AS (
                 SELECT * FROM ranked ORDER BY priority,source_round,COALESCE(commit_seq,0),queued LIMIT ?4
             )";

/// Waiting input of one source, as [`Store::pending_inbox_summary`] counts it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PendingSourceSummary {
    pub source: String,
    /// Interactive input with no disposition yet, regardless of age. The
    /// selector's one-hour freshness lane only orders selection; aged backlog
    /// is still waiting interactive input, not a returning deferral.
    /// Always equals `direct_or_mentioned + group_unmentioned + group_mention_unknown`.
    pub fresh: u64,
    /// Direct chats, web_ui, group messages verified to mention the bot or everyone,
    /// media priority, and direct system wake events.
    #[serde(default)]
    pub direct_or_mentioned: u64,
    /// Group chat messages without any mention of the bot or everyone.
    #[serde(default)]
    pub group_unmentioned: u64,
    /// Group chat messages with non-empty mentions whose ownership cannot be resolved
    /// (e.g. app-scoped namespaces such as `feishu:<app_id>` without `is_you` metadata).
    #[serde(default)]
    pub group_mention_unknown: u64,
    /// Everything else still eligible: deferred input whose review time has
    /// come, and non-interactive events.
    pub returning: u64,
    /// The store's `created_at` of the oldest waiting row.
    pub oldest_created_at: String,
}

/// Durable source coordinates of an S0 projection, checked again by its CAS.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SubjectContextRef {
    pub scope_id: EntityId,
    pub source_commit_seq: u64,
    pub leaf_seq: Option<u64>,
    pub input_raw_event_ids: Vec<EntityId>,
    pub window_id: EntityId,
    pub window_generation: u64,
    pub model_generation: u64,
    /// Execution-clock revision captured when the stable projection started.
    /// Admission compares it against the live clock inside the seal
    /// transaction. `None` marks a plan sealed by a binary without watermarks;
    /// those keep the legacy global commit-log equation. Not canonical fact:
    /// it stays out of transition inputs and replication projections.
    // Omitted when absent so plans sealed by watermark-less binaries
    // re-serialize byte-stably: the correction path compares raw
    // `/context/source` JSON (context_correction.rs) and a trailing
    // `null` would read as a changed seal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_revision: Option<u64>,
    /// Read from plans that listed every execution their history depends on.
    /// The list repeated immutable history and grew with it, so new plans
    /// leave it out; admission takes it from [`HistoryBindings`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_bindings: Option<std::collections::BTreeSet<String>>,
}

/// Every execution that the history of `scope` up to `leaf` depends on. That
/// history never changes, so the set belongs to these two coordinates and not
/// to one plan. It lives as long as the store handle: a handle that has not
/// projected this history compares the whole execution clock instead.
pub(crate) struct HistoryBindings {
    scope: EntityId,
    leaf: Option<u64>,
    bindings: std::collections::BTreeSet<String>,
}

/// The canonical runtime feedback for a rejected control result.
///
/// The correction request the subject sends and the raw history must carry
/// the same words, so the store owns the text and the loop reuses it.
pub fn control_rejection_feedback(rejection: &ControlOutputRejection) -> String {
    let continuation = if rejection.schema_version == 3 && rejection.correction.as_ref().is_some_and(|disposition|
        matches!(disposition.replacement, shenko_types::subject::ControlOutputReplacement::ReselectInput { .. })) {
        "这一轮的纠错先到这里，下一步会把新消息一起拿进来重新看；刚才的输入、原输出和这段提醒都会原样留着。请看眼下最新情况重新决定，真要做什么动作再明确提出来。"
    } else {
        "请对照原消息改好完整结果，别用旧格式；如果是举例或演示，放到引用块或代码块里。"
    };
    format!(
        "刚才那轮格式或参数有误，没有执行（{} {}），所有动作都没生效，消息也还在等你处理。{}",
        rejection.error.code, rejection.error.details, continuation,
    )
}

/// 由原 S0 和终局重建 R0 纠错尾部，准备方与事务校验方共享这份投影。
pub fn control_correction_messages(
    outcome: &shenko_types::subject::SubjectModelOutcome, visible: &str,
    native_tools: bool, native_reasoning: bool, rejection: &ControlOutputRejection,
) -> Vec<serde_json::Value> {
    use serde_json::{Value, json};
    let feedback = control_rejection_feedback(rejection);
    let reasoning = native_reasoning.then(|| outcome.chat_reasoning_for_result(visible)).flatten();
    let mut parts = Vec::new();
    if let Some(text) = &reasoning { parts.push(json!({"type":"thinking","text":text})); }
    if reasoning.is_none() || !visible.is_empty() && visible.trim().is_empty() {
        parts.push(json!({"type":"text","text":visible}));
    }
    let mut results = Vec::new();
    if native_tools && !outcome.tool_calls.is_empty() {
        let mut ids = std::collections::HashSet::new();
        if outcome.tool_calls.iter().all(|call| !call.id.trim().is_empty() && ids.insert(&call.id) && !call.name.is_empty()) {
            for call in &outcome.tool_calls {
                let args = serde_json::from_str::<Value>(&call.arguments).unwrap_or_else(|_| Value::String(call.arguments.clone()));
                parts.push(json!({"type":"tool_call","id":call.id,"name":call.name,"arguments":args}));
                results.push(json!({"role":"tool","parts":[{"type":"tool_result","tool_call_id":call.id,
                    "tool_name":call.name,"content":feedback,"is_error":true}]}));
            }
        } else {
            // 缺失或重复的原始身份无法配对。把原始序列作为已拒绝的事实交回，禁止构造替代 ID。
            results.push(json!({"role":"user","parts":[{"type":"text","text":json!({
                "rejected_provider_calls":outcome.tool_calls,"reason":feedback}).to_string()}]}));
        }
    }
    if results.is_empty() {
        results.push(json!({"role":"user","parts":[{"type":"text","text":feedback}]}));
    }
    let mut messages = vec![json!({"role":"assistant","parts":parts})];
    messages.extend(results);
    messages
}

/// The conversation role of a raw fact.
///
/// The store never invents a speaker: it maps the caller's declared kind
/// onto the role vocabulary and keeps anything else verbatim.
fn role_of(event_type: &str) -> &str {
    match event_type {
        "tool_call" => "assistant",
        "tool_result" => "tool",
        other => other,
    }
}

/// The immutable description of a branch's raw session.
pub(crate) fn raw_session_data(agent_id: EntityId, branch_id: &BranchId) -> String {
    serde_json::json!({
        "v": 1,
        "kind": "subject_branch",
        "agent_id": agent_id.to_string(),
        "branch_id": branch_id.0.to_string(),
    })
    .to_string()
}

/// Write one raw session parent row.
///
/// A replay of the same facts is a no-op; a different fact under an existing
/// session id is a conflict that rolls the whole transaction back.
pub(crate) fn write_raw_session(
    conn: &Connection,
    session: &RawSession,
) -> Result<(), ShenkoError> {
    let inserted = conn
        .execute(
            "INSERT OR IGNORE INTO raw_sessions (session_id, agent_id, started_at, data)
             VALUES (?1, ?2, ?3, ?4)",
            params![
                session.session_id.to_string(),
                session.agent_id.to_string(),
                session.started_at,
                session.data
            ],
        )
        .map_err(storage_error)?;
    if inserted == 0 {
        let same: bool = conn
            .query_row(
                "SELECT agent_id = ?2 AND started_at = ?3 AND data = ?4
                   FROM raw_sessions WHERE session_id = ?1",
                params![
                    session.session_id.to_string(),
                    session.agent_id.to_string(),
                    session.started_at,
                    session.data
                ],
                |r| r.get(0),
            )
            .map_err(storage_error)?;
        if !same {
            return Err(ShenkoError::conflict(format!(
                "raw session {} already exists with different facts",
                session.session_id
            )));
        }
    }
    Ok(())
}

/// Write one raw session event.
///
/// `event_id` is idempotent and `(session_id, seq)` belongs to exactly one
/// event: a replay of the same fact is a no-op, a different fact under either
/// key is a conflict that rolls the whole transaction back.
pub(crate) fn write_session_event(
    conn: &Connection,
    event: &RawSessionEvent,
) -> Result<(), ShenkoError> {
    write_session_event_at(conn, event, None)
}

fn write_session_event_at(
    conn: &Connection,
    event: &RawSessionEvent,
    created_at: Option<&str>,
) -> Result<(), ShenkoError> {
    let inserted = conn
        .execute(
            "INSERT OR IGNORE INTO session_events (event_id, session_id, seq, event_type, role, data, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, COALESCE(?7, datetime('now')))",
            params![
                event.event_id.to_string(),
                event.session_id.to_string(),
                event.seq,
                event.event_type,
                event.role,
                event.data,
                created_at
            ],
        )
        .map_err(storage_error)?;
    if inserted == 0 {
        let same: Option<bool> = conn
            .query_row(
                "SELECT session_id = ?2 AND seq = ?3 AND event_type = ?4 AND role = ?5 AND data = ?6
                   FROM session_events WHERE event_id = ?1",
                params![
                    event.event_id.to_string(),
                    event.session_id.to_string(),
                    event.seq,
                    event.event_type,
                    event.role,
                    event.data
                ],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        if same != Some(true) {
            return Err(ShenkoError::conflict(format!(
                "session {} seq {} already holds a different event than {}",
                event.session_id, event.seq, event.event_id
            )));
        }
    }
    Ok(())
}

/// The next monotonic seq of a raw session.
///
/// The store assigns the position in the history; a caller never chooses it.
pub(crate) fn next_session_seq(
    conn: &Connection,
    session_id: EntityId,
) -> Result<i64, ShenkoError> {
    crate::subject_branches::history_leaf_conn(conn, session_id)?.unwrap_or(0)
        .checked_add(1).ok_or_else(|| ShenkoError::conflict("raw history sequence exhausted"))
}

/// Append one fact to a raw session at `seq`: `next_session_seq` inside S1,
/// `Store::next_free_session_seq` elsewhere.
///
/// This is the internal transaction append helper: it writes inside the
/// caller's transaction, so a fact and the state change that produced it
/// commit or roll back together.
pub(crate) fn append_fact(
    conn: &Connection,
    session_id: EntityId,
    seq: i64,
    event_type: &str,
    data: String,
) -> Result<StoredSessionEvent, ShenkoError> {
    let event = RawSessionEvent {
        event_id: EntityId::new(),
        session_id,
        seq,
        event_type: event_type.to_owned(),
        role: role_of(event_type).to_owned(),
        data,
    };
    write_session_event(conn, &event)?;
    Ok(StoredSessionEvent {
        event_id: event.event_id,
        session_id,
        seq,
        event_type: event.event_type,
        role: event.role,
        data: event.data,
    })
}

fn append_identified_fact(
    conn: &Connection,
    session_id: EntityId,
    seq: i64,
    fact_id: EntityId,
    event_type: &str,
    data: String,
) -> Result<(StoredSessionEvent, bool), ShenkoError> {
    let role = role_of(event_type);
    if let Some(stored) = read_session_event(conn, fact_id)? {
        if stored.session_id != session_id || stored.event_type != event_type
            || stored.role != role || stored.data != data
        {
            return Err(ShenkoError::conflict(format!("raw fact {fact_id} already exists with different facts")));
        }
        return Ok((stored, false));
    }
    let event = RawSessionEvent {
        event_id: fact_id, session_id, seq,
        event_type: event_type.to_owned(), role: role.to_owned(), data,
    };
    write_session_event(conn, &event)?;
    Ok((StoredSessionEvent {
        event_id: event.event_id, session_id, seq: event.seq,
        event_type: event.event_type, role: event.role, data: event.data,
    }, true))
}

/// Ensure the immutable raw session parent of a branch exists.
///
/// The parent row is created once, with the real creation time. Later calls
/// reuse it and refuse a different agent or a different description, so the
/// parent never changes under a committed history.
pub(crate) fn ensure_raw_session(
    conn: &Connection,
    session_id: EntityId,
    agent_id: EntityId,
    data: &str,
) -> Result<(), ShenkoError> {
    let existing: Option<(String, String)> = conn
        .query_row(
            "SELECT agent_id, data FROM raw_sessions WHERE session_id = ?1",
            params![session_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(storage_error)?;
    match existing {
        Some((owner, stored)) => {
            if owner != agent_id.to_string() || stored != data {
                return Err(ShenkoError::conflict(format!(
                    "raw session {session_id} already exists with different facts"
                )));
            }
            Ok(())
        }
        None => write_raw_session(
            conn,
            &RawSession {
                session_id,
                agent_id,
                started_at: chrono::Utc::now().to_rfc3339(),
                data: data.to_owned(),
            },
        ),
    }
}

/// Stage one input fact.
///
/// A replay of the same fact is a no-op; a different fact under the same
/// source id is a conflict that rolls the whole transaction back.
fn stage_input(
    tx: &Transaction<'_>,
    session_id: EntityId,
    agent_id: EntityId,
    step: &SubjectStep,
    input: &SubjectHistoryInput,
    commit_seq: u64,
) -> Result<bool, ShenkoError> {
    if input.event_type.trim().is_empty() {
        return Err(ShenkoError::conflict("subject input needs an event type"));
    }
    if !input.data.is_object() {
        return Err(ShenkoError::conflict(
            "subject input data must be a JSON object",
        ));
    }
    let data = serde_json::to_string(&input.data)?;
    let role = role_of(&input.event_type);
    let existing: Option<(String, String, String)> = tx
        .query_row(
            "SELECT event_type, role, data FROM session_events
              WHERE event_id IN (SELECT raw_event_id FROM subject_raw_inputs
                                  WHERE step_id = ?1 AND source_event_id = ?2)",
            params![step.step_id.to_string(), input.event_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(storage_error)?;
    if let Some((event_type, stored_role, stored_data)) = existing {
        if event_type != input.event_type || stored_role != role || stored_data != data {
            return Err(ShenkoError::conflict(format!(
                "subject input {} is already staged with different facts",
                input.event_id
            )));
        }
        return Ok(false);
    }
    // This Immediate transaction is ordered against submit_web_withdrawal.
    // A successful pre-staging withdrawal must exclude even a live copy read
    // before cancellation. A prior staging wins instead and cancellation is
    // queued; its original binding above remains immutable and recoverable.
    if crate::web_input::event_withdrawn_before_presentation(tx, agent_id, input.event_id)? {
        return Ok(false);
    }
    // If an earlier step on this same session/branch already staged this
    // source event (for example, an undisposed or deferred input carried into
    // a later step), link the new step to the existing raw row instead of
    // appending duplicate copies into `session_events`.
    let prior: Option<(String, i64, String, String, String)> = tx
        .query_row(
            "SELECT e.event_id, e.seq, e.event_type, e.role, e.data
               FROM subject_raw_inputs r
               JOIN session_events e ON e.event_id = r.raw_event_id
              WHERE r.source_event_id = ?1 AND r.session_id = ?2
              ORDER BY r.seq ASC
              LIMIT 1",
            params![input.event_id.to_string(), session_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()
        .map_err(storage_error)?;
    let (raw_event_id, seq) = if let Some((
        existing_id,
        existing_seq,
        event_type,
        stored_role,
        stored_data,
    )) = prior
    {
        if event_type != input.event_type || stored_role != role || stored_data != data {
            return Err(ShenkoError::conflict(format!(
                "subject input {} is already staged with different facts",
                input.event_id
            )));
        }
        (existing_id, existing_seq)
    } else {
        let seq = next_session_seq(tx, session_id)?;
        let event = RawSessionEvent {
            event_id: EntityId::new(),
            session_id,
            seq,
            event_type: input.event_type.clone(),
            role: role.to_owned(),
            data,
        };
        write_session_event(tx, &event)?;
        (event.event_id.to_string(), seq)
    };
    tx.execute(
        "INSERT INTO subject_raw_inputs
            (step_id, source_event_id, raw_event_id, session_id, seq, commit_seq)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![
            step.step_id.to_string(),
            input.event_id.to_string(),
            raw_event_id,
            session_id.to_string(),
            seq,
            commit_seq as i64
        ],
    )
    .map_err(storage_error)?;
    // Staging is durable here: the recovery flag moves inside the same
    // transaction as the staging link, so a crash can never leave an input
    // staged but still queued for recovery delivery. This does not claim a
    // sealed presentation; selected receipts require sealed InputPlan membership.
    // Web/Playground/media persist complete input originals, and the subject's
    // own "subject" self-wake source shares this lane. Native
    // observations and native child T2 use committed S1 dispositions for
    // recovery readiness; staging must leave a Deferred observation eligible
    // for the next step.
    tx.execute(
        "UPDATE inbox_events SET consumed=1
         WHERE event_id=?1 AND consumed=0
           AND (source IN (?2, 'playground', 'subject', 'commit-authority-reconciliation') OR source LIKE 'media/%')",
        params![input.event_id.to_string(), crate::web_input::WEB_INPUT_SOURCE],
    )
    .map_err(storage_error)?;
    Ok(true)
}

/// Every input record staged for one step, in seq order.
pub(crate) fn staged_inputs(
    conn: &Connection,
    step_id: EntityId,
) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
    let mut statement = conn.prepare_cached(&format!(
        "SELECT {COLUMNS} FROM session_events WHERE event_id IN
         (SELECT raw_event_id FROM subject_raw_inputs WHERE step_id = ?1) ORDER BY seq"
    )).map_err(storage_error)?;
    let mut rows = statement.query(params![step_id.to_string()]).map_err(storage_error)?;
    let mut out = Vec::new();
    while let Some(record) = rows.next().map_err(storage_error)? {
        out.push(parse_row(row(record).map_err(storage_error)?)?);
    }
    Ok(out)
}

/// One stored raw event by its id.
fn read_session_event(
    conn: &Connection,
    event_id: EntityId,
) -> Result<Option<StoredSessionEvent>, ShenkoError> {
    let found = conn
        .query_row(
            &format!("SELECT {COLUMNS} FROM session_events WHERE event_id = ?1"),
            params![event_id.to_string()],
            row,
        )
        .optional()
        .map_err(storage_error)?;
    found.map(parse_row).transpose()
}

/// The raw event ids staged for one step, in seq order.
///
/// The link table is indexed by step and seq, so this stays cheap inside a
/// transaction: it is exactly the set of raw rows the reader will see for
/// this step.
pub(crate) fn staged_event_ids(
    conn: &Connection,
    step_id: EntityId,
) -> Result<Vec<EntityId>, ShenkoError> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT raw_event_id FROM subject_raw_inputs WHERE step_id = ?1 ORDER BY seq",
        )
        .map_err(storage_error)?;
    let ids = stmt
        .query_map(params![step_id.to_string()], |r| r.get::<_, String>(0))
        .map_err(storage_error)?
        .collect::<rusqlite::Result<Vec<String>>>()
        .map_err(storage_error)?;
    drop(stmt);
    ids.into_iter()
        .map(|id| {
            id.parse::<EntityId>()
                .map_err(|e| ShenkoError::storage(format!("bad raw event id {id}: {e}")))
        })
        .collect()
}

impl Store {
    /// Admit a complete immutable source snapshot through the existing raw
    /// session ledger. The caller supplies stable identities and source
    /// timestamps, never node-local import times. All rows share one commit;
    /// a different fact under an existing identity rejects the snapshot.
    ///
    /// Imported row creation time is explicitly unknown here. Actual receipt
    /// time belongs to the caller's operation/evidence record. This makes
    /// independent imports of the same source byte-identical on replication.
    pub fn commit_raw_session_snapshot(
        &self,
        session: &RawSession,
        events: &[RawSessionEvent],
        source_objects: &[shenko_types::object::Digest],
    ) -> Result<CommitRef, ShenkoError> {
        self.ledger.with_mutation(|| {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(storage_error)?;
            let mut tombstones = tx.prepare(
                "SELECT target_id FROM retention_tombstones WHERE target_kind = 'object'",
            ).map_err(storage_error)?;
            let retired = tombstones.query_map([], |row| row.get::<_, String>(0)).map_err(storage_error)?
                .collect::<rusqlite::Result<Vec<_>>>().map_err(storage_error)?;
            if source_objects.iter().any(|object| retired.iter().any(|targets|
                targets.split(',').any(|target| target.trim() == object.0))) {
                return Err(ShenkoError::conflict("snapshot source has a retention tombstone"));
            }
            drop(tombstones);
            write_raw_session(&tx, session)?;
            for event in events {
                if event.session_id != session.session_id {
                    return Err(ShenkoError::conflict("snapshot event belongs to another raw session"));
                }
                write_session_event_at(&tx, event, Some(""))?;
            }
            let seq = self.ledger.allocate_seq(&tx)?;
            self.ledger.record_commit(&tx, seq, events.len() + 1)?;
            tx.commit().map_err(storage_error)?;
            Ok(CommitRef::new(self.ledger.ledger_id(), seq))
        }, |e| matches!(e, ShenkoError::Storage(_)))
    }

    /// The first durable input original and its projection in the agent's
    /// current branch, whether its step is still planned, sealed or committed.
    ///
    /// A deferred event may occur in more than one step. Its first raw row
    /// remains the normalization and projection authority across upgrades;
    /// reading it neither stages an input nor acknowledges its disposition.
    pub fn first_subject_input(
        &self,
        agent_id: EntityId,
        source_event_id: EntityId,
    ) -> Result<Option<StoredSessionEvent>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let branch: Option<String> = conn.query_row(
            "SELECT branch_id FROM subject_branch_heads WHERE agent_id=?1", [agent_id.to_string()],
            |row| row.get(0),
        ).optional().map_err(storage_error)?;
        let Some(branch) = branch else { return Ok(None); };
        let branch = branch.parse().map_err(storage_error)?;
        Self::first_input_through(&conn, branch, source_event_id, i64::MAX)
    }

    /// Keep what a projected history depends on until its plan is admitted.
    pub fn remember_history_bindings(
        &self, scope: EntityId, leaf: Option<u64>, bindings: std::collections::BTreeSet<String>,
    ) {
        *self.history_bindings.lock() = Some(HistoryBindings { scope, leaf, bindings });
    }

    /// 历史工具返回原始事件 ID，输入投影还会给出收件 ID。两者都必须在
    /// 本次封存的分支前缀中存在，不能借此重新投递输入或引用分叉后的事件。
    pub fn obligation_origin_in_history(&self, source: &SubjectContextRef, id: EntityId)
        -> Result<bool, ShenkoError>
    {
        Self::obligation_origin_in_history_on(&self.ledger.conn.lock(), source, id)
    }

    pub(crate) fn obligation_origin_in_history_on(
        conn: &rusqlite::Connection, source: &SubjectContextRef, id: EntityId,
    ) -> Result<bool, ShenkoError> {
        let Some(leaf) = source.leaf_seq else { return Ok(false) };
        let through = i64::try_from(leaf).map_err(storage_error)?;
        for (scope, lower, upper) in crate::subject_branches::history_segments(conn, source.scope_id, 0, through)? {
            let found: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM session_events
                    WHERE event_id=?1 AND session_id=?2 AND seq BETWEEN ?3 AND ?4)
                 OR EXISTS(SELECT 1 FROM subject_raw_inputs i JOIN session_events e ON e.event_id=i.raw_event_id
                    WHERE i.source_event_id=?1 AND i.session_id=?2 AND i.seq BETWEEN ?3 AND ?4
                      AND e.session_id=i.session_id AND e.seq=i.seq)",
                params![id.to_string(), scope.to_string(), lower, upper], |row| row.get(0),
            ).map_err(storage_error)?;
            if found { return Ok(true); }
        }
        Ok(false)
    }

    /// Resolve a canonical lowercase event ID prefix `[canonical, upper)` within
    /// `branch`'s visible history through `through` using only primary-key and
    /// `idx_subject_raw_inputs_source_session` range scans.
    pub fn resolve_branch_event_id_prefix(
        &self,
        branch: EntityId,
        through: i64,
        canonical: &str,
        upper: &str,
    ) -> Result<crate::history_inspect::IdPrefixMatch, ShenkoError> {
        Self::resolve_branch_event_id_prefix_on(
            &self.ledger.conn.lock(),
            branch,
            through,
            canonical,
            upper,
        )
    }

    pub(crate) fn resolve_branch_event_id_prefix_on(
        conn: &rusqlite::Connection,
        branch: EntityId,
        through: i64,
        canonical: &str,
        upper: &str,
    ) -> Result<crate::history_inspect::IdPrefixMatch, ShenkoError> {
        use crate::history_inspect::{IdPrefixMatch, MAX_PREFIX_CANDIDATES, PREFIX_PAGE_SIZE};

        if through < 0 {
            return Ok(IdPrefixMatch::NotFound);
        }
        let segments = crate::subject_branches::history_segments(conn, branch, 0, through)?;
        if segments.is_empty() {
            return Ok(IdPrefixMatch::NotFound);
        }
        let in_segments = |raw_session: &str, seq: i64| -> bool {
            raw_session.parse::<EntityId>().is_ok_and(|session| {
                segments
                    .iter()
                    .any(|(scope, lo, hi)| *scope == session && seq >= *lo && seq <= *hi)
            })
        };
        let mut matches: Vec<EntityId> = Vec::new();
        // 1. Keyset-paginated primary-key range scan over `session_events(event_id)`.
        {
            let mut cursor: Option<String> = None;
            let mut examined: usize = 0;
            loop {
                let mut stmt = if cursor.is_some() {
                    conn.prepare_cached(
                        "SELECT event_id, session_id, seq
                         FROM session_events
                         WHERE event_id > ?1 AND event_id < ?2
                         ORDER BY event_id
                         LIMIT ?3",
                    )
                    .map_err(storage_error)?
                } else {
                    conn.prepare_cached(
                        "SELECT event_id, session_id, seq
                         FROM session_events
                         WHERE event_id >= ?1 AND event_id < ?2
                         ORDER BY event_id
                         LIMIT ?3",
                    )
                    .map_err(storage_error)?
                };
                let bound = cursor.as_deref().unwrap_or(canonical);
                let mut rows = stmt
                    .query(params![bound, upper, PREFIX_PAGE_SIZE])
                    .map_err(storage_error)?;
                let mut page_rows = 0usize;
                let mut last_id: Option<String> = None;
                while let Some(row) = rows.next().map_err(storage_error)? {
                    page_rows += 1;
                    let raw_id: String = row.get(0).map_err(storage_error)?;
                    let raw_session: String = row.get(1).map_err(storage_error)?;
                    let seq: i64 = row.get(2).map_err(storage_error)?;
                    last_id = Some(raw_id.clone());
                    if !in_segments(&raw_session, seq) {
                        continue;
                    }
                    let Ok(id) = raw_id.parse::<EntityId>() else {
                        continue;
                    };
                    if !matches.contains(&id) {
                        matches.push(id);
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
                    let has_more: bool = conn
                        .query_row(
                            "SELECT EXISTS(
                                 SELECT 1 FROM session_events
                                 WHERE event_id > ?1 AND event_id < ?2
                                 LIMIT 1
                             )",
                            params![&last_id, upper],
                            |row| row.get(0),
                        )
                        .map_err(storage_error)?;
                    if has_more {
                        return Ok(IdPrefixMatch::PrefixTooBroad { observed: matches });
                    }
                    break;
                }
                cursor = Some(last_id);
            }
        }
        // 2. Distinct keyset B-tree jump over `idx_subject_raw_inputs_source_session`.
        // Stepping strictly past each distinct `source_event_id` skips arbitrary
        // duplicate staging rows of the same event in O(log N) per distinct ID.
        {
            let mut cursor: Option<String> = None;
            let mut distinct_examined: usize = 0;
            let mut first_stmt = conn
                .prepare_cached(
                    "SELECT i.source_event_id
                     FROM subject_raw_inputs i
                     WHERE i.source_event_id >= ?1 AND i.source_event_id < ?2
                     ORDER BY i.source_event_id
                     LIMIT 1",
                )
                .map_err(storage_error)?;
            let mut next_stmt = conn
                .prepare_cached(
                    "SELECT i.source_event_id
                     FROM subject_raw_inputs i
                     WHERE i.source_event_id > ?1 AND i.source_event_id < ?2
                     ORDER BY i.source_event_id
                     LIMIT 1",
                )
                .map_err(storage_error)?;
            let mut visible_stmt = conn
                .prepare_cached(
                    "SELECT EXISTS(
                         SELECT 1 FROM subject_raw_inputs i
                         CROSS JOIN session_events e ON e.event_id = i.raw_event_id
                         WHERE i.source_event_id = ?1 AND i.session_id = ?2 AND i.seq BETWEEN ?3 AND ?4
                           AND e.session_id = i.session_id AND e.seq = i.seq
                     )",
                )
                .map_err(storage_error)?;
            loop {
                let candidate: Option<String> = match &cursor {
                    None => first_stmt
                        .query_row(params![canonical, upper], |row| row.get(0))
                        .optional()
                        .map_err(storage_error)?,
                    Some(after) => next_stmt
                        .query_row(params![after, upper], |row| row.get(0))
                        .optional()
                        .map_err(storage_error)?,
                };
                let Some(raw_source_id) = candidate else {
                    break;
                };
                if distinct_examined >= MAX_PREFIX_CANDIDATES {
                    return Ok(IdPrefixMatch::PrefixTooBroad { observed: matches });
                }
                distinct_examined += 1;
                if let Ok(id) = raw_source_id.parse::<EntityId>()
                    && !matches.contains(&id)
                {
                    let mut visible = false;
                    for (scope, lo, hi) in &segments {
                        let found: bool = visible_stmt
                            .query_row(
                                params![&raw_source_id, scope.to_string(), *lo, *hi],
                                |row| row.get(0),
                            )
                            .map_err(storage_error)?;
                        if found {
                            visible = true;
                            break;
                        }
                    }
                    if visible {
                        matches.push(id);
                        if matches.len() >= 2 {
                            return Ok(IdPrefixMatch::Ambiguous(matches));
                        }
                    }
                }
                cursor = Some(raw_source_id);
            }
        }
        Ok(match matches.as_slice() {
            [only] => IdPrefixMatch::Unique(*only),
            _ => IdPrefixMatch::NotFound,
        })
    }

    /// Resolve an `obligation.origin_event_id` string (full UUID or 8–35 char
    /// unambiguous hex/hyphen prefix). Visible current-turn events take
    /// priority; if none match, falls back to the branch's sealed history.
    pub fn resolve_obligation_origin_ref(
        &self,
        candidates: &[EntityId],
        source: &SubjectContextRef,
        raw: &str,
    ) -> Result<EntityId, String> {
        Self::resolve_obligation_origin_ref_on(&self.ledger.conn.lock(), candidates, source, raw)
    }

    pub(crate) fn resolve_obligation_origin_ref_on(
        conn: &rusqlite::Connection,
        candidates: &[EntityId],
        source: &SubjectContextRef,
        raw: &str,
    ) -> Result<EntityId, String> {
        use crate::history_inspect::IdPrefixMatch;
        use shenko_types::output::{
            EntityIdRef, format_ambiguous_id_candidates, parse_entity_id_ref,
        };

        let (trimmed, canonical, upper) = match parse_entity_id_ref(raw, "origin_event_id")? {
            EntityIdRef::Exact(full) => return Ok(full),
            EntityIdRef::Prefix {
                raw,
                canonical,
                upper,
            } => (raw, canonical, upper),
        };
        let mut turn_matches: Vec<EntityId> = Vec::new();
        for candidate in candidates {
            if !turn_matches.contains(candidate) && candidate.to_string().starts_with(&canonical) {
                turn_matches.push(*candidate);
            }
        }
        match turn_matches.as_slice() {
            [only] => return Ok(*only),
            many if many.len() >= 2 => {
                let conflicts = format_ambiguous_id_candidates(many);
                return Err(format!(
                    "origin_event_id 前缀 {trimmed:?} 存在歧义，匹配到多个本轮事件（{}），请提供更长前缀或完整 UUID。",
                    conflicts.join("、")
                ));
            }
            _ => {}
        }
        let Some(leaf) = source.leaf_seq else {
            return Err(format!(
                "origin_event_id 前缀 {trimmed:?} 未匹配本轮或本分支已封存历史中的任何事件。请核对前缀、提供完整 UUID 或省略此字段。"
            ));
        };
        let through = i64::try_from(leaf).map_err(|error| error.to_string())?;
        match Self::resolve_branch_event_id_prefix_on(
            conn,
            source.scope_id,
            through,
            &canonical,
            &upper,
        )
        .map_err(|error| error.to_string())?
        {
            IdPrefixMatch::Unique(id) => Ok(id),
            IdPrefixMatch::Ambiguous(conflicts) => {
                let listed = format_ambiguous_id_candidates(&conflicts);
                Err(format!(
                    "origin_event_id 前缀 {trimmed:?} 存在歧义，在本分支已封存历史中匹配到多个事件（{}），请提供更长前缀或完整 UUID。",
                    listed.join("、")
                ))
            }
            IdPrefixMatch::PrefixTooBroad { observed } => {
                let hint = if observed.is_empty() {
                    String::new()
                } else {
                    format!(
                        "（已见候选：{}）",
                        observed
                            .iter()
                            .map(EntityId::to_string)
                            .collect::<Vec<_>>()
                            .join("、")
                    )
                };
                Err(format!(
                    "origin_event_id 前缀 {trimmed:?} 覆盖的索引候选过多，无法安全确认唯一性{hint}，请补长前缀或提供完整 UUID。"
                ))
            }
            IdPrefixMatch::NotFound => Err(format!(
                "origin_event_id 前缀 {trimmed:?} 未匹配本轮或本分支已封存历史中的任何事件。请核对前缀、提供完整 UUID 或省略此字段。"
            )),
        }
    }

    /// 只读取这次 S0 之前在该分支实际呈现过的原件。读历史不会重新投递它。
    pub fn input_in_frozen_history(&self, source: &SubjectContextRef, id: EntityId)
        -> Result<Option<shenko_types::inbox::InboxEvent>, ShenkoError>
    {
        Self::input_in_frozen_history_on(&self.ledger.conn.lock(), source, id)
    }

    pub(crate) fn input_in_frozen_history_on(conn: &rusqlite::Connection, source: &SubjectContextRef, id: EntityId)
        -> Result<Option<shenko_types::inbox::InboxEvent>, ShenkoError>
    {
        Ok(Self::input_with_commit_in_frozen_history_on(conn, source, id)?.map(|(event, _)| event))
    }

    /// 恢复发言时允许引用已封存历史中的入站邀请，但前提是该事件在该会话当前只接收约定生效之后才到达，
    /// 避免在经过多轮工具调用后无法恢复发言，同时绝不允许重放只接收之前的旧消息绕过约定。
    pub fn speak_input_in_frozen_history(
        &self,
        source: &SubjectContextRef,
        spec: &shenko_types::output::ParticipationSpec,
    ) -> Result<Option<shenko_types::inbox::InboxEvent>, ShenkoError> {
        Self::speak_input_in_frozen_history_on(&self.ledger.conn.lock(), source, spec)
    }

    pub(crate) fn speak_input_in_frozen_history_on(
        conn: &rusqlite::Connection,
        source: &SubjectContextRef,
        spec: &shenko_types::output::ParticipationSpec,
    ) -> Result<Option<shenko_types::inbox::InboxEvent>, ShenkoError> {
        let Some((inbox_event, staged_commit_seq)) =
            Self::input_with_commit_in_frozen_history_on(conn, source, spec.event_id)?
        else {
            return Ok(None);
        };
        let Some(target) = spec.target(&inbox_event) else {
            return Ok(None);
        };
        let agent_id: Option<String> = conn
            .query_row(
                "SELECT agent_id FROM raw_sessions WHERE session_id=?1",
                params![source.scope_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        if let Some(agent_id) = agent_id {
            let agent_id: EntityId = agent_id.parse().map_err(storage_error)?;
            if let Some((listen_event_id, listen_created_seq)) =
                crate::channel::active_listen_seq(conn, agent_id, source.scope_id, &target)
                    .map_err(|error| ShenkoError::storage(error.to_string()))?
                && (spec.event_id == listen_event_id || staged_commit_seq <= listen_created_seq)
            {
                return Ok(None);
            }
        }
        Ok(Some(inbox_event))
    }

    fn input_with_commit_in_frozen_history_on(
        conn: &rusqlite::Connection,
        source: &SubjectContextRef,
        id: EntityId,
    ) -> Result<Option<(shenko_types::inbox::InboxEvent, i64)>, ShenkoError> {
        let Some(leaf) = source.leaf_seq else { return Ok(None); };
        let through = i64::try_from(leaf).map_err(storage_error)?;
        let Some((raw, staged_commit_seq)) =
            Self::first_input_through_with_commit(conn, source.scope_id, id, through)?
        else {
            return Ok(None);
        };
        if raw.event_type != "user" { return Ok(None); }
        #[derive(serde::Deserialize)]
        struct Original { inbox_event: shenko_types::inbox::InboxEvent }
        let Original { inbox_event } = serde_json::from_str(&raw.data)?;
        if inbox_event.event_id != id { return Err(ShenkoError::conflict("历史原件与来源事件不符")); }
        Ok(Some((inbox_event, staged_commit_seq)))
    }

    fn first_input_through(conn: &rusqlite::Connection, branch: EntityId, source_event_id: EntityId, through: i64)
        -> Result<Option<StoredSessionEvent>, ShenkoError>
    {
        Ok(Self::first_input_through_with_commit(conn, branch, source_event_id, through)?.map(|(raw, _)| raw))
    }

    fn first_input_through_with_commit(
        conn: &rusqlite::Connection,
        branch: EntityId,
        source_event_id: EntityId,
        through: i64,
    ) -> Result<Option<(StoredSessionEvent, i64)>, ShenkoError> {
        for (scope, lower, upper) in crate::subject_branches::history_segments(conn, branch, 0, through)? {
            let found: Option<(String, i64)> = conn.query_row(
                "SELECT raw_event_id, commit_seq FROM subject_raw_inputs
                 WHERE session_id=?1 AND source_event_id=?2 AND seq BETWEEN ?3 AND ?4
                 ORDER BY seq, commit_seq LIMIT 1",
                params![scope.to_string(), source_event_id.to_string(), lower, upper],
                |row| Ok((row.get(0)?, row.get(1)?)),
            ).optional().map_err(storage_error)?;
            if let Some((raw_id, commit_seq)) = found {
                let id = raw_id.parse().map_err(storage_error)?;
                let raw = read_session_event(conn, id)?.ok_or_else(||
                    ShenkoError::conflict("staged input original raw row missing"))?;
                return Ok(Some((raw, commit_seq)));
            }
        }
        Ok(None)
    }

    /// The old loop carried only the last thought in memory. Admitting an
    /// upgraded committed history without its raw result would silently drop
    /// even that carry, so require explicit migration instead of guessing.
    pub fn require_subject_raw_coverage(
        &self,
        head: &SubjectBranchHead,
        step: &SubjectStep,
    ) -> Result<(), ShenkoError> {
        let object = step.model_result_ref.as_ref()
            .ok_or_else(|| ShenkoError::conflict("committed model result missing"))?;
        let conn = self.ledger.conn.lock();
        let covered: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_events
                WHERE session_id=?1 AND event_type='assistant'
                  AND json_extract(data,'$.step_id')=?2
                  AND json_extract(data,'$.model_result_ref.digest')=?3)",
            params![head.branch_id.0.to_string(), step.step_id.to_string(), object.digest.to_string()],
            |row| row.get(0),
        ).map_err(storage_error)?;
        if !covered {
            return Err(ShenkoError::conflict(
                "raw history migration required: committed model result has no branch raw fact; inference blocked",
            ));
        }
        Ok(())
    }

    /// Global ledger provenance for S0 and the legacy admission boundary.
    pub fn current_commit_seq(&self) -> Result<u64, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let seq: i64 = conn.query_row("SELECT COALESCE(MAX(seq),0) FROM commit_log", [], |row| row.get(0))
            .map_err(storage_error)?;
        u64::try_from(seq).map_err(|error| ShenkoError::storage(error.to_string()))
    }

    /// The read/project/seal gap must not omit a concurrently staged input or
    /// bind a request to a window that ceased to be the scope's head.
    pub(crate) fn validate_subject_context(
        &self,
        tx: &Transaction<'_>,
        head: &SubjectBranchHead,
        step: &SubjectStep,
    ) -> Result<(), ShenkoError> {
        let object = step.input_plan_ref.as_ref()
            .ok_or_else(|| ShenkoError::conflict("S0 input plan missing"))?;
        // Skip the potentially large sealed provider payload.
        let mut input = crate::sealed_json::select_fields(&self.cas.read_object(&object.digest)?, &[
            "schema_version", "step_id", "step_no", "semantic_wait", "provider_binding",
            "context/source", "context/profile_digest", "events", "attention",
            "reconciliation_docket", "obligations", "context/obligation_frontier_digest",
        ])?;
        if !crate::store::admitted_input_plan_schema(
            input.get("schema_version").and_then(serde_json::Value::as_u64),
        )
            || input.get("step_id") != Some(&serde_json::to_value(step.step_id)?)
            || input.get("step_no").and_then(serde_json::Value::as_u64) != Some(step.step_no)
        {
            return Err(ShenkoError::conflict("S0 schema/step identity mismatch"));
        }
        let frozen_wait: Option<shenko_types::subject::SemanticWait> = serde_json::from_value(
            input.get("semantic_wait").cloned()
                .ok_or_else(|| ShenkoError::conflict("S0 semantic wait snapshot missing"))?,
        )?;
        let current_wait = crate::semantic_wait::read_latest(tx, head.agent_id)?;
        if frozen_wait != current_wait {
            return Err(ShenkoError::ResnapshotRequired {
                reason: "S0 semantic wait changed during projection".into(),
            });
        }
        if let Some(wait) = current_wait.as_ref().filter(|wait| wait.is_active()) {
            let binding = input.get("provider_binding")
                .ok_or_else(|| ShenkoError::conflict("S0 semantic wait provider binding missing"))?;
            if shenko_types::object::Digest::blake3(&serde_json::to_vec(binding)?)
                != wait.model_binding_digest
            {
                return Err(ShenkoError::conflict("S0 semantic wait model binding changed"));
            }
        }
        let context: SubjectContextRef = serde_json::from_value(
            input.pointer("/context/source").cloned()
                .ok_or_else(|| ShenkoError::conflict("S0 context source missing"))?
        )?;
        // 即使依赖集合为空也要先在 CAS 事务内检查回滚。旧计划按封存时的
        // 信息分别保留全局执行时钟或全局提交序号校验。
        match context.execution_revision {
            Some(revision) => {
                let (current, changed) = self.context_execution_changes_tx(tx, Some(revision))?;
                let projected = self.history_bindings.lock();
                let bindings = context.execution_bindings.as_ref().or_else(|| projected.as_ref()
                    .filter(|history| (history.scope, history.leaf) == (context.scope_id, context.leaf_seq))
                    .map(|history| &history.bindings));
                let stale = match bindings {
                    Some(bindings) => changed.iter().any(|id| bindings.contains(id)),
                    None => current != revision,
                };
                drop(projected);
                if stale {
                    return Err(ShenkoError::ResnapshotRequired {
                        reason: format!("S0 execution facts changed since projection ({revision} to {current})"),
                    });
                }
            }
            None => {
                let source_commit_seq: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(seq),0) FROM commit_log", [], |row| row.get(0),
                ).map_err(storage_error)?;
                if u64::try_from(source_commit_seq).ok() != Some(context.source_commit_seq) {
                    return Err(ShenkoError::ResnapshotRequired {
                        reason: "S0 execution evidence/source commit changed".into(),
                    });
                }
            }
        }
        if context.scope_id != EntityId(head.branch_id.0) {
            return Err(ShenkoError::conflict("S0 staged input scope changed"));
        }
        let staged = staged_event_ids(tx, step.step_id)?;
        // 后加入的原件可能沿用更早的 seq，须重投影，不能假设新链接只追加在尾部。
        if staged.len() > context.input_raw_event_ids.len()
            && context.input_raw_event_ids.iter().all(|id| staged.contains(id))
        {
            return Err(ShenkoError::ResnapshotRequired {
                reason: "S0 staged inputs appended during projection".into(),
            });
        }
        if staged != context.input_raw_event_ids {
            return Err(ShenkoError::conflict("S0 staged input scope/set changed"));
        }
        let records = staged_inputs(tx, step.step_id)?;
        let originals = records.iter().map(|record| {
            let mut data: serde_json::Value = serde_json::from_str(&record.data)?;
            data.get_mut("inbox_event").map(serde_json::Value::take)
                .ok_or_else(|| ShenkoError::conflict("staged original inbox event missing"))
        }).collect::<Result<Vec<_>, ShenkoError>>()?;
        if input.get("events").and_then(serde_json::Value::as_array) != Some(&originals) {
            return Err(ShenkoError::conflict("S0 original inbox facts changed"));
        }
        // These reads precede projection and can move independently of the
        // execution clock. Compare them in the same transaction as the CAS.
        if context.execution_revision.is_some() {
            let current_attention = Self::current_subject_attention_conn(tx, head.agent_id)?;
            if serde_json::to_value(&current_attention)? != input["attention"] {
                return Err(ShenkoError::ResnapshotRequired {
                    reason: "S0 attention decision changed during projection".into(),
                });
            }
            let current_docket = self.open_reconciliation_docket_conn(
                tx, head.agent_id, crate::reconcile::RECONCILIATION_DOCKET_ITEMS,
            )?;
            if serde_json::to_value(&current_docket)? != input["reconciliation_docket"] {
                return Err(ShenkoError::ResnapshotRequired {
                    reason: "S0 reconciliation docket changed during projection".into(),
                });
            }
            let events = originals.into_iter().map(serde_json::from_value)
                .collect::<Result<Vec<_>, _>>()?;
            let current_frontier = Self::subject_obligation_frontier_conn(
                tx, head.agent_id, step.step_no,
                &crate::subject_state::obligation_references(&events),
                crate::subject_state::OBLIGATION_FRONTIER_ITEMS,
            )?;
            // The budget may shorten only the displayed page. A settlement
            // that shortens the live page must invalidate even its last item.
            let shown: Vec<shenko_types::subject::PendingObligation> =
                serde_json::from_value(input["obligations"].take())?;
            if !current_frontier.obligations.starts_with(&shown)
                || input["context"]["obligation_frontier_digest"] != current_frontier.digest()?.0
            {
                return Err(ShenkoError::ResnapshotRequired {
                    reason: "S0 obligation frontier changed during projection".into(),
                });
            }
        }
        let leaf = crate::subject_branches::history_leaf_conn(tx, context.scope_id)?;
        let leaf = leaf.map(u64::try_from).transpose()
            .map_err(|error| ShenkoError::storage(error.to_string()))?;
        // Only the head's model generation is needed here: extract it in SQL
        // instead of decoding the whole (potentially large) window body.
        let window: Option<(String, i64, Option<i64>)> = tx.query_row(
            "SELECT window_id, generation,
                    CASE WHEN json_type(body,'$.model_generation')='integer'
                         THEN json_extract(body,'$.model_generation') END
             FROM context_windows WHERE scope_id = ?1
             ORDER BY generation DESC LIMIT 1",
            params![context.scope_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional().map_err(storage_error)?;
        let (generation, stored_profile): (i64, Option<String>) = tx.query_row(
            "SELECT model_generation,profile_digest FROM context_window_scopes WHERE scope_id = ?1",
            params![context.scope_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)),
        ).optional().map_err(storage_error)?.unwrap_or((0, None));
        let profile: shenko_types::object::Digest = serde_json::from_value(
            input.pointer("/context/profile_digest").cloned()
                .ok_or_else(|| ShenkoError::conflict("S0 context profile missing"))?
        )?;
        let window = window.map(|(id, generation, model_generation)| -> Result<(String, i64, u64), ShenkoError> {
            let model_generation = model_generation.and_then(|value| u64::try_from(value).ok())
                .ok_or_else(|| ShenkoError::conflict("S0 window model generation missing"))?;
            Ok((id, generation, model_generation))
        }).transpose()?;
        if leaf != context.leaf_seq
            || window != Some((context.window_id.to_string(),
                i64::try_from(context.window_generation)
                    .map_err(|_| ShenkoError::conflict("S0 window generation overflow"))?,
                context.model_generation))
            || u64::try_from(generation).ok() != Some(context.model_generation)
            || stored_profile.as_deref() != Some(profile.0.as_str())
        {
            // Retryable: history/window/model generation moved between
            // projection and CAS (a bare leaf append lands here). That is a
            // stale source, not a corrupt seal; a conflict would exit the
            // subject loop instead of letting it reproject.
            return Err(ShenkoError::ResnapshotRequired {
                reason: "S0 history/window/model generation changed".into(),
            });
        }
        Ok(())
    }

    /// The first complete ingress projection, shared by volatile wake delivery
    /// and durable recovery. Reading it never acknowledges the event.
    pub fn inbox_event_original(
        &self, agent_id: EntityId, event_id: EntityId,
    ) -> Result<Option<shenko_types::inbox::InboxEvent>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let row: Option<(String, String, String)> = conn.query_row(
            "SELECT kind,source,data FROM inbox_events WHERE agent_id=?1 AND event_id=?2",
            params![agent_id.to_string(), event_id.to_string()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).optional().map_err(storage_error)?;
        row.map(|(kind, source, data)| {
            inbox_projection(&conn, agent_id, event_id, &kind, &source, &data)
        }).transpose()
    }

    /// Read a bounded page of original inbox facts in durable arrival order.
    /// This is deliberately independent of consumption and attention state:
    /// an expiry/filter-health reader must be able to inspect the exact
    /// originals without acknowledging them or making them eligible for S0.
    pub fn inbox_events_after(
        &self,
        agent_id: EntityId,
        after_event_id: Option<EntityId>,
        limit: usize,
    ) -> Result<Vec<(EntityId, String)>, ShenkoError> {
        if limit == 0 || limit > 256 {
            return Err(ShenkoError::conflict("inbox page limit must be between 1 and 256"));
        }
        let conn = self.ledger.conn.lock();
        let after_rowid: Option<i64> = match after_event_id {
            Some(event_id) => {
                let rowid: Option<i64> = conn.query_row(
                    "SELECT rowid FROM inbox_events WHERE agent_id=?1 AND event_id=?2",
                    params![agent_id.to_string(), event_id.to_string()],
                    |row| row.get(0),
                ).optional().map_err(storage_error)?;
                Some(rowid.ok_or_else(|| ShenkoError::not_found("inbox page cursor"))?)
            }
            None => None,
        };
        let mut stmt = conn.prepare_cached(
            "SELECT event_id,data FROM inbox_events
             WHERE agent_id=?1 AND (?2 IS NULL OR rowid>?2)
             ORDER BY rowid LIMIT ?3",
        ).map_err(storage_error)?;
        let rows = stmt.query_map(params![agent_id.to_string(), after_rowid, limit as i64], |row|
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        rows.into_iter().map(|(event_id, data)| {
            let event_id = event_id.parse::<EntityId>().map_err(|error| ShenkoError::storage(error.to_string()))?;
            Ok((event_id, data))
        }).collect()
    }

    /// Persist a wake's original before it competes for the bounded attention
    /// window. Native results have a durable result identity but their old
    /// delivery projection used a fresh timestamp; preserve its FIRST timestamp
    /// on redelivery while requiring the same source, kind and complete payload.
    pub fn retain_inbox_event(
        &self, agent_id: EntityId, event: &shenko_types::inbox::InboxEvent,
    ) -> Result<shenko_types::inbox::InboxEvent, ShenkoError> {
        if let Some(original) = self.inbox_event_original(agent_id, event.event_id)? {
            let native_redelivery = event.kind == shenko_types::inbox::InboxEventKind::TaskResult
                && original.kind == event.kind && original.source == event.source
                && original.payload == event.payload;
            if original != *event && !native_redelivery {
                return Err(ShenkoError::conflict("inbox projection differs from its durable original"));
            }
            return Ok(original);
        }
        let value = serde_json::to_value(event)?;
        let kind = value["kind"].as_str().ok_or_else(|| ShenkoError::conflict("inbox kind missing"))?;
        if let Err(error) = self.admit_inbox_event(event.event_id, agent_id, kind, &event.source, &value) {
            // Another ingress reader may have retained the same original
            // between our read and admission. The durable bytes still win.
            if let Some(original) = self.inbox_event_original(agent_id, event.event_id)?
                && (original == *event || (event.kind == shenko_types::inbox::InboxEventKind::TaskResult
                    && original.kind == event.kind && original.source == event.source
                    && original.payload == event.payload))
            {
                return Ok(original);
            }
            return Err(match error.downcast::<ShenkoError>() {
                Ok(error) => error,
                Err(error) => ShenkoError::storage(format!("retain inbox original: {error:#}")),
            });
        }
        Ok(event.clone())
    }

    /// Bounded recovery of complete subject-input originals, read directly by
    /// the normal Planned loop when a volatile wake was lost or backpressured.
    /// Every typed ingress shares this queue; native results retain their
    /// original T2 identity and independent settlement protocol.
    /// Commit-authority system records belong to control replay. Preserve them
    /// in the ledger without presenting them or spending a subject input slot.
    ///
    /// Each row carries its stable event identity next to the original bytes:
    /// a caller that cannot decode one admitted input must be able to name the
    /// fact it left untouched instead of dropping an anonymous row.
    ///
    /// Native E1 observations remain ready until a nonDeferred S1, as
    /// native-child T2 results do in their own delivery path. Filter
    /// disposition before LIMIT so acknowledged observations cannot starve
    /// newer input.
    ///
    /// Fresh interactive sources share the page in rounds, oldest first within each
    /// source. A busy group feed cannot fill every slot ahead of another source.
    /// Recent real-time interaction (unconsumed undisposed `message`/`media_priority`
    /// with SQLite `created_at` at most 3600 whole seconds before now) takes the
    /// first lane; older unconsumed input remains eligible in the next lane and
    /// keeps rotating per source. Deferred input rotates by its last
    /// presentation commit, so an undecided old message cannot monopolize S0.
    /// A source pause and an explicit review time are filtered before LIMIT;
    /// their originals stay durable and become visible when the pause ends.
    pub fn pending_inbox_events(
        &self,
        agent_id: EntityId,
        limit: usize,
    ) -> Result<Vec<(EntityId, String)>, ShenkoError> {
        // Filtering is a durable evaluation, not a silent SELECT-side guess.
        // Run it before the bounded page so quarantined originals cannot
        // starve newer legal input and health readers can audit every match.
        self.apply_message_filters(agent_id)?;
        let limit = i64::try_from(limit)
            .map_err(|_| ShenkoError::conflict("pending input limit is too large"))?;
        let conn = self.ledger.conn.lock();
        let mut stmt = conn.prepare_cached(&format!("{PENDING_INBOX_ELIGIBLE}{PENDING_INBOX_PAGE_SUFFIX}
            SELECT i.event_id,i.kind,i.source,i.data FROM page r JOIN inbox_events i ON i.rowid=r.queued
            ORDER BY r.priority,r.source_round,COALESCE(r.commit_seq,0),r.queued"))
            .map_err(storage_error)?;
        let rows = stmt.query_map(params![agent_id.to_string(), chrono::Utc::now().to_rfc3339(), "[]", limit],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
                row.get::<_, String>(2)?, row.get::<_, String>(3)?)))
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?;
        rows.into_iter()
            .map(|(event_id, kind, source, data)| {
                let event_id = event_id
                    .parse::<EntityId>()
                    .map_err(|error| ShenkoError::storage(error.to_string()))?;
                // Native T2 owns a bare TaskResult row, not an InboxEvent
                // envelope. Project it read-only; never replace the evidence
                // bytes or bypass the internal native admission lane. A row
                // this reader cannot understand remains identifiable for the
                // subject's per-row undecodable-fact journal.
                let data = if kind == "task_result" && source == "native-child" {
                    match inbox_projection(&conn, agent_id, event_id, &kind, &source, &data) {
                        Ok(event) => serde_json::to_string(&event)?,
                        Err(_) => data,
                    }
                } else { data };
                Ok((event_id, data))
            })
            .collect()
    }

    /// Whether anything happened for a subject that chose to be quiet at
    /// `since`, having read its history up to `after_seq`: input it has not
    /// been shown, an input or promise whose time came meanwhile, a message
    /// that failed to go out, or a runtime fact. What it already saw and put
    /// off without a time does not count.
    pub fn quiet_subject_has_news(
        &self, agent_id: EntityId, branch: &BranchId, after_seq: u64, since: chrono::DateTime<chrono::Utc>,
    ) -> Result<bool, ShenkoError> {
        self.quiet_subject_has_news_with_filter(agent_id, branch, after_seq, since, None)
    }

    /// Whether `event` is a direct native tool's `task_result` (such as
    /// `context.notebook`, `bash`, `memory.query`, or `issue.submit`) rather
    /// than an asynchronous `model.child` run or external inbound event.
    ///
    /// Direct native tool results are delivered to the model as native
    /// `tool_result` messages paired with their `tool_call`, so they do not
    /// require manual `dispose` and settle automatically on S1 commit.
    pub fn is_direct_native_tool_result(&self, event: &shenko_types::inbox::InboxEvent) -> bool {
        if event.kind != shenko_types::inbox::InboxEventKind::TaskResult
            || event.source != "native-child"
        {
            return false;
        }
        let Ok(result) =
            serde_json::from_value::<shenko_types::task::TaskResult>(event.payload.clone())
        else {
            return false;
        };
        self.external_task(result.task_id)
            .is_ok_and(|task| task.kind != crate::external::MODEL_CHILD_KIND)
    }

    /// Same quiet wakeup rule as `quiet_subject_has_news`, with an optional
    /// subject-chosen `wake_filter` over pending input rows. When `wake_filter`
    /// is `None` (or unconstrained), the SQL and verdict are byte-for-byte the
    /// original rule. Deadline expiry is owned by the caller and never gated
    /// by the filter.
    pub fn quiet_subject_has_news_with_filter(
        &self, agent_id: EntityId, branch: &BranchId, after_seq: u64, since: chrono::DateTime<chrono::Utc>,
        wake_filter: Option<&shenko_types::subject::WakeFilter>,
    ) -> Result<bool, ShenkoError> {
        self.apply_message_filters(agent_id)?;
        let conn = self.ledger.conn.lock();
        let input: bool = match wake_filter.filter(|f| !f.is_unconstrained()) {
            None => conn.prepare_cached(&format!("{PENDING_INBOX_ELIGIBLE}
                SELECT EXISTS(SELECT 1 FROM eligible e
                    JOIN effective_disp d ON d.event_id=e.event_id
                    JOIN inbox_events i ON i.event_id=e.event_id
                    WHERE (
                        (d.commit_seq IS NULL
                         AND NOT (
                             i.kind='task_result' AND i.source='native-child'
                             AND COALESCE(json_extract(i.data,'$.outcome'),'')='succeeded'
                             AND EXISTS (
                                 SELECT 1 FROM tasks t
                                 WHERE t.task_id=json_extract(i.data,'$.task_id')
                                   AND COALESCE(json_extract(t.data,'$.kind'),'')<>'model.child'
                             )
                         ))
                        OR julianday(json_extract(d.disposition,'$.review_after'))>julianday(?4)
                    ))"))
                .and_then(|mut stmt| stmt.query_row(
                    params![agent_id.to_string(), chrono::Utc::now().to_rfc3339(), "[]", since.to_rfc3339()], |row| row.get(0)))
                .map_err(storage_error)?,
            Some(filter) => {
                let mut stmt = conn.prepare_cached(&format!("{PENDING_INBOX_ELIGIBLE}
                    SELECT e.source, i.data FROM eligible e
                    JOIN effective_disp d ON d.event_id=e.event_id
                    JOIN inbox_events i ON i.event_id=e.event_id
                    WHERE (
                        (d.commit_seq IS NULL
                         AND NOT (
                             i.kind='task_result' AND i.source='native-child'
                             AND COALESCE(json_extract(i.data,'$.outcome'),'')='succeeded'
                             AND EXISTS (
                                 SELECT 1 FROM tasks t
                                 WHERE t.task_id=json_extract(i.data,'$.task_id')
                                   AND COALESCE(json_extract(t.data,'$.kind'),'')<>'model.child'
                             )
                         ))
                        OR julianday(json_extract(d.disposition,'$.review_after'))>julianday(?4)
                    )"))
                    .map_err(storage_error)?;
                let mut rows = stmt.query(
                    params![agent_id.to_string(), chrono::Utc::now().to_rfc3339(), "[]", since.to_rfc3339()])
                    .map_err(storage_error)?;
                let mut matched = false;
                while let Some(row) = rows.next().map_err(storage_error)? {
                    let source: String = row.get(0).map_err(storage_error)?;
                    let data: String = row.get(1).map_err(storage_error)?;
                    if wake_event_matches_filter(filter, &source, &data) {
                        matched = true;
                        break;
                    }
                }
                matched
            }
        };
        if input { return Ok(true); }
        conn.prepare_cached("SELECT EXISTS(SELECT 1 FROM session_events WHERE session_id=?1 AND seq>?2
                AND (event_type='runtime_error' OR (event_type='tool_result'
                    AND json_extract(data,'$.source')='subject_intent_receipt' AND json_extract(data,'$.is_error')=1)))")
            .and_then(|mut stmt| stmt.query_row(
                params![branch.0.to_string(), i64::try_from(after_seq).unwrap_or(i64::MAX)], |row| row.get(0)))
            .map_err(storage_error)
    }

    /// How much input is waiting for the subject, per source, under exactly
    /// the eligibility the step selector uses (dispositions on this lineage,
    /// filters, withdrawals, review times and attention pauses). A step only
    /// sees a bounded page of it; the subject has a right to know how much is
    /// left and how long the oldest has waited.
    pub fn pending_inbox_summary(
        &self,
        agent_id: EntityId,
    ) -> Result<Vec<PendingSourceSummary>, ShenkoError> {
        // The timer can ask while the subject is paused, before any selector
        // call. Evaluate newly installed rules here too, through the same
        // durable entry point, so the reading cannot count input that the
        // next page would already quarantine.
        self.apply_message_filters(agent_id)?;
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare_cached(&format!(
                "{PENDING_INBOX_ELIGIBLE}
            SELECT e.source, e.priority, i.kind, i.created_at,
                   CASE WHEN e.priority<=1 AND i.kind='message'
                        THEN json_extract(i.data, '$.payload.reply_target.shape') END,
                   CASE WHEN e.priority<=1 AND i.kind='message'
                        THEN json_extract(i.data, '$.payload.account') END,
                   CASE WHEN e.priority<=1 AND i.kind='message'
                        THEN json_extract(i.data, '$.payload.content.mentions') END,
                   CASE WHEN e.priority<=1 AND i.kind='message'
                        THEN json_extract(i.data, '$.payload.content.segments') END
            FROM eligible e JOIN inbox_events i ON i.rowid=e.queued
            ORDER BY e.source"
            ))
            .map_err(storage_error)?;
        let mut per_source = std::collections::BTreeMap::<String, PendingSourceSummary>::new();
        let rows = stmt
            .query_map(
                params![agent_id.to_string(), chrono::Utc::now().to_rfc3339(), "[]"],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, Option<String>>(7)?,
                    ))
                },
            )
            .map_err(storage_error)?;
        for row in rows {
            let (source, priority, kind, created_at, shape, account, mentions_json, segments_json) =
                row.map_err(storage_error)?;
            let entry = per_source
                .entry(source.clone())
                .or_insert_with(|| PendingSourceSummary {
                    source,
                    fresh: 0,
                    direct_or_mentioned: 0,
                    group_unmentioned: 0,
                    group_mention_unknown: 0,
                    returning: 0,
                    oldest_created_at: created_at.clone(),
                });
            if created_at < entry.oldest_created_at {
                entry.oldest_created_at = created_at;
            }
            if priority <= 1 {
                entry.fresh += 1;
                match classify_fresh_mention(&kind, shape.as_deref(), account.as_deref(), mentions_json.as_deref(), segments_json.as_deref()) {
                    FreshMentionBucket::DirectOrMentioned => entry.direct_or_mentioned += 1,
                    FreshMentionBucket::GroupUnmentioned => entry.group_unmentioned += 1,
                    FreshMentionBucket::GroupMentionUnknown => entry.group_mention_unknown += 1,
                }
            } else {
                entry.returning += 1;
            }
        }
        Ok(per_source.into_values().collect())
    }
}

enum FreshMentionBucket {
    DirectOrMentioned,
    GroupUnmentioned,
    GroupMentionUnknown,
}

fn classify_fresh_mention(
    kind: &str,
    shape: Option<&str>,
    account: Option<&str>,
    mentions_json: Option<&str>,
    segments_json: Option<&str>,
) -> FreshMentionBucket {
    if kind != "message" || shape != Some("group") {
        return FreshMentionBucket::DirectOrMentioned;
    }
    let segment_mentions_you = segments_json
        .and_then(|raw| serde_json::from_str::<Vec<serde_json::Value>>(raw).ok())
        .is_some_and(|segments| {
            segments.iter().any(|seg| {
                seg.get("kind").and_then(serde_json::Value::as_str) == Some("mention")
                    && seg.get("is_you").and_then(serde_json::Value::as_bool) == Some(true)
            })
        });
    if segment_mentions_you {
        return FreshMentionBucket::DirectOrMentioned;
    }
    let mentions: Vec<String> = mentions_json
        .and_then(|raw| serde_json::from_str::<Vec<String>>(raw).ok())
        .unwrap_or_default();
    if mentions.is_empty() {
        return FreshMentionBucket::GroupUnmentioned;
    }
    if mentions.iter().any(|id| id == "all") {
        return FreshMentionBucket::DirectOrMentioned;
    }
    // Only user-ID-scoped account namespaces can prove whether a non-empty mention list
    // targets the bot; app-scoped accounts such as `feishu:<app_id>` use separate user
    // open_ids in mentions, so keep them in `GroupMentionUnknown` rather than asserting
    // either direct mention or unmentioned.
    let resolved_bot_id = account.and_then(|acct| {
        acct.strip_prefix("qq:")
            .or_else(|| acct.strip_prefix("qq_official:"))
            .or_else(|| acct.strip_prefix("napcat:"))
            .map(str::trim)
            .filter(|id| !id.is_empty())
    });
    let Some(own_id) = resolved_bot_id else {
        return FreshMentionBucket::GroupMentionUnknown;
    };
    if mentions
        .iter()
        .any(|id| id == own_id || account.is_some_and(|acct| id == acct))
    {
        FreshMentionBucket::DirectOrMentioned
    } else {
        FreshMentionBucket::GroupUnmentioned
    }
}

impl Store {

    /// Stage the real input facts of one planned subject step.
    ///
    /// The scope of the raw session is the branch, not a guessed global agent
    /// session. The store assigns the monotonic seq, attaches the stable
    /// step/input ownership and creates the immutable raw session parent once.
    ///
    /// The returned records are ALL input records already staged for this
    /// same planned step, in seq order. Calling it with an empty `inputs`
    /// list therefore recovers the inputs of a step after a crash or a lost
    /// inbox delivery, without losing, duplicating or acknowledging them.
    ///
    /// Staging is a durable input fact BEFORE projection and the final S0
    /// seal, not an S1 acknowledgement: the head must be the live one and the
    /// step must still be the registered planned step, so no input can be
    /// inserted into a step whose seal is already fixed.
    /// A pre-staging browser withdrawal is checked in that same Immediate
    /// transaction. Excluded inputs create no raw input or disposition; their
    /// admission and withdrawal remain the only facts. The returned records,
    /// rather than the caller's volatile batch, own the input plan membership.
    pub fn stage_subject_inputs(
        &self,
        expected_head: &SubjectBranchHead,
        step: &SubjectStep,
        inputs: &[SubjectHistoryInput],
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        self.ledger.with_mutation(
            || self.try_stage_subject_inputs(expected_head, step, inputs),
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    fn try_stage_subject_inputs(
        &self,
        expected_head: &SubjectBranchHead,
        step: &SubjectStep,
        inputs: &[SubjectHistoryInput],
    ) -> Result<Vec<StoredSessionEvent>, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        let head = checked_head(&tx, expected_head)?;
        validate_step_binding(&head, step)?;
        let registered = read_step(&tx, &head.branch_id, step.step_id)?
            .ok_or_else(|| ShenkoError::not_found("registered subject step"))?;
        validate_step_binding(&head, &registered)?;
        if registered.state != SubjectStepState::Planned {
            return Err(ShenkoError::conflict(
                "subject step is not planned; its inputs are already sealed",
            ));
        }
        if registered.record_revision != step.record_revision {
            return Err(ShenkoError::conflict("stale subject step revision"));
        }
        if inputs.is_empty() {
            return staged_inputs(&tx, registered.step_id);
        }
        let session_id = EntityId(head.branch_id.0);
        ensure_raw_session(
            &tx,
            session_id,
            head.agent_id,
            &raw_session_data(head.agent_id, &head.branch_id),
        )?;
        let commit_seq = self.ledger.allocate_seq(&tx)?;
        let mut written = 0i64;
        for input in inputs {
            if stage_input(&tx, session_id, head.agent_id, &registered, input, commit_seq.0)? {
                written += 1;
            }
        }
        let staged = staged_inputs(&tx, registered.step_id)?;
        self.record_subject_commit(
            &tx,
            CommitRef::new(self.ledger.ledger_id(), commit_seq),
            written,
        )?;
        tx.commit().map_err(storage_error)?;
        Ok(staged)
    }

    /// Append one raw fact to the branch's raw session in its own
    /// transaction.
    ///
    /// `fact_id` is the identity of the fact: it must come from the actual
    /// receipt or evidence the fact describes, never from a fresh random id
    /// per call. The same id with the same complete facts is a no-op that
    /// returns the stored row, the same id with changed facts is a conflict,
    /// and two independent facts with equal text stay two rows.
    ///
    /// The store assigns the next monotonic seq and applies the same replay
    /// and conflict rules as every other raw write. The subject loop reuses
    /// it after integration to record a real tool result; a fact without a
    /// real operation record stays `unknown` for the reader, never success.
    pub fn append_subject_raw_fact(
        &self,
        expected_head: &SubjectBranchHead,
        fact_id: EntityId,
        event_type: &str,
        data: &serde_json::Value,
    ) -> Result<StoredSessionEvent, ShenkoError> {
        self.ledger.with_mutation(
            || self.try_append_subject_raw_fact(expected_head, fact_id, event_type, data, false),
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// Root a completed update build in the current owner's history. A local
    /// durable pause permits observations while subject execution is stopped.
    pub fn append_update_build_observation(
        &self,
        expected_head: &SubjectBranchHead,
        build_id: EntityId,
        receipt: &ObjectRef,
    ) -> Result<StoredSessionEvent, ShenkoError> {
        let publication = crate::StorePublication::acquire(self.cas.base().to_owned()).map_err(storage_error)?;
        self.append_update_build_observation_under(expected_head, build_id, receipt, &publication, None)
    }

    pub fn append_update_build_observation_under(&self, expected_head: &SubjectBranchHead,
        build_id: EntityId, receipt: &ObjectRef, publication: &crate::StorePublication,
        permit: Option<&shenko_types::installation::InstallationPermit>) -> Result<StoredSessionEvent, ShenkoError> {
        let custody = publication.retain_cas(&self.cas).map_err(storage_error)?;
        let data = serde_json::json!({
            "schema_version": 1,
            "build_id": build_id,
            "build_receipt_ref": receipt,
            "native_operation_settled": false,
        });
        self.ledger.with_owned_installation_mutation(custody.as_ref(), permit, true,
            || self.try_append_subject_raw_fact(expected_head, build_id, "update_build_observation", &data, true),
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    fn try_append_subject_raw_fact(
        &self,
        expected_head: &SubjectBranchHead,
        fact_id: EntityId,
        event_type: &str,
        data: &serde_json::Value,
        allow_paused: bool,
    ) -> Result<StoredSessionEvent, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        let head = if allow_paused && expected_head.mode == SubjectMode::Paused {
            let head = checked_head_mode(&tx, expected_head, false)?;
            crate::runtime_boundary::validate_paused_head(&tx, &head)?;
            head
        } else {
            checked_head(&tx, expected_head)?
        };
        let session_id = EntityId(head.branch_id.0);
        ensure_raw_session(
            &tx,
            session_id,
            head.agent_id,
            &raw_session_data(head.agent_id, &head.branch_id),
        )?;
        let (fact, written) = append_identified_fact(
            &tx, session_id, self.next_free_session_seq(&tx, session_id)?, fact_id, event_type, serde_json::to_string(data)?,
        )?;
        let commit_seq = self.ledger.allocate_seq(&tx)?;
        self.record_subject_commit(&tx, CommitRef::new(self.ledger.ledger_id(), commit_seq), i64::from(written))?;
        tx.commit().map_err(storage_error)?;
        Ok(fact)
    }

    /// Commit one runtime-error fact to the agent's current raw session —
    /// The session is resolved inside the write transaction from
    /// the durable head row, so a caller holding a stale head or running on a
    /// broken path still appends to the same committed history the subject
    /// reads. The entry is bounded and credential-looking spans are redacted
    /// before they become durable.
    ///
    /// The journal write is its own transaction and never joins the failing
    /// operation's fate. `journal_runtime_error` additionally refuses to
    /// propagate a journal failure: it increments `error_journal_dropped`,
    /// which later committed entries surface to readers.
    pub fn record_runtime_error(
        &self,
        agent_id: EntityId,
        context: RuntimeErrorContext,
    ) -> Result<StoredSessionEvent, ShenkoError> {
        let publication = crate::StorePublication::acquire(self.cas.base().to_owned()).map_err(storage_error)?;
        self.record_runtime_error_under(agent_id, context, &publication, None)
    }

    pub fn record_runtime_error_under(&self, agent_id: EntityId, context: RuntimeErrorContext,
        publication: &crate::StorePublication,
        permit: Option<&shenko_types::installation::InstallationPermit>) -> Result<StoredSessionEvent, ShenkoError> {
        let custody = publication.retain_cas(&self.cas).map_err(storage_error)?;
        self.ledger.with_owned_installation_mutation(custody.as_ref(), permit, true,
            || self.try_record_runtime_error(agent_id, &context),
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    /// Fail-soft entry point for error paths: a journal failure is counted
    /// and traced, never propagated into the error path that produced it.
    pub fn journal_runtime_error(&self, agent_id: EntityId, context: RuntimeErrorContext) {
        if let Err(error) = self.record_runtime_error(agent_id, context) {
            let dropped =
                self.error_journal_dropped.fetch_add(1, Ordering::Relaxed) + 1;
            tracing::warn!(
                %agent_id, dropped, %error,
                "runtime error journal write failed; counting instead of propagating"
            );
        }
    }

    fn try_record_runtime_error(
        &self,
        agent_id: EntityId,
        context: &RuntimeErrorContext,
    ) -> Result<StoredSessionEvent, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        // The durable head row owns the current raw session. A caller's
        // in-memory head can be stale exactly when the journal must write;
        // the raw session of the recorded branch is the correct scope even
        // after the head advanced.
        let branch: Option<String> = tx
            .query_row(
                "SELECT branch_id FROM subject_branch_heads WHERE agent_id=?1",
                [agent_id.to_string()],
                |r| r.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        let branch = branch.ok_or_else(|| {
            ShenkoError::not_found(format!("no subject branch for agent {agent_id}"))
        })?;
        let branch_id = BranchId(
            branch
                .parse::<EntityId>()
                .map_err(|e| ShenkoError::storage(format!("bad branch id {branch}: {e}")))?
                .0,
        );
        let session_id = EntityId(branch_id.0);
        ensure_raw_session(
            &tx,
            session_id,
            agent_id,
            &raw_session_data(agent_id, &branch_id),
        )?;
        let (message, message_truncated) = journal_message(&context.message);
        let error_digest = format!("blake3:{}", blake3::hash(context.message.as_bytes()).to_hex());
        let extra = journal_extra(&context.extra);
        let data = serde_json::json!({
            "v": 1,
            "kind": bound_chars(&redact_journal_text(&context.kind), 128).0,
            "source_module": bound_chars(&redact_journal_text(&context.source_module), 256).0,
            "message": message,
            "message_truncated": message_truncated,
            "step_no": context.step_no,
            "task_id": context.task_id,
            "error_digest": error_digest,
            "occurred_at": chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            "journal_dropped_total": self.error_journal_dropped.load(Ordering::Relaxed),
            "extra": extra,
        });
        let fact = append_fact(
            &tx,
            session_id,
            self.next_free_session_seq(&tx, session_id)?,
            RUNTIME_ERROR_EVENT_TYPE,
            serde_json::to_string(&data)?,
        )?;
        let commit_seq = self.ledger.allocate_seq(&tx)?;
        self.record_subject_commit(
            &tx,
            CommitRef::new(self.ledger.ledger_id(), commit_seq),
            1,
        )?;
        tx.commit().map_err(storage_error)?;
        Ok(fact)
    }

    /// 按分支和原请求查找观察记录，避免重启期间其他任务的诊断挤掉原始原因。
    pub fn broker_observation(&self, branch: &BranchId, request: EntityId) -> Result<Option<String>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        conn.query_row(
            "SELECT json_extract(data,'$.message') FROM session_events
             WHERE session_id=?1 AND event_type='runtime_error'
               AND json_extract(data,'$.kind')='inference_broker'
               AND json_extract(data,'$.extra.request_id')=?2
             ORDER BY seq DESC LIMIT 1",
            params![branch.0.to_string(), request.to_string()],
            |row| row.get(0),
        ).optional().map_err(storage_error)
    }

    /// 按请求限定的动作身份读取原始调用。阶段输入还必须能从本分支的固定历史前缀看到它。
    pub fn subject_native_call(&self, branch: EntityId, action: EntityId) -> Result<Option<serde_json::Value>, ShenkoError> {
        let id = EntityId::derived("shenko.native-call-fact.v1", action.0.as_bytes());
        self.branch_history_event(branch, id)?.map(|row| serde_json::from_str(&row.data).map_err(ShenkoError::from)).transpose()
    }

    /// O(1) per-action receipt lookup for an unanswered `CallStatus::Executed`
    /// native tool call on `branch`, bounded by `(call_seq, leaf_seq]`.
    ///
    /// Uses only primary-key / indexed lookups over `task_results`,
    /// `session_events`, `subject_raw_inputs`, `inbox_events`, `tasks`,
    /// `subject_branch_heads`, `subject_event_dispositions`, and
    /// `message_filter_events` without scanning full branch history.
    pub fn native_tool_receipt_status(
        &self,
        branch: EntityId,
        action_id: EntityId,
        call_seq: u64,
        leaf_seq: u64,
    ) -> Result<NativeToolReceiptLookup, ShenkoError> {
        let call_seq_i64 = i64::try_from(call_seq).unwrap_or(i64::MAX);
        let leaf_seq_i64 = i64::try_from(leaf_seq).unwrap_or(i64::MAX);
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction().map_err(storage_error)?;

        let task_result = crate::child::read_result_for_task(&tx, action_id).map_err(storage_error)?;
        let failed_reason = task_result.as_ref().and_then(|res| match &res.outcome {
            shenko_types::task::TaskOutcome::Failed { reason }
                if !reason.trim().is_empty()
                    && reason != crate::native_transition::LEGACY_NATIVE_FAILED_REASON =>
            {
                Some(reason.clone())
            }
            _ => None,
        });

        let find_visible_tool_result = |candidate_id: EntityId| -> Result<Option<u64>, ShenkoError> {
            let mut best: Option<u64> = None;
            let mut consider = |row: (String, i64, String)| -> Result<(), ShenkoError> {
                let (session_id_raw, seq, event_type) = row;
                if event_type != "tool_result" || seq <= call_seq_i64 || seq > leaf_seq_i64 {
                    return Ok(());
                }
                let Ok(session_id) = session_id_raw.parse::<EntityId>() else {
                    return Ok(());
                };
                let visible = crate::subject_branches::history_segments(&tx, branch, seq, seq)?
                    .iter()
                    .any(|(scope, _, _)| *scope == session_id);
                if visible && let Ok(seq_u64) = u64::try_from(seq) {
                    best = Some(best.map_or(seq_u64, |prev| prev.max(seq_u64)));
                }
                Ok(())
            };

            if let Some(row) = tx
                .query_row(
                    "SELECT session_id, seq, event_type FROM session_events WHERE event_id=?1",
                    [candidate_id.to_string()],
                    |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?)),
                )
                .optional()
                .map_err(storage_error)?
            {
                consider(row)?;
            }

            let mut stmt = tx
                .prepare_cached(
                    "SELECT raw_event_id FROM subject_raw_inputs
                     WHERE source_event_id=?1
                     ORDER BY seq DESC LIMIT 8",
                )
                .map_err(storage_error)?;
            let raw_ids = stmt
                .query_map([candidate_id.to_string()], |row| row.get::<_, String>(0))
                .map_err(storage_error)?
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(storage_error)?;
            drop(stmt);
            for raw_id in raw_ids {
                if let Some(row) = tx
                    .query_row(
                        "SELECT session_id, seq, event_type FROM session_events WHERE event_id=?1",
                        [&raw_id],
                        |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?)),
                    )
                    .optional()
                    .map_err(storage_error)?
                {
                    consider(row)?;
                }
            }
            Ok(best)
        };

        let mut delivered_seq: Option<u64> = None;
        if let Some(res) = &task_result
            && let Some(seq) = find_visible_tool_result(res.result_id)?
        {
            delivered_seq = Some(seq);
        }
        let decision_id = EntityId::derived("shenko.native-decision-result.v1", action_id.0.as_bytes());
        if let Some(seq) = find_visible_tool_result(decision_id)? {
            delivered_seq = Some(delivered_seq.map_or(seq, |prev| prev.max(seq)));
        }
        if let Some(result_seq) = delivered_seq {
            tx.commit().map_err(storage_error)?;
            return Ok(NativeToolReceiptLookup::DeliveredInHistory {
                result_seq,
                failed_reason,
            });
        }

        let Some(res) = task_result else {
            tx.commit().map_err(storage_error)?;
            return Ok(NativeToolReceiptLookup::SettledWithoutQueuedDelivery);
        };

        let inbox_row: Option<(String, String, String, i64)> = tx
            .query_row(
                "SELECT agent_id, kind, source, consumed FROM inbox_events WHERE event_id=?1",
                [res.result_id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()
            .map_err(storage_error)?;
        let Some((agent_raw, kind, source, consumed)) = inbox_row else {
            tx.commit().map_err(storage_error)?;
            return Ok(NativeToolReceiptLookup::SettledWithoutQueuedDelivery);
        };
        if kind != "task_result" || source != "native-child" {
            tx.commit().map_err(storage_error)?;
            return Ok(NativeToolReceiptLookup::SettledWithoutQueuedDelivery);
        }
        let Ok(agent_id) = agent_raw.parse::<EntityId>() else {
            tx.commit().map_err(storage_error)?;
            return Ok(NativeToolReceiptLookup::SettledWithoutQueuedDelivery);
        };
        let Ok(head) = crate::child::read_head(&tx, agent_id) else {
            tx.commit().map_err(storage_error)?;
            return Ok(NativeToolReceiptLookup::SettledWithoutQueuedDelivery);
        };
        if head.branch_id.0 != branch.0 {
            tx.commit().map_err(storage_error)?;
            return Ok(NativeToolReceiptLookup::SettledWithoutQueuedDelivery);
        }
        let Some(task) = crate::child::read_task(&tx, action_id).map_err(storage_error)? else {
            tx.commit().map_err(storage_error)?;
            return Ok(NativeToolReceiptLookup::SettledWithoutQueuedDelivery);
        };
        if task.agent_id != agent_id
            || !crate::child::task_in_current_branch(&tx, &task, &head).map_err(storage_error)?
        {
            tx.commit().map_err(storage_error)?;
            return Ok(NativeToolReceiptLookup::SettledWithoutQueuedDelivery);
        }
        let quarantined: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM message_filter_events
                 WHERE event_id=?1 AND agent_id=?2 AND state='quarantined' LIMIT 1",
                params![res.result_id.to_string(), agent_raw],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;
        if quarantined.is_some() {
            tx.commit().map_err(storage_error)?;
            return Ok(NativeToolReceiptLookup::SettledWithoutQueuedDelivery);
        }

        let disposition: Option<String> = tx
            .query_row(
                "WITH RECURSIVE lineage(branch_id, depth) AS (
                     SELECT ?1, 0
                     UNION ALL
                     SELECT f.parent_branch_id, l.depth + 1
                     FROM subject_branch_forks f
                     JOIN lineage l ON f.branch_id = l.branch_id
                     WHERE l.depth < (SELECT COUNT(*) FROM subject_branch_forks)
                 )
                 SELECT d.disposition
                 FROM subject_event_dispositions d
                 JOIN lineage l ON l.branch_id = d.branch_id
                 WHERE d.event_id = ?2
                 ORDER BY l.depth LIMIT 1",
                params![branch.to_string(), res.result_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(storage_error)?;

        let queued = match disposition.as_deref() {
            None => consumed == 0,
            Some(disp) => is_deliverable_deferred_disposition(disp),
        };
        tx.commit().map_err(storage_error)?;
        if queued {
            Ok(NativeToolReceiptLookup::QueuedOnBranch { failed_reason })
        } else {
            Ok(NativeToolReceiptLookup::SettledWithoutQueuedDelivery)
        }
    }

    /// Capture a real local-memory or publication receipt in its effect's
    /// transaction. Native-child T2 arrives through its durable inbox result.
    pub(crate) fn append_intent_result_fact(
        &self,
        tx: &Transaction<'_>,
        intent_id: EntityId,
        fact_id: EntityId,
        evidence: &serde_json::Value,
    ) -> Result<(), ShenkoError> {
        let (scope, agent): (String, String) = tx.query_row(
            "SELECT s.branch_id,i.agent_id FROM subject_intents i
             JOIN subject_steps s ON s.step_id=i.step_id WHERE i.intent_id=?1",
            params![intent_id.to_string()], |row| Ok((row.get(0)?, row.get(1)?)),
        ).map_err(storage_error)?;
        let scope: EntityId = scope.parse().map_err(|error| ShenkoError::storage(format!("bad raw scope: {error}")))?;
        let agent: EntityId = agent.parse().map_err(|error| ShenkoError::storage(format!("bad raw agent: {error}")))?;
        ensure_raw_session(tx, scope, agent, &raw_session_data(agent, &BranchId(scope.0)))?;
        let mut data = serde_json::json!({
            "v":1, "text":evidence.to_string(), "call_id":intent_id.to_string(),
            "intent_id":intent_id.to_string(), "source":"subject_intent_receipt",
            "evidence":evidence,
        });
        let id = EntityId::derived("shenko.native-call-fact.v1", intent_id.0.as_bytes());
        if let Some(row) = read_session_event(tx, id)? {
            let call: serde_json::Value = serde_json::from_str(&row.data)?;
            if row.session_id != scope || row.event_type != "tool_call" || call["intent_id"] != serde_json::json!(intent_id) {
                return Err(ShenkoError::conflict("receipt differs from its native call"));
            }
            for field in ["native_exchange", "call_id", "tool"] { data[field] = call[field].clone(); }
            data["is_error"] = serde_json::json!(match evidence["kind"].as_str() {
                Some("memory_receipt") => evidence["outcome"] != "committed",
                Some("publication_receipt") => evidence["outcome"] != "succeeded",
                _ => true,
            });
        }
        append_identified_fact(tx, scope, self.next_free_session_seq(tx, scope)?, fact_id, "tool_result", serde_json::to_string(&data)?)?;
        Ok(())
    }

    /// The exact sealed text of a recorded model result.
    fn sealed_model_text(&self, step: &SubjectStep) -> Result<String, ShenkoError> {
        let object = step
            .model_result_ref
            .as_ref()
            .ok_or_else(|| ShenkoError::conflict("missing recorded model result"))?;
        let bytes = self.cas.read_object(&object.digest)?;
        if object.locator.is_empty()
            || bytes.len() as u64 != object.bytes
            || shenko_types::object::Digest::blake3(&bytes) != object.digest
        {
            return Err(ShenkoError::ObjectClosureIncomplete { missing_count: 1 });
        }
        String::from_utf8(bytes).map_err(|e| ShenkoError::storage(e.to_string()))
    }

    /// Append the recorded model result of a step to the branch raw history.
    ///
    /// The sealed text and its provenance join the history in the SAME
    /// transaction as the ResultRecorded transition, so a result that the
    /// protocol later rejects is still recorded as what the model actually
    /// produced.
    pub(crate) fn append_model_result_fact(
        &self,
        tx: &Transaction<'_>,
        head: &SubjectBranchHead,
        step: &SubjectStep,
    ) -> Result<(), ShenkoError> {
        let session_id = EntityId(head.branch_id.0);
        ensure_raw_session(
            tx,
            session_id,
            head.agent_id,
            &raw_session_data(head.agent_id, &head.branch_id),
        )?;
        let text = self.sealed_model_text(step)?;
        let data = serde_json::json!({
            "v": 1,
            "text": text,
            "step_id": step.step_id.to_string(),
            "step_no": step.step_no,
            "request_id": step.active_request_id.map(|id| id.to_string()),
            "model_result_ref": step.model_result_ref,
            "model_outcome_ref": step.model_outcome_ref,
        });
        append_fact(
            tx,
            session_id,
            next_session_seq(tx, session_id)?,
            "assistant",
            serde_json::to_string(&data)?,
        )?;
        Ok(())
    }

    /// Append the canonical runtime rejection feedback at R0.
    ///
    /// The feedback joins the history in the SAME transaction as the
    /// retirement and the correction step, so rejected or incomplete output
    /// can never be mistaken for accepted work.
    pub(crate) fn append_rejection_fact(
        &self,
        tx: &Transaction<'_>,
        head: &SubjectBranchHead,
        retired: &SubjectStep,
        rejection: &ControlOutputRejection,
    ) -> Result<(), ShenkoError> {
        let session_id = EntityId(head.branch_id.0);
        ensure_raw_session(
            tx,
            session_id,
            head.agent_id,
            &raw_session_data(head.agent_id, &head.branch_id),
        )?;
        let data = serde_json::json!({
            "v": 1,
            "text": control_rejection_feedback(rejection),
            "step_id": retired.step_id.to_string(),
            "supersedes_step_id": rejection.supersedes_step_id.to_string(),
            "replacement_step_id": rejection.replacement_step_id.to_string(),
            "request_id": rejection.request_id.to_string(),
            "model_result_ref": rejection.model_result_ref,
            "model_outcome_ref": rejection.model_outcome_ref,
            "correction": rejection.correction,
            "rejection": {
                "code": rejection.error.code,
                "scope": rejection.error.scope,
                "retry": rejection.error.retry,
                "details": rejection.error.details,
            },
        });
        append_fact(
            tx,
            session_id,
            self.next_free_session_seq(tx, session_id)?,
            "user",
            serde_json::to_string(&data)?,
        )?;
        Ok(())
    }

    /// Append the raw tool call facts of the intents committed by one step.
    ///
    /// The calls are written in the SAME transaction as the committed intent
    /// rows, so a rolled back S1 leaves neither. The operation status is not
    /// part of the fact: without a real ledger/operation linkage the reader
    /// keeps the call `unknown`.
    pub(crate) fn append_committed_intent_facts(
        &self,
        tx: &Transaction<'_>,
        head: &SubjectBranchHead,
        step: &SubjectStep,
        decision: &StepDecision,
    ) -> Result<(), ShenkoError> {
        let session_id = EntityId(head.branch_id.0);
        ensure_raw_session(
            tx,
            session_id,
            head.agent_id,
            &raw_session_data(head.agent_id, &head.branch_id),
        )?;
        if decision.output.schema_version == 6 {
            use shenko_types::output::OutputAction;
            let request = step.active_request_id.ok_or_else(|| ShenkoError::conflict("missing provider request identity"))?;
            for control in &decision.output.controls {
                let call = control.tool_call.as_ref().ok_or_else(|| ShenkoError::conflict("missing native tool call"))?;
                let action = control.action_id;
                let key = serde_json::json!({"step_id":step.step_id, "request_id":request, "action_id":action});
                let mut row = serde_json::json!({"v":1,"source":"subject_step", "text":call.arguments,
                    "step_id":step.step_id, "intent_id":action, "call_id":call.id, "tool":call.name,
                    "args_ref":step.decision_ref.as_ref().map(|r| r.digest.to_string()), "native_exchange":key});
                let id = EntityId::derived("shenko.native-call-fact.v1", action.0.as_bytes());
                append_identified_fact(tx, session_id, next_session_seq(tx, session_id)?, id, "tool_call", serde_json::to_string(&row)?)?;
                let receipt = match &control.action {
                    OutputAction::Delegate { .. } | OutputAction::DelegateModel { .. } | OutputAction::Reply { .. }
                    | OutputAction::ChannelOp { .. } | OutputAction::Remember { .. } => continue,
                    OutputAction::ToolError { reason } => serde_json::json!({"status":"rejected", "reason":reason}),
                    OutputAction::Dispose { spec } => {
                        let targets = spec.target_event_ids();
                        let dispositions: Vec<_> = targets.iter()
                            .filter_map(|id| decision.event_dispositions.iter().find(|d| d.event_id == *id))
                            .collect();
                        let mut receipt = if targets.len() == 1 {
                            let disposition = dispositions.first().copied();
                            serde_json::json!({"commit":step.commit_ref, "disposition":disposition,
                                "review_at":disposition.and_then(|d| d.review_after)})
                        } else {
                            serde_json::json!({"commit":step.commit_ref, "disposed_count":dispositions.len(),
                                "dispositions":dispositions, "target_event_ids":targets})
                        };
                        if let Some(hint) = recent_reply_in_chat_hint_on(tx, head.agent_id, step.step_id, &targets)? {
                            receipt["recent_reply_in_chat"] = hint;
                        }
                        if spec.disposition == shenko_types::subject::Disposition::Ignored
                            && let Some(coverage) = batch_ignored_coverage_fact_on(tx, &targets)?
                        {
                            receipt["ignored_coverage"] = coverage;
                        }
                        receipt
                    }
                    OutputAction::SemanticWait { change, quiet } => {
                        let (state, reference): (String, Option<String>) = tx.query_row("SELECT state,result_ref FROM subject_intents WHERE intent_id=?1", [action.to_string()], |r| Ok((r.get(0)?, r.get(1)?))).map_err(storage_error)?;
                        let expired = reference
                            .as_deref()
                            .is_some_and(|r| r.starts_with("semantic-wait:expired:"));
                        let step_has_tool_error = decision
                            .output
                            .controls
                            .iter()
                            .any(|c| matches!(c.action, OutputAction::ToolError { .. }));
                        // Going on without choosing: an earlier round may have chosen quiet for this wait.
                        let goes_on = matches!(change, shenko_types::subject::SemanticWaitChange::Continue { .. }) && !*quiet;
                        let withheld_by_tool_error = step_has_tool_error && *quiet && !expired;
                        let effective_quiet = if withheld_by_tool_error {
                            Some(false)
                        } else {
                            (expired || !goes_on).then_some(*quiet && !expired)
                        };
                        let filter = match change {
                            shenko_types::subject::SemanticWaitChange::Start { wake_filter, .. }
                            | shenko_types::subject::SemanticWaitChange::Continue { wake_filter, .. }
                            | shenko_types::subject::SemanticWaitChange::Replace { wake_filter, .. } => wake_filter.as_ref(),
                            shenko_types::subject::SemanticWaitChange::End { .. } => None,
                        };
                        let mut body = serde_json::json!({
                            "status": state,
                            "receipt": reference.map(|s| serde_json::from_str(&s).unwrap_or(serde_json::Value::String(s))),
                            "quiet": effective_quiet,
                            "effective_wakeup_rule": if expired {
                                "该语义等待已到时限自然结束，本轮不再保持静默；如需继续等待可用 action=\"start\" 开启新的等待。".to_owned()
                            } else if withheld_by_tool_error {
                                "本轮存在被拒的工具调用（ToolError），运行时已暂缓进入长静默并优先唤醒下一轮以便核对补救（连续多次重复拒收时按有界退避防死循环）；原有语义等待截止时间不变。".to_owned()
                            } else if goes_on {
                                shenko_types::subject::CONTINUED_WAIT_NOTE.to_owned()
                            } else {
                                shenko_types::subject::wakeup_rule_note(*quiet, filter)
                            },
                        });
                        if withheld_by_tool_error {
                            body["quiet_withheld_by_tool_error"] = serde_json::json!(true);
                        }
                        body
                    }
                    OutputAction::Reconcile { spec } => {
                        if let Some(ack) = decision
                            .unknown_acknowledgements
                            .iter()
                            .find(|ack| ack.acknowledgement_id == action)
                        {
                            serde_json::json!({
                                "status": "acknowledged_unknown",
                                "commit": step.commit_ref,
                                "decision_ref": step.decision_ref,
                                "case_id": ack.case_id,
                                "acknowledgement_id": ack.acknowledgement_id,
                            })
                        } else {
                            let current_state: Option<String> = tx
                                .query_row(
                                    "SELECT state FROM reconciliation_cases WHERE case_id=?1 AND agent_id=?2",
                                    params![spec.case_id.to_string(), head.agent_id.to_string()],
                                    |r| r.get(0),
                                )
                                .optional()
                                .map_err(storage_error)?;
                            serde_json::json!({
                                "status": "already_decided",
                                "commit": step.commit_ref,
                                "decision_ref": step.decision_ref,
                                "case_id": spec.case_id,
                                "current_state": current_state,
                                "reason": "reconciliation case was already decided before S1 commit; authoritative case state stands",
                            })
                        }
                    }
                    OutputAction::Identity { change } => {
                        let data: String = tx.query_row("SELECT data FROM subject_identity_receipts WHERE step_id=?1", [step.step_id.to_string()], |r| r.get(0)).map_err(storage_error)?;
                        let mut receipt: serde_json::Value = serde_json::from_str(&data)?;
                        let current = crate::identity::read_latest(tx, head.agent_id)?;
                        let applied = receipt.pointer("/outcome/kind").and_then(|v| v.as_str()) == Some("applied");
                        if let Some(obj) = receipt.as_object_mut() {
                            obj.insert("op".into(), serde_json::json!("update"));
                            obj.insert(
                                "changed_fields".into(),
                                serde_json::json!(if applied { vec![change.field_name()] } else { Vec::<&str>::new() }),
                            );
                            if let Some(profile) = &current {
                                obj.insert("revision".into(), serde_json::json!(profile.revision));
                                obj.insert("current".into(), identity_snapshot_json(profile));
                            }
                        }
                        receipt
                    }
                    OutputAction::IdentityInspect { include_history, limit } => {
                        let current = crate::identity::read_latest(tx, head.agent_id)?;
                        let mut payload = serde_json::json!({
                            "status": "ok",
                            "op": if *include_history { "history" } else { "inspect" },
                            "revision": current.as_ref().map(|p| p.revision),
                            "changed_fields": [],
                            "current": current.as_ref().map(identity_snapshot_json),
                        });
                        if *include_history {
                            let all = crate::identity::read_history(tx, head.agent_id)?;
                            let total = all.len();
                            let cap = limit.unwrap_or(10).clamp(1, 50);
                            let slice = if total > cap { &all[total - cap..] } else { &all[..] };
                            payload["total_revisions"] = serde_json::json!(total);
                            payload["history"] = serde_json::Value::Array(
                                slice.iter().map(identity_snapshot_json).collect(),
                            );
                        }
                        payload
                    }
                    OutputAction::IdentityRestore { target_revision } => {
                        let data: String = tx.query_row("SELECT data FROM subject_identity_receipts WHERE step_id=?1", [step.step_id.to_string()], |r| r.get(0)).map_err(storage_error)?;
                        let mut receipt: serde_json::Value = serde_json::from_str(&data)?;
                        let current = crate::identity::read_latest(tx, head.agent_id)?;
                        let applied = receipt.pointer("/outcome/kind").and_then(|v| v.as_str()) == Some("applied");
                        let changed_fields = if applied {
                            if let Some(latest) = &current {
                                let prev = latest.revision.checked_sub(1).and_then(|rev| {
                                    crate::identity::read_revision(tx, head.agent_id, rev).ok().flatten()
                                });
                                diff_identity_fields(prev.as_ref(), latest)
                            } else {
                                Vec::new()
                            }
                        } else {
                            Vec::new()
                        };
                        if let Some(obj) = receipt.as_object_mut() {
                            obj.insert("op".into(), serde_json::json!("restore"));
                            obj.insert("target_revision".into(), serde_json::json!(target_revision));
                            obj.insert("changed_fields".into(), serde_json::json!(changed_fields));
                            if let Some(profile) = &current {
                                obj.insert("revision".into(), serde_json::json!(profile.revision));
                                obj.insert("current".into(), identity_snapshot_json(profile));
                            }
                        }
                        receipt
                    }
                    OutputAction::ObligationTerminal { .. }
                    | OutputAction::Dialogue { .. } | OutputAction::Policy { .. } | OutputAction::Participation { .. } => {
                        let (state, reference): (String, Option<String>) = tx.query_row("SELECT state,result_ref FROM subject_intents WHERE intent_id=?1", [action.to_string()], |r| Ok((r.get(0)?, r.get(1)?))).map_err(storage_error)?;
                        serde_json::json!({"status":state,"receipt":reference.map(|s| serde_json::from_str(&s).unwrap_or(serde_json::Value::String(s)))})
                    }
                    _ => serde_json::json!({"status":"decision_committed", "commit":step.commit_ref, "decision_ref":step.decision_ref, "action":control.action}),
                };
                row["text"] = receipt.to_string().into();
                row["evidence"] = receipt;
                let failed = matches!(control.action, OutputAction::ToolError { .. })
                    || matches!(row["evidence"]["status"].as_str(), Some("blocked" | "unknown" | "undelivered"))
                    || row.pointer("/evidence/outcome/kind").is_some_and(|v| v == "conflict")
                    || row.pointer("/evidence/receipt/outcome/outcome").is_some_and(|v| v == "rejected");
                row["is_error"] = failed.into();
                let id = EntityId::derived("shenko.native-decision-result.v1", action.0.as_bytes());
                append_identified_fact(tx, session_id, next_session_seq(tx, session_id)?, id, "tool_result", serde_json::to_string(&row)?)?;
            }
            return Ok(());
        }
        // The sealed decision carries the arguments of every committed intent.
        let args_ref = step
            .decision_ref
            .as_ref()
            .map(|object| object.digest.to_string())
            .ok_or_else(|| ShenkoError::conflict("committed intent decision missing"))?;
        let append = |kind: &str, intent_id: EntityId, text: &str| -> Result<(), ShenkoError> {
            let data = serde_json::json!({
                "v": 1,
                "text": text,
                "call_id": intent_id.to_string(),
                "tool": kind,
                "args_ref": args_ref,
                "intent_id": intent_id.to_string(),
                "intent_kind": kind,
                "source": "subject_step",
                "step_id": step.step_id.to_string(),
            });
            append_fact(
                tx,
                session_id,
                next_session_seq(tx, session_id)?,
                "tool_call",
                serde_json::to_string(&data)?,
            )?;
            Ok(())
        };
        for intent in &decision.delegated_task_intents {
            append("delegation", intent.intent_id, &intent.goal)?;
        }
        for intent in &decision.memory_intents {
            let kind = match intent.kind {
                MemoryIntentKind::Save => "save",
                MemoryIntentKind::Correct => "correct",
                MemoryIntentKind::Forget => "forget",
                MemoryIntentKind::Recall => "recall",
            };
            append("memory", intent.intent_id, &format!("memory {kind} intent"))?;
        }
        for intent in &decision.publication_intents {
            append("publication", intent.intent_id, &intent.content)?;
        }
        // Semantic wait is a subject policy decision, not a tool call. Its
        // original control is already in the recorded assistant result; S1
        // stores the outcome in the typed wait receipt and intent rows.
        Ok(())
    }
}

/// Whether one pending inbox original wakes a quiet subject under its chosen
/// `wake_filter`. Missing or unclassifiable metadata conservatively falls back
/// to the original rule (wakes), never to sleeping through an unknown event.
pub(crate) fn wake_event_matches_filter(
    filter: &shenko_types::subject::WakeFilter,
    source: &str,
    data_json: &str,
) -> bool {
    if !filter.sources.is_empty() && !filter.sources.iter().any(|s| s == source) {
        return false;
    }
    let data: serde_json::Value = match serde_json::from_str(data_json) {
        Ok(value) => value,
        Err(_) => return true,
    };
    let payload = &data["payload"];
    let chat_id = payload
        .pointer("/reply_target/id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    if let Some(cid) = chat_id {
        if filter.exclude_chat_ids.iter().any(|excluded| excluded == cid) {
            return false;
        }
        if !filter.include_chat_ids.is_empty() && !filter.include_chat_ids.iter().any(|inc| inc == cid) {
            return false;
        }
    }
    if !filter.mentions_only {
        return true;
    }
    if source == shenko_types::inbox::WEB_INPUT_SOURCE {
        return true;
    }
    let shape = payload.pointer("/reply_target/shape").and_then(|v| v.as_str());
    let target_kind = payload.pointer("/reply_target/kind").and_then(|v| v.as_str());
    if shape == Some("one_to_one") || target_kind == Some("private") {
        return true;
    }
    if shape == Some("group") || target_kind == Some("group") {
        let account = payload.get("account").and_then(|v| v.as_str()).unwrap_or("");
        let bot_id = account.rsplit_once(':').map(|(_, id)| id).unwrap_or(account);
        return match payload.pointer("/content/mentions") {
            Some(serde_json::Value::Array(mentions)) => mentions
                .iter()
                .filter_map(|m| m.as_str())
                .any(|m| m == "all" || (!bot_id.is_empty() && m == bot_id)),
            _ => false,
        };
    }
    true
}

/// Non-blocking fact for a `dispose` receipt: a recent prior reply to the same
/// conversation within 10 minutes after which no new non-own inbound arrived.
/// It never rejects or rewrites a reply; it is purely advisory text in the
/// tool result the subject reads.
pub(crate) fn recent_reply_in_chat_hint_on(
    tx: &Transaction<'_>,
    agent_id: EntityId,
    current_step_id: EntityId,
    target_event_ids: &[EntityId],
) -> Result<Option<serde_json::Value>, ShenkoError> {
    let mut chats = Vec::new();
    for event_id in target_event_ids {
        let row: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT json_extract(data,'$.payload.reply_target.kind'), json_extract(data,'$.payload.reply_target.id')
                 FROM inbox_events WHERE event_id=?1",
                params![event_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(storage_error)?;
        if let Some((Some(kind), Some(chat_id))) = row
            && !chat_id.is_empty()
            && !chats.iter().any(|(k, c)| k == &kind && c == &chat_id)
        {
            chats.push((kind, chat_id));
        }
    }
    for (kind, chat_id) in chats {
        // This runs while a step commits. Every range is one of time, so that
        // it does not read a subject's whole past.
        let found: Option<(String, i64, bool)> = tx
            .prepare_cached(
                "SELECT si.payload,
                        MAX(0, CAST((julianday('now') - julianday(s.created_at)) * 1440 AS INTEGER)),
                        EXISTS(SELECT 1 FROM inbox_events i INDEXED BY inbox_conversation_time
                            WHERE i.agent_id=?1 AND CASE WHEN json_valid(i.data) THEN json_type(i.data,'$.payload.reply_target') END='object'
                            AND json_extract(i.data,'$.payload.reply_target.id')=?2
                            AND COALESCE(json_extract(i.data,'$.payload.actor.own_account'),0) != 1
                            AND julianday(i.created_at) > julianday(s.created_at))
                 FROM subject_steps s INDEXED BY subject_steps_started
                 CROSS JOIN subject_intents si INDEXED BY subject_intents_replies ON s.step_id=si.step_id
                 WHERE si.agent_id=?1 AND si.kind='publication'
                   AND json_extract(si.payload,'$.target.id')=?2
                   AND json_extract(si.payload,'$.target.kind')=?3
                   AND si.step_id<>?4
                   AND julianday(s.created_at) >= julianday('now','-10 minutes')
                 ORDER BY si.created_seq DESC LIMIT 1",
            )
            .map_err(storage_error)?
            .query_row(params![agent_id.to_string(), chat_id, kind, current_step_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .optional()
            .map_err(storage_error)?;
        if let Some((payload, minutes_ago, has_newer_inbound)) = found
            && !has_newer_inbound
        {
            let content = serde_json::from_str::<serde_json::Value>(&payload)
                .ok()
                .and_then(|v| v.get("content").and_then(|c| c.as_str()).map(str::to_owned))
                .unwrap_or_default();
            let preview: String = content.chars().take(80).collect();
            return Ok(Some(serde_json::json!({
                "chat_id": chat_id,
                "minutes_ago": minutes_ago,
                "preview": preview,
                "note": "你在 10 分钟内刚在同一个会话回过话，这期间对方没发新消息；这里只是顺手提个醒，不会拦着你，要不要再补一句由你决定。",
            })));
        }
    }
    Ok(None)
}

/// Non-blocking objective composition fact for a batch `dispose(ignored)`
/// receipt. Reports when one batch `ignored` covers direct/console events,
/// platform-structured `@self` group mentions, or spans multiple conversations.
/// Never rejects, blocks, or alters the committed disposition.
pub(crate) fn batch_ignored_coverage_fact_on(
    tx: &Transaction<'_>,
    target_event_ids: &[EntityId],
) -> Result<Option<serde_json::Value>, ShenkoError> {
    if target_event_ids.len() <= 1 {
        return Ok(None);
    }
    let mut direct_events = Vec::new();
    let mut group_mention_self_events = Vec::new();
    let mut group_other_count = 0usize;
    let mut other_count = 0usize;
    let mut conversations: Vec<String> = Vec::new();

    for event_id in target_event_ids {
        let row: Option<(String, String, String)> = tx
            .query_row(
                "SELECT kind, source, data FROM inbox_events WHERE event_id=?1",
                params![event_id.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(storage_error)?;
        let Some((kind, source, data_json)) = row else {
            continue;
        };
        let payload = serde_json::from_str::<serde_json::Value>(&data_json)
            .ok()
            .and_then(|v| v.get("payload").cloned())
            .unwrap_or(serde_json::Value::Null);
        let category = shenko_types::inbox::classify_inbox_event_parts(&source, &kind, &payload);
        let label = category.label().to_owned();
        if !conversations.iter().any(|existing| existing == &label) {
            conversations.push(label.clone());
        }
        let short_id = shenko_types::output::minimal_event_id_prefix(*event_id, target_event_ids);
        match category {
            shenko_types::inbox::InboxEventCategory::Direct { .. } => {
                direct_events.push(serde_json::json!({
                    "event_id": event_id,
                    "short_id": short_id,
                    "label": label,
                }));
            }
            shenko_types::inbox::InboxEventCategory::GroupMentionSelf { .. } => {
                group_mention_self_events.push(serde_json::json!({
                    "event_id": event_id,
                    "short_id": short_id,
                    "label": label,
                }));
            }
            shenko_types::inbox::InboxEventCategory::GroupOther { .. } => {
                group_other_count += 1;
            }
            shenko_types::inbox::InboxEventCategory::Other { .. } => {
                other_count += 1;
            }
        }
    }

    let direct_count = direct_events.len();
    let group_mention_self_count = group_mention_self_events.len();
    if direct_count == 0 && group_mention_self_count == 0 && conversations.len() <= 1 {
        return Ok(None);
    }

    let format_refs = |items: &[serde_json::Value]| -> String {
        items
            .iter()
            .filter_map(|item| {
                let label = item.get("label")?.as_str()?;
                let short_id = item.get("short_id")?.as_str()?;
                Some(format!("{label}:{short_id}"))
            })
            .collect::<Vec<_>>()
            .join("、")
    };

    let mut highlights = Vec::new();
    if direct_count > 0 {
        highlights.push(format!(
            "{direct_count} 条直聊/操作台消息（{}）",
            format_refs(&direct_events)
        ));
    }
    if group_mention_self_count > 0 {
        highlights.push(format!(
            "{group_mention_self_count} 条平台明确 @你的群聊消息（{}）",
            format_refs(&group_mention_self_events)
        ));
    }
    let note = if !highlights.is_empty() {
        format!(
            "本次批量 ignored 包含{}；此为客观构成事实，未拦截本次 dispose，如原意并非忽略仍可直接回应或跟进。",
            highlights.join("、")
        )
    } else {
        format!(
            "本次批量 ignored 跨越 {} 个会话（{}），不含直聊或平台明确 @你的消息。",
            conversations.len(),
            conversations.join("、")
        )
    };

    Ok(Some(serde_json::json!({
        "total": target_event_ids.len(),
        "direct_count": direct_count,
        "group_mention_self_count": group_mention_self_count,
        "group_other_count": group_other_count,
        "other_count": other_count,
        "direct_events": direct_events,
        "group_mention_self_events": group_mention_self_events,
        "conversations": conversations,
        "note": note,
    })))
}

fn identity_snapshot_json(profile: &shenko_types::identity::IdentityProfile) -> serde_json::Value {
    serde_json::json!({
        "revision": profile.revision,
        "name": profile.display_name,
        "display_name": profile.display_name,
        "naming": profile.naming,
        "soul": profile.soul,
        "personality": profile.personality,
        "source": profile.source,
        "created_at": profile.created_at,
        "provenance": profile.provenance,
    })
}

fn diff_identity_fields(
    previous: Option<&shenko_types::identity::IdentityProfile>,
    current: &shenko_types::identity::IdentityProfile,
) -> Vec<&'static str> {
    let mut changed = Vec::new();
    let Some(prev) = previous else {
        if current.display_name.is_some() {
            changed.push("name");
        }
        if current.soul.is_some() {
            changed.push("soul");
        }
        if current.personality.is_some() {
            changed.push("personality");
        }
        return changed;
    };
    if prev.display_name != current.display_name || prev.naming != current.naming {
        changed.push("name");
    }
    if prev.soul != current.soul {
        changed.push("soul");
    }
    if prev.personality != current.personality {
        changed.push("personality");
    }
    changed
}

#[cfg(test)]
mod pending_page_plan {
    /// The pending page seeks its candidates: consumed history and settled
    /// dispositions are never scanned to find the few live inputs.
    #[test]
    fn pending_page_seeks_only_live_candidates() {
        let dir = std::env::temp_dir().join(format!("shenko-pending-plan-{}", shenko_types::ids::EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        drop(crate::Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap());
        let conn = rusqlite::Connection::open(dir.join("shenko.db")).unwrap();
        let mut stmt = conn
            .prepare(&format!("EXPLAIN QUERY PLAN {}{} SELECT * FROM page", super::PENDING_INBOX_ELIGIBLE, super::PENDING_INBOX_PAGE_SUFFIX))
            .unwrap();
        let plan = stmt
            .query_map(rusqlite::params!["a", "2026-01-01T00:00:00Z", "[]", 8], |row| row.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        let scans: Vec<_> = plan.iter()
            .filter(|line| line.starts_with("SCAN") && (line.contains(" i") || line.contains(" d"))
                && !line.contains("idx_subject_event_dispositions_deferred"))
            .collect();
        assert!(scans.is_empty(), "pending page scans history: {plan:#?}");
        // The inbox is only ever reached by its selectable rows or by an
        // individual candidate's identity.
        assert!(plan.iter().filter(|line| line.contains("SEARCH i ")).all(|line|
            line.contains("inbox_selectable (agent_id=?)") || line.contains("(event_id=?)")), "{plan:#?}");
        assert!(plan.iter().any(|line| line.contains("idx_subject_event_dispositions_deferred")), "{plan:#?}");
    }

    #[test]
    fn wake_filter_and_recent_reply_hint_handle_missing_metadata_and_boundaries() {
        use shenko_types::subject::WakeFilter;
        use super::{recent_reply_in_chat_hint_on, wake_event_matches_filter};

        let mentions_only = WakeFilter { mentions_only: true, ..Default::default() };
        let group_with_mentions = |mentions: serde_json::Value| serde_json::json!({
            "payload": {"account":"qq:10000", "reply_target":{"kind":"group","id":"9001","shape":"group"},
                "content":{"mentions": mentions}}
        });
        assert!(!wake_event_matches_filter(&mentions_only, "napcat", &group_with_mentions(serde_json::json!(["20003"])).to_string()));
        assert!(wake_event_matches_filter(&mentions_only, "napcat", &group_with_mentions(serde_json::json!(["10000"])).to_string()));
        assert!(wake_event_matches_filter(&mentions_only, "napcat", &group_with_mentions(serde_json::json!(["all"])).to_string()));
        assert!(!wake_event_matches_filter(&mentions_only, "napcat", &group_with_mentions(serde_json::json!([])).to_string()));
        // Missing mentions key on a group envelope -> no positive self mention -> filtered.
        let no_mentions_key = serde_json::json!({"payload":{"account":"qq:10000","reply_target":{"kind":"group","id":"9001","shape":"group"},"content":{}}}).to_string();
        assert!(!wake_event_matches_filter(&mentions_only, "napcat", &no_mentions_key));
        // Private, web private, missing reply_target and malformed JSON all conservatively wake.
        let private_msg = serde_json::json!({"payload":{"reply_target":{"kind":"private","id":"30001","shape":"one_to_one"}}}).to_string();
        assert!(wake_event_matches_filter(&mentions_only, "napcat", &private_msg));
        assert!(wake_event_matches_filter(&mentions_only, "web_ui", &serde_json::json!({"payload":{"content":"网页私聊"}}).to_string()));
        assert!(wake_event_matches_filter(&mentions_only, "napcat", &serde_json::json!({"payload":{"content":"no target"}}).to_string()));
        assert!(wake_event_matches_filter(&mentions_only, "napcat", "not json at all"));

        // Real SQLite rows for recent_reply_in_chat_hint_on: recent prior reply,
        // suppression on newer inbound, 10-minute cutoff, and missing ids.
        let dir = std::env::temp_dir().join(format!("shenko-recent-reply-hint-{}", shenko_types::ids::EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = shenko_types::ids::EntityId::new();
        let store = crate::Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap();
        drop(store);
        let mut conn = rusqlite::Connection::open(dir.join("shenko.db")).unwrap();
        let e1 = shenko_types::ids::EntityId::new();
        let s1 = shenko_types::ids::EntityId::new();
        conn.execute("INSERT INTO subject_steps(step_id,branch_id,step_no,state,data,updated_commit_seq,created_at) VALUES(?1,'b',1,'committed','{}',1,datetime('now','-1 minute'))",
            rusqlite::params![s1.to_string()]).unwrap();
        conn.execute("INSERT INTO subject_intents(intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,created_seq,updated_seq) VALUES(?1,?2,?3,'publication','c',?4,'{}','settled',10,10)",
            rusqlite::params![shenko_types::ids::EntityId::new().to_string(), s1.to_string(), agent.to_string(),
                serde_json::json!({"target":{"kind":"group","id":"9001"},"content":"刚才已经回复过的那句原话"}).to_string()]).unwrap();
        conn.execute("INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data,created_at) VALUES(?1,?2,'message','napcat',0,?3,datetime('now','-2 minutes'))",
            rusqlite::params![e1.to_string(), agent.to_string(),
                serde_json::json!({"payload":{"reply_target":{"kind":"group","id":"9001"}}}).to_string()]).unwrap();
        {
            let tx = conn.transaction().unwrap();
            let hint = recent_reply_in_chat_hint_on(&tx, agent, shenko_types::ids::EntityId::new(), &[e1]).unwrap().expect("recent reply hint");
            assert_eq!(hint["chat_id"], "9001");
            assert_eq!(hint["minutes_ago"], 1);
            assert!(hint["preview"].as_str().unwrap_or_default().contains("刚才已经回复过"));
            // Unknown / missing chat metadata ids never panic and yield no hint.
            assert!(recent_reply_in_chat_hint_on(&tx, agent, shenko_types::ids::EntityId::new(), &[shenko_types::ids::EntityId::new(), shenko_types::ids::EntityId::nil()]).unwrap().is_none());
            tx.commit().unwrap();
        }
        // Rows are not always written in the order of their times: a late
        // publication of an old step does not hide the reply, and an old
        // message copied in last does not hide a newer one.
        {
            let tx = conn.transaction().unwrap();
            tx.execute_batch("INSERT INTO subject_steps(step_id,branch_id,step_no,state,data,updated_commit_seq,created_at) VALUES('old','b',2,'committed','{}',1,datetime('now','-11 minutes'));
                INSERT INTO subject_intents(intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,created_seq,updated_seq)
                    SELECT 'late','old',agent_id,kind,contract,json_set(payload,'$.target.id','9002'),decision_ref,state,11,11 FROM subject_intents;").unwrap();
            assert!(recent_reply_in_chat_hint_on(&tx, agent, shenko_types::ids::EntityId::new(), &[e1]).unwrap().is_some());
            for (id, chat, at) in [("new", "9001", "now"), ("copied", "9002", "-12 minutes")] {
                tx.execute("INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data,created_at)
                    SELECT ?1,agent_id,kind,source,0,json_set(data,'$.payload.reply_target.id',?2),
                        CASE ?3 WHEN 'now' THEN datetime('now') ELSE datetime('now',?3) END FROM inbox_events WHERE event_id=?4",
                    rusqlite::params![id, chat, at, e1.to_string()]).unwrap();
            }
            assert!(recent_reply_in_chat_hint_on(&tx, agent, shenko_types::ids::EntityId::new(), &[e1]).unwrap().is_none());
        }
        // A newer non-own inbound in the same chat suppresses the hint.
        conn.execute("INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data,created_at) VALUES(?1,?2,'message','napcat',0,?3,datetime('now'))",
            rusqlite::params![shenko_types::ids::EntityId::new().to_string(), agent.to_string(),
                serde_json::json!({"payload":{"reply_target":{"kind":"group","id":"9001"}}}).to_string()]).unwrap();
        {
            let tx = conn.transaction().unwrap();
            assert!(recent_reply_in_chat_hint_on(&tx, agent, shenko_types::ids::EntityId::new(), &[e1]).unwrap().is_none());
            tx.commit().unwrap();
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch_ignored_coverage_fact_reports_direct_and_self_mentions_without_blocking() {
        use super::batch_ignored_coverage_fact_on;
        use shenko_types::ids::EntityId;

        let dir = std::env::temp_dir().join(format!("shenko-ignored-coverage-{}", EntityId::new()));
        std::fs::create_dir_all(&dir).unwrap();
        let agent = EntityId::new();
        let store = crate::Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap();
        drop(store);
        let mut conn = rusqlite::Connection::open(dir.join("shenko.db")).unwrap();

        let g1_a = EntityId::new();
        let g1_b = EntityId::new();
        let g1_mention_self = EntityId::new();
        let g1_mention_all = EntityId::new();
        let g2_a = EntityId::new();
        let web_direct = EntityId::new();
        let qq_dm = EntityId::new();

        let insert = |conn: &rusqlite::Connection, id: EntityId, source: &str, payload: serde_json::Value| {
            conn.execute(
                "INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data,created_at) VALUES(?1,?2,'message',?3,0,?4,datetime('now'))",
                rusqlite::params![id.to_string(), agent.to_string(), source, serde_json::json!({"payload": payload}).to_string()],
            ).unwrap();
        };
        let group_payload = |gid: &str, label: &str, mentions: serde_json::Value| serde_json::json!({
            "account": "qq:10000",
            "actor": {"platform_id": "20001", "own_account": false},
            "content": {"text": "hello", "mentions": mentions},
            "reply_target": {"kind": "group", "id": gid, "label": label, "account": "qq:10000", "shape": "group"},
        });
        insert(&conn, g1_a, "napcat", group_payload("8001", "群 8001", serde_json::json!([])));
        insert(&conn, g1_b, "napcat", group_payload("8001", "群 8001", serde_json::json!(["20099"])));
        insert(&conn, g1_mention_self, "napcat", group_payload("8001", "群 8001", serde_json::json!(["10000"])));
        insert(&conn, g1_mention_all, "napcat", group_payload("8001", "群 8001", serde_json::json!(["all"])));
        insert(&conn, g2_a, "napcat", group_payload("8002", "群 8002", serde_json::json!([])));
        insert(&conn, web_direct, "web_ui", serde_json::json!({"content": "请看状态"}));
        insert(&conn, qq_dm, "napcat", serde_json::json!({
            "account": "qq:10000",
            "actor": {"platform_id": "30001", "own_account": false},
            "content": {"text": "私聊测试", "mentions": []},
            "reply_target": {"kind": "private", "id": "30001", "label": "私聊 QQ 30001", "account": "qq:10000", "shape": "one_to_one"},
        }));

        let tx = conn.transaction().unwrap();
        // Single-event ignored or single-group ordinary batch ignored -> None.
        assert!(batch_ignored_coverage_fact_on(&tx, &[web_direct]).unwrap().is_none());
        assert!(batch_ignored_coverage_fact_on(&tx, &[g1_a, g1_b, g1_mention_all]).unwrap().is_none());

        // Cross-group ordinary batch ignored -> objective multi-conversation fact, zero direct/@self.
        let cross_group = batch_ignored_coverage_fact_on(&tx, &[g1_a, g2_a]).unwrap().expect("cross-group coverage");
        assert_eq!(cross_group["direct_count"], 0);
        assert_eq!(cross_group["group_mention_self_count"], 0);
        assert_eq!(cross_group["group_other_count"], 2);
        assert!(cross_group["note"].as_str().unwrap_or_default().contains("跨越 2 个会话"));

        // Mixed batch ignored sweeping web_ui + DM + @self + ordinary group -> highlights exact facts.
        let mixed = batch_ignored_coverage_fact_on(
            &tx,
            &[g1_a, web_direct, g1_mention_self, qq_dm, g2_a],
        )
        .unwrap()
        .expect("mixed coverage");
        assert_eq!(mixed["total"], 5);
        assert_eq!(mixed["direct_count"], 2);
        assert_eq!(mixed["group_mention_self_count"], 1);
        assert_eq!(mixed["group_other_count"], 2);
        let note = mixed["note"].as_str().unwrap_or_default();
        assert!(note.contains("2 条直聊/操作台消息") && note.contains("1 条平台明确 @你的群聊消息") && note.contains("未拦截"), "{note}");
        tx.commit().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The real-time lane compares UTC seconds from both SQLite datetime and
    /// RFC3339 forms. Exactly 3600 seconds stays fresh; malformed timestamps
    /// never qualify; a consumed row outside the restored preview is not
    /// eligible, while a ?3-restored row keeps its delivery-ready lane.
    #[test]
    fn fresh_lane_handles_boundary_formats_and_unreadable_timestamps() {
        let dir = std::env::temp_dir().join(format!(
            "shenko-pending-fresh-{}",
            shenko_types::ids::EntityId::new()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        drop(crate::Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap());
        let conn = rusqlite::Connection::open(dir.join("shenko.db")).unwrap();
        for (id, created_at, consumed) in [
            ("fresh", "2026-12-19 07:30:00", 0),
            ("boundary", "2026-12-19 07:00:00", 0),
            ("aged-one-second", "2026-12-19 06:59:59", 0),
            ("rfc3339-fresh", "2026-12-19T07:30:00+00:00", 0),
            ("rfc3339-boundary", "2026-12-19T07:00:00Z", 0),
            ("rfc3339-aged", "2026-12-18T08:00:00Z", 0),
            ("invalid", "not-a-date", 0),
            ("empty", "", 0),
            ("consumed-fresh", "2026-12-19 07:59:59", 1),
            ("consumed-only", "2026-12-19 07:59:59", 1),
        ] {
            conn.execute(
                "INSERT INTO inbox_events
                    (event_id,agent_id,kind,source,consumed,data,created_at)
                 VALUES(?1,'a','message','napcat',?2,'{}',?3)",
                rusqlite::params![id, consumed, created_at],
            )
            .unwrap();
        }
        let selected = r#"["consumed-fresh"]"#;
        let mut stmt = conn
            .prepare(&format!(
                "{}{} SELECT event_id,priority FROM page",
                super::PENDING_INBOX_ELIGIBLE,
                super::PENDING_INBOX_PAGE_SUFFIX
            ))
            .unwrap();
        let priorities: std::collections::HashMap<String, i64> = stmt
            .query_map(
                rusqlite::params!["a", "2026-12-19T08:00:00+00:00", selected, 32],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
            .collect::<rusqlite::Result<Vec<(String, i64)>>>()
            .unwrap()
            .into_iter()
            .collect();
        for id in [
            "fresh",
            "boundary",
            "rfc3339-fresh",
            "rfc3339-boundary",
            "consumed-fresh",
        ] {
            assert_eq!(priorities.get(id), Some(&0), "{id}: {priorities:?}");
        }
        for id in [
            "aged-one-second",
            "rfc3339-aged",
            "invalid",
            "empty",
        ] {
            assert_eq!(priorities.get(id), Some(&1), "{id}: {priorities:?}");
        }
        assert!(!priorities.contains_key("consumed-only"));
        drop(stmt);
        drop(conn);
        let _ = std::fs::remove_dir_all(dir);
    }
}
