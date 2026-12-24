"""python3 -m unittest plugins/tests/test_browser_camoucat.py (a local server stands for GitHub)."""

import hashlib
import http.server
import io
import json
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import zipfile
from collections import namedtuple
from pathlib import Path
from unittest import mock

PACKAGE = Path(__file__).resolve().parents[1] / "browser-camoucat"
sys.path.insert(0, str(PACKAGE))
import engine

# Behaves like the browser's start: it listens and says where.
BROWSER = b"""#!/usr/bin/python3
import socket, sys, time
assert "--headless" in sys.argv
server = socket.create_server(("127.0.0.1", 0))
print("WebDriver BiDi listening on ws://127.0.0.1:%d" % server.getsockname()[1], file=sys.stderr, flush=True)
time.sleep(60)
"""


def archive(program=BROWSER, extra=()):
    data = io.BytesIO()
    with zipfile.ZipFile(data, "w") as files:
        entries = [("camoucat-bin", 0o755, program), ("omni.ja", 0o644, b"x" * 300_000), ("helper", 0o755, Path("/bin/sleep").read_bytes())]
        for name, mode, content in [*entries, *extra]:
            info = zipfile.ZipInfo(name)
            info.external_attr = (0o100000 | mode) << 16
            files.writestr(info, content)
    return data.getvalue()


