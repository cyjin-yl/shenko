"""用本机可信内核和 BusyBox 启动无网络的临时 Linux guest，验证真实 9p 读写。

由 unified_home_db 的 WASI 测试在 SHENKO_QEMU_HOME_E2E=1 时调用。
单独运行时从插件的 SQLite 桥写入合成数据，无需访问实际安装。
"""
import hashlib
import os
from pathlib import Path
import runpy
import shutil
import subprocess
import sys
import tempfile

PLUGINS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(PLUGINS / "microvm"))
import backends
from home_db import HomeDbBridge


def initrd(work: Path, kernel: Path, inputs: dict[str, bytes]) -> Path:
    tree = work / "initramfs"
    for sub in ("bin", "dev", "sys", "proc", "etc", "home/guest"):
        (tree / sub).mkdir(parents=True)
    busybox = shutil.which("busybox")
    shutil.copy(busybox, tree / "bin/busybox")
    (tree / "bin/sh").symlink_to("busybox")
    libs = subprocess.run(["ldd", busybox], capture_output=True, text=True).stdout
    for word in libs.split():
        if word.startswith("/"):
            target = tree / word[1:]
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(word, target)
    (tree / "etc/passwd").write_text(f"guest:x:{os.getuid()}:{os.getgid()}::/home/guest:/bin/sh\n")
    (tree / "etc/group").write_text(f"guest:x:{os.getgid()}:\n")
    release = kernel.name.removeprefix("vmlinuz-")
    modules = {}
    for driver in ("virtio_pci", "9pnet_virtio", "9p"):
        deps = subprocess.check_output([shutil.which("modprobe") or "/usr/sbin/modprobe", "-d", kernel.parents[1], "-S", release, "--show-depends", driver], text=True)
        for line in deps.splitlines():
            if line.startswith("insmod "):
                path = Path(line.split()[1])
                modules.setdefault(path, f"module{len(modules)}.ko")
    commands = []
    for path, name in modules.items():
        codec = {".xz": "xz", ".zst": "zstd", ".gz": "gzip"}.get(path.suffix)
        if codec:
            with (tree / name).open("wb") as out:
                subprocess.run([codec, "-dc", path], stdout=out, check=True)
        else:
            shutil.copy(path, tree / name)
        commands.append(f"insmod /{name}")
    checks = "".join(f"{hashlib.sha256(body).hexdigest()}  {name}\n" for name, body in inputs.items())
    (tree / "checks").write_text(checks)
    (tree / "init").write_text("""#!/bin/sh
export PATH=/bin
for tool in mount insmod su sha256sum mv sync poweroff; do busybox ln -s /bin/busybox /bin/$tool; done
mount -t devtmpfs devtmpfs /dev
mount -t sysfs sysfs /sys
mount -t proc proc /proc
exec >/dev/console 2>&1
trap 'poweroff -f' EXIT
set -e
""" + "\n".join(commands) + """
mount -t 9p -o trans=virtio,version=9p2000.L,cache=none shenko_home /home/guest
su guest -c 'cd "$HOME" && sha256sum -c /checks && printf refreshed >.config/gh/new && mv .config/gh/new .config/gh/hosts.yml && sync'
echo HOME_ROUNDTRIP_OK
""")
    (tree / "init").chmod(0o755)
    archive = work / "initrd"
    with archive.open("wb") as out:
        names = "\n".join(str(p.relative_to(tree)) for p in tree.rglob("*")) + "\n"
        subprocess.run(["cpio", "-o", "-H", "newc", "--owner=0:0"], input=names.encode(), cwd=tree, stdout=out, check=True)
    return archive


def roundtrip(data: Path, work: Path, standalone: bool) -> None:
    if not standalone and not data.name.startswith("shenko-unified-home-wasi-roundtrip-"):
        raise ValueError("expected an isolated WASI test directory")
    home = data / "home"
    bridge = HomeDbBridge(data / "home.sqlite3", home)
    names = [".config/gh/hosts.yml", ".config/mail/accounts.json", "notes.txt"]
    if standalone:
        home.mkdir()
        for name in names:
            bridge.put_file(name, b"fixture", mode=0o600)
        bridge.sync_bidirectional()
    inputs = {name: bridge.get(name)["content_blob"] for name in names}
    assert all(inputs.values()) and bridge.get(names[0])["is_secret_excluded"]
    kernel = Path(os.environ.get("SHENKO_QEMU_KERNEL", f"/boot/vmlinuz-{os.uname().release}"))
    archive = initrd(work, kernel, inputs)
    accel = "kvm" if os.access("/dev/kvm", os.R_OK | os.W_OK) else "tcg"
    driver = backends.QemuKvmBackend() if accel == "kvm" else backends.QemuTcgBackend()
    shared = home / "vm-shared"
    shared.mkdir(exist_ok=True)
    spec = driver.build_launch_spec(
        vm={"name": "fixture", "arch": "x86_64", "quota": {"vcpus": 1, "memory_mib": 256}},
        probe={"arch": "x86_64", "binaries": {}}, disk_path=work / "unused", disk_format="raw",
        shared_dir=shared, subject_home_dir=home, runtime_dir=work, seed_path=None,
        network_plan={"mode": "isolated", "ssh_host_port": 0},
    )
    # 只取生产启动规格的文件系统设备。测试根为内存盘，不启用网络或 SSH。
    args = [arg for i, arg in enumerate(spec.argv) if arg == "-fsdev" or arg.startswith("local,id=fs_")
            or arg.startswith("virtio-9p-pci,") or (arg == "-device" and spec.argv[i + 1].startswith("virtio-9p-pci,"))]
    if kernel.parents[1] != Path("/"):
        args.extend(["-L", kernel.parents[1] / "usr/share/qemu", "-bios", kernel.parents[1] / "usr/share/seabios/bios-256k.bin"])
    boot = subprocess.run([spec.argv[0], "-accel", accel, "-m", "256", "-nodefaults", "-no-reboot",
                           "-display", "none", "-serial", "stdio", "-kernel", kernel, "-initrd", archive,
                           "-append", "console=ttyS0 quiet panic=1", *args], capture_output=True, timeout=90)
    if boot.returncode or b"HOME_ROUNDTRIP_OK" not in boot.stdout:
        raise RuntimeError((boot.stderr + boot.stdout)[:1200].decode(errors="replace"))
    bridge.sync_bidirectional()
    assert bridge.get(names[0])["content_blob"] == b"refreshed"
    os.environ["SHENKO_PLUGIN_DATA"] = str(data / "plugins/github/data")
    github = runpy.run_path(str(PLUGINS / "github/server.py"))
    storage = github["_storage"]({})
    assert storage.scope == "wasm_home" and (storage.directory / "hosts.yml").read_bytes() == b"refreshed"
    print(f"QEMU {accel} 9p roundtrip, SQLite and github storage OK")


if __name__ == "__main__":
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        roundtrip(root if len(sys.argv) == 1 else Path(sys.argv[1]), root, len(sys.argv) == 1)
