import { text as t } from './messages';
import * as React from 'react';
import { partState, type ReadingAnchor, type ReadingSelection, type TimelinePart, type TimelineWindow, type UiNode, type UiProjection } from './projection';
import { resolveAnchor, selectionApplies } from './reading-state';
import { Icon } from './icons';
import { Button, MessageRoot, ReadingViewport, ScrollScrollbar, ScrollThumb, type Emit, type ReadingViewportHandle } from './ui-kit';
import { EmptyTimeline, TimelineEntries } from './timeline-entries';
import { SubmissionHistory } from './submission-history';
import { WINDOW_ENTRIES, windowStart, type TranscriptWindow } from './transcript-window';

interface AnchorSnapshot {
  key?: string;
  offset?: number;
  scrollTop: number;
  index?: number;
  previousKey?: string;
}

interface TimelineSurfaceProps {
  node: UiNode;
  projection: UiProjection;
  emit: Emit;
  /** Opens a page-bearing work as a lens beside the stream. */
  onOpenWork: (artifactId: string) => void;
}

export class TimelineSurface extends React.Component<TimelineSurfaceProps, { announcement: string; jumpFocused: boolean }> {
  /** The bounded announcement for a screen reader.
   *
   * It says that committed content arrived and which round it was — it does
   * NOT read the answer again: a reader who is listening should not have the
   * whole answer spoken twice.
   */
  state = { announcement: '', jumpFocused: false };

  private capture = React.createRef<HTMLDivElement>();
  private scrollElement: HTMLElement | null = null;
  private lastAnchor: AnchorSnapshot | null = null;
  /** The place before earlier entries were mounted. Their content arrives over
   * several layouts, so it holds until the reader moves. */
  private heldAnchor: AnchorSnapshot | null = null;
  /** Where this component last left the scroller. Another value means that the reader scrolled. */
  private placedAt = 0;
  private resizeFrame = 0;
  private anchorFrame = 0;
  private selectionTimer: number | undefined;
  private restoredSelection: ReadingSelection | undefined;
  /** The browser already held a selection here, so there is none to replay. A
   * replay after the reader clears it would bring it back. */
  private selectionSeen = false;
  /** The committed entry this surface already announced. */
  private announcedEntry: string | undefined;
  private viewport: ReadingViewportHandle | null = null;
  private offFollowing: (() => void) | undefined;
  private active = false;
  private epoch = 0;
  private contentObserver: ResizeObserver | null = null;
  private restoreOnMaterialization = true;
  /** The mounted part of the transcript, as of the last commit. */
  private mounted: TranscriptWindow = { count: 0, whole: false };
  private start = 0;
  /** A place was reported and the controller may not have settled it yet. */
  private reported: ReadingAnchor | undefined;
  private readonly initialAnchor = this.props.node.props.anchor as ReadingAnchor | undefined;

  componentDidMount() {
    this.active = true;
    this.rememberWindow();
    this.scrollElement = this.findScrollElement();
    if (this.props.node.props.reading !== 'following_latest') {
      this.viewport?.getExposes().pauseFollowing();
      this.restorePersistedAnchor();
    } else this.restoreOnMaterialization = false;
    this.rememberAnchor();
    this.restoreSavedSelection();
    window.addEventListener('resize', this.onResize);
    window.visualViewport?.addEventListener('resize', this.onResize);
    document.addEventListener('selectionchange', this.onSelectionChange);
  }

  componentWillUnmount() {
    // The next mount reads the place from the projection, so settle it now.
    if (this.reported && this.props.node.props.reading !== 'following_latest') {
      this.props.emit('timeline', 'timeline.reading', {
        state: this.props.node.props.reading, at_end: false, anchor: this.reported, settled: true,
      });
    }
    this.active = false;
    this.epoch += 1;
    this.offFollowing?.();
    this.offFollowing = undefined;
    this.viewport = null;
    this.contentObserver?.disconnect();
    this.contentObserver = null;
    window.removeEventListener('resize', this.onResize);
    window.visualViewport?.removeEventListener('resize', this.onResize);
    document.removeEventListener('selectionchange', this.onSelectionChange);
    if (this.resizeFrame) cancelAnimationFrame(this.resizeFrame);
    if (this.anchorFrame) cancelAnimationFrame(this.anchorFrame);
    clearTimeout(this.selectionTimer);
  }

