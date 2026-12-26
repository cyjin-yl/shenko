import { text as t } from './messages';
import * as React from 'react';
import { Icon } from './icons';
import { WorkRow, sameWork } from './work-row';
import { Markdown } from './markdown';
import { submissionActions } from './submission-status';
import type { Thread, ThreadMessage, ThreadWork, Participant } from './threads';
import type { WebAttachmentRef } from './projection';
import { formatBytes } from './composer';
import {
  ToggleGroupItem, ToggleGroupRoot, MessageRoot, ReadingViewport, ScopeTabs,
  ScrollBox, ScrollScrollbar, ScrollThumb, Button, MessageBubble, dayLabel, formatTime,
  type Emit, type ReadingViewportHandle,
} from './ui-kit';
import {
  adoptRevealAnchor, includeIndex, prefixOffsets, resolveWindow, segmentGaps, visibleWindow,
  windowAnchor, windowSegments, type WindowAnchor,
} from './message-window';
import { DocumentDraftContext, createDocumentDraftStore } from './document-drafts';

type ImScope = 'all' | 'chats' | 'agents';
const IM_DORMANT_MS = 7 * 86_400_000;

export interface ImRevealRequest {
  requestId: number;
  threadId: string;
  /** The message to bring into view; absent means only open the thread. */
  messageKey?: string;
}

function threadTimestamp(thread: Thread): number {
  return thread.updated_at ? Date.parse(thread.updated_at) : NaN;
}

function matchesThread(thread: Thread, needle: string): boolean {
  const hay = [
    thread.title,
    thread.subtitle,
    thread.preview,
    ...thread.participants.map((p) => p.name),
  ].filter(Boolean).join(' ').toLowerCase();
  return hay.includes(needle);
}

/**
 * The IM surface: the owner's primary way
 * of talking with the subject, in an iMessage-like idiom. Conversations are
 * organized on the left with Spotlight search, scope filtering, and lifecycle
 * bucketing — direct chat pinned first, live subagents surfaced, human channel
 * conversations protected from ended-subagent clutter, and months-old dormant
 * subagents folded away until expanded or searched.
 *
 * The list is the upstream toggle-group in vertical orientation (one
 * selection, roving focus, arrow keys); bubbles are Shenko's own
 * `message-bubble` Prototype, through the adapter, with the message content in its slot.
 */
