import { text as t } from './messages';
import { timelinePartTime } from './projection';
import { submissionActions, submissionStatus, type SubmissionStatus } from './submission-status';
import type { Submission, TaskSummary, TimelinePart, UiNode, UiProjection, WebAttachmentRef } from './projection';

/**
 * Conversations as one model.
 *
 * Every conversation the subject takes part in is a thread with participants:
 * the owner's direct chat with the subject, a delegation where the subject
 * and the children it started talk, and a channel group such as a QQ group.
 * They differ only in who takes part and whose side the viewer sits on, so
 * the IM view renders all of them with the same parts.
 *
 * Sources are registered like lenses: the shell's own sources and a plugin's
 * use the same `registerThreadSource()`. Every message is built from a
 * durable fact — a submission and its receipt, the committed step that took
 * it, a sealed step record, a channel envelope or a publication intent.
 */
export type ParticipantRole = 'owner' | 'subject' | 'child' | 'tool' | 'person';

export interface Participant {
  id: string;
  name: string;
  role: ParticipantRole;
}

export interface ThreadMessage {
  key: string;
  from: Participant;
  text: string;
  at?: string;
  /** `system` rows are facts about the thread (a tool ran, rounds passed). */
  kind: 'message' | 'system';
  tone?: 'plain' | 'pending';
  /** A short factual label under the bubble (receipt, publication state). */
  meta?: string;
  /** How far the owner's own message got. */
  status?: SubmissionStatus;
  /** Offers can change independently of the receipt or the identity of the node. */
  actions?: ReturnType<typeof submissionActions>;
  /** The UI node behind the message, for actions such as withdraw/retry. */
  node?: UiNode;
  /** A system row that leads somewhere else in the shell. */
  link?: { label: string; target: 'inspect' };
  /** Small tag shown above the text, e.g. 提问 / 引导. */
  tag?: string;
  /** Files the sender attached, as the server sealed them. */
  attachments?: WebAttachmentRef[];
  parts?: ConversationPart[];
  /** What the sender did between two messages: a thought or a tool call. */
  work?: ThreadWork;
}

export interface ThreadWork {
  kind: 'thinking' | 'tool';
  title: string;
  /** What the call was about, from its own arguments. */
  hint?: string;
  state?: string;
  failed?: boolean;
  blocks: Array<{ label?: string; text: string }>;
}

export type ThreadKind = 'direct' | 'delegation' | 'channel';

/** The layout used for the source's audience shape. */
export type ThreadAudience = 'one_to_one' | 'group';

export interface Thread {
  id: string;
  kind: ThreadKind;
  /**
   * A one-to-one thread reads like a private chat: no sender names, one
   * avatar. It comes from facts the thread source holds (a channel plugin's
   * declared audience shape). An unknown shape uses the group layout while
   * its subtitle keeps the missing audience information explicit.
   */
  audience: ThreadAudience;
  title: string;
  /** One line under the title: where and with whom, in the source's words. */
  subtitle: string;
  /** Known message senders, the viewer's side first; not a membership roster. */
  participants: Participant[];
  /** The participant whose messages sit on the viewer's (right) side. */
  viewer: string;
  preview: string;
  updated_at?: string;
  /** Messages known now; a thread may also load more on open. */
  messages: ThreadMessage[];
  /** Loads the full thread when it is opened (e.g. a delegation trajectory). */
  load?: () => Promise<ThreadMessage[]>;
  /** Changes when member identities or states require a new snapshot. */
  loadRevision?: string;
  /** Whether the shell's composer posts into this thread. */
  composer: boolean;
  /** Why the viewer only reads this thread, when it is so. */
  note?: string;
  /** The owning task's state, in the owner's words. */
  state?: string;
  /** Someone in the thread is still working (a running child or team). */
  active?: boolean;
}

export type DemoWidgetPreview =
  | { kind: 'html'; html: string }
  | { kind: 'markdown'; text: string };

export interface DemoThreadData {
  conversations: ConversationRow[];
  trajectory(taskId: string): TrajectoryResponse;
  /** The demo's file systems, so the Files view needs no server. */
  files?: import('./files-view').FileSource;
  /** Freeform demo widget content for `?demo=1`; never used for a live subject. */
  widgetPreview?: (artifactId: string, theme: 'light' | 'dark') => DemoWidgetPreview | undefined;
}

export interface ThreadInputs {
  projection: UiProjection;
  tasks: TaskSummary[];
  conversations: ConversationRow[];
  demo?: DemoThreadData;
}

export interface ThreadSource {
  id: string;
  order: number;
  threads(inputs: ThreadInputs): Thread[];
}

const sources = new Map<string, ThreadSource>();

export function registerThreadSource(source: ThreadSource): () => void {
  sources.set(source.id, source);
  return () => { if (sources.get(source.id) === source) sources.delete(source.id); };
}

