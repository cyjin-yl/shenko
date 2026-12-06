# Evidence Matrix (claims vs latest evidence)

This is a navigation index over `docs/evidence/`. It makes no new pass claim.
Each row pins one claim to its latest evidence dir/file + checkout/tree where available.
For full scope/limits, read the linked evidence README itself.

| Claim / slice | Latest evidence | Result |
|---|---|---|
| LAN encounter receive (same-machine real processes) | `encounter-lan-receive-20261202/README.md` @ `4229f5cb`, CI run `46801308096` | 2 consecutive runs pass, reopen no-dup; real model behavior NOT observed |
| Shared follow-tail -> Proto-UI handoff | `proto-follow-tail-20261122.md`, `proto-follow-tail-continuation-20261122.md`, `proto-follow-tail-reading-20261123.md` | desktop + 390px journeys pass, backend/model/physical input NOT claimed |
| DSH bridge + native calculator plugin | `dsh-bridge-2026-11-20.md`, `dsh-native-2026-11-21.md` | MCP stdio 96, 8 JS + 1 native journey; model choice / crash recovery NOT verified |
| Retention / preparation / export | `retention-preparation-export-20261116/README.md` | byte-integrated recheck, <=9 windows x3, zero new behavior; full GC / full install NOT done |
| CI e2e (representative) | `ci-3e62c0e5-20261116/README.md` (`1c01c95a`/`1ccf8f0b`, 1094 pass), `ci-262f980e-20261116/README.md`, `ci-7905e841-20261116/README.md` | Rust pass, Clippy 7 misclassified archived, E1 artifacts kept; Unknown/missing-object debt tracked |
| E1 follow-up query gap | `ci-10d4a325-20261116/README.md` (1088 pass/1 fail/11 ignore) | follow-up reads missing column, single-predicate fix pending new CI |
| S2 build receipt | `s2-build-receipt-20261116/README.md` | Cargo metadata/JSON, typed CAS/raw history roots; 5 new + 3 refusal windows pending real Rust run |
| PTY write/flush | `pty-write-review-20261116/README.md` | local FIFO observation, Unknown/NotSent faithful; 5 protocol windows NOT run |
| Node-WASIX | `node-wasix-source-build-20261116/README.md`, `node-wasix-source-hosted-43945415290/README.md`, `node-wasix-hosted-43916483602/README.md` | hosted exit 1 `BigIntConstructor` unimplemented; absolute-symlink fix only, no formal capability pass |
| Canonical / capacity / budget | `canonical-capacity-integration-20261116/README.md`, `../development/canonical-capture-budget.md` | once-eval in-txn, streaming integrity observed; cache/F details bounded, NOT full S2 |
| Obelisk CLI validation | `2026-11-15-obelisk-cli-validation.json`, `2026-11-15-obelisk-validation.json` | synthetic corpus queries pass; NOT Rust adapter / model acceptance; model acceptance `blocked_external` |
| C17 / C19 / cognition | `c17-native-first-journey-20261025.json`, `node-sync-cognition-20261026.json`, `c19-longrun-observation-tooling-20261029.json` | deterministic recovery on same PVE fault domain; longrun tooling has NO longrun result |
| Directory lock integration | `c19-directory-lock-integration-20261116/README.md` (PR #314, alt #313) | 15+2 scenarios local pass; NOT 7/30-day run or physical durability |

Conventions: evidence dirs keep original ZIPs/logs/hashes; `checks_run` empty + `product_tested=false` means source-binding only. Do not infer S1-S5 pass from any single row.
