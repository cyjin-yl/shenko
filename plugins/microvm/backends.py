"""Pluggable local MicroVM backend drivers.

Every backend runs locally on the host where Shenko itself lives — Linux (KVM),
macOS (Virtualization.framework / HVF), Android (AVF / KVM), or portable QEMU-TCG
software emulation when hardware virtualization is absent or inaccessible.
No external hypervisor (PVE, vCenter, remote daemon) is ever required.
"""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any


@dataclass
class LaunchSpec:
    backend: str
    acceleration: str  # "kvm" | "hvf" | "avf" | "software_tcg"
    hardware_accelerated: bool
    argv: list[str]
    config_files: dict[str, str] = field(default_factory=dict)
    virtiofs_exports: dict[Path, Path] = field(default_factory=dict)
    qmp_socket: str | None = None
    api_socket: str | None = None
    vsock_uds: str | None = None
    shared_mount_protocol: str = "9p"
    notes: list[str] = field(default_factory=list)


class BackendDriver:
    """Base contract for pluggable local MicroVM drivers (x86_64 & aarch64)."""

    name: str = "base"
    acceleration: str = "none"
    hardware_accelerated: bool = False
    supported_os: tuple[str, ...] = ("linux",)
    supported_arches: tuple[str, ...] = ("x86_64", "aarch64")

    def availability(self, probe: dict[str, Any]) -> tuple[bool, str]:
        raise NotImplementedError

    def supports_qcow2_disk(self, probe: dict[str, Any]) -> bool:
        """Whether this backend boots qcow2 backing-chain overlays natively."""
        return False

    def build_launch_spec(
        self,
        *,
        vm: dict[str, Any],
        probe: dict[str, Any],
        disk_path: Path,
        disk_format: str,
        seed_path: Path | None,
        shared_dir: Path,
        runtime_dir: Path,
        network_plan: dict[str, Any],
        subject_home_dir: Path | None = None,
        kernel_path: Path | None = None,
        initrd_path: Path | None = None,
    ) -> LaunchSpec:
        raise NotImplementedError


def _qemu_binary(probe: dict[str, Any], arch: str) -> str | None:
    return probe.get("binaries", {}).get(f"qemu-system-{arch}")


