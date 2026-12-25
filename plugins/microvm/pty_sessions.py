"""Interactive background PTY session manager for local MicroVMs.

Every session executes strictly inside a named MicroVM over its isolated per-VM
OpenSSH configuration (`ssh -F <ssh_config> -tt ... -- <vm_name> <command>`),
wrapped in a local PTY channel so remote interactive CLIs (such as OAuth login
flows) flush prompts immediately, accept stdin writes and Ctrl-C/signals, and
stream output into a bounded byte-offset ring buffer without blocking.

Arbitrary commands are NEVER executed directly on the Shenko host.
"""

from __future__ import annotations

import contextlib
import errno
import fcntl
import os
import pty
import select
import signal
import struct
import subprocess
import termios
import threading
import time
import uuid
from pathlib import Path
from typing import Any

DEFAULT_BUFFER_BYTES = 256 * 1024
MAX_READ_BYTES = 12000
MAX_WRITE_BYTES = 16384
MAX_SESSIONS = 16
DEFAULT_IDLE_TIMEOUT_SECS = 1800
MAX_IDLE_TIMEOUT_SECS = 7200
MIN_IDLE_TIMEOUT_SECS = 30
EXITED_RETENTION_SECS = 600
REAPER_INTERVAL_SECS = 15.0

PTY_SSH_OPTIONS = [
    "BatchMode=yes",
    "StrictHostKeyChecking=yes",
    "ConnectTimeout=15",
    "ServerAliveInterval=15",
    "ServerAliveCountMax=4",
    "ForwardAgent=no",
    "ForwardX11=no",
    "ClearAllForwardings=yes",
]

ALLOWED_SIGNALS = frozenset({"SIGINT", "SIGTERM", "SIGKILL", "SIGHUP", "EOF"})


class PtyError(Exception):
    """Typed operational error for MicroVM interactive PTY sessions."""


def _set_winsize(fd: int, rows: int, cols: int) -> None:
    with contextlib.suppress(OSError):
        winsize = struct.pack("HHHH", rows, cols, 0, 0)
        fcntl.ioctl(fd, termios.TIOCSWINSZ, winsize)


def _utc_iso(ts: float | None) -> str | None:
    if ts is None:
        return None
    return time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(ts))


