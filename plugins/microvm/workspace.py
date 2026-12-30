"""A versioned `/work` folder for each VM, kept by LayerFS.

LayerFS (https://github.com/Ephemeral-AI-Lab/layerfs, MIT) stores a folder as
commits and branches in one local store and mounts a branch as a normal folder.
The plugin downloads a pinned release and checks its SHA-256; nothing of it is
bundled. The branch is mounted on this host and shared into the VM, so a commit
or a rollback works while the VM runs and is seen there at once.

What is not committed is lost when the LayerFS process ends, so a running VM's
folder is committed by itself every `COMMIT_SECONDS`. A commit survives the end
of the process; LayerFS promises nothing for a power cut.

Not supported in `/work`: extended attributes, named pipes, and changing a
file's owner.
"""

from __future__ import annotations

import errno
import hashlib
import json
import os
import platform
import secrets
import shutil
import subprocess
import sys
import tarfile
import threading
import urllib.request
from pathlib import Path
from typing import Any

from config import file_lock, read_json, write_json

COMMIT_SECONDS = 30
HISTORY_ROWS = 30
AUTO_LABEL = "auto"
STORE = "work"

# `config.json` may name another release in the same shape under "layerfs".
RELEASE = {
    "version": "2.0.1",
    "url": "https://github.com/Ephemeral-AI-Lab/layerfs/releases/download/v2.0.1",
    "sha256": {
        "layerfs-v2.0.1-linux-x86_64.tar.gz": "a8858b59cb8df4a885782450fbdfe571eaea0cdf22ce03bd6566bf35d4c15560",
        "layerfs-v2.0.1-bundle-linux-x86_64.tar.gz": "07415d33c5a1f679ba09c353f103a35fb8f4205b04ffa52da80d7e99c8f12fa3",
        "layerfs-v2.0.1-linux-aarch64.tar.gz": "4489c8eba1d27bd09616ba97f7144641aa70d018628bde05979d1a6edda5215d",
        "layerfs-v2.0.1-bundle-linux-aarch64.tar.gz": "c30ed7cc1d373fd99414f27c21c28f6d406b4de7f382adcc2915ba1a25f0051d",
    },
}
# A container image for machines this plugin does not use: 1.2 of the 1.3 GB.
LEFT_OUT = "sandbox-image.tar"
NEEDED_BYTES = 400 << 20


class WorkspaceError(Exception):
    """A workspace operation that did not happen, with the reason."""


class _Hashed:
    """A download that is hashed while it is unpacked."""

    def __init__(self, stream):
        self.stream, self.digest = stream, hashlib.sha256()

    def read(self, size: int = -1) -> bytes:
        data = self.stream.read(size)
        self.digest.update(data)
        return data


