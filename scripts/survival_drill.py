#!/usr/bin/env python3
"""Put the real program through disasters and check that the same subject goes on.

    python3 scripts/survival_drill.py --binary target/debug/shenko --evidence-dir out

It uses a new, empty data directory, a model server that lives in this script
and a small supervisor that starts the program again when it exits, as a
service manager does. Never point it at a real installation.

Each disaster has to end with: the same subject, every accepted message kept
and answered exactly once, and its history only longer.
"""
import argparse
import base64
import http.server
import json
import os
import random
import re
import shutil
import signal
import socket
import sqlite3
import struct
import subprocess
import sys
import threading
import time
import urllib.request
import uuid
from pathlib import Path

MARKER = re.compile(r"drill-\d+")

# Makes writes below one directory fail as on a full disk, and moves the wall
# clock. Both follow files, so a running program sees them at once.
SHIM = r"""
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/statvfs.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>
static int full(int fd) {
  const char *flag = getenv("DRILL_FULL"), *dir = getenv("DRILL_DIR");
  if (!flag || !dir || syscall(SYS_faccessat, AT_FDCWD, flag, F_OK)) return 0;
  char link[64], path[4096]; int saved = errno;
  snprintf(link, sizeof link, "/proc/self/fd/%d", fd);
  ssize_t n = syscall(SYS_readlinkat, AT_FDCWD, link, path, sizeof path - 1);
  errno = saved;
  if (n <= 0) return 0;
  path[n] = 0;
  return !strncmp(path, dir, strlen(dir));
}
#define REAL(name) __typeof__(&name) real = (__typeof__(&name))dlsym(RTLD_NEXT, #name)
#define REFUSE(fd) if (full(fd)) { errno = ENOSPC; return -1; }
ssize_t write(int fd, const void *b, size_t n) { REAL(write); REFUSE(fd) return real(fd, b, n); }
ssize_t writev(int fd, const struct iovec *v, int n) { REAL(writev); REFUSE(fd) return real(fd, v, n); }
ssize_t pwrite(int fd, const void *b, size_t n, off_t o) { REAL(pwrite); REFUSE(fd) return real(fd, b, n, o); }
ssize_t pwrite64(int fd, const void *b, size_t n, off64_t o) { REAL(pwrite64); REFUSE(fd) return real(fd, b, n, o); }
int fallocate(int fd, int m, off_t o, off_t n) { REAL(fallocate); REFUSE(fd) return real(fd, m, o, n); }
int posix_fallocate(int fd, off_t o, off_t n) { REAL(posix_fallocate); if (full(fd)) return ENOSPC; return real(fd, o, n); }
int statvfs(const char *path, struct statvfs *s) {
  REAL(statvfs); int r = real(path, s); const char *flag = getenv("DRILL_FULL");
  if (!r && flag && !access(flag, F_OK)) s->f_bavail = 0;
  return r;
}
static long offset(void) {
  const char *path = getenv("DRILL_CLOCK"); char text[32]; int saved = errno; long value = 0;
  int fd = path ? syscall(SYS_openat, AT_FDCWD, path, O_RDONLY) : -1;
  if (fd >= 0) {
    ssize_t n = syscall(SYS_read, fd, text, sizeof text - 1);
    if (n > 0) { text[n] = 0; value = atol(text); }
    syscall(SYS_close, fd);
  }
  errno = saved;
  return value;
}
int clock_gettime(clockid_t c, struct timespec *t) {
  int r = syscall(SYS_clock_gettime, c, t);
  if (!r && c == CLOCK_REALTIME) t->tv_sec += offset();
  return r;
}
int gettimeofday(struct timeval *t, void *z) {
  struct timespec now; (void)z;
  if (clock_gettime(CLOCK_REALTIME, &now)) return -1;
  t->tv_sec = now.tv_sec; t->tv_usec = now.tv_nsec / 1000;
  return 0;
}
time_t time(time_t *out) {
  struct timespec now; clock_gettime(CLOCK_REALTIME, &now);
  if (out) *out = now.tv_sec;
  return now.tv_sec;
}
"""


