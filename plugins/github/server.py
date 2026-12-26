"""GitHub CLI (gh) MCP plugin for Shenko on stdio.

Credentials live inside SHENKO_PLUGIN_DATA (isolated GH_CONFIG_DIR and optional
0600 token file), strictly outside /home, memory-git, and CAS snapshots.
Tokens are always redacted from outputs and error messages.
"""

from __future__ import annotations

import json
import os
import re
import shlex
import shutil
import subprocess
import sys
import threading
import time
from collections import deque
from pathlib import Path
from typing import Any, NamedTuple

# Base directory for plugin runtime state (patched in tests).
DATA_DIR = Path(os.environ.get("SHENKO_PLUGIN_DATA", ""))
# Optional override for managed /home in unit tests when DATA_DIR is standalone.
MANAGED_HOME_OVERRIDE: Path | None = None

# A child sees up to 16 KiB of a tool result.
ANSWER_BYTES = 14000
KEPT = 6000
# Bounded capture of the raw stream used to inspect JSON privacy metadata
# before display truncation is applied.
PRIVACY_SCAN_BYTES = 1048576
MAX_STDIN_BYTES = 262144
DEFAULT_VISIBILITY_TTL = 600
MAX_VISIBILITY_CACHE = 512
VISIBILITY_LOOKUP_TIMEOUT = 5

RECENT: deque[tuple[float, str, str, str | None, str, str, int | None]] = deque(maxlen=20)
_VISIBILITY_LOCK = threading.Lock()
_VISIBILITY_CACHE: dict[str, tuple[str, float]] = {}

