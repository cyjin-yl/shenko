//! Document-first memory surface: the durable ledger under the subject's
//! organized Markdown documents.
//!
//! The default memory surface is a versioned document tree the subject
//! organizes itself. SQLite stays the truth of record: the current document
//! tree revision, every published document version, the durable change
//! intents with their receipts, the search index and the one-way migration
//! journal from the legacy entry rows all live here. Git (the working tree
//! at `data_dir/memory`) is the readable projection and the publish target;
//! it never decides what is current.
//!
//! Every change is a durable intent first: an exact change set, the expected
//! tree head it was computed against, and the subject attribution. Publishing
//! applies the change set only while the recorded tree head still matches
//! (compare-and-swap), so a stale expectation is a persistent conflict, a
//! concurrent change is refused, and no half-published change set can
//! survive. Commit and receipt are the same transaction: a caller that
//! cannot observe the receipt did not commit.
//!
//! Legacy entry rows, their Git projection under `knowledge/`, their
//! supersession chains and their original bytes stay readable. Migration
//! copies them once into documents and records the journal entry; a
//! migrated entry is not projected again, so the installation does not keep
//! writing two current representations of one fact.
use chrono::Utc;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use shenko_types::ids::EntityId;
use shenko_types::object::Digest;
use shenko_types::error::ShenkoError;

use crate::memory::{MemoryEntry, like_pattern};
use crate::store::Store;
use shenko_types::object::ObjectRef;

/// The document CAS objects one ledger database still reaches: every current
/// and retired version, every revision row, and every sealed candidate of an
/// intent that is not settled yet. Without these roots the enumerator would
/// collect committed document bytes that a live reader still asks for.
pub(crate) fn memory_document_roots(
    conn: &rusqlite::Connection,
    cas: &crate::cas::ContentStore,
) -> Result<Vec<ObjectRef>, ShenkoError> {
    const DOCUMENT_MEDIA_TYPE: &str = "text/markdown";
    const DOCUMENT_NAMESPACE: &str = "memory-documents";
    const DOCUMENT_CODEC: &str = "text";
    const DOCUMENT_CODEC_MAJOR: u32 = 1;
    fn declare(
        cas: &crate::cas::ContentStore,
        digest: &str,
        roots: &mut Vec<ObjectRef>,
        seen: &mut std::collections::BTreeSet<String>,
    ) -> Result<(), ShenkoError> {
        if !seen.insert(digest.to_string()) {
            return Ok(());
        }
        let bytes = cas.object_size(&Digest(digest.to_string())).unwrap_or(0);
        roots.push(cas.object_ref(
            &Digest(digest.to_string()),
            bytes,
            DOCUMENT_MEDIA_TYPE,
            DOCUMENT_NAMESPACE,
            DOCUMENT_CODEC,
            DOCUMENT_CODEC_MAJOR,
        )?);
        Ok(())
    }
    let mut roots = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for statement in [
        "SELECT digest FROM memory_documents",
        "SELECT digest FROM memory_document_revisions",
        // Every intent that has not been superseded still owns its sealed
        // bytes: a failed or conflicted candidate is retained evidence, and
        // collecting its bytes would erase the proof of the conflict.
        "SELECT payload_json FROM memory_document_intents",
    ] {
        if statement.contains("payload_json") {
            let mut stmt = conn.prepare(statement).map_err(db)?;
            let payloads = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(db)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(db)?;
            for payload in payloads {
                let changes: MemoryDocumentPayload = serde_json::from_str(&payload)
                    .map_err(|error| ShenkoError::storage(format!("memory document payload: {error}")))?;
                let mut sealed = changes.changes.iter();
                let mut resolved = changes.resolved.iter();
                for digest in sealed
                    .by_ref()
                    .filter_map(|change| change.content_digest.as_ref())
                    .chain(resolved.by_ref().filter_map(|change| change.content_digest.as_ref()))
                {
                    declare(cas, digest, &mut roots, &mut seen)?;
                }
            }
            continue;
        }
        let mut stmt = conn.prepare(statement).map_err(db)?;
        let digests = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        for digest in digests {
            declare(cas, &digest, &mut roots, &mut seen)?;
        }
    }
    let mut boundary_stmt = conn
        .prepare("SELECT data FROM local_boundary_notices")
        .map_err(db)?;
    let notices = boundary_stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    for raw in notices {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw)
            && let Some(diff_val) = value
                .get("owner_maintenance")
                .and_then(|m| m.get("diff_ref"))
            && let Ok(diff_ref) = serde_json::from_value::<ObjectRef>(diff_val.clone())
            && seen.insert(diff_ref.digest.0.clone())
        {
            roots.push(diff_ref);
        }
    }
    Ok(roots)
}

/// Change-set operations of the document surface.
pub const MEMORY_DOC_OP_CREATE: &str = "create";
pub const MEMORY_DOC_OP_REVISE: &str = "revise";
pub const MEMORY_DOC_OP_MOVE: &str = "move";
pub const MEMORY_DOC_OP_SPLIT: &str = "split";
pub const MEMORY_DOC_OP_MERGE: &str = "merge";
pub const MEMORY_DOC_OP_RETIRE: &str = "retire";

/// The operations this store admits as document change requests. An unknown
/// operation has no settlement path, so admitting it would strand the intent.
pub const SUPPORTED_MEMORY_DOC_OPS: [&str; 6] = [
    MEMORY_DOC_OP_CREATE,
    MEMORY_DOC_OP_REVISE,
    MEMORY_DOC_OP_MOVE,
    MEMORY_DOC_OP_SPLIT,
    MEMORY_DOC_OP_MERGE,
    MEMORY_DOC_OP_RETIRE,
];

/// Is this operation part of the durable document change protocol?
pub fn is_supported_memory_doc_op(op: &str) -> bool {
    SUPPORTED_MEMORY_DOC_OPS.contains(&op)
}

/// Repo path prefixes this store never manages as documents: the legacy
/// entry projection and the managed object pointers keep their own write
/// path, and `.git` is never a document.
const RESERVED_DOCUMENT_PREFIXES: [&str; 3] = [".git", "knowledge", "objects"];

/// One path in a change set. `content_digest` `None` removes the document
/// from the current tree (retire; a moved-away source is a path change of
/// the same identity instead).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryDocumentChange {
    pub path: String,
    pub content_digest: Option<String>,
}

/// One path of a change set as it was resolved at admission: which identity
/// owns it, what that identity held when the candidate was taken, and the
/// exact bytes the publication must write. Recording it at admission is what
/// keeps a new identity stable across a crash and lets publication detect an
/// intervening publication of the same document instead of overwriting it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryDocumentResolvedChange {
    pub path: String,
    pub document_id: String,
    /// The revision that identity held at admission; zero for a new one.
    pub base_revision: u64,
    /// The bytes that version held, so a publication can tell the version its
    /// candidate was taken against from an edit that landed after it.
    #[serde(default)]
    pub base_digest: Option<String>,
    /// The path that identity lived at when the candidate was taken, when it
    /// was not this one.
    #[serde(default)]
    pub base_path: Option<String>,
    /// The identity that held this path when the candidate was taken, `None`
    /// when the path was vacant: a candidate that created a document at a
    /// vacant path must not later adopt whatever another publication put
    /// there.
    #[serde(default)]
    pub base_occupant: Option<String>,
    /// The sealed bytes this path must hold, identity line included.
    #[serde(default)]
    pub content_digest: Option<String>,
    /// A removal that vacates a path of an identity published elsewhere in
    /// the same change set is part of that move; a real retirement records
    /// the identity as retired.
    #[serde(default)]
    pub retires: bool,
}

/// The exact change set one intent publishes, or refuses whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MemoryDocumentPayload {
    pub changes: Vec<MemoryDocumentChange>,
    /// The resolved form of every change, recorded at admission.
    #[serde(default)]
    pub resolved: Vec<MemoryDocumentResolvedChange>,
}

/// A document change as the caller states it, with the tree head it was
/// computed against and the subject attribution that owns the change.
#[derive(Debug, Clone)]
pub struct MemoryDocumentRequest {
    pub operation_id: EntityId,
    pub agent_id: EntityId,
    pub branch_id: EntityId,
    pub op: String,
    pub payload: MemoryDocumentPayload,
    /// The recorded tree head this request was computed against. Empty only
    /// while the installation holds no published document tree yet.
    pub expected_head: String,
    pub summary: String,
    pub sources: Vec<String>,
    /// The subject operation this change is attributed to. A request without
    /// it is retained as a candidate and never published: provenance is what
    /// separates the subject's own work from a filesystem change anybody
    /// could have made.
    pub provenance: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum MemoryDocumentAdmission {
    /// The intent is durable; publish applies it against the expected head.
    Accepted { expected_tree_revision: u64 },
    /// The change is retained as an unattested candidate: durable and
    /// observable, but it is never published by itself.
    Candidate { expected_tree_revision: u64 },
    /// The same operation was already committed; the receipt is the original.
    Replayed(MemoryDocumentCommitReceipt),
    /// The same operation already reached a terminal non-commit outcome.
    Rejected,
}

/// The durable outcome of one published change set.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryDocumentCommitReceipt {
    pub operation_id: String,
    pub op: String,
    pub head_commit: String,
    pub tree_revision: u64,
    pub documents: Vec<MemoryDocumentReceiptEntry>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MemoryDocumentReceiptEntry {
    pub document_id: String,
    pub path: String,
    pub revision: u64,
    /// The committed bytes; `None` for a retired document.
    pub digest: Option<String>,
    pub retired: bool,
}

/// One path a publication applies, addressed by the identity its own bytes
/// carry. The store derives the revision: a rewritten version takes the
/// previous revision plus one, while an already-committed version of the same
/// bytes keeps its revision instead of inventing a new one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryDocumentApply {
    pub document_id: String,
    pub path: String,
    pub content_digest: Option<String>,
    /// The published version is a retirement or a tombstone: it leaves the
    /// default surface while its bytes stay readable.
    #[serde(default)]
    pub retired: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryDocumentIntentState {
    Accepted,
    /// A filesystem observation without subject provenance. It is durable,
    /// never published, and never rewritten by a later observation.
    Candidate,
    Committed,
    Failed,
    Conflicted,
}

impl MemoryDocumentIntentState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Candidate => "candidate",
            Self::Committed => "committed",
            Self::Failed => "failed",
            Self::Conflicted => "conflicted",
        }
    }
}

