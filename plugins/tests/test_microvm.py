"""plugins/microvm against a stand-in `hbx` that answers in the shapes of 0.3.5.

Run: python3 -m unittest plugins/tests/test_microvm.py
"""

from __future__ import annotations

import hashlib
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

PLUGIN_DIR = Path(__file__).resolve().parents[1] / "microvm"
sys.path.insert(0, str(PLUGIN_DIR))
import hbx
import server

STAND_IN = '''#!%s
import base64, json, os, subprocess, sys
home = os.environ["HOME"]
args = [a for a in sys.argv[1:] if a != "--json"]
assert args[0] == "--config"
args = args[2:]
with open(home + "/calls", "a") as calls:
    calls.write(json.dumps(args) + "\\n")
def refuse(code, message, exit_code):
    print(json.dumps({"error": {"code": code, "message": message}}), file=sys.stderr)
    sys.exit(exit_code)
def b64(raw):
    return base64.b64encode(raw).decode()
verb = args[0]
if verb == "catalog":
    print(json.dumps({"nodes": [{"id": "n1", "name": "studio", "capabilities": []}], "operations": [], "storage": [],
        "sandboxes": [{"id": "sbx-1", "name": "dev", "node_id": "n1", "observed": "running", "desired": "running",
                       "readiness": "ready", "resources": {"vcpu": 2, "memory_mib": 2048, "disk_gib": 4}}]}, indent=2))
elif verb == "create":
    if args[1] == "slow":
        print(json.dumps({"id": "op-1", "state": "running"}, indent=2))
        print("sandbox sbx-9: starting VM", file=sys.stderr)
        refuse("runtime_error", "operation op-1 still pending: context deadline exceeded", 1)
    print(json.dumps({"id": "op-2", "state": "succeeded"}))
elif verb == "exec":
    ran = subprocess.run(args[args.index("--") + 1:], input=sys.stdin.buffer.read() if "--stdin" in args else b"", capture_output=True)
    print(json.dumps({"stdout": b64(ran.stdout), "stderr": b64(ran.stderr), "exit_code": ran.returncode, "state": "completed"}))
    sys.exit(ran.returncode)
elif verb == "port-forward":
    print(json.dumps({"sandbox": "sbx-1", "forwards": [{"sandbox": "sbx-1", "listen": "127.0.0.1:45678", "remote_port": 8000}]}, indent=2), flush=True)
    sys.stdin.read()
elif verb == "terminal":
    shell = subprocess.Popen(["bash"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    asked = json.loads(sys.stdin.readline())
    shell.stdin.write(base64.b64decode(asked["data"])); shell.stdin.flush()
    typed = json.loads(sys.stdin.readline())
    out, _ = shell.communicate(base64.b64decode(typed["data"]))
    print(json.dumps({"type": "output", "data": b64(out), "exit_code": 0}))
    print(json.dumps({"type": "exit", "state": "completed", "exit_code": shell.returncode}))
elif args[:3] == ["ssh", "key", "add"]:
    print("{}")
elif args[:2] == ["ssh", "config"]:
    print("Host hbx-sbx-1\\n    User sbx")
else:
    refuse("auth", "token expired", 3)
''' % sys.executable


