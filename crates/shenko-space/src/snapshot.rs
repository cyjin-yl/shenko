use std::fs::{self, File};
use std::io::Write;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use gix_object::tree::EntryKind;

use super::{Exclusions, Id, Revision, pack::Objects};

pub struct Snapshot<'a> {
    objects: Objects<'a>,
    policy: &'a Exclusions,
    commit: gix_object::Commit,
}

impl<'a> Snapshot<'a> {
    pub(crate) fn load(objects: Objects<'a>, policy: &'a Exclusions, id: Revision) -> Result<Self> {
        let commit = objects.commit(id)?;
        Ok(Self {
            objects,
            policy,
            commit,
        })
    }

    pub fn commit(&self) -> &gix_object::Commit {
        &self.commit
    }

    pub fn parent(&self) -> Option<Revision> {
        self.commit.parents.first().copied().map(Revision)
    }

    pub(crate) fn tree(&self) -> Id {
        self.commit.tree
    }

    /// 按需读取一个文件，每次只解码一个 blob。返回错误时丢弃输出。
    pub fn read(&self, path: &str, out: &mut dyn Write) -> Result<()> {
        ensure!(!self.policy.excludes(path)?, "路径已排除");
        let node = self
            .objects
            .lookup(self.tree(), path)?
            .context("文件不存在")?;
        ensure!(node.kind != EntryKind::Tree, "不能按文件读取目录");
        self.objects.stream(self.tree(), path, node, out)
    }

    pub(crate) fn verify(&self) -> Result<()> {
        self.walk(self.tree(), "", None)
    }

    /// 只暴露完整写入的私有临时副本。宿主向 guest 授权时仍须授予只读句柄。
    #[cfg(unix)]
    pub fn materialize(&self) -> Result<Materialized> {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let result = Materialized(dir);
        self.walk(self.tree(), "", Some(result.path()))?;
        Ok(result)
    }

    fn walk(&self, tree: Id, prefix: &str, target: Option<&Path>) -> Result<()> {
        for (name, node) in self.objects.directory(tree)? {
            if prefix.is_empty() && name == ".shenko" {
                continue;
            }
            let path = format!("{prefix}/{name}");
            if self.policy.excludes(&path)? {
                continue;
            }
            let dest = target.map(|dir| dir.join(&name));
            if node.kind == EntryKind::Tree {
                if let Some(dir) = &dest {
                    fs::create_dir(dir)?;
                }
                self.walk(node.id, &path, dest.as_deref())?;
            } else if let Some(file) = dest {
                let mut output = File::create_new(file)?;
                self.objects.stream(self.tree(), &path, node, &mut output)?;
                #[cfg(unix)]
                readonly(&output, node.kind == EntryKind::BlobExecutable)?;
            } else {
                self.objects
                    .stream(self.tree(), &path, node, &mut std::io::sink())?;
            }
        }
        #[cfg(unix)]
        if let Some(dir) = target {
            readonly(&File::open(dir)?, true)?;
        }
        Ok(())
    }
}

#[cfg(unix)]
fn readonly(file: &File, executable: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(fs::Permissions::from_mode(if executable {
        0o500
    } else {
        0o400
    }))?;
    Ok(())
}

pub struct Materialized(tempfile::TempDir);

impl Materialized {
    pub fn path(&self) -> &Path {
        self.0.path()
    }
}

#[cfg(unix)]
impl Drop for Materialized {
    fn drop(&mut self) {
        use rustix::fs::{Mode, OFlags, open};
        use std::os::unix::fs::PermissionsExt;
        // 仅临时副本的目录需要恢复写权限，供 TempDir 清理。
        fn unlock(dir: &Path) -> std::io::Result<()> {
            let handle = File::from(open(
                dir,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW,
                Mode::empty(),
            )?);
            handle.set_permissions(fs::Permissions::from_mode(0o700))?;
            for item in fs::read_dir(dir)? {
                let item = item?;
                if item.file_type()?.is_dir() {
                    unlock(&item.path())?;
                }
            }
            Ok(())
        }
        let _ = unlock(self.path());
    }
}
