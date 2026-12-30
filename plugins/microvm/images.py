"""Self-managed guest rootfs/kernel image downloader, SHA-256 verifier, and rollback store.

Guest images are NEVER bundled inside the Shenko binary or this plugin directory.
Everything lives inside ``SHENKO_PLUGIN_DATA/images/``:

  state.json            installed images with current + previous versions for rollback
  downloads/<sha256>    partial/in-progress downloads (resumed via HTTP Range)
  store/<id>/<version>/ unpacked/verified immutable image files (rootfs, optional kernel/initrd)
"""

from __future__ import annotations

import contextlib
import hashlib
import http.client
import json
import os
import re
import shutil
import time
import urllib.error
import urllib.parse
import urllib.request
from pathlib import Path
from typing import Any

from config import file_lock, read_json, write_json

SPARE_BYTES = 256 << 20  # Keep at least 256 MiB spare disk headroom
MAX_DOWNLOAD_ATTEMPTS = 4
USER_AGENT = "shenko-plugin-microvm/1.0"

IMAGE_ID_RE = re.compile(r"^[a-z0-9][a-z0-9._-]{0,63}$")
IMAGE_VERSION_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._+-]{0,63}$")
ALLOWED_DISK_FORMATS = frozenset({"qcow2", "raw"})

# Built-in default catalog metadata (minimal cloud/microvm images; URLs and digests can be
# overridden or extended via SHENKO_PLUGIN_DATA/config.json `image_catalog_url` or
# `images/catalog.json`, or pulled directly with explicit `url` + `sha256`).
DEFAULT_CATALOG: list[dict[str, Any]] = [
    {
        "id": "alpine-3.21-x86_64",
        "arch": "x86_64",
        "os": "linux",
        "version": "3.21.3",
        "format": "qcow2",
        "size_bytes": 46_000_000,
        "url": "https://dl-cdn.alpinelinux.org/alpine/v3.21/releases/cloud/nocloud_alpine-3.21.3-x86_64-bios-cloudinit-r0.qcow2",
        "sha256": None,
        "description": "Minimal Alpine 3.21 x86_64 cloud-init qcow2 (~45 MiB); supply verified sha256 or catalog override before pulling.",
    },
    {
        "id": "alpine-3.21-aarch64",
        "arch": "aarch64",
        "os": "linux",
        "version": "3.21.3",
        "format": "qcow2",
        "size_bytes": 46_000_000,
        "url": "https://dl-cdn.alpinelinux.org/alpine/v3.21/releases/cloud/nocloud_alpine-3.21.3-aarch64-uefi-cloudinit-r0.qcow2",
        "sha256": None,
        "description": "Minimal Alpine 3.21 aarch64 cloud-init qcow2 (~45 MiB) for ARM64 Linux/macOS/Android hosts.",
    },
]


class ImageError(Exception):
    """Raised when an image download, checksum verification, or rollback fails."""


def validate_image_id(image_id: str) -> str:
    """Strictly validate an image identifier so it can never traverse directories."""
    if (
        not isinstance(image_id, str)
        or not image_id
        or ".." in image_id
        or "/" in image_id
        or "\\" in image_id
        or "\x00" in image_id
        or not IMAGE_ID_RE.fullmatch(image_id)
    ):
        raise ImageError(
            f"invalid image id {image_id!r}: must match ^[a-z0-9][a-z0-9._-]{{0,63}}$ with no '..' or path separators"
        )
    return image_id


def validate_image_version(version: str) -> str:
    """Strictly validate an image version tag so it can never traverse directories."""
    if (
        not isinstance(version, str)
        or not version
        or ".." in version
        or "/" in version
        or "\\" in version
        or "\x00" in version
        or not IMAGE_VERSION_RE.fullmatch(version)
    ):
        raise ImageError(
            f"invalid image version {version!r}: must match ^[A-Za-z0-9][A-Za-z0-9._+-]{{0,63}}$ with no '..' or path separators"
        )
    return version


def validate_disk_format(disk_format: str) -> str:
    """Allowlist only supported VM disk image formats."""
    if not isinstance(disk_format, str) or disk_format not in ALLOWED_DISK_FORMATS:
        allowed = ", ".join(sorted(ALLOWED_DISK_FORMATS))
        raise ImageError(f"unsupported disk format {disk_format!r}: must be one of {allowed}")
    return disk_format


