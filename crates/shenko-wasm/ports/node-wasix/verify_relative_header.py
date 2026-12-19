#!/usr/bin/env python3
"""Check the actual fixed patch helpers on retained source bytes; never run Node."""
import argparse
import ast
import hashlib
import json
import os
from pathlib import Path
import platform
import subprocess
import sys
import zipfile


def sha256(raw):
    return hashlib.sha256(raw).hexdigest()


def write_json(path, value):
    path.write_text(json.dumps(value, ensure_ascii=False, indent=2) + "\n")


BUILDER_PATH = "scripts/build_node_wasix_journey.py"
UNCHANGED_BUILDER_COMPONENTS = (
    "build_budget", "BUILD_SECONDS", "ASSETS", "fetch_toolchain",
    "verify_archive_response_rule", "apply_source_patch",
)
UNCHANGED_REPOSITORY_FILES = (
    "scripts/real_node_wasix_journey.py",
    ".github/workflows/node-wasix-source-build.yml",
)


def resolve_commit(repository, revision):
    result = subprocess.run(
        ["git", "rev-parse", "--verify", "--end-of-options", revision + "^{commit}"],
        cwd=repository, capture_output=True, text=True,
    )
    if result.returncode != 0:
        raise RuntimeError(f"could not resolve baseline revision {revision!r}: {result.stderr.strip()}")
    commit = result.stdout.strip()
    if len(commit) != 40 or any(character not in "0123456789abcdef" for character in commit):
        raise RuntimeError(f"baseline revision {revision!r} did not resolve to a full commit OID")
    return commit


def read_committed_file(repository, commit, relative):
    result = subprocess.run(
        ["git", "show", f"{commit}:{relative}"], cwd=repository, capture_output=True,
    )
    if result.returncode != 0:
        raise RuntimeError(f"baseline commit {commit} has no readable {relative}: {result.stderr.decode(errors='replace').strip()}")
    return result.stdout


def baseline_receipt(repository, baseline_revision):
    head_commit = resolve_commit(repository, "HEAD")
    requested_revision = baseline_revision if baseline_revision is not None else "HEAD"
    baseline_commit = resolve_commit(repository, requested_revision)
    explicit = baseline_revision is not None
    if explicit and baseline_commit == head_commit:
        raise RuntimeError("--baseline-rev must resolve to a commit different from HEAD")
    receipt = {
        "baseline_mode": "explicit_baseline_revision" if explicit else "working_tree_consistency",
        "baseline_revision_argument": baseline_revision,
        "baseline_revision": requested_revision,
        "baseline_commit_oid": baseline_commit,
        "baseline_is_independent": explicit,
        "cross_revision_baseline_proof": explicit,
        "working_tree_matches_baseline": False,
    }
    if not explicit:
        receipt["working_tree_matches_head"] = False
    return receipt


