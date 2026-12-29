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

const GROUP = '40AF479C2C86B58F9BFD618AB6E49821';
const PEER = 'O1B2C3D4E5F60718293A4B5C6D7E8F90';

// One inbound channel row; `at` order in the fixture is the ledger order the
// server returns (oldest first), exactly like `channel_conversation_messages`.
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

test('the newest resolved group name titles the thread, not the older bare placeholder', () => {
  // A production-shaped history: an outbound publication without a label,
  // the bare `群 <id>` placeholder written at first ingress, then the
  // resolved name after `group_names.resolve` succeeded.
  const thread = channelThread([
    row({ message_id: 'event-0', direction: 'outbound', thread_label: null, text: 'sent' }),
    row({ message_id: 'event-1', thread_label: `群 ${GROUP}` }),
    row({ message_id: 'event-2', thread_label: '群「二相乐园高手协会」' }),
  ]);
  assert.equal(thread.title, '群「二相乐园高手协会」');
});

test('bare placeholder rows recorded after a resolved name do not regress the title', () => {
  // A cold cache after a restart wrote newer bare rows; the previously
  // resolved name must still title the thread.
  const thread = channelThread([
    row({ message_id: 'event-1', thread_label: '群「二相乐园高手协会」' }),
    row({ message_id: 'event-2', thread_label: `群 ${GROUP}` }),
    row({ message_id: 'event-3', thread_label: `群 ${GROUP}` }),
  ]);
  assert.equal(thread.title, '群「二相乐园高手协会」');
});

test('a renamed group shows the newest name, not the older one', () => {
  const thread = channelThread([
    row({ message_id: 'event-1', thread_label: '群「不是银徂｜生日快乐吉林爹」' }),
    row({ message_id: 'event-2', thread_label: '群「不是银徂｜第四脑室」' }),
  ]);
  assert.equal(thread.title, '群「不是银徂｜第四脑室」');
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