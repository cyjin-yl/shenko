//! Memory persistence and search — (intent → committed) and
//! (中文检索 / Chinese retrieval).
//!
//! Two representations live in SQLite:
//! * `memory_intents` — the durable intent queue. An intent is accepted
//!   before any memory entry exists and later transitions to `committed`
//!   (with an `entry_id`) or `failed` (with a reason).
//! * `memory_entries` — the searchable memory records.
//!
//! A `forget` intent binds the `entry_id` it retires instead of producing a
//! new entry: committing it flags that entry `deleted` (semantic
//! forget). Search and list keep their `deleted = 0` filter, the original
//! row and text stay durable, and [`Store::memory_entry`] reads them back.
//!
//! Search uses FTS5 when the build provides it and a LIKE scan otherwise.
//! Chinese text is routed to LIKE even when FTS5 exists: `unicode61` treats a
//! run of Han characters as one token, so a substring query such as "深刻"
//! does not match the token for "我的深刻记忆". This limitation is deliberate
//! and covered by tests.
use chrono::Utc;
use std::path::{Path, PathBuf};

/// Where the Git metadata of one managed memory directory lives: a sibling of
/// the directory itself, outside every guest-writable mount. Both the memory
/// worker's repository and the cognition recovery reader name this directory
/// explicitly, so nothing inside the writable directory is ever consulted as
/// Git configuration.
pub fn memory_git_dir(root: &Path) -> PathBuf {
    let name = root
        .file_name()
        .map(|name| format!("{}-git", name.to_string_lossy()))
        .unwrap_or_else(|| "memory-git".to_string());
    root.with_file_name(name)
}

use rusqlite::{OptionalExtension, params, params_from_iter, types::Value};
use serde::{Deserialize, Serialize};

use shenko_types::commit::{CommitReceipt, CommitRef, DurabilityProfile, UpdatedEntity};
use shenko_types::error::ShenkoError;
use shenko_types::ids::{EntityId, RecordRevision};
use shenko_types::object::ObjectRef;

use crate::store::Store;

const ENTRY_COLUMNS: &str = "m.entry_id, m.agent_id, m.kind, m.content, m.source_ref, \
     m.source, m.applicability, m.confidence, m.scope, m.record_revision, m.created_at_ms, \
     m.updated_commit_seq, m.deleted, m.superseded_by, m.supersedes, m.git_commit, m.git_path";

const CJK_FALLBACK_BATCH_SIZE: usize = 256;
const CJK_FALLBACK_MAX_SCAN_ENTRIES: usize = 2_048;
const CJK_FALLBACK_MAX_SCAN_BYTES: usize = 4 * 1024 * 1024;

/// Predicates of a memory query. Every predicate is applied in SQL before
/// ranking and LIMIT, so unrelated owners/kinds/scopes cannot consume slots.
#[derive(Debug, Clone, Copy, Default)]
pub struct MemoryQueryFilter<'a> {
    pub agent_id: Option<EntityId>,
    pub knowledge_kinds: &'a [String],
    pub scopes: &'a [String],
    pub include_retired: bool,
}

/// Exact durable counts of entries and intents for one subject.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemorySummaryCounts {
    pub live_entries: usize,
    pub retired_entries: usize,
    pub intents_accepted: usize,
    pub intents_committed: usize,
    pub intents_conflicted: usize,
    pub intents_failed: usize,
}

/// A persisted memory record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub entry_id: EntityId,
    pub agent_id: EntityId,
    /// The open knowledge kind of this fact ("note", "commitment",
    /// "insight", ...). It is NOT the operation that produced the entry:
    /// `save`/`correct`/`forget`/`recall`/`reflect` are operation kinds and
    /// live on the intent row.
    pub kind: String,
    pub content: String,
    /// Human-readable provenance label of the observation this entry came
    /// from (a session, a task, a conversation). Never an authority grant.
    #[serde(default)]
    pub source: Option<String>,
    /// Locator of the sealed CAS object holding the original payload.
    pub source_ref: Option<String>,
    /// Where the fact applies ("only at the office", "for this project").
    #[serde(default)]
    pub applicability: Option<String>,
    /// Confidence in the fact as recorded. `None` means unknown, not zero.
    #[serde(default)]
    pub confidence: Option<f64>,
    pub scope: String,
    pub record_revision: u64,
    pub created_at_ms: i64,
    pub updated_commit_seq: Option<u64>,
    /// Semantic-forget flag: a forgotten entry is invisible to
    /// default search/list but the original text stays readable and the row
    /// is never physically removed by this path.
    #[serde(default)]
    pub deleted: bool,
    /// The entry that replaced this one (supersession). A
    /// superseded entry stays readable but is no longer a current fact.
    #[serde(default)]
    pub superseded_by: Option<EntityId>,
    /// The entry this one replaced.
    #[serde(default)]
    pub supersedes: Option<EntityId>,
    /// Commit of the Git knowledge repository that holds the text form of
    /// this entry. `None` means the text is not in Git yet.
    #[serde(default)]
    pub git_commit: Option<String>,
    /// Path of the text form inside the knowledge repository.
    #[serde(default)]
    pub git_path: Option<String>,
}

impl MemoryEntry {
    pub fn new(agent_id: EntityId, content: impl Into<String>) -> Self {
        Self {
            entry_id: EntityId::new(),
            agent_id,
            kind: "note".to_string(),
            content: content.into(),
            source: None,
            source_ref: None,
            applicability: None,
            confidence: None,
            scope: "personal".to_string(),
            record_revision: 0,
            created_at_ms: Utc::now().timestamp_millis(),
            updated_commit_seq: None,
            deleted: false,
            superseded_by: None,
            supersedes: None,
            git_commit: None,
            git_path: None,
        }
    }
}

/// Durable intent row (`state` = accepted | committed | failed).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryIntentRecord {
    pub intent_id: EntityId,
    pub agent_id: EntityId,
    /// The operation this request performs. It is one of the operations the
    /// store settles (`save` | `correct` | `forget` | `recall` | `reflect`)
    /// and is distinct from the knowledge kind of the produced entry, which
    /// stays the open vocabulary.
    pub kind: String,
    /// The open knowledge kind requested for the produced entry.
    #[serde(default = "default_knowledge_kind")]
    pub knowledge_kind: String,
    pub scope: String,
    pub content: String,
    pub content_ref: Option<String>,
    pub entry_id: Option<EntityId>,
    /// The entry this request replaces (operation `correct`). The replaced
    /// entry keeps its text and gains a supersession link.
    #[serde(default)]
    pub supersedes_entry_id: Option<EntityId>,
    /// Where the fact applies; `None` means "not stated".
    #[serde(default)]
    pub applicability: Option<String>,
    /// Confidence in the fact as stated; `None` means unknown.
    #[serde(default)]
    pub confidence: Option<f64>,
    /// The revision the writer expected to base the change on. A different
    /// current revision is a conflict, never a silent overwrite.
    #[serde(default)]
    pub base_revision: Option<u64>,
    /// Caller-owned idempotency identity. Two requests with the same key for
    /// the same agent are one request, whoever retries.
    #[serde(default)]
    pub idempotency_key: Option<String>,
    /// Every provenance reference this request was derived from.
    #[serde(default)]
    pub sources: Vec<String>,
    pub state: String,
    pub reason: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// The default open knowledge kind of a retained fact.
pub fn default_knowledge_kind() -> String {
    "note".to_string()
}

/// Operation kinds of the durable memory request chain.
/// The store treats the operation as an operation, never as a knowledge
/// kind: the knowledge kind of the produced entry remains an open vocabulary.
pub const MEMORY_OP_SAVE: &str = "save";
pub const MEMORY_OP_CORRECT: &str = "correct";
pub const MEMORY_OP_FORGET: &str = "forget";
pub const MEMORY_OP_RECALL: &str = "recall";
pub const MEMORY_OP_REFLECT: &str = "reflect";

/// The operations this store admits as durable memory requests.
///
/// An operation outside this list has no settlement path, so admitting it
/// would leave the request `accepted` forever: no entry, no failure, no
/// owner. Pending enumeration also includes older unsupported requests so
/// the worker can record their failure instead of abandoning them.
pub const SUPPORTED_MEMORY_OP_KINDS: [&str; 5] = [
    MEMORY_OP_SAVE,
    MEMORY_OP_CORRECT,
    MEMORY_OP_FORGET,
    MEMORY_OP_RECALL,
    MEMORY_OP_REFLECT,
];

/// Is this operation part of the durable memory request protocol?
pub fn is_supported_memory_op_kind(kind: &str) -> bool {
    SUPPORTED_MEMORY_OP_KINDS.contains(&kind)
}

/// A memory request as the caller states it. The store admits it once and
/// keeps its identity, so a replay resolves to the same durable request.
#[derive(Debug, Clone)]
pub struct MemoryIntentRequest {
    pub intent_id: EntityId,
    pub agent_id: EntityId,
    /// The operation: save | correct | forget | recall | reflect.
    pub operation: String,
    /// The open knowledge kind of the produced entry.
    pub knowledge_kind: String,
    pub scope: String,
    pub content: String,
    pub content_ref: Option<ObjectRef>,
    /// The entry this request produces (or, for `forget`, retires).
    pub entry_id: Option<EntityId>,
    /// The entry a `correct` replaces.
    pub supersedes_entry_id: Option<EntityId>,
    pub applicability: Option<String>,
    pub confidence: Option<f64>,
    pub base_revision: Option<u64>,
    pub idempotency_key: Option<String>,
    pub sources: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct MemoryIntentBinding {
    schema_version: u32,
    content_ref: Option<ObjectRef>,
}

pub(crate) fn same_memory_object(left: Option<&ObjectRef>, right: Option<&ObjectRef>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => {
            // Content identity only. A locator names a place on THIS node and
            // the store namespace names the backend that holds it ("local"
            // here, "replicated" on the peer), so neither may decide whether
            // two nodes describe the same bytes.
            left.digest == right.digest && left.bytes == right.bytes
                && left.media_type == right.media_type && left.codec == right.codec
        }
        _ => false,
    }
}