export function ImView({
  threads, selected, onSelect, revealRequest, onRevealComplete, composer, renderAttachment, emit, onOpenInspect, historyControl, demo,
}: {
  threads: Thread[];
  selected: string;
  onSelect: (id: string) => void;
  revealRequest?: ImRevealRequest;
  onRevealComplete?: (requestId: number) => void;
  composer: React.ReactNode;
  renderAttachment: (message: ThreadMessage) => React.ReactNode;
  emit: Emit;
  onOpenInspect: () => void;
  historyControl?: (beforeLoad: () => void) => React.ReactNode;
  demo: boolean;
}) {
  const thread = threads.find((item) => item.id === selected) ?? threads[0];
  // On a phone the list and the open thread are two screens, as in Messages;
  // wider layouts show both and ignore this.
  const [pane, setPane] = React.useState<'list' | 'thread'>(
    () => revealRequest?.threadId === selected || new URLSearchParams(location.search).has('thread') ? 'thread' : 'list',
  );
  React.useEffect(() => {
    if (revealRequest?.threadId === selected) setPane('thread');
  }, [revealRequest, selected]);
  const [scope, setScope] = React.useState<ImScope>('all');
  const [query, setQuery] = React.useState('');
  const [archiveOpen, setArchiveOpen] = React.useState(false);

  const sections = React.useMemo(() => {
    let newestMs = 0;
    for (const item of threads) {
      if (item.kind === 'direct') continue;
      const ts = threadTimestamp(item);
      if (Number.isFinite(ts) && ts > newestMs) newestMs = ts;
    }
    if (!newestMs) newestMs = Date.now();
    const direct: Thread[] = [];
    const activeAgents: Thread[] = [];
    const channels: Thread[] = [];
    const recentAgents: Thread[] = [];
    const archivedAgents: Thread[] = [];
    for (const item of threads) {
      if (item.kind === 'direct') {
        direct.push(item);
      } else if (item.kind === 'channel') {
        channels.push(item);
      } else if (item.active) {
        activeAgents.push(item);
      } else {
        const ts = threadTimestamp(item);
        if (Number.isFinite(ts) && (newestMs - ts) > IM_DORMANT_MS) {
          archivedAgents.push(item);
        } else {
          recentAgents.push(item);
        }
      }
    }
    return { direct, activeAgents, channels, recentAgents, archivedAgents };
  }, [threads]);

  const selectedInArchive = Boolean(thread && sections.archivedAgents.some((item) => item.id === thread.id));
  React.useEffect(() => {
    if (selectedInArchive) setArchiveOpen(true);
  }, [selectedInArchive]);

  const needle = query.trim().toLowerCase();
  const searchResults = React.useMemo(
    () => (needle ? threads.filter((item) => matchesThread(item, needle)) : []),
    [threads, needle],
  );
  const chatCount = sections.direct.length + sections.channels.length;
  const agentCount = sections.activeAgents.length + sections.recentAgents.length + sections.archivedAgents.length;
  const showControls = threads.length > 1;
  const archiveExpanded = archiveOpen;

  const renderRow = (item: Thread) => (
    <ToggleGroupItem key={item.id} value={item.id} className={`im-row kind-${item.kind}`}>
      <Avatar participants={item.participants} audience={item.audience} active={item.active} />
      <span className="im-row-text">
        <span className="im-row-top">
          <span className="im-row-title">{item.title}</span>
          <time className="im-row-time" dateTime={item.updated_at}>{shortWhen(item.updated_at)}</time>
        </span>
        <span className="im-row-preview">{item.preview}</span>
        {item.active && <span className="sr-only">{item.state ?? t('taskState.running')}</span>}
      </span>
    </ToggleGroupItem>
  );

  const renderArchiveSection = () => {
    if (sections.archivedAgents.length === 0) return null;
    return (
      <>
        <button
          type="button"
          className="im-archive-toggle"
          aria-expanded={archiveExpanded}
          onClick={(event) => {
            event.stopPropagation();
            setArchiveOpen((open) => !open);
          }}
        >
          <Icon name="chevron" size={12} />
          <span className="im-archive-title">{t('im.section.archivedAgents')}</span>
          <span className="im-section-count">{sections.archivedAgents.length}</span>
        </button>
        {archiveExpanded && sections.archivedAgents.map(renderRow)}
      </>
    );
  };

  return (
    <div className="im" data-thread-kind={thread?.kind} data-pane={pane}>
      <nav
        className="im-list"
        aria-label={t('conversation.label')}
        onClick={(event) => { if ((event.target as Element).closest('.im-row')) setPane('thread'); }}
      >
        {showControls && (
          <div className="im-controls">
            <div className="inspector-search-wrap im-search-wrap">
              <Icon name="search" size={13} />
              <input
                type="search"
                className="inspector-search im-search"
                value={query}
                onChange={(event) => setQuery(event.target.value)}
                onKeyDown={(event) => {
                  if (event.key === 'Escape') {
                    if (query) setQuery('');
                    else (event.currentTarget as HTMLInputElement).blur();
                  }
                }}
                placeholder={t('im.searchPlaceholder')}
                aria-label={t('im.searchPlaceholder')}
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
            {!needle && (
              <ScopeTabs
                value={scope}
                onChange={setScope}
                label={t('conversation.label')}
                className="im-scope-bar"
                items={[
                  { id: 'all', label: t('im.scope.all'), count: threads.length },
                  { id: 'chats', label: t('im.scope.chats'), count: chatCount },
                  { id: 'agents', label: t('im.scope.agents'), count: agentCount },
                ]}
              />
            )}
          </div>
        )}
        <ScrollBox className="im-list-scroll" viewportClassName="im-list-viewport">
          {needle && searchResults.length === 0 ? (
            <p className="im-no-matches">{t('im.noMatches')}</p>
          ) : (
            <ToggleGroupRoot
              className="im-list-group"
              a11yLabel={t('conversation.label')}
              orientation="vertical"
              value={thread ? [thread.id] : []}
              onValueChange={(detail: { value: readonly string[] }) => {
                const next = detail.value.find((id) => id !== thread?.id);
                if (next) onSelect(next);
              }}
            >
              {needle ? (
                searchResults.map(renderRow)
              ) : scope === 'chats' ? (
                <>
                  {sections.direct.map(renderRow)}
                  {sections.channels.length > 0 && (
                    <div className="im-section-head" aria-hidden="true">
                      <span>{t('im.section.channels')}</span>
                      <span className="im-section-count">{sections.channels.length}</span>
                    </div>
                  )}
                  {sections.channels.map(renderRow)}
                </>
              ) : scope === 'agents' ? (
                <>
                  {sections.activeAgents.length > 0 && (
                    <div className="im-section-head" aria-hidden="true">
                      <span>{t('im.section.activeAgents')}</span>
                      <span className="im-section-count">{sections.activeAgents.length}</span>
                    </div>
                  )}
                  {sections.activeAgents.map(renderRow)}
                  {sections.recentAgents.length > 0 && (
                    <div className="im-section-head" aria-hidden="true">
                      <span>{t('im.section.recentAgents')}</span>
                      <span className="im-section-count">{sections.recentAgents.length}</span>
                    </div>
                  )}
                  {sections.recentAgents.map(renderRow)}
                  {renderArchiveSection()}
                  {agentCount === 0 && <p className="im-no-matches">{t('im.noMatches')}</p>}
                </>
              ) : (
                <>
                  {sections.direct.map(renderRow)}
                  {sections.activeAgents.length > 0 && (
                    <div className="im-section-head" aria-hidden="true">
                      <span>{t('im.section.activeAgents')}</span>
                      <span className="im-section-count">{sections.activeAgents.length}</span>
                    </div>
                  )}
                  {sections.activeAgents.map(renderRow)}
                  {sections.channels.length > 0 && (
                    <div className="im-section-head" aria-hidden="true">
                      <span>{t('im.section.channels')}</span>
                      <span className="im-section-count">{sections.channels.length}</span>
                    </div>
                  )}
                  {sections.channels.map(renderRow)}
                  {sections.recentAgents.length > 0 && (
                    <div className="im-section-head" aria-hidden="true">
                      <span>{t('im.section.recentAgents')}</span>
                      <span className="im-section-count">{sections.recentAgents.length}</span>
                    </div>
                  )}
                  {sections.recentAgents.map(renderRow)}
                  {renderArchiveSection()}
                </>
              )}
            </ToggleGroupRoot>
          )}
        </ScrollBox>
      </nav>
      {thread
        ? <ThreadView
          key={thread.id}
          thread={thread}
          revealRequest={pane === 'thread' && revealRequest?.threadId === thread.id ? revealRequest : undefined}
          onRevealComplete={onRevealComplete}
          composer={composer}
          renderAttachment={renderAttachment}
          emit={emit}
          onOpenInspect={onOpenInspect}
          historyControl={historyControl}
          demo={demo}
          onBack={() => setPane('list')}
        />
        : <div className="im-empty">{t('conversation.empty')}</div>}
    </div>
  );
}

function initials(name: string): string {
  return Array.from(name.trim())[0] ?? '·';
}

