"""Local host virtualization, architecture, binary, and resource probing.

Runs strictly locally (zero external hypervisor / PVE assumptions). Honestly reports:
- OS and CPU architecture (x86_64, aarch64, etc.) and Android environment detection
- Hardware virtualization presence vs actual accessibility (e.g. /dev/kvm present but
  missing kvm group permission)
- Available hypervisor, disk/CoW, network, and SSH binaries (both system PATH and
  plugin-managed binaries under SHENKO_PLUGIN_DATA/bin)
- Real CPU, RAM, and disk headroom
"""

from __future__ import annotations

import os
import platform
import shutil
import subprocess
from pathlib import Path
from typing import Any

ARCH_MAP = {
    "x86_64": "x86_64",
    "amd64": "x86_64",
    "aarch64": "aarch64",
    "arm64": "aarch64",
}

PROBED_BINARIES = (
    "qemu-system-x86_64",
    "qemu-system-aarch64",
    "qemu-img",
    "firecracker",
    "cloud-hypervisor",
    "vfkit",
    "crosvm",
    "virtiofsd",
    "gvproxy",
    "passt",
    "slirp4netns",
    "fuse-overlayfs",
    "fusermount3",
    "ssh",
    "ssh-keygen",
    "ip",
    "mkisofs",
    "genisoimage",
    "xorriso",
)


def normalize_arch(machine: str | None = None) -> str:
    raw = (machine or platform.machine() or "").lower()
    return ARCH_MAP.get(raw, raw or "unknown")


def detect_android() -> bool:
    if os.environ.get("ANDROID_ROOT") or os.environ.get("ANDROID_DATA"):
        return True
    if Path("/system/build.prop").exists() or Path("/apex/com.android.virt").exists():
        return True
    return False


def _read_linux_meminfo() -> tuple[int, int]:
    """Return (total_mib, available_mib) from /proc/meminfo."""
    try:
        text = Path("/proc/meminfo").read_text(encoding="utf-8")
    except OSError:
        return 0, 0
    vals: dict[str, int] = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) >= 2 and parts[1].isdigit():
            vals[parts[0].rstrip(":")] = int(parts[1])
    total_kib = vals.get("MemTotal", 0)
    avail_kib = vals.get("MemAvailable", vals.get("MemFree", 0))
    return total_kib // 1024, avail_kib // 1024


def _read_darwin_meminfo() -> tuple[int, int]:
    try:
        out = subprocess.check_output(["sysctl", "-n", "hw.memsize"], text=True, timeout=3).strip()
        total_mib = int(out) // (1024 * 1024)
        # Conservative estimate when vm_stat isn't parsed.
        return total_mib, total_mib // 2
    except Exception:
        return 0, 0


def _detect_cpu_virt_extension() -> str | None:
    try:
        text = Path("/proc/cpuinfo").read_text(encoding="utf-8", errors="ignore")
    except OSError:
        return None
    for flag in ("vmx", "svm"):
        if f" {flag} " in text or f" {flag}\n" in text:
            return flag
    return None


