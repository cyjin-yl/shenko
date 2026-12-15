//! The document-first memory surface, end to end over a real Store, a real
//! CAS and a real managed Git repository.
//!
//! The document-first memory contract (docs/specs/memory.md, decision 0014)
//! and issue #566: the subject organizes Markdown documents; every file operation
//! is a candidate that must pass one durable intent chain to become current
//! memory; legacy entries migrate once and stay readable; a bare file or Git
//! change never becomes current.
//!
//! Each test owns its own data directory and its own repository, so the whole
//! file is deterministic and rerunnable in parallel.
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow};
use shenko_memory::{
    MemoryDocumentChangeRequest, MemoryDocumentFileChange, MemoryDocumentPublishOutcome,
    MemoryDocumentStore,
};
use shenko_store::{
    MemoryDocumentCommitReceipt, MemoryDocumentIntentState, MemoryEntry, Store,
};
use shenko_types::ids::EntityId;

struct Fixture {
    root: PathBuf,
    store: Arc<Store>,
    knowledge: Arc<shenko_memory::GitKnowledgeStore>,
    documents: Arc<MemoryDocumentStore>,
    agent: EntityId,
    branch: EntityId,
}

impl Fixture {
    fn open(name: &str) -> Result<Self> {
        let root = std::env::temp_dir().join(format!("shenko-doc-{name}-{}", EntityId::new()));
        std::fs::create_dir_all(&root)?;
        let store = Arc::new(Store::open(root.join("ledger.db"), root.join("cas"))?);
        let knowledge =
            Arc::new(shenko_memory::GitKnowledgeStore::open(root.join("memory"))?);
        let documents = Arc::new(MemoryDocumentStore::open(
            Arc::clone(&store),
            Arc::clone(&knowledge),
        )?);
        Ok(Self {
            root,
            store,
            knowledge,
            documents,
            agent: EntityId::new(),
            branch: EntityId::new(),
        })
    }

    fn repo(&self) -> &Path {
        self.knowledge.root()
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(self.repo())
            .args(args)
            .output()
            .with_context(|| format!("run git {args:?}"))?;
        anyhow::ensure!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    fn head(&self) -> Result<String> {
        Ok(self.git(&["rev-parse", "HEAD"])?.trim().to_string())
    }

    fn commit_count(&self) -> Result<u64> {
        Ok(self.git(&["rev-list", "--count", "--all"])?.trim().parse()?)
    }

    fn write_worktree(&self, path: &str, bytes: &[u8]) -> Result<()> {
        let absolute = self.repo().join(path);
        if let Some(parent) = absolute.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&absolute, bytes)?;
        Ok(())
    }

    fn read_worktree(&self, path: &str) -> Result<Vec<u8>> {
        Ok(std::fs::read(self.repo().join(path))?)
    }

    /// Stage and publish one explicit change set, returning its receipt.
    fn publish_change(
        &self,
        op: &str,
        changes: Vec<MemoryDocumentFileChange>,
    ) -> Result<MemoryDocumentCommitReceipt> {
        let operation_id = EntityId::new();
        self.documents.submit(&MemoryDocumentChangeRequest {
            operation_id,
            agent_id: self.agent,
            branch_id: self.branch,
            op: op.to_string(),
            changes,
            expected_head: None,
            summary: format!("test {op}"),
            sources: vec!["test:document-surface".to_string()],
        })?;
        self.receipt_of(operation_id)
    }

    fn receipt_of(&self, operation_id: EntityId) -> Result<MemoryDocumentCommitReceipt> {
        match self.documents.publish(operation_id)? {
            MemoryDocumentPublishOutcome::Committed(receipt)
            | MemoryDocumentPublishOutcome::Replayed(receipt) => Ok(receipt),
            MemoryDocumentPublishOutcome::Rejected { reason }
            | MemoryDocumentPublishOutcome::Conflicted { reason }
            | MemoryDocumentPublishOutcome::Failed { reason } => Err(anyhow!(reason)),
        }
    }

