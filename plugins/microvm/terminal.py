"""Interactive programs inside a VM, over `hbx terminal`.

Input and output are lines of JSON. What was printed is kept in a bounded
buffer and read by position, so nothing waits for a reader.
"""

from __future__ import annotations

import base64
import json
import secrets
import shlex
import threading
from typing import Any

from hbx import Hbx, HbxError

KEPT_BYTES = 256 << 10
MAX_SESSIONS = 8
KEYS = {"SIGINT": b"\x03", "EOF": b"\x04", "SIGQUIT": b"\x1c", "SIGTSTP": b"\x1a"}


class Session:
    def __init__(self, hbx: Hbx, vm: str, command: str, cols: int, rows: int):
        self.id = f"pty-{secrets.token_hex(4)}"
        self.hbx, self.vm, self.command = hbx, vm, command
        self.output, self.dropped = bytearray(), 0
        self.ended: dict[str, Any] | None = None
        self.changed = threading.Condition()
        self.process = hbx.start("terminal", vm, "--cols", str(cols), "--rows", str(rows))
        self.complaint = b""
        threading.Thread(target=self._listen, daemon=True).start()
        threading.Thread(target=self._complain, daemon=True).start()
        if command:
            # The shell is replaced, so the program's end is the session's end.
            try:
                self.write(f"exec sh -c {shlex.quote(command)}\n".encode())
            except HbxError:
                self.process.kill()
                raise

    def _complain(self) -> None:
        for line in self.process.stderr:
            self.complaint = (self.complaint + line)[-2000:]

    def _listen(self) -> None:
        ended = {"state": "unknown", "exit_code": None, "error": "the connection ended without a result"}
        try:
            for line in self.process.stdout:
                ended = self._take(json.loads(line)) or ended
        except Exception as exc:
            ended = {"state": "unknown", "exit_code": None, "error": f"hbx sent something unreadable: {exc}"[:300]}
            self.process.kill()
        # Whatever happened, the session ends: its readers and its place are waiting.
        code = self.process.wait()
        with self.changed:
            if ended["state"] != "completed" and self.complaint:
                said = self.hbx.refusal(code, "", self.complaint.decode(errors="replace"))
                ended["error"] = str(said)
                if said.code in ("sign_in", "not_found", "conflict") and not self.dropped + len(self.output):
                    ended["state"] = "refused"  # Nothing was started.
            self.ended = ended
            self.changed.notify_all()

    def _take(self, message: dict[str, Any]) -> dict[str, Any] | None:
        """Keep what was printed, or return how it ended."""
        if message["type"] == "exit":
            state = message.get("state") or "unknown"
            return {
                "state": state,
                "exit_code": message.get("exit_code") if state == "completed" else None,
                "error": message.get("error", ""),
            }
        if message["type"] == "output":
            with self.changed:
                self.output += base64.b64decode(message.get("data") or "")
                extra = max(0, len(self.output) - KEPT_BYTES)
                del self.output[:extra]
                self.dropped += extra
                self.changed.notify_all()
        return None

    def _send(self, message: dict[str, Any]) -> None:
        try:
            self.process.stdin.write(json.dumps(message).encode() + b"\n")
            self.process.stdin.flush()
        except (OSError, ValueError) as exc:
            raise HbxError(f"session {self.id} is over; this input may not have arrived", "unknown") from exc

    def write(self, data: bytes) -> None:
        for start in range(0, len(data), 4096):
            self._send({"type": "input", "data": base64.b64encode(data[start : start + 4096]).decode()})

    def close(self) -> None:
        try:
            self._send({"type": "close"})
            self.process.wait(5)
        except Exception:
            self.process.kill()

    def read(self, offset: int, limit: int, wait_ms: int) -> dict[str, Any]:
        with self.changed:
            self.changed.wait_for(lambda: self.ended or self.dropped + len(self.output) > offset, wait_ms / 1000)
            start = max(offset, self.dropped)
            piece = bytes(self.output[start - self.dropped :][:limit])
            return {
                **self.summary(),
                "output": piece.decode(errors="replace"),
                "next_offset": start + len(piece),
                "lost_bytes": start - offset,
                "more": start + len(piece) < self.dropped + len(self.output),
            }

    def summary(self) -> dict[str, Any]:
        return {
            "session_id": self.id, "vm": self.vm, "command": self.command,
            "running": self.ended is None, "ended": self.ended,
            "bytes": self.dropped + len(self.output),
        }


class Terminals:
    def __init__(self, hbx: Hbx):
        self.hbx = hbx
        self.sessions: dict[str, Session] = {}
        self.lock = threading.Lock()

    def open(self, vm: str, command: str, cols: int, rows: int) -> Session:
        with self.lock:
            for old in [s.id for s in self.sessions.values() if s.ended][: max(0, len(self.sessions) - MAX_SESSIONS + 1)]:
                del self.sessions[old]
            if len(self.sessions) >= MAX_SESSIONS:
                raise HbxError(f"{MAX_SESSIONS} sessions are open; stop one first", "conflict")
            session = Session(self.hbx, vm, command, cols, rows)
            self.sessions[session.id] = session
            return session

    def get(self, session_id: str) -> Session:
        session = self.sessions.get(session_id)
        if session is None:
            raise HbxError(f"there is no session {session_id!r}", "not_found")
        return session

    def list(self, vm: str | None = None) -> list[dict[str, Any]]:
        return [s.summary() for s in list(self.sessions.values()) if vm in (None, s.vm)]