  getSnapshotBeforeUpdate(): AnchorSnapshot | null {
    return this.heldAnchor ?? this.captureAnchor();
  }

  componentDidUpdate(previous: TimelineSurfaceProps, _state: unknown, snapshot: AnchorSnapshot | null) {
    this.rememberWindow();
    if (!this.scrollElement?.isConnected) this.scrollElement = this.findScrollElement();
    if (this.props.node.props.reading === 'following_latest') {
      this.reported = undefined;
      this.heldAnchor = null;
      if (previous.node.props.reading !== 'following_latest') this.viewport?.getExposes().jumpToEnd();
    } else {
      if (previous.node.props.reading === 'following_latest') this.viewport?.getExposes().pauseFollowing();
      if (!this.restorePersistedAnchor() && snapshot) this.restoreAnchor(snapshot);
    }
    this.rememberAnchor();
    this.restoreSavedSelection();
    this.announceCommitted();
  }

  /** The unbroken run of steps. An older reply that only the chat shows is left out. */
  private entries(): UiNode[] {
    const { entries, window_start = 0 } = this.props.node.props;
    return window_start ? (entries as UiNode[]).slice(window_start) : entries;
  }

  private windowStart(entries: UiNode[]): number {
    const following = this.props.node.props.reading === 'following_latest';
    const restoring = this.restoreOnMaterialization && !following;
    return windowStart(entries.map((entry) => entry.node_id), this.mounted, !following && !restoring,
      restoring ? this.initialAnchor : undefined,
      restoring ? (this.props.node.props.selection as ReadingSelection | undefined)?.entry_key : undefined);
  }

  private rememberWindow() {
    const entries = this.entries();
    this.start = this.windowStart(entries);
    this.mounted = { first: entries[this.start]?.node_id, count: entries.length - this.start, whole: this.start === 0 };
  }

  /** New reader input owns the place from here on. */
  private readerMoved = () => {
    this.restoreOnMaterialization = false;
    this.heldAnchor = null;
  };

  /** Entries are about to be added above this place. */
  private holdPlace() {
    this.readerMoved();
    this.heldAnchor = this.captureAnchor();
    this.placedAt = this.scrollElement?.scrollTop ?? 0;
    this.viewport?.getExposes().pauseFollowing();
    this.props.emit('timeline', 'timeline.reading', { state: 'selecting_or_interacting' });
  }

  private loadOlder = () => {
    this.holdPlace();
    this.props.emit('timeline', 'timeline.load_older');
  };

  private showEarlier = () => {
    const entries = this.entries();
    const start = Math.max(0, this.start - WINDOW_ENTRIES);
    this.holdPlace();
    this.mounted = { first: entries[start]?.node_id, count: entries.length - start, whole: start === 0 };
    this.forceUpdate(() => {
      // The button is gone with the last entries. Keep the keyboard in the transcript.
      if (start > 0 || !this.scrollElement) return;
      if (!this.scrollElement.hasAttribute('tabindex')) this.scrollElement.tabIndex = -1;
      this.scrollElement.focus({ preventScroll: true });
    });
  };

  /// Announce newly committed content once, in bounded words.
  private announceCommitted() {
    const entries = this.entries();
    let newest: { key: string; label: string } | undefined;
    for (let index = entries.length - 1; index >= 0 && !newest; index -= 1) {
      const entry = entries[index];
      if (entry.kind !== 'subject_part') continue;
      const part = entry.props.part as TimelinePart;
      if (!partState(part).committed) continue;
      newest = { key: entry.node_id, label: t('timeline.committedAnnouncement', { step: part.step }) };
    }
    if (!newest || newest.key === this.announcedEntry) return;
    this.announcedEntry = newest.key;
    this.setState((previous) => (
      previous.announcement === newest.label ? previous : { ...previous, announcement: newest.label }
    ));
  }

