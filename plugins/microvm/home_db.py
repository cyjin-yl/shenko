"""Authoritative SQLite-backed subject home bridge (`<data-dir>/home.sqlite3`).

Speaks the exact same WAL SQLite schema as `crates/shenko-store/src/home_store.rs`
so WASI `/home`, host plugins (`github`, `mail`), and MicroVM `$HOME` (mounted via
`shenko_home` with `9p cache=none` or `virtiofs`) share one live, durable subject home.

Security invariants:
- Never follows symlinks on `home_dir` or any entry inside it (`follow_symlinks=False` / `O_NOFOLLOW`).
- Never exposes `home.sqlite3` inside `home_dir` (it sits beside `shenko.db` in `<data-dir>`).
- Flags credential/login paths (`.ssh`, `.config/gh`, `.config/mail`, etc.) with
  `is_secret_excluded = 1` per Decision 0015 §8 so snapshots/chains exclude them
  while keeping them live and shared across WASI and MicroVM.
"""

from __future__ import annotations

import contextlib
import hashlib
import json
import os
import sqlite3
import stat
import secrets
import time
from pathlib import Path
from typing import Any

HOME_DB_FILENAME = "home.sqlite3"
MAX_DB_FILE_BYTES = 16 * 1024 * 1024
MAX_WALK_DEPTH = 64
MAX_WALK_ENTRIES = 200_000
META_SECRET_EXCLUDES_KEY = "secret_exclude_prefixes"

DEFAULT_SECRET_EXCLUDE_PREFIXES: tuple[str, ...] = (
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
)


def _now_unix_ms() -> int:
    return int(time.time() * 1000)