    fn content(path: &str, bytes: &str) -> MemoryDocumentFileChange {
        MemoryDocumentFileChange {
            path: path.to_string(),
            content: Some(bytes.as_bytes().to_vec()),
        }
    }

}

/// DOCMEM-01: a real first boot, restart, and subject-organized documents.
#[test]
fn first_boot_seeds_one_entry_and_the_subject_organizes_documents() -> Result<()> {
    let fixture = Fixture::open("first-boot")?;
    assert!(fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?);
    assert!(!fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?);

    // The short entry is the only seeded document: no forced taxonomy.
    let documents = fixture.documents.list(fixture.agent, false)?;
    assert_eq!(documents.len(), 1);
    assert_eq!(documents[0].path, "MEMORY.md");
    let entry = fixture
        .documents
        .read_current(fixture.agent, "MEMORY.md")?
        .context("the seeded entry must be readable")?;
    let entry_text = String::from_utf8(entry.body.clone())?;
    assert!(entry_text.contains("MEMORY.md"));
    assert!(String::from_utf8(entry.body)?.contains("document_id: "));
    assert!(fixture.read_worktree("MEMORY.md")?.starts_with(b"---\ndocument_id: "));

    // The subject creates its own topic directories and a time-organized
    // journal, and revises one of them.
    fixture.publish_change(
        "create",
        vec![
            Fixture::content("projects/proto-ui.md", "# proto-ui\n\n原型界面笔记\n"),
            Fixture::content("journal/2026-12.md", "# 2026-12\n\n今天和主人聊了文档化记忆。\n"),
        ],
    )?;
    let topic = fixture
        .documents
        .read_current(fixture.agent, "projects/proto-ui.md")?
        .context("a subject-created topic document must be readable")?;
    let topic_text = String::from_utf8(topic.body.clone())?;
    assert!(topic_text.contains("原型界面笔记"));
    assert_eq!(fixture.documents.list(fixture.agent, false)?.len(), 3);

    // A restart reopens the same ledger and repository: the documents, the
    // tree head and the search all survive it.
    let reopened = MemoryDocumentStore::open(
        Arc::clone(&fixture.store),
        Arc::clone(&fixture.knowledge),
    )?;
    let documents = reopened.list(fixture.agent, false)?;
    assert_eq!(documents.len(), 3);
    let tree = reopened.tree_state()?;
    assert!(tree.head_commit.is_some());
    assert!(tree.tree_revision >= 2);
    let reread = reopened
        .read_current(fixture.agent, "journal/2026-12.md")?
        .context("the journal must survive a restart")?;
    assert!(String::from_utf8(reread.body)?.contains("文档化记忆"));

    // The subject revises through the same chain; the old version stays
    // readable and the current one is what search sees.
    fixture.publish_change(
        "revise",
        vec![Fixture::content(
            "journal/2026-12.md",
            "# 2026-12\n\n今天和主人聊了文档化记忆，并整理了主题文档。\n",
        )],
    )?;
    let journal = fixture
        .documents
        .read_current(fixture.agent, "journal/2026-12.md")?
        .context("the revised journal must be readable")?;
    let revisions = fixture.documents.revisions(journal.record.document_id)?;
    assert_eq!(revisions.len(), 2);
    let old = fixture
        .documents
        .read_revision(journal.record.document_id, 1)?
        .context("the first version must stay readable")?;
    assert!(String::from_utf8(old.body)?.contains("聊了文档化记忆。"));
    assert!(String::from_utf8(journal.body)?.contains("整理了主题文档"));

    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}