class Workspaces:
    def __init__(self, data_dir: Path, release: dict[str, Any] | None = None):
        # A short name: LayerFS puts sockets below it, whose paths may have
        # at most 107 characters.
        self.root = data_dir / "lfs"
        self.engines = self.root / "engine"
        self.release = release or RELEASE
        self.state_path = self.root / "workspaces.json"
        self.lock_path = self.root / "workspaces.lock"
        self.errors: dict[str, str] = {}
        self.installing: threading.Thread | None = None

    # --- the engine -------------------------------------------------------

    def unsupported(self) -> str | None:
        if not sys.platform.startswith("linux"):
            return "needs Linux"
        if not shutil.which("fusermount3"):
            return "needs fusermount3 (package fuse3)"
        if os.getuid() == 0:
            return "LayerFS does not mount as root; run Shenko as an ordinary user"
        return None

    def _program(self) -> Path:
        return self.engines / self.release["version"] / "bin" / "layerfs"

    def installed(self) -> bool:
        return self._program().is_file()

    def begin_install(self, wait_seconds: float = 60) -> dict[str, Any]:
        """The download can outlast one call, so it goes on by itself and the
        status tells how it ended."""
        if self.installing is None or not self.installing.is_alive():
            if reason := self.unsupported():
                raise WorkspaceError(f"versioned /work is not available here: {reason}")
            self.errors.pop("engine", None)

            def run() -> None:
                try:
                    self.install()
                except Exception as error:  # told in the status
                    self.errors["engine"] = str(error)[:400]

            self.installing = threading.Thread(target=run, name="microvm-work-install", daemon=True)
            self.installing.start()
        self.installing.join(wait_seconds)
        if self.installing.is_alive():
            return {"outcome": "downloading", "version": self.release["version"]}
        if error := self.errors.get("engine"):
            raise WorkspaceError(error)
        return {"outcome": "installed", "version": self.release["version"]}

    def install(self) -> dict[str, Any]:
        """Download the pinned release, check it, then put it in place at once."""
        if reason := self.unsupported():
            raise WorkspaceError(f"versioned /work is not available here: {reason}")
        version = self.release["version"]
        self.engines.mkdir(parents=True, exist_ok=True)
        with file_lock(self.root / "engine.lock"):
            if self.installed():
                return {"outcome": "already_installed", "version": version}
            free = shutil.disk_usage(self.engines).free
            if free < NEEDED_BYTES:
                raise WorkspaceError(f"needs {NEEDED_BYTES >> 20} MiB of free disk, {free >> 20} MiB are free")
            arch = {"arm64": "aarch64", "amd64": "x86_64"}.get(platform.machine(), platform.machine())
            staged = self.engines / f".{version}"
            shutil.rmtree(staged, ignore_errors=True)
            staged.mkdir()
            try:
                for name in (f"layerfs-v{version}-linux-{arch}.tar.gz", f"layerfs-v{version}-bundle-linux-{arch}.tar.gz"):
                    if name not in self.release["sha256"]:
                        raise WorkspaceError(f"release {version} has no known digest for {arch}")
                    self._unpack(name, staged)
                said = subprocess.run([staged / "bin" / "layerfs", "--version"], capture_output=True, text=True, timeout=30)
                if said.returncode != 0:
                    raise WorkspaceError(f"layerfs does not run here: {said.stderr.strip()[-300:]}")
                staged.rename(self.engines / version)
            except (OSError, tarfile.TarError, EOFError) as error:
                raise WorkspaceError(f"the download failed: {error}") from error
            finally:
                shutil.rmtree(staged, ignore_errors=True)
        return {"outcome": "installed", "version": version}

    def _unpack(self, name: str, target: Path) -> None:
        with urllib.request.urlopen(f"{self.release['url']}/{name}", timeout=60) as response:
            source = _Hashed(response)
            with tarfile.open(fileobj=source, mode="r|gz") as archive:
                for member in archive:
                    if not member.name.endswith(LEFT_OUT):
                        archive.extract(member, target, filter="data")
            while source.read(1 << 20):
                pass
        if source.digest.hexdigest() != self.release["sha256"][name]:
            raise WorkspaceError(f"{name} does not have the pinned SHA-256; nothing was installed")

    def _run(self, *words: str) -> dict[str, Any]:
        env = {**os.environ, "LAYERFS_ROOT": str(self.root), "LAYERFS_CALLER": "shenko"}
        try:
            done = subprocess.run(
                [self._program(), *words, "--json"], env=env, stdin=subprocess.DEVNULL,
                capture_output=True, text=True, timeout=120,
            )
        except subprocess.TimeoutExpired as error:
            raise WorkspaceError(f"layerfs {words[0]} {words[1]} gave no answer in 120 seconds") from error
        if done.returncode != 0:
            raise WorkspaceError((done.stderr or done.stdout).strip()[-600:] or f"layerfs ended with {done.returncode}")
        try:
            return json.loads(done.stdout)
        except ValueError:
            return {}

    # --- one VM's folder --------------------------------------------------

    def share_dir(self, vm: str) -> Path:
        """What the VM mounts. The branch sits below it in `tree`, so another
        branch can take its place while the VM runs."""
        return self.root / "share" / vm

    def _tree(self, vm: str) -> Path:
        return self.share_dir(vm) / "tree"

    def _load(self) -> dict[str, Any]:
        state = read_json(self.state_path, {})
        return state if isinstance(state, dict) else {}

    def _mounted(self, vm: str) -> bool:
        """Also clears a mount whose process is gone."""
        tree = self._tree(vm)
        try:
            os.statvfs(tree)  # asks the process; `stat` may answer from memory
        except FileNotFoundError:
            return False
        except OSError as error:
            if error.errno not in (errno.ENOTCONN, errno.EIO, errno.ECONNABORTED):
                raise WorkspaceError(f"{tree}: {error}") from error
            try:
                done = subprocess.run(["fusermount3", "-u", "-z", str(tree)], capture_output=True, text=True, timeout=30)
            except subprocess.TimeoutExpired as late:
                raise WorkspaceError(f"{tree}: the mount left behind could not be cleared in 30 seconds") from late
            if done.returncode != 0:
                raise WorkspaceError(f"{tree}: the mount left behind could not be cleared: {done.stderr.strip()[-300:]}") from error
            return False
        return os.path.ismount(tree)

    def _mount(self, vm: str, branch: str) -> None:
        self._tree(vm).mkdir(parents=True, exist_ok=True)
        self._run("workspace", "mount", f"{STORE}/{vm}", branch, "--host",
                  "--name", f"{vm}-{branch}", "--path", str(self._tree(vm)))

    def _mount_name(self, vm: str) -> str:
        return f"host:{vm}-{self._known(vm)['branch']}"

    def attach(self, vm: str) -> Path:
        """Mount the VM's folder, with everything that was committed."""
        with file_lock(self.lock_path):
            state = self._load()
            if vm not in state:
                # Each step asks first: an earlier attempt may have ended here.
                if not (self.root / "home").is_dir():
                    self._run("home", "init")
                projects = {item["store"]: item["projects"] for item in self._run("store", "list").get("items", [])}
                if STORE not in projects:
                    self._run("store", "create", STORE)
                if vm not in projects.get(STORE, []):
                    empty = self.root / "empty"
                    empty.mkdir(exist_ok=True)
                    self._run("project", "init", f"{STORE}/{vm}", str(empty))
                if all(item["branch"] != "b1" for item in self._run("branch", "list", f"{STORE}/{vm}").get("items", [])):
                    self._run("branch", "fork", f"{STORE}/{vm}", "b1")
                state[vm] = {"branch": "b1", "branches": ["b1"]}
                write_json(self.state_path, state)
            # Until this succeeds, the VM runs without the folder: the regular
            # commit must not mount it later and make it look healthy.
            self._set_attached(vm, False)
            if not self._mounted(vm):
                self._mount(vm, state[vm]["branch"])
            self._set_attached(vm, True)
            self.errors.pop(vm, None)
            return self.share_dir(vm)

    def _set_attached(self, vm: str, attached: bool) -> None:
        state = self._load()
        if vm in state and state[vm].get("attached") != attached:
            state[vm]["attached"] = attached
            write_json(self.state_path, state)

    def names(self) -> list[str]:
        return list(self._load())

    def _known(self, vm: str) -> dict[str, Any]:
        known = self._load().get(vm)
        if known is None:
            raise WorkspaceError(f"VM {vm!r} has no versioned /work; install the engine and start the VM")
        if new := known.get("switching"):
            # A rollback ended before it could write down which branch it left mounted.
            if self._mounted(vm):
                try:
                    self._run("workspace", "commit", f"host:{vm}-{new}", "-m", AUTO_LABEL)
                    known["branch"] = new
                except WorkspaceError:
                    self._run("workspace", "commit", f"host:{vm}-{known['branch']}", "-m", AUTO_LABEL)
            del known["switching"]
            write_json(self.state_path, {**self._load(), vm: known})
        return known

    def _commit(self, vm: str, label: str) -> dict[str, Any]:
        done = self._run("workspace", "commit", self._mount_name(vm), "-m", label)
        return {"commit": done.get("commit"), "changed": not done.get("unchanged", False)}

    def commit(self, vm: str, label: str = "") -> dict[str, Any]:
        with file_lock(self.lock_path):
            if not self._mounted(vm):
                raise WorkspaceError(f"/work of VM {vm!r} is not mounted; start the VM")
            done = self._commit(vm, label or "saved")
            if label and not done["changed"]:
                # The regular commit was first. The label belongs to that one.
                state = self._load()
                state[vm].setdefault("labels", {})[done["commit"][:14]] = label
                write_json(self.state_path, state)
            return {"vm": vm, **done}

    def commit_regular(self, vm: str, running: bool) -> None:
        """The regular commit. A folder whose VM has ended by itself is saved
        too, for as long as it is mounted. A failure is told in the status."""
        try:
            with file_lock(self.lock_path):
                if vm not in self._load():
                    return
                if not self._mounted(vm):
                    # `running` may be old by now; a stop that came between has
                    # taken the folder away, and it stays away.
                    if not running or not self._known(vm).get("attached"):
                        return
                    # The process ended under a running VM: back to the last commit.
                    self._mount(vm, self._known(vm)["branch"])
                self._commit(vm, AUTO_LABEL)
            self.errors.pop(vm, None)
        except (WorkspaceError, OSError) as error:
            self.errors[vm] = str(error)[:400]

    def detach(self, vm: str) -> None:
        with file_lock(self.lock_path):
            if vm in self._load() and self._mounted(vm):
                self._commit(vm, AUTO_LABEL)
                self._run("workspace", "unmount", self._mount_name(vm))
            self._set_attached(vm, False)

    def history(self, vm: str, commit: str = "") -> dict[str, Any]:
        """Every branch with its commits, newest first, or only what is at and
        before `commit`. A rollback starts a new branch, so what came after the
        chosen commit stays reachable."""
        with file_lock(self.lock_path):
            known = self._known(vm)
            branches = []
            for name in reversed(known["branches"]):
                try:
                    listed = self._run("commit", "list", f"{STORE}/{vm}", name, "--limit", "1000",
                                       *(["--at", commit] if commit else []))
                except WorkspaceError as error:
                    if commit and "NotFound" in str(error):
                        continue
                    raise
                labels = known.get("labels", {})
                found = [{"commit": item["commit"][:14],
                          "label": labels.get(item["commit"][:14], item.get("message", ""))}
                         for item in listed.get("items", [])]
                shown, rest = found[:HISTORY_ROWS], found[HISTORY_ROWS:]
                branches.append({
                    "branch": name,
                    "current": name == known["branch"],
                    "from": listed.get("forked_from"),
                    "commits": shown,
                    **({"older": rest[0]["commit"],
                        "older_labelled": [item for item in rest if item["label"] != AUTO_LABEL]} if rest else {}),
                })
            if commit and not branches:
                raise WorkspaceError(f"VM {vm!r} has no commit {commit!r}")
            return {"vm": vm, "branches": branches}

    def changes(self, vm: str, commit: str) -> dict[str, Any]:
        """The paths that differ between a commit and now."""
        with file_lock(self.lock_path):
            branch = self._known(vm)["branch"]
            if self._mounted(vm):
                self._commit(vm, AUTO_LABEL)
            found = self._run("commit", "diff", f"{STORE}/{vm}", branch, "--from", commit, "--limit", "200")
            return {"vm": vm, "from": commit, "changes": found.get("items", []), "more": "next_cursor" in found}

    def rollback(self, vm: str, commit: str) -> dict[str, Any]:
        """Put `/work` back to a commit. What is there now is committed first."""
        with file_lock(self.lock_path):
            known, mount_name = self._known(vm), self._mount_name(vm)
            state = self._load()
            mounted = self._mounted(vm)
            left = self._commit(vm, "before rollback")["commit"] if mounted else None
            new = f"b{len(known['branches']) + 1}-{secrets.token_hex(2)}"
            for source in reversed(known["branches"]):
                try:
                    self._run("branch", "fork", f"{STORE}/{vm}", new, source, "--at", commit)
                    break
                except WorkspaceError as error:
                    if "NotFound" not in str(error):
                        raise
            else:
                raise WorkspaceError(f"VM {vm!r} has no commit {commit!r}")
            # Named from here on, also when the switch below does not happen.
            known["branches"].append(new)
            state[vm] = {**known, "switching": new}
            write_json(self.state_path, state)
            if mounted:
                try:
                    self._run("workspace", "unmount", mount_name)
                except WorkspaceError as error:
                    raise WorkspaceError(f"nothing changed: a file in /work is still open. {error}") from error
                self._mount_instead(vm, new, known["branch"])
            state[vm] = {**known, "branch": new}
            write_json(self.state_path, state)
            return {"vm": vm, "commit": commit, "branch": new, "before": left}

    def _mount_instead(self, vm: str, new: str, old: str) -> None:
        """Mount `new`, or put `old` back. Which branch is current is written
        only after this, so a failure never moves the content later."""
        try:
            self._mount(vm, new)
        except (WorkspaceError, OSError) as error:
            try:
                if self._mounted(vm):  # it came up after all, too late to tell
                    self._run("workspace", "unmount", f"host:{vm}-{new}", "--discard")
                self._mount(vm, old)
            except (WorkspaceError, OSError) as again:
                raise WorkspaceError(
                    f"not rolled back: {error}. /work is away for now, because its content from before could not be "
                    f"mounted either: {again}. Nothing is lost; the regular commit tries again"
                ) from error
            raise WorkspaceError(f"not rolled back, /work is as it was before: {error}") from error

    def delete(self, vm: str) -> dict[str, Any]:
        """Delete the folder and its whole history. The caller makes sure that
        no VM is using it."""
        with file_lock(self.lock_path):
            state = self._load()
            self._known(vm)
            if self._mounted(vm):
                self._run("workspace", "unmount", self._mount_name(vm), "--discard")
            self._run("project", "delete", f"{STORE}/{vm}")
            state.pop(vm)
            write_json(self.state_path, state)
            shutil.rmtree(self.share_dir(vm), ignore_errors=True)
            # LayerFS returns the space only after its own process has gone,
            # which happens by itself some time after the last folder left.
            (self.root / "compact-due").touch()
            return {"vm": vm, "outcome": "deleted"}

    def compact_when_due(self) -> None:
        due = self.root / "compact-due"
        if not due.exists():
            return
        with file_lock(self.lock_path):
            if any(self._mounted(vm) for vm in self._load()):
                return
            try:
                self._run("store", "compact", STORE)
            except WorkspaceError as error:
                if "Conflict" in str(error):
                    return
                raise
            due.unlink()

    def _stored_mib(self) -> int:
        """All folders with their whole history."""
        folder = self.root / "home" / "store" / STORE
        return sum(entry.stat().st_size for entry in folder.glob("store.sqlite*")) >> 20

    def status(self, vm: str | None = None) -> dict[str, Any]:
        if vm is None:
            reason = self.unsupported()
            return {"engine": "layerfs", "version": self.release["version"],
                    "installed": self.installed(), "available": reason is None, "reason": reason,
                    "stored_mib": self._stored_mib(), "downloading": self.installing is not None and self.installing.is_alive(),
                    "last_error": self.errors.get("engine") or self.errors.get("store")}
        known = self._load().get(vm)
        if known is None:
            return {"versioned": False, "last_error": self.errors.get(vm)}
        return {"versioned": True, "attached": bool(known.get("attached")),
                "guest_path": "/work", "branch": known["branch"],
                "commits_every_seconds": COMMIT_SECONDS, "last_error": self.errors.get(vm)}


class CommitLoop:
    """Commits the mounted folders until it is stopped."""

    def __init__(self, workspaces: Workspaces, running, seconds: float = COMMIT_SECONDS):
        self.workspaces, self.running, self.seconds = workspaces, running, seconds
        self.stopped = threading.Event()
        self.thread = threading.Thread(target=self._loop, name="microvm-work-commits", daemon=True)
        self.thread.start()

    def _loop(self) -> None:
        while not self.stopped.wait(self.seconds):
            self.once()

    def once(self) -> None:
        running = set(self.running())
        for vm in self.workspaces.names():
            self.workspaces.commit_regular(vm, vm in running)
        try:
            self.workspaces.compact_when_due()
        except (WorkspaceError, OSError) as error:
            self.workspaces.errors["store"] = str(error)[:400]

    def stop(self) -> None:
        self.stopped.set()