def _build_qemu_argv(
    *,
    qemu_bin: str,
    arch: str,
    accel: str,
    vm: dict[str, Any],
    disk_path: Path,
    disk_format: str,
    seed_path: Path | None,
    shared_dir: Path,
    subject_home_dir: Path | None,
    runtime_dir: Path,
    network_plan: dict[str, Any],
    kernel_path: Path | None,
    initrd_path: Path | None,
    work_dir: Path | None = None,
) -> LaunchSpec:
    vcpus = int(vm["quota"]["vcpus"])
    mem_mib = int(vm["quota"]["memory_mib"])
    qmp_sock = runtime_dir / "qmp.sock"
    serial_log = runtime_dir / "console.log"

    argv = [qemu_bin, "-name", f"shenko-vm-{vm['name']}", "-nographic", "-nodefaults"]

    if arch == "aarch64":
        if accel == "kvm":
            argv += ["-machine", "virt,accel=kvm", "-cpu", "host"]
        elif accel == "hvf":
            argv += ["-machine", "virt,accel=hvf", "-cpu", "host"]
        else:
            argv += ["-machine", "virt,accel=tcg", "-cpu", "cortex-a57"]
    else:
        if accel == "kvm":
            argv += ["-machine", "q35,accel=kvm", "-cpu", "host"]
        elif accel == "hvf":
            argv += ["-machine", "q35,accel=hvf", "-cpu", "host"]
        else:
            argv += ["-machine", "q35,accel=tcg", "-cpu", "max"]

    argv += [
        "-smp", str(vcpus),
        "-m", str(mem_mib),
        "-qmp", f"unix:{qmp_sock},server=on,wait=off",
        "-chardev", f"file,id=char0,path={serial_log}",
        "-serial", "chardev:char0",
    ]

    if kernel_path is not None:
        argv += ["-kernel", str(kernel_path)]
        if initrd_path is not None:
            argv += ["-initrd", str(initrd_path)]
        console_dev = "ttyAMA0" if arch == "aarch64" else "ttyS0"
        argv += ["-append", f"console={console_dev} root=/dev/vda rw"]

    argv += [
        "-drive", f"file={disk_path},if=virtio,format={disk_format}",
    ]

    if seed_path is not None:
        argv += [
            "-drive", f"file={seed_path},if=virtio,format=raw,readonly=on",
        ]

    # Unified DB-backed subject home: managed WASI `/home` -> guest `$HOME` via tag `shenko_home`
    # (mounted with `cache=none` in guest cloud-init so credentials stay immediately coherent).
    if subject_home_dir is not None:
        argv += [
            "-fsdev", f"local,id=fs_home,path={subject_home_dir},security_model=mapped-xattr",
            "-device", "virtio-9p-pci,fsdev=fs_home,mount_tag=shenko_home",
        ]

    # 默认传输目录已在家园内，避免再次通过可变的子路径打开它。
    if subject_home_dir is None or shared_dir != subject_home_dir / "vm-shared":
        argv += [
            "-fsdev", f"local,id=fs_shared,path={shared_dir},security_model=mapped-xattr",
            "-device", "virtio-9p-pci,fsdev=fs_shared,mount_tag=shenko_shared",
        ]

    # The versioned /work folder. LayerFS keeps no extended attributes, so the
    # guest's files belong to the host user; the branch is a mount of its own.
    if work_dir is not None:
        argv += [
            "-fsdev", f"local,id=fs_work,path={work_dir},security_model=none,multidevs=remap",
            "-device", "virtio-9p-pci,fsdev=fs_work,mount_tag=shenko_work",
        ]

    # Network uplink + isolated loopback SSH & declared MCP HTTP forwards.
    net_mode = network_plan["mode"]
    ssh_port = int(network_plan["ssh_host_port"])
    extra_fwds: list[str] = []
    for entry in network_plan.get("forwarded_ports") or []:
        if not isinstance(entry, dict):
            continue
        if entry.get("host", "127.0.0.1") != "127.0.0.1":
            continue
        hport = int(entry.get("host_port") or 0)
        gport = int(entry.get("guest_port") or 0)
        if 1024 <= hport <= 65535 and 1 <= gport <= 65535 and hport != ssh_port:
            extra_fwds.append(f",hostfwd=tcp:127.0.0.1:{hport}-:{gport}")
    extra_fwd_str = "".join(extra_fwds)
    notes: list[str] = []

    if net_mode == "host_bridge":
        bridge = network_plan["bridge"]
        argv += [
            "-netdev", f"bridge,id=net0,br={bridge}",
            "-device", "virtio-net-pci,netdev=net0",
            # Dedicated loopback SSH/MCP channel so WASM/SSH and host MCP reach the VM deterministically.
            "-netdev", f"user,id=netssh,restrict=on,hostfwd=tcp:127.0.0.1:{ssh_port}-:22{extra_fwd_str}",
            "-device", "virtio-net-pci,netdev=netssh",
        ]
        notes.append(f"outside uplink bridged via owner-configured host link {bridge}; SSH pinned to 127.0.0.1:{ssh_port}")
    elif net_mode == "isolated":
        argv += [
            "-netdev", f"user,id=net0,restrict=on,hostfwd=tcp:127.0.0.1:{ssh_port}-:22{extra_fwd_str}",
            "-device", "virtio-net-pci,netdev=net0",
        ]
        notes.append(f"isolated virtual network (no outside uplink); SSH pinned to 127.0.0.1:{ssh_port}")
    else:
        # Portable user-mode NAT (SLIRP): works without root on Linux, macOS, Android.
        argv += [
            "-netdev", f"user,id=net0,hostfwd=tcp:127.0.0.1:{ssh_port}-:22{extra_fwd_str}",
            "-device", "virtio-net-pci,netdev=net0",
        ]
        notes.append(f"portable user-mode NAT uplink (rootless); SSH pinned to 127.0.0.1:{ssh_port}")

    hw = accel in ("kvm", "hvf")
    accel_label = accel if hw else "software_tcg"
    if not hw:
        notes.append("running in QEMU-TCG software emulation mode (no hardware virtualization acceleration)")

    return LaunchSpec(
        backend=f"qemu-{accel}" if accel in ("kvm", "tcg") else "apple-vf",
        acceleration=accel_label,
        hardware_accelerated=hw,
        argv=argv,
        qmp_socket=str(qmp_sock),
        shared_mount_protocol="9p",
        notes=notes,
    )


