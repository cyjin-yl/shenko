// Focused Wave A + Wave B behavioral and microkernel-registry unit tests.
import assert from 'node:assert/strict';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { build } from 'esbuild';

const webRoot = fileURLToPath(new URL('../', import.meta.url));

const compiled = await build({
  stdin: {
    contents: [
      "export { TimelineReducer } from './src/timeline-reducer.ts';",
      "export { resolveFilePreviewPlugin, registerFilePreviewPlugin, listFilePreviewPlugins } from './src/file-preview.tsx';",
      "export { splitRuntimeToolBlocks, registerInspectFacet, resolveInspectFacets, isRecoveryAuditEvent, classifyStepRuntimeEvents, latestRuntimeError, formatRuntimeErrorRow } from './src/inspect-facets.tsx';",
      "export { collectThreads, formatLocalTimestamp, isAttentionTask, taskDisplayState, taskDisplayStateLabel, taskRoleLabel } from './src/threads.ts';",
      "export { findSupersededRootIds, registerTaskDetailRenderer, resolveTaskDetailRenderer } from './src/inspector-trees.tsx';",
      "export { buildProjection } from './src/projection.ts';",
      "export { initialState } from './src/live-state.ts';",
      "export { describeBlockedBanner, formatSubjectStatus, parseLegacyBlockedReason } from './src/blocked-banner.tsx';",
    ].join('\n'),
    resolveDir: webRoot,
    sourcefile: 'wave-ab-consumer.mjs',
  },
  bundle: true,
  write: false,
  format: 'esm',
  platform: 'browser',
});

const mod = await import(
  `data:text/javascript;base64,${Buffer.from(compiled.outputFiles[0].text).toString('base64')}`
);

function withBrowserLocation(t) {
  const prev = Object.getOwnPropertyDescriptor(globalThis, 'location');
  Object.defineProperty(globalThis, 'location', { value: { search: '' }, configurable: true });
  t.after(() => {
    if (prev) Object.defineProperty(globalThis, 'location', prev);
    else delete globalThis.location;
  });
}

test('stream_retired removes uncommitted retired streams while leaving committed rounds intact', (t) => {
  withBrowserLocation(t);
  const state = mod.initialState();
  state.subject_id = 'agent-1';
  state.streaming = true;
  let emits = 0;
  const reducer = new mod.TimelineReducer(state, () => { emits += 1; }, {
    noteFreshlyCommitted() {},
    scheduleTaskRefresh() {},
  });
  reducer.handleTimelinePart({
    schema_version: 2,
    type: 'timeline_part',
    role: 'subject',
    content: 'Committed round 1',
    message_id: 'step-1',
    part_id: 'text/0',
    part_revision: 'r1',
    chunk_seq: 0,
    terminal: true,
    committed_only: true,
    step: 1,
    step_id: 'step-1',
    commit_ref: 'ledger/1',
    observed_at: '',
  });
  reducer.handleStreamPart({
    schema_version: 2,
    type: 'stream_part',
    role: 'subject',
    content: 'Abandoned draft',
    message_id: 'step-2-retired',
    part_id: 'text/0',
    part_revision: 'r1',
    chunk_seq: 0,
    terminal: false,
    committed_only: true,
    step: 1,
    commit_ref: 'ledger/stream-2',
    stream_id: 's-2',
    request_id: 'req-2',
    attempt_id: 'att-2',
    observed_at: '',
  });
  assert.equal(state.timeline.length, 2);
  const emitsBefore = emits;
  reducer.handleStreamRetired({
    schema_version: 2,
    type: 'stream_retired',
    message_id: 'step-2-retired',
    reason: 'retired',
  });
  assert.equal(emits, emitsBefore + 1);
  assert.equal(state.timeline.length, 1);
  assert.equal(state.timeline[0].message_id, 'step-1');
  assert.equal(state.timeline[0].committed, true);
  // Retiring a committed message must never remove durable committed history.
  reducer.handleStreamRetired({
    schema_version: 2,
    type: 'stream_retired',
    message_id: 'step-1',
    reason: 'retired',
  });
  assert.equal(emits, emitsBefore + 1);
  assert.equal(state.timeline.length, 1);
});

