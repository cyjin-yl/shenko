import * as React from 'react';
import { text as t } from './messages';
import { Icon } from './icons';
import { latestRuntimeError, formatRuntimeErrorRow } from './inspect-facets';
import type { SelfView, SubjectBlockedStateView } from './projection';

export type BlockedTone = 'warning' | 'neutral' | 'error';

export type BlockedKind =
  | 'model_unavailable'
  | 'model_rejected'
  | 'model_unconfigured'
  | 'paused'
  | 'pause_requested'
  | 'disk_low'
  | 'step_incomplete'
  | 'other';

export interface BlockedDetailRow {
  readonly label: string;
  readonly value: string;
  readonly mono?: boolean;
}

export interface BlockedBannerModel {
  readonly kind: BlockedKind;
  readonly tone: BlockedTone;
  readonly title: string;
  readonly summary: string;
  readonly statusLabel: string;
  readonly canOpenConfig: boolean;
  readonly detailRows: readonly BlockedDetailRow[];
  readonly eligibilityJson?: string;
}

interface ParsedLegacyReason {
  readonly cleanProse: string;
  readonly eligibility?: Record<string, unknown>;
  readonly pauseState?: 'paused' | 'requested';
  readonly isModelGateTemplate: boolean;
}

const ELIGIBILITY_KEYS = [
  'evidence_present',
  'evidence_fresh',
  'generation_failures',
  'generation_blocked',
  'half_open_until',
  'next_recovery_probe_after',
  'retry_after',
] as const;

function asRecord(value: unknown): Record<string, unknown> | undefined {
  return typeof value === 'object' && value !== null && !Array.isArray(value)
    ? (value as Record<string, unknown>)
    : undefined;
}

function asNonNegativeInt(value: unknown): number | undefined {
  return typeof value === 'number' && Number.isFinite(value) && value >= 0
    ? Math.floor(value)
    : undefined;
}

function asString(value: unknown): string | undefined {
  return typeof value === 'string' && value.trim() ? value.trim() : undefined;
}

function isEligibilityObject(value: unknown): value is Record<string, unknown> {
  const obj = asRecord(value);
  if (!obj) return false;
  return ELIGIBILITY_KEYS.some((key) => Object.hasOwn(obj, key));
}

/**
 * Separate a trailing JSON blob (such as legacy `model_eligibility` appended to
 * `blocked_reason`) from prose so raw JSON never leaks into visible sentences.
 */
export function parseLegacyBlockedReason(raw: string | null | undefined): ParsedLegacyReason {
  if (!raw || !raw.trim()) {
    return { cleanProse: '', isModelGateTemplate: false };
  }
  const trimmed = raw.trim();
  let cleanProse = trimmed;
  let eligibility: Record<string, unknown> | undefined;

  if (trimmed.endsWith('}')) {
    for (let index = trimmed.indexOf('{'); index >= 0; index = trimmed.indexOf('{', index + 1)) {
      const candidate = trimmed.slice(index);
      try {
        const parsed: unknown = JSON.parse(candidate);
        if (isEligibilityObject(parsed)) {
          eligibility = parsed;
          cleanProse = trimmed.slice(0, index).trim();
          break;
        }
      } catch {
        // Keep scanning for the start of the JSON object.
      }
    }
  }

  let pauseState: 'paused' | 'requested' | undefined;
  if (/\bPaused\b/.test(cleanProse)) pauseState = 'paused';
  else if (/\bRequested\b/.test(cleanProse)) pauseState = 'requested';

  const isModelGateTemplate = Boolean(eligibility)
    || cleanProse.includes('CLI pause/resume')
    || cleanProse.includes('DispatchLost')
    || cleanProse.includes('no fresh usability evidence')
    || cleanProse.includes('no configured model');

  return { cleanProse, eligibility, pauseState, isModelGateTemplate };
}