/// A monogram, as Messages draws a contact without a photo: a one-to-one
/// thread shows the counterpart, a group up to two members overlapped.
/// A group shows its latest-joined member in front, so a delegation reads as
/// the child and a team as its members rather than the subject repeated on
/// every row. `active` marks someone in it still working.
function Avatar({ participants, audience, size = 40, active }: {
  participants: Participant[]; audience: Thread['audience']; size?: number; active?: boolean;
}) {
  const shown = audience === 'one_to_one' ? participants.slice(1, 2) : participants.slice(-2);
  return (
    <span className={`avatar avatar-${shown.length > 1 ? 'group' : 'single'}`} style={{ width: size, height: size }} aria-hidden="true">
      {shown.map((participant) => (
        <span key={participant.id} className={`monogram role-${participant.role}`}>{initials(participant.name)}</span>
      ))}
      {active && <span className="avatar-live" />}
    </span>
  );
}

function shortWhen(value: string | undefined): string {
  if (!value) return '';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return '';
  const now = new Date();
  if (date.toDateString() === now.toDateString()) return formatTime(value);
  if (date.getFullYear() !== now.getFullYear()) {
    return `${date.getFullYear()}/${date.getMonth() + 1}/${date.getDate()}`;
  }
  return `${date.getMonth() + 1}/${date.getDate()}`;
}

/// How often an open thread reads a child that is still working.
const RUNNING_THREAD_MS = 4000;

function sameThreadMessage(a: ThreadMessage, b: ThreadMessage): boolean {
  if (a === b) return true;
  // A node-only row always renders its host, matching MessageRow's memo rule.
  if (isNodeOnly(a) || isNodeOnly(b)) return false;
  if (a.key !== b.key || a.kind !== b.kind || a.text !== b.text || a.at !== b.at
    || a.tone !== b.tone || a.meta !== b.meta || a.tag !== b.tag
    || a.status?.label !== b.status?.label || a.status?.detail !== b.status?.detail
    || a.link?.label !== b.link?.label || a.link?.target !== b.link?.target
    || a.from.id !== b.from.id || a.from.name !== b.from.name || a.from.role !== b.from.role
    || a.node?.node_id !== b.node?.node_id
    || !sameAttachments(a.attachments, b.attachments) || !sameParts(a.parts, b.parts)) return false;
  if (!a.work !== !b.work) return false;
  return !a.work || !b.work || sameWork(a.work, b.work);
}

function sameThreadMessages(a: ThreadMessage[], b: ThreadMessage[]): boolean {
  if (a === b) return true;
  if (a.length !== b.length) return false;
  for (let index = 0; index < a.length; index += 1) {
    if (!sameThreadMessage(a[index], b[index])) return false;
  }
  return true;
}

function ThreadView({ thread, revealRequest, onRevealComplete, composer, renderAttachment, emit, onOpenInspect, historyControl, demo, onBack }: {
  onBack: () => void;
  thread: Thread;
  revealRequest?: ImRevealRequest;
  onRevealComplete?: (requestId: number) => void;
  composer: React.ReactNode;
  renderAttachment: (message: ThreadMessage) => React.ReactNode;
  emit: Emit;
  onOpenInspect: () => void;
  historyControl?: (beforeLoad: () => void) => React.ReactNode;
  demo: boolean;
}) {
  const [loaded, setLoaded] = React.useState<ThreadMessage[] | null>(null);
  const [error, setError] = React.useState<string | null>(null);
  React.useEffect(() => {
    if (!thread.load || demo) return;
    let live = true;
    let timer: ReturnType<typeof setTimeout> | undefined;
    // Steps of a running child do not change the task list, so an open thread
    // reads them itself until the child is done.
    const read = () => thread.load!()
      .then((messages) => { if (live) {
        setLoaded((previous) => previous && sameThreadMessages(previous, messages) ? previous : messages);
        setError(null);
      } })
      .catch((reason) => { if (live) setError(String(reason?.message ?? reason)); })
      .finally(() => { if (live && thread.active) timer = setTimeout(read, RUNNING_THREAD_MS); });
    void read();
    return () => { live = false; clearTimeout(timer); };
  }, [thread.id, thread.state, thread.loadRevision, thread.active, demo]);
  const messages = loaded ?? thread.messages;
  const viewport = React.useRef<MessageViewport>(null);
  React.useEffect(() => {
    if (!revealRequest) return;
    if (revealRequest.messageKey === undefined) {
      onRevealComplete?.(revealRequest.requestId);
      return;
    }
    return viewport.current?.revealMessage(revealRequest.messageKey,
      () => onRevealComplete?.(revealRequest.requestId));
  }, [revealRequest, onRevealComplete]);
  const group = thread.audience === 'group';
  return (
    <section className="im-thread" aria-label={thread.title}>
      <header className="im-head">
        <button type="button" className="im-back" onClick={onBack} aria-label={t('conversation.back')}>
          <Icon name="chevron" size={22} />
        </button>
        <Avatar participants={thread.participants} audience={thread.audience} size={28} />
        <span className="im-head-text">
          <span className="im-head-title">{thread.title}</span>
          <span className="im-head-sub">
            {thread.subtitle}
            {thread.state ? ` · ${thread.state}` : ''}
          </span>
        </span>
      </header>
      <MessageViewport key={thread.id} ref={viewport} sent={messages.findLast((row) => row.kind === 'message' && row.from.id === thread.viewer)?.key}>
        <div className="im-messages">
          {thread.kind === 'direct' && historyControl?.(() => viewport.current?.beginBackfill())}
          {thread.note && <p className="im-note">{thread.note}</p>}
          {error && <p className="im-system is-error">{t('conversation.readError', { detail: error })}</p>}
          {thread.load && !loaded && !error && !demo && <p className="im-system">{t('common.loading')}</p>}
          {messages.length === 0 && !thread.load && <p className="im-system">{t('common.messagesEmpty')}</p>}
          <Messages
            messages={messages}
            revealKey={revealRequest?.messageKey}
            viewer={thread.viewer}
            group={group}
            renderAttachment={renderAttachment}
            emit={emit}
            onOpenInspect={onOpenInspect}
          />
        </div>
      </MessageViewport>
      {thread.composer ? composer : null}
    </section>
  );
}

