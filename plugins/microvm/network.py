"""WASM <-> MicroVM virtual network, isolated per-VM SSH provisioning, and outside-network uplink.

Supports:
1. Outside-network uplink modes (strictly runtime-configured, never hardcoded):
   - ``user_nat``: portable rootless user-mode NAT (QEMU SLIRP / gvproxy / passt / vfkit NAT)
     — works everywhere including Android phones, macOS, and nested Linux VMs without root or PVE!
   - ``host_bridge``: bridges/routes via an owner-configured host LAN uplink link name from
     ``SHENKO_PLUGIN_DATA/config.json`` (validated locally before launch).
   - ``isolated``: no outside internet uplink (local loopback SSH virtual net only).
2. Host-LAN anti-leakage (K6/K9):
   - By default (`block_host_lan=True`), cloud-init installs guest egress nftables/iptables rules
     denying guest traffic to private host-LAN/CGNAT/link-local CIDRs (10.0.0.0/8, 172.16.0.0/12,
     192.168.0.0/16, 100.64.0.0/10, 169.254.0.0/16) except the virtual NAT gateway/DNS, unless
     the owner explicitly lists allowed CIDRs in local runtime config.
3. Isolated per-VM SSH & WASM integration:
   - Generates a fresh Ed25519 client keypair AND a fresh Ed25519 guest host keypair per VM.
   - Pins the guest host public key in `known_hosts` before first boot (StrictHostKeyChecking=yes,
     zero TOFU).
   - Allocates a dedicated loopback port (`127.0.0.1:<port>`, NEVER `0.0.0.0`) forwarding to VM :22.
   - Produces:
       (a) Per-VM OpenSSH `ssh_config` used by `microvm.exec` (`vm-ssh`) and compatible with
           `plugins/ssh-hosts` (`Include` or opt-in sync).
       (b) SSH endpoint metadata. The management key stays in plugin data.
       (c) NoCloud cloud-init seed (`user-data`, `meta-data`, optional raw FAT/ISO seed image)
           that configures the guest user, SSH keys, `/shared` mount, and egress rules.
"""

from __future__ import annotations

import contextlib
import hashlib
import os
import re
import shutil
import socket
import struct
import subprocess
import time
from pathlib import Path
from typing import Any

from config import NetworkConfig, PluginConfig, resolve_subject_home, resolve_shared_dir, detect_shenko_data_dir, read_json, write_json

DEFAULT_VM_USER = "shenko"
DEFAULT_BLOCKED_LAN_CIDRS = (
    "10.0.0.0/8",
    "172.16.0.0/12",
    "192.168.0.0/16",
    "100.64.0.0/10",
    "169.254.0.0/16",
    "fc00::/7",
    "fe80::/10",
)
IFACE_NAME_RE = re.compile(r"^[a-zA-Z0-9._-]{1,32}$")


class NetworkError(Exception):
    """Raised when network uplink validation or SSH provisioning fails."""


def _is_port_free(port: int) -> bool:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        try:
            sock.bind(("127.0.0.1", port))
            return True
        except OSError:
            return False


def allocate_ssh_port(net_cfg: NetworkConfig, used_ports: set[int]) -> int:
    start = max(1024, min(net_cfg.ssh_port_start, 65000))
    end = max(start, min(net_cfg.ssh_port_end, 65500))
    for port in range(start, end + 1):
        if port not in used_ports and _is_port_free(port):
            return port
    raise NetworkError(f"no free loopback SSH port available in range {start}-{end}")


def allocate_mcp_port(net_cfg: NetworkConfig, used_ports: set[int]) -> int:
    start = max(1024, min(net_cfg.mcp_port_start, 65000))
    end = max(start, min(net_cfg.mcp_port_end, 65500))
    for port in range(start, end + 1):
        if port not in used_ports and _is_port_free(port):
            return port
    raise NetworkError(f"no free loopback MCP port available in range {start}-{end}")