test('absorbed stream chunks stay idempotent through stream and committed replay', (t) => {
  withBrowserLocation(t);
  const state = mod.initialState();
  state.streaming = true;
  const reducer = new mod.TimelineReducer(state, () => {}, {
    noteFreshlyCommitted() {},
    scheduleTaskRefresh() {},
  });
  const identity = {
    message_id: 'step-replay', part_id: 'text/0', part_revision: 'r1',
    stream_id: 'stream-replay', request_id: 'request-replay', attempt_id: 'attempt-replay',
  };
  const stream = {
    ...identity, schema_version: 2, type: 'stream_part', role: 'subject',
    content: 'prefix', chunk_seq: 0, terminal: false, committed_only: true,
    step: 0, commit_ref: 'ledger/stream-replay', observed_at: '',
  };
  const committed = {
    ...identity, schema_version: 2, type: 'timeline_part', role: 'subject',
    content: 'prefix complete', chunk_seq: 0, terminal: true, committed_only: true,
    step: 1, step_id: identity.message_id, commit_ref: 'ledger/commit-replay', observed_at: '',
  };
  reducer.handleStreamPart(stream);
  reducer.handleTimelinePart(committed);
  reducer.handleStreamPart(stream);
  reducer.handleStreamPart({ ...stream, chunk_seq: 1, content: 'late tail', terminal: true });
  reducer.handleTimelinePart(committed);
  assert.equal(state.timeline.length, 1);
  assert.equal(state.timeline[0].content, 'prefix complete');
  assert.equal(state.timeline[0].next_chunk_seq, 1);
  assert.equal(state.timeline[0].committed, true);
});

test('a visible change to a rendered part makes a new object and a repeat keeps it', (t) => {
  withBrowserLocation(t);
  const state = mod.initialState();
  let emits = 0;
  const reducer = new mod.TimelineReducer(state, () => { emits += 1; }, {
    noteFreshlyCommitted() {},
    scheduleTaskRefresh() {},
  });
  const chunk = { schema_version: 2, type: 'timeline_part', role: 'subject', content: 'a', message_id: 'm', part_id: 'text/0',
    part_revision: 'r1', chunk_seq: 0, committed_only: true, step: 1, step_id: 'm', commit_ref: 'l/1', commit_seq: 1, observed_at: '' };
  const next = (data) => {
    const [before, count] = [state.timeline[0], emits];
    reducer.handleTimelinePart({ ...chunk, ...data });
    return { replaced: state.timeline[0] !== before, emitted: emits - count };
  };
  next({});
  assert.deepEqual(next({}), { replaced: false, emitted: 0 });
  assert.deepEqual(next({ recorded_at: '2026-12-01T00:00:00Z' }), { replaced: true, emitted: 1 });
  assert.deepEqual(next({ commit_seq: 7 }), { replaced: true, emitted: 1 });
  assert.deepEqual(next({ chunk_seq: 2, content: 'c' }), { replaced: true, emitted: 1 });
  assert.equal(state.timeline[0].gap, true);
  assert.deepEqual(next({ chunk_seq: 1, content: 'b' }), { replaced: true, emitted: 1 });
  assert.equal(state.timeline[0].content, 'abc');
  assert.equal(state.timeline[0].gap, false);
});