/// The current representation of one document in the committed tree.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryDocumentRecord {
    pub document_id: EntityId,
    pub agent_id: EntityId,
    pub path: String,
    pub revision: u64,
    pub digest: String,
    pub head_commit: String,
    pub retired: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// One published version of a document, including every path it held.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryDocumentRevisionRecord {
    pub document_id: EntityId,
    pub revision: u64,
    pub path: String,
    pub digest: String,
    pub head_commit: String,
    pub operation_id: EntityId,
    pub created_at_ms: i64,
}

/// A durable document change intent with its terminal outcome.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryDocumentIntentRecord {
    pub operation_id: EntityId,
    pub agent_id: EntityId,
    pub branch_id: EntityId,
    pub op: String,
    pub payload: MemoryDocumentPayload,
    pub expected_head: String,
    /// The document tree revision this change set was admitted against. This
    /// counter — not the repository head — is the compare-and-swap between
    /// admission and publication: external or legacy commits do not move it,
    /// and another document publication always does.
    pub expected_tree_revision: u64,
    pub summary: String,
    pub sources: Vec<String>,
    /// The subject operation this change is attributed to. A candidate is
    /// durable without one; an admitted change always has it.
    pub provenance: Option<String>,
    pub state: MemoryDocumentIntentState,
    pub head_commit: Option<String>,
    pub receipt: Option<MemoryDocumentCommitReceipt>,
    pub reason: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

/// The result of applying one published change set.
#[derive(Debug, Clone, PartialEq)]
pub enum MemoryDocumentCommitOutcome {
    /// Applied now; the receipt is the committed fact.
    Committed(MemoryDocumentCommitReceipt),
    /// The same operation was already applied; the original receipt replays.
    Replayed(MemoryDocumentCommitReceipt),
    /// The intent reached a terminal non-commit outcome; nothing was applied.
    Rejected { reason: String },
}

/// One migration journal row: the one-way bridge from a legacy entry row to
/// its document representation.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryDocumentMigrationRecord {
    pub entry_id: EntityId,
    pub agent_id: EntityId,
    pub state: String,
    pub document_id: Option<EntityId>,
    pub path: Option<String>,
    pub digest: Option<String>,
    pub reason: Option<String>,
    /// How many publication attempts this entry has consumed. A retry needs
    /// its own durable operation identity, and this is what makes it one.
    pub attempts: u64,
    pub updated_at_ms: i64,
}

/// One migration journal row as the caller states it. A retry needs its own
/// durable operation identity, so the journal counts attempts per entry.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemoryDocumentMigrationUpdate {
    pub entry_id: EntityId,
    pub agent_id: EntityId,
    pub state: String,
    pub document_id: Option<EntityId>,
    pub path: Option<String>,
    pub digest: Option<String>,
    pub reason: Option<String>,
}

/// A current document row matched by the search index.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryDocumentSearchHit {
    pub document_id: EntityId,
    pub path: String,
    pub revision: u64,
    pub digest: String,
    pub retired: bool,
}

/// The published document tree of the installation: its head commit and how
/// many change sets were applied on top of the empty tree.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemoryDocumentTreeState {
    pub head_commit: Option<String>,
    pub tree_revision: u64,
}

