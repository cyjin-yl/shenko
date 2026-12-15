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
//!   rather than adopting it silently (the candidate is retained).
//! * A stale candidate (the tree moved under it) is a persistent conflict.
//! * A crash between the Git commit and the ledger apply is recovered by
//!   verifying that the recorded head's tree differs from the current head
//!   only in this change set's paths; otherwise the intent conflicts and the
//!   candidate stays.
//! * Identity is stable across moves: the file carries its `document_id`
//!   frontmatter line, so renaming a document keeps its revision history,
//!   and a split part that carries the parent id keeps the parent's history.
//!
//! The legacy entry projection under `knowledge/`, entry ids, tombstones,
//! supersession chains and original bytes are untouched here; migration is
//! one-way and journaled in the store.
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, ensure};
use shenko_store::{
    MemoryDocumentAdmission, MemoryDocumentChange, MemoryDocumentCommitReceipt,
    MemoryDocumentIntentRecord, MemoryDocumentIntentState, MemoryDocumentPayload,
    MemoryDocumentRecord, MemoryDocumentRequest, MemoryDocumentTreeState,
    MEMORY_DOC_OP_CREATE, MEMORY_DOC_OP_MERGE, MEMORY_DOC_OP_MOVE, MEMORY_DOC_OP_RETIRE,
    MEMORY_DOC_OP_REVISE, MEMORY_DOC_OP_SPLIT, Store, document_id_from_body,
};
use shenko_types::ids::EntityId;
use shenko_types::object::Digest;

use crate::excerpt::excerpt_for;
use crate::knowledge::{GitKnowledgeStore, render_entry};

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
}

impl MemoryDocumentStore {
    /// Open the document surface over an existing memory repository and
    /// ledger. The repository itself is owned by [`GitKnowledgeStore`]; this
    /// surface publishes into it under the same whole-repository lock.
    pub fn open(store: Arc<Store>, knowledge: Arc<GitKnowledgeStore>) -> Result<Self> {
        Ok(Self { store, knowledge })
    }

    pub fn root(&self) -> &Path {
        self.knowledge.root()
    }

