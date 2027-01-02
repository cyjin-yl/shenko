"""Virtual machines for the subject, run by Hybridbox. MCP on stdio, plus a page.

Shenko keeps no hypervisor code. This file turns the plugin's tools into `hbx`
calls (hbx.py), keeps interactive sessions (terminal.py), and writes `mounts.json`:
the names, SSH configurations and forwarded ports that Shenko's own MCP mounts
read (crates/shenko-compat/src/dynamic_mcp.rs).
"""

from __future__ import annotations

import base64
import hashlib
import hmac
import io
import json
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tarfile
import threading
import time
import uuid
from collections import Counter, deque
from collections.abc import Iterable
from pathlib import Path, PurePosixPath
from typing import Any, NamedTuple
from urllib.parse import urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))
from hbx import Hbx, HbxError
from terminal import KEYS, Terminals

# plugin.json gives microvm_manage 300 s. What follows a start or a creation
# shares what is left, and never costs its result.
MANAGE_SECONDS = 280
READY_SECONDS = 200
AFTER_SECONDS = 70
SHOWN_CHARS = 60_000
COPY_BYTES = 256 << 20
WORKSPACE = "/workspace"
ISOLATION = (
    "A VM has its own files. Your home, SSH keys, gh and mail logins are not in it. Use them outside and copy_in only "
    "the result, such as a cloned folder. A login you create or copy there can be read by everything that runs in the "
    f"VM, and a snapshot keeps it when it is below {WORKSPACE}."
)
SHARED = "/home/vm-shared"
SAFE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._-]{0,95}")


def clipped(raw: str) -> str:
    """base64 output of a command as text, without its middle when it is long."""
    text = base64.b64decode(raw or "").decode(errors="replace")
    left_out = len(text) - SHOWN_CHARS
    if left_out <= 0:
        return text
    half = SHOWN_CHARS // 2
    return f"{text[:half]}\n[{left_out} characters left out]\n{text[-half:]}"


class Forward(NamedTuple):
    process: subprocess.Popen
    vm: str
    box: str
    guest_port: int
    host_port: int

    def end(self) -> None:
        self.process.terminate()
        try:
            self.process.wait(5)
        except subprocess.TimeoutExpired:
            self.process.kill()


class Capped(io.BytesIO):
    """A buffer that refuses to grow past what may be copied."""

    def write(self, data: Any) -> int:
        if self.tell() + len(data) > COPY_BYTES:
            raise too_large()
        return super().write(data)


def _split_ssh_directive(line: str) -> tuple[str, str] | None:
    stripped = line.strip()
    if not stripped or stripped.startswith("#"):
        return None
    match = re.match(r"^([A-Za-z][A-Za-z0-9]*)(?:\s*=\s*|\s+)(.+)$", stripped)
    if not match:
        return None
    return match.group(1).lower(), match.group(2).strip()


def _unquote_ssh_tokens(raw: str) -> list[str]:
    try:
        return shlex.split(raw)
    except ValueError:
        return [token.strip("\"'") for token in raw.split() if token.strip("\"'")]


def _parse_ssh_config(text: str) -> dict[str, Any]:
    parsed: dict[str, Any] = {
        "hosts": [],
        "hostname": None,
        "port": None,
        "host_key_alias": None,
        "user_known_hosts_files": [],
    }
    for line in text.splitlines():
        item = _split_ssh_directive(line)
        if not item:
            continue
        key, value = item
        tokens = _unquote_ssh_tokens(value)
        if not tokens:
            continue
        if key == "host":
            parsed["hosts"].extend(tokens)
        elif key == "hostname" and parsed["hostname"] is None:
            parsed["hostname"] = tokens[0]
        elif key == "port" and parsed["port"] is None:
            parsed["port"] = tokens[0]
        elif key == "hostkeyalias" and parsed["host_key_alias"] is None:
            parsed["host_key_alias"] = tokens[0]
        elif key == "userknownhostsfile":
            parsed["user_known_hosts_files"].extend(tokens)
    return parsed


def _is_literal_host_token(token: str) -> bool:
    return bool(token) and not any(ch in token for ch in "*?!")


def _ssh_targets_from_config(text: str, extra: Iterable[str] = ()) -> set[str]:
    parsed = _parse_ssh_config(text)
    targets: set[str] = {tok for tok in extra if _is_literal_host_token(tok)}
    for host in parsed["hosts"]:
        if _is_literal_host_token(host):
            targets.add(host)
    port = parsed["port"]
    port_num = port if port and port.isdigit() else None
    alias = parsed["host_key_alias"]
    if alias and _is_literal_host_token(alias):
        targets.add(alias)
        if port_num and port_num != "22":
            targets.add(f"[{alias}]:{port_num}")
    hostname = parsed["hostname"]
    if hostname and _is_literal_host_token(hostname):
        bare = hostname[1:-1] if hostname.startswith("[") and hostname.endswith("]") else hostname
        if port_num and port_num != "22":
            targets.add(f"[{bare}]:{port_num}")
        else:
            targets.add(bare)
            targets.add(f"[{bare}]:22")
    return targets


def _known_host_token_matches(token: str, targets: set[str], lower_targets: set[str]) -> bool:
    if not token:
        return False
    if token.startswith("|1|"):
        parts = token.split("|")
        if len(parts) != 4:
            return False
        try:
            salt = base64.b64decode(parts[2], validate=True)
            expected = base64.b64decode(parts[3], validate=True)
        except (ValueError, TypeError):
            return False
        for candidate in targets | lower_targets:
            digest = hmac.new(salt, candidate.encode("utf-8"), hashlib.sha1).digest()
            if hmac.compare_digest(digest, expected):
                return True
        return False
    return token.lower() in lower_targets


def _split_known_hosts_line(line: str) -> tuple[str, str, str] | None:
    stripped = line.strip()
    if not stripped or stripped.startswith("#"):
        return None
    if stripped.startswith("@cert-authority"):
        return None
    if stripped.startswith("@revoked"):
        parts = stripped.split(None, 2)
        if len(parts) < 3:
            return None
        return parts[0], parts[1], parts[2]
    parts = stripped.split(None, 1)
    if len(parts) < 2:
        return None
    return "", parts[0], parts[1]


def _known_host_line_matches(line: str, targets: set[str]) -> bool:
    split = _split_known_hosts_line(line)
    if split is None:
        return False
    _, host_field, _ = split
    lower_targets = {target.lower() for target in targets}
    return any(_known_host_token_matches(tok, targets, lower_targets) for tok in host_field.split(","))