def _assert_confined_path(path: Path, parent: Path, *, allow_same: bool = False) -> Path:
    """Verify `path` resolves strictly within `parent` (defense-in-depth against traversal)."""
    parent_resolved = parent.resolve()
    resolved = path.resolve()
    if not resolved.is_relative_to(parent_resolved):
        raise ImageError(f"refused path {path}: escapes store boundary {parent_resolved}")
    if not allow_same and resolved == parent_resolved:
        raise ImageError(f"refused path {path}: must name a subdirectory inside {parent_resolved}")
    return resolved


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as handle:
        while chunk := handle.read(1 << 20):
            digest.update(chunk)
    return digest.hexdigest()


class ImageStore:
    """Manages self-downloaded, SHA-256 verified guest images with rollback."""

    def __init__(self, data_dir: Path, catalog_url: str | None = None, spare_bytes: int = SPARE_BYTES):
        self.data_dir = data_dir.resolve()
        self.root = self.data_dir / "images"
        self.store_dir = self.root / "store"
        self.downloads_dir = self.root / "downloads"
        self.state_path = self.root / "state.json"
        self.lock_path = self.root / "images.lock"
        self.catalog_url = catalog_url
        self.spare_bytes = spare_bytes
        self.store_dir.mkdir(parents=True, exist_ok=True)
        self.downloads_dir.mkdir(parents=True, exist_ok=True)

    def _load_state(self) -> dict[str, Any]:
        raw = read_json(self.state_path, {})
        if not isinstance(raw, dict):
            raw = {}
        raw.setdefault("images", {})
        return raw

    def _save_state(self, state: dict[str, Any]) -> None:
        write_json(self.state_path, state)

    def load_catalog(self) -> list[dict[str, Any]]:
        """Load catalog from local override, configured URL, or built-in defaults."""
        local_override = self.root / "catalog.json"
        if local_override.is_file():
            loaded = read_json(local_override, [])
            if isinstance(loaded, list):
                return loaded
            if isinstance(loaded, dict) and isinstance(loaded.get("images"), list):
                return loaded["images"]
        if self.catalog_url:
            try:
                req = urllib.request.Request(self.catalog_url, headers={"User-Agent": USER_AGENT})
                with urllib.request.urlopen(req, timeout=20) as resp:
                    loaded = json.loads(resp.read(4 << 20).decode("utf-8"))
                if isinstance(loaded, list):
                    return loaded
                if isinstance(loaded, dict) and isinstance(loaded.get("images"), list):
                    return loaded["images"]
            except Exception:
                pass
        return list(DEFAULT_CATALOG)

    def list_images(self) -> dict[str, Any]:
        with file_lock(self.lock_path, shared=True):
            state = self._load_state()
        installed = []
        for image_id, rec in sorted(state["images"].items()):
            cur = rec.get("current")
            prev = rec.get("previous")
            if cur and not Path(cur["path"]).is_file():
                cur = None
            installed.append({
                "id": image_id,
                "current": cur,
                "previous": prev,
                "rollback_available": bool(prev and Path(prev["path"]).is_file()),
            })
        return {
            "installed": installed,
            "catalog": self.load_catalog(),
            "store_dir": str(self.store_dir),
        }

    def get_installed(self, image_id: str) -> dict[str, Any] | None:
        image_id = validate_image_id(image_id)
        with file_lock(self.lock_path, shared=True):
            state = self._load_state()
        rec = state["images"].get(image_id)
        if not rec or not rec.get("current"):
            return None
        cur = rec["current"]
        img_dir = _assert_confined_path(self.store_dir / image_id, self.store_dir)
        cur_path = _assert_confined_path(Path(cur["path"]), img_dir)
        if not cur_path.is_file():
            return None
        return cur

    def _check_disk_headroom(self, needed_bytes: int, purpose: str) -> None:
        free = shutil.disk_usage(self.root).free
        if free < needed_bytes + self.spare_bytes:
            raise ImageError(
                f"insufficient disk space to {purpose}: "
                f"{(needed_bytes + self.spare_bytes) // (1 << 20)} MiB needed, "
                f"{free // (1 << 20)} MiB free"
            )

    def _download_with_resume(self, url: str, expected_sha256: str, expected_size: int | None = None) -> Path:
        parsed = urllib.parse.urlparse(url)
        expected_sha256 = expected_sha256.lower()
        target = self.downloads_dir / f"{expected_sha256}.part"

        if parsed.scheme == "file":
            src = Path(urllib.request.url2pathname(parsed.path))
            if not src.is_file():
                raise ImageError(f"local image file not found: {src}")
            self._check_disk_headroom(src.stat().st_size, f"stage {src.name}")
            shutil.copy2(src, target)
            actual = sha256_file(target)
            if actual != expected_sha256:
                target.unlink(missing_ok=True)
                raise ImageError(
                    f"SHA-256 mismatch for {url}: expected {expected_sha256}, got {actual}"
                )
            return target

        if parsed.scheme not in ("http", "https"):
            raise ImageError(f"unsupported image URL scheme {parsed.scheme!r}")

        if expected_size:
            self._check_disk_headroom(expected_size, f"download {url}")

        have = target.stat().st_size if target.exists() else 0
        if expected_size and have > expected_size:
            target.unlink(missing_ok=True)
            have = 0

        furthest = have
        failures = 0
        while True:
            req = urllib.request.Request(url, headers={"User-Agent": USER_AGENT})
            if have > 0:
                req.add_header("Range", f"bytes={have}-")
            try:
                with urllib.request.urlopen(req, timeout=60) as resp:
                    status = getattr(resp, "status", 200)
                    content_range = resp.headers.get("Content-Range", "")
                    content_length_hdr = resp.headers.get("Content-Length")
                    total = expected_size
                    if content_range and "/" in content_range:
                        tail = content_range.rsplit("/", 1)[-1]
                        if tail.isdigit():
                            total = int(tail)
                    elif content_length_hdr and content_length_hdr.isdigit() and status == 200:
                        total = int(content_length_hdr)
                    if total:
                        self._check_disk_headroom(max(0, total - have), f"download {url}")

                    mode = "ab"
                    if have > 0 and not content_range.startswith(f"bytes {have}-"):
                        # Server ignored Range and sent from byte 0.
                        mode = "wb"
                        have = 0

                    with open(target, mode) as out:
                        while chunk := resp.read(1 << 20):
                            out.write(chunk)
                            have += len(chunk)
                            if total and have > total:
                                raise ImageError(
                                    f"server sent more bytes than announced ({have} > {total})"
                                )
                        out.flush()
                        os.fsync(out.fileno())
                if total is None or have >= total:
                    break
            except ImageError:
                target.unlink(missing_ok=True)
                raise
            except (OSError, urllib.error.URLError, http.client.HTTPException) as exc:
                failures = 1 if have > furthest else failures + 1
                furthest = max(furthest, have)
                if failures >= MAX_DOWNLOAD_ATTEMPTS:
                    raise ImageError(
                        f"download failed after {have} bytes (partial file kept for resume): {exc}"
                    ) from exc
                time.sleep(min(2.0, 0.25 * (2 ** failures)))

        actual = sha256_file(target)
        if actual != expected_sha256:
            target.unlink(missing_ok=True)
            raise ImageError(
                f"SHA-256 verification failed for {url}: expected {expected_sha256}, got {actual}"
            )
        return target

    def pull(
        self,
        *,
        image_id: str | None = None,
        url: str | None = None,
        sha256: str | None = None,
        arch: str = "x86_64",
        version: str | None = None,
        disk_format: str | None = None,
    ) -> dict[str, Any]:
        """Download, SHA-256 verify, and atomically publish an image (keeping previous for rollback)."""
        catalog = {entry["id"]: entry for entry in self.load_catalog() if "id" in entry}
        if image_id is not None:
            image_id = validate_image_id(image_id)
        entry = catalog.get(image_id) if image_id else None

        resolved_id = image_id or (entry["id"] if entry else None)
        if not resolved_id:
            raise ImageError("provide either a catalog `image` id or both `image` name and `url`")
        resolved_id = validate_image_id(resolved_id)

        resolved_url = url or (entry.get("url") if entry else None)
        resolved_sha = (sha256 or (entry.get("sha256") if entry else None) or "").strip().lower()
        resolved_arch = arch or (entry.get("arch") if entry else "x86_64")
        raw_version = version if version is not None else ((entry.get("version") if entry else None) or resolved_sha[:12])
        raw_format = disk_format if disk_format is not None else (
            (entry.get("format") if entry else None)
            or ("qcow2" if (resolved_url or "").endswith(".qcow2") else "raw")
        )
        expected_size = entry.get("size_bytes") if entry and not url else None

        if not resolved_url:
            raise ImageError(f"image {resolved_id!r} has no URL in catalog; pass explicit `url` and `sha256`")
        if len(resolved_sha) != 64 or any(c not in "0123456789abcdef" for c in resolved_sha):
            raise ImageError(
                f"refusing unverified image download for {resolved_id!r}: a 64-hex SHA-256 digest is required"
            )
        resolved_version = validate_image_version(str(raw_version))
        resolved_format = validate_disk_format(str(raw_format))

        with file_lock(self.lock_path):
            state = self._load_state()
            existing = state["images"].get(resolved_id, {})
            cur = existing.get("current")
            if cur and cur.get("sha256") == resolved_sha and Path(cur["path"]).is_file():
                return {"outcome": "already_installed", "image": cur}

            img_dir = _assert_confined_path(self.store_dir / resolved_id, self.store_dir)
            ver_dir = _assert_confined_path(img_dir / f"{resolved_version}-{resolved_sha[:8]}", img_dir)
            staging_dir = _assert_confined_path(img_dir / f".staging-{resolved_sha[:12]}-{os.getpid()}", img_dir)

            downloaded = self._download_with_resume(resolved_url, resolved_sha, expected_size)
            size_bytes = downloaded.stat().st_size
            # Many publishers name a qcow2 image `.img`; the file itself knows.
            with open(downloaded, "rb") as image:
                if image.read(4) == b"QFI\xfb":
                    resolved_format = "qcow2"

            # Publish into immutable version directory atomically.
            img_dir.mkdir(parents=True, exist_ok=True)
            shutil.rmtree(staging_dir, ignore_errors=True)
            staging_dir.mkdir(parents=True, exist_ok=True)
            filename = f"rootfs.{resolved_format}"
            dest_file = _assert_confined_path(staging_dir / filename, staging_dir)
            os.replace(downloaded, dest_file)
            os.chmod(dest_file, 0o444)

            if ver_dir.exists():
                shutil.rmtree(staging_dir, ignore_errors=True)
            else:
                os.replace(staging_dir, ver_dir)

            record = {
                "id": resolved_id,
                "version": resolved_version,
                "arch": resolved_arch,
                "format": resolved_format,
                "sha256": resolved_sha,
                "size_bytes": size_bytes,
                "source_url": resolved_url,
                "path": str(ver_dir / filename),
                "verified_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
            }

            prev = cur if cur and cur.get("sha256") != resolved_sha else existing.get("previous")
            state["images"][resolved_id] = {"current": record, "previous": prev}
            self._save_state(state)
            self._prune_unreferenced(img_dir, record, prev)
            return {"outcome": "installed", "image": record, "previous": prev}

    def rollback(self, image_id: str) -> dict[str, Any]:
        """Atomically switch an image back to its retained previous verified version."""
        image_id = validate_image_id(image_id)
        img_dir = _assert_confined_path(self.store_dir / image_id, self.store_dir)
        with file_lock(self.lock_path):
            state = self._load_state()
            rec = state["images"].get(image_id)
            if not rec or not rec.get("previous"):
                raise ImageError(f"image {image_id!r} has no previous version to roll back to")
            prev = rec["previous"]
            prev_path = _assert_confined_path(Path(prev["path"]), img_dir)
            if not prev_path.is_file():
                raise ImageError(f"previous image file for {image_id!r} is missing on disk")
            actual = sha256_file(prev_path)
            if actual != prev["sha256"]:
                raise ImageError(f"previous image {image_id!r} failed SHA-256 integrity re-check")
            rec["current"], rec["previous"] = prev, rec.get("current")
            state["images"][image_id] = rec
            self._save_state(state)
            return {"outcome": "rolled_back", "image": rec["current"], "previous": rec["previous"]}

    def _prune_unreferenced(
        self, img_dir: Path, current: dict[str, Any] | None, previous: dict[str, Any] | None
    ) -> None:
        confined_img_dir = _assert_confined_path(img_dir, self.store_dir)
        keep_dirs = {
            Path(slot["path"]).parent.name for slot in (current, previous) if slot and slot.get("path")
        }
        for child in list(confined_img_dir.iterdir()):
            if child.is_dir() and child.name not in keep_dirs:
                confined_child = _assert_confined_path(child, confined_img_dir)
                with contextlib.suppress(OSError):
                    shutil.rmtree(confined_child)
