import * as React from 'react';
import { text as t } from './messages';
import { Icon } from './icons';
import { CollapsibleContent, CollapsibleRoot, CollapsibleTrigger } from './ui-kit';
import type { StepInspectDto, StepInspectItemDto, TimelinePart } from './projection';

/**
 * Microkernel Inspect Facet Registry.
 *
 * Keeps `SubjectPart` domain-neutral: Reasoning, Step Inputs / System Prompts,
 * Runtime Errors, and structured Tool Call blocks are replaceable plugins
 * registered via `registerInspectFacet()`.
 */
export interface InspectFacetContext {
  part: TimelinePart;
  step?: StepInspectDto;
  toolRecords: RuntimeToolRecord[];
}

export interface InspectFacetPlugin {
  readonly id: string;
  readonly placement: 'before_body' | 'after_body';
  readonly priority: number;
  render(ctx: InspectFacetContext): React.ReactNode;
}

export interface RuntimeToolRecord {
  kind: 'tool_call' | 'tool_result';
  header: string;
  callId?: string;
  tool?: string;
  status?: string;
  body: string;
}

const RUNTIME_RECORD_HEADER = /^\[runtime (tool_call|tool_result)([^\]]*)\]$/;

/**
 * Separate raw `[runtime tool_call ...]` / `[runtime tool_result ...]` blocks
 * from prose so Inspect displays them as structured cards instead of raw
 * protocol text blobs. Non-matching prose stays byte-for-byte intact.
 */
export function splitRuntimeToolBlocks(content: string): {
  prose: string;
  records: RuntimeToolRecord[];
} {
  if (!content.includes('[runtime tool_')) {
    return { prose: content, records: [] };
  }
  const lines = content.split('\n');
  const proseLines: string[] = [];
  const records: RuntimeToolRecord[] = [];
  let inFence = false;
  let current: { kind: 'tool_call' | 'tool_result'; header: string; attrs: string; lines: string[] } | null = null;

  const flush = () => {
    if (!current) return;
    const callId = /\bcall_id=([^\s\]]+)/.exec(current.attrs)?.[1];
    const tool = /\btool=([^\s\]]+)/.exec(current.attrs)?.[1];
    const status = /\bledger_status=([^\s\]]+)/.exec(current.attrs)?.[1];
    records.push({
      kind: current.kind,
      header: current.header,
      callId,
      tool,
      status,
      body: current.lines.join('\n').trim(),
    });
    current = null;
  };

  for (const line of lines) {
    const trimmed = line.trim();
    if (trimmed.startsWith('```') || trimmed.startsWith('~~~')) {
      inFence = !inFence;
      if (current) current.lines.push(line);
      else proseLines.push(line);
      continue;
    }
    if (!inFence) {
      const match = RUNTIME_RECORD_HEADER.exec(trimmed);
      if (match) {
        flush();
        current = {
          kind: match[1] as 'tool_call' | 'tool_result',
          header: trimmed,
          attrs: match[2] ?? '',
          lines: [],
        };
        continue;
      }
      if (current && trimmed === '') {
        flush();
        continue;
      }
    }
    if (current) current.lines.push(line);
    else proseLines.push(line);
  }
  flush();
  return { prose: proseLines.join('\n').trim(), records };
}

const facets = new Map<string, InspectFacetPlugin>();

export function registerInspectFacet(plugin: InspectFacetPlugin): () => void {
  facets.set(plugin.id, plugin);
  return () => {
    if (facets.get(plugin.id) === plugin) facets.delete(plugin.id);
  };
}

export function resolveInspectFacets(placement: InspectFacetPlugin['placement']): InspectFacetPlugin[] {
  return [...facets.values()]
    .filter((plugin) => plugin.placement === placement)
    .sort((left, right) => right.priority - left.priority || left.id.localeCompare(right.id));
}

function itemText(item: StepInspectItemDto): string {
  if (typeof item.content === 'string' && item.content) return item.content;
  if (typeof item.text === 'string' && item.text) return item.text;
  if (typeof item.preview === 'string' && item.preview) return item.preview;
  if (item.raw !== undefined) {
    try { return JSON.stringify(item.raw, null, 2); } catch { return String(item.raw); }
  }
  if (item.payload !== undefined) {
    try { return JSON.stringify(item.payload, null, 2); } catch { return String(item.payload); }
  }
  return '';
}

