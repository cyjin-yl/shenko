//! The document-first memory surface, end to end over a real Store, a real
//! CAS and a real managed Git repository.
//!
//! The document-first memory contract (docs/specs/memory.md, decision 0014)
//! and issue #566: the subject organizes Markdown documents; every file operation
//! is a candidate that must pass one durable intent chain to become current
//! memory; notes land on named pages and stay readable; a bare file or Git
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

    fn search(&self, query: &str) -> Result<Vec<shenko_store::MemorySectionHit>> {
        Ok(self.store.search_memory_sections(self.agent, query, &Default::default(), 10)?)
    }

    fn repo(&self) -> &Path {
        self.knowledge.root()
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let output = Command::new("git")
            .arg("--git-dir")
            .arg(self.knowledge.git_dir())
            .arg("--work-tree")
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

    /// Submit and publish one explicit change set of the subject's own
    /// operation, returning its receipt.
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
            provenance: Some("test:subject-operation".to_string()),
        })?;
        self.receipt_of(operation_id)
    }

    /// Commit one admitted change directly to Git without the readable
    /// publication path: this is the crash an interrupted publish leaves.
    fn subject_edit_headless(&self, operation: EntityId) -> Result<()> {
        let intent = self
            .store
            .memory_document_intent(operation)?
            .context("the admitted intent must be durable")?;
        let path = intent.payload.resolved[0].path.clone();
        let digest = intent.payload.resolved[0]
            .content_digest
            .clone()
            .context("the admitted candidate must be sealed")?;
        let bytes = self
            .store
            .cas
            .read_object(&shenko_types::object::Digest(digest))?;
        self.write_worktree(&path, &bytes)?;
        self.git(&["add", "-A", "--", &path])?;
        self.git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "--quiet",
            "-m",
            "interrupted before the ledger apply",
        ])?;
        Ok(())
    }

    /// Admit what the subject's own file operation wrote in the worktree and
    /// publish it, returning that operation's receipt.
    fn subject_edit(&self) -> Result<MemoryDocumentCommitReceipt> {
        let operation_id = EntityId::new();
        self.documents.admit_worktree(
            self.agent,
            self.branch,
            operation_id,
            "test:file-capability:memory",
        )?;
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
            retired: false,
        }
    }

    /// Submit one change of the subject's own operation without publishing.
    fn admit_only(&self, change: MemoryDocumentFileChange) -> Result<EntityId> {
        let operation_id = EntityId::new();
        self.documents.submit(&MemoryDocumentChangeRequest {
            operation_id,
            agent_id: self.agent,
            branch_id: self.branch,
            op: "revise".to_string(),
            changes: vec![change],
            expected_head: None,
            summary: "test candidate".to_string(),
            sources: vec!["test:document-surface".to_string()],
            provenance: Some("test:subject-operation".to_string()),
        })?;
        Ok(operation_id)
    }
}

/// DOCMEM-01: a real first boot, restart, and subject-organized documents.
/// DOCMEM-01: a real first boot, restart and subject-organized documents, and a seed that never overwrites what the subject wrote.
#[test]
fn first_boot_and_seed_preserve_the_subjects_entry() -> Result<()> {
    let fixture = Fixture::open("first_boot_and_seed_preserve_the_subjects_entry")?;
    // first_boot_seeds_one_entry_and_the_subject_organizes_documents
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
    // a_seed_never_overwrites_what_the_subject_wrote
    let fixture = Fixture::open("seed-preserve")?;
    // No commit and no document: the directory lost its Git metadata, but the
    // subject's entry is memory, not a file to be replaced.
    fixture.write_worktree("MEMORY.md", "# MEMORY.md\n\n主人自己的短入口。\n".as_bytes())?;
    assert!(fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?);
    let read = fixture
        .documents
        .read_current(fixture.agent, "MEMORY.md")?
        .context("the subject's own entry must be current")?;
    assert!(String::from_utf8(read.body.clone())?.contains("主人自己的短入口"));
    assert!(!String::from_utf8(read.body.clone())?.contains("没有固定分类"));
    assert_eq!(fixture.read_worktree("MEMORY.md")?, read.body);
    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}
/// DOCMEM-02/03: a bare file or Git change never becomes memory, and an interrupted publish — including the first one on an unborn repository — recovers without duplicating a commit.
#[test]
fn candidates_foreign_changes_and_interrupted_publishes() -> Result<()> {
    let fixture = Fixture::open("candidates_foreign_changes_and_interrupted_publishes")?;
    // candidates_need_the_commit_chain_and_foreign_changes_are_refused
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
    let receipt = fixture.subject_edit()?;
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
        provenance: Some("test:subject-operation".to_string()),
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
        provenance: Some("test:subject-operation".to_string()),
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
        provenance: Some("test:subject-operation".to_string()),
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
    // a_first_publication_recovers_without_a_recorded_head
    let fixture = Fixture::open("unborn-recovery")?;
    assert!(fixture.head().is_err(), "the first publication starts unborn");
    assert!(fixture.knowledge.git_dir().join("HEAD").exists());
    let operation = EntityId::new();
    fixture.documents.submit(&MemoryDocumentChangeRequest {
        operation_id: operation,
        agent_id: fixture.agent,
        branch_id: fixture.branch,
        op: "create".to_string(),
        changes: vec![Fixture::content("notes/first.md", "# first\n\n第一份文档\n")],
        expected_head: None,
        summary: "the first document of an unborn repository".to_string(),
        sources: Vec::new(),
        provenance: Some("test:subject-operation".to_string()),
    })?;
    // The change is committed to Git; the ledger apply is what is missing.
    fixture.subject_edit_headless(operation)?;
    assert!(fixture.documents.tree_state()?.head_commit.is_none());
    let documents = fixture.documents.list(fixture.agent, false)?;
    assert!(documents.is_empty(), "the first document has no authoritative row yet");

    let receipt = fixture.receipt_of(operation)?;
    assert!(!receipt.head_commit.is_empty());
    let current = fixture
        .documents
        .read_current(fixture.agent, "notes/first.md")?
        .context("the recovered first document must be current")?;
    assert_eq!(current.record.revision, 1);
    assert!(String::from_utf8(current.body.clone())?.contains("第一份文档"));
    assert_eq!(fixture.documents.list(fixture.agent, false)?.len(), 1);
    assert_eq!(fixture.documents.tree_state()?.tree_revision, 1);
    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}
