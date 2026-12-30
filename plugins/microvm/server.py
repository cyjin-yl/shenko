"""Virtual machines for the subject, run by Hybridbox. MCP on stdio, plus a page.

Shenko keeps no hypervisor code. This file turns the plugin's tools into `hbx`
calls (hbx.py), keeps interactive sessions (terminal.py), and writes `vms.json`:
the names, SSH configurations and forwarded ports that Shenko's own MCP mounts
read (crates/shenko-compat/src/dynamic_mcp.rs).
"""

from __future__ import annotations

import base64
import io
import json
import os
import re
import signal
import subprocess
import sys
import tarfile
import threading
import time
import uuid
from collections import deque
from pathlib import Path, PurePosixPath
from typing import Any
from urllib.parse import urlsplit

sys.path.insert(0, str(Path(__file__).resolve().parent))
from hbx import Hbx, HbxError
from terminal import KEYS, Terminals

READY_SECONDS = 240
SHOWN_CHARS = 60_000
COPY_BYTES = 256 << 20
WORKSPACE = "/workspace"
ISOLATION = (
    "A VM has its own files. Your home, SSH keys, gh and mail logins are not in it. Use them outside and copy_in only "
    "the result, such as a cloned folder. A login you create or copy there can be read by everything that runs in the "
    f"VM, and a snapshot keeps it when it is below {WORKSPACE}."
)
SHARED = "/home/vm-shared"


def clipped(raw: str) -> str:
    """base64 output of a command as text, without its middle when it is long."""
    text = base64.b64decode(raw or "").decode(errors="replace")
    left_out = len(text) - SHOWN_CHARS
    if left_out <= 0:
        return text
    half = SHOWN_CHARS // 2
    return f"{text[:half]}\n[{left_out} characters left out]\n{text[-half:]}"