export function collectThreads(inputs: ThreadInputs): Thread[] {
  if (inputs.projection.source === 'demo' && !inputs.demo) throw new Error('Demo thread data is missing');
  const all = [...sources.values()].sort((a, b) => a.order - b.order).flatMap((source) => source.threads(inputs));
  const direct = all.filter((thread) => thread.kind === 'direct');
  const rest = all.filter((thread) => thread.kind !== 'direct')
    .sort((a, b) => Date.parse(b.updated_at ?? '') - Date.parse(a.updated_at ?? '') || 0);
  return [...direct, ...rest];
}

export const OWNER: Participant = { id: 'owner', name: t('im.owner'), role: 'owner' };
export function subjectParticipant(projection: UiProjection): Participant {
  return { id: 'subject', name: projection.identity?.display_name || t('subject.name'), role: 'subject' };
}

/// The owner's direct chat with the subject. A subject message here is the
/// committed step that took one of the owner's messages (the receipt names
/// it); rounds the subject spent on its own are a system row that leads to
/// Inspect, not chat bubbles.
registerThreadSource({
  id: 'direct',
  order: 0,
  threads({ projection }) {
    const subject = subjectParticipant(projection);
    const timeline = projection.nodes.find((node) => node.kind === 'timeline');
    const entries = (timeline?.props.entries ?? []) as UiNode[];
    const submissions = entries.filter((entry) => entry.kind === 'user_submission');
    const replySteps = new Set(submissions
      .map((entry) => (entry.props.submission as Submission).selected_step_id)
      .filter((id): id is string => typeof id === 'string'));
    const hasPendingDirectSubmission = submissions.some((entry) => {
      const sub = entry.props.submission as Submission;
      return !sub.withdrawal && ['sending', 'accepted', 'selected'].includes(sub.receipt);
    });
    // As in Messages, the newest message says how far it got. An older one
    // speaks up only while something about it is still open.
    const newest = submissions.findLast((entry) => !(entry.props.submission as Submission).withdrawal);
    const replaced = new Set(submissions.map((entry) => (entry.props.submission as Submission).replaces?.submission_id));
    const history = timeline?.props.submission_history;
    const historyIncomplete = projection.source === 'live'
      && (!history || history.loading || history.error || history.has_older || history.stale === true);
    // Until the server's durable replay has drained on this connection an
    // un-replayed run is Unknown, not a number: show no quiet line rather
    // than a count that later jumps (1296 -> 1). The line lands at its own
    // chronological position once the count is honest.
    const replayCaughtUp = timeline?.props.replay_caught_up !== false;
    const messages: ThreadMessage[] = [];
    // Replies read with their receipts can be older than the window. The
    // rounds between those are not held, so they have no count.
    const windowStart = (timeline?.props.window_start as number | undefined) ?? 0;
    let fromStart = !timeline?.props.window?.floor;
    let quiet = 0;
    let quietKey = '';
    const flushQuiet = () => {
      if (quiet === 0) return;
      if (!replayCaughtUp) {
        quiet = 0;
        return;
      }
      messages.push({
        key: `quiet-${quietKey}`, from: subject, kind: 'system',
        text: historyIncomplete ? t('delegation.quietIncomplete', { count: quiet }) : !fromStart ? t('delegation.quietAtLeast', { name: subject.name, count: quiet }) : quiet === 1 ? t('delegation.quietOne', { name: subject.name }) : t('delegation.quiet', { name: subject.name, count: quiet }),
        link: { label: t('delegation.inspect'), target: 'inspect' },
      });
      quiet = 0;
      fromStart = true;
    };
    for (const [index, entry] of entries.entries()) {
      if (entry.kind === 'user_submission') {
        const submission = entry.props.submission as Submission;
        flushQuiet();
        if (submission.withdrawal?.result === 'withdrawn_before_presentation') {
          // The edited message stands in its own place further down.
          if (!replaced.has(submission.payload.submission_id)) {
            messages.push({ key: entry.node_id, from: OWNER, kind: 'system', at: submission.created_at, text: t('im.withdrawn') });
          }
          continue;
        }
        const settled = submission.receipt === 'committed' && !submission.withdrawal;
        messages.push({
          key: entry.node_id, from: OWNER, kind: 'message', at: submission.created_at,
          text: submission.payload.content,
          attachments: submission.payload.attachment_refs,
          tone: 'plain',
          ...(entry === newest || !settled ? { status: submissionStatus(submission, entry.props.online as boolean) } : {}),
          actions: submissionActions(entry),
          ...(submission.replaces ? { meta: t('im.edited') } : {}),
          node: entry,
        });
      } else if (entry.kind === 'subject_part') {
        const part = entry.props.part as TimelinePart;
        if (!part.content) continue;
        if (part.committed && (part.web_content ?? replySteps.has(part.step_id))) {
          flushQuiet();
          messages.push({ key: entry.node_id, from: subject, kind: 'message', at: timelinePartTime(part, projection.steps_inspect?.[part.step_id]), text: part.content, node: entry });
        } else if (!part.committed && part.stream_id && !part.terminal && (part.web_content ?? (replySteps.has(part.step_id) || hasPendingDirectSubmission))) {
          flushQuiet();
          messages.push({ key: entry.node_id, from: subject, kind: 'message', at: timelinePartTime(part, projection.steps_inspect?.[part.step_id]), text: part.content, tone: 'pending', node: entry });
        } else {
          if (index < windowStart) continue;
          quiet += 1;
          quietKey = entry.node_id;
        }
      } else if (entry.kind === 'semantic_document') {
        messages.push({ key: entry.node_id, from: subject, kind: 'message', text: '', node: entry });
      }
    }
    flushQuiet();
    let last: ThreadMessage | undefined;
    let updatedAt: string | undefined;
    for (let index = messages.length - 1; index >= 0 && (!last || !updatedAt); index -= 1) {
      const message = messages[index];
      if (!last && message.kind === 'message' && message.text) last = message;
      if (!updatedAt && message.at) updatedAt = message.at;
    }
    return [{
      id: 'direct', kind: 'direct', audience: 'one_to_one', title: subject.name, subtitle: t('delegation.direct'),
      participants: [OWNER, subject], viewer: OWNER.id,
      preview: last ? last.text : t('im.previewEmpty'),
      updated_at: updatedAt, messages, composer: true,
    }];
  },
});

