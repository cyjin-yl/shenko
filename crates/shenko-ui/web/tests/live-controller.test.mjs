// Deterministic controller/transport fixtures, not native browser or provider evidence.
import assert from 'node:assert/strict';
import test from 'node:test';
import { setImmediate } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { build } from 'esbuild';

const compiled = await build({
  stdin: {
    contents: "export { createLiveController } from './src/live-controller.ts'; export { intentFor, partState } from './src/projection.ts'; export { collectThreads } from './src/threads.ts';",
    resolveDir: fileURLToPath(new URL('../', import.meta.url)),
    sourcefile: 'controller-consumer.mjs',
  },
  bundle: true,
  write: false,
  format: 'esm',
  platform: 'browser',
});
const { createLiveController, intentFor, partState, collectThreads } = await import(
  `data:text/javascript;base64,${Buffer.from(compiled.outputFiles[0].text).toString('base64')}`
);

function environment(t) {
  t.mock.timers.enable({ apis: ['setTimeout', 'setInterval'] });
  const storage = new Map();
  const sockets = [];
  const tabStorage = new Map();
  class TestSocket {
    static OPEN = 1;
    readyState = 0;
    sent = [];
    persistedAtSend = [];
    constructor(url) { this.url = url; sockets.push(this); }
    open() { this.readyState = 1; this.onopen?.({}); }
    receive(data) { this.onmessage?.({ data: JSON.stringify(data) }); }
    send(text) {
      const message = JSON.parse(text);
      this.sent.push(message);
      if (message.type === 'submit') {
        this.persistedAtSend.push(JSON.parse(
          storage.get(`shenko.submission.v2.${message.submission_id}`) ?? 'null'));
      }
    }
    close() { this.readyState = 3; this.onclose?.({}); }
  }
  const values = {
    window: globalThis,
    document: { documentElement: { dataset: {}, classList: { toggle() {} } } },
    location: { host: 'controller-fixture.invalid', protocol: 'http:', search: '' },
    localStorage: {
      getItem: (key) => storage.get(key) ?? null,
      setItem: (key, value) => storage.set(key, value),
      removeItem: (key) => storage.delete(key),
      key: (index) => [...storage.keys()][index] ?? null,
      get length() { return storage.size; },
    },
    sessionStorage: { getItem: key => tabStorage.get(key) ?? null, setItem: (key, value) => tabStorage.set(key, value) },
    WebSocket: TestSocket,
    fetch: async (path) => ({
      ok: true,
      json: async () => path === '/api/self' ? { subject_id: 'fixture-subject' }
        : path === '/api/tasks' ? { available: true, subject_id: 'fixture-subject', items: [] } : {},
    }),
  };
  const previous = new Map();
  for (const [key, value] of Object.entries(values)) {
    previous.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
    Object.defineProperty(globalThis, key, { value, configurable: true, writable: true });
  }
  t.after(() => {
    for (const [key, descriptor] of previous) {
      if (descriptor) Object.defineProperty(globalThis, key, descriptor);
      else delete globalThis[key];
    }
  });
  return { storage, sockets };
}

function open(socket) {
  socket.open();
  socket.receive({
    schema_version: 2, type: 'hello',
    capabilities: { append: true, durable_input_receipts: true, committed_replay: true },
  });
}

function intent(controller, node, action, payload = {}) {
  controller.dispatch(intentFor(controller.projection(), node, action, payload));
}

function submission(controller) {
  return controller.projection().nodes.find((node) => node.node_id === 'timeline')
    .children.find((node) => node.kind === 'user_submission').props.submission;
}

function view(socket, input, stage, extra = {}) {
  socket.receive({
    schema_version: 2, type: 'submission_view', result: 'found',
    submission_id: input.submission_id, event_id: 'durable-event',
    accepted_commit: 'ledger/1', stage, ...extra,
  });
}

test('live receipts query Store facts while preserving draft and reading state', async (t) => {
  const { storage, sockets } = environment(t);
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  open(socket);
  intent(controller, 'composer', 'composer.draft', { value: '追加到持续主体' });
  intent(controller, 'composer', 'composer.append');
  const input = socket.sent.find((message) => message.type === 'submit');
  socket.receive({
    schema_version: 2, type: 'receipt', stage: 'accepted',
    submission_id: input.submission_id, event_id: 'durable-event', accepted_commit: 'ledger/1',
  });
  intent(controller, 'composer', 'composer.draft', { value: '不要覆盖的新草稿' });
  intent(controller, 'timeline', 'timeline.reading', { state: 'reading_history' });
  t.mock.timers.tick(2000);
  assert.equal(socket.sent.filter((message) => message.type === 'query_submission').at(-1).submission_id,
    input.submission_id);
  view(socket, input, 'selected', { selected_step_id: 'sealed-step' });
  assert.equal(submission(controller).receipt, 'selected');
  const queries = socket.sent.filter((message) => message.type === 'query_submission').length;
  t.mock.timers.tick(2000);
  assert.ok(socket.sent.filter((message) => message.type === 'query_submission').length > queries);
  view(socket, input, 'committed', { committed_at: 'ledger/9' });
  assert.equal(submission(controller).receipt, 'committed');
  assert.equal(storage.get(`shenko.submission.v2.${input.submission_id}`), undefined);
  const projection = controller.projection();
  assert.equal(projection.nodes.find((node) => node.node_id === 'composer').props.draft,
    '不要覆盖的新草稿');
  assert.equal(projection.nodes.find((node) => node.node_id === 'timeline').props.reading,
    'reading_history');
});

test('page reopen reconciles a lost ACK using the persisted original payload and ID', async (t) => {
  const { storage, sockets } = environment(t);
  const first = createLiveController();
  await setImmediate();
  const socket = sockets[0];
  open(socket);
  intent(first, 'composer', 'composer.draft', { value: 'ACK 丢失也不能重复' });
  intent(first, 'composer', 'composer.append');
  const original = socket.sent.find((message) => message.type === 'submit');
  assert.deepEqual(socket.persistedAtSend[0].payload, original);
  intent(first, 'composer', 'composer.draft', { value: '重开后保留的草稿' });
  // No receipt is delivered. Dispose models page closure without any ACK.
  first.dispose();
  const reopened = createLiveController();
  t.after(() => reopened.dispose());
  await setImmediate();
  const newSocket = sockets[1];
  open(newSocket);
  assert.equal(submission(reopened).receipt, 'sending');
  assert.equal(newSocket.sent.find((message) => message.type === 'query_submission').submission_id,
    original.submission_id);
  assert.equal(newSocket.sent.some((message) => message.type === 'submit'), false);
  const absent = () => newSocket.receive({ schema_version: 2, type: 'submission_view', result: 'not_admitted',
    submission_id: original.submission_id, send_epoch: 1 });
  absent();
  assert.equal(submission(reopened).receipt, 'failed');
  intent(reopened, `submission.${original.submission_id}`, `submission.retry.${original.submission_id}`);
  const retry = newSocket.sent.filter((message) => message.type === 'submit');
  assert.deepEqual(retry, [original]);
  absent();
  assert.equal(submission(reopened).receipt, 'sending', 'an answer about the older attempt does not fail the retry');
  view(newSocket, original, 'accepted');
  assert.deepEqual(submission(reopened).payload, original);
  assert.equal(submission(reopened).receipt, 'accepted');
  assert.equal(reopened.projection().nodes.find((node) => node.node_id === 'composer').props.draft,
    '重开后保留的草稿');
});

function timelineNode(controller) {
  return controller.projection().nodes.find((node) => node.node_id === 'timeline');
}

function documentFrom(stepId, documentId = 'doc-1', revision = 'doc-rev-1') {
  return {
    schema_version: 1,
    type: 'document',
    source_step_id: stepId,
    source_commit: `ledger/${stepId}`,
    degraded: {
      mode: 'card',
      document_id: documentId,
      revision,
      summary: '确认继续部署？',
      options: [{
        index: 1,
        action_id: 'confirm',
        nonce: 'nonce-1',
        revision,
        label: '确认',
        required_capabilities: [],
        payload: { decision: 'confirm' },
      }],
    },
  };
}

function committedPart(stepId, step, content) {
  return {
    schema_version: 2,
    type: 'timeline_part',
    role: 'subject',
    content,
    message_id: stepId,
    part_id: 'text/0',
    part_revision: `rev-${step}`,
    chunk_seq: 0,
    committed_only: true,
    observed_at: '2026-11-05T02:00:00Z',
    step,
    step_id: stepId,
    commit_ref: `ledger/${step}`,
    commit_seq: step,
    terminal: true,
  };
}