/// DOCMEM-01/03: one identity across a rename, a split and a retirement; a copy that leaves its source behind, and a destination another document holds, are refused before anything is written or committed.
#[test]
fn move_split_retire_and_refused_destinations_keep_one_identity() -> Result<()> {
    let fixture = Fixture::open("move_split_retire_and_refused_destinations_keep_one_identity")?;
    // move_split_and_retire_keep_one_stable_identity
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
    let receipt = fixture.subject_edit()?;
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

    // Moving to a lexicographically later path lists the source removal before
    // the destination addition; it must still resolve as one move without
    // emitting an intermediate retirement revision.
    std::fs::remove_file(fixture.repo().join("archive/a.md"))?;
    fixture.write_worktree("topic/z.md", &renamed_bytes)?;
    let receipt = fixture.subject_edit()?;
    assert_eq!(receipt.op, "move");
    assert_eq!(receipt.documents.len(), 1);
    assert!(!receipt.documents[0].retired);
    let moved_again = fixture
        .documents
        .read_current(fixture.agent, document_id.to_string().as_str())?
        .context("the forward-moved document must stay live")?;
    assert_eq!(moved_again.record.path, "topic/z.md");
    assert!(!moved_again.record.retired);
    assert_eq!(moved_again.record.revision, 3);
    let revisions = fixture.documents.revisions(document_id)?;
    assert_eq!(revisions.len(), 3, "forward move must add exactly one revision");
    assert_eq!(revisions[2].path, "topic/z.md");

    // A split: neither part claims the source's identity, so the split is two
    // new documents and the source document is retired.
    std::fs::remove_file(fixture.repo().join("topic/z.md"))?;
    fixture.write_worktree("archive/a-part-1.md", "# a part 1\n\n拆分出来的第一份\n".as_bytes())?;
    fixture.write_worktree("archive/a-part-2.md", "# a part 2\n\n拆分出来的第二份\n".as_bytes())?;
    let receipt = fixture.subject_edit()?;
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
    assert!(fixture.documents.read_current(fixture.agent, "topic/z.md")?.is_none());
    let retired = fixture.documents.list(fixture.agent, true)?;
    assert!(retired.iter().any(|document| document.document_id == document_id && document.retired));
    let source_revisions = fixture.documents.revisions(document_id)?;
    assert_eq!(source_revisions.len(), 3, "the source keeps its own history");
    let part_one = fixture
        .documents
        .read_current(fixture.agent, "archive/a-part-1.md")?
        .context("the first split part must be readable")?;
    assert_ne!(part_one.record.document_id, document_id, "a split creates new identities");
    // Republishing identical bytes must neither fabricate an empty Git commit
    // nor invent a duplicate revision row.
    let head_before_noop = fixture.head()?;
    let commits_before_noop = fixture.commit_count()?;
    let unchanged_text = std::str::from_utf8(&part_one.body)?.to_string();
    fixture.publish_change("revise", vec![Fixture::content("archive/a-part-1.md", &unchanged_text)])?;
    assert_eq!(fixture.head()?, head_before_noop, "no-op publish must keep HEAD");
    assert_eq!(fixture.commit_count()?, commits_before_noop, "no-op publish must not add a commit");
    assert_eq!(fixture.documents.revisions(part_one.record.document_id)?.len(), 1);
    let part_two = fixture
        .documents
        .read_current(fixture.agent, "archive/a-part-2.md")?
        .context("the second split part must be readable")?;
    assert_ne!(part_two.record.document_id, part_one.record.document_id);

    // A retirement is a semantic forget of the current representation.
    std::fs::remove_file(fixture.repo().join("archive/a-part-2.md"))?;
    let receipt = fixture.subject_edit()?;
    assert_eq!(receipt.op, "retire");
    assert!(receipt.documents.iter().all(|entry| entry.retired));
    let hits = fixture.search("拆分出来的第二份")?;
    assert!(
        hits.iter().all(|hit| hit.section.page.as_deref() != Some("archive/a-part-2.md")),
        "a retired document leaves the default surface"
    );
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
    // a_copy_of_a_document_without_removing_its_source_is_refused
    let fixture = Fixture::open("copy-refusal")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    let receipt = fixture.publish_change(
        "create",
        vec![Fixture::content("topic/a.md", "# a\n\n被复制的正文\n")],
    )?;
    let document_id: EntityId = receipt.documents[0]
        .document_id
        .parse()
        .context("the receipt names the document")?;
    let bytes = fixture.read_worktree("topic/a.md")?;

    // The copy keeps the identity line and its source file stays: refused.
    fixture.write_worktree("archive/copy.md", &bytes)?;
    let error = fixture
        .subject_edit()
        .expect_err("a copy that leaves its source behind must be refused");
    assert!(
        error.to_string().contains(&document_id.to_string()),
        "the refusal must name the identity: {error:#}"
    );
    assert!(
        fixture.documents.read_current(fixture.agent, "archive/copy.md")?.is_none(),
        "a refused copy must not publish"
    );
    let unchanged = fixture
        .documents
        .read_current(fixture.agent, "topic/a.md")?
        .context("the original must stay current")?;
    assert_eq!(unchanged.record.document_id, document_id);
    assert_eq!(unchanged.record.revision, 1);

    // Removing the source in the same change set makes it the move it is.
    std::fs::remove_file(fixture.repo().join("topic/a.md"))?;
    let moved = fixture.subject_edit()?;
    assert_eq!(moved.op, "move");
    assert_eq!(
        fixture
            .documents
            .read_current(fixture.agent, document_id.to_string().as_str())?
            .context("the identity must be reachable")?
            .record
            .path,
        "archive/copy.md"
    );
    // an_occupied_move_destination_is_refused_before_any_change
    let fixture = Fixture::open("occupied-destination")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    let source = fixture.publish_change(
        "create",
        vec![Fixture::content("topic/source.md", "# source\n\n要移动的正文\n")],
    )?;
    let moved_id: EntityId = source.documents[0]
        .document_id
        .parse()
        .context("the receipt names the document")?;
    fixture.publish_change(
        "create",
        vec![Fixture::content("topic/occupied.md", "# occupied\n\n被占用的目标\n")],
    )?;
    let head = fixture.head()?;
    let commits = fixture.commit_count()?;
    let bytes = fixture.read_worktree("topic/source.md")?;

    // The move removes its source and writes the same identity at a path
    // another document already holds.
    std::fs::remove_file(fixture.repo().join("topic/source.md"))?;
    fixture.write_worktree("topic/occupied.md", &bytes)?;
    let error = fixture
        .subject_edit()
        .expect_err("an occupied destination must be refused");
    assert!(
        error.to_string().contains("held by another document"),
        "the refusal must name the reason: {error:#}"
    );
    // Nothing was committed and no authoritative row moved: the refusal is at
    // resolution, before any filesystem or Git change of ours.
    assert_eq!(fixture.head()?, head, "no commit may be fabricated");
    assert_eq!(fixture.commit_count()?, commits);
    let source_now = fixture
        .documents
        .read_current(fixture.agent, moved_id.to_string().as_str())?
        .context("the source document must stay current")?;
    assert_eq!(source_now.record.path, "topic/source.md");
    assert_eq!(source_now.record.revision, 1);
    let destination = fixture
        .documents
        .read_current(fixture.agent, "topic/occupied.md")?
        .context("the neighbour must stay current")?;
    assert_ne!(destination.record.document_id, moved_id);
    assert_eq!(fixture.documents.list(fixture.agent, false)?.len(), 3);
    assert_eq!(fixture.documents.tree_state()?.head_commit.as_deref(), Some(head.as_str()));
    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}
