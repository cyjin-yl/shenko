//! Durable ordered public-text output parts — 流数据与显示状态.
//!
//! Real streaming starts at the provider stream (ArchBroker), is gated to
//! public text using the canonical output source boundaries, and is
//! persisted here as ordered bounded batches BEFORE the terminal S1 decision.
//! The UI replays parts by a durable commit and complete part-key cursor, so a
//! reconnect resumes without re-deriving keys from text length or wall clock.
//!
//! Durability contract:
//! - Append-only. The conflict unit is the single part row keyed by
//!   `(agent_id, stream_id, message_id, part_id, chunk_seq)`: same key and
//!   content is an idempotent no-op returning the original commit; same key
//!   with different content is a conflict and never overwrites.
//! - No update or delete path exists for a fact. Once a step is over its rows
//!   are stored packed (`stream_packs`); readers receive the same rows. A corrected tail is a NEW chunk_seq
//!   (higher revision), never a rewrite — history stays intact.
//! - Recovery is an agent-filtered cursor re-read by commit and part key; a gap at the
//!   terminal boundary is surfaced by the reader, never silently patched.
//! - `content_kind` is `public_text` by construction: internal control or
//!   reasoning text never enters this table (redaction is the producer's
//!   responsibility; this table does not re-filter).

use rusqlite::{OptionalExtension, TransactionBehavior, params};

use shenko_types::commit::CommitRef;
use shenko_types::error::ShenkoError;
use shenko_types::ids::{EntityId, LedgerSeq};

use crate::store::{Store, storage_error};

use crate::stream_packs::{self, Fragment, Source};

pub(crate) const OUTPUT_PARTS_SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS subject_output_parts (
    agent_id TEXT NOT NULL,
    stream_id TEXT NOT NULL,
    request_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL,
    message_id TEXT NOT NULL,
    part_id TEXT NOT NULL,
    part_revision TEXT NOT NULL,
    chunk_seq INTEGER NOT NULL,
    terminal INTEGER NOT NULL DEFAULT 0,
    content TEXT NOT NULL,
    content_kind TEXT NOT NULL DEFAULT 'public_text',
    commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (datetime('now')),
    PRIMARY KEY (agent_id, stream_id, message_id, part_id, chunk_seq)
);
CREATE INDEX IF NOT EXISTS idx_subject_output_parts_origin
    ON subject_output_parts(agent_id, message_id, request_id, attempt_id, stream_id);
CREATE INDEX IF NOT EXISTS idx_subject_output_parts_replay
    ON subject_output_parts(agent_id, commit_seq, stream_id, message_id, part_id, chunk_seq);
-- Only imported rows spell an id with capitals, so this index is normally empty.
CREATE INDEX IF NOT EXISTS idx_subject_output_parts_capitals
    ON subject_output_parts(agent_id, lower(message_id), commit_seq) WHERE message_id<>lower(message_id);
DROP INDEX IF EXISTS idx_subject_output_parts_cursor;
CREATE TABLE IF NOT EXISTS inspect_reasoning_parts (
    agent_id TEXT NOT NULL, message_id TEXT NOT NULL, request_id TEXT NOT NULL,
    attempt_id TEXT NOT NULL, stream_id TEXT NOT NULL, chunk_seq INTEGER NOT NULL,
    content TEXT NOT NULL, commit_seq INTEGER NOT NULL,
    created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
    PRIMARY KEY (agent_id, message_id, request_id, attempt_id, stream_id, chunk_seq)
);
CREATE INDEX IF NOT EXISTS idx_inspect_reasoning_replay ON inspect_reasoning_parts
    (agent_id, message_id, request_id, attempt_id, commit_seq);

";

/// The only content kind this table admits. Provider-native/internal frames
/// never cross the producer boundary into a stored part.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputPartKind {
    PublicText,
    /// 新协议把可见正文直接交给网页直聊。
    WebContent,
    InspectContent,
}

impl OutputPartKind {
    pub fn direct(self) -> Option<bool> {
        match self { Self::WebContent => Some(true), Self::InspectContent => Some(false), Self::PublicText => None }
    }

    fn as_str(&self) -> &'static str {
        match self {
            OutputPartKind::PublicText => "public_text",
            OutputPartKind::WebContent => "web_content",
            OutputPartKind::InspectContent => "inspect_content",
        }
    }

    fn parse(value: &str) -> Result<Self, ShenkoError> {
        match value {
            "public_text" => Ok(OutputPartKind::PublicText),
            "web_content" => Ok(OutputPartKind::WebContent),
            "inspect_content" => Ok(OutputPartKind::InspectContent),
            other => Err(ShenkoError::storage(format!(
                "unknown stored output part kind {other}"
            ))),
        }
    }
}