/// The node-independent tail of a CAS locator: `<ab>/<cd>/<hex>`.
///
/// A locator names a place on one node (`file:///node-a/cas/ab/cd/<hex>`), so
/// comparing whole locator strings across nodes reports a conflict for
/// identical content. The content-addressed tail is the same everywhere.
pub(crate) fn portable_locator(locator: &str) -> &str {
    let mut segments: Vec<&str> = locator.split('/').collect();
    if segments.len() < 3 {
        return locator;
    }
    let digest = segments[segments.len() - 1];
    let shard = segments[segments.len() - 2];
    let parent = segments[segments.len() - 3];
    let is_digest = digest.len() == 64
        && digest.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c));
    let is_shard = shard.len() == 2 && shard.chars().all(|c| c.is_ascii_hexdigit());
    let is_parent = parent.len() == 2 && parent.chars().all(|c| c.is_ascii_hexdigit());
    if !(is_digest && is_shard && is_parent) {
        // An unknown locator shape keeps its literal form: two different
        // unknown shapes are never silently equated.
        return locator;
    }
    let mut tail_start = locator.len();
    for _ in 0..3 {
        match locator[..tail_start].rfind('/') {
            Some(index) => tail_start = index,
            None => return locator,
        }
    }
    &locator[tail_start + 1..]
}

/// Do two locators name the same content, regardless of the node holding it?
pub(crate) fn same_locator(left: Option<&ObjectRef>, right: Option<&str>) -> bool {
    match (left, right) {
        (None, None) => true,
        (Some(left), Some(right)) => portable_locator(&left.locator) == portable_locator(right),
        _ => false,
    }
}

pub(crate) fn memory_binding_matches_locator(data: &str, locator: Option<&str>) -> bool {
    serde_json::from_str::<MemoryIntentBinding>(data).is_ok_and(|binding| {
        binding.schema_version == 1
            && same_locator(binding.content_ref.as_ref(), locator)
    })
}

pub(crate) fn same_memory_bindings(left: &str, right: &str) -> bool {
    match (serde_json::from_str::<MemoryIntentBinding>(left), serde_json::from_str::<MemoryIntentBinding>(right)) {
        (Ok(left), Ok(right)) if left.schema_version == 1 && right.schema_version == 1 =>
            same_memory_object(left.content_ref.as_ref(), right.content_ref.as_ref()),
        _ => false,
    }
}

/// The inner option is the supplied object reference; the outer option records
/// whether an exact reference binding was retained at admission at all.
#[derive(Debug, Clone)]
pub struct StoredMemoryIntent {
    pub record: MemoryIntentRecord,
    pub content_ref: Option<Option<ObjectRef>>,
}

#[derive(Debug, Clone)]
pub enum MemoryIntentAdmission {
    Inserted(StoredMemoryIntent),
    Existing(StoredMemoryIntent),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MemoryIntentFailure {
    Failed,
    AlreadyTerminal(String),
    NotFound,
}

/// The result of committing a memory request.
#[derive(Debug, Clone)]
pub enum MemoryCommitOutcome {
    /// The entry was written and its intent is committed. `superseded` names
    /// the entry this one replaced, if any.
    Committed {
        receipt: CommitReceipt,
        entry: MemoryEntry,
        superseded: Option<EntityId>,
    },
    /// The request conflicts with the current durable state. Nothing was
    /// written: the current entry keeps its text and the request keeps its
    /// own claim, so the subject can adjudicate instead of losing evidence.
    Conflicted { reason: String, current_revision: u64 },
}

impl MemoryIntentRecord {
    pub fn accepted(
        intent_id: EntityId,
        agent_id: EntityId,
        kind: impl Into<String>,
        scope: impl Into<String>,
        content: impl Into<String>,
        content_ref: Option<String>,
        entry_id: Option<EntityId>,
    ) -> Self {
        Self::accepted_with(
            intent_id,
            agent_id,
            kind,
            scope,
            content,
            content_ref,
            entry_id,
            MemoryRequestDetail::default(),
        )
    }

    /// The full request envelope: knowledge kind, applicability, confidence,
    /// base revision, idempotency identity and provenance.
    #[allow(clippy::too_many_arguments)]
    pub fn accepted_with(
        intent_id: EntityId,
        agent_id: EntityId,
        kind: impl Into<String>,
        scope: impl Into<String>,
        content: impl Into<String>,
        content_ref: Option<String>,
        entry_id: Option<EntityId>,
        detail: MemoryRequestDetail,
    ) -> Self {
        let now = Utc::now().timestamp_millis();
        Self {
            intent_id,
            agent_id,
            kind: kind.into(),
            knowledge_kind: detail.knowledge_kind,
            scope: scope.into(),
            content: content.into(),
            content_ref,
            entry_id,
            supersedes_entry_id: detail.supersedes_entry_id,
            applicability: detail.applicability,
            confidence: detail.confidence,
            base_revision: detail.base_revision,
            idempotency_key: detail.idempotency_key,
            sources: detail.sources,
            state: "accepted".to_string(),
            reason: None,
            created_at_ms: now,
            updated_at_ms: now,
        }
    }

    /// Build the durable record of an admitted request.
    pub fn from_request(request: &MemoryIntentRequest) -> Self {
        Self::accepted_with(
            request.intent_id,
            request.agent_id,
            request.operation.clone(),
            request.scope.clone(),
            request.content.clone(),
            request.content_ref.as_ref().map(|object| object.locator.clone()),
            request.entry_id,
            MemoryRequestDetail {
                knowledge_kind: request.knowledge_kind.clone(),
                supersedes_entry_id: request.supersedes_entry_id,
                applicability: request.applicability.clone(),
                confidence: request.confidence,
                base_revision: request.base_revision,
                idempotency_key: request.idempotency_key.clone(),
                sources: request.sources.clone(),
            },
        )
    }
}

/// The request envelope fields that are not the request identity itself.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryRequestDetail {
    pub knowledge_kind: String,
    pub supersedes_entry_id: Option<EntityId>,
    pub applicability: Option<String>,
    pub confidence: Option<f64>,
    pub base_revision: Option<u64>,
    pub idempotency_key: Option<String>,
    pub sources: Vec<String>,
}

impl Default for MemoryRequestDetail {
    fn default() -> Self {
        MemoryRequestDetail {
            knowledge_kind: default_knowledge_kind(),
            supersedes_entry_id: None,
            applicability: None,
            confidence: None,
            base_revision: None,
            idempotency_key: None,
            sources: Vec::new(),
        }
    }
}

pub(crate) fn read_memory_intent(
    conn: &rusqlite::Connection,
    intent_id: EntityId,
) -> Result<Option<StoredMemoryIntent>, ShenkoError> {
    let row = conn.query_row(
        "SELECT agent_id,kind,scope,content,content_ref,entry_id,state,reason,created_at_ms,updated_at_ms,
                knowledge_kind,applicability,confidence,base_revision,idempotency_key,sources,supersedes_entry_id
         FROM memory_intents WHERE intent_id=?1",
        [intent_id.to_string()],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?,
            r.get::<_, String>(3)?, r.get::<_, Option<String>>(4)?, r.get::<_, Option<String>>(5)?,
            r.get::<_, String>(6)?, r.get::<_, Option<String>>(7)?, r.get::<_, i64>(8)?, r.get::<_, i64>(9)?,
            r.get::<_, Option<String>>(10)?, r.get::<_, Option<String>>(11)?, r.get::<_, Option<f64>>(12)?,
            r.get::<_, Option<i64>>(13)?, r.get::<_, Option<String>>(14)?, r.get::<_, Option<String>>(15)?,
            r.get::<_, Option<String>>(16)?)),
    ).optional().map_err(|e| ShenkoError::storage(e.to_string()))?;
    let Some((agent, kind, scope, content, locator, entry, state, reason, created, updated,
        knowledge_kind, applicability, confidence, base_revision, idempotency_key, sources,
        supersedes_entry_id)) = row else {
        return Ok(None);
    };
    let binding: Option<String> = conn.query_row(
        "SELECT data FROM memory_intent_bindings WHERE intent_id=?1",
        [intent_id.to_string()], |r| r.get(0),
    ).optional().map_err(|e| ShenkoError::storage(e.to_string()))?;
    let content_ref = binding.map(|data| -> Result<Option<ObjectRef>, ShenkoError> {
        let binding: MemoryIntentBinding = serde_json::from_str(&data)
            .map_err(|e| ShenkoError::storage(format!("invalid memory intent binding: {e}")))?;
        if binding.schema_version != 1 {
            return Err(ShenkoError::conflict("unsupported memory intent binding version"));
        }
        if !same_locator(binding.content_ref.as_ref(), locator.as_deref()) {
            return Err(ShenkoError::conflict("memory intent locator and binding differ"));
        }
        Ok(binding.content_ref)
    }).transpose()?;
    Ok(Some(StoredMemoryIntent {
        record: MemoryIntentRecord {
            intent_id,
            agent_id: agent.parse().map_err(|e| ShenkoError::storage(format!("invalid memory agent id: {e}")))?,
            kind,
            knowledge_kind: knowledge_kind.unwrap_or_else(default_knowledge_kind),
            scope, content, content_ref: locator,
            entry_id: entry.map(|id| id.parse().map_err(|e| ShenkoError::storage(format!("invalid memory entry id: {e}")))).transpose()?,
            supersedes_entry_id: supersedes_entry_id
                .map(|id| id.parse().map_err(|e| ShenkoError::storage(format!("invalid memory supersedes id: {e}"))))
                .transpose()?,
            applicability,
            confidence,
            base_revision: base_revision.map(|value| value.max(0) as u64),
            idempotency_key,
            sources: sources
                .map(|raw| serde_json::from_str::<Vec<String>>(&raw))
                .transpose()
                .map_err(|e| ShenkoError::storage(format!("invalid memory intent sources: {e}")))?
                .unwrap_or_default(),
            state, reason, created_at_ms: created, updated_at_ms: updated,
        },
        content_ref,
    }))
}

