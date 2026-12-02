import { text as t } from './messages';
import * as React from 'react';
import type {
  BuildManifest,
  MemoryBackingLink,
  MemoryFacet,
  MemoryIntentView,
  MemoryView,
  OpenedWork,
  OwnerState,
  PlaygroundView,
  TaskSummary,
  TimelinePart,
  UiNode,
  UiProjection,
} from './projection';
import { ConfigEntries } from './config-panel';
import { TaskHierarchy, PendingDecisionBanner, type PendingDecisionNotice } from './inspector-trees';
import { PlaygroundWidgets } from './playground-widgets';
import type { DemoWidgetPreview, TrajectoryResponse } from './threads';
import {
  readContentRevisionDisclosure,
  readRevisionDisclosure,
  type ContentRevisionDisclosure,
  type RevisionDisclosure,
} from './revision-disclosure';
import { Icon } from './icons';
import {
  Button,
  CollapsibleContent,
  CollapsibleRoot,
  CollapsibleTrigger,
  DrawerContent,
  DrawerDescription,
  DrawerHeader,
  DrawerMask,
  DrawerRoot,
  DrawerTitle,
  Note,
  ProtoInput,
  ScrollBox,
  connectionAnnouncement,
  firstLine,
  formatCompactAge,
  formatStamp,
  formatStampMs,
  formatTime,
  type Emit,
} from './ui-kit';

/**
 * The on-demand surfaces: one page
 * shape for all of them — wrapped in Proto-UI ScrollBox so no native browser
 * scrollbar ever appears inside the Inspector. Every value is the interface's
 * own; empty, unavailable and error are three different sentences, never a
 * placeholder row.
 */
function Page({ title, lead, hidden, className, children }: {
  title: string; lead: string; hidden: boolean; className?: string; children: React.ReactNode;
}) {
  return (
    <section className={['page', className].filter(Boolean).join(' ')} hidden={hidden} aria-label={title}>
      <ScrollBox className="page-scroll" viewportClassName="page-viewport">
        <div className="page-column">
          <header className="page-head">
            <h2>{title}</h2>
            <p>{lead}</p>
          </header>
          {children}
        </div>
      </ScrollBox>
    </section>
  );
}

function Group({ title, children, aside }: { title: string; children: React.ReactNode; aside?: React.ReactNode }) {
  return (
    <section className="group">
      <header className="group-head"><h3>{title}</h3>{aside}</header>
      {children}
    </section>
  );
}

export function TasksSurface({ node, ownerKey, onOpenThread, pendingDecision, loadTrajectory }: {
  node?: UiNode;
  ownerKey: string;
  onOpenThread?: (threadId: string) => void;
  pendingDecision?: PendingDecisionNotice;
  loadTrajectory?: (taskId: string) => Promise<TrajectoryResponse>;
}) {
  if (!node) return null;
  const data = node.props.data;
  const items: TaskSummary[] = Array.isArray(data?.items) ? data.items : [];
  return (
    <Page title={t('config.tasks')} lead={t('config.tasksLead')} hidden={node.props.hidden}>
      {node.props.error
        ? <Note tone="error" text={t('config.tasksUnavailable')} />
        : data?.available === false
          ? <Note text={data?.note || t('config.tasksMissing')} />
          : items.length === 0
            ? <>
              {pendingDecision && <PendingDecisionBanner decision={pendingDecision} />}
              <Note text={data?.note || t('config.tasksEmpty')} />
            </>
            : <TaskHierarchy
              key={ownerKey}
              tasks={items}
              onOpenThread={onOpenThread}
              pendingDecision={pendingDecision}
              loadTrajectory={loadTrajectory}
            />}
    </Page>
  );
}

export interface MemoryItemRendererPlugin {
  id: string;
  priority: number;
  matches(item: Record<string, unknown>, providerId?: string): boolean;
  render(
    item: Record<string, unknown>,
    ctx: { onOpenFileLink?: (mountId: string, relativePath?: string) => void },
  ): React.ReactNode;
}

const memoryItemRenderers = new Map<string, MemoryItemRendererPlugin>();

/** Register a pluggable renderer for a memory plugin's items. */
export function registerMemoryItemRenderer(plugin: MemoryItemRendererPlugin): () => void {
  memoryItemRenderers.set(plugin.id, plugin);
  return () => {
    if (memoryItemRenderers.get(plugin.id) === plugin) memoryItemRenderers.delete(plugin.id);
  };
}

function resolveMemoryItemRenderer(
  item: Record<string, unknown>,
  providerId?: string,
): MemoryItemRendererPlugin | undefined {
  return [...memoryItemRenderers.values()]
    .sort((a, b) => b.priority - a.priority || a.id.localeCompare(b.id))
    .find((plugin) => plugin.matches(item, providerId));
}