    /// The durable tree state: head commit and applied change-set count.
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
        let operation_id = EntityId::derived("memory-document-default-entry", DEFAULT_ENTRY_PATH.as_bytes());
        let request = MemoryDocumentChangeRequest {
            operation_id,
            agent_id,
            branch_id,
            op: MEMORY_DOC_OP_CREATE.to_string(),
            changes: vec![MemoryDocumentFileChange {
                path: DEFAULT_ENTRY_PATH.to_string(),
                content: Some(DEFAULT_ENTRY_BODY.as_bytes().to_vec()),
            }],
            expected_head: Some(String::new()),
            summary: "seed the default short memory entry".to_string(),
            sources: vec!["seed:default-entry".to_string()],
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
            "document change set is empty"
        );
        let mut sealed: Vec<MemoryDocumentChange> = Vec::with_capacity(request.changes.len());
        for change in &request.changes {
            let digest = match &change.content {
                Some(bytes) => {
                    ensure!(
                        bytes.len() <= MAX_DOCUMENT_BYTES,
                        "document candidate exceeds {} bytes: {}",
                        MAX_DOCUMENT_BYTES,
                        change.path
                    );
                    Some(self.seal_candidate(&change.path, bytes)?)
                }
                None => None,
            };
            sealed.push(MemoryDocumentChange { path: change.path.clone(), content_digest: digest });
        }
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
            payload: MemoryDocumentPayload { changes: sealed },
            expected_head,
            summary: request.summary.clone(),
            sources: request.sources.clone(),
        })?;
        Ok(admitted)
    }

    /// Publish one admitted intent: materialize its exact candidates, verify
    /// the tree is otherwise untouched, commit the whole change set in one
    /// commit, verify the committed bytes and record the receipt.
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
            MemoryDocumentIntentState::Failed | MemoryDocumentIntentState::Conflicted => {
                return Ok(MemoryDocumentPublishOutcome::Rejected {
                    reason: intent.reason.unwrap_or_else(|| intent.state.as_str().to_string()),
                });
            }
            MemoryDocumentIntentState::Accepted => {}
        }

        // Resolve every change to its final bytes and identity before any
        // filesystem write, so a refusal leaves the worktree untouched.
        // Content changes resolve first: a move publishes one identity at a
        // new path, so the old path of the same identity is a path change,
        // not a retirement.
        let mut resolved: Vec<ResolvedChange> = Vec::with_capacity(intent.payload.changes.len());
        let mut moved_identities: Vec<EntityId> = Vec::new();
        for change in &intent.payload.changes {
            let Some(digest) = &change.content_digest else { continue };
            let bytes = self
                .store
                .cas
                .read_object(&Digest(digest.clone()))
                .context("read sealed document candidate")?;
            let document_id =
                self.resolve_identity(intent.agent_id, &change.path, &bytes)?;
            let final_bytes = with_document_id(&bytes, document_id);
            let final_digest = if final_bytes == bytes {
                digest.clone()
            } else {
                self.seal_candidate(&change.path, &final_bytes)?
            };
            moved_identities.push(document_id);
            resolved.push(ResolvedChange {
                path: change.path.clone(),
                document_id,
                digest: Some(final_digest),
                bytes: Some(final_bytes),
            });
        }
        // A removal whose identity is published elsewhere in this same change
        // set is part of that move; a real retirement keeps its tombstone.
        for change in &intent.payload.changes {
            if change.content_digest.is_some() { continue; }
            let record = self
                .store
                .memory_document_at_path(intent.agent_id, &change.path)?
                .ok_or_else(|| {
                    anyhow!("document retirement names no current document: {}", change.path)
                })?;
            if moved_identities.contains(&record.document_id) { continue; }
            resolved.push(ResolvedChange {
                path: change.path.clone(),
                document_id: record.document_id,
                digest: None,
                bytes: None,
            });
        }

        let head = self.knowledge.head_or_empty()?;
        // The change set's own paths, deletions included: a moved document's
        // vacated path must be staged and committed with the rest, and it is
        // never a foreign change.
        let change_paths: Vec<String> =
            intent.payload.changes.iter().map(|change| change.path.clone()).collect();
        let mut recovered = false;
        let mut publish_operation = operation_id;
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
                    let published_moved = tree
                        .head_commit
                        .as_deref()
                        .is_some_and(|recorded| recorded != intent.expected_head);
                    if !published_moved {
                        let reason = format!(
                            "document tree moved before publish: expected {}, current {}",
                            intent.expected_head, head
                        );
                        self.store.fail_memory_document(operation_id, true, &reason)?;
                        return Ok(MemoryDocumentPublishOutcome::Conflicted { reason });
                    }
                    // Another publication intervened: re-admit the exact same
                    // change set against the head that is current now. This
                    // publication lock is held, so no further publication can
                    // intervene before the commit.
                    let readmission = EntityId::derived(
                        "memory-document-candidate",
                        format!("{}:{}", operation_id, head).as_bytes(),
                    );
                    match self.store.submit_memory_document(&MemoryDocumentRequest {
                        operation_id: readmission,
                        agent_id: intent.agent_id,
                        branch_id: intent.branch_id,
                        op: intent.op.clone(),
                        payload: intent.payload.clone(),
                        expected_head: head.clone(),
                        summary: intent.summary.clone(),
                        sources: intent.sources.clone(),
                    })? {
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
                                .memory_document_intent(readmission)?
                                .ok_or_else(|| anyhow!("readmitted intent vanished"))?;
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
            // A foreign worktree change is never adopted silently.
            for (_, dirty) in self.knowledge.status_entries()? {
                if change_paths.iter().any(|path| path == &dirty) || is_reserved_path(&dirty) {
                    continue;
                }
                let reason = format!("unmanaged change retained as candidate, not published: {dirty}");
                self.store.fail_memory_document(publish_operation, true, &reason)?;
                return Ok(MemoryDocumentPublishOutcome::Conflicted { reason });
            }
        }

        // Materialize the exact candidates, then verify the worktree agrees.
        for change in &resolved {
            let absolute = self.knowledge.root().join(&change.path);
            match &change.bytes {
                Some(bytes) => {
                    if let Some(parent) = absolute.parent() {
                        std::fs::create_dir_all(parent)
                            .with_context(|| format!("create document directory for {}", change.path))?;
                    }
                    let current = std::fs::read(&absolute).ok();
                    if current.as_deref() != Some(bytes.as_slice()) {
                        if current.is_some() {
                            std::fs::remove_file(&absolute)
                                .with_context(|| format!("replace document {}", change.path))?;
                        }
                        std::fs::write(&absolute, bytes)
                            .with_context(|| format!("write document {}", change.path))?;
                    }
                }
                None => {
                    match std::fs::symlink_metadata(&absolute) {
                        Ok(metadata) => {
                            ensure!(
                                metadata.is_file(),
                                "document retirement is not a regular file: {}",
                                change.path
                            );
                            std::fs::remove_file(&absolute)
                                .with_context(|| format!("retire document {}", change.path))?;
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => {
                            return Err(anyhow::Error::new(error))
                                .with_context(|| format!("retire document {}", change.path));
                        }
                    }
                }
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
                        let reason = format!("document retirement did not remove the file: {}", change.path);
                        self.store.fail_memory_document(publish_operation, false, &reason)?;
                        return Ok(MemoryDocumentPublishOutcome::Failed { reason });
                    }
                }
            }
        }

        // One commit for the whole change set, or the existing head when the
        // bytes were already committed exactly (an interrupted publish).
        let published_head = if recovered {
            head.clone()
        } else {
            let message = format!("memory document: {} {}", intent.op, short_id(publish_operation));
            let commit_paths: Vec<&str> = change_paths.iter().map(String::as_str).collect();
            self.knowledge
                .commit_paths(&commit_paths, &message)?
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

        let entries: Vec<shenko_store::MemoryDocumentApply> = resolved
            .iter()
            .map(|change| shenko_store::MemoryDocumentApply {
                document_id: change.document_id.to_string(),
                path: change.path.clone(),
                content_digest: change.digest.clone(),
            })
            .collect();
        match self.store.commit_memory_document(publish_operation, &published_head, &entries)? {
            shenko_store::MemoryDocumentCommitOutcome::Committed(receipt) => {
                Ok(MemoryDocumentPublishOutcome::Committed(receipt))
            }
            shenko_store::MemoryDocumentCommitOutcome::Replayed(receipt) => {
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
                match self.publish(intent.operation_id)? {
                    MemoryDocumentPublishOutcome::Committed(_)
                    | MemoryDocumentPublishOutcome::Replayed(_) => committed += 1,
                    _ => {}
                }
            }
        }
        Ok(committed)
    }

    /// Take the current worktree deviations as candidates and publish them
    /// through the same commit chain. This is how ordinary Markdown editing
    /// becomes memory: the file write is a candidate, this call gives it a
    /// durable intent, an expected revision and a receipt.
    ///
    /// Returns `None` when the worktree matches the published tree.
    pub fn ingest_worktree(
        &self,
        agent_id: EntityId,
        branch_id: EntityId,
        operation_id: EntityId,
    ) -> Result<Option<MemoryDocumentCommitReceipt>> {
        let guard = self.knowledge.publication_guard();
        let _guard = guard
            .lock()
            .map_err(|_| anyhow!("memory Git publication lock poisoned"))?;
        let dirty = self.knowledge.status_entries()?;
        let mut additions: Vec<String> = Vec::new();
        let mut removals: Vec<String> = Vec::new();
        let mut created: Vec<String> = Vec::new();
        let mut revised: Vec<String> = Vec::new();
        for (status, path) in &dirty {
            if is_reserved_path(path) {
                continue;
            }
            let absolute = self.knowledge.root().join(path);
            if status.contains('D') {
                removals.push(path.clone());
                continue;
            }
            if !absolute.is_file() {
                anyhow::bail!("document candidate is not a regular file: {path}");
            }
            additions.push(path.clone());
            if status.starts_with("??") || status.contains('A') {
                created.push(path.clone());
            } else {
                revised.push(path.clone());
            }
        }
        if additions.is_empty() && removals.is_empty() {
            return Ok(None);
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
            changes.push(MemoryDocumentFileChange { path: path.clone(), content: Some(bytes) });
        }
        for path in &removals {
            changes.push(MemoryDocumentFileChange { path: path.clone(), content: None });
        }
        let op = classify_intake(self.knowledge.root(), &additions, &removals, &live);
        let request = MemoryDocumentChangeRequest {
            operation_id,
            agent_id,
            branch_id,
            op,
            changes,
            expected_head: None,
            summary: format!(
                "worktree intake: {} created, {} revised, {} removed",
                created.len(),
                revised.len(),
                removals.len()
            ),
            sources: vec!["file-capability:memory".to_string()],
        };
        drop(_guard);
        self.submit(&request)?;
        match self.publish(operation_id)? {
            MemoryDocumentPublishOutcome::Committed(receipt)
            | MemoryDocumentPublishOutcome::Replayed(receipt) => Ok(Some(receipt)),
            // A refused candidate stays exactly where the subject wrote it;
            // the next intake round re-candidates it with a fresh operation.
            _ => Ok(None),
        }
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
            record: MemoryDocumentRecord { path: revision.path, digest: revision.digest, ..record },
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
            let record = self
                .store
                .memory_document(hit.document_id)?
                .ok_or_else(|| anyhow!("indexed document has no current row"))?;
            let bytes = self
                .store
                .cas
                .read_object(&Digest(hit.digest.clone()))
                .context("read indexed document bytes")?;
            let text = String::from_utf8_lossy(&bytes);
            results.push(MemoryDocumentHit { record, excerpt: excerpt_for(&text, query) });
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
        let pending = self
            .store
            .pending_memory_document_migration_page(agent_id, None, limit)?;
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
            let body = legacy_entry_document(&entry);
            let request = MemoryDocumentChangeRequest {
                operation_id,
                agent_id,
                branch_id,
                op: MEMORY_DOC_OP_CREATE.to_string(),
                changes: vec![MemoryDocumentFileChange {
                    path: path.clone(),
                    content: Some(body.clone().into_bytes()),
                }],
                expected_head: None,
                summary: format!("migrate legacy memory entry {}", entry.entry_id),
                sources: vec![format!("memory-entry:{}", entry.entry_id)],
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
                    self.store.record_memory_document_migration(
                        &shenko_store::MemoryDocumentMigrationUpdate {
                            entry_id: entry.entry_id,
                            agent_id,
                            state: "migrated".to_string(),
                            document_id: document_id.parse().ok(),
                            path: Some(path.clone()),
                            digest,
                            reason: None,
                        },
                    )?;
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
        outcome.remaining = self
            .store
            .pending_memory_document_migration_page(agent_id, None, usize::MAX)?
            .len();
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
            .map_err(|error| anyhow!("seal document candidate {path}: {error}"))?;
        Ok(sealed.object.digest.to_string())
    }

    /// Decide which identity a candidate belongs to: the id the file itself
    /// declares, else the live document at that path, else a new one.
    fn resolve_identity(
        &self,
        agent_id: EntityId,
        path: &str,
        bytes: &[u8],
    ) -> Result<EntityId> {
        let declared = document_id_from_body(bytes);
        let at_path = self.store.memory_document_at_path(agent_id, path)?;
        match (declared, at_path) {
            (Some(id), Some(record)) if record.document_id == id => Ok(id),
            (Some(_), Some(record)) => Err(anyhow!(
                "document path {} is held by another document {}",
                path,
                record.document_id
            )),
            // A moved file keeps its identity and history even though the
            // destination path is free.
            (Some(id), None) => Ok(id),
            (None, Some(record)) => Ok(record.document_id),
            (None, None) => Ok(EntityId::new()),
        }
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
        if intent.expected_head.is_empty() {
            return Ok(false);
        }
        let differing = self
            .knowledge
            .run_git_bytes(&["diff", "--name-only", "--no-renames", &intent.expected_head, head])
            .context("diff expected and current document tree heads")?;
        let differing = String::from_utf8_lossy(&differing);
        let allowed: Vec<&str> = resolved.iter().map(|change| change.path.as_str()).collect();
        for path in differing.lines() {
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
    bytes: Option<Vec<u8>>,
}

/// Is this repo path outside the document surface? The legacy entry
/// projection (`knowledge/`) and the managed object pointers (`objects/`)
/// keep their own commit chains; a dirty file there is their candidate, never
/// a document one.
fn is_reserved_path(path: &str) -> bool {
    let first = path.split('/').next().unwrap_or(path);
    matches!(first, ".git" | "knowledge" | "objects")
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