fn memory_storage_failure(error: &ShenkoError) -> bool {
    matches!(error, ShenkoError::Storage(_) | ShenkoError::Io(_) | ShenkoError::Serde(_))
}

impl Store {
    /// Insert a memory entry and record the commit in the ledger commit log.
    pub fn insert_memory_entry(&self, entry: &MemoryEntry) -> Result<CommitReceipt, ShenkoError> {
        self.commit_entry(entry, None)
    }

    /// Atomically insert the entry produced by an intent and mark that intent
    /// committed. One ledger commit covers both facts. A request whose base
    /// revision no longer matches the current state ends as `conflicted`
    /// instead of overwriting another writer's fact.
    pub fn commit_memory_intent(
        &self,
        entry: &MemoryEntry,
        intent_id: EntityId,
    ) -> Result<MemoryCommitOutcome, ShenkoError> {
        self.ledger.with_mutation(
            || self.commit_entry_outcome(entry, Some(intent_id)),
            memory_storage_failure,
        )
    }

    /// Atomically mark the entry a `forget` intent is bound to as deleted
    /// and mark that intent committed (semantic forget).
    ///
    /// This is *not* an erase: the row, its original text and its
    /// provenance stay durable and readable through
    /// [`Store::memory_entry`], while `search_memory`/`list_memory` stop
    /// surfacing it. A replay after commit reports the entry already
    /// forgotten instead of redoing the decision. A missing or foreign
    /// target refuses the commit and leaves the intent `accepted` and
    /// retryable: the entry may still arrive through replication, and the
    /// refusal is never mistaken for a settled request.
    pub fn commit_memory_forget(
        &self,
        intent_id: EntityId,
    ) -> Result<CommitReceipt, ShenkoError> {
        self.ledger
            .with_mutation(|| self.try_commit_forget(intent_id), memory_storage_failure)
    }

