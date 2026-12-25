# Changelog

All notable changes to Shenko（深刻）are documented in this file.

This changelog distinguishes **implemented & wired code**, **CI / local protocol checks**, and **real-environment acceptance (`verified_real`)** strictly in accordance with [docs/governance/COMPLETION.md](docs/governance/COMPLETION.md) and [docs/specs/verification.md](docs/specs/verification.md). Source presence, unit tests, and release packaging smoke do **not** constitute S1–S5 completion or live behavioral acceptance.

## [0.1.0] - Unreleased

Initial S2 developer-milestone release engineering baseline (workspace version `0.1.0`, Rust 2024 edition, `cordis-rs` plugin backbone).

### Added (Implemented & Wired in `main`)

#### Kernel, Runtime Assembly & Lifecycle
- Single Rust 2024 workspace (34 members) sharing runtime assembly in `bin/shenko/src/lib.rs` across CLI and Android shell (`mobile/rust-shell`), powered by `cordis-core` (`rev 9a8a49fa459991ee29da73fb42ea9324cee9b680`, MIT).
- Unified single-lifecycle plugin runtime (`shenko-kernel`), live capability catalog and hook graph introspection (`shenko capabilities`), deterministic bootstrap and recovery (`shenko check`, `shenko version`), revision-CAS identity management (`shenko identity`), and unified node/unit replication registry (`shenko-node`, `shenko node`, `shenko sync`).

#### Durable State, Memory & Context Management
- SQLite WAL + FTS5 + `preupdate_hook` store (`shenko-store`), BLAKE3 content-addressed storage (CAS) with streaming verification and atomic object publication, scoped `inbox_events` read witnesses, retention audit (`shenko check --retained-objects`), durable effect ledger with explicit `Unknown` outcome preservation, and schema-16 cognitive recovery archives (retaining reader support for historical schemas `2`–`7` and `10`–`16`, including obligation terminal settlement, schema-14 root facts, schema-15 direct completion, and schema-16 control predecessors whose frozen object inventory is paged and shared between captures instead of repeated in every root).
- Git-backed host-mounted memory worker (`shenko-memory`) and machine-admissible evidence/coverage analyzer (`shenko-evidence`).
- Pluggable context policy framework (`shenko-context-policy`) with independent `shenko-compact-budget`, `shenko-compact-snap`, and `shenko-compact-rollover` plugins.
- A step commit reads only its own rows, so its cost no longer grows with the subject's history (row codec 9). A sealed plan names its pictures as stored objects instead of writing them out as numbers (plan schema 19, or 20 with an output cap). Older sealed plans stay readable; programs built before this change refuse the new forms.
- Node storage schema 12 stores closure markers in the order objects arrive. A start upgrades an older node before it reads it; programs built before schema 12 refuse the upgraded database.
- Settled stream fragments are stored packed, and the commit log names each writer once.

#### Continuous Subject Loop, Broker & Cognition
- Serial continuous main thought loop (`shenko-subject`) with bounded semantic wait (<=600s), child delegation and bidirectional discussion, durable request sealing, and recovery.
- Unified inference broker (`shenko-broker`) supporting local OpenAI-compatible endpoints (`SHENKO_USE_LOCAL_MODEL=1`) and Anthropic (`ANTHROPIC_API_KEY`), pi-ai inspired provider compatibility normalization, decoupled KV telemetry probing, and reasoning-only answer preservation.
- Pre-seal quota routing and negotiated reasoning-effort binding (`shenko-quota`, `SHENKO_QUOTA_POLICY`, fail-closed on unreadable policy files).
- Cognition and awareness core (`shenko-awareness-core`) with versioned units, live installation perception trials, and evidence-based forgetting.
- The subject and its children call tools natively. The subject can use the sandboxed `bash` and a plugin's read-only tools itself, can choose a bounded rest, and reads why a platform or tool refused an action.
- The subject receives videos and pictures from tools and hears sound. Plugins can act as senses and bring their own awareness.

