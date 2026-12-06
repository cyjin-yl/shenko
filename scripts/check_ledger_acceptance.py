#!/usr/bin/env python3
"""Validate requirement-to-case links against the current acceptance index."""
import json
from pathlib import Path
import sys

ROOT = Path(__file__).resolve().parents[1]
LEDGER = 'docs/state/coverage.json'
CASES = 'docs/requirements/acceptance-cases.json'
EVIDENCE_LEVELS = {'native', 'model', 'failure', 'recovery', 'none'}


def binding_report(ledger, cases):
    errors = []
    defined = {item['case_id'] for item in cases['items']}
    if len(defined) != len(cases['items']):
        errors.append('Acceptance index has duplicate case ids')

    bound = set()
    rows_with_cases = 0
    rows_with_evidence = 0
    for row in ledger['items']:
        rid = row['requirement_id']
        ids = row.get('acceptance_case_ids')
        if not isinstance(ids, list) or not all(isinstance(cid, str) for cid in ids):
            errors.append(f'{rid}: acceptance_case_ids must be a list of case ids')
            ids = []
        if len(ids) != len(set(ids)):
            errors.append(f'{rid}: duplicate acceptance case')
        for cid in sorted(set(ids) - defined):
            errors.append(f'{rid}: unknown acceptance case {cid}')
        bound.update(defined.intersection(ids))
        if ids:
            rows_with_cases += 1
        else:
            gap = row.get('acceptance_gap')
            if not isinstance(gap, str) or not gap.strip():
                errors.append(f'{rid}: no named case or documented acceptance gap')

        level = row.get('evidence_level')
        if not isinstance(level, str) or level not in EVIDENCE_LEVELS:
            errors.append(f'{rid}: unknown evidence level {level!r}')
        elif level != 'none':
            rows_with_evidence += 1
            if not row.get('evidence_refs'):
                errors.append(f'{rid}: evidence level {level} has no evidence reference')
        if row['satisfied'] and (not ids or level == 'none'):
            errors.append(f'{rid}: satisfaction requires named cases and evidence')

    missing = sorted(defined - bound)
    errors.extend(f'{cid}: no requirement references this case' for cid in missing)
    return {
        'kind': 'ledger_acceptance_binding_only',
        'product_tested': False,
        'ledger_rows': len(ledger['items']),
        'rows_with_acceptance_case_ids': rows_with_cases,
        'rows_without_acceptance_case_ids': len(ledger['items']) - rows_with_cases,
        'defined_acceptance_cases': len(defined),
        'bound_case_ids': len(bound),
        'uncovered_acceptance_cases': len(missing),
        'rows_with_evidence_level': rows_with_evidence,
        'errors': errors,
    }


if __name__ == '__main__':
    report = binding_report(json.loads((ROOT / LEDGER).read_text()),
                            json.loads((ROOT / CASES).read_text()))
    print(json.dumps(report, ensure_ascii=False, indent=2))
    sys.exit(bool(report['errors']))