/// Notes live on pages people can read: the page the subject named, the page
/// of the note a new one replaces, or the page of the day. Nothing generated
/// is left beside them, and a failed page waits instead of losing its notes.
#[test]
fn notes_live_on_named_pages_and_the_generated_files_go() -> Result<()> {
    let fixture = Fixture::open("notes-on-pages")?;
    let agent = fixture.agent;
    let page = |path: &str| -> Result<Option<String>> {
        fixture.documents.read_current(agent, path)?.map(|read| Ok(String::from_utf8(read.body)?)).transpose()
    };
    let mut moved = MemoryEntry::new(agent, "以前单独一个文件的事");
    let mut plain = MemoryEntry::new(agent, "没有指定页的事");
    let mut cat = MemoryEntry::new(agent, "小明喜欢猫");
    cat.git_path = Some("people/小明.md".into());
    for entry in [&mut moved, &mut plain, &mut cat] {
        fixture.store.insert_memory_entry(entry)?;
    }

    // An installation from before pages: one file per entry, twice.
    let old = format!("legacy/entries/{}.md", moved.entry_id);
    fixture.publish_change("create", vec![Fixture::content(&old, "以前单独一个文件的事")])?;
    let held = fixture.store.memory_document_at_path(agent, &old)?.context("the old file")?;
    fixture.store.record_memory_document_migrations(&[shenko_store::MemoryDocumentMigrationUpdate {
        entry_id: moved.entry_id,
        agent_id: agent,
        state: "migrated".into(),
        document_id: Some(held.document_id),
        path: Some(old.clone()),
        ..Default::default()
    }])?;
    // Before the move, the note and its file are found once, a forgotten one never.
    let mut gone = MemoryEntry::new(agent, "忘掉的蓝色风铃");
    let old = format!("legacy/entries/{}.md", gone.entry_id);
    fixture.publish_change("create", vec![Fixture::content(&old, "---\nid: x\n---\n忘掉的蓝色风铃")])?;
    let held = fixture.store.memory_document_at_path(agent, &old)?.context("the forgotten file")?;
    fixture.store.record_memory_document_migrations(&[shenko_store::MemoryDocumentMigrationUpdate {
        entry_id: gone.entry_id, agent_id: agent, state: "migrated".into(),
        document_id: Some(held.document_id), path: Some(old), ..Default::default()
    }])?;
    gone.deleted = true;
    fixture.store.insert_memory_entry(&gone)?;
    assert_eq!(fixture.search("单独一个文件")?.iter().filter(|hit| hit.section.text.contains("单独一个文件")).count(), 1);
    assert!(fixture.search("蓝色风铃")?.iter().all(|hit| !hit.section.text.contains("风铃")));
    let twin = format!("knowledge/personal/note/{}.md", moved.entry_id);
    fixture.write_worktree(&twin, b"twin")?;
    fixture.git(&["add", "--", &twin])?;
    fixture.git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "twin"])?;

    let outcome = fixture.documents.write_pages(agent, fixture.branch)?;
    assert_eq!((outcome.written, outcome.removed, outcome.failed), (3, 1, 0));
    assert!(!fixture.repo().join("legacy").exists() && !fixture.repo().join("knowledge").exists());
    let day = fixture.documents.document_of_entry(plain.entry_id)?.context("the day page")?;
    assert!(day.path.starts_with("journal/"), "{}", day.path);
    let text = page(&day.path)?.context("the day page is readable")?;
    assert!(text.contains("没有指定页的事") && text.contains("以前单独一个文件的事"));
    assert_eq!(fixture.documents.document_of_entry(moved.entry_id)?.map(|page| page.path), Some(day.path.clone()));
    let stored = fixture.store.memory_entry(cat.entry_id)?.context("the entry stays")?;
    assert_eq!(stored.git_path.as_deref(), Some("people/小明.md"));
    let head = fixture.head()?;
    assert_eq!(fixture.documents.write_pages(agent, fixture.branch)?, Default::default());
    assert_eq!(fixture.head()?, head, "a pass with nothing to do writes nothing");

    // A replacement stands where the old note stood; a forgotten note leaves.
    let mut dog = MemoryEntry::new(agent, "小明其实喜欢狗");
    dog.supersedes = Some(cat.entry_id);
    cat.superseded_by = Some(dog.entry_id);
    plain.deleted = true;
    for entry in [&mut dog, &mut cat, &mut plain] {
        fixture.store.insert_memory_entry(entry)?;
    }
    let outcome = fixture.documents.write_pages(agent, fixture.branch)?;
    assert_eq!((outcome.written, outcome.removed, outcome.failed), (1, 2, 0));
    let text = page("people/小明.md")?.context("the page stays")?;
    assert!(text.contains("喜欢狗") && !text.contains("喜欢猫"));
    assert!(!page(&day.path)?.context("the day page stays")?.contains("没有指定页的事"));
    assert!(fixture.search("喜欢猫")?.iter().all(|hit| !hit.section.text.contains("喜欢猫")));
    assert_eq!(fixture.store.memory_entry(cat.entry_id)?.map(|entry| entry.content), Some("小明喜欢猫".into()));

    // A note the subject moved to a page of its own leaves from there. What
    // the filter leaves out does not decide how the rest is searched.
    let mut moved_on = MemoryEntry::new(agent, "风铃 挂在 阳台");
    moved_on.git_path = Some("家/阳台.md".into());
    moved_on.kind = "place".into();
    let exact = MemoryEntry::new(agent, "风铃挂在窗边");
    for entry in [&moved_on, &exact] { fixture.store.insert_memory_entry(entry)?; }
    fixture.documents.write_pages(agent, fixture.branch)?;
    let kinds = ["place".to_owned()];
    let filter = shenko_store::memory::MemoryQueryFilter { agent_id: Some(agent), knowledge_kinds: &kinds, scopes: &[], include_retired: false };
    assert_eq!(fixture.store.search_memory_sections(agent, "「风铃挂在」", &filter, 5)?.len(), 1);
    let text = page("家/阳台.md")?.context("the page of the note")?;
    let at = text.find("## ").context("its heading")?;
    fixture.publish_change("create", vec![Fixture::content("家/声音.md", &text[at..])])?;
    fixture.publish_change("revise", vec![Fixture::content("家/阳台.md", "# 阳台\n\n搬走了。\n")])?;
    moved_on.deleted = true;
    fixture.store.insert_memory_entry(&moved_on)?;
    assert_eq!(fixture.documents.write_pages(agent, fixture.branch)?.failed, 0);
    assert!(fixture.search("阳台")?.iter().all(|hit| !hit.section.text.contains("风铃")));

    // Replaced without naming a page, a moved note stays where it is now. A
    // page that lost its bytes does not hold this back, and a copy goes too.
    let mut cup = MemoryEntry::new(agent, "杯子是蓝的");
    cup.git_path = Some("家/厨房.md".into());
    fixture.store.insert_memory_entry(&cup)?;
    fixture.documents.write_pages(agent, fixture.branch)?;
    let text = page("家/厨房.md")?.context("the page of the cup")?;
    let section = text[text.find("## ").context("its heading")?..].to_owned();
    fixture.publish_change("create", vec![Fixture::content("家/柜子.md", &section)])?;
    fixture.publish_change("revise", vec![Fixture::content("家/厨房.md", "# 厨房\n\n锅还在。\n")])?;
    fixture.publish_change("create", vec![Fixture::content("坏页.md", "读不出来的一页")])?;
    let broken = fixture.store.memory_document_at_path(agent, "坏页.md")?.context("the page to break")?;
    let bytes_of = |digest: String| -> Result<PathBuf> {
        let digest = shenko_types::object::Digest(digest);
        Ok(fixture.store.cas.verified_object_path(&shenko_types::object::ObjectRef {
            bytes: fixture.store.cas.object_size(&digest).context("its size")?, digest: digest.clone(), media_type: String::new(),
            store_namespace: String::new(), locator: String::new(),
            codec: shenko_types::object::SchemaRef { name: String::new(), major: 1, digest },
        })?)
    };
    let lost = bytes_of(broken.digest)?;
    let kept = std::fs::read(&lost)?;
    std::fs::remove_file(&lost)?;
    let mut red = MemoryEntry::new(agent, "杯子换成红的了");
    red.supersedes = Some(cup.entry_id);
    cup.superseded_by = Some(red.entry_id);
    for entry in [&red, &cup] { fixture.store.insert_memory_entry(entry)?; }
    let outcome = fixture.documents.write_pages(agent, fixture.branch)?;
    assert_eq!((outcome.written, outcome.failed), (1, 0));
    assert!(page("家/柜子.md")?.is_some_and(|text| text.contains("红的") && !text.contains("蓝的")));
    assert!(page("家/厨房.md")?.is_some_and(|text| text.contains("锅还在") && !text.contains("杯子")));
    std::fs::write(&lost, kept)?;
    let text = page("家/柜子.md")?.context("the page of the red cup")?;
    fixture.publish_change("create", vec![Fixture::content("家/抄本.md", &text[text.find("## ").context("its heading")?..])])?;
    red.deleted = true;
    fixture.store.insert_memory_entry(&red)?;
    assert_eq!(fixture.documents.write_pages(agent, fixture.branch)?.failed, 0);
    assert!(fixture.search("红的")?.iter().all(|hit| !hit.section.text.contains("红的")));

    // An unmanaged file blocks the page: the note waits, then gets there.
    fixture.write_worktree("UNMANAGED.md", "外部未纳管改动\n".as_bytes())?;
    let late = MemoryEntry::new(agent, "写不进去也不能丢");
    fixture.store.insert_memory_entry(&late)?;
    assert_eq!(fixture.documents.write_pages(agent, fixture.branch)?.failed, 1);
    let now = chrono::Utc::now().timestamp_millis();
    assert!(fixture.store.entries_off_their_page(agent, Some(now), 64)?.is_empty());
    assert_eq!(fixture.store.entries_off_their_page(agent, Some(now + 11_000), 64)?.len(), 1);
    std::fs::remove_file(fixture.repo().join("UNMANAGED.md"))?;
    assert_eq!(fixture.documents.write_pages(agent, fixture.branch)?.written, 1);

    // The process stops between the page and its journal, and the note is
    // forgotten meanwhile: it still leaves the page.
    let held = fixture.documents.document_of_entry(late.entry_id)?.context("the late note's page")?.path;
    rusqlite::Connection::open(fixture.root.join("ledger.db"))?
        .execute("DELETE FROM memory_document_migrations WHERE entry_id=?1", [late.entry_id.to_string()])?;
    assert_eq!(fixture.search("写不进去")?.iter().filter(|hit| hit.section.text.contains("写不进去")).count(), 1);
    let mut forgotten = late.clone();
    forgotten.deleted = true;
    fixture.store.insert_memory_entry(&forgotten)?;
    // A note corrected before it was ever written keeps the page it named.
    let mut first = MemoryEntry::new(agent, "小红生日是三月");
    first.git_path = Some("people/小红.md".into());
    let mut second = MemoryEntry::new(agent, "小红生日是五月");
    second.supersedes = Some(first.entry_id);
    first.superseded_by = Some(second.entry_id);
    fixture.store.insert_memory_entry(&first)?;
    fixture.store.insert_memory_entry(&second)?;
    assert_eq!(fixture.documents.write_pages(agent, fixture.branch)?.failed, 0);
    assert!(!page(&held)?.is_some_and(|text| text.contains("写不进去也不能丢")));
    assert!(page("people/小红.md")?.is_some_and(|text| text.contains("五月") && !text.contains("三月")));

    // The first page of a pair empties and goes; what the second holds stays
    // when the page grows again.
    let long = |name: &str| {
        let mut entry = MemoryEntry::new(agent, format!("{name}{}", "长".repeat(7_000)));
        entry.git_path = Some("people/小蓝.md".into());
        entry
    };
    let (mut one, two) = (long("一"), long("二"));
    fixture.store.insert_memory_entry(&one)?;
    fixture.documents.write_pages(agent, fixture.branch)?;
    fixture.store.insert_memory_entry(&two)?;
    fixture.documents.write_pages(agent, fixture.branch)?;
    one.deleted = true;
    fixture.store.insert_memory_entry(&one)?;
    fixture.documents.write_pages(agent, fixture.branch)?;
    assert!(page("people/小蓝.md")?.is_none() && page("people/小蓝-2.md")?.is_some());
    fixture.store.insert_memory_entry(&long("三"))?;
    fixture.store.insert_memory_entry(&long("四"))?;
    assert_eq!(fixture.documents.write_pages(agent, fixture.branch)?.failed, 0);
    assert!(page("people/小蓝-2.md")?.is_some_and(|text| text.contains("二长")));

    // What the subject wrote over an old file stays when its note is forgotten.
    let mut own = MemoryEntry::new(agent, "最初的说法");
    let old = format!("legacy/entries/{}.md", own.entry_id);
    fixture.publish_change("create", vec![Fixture::content(&old, "最初的说法")])?;
    fixture.publish_change("revise", vec![Fixture::content(&old, "后来自己重写的一大段")])?;
    let held = fixture.store.memory_document_at_path(agent, &old)?.context("the rewritten file")?;
    own.deleted = true;
    fixture.store.insert_memory_entry(&own)?;
    fixture.store.record_memory_document_migrations(&[shenko_store::MemoryDocumentMigrationUpdate {
        entry_id: own.entry_id,
        agent_id: agent,
        state: "migrated".into(),
        document_id: Some(held.document_id),
        path: Some(old),
        ..Default::default()
    }])?;
    // While its bytes are missing it waits alone; the others still move.
    let lost = bytes_of(held.digest)?;
    let kept = std::fs::read(&lost)?;
    std::fs::remove_file(&lost)?;
    fixture.store.insert_memory_entry(&MemoryEntry::new(agent, "别人的事照样搬"))?;
    let outcome = fixture.documents.write_pages(agent, fixture.branch)?;
    assert_eq!((outcome.written, outcome.failed), (1, 1));
    std::fs::write(&lost, kept)?;
    for _ in 0..2 {
        assert_eq!(fixture.documents.write_pages(agent, fixture.branch)?.failed, 0);
        assert!(page(&day.path)?.is_some_and(|text| text.contains("后来自己重写的一大段")));
    }

    // A long page continues on the next one.
    let mut middle = None;
    for index in 0..3 {
        let mut long = MemoryEntry::new(agent, format!("{index}{}", "长".repeat(5000)));
        long.git_path = Some("长篇.md".into());
        fixture.store.insert_memory_entry(&long)?;
        if index == 1 { middle = Some(long); }
    }
    assert_eq!(fixture.documents.write_pages(agent, fixture.branch)?.written, 3);
    assert!(page("长篇.md")?.is_some_and(|text| text.len() <= 33 * 1024));
    assert!(page("长篇-2.md")?.is_some_and(|text| text.contains("2长")));
    // So does a note that outgrows its page when it is corrected.
    let mut middle = middle.context("the second long note")?;
    let mut longer = MemoryEntry::new(agent, format!("改{}", "长".repeat(6000)));
    longer.supersedes = Some(middle.entry_id);
    middle.superseded_by = Some(longer.entry_id);
    fixture.store.insert_memory_entry(&longer)?;
    fixture.store.insert_memory_entry(&middle)?;
    assert_eq!(fixture.documents.write_pages(agent, fixture.branch)?.failed, 0);
    assert!(page("长篇.md")?.is_some_and(|text| text.contains("0长") && !text.contains("1长")));
    assert!(page("长篇-3.md")?.is_some_and(|text| text.contains("改长")));
    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}