/** Parse RFC3339 timestamps including 9-digit fractional seconds cleanly across engines. */
export function parseIsoTimestampMs(raw: string | null | undefined): number | undefined {
  if (!raw) return undefined;
  const normalized = raw.trim().replace(/(\.\d{3})\d+(?=(?:Z|[+-]\d{2}:\d{2})$)/i, '$1');
  const ms = Date.parse(normalized);
  return Number.isFinite(ms) ? ms : undefined;
}

function pad2(n: number): string {
  return String(n).padStart(2, '0');
}

export function formatShortLocalTime(iso: string, nowMs = Date.now()): string | undefined {
  const ms = parseIsoTimestampMs(iso);
  if (ms === undefined) return undefined;
  const target = new Date(ms);
  const now = new Date(nowMs);
  const hhmm = `${pad2(target.getHours())}:${pad2(target.getMinutes())}`;
  const sameDay = target.getFullYear() === now.getFullYear()
    && target.getMonth() === now.getMonth()
    && target.getDate() === now.getDate();
  if (sameDay) return hhmm;
  return `${pad2(target.getMonth() + 1)}/${pad2(target.getDate())} ${hhmm}`;
}

export function formatFullLocalTime(iso: string): string | undefined {
  const ms = parseIsoTimestampMs(iso);
  if (ms === undefined) return undefined;
  const d = new Date(ms);
  return `${d.getFullYear()}/${pad2(d.getMonth() + 1)}/${pad2(d.getDate())} ${pad2(d.getHours())}:${pad2(d.getMinutes())}:${pad2(d.getSeconds())}`;
}

function normalizeKind(raw: string | undefined): BlockedKind | undefined {
  switch (raw) {
    case 'model_unavailable':
    case 'model_rejected':
    case 'model_unconfigured':
    case 'paused':
    case 'pause_requested':
    case 'disk_low':
    case 'step_incomplete':
    case 'other':
      return raw;
    default:
      return undefined;
  }
}

function normalizeForDedup(value: string): string {
  return parseLegacyBlockedReason(value).cleanProse
    .replace(/\d+/g, '#')
    .replace(/\s+/g, ' ')
    .trim();
}

export function isSelfBlocked(selfInfo?: SelfView | null): boolean {
  if (!selfInfo) return false;
  return selfInfo.status === 'blocked'
    || Boolean(selfInfo.blocked_state)
    || Boolean(selfInfo.blocked_reason)
    || selfInfo.model_configured === false;
}

export function statusLabelForKind(kind: BlockedKind): string {
  switch (kind) {
    case 'model_unavailable': return t('status.waitingModel');
    case 'model_rejected': return t('status.modelRejected');
    case 'model_unconfigured': return t('status.modelUnconfigured');
    case 'paused': return t('status.paused');
    case 'pause_requested': return t('status.pauseRequested');
    case 'disk_low': return t('status.diskLow');
    case 'step_incomplete': return t('status.recovering');
    default: return t('status.blocked');
  }
}

export function formatSubjectStatus(
  selfInfo: SelfView | undefined,
  rawStatus?: string | null,
): string | undefined {
  if (isSelfBlocked(selfInfo)) {
    return describeBlockedBanner(selfInfo).statusLabel;
  }
  const normalized = (rawStatus ?? selfInfo?.status ?? '').trim().toLowerCase();
  if (!normalized || normalized === 'unknown') return undefined;
  switch (normalized) {
    case 'blocked': return t('status.blocked');
    case 'active':
    case 'running': return t('status.running');
    case 'idle': return t('status.idle');
    case 'paused': return t('status.paused');
    default: return rawStatus ?? selfInfo?.status;
  }
}

