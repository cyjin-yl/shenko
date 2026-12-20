#!/usr/bin/env python3
"""Focused tests for the Node-WASIX patch fixtures and baseline receipt."""

import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[4]
PATCH = ROOT / "crates/shenko-wasm/ports/node-wasix/patches"
EVIDENCE = ROOT / "docs/evidence/node-wasix-relative-header-20261116/probe"
sys.path.insert(0, str(ROOT / "scripts"))
import build_node_wasix_journey as builder


def load_verifier():
    path = ROOT / "crates/shenko-wasm/ports/node-wasix/verify_relative_header.py"
    spec = importlib.util.spec_from_file_location("verify_relative_header", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


verifier = load_verifier()


class VerifyRelativeHeaderTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory(prefix="relative-header-")
        self.root = Path(self.directory.name)
        self.addCleanup(self.directory.cleanup)

    def run_fixture_command(self, source, output, label, command):
        result = subprocess.run(
            command,
            cwd=source,
            env={"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8",
                 "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null",
                 "GIT_TERMINAL_PROMPT": "0"},
            capture_output=True,
            check=False,
        )
        (output / (label + ".stdout")).write_bytes(result.stdout)
        (output / (label + ".stderr")).write_bytes(result.stderr)
        self.assertEqual(result.returncode, 0, result.stderr.decode(errors="replace"))

    def gyp_before_bytes(self):
        source = self.root / "gyp-reconstruction"
        path = source / "tools/gyp/pylib/gyp/generator/make.py"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes((EVIDENCE / "relocated/effective-source-inputs/tools/gyp/pylib/gyp/generator/make.py").read_bytes())
        subprocess.run(
            ["git", "apply", "--reverse", str(PATCH / "0001-wasi-archive-response-files.patch")],
            cwd=source,
            check=True,
            capture_output=True,
        )
        return path.read_bytes()

    def create_patch_fixture(self, name, link_target, target_bytes):
        source = self.root / name / "source"
        output = self.root / name / "evidence"
        source.mkdir(parents=True)
        output.mkdir()
        gyp_path = source / builder.SOURCE_PATCH["source_path"]
        gyp_path.parent.mkdir(parents=True, exist_ok=True)
        gyp_path.write_bytes(self.gyp_before_bytes())
        target = source / "deps/v8/third_party/simdutf/simdutf-wasi-compat.h"
        target.parent.mkdir(parents=True)
        target.write_bytes(target_bytes)
        link = source / "deps/v8/include/wasi/wasi-simdutf-compat.h"
        link.parent.mkdir(parents=True)
        link.symlink_to(link_target)
        self.run_fixture_command(source, output, "init", ["git", "init", "--quiet"])
        self.run_fixture_command(source, output, "add", ["git", "add", "--all"])
        self.run_fixture_command(source, output, "fixture-commit", [
            "git", "-c", "user.name=Shenko source fixture", "-c", "user.email=fixture@invalid",
            "commit", "--quiet", "-m", "Synthetic original-byte patch fixture",
        ])
        run = lambda label, command: self.run_fixture_command(source, output, label, command)
        builder.apply_source_patch(source, ROOT, output, run)
        return source, output, link, target, link_target

    def test_patch_and_rejection_fixtures(self):
        header = (ROOT / "docs/evidence/node-wasix-source-hosted-43945415290/blob-e855e0ab27eecb80fabb1c05d1abb08caaf3c4d8").read_bytes()
        original_target = os.fsdecode((ROOT / "docs/evidence/node-wasix-source-hosted-43945415290/blob-f7e59ed84434ac2100e830dfc652203f1ccdad48").read_bytes())

        source, output, link, target, _ = self.create_patch_fixture("relocated", original_target, header)
        run = lambda label, command: self.run_fixture_command(source, output, label, command)
        builder.apply_source_link_patch(source, ROOT, output, run)
        self.assertEqual(os.readlink(link), builder.SOURCE_LINK_PATCH["after_target"])
        self.assertEqual(link.read_bytes(), header)
        self.assertEqual(target.read_bytes(), header)

        source, output, link, target, _ = self.create_patch_fixture("changed-link", "../../unrecorded-header.h", header)
        run = lambda label, command: self.run_fixture_command(source, output, label, command)
        with self.assertRaisesRegex(RuntimeError, "fixed upstream header link differs before patching"):
            builder.apply_source_link_patch(source, ROOT, output, run)
        self.assertEqual(os.readlink(link), "../../unrecorded-header.h")
        self.assertEqual(target.read_bytes(), header)
        self.assertFalse((output / "source-link-patch-apply.stdout").exists())

        changed_header = header + b"\n"
        source, output, link, target, original_target = self.create_patch_fixture("changed-header", original_target, changed_header)
        run = lambda label, command: self.run_fixture_command(source, output, label, command)
        with self.assertRaisesRegex(RuntimeError, "fixed upstream header target differs before patching"):
            builder.apply_source_link_patch(source, ROOT, output, run)
        self.assertEqual(os.readlink(link), original_target)
        self.assertEqual(target.read_bytes(), changed_header)
        self.assertFalse((output / "source-link-patch-apply.stdout").exists())

    def create_baseline_repository(self):
        repository = self.root / "repository"
        for relative in (
            "scripts/build_node_wasix_journey.py",
            "scripts/real_node_wasix_journey.py",
            ".github/workflows/node-wasix-source-build.yml",
        ):
            target = repository / relative
            target.parent.mkdir(parents=True, exist_ok=True)
            target.write_bytes((ROOT / relative).read_bytes())
        subprocess.run(["git", "init", "--quiet"], cwd=repository, check=True)
        subprocess.run(["git", "add", "--all"], cwd=repository, check=True)
        subprocess.run([
            "git", "-c", "user.name=Shenko baseline fixture", "-c", "user.email=fixture@invalid",
            "commit", "--quiet", "-m", "Independent baseline fixture",
        ], cwd=repository, check=True)
        baseline = subprocess.run(["git", "rev-parse", "HEAD"], cwd=repository, check=True,
                                  capture_output=True, text=True).stdout.strip()
        marker = repository / "baseline-marker"
        marker.write_text("independent commit\n")
        subprocess.run(["git", "add", "baseline-marker"], cwd=repository, check=True)
        subprocess.run([
            "git", "-c", "user.name=Shenko baseline fixture", "-c", "user.email=fixture@invalid",
            "commit", "--quiet", "-m", "Advance current checkout",
        ], cwd=repository, check=True)
        return repository, baseline

    def test_explicit_baseline_match_records_revision_and_oid(self):
        repository, baseline = self.create_baseline_repository()
        receipt = verifier.baseline_receipt(repository, baseline)
        self.assertEqual(receipt["baseline_mode"], "explicit_baseline_revision")
        self.assertEqual(receipt["baseline_revision"], baseline)
        self.assertEqual(receipt["baseline_commit_oid"], baseline)
        self.assertTrue(receipt["baseline_is_independent"])
        self.assertTrue(receipt["cross_revision_baseline_proof"])
        result = verifier.verify_builder_baseline(repository, receipt)
        self.assertTrue(result["working_tree_matches_baseline"])

    def test_explicit_baseline_mismatch_fails(self):
        repository, baseline = self.create_baseline_repository()
        builder = repository / "scripts/build_node_wasix_journey.py"
        builder.write_bytes(builder.read_bytes() + b"\n# dirty working tree\n")
        receipt = verifier.baseline_receipt(repository, baseline)
        with self.assertRaisesRegex(AssertionError, "differs from baseline"):
            verifier.verify_builder_baseline(repository, receipt)

    def test_default_mode_is_working_tree_consistency_and_rejects_dirty_file(self):
        repository, _ = self.create_baseline_repository()
        builder = repository / "scripts/build_node_wasix_journey.py"
        builder.write_bytes(builder.read_bytes() + b"\n# dirty working tree\n")
        receipt = verifier.baseline_receipt(repository, None)
        self.assertEqual(receipt["baseline_mode"], "working_tree_consistency")
        self.assertEqual(receipt["baseline_revision"], "HEAD")
        self.assertFalse(receipt["cross_revision_baseline_proof"])
        self.assertFalse(receipt["baseline_is_independent"])
        with self.assertRaisesRegex(AssertionError, "differs from baseline"):
            verifier.verify_builder_baseline(repository, receipt)


if __name__ == "__main__":
    unittest.main()
