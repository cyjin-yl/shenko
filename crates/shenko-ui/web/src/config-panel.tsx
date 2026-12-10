import { text as t } from './messages';
import * as React from 'react';
import { Icon } from './icons';
import type { ConfigKeySchema, UiNode } from './projection';
import { Button, ProtoInput } from './ui-kit';

/**
 * The schema-driven configuration panel (VSCode / Zed-style Settings UI).
 *
 * Every row is a fact the service actually reported: the saved desired
 * revision, effective value, the value each consumer adopted, and the value a
 * consumer runs now. Controls are generated strictly from the backend-declared
 * `ConfigKeySchema` (with a Raw JSON escape hatch on every row) so any new
 * namespace/plugin setting appears automatically without hardcoding keys.
 */
interface ConfigEntryRow {
  key: string;
  namespace: string;
  logical_key: string;
  category?: string;
  namespace_title?: string;
  namespace_description?: string;
  application?: string;
  schema?: ConfigKeySchema | null;
  consumers?: string[];
  desired_revision?: number;
  desired_value?: unknown;
  current_value?: unknown;
  effective_value?: unknown;
  current_value_error?: string;
  adoption_status?: string;
  adoptions?: Array<{ consumer_id?: string; adopted_revision?: number; detail?: string }>;
  draft?: string;
  apply_action?: string;
  code?: string;
  error?: string;
}

type Emit = (nodeId: string, actionId: string, payload?: Record<string, unknown>) => void;

function shown(value: unknown): string {
  if (value === undefined) return t('common.unknown');
  if (value === null) return 'null';
  if (typeof value === 'string') return value;
  return JSON.stringify(value);
}

function parseDraftJson(draft: string | undefined): { ok: true; value: unknown } | { ok: false } {
  if (draft === undefined || draft.trim() === '') return { ok: false };
  try {
    return { ok: true, value: JSON.parse(draft) };
  } catch {
    return { ok: false };
  }
}

const ADOPTION_KEYS = {
  adopted: 'config.adoption.adopted',
  pending: 'config.adoption.pending',
  diverged: 'config.adoption.diverged',
  default: 'config.adoption.default',
  unreadable: 'config.adoption.unreadable',
} as const;

function adoptionBadgeLabel(status?: string): string | null {
  if (!status) return null;
  if (Object.hasOwn(ADOPTION_KEYS, status)) {
    return t(ADOPTION_KEYS[status as keyof typeof ADOPTION_KEYS]);
  }
  return status;
}

function applicationBadgeLabel(app?: string): string {
  if (!app) return t('config.applicationUnknown');
  const lower = app.toLowerCase();
  if (lower.includes('restart')) return t('config.restartRequired');
  if (lower.includes('hot') || lower.includes('immediate') || lower.includes('next_step') || lower.includes('live')) {
    return t('config.hotReload');
  }
  return app;
}

function categoryOf(row: ConfigEntryRow): string {
  return (row.category || row.namespace_title || row.namespace || 'general').trim();
}