def _known_host_line_pins_target(line: str, targets: set[str]) -> bool:
    split = _split_known_hosts_line(line)
    if split is None:
        return False
    marker, host_field, rest = split
    if marker == "@revoked":
        return False
    if len(rest.split()) < 2:
        return False
    lower_targets = {target.lower() for target in targets}
    return any(_known_host_token_matches(tok, targets, lower_targets) for tok in host_field.split(","))


def _known_hosts_has_key_for_targets(path: Path, targets: set[str]) -> bool:
    if not targets or not path.is_file() or path.is_symlink():
        return False
    try:
        lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
    except OSError:
        return False
    return any(_known_host_line_pins_target(line, targets) for line in lines)


def _filter_known_hosts_line(line: str, targets: set[str], lower_targets: set[str]) -> tuple[str | None, bool]:
    split = _split_known_hosts_line(line)
    if split is None:
        return line, False
    marker, host_field, rest = split
    tokens = host_field.split(",")
    kept = [tok for tok in tokens if not _known_host_token_matches(tok, targets, lower_targets)]
    if len(kept) == len(tokens):
        return line, False
    if not kept:
        return None, True
    rebuilt = f"{marker} {','.join(kept)} {rest}" if marker else f"{','.join(kept)} {rest}"
    ending = "\n" if line.endswith("\n") else ""
    return rebuilt + ending, True