/// One ordered chunk of one output part. `message_id` is the committed
/// decision's `step_id`; `part_id` is stable across the part's whole life
/// (e.g. `"text/0"`), so UI keys never derive from content or arrival order.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OutputPart {
    pub stream_id: EntityId,
    pub request_id: EntityId,
    pub attempt_id: EntityId,
    pub message_id: EntityId,
    pub part_id: String,
    /// Revision of the part content this chunk advances. A corrected tail
    /// bumps the revision and appends at a new `chunk_seq`.
    pub part_revision: String,
    /// Monotonic per (stream, message, part). Gaps are surfaced, not patched.
    pub chunk_seq: u64,
    pub content: String,
    pub kind: OutputPartKind,
    /// The final chunk of the part. Concatenating all chunks of the part in
    /// `chunk_seq` order MUST equal the committed decision text for the
    /// effective attempt; the producer records a mismatch as a new revision.
    pub terminal: bool,
}

/// A stored part bound to its ledger position — the durable replay unit.
#[derive(Debug, Clone)]
pub struct StoredOutputPart {
    pub part: OutputPart,
    /// Receiver-local commit sequence for cursor replay. Imported rows may
    /// share this sequence and chunk number; the full part key breaks ties.
    pub commit_seq: u64,
    pub commit: CommitRef,
    /// Persisted creation timestamp (RFC 3339 UTC) from `subject_output_parts.created_at`.
    pub created_at: String,
    stream_key: String,
    message_key: String,
}

/// An in-process replay position within one agent's receiving ledger.
///
/// Import can admit many streams, messages and parts in one commit, including
/// equal chunk numbers. Every primary-key component after the fixed agent is
/// therefore required to resume a bounded page without dropping tied rows.
/// This cursor is independent of the browser's existing stream-part envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutputPartCursor {
    commit_seq: u64,
    stream_key: String,
    message_key: String,
    part_id: String,
    chunk_seq: u64,
    /// The current step had no fragments when this cursor was created, so the
    /// referenced commit belongs entirely to older output and must be skipped.
    after_commit: bool,
}

impl From<&StoredOutputPart> for OutputPartCursor {
    fn from(stored: &StoredOutputPart) -> Self {
        Self {
            commit_seq: stored.commit_seq,
            stream_key: stored.stream_key.clone(),
            message_key: stored.message_key.clone(),
            part_id: stored.part.part_id.clone(),
            chunk_seq: stored.part.chunk_seq,
            after_commit: false,
        }
    }
}

pub enum OutputPartAdmission {
    /// New chunk committed; callers may publish it immediately.
    Appended(CommitRef),
    /// Same key and identical content replayed; original commit returned.
    Replayed(CommitRef),
    /// Same key with different content; the original fact is preserved.
    Conflict,
}

/// Replay position of one part: the highest committed chunk_seq and the
/// concatenated public text so far. Lets the committed-decision projection
/// append exactly the remainder (never re-send streamed text, never drop it).
#[derive(Debug, Clone)]
pub struct OutputPartState {
    pub last_chunk_seq: u64,
    pub content: String,
}

impl Store {
    /// Persist one ordered public-text chunk before it may be displayed.
    /// Commits in one ledger transaction so "durable" precedes "visible".
    pub fn append_output_part(
        &self,
        agent_id: EntityId,
        part: &OutputPart,
    ) -> Result<OutputPartAdmission, ShenkoError> {
        self.ledger.with_mutation(
            || self.try_append_output_part(agent_id, part),
            |e| matches!(e, ShenkoError::Storage(_)),
        )
    }

