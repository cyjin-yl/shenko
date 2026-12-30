"""The Hybridbox client: download it, sign in, run one command, read its answer.

Hybridbox (https://github.com/SingularityX-Evolution/hybridbox, MIT) runs the
virtual machines. Its own nodes start them and its own control plane decides who
may use them; this plugin only calls `hbx --json`. Nothing of it is bundled: the
pinned release is downloaded once and its SHA-256 is checked.

`hbx` falls back to a hosted service when it is given no address. This plugin
never lets that happen: without `control_url` in `config.json` it calls nothing.
"""

from __future__ import annotations

import hashlib
import json
import os
import platform
import re
import subprocess
import sys
import threading
import urllib.request
from pathlib import Path
from typing import Any
from urllib.parse import urlsplit

# `config.json` may name another release in the same shape under "release".
RELEASE = {
    "version": "0.3.5",
    "url": "https://github.com/SingularityX-Evolution/hybridbox/releases/download/v0.3.5",
    "sha256": {
        "hbx-linux-amd64": "03ac323f2f6fdc98adf20fa6c3bff0f9e03ce6766f18effbeab7a5001f37e71b",
        "hbx-linux-arm64": "db2b68af42141e8ad2da8939fad69a89f9856089bcfaa9cd706bda8d3d42bc2b",
        "hbx-darwin-arm64": "3c3c86f2ec5795c14b24b15583a4f8e2eb5c7f5fba9a0007069fe5287157e6ae",
    },
}
MAX_BYTES = 200 << 20
SETTINGS = {"control_url", "ca_file", "issuer", "client_id", "node", "environment", "egress", "release"}
PASSED_ON = ("PATH", "HTTPS_PROXY", "https_proxy", "NO_PROXY", "no_proxy", "SSL_CERT_FILE", "TMPDIR")
EXIT_MEANING = {3: "sign_in", 4: "not_found", 5: "conflict", 75: "try_later"}


class HbxError(Exception):
    """Something did not happen; `code` says which kind of reason it was."""

    def __init__(self, message: str, code: str = "failed", answer: Any = None):
        super().__init__(message)
        self.code = code
        self.answer = answer


def last_object(text: str) -> dict[str, Any]:
    """The last JSON object in a program's output, after any progress lines."""
    decoder = json.JSONDecoder()
    for start in (found.start() for found in re.finditer(r"^\{", text, re.M)):
        try:
            value, end = decoder.raw_decode(text, start)
        except ValueError:
            continue
        if not text[end:].strip():
            return value
    return {}


