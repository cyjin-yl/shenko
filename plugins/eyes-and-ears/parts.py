"""The programs this plugin works with. None of them is in the package.

  ffmpeg       opens videos, animated pictures and sound
  yt-dlp       finds the video behind a page of a video site
  sherpa-onnx  runs the speech model
  pysilk       opens the voice messages of QQ and WeChat
  basic-pitch  has the model that hears notes; numpy and onnxruntime run it

They come from PyPI, which publishes the digest of every file. The first use
downloads a part. Later a newer version is fetched in the background and used by
the next call; the one before it stays until then. The speech model is one
pinned file.
"""

import fcntl
import hashlib
import json
import os
import platform
import re
import shutil
import sys
import tarfile
import tempfile
import threading
import time
import urllib.request
import zipfile
from pathlib import Path

INDEX = "https://pypi.org/pypi/{}/json"
DAY = 86400
# Project, the versions known to work, and how often to look for a newer one.
# Video sites change often, and an old yt-dlp then stops working.
PROJECTS = {
    "imageio-ffmpeg": (r"0\.", 30 * DAY),
    "yt-dlp": (r"20\d\d\.", DAY),
    "sherpa-onnx": (r"2\.", 30 * DAY),
    "sherpa-onnx-core": (r"2\.", 30 * DAY),
    "pysilk-mod": (r"1\.", 30 * DAY),
    "basic-pitch": (r"0\.4\.", 30 * DAY),
    "numpy": (r"2\.", 30 * DAY),
    "onnxruntime": (r"1\.", 30 * DAY),
}
MODELS = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/"
MODEL = ("sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17", "7d1efa2138a65b0b488df37f8b89e3d91a60676e416f515b952358d83dfd347e")
VOICE_FINDER = ("silero_vad.int8.onnx", "c36d490aff5ab924ca6c7aeec4d8f6bd3d22db6fa17611b9c5b17eae58ac3a20")
_names = threading.Lock()
_locks = {}


class Trouble(Exception):
    """Something the caller can read and act on."""


def _order(version):
    return [int(number) for number in re.findall(r"\d+", version)]


def _fetch(url, digest, target):
    """Download one file and publish it only when it has the expected digest."""
    seen = hashlib.sha256()
    try:
        with urllib.request.urlopen(url, timeout=30) as reply, open(target, "wb") as file:
            while part := reply.read(1 << 20):
                seen.update(part)
                file.write(part)
    except OSError as error:
        raise Trouble(f"{url} could not be downloaded: {error}") from error
    if seen.hexdigest() != digest:
        raise Trouble(f"{url} does not have the published digest")


def _wheel(project):
    """The newest file of a project that this Python and machine can load."""
    try:
        with urllib.request.urlopen(INDEX.format(project), timeout=20) as reply:
            releases = json.load(reply)["releases"]
    except (OSError, ValueError, KeyError) as error:
        raise Trouble(f"pypi.org did not answer for {project}: {error}") from error
    python = f"cp{sys.version_info[0]}{sys.version_info[1]}"
    for version in sorted(releases, key=_order, reverse=True):
        if not re.match(PROJECTS[project][0], version) or not re.fullmatch(r"[\d.]+", version):
            continue
        for file in releases[version]:
            tags = file["filename"].removesuffix(".whl").split("-")[-3:]
            if file["packagetype"] != "bdist_wheel" or file["yanked"] or len(tags) != 3:
                continue
            fits = tags[2] == "any" or ("manylinux" in tags[2] and tags[2].endswith(platform.machine()))
            if fits and ({python, "py3"} & set(tags[0].split(".")) or tags[1] == "abi3"):
                return version, file["url"], file["digests"]["sha256"]
    raise Trouble(f"{project} has no version for {python} on {platform.machine()}")


class Parts:
    def __init__(self, data: Path):
        self.home = data / "parts"
        self.home.mkdir(parents=True, exist_ok=True)

    def _versions(self, project):
        found = [path for path in (self.home / project).glob("[0-9]*") if path.is_dir()]
        return sorted(found, key=lambda path: _order(path.name), reverse=True)

    def _alone(self, name):
        """One download of a part at a time, in this process and in another one."""
        with _names:
            return _locks.setdefault(name, threading.Lock())

    def project(self, project) -> Path:
        with self._alone(project):
            found = self._versions(project)
            if not found:
                self._install(project)
                found = self._versions(project)
        checked = self.home / project / "checked"
        if time.time() - checked.stat().st_mtime > PROJECTS[project][1]:
            checked.touch()
            threading.Thread(target=self._renew, args=(project,), daemon=True).start()
        return found[0]

    def _renew(self, project):
        try:
            with self._alone(project):
                self._install(project)
        except Exception as error:  # the installed version keeps working
            print(f"{project} was not updated: {error}", file=sys.stderr, flush=True)

    def _install(self, project):
        home = self.home / project
        home.mkdir(exist_ok=True)
        with open(home / "lock", "w") as lock, tempfile.TemporaryDirectory(dir=self.home) as work:
            fcntl.flock(lock, fcntl.LOCK_EX)
            version, url, digest = _wheel(project)
            if not (home / version).is_dir():
                _fetch(url, digest, Path(work, "wheel"))
                zipfile.ZipFile(Path(work, "wheel")).extractall(Path(work, "unpacked"))
                os.rename(Path(work, "unpacked"), home / version)
            (home / "checked").touch()
            for old in self._versions(project)[2:]:
                shutil.rmtree(old, ignore_errors=True)

    def ffmpeg(self) -> str:
        program = next((self.project("imageio-ffmpeg") / "imageio_ffmpeg" / "binaries").glob("ffmpeg-*"))
        program.chmod(0o755)
        return str(program)

    def speech(self):
        """Directories to import the engine from, the speech model and the voice finder."""
        core, engine = self.project("sherpa-onnx-core"), self.project("sherpa-onnx")
        if core.name != engine.name:  # the two only work as a pair
            pair = {path.name for path in self._versions("sherpa-onnx-core")} & {path.name for path in self._versions("sherpa-onnx")}
            if not pair:
                raise Trouble("the speech engine is being updated; try again in a minute")
            newest = max(pair, key=_order)
            core, engine = core.parent / newest, engine.parent / newest
        # The engine looks for the core's libraries next to its own.
        for library in (core / "sherpa_onnx" / "lib").glob("*.so*"):
            link = engine / "sherpa_onnx" / "lib" / library.name
            if not link.exists():
                link.symlink_to(library)
        with self._alone("model"):
            return engine, self._model(), self._voice_finder()

    def notes(self):
        """Directories to import the engine from, and the note model."""
        model = self.project("basic-pitch") / "basic_pitch" / "saved_models" / "icassp_2022" / "nmp.onnx"
        return self.project("numpy"), self.project("onnxruntime"), model

    def _model(self):
        name, digest = MODEL
        home = self.home / name
        if not home.is_dir():
            with tempfile.TemporaryDirectory(dir=self.home) as work:
                archive = Path(work, "model.tar.bz2")
                _fetch(f"{MODELS}{name}.tar.bz2", digest, archive)
                with tarfile.open(archive) as files:
                    files.extractall(work, filter="data", members=[
                        member for member in files if member.name.endswith(("/model.int8.onnx", "/tokens.txt", "/LICENSE"))])
                os.rename(Path(work, name), home)
        return home

    def _voice_finder(self):
        name, digest = VOICE_FINDER
        path = self.home / name
        if not path.is_file():
            with tempfile.TemporaryDirectory(dir=self.home) as work:
                _fetch(MODELS + name, digest, Path(work, name))
                os.rename(Path(work, name), path)
        return path