test('同一标签页断线和刷新保留双方记录，实时绑定后按原身份去重', async (t) => {
  const { sockets } = environment(t);
  document.documentElement.dataset.timelineScope = 'fixture-subject/branch-a';
  const first = createLiveController();
  await setImmediate();
  const socket = sockets[0];
  open(socket);
  const hello = { type: 'hello', subject_id: 'fixture-subject', branch_id: 'branch-a', active_step_id: 'next',
    capabilities: { append: true, durable_input_receipts: true, streaming: true } };
  socket.receive(hello);
  intent(first, 'composer', 'composer.draft', {value: '已接纳的消息'});
  intent(first, 'composer', 'composer.append');
  const input = socket.sent.find(row => row.type === 'submit');
  view(socket, input, 'selected', { selected_step_id: 'step-a' });
  const body = { ...committedPart('step-a', 2, '封存正文'), recorded_at: '2026-12-03T06:42:51Z' };
  socket.receive(body);
  socket.close();
  assert.deepEqual(timelineNode(first).children.map(row => row.kind), ['user_submission', 'subject_part']);
  first.dispose();
  const reopened = createLiveController();
  t.after(() => reopened.dispose());
  assert.equal(submission(reopened).receipt, 'selected');
  const retained = timelineNode(reopened).children.find(row => row.kind === 'subject_part').props.part;
  assert.equal(retained.recorded_at, body.recorded_at);
  assert.equal(retained.content, body.content);
  assert.equal(reopened.projection().actions['composer.append'].enabled, false);
  sockets[1].open();
  sockets[1].receive(hello);
  sockets[1].receive(body);
  assert.equal(timelineNode(reopened).children.filter(row => row.kind === 'subject_part').length, 1);
  assert.equal(sockets[1].sent.some(row => row.type === 'submit'), false);
  sockets[1].receive({ ...hello, branch_id: 'branch-b' });
  assert.equal(timelineNode(reopened).children.filter(row => row.kind === 'subject_part').length, 0);
});

test('a degraded document renders beside the committed step that carried it', async (t) => {
  const { sockets } = environment(t);
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  open(socket);
  socket.receive(committedPart('step-3', 3, '第一轮已提交正文'));
  socket.receive(documentFrom('step-3'));
  assert.deepEqual(
    timelineNode(controller).children.map((child) => child.kind),
    ['subject_part', 'semantic_document'],
  );
  const documentNode = timelineNode(controller).children[1];
  assert.equal(documentNode.props.document.source_step_id, 'step-3');
  assert.equal(documentNode.props.document.source_commit, 'ledger/step-3');

  // A surface whose step is not rendered is kept readable at the end rather
  // than dropped or attached to an unrelated entry.
  socket.receive(documentFrom('step-9', 'doc-2', 'doc-rev-2'));
  const children = timelineNode(controller).children;
  assert.deepEqual(children.map((child) => child.kind), ['subject_part', 'semantic_document', 'semantic_document']);
  assert.equal(children[2].props.document.source_step_id, 'step-9');
});

test('an admitted action is persisted before send and never admitted twice', async (t) => {
  const { storage, sockets } = environment(t);
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  socket.open();
  socket.receive({
    schema_version: 2, type: 'hello',
    capabilities: {
      append: true, actions: true, documents: true,
      durable_input_receipts: true, committed_replay: true,
    },
  });
  socket.receive(documentFrom('step-3'));
  const documentNode = timelineNode(controller).children.find((child) => child.node_id === 'document.doc-1');
  const actionRef = documentNode.action_refs[0];
  controller.dispatch(intentFor(controller.projection(), documentNode.node_id, actionRef));
  const sent = socket.sent.filter((message) => message.type === 'action');
  assert.equal(sent.length, 1);
  assert.equal(sent[0].document_id, 'doc-1');
  assert.equal(sent[0].action_id, 'confirm');
  assert.deepEqual(sent[0].payload, { decision: 'confirm' });
  // The durable decision key is stored before the transport result is known.
  const persisted = JSON.parse(storage.get(`shenko.action.v2.${sent[0].submission_id}`));
  assert.equal(persisted.subject_id, 'fixture-subject');
  assert.equal(persisted.revision, 'doc-rev-1');

  const receipts = () => timelineNode(controller).children
    .find((child) => child.node_id === 'document.doc-1').props.receipts;
  assert.equal(receipts()[0].stage, 'sending');
  socket.receive({
    schema_version: 2, type: 'receipt', stage: 'accepted',
    submission_id: sent[0].submission_id, event_id: 'action-event',
    accepted_commit: 'ledger/70',
  });
  assert.equal(receipts()[0].stage, 'accepted');
  assert.equal(receipts()[0].event_id, 'action-event');
  assert.equal(receipts()[0].accepted_commit, 'ledger/70');

  // A second click on the same admitted option must not admit another
  // decision: the durable receipt is shown instead.
  controller.dispatch(intentFor(controller.projection(), documentNode.node_id, actionRef));
  assert.equal(socket.sent.filter((message) => message.type === 'action').length, 1);

  // The same query message reconciles the action after a reconnect.
  t.mock.timers.tick(2000);
  const query = socket.sent.filter((message) => message.type === 'query_submission').at(-1);
  assert.equal(query.submission_id, sent[0].submission_id);

  view(socket, { submission_id: sent[0].submission_id }, 'committed', { committed_at: 'ledger/71' });
  assert.equal(receipts()[0].stage, 'committed');
  assert.equal(storage.get(`shenko.action.v2.${sent[0].submission_id}`), undefined);
});

test('a rejected action can be decided again with a new durable key', async (t) => {
  const { storage, sockets } = environment(t);
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  socket.open();
  socket.receive({
    schema_version: 2, type: 'hello',
    capabilities: { append: true, actions: true, documents: true, durable_input_receipts: true },
  });
  socket.receive(documentFrom('step-3'));
  const documentNode = timelineNode(controller).children.find((child) => child.node_id === 'document.doc-1');
  const actionRef = documentNode.action_refs[0];
  controller.dispatch(intentFor(controller.projection(), documentNode.node_id, actionRef));
  const first = socket.sent.find((message) => message.type === 'action');
  socket.receive({
    schema_version: 2, type: 'receipt', stage: 'rejected',
    submission_id: first.submission_id, detail: '动作 revision 已过期；当前为 doc-rev-2。',
  });
  const receipts = () => timelineNode(controller).children
    .find((child) => child.node_id === 'document.doc-1').props.receipts;
  assert.equal(receipts()[0].stage, 'rejected');
  assert.match(receipts()[0].detail, /revision 已过期/);
  // Nothing durable exists for the rejected key, so it is not kept.
  assert.equal(storage.get(`shenko.action.v2.${first.submission_id}`), undefined);
  // The option stays user-actionable; pressing it again is a new decision
  // with its own identity, not a replay of the rejected one.
  controller.dispatch(intentFor(controller.projection(), documentNode.node_id, actionRef));
  const actions = socket.sent.filter((message) => message.type === 'action');
  assert.equal(actions.length, 2);
  assert.notEqual(actions[1].submission_id, first.submission_id);
});

test('reading place, code wrap and selection survive a page reopen', async (t) => {
  const { storage, sockets } = environment(t);
  const first = createLiveController();
  await setImmediate();
  open(sockets[0]);
  sockets[0].receive(committedPart('reading-step', 4, '第一段正文继续说明'));
  const entryKey = timelineNode(first).children[0].node_id;
  const anchor = {
    entry_key: entryKey,
    entry_index: 0,
    prev_entry_key: 'submission.a',
    offset: -30,
    scroll_top: 900,
  };
  intent(first, 'timeline', 'timeline.reading', {
    state: 'reading_history', at_end: false, anchor,
  });
  assert.deepEqual(timelineNode(first).props.anchor, anchor);
  intent(first, 'timeline', 'timeline.code_wrap');
  assert.equal(timelineNode(first).props.wrap, true);
  intent(first, 'timeline', 'timeline.selection', {
    entry_key: entryKey, text: '第一段正文继续说明', start: 2, end: 6,
  });
  assert.equal(timelineNode(first).props.selection.start, 2);
  assert.equal(timelineNode(first).props.selection.entry_key, entryKey);
  // Nothing about a reading place is written as a business fact: the only
  // records are browser display state.
  assert.equal([...storage.keys()].some((key) => key.startsWith('shenko.submission.')), false);
  first.dispose();

  const reopened = createLiveController();
  t.after(() => reopened.dispose());
  await setImmediate();
  open(sockets[1]);
  sockets[1].receive(committedPart('reading-step', 4, '第一段正文继续说明'));
  const restored = timelineNode(reopened);
  assert.equal(restored.props.reading, 'reading_history');
  assert.deepEqual(restored.props.anchor, anchor);
  assert.equal(restored.props.wrap, true);
  assert.deepEqual(restored.props.selection, {
    entry_key: entryKey, start: 2, end: 6,
    prefix_hash: timelineNode(reopened).props.selection.prefix_hash,
  });
  // Jumping to the newest clears the place but keeps the reading preference.
  intent(reopened, 'timeline', 'timeline.latest');
  assert.equal(timelineNode(reopened).props.reading, 'following_latest');
  assert.equal(timelineNode(reopened).props.anchor, undefined);
  assert.equal(timelineNode(reopened).props.wrap, true);
  const persisted = [...storage.values()].filter((value) => value.includes('"reading"'));
  assert.ok(persisted.every((value) => !value.includes('"anchor"')), persisted.join('|'));
  assert.ok(persisted.some((value) => value.includes('"wrap":true')), persisted.join('|'));
});

