"""Configuration, atomic persistence, safe low-quota defaults, and bounded shared mounts.

All runtime configuration stays under ``SHENKO_PLUGIN_DATA/config.json``. Host-specific
bridge names, custom storage locations, or private catalogs live strictly in local runtime
config and are never hardcoded in the repository.
"""

from __future__ import annotations

import contextlib
import fcntl
import json
import os
import re
import tempfile
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

VM_NAME_RE = re.compile(r"^[a-z][a-z0-9-]{0,31}$")

# Conservative safe defaults suitable for low-headroom hosts (e.g. a 6 GiB RAM / 8 GiB free
# disk nested VM running a live Shenko instance) as well as phones.
DEFAULT_VCPUS = 1
DEFAULT_MEMORY_MIB = 512
DEFAULT_DISK_MIB = 2048
MIN_VCPUS = 1
MIN_MEMORY_MIB = 64
MIN_DISK_MIB = 128
MIN_HOST_RESERVE_MIB = 1024
MIN_DISK_RESERVE_MIB = 1536

# Paths that must NEVER be mounted into a MicroVM shared transfer directory.
FORBIDDEN_SHARED_NAMES = frozenset({
    "shenko.db",
    "node.sqlite3",
    "home.sqlite3",
    "cas",
    "plugins",
    ".ssh",
    ".gnupg",
    ".aws",
    ".config",
})

# Paths that must NEVER be mounted as the MicroVM unified subject home (`shenko_home`).
FORBIDDEN_SUBJECT_HOME_NAMES = frozenset({
    "shenko.db",
    "node.sqlite3",
    "home.sqlite3",
    "cas",
    "plugins",
    ".ssh",
    ".gnupg",
    ".aws",
})


class ConfigError(Exception):
    """Raised when configuration or path boundaries are violated."""


def validate_vm_name(name: str) -> str:
    if not isinstance(name, str) or not VM_NAME_RE.fullmatch(name):
        raise ConfigError(
            f"invalid VM name {name!r}: must match ^[a-z][a-z0-9-]{{0,31}}$"
        )
    return name


def read_json(path: Path, default: Any = None) -> Any:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {} if default is None else default


