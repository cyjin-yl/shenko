//! Decision 0015 的空间版本库。宿主负责初始化并独占管理 SHA-1 memory-git，
//! 传入独立于元数据的受管挂载根。这里不修改实时文件、已发布 main 或账本。
//! 空间头以 tail.db 为准，调用外部 Git、交接及正常退出前必须 flush。
#![forbid(unsafe_code)]

mod pack;
mod policy;
mod snapshot;
mod tree;

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use gix_hash::ObjectId as Id;
use gix_object::{CommitRef, Kind};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};

use pack::{Batch, Objects};
pub use policy::Exclusions;
pub use snapshot::{Materialized, Snapshot};
use tree::Edits;

const HASH: gix_hash::Kind = gix_hash::Kind::Sha1;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Revision(Id);

impl std::fmt::Display for Revision {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

/// 由宿主提供的运行事实。不要在字段里传递文件内容或凭据。
pub struct Provenance<'a> {
    pub author: &'a str,
    pub unix_seconds: u64,
    pub reason: &'a str,
    pub run: &'a str,
}

pub enum Change<'a> {
    Capture(&'a str),
    Remove(&'a str),
}

#[derive(Debug)]
pub struct Outcome {
    /// 未发生内容变化时为 None，原头不动。
    pub appended: Option<Revision>,
    pub excluded: Vec<String>,
    pub pack_bytes: u64,
    /// 达到批量阈值，宿主应调度 flush。失败可重试，无需重复提交。
    pub flush_due: bool,
}

pub struct Space {
    db: Connection,
    git: PathBuf,
    disk: gix_odb::Handle,
    policy: Exclusions,
}

fn head(db: &Connection) -> Result<Option<Revision>> {
    let id: Option<Vec<u8>> = db
        .query_row("SELECT oid FROM heads WHERE name='space'", [], |r| r.get(0))
        .optional()?;
    id.map(|bytes| Ok(Revision(Id::try_from(bytes.as_slice())?)))
        .transpose()
}

impl Space {
    /// data、memory-git 和 space 均为宿主私有目录，不可交给 guest 写入。
    pub fn open(data: &Path, policy: Exclusions) -> Result<Self> {
        let git = data.join("memory-git");
        ensure!(
            git.join("HEAD").is_file()
                && git.join("refs/heads").is_dir()
                && git.join("objects/pack").is_dir(),
            "需要已初始化的 memory-git"
        );
        let disk = gix_odb::at(git.join("objects"), HASH)?;
        let state = data.join("space");
        fs::create_dir_all(&state)?;
        let db = Connection::open(state.join("tail.db"))?;
        db.execute_batch("
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=FULL;
            PRAGMA foreign_keys=ON;
            CREATE TABLE IF NOT EXISTS heads(name TEXT PRIMARY KEY, oid BLOB NOT NULL, dirty INTEGER NOT NULL);
            CREATE TABLE IF NOT EXISTS tail(seq INTEGER PRIMARY KEY, committed BLOB UNIQUE NOT NULL, pack BLOB NOT NULL);
            CREATE TABLE IF NOT EXISTS locations(oid BLOB PRIMARY KEY, seq INTEGER NOT NULL REFERENCES tail ON DELETE CASCADE, offset INTEGER NOT NULL) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS by_pack ON locations(seq);
            CREATE TABLE IF NOT EXISTS pending(oid BLOB PRIMARY KEY, owned INTEGER NOT NULL);
        ")?;
        if head(&db)?.is_none() {
            ensure!(
                !git.join("refs/heads/space").try_exists()?,
                "空间头存在，尾部数据库丢失"
            );
            if git.join("packed-refs").try_exists()? {
                ensure!(
                    !fs::read_to_string(git.join("packed-refs"))?
                        .lines()
                        .any(|s| s.ends_with(" refs/heads/space")),
                    "已打包的空间头存在"
                );
            }
        }
        Ok(Self {
            db,
            git,
            disk,
            policy,
        })
    }

    pub fn head(&self) -> Result<Option<Revision>> {
        head(&self.db)
    }

    pub fn snapshot(&self, revision: Revision) -> Result<Snapshot<'_>> {
        Snapshot::load(
            Objects {
                db: &self.db,
                disk: &self.disk,
            },
            &self.policy,
            revision,
        )
    }

    /// 仅接收调用者已记录的变更路径，不扫描挂载。expected 在写事务中核对。
    pub fn commit(
        &mut self,
        expected: Option<Revision>,
        root: &File,
        changes: &[Change<'_>],
        info: Provenance<'_>,
    ) -> Result<Outcome> {
        self.append(expected, None, info, |batch, edits, policy, excluded| {
            for change in changes {
                let &(Change::Capture(path) | Change::Remove(path)) = change;
                if policy.excludes(path)? {
                    excluded.push(path.to_owned());
                    continue;
                }
                match change {
                    Change::Capture(_) => edits.capture(batch, root, path)?,
                    Change::Remove(_) => edits.remove(path)?,
                }
            }
            Ok(())
        })
    }

    /// 仅恢复版本树，既不覆盖实时目录，也不发布 /memory。恢复前验证所有可见文件。
    pub fn restore(
        &mut self,
        expected: Revision,
        from: Revision,
        info: Provenance<'_>,
    ) -> Result<Outcome> {
        self.append(Some(expected), Some(from), info, |_, _, _, _| Ok(()))
    }

    fn append(
        &mut self,
        expected: Option<Revision>,
        from: Option<Revision>,
        info: Provenance<'_>,
        stage: impl FnOnce(&mut Batch<'_>, &mut Edits, &Exclusions, &mut Vec<String>) -> Result<()>,
    ) -> Result<Outcome> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        ensure!(head(&tx)? == expected, "空间头已改变");
        let mut batch = Batch::new(Objects {
            db: &tx,
            disk: &self.disk,
        });
        let current = expected
            .map(|id| batch.objects.commit(id).map(|commit| commit.tree))
            .transpose()?;
        let base = match from {
            Some(id) => {
                let old = Snapshot::load(
                    Objects {
                        db: &tx,
                        disk: &self.disk,
                    },
                    &self.policy,
                    id,
                )?;
                old.verify()?;
                Some(old.tree())
            }
            None => current,
        };
        let mut edits = Edits::default();
        let mut excluded = Vec::new();
        stage(&mut batch, &mut edits, &self.policy, &mut excluded)?;
        // 新增排除项也必须从继承或恢复的树中去掉。以前的历史只能走专门的擦除流程。
        if let Some(root) = base {
            for path in &self.policy.extra {
                if batch.objects.lookup(root, path)?.is_some() {
                    edits.remove(path)?;
                    excluded.push(path.clone());
                }
            }
        }
        excluded.sort();
        excluded.dedup();
        let tree = edits.apply(&mut batch, base)?;
        let mut result = Outcome {
            appended: None,
            excluded,
            pack_bytes: 0,
            flush_due: false,
        };
        if tree == current || (tree.is_none() && current.is_some_and(|id| id.is_empty_tree())) {
            return Ok(result);
        }
        let tree = match tree {
            Some(id) => id,
            None => batch.tree(Default::default())?,
        };
        let raw = info.encode(tree, expected, from, &result.excluded)?;
        let id = batch.put(Kind::Commit, &raw)?;
        result.pack_bytes = batch.append(id, &self.git.join("objects/pack"))?;
        tx.execute(
            "INSERT OR REPLACE INTO heads VALUES('space',?,1)",
            [id.as_slice()],
        )?;
        result.flush_due = tx.query_row(
            "SELECT count(*) >= 2000 OR coalesce(sum(length(pack)),0) >= 8388608 OR EXISTS(SELECT 1 FROM pending) FROM tail", [], |r| r.get(0),
        )?;
        tx.commit()?;
        result.appended = Some(Revision(id));
        Ok(result)
    }

    /// 先持久化 pack 和索引，再原子替换本库独占的 ref，最后清空尾部。
    /// 任一步失败都保留 SQLite 权威头和待刷行。重复执行不改变历史。
    pub fn flush(&mut self) -> Result<()> {
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let dirty: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM heads WHERE name='space' AND dirty)",
            [],
            |r| r.get(0),
        )?;
        if !dirty {
            return Ok(());
        }
        let id = head(&tx)?.context("空间头丢失")?;
        let pack_dir = self.git.join("objects/pack");
        pack::verify_pending(&tx, &pack_dir)?;
        pack::flush_rows(&tx, &pack_dir)?;
        let disk = gix_odb::at(self.git.join("objects"), HASH)?;
        let disk_only = Objects {
            db: &tx,
            disk: &disk,
        };
        tx.execute("DELETE FROM tail", [])?;
        disk_only.commit(id)?;
        let refs = self.git.join("refs/heads");
        let mut temp = tempfile::NamedTempFile::new_in(&refs)?;
        writeln!(temp, "{id}")?;
        temp.as_file().sync_all()?;
        temp.persist(refs.join("space"))?;
        File::open(refs)?.sync_all()?;
        pack::release(&tx, &pack_dir)?;
        tx.execute("UPDATE heads SET dirty=0 WHERE name='space'", [])?;
        tx.commit()?;
        self.disk = disk;
        Ok(())
    }
}