    fn try_commit_forget(
        &self,
        intent_id: EntityId,
    ) -> Result<CommitReceipt, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| ShenkoError::storage(e.to_string()))?;

        let stored = read_memory_intent(&tx, intent_id)?
            .ok_or_else(|| ShenkoError::not_found("memory intent"))?;
        let request = &stored.record;
        if request.state != "accepted" || request.kind != "forget" {
            return Err(ShenkoError::conflict("memory forget intent is terminal or not a forget"));
        }
        let target = request
            .entry_id
            .ok_or_else(|| ShenkoError::conflict("memory forget intent has no target entry"))?;

        // A semantic forget may only retire an entry owned by the same agent
        // that made the request; it is never a cross-agent delete channel.
        let (owner, revision): (String, i64) = tx
            .query_row(
                "SELECT agent_id, record_revision FROM memory_entries WHERE entry_id=?1",
                [target.to_string()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| ShenkoError::storage(e.to_string()))?
            .ok_or_else(|| ShenkoError::not_found("memory forget target entry"))?;
        if owner != request.agent_id.to_string() {
            return Err(ShenkoError::conflict("memory forget target belongs to another agent"));
        }

        let seq = self.ledger.allocate_seq(&tx)?;
        tx.execute(
            "UPDATE memory_entries SET deleted=1, record_revision=?2, \
             updated_commit_seq=?3, updated_at=datetime('now') WHERE entry_id=?1",
            params![target.to_string(), revision.max(0) + 1, seq.0 as i64],
        )
        .map_err(|e| ShenkoError::storage(e.to_string()))?;
        let changed = tx
            .execute(
                "UPDATE memory_intents SET state='committed',reason=NULL,updated_at_ms=?2 \
                 WHERE intent_id=?1 AND state='accepted'",
                params![intent_id.to_string(), Utc::now().timestamp_millis()],
            )
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        if changed != 1 {
            return Err(ShenkoError::conflict("memory intent changed during commit"));
        }

        tx.execute(
            "INSERT INTO commit_log (ledger_id, seq, incarnation, entity_count)
             VALUES (?1,?2,?3,1)",
            params![
                self.ledger.ledger_id().to_string(),
                seq.0 as i64,
                self.capabilities.incarnation.to_string(),
            ],
        )
        .map_err(|e| ShenkoError::storage(e.to_string()))?;

        tx.commit()
            .map_err(|e| ShenkoError::storage(e.to_string()))?;

        Ok(CommitReceipt {
            commit_ref: CommitRef::new(self.ledger.ledger_id(), seq),
            durability_profile: DurabilityProfile::PowerLossLocal,
            store_incarnation: self.capabilities.incarnation,
            updated: vec![UpdatedEntity {
                entity_id: target,
                record_revision: RecordRevision((revision.max(0) + 1) as u64),
            }],
            sealed_objects: Vec::new(),
        })
    }

    fn commit_entry(
        &self,
        entry: &MemoryEntry,
        intent_id: Option<EntityId>,
    ) -> Result<CommitReceipt, ShenkoError> {
        self.ledger
            .with_mutation(|| self.try_commit_entry(entry, intent_id), memory_storage_failure)
    }

    fn try_commit_entry(
        &self,
        entry: &MemoryEntry,
        intent_id: Option<EntityId>,
    ) -> Result<CommitReceipt, ShenkoError> {
        match self.commit_entry_outcome(entry, intent_id)? {
            MemoryCommitOutcome::Committed { receipt, .. } => Ok(receipt),
            MemoryCommitOutcome::Conflicted { reason, .. } => {
                Err(ShenkoError::conflict(format!("memory request conflicts: {reason}")))
            }
        }
    }

    /// Commit the entry an admitted request produced.
    ///
    /// The outcome separates the two results: a commit
    /// and a conflict. A conflict is a durable fact of its own — the request
    /// keeps both sides of the disagreement (the current entry stays exactly
    /// as it was, the request keeps its own text) and the intent ends in the
    /// `conflicted` state instead of pretending it was remembered.
    fn commit_entry_outcome(
        &self,
        entry: &MemoryEntry,
        intent_id: Option<EntityId>,
    ) -> Result<MemoryCommitOutcome, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        let seq = self.ledger.allocate_seq(&tx)?;

        if let Some(intent_id) = intent_id {
            let stored = read_memory_intent(&tx, intent_id)?
                .ok_or_else(|| ShenkoError::not_found("memory intent"))?;
            let request = &stored.record;
            if request.state != "accepted" {
                return Err(ShenkoError::conflict("memory intent is terminal"));
            }
            // The base revision is the revision the writer read before it
            // formed the request. A different current revision means another
            // writer changed the same fact first: the request is conflicting,
            // not stale-but-writable.
            if let Some(expected) = request.base_revision {
                let current = Self::memory_entry_revision(&tx, request.supersedes_entry_id)
                    .or_else(|| Self::memory_entry_revision(&tx, Some(entry.entry_id)))
                    .unwrap_or(0);
                if current != expected {
                    let reason = format!(
                        "base revision {expected} does not match the current revision {current}"
                    );
                    let changed = tx.execute(
                        "UPDATE memory_intents SET state='conflicted',reason=?2,updated_at_ms=?3
                         WHERE intent_id=?1 AND state='accepted'",
                        params![intent_id.to_string(), reason.clone(), Utc::now().timestamp_millis()],
                    )
                    .map_err(|e| ShenkoError::storage(e.to_string()))?;
                    if changed != 1 {
                        return Err(ShenkoError::conflict("memory intent changed during commit"));
                    }
                    tx.execute(
                        "INSERT INTO commit_log (ledger_id, seq, incarnation, entity_count)
                         VALUES (?1,?2,?3,1)",
                        params![
                            self.ledger.ledger_id().to_string(),
                            seq.0 as i64,
                            self.capabilities.incarnation.to_string(),
                        ],
                    )
                    .map_err(|e| ShenkoError::storage(e.to_string()))?;
                    tx.commit()
                        .map_err(|e| ShenkoError::storage(e.to_string()))?;
                    return Ok(MemoryCommitOutcome::Conflicted { reason, current_revision: current });
                }
            }
        }

        let superseded = Self::write_memory_entry(&tx, entry, intent_id, seq)?;

        tx.execute(
            "INSERT INTO commit_log (ledger_id, seq, incarnation, entity_count)
             VALUES (?1,?2,?3,1)",
            params![
                self.ledger.ledger_id().to_string(),
                seq.0 as i64,
                self.capabilities.incarnation.to_string(),
            ],
        )
        .map_err(|e| ShenkoError::storage(e.to_string()))?;

        tx.commit()
            .map_err(|e| ShenkoError::storage(e.to_string()))?;

        Ok(MemoryCommitOutcome::Committed {
            receipt: CommitReceipt {
                commit_ref: CommitRef::new(self.ledger.ledger_id(), seq),
                durability_profile: DurabilityProfile::PowerLossLocal,
                store_incarnation: self.capabilities.incarnation,
                updated: vec![UpdatedEntity {
                    entity_id: entry.entry_id,
                    record_revision: RecordRevision(entry.record_revision),
                }],
                sealed_objects: Vec::new(),
            },
            entry: entry.clone(),
            superseded,
        })
    }

    /// The current revision of a stored entry, if it exists.
    fn memory_entry_revision(
        tx: &rusqlite::Transaction<'_>,
        entry_id: Option<EntityId>,
    ) -> Option<u64> {
        let entry_id = entry_id?;
        tx.query_row(
            "SELECT record_revision FROM memory_entries WHERE entry_id=?1",
            [entry_id.to_string()],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .ok()
        .flatten()
        .map(|revision| revision.max(0) as u64)
    }

    /// Write the entry of an admitted request.
    ///
    /// The write is a true upsert, not `INSERT OR REPLACE`: REPLACE deletes
    /// the conflicting row without firing DELETE triggers (unless
    /// `recursive_triggers` is on), which would leave the old text in the
    /// FTS index as a stale orphan. DO UPDATE fires the update trigger and
    /// keeps the rowid stable.
    ///
    /// Two facts are monotonic here: a forgotten entry keeps its tombstone
    /// and a superseded entry keeps its supersession. A later write can
    /// therefore never resurrect a retired fact or silently un-supersede a
    /// replaced one.
    pub(crate) fn write_memory_entry(
        tx: &rusqlite::Transaction<'_>,
        entry: &MemoryEntry,
        intent_id: Option<EntityId>,
        seq: shenko_types::ids::LedgerSeq,
    ) -> Result<Option<EntityId>, ShenkoError> {
        let mut superseded = None;
        if let Some(intent_id) = intent_id {
            let stored = read_memory_intent(tx, intent_id)?
                .ok_or_else(|| ShenkoError::not_found("memory intent"))?;
            let request = &stored.record;
            if !matches!(request.kind.as_str(), MEMORY_OP_SAVE | MEMORY_OP_CORRECT | MEMORY_OP_REFLECT) {
                return Err(ShenkoError::conflict("memory operation does not produce an entry"));
            }
            if request.state != "accepted" || request.agent_id != entry.agent_id
                || request.entry_id != Some(entry.entry_id)
                || request.knowledge_kind != entry.kind
                || request.scope != entry.scope
            {
                return Err(ShenkoError::conflict("memory intent is terminal or entry binding differs"));
            }
            if !request.content.is_empty() || request.content_ref.is_none() {
                if request.content != entry.content {
                    return Err(ShenkoError::conflict("memory entry content differs from accepted intent"));
                }
            } else {
                let object = stored.content_ref.as_ref().and_then(Option::as_ref)
                    .ok_or_else(|| ShenkoError::conflict("legacy memory content identity is unavailable"))?;
                if object.bytes != entry.content.len() as u64
                    || object.digest != shenko_types::object::Digest::blake3(entry.content.as_bytes())
                {
                    return Err(ShenkoError::conflict("memory entry content differs from the accepted object"));
                }
            }
            // The request may replace an earlier statement of the same fact.
            // The replaced entry keeps its text and gains the supersession
            // link; it is never rewritten and never deleted here.
            if let Some(previous) = request.supersedes_entry_id {
                let (owner, deleted, replaced_by): (String, i64, Option<String>) = tx
                    .query_row(
                        "SELECT agent_id, deleted, superseded_by FROM memory_entries WHERE entry_id=?1",
                        [previous.to_string()],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()
                    .map_err(|e| ShenkoError::storage(e.to_string()))?
                    .ok_or_else(|| ShenkoError::not_found("memory superseded entry"))?;
                if owner != request.agent_id.to_string() {
                    return Err(ShenkoError::conflict("memory superseded entry belongs to another agent"));
                }
                if deleted != 0 {
                    return Err(ShenkoError::conflict("memory superseded entry is retired"));
                }
                if let Some(existing) = replaced_by {
                    if existing != entry.entry_id.to_string() {
                        return Err(ShenkoError::conflict("memory entry was already superseded by another fact"));
                    }
                } else {
                    tx.execute(
                        "UPDATE memory_entries SET superseded_by=?2, record_revision=record_revision+1,
                         updated_commit_seq=?3, updated_at=datetime('now') WHERE entry_id=?1",
                        params![previous.to_string(), entry.entry_id.to_string(), seq.0 as i64],
                    )
                    .map_err(|e| ShenkoError::storage(e.to_string()))?;
                    superseded = Some(previous);
                }
            }
            let changed = tx.execute(
                "UPDATE memory_intents SET state='committed',reason=NULL,updated_at_ms=?2
                 WHERE intent_id=?1 AND state='accepted'",
                params![intent_id.to_string(), Utc::now().timestamp_millis()],
            ).map_err(|e| ShenkoError::storage(e.to_string()))?;
            if changed != 1 {
                return Err(ShenkoError::conflict("memory intent changed during commit"));
            }
        }
        // A true upsert, not INSERT OR REPLACE: REPLACE deletes the conflicting
        // row without firing DELETE triggers (unless recursive_triggers is on),
        // which would leave the old text in the FTS index as a stale orphan.
        // DO UPDATE fires the update trigger and keeps the rowid stable.
        // `deleted` and `superseded_by` are monotonic: a forgotten entry keeps
        // its tombstone, a superseded entry keeps its supersession, and an
        // imported tombstone is never silently resurrected.
        tx.execute(
            "INSERT INTO memory_entries
             (entry_id, agent_id, kind, content, source, source_ref, applicability, confidence,
              scope, record_revision, created_at_ms, updated_commit_seq, updated_at, deleted,
              superseded_by, supersedes, git_commit, git_path)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,datetime('now'),?13,?14,?15,?16,?17)
             ON CONFLICT(entry_id) DO UPDATE SET
                agent_id = excluded.agent_id,
                kind = excluded.kind,
                content = excluded.content,
                source = excluded.source,
                source_ref = excluded.source_ref,
                applicability = excluded.applicability,
                confidence = excluded.confidence,
                scope = excluded.scope,
                record_revision = excluded.record_revision,
                created_at_ms = excluded.created_at_ms,
                updated_commit_seq = excluded.updated_commit_seq,
                updated_at = datetime('now'),
                deleted = MAX(memory_entries.deleted, excluded.deleted),
                superseded_by = COALESCE(memory_entries.superseded_by, excluded.superseded_by),
                supersedes = COALESCE(memory_entries.supersedes, excluded.supersedes),
                git_commit = COALESCE(excluded.git_commit, memory_entries.git_commit),
                git_path = COALESCE(excluded.git_path, memory_entries.git_path)",
            params![
                entry.entry_id.to_string(),
                entry.agent_id.to_string(),
                entry.kind,
                entry.content,
                entry.source,
                entry.source_ref,
                entry.applicability,
                entry.confidence,
                entry.scope,
                entry.record_revision as i64,
                entry.created_at_ms,
                seq.0 as i64,
                entry.deleted as i64,
                entry.superseded_by.map(|id| id.to_string()),
                entry.supersedes.map(|id| id.to_string()),
                entry.git_commit,
                entry.git_path,
            ],
        )
        .map_err(|e| ShenkoError::storage(e.to_string()))?;

        Ok(superseded)
    }

    /// Admit the exact request once. A replay returns the original binding and
    /// state; a different request with the same identity cannot replace it.
    pub fn admit_memory_intent(
        &self,
        rec: &MemoryIntentRecord,
        content_ref: Option<&ObjectRef>,
    ) -> Result<MemoryIntentAdmission, ShenkoError> {
        self.ledger.with_mutation(
            || self.try_admit_memory_intent(rec, content_ref),
            memory_storage_failure,
        )
    }

    fn try_admit_memory_intent(
        &self,
        rec: &MemoryIntentRecord,
        content_ref: Option<&ObjectRef>,
    ) -> Result<MemoryIntentAdmission, ShenkoError> {
        // An operation no worker can settle is refused HERE, before any
        // durable state exists: an admitted request that nothing owns would
        // stay `accepted` forever, with no entry, no failure and no owner.
        if !is_supported_memory_op_kind(&rec.kind) {
            return Err(ShenkoError::conflict(format!(
                "unsupported memory intent kind: {}",
                rec.kind
            )));
        }
        if rec.state != "accepted" || rec.reason.is_some() || rec.entry_id.is_none()
            || !same_locator(content_ref, rec.content_ref.as_deref())
        {
            return Err(ShenkoError::conflict("invalid memory intent admission"));
        }
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        if let Some(existing) = read_memory_intent(&tx, rec.intent_id)? {
            let original = &existing.record;
            if original.content_ref.is_some() && existing.content_ref.is_none() {
                return Err(ShenkoError::conflict("legacy memory reference identity is unavailable"));
            }
            let same_reference = match existing.content_ref.as_ref() {
                Some(stored) => same_memory_object(stored.as_ref(), content_ref),
                None => content_ref.is_none(),
            };
            if original.agent_id != rec.agent_id || original.kind != rec.kind
                || original.knowledge_kind != rec.knowledge_kind
                || original.scope != rec.scope || original.content != rec.content
                || original.applicability != rec.applicability
                || original.confidence != rec.confidence
                || original.base_revision != rec.base_revision
                || original.sources != rec.sources
                || original.supersedes_entry_id != rec.supersedes_entry_id
                || !same_reference
            {
                return Err(ShenkoError::conflict("memory intent identity has different input"));
            }
            return Ok(MemoryIntentAdmission::Existing(existing));
        }
        // An explicit idempotency key names one request for one agent. A
        // retry with the same key resolves to the original request instead
        // of writing a second memory.
        if let Some(key) = rec.idempotency_key.as_ref().filter(|key| !key.is_empty()) {
            let existing: Option<String> = tx
                .query_row(
                    "SELECT intent_id FROM memory_intents
                     WHERE agent_id=?1 AND idempotency_key=?2 AND state!='failed'
                     ORDER BY created_at_ms LIMIT 1",
                    params![rec.agent_id.to_string(), key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| ShenkoError::storage(e.to_string()))?;
            if let Some(intent_id) = existing {
                let id = intent_id
                    .parse()
                    .map_err(|e| ShenkoError::storage(format!("invalid memory intent id: {e}")))?;
                let stored = read_memory_intent(&tx, id)?
                    .ok_or_else(|| ShenkoError::not_found("memory intent"))?;
                let original = &stored.record;
                let same_reference = match stored.content_ref.as_ref() {
                    Some(stored_ref) => same_memory_object(stored_ref.as_ref(), content_ref),
                    None => content_ref.is_none(),
                };
                if original.agent_id != rec.agent_id || original.kind != rec.kind
                    || original.knowledge_kind != rec.knowledge_kind
                    || original.scope != rec.scope || original.content != rec.content
                    || original.applicability != rec.applicability
                    || original.confidence != rec.confidence
                    || original.sources != rec.sources
                    || !same_reference
                {
                    return Err(ShenkoError::conflict(
                        "memory idempotency key is bound to a different request",
                    ));
                }
                return Ok(MemoryIntentAdmission::Existing(stored));
            }
        }
        tx.execute(
            "INSERT INTO memory_intents
             (intent_id,agent_id,kind,knowledge_kind,scope,content,content_ref,entry_id,
              supersedes_entry_id,applicability,confidence,base_revision,idempotency_key,sources,
              state,reason,created_at_ms,updated_at_ms)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,?17,?18)",
            params![
                rec.intent_id.to_string(), rec.agent_id.to_string(), rec.kind,
                rec.knowledge_kind, rec.scope, rec.content, rec.content_ref,
                rec.entry_id.map(|id| id.to_string()),
                rec.supersedes_entry_id.map(|id| id.to_string()),
                rec.applicability, rec.confidence,
                rec.base_revision.map(|value| value as i64),
                rec.idempotency_key,
                serde_json::to_string(&rec.sources).map_err(|e| ShenkoError::storage(e.to_string()))?,
                rec.state, rec.reason, rec.created_at_ms, rec.updated_at_ms,
            ],
        ).map_err(|e| ShenkoError::storage(e.to_string()))?;
        let binding = MemoryIntentBinding { schema_version: 1, content_ref: content_ref.cloned() };
        tx.execute("INSERT INTO memory_intent_bindings(intent_id,data) VALUES(?1,?2)",
            params![rec.intent_id.to_string(), serde_json::to_string(&binding)?],
        ).map_err(|e| ShenkoError::storage(e.to_string()))?;
        tx.commit().map_err(|e| ShenkoError::storage(e.to_string()))?;
        Ok(MemoryIntentAdmission::Inserted(StoredMemoryIntent {
            record: rec.clone(), content_ref: Some(content_ref.cloned()),
        }))
    }

    /// Read the durable request and its exact binding, if retained.
    pub fn memory_intent(&self, id: EntityId) -> Result<Option<StoredMemoryIntent>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        read_memory_intent(&conn, id)
    }

    /// List durable memory intents for one subject, newest updated first.
    /// Optional `states` and `scopes` predicates are applied in SQL before LIMIT.
    pub fn list_memory_intents(
        &self,
        agent_id: EntityId,
        states: &[String],
        scopes: &[String],
        limit: usize,
    ) -> Result<Vec<MemoryIntentRecord>, ShenkoError> {
        let mut predicates = vec!["agent_id = ?".to_string()];
        let mut values: Vec<Value> = vec![agent_id.to_string().into()];
        for (column, selected) in [("state", states), ("scope", scopes)] {
            if !selected.is_empty() {
                let placeholders = vec!["?"; selected.len()].join(",");
                predicates.push(format!("{column} IN ({placeholders})"));
                values.extend(selected.iter().cloned().map(Value::from));
            }
        }
        let limit = i64::try_from(limit.clamp(1, 500)).unwrap_or(500);
        values.push(limit.into());
        let sql = format!(
            "SELECT intent_id, agent_id, kind, scope, content, content_ref, entry_id, state, reason,
                    created_at_ms, updated_at_ms, knowledge_kind, applicability, confidence,
                    base_revision, idempotency_key, sources, supersedes_entry_id
             FROM memory_intents
             WHERE {}
             ORDER BY updated_at_ms DESC, created_at_ms DESC, intent_id DESC
             LIMIT ?",
            predicates.join(" AND ")
        );
        let conn = self.ledger.conn.lock();
        let mut stmt = conn.prepare(&sql).map_err(|e| ShenkoError::storage(e.to_string()))?;
        let raw_rows = stmt
            .query_map(params_from_iter(values), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, String>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, i64>(10)?,
                    r.get::<_, Option<String>>(11)?,
                    r.get::<_, Option<String>>(12)?,
                    r.get::<_, Option<f64>>(13)?,
                    r.get::<_, Option<i64>>(14)?,
                    r.get::<_, Option<String>>(15)?,
                    r.get::<_, Option<String>>(16)?,
                    r.get::<_, Option<String>>(17)?,
                ))
            })
            .map_err(|e| ShenkoError::storage(e.to_string()))?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        raw_rows
            .into_iter()
            .map(
                |(
                    intent_id,
                    agent,
                    kind,
                    scope,
                    content,
                    content_ref,
                    entry_id,
                    state,
                    reason,
                    created_at_ms,
                    updated_at_ms,
                    knowledge_kind,
                    applicability,
                    confidence,
                    base_revision,
                    idempotency_key,
                    sources,
                    supersedes_entry_id,
                )| {
                    Ok(MemoryIntentRecord {
                        intent_id: intent_id.parse().map_err(|e| {
                            ShenkoError::storage(format!("invalid memory intent id: {e}"))
                        })?,
                        agent_id: agent.parse().map_err(|e| {
                            ShenkoError::storage(format!("invalid memory agent id: {e}"))
                        })?,
                        kind,
                        knowledge_kind: knowledge_kind.unwrap_or_else(default_knowledge_kind),
                        scope,
                        content,
                        content_ref,
                        entry_id: entry_id
                            .map(|id| {
                                id.parse().map_err(|e| {
                                    ShenkoError::storage(format!("invalid memory entry id: {e}"))
                                })
                            })
                            .transpose()?,
                        supersedes_entry_id: supersedes_entry_id
                            .map(|id| {
                                id.parse().map_err(|e| {
                                    ShenkoError::storage(format!(
                                        "invalid memory supersedes id: {e}"
                                    ))
                                })
                            })
                            .transpose()?,
                        applicability,
                        confidence,
                        base_revision: base_revision.map(|v| v.max(0) as u64),
                        idempotency_key,
                        sources: sources
                            .map(|raw| serde_json::from_str::<Vec<String>>(&raw))
                            .transpose()
                            .map_err(|e| {
                                ShenkoError::storage(format!("invalid memory intent sources: {e}"))
                            })?
                            .unwrap_or_default(),
                        state,
                        reason,
                        created_at_ms,
                        updated_at_ms,
                    })
                },
            )
            .collect()
    }

    /// Exact durable counts of memory entries and intent lifecycle states for one subject.
    pub fn memory_summary_counts(
        &self,
        agent_id: EntityId,
    ) -> Result<MemorySummaryCounts, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let agent = agent_id.to_string();
        let (live_entries, retired_entries): (i64, i64) = conn
            .query_row(
                "SELECT
                     COALESCE(SUM(CASE WHEN deleted = 0 AND superseded_by IS NULL THEN 1 ELSE 0 END), 0),
                     COALESCE(SUM(CASE WHEN deleted != 0 OR superseded_by IS NOT NULL THEN 1 ELSE 0 END), 0)
                 FROM memory_entries
                 WHERE agent_id = ?1",
                [&agent],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        let mut counts = MemorySummaryCounts {
            live_entries: usize::try_from(live_entries.max(0)).unwrap_or(0),
            retired_entries: usize::try_from(retired_entries.max(0)).unwrap_or(0),
            ..MemorySummaryCounts::default()
        };
        let mut stmt = conn
            .prepare("SELECT state, COUNT(*) FROM memory_intents WHERE agent_id = ?1 GROUP BY state")
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        let rows = stmt
            .query_map([&agent], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        for row in rows {
            let (state, count) = row.map_err(|e| ShenkoError::storage(e.to_string()))?;
            let n = usize::try_from(count.max(0)).unwrap_or(0);
            match state.as_str() {
                "accepted" => counts.intents_accepted += n,
                "committed" => counts.intents_committed += n,
                "conflicted" => counts.intents_conflicted += n,
                "failed" => counts.intents_failed += n,
                _ => {}
            }
        }
        Ok(counts)
    }

    /// Enumerate this consumer's accepted library intents, including older
    /// unsupported operations whose failure still needs settlement.
    /// Subject-owned intents are settled by their own dispatcher.
    pub fn pending_library_memory_intents(&self, agent_id: EntityId, limit: usize) -> Result<Vec<EntityId>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn.prepare(
            "SELECT intent_id FROM memory_intents m WHERE m.agent_id=?1 AND m.state='accepted'
             AND NOT EXISTS (SELECT 1 FROM subject_intents s WHERE s.intent_id=m.intent_id AND s.kind='memory')
             ORDER BY m.created_at_ms,m.intent_id LIMIT ?2",
        ).map_err(|e| ShenkoError::storage(e.to_string()))?;
        let limit = i64::try_from(limit).map_err(|_| ShenkoError::conflict("memory intent limit exceeds SQLite range"))?;
        let rows = stmt.query_map(params![agent_id.to_string(), limit], |r| r.get::<_, String>(0))
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        rows.map(|row| row.map_err(|e| ShenkoError::storage(e.to_string()))?
            .parse().map_err(|e| ShenkoError::storage(format!("invalid memory intent id: {e}"))))
            .collect()
    }

    /// Current durable state of an intent, if present.
    pub fn memory_intent_state(&self, intent_id: EntityId) -> Result<Option<String>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        match conn.query_row(
            "SELECT state FROM memory_intents WHERE intent_id=?1",
            [intent_id.to_string()],
            |r| r.get::<_, String>(0),
        ) {
            Ok(state) => Ok(Some(state)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(ShenkoError::storage(e.to_string())),
        }
    }

    /// Fail only an accepted intent; a late worker cannot overwrite a terminal fact.
    pub fn fail_memory_intent(&self, intent_id: EntityId, reason: &str) -> Result<MemoryIntentFailure, ShenkoError> {
        self.ledger.with_mutation(
            || self.try_fail_memory_intent(intent_id, reason),
            memory_storage_failure,
        )
    }

    fn try_fail_memory_intent(&self, intent_id: EntityId, reason: &str) -> Result<MemoryIntentFailure, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        let changed = tx.execute(
            "UPDATE memory_intents
                SET state='failed', reason=?2, updated_at_ms=?3
              WHERE intent_id=?1 AND state='accepted'",
            params![intent_id.to_string(), reason, Utc::now().timestamp_millis(),],
        ).map_err(|e| ShenkoError::storage(e.to_string()))?;
        if changed == 1 {
            tx.commit().map_err(|e| ShenkoError::storage(e.to_string()))?;
            return Ok(MemoryIntentFailure::Failed);
        }
        match read_memory_intent(&tx, intent_id)? {
            Some(record) if record.record.state == "committed" || record.record.state == "failed" =>
                Ok(MemoryIntentFailure::AlreadyTerminal(record.record.state)),
            None => Ok(MemoryIntentFailure::NotFound),
            Some(_) => Err(ShenkoError::conflict("memory intent has an unsupported state")),
        }
    }

    /// Search memory content.
    ///
    /// The live set is what default recall surfaces: neither semantically
    /// forgotten nor superseded entries. Use [`Store::search_memory_including_retired`]
    /// for an audit read that keeps tombstones and supersession status.
    ///
    /// 多词先取交集，无交集时按命中词数排序。双引号中的短语按原文匹配。
    /// 单个非中文词保留 FTS5，索引不可用时回退到字面匹配。
    pub fn search_memory(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, ShenkoError> {
        self.search_memory_with(query, limit, false)
    }

    /// Search every stored entry, including semantically forgotten and
    /// superseded ones. Results keep their `deleted` / `superseded_by`
    /// status so the caller can tell an outdated fact from a current one.
    pub fn search_memory_including_retired(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, ShenkoError> {
        self.search_memory_with(query, limit, true)
    }

    fn search_memory_with(
        &self,
        query: &str,
        limit: usize,
        including_retired: bool,
    ) -> Result<Vec<MemoryEntry>, ShenkoError> {
        if query.trim().is_empty() { return Ok(Vec::new()); }
        self.query_memory(Some(query), &MemoryQueryFilter {
            include_retired: including_retired, ..Default::default()
        }, limit)
    }

    /// Scoped recall, or newest matching entries when `text` is absent/blank.
    /// Forgotten and superseded facts are both included by `include_retired`.
    pub fn query_memory(
        &self,
        text: Option<&str>,
        filter: &MemoryQueryFilter<'_>,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, ShenkoError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let Some(query) = text.map(str::trim).filter(|query| !query.is_empty()) else {
            return self.query_memory_entries(None, filter, limit, false);
        };
        let terms = search_terms(query);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let explicit_quoted_phrase =
            query.len() >= 2 && query.starts_with('"') && query.ends_with('"') && terms.len() == 1;
        let sql_hits = if terms.len() == 1 {
            let term = terms[0];
            if !contains_cjk(term) && !query.contains('"') {
                match self.query_memory_entries(Some(term), filter, limit, true) {
                    Ok(entries) if !entries.is_empty() => entries,
                    Ok(_) => self.query_memory_entries(Some(term), filter, limit, false)?,
                    Err(error) => {
                        tracing::debug!(%error, "FTS5 memory search failed; using LIKE fallback");
                        self.query_memory_entries(Some(term), filter, limit, false)?
                    }
                }
            } else {
                self.query_memory_entries(Some(term), filter, limit, false)?
            }
        } else {
            let (predicates, mut values) = memory_filters(filter);
            let ranked = ranked_matches("memory_entries m", "m.rowid", "m.content", &predicates.join(" AND "));
            values.push(search_patterns(&terms)?.into());
            values.push(i64::try_from(limit).unwrap_or(i64::MAX).into());
            let sql = format!("{ranked} SELECT {ENTRY_COLUMNS} FROM matches
                JOIN memory_entries m ON m.rowid = matches.id
                ORDER BY matches.score DESC, m.created_at_ms DESC, m.rowid DESC LIMIT ?");
            self.query_entries(&sql, params_from_iter(values))?
        };
        if !sql_hits.is_empty() || explicit_quoted_phrase || !contains_cjk(query) {
            return Ok(sql_hits);
        }
        // Natural-language / punctuated CJK queries may not match verbatim via
        // SQLite unicode61 FTS5 or whole-query LIKE; scan bounded keyset batches
        // (releasing the ledger lock between batches) and rank via the existing
        // CJK bigram BM25 scorer without altering the database schema.
        self.query_memory_cjk_fallback(query, filter, limit)
    }

    fn query_memory_entries_keyset_batch(
        &self,
        filter: &MemoryQueryFilter<'_>,
        cursor: Option<(i64, i64)>,
        limit: usize,
    ) -> Result<Vec<(i64, MemoryEntry)>, ShenkoError> {
        let (mut predicates, mut values) = memory_filters(filter);
        if let Some((created_at_ms, rowid)) = cursor {
            predicates.push(
                "(m.created_at_ms < ? OR (m.created_at_ms = ? AND m.rowid < ?))".into(),
            );
            values.push(created_at_ms.into());
            values.push(created_at_ms.into());
            values.push(rowid.into());
        }
        values.push(i64::try_from(limit).unwrap_or(i64::MAX).into());
        let sql = format!(
            "SELECT {ENTRY_COLUMNS}, m.rowid FROM memory_entries m WHERE {} ORDER BY m.created_at_ms DESC, m.rowid DESC LIMIT ?",
            predicates.join(" AND ")
        );
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare(&sql)
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        let rows = stmt
            .query_map(params_from_iter(values), |row| {
                let rowid: i64 = row.get(17)?;
                Ok((rowid, row_to_components(row)))
            })
            .map_err(|e| ShenkoError::storage(e.to_string()))?;

        let mut entries = Vec::new();
        for row in rows {
            let (rowid, parts) = row.map_err(|e| ShenkoError::storage(e.to_string()))?;
            entries.push((rowid, parts.into_entry()?));
        }
        Ok(entries)
    }

    fn query_memory_cjk_fallback(
        &self,
        query: &str,
        filter: &MemoryQueryFilter<'_>,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, ShenkoError> {
        let mut candidates = Vec::new();
        let mut cursor: Option<(i64, i64)> = None;
        let mut scanned_bytes = 0usize;
        while candidates.len() < CJK_FALLBACK_MAX_SCAN_ENTRIES
            && scanned_bytes < CJK_FALLBACK_MAX_SCAN_BYTES
        {
            let batch_limit = (CJK_FALLBACK_MAX_SCAN_ENTRIES - candidates.len())
                .min(CJK_FALLBACK_BATCH_SIZE);
            let batch = self.query_memory_entries_keyset_batch(filter, cursor, batch_limit)?;
            let fetched = batch.len();
            if fetched == 0 {
                break;
            }
            for (rowid, entry) in batch {
                cursor = Some((entry.created_at_ms, rowid));
                let entry_bytes = entry.content.len()
                    + entry.source.as_deref().map_or(0, str::len)
                    + entry.applicability.as_deref().map_or(0, str::len);
                if !candidates.is_empty()
                    && scanned_bytes.saturating_add(entry_bytes) > CJK_FALLBACK_MAX_SCAN_BYTES
                {
                    scanned_bytes = CJK_FALLBACK_MAX_SCAN_BYTES;
                    break;
                }
                scanned_bytes = scanned_bytes.saturating_add(entry_bytes);
                candidates.push(entry);
            }
            if fetched < batch_limit {
                break;
            }
        }
        Ok(crate::memory_sections::rank_memory_entries(
            candidates, query, limit,
        ))
    }

    fn query_memory_entries(
        &self,
        query: Option<&str>,
        filter: &MemoryQueryFilter<'_>,
        limit: usize,
        fts: bool,
    ) -> Result<Vec<MemoryEntry>, ShenkoError> {
        let (mut predicates, mut values) = memory_filters(filter);
        let (from, order) = if fts {
            ("memory_entries_fts f JOIN memory_entries m ON m.rowid = f.rowid", "rank, m.rowid DESC")
        } else {
            ("memory_entries m", "m.created_at_ms DESC, m.rowid DESC")
        };
        if let Some(query) = query {
            if fts {
                predicates.push("memory_entries_fts MATCH ?".into());
                values.push(format!("\"{}\"", query.replace('"', "\"\"")).into());
            } else {
                predicates.push("m.content LIKE ? ESCAPE '\\'".into());
                values.push(like_pattern(query).into());
            }
        }
        values.push(i64::try_from(limit).unwrap_or(i64::MAX).into());
        let sql = format!("SELECT {ENTRY_COLUMNS} FROM {from} WHERE {} ORDER BY {order} LIMIT ?", predicates.join(" AND "));
        self.query_entries(&sql, params_from_iter(values))
    }

    /// Most recent live memory entries, newest first.
    pub fn list_memory(&self, limit: usize) -> Result<Vec<MemoryEntry>, ShenkoError> {
        self.query_memory(None, &MemoryQueryFilter::default(), limit)
    }

    /// Most recent entries regardless of tombstone or supersession status.
    pub fn list_memory_including_retired(&self, limit: usize) -> Result<Vec<MemoryEntry>, ShenkoError> {
        self.query_memory(None, &MemoryQueryFilter { include_retired: true, ..Default::default() }, limit)
    }

    /// Read one entry by id, including semantically forgotten rows.
    ///
    /// Semantic forget keeps the original text durable; this
    /// read-back is how an audit or a specified re-check reaches it. Search
    /// and list stay live-only.
    pub fn memory_entry(&self, entry_id: EntityId) -> Result<Option<MemoryEntry>, ShenkoError> {
        let sql = format!(
            "SELECT {ENTRY_COLUMNS}
               FROM memory_entries m
              WHERE m.entry_id = ?1"
        );
        let mut entries = self.query_entries(&sql, params![entry_id.to_string()])?;
        Ok(entries.pop())
    }

    /// The supersession chain an entry belongs to, oldest first.
    ///
    /// Every version of the fact is kept: neither the replaced nor the
    /// replacing entry is rewritten here, the caller can see exactly which
    /// statement superseded which and why the current one rules.
    pub fn memory_supersession_lineage(
        &self,
        entry_id: EntityId,
    ) -> Result<Vec<MemoryEntry>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut lineage = Vec::new();
        let mut cursor = entry_id;
        // Walk to the oldest version of the fact. A corrupt chain must not
        // hang a caller: a row visited twice means the chain loops, which is
        // reported rather than followed forever.
        let mut seen = std::collections::HashSet::new();
        while let Some(entry) = read_entry_by_id(&conn, cursor)? {
            if !seen.insert(cursor) {
                return Err(ShenkoError::storage(
                    "memory supersession lineage contains a cycle",
                ));
            }
            let Some(previous) = entry.supersedes else {
                break;
            };
            cursor = previous;
        }
        // Walk forward to the newest version. The forward walk starts at the
        // oldest entry the backward walk already visited, so it keeps its own
        // visited set.
        let mut seen = std::collections::HashSet::new();
        loop {
            let Some(entry) = read_entry_by_id(&conn, cursor)? else {
                break;
            };
            if !seen.insert(cursor) {
                return Err(ShenkoError::storage(
                    "memory supersession lineage contains a cycle",
                ));
            }
            lineage.push(entry.clone());
            let Some(next) = entry.superseded_by else {
                break;
            };
            cursor = next;
        }
        Ok(lineage)
    }

    fn query_entries(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
    ) -> Result<Vec<MemoryEntry>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare(sql)
            .map_err(|e| ShenkoError::storage(e.to_string()))?;
        let rows = stmt
            .query_map(params, |row| Ok(row_to_components(row)))
            .map_err(|e| ShenkoError::storage(e.to_string()))?;

        let mut entries = Vec::new();
        for row in rows {
            let parts = row.map_err(|e| ShenkoError::storage(e.to_string()))?;
            entries.push(parts.into_entry()?);
        }
        Ok(entries)
    }
}