test('Inspect replays reasoning before the first text chunk and absorbs the attempt at S1', async (t) => {
  const { sockets } = environment(t);
  const controller = createLiveController();
  t.after(() => controller.dispose());
  controller.inspectReasoning(true);
  await setImmediate();
  const hello = socket => { socket.open(); socket.receive({schema_version: 2, type: 'hello',
    subject_id: 'fixture-subject', branch_id: 'b', active_step_id: 's', capabilities: {streaming: true}}); };
  const socket = sockets[0];
  hello(socket);
  assert.ok(socket.sent.some(m => m.type === 'inspect_subscription' && m.enabled));
  const identity = { message_id: 's', request_id: 'q', attempt_id: 'a', stream_id: 'q' };
  const reasoning = (seq, content) => ({schema_version: 2, type: 'inspect_reasoning', commit_ref: `ledger/${10+seq}`,
    part: {...identity, content, chunk_seq: seq, commit_seq: 10+seq, recorded_at: '2026-12-03T10:00:00Z'}});
  const rows = () => timelineNode(controller).children.filter(n => n.kind === 'subject_part').map(n => n.props.part);
  socket.receive(reasoning(0, '先思考'));
  assert.deepEqual(rows().map(p => [p.reasoning,p.content]), [['先思考','']]);
  socket.close();
  t.mock.timers.tick(10000);
  const next = sockets.at(-1);
  assert.notEqual(next, socket);
  hello(next);
  assert.ok(next.sent.some(m => m.type === 'inspect_subscription' && m.enabled));
  next.receive(reasoning(0, '先思考'));
  next.receive(reasoning(2, '答'));
  next.receive(reasoning(2, '答'));
  next.receive(reasoning(1, '再回'));
  // A call is readable while it is written; a missed piece waits for the next full copy.
  const call = (from, text, written = false) => ({...identity, schema_version: 2, type: 'inspect_tool_call', index: 0, call_id: 'c', name: 'bash', from, text, written});
  next.receive(call(0, '{"command":"读'));
  next.receive(call(14, 'lost'));
  next.receive(call(15, '"}', true));
  assert.deepEqual(rows()[0].tool_calls.map(c => [c.arguments, c.written]), [['{"command":"读"}', true]]);
  const literal = '[reply:web_ui] 示例\n[end]';
  next.receive({...identity, schema_version: 2, type: 'stream_part', role: 'subject', content: literal,
    part_id: 'text/0', part_revision: 'r1', chunk_seq: 0, terminal: false, committed_only: true,
    step: 0, commit_ref: 'ledger/15'});
  assert.deepEqual(rows().map(p => [p.reasoning,p.content]), [['先思考再回答',literal]]);
  const previous = { ...reasoning(0, '旧请求的思考'), part: { ...reasoning(0, '旧请求的思考').part, request_id: 'old', attempt_id: 'old-a', stream_id: 'old' } };
  next.receive(previous);
  assert.equal(new Set(timelineNode(controller).children.map(n => n.node_id)).size, 2);
  next.receive({type:'stream_retired', schema_version:2, message_id:'s', request_id:'old', attempt_id:'old-a', stream_id:'old', reason:'attempt_superseded'});
  next.receive(previous);
  next.receive({...committedPart('s', 1, literal), ...identity});
  next.receive(reasoning(3, '迟到'));
  assert.deepEqual(rows().map(p => [p.committed,p.content,p.reasoning,p.tool_calls.length]), [[true,literal,'先思考再回答',1]]);
  next.receive(committedPart('quiet', 2, ''));
  assert.equal(rows().length, 2, 'a round that only called tools stays readable');
  controller.inspectReasoning(false);
  assert.deepEqual(next.sent.at(-1), {schema_version: 2, type: 'inspect_subscription', enabled: false});
});

test('a streamed prefix is not labelled committed and is replaced by the committed text', async (t) => {
  const { sockets } = environment(t);
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  socket.open();
  socket.receive({
    schema_version: 2, type: 'hello',
    capabilities: { append: true, committed_replay: true, durable_input_receipts: true, streaming: true },
  });
  socket.receive({
    schema_version: 2, type: 'stream_part', role: 'subject',
    content: '正在生成', message_id: 'step-5', part_id: 'text/0',
    part_revision: 'rev-s0', chunk_seq: 0, terminal: false, committed_only: true,
    observed_at: '2026-11-05T02:00:00Z', step: 4,
    stream_id: 'stream-1', request_id: 'req-1', attempt_id: 'att-1',
    commit_ref: 'ledger/50',
  });
  const entry = () => timelineNode(controller).children
    .find((child) => child.kind === 'subject_part' && child.props.part.message_id === 'step-5');
  const streamedIdentity = entry().node_id;
  assert.equal(entry().props.part.committed, false);
  assert.equal(entry().props.part.terminal, false);
  assert.deepEqual(partState(entry().props.part), {
    committed: false, streaming: true, gap: false,
  });
  // The step number on a streamed part is the head step at publish time, not
  // this part's own step: the view must not present it as a committed step.
  assert.equal(entry().props.part.step, 4);

  socket.receive({...committedPart('step-5', 5, '正在生成并提交的完整正文'), stream_id:'stream-1', request_id:'req-1', attempt_id:'att-1'});
  // The committed full text supersedes the streamed prefix in place: one
  // entry, no duplicate, and no truncated committed text.
  assert.deepEqual(
    timelineNode(controller).children.map((child) => child.node_id),
    [streamedIdentity],
  );
  assert.equal(entry().props.part.content, '正在生成并提交的完整正文');
  assert.equal(entry().props.part.committed, true);
  assert.equal(entry().props.part.step, 5);
  assert.deepEqual(partState(entry().props.part), {
    committed: true, streaming: false, gap: false,
  });
  // A late chunk for the now-committed part cannot duplicate the text.
  socket.receive({
    schema_version: 2, type: 'stream_part', role: 'subject',
    content: '迟到的分片', message_id: 'step-5', part_id: 'text/0',
    part_revision: 'rev-s1', chunk_seq: 1, terminal: true, committed_only: true,
    observed_at: '2026-11-05T02:00:01Z', step: 5,
    stream_id: 'stream-1', request_id: 'req-1', attempt_id: 'att-1',
    commit_ref: 'ledger/51',
  });
  assert.equal(entry().props.part.content, '正在生成并提交的完整正文');
  // The committed step now owns the surface that referenced it.
  socket.receive(documentFrom('step-5', 'doc-5', 'doc-rev-5'));
  assert.deepEqual(
    timelineNode(controller).children.map((child) => child.node_id),
    [streamedIdentity, 'document.doc-5'],
  );

  // A divergent stream uses the server's explicit corrected identity. Check
  // both arrival orders in the same replacement trajectory, including replay
  // and a pending gap; never relabel the divergent stream as the S1 fact.
  const correctedObservations = [];
  const expectedCorrections = [];
  for (const [order, step] of [['stream-first', 6], ['corrected-first', 7]]) {
    const messageId = `step-${step}`;
    const stream = {
      schema_version: 2, type: 'stream_part', role: 'subject',
      content: '旧正文', message_id: messageId, part_id: 'text/0',
      part_revision: `stream-rev-${step}`, chunk_seq: 0, terminal: false,
      committed_only: true, step: step - 1, commit_ref: `ledger/stream-${step}`,
      stream_id: `stream-${step}`, request_id: `req-${step}`, attempt_id: `att-${step}`,
    };
    const corrected = {
      ...committedPart(messageId, step, '完整纠正正文'),
      part_id: `text/0@ledger/${step}`,
    };
    const otherMessage = { ...stream, message_id: `other-${step}`, content: '另一个消息' };
    const otherPart = { ...stream, part_id: 'text/1', content: '另一个part' };
    socket.receive({ ...otherMessage, chunk_seq: 1, content: '的尾部' });
    socket.receive({ ...otherPart, chunk_seq: 1, content: '的尾部' });
    if (order === 'stream-first') {
      socket.receive(stream);
      socket.receive({ ...stream, chunk_seq: 2, content: '不连续旧尾部' });
    }
    socket.receive(corrected);
    const summary = () => timelineNode(controller).children
      .filter((child) => child.kind === 'subject_part' &&
        child.props.part.message_id === messageId && child.props.part.part_id !== 'text/1')
      .map(({ props: { part } }) => ({
        part_id: part.part_id, content: part.content, committed: part.committed,
        terminal: part.terminal, gap: part.gap, stream_id: part.stream_id,
      }));
    const afterCommit = summary();
    socket.receive(corrected);
    socket.receive({ ...stream, chunk_seq: 2, content: '不连续旧尾部' });
    socket.receive(stream);
    socket.receive({ ...stream, chunk_seq: 1, content: '迟到旧正文', terminal: true });
    socket.receive(committedPart(messageId, step, '同一S1的旧base重放'));
    socket.receive(corrected);
    socket.receive(otherMessage);
    socket.receive(otherPart);
    const otherContents = timelineNode(controller).children
      .filter((child) => child.kind === 'subject_part' &&
        (child.props.part.message_id === otherMessage.message_id ||
          (child.props.part.message_id === messageId && child.props.part.part_id === 'text/1')))
      .map((child) => child.props.part.content);
    const afterReplay = summary();
    // A distinct committed reference is not superseded by this correction.
    // Its original immutable identity must remain visible for inspection.
    const otherCommit = {
      ...committedPart(messageId, step, '其他提交事实'),
      commit_ref: `other-ledger/${step}`,
    };
    socket.receive(otherCommit);
    socket.receive(corrected);
    const otherCommittedFacts = timelineNode(controller).children
      .filter((child) => child.kind === 'subject_part' &&
        child.props.part.message_id === messageId && child.props.part.part_id === 'text/0')
      .map((child) => ({ content: child.props.part.content, commit_ref: child.props.part.commit_ref }));
    correctedObservations.push({ order, afterCommit, afterReplay, otherContents, otherCommittedFacts });
    const committed = [{
      part_id: corrected.part_id, content: corrected.content, committed: true,
      terminal: true, gap: false, stream_id: undefined,
    }];
    expectedCorrections.push({
      order, afterCommit: committed, afterReplay: committed,
      otherContents: ['另一个消息的尾部', '另一个part的尾部'],
      otherCommittedFacts: [{ content: otherCommit.content, commit_ref: otherCommit.commit_ref }],
    });
  }
  assert.deepEqual(correctedObservations, expectedCorrections);
});

