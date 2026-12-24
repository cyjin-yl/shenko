//! Git text knowledge + object references.
//!
//! The managed memory directory is a real Git repository (the seed
//! bootstrap initializes `<data_dir>/memory`). Organized knowledge is written
//! there as explainable Markdown text with frontmatter, one commit per fact
//! change; the SQLite ledger stays the truth of record and the Git history
//! is its readable projection. Large binaries never enter Git: they live in
//! the content-addressed object store and Git holds a versioned pointer with
//! the object id, byte size, backend namespace and a non-secret key handle.
//!
//! SQLite raw events are never committed into this repository — the two
//! stores reference each other without merging.
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context as _, Result, ensure};
use shenko_store::{MemoryEntry, Store};
use shenko_types::ids::EntityId;

use crate::backend::GitHealth;

const GIT_AUTHOR: &str = "Shenko Memory <memory@shenko.local>";

/// One path a publication writes or removes.
pub(crate) struct DocumentTreeChange<'a> {
    pub path: &'a str,
    /// The exact bytes this path must hold; `None` removes it.
    pub bytes: Option<&'a [u8]>,
}

/// One explainable text unit of knowledge in the memory repository.
pub struct GitKnowledgeStore {
    root: PathBuf,
    /// The Git metadata directory. It lives beside the managed memory
    /// directory, never inside it: the memory directory is guest-writable, so
    /// a repository-local `core.fsmonitor`, `filter.*.clean` or `core.hooksPath`
    /// written there would run as this process. Every invocation names this
    /// directory explicitly, so nothing inside the writable directory is ever
    /// consulted as Git configuration.
    git_dir: PathBuf,
    projection: std::sync::Arc<std::sync::Mutex<()>>,
}

/// Where the Git metadata of one managed memory directory lives: the store
/// owns the layout, and the cognition recovery reader follows it.
pub fn memory_git_dir(root: &Path) -> PathBuf {
    shenko_store::memory_git_dir(root)
}

/// Rebuild one Git metadata directory's configuration from the values this
/// process needs, dropping every other key. A configuration file the memory
/// directory itself could write names commands (a filesystem monitor, a
/// clean filter, an external diff, a pager, an alias with `!`); after
/// relocation nothing but the host's own values is read.
fn rebuild_relocated_config(git_dir: &Path) -> Result<()> {
    let config = git_dir.join("config");
    let body = "[core]\n\trepositoryformatversion = 0\n\tfilemode = true\n\tbare = false\n\tlogallrefupdates = true\n";
    std::fs::write(config, body)
        .with_context(|| format!("rebuild relocated Git configuration at {}", git_dir.display()))?;
    Ok(())
}

impl GitKnowledgeStore {
    /// Open the memory repository, initializing it when the directory exists
    /// but the repository was never created (recovery from a copied data dir).
    ///
    /// An existing repository keeps its metadata wherever it is found: opening
    /// one whose `.git` still sits inside the memory directory relocates it
    /// beside the directory, so no guest-writable path holds Git
    /// configuration from that point on.
    pub fn open(root: PathBuf) -> Result<Self> {
        Self::open_at(root.clone(), memory_git_dir(&root))
    }

    /// Open the memory repository with its Git metadata at an explicit
    /// directory.
    pub fn open_at(root: PathBuf, git_dir: PathBuf) -> Result<Self> {
        std::fs::create_dir_all(&root)
            .with_context(|| format!("create memory knowledge root {}", root.display()))?;
        let embedded = root.join(".git");
        if embedded.exists() && !git_dir.exists() {
            if let Some(parent) = git_dir.parent() {
                std::fs::create_dir_all(parent)
                    .with_context(|| format!("create Git metadata parent {}", parent.display()))?;
            }
            std::fs::rename(&embedded, &git_dir).with_context(|| {
                format!("relocate memory Git metadata out of {}", root.display())
            })?;
            // Relocation moves the metadata, it does not adopt it: while the
            // directory sat inside the memory tree the guest could have
            // written an executable command into its configuration (a
            // filesystem monitor, a filter, a diff driver, an alias with
            // `!`). The relocated configuration is rebuilt before any
            // invocation reads it, so nothing the guest held survives.
            rebuild_relocated_config(&git_dir)?;
        }
        let store = Self { root, git_dir, projection: std::sync::Arc::new(std::sync::Mutex::new(())) };
        if !store.git_dir.join("HEAD").exists() {
            // No template: `git init` otherwise copies executable hook samples
            // into `.git/hooks`, which then look like programs the installation
            // never selected.
            store.initialize_repository()?;
            // The pointer git init leaves inside the writable directory is
            // never read again: every invocation names the metadata directory.
            let pointer = store.root.join(".git");
            if pointer.is_file() {
                let _ = std::fs::remove_file(&pointer);
            }
        }
        store.repair_interrupted()?;
        store.run_git(&["rev-parse", "--show-toplevel"])?;
        Ok(store)
    }

