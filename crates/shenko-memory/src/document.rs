//! The document memory surface — the subject's organized Markdown working
//! tree, published through one recoverable commit chain.
//!
//! `/memory` is a real versioned Markdown repository the subject organizes
//! itself: a short `MEMORY.md` entry, subject-chosen topic directories, no
//! forced taxonomy. Ordinary file operations (`create`, `edit`, `move`,
//! `split`, `merge`, delete) are how the subject works; every one of them is
//! a **candidate**, never a committed fact. This module takes candidates,
//! seals them into CAS, records a durable intent with the expected tree
//! revision, and publishes the whole change set in one atomic Git commit
//! whose receipt is written in the same SQLite transaction.
//!
//! Consequences the tests pin down:
//!
//! * A bare file or Git change never becomes current memory. Publishing
//!   requires the exact expected head and refuses a foreign worktree change
//!   rather than adopting it silently (the change is retained).
//! * A stale candidate (the tree moved under it) is a persistent conflict.
//! * A crash between the Git commit and the ledger apply is recovered by
//!   verifying that the recorded head's tree differs from the current head
//!   only in this change set's paths; otherwise the intent conflicts and the
//!   candidate stays.
//! * Identity is stable across moves: the file carries its `document_id`
//!   frontmatter line, so renaming a document keeps its revision history,
//!   and a split part that carries the parent id keeps the parent's history.
//!
//! * A filesystem change is only a candidate until the subject's own
//!   operation attributes it to the subject. An unattested change is
//!   retained, observable and never published on anybody's behalf.
//!
//! The legacy entry projection under `knowledge/`, entry ids, tombstones,
//! supersession chains and original bytes are untouched here; migration is
//! one-way and journaled in the store, and a forgotten entry migrates as a
//! retired version of itself.
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, ensure};
use shenko_store::{
    MemoryDocumentAdmission, MemoryDocumentChange, MemoryDocumentCommitReceipt,
    MemoryDocumentIntentRecord, MemoryDocumentIntentState, MemoryDocumentPayload,
    MemoryDocumentRecord, MemoryDocumentRequest, MemoryDocumentTreeState,
    MEMORY_DOC_OP_CREATE, MEMORY_DOC_OP_MERGE, MEMORY_DOC_OP_MOVE, MEMORY_DOC_OP_RETIRE,
    MEMORY_DOC_OP_REVISE, MEMORY_DOC_OP_SPLIT, Store, document_id_from_body,
    is_valid_document_path, validate_memory_document_payload,
};
use shenko_types::error::ShenkoError;
use shenko_types::ids::EntityId;
use shenko_types::object::Digest;

use crate::excerpt::excerpt_for;
use crate::knowledge::{DocumentTreeChange, GitKnowledgeStore, render_entry};
use crate::pinned::PinnedParent;

/// Maximum bytes one document candidate may carry. A larger write is refused
/// as a candidate; the subject splits it, which is the surface's own answer
/// to unbounded documents.
const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;

/// CAS namespace/codec of a document candidate, the same shape the memory
/// intent path already uses for its sealed content.
const DOCUMENT_MEDIA_TYPE: &str = "text/markdown";
const DOCUMENT_NAMESPACE: &str = "memory-documents";
const DOCUMENT_CODEC: &str = "text";
const DOCUMENT_CODEC_MAJOR: u32 = 1;

/// The default seed entry. It is deliberately short: a replaceable default
/// policy, not a required taxonomy, and it does not hold the knowledge.
/// The tree an unborn repository diffs against. Git's empty tree is a fixed
/// object id, so the first publication's interrupted commit is verifiable
/// without inventing a head that does not exist.
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

const DEFAULT_ENTRY_PATH: &str = "MEMORY.md";
const DEFAULT_ENTRY_BODY: &str = "# MEMORY.md\n\
\n\
主体的短入口。这里只保留当前重要的知识，以及指向主题文档的链接。\n\
详细内容写在主题文档里；目录和文件名由你自己决定，没有固定分类。\n\
\n\
## 当前重要\n\
\n\
- （暂无）\n";

/// One path of a candidate change, with its exact bytes (`None` removes the
/// document from the current tree).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryDocumentFileChange {
    pub path: String,
    pub content: Option<Vec<u8>>,
    /// Publish this version as retired: readable history, not current
    /// knowledge. A migration of a forgotten entry states it here.
    pub retired: bool,
}

/// A document change as the caller states it, in bytes.
#[derive(Debug, Clone)]
pub struct MemoryDocumentChangeRequest {
    pub operation_id: EntityId,
    pub agent_id: EntityId,
    pub branch_id: EntityId,
    /// One of the `MEMORY_DOC_OP_*` operations; the intake path derives the
    /// honest one from the change set.
    pub op: String,
    pub changes: Vec<MemoryDocumentFileChange>,
    /// `None` resolves to the tree head recorded at admission time.
    pub expected_head: Option<String>,
    pub summary: String,
    pub sources: Vec<String>,
    /// The subject operation that authorized this change. A request without
    /// it is retained as a candidate and never published: an unattested
    /// filesystem change is not the subject's work.
    pub provenance: Option<String>,
}

/// One committed document, read back from its content-addressed bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryDocumentRead {
    pub record: MemoryDocumentRecord,
    pub body: Vec<u8>,
}

/// A search hit over the current document surface.
#[derive(Debug, Clone, PartialEq)]
pub struct MemoryDocumentHit {
    pub record: MemoryDocumentRecord,
    pub excerpt: crate::excerpt::MatchExcerpt,
}

/// What one publish call did. Nothing here implies a commit that did not
/// produce a verified receipt.
#[derive(Debug, Clone, PartialEq)]
pub enum MemoryDocumentPublishOutcome {
    Committed(MemoryDocumentCommitReceipt),
    /// The same operation was already committed; the original receipt replays.
    Replayed(MemoryDocumentCommitReceipt),
    /// The intent already reached a terminal non-commit outcome.
    Rejected { reason: String },
    /// The tree or the worktree moved under this candidate. The candidate is
    /// retained exactly as admitted; nothing was published.
    Conflicted { reason: String },
    /// Materializing the candidate failed. The candidate is retained.
    Failed { reason: String },
}

/// The result of one migration pass over legacy entries.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemoryDocumentMigrationOutcome {
    pub migrated: usize,
    pub failed: usize,
    pub remaining: usize,
}

/// The subject's organized document working surface.
pub struct MemoryDocumentStore {
    store: Arc<Store>,
    knowledge: Arc<GitKnowledgeStore>,
    /// 每个主体已经持久接纳或隔离的连续观察位置。
    admitted_through: parking_lot::Mutex<HashMap<EntityId, i64>>,
}

impl MemoryDocumentStore {
    /// Open the document surface over an existing memory repository and
    /// ledger. The repository itself is owned by [`GitKnowledgeStore`]; this
    /// surface publishes into it under the same whole-repository lock.
    pub fn open(store: Arc<Store>, knowledge: Arc<GitKnowledgeStore>) -> Result<Self> {
        Ok(Self { store, knowledge, admitted_through: Default::default() })
    }

    pub fn root(&self) -> &Path {
        self.knowledge.root()
    }

    /// The durable tree state: head commit and applied change-set count.
    /// Verify that the Git worktree contains no unmanaged dirty or untracked
    /// non-reserved files before admitting or recovering an offline revision.
    pub fn verify_clean_worktree(&self) -> Result<()> {
        for (status, dirty) in self.knowledge.status_entries()? {
            if is_reserved_path(&dirty) || status.ends_with(' ') {
                continue;
            }
            anyhow::bail!("unmanaged worktree change present: {dirty}");
        }
        Ok(())
    }

    pub fn tree_state(&self) -> Result<MemoryDocumentTreeState> {
        Ok(self.store.memory_document_tree()?)
    }