class MicroVmPluginTests(unittest.TestCase):
    def setUp(self) -> None:
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.data = self.root / "plugins" / "microvm" / "data"
        self.data.mkdir(parents=True)
        self.source = self.root / "release"
        self.source.mkdir()
        name = f"hbx-{sys.platform}-{ {'x86_64': 'amd64', 'aarch64': 'arm64', 'arm64': 'arm64'}[os.uname().machine] }"
        (self.source / name).write_text(STAND_IN)
        self.release = {
            "version": "test", "url": self.source.as_uri(),
            "sha256": {name: hashlib.sha256(STAND_IN.encode()).hexdigest()},
        }
        self.settings(control_url="https://vm.example.test", release=self.release)
        self.machines = server.Machines(self.data)
        self.addCleanup(self.machines.shutdown)
        self.machines.hbx.client.parent.mkdir()
        self.machines.hbx.client.write_text("{}")

    def settings(self, **values: object) -> None:
        (self.data / "config.json").write_text(json.dumps(values))

    def call(self, tool: str, **asked: object) -> tuple[bool, dict]:
        result = server.call(self.machines, tool, asked)
        return result["isError"], json.loads(result["content"][0]["text"])

    def calls(self) -> list[list[str]]:
        path = self.machines.hbx.home / "calls"
        return [json.loads(line) for line in path.read_text().splitlines()] if path.exists() else []

    def test_nothing_is_called_or_downloaded_without_an_address_or_a_matching_checksum(self) -> None:
        self.settings(release=self.release)
        for tool, asked in (("microvm_exec", {"name": "dev", "command": "id"}), ("microvm_manage", {"action": "login"})):
            failed, answer = self.call(tool, **asked)
            self.assertTrue(failed)
            self.assertEqual(answer["code"], "settings")
        self.assertFalse(self.machines.hbx.program().exists())
        wrong = {**self.release, "sha256": dict.fromkeys(self.release["sha256"], "0" * 64)}
        self.settings(control_url="https://vm.example.test", release=wrong)
        self.assertIn("nothing was installed", self.call("microvm_exec", name="dev", command="id")[1]["error"])
        self.assertEqual(sorted(p.name for p in self.machines.hbx.home.iterdir()), [".hbx", ".ssh"])

    def test_a_command_keeps_its_own_exit_code_and_input(self) -> None:
        failed, answer = self.call("microvm_exec", name="dev", command="cat; echo no >&2; exit 4", stdin="你好")
        self.assertFalse(failed)
        self.assertEqual((answer["ended"], answer["exit_code"]), ("exited", 4))
        self.assertEqual((answer["stdout"], answer["stderr"]), ("你好", "no\n"))

    def test_a_pending_creation_is_unknown_and_names_its_operation(self) -> None:
        failed, answer = self.call("microvm_manage", action="create", name="slow")
        self.assertTrue(failed)
        self.assertEqual((answer["code"], answer["operation"]["id"]), ("unknown", "op-1"))
        self.assertEqual([call[0] for call in self.calls()], ["create"])
        self.assertIn("offline", self.calls()[0])

    def test_a_vm_and_its_port_reach_shenko_through_vms_json(self) -> None:
        self.call("microvm_exec", name="dev", command="true")
        failed, answer = self.call("microvm_manage", action="create", name="dev", snapshot_id="snap-1")
        self.assertFalse(failed, answer)
        self.assertIn("SSH keys", answer["isolation"])
        failed, answer = self.call("microvm_manage", action="forward", name="dev", port=8000)
        self.assertEqual((failed, answer["host_port"]), (False, 45678))
        network = json.loads((self.data / "vms.json").read_text())["vms"]["dev"]["network"]
        self.assertEqual(network["forwarded_ports"], [{"host": "127.0.0.1", "guest_port": 8000, "host_port": 45678}])
        self.assertTrue(Path(network["ssh_config_path"]).read_text().startswith("Host dev\n"))
        self.assertIn("8000 → 45678", json.dumps(self.call("page", locale="en")[1], ensure_ascii=False))
        self.call("microvm_manage", action="unforward", name="dev")
        self.assertEqual(json.loads((self.data / "vms.json").read_text())["vms"]["dev"]["network"]["forwarded_ports"], [])

    def test_an_interactive_program_is_typed_into_and_read_by_position(self) -> None:
        _, begun = self.call("microvm_pty", action="start", name="dev", command="read x; echo got $x; exit 3", wait_ms=0)
        _, answer = self.call("microvm_pty", action="write", session_id=begun["session_id"], data="tea", enter=True, wait_ms=5000)
        _, whole = self.call("microvm_pty_read", session_id=begun["session_id"], offset=0, wait_ms=0)
        self.assertEqual((answer["output"], whole["output"]), ("got tea\n", "got tea\n"))
        session = self.machines.terminals.get(begun["session_id"])
        with session.changed:
            session.changed.wait_for(lambda: session.ended, 5)
        self.assertEqual(session.summary()["ended"], {"state": "completed", "exit_code": 3, "error": ""})

    def test_copying_stays_inside_the_shared_folder(self) -> None:
        shared = self.root / "home" / "vm-shared"
        shared.mkdir(parents=True)
        (self.root / "home" / "secret").write_text("login")
        (shared / "out").symlink_to(self.root / "home")
        for path in ("/home/secret", "/home/vm-shared/../secret", "/home/vm-shared/out/secret"):
            with self.assertRaises(hbx.HbxError, msg=path):
                self.machines.shared(path)
        self.assertEqual(self.machines.shared("/home/vm-shared/a/b"), shared.resolve() / "a" / "b")


if __name__ == "__main__":
    unittest.main()
