"""Dual VM storage engine: non-rollbackable persistent disks AND self-contained LayerFS CoW DAG.

1. Persistent mode (`storage_mode="persistent"`):
   - Plain persistent disk per VM (`disks/<vm>/root.<fmt>`).
   - Honestly reports `rollback_supported: False` in status/lens.
   - Refuses `snapshot` / `rollback` with an explicit typed error (never fakes rollback).

2. LayerFS mode (`storage_mode="layerfs"`):
   - Completely self-contained inside `SHENKO_PLUGIN_DATA/storage/` (zero Shenko core coupling).
   - Immutable content-addressed base layer stored by SHA-256 digest.
   - Lightweight CoW delta layers:
       * `qcow2_backing` when `qemu-img` is installed and the base image is a VM disk image
         (thin qcow2 overlays chained off immutable parents).
       * `overlay_tree` pure-portable CoW delta layer fallback (works without root on Linux,
         macOS, and Android; tracks modified files + `.whiteouts.json` tombstones + SHA-256
         manifest; can be mounted via `fuse-overlayfs`/virtiofs or materialized cleanly).
   - Snapshot DAG with immutable nodes and instant pointer-switch rollback:
       * `snapshot` seals the current active delta layer as an immutable DAG node and spawns
         a fresh writable delta on top.
       * `rollback(snapshot_id)` preserves the prior branch in the DAG (K3/K8: history is
         never overwritten), moves `active_head` atomically to `snapshot_id`, and spawns a
         fresh writable delta branching from `snapshot_id`.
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


def _dir_size(path: Path) -> int:
    total = 0
    if path.is_file():
        return path.stat().st_size
    if not path.is_dir():
        return 0
    for root, _, files in os.walk(path):
        for fname in files:
            with contextlib.suppress(OSError):
                total += (Path(root) / fname).stat().st_size
    return total


def _create_sparse_file(path: Path, size_mib: int) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "wb") as handle:
        handle.truncate(size_mib * 1024 * 1024)


class VMStorage:
    """Self-contained dual storage manager for MicroVM disks and LayerFS DAGs."""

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
        if storage_mode not in ("persistent", "layerfs"):
            raise StorageError(f"unsupported storage_mode {storage_mode!r}: choose 'layerfs' or 'persistent'")
        vm_dir = self._vm_dir(vm_name)
        vm_dir.mkdir(parents=True, exist_ok=True)

        with file_lock(self._lock_path(vm_name)):
            if storage_mode == "persistent":
                return self._provision_persistent(vm_name, vm_dir, disk_mib, base_image)
            return self._provision_layerfs(vm_name, vm_dir, disk_mib, base_image)

    def _provision_persistent(
        self, vm_name: str, vm_dir: Path, disk_mib: int, base_image: dict[str, Any] | None
    ) -> dict[str, Any]:
        if base_image and Path(base_image["path"]).is_file():
            fmt = base_image.get("format") or "raw"
            disk_path = vm_dir / f"persistent.{fmt}"
            shutil.copy2(base_image["path"], disk_path)
            os.chmod(disk_path, 0o644)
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
            "root_disk_rollback_supported": False,
            "dag_rollback_supported": False,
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

    def _provision_layerfs(
        self, vm_name: str, vm_dir: Path, disk_mib: int, base_image: dict[str, Any] | None
    ) -> dict[str, Any]:
        base = self._ensure_content_addressed_base(base_image, disk_mib)
        layers_dir = vm_dir / "layers"
        layers_dir.mkdir(parents=True, exist_ok=True)

        use_qcow2 = bool(self.qemu_img)
        mechanism = "qcow2_backing" if use_qcow2 else "overlay_tree"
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
            mechanism=mechanism,
            disk_mib=disk_mib,
        )

        root_disk_backed = mechanism == "qcow2_backing"
        rollback_scope = "vm_root_disk_qcow2" if root_disk_backed else "overlay_tree_only"
        note = (
            "LayerFS qcow2 backing-chain CoW active: snapshots and rollback cover the VM root disk."
            if root_disk_backed
            else "LayerFS overlay_tree CoW DAG active for managed overlay files; VM raw boot disk rollback requires qemu-img (qcow2_backing) on a qcow2-capable backend."
        )
        meta = {
            "vm": vm_name,
            "storage_mode": "layerfs",
            "rollback_supported": root_disk_backed,
            "root_disk_rollback_supported": root_disk_backed,
            "dag_rollback_supported": True,
            "rollback_scope": rollback_scope,
            "cow_mechanism": mechanism,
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
            "note": note,
        }
        write_json(self._meta_path(vm_name), meta)
        return meta

    def _spawn_writable_layer(
        self,
        *,
        vm_dir: Path,
        parent_node: dict[str, Any],
        mechanism: str,
        disk_mib: int,
    ) -> dict[str, Any]:
        layer_id = f"work-{uuid.uuid4().hex[:10]}"
        layer_dir = vm_dir / "layers" / layer_id
        layer_dir.mkdir(parents=True, exist_ok=True)

        if mechanism == "qcow2_backing" and self.qemu_img:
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
                "upper_dir": None,
                "whiteouts_path": None,
            }

        # Portable overlay_tree mechanism (zero root, works on Linux/macOS/Android).
        upper_dir = layer_dir / "upper"
        upper_dir.mkdir(parents=True, exist_ok=True)
        whiteouts = layer_dir / "whiteouts.json"
        write_json(whiteouts, [])
        # Also materialize a thin writable raw disk copy reference for QEMU if needed.
        delta_disk = layer_dir / "delta.raw"
        _create_sparse_file(delta_disk, min(disk_mib, 64))
        return {
            "id": layer_id,
            "parent_id": parent_node["id"],
            "dir": str(layer_dir),
            "disk_path": str(delta_disk),
            "disk_format": "raw",
            "upper_dir": str(upper_dir),
            "whiteouts_path": str(whiteouts),
        }

    def inspect(self, vm_name: str) -> dict[str, Any]:
        meta = read_json(self._meta_path(vm_name))
        if not meta:
            raise StorageError(f"no storage metadata found for VM {vm_name!r}")
        return meta

    def write_overlay_file(self, vm_name: str, rel_path: str, content: bytes) -> None:
        """Write a file into the active LayerFS CoW upper delta (overlay_tree mode)."""
        rel = Path(rel_path.lstrip("/"))
        if ".." in rel.parts or rel.is_absolute():
            raise StorageError(f"unsafe relative overlay path: {rel_path!r}")
        with file_lock(self._lock_path(vm_name)):
            meta = self.inspect(vm_name)
            if meta["storage_mode"] != "layerfs" or meta["cow_mechanism"] != "overlay_tree":
                raise StorageError("direct overlay file writes apply to layerfs overlay_tree mode only")
            upper = Path(meta["active_layer"]["upper_dir"])
            target = upper / rel
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes(content)
            # Clear tombstone if this path was previously deleted in this delta.
            wo_path = Path(meta["active_layer"]["whiteouts_path"])
            whiteouts = [p for p in read_json(wo_path, []) if p != str(rel)]
            write_json(wo_path, whiteouts)

    def delete_overlay_file(self, vm_name: str, rel_path: str) -> None:
        """Record a whiteout tombstone in the active LayerFS CoW upper delta."""
        rel = Path(rel_path.lstrip("/"))
        if ".." in rel.parts or rel.is_absolute():
            raise StorageError(f"unsafe relative overlay path: {rel_path!r}")
        with file_lock(self._lock_path(vm_name)):
            meta = self.inspect(vm_name)
            if meta["storage_mode"] != "layerfs" or meta["cow_mechanism"] != "overlay_tree":
                raise StorageError("direct overlay file deletes apply to layerfs overlay_tree mode only")
            upper = Path(meta["active_layer"]["upper_dir"])
            target = upper / rel
            if target.exists():
                target.unlink()
            wo_path = Path(meta["active_layer"]["whiteouts_path"])
            whiteouts = read_json(wo_path, [])
            if str(rel) not in whiteouts:
                whiteouts.append(str(rel))
                write_json(wo_path, sorted(whiteouts))

    def read_overlay_tree(self, vm_name: str) -> dict[str, bytes]:
        """Resolve the current merged LayerFS view by replaying ancestor layers -> active delta."""
        with file_lock(self._lock_path(vm_name), shared=True):
            meta = self.inspect(vm_name)
            if meta["storage_mode"] != "layerfs" or meta["cow_mechanism"] != "overlay_tree":
                raise StorageError("overlay tree view is only available for layerfs overlay_tree mode")
            chain: list[dict[str, Any]] = []
            cursor = meta["active_head"]
            while cursor is not None:
                node = meta["nodes"][cursor]
                chain.append(node)
                cursor = node["parent_id"]
            chain.reverse()

            merged: dict[str, bytes] = {}

            def apply_layer(upper_dir: Path | None, wo_path: Path | None) -> None:
                if wo_path and wo_path.is_file():
                    for removed in read_json(wo_path, []):
                        merged.pop(removed, None)
                if upper_dir and upper_dir.is_dir():
                    for root, _, files in os.walk(upper_dir):
                        for fname in sorted(files):
                            full = Path(root) / fname
                            key = str(full.relative_to(upper_dir))
                            merged[key] = full.read_bytes()

            for node in chain:
                if node.get("upper_dir"):
                    apply_layer(Path(node["upper_dir"]), Path(node["whiteouts_path"]))
            active = meta["active_layer"]
            apply_layer(Path(active["upper_dir"]), Path(active["whiteouts_path"]))
            return merged

    def _compute_overlay_digest(self, upper_dir: Path, whiteouts_path: Path) -> str:
        manifest: dict[str, Any] = {
            "whiteouts": sorted(read_json(whiteouts_path, [])),
            "files": {},
        }
        if upper_dir.is_dir():
            for root, _, files in os.walk(upper_dir):
                for fname in sorted(files):
                    full = Path(root) / fname
                    rel = str(full.relative_to(upper_dir))
                    manifest["files"][rel] = _sha256_file(full)
        return _sha256_bytes(json.dumps(manifest, sort_keys=True).encode())

    def snapshot(self, vm_name: str, label: str = "") -> dict[str, Any]:
        """Seal current writable delta as an immutable DAG snapshot node."""
        with file_lock(self._lock_path(vm_name)):
            meta = self.inspect(vm_name)
            if not meta.get("dag_rollback_supported"):
                raise StorageError(
                    f"VM {vm_name!r} uses storage_mode='persistent' (rollback_supported=false); "
                    "snapshots are not supported on non-rollbackable persistent disks"
                )

            active = meta["active_layer"]
            mechanism = meta["cow_mechanism"]
            now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
            seq = len(meta["nodes"])
            snap_id = f"snap-{seq:03d}-{uuid.uuid4().hex[:6]}"

            if mechanism == "qcow2_backing":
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
            else:
                upper = Path(active["upper_dir"])
                wo = Path(active["whiteouts_path"])
                digest = self._compute_overlay_digest(upper, wo)
                delta_bytes = _dir_size(upper)
                # Seal upper delta read-only.
                for root, _, files in os.walk(upper):
                    for fname in files:
                        with contextlib.suppress(OSError):
                            os.chmod(Path(root) / fname, 0o444)
                with contextlib.suppress(OSError):
                    os.chmod(wo, 0o444)
                node = {
                    "id": snap_id,
                    "parent_id": meta["active_head"],
                    "label": label or f"snapshot-{seq}",
                    "created_at": now,
                    "immutable": True,
                    "layer_path": active["disk_path"],
                    "layer_format": "raw",
                    "upper_dir": str(upper),
                    "whiteouts_path": str(wo),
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
                mechanism=mechanism,
                disk_mib=meta["disk_mib"],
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
                "rollback_supported": bool(meta.get("root_disk_rollback_supported")),
                "root_disk_rollback_supported": bool(meta.get("root_disk_rollback_supported")),
                "dag_rollback_supported": True,
                "rollback_scope": meta.get("rollback_scope", "overlay_tree_only"),
                "cow_mechanism": mechanism,
            }

    def rollback(self, vm_name: str, snapshot_id: str) -> dict[str, Any]:
        """Instant DAG pointer-switch rollback preserving prior history branches."""
        with file_lock(self._lock_path(vm_name)):
            meta = self.inspect(vm_name)
            if not meta.get("dag_rollback_supported"):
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

            # Discard the uncommitted active scratch delta (sealed snapshots stay intact in the DAG!).
            old_active_dir = Path(meta["active_layer"]["dir"])
            if old_active_dir.exists() and not any(
                Path(n["layer_path"]).parent == old_active_dir for n in meta["nodes"].values()
            ):
                shutil.rmtree(old_active_dir, ignore_errors=True)

            # Preserve previous head as a named historical branch if we moved backwards.
            if previous_head != snapshot_id:
                archive_branch = f"before-rollback-{len(meta.get('history', []))}"
                meta["branches"][archive_branch] = previous_head

            # Instant DAG pointer switch to target snapshot + spawn clean writable delta.
            next_active = self._spawn_writable_layer(
                vm_dir=self._vm_dir(vm_name),
                parent_node=target,
                mechanism=meta["cow_mechanism"],
                disk_mib=meta["disk_mib"],
            )
            meta["active_head"] = snapshot_id
            meta["branches"][meta.get("active_branch") or "main"] = snapshot_id
            meta["active_layer"] = next_active
            meta["disk_path"] = next_active["disk_path"]
            meta["disk_format"] = next_active["disk_format"]
            meta.setdefault("history", []).append(
                {"at": now, "op": "rollback", "from": previous_head, "to": snapshot_id}
            )
            write_json(self._meta_path(vm_name), meta)
            return {
                "vm": vm_name,
                "rolled_back_from": previous_head,
                "active_head": snapshot_id,
                "snapshot": target,
                "branches": meta["branches"],
                "rollback_supported": bool(meta.get("root_disk_rollback_supported")),
                "root_disk_rollback_supported": bool(meta.get("root_disk_rollback_supported")),
                "dag_rollback_supported": True,
                "rollback_scope": meta.get("rollback_scope", "overlay_tree_only"),
                "cow_mechanism": meta["cow_mechanism"],
            }

    def list_snapshots(self, vm_name: str) -> dict[str, Any]:
        with file_lock(self._lock_path(vm_name), shared=True):
            meta = self.inspect(vm_name)
        if not meta.get("dag_rollback_supported"):
            return {
                "vm": vm_name,
                "storage_mode": meta["storage_mode"],
                "rollback_supported": False,
                "root_disk_rollback_supported": False,
                "dag_rollback_supported": False,
                "rollback_scope": "none",
                "cow_mechanism": "none",
                "active_head": None,
                "snapshots": [],
                "branches": {},
                "note": meta.get("note", ""),
            }
        nodes = list(meta["nodes"].values())
        return {
            "vm": vm_name,
            "storage_mode": "layerfs",
            "rollback_supported": bool(meta.get("root_disk_rollback_supported")),
            "root_disk_rollback_supported": bool(meta.get("root_disk_rollback_supported")),
            "dag_rollback_supported": True,
            "rollback_scope": meta.get("rollback_scope", "overlay_tree_only"),
            "cow_mechanism": meta["cow_mechanism"],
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