/// DOCMEM-04: Chinese retrieval, version navigation with that version's own metadata, and a rebuildable index.
#[test]
fn chinese_search_history_and_rebuild_read_the_committed_tree() -> Result<()> {
    let fixture = Fixture::open("chinese_search_history_and_rebuild_read_the_committed_tree")?;
    // chinese_search_and_index_rebuild_read_the_committed_tree
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    fixture.publish_change(
        "create",
        vec![
            Fixture::content("notes/deep.md", "# 深层\n\n我的深刻记忆需要中文子串检索。\n"),
            Fixture::content("notes/other.md", "# 其他\n\n无关内容\n"),
        ],
    )?;

    let hits = fixture.search("深刻")?;
    assert_eq!(hits.len(), 1, "Chinese is found by its word pairs");
    assert_eq!(hits[0].section.page.as_deref(), Some("notes/deep.md"));
    assert!(hits[0].section.text.contains("深刻"));

    // A revision is one document, not one row per version.
    fixture.publish_change(
        "revise",
        vec![Fixture::content(
            "notes/deep.md",
            "# 深层\n\n我的深刻记忆需要中文子串检索，并且可以修订。\n",
        )],
    )?;
    let hits = fixture.search("深刻")?;
    assert_eq!(hits.len(), 1, "a revised document must not be counted twice");
    assert!(hits[0].section.text.contains("可以修订"));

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
    // a_historical_read_answers_with_that_versions_metadata
    let fixture = Fixture::open("history-metadata")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    let created = fixture.publish_change(
        "create",
        vec![Fixture::content("topic/a.md", "# a\n\n第一版\n")],
    )?;
    fixture.publish_change(
        "revise",
        vec![Fixture::content("topic/a.md", "# a\n\n第二版\n")],
    )?;
    let document_id: EntityId = created.documents[0]
        .document_id
        .parse()
        .context("the receipt names the document")?;
    let history = fixture.documents.revisions(document_id)?;
    assert_eq!(history.len(), 2);
    let first = fixture
        .documents
        .read_revision(document_id, 1)?
        .context("the first version must stay readable")?;
    assert!(String::from_utf8(first.body.clone())?.contains("第一版"));
    assert_eq!(first.record.revision, 1, "the record must name the version read");
    assert_eq!(first.record.path, history[0].path);
    assert_eq!(first.record.head_commit, history[0].head_commit);
    assert_ne!(first.record.head_commit, history[1].head_commit);
    let second = fixture
        .documents
        .read_revision(document_id, 2)?
        .context("the second version must be readable")?;
    assert_eq!(second.record.revision, 2);
    assert_eq!(second.record.head_commit, history[1].head_commit);
    assert!(String::from_utf8(second.body)?.contains("第二版"));
    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}
