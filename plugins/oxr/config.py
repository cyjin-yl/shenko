"""Which SoMarkAI/OXR provider this plugin talks to, and what it may say about it.

The adapter is configured, never guessed. An unbound provider is reported as
unavailable together with the names of the settings that would bind one. No
OCR engine, model weights or Python package is bundled with this plugin: the
provider supplies them, and nothing is sent anywhere until one is bound.
"""

import json
import os
import shlex
import shutil
from pathlib import Path
from urllib.parse import urlsplit


class Trouble(Exception):
    """A refusal the caller shows as it is."""


SETTINGS = (
    "OXR_TRANSPORT",
    "OXR_MODE",
    "OXR_ENDPOINT",
    "OXR_API_KEY",
    "OXR_MODEL",
    "OXR_CLI",
    "OXR_CLI_ARGS",
    "OXR_REQUEST_TIMEOUT",
    "OXR_POLL_TIMEOUT",
    "OXR_POLL_INTERVAL",
    "OXR_MAX_OPEN_JOBS",
    "OXR_MAX_PAGES",
    "OXR_MAX_SOURCE_BYTES",
)

# name -> (lowest, highest, default)
BOUNDS = {
    "OXR_REQUEST_TIMEOUT": (1, 600, 120),
    "OXR_POLL_TIMEOUT": (1, 3600, 300),
    "OXR_POLL_INTERVAL": (1, 60, 5),
    "OXR_MAX_OPEN_JOBS": (1, 16, 4),
    "OXR_MAX_PAGES": (1, 2000, 200),
    "OXR_MAX_SOURCE_BYTES": (1024, 256 * 1024 * 1024, 64 * 1024 * 1024),
}

GUIDE = [
    "Bind a SoMarkAI/OXR service: set OXR_ENDPOINT to its base URL (a self-hosted deployment is "
    "http://<host>:8000/v1, the hosted one is https://free-oxr.somark.ai/api/v1) and OXR_API_KEY to its key.",
    "Or bind a local command: set OXR_CLI to an executable that takes --input <file> --name <name> and prints "
    "the upstream JSON envelope on stdout; OXR_CLI_ARGS adds fixed arguments before them.",
    "Every setting is read from this process's environment or from oxr.json in the plugin's data directory; "
    "the environment wins. A variable only reaches this process when its name is listed in run.env of "
    "plugins/oxr/plugin.json.",
    "This plugin ships no engine, no model weights and no Python dependency: installing SoMarkAI/OXR itself is "
    "the operator's step, and nothing is parsed until it answers.",
]

NOTES = [
    "reachability, credential acceptance and recognition quality stay unobserved until a call is made",
    "the provider parses a whole document; a page range only selects which pages a job keeps",
    "an accepted remote task keeps running when local waiting ends; stopping local work never stops it",
]


def _number(name, text):
    low, high, default = BOUNDS[name]
    if text is None or str(text).strip() == "":
        return default
    try:
        value = int(str(text).strip())
    except ValueError:
        raise Trouble(f"{name} must be a whole number of {low} to {high}") from None
    if not low <= value <= high:
        raise Trouble(f"{name} must be between {low} and {high}")
    return value


def _endpoint(text):
    if text is None or not str(text).strip():
        return None
    given = str(text).strip()
    parts = urlsplit(given)
    if parts.scheme not in ("http", "https") or not parts.hostname:
        raise Trouble("OXR_ENDPOINT must be an http:// or https:// base URL")
    if parts.username or parts.password:
        raise Trouble("OXR_ENDPOINT must not embed credentials; the key goes in OXR_API_KEY")
    if parts.query or parts.fragment:
        raise Trouble("OXR_ENDPOINT must be a base URL without a query or fragment")
    return given.rstrip("/")


def _cli_args(text):
    if text is None or not str(text).strip():
        return []
    given = str(text).strip()
    if given.startswith("["):
        try:
            parsed = json.loads(given)
        except ValueError:
            raise Trouble("OXR_CLI_ARGS must be a JSON array of strings or a plain argument line") from None
        if not isinstance(parsed, list) or not all(isinstance(one, str) for one in parsed):
            raise Trouble("OXR_CLI_ARGS must be a JSON array of strings")
        return parsed
    return shlex.split(given)