class Machines:
    def __init__(self, data: Path):
        self.data = data
        self.hbx = Hbx(data)
        self.terminals = Terminals(self.hbx)
        self.forwards: dict[tuple[str, int], tuple[subprocess.Popen, int]] = {}
        self.recent: deque[tuple[float, str, str, str]] = deque(maxlen=30)
        self.lock = threading.RLock()

    # What Hybridbox says now.

    def catalog(self) -> dict[str, Any]:
        return self.hbx.ask("catalog")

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
        self.write_vms(vms)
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
            "forwards": self.open_forwards(box["name"]),
        }

    def write_vms(self, vms: list[dict[str, Any]]) -> None:
        """Publish what Shenko's MCP mounts need to reach each VM."""
        records = {}
        for vm in vms:
            network: dict[str, Any] = {
                "forwarded_ports": [{"host": "127.0.0.1", **one} for one in vm["forwards"]]
            }
            config = self.data / "ssh" / vm["name"] / "ssh_config"
            if config.is_file():
                network["ssh_config_path"] = str(config)
            records[vm["name"]] = {"id": vm["id"], "network": network}
        with self.lock:
            part = self.data / "vms.json.part"
            part.write_text(json.dumps({"vms": records}, indent=1), encoding="utf-8")
            part.replace(self.data / "vms.json")

    # Lifecycle.

    def manage(self, asked: dict[str, Any]) -> dict[str, Any]:
        action, name = asked["action"], asked.get("name", "")
        if action not in ("login", "snapshots", "snapshot_delete") and not name:
            raise HbxError(f"{action} needs the name of a VM")
        try:
            answer = getattr(self, f"do_{action}")(name, asked)
        except HbxError as exc:
            self.recent.append((time.time(), name, action, exc.code))
            raise
        self.recent.append((time.time(), name, action, "ok"))
        if action not in ("login", "snapshots"):
            answer = {**answer, "vms": self.status().get("vms", [])}
        return answer

    def do_login(self, _name: str, _asked: dict[str, Any]) -> dict[str, Any]:
        return {
            "open": self.hbx.login(),
            "note": "Open this address in a browser on this machine within 3 minutes. "
            "It comes back to a port here, so another machine's browser cannot finish it. Then check microvm.status.",
        }

    def lifecycle(self, verb: str, name: str, *more: str) -> dict[str, Any]:
        return {
            "operation": self.hbx.ask(
                verb, name, *more, "--idempotency-key", f"shenko-{uuid.uuid4()}",
                "--ready-timeout", f"{READY_SECONDS}s", timeout=READY_SECONDS + 30,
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
        self.close_forwards(name)
        return self.lifecycle("force-stop" if asked.get("force") else "stop", name)

    def do_resize(self, name: str, asked: dict[str, Any]) -> dict[str, Any]:
        if not (asked.get("vcpus") and asked.get("memory_mib")):
            raise HbxError("resize needs both vcpus and memory_mib")
        return self.lifecycle("resize", name, "--cpu", str(asked["vcpus"]), "--memory", str(asked["memory_mib"]))

    def do_delete(self, name: str, _asked: dict[str, Any]) -> dict[str, Any]:
        self.close_forwards(name)
        answer = self.lifecycle("delete", name, "--yes")
        (self.data / "ssh" / name / "ssh_config").unlink(missing_ok=True)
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

    def open_forwards(self, name: str) -> list[dict[str, int]]:
        with self.lock:
            for key in [key for key, (process, _) in self.forwards.items() if process.poll() is not None]:
                del self.forwards[key]
            return [
                {"guest_port": guest, "host_port": here}
                for (vm, guest), (_, here) in self.forwards.items()
                if vm == name
            ]

    def close_forwards(self, name: str, port: int | None = None) -> None:
        with self.lock:
            for key in [key for key in self.forwards if key[0] == name and port in (None, key[1])]:
                process, _ = self.forwards.pop(key)
                process.terminate()

    def do_forward(self, name: str, asked: dict[str, Any]) -> dict[str, Any]:
        port = asked.get("port")
        if not port:
            raise HbxError("forward needs the port inside the VM")
        with self.lock:
            for one in self.open_forwards(name):
                if one["guest_port"] == port:
                    return one
            process = self.hbx.start("port-forward", name, f"{asked.get('host_port', 0)}:{port}")
            # The answer is one JSON object; the program then stays to forward.
            timer = threading.Timer(60, process.kill)
            timer.start()
            said = b""
            for line in process.stdout:
                said += line
                if bound := whole_object(said):
                    timer.cancel()
                    here = urlsplit(f"//{bound['forwards'][0]['listen']}").port
                    self.forwards[(name, port)] = (process, here)
                    for pipe in (process.stdout, process.stderr):
                        threading.Thread(target=pipe.read, daemon=True).start()
                    return {"guest_port": port, "host_port": here}
            timer.cancel()
            raise self.hbx.refusal(process.wait(), "", process.stderr.read().decode(errors="replace"))

    def do_unforward(self, name: str, asked: dict[str, Any]) -> dict[str, Any]:
        self.close_forwards(name, asked.get("port"))
        return {}

    # SSH, for Shenko's MCP mounts and for copying files.

    def try_ssh(self, name: str) -> str:
        try:
            return str(self.ssh_config(name))
        except HbxError as exc:
            return f"not set up: {exc}"

    def do_ssh(self, name: str, _asked: dict[str, Any]) -> dict[str, Any]:
        return {"ssh_config": str(self.ssh_config(name))}

    def ssh_config(self, name: str) -> Path:
        """Allow this plugin's key into the VM and write its pinned configuration."""
        key = self.hbx.home / ".ssh" / "id_ed25519"
        with self.lock:
            if not key.is_file():
                subprocess.run(
                    ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-C", "shenko", "-f", str(key)],
                    check=True, capture_output=True,
                )
            self.hbx.ask("ssh", "key", "add", name, "--key", f"{key}.pub")
            code, out, err = self.hbx.run("ssh", "config", name, "--identity", str(key), "--write")
            if code or not out.startswith("Host "):
                raise self.hbx.refusal(code, "", err)
            config = self.data / "ssh" / name / "ssh_config"
            config.parent.mkdir(parents=True, exist_ok=True, mode=0o700)
            # Shenko addresses the VM by its name.
            config.write_text(re.sub(r"\AHost .*", f"Host {name}", out), encoding="utf-8")
            config.chmod(0o600)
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
        config = self.data / "ssh" / name / "ssh_config"
        if not config.is_file():
            config = self.ssh_config(name)
        with subprocess.Popen(
            ["ssh", "-F", str(config), "-T", "-o", "BatchMode=yes", "--", name, command],
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        ) as ssh:
            said: list[bytes] = []
            threading.Thread(target=lambda: said.append(ssh.stderr.read()), daemon=True).start()
            timer = threading.Timer(READY_SECONDS, ssh.kill)
            timer.start()
            sender = threading.Thread(target=self._send_all, args=(ssh, stdin), daemon=True)
            sender.start()
            try:
                out = ssh.stdout.read(COPY_BYTES + 1)
                if len(out) > COPY_BYTES:
                    ssh.kill()
                    raise HbxError(f"more than {COPY_BYTES >> 20} MiB; copy a smaller part")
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
        packed = io.BytesIO()
        with tarfile.open(fileobj=packed, mode="w:gz") as archive:
            archive.add(source, arcname=source.name)
        if packed.tell() > COPY_BYTES:
            raise HbxError(f"more than {COPY_BYTES >> 20} MiB; copy a smaller part")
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
        with tarfile.open(fileobj=io.BytesIO(packed), mode="r:gz") as archive:
            members = archive.getmembers()
            if sum(member.size for member in members) > COPY_BYTES:
                raise HbxError(f"more than {COPY_BYTES >> 20} MiB; copy a smaller part")
            # What a VM sends is not trusted: no links out, no devices, no odd modes.
            archive.extractall(target, members, filter="data")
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
        for process, _ in list(self.forwards.values()):
            process.terminate()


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


def call(machines: Machines, name: str, asked: dict[str, Any]) -> dict[str, Any]:
    try:
        answer, failed = TOOLS[name](machines, asked), False
    except HbxError as exc:
        answer, failed = {"error": str(exc)[:900], "code": exc.code}, True
        if exc.answer:
            answer["operation"] = exc.answer
    except Exception as exc:
        answer, failed = {"error": f"{type(exc).__name__}: {exc}"[:900], "code": "failed"}, True
    result = {"content": [{"type": "text", "text": json.dumps(answer, ensure_ascii=False)}], "isError": failed}
    if name == "page" and not failed:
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