impl Objects<'_> {
    fn commit(&self, id: Revision) -> Result<gix_object::Commit> {
        let bytes = self.get(id.0, Kind::Commit)?;
        Ok(CommitRef::from_bytes(&bytes, HASH)?.into_owned()?)
    }
}

impl Provenance<'_> {
    fn encode(
        self,
        tree: Id,
        parent: Option<Revision>,
        restored: Option<Revision>,
        excluded: &[String],
    ) -> Result<Vec<u8>> {
        for field in [self.author, self.reason, self.run] {
            ensure!(
                !field.trim().is_empty() && !field.chars().any(char::is_control),
                "非法提交元数据"
            );
        }
        ensure!(!self.author.contains(['<', '>']), "非法作者");
        let signature = format!(
            "{} <space@localhost> {} +0000",
            self.author, self.unix_seconds
        );
        let mut raw = Vec::new();
        writeln!(raw, "tree {tree}")?;
        if let Some(id) = parent {
            writeln!(raw, "parent {id}")?;
        }
        writeln!(
            raw,
            "author {signature}\ncommitter {signature}\n\n{}\n\nRun: {}",
            self.reason, self.run
        )?;
        if let Some(id) = restored {
            writeln!(raw, "Restored-from: {id}")?;
        }
        for path in excluded {
            writeln!(raw, "Excluded: {path}")?;
        }
        CommitRef::from_bytes(&raw, HASH)?.into_owned()?;
        Ok(raw)
    }
}