test('FilePreviewPlugin registry resolves built-ins and honors higher-priority plugin overrides', () => {
  const fileEntry = (name, bytes) => ({ id: name, name, kind: 'file', bytes, modified: null });
  const pngPlugin = mod.resolveFilePreviewPlugin(fileEntry('photo.png', 120), 'image/png');
  assert.equal(pngPlugin.id, 'builtin.image');
  const mdPlugin = mod.resolveFilePreviewPlugin(fileEntry('notes.md', 80), 'text/markdown');
  assert.equal(mdPlugin.id, 'builtin.text');
  const binPlugin = mod.resolveFilePreviewPlugin(fileEntry('weights.gguf', 9999), 'application/octet-stream');
  assert.equal(binPlugin.id, 'builtin.binary');

  const unregister = mod.registerFilePreviewPlugin({
    id: 'custom.gguf-inspector',
    priority: 200,
    supports: (entry) => entry.name.endsWith('.gguf'),
    render: () => null,
  });
  try {
    const custom = mod.resolveFilePreviewPlugin(fileEntry('weights.gguf', 9999), 'application/octet-stream');
    assert.equal(custom.id, 'custom.gguf-inspector');
    assert.ok(mod.listFilePreviewPlugins().some((p) => p.id === 'custom.gguf-inspector'));
  } finally {
    unregister();
  }
  const restored = mod.resolveFilePreviewPlugin(fileEntry('weights.gguf', 9999), 'application/octet-stream');
  assert.equal(restored.id, 'builtin.binary');
});

test('splitRuntimeToolBlocks parses tool cards without altering prose or fenced examples and InspectFacetPlugin is pluggable', () => {
  const content = [
    'Before prose.',
    '```text',
    '[runtime tool_call call_id=literal tool=ignore]',
    'inside code block',
    '```',
    '[runtime tool_call call_id=c1 tool=workspace.read]',
    '{"path":"README.md"}',
    '',
    '[runtime tool_result call_id=c1 tool=workspace.read ledger_status=succeeded]',
    'ok: 42 bytes',
    '',
    '[runtime tool_call call_id=c2 tool=workspace.write args_ref=blake3:abc status=in_flight]',
    '{"path":"notes.md"}',
    '',
    '[runtime tool_result call_id=c2 status=unknown]',
    'effect uncertain',
    '',
    'After prose.',
  ].join('\n');
  const split = mod.splitRuntimeToolBlocks(content);
  assert.equal(split.records.length, 4);
  assert.equal(split.records[0].kind, 'tool_call');
  assert.equal(split.records[0].callId, 'c1');
  assert.equal(split.records[0].tool, 'workspace.read');
  assert.equal(split.records[1].kind, 'tool_result');
  assert.equal(split.records[1].status, 'succeeded');
  assert.equal(split.records[2].kind, 'tool_call');
  assert.equal(split.records[2].callId, 'c2');
  assert.equal(split.records[2].tool, 'workspace.write');
  assert.equal(split.records[2].status, 'in_flight');
  assert.equal(split.records[3].kind, 'tool_result');
  assert.equal(split.records[3].callId, 'c2');
  assert.equal(split.records[3].status, 'unknown');
  assert.match(split.prose, /Before prose\./);
  assert.match(split.prose, /\[runtime tool_call call_id=literal tool=ignore\]/);
  assert.match(split.prose, /After prose\./);

  const unregister = mod.registerInspectFacet({
    id: 'custom.telemetry',
    placement: 'after_body',
    priority: 500,
    render: () => null,
  });
  try {
    const ordered = mod.resolveInspectFacets('after_body');
    assert.equal(ordered[0].id, 'custom.telemetry');
  } finally {
    unregister();
  }
});

