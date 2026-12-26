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
import tempfile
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
    try:
        parsed = json.loads(row[0])
        if isinstance(parsed, list):
            return [str(x) for x in parsed if isinstance(x, str)]
    except ValueError:
        pass
    return []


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


def _walk_disk_dir(home_dir: Path) -> dict[str, dict[str, Any]]:
    """Walk `home_dir` without ever following symbolic links."""
    entries: dict[str, dict[str, Any]] = {}

    def _walk(cur_dir: Path, prefix: str, depth: int) -> None:
        if depth > MAX_WALK_DEPTH or len(entries) >= MAX_WALK_ENTRIES:
            return
        try:
            with os.scandir(cur_dir) as it:
                items = list(it)
        except OSError:
            return
        for item in items:
            rel = f"{prefix}/{item.name}" if prefix else item.name
            if _is_internal_projection_entry(rel):
                continue
            if len(entries) >= MAX_WALK_ENTRIES:
                break
            try:
                st = item.stat(follow_symlinks=False)
            except OSError:
                continue
            mode = stat.S_IMODE(st.st_mode) & 0o777
            mtime_ms = int(st.st_mtime_ns // 1_000_000)
            if stat.S_ISLNK(st.st_mode):
                try:
                    target = os.readlink(item.path)
                    size = len(target.encode("utf-8", errors="surrogateescape"))
                except OSError:
                    continue
                entries[rel] = {"kind": "symlink", "mode": 0o777, "mtime_ms": mtime_ms, "size": size}
            elif stat.S_ISDIR(st.st_mode):
                entries[rel] = {"kind": "dir", "mode": mode, "mtime_ms": mtime_ms, "size": 0}
                _walk(Path(item.path), rel, depth + 1)
            elif stat.S_ISREG(st.st_mode):
                if st.st_size > MAX_DB_FILE_BYTES:
                    continue
                entries[rel] = {"kind": "file", "mode": mode, "mtime_ms": mtime_ms, "size": st.st_size}

    _walk(home_dir, "", 0)
    return entries


def _safe_target_path(home_dir: Path, rel: str) -> Path:
    """Resolve `rel` component-by-component ensuring no intermediate symlink escapes `home_dir`."""
    cur = home_dir
    parts = normalize_home_rel_path(rel).split("/")
    for seg in parts[:-1]:
        cur = cur / seg
        if cur.is_symlink():
            raise OSError(f"refusing to traverse symlink component {cur}")
    return cur / parts[-1]


def _read_disk_payload(home_dir: Path, rel: str) -> tuple[str, int, int, int, str, bytes | None] | None:
    try:
        target = _safe_target_path(home_dir, rel)
        st = os.lstat(target)
    except OSError:
        return None
    mode = stat.S_IMODE(st.st_mode) & 0o777
    mtime_ms = int(st.st_mtime_ns // 1_000_000)
    if stat.S_ISLNK(st.st_mode):
        try:
            link_target = os.readlink(target).encode("utf-8")
        except (OSError, UnicodeEncodeError):
            return None
        return ("symlink", 0o777, mtime_ms, len(link_target), _sha256_hex(link_target), link_target)
    if stat.S_ISDIR(st.st_mode):
        return ("dir", mode, mtime_ms, 0, "", None)
    if stat.S_ISREG(st.st_mode):
        if st.st_size > MAX_DB_FILE_BYTES:
            return None
        flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
        try:
            fd = os.open(target, flags)
        except OSError:
            return None
        try:
            with os.fdopen(fd, "rb") as fh:
                data = fh.read(MAX_DB_FILE_BYTES + 1)
        except OSError:
            return None
        if len(data) > MAX_DB_FILE_BYTES:
            return None
        return ("file", mode, mtime_ms, len(data), _sha256_hex(data), data)
    return None


def _materialize_entry(home_dir: Path, entry: dict[str, Any]) -> None:
    rel = entry["path"]
    target = _safe_target_path(home_dir, rel)
    target.parent.mkdir(parents=True, exist_ok=True)
    kind = entry["kind"]
    mode = int(entry["mode"]) & 0o777
    mtime_ms = int(entry["mtime_ms"])

    if kind == "dir":
        if target.is_symlink() or (target.exists() and not target.is_dir()):
            target.unlink(missing_ok=True)
        target.mkdir(parents=True, exist_ok=True)
        with contextlib.suppress(OSError):
            os.chmod(target, mode)
    elif kind == "symlink":
        if target.is_dir() and not target.is_symlink():
            import shutil
            shutil.rmtree(target, ignore_errors=True)
        elif target.exists() or target.is_symlink():
            target.unlink(missing_ok=True)
        link_text = (entry["content_blob"] or b"").decode("utf-8", errors="replace")
        os.symlink(link_text, target)
    elif kind == "file":
        if target.is_dir() and not target.is_symlink():
            import shutil
            shutil.rmtree(target, ignore_errors=True)
        fd, tmp_name = tempfile.mkstemp(dir=target.parent, prefix=f".shenko-proj-{target.name}-")
        try:
            with os.fdopen(fd, "wb") as fh:
                blob = entry["content_blob"]
                if blob:
                    fh.write(blob)
                fh.flush()
                os.fsync(fh.fileno())
            with contextlib.suppress(OSError):
                os.chmod(tmp_name, mode)
            if mtime_ms > 0:
                sec = mtime_ms / 1000.0
                with contextlib.suppress(OSError):
                    os.utime(tmp_name, (sec, sec))
            os.replace(tmp_name, target)
        except Exception:
            with contextlib.suppress(OSError):
                os.unlink(tmp_name)
            raise


def _remove_disk_entry(home_dir: Path, rel: str) -> None:
    try:
        target = _safe_target_path(home_dir, rel)
        st = os.lstat(target)
    except OSError:
        return
    if stat.S_ISDIR(st.st_mode):
        with contextlib.suppress(OSError):
            os.rmdir(target)
    else:
        with contextlib.suppress(OSError):
            os.unlink(target)


def _upsert_projection_from_disk(
    conn: sqlite3.Connection, home_dir: Path, path: str, entry: dict[str, Any], now_ms: int
) -> None:
    try:
        st = os.lstat(_safe_target_path(home_dir, path))
        mode = 0o777 if entry["kind"] == "symlink" else (stat.S_IMODE(st.st_mode) & 0o777)
        mtime_ms = int(st.st_mtime_ns // 1_000_000)
        size = st.st_size if entry["kind"] == "file" else int(entry["size"])
    except OSError:
        mode = int(entry["mode"]) & 0o777
        mtime_ms = int(entry["mtime_ms"])
        size = int(entry["size"])
    conn.execute(
        """
        INSERT INTO home_projection_state
            (path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms)
        VALUES (?, ?, ?, ?, ?, ?, ?)
        ON CONFLICT(path) DO UPDATE SET
            kind = excluded.kind,
            mode = excluded.mode,
            mtime_ms = excluded.mtime_ms,
            size = excluded.size,
            content_sha256 = excluded.content_sha256,
            projected_at_ms = excluded.projected_at_ms
        """,
        (path, entry["kind"], mode, mtime_ms, size, entry["content_sha256"], now_ms),
    )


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
            db_rows: dict[str, dict[str, Any]] = {}
            for row in conn.execute(
                """
                SELECT path, kind, mode, mtime_ms, size, content_sha256, content_blob,
                       is_secret_excluded, updated_at_ms
                FROM home_files ORDER BY path ASC
                """
            ):
                db_rows[row[0]] = {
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

            prev_rows: dict[str, dict[str, Any]] = {}
            for row in conn.execute(
                "SELECT path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms FROM home_projection_state"
            ):
                prev_rows[row[0]] = {
                    "kind": row[1],
                    "mode": int(row[2]) & 0o777,
                    "mtime_ms": int(row[3]),
                    "size": int(row[4]),
                    "content_sha256": row[5],
                    "projected_at_ms": int(row[6]),
                }

            tombstones: dict[str, int] = {
                row[0]: int(row[1])
                for row in conn.execute("SELECT path, deleted_at_ms FROM home_tombstones")
            }

            disk_entries = _walk_disk_dir(self.home_dir)
            all_paths = sorted(set(db_rows.keys()) | set(disk_entries.keys()))
            now_ms = _now_unix_ms()

            disk_deletes: list[str] = []
            db_deletes: list[str] = []

            for path in all_paths:
                db = db_rows.get(path)
                disk = disk_entries.get(path)
                prev = prev_rows.get(path)
                tomb = tombstones.get(path)

                if db is not None and disk is None:
                    deleted_on_disk = prev is not None and db["updated_at_ms"] <= prev["projected_at_ms"]
                    if deleted_on_disk:
                        db_deletes.append(path)
                    else:
                        _materialize_entry(self.home_dir, db)
                        _upsert_projection_from_disk(conn, self.home_dir, path, db, now_ms)
                        report["pulled_to_disk"] += 1
                elif db is None and disk is not None:
                    deleted_in_db = (
                        tomb is not None
                        and prev is not None
                        and prev["kind"] == disk["kind"]
                        and prev["size"] == disk["size"]
                        and prev["mtime_ms"] == disk["mtime_ms"]
                    )
                    if deleted_in_db:
                        disk_deletes.append(path)
                    else:
                        payload = _read_disk_payload(self.home_dir, path)
                        if payload is not None:
                            kind, mode, mtime_ms, size, sha, blob = payload
                            secret = 1 if is_secret_excluded_path(path, custom) else 0
                            conn.execute(
                                """
                                INSERT INTO home_files
                                    (path, kind, mode, mtime_ms, size, content_sha256, content_blob, is_secret_excluded, updated_at_ms)
                                VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)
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
                                (
                                    path,
                                    kind,
                                    mode,
                                    mtime_ms,
                                    size,
                                    sha,
                                    sqlite3.Binary(blob) if blob is not None else None,
                                    secret,
                                    now_ms,
                                ),
                            )
                            conn.execute(
                                """
                                INSERT INTO home_projection_state
                                    (path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms)
                                VALUES (?, ?, ?, ?, ?, ?, ?)
                                ON CONFLICT(path) DO UPDATE SET
                                    kind = excluded.kind,
                                    mode = excluded.mode,
                                    mtime_ms = excluded.mtime_ms,
                                    size = excluded.size,
                                    content_sha256 = excluded.content_sha256,
                                    projected_at_ms = excluded.projected_at_ms
                                """,
                                (path, kind, mode, mtime_ms, size, sha, now_ms),
                            )
                            conn.execute("DELETE FROM home_tombstones WHERE path = ?", (path,))
                            report["pushed_to_db"] += 1
                elif db is not None and disk is not None:
                    disk_changed = (
                        prev is None
                        or prev["kind"] != disk["kind"]
                        or prev["size"] != disk["size"]
                        or prev["mtime_ms"] != disk["mtime_ms"]
                        or prev["mode"] != disk["mode"]
                    )
                    db_changed = (
                        prev is None
                        or db["updated_at_ms"] > prev["projected_at_ms"]
                        or db["kind"] != prev["kind"]
                        or db["content_sha256"] != prev["content_sha256"]
                        or db["mode"] != prev["mode"]
                    )
                    if not disk_changed and not db_changed:
                        continue
                    if db_changed and not disk_changed:
                        _materialize_entry(self.home_dir, db)
                        _upsert_projection_from_disk(conn, self.home_dir, path, db, now_ms)
                        report["pulled_to_disk"] += 1
                    elif disk_changed and not db_changed:
                        payload = _read_disk_payload(self.home_dir, path)
                        if payload is not None:
                            kind, mode, mtime_ms, size, sha, blob = payload
                            same = kind == db["kind"] and mode == db["mode"] and sha == db["content_sha256"]
                            if not same:
                                secret = 1 if is_secret_excluded_path(path, custom) else 0
                                conn.execute(
                                    """
                                    UPDATE home_files SET
                                        kind = ?, mode = ?, mtime_ms = ?, size = ?,
                                        content_sha256 = ?, content_blob = ?,
                                        is_secret_excluded = ?, updated_at_ms = ?
                                    WHERE path = ?
                                    """,
                                    (
                                        kind,
                                        mode,
                                        mtime_ms,
                                        size,
                                        sha,
                                        sqlite3.Binary(blob) if blob is not None else None,
                                        secret,
                                        now_ms,
                                        path,
                                    ),
                                )
                                report["pushed_to_db"] += 1
                            conn.execute(
                                """
                                INSERT INTO home_projection_state
                                    (path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms)
                                VALUES (?, ?, ?, ?, ?, ?, ?)
                                ON CONFLICT(path) DO UPDATE SET
                                    kind = excluded.kind,
                                    mode = excluded.mode,
                                    mtime_ms = excluded.mtime_ms,
                                    size = excluded.size,
                                    content_sha256 = excluded.content_sha256,
                                    projected_at_ms = excluded.projected_at_ms
                                """,
                                (path, kind, mode, mtime_ms, size, sha, now_ms),
                            )
                    else:
                        payload = _read_disk_payload(self.home_dir, path)
                        if payload is not None:
                            kind, mode, mtime_ms, size, sha, blob = payload
                            if kind == db["kind"] and mode == db["mode"] and sha == db["content_sha256"]:
                                conn.execute(
                                    """
                                    INSERT INTO home_projection_state
                                        (path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms)
                                    VALUES (?, ?, ?, ?, ?, ?, ?)
                                    ON CONFLICT(path) DO UPDATE SET
                                        kind = excluded.kind,
                                        mode = excluded.mode,
                                        mtime_ms = excluded.mtime_ms,
                                        size = excluded.size,
                                        content_sha256 = excluded.content_sha256,
                                        projected_at_ms = excluded.projected_at_ms
                                    """,
                                    (path, kind, mode, mtime_ms, size, sha, now_ms),
                                )
                            elif mtime_ms > db["mtime_ms"]:
                                secret = 1 if is_secret_excluded_path(path, custom) else 0
                                conn.execute(
                                    """
                                    UPDATE home_files SET
                                        kind = ?, mode = ?, mtime_ms = ?, size = ?,
                                        content_sha256 = ?, content_blob = ?,
                                        is_secret_excluded = ?, updated_at_ms = ?
                                    WHERE path = ?
                                    """,
                                    (
                                        kind,
                                        mode,
                                        mtime_ms,
                                        size,
                                        sha,
                                        sqlite3.Binary(blob) if blob is not None else None,
                                        secret,
                                        now_ms,
                                        path,
                                    ),
                                )
                                conn.execute(
                                    """
                                    INSERT INTO home_projection_state
                                        (path, kind, mode, mtime_ms, size, content_sha256, projected_at_ms)
                                    VALUES (?, ?, ?, ?, ?, ?, ?)
                                    ON CONFLICT(path) DO UPDATE SET
                                        kind = excluded.kind,
                                        mode = excluded.mode,
                                        mtime_ms = excluded.mtime_ms,
                                        size = excluded.size,
                                        content_sha256 = excluded.content_sha256,
                                        projected_at_ms = excluded.projected_at_ms
                                    """,
                                    (path, kind, mode, mtime_ms, size, sha, now_ms),
                                )
                                report["pushed_to_db"] += 1
                            else:
                                _materialize_entry(self.home_dir, db)
                                _upsert_projection_from_disk(conn, self.home_dir, path, db, now_ms)
                                report["pulled_to_disk"] += 1

            disk_deletes.sort(key=lambda p: (p.count("/"), p), reverse=True)
            for path in disk_deletes:
                _remove_disk_entry(self.home_dir, path)
                conn.execute("DELETE FROM home_projection_state WHERE path = ?", (path,))
                report["deleted_from_disk"] += 1

            db_deletes.sort(key=lambda p: (p.count("/"), p), reverse=True)
            for path in db_deletes:
                conn.execute("DELETE FROM home_files WHERE path = ?", (path,))
                conn.execute("DELETE FROM home_projection_state WHERE path = ?", (path,))
                conn.execute(
                    """
                    INSERT INTO home_tombstones (path, deleted_at_ms) VALUES (?, ?)
                    ON CONFLICT(path) DO UPDATE SET deleted_at_ms = excluded.deleted_at_ms
                    """,
                    (path, now_ms),
                )
                report["deleted_from_db"] += 1

            conn.execute("COMMIT")
            return report
        except Exception:
            with contextlib.suppress(sqlite3.Error):
                conn.execute("ROLLBACK")
            raise
        finally:
            conn.close()