    /// Clear what a Git command leaves when a power loss or a kill ends it: its
    /// lock files, which stop every later command, and a half written index.
    /// Only the runtime that owns the installation opens this repository, and
    /// none of its commands runs yet, so no lock here has a holder.
    fn repair_interrupted(&self) -> Result<()> {
        let mut directories = vec![self.git_dir.join("refs")];
        let mut locks = vec![self.git_dir.join("index.lock"), self.git_dir.join("HEAD.lock"), self.git_dir.join("packed-refs.lock")];
        while let Some(directory) = directories.pop() {
            for entry in std::fs::read_dir(&directory).into_iter().flatten() {
                let entry = entry?;
                if entry.file_type()?.is_dir() { directories.push(entry.path()); }
                else if entry.path().extension().is_some_and(|extension| extension == "lock") { locks.push(entry.path()); }
            }
        }
        for lock in locks.iter().filter(|lock| lock.is_file()) {
            std::fs::remove_file(lock).with_context(|| format!("remove the interrupted {}", lock.display()))?;
            tracing::warn!(lock = %lock.display(), "removed the lock of an interrupted Git command");
        }
        if let Err(error) = self.run_git(&["ls-files", "--stage"]) {
            tracing::warn!(%error, "the memory index is not readable; building it again from the last commit");
            std::fs::remove_file(self.git_dir.join("index"))?;
            self.run_git(&["read-tree", "HEAD"])?;
        }
        Ok(())
    }