export interface TrajectoryResponse {
  task: TaskSummary;
  input?: unknown;
  /** The Store's text projection for this task, separate from its sealed input. */
  brief: string | null;
  children: TaskSummary[];
  /** What each tool call returned, by its call identity. */
  tool_results: Record<string, {
    task_id: string | null; state: string; outcome: string | null; text: string | null; truncated: boolean;
  }>;
  operations: Array<{
    operation_id: string; operation_name: string; logical_key: string; state: unknown;
    outcome: unknown; attempts: number; record: Record<string, unknown> | null; record_status: string;
    /** When the step's final evidence was observed. */
    observed_at?: string | null;
  }>;
}

/// A child the subject talks to. The subject's own tool calls are tasks it
/// started too, but nobody is on the other side of them.
export function isDelegation(task: { role?: unknown; kind?: unknown; goal?: unknown }): boolean {
  return task.role === 'delegation'
    && (task.kind === 'model.child' || task.kind === 'delegation' || Boolean(task.goal));
}

export function isSubjectRootTask(task: { role?: unknown; kind?: unknown }): boolean {
  return task.role === 'subject_root' || task.kind === 'subject_root';
}

export function isAttentionTask(task: { role?: unknown; kind?: unknown; state?: unknown }): boolean {
  if (isSubjectRootTask(task)) return false;
  return ['running', 'pending', 'waiting', 'queued'].includes(String(task.state))
    || (isDelegation(task) && ['planned', 'awaiting_model', 'sleeping', 'completing'].includes(String(task.state)));
}

const TASK_STATES = ['pending', 'running', 'waiting', 'sleeping', 'completing', 'terminal', 'succeeded', 'failed', 'cancelled', 'superseded'] as const;

/// A task state in the owner's language; an unrecognized state stays as the
/// store wrote it rather than being mapped to a near word.
export function taskStateLabel(state: unknown): string {
  const word = String(state ?? '');
  return (TASK_STATES as readonly string[]).includes(word)
    ? t(`taskState.${word as typeof TASK_STATES[number]}`)
    : word || t('common.unknown');
}

export function taskDisplayState(task: { role?: unknown; kind?: unknown; state?: unknown }, supersededRoot = false): string {
  if (isSubjectRootTask(task)) {
    if (supersededRoot || task.state === 'terminal' || task.state === 'superseded' || task.state === 'archived') {
      return 'superseded_root';
    }
    return 'root';
  }
  return String(task.state ?? 'unknown');
}

export function taskDisplayStateLabel(task: { role?: unknown; kind?: unknown; state?: unknown }, supersededRoot = false): string {
  const display = taskDisplayState(task, supersededRoot);
  if (display === 'root') return t('taskState.subjectRoot');
  if (display === 'superseded_root') return t('taskState.supersededRoot');
  return taskStateLabel(task.state);
}

const TASK_ROLES = ['subject_root', 'delegation', 'tool', 'publication', 'unknown'] as const;

export function taskRoleLabel(role: unknown): string {
  const word = String(role ?? 'unknown');
  return (TASK_ROLES as readonly string[]).includes(word)
    ? t(`taskRole.${word as typeof TASK_ROLES[number]}`)
    : word;
}

