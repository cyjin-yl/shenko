import assert from 'node:assert/strict';
import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

const webRoot = fileURLToPath(new URL('../', import.meta.url));
const srcDir = join(webRoot, 'src');

const CJK_OR_FULLWIDTH = /[\u4e00-\u9fff（）【】：；，。]/;

test('non-catalog UI sources contain no hardcoded CJK strings outside demo data', () => {
  const exempt = new Set(['messages.ts', 'demo-controller.ts', 'demo-fixtures.ts']);
  const hits = [];
  for (const name of readdirSync(srcDir).sort()) {
    if (!/\.tsx?$/.test(name) || exempt.has(name)) continue;
    const lines = readFileSync(join(srcDir, name), 'utf8').split('\n');
    lines.forEach((line, index) => {
      const stripped = line.replace(/\/\/.*$/, '').replace(/\/\*.*?\*\//g, '');
      if (CJK_OR_FULLWIDTH.test(stripped)) {
        hits.push(`${name}:${index + 1}: ${line.trim()}`);
      }
    });
  }
  assert.deepEqual(hits, [], `Unexpected hardcoded CJK in UI source:\n${hits.join('\n')}`);
});