const MEMORY_STATUS_KEYS = {
  current: 'memory.status.current',
  superseded: 'memory.status.superseded',
  forgotten: 'memory.status.forgotten',
} as const;

const MEMORY_INTENT_KEYS = {
  accepted: 'memory.intent.accepted',
  committed: 'memory.intent.committed',
  conflicted: 'memory.intent.conflicted',
  failed: 'memory.intent.failed',
} as const;

function memoryStatusLabel(status: unknown): string | null {
  if (typeof status !== 'string' || !status) return null;
  if (Object.hasOwn(MEMORY_STATUS_KEYS, status)) {
    return t(MEMORY_STATUS_KEYS[status as keyof typeof MEMORY_STATUS_KEYS]);
  }
  return status;
}

function memoryIntentStateLabel(state: unknown): string {
  const raw = String(state ?? '');
  if (Object.hasOwn(MEMORY_INTENT_KEYS, raw)) {
    return t(MEMORY_INTENT_KEYS[raw as keyof typeof MEMORY_INTENT_KEYS]);
  }
  return raw || t('common.unknown');
}

function readBackingLink(raw: unknown): MemoryBackingLink | null {
  if (!raw || typeof raw !== 'object') return null;
  const obj = raw as Record<string, unknown>;
  if (typeof obj.kind !== 'string' || !obj.kind) return null;
  return {
    kind: obj.kind,
    label: typeof obj.label === 'string' ? obj.label : undefined,
    mount_id: typeof obj.mount_id === 'string' ? obj.mount_id : undefined,
    relative_path: typeof obj.relative_path === 'string' ? obj.relative_path : undefined,
    ref_id: typeof obj.ref_id === 'string' ? obj.ref_id : undefined,
  };
}

function readFacets(raw: unknown): MemoryFacet[] {
  if (!Array.isArray(raw)) return [];
  return raw.flatMap((entry) => {
    if (!entry || typeof entry !== 'object') return [];
    const obj = entry as Record<string, unknown>;
    if (typeof obj.label !== 'string' || typeof obj.value !== 'string') return [];
    return [{ label: obj.label, value: obj.value }];
  });
}

function formatMemoryTime(memory: Record<string, unknown>): { title: string; label: string } {
  if (typeof memory.created_at_ms === 'number' && Number.isFinite(memory.created_at_ms)) {
    const iso = new Date(memory.created_at_ms).toISOString();
    return { title: formatStampMs(memory.created_at_ms), label: formatCompactAge(iso) };
  }
  return { title: formatStamp(memory.created_at), label: formatCompactAge(memory.created_at) };
}