def _read_file_settings(data_dir):
    path = Path(data_dir) / "oxr.json"
    if not path.is_file():
        return {}, []
    try:
        found = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as error:
        raise Trouble(f"oxr.json in the plugin data directory is unreadable: {error}") from None
    if not isinstance(found, dict):
        raise Trouble("oxr.json in the plugin data directory must hold a JSON object")
    return {name: found[name] for name in SETTINGS if name in found}, sorted(set(found) - set(SETTINGS))


class Config:
    """The resolved adapter settings. The credential never leaves this object."""

    def __init__(self, **values):
        self.__dict__.update(values)

    @property
    def kind(self):
        if self.transport == "http" or (self.transport == "auto" and self.endpoint):
            return "http"
        if self.transport == "cli" or (self.transport == "auto" and self.cli):
            return "cli"
        return "none"

    @property
    def cli_path(self):
        return shutil.which(self.cli) if self.cli else None

    def missing(self):
        out = []
        if self.kind == "http" and not self.endpoint:
            out.append("OXR_ENDPOINT is not set: no SoMarkAI/OXR service is bound")
        if self.kind == "cli":
            if not self.cli:
                out.append("OXR_CLI is not set: no local command is bound")
            elif not self.cli_path:
                out.append(f"OXR_CLI names {self.cli}, which is not an executable file in this sandbox")
        if self.kind == "none":
            out.append("neither OXR_ENDPOINT nor OXR_CLI is set: no provider adapter is bound")
        return out

    @property
    def available(self):
        return not self.missing()

    def describe(self):
        notes = list(self.notes)
        if self.kind == "http" and not self.api_key:
            notes.append("no credential is bound: a deployment that requires one will refuse the upload")
        if self.kind == "cli":
            notes.append("the command's identity is declared by the operator; this plugin does not verify that it is SoMarkAI/OXR")
        return {
            "available": self.available,
            "transport": self.kind,
            "mode": self.mode if self.kind == "http" else None,
            "endpoint": self.endpoint,
            "command": self.cli_path,
            "model": self.model,
            "credential": "present" if self.api_key else "absent",
            "missing": self.missing(),
            "guide": [] if self.available else list(GUIDE),
            "limits": {
                "request_timeout": self.request_timeout,
                "poll_timeout": self.poll_timeout,
                "poll_interval": self.poll_interval,
                "max_open_jobs": self.max_open_jobs,
                "max_pages": self.max_pages,
                "max_source_bytes": self.max_source_bytes,
            },
            "notes": notes + NOTES,
        }


def load(data_dir):
    """Resolve the settings from the environment and oxr.json in the data directory."""
    saved, unknown = _read_file_settings(data_dir)

    def value(name):
        from_env = os.environ.get(name)
        return from_env if from_env is not None and from_env != "" else saved.get(name)

    transport = str(value("OXR_TRANSPORT") or "auto").strip().lower()
    if transport not in ("auto", "http", "cli"):
        raise Trouble("OXR_TRANSPORT must be auto, http or cli")
    mode = str(value("OXR_MODE") or "async").strip().lower()
    if mode not in ("sync", "async"):
        raise Trouble("OXR_MODE must be sync or async")
    cli = value("OXR_CLI")
    notes = [f"oxr.json holds the unknown setting {name}" for name in unknown]
    return Config(
        transport=transport,
        mode=mode,
        endpoint=_endpoint(value("OXR_ENDPOINT")),
        api_key=str(value("OXR_API_KEY") or ""),
        model=str(value("OXR_MODEL")) if value("OXR_MODEL") else None,
        cli=str(cli) if cli else None,
        cli_args=_cli_args(value("OXR_CLI_ARGS")),
        request_timeout=_number("OXR_REQUEST_TIMEOUT", value("OXR_REQUEST_TIMEOUT")),
        poll_timeout=_number("OXR_POLL_TIMEOUT", value("OXR_POLL_TIMEOUT")),
        poll_interval=_number("OXR_POLL_INTERVAL", value("OXR_POLL_INTERVAL")),
        max_open_jobs=_number("OXR_MAX_OPEN_JOBS", value("OXR_MAX_OPEN_JOBS")),
        max_pages=_number("OXR_MAX_PAGES", value("OXR_MAX_PAGES")),
        max_source_bytes=_number("OXR_MAX_SOURCE_BYTES", value("OXR_MAX_SOURCE_BYTES")),
        notes=notes,
    )
