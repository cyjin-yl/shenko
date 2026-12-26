import assert from 'node:assert/strict';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { build } from 'esbuild';

const webRoot = fileURLToPath(new URL('../', import.meta.url));
const compiled = await build({
  stdin: {
    contents: "export * from './src/message-window.ts';",
    resolveDir: webRoot,
    sourcefile: 'message-window-consumer.mjs',
  },
  bundle: true,
  write: false,
  format: 'esm',
  platform: 'neutral',
});
const windowFor = await import(
  `data:text/javascript;base64,${Buffer.from(compiled.outputFiles[0].text).toString('base64')}`
);

test('initial windows mount the newest bounded tail', () => {
  assert.deepEqual(windowFor.initialWindow(0), { start: 0, end: 0 });
  assert.deepEqual(windowFor.initialWindow(3), { start: 0, end: 3 });
  assert.deepEqual(windowFor.initialWindow(125), { start: 65, end: 125 });
  assert.deepEqual(windowFor.initialWindow(125, 10), { start: 115, end: 125 });
});

test('prefix offsets and visible range include only intersecting rows plus overscan', () => {
  const heights = [10, 20, 30, 40, 50];
  assert.deepEqual(windowFor.prefixOffsets(heights), [0, 10, 30, 60, 100, 150]);
  assert.deepEqual(windowFor.prefixOffsets([10, NaN, -5, Infinity, 20]), [0, 10, 10, 10, 10, 30]);
  const prefix = windowFor.prefixOffsets(heights);
  assert.deepEqual(windowFor.visibleWindow(prefix, 0, 25, 0), { start: 0, end: 2 });
  assert.deepEqual(windowFor.visibleWindow(prefix, 25, 25, 0), { start: 1, end: 3 });
  assert.deepEqual(windowFor.visibleWindow(prefix, 130, 25, 0), { start: 4, end: 5 });
  assert.deepEqual(windowFor.visibleWindow(prefix, 35, 25, 20), { start: 1, end: 4 });
  assert.deepEqual(windowFor.visibleWindow(windowFor.prefixOffsets([]), 10, 10), { start: 0, end: 0 });
});

test('key anchors preserve mounted rows across prepends and keep following the tail', () => {
  const items = (keys) => keys.map((key) => ({ key }));
  const before = items(['c', 'd', 'e']);
  const range = { start: 1, end: 3 };
  const anchor = windowFor.windowAnchor(before, range);
  assert.deepEqual(anchor, { startKey: 'd', endKey: 'e', tail: true, count: 2 });
  assert.deepEqual(windowFor.resolveWindow(items(['a', 'b', 'c', 'd', 'e']), anchor), {
    start: 3,
    end: 5,
  });
  const after = items(['a', 'b', 'c', 'd', 'e']);
  const index = new Map(after.map((item, index) => [item.key, index]));
  assert.deepEqual(windowFor.resolveWindow(after, anchor, index), { start: 3, end: 5 });
  const middle = windowFor.windowAnchor(items(['a', 'b', 'c', 'd', 'e']), { start: 1, end: 3 });
  assert.equal(middle.tail, false);
  assert.deepEqual(windowFor.resolveWindow(items(['a', 'b', 'c', 'd', 'e', 'f']), middle), {
    start: 1,
    end: 3,
  });
  assert.deepEqual(windowFor.resolveWindow(items(['a', 'd', 'e']), anchor), { start: 1, end: 3 });
});

test('selection endpoints stay mounted as separate segments without mounting the gap', () => {
  assert.deepEqual(windowFor.windowSegments({ start: 3, end: 5 }, 8, [0, 2, 4, 7, 99, -1, 2.5]), [
    { start: 0, end: 1 },
    { start: 2, end: 5 },
    { start: 7, end: 8 },
  ]);
  assert.deepEqual(windowFor.windowSegments({ start: 2, end: 4 }, 5, [3]), [{ start: 2, end: 4 }]);
  assert.deepEqual(windowFor.windowSegments({ start: 0, end: 0 }, 0, [0]), []);
  const prefix = windowFor.prefixOffsets([10, 20, 30, 40, 50, 60, 70, 80]);
  const segments = windowFor.windowSegments({ start: 3, end: 5 }, 8, [0, 2, 7]);
  assert.deepEqual(windowFor.segmentGaps(prefix, 8, segments), {
    before: [0, 20, 130],
    after: 0,
  });
  const spaced = windowFor.spacerHeights(prefix, 8, { start: 1, end: 3 });
  assert.deepEqual(windowFor.segmentGaps(prefix, 8, [{ start: 1, end: 3 }]), {
    before: [spaced.top],
    after: spaced.bottom,
  });
});

test('reveal adoption keeps an out-of-window target anchored after the request clears', () => {
  const items = ['a', 'b', 'c', 'd', 'e'].map((key) => ({ key }));
  const index = new Map(items.map((item, position) => [item.key, position]));
  const anchor = windowFor.windowAnchor(items, { start: 3, end: 5 });
  const adopted = windowFor.adoptRevealAnchor(items, anchor, 1, index);
  assert.deepEqual(adopted, { startKey: 'b', endKey: 'b', tail: false, count: 1 });
  assert.deepEqual(windowFor.resolveWindow(items, adopted, index), { start: 1, end: 2 });
  assert.deepEqual(windowFor.adoptRevealAnchor(items, anchor, 4, index), anchor);
});

test('reveal keeps an out-of-window target mounted and spacers retain total height', () => {
  const prefix = windowFor.prefixOffsets([10, 20, 30, 40, 50]);
  assert.deepEqual(windowFor.includeIndex({ start: 2, end: 4 }, 5, 1), { start: 1, end: 2 });
  assert.deepEqual(windowFor.includeIndex({ start: 2, end: 4 }, 5, 3), { start: 2, end: 4 });
  assert.deepEqual(windowFor.includeIndex({ start: 2, end: 4 }, 5, 9), { start: 2, end: 4 });
  assert.deepEqual(windowFor.spacerHeights(prefix, 5, { start: 1, end: 3 }), {
    top: 10,
    bottom: 90,
  });
  assert.deepEqual(windowFor.spacerHeights(prefix, 5, { start: 0, end: 5 }), {
    top: 0,
    bottom: 0,
  });
});