export function MemorySurface({ node, onOpenFileLink }: {
  node?: UiNode;
  onOpenFileLink?: (mountId: string, relativePath?: string) => void;
}) {
  const [query, setQuery] = React.useState('');
  if (!node) return null;
  const data = node.props.data as MemoryView | undefined;
  const provider = data?.provider;
  const providerId = provider?.id;
  const counts = data?.counts;
  const items = Array.isArray(data?.items) ? data.items : [];
  const intents: MemoryIntentView[] = Array.isArray(data?.intents) ? data.intents : [];
  const needle = query.trim().toLowerCase();

  const visibleItems = needle
    ? items.filter((memory) => {
      const facets = readFacets(memory.facets).flatMap((f) => [f.label, f.value]);
      const hay = [
        memory.kind, memory.status, memory.scope, memory.source, memory.applicability,
        memory.content, memory.text, memory.summary, memory.title, ...facets,
      ].filter(Boolean).join(' ').toLowerCase();
      return hay.includes(needle);
    })
    : items;

  const visibleIntents = needle
    ? intents.filter((intent) => {
      const hay = [intent.kind, intent.knowledge_kind, intent.scope, intent.state, intent.reason, intent.content]
        .filter(Boolean).join(' ').toLowerCase();
      return hay.includes(needle);
    })
    : intents;

  const totalIntents = counts
    ? counts.intents_accepted + counts.intents_committed + counts.intents_conflicted + counts.intents_failed
    : intents.length;

  return (
    <Page title={t('config.memory')} lead={t('config.memoryLead')} hidden={node.props.hidden}>
      {node.props.error
        ? <Note tone="error" text={t('config.memoryUnavailable')} />
        : <>
          {provider === null && <Note text={data?.note || t('memory.providerMissing')} />}
          {provider && (
            <div className="memory-provider-bar">
              <span className="memory-provider-name">
                {t('memory.providerLabel', { name: provider.title || provider.id })}
              </span>
              {Array.isArray(provider.capabilities) && provider.capabilities.length > 0 && (
                <span className="memory-provider-caps">
                  {provider.capabilities.map((cap) => (
                    <span key={cap} className="memory-chip is-quiet">{cap}</span>
                  ))}
                </span>
              )}
            </div>
          )}

          {counts && (
            <div className="memory-counts">
              <span className="memory-count-pill">{t('memory.countLive', { count: counts.live_entries })}</span>
              <span className="memory-count-pill is-quiet">{t('memory.countRetired', { count: counts.retired_entries })}</span>
              <span className="memory-count-pill is-quiet">{t('memory.countIntents', { count: totalIntents })}</span>
            </div>
          )}

          {(items.length > 0 || intents.length > 0) && (
            <div className="memory-controls">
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
                  placeholder={t('memory.searchPlaceholder')}
                  aria-label={t('memory.searchPlaceholder')}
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
              <span className="inspector-section-stat">
                {needle
                  ? t('files.filteredCount', { shown: visibleItems.length, total: items.length })
                  : t('files.itemsCount', { count: items.length })}
              </span>
            </div>
          )}

          {items.length === 0 && intents.length === 0 && provider !== null ? (
            <Note text={data?.note || t('config.memoryEmpty')} />
          ) : (
            <>
              {items.length > 0 && (
                <Group title={t('memory.sectionEntries')} aside={<span className="inspector-count-text">{visibleItems.length}</span>}>
                  {visibleItems.length === 0 ? (
                    <Note text={t('memory.noMatches')} />
                  ) : (
                    <ul className="rows is-inset">
                      {visibleItems.map((memory, index) => {
                        const plugin = resolveMemoryItemRenderer(memory, providerId);
                        if (plugin) {
                          return (
                            <li className="row is-stacked" key={String(memory.id ?? index)}>
                              {plugin.render(memory, { onOpenFileLink })}
                            </li>
                          );
                        }
                        const statusLabel = memoryStatusLabel(memory.status);
                        const backing = readBackingLink(memory.backing_link);
                        const facets = readFacets(memory.facets);
                        const stamp = formatMemoryTime(memory);
                        const confidence = typeof memory.confidence === 'number' && Number.isFinite(memory.confidence)
                          ? memory.confidence.toFixed(2)
                          : typeof memory.confidence === 'string' && memory.confidence
                            ? memory.confidence
                            : null;
                        return (
                          <li className="row is-stacked" key={String(memory.id ?? index)}>
                            <span className="row-main">
                              <span className="row-sub is-top">
                                <span className="memory-meta-tags">
                                  {/* `kind` is a learnable hint, never the entry's content. */}
                                  {memory.kind ? <span className="memory-kind-tag">{String(memory.kind)}</span> : null}
                                  {statusLabel && (
                                    <span className="memory-status-tag" data-status={String(memory.status)}>
                                      {statusLabel}
                                    </span>
                                  )}
                                  {typeof memory.scope === 'string' && memory.scope && (
                                    <span className="memory-chip is-quiet">{t('memory.scope', { scope: memory.scope })}</span>
                                  )}
                                  {confidence && (
                                    <span className="memory-chip is-quiet">{t('memory.confidence', { value: confidence })}</span>
                                  )}
                                </span>
                                <time title={stamp.title}>{stamp.label}</time>
                              </span>
                              <span className="row-text">{String(memory.content ?? memory.text ?? memory.summary ?? memory.title ?? '—')}</span>
                              {(typeof memory.source === 'string' || typeof memory.applicability === 'string' || facets.length > 0 || backing) && (
                                <span className="memory-extra-row">
                                  {typeof memory.source === 'string' && memory.source && (
                                    <span className="memory-chip is-quiet">{t('memory.source', { source: memory.source })}</span>
                                  )}
                                  {typeof memory.applicability === 'string' && memory.applicability && (
                                    <span className="memory-chip is-quiet">{t('memory.applicability', { value: memory.applicability })}</span>
                                  )}
                                  {facets.map((facet, fi) => (
                                    <span key={`${facet.label}-${fi}`} className="memory-chip is-quiet">
                                      {facet.label}: {facet.value}
                                    </span>
                                  ))}
                                  {backing?.kind === 'file_mount' && backing.mount_id && onOpenFileLink && (
                                    <button
                                      type="button"
                                      className="memory-link-btn"
                                      onClick={() => onOpenFileLink(backing.mount_id!, backing.relative_path)}
                                    >
                                      <Icon name="files" size={12} />
                                      <span>{backing.label || t('memory.openInFiles')}</span>
                                    </button>
                                  )}
                                  {backing && backing.kind !== 'file_mount' && backing.ref_id && (
                                    <code className="memory-chip is-quiet">
                                      {backing.label ? `${backing.label}: ` : ''}{backing.ref_id}
                                    </code>
                                  )}
                                </span>
                              )}
                              <RevisionDisclosureView disclosure={readRevisionDisclosure(memory.disclosure)} />
                              <ContentRevisionDisclosureView revision={readContentRevisionDisclosure(memory.revision_disclosure)} />
                            </span>
                          </li>
                        );
                      })}
                    </ul>
                  )}
                </Group>
              )}

              {(intents.length > 0 || (items.length === 0 && provider === null)) && (
                <Group title={t('memory.sectionIntents')} aside={<span className="inspector-count-text">{visibleIntents.length}</span>}>
                  {visibleIntents.length === 0 ? (
                    <Note text={needle ? t('memory.noMatches') : t('memory.intentsEmpty')} />
                  ) : (
                    <ul className="rows is-inset memory-intents-list">
                      {visibleIntents.map((intent) => {
                        const ts = intent.updated_at_ms ?? intent.created_at_ms;
                        const stamp = typeof ts === 'number' && Number.isFinite(ts)
                          ? { title: formatStampMs(ts), label: formatCompactAge(new Date(ts).toISOString()) }
                          : { title: '', label: '' };
                        return (
                          <li className="row is-stacked" key={intent.intent_id}>
                            <span className="row-main">
                              <span className="row-sub is-top">
                                <span className="memory-meta-tags">
                                  <span className="memory-intent-badge" data-state={intent.state}>
                                    {memoryIntentStateLabel(intent.state)}
                                  </span>
                                  {(intent.knowledge_kind || intent.kind) && (
                                    <span className="memory-kind-tag">{intent.knowledge_kind || intent.kind}</span>
                                  )}
                                  {intent.scope && (
                                    <span className="memory-chip is-quiet">{t('memory.scope', { scope: intent.scope })}</span>
                                  )}
                                </span>
                                {stamp.label && <time title={stamp.title}>{stamp.label}</time>}
                              </span>
                              {intent.content && <span className="row-text">{intent.content}</span>}
                              {intent.reason && <span className="muted is-error">{intent.reason}</span>}
                            </span>
                          </li>
                        );
                      })}
                    </ul>
                  )}
                </Group>
              )}
            </>
          )}
        </>}
    </Page>
  );
}