export function describeBlockedBanner(
  selfInfo: SelfView | undefined,
  nowMs = Date.now(),
): BlockedBannerModel {
  const structured: SubjectBlockedStateView | undefined = selfInfo?.blocked_state ?? undefined;
  const legacy = parseLegacyBlockedReason(selfInfo?.blocked_reason);

  const recentErrors = Array.isArray(selfInfo?.recent_runtime_errors) ? selfInfo.recent_runtime_errors : [];
  const latestErr = latestRuntimeError(recentErrors as Array<Record<string, unknown> | string>);
  const latestErrObj = asRecord(latestErr);
  const latestErrKind = asString(latestErrObj?.kind);
  const latestErrSource = asString(latestErrObj?.source_module);
  const latestErrRawMessage = asString(latestErrObj?.message);
  const latestErrExtra = asRecord(latestErrObj?.extra);
  const latestErrEligibility = isEligibilityObject(latestErrExtra?.model_eligibility)
    ? latestErrExtra.model_eligibility
    : latestErrRawMessage
      ? parseLegacyBlockedReason(latestErrRawMessage).eligibility
      : undefined;

  const eligibility = (isEligibilityObject(structured?.model_eligibility) ? structured.model_eligibility : undefined)
    ?? legacy.eligibility
    ?? latestErrEligibility;

  const generationBlocked = structured?.generation_blocked
    ?? (typeof eligibility?.generation_blocked === 'boolean' ? eligibility.generation_blocked : undefined);
  const generationFailures = asNonNegativeInt(structured?.generation_failures)
    ?? asNonNegativeInt(eligibility?.generation_failures);
  const retryAfter = asString(structured?.retry_after)
    ?? asString(eligibility?.retry_after)
    ?? asString(structured?.next_recovery_probe_after)
    ?? asString(eligibility?.next_recovery_probe_after);
  const pauseState = (structured?.pause_state === 'paused' || structured?.pause_state === 'requested')
    ? structured.pause_state
    : legacy.pauseState;

  let kind: BlockedKind = normalizeKind(structured?.kind) ?? 'other';
  if (!structured?.kind) {
    if (selfInfo?.model_configured === false || legacy.cleanProse.includes('no configured model')) {
      kind = 'model_unconfigured';
    } else if (generationBlocked === true) {
      kind = 'model_rejected';
    } else if (pauseState === 'paused') {
      kind = 'paused';
    } else if (eligibility !== undefined || legacy.isModelGateTemplate) {
      kind = 'model_unavailable';
    } else {
      kind = 'other';
    }
  }

  let tone: BlockedTone = 'warning';
  if (kind === 'paused' || kind === 'pause_requested') {
    tone = 'neutral';
  } else if (kind === 'model_rejected' || kind === 'disk_low' || structured?.severity === 'error') {
    tone = 'error';
  } else if (structured?.severity === 'neutral') {
    tone = 'neutral';
  }

  let retryHint: string | undefined;
  if (retryAfter) {
    const ms = parseIsoTimestampMs(retryAfter);
    if (ms !== undefined) {
      if (ms > nowMs) {
        const short = formatShortLocalTime(retryAfter, nowMs);
        if (short) retryHint = t('blocked.retryAt', { time: short });
      } else {
        retryHint = t('blocked.retryNextProbe');
      }
    }
  }

  let title: string;
  let summary: string;

  switch (kind) {
    case 'model_unavailable':
      if (generationFailures !== undefined && generationFailures > 0) {
        title = t('blocked.title.modelUnavailable');
        summary = retryHint
          ? t('blocked.summary.modelFailuresWithHint', { count: generationFailures, hint: retryHint })
          : t('blocked.summary.modelFailures', { count: generationFailures });
      } else {
        title = t('blocked.title.modelChecking');
        summary = retryHint
          ? t('blocked.summary.modelCheckingWithHint', { hint: retryHint })
          : t('blocked.summary.modelChecking');
      }
      break;
    case 'model_rejected':
      title = t('blocked.title.modelRejected');
      summary = t('blocked.summary.modelRejected');
      break;
    case 'model_unconfigured':
      title = t('blocked.title.modelUnconfigured');
      summary = t('blocked.summary.modelUnconfigured');
      break;
    case 'paused':
      title = t('blocked.title.paused');
      summary = t('blocked.summary.paused');
      break;
    case 'pause_requested':
      title = t('blocked.title.pauseRequested');
      summary = asString(structured?.summary) ?? t('blocked.summary.pauseRequested');
      break;
    case 'disk_low': {
      title = t('blocked.title.diskLow');
      const free = asNonNegativeInt(structured?.free_mib);
      const required = asNonNegativeInt(structured?.required_mib);
      if (free !== undefined && required !== undefined) {
        summary = t('blocked.summary.diskLow', { free, required });
      } else {
        summary = asString(structured?.summary) ?? (legacy.cleanProse || t('blocked.summary.default'));
      }
      break;
    }
    case 'step_incomplete':
      title = t('blocked.title.stepIncomplete');
      summary = asString(structured?.summary) ?? (legacy.cleanProse || t('blocked.summary.default'));
      break;
    default: {
      title = t('blocked.title.default');
      const clean = asString(structured?.summary) ?? (legacy.isModelGateTemplate ? undefined : legacy.cleanProse);
      summary = clean || t('blocked.summary.default');
      break;
    }
  }

  // Deduplicate recent_runtime_errors: suppress only matching prose or
  // confirmed model-gate mirror records so distinct supervisor failures (such
  // as retry-evidence mismatches on step_incomplete) remain visible in Details.
  let distinctErrorText: string | undefined;
  if (latestErr !== undefined) {
    const rawBlock = selfInfo?.blocked_reason ?? structured?.summary ?? '';
    const isModelGateMirror = latestErrKind === 'subject_incarnation_blocked'
      && (isEligibilityObject(latestErrExtra?.model_eligibility)
        || (latestErrRawMessage !== undefined
          && parseLegacyBlockedReason(latestErrRawMessage).isModelGateTemplate));
    const isSameProse = latestErrRawMessage !== undefined
      && rawBlock !== ''
      && normalizeForDedup(latestErrRawMessage) === normalizeForDedup(rawBlock);
    if (!isModelGateMirror && !isSameProse) {
      const cleanedMessage = latestErrRawMessage
        ? (parseLegacyBlockedReason(latestErrRawMessage).cleanProse || latestErrRawMessage.trim())
        : typeof latestErr === 'string'
          ? (parseLegacyBlockedReason(latestErr).cleanProse || latestErr.trim())
          : formatRuntimeErrorRow(latestErr as Record<string, unknown>);
      if (cleanedMessage && cleanedMessage !== summary) {
        distinctErrorText = cleanedMessage;
      }
    }
  }

  const detailRows: BlockedDetailRow[] = [];
  if (latestErrKind) {
    detailRows.push({ label: t('blocked.detail.code'), value: latestErrKind, mono: true });
  }
  if (latestErrSource) {
    detailRows.push({ label: t('blocked.detail.source'), value: latestErrSource, mono: true });
  }
  if (generationFailures !== undefined && generationFailures > 0) {
    detailRows.push({
      label: t('blocked.detail.failures'),
      value: t('blocked.detail.failuresCount', { count: generationFailures }),
    });
  }
  if (retryAfter) {
    const fullLocal = formatFullLocalTime(retryAfter);
    if (fullLocal) {
      detailRows.push({ label: t('blocked.detail.retryAt'), value: fullLocal, mono: true });
    }
  }
  const stepNo = asNonNegativeInt(structured?.step_no) ?? asNonNegativeInt(latestErrObj?.step_no);
  const recordRev = asNonNegativeInt(structured?.record_revision);
  if (stepNo !== undefined) {
    detailRows.push({
      label: t('blocked.detail.step'),
      value: recordRev !== undefined
        ? t('blocked.detail.stepValue', { step: stepNo, revision: recordRev })
        : t('blocked.detail.stepOnly', { step: stepNo }),
    });
  }
  if (pauseState) {
    detailRows.push({
      label: t('blocked.detail.pause'),
      value: t(pauseState === 'paused' ? 'blocked.detail.pausePaused' : 'blocked.detail.pauseRequested'),
    });
  }
  const pendingReconciliations = asNonNegativeInt(selfInfo?.control_reconciliations) ?? 0;
  if (pendingReconciliations > 0) {
    detailRows.push({
      label: t('blocked.detail.reconciliations'),
      value: t('blocked.detail.reconciliationsCount', { count: pendingReconciliations }),
    });
  }
  const checks = asNonNegativeInt(structured?.watchdog_checks);
  const changes = asNonNegativeInt(structured?.observed_changes) ?? 0;
  if (checks !== undefined && (checks > 0 || changes > 0)) {
    detailRows.push({
      label: t('blocked.detail.checks'),
      value: t('blocked.detail.checksValue', { checks, changes }),
    });
  }
  if (distinctErrorText) {
    detailRows.push({ label: t('blocked.detail.latestError'), value: distinctErrorText, mono: true });
  }
  if (kind === 'model_unavailable' || kind === 'model_rejected' || kind === 'paused' || kind === 'step_incomplete') {
    detailRows.push({ label: t('blocked.detail.operatorHint'), value: t('blocked.detail.operatorText') });
  }

  return {
    kind,
    tone,
    title,
    summary,
    statusLabel: statusLabelForKind(kind),
    canOpenConfig: kind === 'model_unconfigured' || kind === 'model_rejected',
    detailRows,
    eligibilityJson: eligibility ? JSON.stringify(eligibility, null, 2) : undefined,
  };
}