interface MessageAnchor {
  key?: string;
  node?: HTMLElement;
  offset?: number;
  scrollTop: number;
}

/** Message rows holding the active text-selection endpoints, kept mounted. */
const PinnedMessageKeysContext = React.createContext<readonly string[]>([]);

function selectionEndpointKeys(host: HTMLElement, selection: Selection): string[] {
  const keys: string[] = [];
  for (const node of [selection.anchorNode, selection.focusNode]) {
    if (!node || !host.contains(node)) continue;
    const element = node.nodeType === 1 ? node as Element : node.parentElement;
    const row = element?.closest<HTMLElement>('[data-message-key]');
    const key = row && host.contains(row) ? row.dataset.messageKey : undefined;
    if (key && !keys.includes(key)) keys.push(key);
  }
  return keys;
}

// Adapted bubbles publish their hosts after the parent React commit. Keep
// the reading anchor through those content resizes, until the reader moves.
class MessageViewport extends React.Component<{ children: React.ReactNode; sent?: string }, { paused: boolean; jumpFocused: boolean; pinnedKeys: readonly string[] }> {
  state = { paused: false, jumpFocused: false, pinnedKeys: [] as readonly string[] };
  private element = React.createRef<HTMLDivElement>();
  private viewport: ReadingViewportHandle | null = null;
  private offFollowing: (() => void) | undefined;
  private active = false;
  private epoch = 0;
  private readingAnchor: MessageAnchor | null = null;
  private lastScrollTop = 0;
  private resizeObserver: ResizeObserver | null = null;
  private scrollSurface: HTMLElement | null = null;

  componentDidMount() {
    this.active = true;
    document.addEventListener('selectionchange', this.onSelectionChange);
  }

  private bindContent = (content: HTMLDivElement | null) => {
    this.scrollSurface = null;
    this.resizeObserver?.disconnect();
    this.resizeObserver = null;
    if (!content) return;
    const observer = new ResizeObserver(() => {
      if (this.active && this.resizeObserver === observer) this.restore(this.readingAnchor);
    });
    this.resizeObserver = observer;
    observer.observe(content);
  };

  componentWillUnmount() {
    this.active = false;
    document.removeEventListener('selectionchange', this.onSelectionChange);
    this.epoch += 1;
    this.offFollowing?.();
    this.offFollowing = undefined;
    this.viewport = null;
    this.resizeObserver?.disconnect();
    this.scrollSurface = null;
  }

  beginBackfill = () => {
    this.viewport?.getExposes().pauseFollowing();
    this.readingAnchor = this.captureAnchor();
  };

  /** Touching a message holds the text still, if there is any text to move. */
  private hold = () => {
    const surface = this.surface();
    if (surface && surface.scrollHeight > surface.clientHeight + 1) this.beginBackfill();
  };

  /** Proto-UI slots can mount after the React parent. Observe their real
   * materialization instead of racing a one-shot query against the adapter. */
  revealMessage = (key: string, complete: () => void): (() => void) => {
    const host = this.element.current;
    if (!host) return () => undefined;
    let frame = 0;
    let cancelled = false;
    const cleanup = () => {
      cancelled = true;
      cancelAnimationFrame(frame);
      mutation.disconnect();
      resize.disconnect();
    };
    const schedule = () => {
      if (cancelled || frame) return;
      frame = requestAnimationFrame(() => {
        frame = 0;
        if (cancelled || !this.active) return;
        const surface = this.surface();
        const row = [...host.querySelectorAll<HTMLElement>('[data-message-key]')]
          .find((element) => element.dataset.messageKey === key);
        if (!this.viewport || !surface?.clientHeight || !row?.getClientRects().length) return;
        this.viewport.getExposes().pauseFollowing();
        const target = row.querySelector<HTMLElement>('.doc-option:not(:disabled)') ?? row;
        if (target === row) row.tabIndex = -1;
        const bounds = target.getBoundingClientRect();
        const viewportBounds = surface.getBoundingClientRect();
        surface.scrollTop += bounds.top - viewportBounds.top - Math.max(0, (surface.clientHeight - bounds.height) / 2);
        target.focus({ preventScroll: true });
        this.readingAnchor = this.captureAnchor();
        this.lastScrollTop = surface.scrollTop;
        cleanup();
        complete();
      });
    };
    const mutation = new MutationObserver(schedule);
    mutation.observe(host, { childList: true, subtree: true });
    const resize = new ResizeObserver(schedule);
    resize.observe(host);
    schedule();
    return cleanup;
  };

  private onSelectionChange = () => {
    if (!this.active) return;
    const host = this.element.current;
    const selection = window.getSelection();
    // A selection inside the transcript holds the text still, and its endpoint
    // rows stay mounted even after scrolling moves them past the overscan.
    const active = Boolean(host && selection && !selection.isCollapsed
      && host.contains(selection.anchorNode) && host.contains(selection.focusNode));
    const keys = active && host && selection ? selectionEndpointKeys(host, selection) : [];
    if (keys.length !== this.state.pinnedKeys.length
      || keys.some((key, index) => key !== this.state.pinnedKeys[index])) {
      this.setState({ pinnedKeys: keys });
    }
    if (active) this.beginBackfill();
  };

  private isFollowing() {
    return this.viewport?.getExposes().following.get() !== 'paused';
  }

  private bindViewport = (viewport: ReadingViewportHandle | null) => {
    this.offFollowing?.();
    this.offFollowing = undefined;
    this.viewport = viewport;
    this.scrollSurface = null;
    const epoch = ++this.epoch;
    if (!viewport) return;
    const exposed = viewport.getExposes();
    this.offFollowing = exposed.following.subscribe(() => {
      queueMicrotask(() => {
        if (!this.active || epoch !== this.epoch || this.viewport !== viewport) return;
        const paused = exposed.following.get() === 'paused';
        this.readingAnchor = paused ? this.readingAnchor ?? this.captureAnchor() : null;
        if (paused !== this.state.paused) this.setState({ paused });
      });
    });
  };