    /// Publish the default short entry on a first boot. It is only ever
    /// seeded when the repository holds no commit and no document: an
    /// existing installation keeps whatever the subject organized, and an
    /// empty `MEMORY.md` is never fabricated over real documents.
    pub fn ensure_default_entry(&self, agent_id: EntityId, branch_id: EntityId) -> Result<bool> {
        if self.tree_state()?.head_commit.is_some() {
            return Ok(false);
        }
        if !self.store.memory_documents(agent_id, true)?.is_empty() {
            return Ok(false);
        }
        if !self.knowledge.head_or_empty()?.is_empty() {
            return Ok(false);
        }
        // A first boot may find a directory whose Git metadata went missing:
        // whatever the subject already wrote is memory, so it is published as
        // the subject's own content instead of being replaced by the seed.
        let existing = std::fs::read(self.knowledge.root().join(DEFAULT_ENTRY_PATH)).ok();
        let content = match existing {
            Some(bytes) if !bytes.is_empty() && bytes != DEFAULT_ENTRY_BODY.as_bytes() => bytes,
            _ => DEFAULT_ENTRY_BODY.as_bytes().to_vec(),
        };
        let operation_id = EntityId::derived(
            "memory-document-default-entry",
            format!("{}:{}", DEFAULT_ENTRY_PATH, Digest::blake3(&content)).as_bytes(),
        );
        let request = MemoryDocumentChangeRequest {
            operation_id,
            agent_id,
            branch_id,
            op: MEMORY_DOC_OP_CREATE.to_string(),
            changes: vec![MemoryDocumentFileChange {
                path: DEFAULT_ENTRY_PATH.to_string(),
                content: Some(content),
                retired: false,
            }],
            expected_head: Some(String::new()),
            summary: "seed the default short memory entry".to_string(),
            sources: vec!["seed:default-entry".to_string()],
            provenance: Some("seed:default-entry".to_string()),
        };
        self.submit(&request)?;
        self.publish(operation_id)?;
        Ok(true)
    }

    /// Seal the candidate bytes and admit the change durably. Admission
    /// proves nothing about the commit; it only makes the change recoverable.
    pub fn submit(&self, request: &MemoryDocumentChangeRequest) -> Result<MemoryDocumentAdmission> {
        ensure!(
            !request.changes.is_empty(),
            ShenkoError::conflict("document change set is empty")
        );
        // An operation that already holds a durable intent replays it before
        // anything is resolved again: the resolution, and the identities it
        // minted, belong to the recorded candidate. Re-resolving the same
        // operation would derive new identities and re-admit a change set the
        // ledger already holds under the old ones.
        if let Some(existing) = self.store.memory_document_intent(request.operation_id)? {
            return Ok(self.store.memory_document_admission(&existing)?);
        }
        // Encoding is decided before anything is sealed or committed: a
        // candidate that is not text cannot become a document, and letting it
        // reach Git would strand the commit chain behind a failed apply.
        for change in &request.changes {
            if let Some(bytes) = &change.content {
                ensure!(
                    std::str::from_utf8(bytes).is_ok(),
                    ShenkoError::conflict(format!("document candidate is not UTF-8 text: {}", change.path))
                );
            }
        }
        let mut sealed: Vec<MemoryDocumentChange> = Vec::with_capacity(request.changes.len());
        for change in &request.changes {
            let digest = match &change.content {
                Some(bytes) => {
                    ensure!(
                        bytes.len() <= MAX_DOCUMENT_BYTES,
                        ShenkoError::conflict(format!(
                            "document candidate exceeds {MAX_DOCUMENT_BYTES} bytes: {}", change.path
                        ))
                    );
                    Some(self.seal_candidate(&change.path, bytes)?)
                }
                None => None,
            };
            sealed.push(MemoryDocumentChange { path: change.path.clone(), content_digest: digest });
        }
        // The resolution is recorded now, not at publish time: a new identity
        // is durable before its bytes are committed, and publication can see
        // what each identity held when this candidate was taken.
        let resolved =
            self.resolve_change_set(request.agent_id, request.operation_id, &request.changes)?;
        let expected_head = match &request.expected_head {
            Some(head) => head.clone(),
            // The repository head is the base this change set starts from:
            // the first document publication creates the tree row on top of
            // it, whether or not legacy projection commits already exist.
            None => self.knowledge.head_or_empty()?,
        };
        let admitted = self.store.submit_memory_document(&MemoryDocumentRequest {
            operation_id: request.operation_id,
            agent_id: request.agent_id,
            branch_id: request.branch_id,
            op: request.op.clone(),
            payload: MemoryDocumentPayload { changes: sealed, resolved },
            expected_head,
            summary: request.summary.clone(),
            sources: request.sources.clone(),
            provenance: request.provenance.clone(),
        })?;
        Ok(admitted)
    }

    /// Resolve every change of a change set against the committed tree: which
    /// identity owns each path, what that identity held now, and the exact
    /// bytes publication must write. A new identity is generated here and made
    /// durable, so a crash before the commit cannot hand the document a
    /// different one.
    fn resolve_change_set(
        &self,
        agent_id: EntityId,
        operation_id: EntityId,
        changes: &[MemoryDocumentFileChange],
    ) -> Result<Vec<shenko_store::MemoryDocumentResolvedChange>> {
        let removals: Vec<&str> = changes
            .iter()
            .filter(|change| change.content.is_none())
            .map(|change| change.path.as_str())
            .collect();
        let mut resolved = Vec::with_capacity(changes.len());
        let mut identities: Vec<EntityId> = Vec::with_capacity(changes.len());
        for change in changes {
            let Some(bytes) = &change.content else {
                let record = self
                    .store
                    .memory_document_at_path(agent_id, &change.path)?
                    .ok_or_else(|| {
                        ShenkoError::conflict(format!("document retirement names no current document: {}", change.path))
                    })?;
                resolved.push(shenko_store::MemoryDocumentResolvedChange {
                    path: change.path.clone(),
                    document_id: record.document_id.to_string(),
                    base_revision: record.revision,
                    base_digest: Some(record.digest),
                    base_path: None,
                    base_occupant: Some(record.document_id.to_string()),
                    content_digest: None,
                    retires: true,
                });
                continue;
            };
            let declared = document_id_from_body(bytes);
            let at_path = self.store.memory_document_at_path(agent_id, &change.path)?;
            let (document_id, base_revision, base_path, base_digest) = match declared {
                Some(id) => {
                    let held = self.store.memory_document(id)?;
                    match (&held, &at_path) {
                        // The identity already lives here: a revision of it.
                        (Some(record), Some(occupant)) if record.document_id == occupant.document_id => {
                            (record.document_id, record.revision, None, Some(record.digest.clone()))
                        }
                        // A known identity at a new path is only a move when
                        // the destination is free and the same change set
                        // vacates where the identity lived. Refusing both here
                        // keeps a move from deleting a source, overwriting a
                        // neighbour and committing before the ledger objects.
                        (Some(record), occupant) => {
                            if let Some(occupant) = occupant {
                                return Err(ShenkoError::conflict(format!(
                                    "document path {} is held by another document {}", change.path, occupant.document_id
                                )).into());
                            }
                            ensure!(
                                removals.contains(&record.path.as_str()),
                                ShenkoError::conflict(format!(
                                    "document identity {} also lives at {}: remove it in the same change set",
                                    record.document_id, record.path
                                ))
                            );
                            (
                                record.document_id,
                                record.revision,
                                Some(record.path.clone()),
                                Some(record.digest.clone()),
                            )
                        }
                        (None, Some(occupant)) => {
                            return Err(ShenkoError::conflict(format!(
                                "document path {} is held by another document {}", change.path, occupant.document_id
                            )).into());
                        }
                        (None, None) => (id, 0, None, None),
                    }
                }
                None => match &at_path {
                    Some(record) => {
                        (record.document_id, record.revision, None, Some(record.digest.clone()))
                    }
                    // A new identity is derived from the operation that
                    // created it: an observation of the same change is the
                    // same document, and a fresh operation is a new one.
                    None => (
                        EntityId::derived(
                            "memory-document-identity",
                            format!("{operation_id}:{}", change.path).as_bytes(),
                        ),
                        0,
                        None,
                        None,
                    ),
                },
            };
            ensure!(
                !identities.contains(&document_id),
                ShenkoError::conflict(format!("change set claims document identity {document_id} twice"))
            );
            identities.push(document_id);
            let final_bytes = with_document_id(bytes, document_id);
            let final_digest = self.seal_candidate(&change.path, &final_bytes)?;
            // The occupant of this path at admission, including none: a
            // candidate that created a document at a vacant path must not
            // later adopt whatever another publication put there.
            let occupant = at_path.as_ref().map(|record| record.document_id.to_string());
            resolved.push(shenko_store::MemoryDocumentResolvedChange {
                path: change.path.clone(),
                document_id: document_id.to_string(),
                base_revision,
                base_digest,
                base_path,
                base_occupant: occupant,
                content_digest: Some(final_digest),
                retires: change.retired,
            });
        }
        // A path vacated by a move is only distinguishable from a retirement
        // after every addition in the change set has claimed its identity,
        // regardless of whether the removal appeared before or after the new
        // destination path.
        let claimed: std::collections::HashSet<String> =
            identities.iter().map(std::string::ToString::to_string).collect();
        for item in &mut resolved {
            if item.content_digest.is_none() {
                item.retires = !claimed.contains(&item.document_id);
            }
        }
        Ok(resolved)
    }

