"""Pure receipt assembly and mechanical validation for the root A/B harness.

This module deliberately does not read files, invoke subprocesses, access
network services, or inspect the host.  Callers that need digest verification
resolve receipt bindings first and pass the resulting facts to
``validate_receipt``.
"""
from __future__ import annotations

import os
import re
from pathlib import Path
from typing import Any, Mapping


RECEIPT_KIND = "shenko_native_case_receipt"
RECEIPT_SCHEMA = 1
BINDING_KIND = "shenko_root_ab_rebuild_binding"
BINDING_SCHEMA = 1
SCOPES = ("native", "model", "failure", "recovery")

HEX64 = re.compile(r"^[0-9a-f]{64}$")

# The canonical admission contract requires these envelope fields.  Keep the
# published required sets adjacent to the pure validator so consumers cannot
# drift from the contract while the runtime harness evolves.
REQUIRED_RECEIPT_KEYS = (
    "kind", "schema_version", "evidence_id", "candidate_commit", "status",
    "source", "artifact", "build", "configuration", "environment",
    "boundaries", "run", "cases",
)
REQUIRED_CASE_KEYS = ("case_id", "status", "observations")
REQUIRED_OBSERVATION_KEYS = ("status", "checks", "output")
REQUIRED_RUN_KEYS = ("started_unix_ms", "finished_unix_ms", "exit_code")
REQUIRED_BINDING_KEYS = (
    "kind", "schema_version", "evidence_id", "candidate_commit", "source",
    "generations", "switch", "checks", "boundaries",
)
REQUIRED_GENERATION_KEYS = (
    "generation", "build_id", "artifact", "slot", "activation", "selector",
    "launch_receipts", "route", "build_observation",
)
SURFACE_KEYS = (
    "generation", "build_artifact_generation", "build_observation_generation",
    "activation_to_generation", "slot_manifest_generation", "route_generation",
    "launch_receipt_generation", "head_generation", "selector_generation",
    "build_id", "slot_dir", "slot_artifact_path", "manifest_artifact_path",
    "route_artifact_path", "selector_revision", "selector_epoch", "slot_epoch",
    "launch_receipt_revision", "launch_receipt_epoch", "head_epoch",
)
GENERATION_NAMED_SURFACES = tuple(
    key for key in SURFACE_KEYS
    if key.endswith("_generation") and key != "generation")


def is_hex64(value: Any) -> bool:
    return isinstance(value, str) and bool(HEX64.match(value))


def generation_surface_checks(label: str, facts: Mapping[str, Any]) -> dict[str, Any]:
    """Every generation-bound surface must name exactly this generation."""
    generation = facts.get("generation")
    checks: dict[str, Any] = {
        "%s_generation_is_nonempty" % label: bool(generation),
    }
    for key in GENERATION_NAMED_SURFACES:
        checks["%s_%s" % (label, key)] = facts.get(key) == generation
    return checks


def _paths(facts: Mapping[str, Any]) -> list[tuple[str, Any]]:
    return [
        ("artifact_path", facts.get("artifact_path")),
        ("slot_artifact_path", facts.get("slot_artifact_path")),
        ("manifest_artifact_path", facts.get("manifest_artifact_path")),
        ("route_artifact_path", facts.get("route_artifact_path")),
        ("slot_dir", facts.get("slot_dir")),
    ]


