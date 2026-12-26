//! Unified DB-backed subject home store (`<data-dir>/home.sqlite3`).
//!
//! Stores the authoritative state of the subject's `/home` tree in a dedicated
//! SQLite WAL database (`home.sqlite3`) adjacent to `shenko.db`. Using a
//! dedicated SQLite file avoids write-lock contention with `shenko.db` during
//! high-frequency subject loop and ledger transactions while providing atomic
//! cross-process persistence shared by:
//!
//! - WASI `/home` syscalls (`shenko-wasm::p1`), via immediate write-through and
//!   `PRAGMA data_version` change detection;
//! - Host MCP plugins (`shenko-compat-mcp`, e.g. `github`, `mail`);
//! - MicroVM `$HOME` (`plugins/microvm`, mounting the live projection with
//!   `9p cache=none` / `virtiofs` and synchronizing bidirectionally through the
//!   same `home.sqlite3` schema).
//!
//! Per Decision 0015 §8, credential and login paths (`.ssh`, `.config/gh`,
//! `.config/mail`, `.gnupg`, `.aws`, etc.) remain live, durable, and shared
//! across WASI `/home` and MicroVM `$HOME` in `home_files`, while carrying
//! `is_secret_excluded = 1` so immutable version chains and CAS checkpoints
//! exclude their contents and never delete live credentials on restore.

use anyhow::{Context, Result, anyhow, bail, ensure};
use cap_std::fs::Dir;
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Dedicated SQLite filename inside `<data-dir>` (strictly outside `<data-dir>/home`).
pub const HOME_DB_FILENAME: &str = "home.sqlite3";

/// Maximum file payload stored inline in `home_files.content_blob` (16 MiB).
/// Larger artifacts stay on the projection filesystem without blocking SQLite.
pub const MAX_DB_FILE_BYTES: usize = 16 * 1024 * 1024;

const MAX_WALK_DEPTH: usize = 64;
const MAX_WALK_ENTRIES: usize = 200_000;
const META_SECRET_EXCLUDES_KEY: &str = "secret_exclude_prefixes";

/// Default credential/login prefixes under `/home` excluded from immutable
/// checkpoints and version chains per Decision 0015 §8.
pub const DEFAULT_SECRET_EXCLUDE_PREFIXES: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".kube",
    ".netrc",
    ".git-credentials",
    ".npmrc",
    ".pypirc",
    ".docker/config.json",
    ".config/gh",
    ".config/mail",
    ".config/gcloud",
    ".config/shenko/secrets",
    ".local/share/keyrings",
];

/// Internal projection directories or transient staging files skipped during DB sync.
fn is_internal_projection_entry(rel: &str) -> bool {
    if rel == "workspaces" || rel.starts_with("workspaces/") {
        return true;
    }
    let name = rel.rsplit('/').next().unwrap_or(rel);
    name.starts_with(".shenko-proj-") || name.starts_with(".shenko-restore-")
}

/// Normalize a `/home`-relative path into canonical slash-separated form without
/// leading/trailing slashes. Rejects NUL bytes, absolute roots, `.` and `..`.
pub fn normalize_home_rel_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim_matches('/');
    ensure!(
        !trimmed.is_empty() && !trimmed.contains('\0'),
        "HOME_DB_PATH_INVALID: path {raw:?} must be non-empty and NUL-free"
    );
    let mut parts = Vec::new();
    for segment in trimmed.split('/') {
        ensure!(
            !segment.is_empty() && segment != "." && segment != ".." && !segment.contains('\\'),
            "HOME_DB_PATH_INVALID: non-canonical path {raw:?}"
        );
        parts.push(segment);
    }
    Ok(parts.join("/"))
}

/// Normalize a `Path` relative to `/home` into a canonical UTF-8 key.
pub fn normalize_rel_from_path(rel: &Path) -> Result<Option<String>> {
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(seg) => {
                let s = seg.to_str().ok_or_else(|| {
                    anyhow!("HOME_DB_PATH_INVALID: non-UTF-8 path component {:?}", seg)
                })?;
                ensure!(
                    !s.is_empty() && !s.contains('\0') && !s.contains('/') && !s.contains('\\'),
                    "HOME_DB_PATH_INVALID: invalid component {s:?}"
                );
                parts.push(s);
            }
            other => bail!("HOME_DB_PATH_INVALID: unsupported path component {other:?}"),
        }
    }
    if parts.is_empty() {
        return Ok(None);
    }
    Ok(Some(parts.join("/")))
}

fn matches_prefix(rel: &str, prefix: &str) -> bool {
    let rel = rel.trim_matches('/');
    let prefix = prefix.trim_matches('/');
    if rel.is_empty() || prefix.is_empty() {
        return false;
    }
    rel == prefix || rel.starts_with(&format!("{prefix}/"))
}

/// Whether `rel` (relative to `/home`) matches the default Decision 0015 §8
/// secret/credential exclusion list.
pub fn is_secret_excluded_path(rel: &str) -> bool {
    DEFAULT_SECRET_EXCLUDE_PREFIXES
        .iter()
        .any(|prefix| matches_prefix(rel, prefix))
}

/// Whether `rel` matches either the default or subject-extended secret
/// exclusion list.
pub fn is_secret_excluded_with_custom(rel: &str, custom_prefixes: &[String]) -> bool {
    is_secret_excluded_path(rel)
        || custom_prefixes
            .iter()
            .any(|prefix| matches_prefix(rel, prefix))
}

/// Derive `<data-dir>/home.sqlite3` when `home_dir` is a managed `<data-dir>/home`.
pub fn default_home_db_path(home_dir: &Path) -> Option<PathBuf> {
    if home_dir.file_name() != Some(OsStr::new("home")) {
        return None;
    }
    home_dir.parent().map(|parent| parent.join(HOME_DB_FILENAME))
}

/// Entry kind persisted in `home_files`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HomeFileKind {
    File,
    Dir,
    Symlink,
}

impl HomeFileKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "file",
            Self::Dir => "dir",
            Self::Symlink => "symlink",
        }
    }

    fn parse(raw: &str) -> Result<Self> {
        match raw {
            "file" => Ok(Self::File),
            "dir" => Ok(Self::Dir),
            "symlink" => Ok(Self::Symlink),
            other => bail!("HOME_DB_CORRUPT: unknown home_files kind {other:?}"),
        }
    }
}

/// One row from `home_files`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeFileEntry {
    pub path: String,
    pub kind: HomeFileKind,
    pub mode: u32,
    pub mtime_ms: i64,
    pub size: u64,
    pub content_sha256: String,
    pub content_blob: Option<Vec<u8>>,
    pub is_secret_excluded: bool,
    pub updated_at_ms: i64,
}

/// Summary of one bidirectional sync between `home.sqlite3` and `<data-dir>/home`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HomeSyncReport {
    pub pulled_to_disk: usize,
    pub pushed_to_db: usize,
    pub deleted_from_disk: usize,
    pub deleted_from_db: usize,
}

#[derive(Debug, Clone)]
struct ProjRow {
    kind: HomeFileKind,
    mode: u32,
    mtime_ms: i64,
    size: u64,
    content_sha256: String,
    projected_at_ms: i64,
}