/// Raw column values, converted to domain types outside the rusqlite closure
/// so invalid ids surface as ShenkoError rather than opaque SQL errors.
struct RawEntry {
    entry_id: String,
    agent_id: String,
    kind: String,
    content: String,
    source_ref: Option<String>,
    source: Option<String>,
    applicability: Option<String>,
    confidence: Option<f64>,
    scope: String,
    record_revision: i64,
    created_at_ms: i64,
    updated_commit_seq: Option<i64>,
    deleted: i64,
    superseded_by: Option<String>,
    supersedes: Option<String>,
    git_commit: Option<String>,
    git_path: Option<String>,
}

fn row_to_components(row: &rusqlite::Row<'_>) -> RawEntry {
    RawEntry {
        entry_id: row.get(0).unwrap_or_default(),
        agent_id: row.get(1).unwrap_or_default(),
        kind: row.get(2).unwrap_or_default(),
        content: row.get(3).unwrap_or_default(),
        source_ref: row.get(4).unwrap_or_default(),
        source: row.get(5).unwrap_or_default(),
        applicability: row.get(6).unwrap_or_default(),
        confidence: row.get(7).unwrap_or_default(),
        scope: row.get(8).unwrap_or_default(),
        record_revision: row.get(9).unwrap_or_default(),
        created_at_ms: row.get(10).unwrap_or_default(),
        updated_commit_seq: row.get(11).unwrap_or_default(),
        deleted: row.get(12).unwrap_or_default(),
        superseded_by: row.get(13).unwrap_or_default(),
        supersedes: row.get(14).unwrap_or_default(),
        git_commit: row.get(15).unwrap_or_default(),
        git_path: row.get(16).unwrap_or_default(),
    }
}