  private surface(): HTMLElement | null {
    const host = this.element.current;
    const cached = this.scrollSurface;
    if (cached && cached.isConnected && host?.contains(cached)) return cached;
    const viewport = host?.querySelector<HTMLElement>('.im-scroll');
    if (!viewport) return null;
    for (const element of [viewport, ...Array.from(viewport.querySelectorAll<HTMLElement>('*'))]) {
      const overflow = getComputedStyle(element).overflowY;
      if (overflow === 'auto' || overflow === 'scroll') {
        this.scrollSurface = element;
        return element;
      }
    }
    return viewport;
  }

  getSnapshotBeforeUpdate(): MessageAnchor | null {
    return this.isFollowing() ? null : this.readingAnchor ?? this.captureAnchor();
  }

  componentDidUpdate(previous: { sent?: string }, _state: unknown, snapshot: MessageAnchor | null) {
    // Sending a message ends whatever the reader was looking at further up.
    if (previous.sent && this.props.sent !== previous.sent && !this.isFollowing()) {
      this.readingAnchor = null;
      this.viewport?.getExposes().jumpToEnd();
      return;
    }
    this.readingAnchor = snapshot;
    this.restore(snapshot);
  }

  private captureAnchor(): MessageAnchor | null {
    const element = this.surface();
    if (!element) return null;
    const viewport = element.getBoundingClientRect();
    let summary: HTMLElement | undefined;
    for (const row of element.querySelectorAll<HTMLElement>('[data-message-key]')) {
      const bounds = row.getBoundingClientRect();
      if (bounds.bottom <= viewport.top) continue;
      if (bounds.top >= viewport.bottom) break;
      // An unpaired-round summary becomes real messages when history loads.
      // Anchor the visible message that survives that classification change.
      if (row.classList.contains('im-msg')) return {
        node: row,
        key: row.dataset.messageKey, offset: bounds.top - viewport.top, scrollTop: element.scrollTop,
      };
      summary ??= row;
    }
    if (summary) return {
      node: summary,
      key: summary.dataset.messageKey,
      offset: summary.getBoundingClientRect().top - viewport.top,
      scrollTop: element.scrollTop,
    };
    return { scrollTop: element.scrollTop };
  }

  private restore(snapshot: MessageAnchor | null) {
    const element = this.surface();
    if (!element) return;
    if (!this.isFollowing() && snapshot) {
      // The anchored row is normally the same DOM node after React updates;
      // keep its identity so a streaming resize does not rescan every row.
      let target = snapshot.node?.isConnected ? snapshot.node : undefined;
      if (!target && snapshot.key) for (const row of element.querySelectorAll<HTMLElement>('[data-message-key]')) {
        if (row.dataset.messageKey === snapshot.key) { target = row; break; }
      }
      if (target && snapshot.offset !== undefined) {
        element.scrollTop += target.getBoundingClientRect().top
          - element.getBoundingClientRect().top - snapshot.offset;
      } else element.scrollTop = snapshot.scrollTop;
    }
    this.lastScrollTop = element.scrollTop;
  }

  private onScroll = (event: React.UIEvent<HTMLDivElement>) => {
    const element = this.surface();
    if (!element || event.target !== element) return;
    if (element.scrollTop === this.lastScrollTop) return;
    this.readingAnchor = this.isFollowing() ? null : this.captureAnchor();
    this.lastScrollTop = element.scrollTop;
  };

  render() {
    return <div className="im-scroll-frame" ref={this.element} onScrollCapture={this.onScroll}
      onPointerDown={(event) => {
        if ((event.target as Element).closest('pre,button,details,input,textarea,select,[role="button"]')) this.hold();
      }}>
      <MessageRoot className="im-message-root" a11yLabel={t('conversation.label')}>
        <ReadingViewport className="im-scroll" ref={this.bindViewport}>
          {/* Focused message actions are reader interaction, including Tab's
              native scroll. Composer and resume controls own separate focus. */}
          <div ref={this.bindContent} onFocusCapture={this.hold}>
            <PinnedMessageKeysContext.Provider value={this.state.pinnedKeys}>
              {this.props.children}
            </PinnedMessageKeysContext.Provider>
          </div>
        </ReadingViewport>
        <ScrollScrollbar orientation="vertical" className="sk-scrollbar sk-scrollbar-y">
          <ScrollThumb className="sk-scroll-thumb" />
        </ScrollScrollbar>
      </MessageRoot>
      {(this.state.paused || this.state.jumpFocused) && <div className="jump-latest"
        onFocusCapture={() => this.setState({ jumpFocused: true })}
        onBlurCapture={() => this.setState({ jumpFocused: false })}>
        <Button variant="secondary" onClick={() => this.viewport?.getExposes().jumpToEnd()}>
          <Icon name="down" size={15} />{t('timeline.latest')}
        </Button>
      </div>}
    </div>;
  }
}

interface MessageWindowItem {
  key: string;
  kind: 'day' | 'work' | 'system' | 'message';
  message: ThreadMessage;
  messageIndex: number;
  day?: string;
  work?: ThreadWork;
  estimate: number;
}

const MESSAGE_ESTIMATE = { day: 34, work: 36, system: 38, message: 72, node: 180 } as const;

function findScrollSurface(element: HTMLElement | null): HTMLElement | null {
  for (let parent = element?.parentElement ?? null; parent; parent = parent.parentElement) {
    const overflow = getComputedStyle(parent).overflowY;
    if (overflow === 'auto' || overflow === 'scroll') return parent;
  }
  return null;
}

function collectWindowElements(parent: HTMLElement): {
  days: Map<string, Element>;
  messages: Map<string, Element>;
} {
  const days = new Map<string, Element>();
  const messages = new Map<string, Element>();
  for (const element of parent.querySelectorAll('[data-window-key]')) {
    const key = element.getAttribute('data-window-key');
    if (key !== null) days.set(key, element);
  }
  for (const element of parent.querySelectorAll('[data-message-key]')) {
    const key = element.getAttribute('data-message-key');
    if (key !== null) messages.set(key, element);
  }
  return { days, messages };
}

