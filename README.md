# Shenko (profound)

[中文](README.zh.md)

Shenko is a minimal framework for a personal agent: one continuously running main thought stream, one persistent WASM home, and a set of installable, replaceable, and self-evolving capabilities. Coding, chat, research, remote control, and computer use are not separate feature partitions; they are capability packs installed by the same subject as needed.

The source uses a Rust 2024 workspace and a cordis-rs plugin backbone. The CLI and Android host share runtime assembly in `bin/shenko/src/lib.rs`; `bin/shenko/src/main.rs` is only the CLI entry point. See the [documentation index](docs/INDEX.md) for feature contracts and the [evidence directory](docs/evidence/README.md) for observed candidates, results, and limitations. Source code existing is not the same as acceptance in operation.

## What the product is

- **One continuous subject**: the single authoritative decision sequence advances along one branch. Children are finite task executors with their own system prompts, models, contexts, and tool budgets; they can continue delegating and discussing in both directions.
- **Installable capabilities**: perception, awareness, Skills, and code share one installation-unit authority, discoverable and readable on demand at exact versions. The core does not make keyword judgments or treat putting every document in context as the only approach.
- **Real facts and effects**: raw sessions, durable tasks, effect ledgers, unknown states, and recoverable migration are part of the product, not disposable artifacts of one generation.
- **Replaceable implementations**: the kernel, recovery system, providers, channels, and device adapters can all be replaced and continue after handoff. The core guarantees mechanisms, not a particular channel or model.
- **Multiple nodes, one self**: each node holds its real capabilities and credentials. A connected domain has one primary; after partition it recursively selects an actually usable alternate node.

## Installation

### Distribution: prebuilt packages versus fixed-source builds

The workspace includes `cordis-core` pinned to Git revision `9a8a49fa459991ee29da73fb42ea9324cee9b680` (MIT) and native SSH dependency `russh 0.65.0` pinned in source through `[patch.crates-io]` (see [SHENKO-PATCH.md](third-party/russh-duplex/SHENKO-PATCH.md), Apache-2.0). Therefore Shenko `0.1.0` is **not distributed through `crates.io`** (`cargo install shenko` is unsupported). Instead:

1. **Prebuilt release packages (GitHub Releases, `x86_64-unknown-linux-gnu`)**: [release.yml](.github/workflows/release.yml) builds on `v*` tags in the pinned `rust:1.98.1-bookworm` container. It produces default-feature packages (`compat-mcp`, `compat-skill`) and an optional `compat-poppy` variant with `SHA256SUMS` and build provenance (`*-provenance.json`). One executable embeds all WebUI static assets; Node.js is not required at runtime. Verify checksums before unpacking:

```bash
sha256sum --check --strict SHA256SUMS
tar -xzf shenko-<version>-x86_64-unknown-linux-gnu.tar.gz
./shenko-<version>-x86_64-unknown-linux-gnu/bin/shenko version
```

2. **Fixed-source builds**: the toolchain is pinned to **Rust `1.98.1`** ([rust-toolchain.toml](rust-toolchain.toml), matching `rust-version = "1.98.1"` in `Cargo.toml` and the `rust:1.98.1-bookworm` CI container), using Rust 2024 edition. `wasmtime 45.0.3` / `wiggle 45.0.3` in `Cargo.lock` declare a `1.93.0` minimum, but `1.93`–`1.97` are not CI-verified; use `1.98.1`.

Native builds also need C/C++ compilers, CMake, pkg-config, OpenSSL development files, and libclang. SQLite preupdate capture uses bindgen. On Debian/Ubuntu, install `cmake clang libclang-dev pkg-config libssl-dev`; for a nonstandard LLVM path, set `LIBCLANG_PATH` to the libclang directory.

```bash
git clone https://github.com/cyjin-yl/shenko
cd shenko
cargo build --release --locked -p shenko
# Optional Poppy adapter:
# cargo build --release --locked -p shenko --features compat-poppy
```

The first source build needs the `cordis-core` Git dependency and crates.io index. Offline prefetch and `--offline --locked` reproduction are documented in [build provenance](docs/development/build-provenance.md). Named WASI tools such as `ssh-wasi` are not bundled in the host binary; build them separately with `crates/shenko-wasm/ports/ssh-wasi/build.py` and install them with `shenko tool install`.

The output is one executable, `target/release/shenko` (or `bin/shenko` in a prebuilt package):

```bash
./target/release/shenko version
./target/release/shenko --data-dir /tmp/shenko-trial check   # Validate data directory, Store, and bootstrap view
./target/release/shenko --data-dir /tmp/shenko-trial start --port 7860
# From another terminal, inspect local status (no model required):
curl -s http://127.0.0.1:7860/api/self
```