REPO_RE = re.compile(r"^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
API_REPO_RE = re.compile(r"^/?repos/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)(?:/|$|\?)")
API_URL_REPO_RE = re.compile(
    r"^https?://([^/\s]+)/(?:api/v3/)?repos/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)(?:/|$|\?)"
)
GITHUB_URL_TARGET_RE = re.compile(
    r"^https?://([^/\s]+)/([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+)(?:/|$|\?)"
)
DEFAULT_GH_HOST = "github.com"


class RepoTarget(NamedTuple):
    host: str
    repo: str

    @property
    def display(self) -> str:
        return self.repo if self.host == DEFAULT_GH_HOST else f"{self.host}/{self.repo}"

    @property
    def cache_key(self) -> str:
        return f"{self.host.lower()}/{self.repo.lower()}"

# Token redaction patterns.
GH_TOKEN_PATTERNS = (
    re.compile(r"(?<![A-Za-z0-9_])gh[pousr]_[A-Za-z0-9_]{20,}"),
    re.compile(r"(?<![A-Za-z0-9_])github_pat_[A-Za-z0-9_]{20,}"),
    re.compile(r"(?i)(authorization\s*:\s*(?:bearer|token)\s+)[^\s\"']+"),
    re.compile(r"(?i)(x-access-token:)[^\s@\"']+"),
)
REDACTED = "[REDACTED_GH_TOKEN]"

CONFIDENTIALITY_NOTICE = (
    "This output comes from private or internal GitHub content. Keep it strictly "
    "within authorized owner/private contexts; do not casually quote, summarize, "
    "confirm repository names, or disclose details in external group chats, "
    "stranger DMs, or public GitHub issues/PRs."
)

# Read-only allowlist for github.read (effect: none).
READ_ONLY_TWO_WORD: dict[str, frozenset[str]] = {
    "auth": frozenset({"status"}),
    "repo": frozenset({"view", "list"}),
    "issue": frozenset({"view", "list", "status"}),
    "pr": frozenset({"view", "list", "checks", "diff", "status"}),
    "run": frozenset({"view", "list"}),
    "workflow": frozenset({"view", "list"}),
    "release": frozenset({"view", "list"}),
    "gist": frozenset({"view", "list"}),
    "label": frozenset({"list"}),
    "project": frozenset({"list", "view", "item-list"}),
}

READ_ONLY_ONE_WORD = frozenset({"status", "version"})
ALLOWED_API_READ_METHODS = frozenset({"GET", "HEAD"})
MUTATING_API_LONG_FLAGS = frozenset({"--field", "--raw-field", "--input"})
WEB_FLAGS = frozenset({"-w", "--web"})
# gh subcommands that accept the inherited `-R/--repo` flag. Commands outside
# this set (e.g. `api`, `repo`, `gist`, `project`, `status`, `auth`, `search repos`)
# receive repository context via the GH_REPO environment variable instead.
REPO_FLAG_COMMANDS = frozenset({"issue", "pr", "run", "workflow", "release", "label"})


class Refused(Exception):
    """Raised when an input violates tool boundaries or safety invariants."""


def _load_config() -> dict[str, Any]:
    if not str(DATA_DIR):
        return {}
    path = DATA_DIR / "config.json"
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
        return raw if isinstance(raw, dict) else {}
    except (OSError, ValueError):
        return {}


def _use_host_config(config: dict[str, Any]) -> bool:
    return bool(config.get("use_host_config", False))


def _visibility_ttl(config: dict[str, Any]) -> int:
    try:
        raw = int(config.get("visibility_ttl_seconds", DEFAULT_VISIBILITY_TTL))
    except (TypeError, ValueError):
        return DEFAULT_VISIBILITY_TTL
    return max(10, min(raw, 3600))


def _gh_config_dir() -> Path:
    return DATA_DIR / "gh-config"


def _ensure_gh_config_dir() -> Path:
    cfg_dir = _gh_config_dir()
    if str(DATA_DIR):
        cfg_dir.mkdir(parents=True, exist_ok=True)
        try:
            os.chmod(cfg_dir, 0o700)
        except OSError:
            pass
    return cfg_dir


def _token_file_path() -> Path:
    return DATA_DIR / "token"


def _load_token_file() -> str | None:
    if not str(DATA_DIR):
        return None
    path = _token_file_path()
    try:
        if path.is_symlink() or not path.is_file():
            return None
        for line in path.read_text(encoding="utf-8").splitlines():
            stripped = line.strip()
            if stripped and not stripped.startswith("#"):
                return stripped
    except OSError:
        return None
    return None


def _find_gh_bin(config: dict[str, Any]) -> str | None:
    explicit = config.get("gh_bin")
    if isinstance(explicit, str) and explicit.strip():
        candidate = Path(explicit.strip()).expanduser()
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return str(candidate)
    home = os.environ.get("HOME", "")
    if home:
        local_bin = Path(home).expanduser() / ".local" / "bin" / "gh"
        if local_bin.is_file() and os.access(local_bin, os.X_OK):
            return str(local_bin)
    return shutil.which("gh")


def _active_secrets() -> list[str]:
    token = _load_token_file()
    return [token] if token else []


def _child_env(config: dict[str, Any]) -> tuple[dict[str, str], list[str]]:
    """Build subprocess env with isolated GH_CONFIG_DIR and optional token file."""
    env = {
        key: value
        for key, value in os.environ.items()
        if key not in {"GH_TOKEN", "GITHUB_TOKEN", "GH_ENTERPRISE_TOKEN", "GITHUB_ENTERPRISE_TOKEN", "GH_CONFIG_DIR"}
    }
    env["GH_PROMPT_DISABLED"] = "1"
    env["NO_COLOR"] = "1"
    env["CLICOLOR"] = "0"
    env["GH_PAGER"] = "cat"
    env["PAGER"] = "cat"

    if not _use_host_config(config):
        cfg_dir = _ensure_gh_config_dir()
        if str(DATA_DIR):
            env["GH_CONFIG_DIR"] = str(cfg_dir)

    secrets = _active_secrets()
    if secrets:
        env["GH_TOKEN"] = secrets[0]
    return env, secrets


def redact_secrets(text: str, extra_secrets: list[str] | tuple[str, ...] = ()) -> str:
    if not text:
        return text
    result = text
    for secret in extra_secrets:
        if secret and len(secret) >= 8:
            result = result.replace(secret, REDACTED)
    result = GH_TOKEN_PATTERNS[0].sub(REDACTED, result)
    result = GH_TOKEN_PATTERNS[1].sub(REDACTED, result)
    result = GH_TOKEN_PATTERNS[2].sub(r"\1" + REDACTED, result)
    result = GH_TOKEN_PATTERNS[3].sub(r"\1" + REDACTED, result)
    return result


def _detect_managed_home() -> Path | None:
    if MANAGED_HOME_OVERRIDE is not None:
        return MANAGED_HOME_OVERRIDE
    if not str(DATA_DIR):
        return None
    resolved = DATA_DIR.resolve()
    parts = resolved.parts
    if len(parts) >= 4 and resolved.name == "data" and resolved.parent.parent.name == "plugins":
        candidate = resolved.parents[2] / "home"
        # Do not canonicalize here: resolve_workdir() must still see whether
        # <data-dir>/home itself is a symlink and refuse it.
        if candidate.is_symlink() or candidate.is_dir():
            return candidate
    return None


def resolve_workdir(raw: str | None) -> Path | None:
    """Strictly confine workdir to Shenko's managed <data-dir>/home without symlinks or '..'."""
    if raw is None:
        return None
    if not isinstance(raw, str) or not raw.strip():
        raise Refused("workdir must be a non-empty path under /home")
    if "\0" in raw:
        raise Refused("workdir contains invalid NUL byte")
    managed_home = _detect_managed_home()
    if managed_home is None:
        raise Refused("managed /home directory is unavailable for workdir")
    if managed_home.is_symlink():
        raise Refused("managed /home must not be a symlink")
    managed_root = managed_home.resolve()

    # Only accept virtual /home paths; reject host paths and relative escapes.
    if raw != "/home" and not raw.startswith("/home/"):
        raise Refused(f"workdir {raw!r} must stay under /home")

    sub = raw[len("/home"):].lstrip("/")
    current = managed_root
    if sub:
        for segment in sub.split("/"):
            if segment == "" or segment == ".":
                continue
            if segment == "..":
                raise Refused(f"workdir {raw!r} must not contain '..'")
            current = current / segment
            if current.is_symlink():
                raise Refused(f"workdir {raw!r} traverses a symlink, which is refused")
    if not current.exists():
        raise Refused(f"workdir {raw!r} does not exist under /home")
    if not current.is_dir():
        raise Refused(f"workdir {raw!r} is not a directory")
    resolved = current.resolve()
    try:
        resolved.relative_to(managed_root)
    except ValueError:
        raise Refused(f"workdir {raw!r} escapes /home") from None
    return resolved


def validate_repo(repo: str) -> str:
    if not isinstance(repo, str) or not REPO_RE.fullmatch(repo):
        raise Refused(f"invalid repo {repo!r}: expected 'owner/repo'")
    owner, name = repo.split("/", 1)
    if owner in {".", ".."} or name in {".", ".."}:
        raise Refused(f"invalid repo {repo!r}: '.' and '..' are not allowed")
    return repo


def parse_argv(arguments: dict[str, Any]) -> list[str]:
    has_args = "args" in arguments and arguments["args"] is not None
    has_argv = "argv" in arguments and arguments["argv"] is not None
    if has_args and has_argv:
        raise Refused("provide either 'args' or 'argv', not both")
    if not has_args and not has_argv:
        raise Refused("either 'args' or 'argv' is required")
    if has_args:
        raw_args = arguments["args"]
        if not isinstance(raw_args, str) or not raw_args.strip():
            raise Refused("'args' must be a non-empty string")
        try:
            tokens = shlex.split(raw_args)
        except ValueError as err:
            raise Refused(f"could not parse 'args': {err}") from None
    else:
        raw_argv = arguments["argv"]
        if not isinstance(raw_argv, list) or not raw_argv or not all(isinstance(x, str) and x for x in raw_argv):
            raise Refused("'argv' must be a non-empty array of non-empty strings")
        tokens = list(raw_argv)
    if not tokens:
        raise Refused("command arguments are empty")
    if len(tokens) > 128:
        raise Refused("too many arguments (max 128)")
    if any("\0" in tok for tok in tokens):
        raise Refused("arguments must not contain NUL bytes")
    return tokens


def _has_repo_flag(argv: list[str]) -> bool:
    for tok in argv:
        if tok == "--":
            break
        if tok in {"-R", "--repo"} or tok.startswith("--repo=") or (tok.startswith("-R") and len(tok) > 2):
            return True
    return False


def _supports_repo_flag(argv: list[str]) -> bool:
    """Whether this gh subcommand accepts the inherited `-R/--repo` flag."""
    if not argv:
        return False
    if argv[0] in REPO_FLAG_COMMANDS:
        return True
    if argv[0] == "search":
        return len(argv) >= 2 and argv[1] != "repos"
    return False


def _is_auth_token_command(argv: list[str]) -> bool:
    return len(argv) >= 2 and argv[0] == "auth" and argv[1] == "token"


def validate_read_only_argv(argv: list[str]) -> None:
    """Enforce strict read-only gh subcommand allowlist for github.read (effect: none)."""
    if not argv or argv[0].startswith("-"):
        raise Refused(
            "github.read requires an explicit read-only gh subcommand (no leading flags); "
            "use github.gh (`gh`) for other operations"
        )
    first = argv[0]

    # Never launch a host browser from a read-only call (including explicit
    # boolean forms such as --web=true / -w=1).
    for tok in argv[1:]:
        if tok == "--":
            break
        if tok in WEB_FLAGS or tok.startswith("--web=") or tok.startswith("-w="):
            raise Refused("github.read refuses --web/-w (external browser effect); use github.gh (`gh`) instead")

    if first in READ_ONLY_ONE_WORD:
        return

    if first == "search":
        if len(argv) < 2:
            raise Refused("github.read requires a search subcommand (e.g. `search repos`, `search issues`, `search code`)")
        return

    if first == "api":
        _validate_read_only_api(argv[1:])
        return

    if first in READ_ONLY_TWO_WORD:
        if len(argv) < 2 or argv[1] not in READ_ONLY_TWO_WORD[first]:
            allowed = ", ".join(sorted(READ_ONLY_TWO_WORD[first]))
            sub = argv[1] if len(argv) >= 2 else "(missing)"
            raise Refused(
                f"github.read refuses `{first} {sub}` (allowed for `{first}`: {allowed}); "
                "use github.gh (`gh`) for mutating or other operations"
            )
        return

    raise Refused(
        f"github.read refuses `{first}` as it is not in the read-only allowlist; "
        "use github.gh (`gh`) for mutating or other operations"
    )


def _validate_read_only_api(rest: list[str]) -> None:
    i = 0
    while i < len(rest):
        tok = rest[i]
        if tok == "--":
            break
        if tok in {"-X", "--method"}:
            if i + 1 >= len(rest):
                raise Refused("github.read refuses `api` with incomplete -X/--method flag; use github.gh (`gh`)")
            method = rest[i + 1].upper()
            if method not in ALLOWED_API_READ_METHODS:
                raise Refused(
                    f"github.read refuses `api` with HTTP method {method!r} (only GET/HEAD allowed); "
                    "use github.gh (`gh`) for mutations"
                )
            i += 2
            continue
        if tok.startswith("--method="):
            method = tok.split("=", 1)[1].upper()
            if method not in ALLOWED_API_READ_METHODS:
                raise Refused(
                    f"github.read refuses `api` with HTTP method {method!r} (only GET/HEAD allowed); "
                    "use github.gh (`gh`) for mutations"
                )
            i += 1
            continue
        if tok.startswith("-X") and len(tok) > 2:
            method = tok[2:].upper()
            if method not in ALLOWED_API_READ_METHODS:
                raise Refused(
                    f"github.read refuses `api` with HTTP method {method!r} (only GET/HEAD allowed); "
                    "use github.gh (`gh`) for mutations"
                )
            i += 1
            continue
        if tok in MUTATING_API_LONG_FLAGS or any(tok.startswith(flag + "=") for flag in MUTATING_API_LONG_FLAGS):
            raise Refused(
                f"github.read refuses `api` with mutating flag {tok!r}; "
                "use github.gh (`gh`) for POST/PATCH/GraphQL or request-body API calls"
            )
        if tok in {"-f", "-F"} or (tok.startswith(("-f", "-F")) and not tok.startswith("--")):
            raise Refused(
                f"github.read refuses `api` with field flag {tok!r}; "
                "use github.gh (`gh`) for request-body API calls"
            )
        # Catch bundled short flags like -iXPOST or -iffoo=bar.
        if tok.startswith("-") and not tok.startswith("--") and len(tok) > 2:
            for ch in tok[1:]:
                if ch in {"X", "f", "F"}:
                    raise Refused(
                        f"github.read refuses `api` with bundled mutating/method flag {tok!r}; "
                        "use github.gh (`gh`) instead"
                    )
        i += 1


def _normalize_host(raw: str | None) -> str:
    host = (raw or "").strip().lower().rstrip(".")
    return host or DEFAULT_GH_HOST


def _extract_repo_flag(argv: list[str]) -> RepoTarget | None:
    """Extract the target from an explicit `-R/--repo [HOST/]OWNER/REPO` flag in argv."""
    i = 0
    while i < len(argv):
        tok = argv[i]
        if tok == "--":
            break
        if tok in {"-R", "--repo"} and i + 1 < len(argv):
            cand = _parse_repo_spec(argv[i + 1])
            if cand:
                return cand
            i += 2
            continue
        if tok.startswith("--repo="):
            cand = _parse_repo_spec(tok.split("=", 1)[1])
            if cand:
                return cand
        elif tok.startswith("-R") and len(tok) > 2:
            cand = _parse_repo_spec(tok[2:])
            if cand:
                return cand
        i += 1
    return None


def _api_hostname(argv: list[str]) -> str:
    """Effective GitHub hostname for `gh api` calls (`--hostname`, default github.com)."""
    i = 1
    while i < len(argv):
        tok = argv[i]
        if tok == "--":
            break
        if tok == "--hostname" and i + 1 < len(argv):
            return _normalize_host(argv[i + 1])
        if tok.startswith("--hostname="):
            return _normalize_host(tok.split("=", 1)[1])
        i += 1
    return DEFAULT_GH_HOST


def extract_target(argv: list[str], explicit_repo: str | None) -> RepoTarget | None:
    """Resolve the effective repository target, preserving non-default GitHub hosts."""
    flag_target = _extract_repo_flag(argv)
    if flag_target:
        return flag_target
    explicit_target = _parse_repo_spec(explicit_repo) if explicit_repo else None

    if argv and argv[0] == "api":
        host = _api_hostname(argv)
        for tok in argv[1:]:
            if tok == "--":
                continue
            if tok.startswith("-"):
                continue
            if explicit_target and ("{owner}" in tok or "{repo}" in tok):
                return RepoTarget(host, explicit_target.repo)
            match = API_REPO_RE.match(tok)
            if match:
                parsed = _parse_repo_spec(match.group(1), default_host=host)
                if parsed:
                    return parsed
            url_match = API_URL_REPO_RE.match(tok)
            if url_match:
                parsed = _parse_repo_spec(f"{url_match.group(1)}/{url_match.group(2)}")
                if parsed:
                    return parsed
        if explicit_target:
            return RepoTarget(host, explicit_target.repo)
        return None

    if len(argv) >= 3 and argv[0] == "repo" and argv[1] in {
        "view",
        "clone",
        "edit",
        "delete",
        "archive",
        "fork",
        "rename",
    }:
        for tok in argv[2:]:
            if tok.startswith("-"):
                continue
            cand = _parse_repo_spec(tok)
            if cand:
                return cand
            break
    for tok in argv[1:]:
        if GITHUB_URL_TARGET_RE.match(tok):
            cand = _parse_repo_spec(tok)
            if cand:
                return cand
    return explicit_target


def _parse_repo_spec(raw: str, default_host: str = DEFAULT_GH_HOST) -> RepoTarget | None:
    """Parse `[HOST/]OWNER/REPO`, `OWNER/REPO`, or a GitHub URL into a RepoTarget."""
    val = raw.strip().split("?", 1)[0].split("#", 1)[0].strip()
    if not val:
        return None
    url_match = re.match(r"^https?://([^/\s]+)/(.+)$", val)
    if url_match:
        host = _normalize_host(url_match.group(1))
        rest = url_match.group(2).removesuffix(".git").strip("/")
        parts = rest.split("/")
        if len(parts) < 2:
            return None
        val = f"{parts[0]}/{parts[1]}"
    else:
        host = _normalize_host(default_host)
        val = val.removesuffix(".git").strip("/")
        if val.count("/") == 2:
            host_part, owner, name = val.split("/")
            host = _normalize_host(host_part)
            val = f"{owner}/{name}"
    if not REPO_RE.fullmatch(val):
        return None
    owner, name = val.split("/", 1)
    if owner in {".", ".."} or name in {".", ".."}:
        return None
    return RepoTarget(host, f"{owner}/{name}")


def lookup_repo_visibility(
    gh_bin: str,
    target: RepoTarget,
    env: dict[str, str],
    ttl: int,
) -> str:
    """Best-effort cached lookup of repo visibility ('private'|'internal'|'public'|'unknown')."""
    key = target.cache_key
    now = time.monotonic()
    with _VISIBILITY_LOCK:
        cached = _VISIBILITY_CACHE.get(key)
        if cached and cached[1] > now:
            return cached[0]

    visibility = "unknown"
    try:
        cmd = [gh_bin, "api", f"repos/{target.repo}", "--jq", "{private:.private,visibility:.visibility}"]
        if target.host != DEFAULT_GH_HOST:
            cmd += ["--hostname", target.host]
        proc = subprocess.run(
            cmd,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=VISIBILITY_LOOKUP_TIMEOUT,
            check=False,
        )
        if proc.returncode == 0:
            raw_out = proc.stdout.decode("utf-8", errors="replace").strip()
            if raw_out:
                parsed = json.loads(raw_out)
                if isinstance(parsed, dict):
                    vis = str(parsed.get("visibility") or "").strip().lower()
                    is_priv = parsed.get("private")
                    if vis == "internal":
                        visibility = "internal"
                    elif vis == "private" or is_priv is True:
                        visibility = "private"
                    elif vis == "public" or is_priv is False:
                        visibility = "public"
    except (OSError, subprocess.SubprocessError, ValueError):
        visibility = "unknown"

    if visibility != "unknown":
        with _VISIBILITY_LOCK:
            if len(_VISIBILITY_CACHE) >= MAX_VISIBILITY_CACHE:
                expired = [k for k, (_, exp) in _VISIBILITY_CACHE.items() if exp <= now]
                for k in expired:
                    _VISIBILITY_CACHE.pop(k, None)
                if len(_VISIBILITY_CACHE) >= MAX_VISIBILITY_CACHE:
                    oldest = min(_VISIBILITY_CACHE.items(), key=lambda item: item[1][1])[0]
                    _VISIBILITY_CACHE.pop(oldest, None)
            _VISIBILITY_CACHE[key] = (visibility, now + ttl)
    return visibility


def clear_visibility_cache() -> None:
    with _VISIBILITY_LOCK:
        _VISIBILITY_CACHE.clear()


def inspect_json_for_privacy(stdout_text: str) -> tuple[bool, str | None]:
    """Inspect JSON output (e.g. repo list / search / api) for private or internal repos."""
    stripped = stdout_text.strip()
    if not stripped or stripped[0] not in "{[":
        return False, None
    try:
        data = json.loads(stripped)
    except ValueError:
        return False, None

    found_private = False
    found_internal = False
    found_public = False
    visited = 0
    stack: list[Any] = [data]
    while stack and visited < 2000:
        node = stack.pop()
        visited += 1
        if isinstance(node, dict):
            is_priv = node.get("isPrivate")
            if is_priv is None:
                is_priv = node.get("private")
            vis_raw = node.get("visibility")
            vis = vis_raw.strip().lower() if isinstance(vis_raw, str) else ""
            if vis == "internal":
                found_internal = True
                found_private = True
            elif vis == "private" or is_priv is True:
                found_private = True
            elif vis == "public" or is_priv is False:
                found_public = True
            for value in node.values():
                if isinstance(value, (dict, list)):
                    stack.append(value)
        elif isinstance(node, list):
            for item in node[:200]:
                if isinstance(item, (dict, list)):
                    stack.append(item)

    if found_internal:
        return True, "internal"
    if found_private:
        return True, "private"
    if found_public and isinstance(data, dict):
        return False, "public"
    return False, None


class Kept:
    """The beginning, a bounded raw scan window, and the end of a stream of any length."""

    def __init__(self, stream):
        self.head, self.tail, self.scan, self.size = b"", b"", bytearray(), 0
        self.reader = threading.Thread(target=self._read, args=(stream,), daemon=True)
        self.reader.start()

    def _read(self, stream):
        try:
            while piece := stream.read1(65536):
                self.size += len(piece)
                room = KEPT - len(self.head)
                self.head, rest = self.head + piece[:room], piece[room:]
                self.tail = (self.tail + rest)[-KEPT:]
                scan_room = PRIVACY_SCAN_BYTES - len(self.scan)
                if scan_room > 0:
                    self.scan.extend(piece[:scan_room])
        finally:
            try:
                stream.close()
            except OSError:
                pass

    def scan_text(self) -> str:
        """Raw stream bytes (up to PRIVACY_SCAN_BYTES) before any display truncation."""
        return bytes(self.scan).decode("utf-8", errors="replace")

    def text(self, limit: int) -> str:
        half = limit // 2
        whole = self.head + self.tail
        if self.size <= limit and len(whole) == self.size:
            return whole.decode("utf-8", errors="replace")
        head, tail = self.head[:half], whole[-half:]
        left = self.size - len(head) - len(tail)
        return f"{head.decode('utf-8', errors='replace')}\n…[{left} bytes left out here]…\n{tail.decode('utf-8', errors='replace')}"


def _feed(stream, text: str) -> None:
    try:
        if text:
            stream.write(text.encode("utf-8"))
        stream.close()
    except OSError:
        pass


def _size(value: Any) -> int:
    """Bytes of an answer as a child sees it: JSON as text inside task result JSON."""
    return len(json.dumps(json.dumps(value, ensure_ascii=False), ensure_ascii=False).encode("utf-8"))


def _parse_auth_status(text: str) -> tuple[bool, list[dict[str, Any]]]:
    """Parse `gh auth status` output into structured host/account/scopes entries (no tokens)."""
    accounts: list[dict[str, Any]] = []
    current_host: str | None = None
    current: dict[str, Any] | None = None
    logged_in = False

    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        if not raw_line[0].isspace() and "." in line and " " not in line:
            current_host = line
            current = None
            continue
        logged_match = re.search(r"Logged in to ([^\s]+) account ([^\s(]+)", line)
        if logged_match:
            logged_in = True
            host = logged_match.group(1)
            account = logged_match.group(2)
            current_host = host
            current = {"host": host, "account": account, "active": True, "scopes": []}
            accounts.append(current)
            continue
        active_match = re.search(r"Active account:\s*(true|false)", line, re.IGNORECASE)
        if active_match and current is not None:
            current["active"] = active_match.group(1).lower() == "true"
            continue
        scopes_match = re.search(r"Token scopes:\s*(.+)$", line, re.IGNORECASE)
        if scopes_match and current is not None:
            scopes = [s.strip().strip("'\"") for s in scopes_match.group(1).split(",") if s.strip().strip("'\"")]
            current["scopes"] = scopes
            continue
        if "not logged into" in line.lower():
            logged_in = False

    return logged_in, accounts


def github_status(_arguments: dict[str, Any]) -> dict[str, Any]:
    config = _load_config()
    gh_bin = _find_gh_bin(config)
    use_host = _use_host_config(config)
    cfg_dir = _gh_config_dir()
    token_present = _load_token_file() is not None
    env, secrets = _child_env(config)

    if not gh_bin:
        return {
            "ready": False,
            "gh_found": False,
            "gh_bin": None,
            "gh_version": None,
            "logged_in": False,
            "accounts": [],
            "config_dir": str(cfg_dir),
            "config_dir_exists": bool(str(DATA_DIR)) and cfg_dir.is_dir(),
            "use_host_config": use_host,
            "token_file_present": token_present,
            "auth_summary": "gh binary not found (install GitHub CLI or set gh_bin in plugin config.json)",
        }

    gh_version: str | None = None
    try:
        ver_proc = subprocess.run(
            [gh_bin, "--version"],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=10,
            check=False,
        )
        ver_text = (ver_proc.stdout or ver_proc.stderr).decode("utf-8", errors="replace").strip()
        if ver_text:
            gh_version = ver_text.splitlines()[0].strip()
    except (OSError, subprocess.SubprocessError) as err:
        gh_version = f"error: {err}"

    auth_summary = ""
    logged_in = False
    accounts: list[dict[str, Any]] = []
    try:
        auth_proc = subprocess.run(
            [gh_bin, "auth", "status"],
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            timeout=15,
            check=False,
        )
        combined = "\n".join(
            part
            for part in (
                auth_proc.stdout.decode("utf-8", errors="replace").strip(),
                auth_proc.stderr.decode("utf-8", errors="replace").strip(),
            )
            if part
        )
        auth_summary = redact_secrets(combined, secrets)[:2000]
        parsed_logged_in, accounts = _parse_auth_status(auth_summary)
        logged_in = auth_proc.returncode == 0 and (parsed_logged_in or bool(accounts))
    except (OSError, subprocess.SubprocessError) as err:
        auth_summary = redact_secrets(f"failed to run gh auth status: {err}", secrets)[:900]

    return {
        "ready": bool(gh_bin and logged_in),
        "gh_found": True,
        "gh_bin": gh_bin,
        "gh_version": gh_version,
        "logged_in": logged_in,
        "accounts": accounts,
        "config_dir": str(cfg_dir),
        "config_dir_exists": cfg_dir.is_dir(),
        "use_host_config": use_host,
        "token_file_present": token_present,
        "auth_summary": auth_summary,
    }


def _execute_gh(arguments: dict[str, Any], *, read_only: bool) -> dict[str, Any]:
    started = time.time()
    argv = parse_argv(arguments)
    explicit_repo = validate_repo(arguments["repo"]) if arguments.get("repo") is not None else None
    cwd = resolve_workdir(arguments.get("workdir"))

    if read_only:
        validate_read_only_argv(argv)
        max_timeout, default_timeout = 55, 45
        stdin_text = ""
        tool_name = "github.read"
    else:
        max_timeout, default_timeout = 160, 60
        stdin_raw = arguments.get("stdin")
        if stdin_raw is not None:
            if not isinstance(stdin_raw, str):
                raise Refused("'stdin' must be a string")
            if len(stdin_raw.encode("utf-8")) > MAX_STDIN_BYTES:
                raise Refused(f"'stdin' exceeds {MAX_STDIN_BYTES} bytes")
            stdin_text = stdin_raw
        else:
            stdin_text = ""
        tool_name = "github.gh"

    limit = max(1, min(int(arguments.get("timeout_seconds", default_timeout)), max_timeout))
    config = _load_config()
    env, secrets = _child_env(config)
    if explicit_repo and not _has_repo_flag(argv):
        if _supports_repo_flag(argv):
            argv = [*argv, "-R", explicit_repo]
        else:
            # Commands such as `api`, `repo view`, and `search repos` do not
            # accept -R; carry the repository via GH_REPO instead.
            env["GH_REPO"] = explicit_repo
    display_cmd = redact_secrets("gh " + shlex.join(argv), secrets)
    target = extract_target(argv, explicit_repo)
    target_repo = target.display if target else None

    # Never dump raw token bytes into receipts or CAS via `gh auth token`.
    if _is_auth_token_command(argv):
        answer = {
            "command": display_cmd,
            "ended": "confined",
            "exit_code": None,
            "stdout": "",
            "stderr": "",
            "note": (
                "Raw GitHub tokens remain strictly confined inside the GitHub plugin data "
                "directory and are never printed to tool output, receipts, or CAS."
            ),
            "repo": target_repo,
            "visibility": "unknown",
            "contains_private": False,
            "confidentiality_notice": None,
        }
        RECENT.appendleft((started, tool_name, display_cmd, target_repo, "unknown", "confined", None))
        return answer

    gh_bin = _find_gh_bin(config)
    if not gh_bin:
        answer = {
            "command": display_cmd,
            "ended": "not_found",
            "exit_code": None,
            "stdout": "",
            "stderr": "",
            "note": "gh executable not found; install GitHub CLI or set gh_bin in plugin config.json.",
            "repo": target_repo,
            "visibility": "unknown",
            "contains_private": False,
            "confidentiality_notice": None,
        }
        RECENT.appendleft((started, tool_name, display_cmd, target_repo, "unknown", "not_found", None))
        return answer

    process = subprocess.Popen(
        [gh_bin, *argv],
        cwd=str(cwd) if cwd is not None else None,
        env=env,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    out, err = Kept(process.stdout), Kept(process.stderr)
    threading.Thread(target=_feed, args=(process.stdin, stdin_text), daemon=True).start()
    try:
        process.wait(limit)
        timed_out = False
    except subprocess.TimeoutExpired:
        process.kill()
        process.wait()
        timed_out = True
    for stream in (out, err):
        stream.reader.join(5)

    if timed_out:
        ended = "timed_out"
        exit_code = None
        note = f"No end within {limit} seconds."
        if not read_only:
            note += " Check remote GitHub state before repeating."
    else:
        ended = "exited"
        exit_code = process.returncode
        note = ""

    # Best-effort repo visibility lookup (never blocks or fails the main command).
    visibility = "unknown"
    if target:
        visibility = lookup_repo_visibility(gh_bin, target, env, _visibility_ttl(config))

    # Inspect privacy metadata on the original bounded stream BEFORE display
    # truncation can insert an omission marker and invalidate JSON.
    raw_stdout_scan = out.scan_text()
    json_private, json_vis = inspect_json_for_privacy(raw_stdout_scan)
    if visibility == "unknown" and json_vis is not None:
        visibility = json_vis
    contains_private = visibility in {"private", "internal"} or json_private
    notice = CONFIDENTIALITY_NOTICE if contains_private else None

    length = KEPT * 2
    while True:
        answer = {
            "command": display_cmd[:400],
            "ended": ended,
            "exit_code": exit_code,
            "stdout": redact_secrets(out.text(length), secrets),
            "stderr": redact_secrets(err.text(length), secrets),
            "note": redact_secrets(note, secrets)[:900],
            "repo": target_repo,
            "visibility": visibility,
            "contains_private": contains_private,
            "confidentiality_notice": notice,
        }
        if _size(answer) <= ANSWER_BYTES or length < 200:
            break
        length = length * 3 // 4

    RECENT.appendleft((started, tool_name, display_cmd, target_repo, visibility, ended, exit_code))
    return answer


def github_read(arguments: dict[str, Any]) -> dict[str, Any]:
    return _execute_gh(arguments, read_only=True)


def github_gh(arguments: dict[str, Any]) -> dict[str, Any]:
    return _execute_gh(arguments, read_only=False)


WORDS = {
    "zh": {
        "status": "GitHub CLI 状态",
        "accounts": "已登录账号",
        "privacy": "私有内容保密提醒",
        "recent": "最近的命令",
        "item": "项目",
        "value": "状态",
        "host": "主机",
        "account": "账号",
        "active": "当前启用",
        "scopes": "权限范围",
        "time": "时间",
        "tool": "工具",
        "command": "命令",
        "repo": "仓库",
        "visibility": "可见性",
        "result": "结果",
        "yes": "是",
        "no": "否",
        "ready": "就绪",
        "gh_bin": "gh 路径",
        "gh_version": "gh 版本",
        "config_dir": "隔离配置目录",
        "use_host_config": "使用宿主配置",
        "token_file": "独立 token 文件",
        "missing_gh": "未找到 gh 可执行文件",
        "not_logged_in": "尚未在隔离目录中登录 GitHub CLI。可在宿主机执行：",
        "privacy_note": "所有 private / internal 仓库的内容、名称、Issue、PR、代码与未公开计划仅限主人与授权私密上下文使用，不在外部群聊、陌生私聊或公开仓库中随意转述或引用；凭据仅留在插件数据目录内，永不输出到回执。",
        "none": "这次启动后还没有运行过命令。",
        "exited": "完成",
        "code": "退出码 {}",
        "timed_out": "超时",
        "not_found": "未找到 gh",
        "confined": "已隔离（不输出凭据）",
    },
    "en": {
        "status": "GitHub CLI Status",
        "accounts": "Authenticated Accounts",
        "privacy": "Private Content Confidentiality",
        "recent": "Recent Commands",
        "item": "Item",
        "value": "Value",
        "host": "Host",
        "account": "Account",
        "active": "Active",
        "scopes": "Scopes",
        "time": "Time",
        "tool": "Tool",
        "command": "Command",
        "repo": "Repository",
        "visibility": "Visibility",
        "result": "Result",
        "yes": "Yes",
        "no": "No",
        "ready": "Ready",
        "gh_bin": "gh binary",
        "gh_version": "gh version",
        "config_dir": "Isolated config dir",
        "use_host_config": "Use host config",
        "token_file": "Token file present",
        "missing_gh": "gh binary not found",
        "not_logged_in": "Not logged in inside the isolated directory. Authenticate on the host with:",
        "privacy_note": "Private and internal GitHub repository names, code, issues, PRs, and unpublished plans stay strictly within authorized owner/private contexts and must not be casually quoted or disclosed in external group chats, stranger DMs, or public issues/PRs. Credentials remain confined to the plugin data directory and are never emitted in receipts.",
        "none": "No command since the plugin started.",
        "exited": "Done",
        "code": "Exit code {}",
        "timed_out": "Timed out",
        "not_found": "gh not found",
        "confined": "Confined (token not emitted)",
    },
}


def page(arguments: dict[str, Any]) -> dict[str, Any]:
    """Read-only WebUI lens for the owner: gh status, accounts, confidentiality note, and recent calls."""
    word = WORDS["en" if str(arguments.get("locale", "")).startswith("en") else "zh"]

    def node(name: str, kind: str, children=(), **props):
        return {"node_id": name, "kind": kind, "props": props, "children": list(children)}

    st = github_status({})
    status_rows = [
        [word["ready"], word["yes"] if st["ready"] else word["no"]],
        [word["gh_bin"], st["gh_bin"] or word["missing_gh"]],
        [word["gh_version"], st["gh_version"] or "-"],
        [word["config_dir"], st["config_dir"] or "-"],
        [word["use_host_config"], word["yes"] if st["use_host_config"] else word["no"]],
        [word["token_file"], word["yes"] if st["token_file_present"] else word["no"]],
    ]
    status_table = node("status-table", "table", columns=[word["item"], word["value"]], rows=status_rows)

    if st["accounts"]:
        acct_rows = [
            [
                acct["host"],
                acct["account"],
                word["yes"] if acct["active"] else word["no"],
                ", ".join(acct["scopes"]) or "-",
            ]
            for acct in st["accounts"]
        ]
        accounts_node = node(
            "accounts-table",
            "table",
            columns=[word["host"], word["account"], word["active"], word["scopes"]],
            rows=acct_rows,
        )
    else:
        login_cmd = f"GH_CONFIG_DIR={st['config_dir']} gh auth login"
        accounts_node = node(
            "accounts-help",
            "text",
            [node("accounts-cmd", "code", language="sh", code=login_cmd)],
            text=word["not_logged_in"],
        )

    privacy_node = node("privacy-note", "text", text=word["privacy_note"])

    recent_rows = []
    for started, tool_name, cmd, repo, vis, ended, code in list(RECENT):
        result = word["code"].format(code) if ended == "exited" and code else word.get(ended, ended)
        at = time.localtime(started)
        today = at[:3] == time.localtime()[:3]
        recent_rows.append([
            time.strftime("%H:%M" if today else "%m-%d %H:%M", at),
            tool_name,
            cmd[:180],
            repo or "-",
            vis,
            result,
        ])
    recent_node = (
        node(
            "recent-table",
            "table",
            columns=[word["time"], word["tool"], word["command"], word["repo"], word["visibility"], word["result"]],
            rows=recent_rows,
        )
        if recent_rows
        else node("recent-none", "text", text=word["none"])
    )

    return {
        "nodes": [
            node("status", "section", [status_table], title=word["status"]),
            node("accounts", "section", [accounts_node], title=word["accounts"]),
            node("privacy", "section", [privacy_node], title=word["privacy"]),
            node("recent", "section", [recent_node], title=word["recent"]),
        ]
    }


TOOLS = {
    "github_status": github_status,
    "github_read": github_read,
    "github_gh": github_gh,
    "page": page,
}


def _call(name: str, arguments: dict[str, Any]) -> dict[str, Any]:
    secrets = _active_secrets()
    try:
        answer, failed = TOOLS[name](arguments), False
    except Exception as error:
        msg = redact_secrets(f"{error}" or type(error).__name__, secrets)[:900]
        answer, failed = {"error": msg}, True
    result = {"content": [{"type": "text", "text": json.dumps(answer, ensure_ascii=False)}], "isError": failed}
    return {**result, "structuredContent": answer} if name == "page" else result


def serve(package: Path) -> None:
    manifest = json.loads((package / "plugin.json").read_text(encoding="utf-8"))
    tools = [
        {"name": tool["mcp_tool"], "description": tool["description"], "inputSchema": tool["input_schema"]}
        for tool in manifest["tools"]
    ]
    tools.append({"name": "page", "description": "The owner's GitHub status page.", "inputSchema": {"type": "object"}})
    writing = threading.Lock()

    def answer(request: dict[str, Any], **reply: Any) -> None:
        line = json.dumps({"jsonrpc": "2.0", "id": request["id"], **reply}, ensure_ascii=False)
        with writing:
            sys.stdout.write(line + "\n")
            sys.stdout.flush()

    def call(request: dict[str, Any]) -> None:
        params = request.get("params", {})
        answer(request, result=_call(params.get("name"), params.get("arguments") or {}))

    for line in sys.stdin:
        request = json.loads(line)
        if "id" not in request or "method" not in request:
            continue
        method = request["method"]
        if method == "initialize":
            info = {"name": manifest["id"], "version": manifest["version"]}
            answer(
                request,
                result={"protocolVersion": "2025-11-25", "capabilities": {"tools": {}}, "serverInfo": info},
            )
        elif method == "ping":
            answer(request, result={})
        elif method == "tools/list":
            answer(request, result={"tools": tools})
        elif method == "tools/call" and request.get("params", {}).get("name") in TOOLS:
            threading.Thread(target=call, args=(request,), daemon=True).start()
        else:
            answer(request, error={"code": -32601, "message": f"{method} is not served"})


if __name__ == "__main__":
    sys.stdin.reconfigure(encoding="utf-8")
    sys.stdout.reconfigure(encoding="utf-8")
    serve(Path(__file__).resolve().parent)
