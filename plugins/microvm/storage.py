"""VM disks: a plain persistent disk, or one with snapshots.

- `persistent`: one disk per VM; snapshot and rollback are refused.
- `snapshot`: thin qcow2 layers over an immutable base image, made by `qemu-img`.
  `snapshot` seals the current layer and starts a new one on top; `rollback`
  starts a new layer on an earlier one, and what came later stays reachable.

This is about the VM's whole system disk and needs the VM stopped. The files
the subject works on live in `/work`, see `workspace.py`.
"""

from __future__ import annotations

import contextlib
import hashlib
import json
import os
import shutil
import subprocess
import time
import uuid
from pathlib import Path
from typing import Any

from config import file_lock, read_json, write_json


class StorageError(Exception):
    """Raised on unsupported storage operations or integrity violations."""


def _sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def _sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as handle:
        while chunk := handle.read(1 << 20):
            h.update(chunk)
    return h.hexdigest()


def _create_sparse_file(path: Path, size_mib: int) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "wb") as handle:
        handle.truncate(size_mib * 1024 * 1024)


class VMStorage:
    """The disks of all VMs and their snapshots."""

    def __init__(self, storage_root: Path, qemu_img_bin: str | None = None):
        self.root = storage_root.resolve()
        self.bases_dir = self.root / "bases"
        self.vms_dir = self.root / "vms"
        self.qemu_img = qemu_img_bin or shutil.which("qemu-img")
        self.bases_dir.mkdir(parents=True, exist_ok=True)
        self.vms_dir.mkdir(parents=True, exist_ok=True)

    def _vm_dir(self, vm_name: str) -> Path:
        return self.vms_dir / vm_name

    def _meta_path(self, vm_name: str) -> Path:
        return self._vm_dir(vm_name) / "storage.json"

    def _lock_path(self, vm_name: str) -> Path:
        return self._vm_dir(vm_name) / "storage.lock"

    def _ensure_content_addressed_base(self, base_image: dict[str, Any] | None, disk_mib: int) -> dict[str, Any]:
        """Store or link an immutable base image under bases/<sha256>/."""
        if base_image and Path(base_image["path"]).is_file():
            digest = base_image["sha256"]
            fmt = base_image.get("format") or "raw"
            base_dir = self.bases_dir / digest
            base_dir.mkdir(parents=True, exist_ok=True)
            base_file = base_dir / f"base.{fmt}"
            if not base_file.is_file():
                try:
                    os.link(base_image["path"], base_file)
                except OSError:
                    shutil.copy2(base_image["path"], base_file)
                with contextlib.suppress(OSError):
                    os.chmod(base_file, 0o444)
            return {
                "digest": digest,
                "format": fmt,
                "path": str(base_file),
                "source_image_id": base_image.get("id"),
            }

        # Synthetic empty sparse base (still content-addressed by its manifest).
        key = _sha256_bytes(f"empty-sparse-raw-{disk_mib}MiB".encode())
        base_dir = self.bases_dir / key
        base_dir.mkdir(parents=True, exist_ok=True)
        base_file = base_dir / "base.raw"
        if not base_file.is_file():
            _create_sparse_file(base_file, disk_mib)
            with contextlib.suppress(OSError):
                os.chmod(base_file, 0o444)
        return {
            "digest": key,
            "format": "raw",
            "path": str(base_file),
            "source_image_id": None,
        }

    def provision(
        self,
        vm_name: str,
        *,
        storage_mode: str,
        disk_mib: int,
        base_image: dict[str, Any] | None = None,
    ) -> dict[str, Any]:
        if storage_mode not in ("persistent", "snapshot"):
            raise StorageError(f"unsupported storage_mode {storage_mode!r}: choose 'snapshot' or 'persistent'")
        vm_dir = self._vm_dir(vm_name)
        vm_dir.mkdir(parents=True, exist_ok=True)

        with file_lock(self._lock_path(vm_name)):
            if storage_mode == "persistent":
                return self._provision_persistent(vm_name, vm_dir, disk_mib, base_image)
            return self._provision_snapshot(vm_name, vm_dir, disk_mib, base_image)

    def _grow(self, disk: Path, fmt: str, disk_mib: int) -> None:
        """Give an image-based disk the size that was asked for; never shrink it."""
        if fmt == "raw":
            if disk.stat().st_size < disk_mib << 20:
                os.truncate(disk, disk_mib << 20)
            return
        if not self.qemu_img:
            raise StorageError("a qcow2 image needs qemu-img (package qemu-utils)")
        info = subprocess.run(
            [self.qemu_img, "info", "--output=json", str(disk)], check=True, capture_output=True, text=True,
        )
        if json.loads(info.stdout)["virtual-size"] < disk_mib << 20:
            subprocess.run([self.qemu_img, "resize", "-f", fmt, str(disk), f"{disk_mib}M"], check=True, capture_output=True)

    def _provision_persistent(
        self, vm_name: str, vm_dir: Path, disk_mib: int, base_image: dict[str, Any] | None
    ) -> dict[str, Any]:
        if base_image and Path(base_image["path"]).is_file():
            fmt = base_image.get("format") or "raw"
            disk_path = vm_dir / f"persistent.{fmt}"
            shutil.copy2(base_image["path"], disk_path)
            os.chmod(disk_path, 0o644)
            self._grow(disk_path, fmt, disk_mib)
            base_digest = base_image["sha256"]
        else:
            fmt = "raw"
            disk_path = vm_dir / "persistent.raw"
            _create_sparse_file(disk_path, disk_mib)
            base_digest = None

        meta = {
            "vm": vm_name,
            "storage_mode": "persistent",
            "rollback_supported": False,
            "rollback_scope": "none",
            "cow_mechanism": "none",
            "disk_path": str(disk_path),
            "disk_format": fmt,
            "disk_mib": disk_mib,
            "base_digest": base_digest,
            "active_snapshot": None,
            "nodes": {},
            "branches": {},
            "note": "Non-rollbackable persistent disk mode: writes go directly to the VM disk; snapshots and rollback are disabled.",
        }
        write_json(self._meta_path(vm_name), meta)
        return meta

    def _provision_snapshot(
        self, vm_name: str, vm_dir: Path, disk_mib: int, base_image: dict[str, Any] | None
    ) -> dict[str, Any]:
        if not self.qemu_img:
            raise StorageError("storage_mode 'snapshot' needs qemu-img (package qemu-utils); without it use 'persistent'")
        base = self._ensure_content_addressed_base(base_image, disk_mib)
        layers_dir = vm_dir / "layers"
        layers_dir.mkdir(parents=True, exist_ok=True)

        now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())

        root_snap_id = "snap-base"
        root_node = {
            "id": root_snap_id,
            "parent_id": None,
            "label": "base",
            "created_at": now,
            "immutable": True,
            "layer_path": base["path"],
            "layer_format": base["format"],
            "digest": base["digest"],
            "delta_bytes": 0,
        }

        active_layer = self._spawn_writable_layer(
            vm_dir=vm_dir,
            parent_node=root_node,
        )
        self._grow(Path(active_layer["disk_path"]), "qcow2", disk_mib)

        meta = {
            "vm": vm_name,
            "storage_mode": "snapshot",
            "rollback_supported": True,
            "rollback_scope": "vm_root_disk_qcow2",
            "cow_mechanism": "qcow2_backing",
            "base_digest": base["digest"],
            "base_path": base["path"],
            "base_format": base["format"],
            "disk_mib": disk_mib,
            "active_head": root_snap_id,
            "active_branch": "main",
            "active_layer": active_layer,
            "disk_path": active_layer["disk_path"],
            "disk_format": active_layer["disk_format"],
            "nodes": {root_snap_id: root_node},
            "branches": {"main": root_snap_id},
            "history": [
                {"at": now, "op": "init", "head": root_snap_id, "branch": "main"}
            ],
            "note": "Snapshots and rollback cover the VM's root disk; stop the VM first.",
        }
        write_json(self._meta_path(vm_name), meta)
        return meta

    def _spawn_writable_layer(
        self,
        *,
        vm_dir: Path,
        parent_node: dict[str, Any],
    ) -> dict[str, Any]:
        layer_id = f"work-{uuid.uuid4().hex[:10]}"
        layer_dir = vm_dir / "layers" / layer_id
        layer_dir.mkdir(parents=True, exist_ok=True)

        overlay = layer_dir / "delta.qcow2"
        subprocess.run(
            [
                self.qemu_img,
                "create",
                "-f", "qcow2",
                "-b", parent_node["layer_path"],
                "-F", parent_node["layer_format"],
                str(overlay),
            ],
            check=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        return {
            "id": layer_id,
            "parent_id": parent_node["id"],
            "dir": str(layer_dir),
            "disk_path": str(overlay),
            "disk_format": "qcow2",
        }

    def inspect(self, vm_name: str) -> dict[str, Any]:
        meta = read_json(self._meta_path(vm_name))
        if not meta:
            raise StorageError(f"no storage metadata found for VM {vm_name!r}")
        if meta["storage_mode"] == "layerfs" and meta["cow_mechanism"] == "qcow2_backing":
            meta["storage_mode"] = "snapshot"  # the same disk layers, under their first name
        return meta

    def snapshot(self, vm_name: str, label: str = "") -> dict[str, Any]:
        """Seal current writable delta as an immutable DAG snapshot node."""
        with file_lock(self._lock_path(vm_name)):
            meta = self.inspect(vm_name)
            if not meta["rollback_supported"]:
                raise StorageError(
                    f"VM {vm_name!r} uses storage_mode='persistent' (rollback_supported=false); "
                    "snapshots are not supported on non-rollbackable persistent disks"
                )

            active = meta["active_layer"]
            now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
            seq = len(meta["nodes"])
            snap_id = f"snap-{seq:03d}-{uuid.uuid4().hex[:6]}"

            layer_path = Path(active["disk_path"])
            with contextlib.suppress(OSError):
                os.chmod(layer_path, 0o444)
            digest = _sha256_file(layer_path)
            delta_bytes = layer_path.stat().st_size
            node = {
                "id": snap_id,
                "parent_id": meta["active_head"],
                "label": label or f"snapshot-{seq}",
                "created_at": now,
                "immutable": True,
                "layer_path": str(layer_path),
                "layer_format": "qcow2",
                "digest": digest,
                "delta_bytes": delta_bytes,
            }

            meta["nodes"][snap_id] = node
            meta["active_head"] = snap_id
            branch = meta.get("active_branch") or "main"
            meta["branches"][branch] = snap_id

            next_active = self._spawn_writable_layer(
                vm_dir=self._vm_dir(vm_name),
                parent_node=node,
            )
            meta["active_layer"] = next_active
            meta["disk_path"] = next_active["disk_path"]
            meta["disk_format"] = next_active["disk_format"]
            meta.setdefault("history", []).append(
                {"at": now, "op": "snapshot", "snapshot_id": snap_id, "parent_id": node["parent_id"], "label": node["label"]}
            )
            write_json(self._meta_path(vm_name), meta)
            return {
                "vm": vm_name,
                "snapshot": node,
                "active_head": snap_id,
                "rollback_supported": True,
            }

    def rollback(self, vm_name: str, snapshot_id: str) -> dict[str, Any]:
        """Instant DAG pointer-switch rollback preserving prior history branches."""
        with file_lock(self._lock_path(vm_name)):
            meta = self.inspect(vm_name)
            if not meta["rollback_supported"]:
                raise StorageError(
                    f"VM {vm_name!r} uses storage_mode='persistent' (rollback_supported=false); "
                    "rollback is not supported on non-rollbackable persistent disks"
                )
            target = meta["nodes"].get(snapshot_id)
            if not target:
                available = ", ".join(sorted(meta["nodes"].keys()))
                raise StorageError(f"unknown snapshot {snapshot_id!r} for VM {vm_name!r}; known: {available}")

            previous_head = meta["active_head"]
            now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())

            old_active_dir = Path(meta["active_layer"]["dir"])

            # Preserve previous head as a named historical branch if we moved backwards.
            if previous_head != snapshot_id:
                archive_branch = f"before-rollback-{len(meta.get('history', []))}"
                meta["branches"][archive_branch] = previous_head

            # Instant DAG pointer switch to target snapshot + spawn clean writable delta.
            next_active = self._spawn_writable_layer(
                vm_dir=self._vm_dir(vm_name),
                parent_node=target,
            )
            # The base image may be smaller than the disk that was asked for.
            self._grow(Path(next_active["disk_path"]), "qcow2", int(meta["disk_mib"]))
            meta["active_head"] = snapshot_id
            meta["branches"][meta.get("active_branch") or "main"] = snapshot_id
            meta["active_layer"] = next_active
            meta["disk_path"] = next_active["disk_path"]
            meta["disk_format"] = next_active["disk_format"]
            meta.setdefault("history", []).append(
                {"at": now, "op": "rollback", "from": previous_head, "to": snapshot_id}
            )
            write_json(self._meta_path(vm_name), meta)
            # Now the layer without a snapshot can go; the snapshots stay.
            if old_active_dir.exists() and not any(
                Path(n["layer_path"]).parent == old_active_dir for n in meta["nodes"].values()
            ):
                shutil.rmtree(old_active_dir, ignore_errors=True)
            return {
                "vm": vm_name,
                "rolled_back_from": previous_head,
                "active_head": snapshot_id,
                "snapshot": target,
                "branches": meta["branches"],
                "rollback_supported": True,
            }

    def list_snapshots(self, vm_name: str) -> dict[str, Any]:
        with file_lock(self._lock_path(vm_name), shared=True):
            meta = self.inspect(vm_name)
        if not meta["rollback_supported"]:
            return {
                "vm": vm_name,
                "storage_mode": meta["storage_mode"],
                "rollback_supported": False,
                "active_head": None,
                "snapshots": [],
                "branches": {},
                "note": meta.get("note", ""),
            }
        nodes = list(meta["nodes"].values())
        return {
            "vm": vm_name,
            "storage_mode": "snapshot",
            "rollback_supported": True,
            "base_digest": meta["base_digest"],
            "active_head": meta["active_head"],
            "branches": meta["branches"],
            "snapshots": nodes,
            "history": meta.get("history", [])[-20:],
            "note": meta.get("note", ""),
        }

    def destroy(self, vm_name: str) -> None:
        vm_dir = self._vm_dir(vm_name)
        if vm_dir.exists():
            shutil.rmtree(vm_dir, ignore_errors=True)