/// Additive durable tables. Nothing here rewrites an existing row: a
/// published revision is immutable, a retirement is a flag, and a replayed
/// intent keeps its original receipt.
pub const MEMORY_DOCUMENT_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS local_boundary_notices (
    operation_id TEXT PRIMARY KEY,
    branch_id TEXT NOT NULL,
    step_no INTEGER NOT NULL,
    data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS local_boundary_step ON local_boundary_notices(branch_id, step_no);
CREATE TABLE IF NOT EXISTS memory_documents (
    document_id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    path TEXT NOT NULL,
    revision INTEGER NOT NULL,
    digest TEXT NOT NULL,
    head_commit TEXT NOT NULL,
    retired INTEGER NOT NULL DEFAULT 0,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_memory_documents_live_path
    ON memory_documents(agent_id, path) WHERE retired = 0;
CREATE INDEX IF NOT EXISTS idx_memory_documents_agent
    ON memory_documents(agent_id, updated_at_ms DESC, document_id);

CREATE TABLE IF NOT EXISTS memory_document_revisions (
    document_id TEXT NOT NULL,
    revision INTEGER NOT NULL,
    path TEXT NOT NULL,
    digest TEXT NOT NULL,
    head_commit TEXT NOT NULL,
    operation_id TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (document_id, revision)
);

CREATE TABLE IF NOT EXISTS memory_document_intents (
    operation_id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    branch_id TEXT NOT NULL,
    op TEXT NOT NULL,
    payload_json TEXT NOT NULL,
    expected_head TEXT NOT NULL,
    summary TEXT NOT NULL DEFAULT '',
    sources_json TEXT NOT NULL DEFAULT '[]',
    provenance TEXT,
    expected_tree_revision INTEGER NOT NULL DEFAULT 0,
    state TEXT NOT NULL CHECK(state IN ('accepted','candidate','committed','failed','conflicted')),
    head_commit TEXT,
    receipt_json TEXT,
    reason TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_memory_document_intents_pending
    ON memory_document_intents(agent_id, created_at_ms, operation_id)
    WHERE state = 'accepted';
DROP INDEX IF EXISTS idx_memory_document_intents_candidate;
CREATE INDEX IF NOT EXISTS idx_memory_document_intents_observed
    ON memory_document_intents(agent_id)
    WHERE state = 'candidate';

CREATE TABLE IF NOT EXISTS memory_document_tree (
    singleton INTEGER PRIMARY KEY CHECK(singleton = 1),
    head_commit TEXT NOT NULL,
    tree_revision INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS memory_document_migrations (
    entry_id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    state TEXT NOT NULL CHECK(state IN ('migrated','failed','skipped')),
    document_id TEXT,
    path TEXT,
    digest TEXT,
    reason TEXT,
    attempts INTEGER NOT NULL DEFAULT 0,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_memory_document_migrations_agent
    ON memory_document_migrations(agent_id, entry_id);

CREATE TABLE IF NOT EXISTS memory_document_index (
    document_id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    path TEXT NOT NULL,
    revision INTEGER NOT NULL,
    digest TEXT NOT NULL,
    retired INTEGER NOT NULL DEFAULT 0,
    body TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_memory_document_index_agent
    ON memory_document_index(agent_id, revision DESC);
"#;

pub(crate) fn ensure_memory_document_schema(conn: &rusqlite::Connection) -> anyhow::Result<()> {
    conn.execute_batch(MEMORY_DOCUMENT_SCHEMA)?;
    Ok(())
}

fn db(error: rusqlite::Error) -> ShenkoError { ShenkoError::storage(error.to_string()) }

fn storage_failure(error: &ShenkoError) -> bool {
    matches!(error, ShenkoError::Storage(_) | ShenkoError::Io(_) | ShenkoError::Serde(_))
}

fn now_ms() -> i64 { Utc::now().timestamp_millis() }

fn parse_id(value: &str, what: &str) -> Result<EntityId, ShenkoError> {
    value.parse().map_err(|_| ShenkoError::storage(format!("invalid {what} id: {value}")))
}

/// Is this repo path addressable as a document? Paths are the subject's own
/// organization, so the rule is safety, not taxonomy: relative, ordinary
/// components, no reserved prefix, no control bytes.
pub fn is_valid_document_path(path: &str) -> bool {
    validate_document_path(path).is_ok()
}

/// Validate a complete document change payload: every path of the change set
/// and of its resolution, and the one-to-one correspondence between the two
/// arrays. A replicated intent is imported without passing through
/// [`Store::submit_memory_document`], so the same contract is checked at the
/// replication boundary as well; a path that is not a plain document path can
/// otherwise be joined to the memory root at publication.
pub fn validate_memory_document_payload(
    payload: &MemoryDocumentPayload,
) -> Result<(), ShenkoError> {
    if payload.changes.is_empty() {
        return Err(ShenkoError::conflict("memory document change set is empty"));
    }
    if payload.changes.len() != payload.resolved.len() {
        return Err(ShenkoError::conflict(format!(
            "memory document resolution does not correspond to its change set: {} changes, {} resolutions",
            payload.changes.len(),
            payload.resolved.len()
        )));
    }
    for (change, resolved) in payload.changes.iter().zip(&payload.resolved) {
        validate_document_path(&change.path)?;
        validate_document_path(&resolved.path)?;
        if change.path != resolved.path {
            return Err(ShenkoError::conflict(format!(
                "memory document resolution path does not correspond to its change: {} vs {}",
                change.path, resolved.path
            )));
        }
        // The resolution's own digest is the sealed bytes, identity line
        // included, so it is not the change's digest; what must correspond is
        // whether the path carries bytes at all.
        if change.content_digest.is_some() != resolved.content_digest.is_some() {
            return Err(ShenkoError::conflict(format!(
                "memory document resolution digest does not correspond to its change: {}",
                change.path
            )));
        }
    }
    Ok(())
}

/// The same validation for a replicated `payload_json` value.
pub fn validate_memory_document_payload_json(payload_json: &str) -> Result<(), ShenkoError> {
    let payload: MemoryDocumentPayload = serde_json::from_str(payload_json)
        .map_err(|error| {
            ShenkoError::conflict(format!(
                "replicated document intent payload is not a change payload: {error}"
            ))
        })?;
    validate_memory_document_payload(&payload)
}

fn validate_document_path(path: &str) -> Result<(), ShenkoError> {
    if path.is_empty() || path.len() > 512 {
        return Err(ShenkoError::conflict(format!("document path length is invalid: {path:?}")));
    }
    if path.contains('\\') || path.chars().any(char::is_control) {
        return Err(ShenkoError::conflict(format!("document path is not a plain relative path: {path:?}")));
    }
    let mut components = 0usize;
    for component in path.split('/') {
        if component.is_empty() || component == "." || component == ".." {
            return Err(ShenkoError::conflict(format!("document path has an unusable component: {path:?}")));
        }
        components += 1;
        if components == 1 && RESERVED_DOCUMENT_PREFIXES.contains(&component) {
            return Err(ShenkoError::conflict(format!("document path uses a reserved prefix: {path}")));
        }
    }
    Ok(())
}

fn validate_digest(digest: &str) -> Result<(), ShenkoError> {
    if Digest(digest.to_string()).canonical_blake3_hex().is_some() {
        Ok(())
    } else {
        Err(ShenkoError::conflict(format!(
            "document content digest is not a canonical BLAKE3 digest: {digest}"
        )))
    }
}

/// The stable document id a file carries in its own frontmatter. The ledger is
/// the authority for identity; this line is what keeps a moved, split or
/// merged file recognizable to the next publisher.
pub fn document_id_from_body(body: &[u8]) -> Option<EntityId> {
    let text = std::str::from_utf8(body).ok()?;
    let mut lines = text.lines();
    if lines.next()?.trim_end() != "---" {
        return None;
    }
    for line in lines {
        let line = line.trim_end();
        if line == "---" {
            return None;
        }
        if let Some(value) = line.strip_prefix("document_id:") {
            let value = value.trim();
            if !value.is_empty() {
                return value.parse().ok();
            }
        }
    }
    None
}

const DOCUMENT_COLUMNS: &str = "document_id, agent_id, path, revision, digest, head_commit, \
     retired, created_at_ms, updated_at_ms";

fn row_to_document(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawDocument> {
    Ok(RawDocument {
        document_id: row.get(0)?,
        agent_id: row.get(1)?,
        path: row.get(2)?,
        revision: row.get(3)?,
        digest: row.get(4)?,
        head_commit: row.get(5)?,
        retired: row.get(6)?,
        created_at_ms: row.get(7)?,
        updated_at_ms: row.get(8)?,
    })
}

struct RawDocument {
    document_id: String,
    agent_id: String,
    path: String,
    revision: i64,
    digest: String,
    head_commit: String,
    retired: bool,
    created_at_ms: i64,
    updated_at_ms: i64,
}

impl RawDocument {
    fn finish(self) -> Result<MemoryDocumentRecord, ShenkoError> {
        Ok(MemoryDocumentRecord {
            document_id: parse_id(&self.document_id, "document")?,
            agent_id: parse_id(&self.agent_id, "agent")?,
            path: self.path,
            revision: u64::try_from(self.revision).unwrap_or(u64::MAX),
            digest: self.digest,
            head_commit: self.head_commit,
            retired: self.retired,
            created_at_ms: self.created_at_ms,
            updated_at_ms: self.updated_at_ms,
        })
    }
}

impl Store {
    /// Admit one document change as a durable intent. Admission is idempotent
    /// by operation id: a replay of a committed operation returns the
    /// original receipt, a replay with different content is a persistent
    /// conflict, and a replay of a failed/conflicted operation is rejected
    /// rather than silently retried under the same identity.
    pub fn submit_memory_document(
        &self,
        request: &MemoryDocumentRequest,
    ) -> Result<MemoryDocumentAdmission, ShenkoError> {
        if request.provenance.as_deref() == Some("owner_maintenance") && self.document_reservation.is_none() {
            return Err(ShenkoError::conflict("maintenance requires offline custody"));
        }
        if !is_supported_memory_doc_op(&request.op) {
            return Err(ShenkoError::conflict(format!(
                "unsupported memory document operation: {}",
                request.op
            )));
        }
        if request.payload.changes.is_empty() {
            return Err(ShenkoError::conflict("memory document change set is empty"));
        }
        let mut seen: Vec<&str> = Vec::with_capacity(request.payload.changes.len());
        for change in &request.payload.changes {
            validate_document_path(&change.path)?;
            if seen.contains(&change.path.as_str()) {
                return Err(ShenkoError::conflict(format!(
                    "memory document change set repeats a path: {}",
                    change.path
                )));
            }
            seen.push(&change.path);
            if let Some(digest) = &change.content_digest {
                validate_digest(digest)?;
                if !self.cas.object_exists(&Digest(digest.clone())) {
                    return Err(ShenkoError::conflict(format!(
                        "memory document candidate closure is incomplete: {}",
                        change.path
                    )));
                }
            }
        }
        // The resolution beside the change set carries the same paths and is
        // joined to the memory root at publication, so it is held to the same
        // contract, one resolution per change and in the same order.
        validate_memory_document_payload(&request.payload)?;
        let payload_json = serde_json::to_string(&request.payload)?;
        self.document_mutation(|| {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db)?;
            if let Some(existing) = read_memory_document_intent(&tx, request.operation_id)? {
                // The candidate bytes decide a replay; the resolution
                // beside them is derived again for each observation and its
                // identity is stable by construction, so it is not compared.
                let replay = existing.payload.changes == request.payload.changes
                    && existing.op == request.op
                    && existing.agent_id == request.agent_id
                    && existing.branch_id == request.branch_id;
                if !replay {
                    return Err(ShenkoError::conflict(format!(
                        "memory document operation {} was already admitted with different content",
                        request.operation_id
                    )));
                }
                let tree_revision = tree_row(&tx)?.map_or(0, |(_, revision)| revision);
                tx.commit().map_err(db)?;
                return admission_for_state(
                    existing.state,
                    existing.receipt.clone(),
                    tree_revision,
                );
            }
            let revision = tree_row(&tx)?.map_or(0, |(_, revision)| revision);
            // Admission records two expectations and verifies neither: the
            // repository head the candidate bytes were computed against is a
            // fact of the caller's filesystem, and the document tree revision
            // is the publication counter. The publish step performs both
            // comparisons, so a change that moved since admission is a
            // persistent conflict there, never a silent publish.
            let expected_tree_revision = revision;
            // An unattested observation is retained, never admitted: memory
            // provenance comes from the subject's own operation, not from
            // what the filesystem happens to hold.
            let state = if request.provenance.is_some() { "accepted" } else { "candidate" };
            let timestamp = now_ms();
            tx.execute(
                "INSERT INTO memory_document_intents
                    (operation_id, agent_id, branch_id, op, payload_json, expected_head,
                     summary, sources_json, expected_tree_revision, provenance, state,
                     head_commit, receipt_json, reason, created_at_ms, updated_at_ms)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,NULL,NULL,NULL,?12,?12)",
                params![
                    request.operation_id.to_string(),
                    request.agent_id.to_string(),
                    request.branch_id.to_string(),
                    request.op,
                    payload_json,
                    request.expected_head,
                    request.summary,
                    serde_json::to_string(&request.sources)?,
                    i64::try_from(expected_tree_revision).map_err(|_| {
                        ShenkoError::conflict("document tree revision exceeds SQLite range")
                    })?,
                    request.provenance,
                    state,
                    timestamp,
                ],
            )
            .map_err(db)?;
            tx.commit().map_err(db)?;
            Ok(if state == "accepted" {
                MemoryDocumentAdmission::Accepted { expected_tree_revision: revision }
            } else {
                MemoryDocumentAdmission::Candidate { expected_tree_revision: revision }
            })
        })
    }

    /// Publish one admitted intent: apply its change set only while the
    /// recorded tree head still equals the head the intent expected, then
    /// record the new tree head, the new document rows, every touched
    /// revision and the receipt in the same transaction.
    ///
    /// A stale expectation, a path taken by another live document or a
    /// vanished intent is a typed conflict; the caller retains the candidate.
    pub fn commit_memory_document(
        &self,
        operation_id: EntityId,
        head_commit: &str,
        applies: &[MemoryDocumentApply],
    ) -> Result<MemoryDocumentCommitOutcome, ShenkoError> {
        if head_commit.is_empty() {
            return Err(ShenkoError::conflict("memory document publish requires a commit"));
        }
        let mut entries: Vec<MemoryDocumentReceiptEntry> =
            Vec::with_capacity(applies.len());
        for apply in applies {
            // A removal retires its identity; a tombstone publishes its
            // bytes as a retired version, so a migrated forget stays
            // forgotten while its text remains readable.
            let retired = apply.retired || apply.content_digest.is_none();
            entries.push(MemoryDocumentReceiptEntry {
                document_id: apply.document_id.clone(),
                path: apply.path.clone(),
                revision: 0,
                digest: apply.content_digest.clone(),
                retired,
            });
        }
        self.document_mutation(|| {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db)?;
            let intent = match read_memory_document_intent(&tx, operation_id)? {
                Some(intent) => intent,
                None => {
                    return Err(ShenkoError::not_found(format!(
                        "memory document intent {} is not durable", operation_id
                    )))
                }
            };
            match intent.state {
                MemoryDocumentIntentState::Committed => {
                    tx.commit().map_err(db)?;
                    return Ok(MemoryDocumentCommitOutcome::Replayed(
                        intent.receipt.ok_or_else(|| {
                            ShenkoError::storage("committed memory document intent has no receipt")
                        })?,
                    ));
                }
                MemoryDocumentIntentState::Candidate => {
                    tx.commit().map_err(db)?;
                    return Ok(MemoryDocumentCommitOutcome::Rejected {
                        reason: "a retained candidate is not an admitted change".to_string(),
                    });
                }
                MemoryDocumentIntentState::Failed | MemoryDocumentIntentState::Conflicted => {
                    tx.commit().map_err(db)?;
                    return Ok(MemoryDocumentCommitOutcome::Rejected {
                        reason: intent
                            .reason
                            .unwrap_or_else(|| intent.state.as_str().to_string()),
                    });
                }
                MemoryDocumentIntentState::Accepted => {}
            }
            if intent.provenance.as_deref() == Some("owner_maintenance") && self.document_reservation.is_none() {
                return Err(ShenkoError::conflict("maintenance requires offline custody"));
            }
            let current = tree_row(&tx)?;
            // The compare-and-swap is the tree revision, which only a
            // publication moves. An absent row means no change set was ever
            // published, so the only admissible expectation is revision zero.
            let recorded_revision = current.as_ref().map_or(0, |(_, revision)| *revision);
            if recorded_revision != intent.expected_tree_revision {
                return Err(ShenkoError::conflict(format!(
                    "another memory document change set was published for {} since admission: expected tree revision {}, current {}",
                    operation_id, intent.expected_tree_revision, recorded_revision
                )));
            }
            let timestamp = now_ms();
            let next_revision = current.as_ref().map_or(0, |(_, revision)| *revision) + 1;
            for entry in &mut entries {
                validate_document_path(&entry.path)?;
                let document_id = parse_id(&entry.document_id, "document")?;
                let occupant: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT document_id, revision FROM memory_documents
                          WHERE agent_id=?1 AND path=?2 AND retired=0",
                        params![intent.agent_id.to_string(), entry.path],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()
                    .map_err(db)?;
                let by_identity: Option<(String, i64, String, String, bool)> = tx
                    .query_row(
                        "SELECT path, revision, digest, head_commit, retired
                           FROM memory_documents WHERE document_id=?1",
                        params![entry.document_id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)),
                    )
                    .optional()
                    .map_err(db)?;
                match &entry.digest {
                    None => {
                        let Some((row_path, _, _, _, _)) = by_identity.as_ref() else {
                            return Err(ShenkoError::conflict(format!(
                                "memory document retirement names no current document: {}",
                                entry.path
                            )));
                        };
                        if row_path != &entry.path {
                            return Err(ShenkoError::conflict(format!(
                                "memory document retirement names another path: {} vs {}",
                                entry.path, row_path
                            )));
                        }
                        entry.revision = occupant.as_ref().map_or(1, |(_, revision)| {
                            u64::try_from(*revision).unwrap_or(u64::MAX)
                        }) + 1;
                        tx.execute(
                            "UPDATE memory_documents SET retired=1, revision=?2, updated_at_ms=?3
                             WHERE document_id=?1",
                            params![
                                entry.document_id,
                                i64::try_from(entry.revision).map_err(|_| {
                                    ShenkoError::conflict("document revision exceeds SQLite range")
                                })?,
                                timestamp,
                            ],
                        )
                        .map_err(db)?;
                        // The retired document leaves the default surface but
                        // keeps its indexed bytes: an explicitly retired-aware
                        // search still finds it, and the rebuild reads it from
                        // the committed version.
                        tx.execute(
                            "UPDATE memory_document_index SET retired=1 WHERE document_id=?1",
                            params![entry.document_id],
                        )
                        .map_err(db)?;
                    }
                    Some(digest) => {
                        validate_digest(digest)?;
                        let occupant_id = occupant
                            .as_ref()
                            .map(|(id, _)| parse_id(id, "document"))
                            .transpose()?;
                        // The revision is derived here, never assigned by the
                        // caller: a known identity at a new path takes the next
                        // revision, an unknown identity starts at one, and a
                        // version that already holds exactly these bytes at
                        // this head keeps its revision instead of inventing
                        // a new one.
                        let revision = match (&occupant_id, &by_identity) {
                            (Some(id), Some((_, revision, live_digest, live_head, _)))
                                if *id == document_id =>
                            {
                                if live_digest == digest && live_head == head_commit {
                                    u64::try_from(*revision).unwrap_or(u64::MAX)
                                } else {
                                    u64::try_from(*revision).unwrap_or(u64::MAX) + 1
                                }
                            }
                            (Some(id), Some((_, _revision, _, _, _))) => {
                                return Err(ShenkoError::conflict(format!(
                                    "memory document path is held by another document: {} vs {}",
                                    entry.path, id
                                )));
                            }
                            (None, Some((_, revision, _, _, _))) => {
                                u64::try_from(*revision).unwrap_or(u64::MAX) + 1
                            }
                            (Some(_), None) | (None, None) => 1,
                        };
                        entry.revision = revision;
                        let advanced = by_identity.as_ref().is_none_or(|(_, previous, _, _, _)| {
                            u64::try_from(*previous).unwrap_or(u64::MAX) < revision
                        });
                        tx.execute(
                            "INSERT INTO memory_documents
                                (document_id, agent_id, path, revision, digest, head_commit,
                                 retired, created_at_ms, updated_at_ms)
                             VALUES(?1,?2,?3,?4,?5,?6,?8,?7,?7)
                             ON CONFLICT(document_id) DO UPDATE SET
                                path=excluded.path, revision=excluded.revision,
                                digest=excluded.digest, head_commit=excluded.head_commit,
                                retired=excluded.retired, updated_at_ms=excluded.updated_at_ms",
                            params![
                                entry.document_id,
                                intent.agent_id.to_string(),
                                entry.path,
                                i64::try_from(revision).map_err(|_| {
                                    ShenkoError::conflict("document revision exceeds SQLite range")
                                })?,
                                digest,
                                head_commit,
                                timestamp,
                                entry.retired,
                            ],
                        )
                        .map_err(db)?;
                        // An unchanged version is not a new revision: only a
                        // real rewrite appends a revision row.
                        if advanced {
                            tx.execute(
                                "INSERT INTO memory_document_revisions
                                    (document_id, revision, path, digest, head_commit,
                                     operation_id, created_at_ms)
                                 VALUES(?1,?2,?3,?4,?5,?6,?7)",
                                params![
                                    entry.document_id,
                                    i64::try_from(revision).map_err(|_| {
                                        ShenkoError::conflict("document revision exceeds SQLite range")
                                    })?,
                                    entry.path,
                                    digest,
                                    head_commit,
                                    operation_id.to_string(),
                                    timestamp,
                                ],
                            )
                            .map_err(db)?;
                        }
                        let bytes = self
                            .cas
                            .read_object(&Digest(digest.clone()))
                            .map_err(|error| {
                                ShenkoError::storage(format!("read committed document bytes: {error}"))
                            })?;
                        let body = String::from_utf8(bytes).map_err(|_| {
                            ShenkoError::storage("committed document bytes are not UTF-8")
                        })?;
                        tx.execute(
                            "INSERT INTO memory_document_index
                                (document_id, agent_id, path, revision, digest, retired, body)
                             VALUES(?1,?2,?3,?4,?5,?6,?7)
                             ON CONFLICT(document_id) DO UPDATE SET agent_id=excluded.agent_id,
                                path=excluded.path, revision=excluded.revision,
                                digest=excluded.digest, retired=excluded.retired,
                                body=excluded.body",
                            params![
                                entry.document_id,
                                intent.agent_id.to_string(),
                                entry.path,
                                i64::try_from(revision).map_err(|_| {
                                    ShenkoError::conflict("document revision exceeds SQLite range")
                                })?,
                                digest,
                                entry.retired,
                                body,
                            ],
                        )
                        .map_err(db)?;
                    }
                }
            }
            tx.execute(
                "INSERT INTO memory_document_tree (singleton, head_commit, tree_revision, updated_at_ms)
                 VALUES(1,?1,?2,?3)
                 ON CONFLICT(singleton) DO UPDATE SET head_commit=excluded.head_commit,
                    tree_revision=excluded.tree_revision, updated_at_ms=excluded.updated_at_ms",
                params![
                    head_commit,
                    i64::try_from(next_revision).map_err(|_| {
                        ShenkoError::conflict("document tree revision exceeds SQLite range")
                    })?,
                    timestamp,
                ],
            )
            .map_err(db)?;
            let receipt = MemoryDocumentCommitReceipt {
                operation_id: operation_id.to_string(),
                op: intent.op.clone(),
                head_commit: head_commit.to_string(),
                tree_revision: next_revision,
                documents: entries.to_vec(),
            };
            let receipt_json = serde_json::to_string(&receipt)?;
            if intent.provenance.as_deref() == Some("owner_maintenance") {
                let source: serde_json::Value = serde_json::from_str(&intent.summary)?;
                let step = source["step_no"].as_u64().ok_or_else(|| ShenkoError::conflict("missing successor"))?;
                let notice = serde_json::json!({
                    "owner_maintenance": source,
                    "outcome": "committed",
                    "committed": receipt,
                });
                tx.execute("INSERT OR IGNORE INTO local_boundary_notices VALUES (?1,?2,?3,?4)",
                    params![operation_id.to_string(),intent.branch_id.to_string(),step,notice.to_string()]).map_err(db)?;
            }
            tx.execute(
                "UPDATE memory_document_intents SET state='committed', head_commit=?2,
                    receipt_json=?3, reason=NULL, updated_at_ms=?4 WHERE operation_id=?1",
                params![operation_id.to_string(), head_commit, receipt_json, timestamp],
            )
            .map_err(db)?;
            tx.commit().map_err(db)?;
            Ok(MemoryDocumentCommitOutcome::Committed(receipt))
        })
    }

    /// Record the terminal non-commit outcome of an admitted intent. The
    /// candidate stays exactly as admitted; nothing here fabricates a commit.
    pub fn fail_memory_document(
        &self,
        operation_id: EntityId,
        conflicted: bool,
        reason: &str,
    ) -> Result<bool, ShenkoError> {
        self.settle_document_failure(operation_id, MemoryDocumentIntentState::Accepted, conflicted, reason)
    }

    /// 仅隔离尚未接纳的观察，保留来源、原始候选及其 CAS 根。
    pub fn fail_memory_document_candidate(
        &self,
        operation_id: EntityId,
        reason: &str,
    ) -> Result<bool, ShenkoError> {
        self.settle_document_failure(operation_id, MemoryDocumentIntentState::Candidate, false, reason)
    }

    fn settle_document_failure(
        &self,
        operation_id: EntityId,
        expected: MemoryDocumentIntentState,
        conflicted: bool,
        reason: &str,
    ) -> Result<bool, ShenkoError> {
        self.document_mutation(|| {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db)?;
            let changed = tx
                .execute(
                    "UPDATE memory_document_intents SET state=?2, reason=?3, updated_at_ms=?4
                     WHERE operation_id=?1 AND state=?5",
                    params![
                        operation_id.to_string(),
                        if conflicted { "conflicted" } else { "failed" },
                        reason,
                        now_ms(),
                        expected.as_str(),
                    ],
                )
                .map_err(db)?;
            tx.commit().map_err(db)?;
            Ok(changed > 0)
        })
    }

    /// Carry one operation's committed receipt onto the operation this
    /// publication replaced. The caller's idempotency key keeps answering with
    /// the receipt that actually committed, instead of a terminal failure for a
    /// change that succeeded under its replacement.
    pub fn link_memory_document_operation(
        &self,
        operation_id: EntityId,
        receipt: &MemoryDocumentCommitReceipt,
    ) -> Result<bool, ShenkoError> {
        self.document_mutation(|| {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db)?;
            let existing = read_memory_document_intent(&tx, operation_id)?;
            let Some(existing) = existing else {
                tx.commit().map_err(db)?;
                return Ok(false);
            };
            if matches!(existing.state, MemoryDocumentIntentState::Committed) {
                tx.commit().map_err(db)?;
                return Ok(false);
            }
            let reason = format!(
                "published as {}",
                receipt.operation_id
            );
            let changed = tx
                .execute(
                    "UPDATE memory_document_intents SET state='committed', head_commit=?2,
                        receipt_json=?3, reason=?4, updated_at_ms=?5
                     WHERE operation_id=?1 AND state IN ('accepted','failed','conflicted')",
                    params![
                        operation_id.to_string(),
                        receipt.head_commit,
                        serde_json::to_string(receipt)?,
                        reason,
                        now_ms(),
                    ],
                )
                .map_err(db)?;
            tx.commit().map_err(db)?;
            Ok(changed > 0)
        })
    }

    /// The durable intent row, including its receipt once committed.
    pub fn memory_document_intent(
        &self,
        operation_id: EntityId,
    ) -> Result<Option<MemoryDocumentIntentRecord>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        read_memory_document_intent(&conn, operation_id)
    }

    /// The admission a durable intent already carries, read without resolving
    /// the current tree again. A replay of a committed operation must not fail
    /// on a change the worktree no longer holds, and a settled failure must
    /// not be resolved against a tree that moved past it: the durable verdict
    /// is the answer.
    pub fn memory_document_admission(
        &self,
        intent: &MemoryDocumentIntentRecord,
    ) -> Result<MemoryDocumentAdmission, ShenkoError> {
        let mut conn = self.ledger.conn.lock();
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db)?;
        let tree_revision = tree_row(&tx)?.map_or(0, |(_, revision)| revision);
        tx.commit().map_err(db)?;
        admission_for_state(intent.state, intent.receipt.clone(), tree_revision)
    }

    /// Durable document work, oldest first, for one subject.
    pub fn pending_memory_document_intents(
        &self,
        agent_id: EntityId,
        after: Option<EntityId>,
        limit: usize,
    ) -> Result<Vec<MemoryDocumentIntentRecord>, ShenkoError> {
        let ids = {
            let conn = self.ledger.conn.lock();
            let mut stmt = conn
                .prepare(
                    "SELECT operation_id FROM memory_document_intents
                      WHERE agent_id=?1 AND state='accepted' AND (?2 IS NULL OR operation_id>?2)
                      ORDER BY operation_id LIMIT ?3",
                )
                .map_err(db)?;
            stmt.query_map(
                params![
                    agent_id.to_string(),
                    after.map(|id| id.to_string()),
                    limit.clamp(1, 4096) as i64
                ],
                |row| row.get::<_, String>(0),
            )
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?
        };
                ids.into_iter()
            .map(|id| {
                let id = parse_id(&id, "operation")?;
                self.memory_document_intent(id)?
                    .ok_or_else(|| ShenkoError::not_found("memory document intent"))
            })
            .collect()
    }

    /// One subject's retained candidates with their positions, in the order of
    /// writing. 已隔离的观察保留原始行及失败原因，退出候选队列。
    pub fn memory_document_candidates_after(
        &self,
        agent_id: EntityId,
        after: i64,
        limit: usize,
    ) -> Result<Vec<(i64, EntityId)>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare_cached(
                "SELECT rowid, operation_id FROM memory_document_intents
                  WHERE agent_id=?1 AND state='candidate' AND rowid>?2
                  ORDER BY rowid LIMIT ?3",
            )
            .map_err(db)?;
        let ids = stmt
            .query_map(
                params![
                    agent_id.to_string(),
                    after,
                    limit.clamp(1, 4096) as i64
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        ids.iter().map(|(position, id)| Ok((*position, parse_id(id, "operation")?))).collect()
    }

    /// One current document row, including a retired one.
    pub fn memory_document(
        &self,
        document_id: EntityId,
    ) -> Result<Option<MemoryDocumentRecord>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let row = conn
            .query_row(
                &format!("SELECT {DOCUMENT_COLUMNS} FROM memory_documents WHERE document_id=?1"),
                params![document_id.to_string()],
                row_to_document,
            )
            .optional()
            .map_err(db)?;
        row.map(|row| row.finish()).transpose()
    }

    /// The live document at one repo path, if any.
    pub fn memory_document_at_path(
        &self,
        agent_id: EntityId,
        path: &str,
    ) -> Result<Option<MemoryDocumentRecord>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let row = conn
            .query_row(
                &format!(
                    "SELECT {DOCUMENT_COLUMNS} FROM memory_documents
                      WHERE agent_id=?1 AND path=?2 AND retired=0"
                ),
                params![agent_id.to_string(), path],
                row_to_document,
            )
            .optional()
            .map_err(db)?;
        row.map(|row| row.finish()).transpose()
    }

    /// One published version of one document, by its own identity and number.
    pub fn memory_document_revision(
        &self,
        document_id: EntityId,
        revision: u64,
    ) -> Result<Option<MemoryDocumentRevisionRecord>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let row = conn
            .query_row(
                "SELECT document_id, revision, path, digest, head_commit, operation_id,
                        created_at_ms
                   FROM memory_document_revisions WHERE document_id=?1 AND revision=?2",
                params![
                    document_id.to_string(),
                    i64::try_from(revision).unwrap_or(i64::MAX)
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                        row.get::<_, String>(5)?,
                        row.get::<_, i64>(6)?,
                    ))
                },
            )
            .optional()
            .map_err(db)?;
        row.map(
            |(
                document_id,
                revision,
                path,
                digest,
                head_commit,
                operation_id,
                created_at_ms,
            )| {
                Ok(MemoryDocumentRevisionRecord {
                    document_id: parse_id(&document_id, "document")?,
                    revision: u64::try_from(revision).unwrap_or(u64::MAX),
                    path,
                    digest,
                    head_commit,
                    operation_id: parse_id(&operation_id, "operation")?,
                    created_at_ms,
                })
            },
        )
        .transpose()
    }

    /// Every current document of one subject, newest first.
    pub fn memory_documents(
        &self,
        agent_id: EntityId,
        include_retired: bool,
    ) -> Result<Vec<MemoryDocumentRecord>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT {DOCUMENT_COLUMNS} FROM memory_documents
                  WHERE agent_id=?1 AND (?2 OR retired=0)
                  ORDER BY updated_at_ms DESC, document_id"
            ))
            .map_err(db)?;
        let rows = stmt
            .query_map(params![agent_id.to_string(), include_retired], row_to_document)
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        rows.into_iter().map(|row| row.finish()).collect()
    }

    /// Every published version of one document, oldest first. This is the
    /// version navigation of the surface: reading an old revision never
    /// resurrects it as current.
    pub fn memory_document_revisions(
        &self,
        document_id: EntityId,
    ) -> Result<Vec<MemoryDocumentRevisionRecord>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut stmt = conn
            .prepare(
                "SELECT document_id, revision, path, digest, head_commit, operation_id,
                        created_at_ms
                   FROM memory_document_revisions WHERE document_id=?1 ORDER BY revision",
            )
            .map_err(db)?;
        let rows = stmt
            .query_map(params![document_id.to_string()], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, i64>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, i64>(6)?,
                ))
            })
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        rows.into_iter()
            .map(|(document_id, revision, path, digest, head_commit, operation_id, created_at_ms)| {
                Ok(MemoryDocumentRevisionRecord {
                    document_id: parse_id(&document_id, "document")?,
                    revision: u64::try_from(revision).unwrap_or(u64::MAX),
                    path,
                    digest,
                    head_commit,
                    operation_id: parse_id(&operation_id, "operation")?,
                    created_at_ms,
                })
            })
            .collect()
    }

    /// The document a legacy entry migrated into. Old entry ids keep reading
    /// back their own history; this read is the bridge, not a second current.
    pub fn memory_document_by_entry(
        &self,
        entry_id: EntityId,
    ) -> Result<Option<MemoryDocumentRecord>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let document_id: Option<String> = conn
            .query_row(
                "SELECT document_id FROM memory_document_migrations
                  WHERE entry_id=?1 AND state='migrated' AND document_id IS NOT NULL",
                params![entry_id.to_string()],
                |row| row.get(0),
            )
            .optional()
            .map_err(db)?;
        match document_id {
            Some(document_id) => {
                let document_id = parse_id(&document_id, "document")?;
                let row = conn
                    .query_row(
                        &format!("SELECT {DOCUMENT_COLUMNS} FROM memory_documents WHERE document_id=?1"),
                        params![document_id.to_string()],
                        row_to_document,
                    )
                    .optional()
                    .map_err(db)?;
                row.map(|row| row.finish()).transpose()
            }
            None => Ok(None),
        }
    }

    /// Search the current document surface. The query is a literal substring
    /// with LIKE metacharacters escaped: Chinese retrieval needs substring
    /// semantics (`unicode61` treats a run of Han characters as one token,
    /// so a tokenized query cannot locate "深刻" inside "我的深刻记忆").
    pub fn search_memory_documents(
        &self,
        agent_id: EntityId,
        query: &str,
        limit: usize,
        including_retired: bool,
    ) -> Result<Vec<MemoryDocumentSearchHit>, ShenkoError> {
        let query = query.trim();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.ledger.conn.lock();
        // Migration runs once. A later forget/correction retires the original
        // copy for search, never a document the subject edited or moved. Keep
        // the committed tree and migration receipt intact, even on a rebuild.
        let mut stmt = conn
            .prepare(
                "WITH hits AS (
                    SELECT document_id, path, revision, digest,
                           retired OR (revision=1 AND (document_id, path, digest) IN (
                               SELECT m.document_id, m.path, m.digest
                                 FROM memory_document_migrations m
                                 JOIN memory_entries e ON e.entry_id=m.entry_id AND e.agent_id=m.agent_id
                                WHERE m.agent_id=?1 AND m.state='migrated'
                                  AND m.document_id IS NOT NULL AND m.digest IS NOT NULL
                                  AND m.path='legacy/entries/' || m.entry_id || '.md'
                                  AND (e.deleted<>0 OR e.superseded_by IS NOT NULL)
                           )) AS is_retired
                      FROM memory_document_index
                     WHERE agent_id=?1 AND body LIKE ?3 ESCAPE '\\'
                 )
                 SELECT document_id, path, revision, digest, is_retired FROM hits
                  WHERE ?2 OR is_retired=0
                  ORDER BY revision DESC, document_id LIMIT ?4",
            )
            .map_err(db)?;
        let rows = stmt
            .query_map(
                params![
                    agent_id.to_string(),
                    including_retired,
                    like_pattern(query),
                    limit.clamp(1, 4096) as i64,
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, bool>(4)?,
                    ))
                },
            )
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        rows.into_iter()
            .map(|(document_id, path, revision, digest, retired)| {
                Ok(MemoryDocumentSearchHit {
                    document_id: parse_id(&document_id, "document")?,
                    path,
                    revision: u64::try_from(revision).unwrap_or(u64::MAX),
                    digest,
                    retired,
                })
            })
            .collect()
    }

    /// Rebuild the whole document search index from the committed versions
    /// and their content-addressed bytes. A lost or corrupt index costs a
    /// search, never a document: the committed tree is read directly.
    pub fn rebuild_memory_document_index(&self) -> Result<usize, ShenkoError> {
        self.ledger.with_mutation(|| {
            let mut conn = self.ledger.conn.lock();
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db)?;
            // The snapshot is read under the transaction that replaces the
            // index: a publication that lands mid-read cannot be dropped from
            // search while its authoritative row stays current.
            let documents = read_all_documents(&tx)?;
            tx.execute("DELETE FROM memory_document_index", []).map_err(db)?;
            let mut rebuilt = 0usize;
            for record in &documents {
                let bytes = self
                    .cas
                    .read_object(&Digest(record.digest.clone()))
                    .map_err(|error| {
                        ShenkoError::storage(format!("read committed document bytes: {error}"))
                    })?;
                let body = String::from_utf8(bytes)
                    .map_err(|_| ShenkoError::storage("committed document bytes are not UTF-8"))?;
                // A retirement increments the row's revision without appending
                // a version: the rebuilt hit must name the revision whose
                // bytes the index actually holds, or reading the hit back
                // names a version that never existed.
                let revision = if record.retired {
                    retained_revision(&tx, record)?
                } else {
                    record.revision
                };
                tx.execute(
                    "INSERT INTO memory_document_index
                        (document_id, agent_id, path, revision, digest, retired, body)
                     VALUES(?1,?2,?3,?4,?5,?6,?7)",
                    params![
                        record.document_id.to_string(),
                        record.agent_id.to_string(),
                        record.path,
                        i64::try_from(revision).unwrap_or(i64::MAX),
                        record.digest,
                        record.retired,
                        body,
                    ],
                )
                .map_err(db)?;
                rebuilt += 1;
            }
            tx.commit().map_err(db)?;
            Ok(rebuilt)
        }, storage_failure)
    }

    /// Record one migration journal row. The journal is idempotent per entry
    /// id and is only ever written after a real publish or a real failure,
    /// so a retry never double-counts or rewrites history.
    pub fn record_memory_document_migration(
        &self,
        update: &MemoryDocumentMigrationUpdate,
    ) -> Result<(), ShenkoError> {
        if !matches!(update.state.as_str(), "migrated" | "failed" | "skipped") {
            return Err(ShenkoError::conflict(format!(
                "unknown memory document migration state: {}",
                update.state
            )));
        }
        if let Some(digest) = &update.digest {
            validate_digest(digest)?;
        }
        self.ledger.with_mutation(|| {
            self.ledger.conn.lock().execute(
                "INSERT INTO memory_document_migrations
                    (entry_id, agent_id, state, document_id, path, digest, reason, attempts,
                     updated_at_ms)
                 VALUES(?1,?2,?3,?4,?5,?6,?7,1,?8)
                 ON CONFLICT(entry_id) DO UPDATE SET state=excluded.state,
                    document_id=excluded.document_id, path=excluded.path,
                    digest=excluded.digest, reason=excluded.reason,
                    attempts=memory_document_migrations.attempts+1,
                    updated_at_ms=excluded.updated_at_ms",
                params![
                    update.entry_id.to_string(),
                    update.agent_id.to_string(),
                    update.state,
                    update.document_id.map(|id| id.to_string()),
                    update.path,
                    update.digest,
                    update.reason,
                    now_ms(),
                ],
            ).map_err(db)?;
            Ok(())
        }, storage_failure)
    }

    /// One migration journal row.
    pub fn memory_document_migration(
        &self,
        entry_id: EntityId,
    ) -> Result<Option<MemoryDocumentMigrationRecord>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        conn.query_row(
            "SELECT entry_id, agent_id, state, document_id, path, digest, reason, attempts,
                    updated_at_ms
               FROM memory_document_migrations WHERE entry_id=?1",
            params![entry_id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, i64>(7)?,
                    row.get::<_, i64>(8)?,
                ))
            },
        )
        .optional()
        .map_err(db)?
        .map(
            |(entry_id, agent_id, state, document_id, path, digest, reason, attempts, updated_at_ms)| {
                Ok(MemoryDocumentMigrationRecord {
                    entry_id: parse_id(&entry_id, "entry")?,
                    agent_id: parse_id(&agent_id, "agent")?,
                    state,
                    document_id: document_id
                        .map(|id| parse_id(&id, "document"))
                        .transpose()?,
                    path,
                    digest,
                    reason,
                    attempts: u64::try_from(attempts).unwrap_or(u64::MAX),
                    updated_at_ms,
                })
            },
        )
        .transpose()
    }

    /// Legacy entries still to migrate: unmigrated, or failed with a real
    /// reason. Already-migrated entries never appear again, so the entry
    /// projection cannot resume writing what the document surface owns.
    ///
    /// The order is fair rather than by identity: never-attempted entries
    /// first, then failed ones by their most recent attempt. An entry whose
    /// migration keeps failing moves to the back of the queue on every
    /// attempt, so one permanently broken entry cannot hold the whole page
    /// and starve every entry behind it, while still staying retryable.
    ///
    /// With `due_at_ms`, a failed entry waits after each attempt: 10 seconds,
    /// doubled per attempt, at most one hour. Every attempt leaves a durable
    /// intent, so a resident loop must not repeat them at its own rate.
    pub fn pending_memory_document_migration_page(
        &self,
        agent_id: EntityId,
        due_at_ms: Option<i64>,
        limit: usize,
    ) -> Result<Vec<MemoryEntry>, ShenkoError> {
        let ids = {
            let conn = self.ledger.conn.lock();
            let mut stmt = conn
                .prepare(
                    "SELECT m.entry_id FROM memory_entries m
                      LEFT JOIN memory_document_migrations j ON j.entry_id = m.entry_id
                      WHERE m.agent_id=?1
                        AND (j.entry_id IS NULL OR (j.state='failed' AND (?3 IS NULL
                          OR j.updated_at_ms + MIN(3600000, 5000 << MIN(j.attempts, 10)) <= ?3)))
                      ORDER BY (j.entry_id IS NOT NULL),
                        COALESCE(j.updated_at_ms, 0), m.entry_id
                      LIMIT ?2",
                )
                .map_err(db)?;
            stmt.query_map(
                params![
                    agent_id.to_string(),
                    limit.clamp(1, 4096) as i64,
                    due_at_ms,
                ],
                |row| row.get::<_, String>(0),
            )
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?
        };
        ids.into_iter()
            .map(|id| {
                let id = parse_id(&id, "entry")?;
                self.memory_entry(id)?
                    .ok_or_else(|| ShenkoError::not_found("memory entry"))
            })
            .collect()
    }

    /// How many legacy entries of one subject still have no document.
    pub fn unmigrated_memory_entry_count(&self, agent_id: EntityId) -> Result<usize, ShenkoError> {
        let conn = self.ledger.conn.lock();
        conn.query_row(
            "SELECT COUNT(*) FROM memory_entries m
              LEFT JOIN memory_document_migrations j ON j.entry_id = m.entry_id
              WHERE m.agent_id=?1 AND (j.entry_id IS NULL OR j.state='failed')",
            [agent_id.to_string()],
            |row| row.get::<_, i64>(0),
        )
        .map(|count| count as usize)
        .map_err(db)
    }

    /// How many entries of one subject already migrated. Migration progress
    /// is observable rather than inferred from the file tree.
    pub fn migrated_memory_document_count(&self, agent_id: EntityId) -> Result<u64, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memory_document_migrations
                  WHERE agent_id=?1 AND state='migrated'",
                params![agent_id.to_string()],
                |row| row.get(0),
            )
            .map_err(db)?;
        Ok(u64::try_from(count).unwrap_or(u64::MAX))
    }

    /// The published document tree state. An absent row means no document
    /// change was ever published here, which is a first boot, not an error.
    pub fn memory_document_tree(&self) -> Result<MemoryDocumentTreeState, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let row: Option<(String, i64)> = conn
            .query_row(
                "SELECT head_commit, tree_revision FROM memory_document_tree WHERE singleton=1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db)?;
        Ok(match row {
            Some((head, revision)) => MemoryDocumentTreeState {
                head_commit: (!head.is_empty()).then_some(head),
                tree_revision: u64::try_from(revision).unwrap_or(u64::MAX),
            },
            None => MemoryDocumentTreeState::default(),
        })
    }
}

