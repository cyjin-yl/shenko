# Proto-UI mainline consumer upgrade — 2026-12-02

## Exact source and scope

Shenko moves the reviewed Proto-UI pin from
`710a90df2ea57d9f93d7d09e43ebfb2b7b8e5057` to
`206da75b4772e676dde10ac4f171ce66b628afcf`. That is the upstream main head
after Proto-UI #2179 (2026-12-02), 926 upstream commits later.

What changed upstream between the two pins:

- **The compiler.** [#1915](https://github.com/Proto-UI/Proto-UI/pull/1915)
  retired the compiler that built Shenko's own Prototypes, and a new 0.4
  compiler took its place: 902 files changed in `packages/compiler`. Per
  [decision 0010](../decisions/0010-proto-ui-adapter-and-compiler-source-compatibility-2026-11-25.md),
  Shenko's two Prototypes (`transport-badge`, `message-bubble`) now run
  through `adapter-react`, like every adopted family. Shenko no longer
  bundles or runs any compiler.
- **Package versions.** The three public entries changed from `0.3.0` to
  `0.3.0-rc.1`.
- **Adopted families.** Upstream source changed in 7 of the 16 families: card
  (6 files), context-menu (2), and one file each in collapsible,
  toggle-group, resizable, tabs and dropdown. The other nine are unchanged.
- **Other packages.** Adapter, core, runtime, module and hook packages changed
  in 220 files. `spec` changed in 392 files.
- **Lock.** The upstream `pnpm-lock.yaml` changed, to
  `783eb0b2bf6ce16702aa10158825ae663902e8ff6a6d81ca6938a328cb6ef4e1`.

## What changed in Shenko

- `web/compiler.mjs` is deleted.
- `build.mjs` no longer compiles anything. `--prototypes-only` is replaced by
  `--link-only`, which links the pinned packages so `tsc` can resolve them.
- The manifest now records `realisation.compiled: []` and lists both own
  Prototypes as `adapter`. Its `compiler` field is
  `{ status: "not_used", runtime_imported: false, note }`, and the Config
  panel shows that status.
- `upstream-pin.json` gains `own_prototypes` and states `compiler.status:
  "not_used"` with the reason.
- `scripts/ci/web_assets.py` replaces the compiler byte checks with
  `own_prototypes()`. It checks three things:
  - the manifest's compiler facts match the pin;
  - exactly the pinned own Prototypes are adapter-realised;
  - the build left no `generated/compiler` or `generated/prototypes`.
- The browser observers, `web_browser.py` and the source snapshots no longer
  name `compiler.mjs`.
- `tests/prototypes.test.mjs` now checks that both Prototypes are authored
  source passed to `adapt()`, and that no UI source imports compiled output.

## Observed checks

The run used Node 24.22.1 and pnpm 10.32.1, against a tree exported from the
exact upstream commit; `git rev-parse HEAD` returned `206da75b…`. The driver
is the archived `build.py`.

| Check | Actual result |
| --- | --- |
| Frozen upstream install | Passed, lock unchanged |
| Public dependency closure (`public-packages.mjs`, three entries) | 42 packages built |
| Consumer frozen install | Passed |
| `pnpm run check` (link + `tsc --noEmit`) | Passed |
| Web tests | 78 passed, 0 failed |
| Normal production build | Passed; source inputs unchanged (`sourceStable: true`) |
| Browser look, demo mode (Playwright Chromium, 1440×900 and 390×844) | Bubbles and status chip styled; no page or console errors |

The upstream install and closure build ran by hand before the driver; their
logs are in the archive. The driver's `stages.jsonl` covers the consumer
stages only.

**Browser look.** The adapter renders each own Prototype's root as
`<div data-pui-root data-pui-style="…">`, around the template's own element.
`app.css` already selects on `data-pui-style`, so the styling holds:
- 4 bubbles with `rgb(10, 132, 255)` self colour, 18px radius and tails;
- the chip carrying `shenko-status-chip shenko-status-local`, hidden on the
  phone layout by design.

The screenshots are in the archive. This was a look, not the four browser
observer journeys, which still need a non-root Chromium sandbox. CI's
independent `web_assets.py prepare/check` rebuild remains the gate for
committed bytes.

**Resource changes:**
- `app.js`: 1,437,959 → 1,414,524 bytes;
- `proto-ui-tokens.generated.css`: 203,205 → 186,775 bytes;
- the demo-controller chunk and one shared chunk were renamed by content hash.

## Not done

- The new 0.4 compiler was not run on Shenko's two Prototypes or the adopted
  families. Decision 0010's condition for switching back to compiled output
  is that this compiler compiles these same files unchanged and matches the
  adapter's behavior. That has not been measured.
- The earlier 150-bubble timing comparison (compiled vs adapter) was not
  repeated. The bubble now pays the adapter cost that the earlier comparison
  measured at about 83 ms for 150 mounts.

## Evidence

`Raw evidence archive`（`proto-ui-mainline-206da75-20261202.tar.gz`）

Archive SHA-256: `f41b6a67d6195dc44fe7047031a76903eabfd2ec90f581a6f82b1072490876a4`

The manifest's `source_checkout`, `receipt_path` and `web_root` name this
container's paths. CI removes these run-specific fields, `built_at` and the
receipt digest before comparing.