class QemuKvmBackend(BackendDriver):
    name = "qemu-kvm"
    acceleration = "kvm"
    hardware_accelerated = True
    supported_os = ("linux",)
    supported_arches = ("x86_64", "aarch64")

    def availability(self, probe: dict[str, Any]) -> tuple[bool, str]:
        if probe["os"] != "linux":
            return False, "requires Linux"
        arch = probe["arch"]
        hw = probe["hardware_virt"]
        if not hw.get("accessible") or hw.get("kind") != "kvm":
            return False, hw.get("reason") or "/dev/kvm not accessible"
        if not _qemu_binary(probe, arch):
            return False, f"qemu-system-{arch} not found on PATH or plugin bin/"
        return True, f"KVM hardware acceleration via qemu-system-{arch}"

    def supports_qcow2_disk(self, probe: dict[str, Any]) -> bool:
        return True

    def build_launch_spec(self, **kwargs) -> LaunchSpec:
        probe = kwargs["probe"]
        arch = kwargs["vm"].get("arch") or probe["arch"]
        qemu_bin = _qemu_binary(probe, arch) or f"qemu-system-{arch}"
        return _build_qemu_argv(
            qemu_bin=qemu_bin,
            arch=arch,
            accel="kvm",
            vm=kwargs["vm"],
            disk_path=kwargs["disk_path"],
            disk_format=kwargs["disk_format"],
            seed_path=kwargs["seed_path"],
            shared_dir=kwargs["shared_dir"],
            subject_home_dir=kwargs.get("subject_home_dir"),
            runtime_dir=kwargs["runtime_dir"],
            network_plan=kwargs["network_plan"],
            kernel_path=kwargs.get("kernel_path"),
            initrd_path=kwargs.get("initrd_path"),
            work_dir=kwargs.get("work_dir"),
        )


class FirecrackerBackend(BackendDriver):
    name = "firecracker"
    acceleration = "kvm"
    hardware_accelerated = True
    supported_os = ("linux",)
    supported_arches = ("x86_64", "aarch64")

    def availability(self, probe: dict[str, Any]) -> tuple[bool, str]:
        if probe["os"] != "linux":
            return False, "requires Linux"
        hw = probe["hardware_virt"]
        if not hw.get("accessible") or hw.get("kind") != "kvm":
            return False, hw.get("reason") or "/dev/kvm not accessible"
        if not probe.get("binaries", {}).get("firecracker"):
            return False, "firecracker binary not found on PATH or plugin bin/"
        return True, "Firecracker KVM microVM backend available"

    def build_launch_spec(self, **kwargs) -> LaunchSpec:
        vm = kwargs["vm"]
        probe = kwargs["probe"]
        runtime_dir: Path = kwargs["runtime_dir"]
        disk_path: Path = kwargs["disk_path"]
        kernel_path: Path | None = kwargs.get("kernel_path")
        initrd_path: Path | None = kwargs.get("initrd_path")
        network_plan: dict[str, Any] = kwargs["network_plan"]

        api_sock = runtime_dir / "firecracker.sock"
        vsock_uds = runtime_dir / "vsock.sock"
        cfg_path = runtime_dir / "firecracker-config.json"

        fc_config: dict[str, Any] = {
            "boot-source": {
                "kernel_image_path": str(kernel_path or (runtime_dir / "vmlinux")),
                "boot_args": "console=ttyS0 reboot=k panic=1 pci=off root=/dev/vda rw",
            },
            "drives": [
                {
                    "drive_id": "rootfs",
                    "path_on_host": str(disk_path),
                    "is_root_device": True,
                    "is_read_only": False,
                }
            ],
            "machine-config": {
                "vcpu_count": int(vm["quota"]["vcpus"]),
                "mem_size_mib": int(vm["quota"]["memory_mib"]),
            },
            "vsock": {
                "guest_cid": 3,
                "uds_path": str(vsock_uds),
            },
        }
        if initrd_path is not None:
            fc_config["boot-source"]["initrd_path"] = str(initrd_path)
        if network_plan["mode"] == "host_bridge" and network_plan.get("tap_device"):
            fc_config["network-interfaces"] = [
                {"iface_id": "eth0", "host_dev_name": network_plan["tap_device"]}
            ]

        fc_bin = probe.get("binaries", {}).get("firecracker") or "firecracker"
        return LaunchSpec(
            backend=self.name,
            acceleration="kvm",
            hardware_accelerated=True,
            argv=[fc_bin, "--api-sock", str(api_sock), "--config-file", str(cfg_path)],
            config_files={str(cfg_path): json.dumps(fc_config, indent=2)},
            api_socket=str(api_sock),
            vsock_uds=str(vsock_uds),
            shared_mount_protocol="ssh_sftp_or_virtiofs",
            notes=[
                "Firecracker microVM with vsock SSH bridge (127.0.0.1 forwarded to vsock CID 3:22)"
            ],
        )