export function Messages({ messages, revealKey, viewer, group, renderAttachment, emit, onOpenInspect }: {
  messages: ThreadMessage[];
  revealKey?: string;
  viewer: string;
  group: boolean;
  renderAttachment: (message: ThreadMessage) => React.ReactNode;
  emit: Emit;
  onOpenInspect: () => void;
}) {
  const today = new Date().toDateString();
  const items = React.useMemo<MessageWindowItem[]>(() => {
    const out: MessageWindowItem[] = [];
    let lastDay = '';
    messages.forEach((message, index) => {
      if (message.kind === 'message' && message.at && Number.isFinite(Date.parse(message.at))) {
        const day = dayLabel(message.at);
        if (day !== lastDay) {
          out.push({
            key: `day:${message.key}`, kind: 'day', message, messageIndex: index, day,
            estimate: MESSAGE_ESTIMATE.day,
          });
        }
        lastDay = day;
      }
      if (message.work) {
        out.push({
          key: `work:${message.key}`, kind: 'work', message, messageIndex: index,
          work: message.work, estimate: MESSAGE_ESTIMATE.work,
        });
        return;
      }
      if (message.kind === 'system') {
        out.push({
          key: `system:${message.key}`, kind: 'system', message, messageIndex: index,
          estimate: MESSAGE_ESTIMATE.system,
        });
        return;
      }
      out.push({
        key: `message:${message.key}`, kind: 'message', message, messageIndex: index,
        estimate: message.text === '' && message.node !== undefined
          ? MESSAGE_ESTIMATE.node
          : MESSAGE_ESTIMATE.message,
      });
    });
    return out;
  }, [messages, today]);

  const heights = React.useRef(new Map<string, number>());
  const [heightVersion, setHeightVersion] = React.useState(0);
  const marker = React.useRef<HTMLSpanElement>(null);
  const [anchor, setAnchor] = React.useState<WindowAnchor | null>(null);
  const itemObserver = React.useRef<ResizeObserver | null>(null);
  const observed = React.useRef(new Map<Element, string>());
  const syncRef = React.useRef<() => void>(() => {});
  const itemHeights = React.useMemo(
    () => items.map((item) => heights.current.get(item.key) ?? item.estimate),
    [items, heightVersion],
  );
  const prefix = React.useMemo(() => prefixOffsets(itemHeights), [itemHeights]);
  const keyIndex = React.useMemo(() => {
    const map = new Map<string, number>();
    items.forEach((item, index) => {
      if (!map.has(item.key)) map.set(item.key, index);
    });
    return map;
  }, [items]);
  const resolved = resolveWindow(items, anchor, keyIndex);
  const revealIndex = revealKey === undefined
    ? -1
    : items.findIndex((item) => item.kind !== 'day' && item.message.key === revealKey);
  const range = includeIndex(resolved, items.length, revealIndex);
  const pinnedKeys = React.useContext(PinnedMessageKeysContext);
  const pinnedIndices = React.useMemo(() => {
    if (pinnedKeys.length === 0) return [];
    const wanted = new Set(pinnedKeys);
    const indices: number[] = [];
    items.forEach((item, index) => {
      if (item.kind !== 'day' && wanted.has(item.message.key)) indices.push(index);
    });
    return indices;
  }, [items, pinnedKeys]);
  const segments = React.useMemo(
    () => windowSegments({ start: range.start, end: range.end }, items.length, pinnedIndices),
    [range.start, range.end, items.length, pinnedIndices],
  );
  const draftStoreRef = React.useRef<ReturnType<typeof createDocumentDraftStore> | null>(null);
  if (!draftStoreRef.current) draftStoreRef.current = createDocumentDraftStore();
  const draftStore = draftStoreRef.current;
  const [workExpanded, setWorkExpanded] = React.useState<ReadonlyMap<string, boolean>>(() => new Map());
  const setWorkRowExpanded = React.useCallback((rowKey: string, open: boolean) => {
    setWorkExpanded((previous) => {
      if (previous.get(rowKey) === open) return previous;
      const next = new Map(previous);
      next.set(rowKey, open);
      return next;
    });
  }, []);

  // A reveal scrolls to and focuses a row that may start outside the mounted
  // window. Adopt the revealed range as the persistent anchor before the
  // request clears, so the target stays mounted instead of disappearing with
  // the old window and losing focus.
  React.useLayoutEffect(() => {
    if (revealKey === undefined || revealIndex < 0 || revealIndex >= items.length) return;
    setAnchor((previous) => {
      const next = adoptRevealAnchor(items, previous, revealIndex, keyIndex);
      if (previous && previous.startKey === next.startKey && previous.endKey === next.endKey
        && previous.tail === next.tail && previous.count === next.count) return previous;
      return next;
    });
  }, [revealKey, revealIndex, items, keyIndex]);

  const scrollSurfaceRef = React.useRef<HTMLElement | null>(null);
  const sync = React.useCallback(() => {
    const parent = marker.current?.parentElement;
    if (!parent || items.length === 0) return;
    let surface = scrollSurfaceRef.current;
    if (!surface || !surface.isConnected || !surface.contains(parent)) {
      surface = findScrollSurface(parent);
      scrollSurfaceRef.current = surface;
    }
    if (!surface) return;
    const paddingTop = Number.parseFloat(getComputedStyle(parent).paddingTop) || 0;
    const surfaceRect = surface.getBoundingClientRect();
    const parentRect = parent.getBoundingClientRect();
    const scrollStart = surfaceRect.top - (parentRect.top + paddingTop);
    const next = visibleWindow(prefix, scrollStart, surfaceRect.height);
    setAnchor((previous) => {
      const current = resolveWindow(items, previous, keyIndex);
      if (current.start === next.start && current.end === next.end
        && previous?.tail === (next.end >= items.length)) return previous;
      return windowAnchor(items, next);
    });
  }, [items, prefix, keyIndex]);
  syncRef.current = sync;

  React.useEffect(() => {
    const parent = marker.current?.parentElement;
    if (!parent) return;
    const surface = findScrollSurface(parent);
    if (!surface) return;
    let frame = 0;
    const schedule = () => {
      if (frame) return;
      frame = requestAnimationFrame(() => {
        frame = 0;
        syncRef.current();
      });
    };
    const onScroll = schedule;
    surface.addEventListener('scroll', onScroll, { passive: true });
    const resize = new ResizeObserver(schedule);
    resize.observe(surface);
    resize.observe(parent);
    return () => {
      surface.removeEventListener('scroll', onScroll);
      if (frame) cancelAnimationFrame(frame);
      resize.disconnect();
    };
  }, []);

  const measure = React.useCallback((element: Element, key: string) => {
    const rect = element.getBoundingClientRect();
    if (!(rect.height > 0)) return false;
    const style = getComputedStyle(element);
    const height = rect.height + (Number.parseFloat(style.marginTop) || 0)
      + (Number.parseFloat(style.marginBottom) || 0);
    const previous = heights.current.get(key);
    if (previous !== undefined && Math.abs(previous - height) < 0.5) return false;
    heights.current.set(key, height);
    return true;
  }, []);

  React.useLayoutEffect(() => {
    const parent = marker.current?.parentElement;
    if (!parent) return;
    let observer = itemObserver.current;
    if (!observer) {
      observer = new ResizeObserver((entries) => {
        let changed = false;
        for (const entry of entries) {
          const key = observed.current.get(entry.target);
          if (key && measure(entry.target, key)) changed = true;
        }
        if (changed) setHeightVersion((version) => version + 1);
      });
      itemObserver.current = observer;
    }
    const current = new Map<Element, string>();
    let changed = false;
    const elements = collectWindowElements(parent);
    for (const segment of segments) {
      for (let index = segment.start; index < segment.end; index++) {
        const item = items[index];
        if (!item) continue;
        const element = item.kind === 'day'
          ? elements.days.get(item.key)
          : elements.messages.get(item.message.key);
        if (!element) continue;
        current.set(element, item.key);
        if (observed.current.get(element) === item.key) continue;
        observer.observe(element);
        if (measure(element, item.key)) changed = true;
      }
    }
    for (const element of observed.current.keys()) {
      if (!current.has(element)) observer.unobserve(element);
    }
    observed.current = current;
    if (changed) setHeightVersion((version) => version + 1);
  }, [items, segments, measure]);

  React.useEffect(() => () => {
    itemObserver.current?.disconnect();
    itemObserver.current = null;
    observed.current.clear();
    scrollSurfaceRef.current = null;
  }, []);
  React.useEffect(() => { syncRef.current(); }, [items, prefix]);

  const { before, after } = segmentGaps(prefix, items.length, segments);
  const out: React.ReactNode[] = [];
  const renderItem = (item: MessageWindowItem): React.ReactNode => {
    const message = item.message;
    if (item.kind === 'day') {
      return <p className="im-time" key={item.key} data-window-key={item.key}>{item.day}</p>;
    }
    if (item.kind === 'work') {
      if (!item.work) return null;
      return (
        <WorkRow
          key={item.key}
          rowKey={message.key}
          work={item.work}
          expanded={workExpanded.get(message.key)}
          onExpandedChange={(open) => setWorkRowExpanded(message.key, open)}
        />
      );
    }
    if (item.kind === 'system') {
      return (
        <p className="im-system" key={item.key} data-message-key={message.key}>
          {message.text}
          {message.link && <button type="button" className="im-link" onClick={onOpenInspect}>{message.link.label}</button>}
        </p>
      );
    }
    const same = (other?: ThreadMessage) => other && other.kind === 'message' && other.from.id === message.from.id;
    return (
      <MessageRow
        key={item.key}
        message={message}
        self={message.from.id === viewer}
        group={group}
        first={!same(messages[item.messageIndex - 1])}
        tail={!same(messages[item.messageIndex + 1])}
        actions={messageActions(message)}
        renderAttachment={renderAttachment}
        emit={emit}
      />
    );
  };
  segments.forEach((segment, segmentIndex) => {
    const gap = before[segmentIndex] ?? 0;
    if (gap > 0) {
      out.push(<div key={`window-gap-${segmentIndex}`} className="im-window-spacer" aria-hidden="true" style={{ height: gap, flex: 'none' }} />);
    }
    for (let index = segment.start; index < segment.end; index++) {
      const item = items[index];
      if (!item) continue;
      const row = renderItem(item);
      if (row !== null) out.push(row);
    }
  });
  if (after > 0) {
    out.push(<div key="window-gap-tail" className="im-window-spacer" aria-hidden="true" style={{ height: after, flex: 'none' }} />);
  }
  return (
    <DocumentDraftContext.Provider value={draftStore}>
      <span ref={marker} hidden />
      {out}
    </DocumentDraftContext.Provider>
  );
}

