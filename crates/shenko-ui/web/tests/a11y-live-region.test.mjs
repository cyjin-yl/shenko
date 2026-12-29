/**
 * A screen reader hears that committed content arrived (issue #247).
 *
 * The timeline keeps one polite live region beside the stream. It says which
 * round was committed and nothing else: the answer itself is already in the
 * document, and reading it twice is noise. This test renders the real surface
 * and drives the announcement the way a commit does.
 */
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { build } from 'esbuild';
import { renderToStaticMarkup } from 'react-dom/server';

const webRoot = fileURLToPath(new URL('../', import.meta.url));
const cacheRoot = join(webRoot, 'node_modules', '.cache');
mkdirSync(cacheRoot, { recursive: true });
const bundlePath = join(mkdtempSync(join(cacheRoot, 'shenko-live-region-')), 'consumer.mjs');
await build({
  stdin: {
    contents: "export { TimelineSurface } from '../src/timeline-surface.tsx'; export { text } from '../src/messages.ts';",
    resolveDir: join(webRoot, 'tests'),
    sourcefile: 'live-region-consumer.mjs',
  },
  bundle: true,
  outfile: bundlePath,
  format: 'esm',
  platform: 'node',
  jsx: 'automatic',
  external: ['react', 'react-dom', 'react/jsx-runtime'],
});
const { TimelineSurface, text } = await import(pathToFileURL(bundlePath).href);

const ANSWER = 'the whole answer body that a reader must not hear twice';
const part = (over = {}) => ({
  role: 'subject', content: ANSWER, message_id: 'm1', part_id: 'p1', part_revision: 'r1',
  next_chunk_seq: 1, committed: true, gap: false, step: 3, ...over,
});
const timeline = (entries) => ({ node_id: 'timeline', kind: 'timeline', props: { entries, reading: 'following_latest', new_count: 0 } });
const projection = { connection: 'online', source: 'live', identity: { display_name: 'Shenko' }, steps_inspect: [] };

/** Mounts the surface without a DOM: state changes are applied to the instance. */
function mount(node) {
  const surface = new TimelineSurface({ node, projection, emit() {}, onOpenWork() {} });
  surface.announceWrites = 0;
  surface.setState = (patch) => {
    const update = typeof patch === 'function' ? patch(surface.state) : patch;
    if (update && Object.prototype.hasOwnProperty.call(update, 'announcement')) {
      surface.announceWrites += 1;
    }
    surface.state = { ...surface.state, ...update };
  };
  return surface;
}

const liveRegion = (markup) => {
  const regions = [...markup.matchAll(/<span class="sr-only" aria-live="polite">([^<]*)<\/span>/g)];
  assert.equal(regions.length, 1, `the timeline must keep exactly one polite live region, found ${regions.length}`);
  return regions[0][1];
};

test('the live region is empty until a round is committed', () => {
  const streaming = mount(timeline([{ node_id: 'e1', kind: 'subject_part', props: { part: part({ committed: false, stream_id: 's1' }) } }]));
  assert.equal(liveRegion(renderToStaticMarkup(streaming.render())), '');
  streaming.announceCommitted();
  assert.equal(liveRegion(renderToStaticMarkup(streaming.render())), '', 'an uncommitted round must not be announced');
  assert.equal(renderToStaticMarkup(mount(timeline([])).render()).match(/aria-live/g).length, 1);
});

test('a committed round is announced once, in bounded words', () => {
  const surface = mount(timeline([{ node_id: 'e1', kind: 'subject_part', props: { part: part() } }]));
  surface.announceCommitted();
  const announced = liveRegion(renderToStaticMarkup(surface.render()));
  assert.equal(announced, text('timeline.committedAnnouncement', { step: 3 }));
  assert.ok(!announced.includes(ANSWER), 'the announcement must not read the answer again');
  assert.ok(announced.length < 40, `the announcement is not bounded: ${announced}`);

  assert.equal(surface.announceWrites, 1, 'first committed round must announce once');

  // The same committed entry is not announced a second time (without manually
  // mutating internal dedup fields).
  surface.announceCommitted();
  assert.equal(surface.announceWrites, 1, 're-running announceCommitted on the same entry must not trigger another announcement write');
  assert.equal(liveRegion(renderToStaticMarkup(surface.render())), announced);

  // A newer round replaces the announcement instead of queueing beside it.
  surface.props = { ...surface.props, node: timeline([
    { node_id: 'e1', kind: 'subject_part', props: { part: part() } },
    { node_id: 'e2', kind: 'subject_part', props: { part: part({ part_id: 'p2', step: 4 }) } },
  ]) };
  surface.announceCommitted();
  assert.equal(surface.announceWrites, 2, 'a newer committed round must trigger exactly one new announcement write');
  assert.equal(liveRegion(renderToStaticMarkup(surface.render())), text('timeline.committedAnnouncement', { step: 4 }));
});