/**
 * Renders the server's taste disclosure verbatim: retained-version count and
 * latest modification by default, full text only when the request asked for a
 * specific revision. A missing projection stays missing.
 */
function RevisionDisclosureView({ disclosure }: { disclosure: RevisionDisclosure | null }) {
  if (!disclosure) return null;
  const facts: string[] = [];
  if (disclosure.older_versions !== null) facts.push(t('revision.older', { count: disclosure.older_versions }));
  if (disclosure.latest_modified_at_ms !== null) facts.push(t('revision.modified', { time: formatStampMs(disclosure.latest_modified_at_ms) }));
  if (disclosure.selected !== null) facts.push(t('revision.selected', { revision: disclosure.selected }));
  if (disclosure.written_at_ms !== null) facts.push(t('revision.written', { time: formatStampMs(disclosure.written_at_ms) }));
  if (facts.length === 0 && !disclosure.full_text) return null;
  return <div className="revision" data-revision-family={disclosure.family}>
    {facts.length ? <span>{facts.join(' · ')}</span> : null}
    {disclosure.content_digest ? <code>{disclosure.content_digest.slice(0, 12)}</code> : null}
    {disclosure.full_text ? <div className="revision-full">
      <h4>{t('revision.full', { revision: disclosure.full_text.revision, written: disclosure.full_text.written_at_ms !== null ? ` · ${t('revision.written', { time: formatStampMs(disclosure.full_text.written_at_ms) })}` : '' })}</h4>
      {disclosure.full_text.text !== null
        ? <p>{disclosure.full_text.text}</p>
        : <small>{t('revision.unparsed')}</small>}
    </div> : null}
    {disclosure.full_text_unreadable ? <small>{t('revision.unreadable')}</small> : null}
  </div>;
}

/** Store-level revision summary exactly as projected; no derived chain. */
function ContentRevisionDisclosureView({ revision }: { revision: ContentRevisionDisclosure | null }) {
  if (!revision) return null;
  return <div className="revision">
    <span>{t('revision.summary', { count: revision.old_version_count, time: formatStampMs(revision.latest_modified_at_ms) })}</span>
    <code>{revision.latest_digest.slice(0, 12)}</code>
  </div>;
}

/** Compiler facts exactly as the build recorded them; nothing is inferred. */
function compilerLabel(compiler: BuildManifest['compiler'] | undefined): string {
  if (!compiler) return t('compiler.missing');
  const runtime = compiler.runtime_imported === true ? t('compiler.imported') : t('compiler.notImported');
  if (compiler.status !== 'build_time_compiled') return t('compiler.status', { status: compiler.status, runtime });
  const names = (compiler.prototypes ?? []).map((prototype) => prototype.name);
  const profile = compiler.profile ?? t('compiler.profileUnknown');
  if (names.length === 0) return t('compiler.noPrototypes', { profile, runtime });
  return t('compiler.prototypes', { count: names.length, names: names.join(', '), profile, runtime });
}