def _probe_hardware_virt(os_name: str, is_android: bool) -> dict[str, Any]:
    if os_name == "darwin":
        try:
            out = subprocess.check_output(["sysctl", "-n", "kern.hv_support"], text=True, timeout=3).strip()
            supported = out == "1"
        except Exception:
            supported = False
        return {
            "kind": "hvf",
            "present": supported,
            "accessible": supported,
            "device": "Hypervisor.framework",
            "cpu_extension": None,
            "reason": "Apple Hypervisor.framework available" if supported else "kern.hv_support != 1",
        }

    if is_android:
        avf_bin = Path("/apex/com.android.virt/bin/vm")
        kvm = Path("/dev/kvm")
        kvm_present = kvm.exists()
        kvm_rw = kvm_present and os.access(kvm, os.R_OK | os.W_OK)
        if avf_bin.exists():
            return {
                "kind": "avf",
                "present": True,
                "accessible": os.access(avf_bin, os.X_OK),
                "device": str(avf_bin),
                "cpu_extension": "el2/pkvm",
                "reason": "Android Virtualization Framework detected",
            }
        if kvm_present:
            return {
                "kind": "kvm",
                "present": True,
                "accessible": kvm_rw,
                "device": "/dev/kvm",
                "cpu_extension": _detect_cpu_virt_extension(),
                "reason": (
                    "/dev/kvm accessible"
                    if kvm_rw
                    else "permission denied on /dev/kvm (software TCG fallback will be used)"
                ),
            }
        return {
            "kind": "none",
            "present": False,
            "accessible": False,
            "device": None,
            "cpu_extension": None,
            "reason": "neither Android AVF nor /dev/kvm detected; software TCG fallback applies",
        }

    if os_name == "linux":
        kvm = Path("/dev/kvm")
        ext = _detect_cpu_virt_extension()
        present = kvm.exists()
        accessible = present and os.access(kvm, os.R_OK | os.W_OK)
        if accessible:
            reason = f"/dev/kvm read/write accessible ({ext or 'kvm'})"
        elif present:
            reason = (
                "/dev/kvm exists but is not read/write accessible by current user "
                "(add user to kvm group or adjust ACL for KVM; software TCG fallback remains available)"
            )
        else:
            reason = (
                "/dev/kvm not present on this host "
                "(software TCG fallback remains available)"
            )
        return {
            "kind": "kvm" if present else "none",
            "present": present,
            "accessible": accessible,
            "device": "/dev/kvm" if present else None,
            "cpu_extension": ext,
            "reason": reason,
        }

    return {
        "kind": "none",
        "present": False,
        "accessible": False,
        "device": None,
        "cpu_extension": None,
        "reason": f"hardware virtualization probe not implemented for {os_name}; software fallback applies",
    }


def _find_binary(name: str, plugin_bin_dir: Path | None) -> str | None:
    if plugin_bin_dir is not None:
        candidate = plugin_bin_dir / name
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    if name == "vm" and Path("/apex/com.android.virt/bin/vm").is_file():
        return "/apex/com.android.virt/bin/vm"
    return shutil.which(name)


def probe_host(data_dir: Path, *, system: str | None = None, machine: str | None = None) -> dict[str, Any]:
    """Collect a truthful snapshot of local host capabilities and resource headroom."""
    os_name = (system or platform.system() or "unknown").lower()
    arch = normalize_arch(machine)
    is_android = detect_android() if system is None else False

    plugin_bin_dir = data_dir / "bin"
    binaries: dict[str, str | None] = {
        name: _find_binary(name, plugin_bin_dir) for name in PROBED_BINARIES
    }
    if is_android:
        binaries["vm"] = _find_binary("vm", plugin_bin_dir)

    hw_virt = _probe_hardware_virt(os_name, is_android)

    if os_name == "linux":
        mem_total, mem_avail = _read_linux_meminfo()
    elif os_name == "darwin":
        mem_total, mem_avail = _read_darwin_meminfo()
    else:
        mem_total, mem_avail = 0, 0

    try:
        disk = shutil.disk_usage(data_dir if data_dir.exists() else data_dir.parent)
        disk_total_mib = disk.total // (1024 * 1024)
        disk_free_mib = disk.free // (1024 * 1024)
    except OSError:
        disk_total_mib, disk_free_mib = 0, 0

    return {
        "os": os_name,
        "arch": arch,
        "is_android": is_android,
        "hardware_virt": hw_virt,
        "binaries": binaries,
        "resources": {
            "cpu_count": os.cpu_count() or 1,
            "mem_total_mib": mem_total,
            "mem_available_mib": mem_avail,
            "disk_total_mib": disk_total_mib,
            "disk_free_mib": disk_free_mib,
        },
        "external_hypervisor_required": False,
    }