impl RawEntry {
    fn into_entry(self) -> Result<MemoryEntry, ShenkoError> {
        let parse_optional = |value: Option<String>, what: &str| {
            value
                .map(|id| id.parse())
                .transpose()
                .map_err(|e| ShenkoError::storage(format!("invalid stored memory {what} id: {e}")))
        };
        Ok(MemoryEntry {
            entry_id: parse_entity(&self.entry_id)?,
            agent_id: parse_entity(&self.agent_id)?,
            kind: self.kind,
            content: self.content,
            source: self.source,
            source_ref: self.source_ref,
            applicability: self.applicability,
            confidence: self.confidence,
            scope: self.scope,
            record_revision: self.record_revision.max(0) as u64,
            created_at_ms: self.created_at_ms,
            updated_commit_seq: self.updated_commit_seq.map(|v| v.max(0) as u64),
            deleted: self.deleted != 0,
            superseded_by: parse_optional(self.superseded_by, "superseded-by")?,
            supersedes: parse_optional(self.supersedes, "supersedes")?,
            git_commit: self.git_commit,
            git_path: self.git_path,
        })
    }
}

fn parse_entity(value: &str) -> Result<EntityId, ShenkoError> {
    value
        .parse()
        .map_err(|_| ShenkoError::storage(format!("invalid stored entity id: {value}")))
}