function Fact({ label, value, mono = false }: { label: string; value: string; mono?: boolean }) {
  return <div className="fact"><dt>{label}</dt><dd className={mono ? 'is-mono' : undefined} title={value}>{value}</dd></div>;
}

function wsUrl(): string {
  if (!location.host) return t('common.unavailable');
  return `${location.protocol === 'https:' ? 'wss:' : 'ws:'}//${location.host}/ws`;
}

export function ConfigSurface({ node, projection, emit }: { node?: UiNode; projection: UiProjection; emit: Emit }) {
  if (!node) return null;
  const config = node.props.config;
  const self = node.props.self;
  const manifest = node.props.manifest as BuildManifest | undefined;
  const unknown = (value: unknown) => value === undefined || value === null || value === '' || value === 'unknown' ? t('common.unknown') : String(value);
  const caps = projection.capabilities;
  const modelValue = node.props.config_error ? t('config.apiUnavailable') : unknown(config?.model);
  const authMode = config?.auth_mode ?? self?.auth_mode;
  const apiKeyValue = authMode === 'local_model'
    ? t('config.authLocal')
    : authMode === 'api_key'
      ? t('config.authApiKey')
      : authMode === 'unconfigured'
        ? t('config.authUnconfigured')
        : typeof config?.api_key_configured === 'boolean'
          ? (config.api_key_configured ? t('config.keyConfigured') : t('config.keyMissing'))
          : t('common.unknown');
  const unknownText = t('common.unknown');
  const subjectStateValue = unknown(self?.status);
  const commitValue = node.props.step ? t('config.commit', { step: node.props.step }) : t('config.noCommit');
  return (
    <Page title={t('config.title')} lead={t('config.lead')} hidden={node.props.hidden} className="config">
      <dl className="inspector-kv-list" aria-label={t('config.title')}>
        <div className="inspector-kv-row">
          <dt>{t('config.model')}</dt>
          <dd className={modelValue === unknownText ? 'is-muted' : undefined} title={modelValue}>{modelValue}</dd>
        </div>
        <div className="inspector-kv-row">
          <dt>{t('config.subjectState')}</dt>
          <dd className={subjectStateValue === unknownText ? 'is-muted' : undefined}>{subjectStateValue}</dd>
        </div>
        {self?.blocked_reason && (
          <div className="inspector-kv-row">
            <dt>{t('inspect.blockedTitle')}</dt>
            <dd className="is-error">{self.blocked_reason}</dd>
          </div>
        )}
        <div className="inspector-kv-row">
          <dt>{t('config.latestCommit')}</dt>
          <dd className={!node.props.step ? 'is-muted' : undefined}>{commitValue}</dd>
        </div>
        <div className="inspector-kv-row">
          <dt>API key</dt>
          <dd className={apiKeyValue === unknownText ? 'is-muted' : undefined}>{apiKeyValue}</dd>
        </div>
      </dl>

      <Group title={t('config.entries')}>
        <ConfigEntries node={node} emit={emit} />
      </Group>

      <div className="inspector-disclosures">
        <CollapsibleRoot className="inspector-disclosure">
          <CollapsibleTrigger className="inspector-disclosure-trigger">
            <Icon name="chevron" size={13} />
            <span>{t('inspector.capabilities')}</span>
            <span className="inspector-disclosure-meta">
              {caps.append ? t('composer.append') : t('common.unavailable')}
              {caps.steer ? ` · ${t('composer.steer')}` : ''}
            </span>
          </CollapsibleTrigger>
          <CollapsibleContent className="inspector-disclosure-body">
            <dl className="facts is-compact">
              <Fact label={t('composer.append')} value={caps.append ? caps.durable_input_receipts ? t('config.durableAvailable') : t('config.transportAvailable') : t('common.unavailable')} />
              <Fact label={t('config.steer')} value={caps.steer ? t('config.boundaryAvailable') : t('config.notOffered')} />
              <Fact label={t('config.selectionReceipt')} value={caps.durable_input_receipts ? t('config.storeReceipt') : t('common.unavailable')} />
              <Fact label={t('config.streaming')} value={caps.streaming ? t('config.streamingAvailable') : t('config.committedOnly')} />
              <Fact label={t('config.replay')} value={caps.committed_replay ? t('config.connected') : t('common.unknown')} />
            </dl>
          </CollapsibleContent>
        </CollapsibleRoot>

        <CollapsibleRoot className="inspector-disclosure">
          <CollapsibleTrigger className="inspector-disclosure-trigger">
            <Icon name="chevron" size={13} />
            <span>{t('inspector.runtimeBuild')}</span>
            <span className="inspector-disclosure-meta">
              {manifest ? manifest.upstream.commit.slice(0, 8) : unknown(node.props.server_version)}
            </span>
          </CollapsibleTrigger>
          <CollapsibleContent className="inspector-disclosure-body">
            <dl className="facts is-compact">
              <Fact label={t('config.transport')} value={projection.source === 'demo' ? t('transport.demo') : connectionAnnouncement(node.props.connection)} />
              <Fact label="Runtime generation" value={unknown(config?.generation)} mono />
              <Fact label={t('config.serverVersion')} value={unknown(node.props.server_version)} mono />
              <Fact label={t('config.dataDirectory')} value={unknown(config?.data_dir)} mono />
              <Fact label="WebSocket" value={wsUrl()} mono />
              <Fact label="Subject ID" value={projection.subject_id ?? t('common.unknown')} mono />
            </dl>
            {manifest ? <dl className="facts is-compact">
              <Fact label="Proto-UI" value={manifest.upstream.commit} mono />
              <Fact label={t('config.packages')} value={manifest.packages.join(' · ')} mono />
              <Fact label={t('config.families')} value={manifest.adopted_families.join(', ')} />
              <Fact label="Compiler" value={compilerLabel(manifest.compiler)} />
            </dl> : <Note text={t('config.manifestMissing')} />}
            <p className="links">
              <a href="/assets/licenses/PROTO-UI-LICENSE" target="_blank" rel="noreferrer">{t('config.protoLicense')}</a>
              <a href="/assets/licenses/SHADCN-NOTICES.md" target="_blank" rel="noreferrer">{t('config.shadcnLicense')}</a>
              <a href="/assets/licenses/REACT-LICENSE" target="_blank" rel="noreferrer">{t('config.reactLicense')}</a>
            </p>
          </CollapsibleContent>
        </CollapsibleRoot>
      </div>
    </Page>
  );
}