function TypedControl({
  row,
  labelId,
  disabled,
  emit,
}: {
  row: ConfigEntryRow;
  labelId: string;
  disabled: boolean;
  emit: Emit;
}) {
  const schema = row.schema;
  const control = schema?.control ?? 'json';
  const parsed = parseDraftJson(row.draft);
  const current = parsed.ok
    ? parsed.value
    : (row.effective_value !== undefined ? row.effective_value : schema?.default_value);

  const setJsonValue = (next: unknown) => {
    emit('config', 'config.draft', { entry: row.key, value: JSON.stringify(next) });
  };

  if (control === 'boolean') {
    const checked = current === true;
    return (
      <label className="settings-toggle">
        <input
          type="checkbox"
          aria-labelledby={labelId}
          checked={checked}
          disabled={disabled}
          onChange={(event) => setJsonValue(event.target.checked)}
        />
        <span className="settings-toggle-track" aria-hidden="true" />
        <span className="settings-toggle-state is-mono">{String(checked)}</span>
      </label>
    );
  }

  if (control === 'select' && Array.isArray(schema?.options) && schema.options.length > 0) {
    const serialized = current === undefined ? '' : JSON.stringify(current);
    return (
      <select
        className="settings-select"
        aria-labelledby={labelId}
        disabled={disabled}
        value={serialized}
        onChange={(event) => emit('config', 'config.draft', { entry: row.key, value: event.target.value })}
      >
        {schema.options.map((opt, idx) => {
          const val = JSON.stringify(opt.value);
          return (
            <option key={`${val}-${idx}`} value={val}>
              {opt.label}{opt.description ? ` — ${opt.description}` : ''}
            </option>
          );
        })}
      </select>
    );
  }

  if (control === 'number' || control === 'nullable_number') {
    const isNull = current === null || current === undefined;
    const numericText = typeof current === 'number' && Number.isFinite(current) ? String(current) : '';
    return (
      <div className="settings-number-wrap">
        <input
          type="number"
          className="input is-mono settings-number-input"
          aria-labelledby={labelId}
          disabled={disabled}
          value={numericText}
          placeholder={control === 'nullable_number' ? t('config.unlimited') : t('config.newValue')}
          onChange={(event) => {
            const raw = event.target.value.trim();
            if (raw === '') {
              if (control === 'nullable_number') setJsonValue(null);
              else emit('config', 'config.draft', { entry: row.key, value: '' });
              return;
            }
            const num = Number(raw);
            if (Number.isFinite(num)) setJsonValue(num);
          }}
        />
        {schema?.unit && <span className="settings-unit">{schema.unit}</span>}
        {control === 'nullable_number' && !isNull && !disabled && (
          <Button variant="ghost" size="sm" onClick={() => setJsonValue(null)}>
            {t('config.unsetNull')}
          </Button>
        )}
      </div>
    );
  }

  if (control === 'string') {
    const strValue = typeof current === 'string' ? current : '';
    return (
      <input
        type="text"
        className="input"
        aria-labelledby={labelId}
        disabled={disabled}
        value={strValue}
        placeholder={typeof schema?.default_value === 'string' ? schema.default_value : ''}
        onChange={(event) => setJsonValue(event.target.value)}
      />
    );
  }

  if (control === 'string_list') {
    const list = Array.isArray(current) ? current.map((item) => String(item)) : [];
    return (
      <div className="settings-list-editor" aria-labelledby={labelId}>
        {list.map((item, idx) => (
          <div className="settings-list-row" key={`${idx}`}>
            <input
              type="text"
              className="input is-mono"
              disabled={disabled}
              value={item}
              onChange={(event) => {
                const next = [...list];
                next[idx] = event.target.value;
                setJsonValue(next);
              }}
            />
            {!disabled && (
              <Button
                variant="ghost"
                size="sm"
                onClick={() => setJsonValue(list.filter((_, i) => i !== idx))}
              >
                {t('config.removeItem')}
              </Button>
            )}
          </div>
        ))}
        {!disabled && (
          <Button variant="outline" size="sm" onClick={() => setJsonValue([...list, ''])}>
            {t('config.addItem')}
          </Button>
        )}
      </div>
    );
  }

  return (
    <ProtoInput
      className="input is-mono"
      labelledBy={labelId}
      value={row.draft ?? ''}
      placeholder={t('config.newValue')}
      onValueChange={(detail: { value: string }) => emit('config', 'config.draft', { entry: row.key, value: detail.value })}
    />
  );
}

