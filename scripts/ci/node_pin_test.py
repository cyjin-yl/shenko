#!/usr/bin/env python3
"""The Node pin check must reject the drift it exists for, and nothing else.

Run: python3 -I scripts/ci/node_pin_test.py
"""
from pathlib import Path
import sys

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / 'scripts' / 'ci'))
import node_pin  # noqa: E402


def scenario_rejects_literal_drift():
    found = list(node_pin.declared_pins(
        "      - uses: actions/setup-node@v4\n"
        "        with:\n"
        "          node-version: '22'\n"))
    assert found == [(3, 'node-version', '22')], found


def scenario_accepts_the_pin_reference():
    found = list(node_pin.declared_pins(
        "        with:\n"
        "          node-version-file: .node-version\n"))
    assert found == [], found


def scenario_matches_the_container_tag():
    found = list(node_pin.declared_pins(
        "    container: node:24.22.1-bookworm\n"))
    assert found == [(1, 'container image', '24.22.1-bookworm')], found


def scenario_ignores_other_node_mentions():
    found = list(node_pin.declared_pins(
        "          run: node scripts/ci/compiler_browser.mjs\n"
        "          # node:24.22.1-bookworm in a comment is not a declaration\n"))
    assert found == [], found


def scenario_current_workflows_agree_with_the_pin():
    expected, found = node_pin.problems()
    assert found == [], '\n'.join(found)
    assert expected == node_pin.pin()


def main():
    scenarios = (
        ('literal-drift', scenario_rejects_literal_drift),
        ('pin-reference', scenario_accepts_the_pin_reference),
        ('container-tag', scenario_matches_the_container_tag),
        ('other-mentions', scenario_ignores_other_node_mentions),
        ('current-tree', scenario_current_workflows_agree_with_the_pin),
    )
    for name, scenario in scenarios:
        scenario()
        print(f'ok {name}')
    print(f'node_pin_test: {len(scenarios)} scenarios passed')


if __name__ == '__main__':
    main()
