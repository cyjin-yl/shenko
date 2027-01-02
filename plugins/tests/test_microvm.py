"""plugins/microvm against a stand-in `hbx` that answers in the shapes of 0.3.5.

Run: python3 -m unittest plugins/tests/test_microvm.py
"""

from __future__ import annotations

import hashlib
import json
import os
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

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
root = os.path.dirname(home)
told = json.load(open(root + "/told")) if os.path.exists(root + "/told") else {}
box = told.get("id", "sbx-1")
with open(root + "/calls", "a") as calls:
    calls.write(json.dumps(args) + "\\n")
def refuse(code, message, exit_code):
    print(json.dumps({"error": {"code": code, "message": message}}), file=sys.stderr)
    sys.exit(exit_code)
def b64(raw):
    return base64.b64encode(raw).decode()
verb = args[0]
if verb in told.get("refused", []):
    refuse("conflict", "the node said no", 5)
elif verb == "catalog":
    sandboxes = told.get("sandboxes")
    if sandboxes is None:
        sandboxes = [] if told.get("empty") else [{"id": box, "name": "dev", "node_id": "n1", "observed": "running", "desired": "running",
                       "readiness": "ready", "resources": {"vcpu": 2, "memory_mib": 2048, "disk_gib": 4}}]
    print(json.dumps({"nodes": [{"id": "n1", "name": "studio", "capabilities": []}], "operations": [], "storage": [],
        "sandboxes": sandboxes}, indent=2))
elif verb == "create":
    if args[1] == "slow":
        print(json.dumps({"id": "op-1", "state": "running"}, indent=2))
        print("sandbox sbx-9: starting VM", file=sys.stderr)
        refuse("runtime_error", "operation op-1 still pending: context deadline exceeded", 1)
    print(json.dumps({"id": "op-2", "state": "succeeded"}))
elif verb in ("start", "stop", "delete"):
    print(json.dumps({"id": "op-3", "state": "succeeded"}))
elif verb == "exec":
    if args[-1] == "lose it":
        print(json.dumps({"stdout": "", "stderr": "", "exit_code": 0, "state": "unknown", "error": "node lost"}))
        sys.exit(1)
    ran = subprocess.run(args[args.index("--") + 1:], input=sys.stdin.buffer.read() if "--stdin" in args else b"", capture_output=True)
    print(json.dumps({"stdout": b64(ran.stdout), "stderr": b64(ran.stderr), "exit_code": ran.returncode, "state": "completed"}))
    sys.exit(ran.returncode)
elif verb == "port-forward":
    print(json.dumps({"sandbox": box, "forwards": [{"sandbox": box, "listen": "127.0.0.1:45678", "remote_port": 8000}]}, indent=2), flush=True)
    sys.stdin.read()