class CloudHypervisorBackend(BackendDriver):
    name = "cloud-hypervisor"
    acceleration = "kvm"
    hardware_accelerated = True
    supported_os = ("linux",)
    supported_arches = ("x86_64", "aarch64")

    def availability(self, probe: dict[str, Any]) -> tuple[bool, str]:
        if probe["os"] != "linux":
            return False, "requires Linux"
        hw = probe["hardware_virt"]
        if not hw.get("accessible") or hw.get("kind") != "kvm":
            return False, hw.get("reason") or "/dev/kvm not accessible"
        if not probe.get("binaries", {}).get("cloud-hypervisor"):
            return False, "cloud-hypervisor binary not found on PATH or plugin bin/"
        if not probe["binaries"].get("virtiofsd"):
            return False, "virtiofsd required for shared home"
        return True, "Cloud-Hypervisor KVM backend available"

    def build_launch_spec(self, **kwargs) -> LaunchSpec:
        vm = kwargs["vm"]
        probe = kwargs["probe"]
        runtime_dir: Path = kwargs["runtime_dir"]
        disk_path: Path = kwargs["disk_path"]
        kernel_path: Path | None = kwargs.get("kernel_path")
        initrd_path: Path | None = kwargs.get("initrd_path")
        api_sock = runtime_dir / "ch-api.sock"
        vsock_uds = runtime_dir / "vsock.sock"
        virtiofs_sock = runtime_dir / "virtiofs-shared.sock"

        ch_bin = probe.get("binaries", {}).get("cloud-hypervisor") or "cloud-hypervisor"
        argv = [
            ch_bin,
            "--api-socket", str(api_sock),
            "--cpus", f"boot={int(vm['quota']['vcpus'])}",
            "--memory", f"size={int(vm['quota']['memory_mib'])}M,shared=on",
            "--disk", f"path={disk_path}",
            "--vsock", f"cid=3,socket={vsock_uds}",
            "--console", "off",
            "--serial", f"file={runtime_dir / 'console.log'}",
        ]
        if kernel_path is not None:
            argv += ["--kernel", str(kernel_path)]
        if initrd_path is not None:
            argv += ["--initramfs", str(initrd_path)]
        if kwargs.get("seed_path"):
            argv += ["--disk", f"path={kwargs['seed_path']},readonly=on"]
        exports = {}
        home = kwargs.get("subject_home_dir")
        if home is not None:
            home_socket = runtime_dir / "virtiofs-home.sock"
            argv += ["--fs", f"tag=shenko_home,socket={home_socket}"]
            exports[home_socket] = home
        if home is None or kwargs["shared_dir"] != home / "vm-shared":
            argv += ["--fs", f"tag=shenko_shared,socket={virtiofs_sock}"]
            exports[virtiofs_sock] = kwargs["shared_dir"]
        return LaunchSpec(
            backend=self.name,
            acceleration="kvm",
            hardware_accelerated=True,
            argv=argv,
            api_socket=str(api_sock),
            vsock_uds=str(vsock_uds),
            virtiofs_exports=exports,
            shared_mount_protocol="virtiofs",
            notes=["Cloud-Hypervisor with virtiofsd"],
        )


