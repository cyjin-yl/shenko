//! 过滤发生在打开文件之前。配置由宿主持有，只允许增加排除项。
use std::collections::BTreeSet;
use std::fs::File;

use anyhow::{Result, ensure};

#[derive(Default)]
pub struct Exclusions {
    pub(crate) extra: BTreeSet<String>,
}

impl Exclusions {
    /// 追加精确的绝对路径及其子树。大小写按宿主路径处理。
    pub fn add(&mut self, path: &str) -> Result<()> {
        if self.excludes(path)? {
            return Ok(());
        }
        // 同时删除父目录和子路径会产生互相覆盖的树编辑。
        let prefix = format!("{path}/");
        self.extra.retain(|entry| !entry.starts_with(&prefix));
        self.extra.insert(path.to_owned());
        Ok(())
    }

    /// 内置规则在任意深度匹配，忽略 ASCII 大小写。无效路径直接拒绝。
    pub fn excludes(&self, path: &str) -> Result<bool> {
        validate(path)?;
        for prefix in &self.extra {
            if path == prefix
                || path
                    .strip_prefix(prefix)
                    .is_some_and(|s| s.starts_with('/'))
            {
                return Ok(true);
            }
        }
        let lower = path.to_ascii_lowercase();
        let mut previous = "";
        for part in lower[1..].split('/') {
            let name = part.trim_end_matches([' ', '.']);
            if matches!(
                name,
                ".ssh"
                    | ".gnupg"
                    | ".aws"
                    | ".kube"
                    | ".netrc"
                    | ".git-credentials"
                    | ".npmrc"
                    | ".pypirc"
                    | ".authinfo"
                    | "keyrings"
                    | "id_rsa"
                    | "id_dsa"
                    | "id_ecdsa"
                    | "id_ed25519"
                    | "id_ed25519_sk"
                    | "id_ecdsa_sk"
            ) || matches!(
                (previous, name),
                (".config", "gh" | "mail" | "gcloud") | (".docker", "config.json")
            ) || name == ".env"
                || name.starts_with(".env.")
                || name.starts_with("id_rsa.")
                || name.starts_with("id_ed25519.")
                || name.starts_with("id_ecdsa.")
                || [".pem", ".key", ".p12", ".pfx", ".ppk"]
                    .iter()
                    .any(|s| name.ends_with(s))
                || name
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .any(|word| {
                        matches!(
                            word.trim_end_matches('s'),
                            "token"
                                | "secret"
                                | "credential"
                                | "passwd"
                                | "password"
                                | "apikey"
                                | "privatekey"
                                | "accesstoken"
                                | "refreshtoken"
                        )
                    })
            {
                return Ok(true);
            }
            previous = name;
        }
        Ok(false)
    }
}

pub(crate) fn component(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && !matches!(name, "." | "..")
            && !name.eq_ignore_ascii_case(".git")
            && !name.contains(['/', '\\', ':'])
            && !name.chars().any(char::is_control),
        "非法路径分量"
    );
    Ok(())
}

pub(crate) fn validate(path: &str) -> Result<()> {
    ensure!(
        path.starts_with('/') && path.len() <= 4096,
        "需要规范的空间绝对路径"
    );
    let mut parts = path[1..].split('/');
    let mount = parts.next().unwrap_or_default();
    component(mount)?;
    ensure!(!mount.eq_ignore_ascii_case(".shenko"), "保留的元数据目录");
    for (depth, name) in parts.enumerate() {
        ensure!(depth < 128, "路径过深");
        component(name)?;
    }
    Ok(())
}

/// root 是调用者已获准的挂载根句柄。每一段都从上一级句柄解析。
#[cfg(unix)]
pub(crate) fn open(root: &File, path: &str) -> Result<File> {
    use rustix::fs::{Mode, OFlags, openat};
    let mut dir = root.try_clone()?;
    let mut names = path[1..].split('/').peekable();
    while let Some(name) = names.next() {
        let mut flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK;
        if names.peek().is_some() {
            flags |= OFlags::DIRECTORY;
        }
        dir = File::from(openat(&dir, name, flags, Mode::empty())?);
    }
    Ok(dir)
}

#[cfg(unix)]
pub(crate) fn identity(file: &File) -> Result<(u64, i64, i64, bool)> {
    use std::os::unix::fs::MetadataExt;
    let m = file.metadata()?;
    ensure!(m.is_file() && m.nlink() == 1, "只接收无硬链接的普通文件");
    Ok((m.len(), m.ctime(), m.ctime_nsec(), m.mode() & 0o111 != 0))
}

#[cfg(not(unix))]
pub(crate) fn open(_: &File, _: &str) -> Result<File> {
    anyhow::bail!("当前平台不支持安全的逐级路径解析")
}

#[cfg(not(unix))]
pub(crate) fn identity(_: &File) -> Result<(u64, i64, i64, bool)> {
    anyhow::bail!("当前平台不支持安全的文件身份验证")
}
