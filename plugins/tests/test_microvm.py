"""python3 -m unittest plugins/tests/test_microvm.py

End-to-end unit and integration tests for the self-contained `plugins/microvm/` package:
- Real stdio MCP JSON-RPC protocol & read-only WebUI lens (#689)
- Pluggable local backends (Linux KVM, macOS HVF/vfkit, Android AVF/crosvm, QEMU-TCG fallback)
  and low-quota defaults for constrained hosts
- Persistent disks and disk snapshots; the versioned /work folder kept by LayerFS
- Self-managed images with HTTP Range resume, SHA-256 verification, and rollback
- WASM <-> MicroVM virtual network, user-mode NAT, runtime-configured host bridge,
  host-LAN isolation rules, and isolated per-VM SSH provisioning
- Bounded /home/vm-shared transfer directory boundary enforcement
- Truthful VM process lifecycle and SSH command execution receipts
"""

import errno
import hashlib
import http.server
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import threading
import time
import unittest
from pathlib import Path
from unittest import mock

PACKAGE = Path(__file__).resolve().parents[1] / "microvm"
sys.path.insert(0, str(PACKAGE))

import backends
import config
import images
import manager
import network
import probe
import server
import storage
import workspace

KNOWN_NODE_KINDS = {
    "section", "text", "markdown", "code", "table",
    "compare", "select", "form", "chart", "media", "actions",
}

FAKE_QEMU = """#!/usr/bin/python3
import json, signal, sys, time
running = True
def stop(*_):
    global running
    running = False
signal.signal(signal.SIGTERM, stop)
# Record argv next to console.log if present for assertion.
for i, arg in enumerate(sys.argv):
    if arg == "-chardev" and i + 1 < len(sys.argv) and "path=" in sys.argv[i + 1]:
        log_path = sys.argv[i + 1].split("path=", 1)[1]
        with open(log_path, "w", encoding="utf-8") as f:
            json.dump(sys.argv, f)
while running:
    time.sleep(0.05)
"""

FAKE_SSH = """#!/usr/bin/python3
import sys
command = sys.argv[-1]
log_path = sys.argv[sys.argv.index("-E") + 1]
with open(log_path, "a", encoding="utf-8") as log:
    if command == "refused":
        print("ssh: connect to host 127.0.0.1 port 22200: Connection refused", file=log)
        sys.exit(255)
    print("debug1: Sending command: " + command, file=log)
    if command == "lost":
        print("Connection to 127.0.0.1 closed by remote host.", file=log)
        sys.exit(255)
    if command == "long":
        print("begin" + "x" * 250000 + "end")
    else:
        print("vm-ok:" + command)
    print(sys.stdin.read(), file=sys.stderr, end="")
    print("debug1: client_input_channel_req: channel 0 rtype exit-status reply 0", file=log)
sys.exit(0 if command != "fail3" else 3)
"""


def _validate_lens_nodes(testcase: unittest.TestCase, nodes: list) -> None:
    seen = set()

    def walk(node: dict) -> None:
        nid = node.get("node_id", "")
        testcase.assertTrue(bool(nid), "empty node_id")
        testcase.assertNotIn(nid, seen, f"duplicate node_id {nid}")
        seen.add(nid)
        testcase.assertIn(node.get("kind"), KNOWN_NODE_KINDS)
        testcase.assertIsInstance(node.get("props"), dict)
        testcase.assertNotIn("action", node, "plugin lens page must not carry actions")
        for child in node.get("children", []):
            walk(child)

    testcase.assertIsInstance(nodes, list)
    testcase.assertGreater(len(nodes), 0)
    for item in nodes:
        walk(item)