class MacosVirtualizationBackend(BackendDriver):
    name = "apple-vf"
    acceleration = "hvf"
    hardware_accelerated = True
    supported_os = ("darwin",)
    supported_arches = ("aarch64", "x86_64")

    def availability(self, probe: dict[str, Any]) -> tuple[bool, str]:
        if probe["os"] != "darwin":
            return False, "requires macOS"
        hw = probe["hardware_virt"]
        if not hw.get("accessible"):
            return False, hw.get("reason") or "Apple Hypervisor.framework unavailable"
        bins = probe.get("binaries", {})
        if bins.get("vfkit"):
            return True, "macOS Virtualization.framework available via vfkit"
        if _qemu_binary(probe, probe["arch"]):
            return True, f"macOS HVF available via qemu-system-{probe['arch']}"
        return False, "neither vfkit nor qemu-system found on PATH"

    def supports_qcow2_disk(self, probe: dict[str, Any]) -> bool:
        # vfkit boots raw block devices without qcow2 backing chains; qemu-hvf supports qcow2.
        bins = probe.get("binaries", {})
        return (not bool(bins.get("vfkit"))) and bool(_qemu_binary(probe, probe["arch"]))

    def build_launch_spec(self, **kwargs) -> LaunchSpec:
        vm = kwargs["vm"]
        probe = kwargs["probe"]
        bins = probe.get("binaries", {})
        if bins.get("vfkit"):
            shared_dir: Path = kwargs["shared_dir"]
            subject_home_dir: Path | None = kwargs.get("subject_home_dir")
            disk_path: Path = kwargs["disk_path"]
            kernel_path: Path | None = kwargs.get("kernel_path")
            initrd_path: Path | None = kwargs.get("initrd_path")
            argv = [
                bins["vfkit"],
                "--cpus", str(int(vm["quota"]["vcpus"])),
                "--memory", str(int(vm["quota"]["memory_mib"])),
                "--device", f"virtio-blk,path={disk_path}",
            ]
            if subject_home_dir is not None:
                argv += ["--device", f"virtio-fs,sharedDir={subject_home_dir},mountTag=shenko_home"]
            if subject_home_dir is None or shared_dir != subject_home_dir / "vm-shared":
                argv += ["--device", f"virtio-fs,sharedDir={shared_dir},mountTag=shenko_shared"]
            if kwargs.get("seed_path"):
                argv += ["--device", f"virtio-blk,path={kwargs['seed_path']},readonly"]
            argv += ["--device", "virtio-net,nat"]
            if kernel_path is not None:
                boot = f"linux,kernel={kernel_path},cmdline=console=hvc0 root=/dev/vda rw"
                if initrd_path is not None:
                    boot += f",initrd={initrd_path}"
                argv += ["--bootloader", boot]
            return LaunchSpec(
                backend=self.name,
                acceleration="hvf",
                hardware_accelerated=True,
                argv=argv,
                shared_mount_protocol="virtiofs",
                notes=["macOS Virtualization.framework (vfkit) with native VirtioFS shenko_home ($HOME) + /shared and user NAT"],
            )
        arch = vm.get("arch") or probe["arch"]
        qemu_bin = _qemu_binary(probe, arch) or f"qemu-system-{arch}"
        return _build_qemu_argv(
            qemu_bin=qemu_bin,
            arch=arch,
            accel="hvf",
            vm=vm,
            disk_path=kwargs["disk_path"],
            disk_format=kwargs["disk_format"],
            seed_path=kwargs["seed_path"],
            shared_dir=kwargs["shared_dir"],
            subject_home_dir=kwargs.get("subject_home_dir"),
            runtime_dir=kwargs["runtime_dir"],
            network_plan=kwargs["network_plan"],
            kernel_path=kwargs.get("kernel_path"),
            initrd_path=kwargs.get("initrd_path"),
            work_dir=kwargs.get("work_dir"),
        )


