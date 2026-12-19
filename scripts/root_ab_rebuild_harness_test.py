#!/usr/bin/env python3
"""Focused admission/diagnostic checks; these do not execute native A/B."""
import copy
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest import mock
from types import SimpleNamespace

SPEC = importlib.util.spec_from_file_location(
    "root_ab_rebuild_harness", Path(__file__).with_name("root_ab_rebuild_harness.py"))
harness = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(harness)


class RootABRollbackChecks(unittest.TestCase):
    def test_isolated_harness_help_loads_pure_receipt_helpers(self):
        result = subprocess.run(
            [sys.executable, "-I", str(Path(__file__).with_name(
                "root_ab_rebuild_harness.py")), "--help"],
            capture_output=True, text=True, check=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("--binary", result.stdout)

    def test_symlinked_entrypoint_ignores_a_forged_helper_beside_the_link(self):
        # Launch through a symlink: the helper must resolve next to the real
        # script, never next to the link, where a forged same-named module
        # could otherwise be loaded.
        with tempfile.TemporaryDirectory() as temporary:
            link_dir = Path(temporary)
            (link_dir / "root_ab_receipts.py").write_text(
                'raise RuntimeError("forged helper loaded")\n')
            link = link_dir / "root_ab_rebuild_harness.py"
            link.symlink_to(Path(__file__).with_name("root_ab_rebuild_harness.py"))
            result = subprocess.run(
                [sys.executable, "-I", str(link), "--help"],
                capture_output=True, text=True, check=False)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("--binary", result.stdout)

    def test_receipt_file_fact_gate_rejects_bad_digest_and_missing_fact(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            source = root / "source.json"
            source.write_text('{"fixture": true}\n')
            malformed = {
                "source": {"path": source.name, "sha256": "not-a-sha256"},
                "cases": [],
            }
            # 非法摘要在适配器解析阶段就被拒绝，不应读取完整文件或生成事实。
            with mock.patch.object(harness, "file_sha256") as digest:
                facts = harness._receipt_file_facts(malformed, root)
            digest.assert_not_called()
            self.assertNotIn("source", facts)
            errors = harness._RECEIPTS.validate_receipt(
                malformed, require_passed=False, file_facts=facts)
            self.assertIn("source has no lowercase SHA-256", errors)

        missing = {"source": {"path": "source.json", "sha256": "a" * 64}}
        errors = harness._RECEIPTS.validate_receipt(
            missing, require_passed=False, file_facts={})
        self.assertIn("source has no caller-resolved file fact", errors)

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
            # Exercise the actual B handoff path: selection plus an executable
            # must not advance to live status while its control file is absent
            # or still names A. The activation is submitted exactly once.
            ready = harness.Harness.__new__(harness.Harness)
            ready.root, ready.data = root, root / "data"
            ready.generation_a, ready.generation_b = "a", "b"
            ready.failures, ready.cases = [], {}
            ready._cache = {"a_pid": 41, "a_control_runtime_id": "a-control"}
            ready.journal = SimpleNamespace(emit=mock.Mock())
            ready.deadline = harness.time.monotonic() + 5
            ready.activate = mock.Mock(return_value={
                "state": "awaiting_old_process_retirement", "activation_succeeded": False})
            ready._started_selection = mock.Mock(return_value=(
                {"selectors": [{"route_authority_ref": {}}], "heads": [{}]}, {}))
            ready.status = mock.Mock()
            facts_a = {"selector_revision": 3, "selector_epoch": 4}
            facts_b = {"activation_id": "b-activation", "record": {"expected_selector_revision": 3},
                       "slot_dir": str(root / "b"), "slot_artifact_path": str(root / "b/shenko")}
            with (mock.patch.object(harness, "read_control_runtime_id",
                                    side_effect=[None, "", "a-control", "b-control"]) as endpoint,
                  mock.patch.object(harness, "process_identity", return_value=None),
                  mock.patch.object(harness, "scan_processes", return_value={"runtimes": [{"pid": 42}]}),
                  mock.patch.object(harness, "read_cas", return_value=(b"", {})),
                  mock.patch.object(harness, "read_slot_manifest",
                                    side_effect=RuntimeError("stop after new control was observed")),
                  mock.patch.object(harness.time, "sleep")):
                with self.assertRaisesRegex(RuntimeError, "stop after new control was observed"):
                    ready._switch(facts_a, facts_b)
            self.assertEqual(endpoint.call_count, 4)
            ready.activate.assert_called_once_with("activate_b", "b-activation", 3, timeout=900)
            self.assertTrue(ready.cases["AB-05"].checks["b_control_endpoint_replaced"])
            ready.status.assert_not_called()
            # A bounded gate that obtains no replacement remains false; it
            # does not manufacture a live endpoint or submit another handoff.
            with mock.patch.object(harness, "read_control_runtime_id", return_value=None):
                self.assertIsNone(ready._wait_for_new_control("a-control", "expired-control", 0))
            ready.activate.assert_called_once()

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

            # Reuse this failure-path fixture: exit of the original Popen
            # does not prove that its separately parented handoff child exited.
            artifact = str(runner.data / "versions/a/artifact/shenko")
            digest = "a" * 64
            original = {"pid": 71, "boot_id": "original-boot", "start_ticks": 93,
                        "argv": [artifact, "--data-dir", str(runner.data), "start"],
                        "exe": artifact, "exe_sha256": digest}
            seen = {"processes": [{"pid": 71, "argv": original["argv"]}], "errors": []}
            absent = {"processes": [], "errors": []}
            for variant in ("wrong_digest", "read_error", "poll_error", "changed_incarnation"):
                with self.subTest(cleanup_refusal=variant):
                    identity = copy.deepcopy(original)
                    if variant == "wrong_digest":
                        identity["exe_sha256"] = "b" * 64
                    poller = SimpleNamespace(register=lambda *args: None,
                        poll=mock.Mock(return_value=(
                            [(44, harness.select.POLLNVAL)] if variant == "poll_error" else [])))
                    observations = mock.Mock(return_value=identity)
                    if variant == "read_error":
                        observations.side_effect = PermissionError("original /proc fact unreadable")
                    if variant == "changed_incarnation":
                        changed_identity = copy.deepcopy(original)
                        changed_identity["start_ticks"] += 1
                        observations.side_effect = [original, changed_identity]
                    with (mock.patch.object(harness, "cleanup_process_candidates",
                                            side_effect=[seen, absent]),
                          mock.patch.object(harness, "cleanup_process_identity", observations),
                          mock.patch.object(harness.os, "pidfd_open", return_value=44),
                          mock.patch.object(harness.os, "close"),
                          mock.patch.object(harness.select, "poll", return_value=poller),
                          mock.patch.object(harness.signal, "pidfd_send_signal") as sent):
                        cleanup = runner._stop_owned_processes({artifact: digest})
                    self.assertFalse(cleanup["clean"])
                    self.assertFalse(cleanup["stopped"][0]["retired"])
                    sent.assert_not_called()
            poller = SimpleNamespace(register=lambda *args: None,
                poll=mock.Mock(side_effect=[[], [], [(44, harness.select.POLLIN)]]))
            with (mock.patch.object(harness, "cleanup_process_candidates",
                                    side_effect=[seen, absent]),
                  mock.patch.object(harness, "cleanup_process_identity", return_value=original),
                  mock.patch.object(harness.os, "pidfd_open", return_value=44),
                  mock.patch.object(harness.os, "close"),
                  mock.patch.object(harness.select, "poll", return_value=poller),
                  mock.patch.object(harness.signal, "pidfd_send_signal") as sent):
                cleanup = runner._stop_owned_processes({artifact: digest})
            self.assertTrue(cleanup["clean"])
            self.assertEqual(cleanup["stopped"][0]["identity"], original)
            sent.assert_called_once_with(44, harness.signal.SIGINT)

            runner._cache["rollback_source_selector"] = {
                "generation": "b", "selector_revision": 5, "active_epoch": 6}
            a_slot_name = "a-blake3-" + "a" * 64
            admission_a = {"slot_dir": str(runner.data / "versions" / a_slot_name)}
            admission_b = {"slot_dir": str(runner.data / "versions/b")}
            for path in (root / "unowned" / (a_slot_name + "-rollback-00000000-0000-0000-0000-000000000001"),
                         runner.data / "versions" / a_slot_name,
                         runner.data / "versions" / (a_slot_name + "-rollback-not-an-incarnation")):
                with (mock.patch.object(harness, "read_pointer",
                                        return_value={"slot_dir": str(path)}),
                      mock.patch.object(harness, "read_db") as read,
                      mock.patch.object(harness.signal, "pidfd_send_signal") as sent):
                    with self.assertRaises(harness.HarnessStop):
                        runner._rollback_candidate(admission_a, admission_b)
                    read.assert_not_called()
                    sent.assert_not_called()
            # A genuine product-shaped name reaches the record/custody gate;
            # the previous generation-only prefix rejected it before any read.
            new_slot = runner.data / "versions" / (a_slot_name + "-rollback-00000000-0000-0000-0000-000000000001")
            with (mock.patch.object(harness, "read_pointer",
                                    return_value={"slot_dir": str(new_slot)}),
                  mock.patch.object(harness, "read_db", return_value={}) as read):
                with self.assertRaisesRegex(harness.HarnessStop, "record does not bind"):
                    runner._rollback_candidate(admission_a, admission_b)
                read.assert_called_once_with(new_slot / harness.SLOT_DB)
            runner._cache.pop("rollback_source_selector")

            final_root = root / "failed-run"
            runner.root, runner.data = final_root, final_root / "data"
            artifact = str(runner.data / "versions/a/artifact/shenko")
            rollback_artifact = str(runner.data / "versions/a-rollback-bound/artifact/shenko")
            runner._cache = {"a": {"slot_artifact_path": artifact,
                                   "slot_artifact_sha256": digest},
                             "rollback_candidate": {
                                 "slot_artifact_path": rollback_artifact,
                                 "slot_artifact_sha256": digest}}
            runner.processes = [{"process": SimpleNamespace(poll=lambda: 0)}]
            runner.transport = SimpleNamespace(stop=mock.Mock())
            runner.run = mock.Mock(side_effect=harness.HarnessStop("original AB-04 pause failure"))
            runner._stop_owned_processes = mock.Mock(return_value=cleanup)
            runner._write_receipt = mock.Mock()
            runner.stop.reset_mock()
            with mock.patch.object(harness, "Harness", return_value=runner):
                code = harness.run(Path(__file__), root, final_root, None)
            self.assertEqual(code, 1)
            runner.stop.assert_not_called()
            runner._stop_owned_processes.assert_called_once_with({
                artifact: digest, rollback_artifact: digest})
            self.assertTrue((final_root / "process-cleanup.final.json").is_file())
            self.assertIn("stopped: original AB-04 pause failure", runner.failures)
            self.assertFalse(runner.cases["AB-10"].finished)
            runner.transport.stop.assert_called_once()

    def test_rollback_discovers_the_same_launch_that_exact_selection_binds(self):
        runner = harness.Harness.__new__(harness.Harness)
        runner.wait_for = lambda observe, label, timeout: observe()
        receipt = {"generation": "a", "selector_revision": 8, "selector_epoch": 9}
        state = {"selectors": [{"generation": "a", "selector_revision": 9, "active_epoch": 10}],
                 "heads": [{"software_generation": "a", "controller_epoch": 10, "mode": "paused"}],
                 "launches": [{"selector_revision": 8, "data": receipt}]}
        with mock.patch.object(harness, "read_db", return_value=state):
            select = runner._started_selection
            self.assertEqual(select(None, "rollback", "a", None, None, None, 0), (state, receipt))
            self.assertEqual(select(None, "relaunch", "a", 8, 9, "paused", 0), (state, receipt))
            self.assertIsNone(select(None, "wrong launch", "a", 7, 8, "paused", 0))
            self.assertIsNone(select(None, "wrong mode", "a", 8, 9, "active", 0))
            receipt["selector_revision"] = 7
            self.assertIsNone(select(None, "inconsistent receipt", "a", None, None, None, 0))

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
            missing_field = copy.deepcopy(receipt)
            del missing_field["candidate_commit"]
            self.assertIn("missing receipt field: candidate_commit",
                          harness.validate_receipt(missing_field, root))
            mismatched_digest = copy.deepcopy(receipt)
            mismatched_digest["source"]["sha256"] = "0" * 64
            self.assertTrue(any("source SHA-256 mismatch" in error
                                for error in harness.validate_receipt(
                                    mismatched_digest, root)))
            # The extracted validator remains filesystem-free when no resolved
            # file facts are supplied. The harness adapter above adds digest
            # verification for the legacy public API.
            self.assertEqual(harness._RECEIPTS.validate_receipt(
                mismatched_digest), [])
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

            # Managed Git init must avoid ambient templates; the existing
            # slot predicate still rejects executable metadata or real hooks.
            a_slot, b_slot = root / "slot-a", root / "slot-b"
            a_slot.mkdir()
            program = b_slot / "artifact" / "shenko"
            program.parent.mkdir(parents=True)
            program.write_bytes(b"bound slot artifact fixture\n")
            program.chmod(0o700)
            tree_args = dict(b_artifact_path=program,
                             b_artifact_sha256=harness.file_sha256(program),
                             recorded_artifact_sha256=set())
            self.assertTrue(all(harness.slot_tree_checks(
                a_slot, b_slot, **tree_args)["checks"].values()))
            sample = b_slot / "memory" / ".git" / "hooks" / "post-update.sample"
            sample.parent.mkdir(parents=True)
            sample.write_bytes(b"#!/bin/sh\nexit 0\n")
            sample.chmod(0o770)
            tree = harness.slot_tree_checks(a_slot, b_slot, **tree_args)
            self.assertFalse(tree["checks"][
                "b_slot_executables_are_selected_artifact_or_retained_program"])
            self.assertEqual(tree["foreign_executables"],
                             ["memory/.git/hooks/post-update.sample"])
            active = sample.with_name("post-update")
            sample.rename(active)
            tree = harness.slot_tree_checks(a_slot, b_slot, **tree_args)
            self.assertFalse(tree["checks"][
                "b_slot_executables_are_selected_artifact_or_retained_program"])
            self.assertEqual(tree["foreign_executables"],
                             ["memory/.git/hooks/post-update"])


if __name__ == "__main__":
    unittest.main()