export function BlockedBanner({
  selfInfo,
  onOpenConfig,
}: {
  selfInfo?: SelfView;
  onOpenConfig?: () => void;
}) {
  const [expanded, setExpanded] = React.useState(false);
  const model = React.useMemo(() => describeBlockedBanner(selfInfo), [selfInfo]);
  const hasDetails = model.detailRows.length > 0 || Boolean(model.eligibilityJson);
  const iconName = model.tone === 'neutral' ? 'info' : 'warning';

  return (
    <div className="blocked-banner-wrap">
      <div
        className="blocked-banner"
        data-tone={model.tone}
        data-kind={model.kind}
        role={model.tone === 'error' ? 'alert' : 'status'}
        aria-live="polite"
      >
        <div className="blocked-banner-bar">
          <span className="blocked-banner-icon" aria-hidden="true">
            <Icon name={iconName} size={16} />
          </span>
          <div className="blocked-banner-copy">
            <strong className="blocked-banner-title">{model.title}</strong>
            <p className="blocked-banner-summary">{model.summary}</p>
          </div>
          <div className="blocked-banner-actions">
            {model.canOpenConfig && onOpenConfig && (
              <button
                type="button"
                className="blocked-banner-action"
                onClick={onOpenConfig}
              >
                {t('blocked.openConfig')}
              </button>
            )}
            {hasDetails && (
              <button
                type="button"
                className="blocked-banner-toggle"
                aria-expanded={expanded}
                onClick={() => setExpanded((open) => !open)}
              >
                <span>{t(expanded ? 'blocked.detailsHide' : 'blocked.detailsToggle')}</span>
                <Icon name="chevron" size={12} />
              </button>
            )}
          </div>
        </div>
        {expanded && hasDetails && (
          <div className="blocked-banner-details">
            {model.detailRows.length > 0 && (
              <dl className="blocked-banner-kv">
                {model.detailRows.map((row) => (
                  <div className="blocked-banner-kv-row" key={row.label}>
                    <dt>{row.label}</dt>
                    <dd className={row.mono ? 'is-mono' : undefined}>{row.value}</dd>
                  </div>
                ))}
              </dl>
            )}
            {model.eligibilityJson && (
              <div className="blocked-banner-json-block">
                <div className="blocked-banner-json-label">{t('blocked.detail.eligibilityJson')}</div>
                <pre className="blocked-banner-json"><code>{model.eligibilityJson}</code></pre>
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
}