#### Execution, Coding Seats, WASM Home & A/B Self-Update
- Wasmtime 45 WASM/WASI home (`shenko-wasm`), managed mounts, `shenko tool install/list/exec`, REPL kernel framework (`shenko-repl`), and separately buildable pinned `ssh-wasi` guest (`crates/shenko-wasm/ports/ssh-wasi/build.py` with `wasi-sdk-34.0`).
- Shell for model children (`bash` version 1): one bash command line in a WASM sandbox over the managed workspace, with the child's granted tools as recorded shell commands. The module is built from pinned sources (`crates/shenko-wasm/ports/bash-wasi`) and ships in the release archive, not in Git.
- Native in-process SSH transport via source-pinned `russh 0.65.0` (`[patch.crates-io]` -> [third-party/russh-duplex/SHENKO-PATCH.md](third-party/russh-duplex/SHENKO-PATCH.md)) and writable local/SSH tmux coding seat attachment with v2 writer lease fencing (`shenko-exec-ssh`).
- Host execution and X11 Computer Use backend (`shenko-exec-host`).
- A/B software generation slots and append-only root rollback (`shenko-update`, `shenko update status/prepare/activate/rollback/recover/smoke/root-rollback`) with exclusive `.shenko-builds/<build_id>` output trees and configurable bounded `BuildLimits`.

#### WebUI, Dynamic Documents & Playground
- Self-contained HTTP/WebSocket WebUI (`shenko-ui`, `shenko-document`) embedded directly into the `shenko` binary via `include_str!` (no Node.js runtime required at runtime), serving `/`, `/ws`, `/api/self`, `/api/tasks`, `/api/memory`, `/api/config`, `/api/context`, `/assets/build-manifest.json`, and persistent `/playground`.
- Inspect shows every round's tool calls while they are written, and the conversation view shows the whole exchange with a child. Sending, editing and receipts of owner messages were rewritten. The line that ends a turn never shows in the stream. A plugin can bring its own page.
- Frontend assets pinned to Proto-UI commit `1d91810f` (`crates/shenko-ui/src/static/build-manifest.json`): 7 Shenko-owned 0.4 Prototypes (`web/prototypes/`) compiled to React by the Proto-UI compiler, and 11 adopted upstream shadcn families running through `adapter-react`, per [Decision 0010](docs/decisions/0010-proto-ui-adapter-and-compiler-source-compatibility-2026-11-25.md) and its later amendment.
- Subject card with read-only instance name and in-conversation renaming ([Decision 0012](docs/decisions/0012-subject-card-rename-in-conversation-2026-11-29.md)), Inspector with Resizable/Tree layout, shared `MessageScroller` follow-tail reading anchors, and Encounter subject identity & LAN discovery (`shenko-encounter`).

#### Channels, Media & Optional Ecosystem Adapters
- Tool plugin packages (`shenko plugin install/enable/disable/rollback/remove/list/status`): a versioned directory or `.tar.gz` whose own MCP process adds named, versioned tools for model children; adopted by a running `shenko start` without a restart. Plugin processes are ordinary host processes that the egress policy does not confine.
- Plugin packages kept in this repository, installed separately from the binary: `web-search` 1.1.0, `browser-camoucat` 1.0.1, `eyes-and-ears` 1.2.0 and `ssh-hosts` 1.1.0.
- NapCat OneBot v11 WebSocket ingress/spool/outbound adapter (`shenko-channel-napcat`) with optional `napcat-cli` secondary event feed (`--napcat-cli-url`).
- Channel adapter implementations (`shenko-channel-adapters`) for QQ Official (`qq_official`), WeChat iLink (`ilink`), and Feishu/Lark (`feishu`) via `--channels-config`, plus media session/recording endpoints (`shenko-media`) and Android shell/APK installer groundwork (`shenko-mobile`, `mobile/rust-shell`).
- QQ Official: quoting a message, sending an image, reading mentions, forwarded messages and quoted images. Quoting and images are the subject's own choice.
- Optional independent ecosystem adapters (`shenko-compat`, `shenko-compat-mcp`, `shenko-compat-skill`, optional `--features compat-poppy`), DSH MCP tool bridge (`adapters/dsh`), and optional Obelisk external history archive queries (`shenko history obelisk`).

#### Release Engineering & Build Provenance
- Added [.github/workflows/release.yml](.github/workflows/release.yml) triggered on `v*` tags and `workflow_dispatch`: builds locked `default` (`compat-mcp,compat-skill`) and `compat-poppy` (`compat-mcp,compat-skill,compat-poppy`) release binaries inside the pinned `rust:1.98.1-bookworm` container, packages deterministic tarballs with AGPL-3.0 and third-party license notices, runs post-extraction `shenko version` and fresh-data-dir `shenko check` smoke checks, and publishes `SHA256SUMS` plus per-archive JSON provenance manifests.
- Aligned workspace `Cargo.toml` `rust-version = "1.98.1"` with [rust-toolchain.toml](rust-toolchain.toml) and CI (`rust:1.98.1-bookworm`), and documented prebuilt-binary vs pinned-source distribution boundaries in [README.md](README.md).