class AndroidAvfBackend(BackendDriver):
    name = "android-avf"
    acceleration = "avf"
    hardware_accelerated = True
    supported_os = ("linux",)
    supported_arches = ("aarch64",)

    def availability(self, probe: dict[str, Any]) -> tuple[bool, str]:
        if not probe.get("is_android"):
            return False, "requires Android runtime"
        if probe["arch"] != "aarch64":
            return False, "Android AVF requires aarch64"
        bins = probe.get("binaries", {})
        if bins.get("vm"):
            return True, "Android Virtualization Framework (AVF) available"
        if bins.get("crosvm") and probe["hardware_virt"].get("accessible"):
            return True, "Android pKVM/KVM available via crosvm"
        return False, "Android AVF `vm` binary and crosvm/KVM not accessible"

    def build_launch_spec(self, **kwargs) -> LaunchSpec:
        vm = kwargs["vm"]
        probe = kwargs["probe"]
        bins = probe.get("binaries", {})
        disk_path: Path = kwargs["disk_path"]
        shared_dir: Path = kwargs["shared_dir"]
        subject_home_dir: Path | None = kwargs.get("subject_home_dir")
        runtime_dir: Path = kwargs["runtime_dir"]
        kernel_path: Path | None = kwargs.get("kernel_path")
        vm_user = str((vm.get("network") or {}).get("ssh_user") or "shenko")

        if bins.get("vm"):
            cfg_path = runtime_dir / "avf-vm-config.json"
            shared_paths = []
            if subject_home_dir is None or shared_dir != subject_home_dir / "vm-shared":
                shared_paths.append({"host": str(shared_dir), "guest": "/shared"})
            if subject_home_dir is not None:
                shared_paths.insert(0, {"host": str(subject_home_dir), "guest": f"/home/{vm_user}"})
            avf_cfg = {
                "name": vm["name"],
                "cpu_count": int(vm["quota"]["vcpus"]),
                "memory_mib": int(vm["quota"]["memory_mib"]),
                "disks": [{"image": str(disk_path), "writable": True}],
                "shared_paths": shared_paths,
                "network": True,
            }
            return LaunchSpec(
                backend=self.name,
                acceleration="avf",
                hardware_accelerated=True,
                argv=[bins["vm"], "run", str(cfg_path)],
                config_files={str(cfg_path): json.dumps(avf_cfg, indent=2)},
                shared_mount_protocol="virtiofs",
                notes=["Android Virtualization Framework (pKVM) local VM"],
            )

        crosvm_bin = bins.get("crosvm") or "crosvm"
        argv = [
            crosvm_bin, "run",
            "--cpus", str(int(vm["quota"]["vcpus"])),
            "--mem", str(int(vm["quota"]["memory_mib"])),
            "--rwdisk", str(disk_path),
        ]
        if subject_home_dir is not None:
            argv += ["--shared-dir", f"{subject_home_dir}:shenko_home:type=fs"]
        if subject_home_dir is None or shared_dir != subject_home_dir / "vm-shared":
            argv += ["--shared-dir", f"{shared_dir}:shenko_shared:type=fs"]
        if kwargs.get("seed_path"):
            argv += ["--disk", str(kwargs["seed_path"])]
        argv.append(str(kernel_path or (runtime_dir / "Image")))
        return LaunchSpec(
            backend=self.name,
            acceleration="avf",
            hardware_accelerated=True,
            argv=argv,
            shared_mount_protocol="virtiofs",
            notes=["Android crosvm KVM/pKVM local VM"],
        )


