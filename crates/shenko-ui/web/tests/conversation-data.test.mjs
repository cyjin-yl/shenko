// Deterministic hook fixture; native browser and served-build evidence stay separate.
import assert from 'node:assert/strict';
import test from 'node:test';
import { setImmediate } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { build } from 'esbuild';

const webRoot = fileURLToPath(new URL('../', import.meta.url));
const compiled = await build({
  stdin: {
    contents: `
      export { useConversations } from './src/conversation-data.ts';
      export { effects, resetHooks, state } from 'react';
    `,
    resolveDir: webRoot,
    sourcefile: 'conversation-data-consumer.mjs',
  },
  bundle: true,
  write: false,
  format: 'esm',
  platform: 'node',
  plugins: [{
    name: 'conversation-react-fixture',
    setup(builder) {
      builder.onResolve({ filter: /^react$/ }, () => ({ path: 'react', namespace: 'conversation-react-fixture' }));
      builder.onLoad({ filter: /.*/, namespace: 'conversation-react-fixture' }, () => ({
        contents: `
          let values = [];
          let cursor = 0;
          let pendingEffects = [];
          export function useState(initial) {
            const index = cursor++;
            if (!(index in values)) values[index] = initial;
            return [values[index], (next) => {
              values[index] = typeof next === 'function' ? next(values[index]) : next;
            }];
          }
          export function useEffect(effect) { pendingEffects.push(effect); }
          export function resetHooks() { values = []; cursor = 0; pendingEffects = []; }
          export function effects() { return pendingEffects; }
          export function state() { return values; }
        `,
        loader: 'js',
      }));
    },
  }],
});
const { useConversations, effects, resetHooks, state } = await import(
  `data:text/javascript;base64,${Buffer.from(compiled.outputFiles[0].text).toString('base64')}`
);

test('a failed conversation read waits for an external refresh instead of scheduling its own retry', async (t) => {
  const previousFetch = Object.getOwnPropertyDescriptor(globalThis, 'fetch');
  const previousWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  let fetches = 0;
  let timeouts = 0;
  Object.defineProperty(globalThis, 'fetch', {
    configurable: true,
    value: async () => {
      fetches += 1;
      throw new Error('offline');
    },
  });
  Object.defineProperty(globalThis, 'window', {
    configurable: true,
    value: {
      setTimeout() { timeouts += 1; return 1; },
      clearTimeout() {},
    },
  });
  t.after(() => {
    if (previousFetch) Object.defineProperty(globalThis, 'fetch', previousFetch);
    else delete globalThis.fetch;
    if (previousWindow) Object.defineProperty(globalThis, 'window', previousWindow);
    else delete globalThis.window;
  });

  resetHooks();
  useConversations(true, 1, 0);
  assert.equal(effects().length, 1);
  const cleanup = effects()[0]();
  await setImmediate();

  assert.equal(fetches, 1);
  assert.equal(timeouts, 0);
  assert.equal(state()[1], 'offline');
  cleanup();
});
