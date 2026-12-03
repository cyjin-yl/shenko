/**
 * Shenko's own Prototypes run through the upstream React adapter (decision
 * 0010): upstream retired the compiler they were built with, and they return
 * to compiled output only when the new compiler compiles these same files
 * unchanged. These checks read the real source; they do not render.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const webRoot = resolve(dirname(fileURLToPath(import.meta.url)), '..');
const pin = JSON.parse(readFileSync(join(webRoot, 'upstream-pin.json'), 'utf8'));
const read = (relative) => readFileSync(join(webRoot, relative), 'utf8');

test('every pinned Shenko Prototype is authored source adapted at runtime', () => {
  assert.deepEqual(pin.own_prototypes, ['transport-badge', 'message-bubble']);
  assert.equal(pin.compiler.status, 'not_used');
  const kit = read('src/ui-kit.tsx');
  for (const name of pin.own_prototypes) {
    const source = `prototypes/${name}.proto.ts`;
    assert.ok(existsSync(join(webRoot, source)), source);
    assert.match(read(source), /export default definePrototype\(/, source);
    const local = kit.match(new RegExp(`^import (\\w+) from '\\.\\./prototypes/${name}\\.proto';$`, 'm'));
    assert.ok(local, `ui-kit imports ${source}`);
    assert.match(kit, new RegExp(`= adapt\\(${local[1]}\\);`), `${name} goes through the adapter`);
  }
});

test('no UI source imports compiled Prototype output or a compiler', () => {
  for (const name of readdirSync(join(webRoot, 'src'))) {
    if (!/\.tsx?$/.test(name)) continue;
    const source = read(`src/${name}`);
    assert.doesNotMatch(source, /generated\/prototypes|\/compiler['/]/, name);
  }
  assert.ok(!existsSync(join(webRoot, 'compiler.mjs')));
});