    fn try_append_output_part(
        &self,
        agent_id: EntityId,
        part: &OutputPart,
    ) -> Result<OutputPartAdmission, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(storage_error)?;
        let existing = stream_packs::text_fragment(&tx, &agent_id.to_string(), (&part.stream_id.to_string(),
            &part.message_id.to_string(), &part.part_id, part.chunk_seq as i64))?;
        if let Some(stored) = existing {
            if stored.content == part.content && stored.kind == part.kind.as_str() && stored.request == part.request_id.to_string()
                && stored.attempt == part.attempt_id.to_string() && stored.revision == part.part_revision
                && (stored.terminal != 0) == part.terminal {
                let seq = stored.commit_seq;
                let _commit_guard = self.ledger.release_permit_for_commit();
                tx.commit().map_err(storage_error)?;
                return Ok(OutputPartAdmission::Replayed(CommitRef::new(
                    self.ledger.ledger_id(),
                    LedgerSeq(u64::try_from(seq).map_err(|error| {
                        ShenkoError::storage(format!("bad commit seq {seq}: {error}"))
                    })?),
                )));
            }
            return Ok(OutputPartAdmission::Conflict);
        }
        let commit_seq = self.ledger.allocate_seq(&tx)?;
        tx.execute(
            "INSERT INTO subject_output_parts
                (agent_id, stream_id, request_id, attempt_id, message_id, part_id,
                 part_revision, chunk_seq, terminal, content, content_kind, commit_seq)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![
                agent_id.to_string(),
                part.stream_id.to_string(),
                part.request_id.to_string(),
                part.attempt_id.to_string(),
                part.message_id.to_string(),
                part.part_id,
                part.part_revision,
                part.chunk_seq as i64,
                if part.terminal { 1 } else { 0 },
                part.content,
                part.kind.as_str(),
                commit_seq.0 as i64,
            ],
        )
        .map_err(storage_error)?;
        let commit = CommitRef::new(self.ledger.ledger_id(), commit_seq);
        self.record_subject_commit(&tx, commit, 1)?;
        // Release the exclusive installation permit while SQLite finishes this
        // durable commit so the bounded renewal is not blocked behind the fsync.
        let _commit_guard = self.ledger.release_permit_for_commit();
        tx.commit().map_err(storage_error)?;
        Ok(OutputPartAdmission::Appended(commit))
    }

    /// A new live UI connection only needs stream fragments for the current step.
    /// Seek to the first retained fragment of the current step, or to the last
    /// output commit when it has none. One lock covers both reads.
    /// A standalone stream without a subject head still replays its entire journal.
    pub fn live_output_replay_start(&self, agent_id: EntityId) -> Result<Option<OutputPartCursor>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let Some(step): Option<String> = conn.query_row(
            "SELECT next_step_id FROM subject_branch_heads WHERE agent_id=?1",
            [agent_id.to_string()], |row| row.get(0),
        ).optional().map_err(storage_error)? else { return Ok(None); };
        let current = Source::Text.first_step_commit(&conn, &agent_id.to_string(), &step)?;
        let seq = match current {
            Some(seq) => seq,
            None => conn.query_row(
                "SELECT COALESCE(MAX(commit_seq),0) FROM subject_output_parts WHERE agent_id=?1",
                [agent_id.to_string()], |row| row.get::<_, i64>(0),
            ).map_err(storage_error)?.max(stream_packs::last_commit(&conn, Source::Text, &agent_id.to_string())?),
        };
        Ok(Some(OutputPartCursor {
            commit_seq: u64::try_from(seq).map_err(|_| ShenkoError::storage("negative stream commit"))?,
            // Every stored stream key is nonempty. An empty key includes all rows at this commit.
            stream_key: String::new(),
            message_key: String::new(),
            part_id: String::new(),
            chunk_seq: 0,
            after_commit: current.is_none(),
        }))
    }

    /// Durable replay after a complete row cursor, or from the beginning for
    /// `None`. The order is receiving commit, stream, message, part, chunk;
    /// page boundaries may fall inside an imported commit. A hole in chunk
    /// order is left for the reader to surface — this query fabricates no rows.
    pub fn output_parts_after(
        &self,
        agent_id: EntityId,
        after: Option<&OutputPartCursor>,
        limit: usize,
    ) -> Result<Vec<StoredOutputPart>, ShenkoError> {
        let after_commit_seq = after
            .map(|cursor| i64::try_from(cursor.commit_seq))
            .transpose()
            .map_err(|_| ShenkoError::conflict("output part cursor commit is too large"))?
            .unwrap_or(-1);
        let after_chunk_seq = after
            .map(|cursor| i64::try_from(cursor.chunk_seq))
            .transpose()
            .map_err(|_| ShenkoError::conflict("output part cursor chunk is too large"))?
            .unwrap_or(-1);
        // Archive rows retain their stored UUID spelling. The seek must
        // compare the same text even when the parsed UUID formats differently.
        let stream_key = after.map(|cursor| cursor.stream_key.as_str()).unwrap_or("");
        let message_key = after.map(|cursor| cursor.message_key.as_str()).unwrap_or("");
        let part_id = after.map(|cursor| cursor.part_id.as_str()).unwrap_or("");
        let limit = i64::try_from(limit)
            .map_err(|_| ShenkoError::conflict("output part replay limit is too large"))?;
        // A live cursor with no current output skips the entire old commit.
        // Seek past it before decoding a pack, even on repeated idle polls.
        // A row cursor must still see later keys in the very same commit.
        let skip_commit = after.is_some_and(|cursor| cursor.after_commit);
        let Some(first_commit) = after_commit_seq.checked_add(i64::from(skip_commit)) else {
            return Ok(Vec::new());
        };
        let conn = self.ledger.conn.lock();
        let agent = agent_id.to_string();
        // Packed fragments all precede the rows.
        let mut found: Vec<Fragment> = Vec::new();
        if limit > 0 {
            let cursor = (after_commit_seq, stream_key, message_key, part_id, after_chunk_seq);
            stream_packs::since(&conn, Source::Text, &agent, first_commit, |fragment| {
                if fragment.position() > cursor { found.push(fragment); }
                (found.len() as i64) < limit
            })?;
        }
        let mut stmt = conn
            .prepare_cached(&format!(
                "SELECT {}
                 FROM subject_output_parts
                 WHERE agent_id=?1 AND commit_seq>=?7
                   AND (commit_seq, stream_id, message_id, part_id, chunk_seq) > (?2, ?3, ?4, ?5, ?6)
                 ORDER BY commit_seq, stream_id, message_id, part_id, chunk_seq LIMIT ?8", Source::Text.columns(),
            ))
            .map_err(storage_error)?;
        let rows = stmt
            .query_map(params![agent, after_commit_seq, stream_key, message_key, part_id, after_chunk_seq,
                first_commit, limit - found.len() as i64], Fragment::read)
            .map_err(storage_error)?;
        for row in rows { found.push(row.map_err(storage_error)?); }
        found.into_iter().map(|fragment| self.stored_output_part(fragment)).collect()
    }

    fn stored_output_part(&self, fragment: Fragment) -> Result<StoredOutputPart, ShenkoError> {
        let id = |name: &str, value: &str| value.parse::<EntityId>()
            .map_err(|error| ShenkoError::storage(format!("bad {name} id: {error}")));
        let number = |name: &str, value: i64| u64::try_from(value)
            .map_err(|error| ShenkoError::storage(format!("bad {name} seq {value}: {error}")));
        let seq = number("commit", fragment.commit_seq)?;
        Ok(StoredOutputPart {
            part: OutputPart {
                stream_id: id("stream", &fragment.stream)?,
                request_id: id("request", &fragment.request)?,
                attempt_id: id("attempt", &fragment.attempt)?,
                message_id: id("message", &fragment.message)?,
                part_id: fragment.part,
                part_revision: fragment.revision,
                chunk_seq: number("chunk", fragment.chunk_seq)?,
                content: fragment.content,
                kind: OutputPartKind::parse(&fragment.kind)?,
                terminal: fragment.terminal != 0,
            },
            commit_seq: seq,
            commit: CommitRef::new(self.ledger.ledger_id(), LedgerSeq(seq)),
            created_at: crate::trajectory::utc_timestamp(&fragment.created_at).unwrap_or(fragment.created_at),
            stream_key: fragment.stream,
            message_key: fragment.message,
        })
    }
}