elif verb == "terminal":
    shell = subprocess.Popen(["bash"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
    asked = json.loads(sys.stdin.readline())
    if b"garbage" in base64.b64decode(asked["data"]):
        print('{"type": "output", "da', flush=True)
        sys.stdin.read()
    shell.stdin.write(base64.b64decode(asked["data"])); shell.stdin.flush()
    typed = json.loads(sys.stdin.readline())
    out, _ = shell.communicate(base64.b64decode(typed["data"]))
    print(json.dumps({"type": "output", "data": b64(out), "exit_code": 0}))
    print(json.dumps({"type": "exit", "state": "completed", "exit_code": shell.returncode}))
elif args[:3] == ["ssh", "key", "add"]:
    if "ssh_key_add" in told.get("refused", []):
        refuse("conflict", "key add failed", 5)
    print("{}")
elif args[:2] == ["ssh", "config"]:
    target_box = args[2] if len(args) > 2 else box
    if "ssh_config" in told.get("refused", []):
        refuse("conflict", "ssh config failed", 5)
    box_cfg = (told.get("ssh_by_box") or {}).get(target_box, {})
    mode = box_cfg.get("ssh_mode", told.get("ssh_mode", "default"))
    delay_ms = box_cfg.get("delay_ms", told.get("ssh_delay_ms", 0))
    if delay_ms:
        import time as _time
        _time.sleep(delay_ms / 1000.0)
    if mode == "known_hosts":
        kh = box_cfg.get("kh_file") or told.get("kh_file") or os.path.join(home, ".ssh", "hbx", "known_hosts")
        port = box_cfg.get("ssh_port", told.get("ssh_port", 2222))
        host_key = box_cfg.get("host_key", told.get("host_key", "AAAAC3NzaC1lZDI1NTE5AAAAITESTKEYONE"))
        kh_behavior = box_cfg.get("kh_behavior", told.get("kh_behavior"))
        if not box_cfg.get("omit_kh_write", told.get("omit_kh_write", False)):
            os.makedirs(os.path.dirname(kh), exist_ok=True)
            entry = f"[127.0.0.1]:{port} ssh-ed25519 {host_key}\\n"
            existing = open(kh, encoding="utf-8").read() if os.path.exists(kh) else ""
            if kh_behavior == "skip_if_present" and f"[127.0.0.1]:{port} " in existing:
                pass
            else:
                with open(kh, "a", encoding="utf-8") as f:
                    f.write(entry)
        strict_val = box_cfg.get("strict_val", told.get("strict_val", "yes"))
        kh_directive = box_cfg.get("kh_directive", told.get("kh_directive", kh))
        print(
            f"Host hbx-{target_box}\\n"
            f"    HostName 127.0.0.1\\n"
            f"    Port {port}\\n"
            f"    HostKeyAlias hbx-{target_box}\\n"
            f"    StrictHostKeyChecking {strict_val}\\n"
            f"    UserKnownHostsFile \\"{kh_directive}\\"\\n"
            f"    ProxyCommand \\"{sys.argv[0]}\\" --config \\"{sys.argv[2]}\\" ssh-proxy {target_box}"
        )
    else:
        kh = os.path.join(home, ".ssh", "hbx", "known_hosts")
        os.makedirs(os.path.dirname(kh), exist_ok=True)
        with open(kh, "a", encoding="utf-8") as f:
            f.write(f"hbx-{target_box} ssh-ed25519 AAAADEFAULTKEY{target_box}\\n")
        print(
            f"Host hbx-{target_box}\\n"
            f"    HostKeyAlias hbx-{target_box}\\n"
            f"    StrictHostKeyChecking yes\\n"
            f"    UserKnownHostsFile \\"{kh}\\"\\n"
            f"    ProxyCommand \\"{sys.argv[0]}\\" --config \\"{sys.argv[2]}\\" ssh-proxy {target_box}"
        )
elif verb == "ssh-proxy":
    pass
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
        self.sign_in()

    def sign_in(self) -> None:
        self.machines.hbx.client.parent.mkdir(parents=True)
        self.machines.hbx.client.write_text("{}")

    def tell(self, **told: object) -> None:
        (self.machines.hbx.root / "told").write_text(json.dumps(told))

    def mounts(self) -> dict:
        return json.loads((self.data / "mounts.json").read_text())["vms"]

    def settings(self, **values: object) -> None:
        (self.data / "config.json").write_text(json.dumps(values))

    def call(self, tool: str, **asked: object) -> tuple[bool, dict]:
        result = server.call(self.machines, tool, asked)
        return result["isError"], json.loads(result["content"][0]["text"])

    def calls(self) -> list[list[str]]:
        path = self.machines.hbx.root / "calls"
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
        self.assertEqual([p.name for p in self.machines.hbx.root.iterdir() if p.is_file()], [])

    def test_a_command_keeps_its_own_exit_code_and_input(self) -> None:
        failed, answer = self.call("microvm_exec", name="dev", command="cat; echo no >&2; exit 4", stdin="你好")
        self.assertFalse(failed)
        self.assertEqual((answer["ended"], answer["exit_code"]), ("exited", 4))
        self.assertEqual((answer["stdout"], answer["stderr"]), ("你好", "no\n"))

    def test_what_nobody_knows_is_not_reported_as_a_result(self) -> None:
        failed, answer = self.call("microvm_manage", action="create", name="slow")
        self.assertTrue(failed)
        self.assertEqual((answer["code"], answer["operation"]["id"]), ("unknown", "op-1"))
        self.assertEqual([call[0] for call in self.calls()], ["create"])
        self.assertIn("offline", self.calls()[0])
        for tool, asked in (
            ("microvm_manage", {"action": "create", "name": "slow"}), ("microvm_exec", {"name": "dev", "command": "lose it"}),
        ):
            said = server.call(self.machines, tool, asked)
            self.assertEqual(said["structuredContent"]["outcome"], "unknown")
            # Shenko shows the answer once when both forms are the same.
            self.assertEqual(said["structuredContent"], json.loads(said["content"][0]["text"]))
        self.assertNotIn("structuredContent", server.call(self.machines, "microvm_exec", {"name": "dev", "command": "exit 1"}))

    def test_a_vm_and_its_port_reach_shenko_through_mounts_json(self) -> None:
        # What the plugin before this one kept about its own VMs stays as it was.
        (self.data / "vms.json").write_text('{"vms": {"old": {"disk": "old.qcow2"}}}')
        self.tell(empty=True)
        self.assertEqual(self.call("microvm_status")[1]["vms"], [])
        self.assertIn("old.qcow2", (self.data / "vms.json").read_text())
        self.tell()
        failed, answer = self.call("microvm_manage", action="create", name="dev", snapshot_id="snap-1")
        self.assertFalse(failed, answer)
        self.assertIn("SSH keys", answer["isolation"])
        failed, answer = self.call("microvm_manage", action="forward", name="dev", port=8000)
        self.assertEqual((failed, answer["host_port"]), (False, 45678))
        network = self.mounts()["dev"]["network"]
        self.assertEqual(network["forwarded_ports"], [{"host": "127.0.0.1", "guest_port": 8000, "host_port": 45678}])
        self.assertTrue(Path(network["ssh_config_path"]).read_text().startswith("Host dev\n"))
        self.assertIn("8000 → 45678", json.dumps(self.call("page", locale="en")[1], ensure_ascii=False))

    def test_a_port_is_published_exactly_while_it_is_open(self) -> None:
        ports = lambda: [one["host_port"] for one in self.mounts()["dev"]["network"]["forwarded_ports"]]
        self.call("microvm_manage", action="forward", name="dev", port=8000)
        self.assertEqual(self.call("microvm_manage", action="forward", name="dev", port=8000, host_port=9)[1]["code"], "conflict")
        self.tell(refused=["stop", "delete"])
        for action in ("stop", "delete"):
            self.assertTrue(self.call("microvm_manage", action=action, name="dev")[0])
            self.assertEqual((ports(), self.machines.forwards[0].process.poll()), ([45678], None))
        # The service can't be asked: the port is taken back all the same.
        self.tell(refused=["catalog"])
        failed, answer = self.call("microvm_manage", action="unforward", name="dev")
        self.assertEqual((failed, ports()), (False, []))
        self.assertIn("said no", answer["vms_note"])
        self.tell()
        self.call("microvm_manage", action="forward", name="dev", port=8000)
        self.machines.forwards[0].process.kill()
        for _ in range(100):
            if not ports():
                break
            time.sleep(0.05)
        self.assertEqual(ports(), [])

    def test_nothing_leads_to_a_vm_of_before(self) -> None:
        self.call("microvm_manage", action="start", name="dev")
        first = self.mounts()["dev"]["network"]["ssh_config_path"]
        # Another VM took the name.
        self.tell(id="sbx-2")
        self.call("microvm_status")
        self.assertNotIn("ssh_config_path", self.mounts()["dev"]["network"])
        self.call("microvm_manage", action="ssh", name="dev")
        second = self.mounts()["dev"]["network"]["ssh_config_path"]
        self.assertNotEqual(first, second)
        # Another control plane: signed out there, and nothing of the first is left.
        self.call("microvm_manage", action="forward", name="dev", port=8000)
        open_port = self.machines.forwards[0].process
        self.settings(control_url="https://other.example.test", release=self.release)
        asked = len(self.calls())
        self.assertEqual(self.call("microvm_exec", name="dev", command="id")[1]["code"], "sign_in")
        self.assertEqual((self.mounts(), len(self.calls())), ({}, asked))
        self.assertIsNotNone(open_port.poll())
        self.sign_in()
        self.call("microvm_manage", action="ssh", name="dev")
        third = Path(self.mounts()["dev"]["network"]["ssh_config_path"])
        self.assertNotIn(str(third), (first, second))
        self.assertIn(str(self.machines.hbx.client), third.read_text())
        # Whoever runs ssh has another HOME; hbx still finds its own.
        line = third.read_text().split("ProxyCommand ")[1]
        subprocess.run(["sh", "-c", line], env={"PATH": os.environ["PATH"], "HOME": "/nonexistent"}, check=True)
        self.assertEqual(self.calls()[-1], ["ssh-proxy", "sbx-2"])

    def test_a_start_that_worked_stays_done_when_what_follows_fails(self) -> None:
        with mock.patch.object(server.subprocess, "run", side_effect=self.no_keygen(server.subprocess.run)):
            failed, answer = self.call("microvm_manage", action="start", name="dev")
        self.assertEqual((failed, answer["operation"]["id"]), (False, "op-3"))
        self.assertIn("not set up", answer["ssh"])
        with mock.patch.object(server, "MANAGE_SECONDS", 90):
            self.assertEqual(self.call("microvm_manage", action="start", name="dev")[1]["code"], "try_later")
        self.assertEqual([call[0] for call in self.calls()].count("start"), 1)

    @staticmethod
    def no_keygen(run):
        def refused(line, *more, **named):
            if line[0] == "ssh-keygen":
                raise FileNotFoundError("ssh-keygen")
            return run(line, *more, **named)
        return refused

    def test_an_interactive_program_is_typed_into_and_read_by_position(self) -> None:
        _, begun = self.call("microvm_pty", action="start", name="dev", command="read x; echo got $x; exit 3", wait_ms=0)
        _, answer = self.call("microvm_pty", action="write", session_id=begun["session_id"], data="tea", enter=True, wait_ms=5000)
        _, whole = self.call("microvm_pty_read", session_id=begun["session_id"], offset=0, wait_ms=0)
        self.assertEqual((answer["output"], whole["output"]), ("got tea\n", "got tea\n"))
        session = self.machines.terminals.get(begun["session_id"])
        with session.changed:
            session.changed.wait_for(lambda: session.ended, 5)
        self.assertEqual(session.summary()["ended"], {"state": "completed", "exit_code": 3, "error": ""})
        self.tell(refused=["terminal"])
        _, begun = self.call("microvm_pty", action="start", name="dev", command="id", wait_ms=5000)
        self.assertEqual((begun["ended"]["state"], begun.get("outcome")), ("refused", None))
        self.tell()
        # An answer that breaks off ends the session instead of keeping its place.
        _, begun = self.call("microvm_pty", action="start", name="dev", command="garbage", wait_ms=5000)
        self.assertEqual((begun["running"], begun["ended"]["state"], begun["outcome"]), (False, "unknown", "unknown"))

    def test_copying_stays_inside_the_shared_folder(self) -> None:
        shared = self.root / "home" / "vm-shared"
        shared.mkdir(parents=True)
        (self.root / "home" / "secret").write_text("login")
        (shared / "out").symlink_to(self.root / "home")
        for path in ("/home/secret", "/home/vm-shared/../secret", "/home/vm-shared/out/secret"):
            with self.assertRaises(hbx.HbxError, msg=path):
                self.machines.shared(path)
        (shared / "big").write_bytes(os.urandom(3000))
        for limit, sent in ((1000, 0), (4000, 1)):
            with mock.patch.object(server, "COPY_BYTES", limit), mock.patch.object(self.machines, "over_ssh") as over_ssh:
                self.call("microvm_manage", action="copy_in", name="dev", path="/home/vm-shared/big")
            self.assertEqual(over_ssh.call_count, sent)
        self.assertEqual(self.machines.shared("/home/vm-shared/a/b"), shared.resolve() / "a" / "b")

    def test_rebuild_refreshes_vm_known_hosts_without_touching_others_or_host(self) -> None:
        # Prepare a separate host ~/.ssh/known_hosts with the same [127.0.0.1]:2222 entry;
        # the plugin must NEVER read or modify the host user's ~/.ssh/known_hosts.
        fake_host_home = self.root / "host-home"
        host_kh = fake_host_home / ".ssh" / "known_hosts"
        host_kh.parent.mkdir(parents=True)
        host_kh_original = "[127.0.0.1]:2222 ssh-ed25519 AAAAHOSTUSERENTRY\n"
        host_kh.write_text(host_kh_original, encoding="utf-8")

        kh = self.machines.hbx.home / ".ssh" / "hbx" / "known_hosts"
        kh.parent.mkdir(parents=True, exist_ok=True)
        unrelated_entry = "[127.0.0.1]:2223 ssh-ed25519 AAAAOTHERVMKEY\n"
        other_alias_entry = "other-vm ssh-ed25519 AAAAOTHERALIASKEY\n"
        kh.write_text(unrelated_entry + other_alias_entry, encoding="utf-8")

        with mock.patch.dict(os.environ, {"HOME": str(fake_host_home)}):
            # 1. Initial VM creation pins key 1 and enforces StrictHostKeyChecking=yes + private known_hosts.
            self.tell(id="sbx-1", ssh_mode="known_hosts", ssh_port=2222, host_key="AAAAFIRSTVMKEY", strict_val="no")
            failed, answer = self.call("microvm_manage", action="create", name="dev")
            self.assertFalse(failed, answer)
            cfg1 = Path(self.mounts()["dev"]["network"]["ssh_config_path"])
            cfg1_text = cfg1.read_text(encoding="utf-8")
            self.assertIn("StrictHostKeyChecking yes", cfg1_text)
            self.assertNotIn("StrictHostKeyChecking no", cfg1_text)
            self.assertIn(f'UserKnownHostsFile "{kh.resolve()}"', cfg1_text)
            self.assertNotIn("/dev/null", cfg1_text)
            kh_after_create = kh.read_text(encoding="utf-8")
            self.assertIn("AAAAFIRSTVMKEY", kh_after_create)
            self.assertIn(unrelated_entry, kh_after_create)
            self.assertIn(other_alias_entry, kh_after_create)

            # 2. Deleting VM removes only this VM's known_hosts entry and keeps unrelated VMs intact.
            failed, answer = self.call("microvm_manage", action="delete", name="dev")
            self.assertFalse(failed, answer)
            kh_after_delete = kh.read_text(encoding="utf-8")
            self.assertNotIn("AAAAFIRSTVMKEY", kh_after_delete)
            self.assertIn(unrelated_entry, kh_after_delete)
            self.assertIn(other_alias_entry, kh_after_delete)

            # 3. Simulate an untracked stale entry (including comma-shared line & skip_if_present hbx behavior)
            #    before rebuilding the VM with a brand new ED25519 host key on the same [127.0.0.1]:2222.
            kh.write_text(
                unrelated_entry
                + "[127.0.0.1]:2222,keep-me-vm ssh-ed25519 AAAASTALESHARED\n"
                + "[127.0.0.1]:2222 ssh-ed25519 AAAASTALEOLDKEY\n",
                encoding="utf-8",
            )
            self.tell(
                id="sbx-2",
                ssh_mode="known_hosts",
                ssh_port=2222,
                host_key="AAAAREBUILTNEWKEY",
                kh_behavior="skip_if_present",
            )
            failed, answer = self.call("microvm_manage", action="create", name="dev")
            self.assertFalse(failed, answer)
            kh_after_rebuild = kh.read_text(encoding="utf-8")
            self.assertNotIn("AAAASTALEOLDKEY", kh_after_rebuild)
            self.assertIn("keep-me-vm ssh-ed25519 AAAASTALESHARED", kh_after_rebuild)
            self.assertNotIn("[127.0.0.1]:2222,keep-me-vm", kh_after_rebuild)
            self.assertIn("[127.0.0.1]:2222 ssh-ed25519 AAAAREBUILTNEWKEY", kh_after_rebuild)
            self.assertIn(unrelated_entry, kh_after_rebuild)

            # 4. Unsafe UserKnownHostsFile (/dev/null) or missing pinned key MUST be rejected
            #    (never publish a broken ssh_config pointing to an empty known_hosts).
            self.tell(id="sbx-2", ssh_mode="known_hosts", ssh_port=2222, host_key="AAAAREBUILTNEWKEY", kh_directive="/dev/null")
            failed, answer = self.call("microvm_manage", action="ssh", name="dev")
            self.assertTrue(failed, answer)
            self.assertIn("UserKnownHostsFile", answer["error"])
            # Existing working ssh_config and known_hosts must remain intact after refusal.
            cfg_kept = Path(self.mounts()["dev"]["network"]["ssh_config_path"]).read_text(encoding="utf-8")
            self.assertIn("StrictHostKeyChecking yes", cfg_kept)
            self.assertNotIn("/dev/null", cfg_kept)
            self.assertIn("AAAAREBUILTNEWKEY", kh.read_text(encoding="utf-8"))

            # Missing pinned host key on a fresh VM refuses instead of writing empty known_hosts.
            self.tell(id="sbx-3", ssh_mode="known_hosts", ssh_port=2299, omit_kh_write=True)
            failed, answer = self.call("microvm_manage", action="ssh", name="dev")
            self.assertTrue(failed, answer)
            self.assertIn("pinned host key missing", answer["error"])
            self.assertNotIn("ssh_config_path", self.mounts()["dev"]["network"])

        # Host user's ~/.ssh/known_hosts stayed byte-for-byte untouched.
        self.assertEqual(host_kh.read_text(encoding="utf-8"), host_kh_original)

    def test_known_hosts_rollback_active_port_protection_concurrency_delete_and_custom_path(self) -> None:
        kh = self.machines.hbx.home / ".ssh" / "hbx" / "known_hosts"

        # 1. Non-destructive refresh: ssh key add / ssh config failure preserves working config & key.
        self.tell(id="sbx-1", ssh_mode="known_hosts", ssh_port=2222, host_key="AAAAWORKINGKEY")
        failed, answer = self.call("microvm_manage", action="create", name="dev")
        self.assertFalse(failed, answer)
        working_cfg_path = Path(self.mounts()["dev"]["network"]["ssh_config_path"])
        working_cfg_text = working_cfg_path.read_text(encoding="utf-8")
        for refused in ("ssh_key_add", "ssh_config"):
            self.tell(id="sbx-1", ssh_mode="known_hosts", ssh_port=2222, host_key="AAAAWORKINGKEY", refused=[refused])
            failed, _ = self.call("microvm_manage", action="ssh", name="dev")
            self.assertTrue(failed, refused)
            self.assertEqual(working_cfg_path.read_text(encoding="utf-8"), working_cfg_text)
            self.assertIn("AAAAWORKINGKEY", kh.read_text(encoding="utf-8"))

        # 2. Port reuse across VMs: old dev used 2222, now active `build` uses 2222 and new `dev` uses 3333.
        #    Refreshing new `dev` must NOT delete `build`'s 2222 key and must clean old dev's obsolete dir.
        sandboxes = [
            {"id": "sbx-build", "name": "build", "node_id": "n1", "observed": "running", "desired": "running",
             "readiness": "ready", "resources": {"vcpu": 2, "memory_mib": 2048, "disk_gib": 4}},
            {"id": "sbx-dev2", "name": "dev", "node_id": "n1", "observed": "running", "desired": "running",
             "readiness": "ready", "resources": {"vcpu": 2, "memory_mib": 2048, "disk_gib": 4}},
        ]
        self.tell(
            sandboxes=sandboxes,
            ssh_by_box={
                "sbx-build": {"ssh_mode": "known_hosts", "ssh_port": 2222, "host_key": "AAAABUILDKEY2222"},
                "sbx-dev2": {"ssh_mode": "known_hosts", "ssh_port": 3333, "host_key": "AAAADEVNEWKEY3333"},
            },
        )
        failed, answer = self.call("microvm_manage", action="ssh", name="build")
        self.assertFalse(failed, answer)
        failed, answer = self.call("microvm_manage", action="ssh", name="dev")
        self.assertFalse(failed, answer)
        kh_text = kh.read_text(encoding="utf-8")
        self.assertIn("[127.0.0.1]:2222 ssh-ed25519 AAAABUILDKEY2222", kh_text)
        self.assertIn("[127.0.0.1]:3333 ssh-ed25519 AAAADEVNEWKEY3333", kh_text)
        self.assertFalse(working_cfg_path.parent.exists(), "obsolete old dev box dir should be cleaned up")

        # 3. Concurrent ssh_config calls for two VMs sharing known_hosts must not drop either key.
        self.tell(
            sandboxes=sandboxes,
            ssh_by_box={
                "sbx-build": {"ssh_mode": "known_hosts", "ssh_port": 2222, "host_key": "AAAABUILDCONCUR", "delay_ms": 80},
                "sbx-dev2": {"ssh_mode": "known_hosts", "ssh_port": 3333, "host_key": "AAAADEVCONCUR", "delay_ms": 80},
            },
        )
        results: dict[str, tuple[bool, dict]] = {}
        threads = [
            threading.Thread(target=lambda n=vm_name: results.__setitem__(n, self.call("microvm_manage", action="ssh", name=n)))
            for vm_name in ("build", "dev")
        ]
        for t in threads:
            t.start()
        for t in threads:
            t.join(timeout=15)
        self.assertFalse(results["build"][0], results["build"])
        self.assertFalse(results["dev"][0], results["dev"])
        kh_concur = kh.read_text(encoding="utf-8")
        self.assertIn("AAAABUILDCONCUR", kh_concur)
        self.assertIn("AAAADEVCONCUR", kh_concur)

        # 4. First-seen non-default confined known_hosts path (keys/known_hosts) with skip_if_present refreshes stale key.
        custom_kh = self.machines.hbx.home / "keys" / "known_hosts"
        custom_kh.parent.mkdir(parents=True, exist_ok=True)
        custom_kh.write_text(
            "[127.0.0.1]:4444 ssh-ed25519 AAAASTALECUSTOM\n"
            "[127.0.0.1]:5555 ssh-ed25519 AAAAOTHERCUSTOM\n",
            encoding="utf-8",
        )
        self.tell(
            sandboxes=sandboxes,
            ssh_by_box={
                "sbx-dev2": {
                    "ssh_mode": "known_hosts",
                    "ssh_port": 4444,
                    "host_key": "AAAANEWCUSTOMKEY",
                    "kh_file": str(custom_kh),
                    "kh_behavior": "skip_if_present",
                },
            },
        )
        failed, answer = self.call("microvm_manage", action="ssh", name="dev")
        self.assertFalse(failed, answer)
        custom_text = custom_kh.read_text(encoding="utf-8")
        self.assertNotIn("AAAASTALECUSTOM", custom_text)
        self.assertIn("[127.0.0.1]:4444 ssh-ed25519 AAAANEWCUSTOMKEY", custom_text)
        self.assertIn("[127.0.0.1]:5555 ssh-ed25519 AAAAOTHERCUSTOM", custom_text)

        # 5. do_delete local cleanup OSError keeps confirmed delete ok and still closes port forwards.
        failed, answer = self.call("microvm_manage", action="forward", name="dev", port=8000)
        self.assertFalse(failed, answer)
        open_fwd = self.machines.forwards[0].process
        with mock.patch.object(self.machines, "clear_vm_known_hosts", side_effect=OSError("disk readonly")):
            failed, answer = self.call("microvm_manage", action="delete", name="dev")
        self.assertFalse(failed, answer)
        self.assertNotEqual(answer.get("outcome"), "unknown")
        self.assertIn("disk readonly", answer.get("cleanup_note", ""))
        self.assertIsNotNone(open_fwd.poll(), "forward must still be closed even if local cleanup failed")


if __name__ == "__main__":
    unittest.main()