  private onResize = () => {
    if (!this.active) return;
    const snapshot = this.lastAnchor ?? this.captureAnchor();
    const epoch = this.epoch;
    if (this.resizeFrame) cancelAnimationFrame(this.resizeFrame);
    this.resizeFrame = requestAnimationFrame(() => {
      this.resizeFrame = 0;
      if (!this.active || epoch !== this.epoch) return;
      if (this.props.node.props.reading !== 'following_latest' && !this.restorePersistedAnchor() && snapshot) this.restoreAnchor(snapshot);
    });
  };

  private findScrollElement(): HTMLElement | null {
    const viewport = this.capture.current?.querySelector<HTMLElement>('.timeline-viewport');
    if (!viewport) return null;
    const candidates = [viewport, ...Array.from(viewport.querySelectorAll<HTMLElement>('*'))];
    return candidates.find((element) => {
      const overflow = getComputedStyle(element).overflowY;
      return overflow === 'auto' || overflow === 'scroll';
    }) ?? viewport;
  }

  private captureAnchor(): AnchorSnapshot | null {
    const scroller = this.scrollElement ?? this.findScrollElement();
    if (!scroller) return null;
    this.scrollElement = scroller;
    const container = scroller.getBoundingClientRect();
    const entries = Array.from(scroller.querySelectorAll<HTMLElement>('[data-entry-key]'));
    const index = entries.findIndex((entry) => entry.getBoundingClientRect().bottom > container.top + 8);
    if (index < 0) return { scrollTop: scroller.scrollTop };
    const anchor = entries[index];
    return {
      key: anchor.dataset.entryKey,
      offset: anchor.getBoundingClientRect().top - container.top,
      scrollTop: scroller.scrollTop,
      index,
      previousKey: index > 0 ? entries[index - 1].dataset.entryKey
        : this.entries()[this.start - 1]?.node_id,
    };
  }

  private restoreAnchor(snapshot: AnchorSnapshot) {
    const scroller = this.scrollElement ?? this.findScrollElement();
    if (!scroller) return;
    if (snapshot.key) {
      const anchor = Array.from(scroller.querySelectorAll<HTMLElement>('[data-entry-key]'))
        .find((entry) => entry.dataset.entryKey === snapshot.key);
      if (anchor && typeof snapshot.offset === 'number') {
        const nextOffset = anchor.getBoundingClientRect().top - scroller.getBoundingClientRect().top;
        this.viewport?.scrollBy({ top: nextOffset - snapshot.offset });
        this.placedAt = scroller.scrollTop;
        return;
      }
    }
    this.viewport?.scrollTo({ top: snapshot.scrollTop });
    this.placedAt = scroller.scrollTop;
  }

  /// Restore the saved place against the entries rendered now. An entry that
  /// no longer exists falls back to its saved predecessor; only then does the
  /// absolute offset stand in, so history above the place never silently
  /// scrolls the reader.
  private restoreSavedAnchor(anchor: ReadingAnchor | undefined) {
    if (!anchor) return false;
    const scroller = this.scrollElement ?? this.findScrollElement();
    if (!scroller) return false;
    this.scrollElement = scroller;
    const entries = Array.from(scroller.querySelectorAll<HTMLElement>('[data-entry-key]'))
      .map((entry) => ({ element: entry, entry_key: entry.dataset.entryKey ?? '' }))
      .filter((entry) => entry.entry_key);
    if (entries.length === 0) return false;
    const resolved = resolveAnchor(anchor, entries);
    if (resolved) {
      const target = entries[resolved.index].element;
      const nextOffset = target.getBoundingClientRect().top - scroller.getBoundingClientRect().top;
      this.viewport?.scrollBy({ top: nextOffset - anchor.offset });
      return entries[resolved.index].entry_key === anchor.entry_key ? 'matched' : 'fallback';
    }
    this.viewport?.scrollTo({ top: anchor.scroll_top });
    return 'fallback';
  }

  private restorePersistedAnchor() {
    if (!this.restoreOnMaterialization) return false;
    if (this.props.node.props.reading === 'following_latest') {
      this.restoreOnMaterialization = false;
      return false;
    }
    const result = this.restoreSavedAnchor(this.initialAnchor);
    if (!result) return false;
    // HTTP owner history and committed reply replay arrive independently.
    // Keep the original stable key through replay and late child layout, even
    // after a temporary fallback or a zero-height first match. Only new reader
    // input retires the hint; programmatic scroll reports must not replace it.
    return true;
  }

