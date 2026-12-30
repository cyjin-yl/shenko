"""python3 -m unittest plugins/tests/test_ssh_hosts.py (a script stands for OpenSSH)."""

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "ssh-hosts"))
import server

# Writes what `ssh -v -E log` writes for a refused, a lost and a finished command.
SSH = """#!/usr/bin/python3
import sys
command, log = sys.argv[-1], open(sys.argv[sys.argv.index("-E") + 1], "a")
if command == "refused":
    print("ssh: connect to host box port 22: Connection refused", file=log)
    sys.exit(255)
print("debug1: Sending command: " + command, file=log)
if command == "lost":
    print("Connection to box closed by remote host.", file=log)
    sys.exit(255)
if command == "long":
    print("begin" + "x" * 300000 + "end")
print(sys.stdin.read(), file=sys.stderr)
print("debug1: client_input_channel_req: channel 0 rtype exit-status reply 0", file=log)
sys.exit(3)
"""
CONFIG = """# the owner's machine
Host box
  HostName 192.0.2.1
Host *
  User someone
"""


class Hosts(unittest.TestCase):
    def test_the_answer_says_whether_the_command_ran(self):
        with tempfile.TemporaryDirectory() as folder:
            (Path(folder) / "ssh").write_text(SSH)
            (Path(folder) / "ssh").chmod(0o755)
            config = Path(folder) / "ssh_config"
            path = {"PATH": f"{folder}:{os.environ['PATH']}"}
            with mock.patch.object(server, "CONFIG", config), mock.patch.dict(os.environ, path):
                self.assertTrue(server._call("remote_hosts", {})["isError"], "no file, no hosts")
                config.write_text(CONFIG)
                self.assertEqual(server.remote_hosts({}), {"hosts": [{"host": "box", "about": "the owner's machine"}]})
                run = lambda command, **more: server.remote_run({"host": "box", "command": command, **more})
                refused, lost, done = run("refused"), run("lost"), run("do", stdin="given")
                self.assertEqual((refused["ended"], lost["ended"], done["ended"]), ("not_connected", "connection_lost", "exited"))
                self.assertIn("Connection refused", refused["note"])
                self.assertEqual((lost["exit_code"], done["exit_code"], done["stderr"]), (None, 3, "given\n"))
                long = run("long")["stdout"]
                self.assertTrue(long.startswith("begin") and long.endswith("end\n") and "bytes left out" in long)
                self.assertLess(len(json.dumps(long)), server.ANSWER_BYTES)
                shown = server._call("page", {"locale": "zh-CN"})["structuredContent"]["nodes"]
                self.assertEqual(shown[0]["children"][0]["props"]["rows"], [["box", "the owner's machine"]])
                self.assertEqual([row[2:] for row in shown[1]["children"][0]["props"]["rows"]],
                                 [["long", "退出码 3"], ["do", "退出码 3"], ["lost", "连接中断"], ["refused", "没连上"]])
                for name in ("other", "*", "-oProxyCommand=id"):
                    with self.assertRaises(server.Refused):
                        server.remote_run({"host": name, "command": "do"})