def binding_pair_checks(a: Mapping[str, Any], b: Mapping[str, Any]) -> dict[str, Any]:
    """Cross-generation checks: distinct identity, no crossover references."""
    checks: dict[str, Any] = {
        "distinct_generations": bool(a.get("generation"))
        and a.get("generation") != b.get("generation"),
        "distinct_build_ids": bool(a.get("build_id"))
        and a.get("build_id") != b.get("build_id"),
        "distinct_slot_dirs": bool(a.get("slot_dir"))
        and a.get("slot_dir") != b.get("slot_dir"),
        "distinct_slot_artifact_paths": bool(a.get("slot_artifact_path"))
        and a.get("slot_artifact_path") != b.get("slot_artifact_path"),
        "selector_revision_advanced_by_one":
            isinstance(a.get("selector_revision"), int)
            and b.get("launch_receipt_revision") == a["selector_revision"] + 1,
        "selector_epoch_advanced_by_one":
            isinstance(a.get("selector_epoch"), int)
            and b.get("launch_receipt_epoch") == a["selector_epoch"] + 1,
        "b_head_binds_started_controller_epoch":
            isinstance(b.get("launch_receipt_epoch"), int)
            and b.get("head_epoch") == b.get("selector_epoch")
            and b["head_epoch"] == b["launch_receipt_epoch"] + 1,
        "b_manifest_artifact_inside_b_slot":
            inside(b.get("manifest_artifact_path"), b.get("slot_dir")),
        "b_route_artifact_inside_b_slot":
            inside(b.get("route_artifact_path"), b.get("slot_dir")),
        "b_selected_route_differs_from_a_slot_artifact":
            bool(b.get("route_artifact_path"))
            and os.path.realpath(b["route_artifact_path"])
            != os.path.realpath(a.get("slot_artifact_path") or "/nonexistent"),
    }
    crossover: list[str] = []
    for label, facts, foreign in (("a", a, b), ("b", b, a)):
        for name, path in _paths(facts):
            if not isinstance(path, str) or not path:
                continue
            if foreign.get("slot_dir") and inside(path, foreign["slot_dir"]):
                crossover.append("%s.%s names foreign slot" % (label, name))
            if foreign.get("slot_artifact_path") and \
                    os.path.realpath(path) == \
                    os.path.realpath(foreign["slot_artifact_path"]):
                crossover.append("%s.%s names foreign artifact" % (label, name))
    checks["no_cross_generation_surface_reference"] = not crossover
    checks["crossover_detail"] = tuple(crossover)
    return checks


def _bound_file_errors(
    binding: Any,
    label: str,
    errors: list[str],
    file_facts: Mapping[str, Mapping[str, Any]] | None,
) -> None:
    """Validate a binding and, when supplied, caller-resolved file facts."""
    if not isinstance(binding, dict):
        errors.append("%s is not a binding object" % label)
        return
    path, digest = binding.get("path"), binding.get("sha256")
    if not isinstance(path, str) or not path.strip():
        errors.append("%s has no path" % label)
        return
    if not is_hex64(digest):
        errors.append("%s has no lowercase SHA-256" % label)
        return
    if file_facts is None:
        return
    # Supplied facts mean file verification is enabled: every bound file must
    # have a resolved fact, and a missing or malformed one is an error rather
    # than a silent skip.
    if label not in file_facts:
        errors.append("%s has no caller-resolved file fact" % label)
        return
    fact = file_facts[label]
    if not isinstance(fact, Mapping):
        errors.append("%s file fact is not an object" % label)
        return
    absolute = fact.get("absolute_path", path)
    if not fact.get("is_file"):
        errors.append("%s is not a readable regular file: %s" % (label, absolute))
        return
    if fact.get("sha256") != digest:
        errors.append("%s SHA-256 mismatch: %s" % (label, absolute))