The data directory defaults to `shenko/` under the user data directory; override it with `--data-dir` or `SHENKO_DATA_DIR`. The first `shenko start` creates a SQLite WAL database, CAS object directory, and WASM home. `Ctrl+C` (`SIGINT`) shuts down gracefully; reopening the same data directory resumes state.

## Usage

```bash
shenko start --port 7860            # Start the subject, plugins, and Web timeline
shenko identity --history           # Show name, soul, and personality revision history
shenko runtime status <id>          # Query a durable subject-boundary request result
shenko sync status                  # Show local facts, unconfirmed changes, and peer watermarks
shenko tool list                    # Show installed WASM tools and named-target status
```

Model bindings use environment variables, not source code:

| 变量 | 作用 |
| --- | --- |
| `SHENKO_USE_LOCAL_MODEL=1` | Use a local OpenAI-compatible endpoint |
| `SHENKO_LOCAL_MODEL_URL` / `SHENKO_LOCAL_MODEL` | Endpoint and model name |
| `SHENKO_LOCAL_MODEL_MAX_CONTEXT_TOKENS` | Optional ceiling for the matching local endpoint and model, including OpenAI-compatible and vLLM profiles. A smaller advertised limit wins. Profiles keep their own vision capabilities. |
| `ANTHROPIC_API_KEY` | Use the Anthropic provider |
| `NAPCAT_WS_URL` / `NAPCAT_BOT_QQ` | QQ channel connection and account binding |
| `SHENKO_QUOTA_POLICY` | Serialized quota-policy file; unreadable policy fails startup rather than silently running without quotas |
| `SHENKO_DATA_DIR` / `SHENKO_LOG` | Data directory and log level |

Without a configured model, `shenko start` still starts deterministic recovery and the Web UI, explicitly reporting model capacity as blocked rather than pretending inference is available.

The Web UI defaults to `http://127.0.0.1:<port>/` and shows the same subject timeline. `/ws` carries input and output; `/api/tasks`, `/api/memory`, `/api/config`, `/api/self`, and `/api/context` read current facts; `/playground` is the persistent Playground.

## Extending

Plugins provide capabilities; runtime assembly is visible in `bin/shenko/src/lib.rs`. There is one extension path: plugins enter one lifecycle, register what they do in the capability directory, and register when they run in the hook graph. See the [kernel contract](docs/specs/kernel.md) for kernel rules versus replaceable reference plugins and the [kernel convergence plan](docs/development/kernel-convergence.md) for current gaps.