    /// Publish one admitted intent: materialize its exact candidates, verify
    /// the tree is otherwise untouched, commit the whole change set in one
    /// commit, verify the committed bytes and record the receipt.
    ///
    /// Publication applies the resolution recorded at admission, so the
    /// identity and the bytes an interrupted publish committed are exactly
    /// the ones it finishes. An intervening publication of a document this
    /// change set also writes is a conflict, never an overwrite.
    pub fn publish(&self, operation_id: EntityId) -> Result<MemoryDocumentPublishOutcome> {
        let guard = self.knowledge.publication_guard();
        let _guard = guard
            .lock()
            .map_err(|_| anyhow!("memory Git publication lock poisoned"))?;
        let mut intent = self
            .store
            .memory_document_intent(operation_id)?
            .ok_or_else(|| anyhow!("memory document intent {} is not durable", operation_id))?;
        match intent.state {
            MemoryDocumentIntentState::Committed => {
                return Ok(MemoryDocumentPublishOutcome::Replayed(
                    intent.receipt.ok_or_else(|| anyhow!("committed intent has no receipt"))?,
                ));
            }
            MemoryDocumentIntentState::Candidate => {
                return Ok(MemoryDocumentPublishOutcome::Rejected {
                    reason: "a retained candidate is not an admitted change".to_string(),
                });
            }
            MemoryDocumentIntentState::Failed | MemoryDocumentIntentState::Conflicted => {
                return Ok(MemoryDocumentPublishOutcome::Rejected {
                    reason: intent.reason.unwrap_or_else(|| intent.state.as_str().to_string()),
                });
            }
            MemoryDocumentIntentState::Accepted => {}
        }

        // An intent reaches publication through admission or replication and
        // both validate its paths, but re-checking here keeps a malformed
        // path from ever reaching the filesystem even if a future writer
        // skips one of those gates.
        validate_memory_document_payload(&intent.payload)
            .map_err(|error| anyhow!("memory document intent payload: {error}"))?;

        // Resolve every change to its final bytes from the bytes admission
        // recorded, before any filesystem write, so a refusal leaves the
        // worktree untouched.
        let mut resolved = self.resolved_change_set(&intent)?;

        // Did another publication already move a document this change set
        // writes? Only a strictly disjoint one may rebase this candidate.
        if let Some(reason) =
            self.overlapping_publication(intent.agent_id, &intent.payload.resolved)?
        {
            self.store.fail_memory_document(operation_id, true, &reason)?;
            return Ok(MemoryDocumentPublishOutcome::Conflicted { reason });
        }

        let head = self.knowledge.head_or_empty()?;
        // The change set's own paths, deletions included: a moved document's
        // vacated path must be staged and committed with the rest, and it is
        // never a foreign change.
        let change_paths: Vec<String> =
            intent.payload.changes.iter().map(|change| change.path.clone()).collect();
        let mut recovered = false;
        let mut publish_operation = operation_id;
        // The operation this publication replaced, once it succeeds.
        let mut superseded: Option<EntityId> = None;
        if head != intent.expected_head {
            // An interrupted publish already committed this change set.
            // Recover only when the current head's tree differs from the
            // expected head's tree in exactly this change set's paths and
            // holds exactly these bytes; anything else is a foreign move.
            match self.recovery_matches(&intent, &resolved, &head)? {
                true => recovered = true,
                false => {
                    // The head moved under this candidate. Only another
                    // publication of this surface may move the expectation:
                    // an external, legacy or imported Git change is never
                    // adopted, so the candidate conflicts and is retained.
                    let tree = self.store.memory_document_tree()?;
                    // The ledger's own published head, and it must be the head
                    // the worktree actually holds: a re-admission resolves
                    // against a head this surface committed, so a Git head the
                    // ledger never published is a divergence to retain, not a
                    // base to build on.
                    let published_moved = tree.head_commit.as_deref().is_some_and(|recorded| {
                        recorded != intent.expected_head && recorded == head
                    });
                    if !published_moved {
                        let reason = format!(
                            "document tree moved before publish: expected {}, current {}",
                            intent.expected_head, head
                        );
                        self.store.fail_memory_document(operation_id, true, &reason)?;
                        return Ok(MemoryDocumentPublishOutcome::Conflicted { reason });
                    }
                    // Another publication intervened. This change set is
                    // proven disjoint above, so it is re-admitted against the
                    // head that is current now: the whole change set is
                    // resolved again, never silently rebased. This
                    // publication lock is held, so no further publication can
                    // intervene before the commit.
                    let mut request = self.request_from_intent(&intent)?;
                    let readmission = EntityId::derived(
                        "memory-document-candidate",
                        format!("{operation_id}:{head}").as_bytes(),
                    );
                    request.operation_id = readmission;
                    match self.submit(&request)? {
                        MemoryDocumentAdmission::Accepted { .. } => {
                            // The original operation is settled by its
                            // re-admission, not left pending forever.
                            self.store.fail_memory_document(
                                operation_id,
                                false,
                                &format!("re-admitted as {readmission}"),
                            )?;
                            publish_operation = readmission;
                            intent = self
                                .store
                                .memory_document_intent(publish_operation)?
                                .ok_or_else(|| anyhow!("readmitted intent vanished"))?;
                            resolved = self.resolved_change_set(&intent)?;
                            // The caller's own idempotency key must answer with
                            // this publication's receipt, not a terminal
                            // failure for a change that committed.
                            superseded = Some(operation_id);
                        }
                        MemoryDocumentAdmission::Candidate { .. } => {
                            return Ok(MemoryDocumentPublishOutcome::Rejected {
                                reason: "the re-admitted candidate lost its subject attribution"
                                    .to_string(),
                            });
                        }
                        MemoryDocumentAdmission::Replayed(receipt) => {
                            return Ok(MemoryDocumentPublishOutcome::Replayed(receipt));
                        }
                        MemoryDocumentAdmission::Rejected => {
                            return Ok(MemoryDocumentPublishOutcome::Rejected {
                                reason: "the re-admitted candidate was already settled".to_string(),
                            });
                        }
                    }
                }
            }
        }

        if !recovered {
            // A foreign worktree change is never adopted silently. An entry
            // another chain only staged — an untouched worktree — is not a
            // divergence of the working tree, and this publication commits
            // its own paths, never that entry.
            for (status, dirty) in self.knowledge.status_entries()? {
                if change_paths.iter().any(|path| path == &dirty) || is_reserved_path(&dirty) {
                    continue;
                }
                if status.ends_with(' ') {
                    continue;
                }
                let reason = format!("unmanaged change retained as candidate, not published: {dirty}");
                self.store.fail_memory_document(publish_operation, true, &reason)?;
                return Ok(MemoryDocumentPublishOutcome::Conflicted { reason });
            }
        }

        // A newer edit at an admitted path is never overwritten silently: the
        // path must still hold exactly what admission sealed, or the observed
        // bytes of an interrupted publish. Anything else is retained as a
        // conflict, so the subject's newer text is neither dropped nor
        // replaced by an older candidate.
        for (change, sealed) in resolved.iter().zip(intent.payload.changes.iter()) {
            let absolute = self.knowledge.root().join(&change.path);
            let Some(bytes) = &change.bytes else {
                match std::fs::symlink_metadata(&absolute) {
                    Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_file() => {
                        // A retirement removes only the version its candidate
                        // was taken against; anything else is newer and stays.
                        let current = std::fs::read(&absolute)
                            .with_context(|| format!("read document {}", change.path))?;
                        if !self.known_bytes(change.base_digest.as_deref())?.contains(&current) {
                            let reason = format!(
                                "document removal names a path that changed: {}",
                                change.path
                            );
                            self.store.fail_memory_document(publish_operation, true, &reason)?;
                            return Ok(MemoryDocumentPublishOutcome::Conflicted { reason });
                        }
                    }
                    Ok(metadata) => {
                        ensure!(
                            !metadata.file_type().is_symlink() && metadata.is_file(),
                            "document removal is not a regular file: {}",
                            change.path
                        );
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(anyhow::Error::new(error))
                            .with_context(|| format!("remove document {}", change.path));
                    }
                }
                continue;
            };
            match std::fs::symlink_metadata(&absolute) {
                Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_file() => {
                    let current = std::fs::read(&absolute)
                        .with_context(|| format!("read current document {}", change.path))?;
                    // The bytes this path may still hold: what the candidate
                    // sealed, what publication will write, and the version the
                    // candidate was taken against. A fourth content is a newer
                    // edit, which is retained rather than overwritten.
                    let mut known = self.known_bytes(sealed.content_digest.as_deref())?;
                    known.extend(self.known_bytes(change.base_digest.as_deref())?);
                    if current != *bytes && !known.contains(&current) {
                        let reason = format!(
                            "document path holds a newer edit than its candidate: {}",
                            change.path
                        );
                        self.store.fail_memory_document(publish_operation, true, &reason)?;
                        return Ok(MemoryDocumentPublishOutcome::Conflicted { reason });
                    }
                }
                Ok(_) => {
                    let reason =
                        format!("document path is not a regular file: {}", change.path);
                    self.store.fail_memory_document(publish_operation, true, &reason)?;
                    return Ok(MemoryDocumentPublishOutcome::Conflicted { reason });
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(anyhow::Error::new(error))
                        .with_context(|| format!("read current document {}", change.path));
                }
            }
        }

        // Materialize the exact candidates through each document's pinned
        // parent. A write replaces whatever is at the path through one rename
        // below a descriptor that resolved every parent without following a
        // link, so a link an outside process leaves at the path — or swaps a
        // parent directory for — is replaced, never followed, and what lands
        // is a regular file in the directory the checks verified.
        for change in &resolved {
            let pinned = PinnedParent::open(
                self.knowledge.root(),
                Path::new(&change.path),
                change.bytes.is_some(),
            )
            .with_context(|| format!("pin document parent directory for {}", change.path))?;
            let Some(pinned) = pinned else {
                // A removal whose parent no longer exists: the document is
                // already gone and this change is complete.
                continue;
            };
            match &change.bytes {
                Some(bytes) => {
                    let current = pinned
                        .read()
                        .with_context(|| format!("read current document {}", change.path))?;
                    if current.as_deref() != Some(bytes.as_slice()) {
                        pinned
                            .write_staged(bytes)
                            .with_context(|| format!("publish document {}", change.path))?;
                    }
                }
                None => pinned
                    .remove()
                    .with_context(|| format!("remove document {}", change.path))?,
            }
        }
        for change in &resolved {
            let absolute = self.knowledge.root().join(&change.path);
            match &change.bytes {
                Some(bytes) => {
                    let worktree = std::fs::read(&absolute)
                        .with_context(|| format!("read published document {}", change.path))?;
                    if worktree != *bytes {
                        let reason = format!("document candidate is not the current worktree bytes: {}", change.path);
                        self.store.fail_memory_document(publish_operation, false, &reason)?;
                        return Ok(MemoryDocumentPublishOutcome::Failed { reason });
                    }
                }
                None => {
                    if absolute.exists() {
                        let reason = format!("document removal did not remove the file: {}", change.path);
                        self.store.fail_memory_document(publish_operation, false, &reason)?;
                        return Ok(MemoryDocumentPublishOutcome::Failed { reason });
                    }
                }
            }
        }

        // One commit for the whole change set, or the existing head when the
        // bytes were already committed exactly (an interrupted publish).
        let commit_changes: Vec<DocumentTreeChange<'_>> = resolved
            .iter()
            .map(|change| DocumentTreeChange {
                path: change.path.as_str(),
                bytes: change.bytes.as_deref(),
            })
            .collect();
        let published_head = if recovered {
            // The bytes were committed by the interrupted publication this
            // one recovered; the worktree was materialized above, so the
            // public index must follow the commit that already holds them.
            // Without this every later observation reports a divergence this
            // publication did not write and the worktree never returns to a
            // clean state.
            self.knowledge.heal_published_index(&commit_changes)?;
            head.clone()
        } else {
            let message = format!("memory document: {} {}", intent.op, short_id(publish_operation));
            self.knowledge
                .commit_paths(&commit_changes, &message)?
                .ok_or_else(|| anyhow!("document publish produced no commit"))?
        };
        for change in &resolved {
            if let Some(bytes) = &change.bytes {
                let committed = self.knowledge.show_head_bytes(&published_head, &change.path)?;
                ensure!(
                    committed.as_slice() == bytes.as_slice(),
                    "committed tree does not hold the published document bytes: {}",
                    change.path
                );
            }
        }

        // A vacated path — one an identity published elsewhere in this same
        // change set used to hold — is materialized and committed, but it
        // changes no document row: the move is one new version of one
        // identity, not a retirement and a creation.
        let entries: Vec<shenko_store::MemoryDocumentApply> = resolved
            .iter()
            .filter(|change| change.bytes.is_some() || change.retires)
            .map(|change| shenko_store::MemoryDocumentApply {
                document_id: change.document_id.to_string(),
                path: change.path.clone(),
                content_digest: change.digest.clone(),
                retired: change.retires,
            })
            .collect();
        match self.store.commit_memory_document(publish_operation, &published_head, &entries)? {
            shenko_store::MemoryDocumentCommitOutcome::Committed(receipt) => {
                if let Some(original) = superseded {
                    self.store.link_memory_document_operation(original, &receipt)?;
                }
                Ok(MemoryDocumentPublishOutcome::Committed(receipt))
            }
            shenko_store::MemoryDocumentCommitOutcome::Replayed(receipt) => {
                if let Some(original) = superseded {
                    self.store.link_memory_document_operation(original, &receipt)?;
                }
                Ok(MemoryDocumentPublishOutcome::Replayed(receipt))
            }
            shenko_store::MemoryDocumentCommitOutcome::Rejected { reason } => {
                Ok(MemoryDocumentPublishOutcome::Rejected { reason })
            }
        }
    }