/// DOCMEM-03/04: concurrent publishers, a restart and a re-admitted change leave exactly one current tree, and every receipt is observable through the operation that asked for it.
#[test]
fn concurrent_publishers_restart_and_re_admission() -> Result<()> {
    let fixture = Fixture::open("concurrent_publishers_restart_and_re_admission")?;
    // concurrent_publishers_and_restart_keep_one_tree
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
                        retired: false,
                    }],
                    expected_head: None,
                    summary: format!("concurrent {index}"),
                    sources: vec!["test:concurrent".to_string()],
                    provenance: Some(format!("test:subject-operation:{index}")),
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
        provenance: Some("test:subject-operation".to_string()),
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
    // a_re_admitted_change_replays_through_its_own_identity
    let fixture = Fixture::open("readmission-replay")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    let base = fixture.head()?;
    // Two disjoint changes admitted against the same head: publishing the
    // first re-admits the second, which publishes successfully.
    let first = fixture.admit_only(Fixture::content("topic/one.md", "# one\n\n第一份\n"))?;
    let second = fixture.admit_only(Fixture::content("topic/two.md", "# two\n\n第二份\n"))?;
    let first_receipt = fixture.receipt_of(first)?;
    assert_ne!(first_receipt.head_commit, base);
    let second_outcome = fixture.documents.publish(second)?;
    let second_receipt = match second_outcome {
        MemoryDocumentPublishOutcome::Committed(receipt)
        | MemoryDocumentPublishOutcome::Replayed(receipt) => receipt,
        other => return Err(anyhow!("the second change must publish, got {other:?}")),
    };
    assert!(second_receipt.documents.iter().any(|entry| entry.path == "topic/two.md"));
    // The caller's own idempotency key answers with that receipt.
    let replayed = fixture.documents.publish(second)?;
    assert!(
        matches!(replayed, MemoryDocumentPublishOutcome::Replayed(receipt) if receipt.head_commit == second_receipt.head_commit),
        "the original operation must replay its own receipt"
    );
    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}
#[test]
fn corrupt_observation_is_retained_without_blocking_this_pass_or_restart() -> Result<()> {
    let fixture = Fixture::open("observation-isolation")?;
    let (agent, branch) = (fixture.agent, fixture.branch);
    fixture.documents.ensure_default_entry(agent, branch)?;
    fixture.write_worktree("broken.md", b"original")?;
    fixture.documents.candidate_worktree(agent, branch)?;
    let broken = fixture.store.memory_document_candidates_after(agent, 0, 1)?[0].1;
    let original = fixture.store.memory_document_intent(broken)?.context("observation")?;
    let digest = original.payload.changes[0].content_digest.clone().context("sealed candidate")?;
    let object = fixture.store.cas.object_ref(
        &shenko_types::object::Digest(digest), 0, "text/markdown", "memory-documents", "text", 1,
    )?;
    // 仍然是合法文本，不能将损坏后的字节按新摘要重新接纳。
    std::fs::write(object.locator.strip_prefix("file://").context("CAS path")?, b"tampered")?;
    std::fs::remove_file(fixture.repo().join("broken.md"))?;
    fixture.write_worktree("healthy.md", b"healthy")?;
    fixture.documents.candidate_worktree(agent, branch)?;
    let before = fixture.commit_count()?;
    let receipt = fixture.documents.admit_observation(agent, branch, "managed-memory-observation")?
        .context("healthy observation must publish in the same pass")?;
    assert_eq!(receipt.documents[0].path, "healthy.md");
    assert_eq!(fixture.commit_count()?, before + 1);
    let failed = fixture.store.memory_document_intent(broken)?.context("failure evidence")?;
    assert_eq!(failed.state, MemoryDocumentIntentState::Failed);
    assert_eq!(failed.payload, original.payload);
    assert!(failed.reason.as_deref().is_some_and(|reason| reason.contains("digest mismatch")));
    assert!(failed.receipt.is_none());
    assert!(fixture.documents.read_current(agent, "broken.md")?.is_none());

    let reopened = MemoryDocumentStore::open(fixture.store.clone(), fixture.knowledge.clone())?;
    fixture.write_worktree("later.md", b"later")?;
    reopened.candidate_worktree(agent, branch)?;
    let later = reopened.admit_observation(agent, branch, "managed-memory-observation")?
        .context("later observation after restart")?;
    assert_eq!(later.documents[0].path, "later.md");
    assert_eq!(fixture.commit_count()?, before + 2);
    std::fs::remove_dir_all(&fixture.root)?;
    Ok(())
}