def validate_receipt(
    receipt: Any,
    require_passed: bool = True,
    file_facts: Mapping[str, Mapping[str, Any]] | None = None,
) -> list[str]:
    """Validate receipt structure and optional caller-provided file facts.

    With ``file_facts`` omitted this function is fully pure and validates only
    the receipt's mechanical structure.  A caller may pass facts obtained from
    its own I/O layer to retain digest and regular-file checks without making
    this validator perform filesystem work.

    When ``file_facts`` is supplied it must cover every bound file that has a
    path and a well-formed digest: a missing or malformed fact for such a
    binding is itself an error.
    """
    errors: list[str] = []
    if not isinstance(receipt, dict):
        return ["receipt is not an object"]
    for key in REQUIRED_RECEIPT_KEYS:
        if key not in receipt:
            errors.append("missing receipt field: %s" % key)
    if receipt.get("kind") != RECEIPT_KIND:
        errors.append("receipt kind is not %s" % RECEIPT_KIND)
    if receipt.get("schema_version") != RECEIPT_SCHEMA:
        errors.append("receipt schema_version is not 1")
    for key in ("evidence_id", "candidate_commit"):
        value = receipt.get(key)
        if not isinstance(value, str) or not value.strip():
            errors.append("%s is empty" % key)
    status = receipt.get("status")
    if status not in ("passed", "failed"):
        errors.append("receipt status is not passed/failed")
    if require_passed and status != "passed":
        errors.append("receipt is not a passed observation")
    _bound_file_errors(receipt.get("source"), "source", errors, file_facts)
    _bound_file_errors(receipt.get("artifact"), "artifact", errors, file_facts)
    for key in ("build", "configuration", "environment"):
        value = receipt.get(key)
        if not isinstance(value, dict) or not value:
            errors.append("%s is not a non-empty object" % key)
    boundaries = receipt.get("boundaries")
    if not isinstance(boundaries, list):
        errors.append("boundaries is not an array")
    else:
        for index, item in enumerate(boundaries):
            if not isinstance(item, str) or not item.strip():
                errors.append("boundary %d is not a non-empty string" % index)
    run = receipt.get("run")
    if not isinstance(run, dict):
        errors.append("run is not an object")
    else:
        for key in REQUIRED_RUN_KEYS:
            if key not in run:
                errors.append("missing run field: %s" % key)
        started, finished = run.get("started_unix_ms"), run.get("finished_unix_ms")
        if not isinstance(started, int) or not isinstance(finished, int):
            errors.append("run timestamps are not integers")
        elif finished < started:
            errors.append("run finished before it started")
        code = run.get("exit_code")
        if not isinstance(code, int):
            errors.append("run exit_code is not an integer")
        elif require_passed and code != 0:
            errors.append("run exit_code is not zero")
        if run.get("status") is not None and run.get("status") != status:
            errors.append("run status disagrees with the receipt status")
    cases = receipt.get("cases")
    if not isinstance(cases, list):
        errors.append("cases is not an array")
        cases = []
    if require_passed and not cases:
        errors.append("receipt has no cases")
    seen: set[str] = set()
    for row in cases:
        if not isinstance(row, dict):
            errors.append("case is not an object")
            continue
        for key in REQUIRED_CASE_KEYS:
            if key not in row:
                errors.append("missing case field: %s" % key)
        case_id = row.get("case_id")
        if not isinstance(case_id, str) or not case_id.strip():
            errors.append("case has no case_id")
            continue
        if case_id in seen:
            errors.append("duplicate case: %s" % case_id)
        seen.add(case_id)
        if require_passed and row.get("status") != "passed":
            errors.append("case did not pass: %s" % case_id)
        observations = row.get("observations")
        if not isinstance(observations, dict) or not observations:
            errors.append("case has no observations: %s" % case_id)
            continue
        for scope, observation in observations.items():
            if scope not in SCOPES:
                errors.append("%s: unknown observation scope %s" % (case_id, scope))
                continue
            if not isinstance(observation, dict):
                errors.append("%s/%s is not an object" % (case_id, scope))
                continue
            for key in REQUIRED_OBSERVATION_KEYS:
                if key not in observation:
                    errors.append("%s/%s missing %s" % (case_id, scope, key))
            checks = observation.get("checks")
            if not isinstance(checks, dict) or not checks:
                errors.append("%s/%s has no observed checks" % (case_id, scope))
            elif not all(isinstance(value, bool) for value in checks.values()):
                errors.append("%s/%s check map is not boolean" % (case_id, scope))
            elif require_passed and not all(checks.values()):
                errors.append("%s/%s contains a failed condition" % (case_id, scope))
            if require_passed and observation.get("status") != "passed":
                errors.append("%s/%s did not pass" % (case_id, scope))
            _bound_file_errors(
                observation.get("output"), "%s/%s output" % (case_id, scope),
                errors, file_facts)
    ab = receipt.get("ab")
    if ab is not None:
        if not isinstance(ab, dict):
            errors.append("ab extension is not an object")
        else:
            if ab.get("kind") != BINDING_KIND:
                errors.append("ab extension kind is not %s" % BINDING_KIND)
            _bound_file_errors(ab.get("binding"), "ab.binding", errors, file_facts)
            if ab.get("rollback") is not None:
                _bound_file_errors(ab["rollback"], "ab.rollback", errors, file_facts)
    configuration = receipt.get("configuration")
    if (require_passed and isinstance(configuration, dict)
            and configuration.get("rollback_required")):
        rollback = next((row for row in cases
                         if isinstance(row, dict) and row.get("case_id") == "AB-10"), {})
        observations = rollback.get("observations")
        observation = (observations.get("recovery")
                       if isinstance(observations, dict) else None)
        observation = observation if isinstance(observation, dict) else {}
        if (rollback.get("status") != "passed"
                or observation.get("status") != "passed"):
            errors.append("required B->A rollback observation AB-10 did not pass")
        if not isinstance(ab, dict) or not ab.get("rollback"):
            errors.append("required B->A rollback binding is missing")
        elif ab["rollback"] != observation.get("output"):
            errors.append("ab.rollback does not bind the AB-10 recovery observation")
    return errors