function StepInputsFacet({ step }: { step?: StepInspectDto }) {
  const inputs = [
    ...(Array.isArray(step?.inputs) ? step.inputs : []),
    ...(Array.isArray(step?.perturbations) ? step.perturbations : []),
  ];
  const prompts = Array.isArray(step?.system_prompts) ? step.system_prompts : [];
  const total = inputs.length + prompts.length;
  if (total === 0) return null;
  return (
    <CollapsibleRoot className="inspect-facet inspect-inputs">
      <CollapsibleTrigger className="inspect-facet-trigger">
        <Icon name="chevron" size={12} />
        <span>{t('inspect.inputs')}</span>
        <span className="inspect-facet-meta">{t('inspect.inputsCount', { count: total })}</span>
      </CollapsibleTrigger>
      <CollapsibleContent className="inspect-facet-body">
        {inputs.length > 0 && (
          <div className="inspect-subblock">
            <div className="inspect-subhead">{t('inspect.perturbations')}</div>
            <ul className="inspect-item-list">
              {inputs.map((item, idx) => (
                <li key={item.event_id ?? `in-${idx}`} className="inspect-item">
                  <div className="inspect-item-head">
                    <span className="inspect-pill">{item.kind ?? item.role ?? 'input'}</span>
                    {item.source && <span className="muted">{item.source}</span>}
                    {item.label && <span className="muted">{item.label}</span>}
                    {(item.timestamp ?? item.at) && <span className="muted is-mono">{String(item.timestamp ?? item.at)}</span>}
                  </div>
                  <pre className="inspect-item-text">{itemText(item)}</pre>
                </li>
              ))}
            </ul>
          </div>
        )}
        {prompts.length > 0 && (
          <div className="inspect-subblock">
            <div className="inspect-subhead">{t('inspect.systemPrompts')}</div>
            <ul className="inspect-item-list">
              {prompts.map((item, idx) => (
                <li key={`sys-${idx}`} className="inspect-item">
                  <div className="inspect-item-head">
                    <span className="inspect-pill">{item.label ?? item.kind ?? 'system'}</span>
                    {item.inserted_by && (
                      <span className="inspect-prompt-source">
                        {t('inspect.promptInsertedBy', { source: item.inserted_by })}
                      </span>
                    )}
                    {item.self_modified && (
                      <span className="inspect-pill is-self-modified">
                        {t('inspect.promptSelfModified')}
                      </span>
                    )}
                  </div>
                  {(item.reason || item.kv_cache_note) && (
                    <div className="inspect-prompt-meta">
                      {item.reason && (
                        <div className="inspect-prompt-reason">
                          {t('inspect.promptReason', { reason: item.reason })}
                        </div>
                      )}
                      {item.kv_cache_note && (
                        <div className="inspect-prompt-cache-note">
                          {t('inspect.promptKvCacheNote', { note: item.kv_cache_note })}
                        </div>
                      )}
                    </div>
                  )}
                  <pre className="inspect-item-text">{itemText(item)}</pre>
                </li>
              ))}
            </ul>
          </div>
        )}
      </CollapsibleContent>
    </CollapsibleRoot>
  );
}

function ReasoningFacet({ part, step }: { part: TimelinePart; step?: StepInspectDto }) {
  const reasoning = (typeof part.reasoning === 'string' && part.reasoning.trim())
    ? part.reasoning
    : (typeof step?.reasoning === 'string' && step.reasoning.trim() ? step.reasoning : null);
  if (!reasoning) return null;
  return (
    <CollapsibleRoot className="inspect-facet inspect-reasoning">
      <CollapsibleTrigger className="inspect-facet-trigger">
        <Icon name="chevron" size={12} />
        <span>{t('inspect.reasoning')}</span>
        <span className="inspect-facet-meta">{t('inspect.reasoningChars', { count: reasoning.length })}</span>
      </CollapsibleTrigger>
      <CollapsibleContent className="inspect-facet-body">
        <pre className="inspect-reasoning-text">{reasoning}</pre>
      </CollapsibleContent>
    </CollapsibleRoot>
  );
}

function ToolRecordsFacet({ records }: { records: RuntimeToolRecord[] }) {
  if (records.length === 0) return null;
  return (
    <div className="inspect-tool-list" aria-label={t('inspect.toolCalls')}>
      {records.map((rec, index) => (
        <CollapsibleRoot key={`${rec.kind}-${rec.callId ?? index}-${index}`} className="inspect-facet inspect-tool-card">
          <CollapsibleTrigger className="inspect-facet-trigger">
            <Icon name="chevron" size={12} />
            <span className={`inspect-pill is-${rec.kind}`}>
              {rec.kind === 'tool_call' ? t('inspect.toolCallBadge') : t('inspect.toolResultBadge')}
            </span>
            <span className="inspect-tool-name">{rec.tool ?? rec.callId ?? rec.header}</span>
            {rec.status && <span className="inspect-facet-meta">{rec.status}</span>}
          </CollapsibleTrigger>
          <CollapsibleContent className="inspect-facet-body">
            {rec.callId && <div className="inspect-tool-id">call_id: <code>{rec.callId}</code></div>}
            <pre className="inspect-item-text">{rec.body || rec.header}</pre>
          </CollapsibleContent>
        </CollapsibleRoot>
      ))}
    </div>
  );
}