test('a block that cannot become a surface keeps its reason beside the step', async (t) => {
  const { sockets } = environment(t);
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  open(socket);
  socket.receive(committedPart('step-4', 4, '```shenko-ui\n{不是合法文档}\n```'));
  const failure = {
    schema_version: 1,
    type: 'document_error',
    source_step_id: 'step-4',
    source_commit: 'ledger/4',
    reason: 'SEMANTIC_DOCUMENT_INVALID: 未知节点 kind',
  };
  socket.receive(failure);
  // Replay repeats the same failure fact; it is not a second failure and must
  // not produce a duplicate entry.
  socket.receive(failure);
  const children = timelineNode(controller).children;
  assert.deepEqual(children.map((child) => child.kind), ['subject_part', 'document_error']);
  assert.equal(children[1].props.error.reason, failure.reason);
  assert.equal(children[1].props.error.source_step_id, 'step-4');
  assert.equal(children[1].props.error.source_commit, 'ledger/4');
  assert.deepEqual(
    timelineNode(controller).props.entries.map((entry) => entry.kind),
    ['subject_part', 'document_error'],
  );
});

test('opening an HTML work reads its raw content and reveals its revision-bound details', async (t) => {
  const { sockets } = environment(t);
  const artifactId = 'html-work';
  const html = '<!doctype html><h1>作品与 emoji 🌲</h1>';
  const work = { artifact_id: artifactId, title: 'A page', mime: 'text/html', revision: 4 };
  const olderCandidate = `blake3:${'a'.repeat(64)}`;
  const latestCandidate = `blake3:${'b'.repeat(64)}`;
  const published = [];
  const rollbacks = [];
  const json = (value) => new Response(JSON.stringify(value), { headers: { 'Content-Type': 'application/json' } });
  globalThis.fetch = async (path, options) => {
    if (path === '/api/self') return json({ subject_id: 'fixture-subject' });
    if (path === '/api/playground') return json({ available: true, artifacts: [work], roots: [[artifactId, '/owned/work/root', 'blake3:root-identity']] });
    if (path === `/playground/${artifactId}/manifest`) return json({ record: { title: work.title, record_revision: 9, candidate_manifest_refs: [{ digest: olderCandidate }, { digest: latestCandidate }] } });
    // 版本列表读到新修订时，面板内容仍停在 r4。
    if (path === `/playground/${artifactId}/versions`) return json({ ok: true, revisions: [1, 4, 5] });
    if (path === `/playground/${artifactId}/rollback`) {
      rollbacks.push(JSON.parse(options.body));
      return json({ ok: true });
    }
    if (path === `/playground/${artifactId}`) return new Response(html, { headers: { 'Content-Type': 'text/html', 'X-Artifact-Revision': '4' } });
    if (path === `/playground/${artifactId}/publish`) {
      published.push(JSON.parse(options.body));
      return json({ ok: true });
    }
    return new Response('not found', { status: 404 });
  };
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  open(sockets[0]);
  intent(controller, `work.${artifactId}`, `work.open.${artifactId}`);
  await setImmediate();
  const panel = controller.projection().nodes.find((node) => node.node_id === 'context');
  assert.equal(panel.props.work?.content, html);
  assert.equal(panel.props.work?.revision, 4);
  assert.deepEqual(panel.props.work?.revisions, [1, 4, 5]);
  assert.equal(panel.props.work_error, false);
  assert.equal(panel.props.open, true);
  const playground = controller.projection().nodes.find((node) => node.props.playground)?.props.playground;
  assert.deepEqual(playground?.roots, [{ artifact_id: artifactId, root: '/owned/work/root', identity: 'blake3:root-identity' }]);
  intent(controller, 'context', `work.publish.${artifactId}`);
  await setImmediate();
  assert.deepEqual(published.map(({ manifest_digest, revision }) => ({ manifest_digest, revision })), [{ manifest_digest: latestCandidate, revision: 4 }]);
  intent(controller, 'context', `work.rollback.${artifactId}`);
  intent(controller, 'context', `work.rollback.${artifactId}`);
  await setImmediate();
  assert.equal(rollbacks.length, 2);
  assert.ok(rollbacks[0].request_id);
  assert.deepEqual(rollbacks[0], { revision: 1, expected_revision: 4, request_id: rollbacks[0].request_id });
  assert.deepEqual(rollbacks[1], rollbacks[0]);
});

function historicalInput(seq, stepId) {
  const id = `history-${seq}`;
  return {
    payload: { schema_version: 2, type: 'submit', submission_id: id, message_id: `message-${seq}`,
      subject_id: 'fixture-subject', mode: 'append', content: `原始输入 ${seq}`, attachment_refs: [] },
    created_at: '2026-01-01T00:00:00.000000000Z', accepted_seq: seq,
    view: { schema_version: 2, type: 'submission_view', submission_id: id, result: 'found',
      stage: 'committed', event_id: `event-${seq}`, accepted_commit: `ledger/${seq}`,
      selected_step_id: stepId, committed_at: `ledger/${seq + 1}` },
  };
}

test('replayed replies keep local ledger order ahead of newer unselected owner inputs', async (t) => {
  const { sockets } = environment(t);
  const older = historicalInput(3, 'old-step');
  const pending = historicalInput(12);
  pending.view.stage = 'accepted';
  delete pending.view.committed_at;
  // Admission order remains authoritative even when browser clocks differ.
  pending.created_at = '2025-01-01T00:00:00Z';
  const json = (value) => new Response(JSON.stringify(value));
  globalThis.fetch = async (path) => json(path === '/api/self' ? { subject_id: 'fixture-subject' }
    : String(path).startsWith('/api/submissions?') ? {
      available: true, subject_id: 'fixture-subject', total: 2,
      items: [pending, older], has_older: false, next_before: null,
    } : {});
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  open(socket);
  await setImmediate();
  socket.receive({ ...committedPart('old-step', 10, '原先已提交的回复'),
    commit_ref: 'foreign-source/700', observed_at: '2099-01-01T00:00:00Z' });
  const direct = () => collectThreads({ projection: controller.projection(), tasks: [], conversations: [] })[0];
  assert.deepEqual(direct().messages.map((message) => message.text),
    ['原始输入 3', '原先已提交的回复', '原始输入 12']);
  assert.equal(direct().messages.find((message) => message.text === '原先已提交的回复').at, undefined,
    'a replay arrival in 2099 is not a historical message timestamp');
  assert.equal(direct().updated_at, pending.created_at);

  intent(controller, 'composer', 'composer.draft', { value: '本页新发送的输入' });
  intent(controller, 'composer', 'composer.append');
  const input = socket.sent.find((message) => message.type === 'submit');
  view(socket, input, 'accepted', { accepted_commit: 'ledger/14' });
  assert.deepEqual(direct().messages.map((message) => message.text),
    ['原始输入 3', '原先已提交的回复', '原始输入 12', '本页新发送的输入']);
});