def validate_binding(binding: Any, require_passed: bool = True) -> list[str]:
    """Purely validate the root A/B binding document structure."""
    errors: list[str] = []
    if not isinstance(binding, dict):
        return ["binding is not an object"]
    for key in REQUIRED_BINDING_KEYS:
        if key not in binding:
            errors.append("missing binding field: %s" % key)
    if binding.get("kind") != BINDING_KIND:
        errors.append("binding kind is not %s" % BINDING_KIND)
    if binding.get("schema_version") != BINDING_SCHEMA:
        errors.append("binding schema_version is not 1")
    for key in ("evidence_id", "candidate_commit"):
        value = binding.get(key)
        if not isinstance(value, str) or not value.strip():
            errors.append("binding %s is empty" % key)
    if not isinstance(binding.get("source"), dict):
        errors.append("binding source is not an object")
    generations = binding.get("generations")
    if not isinstance(generations, dict):
        errors.append("binding generations is not an object")
        generations = {}
    for label in ("a", "b"):
        facts = generations.get(label)
        if not isinstance(facts, dict):
            errors.append("binding generations.%s is not an object" % label)
            continue
        for key in REQUIRED_GENERATION_KEYS:
            if key not in facts:
                errors.append("binding generations.%s missing %s" % (label, key))
    if not isinstance(binding.get("switch"), dict):
        errors.append("binding switch is not an object")
    checks = binding.get("checks")
    if not isinstance(checks, dict) or not checks:
        errors.append("binding has no checks")
    elif not all(isinstance(value, bool) for value in checks.values()):
        errors.append("binding checks are not boolean")
    elif require_passed and not all(checks.values()):
        errors.append("binding contains a failed check")
    if not isinstance(binding.get("boundaries"), list):
        errors.append("binding boundaries is not an array")
    return errors


def assemble_case_output(
    case_id: str,
    scope: str,
    checks: Mapping[str, bool],
    finished: bool,
    checks_detail: Mapping[str, Any],
    notes: Mapping[str, Any],
) -> dict[str, Any]:
    """Build the JSON body retained for one case observation."""
    return {
        "schema_version": 1,
        "case_id": case_id,
        "scope": scope,
        "checks": dict(checks),
        "finished": finished,
        "checks_detail": dict(checks_detail),
        **dict(notes),
    }