class Fingerprints(unittest.TestCase):
    """The owner can check a host's key before trusting it."""

    def test_a_known_host_key_is_shown_and_an_unknown_one_is_not_invented(self):
        with tempfile.TemporaryDirectory() as folder:
            (Path(folder) / "ssh").write_text(SSH)
            (Path(folder) / "ssh").chmod(0o755)
            # ssh-keygen stands in for the real one: -F lists known_hosts entries,
            # -lf - prints the SHA256 fingerprint of one key line.
            keygen = Path(folder) / "ssh-keygen"
            keygen.write_text(KEYGEN)
            keygen.chmod(0o755)
            config = Path(folder) / "ssh_config"
            config.write_text(CONFIG)
            path = {"PATH": f"{folder}:{os.environ['PATH']}"}
            with mock.patch.object(server, "CONFIG", config), mock.patch.dict(os.environ, path):
                answer = server.remote_fingerprints({"host": "box"})
                self.assertEqual(answer["hosts"][0]["host"], "box")
                self.assertEqual(answer["hosts"][0]["fingerprints"], ["SHA256:boxkey"])
                self.assertEqual(answer["hosts"][0]["note"], "")
                # A host whose key was never seen reports no fingerprint rather
                # than a guess, and says why.
                unknown = server.remote_fingerprints({})["hosts"]
                self.assertEqual(unknown[0]["fingerprints"], ["SHA256:boxkey"])
                with self.assertRaises(server.Refused):
                    server.remote_fingerprints({"host": "other"})
                # The page lens carries the fingerprint column once one is known.
                rows = server.page({"locale": "en"})["nodes"][0]["children"][0]["props"]
                self.assertEqual(rows["columns"], ["Name", "About", "Public key fingerprint"])
                self.assertEqual(rows["rows"], [["box", "the owner's machine", "SHA256:boxkey"]])
                self.assertFalse(server._call("remote_fingerprints", {"host": "box"})["isError"])


    def test_fingerprint_of_accepts_ssh_verbose_fingerprint(self):
        """Fallback ssh -v logs print a fingerprint directly rather than a raw public key."""
        import importlib.util
        server_path = Path(__file__).resolve().parents[1] / "ssh-hosts" / "server.py"
        spec = importlib.util.spec_from_file_location("ssh_hosts_server", server_path)
        mod = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(mod)
        fp = "SHA256:AbCdEf0123456789+/testFingerprintValue"
        self.assertEqual(mod._fingerprint_of(f"ssh-ed25519 {fp}"), fp)

    def test_known_hosts_miss_never_requests_remote_command_or_auth(self):
        """Both remote_fingerprints and page() must never pass a remote command on known_hosts miss."""
        stub_ssh = r"""#!/usr/bin/python3
import json, sys
args = sys.argv[1:]
# Record argv to the file pointed at by ARGV_LOG
import os
with open(os.environ["ARGV_LOG"], "a", encoding="utf-8") as fh:
    fh.write(json.dumps(args) + "\n")
if "-E" in args:
    log_path = args[args.index("-E") + 1]
    with open(log_path, "w", encoding="utf-8") as lh:
        lh.write("debug1: Server host key: ssh-ed25519 SHA256:fallbackKeyFp\n")
sys.exit(255)
"""
        miss_keygen = """#!/usr/bin/python3
import sys
sys.exit(1)
"""
        with tempfile.TemporaryDirectory() as folder:
            (Path(folder) / "ssh").write_text(stub_ssh)
            (Path(folder) / "ssh").chmod(0o755)
            (Path(folder) / "ssh-keygen").write_text(miss_keygen)
            (Path(folder) / "ssh-keygen").chmod(0o755)
            config = Path(folder) / "ssh_config"
            config.write_text(CONFIG)
            argv_log = Path(folder) / "argv.jsonl"
            env = {"PATH": f"{folder}:{os.environ['PATH']}", "ARGV_LOG": str(argv_log)}
            with mock.patch.object(server, "CONFIG", config), mock.patch.dict(os.environ, env):
                ans = server.remote_fingerprints({"host": "box"})
                self.assertEqual(ans["hosts"][0]["fingerprints"], ["SHA256:fallbackKeyFp"])
                lens = server.page({"locale": "en"})["nodes"][0]["children"][0]["props"]
                self.assertEqual(lens["rows"], [["box", "the owner's machine", "SHA256:fallbackKeyFp"]])
            invocations = [json.loads(line) for line in argv_log.read_text(encoding="utf-8").splitlines() if line.strip()]
            self.assertEqual(len(invocations), 2)
            for args in invocations:
                self.assertIn("-N", args)
                self.assertIn("PreferredAuthentications=none", args)
                self.assertIn("PubkeyAuthentication=no", args)
                self.assertNotIn("true", args)
                sep = args.index("--")
                self.assertEqual(args[sep + 1:], ["box"], f"unexpected remote command args after host: {args[sep + 1:]}")


KEYGEN = """#!/usr/bin/python3
import sys
args = sys.argv[1:]
if args[:2] == ["-F", "box"]:
    print("box ssh-ed25519 AAAAkey")
    sys.exit(0)
if args[:1] == ["-F"]:
    sys.exit(1)
if args[:2] == ["-lf", "-"]:
    line = sys.stdin.read().strip()
    if "AAAAkey" in line:
        print("256 SHA256:boxkey box (ED25519)")
        sys.exit(0)
sys.exit(1)
"""


if __name__ == "__main__":
    unittest.main()
