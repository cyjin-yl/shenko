#!/usr/bin/env python3
"""The Node pin check must reject the drift it exists for, and nothing else.

Run: python3 -I scripts/ci/node_pin_test.py
"""
from pathlib import Path
import subprocess
import sys
import tempfile

SCRIPT = Path(__file__).resolve().parent / "node_pin.py"
sys.path.insert(0, str(SCRIPT.parent))
import node_pin  # noqa: E402


def _run_on_temp_repo(workflow_yaml, pin_version="24.22.1"):
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        (root / ".node-version").write_text(pin_version + "\n", encoding="utf-8")
        wf = root / ".github" / "workflows"
        wf.mkdir(parents=True)
        (wf / "sample.yml").write_text(workflow_yaml, encoding="utf-8")
        expected, found = node_pin.problems(root)
        proc = subprocess.run(
            [sys.executable, "-I", str(SCRIPT), str(root)],
            capture_output=True,
            text=True,
            check=False,
        )
        return expected, found, proc


def scenario_rejects_literal_drift():
    expected, found, proc = _run_on_temp_repo(
        "jobs:\n"
        "  build:\n"
        "    steps:\n"
        "      - uses: actions/setup-node@v4\n"
        "        with:\n"
        "          node-version: '22'\n"
    )
    assert expected == "24.22.1"
    assert len(found) == 1 and "'22'" in found[0], found
    assert proc.returncode == 1, proc.stdout + proc.stderr


def scenario_rejects_literal_drift_with_pin_mention_in_comment():
    _, found, proc = _run_on_temp_repo(
        "jobs:\n"
        "  build:\n"
        "    steps:\n"
        "      - uses: actions/setup-node@v4\n"
        "        with:\n"
        "          node-version: '22' # 与 .node-version 保持一致\n"
    )
    assert len(found) == 1 and "'22'" in found[0], found
    assert proc.returncode == 1, proc.stdout + proc.stderr


def scenario_rejects_wrong_node_version_file():
    _, found, proc = _run_on_temp_repo(
        "jobs:\n"
        "  build:\n"
        "    steps:\n"
        "      - uses: actions/setup-node@v4\n"
        "        with:\n"
        "          node-version-file: .nvmrc\n"
    )
    assert len(found) == 1 and "'.nvmrc'" in found[0], found
    assert proc.returncode == 1, proc.stdout + proc.stderr


def scenario_rejects_wrong_node_version_file_with_comment():
    _, found, proc = _run_on_temp_repo(
        "jobs:\n"
        "  build:\n"
        "    steps:\n"
        "      - uses: actions/setup-node@v4\n"
        "        with:\n"
        "          node-version-file: \".nvmrc\" # .node-version\n"
    )
    assert len(found) == 1 and "'.nvmrc'" in found[0], found
    assert proc.returncode == 1, proc.stdout + proc.stderr


def scenario_accepts_valid_declarations_with_comments():
    _, found, proc = _run_on_temp_repo(
        "jobs:\n"
        "  build:\n"
        "    container: node:24.22.1-bookworm # canonical runtime\n"
        "    steps:\n"
        "      - uses: actions/setup-node@v4\n"
        "        with:\n"
        "          node-version: '24.22.1' # matches .node-version\n"
        "      - uses: actions/setup-node@v4\n"
        "        with:\n"
        "          node-version-file: .node-version # canonical pin\n"
        "      - uses: actions/setup-node@v4\n"
        "        with:\n"
        "          node-version-file: './.node-version'\n"
    )
    assert found == [], found
    assert proc.returncode == 0, proc.stdout + proc.stderr


def scenario_rejects_container_tag_drift():
    _, found, proc = _run_on_temp_repo(
        "jobs:\n"
        "  web:\n"
        "    container: node:22-bookworm # .node-version\n"
    )
    assert len(found) == 1 and "'22-bookworm'" in found[0], found
    assert proc.returncode == 1, proc.stdout + proc.stderr


def scenario_ignores_other_node_mentions():
    _, found, proc = _run_on_temp_repo(
        "jobs:\n"
        "  web:\n"
        "    steps:\n"
        "      - run: node scripts/ci/compiler_browser.mjs\n"
        "      # node:22-bookworm in a comment is not a declaration\n"
    )
    assert found == [], found
    assert proc.returncode == 0, proc.stdout + proc.stderr


def scenario_current_workflows_agree_with_the_pin():
    expected, found = node_pin.problems()
    assert found == [], "\n".join(found)
    assert expected == node_pin.pin()


def main():
    scenarios = (
        ("literal-drift", scenario_rejects_literal_drift),
        ("literal-drift-comment-bypass", scenario_rejects_literal_drift_with_pin_mention_in_comment),
        ("wrong-version-file", scenario_rejects_wrong_node_version_file),
        ("wrong-version-file-comment", scenario_rejects_wrong_node_version_file_with_comment),
        ("valid-with-comments", scenario_accepts_valid_declarations_with_comments),
        ("container-tag-drift", scenario_rejects_container_tag_drift),
        ("other-mentions", scenario_ignores_other_node_mentions),
        ("current-tree", scenario_current_workflows_agree_with_the_pin),
    )
    for name, scenario in scenarios:
        scenario()
        print(f"ok {name}")
    print(f"node_pin_test: {len(scenarios)} scenarios passed")


if __name__ == "__main__":
    sys.exit(main())