  private bindContent = (content: HTMLDivElement | null) => {
    this.contentObserver?.disconnect();
    this.contentObserver = null;
    if (!content) return;
    // App-owned stable entry anchors also survive late compiled children and
    // media layout. Shared end-follow alone handles the following state.
    const observer = new ResizeObserver(() => {
      if (!this.active || this.contentObserver !== observer) return;
      if (this.props.node.props.reading !== 'following_latest') {
        if (!this.restorePersistedAnchor() && this.lastAnchor) this.restoreAnchor(this.lastAnchor);
        this.rememberAnchor();
      }
    });
    this.contentObserver = observer;
    observer.observe(content);
  };

  private emitAnchor() {
    if (!this.active || this.anchorFrame || (this.restoreOnMaterialization && this.initialAnchor)) return;
    const epoch = this.epoch;
    this.anchorFrame = requestAnimationFrame(() => {
      this.anchorFrame = 0;
      if (!this.active || epoch !== this.epoch || this.viewport?.getExposes().following.get() !== 'paused') return;
      const snapshot = this.lastAnchor ?? this.captureAnchor();
      const anchor: ReadingAnchor | undefined = snapshot?.key
        ? {
          entry_key: snapshot.key,
          entry_index: snapshot.index ?? 0,
          ...(snapshot.previousKey ? { prev_entry_key: snapshot.previousKey } : {}),
          offset: snapshot.offset ?? 0,
          scroll_top: snapshot.scrollTop,
        }
        : undefined;
      this.reported = anchor;
      this.props.emit('timeline', 'timeline.reading', {
        state: this.props.node.props.reading === 'selecting_or_interacting' ? 'selecting_or_interacting' : 'reading_history',
        at_end: false,
        ...(anchor ? { anchor } : {}),
      });
    });
  }

  private rememberAnchor() {
    this.lastAnchor = this.heldAnchor ?? this.captureAnchor();
  }

  private entryElements(): HTMLElement[] {
    const scroller = this.scrollElement ?? this.findScrollElement();
    if (!scroller) return [];
    return Array.from(scroller.querySelectorAll<HTMLElement>('[data-entry-key]'));
  }

  /// A selection is recorded only inside one entry and only from text-node
  /// endpoints; an element-level boundary has no content offset the view can
  /// replay honestly, so nothing is stored for it.
  private onSelectionChange = () => {
    if (!this.active) return;
    const currentSelection = window.getSelection();
    if (currentSelection && !currentSelection.isCollapsed
      && this.capture.current?.contains(currentSelection.anchorNode)
      && this.capture.current.contains(currentSelection.focusNode)) {
      this.selectionSeen = true;
      this.viewport?.getExposes().pauseFollowing();
      if (this.props.node.props.reading !== 'selecting_or_interacting') {
        this.props.emit('timeline', 'timeline.reading', { state: 'selecting_or_interacting' });
      }
    }
    clearTimeout(this.selectionTimer);
    const epoch = this.epoch;
    this.selectionTimer = window.setTimeout(() => {
      this.selectionTimer = undefined;
      if (!this.active || epoch !== this.epoch) return;
      const selection = window.getSelection();
      if (!selection || selection.isCollapsed || selection.rangeCount === 0) {
        this.props.emit('timeline', 'timeline.selection', { clear: true });
        return;
      }
      const range = selection.getRangeAt(0);
      if (range.startContainer.nodeType !== Node.TEXT_NODE
        || range.endContainer.nodeType !== Node.TEXT_NODE) return;
      const entries = this.entryElements();
      const startEntry = entries.find((entry) => entry.contains(range.startContainer));
      const endEntry = entries.find((entry) => entry.contains(range.endContainer));
      if (!startEntry || startEntry !== endEntry) return;
      // Selecting committed text is interaction, not "follow the tail": new
      // content must not scroll the reader away from the span they are
      // holding.
      this.viewport?.getExposes().pauseFollowing();
      this.props.emit('timeline', 'timeline.reading', { state: 'selecting_or_interacting' });
      const entryKey = startEntry.dataset.entryKey;
      if (!entryKey) return;
      const root = textRoot(startEntry);
      const nodes = textNodes(root);
      const start = textOffset(nodes, range.startContainer, range.startOffset);
      const end = textOffset(nodes, range.endContainer, range.endOffset);
      if (start === null || end === null || end <= start) return;
      this.props.emit('timeline', 'timeline.selection', {
        entry_key: entryKey,
        text: root.textContent ?? '',
        start,
        end,
      });
    }, 160);
  };