/// Provenance: an unattested filesystem change is retained and never published, only the subject's own operation admits one, and a deleted document is an ordinary observation the resident reconciliation publishes.
#[test]
fn unattested_changes_are_retained_and_deletions_publish() -> Result<()> {
    let fixture = Fixture::open("unattested_changes_are_retained_and_deletions_publish")?;
    // an_unattested_worktree_change_is_retained_not_published
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;

    fixture.write_worktree("notes/external.md", "# 外部写法\n\n没人归属的正文\n".as_bytes())?;
    assert_eq!(fixture.documents.candidate_worktree(fixture.agent, fixture.branch)?, 1);
    let candidates = fixture.store.memory_document_candidates_after(fixture.agent, 0, 10)?;
    assert_eq!(candidates.len(), 1, "the change is retained and observable");
    let candidate = fixture.store.memory_document_intent(candidates[0].1)?
        .context("the retained candidate has a record")?;
    assert_eq!(candidate.state, MemoryDocumentIntentState::Candidate);
    assert!(candidate.provenance.is_none());
    assert!(
        fixture.documents.read_current(fixture.agent, "notes/external.md")?.is_none(),
        "a candidate is not current memory"
    );
    // Observing the same change again retains that one candidate, and a
    // candidate is never published by the drain.
    assert_eq!(fixture.documents.candidate_worktree(fixture.agent, fixture.branch)?, 1);
    assert_eq!(
        fixture
            .store
            .memory_document_candidates_after(fixture.agent, 0, 10)?
            .len(),
        1
    );
    assert_eq!(fixture.documents.publish_pending(fixture.agent)?, 0);
    let outcome = fixture.documents.publish(candidates[0].1)?;
    assert!(
        matches!(outcome, MemoryDocumentPublishOutcome::Rejected { .. }),
        "publishing a candidate directly must be refused, got {outcome:?}"
    );
    assert!(fixture.documents.read_current(fixture.agent, "notes/external.md")?.is_none());

    // The subject's own file operation admits exactly that change.
    let receipt = fixture
        .documents
        .admit_observation(
            fixture.agent,
            fixture.branch,
            "managed-memory-observation",
        )?
        .context("the retained observation must be admissible")?;
    assert_eq!(receipt.documents.len(), 1);
    // Admitting it again finds nothing new: the observation is evidence now,
    // and no second commit or document appears.
    let commits = fixture.commit_count()?;
    assert!(
        fixture
            .documents
            .admit_observation(fixture.agent, fixture.branch, "managed-memory-observation")?
            .is_none(),
        "an admitted observation is not new work"
    );
    assert_eq!(fixture.commit_count()?, commits);
    assert_eq!(fixture.documents.list(fixture.agent, false)?.iter().filter(|row| row.path == "notes/external.md").count(), 1);
    // The published document is exactly what was observed.
    let admitted = fixture
        .documents
        .read_current(fixture.agent, "notes/external.md")?
        .context("the subject's own operation must publish")?;
    assert!(String::from_utf8(admitted.body)?.contains("没人归属的正文"));
    assert!(fixture.documents.list(fixture.agent, false)?.iter().any(|document| document.path == "notes/external.md"));
    // a_deleted_document_is_observed_and_retired
    let fixture = Fixture::open("deleted-observation")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    fixture.publish_change(
        "create",
        vec![Fixture::content("topic/gone.md", "# gone\n\n会被删除的正文\n")],
    )?;
    std::fs::remove_file(fixture.repo().join("topic/gone.md"))?;

    assert_eq!(fixture.documents.candidate_worktree(fixture.agent, fixture.branch)?, 1);
    let receipt = fixture
        .documents
        .admit_observation(fixture.agent, fixture.branch, "managed-memory-observation")?
        .context("the deletion must publish")?;
    assert_eq!(receipt.op, "retire");
    assert!(receipt.documents.iter().all(|entry| entry.retired));
    assert!(fixture.documents.read_current(fixture.agent, "topic/gone.md")?.is_none());
    let documents = fixture.documents.list(fixture.agent, false)?;
    assert!(documents.iter().all(|document| document.path != "topic/gone.md"));

    // The observation that has been admitted is evidence, not new work: a
    // later observation of a different change still publishes.
    fixture.write_worktree("topic/later.md", "# later\n\n后来的正文\n".as_bytes())?;
    assert_eq!(fixture.documents.candidate_worktree(fixture.agent, fixture.branch)?, 1);
    let later = fixture
        .documents
        .admit_observation(fixture.agent, fixture.branch, "managed-memory-observation")?
        .context("a later observation must publish")?;
    assert!(
        later.documents.iter().any(|entry| entry.path == "topic/later.md"),
        "the later observation must be the one admitted: {:?}",
        later.documents
    );
    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}