export function PlaygroundSurface({
  node, ownerKey, demo = false, theme = 'dark', getDemoPreview, onOpenWork, onInspectWork,
}: {
  node?: UiNode;
  ownerKey: string;
  demo?: boolean;
  theme?: 'light' | 'dark';
  getDemoPreview?: (artifactId: string, theme: 'light' | 'dark') => DemoWidgetPreview | undefined;
  onOpenWork?: (artifactId: string) => void;
  onInspectWork?: (artifactId: string) => void;
}) {
  if (!node) return null;
  const playground: PlaygroundView | undefined = node.props.playground;
  const roots = Array.isArray(playground?.roots) ? playground.roots : [];
  const artifacts = Array.isArray(playground?.artifacts) ? playground.artifacts : [];
  return (
    <Page title="Playground" lead={t('work.playgroundLead')} hidden={node.props.hidden}>
      {node.props.error
        ? <Note tone="error" text={t('work.apiUnavailable')} />
        : playground?.available === false
          ? <Note text={t('work.storeRequired')} />
          : <>
            {artifacts.length === 0 ? <Note text={t('work.empty')} /> : (
              <PlaygroundWidgets
                key={ownerKey}
                artifacts={artifacts}
                ownerKey={ownerKey}
                demo={demo}
                theme={theme}
                getDemoPreview={getDemoPreview}
                onOpenWork={onOpenWork}
                onInspectWork={onInspectWork}
              />
            )}
            {roots.length > 0 && (
              <Group title={t('work.rootTitle')} aside={<span className="inspector-count-text">{roots.length}</span>}>
                <ul className="rows is-inset">{roots.map((root) => (
                  <li className="row" key={String(root.artifact_id)}>
                    <span className="row-main">
                      <span className="row-title">{String(root.root)}</span>
                      <code className="row-sub">{String(root.artifact_id)} · {String(root.identity).slice(0, 16)}…</code>
                    </span>
                  </li>
                ))}</ul>
              </Group>
            )}
          </>}
    </Page>
  );
}

const SECTION_LABELS: Record<string, string> = { status: t('config.currentStatus'), activity: t('config.recentCommits'), artifacts: t('config.artifacts'), devices: t('config.devices') };

/** True while the viewport is phone-sized, where sheets rise from the bottom. */
function useCompactViewport(): boolean {
  const query = '(max-width: 719px)';
  const [compact, setCompact] = React.useState(() => typeof matchMedia === 'function' && matchMedia(query).matches);
  React.useEffect(() => {
    if (typeof matchMedia !== 'function') return;
    const list = matchMedia(query);
    const update = () => setCompact(list.matches);
    list.addEventListener('change', update);
    return () => list.removeEventListener('change', update);
  }, []);
  return compact;
}

const NAMING_KEYS = {
  self_chosen: 'identity.naming.self_chosen',
  user_given: 'identity.naming.user_given',
  unnamed: 'identity.naming.unnamed',
} as const;