/// Read one entry inside an open transaction; used by the lineage walk.
fn read_entry_by_id(
    conn: &rusqlite::Connection,
    entry_id: EntityId,
) -> Result<Option<MemoryEntry>, ShenkoError> {
    let sql = format!(
        "SELECT {ENTRY_COLUMNS}
           FROM memory_entries m
          WHERE m.entry_id = ?1"
    );
    let mut stmt = conn
        .prepare(&sql)
        .map_err(|e| ShenkoError::storage(e.to_string()))?;
    let rows = stmt
        .query_map(params![entry_id.to_string()], |row| Ok(row_to_components(row)))
        .map_err(|e| ShenkoError::storage(e.to_string()))?;
    let mut entries = Vec::new();
    for row in rows {
        let parts = row.map_err(|e| ShenkoError::storage(e.to_string()))?;
        entries.push(parts.into_entry()?);
    }
    Ok(entries.pop())
}

/// `unicode61` cannot segment CJK text, so queries containing CJK/Kana/Hangul
/// code points take the substring/bigram-capable path.
pub(crate) fn contains_cjk(s: &str) -> bool {
    s.chars().any(|c| {
        matches!(
            c,
            '\u{3040}'..='\u{30ff}'     // Hiragana & Katakana
            | '\u{3400}'..='\u{9fff}'   // CJK Extension A + Unified Ideographs
            | '\u{ac00}'..='\u{d7af}'   // Hangul Syllables
            | '\u{f900}'..='\u{faff}'   // CJK Compatibility Ideographs
            | '\u{20000}'..='\u{3ffff}' // CJK Extension B+
        )
    })
}

fn memory_filters(filter: &MemoryQueryFilter<'_>) -> (Vec<String>, Vec<Value>) {
    let mut predicates = vec!["1".to_string()];
    let mut values: Vec<Value> = Vec::new();
    if !filter.include_retired {
        predicates.push("m.deleted = 0 AND m.superseded_by IS NULL".into());
    }
    if let Some(agent_id) = filter.agent_id {
        predicates.push("m.agent_id = ?".into());
        values.push(agent_id.to_string().into());
    }
    for (column, selected) in [("m.kind", filter.knowledge_kinds), ("m.scope", filter.scopes)] {
        if !selected.is_empty() {
            let placeholders = vec!["?"; selected.len()].join(",");
            predicates.push(format!("{column} IN ({placeholders})"));
            values.extend(selected.iter().cloned().map(Value::from));
        }
    }
    (predicates, values)
}

/// 检索与预览共用分词。双引号保留内部空格，重复词不增加权重。
pub fn search_terms(query: &str) -> Vec<&str> {
    let mut terms = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for (i, part) in query.split('"').enumerate() {
        if i % 2 == 0 {
            terms.extend(part.split_whitespace());
        } else if !part.trim().is_empty() {
            terms.push(part.trim());
        }
    }
    terms.retain(|term| seen.insert(term.to_ascii_lowercase()));
    terms
}

pub(crate) fn search_patterns(terms: &[&str]) -> Result<String, ShenkoError> {
    Ok(serde_json::to_string(&terms.iter().map(|term| like_pattern(term)).collect::<Vec<_>>())?)
}