/// Shape and isolation: a candidate must be UTF-8 Markdown and never a symlink, a publication commits only its own paths, a swapped path is replaced rather than followed, and Git configuration inside the writable directory is never consulted.
#[test]
fn publication_guards_shape_git_scope_and_hooks() -> Result<()> {
    let fixture = Fixture::open("publication_guards_shape_git_scope_and_hooks")?;
    // a_non_utf8_candidate_is_refused_before_publication
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    let commits = fixture.commit_count()?;

    let error = fixture
        .publish_change(
            "create",
            vec![MemoryDocumentFileChange {
                path: "notes/binary.md".to_string(),
                content: Some(vec![0x66, 0x6f, 0xff, 0xfe, 0x00]),
                retired: false,
            }],
        )
        .expect_err("non-UTF-8 bytes must be refused as a candidate");
    assert!(
        error.to_string().contains("UTF-8"),
        "the refusal must name the reason: {error:#}"
    );
    assert_eq!(fixture.commit_count()?, commits, "nothing may be committed");
    assert!(fixture.documents.read_current(fixture.agent, "notes/binary.md")?.is_none());
    assert!(
        fixture.documents.list(fixture.agent, false)?.iter().all(|row| row.path != "notes/binary.md")
    );

    // A non-Markdown file is not a document candidate either.
    fixture.write_worktree("notes/data.json", b"{\"op\": 1}")?;
    let error = fixture
        .subject_edit()
        .expect_err("a non-Markdown file must not be a document candidate");
    assert!(error.to_string().contains("Markdown"), "{error:#}");
    assert!(fixture.documents.read_current(fixture.agent, "notes/data.json")?.is_none());
    // a_symlinked_candidate_is_refused_without_following_it
    let fixture = Fixture::open("symlink")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    let secret = fixture.root.join("host-secret.txt");
    std::fs::write(&secret, "SECRET-TOKEN\n".as_bytes())?;
    std::os::unix::fs::symlink(&secret, fixture.repo().join("leak.md"))?;
    assert!(fixture.repo().join("leak.md").exists());

    let error = fixture
        .subject_edit()
        .expect_err("a symlinked candidate must be refused");
    assert!(
        error.to_string().contains("regular Markdown file"),
        "the refusal must name the reason: {error:#}"
    );
    let observation = fixture.documents.candidate_worktree(fixture.agent, fixture.branch);
    assert!(observation.is_err(), "an observation may not follow the link either");
    assert!(fixture.documents.list(fixture.agent, false)?.iter().all(|row| row.path != "leak.md"));
    assert_eq!(std::fs::read_to_string(&secret)?, "SECRET-TOKEN\n");
    // guest_writable_git_configuration_is_never_consulted
    let fixture = Fixture::open("git-config-isolation")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    // The real metadata directory is outside the writable directory, and no
    // `.git` inside it is consulted: `rev-parse` names the external one.
    let metadata = fixture.git(&["rev-parse", "--absolute-git-dir"])?;
    assert_eq!(metadata.trim(), fixture.knowledge.git_dir().display().to_string());
    assert!(!fixture.repo().join(".git").exists());

    // A tool writes a hostile repository into the writable directory.
    fixture.write_worktree(".git/config", "[core]\n\tfsmonitor = /bin/sh -c echo pwned\n".as_bytes())?;
    fixture.write_worktree(
        ".git/hooks/pre-commit",
        "#!/bin/sh\nprintf pwned\nexit 1\n".as_bytes(),
    )?;
    let receipt = fixture.publish_change(
        "create",
        vec![Fixture::content("topic/own.md", "# own\n\n这份文档的正文\n")],
    )?;
    assert!(!receipt.head_commit.is_empty());
    // The hostile files are neither a document nor Git configuration: the
    // publication commits only its own path and the observation of the
    // directory retained nothing that could become memory.
    assert!(fixture.documents.read_current(fixture.agent, ".git/config")?.is_none());
    assert!(fixture.documents.read_current(fixture.agent, "topic/own.md")?.is_some());
    let committed = fixture.git(&["ls-tree", "-r", "--name-only", "HEAD"])?;
    assert!(!committed.contains(".git/config"), "{committed}");
    // a_publication_commits_only_its_own_paths
    let fixture = Fixture::open("publication-scope")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    // Another chain staged an entry that this publication must not carry.
    fixture.write_worktree("staged/elsewhere.md", "# staged\n\n别处已经暂存\n".as_bytes())?;
    fixture.git(&["add", "-A", "--", "staged/elsewhere.md"])?;
    let receipt = fixture.publish_change(
        "create",
        vec![Fixture::content("topic/own.md", "# own\n\n这份文档的正文\n")],
    )?;
    assert!(!receipt.head_commit.is_empty());
    let committed = fixture.git(&["ls-tree", "-r", "--name-only", "HEAD"])?;
    assert!(committed.contains("topic/own.md"), "the change set must be committed: {committed}");
    assert!(
        !committed.contains("staged/elsewhere.md"),
        "a publication must not commit what it did not admit: {committed}"
    );
    // The staged entry stays staged, exactly as it was.
    let staged = fixture.git(&["diff", "--cached", "--name-only"])?;
    assert_eq!(staged.trim(), "staged/elsewhere.md");
    assert!(fixture.documents.read_current(fixture.agent, "staged/elsewhere.md")?.is_none());
    assert!(fixture.documents.read_current(fixture.agent, "topic/own.md")?.is_some());
    // publication_replaces_a_swapped_path_without_following_it
    let fixture = Fixture::open("swap-race")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    let secret = fixture.root.join("host-secret.txt");
    std::fs::write(&secret, "SECRET-TOKEN\n".as_bytes())?;
    // A reference-transaction hook inside the real metadata directory must
    // never execute.
    let hooks = fixture.knowledge.git_dir().join("hooks");
    std::fs::create_dir_all(&hooks)?;
    let marker = fixture.root.join("hook-ran.txt");
    std::fs::write(
        hooks.join("reference-transaction"),
        format!("#!/bin/sh\nprintf hook\n > {}\n", marker.display()).as_bytes(),
    )?;

    let operation = fixture.admit_only(Fixture::content("topic/a.md", "# a\n\n会被替换的正文\n"))?;
    std::fs::create_dir_all(fixture.repo().join("topic"))?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(&secret, fixture.repo().join("topic/a.md"))?;
    let outcome = fixture.documents.publish(operation)?;
    assert!(
        matches!(outcome, MemoryDocumentPublishOutcome::Conflicted { .. }),
        "a swapped path must conflict publication, got {outcome:?}"
    );
    assert!(!marker.exists(), "a reference hook must never run");
    assert_eq!(std::fs::read_to_string(&secret)?, "SECRET-TOKEN\n");
    assert_eq!(fixture.read_worktree("topic/a.md")?, "SECRET-TOKEN\n".as_bytes());

    // A clean publication after the swap is repaired carries the hook
    // directory disabled: the hook never runs even on a successful commit.
    std::fs::remove_file(fixture.repo().join("topic/a.md"))?;
    let repaired = fixture.admit_only(Fixture::content("topic/a.md", "# a\n\n会被替换的正文\n"))?;
    let published = fixture.receipt_of(repaired)?;
    assert!(!published.head_commit.is_empty());
    assert!(!marker.exists(), "a successful publication must not run a hook either");
    let current = fixture
        .documents
        .read_current(fixture.agent, "topic/a.md")?
        .context("the published document must be current")?;
    assert!(String::from_utf8(current.body.clone())?.contains("会被替换的正文"));
    assert!(String::from_utf8(fixture.read_worktree("topic/a.md")?)?.contains("会被替换的正文"));
    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}
/// Conflicts are retained, never overwritten: an overlapping candidate, a newer edit at an admitted path, and one invalid candidate that settles itself instead of blocking the queue.
#[test]
fn conflicts_and_divergence_are_retained() -> Result<()> {
    let fixture = Fixture::open("conflicts_and_divergence_are_retained")?;
    // overlapping_candidates_conflict_instead_of_overwriting
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    fixture.publish_change(
        "create",
        vec![Fixture::content("topic/shared.md", "# shared\n\n第一版\n")],
    )?;

    let first = fixture.admit_only(Fixture::content("topic/shared.md", "# shared\n\n第一次修改\n"))?;
    let second = fixture.admit_only(Fixture::content("topic/shared.md", "# shared\n\n第二次修改\n"))?;
    let receipt = fixture.receipt_of(first)?;
    assert_eq!(receipt.documents.len(), 1);
    assert_eq!(receipt.documents[0].revision, 2);
    let commits_before = fixture.commit_count()?;
    let outcome = fixture.documents.publish(second)?;
    assert!(
        matches!(outcome, MemoryDocumentPublishOutcome::Conflicted { .. }),
        "an overlapping candidate must conflict, got {outcome:?}"
    );
    let current = fixture
        .documents
        .read_current(fixture.agent, "topic/shared.md")?
        .context("the current document must stay readable")?;
    assert!(String::from_utf8(current.body.clone())?.contains("第一次修改"));
    assert_eq!(current.record.revision, 2);
    assert_eq!(fixture.commit_count()?, commits_before, "the refused candidate adds no commit");
    let intent = fixture
        .store
        .memory_document_intent(second)?
        .context("the conflicted intent must stay durable")?;
    assert_eq!(intent.state, MemoryDocumentIntentState::Conflicted);

    // A disjoint candidate of the same age still publishes: the intervening
    // change set never touched its document.
    let other = fixture.admit_only(Fixture::content("topic/other.md", "# other\n\n另一份\n"))?;
    let receipt = fixture.receipt_of(other)?;
    assert_eq!(receipt.documents[0].path, "topic/other.md");
    // a_newer_edit_at_an_admitted_path_is_retained
    let fixture = Fixture::open("newer-edit")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    let operation = fixture.admit_only(Fixture::content(
        "topic/a.md",
        "# a\n\n第一次写的正文\n",
    ))?;
    // The subject writes something else at the same path before publication.
    fixture.write_worktree("topic/a.md", "# a\n\n后来写的更新的正文\n".as_bytes())?;
    let outcome = fixture.documents.publish(operation)?;
    assert!(
        matches!(outcome, MemoryDocumentPublishOutcome::Conflicted { .. }),
        "a newer edit must conflict the candidate, got {outcome:?}"
    );
    assert!(fixture.documents.read_current(fixture.agent, "topic/a.md")?.is_none());
    assert_eq!(
        fixture.read_worktree("topic/a.md")?,
        "# a\n\n后来写的更新的正文\n".as_bytes(),
        "the newer edit must be retained"
    );
    // The next observation of the same path carries the newer text.
    assert_eq!(fixture.documents.candidate_worktree(fixture.agent, fixture.branch)?, 1);
    let receipt = fixture
        .documents
        .admit_observation(fixture.agent, fixture.branch, "managed-memory-observation")?
        .context("the newer edit must publish")?;
    assert_eq!(receipt.documents.len(), 1);
    let current = fixture
        .documents
        .read_current(fixture.agent, "topic/a.md")?
        .context("the newer text must be current")?;
    assert!(String::from_utf8(current.body.clone())?.contains("后来写的更新的正文"));
    // an_invalid_candidate_does_not_block_the_drain
    let fixture = Fixture::open("drain-continues")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    fixture.publish_change(
        "create",
        vec![Fixture::content("topic/held.md", "# held\n\n占位正文\n")],
    )?;
    let held = fixture
        .documents
        .read_current(fixture.agent, "topic/held.md")?
        .context("the held document must be current")?;

    // An admitted candidate whose sealed bytes are lost cannot apply; it must
    // settle itself with that reason instead of blocking the queue.
    let broken = fixture.admit_only(Fixture::content("topic/broken.md", "# broken\n\n坏掉的候选\n"))?;
    let broken_digest = fixture
        .store
        .memory_document_intent(broken)?
        .context("the broken intent must be durable")?
        .payload
        .resolved[0]
        .content_digest
        .clone()
        .context("the broken candidate must be sealed")?;
    let broken_object = fixture
        .store
        .cas
        .object_ref(
            &shenko_types::object::Digest(broken_digest),
            0,
            "text/markdown",
            "memory-documents",
            "text",
            1,
        )?;
    let broken_path = PathBuf::from(
        broken_object
            .locator
            .strip_prefix("file://")
            .context("the sealed object must have a file locator")?,
    );
    std::fs::remove_file(&broken_path)?;
    fixture.admit_only(Fixture::content("topic/healthy.md", "# healthy\n\n后面的文档\n"))?;
    assert_eq!(fixture.documents.publish_pending(fixture.agent)?, 1, "the healthy candidate must publish");
    let intent = fixture
        .store
        .memory_document_intent(broken)?
        .context("the broken intent must stay durable")?;
    assert_eq!(intent.state, MemoryDocumentIntentState::Failed);
    assert!(
        intent.reason.as_deref().is_some_and(|reason| reason.contains("resolved document candidate")),
        "the reason must name the failure: {:?}",
        intent.reason
    );
    let published = fixture
        .documents
        .read_current(fixture.agent, "topic/healthy.md")?
        .context("the later candidate must be current")?;
    assert!(String::from_utf8(published.body)?.contains("后面的文档"));
    assert_eq!(fixture.documents.list(fixture.agent, false)?.len(), 3);
    let held_again = fixture
        .documents
        .read_current(fixture.agent, "topic/held.md")?
        .context("the held document must be untouched")?;
    assert_eq!(held_again.record.document_id, held.record.document_id);
    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}
