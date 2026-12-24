"""Downloads, checks, updates and rolls back the Camoucat browser.

Everything lives in the plugin's data directory:

  browser-engine.json   which program Shenko starts; written last, in one step
  state.json            the current and the previous version, and the next check
  progress.json         what the running download has reached
  engines/<version>/    one unpacked browser; never changed once it is published
  download/<sha256>     a partly downloaded archive, continued by the next attempt
  worker.lock           held by the one process that downloads
  browser-env.json      optional, written by the owner of this machine: variables
                        the browser starts with, such as LD_LIBRARY_PATH when the
                        libraries it needs are not installed system-wide
"""

import atexit
import contextlib
import fcntl
import hashlib
import http.client
import json
import os
import platform
import random
import re
import shutil
import socket
import stat
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
import zipfile
from pathlib import Path

RELEASES = "https://api.github.com/repos/daijro/camoucat/releases?per_page=30"
PROGRAM = "camoucat-bin"
DAY = 86400
SPARE = 512 << 20
ATTEMPTS = 5
START_SECONDS = 90


class Trouble(Exception):
    """Why an attempt ended. `digest` names an archive that must not be tried again
    by itself, `retry_at` the earliest time at which the server wants a new request."""

    def __init__(self, text, digest=None, retry_at=0):
        super().__init__(text)
        self.digest, self.retry_at = digest, retry_at


def order(version):
    """A key that sorts versions: 159.0-beta.48, then 159.0, then 159.0.1-beta.1."""
    numbers, _, beta = version.partition("-")
    parts = [(0, int(part), "") if part.isdigit() else (1, 0, part) for part in re.findall(r"\d+|[A-Za-z]+", beta)]
    return [int(number) for number in re.findall(r"\d+", numbers)], parts or [(2, 0, "")]


def gigabytes(count):
    return f"{count / 1e9:.1f} GB"


def write_json(path, value):
    """Replace a file so that a reader sees the old or the new one, also after a power loss."""
    handle, temporary = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}-")
    with open(handle, "w") as file:
        json.dump(value, file, indent=1)
        file.flush()
        os.fsync(file.fileno())
    os.chmod(temporary, 0o644)
    os.replace(temporary, path)


def read_json(path):
    try:
        return json.loads(path.read_text())
    except (OSError, ValueError):
        return {}


def in_use(directory):
    """Whether a process of this machine runs a program from this directory."""
    prefix = f"{directory.resolve()}/"
    for link in Path("/proc").glob("[0-9]*/exe"):
        with contextlib.suppress(OSError):
            if os.readlink(link).startswith(prefix):
                return True
    return False