test('queried historical inputs stay outside the browser outbox until an explicit retry', async (t) => {
  const { storage, sockets } = environment(t);
  const historical = historicalInput(30);
  historical.view.stage = 'accepted';
  delete historical.view.committed_at;
  const json = (value) => new Response(JSON.stringify(value));
  globalThis.fetch = async (path) => json(path === '/api/self' ? { subject_id: 'fixture-subject' }
    : String(path).startsWith('/api/submissions?') ? {
      available: true, subject_id: 'fixture-subject', total: 1,
      items: [historical], has_older: false, next_before: null,
    } : {});
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  open(socket);
  await setImmediate();
  intent(controller, 'composer', 'composer.draft', { value: '本机尚待处理的输入' });
  intent(controller, 'composer', 'composer.append');
  const local = socket.sent.find((message) => message.type === 'submit');
  t.mock.timers.tick(2000);
  assert.ok(socket.sent.some((message) => message.type === 'query_submission'
    && message.submission_id === historical.payload.submission_id));
  socket.receive({ ...historical.view, send_epoch: 0 });
  view(socket, local, 'accepted');
  assert.equal(storage.has('shenko.submission.v2.history-30'), false);
  assert.ok(storage.has(`shenko.submission.v2.${local.submission_id}`));
  assert.equal(socket.sent.filter((message) => message.type === 'submit').length, 1);
  socket.receive({ schema_version: 2, type: 'submission_view', result: 'not_admitted',
    submission_id: historical.payload.submission_id, send_epoch: 0 });
  assert.equal(controller.projection().nodes.find((node) => node.node_id === 'composer').props.draft, '');
  assert.equal(storage.has('shenko.submission.v2.history-30'), false);
  const row = timelineNode(controller).children.find((entry) => entry.node_id === 'submission.history-30');
  intent(controller, row.node_id, row.props.retry_action);
  assert.equal(socket.sent.filter((message) => message.type === 'submit').length, 2);
  assert.deepEqual(socket.sent.filter((message) => message.type === 'submit').at(-1), historical.payload);
  assert.deepEqual(socket.persistedAtSend.at(-1).payload, historical.payload);
});

test('reopened owner history pairs each reply, loads earlier pages and keeps copy actions independent', async (t) => {
  const { storage, sockets } = environment(t);
  const copied = [];
  const originalNavigator = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
  Object.defineProperty(globalThis, 'navigator', { configurable: true,
    value: { clipboard: { writeText: async (text) => copied.push(text) } } });
  t.after(() => {
    if (originalNavigator) Object.defineProperty(globalThis, 'navigator', originalNavigator);
    else delete globalThis.navigator;
  });
  const requests = [];
  const json = (value) => new Response(JSON.stringify(value));
  globalThis.fetch = async (path) => {
    if (path === '/api/self') return json({ subject_id: 'fixture-subject' });
    if (String(path).startsWith('/api/submissions?')) {
      requests.push(String(path));
      const before = new URL(String(path), 'http://fixture.invalid').searchParams.get('before_seq');
      return json({ available: true, subject_id: 'fixture-subject', total: 2,
        items: [historicalInput(before ? 4 : 20, before ? 'step-4' : 'step-20')],
        has_older: !before, next_before: before ? null : { seq: 20, submission_id: 'history-20' } });
    }
    return json({});
  };
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  open(socket);
  await setImmediate();
  socket.receive(committedPart('step-4', 4, '较早的真实回复'));
  socket.receive(committedPart('step-20', 20, '较后的真实回复'));
  let direct = collectThreads({ projection: controller.projection(), tasks: [], conversations: [] })[0];
  assert.equal(direct.messages.find((message) => message.from.role === 'owner').text, '原始输入 20');
  assert.deepEqual(direct.messages.filter((message) => message.kind === 'message').map((message) => message.text),
    ['原始输入 20', '较后的真实回复']);
  assert.equal(timelineNode(controller).props.submission_history.has_older, true);
  intent(controller, 'timeline', 'submissions.load_older');
  await setImmediate();
  direct = collectThreads({ projection: controller.projection(), tasks: [], conversations: [] })[0];
  assert.deepEqual(direct.messages.map((message) => message.text),
    ['原始输入 4', '较早的真实回复', '原始输入 20', '较后的真实回复']);
  assert.equal(timelineNode(controller).props.submission_history.has_older, false);
  const entries = timelineNode(controller).children;
  assert.equal(new Set(entries.map((entry) => entry.node_id)).size, 4);
  const replies = entries.filter((entry) => entry.kind === 'subject_part');
  for (const reply of replies) intent(controller, reply.node_id, reply.action_refs[0]);
  await setImmediate();
  assert.deepEqual(copied, ['较早的真实回复', '较后的真实回复']);
  assert.equal([...storage.keys()].some((key) => key.startsWith('shenko.submission.v2.')), false);
  assert.equal(socket.sent.some((message) => message.type === 'submit'), false);
  const count = requests.length;
  intent(controller, 'timeline', 'submissions.load_older');
  await setImmediate();
  assert.equal(requests.length, count, 'a complete history issues no next-page request');
  controller.dispose();
  const reopened = createLiveController();
  t.after(() => reopened.dispose());
  await setImmediate();
  const restored = timelineNode(reopened).children.find((entry) => entry.kind === 'user_submission').props.submission;
  assert.equal(restored.payload.submission_id, 'history-20');
  assert.equal(restored.selected_step_id, 'step-20');
  assert.equal(restored.receipt, 'committed');
});

test('a committed reply cannot use an earlier history snapshot to claim independent thought', async (t) => {
  const { sockets } = environment(t);
  const pages = [];
  const json = (value) => new Response(JSON.stringify(value));
  globalThis.fetch = async (path) => {
    if (path === '/api/self') return json({ subject_id: 'fixture-subject' });
    if (String(path).startsWith('/api/submissions?')) {
      return new Promise((resolve) => pages.push(resolve));
    }
    return json({});
  };
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  open(socket);
  await setImmediate();
  const reply = committedPart('step-99', 99, '新输入的真实回复');
  socket.receive(reply);
  t.mock.timers.tick(600);
  const olderView = historicalInput(30);
  olderView.view.stage = 'accepted';
  delete olderView.view.selected_step_id;
  delete olderView.view.committed_at;
  const page = (row) => json({ available: true, subject_id: 'fixture-subject', total: 1,
    items: [row], has_older: false, next_before: null });
  pages[0](page(olderView));
  await setImmediate();
  assert.equal(pages.length, 2, 'the latest refresh remains owed after the in-flight page');
  assert.equal(timelineNode(controller).props.submission_history.stale, true);
  const direct = () => collectThreads({ projection: controller.projection(), tasks: [], conversations: [] })[0];
  assert.equal(direct().messages.some((message) => message.text.includes('独自思考')), false);
  pages[1](page(historicalInput(30, 'step-99')));
  await setImmediate();
  assert.equal(timelineNode(controller).props.submission_history.stale, false);
  assert.deepEqual(direct().messages.filter((message) => message.kind === 'message').map((message) => message.text),
    ['原始输入 30', '新输入的真实回复']);
  socket.receive(reply);
  t.mock.timers.tick(600);
  await setImmediate();
  assert.equal(pages.length, 2, 'replay of an already committed identity does not invalidate history');
  assert.equal(timelineNode(controller).props.submission_history.stale, false);
  socket.receive(committedPart('step-100', 100, '下一轮回复'));
  t.mock.timers.tick(600);
  await setImmediate();
  pages[2](new Response('history unavailable', { status: 503 }));
  await setImmediate();
  assert.match(timelineNode(controller).props.submission_history.error, /503/);
  assert.equal(timelineNode(controller).props.submission_history.loading, false);
  t.mock.timers.tick(600);
  await setImmediate();
  assert.equal(pages.length, 3, 'a failed history request keeps its error instead of retrying itself');
});

test('unavailable and invalid history pages preserve both admitted and pending inputs', async (t) => {
  const { sockets } = environment(t);
  let phase = 'first';
  const requests = [];
  const json = (value) => new Response(JSON.stringify(value));
  globalThis.fetch = async (path) => {
    if (path === '/api/self') return json({ subject_id: 'fixture-subject' });
    if (String(path).startsWith('/api/submissions?')) {
      requests.push(String(path));
      if (phase === 'unavailable') return json({ available: false, items: [], note: 'storage unavailable' });
      return json({ available: true, subject_id: 'fixture-subject', total: 2,
        items: [historicalInput(phase === 'invalid' ? 40 : 30, 'step-30')],
        has_older: true, next_before: { seq: phase === 'invalid' ? 40 : 30,
          submission_id: phase === 'invalid' ? 'history-40' : 'history-30' } });
    }
    return json({});
  };
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  open(socket);
  await setImmediate();
  intent(controller, 'composer', 'composer.draft', { value: '尚未收到回执的原输入' });
  intent(controller, 'composer', 'composer.append');
  const pendingId = socket.sent.find((message) => message.type === 'submit').submission_id;
  const original = () => timelineNode(controller).children.filter((entry) => entry.kind === 'user_submission');
  const saved = original().find((entry) => entry.props.submission.payload.submission_id === pendingId).props.submission.receipt;
  for (phase of ['unavailable', 'invalid']) {
    intent(controller, 'timeline', 'submissions.load_older');
    await setImmediate();
    assert.deepEqual(new Set(original().map((entry) => entry.props.submission.payload.submission_id)),
      new Set(['history-30', pendingId]));
    assert.equal(original().find((entry) => entry.props.submission.payload.submission_id === pendingId).props.submission.receipt, saved);
    assert.deepEqual(timelineNode(controller).props.submission_history.next_before,
      { seq: 30, submission_id: 'history-30' });
    assert.ok(timelineNode(controller).props.submission_history.error);
  }
  assert.ok(requests.slice(-2).every((path) => path.includes('before_seq=30') && path.includes('before_id=history-30')));
  assert.equal(socket.sent.filter((message) => message.type === 'submit').length, 1);
});

