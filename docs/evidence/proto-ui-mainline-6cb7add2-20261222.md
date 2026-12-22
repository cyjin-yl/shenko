# Proto-UI mainline consumer upgrade — 2026-12-22

## Exact source and scope

Shenko moves the reviewed Proto-UI pin from
`206da75b4772e676dde10ac4f171ce66b628afcf` to
`6cb7add2d82b6499a95ba1aa48d3749498d97ade`, an upstream `main` revision selected on
2026-12-22 (8,636 upstream commits later). It is pinned by exact commit SHA, not
by the moving `main` name; upstream `main` had advanced past it afterwards.

| Item | Previous | Current |
| --- | --- | --- |
| Upstream commit | `206da75b4772e676dde10ac4f171ce66b628afcf` | `6cb7add2d82b6499a95ba1aa48d3749498d97ade` |
| `pnpm-lock.yaml` SHA-256 | `783eb0b2bf6ce16702aa10158825ae663902e8ff6a6d81ca6938a328cb6ef4e1` | `cc3fb0e99dff3041252ad037a3becb325b55ad1fde809ca82e8931f7472dd9c5` |
| Public entry versions | `0.3.0-rc.1` | `0.3.0` |

What changed upstream between the two pins (measured with `git diff` on the two
commits):

- Public package versions moved from `0.3.0-rc.1` to `0.3.0`; `compiler.status`
  remains `not_used` and the browser build still excludes the private compiler
  from its 42-package public dependency closure.
- In `packages/prototypes/shadcn/src`, 9 of Shenko's 16 adopted families changed:
  button (4 files), collapsible (2), dropdown (2), message-scroller (1), resizable (1),
  tabs (2), toggle-group (2), toggle (3), tree (1). The other 7 adopted families
  (textarea, scroll-area, drawer, input, separator, card, context-menu) are unchanged
  in that directory. Transitive `packages/prototypes/base/src` also has 162 changed
  files.
- `packages/core/src/authoring-input.ts` decodes declared inputs with strict host
  values. `packages/modules/props` `normalizeRawInput` converts `undefined` entries
  in host raw props to `null`; `inputValue` rejects `null` with
  `InputRejection` (`[Authoring] <field>: expected <type>`) when the field's spec
  does not set `empty`, even when the field declares `default`. For example,
  base Button's `disabled` (`{ type: 'boolean', default: false }`) receives `null`
  in `getRaw()` if a React caller passes `disabled={undefined}`.

Per [decision 0010](../decisions/0010-proto-ui-adapter-and-compiler-source-compatibility-2026-11-25.md),
all 16 adopted families and Shenko's two own Prototypes
(`transport-badge`, `message-bubble`) continue to run through `adapter-react`.
The build manifest records `compiler.status: "not_used"`, `runtime_imported: false`
and `realisation.compiled: []`. Switching to compiled output still requires the
new compiler to compile these same source files unchanged and match the adapter's
behavior; that measurement is not claimed here.

## What changed in Shenko

1. `web/src/ui-kit.tsx` — Shenko's React adapter boundary:
   `createReactAdapter` is bound to `baseAdapt`, and the local `adapt` helper wraps
   every adapted component in `React.forwardRef` and strips own entries whose value
   is `undefined` before delegating to the upstream adapter component.
   An omitted optional prop therefore reaches `run.props.getRaw()` as an absent key,
   so the authoring input decoder applies the declared default or `optional`
   semantics instead of seeing `null`. Explicit booleans, strings and callbacks are
   forwarded unchanged. This covers Shenko's own two Prototypes, all adopted
   components and the four local scroll/viewport Prototype bindings uniformly.

2. `web/scripts/tree-browser.mjs` — read-only observer fixture repair:
   - The fixture HTTP server previously had no route for
     `GET /api/tasks/{id}/trajectory` and fell through to HTTP 404 when the details
     panel loaded a selected task's trajectory. It now serves a schema-valid
     `TrajectoryResponse` (`task`, `input`, `brief`, `children`, `operations`)
     derived from the fixture's own `fixture.tasks` (`brief: found.goal ?? null`,
     `children` by `parent_task_id`, `operations: []` for pending tasks), and
     returns HTTP 404 for an unknown task id, matching `api.rs`'s
     `task_trajectory_handler` status semantics. All non-GET requests still get 405
     and unmatched API paths still get 404.
   - The `tasks-desktop` native-activation assertion previously required the raw
     English word `delegation` inside localized details text; with the context's
     explicit `locale: 'zh-CN'`, `taskRoleLabel('delegation')` renders `委派`.
     The assertion now checks the actual `<dl class="facts">` `<dd>` fact values
     (`beta`, `shared`, `委派`, `model.child`), asserts zero `.is-error` elements in
     the details panel after trajectory loading settles, and asserts that the
     fixture read log recorded `/api/tasks/beta/trajectory` for this journey.
     The driver gate `scripts/ci/web_browser.py` is unchanged.

3. `web/upstream-pin.json` and `src/static`:
   - `commit` is `6cb7add2d82b6499a95ba1aa48d3749498d97ade`, `migrated_from` is
     `206da75b4772e676dde10ac4f171ce66b628afcf`, `lock_sha256` is
     `cc3fb0e99dff3041252ad037a3becb325b55ad1fde809ca82e8931f7472dd9c5`, and
     `packages` are `@proto.ui/adapter-react@0.3.0`,
     `@proto.ui/prototypes-shadcn@0.3.0`, `@proto.ui/cli@0.3.0`.
   - Both own Prototype sources are unchanged: `transport-badge.proto.ts` is 1,995
     bytes (`sha256: 2ee02ccc9ca4fdd8bb4d031d4d390ba4fe78113d290cd9f011735f77c1d272ae`)
     and `message-bubble.proto.ts` is 1,553 bytes
     (`sha256: 50915675a5fb64b14bf4784594819ea64a76ceb2234e15f7db3321be03f61e8d`).
   - `src/static` was regenerated with the normal `pnpm run build` against the fresh
     42-package build receipt. The manifest SHA-256 of the committed static build
     is recorded in the external evidence receipt for this run.

## Root-cause controls

A browser probe mounting Shenko's real `ProtoButton` from `web/src/ui-kit.tsx`
against the unmodified Proto-UI `6cb7add2` public packages (Chrome `158.0.8127.107`)
ran both sides:

- Baseline `ui-kit.tsx` at the `6cb7add2` pin (without the boundary wrapper):
  rendering `disabled={undefined}` raised pageError
  `[Authoring] disabled: expected boolean` and never mounted the control.
- With the boundary wrapper: mounting `disabled={undefined}` produced
  `DIV[role=button]` with `aria-disabled="false"` and a trusted click fired
  `onClick`; updating to `disabled={true}` set `aria-disabled="true"` and blocked
  activation; updating back to `disabled={undefined}` restored
  `aria-disabled="false"` and re-enabled activation; unmounting left 0 controls
  and 0 page errors.

## Not claimed

- The 0.4 compiler is still not consumed by Shenko; all components run through
  `adapter-react` per decision 0010.
- The four `web_browser.py` App observer journeys and the task trajectory fixture
  read use deterministic HTTP/WebSocket read fixtures through the real App and
  controller, as designed by Shenko's observer scripts.
