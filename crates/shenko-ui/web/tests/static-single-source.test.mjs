/**
 * One authored source per served asset (issue #247).
 *
 * `src/static/` is a build output: `build.mjs` copies the authored web sources
 * into it. A hand edit on either side used to survive until a rebuild silently
 * replaced it. This test reads the copy list out of the build itself, so a new
 * copied asset is covered without being registered here, and it fails the
 * moment a checked-in copy drifts from its source.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const webRoot = fileURLToPath(new URL('../', import.meta.url));
function resolveCrateRoot(webRoot) {
  const direct = resolve(webRoot, "..");
  if (existsSync(join(direct, "src", "index.html"))) return direct;
  const fromCi = resolve(webRoot, "..", "..", "..", "..", "crates", "shenko-ui");
  if (existsSync(join(fromCi, "src", "index.html"))) return fromCi;
  return direct;
}
function resolveCommittedStatic(webRoot, crateRoot, target) {
  const stagedCommitted = resolve(webRoot, "..", "..", "committed", target);
  if (existsSync(stagedCommitted)) return stagedCommitted;
  return join(crateRoot, "src", "static", target);
}
const crateRoot = resolveCrateRoot(webRoot);
const build = readFileSync(join(webRoot, 'build.mjs'), 'utf8');

/** Every `copyFileSync(join(webRoot, 'src', X), join(staticDir, X))` pair. */
const copies = [...build.matchAll(/copyFileSync\(join\(webRoot, 'src', '([^']+)'\), join\(staticDir, '([^']+)'\)\)/g)]
  .map(([, source, target]) => ({ source, target }));

test('every asset the build copies into src/static is byte-identical to its authored source', () => {
  assert.ok(copies.length > 0, 'build.mjs copies no authored web source into src/static');
  for (const name of ['app.css', 'theme-bootstrap.js']) {
    assert.ok(copies.some((copy) => copy.source === name), `build.mjs no longer copies ${name}; the served asset has lost its source`);
  }
  for (const { source, target } of copies) {
    assert.equal(source, target, `the build copies src/${source} to a different name (${target})`);
    const authored = readFileSync(join(webRoot, 'src', source));
    const served = readFileSync(resolveCommittedStatic(webRoot, crateRoot, target));
    assert.ok(authored.equals(served), `src/static/${target} drifted from web/src/${source}; rebuild instead of editing either side`);
  }
});