/// Every document row, retired ones included, in one read. Reading it from
/// the caller's connection keeps the read and what it enables atomic.
fn read_all_documents(conn: &rusqlite::Connection) -> Result<Vec<MemoryDocumentRecord>, ShenkoError> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT {DOCUMENT_COLUMNS} FROM memory_documents ORDER BY document_id"
        ))
        .map_err(db)?;
    let rows = stmt
        .query_map([], row_to_document)
        .map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(db)?;
    rows.into_iter().map(|row| row.finish()).collect()
}

fn tree_row(tx: &rusqlite::Transaction<'_>) -> Result<Option<(String, u64)>, ShenkoError> {
    let row: Option<(String, i64)> = tx
        .query_row(
            "SELECT head_commit, tree_revision FROM memory_document_tree WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(db)?;
    Ok(row.map(|(head, revision)| (head, u64::try_from(revision).unwrap_or(u64::MAX))))
}

/// The admission one durable intent carries at its state. A committed intent
/// answers with its own receipt; a retained candidate or an admitted change
/// answers with the tree revision publication compares against.
fn admission_for_state(
    state: MemoryDocumentIntentState,
    receipt: Option<MemoryDocumentCommitReceipt>,
    tree_revision: u64,
) -> Result<MemoryDocumentAdmission, ShenkoError> {
    Ok(match state {
        MemoryDocumentIntentState::Candidate => MemoryDocumentAdmission::Candidate {
            expected_tree_revision: tree_revision,
        },
        MemoryDocumentIntentState::Committed => MemoryDocumentAdmission::Replayed(
            receipt.ok_or_else(|| {
                ShenkoError::storage("committed memory document intent has no receipt")
            })?,
        ),
        MemoryDocumentIntentState::Accepted => MemoryDocumentAdmission::Accepted {
            expected_tree_revision: tree_revision,
        },
        MemoryDocumentIntentState::Failed | MemoryDocumentIntentState::Conflicted => {
            MemoryDocumentAdmission::Rejected
        }
    })
}

/// The revision whose bytes a retired document's index row holds. A
/// retirement increments the row's revision without appending a version, so
/// the retained content is identified by the last version that holds exactly
/// these bytes; a document that never gained a version keeps its own.
fn retained_revision(
    tx: &rusqlite::Transaction<'_>,
    record: &MemoryDocumentRecord,
) -> Result<u64, ShenkoError> {
    let row: Option<Option<i64>> = tx
        .query_row(
            "SELECT MAX(revision) FROM memory_document_revisions
              WHERE document_id=?1 AND digest=?2",
            params![record.document_id.to_string(), record.digest],
            |row| row.get(0),
        )
        .optional()
        .map_err(db)?;
    Ok(row
        .flatten()
        .map(|revision| u64::try_from(revision).unwrap_or(u64::MAX))
        .unwrap_or(record.revision))
}

fn read_memory_document_intent(
    conn: &rusqlite::Connection,
    operation_id: EntityId,
) -> Result<Option<MemoryDocumentIntentRecord>, ShenkoError> {
    conn.query_row(
        "SELECT operation_id, agent_id, branch_id, op, payload_json, expected_head, summary,
                sources_json, provenance, expected_tree_revision, state, head_commit,
                receipt_json, reason, created_at_ms, updated_at_ms
           FROM memory_document_intents WHERE operation_id=?1",
        params![operation_id.to_string()],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, String>(6)?,
                row.get::<_, String>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, i64>(9)?,
                row.get::<_, String>(10)?,
                row.get::<_, Option<String>>(11)?,
                row.get::<_, Option<String>>(12)?,
                row.get::<_, Option<String>>(13)?,
                row.get::<_, i64>(14)?,
                row.get::<_, i64>(15)?,
            ))
        },
    )
    .optional()
    .map_err(db)?
    .map(
        |(
            operation_id,
            agent_id,
            branch_id,
            op,
            payload_json,
            expected_head,
            summary,
            sources_json,
            provenance,
            expected_tree_revision,
            state,
            head_commit,
            receipt_json,
            reason,
            created_at_ms,
            updated_at_ms,
        )| {
            let state = match state.as_str() {
                "accepted" => MemoryDocumentIntentState::Accepted,
                "candidate" => MemoryDocumentIntentState::Candidate,
                "committed" => MemoryDocumentIntentState::Committed,
                "failed" => MemoryDocumentIntentState::Failed,
                "conflicted" => MemoryDocumentIntentState::Conflicted,
                other => {
                    return Err(ShenkoError::storage(format!(
                        "unknown memory document intent state: {other}"
                    )));
                }
            };
            Ok(MemoryDocumentIntentRecord {
                operation_id: parse_id(&operation_id, "operation")?,
                agent_id: parse_id(&agent_id, "agent")?,
                branch_id: parse_id(&branch_id, "branch")?,
                op,
                payload: serde_json::from_str(&payload_json)?,
                expected_head,
                expected_tree_revision: u64::try_from(expected_tree_revision)
                    .unwrap_or(u64::MAX),
                summary,
                sources: serde_json::from_str(&sources_json)?,
                provenance,
                state,
                head_commit,
                receipt: receipt_json
                    .map(|json| serde_json::from_str(&json))
                    .transpose()?,
                reason,
                created_at_ms,
                updated_at_ms,
            })
        },
    )
    .transpose()
}