/// 原请求和实际保存的流。导入的历史步骤可能只保留请求身份。
#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct OutputOrigin {
    pub request_id: Option<EntityId>,
    pub attempt_id: Option<EntityId>,
    pub stream_id: Option<EntityId>,
}

impl Store {
    pub fn step_output_origin(&self, agent: EntityId, step: &shenko_types::subject::SubjectStep) -> Result<OutputOrigin, ShenkoError> {
        let mut origin = OutputOrigin { request_id: step.active_request_id, ..Default::default() };
        let Some(request) = origin.request_id else { return Ok(origin) };
        if let Some(attempt) = self.subject_request_attempt(request)? {
            let same_plan = match step.input_plan_ref.as_ref() {
                Some(plan) => plan == &attempt.input_plan_ref,
                None => self.retired_seal_matches(step, Some(&attempt.input_plan_ref))?,
            };
            if attempt.agent_id != agent || attempt.step_id != step.step_id || !same_plan
                || step.active_attempt_id.is_some_and(|id| id != attempt.attempt_id) {
                return Err(ShenkoError::conflict("output attempt differs from the sealed step"));
            }
            origin.attempt_id = Some(attempt.attempt_id);
        } else {
            origin.attempt_id = step.active_attempt_id;
        }
        if let Some(attempt) = origin.attempt_id {
            let conn = self.ledger.conn.lock();
            let mut query = conn.prepare_cached("SELECT stream_id FROM subject_output_parts
                WHERE agent_id=?1 AND message_id=?2 AND request_id=?3 AND attempt_id=?4
                UNION SELECT stream_id FROM inspect_reasoning_parts
                WHERE agent_id=?1 AND message_id=?2 AND request_id=?3 AND attempt_id=?4 LIMIT 2").map_err(storage_error)?;
            let (agent, message) = (agent.to_string(), step.step_id.to_string());
            let (request, attempt) = (request.to_string(), attempt.to_string());
            let mut streams = query.query_map(params![agent, message, request, attempt], |row| row.get(0)).map_err(storage_error)?
                .collect::<rusqlite::Result<std::collections::BTreeSet<String>>>().map_err(storage_error)?;
            for source in [Source::Text, Source::Reasoning] {
                streams.extend(stream_packs::message(&conn, source, &agent, &message)?.into_iter()
                    .filter(|f| f.request == request && f.attempt == attempt).map(|f| f.stream));
            }
            if streams.len() == 1 && let Some(stream) = streams.pop_first() {
                origin.stream_id = Some(stream.parse().map_err(|e| ShenkoError::storage(format!("invalid stream id: {e}")))?);
            }
        }
        Ok(origin)
    }

    /// 只对同一次生成的正文计算前缀。
    pub fn output_part_state(
        &self,
        agent_id: EntityId,
        message_id: EntityId,
        part_id: &str,
        origin: OutputOrigin,
    ) -> Result<Option<OutputPartState>, ShenkoError> {
        let (Some(request), Some(attempt), Some(stream)) = (origin.request_id, origin.attempt_id, origin.stream_id) else { return Ok(None) };
        let conn = self.ledger.conn.lock();
        let (agent, message) = (agent_id.to_string(), message_id.to_string());
        let (request, attempt, stream) = (request.to_string(), attempt.to_string(), stream.to_string());
        let mut rows: Vec<(i64, String)> = stream_packs::message(&conn, Source::Text, &agent, &message)?.into_iter()
            .filter(|f| f.part == part_id && f.request == request && f.attempt == attempt && f.stream == stream)
            .map(|f| (f.chunk_seq, f.content)).collect();
        rows.extend(conn.prepare_cached("SELECT chunk_seq, content FROM subject_output_parts
                 WHERE agent_id=?1 AND message_id=?2 AND part_id=?3 AND request_id=?4 AND attempt_id=?5 AND stream_id=?6")
            .map_err(storage_error)?
            .query_map(params![agent, message, part_id, request, attempt, stream], |row| Ok((row.get(0)?, row.get(1)?)))
            .map_err(storage_error)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage_error)?);
        rows.sort_by_key(|(chunk, _)| *chunk);
        if rows.is_empty() {
            return Ok(None);
        }
        let mut content = String::new();
        // Parts start at chunk_seq 0 by producer contract; any deviation is
        // a hole and must be surfaced, never patched over.
        let mut expected = 0u64;
        for (seq, chunk) in rows {
            let seq = u64::try_from(seq)
                .map_err(|error| ShenkoError::storage(format!("bad chunk seq: {error}")))?;
            if seq != expected {
                return Err(ShenkoError::conflict(
                    "output part has a chunk_seq hole; cannot compute replay position",
                ));
            }
            expected = seq + 1;
            content.push_str(&chunk);
        }
        Ok(Some(OutputPartState {
            last_chunk_seq: expected - 1,
            content,
        }))
    }
}

/// 仅供当前主体 Inspect 读取。表不属于公共输出、渠道或认知同步目录。
#[derive(Debug, serde::Serialize)]
pub struct InspectReasoningPart {
    pub message_id: EntityId,
    pub request_id: EntityId,
    pub attempt_id: EntityId,
    pub stream_id: EntityId,
    pub chunk_seq: u64,
    pub content: String,
    pub commit_seq: u64,
    pub recorded_at: String,
}

/// 只有四项均匹配，推理增量才属于同一条消息的同一次执行。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InspectStreamIdentity {
    pub message: EntityId,
    pub request: EntityId,
    pub attempt: EntityId,
    pub stream: EntityId,
}