/**
 * The subject's card, opened from its name in the top bar (the upstream shadcn
 * drawer family owns focus containment, Escape and the mask).
 *
 * It reads like a contact card: who the subject is, where its name came from,
 * and one way to talk to it. The name is shown, not edited here: the subject
 * owns it, so the reader asks for a new one in the conversation and the
 * subject adopts it there. The sheet rises from the side the reader reached
 * for (the name sits top-left), or from the bottom on a phone, so it never
 * covers the toolbar and inspector it did not come from.
 */
export function ContextPanel({ node, projection, emit, onMessage }: {
  node: UiNode; projection: UiProjection; emit: Emit; onMessage: () => void;
}) {
  const open = Boolean(node.props.open);
  const compact = useCompactViewport();
  const identity = projection.identity;
  const name = identity?.display_name;
  const naming = identity?.naming && Object.hasOwn(NAMING_KEYS, identity.naming)
    ? t(NAMING_KEYS[identity.naming as keyof typeof NAMING_KEYS])
    : undefined;
  const revision = identity?.revision ? t('identity.revision', { revision: identity.revision }) : t('identity.unknownRevision');
  return (
    <DrawerRoot
      className="sheet-root"
      open={open}
      a11yLabel={t('subject.details')}
      onOpenChange={(detail: { open: boolean }) => {
        if (detail.open !== open) emit('context', 'panel.toggle');
      }}
    >
      <DrawerMask className="sheet-mask" />
      <DrawerContent side={compact ? 'bottom' : 'left'} className={`sheet subject-card${compact ? ' is-bottom' : ''}`}>
        <DrawerHeader className="card-head">
          <Button variant="ghost" size="icon" className="card-close" label={t('identity.close')} onClick={() => emit('context', 'panel.toggle')}>
            <Icon name="close" />
          </Button>
          <span className="avatar card-avatar" aria-hidden="true">
            <span className="monogram role-subject">{name ? Array.from(name.trim())[0] : '·'}</span>
          </span>
          <DrawerTitle className="card-name">{name || t('subject.unnamed')}</DrawerTitle>
          <DrawerDescription className="card-sub">{naming ? `${naming} · ${revision}` : revision}</DrawerDescription>
          <button type="button" className="card-action" onClick={onMessage}>
            <Icon name="chat" size={20} />
            <span>{t('subject.message')}</span>
          </button>
          <p className="card-hint">{t('identity.renameHint')}</p>
        </DrawerHeader>
        <ScrollBox className="sheet-scroll" viewportClassName="sheet-body">
          <OpenedWorkPanel node={node} emit={emit} />
          <div className="card-group">
            {(node.props.sections as UiNode[]).map((section) => (
              <PanelSection key={section.node_id} section={section} node={node} emit={emit} />
            ))}
          </div>
          <OwnershipSection node={node} emit={emit} />
        </ScrollBox>
      </DrawerContent>
    </DrawerRoot>
  );
}

/// Who owns this installation, reported as the fact it is: claimed, pending,
/// unclaimed, or no ownership mechanism installed. Only an unclaimed
/// installation asks for anything, and what it asks for is a credential, which
/// is why this stays a field rather than a message: a credential must not
/// enter the conversation the subject reads and remembers.
function OwnershipSection({ node, emit }: { node: UiNode; emit: Emit }) {
  const owner = node.props.owner_state as OwnerState | undefined;
  const claimDraft = (node.props.claim_draft ?? '') as string;
  const claimRef = node.props.owner_claim_ref as string | undefined;
  if (owner?.available === false) {
    return <section className="card-section"><Note text={t('owner.unavailable')} /></section>;
  }
  const state = owner?.claimed === true ? t('owner.claimed') : owner?.claim_pending === true ? t('owner.pending') : t('owner.unclaimed');
  return (
    <section className="card-section" aria-labelledby="owner-section-label">
      <div className="card-row">
        <span className="card-row-label" id="owner-section-label">{t('owner.section')}</span>
        <span className="card-row-value">{state}</span>
      </div>
      {owner?.claimed !== true && (
        <>
          <div className="field-row card-claim">
            <ProtoInput
              className="input"
              labelledBy="owner-section-label"
              value={claimDraft}
              placeholder={t('owner.credential')}
              onValueChange={(detail: { value: string }) => emit(node.node_id, node.props.owner_claim_draft_ref ?? '', { value: detail.value })}
            />
            <Button variant="outline" size="sm" onClick={() => claimRef && emit(node.node_id, claimRef)}>{t('owner.claim')}</Button>
          </div>
          <p className="card-footnote">{t('owner.claimHint')}</p>
        </>
      )}
    </section>
  );
}