def _sha256_hex(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _is_internal_projection_entry(rel: str) -> bool:
    if rel == "workspaces" or rel.startswith("workspaces/"):
        return True
    name = rel.rsplit("/", 1)[-1]
    return name.startswith(".shenko-proj-") or name.startswith(".shenko-restore-")


def normalize_home_rel_path(raw: str) -> str:
    trimmed = raw.strip("/")
    if not trimmed or "\0" in trimmed:
        raise ValueError(f"invalid home relative path: {raw!r}")
    parts: list[str] = []
    for seg in trimmed.split("/"):
        if not seg or seg in (".", "..") or "\\" in seg:
            raise ValueError(f"non-canonical home relative path: {raw!r}")
        parts.append(seg)
    return "/".join(parts)


def _matches_prefix(rel: str, prefix: str) -> bool:
    rel = rel.strip("/")
    prefix = prefix.strip("/")
    if not rel or not prefix:
        return False
    return rel == prefix or rel.startswith(prefix + "/")


def is_secret_excluded_path(rel: str, custom_prefixes: list[str] | tuple[str, ...] = ()) -> bool:
    for prefix in DEFAULT_SECRET_EXCLUDE_PREFIXES:
        if _matches_prefix(rel, prefix):
            return True
    for prefix in custom_prefixes:
        if _matches_prefix(rel, prefix):
            return True
    return False


def _connect(db_path: Path) -> sqlite3.Connection:
    db_path.parent.mkdir(parents=True, exist_ok=True)
    fd = os.open(db_path, os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    try:
        if os.fstat(fd).st_mode & 0o077:
            os.fchmod(fd, 0o600)
    finally:
        os.close(fd)
    conn = sqlite3.connect(str(db_path), timeout=5.0, isolation_level=None)
    conn.execute("PRAGMA journal_mode = WAL")
    conn.execute("PRAGMA synchronous = NORMAL")
    conn.execute("PRAGMA busy_timeout = 5000")
    conn.execute("PRAGMA foreign_keys = ON")
    conn.executescript(
        """
        CREATE TABLE IF NOT EXISTS home_meta (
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
        );
        """
    )
    return conn


def _read_custom_excludes(conn: sqlite3.Connection) -> list[str]:
    row = conn.execute(
        "SELECT value FROM home_meta WHERE key = ?",
        (META_SECRET_EXCLUDES_KEY,),
    ).fetchone()
    if not row:
        return []
    parsed = json.loads(row[0])
    if not isinstance(parsed, list) or not all(isinstance(x, str) for x in parsed):
        raise ValueError("invalid home exclusions")
    return parsed


def _ensure_parent_dirs(conn: sqlite3.Connection, rel: str, now_ms: int, custom: list[str]) -> None:
    parts = rel.split("/")[:-1]
    prefix = ""
    for part in parts:
        prefix = f"{prefix}/{part}" if prefix else part
        secret = 1 if is_secret_excluded_path(prefix, custom) else 0
        mode = 0o700 if secret else 0o755
        conn.execute(
            """
            INSERT OR IGNORE INTO home_files
                (path, kind, mode, mtime_ms, size, content_sha256, content_blob, is_secret_excluded, updated_at_ms)
            VALUES (?, 'dir', ?, ?, 0, '', NULL, ?, ?)
            """,
            (prefix, mode, now_ms, secret, now_ms),
        )
        conn.execute("DELETE FROM home_tombstones WHERE path = ?", (prefix,))


@contextlib.contextmanager
def _directory(name: str | Path, parent: int | None = None):
    fd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
    try:
        yield fd
    finally:
        os.close(fd)


@contextlib.contextmanager
def _parent(root: int, rel: str, *, create: bool = False):
    parts = normalize_home_rel_path(rel).split("/")
    with contextlib.ExitStack() as stack:
        fd = root
        for part in parts[:-1]:
            if create:
                with contextlib.suppress(FileExistsError):
                    os.mkdir(part, 0o700, dir_fd=fd)
            fd = stack.enter_context(_directory(part, fd))
        yield fd, parts[-1]


def _walk_disk_dir(root: int) -> dict[str, os.stat_result]:
    # 目录枚举不完整时必须回滚，不能把未观察到的项当作删除。
    entries: dict[str, os.stat_result] = {}

    def walk(fd: int, prefix: str, depth: int) -> None:
        if depth > MAX_WALK_DEPTH:
            raise OSError("incomplete home scan: depth limit")
        with os.scandir(fd) as items:
            for item in items:
                rel = prefix + item.name
                if _is_internal_projection_entry(rel):
                    continue
                if len(entries) >= MAX_WALK_ENTRIES:
                    raise OSError("incomplete home scan: entry limit")
                st = os.stat(item.name, dir_fd=fd, follow_symlinks=False)
                entries[rel] = st
                if stat.S_ISDIR(st.st_mode):
                    with _directory(item.name, fd) as sub:
                        walk(sub, rel + "/", depth + 1)

    walk(root, "", 0)
    return entries


def _read_disk_payload(root: int, rel: str, st: os.stat_result):
    mode = st.st_mode & 0o777
    mtime = st.st_mtime_ns // 1_000_000
    if stat.S_ISDIR(st.st_mode):
        return ("dir", mode, mtime, 0, "", None)
    with _parent(root, rel) as (fd, name):
        if stat.S_ISLNK(st.st_mode):
            data = os.readlink(name, dir_fd=fd).encode("utf-8")
            return ("symlink", 0o777, mtime, len(data), _sha256_hex(data), data)
        if not stat.S_ISREG(st.st_mode) or st.st_size > MAX_DB_FILE_BYTES:
            return None
        flags = os.O_RDONLY | os.O_NONBLOCK | os.O_NOFOLLOW
        with os.fdopen(os.open(name, flags, dir_fd=fd), "rb") as file:
            opened = os.fstat(file.fileno())
            if not stat.S_ISREG(opened.st_mode) or not os.path.samestat(st, opened):
                raise OSError("home entry replaced during scan")
            data = file.read(MAX_DB_FILE_BYTES + 1)
            if len(data) != st.st_size or st.st_ctime_ns != os.fstat(file.fileno()).st_ctime_ns:
                raise OSError("home entry changed during scan")
        return ("file", mode, mtime, len(data), _sha256_hex(data), data)


def _materialize_entry(root: int, path: str, entry, blob: bytes | None):
    kind, mode, mtime, size, sha = entry
    with _parent(root, path, create=True) as (fd, name):
        if kind == "dir":
            with contextlib.suppress(FileExistsError):
                os.mkdir(name, 0o700, dir_fd=fd)
            with _directory(name, fd) as child:
                os.fchmod(child, mode)
        else:
            tmp = ".shenko-proj-" + secrets.token_hex(16)
            if kind == "symlink":
                os.symlink(blob.decode("utf-8"), tmp, dir_fd=fd)
                file_fd = None
            else:
                file_fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600, dir_fd=fd)
            try:
                if file_fd is not None:
                    with os.fdopen(file_fd, "wb") as file:
                        file.write(blob or b"")
                        file.flush()
                        os.fchmod(file.fileno(), mode)
                        os.utime(file.fileno(), ns=(mtime * 1_000_000,) * 2)
                        os.fsync(file.fileno())
                os.replace(tmp, name, src_dir_fd=fd, dst_dir_fd=fd)
            finally:
                with contextlib.suppress(FileNotFoundError):
                    os.unlink(tmp, dir_fd=fd)
        st = os.stat(name, dir_fd=fd, follow_symlinks=False)
        return (kind, mode, st.st_mtime_ns // 1_000_000, size, sha)


class HomeDbBridge:
    """Bidirectional bridge between `<data-dir>/home.sqlite3` and the MicroVM `$HOME` mount."""

    def __init__(self, db_path: Path, home_dir: Path):
        self.db_path = db_path
        self.home_dir = home_dir

    def _validate_home_dir(self) -> None:
        if self.home_dir.is_symlink():
            raise OSError(f"managed home {self.home_dir} must not be a symlink")
        if not self.home_dir.is_dir():
            raise OSError(f"managed home {self.home_dir} does not exist")

    def put_file(
        self,
        rel: str,
        content: bytes,
        mode: int = 0o600,
        mtime_ms: int | None = None,
    ) -> None:
        rel = normalize_home_rel_path(rel)
        if len(content) > MAX_DB_FILE_BYTES:
            raise ValueError(f"file {rel!r} exceeds {MAX_DB_FILE_BYTES} bytes")
        now_ms = _now_unix_ms()
        eff_mtime = now_ms if mtime_ms is None else int(mtime_ms)
        sha = _sha256_hex(content)
        conn = _connect(self.db_path)
        try:
            conn.execute("BEGIN IMMEDIATE")
            custom = _read_custom_excludes(conn)
            _ensure_parent_dirs(conn, rel, now_ms, custom)
            secret = 1 if is_secret_excluded_path(rel, custom) else 0
            conn.execute(
                """
                INSERT INTO home_files
                    (path, kind, mode, mtime_ms, size, content_sha256, content_blob, is_secret_excluded, updated_at_ms)
                VALUES (?, 'file', ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(path) DO UPDATE SET
                    kind = excluded.kind,
                    mode = excluded.mode,
                    mtime_ms = excluded.mtime_ms,
                    size = excluded.size,
                    content_sha256 = excluded.content_sha256,
                    content_blob = excluded.content_blob,
                    is_secret_excluded = excluded.is_secret_excluded,
                    updated_at_ms = excluded.updated_at_ms
                """,
                (rel, mode & 0o777, eff_mtime, len(content), sha, sqlite3.Binary(content), secret, now_ms),
            )
            conn.execute("DELETE FROM home_tombstones WHERE path = ?", (rel,))
            conn.execute("COMMIT")
        except Exception:
            with contextlib.suppress(sqlite3.Error):
                conn.execute("ROLLBACK")
            raise
        finally:
            conn.close()

    def get(self, rel: str) -> dict[str, Any] | None:
        rel = normalize_home_rel_path(rel)
        if not self.db_path.is_file():
            return None
        conn = _connect(self.db_path)
        try:
            row = conn.execute(
                """
                SELECT path, kind, mode, mtime_ms, size, content_sha256, content_blob,
                       is_secret_excluded, updated_at_ms
                FROM home_files WHERE path = ?
                """,
                (rel,),
            ).fetchone()
            if not row:
                return None
            return {
                "path": row[0],
                "kind": row[1],
                "mode": int(row[2]) & 0o777,
                "mtime_ms": int(row[3]),
                "size": int(row[4]),
                "content_sha256": row[5],
                "content_blob": bytes(row[6]) if row[6] is not None else None,
                "is_secret_excluded": bool(row[7]),
                "updated_at_ms": int(row[8]),
            }
        finally:
            conn.close()

    def stats(self) -> dict[str, Any]:
        if not self.db_path.is_file():
            return {
                "db_path": str(self.db_path),
                "db_exists": False,
                "total_entries": 0,
                "secret_excluded_count": 0,
            }
        conn = _connect(self.db_path)
        try:
            total = int(conn.execute("SELECT COUNT(*) FROM home_files").fetchone()[0])
            secrets = int(
                conn.execute("SELECT COUNT(*) FROM home_files WHERE is_secret_excluded = 1").fetchone()[0]
            )
            return {
                "db_path": str(self.db_path),
                "db_exists": True,
                "total_entries": total,
                "secret_excluded_count": secrets,
            }
        finally:
            conn.close()

    def sync_bidirectional(self) -> dict[str, int]:
        """Three-way sync between `home.sqlite3` and `home_dir` under SQLite write lock."""
        self._validate_home_dir()
        conn = _connect(self.db_path)
        report = {
            "pulled_to_disk": 0,
            "pushed_to_db": 0,
            "deleted_from_disk": 0,
            "deleted_from_db": 0,
        }
        try:
            conn.execute("BEGIN IMMEDIATE")
            custom = _read_custom_excludes(conn)
            with _directory(self.home_dir) as root:
                self._sync(conn, root, custom, report)
            conn.execute("COMMIT")
            return report
        except Exception:
            with contextlib.suppress(sqlite3.Error):
                conn.execute("ROLLBACK")
            raise
        finally:
            conn.close()

    @staticmethod
    def _sync(conn, root: int, custom: list[str], report: dict[str, int]) -> None:
        # 每次只读取一个文件的内容。毫秒时间戳和大小相同也要比较摘要。
        fields = "path, kind, mode, mtime_ms, size, content_sha256"
        database = {row[0]: row[1:] for row in conn.execute(f"SELECT {fields}, updated_at_ms FROM home_files")}
        previous = {row[0]: row[1:] for row in conn.execute(f"SELECT {fields}, projected_at_ms FROM home_projection_state")}
        tombstones = {row[0] for row in conn.execute("SELECT path FROM home_tombstones")}
        entries = _walk_disk_dir(root)
        now = _now_unix_ms()
        deletions = []
        for path in sorted(database.keys() | previous.keys() | entries.keys()):
            db = database.get(path)
            prev = previous.get(path)
            st = entries.get(path)
            payload = _read_disk_payload(root, path, st) if st is not None else None
            if st is not None and payload is None:
                continue
            disk = payload[:5] if payload else None
            db_changed = db and (not prev or db[5] > prev[5] or db[:2] != prev[:2] or db[4] != prev[4])
            disk_changed = disk and (not prev or disk != prev[:5])
            if db is None and disk is None:
                conn.execute("DELETE FROM home_projection_state WHERE path = ?", (path,))
                continue
            if not disk and not db_changed:
                conn.execute("DELETE FROM home_files WHERE path = ?", (path,))
                conn.execute("DELETE FROM home_projection_state WHERE path = ?", (path,))
                conn.execute("INSERT OR REPLACE INTO home_tombstones VALUES (?, ?)", (path, now))
                report["deleted_from_db"] += 1
                continue
            if not db and path in tombstones and not disk_changed:
                deletions.append(path)
                continue
            if db and disk and not disk_changed and not db_changed:
                continue
            if db and disk and db[:2] == disk[:2] and db[4] == disk[4]:
                projected = disk
            elif db and (not disk or (db_changed and (not disk_changed or disk[2] <= db[2]))):
                blob = conn.execute("SELECT content_blob FROM home_files WHERE path = ?", (path,)).fetchone()[0]
                projected = _materialize_entry(root, path, db[:5], blob)
                report["pulled_to_disk"] += 1
            else:
                conn.execute(
                    f"INSERT OR REPLACE INTO home_files ({fields}, content_blob, is_secret_excluded, updated_at_ms) "
                    "VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    (path, *payload, int(is_secret_excluded_path(path, custom)), now),
                )
                conn.execute("DELETE FROM home_tombstones WHERE path = ?", (path,))
                report["pushed_to_db"] += 1
                projected = disk
            conn.execute(
                f"INSERT OR REPLACE INTO home_projection_state ({fields}, projected_at_ms) VALUES (?, ?, ?, ?, ?, ?, ?)",
                (path, *projected, now),
            )
        for path in reversed(deletions):
            with _parent(root, path) as (fd, name):
                remove = os.rmdir if stat.S_ISDIR(entries[path].st_mode) else os.unlink
                remove(name, dir_fd=fd)
            conn.execute("DELETE FROM home_projection_state WHERE path = ?", (path,))
            report["deleted_from_disk"] += 1