def verify_builder_baseline(repository, receipt):
    current_path = repository / BUILDER_PATH
    current = current_path.read_bytes()
    baseline = read_committed_file(repository, receipt["baseline_commit_oid"], BUILDER_PATH)
    if current != baseline:
        raise AssertionError(
            f"working-tree {BUILDER_PATH} differs from baseline "
            f"{receipt['baseline_revision']} ({receipt['baseline_commit_oid']})"
        )
    current_tree = ast.parse(current_path.read_text())
    baseline_tree = ast.parse(baseline)

    def component(tree, name):
        return next(
            node for node in tree.body
            if getattr(node, "name", None) == name
            or isinstance(node, ast.Assign)
            and any(isinstance(target, ast.Name) and target.id == name for target in node.targets)
        )

    for name in UNCHANGED_BUILDER_COMPONENTS:
        assert ast.dump(component(current_tree, name)) == ast.dump(component(baseline_tree, name)), name
    for relative in UNCHANGED_REPOSITORY_FILES:
        if (repository / relative).read_bytes() != read_committed_file(repository, receipt["baseline_commit_oid"], relative):
            raise AssertionError(
                f"working-tree {relative} differs from baseline "
                f"{receipt['baseline_revision']} ({receipt['baseline_commit_oid']})"
            )
    result = {**receipt, "working_tree_matches_baseline": True}
    if receipt["baseline_mode"] == "working_tree_consistency":
        result["working_tree_matches_head"] = True
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--original-evidence", type=Path, required=True)
    parser.add_argument("--work", type=Path, required=True)
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--baseline-rev", help="independent Git revision for the working-tree consistency comparison")
    args = parser.parse_args()
    repository = Path(__file__).resolve().parents[4]
    sys.dont_write_bytecode = True
    sys.path.insert(0, str(repository / "scripts"))
    import build_node_wasix_journey as builder

    work, evidence = args.work.resolve(), args.evidence.resolve()
    assert work != evidence and not work.is_relative_to(evidence) and not evidence.is_relative_to(work)
    work.mkdir(parents=True, exist_ok=False)
    evidence.mkdir(parents=True, exist_ok=False)
    (evidence / "probe-source.py").write_bytes(Path(__file__).read_bytes())
    (evidence / "builder-source.py").write_bytes(Path(builder.__file__).read_bytes())
    original = args.original_evidence.resolve()
    archive = (original / "original.zip").read_bytes()
    assert sha256(archive) == "8048e747580e94197b730e1ebec321088dd45171a0ca1f9edb5076379f895ba5"
    with zipfile.ZipFile(original / "original.zip") as retained:
        gyp = retained.read("source-inputs/" + builder.SOURCE_PATCH["source_path"])
    header = (original / ("blob-" + builder.SOURCE_LINK_PATCH["target_blob"])).read_bytes()
    before = (original / ("blob-" + builder.SOURCE_LINK_PATCH["before_blob"])).read_bytes()
    assert sha256(gyp) == builder.SOURCE_PATCH["before_sha256"]
    assert sha256(header) == builder.SOURCE_LINK_PATCH["target_sha256"]
    assert builder.source_blob(before) == builder.SOURCE_LINK_PATCH["before_blob"]
    commands = []
    windows = []
    environment = {"PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "LC_ALL": "C.UTF-8",
                   "GIT_CONFIG_NOSYSTEM": "1", "GIT_CONFIG_GLOBAL": "/dev/null", "GIT_TERMINAL_PROMPT": "0"}
    summary = {"scope": "Synthetic minimal Git fixtures seeded by verified original bytes; not the upstream checkout or a compiler run",
               "node_or_wasix_executed": False, "product_capability_installed": False,
               "python": sys.version, "platform": platform.platform(), "windows": windows,
               "original_zip_sha256": sha256(archive), "builder_sha256": sha256(Path(builder.__file__).read_bytes()),
               "original_upstream_commit": builder.SOURCE_COMMIT, "original_upstream_tree": builder.SOURCE_TREE,
               "original_header_sha256": sha256(header), "original_link_blob": builder.source_blob(before)}
    summary.update(baseline_receipt(repository, args.baseline_rev))

    def run_at(source, output, label, command):
        result = subprocess.run(command, cwd=source, env=environment, capture_output=True, timeout=10)
        (output / (label + ".stdout")).write_bytes(result.stdout)
        (output / (label + ".stderr")).write_bytes(result.stderr)
        commands.append({"window": source.name, "label": label, "command": command,
                         "exit_code": result.returncode, "stdout_sha256": sha256(result.stdout),
                         "stderr_sha256": sha256(result.stderr)})
        assert result.returncode == 0, commands[-1]

    try:
        for name, refusal in (("relocated", None),
                              ("changed-link", "fixed upstream header link differs before patching"),
                              ("changed-header", "fixed upstream header target differs before patching")):
            source, output = work / name, evidence / name
            source.mkdir(); output.mkdir()
            gyp_path = source / builder.SOURCE_PATCH["source_path"]
            gyp_path.parent.mkdir(parents=True)
            gyp_path.write_bytes(gyp)
            target = source / builder.SOURCE_LINK_PATCH["target_path"]
            target.parent.mkdir(parents=True)
            target.write_bytes(header if name != "changed-header" else header + b"\n")
            link = source / builder.SOURCE_LINK_PATCH["source_path"]
            link.parent.mkdir(parents=True)
            os.symlink(os.fsdecode(before) if name != "changed-link" else "../../unrecorded-header.h", link)
            original_link = os.readlink(link)
            run = lambda label, command: run_at(source, output, label, command)
            run("init", ["git", "init", "--quiet"])
            run("add", ["git", "add", "--all"])
            run("fixture-commit", ["git", "-c", "user.name=Shenko source fixture", "-c", "user.email=fixture@invalid",
                                   "commit", "--quiet", "-m", "Synthetic original-byte patch fixture"])
            archive_record = builder.apply_source_patch(source, repository, output, run)
            try:
                link_record = builder.apply_source_link_patch(source, repository, output, run)
            except RuntimeError as error:
                assert refusal is not None and str(error) == refusal, str(error)
                assert os.readlink(link) == original_link
                assert target.read_bytes() == (header if name != "changed-header" else header + b"\n")
                assert not (output / "source-link-patch-apply.stdout").exists()
                windows.append({"name": name, "expected_refusal": refusal, "actual_refusal": str(error),
                                "link_unchanged": True, "target_unchanged": True, "link_patch_not_executed": True})
            else:
                assert refusal is None
                assert link.is_symlink() and os.readlink(link) == builder.SOURCE_LINK_PATCH["after_target"]
                assert link.resolve(strict=True) == target.resolve(strict=True)
                assert link.read_bytes() == header and target.read_bytes() == header
                windows.append({"name": name, "resolved_target": builder.SOURCE_LINK_PATCH["target_path"],
                                "mode_preserved": True, "target_unchanged": True,
                                "archive_patch": archive_record, "link_patch": link_record})
        summary.update(verify_builder_baseline(repository, summary), passed=True,
                       unchanged_source_components=list(UNCHANGED_BUILDER_COMPONENTS),
                       runtime_runner_unchanged=True, workflow_unchanged=True, distinct_windows=len(windows))
    except BaseException as error:
        summary.update(passed=False, error={"type": type(error).__name__, "message": str(error)})
        raise
    finally:
        write_json(evidence / "commands.json", commands)
        write_json(evidence / "summary.json", summary)
        print(json.dumps(summary, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