    /// Drain every accepted document intent of one subject, oldest first.
    /// A failing intent is recorded with its reason and the drain continues;
    /// the count reports what actually committed.
    pub fn publish_pending(&self, agent_id: EntityId) -> Result<usize> {
        let mut after = None;
        let mut committed = 0usize;
        loop {
            let page = self.store.pending_memory_document_intents(agent_id, after, 64)?;
            if page.is_empty() {
                break;
            }
            for intent in &page {
                after = Some(intent.operation_id);
                // One invalid candidate settles itself with its reason and the
                // drain continues: unrelated document work must not wait
                // behind it, and migration and intake follow it.
                match self.publish(intent.operation_id) {
                    Ok(MemoryDocumentPublishOutcome::Committed(_)
                    | MemoryDocumentPublishOutcome::Replayed(_)) => committed += 1,
                    Ok(_) => {}
                    Err(error) => {
                        self.store.fail_memory_document(
                            intent.operation_id,
                            false,
                            &format!("{error:#}"),
                        )?;
                    }
                }
            }
        }
        Ok(committed)
    }

    /// Take the current worktree deviations as candidates. They are durable,
    /// observable and retained exactly as written; nothing here attributes
    /// them to the subject and nothing here publishes them. An admitted
    /// change reaches [`Self::admit_worktree`] through the subject's own
    /// operation.
    ///
    /// Returns how many candidates were recorded.
    pub fn candidate_worktree(
        &self,
        agent_id: EntityId,
        branch_id: EntityId,
    ) -> Result<usize> {
        let guard = self.knowledge.publication_guard();
        let _guard = guard
            .lock()
            .map_err(|_| anyhow!("memory Git publication lock poisoned"))?;
        let dirty = self.knowledge.status_entries()?;
        let mut additions: Vec<String> = Vec::new();
        let mut removals: Vec<String> = Vec::new();
        for (status, path) in &dirty {
            if is_reserved_path(path) {
                continue;
            }
            let absolute = self.knowledge.root().join(path);
            if status.contains('D') {
                // The file is gone: what is checked is what remains of the
                // path — every surviving component must be a real directory.
                ensure!(
                    is_plain_document_parent(&absolute),
                    "document candidate path is not a plain directory path: {path}"
                );
                removals.push(path.clone());
                continue;
            }
            ensure!(
                is_document_candidate_path(path) && is_plain_document_path(&absolute),
                "document candidate is not a regular Markdown file: {path}"
            );
            additions.push(path.clone());
        }
        if additions.is_empty() && removals.is_empty() {
            return Ok(0);
        }
        let live = self.store.memory_documents(agent_id, false)?;
        let mut changes = Vec::with_capacity(additions.len() + removals.len());
        for path in &additions {
            let bytes = std::fs::read(self.knowledge.root().join(path))
                .with_context(|| format!("read document candidate {path}"))?;
            ensure!(
                bytes.len() <= MAX_DOCUMENT_BYTES,
                "document candidate exceeds {} bytes: {}",
                MAX_DOCUMENT_BYTES,
                path
            );
            changes.push(MemoryDocumentFileChange {
                path: path.clone(),
                content: Some(bytes),
                retired: false,
            });
        }
        for path in &removals {
            changes.push(MemoryDocumentFileChange {
                path: path.clone(),
                content: None,
                retired: false,
            });
        }
        let op = classify_intake(self.knowledge.root(), &additions, &removals, &live);
        // The candidate identity is derived from what it holds, so observing
        // the same change again retains that candidate instead of piling a
        // new one on top of it.
        // The identity covers what the observation holds *and* the version it
        // was taken against, so repeated polling deduplicates one edit while a
        // deliberate revert to older bytes is still a new observation.
        let mut fingerprint = String::new();
        for change in &changes {
            fingerprint.push_str(&change.path);
            fingerprint.push('\u{1}');
            match &change.content {
                Some(bytes) => fingerprint.push_str(&Digest::blake3(bytes).to_string()),
                None => fingerprint.push('-'),
            }
            // The version this observation was taken against, so repeated
            // polling deduplicates one edit while a deliberate revert to older
            // bytes is still a new observation.
            fingerprint.push('\u{1}');
            fingerprint.push_str(
                live.iter()
                    .find(|record| record.path == change.path)
                    .map(|record| record.digest.as_str())
                    .unwrap_or("-"),
            );
            fingerprint.push('\n');
        }
        let operation_id = EntityId::derived("memory-document-candidate", fingerprint.as_bytes());
        let request = MemoryDocumentChangeRequest {
            operation_id,
            agent_id,
            branch_id,
            op,
            changes,
            expected_head: None,
            summary: format!(
                "worktree observation: {} added, {} removed",
                additions.len(),
                removals.len()
            ),
            sources: vec!["worktree-observation".to_string()],
            provenance: None,
        };
        drop(_guard);
        match self.submit(&request)? {
            MemoryDocumentAdmission::Candidate { .. } => Ok(1),
            // An identical observation is retained once; it is never a second
            // candidate and never an admitted change.
            _ => Ok(0),
        }
    }

