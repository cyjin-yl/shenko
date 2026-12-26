import { text as t, resolveMessage } from './messages';
import * as React from 'react';
import { createRoot, type Root } from 'react-dom/client';
import {
  intentFor,
  type ActionReceiptView,
  type DegradedDocument,
  type Dispatch,
  type Submission,
  type TaskSummary,
  type UiNode,
  type UiProjection,
  type ViewName,
  type WorkView,
} from './projection';
import { Icon } from './icons';
import {
  Button, ScrollBox, Sheet,
  ToggleGroupItem, ToggleGroupRoot, Toggle, TransportBadge, connectionAnnouncement, type Emit,
} from './ui-kit';
import { ConfigSurface, ContextPanel, MemorySurface, PlaygroundSurface, TasksSurface } from './surfaces';
import { ImView, type ImRevealRequest } from './im';
import { FilesView, liveFiles, type FileOpenRequest, type RecentFileHint } from './files-view';
import { collectThreads, isAttentionTask, subjectParticipant, type DemoThreadData, type ThreadMessage } from './threads';
import { lensSnapshot, subscribeLenses, syncWorkLenses, type LensContribution } from './slots';
import { WorkFrame } from './work-frame';
import { PluginLens, usePluginLenses } from './plugin-lens';
import { isLiveArtifact } from './playground-widgets';
import { InspectContext } from './step-calls';
import { TimelineSurface } from './timeline-surface';
import { SemanticDocumentView } from './timeline-entries';
import { Composer } from './composer';
import { SubmissionHistory } from './submission-history';
import { InspectorLayout } from './inspector-layout';
import { useConversations } from './conversation-data';
import { latestRuntimeError, formatRuntimeErrorRow } from './inspect-facets';

export interface ProjectionRenderer {
  render(projection: UiProjection, dispatch: Dispatch): void;
  patch(projection: UiProjection): void;
  dispose(): void;
}

export function createReactProjectionRenderer(host: HTMLElement, demoData?: DemoThreadData, inspectReasoning?: (enabled: boolean) => void): ProjectionRenderer {
  const root: Root = createRoot(host);
  let disposed = false;
  let dispatch: Dispatch = () => undefined;
  const patch = (projection: UiProjection) => {
    if (disposed) return;
    root.render(<ProjectionView projection={projection} dispatch={dispatch} demoData={demoData} inspectReasoning={inspectReasoning} />);
  };
  return {
    render(projection, nextDispatch) {
      dispatch = nextDispatch;
      patch(projection);
    },
    patch,
    dispose() {
      if (disposed) return;
      disposed = true;
      root.unmount();
    },
  };
}

/** The stream's lens: whichever contribution is open beside it. */
type OpenLens = { kind: 'view'; view: ViewName } | { kind: 'work'; artifact_id: string } | { kind: 'plugin'; plugin: string } | null;

// A closed panel stays mounted so its search text and open rows survive, and
// it renders again when it opens.
type PanelOwner = { node?: UiNode; ownerKey?: string };
const closedPanel = (previous: PanelOwner, next: PanelOwner) =>
  previous.ownerKey === next.ownerKey && previous.node?.props.hidden === true && next.node?.props.hidden === true;
const TasksPanel = React.memo(TasksSurface, closedPanel);
const MemoryPanel = React.memo(MemorySurface, closedPanel);
const ConfigPanel = React.memo(ConfigSurface, closedPanel);
const PlaygroundPanel = React.memo(PlaygroundSurface, closedPanel);

const NO_TASKS: TaskSummary[] = [];