    /// Create the repository when neither metadata directory exists. The
    /// initialization runs without an explicit metadata directory, so it is
    /// the one command that may create the `.git` pointer the writable
    /// directory never reads again.
    fn initialize_repository(&self) -> Result<()> {
        let git_dir = self.git_dir.to_string_lossy().into_owned();
        let root = self.root.to_string_lossy().into_owned();
        let output = Command::new("git")
            .args([
                "init",
                "--quiet",
                "--template=",
                "--initial-branch=main",
                "--separate-git-dir",
                &git_dir,
                &root,
            ])
            .output()
            .with_context(|| format!("initialize memory repository {}", self.root.display()))?;
        ensure!(
            output.status.success(),
            "git init failed in {}: {}",
            self.root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let pointer = self.root.join(".git");
        if pointer.is_file() {
            let _ = std::fs::remove_file(&pointer);
        }
        Ok(())
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The Git metadata directory of this repository.
    pub fn git_dir(&self) -> &Path {
        &self.git_dir
    }

    /// This repository's empty hook directory. Every invocation points
    /// `core.hooksPath` at it, so a hook the directory ever holds is never
    /// executed by this process, whatever any configuration says.
    fn hooks_dir(&self) -> PathBuf {
        let directory = self.git_dir.join("no-hooks");
        let _ = std::fs::create_dir_all(&directory);
        directory
    }

    /// The whole-repository publication lock. The legacy entry projection
    /// and the document surface commit into the same repository, so both
    /// serialize their read/write/ack boundary on this one guard.
    pub fn publication_guard(&self) -> std::sync::Arc<std::sync::Mutex<()>> {
        std::sync::Arc::clone(&self.projection)
    }

    /// Write the text form of one entry and commit it. Returns
    /// `(commit, repo-relative path)`. A rewrite of unchanged content is a
    /// no-op: the existing commit is kept, nothing is fabricated.
    pub fn sync_entry(&self, entry: &MemoryEntry) -> Result<(String, String)> {
        let _guard = self.projection.lock().map_err(|_| anyhow::anyhow!("memory Git projection lock poisoned"))?;
        self.sync_entry_locked(entry)
    }

    fn sync_entry_locked(&self, entry: &MemoryEntry) -> Result<(String, String)> {
        let path = self.entry_path(entry);
        let body = render_entry(entry);
        let pinned = crate::pinned::PinnedParent::open(&self.root, Path::new(&path), true)
            .with_context(|| format!("pin parent directory for memory projection {path}"))?
            .ok_or_else(|| anyhow::anyhow!("missing parent directory for memory projection {path}"))?;
        // This is a projection of committed memory, not an import channel.
        // Preserve a divergent working/index candidate instead of silently
        // overwriting it. An exact candidate may be a previous interrupted
        // projection; retrying those same bytes is safe.
        let existing = pinned
            .read_regular()
            .with_context(|| format!("memory projection is not a regular file: {path}"))?;
        let indexed = self.run_git(&["ls-files", "--stage", "--", &path])?;
        let indexed = if indexed.is_empty() {
            None
        } else {
            let mut lines = indexed.lines();
            let metadata = lines.next().and_then(|line| line.split_once('\t')).map(|(metadata, _)| metadata);
            ensure!(
                lines.next().is_none() && metadata.is_some_and(|metadata| metadata.starts_with("100644 ") && metadata.ends_with(" 0")),
                "memory projection index has an incompatible entry: {path}"
            );
            Some(self.run_git_bytes(&["show", &format!(":{path}")])?)
        };
        let staged = self.run_git(&["diff", "--cached", "--name-only", "--no-renames", "--", &path])?;
        let unchanged = existing.as_deref() == Some(body.as_bytes());
        let safe = if unchanged {
            staged.is_empty() || indexed.as_deref() == Some(body.as_bytes())
        } else {
            staged.is_empty() && existing == indexed
        };
        ensure!(safe, "memory projection conflict at {path}: divergent working or staged candidate retained");
        if !unchanged {
            pinned.write_staged(body.as_bytes())?;
        }
        self.run_git(&["add", "--", &path])?;
        let status = self.run_git(&["status", "--porcelain", "--", &path])?;
        if status.trim().is_empty() {
            let head = self.head_commit()?;
            ensure!(self.run_git_bytes(&["show", &format!("{head}:{path}")])?.as_slice() == body.as_bytes(), "Git HEAD does not contain projected memory bytes");
            return Ok((head, path));
        }
        let message = format!(
            "memory: {} {} rev {}",
            if entry.deleted { "forget" } else { "retain" },
            entry.entry_id,
            entry.record_revision,
        );
        self.run_git(&[
            "-c",
            &format!("user.name={}", GIT_AUTHOR),
            "-c",
            &format!("user.email={}", GIT_AUTHOR),
            "commit",
            "--quiet",
            "-m",
            &message,
            "--",
            &path,
        ])?;
        let commit = self.head_commit()?;
        ensure!(self.run_git_bytes(&["show", &format!("{commit}:{path}")])?.as_slice() == body.as_bytes(), "Git commit does not contain projected memory bytes");
        Ok((commit, path))
    }

    /// Project one exact revision and acknowledge only the actual committed
    /// text. Serialize the reload/write/ack boundary within this repository.
    pub fn sync_projected_entry(&self, store: &Store, entry: &MemoryEntry) -> Result<bool> {
        let _guard = self.projection.lock().map_err(|_| anyhow::anyhow!("memory Git projection lock poisoned"))?;
        let current = store.memory_entry(entry.entry_id)?.context("memory entry vanished")?;
        if current.record_revision != entry.record_revision { return Ok(false); }
        match self.sync_entry_locked(&current) {
            Ok((commit,path)) => Ok(store.mark_memory_git(current.entry_id,current.record_revision,&commit,&path)?),
            Err(error) => {
                store.record_memory_git_failure(current.entry_id,current.record_revision)
                    .with_context(||format!("record Git projection failure after {error:#}"))?;
                Err(error)
            }
        }
    }

    /// Drain all keyset pages, including retired rows. Failed entries remain
    /// retryable; continue past them and report failure after the scan.
    pub fn sync_pending(&self, store: &Store, agent: EntityId) -> Result<usize> {
        let mut after = None;
        let mut synced = 0;
        let mut failures = Vec::new();
        loop {
            let pending = store.pending_memory_git_page(agent, after, 256)?;
            if pending.is_empty() { break; }
            for entry in pending {
                after = Some(entry.entry_id);
                match self.sync_projected_entry(store,&entry) {
                    Ok(true) => synced += 1,
                    Ok(false) => {},
                    Err(error) => failures.push(format!("{} rev {}: {error:#}",entry.entry_id,entry.record_revision)),
                }
            }
        }
        ensure!(failures.is_empty(), "memory Git projection failures: {}", failures.join("; "));
        Ok(synced)
    }

    /// Write a versioned object pointer for a binary attachment.
    /// The pointer records format version, object id, byte size, backend
    /// namespace and a non-secret key handle; it is deliberately not Git LFS.
    pub fn record_pointer(
        &self,
        object: &shenko_types::object::ObjectRef,
        key_handle: Option<&str>,
    ) -> Result<String> {
        let pointer = serde_json::json!({
            "format_version": 1,
            "object_id": object.digest.0,
            "bytes": object.bytes,
            "backend_namespace": object.store_namespace,
            "key_handle": key_handle.unwrap_or(""),
        });
        let name = format!("objects/{}.json", object.digest.0.replace(':', "-"));
        let pinned = crate::pinned::PinnedParent::open(&self.root, Path::new(&name), true)
            .with_context(|| format!("pin parent directory for object pointer {name}"))?
            .ok_or_else(|| anyhow::anyhow!("missing parent directory for object pointer {name}"))?;
        let body = serde_json::to_string_pretty(&pointer)?;
        if pinned.read_regular()?.as_deref() != Some(body.as_bytes()) {
            pinned.write_staged(body.as_bytes())?;
        }
        Ok(name)
    }

    /// Repository health: resolvable HEAD and commit count.
    pub fn health(&self) -> Result<GitHealth> {
        let repository = Some(self.run_git(&["rev-parse", "--show-toplevel"])?.trim().to_string());
        // --all is valid for an unborn repository too; command failures are
        // errors rather than invented healthy zero-commit results.
        let all_commits: u64 = self.run_git(&["rev-list", "--count", "--all"])?.trim().parse()?;
        let (head,commits)=if all_commits==0 {(None,0)} else {
            (Some(self.head_commit()?),self.run_git(&["rev-list","--count","HEAD"])?.trim().parse()?)
        };
        Ok(GitHealth { repository, head, commits })
    }

    fn entry_path(&self, entry: &MemoryEntry) -> String {
        let scope = sanitize(&entry.scope);
        let kind = sanitize(&entry.kind);
        format!("knowledge/{scope}/{kind}/{}.md", entry.entry_id)
    }

    pub(crate) fn head_commit(&self) -> Result<String> {
        let output = self.run_git(&["rev-parse", "HEAD"])?;
        Ok(output.trim().to_string())
    }

    /// The repository HEAD, or an empty string while the repository holds no
    /// commit yet. A first-boot tree publishes against the empty head. The
    /// repository itself was already verified at open, so a missing HEAD here
    /// means the unborn first commit, not an unreadable repository.
    pub(crate) fn head_or_empty(&self) -> Result<String> {
        Ok(self.run_git(&["rev-parse", "--verify", "--quiet", "HEAD"]).map(|head| head.trim().to_string()).unwrap_or_default())
    }

    /// Every dirty entry of this repository as `(status, path)`, including
    /// untracked files, with rename detection disabled so a rename is one
    /// deletion plus one addition — the shape the document surface records.
    /// This is the divergence observation both write chains refuse to adopt
    /// silently.
    pub(crate) fn status_entries(&self) -> Result<Vec<(String, String)>> {
        let output = self.run_git_bytes(&[
            "status", "--porcelain", "-z", "--untracked-files=all", "--no-renames",
        ])?;
        let mut entries = Vec::new();
        for entry in output.split(|byte| *byte == 0) {
            if entry.is_empty() { continue; }
            let text = String::from_utf8_lossy(entry).into_owned();
            // `XY<space>path`; a shorter record has no usable status code.
            let (status, path) = match text.as_bytes() {
                [first, second, b' ', ..] => {
                    (format!("{}{}", *first as char, *second as char), text[3..].to_string())
                }
                _ => continue,
            };
            entries.push((status, path));
        }
        Ok(entries)
    }

    /// Publish exactly these paths in one commit and return the new head.
    ///
    /// The commit is assembled from index plumbing in a private index seeded
    /// from the current head, never from `git add`/`git commit`: a
    /// repository-local clean filter or hook must not run as this process,
    /// and an entry another chain already staged must not ride along in this
    /// commit. A change set that does not alter the tree is a no-op that keeps
    /// the existing head — nothing is fabricated.
    pub(crate) fn commit_paths(
        &self,
        changes: &[DocumentTreeChange<'_>],
        message: &str,
    ) -> Result<Option<String>> {
        struct TempIndex(PathBuf);
        impl Drop for TempIndex {
            fn drop(&mut self) {
                let _ = std::fs::remove_file(&self.0);
            }
        }
        if changes.is_empty() {
            return Ok(None);
        }
        let head = self.head_or_empty()?;
        if head.is_empty() && changes.iter().all(|change| change.bytes.is_none()) {
            return Ok(None);
        }
        let index = TempIndex(std::env::temp_dir().join(format!(
            "shenko-doc-index-{}",
            EntityId::new()
        )));
        let _ = std::fs::remove_file(&index.0);
        let staged = self.stage_tree_changes(&index.0, changes, &head)?;
        let committed = if staged.is_empty() {
            head
        } else {
            let tree = self.run_git_indexed(&index.0, &["write-tree"])?.trim().to_string();
            let head_tree = (!head.is_empty())
                .then(|| {
                    self.run_git(&[
                        "rev-parse",
                        "--verify",
                        "--quiet",
                        &format!("{head}^{{tree}}"),
                    ])
                })
                .transpose()?;
            if head_tree.as_deref().map(str::trim) == Some(tree.as_str()) {
                head
            } else {
                let mut args: Vec<&str> = vec!["commit-tree", &tree];
                if !head.is_empty() {
                    args.extend(["-p", &head]);
                }
                args.extend(["-m", message]);
                let commit = self.run_git(&args)?.trim().to_string();
                ensure!(!commit.is_empty(), "memory document commit-tree produced no commit");
                self.move_head(&commit)?;
                commit
            }
        };
        // The public index follows the commit for exactly these paths, so the
        // repository reports no divergence this publication did not write.
        if !staged.is_empty() {
            self.heal_published_index(changes)?;
        }
        Ok(Some(committed))
    }

    /// Follow a commit with the public index for exactly these paths. The
    /// index is never reseeded from the head tree: an entry another chain
    /// staged there is its own, and this publication has no business with it.
    ///
    /// An interrupted publication advanced HEAD but never reached this call,
    /// so a recovery runs it too: without it every later observation sees the
    /// path both as a staged deletion and as an untracked addition, and the
    /// worktree never returns to a clean state.
    pub(crate) fn heal_published_index(&self, changes: &[DocumentTreeChange<'_>]) -> Result<()> {
        let index = self.git_dir.join("index");
        for change in changes {
            match change.bytes {
                Some(bytes) => {
                    let blob = self.write_blob(bytes)?;
                    let entry = format!("100644,{blob},{}", change.path);
                    self.run_git_indexed(&index, &["update-index", "--add", "--cacheinfo", &entry])?;
                }
                None => {
                    self.run_git_indexed(
                        &index,
                        &["update-index", "--force-remove", "--", change.path],
                    )?;
                }
            }
        }
        Ok(())
    }

    /// Stage these changes into one index, seeded from `head`. Returns the
    /// paths the staging actually changed.
    fn stage_tree_changes(
        &self,
        index: &Path,
        changes: &[DocumentTreeChange<'_>],
        head: &str,
    ) -> Result<Vec<String>> {
        if head.is_empty() {
            self.run_git_indexed(index, &["read-tree", "--empty"])?;
        } else {
            self.run_git_indexed(index, &["read-tree", head])?;
        }
        let mut staged = Vec::with_capacity(changes.len());
        for change in changes {
            match change.bytes {
                Some(bytes) => {
                    let blob = self.write_blob(bytes)?;
                    let entry = format!("100644,{blob},{}", change.path);
                    self.run_git_indexed(index, &["update-index", "--add", "--cacheinfo", &entry])?;
                    staged.push(change.path.to_string());
                }
                None => {
                    self.run_git_indexed(
                        index,
                        &["update-index", "--force-remove", "--", change.path],
                    )?;
                    staged.push(change.path.to_string());
                }
            }
        }
        Ok(staged)
    }

    /// One Git command on this repository. No hook runs, the identity never
    /// comes from repository configuration, and what the command writes is on
    /// disk when it returns: the ledger calls a commit published right after.
    fn git(&self) -> Command {
        let mut command = Command::new("git");
        command
            .arg("--git-dir")
            .arg(&self.git_dir)
            .arg("--work-tree")
            .arg(&self.root)
            .args(["-c", "core.fsync=objects,reference", "-c"])
            .arg(format!("core.hooksPath={}", self.hooks_dir().display()))
            .env("GIT_AUTHOR_NAME", "Shenko Memory")
            .env("GIT_AUTHOR_EMAIL", "memory@shenko.local")
            .env("GIT_COMMITTER_NAME", "Shenko Memory")
            .env("GIT_COMMITTER_EMAIL", "memory@shenko.local");
        command
    }

    /// Seal these exact bytes as a blob without any filter: the object store
    /// receives the bytes the publication verified, not a filtered form.
    fn write_blob(&self, bytes: &[u8]) -> Result<String> {
        let output = self.git()
            .args(["hash-object", "-w", "--no-filters", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write as _;
                if let Some(stdin) = child.stdin.as_mut() {
                    stdin.write_all(bytes)?;
                }
                drop(child.stdin.take());
                child.wait_with_output()
            })
            .with_context(|| format!("execute git hash-object in {}", self.root.display()))?;
        ensure!(
            output.status.success(),
            "git hash-object failed in {}: {}",
            self.root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Move the checked-out branch to one commit. A detached HEAD moves
    /// itself, never a branch it does not name.
    fn move_head(&self, commit: &str) -> Result<()> {
        let reference = self
            .run_git(&["symbolic-ref", "-q", "HEAD"])?
            .trim()
            .to_string();
        if reference.is_empty() {
            self.run_git(&["update-ref", "--no-deref", "HEAD", commit])?;
        } else {
            self.run_git(&["update-ref", &reference, commit])?;
        }
        Ok(())
    }

    /// Run one git command against a private index, so staging publication
    /// never disturbs the index another chain is staging into.
    fn run_git_indexed(&self, index: &Path, args: &[&str]) -> Result<String> {
        let output = self.git()
            .args(args)
            .env("GIT_INDEX_FILE", index)
            .output()
            .with_context(|| format!("execute git {:?} in {}", args, self.root.display()))?;
        ensure!(
            output.status.success(),
            "git {:?} failed in {}: {}",
            args,
            self.root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    }

    pub(crate) fn show_head_bytes(&self, commit: &str, path: &str) -> Result<Vec<u8>> {
        self.run_git_bytes(&["show", &format!("{commit}:{path}")])
    }

    fn run_git(&self, args: &[&str]) -> Result<String> {
        Ok(String::from_utf8_lossy(&self.run_git_bytes(args)?).to_string())
    }

    pub(crate) fn run_git_bytes(&self, args: &[&str]) -> Result<Vec<u8>> {
        let output = self.git()
            .args(args)
            .output()
            .with_context(|| format!("execute git {:?} in {}", args, self.root.display()))?;
        ensure!(
            output.status.success(),
            "git {:?} failed in {}: {}",
            args,
            self.root.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(output.stdout)
    }
}

/// Render one entry as Markdown with a small YAML frontmatter block. The
/// frontmatter stays hand-readable: every value is one plain line.
pub(crate) fn render_entry(entry: &MemoryEntry) -> String {
    let mut out = String::with_capacity(entry.content.len() + 512);
    out.push_str("---\n");
    out.push_str(&format!("entry_id: {}\n", entry.entry_id));
    out.push_str(&format!("kind: {}\n", entry.kind));
    out.push_str(&format!("scope: {}\n", entry.scope));
    if let Some(source) = &entry.source {
        out.push_str(&format!("source: {}\n", source));
    }
    if let Some(applicability) = &entry.applicability {
        out.push_str(&format!("applicability: {}\n", applicability));
    }
    if let Some(confidence) = entry.confidence {
        out.push_str(&format!("confidence: {confidence}\n"));
    }
    if let Some(previous) = entry.supersedes {
        out.push_str(&format!("supersedes: {previous}\n"));
    }
    if let Some(next) = entry.superseded_by {
        out.push_str(&format!("superseded_by: {next}\n"));
    }
    out.push_str(&format!("record_revision: {}\n", entry.record_revision));
    out.push_str(&format!("deleted: {}\n", entry.deleted));
    out.push_str("---\n");
    out.push('\n');
    out.push_str(&entry.content);
    if !entry.content.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Keep repo paths safe without a filesystem dependency on the platform.
fn sanitize(part: &str) -> String {
    let sanitized: String = part
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    if sanitized.is_empty() {
        "default".to_string()
    } else {
        sanitized
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_frontmatter_with_supersession() {
        let mut entry = MemoryEntry::new(EntityId::new(), "正文内容");
        entry.applicability = Some("只在办公室".into());
        entry.confidence = Some(0.8);
        let text = render_entry(&entry);
        assert!(text.contains("entry_id:"));
        assert!(text.contains("applicability: 只在办公室"));
        assert!(text.contains("confidence: 0.8"));
        assert!(text.ends_with("正文内容\n"));
    }

    #[test]
    fn sanitize_maps_unsafe_path_parts() {
        assert_eq!(sanitize("personal"), "personal");
        assert_eq!(sanitize("a/b c"), "a_b_c");
        assert_eq!(sanitize(""), "default");
    }

    fn native_root(tag: &str) -> PathBuf {
        let root=std::env::var_os("SHENKO_NATIVE_ARTIFACT_ROOT")
            .expect("parent must provide a persistent native artifact root");
        let dir=PathBuf::from(root).join(format!("memory-{tag}-{}",EntityId::new()));
        let mut builder=std::fs::DirBuilder::new();
        #[cfg(unix)] {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir).unwrap();
        dir
    }

    /// Initializing the memory repository must not seed executable programs.
    ///
    /// `git init` copies hook samples from the system template unless the
    /// template is disabled, and those samples arrive executable. The
    /// installation then holds programs it never selected, which the matched
    /// A/B rebuild refuses in the B slot (AB-07).
    #[test]
    fn open_repairs_what_an_interrupted_git_command_left() {
        let root = native_root("interrupted");
        let git = GitKnowledgeStore::open(root.join("knowledge")).unwrap();
        let entry = MemoryEntry::new(EntityId::new(), "before");
        git.sync_entry(&entry).unwrap();
        let head = std::fs::read_to_string(git.git_dir().join("refs/heads/main")).unwrap();
        for lock in ["index.lock", "refs/heads/main.lock"] { std::fs::write(git.git_dir().join(lock), b"").unwrap(); }
        std::fs::write(git.git_dir().join("index"), b"half").unwrap();
        let git = GitKnowledgeStore::open(root.join("knowledge")).unwrap();
        assert_eq!(std::fs::read_to_string(git.git_dir().join("refs/heads/main")).unwrap(), head);
        assert!(git.run_git(&["status", "--porcelain"]).unwrap().is_empty(), "the index differs from the last commit");
        git.sync_entry(&MemoryEntry::new(EntityId::new(), "after")).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn open_leaves_no_executable_hook_samples() {
        let root = native_root("hooks");
        let knowledge = root.join("knowledge");
        let store = GitKnowledgeStore::open(knowledge.clone()).unwrap();
        assert!(!knowledge.join(".git").exists(), "worktree must not embed .git");
        assert!(store.git_dir().join("HEAD").is_file(), "relocated git_dir must hold HEAD");
        let hooks = store.git_dir().join("hooks");
        let seeded: Vec<String> = match std::fs::read_dir(&hooks) {
            Ok(entries) => entries
                .filter_map(|entry| entry.ok())
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .collect(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("read relocated hooks directory {}: {error}", hooks.display()),
        };
        assert!(seeded.is_empty(), "git init seeded hook samples: {seeded:?}");
    }

    #[test]
    fn projection_preserves_divergent_candidates_and_retries_exact_bytes() -> Result<()> {
        let root = native_root("candidate");
        let store = Store::open(root.join("ledger.db"), root.join("cas"))?;
        let agent = EntityId::new();
        let git = GitKnowledgeStore::open(root.join("knowledge"))?;
        let entry = MemoryEntry::new(agent, "original memory");
        store.insert_memory_entry(&entry)?;
        assert_eq!(git.sync_pending(&store, agent)?, 1);
        let old_head = git.head_commit()?;
        let path = git.entry_path(&entry);
        let absolute = git.root.join(&path);
        let old_bytes = std::fs::read(&absolute)?;
        let conn = rusqlite::Connection::open(root.join("ledger.db"))?;
        conn.execute("UPDATE memory_entries SET content='next memory',record_revision=record_revision+1 WHERE entry_id=?1",
            [entry.entry_id.to_string()])?;
        let current = store.memory_entry(entry.entry_id)?.context("updated memory entry missing")?;
        let desired = render_entry(&current);

        // An outside edit is neither the previous projection nor the exact
        // candidate for this revision. Do not change the file or acknowledge it.
        std::fs::write(&absolute, b"uncommitted candidate\n")?;
        assert!(git.sync_pending(&store, agent).is_err());
        assert_eq!(std::fs::read(&absolute)?.as_slice(), b"uncommitted candidate\n");
        assert_eq!(git.head_commit()?, old_head);
        // Immediately after the failure the revision sits behind its retry
        // backoff; age the backoff to prove the work was retained for retry,
        // not acknowledged.
        assert_eq!(store.pending_memory_git_page(agent, None, 10)?.len(), 0);
        conn.execute("UPDATE memory_git_ack SET last_attempt_ms=last_attempt_ms-60000 WHERE entry_id=?1 AND state='failed'",
            [entry.entry_id.to_string()])?;
        assert_eq!(store.pending_memory_git_page(agent, None, 10)?.len(), 1);

        // Even an exact worktree must not discard a different staged candidate.
        git.run_git(&["add", "--", &path])?;
        std::fs::write(&absolute, &desired)?;
        assert!(git.sync_pending(&store, agent).is_err());
        assert_eq!(git.run_git_bytes(&["show", &format!(":{path}")])?.as_slice(), b"uncommitted candidate\n");
        assert_eq!(std::fs::read(&absolute)?.as_slice(), desired.as_bytes());
        assert_eq!(git.head_commit()?, old_head);

        // Once the fixture restores the old committed index, the exact
        // worktree bytes represent a retry of the already committed memory.
        git.run_git(&["reset", "--quiet", "HEAD", "--", &path])?;
        assert_eq!(git.run_git_bytes(&["show", &format!(":{path}")])?, old_bytes);
        conn.execute("UPDATE memory_git_ack SET last_attempt_ms=last_attempt_ms-60000 WHERE entry_id=?1 AND state='failed'",
            [entry.entry_id.to_string()])?;
        assert_eq!(git.sync_pending(&store, agent)?, 1);
        assert_eq!(git.run_git_bytes(&["show", &format!("HEAD:{path}")])?.as_slice(), desired.as_bytes());
        assert!(store.pending_memory_git_page(agent, None, 10)?.is_empty());

        // A new path must not overwrite a pre-existing untracked file.
        let other = MemoryEntry::new(agent, "new document");
        store.insert_memory_entry(&other)?;
        let other_path = git.entry_path(&other);
        let other_absolute = git.root.join(&other_path);
        std::fs::create_dir_all(other_absolute.parent().context("missing projection parent")?)?;
        std::fs::write(&other_absolute, b"untracked candidate\n")?;
        assert!(git.sync_pending(&store, agent).is_err());
        assert_eq!(std::fs::read(&other_absolute)?.as_slice(), b"untracked candidate\n");
        let other = store.memory_entry(other.entry_id)?.context("new memory entry missing")?;
        std::fs::write(&other_absolute, render_entry(&other))?;
        git.run_git(&["add", "--", &other_path])?;
        conn.execute("UPDATE memory_git_ack SET last_attempt_ms=last_attempt_ms-60000 WHERE entry_id=?1 AND state='failed'",
            [other.entry_id.to_string()])?;
        assert_eq!(git.sync_pending(&store, agent)?, 1);
        assert!(store.pending_memory_git_page(agent, None, 10)?.is_empty());

        #[cfg(unix)]
        {
            let outside = root.join("outside-target");
            std::fs::create_dir_all(&outside)?;
            std::os::unix::fs::symlink(&outside, git.root.join("objects"))?;
            let digest = shenko_types::object::Digest::blake3(b"attachment");
            let object = shenko_types::object::ObjectRef {
                digest: digest.clone(),
                bytes: 10,
                media_type: "application/octet-stream".to_string(),
                store_namespace: "cas".to_string(),
                locator: String::new(),
                codec: shenko_types::object::SchemaRef {
                    name: "raw".to_string(),
                    major: 1,
                    digest,
                },
            };
            assert!(
                git.record_pointer(&object, None).is_err(),
                "record_pointer must refuse a symlinked objects directory"
            );
            assert!(
                std::fs::read_dir(&outside)?.next().is_none(),
                "symlinked objects directory must not receive writes"
            );
        }
        Ok(())
    }

    #[test]
    fn projection_pages_pass_4096_acked_rows_and_keep_retired_work() {
        let root=native_root("pages");
        let store=Store::open(root.join("ledger.db"),root.join("cas")).unwrap();
        let agent=EntityId::new();
        let git=GitKnowledgeStore::open(root.join("knowledge")).unwrap();
        // Fixture rows are actual memory rows; the test never registers a
        // cognition content by hand or fabricates a local Git acknowledgement.
        let mut conn=rusqlite::Connection::open(root.join("ledger.db")).unwrap();
        let tx=conn.transaction().unwrap();
        for index in 0..4105 {
            tx.execute("INSERT INTO memory_entries(entry_id,agent_id,kind,content,created_at_ms)
                VALUES(?1,?2,'note',?3,?4)",
                rusqlite::params![EntityId::new().to_string(),agent.to_string(),format!("fact {index}"),index]).unwrap();
        }
        tx.commit().unwrap();
        let mut all=Vec::new();
        let mut cursor=None;
        loop {
            let page=store.pending_memory_git_page(agent,cursor,113).unwrap();
            if page.is_empty(){break;}
            cursor=page.last().map(|entry|entry.entry_id);
            all.extend(page);
        }
        assert_eq!(all.len(),4105);
        // Materialize the full text projection in one real Git commit, then
        // acknowledge its first 4096 entries with that actual commit/path.
        for entry in &all {
            let path=git.entry_path(entry);
            std::fs::create_dir_all(git.root.join(&path).parent().unwrap()).unwrap();
            std::fs::write(git.root.join(path),render_entry(entry)).unwrap();
        }
        git.run_git(&["add","--","knowledge"]).unwrap();
        git.run_git(&["commit","--quiet","-m","native memory projection fixture"]).unwrap();
        let commit=git.head_commit().unwrap();
        for entry in &all[..4096] {
            assert!(store.mark_memory_git(entry.entry_id,entry.record_revision,&commit,&git.entry_path(entry)).unwrap());
        }
        let retired=&all[4096];
        conn.execute("UPDATE memory_entries SET deleted=1,record_revision=record_revision+1 WHERE entry_id=?1",
            [retired.entry_id.to_string()]).unwrap();
        assert_eq!(git.sync_pending(&store,agent).unwrap(),9);
        assert!(store.pending_memory_git_page(agent,None,4096).unwrap().is_empty());
        assert!(git.run_git(&["show",&format!("HEAD:{}",git.entry_path(retired))]).unwrap().contains("deleted: true"));
    }

    #[test]
    fn failed_projection_does_not_starve_and_stale_revision_cannot_ack() {
        // The child owns its Git environment; parallel tests and the developer's
        // Git configuration are not changed.
        const TEMPLATE_CHILD: &str = "SHENKO_MEMORY_GIT_TEMPLATE_FIXTURE";
        if std::env::var_os(TEMPLATE_CHILD).is_none() {
            let fixture = native_root("git-template");
            let template = fixture.join("template");
            std::fs::create_dir_all(template.join("hooks")).unwrap();
            std::fs::write(template.join("hooks/pre-commit"), b"#!/bin/sh\nexit 71\n").unwrap();
            std::fs::write(template.join("hooks/post-update.sample"), b"#!/bin/sh\nexit 72\n").unwrap();
            std::fs::write(template.join("template-extra"), b"ambient template bytes\n").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                for name in ["pre-commit", "post-update.sample"] {
                    std::fs::set_permissions(template.join("hooks").join(name),
                        std::fs::Permissions::from_mode(0o770)).unwrap();
                }
            }
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "knowledge::tests::failed_projection_does_not_starve_and_stale_revision_cannot_ack", "--nocapture"])
                .env(TEMPLATE_CHILD, &fixture)
                .env("GIT_TEMPLATE_DIR", &template)
                .status().unwrap();
            assert!(status.success(), "isolated Git template fixture failed");
            return;
        }
        let template_fixture = std::path::PathBuf::from(std::env::var_os(TEMPLATE_CHILD).unwrap());
        let control = template_fixture.join("ordinary-git-control");
        std::fs::create_dir(&control).unwrap();
        let status = std::process::Command::new("git").arg("-C").arg(&control)
            .args(["init", "--quiet", "--initial-branch=main"]).status().unwrap();
        assert!(status.success());
        // Prove that this inherited template would be copied without the explicit
        // managed-repository option; never execute its injected active hook.
        for relative in ["hooks/pre-commit", "hooks/post-update.sample", "template-extra"] {
            assert_eq!(std::fs::read(control.join(".git").join(relative)).unwrap(),
                std::fs::read(template_fixture.join("template").join(relative)).unwrap());
        }
        let root=native_root("failure-race");
        let store=Store::open(root.join("ledger.db"),root.join("cas")).unwrap();
        let agent=EntityId::new();
        let git=GitKnowledgeStore::open(root.join("knowledge")).unwrap();
        for relative in ["hooks/pre-commit", "hooks/post-update.sample", "template-extra"] {
            assert!(!git.git_dir().join(relative).exists(),
                "managed Git inherited an ambient template: {relative}");
        }
        let entries=(0..3).map(|i|MemoryEntry::new(agent,format!("fact {i}"))).collect::<Vec<_>>();
        for entry in &entries {store.insert_memory_entry(entry).unwrap();}
        let broken=git.root.join(git.entry_path(&entries[0]));
        std::fs::create_dir_all(&broken).unwrap(); // real filesystem write failure
        assert!(git.sync_pending(&store,agent).is_err());
        let conn=rusqlite::Connection::open(root.join("ledger.db")).unwrap();
        let projected:i64=conn.query_row("SELECT COUNT(*) FROM memory_git_ack WHERE state='projected'",[],|row|row.get(0)).unwrap();
        let failed:i64=conn.query_row("SELECT COUNT(*) FROM memory_git_ack WHERE state='failed'",[],|row|row.get(0)).unwrap();
        assert_eq!((projected,failed),(2,1));
        let old=store.memory_entry(entries[1].entry_id).unwrap().unwrap();
        let (commit,path)=git.sync_entry(&old).unwrap();
        conn.execute("UPDATE memory_entries SET content='new exact revision',record_revision=record_revision+1 WHERE entry_id=?1",
            [old.entry_id.to_string()]).unwrap();
        assert!(!store.mark_memory_git(old.entry_id,old.record_revision,&commit,&path).unwrap());
        assert!(store.pending_memory_git_page(agent,None,4096).unwrap().iter().any(|entry|entry.entry_id==old.entry_id));
        // A captured older revision must not overwrite a newer Git projection.
        let current=store.memory_entry(old.entry_id).unwrap().unwrap();
        assert!(git.sync_projected_entry(&store,&current).unwrap());
        assert!(!git.sync_projected_entry(&store,&old).unwrap());
        assert!(git.run_git(&["show",&format!("HEAD:{path}")]).unwrap().contains("new exact revision"));
        let retained_hook = git.git_dir().join("hooks/pre-commit");
        std::fs::create_dir_all(retained_hook.parent().unwrap()).unwrap();
        std::fs::write(&retained_hook, b"#!/bin/sh\n# retained memory hook\nexit 0\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&retained_hook, std::fs::Permissions::from_mode(0o750)).unwrap();
        }
        let hook_bytes = std::fs::read(&retained_hook).unwrap();
        let config_bytes = std::fs::read(git.git_dir().join("config")).unwrap();
        let original_head = git.head_commit().unwrap();
        #[cfg(unix)]
        let hook_mode = {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(&retained_hook).unwrap().permissions().mode()
        };
        drop(git);
        let reopened = GitKnowledgeStore::open(root.join("knowledge")).unwrap();
        assert_eq!(reopened.head_commit().unwrap(), original_head);
        assert_eq!(std::fs::read(&retained_hook).unwrap(), hook_bytes);
        assert_eq!(std::fs::read(reopened.git_dir().join("config")).unwrap(), config_bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&retained_hook).unwrap().permissions().mode(), hook_mode);
        }
    }
}
