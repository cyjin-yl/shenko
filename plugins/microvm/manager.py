"""MicroVM lifecycle coordinator, truthful process tracking, and isolated SSH command execution."""

from __future__ import annotations

import contextlib
import json
import os
import shutil
import signal
import socket
import subprocess
import tempfile
import threading
import time
from collections import deque
from pathlib import Path
from typing import Any

from backends import DRIVER_BY_NAME, select_backend
from config import (
    ConfigError,
    PluginConfig,
    enforce_quota,
    file_lock,
    read_json,
    recommend_quota,
    resolve_shared_dir,
    resolve_subject_home,
    validate_vm_name,
    write_json,
)
from home_db import HomeDbBridge
from images import ImageError, ImageStore
from network import NetworkError, VirtualNetworkManager
from probe import probe_host
from pty_sessions import PtyError, PtySessionManager
from storage import StorageError, VMStorage
from workspace import CommitLoop, WorkspaceError, Workspaces

ANSWER_BYTES = 14000
KEPT = 6000

SSH_OPTIONS = [
    "BatchMode=yes",
    "StrictHostKeyChecking=yes",
    "ConnectTimeout=15",
    "ServerAliveInterval=15",
    "ServerAliveCountMax=4",
    "ForwardAgent=no",
    "ForwardX11=no",
    "ClearAllForwardings=yes",
]


class MicroVmError(Exception):
    """Typed operational error surfaced cleanly to MCP callers."""


class _Kept:
    """Head + tail bounded capture of a process stream (matches ssh-hosts contract)."""

    def __init__(self, stream):
        self.head, self.tail, self.size = b"", b"", 0
        self.reader = threading.Thread(target=self._read, args=(stream,), daemon=True)
        self.reader.start()

    def _read(self, stream):
        while piece := stream.read1(65536):
            self.size += len(piece)
            room = KEPT - len(self.head)
            self.head, rest = self.head + piece[:room], piece[room:]
            self.tail = (self.tail + rest)[-KEPT:]

    def text(self, limit: int) -> str:
        half = limit // 2
        whole = self.head + self.tail
        if self.size <= limit and len(whole) == self.size:
            return whole.decode(errors="replace")
        head, tail = self.head[:half], whole[-half:]
        left = self.size - len(head) - len(tail)
        return f"{head.decode(errors='replace')}\n…[{left} bytes left out here]…\n{tail.decode(errors='replace')}"


def _feed_stdin(stream, text: str) -> None:
    try:
        stream.write(text.encode("utf-8"))
        stream.close()
    except OSError:
        pass


def _json_wire_size(value: Any) -> int:
    return len(json.dumps(json.dumps(value, ensure_ascii=False), ensure_ascii=False).encode("utf-8"))


def _pid_alive(pid: int | None) -> bool:
    if not pid or pid <= 1:
        return False
    # Reap if it is a direct child that has already exited.
    with contextlib.suppress(ChildProcessError, OSError):
        reaped, _ = os.waitpid(pid, os.WNOHANG)
        if reaped == pid:
            return False
    stat_path = Path(f"/proc/{pid}/stat")
    if stat_path.is_file():
        with contextlib.suppress(OSError):
            text = stat_path.read_text(encoding="utf-8", errors="ignore")
            rparen = text.rfind(")")
            if rparen != -1:
                fields = text[rparen + 2 :].split()
                if fields and fields[0] == "Z":
                    return False
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False
    except PermissionError:
        return True


def _send_qmp_powerdown(qmp_socket: str | None) -> bool:
    if not qmp_socket or not Path(qmp_socket).exists():
        return False
    try:
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as sock:
            sock.settimeout(2.0)
            sock.connect(qmp_socket)
            sock.recv(4096)
            sock.sendall(b'{"execute":"qmp_capabilities"}\n')
            sock.recv(4096)
            sock.sendall(b'{"execute":"system_powerdown"}\n')
            sock.recv(4096)
        return True
    except OSError:
        return False