const localTimestamp = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeStyle: 'medium' });

interface MessageRowProps {
  message: ThreadMessage;
  self: boolean;
  group: boolean;
  first: boolean;
  tail: boolean;
  actions: Array<{ id: string; label: string }>;
  renderAttachment: (message: ThreadMessage) => React.ReactNode;
  emit: Emit;
}

/** A message that is only its UI node, such as a document. */
const isNodeOnly = (message: ThreadMessage) => message.text === '' && message.node !== undefined;

function sameAttachmentRef(a: WebAttachmentRef, b: WebAttachmentRef): boolean {
  return a.digest === b.digest && a.name === b.name
    && a.media_type === b.media_type && a.bytes === b.bytes;
}

function sameAttachments(a: WebAttachmentRef[] | undefined, b: WebAttachmentRef[] | undefined): boolean {
  if (a === b) return true;
  if (!a || !b || a.length !== b.length) return false;
  for (let index = 0; index < a.length; index += 1) {
    if (!sameAttachmentRef(a[index], b[index])) return false;
  }
  return true;
}

function sameParts(a: ThreadMessage['parts'], b: ThreadMessage['parts']): boolean {
  if (a === b) return true;
  if (!a || !b || a.length !== b.length) return false;
  for (let index = 0; index < a.length; index += 1) {
    const left = a[index];
    const right = b[index];
    if (left.kind === 'text') {
      if (right.kind !== 'text' || left.text !== right.text) return false;
    } else if (left.kind === 'attachment') {
      if (right.kind !== 'attachment' || left.id !== right.id
        || !sameAttachmentRef(left.file, right.file)) return false;
    } else if (right.kind !== 'unavailable' || left.id !== right.id || left.name !== right.name) {
      return false;
    }
  }
  return true;
}