/// DOCMEM-02/03: file operations are candidates; a bare file or Git change is
/// never adopted, and an interrupted publish recovers without duplicating.
#[test]
fn candidates_need_the_commit_chain_and_foreign_changes_are_refused() -> Result<()> {
    let fixture = Fixture::open("candidates")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    let base_head = fixture.head()?;

    // A bare file write is a candidate: it is not current memory yet.
    fixture.write_worktree("notes/bare.md", "# 裸写入\n\n还没有提交\n".as_bytes())?;
    assert!(
        fixture.documents.read_current(fixture.agent, "notes/bare.md")?.is_none(),
        "a bare file write must not become current memory"
    );
    assert!(fixture.documents.list(fixture.agent, false)?.iter().all(|document| document.path != "notes/bare.md"));

    // The intake takes the candidate through the chain: intent, expected
    // revision, one commit, one receipt.
    let operation_id = EntityId::new();
    let receipt = fixture
        .documents
        .ingest_worktree(fixture.agent, fixture.branch, operation_id)?
        .context("the worktree candidate must publish")?;
    assert_eq!(receipt.documents.len(), 1);
    assert_ne!(receipt.head_commit, base_head);
    let bare = fixture
        .documents
        .read_current(fixture.agent, "notes/bare.md")?
        .context("the published candidate must be readable")?;
    // The published bytes keep the subject's text and carry the stable
    // identity line the surface adds before committing.
    assert!(bare.body.ends_with("# 裸写入\n\n还没有提交\n".as_bytes()));
    assert!(String::from_utf8(bare.body.clone())?.contains("document_id: "));
    assert_eq!(bare.record.revision, 1);
    // The published bytes carry the stable identity line.
    assert!(String::from_utf8(bare.body.clone())?.contains("document_id: "));

    // An external Git commit bypassing the chain is never current memory.
    let admitted = EntityId::new();
    fixture.documents.submit(&MemoryDocumentChangeRequest {
        operation_id: admitted,
        agent_id: fixture.agent,
        branch_id: fixture.branch,
        op: "create".to_string(),
        changes: vec![Fixture::content("notes/late.md", "# late\n\n候选正文\n")],
        expected_head: None,
        summary: "test external head".to_string(),
        sources: Vec::new(),
    })?;
    let external_head = base_head;
    fixture.write_worktree("EXTERNAL.md", "外部直接提交\n".as_bytes())?;
    fixture.git(&["add", "-A"])?;
    fixture.git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "--quiet", "-m", "external"])?;
    assert_ne!(fixture.head()?, external_head);
    let outcome = fixture.documents.publish(admitted)?;
    assert!(
        matches!(outcome, MemoryDocumentPublishOutcome::Conflicted { .. }),
        "an external head must conflict the candidate, got {outcome:?}"
    );
    assert!(
        fixture.documents.read_current(fixture.agent, "EXTERNAL.md")?.is_none(),
        "an external Git change must not become current memory"
    );
    assert!(
        fixture.documents.read_current(fixture.agent, "notes/late.md")?.is_none(),
        "a conflicted candidate must not publish"
    );
    let intent = fixture
        .store
        .memory_document_intent(admitted)?
        .context("the admitted intent must stay durable")?;
    assert_eq!(intent.state, MemoryDocumentIntentState::Conflicted);
    assert!(intent.reason.as_deref().is_some_and(|reason| reason.contains("tree moved")));
    let external_head_now = fixture.head()?;

    // An unmanaged worktree change also refuses publication of an unrelated
    // document instead of silently adopting it.
    let rejected = EntityId::new();
    fixture.documents.submit(&MemoryDocumentChangeRequest {
        operation_id: rejected,
        agent_id: fixture.agent,
        branch_id: fixture.branch,
        op: "create".to_string(),
        changes: vec![Fixture::content("notes/after.md", "# after\n\n后续候选\n")],
        expected_head: None,
        summary: "test foreign worktree".to_string(),
        sources: Vec::new(),
    })?;
    fixture.write_worktree("notes/after.md", "# after\n\n后续候选\n".as_bytes())?;
    fixture.write_worktree("UNMANAGED.md", "未纳管的裸文件\n".as_bytes())?;
    let outcome = fixture.documents.publish(rejected)?;
    assert!(
        matches!(outcome, MemoryDocumentPublishOutcome::Conflicted { .. }),
        "a foreign worktree change must conflict publication, got {outcome:?}"
    );
    assert_eq!(
        fixture.read_worktree("UNMANAGED.md")?,
        "未纳管的裸文件\n".as_bytes(),
        "the foreign candidate must be retained, not deleted"
    );
    assert_eq!(fixture.head()?, external_head_now, "no commit may be fabricated");
    assert!(fixture.documents.read_current(fixture.agent, "notes/after.md")?.is_none());

    // A crash between the Git commit and the ledger apply is recovered by
    // verifying that the recorded head differs only in this change set, and
    // it never produces a second commit. The external commit is rewound
    // first: the document surface never publishes on top of a history it did
    // not write, so the repository returns to the last published document
    // head before the interrupted publication is replayed.
    std::fs::remove_file(fixture.repo().join("UNMANAGED.md"))?;
    let document_head = fixture
        .documents
        .tree_state()?
        .head_commit
        .context("the published document tree must have a head")?;
    fixture.git(&["reset", "--quiet", "--hard", &document_head])?;
    assert!(!fixture.git(&["log", "--oneline", "-1"])?.contains("external"));
    let recovered = EntityId::new();
    // The candidate already carries its stable identity line, so the bytes a
    // publisher commits are exactly the bytes the caller sealed.
    let crash_id = EntityId::new();
    let crash_body = format!("---\ndocument_id: {crash_id}\n---\n\n# crash\n\n崩溃恢复\n");
    fixture.documents.submit(&MemoryDocumentChangeRequest {
        operation_id: recovered,
        agent_id: fixture.agent,
        branch_id: fixture.branch,
        op: "create".to_string(),
        changes: vec![Fixture::content("notes/crash.md", &crash_body)],
        expected_head: None,
        summary: "test interrupted publish".to_string(),
        sources: Vec::new(),
    })?;
    let intent = fixture
        .store
        .memory_document_intent(recovered)?
        .context("the interrupted intent must stay durable")?;
    let digest = intent.payload.changes[0]
        .content_digest
        .clone()
        .context("the candidate must be sealed")?;
    let bytes = fixture.store.cas.read_object(&shenko_types::object::Digest(digest))?;
    assert_eq!(bytes, crash_body.as_bytes(), "the sealed candidate is exact");
    fixture.write_worktree("notes/crash.md", &bytes)?;
    fixture.git(&["add", "-A", "--", "notes/crash.md"])?;
    fixture.git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "--quiet", "-m", "interrupted"])?;
    let interrupted_head = fixture.head()?;
    let commits_before = fixture.commit_count()?;
    let receipt = fixture.receipt_of(recovered)?;
    assert_eq!(receipt.head_commit, interrupted_head);
    assert_eq!(fixture.commit_count()?, commits_before, "recovery must not duplicate the commit");
    let recovered_document = fixture
        .documents
        .read_current(fixture.agent, "notes/crash.md")?
        .context("the recovered document must be current")?;
    assert_eq!(recovered_document.body, bytes);
    assert_eq!(recovered_document.record.revision, 1);

    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}