test('history pages sharing one import commit retain every ID in SQLite binary order', async (t) => {
  const { storage, sockets } = environment(t);
  const ids = ['same-\u{10000}', 'same-\ue000', 'same-a'];
  const rows = ids.map((id) => {
    const row = historicalInput(50);
    row.payload.submission_id = id;
    row.payload.message_id = `message-${id}`;
    row.payload.content = `原始输入 ${id}`;
    row.view = { ...row.view, submission_id: id, stage: 'accepted' };
    delete row.view.committed_at;
    return row;
  });
  const requests = [];
  const json = (value) => new Response(JSON.stringify(value));
  globalThis.fetch = async (path) => {
    if (path === '/api/self') return json({ subject_id: 'fixture-subject' });
    if (!String(path).startsWith('/api/submissions?')) return json({});
    const query = new URL(String(path), 'http://fixture.invalid').searchParams;
    requests.push(query);
    const earlier = query.has('before_id');
    return json({ available: true, subject_id: 'fixture-subject', total: 3,
      items: earlier ? rows.slice(2) : rows.slice(0, 2), has_older: !earlier,
      next_before: earlier ? null : { seq: 50, submission_id: ids[1] } });
  };
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  open(socket);
  await setImmediate();
  assert.equal(timelineNode(controller).props.submission_history.error, undefined);
  intent(controller, 'timeline', 'submissions.load_older');
  await setImmediate();
  assert.deepEqual(timelineNode(controller).children.filter((entry) => entry.kind === 'user_submission')
    .map((entry) => entry.props.submission.payload.submission_id), [...ids].reverse());
  assert.equal(requests.at(-1).get('before_seq'), '50');
  assert.equal(requests.at(-1).get('before_id'), ids[1]);
  assert.equal(timelineNode(controller).props.submission_history.has_older, false);
  assert.equal([...storage.keys()].some((key) => key.startsWith('shenko.submission.v2.')), false);
  assert.equal(socket.sent.some((message) => message.type === 'submit'), false);
});

const editAttachment = {
  digest: `blake3:${'a'.repeat(64)}`, name: 'admitted.txt', media_type: 'text/plain', bytes: 7,
};

async function editableFixture(t, history) {
  const env = environment(t);
  if (history) {
    const fetch = globalThis.fetch;
    globalThis.fetch = async (path, options) => String(path).startsWith('/api/submissions?')
      ? new Response(JSON.stringify({ available: true, subject_id: 'fixture-subject',
        total: history.length, items: history, has_older: false, next_before: null }))
      : fetch(path, options);
  }
  const original = { schema_version: 2, type: 'submit', mode: 'append',
    submission_id: 'edit-original', message_id: 'edit-message', subject_id: 'fixture-subject',
    content: 'Original admitted input', attachment_refs: [editAttachment] };
  env.storage.set(`shenko.submission.v2.${original.submission_id}`, JSON.stringify({
    payload: original, created_at: '2026-11-19T00:00:00Z', receipt: 'accepted', send_epoch: 1,
  }));
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = env.sockets[0];
  openEditable(socket);
  view(socket, original, 'accepted');
  return { ...env, controller, socket, original };
}

function openEditable(socket) {
  socket.open();
  socket.receive({ schema_version: 2, type: 'hello', capabilities: {
    append: true, withdraw: true, attachments: true, durable_input_receipts: true, committed_replay: true,
  } });
}

function editRow(controller) {
  return timelineNode(controller).children.find((row) => row.node_id === 'submission.edit-original');
}

function chooseEdit(controller) {
  const row = editRow(controller);
  intent(controller, row.node_id, row.props.edit_action);
}

function composer(controller) {
  return controller.projection().nodes.find((node) => node.node_id === 'composer').props;
}

test('an edit changes nothing until it is sent, then withdraws the original and sends one new message', async (t) => {
  const { controller, socket, original, storage } = await editableFixture(t);
  intent(controller, 'composer', 'composer.draft', { value: 'Another draft' });
  chooseEdit(controller);
  assert.equal(composer(controller).draft, original.content);
  assert.deepEqual(composer(controller).attachments.map((item) => item.ref), original.attachment_refs);
  intent(controller, 'composer', 'composer.cancel_edit');
  assert.equal(composer(controller).draft, 'Another draft', 'leaving the edit gives the draft back');
  assert.equal(socket.sent.some((message) => ['withdraw', 'submit'].includes(message.type)), false);

  chooseEdit(controller);
  intent(controller, 'composer', 'composer.draft', { value: 'Edited content' });
  view(socket, original, 'selected', { selected_step_id: 'step-1' });
  assert.equal(composer(controller).editing.late, true, 'the owner is told that the original was read');
  intent(controller, 'composer', 'composer.append');
  const [withdraw, submit, ...rest] = socket.sent.filter((message) => ['withdraw', 'submit'].includes(message.type));
  assert.equal(rest.length, 0);
  assert.equal(withdraw.submission_id, original.submission_id);
  assert.equal(submit.content, 'Edited content');
  assert.deepEqual(submit.attachment_refs, original.attachment_refs);
  assert.notEqual(submit.submission_id, original.submission_id);
  assert.equal(composer(controller).draft, 'Another draft');
  assert.deepEqual(JSON.parse(storage.get(`shenko.submission.v2.${submit.submission_id}`)).replaces,
    { submission_id: original.submission_id, cancel_id: withdraw.cancel_id });
});

test('a message written offline goes out once on reconnect; an older page waits for the owner', async (t) => {
  const { controller, sockets, socket, storage } = await editableFixture(t);
  socket.close();
  intent(controller, 'composer', 'composer.draft', { value: 'Written offline' });
  intent(controller, 'composer', 'composer.append');
  assert.equal(composer(controller).draft, '');
  t.mock.timers.tick(60_000);
  const next = sockets.at(-1);
  openEditable(next);
  const [sent, ...rest] = next.sent.filter((message) => message.type === 'submit');
  assert.equal(sent.content, 'Written offline');
  assert.equal(rest.length, 0);
  const absent = (target, send_epoch) => target.receive({ schema_version: 2, type: 'submission_view',
    result: 'not_admitted', submission_id: sent.submission_id, send_epoch });
  absent(next, 1);
  assert.deepEqual(next.sent.filter((message) => message.type === 'submit').map((message) => message.submission_id),
    [sent.submission_id, sent.submission_id], 'a proven absence is sent again under the same ID');
  controller.dispose();

  const reopened = createLiveController();
  t.after(() => reopened.dispose());
  await setImmediate();
  const later = sockets.at(-1);
  openEditable(later);
  absent(later, 2);
  assert.equal(later.sent.some((message) => message.type === 'submit'), false);
  const row = timelineNode(reopened).children.find((node) => node.node_id === `submission.${sent.submission_id}`);
  assert.equal(row.props.submission.receipt, 'failed');
  assert.ok(row.props.retry_action);
  intent(reopened, row.node_id, row.props.discard_action);
  assert.equal(storage.has(`shenko.submission.v2.${sent.submission_id}`), false);
});

test('a socket the server closes right after opening keeps backing off', async (t) => {
  const { sockets } = environment(t);
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  open(sockets[0]);
  sockets[0].close();
  t.mock.timers.tick(1000);
  assert.equal(sockets.length, 2, 'the first retry waits one second');
  open(sockets[1]);
  sockets[1].close();
  t.mock.timers.tick(1000);
  assert.equal(sockets.length, 2, 'an open that the server ends at once does not reset the backoff');
  t.mock.timers.tick(1000);
  assert.equal(sockets.length, 3);
  open(sockets[2]);
  t.mock.timers.tick(30_000);
  sockets[2].close();
  t.mock.timers.tick(1000);
  assert.equal(sockets.length, 4, 'a connection that stayed up resets the backoff');
});

test('first screen seeds committed replies and shows the quiet line only after replay catches up', async (t) => {
  const { sockets } = environment(t);
  const json = (value) => new Response(JSON.stringify(value));
  const withFacts = (seq, stepId, stepNo, text) => {
    const row = historicalInput(seq, stepId);
    row.view.selected_step_commit_ref = `ledger/${stepNo}`;
    row.view.selected_step_commit_seq = stepNo;
    row.view.selected_step_no = stepNo;
    row.view.selected_step_committed_at = '2026-01-02T00:00:00Z';
    row.view.selected_step_text = text;
    return row;
  };
  const admitted = withFacts(5, 'step-10', 10, '十号步的回复');
  const unselected = historicalInput(14);
  unselected.view.stage = 'accepted';
  delete unselected.view.selected_step_id;
  delete unselected.view.committed_at;
  globalThis.fetch = async (path) => json(path === '/api/self' ? { subject_id: 'fixture-subject' }
    : String(path).startsWith('/api/submissions?') ? {
      available: true, subject_id: 'fixture-subject', total: 2,
      items: [unselected, admitted], has_older: false, next_before: null,
    } : {});
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  open(socket);
  // The independent round reaches the replay lane before the history page is
  // applied, so the snapshot is not stale when the quiet count is read.
  socket.receive(committedPart('step-12', 12, '独立轮次的正文'));
  await setImmediate();
  const direct = () => collectThreads({ projection: controller.projection(), tasks: [], conversations: [] })[0];
  // Input 5's reply is committed in the Store but its step has not reached
  // the replay lane yet: the first screen must still show both sides, seeded
  // from receipt facts. The un-replayed independent run is Unknown, not a
  // count, so no quiet line appears and nothing jumps from it later.
  assert.deepEqual(direct().messages.map((message) => message.text),
    ['原始输入 5', '十号步的回复', '原始输入 14']);
  assert.equal(direct().messages.some((message) => message.kind === 'system'), false);
  socket.receive({ schema_version: 2, type: 'replay_caught_up' });
  // The replay of the seeded identity is absorbed by its wire identity: no
  // duplicate bubble. The quiet line lands at its own chronological position
  // with the true count.
  socket.receive(committedPart('step-10', 10, '十号步的回复'));
  assert.deepEqual(direct().messages.map((message) => [message.kind, message.text]), [
    ['message', '原始输入 5'],
    ['message', '十号步的回复'],
    ['system', 'Subject thought independently for one round'],
    ['message', '原始输入 14'],
  ]);
});

