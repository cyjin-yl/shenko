#!/usr/bin/env python3
"""Check the requirements ledger's acceptance-case bindings and evidence levels.

This is a documentation-integrity check over docs/state and docs/requirements.
It does not build, run or verify the Shenko product, and it never claims that a
requirement is satisfied.

Rules:

- every `acceptance_case_ids` entry of a ledger row must be defined in
  docs/requirements/acceptance-cases.json;
- every defined acceptance case must be referenced by at least one ledger row,
  or be listed in the ledger's top-level `orphan_acceptance_cases` with a
  one-line reason (a case may not be both bound and declared orphan);
- `evidence_level` must use only the four proof scopes of
  docs/specs/verification.md plus `none`.
"""
from pathlib import Path
import json
import sys

ROOT = Path(__file__).resolve().parents[1]
LEDGER = 'docs/state/coverage.json'
CASES = 'docs/requirements/acceptance-cases.json'
# docs/specs/verification.md "四类证明范围" defines exactly these four scopes;
# `none` records that no referenced evidence file exists in the repository.
EVIDENCE_LEVELS = ('native', 'model', 'failure', 'recovery', 'none')

errors = []


def check(condition, message):
    if not condition:
        errors.append(message)


ledger = json.loads((ROOT / LEDGER).read_text())
cases = json.loads((ROOT / CASES).read_text())
defined = [item['case_id'] for item in cases['items']]
check(len(defined) == len(set(defined)), 'Acceptance index has duplicate case ids')
defined_set = set(defined)

rows = ledger['items']
bound = set()
for item in rows:
    identity = item['requirement_id']
    ids = item.get('acceptance_case_ids')
    check(isinstance(ids, list), f'{identity}: acceptance_case_ids is not a list')
    if not isinstance(ids, list):
        continue
    check(len(ids) == len(set(ids)), f'{identity}: duplicate acceptance_case_ids entry')
    for case_id in ids:
        check(case_id in defined_set, f'{identity}: unknown acceptance case {case_id}')
    bound.update(ids)
    level = item.get('evidence_level')
    check(level in EVIDENCE_LEVELS, f'{identity}: evidence_level {level!r} is not a declared proof scope')

declared = ledger.get('orphan_acceptance_cases')
check(isinstance(declared, list), 'Ledger has no top-level orphan_acceptance_cases array')
orphan_ids = set()
if isinstance(declared, list):
    for entry in declared:
        check(isinstance(entry, dict), f'orphan entry is not an object: {entry!r}')
        if not isinstance(entry, dict):
            continue
        case_id = entry.get('case_id')
        reason = entry.get('reason')
        check(case_id in defined_set, f'orphan entry names an unknown acceptance case: {case_id!r}')
        check(case_id not in orphan_ids, f'duplicate orphan entry: {case_id}')
        check(isinstance(reason, str) and reason.strip() and '\n' not in reason,
              f'orphan entry {case_id} has no one-line reason')
        check(case_id not in bound, f'{case_id} is both bound to a ledger row and declared orphan')
        orphan_ids.add(case_id)

uncovered = defined_set - bound - orphan_ids
for case_id in sorted(uncovered):
    errors.append(f'{case_id}: neither bound to a ledger row nor listed in orphan_acceptance_cases')

result = {
    'kind': 'ledger_acceptance_binding_only',
    'product_tested': False,
    'ledger_rows': len(rows),
    'rows_with_acceptance_case_ids': sum(1 for item in rows if item.get('acceptance_case_ids')),
    'bound_case_ids': len(bound),
    'orphan_acceptance_cases': len(orphan_ids),
    'defined_acceptance_cases': len(defined_set),
    'uncovered_acceptance_cases': len(uncovered),
    'rows_with_evidence_level': sum(1 for item in rows if item.get('evidence_level') in EVIDENCE_LEVELS[:4]),
    'errors': errors,
}
print(json.dumps(result, ensure_ascii=False, indent=2))
sys.exit(1 if errors else 0)