/// DOCMEM-01/03: one identity across a rename, a split and a retirement.
#[test]
fn move_split_and_retire_keep_one_stable_identity() -> Result<()> {
    let fixture = Fixture::open("organize")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;

    // The subject writes a document and revises it.
    fixture.publish_change("create", vec![Fixture::content("topic/a.md", "# a\n\n初版正文\n")])?;
    let first = fixture
        .documents
        .read_current(fixture.agent, "topic/a.md")?
        .context("the created document must be readable")?;
    let document_id = first.record.document_id;
    assert_eq!(first.record.revision, 1);

    // A rename keeps the identity line, so history follows the file.
    let renamed_bytes = first.body.clone();
    std::fs::remove_file(fixture.repo().join("topic/a.md"))?;
    fixture.write_worktree("archive/a.md", &renamed_bytes)?;
    let receipt = fixture
        .documents
        .ingest_worktree(fixture.agent, fixture.branch, EntityId::new())?
        .context("the rename candidate must publish")?;
    assert_eq!(receipt.op, "move");
    assert_eq!(receipt.documents.len(), 1);
    let moved = fixture
        .documents
        .read_current(fixture.agent, document_id.to_string().as_str())?
        .context("the moved document must be reachable by stable id")?;
    assert_eq!(moved.record.path, "archive/a.md");
    assert_eq!(moved.record.document_id, document_id);
    assert!(fixture.documents.read_current(fixture.agent, "topic/a.md")?.is_none());
    let revisions = fixture.documents.revisions(document_id)?;
    assert_eq!(revisions.len(), 2, "the rename is a new version of one identity");
    assert_eq!(revisions[0].path, "topic/a.md");
    assert_eq!(revisions[1].path, "archive/a.md");

    // A split: neither part claims the source's identity, so the split is two
    // new documents and the source document is retired.
    std::fs::remove_file(fixture.repo().join("archive/a.md"))?;
    fixture.write_worktree("archive/a-part-1.md", "# a part 1\n\n拆分出来的第一份\n".as_bytes())?;
    fixture.write_worktree("archive/a-part-2.md", "# a part 2\n\n拆分出来的第二份\n".as_bytes())?;
    let receipt = fixture
        .documents
        .ingest_worktree(fixture.agent, fixture.branch, EntityId::new())?
        .context("the split candidate must publish")?;
    assert_eq!(receipt.op, "split");
    let parts: Vec<String> = receipt
        .documents
        .iter()
        .map(|entry| entry.path.clone())
        .collect();
    assert!(parts.contains(&"archive/a-part-1.md".to_string()));
    assert!(parts.contains(&"archive/a-part-2.md".to_string()));
    // The source identity is retired: the default surface does not return it,
    // its bytes stay readable, and the parts are independent documents.
    assert!(fixture.documents.read_current(fixture.agent, "archive/a.md")?.is_none());
    let retired = fixture.documents.list(fixture.agent, true)?;
    assert!(retired.iter().any(|document| document.document_id == document_id && document.retired));
    let source_revisions = fixture.documents.revisions(document_id)?;
    assert_eq!(source_revisions.len(), 2, "the source keeps its own history");
    let part_one = fixture
        .documents
        .read_current(fixture.agent, "archive/a-part-1.md")?
        .context("the first split part must be readable")?;
    assert_ne!(part_one.record.document_id, document_id, "a split creates new identities");
    let part_two = fixture
        .documents
        .read_current(fixture.agent, "archive/a-part-2.md")?
        .context("the second split part must be readable")?;
    assert_ne!(part_two.record.document_id, part_one.record.document_id);

    // A retirement is a semantic forget of the current representation.
    std::fs::remove_file(fixture.repo().join("archive/a-part-2.md"))?;
    let receipt = fixture
        .documents
        .ingest_worktree(fixture.agent, fixture.branch, EntityId::new())?
        .context("the retirement candidate must publish")?;
    assert_eq!(receipt.op, "retire");
    assert!(receipt.documents.iter().all(|entry| entry.retired));
    let hits = fixture.documents.search(fixture.agent, "拆分出来的第二份", 10, false)?;
    assert!(hits.is_empty(), "a retired document leaves the default surface");
    let retired_hits = fixture.documents.search(fixture.agent, "拆分出来的第二份", 10, true)?;
    assert_eq!(retired_hits.len(), 1, "the retired bytes stay searchable on request");
    // A retired document leaves the default path surface; its original bytes
    // stay readable through its stable identity and its published versions.
    let retired_id: EntityId = receipt.documents[0]
        .document_id
        .parse()
        .context("the receipt must name the retired document")?;
    let retired_document = fixture
        .documents
        .read_current(fixture.agent, retired_id.to_string().as_str())?
        .context("the retired document stays readable by stable id")?;
    assert!(retired_document.body.ends_with("# a part 2\n\n拆分出来的第二份\n".as_bytes()));
    assert!(retired_document.record.retired);
    let retired_versions = fixture.documents.revisions(retired_id)?;
    assert_eq!(retired_versions.len(), 1);
    assert!(fixture.documents.read_current(fixture.agent, "archive/a-part-2.md")?.is_none());

    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}