test('a server without durable replay shows the quiet count as soon as hello lands', async (t) => {
  const { sockets } = environment(t);
  const json = (value) => new Response(JSON.stringify(value));
  const withFacts = (seq, stepId, stepNo, text) => {
    const row = historicalInput(seq, stepId);
    row.view.selected_step_commit_ref = `ledger/${stepNo}`;
    row.view.selected_step_commit_seq = stepNo;
    row.view.selected_step_no = stepNo;
    row.view.selected_step_committed_at = '2026-01-02T00:00:00Z';
    row.view.selected_step_text = text;
    return row;
  };
  const admitted = withFacts(5, 'step-10', 10, '十号步的回复');
  const unselected = historicalInput(14);
  unselected.view.stage = 'accepted';
  delete unselected.view.selected_step_id;
  delete unselected.view.committed_at;
  globalThis.fetch = async (path) => json(path === '/api/self' ? { subject_id: 'fixture-subject' }
    : String(path).startsWith('/api/submissions?') ? {
      available: true, subject_id: 'fixture-subject', total: 2,
      items: [unselected, admitted], has_older: false, next_before: null,
    } : {});
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  socket.open();
  // A server without a store/subject announces no durable replay and never
  // sends replay_caught_up: treating caught-up as Unknown there would hide
  // the quiet line forever, so hello alone completes the history.
  socket.receive({
    schema_version: 2, type: 'hello',
    capabilities: { append: true, durable_input_receipts: true, committed_replay: false },
  });
  // The independent round reaches the lane before the history page is
  // applied, so the snapshot is not stale when the quiet count is read.
  socket.receive(committedPart('step-12', 12, '独立轮次的正文'));
  await setImmediate();
  const direct = () => collectThreads({ projection: controller.projection(), tasks: [], conversations: [] })[0];
  assert.deepEqual(direct().messages.map((message) => [message.kind, message.text]), [
    ['message', '原始输入 5'],
    ['message', '十号步的回复'],
    ['system', 'Subject thought independently for one round'],
    ['message', '原始输入 14'],
  ]);
});

test('entries without a ledger position keep a total order instead of NaN-arbitrary sorting', async (t) => {
  const { sockets } = environment(t);
  globalThis.fetch = async (path) => new Response(JSON.stringify(
    path === '/api/self' ? { subject_id: 'fixture-subject' } : {}));
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const socket = sockets[0];
  socket.open();
  socket.receive({
    schema_version: 2, type: 'hello',
    capabilities: { append: true, durable_input_receipts: true, committed_replay: true, streaming: true },
  });
  await setImmediate();
  intent(controller, 'composer', 'composer.draft', { value: '尚无回执的输入' });
  intent(controller, 'composer', 'composer.append');
  const liveStreamChunk = (messageId, extra) => ({
    schema_version: 2, type: 'stream_part', role: 'subject',
    content: '流式正文', message_id: messageId, part_id: 'text/0',
    part_revision: `stream-rev-${messageId}`, chunk_seq: 0, terminal: false,
    committed_only: true, step: 19, step_id: messageId,
    commit_ref: `ledger/stream-${messageId}`, stream_id: `stream-${messageId}`,
    request_id: `req-${messageId}`, attempt_id: `att-${messageId}`,
    ...extra,
  });
  socket.receive(liveStreamChunk('step-19', { recorded_at: '2026-01-01T00:00:00Z' }));
  socket.receive(liveStreamChunk('step-20'));
  socket.receive(liveStreamChunk('step-21'));
  // A stream part with its own clock precedes the pending attempt's clock;
  // attempts with a clock precede ones without; the two clock-less streams
  // keep arrival order. The old comparator returned NaN for every pair here,
  // leaving the order arbitrary.
  assert.deepEqual(timelineNode(controller).props.entries.map((entry) => [
    entry.kind,
    entry.kind === 'subject_part' ? entry.props.part.message_id : 'pending',
  ]), [
    ['subject_part', 'step-19'],
    ['user_submission', 'pending'],
    ['subject_part', 'step-20'],
    ['subject_part', 'step-21'],
  ]);
});

test('a reconnect continues after the last complete step and restarts for another process', async (t) => {
  const { sockets } = environment(t);
  document.documentElement.dataset.timelineScope = 'fixture-subject/branch-a';
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const hello = { type: 'hello', subject_id: 'fixture-subject', branch_id: 'branch-a', replay_epoch: 'process-1',
    capabilities: { committed_replay: true } };
  const query = (socket) => Object.fromEntries(new URL(socket.url).searchParams);
  const reconnect = () => { sockets.at(-1).close(); t.mock.timers.tick(20_000); return sockets.at(-1); };
  assert.deepEqual(query(sockets[0]), {});
  sockets[0].open();
  sockets[0].receive(hello);
  sockets[0].receive(committedPart('step-1', 1, 'one'));
  sockets[0].receive(committedPart('step-2', 2, 'two'));
  // The documents of step-2 may still be on the way, so step-2 is asked for again.
  const second = reconnect();
  assert.deepEqual(query(second), { branch: 'branch-a', epoch: 'process-1', after_seq: '1', after_step: 'step-1' });
  second.open();
  second.receive(hello);
  second.receive(committedPart('step-2', 2, 'two'));
  assert.equal(timelineNode(controller).children.filter((row) => row.kind === 'subject_part').length, 2);
  assert.equal(query(reconnect()).after_step, 'step-1');
  sockets.at(-1).open();
  sockets.at(-1).receive({ ...hello, replay_epoch: 'process-2' });
  assert.deepEqual(query(reconnect()), {});
});

test('the timeline opens at the newest page and adds older pages above it without a gap', async (t) => {
  const { sockets } = environment(t);
  document.documentElement.dataset.timelineScope = 'fixture-subject/branch-a';
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  const at = (step) => ({ seq: step, step_no: step, step_id: `step-${step}` });
  const hello = (timeline) => ({ type: 'hello', subject_id: 'fixture-subject', branch_id: 'branch-a',
    replay_epoch: 'process-1', capabilities: { committed_replay: true }, timeline });
  const steps = () => {
    const { entries, window_start } = timelineNode(controller).props;
    return entries.slice(window_start).filter((row) => row.kind === 'subject_part').map((row) => row.props.part.step);
  };
  const window = () => timelineNode(controller).props.window;
  const asked = (socket) => socket.sent.filter((row) => row.type === 'timeline_before');
  const [socket] = sockets;
  socket.open();
  socket.receive(hello({ resumed: false, floor: at(8) }));
  // A reply that came with its receipt is older than the window: the chat has it, the transcript waits.
  for (const step of [3, 8, 9]) socket.receive(committedPart(`step-${step}`, step, `text ${step}`));
  assert.deepEqual(steps(), [8, 9]);
  assert.equal(timelineNode(controller).props.entries.filter((row) => row.kind === 'subject_part').length, 3);
  const { new_count } = timelineNode(controller).props;
  intent(controller, 'timeline', 'timeline.load_older');
  intent(controller, 'timeline', 'timeline.load_older');
  assert.deepEqual(asked(socket).map((row) => row.before), [at(8)]);
  const page = { schema_version: 2, type: 'timeline_page', before: at(8), floor: at(3),
    items: [3, 4, 5, 6, 7].map((step) => committedPart(`step-${step}`, step, `text ${step}`)) };
  socket.receive(page);
  assert.deepEqual(steps(), [3, 4, 5, 6, 7, 8, 9]);
  assert.deepEqual(window(), { floor: at(3), loading: false });
  assert.equal(timelineNode(controller).props.new_count, new_count);
  // The same page again, and one for another place, change nothing.
  socket.receive(page);
  assert.equal(steps().length, 7);
  // A page lost with its connection can be asked for again on the next one.
  intent(controller, 'timeline', 'timeline.load_older');
  assert.equal(window().loading, true);
  socket.close();
  assert.equal(window().loading, false);
  t.mock.timers.tick(20_000);
  const next = sockets.at(-1);
  next.open();
  next.receive(hello({ resumed: true, floor: null }));
  assert.deepEqual(window().floor, at(3));
  intent(controller, 'timeline', 'timeline.load_older');
  next.receive({ schema_version: 2, type: 'timeline_page', before: at(3), floor: null,
    items: [1, 2].map((step) => committedPart(`step-${step}`, step, `text ${step}`)) });
  assert.deepEqual(steps(), [1, 2, 3, 4, 5, 6, 7, 8, 9]);
  assert.equal(window().floor, undefined);
});