class _ImageHTTPHandler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        srv = self.server
        body = srv.files.get(self.path)
        if body is None:
            self.send_response(404)
            self.end_headers()
            return
        rng = self.headers.get("Range")
        start = 0
        if rng and rng.startswith("bytes=") and rng.endswith("-"):
            start = int(rng[6:-1])
        srv.requests.append((self.path, rng))
        if start > 0:
            self.send_response(206)
            self.send_header("Content-Range", f"bytes {start}-{len(body) - 1}/{len(body)}")
        else:
            self.send_response(200)
        # Cut the first request halfway to exercise HTTP Range resume.
        if srv.cut_once:
            srv.cut_once = False
            chunk = body[start : start + max(1, (len(body) - start) // 2)]
        else:
            chunk = body[start:]
        self.send_header("Content-Length", str(len(body) - start))
        self.end_headers()
        self.wfile.write(chunk)

    def log_message(self, *_):
        pass


class MicroVmPluginTests(unittest.TestCase):
    def _make_shenko_tree(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name)
        (root / "home").mkdir()
        (root / "shenko.db").write_bytes(b"sqlite-secret")
        (root / "node.sqlite3").write_bytes(b"node-secret")
        plugin_data = root / "plugins" / "microvm" / "data"
        plugin_data.mkdir(parents=True)
        return root, plugin_data

    def test_manifest_mcp_stdio_and_lens_page(self):
        manifest = json.loads((PACKAGE / "plugin.json").read_text(encoding="utf-8"))
        self.assertEqual(manifest["schema"], "shenko.plugin.v1")
        self.assertEqual(manifest["id"], "microvm")
        self.assertEqual(manifest["provides"]["lens"], {"title": "MicroVM", "mcp_tool": "page"})
        cmds = {t["command"]["name"] for t in manifest["tools"]}
        self.assertIn("vm", cmds)
        self.assertIn("vm-ssh", cmds)
        self.assertIn("vm-status", cmds)
        for tool in manifest["tools"]:
            for req in tool["input_schema"].get("required", []):
                self.assertIn(f'"{req}"', tool["description"])

        _, plugin_data = self._make_shenko_tree()
        env = {
            "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
            "HOME": os.environ.get("HOME", "/tmp"),
            "SHENKO_PLUGIN_DATA": str(plugin_data),
        }
        proc = subprocess.Popen(
            [sys.executable, "-I", str(PACKAGE / "server.py")],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            env=env,
            text=True,
        )
        def _close_proc():
            proc.terminate()
            proc.wait(timeout=5)
            for s in (proc.stdin, proc.stdout, proc.stderr):
                if s is not None:
                    s.close()

        self.addCleanup(_close_proc)

        def rpc(req_id, method, params=None):
            msg = {"jsonrpc": "2.0", "id": req_id, "method": method}
            if params is not None:
                msg["params"] = params
            proc.stdin.write(json.dumps(msg) + "\n")
            proc.stdin.flush()
            return json.loads(proc.stdout.readline())

        init = rpc(1, "initialize", {})
        self.assertEqual(init["result"]["serverInfo"]["name"], "microvm")
        self.assertEqual(rpc(2, "ping")["result"], {})
        listed = {t["name"] for t in rpc(3, "tools/list")["result"]["tools"]}
        self.assertEqual(listed, {"microvm_status", "microvm_manage", "microvm_exec", "microvm_pty", "microvm_pty_read", "page"})

        status_resp = rpc(4, "tools/call", {"name": "microvm_status", "arguments": {}})
        self.assertFalse(status_resp["result"]["isError"])
        status_payload = json.loads(status_resp["result"]["content"][0]["text"])
        self.assertFalse(status_payload["host"]["external_hypervisor_required"])
        self.assertEqual(status_payload["shared_transfer_dir"]["wasm_guest_path"], "/home/vm-shared")

        for idx, locale in ((5, "zh-CN"), (6, "en-US")):
            page_resp = rpc(idx, "tools/call", {"name": "page", "arguments": {"locale": locale}})
            self.assertFalse(page_resp["result"]["isError"])
            nodes = page_resp["result"]["structuredContent"]["nodes"]
            _validate_lens_nodes(self, nodes)

    def test_pluggable_backends_acceleration_and_low_quota(self):
        _, plugin_data = self._make_shenko_tree()
        cfg = config.PluginConfig.load(plugin_data)

        # 1) Linux host where /dev/kvm exists but is inaccessible -> honest software_tcg fallback.
        linux_no_kvm_perm = {
            "os": "linux",
            "arch": "x86_64",
            "is_android": False,
            "hardware_virt": {"kind": "kvm", "present": True, "accessible": False, "reason": "permission denied"},
            "binaries": {"qemu-system-x86_64": "/usr/bin/qemu-system-x86_64"},
            "resources": {"cpu_count": 6, "mem_total_mib": 5863, "mem_available_mib": 5322, "disk_free_mib": 7900},
        }
        drv, sel = backends.select_backend(linux_no_kvm_perm, "auto")
        self.assertEqual(drv.name, "qemu-tcg")
        self.assertEqual(sel["acceleration"], "software_tcg")
        self.assertFalse(sel["hardware_accelerated"])

        # Low-quota defaults on a 6 vCPU / 5.8 GiB RAM / 7.9 GiB disk host stay safe (1 vCPU, 512 MiB, 2048 MiB).
        quota = config.recommend_quota(linux_no_kvm_perm["resources"], cfg)
        self.assertEqual(quota["vcpus"], 1)
        self.assertLessEqual(quota["memory_mib"], 512)
        self.assertLessEqual(quota["disk_mib"], 2048)

        # 2) Linux host with accessible KVM selects qemu-kvm.
        linux_kvm = {
            **linux_no_kvm_perm,
            "hardware_virt": {"kind": "kvm", "present": True, "accessible": True, "reason": "/dev/kvm rw"},
        }
        drv, sel = backends.select_backend(linux_kvm, "auto")
        self.assertEqual(drv.name, "qemu-kvm")
        self.assertEqual(sel["acceleration"], "kvm")
        self.assertTrue(sel["hardware_accelerated"])

        # 3) macOS arm64 with vfkit selects apple-vf (HVF) and honestly reports raw-disk-only (no qcow2 backing).
        macos_probe = {
            "os": "darwin",
            "arch": "aarch64",
            "is_android": False,
            "hardware_virt": {"kind": "hvf", "present": True, "accessible": True, "reason": "HVF"},
            "binaries": {"vfkit": "/opt/homebrew/bin/vfkit"},
            "resources": {"cpu_count": 8, "mem_total_mib": 16384, "mem_available_mib": 10000, "disk_free_mib": 50000},
        }
        drv, sel = backends.select_backend(macos_probe, "auto")
        self.assertEqual(drv.name, "apple-vf")
        self.assertEqual(sel["acceleration"], "hvf")
        self.assertFalse(drv.supports_qcow2_disk(macos_probe))

        macos_qemu_hvf = {
            **macos_probe,
            "binaries": {"qemu-system-aarch64": "/opt/homebrew/bin/qemu-system-aarch64"},
        }
        drv_hvf, _ = backends.select_backend(macos_qemu_hvf, "auto")
        self.assertEqual(drv_hvf.name, "apple-vf")
        self.assertTrue(drv_hvf.supports_qcow2_disk(macos_qemu_hvf))

        # 4) Android aarch64 phone selects android-avf (AVF / pKVM), or software TCG if AVF missing.
        android_avf = {
            "os": "linux",
            "arch": "aarch64",
            "is_android": True,
            "hardware_virt": {"kind": "avf", "present": True, "accessible": True, "reason": "AVF"},
            "binaries": {"vm": "/apex/com.android.virt/bin/vm"},
            "resources": {"cpu_count": 8, "mem_total_mib": 8192, "mem_available_mib": 3500, "disk_free_mib": 12000},
        }
        drv, sel = backends.select_backend(android_avf, "auto")
        self.assertEqual(drv.name, "android-avf")
        self.assertEqual(sel["acceleration"], "avf")

        android_tcg = {
            **android_avf,
            "hardware_virt": {"kind": "none", "present": False, "accessible": False, "reason": "no avf"},
            "binaries": {"qemu-system-aarch64": "/data/data/com.termux/files/usr/bin/qemu-system-aarch64"},
        }
        drv, sel = backends.select_backend(android_tcg, "auto")
        self.assertEqual(drv.name, "qemu-tcg")
        self.assertEqual(sel["acceleration"], "software_tcg")

    @unittest.skipUnless(shutil.which("qemu-img"), "needs qemu-img")
    def test_disk_modes_and_snapshots(self):
        _, plugin_data = self._make_shenko_tree()
        store = storage.VMStorage(plugin_data / "storage")

        plain = store.provision("plain", storage_mode="persistent", disk_mib=256)
        self.assertFalse(plain["rollback_supported"])
        for refused in (lambda: store.snapshot("plain"), lambda: store.rollback("plain", "snap-base")):
            with self.assertRaises(storage.StorageError):
                refused()

        def put(text):
            disk = store.inspect("layers")["disk_path"]
            subprocess.run(["qemu-io", "-c", f"write -P {text} 0 4k", disk], check=True, capture_output=True)

        def holds(text):
            disk = store.inspect("layers")["disk_path"]
            said = subprocess.run(["qemu-io", "-c", f"read -P {text} 0 4k", disk], capture_output=True, text=True)
            return "Pattern verification failed" not in said.stdout

        # A small image gets the disk size that was asked for.
        image = plugin_data / "small.raw"
        image.write_bytes(b"\0" * (1 << 20))
        base = {"path": str(image), "sha256": "a" * 64, "format": "raw", "id": "small"}
        store.provision("layers", storage_mode="snapshot", disk_mib=256, base_image=base)
        def size():
            disk = store.inspect("layers")["disk_path"]
            info = subprocess.run(["qemu-img", "info", "--output=json", disk], check=True, capture_output=True)
            return json.loads(info.stdout)["virtual-size"]

        self.assertEqual(size(), 256 << 20)

        put(1)
        first = store.snapshot("layers", "one")["snapshot"]["id"]
        put(2)
        second = store.snapshot("layers", "two")["snapshot"]["id"]
        put(3)
        self.assertEqual(store.rollback("layers", first)["rolled_back_from"], second)
        self.assertTrue(holds(1))
        # What came later stays reachable.
        store.rollback("layers", second)
        self.assertTrue(holds(2))
        store.rollback("layers", "snap-base")
        self.assertEqual(size(), 256 << 20)
        # A disk made when these layers had another name.
        path = store._meta_path("layers")
        path.write_text(path.read_text().replace('"snapshot"', '"layerfs"'))
        self.assertEqual(store.list_snapshots("layers")["storage_mode"], "snapshot")
        self.assertEqual(store.inspect("layers")["storage_mode"], "snapshot")

    def test_work_engine_is_installed_only_with_the_pinned_digest(self):
        _, plugin_data = self._make_shenko_tree()
        served = plugin_data / "served"
        served.mkdir()

        def pack(name, files):
            with tarfile.open(served / name, "w:gz") as archive:
                for path, data in files.items():
                    entry = tarfile.TarInfo(path)
                    entry.size, entry.mode = len(data), 0o755
                    archive.addfile(entry, io.BytesIO(data))
            return hashlib.sha256((served / name).read_bytes()).hexdigest()

        arch = {"arm64": "aarch64", "amd64": "x86_64"}.get(os.uname().machine, os.uname().machine)
        program, bundle = f"layerfs-v9-linux-{arch}.tar.gz", f"layerfs-v9-bundle-linux-{arch}.tar.gz"
        digests = {
            program: pack(program, {"bin/layerfs": b"#!/bin/sh\necho 9\n"}),
            bundle: pack(bundle, {"bundle/worker": b"w", f"bundle/{workspace.LEFT_OUT}": b"big"}),
        }
        release = {"version": "9", "url": served.as_uri(), "sha256": {**digests, bundle: "0" * 64}}
        with mock.patch.object(workspace.Workspaces, "unsupported", return_value=None):
            works = workspace.Workspaces(plugin_data, release)
            with self.assertRaisesRegex(workspace.WorkspaceError, "pinned SHA-256"):
                works.begin_install()
            self.assertFalse(works.installed())
            self.assertIn("pinned SHA-256", works.status()["last_error"])
            release["sha256"] = digests
            self.assertEqual(works.begin_install()["outcome"], "installed")
            self.assertEqual(works.install()["outcome"], "already_installed")
        self.assertEqual([p.name for p in (works.engines / "9" / "bundle").iterdir()], ["worker"])

    @unittest.skipUnless(os.environ.get("SHENKO_TEST_LAYERFS"), "SHENKO_TEST_LAYERFS names an unpacked release")
    def test_work_folder_versions_with_the_real_engine(self):
        # A path as long as the subject's own, because sockets go below it.
        base = Path(tempfile.mkdtemp(prefix="w", dir=Path.home()))
        self.addCleanup(shutil.rmtree, base, ignore_errors=True)
        works = workspace.Workspaces(base / ".local/share/shenko-pupu/plugins/microvm/data")
        works.engines.mkdir(parents=True)
        (works.engines / works.release["version"]).symlink_to(os.environ["SHENKO_TEST_LAYERFS"])
        tree = works.attach("box") / "tree"
        self.addCleanup(lambda: works._mounted("box") and works._run("workspace", "unmount", works._mount_name("box"), "--discard"))
        self.assertEqual(works.attach("box") / "tree", tree)
        (tree / "a").write_text("one")
        first = works.commit("box", "first")
        self.assertTrue(first["changed"])
        self.assertFalse(works.commit("box")["changed"])
        (tree / "a").write_text("two")
        (tree / "b").write_text("new")
        self.assertEqual(len(works.changes("box", first["commit"])["changes"]), 2)

        # An open file keeps the folder where it is, and nothing is lost.
        with open(tree / "a", encoding="utf-8"):
            with self.assertRaisesRegex(workspace.WorkspaceError, "still open"):
                works.rollback("box", first["commit"])
            self.assertEqual((tree / "a").read_text(), "two")
        back = works.rollback("box", first["commit"])
        self.assertEqual(sorted(p.name for p in tree.iterdir()), ["a"])
        self.assertEqual((tree / "a").read_text(), "one")
        # What was there before the rollback is still in the history.
        works.rollback("box", back["before"])
        self.assertEqual((tree / "a").read_text(), "two")

        # The engine's process ends under a running VM: the next save brings it back.
        subprocess.run(["pkill", "-9", "-f", str(works.root)], check=False)
        time.sleep(1)
        works.commit_regular("box", True)
        self.assertEqual(works.status("box")["last_error"], None)
        self.assertEqual((tree / "a").read_text(), "two")
        # A rollback whose mount fails leaves the content where it was.
        mount = works._mount

        def broken(vm, branch):
            if branch != "b1" and branch != works._known(vm)["branch"]:
                raise workspace.WorkspaceError("no mount today")
            mount(vm, branch)

        with mock.patch.object(works, "_mount", broken), self.assertRaisesRegex(workspace.WorkspaceError, "as it was"):
            works.rollback("box", first["commit"])
        works.commit_regular("box", True)
        self.assertEqual((tree / "a").read_text(), "two")

        # It ends after the switch and before the new branch is written down.
        write = workspace.write_json

        def full(path, state):
            if state["box"]["branch"] != works._load()["box"]["branch"]:
                raise OSError(errno.ENOSPC, "disk full")
            write(path, state)

        with mock.patch.object(workspace, "write_json", full), self.assertRaises(OSError):
            works.rollback("box", first["commit"])
        works.commit_regular("box", True)
        self.assertEqual((works.status("box")["last_error"], (tree / "a").read_text()), (None, "one"))
        works.rollback("box", back["before"])
        self.assertEqual((tree / "a").read_text(), "two")

        works.detach("box")
        works.commit_regular("box", True)  # an old look at the VM does not bring it back after a stop
        self.assertFalse(works._mounted("box"))
        # The VM starts without the folder: a later save must not hide that.
        with mock.patch.object(works, "_mount", side_effect=workspace.WorkspaceError("no mount")):
            with self.assertRaises(workspace.WorkspaceError):
                works.attach("box")
        works.commit_regular("box", True)
        self.assertFalse(works._mounted("box"))
        self.assertFalse(works.status("box")["attached"])
        works.attach("box")
        self.assertEqual((tree / "b").read_text(), "new")

        # The VM ends by itself: its last changes are saved, and old saves stay in reach.
        (tree / "a").write_text("good")
        works.commit_regular("box", True)
        self.assertFalse(works.commit("box", "named")["changed"])  # the label is kept all the same
        with mock.patch.object(workspace, "HISTORY_ROWS", 2):
            for text in "xyz":
                (tree / "a").write_text(text)
                works.commit_regular("box", False)
            now = next(b for b in works.history("box")["branches"] if b["current"])
            self.assertEqual(len(now["commits"]), 2)
            self.assertEqual([item["label"] for item in now["older_labelled"]], ["named"])
            older = works.history("box", now["older"])["branches"]
            self.assertEqual([branch["branch"] for branch in older], [now["branch"]])
            self.assertEqual(older[0]["commits"][0]["commit"], now["older"])
        # A mount that can't be cleared is one VM's error, and the loop goes on.
        with mock.patch.object(workspace.os, "statvfs", side_effect=OSError(errno.ENOTCONN, "gone")), \
                mock.patch.object(workspace.subprocess, "run", side_effect=subprocess.TimeoutExpired("fusermount3", 30)):
            works.commit_regular("box", True)
        self.assertIn("could not be cleared", works.status("box")["last_error"])
        self.assertEqual(works.delete("box")["outcome"], "deleted")
        works.compact_when_due()  # not possible yet, and that is no failure
        self.assertTrue((works.root / "compact-due").exists())

    def test_self_managed_images_resume_sha256_and_rollback(self):
        _, plugin_data = self._make_shenko_tree()
        srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _ImageHTTPHandler)
        v1_bytes = b"ALPINE-V1-IMAGE" * 4096
        v2_bytes = b"ALPINE-V2-IMAGE" * 4096
        v1_sha = hashlib.sha256(v1_bytes).hexdigest()
        v2_sha = hashlib.sha256(v2_bytes).hexdigest()
        srv.files = {"/v1.qcow2": v1_bytes, "/v2.qcow2": v2_bytes}
        srv.requests = []
        srv.cut_once = True
        threading.Thread(target=srv.serve_forever, daemon=True).start()
        self.addCleanup(srv.server_close)
        self.addCleanup(srv.shutdown)
        base = f"http://127.0.0.1:{srv.server_port}"

        img_store = images.ImageStore(plugin_data, spare_bytes=0)

        # Reject path traversal and non-allowlisted disk formats without touching outside directories.
        outside_canary = plugin_data / "images" / "escape" / "keep"
        outside_canary.mkdir(parents=True, exist_ok=True)
        (outside_canary / "sentinel.txt").write_text("do-not-delete", encoding="utf-8")

        for bad_kwargs in (
            {"image_id": "../escape", "url": f"{base}/v1.qcow2", "sha256": v1_sha},
            {"image_id": "/tmp/escape", "url": f"{base}/v1.qcow2", "sha256": v1_sha},
            {"image_id": "a/b", "url": f"{base}/v1.qcow2", "sha256": v1_sha},
            {"image_id": "alpine-test", "url": f"{base}/v1.qcow2", "sha256": v1_sha, "version": "../../x"},
            {"image_id": "alpine-test", "url": f"{base}/v1.qcow2", "sha256": v1_sha, "version": "../escape"},
            {"image_id": "alpine-test", "url": f"{base}/v1.qcow2", "sha256": v1_sha, "disk_format": "vmdk"},
            {"image_id": "alpine-test", "url": f"{base}/v1.qcow2", "sha256": v1_sha, "disk_format": "raw/../../x"},
        ):
            with self.assertRaises(images.ImageError, msg=f"should reject {bad_kwargs}"):
                img_store.pull(**bad_kwargs)
        for bad_id in ("../escape", "/tmp/escape", "a/b"):
            with self.assertRaises(images.ImageError):
                img_store.rollback(bad_id)
            with self.assertRaises(images.ImageError):
                img_store.get_installed(bad_id)
        self.assertTrue((outside_canary / "sentinel.txt").is_file())

        # Reject missing or mismatched SHA-256.
        with self.assertRaises(images.ImageError):
            img_store.pull(image_id="alpine-test", url=f"{base}/v1.qcow2", sha256="0" * 64)

        # Pull v1 with mid-download cut -> resumes via Range header and verifies SHA-256.
        srv.cut_once = True
        r1 = img_store.pull(image_id="alpine-test", url=f"{base}/v1.qcow2", sha256=v1_sha, version="1.0")
        self.assertEqual(r1["outcome"], "installed")
        self.assertTrue(any(rng and rng.startswith("bytes=") for _, rng in srv.requests))

        # Pull v2 -> keeps v1 as previous for rollback.
        r2 = img_store.pull(image_id="alpine-test", url=f"{base}/v2.qcow2", sha256=v2_sha, version="2.0")
        self.assertEqual(r2["outcome"], "installed")
        self.assertEqual(r2["previous"]["sha256"], v1_sha)

        # Rollback restores v1 after re-verifying SHA-256.
        rb = img_store.rollback("alpine-test")
        self.assertEqual(rb["image"]["sha256"], v1_sha)
        self.assertEqual(rb["previous"]["sha256"], v2_sha)

    def test_virtual_network_uplinks_and_isolated_wasm_ssh(self):
        shenko_root, plugin_data = self._make_shenko_tree()
        cfg = config.PluginConfig.load(plugin_data)
        net = network.VirtualNetworkManager(cfg)

        # 1) Default portable user_nat with host-LAN anti-leakage + isolated per-VM SSH keys.
        plan = net.provision_vm_network(
            vm_name="devbox",
            network_mode="user_nat",
            bridge=None,
            used_ports=set(),
        )
        self.assertTrue(plan["outside_network"])
        self.assertTrue(plan["rootless_portable"])
        self.assertTrue(plan["block_host_lan"])
        self.assertEqual(plan["host_lan_enforcement"], "guest_firewall_best_effort")
        self.assertIn("best-effort", plan["host_lan_note"].lower())
        self.assertEqual(plan["ssh_host"], "127.0.0.1")
        self.assertEqual(os.stat(plan["ssh_private_key_path"]).st_mode & 0o777, 0o600)

        # Cloud-init seeds authorized_keys, pinned host key, /shared mount, and host-LAN nftables guard.
        user_data = (Path(plan["seed_dir"]) / "user-data").read_text(encoding="utf-8")
        self.assertIn(plan["ssh_public_key"], user_data)
        self.assertIn("mount_share shenko_home", user_data)
        self.assertIn("10.0.0.0/8", user_data)
        self.assertIn("100.64.0.0/10", user_data)

        # known_hosts pins the exact guest host key (no TOFU).
        kh = Path(plan["known_hosts_path"]).read_text(encoding="utf-8")
        self.assertIn(f"[127.0.0.1]:{plan['ssh_host_port']} {plan['ssh_host_public_key']}", kh)

        info = net.build_ssh_info("devbox", plan)
        self.assertFalse(info["ssh_wasi_connection"]["key_exported"])
        self.assertIsNone(info["ssh_wasi_connection"]["private_key"])
        self.assertEqual(info["wasi_exec_network_grant"]["host"], "127.0.0.1")
        self.assertEqual(info["wasi_exec_network_grant"]["port"], plan["ssh_host_port"])
        self.assertEqual(info["ssh_wasi_connection"]["host_public_key"], plan["ssh_host_public_key"])
        self.assertIn(str(plugin_data / "ssh" / "ssh_config"), info["ssh_hosts_include_line"])

        # 2) host_bridge mode refuses unconfigured or nonexistent link, accepts real link (e.g. loopback `lo`).
        with self.assertRaises(network.NetworkError):
            net.provision_vm_network(vm_name="badbr", network_mode="host_bridge", bridge="nonexistent-br99", used_ports=set())
        if Path("/sys/class/net/lo").exists():
            br_plan = net.provision_vm_network(vm_name="bridged", network_mode="host_bridge", bridge="lo", used_ports={plan["ssh_host_port"]})
            self.assertEqual(br_plan["bridge"], "lo")
            self.assertTrue(br_plan["outside_network"])
            self.assertNotEqual(br_plan["ssh_host_port"], plan["ssh_host_port"])

    def test_bounded_shared_transfer_mount_isolation(self):
        shenko_root, plugin_data = self._make_shenko_tree()
        cfg = config.PluginConfig.load(plugin_data)

        # Default inside a Shenko data_dir resolves cleanly to <data_dir>/home/vm-shared.
        shared = config.resolve_shared_dir(cfg)
        self.assertEqual(Path(shared["host_path"]), (shenko_root / "home" / "vm-shared").resolve())
        self.assertEqual(shared["wasm_guest_path"], "/home/vm-shared")
        self.assertEqual(shared["vm_guest_path"], "/shared")

        # Broad/secret/database targets are strictly refused.
        for bad in (
            Path("/"),
            shenko_root,
            shenko_root / "home",
            shenko_root / "home" / ".ssh",
            shenko_root / "cas",
            shenko_root / "plugins",
        ):
            bad_cfg = config.PluginConfig(data_dir=plugin_data, shared_dir=bad)
            with self.assertRaises(config.ConfigError, msg=f"should refuse {bad}"):
                config.resolve_shared_dir(bad_cfg)

    def test_vm_lifecycle_and_truthful_ssh_exec(self):
        _, plugin_data = self._make_shenko_tree()
        bin_dir = plugin_data / "bin"
        bin_dir.mkdir(parents=True)
        arch = probe.normalize_arch()
        fake_qemu = bin_dir / f"qemu-system-{arch}"
        fake_qemu.write_text(FAKE_QEMU, encoding="utf-8")
        fake_qemu.chmod(0o755)
        fake_ssh = bin_dir / "ssh"
        fake_ssh.write_text(FAKE_SSH, encoding="utf-8")
        fake_ssh.chmod(0o755)

        with mock.patch.dict(os.environ, {"PATH": f"{bin_dir}:{os.environ.get('PATH', '')}"}):
            mgr = manager.MicroVmManager(plugin_data)
            created = mgr.manage({
                "action": "create",
                "name": "trial",
                "storage_mode": "persistent",
                "network_mode": "user_nat",
                "backend": "qemu-tcg",
                "vcpus": 1,
                "memory_mib": 256,
                "disk_mib": 256,
            })
            self.assertEqual(created["outcome"], "created")
            self.assertEqual(created["vm"]["host_lan_enforcement"], "guest_firewall_best_effort")
            self.assertFalse(created["vm"]["rollback_supported"])
            self.assertFalse(created["vm"]["work"]["versioned"])

            work = plugin_data / "work-share"
            with mock.patch.object(mgr.workspaces, "installed", return_value=True), \
                    mock.patch.object(mgr.workspaces, "attach", return_value=work):
                started = mgr.manage({"action": "start", "name": "trial"})
            self.assertEqual(started["outcome"], "started")
            self.assertEqual(started["vm"]["state"], "running")
            self.assertEqual(started["vm"]["acceleration"], "software_tcg")

            # 默认传输目录随家园一次挂入，SSH 仍绑定到回环。
            console_log = plugin_data / "runtime" / "trial" / "console.log"
            argv = json.loads(console_log.read_text(encoding="utf-8"))
            self.assertTrue(any("mount_tag=shenko_home" in a for a in argv))
            self.assertFalse(any("mount_tag=shenko_shared" in a for a in argv))
            self.assertTrue(any("mount_tag=shenko_work" in a for a in argv))
            self.assertTrue(any(f"path={work}," in a for a in argv))
            self.assertTrue(any("hostfwd=tcp:127.0.0.1:" in a for a in argv))
            self.assertFalse(any("0.0.0.0" in a for a in argv))

            # Calling start again is idempotent (and does not deadlock on vms.lock).
            again = mgr.manage({"action": "start", "name": "trial"})
            self.assertEqual(again["outcome"], "already_running")

            # A running VM keeps its /work, whatever the mount looks like.
            with mock.patch.object(mgr.workspaces, "delete") as gone, self.assertRaisesRegex(manager.MicroVmError, "stop it first"):
                mgr.manage({"action": "work_delete", "name": "trial"})
            gone.assert_not_called()

            # Truthful SSH execution receipts: refused, lost (unknown), exited, and bounded long output.
            refused = mgr.exec_ssh({"name": "trial", "command": "refused"})
            lost = mgr.exec_ssh({"name": "trial", "command": "lost"})
            ok = mgr.exec_ssh({"name": "trial", "command": "uname", "stdin": "hi"})
            fail3 = mgr.exec_ssh({"name": "trial", "command": "fail3"})
            long_out = mgr.exec_ssh({"name": "trial", "command": "long"})

            self.assertEqual(refused["ended"], "not_connected")
            self.assertIsNone(refused["exit_code"])
            self.assertEqual(lost["ended"], "connection_lost")
            self.assertIsNone(lost["exit_code"])
            self.assertEqual((ok["ended"], ok["exit_code"], ok["stderr"]), ("exited", 0, "hi"))
            self.assertEqual((fail3["ended"], fail3["exit_code"]), ("exited", 3))
            self.assertIn("bytes left out", long_out["stdout"])
            self.assertLess(len(json.dumps(long_out)), manager.ANSWER_BYTES)

            # Lens page renders the live VM and recent activity cleanly without actions.
            page = server.render_page(mgr, {"locale": "en-US"})
            _validate_lens_nodes(self, page["nodes"])

            # Stop, then destroy (shared transfer dir stays intact).
            stopped = mgr.manage({"action": "stop", "name": "trial"})
            self.assertEqual(stopped["outcome"], "stopped")
            destroyed = mgr.manage({"action": "destroy", "name": "trial"})
            self.assertEqual(destroyed["outcome"], "destroyed")
            self.assertTrue(Path(created["vm"]["shared_mount"]["host_path"]).is_dir())

    def test_quota_safety_caps_prevent_host_oom(self):
        _, plugin_data = self._make_shenko_tree()
        bin_dir = plugin_data / "bin"
        bin_dir.mkdir(parents=True)
        arch = probe.normalize_arch()
        fake_qemu = bin_dir / f"qemu-system-{arch}"
        fake_qemu.write_text(FAKE_QEMU, encoding="utf-8")
        fake_qemu.chmod(0o755)

        constrained_probe = {
            "os": "linux",
            "arch": arch,
            "is_android": False,
            "hardware_virt": {"kind": "kvm", "present": True, "accessible": False, "reason": "no rw"},
            "binaries": {f"qemu-system-{arch}": str(fake_qemu), "ssh-keygen": "/usr/bin/ssh-keygen"},
            "resources": {
                "cpu_count": 6,
                "mem_total_mib": 5863,
                "mem_available_mib": 3000,
                "disk_total_mib": 37000,
                "disk_free_mib": 4000,
            },
            "external_hypervisor_required": False,
        }

        with mock.patch.object(manager, "probe_host", return_value=constrained_probe):
            mgr = manager.MicroVmManager(plugin_data)

            # Oversized memory_mib (exceeds 3000 - 1024 = 1976 MiB), vcpus (> 5), and disk_mib (> 4000 - 1536 = 2464).
            with self.assertRaises(manager.MicroVmError):
                mgr.manage({"action": "create", "name": "oom-vm", "memory_mib": 32768, "vcpus": 1, "disk_mib": 512})
            with self.assertRaises(manager.MicroVmError):
                mgr.manage({"action": "create", "name": "cpu-vm", "memory_mib": 512, "vcpus": 6, "disk_mib": 512})
            with self.assertRaises(manager.MicroVmError):
                mgr.manage({"action": "create", "name": "disk-vm", "memory_mib": 512, "vcpus": 1, "disk_mib": 3500})

            # Two 1200 MiB VMs can each fit individually (1200 <= 1976), but starting the second
            # while the first is running exceeds cumulative safe RAM (1976 - 1200 = 776 < 1200).
            mgr.manage({"action": "create", "name": "vm-a", "memory_mib": 1200, "vcpus": 1, "disk_mib": 512, "backend": "qemu-tcg"})
            mgr.manage({"action": "create", "name": "vm-b", "memory_mib": 1200, "vcpus": 1, "disk_mib": 512, "backend": "qemu-tcg"})
            try:
                started_a = mgr.manage({"action": "start", "name": "vm-a"})
                self.assertEqual(started_a["outcome"], "started")
                with self.assertRaises(manager.MicroVmError):
                    mgr.manage({"action": "start", "name": "vm-b"})
            finally:
                mgr.manage({"action": "stop", "name": "vm-a", "force": True})

            # Explicit config.json max_memory_mib cap is also enforced.
            config.write_json(plugin_data / "config.json", {"max_memory_mib": 512})
            mgr.refresh_probe()
            with self.assertRaises(manager.MicroVmError):
                mgr.manage({"action": "create", "name": "cap-vm", "memory_mib": 768, "vcpus": 1, "disk_mib": 512})

    def test_interactive_background_pty_oauth_flow_ring_buffer_and_cleanup(self):
        """Interactive background PTY: mock OAuth CLI, streaming read, write, signal, ring buffer & cleanup."""
        _, plugin_data = self._make_shenko_tree()
        bin_dir = plugin_data / "bin"
        bin_dir.mkdir(parents=True)
        arch = probe.normalize_arch()
        fake_qemu = bin_dir / f"qemu-system-{arch}"
        fake_qemu.write_text(FAKE_QEMU, encoding="utf-8")
        fake_qemu.chmod(0o755)

        fake_pty_ssh = bin_dir / "ssh"
        fake_pty_ssh.write_text(
            """#!/usr/bin/python3
import os, signal, sys, time
# Confined SSH must always pass -F <ssh_config> and -tt for PTY sessions.
assert "-F" in sys.argv and "-tt" in sys.argv, f"missing confined flags: {sys.argv}"
cmd = sys.argv[-1]
if cmd == "agently-cli auth login":
    print("Open this URL to authorize: https://auth.example.test/oauth?code=DEMO-4860", flush=True)
    line = sys.stdin.readline().strip()
    print(f"Authorization complete ({line}): token saved.", flush=True)
    sys.exit(0)
if cmd == "flood":
    for i in range(200):
        print(f"LINE-{i:04d}-" + ("A" * 40), flush=True)
    sys.exit(0)
if cmd == "hang":
    caught = []
    def on_int(*_):
        print("CAUGHT_SIGINT", flush=True)
        sys.exit(130)
    signal.signal(signal.SIGINT, on_int)
    print("READY_TO_WAIT", flush=True)
    while True:
        time.sleep(0.05)
print("UNKNOWN:" + cmd, flush=True)
sys.exit(1)
""",
            encoding="utf-8",
        )
        fake_pty_ssh.chmod(0o755)

        with mock.patch.dict(os.environ, {"PATH": f"{bin_dir}:{os.environ.get('PATH', '')}"}):
            mgr = manager.MicroVmManager(plugin_data)
            self.addCleanup(mgr.shutdown)
            created = mgr.manage({
                "action": "create",
                "name": "ptybox",
                "storage_mode": "persistent",
                "network_mode": "user_nat",
                "backend": "qemu-tcg",
                "vcpus": 1,
                "memory_mib": 256,
                "disk_mib": 256,
            })
            # Verify MCP HTTP loopback forwarded port is allocated alongside SSH.
            net_info = mgr.network_info("ptybox")["network"]
            self.assertEqual(net_info["mcp_host"], "127.0.0.1")
            self.assertGreaterEqual(net_info["mcp_host_port"], 23200)
            self.assertTrue(any(fp["purpose"] == "mcp_http" for fp in net_info["forwarded_ports"]))

            # Nonexistent VM must be rejected (zero host execution).
            with self.assertRaises(manager.MicroVmError):
                mgr.pty_action({"action": "pty_start", "name": "no-such-vm", "command": "agently-cli auth login"})

            # 1) Start mock interactive OAuth CLI and read OAuth URL immediately while still running!
            started = mgr.pty_action({
                "action": "pty_start",
                "name": "ptybox",
                "command": "agently-cli auth login",
                "initial_wait_ms": 1500,
            })
            sid = started["session_id"]
            self.assertTrue(started["running"], f"expected live OAuth process: {started}")
            self.assertIsNone(started["exit_code"])
            self.assertIn("https://auth.example.test/oauth?code=DEMO-4860", started["output"])
            cursor = started["next_offset"]
            self.assertGreater(cursor, 0)

            # Read-only lens & pty_list show the running session with zero actions.
            listed = mgr.pty_read_only({})
            self.assertEqual(listed["running_count"], 1)
            self.assertEqual(listed["sessions"][0]["session_id"], sid)
            page = server.render_page(mgr, {"locale": "en-US"})
            _validate_lens_nodes(self, page["nodes"])
            self.assertIn(sid, json.dumps(page))

            # Simulate user completing OAuth -> send confirmation via pty_write, observe incremental output & exit 0.
            wrote = mgr.pty_action({
                "action": "pty_write",
                "session_id": sid,
                "data": "approved",
                "append_newline": True,
            })
            self.assertGreater(wrote["written_bytes"], 0)

            combined = ""
            final_snap = mgr.pty_read_only({"session_id": sid, "offset": cursor, "wait_ms": 3000})
            combined += final_snap["output"]
            for _ in range(10):
                if not final_snap["running"]:
                    break
                final_snap = mgr.pty_read_only({"session_id": sid, "offset": final_snap["next_offset"], "wait_ms": 1000})
                combined += final_snap["output"]
            self.assertIn("Authorization complete", combined)
            self.assertIn("token saved.", combined)
            self.assertFalse(final_snap["running"])
            self.assertEqual(final_snap["exit_code"], 0)

            # 2) Bounded ring buffer truncation & incremental cursor correctness.
            import pty_sessions
            small_pty = pty_sessions.PtySessionManager(max_buffer_bytes=2048, exited_retention_secs=60)
            self.addCleanup(small_pty.shutdown)
            mgr.pty.shutdown()
            mgr.pty = small_pty

            flood = mgr.pty_action({
                "action": "pty_start",
                "name": "ptybox",
                "command": "flood",
                "initial_wait_ms": 2000,
            })
            flood_sid = flood["session_id"]
            # Wait for flood process to exit completely.
            snap = mgr.pty_read_only({"session_id": flood_sid, "offset": 0, "wait_ms": 2000})
            while snap["running"]:
                snap = mgr.pty_read_only({"session_id": flood_sid, "offset": snap["next_offset"], "wait_ms": 500})
            full_check = mgr.pty_read_only({"session_id": flood_sid, "offset": 0})
            self.assertTrue(full_check["truncated"])
            self.assertGreater(full_check["base_offset"], 0)
            self.assertGreater(full_check["dropped_bytes"], 0)
            self.assertLessEqual(full_check["total_bytes"] - full_check["base_offset"], 2048)

            # 3) Signal (SIGINT) & stop cleanup.
            hang = mgr.pty_action({
                "action": "pty_start",
                "name": "ptybox",
                "command": "hang",
                "initial_wait_ms": 1500,
            })
            hang_sid = hang["session_id"]
            self.assertTrue(hang["running"])
            self.assertIn("READY_TO_WAIT", hang["output"])
            sig = mgr.pty_action({"action": "pty_signal", "session_id": hang_sid, "signal": "SIGINT"})
            self.assertTrue(sig["delivered"])
            sig_out = ""
            after_sig = mgr.pty_read_only({"session_id": hang_sid, "offset": hang["next_offset"], "wait_ms": 2000})
            sig_out += after_sig["output"]
            for _ in range(10):
                if not after_sig["running"]:
                    break
                after_sig = mgr.pty_read_only({"session_id": hang_sid, "offset": after_sig["next_offset"], "wait_ms": 500})
                sig_out += after_sig["output"]
            self.assertIn("CAUGHT_SIGINT", sig_out)
            self.assertFalse(after_sig["running"])
            self.assertEqual(after_sig["exit_code"], 130)

            # 4) Explicit pty_stop terminates a running session and releases master FD cleanly.
            hang2 = mgr.pty_action({
                "action": "pty_start",
                "name": "ptybox",
                "command": "hang",
                "initial_wait_ms": 1000,
            })
            self.assertTrue(hang2["running"])
            stopped = mgr.pty_action({"action": "pty_stop", "session_id": hang2["session_id"], "remove": True})
            self.assertEqual(stopped["outcome"], "stopped")
            self.assertFalse(stopped["running"])
            with self.assertRaises(pty_sessions.PtyError):
                mgr.pty_read_only({"session_id": hang2["session_id"]})

    def test_unified_subject_home_boundary_cloud_init_and_backends(self):
        """Unified DB-backed subject home: strict isolation, cloud-init SSH decoupling, and all backend mounts."""
        shenko_root, plugin_data = self._make_shenko_tree()
        (shenko_root / "home.sqlite3").write_bytes(b"")
        cfg = config.PluginConfig.load(plugin_data)

        # 1) Default subject_home resolves strictly to <data-dir>/home with home.sqlite3 kept outside.
        shome = config.resolve_subject_home(cfg)
        self.assertEqual(Path(shome["host_path"]), (shenko_root / "home").resolve())
        self.assertEqual(Path(shome["db_path"]), (shenko_root / "home.sqlite3").resolve())
        self.assertEqual(shome["wasm_guest_path"], "/home")
        self.assertEqual(shome["vm_guest_path"], "/home/shenko")
        self.assertEqual(shome["mount_tag"], "shenko_home")
        self.assertEqual(shome["cache_mode"], "none")
        self.assertTrue(shome["db_backed"])

        # 2) Strict security boundary: refuse host /, host $HOME, data_dir, DBs, cas/, plugins/, host secrets, symlinks.
        symlink_home = shenko_root / "home-link"
        os.symlink(shenko_root / "home", symlink_home)
        forbidden = [
            Path("/"),
            shenko_root,
            shenko_root / "cas",
            shenko_root / "plugins",
            shenko_root / "shenko.db",
            shenko_root / "node.sqlite3",
            shenko_root / "home.sqlite3",
            symlink_home,
            shenko_root / "second-projection",
        ]
        if os.environ.get("HOME"):
            host_home = Path(os.environ["HOME"]).resolve()
            forbidden.extend([host_home, host_home / ".ssh", host_home / ".gnupg", host_home / ".aws"])
        for bad in forbidden:
            bad_cfg = config.PluginConfig(data_dir=plugin_data, subject_home_dir=bad)
            with self.assertRaises(config.ConfigError, msg=f"should refuse subject_home {bad}"):
                config.resolve_subject_home(bad_cfg)

        # 3) Cloud-init decouples AuthorizedKeysFile outside $HOME, mounts shenko_home with cache=none,
        #    exports XDG_CONFIG_HOME/GH_CONFIG_DIR/SHENKO_HOME, and symlinks /shared -> $HOME/vm-shared.
        net = network.VirtualNetworkManager(cfg)
        plan = net.provision_vm_network(vm_name="homevm", network_mode="user_nat", bridge=None, used_ports=set())
        user_data = (Path(plan["seed_dir"]) / "user-data").read_text(encoding="utf-8")
        self.assertIn("AuthorizedKeysFile /etc/ssh/authorized_keys/%u", user_data)
        self.assertIn("/etc/ssh/authorized_keys/shenko", user_data)
        self.assertIn("version=9p2000.L,cache=none", user_data)
        self.assertIn("fs=virtiofs opts=defaults", user_data)
        self.assertIn('"$fs" "$opts" >> /etc/fstab', user_data)
        cfg.shared_dir = shenko_root / "transfer"
        separate = net.provision_vm_network(vm_name="separate", network_mode="isolated", bridge=None, used_ports=set())
        separate_seed = (Path(separate["seed_dir"]) / "user-data").read_text()
        self.assertIn("mount_share shenko_shared /shared", separate_seed)
        self.assertNotIn('ln -sfn "$VM_HOME', separate_seed)
        cfg.shared_dir = None
        self.assertIn("/etc/profile.d/shenko-home.sh", user_data)
        self.assertIn("GH_CONFIG_DIR=", user_data)
        self.assertIn("XDG_CONFIG_HOME=", user_data)
        self.assertIn("SHENKO_HOME=", user_data)
        self.assertIn('ln -sfn "$VM_HOME/vm-shared" /shared', user_data)
        # Host-side VM SSH keypair stays strictly under SHENKO_PLUGIN_DATA/ssh, outside /home.
        self.assertTrue(Path(plan["ssh_private_key_path"]).is_relative_to(plugin_data / "ssh"))
        self.assertFalse(Path(plan["ssh_private_key_path"]).is_relative_to(shenko_root / "home"))

        # 4) QEMU, Cloud-Hypervisor, vfkit, Android AVF, and crosvm launch specs all attach shenko_home.
        home_path = Path(shome["host_path"])
        shared_path = Path(config.resolve_shared_dir(cfg)["host_path"])
        rt_dir = plugin_data / "runtime" / "homevm"
        rt_dir.mkdir(parents=True, exist_ok=True)
        vm_rec = {"name": "homevm", "arch": "x86_64", "quota": {"vcpus": 1, "memory_mib": 256, "disk_mib": 256}, "network": plan}

        qemu_spec = backends.QemuTcgBackend().build_launch_spec(
            vm=vm_rec,
            probe={"arch": "x86_64", "binaries": {"qemu-system-x86_64": "/usr/bin/qemu-system-x86_64"}},
            disk_path=rt_dir / "disk.qcow2",
            disk_format="qcow2",
            seed_path=None,
            shared_dir=shared_path,
            subject_home_dir=home_path,
            runtime_dir=rt_dir,
            network_plan=plan,
        )
        self.assertTrue(any("mount_tag=shenko_home" in a for a in qemu_spec.argv))
        self.assertTrue(any(f"path={home_path}" in a for a in qemu_spec.argv))

        ch_spec = backends.CloudHypervisorBackend().build_launch_spec(
            vm=vm_rec,
            probe={"arch": "x86_64", "binaries": {"cloud-hypervisor": "/usr/bin/cloud-hypervisor", "virtiofsd": "/usr/bin/virtiofsd"}},
            disk_path=rt_dir / "disk.raw",
            disk_format="raw",
            seed_path=None,
            shared_dir=shared_path,
            subject_home_dir=home_path,
            runtime_dir=rt_dir,
            network_plan=plan,
        )
        self.assertTrue(any("tag=shenko_home" in a for a in ch_spec.argv))
        self.assertEqual(ch_spec.virtiofs_exports, {rt_dir / "virtiofs-home.sock": home_path})

        vf_spec = backends.MacosVirtualizationBackend().build_launch_spec(
            vm=vm_rec,
            probe={"os": "darwin", "arch": "aarch64", "binaries": {"vfkit": "/opt/homebrew/bin/vfkit"}},
            disk_path=rt_dir / "disk.raw",
            disk_format="raw",
            seed_path=None,
            shared_dir=shared_path,
            subject_home_dir=home_path,
            runtime_dir=rt_dir,
            network_plan=plan,
        )
        self.assertTrue(any(f"sharedDir={home_path},mountTag=shenko_home" in a for a in vf_spec.argv))

        avf_spec = backends.AndroidAvfBackend().build_launch_spec(
            vm=vm_rec,
            probe={"os": "linux", "arch": "aarch64", "is_android": True, "binaries": {"vm": "/apex/com.android.virt/bin/vm"}},
            disk_path=rt_dir / "disk.raw",
            disk_format="raw",
            seed_path=None,
            shared_dir=shared_path,
            subject_home_dir=home_path,
            runtime_dir=rt_dir,
            network_plan=plan,
        )
        avf_cfg = json.loads(next(iter(avf_spec.config_files.values())))
        self.assertIn({"host": str(home_path), "guest": "/home/shenko"}, avf_cfg["shared_paths"])

    def test_cross_env_bidirectional_home_db_credential_reuse(self):
        """模拟 SSH 命令，核对调用前后同步与凭据隔离。"""
        import home_db

        shenko_root, plugin_data = self._make_shenko_tree()
        managed_home = shenko_root / "home"
        db_path = shenko_root / "home.sqlite3"
        bridge = home_db.HomeDbBridge(db_path, managed_home)

        # 1) WASI / plugin writes gh & mail credentials + notes into authoritative home.sqlite3.
        bridge.put_file(".config/gh/hosts.yml", b"fixture:\n  oauth_token: sample-v1\n", mode=0o600)
        bridge.put_file(".config/mail/accounts.json", b'{"user":"agent-demo"}\n', mode=0o600)
        bridge.put_file("notes.txt", b"shared-note-v1\n", mode=0o644)
        self.assertTrue(bridge.get(".config/gh/hosts.yml")["is_secret_excluded"])
        self.assertTrue(bridge.get(".config/mail/accounts.json")["is_secret_excluded"])
        self.assertFalse(bridge.get("notes.txt")["is_secret_excluded"])

        bridge.sync_bidirectional()
        notes = managed_home / "notes.txt"
        before = notes.stat().st_mtime_ns
        notes.write_bytes(b"shared-note-v2\n")
        os.utime(notes, ns=(before, before))
        bridge.sync_bidirectional()
        self.assertEqual(bridge.get("notes.txt")["content_blob"], b"shared-note-v2\n")
        with mock.patch.object(home_db, "MAX_WALK_ENTRIES", 1), self.assertRaises(OSError):
            bridge.sync_bidirectional()
        self.assertIsNotNone(bridge.get(".config/gh/hosts.yml"))
        with mock.patch.object(home_db, "MAX_DB_FILE_BYTES", 1):
            bridge.sync_bidirectional()
        self.assertIsNotNone(bridge.get("notes.txt"))
        outside = shenko_root / "outside"
        outside.mkdir()
        (outside / "entry").write_bytes(b"outside")
        (managed_home / "link").symlink_to(outside, target_is_directory=True)
        bridge.sync_bidirectional()
        self.assertIsNone(bridge.get("link/entry"))
        with home_db._directory(managed_home) as root, self.assertRaises(OSError):
            with home_db._parent(root, "link/entry"):
                self.fail("unexpected traversal")

        # Fake ssh simulating a MicroVM mounting managed_home as $HOME: reads gh token & refreshes it!
        bin_dir = plugin_data / "bin"
        bin_dir.mkdir(parents=True)
        arch = probe.normalize_arch()
        fake_qemu = bin_dir / f"qemu-system-{arch}"
        fake_qemu.write_text(FAKE_QEMU, encoding="utf-8")
        fake_qemu.chmod(0o755)
        fake_ssh = bin_dir / "ssh"
        fake_ssh.write_text(
            f"""#!/usr/bin/python3
import os, pathlib, sys
home = pathlib.Path({str(managed_home)!r})
cmd = sys.argv[-1]
log_path = sys.argv[sys.argv.index("-E") + 1]
with open(log_path, "a", encoding="utf-8") as log:
    print("debug1: Sending command: " + cmd, file=log)
    gh_file = home / ".config" / "gh" / "hosts.yml"
    mail_file = home / ".config" / "mail" / "accounts.json"
    notes_file = home / "notes.txt"
    if cmd == "check-and-refresh-gh":
        before = gh_file.read_text(encoding="utf-8")
        mail = mail_file.read_text(encoding="utf-8")
        print("BEFORE=" + before.strip().replace("\\n", "|") + ";MAIL=" + mail.strip())
        original = gh_file.stat()
        gh_file.write_text("fixture:\\n  oauth_token: sample-v2\\n", encoding="utf-8")
        assert gh_file.stat().st_size == original.st_size
        os.utime(gh_file, ns=(original.st_atime_ns, original.st_mtime_ns))
        notes_file.unlink()
    print("debug1: client_input_channel_req: channel 0 rtype exit-status reply 0", file=log)
sys.exit(0)
""",
            encoding="utf-8",
        )
        fake_ssh.chmod(0o755)

        with mock.patch.dict(os.environ, {"PATH": f"{bin_dir}:{os.environ.get('PATH', '')}"}):
            mgr = manager.MicroVmManager(plugin_data)
            self.addCleanup(mgr.shutdown)
            mgr.manage({
                "action": "create",
                "name": "credvm",
                "storage_mode": "persistent",
                "network_mode": "user_nat",
                "backend": "qemu-tcg",
                "vcpus": 1,
                "memory_mib": 256,
                "disk_mib": 256,
            })

            # 2) Exec inside MicroVM sees WASI's exact gh + mail credentials and refreshes gh token!
            res = mgr.exec_ssh({"name": "credvm", "command": "check-and-refresh-gh"})
            self.assertEqual(res["ended"], "exited")
            self.assertEqual(res["exit_code"], 0)
            self.assertIn("sample-v1", res["stdout"])
            self.assertIn("agent-demo", res["stdout"])

            # 3) MicroVM's refresh and deletion are immediately persisted back in home.sqlite3!
            refreshed_row = bridge.get(".config/gh/hosts.yml")
            self.assertIsNotNone(refreshed_row)
            self.assertEqual(refreshed_row["content_blob"], b"fixture:\n  oauth_token: sample-v2\n")
            self.assertTrue(refreshed_row["is_secret_excluded"])
            self.assertIsNone(bridge.get("notes.txt"))

            # 4) Read-only status & lens surface unified subject_home without leaking secrets.
            st = mgr.status("credvm")
            self.assertEqual(st["subject_home"]["mount_tag"], "shenko_home")
            self.assertGreaterEqual(st["subject_home"]["db_stats"]["secret_excluded_count"], 2)
            page = server.render_page(mgr, {"locale": "zh-CN"})
            _validate_lens_nodes(self, page["nodes"])
            self.assertNotIn("sample-v2", json.dumps(page))
            self.assertNotIn("sample-v1", json.dumps(page))


if __name__ == "__main__":
    unittest.main()