    /// Admit the subject's own file operation as a document change and publish
    /// it. `operation_id` is the durable subject operation that performed the
    /// write: it is the provenance this surface attributes the change to, and
    /// it is what separates the subject's work from a change anybody could
    /// have made in the directory.
    pub fn admit_worktree(
        &self,
        agent_id: EntityId,
        branch_id: EntityId,
        operation_id: EntityId,
        provenance: &str,
    ) -> Result<MemoryDocumentAdmission> {
        ensure!(
            !provenance.trim().is_empty(),
            "a subject file operation must carry provenance"
        );
        let request = self.worktree_request(agent_id, branch_id, operation_id, Some(provenance))?;
        let admission = self.submit(&request)?;
        self.publish(operation_id)?;
        Ok(admission)
    }

    /// Build the change set the worktree currently holds for one subject
    /// operation. Reading the bytes here, and not inferring them at publish
    /// time, is what lets the resolution be durable.
    fn worktree_request(
        &self,
        agent_id: EntityId,
        branch_id: EntityId,
        operation_id: EntityId,
        provenance: Option<&str>,
    ) -> Result<MemoryDocumentChangeRequest> {
        let dirty = self.knowledge.status_entries()?;
        let mut additions: Vec<String> = Vec::new();
        let mut removals: Vec<String> = Vec::new();
        for (status, path) in &dirty {
            if is_reserved_path(path) {
                continue;
            }
            let absolute = self.knowledge.root().join(path);
            if status.contains('D') {
                ensure!(
                    is_plain_document_parent(&absolute),
                    "document candidate path is not a plain directory path: {path}"
                );
                removals.push(path.clone());
                continue;
            }
            ensure!(
                is_document_candidate_path(path) && is_plain_document_path(&absolute),
                "document candidate is not a regular Markdown file: {path}"
            );
            additions.push(path.clone());
        }
        ensure!(
            !additions.is_empty() || !removals.is_empty(),
            "the subject operation changed no document"
        );
        let live = self.store.memory_documents(agent_id, false)?;
        let mut changes = Vec::with_capacity(additions.len() + removals.len());
        for path in &additions {
            let bytes = std::fs::read(self.knowledge.root().join(path))
                .with_context(|| format!("read document candidate {path}"))?;
            changes.push(MemoryDocumentFileChange {
                path: path.clone(),
                content: Some(bytes),
                retired: false,
            });
        }
        for path in &removals {
            changes.push(MemoryDocumentFileChange {
                path: path.clone(),
                content: None,
                retired: false,
            });
        }
        let op = classify_intake(self.knowledge.root(), &additions, &removals, &live);
        Ok(MemoryDocumentChangeRequest {
            operation_id,
            agent_id,
            branch_id,
            op,
            changes,
            expected_head: None,
            summary: format!(
                "subject file operation: {} written, {} removed",
                additions.len(),
                removals.len()
            ),
            sources: vec!["file-capability:memory".to_string()],
            provenance: provenance.map(str::to_string),
        })
    }