impl Store {
    pub fn append_inspect_reasoning(&self, agent: EntityId, identity: InspectStreamIdentity,
        chunk_seq: u64, text: &str) -> Result<(), ShenkoError> {
        let InspectStreamIdentity { message, request, attempt, stream } = identity;
        self.ledger.with_mutation(|| {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(storage_error)?;
            let seq = i64::try_from(chunk_seq).map_err(|_| ShenkoError::storage("invalid reasoning chunk sequence"))?;
            let key = params![agent.to_string(), message.to_string(), request.to_string(),
                attempt.to_string(), stream.to_string(), seq];
            let existing: Option<String> = tx.query_row("SELECT content FROM inspect_reasoning_parts
                WHERE (agent_id,message_id,request_id,attempt_id,stream_id,chunk_seq)=(?1,?2,?3,?4,?5,?6)",
                key, |r| r.get(0)).optional().map_err(storage_error)?;
            let existing = match existing {
                Some(text) => Some(text),
                None => stream_packs::message(&tx, Source::Reasoning, &agent.to_string(), &message.to_string())?.into_iter()
                    .find(|f| f.request == request.to_string() && f.attempt == attempt.to_string()
                        && f.stream == stream.to_string() && f.chunk_seq == seq).map(|f| f.content),
            };
            if let Some(existing) = existing {
                return if existing == text { Ok(()) } else { Err(ShenkoError::conflict("inspect reasoning chunk conflict")) };
            }
            let commit = self.ledger.allocate_seq(&tx)?;
            tx.execute("INSERT INTO inspect_reasoning_parts
                (agent_id,message_id,request_id,attempt_id,stream_id,chunk_seq,content,commit_seq)
                VALUES (?1,?2,?3,?4,?5,?6,?7,?8)", params![agent.to_string(), message.to_string(),
                    request.to_string(), attempt.to_string(), stream.to_string(), seq,
                    text, commit.0 as i64]).map_err(storage_error)?;
            self.record_subject_commit(&tx, CommitRef::new(self.ledger.ledger_id(), commit), 1)?;
            // Release the exclusive installation permit while SQLite finishes
            // this durable commit; the bounded renewal can then acquire it
            // instead of blocking behind the fsync for the whole window.
            let _commit_guard = self.ledger.release_permit_for_commit();
            tx.commit().map_err(storage_error)
        }, |err| matches!(err, ShenkoError::Storage(_)))
    }

    /// 连接重建从零读取当前 attempt；退役、更换分支和完成提交立即停止回放旧段。
    pub fn live_inspect_reasoning_after(&self, agent: EntityId, after: u64) -> Result<Vec<InspectReasoningPart>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut q = conn.prepare_cached("SELECT p.message_id,p.request_id,p.attempt_id,p.stream_id,p.chunk_seq,
                p.content,p.commit_seq,p.created_at FROM subject_branch_heads h
            JOIN subject_steps s ON s.step_id=h.next_step_id AND s.branch_id=h.branch_id
            JOIN subject_request_attempts a ON a.request_id=json_extract(s.data,'$.active_request_id')
                AND a.agent_id=h.agent_id AND a.step_id=s.step_id
            JOIN inspect_reasoning_parts p ON p.agent_id=a.agent_id AND p.message_id=a.step_id
                AND p.request_id=a.request_id AND p.attempt_id=a.attempt_id
            WHERE h.agent_id=?1 AND s.state IN ('awaiting_model','result_recorded') AND p.commit_seq>?2
            ORDER BY p.commit_seq LIMIT 64").map_err(storage_error)?;
        let rows = q.query_map(params![agent.to_string(),after], |r| {
            let id = |index| -> rusqlite::Result<EntityId> { let raw: String = r.get(index)?;
                raw.parse().map_err(|e| rusqlite::Error::FromSqlConversionFailure(index,rusqlite::types::Type::Text,Box::new(e))) };
            Ok(InspectReasoningPart { message_id: id(0)?, request_id: id(1)?, attempt_id: id(2)?, stream_id: id(3)?,
                chunk_seq: r.get(4)?, content: r.get(5)?, commit_seq: r.get(6)?, recorded_at: r.get(7)? })
        }).map_err(storage_error)?;
        rows.collect::<rusqlite::Result<_>>().map_err(storage_error)
    }
}