/// Migration: one pass over legacy entries, journaled and idempotent, with the
/// old interfaces intact and no ongoing double write.
#[test]
fn legacy_entries_migrate_once_and_stay_readable() -> Result<()> {
    let fixture = Fixture::open("migration")?;
    let agent = fixture.agent;

    // A real legacy history: one fact revised twice, one forgotten fact.
    let mut first = MemoryEntry::new(agent, "第一版事实 需要修订");
    first.kind = "note".into();
    first.scope = "personal".into();
    first.source = Some("conversation:legacy".into());
    let mut second = MemoryEntry::new(agent, "第二版事实 已经修订");
    second.supersedes = Some(first.entry_id);
    first.superseded_by = Some(second.entry_id);
    let mut forgotten = MemoryEntry::new(agent, "被遗忘的旧事实 仍可读回");
    forgotten.deleted = true;
    for entry in [&mut first, &mut second, &mut forgotten] {
        fixture.store.insert_memory_entry(entry)?;
    }

    // Before migration the legacy projection still writes the entry view.
    assert_eq!(fixture.knowledge.sync_pending(&fixture.store, agent)?, 3);
    let projected = fixture.git(&["show", &format!("HEAD:{}", entry_path(&first))])?;
    assert!(projected.contains("第一版事实"));

    // Migration copies every entry into a readable document once.
    let outcome = fixture.documents.migrate_legacy_entries(agent, fixture.branch, 64)?;
    assert_eq!((outcome.migrated, outcome.failed, outcome.remaining), (3, 0, 0));
    assert_eq!(fixture.documents.migrated_entry_count(agent)?, 3);

    for entry in [&first, &second, &forgotten] {
        let document = fixture
            .documents
            .document_of_entry(entry.entry_id)?
            .with_context(|| format!("entry {} must have a document", entry.entry_id))?;
        assert_eq!(document.path, format!("legacy/entries/{}.md", entry.entry_id));
        let read = fixture
            .documents
            .read_current(agent, &document.path)?
            .context("the migrated document must be readable")?;
        let text = String::from_utf8(read.body.clone())?;
        assert!(text.contains(&entry.content), "the original text must be preserved");
        assert!(text.contains(&format!("entry_id: {}", entry.entry_id)));
        assert!(text.contains("document_id: "));
        // The old interfaces still answer with the same bytes.
        let stored = fixture
            .store
            .memory_entry(entry.entry_id)?
            .context("the legacy entry must stay readable")?;
        assert_eq!(stored.content, entry.content);
    }

    // A second pass migrates nothing: no dual write of the same fact.
    let again = fixture.documents.migrate_legacy_entries(agent, fixture.branch, 64)?;
    assert_eq!((again.migrated, again.failed), (0, 0));
    assert!(
        fixture.store.pending_memory_git_page(agent, None, 4096)?.is_empty(),
        "a migrated entry must not be projected again"
    );

    // The supersession chain still reads back through the old interface.
    let lineage = fixture.store.memory_supersession_lineage(first.entry_id)?;
    assert_eq!(lineage.len(), 2);
    assert_eq!(lineage[0].content, "第一版事实 需要修订");

    // A failed migration keeps the old state and reports the reason.
    let failure = Fixture::open("migration-failure")?;
    let mut entry = MemoryEntry::new(failure.agent, "迁移失败也要保留原文");
    failure.store.insert_memory_entry(&entry)?;
    let _ = &mut entry;
    // An unmanaged worktree file blocks the publish: nothing may be adopted.
    failure.write_worktree("UNMANAGED.md", "外部未纳管改动\n".as_bytes())?;
    let failed = failure.documents.migrate_legacy_entries(failure.agent, failure.branch, 64)?;
    assert_eq!((failed.migrated, failed.failed), (0, 1));
    let journal = failure
        .store
        .memory_document_migration(entry.entry_id)?
        .context("the failure must be journaled")?;
    assert_eq!(journal.state, "failed");
    assert!(journal.reason.as_deref().is_some_and(|reason| !reason.is_empty()));
    let stored = failure
        .store
        .memory_entry(entry.entry_id)?
        .context("the legacy entry must stay readable after a failed migration")?;
    assert_eq!(stored.content, "迁移失败也要保留原文");
    assert!(failure.documents.document_of_entry(entry.entry_id)?.is_none());
    let documents = failure.documents.list(failure.agent, false)?;
    assert!(documents.is_empty(), "a failed migration must create no document");

    // Once the obstruction is gone, the retry completes.
    std::fs::remove_file(failure.repo().join("UNMANAGED.md"))?;
    let retried = failure.documents.migrate_legacy_entries(failure.agent, failure.branch, 64)?;
    assert_eq!((retried.migrated, retried.failed), (1, 0));
    let document = failure
        .documents
        .document_of_entry(entry.entry_id)?
        .context("the retried migration must produce a document")?;
    let read = failure
        .documents
        .read_current(failure.agent, &document.path)?
        .context("the retried document must be readable")?;
    assert!(String::from_utf8(read.body)?.contains("迁移失败也要保留原文"));

    let _ = std::fs::remove_dir_all(&fixture.root);
    let _ = std::fs::remove_dir_all(&failure.root);
    Ok(())
}