    /// Admit one retained observation as the subject's own change and publish
    /// it. `provenance` names the durable operation that performs the
    /// admission — the resident reconciliation of this subject's managed
    /// memory directory — and the admitted change identity is derived from
    /// the observation, so a restart replays the same admission instead of
    /// admitting the same bytes twice.
    ///
    /// 本轮没有发布回执时返回 `None`，未处理的候选留待下一轮。
    pub fn admit_observation(
        &self,
        agent_id: EntityId,
        branch_id: EntityId,
        provenance: &str,
    ) -> Result<Option<MemoryDocumentCommitReceipt>> {
        ensure!(
            !provenance.trim().is_empty(),
            "an admission must name the operation that performs it"
        );
        // 已有接纳记录的观察只作证据。每轮限制新接纳尝试数，长串坏观察
        // 分轮处理，只有持久化了接纳或失败的记录才能推进游标。
        let mut through = *self.admitted_through.lock().entry(agent_id).or_default();
        let mut attempts = 0;
        let receipt = 'walk: loop {
            let page = self.store.memory_document_candidates_after(agent_id, through, 1024)?;
            if page.is_empty() { break None }
            for (position, id) in page {
                let operation = admission_operation(id);
                if self.store.memory_document_intent(operation)?.is_some() {
                    through = position;
                    continue;
                }
                if attempts == 64 { break 'walk None }
                attempts += 1;
                match self.submit_observation(id, agent_id, branch_id, provenance) {
                    Ok(MemoryDocumentAdmission::Accepted { .. } | MemoryDocumentAdmission::Replayed(_)) => {
                        // Git 可能已经提交，出错时保留已接纳操作供原有恢复路径核对。
                        if let MemoryDocumentPublishOutcome::Committed(receipt)
                            | MemoryDocumentPublishOutcome::Replayed(receipt) = self.publish(operation)?
                        {
                            through = position;
                            break 'walk Some(receipt);
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        // 数据库写入、授权或封存失败不能作为候选本身无效的证据。
                        if !matches!(error.downcast_ref::<ShenkoError>(),
                            Some(ShenkoError::Conflict(_))
                        ) {
                            return Err(error);
                        }
                        let reason = format!("memory observation admission failed: {error:#}");
                        if self.store.fail_memory_document_candidate(id, &reason)? {
                            tracing::warn!(observation = %id, %reason, "memory observation quarantined");
                        }
                    }
                }
                through = position;
            }
        };
        let mut positions = self.admitted_through.lock();
        let cursor = positions.entry(agent_id).or_default();
        *cursor = (*cursor).max(through);
        Ok(receipt)
    }

    fn submit_observation(
        &self,
        id: EntityId,
        agent_id: EntityId,
        branch_id: EntityId,
        provenance: &str,
    ) -> Result<MemoryDocumentAdmission> {
        let candidate = self.store.memory_document_intent(id).map_err(|error| match error {
            ShenkoError::Serde(source) => ShenkoError::conflict(format!("invalid observation: {source}")),
            other => other,
        })?
            .context("the retained observation has no record")?;
        validate_memory_document_payload(&candidate.payload)?;
        let mut request = self.request_from_intent(&candidate)?;
        request.operation_id = admission_operation(id);
        request.agent_id = agent_id;
        request.branch_id = branch_id;
        request.provenance = Some(format!("{provenance}:{id}"));
        request.summary = format!("admitted subject memory observation {id}");
        self.submit(&request)
    }

    /// The sealed bytes of one optional content digest.
    fn known_bytes(&self, digest: Option<&str>) -> Result<Vec<Vec<u8>>> {
        match digest {
            Some(digest) => Ok(vec![
                self.store
                    .cas
                    .read_object(&Digest(digest.to_string()))
                    .context("read sealed document bytes")?,
            ]),
            None => Ok(Vec::new()),
        }
    }

    /// The change set one admitted intent publishes, read from the resolution
    /// and the sealed bytes admission recorded.
    fn resolved_change_set(
        &self,
        intent: &MemoryDocumentIntentRecord,
    ) -> Result<Vec<ResolvedChange>> {
        let mut resolved = Vec::with_capacity(intent.payload.resolved.len());
        for change in &intent.payload.resolved {
            let document_id: EntityId = change
                .document_id
                .parse()
                .map_err(|_| anyhow!("memory document resolution carries an invalid identity"))?;
            let bytes = match &change.content_digest {
                Some(digest) => Some(
                    self.store
                        .cas
                        .read_object(&Digest(digest.clone()))
                        .context("read resolved document candidate")?,
                ),
                None => None,
            };
            resolved.push(ResolvedChange {
                path: change.path.clone(),
                document_id,
                digest: change.content_digest.clone(),
                base_digest: change.base_digest.clone(),
                retires: change.retires,
                bytes,
            });
        }
        Ok(resolved)
    }

    /// A change the subject's own operation submitted, in bytes, so a
    /// re-admission resolves it against the tree as it stands now.
    fn request_from_intent(
        &self,
        intent: &MemoryDocumentIntentRecord,
    ) -> Result<MemoryDocumentChangeRequest> {
        let mut changes = Vec::with_capacity(intent.payload.changes.len());
        for change in &intent.payload.changes {
            let content = match &change.content_digest {
                Some(digest) => Some(
                    self.store.cas.read_verified_candidate(&Digest(digest.clone()), MAX_DOCUMENT_BYTES)
                        .context("read admitted document candidate")?,
                ),
                None => None,
            };
            // The retirement the resolved change carried travels with the
            // candidate: a re-admitted forget must not publish live bytes.
            let retired = intent
                .payload
                .resolved
                .iter()
                .find(|resolved| resolved.path == change.path)
                .is_some_and(|resolved| resolved.retires);
            changes.push(MemoryDocumentFileChange {
                path: change.path.clone(),
                content,
                retired,
            });
        }
        Ok(MemoryDocumentChangeRequest {
            operation_id: intent.operation_id,
            agent_id: intent.agent_id,
            branch_id: intent.branch_id,
            op: intent.op.clone(),
            changes,
            expected_head: Some(intent.expected_head.clone()),
            summary: intent.summary.clone(),
            sources: intent.sources.clone(),
            provenance: intent.provenance.clone(),
        })
    }

    /// Read one current document by path or stable id.
    pub fn read_current(
        &self,
        agent_id: EntityId,
        path_or_id: &str,
    ) -> Result<Option<MemoryDocumentRead>> {
        let record = match path_or_id.parse::<EntityId>() {
            Ok(id) => self.store.memory_document(id)?,
            Err(_) => self.store.memory_document_at_path(agent_id, path_or_id)?,
        };
        self.read_record(record)
    }

    /// Read one published version of a document. Reading history never
    /// resurrects it: only `read_current` answers "what is current".
    pub fn read_revision(
        &self,
        document_id: EntityId,
        revision: u64,
    ) -> Result<Option<MemoryDocumentRead>> {
        let revisions = self.store.memory_document_revisions(document_id)?;
        let Some(revision) = revisions.into_iter().find(|row| row.revision == revision) else {
            return Ok(None);
        };
        let record = self
            .store
            .memory_document(document_id)?
            .ok_or_else(|| anyhow!("document revision exists without its current row"))?;
        let bytes = self
            .store
            .cas
            .read_object(&Digest(revision.digest.clone()))
            .context("read document revision bytes")?;
        Ok(Some(MemoryDocumentRead {
            // The metadata names the version that was read, not the current
            // one: a citation of history answers with that history.
            record: MemoryDocumentRecord {
                path: revision.path,
                digest: revision.digest,
                revision: revision.revision,
                head_commit: revision.head_commit,
                ..record
            },
            body: bytes,
        }))
    }

    /// Every published version of one document, oldest first.
    pub fn revisions(&self, document_id: EntityId) -> Result<Vec<shenko_store::MemoryDocumentRevisionRecord>> {
        Ok(self.store.memory_document_revisions(document_id)?)
    }

    /// Every current document of one subject.
    pub fn list(&self, agent_id: EntityId, include_retired: bool) -> Result<Vec<MemoryDocumentRecord>> {
        Ok(self.store.memory_documents(agent_id, include_retired)?)
    }

    /// Chinese-capable full-text search over the current documents, with a
    /// match-centred excerpt read from the committed bytes.
    pub fn search(
        &self,
        agent_id: EntityId,
        query: &str,
        limit: usize,
        including_retired: bool,
    ) -> Result<Vec<MemoryDocumentHit>> {
        let hits = self
            .store
            .search_memory_documents(agent_id, query, limit, including_retired)?;
        let mut results = Vec::with_capacity(hits.len());
        for hit in hits {
            // The hit's own version, not whichever row is current when the
            // bytes are read: a revision that lands mid-search must not pair
            // the old text with the new version's metadata.
            let record = self
                .store
                .memory_document_revision(hit.document_id, hit.revision)?
                .ok_or_else(|| anyhow!("indexed document has no published version"))?;
            let bytes = self
                .store
                .cas
                .read_object(&Digest(hit.digest.clone()))
                .context("read indexed document bytes")?;
            let text = String::from_utf8_lossy(&bytes);
            results.push(MemoryDocumentHit {
                record: MemoryDocumentRecord {
                    document_id: record.document_id,
                    agent_id,
                    path: record.path,
                    revision: record.revision,
                    digest: record.digest,
                    head_commit: record.head_commit,
                    retired: hit.retired,
                    created_at_ms: record.created_at_ms,
                    updated_at_ms: record.created_at_ms,
                },
                excerpt: excerpt_for(&text, query),
            });
        }
        Ok(results)
    }

    /// Rebuild the search index from the committed versions. A lost index
    /// costs search, never a document.
    pub fn rebuild_index(&self) -> Result<usize> {
        Ok(self.store.rebuild_memory_document_index()?)
    }

    /// Migrate one bounded page of legacy memory entries into documents.
    ///
    /// The entry's original text, kind, scope, source, applicability,
    /// confidence, supersession and tombstone are preserved verbatim in the
    /// document body; the entry id stays in the frontmatter and in the
    /// migration journal, so the old read interfaces keep working. A failed
    /// entry is journaled as failed and keeps its old state; the ledger never
    /// claims a migration that did not publish.
    pub fn migrate_legacy_entries(
        &self,
        agent_id: EntityId,
        branch_id: EntityId,
        limit: usize,
    ) -> Result<MemoryDocumentMigrationOutcome> {
        self.migrate_entries(agent_id, branch_id, None, limit)
    }

    /// The same page for the resident worker: an entry which failed waits
    /// for its delay before the next attempt.
    pub(crate) fn migrate_due_legacy_entries(
        &self,
        agent_id: EntityId,
        branch_id: EntityId,
        limit: usize,
    ) -> Result<MemoryDocumentMigrationOutcome> {
        self.migrate_entries(agent_id, branch_id, Some(chrono::Utc::now().timestamp_millis()), limit)
    }

    fn migrate_entries(
        &self,
        agent_id: EntityId,
        branch_id: EntityId,
        due_at_ms: Option<i64>,
        limit: usize,
    ) -> Result<MemoryDocumentMigrationOutcome> {
        let pending = self
            .store
            .pending_memory_document_migration_page(agent_id, due_at_ms, limit)?;
        let mut outcome = MemoryDocumentMigrationOutcome::default();
        for entry in pending {
            let path = format!("legacy/entries/{}.md", entry.entry_id);
            // The operation identity is deterministic per attempt: a retry of
            // a failed entry must be a new durable operation, not a replay of
            // the failed one.
            let attempts = self
                .store
                .memory_document_migration(entry.entry_id)?
                .map_or(0, |journal| journal.attempts);
            let operation_id = EntityId::derived(
                "memory-document-migration",
                format!(
                    "{}:{}:{}:{}",
                    entry.entry_id, entry.record_revision, entry.content, attempts
                )
                .as_bytes(),
            );
            let mut body = legacy_entry_document(&entry);
            // The entry search excludes both a forgotten entry and one a
            // later fact superseded; the document surface keeps the same
            // answer, with the bytes readable as history.
            let obsolete = entry.deleted || entry.superseded_by.is_some();
            if entry.deleted {
                body.push_str("\n\n> 该记忆已被遗忘，仅作历史保留。\n");
            } else if entry.superseded_by.is_some() {
                body.push_str("\n\n> 该记忆已被修订取代，仅作历史保留。\n");
            }
            let request = MemoryDocumentChangeRequest {
                operation_id,
                agent_id,
                branch_id,
                op: MEMORY_DOC_OP_CREATE.to_string(),
                changes: vec![MemoryDocumentFileChange {
                    path: path.clone(),
                    content: Some(body.clone().into_bytes()),
                    retired: obsolete,
                }],
                expected_head: None,
                summary: format!("migrate legacy memory entry {}", entry.entry_id),
                sources: vec![format!("memory-entry:{}", entry.entry_id)],
                provenance: Some(format!("memory-entry:{}", entry.entry_id)),
            };
            let result = self
                .submit(&request)
                .and_then(|_| self.publish(operation_id))
                .and_then(|outcome| match outcome {
                    MemoryDocumentPublishOutcome::Committed(receipt)
                    | MemoryDocumentPublishOutcome::Replayed(receipt) => Ok(receipt),
                    MemoryDocumentPublishOutcome::Rejected { reason }
                    | MemoryDocumentPublishOutcome::Conflicted { reason }
                    | MemoryDocumentPublishOutcome::Failed { reason } => Err(anyhow!(reason)),
                });
            match result {
                Ok(receipt) => {
                    let (document_id, digest) = match receipt.documents.first() {
                        Some(entry) => (entry.document_id.clone(), entry.digest.clone()),
                        None => (String::new(), None),
                    };
                    let mut update = shenko_store::MemoryDocumentMigrationUpdate {
                        entry_id: entry.entry_id,
                        agent_id,
                        state: "migrated".to_string(),
                        document_id: document_id.parse().ok(),
                        path: Some(path.clone()),
                        digest,
                        reason: None,
                    };
                    if entry.deleted {
                        // A forgotten entry migrates as a retired version: its
                        // text stays readable and its tombstone is not served
                        // as current knowledge again.
                        update.state = "migrated".to_string();
                    }
                    self.store.record_memory_document_migration(&update)?;
                    outcome.migrated += 1;
                }
                Err(error) => {
                    self.store.record_memory_document_migration(
                        &shenko_store::MemoryDocumentMigrationUpdate {
                            entry_id: entry.entry_id,
                            agent_id,
                            state: "failed".to_string(),
                            document_id: None,
                            path: Some(path.clone()),
                            digest: None,
                            reason: Some(format!("{error:#}")),
                        },
                    )?;
                    outcome.failed += 1;
                }
            }
        }
        outcome.remaining = self.store.unmigrated_memory_entry_count(agent_id)?;
        Ok(outcome)
    }

    /// The document a legacy entry migrated into, for old-id read-back.
    pub fn document_of_entry(
        &self,
        entry_id: EntityId,
    ) -> Result<Option<MemoryDocumentRecord>> {
        Ok(self.store.memory_document_by_entry(entry_id)?)
    }

    /// How many legacy entries of one subject already migrated.
    pub fn migrated_entry_count(&self, agent_id: EntityId) -> Result<u64> {
        Ok(self.store.migrated_memory_document_count(agent_id)?)
    }

    fn seal_candidate(&self, path: &str, bytes: &[u8]) -> Result<String> {
        let sealed = self
            .store
            .cas
            .seal_object(bytes, DOCUMENT_MEDIA_TYPE, DOCUMENT_NAMESPACE, DOCUMENT_CODEC, DOCUMENT_CODEC_MAJOR)
            .with_context(|| format!("seal document candidate {path}"))?;
        Ok(sealed.object.digest.to_string())
    }

    /// Does the current head already hold exactly this change set, and
    /// nothing else this publication did not write? That is the shape of an
    /// interrupted publish, and the only way the ledger may catch up to a
    /// head it did not expect.
    fn recovery_matches(
        &self,
        intent: &MemoryDocumentIntentRecord,
        resolved: &[ResolvedChange],
        head: &str,
    ) -> Result<bool> {
        // An empty expectation is the first publication: Git holds the
        // initial commit and the tree row is still absent, which is exactly
        // the interrupted publish the recovery answers for.
        let expected = if intent.expected_head.is_empty() {
            EMPTY_TREE.to_string()
        } else {
            intent.expected_head.clone()
        };
        // `-z` prints the pathnames verbatim, so a document the subject named
        // in its own language compares as the path this surface addressed.
        let differing = self
            .knowledge
            .run_git_bytes(&["diff", "--name-only", "--no-renames", "-z", &expected, head])
            .context("diff expected and current document tree heads")?;
        let allowed: Vec<&str> = resolved.iter().map(|change| change.path.as_str()).collect();
        // NUL-delimited, unquoted: a path in any language is compared as the
        // path this surface addressed, never as Git's escape of it.
        let differing = String::from_utf8_lossy(&differing);
        for path in differing.split('\u{0}') {
            if path.is_empty() {
                continue;
            }
            if !allowed.contains(&path) {
                return Ok(false);
            }
        }
        for change in resolved {
            match &change.bytes {
                Some(bytes) => {
                    let committed = self.knowledge.show_head_bytes(head, &change.path)?;
                    if committed.as_slice() != bytes.as_slice() {
                        return Ok(false);
                    }
                }
                None => {
                    if self.knowledge.show_head_bytes(head, &change.path).is_ok() {
                        return Ok(false);
                    }
                }
            }
        }
        Ok(true)
    }

    fn read_record(
        &self,
        record: Option<MemoryDocumentRecord>,
    ) -> Result<Option<MemoryDocumentRead>> {
        let Some(record) = record else { return Ok(None) };
        let bytes = self
            .store
            .cas
            .read_object(&Digest(record.digest.clone()))
            .context("read committed document bytes")?;
        Ok(Some(MemoryDocumentRead { record, body: bytes }))
    }
}

struct ResolvedChange {
    path: String,
    document_id: EntityId,
    digest: Option<String>,
    /// The bytes this identity held when the candidate was taken.
    base_digest: Option<String>,
    /// A removal that retires its identity instead of vacating a path an
    /// identity published elsewhere in this change set used to hold.
    retires: bool,
    bytes: Option<Vec<u8>>,
}

impl MemoryDocumentStore {
    /// Did another publication move a document this change set writes, since
    /// this candidate was admitted? Publication may continue only when it did
    /// not: an overlapping candidate is a conflict the caller retains, never a
    /// rebase over somebody else's version.
    fn overlapping_publication(
        &self,
        agent_id: EntityId,
        resolved: &[shenko_store::MemoryDocumentResolvedChange],
    ) -> Result<Option<String>> {
        for change in resolved {
            let document_id: EntityId = change.document_id.parse().map_err(|_| {
                anyhow!("memory document resolution carries an invalid identity")
            })?;
            let current = self.store.memory_document(document_id)?;
            // A path the candidate took as vacant must still be vacant: a
            // candidate may not adopt what another publication put there.
            if change.base_occupant.is_none() {
                let occupant = self.store.memory_document_at_path(agent_id, &change.path)?;
                if let Some(occupant) = occupant {
                    return Ok(Some(format!(
                        "document path {} was published elsewhere since admission: {}",
                        change.path, occupant.document_id
                    )));
                }
            }
            let reason = match (change.base_revision, current) {
                (0, Some(_)) => Some(format!(
                    "document {document_id} was published elsewhere since admission"
                )),
                (base, Some(record)) if record.revision != base => Some(format!(
                    "document {document_id} was revised since admission: revision {} vs {}",
                    base, record.revision
                )),
                (base, None) if base > 0 => Some(format!(
                    "document {document_id} was retired since admission"
                )),
                _ => None,
            };
            if let Some(reason) = reason {
                return Ok(Some(reason));
            }
        }
        Ok(None)
    }
}

/// The durable operation that admits one observation. Deriving it from the
/// observation means a restart admits that observation once, and an
/// observation whose admission already exists is evidence, not new work.
fn admission_operation(observation: EntityId) -> EntityId {
    EntityId::derived(
        "memory-document-admission",
        observation.to_string().as_bytes(),
    )
}

/// Is this repo path addressable as a document candidate? The subject's
/// organization is its own, so the rule is shape, not taxonomy: a Markdown
/// file, and nothing else becomes a document.
fn is_document_candidate_path(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path);
    (name.ends_with(".md") || name.ends_with(".markdown")) && is_valid_document_path(path)
}

