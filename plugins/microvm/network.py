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
       (b) Exact `ssh-wasi` connection JSON + `wasi.exec:2` network grant tuple so WASI CLI
           SSH can connect directly to the VM!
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
import subprocess
import time
from pathlib import Path
from typing import Any

from config import NetworkConfig, PluginConfig, detect_managed_home_dir, detect_shenko_data_dir, read_json, write_json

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
        'if mount -t 9p -o trans=virtio,version=9p2000.L,cache=none shenko_home "$VM_HOME" 2>/dev/null || mount -t virtiofs shenko_home "$VM_HOME" 2>/dev/null; then\n'
        '  mkdir -p "$VM_HOME/vm-shared"\n'
        '  if [ -d /shared ] && [ ! -L /shared ]; then rmdir /shared 2>/dev/null || rm -rf /shared; fi\n'
        '  ln -sfn "$VM_HOME/vm-shared" /shared\n'
        '  if ! grep -q "shenko_home $VM_HOME" /etc/fstab 2>/dev/null; then\n'
        '    printf "shenko_home %s 9p trans=virtio,version=9p2000.L,cache=none,nofail 0 0\\n" "$VM_HOME" >> /etc/fstab\n'
        "  fi\n"
        "else\n"
        "  mkdir -p /shared\n"
        "  mount -t 9p -o trans=virtio,version=9p2000.L,cache=none shenko_shared /shared || mount -t virtiofs shenko_shared /shared || true\n"
        "fi\n"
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


def _try_build_nocloud_iso(seed_dir: Path) -> Path | None:
    """Build a NoCloud ISO if mkisofs/genisoimage/xorriso is present, else return None."""
    iso_path = seed_dir / "cidata.iso"
    for tool in ("mkisofs", "genisoimage"):
        exe = shutil.which(tool)
        if exe:
            res = subprocess.run(
                [exe, "-output", str(iso_path), "-volid", "cidata", "-joliet", "-rock",
                 str(seed_dir / "user-data"), str(seed_dir / "meta-data")],
                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
            )
            if res.returncode == 0 and iso_path.is_file():
                return iso_path
    xorriso = shutil.which("xorriso")
    if xorriso:
        res = subprocess.run(
            [xorriso, "-as", "mkisofs", "-output", str(iso_path), "-V", "cidata", "-J", "-R",
             str(seed_dir / "user-data"), str(seed_dir / "meta-data")],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        if res.returncode == 0 and iso_path.is_file():
            return iso_path
    return None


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
        user_data = _build_cloud_init_user_data(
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
        seed_iso = _try_build_nocloud_iso(seed_dir)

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
            "seed_iso_path": str(seed_iso) if seed_iso else None,
            "wasm_key_exported_path": None,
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

    def export_wasm_ssh_key(self, vm_name: str, net_plan: dict[str, Any]) -> dict[str, Any]:
        """Export ONLY this VM's isolated client key into WASM's /home/.ssh/ (excluded from history).

        Never touches host ~/.ssh or other VMs' keys.
        """
        managed_home = detect_managed_home_dir(self.config.data_dir)
        if managed_home is not None:
            target_dir = managed_home / ".ssh" / "microvm"
            guest_key_path = f"/home/.ssh/microvm/{vm_name}_ed25519"
        else:
            target_dir = self.config.data_dir / "wasm-ssh-keys"
            guest_key_path = f"/home/.ssh/microvm/{vm_name}_ed25519"

        target_dir.mkdir(parents=True, exist_ok=True)
        os.chmod(target_dir, 0o700)
        src = Path(net_plan["ssh_private_key_path"])
        dest = target_dir / f"{vm_name}_ed25519"
        shutil.copy2(src, dest)
        os.chmod(dest, 0o600)

        return {
            "host_key_path": str(dest),
            "wasm_guest_key_path": guest_key_path,
            "note": "Only this VM's isolated per-VM Ed25519 key was exported; host secrets remain untouched.",
        }

    def build_ssh_info(self, vm_name: str, net_plan: dict[str, Any], wasm_export: dict[str, Any] | None = None) -> dict[str, Any]:
        """Return complete SSH integration details for vm-ssh, plugins/ssh-hosts, and ssh-wasi."""
        wasm_key = (wasm_export or {}).get("wasm_guest_key_path") or net_plan.get("wasm_key_exported_path")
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
                "private_key": wasm_key or f"/home/.ssh/microvm/{vm_name}_ed25519",
                "host_public_key": net_plan["ssh_host_public_key"],
                "key_exported": bool(wasm_key),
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
        managed_home = detect_managed_home_dir(self.config.data_dir)
        if managed_home is not None:
            exported = managed_home / ".ssh" / "microvm" / f"{vm_name}_ed25519"
            exported.unlink(missing_ok=True)
        self._rebuild_combined_ssh_config()
