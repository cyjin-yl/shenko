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
use shenko_types::ids::EntityId;

use crate::backend::GitHealth;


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

    /// The whole-repository publication lock. Everything that
    /// commits into this repository serializes on this one guard.
    pub fn publication_guard(&self) -> std::sync::Arc<std::sync::Mutex<()>> {
        std::sync::Arc::clone(&self.projection)
    }

    /// Remove generated files below these directories from the worktree and
    /// from the current tree in one commit. A file that no longer holds its
    /// committed bytes, or that `keep` names, stays.
    pub(crate) fn drop_generated(&self, below: &[&str], keep: impl Fn(&str) -> bool) -> Result<()> {
        let _guard = self.projection.lock().map_err(|_| anyhow::anyhow!("memory Git publication lock poisoned"))?;
        let edited: std::collections::HashSet<String> = self
            .status_entries()?
            .into_iter()
            .filter(|(status, _)| status != " D")
            .map(|(_, path)| path)
            .collect();
        let mut args = vec!["ls-files", "-z", "--"];
        args.extend(below);
        let listed = self.run_git_bytes(&args)?;
        let paths: Vec<String> = listed
            .split(|byte| *byte == 0)
            .filter(|path| !path.is_empty())
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .filter(|path| !edited.contains(path) && !keep(path))
            .collect();
        for path in &paths {
            if let Some(pinned) = crate::pinned::PinnedParent::open(&self.root, Path::new(path), false)? {
                pinned.remove()?;
            }
            remove_empty_parents(&self.root, path);
        }
        let changes: Vec<DocumentTreeChange<'_>> =
            paths.iter().map(|path| DocumentTreeChange { path, bytes: None }).collect();
        self.commit_paths(&changes, "memory: pages replace the generated entry files")?;
        Ok(())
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

/// Remove the directories a removed file leaves empty, up to the root.
pub(crate) fn remove_empty_parents(root: &Path, path: &str) {
    let mut parent = Path::new(path).parent();
    while let Some(directory) = parent.filter(|directory| !directory.as_os_str().is_empty()) {
        // It refuses a directory that still holds anything.
        if std::fs::remove_dir(root.join(directory)).is_err() {
            break;
        }
        parent = directory.parent();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let commit = |git: &GitKnowledgeStore, path: &str| {
            std::fs::write(git.root().join(path), b"text\n").unwrap();
            git.commit_paths(&[DocumentTreeChange { path, bytes: Some(b"text\n") }], path).unwrap()
        };
        commit(&git, "before.md");
        let head = std::fs::read_to_string(git.git_dir().join("refs/heads/main")).unwrap();
        for lock in ["index.lock", "refs/heads/main.lock"] { std::fs::write(git.git_dir().join(lock), b"").unwrap(); }
        std::fs::write(git.git_dir().join("index"), b"half").unwrap();
        let git = GitKnowledgeStore::open(root.join("knowledge")).unwrap();
        assert_eq!(std::fs::read_to_string(git.git_dir().join("refs/heads/main")).unwrap(), head);
        assert!(git.run_git(&["status", "--porcelain"]).unwrap().is_empty(), "the index differs from the last commit");
        commit(&git, "after.md").unwrap();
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
    fn an_object_pointer_never_follows_a_link_out() -> Result<()> {
        let root = native_root("pointer");
        let git = GitKnowledgeStore::open(root.join("knowledge"))?;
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
    fn the_repository_takes_no_template_and_keeps_its_own_hooks() {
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
                .args(["--exact", "knowledge::tests::the_repository_takes_no_template_and_keeps_its_own_hooks", "--nocapture"])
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
        let git=GitKnowledgeStore::open(root.join("knowledge")).unwrap();
        for relative in ["hooks/pre-commit", "hooks/post-update.sample", "template-extra"] {
            assert!(!git.git_dir().join(relative).exists(),
                "managed Git inherited an ambient template: {relative}");
        }
        git.commit_paths(&[DocumentTreeChange { path: "note.md", bytes: Some(b"text\n") }], "note").unwrap();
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