class Engines:
    def __init__(self, data: Path, releases=RELEASES, machine=None):
        self.data, self.releases = data.resolve(), releases
        self.arch = {"x86_64": "x86_64", "aarch64": "arm64"}.get(machine or platform.machine())
        self.engines, self.downloads = self.data / "engines", self.data / "download"
        self.engines.mkdir(parents=True, exist_ok=True)
        self.downloads.mkdir(exist_ok=True)
        self.probed = None
        self.noted = 0
        self.quiet_until = 0
        atexit.register(self._stop_probe)
        with self._state():
            pass  # brings browser-engine.json in line with the state, also after a crash between the two

    # State -----------------------------------------------------------------

    @contextlib.contextmanager
    def _state(self):
        """Read, change and save the state under a lock, then publish what it names."""
        with open(self.data / "state.lock", "w") as lock:
            fcntl.flock(lock, fcntl.LOCK_EX)
            state = read_json(self.data / "state.json")
            before = json.dumps(state)
            for slot in ("current", "previous"):
                if state.get(slot) and not self._program(state[slot]["version"]).is_file():
                    state[slot] = None
            yield state
            if json.dumps(state) != before:
                write_json(self.data / "state.json", state)
            self._publish(state.get("current"))

    def _program(self, version):
        return self.engines / version / PROGRAM

    def _publish(self, current):
        target = self.data / "browser-engine.json"
        if not current:
            target.unlink(missing_ok=True)
            return
        engine = {
            "schema": "shenko.browser-engine.v1",
            "family": "firefox",
            "program": str(self._program(current["version"])),
            "version": current["version"],
            "env": self._browser_env(),
        }
        if read_json(target) != engine:
            write_json(target, engine)

    def _browser_env(self):
        """The variables of browser-env.json. An unreadable file is no reason to stop."""
        env = read_json(self.data / "browser-env.json")
        return {name: value for name, value in env.items() if isinstance(value, str)} if isinstance(env, dict) else {}

    def _activate(self, state, engine):
        old = state.get("current")
        if old and old["version"] != engine["version"]:
            state["previous"] = old
        state["current"] = engine

    # What the tool offers -----------------------------------------------------

    def status(self):
        with self._state() as state:
            state = dict(state)
        lock = self._take_worker(0, fcntl.LOCK_SH)
        if lock:
            lock.close()
        when = lambda at: time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(at)) if at else None
        return {
            "current": (state.get("current") or {}).get("version"),
            "previous": (state.get("previous") or {}).get("version"),
            "working": None if lock else read_json(self.data / "progress.json") or {"phase": "starting"},
            "last_error": state.get("last_error"),
            "last_check": when(state.get("last_check")),
            "next_check": when(state.get("next_check")),
            "stays_on": state.get("pinned"),
            "not_installed_by_itself": sorted({*state.get("refused", {}).values(), *filter(None, [state.get("held")])}),
            "releases": state.get("releases", []),
        }

    def update(self, version=None):
        """Get the newest stable version, or the named one, in the background."""
        version = version and version.removeprefix("v")
        if version and self._switch(version):
            return "switched"
        return "started" if self._start(version, asked=True) else "another download is already running"

    def _switch(self, version):
        """Use a version that is already unpacked and was probed."""
        with self._state() as state:
            engine = next((state[slot] for slot in ("current", "previous") if (state.get(slot) or {}).get("version") == version), None)
            if engine:
                self._activate(state, engine)
                state["pinned"] = version
                state["choices"] = state.get("choices", 0) + 1
            return bool(engine)

    def rollback(self):
        with self._state() as state:
            if not state.get("previous"):
                raise Trouble("there is no previous version to go back to")
            left = (state.get("current") or {}).get("version")
            state["current"], state["previous"] = state["previous"], state.get("current")
            # The version just left does not come back by itself; a newer one does.
            state["held"], state["pinned"] = left, None
            state["choices"] = state.get("choices", 0) + 1
            return state["current"]["version"]

    def check_when_due(self):
        """Start the daily check when its time has come."""
        due = read_json(self.data / "state.json").get("next_check", 0)
        # The second limit holds when a full disk keeps the state from being saved.
        if not time.time() < due < time.time() + 3 * DAY and time.monotonic() > self.quiet_until:
            self.quiet_until = time.monotonic() + 900
            self._start(None, asked=False)

    # The worker ------------------------------------------------------------------

    def _take_worker(self, patience=2.0, kind=fcntl.LOCK_EX):
        """The worker lock, or None while another process or thread downloads."""
        lock = open(self.data / "worker.lock", "w")
        end = time.monotonic() + patience
        while True:
            try:
                fcntl.flock(lock, kind | fcntl.LOCK_NB)
                return lock
            except BlockingIOError:
                # A status request shares the lock for a moment.
                if time.monotonic() >= end:
                    lock.close()
                    return None
                time.sleep(0.05)

    def _start(self, version, asked):
        lock = self._take_worker()
        if lock:
            with self._state() as state:
                if asked:
                    state["refused"] = {}
                if asked and not version:
                    state["held"], state["pinned"] = None, None
                choices = state.get("choices", 0)
            self._note(None, "looking for a release")
            threading.Thread(target=self._work, args=(lock, version, asked, choices), daemon=True).start()
        return bool(lock)

    def _work(self, lock, version, asked, choices):
        try:
            self._attempt(version, asked, choices)
            failure = None
        except Trouble as trouble:
            failure = trouble
        except Exception as error:
            failure = Trouble(f"{type(error).__name__}: {error}")
        try:
            if failure:
                self._clean()
            with self._state() as state:
                now = time.time()
                state["last_check"] = now
                if not failure:
                    state["failures"], state["last_error"], wait = 0, None, DAY + random.uniform(0, DAY / 12)
                else:
                    state["failures"] = state.get("failures", 0) + 1
                    state["last_error"] = f"{failure}"[:600]
                    # 15 minutes, 1 hour, 4 hours, 16 hours, then once a day.
                    wait = min(DAY, 900 * 4 ** min(state["failures"] - 1, 4)) * random.uniform(1, 1.25)
                    if failure.digest:
                        state.setdefault("refused", {})[failure.digest] = f"{version or ''} {failure}".strip()[:300]
                state["next_check"] = max(now + wait, min(failure.retry_at, now + DAY) if failure else 0)
        finally:
            (self.data / "progress.json").unlink(missing_ok=True)
            lock.close()

    def _attempt(self, version, asked, choices):
        """Install a version, unless `use` or `rollback` chose one after this began."""
        if not self.arch:
            raise Trouble(f"Camoucat has no build for {platform.machine()}")
        self._clean()
        found = self._find()
        with self._state() as state:
            state["releases"] = [{"version": item["version"], "prerelease": item["prerelease"]} for item in found[:8]]
            if state.get("choices", 0) != choices:
                return
            current = (state.get("current") or {}).get("version")
            previous = (state.get("previous") or {}).get("version")
            refused, held, pinned = state.get("refused", {}), state.get("held"), state.get("pinned")
        if version:
            wanted = next((item for item in found if item["version"] == version), None)
            if not wanted:
                raise Trouble(f"version {version} has no Linux {self.arch} build among the latest releases")
        else:
            stable = [item for item in found if not item["prerelease"]]
            if not stable:
                raise Trouble(f"no stable release with a Linux {self.arch} build was found")
            wanted = max(stable, key=lambda item: order(item["version"]))
            if current and order(wanted["version"]) <= order(current):
                return
            if not asked and (pinned or wanted["version"] == held or wanted["digest"] in refused):
                return
        engine = {"version": wanted["version"], "digest": wanted["digest"]}
        if wanted["version"] not in (current, previous):
            archive = self._download(wanted)
            self._unpack(archive, wanted)
            self._note(wanted, "starting it once to check it")
            try:
                self._probe(self._program(wanted["version"]))
            except Trouble as trouble:
                raise Trouble(f"{wanted['version']} does not start on this machine: {trouble}", wanted["digest"]) from trouble
            os.sync()
            archive.unlink()
        with self._state() as state:
            if state.get("choices", 0) == choices:
                self._activate(state, engine)
                if version:
                    state["pinned"] = version
        self._clean()

    def _note(self, wanted, phase, done=0, total=0):
        self.noted = time.monotonic()
        note = {"phase": phase, "version": wanted and wanted["version"]}
        if total:
            note |= {"done_bytes": done, "total_bytes": total, "percent": done * 100 // total}
        write_json(self.data / "progress.json", note)

    def _clean(self):
        """Delete what neither version needs. A browser that still runs keeps its files."""
        with self._state() as state:
            kept = {(state.get(slot) or {}).get("version") for slot in ("current", "previous")}
            for directory in list(self.engines.iterdir()):
                if directory.name not in kept and not directory.name.startswith(".") and not in_use(directory):
                    directory.rename(self.engines / f".old-{directory.name}")
        for directory in self.engines.glob(".*"):
            shutil.rmtree(directory, ignore_errors=True)

    def _find(self):
        """The releases that have a build for this machine, newest first."""
        request = urllib.request.Request(
            self.releases, headers={"Accept": "application/vnd.github+json", "User-Agent": "shenko-plugin-browser-camoucat"}
        )
        try:
            with urllib.request.urlopen(request, timeout=30) as reply:
                listed = json.loads(reply.read(32 << 20))
        except urllib.error.HTTPError as error:
            after, reset = error.headers.get("Retry-After", ""), error.headers.get("X-RateLimit-Reset", "")
            limited = error.code == 429 or after or error.headers.get("X-RateLimit-Remaining") == "0"
            retry_at = time.time() + int(after) if after.isdigit() else int(reset) if limited and reset.isdigit() else 0
            reason = "GitHub limits requests from this address for now" if limited else "GitHub refused the list of releases"
            raise Trouble(f"{reason} (HTTP {error.code})", retry_at=retry_at) from error
        except (OSError, ValueError, http.client.HTTPException) as error:
            raise Trouble(f"the list of releases could not be read: {error}") from error
        found = []
        for release in listed:
            for asset in release["assets"]:
                named = re.fullmatch(rf"camoucat-([0-9][0-9A-Za-z.-]*)-lin\.{self.arch}\.zip", asset["name"])
                digest = re.fullmatch("sha256:([0-9a-f]{64})", asset.get("digest") or "")
                if named and digest and not release["draft"]:
                    found.append({
                        "version": named[1], "prerelease": release["prerelease"], "digest": digest[1],
                        "size": asset["size"], "url": asset["browser_download_url"],
                    })
        return found

    def _need(self, amount, purpose):
        free = shutil.disk_usage(self.data).free
        if free < amount:
            raise Trouble(f"not enough disk space to {purpose}: {gigabytes(amount)} needed, {gigabytes(free)} free in {self.data}")

    def _download(self, wanted):
        """The complete archive with the announced digest. A partial one is continued."""
        path, size = self.downloads / wanted["digest"], wanted["size"]
        for other in self.downloads.iterdir():
            if other != path:
                other.unlink()
        digest, have = hashlib.sha256(), 0
        if path.exists():
            with open(path, "r+b") as file:
                file.truncate(min(path.stat().st_size, size))
                while part := file.read(1 << 20):
                    digest.update(part)
                    have += len(part)
        # An unpacked browser takes about twice the size of its archive.
        self._need(size - have + 2 * size + SPARE, f"download and unpack Camoucat {wanted['version']}")
        # Only bytes beyond the furthest point count as progress: a server that
        # ignores Range sends the same first part again and again.
        failed, furthest = 0, have
        while have < size:
            request = urllib.request.Request(wanted["url"], headers={"User-Agent": "shenko-plugin-browser-camoucat"})
            if have:
                request.add_header("Range", f"bytes={have}-")
            why = "the connection ended early"
            try:
                with urllib.request.urlopen(request, timeout=60) as reply, open(path, "ab") as file:
                    if have and not reply.headers.get("Content-Range", "").startswith(f"bytes {have}-"):
                        # The server sent the whole archive again.
                        file.truncate(0)
                        digest, have = hashlib.sha256(), 0
                    while part := reply.read(1 << 20):
                        if have + len(part) > size:
                            raise Trouble("the server sent more than the announced size", wanted["digest"])
                        try:
                            file.write(part)
                        except OSError as error:
                            raise Trouble(f"the archive could not be written: {error}") from error
                        digest.update(part)
                        have += len(part)
                        if time.monotonic() - self.noted > 1:
                            self._note(wanted, "downloading", have, size)
            except (OSError, http.client.HTTPException) as error:
                why = error
            if have < size:
                failed = 1 if have > furthest else failed + 1
                furthest = max(furthest, have)
                if failed >= ATTEMPTS:
                    raise Trouble(f"the download stopped at {gigabytes(have)} of {gigabytes(size)} and continues from there next time: {why}")
                time.sleep(2 ** failed / 2)
        if digest.hexdigest() != wanted["digest"]:
            path.unlink()
            raise Trouble(f"the archive of {wanted['version']} does not have the digest that the release names", wanted["digest"])
        return path

    def _unpack(self, archive, wanted):
        """Unpack into a hidden directory and give it its name when it is complete."""
        work = self.engines / f".unpacking-{wanted['version']}"
        work.mkdir()
        try:
            with zipfile.ZipFile(archive) as files:
                entries = files.infolist()
                total, done = sum(entry.file_size for entry in entries), 0
                self._need(total + SPARE, f"unpack Camoucat {wanted['version']}")
                for entry in entries:
                    name, mode = entry.filename, entry.external_attr >> 16
                    if name.startswith("/") or "\\" in name or ".." in name.split("/") or stat.S_IFMT(mode) not in (0, stat.S_IFREG, stat.S_IFDIR):
                        raise Trouble(f"the archive holds the unsafe entry {name!r}", wanted["digest"])
                    target = work / name
                    if entry.is_dir():
                        target.mkdir(parents=True, exist_ok=True)
                        continue
                    target.parent.mkdir(parents=True, exist_ok=True)
                    with files.open(entry) as source, open(target, "xb") as file:
                        shutil.copyfileobj(source, file, 1 << 20)
                    target.chmod(0o755 if mode & 0o111 else 0o644)
                    done += entry.file_size
                    if time.monotonic() - self.noted > 1:
                        self._note(wanted, "unpacking", done, total)
        except (zipfile.BadZipFile, FileExistsError, NotImplementedError) as error:
            raise Trouble(f"the archive cannot be unpacked: {error}", wanted["digest"]) from error
        if not (work / PROGRAM).is_file():
            raise Trouble(f"the archive holds no {PROGRAM}", wanted["digest"])
        target = self.engines / wanted["version"]
        if target.exists():
            raise Trouble(f"{target} is still used by a running browser")
        work.rename(target)

    def _probe(self, program):
        """Start the browser with an empty profile until its remote control answers."""
        with tempfile.TemporaryDirectory(prefix="camoucat-probe-", ignore_cleanup_errors=True) as home, open(Path(home, "log"), "w+") as log:
            env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "HOME": home} | self._browser_env()
            profile = Path(home, "profile")
            profile.mkdir()
            command = [program, "--headless", "--no-remote", "--profile", profile, "--remote-debugging-port", "0"]
            try:
                self.probed = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL, stdout=log, stderr=log)
            except OSError as error:
                raise Trouble(f"{error}") from error
            try:
                end = time.monotonic() + START_SECONDS
                while True:
                    ended = self.probed.poll()
                    said = Path(home, "log").read_text(errors="replace")
                    if found := re.search(r"WebDriver BiDi listening on ws://([\d.]+):(\d+)", said):
                        socket.create_connection((found[1], int(found[2])), timeout=10).close()
                        return
                    if ended is not None or time.monotonic() > end:
                        why = f"it ended with {ended}" if ended is not None else f"no remote control after {START_SECONDS} s"
                        raise Trouble(f"{why}; it wrote: {said.strip()[-300:] or 'nothing'}")
                    time.sleep(0.2)
            except OSError as error:
                raise Trouble(f"its remote control did not answer: {error}") from error
            finally:
                self._stop_probe()

    def _stop_probe(self):
        probed, self.probed = self.probed, None
        if probed:
            probed.terminate()
            try:
                probed.wait(10)
            except subprocess.TimeoutExpired:
                probed.kill()
                probed.wait()