def write_json(path: Path, value: Any, mode: int = 0o644) -> None:
    """Atomically write JSON with fsync so readers never observe a partial write."""
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp_name = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}-")
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            json.dump(value, handle, indent=2, sort_keys=True, ensure_ascii=False)
            handle.write("\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.chmod(tmp_name, mode)
        os.replace(tmp_name, path)
    except Exception:
        with contextlib.suppress(OSError):
            os.unlink(tmp_name)
        raise


@contextlib.contextmanager
def file_lock(path: Path, shared: bool = False):
    path.parent.mkdir(parents=True, exist_ok=True)
    with open(path, "a+", encoding="utf-8") as handle:
        fcntl.flock(handle.fileno(), fcntl.LOCK_SH if shared else fcntl.LOCK_EX)
        try:
            yield handle
        finally:
            fcntl.flock(handle.fileno(), fcntl.LOCK_UN)


@dataclass
class NetworkConfig:
    default_mode: str = "user_nat"
    host_bridge: str | None = None
    block_host_lan: bool = True
    allow_lan_cidrs: list[str] = field(default_factory=list)
    ssh_port_start: int = 22200
    ssh_port_end: int = 22999
    mcp_port_start: int = 23200
    mcp_port_end: int = 23999
    sync_ssh_hosts_plugin: bool = False


@dataclass
class PluginConfig:
    data_dir: Path
    default_backend: str = "auto"
    default_storage_mode: str = "layerfs"
    default_vcpus: int | None = None
    default_memory_mib: int | None = None
    default_disk_mib: int | None = None
    max_vcpus: int | None = None
    max_memory_mib: int | None = None
    max_disk_mib: int | None = None
    default_image: str | None = None
    image_catalog_url: str | None = None
    shared_dir: Path | None = None
    subject_home_dir: Path | None = None
    storage_dir: Path | None = None
    network: NetworkConfig = field(default_factory=NetworkConfig)

    @classmethod
    def load(cls, data_dir: Path) -> "PluginConfig":
        data_dir = data_dir.resolve()
        raw = read_json(data_dir / "config.json", {})
        if not isinstance(raw, dict):
            raw = {}
        net_raw = raw.get("network") if isinstance(raw.get("network"), dict) else {}
        network = NetworkConfig(
            default_mode=str(net_raw.get("default_mode") or "user_nat"),
            host_bridge=(str(net_raw["bridge"]).strip() if net_raw.get("bridge") else None),
            block_host_lan=bool(net_raw.get("block_host_lan", True)),
            allow_lan_cidrs=[
                str(c) for c in (net_raw.get("allow_lan_cidrs") or []) if isinstance(c, str)
            ],
            ssh_port_start=int(net_raw.get("ssh_port_start", 22200)),
            ssh_port_end=int(net_raw.get("ssh_port_end", 22999)),
            mcp_port_start=int(net_raw.get("mcp_port_start", 23200)),
            mcp_port_end=int(net_raw.get("mcp_port_end", 23999)),
            sync_ssh_hosts_plugin=bool(net_raw.get("sync_ssh_hosts_plugin", False)),
        )
        shared_raw = raw.get("shared_dir")
        subject_home_raw = raw.get("subject_home_dir")
        storage_raw = raw.get("storage_dir")
        return cls(
            data_dir=data_dir,
            default_backend=str(raw.get("default_backend") or "auto"),
            default_storage_mode=str(raw.get("default_storage_mode") or "layerfs"),
            default_vcpus=(int(raw["default_vcpus"]) if raw.get("default_vcpus") is not None else None),
            default_memory_mib=(
                int(raw["default_memory_mib"]) if raw.get("default_memory_mib") is not None else None
            ),
            default_disk_mib=(
                int(raw["default_disk_mib"]) if raw.get("default_disk_mib") is not None else None
            ),
            max_vcpus=(int(raw["max_vcpus"]) if raw.get("max_vcpus") is not None else None),
            max_memory_mib=(int(raw["max_memory_mib"]) if raw.get("max_memory_mib") is not None else None),
            max_disk_mib=(int(raw["max_disk_mib"]) if raw.get("max_disk_mib") is not None else None),
            default_image=(str(raw["default_image"]) if raw.get("default_image") else None),
            image_catalog_url=(str(raw["image_catalog_url"]) if raw.get("image_catalog_url") else None),
            shared_dir=(Path(shared_raw) if isinstance(shared_raw, str) and shared_raw.strip() else None),
            subject_home_dir=(
                Path(subject_home_raw)
                if isinstance(subject_home_raw, str) and subject_home_raw.strip()
                else None
            ),
            storage_dir=(Path(storage_raw) if isinstance(storage_raw, str) and storage_raw.strip() else None),
            network=network,
        )

    def effective_storage_dir(self) -> Path:
        root = self.storage_dir.resolve() if self.storage_dir else (self.data_dir / "storage")
        root.mkdir(parents=True, exist_ok=True)
        return root


def detect_shenko_data_dir(plugin_data_dir: Path) -> Path | None:
    """Infer Shenko's root data_dir when plugin_data_dir is <data_dir>/plugins/<id>/data."""
    resolved = plugin_data_dir.resolve()
    parts = resolved.parts
    if len(parts) >= 4 and resolved.name == "data" and resolved.parent.parent.name == "plugins":
        return resolved.parents[2]
    return None


def detect_managed_home_dir(plugin_data_dir: Path) -> Path | None:
    """Locate Shenko's managed WASI /home directory if present beside plugins/."""
    shenko_root = detect_shenko_data_dir(plugin_data_dir)
    if shenko_root is not None:
        candidate = shenko_root / "home"
        if candidate.is_symlink():
            return None
        if candidate.is_dir():
            return candidate.resolve()
    return None


def detect_home_db_path(plugin_data_dir: Path) -> Path | None:
    """Locate Shenko's authoritative `<data_dir>/home.sqlite3` (strictly outside `/home`)."""
    shenko_root = detect_shenko_data_dir(plugin_data_dir)
    if shenko_root is not None:
        return (shenko_root / "home.sqlite3").resolve()
    return None


def _is_same_or_ancestor(candidate: Path, protected: Path) -> bool:
    try:
        protected.relative_to(candidate)
        return True
    except ValueError:
        return False


def resolve_shared_dir(config: PluginConfig) -> dict[str, Any]:
    """Resolve and strictly validate the bounded /home/vm-shared <-> VM /shared directory.

    Refuses any directory that would expose host root, user HOME, Shenko data_dir,
    shenko.db, node.sqlite3, plugins/, cas/, or .ssh secrets.
    """
    managed_home = detect_managed_home_dir(config.data_dir)
    shenko_root = detect_shenko_data_dir(config.data_dir)

    if config.shared_dir is not None:
        candidate = config.shared_dir.expanduser().resolve()
        source = "config"
        wasm_guest_path = (
            "/home/" + str(candidate.relative_to(managed_home))
            if managed_home is not None and _is_same_or_ancestor(managed_home, candidate)
            else None
        )
    elif managed_home is not None:
        candidate = (managed_home / "vm-shared").resolve()
        source = "managed_home"
        wasm_guest_path = "/home/vm-shared"
    else:
        candidate = (config.data_dir / "shared").resolve()
        source = "plugin_data"
        wasm_guest_path = "/home/vm-shared"

    # Boundary enforcement: never expose root, HOME, Shenko data_dir, or secret dirs.
    home_env = os.environ.get("HOME")
    forbidden_exact = {Path("/").resolve()}
    if home_env:
        forbidden_exact.add(Path(home_env).resolve())
    if shenko_root is not None:
        forbidden_exact.add(shenko_root.resolve())
    if managed_home is not None:
        forbidden_exact.add(managed_home.resolve())

    if candidate in forbidden_exact:
        raise ConfigError(
            f"refused shared transfer directory {candidate}: too broad (would expose secrets or databases)"
        )

    if candidate.name in FORBIDDEN_SHARED_NAMES:
        raise ConfigError(
            f"refused shared transfer directory {candidate}: targets a protected secret or database directory"
        )

    if home_env:
        home_path = Path(home_env).resolve()
        for secret_dir in (".ssh", ".gnupg", ".aws"):
            protected = (home_path / secret_dir).resolve()
            if _is_same_or_ancestor(candidate, protected) or _is_same_or_ancestor(protected, candidate):
                raise ConfigError(
                    f"refused shared transfer directory {candidate}: overlaps host secret directory {secret_dir}"
                )

    if managed_home is not None:
        wasm_ssh = (managed_home / ".ssh").resolve()
        if _is_same_or_ancestor(candidate, wasm_ssh) or _is_same_or_ancestor(wasm_ssh, candidate):
            raise ConfigError(
                f"refused shared transfer directory {candidate}: overlaps managed /home/.ssh"
            )

    if shenko_root is not None:
        plugin_fallback = (config.data_dir / "shared").resolve()
        for protected_name in ("shenko.db", "node.sqlite3", "home.sqlite3", "cas", "plugins"):
            protected = (shenko_root / protected_name).resolve()
            if _is_same_or_ancestor(candidate, protected) or _is_same_or_ancestor(protected, candidate):
                if not (protected_name == "plugins" and source == "plugin_data" and candidate == plugin_fallback):
                    raise ConfigError(
                        f"refused shared transfer directory {candidate}: overlaps Shenko {protected_name}"
                    )

    if candidate.is_dir() and any(
        (candidate / db_name).exists() for db_name in ("shenko.db", "node.sqlite3", "home.sqlite3")
    ):
        raise ConfigError(
            f"refused shared transfer directory {candidate}: directory contains Shenko database files"
        )

    if candidate.is_symlink():
        raise ConfigError(f"refused shared transfer directory {candidate}: symlinks are not allowed")

    candidate.mkdir(parents=True, exist_ok=True)
    with contextlib.suppress(OSError):
        os.chmod(candidate, 0o750)

    return {
        "host_path": str(candidate),
        "wasm_guest_path": wasm_guest_path,
        "vm_guest_path": "/shared",
        "source": source,
        "bounded": True,
        "excludes": ["shenko.db", "node.sqlite3", "home.sqlite3", "host_secrets", "cas"],
    }


def resolve_subject_home(config: PluginConfig, vm_user: str = "shenko") -> dict[str, Any]:
    """Resolve and strictly validate the unified DB-backed subject home (`shenko_home`).

    Mounts Shenko's managed WASI `/home` directly as MicroVM `$HOME` (`/home/<vm_user>`)
    while keeping `home.sqlite3`, `shenko.db`, `node.sqlite3`, `cas/`, `plugins/`, host `/`,
    host `$HOME`, and host `.ssh`/`.gnupg`/`.aws` strictly outside the guest boundary.
    """
    shenko_root = detect_shenko_data_dir(config.data_dir)
    plugin_fallback = (config.data_dir / "subject-home").resolve()

    if config.subject_home_dir is not None:
        raw_candidate = config.subject_home_dir.expanduser()
        if raw_candidate.is_symlink():
            raise ConfigError(f"refused subject home directory {raw_candidate}: symlinks are not allowed")
        candidate = raw_candidate.resolve()
        source = "config"
        db_path = (
            (shenko_root / "home.sqlite3").resolve()
            if shenko_root is not None
            else (candidate.parent / "home.sqlite3").resolve()
        )
    elif shenko_root is not None:
        raw_candidate = shenko_root / "home"
        if raw_candidate.is_symlink():
            raise ConfigError(f"refused subject home directory {raw_candidate}: symlinks are not allowed")
        candidate = raw_candidate.resolve()
        source = "managed_home"
        db_path = (shenko_root / "home.sqlite3").resolve()
    else:
        raw_candidate = config.data_dir / "subject-home"
        if raw_candidate.is_symlink():
            raise ConfigError(f"refused subject home directory {raw_candidate}: symlinks are not allowed")
        candidate = raw_candidate.resolve()
        source = "plugin_data"
        db_path = (config.data_dir / "home.sqlite3").resolve()

    home_env = os.environ.get("HOME")
    forbidden_exact = {Path("/").resolve()}
    if home_env:
        forbidden_exact.add(Path(home_env).resolve())
    if shenko_root is not None:
        forbidden_exact.add(shenko_root.resolve())

    if candidate in forbidden_exact:
        raise ConfigError(
            f"refused subject home directory {candidate}: too broad (would expose host HOME, root, or databases)"
        )

    if candidate.name in FORBIDDEN_SUBJECT_HOME_NAMES:
        raise ConfigError(
            f"refused subject home directory {candidate}: targets a protected secret or database directory"
        )

    if home_env:
        home_path = Path(home_env).resolve()
        for secret_dir in (".ssh", ".gnupg", ".aws"):
            protected = (home_path / secret_dir).resolve()
            if _is_same_or_ancestor(candidate, protected) or _is_same_or_ancestor(protected, candidate):
                raise ConfigError(
                    f"refused subject home directory {candidate}: overlaps host secret directory {secret_dir}"
                )

    if shenko_root is not None:
        for protected_name in ("shenko.db", "node.sqlite3", "home.sqlite3", "cas", "plugins"):
            protected = (shenko_root / protected_name).resolve()
            if _is_same_or_ancestor(candidate, protected) or _is_same_or_ancestor(protected, candidate):
                if not (protected_name == "plugins" and source == "plugin_data" and candidate == plugin_fallback):
                    raise ConfigError(
                        f"refused subject home directory {candidate}: overlaps Shenko {protected_name}"
                    )

    if _is_same_or_ancestor(candidate, db_path):
        raise ConfigError(
            f"refused subject home directory {candidate}: home.sqlite3 must stay outside mounted guest home"
        )

    if candidate.is_dir() and any(
        (candidate / db_name).exists() for db_name in ("shenko.db", "node.sqlite3", "home.sqlite3")
    ):
        raise ConfigError(
            f"refused subject home directory {candidate}: directory contains Shenko database files"
        )

    candidate.mkdir(parents=True, exist_ok=True)
    with contextlib.suppress(OSError):
        os.chmod(candidate, 0o750)

    return {
        "host_path": str(candidate),
        "db_path": str(db_path),
        "wasm_guest_path": "/home",
        "vm_guest_path": f"/home/{vm_user}",
        "mount_tag": "shenko_home",
        "cache_mode": "none",
        "db_backed": True,
        "source": source,
        "bounded": True,
        "excludes": [
            "host_root",
            "host_home",
            "shenko.db",
            "node.sqlite3",
            "home.sqlite3",
            "cas",
            "plugins",
            "host_secrets",
        ],
    }


def recommend_quota(host_resources: dict[str, Any], config: PluginConfig) -> dict[str, Any]:
    """Compute low-quota safe VM defaults grounded in real host CPU/RAM/disk headroom."""
    cpu_count = max(1, int(host_resources.get("cpu_count") or 1))
    mem_avail = int(host_resources.get("mem_available_mib") or 0)
    mem_total = int(host_resources.get("mem_total_mib") or 0)
    disk_free = int(host_resources.get("disk_free_mib") or 0)

    # Keep at least MIN_HOST_RESERVE_MIB free for host OS + Shenko service.
    safe_mem_budget = max(256, min(1024, (mem_avail - MIN_HOST_RESERVE_MIB) // 4)) if mem_avail else DEFAULT_MEMORY_MIB
    if mem_avail and mem_avail < 2048:
        safe_mem_budget = min(safe_mem_budget, 256)
    elif mem_avail and mem_avail <= 6144:
        safe_mem_budget = min(safe_mem_budget, 512)
    else:
        safe_mem_budget = max(512, min(safe_mem_budget, 1024))

    safe_vcpus = 1 if cpu_count <= 8 else 2

    if disk_free:
        usable_disk = max(512, disk_free - MIN_DISK_RESERVE_MIB)
        safe_disk_mib = min(2048 if disk_free < 16384 else 4096, usable_disk // 2 or 512)
    else:
        safe_disk_mib = DEFAULT_DISK_MIB

    vcpus = config.default_vcpus if config.default_vcpus is not None else safe_vcpus
    memory_mib = config.default_memory_mib if config.default_memory_mib is not None else safe_mem_budget
    disk_mib = config.default_disk_mib if config.default_disk_mib is not None else safe_disk_mib

    warnings: list[str] = []
    if mem_avail and memory_mib > max(256, mem_avail - MIN_HOST_RESERVE_MIB):
        warnings.append(
            f"requested memory_mib ({memory_mib}) leaves less than {MIN_HOST_RESERVE_MIB} MiB host reserve"
        )
    if disk_free and disk_free < MIN_DISK_RESERVE_MIB + 512:
        warnings.append(f"low free disk space ({disk_free} MiB free); use sparse/CoW images carefully")

    return {
        "vcpus": max(1, min(vcpus, max(1, cpu_count - 1) if cpu_count > 1 else 1)),
        "memory_mib": max(128, memory_mib),
        "disk_mib": max(256, disk_mib),
        "host_mem_total_mib": mem_total,
        "host_mem_available_mib": mem_avail,
        "host_disk_free_mib": disk_free,
        "low_quota_profile": True,
        "warnings": warnings,
    }


def enforce_quota(
    *,
    vcpus: int,
    memory_mib: int,
    disk_mib: int,
    host_resources: dict[str, Any],
    config: PluginConfig,
    running_vms_mem_mib: int = 0,
) -> dict[str, int]:
    """Enforce hard CPU, RAM, and disk safety ceilings against live host headroom and config caps.

    Prevents a VM create or start from overcommitting memory and OOM-killing the host Shenko
    service, accounting for both MIN_HOST_RESERVE_MIB and already-running MicroVMs' allocated RAM.
    """
    cpu_count = max(1, int(host_resources.get("cpu_count") or 1))
    mem_avail = int(host_resources.get("mem_available_mib") or 0)
    disk_free = int(host_resources.get("disk_free_mib") or 0)

    host_max_vcpus = max(1, cpu_count - 1) if cpu_count > 1 else 1
    max_vcpus = min(host_max_vcpus, max(1, config.max_vcpus)) if config.max_vcpus is not None else host_max_vcpus

    if vcpus < MIN_VCPUS or vcpus > max_vcpus:
        raise ConfigError(
            f"requested vcpus ({vcpus}) outside safe host limit [{MIN_VCPUS}, {max_vcpus}] "
            f"(host_cpus={cpu_count}, config_max_vcpus={config.max_vcpus})"
        )

    if mem_avail > 0:
        live_mem_cap = max(0, mem_avail - MIN_HOST_RESERVE_MIB - max(0, int(running_vms_mem_mib)))
    else:
        live_mem_cap = DEFAULT_MEMORY_MIB
    max_mem = min(live_mem_cap, config.max_memory_mib) if config.max_memory_mib is not None else live_mem_cap

    if memory_mib < MIN_MEMORY_MIB or memory_mib > max_mem:
        raise ConfigError(
            f"requested memory_mib ({memory_mib}) exceeds safe host limit {max_mem} MiB "
            f"(min={MIN_MEMORY_MIB} MiB, host_mem_available={mem_avail} MiB, "
            f"host_reserve={MIN_HOST_RESERVE_MIB} MiB, running_vms_allocated={running_vms_mem_mib} MiB, "
            f"config_max_memory_mib={config.max_memory_mib})"
        )

    if disk_free > 0:
        live_disk_cap = max(0, disk_free - MIN_DISK_RESERVE_MIB)
    else:
        live_disk_cap = DEFAULT_DISK_MIB
    max_disk = min(live_disk_cap, config.max_disk_mib) if config.max_disk_mib is not None else live_disk_cap

    if disk_mib < MIN_DISK_MIB or disk_mib > max_disk:
        raise ConfigError(
            f"requested disk_mib ({disk_mib}) exceeds safe host disk limit {max_disk} MiB "
            f"(min={MIN_DISK_MIB} MiB, host_disk_free={disk_free} MiB, "
            f"disk_reserve={MIN_DISK_RESERVE_MIB} MiB, config_max_disk_mib={config.max_disk_mib})"
        )

    return {"max_vcpus": max_vcpus, "max_memory_mib": max_mem, "max_disk_mib": max_disk}