/// Is the file at this path a real regular file, and is every component of
/// the path a real directory? A symlink is followed by no part of this
/// surface: the candidate bytes are exactly the bytes the subject wrote in
/// place.
fn is_plain_document_path(absolute: &Path) -> bool {
    match std::fs::symlink_metadata(absolute) {
        Ok(metadata) if !metadata.file_type().is_symlink() && metadata.is_file() => {
            is_plain_document_parent(absolute)
        }
        _ => false,
    }
}

/// Is every existing component of this path a real directory and none of them
/// a link? A component that no longer exists is not a problem: a deleted
/// document is an ordinary observation of the subject's own work.
fn is_plain_document_parent(absolute: &Path) -> bool {
    let mut walked = PathBuf::new();
    let mut components = absolute.components().peekable();
    while let Some(component) = components.next() {
        walked.push(component.as_os_str());
        if components.peek().is_none() {
            // The last component is the file or directory being addressed; it
            // is a real one whenever it still exists.
            return match std::fs::symlink_metadata(&walked) {
                Ok(metadata) => !metadata.file_type().is_symlink(),
                Err(_) => true,
            };
        }
        match std::fs::symlink_metadata(&walked) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() || !metadata.is_dir() {
                    return false;
                }
            }
            // A missing parent means the whole path below it is gone: that is
            // exactly what a removal addresses, and a surviving symlink or
            // non-directory component is still refused.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return false,
        }
    }
    false
}