class _PtySession:
    """One background interactive SSH PTY session with a bounded ring buffer."""

    def __init__(
        self,
        *,
        session_id: str,
        vm_name: str,
        command: str,
        proc: subprocess.Popen,
        master_fd: int,
        max_buffer_bytes: int,
        idle_timeout_secs: int,
    ) -> None:
        self.session_id = session_id
        self.vm_name = vm_name
        self.command = command
        self.proc = proc
        self.master_fd: int | None = master_fd
        self.max_buffer_bytes = max(1024, int(max_buffer_bytes))
        self.idle_timeout_secs = idle_timeout_secs

        now = time.time()
        self.started_at = now
        self.exited_at: float | None = None
        self.last_activity_at = now
        self.last_activity_mono = time.monotonic()

        self.exit_code: int | None = None
        self.running = True
        self.closed_reason: str | None = None

        self._buf = bytearray()
        self.base_offset = 0
        self.total_bytes = 0
        self.dropped_bytes = 0

        self._lock = threading.Lock()
        self._cond = threading.Condition(self._lock)
        self._reader = threading.Thread(target=self._read_loop, name=f"microvm-pty-{session_id}", daemon=True)
        self._reader.start()

    def _close_master_locked(self) -> None:
        fd = self.master_fd
        if fd is not None:
            self.master_fd = None
            with contextlib.suppress(OSError):
                os.close(fd)

    def _append_locked(self, chunk: bytes) -> None:
        if not chunk:
            return
        self._buf.extend(chunk)
        self.total_bytes += len(chunk)
        overflow = len(self._buf) - self.max_buffer_bytes
        if overflow > 0:
            del self._buf[:overflow]
            self.base_offset += overflow
            self.dropped_bytes += overflow
        self.last_activity_at = time.time()
        self.last_activity_mono = time.monotonic()
        self._cond.notify_all()

    def _read_loop(self) -> None:
        try:
            while True:
                with self._lock:
                    fd = self.master_fd
                if fd is None:
                    break
                try:
                    ready, _, _ = select.select([fd], [], [], 0.2)
                except (OSError, ValueError):
                    break
                if ready:
                    try:
                        chunk = os.read(fd, 8192)
                    except OSError as exc:
                        if exc.errno in (errno.EIO, errno.EBADF):
                            break
                        if exc.errno == errno.EINTR:
                            continue
                        break
                    if not chunk:
                        break
                    with self._lock:
                        self._append_locked(chunk)
                else:
                    if self.proc.poll() is not None:
                        # Drain any final bytes buffered in the PTY before exiting.
                        with contextlib.suppress(OSError, ValueError):
                            while True:
                                r2, _, _ = select.select([fd], [], [], 0.02)
                                if not r2:
                                    break
                                tail = os.read(fd, 8192)
                                if not tail:
                                    break
                                with self._lock:
                                    self._append_locked(tail)
                        break
        finally:
            returncode = self.proc.poll()
            if returncode is None:
                with contextlib.suppress(subprocess.TimeoutExpired, OSError):
                    returncode = self.proc.wait(timeout=2.0)
            with self._lock:
                self._close_master_locked()
                self.running = False
                self.exit_code = returncode
                if self.exited_at is None:
                    self.exited_at = time.time()
                self.last_activity_at = time.time()
                self.last_activity_mono = time.monotonic()
                self._cond.notify_all()

    def summary(self) -> dict[str, Any]:
        with self._lock:
            return {
                "session_id": self.session_id,
                "vm": self.vm_name,
                "command": self.command,
                "running": self.running,
                "exit_code": self.exit_code,
                "total_bytes": self.total_bytes,
                "base_offset": self.base_offset,
                "dropped_bytes": self.dropped_bytes,
                "started_at": _utc_iso(self.started_at),
                "exited_at": _utc_iso(self.exited_at),
                "last_activity_at": _utc_iso(self.last_activity_at),
                "closed_reason": self.closed_reason,
            }

    def read(self, offset: int | None = None, max_bytes: int = MAX_READ_BYTES, wait_ms: int = 0) -> dict[str, Any]:
        limit = max(1, min(int(max_bytes), MAX_READ_BYTES))
        wait_secs = max(0.0, min(float(wait_ms) / 1000.0, 10.0))
        deadline = time.monotonic() + wait_secs

        with self._cond:
            requested = self.base_offset if offset is None else max(0, int(offset))
            while self.running and self.total_bytes <= requested:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    break
                self._cond.wait(timeout=remaining)

            self.last_activity_at = time.time()
            self.last_activity_mono = time.monotonic()

            truncated = requested < self.base_offset
            dropped_before = (self.base_offset - requested) if truncated else 0
            actual_start = max(requested, self.base_offset)
            rel_start = actual_start - self.base_offset
            available = len(self._buf) - rel_start
            take = max(0, min(available, limit))
            raw = bytes(self._buf[rel_start : rel_start + take])
            next_offset = actual_start + take

            return {
                "session_id": self.session_id,
                "vm": self.vm_name,
                "command": self.command,
                "running": self.running,
                "exit_code": self.exit_code,
                "offset": actual_start,
                "next_offset": next_offset,
                "total_bytes": self.total_bytes,
                "base_offset": self.base_offset,
                "dropped_bytes": self.dropped_bytes,
                "truncated": truncated,
                "dropped_before_offset": dropped_before,
                "has_more": next_offset < self.total_bytes,
                "output": raw.decode("utf-8", errors="replace"),
                "started_at": _utc_iso(self.started_at),
                "exited_at": _utc_iso(self.exited_at),
                "last_activity_at": _utc_iso(self.last_activity_at),
                "closed_reason": self.closed_reason,
            }

    def write(self, data: str, append_newline: bool = False) -> dict[str, Any]:
        payload = (data + ("\n" if append_newline else "")).encode("utf-8")
        if len(payload) > MAX_WRITE_BYTES:
            raise PtyError(f"write payload exceeds {MAX_WRITE_BYTES} bytes")
        with self._lock:
            if not self.running or self.master_fd is None:
                raise PtyError(f"PTY session {self.session_id!r} is no longer running (exit_code={self.exit_code})")
            fd = self.master_fd
            self.last_activity_at = time.time()
            self.last_activity_mono = time.monotonic()
        written = 0
        view = memoryview(payload)
        while written < len(payload):
            try:
                n = os.write(fd, view[written:])
            except OSError as exc:
                raise PtyError(f"write to PTY session {self.session_id!r} failed: {exc}") from exc
            if n <= 0:
                break
            written += n
        with self._lock:
            return {
                "session_id": self.session_id,
                "vm": self.vm_name,
                "written_bytes": written,
                "running": self.running,
                "exit_code": self.exit_code,
            }

    def send_signal(self, signal_name: str) -> dict[str, Any]:
        sig_upper = str(signal_name or "SIGINT").upper()
        if sig_upper not in ALLOWED_SIGNALS:
            raise PtyError(f"unsupported signal {signal_name!r}: choose one of {sorted(ALLOWED_SIGNALS)}")
        with self._lock:
            if not self.running:
                return {
                    "session_id": self.session_id,
                    "vm": self.vm_name,
                    "signal": sig_upper,
                    "delivered": False,
                    "running": False,
                    "exit_code": self.exit_code,
                }
            fd = self.master_fd
            pid = self.proc.pid
            self.last_activity_at = time.time()
            self.last_activity_mono = time.monotonic()

        # SIGINT and EOF go through the PTY line discipline so ssh -tt relays
        # them cleanly to the remote foreground process group inside the VM.
        if sig_upper == "SIGINT" and fd is not None:
            with contextlib.suppress(OSError):
                os.write(fd, b"\x03")
        elif sig_upper == "EOF" and fd is not None:
            with contextlib.suppress(OSError):
                os.write(fd, b"\x04")
        else:
            sig_num = {
                "SIGINT": signal.SIGINT,
                "SIGTERM": signal.SIGTERM,
                "SIGKILL": signal.SIGKILL,
                "SIGHUP": signal.SIGHUP,
            }[sig_upper]
            with contextlib.suppress(ProcessLookupError, OSError):
                os.killpg(pid, sig_num)

        return {
            "session_id": self.session_id,
            "vm": self.vm_name,
            "signal": sig_upper,
            "delivered": True,
            "running": self.proc.poll() is None,
            "exit_code": self.proc.poll(),
        }

    def stop(self, force: bool = False, reason: str = "stopped") -> dict[str, Any]:
        with self._lock:
            if self.closed_reason is None:
                self.closed_reason = reason
            pid = self.proc.pid
            was_running = self.running

        if was_running:
            if not force:
                with contextlib.suppress(ProcessLookupError, OSError):
                    os.killpg(pid, signal.SIGTERM)
                deadline = time.monotonic() + 2.0
                while time.monotonic() < deadline and self.proc.poll() is None:
                    time.sleep(0.05)
            if self.proc.poll() is None:
                with contextlib.suppress(ProcessLookupError, OSError):
                    os.killpg(pid, signal.SIGKILL)
                with contextlib.suppress(subprocess.TimeoutExpired, OSError):
                    self.proc.wait(timeout=2.0)

        with self._lock:
            self._close_master_locked()
        self._reader.join(timeout=3.0)
        info = self.summary()
        info["outcome"] = "stopped" if was_running else "already_exited"
        return info

    def is_idle_expired(self, now_mono: float) -> bool:
        with self._lock:
            return self.running and (now_mono - self.last_activity_mono) >= self.idle_timeout_secs

    def is_exited_expired(self, now_ts: float, retention_secs: float) -> bool:
        with self._lock:
            return (not self.running) and self.exited_at is not None and (now_ts - self.exited_at) >= retention_secs