class MicroVmManager:
    """Coordinates host probing, images, dual storage, virtual networking, and VM processes."""

    def __init__(self, data_dir: Path):
        self.data_dir = data_dir.resolve()
        self.data_dir.mkdir(parents=True, exist_ok=True)
        self.config = PluginConfig.load(self.data_dir)
        self.state_path = self.data_dir / "vms.json"
        self.lock_path = self.data_dir / "vms.lock"
        self.runtime_root = self.data_dir / "runtime"
        self.runtime_root.mkdir(parents=True, exist_ok=True)

        self._probe_cache = probe_host(self.data_dir)
        self.images = ImageStore(self.data_dir, catalog_url=self.config.image_catalog_url)
        self.storage = VMStorage(
            self.config.effective_storage_dir(),
            qemu_img_bin=self._probe_cache.get("binaries", {}).get("qemu-img"),
        )
        self.network = VirtualNetworkManager(self.config)
        self.workspaces = Workspaces(self.data_dir, self.config.layerfs)
        self.pty = PtySessionManager()
        self.recent: deque[tuple[float, str, str, str]] = deque(maxlen=30)
        self._children: dict[str, subprocess.Popen] = {}
        self._fileservers: dict[str, list[subprocess.Popen]] = {}
        self._home_sync_lock = threading.Lock()
        self._home_sync_stop = threading.Event()
        self._home_sync_thread = threading.Thread(
            target=self._home_sync_loop, name="microvm-home-db-sync", daemon=True
        )
        self._home_sync_thread.start()
        self._work_commits = CommitLoop(self.workspaces, self._running_vms)

    def _subject_home_bridge(self) -> tuple[dict[str, Any], HomeDbBridge]:
        info = resolve_subject_home(self.config)
        bridge = HomeDbBridge(Path(info["db_path"]), Path(info["host_path"]))
        return info, bridge

    def sync_subject_home(self) -> dict[str, Any]:
        """Synchronize `<data-dir>/home.sqlite3` <-> managed subject home projection."""
        with self._home_sync_lock:
            info, bridge = self._subject_home_bridge()
            report = bridge.sync_bidirectional()
            return {"subject_home": info, "sync": report, "stats": bridge.stats()}

    def _home_sync_loop(self) -> None:
        while not self._home_sync_stop.wait(1.0):
            with contextlib.suppress(Exception):
                state = self._load_vms()
                if any(self._reconcile_vm_state(vm).get("state") == "running"
                       for vm in state["vms"].values()):
                    self.sync_subject_home()

    def _running_vms(self) -> list[str]:
        return [name for name, vm in self._load_vms()["vms"].items()
                if vm.get("state") == "running" and _pid_alive(vm.get("pid"))]

    def _record_activity(self, vm_name: str, action: str, outcome: str) -> None:
        self.recent.appendleft((time.time(), vm_name, action, outcome))

    def refresh_probe(self) -> dict[str, Any]:
        self.config = PluginConfig.load(self.data_dir)
        self._probe_cache = probe_host(self.data_dir)
        self.storage.qemu_img = self._probe_cache.get("binaries", {}).get("qemu-img")
        return self._probe_summary()

    def _probe_summary(self) -> dict[str, Any]:
        driver, selection = select_backend(self._probe_cache, self.config.default_backend)
        return {
            "os": self._probe_cache["os"],
            "arch": self._probe_cache["arch"],
            "is_android": self._probe_cache["is_android"],
            "external_hypervisor_required": False,
            "hardware_virt": self._probe_cache["hardware_virt"],
            "selected_backend": selection["selected"],
            "acceleration": selection["acceleration"],
            "hardware_accelerated": selection["hardware_accelerated"],
            "backend_reason": selection["reason"],
            "backends": selection["backends"],
            "resources": self._probe_cache["resources"],
            "binaries": {k: bool(v) for k, v in self._probe_cache["binaries"].items()},
            "driver_ready": driver is not None,
        }

    def _load_vms(self) -> dict[str, Any]:
        raw = read_json(self.state_path, {})
        if not isinstance(raw, dict):
            raw = {}
        raw.setdefault("vms", {})
        return raw

    def _save_vms(self, state: dict[str, Any]) -> None:
        write_json(self.state_path, state)

    def _reap_child(self, vm_name: str) -> None:
        proc = self._children.get(vm_name)
        if proc is not None and proc.poll() is not None:
            self._children.pop(vm_name, None)
            self._stop_fileservers(vm_name)

    def _stop_fileservers(self, vm_name: str) -> None:
        for proc in self._fileservers.pop(vm_name, []):
            if proc.poll() is None:
                proc.terminate()
                try:
                    proc.wait(timeout=2)
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()

    @contextlib.contextmanager
    def _start_fileservers(self, vm_name, exports, log):
        # 不更改宿主权限。若本机不支持非特权 virtiofsd，明确报告启动失败。
        try:
            for sock, directory in exports.items():
                sock.unlink(missing_ok=True)
                proc = subprocess.Popen(
                    [self._probe_cache["binaries"]["virtiofsd"], f"--socket-path={sock}",
                     f"--shared-dir={directory}", "--cache=never"],
                    stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True,
                )
                self._fileservers.setdefault(vm_name, []).append(proc)
                deadline = time.monotonic() + 5
                while not sock.is_socket():
                    if proc.poll() is not None or time.monotonic() > deadline:
                        raise MicroVmError("virtiofsd failed to provide the guest filesystem socket")
                    time.sleep(0.05)
            yield
        except BaseException:
            self._stop_fileservers(vm_name)
            raise

    def _reconcile_vm_state(self, vm: dict[str, Any]) -> dict[str, Any]:
        """Truthfully reconcile running state against actual OS PID liveness."""
        self._reap_child(vm["name"])
        pid = vm.get("pid")
        if vm.get("state") == "running":
            if not _pid_alive(pid):
                vm["state"] = "stopped"
                vm["pid"] = None
                vm["last_note"] = "VM process is no longer running (reconciled from OS process check)"
        return vm

    def _running_vms_allocated_mem(self, state: dict[str, Any], exclude_vm: str | None = None) -> int:
        """Sum allocated memory_mib across all currently running MicroVMs (after PID reconciliation)."""
        total = 0
        for name, rec in state.get("vms", {}).items():
            if name == exclude_vm:
                continue
            self._reconcile_vm_state(rec)
            if rec.get("state") == "running":
                total += int(rec.get("quota", {}).get("memory_mib") or 0)
        return total

    def _effective_rollback(self, vm: dict[str, Any], storage_meta: dict[str, Any]) -> tuple[bool, str]:
        """Compute honest VM-level root disk rollback capability from both storage and backend."""
        if not storage_meta["rollback_supported"]:
            return False, "none"
        driver = DRIVER_BY_NAME.get(vm.get("backend") or "")
        if driver is not None and not driver.supports_qcow2_disk(self._probe_cache):
            return False, "backend_raw_disk_only"
        return True, "vm_root_disk_qcow2"

    def status(self, name: str | None = None) -> dict[str, Any]:
        host = self._probe_summary()
        quota = recommend_quota(self._probe_cache["resources"], self.config)
        shared = resolve_shared_dir(self.config)
        subject_home_info, bridge = self._subject_home_bridge()
        subject_home = {**subject_home_info, "db_stats": bridge.stats()}
        imgs = self.images.list_images()

        with file_lock(self.lock_path):
            state = self._load_vms()
            changed = False
            vms_out = []
            targets = [name] if name else sorted(state["vms"].keys())
            for vm_name in targets:
                if name:
                    validate_vm_name(vm_name)
                vm = state["vms"].get(vm_name)
                if vm is None:
                    if name:
                        raise MicroVmError(f"VM {name!r} does not exist")
                    continue
                before = vm.get("state")
                vm = self._reconcile_vm_state(vm)
                if vm.get("state") != before:
                    changed = True
                storage_meta = self.storage.inspect(vm_name)
                rb_ok, rb_scope = self._effective_rollback(vm, storage_meta)
                vms_out.append({
                    "name": vm["name"],
                    "state": vm["state"],
                    "pid": vm.get("pid"),
                    "arch": vm["arch"],
                    "backend": vm["backend"],
                    "acceleration": vm["acceleration"],
                    "hardware_accelerated": vm["hardware_accelerated"],
                    "quota": vm["quota"],
                    "storage_mode": storage_meta["storage_mode"],
                    "rollback_supported": rb_ok,
                    "rollback_scope": rb_scope,
                    "cow_mechanism": storage_meta["cow_mechanism"],
                    "active_snapshot": storage_meta.get("active_head"),
                    "work": self._work_status(vm),
                    "snapshot_count": len(storage_meta.get("nodes", {})),
                    "network_mode": vm["network"]["mode"],
                    "bridge": vm["network"].get("bridge"),
                    "outside_network": vm["network"]["outside_network"],
                    "block_host_lan": vm["network"]["block_host_lan"],
                    "host_lan_enforcement": vm["network"].get(
                        "host_lan_enforcement",
                        "guest_firewall_best_effort" if vm["network"].get("block_host_lan") else "disabled",
                    ),
                    "ssh_endpoint": f"{vm['network']['ssh_user']}@{vm['network']['ssh_host']}:{vm['network']['ssh_host_port']}",
                    "shared_mount": vm["shared_mount"],
                    "subject_home": vm.get("subject_home") or subject_home_info,
                    "image": vm.get("image"),
                    "created_at": vm.get("created_at"),
                    "started_at": vm.get("started_at"),
                    "last_note": vm.get("last_note"),
                })
            if changed:
                self._save_vms(state)

        return {
            "host": host,
            "recommended_quota": quota,
            "subject_home": subject_home,
            "shared_transfer_dir": shared,
            "workspaces": self.workspaces.status(),
            "images": imgs,
            "vms": vms_out,
            "pty_sessions": self.pty.list(vm_name=name)["sessions"],
        }

    def create(self, arguments: dict[str, Any]) -> dict[str, Any]:
        vm_name = validate_vm_name(str(arguments.get("name") or ""))
        storage_mode = str(arguments.get("storage_mode") or self.config.default_storage_mode)
        if not arguments.get("storage_mode") and storage_mode == "snapshot" and not self.storage.qemu_img:
            storage_mode = "persistent"  # nothing here makes disk layers; the answer shows the mode
        network_mode = str(arguments.get("network_mode") or self.config.network.default_mode)
        requested_backend = str(arguments.get("backend") or self.config.default_backend)
        bridge = arguments.get("bridge")
        image_id = arguments.get("image") or self.config.default_image

        # Re-probe live host resources and reload runtime config so quota checks reflect real headroom.
        self.config = PluginConfig.load(self.data_dir)
        self._probe_cache = probe_host(self.data_dir)
        arch = str(arguments.get("arch") or self._probe_cache["arch"])

        recommended = recommend_quota(self._probe_cache["resources"], self.config)
        vcpus = int(arguments["vcpus"]) if arguments.get("vcpus") is not None else recommended["vcpus"]
        memory_mib = int(arguments["memory_mib"]) if arguments.get("memory_mib") is not None else recommended["memory_mib"]
        disk_mib = int(arguments["disk_mib"]) if arguments.get("disk_mib") is not None else recommended["disk_mib"]

        shared = resolve_shared_dir(self.config)
        subject_home = resolve_subject_home(self.config)
        with contextlib.suppress(Exception):
            self.sync_subject_home()
        driver, selection = select_backend(self._probe_cache, requested_backend)
        if requested_backend != "auto" and driver is None:
            raise MicroVmError(selection["reason"])

        base_image = None
        if image_id:
            base_image = self.images.get_installed(image_id)
            if base_image is None:
                raise MicroVmError(
                    f"image {image_id!r} is not installed locally; run `vm image_pull --image {image_id}` first"
                )

        with file_lock(self.lock_path):
            state = self._load_vms()
            if vm_name in state["vms"]:
                raise MicroVmError(f"VM {vm_name!r} already exists")

            running_mem = self._running_vms_allocated_mem(state)
            try:
                enforce_quota(
                    vcpus=vcpus,
                    memory_mib=memory_mib,
                    disk_mib=disk_mib,
                    host_resources=self._probe_cache["resources"],
                    config=self.config,
                    running_vms_mem_mib=running_mem,
                )
            except ConfigError as exc:
                raise MicroVmError(str(exc)) from exc

            used_ports: set[int] = set()
            for v in state["vms"].values():
                net_info = v.get("network") or {}
                if net_info.get("ssh_host_port"):
                    used_ports.add(int(net_info["ssh_host_port"]))
                if net_info.get("mcp_host_port"):
                    used_ports.add(int(net_info["mcp_host_port"]))
                for fp in net_info.get("forwarded_ports") or []:
                    if isinstance(fp, dict) and fp.get("host_port"):
                        used_ports.add(int(fp["host_port"]))

            storage_meta = self.storage.provision(
                vm_name,
                storage_mode=storage_mode,
                disk_mib=disk_mib,
                base_image=base_image,
            )
            try:
                net_plan = self.network.provision_vm_network(
                    vm_name=vm_name,
                    network_mode=network_mode,
                    bridge=bridge,
                    used_ports=used_ports,
                )
            except Exception:
                self.storage.destroy(vm_name)
                raise

            vm_record = {
                "name": vm_name,
                "state": "created",
                "pid": None,
                "arch": arch,
                "requested_backend": requested_backend,
                "backend": selection["selected"] or requested_backend,
                "acceleration": selection["acceleration"],
                "hardware_accelerated": selection["hardware_accelerated"],
                "quota": {"vcpus": vcpus, "memory_mib": memory_mib, "disk_mib": disk_mib},
                "storage_mode": storage_meta["storage_mode"],
                "rollback_supported": False,
                "network": net_plan,
                # The guest's own setup, written once, mounts /work.
                "mounts_work": True,
                "shared_mount": shared,
                "subject_home": subject_home,
                "image": base_image["id"] if base_image else None,
                "qmp_socket": None,
                "launch_argv": None,
                "created_at": time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime()),
                "started_at": None,
                "last_note": selection["reason"] if driver is None else "created and ready to start",
            }
            rb_ok, _ = self._effective_rollback(vm_record, storage_meta)
            vm_record["rollback_supported"] = rb_ok
            state["vms"][vm_name] = vm_record
            self._save_vms(state)

        self._record_activity(vm_name, "create", f"{storage_mode}/{network_mode}")
        return {
            "outcome": "created",
            "vm": self.status(vm_name)["vms"][0],
            "ssh": self.network.build_ssh_info(vm_name, net_plan),
        }

    def start(self, vm_name: str) -> dict[str, Any]:
        vm_name = validate_vm_name(vm_name)
        self.config = PluginConfig.load(self.data_dir)
        shared = resolve_shared_dir(self.config)
        subject_home = resolve_subject_home(self.config)
        self.sync_subject_home()

        already_running = False
        with file_lock(self.lock_path):
            state = self._load_vms()
            vm = state["vms"].get(vm_name)
            if vm is None:
                raise MicroVmError(f"VM {vm_name!r} does not exist")
            vm = self._reconcile_vm_state(vm)
            if vm["state"] == "running":
                already_running = True
            else:
                self._probe_cache = probe_host(self.data_dir)
                running_mem = self._running_vms_allocated_mem(state, exclude_vm=vm_name)
                try:
                    enforce_quota(
                        vcpus=int(vm["quota"]["vcpus"]),
                        memory_mib=int(vm["quota"]["memory_mib"]),
                        disk_mib=int(vm["quota"]["disk_mib"]),
                        host_resources=self._probe_cache["resources"],
                        config=self.config,
                        running_vms_mem_mib=running_mem,
                    )
                except ConfigError as exc:
                    raise MicroVmError(str(exc)) from exc

                driver, selection = select_backend(self._probe_cache, vm.get("requested_backend", "auto"))
                if driver is None:
                    raise MicroVmError(selection["reason"])

                storage_meta = self.storage.inspect(vm_name)
                runtime_dir = self.runtime_root / vm_name
                runtime_dir.mkdir(parents=True, exist_ok=True)
                seed_iso = Path(vm["network"]["seed_iso_path"]) if vm["network"].get("seed_iso_path") else None
                if vm["network"].get("wasm_key_exported_path"):
                    raise MicroVmError("legacy VM has an exported management key; rotate it before sharing home")
                if seed_iso and not seed_iso.is_file():
                    raise MicroVmError("missing NoCloud seed")

                # Only the QEMU backends share it. A failure here must not
                # keep the VM from starting; the status tells it.
                work_dir = None
                if driver.name.startswith("qemu") and self.workspaces.installed() and vm.get("mounts_work"):
                    try:
                        work_dir = self.workspaces.attach(vm_name)
                    except (WorkspaceError, OSError) as error:
                        self.workspaces.errors[vm_name] = str(error)[:400]
                else:
                    self._detach_work(vm_name)

                spec = driver.build_launch_spec(
                    vm=vm,
                    probe=self._probe_cache,
                    disk_path=Path(storage_meta["disk_path"]),
                    disk_format=storage_meta["disk_format"],
                    seed_path=seed_iso,
                    shared_dir=Path(shared["host_path"]),
                    subject_home_dir=Path(subject_home["host_path"]),
                    runtime_dir=runtime_dir,
                    network_plan=vm["network"],
                    **({"work_dir": work_dir} if work_dir else {}),
                )
                for cfg_path, content in spec.config_files.items():
                    Path(cfg_path).write_text(content, encoding="utf-8")

                log_path = runtime_dir / "hypervisor.log"
                with open(log_path, "ab") as log_file, self._start_fileservers(
                    vm_name, spec.virtiofs_exports, log_file
                ):
                    proc = subprocess.Popen(
                        spec.argv,
                        stdin=subprocess.DEVNULL,
                        stdout=log_file,
                        stderr=log_file,
                        start_new_session=True,
                    )

                # Briefly verify the hypervisor didn't immediately crash on startup.
                time.sleep(0.15)
                exited = proc.poll()
                if exited is not None:
                    self._stop_fileservers(vm_name)
                    tail = ""
                    with contextlib.suppress(OSError):
                        tail = log_path.read_text(encoding="utf-8", errors="replace")[-400:].strip()
                    self._record_activity(vm_name, "start", f"failed (exit {exited})")
                    raise MicroVmError(
                        f"backend {spec.backend} exited immediately with code {exited}: {tail or 'no output'}"
                    )

                vm["state"] = "running"
                vm["pid"] = proc.pid
                self._children[vm_name] = proc
                vm["backend"] = spec.backend
                vm["acceleration"] = spec.acceleration
                vm["hardware_accelerated"] = spec.hardware_accelerated
                rb_ok, _ = self._effective_rollback(vm, storage_meta)
                vm["rollback_supported"] = rb_ok
                vm["qmp_socket"] = spec.qmp_socket
                vm["launch_argv"] = spec.argv
                vm["started_at"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
                vm["last_note"] = "; ".join(spec.notes)
                state["vms"][vm_name] = vm
                self._save_vms(state)

        if already_running:
            return {"outcome": "already_running", "vm": self.status(vm_name)["vms"][0]}

        self._record_activity(vm_name, "start", f"{spec.backend} ({spec.acceleration})")
        return {
            "outcome": "started",
            "vm": self.status(vm_name)["vms"][0],
            "launch_notes": spec.notes,
        }

    def stop(self, vm_name: str, force: bool = False) -> dict[str, Any]:
        vm_name = validate_vm_name(vm_name)
        self.pty.stop_for_vm(vm_name)
        with file_lock(self.lock_path):
            state = self._load_vms()
            vm = state["vms"].get(vm_name)
            if vm is None:
                raise MicroVmError(f"VM {vm_name!r} does not exist")
            vm = self._reconcile_vm_state(vm)
            pid = vm.get("pid")
            if vm["state"] != "running" or not pid:
                vm["state"] = "stopped"
                vm["pid"] = None
                state["vms"][vm_name] = vm
                self._save_vms(state)
                self._detach_work(vm_name)
                return {"outcome": "already_stopped", "vm": vm_name}

            if not force:
                _send_qmp_powerdown(vm.get("qmp_socket"))
                with contextlib.suppress(ProcessLookupError):
                    os.kill(pid, signal.SIGTERM)
                deadline = time.monotonic() + 5.0
                while time.monotonic() < deadline and _pid_alive(pid):
                    self._reap_child(vm_name)
                    time.sleep(0.05)

            if _pid_alive(pid):
                with contextlib.suppress(ProcessLookupError):
                    os.kill(pid, signal.SIGKILL)
                deadline = time.monotonic() + 2.0
                while time.monotonic() < deadline and _pid_alive(pid):
                    self._reap_child(vm_name)
                    time.sleep(0.05)

            self._reap_child(vm_name)
            still_alive = _pid_alive(pid)
            vm["state"] = "running" if still_alive else "stopped"
            vm["pid"] = pid if still_alive else None
            vm["last_note"] = "process survived SIGKILL" if still_alive else "stopped cleanly"
            state["vms"][vm_name] = vm
            self._save_vms(state)
            if not still_alive:  # before a waiting start can mount it again
                self._detach_work(vm_name)

        self._record_activity(vm_name, "stop", "stopped" if not still_alive else "still_running")
        with contextlib.suppress(Exception):
            self.sync_subject_home()
        if still_alive:
            raise MicroVmError(f"VM {vm_name!r} (pid {pid}) did not terminate")
        return {"outcome": "stopped", "vm": vm_name}

    def _work_status(self, vm: dict[str, Any]) -> dict[str, Any]:
        work = self.workspaces.status(vm["name"])
        if self.workspaces.installed() and not vm.get("mounts_work"):
            work["last_error"] = "this VM is older than /work and does not mount it; a new VM does"
        if vm["state"] == "running" and work["versioned"] and not work["attached"] and not work["last_error"]:
            work["last_error"] = "this VM started without its /work; stop and start it to get it back"
        return work

    def _detach_work(self, vm_name: str) -> None:
        try:
            self.workspaces.detach(vm_name)
        except (WorkspaceError, OSError) as error:
            self.workspaces.errors[vm_name] = str(error)[:400]

    def destroy(self, vm_name: str) -> dict[str, Any]:
        vm_name = validate_vm_name(vm_name)
        with file_lock(self.lock_path):
            state = self._load_vms()
            if vm_name not in state["vms"]:
                raise MicroVmError(f"VM {vm_name!r} does not exist")
        self.stop(vm_name, force=True)
        with file_lock(self.lock_path):
            state = self._load_vms()
            state["vms"].pop(vm_name, None)
            self._save_vms(state)
        self.storage.destroy(vm_name)
        self.network.destroy_vm_network(vm_name)
        rt = self.runtime_root / vm_name
        if rt.exists():
            shutil.rmtree(rt, ignore_errors=True)
        self._record_activity(vm_name, "destroy", "destroyed")
        kept = self.workspaces.status(vm_name)["versioned"]
        return {"outcome": "destroyed", "vm": vm_name, "work_kept": kept}

    def snapshot(self, vm_name: str, label: str = "") -> dict[str, Any]:
        vm_name = validate_vm_name(vm_name)
        with file_lock(self.lock_path, shared=True):
            state = self._load_vms()
            vm = state["vms"].get(vm_name)
            if vm is None:
                raise MicroVmError(f"VM {vm_name!r} does not exist")
            if vm.get("state") == "running" and _pid_alive(vm.get("pid")):
                raise MicroVmError(
                    f"stop VM {vm_name!r} before taking a disk snapshot, so that the disk is consistent"
                )
        result = self.storage.snapshot(vm_name, label=label)
        self._record_activity(vm_name, "snapshot", result["snapshot"]["id"])
        return result

    def rollback(self, vm_name: str, snapshot_id: str) -> dict[str, Any]:
        vm_name = validate_vm_name(vm_name)
        if not snapshot_id:
            raise MicroVmError("snapshot_id is required for rollback")
        with file_lock(self.lock_path, shared=True):
            state = self._load_vms()
            vm = state["vms"].get(vm_name)
            if vm is None:
                raise MicroVmError(f"VM {vm_name!r} does not exist")
            if vm.get("state") == "running" and _pid_alive(vm.get("pid")):
                raise MicroVmError(f"stop VM {vm_name!r} before rolling back its disk")
        result = self.storage.rollback(vm_name, snapshot_id)
        self._record_activity(vm_name, "rollback", f"-> {snapshot_id}")
        return result

    def snapshots(self, vm_name: str) -> dict[str, Any]:
        vm_name = validate_vm_name(vm_name)
        with file_lock(self.lock_path, shared=True):
            state = self._load_vms()
            if vm_name not in state["vms"]:
                raise MicroVmError(f"VM {vm_name!r} does not exist")
        return self.storage.list_snapshots(vm_name)

    def ssh_info(self, vm_name: str) -> dict[str, Any]:
        vm_name = validate_vm_name(vm_name)
        with file_lock(self.lock_path, shared=True):
            state = self._load_vms()
            vm = state["vms"].get(vm_name)
            if vm is None:
                raise MicroVmError(f"VM {vm_name!r} does not exist")
        return self.network.build_ssh_info(vm_name, vm["network"])

    def ssh_provision(self, vm_name: str) -> dict[str, Any]:
        info = self.ssh_info(vm_name)
        self._record_activity(vm_name, "ssh_provision", "refreshed")
        return {"outcome": "provisioned", "ssh": info}

    def network_info(self, vm_name: str | None = None) -> dict[str, Any]:
        with file_lock(self.lock_path, shared=True):
            state = self._load_vms()
        if vm_name:
            validate_vm_name(vm_name)
            vm = state["vms"].get(vm_name)
            if vm is None:
                raise MicroVmError(f"VM {vm_name!r} does not exist")
            return {"vm": vm_name, "network": vm["network"], "ssh": self.network.build_ssh_info(vm_name, vm["network"])}
        return {
            "default_mode": self.config.network.default_mode,
            "configured_bridge": self.config.network.host_bridge,
            "block_host_lan": self.config.network.block_host_lan,
            "host_lan_enforcement": (
                "guest_firewall_best_effort" if self.config.network.block_host_lan else "disabled"
            ),
            "allow_lan_cidrs": self.config.network.allow_lan_cidrs,
            "ssh_port_range": [self.config.network.ssh_port_start, self.config.network.ssh_port_end],
            "combined_ssh_config": str(self.network.ssh_root / "ssh_config"),
            "vms": {
                k: {
                    "mode": v["network"]["mode"],
                    "bridge": v["network"].get("bridge"),
                    "outside_network": v["network"]["outside_network"],
                    "ssh_endpoint": f"{v['network']['ssh_user']}@{v['network']['ssh_host']}:{v['network']['ssh_host_port']}",
                }
                for k, v in sorted(state["vms"].items())
            },
        }

    def exec_ssh(self, arguments: dict[str, Any]) -> dict[str, Any]:
        """Run one command inside a VM over its isolated per-VM SSH endpoint with truthful receipts."""
        vm_name = validate_vm_name(str(arguments.get("name") or ""))
        command = str(arguments.get("command") or "")
        if not command.strip():
            raise MicroVmError("command is empty")
        limit = max(1, min(int(arguments.get("timeout_seconds", 60)), 540))

        with file_lock(self.lock_path, shared=True):
            state = self._load_vms()
            vm = state["vms"].get(vm_name)
            if vm is None:
                raise MicroVmError(f"VM {vm_name!r} does not exist")
            ssh_config = Path(vm["network"]["ssh_config_path"])

        if not ssh_config.is_file():
            raise MicroVmError(f"SSH config missing for VM {vm_name!r}: {ssh_config}")

        self.sync_subject_home()

        options = [word for opt in SSH_OPTIONS for word in ("-o", opt)]
        with tempfile.NamedTemporaryFile("r", encoding="utf-8", errors="replace") as log:
            with subprocess.Popen(
                ["ssh", "-F", str(ssh_config), "-T", "-v", "-E", log.name, *options, "--", vm_name, command],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
            ) as proc:
                out, err = _Kept(proc.stdout), _Kept(proc.stderr)
                threading.Thread(
                    target=_feed_stdin, args=(proc.stdin, str(arguments.get("stdin") or "")), daemon=True
                ).start()
                try:
                    proc.wait(limit)
                    timed_out = False
                except subprocess.TimeoutExpired:
                    proc.kill()
                    proc.wait()
                    timed_out = True
                for stream in (out, err):
                    stream.reader.join(5)
                returncode = proc.returncode
            said = log.read().splitlines()

        sent = any("Sending command: " in line for line in said)
        exited = any("client_input_channel_req" in line and "rtype exit-s" in line for line in said)
        own = "\n".join(line for line in said if not line.startswith(("debug", "OpenSSH_", "Authenticated to")))
        if not sent:
            ended, note = "not_connected", "Nothing ran in the VM. " + (own or "ssh gave no reason.")
        elif timed_out:
            ended, note = "timed_out", f"No end within {limit} seconds. The command may still be running in the VM."
        elif not exited:
            ended, note = "connection_lost", "The command was sent; how it ended is unknown. " + own
        else:
            ended, note = "exited", ""
            if any("rtype exit-signal" in line for line in said):
                note = "A signal ended the command."

        length = KEPT * 2
        while True:
            answer = {
                "vm": vm_name,
                "ended": ended,
                "exit_code": returncode if ended == "exited" else None,
                "stdout": out.text(length),
                "stderr": err.text(length),
                "note": note[:900],
            }
            if _json_wire_size(answer) <= ANSWER_BYTES or length < 200:
                break
            length = length * 3 // 4

        # 同步失败不能抹掉命令已经产生的效果，也不能暗示应当重试命令。
        try:
            self.sync_subject_home()
        except Exception:
            answer["home_sync"] = "failed"

        result_tag = f"exit {answer['exit_code']}" if ended == "exited" else ended
        self._record_activity(vm_name, f"ssh: {command[:80]}", result_tag)
        return answer

    def pty_action(self, arguments: dict[str, Any]) -> dict[str, Any]:
        """Interactive background PTY actions inside a named MicroVM over confined SSH."""
        with contextlib.suppress(Exception):
            self.sync_subject_home()
        try:
            return self._pty_action_inner(arguments)
        finally:
            with contextlib.suppress(Exception):
                self.sync_subject_home()

    def _pty_action_inner(self, arguments: dict[str, Any]) -> dict[str, Any]:
        action = str(arguments.get("action") or "")
        if action in ("pty_start", "start"):
            vm_name = validate_vm_name(str(arguments.get("name") or ""))
            command = str(arguments.get("command") or "")
            with file_lock(self.lock_path, shared=True):
                state = self._load_vms()
                vm = state["vms"].get(vm_name)
                if vm is None:
                    raise MicroVmError(f"VM {vm_name!r} does not exist")
                ssh_config = Path(vm["network"]["ssh_config_path"])
            result = self.pty.start(
                vm_name=vm_name,
                ssh_config=ssh_config,
                command=command,
                cols=int(arguments.get("cols", 120)),
                rows=int(arguments.get("rows", 32)),
                idle_timeout_seconds=int(arguments.get("idle_timeout_seconds", 1800)),
                initial_wait_ms=int(arguments.get("initial_wait_ms", 300)),
            )
            self._record_activity(vm_name, f"pty_start: {command[:60]}", result["session_id"])
            return result
        if action in ("pty_read", "read"):
            return self.pty.read(
                str(arguments.get("session_id") or ""),
                offset=arguments.get("offset"),
                max_bytes=int(arguments.get("max_bytes", 12000)),
                wait_ms=int(arguments.get("wait_ms", 0)),
            )
        if action in ("pty_write", "write"):
            return self.pty.write(
                str(arguments.get("session_id") or ""),
                str(arguments.get("data") or ""),
                append_newline=bool(arguments.get("append_newline", False)),
            )
        if action in ("pty_signal", "signal"):
            res = self.pty.signal(
                str(arguments.get("session_id") or ""),
                signal_name=str(arguments.get("signal") or "SIGINT"),
            )
            self._record_activity(res["vm"], f"pty_signal:{res['signal']}", res["session_id"])
            return res
        if action in ("pty_stop", "stop"):
            res = self.pty.stop(
                str(arguments.get("session_id") or ""),
                force=bool(arguments.get("force", False)),
                remove=bool(arguments.get("remove", False)),
            )
            self._record_activity(res["vm"], "pty_stop", res["session_id"])
            return res
        if action in ("pty_list", "list"):
            vm_filter = arguments.get("name")
            if vm_filter:
                validate_vm_name(str(vm_filter))
            return self.pty.list(vm_name=vm_filter)
        raise MicroVmError(f"unknown pty action {action!r}")

    def pty_read_only(self, arguments: dict[str, Any]) -> dict[str, Any]:
        """Read-only inspection of PTY sessions (list or incremental read)."""
        with contextlib.suppress(Exception):
            self.sync_subject_home()
        session_id = arguments.get("session_id")
        if session_id:
            return self.pty.read(
                str(session_id),
                offset=arguments.get("offset"),
                max_bytes=int(arguments.get("max_bytes", 12000)),
                wait_ms=int(arguments.get("wait_ms", 0)),
            )
        vm_filter = arguments.get("name")
        if vm_filter:
            validate_vm_name(str(vm_filter))
        return self.pty.list(vm_name=vm_filter)

    def shutdown(self) -> None:
        self._home_sync_stop.set()
        self._work_commits.stop()
        self._work_commits.once()
        self.pty.shutdown()
        with contextlib.suppress(Exception):
            self.sync_subject_home()

    def _work_action(self, action: str, vm_name: str, arguments: dict[str, Any]) -> dict[str, Any]:
        commit = str(arguments.get("commit") or "")
        if action == "work_commit":
            res = self.workspaces.commit(vm_name, str(arguments.get("label") or ""))
        elif action == "work_history":
            return self.workspaces.history(vm_name, commit)
        elif action == "work_changes" and commit:
            return self.workspaces.changes(vm_name, commit)
        elif action == "work_rollback" and commit:
            res = self.workspaces.rollback(vm_name, commit)
        elif action == "work_delete":
            # Under the lock that starts VMs, so none begins to use it meanwhile.
            with file_lock(self.lock_path):
                vm = self._load_vms()["vms"].get(vm_name)
                if vm is not None and self._reconcile_vm_state(vm)["state"] == "running":
                    raise MicroVmError(f"VM {vm_name!r} uses its /work; stop it first")
                res = self.workspaces.delete(vm_name)
        elif action in ("work_changes", "work_rollback"):
            raise MicroVmError(f"{action} needs commit, as work_history lists it")
        else:
            raise MicroVmError(f"unknown action {action!r}")
        self._record_activity(vm_name, action, str(res.get("commit") or res.get("outcome"))[:14])
        return res

    def manage(self, arguments: dict[str, Any]) -> dict[str, Any]:
        action = str(arguments.get("action") or "")
        name = arguments.get("name")
        if action == "status":
            return self.status(name=name)
        if action == "probe":
            return {"host": self.refresh_probe()}
        if action == "create":
            return self.create(arguments)
        if action == "start":
            return self.start(str(name or ""))
        if action == "stop":
            return self.stop(str(name or ""), force=bool(arguments.get("force", False)))
        if action == "restart":
            self.stop(str(name or ""), force=bool(arguments.get("force", False)))
            return self.start(str(name or ""))
        if action == "destroy":
            return self.destroy(str(name or ""))
        if action == "snapshot":
            return self.snapshot(str(name or ""), label=str(arguments.get("label") or ""))
        if action == "rollback":
            return self.rollback(str(name or ""), snapshot_id=str(arguments.get("snapshot_id") or ""))
        if action == "snapshots":
            return self.snapshots(str(name or ""))
        if action == "work_install":
            res = self.workspaces.begin_install()
            self._record_activity("-", "work_install", res["outcome"])
            return res
        if action.startswith("work_"):
            return self._work_action(action, validate_vm_name(str(name or "")), arguments)
        if action == "images":
            return self.images.list_images()
        if action == "image_pull":
            res = self.images.pull(
                image_id=arguments.get("image"),
                url=arguments.get("url"),
                sha256=arguments.get("sha256"),
                arch=str(arguments.get("arch") or self._probe_cache["arch"]),
            )
            self._record_activity("-", f"image_pull:{res['image']['id']}", res["outcome"])
            return res
        if action == "image_rollback":
            img_id = str(arguments.get("image") or "")
            res = self.images.rollback(img_id)
            self._record_activity("-", f"image_rollback:{img_id}", res["image"]["version"])
            return res
        if action == "ssh_info":
            return self.ssh_info(str(name or ""))
        if action == "ssh_provision":
            return self.ssh_provision(str(name or ""))
        if action == "network_info":
            return self.network_info(name=name)
        raise MicroVmError(f"unknown action {action!r}")