/// DOCMEM-04: Chinese retrieval, version navigation and a rebuildable index.
#[test]
fn chinese_search_and_index_rebuild_read_the_committed_tree() -> Result<()> {
    let fixture = Fixture::open("search")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    fixture.publish_change(
        "create",
        vec![
            Fixture::content("notes/deep.md", "# 深层\n\n我的深刻记忆需要中文子串检索。\n"),
            Fixture::content("notes/other.md", "# 其他\n\n无关内容\n"),
        ],
    )?;

    let hits = fixture.documents.search(fixture.agent, "深刻", 10, false)?;
    assert_eq!(hits.len(), 1, "Chinese retrieval must be a substring match");
    assert_eq!(hits[0].record.path, "notes/deep.md");
    let excerpt = String::from_utf8(hits[0].excerpt.preview.clone().into_bytes())?;
    assert!(excerpt.contains("深刻"));
    assert!(hits[0].excerpt.match_visible);

    // A revision is one document, not one row per version.
    fixture.publish_change(
        "revise",
        vec![Fixture::content(
            "notes/deep.md",
            "# 深层\n\n我的深刻记忆需要中文子串检索，并且可以修订。\n",
        )],
    )?;
    let hits = fixture.documents.search(fixture.agent, "深刻", 10, false)?;
    assert_eq!(hits.len(), 1, "a revised document must not be counted twice");
    assert_eq!(hits[0].record.revision, 2);

    // A damaged index costs a search, never a document: reading by path and
    // by stable id still works, and the rebuild restores search exactly.
    {
        let connection = rusqlite::Connection::open(fixture.root.join("ledger.db"))?;
        connection.execute("DELETE FROM memory_document_index", [])?;
    }
    assert!(fixture.documents.search(fixture.agent, "深刻", 10, false)?.is_empty());
    let by_path = fixture
        .documents
        .read_current(fixture.agent, "notes/deep.md")?
        .context("a damaged index must not cost a document")?;
    let expected_body = by_path.body.clone();
    assert!(String::from_utf8(expected_body.clone())?.contains("可以修订"));
    let by_id = fixture
        .documents
        .read_current(fixture.agent, by_path.record.document_id.to_string().as_str())?
        .context("reading by stable id must not depend on the index")?;
    assert_eq!(by_id.body, expected_body);
    assert_eq!(fixture.documents.rebuild_index()?, 3);
    let hits = fixture.documents.search(fixture.agent, "深刻", 10, false)?;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].record.revision, 2);

    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}

