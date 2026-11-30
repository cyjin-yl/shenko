import { text as t } from './messages';
import * as React from 'react';
import type {
  BuildManifest,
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
import type { DemoWidgetPreview } from './threads';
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

export function TasksSurface({ node, ownerKey, onOpenThread, pendingDecision }: {
  node?: UiNode;
  ownerKey: string;
  onOpenThread?: (threadId: string) => void;
  pendingDecision?: PendingDecisionNotice;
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
            : <TaskHierarchy key={ownerKey} tasks={items} onOpenThread={onOpenThread} pendingDecision={pendingDecision} />}
    </Page>
  );
}

export function MemorySurface({ node }: { node?: UiNode }) {
  const [query, setQuery] = React.useState('');
  if (!node) return null;
  const items = Array.isArray(node.props.data?.items) ? node.props.data.items : [];
  const needle = query.trim().toLowerCase();
  const visible = needle
    ? items.filter((memory: Record<string, unknown>) => {
      const hay = [memory.kind, memory.content, memory.text, memory.summary, memory.title]
        .filter(Boolean).join(' ').toLowerCase();
      return hay.includes(needle);
    })
    : items;
  return (
    <Page title={t('config.memory')} lead={t('config.memoryLead')} hidden={node.props.hidden}>
      {node.props.error
        ? <Note tone="error" text={t('config.memoryUnavailable')} />
        : items.length === 0
          ? <Note text={node.props.data?.note || t('config.memoryEmpty')} />
          : <>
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
                  ? t('files.filteredCount', { shown: visible.length, total: items.length })
                  : t('files.itemsCount', { count: items.length })}
              </span>
            </div>
            {visible.length === 0
              ? <Note text={t('memory.noMatches')} />
              : <ul className="rows is-inset">{visible.map((memory: Record<string, unknown>, index: number) => (
                <li className="row is-stacked" key={String(memory.id ?? index)}>
                  <span className="row-main">
                    <span className="row-sub is-top">
                      {/* `kind` is a learnable hint, never the entry's content. */}
                      {memory.kind ? <span className="memory-kind-tag">{String(memory.kind)}</span> : null}
                      <time title={formatStamp(memory.created_at)}>{formatCompactAge(memory.created_at)}</time>
                    </span>
                    <span className="row-text">{String(memory.content ?? memory.text ?? memory.summary ?? memory.title ?? '—')}</span>
                    <RevisionDisclosureView disclosure={readRevisionDisclosure(memory.disclosure)} />
                    <ContentRevisionDisclosureView revision={readContentRevisionDisclosure(memory.revision_disclosure)} />
                  </span>
                </li>
              ))}</ul>}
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
  const apiKeyValue = typeof config?.api_key_configured === 'boolean'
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
  const namespaces = Array.isArray(playground?.namespaces) ? playground.namespaces : [];
  const hasAuxiliary = roots.length > 0 || namespaces.length > 0;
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
            {hasAuxiliary ? <>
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
              {namespaces.length > 0 && (
                <Group title={t('work.namespaces')} aside={<span className="inspector-count-text">{namespaces.length}</span>}>
                  <ul className="rows is-inset">{namespaces.map((entry) => (
                    <li className="row" key={String(entry.namespace)}>
                      <span className="row-main">
                        <code className="row-title">{String(entry.namespace)}</code>
                        <span className="row-sub">{String(entry.description ?? '—')}</span>
                      </span>
                    </li>
                  ))}</ul>
                </Group>
              )}
            </> : (
              <div className="inspector-disclosures">
                <CollapsibleRoot className="inspector-disclosure">
                  <CollapsibleTrigger className="inspector-disclosure-trigger">
                    <Icon name="chevron" size={13} />
                    <span>{t('work.rootTitle')} &amp; {t('work.namespaces')}</span>
                    <span className="inspector-disclosure-meta">{t('inspector.emptyAuxiliary', { roots: 0, namespaces: 0 })}</span>
                  </CollapsibleTrigger>
                  <CollapsibleContent className="inspector-disclosure-body">
                    <p className="muted">{t('work.rootsEmpty')}</p>
                    <p className="muted">{t('work.namespacesEmpty')}</p>
                  </CollapsibleContent>
                </CollapsibleRoot>
              </div>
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