class Hbx:
    def __init__(self, data: Path):
        self.data = data
        self.home = data / "hbx"
        self.client = self.home / ".hbx" / "client.json"
        self._installing = threading.Lock()
        self._login: subprocess.Popen | None = None
        # OpenSSH's own folder must exist before `hbx ssh config` writes below it.
        (self.home / ".ssh").mkdir(parents=True, exist_ok=True, mode=0o700)
        self.home.chmod(0o700)

    def settings(self) -> dict[str, Any]:
        path = self.data / "config.json"
        try:
            found = json.loads(path.read_text(encoding="utf-8"))
        except FileNotFoundError:
            return {}
        except ValueError as exc:
            raise HbxError(f"{path} is not valid JSON: {exc}", "settings") from exc
        if not isinstance(found, dict) or set(found) - SETTINGS:
            raise HbxError(f"{path} may only have these fields: {', '.join(sorted(SETTINGS))}", "settings")
        return found

    def control(self) -> dict[str, Any]:
        """The settings, once they name a control plane."""
        settings = self.settings()
        address = urlsplit(str(settings.get("control_url", "")))
        if address.scheme != "https" or not address.hostname:
            raise HbxError(
                f"no Hybridbox control plane is set: put its https address as control_url in {self.data / 'config.json'}",
                "settings",
            )
        return settings

    def program(self) -> Path:
        version = (self.settings().get("release") or RELEASE)["version"]
        return self.home / f"hbx-{version}"

    def install(self) -> Path:
        program = self.program()
        with self._installing:
            if program.is_file():
                return program
            release = self.settings().get("release") or RELEASE
            machine = {"x86_64": "amd64", "amd64": "amd64", "aarch64": "arm64", "arm64": "arm64"}.get(platform.machine().lower())
            name = f"hbx-{sys.platform}-{machine}"
            wanted = release["sha256"].get(name)
            if not wanted:
                raise HbxError(f"Hybridbox {release['version']} has no client for this machine ({name})")
            part = program.with_suffix(".part")
            digest, size = hashlib.sha256(), 0
            try:
                with urllib.request.urlopen(f"{release['url']}/{name}", timeout=60) as answer, part.open("wb") as out:
                    while piece := answer.read(1 << 20):
                        size += len(piece)
                        if size > MAX_BYTES:
                            raise HbxError(f"{name} is larger than {MAX_BYTES >> 20} MiB")
                        digest.update(piece)
                        out.write(piece)
                if digest.hexdigest() != wanted:
                    raise HbxError(f"{name} has SHA-256 {digest.hexdigest()}, not {wanted}; nothing was installed")
                part.chmod(0o700)
                part.replace(program)
            except OSError as exc:
                raise HbxError(f"download {name}: {exc}", "try_later") from exc
            finally:
                part.unlink(missing_ok=True)
            return program

    def environment(self) -> dict[str, str]:
        kept = {name: os.environ[name] for name in PASSED_ON if name in os.environ}
        return {**kept, "HOME": str(self.home), "HBX_NO_UPDATE_CHECK": "1"}

    def command(self, *arguments: str) -> list[str]:
        """The command line of one call, for a control plane that was chosen."""
        self.control()
        return [str(self.install()), "--config", str(self.client), "--json", *arguments]

    def start(self, *arguments: str) -> subprocess.Popen:
        return subprocess.Popen(
            self.command(*arguments), cwd=self.home, env=self.environment(),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        )

    def run(self, *arguments: str, timeout: float = 60, stdin: bytes = b"") -> tuple[int, str, str]:
        try:
            done = subprocess.run(
                self.command(*arguments), cwd=self.home, env=self.environment(),
                input=stdin, capture_output=True, timeout=timeout,
            )
        except subprocess.TimeoutExpired as exc:
            raise HbxError(f"hbx {arguments[0]} gave no answer within {timeout:.0f} s; what it did is unknown", "unknown") from exc
        return done.returncode, done.stdout.decode(errors="replace"), done.stderr.decode(errors="replace")

    def ask(self, *arguments: str, timeout: float = 60) -> Any:
        """One command whose answer is JSON."""
        code, out, err = self.run(*arguments, timeout=timeout)
        if code == 0:
            return json.loads(out) if out.strip() else {}
        raise self.refusal(code, out, err)

    @staticmethod
    def refusal(code: int, out: str, err: str) -> HbxError:
        said = last_object(err).get("error") or {}
        message = said.get("message") or err.strip()[-600:] or f"hbx ended with {code}"
        kind = EXIT_MEANING.get(code, "failed")
        if "unknown" in message or "still pending" in message or "could not verify" in message:
            kind = "unknown"
        return HbxError(message, kind, last_object(out) or None)

    def login(self) -> str:
        """Start a sign-in and return its web address.

        The browser that finishes it must run on this machine: the identity
        provider sends it back to a port that only this machine can reach.
        """
        settings = self.control()
        if self._login and self._login.poll() is None:
            self._login.terminate()
            self._login.wait(10)
        arguments = ["login", "--no-browser", "--url", settings["control_url"]]
        for flag, name in (("--ca", "ca_file"), ("--issuer", "issuer"), ("--client-id", "client_id")):
            if settings.get(name):
                arguments += [flag, str(settings[name])]
        self._login = waiting = self.start(*arguments)
        said = []
        for raw in waiting.stderr:
            line = raw.decode(errors="replace").strip()
            said.append(line)
            if line.startswith(("https://", "http://")):
                for pipe in (waiting.stdout, waiting.stderr):
                    threading.Thread(target=pipe.read, daemon=True).start()
                threading.Thread(target=waiting.wait, daemon=True).start()
                return line
        raise self.refusal(waiting.wait(), "", "\n".join(said))