class PtySessionManager:
    """Manages bounded interactive MicroVM SSH PTY sessions and automatic reaping."""

    def __init__(
        self,
        *,
        max_buffer_bytes: int = DEFAULT_BUFFER_BYTES,
        max_sessions: int = MAX_SESSIONS,
        exited_retention_secs: float = EXITED_RETENTION_SECS,
        reaper_interval_secs: float = REAPER_INTERVAL_SECS,
    ) -> None:
        self.max_buffer_bytes = max_buffer_bytes
        self.max_sessions = max_sessions
        self.exited_retention_secs = exited_retention_secs
        self._sessions: dict[str, _PtySession] = {}
        self._lock = threading.Lock()
        self._shutdown = threading.Event()
        self._reaper = threading.Thread(
            target=self._reaper_loop,
            args=(reaper_interval_secs,),
            name="microvm-pty-reaper",
            daemon=True,
        )
        self._reaper.start()

    def _reaper_loop(self, interval: float) -> None:
        while not self._shutdown.wait(interval):
            self.reap()

    def reap(self) -> int:
        """Terminate idle-expired sessions and purge old exited tombstones."""
        now_mono = time.monotonic()
        now_ts = time.time()
        to_stop: list[_PtySession] = []
        removed = 0
        with self._lock:
            for sid, sess in list(self._sessions.items()):
                if sess.is_idle_expired(now_mono):
                    to_stop.append(sess)
                elif sess.is_exited_expired(now_ts, self.exited_retention_secs):
                    self._sessions.pop(sid, None)
                    removed += 1
        for sess in to_stop:
            sess.stop(force=False, reason="idle_timeout")
        return removed + len(to_stop)

    def start(
        self,
        *,
        vm_name: str,
        ssh_config: Path,
        command: str,
        cols: int = 120,
        rows: int = 32,
        idle_timeout_seconds: int = DEFAULT_IDLE_TIMEOUT_SECS,
        initial_wait_ms: int = 300,
    ) -> dict[str, Any]:
        if not command or not command.strip():
            raise PtyError("command is empty")
        if "\x00" in command:
            raise PtyError("command contains NUL byte")
        if not ssh_config.is_file():
            raise PtyError(f"SSH config missing for VM {vm_name!r}: {ssh_config}")

        cols = max(20, min(int(cols), 400))
        rows = max(5, min(int(rows), 200))
        idle_timeout = max(MIN_IDLE_TIMEOUT_SECS, min(int(idle_timeout_seconds), MAX_IDLE_TIMEOUT_SECS))

        self.reap()
        with self._lock:
            live_count = sum(1 for s in self._sessions.values() if s.running)
            if live_count >= self.max_sessions:
                raise PtyError(
                    f"too many concurrent PTY sessions ({live_count}/{self.max_sessions}); stop an existing session first"
                )
            # Evict oldest exited tombstone if total map size exceeds 2 * max_sessions.
            if len(self._sessions) >= self.max_sessions * 2:
                exited = sorted(
                    (s for s in self._sessions.values() if not s.running),
                    key=lambda s: s.exited_at or 0.0,
                )
                for old in exited[: max(1, len(self._sessions) - self.max_sessions)]:
                    self._sessions.pop(old.session_id, None)

        master_fd, slave_fd = pty.openpty()
        _set_winsize(slave_fd, rows, cols)
        options = [word for opt in PTY_SSH_OPTIONS for word in ("-o", opt)]
        argv = ["ssh", "-F", str(ssh_config), "-tt", *options, "--", vm_name, command]

        def _attach_ctty() -> None:
            os.setsid()
            with contextlib.suppress(OSError):
                fcntl.ioctl(slave_fd, termios.TIOCSCTTY, 0)

        try:
            proc = subprocess.Popen(
                argv,
                stdin=slave_fd,
                stdout=slave_fd,
                stderr=slave_fd,
                preexec_fn=_attach_ctty,
                close_fds=True,
            )
        except Exception as exc:
            with contextlib.suppress(OSError):
                os.close(master_fd)
            with contextlib.suppress(OSError):
                os.close(slave_fd)
            raise PtyError(f"failed to start MicroVM PTY SSH channel: {exc}") from exc
        finally:
            with contextlib.suppress(OSError):
                os.close(slave_fd)

        session_id = f"pty-{uuid.uuid4().hex[:12]}"
        session = _PtySession(
            session_id=session_id,
            vm_name=vm_name,
            command=command,
            proc=proc,
            master_fd=master_fd,
            max_buffer_bytes=self.max_buffer_bytes,
            idle_timeout_secs=idle_timeout,
        )
        with self._lock:
            self._sessions[session_id] = session

        wait_ms = max(0, min(int(initial_wait_ms), 5000))
        snap = session.read(offset=0, max_bytes=MAX_READ_BYTES, wait_ms=wait_ms)
        snap["outcome"] = "started" if snap["running"] else "exited"
        snap["idle_timeout_seconds"] = idle_timeout
        return snap

    def _get(self, session_id: str) -> _PtySession:
        if not session_id or not isinstance(session_id, str):
            raise PtyError("session_id is required")
        with self._lock:
            sess = self._sessions.get(session_id)
        if sess is None:
            raise PtyError(f"PTY session {session_id!r} does not exist")
        return sess

    def read(
        self,
        session_id: str,
        *,
        offset: int | None = None,
        max_bytes: int = MAX_READ_BYTES,
        wait_ms: int = 0,
    ) -> dict[str, Any]:
        self.reap()
        return self._get(session_id).read(offset=offset, max_bytes=max_bytes, wait_ms=wait_ms)

    def write(self, session_id: str, data: str, *, append_newline: bool = False) -> dict[str, Any]:
        self.reap()
        return self._get(session_id).write(data, append_newline=append_newline)

    def signal(self, session_id: str, signal_name: str = "SIGINT") -> dict[str, Any]:
        self.reap()
        return self._get(session_id).send_signal(signal_name)

    def stop(self, session_id: str, *, force: bool = False, remove: bool = False) -> dict[str, Any]:
        sess = self._get(session_id)
        result = sess.stop(force=force, reason="stopped_by_caller")
        if remove:
            with self._lock:
                self._sessions.pop(session_id, None)
        return result

    def list(self, vm_name: str | None = None) -> dict[str, Any]:
        self.reap()
        with self._lock:
            items = [
                s.summary()
                for s in self._sessions.values()
                if vm_name is None or s.vm_name == vm_name
            ]
        items.sort(key=lambda item: (not item["running"], item["started_at"] or ""))
        return {
            "sessions": items,
            "running_count": sum(1 for i in items if i["running"]),
            "total_count": len(items),
            "max_sessions": self.max_sessions,
        }

    def stop_for_vm(self, vm_name: str) -> int:
        with self._lock:
            targets = [s for s in self._sessions.values() if s.vm_name == vm_name]
        for sess in targets:
            sess.stop(force=True, reason="vm_stopped")
            with self._lock:
                self._sessions.pop(sess.session_id, None)
        return len(targets)

    def shutdown(self) -> None:
        self._shutdown.set()
        with self._lock:
            targets = list(self._sessions.values())
            self._sessions.clear()
        for sess in targets:
            sess.stop(force=True, reason="plugin_shutdown")