def _write_private_file_atomic(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
    part = path.with_name(f".{path.name}.{uuid.uuid4().hex}.part")
    fd = os.open(part, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as handle:
            handle.write(text)
        os.chmod(part, 0o600)
        part.replace(path)
    except BaseException:
        part.unlink(missing_ok=True)
        raise


def _harden_ssh_config(out: str, name: str, home: Path, kh_path: Path) -> str:
    out, found = re.subn(
        r"(?m)^(\s*ProxyCommand) ", lambda line: f'{line[1]} env HOME="{home}" HBX_NO_UPDATE_CHECK=1 ', out
    )
    if found != 1:
        raise HbxError("hbx wrote an SSH configuration of a form this plugin does not know")
    out = re.sub(r"\AHost .*", lambda _line: f"Host {name}", out)
    out, strict_found = re.subn(
        r"(?mi)^(\s*StrictHostKeyChecking)(?:=|\s+).*$", lambda line: f"{line[1]} yes", out
    )
    out, kh_found = re.subn(
        r"(?mi)^(\s*UserKnownHostsFile)(?:=|\s+).*$", lambda line: f'{line[1]} "{kh_path}"', out
    )
    inserted: list[str] = []
    if not strict_found:
        inserted.append("    StrictHostKeyChecking yes")
    if not kh_found:
        inserted.append(f'    UserKnownHostsFile "{kh_path}"')
    if inserted:
        first_nl = out.find("\n")
        extra = "\n".join(inserted)
        if first_nl == -1:
            out = f"{out}\n{extra}\n"
        else:
            out = f"{out[: first_nl + 1]}{extra}\n{out[first_nl + 1 :]}"
    return out


def too_large() -> HbxError:
    return HbxError(f"more than {COPY_BYTES >> 20} MiB; copy a smaller part")


class Machines:
    def __init__(self, data: Path):
        self.data = data
        self.hbx = Hbx(data)
        self.terminals = Terminals(self.hbx)
        self.forwards: list[Forward] = []
        self.recent: deque[tuple[float, str, str, str]] = deque(maxlen=30)
        self.lock = threading.RLock()
        self.ssh_lock = threading.RLock()
        # The VMs last seen, by name, and the control plane they are on. No
        # forward outlives the program that opened it.
        try:
            known = json.loads((data / "mounts.json").read_text(encoding="utf-8"))
        except (OSError, ValueError):
            known = {}
        self.plane: str | None = known.get("plane")
        self.boxes: dict[str, str] = {name: one["id"] for name, one in known.get("vms", {}).items()}
        self.publish()

    def follow_settings(self) -> None:
        """Another control plane has other VMs: let go of everything that leads
        to those of the one before."""
        plane = self.hbx.plane()
        with self.lock:
            if plane == self.plane:
                return
            self.plane, self.boxes = plane, {}
            closing, self.forwards = self.forwards, []
            self.publish()
        for one in closing:
            one.end()
        for session in list(self.terminals.sessions.values()):
            session.process.kill()

    def publish(self) -> None:
        """Write what Shenko's MCP mounts need to reach each VM."""
        with self.lock:
            records = {}
            for name, box in self.boxes.items():
                network: dict[str, Any] = {
                    "forwarded_ports": [{"host": "127.0.0.1", **one} for one in self.open_forwards(box)]
                }
                config = self.ssh_path(name, box)
                if config.is_file():
                    network["ssh_config_path"] = str(config)
                records[name] = {"id": box, "network": network}
            part = self.data / "mounts.json.part"
            part.write_text(json.dumps({"plane": self.plane, "vms": records}, indent=1), encoding="utf-8")
            part.replace(self.data / "mounts.json")

    def ssh_path(self, name: str, box: str) -> Path:
        """One VM's SSH configuration. A new VM of the same name has another."""
        return self.data / "ssh" / name / f"{self.plane}-{box}" / "ssh_config"

    # What Hybridbox says now.

    def catalog(self) -> dict[str, Any]:
        plane = self.plane
        found = self.hbx.ask("catalog")
        boxes = found.get("sandboxes") or []
        count = Counter(box["name"] for box in boxes)
        with self.lock:
            if plane == self.plane:
                # A name that two VMs share leads to neither.
                self.boxes = {
                    box["name"]: box["id"] for box in boxes
                    if count[box["name"]] == 1 and SAFE.fullmatch(box["name"]) and SAFE.fullmatch(box["id"])
                }
                self.publish()
        return found

    def box(self, name: str) -> str:
        """The id of the VM that has this name now."""
        self.catalog()
        if box := self.boxes.get(name):
            return box
        raise HbxError(f"there is no single VM {name!r}", "not_found")

    def status(self, name: str | None = None) -> dict[str, Any]:
        settings = self.hbx.settings()
        answer: dict[str, Any] = {
            "control_url": settings.get("control_url"),
            "client_installed": self.hbx.program().is_file(),
            "signed_in": False,
            "vms": [],
        }
        try:
            if not answer["client_installed"] or not self.hbx.client.is_file():
                self.hbx.control()
                raise HbxError("nobody is signed in yet: use the action login", "sign_in")
            found = self.catalog()
        except HbxError as exc:
            return {**answer, "reason": str(exc), "code": exc.code}
        vms = [self.describe(box) for box in found.get("sandboxes") or []]
        if name and not (vms := [vm for vm in vms if vm["name"] == name]):
            raise HbxError(f"there is no VM {name!r}", "not_found")
        nodes = [
            {
                "id": node["id"],
                "name": node.get("name"),
                "last_seen": node.get("last_seen"),
                "capabilities": node.get("capabilities"),
            }
            for node in found.get("nodes") or []
            if not node.get("revoked")
        ]
        return {**answer, "signed_in": True, "isolation": ISOLATION, "nodes": nodes, "vms": vms, "sessions": self.terminals.list(name)}

    def describe(self, box: dict[str, Any]) -> dict[str, Any]:
        network, resources = box.get("network_policy") or {}, box.get("resources") or {}
        return {
            "name": box["name"],
            "id": box["id"],
            "state": box.get("observed"),
            "wanted": box.get("desired"),
            "ready": box.get("readiness"),
            "reason": box.get("reason", ""),
            "node": box.get("node_id"),
            "environment": (box.get("environment") or {}).get("id"),
            "vcpus": resources.get("vcpu"),
            "memory_mib": resources.get("memory_mib"),
            "disk_gib": resources.get("disk_gib"),
            "network": network.get("egress_mode") or "offline",
            "from_snapshot": box.get("from_snapshot_id"),
            "listening": box.get("listening_ports") or [],
            "forwards": self.open_forwards(box["id"]),
        }

    # Lifecycle.

    def manage(self, asked: dict[str, Any]) -> dict[str, Any]:
        action, name = asked["action"], asked.get("name", "")
        if action not in ("login", "snapshots", "snapshot_delete") and not name:
            raise HbxError(f"{action} needs the name of a VM")
        self.hbx.answer_within(MANAGE_SECONDS)
        try:
            answer = getattr(self, f"do_{action}")(name, asked)
        except HbxError as exc:
            self.recent.append((time.time(), name, action, exc.code))
            raise
        self.recent.append((time.time(), name, action, "ok"))
        if action not in ("login", "snapshots"):
            # It is done; a list that can't be read now doesn't change that.
            try:
                now = self.status()
                answer = {**answer, "vms": now["vms"], **({"vms_note": now["reason"]} if "reason" in now else {})}
            except Exception as exc:
                answer = {**answer, "vms_note": f"not listed: {exc}"[:300]}
        return answer

    def do_login(self, _name: str, _asked: dict[str, Any]) -> dict[str, Any]:
        return {
            "open": self.hbx.login(),
            "note": "Open this address in a browser on this machine within 3 minutes. "
            "It comes back to a port here, so another machine's browser cannot finish it. Then check microvm.status.",
        }

    def lifecycle(self, verb: str, name: str, *more: str) -> dict[str, Any]:
        self.hbx.install()
        ready = int(min(READY_SECONDS, self.hbx.left(MANAGE_SECONDS) - AFTER_SECONDS))
        if ready < 30:
            raise HbxError(f"no time was left to {verb}; nothing was asked for, so do it again", "try_later")
        return {
            "operation": self.hbx.ask(
                verb, name, *more, "--idempotency-key", f"shenko-{uuid.uuid4()}",
                "--ready-timeout", f"{ready}s", timeout=ready + 20,
            )
        }

    def do_create(self, name: str, asked: dict[str, Any]) -> dict[str, Any]:
        settings = self.hbx.control()
        flags = []
        for field, flag in (
            ("vcpus", "--cpu"), ("memory_mib", "--memory"), ("disk_gib", "--disk"), ("snapshot_id", "--from-snapshot"),
        ):
            if asked.get(field):
                flags += [flag, str(asked[field])]
        for field, flag in (("node", "--node"), ("environment", "--env-id")):
            if value := asked.get(field) or settings.get(field):
                flags += [flag, value]
        egress = asked.get("egress") or settings.get("egress") or "offline"
        flags += ["--egress", egress]
        if egress == "creator":
            flags += ["--egress-node", "auto"]
        answer = self.lifecycle("create", name, *flags)
        return {**answer, "ssh": self.try_ssh(name), "isolation": ISOLATION}

    def do_start(self, name: str, _asked: dict[str, Any]) -> dict[str, Any]:
        answer = self.lifecycle("start", name)
        return {**answer, "ssh": self.try_ssh(name)}

    def do_stop(self, name: str, asked: dict[str, Any]) -> dict[str, Any]:
        box = self.box(name)
        answer = self.lifecycle("force-stop" if asked.get("force") else "stop", box)
        self.close_forwards(lambda one: one.box == box)
        return answer

    def do_resize(self, name: str, asked: dict[str, Any]) -> dict[str, Any]:
        if not (asked.get("vcpus") and asked.get("memory_mib")):
            raise HbxError("resize needs both vcpus and memory_mib")
        return self.lifecycle("resize", name, "--cpu", str(asked["vcpus"]), "--memory", str(asked["memory_mib"]))

    def do_delete(self, name: str, _asked: dict[str, Any]) -> dict[str, Any]:
        box = self.box(name)
        answer = self.lifecycle("delete", box, "--yes")
        warnings: list[str] = []
        with self.ssh_lock:
            try:
                self.clear_vm_known_hosts(name, box)
            except OSError as exc:
                warnings.append(f"known_hosts cleanup failed: {exc}")
            try:
                cfg = self.ssh_path(name, box)
                cfg.unlink(missing_ok=True)
                if cfg.parent.is_dir() and not cfg.parent.is_symlink():
                    try:
                        cfg.parent.rmdir()
                    except OSError:
                        pass
            except OSError as exc:
                warnings.append(f"ssh_config cleanup failed: {exc}")
        try:
            self.publish()
        except OSError as exc:
            warnings.append(f"mounts publish failed: {exc}")
        self.close_forwards(lambda one: one.box == box)
        if warnings:
            answer = {**answer, "cleanup_note": "; ".join(warnings)}
        return answer

    def do_snapshot(self, name: str, asked: dict[str, Any]) -> dict[str, Any]:
        label = ["--name", asked["label"]] if asked.get("label") else []
        return self.hbx.ask(
            "snapshot", "create", name, *label, "--idempotency-key", f"shenko-{uuid.uuid4()}", "--wait",
            timeout=READY_SECONDS + 30,
        )

    def do_snapshots(self, name: str, _asked: dict[str, Any]) -> dict[str, Any]:
        found = self.hbx.ask("snapshot", "list", *(["--sandbox", name] if name else []))
        shown = ("snapshot_id", "name", "source_sandbox_id", "state", "reason", "logical_bytes", "stored_bytes", "created_at")
        return {"snapshots": [{key: one.get(key) for key in shown} for one in found or []]}

    def do_snapshot_delete(self, _name: str, asked: dict[str, Any]) -> dict[str, Any]:
        if not asked.get("snapshot_id"):
            raise HbxError("snapshot_delete needs snapshot_id")
        return {"deleted": self.hbx.ask("snapshot", "delete", asked["snapshot_id"], "--yes")}

    # Ports.

    def open_forwards(self, box: str) -> list[dict[str, int]]:
        return [
            {"guest_port": one.guest_port, "host_port": one.host_port}
            for one in self.forwards if one.box == box and one.process.poll() is None
        ]

    def close_forwards(self, which: Any) -> None:
        """Take the ports back first: nobody may be sent to one that is closing."""
        with self.lock:
            closing = [one for one in self.forwards if which(one)]
            if not closing:
                return
            self.forwards = [one for one in self.forwards if one not in closing]
            self.publish()
        for one in closing:
            one.end()

    def forwarded(self, box: str, asked: dict[str, Any]) -> dict[str, int] | None:
        for one in self.open_forwards(box):
            if one["guest_port"] == asked["port"]:
                if asked.get("host_port") in (None, 0, one["host_port"]):
                    return one
                raise HbxError(
                    f"port {asked['port']} is already forwarded to {one['host_port']} here; unforward it first", "conflict"
                )
        return None

    def do_forward(self, name: str, asked: dict[str, Any]) -> dict[str, Any]:
        port = asked.get("port")
        if not port:
            raise HbxError("forward needs the port inside the VM")
        box, plane = self.box(name), self.plane
        if there := self.forwarded(box, asked):
            return there
        process = self.hbx.start("port-forward", box, f"{asked.get('host_port', 0)}:{port}")
        timer = threading.Timer(self.hbx.left(60), process.kill)
        timer.start()
        try:
            # The answer is one JSON object; the program then stays to forward.
            said, bound = b"", None
            for line in process.stdout:
                said += line
                if bound := whole_object(said):
                    break
            if not bound:
                raise self.hbx.refusal(process.wait(), "", process.stderr.read().decode(errors="replace"))
            new = Forward(process, name, box, port, urlsplit(f"//{bound['forwards'][0]['listen']}").port)
            with self.lock:
                if plane != self.plane:
                    raise HbxError("the control plane was changed meanwhile", "conflict")
                if there := self.forwarded(box, asked):
                    process.kill()
                    return there
                self.forwards.append(new)
                self.publish()
        except BaseException:
            process.kill()
            raise
        finally:
            timer.cancel()
        for pipe in (process.stdout, process.stderr):
            threading.Thread(target=pipe.read, daemon=True).start()
        threading.Thread(target=self.watch_forward, args=(new,), daemon=True).start()
        return {"guest_port": port, "host_port": new.host_port}

    def watch_forward(self, one: Forward) -> None:
        one.process.wait()
        self.close_forwards(lambda other: other is one)

    def do_unforward(self, name: str, asked: dict[str, Any]) -> dict[str, Any]:
        self.close_forwards(lambda one: one.vm == name and asked.get("port") in (None, one.guest_port))
        return {}

    # SSH, for Shenko's MCP mounts and for copying files.

    def try_ssh(self, name: str) -> str:
        try:
            return str(self.ssh_config(name))
        except Exception as exc:
            return f"not set up: {exc}. The VM itself is not affected; the action ssh tries again."

    def do_ssh(self, name: str, _asked: dict[str, Any]) -> dict[str, Any]:
        return {"ssh_config": str(self.ssh_config(name))}

    def _confined_known_hosts(self, raw: str | Path, home: Path) -> Path | None:
        """Resolve a plugin-private known_hosts path strictly inside self.data."""
        if isinstance(raw, Path):
            candidate = raw
        else:
            text = raw.strip()
            if not text or text.lower() in ("none", "/dev/null") or any(ch in text for ch in "\r\n\0"):
                return None
            if text.startswith("~/"):
                candidate = home / text[2:]
            else:
                candidate = Path(text)
                if not candidate.is_absolute():
                    candidate = home / candidate
        root = self.data.resolve()
        if candidate.is_symlink():
            return None
        try:
            resolved = candidate.resolve()
        except OSError:
            return None
        if root not in resolved.parents:
            return None
        # Refuse any symlink component between self.data and the target file.
        rel = resolved.relative_to(root)
        walk = root
        for part in rel.parts:
            walk = walk / part
            if walk.is_symlink():
                return None
        return resolved

    def _default_known_hosts_files(self, home: Path, name: str | None = None) -> list[Path]:
        candidates: list[Path] = [
            home / ".ssh" / "known_hosts",
            home / ".ssh" / "hbx" / "known_hosts",
            self.data / "ssh" / "known_hosts",
        ]
        if name:
            vm_root = self.data / "ssh" / name
            if vm_root.is_dir() and not vm_root.is_symlink():
                prefix = f"{self.plane}-" if self.plane else ""
                for child in vm_root.iterdir():
                    if child.is_dir() and not child.is_symlink() and (not prefix or child.name.startswith(prefix)):
                        candidates.append(child / "known_hosts")
        files: list[Path] = []
        seen: set[Path] = set()
        for candidate in candidates:
            confined = self._confined_known_hosts(candidate, home)
            if confined and confined not in seen:
                seen.add(confined)
                files.append(confined)
        return files

    def _vm_ssh_configs(self, name: str, box: str | None = None) -> list[Path]:
        configs: list[Path] = []
        seen: set[Path] = set()
        if box:
            current = self.ssh_path(name, box)
            if current.is_file() and not current.is_symlink():
                seen.add(current)
                configs.append(current)
        vm_root = self.data / "ssh" / name
        if vm_root.is_dir() and not vm_root.is_symlink():
            prefix = f"{self.plane}-" if self.plane else ""
            for child in vm_root.iterdir():
                if child.is_dir() and not child.is_symlink() and (not prefix or child.name.startswith(prefix)):
                    cfg = child / "ssh_config"
                    if cfg.is_file() and not cfg.is_symlink() and cfg not in seen:
                        seen.add(cfg)
                        configs.append(cfg)
        return configs

    def _prune_known_hosts(self, path: Path, targets: set[str], home: Path) -> bool:
        confined = self._confined_known_hosts(path, home)
        if not confined or not targets or not confined.is_file():
            return False
        lines = confined.read_text(encoding="utf-8", errors="replace").splitlines(keepends=True)
        lower_targets = {target.lower() for target in targets}
        kept: list[str] = []
        changed = False
        for line in lines:
            updated, line_changed = _filter_known_hosts_line(line, targets, lower_targets)
            if line_changed:
                changed = True
            if updated is not None:
                kept.append(updated)
        if not changed:
            return False
        _write_private_file_atomic(confined, "".join(kept))
        return True

    def _other_active_vm_targets(self, exclude_name: str, exclude_box: str | None = None) -> set[str]:
        """Targets currently claimed by other active VMs; never prune these."""
        with self.lock:
            others = [
                (other_name, other_box)
                for other_name, other_box in self.boxes.items()
                if other_name != exclude_name and other_box != exclude_box
            ]
        protected: set[str] = set()
        for other_name, other_box in others:
            for tok in (other_name, other_box, f"hbx-{other_box}"):
                if _is_literal_host_token(tok):
                    protected.add(tok)
            cfg = self.ssh_path(other_name, other_box)
            if cfg.is_file() and not cfg.is_symlink():
                try:
                    protected.update(_ssh_targets_from_config(cfg.read_text(encoding="utf-8", errors="replace")))
                except OSError:
                    continue
        return protected

    def _subtract_protected(self, targets: set[str], protected: set[str]) -> set[str]:
        if not protected:
            return set(targets)
        protected_lower = {tok.lower() for tok in protected}
        return {tok for tok in targets if tok.lower() not in protected_lower}

    def clear_vm_known_hosts(self, name: str, box: str | None = None) -> None:
        """Remove stale known_hosts entries for this VM only, strictly inside self.data."""
        home = self.hbx.home
        targets: set[str] = {tok for tok in (name, box, f"hbx-{box}" if box else None) if tok and _is_literal_host_token(tok)}
        files = list(self._default_known_hosts_files(home, name))
        seen = set(files)
        for cfg in self._vm_ssh_configs(name, box):
            try:
                text = cfg.read_text(encoding="utf-8", errors="replace")
            except OSError:
                continue
            targets.update(_ssh_targets_from_config(text))
            for raw_kh in _parse_ssh_config(text)["user_known_hosts_files"]:
                confined = self._confined_known_hosts(raw_kh, home)
                if confined and confined not in seen:
                    seen.add(confined)
                    files.append(confined)
        prunable = self._subtract_protected(targets, self._other_active_vm_targets(name, box))
        for path in files:
            self._prune_known_hosts(path, prunable, home)

    def _cleanup_obsolete_vm_configs(
        self,
        name: str,
        current_box: str,
        keep_targets: set[str],
        home: Path,
    ) -> None:
        """Prune obsolete old-box configs for `name` without harming active VMs."""
        vm_root = self.data / "ssh" / name
        if not vm_root.is_dir() or vm_root.is_symlink():
            return
        prefix = f"{self.plane}-" if self.plane else ""
        keep_dir = f"{self.plane}-{current_box}"
        protected = self._other_active_vm_targets(name, current_box) | set(keep_targets)
        for child in list(vm_root.iterdir()):
            if not child.is_dir() or child.is_symlink():
                continue
            if (prefix and not child.name.startswith(prefix)) or child.name == keep_dir:
                continue
            old_box = child.name[len(prefix) :] if prefix else child.name
            old_targets: set[str] = {
                tok for tok in (old_box, f"hbx-{old_box}") if tok and _is_literal_host_token(tok)
            }
            files = list(self._default_known_hosts_files(home, name))
            seen = set(files)
            cfg = child / "ssh_config"
            if cfg.is_file() and not cfg.is_symlink():
                try:
                    text = cfg.read_text(encoding="utf-8", errors="replace")
                    old_targets.update(_ssh_targets_from_config(text))
                    for raw_kh in _parse_ssh_config(text)["user_known_hosts_files"]:
                        confined = self._confined_known_hosts(raw_kh, home)
                        if confined and confined not in seen:
                            seen.add(confined)
                            files.append(confined)
                except OSError:
                    pass
            prunable = self._subtract_protected(old_targets, protected)
            for path in files:
                try:
                    self._prune_known_hosts(path, prunable, home)
                except OSError:
                    pass
            try:
                shutil.rmtree(child)
            except OSError:
                pass

    def _snapshot_known_hosts(self, home: Path, name: str) -> dict[Path, list[str]]:
        snapshot: dict[Path, list[str]] = {}
        candidates = list(self._default_known_hosts_files(home, name))
        seen = set(candidates)
        for cfg in self._vm_ssh_configs(name):
            try:
                text = cfg.read_text(encoding="utf-8", errors="replace")
            except OSError:
                continue
            for raw_kh in _parse_ssh_config(text)["user_known_hosts_files"]:
                confined = self._confined_known_hosts(raw_kh, home)
                if confined and confined not in seen:
                    seen.add(confined)
                    candidates.append(confined)
        # Also snapshot any existing confined known_hosts-like files under home
        # so custom paths (e.g. keys/known_hosts) are tracked on first encounter.
        if home.is_dir() and not home.is_symlink():
            for walk_root, dirs, filenames in os.walk(home, followlinks=False):
                walk_path = Path(walk_root)
                dirs[:] = [d for d in dirs if not (walk_path / d).is_symlink()]
                for filename in filenames:
                    if filename.startswith("id_") or filename == "client.json":
                        continue
                    candidate = walk_path / filename
                    confined = self._confined_known_hosts(candidate, home)
                    if confined and confined not in seen:
                        try:
                            if confined.stat().st_size <= 2 * 1024 * 1024:
                                seen.add(confined)
                                candidates.append(confined)
                        except OSError:
                            continue
        for path in candidates:
            if path.is_file() and not path.is_symlink():
                try:
                    snapshot[path] = path.read_text(encoding="utf-8", errors="replace").splitlines(keepends=True)
                except OSError:
                    continue
        return snapshot

    def _reconcile_known_hosts_after_config(
        self,
        kh_path: Path,
        prunable_targets: set[str],
        before: dict[Path, list[str]],
        home: Path,
    ) -> bool:
        """Ensure kh_path has no stale pre-existing entry for prunable_targets.

        Returns True when a stale entry remained untouched (or an un-snapshotted
        pre-existing confined file may hold a stale entry) and hbx ssh config
        should be invoked once more after pruning to pin the fresh host key.
        """
        confined = self._confined_known_hosts(kh_path, home)
        if not confined or not prunable_targets or not confined.is_file():
            return False
        prev_lines = before.get(confined)
        after_lines = confined.read_text(encoding="utf-8", errors="replace").splitlines(keepends=True)
        if prev_lines is None:
            # Every pre-existing file under `home` was captured in `before`, so
            # a new file under `home` was freshly created by this call.
            if home.resolve() in confined.parents:
                return False
            # First-seen confined path outside `home`: prune and refresh once
            # (caller retains rollback backup).
            matching = [line for line in after_lines if _known_host_line_matches(line, prunable_targets)]
            if not matching:
                return False
            self._prune_known_hosts(confined, prunable_targets, home)
            return True
        prev_matching = [line for line in prev_lines if _known_host_line_matches(line, prunable_targets)]
        if not prev_matching:
            return False
        if after_lines == prev_lines:
            self._prune_known_hosts(confined, prunable_targets, home)
            return True
        prev_matching_set = set(prev_matching)
        fresh_matching = [
            line for line in after_lines if _known_host_line_matches(line, prunable_targets) and line not in prev_matching_set
        ]
        if not fresh_matching:
            self._prune_known_hosts(confined, prunable_targets, home)
            return True
        lower_targets = {target.lower() for target in prunable_targets}
        rebuilt: list[str] = []
        changed = False
        for line in after_lines:
            if line in prev_matching_set:
                updated, line_changed = _filter_known_hosts_line(line, prunable_targets, lower_targets)
                if line_changed:
                    changed = True
                if updated is not None:
                    rebuilt.append(updated)
            else:
                rebuilt.append(line)
        if changed:
            _write_private_file_atomic(confined, "".join(rebuilt))
        return False

    def _select_confined_known_hosts(
        self,
        parsed: dict[str, Any],
        new_targets: set[str],
        home: Path,
    ) -> Path:
        raw_files = parsed["user_known_hosts_files"]
        if raw_files:
            for raw in raw_files:
                confined = self._confined_known_hosts(raw, home)
                if confined is not None:
                    return confined
            raise HbxError("hbx emitted an unsafe or unconfined UserKnownHostsFile; refusing to publish SSH config")
        for candidate in (home / ".ssh" / "hbx" / "known_hosts", home / ".ssh" / "known_hosts"):
            confined = self._confined_known_hosts(candidate, home)
            if confined is not None and _known_hosts_has_key_for_targets(confined, new_targets):
                return confined
        raise HbxError("hbx did not pin a host key for this VM in a confined known_hosts file")

    def ssh_config(self, name: str) -> Path:
        """Allow this plugin's key into the VM and write its pinned configuration."""
        box = self.box(name)
        home, config = self.hbx.home, self.ssh_path(name, box)
        key = home / ".ssh" / "id_ed25519"
        with self.ssh_lock:
            if not key.is_file():
                try:
                    subprocess.run(
                        ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "shenko", "-f", str(key)],
                        check=True, capture_output=True, timeout=20,
                    )
                except (OSError, subprocess.SubprocessError) as exc:
                    raise HbxError(f"no SSH key could be made: {exc}") from exc
            # Never clear working keys before control-plane calls succeed.
            self.hbx.ask("ssh", "key", "add", box, "--key", f"{key}.pub")
            before_kh = self._snapshot_known_hosts(home, name)
            code, out, err = self.hbx.run("ssh", "config", box, "--identity", str(key), "--write")
            if code or not out.startswith("Host "):
                raise self.hbx.refusal(code, "", err)
            parsed = _parse_ssh_config(out)
            new_targets = _ssh_targets_from_config(out, (name, box, f"hbx-{box}"))
            kh_path = self._select_confined_known_hosts(parsed, new_targets, home)
            protected = self._other_active_vm_targets(name, box)
            prunable = self._subtract_protected(new_targets, protected)
            backup_text: str | None = None
            if kh_path in before_kh:
                backup_text = "".join(before_kh[kh_path])
            elif kh_path.is_file() and not kh_path.is_symlink():
                backup_text = kh_path.read_text(encoding="utf-8", errors="replace")
            try:
                needs_refresh = self._reconcile_known_hosts_after_config(kh_path, prunable, before_kh, home)
                if needs_refresh:
                    code, out, err = self.hbx.run("ssh", "config", box, "--identity", str(key), "--write")
                    if code or not out.startswith("Host "):
                        raise self.hbx.refusal(code, "", err)
                    parsed = _parse_ssh_config(out)
                    new_targets = _ssh_targets_from_config(out, (name, box, f"hbx-{box}"))
                    kh_path = self._select_confined_known_hosts(parsed, new_targets, home)
                if not _known_hosts_has_key_for_targets(kh_path, new_targets):
                    raise HbxError("pinned host key missing for this VM in confined known_hosts")
            except BaseException:
                if backup_text is not None:
                    try:
                        _write_private_file_atomic(kh_path, backup_text)
                    except OSError:
                        pass
                raise
            hardened = _harden_ssh_config(out, name, home, kh_path)
            for folder in (config.parent.parent, config.parent):
                folder.mkdir(parents=True, exist_ok=True, mode=0o700)
            # Write ssh_config atomically only after host key & directives are verified.
            _write_private_file_atomic(config, hardened)
            self._cleanup_obsolete_vm_configs(name, box, new_targets, home)
            self.publish()
            return config

    def shared(self, path: str) -> Path:
        """A path below /home/vm-shared, as this machine sees it."""
        root = (self.data.parents[2] / "home" / "vm-shared").resolve()
        parts = PurePosixPath(path)
        if parts != PurePosixPath(SHARED) and PurePosixPath(SHARED) not in parts.parents:
            raise HbxError(f"path must be below {SHARED}")
        found = (root / parts.relative_to(SHARED)).resolve()
        if found != root and root not in found.parents:
            raise HbxError(f"path must stay below {SHARED}")
        return found

    def over_ssh(self, name: str, command: str, stdin: bytes = b"") -> bytes:
        config = self.ssh_path(name, self.box(name))
        if not config.is_file():
            config = self.ssh_config(name)
        limit = self.hbx.left(MANAGE_SECONDS)
        try:
            started = subprocess.Popen(
                ["ssh", "-F", str(config), "-T", "-o", "BatchMode=yes", "--", name, command],
                stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
            )
        except OSError as exc:
            raise HbxError(f"ssh cannot be started: {exc}") from exc
        with started as ssh:
            said: list[bytes] = []
            threading.Thread(target=lambda: said.append(ssh.stderr.read()), daemon=True).start()
            timer = threading.Timer(limit, ssh.kill)
            timer.start()
            sender = threading.Thread(target=self._send_all, args=(ssh, stdin), daemon=True)
            sender.start()
            try:
                out = ssh.stdout.read(COPY_BYTES + 1)
                if len(out) > COPY_BYTES:
                    ssh.kill()
                    raise too_large()
                code = ssh.wait()
            finally:
                timer.cancel()
        if code:
            raise HbxError(f"ssh ended with {code}: {b''.join(said).decode(errors='replace')[-600:]}", "unknown")
        return out

    @staticmethod
    def _send_all(ssh: subprocess.Popen, stdin: bytes) -> None:
        try:
            ssh.stdin.write(stdin)
            ssh.stdin.close()
        except OSError:
            pass  # The remote side ended first; its exit code tells.

    def do_copy_in(self, name: str, asked: dict[str, Any]) -> dict[str, Any]:
        source = self.shared(asked.get("path", ""))
        if not source.exists():
            raise HbxError(f"{asked['path']} does not exist", "not_found")
        packed, size = Capped(), 0

        def counted(member: tarfile.TarInfo) -> tarfile.TarInfo:
            nonlocal size
            size += member.size
            if size > COPY_BYTES:
                raise too_large()
            return member

        try:
            with tarfile.open(fileobj=packed, mode="w:gz") as archive:
                archive.add(source, arcname=source.name, filter=counted)
        except (OSError, tarfile.TarError) as exc:
            raise HbxError(f"{asked['path']} cannot be read: {exc}") from exc
        self.over_ssh(name, f"tar -xzf - -C {WORKSPACE}", packed.getvalue())
        return {"copied": f"{WORKSPACE}/{source.name}"}

    def do_copy_out(self, name: str, asked: dict[str, Any]) -> dict[str, Any]:
        source = PurePosixPath(asked.get("path", ""))
        if PurePosixPath(WORKSPACE) not in source.parents or ".." in source.parts:
            raise HbxError(f"path must be below {WORKSPACE}")
        quoted = "'" + str(source.relative_to(WORKSPACE)).replace("'", "'\\''") + "'"
        packed = self.over_ssh(name, f"tar -czf - -C {WORKSPACE} -- {quoted}")
        target = self.shared(SHARED)
        target.mkdir(parents=True, exist_ok=True)
        try:
            with tarfile.open(fileobj=io.BytesIO(packed), mode="r:gz") as archive:
                members, size = [], 0
                for member in archive:
                    size += member.size
                    if size > COPY_BYTES:
                        raise too_large()
                    members.append(member)
                # What a VM sends is not trusted: no links out, no devices, no odd modes.
                archive.extractall(target, members, filter="data")
        except (OSError, EOFError, tarfile.TarError) as exc:
            raise HbxError(f"what the VM sent cannot be unpacked here: {exc}") from exc
        return {"copied": f"{SHARED}/{source.relative_to(WORKSPACE)}"}

    # Commands.

    def execute(self, asked: dict[str, Any]) -> dict[str, Any]:
        name, limit = asked["name"], asked.get("timeout_seconds", 60)
        stdin = asked.get("stdin", "").encode()
        code, out, err = self.hbx.run(
            "exec", name, "--timeout", f"{limit}s", *(["--stdin"] if stdin else []),
            "--", "sh", "-lc", asked["command"], timeout=limit + 30, stdin=stdin,
        )
        self.recent.append((time.time(), name, asked["command"], str(code)))
        try:
            result = json.loads(out)
        except ValueError:
            raise self.hbx.refusal(code, "", err) from None
        done = result["state"] == "completed"
        answer = {
            "vm": name,
            "ended": "exited" if done else "unknown",
            "exit_code": result["exit_code"] if done else None,
            "stdout": clipped(result.get("stdout")),
            "stderr": clipped(result.get("stderr")),
        }
        if not done:
            answer["note"] = (
                f"{result['state']}: {result.get('error', '')}. The command may have run or still be running; "
                "check its effect before repeating it."
            )
        return answer

    def pty(self, asked: dict[str, Any]) -> dict[str, Any]:
        action = asked["action"]
        if action == "start":
            if not asked.get("name"):
                raise HbxError("start needs the name of a VM")
            session = self.terminals.open(
                asked["name"], asked.get("command", ""), asked.get("cols", 120), asked.get("rows", 32)
            )
            return session.read(0, 12000, asked.get("wait_ms", 1500))
        session = self.terminals.get(asked.get("session_id", ""))
        before = session.summary()["bytes"]
        if action == "write":
            data = asked.get("data", "").encode() + (b"\n" if asked.get("enter") else b"") + KEYS.get(asked.get("key"), b"")
            session.write(data)
        else:
            session.close()
        return session.read(before, 12000, asked.get("wait_ms", 1500))

    def pty_read(self, asked: dict[str, Any]) -> dict[str, Any]:
        if not asked.get("session_id"):
            return {"sessions": self.terminals.list(asked.get("name"))}
        return self.terminals.get(asked["session_id"]).read(
            asked.get("offset", 0), asked.get("max_bytes", 12000), asked.get("wait_ms", 0)
        )

    def shutdown(self) -> None:
        for session in list(self.terminals.sessions.values()):
            session.process.kill()
        self.close_forwards(lambda _one: True)


def whole_object(raw: bytes) -> dict[str, Any] | None:
    try:
        return json.loads(raw)
    except ValueError:
        return None


WORDS = {
    "zh": {
        "vms": "虚拟机", "service": "Hybridbox", "sessions": "交互会话", "recent": "最近操作",
        "name": "名称", "state": "状态", "size": "大小", "network": "网络", "ports": "端口", "node": "节点",
        "command": "命令", "time": "时间", "action": "动作", "result": "结果", "running": "运行中", "ended": "已结束",
        "address": "控制端", "signed_in": "已登录", "nodes": "可用节点", "no": "否", "yes": "是", "unset": "未设置",
        "none": "还没有虚拟机。",
    },
    "en": {
        "vms": "Virtual machines", "service": "Hybridbox", "sessions": "Interactive sessions", "recent": "Recent activity",
        "name": "Name", "state": "State", "size": "Size", "network": "Network", "ports": "Ports", "node": "Node",
        "command": "Command", "time": "Time", "action": "Action", "result": "Result", "running": "running", "ended": "ended",
        "address": "Control plane", "signed_in": "Signed in", "nodes": "Nodes", "no": "no", "yes": "yes", "unset": "not set",
        "none": "No virtual machine yet.",
    },
}


def page(machines: Machines, asked: dict[str, Any]) -> dict[str, Any]:
    word = WORDS["en" if str(asked.get("locale", "")).startswith("en") else "zh"]
    now = machines.status()

    def section(key: str, columns: list[str], rows: list[list[str]]) -> dict[str, Any]:
        table = {
            "node_id": f"{key}-table", "kind": "table", "children": [],
            "props": {"columns": [word[column] for column in columns], "rows": rows},
        }
        return {"node_id": key, "kind": "section", "props": {"title": word[key]}, "children": [table]}

    nodes = []
    if now["vms"]:
        nodes.append(section("vms", ["name", "state", "size", "network", "ports", "node"], [
            [
                vm["name"],
                " · ".join(filter(None, [vm["state"], vm["reason"]])),
                f"{vm['vcpus']} vCPU · {vm['memory_mib']} MiB · {vm['disk_gib']} GiB",
                vm["network"],
                ", ".join(f"{one['guest_port']} → {one['host_port']}" for one in vm["forwards"]),
                vm["node"] or "",
            ]
            for vm in now["vms"]
        ]))
    else:
        nodes.append({
            "node_id": "vms", "kind": "section", "props": {"title": word["vms"]},
            "children": [{"node_id": "no-vms", "kind": "text", "props": {"text": now.get("reason") or word["none"]}, "children": []}],
        })
    if now.get("sessions"):
        nodes.append(section("sessions", ["name", "command", "state"], [
            [one["vm"], one["command"][:80], word["running" if one["running"] else "ended"]] for one in now["sessions"]
        ]))
    nodes.append(section("service", ["address", "signed_in", "nodes"], [[
        now["control_url"] or word["unset"],
        word["yes" if now["signed_in"] else "no"],
        ", ".join(str(node["name"] or node["id"]) for node in now.get("nodes", [])),
    ]]))
    if machines.recent:
        nodes.append(section("recent", ["time", "name", "action", "result"], [
            [time.strftime("%m-%d %H:%M", time.localtime(at)), vm, action[:120], result]
            for at, vm, action, result in reversed(machines.recent)
        ]))
    return {"nodes": nodes}


TOOLS = {
    "microvm_status": lambda machines, asked: machines.status(asked.get("name")),
    "microvm_manage": Machines.manage,
    "microvm_exec": Machines.execute,
    "microvm_pty": Machines.pty,
    "microvm_pty_read": Machines.pty_read,
    "page": page,
}


# Shenko records these as things done outside it.
CHANGES = {"microvm_manage", "microvm_exec", "microvm_pty"}


def uncertain(name: str, asked: dict[str, Any], answer: dict[str, Any]) -> bool:
    """Whether nobody knows what a call did. Shenko must then not record a result."""
    if name not in CHANGES:
        return False
    ended = answer.get("ended")
    if name == "microvm_pty":
        # A session that is told to stop has no result of its own to miss.
        ended = asked["action"] != "stop" and isinstance(ended, dict) and ended["state"]
    return "unknown" in (answer.get("code"), ended)


def call(machines: Machines, name: str, asked: dict[str, Any]) -> dict[str, Any]:
    try:
        machines.follow_settings()
        answer, failed = TOOLS[name](machines, asked), False
    except HbxError as exc:
        answer, failed = {"error": str(exc)[:900], "code": exc.code}, True
        if exc.answer:
            answer["operation"] = exc.answer
    except Exception as exc:
        answer, failed = {"error": f"{type(exc).__name__}: {exc}"[:900], "code": "unknown" if name in CHANGES else "failed"}, True
    unknown = uncertain(name, asked, answer)
    if unknown:
        answer["outcome"] = "unknown"
    result = {"content": [{"type": "text", "text": json.dumps(answer, ensure_ascii=False)}], "isError": failed}
    if unknown or (name == "page" and not failed):
        result["structuredContent"] = answer
    return result


def serve(package: Path, machines: Machines) -> None:
    manifest = json.loads((package / "plugin.json").read_text(encoding="utf-8"))
    tools = [
        {"name": tool["mcp_tool"], "description": tool["description"], "inputSchema": tool["input_schema"]}
        for tool in manifest["tools"]
    ]
    tools.append({"name": "page", "description": "The virtual machines, for the Web UI.", "inputSchema": {"type": "object"}})
    writing = threading.Lock()

    def reply(request: dict[str, Any], **payload: Any) -> None:
        with writing:
            sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": request["id"], **payload}, ensure_ascii=False) + "\n")
            sys.stdout.flush()

    def run_call(request: dict[str, Any]) -> None:
        params = request["params"]
        reply(request, result=call(machines, params["name"], params.get("arguments") or {}))

    for line in sys.stdin:
        request = json.loads(line) if line.strip() else {}
        if "id" not in request or "method" not in request:
            continue
        method = request["method"]
        if method == "initialize":
            info = {"name": manifest["id"], "version": manifest["version"]}
            reply(request, result={"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}, "serverInfo": info})
        elif method == "ping":
            reply(request, result={})
        elif method == "tools/list":
            reply(request, result={"tools": tools})
        elif method == "tools/call" and request.get("params", {}).get("name") in TOOLS:
            threading.Thread(target=run_call, args=(request,), daemon=True).start()
        else:
            reply(request, error={"code": -32601, "message": f"{method} is not served"})


if __name__ == "__main__":
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
    here = Machines(Path(os.environ["SHENKO_PLUGIN_DATA"]))
    try:
        serve(Path(__file__).resolve().parent, here)
    finally:
        here.shutdown()