#[derive(Debug, Clone)]
struct DiskEntry {
    kind: HomeFileKind,
    mode: u32,
    mtime_ms: i64,
    size: u64,
}

/// SQLite-backed authoritative store for the subject's unified `/home`.
pub struct HomeDb {
    path: PathBuf,
    conn: Connection,
}

impl HomeDb {
    /// Open or create `<data-dir>/home.sqlite3` in WAL mode.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create parent dir for {}", path.display()))?;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            ensure!(!path.is_symlink(), "refusing symlink home database");
            let file = std::fs::OpenOptions::new()
                .create(true).append(true).mode(0o600).open(&path)?;
            if file.metadata()?.permissions().mode() & 0o077 != 0 {
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
            }
        }
        let conn = Connection::open(&path)
            .with_context(|| format!("open home db {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000_i64)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        init_schema(&conn)?;
        Ok(Self { path, conn })
    }

    /// Open an existing `home.sqlite3` read-only without creating or mutating it.
    pub fn open_existing_readonly(path: impl AsRef<Path>) -> Result<Option<Self>> {
        let path = path.as_ref().to_path_buf();
        if !path.try_exists()? {
            return Ok(None);
        }
        ensure!(path.is_file() && !path.is_symlink(), "invalid home database");
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("open home db read-only {}", path.display()))?;
        conn.pragma_update(None, "busy_timeout", 5000_i64)?;
        Ok(Some(Self { path, conn }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Fast cross-connection change counter (`PRAGMA data_version`).
    pub fn data_version(&self) -> Result<i64> {
        self.conn
            .pragma_query_value(None, "data_version", |row| row.get(0))
            .context("query home.sqlite3 data_version")
    }

    /// Read subject-extended secret exclusion prefixes stored in `home_meta`.
    pub fn secret_exclude_prefixes(&self) -> Result<Vec<String>> {
        read_custom_excludes(&self.conn)
    }

    /// Persist an additional secret exclusion prefix under `/home` (Decision 0015 §8).
    pub fn add_secret_exclude_prefix(&mut self, prefix: &str) -> Result<()> {
        let normalized = normalize_home_rel_path(prefix)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut prefixes = read_custom_excludes(&tx)?;
        if !prefixes.iter().any(|existing| existing == &normalized) {
            prefixes.push(normalized.clone());
            prefixes.sort();
            let encoded = serde_json::to_string(&prefixes)?;
            tx.execute(
                "INSERT INTO home_meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![META_SECRET_EXCLUDES_KEY, encoded],
            )?;
        }
        // Re-tag any existing rows matching the new prefix.
        tx.execute(
            "UPDATE home_files SET is_secret_excluded = 1
             WHERE path = ?1 OR (path >= ?1 || '/' AND path < ?1 || '0')",
            params![normalized],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Insert or update a regular file directly in `home_files`.
    pub fn put_file(&mut self, rel: &str, content: &[u8], mode: u32, mtime_ms: i64) -> Result<()> {
        let rel = normalize_home_rel_path(rel)?;
        ensure!(
            content.len() <= MAX_DB_FILE_BYTES,
            "HOME_DB_FILE_TOO_LARGE: {rel:?} is {} bytes (max {MAX_DB_FILE_BYTES})",
            content.len()
        );
        let now = now_unix_ms();
        let sha = sha256_hex(content);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let custom = read_custom_excludes(&tx)?;
        ensure_parent_dirs_in_tx(&tx, &rel, now, &custom)?;
        let secret = i64::from(is_secret_excluded_with_custom(&rel, &custom));
        tx.execute(
            "INSERT INTO home_files
                (path, kind, mode, mtime_ms, size, content_sha256, content_blob, is_secret_excluded, updated_at_ms)
             VALUES (?1, 'file', ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(path) DO UPDATE SET
                kind = excluded.kind,
                mode = excluded.mode,
                mtime_ms = excluded.mtime_ms,
                size = excluded.size,
                content_sha256 = excluded.content_sha256,
                content_blob = excluded.content_blob,
                is_secret_excluded = excluded.is_secret_excluded,
                updated_at_ms = excluded.updated_at_ms",
            params![
                rel,
                i64::from(mode & 0o777),
                mtime_ms,
                content.len() as i64,
                sha,
                content,
                secret,
                now
            ],
        )?;
        tx.execute("DELETE FROM home_tombstones WHERE path = ?1", params![rel])?;
        tx.commit()?;
        Ok(())
    }

    /// Insert or update a directory directly in `home_files`.
    pub fn put_dir(&mut self, rel: &str, mode: u32, mtime_ms: i64) -> Result<()> {
        let rel = normalize_home_rel_path(rel)?;
        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let custom = read_custom_excludes(&tx)?;
        ensure_parent_dirs_in_tx(&tx, &rel, now, &custom)?;
        let secret = i64::from(is_secret_excluded_with_custom(&rel, &custom));
        tx.execute(
            "INSERT INTO home_files
                (path, kind, mode, mtime_ms, size, content_sha256, content_blob, is_secret_excluded, updated_at_ms)
             VALUES (?1, 'dir', ?2, ?3, 0, '', NULL, ?4, ?5)
             ON CONFLICT(path) DO UPDATE SET
                kind = excluded.kind,
                mode = excluded.mode,
                mtime_ms = excluded.mtime_ms,
                size = 0,
                content_sha256 = '',
                content_blob = NULL,
                is_secret_excluded = excluded.is_secret_excluded,
                updated_at_ms = excluded.updated_at_ms",
            params![rel, i64::from(mode & 0o777), mtime_ms, secret, now],
        )?;
        tx.execute("DELETE FROM home_tombstones WHERE path = ?1", params![rel])?;
        tx.commit()?;
        Ok(())
    }

    /// Insert or update a symbolic link directly in `home_files`.
    pub fn put_symlink(&mut self, rel: &str, target: &str, mtime_ms: i64) -> Result<()> {
        let rel = normalize_home_rel_path(rel)?;
        let now = now_unix_ms();
        let target_bytes = target.as_bytes();
        let sha = sha256_hex(target_bytes);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let custom = read_custom_excludes(&tx)?;
        ensure_parent_dirs_in_tx(&tx, &rel, now, &custom)?;
        let secret = i64::from(is_secret_excluded_with_custom(&rel, &custom));
        tx.execute(
            "INSERT INTO home_files
                (path, kind, mode, mtime_ms, size, content_sha256, content_blob, is_secret_excluded, updated_at_ms)
             VALUES (?1, 'symlink', 511, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(path) DO UPDATE SET
                kind = excluded.kind,
                mode = 511,
                mtime_ms = excluded.mtime_ms,
                size = excluded.size,
                content_sha256 = excluded.content_sha256,
                content_blob = excluded.content_blob,
                is_secret_excluded = excluded.is_secret_excluded,
                updated_at_ms = excluded.updated_at_ms",
            params![rel, mtime_ms, target_bytes.len() as i64, sha, target_bytes, secret, now],
        )?;
        tx.execute("DELETE FROM home_tombstones WHERE path = ?1", params![rel])?;
        tx.commit()?;
        Ok(())
    }

    /// Delete `rel` (and any descendants if directory) from `home_files` and record tombstones.
    pub fn delete_path(&mut self, rel: &str) -> Result<()> {
        let rel = normalize_home_rel_path(rel)?;
        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut to_tombstone = vec![rel.clone()];
        {
            let mut stmt = tx.prepare("SELECT path FROM home_files WHERE path >= ?1 || '/' AND path < ?1 || '0'")?;
            let rows = stmt.query_map(params![rel], |row| row.get::<_, String>(0))?;
            for row in rows {
                to_tombstone.push(row?);
            }
        }
        tx.execute(
            "DELETE FROM home_files WHERE path = ?1 OR (path >= ?1 || '/' AND path < ?1 || '0')",
            params![rel],
        )?;
        // 保留投影基线，下一次同步才能区分数据库删除和磁盘新写入。
        for dead in to_tombstone {
            tx.execute(
                "INSERT INTO home_tombstones (path, deleted_at_ms) VALUES (?1, ?2)
                 ON CONFLICT(path) DO UPDATE SET deleted_at_ms = excluded.deleted_at_ms",
                params![dead, now],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Fetch a single row from `home_files`.
    pub fn get(&self, rel: &str) -> Result<Option<HomeFileEntry>> {
        let rel = normalize_home_rel_path(rel)?;
        self.conn
            .query_row(
                "SELECT path, kind, mode, mtime_ms, size, content_sha256, content_blob,
                        is_secret_excluded, updated_at_ms
                 FROM home_files WHERE path = ?1",
                params![rel],
                row_to_entry,
            )
            .optional()
            .context("query home_files entry")
    }

    /// List every row currently in `home_files`, ordered by path.
    pub fn list(&self) -> Result<Vec<HomeFileEntry>> {
        let mut stmt = self.conn.prepare(
            "SELECT path, kind, mode, mtime_ms, size, content_sha256, content_blob,
                    is_secret_excluded, updated_at_ms
             FROM home_files ORDER BY path ASC",
        )?;
        let rows = stmt.query_map([], row_to_entry)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Write-through hook called by WASI preview1 after mutating a path in `/home`.
    /// Reads the path via an `O_NOFOLLOW` capability walk and atomically updates
    /// both `home_files` and `home_projection_state`.
    pub fn record_disk_entry(&mut self, home_dir: &Path, rel: &str) -> Result<()> {
        let rel = normalize_home_rel_path(rel)?;
        if is_internal_projection_entry(&rel) {
            return Ok(());
        }
        let dir = open_confined_home_dir(home_dir)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some((kind, mode, mtime_ms, size, sha, blob)) = read_disk_payload(&dir, &rel)? else {
            return Ok(());
        };
        let now = now_unix_ms();
        let custom = read_custom_excludes(&tx)?;
        ensure_parent_dirs_in_tx(&tx, &rel, now, &custom)?;
        let secret = i64::from(is_secret_excluded_with_custom(&rel, &custom));
        tx.execute(
            "INSERT INTO home_files
                (path, kind, mode, mtime_ms, size, content_sha256, content_blob, is_secret_excluded, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(path) DO UPDATE SET
                kind = excluded.kind,
                mode = excluded.mode,
                mtime_ms = excluded.mtime_ms,
                size = excluded.size,
                content_sha256 = excluded.content_sha256,
                content_blob = excluded.content_blob,
                is_secret_excluded = excluded.is_secret_excluded,
                updated_at_ms = excluded.updated_at_ms",
            params![
                rel,
                kind.as_str(),
                i64::from(mode & 0o777),
                mtime_ms,
                size as i64,
                sha,
                blob,
                secret,
                now
            ],
        )?;
        tx.execute(
            "INSERT INTO home_projection_state
                (path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(path) DO UPDATE SET
                kind = excluded.kind,
                mode = excluded.mode,
                mtime_ms = excluded.mtime_ms,
                size = excluded.size,
                content_sha256 = excluded.content_sha256,
                projected_at_ms = excluded.projected_at_ms",
            params![rel, kind.as_str(), i64::from(mode & 0o777), mtime_ms, size as i64, sha, now],
        )?;
        tx.execute("DELETE FROM home_tombstones WHERE path = ?1", params![rel])?;
        tx.commit()?;
        Ok(())
    }

    /// Write-through hook called by WASI preview1 after deleting a file or directory.
    pub fn record_disk_delete(&mut self, rel: &str) -> Result<()> {
        let rel = normalize_home_rel_path(rel)?;
        if is_internal_projection_entry(&rel) {
            return Ok(());
        }
        self.delete_path(&rel)
    }

    /// Write-through hook called by WASI preview1 after renaming an entry in `/home`.
    pub fn record_disk_rename(&mut self, home_dir: &Path, old_rel: &str, new_rel: &str) -> Result<()> {
        let old_rel = normalize_home_rel_path(old_rel)?;
        let new_rel = normalize_home_rel_path(new_rel)?;
        if old_rel == new_rel {
            return Ok(());
        }
        let now = now_unix_ms();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let custom = read_custom_excludes(&tx)?;

        let mut moved_entries = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT path, kind, mode, mtime_ms, size, content_sha256, content_blob,
                        is_secret_excluded, updated_at_ms
                 FROM home_files WHERE path = ?1 OR (path >= ?1 || '/' AND path < ?1 || '0') ORDER BY path ASC",
            )?;
            let rows = stmt.query_map(params![old_rel], row_to_entry)?;
            for row in rows {
                moved_entries.push(row?);
            }
        }
        tx.execute(
            "DELETE FROM home_files WHERE path = ?1 OR (path >= ?1 || '/' AND path < ?1 || '0')",
            params![old_rel],
        )?;
        tx.execute(
            "DELETE FROM home_projection_state WHERE path = ?1 OR (path >= ?1 || '/' AND path < ?1 || '0')",
            params![old_rel],
        )?;
        tx.execute(
            "INSERT INTO home_tombstones (path, deleted_at_ms) VALUES (?1, ?2)
             ON CONFLICT(path) DO UPDATE SET deleted_at_ms = excluded.deleted_at_ms",
            params![old_rel, now],
        )?;
        for entry in &moved_entries {
            let suffix = entry.path.strip_prefix(&old_rel).context("invalid home rename prefix")?;
            let mapped = format!("{new_rel}{suffix}");
            ensure_parent_dirs_in_tx(&tx, &mapped, now, &custom)?;
            let secret = i64::from(is_secret_excluded_with_custom(&mapped, &custom));
            tx.execute(
                "INSERT INTO home_files
                    (path, kind, mode, mtime_ms, size, content_sha256, content_blob, is_secret_excluded, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(path) DO UPDATE SET
                    kind = excluded.kind,
                    mode = excluded.mode,
                    mtime_ms = excluded.mtime_ms,
                    size = excluded.size,
                    content_sha256 = excluded.content_sha256,
                    content_blob = excluded.content_blob,
                    is_secret_excluded = excluded.is_secret_excluded,
                    updated_at_ms = excluded.updated_at_ms",
                params![
                    mapped,
                    entry.kind.as_str(),
                    i64::from(entry.mode & 0o777),
                    entry.mtime_ms,
                    entry.size as i64,
                    entry.content_sha256,
                    entry.content_blob,
                    secret,
                    now
                ],
            )?;
            tx.execute(
                "INSERT INTO home_projection_state
                    (path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(path) DO UPDATE SET
                    kind = excluded.kind,
                    mode = excluded.mode,
                    mtime_ms = excluded.mtime_ms,
                    size = excluded.size,
                    content_sha256 = excluded.content_sha256,
                    projected_at_ms = excluded.projected_at_ms",
                params![
                    mapped,
                    entry.kind.as_str(),
                    i64::from(entry.mode & 0o777),
                    entry.mtime_ms,
                    entry.size as i64,
                    entry.content_sha256,
                    now
                ],
            )?;
            tx.execute("DELETE FROM home_tombstones WHERE path = ?1", params![mapped])?;
            if entry.path != old_rel {
                tx.execute(
                    "INSERT INTO home_tombstones (path, deleted_at_ms) VALUES (?1, ?2)
                     ON CONFLICT(path) DO UPDATE SET deleted_at_ms = excluded.deleted_at_ms",
                    params![entry.path, now],
                )?;
            }
        }
        tx.commit()?;
        if moved_entries.is_empty() {
            // Source was not yet indexed; capture the renamed entry directly.
            self.record_disk_entry(home_dir, &new_rel)?;
        }
        Ok(())
    }

    /// Three-way bidirectional sync between authoritative `home.sqlite3` and the
    /// live POSIX projection at `home_dir`. Uses `O_NOFOLLOW` capability handles
    /// so symlinks inside `/home` can never exfiltrate host files.
    pub fn sync_bidirectional(&mut self, home_dir: &Path) -> Result<HomeSyncReport> {
        let dir = open_confined_home_dir(home_dir)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let custom = read_custom_excludes(&tx)?;
        let db_rows = load_all_files(&tx)?;
        let prev_rows = load_all_projection(&tx)?;
        let tombstones = load_all_tombstones(&tx)?;

        let mut disk_entries = BTreeMap::new();
        walk_disk_dir(&dir, "", 0, &mut disk_entries)?;

        let mut all_paths: BTreeSet<String> = BTreeSet::new();
        all_paths.extend(db_rows.keys().cloned());
        all_paths.extend(disk_entries.keys().cloned());
        all_paths.extend(prev_rows.keys().cloned());

        let now = now_unix_ms();
        let mut report = HomeSyncReport::default();

        // Phase 1: directories and creations/updates in parent-before-child order.
        let mut disk_deletes: Vec<String> = Vec::new();
        let mut db_deletes: Vec<String> = Vec::new();

        for path in &all_paths {
            let db = db_rows.get(path);
            let disk = disk_entries.get(path);
            let prev = prev_rows.get(path);
            if disk.is_some_and(|entry| entry.size > MAX_DB_FILE_BYTES as u64) {
                continue;
            }
            let tomb = tombstones.get(path).copied();

            match (db, disk) {
                (Some(db_entry), None) => {
                    let deleted_on_disk =
                        prev.is_some_and(|p| db_entry.updated_at_ms <= p.projected_at_ms
                            && db_entry.content_sha256 == p.content_sha256 && db_entry.kind == p.kind);
                    if deleted_on_disk {
                        db_deletes.push(path.clone());
                    } else {
                        materialize_entry_to_disk(&tx, &dir, db_entry)?;
                        upsert_projection_from_disk(&tx, &dir, path, db_entry, now)?;
                        report.pulled_to_disk += 1;
                    }
                }
                (None, Some(disk_entry)) => {
                    let deleted_in_db = tomb.is_some()
                        && prev.is_some_and(|p| {
                            p.kind == disk_entry.kind
                                && p.size == disk_entry.size
                                && p.mtime_ms == disk_entry.mtime_ms
                        }) && read_disk_payload(&dir, path)?.is_some_and(|payload| {
                            prev.is_some_and(|p| payload.4 == p.content_sha256)
                        });
                    if deleted_in_db {
                        disk_deletes.push(path.clone());
                    } else if let Some((kind, mode, mtime_ms, size, sha, blob)) =
                        read_disk_payload(&dir, path)?
                    {
                        let secret = i64::from(is_secret_excluded_with_custom(path, &custom));
                        tx.execute(
                            "INSERT INTO home_files
                                (path, kind, mode, mtime_ms, size, content_sha256, content_blob, is_secret_excluded, updated_at_ms)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                             ON CONFLICT(path) DO UPDATE SET
                                kind = excluded.kind,
                                mode = excluded.mode,
                                mtime_ms = excluded.mtime_ms,
                                size = excluded.size,
                                content_sha256 = excluded.content_sha256,
                                content_blob = excluded.content_blob,
                                is_secret_excluded = excluded.is_secret_excluded,
                                updated_at_ms = excluded.updated_at_ms",
                            params![
                                path,
                                kind.as_str(),
                                i64::from(mode & 0o777),
                                mtime_ms,
                                size as i64,
                                sha,
                                blob,
                                secret,
                                now
                            ],
                        )?;
                        tx.execute(
                            "INSERT INTO home_projection_state
                                (path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                             ON CONFLICT(path) DO UPDATE SET
                                kind = excluded.kind,
                                mode = excluded.mode,
                                mtime_ms = excluded.mtime_ms,
                                size = excluded.size,
                                content_sha256 = excluded.content_sha256,
                                projected_at_ms = excluded.projected_at_ms",
                            params![path, kind.as_str(), i64::from(mode & 0o777), mtime_ms, size as i64, sha, now],
                        )?;
                        tx.execute("DELETE FROM home_tombstones WHERE path = ?1", params![path])?;
                        report.pushed_to_db += 1;
                    }
                }
                (Some(db_entry), Some(disk_entry)) => {
                    let disk_changed = match prev {
                        None => true,
                        Some(p) => {
                            p.kind != disk_entry.kind
                                || p.size != disk_entry.size
                                || p.mtime_ms != disk_entry.mtime_ms
                                || p.mode != disk_entry.mode
                                || (p.kind != HomeFileKind::Dir
                                    && read_disk_payload(&dir, path)?
                                        .is_none_or(|payload| payload.4 != p.content_sha256))
                        }
                    };
                    let db_changed = match prev {
                        None => true,
                        Some(p) => {
                            db_entry.updated_at_ms > p.projected_at_ms
                                || db_entry.kind != p.kind
                                || db_entry.content_sha256 != p.content_sha256
                                || db_entry.mode != p.mode
                        }
                    };

                    if !disk_changed && !db_changed {
                        continue;
                    }
                    if db_changed && !disk_changed {
                        materialize_entry_to_disk(&tx, &dir, db_entry)?;
                        upsert_projection_from_disk(&tx, &dir, path, db_entry, now)?;
                        report.pulled_to_disk += 1;
                    } else if disk_changed && !db_changed {
                        if let Some((kind, mode, mtime_ms, size, sha, blob)) =
                            read_disk_payload(&dir, path)?
                        {
                            let same = kind == db_entry.kind
                                && mode == db_entry.mode
                                && sha == db_entry.content_sha256;
                            if !same {
                                let secret = i64::from(is_secret_excluded_with_custom(path, &custom));
                                tx.execute(
                                    "UPDATE home_files SET
                                        kind = ?2, mode = ?3, mtime_ms = ?4, size = ?5,
                                        content_sha256 = ?6, content_blob = ?7,
                                        is_secret_excluded = ?8, updated_at_ms = ?9
                                     WHERE path = ?1",
                                    params![
                                        path,
                                        kind.as_str(),
                                        i64::from(mode & 0o777),
                                        mtime_ms,
                                        size as i64,
                                        sha,
                                        blob,
                                        secret,
                                        now
                                    ],
                                )?;
                                report.pushed_to_db += 1;
                            }
                            tx.execute(
                                "INSERT INTO home_projection_state
                                    (path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms)
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                                 ON CONFLICT(path) DO UPDATE SET
                                    kind = excluded.kind,
                                    mode = excluded.mode,
                                    mtime_ms = excluded.mtime_ms,
                                    size = excluded.size,
                                    content_sha256 = excluded.content_sha256,
                                    projected_at_ms = excluded.projected_at_ms",
                                params![path, kind.as_str(), i64::from(mode & 0o777), mtime_ms, size as i64, sha, now],
                            )?;
                        }
                    } else if let Some((kind, mode, mtime_ms, size, sha, blob)) =
                        read_disk_payload(&dir, path)?
                    {
                        if kind == db_entry.kind
                            && mode == db_entry.mode
                            && sha == db_entry.content_sha256
                        {
                            tx.execute(
                                "INSERT INTO home_projection_state
                                    (path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms)
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                                 ON CONFLICT(path) DO UPDATE SET
                                    kind = excluded.kind,
                                    mode = excluded.mode,
                                    mtime_ms = excluded.mtime_ms,
                                    size = excluded.size,
                                    content_sha256 = excluded.content_sha256,
                                    projected_at_ms = excluded.projected_at_ms",
                                params![path, kind.as_str(), i64::from(mode & 0o777), mtime_ms, size as i64, sha, now],
                            )?;
                        } else if mtime_ms > db_entry.mtime_ms {
                            let secret = i64::from(is_secret_excluded_with_custom(path, &custom));
                            tx.execute(
                                "UPDATE home_files SET
                                    kind = ?2, mode = ?3, mtime_ms = ?4, size = ?5,
                                    content_sha256 = ?6, content_blob = ?7,
                                    is_secret_excluded = ?8, updated_at_ms = ?9
                                 WHERE path = ?1",
                                params![
                                    path,
                                    kind.as_str(),
                                    i64::from(mode & 0o777),
                                    mtime_ms,
                                    size as i64,
                                    sha,
                                    blob,
                                    secret,
                                    now
                                ],
                            )?;
                            tx.execute(
                                "INSERT INTO home_projection_state
                                    (path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms)
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                                 ON CONFLICT(path) DO UPDATE SET
                                    kind = excluded.kind,
                                    mode = excluded.mode,
                                    mtime_ms = excluded.mtime_ms,
                                    size = excluded.size,
                                    content_sha256 = excluded.content_sha256,
                                    projected_at_ms = excluded.projected_at_ms",
                                params![path, kind.as_str(), i64::from(mode & 0o777), mtime_ms, size as i64, sha, now],
                            )?;
                            report.pushed_to_db += 1;
                        } else {
                            materialize_entry_to_disk(&tx, &dir, db_entry)?;
                            upsert_projection_from_disk(&tx, &dir, path, db_entry, now)?;
                            report.pulled_to_disk += 1;
                        }
                    }
                }
                (None, None) => {
                    tx.execute("DELETE FROM home_projection_state WHERE path = ?1", params![path])?;
                }
            }
        }

        // Phase 2: apply deletions in deepest-child-first order.
        disk_deletes.sort_by(|a, b| b.matches('/').count().cmp(&a.matches('/').count()).then_with(|| b.cmp(a)));
        for path in disk_deletes {
            remove_disk_entry(&dir, &path)?;
            tx.execute("DELETE FROM home_projection_state WHERE path = ?1", params![path])?;
            report.deleted_from_disk += 1;
        }
        db_deletes.sort_by(|a, b| b.matches('/').count().cmp(&a.matches('/').count()).then_with(|| b.cmp(a)));
        for path in db_deletes {
            tx.execute("DELETE FROM home_files WHERE path = ?1", params![path])?;
            tx.execute("DELETE FROM home_projection_state WHERE path = ?1", params![path])?;
            tx.execute(
                "INSERT INTO home_tombstones (path, deleted_at_ms) VALUES (?1, ?2)
                 ON CONFLICT(path) DO UPDATE SET deleted_at_ms = excluded.deleted_at_ms",
                params![path, now],
            )?;
            report.deleted_from_db += 1;
        }

        tx.commit()?;
        Ok(report)
    }

    /// Fast change-detection hook for WASI preopen reads: checks `PRAGMA data_version`
    /// and only synchronizes if another connection committed to `home.sqlite3`.
    pub fn refresh_projection_if_changed(
        &mut self,
        home_dir: &Path,
        last_data_version: &mut i64,
    ) -> Result<bool> {
        let current = self.data_version()?;
        if current == *last_data_version {
            return Ok(false);
        }
        self.sync_bidirectional(home_dir)?;
        *last_data_version = current;
        Ok(true)
    }

    /// Reconcile `home.sqlite3` after a `HomeCheckpointStore::restore()` rewrites
    /// non-secret paths on disk: non-secret rows match the restored tree while
    /// secret-excluded rows (Decision 0015 §8) are preserved untouched.
    pub fn reconcile_after_restore(&mut self, home_dir: &Path) -> Result<()> {
        let dir = open_confined_home_dir(home_dir)?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let custom = read_custom_excludes(&tx)?;
        let mut disk_entries = BTreeMap::new();
        walk_disk_dir(&dir, "", 0, &mut disk_entries)?;
        let now = now_unix_ms();

        // Remove non-secret DB rows absent from the restored tree.
        let existing = load_all_files(&tx)?;
        for (path, entry) in &existing {
            if entry.is_secret_excluded || is_secret_excluded_with_custom(path, &custom) {
                continue;
            }
            if !disk_entries.contains_key(path) {
                tx.execute("DELETE FROM home_files WHERE path = ?1", params![path])?;
                tx.execute("DELETE FROM home_projection_state WHERE path = ?1", params![path])?;
                tx.execute(
                    "INSERT INTO home_tombstones (path, deleted_at_ms) VALUES (?1, ?2)
                     ON CONFLICT(path) DO UPDATE SET deleted_at_ms = excluded.deleted_at_ms",
                    params![path, now],
                )?;
            }
        }

        // Upsert every restored entry present on disk.
        for path in disk_entries.keys() {
            if let Some((kind, mode, mtime_ms, size, sha, blob)) = read_disk_payload(&dir, path)? {
                let secret = i64::from(is_secret_excluded_with_custom(path, &custom));
                tx.execute(
                    "INSERT INTO home_files
                        (path, kind, mode, mtime_ms, size, content_sha256, content_blob, is_secret_excluded, updated_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                     ON CONFLICT(path) DO UPDATE SET
                        kind = excluded.kind,
                        mode = excluded.mode,
                        mtime_ms = excluded.mtime_ms,
                        size = excluded.size,
                        content_sha256 = excluded.content_sha256,
                        content_blob = excluded.content_blob,
                        is_secret_excluded = excluded.is_secret_excluded,
                        updated_at_ms = excluded.updated_at_ms",
                    params![
                        path,
                        kind.as_str(),
                        i64::from(mode & 0o777),
                        mtime_ms,
                        size as i64,
                        sha,
                        blob,
                        secret,
                        now
                    ],
                )?;
                tx.execute(
                    "INSERT INTO home_projection_state
                        (path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(path) DO UPDATE SET
                        kind = excluded.kind,
                        mode = excluded.mode,
                        mtime_ms = excluded.mtime_ms,
                        size = excluded.size,
                        content_sha256 = excluded.content_sha256,
                        projected_at_ms = excluded.projected_at_ms",
                    params![path, kind.as_str(), i64::from(mode & 0o777), mtime_ms, size as i64, sha, now],
                )?;
                tx.execute("DELETE FROM home_tombstones WHERE path = ?1", params![path])?;
            }
        }

        tx.commit()?;
        Ok(())
    }

    /// Convenience helper for host plugin boundaries: sync `<data-dir>/home.sqlite3`
    /// with `<data-dir>/home` if `<data-dir>/home` is a real non-symlink directory.
    pub fn sync_for_data_dir(data_dir: &Path) -> Result<Option<HomeSyncReport>> {
        let home_dir = data_dir.join("home");
        match std::fs::symlink_metadata(&home_dir) {
            Ok(meta) if meta.file_type().is_dir() => {}
            _ => return Ok(None),
        }
        let mut db = Self::open(data_dir.join(HOME_DB_FILENAME))?;
        Ok(Some(db.sync_bidirectional(&home_dir)?))
    }
}

fn init_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS home_meta (
            key TEXT PRIMARY KEY,
            value TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS home_files (
            path TEXT PRIMARY KEY,
            kind TEXT NOT NULL CHECK(kind IN ('file', 'dir', 'symlink')),
            mode INTEGER NOT NULL DEFAULT 420,
            mtime_ms INTEGER NOT NULL,
            size INTEGER NOT NULL DEFAULT 0,
            content_sha256 TEXT NOT NULL DEFAULT '',
            content_blob BLOB,
            is_secret_excluded INTEGER NOT NULL DEFAULT 0,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_home_files_secret
            ON home_files(is_secret_excluded);
        CREATE INDEX IF NOT EXISTS idx_home_files_updated
            ON home_files(updated_at_ms);
        CREATE TABLE IF NOT EXISTS home_tombstones (
            path TEXT PRIMARY KEY,
            deleted_at_ms INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS home_projection_state (
            path TEXT PRIMARY KEY,
            kind TEXT NOT NULL CHECK(kind IN ('file', 'dir', 'symlink')),
            mode INTEGER NOT NULL DEFAULT 420,
            mtime_ms INTEGER NOT NULL,
            size INTEGER NOT NULL DEFAULT 0,
            content_sha256 TEXT NOT NULL DEFAULT '',
            projected_at_ms INTEGER NOT NULL
        );",
    )
    .context("initialize home.sqlite3 schema")
}

fn read_custom_excludes(conn: &Connection) -> Result<Vec<String>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value FROM home_meta WHERE key = ?1",
            params![META_SECRET_EXCLUDES_KEY],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let parsed: Vec<String> = serde_json::from_str(&raw)?;
    Ok(parsed)
}

fn ensure_parent_dirs_in_tx(
    tx: &Connection,
    rel: &str,
    now: i64,
    custom_excludes: &[String],
) -> Result<()> {
    let mut parts: Vec<&str> = rel.split('/').collect();
    parts.pop();
    let mut prefix = String::new();
    for part in parts {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(part);
        let secret = i64::from(is_secret_excluded_with_custom(&prefix, custom_excludes));
        let mode: i64 = if secret == 1 { 0o700 } else { 0o755 };
        tx.execute(
            "INSERT OR IGNORE INTO home_files
                (path, kind, mode, mtime_ms, size, content_sha256, content_blob, is_secret_excluded, updated_at_ms)
             VALUES (?1, 'dir', ?2, ?3, 0, '', NULL, ?4, ?5)",
            params![prefix, mode, now, secret, now],
        )?;
        tx.execute("DELETE FROM home_tombstones WHERE path = ?1", params![prefix])?;
    }
    Ok(())
}

fn row_to_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<HomeFileEntry> {
    let kind_str: String = row.get(1)?;
    let kind = HomeFileKind::parse(&kind_str).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(
            1,
            rusqlite::types::Type::Text,
            err.into(),
        )
    })?;
    let mode: i64 = row.get(2)?;
    let size: i64 = row.get(4)?;
    let secret: i64 = row.get(7)?;
    Ok(HomeFileEntry {
        path: row.get(0)?,
        kind,
        mode: (mode as u32) & 0o777,
        mtime_ms: row.get(3)?,
        size: size.max(0) as u64,
        content_sha256: row.get(5)?,
        content_blob: row.get(6)?,
        is_secret_excluded: secret != 0,
        updated_at_ms: row.get(8)?,
    })
}

fn load_all_files(conn: &Connection) -> Result<BTreeMap<String, HomeFileEntry>> {
    let mut stmt = conn.prepare(
        "SELECT path, kind, mode, mtime_ms, size, content_sha256, NULL,
                is_secret_excluded, updated_at_ms
         FROM home_files ORDER BY path ASC",
    )?;
    let rows = stmt.query_map([], row_to_entry)?;
    let mut out = BTreeMap::new();
    for row in rows {
        let entry = row?;
        out.insert(entry.path.clone(), entry);
    }
    Ok(out)
}

fn load_all_projection(conn: &Connection) -> Result<BTreeMap<String, ProjRow>> {
    let mut stmt = conn.prepare(
        "SELECT path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms
         FROM home_projection_state",
    )?;
    let rows = stmt.query_map([], |row| {
        let kind_str: String = row.get(1)?;
        let kind = HomeFileKind::parse(&kind_str).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(
                1,
                rusqlite::types::Type::Text,
                err.into(),
            )
        })?;
        let mode: i64 = row.get(2)?;
        let size: i64 = row.get(4)?;
        Ok((
            row.get::<_, String>(0)?,
            ProjRow {
                kind,
                mode: (mode as u32) & 0o777,
                mtime_ms: row.get(3)?,
                size: size.max(0) as u64,
                content_sha256: row.get(5)?,
                projected_at_ms: row.get(6)?,
            },
        ))
    })?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (path, proj) = row?;
        out.insert(path, proj);
    }
    Ok(out)
}

fn load_all_tombstones(conn: &Connection) -> Result<BTreeMap<String, i64>> {
    let mut stmt = conn.prepare("SELECT path, deleted_at_ms FROM home_tombstones")?;
    let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?;
    let mut out = BTreeMap::new();
    for row in rows {
        let (path, ts) = row?;
        out.insert(path, ts);
    }
    Ok(out)
}

fn open_confined_home_dir(home_dir: &Path) -> Result<Dir> {
    let meta = std::fs::symlink_metadata(home_dir)
        .with_context(|| format!("inspect home dir {}", home_dir.display()))?;
    ensure!(
        !meta.file_type().is_symlink() && meta.file_type().is_dir(),
        "HOME_DB_CONFINEMENT: {} must be a real directory, not a symlink",
        home_dir.display()
    );
    Dir::open_ambient_dir(home_dir, cap_std::ambient_authority())
        .with_context(|| format!("open home dir {}", home_dir.display()))
}

fn walk_disk_dir(
    dir: &Dir,
    prefix: &str,
    depth: usize,
    out: &mut BTreeMap<String, DiskEntry>,
) -> Result<()> {
    ensure!(depth <= MAX_WALK_DEPTH, "incomplete home scan: depth limit");
    for entry in dir.entries().context("list home projection dir")? {
        let entry = entry.context("read home projection entry")?;
        let name_os = entry.file_name();
        let Some(name) = name_os.to_str() else {
            continue;
        };
        let rel = if prefix.is_empty() {
            name.to_string()
        } else {
            format!("{prefix}/{name}")
        };
        if is_internal_projection_entry(&rel) {
            continue;
        }
        ensure!(out.len() < MAX_WALK_ENTRIES, "incomplete home scan: entry limit");
        let meta = dir.symlink_metadata(name)?;
        let ft = meta.file_type();
        let mtime_ms = metadata_mtime_ms(&meta);
        if ft.is_symlink() {
            let len = dir
                .read_link_contents(name)
                .ok()
                .and_then(|p| p.to_str().map(|s| s.len() as u64))
                .unwrap_or(0);
            out.insert(
                rel,
                DiskEntry {
                    kind: HomeFileKind::Symlink,
                    mode: 0o777,
                    mtime_ms,
                    size: len,
                },
            );
        } else if ft.is_dir() {
            out.insert(
                rel.clone(),
                DiskEntry {
                    kind: HomeFileKind::Dir,
                    mode: metadata_mode(&meta, 0o755),
                    mtime_ms,
                    size: 0,
                },
            );
            let child = dir.open_dir(name)?;
            walk_disk_dir(&child, &rel, depth + 1, out)?;
        } else if ft.is_file() {
            out.insert(
                rel,
                DiskEntry {
                    kind: HomeFileKind::File,
                    mode: metadata_mode(&meta, 0o644),
                    mtime_ms,
                    size: meta.len(),
                },
            );
        }
    }
    Ok(())
}

type DiskPayload = (HomeFileKind, u32, i64, u64, String, Option<Vec<u8>>);

fn read_disk_payload(dir: &Dir, rel: &str) -> Result<Option<DiskPayload>> {
    let meta = match dir.symlink_metadata(rel) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err).with_context(|| format!("stat {rel:?}")),
    };
    let ft = meta.file_type();
    let mtime_ms = metadata_mtime_ms(&meta);
    if ft.is_symlink() {
        let target = dir
            .read_link_contents(rel)
            .with_context(|| format!("readlink {rel:?}"))?;
        let Some(target_str) = target.to_str() else {
            return Ok(None);
        };
        let bytes = target_str.as_bytes().to_vec();
        let sha = sha256_hex(&bytes);
        let len = bytes.len() as u64;
        return Ok(Some((HomeFileKind::Symlink, 0o777, mtime_ms, len, sha, Some(bytes))));
    }
    if ft.is_dir() {
        return Ok(Some((
            HomeFileKind::Dir,
            metadata_mode(&meta, 0o755),
            mtime_ms,
            0,
            String::new(),
            None,
        )));
    }
    if ft.is_file() {
        if meta.len() > MAX_DB_FILE_BYTES as u64 {
            return Ok(None);
        }
        let bytes = dir.read(rel).with_context(|| format!("read {rel:?}"))?;
        if bytes.len() > MAX_DB_FILE_BYTES {
            return Ok(None);
        }
        let sha = sha256_hex(&bytes);
        let len = bytes.len() as u64;
        return Ok(Some((
            HomeFileKind::File,
            metadata_mode(&meta, 0o644),
            mtime_ms,
            len,
            sha,
            Some(bytes),
        )));
    }
    Ok(None)
}

fn materialize_entry_to_disk(conn: &Connection, dir: &Dir, entry: &HomeFileEntry) -> Result<()> {
    // 只有确实需要回写磁盘时才取出对应内容，避免一次装入整个家园。
    let blob: Option<Vec<u8>> = conn.query_row(
        "SELECT content_blob FROM home_files WHERE path = ?1",
        params![entry.path], |row| row.get(0),
    )?;
    if let Some(parent) = Path::new(&entry.path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
    {
        dir.create_dir_all(parent)
            .with_context(|| format!("create parent dirs for {:?}", entry.path))?;
    }
    match entry.kind {
        HomeFileKind::Dir => {
            if let Ok(meta) = dir.symlink_metadata(&entry.path)
                && !meta.file_type().is_dir()
            {
                dir.remove_file(&entry.path)?;
            }
            dir.create_dir_all(&entry.path)?;
            set_entry_mode(dir, &entry.path, entry.mode)?;
        }
        HomeFileKind::Symlink => {
            if let Ok(meta) = dir.symlink_metadata(&entry.path) {
                if meta.file_type().is_dir() {
                    dir.remove_dir(&entry.path)?;
                } else {
                    dir.remove_file(&entry.path)?;
                }
            }
            let target = String::from_utf8_lossy(blob.as_deref().unwrap_or(b""))
                .into_owned();
            dir.symlink_contents(&target, &entry.path)?;
        }
        HomeFileKind::File => {
            if let Ok(meta) = dir.symlink_metadata(&entry.path)
                && meta.file_type().is_dir()
            {
                dir.remove_dir(&entry.path)?;
            }
            let name = Path::new(&entry.path)
                .file_name()
                .and_then(OsStr::to_str)
                .ok_or_else(|| anyhow!("missing filename for {:?}", entry.path))?;
            let tmp_name = format!(".shenko-proj-{name}-{}", Uuid::new_v4());
            let tmp_rel = match Path::new(&entry.path)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
            {
                Some(parent) => parent.join(&tmp_name),
                None => PathBuf::from(&tmp_name),
            };
            {
                let mut file = dir.create(&tmp_rel)?;
                if let Some(bytes) = &blob {
                    file.write_all(bytes)?;
                }
                file.sync_all()?;
                set_std_file_mtime(file.into_std(), entry.mtime_ms);
            }
            set_entry_mode(dir, &tmp_rel, entry.mode)?;
            dir.rename(&tmp_rel, dir, &entry.path)?;
        }
    }
    Ok(())
}

fn upsert_projection_from_disk(
    tx: &Connection,
    dir: &Dir,
    path: &str,
    entry: &HomeFileEntry,
    now: i64,
) -> Result<()> {
    let (mode, mtime_ms, size) = match dir.symlink_metadata(path) {
        Ok(meta) => (
            if entry.kind == HomeFileKind::Symlink {
                0o777
            } else {
                metadata_mode(&meta, entry.mode)
            },
            metadata_mtime_ms(&meta),
            if entry.kind == HomeFileKind::File {
                meta.len()
            } else {
                entry.size
            },
        ),
        Err(_) => (entry.mode, entry.mtime_ms, entry.size),
    };
    tx.execute(
        "INSERT INTO home_projection_state
            (path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(path) DO UPDATE SET
            kind = excluded.kind,
            mode = excluded.mode,
            mtime_ms = excluded.mtime_ms,
            size = excluded.size,
            content_sha256 = excluded.content_sha256,
            projected_at_ms = excluded.projected_at_ms",
        params![
            path,
            entry.kind.as_str(),
            i64::from(mode & 0o777),
            mtime_ms,
            size as i64,
            entry.content_sha256,
            now
        ],
    )?;
    Ok(())
}

fn remove_disk_entry(dir: &Dir, rel: &str) -> Result<()> {
    match dir.symlink_metadata(rel) {
        Ok(meta) if meta.file_type().is_dir() => {
            let _ = dir.remove_dir(rel);
        }
        Ok(_) => {
            dir.remove_file(rel)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err).with_context(|| format!("remove {rel:?}")),
    }
    Ok(())
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn metadata_mtime_ms(meta: &cap_std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.into_std().duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn metadata_mode(meta: &cap_std::fs::Metadata, default: u32) -> u32 {
    #[cfg(unix)]
    {
        use cap_std::fs::PermissionsExt;
        let _ = default;
        meta.permissions().mode() & 0o777
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        default
    }
}

fn set_entry_mode(dir: &Dir, rel: impl AsRef<Path>, mode: u32) -> Result<()> {
    #[cfg(unix)]
    {
        use cap_std::fs::{Permissions, PermissionsExt};
        dir.set_permissions(rel.as_ref(), Permissions::from_mode(mode & 0o777))?;
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, rel, mode);
    }
    Ok(())
}

fn set_std_file_mtime(file: std::fs::File, mtime_ms: i64) {
    if mtime_ms > 0 {
        let target = UNIX_EPOCH + Duration::from_millis(mtime_ms as u64);
        let _ = file.set_modified(target);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_db_crud_secret_classification_and_bidirectional_sync() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let home_dir = tmp.path().join("home");
        std::fs::create_dir_all(&home_dir)?;
        let db_path = tmp.path().join(HOME_DB_FILENAME);
        let mut db = HomeDb::open(&db_path)?;

        // 1. Secret paths are flagged is_secret_excluded = 1 while regular files are 0.
        let now = now_unix_ms();
        db.put_file(".config/gh/hosts.yml", b"github.com:\n  oauth_token: tok-v1\n", 0o600, now)?;
        db.put_file(".config/mail/accounts.json", b"{\"user\":\"demo\"}\n", 0o600, now)?;
        db.put_file("notes.txt", b"hello-home\n", 0o644, now)?;
        assert!(db.get(".config/gh/hosts.yml")?.unwrap().is_secret_excluded);
        assert!(db.get(".config/mail/accounts.json")?.unwrap().is_secret_excluded);
        assert!(!db.get("notes.txt")?.unwrap().is_secret_excluded);

        // Subject can extend secret exclusion prefixes per Decision 0015 §8.
        db.put_file(".custom-creds/token", b"secret\n", 0o600, now)?;
        assert!(!db.get(".custom-creds/token")?.unwrap().is_secret_excluded);
        db.add_secret_exclude_prefix(".custom-creds")?;
        assert!(db.get(".custom-creds/token")?.unwrap().is_secret_excluded);

        // 2. Sync materializes DB entries into projection; second sync is a zero-write no-op.
        let r1 = db.sync_bidirectional(&home_dir)?;
        assert!(r1.pulled_to_disk >= 4);
        assert_eq!(
            std::fs::read_to_string(home_dir.join(".config/gh/hosts.yml"))?,
            "github.com:\n  oauth_token: tok-v1\n"
        );
        let r_noop = db.sync_bidirectional(&home_dir)?;
        assert_eq!(r_noop, HomeSyncReport::default());

        // 3. Projection edits (e.g. MicroVM token refresh) & deletions flow back to DB;
        //    symlinks are stored verbatim without following outside /home.
        for name in ["a_%", "aXy", "A_%"] {
            db.put_file(&format!("{name}/data"), b"v1", 0o600, now)?;
        }
        db.sync_bidirectional(&home_dir)?;
        db.add_secret_exclude_prefix("a_%")?;
        std::fs::rename(home_dir.join("a_%"), home_dir.join("moved"))?;
        db.record_disk_rename(&home_dir, "a_%", "moved")?;
        assert!(db.get("moved/data")?.is_some());
        assert!(!db.get("aXy/data")?.unwrap().is_secret_excluded);
        assert!(db.get("A_%/data")?.is_some());
        let path = home_dir.join("aXy/data");
        let modified = path.metadata()?.modified()?;
        std::fs::write(&path, b"v2")?;
        std::fs::File::options().write(true).open(&path)?.set_modified(modified)?;
        db.sync_bidirectional(&home_dir)?;
        assert_eq!(db.get("aXy/data")?.unwrap().content_blob.as_deref(), Some(&b"v2"[..]));
        let outside = tmp.path().join("outside-secret.txt");
        std::fs::write(&outside, b"HOST_PRIVATE_SECRET")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, home_dir.join("escape-link"))?;
        std::thread::sleep(Duration::from_millis(5));
        std::fs::write(
            home_dir.join(".config/gh/hosts.yml"),
            b"github.com:\n  oauth_token: tok-v2-refreshed\n",
        )?;
        std::fs::remove_file(home_dir.join("notes.txt"))?;

        let r2 = db.sync_bidirectional(&home_dir)?;
        assert!(r2.pushed_to_db >= 1);
        assert_eq!(r2.deleted_from_db, 1);
        assert_eq!(
            db.get(".config/gh/hosts.yml")?.unwrap().content_blob.as_deref(),
            Some(b"github.com:\n  oauth_token: tok-v2-refreshed\n".as_slice())
        );
        assert!(db.get("notes.txt")?.is_none());
        #[cfg(unix)]
        {
            let link = db.get("escape-link")?.unwrap();
            assert_eq!(link.kind, HomeFileKind::Symlink);
            assert_ne!(link.content_blob.as_deref(), Some(b"HOST_PRIVATE_SECRET".as_slice()));
        }
        Ok(())
    }

    #[test]
    fn home_db_cold_projection_materializes_credentials_with_modes() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db_path = tmp.path().join(HOME_DB_FILENAME);
        let mut db = HomeDb::open(&db_path)?;
        let now = now_unix_ms();
        db.put_file(".config/gh/hosts.yml", b"github.com:\n  user: bot\n", 0o600, now)?;
        db.put_file("bin/run.sh", b"#!/bin/sh\necho ok\n", 0o755, now)?;

        let fresh_home = tmp.path().join("home");
        std::fs::create_dir_all(&fresh_home)?;
        let report = db.sync_bidirectional(&fresh_home)?;
        assert!(report.pulled_to_disk >= 2);
        assert_eq!(
            std::fs::read_to_string(fresh_home.join(".config/gh/hosts.yml"))?,
            "github.com:\n  user: bot\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let gh_mode = std::fs::metadata(fresh_home.join(".config/gh/hosts.yml"))?.permissions().mode() & 0o777;
            let sh_mode = std::fs::metadata(fresh_home.join("bin/run.sh"))?.permissions().mode() & 0o777;
            assert_eq!(gh_mode, 0o600);
            assert_eq!(sh_mode, 0o755);
        }
        Ok(())
    }
}
