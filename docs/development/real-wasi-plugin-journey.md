# Real model WASI plugin journey

`scripts/real_wasi_plugin_journey.py` observes a local model author Rust in an
empty workspace, compile through the installed native `rustc` helper for
`wasm32-wasip1`, install its WASI module into the running Shenko process, execute
three independent inputs generated **after** installation, retire the original
installation, and inspect its actual withdrawn provider/capability/help.

This is native-assisted compilation and a bounded real-model observation. It
does not establish an all-WASM compiler, the complete V1-05 contract, or general
correctness for every i64 input. The retained Rust sources, model requests,
REPL inputs/results and compiler identities allow independent authorship/build
review; the harness does not supply a program, module or successful receipt.

## Run

Run in the project devcontainer with an available local model, the intended
Shenko binary, `websockets`, `/usr/bin/python3`, `b3sum`, and a real Rust toolchain
whose `wasm32-wasip1` standard library is already installed. Reserve the model,
port and output path with the integration owner. The evidence directory must
not exist. For example, after setting these values to the actual environment:

```sh
python3 scripts/real_wasi_plugin_journey.py \
  --binary "$SHENKO_JOURNEY_BINARY" \
  --source-revision "$SHENKO_JOURNEY_REVISION" \
  --evidence-dir "$SHENKO_JOURNEY_EVIDENCE" \
  --model-url "$SHENKO_JOURNEY_MODEL_URL" \
  --model "$SHENKO_JOURNEY_MODEL" \
  --port "$SHENKO_JOURNEY_PORT" \
  --startup-timeout 300 --timeout 900
```

The harness imports the adjacent canonical `real_single_node_journey.py` by
default; `--journey` can name the exact retained version. Its runtime ownership,
shutdown, read-only Store snapshot, public pause/resume and submitted-input
binding functions are reused. Plugin-root tables join the canonical snapshot's
same SQLite transaction. No runtime implementation is duplicated.

An initialization process prepares the managed home at a durable pause with
zero model requests, closes, and allows the normal CLI to configure the empty
workspace. The **measured author/install/use/retire interval** then uses one
runtime without a restart. Bootstrap setup is explicitly outside that interval.

## What must be observed

Native input is decoded from its original CAS object. `native_input` is the
Store's encoding marker: `subject_decision` selects the matching original
intent and checks kind/version, while `object` reads the independent input.
CAS objects are size checked and rehashed with the recorded real `b3sum`.

The original install must publish the expected provider, capability and help
for exactly one installation, version and artifact. Each held-out execution
must have one original task/operation/attempt/E1/T2, use that same digest and
version, and match the argument list in its frozen WASI input. The complete
stdout CAS bytes must agree with the non-truncated preview and the independently
calculated sorted unique integer array. Failed, additional, retried, unresolved
or mismatched calls cannot be hidden by selecting a later successful sample.

Retirement must target the captured installation ID. A subsequent, separately
submitted native inspect must observe that exact root as retired, with
`live=false` and empty provider/capability/help arrays in the same runtime.
The durable retired root and original artifact/stdout remain readable. Source
changes, new REPL/build-edit tasks or extra WASI calls after installation fail
the observation.

An alive OS PID alone is insufficient: Shenko can reconstruct a Tokio runtime
inside that process. The harness checks stable Linux PID start ticks, branch,
controller epoch and software generation, and retains the actual lifecycle
log. It requires exactly one `runtime_lifecycle` initialization observation
(`quota strategies installed`) and no `reconstructing runtime from durable
authority and branch facts` event. Missing or changed logging makes this check
unverified and fails the journey; identical software generation is not treated
as incarnation proof.

Every phase saves its input, WebSocket observations, Store snapshot and clean
pause facts. The manifest records binary, driver, canonical journey, interpreter,
compiler and `b3sum` hashes. Preserve earlier baseline drivers and evidence:
using this corrected observer changes its hash and is not an identical-driver
A/B comparison. Errors and timeouts return a nonzero exit code; shutdown must
also close cleanly before `summary.json` can report `passed=true`.