/// The work the reader opened, with the actions bound to its revision
/// Every action names the revision the reader saw: a work
/// that moved on refuses the stale action instead of quietly applying to
/// whatever is there now.
function OpenedWorkPanel({ node, emit }: { node: UiNode; emit: Emit }) {
  const work = node.props.work as OpenedWork | undefined;
  const refs = (node.props.work_action_refs ?? []) as string[];
  if (node.props.work_error === true) {
    return <section className="sheet-section"><Note tone="error" text={t('work.unreadable')} /></section>;
  }
  if (!work) return null;
  return (
    <section className="sheet-section work" data-artifact-id={work.artifact_id}>
      <h3>{String(work.title ?? work.artifact_id)}</h3>
      <p className="sheet-sub">r{String(work.revision ?? '—')} · {String(work.lifecycle ?? 'draft')} · {String(work.mime ?? '—')}</p>
      {work.content !== undefined && (
        <ScrollBox orientation="both" className="work-content-scroll" viewportClassName="work-content-viewport">
          <pre className="work-content" tabIndex={0}><code>{work.content}</code></pre>
        </ScrollBox>
      )}
      <div className="button-row">
        <Button variant="outline" size="sm" onClick={() => refs[0] && emit(node.node_id, refs[0])}>{t('work.stage')}</Button>
        <Button variant="outline" size="sm" onClick={() => refs[1] && emit(node.node_id, refs[1])}>{t('work.adopt')}</Button>
        <Button variant="ghost" size="sm" onClick={() => refs[2] && emit(node.node_id, refs[2])}>{t('work.rollback')}</Button>
      </div>
    </section>
  );
}

function PanelSection({ section, node, emit }: { section: UiNode; node: UiNode; emit: Emit }) {
  const name = section.props.section as string;
  const open = Boolean(section.props.open);
  return (
    <CollapsibleRoot
      open={open}
      className="disclosure"
      onOpenChange={(detail: { open: boolean }) => {
        if (detail.open !== open) emit(section.node_id, section.action_refs[0], { section: name });
      }}
    >
      <CollapsibleTrigger className="disclosure-trigger">
        <Icon name="chevron" size={15} />
        <span>{SECTION_LABELS[name]}</span>
      </CollapsibleTrigger>
      <CollapsibleContent className="disclosure-body"><PanelSectionBody name={name} node={node} /></CollapsibleContent>
    </CollapsibleRoot>
  );
}

function PanelSectionBody({ name, node }: { name: string; node: UiNode }) {
  const self = node.props.self;
  const config = node.props.config;
  if (name === 'status') return <dl className="facts is-compact">
    <Fact label={t('config.subjectState')} value={self?.status && self.status !== 'unknown' ? self.status : t('common.unknown')} />
    <Fact label={t('config.transport')} value={connectionAnnouncement(node.props.connection)} />
    <Fact label={t('config.latestCommit')} value={node.props.step ? t('config.commit', { step: node.props.step }) : t('config.noCommit')} />
    <Fact label={t('config.clients')} value={typeof self?.connected_clients === 'number' ? String(self.connected_clients) : t('common.unknown')} />
    <Fact label={t('config.model')} value={config?.model && config.model !== 'unknown' ? config.model : t('common.unknown')} />
  </dl>;
  if (name === 'activity') {
    const parts = (node.props.timeline as TimelinePart[]).filter((part) => part.content).slice(-3).reverse();
    return parts.length
      ? <ul className="mini-rows">{parts.map((part) => <li key={part.part_id}>
        <span className="mini-meta">{t('timeline.round', { step: part.step })} · {formatTime(part.observed_at)}</span>
        <span className="mini-text">{firstLine(part.content)}</span>
      </li>)}</ul>
      : <p className="muted">{t('config.noCommittedContent')}</p>;
  }
  if (name === 'artifacts') {
    if (typeof self?.artifacts_error === 'string' && self.artifacts_error) {
      return <p className="muted" role="status">{t('config.artifactsUnavailable')}</p>;
    }
    const artifacts = Array.isArray(self?.artifacts) ? self.artifacts : [];
    return artifacts.length
      ? <ul className="mini-rows">{artifacts.map((artifact: { id: string; title?: string; kind?: string }) => <li key={artifact.id}>
        <span className="mini-text">{artifact.title || artifact.id}</span>
        <span className="mini-meta">{artifact.kind || t('config.unknownType')}</span>
      </li>)}</ul>
      : <p className="muted">{t('config.artifactsEmpty')}</p>;
  }
  const devices = Array.isArray(self?.devices) ? self.devices : [];
  return devices.length
    ? <ul className="mini-rows">{devices.map((device: { id: string; name?: string; label?: string; kind?: string; online?: boolean }) => <li key={device.id}>
      <span className="mini-text">{device.name || device.label || device.id}</span>
      <span className="mini-meta">{device.online === true ? t('config.online') : device.online === false ? t('transport.offline') : t('config.stateUnknown')}{device.kind ? ` · ${device.kind}` : ''}</span>
    </li>)}</ul>
    : <p className="muted">{t('config.devicesUnavailable')}</p>;
}