/// DOCMEM-03: concurrent publishers and a restart leave exactly one current
/// tree, with every receipt observable.
#[test]
fn concurrent_publishers_and_restart_keep_one_tree() -> Result<()> {
    let fixture = Fixture::open("concurrent")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    let base_revision = fixture.documents.tree_state()?.tree_revision;

    let mut threads = Vec::new();
    for index in 0..4 {
        let documents = Arc::clone(&fixture.documents);
        let agent = fixture.agent;
        let branch = fixture.branch;
        threads.push(std::thread::spawn(move || {
            let bytes = format!("并发文档 {index}\n\n并发正文 {index}\n").into_bytes();
            let operation_id = EntityId::new();
            documents
                .submit(&MemoryDocumentChangeRequest {
                    operation_id,
                    agent_id: agent,
                    branch_id: branch,
                    op: "create".to_string(),
                    changes: vec![MemoryDocumentFileChange {
                        path: format!("concurrent/{index}.md"),
                        content: Some(bytes),
                    }],
                    expected_head: None,
                    summary: format!("concurrent {index}"),
                    sources: vec!["test:concurrent".to_string()],
                })
                .and_then(|_| match documents.publish(operation_id)? {
                    MemoryDocumentPublishOutcome::Committed(receipt)
                    | MemoryDocumentPublishOutcome::Replayed(receipt) => Ok(receipt),
                    other => Err(anyhow!("{other:?}")),
                })
        }));
    }
    let mut receipts = Vec::new();
    for thread in threads {
        receipts.push(thread.join().expect("a concurrent publisher must not panic")?);
    }
    assert_eq!(receipts.len(), 4);

    let documents = fixture.documents.list(fixture.agent, false)?;
    assert_eq!(documents.len(), 5, "every concurrent document must be current exactly once");
    for index in 0..4 {
        let read = fixture
            .documents
            .read_current(fixture.agent, &format!("concurrent/{index}.md"))?
            .with_context(|| format!("concurrent document {index} must be readable"))?;
        assert_eq!(read.record.revision, 1);
        assert!(String::from_utf8(read.body)?.contains(&format!("并发正文 {index}")));
    }
    let tree = fixture.documents.tree_state()?;
    assert_eq!(
        tree.tree_revision,
        base_revision + 4,
        "each publication applies exactly one change set"
    );

    // A restart with a still-accepted intent: the durable intent publishes
    // exactly once, and no second commit appears.
    let pending = EntityId::new();
    fixture.documents.submit(&MemoryDocumentChangeRequest {
        operation_id: pending,
        agent_id: fixture.agent,
        branch_id: fixture.branch,
        op: "create".to_string(),
        changes: vec![Fixture::content("restart/after.md", "# after\n\n重启后发布\n")],
        expected_head: None,
        summary: "restart".to_string(),
        sources: Vec::new(),
    })?;
    let commits_before = fixture.commit_count()?;
    let reopened = MemoryDocumentStore::open(
        Arc::clone(&fixture.store),
        Arc::clone(&fixture.knowledge),
    )?;
    assert_eq!(reopened.tree_state()?.head_commit, fixture.documents.tree_state()?.head_commit);
    let published = reopened.publish_pending(fixture.agent)?;
    assert_eq!(published, 1);
    assert_eq!(fixture.commit_count()?, commits_before + 1);
    let intent = fixture
        .store
        .memory_document_intent(pending)?
        .context("the pending intent must stay durable")?;
    assert_eq!(intent.state, MemoryDocumentIntentState::Committed);
    let after = reopened
        .read_current(fixture.agent, "restart/after.md")?
        .context("the post-restart publication must be readable")?;
    assert!(String::from_utf8(after.body)?.contains("重启后发布"));

    // Replaying the same publication applies nothing new.
    let replayed = reopened.publish(pending)?;
    assert!(matches!(replayed, MemoryDocumentPublishOutcome::Replayed(_)));
    assert_eq!(fixture.commit_count()?, commits_before + 1);
    let tree = reopened.tree_state()?;
    assert_eq!(tree.tree_revision, base_revision + 5);

    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}

fn entry_path(entry: &MemoryEntry) -> String {
    let scope: String = entry
        .scope
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let kind: String = entry
        .kind
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    format!("knowledge/{scope}/{kind}/{}.md", entry.entry_id)
}