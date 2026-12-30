#!/usr/bin/env python3
"""Keep every workflow Node declaration equal to the single `.node-version` pin.

The repository admits exactly one Node version: `.node-version`. The release
build previously kept its own literal (`node-version: '22'`) while the pin had
moved on, so the release job compiled the pinned shell module with a runtime the
other jobs never use. This check makes that drift a mechanical failure instead
of a review habit.

It reads text only. It does not build, run or verify any product behavior.
"""
from pathlib import Path, PurePosixPath
import re
import sys

ROOT = Path(__file__).resolve().parents[2]

NODE_VERSION_KEY = re.compile(r"^\s*node-version\s*:\s*(?P<value>.*)$")
NODE_VERSION_FILE_KEY = re.compile(r"^\s*node-version-file\s*:\s*(?P<value>.*)$")
CONTAINER_NODE_IMAGE = re.compile(r"^\s*(?:container|image)\s*:\s*(?P<value>.*)$")
NODE_IMAGE_TAG = re.compile(r"node:(?P<tag>[0-9][^\s@#]*)")


def parse_yaml_scalar(raw):
    """Extract the scalar value from a single-line YAML mapping value,
    respecting single/double quotes and stripping unquoted trailing `#` comments.
    """
    s = raw.strip()
    if not s:
        return ""
    if s[0] == "'":
        # YAML single-quoted scalar: doubled '' escapes a literal apostrophe.
        out = []
        i = 1
        while i < len(s):
            if s[i] == "'":
                if i + 1 < len(s) and s[i + 1] == "'":
                    out.append("'")
                    i += 2
                    continue
                return "".join(out).strip()
            out.append(s[i])
            i += 1
        return "".join(out).strip()
    if s[0] == "\"":
        out = []
        i = 1
        while i < len(s):
            ch = s[i]
            if ch == "\\" and i + 1 < len(s):
                out.append(s[i + 1])
                i += 2
                continue
            if ch == "\"":
                return "".join(out).strip()
            out.append(ch)
            i += 1
        return "".join(out).strip()
    # Unquoted scalar: `#` starts a comment at start-of-value or after whitespace.
    for i, ch in enumerate(s):
        if ch == "#" and (i == 0 or s[i - 1].isspace()):
            return s[:i].strip()
    return s.strip()


def pin(root=ROOT):
    path = Path(root) / ".node-version"
    if not path.is_file():
        raise SystemExit(f"Missing Node pin: {path}")
    return path.read_text(encoding="utf-8").strip()


def declared_pins(text):
    """Yield `(line_number, kind, value)` for every Node version declaration."""
    for number, line in enumerate(text.splitlines(), start=1):
        key = NODE_VERSION_KEY.match(line)
        if key:
            yield number, "node-version", parse_yaml_scalar(key.group("value"))
            continue
        file_key = NODE_VERSION_FILE_KEY.match(line)
        if file_key:
            yield number, "node-version-file", parse_yaml_scalar(file_key.group("value"))
            continue
        container = CONTAINER_NODE_IMAGE.match(line)
        if not container:
            continue
        value = parse_yaml_scalar(container.group("value"))
        tag = NODE_IMAGE_TAG.search(value)
        if tag:
            yield number, "container image", tag.group("tag")


def workflow_files(root=ROOT):
    base = Path(root)
    files = sorted((base / ".github" / "workflows").glob("*.yml"))
    files += sorted((base / ".github" / "workflows").glob("*.yaml"))
    files += sorted((base / ".github" / "actions").glob("*/action.yml"))
    files += sorted((base / ".github" / "actions").glob("*/action.yaml"))
    return files


def _is_canonical_pin_file(value):
    if not value:
        return False
    normalized = PurePosixPath(value.replace("\\", "/")).as_posix()
    return normalized == ".node-version"


def problems(root=ROOT):
    base = Path(root)
    expected = pin(base)
    found = []
    for path in workflow_files(base):
        relative = path.relative_to(base).as_posix()
        for number, kind, value in declared_pins(path.read_text(encoding="utf-8")):
            if kind == "node-version-file":
                if not _is_canonical_pin_file(value):
                    found.append(
                        f"{relative}:{number}: {kind} {value!r} does not point to "
                        f"the canonical \x27.node-version\x27 pin"
                    )
                continue
            if value != expected and not value.startswith(expected + "-"):
                found.append(
                    f"{relative}:{number}: {kind} {value!r} is not the "
                    f".node-version pin {expected!r}"
                )
    return expected, found


def main(argv=None):
    args = list(sys.argv[1:] if argv is None else argv)
    root = Path(args[0]) if args else ROOT
    expected, found = problems(root)
    for message in found:
        print(message, file=sys.stderr)
    print(f"node_pin={expected} workflows={len(workflow_files(root))} drift={len(found)}")
    return 1 if found else 0


if __name__ == "__main__":
    sys.exit(main())
