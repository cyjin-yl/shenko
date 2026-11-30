# Native A/B rebuild and rollback journey

`scripts/root_ab_rebuild_harness.py` drives one fresh private installation through
two independent Cargo candidate builds from the same source tree, installation of
A, live A → B handoff, B cold relaunch and public B → A rollback. It does not
operate an existing daily installation. The evidence root must be new and outside
the measured source checkout.

## What AB-10 observes

AB-01 through AB-09 keep their original A → B meaning. Their generation binding
is sealed before rollback and is never rewritten to pretend historical B
observations described A.

AB-10 then starts the retained B executable against that same private installation
and uses the public `identity` CLI to commit a unique soul revision on B. A stale
`update rollback` must report `SELECTOR_REVISION_CONFLICT` without changing the
selector, paused head, activation records or quiesce records. Only after that
refusal is observed does the driver submit the rollback with the current revision.

The acknowledgement is only an old-process retirement acknowledgement. Success
also requires B's process to exit, a new rollback activation bound to the original
B activation, the original A executable bytes to run from a new state incarnation,
and consistent A selector, route, launch, manifest and launcher pointer. The
new state reference must bind the current B source and the retained A program;
the original retired A slot must remain unchanged. B must be fenced in handoff mode. A is
paused for a stable final observation, and the public identity read must return
the exact revision committed on B. The public retained-object audit must be
complete. These checks use the real CLI, runtime and Store; the driver never
inserts a Store row or replays an earlier operation.

The final receipt binds the separately retained AB-10 recovery observation as
`ab.rollback`. A new successful receipt requires this observation to pass.
Older receipts remain readable with their original scope. The final receipt is
written after the rollback stage and cleanup; the historical `ab.binding` file
remains unchanged.

Cleanup uses Linux pidfds and checks both the fresh data directory in argv and
this run's A/B executable paths. The new rollback artifact path joins that
allowlist only after its selected record, state reference, route, manifest and
original A byte identity agree. This binding also runs during final cleanup if
a later readiness check failed. It does not signal a process merely because its
PID, command name or executable hash matches an unbound path.

## Finite build budgets

The harness's `--build-timeout` limits the prepare CLI wait. The running product
has a separate Cargo budget. A longer outer wait cannot extend an older
bootstrap's fixed 30-minute build deadline.

Use a bootstrap that includes configurable `CargoBuildProvider::from_env()`
and explicitly forward the selected build variables. For example, after choosing
paths and resource admission for this run:

```sh
export SHENKO_BUILD_TIMEOUT_MS=4800000
export SHENKO_BUILD_PROBE_TIMEOUT_MS=120000
export SHENKO_BUILD_JOBS=2
export SHENKO_BUILD_TARGET_DIR=/absolute/fresh-build-parent

python3 -IB scripts/root_ab_rebuild_harness.py \
  --binary /absolute/current-bootstrap/shenko \
  --source-dir /absolute/clean-source-worktree \
  --root /absolute/new-evidence-root \
  --profile debug --require-clean-source \
  --deadline 12000 --build-timeout 5100 \
  --cargo-args=--offline \
  --env SHENKO_BUILD_TIMEOUT_MS \
  --env SHENKO_BUILD_PROBE_TIMEOUT_MS \
  --env SHENKO_BUILD_JOBS \
  --env SHENKO_BUILD_TARGET_DIR
```

These are finite example budgets, not a recommendation to start a competing
build. Reuse the project's admitted compiler/cache environment and forward any
required compiler variables with `--env`. Each product build still creates an
exclusive child output directory; sharing the parent does not make the A/B
candidate builds the same build. The receipt records the CLI budget and forwarded
product build settings, while each original BuildOutcome records the effective
limits and their provenance.

## Failure originals and validation

CLI stdout and stderr remain complete files. The compact failure summary retains
both the initial error and final diagnostic, so a long warning/backtrace cannot
hide an initial Cargo deadline failure. A build that stopped before producing an
artifact is reported as incomplete source evidence. It is not automatically
reported as a dirty checkout.

The bounded Python checks can run without Cargo:

```sh
python3 -IB scripts/root_ab_rebuild_harness_test.py
```

They check failure diagnostics and receipt admission only. They do not establish
a successful native rollback. A native pass requires an actual completed
AB-01–AB-10 receipt from the command above. The journey still makes no claim about
model reasoning, a real IM channel, arbitrary filesystem hostility, power-loss,
multi-node quorum or complete S2/SPEC acceptance.