/** Compares what the row shows. Submissions change in place, so the node behind
 * a message proves nothing; a node-only row always renders again. */
function sameMessageRow(previous: MessageRowProps, next: MessageRowProps): boolean {
  const a = previous.message;
  const b = next.message;
  return !isNodeOnly(a) && !isNodeOnly(b)
    && a.text === b.text && a.tone === b.tone && a.meta === b.meta && a.status?.label === b.status?.label && a.status?.detail === b.status?.detail && a.tag === b.tag && a.at === b.at
    && a.from.id === b.from.id && a.from.name === b.from.name && a.from.role === b.from.role
    && sameAttachments(a.attachments, b.attachments) && sameParts(a.parts, b.parts) && a.node?.node_id === b.node?.node_id
    && previous.self === next.self && previous.group === next.group
    && previous.first === next.first && previous.tail === next.tail
    && previous.emit === next.emit
    && previous.actions.length === next.actions.length
    && previous.actions.every((action, index) => action.id === next.actions[index].id);
}

const MessageRow = React.memo(function MessageRow({
  message, self, group, first, tail, actions, renderAttachment, emit,
}: MessageRowProps) {
  const at = message.at ? Date.parse(message.at) : NaN;
  const timestamp = Number.isFinite(at) ? localTimestamp.format(at) : undefined;
  const attachment = isNodeOnly(message) ? renderAttachment(message) : null;
  return (
    <div
      className={`im-msg ${self ? 'is-self' : 'is-other'}${first ? ' is-first' : ''}${tail ? ' is-tail' : ''}`}
      data-message-key={message.key}
      data-entry-key={message.node?.node_id}
    >
      {!self && group && first && <span className="im-sender">{message.from.name}</span>}
      {message.attachments && message.attachments.length > 0 && (
        <div className="im-attachments">
          {message.attachments.map((file) => <AttachmentView key={file.digest} file={file} />)}
        </div>
      )}
      {(message.text || message.parts?.length || attachment || message.tone === 'pending' || !message.attachments?.length) && <div className="im-line">
        {!self && group && <span className="im-avatar-slot">{tail && <span className={`monogram role-${message.from.role}`}>{initials(message.from.name)}</span>}</span>}
        {attachment ?? (
          <MessageBubble side={self ? 'self' : 'other'} tail={tail} tone={message.tone ?? 'plain'}>
            {message.tag && <span className="bubble-tag">{message.tag}</span>}
            {message.parts?.length ? message.parts.map((part, index) => {
              if (part.kind === 'text') return <span key={index} className="bubble-text">{part.text}</span>;
              if (part.kind === 'attachment') return <AttachmentView key={index} file={part.file} />;
              return <span key={index} className="im-unavailable">{t('channel.attachmentUnavailable', { name: part.name })}</span>;
            }) : message.tone === 'pending' && !message.text
              ? <span className="typing" aria-label={t('timeline.streaming')}><i /><i /><i /></span>
              : message.from.role === 'owner' || message.from.role === 'person'
                ? <span className="bubble-text">{message.text}</span>
                : <Markdown text={message.text} />}
          </MessageBubble>
        )}
      </div>}
      {(timestamp || message.meta || message.status || actions.length > 0) && (
        <div className="im-meta">
          {timestamp && <time dateTime={message.at} title={timestamp}>{formatTime(message.at)}</time>}
          {message.meta && <span>{message.meta}</span>}
          {message.status && <span className={`im-status tone-${message.status.tone}`} title={message.status.detail}>
            {message.status.label}{message.status.tone === 'error' && message.status.detail && `${t('common.colon')}${message.status.detail}`}
          </span>}
          {actions.map((action) => (
            <button key={action.id} type="button" className="im-link" data-action-id={action.id} onClick={() => message.node && emit(message.node.node_id, action.id)}>
              {action.label}
            </button>
          ))}
        </div>
      )}
    </div>
  );
}, sameMessageRow);

/// An attachment as Messages shows one: a photo stands alone with rounded
/// corners; any other file is a card with its name and size that downloads
/// the exact stored bytes.
function AttachmentView({ file }: { file: WebAttachmentRef }) {
  const href = `/api/attachments/${encodeURIComponent(file.digest)}?type=${encodeURIComponent(file.media_type)}`;
  if (/^image\/(png|jpeg|gif|webp|avif)$/.test(file.media_type)) {
    return <a className="im-photo" href={href} target="_blank" rel="noreferrer"><img src={href} alt={file.name} loading="lazy" /></a>;
  }
  return (
    <a className="im-file" href={href} download={file.name}>
      <span className="im-file-icon"><Icon name="file" size={22} /></span>
      <span className="im-file-text">
        <span className="im-file-name">{file.name}</span>
        <span className="im-file-meta">{formatBytes(file.bytes)}</span>
      </span>
    </a>
  );
}

function messageActions(message: ThreadMessage): Array<{ id: string; label: string }> {
  return message.node?.kind === 'user_submission' ? submissionActions(message.node) : [];
}