class Model:
    """Answers each message it has not answered yet with one fixed line."""

    def __init__(self, port):
        self.port, self.server = port, None
        self.requests, self.seen = [], set()
        self.hold, self.holding, self.gone = False, threading.Event(), threading.Event()
        self.up()

    def up(self):
        model = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *_):
                pass

            def reply(self, body, kind="application/json"):
                self.send_response(200)
                self.send_header("Content-Type", kind)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                listed = {"object": "list", "data": [{"id": "drill", "object": "model", "max_model_len": 131072}]}
                self.reply(json.dumps(listed if self.path.endswith("/models") else {}).encode())

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("Content-Length", 0))).decode()
                if "token" in self.path:
                    return self.reply(json.dumps({"count": 1000, "max_model_len": 131072, "tokens": []}).encode())
                model.requests.append(time.monotonic())
                asked = {marker for marker in MARKER.findall(body)}
                model.seen |= asked
                if model.hold:
                    self.send_response(200)
                    self.send_header("Content-Type", "text/event-stream")
                    self.end_headers()
                    self.wfile.flush()
                    model.holding.set()
                    model.gone.wait(60)
                    self.close_connection = True
                    return None
                new = sorted(marker for marker in asked if answer(marker) not in body)
                time.sleep(0.2)
                text = " ".join(answer(marker) for marker in new) or "继续想。"
                chunk = {"id": "x", "object": "chat.completion.chunk", "created": 1, "model": "drill"}
                parts = [
                    {"choices": [{"index": 0, "delta": {"role": "assistant", "content": text}, "finish_reason": None}]},
                    {"choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}]},
                    {"choices": [], "usage": {"prompt_tokens": 100, "completion_tokens": 5, "total_tokens": 105}},
                ]
                stream = "".join(f"data: {json.dumps(chunk | part)}\n\n" for part in parts) + "data: [DONE]\n\n"
                try:
                    self.reply(stream.encode(), "text/event-stream")
                except OSError:
                    pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", self.port), Handler)
        self.server.daemon_threads = True
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def down(self):
        self.server.shutdown()
        self.server.server_close()


def answer(marker):
    return f"收到 {marker}。"


class Body:
    """The program and its supervisor."""

    def __init__(self, args, root):
        self.args, self.root, self.data = args, root, root / "data"
        self.full, self.clock = root / "disk-full", root / "clock"
        self.process, self.starts, self.exits, self.stopping = None, [], [], False
        source, library = root / "shim.c", root / "shim.so"
        source.write_text(SHIM)
        subprocess.run(["cc", "-shared", "-fPIC", "-O1", "-w", "-o", library, source, "-ldl"], check=True)
        self.environment = dict(
            os.environ, SHENKO_USE_LOCAL_MODEL="1", SHENKO_STREAM_IDLE_TIMEOUT_MS="20000", SHENKO_LOCAL_MODEL="drill",
            SHENKO_LOCAL_MODEL_URL=f"http://127.0.0.1:{args.model_port}", SHENKO_ENCOUNTER_LAN="off",
            SHENKO_LOG="info", LD_PRELOAD=str(library), DRILL_DIR=str(self.data.resolve()),
            DRILL_FULL=str(self.full.resolve()), DRILL_CLOCK=str(self.clock.resolve()))
        self.log = (root / "runtime.log").open("w")
        threading.Thread(target=self.supervise, daemon=True).start()

    def supervise(self):
        while not self.stopping:
            self.starts.append(time.monotonic())
            self.process = subprocess.Popen(
                [self.args.binary, "--data-dir", self.data, "start", "--port", str(self.args.port), "--name", "drill"],
                env=self.environment, stdout=self.log, stderr=subprocess.STDOUT)
            self.exits.append(self.process.wait())
            time.sleep(1)

    def kill(self):
        self.process.send_signal(signal.SIGKILL)

    def stop(self):
        self.stopping = True
        self.process.terminate()
        try:
            self.process.wait(60)
        except subprocess.TimeoutExpired:
            self.process.kill()

    def ready(self):
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{self.args.port}/api/self", timeout=3) as response:
                return json.load(response)["identity"]["agent_id"]
        except (OSError, ValueError, KeyError):
            return None

    def read(self, query, *values):
        connection = sqlite3.connect(f"file:{self.data / 'shenko.db'}?mode=ro", uri=True, timeout=10)
        try:
            return connection.execute(query, values).fetchall()
        finally:
            connection.close()

    def submit(self, subject, text, submission):
        """One message over the web socket. True once the program accepted it."""
        message = {"schema_version": 2, "type": "submit", "submission_id": submission, "message_id": submission,
                   "subject_id": subject, "mode": "append", "content": text}
        with socket.create_connection(("127.0.0.1", self.args.port), 5) as wire:
            wire.settimeout(10)
            wire.sendall((f"GET /ws HTTP/1.1\r\nHost: 127.0.0.1:{self.args.port}\r\nUpgrade: websocket\r\n"
                          f"Connection: Upgrade\r\nOrigin: http://127.0.0.1:{self.args.port}\r\nSec-WebSocket-Key: "
                          f"{base64.b64encode(os.urandom(16)).decode()}\r\nSec-WebSocket-Version: 13\r\n\r\n").encode())
            stream = wire.makefile("rb")
            if b" 101 " not in stream.readline():
                return False
            while stream.readline().strip():
                pass
            payload, mask = json.dumps(message).encode(), os.urandom(4)
            wire.sendall(b"\x81\xfe" + struct.pack(">H", len(payload)) + mask
                         + bytes(byte ^ mask[index % 4] for index, byte in enumerate(payload)))
            while head := stream.read(2):
                size = head[1] & 127
                if size > 125:
                    size = int.from_bytes(stream.read(2 if size == 126 else 8), "big")
                frame = stream.read(size)
                if head[0] & 15 != 1:
                    continue
                row = json.loads(frame)
                if row.get("type") == "receipt" and row.get("submission_id") == submission:
                    return row.get("stage") == "accepted"
        return False


class Drill:
    def __init__(self, args):
        self.args, self.root = args, args.evidence_dir
        self.root.mkdir(parents=True)
        self.random = random.Random(args.seed)
        self.model, self.body = Model(args.model_port), Body(args, self.root)
        self.markers, self.subject, self.report = [], None, []

    def until(self, what, check, seconds=None):
        deadline = time.monotonic() + (seconds or self.args.patience)
        while time.monotonic() < deadline:
            try:
                if value := check():
                    return value
            except (OSError, sqlite3.Error):
                pass
            time.sleep(0.2)
        raise AssertionError(f"not within {seconds or self.args.patience} s: {what}")

    def say(self):
        """Send one message, again and again under one id until it is accepted."""
        marker, submission = f"drill-{len(self.markers) + 1}", str(uuid.uuid4())
        self.until(f"{marker} accepted", lambda: self.body.submit(self.subject, marker, submission))
        self.markers.append(marker)
        return marker

    def answers(self, marker):
        return self.body.read("SELECT count(*) FROM session_events WHERE role='assistant' AND instr(data, ?)",
                              answer(marker))[0][0]

    def steps(self):
        # An attempt that was given up shares its number with the one that
        # replaced it; only committed steps are the subject's history.
        return [row[0] for row in self.body.read(
            "SELECT step_no FROM subject_steps WHERE state='committed' ORDER BY step_no")]

    def alive(self, disaster, happen):
        before, starts, began = self.steps(), len(self.body.starts), time.monotonic()
        note = {"disaster": disaster}
        try:
            happen()
            marker = self.say()
            self.until(f"an answer to {marker}", lambda: self.answers(marker))
            for old in self.markers:
                assert (count := self.answers(old)) == 1, f"{old} was answered {count} times"
            after = self.steps()
            assert after[:len(before)] == before, "earlier steps are gone"
            assert len(after) == len(set(after)), "one step number was used twice"
            assert self.until("a subject", self.body.ready) == self.subject, "another subject woke up"
            note["passed"] = True
        except AssertionError as error:
            note |= {"passed": False, "why": str(error)}
        note |= {"seconds": round(time.monotonic() - began, 1), "restarts": len(self.body.starts) - starts,
                 "exits": self.body.exits[-(len(self.body.starts) - starts):] if len(self.body.starts) > starts else []}
        if len(self.body.starts) > starts:
            first = next((at for at in self.model.requests if at > self.body.starts[-1]), None)
            note["start_to_first_thought"] = round(first - self.body.starts[-1], 1) if first else None
        self.report.append(note)
        print(json.dumps(note, ensure_ascii=False), flush=True)

    # The disasters.

    def killed(self):
        self.say()
        time.sleep(self.random.random() * 1.5)
        self.body.kill()

    def killed_while_starting(self):
        self.body.kill()
        time.sleep(1.5 + self.random.random() * 6)
        self.body.kill()

    def model_dies_answering(self):
        self.model.hold = True
        self.say()
        assert self.model.holding.wait(30), "no request was running"
        self.model.down()
        self.model.gone.set()
        time.sleep(self.args.outage)
        self.model.hold = False
        self.model.up()

    def model_gone(self):
        self.model.down()
        try:
            time.sleep(3)
            marker = self.say()
            time.sleep(self.args.outage)
            assert marker not in self.model.seen, "the model was not really gone"
        finally:
            self.model.up()

    def disk_full(self):
        starts = len(self.body.starts)
        self.body.full.touch()
        try:
            time.sleep(self.args.outage)
            # A service manager gives up on a program that keeps ending.
            assert len(self.body.starts) - starts <= 1, "it kept ending while the disk was full"
        finally:
            self.body.full.unlink()

    def clock_forward(self):
        self.body.clock.write_text(str(3 * 86400))
        time.sleep(3)

    def clock_back(self):
        self.body.clock.write_text(str(-7200))
        time.sleep(3)

    def caches_lost(self):
        self.body.kill()
        time.sleep(0.5)
        for name in ("home-checkpoints/seen-files.json", "shenko.db-shm"):
            (self.body.data / name).unlink(missing_ok=True)

    def run(self):
        self.subject = self.until("the first start", self.body.ready)
        self.until("a first thought", lambda: self.model.requests)
        first = self.model.requests[0] - self.body.starts[0]
        disasters = {
            "nothing": lambda: None,
            **{f"kill -9 ({turn})": self.killed for turn in range(1, self.args.kills + 1)},
            "kill -9 during the start": self.killed_while_starting,
            "model gone": self.model_gone,
            "model dies while it answers": self.model_dies_answering,
            "disk full": self.disk_full,
            "clock three days ahead": self.clock_forward,
            "clock back before the start": self.clock_back,
            "caches lost": self.caches_lost,
        }
        try:
            for name, happen in disasters.items():
                if not self.args.only or any(only in name for only in self.args.only):
                    self.alive(name, happen)
        finally:
            self.body.stop()
        summary = {"schema_version": 1, "seed": self.args.seed, "first_start_to_first_thought": round(first, 1),
                   "disasters": self.report, "passed": all(note["passed"] for note in self.report)}
        (self.root / "summary.json").write_text(json.dumps(summary, ensure_ascii=False, indent=2) + "\n")
        if summary["passed"]:  # only a failure needs its data directory
            shutil.rmtree(self.body.data, ignore_errors=True)
        return summary["passed"]


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", required=True)
    parser.add_argument("--evidence-dir", required=True, type=Path, help="must not exist")
    parser.add_argument("--only", action="append", help="part of a disaster's name; may be repeated")
    parser.add_argument("--kills", type=int, default=5)
    parser.add_argument("--outage", type=float, default=15, help="seconds without model or disk")
    parser.add_argument("--patience", type=float, default=120, help="seconds to wait for recovery")
    parser.add_argument("--seed", type=int, default=int(time.time()))
    parser.add_argument("--port", type=int, default=28990)
    parser.add_argument("--model-port", type=int, default=28991)
    return 0 if Drill(parser.parse_args()).run() else 1


if __name__ == "__main__":
    sys.exit(main())
