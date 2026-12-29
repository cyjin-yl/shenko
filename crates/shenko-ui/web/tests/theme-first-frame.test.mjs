/**
 * The first frame is honest about the reader's colour scheme (issue #247).
 *
 * `index.html` is served with `class="dark"` so that a browser without
 * JavaScript still has a theme. The bootstrap has to run before the first
 * stylesheet and before the body, otherwise a reader who prefers the light
 * scheme watches a dark frame flash by. The rules are asserted here by
 * executing the served script against a stubbed browser.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';

const webRoot = fileURLToPath(new URL('../', import.meta.url));
function resolveCrateRoot(webRoot) {
  const direct = resolve(webRoot, "..");
  if (existsSync(join(direct, "src", "index.html"))) return direct;
  const fromCi = resolve(webRoot, "..", "..", "..", "..", "crates", "shenko-ui");
  if (existsSync(join(fromCi, "src", "index.html"))) return fromCi;
  return direct;
}
const crateRoot = resolveCrateRoot(webRoot);
const html = readFileSync(join(crateRoot, 'src', 'index.html'), 'utf8');
const bootstrap = readFileSync(join(webRoot, 'src', 'theme-bootstrap.js'), 'utf8');

test('the served page decides its theme before any style or content paints', () => {
  const script = html.match(/<script[^>]*id="theme-bootstrap"[^>]*>/);
  assert.ok(script, 'index.html has no theme bootstrap script');
  assert.match(script[0], /src="\/assets\/theme-bootstrap\.js"/);
  const at = html.indexOf(script[0]);
  for (const marker of ['<link', '<style', '<body']) {
    const first = html.indexOf(marker);
    if (first >= 0) assert.ok(at < first, `the bootstrap must run before the first ${marker}`);
  }
});

/** Runs the served bootstrap against a page that starts out dark. */
function firstFrame({ search = '', stored = null, prefersLight = false, storageRefused = false } = {}) {
  const classes = new Set(['dark']);
  const root = {
    dataset: {},
    classList: { toggle(name, on) { if (on) classes.add(name); else classes.delete(name); } },
  };
  vm.runInNewContext(bootstrap, {
    URLSearchParams,
    location: { search },
    document: { documentElement: root },
    localStorage: { getItem() { if (storageRefused) throw new Error('storage refused'); return stored; } },
    window: { matchMedia: (query) => ({ matches: query.includes('light') ? prefersLight : !prefersLight }) },
  });
  return { theme: root.dataset.theme, dark: classes.has('dark'), light: classes.has('light') };
}

test('the first frame follows the query, then the stored choice, then the system preference', () => {
  assert.ok(bootstrap.includes('prefers-color-scheme'), 'the bootstrap never asks for the system preference');
  assert.deepEqual(firstFrame({ search: '?theme=light', stored: 'dark', prefersLight: false }), { theme: 'light', dark: false, light: true });
  assert.deepEqual(firstFrame({ stored: 'dark', prefersLight: true }), { theme: 'dark', dark: true, light: false });
  assert.deepEqual(firstFrame({ prefersLight: true }), { theme: 'light', dark: false, light: true });
  assert.deepEqual(firstFrame({ prefersLight: false }), { theme: 'dark', dark: true, light: false });
  // A browser that refuses storage still gets the reader's own scheme.
  assert.deepEqual(firstFrame({ prefersLight: true, storageRefused: true }), { theme: 'light', dark: false, light: true });
});