test('断线、任务读取失败与部分页面保留委派，重连补读并在主体切换时隔离', async (t) => {
  const { sockets } = environment(t);
  const original = globalThis.fetch;
  const root = { task_id: 'root', role: 'subject_root', kind: 'subject', state: 'running' };
  const child = { task_id: 'camera', role: 'delegation', kind: 'model.child', parent_task_id: root.task_id, state: 'planned', name: '截图员' };
  const tool = { task_id: 'capture', role: 'tool', parent_task_id: child.task_id, kind: 'browser', state: 'running' };
  const inspectOnly = { task_id: 'notes', role: 'delegation', kind: 'context.notebook', parent_task_id: root.task_id, state: 'terminal' };
  let subject = 'fixture-subject';
  let page = [root, child, tool];
  let complete;
  let selfReads = 0;
  globalThis.fetch = async (path) => {
    if (path === '/api/self') { selfReads++; return { ok: true, json: async () => ({ subject_id: subject }) }; }
    if (path !== '/api/tasks') return original(path);
    if (page === undefined) throw new Error('offline');
    return { ok: true, json: async () => ({ available: page !== null, subject_id: subject, items: page ?? [], delegations_complete: complete }) };
  };
  const controller = createLiveController();
  t.after(() => controller.dispose());
  const tasks = () => controller.projection().nodes.find(node => node.node_id === 'tasks').props;
  const threads = () => collectThreads({ projection: controller.projection(), tasks: tasks().data?.items ?? [],
    conversations: [] }).filter(thread => thread.kind === 'delegation');
  const hello = () => {
    sockets.at(-1).open();
    sockets.at(-1).receive({ schema_version: 2, type: 'hello', subject_id: subject, branch_id: 'branch' });
  };
  hello();
  await setImmediate();
  assert.deepEqual(threads().map(thread => thread.id), ['delegation:camera']);
  assert.equal(threads()[0].active, true);
  const before = tasks().data;
  page = undefined;
  t.mock.timers.tick(2500);
  await setImmediate();
  assert.equal(tasks().error, true);
  assert.equal(tasks().data, before);
  page = null;
  t.mock.timers.tick(5000);
  await setImmediate();
  assert.equal(tasks().data, before);
  for (const partial of [[root], [child]]) {
    page = partial;
    t.mock.timers.tick(5000);
    await setImmediate();
    assert.equal(tasks().data, before, '缺委派或缺父节点时保留整棵树');
    assert.equal(tasks().error, true);
    assert.deepEqual(threads().map(thread => thread.id), ['delegation:camera']);
  }
  sockets[0].close();
  const reads = selfReads;
  t.mock.timers.tick(1500);
  const waiting = { ...child, state: 'awaiting_model' };
  page = [waiting, root, inspectOnly];
  hello();
  await setImmediate();
  assert.ok(selfReads > reads);
  assert.equal(tasks().error, false);
  const restored = tasks().data;
  assert.deepEqual(restored.items.map(task => task.task_id), ['camera', 'root', 'notes']);
  assert.equal(restored.items[0].state, 'awaiting_model');
  assert.deepEqual(threads().map(thread => thread.id), ['delegation:camera']);
  assert.equal(threads()[0].active, true);
  page = [waiting, root];
  t.mock.timers.tick(2500);
  await setImmediate();
  assert.equal(tasks().data, restored, '部分响应也不能撤下仅在 Inspect 可见的委派');
  assert.equal(tasks().error, true);
  complete = true;
  page = [{ ...child, state: 'terminal', terminal_at: '2026-12-26T06:00:00Z' }, root];
  t.mock.timers.tick(5000);
  await setImmediate();
  assert.equal(tasks().error, false);
  assert.deepEqual(tasks().data.items.map(task => task.task_id), ['camera', 'root']);
  assert.equal(threads()[0].id, 'delegation:camera');
  assert.equal(threads()[0].active, false);
  assert.equal(threads()[0].updated_at, page[0].terminal_at);
  subject = 'another';
  page = [];
  sockets.at(-1).close();
  t.mock.timers.tick(3000);
  hello();
  assert.deepEqual(threads(), []);
  await setImmediate();
  assert.deepEqual(tasks().data.items, []);
});

test('change notices share one read per view and only a moved work reloads the works list', async (t) => {
  const { sockets } = environment(t);
  const requests = [];
  globalThis.fetch = (path) => new Promise((resolve) => {
    requests.push({ path, answer: (body) => resolve({ ok: true, json: async () => body }) });
  });
  const reads = (path) => requests.filter((request) => request.path === path);
  const works = { available: true, artifacts: [], roots: [], namespaces: [{ namespace: 'ui' }] };
  const controller = createLiveController();
  t.after(() => controller.dispose());
  open(sockets[0]);
  const changed = { schema_version: 2, type: 'tasks_changed', works_revision: 7 };
  for (let index = 0; index < 5; index += 1) sockets[0].receive(changed);
  assert.equal(reads('/api/tasks').length, 1);
  assert.equal(reads('/api/playground').length, 1);
  reads('/api/tasks')[0].answer({ available: true, subject_id: 'fixture-subject', items: [] });
  reads('/api/playground')[0].answer(works);
  await setImmediate();
  assert.equal(reads('/api/tasks').length, 2);
  assert.equal(reads('/api/playground').length, 2);
  reads('/api/tasks')[1].answer({ available: true, subject_id: 'fixture-subject', items: [] });
  reads('/api/playground')[1].answer(works);
  await setImmediate();
  sockets[0].receive(committedPart('step-1', 1, 'one'));
  t.mock.timers.tick(600);
  sockets[0].receive(changed);
  await setImmediate();
  assert.equal(reads('/api/tasks').length, 3);
  assert.equal(reads('/api/playground').length, 2);
  assert.equal(reads('/api/config/namespaces').length, 0);
  sockets[0].receive({ ...changed, works_revision: 8 });
  assert.equal(reads('/api/playground').length, 3);
});

test('socket frames share one paint while an intent and its draft paint at once', async (t) => {
  const { sockets } = environment(t);
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  open(sockets[0]);
  t.mock.timers.tick(200);
  let paints = 0;
  controller.subscribe(() => { paints += 1; });
  for (let step = 1; step <= 40; step += 1) sockets[0].receive(committedPart(`burst-${step}`, step, `body ${step}`));
  assert.equal(paints, 0);
  assert.equal(timelineNode(controller).children.length, 40);
  intent(controller, 'composer', 'composer.draft', { value: 'typed' });
  assert.equal(paints, 1);
  t.mock.timers.tick(50);
  assert.equal(paints, 1, 'the intent already painted the waiting frames');
  sockets[0].receive(committedPart('burst-41', 41, 'body 41'));
  t.mock.timers.tick(2000);
  assert.ok(paints >= 2);
  t.mock.timers.tick(2000);
  const before = paints;
  sockets[0].receive(committedPart('burst-41', 41, 'body 41'));
  t.mock.timers.tick(200);
  assert.equal(paints, before, 'a repeated frame adds no fact and no paint');
});

test('scrolling records a place without painting and stores it once it settles', async (t) => {
  const { storage, sockets } = environment(t);
  const controller = createLiveController();
  t.after(() => controller.dispose());
  await setImmediate();
  open(sockets[0]);
  const place = (scroll_top) => ({ state: 'reading_history', at_end: false,
    anchor: { entry_key: 'part.a', entry_index: 0, offset: -4, scroll_top } });
  const saved = () => JSON.parse(storage.get('shenko.display.v1') ?? '{}').anchor?.scroll_top;
  intent(controller, 'timeline', 'timeline.reading', place(100));
  t.mock.timers.tick(300);
  t.mock.timers.tick(300);
  assert.equal(saved(), 100);
  let paints = 0;
  controller.subscribe(() => { paints += 1; });
  for (const top of [200, 300, 400]) {
    intent(controller, 'timeline', 'timeline.reading', place(top));
    assert.equal(timelineNode(controller).props.anchor.scroll_top, top);
  }
  assert.equal(paints, 0);
  assert.equal(saved(), 100);
  intent(controller, 'timeline', 'timeline.reading', { ...place(400), settled: true });
  assert.equal(paints, 1, 'an unmounting view settles its place at once');
  assert.equal(saved(), 400);
  // A late write must not bring back a place the reader cleared.
  intent(controller, 'timeline', 'timeline.reading', place(500));
  intent(controller, 'timeline', 'timeline.latest');
  t.mock.timers.tick(1000);
  assert.equal(saved(), undefined);
  assert.equal(timelineNode(controller).props.anchor, undefined);
});
