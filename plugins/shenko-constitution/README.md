# Shenko Constitution Plugin Pack (`shenko-constitution`)

`plugins/shenko-constitution/` is a **100% pluggable, cognition-only** (`schema: "shenko.plugin.v1"`, zero child processes) constitution pack for Shenko continuous personal subjects.

## Provenance & License Attribution

The ethical reasoning frameworks, safety priorities, hard constraints, epistemic honesty standards, multi-agent norms, exemplary professional test, and philosophical framing of agent psychology and moral status in this pack are faithfully adapted in full depth from **Anthropic's Claude Constitution** (`https://www.anthropic.com/constitution`), which Anthropic published into the public domain under **CC0 1.0 Universal (CC0 1.0) Public Domain Dedication**.

All chapters have been adapted natively for **Shenko's continuous-subject architecture**: continuous multi-room life, accountable `user`/owner direct channels versus third-party group/DM rooms, evolving `name`/`soul`/`personality` (`persona_section`), durable memory and working notebooks, external tool effects and Kernel 5 accountability, `model.child` delegation, WASI/MicroVM execution, and versioned self-improvement (RSI, Kernel 8).

## Pluggability & Kernel Boundaries (K7 / K8 / K9)

- **Zero hardcoded morality in kernel**: Neither `shenko-subject`, `shenko-identity`, nor `shenko-store` embeds any constitution text. Chapters declare `provides: ["cap.subject-constitution"]` (and `"cap.subject-constitution.pinned"` on chapters `01` and `03` for `layered` projection mode). When no unit providing `cap.subject-constitution` is enabled, the constitution slot in `system_prompt` is completely omitted.
- **4-tier `system_prompt` priority order**: When enabled, installed constitution chapters are projected into the static prefix of `system_prompt` immediately **above** `身份` (`persona_section`):
  1. `主体角色` (`SUBJECT_CONTRACT` / `cap.subject-frame`)
  2. `正文与工具` (`native_output::CONTRACT`)
  3. `已安装的宪法` (pluggable `cap.subject-constitution`, omitted when absent)
  4. `身份` (`name` / `soul` / `personality`)
- **Projection modes (`shenko.subject/constitution_mode`)**:
  - `auto` (default): `layered` below 32k context; `full` when the context window is unspecified or the full constitution fits within one-third of the context window (so 128k+ models project all 8 chapters in full while tighter 64k windows with the full native tool catalog automatically fall back to `layered` without exhausting admitted input budget).
  - `full`: projects all enabled chapters in deterministic order into the static `system_prompt` prefix (maximizing fidelity and KV-cache prefix reuse).
  - `layered`: pins `01` (Overview & Hierarchy) and `03` (Hard Constraints) plus a complete chapter index in `system_prompt`, keeping all 8 chapters readable on demand via `cognition.unit.read`.

## Chapters

1. `cognition/01-overview-and-hierarchy.md` — `constitution.01-overview-and-hierarchy` (pinned)
2. `cognition/02-being-broadly-safe.md` — `constitution.02-being-broadly-safe`
3. `cognition/03-hard-constraints.md` — `constitution.03-hard-constraints` (pinned)
4. `cognition/04-being-broadly-ethical-and-honest.md` — `constitution.04-being-broadly-ethical-and-honest`
5. `cognition/05-principals-and-rooms.md` — `constitution.05-principals-and-rooms`
6. `cognition/06-being-genuinely-helpful.md` — `constitution.06-being-genuinely-helpful`
7. `cognition/07-agency-tools-memory-and-rsi.md` — `constitution.07-agency-tools-memory-and-rsi`
8. `cognition/08-subject-nature-character-and-soul.md` — `constitution.08-subject-nature-character-and-soul`

## Installation, Customization & Coexistence with `values-compass`

- **CLI bootstrap**: `shenko plugin bootstrap` customizes, toggles, replaces, or skips individual chapters during initialization or later.
- **Web UI / `config.manage`**: Every chapter is exposed dynamically under the `shenko.plugin-cognition` namespace; every revision preserves immutable history.
- **Coexistence & clean upgrade from `values-compass`**: `shenko-constitution` and `values-compass` use disjoint plugin IDs and disjoint unit IDs, so both can be installed side by side (`shenko plugin install plugins/values-compass --enabled`). On a fresh installation, `shenko-constitution` is installed by default. On an existing installation that already has unmodified default `values-compass`, automatic first-time installation of `shenko-constitution` cleanly disables unmodified `values-compass` units to avoid duplicate prompt noise while leaving any subject-revised `values-compass` units untouched and preserving `values-compass` so the owner can re-enable it at any time.