impl Store {
    /// Retain both original reservations across document admission, file/Git
    /// publication and settlement. A read view never inherits this custody.
    pub fn reserve_documents(&mut self, publication: crate::store::StorePublication,
        permit: std::sync::Arc<shenko_types::installation::InstallationPermit>) -> anyhow::Result<()> {
        anyhow::ensure!(permit.is_offline() && self.ledger.installation.is_some(), "offline installation required");
        self.validate_installation_permit(&permit)?;
        publication.validate_cas(self.cas.base())?;
        self.document_reservation = Some((permit, publication));
        Ok(())
    }

    fn document_mutation<T>(&self, write: impl FnOnce() -> Result<T, ShenkoError>) -> Result<T, ShenkoError> {
        if let Some((permit, publication)) = &self.document_reservation {
            let lease = publication.retain_cas(&self.cas).map_err(crate::store::storage_error)?;
            self.ledger.with_owned_installation_mutation(&lease, Some(permit), true, write, storage_failure)
        } else {
            self.ledger.with_mutation(write, storage_failure)
        }
    }

    /// The archive covers cognition. This companion database retains local
    /// queues, attempt identities and receipts which never travel to peers.
    pub fn seal_local_boundary(&self, destination: &std::path::Path) -> anyhow::Result<Vec<String>> {
        anyhow::ensure!(self.document_reservation.is_some(), "missing document reservation");
        let conn = self.ledger.conn.lock();
        conn.execute("VACUUM INTO ?1", [destination.to_str().ok_or_else(|| anyhow::anyhow!("invalid backup path"))?])?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(destination, std::fs::Permissions::from_mode(0o600))?;
        }
        let backup = rusqlite::Connection::open_with_flags(destination, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        let integrity: String = backup.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        anyhow::ensure!(integrity == "ok", "invalid boundary backup");
        let mut query = backup.prepare("SELECT operation_id FROM operations WHERE json_extract(data,'$.effect_status')='unknown' AND json_extract(data,'$.outcome') IS NULL ORDER BY operation_id")?;
        Ok(query.query_map([], |row| row.get(0))?.collect::<rusqlite::Result<_>>()?)
    }