export function taskDisplayTitle(task: TaskSummary): string {
  if (typeof task.title === 'string' && task.title.trim()) return task.title.trim();
  if (typeof task.name === 'string' && task.name.trim()) return task.name.trim();
  if (typeof task.goal === 'string' && task.goal.trim()) return task.goal.trim();
  if (task.role === 'publication' || task.kind === 'subject_publication' || task.kind === 'subject.publication') {
    return t('task.synthPublication');
  }
  if (task.role === 'subject_root' || task.kind === 'subject_root') {
    return t('taskRole.subject_root');
  }
  return task.kind || task.task_id;
}

/** Pure, zero-DOM local timestamp formatter that handles nanosecond RFC3339 strings cleanly. */
export function formatLocalTimestamp(iso: string | null | undefined): string {
  if (!iso) return t('channel.timeUnknown');
  const normalized = iso.replace(/(\.\d{3})\d+/, '$1');
  const date = new Date(normalized);
  if (Number.isNaN(date.getTime())) return iso;
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${date.getFullYear()}/${pad(date.getMonth() + 1)}/${pad(date.getDate())} ${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

export function shortId(id: string): string {
  return id.slice(0, 4);
}

/** A child is named by its delegator when it was given a name. */
export function childParticipant(taskId: string, name?: string | null): Participant {
  return { id: `child:${taskId}`, name: name || t('delegation.child', { id: shortId(taskId) }), role: 'child' };
}

function briefOf(trajectory: TrajectoryResponse): string {
  return isDelegation(trajectory.task) && typeof trajectory.brief === 'string' && trajectory.brief.trim()
    ? trajectory.brief
    : t('delegation.briefUnavailable');
}

/// Turn one sealed trajectory into a delegation thread's messages.
export function trajectoryMessages(trajectory: TrajectoryResponse, subject: Participant): ThreadMessage[] {
  const name = trajectory.task.name;
  const child = childParticipant(trajectory.task.task_id, name);
  const messages: ThreadMessage[] = [{
    key: `brief-${trajectory.task.task_id}`, from: subject, kind: 'message', text: briefOf(trajectory),
    at: trajectory.task.created_at, tag: name ? t('delegation.labelNamed', { name }) : t('delegation.label'),
  }];
  const tools = trajectory.children.filter((task) => task.role === 'tool');
  for (const operation of trajectory.operations) {
    const view = recordViews.get(operation.operation_name);
    if (view) {
      messages.push(...view({ operation, subject, child, tools, results: trajectory.tool_results }));
    } else {
      messages.push({
        key: operation.operation_id, from: child, kind: 'system',
        text: `${operation.operation_name} · ${stateWord(operation.state)}`,
      });
    }
  }
  for (const tool of tools) {
    messages.push({ key: `tool-${tool.task_id}`, from: toolParticipant(tool.kind), kind: 'system', text: `${tool.kind} · ${tool.state}` });
  }
  for (const task of trajectory.children.filter((task) => task.role !== 'tool')) {
    messages.push({
      key: `task-${task.task_id}`, from: task.role === 'delegation' ? childParticipant(task.task_id) : subject,
      kind: 'system', text: task.role === 'unknown' ? t('delegation.unknownRole', { kind: task.kind, state: task.state }) : `${task.kind} · ${task.state}`,
    });
  }
  return messages;
}

function toolParticipant(kind: string): Participant {
  return { id: `tool:${kind}`, name: kind, role: 'tool' };
}

function stateWord(state: unknown): string {
  return typeof state === 'string' ? state : JSON.stringify(state);
}

type RecordView = (input: {
  operation: TrajectoryResponse['operations'][number];
  subject: Participant;
  child: Participant;
  /** Tool tasks not yet placed; a view consumes the ones its step started. */
  tools: TrajectoryResponse['children'];
  results: TrajectoryResponse['tool_results'];
}) => ThreadMessage[];

/// Record views are a keyed slot: one renderer per operation name. The shell
/// registers its own; a plugin registers its record's view the same way.
const recordViews = new Map<string, RecordView>();
export function registerRecordView(operationName: string, view: RecordView): () => void {
  recordViews.set(operationName, view);
  return () => { if (recordViews.get(operationName) === view) recordViews.delete(operationName); };
}

interface ChildCall { name: string; arguments: unknown; action: { type: string; index?: number; reason?: string } }

/// The calls of a step in the order they were made. A sealed record that wrote
/// them as text lines keeps them only in its other fields.
function childCalls(record: Record<string, unknown>): ChildCall[] {
  if (Array.isArray(record.calls)) return record.calls as ChildCall[];
  const list = (value: unknown) => (value as Array<Record<string, unknown>> | undefined) ?? [];
  const reports = list(record.subject_turns).filter((turn) => turn.kind === 'message');
  return [
    ...list(record.tells).map((tell, index) => ({ name: 'tell', arguments: tell, action: { type: 'tell', index } })),
    ...reports.map((turn) => ({ name: 'report', arguments: turn, action: { type: 'report' } })),
    ...(record.reply ? [{ name: 'reply', arguments: { text: (record.reply as Record<string, unknown>).body }, action: { type: 'reply' } }] : []),
    ...(record.question ? [{ name: 'ask', arguments: { question: record.question }, action: { type: 'ask' } }] : []),
    ...list(record.tool_calls).map((call, index) => ({ name: String(call.kind ?? ''), arguments: call.input, action: { type: 'tool', index } })),
    ...(typeof record.wait === 'string' ? [{ name: 'wait', arguments: { waiting_for: record.wait }, action: { type: 'wait' } }] : []),
  ];
}

/// JSON is laid out for reading; anything else stays as it was written.
export function readable(value: unknown): string {
  let data = value;
  if (typeof value === 'string') {
    if (!/^\s*[[{]/.test(value)) return value;
    try { data = JSON.parse(value); } catch { return value; }
  }
  return JSON.stringify(data, null, 2) ?? '';
}

function unescape(text: string): string {
  try { return JSON.parse(`"${text}"`); } catch { return text; }
}

/// A call's fields as a person reads them: a command is a command, not a JSON
/// string with escapes. Text that is not JSON yet stays as it was written.
export function callText(value: unknown): string {
  let data = value;
  if (typeof value === 'string') {
    try { data = JSON.parse(value); } catch {
      const only = /^\s*\{\s*"[^"]*"\s*:\s*"((?:[^"\\]|\\.)*)$/.exec(value)?.[1];
      return only === undefined ? value : unescape(only);
    }
  }
  if (!data || typeof data !== 'object' || Array.isArray(data)) return readable(data);
  const fields = Object.entries(data);
  const show = (item: unknown) => (typeof item === 'string' ? item : JSON.stringify(item, null, 2));
  if (fields.length === 1) return show(fields[0][1]);
  return fields.map(([name, item]) => {
    const text = show(item);
    return text.includes('\n') ? `${name}:\n${text}` : `${name}: ${text}`;
  }).join('\n');
}

/// The first words of a call's own arguments, so a row says what it was about.
/// Arguments still being written are JSON without an end.
export function callHint(value: unknown): string | undefined {
  let first: string | undefined;
  if (typeof value === 'string') {
    try { return callHint(JSON.parse(value)); } catch {
      const open = /"\s*:\s*"((?:[^"\\]|\\.)+)/.exec(value)?.[1];
      first = open && unescape(open);
    }
  } else {
    if (!value || typeof value !== 'object') return undefined;
    first = Object.values(value).find((item) => typeof item === 'string' && item.trim()) as string | undefined;
  }
  const line = first?.trim().replace(/\s+/g, ' ');
  return line && line.length > 60 ? `${line.slice(0, 59)}…` : line;
}

/// A child step reads from its sealed record's structured fields: its
/// thinking, its text and every call with what came back; nothing is
/// re-parsed here. Steps carry their evidence time so a team's members can
/// be read in the order things happened.
registerRecordView('model.child.generate.v1', ({ operation, subject, child, tools, results }) => {
  const record = operation.record;
  const at = operation.observed_at ?? undefined;
  if (!record) {
    return [{ key: operation.operation_id, from: child, kind: 'message', tone: 'pending', text: '', at, meta: operation.record_status === 'unsettled' ? t('delegation.stepPending') : t('delegation.recordError', { status: operation.record_status }) }];
  }
  // Version 1 records already store the canonical parser's public text
  // separately from tool/reply/question controls. Other historical formats
  // stay inspectable through the API; raw output is never a display fallback.
  if (record.schema_version !== 1 || typeof record.text !== 'string') {
    return [{ key: `${operation.operation_id}-unavailable`, from: child, kind: 'system', text: t('delegation.textUnavailable') }];
  }
  const out: ThreadMessage[] = [];
  for (const [index, turn] of ((record.dialogue as Array<Record<string, unknown>> | undefined) ?? []).entries()) {
    // A peer's message is shown once, where its sender said it.
    if (turn.sender_name) continue;
    out.push({ key: `${operation.operation_id}-dialogue-${index}`, from: subject, kind: 'message', text: String(turn.message ?? ''), at });
  }
  const text = record.text;
  const usage = record.usage as Record<string, unknown> | undefined;
  const meta = [t('delegation.step', { step: Number(record.step_index ?? 0) + 1 }), usage?.output_tokens != null ? `${usage.output_tokens} tokens` : null, record.text_truncated ? t('delegation.truncated') : null]
    .filter(Boolean).join(' · ');
  const say = (key: string, body: unknown, tag: string) => {
    out.push({ key: `${operation.operation_id}-${key}`, from: child, kind: 'message', text: String(body ?? ''), tag, at });
  };
  const work = (key: string, from: Participant, row: ThreadWork) => {
    const label = row.kind === 'tool' ? t('delegation.call', { child: child.name, tool: row.title, state: row.state ? ` · ${row.state}` : '' }) : row.title;
    out.push({ key: `${operation.operation_id}-${key}`, from, kind: 'system', text: label, at, work: row });
  };
  const thinking = typeof record.reasoning === 'string' ? record.reasoning.trim() : '';
  if (thinking) {
    work('thinking', child, { kind: 'thinking', title: t('delegation.thinking'), hint: callHint({ thinking }), blocks: [{ text: thinking }] });
  }
  if (text) out.push({ key: `${operation.operation_id}-text`, from: child, kind: 'message', text, meta, at });
  for (const [index, call] of childCalls(record).entries()) {
    const input = (call.arguments ?? {}) as Record<string, unknown>;
    switch (call.action.type) {
      case 'ask': say('question', record.question, t('delegation.question')); break;
      case 'report': say(`report-${index}`, input.message, t('delegation.report')); break;
      case 'reply': say('reply', input.text, t('delegation.reply')); break;
      case 'tell': say(`tell-${call.action.index}`, input.message, t('delegation.tellTo', { name: String(input.to ?? '') })); break;
      case 'wait': {
        const reason = input.waiting_for ? `${t('common.colon')}${input.waiting_for}` : '';
        out.push({ key: `${operation.operation_id}-wait`, from: child, kind: 'system', text: t('delegation.waiting', { child: child.name, reason }), at });
        break;
      }
      case 'tool': {
        const made = ((record.tool_calls as Array<Record<string, unknown>> | undefined) ?? [])[call.action.index ?? 0] ?? {};
        const result = results[String(made.call_id ?? '')];
        const placed = tools.findIndex((task) => task.task_id === result?.task_id);
        const task = placed < 0 ? undefined : tools.splice(placed, 1)[0];
        const state = result?.outcome ?? task?.state ?? result?.state;
        const blocks = [{ label: t('delegation.arguments'), text: callText(call.arguments ?? {}) }];
        if (result?.text) blocks.push({ label: t(result.truncated ? 'delegation.resultStart' : 'delegation.result'), text: readable(result.text) });
        const name = String(made.kind ?? call.name) || t('delegation.tool');
        work(`tool-${call.action.index}`, toolParticipant(name), {
          kind: 'tool', title: name, hint: callHint(call.arguments), blocks,
          state: result?.state === 'refused' ? t('delegation.notExecuted') : state ? taskStateLabel(state) : t('delegation.noResult'), failed: state === 'failed' || result?.state === 'refused',
        });
        break;
      }
      default:
        work(`refused-${index}`, toolParticipant(call.name), {
          kind: 'tool', title: call.name, hint: callHint(call.arguments), state: t('delegation.notExecuted'), failed: true,
          blocks: [{ label: t('delegation.arguments'), text: callText(call.arguments ?? {}) }, { label: t('delegation.result'), text: String(call.action.reason ?? '') }],
        });
    }
  }
  if (out.length === 0) {
    out.push({ key: `${operation.operation_id}-empty`, from: child, kind: 'system', text: t('delegation.noOutput', { meta }), at });
  }
  return out;
});

registerRecordView('model.child.result.v1', ({ operation, subject, child }) => {
  const record = operation.record;
  const termination = record ? String(record.termination ?? record.outcome ?? '') : '';
  const names = { child: child.name, subject: subject.name };
  return [{
    key: operation.operation_id, from: child, kind: 'system', at: operation.observed_at ?? undefined,
    text: !record ? t('delegation.unsealedResult', names)
      : termination === 'completed' ? t('delegation.returned', names)
        : termination === 'needs_decision' ? t('delegation.returnedQuestion', names)
          : t('delegation.ended', { ...names, termination: termination ? ` · ${termination}` : '' }),
  }];
});

/// Delegations: one thread per child the subject started, and one group
/// thread per team — the children one decision started with the same team
/// label, which talk to each other directly.
registerThreadSource({
  id: 'delegations',
  order: 10,
  threads({ projection, tasks, demo }) {
    const subject = subjectParticipant(projection);
    const trajectory = async (id: string): Promise<TrajectoryResponse> => {
      const response = await fetch(`/api/tasks/${encodeURIComponent(id)}/trajectory`, { cache: 'no-store' });
      if (!response.ok) throw new Error(`trajectory ${response.status}`);
      return await response.json() as TrajectoryResponse;
    };
    const teams = new Map<string, TaskSummary[]>();
    const singles: TaskSummary[] = [];
    for (const task of tasks.filter(isDelegation)) {
      if (task.team) {
        const key = `${task.created_by_step_id ?? ''}|${task.team}`;
        teams.set(key, [...(teams.get(key) ?? []), task]);
      } else {
        singles.push(task);
      }
    }
    const team = [...teams.entries()].map(([key, members]) => {
      const people = members.map((task) => childParticipant(task.task_id, task.name));
      const running = members.filter(isAttentionTask).length;
      return {
        id: `team:${key}`, kind: 'delegation', audience: 'group', title: members[0].team ?? '',
        subtitle: t('delegation.teamSubtitle', { count: people.length, running: running ? t('delegation.teamRunning', { count: running }) : '' }),
        participants: [subject, ...people], viewer: subject.id, active: running > 0,
        preview: people.map((person) => person.name).join('、'),
        updated_at: members.map((task) => task.terminal_at ?? task.created_at).sort().pop(),
        messages: demo ? teamMessages(members.map((task) => demo.trajectory(task.task_id)), subject) : [],
        composer: false,
        note: t('delegation.teamReadonly'),
        loadRevision: JSON.stringify(members.map((task) => [task.task_id, task.state])
          .sort(([left], [right]) => left < right ? -1 : left > right ? 1 : 0)),
        load: projection.source === 'demo' ? undefined
          : async () => teamMessages(await Promise.all(members.map((task) => trajectory(task.task_id))), subject),
      } satisfies Thread;
    });
    return [...team, ...singles.map((task) => {
      const id = String(task.task_id);
      const child = childParticipant(id, task.name);
      return {
        id: `delegation:${id}`, kind: 'delegation', audience: 'group',
        // Named by what the delegator called it, else by its goal; the
        // short id only when the frozen input gave neither.
        title: task.name || task.goal || child.name,
        subtitle: t('delegation.label'), participants: [subject, child], viewer: subject.id,
        preview: task.name && task.goal ? task.goal : t('delegation.preview', { state: taskStateLabel(task.state) }),
        updated_at: String(task.terminal_at ?? task.created_at ?? ''),
        messages: demo ? trajectoryMessages(demo.trajectory(id), subject) : [],
        composer: false, state: taskStateLabel(task.state), active: isAttentionTask(task),
        note: t('delegation.readonly'),
        load: projection.source === 'demo' ? undefined : async () => {
          const response = await fetch(`/api/tasks/${encodeURIComponent(id)}/trajectory`, { cache: 'no-store' });
          if (!response.ok) throw new Error(`trajectory ${response.status}`);
          return trajectoryMessages(await response.json() as TrajectoryResponse, subject);
        },
      } satisfies Thread;
    })];
  },
});

/// One team's trajectories as one discussion: every member's brief first, in
/// the order the decision wrote them, then every step by its observed time.
export function teamMessages(trajectories: TrajectoryResponse[], subject: Participant): ThreadMessage[] {
  const briefs: ThreadMessage[] = [];
  const steps: ThreadMessage[] = [];
  for (const trajectory of trajectories) {
    const [brief, ...rest] = trajectoryMessages(trajectory, subject);
    briefs.push(brief);
    steps.push(...rest);
  }
  const time = (message: ThreadMessage) => (message.at ? Date.parse(message.at) : Number.POSITIVE_INFINITY);
  // A stable sort keeps each member's own order where times tie or are unknown.
  return [...briefs, ...steps.map((message, index) => ({ message, index }))
    .sort((a, b) => time(a.message) - time(b.message) || a.index - b.index)
    .map(({ message }) => message)];
}

export type ConversationPart =
  | { kind: 'text'; text: string }
  | { kind: 'attachment'; id: string; file: WebAttachmentRef }
  | { kind: 'unavailable'; id: string; name: string };

export interface ConversationRow {
  thread_key: string;
  audience_id?: string;
  thread_label?: string | null;
  thread_kind: string;
  /** The channel plugin's declared audience shape, when it stated one. */
  thread_shape?: ThreadAudience | null;
  channel: string;
  /** `own` proves account origin; `unknown` leaves that attribution unresolved. */
  direction: 'inbound' | 'outbound' | 'own' | 'unknown';
  message_id: string;
  sender_id?: string | null;
  sender_name?: string | null;
  /** This message's envelope recorded an owner-set grant, not current authority. */
  sender_admin?: boolean;
  text: string;
  parts?: ConversationPart[];
  at?: string | null;
  state?: string | null;
  /** Order in which this row's label was observed; `0` is the most recent. */
  arrival_rank?: number | null;
}

const PUBLICATION_WORDS: Record<string, string> = {
  ready: t('publication.ready'), claimed: t('receipt.sending'), acknowledged: t('publication.acknowledged'), settled: t('publication.settled'),
  blocked: t('publication.blocked'), unknown: t('publication.unknown'),
};

/// Every conversation the subject has with the outside, over any channel
/// plugin — IM platforms, a relay to another Shenko on the local network, an
/// embodied robot's channel — from its inbox envelopes and its committed
/// publications. One reply audience is one thread; a private chat is a
/// one-to-one thread when the plugin declared the audience shape.
registerThreadSource({
  id: 'channels',
  order: 20,
  threads({ projection, conversations }) {
    const subject = subjectParticipant(projection);
    const groups = new Map<string, ConversationRow[]>();
    for (const row of conversations) {
      const list = groups.get(row.thread_key) ?? [];
      list.push(row);
      groups.set(row.thread_key, list);
    }
    return [...groups.entries()].map(([key, rows]) => {
      const people = new Map<string, Participant>();
      const messages: ThreadMessage[] = rows.map((row) => {
        const grant = row.sender_admin === true
          ? t('channel.grant', { time: formatLocalTimestamp(row.at) })
          : undefined;
        if (row.direction === 'outbound') {
          return {
            key: row.message_id, from: subject, kind: 'message', text: row.text, parts: row.parts, at: row.at ?? undefined,
            meta: row.state ? PUBLICATION_WORDS[row.state] ?? row.state : undefined,
          } satisfies ThreadMessage;
        }
        if (row.direction === 'own') {
          // The platform identified this account, not which client sent it.
          return {
            key: row.message_id, from: subject, kind: 'message', text: row.text, parts: row.parts, at: row.at ?? undefined,
            meta: [t('channel.own'), grant].filter(Boolean).join(' · '),
          } satisfies ThreadMessage;
        }
        const unknown = row.direction === 'unknown';
        const id = `${unknown ? 'source' : 'person'}:${row.sender_id ?? 'unknown'}`;
        const person: Participant = {
          id, name: row.sender_name || row.sender_id || t('channel.senderUnknown'), role: 'person',
        };
        if (!unknown) people.set(id, person);
        return {
          key: row.message_id, from: person, kind: 'message', text: row.text, parts: row.parts, at: row.at ?? undefined,
          meta: [unknown ? t('channel.originUnknown') : undefined, grant].filter(Boolean).join(' · ') || undefined,
        } satisfies ThreadMessage;
      });
      // Rows arrive oldest→newest, and every row stamped the label its own
      // ingress wrote: a QQ group starts as the bare `群 <id>` placeholder
      // and only upgrades to `群「name」` once the platform resolved a name.
      // Prefer the newest resolved label: a rename titles the thread with the
      // current name, and placeholder rows recorded against a cold cache
      // after a restart cannot regress the title to the bare id.
      // The placeholders are ingress wire-format constants (the QQ official
      // events and group-names writers emit them verbatim), not product text,
      // so they stay escaped and out of the locale catalog: 群 <id> / 单聊 <id>.
      const placeholder = new Set([
        `\u7fa4 ${rows[0].audience_id}`,
        `\u5355\u804a ${rows[0].audience_id}`,
      ]);
      // Display order is event time, but a delayed message can be recorded
      // after a rename and carry the newer name while an earlier event time
      // still holds the superseded one. Titles therefore follow the order
      // names were observed (`arrival_rank`, `0` = most recently recorded);
      // payloads without the field fall back to display order.
      const observed = rows.reduce<{ rank: number; label: string } | undefined>((best, row) => {
        const threadLabel = row.thread_label;
        const rank = row.arrival_rank;
        if (!threadLabel || placeholder.has(threadLabel) || typeof rank !== 'number') return best;
        return best === undefined || rank < best.rank ? { rank, label: threadLabel } : best;
      }, undefined);
      let label = observed?.label;
      let latest: string | undefined;
      if (label === undefined) {
        for (let index = rows.length - 1; index >= 0; index -= 1) {
          const threadLabel = rows[index].thread_label;
          if (!threadLabel) continue;
          latest ??= threadLabel;
          if (!placeholder.has(threadLabel)) {
            label = threadLabel;
            break;
          }
        }
      }
      label ??= latest;
      const shape = rows.find((row) => row.thread_shape)?.thread_shape;
      const audience: ThreadAudience = shape === 'one_to_one' ? 'one_to_one' : 'group';
      const inbound = rows.find((row) => row.direction === 'inbound');
      const counterpart = inbound ? people.get(`person:${inbound.sender_id ?? 'unknown'}`) : undefined;
      const channel = rows[0].channel;
      const last = messages[messages.length - 1];
      return {
        id: `channel:${key}`, kind: 'channel', audience,
        title: (audience === 'one_to_one' && counterpart?.name) || label || `${channel} ${rows[0].thread_kind} ${rows[0].audience_id ?? rows[0].thread_kind}`,
        subtitle: audience === 'one_to_one'
          ? t('channel.private', { channel })
          : t('channel.groupSubtitle', { channel, shape: t(shape === 'group' ? 'channel.group' : 'channel.shapeUnknown') }),
        participants: [subject, ...people.values()], viewer: subject.id,
        preview: last ? `${last.from.role === 'subject' || audience === 'one_to_one' ? '' : `${last.from.name}${t('common.colon')}`}${last.text}` : '',
        updated_at: messages.findLast((message) => message.at)?.at,
        messages, composer: false,
        note: t('channel.observe', { subject: subject.name, channel }),
      } satisfies Thread;
    });
  },
});
