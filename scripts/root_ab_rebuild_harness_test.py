#!/usr/bin/env python3
"""Focused admission/diagnostic checks; these do not execute native A/B."""
import copy
import importlib.util
import json
from pathlib import Path
import tempfile
import unittest
from unittest import mock
from types import SimpleNamespace

SPEC = importlib.util.spec_from_file_location(
    "root_ab_rebuild_harness", Path(__file__).with_name("root_ab_rebuild_harness.py"))
harness = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(harness)


class RootABRollbackChecks(unittest.TestCase):
    def test_failed_cli_keeps_initial_timeout_and_final_diagnostic(self):
        runner = harness.Harness.__new__(harness.Harness)
        raw = (b"Error: candidate build failed: command deadline elapsed\n"
               + b"warning: compiler diagnostic\n" * 400
               + b"final cleanup observation: process reaped\n")
        runner.cli = lambda *args, **kwargs: (1, b"", raw)
        with self.assertRaises(harness.HarnessStop) as raised:
            runner.cli_json("prepare_a", "update", "prepare")
        message = str(raised.exception)
        self.assertIn("command deadline elapsed", message)
        self.assertIn("final cleanup observation: process reaped", message)
        self.assertIn("full stderr retained", message)
        self.assertLess(len(message), 4100)

    def test_unfinished_build_does_not_claim_a_clean_source_was_dirty(self):
        runner = harness.Harness.__new__(harness.Harness)
        runner.provider_url = None
        runner.require_clean_source = True
        runner._cache = {"source_before_a": {"status_clean": True}}
        boundaries = runner._boundaries()
        self.assertFalse(any("dirty" in line for line in boundaries), boundaries)
        self.assertTrue(any("1/2 pre-build snapshots" in line
                            and "0/2 completed build source revisions" in line
                            for line in boundaries), boundaries)
        with tempfile.TemporaryDirectory() as temporary:
            runner.root = runner.source = Path(temporary)
            runner.binary = Path(__file__)
            runner.candidate_commit = runner.evidence_id = "partial-build-fixture"
            runner.generation_a, runner.generation_b = "a", "b"
            runner.profile, runner.cargo_args, runner.env = "dev", [], {}
            runner.total_deadline = runner.build_timeout = 1
            runner.scripted_latency, runner.started_ms = 0, 1
            runner.receipt_written = False
            runner.failures, runner.cases = ["B was never built"], {}
            runner.journal = SimpleNamespace(emit=lambda *args, **kwargs: None)
            runner._cache["a"] = {"build_id": "observed-build-a"}
            runner._write_receipt(None)
            receipt = json.loads((runner.root / "receipt.json").read_text())
            self.assertEqual(receipt["status"], "failed")
            self.assertEqual(receipt["build"]["generation_a"]["build_id"],
                             "observed-build-a")
            self.assertIsNone(receipt["build"]["generation_b"]["build_id"])
            self.assertFalse(receipt["ab"]["build_ids_distinct"])

    def test_stale_rollback_that_mutates_control_stops_before_valid_submission(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            harness.seal_file(root, "binding/binding.json", {"historical": True})
            runner = harness.Harness.__new__(harness.Harness)
            runner.root, runner.data = root, root / "data"
            runner.generation_a, runner.generation_b = "a", "b"
            runner.evidence_id = "negative-control-fixture"
            runner.failures, runner.cases, runner._cache = [], {}, {}
            runner.journal = SimpleNamespace(emit=lambda *args, **kwargs: None)
            process = SimpleNamespace(pid=42, poll=lambda: None)
            row = {"process": process}
            runner.spawn_runtime = mock.Mock(return_value=row)
            initial = {"selectors": [{"generation": "b", "selector_revision": 4,
                                      "active_epoch": 5}],
                       "heads": [{"mode": "paused"}]}
            live = copy.deepcopy(initial)
            live["selectors"][0].update(selector_revision=5, active_epoch=6)
            changed = copy.deepcopy(live)
            changed["selectors"][0]["selector_revision"] = 6
            runner._started_selection = mock.Mock(return_value=(live, {}))
            runner.wait_for = mock.Mock(return_value=True)
            runner._stop_rollback_processes = mock.Mock()
            runner.stop = mock.Mock()
            json_calls = []

            def cli_json(label, *args, **kwargs):
                json_calls.append(label)
                if label == "rollback_identity_before":
                    return {"agent_id": "subject", "revision": 1}
                if label == "rollback_identity_on_b":
                    return {"agent_id": "subject", "revision": 2,
                            "soul": args[args.index("--set-soul") + 1]}
                raise AssertionError("valid rollback must not follow a mutating refusal")

            runner.cli_json = cli_json
            runner.cli = mock.Mock(return_value=(
                1, b"", b"Error: SELECTOR_REVISION_CONFLICT"))
            a = {"slot_artifact_path": str(root / "a/shenko")}
            b = {"slot_dir": str(root / "b"), "slot_artifact_path": str(root / "b/shenko"),
                 "slot_artifact_sha256": "b-digest", "activation_id": "b-activation"}
            identity = {"exe": b["slot_artifact_path"], "exe_sha256": "b-digest"}
            with (mock.patch.object(harness, "read_db",
                                    side_effect=[initial, live, changed]),
                  mock.patch.object(harness, "read_control_runtime_id",
                                    side_effect=["old-control", "b-control"]),
                  mock.patch.object(harness, "process_identity", return_value=identity)):
                with self.assertRaisesRegex(
                        harness.HarnessStop, "stale_rollback_refused_without_control_mutation"):
                    runner._rollback(a, b)
            self.assertEqual(json_calls, ["rollback_identity_before", "rollback_identity_on_b"])
            runner.cli.assert_called_once()
            runner._stop_rollback_processes.assert_called_once()
            self.assertFalse(runner.cases["AB-10"].finished)

    def test_passed_receipt_requires_the_bound_rollback_observation(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = harness.seal_file(root, "source.json", {"fixture": "source"})
            artifact = root / "artifact"
            harness.write_new(artifact, b"fixture artifact; not executable")
            binding = harness.seal_file(root, "binding.json",
                                        {"fixture": "historical A->B"})
            output = harness.seal_file(
                root, "AB-10.json", {"checks": {"b_fact_preserved": True}})
            observation = {"status": "passed", "checks": {"b_fact_preserved": True},
                           "output": output}
            receipt = {
                "kind": harness.RECEIPT_KIND, "schema_version": harness.RECEIPT_SCHEMA,
                "evidence_id": "unit-fixture", "candidate_commit": "unit-fixture",
                "status": "passed", "source": source,
                "artifact": harness.binding_of(artifact, root),
                "build": {"fixture": True},
                "configuration": {"rollback_required": True},
                "environment": {"fixture": True}, "boundaries": [],
                "run": {"started_unix_ms": 1, "finished_unix_ms": 2, "exit_code": 0,
                        "status": "passed"},
                "cases": [{"case_id": "AB-10", "status": "passed",
                           "observations": {"recovery": observation}}],
                "ab": {"kind": harness.BINDING_KIND, "binding": binding,
                       "rollback": output},
            }
            self.assertEqual(harness.validate_receipt(receipt, root), [])
            missing = copy.deepcopy(receipt)
            missing["cases"] = []
            self.assertTrue(any("AB-10" in error for error in
                                harness.validate_receipt(missing, root)))
            wrong = copy.deepcopy(receipt)
            wrong["ab"]["rollback"] = binding
            self.assertIn("ab.rollback does not bind the AB-10 recovery observation",
                          harness.validate_receipt(wrong, root))
            failed = copy.deepcopy(missing)
            failed["status"] = failed["run"]["status"] = "failed"
            failed["run"]["exit_code"] = 1
            failed["ab"]["rollback"] = None
            self.assertEqual(harness.validate_receipt(
                failed, root, require_passed=False), [])


if __name__ == "__main__":
    unittest.main()
