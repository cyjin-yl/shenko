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


if __name__ == "__main__":
    unittest.main()