def assemble_case(
    case_id: str,
    scope: str,
    checks: Mapping[str, bool],
    finished: bool,
    output: Mapping[str, Any],
) -> dict[str, Any]:
    """Build one sealed case observation from caller-provided values."""
    completed = bool(finished and checks and all(checks.values()))
    return {
        "case_id": case_id,
        "status": "passed" if completed else "failed",
        "observations": {scope: {
            "status": "passed" if completed else "failed",
            "checks": dict(checks),
            "output": dict(output),
        }},
    }


def assemble_source_document(
    repo_root: str,
    candidate_commit: str | None,
    binary_binding: Mapping[str, Any],
    fingerprints: list[Any],
) -> dict[str, Any]:
    """Build the retained source observation document."""
    return {
        "schema_version": 1,
        "repo_root": repo_root,
        "candidate_commit": candidate_commit,
        "binary": dict(binary_binding),
        "fingerprints": list(fingerprints),
        "source_snapshot_frozen": False,
        "boundaries": [
            "git-tracked and non-ignored untracked regular files only",
            "ignored files, environment and the compiler closure are not frozen",
        ],
    }


def assemble_receipt(
    *,
    status: str,
    evidence_id: str,
    candidate_commit: str,
    source_binding: Mapping[str, Any],
    artifact_binding: Mapping[str, Any],
    binding_binding: Mapping[str, Any] | None,
    configuration: Mapping[str, Any],
    environment: Mapping[str, Any],
    boundaries: list[str],
    run: Mapping[str, Any],
    cases: list[Mapping[str, Any]],
    facts_a: Mapping[str, Any],
    facts_b: Mapping[str, Any],
    generation_a: str,
    generation_b: str,
    failures: list[str],
    rollback: Mapping[str, Any] | None,
) -> dict[str, Any]:
    """Assemble the final receipt without reading or writing anything."""
    return {
        "kind": RECEIPT_KIND,
        "schema_version": RECEIPT_SCHEMA,
        "evidence_id": evidence_id,
        "candidate_commit": candidate_commit,
        "status": status,
        "source": dict(source_binding),
        "artifact": dict(artifact_binding),
        "build": {
            "provider": "CargoBuildProvider through the product update service",
            "generation_a": {
                "build_id": facts_a.get("build_id"),
                "generation": generation_a,
                "artifact_digest": facts_a.get("artifact_digest"),
                "artifact_sha256": facts_a.get("artifact_file_sha256"),
                "output_directory":
                    (facts_a.get("output_layout") or {}).get("owned_directory"),
            },
            "generation_b": {
                "build_id": facts_b.get("build_id"),
                "generation": generation_b,
                "artifact_digest": facts_b.get("artifact_digest"),
                "artifact_sha256": facts_b.get("artifact_file_sha256"),
                "output_directory":
                    (facts_b.get("output_layout") or {}).get("owned_directory"),
            },
        },
        "configuration": dict(configuration),
        "environment": dict(environment),
        "boundaries": list(boundaries),
        "run": dict(run),
        "cases": [dict(case) for case in cases],
        "ab": {
            "kind": BINDING_KIND,
            "schema_version": BINDING_SCHEMA,
            "binding": dict(binding_binding) if binding_binding is not None else None,
            "rollback": dict(rollback) if rollback is not None else None,
            "generation_a": generation_a,
            "generation_b": generation_b,
            "build_ids_distinct": bool(
                isinstance(facts_a.get("build_id"), str) and facts_a.get("build_id")
                and isinstance(facts_b.get("build_id"), str) and facts_b.get("build_id")
                and facts_a.get("build_id") != facts_b.get("build_id")),
            "matched_source": bool(
                (facts_a.get("_source_state") or {}).get("fingerprint")
                and (facts_a.get("_source_state") or {}).get("fingerprint")
                == (facts_b.get("_source_state") or {}).get("fingerprint")),
            "failures": list(failures),
        },
    }


def inside(path: Any, root: Any) -> bool:
    """Pure path relation used by generation binding checks."""
    if not path or not root:
        return False
    try:
        Path(os.path.realpath(path)).relative_to(Path(os.path.realpath(root)))
        return True
    except ValueError:
        return False