### Verification Status (Honest Accounting)

- **CI & Automated Gates**: All six required PR gates in [.github/workflows/ci.yml](.github/workflows/ci.yml) (`rust`, `clippy-ratchet`, `docs`, `docs-migration`, `kernel-boundary`, `web`) and the Nightly `nightly-rust-long` suite (full `--all-features`, obligation partition proof, native SSH memory helper proofs) verify buildability, locked dependency closure, documentation conservation, and independent bit-exact WebUI rebuilds.
- **Requirement & Acceptance Ledger (`origin/main`)**: Out of 165 requirements (`R001`–`R165`) and 236 named acceptance cases in [docs/state/coverage.json](docs/state/coverage.json) and [docs/requirements/acceptance-cases.json](docs/requirements/acceptance-cases.json):
  - `0 / 165` requirements are marked `satisfied` under the full S1–S5 completion contract.
  - `3 / 236` acceptance cases carry component-scoped `verified_real` status (`RT17`, `RT19`, `AW15`); `233 / 236` remain `unverified`, including all 15 S2 first-release end-to-end cases (`V1-01`–`V1-15`).
- **Evidence Directory**: Candidate-bound historical and component receipts are indexed in [docs/evidence/README.md](docs/evidence/README.md).

### Known Limitations & Deferred Scope

- **S2 Live End-to-End Acceptance Pending**: Live real-environment evidence for `V1-01`–`V1-15` (real `swift-qwen3.8-27b-nvfp4` self-plugin loop, live NapCat/QQ round-trip with attachments and fault injection, real Claude Code / OMP TUI coding seat sessions, and full A/B candidate rebuild + activation + rollback + retained-facts proof) is tracked separately and must not be inferred from unit tests or release smoke checks.
- **Nightly `nightly-compiler-full` & Proto-UI Adapter Boundary**: [.github/workflows/nightly.yml](.github/workflows/nightly.yml) intentionally runs the complete, unmodified upstream Proto-UI `packages/compiler` Vitest suite at pin `206da75b` without skipping failures; at the previous pin `710a90df` it failed on upstream compiler debt (e.g., `PUI1003`, `PUI1008`, `PUI1020`, `PUI5001`, tracked under `shenko#335`); its result on the new 0.4 compiler at `206da75b` has not been observed yet. Per [Decision 0010](docs/decisions/0010-proto-ui-adapter-and-compiler-source-compatibility-2026-11-25.md), Shenko runs its 11 adopted upstream shadcn families via `adapter-react` and compiles its own 7 Prototypes; Shenko's `web` CI gate independently verifies the committed UI bundle.
- **IM Channels**: No real-platform IM round-trip has been verified yet (`local_protocol` tests are not `verified_real`). Known local defects and external account prerequisites for QQ Official, WeChat iLink, and Feishu/Lark are catalogued in [docs/development/s2-im-api-blockers.md](docs/development/s2-im-api-blockers.md).
- **Distribution & Toolchain Constraints**:
  - `shenko` is **not** published to `crates.io` (`cargo install shenko` is not supported) because `Cargo.toml` uses a pinned Git dependency (`cordis-core` `rev 9a8a49fa`) and `[patch.crates-io]` for source-pinned `russh 0.65.0` (`third-party/russh-duplex`). Prebuilt releases target `x86_64-unknown-linux-gnu`; other platforms require building from pinned Git source with Rust `1.98.1`.
  - Although `wasmtime 45.0.3` / `wiggle 45.0.3` in `Cargo.lock` declare a crate-level `rust-version` floor of `1.93.0`, Rust `1.93`–`1.97` are not tested in CI; Rust `1.98.1` (`rust-toolchain.toml`) is the sole verified build toolchain.
  - Named WASI guest tools (such as `ssh-wasi`) are not bundled inside the host CLI binary; build and install them explicitly via `crates/shenko-wasm/ports/ssh-wasi/build.py` and `shenko tool install`.
- **S3–S5 Deferred / In-Progress Scope**: Live S3 multi-platform IM (`qq_official`, `ilink`, `feishu`), full Node/Bun WASM guest targets (see [docs/evidence/node-wasix-source-hosted-43945415290/README.md](docs/evidence/node-wasix-source-hosted-43945415290/README.md)), full cross-platform Computer Use (Windows/macOS/root Android hardware `/dev/uinput`), live voice/call media pipelines, physical multi-node election & partition merge, and S5 7/30-day unattended wall-clock runs.