class GitHub(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        state = self.server
        state.asked.append((self.path, self.headers.get("Range")))
        if self.path == "/releases":
            if state.limited:
                self.send_response(403)
                self.send_header("X-RateLimit-Remaining", "0")
                self.send_header("X-RateLimit-Reset", str(int(time.time()) + 7200))
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            body, start = json.dumps(state.releases).encode(), 0
            self.send_response(200)
        else:
            body = state.files[self.path]
            state.go.wait(20)
            start = 0 if state.cuts_every_answer else int((self.headers.get("Range") or "bytes=0-")[6:-1])
            self.send_response(206 if start else 200)
            if start:
                self.send_header("Content-Range", f"bytes {start}-{len(body) - 1}/{len(body)}")
        self.send_header("Content-Length", str(len(body) - start))
        self.end_headers()
        # The first archive answer breaks off half way.
        end = len(body) // 2 if (state.break_once or state.cuts_every_answer) and self.path != "/releases" else len(body)
        state.break_once = state.break_once and self.path == "/releases"
        self.wfile.write(body[start:end])

    def log_message(self, *_):
        pass


class Camoucat(unittest.TestCase):
    def setUp(self):
        self.web = http.server.ThreadingHTTPServer(("127.0.0.1", 0), GitHub)
        self.web.asked, self.web.releases, self.web.files = [], [], {}
        self.web.limited = self.web.break_once = self.web.cuts_every_answer = False
        self.web.go = threading.Event()
        self.web.go.set()
        threading.Thread(target=self.web.serve_forever, daemon=True).start()
        self.addCleanup(self.web.server_close)
        self.addCleanup(self.web.shutdown)
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.data = Path(directory.name)
        self.base = f"http://127.0.0.1:{self.web.server_port}"
        patched = mock.patch.object(engine, "SPARE", 0)
        patched.start()
        self.addCleanup(patched.stop)

    def engines(self):
        return engine.Engines(self.data, f"{self.base}/releases", "x86_64")

    def release(self, version, content, prerelease=False, digest=None):
        name = f"camoucat-{version}-lin.x86_64.zip"
        self.web.files[f"/{name}"] = content
        asset = {"name": name, "size": len(content), "browser_download_url": f"{self.base}/{name}",
                 "digest": "sha256:" + (digest or hashlib.sha256(content).hexdigest())}
        self.web.releases.insert(0, {"draft": False, "prerelease": prerelease, "assets": [asset]})

    def settle(self, engines):
        end = time.monotonic() + 30
        while (status := engines.status())["working"]:
            self.assertLess(time.monotonic(), end, status)
            time.sleep(0.02)
        return status

    def daily(self, engines):
        """The next daily check, as if its time had come."""
        path = self.data / "state.json"
        state = engine.read_json(path)
        state["next_check"] = 0
        path.write_text(json.dumps(state))
        engines.quiet_until = 0
        engines.check_when_due()
        return self.settle(engines)

    def published(self):
        return engine.read_json(self.data / "browser-engine.json")

    def archives_asked(self):
        return [asked for asked in self.web.asked if asked[0] != "/releases"]

    def test_it_installs_updates_and_rolls_back(self):
        self.release("159.0-beta.9", archive())
        self.release("160.0-beta.1", archive(), prerelease=True)
        self.web.break_once = True
        engines = self.engines()
        engines.check_when_due()
        status = self.settle(engines)
        self.assertEqual((status["current"], status["last_error"]), ("159.0-beta.9", None))
        asked = self.archives_asked()
        self.assertEqual([part for _, part in asked], [None, f"bytes={len(self.web.files[asked[0][0]]) // 2}-"])
        program = Path(self.published()["program"])
        self.assertEqual((self.published()["family"], program.name), ("firefox", "camoucat-bin"))
        self.assertTrue(program.stat().st_mode & 0o111)
        self.assertFalse((program.parent / "omni.ja").stat().st_mode & 0o111)

        running = subprocess.Popen([program.parent / "helper", "60"])
        self.addCleanup(running.wait)
        self.addCleanup(running.kill)
        for version in ("159.0-beta.10", "159.0-beta.11"):
            self.release(version, archive())
            status = self.daily(engines)
            self.assertEqual(status["current"], version)
            self.assertTrue(program.is_file(), "a running browser lost its files")
        running.kill()
        running.wait()
        self.assertEqual(engines.rollback(), "159.0-beta.10")
        self.assertIn("beta.10", self.published()["program"])
        count = len(self.archives_asked())
        self.assertEqual(self.daily(engines)["current"], "159.0-beta.10")
        self.assertEqual(engines.update(), "started")
        status = self.settle(engines)
        self.assertEqual((status["current"], status["previous"]), ("159.0-beta.11", "159.0-beta.10"))
        self.assertEqual(len(self.archives_asked()), count, "a kept version was downloaded again")
        self.assertEqual(sorted(path.name for path in (self.data / "engines").iterdir()), ["159.0-beta.10", "159.0-beta.11"])
        engines.update("160.0-beta.1")
        self.assertEqual(self.settle(engines)["current"], "160.0-beta.1")
        self.assertEqual(self.daily(self.engines())["stays_on"], "160.0-beta.1")

        # A version chosen while an update downloads stays.
        self.release("160.0.1-beta.1", archive())
        self.web.go.clear()
        count = len(self.archives_asked())
        self.assertEqual(engines.update(), "started")
        end = time.monotonic() + 10
        while len(self.archives_asked()) == count and time.monotonic() < end:
            time.sleep(0.02)
        self.assertEqual(engines.update("160.0-beta.1"), "switched")
        self.web.go.set()
        status = self.settle(engines)
        self.assertEqual((status["current"], status["stays_on"], status["last_error"]), ("160.0-beta.1", "160.0-beta.1", None))
        # A patch release is newer than the betas before it, and a final release than its own.
        for version in ("160.0.1-beta.1", "160.0.1"):
            self.release(version, archive())
            engines.update()
            self.assertEqual(self.settle(engines)["current"], version)

    def test_a_bad_release_is_not_published_and_not_fetched_again_by_itself(self):
        self.release("1.0-beta.1", archive())
        engines = self.engines()
        engines.check_when_due()
        self.settle(engines)
        good = self.published()
        bad = {
            "1.0-beta.2": (dict(content=archive(), digest="0" * 64), "does not have the digest"),
            "1.0-beta.3": (dict(content=archive(extra=[("../../escaped", 0o644, b"x")])), "unsafe entry"),
            "1.0-beta.4": (dict(content=archive(program=b"#!/bin/sh\necho libgtk-3.so.0 is missing >&2; exit 1\n")), "libgtk-3.so.0 is missing"),
        }
        for version, (release, reason) in bad.items():
            self.release(version, **release)
            self.assertIn(reason, self.daily(engines)["last_error"])
            count = len(self.archives_asked())
            status = self.daily(engines)
            self.assertEqual((status["current"], len(self.archives_asked())), ("1.0-beta.1", count))
            self.assertIn(reason, "".join(status["not_installed_by_itself"]))
        self.assertEqual(self.published(), good)
        self.assertFalse(list(self.data.parent.glob("escaped")) + list(self.data.glob("escaped")))

        self.web.limited = True
        self.assertIn("GitHub limits requests", self.daily(engines)["last_error"])
        self.assertGreater(engine.read_json(self.data / "state.json")["next_check"], time.time() + 7000)
        self.web.limited = False
        self.release("1.0-beta.5", archive())
        count = len(self.archives_asked())
        with mock.patch.object(shutil, "disk_usage", return_value=namedtuple("usage", "free")(1000)):
            self.assertIn("not enough disk space", self.daily(engines)["last_error"])
        self.assertEqual(len(self.archives_asked()), count)
        # A server that ignores Range and never finishes is given up.
        self.web.cuts_every_answer = True
        pause = time.sleep
        with mock.patch.object(time, "sleep", lambda seconds: pause(min(seconds, 0.02))):
            self.assertIn("the download stopped", self.daily(engines)["last_error"])
        self.assertEqual(len(self.archives_asked()), count + engine.ATTEMPTS)

    def test_the_browser_starts_with_the_variables_of_this_machine(self):
        self.release("159.0", archive(BROWSER.replace(b"assert", b"import os\nassert os.environ['LIBRARIES'] and", 1)))
        engines = self.engines()
        engines.update()
        status = self.settle(engines)
        self.assertIsNone(status["current"])
        self.assertIn("LIBRARIES", status["last_error"])
        (self.data / "browser-env.json").write_text('{"LIBRARIES": "/opt/lib"}')
        engines.update()
        self.assertEqual(self.settle(engines)["current"], "159.0")
        self.assertEqual(self.published()["env"], {"LIBRARIES": "/opt/lib"})

    def test_two_processes_download_once(self):
        self.release("1.0-beta.1", archive())
        both = [self.engines(), self.engines()]
        starting = [threading.Thread(target=engines.check_when_due) for engines in both]
        for thread in starting:
            thread.start()
        for thread in starting:
            thread.join()
        for engines in both:
            self.assertEqual(self.settle(engines)["current"], "1.0-beta.1")
        self.assertEqual(len(self.archives_asked()), 1)


if __name__ == "__main__":
    unittest.main()