class QemuTcgBackend(BackendDriver):
    name = "qemu-tcg"
    acceleration = "software_tcg"
    hardware_accelerated = False
    supported_os = ("linux", "darwin", "windows")
    supported_arches = ("x86_64", "aarch64")

    def availability(self, probe: dict[str, Any]) -> tuple[bool, str]:
        arch = probe["arch"]
        if not _qemu_binary(probe, arch):
            return False, f"qemu-system-{arch} not found on PATH or plugin bin/"
        return True, f"portable QEMU-TCG software emulation via qemu-system-{arch} (no hardware virt required)"

    def supports_qcow2_disk(self, probe: dict[str, Any]) -> bool:
        return True

    def build_launch_spec(self, **kwargs) -> LaunchSpec:
        probe = kwargs["probe"]
        arch = kwargs["vm"].get("arch") or probe["arch"]
        qemu_bin = _qemu_binary(probe, arch) or f"qemu-system-{arch}"
        return _build_qemu_argv(
            qemu_bin=qemu_bin,
            arch=arch,
            accel="tcg",
            vm=kwargs["vm"],
            disk_path=kwargs["disk_path"],
            disk_format=kwargs["disk_format"],
            seed_path=kwargs["seed_path"],
            shared_dir=kwargs["shared_dir"],
            subject_home_dir=kwargs.get("subject_home_dir"),
            runtime_dir=kwargs["runtime_dir"],
            network_plan=kwargs["network_plan"],
            kernel_path=kwargs.get("kernel_path"),
            initrd_path=kwargs.get("initrd_path"),
            work_dir=kwargs.get("work_dir"),
        )


ALL_DRIVERS: tuple[BackendDriver, ...] = (
    AndroidAvfBackend(),
    MacosVirtualizationBackend(),
    QemuKvmBackend(),
    CloudHypervisorBackend(),
    FirecrackerBackend(),
    QemuTcgBackend(),
)

DRIVER_BY_NAME: dict[str, BackendDriver] = {driver.name: driver for driver in ALL_DRIVERS}


def evaluate_backends(probe: dict[str, Any]) -> list[dict[str, Any]]:
    results = []
    for driver in ALL_DRIVERS:
        available, reason = driver.availability(probe)
        results.append({
            "name": driver.name,
            "available": available,
            "acceleration": driver.acceleration,
            "hardware_accelerated": driver.hardware_accelerated,
            "supports_qcow2_disk": driver.supports_qcow2_disk(probe),
            "supported_arches": list(driver.supported_arches),
            "reason": reason,
        })
    return results


def select_backend(probe: dict[str, Any], requested: str = "auto") -> tuple[BackendDriver | None, dict[str, Any]]:
    """Choose the best available local backend or return truthful unavailability."""
    evaluated = evaluate_backends(probe)
    if requested != "auto":
        driver = DRIVER_BY_NAME.get(requested)
        if driver is None:
            return None, {
                "selected": None,
                "acceleration": "none",
                "hardware_accelerated": False,
                "reason": f"unknown backend {requested!r}",
                "backends": evaluated,
            }
        ok, reason = driver.availability(probe)
        if not ok:
            return None, {
                "selected": None,
                "acceleration": "none",
                "hardware_accelerated": False,
                "reason": f"requested backend {requested!r} is unavailable: {reason}",
                "backends": evaluated,
            }
        return driver, {
            "selected": driver.name,
            "acceleration": driver.acceleration,
            "hardware_accelerated": driver.hardware_accelerated,
            "reason": reason,
            "backends": evaluated,
        }

    for driver in ALL_DRIVERS:
        ok, reason = driver.availability(probe)
        if ok:
            return driver, {
                "selected": driver.name,
                "acceleration": driver.acceleration,
                "hardware_accelerated": driver.hardware_accelerated,
                "reason": reason,
                "backends": evaluated,
            }

    hw_reason = probe.get("hardware_virt", {}).get("reason", "")
    return None, {
        "selected": None,
        "acceleration": "none",
        "hardware_accelerated": False,
        "reason": (
            f"no local VM backend binary found on PATH or plugin bin/ ({hw_reason}). "
            f"Install qemu-system-{probe['arch']} (works with KVM or software TCG), "
            "firecracker, cloud-hypervisor, or vfkit."
        ),
        "backends": evaluated,
    }