test('direct chat isolates background streams, local timestamps format nanoseconds, and superseded roots are separated', (t) => {
  withBrowserLocation(t);
  const formatted = mod.formatLocalTimestamp('2026-12-01T13:12:36.123456789Z');
  assert.match(formatted, /^\d{4}\/\d{2}\/\d{2} \d{2}:\d{2}$/);
  assert.doesNotMatch(formatted, /000000/);

  const state = mod.initialState();
  state.subject_id = 'agent-1';
  state.timeline = [{
    role: 'subject',
    content: 'Background QQ task draft',
    message_id: 'bg-step',
    part_id: 'text/0',
    part_revision: 'r1',
    next_chunk_seq: 1,
    committed: false,
    step: 0,
    step_id: '',
    commit_ref: 'ledger/bg',
    observed_at: '',
    gap: false,
  }];
  const projection = mod.buildProjection(state, 1);
  const direct = mod.collectThreads({ projection, tasks: [], conversations: [] }).find((item) => item.id === 'direct');
  assert.ok(direct);
  assert.equal(direct.messages.some((msg) => msg.text.includes('Background QQ task draft')), false);

  const tasks = [
    { task_id: 'root-old', kind: 'subject_root', role: 'subject_root', state: 'running', created_at: '2026-12-01T10:00:00Z' },
    { task_id: 'root-new', kind: 'subject_root', role: 'subject_root', state: 'running', created_at: '2026-12-01T13:13:20Z' },
  ];
  const superseded = mod.findSupersededRootIds(tasks);
  assert.equal(superseded.has('root-old'), true);
  assert.equal(superseded.has('root-new'), false);
  assert.equal(mod.isAttentionTask(tasks[1]), false);
  assert.equal(mod.taskDisplayState(tasks[1], false), 'root');
  assert.equal(mod.taskDisplayState(tasks[0], true), 'superseded_root');
  assert.equal(mod.taskRoleLabel('publication').length > 0, true);
});

function renderJsxText(node) {
  if (node == null || typeof node === 'boolean') return '';
  if (typeof node === 'string' || typeof node === 'number') return String(node);
  if (Array.isArray(node)) return node.map(renderJsxText).join('');
  if (typeof node === 'object' && 'type' in node) {
    const props = node.props ?? {};
    if (typeof node.type === 'function') {
      if (props.children !== undefined) {
        return renderJsxText(props.children);
      }
      return renderJsxText(node.type(props));
    }
    const tag = typeof node.type === 'string' ? node.type : 'fragment';
    const attrs = [];
    if (props.className) attrs.push(`class="${props.className}"`);
    if (props.role) attrs.push(`role="${props.role}"`);
    const open = attrs.length ? `<${tag} ${attrs.join(' ')}>` : `<${tag}>`;
    return `${open}${renderJsxText(props.children)}</${tag}>`;
  }
  return '';
}

test('recovery audit events separate cleanly from runtime errors and committed steps collapse retry history', () => {
  const reconciled = {
    kind: 'subject_dispatch_reconciled',
    source_module: 'shenko-store',
    message: 'operator reconciled stale attempt',
  };
  const httpErr = {
    kind: 'inference_rejected',
    source_module: 'shenko-broker',
    message: 'HTTP 400: At most 5 images per prompt',
  };
  const debtErr = {
    kind: 'unreconciled_dispatch_debt',
    source_module: 'shenko-subject',
    message: 'step holds unreconciled dispatch debt',
  };
  assert.equal(mod.isRecoveryAuditEvent(reconciled), true);
  assert.equal(mod.isRecoveryAuditEvent(httpErr), false);
  assert.equal(mod.isRecoveryAuditEvent(debtErr), false);

  const budgetError = { kind: 'subject_incarnation_blocked', message: 'step 16 exceeds available context' };
  assert.equal(mod.latestRuntimeError([budgetError, reconciled, debtErr]), budgetError);
  assert.equal(mod.latestRuntimeError([reconciled, budgetError, debtErr]), budgetError);
  assert.equal(mod.latestRuntimeError([reconciled]), undefined);

  const { errors, recoveries } = mod.classifyStepRuntimeEvents([reconciled, httpErr, debtErr]);
  assert.equal(recoveries.length, 1);
  assert.equal(errors.length, 2);

  const facet = mod.resolveInspectFacets('after_body').find((p) => p.id === 'builtin.runtime_errors');
  assert.ok(facet);
  const committedHtml = renderJsxText(facet.render({
    part: {},
    toolRecords: [],
    step: { step_id: 's1', state: 'committed', runtime_errors: [reconciled, httpErr] },
  }));
  assert.match(committedHtml, /<details class="inspect-retry-history">/);
  assert.match(committedHtml, /<details class="inspect-recovery-log">/);
  assert.doesNotMatch(committedHtml, /role="alert"/);
  assert.match(committedHtml, /HTTP 400: At most 5 images per prompt/);

  const activeHtml = renderJsxText(facet.render({
    part: {},
    toolRecords: [],
    step: { step_id: 's2', state: 'retry_pending', runtime_errors: [reconciled, httpErr] },
  }));
  assert.match(activeHtml, /class="inspect-errors" role="alert"/);
  assert.match(activeHtml, /<details class="inspect-recovery-log">/);
});

