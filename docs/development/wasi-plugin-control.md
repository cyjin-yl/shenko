# Live WASI plugin control

`wasi.plugin.control:1` is an ordinary installed native task definition. A
subject can delegate it, or a finite model child can call
`delegate:wasi.plugin.control:1`. Startup registers it beside `wasi.exec:2`;
both use the installation's existing Store, Node and Cordis Supervisor.
Provider, capability and help discovery remain in the existing PluginRuntime.

This closes the callable installation entry of the V1-05 mechanism. It does
not generate source, run a compiler, infer correctness from an exit code, or
prove that a real model can develop a useful extension.

## Install a built artifact

The caller first creates source and compiles a real WASI preview1 command
module using the configured workspace/REPL/seat capabilities. Keep the
source, compiler output and artifact identity as evidence. Then call:

```json
{
  "action": "install",
  "name": "my-tool",
  "version": "0.1.0",
  "artifact_path": "/absolute/host/path/my-tool.wasm",
  "expected_digest": "blake3:<64 lowercase hexadecimal characters>",
  "source": {
    "uri": "file:///absolute/host/path/source",
    "release": "0.1.0",
    "provenance": "actual source revision and compiler evidence"
  },
  "description": "What this tool actually does",
  "capabilities": {
    "declared": {
      "filesystem": [{"guest_path": "/home", "write": false}]
    }
  },
  "evidence": []
}
```

`artifact_path` is an absolute **host** path, not the guest's `/home`
path. It must resolve to a regular file of at most 256 MiB. The installer
checks the actual descriptor, reads a bounded length once, and stages those
same verified bytes; devices and FIFOs are refused. `expected_digest` is a required canonical blake3 identity; optional
`expected_sha256` is a 64-digit SHA-256 provenance digest. Optional `license`
is the author's SPDX string. `source` is an object, not a URI string.
`evidence` contains existing `ObjectRef` values and may be omitted.
Unknown fields are refused.

The required `capabilities` value is the existing `PackageDeclaration`
schema. `{"declared":{}}` declares no additional requirements; `{}` means
requirements were not recorded. Requirements do not grant host access.
Declare actual files, environment and host facilities; observed module
imports and later invocation resources still undergo the existing admission.

The installer verifies actual bytes, ABI, imports and both supplied digests,
retains the exact artifact in CAS, installs the Node unit, activates its
locked environment, and records prepare/publish/attach through the existing
plugin-root lifecycle. The entrypoint is `/tools/<name>`.
The response includes `installation_id`, `installed`, `record`,
`providers`, `capabilities`, `help`, `runtime_state` and `live`.
A successful installation is initially `Installed`; it does not assert
successful execution or semantic correctness.

The exact already-owned live identity can be submitted again: it returns the
original installation without another fiber, environment activation or
phase admission. A different artifact/declaration under that live name is
refused until the original installation is explicitly retired.

## Execute and inspect

Use the existing executor, whose invocation resources remain independently
admitted:

```json
{"tool":"my-tool@0.1.0","args":[],"mount_profile":"read_only"}
```

Call that input with `delegate:wasi.exec:2`. The result's original operation,
stdout/stderr objects, exit code and evidence receipt are the execution
evidence. Installation success does not replace those facts.

```json
{"action":"inspect","installation_id":"<returned UUID>"}
```

Inspection reads the durable root and the real current registry.
`runtime_state: "live"` requires the attached generation and exact
provider/capability/help implementation to agree. `runtime_absent` means
the retained installation has not been attached in this runtime;
`runtime_mismatch` exposes an inconsistent or replaced live registration.
Neither is ready. A retired root without live registrations is `retired`.

A process restart currently retains Node/CAS/lifecycle records but does not
automatically reconstruct these live fiber handles. Inspection reports that
gap honestly. A new install request refuses a non-retired original root or
an enabled Node unit without an owned live fiber; it does not silently repeat
a partially completed install. Explicit recovery/reattachment is separate
work.

## Retire

```json
{
  "action":"retire",
  "installation_id":"<returned UUID>",
  "reason":"why this installation is being withdrawn",
  "evidence":[]
}
```

The control task withdraws its owned Cordis fiber through the real cleanup
barrier, disables the exact current Node tool version, and records retirement
while retaining artifact bytes and historical receipts. It rolls the Node
environment back only if that installation's environment is still current;
a later plugin installation's selector is preserved. A changed tool revision
is refused before the old fiber can disable a successor. The unit revision,
artifact, enablement counter and environment selector are frozen in one Node
read snapshot before asynchronous cleanup; optional rollback and disable then
compare those original fences in one Node write transaction. A writer that
wins during cleanup causes a refusal without either Node mutation.

Retirement requires a live fiber owned by this controller. It cannot claim
to clean up a previous process's fiber. Inspection remains available for
retained roots. Once retirement begins, its owner retains the original
operation ID; inspection exposes `retirement_operation_id`, and a fresh task
cannot repeat uncertain cleanup. A repeated request for an already-retired
root observes the original retirement.

## Evidence and recovery

Both mutating actions commit the normal native T1 before touching Node or
Cordis, then record original E1 observations. Cancellation before mutation
is recorded; after it begins the native worker joins the lifecycle operation
instead of dropping a future between import, publication and receipt.

An error after mutation may have begun stays `Unknown`, including a
partially imported unit without a complete live publication. Reconciliation
reads the original operation; it never reruns install/retire or turns an
absent runtime into evidence that no effect happened. Inspect the retained
root, Node unit and original operation before deciding an explicit recovery.

## Verification

The focused regression is:

```sh
cargo test -p shenko --lib plugin_root::tests::native_wasi_plugin_control_installs_executes_and_retires_without_restart -- --exact --nocapture
cargo test -p shenko-wasm install::tests::wasi_plugin_install_verifies_cas_bytes_pins_environment_and_rolls_back -- --exact --nocapture
```

It exercises the startup registration function and actual native child calls,
Store/Node/Cordis publication, same-identity reuse, real WASM execution,
retirement with a later environment, and honest inspection/refusal after a
runtime restart. The existing WASI install test also covers a concurrent unit
replacement, enablement ABA and special/oversized file refusal. Its generated
stdout module deliberately prints a fixed
value. That is deterministic mechanism evidence, not natural-language
self-development or model acceptance.

For the real-model journey, give the model an unseen useful data task and the
actual compiler/workspace capabilities, but no prebuilt module or fixed
answer. Retain its authored source and build evidence, native install
T1/E1 and plugin admissions, discovered help, actual `wasi.exec` output,
task result, and explicit retirement evidence. Compare the same bounded
driver and prompt on the baseline and candidate; preserve failures and
Unknown operations.