    pub fn boundary_backup_digest(path: &std::path::Path) -> anyhow::Result<String> {
        let mut hash = blake3::Hasher::new();
        std::io::copy(&mut std::fs::File::open(path)?, &mut hash)?;
        Ok(hash.finalize().to_hex().to_string())
    }

    pub fn boundary_notices(&self, branch: EntityId, step: u64) -> Result<Vec<String>, ShenkoError> {
        let conn = self.ledger.conn.lock();
        let mut query = conn.prepare("SELECT data FROM local_boundary_notices WHERE branch_id=?1 AND step_no=?2 ORDER BY rowid").map_err(db)?;
        query.query_map(params![branch.to_string(),step], |row| row.get(0)).map_err(db)?.collect::<rusqlite::Result<_>>().map_err(db)
    }

    /// Record a terminal non-commit maintenance disclosure notice under offline
    /// custody (idempotent by operation_id). Never mutates the document tree.
    pub fn record_maintenance_boundary_notice(
        &self,
        operation_id: EntityId,
        branch: EntityId,
        step: u64,
        notice_json: &str,
    ) -> Result<(), ShenkoError> {
        if self.document_reservation.is_none() {
            return Err(ShenkoError::conflict("maintenance notice requires offline custody"));
        }
        self.document_mutation(|| {
            let mut conn = self.ledger.conn.lock();
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(db)?;
            tx.execute(
                "INSERT OR IGNORE INTO local_boundary_notices VALUES (?1,?2,?3,?4)",
                params![operation_id.to_string(), branch.to_string(), step, notice_json],
            )
            .map_err(db)?;
            tx.commit().map_err(db)?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest_of(data: &[u8]) -> String { Digest::blake3(data).to_string() }

    fn test_request(op: &str, changes: Vec<MemoryDocumentChange>) -> MemoryDocumentRequest {
        MemoryDocumentRequest {
            operation_id: EntityId::new(),
            agent_id: EntityId::new(),
            branch_id: EntityId::new(),
            op: op.to_string(),
            payload: MemoryDocumentPayload { changes, resolved: Vec::new() },
            expected_head: String::new(),
            summary: String::new(),
            sources: Vec::new(),
            provenance: Some("test:subject-operation".to_string()),
        }
    }

    #[test]
    fn rejects_unknown_operations_and_unsafe_paths() {
        let mut request = test_request("delete-everything", vec![MemoryDocumentChange {
            path: "MEMORY.md".into(),
            content_digest: Some(digest_of(b"x")),
        }]);
        // No store: the guard is the protocol, not the persistence.
        assert!(matches!(
            submit_without_store(&mut request).unwrap_err(),
            ShenkoError::Conflict(_)
        ));
        request.op = MEMORY_DOC_OP_CREATE.to_string();
        for path in ["", "/abs.md", "a/../b.md", "knowledge/scope.md", ".git/config", "a//b.md", "a\\b.md"] {
            request.payload.changes[0].path = path.to_string();
            assert!(
                matches!(submit_without_store(&mut request).unwrap_err(), ShenkoError::Conflict(_)),
                "path must be refused: {path:?}"
            );
        }
        assert!(is_valid_document_path("MEMORY.md"));
        assert!(is_valid_document_path("journal/2026-12.md"));
    }

    fn submit_without_store(
        request: &mut MemoryDocumentRequest,
    ) -> Result<MemoryDocumentAdmission, ShenkoError> {
        // The path/op guards run before any store access, so a refusal here
        // proves the guard without constructing a ledger.
        if !is_supported_memory_doc_op(&request.op) {
            return Err(ShenkoError::conflict(format!(
                "unsupported memory document operation: {}",
                request.op
            )));
        }
        if request.payload.changes.is_empty() {
            return Err(ShenkoError::conflict("memory document change set is empty"));
        }
        let mut seen: Vec<&str> = Vec::new();
        for change in &request.payload.changes {
            validate_document_path(&change.path)?;
            if seen.contains(&change.path.as_str()) {
                return Err(ShenkoError::conflict(format!(
                    "memory document change set repeats a path: {}",
                    change.path
                )));
            }
            seen.push(&change.path);
            if let Some(digest) = &change.content_digest {
                validate_digest(digest)?;
            }
        }
        Ok(MemoryDocumentAdmission::Accepted { expected_tree_revision: 0 })
    }

    #[test]
    fn frontmatter_carries_stable_identity_and_nothing_else() {
        let id = EntityId::new();
        let body = format!("---\ndocument_id: {id}\nkind: note\n---\n\n正文\n");
        assert_eq!(document_id_from_body(body.as_bytes()), Some(id));
        assert_eq!(document_id_from_body(b"# no frontmatter\n"), None);
        assert_eq!(document_id_from_body("---\ndocument_id: not-an-id\n---\n".as_bytes()), None);
        assert_eq!(document_id_from_body("---\nkind: note\n---\n".as_bytes()), None);
        // The id line is only read from the first frontmatter block.
        let late = format!("---\nkind: note\n---\n\ndocument_id: {id}\n");
        assert_eq!(document_id_from_body(late.as_bytes()), None);
    }

    #[test]
    fn digest_guard_rejects_non_canonical_digests() {
        assert!(validate_digest(&digest_of(b"bytes")).is_ok());
        for bad in ["", "sha256:abc", "blake3:abc", "blake3:zz"] {
            assert!(validate_digest(bad).is_err(), "digest must be refused: {bad}");
        }
    }
}
