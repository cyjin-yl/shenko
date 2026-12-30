use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Write};

use anyhow::{Context, Result, ensure};
use gix_object::{
    Kind, Tree, TreeRef, WriteTo,
    tree::{Entry, EntryKind},
};

use super::{
    HASH, Id,
    pack::{Batch, Objects},
    policy,
};

const CHUNK: usize = 1024 * 1024;
const LARGE: u64 = 4 * CHUNK as u64;

#[derive(Clone, Copy)]
pub(crate) struct Node {
    pub kind: EntryKind,
    pub id: Id,
}

type Directory = BTreeMap<String, Node>;

impl Objects<'_> {
    pub fn directory(&self, id: Id) -> Result<Directory> {
        let bytes = self.get(id, Kind::Tree)?;
        let mut dir = Directory::new();
        for entry in TreeRef::from_bytes(&bytes, HASH)?.entries {
            let name = std::str::from_utf8(entry.filename)?;
            policy::component(name)?;
            ensure!(
                entry.mode.is_tree() || entry.mode.is_blob(),
                "不支持链接或子模块"
            );
            let node = Node {
                kind: entry.mode.kind(),
                id: entry.oid.to_owned(),
            };
            ensure!(
                dir.insert(name.to_owned(), node).is_none(),
                "树中有重名条目"
            );
        }
        Ok(dir)
    }

    pub fn lookup(&self, root: Id, path: &str) -> Result<Option<Node>> {
        let mut node = Node {
            kind: EntryKind::Tree,
            id: root,
        };
        for name in path[1..].split('/') {
            ensure!(node.kind == EntryKind::Tree, "路径经过普通文件");
            let Some(child) = self.directory(node.id)?.remove(name) else {
                return Ok(None);
            };
            node = child;
        }
        Ok(Some(node))
    }

    pub fn stream(&self, root: Id, path: &str, node: Node, out: &mut dyn Write) -> Result<()> {
        let data = self.get(node.id, Kind::Blob)?;
        if data.starts_with(b"shenko-large-v1 ")
            && let Some(chunks) = self.lookup(root, &format!("/.shenko/large{path}"))?
        {
            ensure!(data == pointer(chunks.id).as_bytes(), "分块指针不符");
            let parts = self.directory(chunks.id)?;
            let count = parts.len();
            ensure!(count > 4, "分块树不完整");
            for (i, (name, part)) in parts.into_iter().enumerate() {
                ensure!(name == format!("{i:016x}"), "分块序号不连续");
                let bytes = self.get(part.id, Kind::Blob)?;
                ensure!(
                    bytes.len() == CHUNK || (i + 1 == count && (1..CHUNK).contains(&bytes.len())),
                    "分块长度错误"
                );
                out.write_all(&bytes)?;
            }
        } else {
            out.write_all(&data)?;
        }
        Ok(())
    }
}

fn pointer(id: Id) -> String {
    format!("shenko-large-v1 {id}\n")
}

/// 只保存本批变更路径，同一目录只编写一次。
#[derive(Default)]
pub(crate) struct Edits(BTreeMap<String, Edit>);

enum Edit {
    Replace(Option<Node>),
    Children(Edits),
}

impl Edits {
    fn insert(&mut self, path: &str, value: Option<Node>) -> Result<()> {
        let mut dir = self;
        let mut parts = path[1..].split('/').peekable();
        while let Some(name) = parts.next() {
            if parts.peek().is_none() {
                ensure!(
                    dir.0
                        .insert(name.to_owned(), Edit::Replace(value))
                        .is_none(),
                    "重复或冲突的变更路径"
                );
                break;
            }
            let edit = dir
                .0
                .entry(name.to_owned())
                .or_insert_with(|| Edit::Children(Edits::default()));
            let Edit::Children(children) = edit else {
                anyhow::bail!("变更路径互相覆盖")
            };
            dir = children;
        }
        Ok(())
    }

    pub fn remove(&mut self, path: &str) -> Result<()> {
        self.insert(path, None)?;
        self.insert(&format!("/.shenko/large{path}"), None)
    }

    pub fn capture(&mut self, batch: &mut Batch<'_>, root: &File, path: &str) -> Result<()> {
        let mut file = policy::open(root, path)?;
        let before = policy::identity(&file)?;
        let (len, _, _, executable) = before;
        let mut remaining = len;
        let mut parts = Directory::new();
        let mut overlap = Vec::new();
        let (blob, chunks) = loop {
            let size = if len > LARGE {
                remaining.min(CHUNK as u64)
            } else {
                len
            };
            let mut buf = vec![0; size as usize];
            file.read_exact(&mut buf)?;
            // 即使私钥被改名，发现 PEM / OpenSSH 私钥头也要放弃整笔事务。
            overlap.extend_from_slice(&buf);
            ensure!(
                !overlap
                    .windows(b"PRIVATE KEY-----".len())
                    .any(|w| w == b"PRIVATE KEY-----"),
                "拒绝提交私钥"
            );
            overlap.drain(..overlap.len().saturating_sub(16));
            let id = batch.put(Kind::Blob, &buf)?;
            if len <= LARGE {
                break (id, None);
            }
            parts.insert(
                format!("{:016x}", parts.len()),
                Node {
                    kind: EntryKind::Blob,
                    id,
                },
            );
            remaining -= size;
            if remaining == 0 {
                let tree = batch.tree(parts)?;
                let id = batch.put(Kind::Blob, pointer(tree).as_bytes())?;
                break (
                    id,
                    Some(Node {
                        kind: EntryKind::Tree,
                        id: tree,
                    }),
                );
            }
        };
        ensure!(policy::identity(&file)? == before, "读取期间文件发生变化");
        let kind = if executable {
            EntryKind::BlobExecutable
        } else {
            EntryKind::Blob
        };
        self.insert(path, Some(Node { kind, id: blob }))?;
        self.insert(&format!("/.shenko/large{path}"), chunks)
    }

    pub fn apply(self, batch: &mut Batch<'_>, base: Option<Id>) -> Result<Option<Id>> {
        if self.0.is_empty() {
            return Ok(base);
        }
        let mut dir = match base {
            Some(id) => batch.objects.directory(id)?,
            None => Directory::new(),
        };
        for (name, edit) in self.0 {
            let old = dir.remove(&name);
            let next = match edit {
                Edit::Replace(node) => node,
                Edit::Children(edits) => {
                    let prior = old
                        .map(|node| {
                            ensure!(node.kind == EntryKind::Tree, "父路径不是目录");
                            Ok::<_, anyhow::Error>(node.id)
                        })
                        .transpose()?;
                    edits.apply(batch, prior)?.map(|id| Node {
                        kind: EntryKind::Tree,
                        id,
                    })
                }
            };
            if let Some(entry) = next {
                dir.insert(name, entry);
            }
        }
        if dir.is_empty() {
            Ok(None)
        } else {
            Ok(Some(batch.tree(dir)?))
        }
    }
}

impl Batch<'_> {
    pub fn tree(&mut self, dir: Directory) -> Result<Id> {
        let mut entries: Vec<_> = dir
            .into_iter()
            .map(|(name, node)| Entry {
                mode: node.kind.into(),
                filename: name.into(),
                oid: node.id,
            })
            .collect();
        entries.sort_unstable();
        let mut buf = Vec::new();
        Tree { entries }
            .write_to(&mut buf)
            .context("编码 Git tree")?;
        self.put(Kind::Tree, &buf)
    }
}