def validate_host_bridge(bridge: str | None) -> str:
    if not bridge or not IFACE_NAME_RE.fullmatch(bridge):
        raise NetworkError(
            "network_mode='host_bridge' requires a valid owner-configured host bridge/link name "
            "via runtime config.json (`network.bridge`) or explicit `bridge` parameter"
        )
    sys_net = Path("/sys/class/net") / bridge
    if sys_net.exists():
        return bridge
    ip_bin = shutil.which("ip")
    if ip_bin:
        res = subprocess.run([ip_bin, "link", "show", bridge], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        if res.returncode == 0:
            return bridge
    raise NetworkError(
        f"configured host bridge/interface {bridge!r} does not exist on this host; "
        "use network_mode='user_nat' for portable rootless outside-network access"
    )


def _generate_ed25519_keypair(private_path: Path, comment: str) -> tuple[str, str]:
    """Generate an unencrypted Ed25519 keypair using ssh-keygen (mode 0600 private key)."""
    private_path.parent.mkdir(parents=True, exist_ok=True)
    pub_path = Path(f"{private_path}.pub")
    if private_path.is_file() and pub_path.is_file():
        return str(private_path), pub_path.read_text(encoding="utf-8").strip()

    ssh_keygen = shutil.which("ssh-keygen")
    if not ssh_keygen:
        raise NetworkError("ssh-keygen not found on PATH; required to provision isolated per-VM SSH keys")

    private_path.unlink(missing_ok=True)
    pub_path.unlink(missing_ok=True)
    res = subprocess.run(
        [ssh_keygen, "-q", "-t", "ed25519", "-N", "", "-C", comment, "-f", str(private_path)],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    if res.returncode != 0:
        raise NetworkError(f"ssh-keygen failed: {res.stderr.strip() or res.stdout.strip()}")
    os.chmod(private_path, 0o600)
    os.chmod(pub_path, 0o644)
    return str(private_path), pub_path.read_text(encoding="utf-8").strip()


def _guest_firewall_script(block_host_lan: bool, allow_lan_cidrs: list[str]) -> str:
    if not block_host_lan:
        return "#!/bin/sh\n# Host-LAN blocking disabled by owner runtime config.\nexit 0\n"
    lines = [
        "#!/bin/sh",
        "set -eu",
        "# K6/K9: prevent untrusted guest prompts from reaching private host-LAN subnets.",
        "if command -v nft >/dev/null 2>&1; then",
        "  nft add table inet shenko_egress 2>/dev/null || true",
        "  nft add chain inet shenko_egress output '{ type filter hook output priority 0; policy accept; }' 2>/dev/null || true",
        "  nft flush chain inet shenko_egress output",
        "  nft add rule inet shenko_egress output oifname lo accept",
        "  nft add rule inet shenko_egress output ip daddr 10.0.2.2 accept",
        "  nft add rule inet shenko_egress output ip daddr 10.0.2.3 accept",
    ]
    for cidr in allow_lan_cidrs:
        if re.fullmatch(r"[0-9a-fA-F.:/]+", cidr):
            fam = "ip6" if ":" in cidr else "ip"
            lines.append(f"  nft add rule inet shenko_egress output {fam} daddr {cidr} accept")
    for cidr in DEFAULT_BLOCKED_LAN_CIDRS:
        fam = "ip6" if ":" in cidr else "ip"
        lines.append(f"  nft add rule inet shenko_egress output {fam} daddr {cidr} reject")
    lines.append("fi")
    return "\n".join(lines) + "\n"


def _build_cloud_init_user_data(
    *,
    vm_name: str,
    vm_user: str,
    client_pub_key: str,
    host_priv_key: str,
    host_pub_key: str,
    block_host_lan: bool,
    allow_lan_cidrs: list[str],
    shared_in_home: bool,
) -> str:
    fw_script = _guest_firewall_script(block_host_lan, allow_lan_cidrs)
    indented_priv = "\n".join(f"      {line}" for line in host_priv_key.splitlines())
    indented_fw = "\n".join(f"      {line}" for line in fw_script.splitlines())
    vm_home = f"/home/{vm_user}"
    sshd_dropin = (
        f"# Shenko unified subject home: keep AuthorizedKeysFile outside $HOME so mounting\n"
        f"# shenko_home onto {vm_home} never breaks SSH StrictModes or key auth.\n"
        f"AuthorizedKeysFile /etc/ssh/authorized_keys/%u\n"
        f"SetEnv XDG_CONFIG_HOME={vm_home}/.config GH_CONFIG_DIR={vm_home}/.config/gh SHENKO_HOME={vm_home}\n"
    )
    indented_sshd = "\n".join(f"      {line}" for line in sshd_dropin.splitlines())
    profile_script = (
        "#!/bin/sh\n"
        'export XDG_CONFIG_HOME="$HOME/.config"\n'
        'export GH_CONFIG_DIR="$HOME/.config/gh"\n'
        'export SHENKO_HOME="$HOME"\n'
    )
    indented_profile = "\n".join(f"      {line}" for line in profile_script.splitlines())
    mount_script = (
        "#!/bin/sh\n"
        "set -eu\n"
        f"VM_USER='{vm_user}'\n"
        f"VM_HOME='{vm_home}'\n"
        "mkdir -p /etc/ssh/authorized_keys\n"
        "chown root:root /etc/ssh/authorized_keys /etc/ssh/authorized_keys/$VM_USER\n"
        "chmod 0755 /etc/ssh/authorized_keys\n"
        "chmod 0644 /etc/ssh/authorized_keys/$VM_USER\n"
        "if [ -f /etc/ssh/sshd_config ]; then\n"
        "  if ! grep -q '^AuthorizedKeysFile /etc/ssh/authorized_keys/%u' /etc/ssh/sshd_config 2>/dev/null; then\n"
        "    printf '\\nAuthorizedKeysFile /etc/ssh/authorized_keys/%%u\\n' >> /etc/ssh/sshd_config\n"
        "  fi\n"
        "fi\n"
        "(systemctl reload ssh || systemctl reload sshd || rc-service sshd reload || kill -HUP $(cat /run/sshd.pid /var/run/sshd.pid 2>/dev/null) || true) 2>/dev/null || true\n"
        'mkdir -p "$VM_HOME"\n'
        'mount_share() {\n'
        '  tag=$1 target=$2\n'
        '  if mount -t 9p -o trans=virtio,version=9p2000.L,cache=none "$tag" "$target" 2>/dev/null; then\n'
        '    fs=9p opts=trans=virtio,version=9p2000.L,cache=none\n'
        '  else\n'
        '    mount -t virtiofs "$tag" "$target" || exit 1\n'
        '    fs=virtiofs opts=defaults\n'
        '  fi\n'
        '  sed -i "/^$tag[[:space:]]/d" /etc/fstab\n'
        '  printf "%s %s %s %s 0 0\\n" "$tag" "$target" "$fs" "$opts" >> /etc/fstab\n'
        '}\n'
        'mount_share shenko_home "$VM_HOME"\n'
    )
    if shared_in_home:
        mount_script += (
            'mkdir -p "$VM_HOME/vm-shared"\n'
            'if [ -d /shared ] && [ ! -L /shared ]; then rmdir /shared; fi\n'
            'ln -sfn "$VM_HOME/vm-shared" /shared\n'
        )
    else:
        mount_script += 'mkdir -p /shared\nmount_share shenko_shared /shared\n'
    # The tag exists once the workspace engine is installed, maybe only at a
    # later start: the line stays in fstab and a missing tag stops nothing.
    mount_script += (
        'mkdir -p /mnt/shenko-work\n'
        'opts=trans=virtio,version=9p2000.L,cache=none,msize=262144,nofail\n'
        'sed -i "/^shenko_work[[:space:]]/d" /etc/fstab\n'
        'echo "shenko_work /mnt/shenko-work 9p $opts 0 0" >> /etc/fstab\n'
        'mount /mnt/shenko-work 2>/dev/null || true\n'
        'ln -sfn /mnt/shenko-work/tree /work\n'
    )
    indented_mount = "\n".join(f"      {line}" for line in mount_script.splitlines())
    return (
        "#cloud-config\n"
        f"hostname: {vm_name}\n"
        "ssh_pwauth: false\n"
        "disable_root: true\n"
        "ssh_keys:\n"
        "  ed25519_private: |\n"
        f"{indented_priv}\n"
        f"  ed25519_public: {host_pub_key}\n"
        "users:\n"
        f"  - name: {vm_user}\n"
        f"    homedir: {vm_home}\n"
        f"    uid: {os.getuid() or 1000}\n"
        "    shell: /bin/sh\n"
        "    sudo: ALL=(ALL) NOPASSWD:ALL\n"
        "    lock_passwd: true\n"
        "write_files:\n"
        f"  - path: /etc/ssh/authorized_keys/{vm_user}\n"
        "    owner: root:root\n"
        "    permissions: '0644'\n"
        "    content: |\n"
        f"      {client_pub_key}\n"
        "  - path: /etc/ssh/sshd_config.d/99-shenko-home.conf\n"
        "    owner: root:root\n"
        "    permissions: '0644'\n"
        "    content: |\n"
        f"{indented_sshd}\n"
        "  - path: /etc/profile.d/shenko-home.sh\n"
        "    owner: root:root\n"
        "    permissions: '0644'\n"
        "    content: |\n"
        f"{indented_profile}\n"
        "  - path: /usr/local/sbin/shenko-mount-home.sh\n"
        "    owner: root:root\n"
        "    permissions: '0755'\n"
        "    content: |\n"
        f"{indented_mount}\n"
        "  - path: /usr/local/sbin/shenko-egress-guard.sh\n"
        "    permissions: '0755'\n"
        "    content: |\n"
        f"{indented_fw}\n"
        "runcmd:\n"
        "  - /usr/local/sbin/shenko-mount-home.sh\n"
        "  - /usr/local/sbin/shenko-egress-guard.sh || true\n"
    )


def _build_nocloud_seed(seed_dir: Path) -> Path:
    """生成仅含 user-data 和 meta-data 的 1.44 MiB FAT12 卷，无需挂载或外部制盘工具。"""
    image = bytearray(2880 * 512)
    label = b"CIDATA     "
    # 每簇一个扇区，保留一个引导扇区、两份九扇区 FAT 和 224 项根目录。
    struct.pack_into("<3s8sHBHBHHBHHHIIBBBI11s8s", image, 0,
                     b"\xeb\x3c\x90", b"MSDOS5.0", 512, 1, 1, 2, 224, 2880, 0xf0,
                     9, 18, 2, 0, 0, 0, 0, 0x29, 1, label, b"FAT12   ")
    image[510:512] = b"\x55\xaa"
    fat = bytearray(9 * 512)
    fat[:3] = b"\xf0\xff\xff"
    root = 19 * 512
    struct.pack_into("<11sB", image, root, label, 8)
    cluster = 2
    for name, short in (("user-data", b"USER-D~1   "), ("meta-data", b"META-D~1   ")):
        body = (seed_dir / name).read_bytes()
        count = (len(body) + 511) // 512
        if not count or cluster + count > 2849:
            raise NetworkError("invalid NoCloud seed size")
        # 两个固定文件名分别只需要一项 VFAT 长文件名记录。
        checksum = 0
        for byte in short:
            checksum = (((checksum & 1) << 7) + (checksum >> 1) + byte) & 255
        long = (name + "\0").encode("utf-16le").ljust(26, b"\xff")
        root += 32
        struct.pack_into("<B10sBBB12sH4s", image, root, 0x41, long[:10], 15, 0, checksum,
                         long[10:22], 0, long[22:])
        root += 32
        struct.pack_into("<11sB14xHI", image, root, short, 0x20, cluster, len(body))
        offset = (33 + cluster - 2) * 512
        image[offset:offset + len(body)] = body
        for n in range(cluster, cluster + count):
            following = n + 1 if n + 1 < cluster + count else 0xfff
            index = n * 3 // 2
            value = following << (4 if n % 2 else 0)
            fat[index] |= value & 255
            fat[index + 1] = value >> 8
        cluster += count
    image[512:19 * 512] = fat * 2
    path = seed_dir / "cidata.img"
    with path.open("wb") as stream:
        os.fchmod(stream.fileno(), 0o600)
        stream.write(image)
    return path


class VirtualNetworkManager:
    """Provisions per-VM virtual networks, SSH keys, pinned known_hosts, and WASM descriptors."""

    def __init__(self, config: PluginConfig):
        self.config = config
        self.ssh_root = config.data_dir / "ssh"
        self.ssh_root.mkdir(parents=True, exist_ok=True)
        with contextlib.suppress(OSError):
            os.chmod(self.ssh_root, 0o700)

    def provision_vm_network(
        self,
        *,
        vm_name: str,
        network_mode: str,
        bridge: str | None,
        used_ports: set[int],
        vm_user: str = DEFAULT_VM_USER,
        existing_port: int | None = None,
    ) -> dict[str, Any]:
        if network_mode not in ("user_nat", "host_bridge", "isolated"):
            raise NetworkError(
                f"unsupported network_mode {network_mode!r}: choose 'user_nat', 'host_bridge', or 'isolated'"
            )

        resolved_bridge: str | None = None
        if network_mode == "host_bridge":
            resolved_bridge = validate_host_bridge(bridge or self.config.network.host_bridge)

        ssh_port = existing_port if existing_port is not None else allocate_ssh_port(self.config.network, used_ports)
        mcp_port = allocate_mcp_port(self.config.network, used_ports | {ssh_port})
        vm_ssh_dir = self.ssh_root / vm_name
        vm_ssh_dir.mkdir(parents=True, exist_ok=True)
        os.chmod(vm_ssh_dir, 0o700)

        client_key_path, client_pub = _generate_ed25519_keypair(
            vm_ssh_dir / "id_ed25519", comment=f"shenko-microvm-client-{vm_name}"
        )
        host_key_path, host_pub = _generate_ed25519_keypair(
            vm_ssh_dir / "ssh_host_ed25519_key", comment=f"shenko-microvm-host-{vm_name}"
        )

        # Pin the exact VM host public key in known_hosts (StrictHostKeyChecking=yes, zero TOFU).
        known_hosts = vm_ssh_dir / "known_hosts"
        known_hosts.write_text(f"[127.0.0.1]:{ssh_port} {host_pub}\n", encoding="utf-8")
        os.chmod(known_hosts, 0o644)

        # Write isolated per-VM OpenSSH config.
        ssh_config_path = vm_ssh_dir / "ssh_config"
        ssh_config_text = (
            f"# Shenko MicroVM isolated SSH endpoint for {vm_name}\n"
            f"Host {vm_name}\n"
            f"  HostName 127.0.0.1\n"
            f"  Port {ssh_port}\n"
            f"  User {vm_user}\n"
            f"  IdentityFile {client_key_path}\n"
            f"  IdentitiesOnly yes\n"
            f"  UserKnownHostsFile {known_hosts}\n"
            f"  StrictHostKeyChecking yes\n"
            f"  BatchMode yes\n"
            f"  ForwardAgent no\n"
            f"  ForwardX11 no\n"
            f"  ClearAllForwardings yes\n"
        )
        ssh_config_path.write_text(ssh_config_text, encoding="utf-8")
        os.chmod(ssh_config_path, 0o600)

        # Build cloud-init NoCloud seed files.
        seed_dir = vm_ssh_dir / "seed"
        seed_dir.mkdir(parents=True, exist_ok=True)
        host_priv_text = Path(host_key_path).read_text(encoding="utf-8")
        home = Path(resolve_subject_home(self.config, vm_user)["host_path"])
        shared = Path(resolve_shared_dir(self.config)["host_path"])
        user_data = _build_cloud_init_user_data(
            shared_in_home=shared == home / "vm-shared",
            vm_name=vm_name,
            vm_user=vm_user,
            client_pub_key=client_pub,
            host_priv_key=host_priv_text,
            host_pub_key=host_pub,
            block_host_lan=self.config.network.block_host_lan,
            allow_lan_cidrs=self.config.network.allow_lan_cidrs,
        )
        (seed_dir / "user-data").write_text(user_data, encoding="utf-8")
        (seed_dir / "meta-data").write_text(
            f"instance-id: shenko-vm-{vm_name}\nlocal-hostname: {vm_name}\n",
            encoding="utf-8",
        )
        os.chmod(seed_dir / "user-data", 0o600)
        seed_iso = _build_nocloud_seed(seed_dir)

        client_fp = "sha256:" + hashlib.sha256(client_pub.encode()).hexdigest()[:16]
        host_fp = "sha256:" + hashlib.sha256(host_pub.encode()).hexdigest()[:16]

        plan = {
            "mode": network_mode,
            "bridge": resolved_bridge,
            "outside_network": network_mode in ("user_nat", "host_bridge"),
            "rootless_portable": network_mode in ("user_nat", "isolated"),
            "block_host_lan": self.config.network.block_host_lan,
            "host_lan_enforcement": (
                "guest_firewall_best_effort" if self.config.network.block_host_lan else "disabled"
            ),
            "host_lan_note": (
                "Best-effort guest-side nftables egress guard; a privileged root process inside the guest "
                "can flush guest rules unless host-side firewall enforcement is also configured."
                if self.config.network.block_host_lan
                else "Host-LAN egress guard disabled by owner runtime config."
            ),
            "allow_lan_cidrs": list(self.config.network.allow_lan_cidrs),
            "ssh_host": "127.0.0.1",
            "ssh_host_port": ssh_port,
            "ssh_guest_port": 22,
            "mcp_host": "127.0.0.1",
            "mcp_host_port": mcp_port,
            "mcp_guest_port": 8765,
            "forwarded_ports": [
                {
                    "host": "127.0.0.1",
                    "host_port": mcp_port,
                    "guest_port": 8765,
                    "purpose": "mcp_http",
                }
            ],
            "ssh_user": vm_user,
            "ssh_config_path": str(ssh_config_path),
            "ssh_private_key_path": client_key_path,
            "ssh_public_key": client_pub,
            "ssh_client_fingerprint": client_fp,
            "ssh_host_public_key": host_pub,
            "ssh_host_fingerprint": host_fp,
            "known_hosts_path": str(known_hosts),
            "seed_dir": str(seed_dir),
            "seed_iso_path": str(seed_iso),
        }
        write_json(vm_ssh_dir / "endpoint.json", plan, mode=0o600)
        self._rebuild_combined_ssh_config()
        return plan

    def _rebuild_combined_ssh_config(self) -> Path:
        """Write SHENKO_PLUGIN_DATA/ssh/ssh_config combining all managed MicroVMs."""
        blocks = ["# Auto-generated by Shenko microvm plugin (isolated per-VM SSH endpoints).\n"]
        for child in sorted(self.ssh_root.iterdir()):
            cfg = child / "ssh_config"
            if child.is_dir() and cfg.is_file():
                blocks.append(cfg.read_text(encoding="utf-8"))
        combined = self.ssh_root / "ssh_config"
        combined.write_text("\n".join(blocks), encoding="utf-8")
        os.chmod(combined, 0o600)
        return combined

    def build_ssh_info(self, vm_name: str, net_plan: dict[str, Any]) -> dict[str, Any]:
        """Return complete SSH integration details for vm-ssh, plugins/ssh-hosts, and ssh-wasi."""
        ssh_hosts_dir = None
        shenko_root = detect_shenko_data_dir(self.config.data_dir)
        if shenko_root is not None:
            ssh_hosts_dir = str(shenko_root / "plugins" / "ssh-hosts" / "data" / "ssh_config")

        return {
            "vm": vm_name,
            "endpoint": f"{net_plan['ssh_user']}@{net_plan['ssh_host']}:{net_plan['ssh_host_port']}",
            "vm_ssh_command": f"vm-ssh {vm_name} '<command>'",
            "openssh_config": net_plan["ssh_config_path"],
            "combined_openssh_config": str(self.ssh_root / "ssh_config"),
            "ssh_hosts_include_line": f"Include {self.ssh_root / 'ssh_config'}",
            "ssh_hosts_config_path": ssh_hosts_dir,
            "host_key_pinned": True,
            "host_public_key": net_plan["ssh_host_public_key"],
            "client_fingerprint": net_plan["ssh_client_fingerprint"],
            "host_fingerprint": net_plan["ssh_host_fingerprint"],
            "ssh_wasi_connection": {
                "host": net_plan["ssh_host"],
                "port": net_plan["ssh_host_port"],
                "user": net_plan["ssh_user"],
                "private_key": None,
                "host_public_key": net_plan["ssh_host_public_key"],
                "key_exported": False,
            },
            "wasi_exec_network_grant": {
                "host": net_plan["ssh_host"],
                "port": net_plan["ssh_host_port"],
                "resolve": False,
                "operations": [{"operation": "connect"}],
            },
        }

    def destroy_vm_network(self, vm_name: str) -> None:
        vm_ssh_dir = self.ssh_root / vm_name
        if vm_ssh_dir.exists():
            shutil.rmtree(vm_ssh_dir, ignore_errors=True)
        self._rebuild_combined_ssh_config()
