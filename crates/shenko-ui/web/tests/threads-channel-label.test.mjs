// Channel-thread label selection is pure data shaping; no browser or server.
import assert from 'node:assert/strict';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { build } from 'esbuild';

const compiled = await build({
  stdin: {
    contents: "export { collectThreads } from './src/threads.ts';",
    resolveDir: fileURLToPath(new URL('../', import.meta.url)),
    sourcefile: 'threads-channel-label-consumer.mjs',
  },
  bundle: true,
  write: false,
  format: 'esm',
  platform: 'neutral',
});
const { collectThreads } = await import(
  `data:text/javascript;base64,${Buffer.from(compiled.outputFiles[0].text).toString('base64')}`
);

// Fictional identifiers and group names; they keep the production wire format
// (32 uppercase hex audience ids, `群 <id>` / `群「name」` labels) without
// matching any real audience.
const GROUP = 'DEADBEEFDEADBEEFDEADBEEFDEADBEEF';
const PEER = 'O1B2C3D4E5F60718293A4B5C6D7E8F90';

// One inbound channel row; `at` order in the fixture is the display order the
// server returns (oldest first), exactly like `channel_conversation_messages`.
// `arrival_rank` is optional: rows that carry it title by observation order,
// rows that omit it fall back to display order.
function row(overrides) {
  return {
    thread_key: `qq-official:qq:app-1::qqo-group:${GROUP}`,
    audience_id: GROUP,
    thread_kind: 'qqo-group',
    channel: 'qq-official',
    direction: 'inbound',
    message_id: 'event-1',
    sender_id: 'U1',
    sender_name: 'Alice',
    text: 'hello',
    at: '2026-12-29T00:00:00.000Z',
    ...overrides,
  };
}

function channelThread(rows) {
  const threads = collectThreads({
    projection: { source: 'live', nodes: [], identity: { display_name: '主体' } },
    tasks: [],
    conversations: rows,
  });
  const thread = threads.find((candidate) => candidate.kind === 'channel');
  assert.ok(thread, 'a channel thread is expected');
  return thread;
}

test('a resolved group name titles the thread over bare placeholders, before or after it', () => {
  // Placeholder before the resolved name: a production-shaped history writes
  // an outbound publication without a label, the bare `群 <id>` placeholder at
  // first ingress, then the resolved name after `group_names.resolve`
  // succeeded. The resolved name is the newest and must title the thread.
  const beforeName = channelThread([
    row({ message_id: 'event-0', direction: 'outbound', thread_label: null, text: 'sent' }),
    row({ message_id: 'event-1', thread_label: `群 ${GROUP}` }),
    row({ message_id: 'event-2', thread_label: '群「深夜面馆交流群」' }),
  ]);
  assert.equal(beforeName.title, '群「深夜面馆交流群」');

  // A cold cache after a restart wrote newer bare rows after the resolved
  // name; the previously resolved name must still title the thread.
  const afterName = channelThread([
    row({ message_id: 'event-1', thread_label: '群「深夜面馆交流群」' }),
    row({ message_id: 'event-2', thread_label: `群 ${GROUP}` }),
    row({ message_id: 'event-3', thread_label: `群 ${GROUP}` }),
  ]);
  assert.equal(afterName.title, '群「深夜面馆交流群」');
});

test('a renamed group shows the newest name, not the older one', () => {
  const thread = channelThread([
    row({ message_id: 'event-1', thread_label: '群「星河茶馆｜开张大吉」', arrival_rank: 1 }),
    row({ message_id: 'event-2', thread_label: '群「星河茶馆｜乔迁新址」', arrival_rank: 0 }),
  ]);
  assert.equal(thread.title, '群「星河茶馆｜乔迁新址」');
});

test('a delayed message recorded after a rename titles the thread with the newer name', () => {
  // Display order is event time, so the delayed 00:03 line sorts before the
  // 00:05 line even though it was recorded later. The newer name was observed
  // on that later arrival (`arrival_rank` 0); the superseded name sits on the
  // earlier event time and must not title the thread.
  const thread = channelThread([
    row({
      message_id: 'event-1',
      at: '2026-12-29T00:03:00.000Z',
      thread_label: '群「星河茶馆｜乔迁新址」',
      arrival_rank: 0,
    }),
    row({
      message_id: 'event-2',
      at: '2026-12-29T00:05:00.000Z',
      thread_label: '群「星河茶馆｜开张大吉」',
      arrival_rank: 1,
    }),
  ]);
  assert.equal(thread.title, '群「星河茶馆｜乔迁新址」');
});

test('a group whose name was never resolved keeps the bare placeholder label', () => {
  const thread = channelThread([
    row({ message_id: 'event-1', thread_label: `群 ${GROUP}` }),
    row({ message_id: 'event-2', thread_label: `群 ${GROUP}` }),
  ]);
  assert.equal(thread.title, `群 ${GROUP}`);
});

test('a group without any label keeps the channel/kind/id fallback title', () => {
  // Only outbound publications: no inbound row ever stamped a label.
  const thread = channelThread([
    row({ message_id: 'event-1', direction: 'outbound', thread_label: null }),
    row({ message_id: 'event-2', direction: 'outbound', thread_label: null }),
  ]);
  assert.equal(thread.title, `qq-official qqo-group ${GROUP}`);
});

test('a one-to-one thread keeps titling by the counterpart name', () => {
  const thread = channelThread([
    row({
      thread_key: `qq-official:qq:app-1::qqo-private:${PEER}`,
      audience_id: PEER,
      thread_kind: 'qqo-private',
      direction: 'inbound',
      sender_id: PEER,
      sender_name: 'Alice',
      thread_shape: 'one_to_one',
      thread_label: `单聊 ${PEER}`,
      message_id: 'event-1',
    }),
  ]);
  assert.equal(thread.audience, 'one_to_one');
  assert.equal(thread.title, 'Alice');
});