  /// Replay a stored selection only while the same characters still start the
  /// entry, and never over a live selection the reader is making right now.
  private restoreSavedSelection() {
    // Follow mode means the tail is the place: restoring a highlight there
    // would drag the viewport away from the newest committed text.
    if (this.props.node.props.reading === 'following_latest') return;
    const saved = this.props.node.props.selection as ReadingSelection | undefined;
    if (!saved || this.selectionSeen || saved === this.restoredSelection) return;
    const selection = window.getSelection();
    if (!selection || !selection.isCollapsed) return;
    const entry = this.entryElements().find((row) => row.dataset.entryKey === saved.entry_key);
    if (!entry) return;
    const root = textRoot(entry);
    const text = root.textContent ?? '';
    if (!selectionApplies(saved, text)) return;
    const nodes = textNodes(root);
    const start = pointAt(nodes, saved.start);
    const end = pointAt(nodes, saved.end);
    if (!start || !end) return;
    const range = document.createRange();
    range.setStart(start.node, start.offset);
    range.setEnd(end.node, end.offset);
    selection.removeAllRanges();
    selection.addRange(range);
    this.restoredSelection = saved;
  }

  private bindViewport = (viewport: ReadingViewportHandle | null) => {
    this.offFollowing?.();
    this.offFollowing = undefined;
    this.viewport = viewport;
    const epoch = ++this.epoch;
    if (!viewport) return;
    const exposed = viewport.getExposes();
    const observe = () => {
      if (this.viewport !== viewport || epoch !== this.epoch) return;
      const following = exposed.following.get();
      // Initial/late host materialization must not override persisted reading.
      if (following === 'pending' && this.props.node.props.reading !== 'following_latest') {
        exposed.pauseFollowing();
        return;
      }
      queueMicrotask(() => {
        if (!this.active || this.viewport !== viewport || epoch !== this.epoch) return;
        const current = exposed.following.get();
        if (current === 'following' && this.props.node.props.reading !== 'following_latest') {
          this.props.emit('timeline', 'timeline.reading', { state: 'following_latest', at_end: true });
        } else if (current === 'paused') this.emitAnchor();
      });
    };
    this.offFollowing = exposed.following.subscribe(observe);
    observe();
  };

  private onScroll = (event: React.UIEvent<HTMLDivElement>) => {
    const target = event.target as HTMLElement;
    if (!this.scrollElement) this.scrollElement = this.findScrollElement();
    if (target !== this.scrollElement) return;
    if (this.heldAnchor && Math.abs(target.scrollTop - this.placedAt) > 1) this.heldAnchor = null;
    this.rememberAnchor();
    // Reading upward records a real place: the entry at the viewport top plus
    // its offset, so backfilled history above it does not move the reader.
    if (this.viewport?.getExposes().following.get() === 'paused') this.emitAnchor();
  };

  private onContentFocus = () => {
    if (!this.active) return;
    // Tab navigation can natively scroll a message action into view without
    // wheel/pointer input. The App owns that content interaction and its
    // stable anchor; the shared scroller still owns the follow lease.
    this.readerMoved();
    this.viewport?.getExposes().pauseFollowing();
    this.rememberAnchor();
    this.props.emit('timeline', 'timeline.reading', { state: 'selecting_or_interacting' });
  };