- **Native task handlers**: implement `NativeTaskHandler` (`descriptor` / `execute` / `reconcile`) and register it with `NativeTaskHandlerPlugin`. Examples include WASI execution, Computer Use, the Playground backend, error reads, issue drafts, and self-explanation. Planned: plugins outside the binary, such as one that downloads, verifies and updates a browser engine by itself.
- **Providers**: implement the broker provider contract. Quota observation and admission are separate policies; no model allowlist is hardcoded.
- **Channel plugins**: own inbound classification, source/account namespaces, outbound descriptions, dispatch, and receipts. Target identifiers are opaque strings.
- **Awareness and perception units**: `shenko-awareness-core` parses awareness documents; the `shenko-node` unit library stores versions, dependencies, enablement, and trial results. Plain-text units need no daemon. Documents are the awareness harness, not the capability itself; see [51 cognitive meta-concepts](docs/specs/cognition-units.md#spec-51).
- **WASM tools**: `shenko tool install --file <artifact> --name <n> --version <v> --abi wasi_preview1` installs a real binary; `shenko tool exec --tool <name>` executes it under managed mounts. Planned: a real shell in the WASM space where granted tools are commands, with memory, skills, tools and history as Markdown files ([decision 0015](docs/decisions/0015-unified-wasm-space-2026-12-23.md)). Targets declaring an ABI without a verifiable artifact remain explicitly unresolved.

- **Third-party adapters**: `compat.mcp` and `compat.skill` are independent, optional plugins. Use `shenko compat mcp import <file> --unit-id <id>` to record an explicit MCP endpoint, or `shenko compat skill import <dir> --unit-id <id>` to import Agent Skill materials unchanged; `shenko compat enable <unit-id>` exposes them to the subject. No vendor server, vendor Skill, account flow, or dependency installer is bundled. See [ecosystem adapters](docs/specs/ecosystem-adapters.md).
- **External history research (optional)**: configure an audited standalone Obelisk source CLI and Codex / OMP / Pi sources with `shenko history obelisk configure --file <config.json>`, then enable `history.external.query` with `shenko history obelisk enable`. Full text and citations remain in CAS / cognitive archives; Chinese and long output support paginated retrieval and archived evidence remains readable offline. See [contract and configuration](docs/specs/external-history.md) and [TODO and verification status](docs/development/obelisk-history.md).

Development entry points and collaboration rules are in [AGENTS.md](AGENTS.md) (`CLAUDE.md` links to it) and the [shenko-dev Skill](.agents/skills/shenko-dev/SKILL.md).

Six native CI gates are defined in [ci.yml](.github/workflows/ci.yml). Container Git steps register an exact `safe.directory` for `GITHUB_WORKSPACE` after checkout; configuration written under a temporary `HOME` does not automatically persist to later shells. Clippy and kernel-boundary checks use independent immutable baselines; existing warnings are not a budget for new warnings.

Clippy binds the same compiler before comparison, enumerates default warning lint IDs for the workspace edition, and uses `--force-warn` for those IDs and `clippy::all`, `clippy::unwrap_used`, and `clippy::expect_used`, so source `allow` / `expect` cannot hide diagnostics. Baseline and candidate production and all-targets runs use identical flags and compare counts per package and lint identity; compiler-default denies are not downgraded. Compiler identity, raw lint lists, and shared flags remain with diagnostic artifacts.

The [release workflow](.github/workflows/release.yml) runs on `v*` tags and `workflow_dispatch`. It performs locked builds, post-unpack `version`/`check` smoke tests, checksum verification, and provenance packaging without replacing or weakening the six `ci.yml` gates. The [nightly workflow](.github/workflows/nightly.yml) job `nightly-compiler-full` intentionally runs the complete upstream `packages/compiler` suite against pinned upstream Proto-UI `206da75b` to expose upstream compiler debt (`shenko#335`) without skips or relaxed checks. Under [decision 0010](docs/decisions/0010-proto-ui-adapter-and-compiler-source-compatibility-2026-11-25.md), Shenko's 16 adopted shadcn component families and its two own Prototypes all run through `adapter-react`; the build runs no compiler, and the `web` gate in `ci.yml` independently rebuilds and checks the committed bundle.

## Documentation

Start at [INDEX.md](docs/INDEX.md) and enter the relevant contract and its Why by question. Root SPEC/WHY are no longer source text; link directly to domain documents when citing behavior. Historical originals and user sources are preserved. Migration does not reduce product scope or constitute new runtime acceptance.

| 文档 | 内容 |
| --- | --- |
| [Domain specification index](docs/INDEX.md) | Retired specification entry point, now navigation; current text is split by domain under docs/ |
| [docs/specs/kernel.md](docs/specs/kernel.md) | Kernel contract: nine invariants, their Why, and reference-plugin boundaries. Read first |
| [docs/specs/architecture.md](docs/specs/architecture.md) | Current feature boundaries and layer ownership of facts |
| [docs/INDEX.md](docs/INDEX.md) | Complete documentation inventory, reading order, and archive destinations |
| [docs/specs/](docs/specs) | Kernel contract and 30 domain feature contracts covering behavior, interfaces, Why, errors, and recovery |
| [docs/governance/](docs/governance) | Autonomous decision boundaries, complete delivery contract, licensing, and continuation |
| [docs/requirements/](docs/requirements) | Machine-readable index of 165 R requirements, 63 B groups, 59 sources, and 236 acceptance criteria, each bound to source documents |
| [docs/evidence/](docs/evidence) | Saved real runtime evidence and its boundaries |
| [docs/state/coverage.json](docs/state/coverage.json) | Implementation and evidence status per requirement |
| [docs/history/](docs/history) | Historical sources: original specification snapshots, 46 older drafts, archived task entry points and cards |
| [Why index](docs/INDEX.md) | Retired navigation; maintain Why alongside domain contracts |
| [Migration map](docs/contract-migration.json) | Complete destinations, source hashes, and migration blocks for old chapters |
| [CHANGELOG.md](CHANGELOG.md) | Release changes, implemented capability boundaries, evidence status, and known limitations |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Contribution and collaboration conventions |
| [CONTRIBUTORS.md](CONTRIBUTORS.md) | Contribution sources and attribution |

Historical task entry points (`GOAL.md`, `PROMPT.md`, `HANDOFF.md`), the old progress board, and 22 community task cards moved to `docs/history/` under [§48.5](docs/specs/architecture.md#spec-48-5). Original bytes are preserved; no root compatibility entry points remain.

## License and attribution

The community edition uses AGPL-3.0-or-later (`LICENSE` and [LICENSING.md](docs/governance/LICENSING.md)). Owner `cyjin-yl` retains closed-source and commercial dual-licensing options. Contributor relicensing terms are in [CONTRIBUTOR_LICENSE.md](docs/governance/CONTRIBUTOR_LICENSE.md), source declarations in [DCO.md](docs/governance/DCO.md), and the third-party inventory in [LICENSE-INVENTORY.md](docs/governance/LICENSE-INVENTORY.md).