export function formatRuntimeErrorRow(err: Record<string, unknown> | string): string {
  if (typeof err === 'string') return err;
  const head = [
    typeof err.kind === 'string' ? err.kind : null,
    typeof err.source_module === 'string' ? err.source_module : null,
  ].filter(Boolean).join(' · ');
  const msg = typeof err.message === 'string' && err.message
    ? err.message
    : JSON.stringify(err);
  return head ? `${head}: ${msg}` : msg;
}

const RECOVERY_AUDIT_KINDS = new Set([
  'subject_dispatch_reconciled',
  'subject_step_reconciled',
  'dispatch_reconciled',
  'operator_reconciled',
  'recovery_audit',
  'subject_recovery_completed',
]);

/**
 * Separate calm normal recovery audit records (e.g. `subject_dispatch_reconciled`)
 * from actual runtime errors so recovery telemetry never triggers red error boxes.
 */
export function isRecoveryAuditEvent(err: Record<string, unknown> | string | undefined | null): boolean {
  if (!err || typeof err !== 'object') return false;
  const rawKind = typeof err.kind === 'string' ? err.kind.trim().toLowerCase() : '';
  if (!rawKind) return false;
  if (RECOVERY_AUDIT_KINDS.has(rawKind)) return true;
  if (rawKind.includes('unreconciled') || rawKind.includes('failed') || rawKind.includes('error')) {
    return false;
  }
  return /(?:^|[_.-])reconciled$/.test(rawKind) || /^(?:subject_)?recovery(?:[_.-]|$)/.test(rawKind);
}

export function classifyStepRuntimeEvents<T extends Record<string, unknown> | string>(
  events: readonly T[],
): { errors: T[]; recoveries: T[] } {
  const errors: T[] = [];
  const recoveries: T[] = [];
  for (const item of events) {
    if (isRecoveryAuditEvent(item)) recoveries.push(item);
    else errors.push(item);
  }
  return { errors, recoveries };
}

// /api/self 的运行日志按提交顺序从新到旧排列。
export function latestRuntimeError<T extends Record<string, unknown> | string>(events: readonly T[]): T | undefined {
  return events.find((event) => !isRecoveryAuditEvent(event));
}

function RuntimeErrorsFacet({ step }: { step?: StepInspectDto }) {
  const rawEvents = Array.isArray(step?.runtime_errors) ? step.runtime_errors : [];
  if (rawEvents.length === 0) return null;
  const { errors, recoveries } = classifyStepRuntimeEvents(
    rawEvents as Array<Record<string, unknown> | string>,
  );
  const committed = step?.state === 'committed';
  return (
    <div className="inspect-runtime-notes">
      {errors.length > 0 && (
        committed ? (
          <details className="inspect-retry-history">
            <summary className="inspect-retry-summary">
              <span>{t('inspect.historicalRetries')}</span>
              <span className="inspect-facet-meta">{errors.length}</span>
            </summary>
            <ul className="inspect-item-list inspect-note-list">
              {errors.map((err, index) => (
                <li key={`retry-${index}`} className="inspect-note-row">
                  {formatRuntimeErrorRow(err)}
                </li>
              ))}
            </ul>
          </details>
        ) : (
          <div className="inspect-errors" role="alert">
            <div className="inspect-errors-head">{t('inspect.runtimeErrors', { count: errors.length })}</div>
            <ul className="inspect-item-list">
              {errors.map((err, index) => (
                <li key={`err-${index}`} className="inspect-error-row">
                  {formatRuntimeErrorRow(err)}
                </li>
              ))}
            </ul>
          </div>
        )
      )}
      {recoveries.length > 0 && (
        <details className="inspect-recovery-log">
          <summary className="inspect-recovery-summary">
            <span>{t('inspect.recoveryRecords', { count: recoveries.length })}</span>
          </summary>
          <ul className="inspect-item-list inspect-note-list">
            {recoveries.map((rec, index) => (
              <li key={`rec-${index}`} className="inspect-note-row">
                {formatRuntimeErrorRow(rec)}
              </li>
            ))}
          </ul>
        </details>
      )}
    </div>
  );
}

registerInspectFacet({
  id: 'builtin.inputs',
  placement: 'before_body',
  priority: 120,
  render: ({ step }) => <StepInputsFacet step={step} />,
});

registerInspectFacet({
  id: 'builtin.reasoning',
  placement: 'before_body',
  priority: 100,
  render: ({ part, step }) => <ReasoningFacet part={part} step={step} />,
});

registerInspectFacet({
  id: 'builtin.tool_records',
  placement: 'after_body',
  priority: 80,
  render: ({ toolRecords }) => <ToolRecordsFacet records={toolRecords} />,
});

registerInspectFacet({
  id: 'builtin.runtime_errors',
  placement: 'after_body',
  priority: 100,
  render: ({ step }) => <RuntimeErrorsFacet step={step} />,
});