  render() {
    const { node, projection, emit } = this.props;
    const entries = this.entries();
    const history = node.props.window as TimelineWindow | undefined;
    const name = projection.identity?.display_name || undefined;
    const start = this.windowStart(entries);
    return (
      <section className="timeline" hidden={node.props.hidden} aria-label={t('timeline.label')}>
        {/* One bounded announcement per committed round; the answer itself is
            not read again. */}
        <span className="sr-only" aria-live="polite">{this.state.announcement}</span>
        <div
          className="timeline-capture"
          ref={this.capture}
          data-reading={node.props.reading}
          data-wrap={node.props.wrap === true ? 'on' : 'off'}
          onScrollCapture={this.onScroll}
          onWheelCapture={this.readerMoved}
          onKeyDownCapture={this.readerMoved}
          onPointerDown={(event) => {
            this.readerMoved();
            if ((event.target as Element).closest('pre,button,details,input,textarea,select,[role="button"]')) {
              this.viewport?.getExposes().pauseFollowing();
              emit('timeline', 'timeline.reading', { state: 'selecting_or_interacting' });
            }
          }}
        >
          <MessageRoot className="timeline-root" a11yLabel={t('timeline.label')} newContentCount={node.props.new_count}>
            <ReadingViewport className="timeline-viewport" ref={this.bindViewport}>
              <div className="timeline-column" ref={this.bindContent} onFocusCapture={this.onContentFocus}>
                {start === 0 ? history?.floor
                  ? <div className="im-system">
                    {history.error && <span role="status">{t('history.error', { detail: history.error })} </span>}
                    <Button variant="ghost" size="sm" disabled={history.loading} onClick={this.loadOlder}>
                      {t(history.loading ? 'history.loading' : 'timeline.loadOlder')}
                    </Button></div>
                  : <SubmissionHistory node={node} emit={emit} />
                  : <div className="im-system"><Button variant="ghost" size="sm" onClick={this.showEarlier}>
                    {t('timeline.earlier', { count: Math.min(start, WINDOW_ENTRIES) })}
                  </Button></div>}
                {entries.length === 0
                  ? <EmptyTimeline connection={projection.connection} demo={projection.source === 'demo'} name={name} />
                  : <TimelineEntries entries={entries} start={start} emit={emit} name={name} onOpenWork={this.props.onOpenWork} stepsInspect={this.props.projection.steps_inspect} liveSource={this.props.projection.source === 'live'} />}
              </div>
            </ReadingViewport>
            <ScrollScrollbar orientation="vertical" className="timeline-scrollbar">
              <ScrollThumb className="timeline-thumb" />
            </ScrollScrollbar>
          </MessageRoot>
          {(node.props.reading !== 'following_latest' || this.state.jumpFocused) && (
            <div className="jump-latest" onFocusCapture={() => this.setState({ jumpFocused: true })}
              onBlurCapture={() => this.setState({ jumpFocused: false })}>
              <Button variant="secondary" size="sm" onClick={() => emit('timeline', 'timeline.latest')}>
                <Icon name="down" size={15} />
                {node.props.new_count > 0 ? t('timeline.newContent', { count: node.props.new_count }) : t('timeline.latest')}
              </Button>
            </div>
          )}
        </div>
      </section>
    );
  }
}

/// The rendered text of one entry, excluding its chrome (meta line, receipt
/// footer): a selection replay must address the content the reader saw.
function textRoot(entry: HTMLElement): HTMLElement {
  return entry.querySelector<HTMLElement>('.entry-body') ?? entry;
}

function textNodes(root: HTMLElement): Text[] {
  const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
  const nodes: Text[] = [];
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    if (node.nodeType === Node.TEXT_NODE) nodes.push(node as Text);
  }
  return nodes;
}

function textOffset(nodes: Text[], container: Node, offset: number): number | null {
  let total = 0;
  for (const node of nodes) {
    if (node === container) return total + offset;
    total += node.data.length;
  }
  return null;
}

function pointAt(nodes: Text[], offset: number): { node: Text; offset: number } | null {
  let remaining = offset;
  for (const node of nodes) {
    const length = node.data.length;
    if (remaining <= length) return { node, offset: remaining };
    remaining -= length;
  }
  const last = nodes[nodes.length - 1];
  return last ? { node: last, offset: last.data.length } : null;
}