/// Is this repo path outside the document surface? The legacy entry
/// projection (`knowledge/`) and the managed object pointers (`objects/`)
/// keep their own commit chains; a dirty file there is their candidate, never
/// a document one. A staging file left by an interrupted publication belongs
/// to this surface: the next publication of that path removes it, and until
/// then it is neither a candidate nor an unmanaged change.
fn is_reserved_path(path: &str) -> bool {
    let first = path.split('/').next().unwrap_or(path);
    if matches!(first, ".git" | "knowledge" | "objects") {
        return true;
    }
    path.rsplit('/')
        .next()
        .unwrap_or(path)
        .ends_with(".shenko-publish")
}

/// Derive the honest operation label from what the worktree change contains.
/// The path set and the published revisions are the authority; this label
/// records what the change looked like for the audit trail.
fn classify_intake(
    root: &Path,
    additions: &[String],
    removals: &[String],
    live: &[MemoryDocumentRecord],
) -> String {
    if removals.is_empty() {
        return MEMORY_DOC_OP_CREATE.to_string();
    }
    if additions.is_empty() {
        return MEMORY_DOC_OP_RETIRE.to_string();
    }
    let moved = additions.iter().all(|path| {
        std::fs::read(root.join(path))
            .ok()
            .and_then(|bytes| document_id_from_body(&bytes))
            .is_some_and(|id| live.iter().any(|record| record.document_id == id))
    });
    if moved && additions.len() == removals.len() {
        MEMORY_DOC_OP_MOVE.to_string()
    } else if additions.len() == 1 && removals.len() > 1 {
        MEMORY_DOC_OP_MERGE.to_string()
    } else if removals.len() == 1 && additions.len() > 1 {
        MEMORY_DOC_OP_SPLIT.to_string()
    } else {
        MEMORY_DOC_OP_REVISE.to_string()
    }
}

/// Render one legacy entry as the document that preserves it. The entry's
/// facts stay verbatim and addressable; the migration never guesses a topic,
/// a directory or a title.
fn legacy_entry_document(entry: &shenko_store::MemoryEntry) -> String {
    let mut body = render_entry(entry);
    // The stable identity line lets a later move keep this history.
    let document_id = EntityId::derived(
        "memory-document-migration",
        format!("{}:{}", entry.entry_id, entry.record_revision).as_bytes(),
    );
    if !body.starts_with("---\n") {
        body = format!("---\ndocument_id: {document_id}\n---\n\n{body}");
    } else {
        body = body.replacen("---\n", &format!("---\ndocument_id: {document_id}\n"), 1);
    }
    body
}

/// Add (or keep) the stable identity line of one document body. A file that
/// already declares an id keeps its exact bytes, so an unchanged rewrite
/// stays a no-op.
fn with_document_id(body: &[u8], document_id: EntityId) -> Vec<u8> {
    if document_id_from_body(body).is_some() {
        return body.to_vec();
    }
    let line = format!("document_id: {document_id}\n");
    if body.starts_with(b"---\n") {
        let mut out = b"---\n".to_vec();
        out.extend_from_slice(line.as_bytes());
        out.extend_from_slice(&body[4..]);
        return out;
    }
    let mut out = b"---\n".to_vec();
    out.extend_from_slice(line.as_bytes());
    out.extend_from_slice(b"---\n\n");
    out.extend_from_slice(body);
    out
}

fn short_id(id: EntityId) -> String {
    let text = id.to_string();
    text.split('-').next().unwrap_or(&text).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_entry_is_short_and_replaces_no_taxonomy() {
        assert!(DEFAULT_ENTRY_BODY.len() < 1024);
        assert!(DEFAULT_ENTRY_BODY.contains("MEMORY.md"));
        // No forced classification: the seed names no knowledge category.
        for forbidden in ["knowledge/", "people/", "projects/", "research/"] {
            assert!(!DEFAULT_ENTRY_BODY.contains(forbidden));
        }
    }

    #[test]
    fn reserved_paths_are_outside_the_document_surface() {
        for path in ["knowledge/personal/note/x.md", "objects/ab.json", ".git/config"] {
            assert!(is_reserved_path(path), "reserved: {path}");
        }
        for path in ["MEMORY.md", "journal/2026-12.md", "legacy/entries/x.md"] {
            assert!(!is_reserved_path(path), "document: {path}");
        }
    }

    #[test]
    fn identity_line_is_added_once_and_never_rewrites_content() {
        let id = EntityId::new();
        let plain = b"# topic\n\nbody\n".to_vec();
        let once = with_document_id(&plain, id);
        assert!(once.starts_with(b"---\ndocument_id: "));
        assert!(once.ends_with(b"# topic\n\nbody\n"));
        assert_eq!(with_document_id(&once, id), once, "the id line is idempotent");
        let foreign = format!("---\ndocument_id: {}\n---\n\nbody\n", EntityId::new()).into_bytes();
        assert_eq!(with_document_id(&foreign, id), foreign);
        let frontmatter = b"---\nkind: note\n---\n\nbody\n".to_vec();
        let with_line = with_document_id(&frontmatter, id);
        let text = String::from_utf8(with_line).unwrap();
        assert!(text.starts_with("---\ndocument_id: "));
        assert!(text.contains("kind: note"));
    }

    #[test]
    fn intake_classification_is_derived_from_the_change_set() {
        let root = std::env::temp_dir().join(format!("doc-intake-{}", EntityId::new()));
        std::fs::create_dir_all(&root).unwrap();
        let live = Vec::new();
        assert_eq!(classify_intake(&root, &["a.md".into()], &[], &live), MEMORY_DOC_OP_CREATE);
        assert_eq!(classify_intake(&root, &[], &["a.md".into()], &live), MEMORY_DOC_OP_RETIRE);
        // A rename keeps the identity line at the new path: one identity,
        // one addition, one removal.
        let moved_id = EntityId::new();
        std::fs::write(
            root.join("renamed.md"),
            format!("---\ndocument_id: {moved_id}\n---\n").as_bytes(),
        )
        .unwrap();
        let moved_live = vec![MemoryDocumentRecord {
            document_id: moved_id,
            agent_id: EntityId::new(),
            path: "old.md".into(),
            revision: 2,
            digest: Digest::blake3(b"x").to_string(),
            head_commit: "head".into(),
            retired: false,
            created_at_ms: 0,
            updated_at_ms: 0,
        }];
        assert_eq!(
            classify_intake(&root, &["renamed.md".into()], &["old.md".into()], &moved_live),
            MEMORY_DOC_OP_MOVE
        );
        let live = vec![MemoryDocumentRecord {
            document_id: EntityId::new(),
            agent_id: EntityId::new(),
            path: "a.md".into(),
            revision: 2,
            digest: Digest::blake3(b"x").to_string(),
            head_commit: "head".into(),
            retired: false,
            created_at_ms: 0,
            updated_at_ms: 0,
        }];
        std::fs::write(root.join("b.md"), b"---\ndocument_id: x\n---\n").unwrap();
        // Without a kept identity line a same-count add/remove set is a plain
        // revision; a merge is one target over several sources, a split is
        // one source into several parts.
        assert_eq!(classify_intake(&root, &["b.md".into()], &["a.md".into()], &live), MEMORY_DOC_OP_REVISE);
        assert_eq!(
            classify_intake(&root, &["b.md".into(), "c.md".into()], &["a.md".into()], &live),
            MEMORY_DOC_OP_SPLIT
        );
        assert_eq!(
            classify_intake(&root, &["b.md".into()], &["a.md".into(), "d.md".into()], &live),
            MEMORY_DOC_OP_MERGE
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn legacy_document_preserves_every_entry_fact() {
        let mut entry = shenko_store::MemoryEntry::new(EntityId::new(), "原始正文");
        entry.kind = "confidentiality_request".into();
        entry.scope = "personal".into();
        entry.source = Some("conversation:abc".into());
        entry.applicability = Some("只在办公室".into());
        entry.confidence = Some(0.5);
        let body = legacy_entry_document(&entry);
        assert!(body.contains("entry_id: "));
        assert!(body.contains("document_id: "));
        assert!(body.contains("kind: confidentiality_request"));
        assert!(body.contains("scope: personal"));
        assert!(body.contains("source: conversation:abc"));
        assert!(body.contains("applicability: 只在办公室"));
        assert!(body.contains("confidence: 0.5"));
        assert!(body.ends_with("原始正文\n"));
        // The same entry renders the same document identity every time.
        assert_eq!(legacy_entry_document(&entry), body);
    }
}