test('system prompt displays the source and reason beside the material', () => {
  const facet = mod.resolveInspectFacets('before_body').find((p) => p.id === 'builtin.inputs');
  assert.ok(facet);
  const html = renderJsxText(facet.render({
    part: {},
    toolRecords: [],
    step: {
      step_id: 's-prov',
      state: 'committed',
      system_prompts: [{
        kind: 'system_prompt',
        label: 'System Prompt',
        text: 'Core system frame',
        inserted_by: 'shenko-subject · shenko.identity/default@1',
        reason: 'Injected at S0 seal',
        self_modified: true,
        kv_cache_note: 'Prefix mutation invalidates KV Cache',
      }],
    },
  }));
  assert.match(html, /shenko-subject · shenko\.identity\/default@1/);
  assert.match(html, /Injected at S0 seal/);
  assert.doesNotMatch(html, /is-self-modified/);
  assert.doesNotMatch(html, /Prefix mutation invalidates KV Cache/);
});

test('step inputs show the model-visible staged text and actor labels with historical fallback', () => {
  const facet = mod.resolveInspectFacets('before_body').find((p) => p.id === 'builtin.inputs');
  assert.ok(facet);
  const modelText = '[平台发送时间 2026-12-30T09:00:00Z] [event evt-1] [发言者 示例群友（群名片 小例） · QQ 群「示例群」回复目标 audience=qqo-group id=G1] 周末聚餐吗？';
  const html = renderJsxText(facet.render({
    part: {},
    toolRecords: [],
    step: {
      step_id: 's-inputs',
      state: 'committed',
      inputs: [
        {
          kind: 'message', source: 'qq-official', event_id: 'evt-1',
          preview: '周末聚餐吗？',
          model_text: modelText,
          actor: { display_name: '示例群友', group_alias: '小例', group_name: '示例群' },
        },
        { kind: 'message', source: 'napcat', event_id: 'evt-old', preview: '历史记录正文' },
      ],
    },
  }));
  assert.ok(html.includes(modelText), html);
  assert.ok(html.includes('<span class="muted inspect-actor-tag">Speaker 示例群友</span>'), html);
  assert.ok(html.includes('<span class="muted inspect-actor-tag">Group alias 小例</span>'), html);
  assert.ok(html.includes('<span class="muted inspect-actor-tag">Group 示例群</span>'), html);
  assert.ok(html.includes('历史记录正文'), html);
});