function ProjectionView({ projection, dispatch, demoData, inspectReasoning }: { projection: UiProjection; dispatch: Dispatch; demoData?: DemoThreadData; inspectReasoning?: (enabled: boolean) => void }) {
  const nodes = Object.fromEntries(projection.nodes.map((item) => [item.kind, item]));
  const navigation = nodes.navigation as UiNode;
  const timeline = nodes.timeline as UiNode;
  const composer = nodes.composer as UiNode;
  const panel = nodes.context_panel as UiNode;
  const notice = nodes.status_notice as UiNode;
  // Memoised rows keep one emit, so it reads the action revision from the
  // projection on screen when it is called.
  const shown = React.useRef(projection);
  shown.current = projection;
  const emit: Emit = React.useCallback((nodeId, actionId, payload = {}) => {
    dispatch(intentFor(shown.current, nodeId, actionId, payload));
  }, [dispatch]);

  const theme = navigation.props.theme === 'light' ? 'light' : 'dark';
  React.useEffect(() => {
    document.documentElement.dataset.theme = theme;
    document.documentElement.classList.toggle('dark', theme === 'dark');
    document.documentElement.classList.toggle('light', theme === 'light');
    document.querySelector('meta[name="theme-color"]')?.setAttribute('content', theme === 'light' ? '#fcfcfc' : '#1c1c1c');
  }, [theme]);

  const items = navigation.props.items as UiNode[];
  const current = (items.find((item) => item.props.current)?.props.view ?? 'timeline') as ViewName;
  const name = projection.identity?.display_name || undefined;
  const demo = projection.source === 'demo';
  const lenses = React.useSyncExternalStore(subscribeLenses, lensSnapshot);
  const works = nodes.playground_surface?.props.playground?.artifacts as WorkView[] | undefined;
  const knownWorks = React.useRef<WorkView[]>([]);
  React.useEffect(() => {
    if (works) knownWorks.current = works;
    syncWorkLenses(works);
  }, [works]);

  // A work lens is this page's reading state; the projection only knows that
  // the Playground view is the one beside the stream.
  const [workLens, setWorkLens] = React.useState<string | null>(null);
  // A plugin's page belongs to no view of the projection either.
  const [pluginLens, setPluginLens] = React.useState<string | null>(null);
  usePluginLenses(projection.source === 'live');
  const open: OpenLens = workLens && current === 'playground'
    ? { kind: 'work', artifact_id: workLens }
    : pluginLens && current === 'timeline' && lenses.some((lens) => lens.plugin === pluginLens)
      ? { kind: 'plugin', plugin: pluginLens }
    : current === 'timeline' ? null : { kind: 'view', view: current };
  const navRef = (view: ViewName) => items.find((item) => item.props.view === view);
  const selectView = (view: ViewName) => {
    const item = navRef(view);
    if (item) emit(item.node_id, item.action_refs[0], { view });
  };
  const openLens = (lens: LensContribution | undefined) => {
    setPluginLens(lens?.plugin ?? null);
    if (!lens || lens.plugin) {
      setWorkLens(null);
      if (current !== 'timeline') selectView('timeline');
    } else if (lens.source === 'work' && lens.artifact_id) {
      setWorkLens(lens.artifact_id);
      if (current !== 'playground') selectView('playground');
    } else if (lens.view) {
      setWorkLens(null);
      selectView(lens.view);
    }
  };
  const openId = open === null ? null : open.kind === 'work' ? `work:${open.artifact_id}` : open.kind === 'plugin' ? `plugin:${open.plugin}` : open.view;

  React.useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (!(event.metaKey || event.ctrlKey) || event.altKey || event.shiftKey) return;
      if (event.defaultPrevented || event.composedPath().some((target) => target instanceof HTMLElement
        && (target.isContentEditable || target.matches('input, textarea, select')))) return;
      if (event.key === '0') { event.preventDefault(); openLens(undefined); return; }
      const index = Number(event.key);
      if (!Number.isInteger(index) || index < 1 || index > lenses.length) return;
      event.preventDefault();
      const lens = lenses[index - 1];
      openLens(openId === lens.id ? undefined : lens);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  });

  const tasks = (nodes.tasks_surface?.props.data?.items ?? NO_TASKS) as TaskSummary[];

  // Two views of the same subject: 对话 is where the owner talks with it and
  // watches the groups it is in; Inspect is its raw stream of thought. The
  // choice is this browser's reading preference.
  const [tab, setTabState] = React.useState<'im' | 'inspect' | 'files'>(() => {
    const query = new URLSearchParams(location.search).get('tab');
    if (query === 'inspect' || query === 'im' || query === 'files') return query;
    try {
      const saved = localStorage.getItem('shenko.tab.v1');
      return saved === 'inspect' || saved === 'files' ? saved : 'im';
    } catch { return 'im'; }
  });
  React.useEffect(() => {
    inspectReasoning?.(tab === 'inspect');
    return () => inspectReasoning?.(false);
  }, [tab, inspectReasoning]);
  const setTab = (next: 'im' | 'inspect' | 'files') => {
    setTabState(next);
    try { localStorage.setItem('shenko.tab.v1', next); } catch { /* page-only preference */ }
  };
  const [threadId, setThreadId] = React.useState<string>(() => new URLSearchParams(location.search).get('thread') ?? 'direct');
  const [imReveal, setImReveal] = React.useState<ImRevealRequest>();
  const revealSequence = React.useRef(0);
  const finishImReveal = React.useCallback((requestId: number) => {
    setImReveal((request) => request?.requestId === requestId ? undefined : request);
  }, []);
  const [fileOpenRequest, setFileOpenRequest] = React.useState<FileOpenRequest>();
  const fileOpenSeq = React.useRef(0);
  const openFileLink = React.useCallback((mountId: string, relativePath?: string) => {
    const basename = relativePath ? relativePath.split('/').filter(Boolean).pop() : undefined;
    setFileOpenRequest({ requestId: ++fileOpenSeq.current, mountId, filter: basename });
    setTab('files');
  }, []);
  const conversations = useConversations(
    projection.source === 'live',
    timeline.props.step as number | null,
    projection.conversations_revision ?? 0,
  );
  const selfInfo = projection.self;
  const recentSelfErrors = Array.isArray(selfInfo?.recent_runtime_errors) ? selfInfo.recent_runtime_errors : [];
  const latestSelfError = latestRuntimeError(recentSelfErrors as Array<Record<string, unknown> | string>);
  const latestSelfErrorText = latestSelfError !== undefined
    ? formatRuntimeErrorRow(latestSelfError as Record<string, unknown> | string)
    : undefined;
  const blockedSummary = selfInfo?.blocked_reason || latestSelfErrorText || t('inspect.blockedDefault');
  const blockedLatestErrorDetail = (
    latestSelfErrorText
    && latestSelfErrorText.trim() !== ''
    && latestSelfErrorText.trim() !== blockedSummary.trim()
  ) ? latestSelfErrorText : undefined;
  const isBlocked = !demo && (
    selfInfo?.status === 'blocked'
    || Boolean(selfInfo?.blocked_reason)
    || selfInfo?.model_configured === false
  );
  const pendingReconciliations = selfInfo?.control_reconciliations ?? 0;
  const loadDemoTrajectory = React.useMemo(
    () => (demo && demoData ? (id: string) => Promise.resolve(demoData.trajectory(id)) : undefined),
    [demo, demoData],
  );
  const threads = React.useMemo(
    () => collectThreads({ projection, tasks, conversations: demoData?.conversations ?? conversations.rows, demo: demoData }),
    [projection, tasks, conversations.rows, demoData],
  );
  const inspect = React.useMemo(() => ({
    tasks,
    openThread: (id: string) => { setThreadId(id); setTab('im'); },
    subject: subjectParticipant(projection),
    demo: demoData,
  }), [tasks, projection.identity?.display_name, demoData]);
  // Phones get one tab bar of real destinations; every lens moves into the
  // 更多 sheet. Desktop keeps the top tabs and the lens bar.
  const [moreOpen, setMoreOpen] = React.useState(false);
  const openTab = (next: 'im' | 'inspect' | 'files') => {
    if (open !== null) openLens(undefined);
    setTab(next);
  };
  const openWork = open?.kind === 'work'
    ? (works ?? knownWorks.current).find((work) => work.artifact_id === open.artifact_id)
    : undefined;
  const activeTaskCount = tasks.filter(isAttentionTask).length;
  const memoryItems = (nodes.memory_surface?.props.data?.items ?? []) as unknown[];
  const timelineEntries = (timeline.props.entries ?? []) as UiNode[];
  const pendingDecision = React.useMemo(() => {
    for (let index = timelineEntries.length - 1; index >= 0; index -= 1) {
      const entry = timelineEntries[index];
      if (entry.kind !== 'semantic_document') continue;
      const doc = entry.props.document as DegradedDocument | undefined;
      if (!doc || !Array.isArray(doc.options) || doc.options.length === 0) continue;
      const receipts = (entry.props.receipts ?? []) as ActionReceiptView[];
      const settled = receipts.some((row) => row.revision === doc.revision
        && ['committed', 'accepted', 'selected'].includes(row.stage));
      if (!settled) {
        return {
          summary: doc.summary,
          onReview: () => {
            openLens(undefined);
            setThreadId('direct');
            setTab('im');
            setImReveal({ requestId: ++revealSequence.current, threadId: 'direct', messageKey: entry.node_id });
          },
        };
      }
    }
    return undefined;
  }, [timelineEntries]);
  const recentFileHints = React.useMemo<RecentFileHint[]>(() => {
    const seen = new Set<string>();
    const hints: RecentFileHint[] = [];
    for (let index = timelineEntries.length - 1; index >= 0 && hints.length < 5; index -= 1) {
      const entry = timelineEntries[index];
      if (entry.kind !== 'user_submission') continue;
      const submission = entry.props.submission as Submission | undefined;
      for (const file of submission?.payload.attachment_refs ?? []) {
        if (seen.has(file.digest)) continue;
        seen.add(file.digest);
        hints.push({ name: file.name, bytes: file.bytes, mime: file.media_type });
        if (hints.length >= 5) break;
      }
    }
    return hints;
  }, [timelineEntries]);
  const liveWorkCount = (works ?? []).filter(isLiveArtifact).length;
  const openTitle = String(lenses.find((lens) => lens.id === openId)?.title ?? openWork?.title ?? '');
  const lensSubtitle = open?.kind === 'work'
    ? t('shell.workLens')
    : open?.kind === 'plugin'
    ? t('shell.pluginLens', { plugin: open.plugin })
    : openId === 'tasks'
      ? [
        timeline.props.step ? `R·${timeline.props.step}` : null,
        activeTaskCount > 0 ? t('inspector.attentionTasks', { count: activeTaskCount }) : t('files.itemsCount', { count: tasks.length }),
      ].filter(Boolean).join(' · ')
      : openId === 'memory'
        ? t('files.itemsCount', { count: memoryItems.length })
        : openId === 'playground'
          ? (liveWorkCount > 0
            ? t('widgets.liveSubtitle', { live: liveWorkCount, total: works?.length ?? 0 })
            : t('files.itemsCount', { count: works?.length ?? 0 }))
          : openId === 'config'
            ? (timeline.props.step ? `R·${timeline.props.step}` : undefined)
            : undefined;

  // Text streams in many times a second and changes nothing up here.
  const { step, subject_status: subjectStatus, wrap } = timeline.props;
  const pending = Boolean(pendingDecision);
  const topbar = React.useMemo(() => (
      <header className="topbar">
        <div className="topbar-left">
          <button
            type="button"
            className="presence"
            onClick={() => emit('context', 'panel.toggle')}
            aria-label={t('shell.subjectDetails', { name: name ?? t('subject.unnamed') })}
          >
            <span className="presence-name">
              {name ?? <span className="is-unnamed">{t('subject.unnamed')}</span>}
              {demo && <span className="tag">{t('shell.demo')}</span>}
            </span>
            <Attention
              step={step as number | null}
              status={subjectStatus as string}
              tasks={tasks}
              hasPendingDecision={pending}
            />
          </button>
        </div>
        <nav className="tabs" aria-label={t('shell.views')}>
          <ToggleGroupRoot
            className="tab-switch"
            a11yLabel={t('shell.views')}
            value={[tab]}
            onValueChange={(detail: { value: readonly string[] }) => {
              const next = detail.value.find((value) => value !== tab);
              if (next === 'im' || next === 'inspect' || next === 'files') setTab(next);
            }}
          >
            <ToggleGroupItem value="im" className="tab-item"><Icon name="chat" size={16} />{t('shell.chat')}</ToggleGroupItem>
            <ToggleGroupItem value="inspect" className="tab-item"><Icon name="timeline" size={16} />Inspect</ToggleGroupItem>
            <ToggleGroupItem value="files" className="tab-item"><Icon name="files" size={16} />{t('files.title')}</ToggleGroupItem>
          </ToggleGroupRoot>
        </nav>
        <div className="topbar-right">
          <nav className="lensbar" aria-label={t('shell.lenses')}>
            <ToggleGroupRoot
              className="lens-switch"
              a11yLabel={t('shell.openLens')}
              value={openId ? [openId] : []}
              onValueChange={(detail: { value: readonly string[] }) => {
                const next = detail.value.find((id) => id !== openId) ?? null;
                openLens(next ? lenses.find((lens) => lens.id === next) : undefined);
              }}
            >
              {lenses.map((lens, index) => (
                <ToggleGroupItem key={lens.id} value={lens.id} className={`lens-item source-${lens.source}`}>
                  <Icon name={lens.icon} size={17} />
                  <span className="lens-label">{lens.title}</span>
                  <span className="sr-only">{index < 9 ? t('shell.shortcut', { key: index + 1 }) : ''}</span>
                </ToggleGroupItem>
              ))}
            </ToggleGroupRoot>
          </nav>
          <div className="topbar-actions">
            <TransportBadge connection={projection.connection} demo={demo} />
            <Toggle
              active={wrap === true}
              label={t('shell.wrap')}
              onChange={() => emit('timeline', 'timeline.code_wrap')}
            ><Icon name="wrap" /></Toggle>
            <Button
              variant="ghost"
              size="icon"
              label={theme === 'light' ? t('shell.dark') : t('shell.light')}
              onClick={() => emit('navigation', 'theme.toggle')}
            ><Icon name={theme === 'light' ? 'moon' : 'sun'} /></Button>
            <Button variant="ghost" size="icon" label={t('subject.details')} onClick={() => emit('context', 'panel.toggle')}>
              <Icon name="panel" />
            </Button>
          </div>
        </div>
      </header>
  ), [name, demo, step, subjectStatus, tasks, pending, tab, openId, current, lenses, projection.connection, wrap, theme, emit]);

  return (
    <div className="shell" data-source={projection.source} data-lens={openId ?? 'none'}>
      <a className="skip-link" href="#composer-editor" onClick={(event) => {
        event.preventDefault();
        document.querySelector<HTMLTextAreaElement>('#composer-editor textarea')?.focus();
      }}>{t('shell.skipComposer')}</a>

      {topbar}

      <InspectorLayout
        openId={openId}
        title={openTitle}
        subtitle={lensSubtitle}
        onClose={() => openLens(undefined)}
        inspector={open?.kind === 'plugin'
          ? <PluginLens key={open.plugin} plugin={open.plugin} title={openTitle} />
          : open?.kind === 'work'
          ? (() => {
            const demoPreview = demo ? demoData?.widgetPreview?.(open.artifact_id, theme) : undefined;
            return <WorkFrame
              key={open.artifact_id}
              artifactId={open.artifact_id}
              title={String(openWork?.title ?? open.artifact_id)}
              revision={openWork?.revision}
              activeManifestDigest={openWork?.active_manifest_digest}
              demoHtml={demoPreview?.kind === 'html' ? demoPreview.html : undefined}
            />;
          })()
          : <>
            <TasksPanel
              node={nodes.tasks_surface}
              ownerKey={JSON.stringify([projection.surface_id, projection.source, projection.subject_id])}
              onOpenThread={inspect.openThread}
              pendingDecision={pendingDecision}
              loadTrajectory={loadDemoTrajectory}
            />
            <MemoryPanel node={nodes.memory_surface} onOpenFileLink={openFileLink} />
            <ConfigPanel node={nodes.config_surface} projection={projection} emit={emit} />
            <PlaygroundPanel
              node={nodes.playground_surface}
              ownerKey={JSON.stringify([projection.surface_id, projection.source, projection.subject_id])}
              demo={demo}
              theme={theme}
              getDemoPreview={demoData?.widgetPreview}
              onOpenWork={(artifactId) => { setWorkLens(artifactId); }}
              onInspectWork={(artifactId) => {
                const actionId = `work.open.${artifactId}`;
                if (projection.actions[actionId]?.enabled) emit(`work.${artifactId}`, actionId);
              }}
            />
          </>}
      >
        <main className="stream" id="main" data-tab={tab}>
          {isBlocked && (
            <div className="blocked-banner" role="alert">
              <div className="blocked-banner-head">
                <strong>{t('inspect.blockedTitle')}</strong>
                {pendingReconciliations > 0 && (
                  <span className="blocked-banner-badge">
                    {t('inspect.reconciliations', { count: pendingReconciliations })}
                  </span>
                )}
              </div>
              <p className="blocked-banner-body">
                {blockedSummary}
              </p>
              {blockedLatestErrorDetail && (
                <p className="blocked-banner-detail">
                  <span className="blocked-banner-detail-label">{t('inspect.latestError')}</span>
                  <span className="is-mono">{blockedLatestErrorDetail}</span>
                </p>
              )}
            </div>
          )}
          {tab === 'files'
            ? <FilesView source={demoData?.files ?? liveFiles} recentHints={recentFileHints} openRequest={fileOpenRequest} />
            : tab === 'im'
            ? <ImView
              key={JSON.stringify([projection.surface_id, projection.source, projection.subject_id])}
              threads={threads}
              selected={threadId}
              onSelect={(id) => { setImReveal(undefined); setThreadId(id); }}
              revealRequest={imReveal}
              onRevealComplete={finishImReveal}
              composer={<Composer node={composer} emit={emit} variant="im" />}
              renderAttachment={(message: ThreadMessage) => message.node?.kind === 'semantic_document'
                ? <SemanticDocumentView node={message.node} emit={emit} />
                : null}
              emit={emit}
              onOpenInspect={() => setTab('inspect')}
              historyControl={(beforeLoad) => <SubmissionHistory node={timeline} emit={emit} beforeLoad={beforeLoad} />}
              demo={demo}
            />
            : <InspectContext.Provider value={inspect}>
              <TimelineSurface
                key={JSON.stringify([projection.surface_id, projection.source, projection.subject_id])}
                node={timeline}
                projection={projection}
                emit={emit}
                onOpenWork={(artifactId) => openLens({ id: `work:${artifactId}`, title: '', icon: 'file', order: 0, source: 'work', artifact_id: artifactId })}
              />
              <Composer node={composer} emit={emit} />
            </InspectContext.Provider>}
          {/* Results of the reader's own acts (copied, rejected stale action…)
              are a quiet status line, not a floating toast. */}
          <div className="statusline" role="status" aria-live="polite">{[resolveMessage(notice.props.text, projection.locale), conversations.error,
            nodes.tasks_surface?.props.error && t('tasks.retrying')].filter(Boolean).join(' · ')}</div>
        </main>
      </InspectorLayout>

      <nav className="tabbar" aria-label={t('shell.views')}>
        {([
          ['im', 'chat', t('shell.chat')],
          ['inspect', 'timeline', 'Inspect'],
          ['files', 'files', t('files.title')],
        ] as const).map(([id, icon, label]) => (
          <button
            key={id}
            type="button"
            className="tabbar-item"
            aria-current={open === null && tab === id ? 'page' : undefined}
            onClick={() => openTab(id)}
          >
            <Icon name={icon} size={22} />
            <span>{label}</span>
          </button>
        ))}
        <button
          type="button"
          className="tabbar-item"
          aria-current={open !== null ? 'page' : undefined}
          aria-haspopup="dialog"
          aria-expanded={moreOpen}
          onClick={() => setMoreOpen(true)}
        >
          <Icon name="more" size={22} />
          <span>{t('shell.more')}</span>
        </button>
      </nav>
      <Sheet open={moreOpen} side="bottom" label={t('shell.more')} className="more-sheet" onClose={() => setMoreOpen(false)}>
          <header className="sheet-head">
            <div className="sheet-title">
              <h2 className="sheet-name">{t('shell.more')}</h2>
            </div>
            <Button variant="ghost" size="icon" label={t('shell.closeMore')} onClick={() => setMoreOpen(false)}>
              <Icon name="close" />
            </Button>
          </header>
          <ScrollBox className="more-scroll" viewportClassName="more-viewport">
            <ul className="more-list">
              {lenses.map((lens) => (
                <li key={lens.id}>
                  <button
                    type="button"
                    className="more-item"
                    aria-current={openId === lens.id ? 'true' : undefined}
                    onClick={() => { setMoreOpen(false); openLens(lens); }}
                  >
                    <Icon name={lens.icon} size={20} />
                    <span className="more-label">{lens.title}</span>
                    <Icon name="chevron" size={16} />
                  </button>
                </li>
              ))}
            </ul>
          </ScrollBox>
      </Sheet>

      <ContextPanel node={panel} projection={projection} emit={emit} onMessage={() => {
        // The card's one action: talk to the subject. Close the card, open the
        // direct conversation and put the cursor in the composer.
        emit('context', 'panel.toggle');
        // A phone shows one surface at a time; desktop keeps an open lens beside the chat.
        if (matchMedia('(max-width: 719px)').matches) openLens(undefined);
        setThreadId('direct');
        setTab('im');
        setImReveal({ requestId: ++revealSequence.current, threadId: 'direct' });
        requestAnimationFrame(() => document.querySelector<HTMLTextAreaElement>('#composer-editor textarea')?.focus());
      }} />
      <span className="sr-only" aria-live="polite">{demo ? '' : connectionAnnouncement(projection.connection)}</span>
    </div>
  );
}

/**
 * What the subject is doing now, from facts only: running and waiting tasks,
 * the last committed round, the reported status. Nothing is inferred; with no
 * facts the line says so.
 */
function Attention({ step, status, tasks, hasPendingDecision }: {
  step: number | null;
  status: string;
  tasks: TaskSummary[];
  hasPendingDecision?: boolean;
}) {
  // The subject's own status is shown separately from the work it owns.
  const active = tasks.filter(isAttentionTask);
  const facts: string[] = [];
  if (active.length === 1) facts.push(t('shell.activeOne', { kind: String(active[0].kind ?? active[0].task_id) }));
  else if (active.length > 1) facts.push(t('shell.activeMany', { count: active.length }));
  facts.push(step ? t('timeline.round', { step: step ?? 0 }) : t('shell.noSteps'));
  if (hasPendingDecision) facts.push(t('shell.pendingDecision'));
  if (status && status !== 'unknown') facts.push(status);
  return <span className="attention">{facts.join(' · ')}</span>;
}