export function ConfigEntries({ node, emit }: { node: UiNode; emit: Emit }) {
  const labelPrefix = React.useId();
  const rows = ((Array.isArray(node.props.entries) ? node.props.entries : []) as ConfigEntryRow[]).filter(row => row.schema?.control !== 'inference_endpoints');
  const live = node.props.live === true;
  const [query, setQuery] = React.useState('');
  const [category, setCategory] = React.useState<string>('__all__');
  const [rawKeys, setRawKeys] = React.useState<Record<string, boolean>>({});

  const categories = React.useMemo(() => {
    const counts = new Map<string, number>();
    for (const row of rows) {
      const cat = categoryOf(row);
      counts.set(cat, (counts.get(cat) ?? 0) + 1);
    }
    return [...counts.entries()];
  }, [rows]);

  const needle = query.trim().toLowerCase();
  const visibleRows = React.useMemo(() => rows.filter((row) => {
    if (category !== '__all__' && categoryOf(row) !== category) return false;
    if (!needle) return true;
    const hay = [
      row.key,
      row.namespace,
      row.logical_key,
      row.category,
      row.namespace_title,
      row.schema?.title,
      row.schema?.description,
    ].filter(Boolean).join(' ').toLowerCase();
    return hay.includes(needle);
  }), [rows, category, needle]);

  if (node.props.entries_error === true) return <p className="muted is-error">{t('config.entriesUnavailable')}</p>;
  if (rows.length === 0) return <p className="muted">{t('config.entriesEmpty')}</p>;

  const showRail = categories.length > 1;

  return (
    <div className={`settings-shell${showRail ? ' has-rail' : ''}`}>
      <div className="settings-toolbar">
        <div className="inspector-search-wrap">
          <Icon name="search" size={13} />
          <input
            type="search"
            className="inspector-search"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === 'Escape') {
                if (query) setQuery('');
                else (event.currentTarget as HTMLInputElement).blur();
              }
            }}
            placeholder={t('config.searchPlaceholder')}
            aria-label={t('config.searchPlaceholder')}
            spellCheck={false}
          />
          {query && (
            <button
              type="button"
              className="inspector-search-clear"
              aria-label={t('files.searchClear')}
              onClick={() => setQuery('')}
            >
              <Icon name="close" size={12} />
            </button>
          )}
        </div>
      </div>

      <div className="settings-layout">
        {showRail && (
          <nav className="settings-rail" aria-label={t('config.entries')}>
            <button
              type="button"
              className="settings-cat"
              data-active={category === '__all__' ? '' : undefined}
              onClick={() => setCategory('__all__')}
            >
              <span>{t('config.categoryAll')}</span>
              <span className="settings-cat-count">{rows.length}</span>
            </button>
            {categories.map(([cat, count]) => (
              <button
                key={cat}
                type="button"
                className="settings-cat"
                data-active={category === cat ? '' : undefined}
                onClick={() => setCategory(cat)}
              >
                <span>{cat}</span>
                <span className="settings-cat-count">{count}</span>
              </button>
            ))}
          </nav>
        )}

        <div className="settings-list">
          {visibleRows.length === 0 ? (
            <p className="muted">{t('config.noMatches')}</p>
          ) : (
            <ul className="config-entries">
              {visibleRows.map((row) => {
                const adoptions = Array.isArray(row.adoptions) ? row.adoptions : [];
                const labelId = `${labelPrefix}-${encodeURIComponent(row.key)}`;
                const readOnly = row.schema?.read_only === true;
                const hasStructured = Boolean(row.schema?.control && row.schema.control !== 'json' && row.schema.control !== 'object');
                const isRaw = rawKeys[row.key] === true || !hasStructured;
                const adoptionLabel = adoptionBadgeLabel(row.adoption_status);
                const appLabel = applicationBadgeLabel(row.application ?? row.schema?.application);
                return (
                  <li className="config-entry settings-card" key={row.key}>
                    <div className="config-entry-head">
                      <div className="settings-card-title-wrap">
                        <span className="settings-card-title" id={labelId}>
                          {row.schema?.title ?? row.logical_key}
                        </span>
                        <code className="config-key">{row.key}</code>
                      </div>
                      <div className="settings-badges">
                        {adoptionLabel && (
                          <span className="settings-badge" data-status={row.adoption_status}>
                            {adoptionLabel}
                          </span>
                        )}
                        <span className="settings-badge is-quiet">{appLabel}</span>
                        {readOnly && <span className="settings-badge is-quiet">{t('config.readOnly')}</span>}
                        {row.schema?.subject_writable && (
                          <span className="settings-badge is-quiet">{t('config.subjectWritable')}</span>
                        )}
                        {hasStructured && !row.error && (
                          <button
                            type="button"
                            className="settings-raw-toggle"
                            onClick={() => setRawKeys((prev) => ({ ...prev, [row.key]: !prev[row.key] }))}
                          >
                            {isRaw ? t('config.structured') : t('config.rawJson')}
                          </button>
                        )}
                      </div>
                    </div>

                    {row.schema?.description && (
                      <p className="settings-desc">{row.schema.description}</p>
                    )}

                    {row.current_value_error && <p className="muted is-error">{row.current_value_error}</p>}
                    {row.error ? (
                      <p className="muted is-error">{row.code ? `${row.code}: ` : ''}{row.error}</p>
                    ) : (
                      <div className="field-row settings-control-row">
                        <div className="settings-control-main">
                          {isRaw ? (
                            <ProtoInput
                              className="input is-mono"
                              labelledBy={labelId}
                              value={row.draft ?? ''}
                              placeholder={t('config.newValue')}
                              onValueChange={(detail: { value: string }) => emit('config', 'config.draft', { entry: row.key, value: detail.value })}
                            />
                          ) : (
                            <TypedControl row={row} labelId={labelId} disabled={!live || readOnly} emit={emit} />
                          )}
                        </div>
                        <Button
                          variant="outline"
                          size="sm"
                          disabled={!live || !row.apply_action || readOnly}
                          onClick={() => { if (row.apply_action) emit('config', row.apply_action); }}
                        >{t('config.apply')}</Button>
                      </div>
                    )}

                    {/* Saved, effective, adopted and running stay distinct facts; saving is not health. */}
                    <dl className="facts is-compact settings-facts">
                      {row.effective_value !== undefined && (
                        <div className="fact">
                          <dt>{t('config.effectiveValue')}</dt>
                          <dd className="is-mono">
                            {row.effective_value === null && row.schema?.control === 'nullable_number'
                              ? t('config.unlimited')
                              : shown(row.effective_value)}
                          </dd>
                        </div>
                      )}
                      <div className="fact">
                        <dt>{t('config.saved')}</dt>
                        <dd>{row.desired_revision === undefined ? t('common.none') : `revision ${row.desired_revision}`}</dd>
                      </div>
                      <div className="fact">
                        <dt>{t('config.running')}</dt>
                        <dd className="is-mono">{shown(row.current_value)}</dd>
                      </div>
                      <div className="fact">
                        <dt>{t('config.adoption')}</dt>
                        <dd>{adoptions.length === 0
                          ? t('config.noAdoption')
                          : adoptions.map((adoption) => `${adoption.consumer_id ?? t('config.consumerUnknown')} · r${adoption.adopted_revision ?? '?'}`).join(t('common.listSep'))}</dd>
                      </div>
                    </dl>
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      </div>
    </div>
  );
}