test('blocked banner humanizes model outages, deduplicates mirrored runtime errors, and folds diagnostics', () => {
  const sampleReason = '模型缺少当前可用证据，不能发起新工作。仍接收消息，可用 CLI pause/resume。资格恢复后自动继续，只有既有 DispatchLost 债务可人工对账。步骤 918，修订 4，暂停请求 None，已观察到 0 次持久状态变化，十分钟复查 2 次。{"evidence_fresh":false,"evidence_present":false,"generation_blocked":false,"generation_failures":2,"half_open_until":null,"next_recovery_probe_after":"2027-01-01T11:44:54.229966391Z","retry_after":"2027-01-01T11:44:54.229966391Z"}';
  const legacySelf = {
    status: 'blocked',
    blocked_reason: sampleReason,
    control_reconciliations: 72,
    recent_runtime_errors: [{
      kind: 'subject_incarnation_blocked',
      source_module: 'shenko::runtime_subject',
      message: sampleReason.replace('十分钟复查 2 次', '十分钟复查 1 次'),
      step_no: 918,
    }],
  };
  const beforeRetry = Date.parse('2027-01-01T11:40:00Z');
  const model = mod.describeBlockedBanner(legacySelf, beforeRetry);
  assert.equal(model.kind, 'model_unavailable');
  assert.equal(model.tone, 'warning');
  assert.ok(!model.summary.includes('{') && !model.summary.includes('2027-01-01T'), model.summary);
  assert.ok(!model.summary.includes('DispatchLost') && !model.summary.includes('CLI pause/resume'), model.summary);
  assert.equal(model.detailRows.some((row) => row.value === 'subject_incarnation_blocked'), true);
  assert.equal(model.detailRows.some((row) => row.value.includes('72')), true);
  assert.equal(model.detailRows.some((row) => row.value.includes('模型缺少当前可用证据')), false);
  assert.ok(model.eligibilityJson && model.eligibilityJson.includes('"generation_failures": 2'));

  const statusLabel = mod.formatSubjectStatus(legacySelf, 'blocked');
  assert.ok(statusLabel && statusLabel !== 'blocked', statusLabel);

  const rejected = mod.describeBlockedBanner({
    status: 'blocked',
    blocked_state: {
      kind: 'model_rejected',
      severity: 'error',
      summary: '模型接口拒绝了当前请求',
      generation_blocked: true,
    },
    recent_runtime_errors: [{
      kind: 'inference_rejected',
      source_module: 'shenko_broker',
      message: 'HTTP 401 Unauthorized',
    }],
  }, beforeRetry);
  assert.equal(rejected.kind, 'model_rejected');
  assert.equal(rejected.tone, 'error');
  assert.equal(rejected.canOpenConfig, true);
  assert.equal(rejected.detailRows.some((row) => row.value.includes('HTTP 401 Unauthorized')), true);

  const paused = mod.describeBlockedBanner({
    status: 'blocked',
    blocked_state: { kind: 'paused', severity: 'neutral', summary: 'paused', pause_state: 'paused' },
  }, beforeRetry);
  assert.equal(paused.kind, 'paused');
  assert.equal(paused.tone, 'neutral');

  const pauseRequested = mod.describeBlockedBanner({
    status: 'blocked',
    blocked_state: {
      kind: 'pause_requested',
      severity: 'neutral',
      summary: '已收到暂停请求，第 42 轮正停在重试边界，尚未完成持久暂停；新消息照常收着。',
      pause_state: 'requested',
    },
  }, beforeRetry);
  assert.equal(pauseRequested.kind, 'pause_requested');
  assert.equal(pauseRequested.tone, 'neutral');
  assert.notEqual(pauseRequested.statusLabel, paused.statusLabel);

  const distinctSupervisorErr = mod.describeBlockedBanner({
    status: 'blocked',
    blocked_state: {
      kind: 'step_incomplete',
      severity: 'warning',
      summary: '第 918 轮还没处理完，稍后会自动重试；新消息照常收着。',
      step_no: 918,
    },
    recent_runtime_errors: [{
      kind: 'subject_incarnation_blocked',
      source_module: 'shenko::runtime_subject',
      message: 'recovery_blocked: missing retry evidence',
      step_no: 918,
    }],
  }, beforeRetry);
  assert.equal(distinctSupervisorErr.kind, 'step_incomplete');
  assert.equal(
    distinctSupervisorErr.detailRows.some((row) => row.value.includes('recovery_blocked: missing retry evidence')),
    true,
  );
});