/// 先在授权范围内按行计分，只暂存行号与分数。词表绑定为一个 JSON 参数，
/// 避免拼接长表达式或静默截断查询。全匹配非空时不混入部分匹配。
pub(crate) fn ranked_matches(table: &str, id: &str, text: &str, filters: &str) -> String {
    format!(r"WITH candidates AS (SELECT {id} AS id, {text} AS body FROM {table} WHERE {filters}),
        terms AS (SELECT value AS pattern FROM json_each(?)),
        scores AS MATERIALIZED (
            SELECT id, (SELECT count(*) FROM terms WHERE body LIKE pattern ESCAPE '\') AS score
            FROM candidates
        ),
        matches AS (
            SELECT id, score FROM scores WHERE score > 0 AND
                (score = (SELECT count(*) FROM terms) OR
                 NOT EXISTS (SELECT 1 FROM scores WHERE score = (SELECT count(*) FROM terms)))
        )")
}

/// Escape LIKE metacharacters so user text matches literally.
pub(crate) fn like_pattern(query: &str) -> String {
    let mut pattern = String::with_capacity(query.len() + 2);
    pattern.push('%');
    for c in query.chars() {
        if matches!(c, '%' | '_' | '\\') {
            pattern.push('\\');
        }
        pattern.push(c);
    }
    pattern.push('%');
    pattern
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn like_pattern_escapes_wildcards() {
        assert_eq!(like_pattern("100%_x"), "%100\\%\\_x%");
    }

    #[test]
    fn cjk_detection_covers_han_ranges() {
        assert!(contains_cjk("深刻"));
        assert!(!contains_cjk("shenko memory"));
    }

    /// The FTS MATCH path must actually serve ASCII queries, and reopening a
    /// store must repair an index left stale by a crash (index
    /// repair), rather than silently hiding committed memories forever.
    #[test]
    fn fts_index_serves_ascii_and_repairs_on_reopen() {
        let dir = std::env::temp_dir().join(format!(
            "shenko-fts-repair-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("memory.db");
        let cas = dir.join("cas");
        let agent = EntityId::new();
        let lost = EntityId::new();

        {
            let store = Store::open(db.clone(), cas.clone()).unwrap();
            if !store.capabilities.fts5_available {
                let _ = std::fs::remove_dir_all(&dir);
                return; // index repair only applies to FTS5 builds
            }
            let original = MemoryEntry::new(agent, "quick brown fox");
            store.insert_memory_entry(&original).unwrap();
            assert_eq!(store.query_memory_entries(Some("quick"), &MemoryQueryFilter::default(), 5, true).unwrap().len(), 1);

            // Re-saving the same entry_id must reindex: the old text becomes
            // unsearchable and the FTS index stays consistent (upsert fires
            // the update trigger; INSERT OR REPLACE would leave an orphan).
            let mut revised = MemoryEntry::new(agent, "lazy dog sleeps");
            revised.entry_id = original.entry_id;
            revised.record_revision = 1;
            store.insert_memory_entry(&revised).unwrap();
            assert!(store.query_memory_entries(Some("quick"), &MemoryQueryFilter::default(), 5, true).unwrap().is_empty());
            assert_eq!(store.query_memory_entries(Some("lazy"), &MemoryQueryFilter::default(), 5, true).unwrap().len(), 1);
            {
                let conn = store.ledger.conn.lock();
                conn.execute_batch(
                    "INSERT INTO memory_entries_fts(memory_entries_fts, rank)
                     VALUES('integrity-check', 1)",
                )
                .unwrap();
            }

            // Simulate a crash that left the index stale: drop the insert
            // trigger and append a row behind the index's back.
            {
                let conn = store.ledger.conn.lock();
                conn.execute_batch("DROP TRIGGER memory_entries_ai;")
                    .unwrap();
                conn.execute(
                    "INSERT INTO memory_entries
                        (entry_id, agent_id, kind, content, created_at_ms)
                     VALUES (?1, ?2, 'note', 'lost until reopen', 1)",
                    params![lost.to_string(), agent.to_string()],
                )
                .unwrap();
            }
        }

        let store = Store::open(db, cas).unwrap();
        let hits = store.search_memory("lost", 10).unwrap();
        assert_eq!(
            hits.len(),
            1,
            "reopening should rebuild the stale FTS index"
        );
        assert_eq!(hits[0].entry_id, lost);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn multi_word_memory_search_supports_tokenized_and_ranked_fallback_and_quoted_phrases() {
        let dir = std::env::temp_dir().join(format!(
            "shenko-mem-multiword-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("memory.db"), dir.join("cas")).unwrap();
        let agent = EntityId::new();

        let mixed = MemoryEntry::new(agent, "服务配置里保留了 APIKey 以及对应的本地密钥路径");
        let token_only = MemoryEntry::new(agent, "轮换 token 时需要更新客户端缓存");
        let token_and_config =
            MemoryEntry::new(agent, "部署说明：refresh TOKEN 存放在独立 config 目录");
        let exact_phrase = MemoryEntry::new(agent, "legacy token config lives in env");
        for entry in [&mixed, &token_only, &token_and_config, &exact_phrase] {
            store.insert_memory_entry(entry).unwrap();
        }

        // Mixed Latin + CJK separated by other text: AND intersection finds it.
        let mixed_hits = store.search_memory("apikey 密钥", 10).unwrap();
        assert_eq!(mixed_hits.len(), 1);
        assert_eq!(mixed_hits[0].entry_id, mixed.entry_id);

        // Multi-word ASCII separated by other text, case-insensitive AND.
        let latin_hits = store.search_memory("token config", 10).unwrap();
        let latin_ids: Vec<_> = latin_hits.iter().map(|e| e.entry_id).collect();
        assert!(latin_ids.contains(&token_and_config.entry_id));
        assert!(latin_ids.contains(&exact_phrase.entry_id));
        assert!(!latin_ids.contains(&token_only.entry_id));

        // Ranked OR fallback when no single entry matches all tokens:
        // entries matching 2/3 tokens rank ahead of entries matching 1/3.
        let fallback_hits = store.search_memory("token config nonexistent_xyz", 10).unwrap();
        assert_eq!(fallback_hits.len(), 3);
        let top_two = [fallback_hits[0].entry_id, fallback_hits[1].entry_id];
        assert!(top_two.contains(&token_and_config.entry_id));
        assert!(top_two.contains(&exact_phrase.entry_id));
        assert_eq!(fallback_hits[2].entry_id, token_only.entry_id);

        // Quoted exact phrase preserves contiguous phrase semantics.
        let quoted_hits = store.search_memory("\"token config\"", 10).unwrap();
        assert_eq!(quoted_hits.len(), 1);
        assert_eq!(quoted_hits[0].entry_id, exact_phrase.entry_id);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cjk_fallback_uses_bounded_keyset_batches_on_large_corpus() {
        let dir = std::env::temp_dir().join(format!(
            "shenko-mem-cjk-bounded-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(dir.join("memory.db"), dir.join("cas")).unwrap();
        let agent = EntityId::new();

        // Bulk-insert 2,200 synthetic entries in one transaction:
        // - `beyond_cap` sits older than CJK_FALLBACK_MAX_SCAN_ENTRIES (2048);
        // - `within_cap` sits ~1,500 entries back (across multiple 256-row keyset batches).
        let beyond_cap = EntityId::new();
        let within_cap = EntityId::new();
        {
            let mut conn = store.ledger.conn.lock();
            let tx = conn.transaction().unwrap();
            let mut stmt = tx
                .prepare(
                    "INSERT INTO memory_entries
                        (entry_id, agent_id, kind, content, scope, created_at_ms)
                     VALUES (?1, ?2, 'note', ?3, 'personal', ?4)",
                )
                .unwrap();
            let agent_str = agent.to_string();
            for idx in 0..2_200i64 {
                let (id, content) = if idx == 50 {
                    (beyond_cap, "古代陶罐窖藏陈酿青梅酒记录".to_string())
                } else if idx == 700 {
                    (within_cap, "秘制红烧鱼头做法：小火慢炖配紫苏叶".to_string())
                } else {
                    (
                        EntityId::new(),
                        format!("日常厨房采购清点序号{idx:04}：整理台面与器皿"),
                    )
                };
                // Share timestamps across adjacent rows to exercise (created_at_ms, rowid) tie-breaking.
                let ts = 1_700_000_000_000 + (idx / 4) * 1_000;
                stmt.execute(params![id.to_string(), &agent_str, content, ts])
                    .unwrap();
            }
            drop(stmt);
            tx.commit().unwrap();
        }

        let filter = MemoryQueryFilter {
            agent_id: Some(agent),
            ..Default::default()
        };

        // Natural-language CJK query misses literal LIKE, traverses multiple 256-row
        // keyset batches, and recalls the match at offset ~1,500 with limit=1.
        let hit = store
            .query_memory(Some("红烧鱼头怎么炖"), &filter, 1)
            .unwrap();
        assert_eq!(hit.len(), 1, "expected 1 hit at limit=1");
        assert_eq!(hit[0].entry_id, within_cap);

        // A CJK miss at limit=1 terminates cleanly under the bounded scan cap.
        let miss = store
            .query_memory(Some("极地冰川天文台望远镜"), &filter, 1)
            .unwrap();
        assert!(miss.is_empty());

        // A natural-language CJK query whose only bigram match is older than
        // CJK_FALLBACK_MAX_SCAN_ENTRIES does not scan unbounded history.
        let beyond = store
            .query_memory(Some("青梅酒怎么窖藏"), &filter, 1)
            .unwrap();
        assert!(
            beyond.is_empty(),
            "fallback scan should stop at CJK_FALLBACK_MAX_SCAN_ENTRIES, got {beyond:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
