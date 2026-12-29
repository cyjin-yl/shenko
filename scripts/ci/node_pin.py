#!/usr/bin/env python3
"""Keep every workflow Node declaration equal to the single `.node-version` pin.

The repository admits exactly one Node version: `.node-version`. The release
build previously kept its own literal (`node-version: '22'`) while the pin had
moved on, so the release job compiled the pinned shell module with a runtime the
other jobs never use. This check makes that drift a mechanical failure instead
of a review habit.

It reads text only. It does not build, run or verify any product behavior.
"""
from pathlib import Path
import re
import sys

ROOT = Path(__file__).resolve().parents[2]

# `node-version: '22'`, `node-version: 22.x`, `node-version: ${{ ... }}`
NODE_VERSION_KEY = re.compile(r'^\s*node-version\s*:\s*(?P<value>.+?)\s*$')
# `container: node:24.22.1-bookworm` / `image: node:24-bookworm`
CONTAINER_NODE_IMAGE = re.compile(r'^\s*(?:container|image)\s*:\s*(?P<value>.+?)\s*$')
NODE_IMAGE_TAG = re.compile(r'node:(?P<tag>[0-9][^\s@]*)')


def pin():
    path = ROOT / '.node-version'
    if not path.is_file():
        raise SystemExit(f'Missing Node pin: {path}')
    return path.read_text().strip()


def declared_pins(text):
    """Yield `(line_number, description, value)` for every literal Node pin."""
    for number, line in enumerate(text.splitlines(), start=1):
        key = NODE_VERSION_KEY.match(line)
        if key:
            yield number, 'node-version', key.group('value').strip().strip('\'"')
            continue
        container = CONTAINER_NODE_IMAGE.match(line)
        if not container:
            continue
        tag = NODE_IMAGE_TAG.search(container.group('value'))
        if tag:
            yield number, 'container image', tag.group('tag')


def workflow_files():
    files = sorted((ROOT / '.github' / 'workflows').glob('*.yml'))
    files += sorted((ROOT / '.github' / 'workflows').glob('*.yaml'))
    files += sorted((ROOT / '.github' / 'actions').glob('*/action.yml'))
    files += sorted((ROOT / '.github' / 'actions').glob('*/action.yaml'))
    return files


def problems():
    expected = pin()
    found = []
    for path in workflow_files():
        relative = path.relative_to(ROOT).as_posix()
        for number, kind, value in declared_pins(path.read_text()):
            # A file that points at the pin can never drift; only literals can.
            if '.node-version' in value:
                continue
            if value != expected and not value.startswith(expected + '-'):
                found.append(
                    f'{relative}:{number}: {kind} {value!r} is not the '
                    f'.node-version pin {expected!r}')
    return expected, found


def main():
    expected, found = problems()
    for message in found:
        print(message, file=sys.stderr)
    print(f'node_pin={expected} workflows={len(workflow_files())} drift={len(found)}')
    return 1 if found else 0


if __name__ == '__main__':
    sys.exit(main())
