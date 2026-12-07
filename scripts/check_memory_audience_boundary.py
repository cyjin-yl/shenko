#!/usr/bin/env python3
"""Fail if memory recall grows an audience, channel or intimacy filter.

This is a structural guard, not a behavioral test. Claim provenance may name a
channel; the recall predicates and their SQL path may not.
"""
from pathlib import Path
import argparse
import re
import sys

FORBIDDEN = re.compile(
    r"\b(audience|audiences|channel|channels|group|groups|recipient|recipients|"
    r"intimacy|trust|familiarity|speaker)\b",
    re.IGNORECASE,
)
TARGETS = (
    ("crates/shenko-store/src/memory.rs", "MemoryQueryFilter"),
    ("crates/shenko-store/src/memory.rs", "query_memory_entries"),
    ("crates/shenko-memory/src/backend.rs", "RecallQuery"),
    ("crates/shenko-exec-host/src/memory_task.rs", "MemoryInput"),
    ("crates/shenko-ui/src/api.rs", "MemoryQuery"),
)


def block(source: str, declaration: str) -> str:
    match = re.search(
        rf"(?:(?:pub\s+)?struct\s+{declaration}\b|fn\s+{declaration}\b)[^{{;]*\{{",
        source,
    )
    if not match:
        raise ValueError(f"missing struct or function {declaration}")
    start = match.end()
    depth = 1
    for index in range(start, len(source)):
        if source[index] == "{":
            depth += 1
        elif source[index] == "}":
            depth -= 1
            if depth == 0:
                return source[start:index]
    raise ValueError(f"unclosed struct or function {declaration}")


def violations(root: Path) -> list[str]:
    found = []
    for relative, declaration in TARGETS:
        source = (root / relative).read_text()
        body = block(source, declaration)
        code = re.sub(r"//[^\n]*|/\*.*?\*/", "", body, flags=re.DOTALL)
        for match in FORBIDDEN.finditer(code):
            found.append(f"{relative}:{declaration}: forbidden audience-filter reference {match.group()}")
    return found


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--root", type=Path, default=Path(__file__).resolve().parents[1])
    args = parser.parse_args()
    try:
        found = violations(args.root)
    except (OSError, ValueError) as error:
        print(f"memory audience boundary: {error}", file=sys.stderr)
        return 2
    if found:
        print("\n".join(found), file=sys.stderr)
        return 1
    print("memory audience boundary: recall has no audience, channel, group or intimacy predicate")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