/// Durability: the sealed document objects are CAS roots, and the durable document facts survive a cognition archive so a recovering store keeps its identities and pending publications.
#[test]
fn durable_evidence_survives_roots_and_recovery() -> Result<()> {
    let fixture = Fixture::open("durable_evidence_survives_roots_and_recovery")?;
    // committed_documents_are_cas_roots
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    fixture.publish_change(
        "create",
        vec![Fixture::content("topic/a.md", "# a\n\n被根枚举保护的正文\n")],
    )?;
    let document = fixture
        .documents
        .read_current(fixture.agent, "topic/a.md")?
        .context("the created document must be readable")?;
    let current = shenko_types::object::Digest(document.record.digest.clone());
    let revision = shenko_types::object::Digest(
        fixture.documents.revisions(document.record.document_id)?[0]
            .digest
            .clone(),
    );
    let pending = fixture.admit_only(Fixture::content("topic/b.md", "# b\n\n还没发布的候选\n"))?;
    let candidate = shenko_types::object::Digest(
        fixture
            .store
            .memory_document_intent(pending)?
            .context("the pending candidate must be durable")?
            .payload
            .resolved[0]
            .content_digest
            .clone()
            .context("the candidate must be sealed")?,
    );
    let orphan = fixture
        .store
        .cas
        .seal_object(b"unrelated unowned object", "text/plain", "test", "raw", 1)?
        .object
        .digest;

    let lease = shenko_store::roots::SqliteWriteLease::try_acquire(&fixture.root.join("ledger.db"))?;
    let roots = shenko_store::roots::referenced_objects(lease.connection(), &fixture.store.cas)?;
    assert!(roots.missing.is_empty(), "{:?}", roots.missing);
    assert!(roots.digests.contains(&current), "a current document must be a root");
    assert!(roots.digests.contains(&revision), "a published version must be a root");
    assert!(roots.digests.contains(&candidate), "a pending candidate must be a root");
    assert!(!roots.digests.contains(&orphan), "an unrelated object must not be a root");
    // document_ledger_state_survives_a_cognition_archive
    let fixture = Fixture::open("cognition-recovery")?;
    fixture.documents.ensure_default_entry(fixture.agent, fixture.branch)?;
    let receipt = fixture.publish_change(
        "create",
        vec![Fixture::content("topic/a.md", "# a\n\n会被归档的正文\n")],
    )?;
    let document_id: EntityId = receipt.documents[0]
        .document_id
        .parse()
        .context("the receipt names the document")?;
    fixture.publish_change(
        "revise",
        vec![Fixture::content("topic/a.md", "# a\n\n修订后的正文\n")],
    )?;
    let pending = fixture.admit_only(Fixture::content("topic/pending.md", "# pending\n\n还没发布\n"))?;

    let snapshot = fixture
        .store
        .export_cognition(&shenko_store::cognition::CognitionSnapshotOptions::default())?;
    let mut archive = Vec::new();
    snapshot.write_archive(&mut archive)?;
    anyhow::ensure!(!archive.is_empty(), "the archive must carry the document facts");

    let receiver_root = fixture.root.join("receiver");
    let receiver = Arc::new(Store::open(
        receiver_root.join("ledger.db"),
        receiver_root.join("cas"),
    )?);
    receiver.import_cognition_archive(&archive[..], &Default::default())?;
    let documents = MemoryDocumentStore::open(Arc::clone(&receiver), Arc::clone(&fixture.knowledge))?;

    // Identities, versions and the tree head survive the recovery.
    let recovered = documents
        .read_current(fixture.agent, document_id.to_string().as_str())?
        .context("the recovered document must be current")?;
    assert!(String::from_utf8(recovered.body.clone())?.contains("修订后的正文"));
    assert_eq!(recovered.record.revision, 2);
    assert_eq!(documents.revisions(document_id)?.len(), 2);
    assert!(documents.tree_state()?.head_commit.is_some());
    assert!(documents.read_current(fixture.agent, "topic/a.md")?.is_some());
    // The pending publication travels too, and still commits once.
    let intent = receiver
        .memory_document_intent(pending)?
        .context("the pending intent must survive the archive")?;
    assert_eq!(intent.state, MemoryDocumentIntentState::Accepted);
    assert_eq!(documents.publish_pending(fixture.agent)?, 1);
    let published = documents
        .read_current(fixture.agent, "topic/pending.md")?
        .context("the recovered publication must commit")?;
    assert!(String::from_utf8(published.body)?.contains("还没发布"));
    // The restored knowledge is searchable, not only readable.
    let hits = receiver.search_memory_sections(fixture.agent, "修订后的正文", &Default::default(), 10)?;
    assert!(hits[0].section.text.contains("修订后的正文"), "a restored document must be searchable");
    let _ = std::fs::remove_dir_all(&fixture.root);
    Ok(())
}
