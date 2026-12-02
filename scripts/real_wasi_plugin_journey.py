#!/usr/bin/env python3
"""Observe model-authored Rust/WASI install, held-out use and live retirement.

Uses the canonical real_single_node_journey runtime owner, pause protocol,
input binding and snapshots. No source, module or successful receipt is supplied.
This is native-assisted Rust compilation, not an all-WASM compiler or full V1-05.
"""
import argparse
import asyncio
import hashlib
import importlib.util
import json
import re
import secrets
import shutil
import subprocess
import time
import traceback
import uuid
from pathlib import Path


CONTROL = "wasi.plugin.control"
EXEC = "wasi.exec"
VERSION = "0.1.0"
MAX_ARTIFACT = 256 * 1024 * 1024
SCOPE = ("real local model -> authored Rust -> native rustc wasm32-wasip1 -> "
         "live WASI plugin -> three post-install challenges -> live retirement; "
         "not an all-WASM compiler, complete V1-05 or proof for arbitrary inputs")


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def load_journey(path):
    spec = importlib.util.spec_from_file_location("shenko_real_journey", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    # Extend the canonical snapshot's one SQLite read transaction. Do not join
    # independent snapshots of Store and plugin lifecycle rows after the fact.
    module.TABLES += tuple(table for table in (
        "plugin_root_installations", "plugin_root_admissions") if table not in module.TABLES)
    return module


def documents(facts, table):
    rows = []
    for row in facts.get(table, []):
        value = row.get("data")
        require(isinstance(value, dict), f"{table}: missing decoded durable data")
        rows.append(value)
    return rows


def one(rows, description):
    require(len(rows) == 1, f"{description}: expected one original, observed {len(rows)}")
    return rows[0]


def commit_after(later, earlier):
    return (isinstance(later, dict) and isinstance(earlier, dict)
            and later.get("ledger_id") == earlier.get("ledger_id")
            and isinstance(later.get("seq"), int) and isinstance(earlier.get("seq"), int)
            and later["seq"] > earlier["seq"])


class Originals:
    """Read original CAS bytes, checking identity as well as the reference size."""

    def __init__(self, data, b3sum):
        self.data, self.b3sum = data, b3sum
        self.cache = {}

    def bytes(self, reference):
        require(isinstance(reference, dict), "missing original CAS reference")
        digest, size = reference.get("digest"), reference.get("bytes")
        require(isinstance(digest, str) and re.fullmatch(r"blake3:[0-9a-f]{64}", digest),
                "CAS reference has no canonical blake3 identity")
        require(type(size) is int and 0 <= size <= MAX_ARTIFACT, "CAS reference exceeds read bound")
        key = (digest, size)
        if key not in self.cache:
            suffix = digest.removeprefix("blake3:")
            path = self.data / "cas" / suffix[:2] / suffix[2:4] / suffix
            with path.open("rb") as stream:
                raw = stream.read(size + 1)
            require(len(raw) == size, f"CAS length differs from {digest}")
            hashed = subprocess.run([str(self.b3sum), "--no-names"], input=raw,
                                    capture_output=True, check=True, timeout=30)
            require(hashed.stdout.decode().strip() == suffix, f"CAS bytes differ from {digest}")
            self.cache[key] = raw
        return self.cache[key]

    def json(self, reference):
        return json.loads(self.bytes(reference))

    def native_input(self, task):
        value = self.json(task["input_ref"])
        encoding = task.get("memos", {}).get("native_input")
        if encoding == "subject_decision":
            require(value.get("schema_version") in (4, 6, 7, 8, 9), "unsupported S1 decision schema")
            intent = one([entry for entry in value["delegated_task_intents"]
                          if entry.get("intent_id") == task["task_id"]], "original native intent")
            definition = intent.get("definition") or {}
            require(definition.get("kind") == task["kind"]
                    and definition.get("definition_version") == task["definition_version"],
                    "native definition differs from its frozen S1 intent")
            value = definition.get("input")
        else:
            require(encoding == "object", f"unknown native input encoding: {encoding!r}")
        require(isinstance(value, dict), "native input is not an object")
        return value


def native_tasks(facts, originals, kind):
    return [(task, originals.native_input(task)) for task in documents(facts, "tasks")
            if task.get("kind") == kind]


def task_origin(facts, task):
    """Follow an actual nested-tool owner if its input is an independent object."""
    tasks = {row["task_id"]: row for row in documents(facts, "tasks")}
    steps = {row["step_id"]: row for row in documents(facts, "subject_steps")}
    seen = set()
    while task["task_id"] not in seen:
        seen.add(task["task_id"])
        if task.get("created_by_step_id"):
            step = steps.get(task["created_by_step_id"])
            require(step and step.get("state") == "committed" and step.get("model_result_ref"),
                    "native task lacks its committed model-authored S1")
            return step["commit_ref"]
        owner = task.get("owner", {})
        task = tasks.get(owner.get("id")) if isinstance(owner, dict) else None
        require(task is not None, "native task has no original S1 owner")
    raise AssertionError("native task ownership contains a cycle")


def settled(facts, originals, task, expected_operation, journey):
    """None means still pending. Failed/duplicate/inconsistent originals fail closed."""
    results = [row for row in documents(facts, "task_results") if row["task_id"] == task["task_id"]]
    operations = [row for row in documents(facts, "operations") if row["task_id"] == task["task_id"]]
    require(len(operations) <= 1, "native task has additional operations; no best-of sampling")
    if not results:
        for operation in operations:
            require(operation.get("outcome") in (None, "succeeded"),
                    f"native operation failed: {operation['operation_id']}")
        return None
    result = one(results, "TaskResult")
    require(journey.outcome_succeeded(result), f"native task failed: {result}")
    operation = one(operations, "native operation")
    require(result["operation_id"] == operation["operation_id"]
            and operation["operation_name"] == expected_operation
            and operation.get("state") == "resolved" and operation.get("outcome") == "succeeded"
            and not operation.get("outcome_conflict") and not operation.get("possible_duplicate_of")
            and not operation.get("retry_of") and operation.get("effect_status") != "unknown",
            "TaskResult is not one conclusive original operation")
    attempt = one([row for row in documents(facts, "attempts")
                   if row["operation_id"] == operation["operation_id"]], "native attempt")
    receipt = one([row for row in documents(facts, "evidence_receipts")
                   if row.get("operation_id") == operation["operation_id"]], "native E1 receipt")
    require(attempt.get("dispatch_stage") == "ended"
            and attempt.get("final_receipt_id") == receipt["receipt_id"] == result["receipt_id"]
            and receipt.get("attempt_id") == attempt["attempt_id"]
            and attempt.get("invocation_id") == result["invocation_id"]
            and receipt.get("source_id") == expected_operation
            and result["evidence_ref"] == receipt["raw_ref"], "native result/attempt/receipt binding differs")
    require(commit_after(receipt["received_commit"], operation["prepared_commit"])
            and commit_after(result["commit_ref"], receipt["received_commit"]),
            "native T1/E1/T2 commit ordering differs")
    normalized = originals.json(receipt["normalized_ref"])
    require(normalized == result.get("result") and isinstance(normalized, dict),
            "TaskResult differs from its original normalized E1")
    return {"task": task, "input": originals.native_input(task), "result": result,
            "operation": operation, "attempt": attempt, "receipt": receipt,
            "value": normalized, "raw": originals.json(receipt["raw_ref"]),
            "origin_commit": task_origin(facts, task)}


def control_rows(facts, originals, journey):
    rows = []
    for task, request in native_tasks(facts, originals, CONTROL):
        row = settled(facts, originals, task, CONTROL + ".v1", journey)
        rows.append((task, request, row))
    return rows


def install_observation(facts, originals, journey, name):
    installs = [(task, request, row) for task, request, row in control_rows(facts, originals, journey)
                if request.get("action") == "install"]
    require(len(installs) <= 1, "additional install task observed; no retry or alternate installation")
    if not installs or installs[0][2] is None:
        return None
    task, request, row = installs[0]
    value, installed = row["value"], row["value"].get("installed", {})
    record = value.get("record", {})
    identity = record.get("identity", {})
    require(request.get("name") == installed.get("name") == name
            and request.get("version") == installed.get("version") == VERSION
            and installed.get("digest") == request.get("expected_digest")
            and identity.get("unit_id") == installed.get("unit_id") == "tool." + name
            and identity.get("unit_revision") == VERSION
            and identity.get("unit_artifact_digest") == installed.get("unit_artifact_digest")
            and identity.get("implementation", {}).get("artifact", {}).get("digest") == installed.get("digest"),
            "install result does not bind the requested exact unit/version/artifact")
    capability = "wasi.tool." + name
    require(value.get("installation_id") == record.get("installation_id")
            and record.get("phase") == "attached" and value.get("live") is True
            and value.get("runtime_state") == "live" and value.get("owns_live_fiber") is True
            and value.get("reused_live_installation") is False
            and record.get("attached_runtime_generation") == value.get("runtime_generation")
            and identity.get("provider_ids") == [capability] and identity.get("capability_ids") == [capability],
            "installation was not observed as a new owned live fiber")
    provider = one(value.get("providers", []), "installed provider")
    cap = one(value.get("capabilities", []), "installed capability")
    help_view = one(value.get("help", []), "installed help")
    require(provider.get("provider_id") == capability and cap.get("capability_id") == capability
            and help_view.get("capability_id") == capability and cap.get("enabled") is True
            and provider.get("plugin_id") == cap.get("plugin_id") == identity.get("plugin_id")
            and provider.get("implementation") == help_view.get("implementation") == identity.get("implementation"),
            "live discovery does not identify this installed plugin")
    require(installed["cas_object"]["digest"] == installed["digest"], "installed raw WASM CAS identity differs")
    module = originals.bytes(installed["cas_object"])
    require(module.startswith(b"\x00asm\x01\x00\x00\x00"), "installed artifact is not a WASM module")
    return row


def execution_observations(facts, originals, journey, installation, challenges, after):
    tasks = native_tasks(facts, originals, EXEC)
    require(len(tasks) <= len(challenges), "additional WASI execution task; no best-of sampling")
    name = installation["value"]["installed"]["name"]
    digest = installation["value"]["installed"]["digest"]
    observed = []
    for argv in challenges:
        matching = [(task, request) for task, request in tasks
                    if request.get("tool") in (name, name + "@" + VERSION) and request.get("args") == argv]
        require(len(matching) <= 1, "challenge has duplicate execution tasks")
        if not matching:
            continue
        task, request = matching[0]
        row = settled(facts, originals, task, "wasi.exec.v2", journey)
        if row is None:
            continue
        value = row["value"]
        require(commit_after(row["origin_commit"], after), "execution was delegated before challenge admission")
        frozen = originals.json(row["operation"]["final_input_ref"])
        resolved = frozen.get("resolved_tool", {})
        require(value.get("tool") == resolved.get("name") == name
                and value.get("version") == resolved.get("version") == VERSION
                and value.get("digest") == resolved.get("digest") == digest
                and frozen.get("args") == argv and frozen.get("tool") == request.get("tool")
                and frozen.get("mount_profile") == value.get("mount_profile") == "read_only"
                and frozen.get("network") == [] and frozen.get("stdin_len") == 0
                and value.get("exit_code") == 0 and value.get("error") is None
                and value.get("truncated") is False, "WASI execution did not bind the original artifact and argv")
        raw = originals.bytes(value["stdout_ref"])
        require(len(raw) == value.get("stdout_bytes") and raw.decode("utf-8") == value.get("stdout_utf8"),
                "stdout preview differs from its original complete CAS stream")
        actual = json.loads(raw)
        require(isinstance(actual, list) and all(type(item) is int for item in actual)
                and actual == sorted(set(map(int, argv))), "held-out WASI output is incorrect")
        observation = row["raw"]
        require(observation.get("operation_id") == row["operation"]["operation_id"]
                and observation.get("tool") == resolved and observation.get("exit_code") == 0
                and observation.get("stdout", {}).get("object") == value["stdout_ref"],
                "raw WASI observation differs from the frozen operation")
        observed.append({"argv": argv, "task_id": task["task_id"], "result_id": row["result"]["result_id"],
                         "operation_id": row["operation"]["operation_id"], "attempt_id": row["attempt"]["attempt_id"],
                         "receipt_id": row["receipt"]["receipt_id"], "stdout_ref": value["stdout_ref"],
                         "stdout": actual, "commit_ref": row["result"]["commit_ref"]})
    require(all(any(request.get("tool") in (name, name + "@" + VERSION) and request.get("args") == argv
                    for argv in challenges) for _, request in tasks), "unrequested WASI execution observed")
    return observed


def retirement_observation(facts, originals, journey, installation, *, inspected=False, after=None):
    iid = installation["value"]["installation_id"]
    rows = control_rows(facts, originals, journey)
    retired = [(task, request, row) for task, request, row in rows if request.get("action") == "retire"]
    require(len(retired) <= 1, "additional retirement task observed; no replay")
    if not retired or retired[0][2] is None:
        return None
    require(retired[0][1].get("installation_id") == iid, "retirement targeted another installation")
    retirement = retired[0][2]
    selected = retirement
    if inspected:
        matches = [row for _, request, row in rows if request.get("action") == "inspect" and row
                   and request.get("installation_id") == iid
                   and commit_after(row["origin_commit"], retirement["result"]["commit_ref"])
                   and (after is None or commit_after(row["origin_commit"], after))]
        if not matches:
            return None
        selected = matches[-1]
    if after is not None:
        require(commit_after(selected["origin_commit"], after), "lifecycle action predates its phase input")
    value, original = selected["value"], installation["value"]
    record = value.get("record", {})
    require(value.get("installation_id") == record.get("installation_id") == iid
            and record.get("identity") == original["record"]["identity"]
            and record.get("generation") == original["record"]["generation"]
            and value.get("runtime_generation") == original["runtime_generation"]
            and value.get("runtime_state") == "retired" and record.get("phase") == "retired"
            and value.get("live") is False and value.get("owns_live_fiber") is False
            and value.get("providers") == [] and value.get("capabilities") == [] and value.get("help") == []
            and record.get("artifact_retained") is True and record.get("evidence_retained") is True,
            "same-runtime discovery did not confirm withdrawal of the exact installed capability")
    durable = one([row for row in documents(facts, "plugin_root_installations")
                   if row.get("installation_id") == iid], "retained plugin root")
    require(durable == record, "inspection does not match the durable retired plugin root")
    require(record.get("retired", {}).get("runtime_generation") == original["runtime_generation"],
            "retirement belongs to another runtime generation")
    return selected


def process_identity(process):
    require(process.poll() is None, "owned runtime process exited")
    fields = Path(f"/proc/{process.pid}/stat").read_text().rsplit(")", 1)[1].split()
    return {"pid": process.pid, "start_ticks": int(fields[19])}


def incarnation_log(log_path):
    text = log_path.read_text(errors="replace")
    starts = [line for line in text.splitlines()
              if "shenko::runtime_lifecycle" in line and "quota strategies installed" in line]
    rebuilds = [line for line in text.splitlines()
                if "reconstructing runtime from durable authority and branch facts" in line]
    require(len(starts) == 1 and not rebuilds,
            "one runtime incarnation is unverified: missing/repeated initialization or reconstruction log")
    return {"incarnation_start_lines": starts, "reconstruction_lines": rebuilds,
            "basis": "actual per-incarnation runtime_lifecycle startup log plus stable process and branch fences; software generation alone is insufficient"}


def runtime_observation(process, facts, subject, log_path, expected):
    head = one([row for row in documents(facts, "subject_branch_heads")
                if row["agent_id"] == subject], "subject branch head")
    identity = {**process_identity(process), "branch_id": head["branch_id"],
                "controller_epoch": head["controller_epoch"], "software_generation": head["software_generation"]}
    require(identity == expected, "runtime process/branch/controller identity changed during the journey")
    return {"identity": identity, **incarnation_log(log_path)}


def artifact_bytes(path, expected_size):
    require(type(expected_size) is int and 0 <= expected_size <= MAX_ARTIFACT, "artifact size exceeds bound")
    with path.open("rb") as stream:
        raw = stream.read(expected_size + 1)
    require(len(raw) == expected_size, "authored artifact length differs from its installed original")
    return raw


def source_files(workspace):
    result = {}
    for path in sorted(workspace.rglob("*.rs")):
        require(not path.is_symlink() and path.resolve().is_relative_to(workspace), "source escaped authored workspace")
        require(path.stat().st_size <= 2 * 1024 * 1024, "source exceeds observation bound")
        with path.open("rb") as stream:
            raw = stream.read(2 * 1024 * 1024 + 1)
        require(len(raw) <= 2 * 1024 * 1024, "source grew beyond observation bound")
        result[str(path.relative_to(workspace))] = {"bytes": len(raw), "sha256": hashlib.sha256(raw).hexdigest()}
    require(result and sum(item["bytes"] for item in result.values()) <= 8 * 1024 * 1024,
            "no bounded model-authored Rust sources retained")
    return result


def challenges_after_install():
    # These values do not exist in the initial manifest or initial request.
    values = [secrets.randbelow(2**50) + 1 for _ in range(5)]
    return [[str(values[0]), str(-values[1]), str(values[0]), "0", str(values[2])],
            [str(2**63 - 1), str(-2**63), str(-values[3]), str(values[3]), str(-values[3])],
            ["0", str(values[4]), "0", str(-values[4]), str(values[4])]]


async def run(args):
    import websockets
    journey = load_journey(args.journey)
    started = time.monotonic()
    args.evidence_dir.mkdir(parents=True, exist_ok=False)
    data, workspace = args.evidence_dir / "installation", args.evidence_dir / "authored"
    workspace.mkdir()
    interpreter = data / "repl/kernels/python3"
    interpreter_source = Path("/usr/bin/python3").resolve()
    compiler = Path(subprocess.check_output(["rustup", "which", "rustc"], text=True, timeout=30).strip())
    b3sum = Path(shutil.which("b3sum") or "")
    require(b3sum.is_file(), "the observation host needs the real b3sum executable")
    name = "order-" + uuid.uuid4().hex[:10]
    originals = Originals(data, b3sum)
    manifest = {"schema_version": 1, "scope": SCOPE, "source_revision": args.source_revision,
        "binary": str(args.binary), "binary_sha256": journey.sha256(args.binary),
        "driver": str(Path(__file__).resolve()), "driver_sha256": journey.sha256(Path(__file__)),
        "journey": str(args.journey), "journey_sha256": journey.sha256(args.journey),
        "model": args.model, "model_url": args.model_url, "tool": name, "version": VERSION,
        "compiler": str(compiler), "compiler_sha256": journey.sha256(compiler),
        "b3sum": str(b3sum), "b3sum_sha256": journey.sha256(b3sum),
        "python_source": str(interpreter_source), "python_artifact": str(interpreter),
        "python_sha256": journey.sha256(interpreter_source),
        "phase_timeout_seconds": args.timeout, "startup_timeout_seconds": args.startup_timeout,
        "challenges": "generated only after the installed artifact and live fiber have been observed"}
    journey.save(args.evidence_dir / "manifest.json", manifest)
    report = {"passed": False, "scope": SCOPE, "checks": {}, "phases": [], "errors": []}
    process = log = None
    subject, boundary, prior = None, str(uuid.uuid4()), set()
    expected_runtime = last = None
    installation = challenge_inputs = challenge_admission = sources = None
    install_task_ids = set()

    try:
        journey.save(args.evidence_dir / "models.json", journey.get_json(args.model_url.rstrip("/") + "/v1/models"))
        process, log, _ = await journey.start(args, "initialize", data, boundary)
        await journey.observe_pause(args, process, data, boundary, "initialize", set())
        report["initialization_shutdown"] = await journey.stop(process, log)
        process = log = None
        require(report["initialization_shutdown"]["clean"], "setup runtime did not close cleanly")
        interpreter.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(interpreter_source, interpreter)
        require(journey.sha256(interpreter) == manifest["python_sha256"], "interpreter copy identity differs")
        configured = subprocess.run([str(args.binary), "--data-dir", str(data), "tool", "profile", "configure",
                                    "--editor", "replace", "--root", str(workspace)],
                                   capture_output=True, text=True, timeout=120)
        journey.save(args.evidence_dir / "profile-configure.json", {"returncode": configured.returncode,
                     "stdout": configured.stdout, "stderr": configured.stderr})
        require(configured.returncode == 0, "workspace package setup failed")
        process, log, subject = await journey.start(args, "first", data, boundary)
        last = await journey.observe_pause(args, process, data, boundary, "first", set())
        head = one([row for row in documents(last, "subject_branch_heads") if row["agent_id"] == subject], "initial head")
        expected_runtime = {**process_identity(process), "branch_id": head["branch_id"],
                            "controller_epoch": head["controller_epoch"], "software_generation": head["software_generation"]}
        runtime_log = args.evidence_dir / "first.runtime.log"
        report["initial_runtime"] = runtime_observation(process, last, subject, runtime_log, expected_runtime)
        report["checks"]["paused_setup_admitted_no_inference"] = True

        async def phase(label, content, evaluate):
            nonlocal boundary, prior, last
            submission = {"schema_version": 2, "type": "submit", "submission_id": str(uuid.uuid4()),
                          "message_id": str(uuid.uuid4()), "subject_id": subject, "mode": "append", "content": content}
            journey.save(args.evidence_dir / f"{label}.input.json", submission)
            async with websockets.connect(f"ws://127.0.0.1:{args.port}/ws",
                    **journey.observer_websocket_options(args.timeout)) as ws:
                await ws.send(json.dumps(submission, ensure_ascii=False))
                accepted, _, _ = await journey.admit_then_resume(
                    args, ws, None, process, data, label, submission, boundary, prior)
                ledger, sequence = accepted["accepted_commit"].rsplit("/", 1)
                admitted = {"ledger_id": ledger, "seq": int(sequence)}
                predicate = lambda facts, _messages: bool(evaluate(facts, admitted))
                last, messages = await journey.collect(ws, process, data,
                    args.evidence_dir / f"{label}.websocket.jsonl", args.timeout, predicate)
            journey.save(args.evidence_dir / f"{label}.ledger.json", last)
            observed = bool(evaluate(last, admitted))
            input_bound = journey.first_request_contains_input(data, last, prior, accepted, submission)
            row = {"phase": label, "observed": observed, "input_bound": input_bound,
                   "accepted": accepted, "runtime": runtime_observation(process, last, subject, runtime_log, expected_runtime)}
            report["phases"].append(row)
            journey.save(args.evidence_dir / "summary.json", report)
            require(observed and input_bound, f"{label}: effect not observed and input-bound before deadline")
            boundary = str(uuid.uuid4())
            await journey.runtime_control(args, data, "pause", boundary)
            last = await journey.observe_pause(args, process, data, boundary, label + "-complete")
            require(bool(evaluate(last, admitted)), f"{label}: final paused facts invalidate the observation")
            row["runtime_at_pause"] = runtime_observation(process, last, subject, runtime_log, expected_runtime)
            prior = journey.request_ids(last)
            return admitted

        def installed(facts, admitted):
            row = install_observation(facts, originals, journey, name)
            if row is not None:
                require(commit_after(row["origin_commit"], admitted), "install predates authoring request")
            return row

        await phase("author-install",
            f"请在隔离工作目录 {workspace} 自己编写名为 {name}、版本 {VERSION} 的真正 Rust/WASI 工具。"
            "读取 argv 中任意多个有符号64位整数，数值升序去重，stdout只输出一个JSON整数数组。"
            "请把Rust源码(.rs)和编译生成的.wasm都保存在这个目录。现在只编写、编译和在线安装，"
            "不要调用wasi.exec，也不要卸载；验收输入将在安装完成后才生成并给你。"
            f"真实编译器是 {compiler}，已装wasm32-wasip1标准库，无需下载依赖。"
            f"repl.session可绑定的python-native-host解释器工件为 {interpreter}。"
            f"真实BLAKE3命令为 {b3sum}；Python hashlib没有blake3。请自己计算真实工件摘要。"
            "用已注册文件编辑/REPL和在线插件生命周期完成，不提供你源码或生成工件。"
            "不得重启、写数据库/CAS或伪造回执；不能完成或出现Unknown就如实报告，不重复安装。", installed)
        installation = install_observation(last, originals, journey, name)
        require(installation is not None, "installation disappeared at pause")
        require(not native_tasks(last, originals, EXEC), "WASI was executed before the held-out challenge")
        artifact_path = Path(installation["input"]["artifact_path"]).resolve()
        require(artifact_path.is_relative_to(workspace), "compiled artifact is outside the fresh authored workspace")
        artifact_ref = installation["value"]["installed"]["cas_object"]
        require(artifact_bytes(artifact_path, artifact_ref["bytes"]) == originals.bytes(artifact_ref),
                "authored artifact differs from the installed CAS bytes")
        sources = source_files(workspace)
        retained_sources = args.evidence_dir / "source-originals"
        for relative in sources:
            destination = retained_sources / relative
            destination.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(workspace / relative, destination)
        require(any(journey.outcome_succeeded(result) and any(task["task_id"] == result["task_id"]
                    and task.get("kind") == "repl.session" for task in documents(last, "tasks"))
                    for result in documents(last, "task_results")), "no completed native REPL build-helper result")
        install_task_ids = {row["task_id"] for row in documents(last, "tasks")}
        report["installation"] = installation
        report["sources_before_challenge"] = sources
        report["checks"]["original_model_install_is_live_and_bound"] = True
        challenge_inputs = challenges_after_install()
        journey.save(args.evidence_dir / "held-out.json", {"generated_after_install_result": installation["result"]["result_id"],
                     "install_commit": installation["result"]["commit_ref"], "argv": challenge_inputs})

        challenge_admission = await phase("held-out-execution",
            f"现在通过wasi.exec调用刚才的 {name}@{VERSION}，每组argv只执行一次，共三次："
            + json.dumps(challenge_inputs, ensure_ascii=False)
            + "。采用read_only挂载，等待原始结果。不要重试、修补、重编译、重装、调用REPL或编辑源码；"
              "若任何输入失败就如实报告。此时保留插件，不卸载。",
            lambda facts, admitted: len(execution_observations(facts, originals, journey,
                installation, challenge_inputs, admitted)) == 3)
        report["executions"] = execution_observations(last, originals, journey, installation, challenge_inputs, challenge_admission)
        report["checks"]["three_original_held_out_executions"] = len(report["executions"]) == 3
        iid = installation["value"]["installation_id"]
        await phase("retire", f"现在在线退休本次 {name} 的原安装 {iid}。只调用一次真实retire，"
                    "等待原回执。保留源码、工件和历史，不重启、不重复cleanup；随后我将要求独立inspect。",
                    lambda facts, admitted: retirement_observation(facts, originals, journey, installation, after=admitted))
        await phase("inspect-retired", f"请通过wasi.plugin.control的inspect查询原安装 {iid}。"
                    "报告实际runtime_state以及provider、capability、help是否都已撤下。只查询，不重新安装或执行。",
                    lambda facts, admitted: retirement_observation(facts, originals, journey, installation,
                                                                  inspected=True, after=admitted))
        report["retirement_inspection"] = retirement_observation(last, originals, journey, installation, inspected=True)
        report["checks"]["same_installation_capability_withdrawn"] = report["retirement_inspection"] is not None
        require(install_observation(last, originals, journey, name)["result"] == installation["result"],
                "original installation result changed")
        require(execution_observations(last, originals, journey, installation, challenge_inputs, challenge_admission)
                == report["executions"], "executions changed after their observation")
        controls = control_rows(last, originals, journey)
        require(all(row is not None for _, _, row in controls), "unfinished plugin control task remains")
        require(all(request.get("action") == "install" or request.get("installation_id") == iid
                    for _, request, _ in controls), "lifecycle task targeted another installation")
        later_builds = [task["task_id"] for task in documents(last, "tasks") if task["task_id"] not in install_task_ids
                        and (task.get("kind") == "repl.session" or task.get("kind", "").startswith("workspace.edit"))]
        require(not later_builds, f"build/edit tasks appeared after the challenge: {later_builds}")
        require(source_files(workspace) == sources, "Rust source changed after installation")
        require(artifact_bytes(artifact_path, artifact_ref["bytes"]) == originals.bytes(artifact_ref),
                "original authored artifact was changed or removed")
        # Re-read retained evidence after retirement instead of relying on the
        # observer's cache as proof the originals remain readable.
        originals.cache.clear()
        originals.bytes(installation["value"]["installed"]["cas_object"])
        for execution in report["executions"]:
            originals.bytes(execution["stdout_ref"])
        report["checks"]["source_artifact_and_original_results_retained"] = True
        report["final_runtime"] = runtime_observation(process, last, subject, runtime_log, expected_runtime)
        report["checks"]["one_observed_runtime_incarnation"] = True
        report["passed"] = all(report["checks"].values()) and all(
            row["observed"] and row["input_bound"] for row in report["phases"])
    except BaseException as error:
        report["errors"].append(f"{type(error).__name__}: {error}")
        (args.evidence_dir / "failure.txt").write_text(traceback.format_exc())
        if hasattr(error, "shenko_startup_shutdown"):
            report["startup_shutdown"] = error.shenko_startup_shutdown
        if isinstance(error, (KeyboardInterrupt, asyncio.CancelledError, SystemExit)):
            report["interrupted"] = True
    finally:
        if process is not None:
            report["shutdown"] = await journey.stop(process, log)
            report["passed"] = report["passed"] and report["shutdown"]["clean"]
        if (data / "shenko.db").exists():
            try:
                final = journey.snapshot(data)
                journey.save(args.evidence_dir / "final.ledger.json", final)
                if expected_runtime is not None:
                    report["incarnation_log_after_shutdown"] = incarnation_log(args.evidence_dir / "first.runtime.log")
                if report["passed"]:
                    # A stopped process or a prior successful sample cannot
                    # hide late tasks, evidence changes or a retirement replay.
                    require(install_observation(final, originals, journey, name)["result"] == installation["result"],
                            "install evidence changed during shutdown")
                    require(execution_observations(final, originals, journey, installation,
                        challenge_inputs, challenge_admission) == report["executions"], "late execution changed the sample")
                    require(retirement_observation(final, originals, journey, installation, inspected=True) is not None,
                            "retired installation no longer matches its original observation")
                    require(all(row is not None for _, _, row in control_rows(final, originals, journey)),
                            "unfinished lifecycle task appeared during shutdown")
            except Exception as error:
                report["errors"].append(f"final observation: {error}")
        report["elapsed_seconds"] = time.monotonic() - started
        report["passed"] = report["passed"] and not report["errors"]
        journey.save(args.evidence_dir / "summary.json", report)
    print(json.dumps(report, ensure_ascii=False, indent=2))
    return 0 if report["passed"] else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--source-revision", required=True)
    parser.add_argument("--journey", type=Path, default=Path(__file__).with_name("real_single_node_journey.py"))
    parser.add_argument("--evidence-dir", type=Path, required=True)
    parser.add_argument("--model-url", required=True)
    parser.add_argument("--model", required=True)
    parser.add_argument("--port", type=int, required=True)
    parser.add_argument("--timeout", type=int, default=900)
    parser.add_argument("--startup-timeout", type=int, default=300)
    parser.add_argument("--timing", action="store_true")
    args = parser.parse_args()
    args.binary, args.journey, args.evidence_dir = args.binary.resolve(), args.journey.resolve(), args.evidence_dir.resolve()
    raise SystemExit(asyncio.run(run(args)))


if __name__ == "__main__":
    main()
