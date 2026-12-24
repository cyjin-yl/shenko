import { message as m } from './messages';
import type { DegradedDocument, TimelinePart, UiState } from './projection';
import { isObject, validRevision, isTimelineChunk, type TimelineChunk } from './live-validation';

interface TimelineEffects {
  noteFreshlyCommitted(): void;
  scheduleTaskRefresh(): void;
}

/** Merges durable stream/replay facts; never parses model control syntax. */
export class TimelineReducer {
  private readonly pendingChunks = new Map<string, Map<number, TimelineChunk>>();
  private readonly pendingReasoning = new Map<string, Map<number, string>>();
  private readonly retiredSteps = new Set<string>();
  private readonly retiredStreams = new Set<string>();
  constructor(private readonly state: UiState, private readonly emit: () => void,
    private readonly effects: TimelineEffects) {}

  private streamKey(data: {stream_id?: unknown; request_id?: unknown; attempt_id?: unknown; message_id?: unknown}): string {
    return JSON.stringify([data.message_id, data.request_id, data.attempt_id, data.stream_id]);
  }

  private retired(data: {message_id: string; stream_id?: unknown; request_id?: unknown; attempt_id?: unknown}): boolean {
    return this.retiredSteps.has(data.message_id) || this.retiredStreams.has(this.streamKey(data));
  }

  private partKey(data: Record<string, unknown>): string {
    return JSON.stringify([
      String(data.stream_id ?? ''),
      String(data.request_id ?? ''),
      String(data.attempt_id ?? ''),
      String(data.message_id),
      String(data.part_id),
    ]);
  }

  private isCorrectedText(part: {
    message_id: string; part_id: string; commit_ref: string; step_id?: unknown;
  }): boolean {
    // This is the server's existing corrected-part identity, not a general
    // convention for arbitrary part IDs containing '@'.
    return part.step_id === part.message_id &&
      part.part_id === `text/0@${part.commit_ref}`;
  }

  private isOriginalText(part: {
    message_id: string; part_id: string; step_id?: unknown;
  }, messageId: string, stepId: string): boolean {
    return part.message_id === messageId && part.part_id === 'text/0' &&
      (typeof part.step_id === 'string' ? part.step_id : part.message_id) === stepId;
  }

  /** Rendered rows compare parts by identity, so a visible change makes a new object. */
  private replacePart(part: TimelinePart, patch: Partial<TimelinePart>): TimelinePart {
    const next = { ...part, ...patch };
    this.state.timeline = this.state.timeline.map((row) => (row === part ? next : row));
    return next;
  }

  private discardOriginalTextChunks(messageId: string, stepId: string, commitRef: string): boolean {
    let discarded = false;
    // A gap can have been buffered before any part exists. Match its facts,
    // not a string prefix of the compound key, and leave other parts alone.
    for (const [key, pending] of this.pendingChunks) {
      for (const [sequence, chunk] of pending) {
        if (this.isOriginalText(chunk, messageId, stepId) &&
          (chunk.type === 'stream_part' || chunk.commit_ref === commitRef)) discarded = pending.delete(sequence) || discarded;
      }
      if (pending.size === 0) this.pendingChunks.delete(key);
    }
    return discarded;
  }

  /** An older page adds committed steps above everything held here. It is
   * neither new content nor a new step, so no counter or refresh follows it. */
  mergeOlder(items: readonly unknown[]): void {
    const held = new Set(this.state.timeline.filter((part) => part.committed).map((part) => part.message_id));
    const parts: TimelinePart[] = [];
    const documents = new Map(this.state.documents.map((row) => [row.document_id, row]));
    const older: DegradedDocument[] = [];
    for (const item of items) {
      if (!isObject(item)) continue;
      if (item.type === 'timeline_part' && isTimelineChunk(item) && typeof item.step_id === 'string') {
        if (!held.has(item.message_id)) parts.push(this.committedPart(item, item.step_id));
      } else if (item.type === 'document') {
        const document = this.degradedDocument(item);
        if (document && !documents.has(document.document_id)) {
          documents.set(document.document_id, document);
          older.push(document);
        }
      } else if (item.type === 'document_error') this.noteDocumentError(item);
    }
    this.state.timeline = [...parts, ...this.state.timeline];
    this.state.documents = [...older, ...this.state.documents];
  }

  private committedPart(data: TimelineChunk, stepId: string): TimelinePart {
    return {
      role: 'subject',
      web_content: typeof data.web_content === 'boolean' ? data.web_content : undefined,
      content: data.content, message_id: data.message_id, part_id: data.part_id, part_revision: data.part_revision,
      next_chunk_seq: data.chunk_seq + 1, committed: true, step: data.step, step_id: stepId, commit_ref: data.commit_ref,
      ...(validRevision(data.commit_seq) ? { commit_seq: data.commit_seq } : {}),
      observed_at: '', recorded_at: typeof data.recorded_at === 'string' ? data.recorded_at : undefined,
      ...(typeof data.stream_id === 'string' ? { stream_id: data.stream_id } : {}),
      ...(typeof data.request_id === 'string' ? { request_id: data.request_id } : {}),
      ...(typeof data.attempt_id === 'string' ? { attempt_id: data.attempt_id } : {}),
      terminal: true, gap: false,
    };
  }

  /** Replay repeats a committed failure; the same reason for the same step is one fact. */
  noteDocumentError(data: Record<string, unknown>): string | undefined {
    if (typeof data.reason !== 'string') return;
    const view = { source_step_id: String(data.source_step_id ?? ''), source_commit: String(data.source_commit ?? ''), reason: data.reason };
    if (!this.state.document_errors.some((row) => row.source_step_id === view.source_step_id && row.reason === view.reason)) {
      this.state.document_errors = [...this.state.document_errors, view];
    }
    return view.reason;
  }

  handleTimelinePart(data: Record<string, unknown>): void {
    if (
      !isTimelineChunk(data) ||
      typeof data.step_id !== 'string' ||
      data.step < 1
    ) {
      return;
    }
    this.applyChunk(data, false);
  }

  private applyChunk(data: TimelineChunk, isStream: boolean): void {
    if (isStream && this.retired(data)) return;
    // Replay repeats known chunks. They reach listeners only when they add a fact.
    let changed = false;
    if (!isStream && (this.state.step === null || data.step > this.state.step)) {
      this.state.step = data.step;
      changed = true;
      // A new committed step may have started or settled delegations; the
      // task list behind the IM threads and Inspect branches follows it.
      this.effects.scheduleTaskRefresh();
    }
    if (!isStream) this.dropReasoningGaps(data.message_id);
    const recordedAt = typeof data.recorded_at === 'string' && Number.isFinite(Date.parse(data.recorded_at))
      ? data.recorded_at : undefined;
    const stepId = typeof data.step_id === 'string' ? data.step_id : data.message_id;
    const correction = data.part_id === 'text/0' ? this.state.timeline.find((part) =>
      part.committed && this.isCorrectedText(part) &&
      part.message_id === data.message_id && part.step_id === stepId &&
      (isStream || part.commit_ref === data.commit_ref)) : undefined;
    if (correction) {
      // A corrected committed body stays authoritative through late stream
      // chunks and reconnect replay. Do not attach the divergent stream's
      // identity to the corrected part or append its old text again.
      if (this.discardOriginalTextChunks(data.message_id, stepId, correction.commit_ref)) changed = true;
      if (changed) this.emit();
      return;
    }
    const key = this.partKey(data);
    const origin = this.streamKey(data);
    let replacedIndex = -1;
    let matched: TimelinePart | undefined;
    if (!isStream && data.chunk_seq === 0) {
      const corrected = this.isCorrectedText(data);
      const superseded = (part: TimelinePart) => part.message_id === data.message_id && (
        (!part.committed && (part.part_id === data.part_id || (corrected && this.isOriginalText(part, data.message_id, stepId)))) ||
        (corrected && part.commit_ref === data.commit_ref && this.isOriginalText(part, data.message_id, stepId)));
      const matchesOrigin = typeof data.stream_id === 'string' && typeof data.request_id === 'string' && typeof data.attempt_id === 'string';
      if (matchesOrigin) matched = this.state.timeline.find(part => superseded(part) && this.streamKey(part) === origin);
      replacedIndex = this.state.timeline.findIndex(superseded);
      if (replacedIndex >= 0) {
        this.state.timeline = this.state.timeline.filter(part => !superseded(part));
        changed = true;
      }
      if (data.part_id === 'text/0' || corrected) this.discardOriginalTextChunks(data.message_id, stepId, data.commit_ref);
    }
    let existing = this.state.timeline.find(part => part.message_id === data.message_id && part.part_id === data.part_id &&
      (isStream ? this.streamKey(part) === origin : part.committed && part.commit_ref === data.commit_ref));
    if (isStream && this.state.timeline.some(part => part.committed && part.message_id === data.message_id
      && part.part_id === data.part_id)) return;

    const chunkSeq = data.chunk_seq;
    if (existing && !isStream) {
      const commitSeq = validRevision(data.commit_seq) ? data.commit_seq : existing.commit_seq;
      const recorded = recordedAt ?? existing.recorded_at;
      if (commitSeq !== existing.commit_seq || recorded !== existing.recorded_at) {
        existing = this.replacePart(existing, { commit_seq: commitSeq, recorded_at: recorded });
        changed = true;
      }
    }
    if (existing && chunkSeq < existing.next_chunk_seq) {
      // Committed replay and reconnect duplicates are idempotent. No
      // browser-visible step counter substitutes for message/part identity.
      if (changed) this.emit();
      return;
    }
    if (chunkSeq > (existing?.next_chunk_seq ?? 0)) {
      const pending = this.pendingChunks.get(key) ?? new Map<number, TimelineChunk>();
      pending.set(chunkSeq, data);
      this.pendingChunks.set(key, pending);
      if (existing && !existing.gap) this.replacePart(existing, { gap: true });
      this.state.display.notice = isStream
        ? m('stream.gap')
        : m('stream.committedGap');
      this.emit();
      return;
    }

    const appended = data.content;
    if (existing) {
      const next = this.replacePart(existing, {
        content: existing.content + appended,
        ...(typeof data.web_content === 'boolean' ? { web_content: data.web_content } : {}),
        next_chunk_seq: existing.next_chunk_seq + 1,
        part_revision: data.part_revision,
        observed_at: typeof data.observed_at === 'string' ? data.observed_at : existing.observed_at,
        terminal: data.terminal === true || !isStream || existing.terminal,
      });
      if (!isStream) {
        // This chunk came from the committed projection: the text now has an
        // S1 step, so the view may label it committed from here on.
        if (!next.committed) this.effects.noteFreshlyCommitted();
        next.committed = true;
        next.step = data.step;
        if (typeof data.step_id === 'string') next.step_id = data.step_id;
        next.commit_ref = data.commit_ref;
      }
      this.applyPending(next, key);
    } else {
      if (!isStream) this.effects.noteFreshlyCommitted();
      const part: TimelinePart = {
        role: 'subject',
        web_content: typeof data.web_content === 'boolean' ? data.web_content : undefined,
        content: appended,
        message_id: data.message_id,
        part_id: data.part_id,
        part_revision: data.part_revision,
        next_chunk_seq: 1,
        committed: !isStream,
        step: data.step,
        step_id: typeof data.step_id === 'string' ? data.step_id : data.message_id,
        commit_ref: data.commit_ref,
        ...(validRevision(data.commit_seq) ? { commit_seq: data.commit_seq } : {}),
        observed_at: typeof data.observed_at === 'string' ? data.observed_at : '',
        recorded_at: recordedAt,
        reasoning: typeof data.reasoning === 'string' ? data.reasoning : matched?.reasoning,
        ...(matched?.tool_calls ? { tool_calls: matched.tool_calls } : {}),
        ...(typeof data.stream_id === 'string' ? { stream_id: data.stream_id } : {}),
        ...(typeof data.request_id === 'string' ? { request_id: data.request_id } : {}),
        ...(typeof data.attempt_id === 'string' ? { attempt_id: data.attempt_id } : {}),
        terminal: data.terminal === true || !isStream,
        gap: false,
      };
      this.applyPending(part, key);
      if (replacedIndex >= 0) {
        // Keep the replaced entry's reading order, with the actual corrected
        // wire identity so a browser witness can bind it to the S1 fact.
        const timeline = [...this.state.timeline];
        timeline.splice(replacedIndex, 0, part);
        this.state.timeline = timeline;
      } else {
        this.state.timeline = [...this.state.timeline, part];
      }
    }
    if (this.state.display.reading === 'following_latest') {
      this.state.display.scroll_request += 1;
    } else if (appended) {
      this.state.display.new_count += 1;
    }
    this.emit();
  }

  private applyPending(part: TimelinePart, key: string): void {
    const pending = this.pendingChunks.get(key);
    if (!pending) return;
    while (pending.has(part.next_chunk_seq)) {
      const next = pending.get(part.next_chunk_seq)!;
      part.content += next.content;
      part.next_chunk_seq += 1;
      part.part_revision = next.part_revision;
      if (next.terminal === true) part.terminal = true;
      if (typeof next.web_content === 'boolean') part.web_content = next.web_content;
      if (typeof next.observed_at === 'string') part.observed_at = next.observed_at;
      pending.delete(part.next_chunk_seq - 1);
    }
    part.gap = pending.size > 0;
    if (pending.size === 0) this.pendingChunks.delete(key);
  }

  // A validated semantic document already degraded for this connection's
  // attested capabilities. Replay arrives in commit order, so the last
  // projection of a document_id is the newest committed one; the source
  // step it came from is projected so the surface renders beside that step.
  handleDocument(data: Record<string, unknown>): void {
    const next = this.degradedDocument(data);
    if (!next) return;
    // Replacing in place keeps commit arrival order, so an unplaced surface
    // still reads in the order the subject produced it.
    const index = this.state.documents.findIndex(
      (row) => row.document_id === next.document_id,
    );
    this.state.documents = index >= 0
      ? this.state.documents.map((row, at) => (at === index ? next : row))
      : [...this.state.documents, next];
    if (this.state.display.reading === 'following_latest') {
      this.state.display.scroll_request += 1;
    }
    this.emit();
  }

  private degradedDocument(data: Record<string, unknown>): DegradedDocument | undefined {
    if (data.schema_version !== 1 || !isObject(data.degraded)) return;
    const degraded = data.degraded as unknown as DegradedDocument;
    if (typeof degraded.document_id !== 'string' || typeof degraded.revision !== 'string') return;
    if (!Array.isArray(degraded.options)) return;
    return {
      ...degraded,
      ...(typeof data.source_step_id === 'string' && data.source_step_id ? { source_step_id: data.source_step_id } : {}),
      ...(typeof data.source_commit === 'string' && data.source_commit ? { source_commit: data.source_commit } : {}),
    };
  }

  // Stream parts obey the same part/chunk contract as committed parts, with
  // two honest relaxations: step may be 0 (no committed step exists yet —
  // the client never invents one) and chunks may merge into a committed base
  // part when the server projected exactly the streamed prefix. A chunk that
  // does not fit is buffered as a gap, never patched over.
  handleReasoning(frame: Record<string, unknown>): void {
    const row = frame.part;
    if (frame.schema_version !== 2 || !this.state.streaming || !isObject(row)
      || typeof row.message_id !== 'string' || typeof row.stream_id !== 'string'
      || typeof row.request_id !== 'string' || typeof row.attempt_id !== 'string'
      || typeof row.content !== 'string' || !row.content || !validRevision(row.chunk_seq)
      || !validRevision(row.commit_seq) || typeof row.recorded_at !== 'string' || !Number.isFinite(Date.parse(row.recorded_at))
      || typeof frame.commit_ref !== 'string') return;
    if (this.retired({ ...row, message_id: row.message_id }) || this.state.timeline.some(part => part.message_id === row.message_id && part.committed)) return;
    let part = this.state.timeline.find(part => part.message_id === row.message_id && part.part_id === 'text/0'
      && part.stream_id === row.stream_id && part.request_id === row.request_id && part.attempt_id === row.attempt_id);
    const key = this.partKey({ ...row, part_id: 'text/0' });
    const expected = part?.next_reasoning_seq ?? 0;
    if (row.chunk_seq < expected) return;
    if (row.chunk_seq > expected) {
      const pending = this.pendingReasoning.get(key) ?? new Map<number, string>();
      pending.set(row.chunk_seq, row.content);
      this.pendingReasoning.set(key, pending);
      this.state.display.notice = m('stream.gap');
      this.emit();
      return;
    }
    part ??= this.openPart(row as Record<string, string>, { commit_ref: frame.commit_ref, commit_seq: row.commit_seq, recorded_at: row.recorded_at });
    const next = this.replacePart(part, {
      reasoning: (part.reasoning ?? '') + row.content, next_reasoning_seq: row.chunk_seq + 1,
    });
    const pending = this.pendingReasoning.get(key);
    for (let sequence = row.chunk_seq + 1; pending?.has(sequence); sequence += 1) {
      next.reasoning += pending.get(sequence)!;
      pending.delete(sequence);
      next.next_reasoning_seq = sequence + 1;
    }
    if (pending?.size === 0) this.pendingReasoning.delete(key);
    this.emit();
  }

  private openPart(row: Record<string, string>, facts: Partial<TimelinePart>): TimelinePart {
    const part: TimelinePart = { role: 'subject', content: '', message_id: row.message_id, part_id: 'text/0',
      part_revision: 'r1', next_chunk_seq: 0, committed: false, terminal: false, step: 0,
      step_id: row.message_id, commit_ref: '', observed_at: '', stream_id: row.stream_id,
      request_id: row.request_id, attempt_id: row.attempt_id, gap: false, ...facts };
    this.state.timeline = [...this.state.timeline, part];
    return part;
  }

  /** The new end of one call the model is writing. `from` 0 starts it over;
   * text that does not continue what is held waits for the next full copy. */
  handleToolCall(frame: Record<string, unknown>): void {
    if (frame.schema_version !== 2 || !this.state.streaming || typeof frame.message_id !== 'string'
      || typeof frame.stream_id !== 'string' || typeof frame.request_id !== 'string' || typeof frame.attempt_id !== 'string'
      || typeof frame.index !== 'number' || typeof frame.name !== 'string' || typeof frame.call_id !== 'string'
      || typeof frame.text !== 'string' || typeof frame.from !== 'number') return;
    if (this.retired({ ...frame, message_id: frame.message_id })
      || this.state.timeline.some((part) => part.message_id === frame.message_id && part.committed)) return;
    const origin = this.streamKey(frame);
    const part = this.state.timeline.find((row) => row.part_id === 'text/0' && this.streamKey(row) === origin)
      ?? this.openPart(frame as Record<string, string>, {});
    const calls = part.tool_calls ?? [];
    const held = calls.find((call) => call.index === frame.index);
    if (frame.from > 0 && held?.received !== frame.from) return;
    const received = frame.from + new TextEncoder().encode(frame.text).length;
    const next = { index: frame.index, id: frame.call_id, name: frame.name, written: frame.written === true, received,
      arguments: (frame.from > 0 ? held!.arguments : '') + frame.text };
    this.replacePart(part, { tool_calls: held ? calls.map((call) => (call === held ? next : call)) : [...calls, next] });
    if (this.state.display.reading === 'following_latest') this.state.display.scroll_request += 1;
    this.emit();
  }

  handleStreamPart(data: Record<string, unknown>): void {
    if (!this.state.streaming || !isTimelineChunk(data)) return;
    this.applyChunk(data, true);
  }

  /**
   * Authoritative ledger notice that an uncommitted in-flight stream belongs
   * to a retired or branch-superseded step. Drops only uncommitted live parts
   * matching that `message_id` and any buffered chunks; committed steps are
   * never touched.
   */
  handleStreamRetired(data: Record<string, unknown>): void {
    if (data.schema_version !== 2 || typeof data.message_id !== 'string' || !data.message_id) return;
    const messageId = data.message_id;
    const scoped = typeof data.stream_id === 'string' && typeof data.attempt_id === 'string' && typeof data.request_id === 'string';
    const origin = this.streamKey(data);
    const same = (part: {message_id: string; stream_id?: unknown; request_id?: unknown; attempt_id?: unknown}) =>
      part.message_id === messageId && (!scoped || this.streamKey(part) === origin);
    if (scoped) {
      this.retiredStreams.add(origin);
      this.pendingReasoning.delete(this.partKey({ ...data, part_id: 'text/0' }));
    } else {
      this.retiredSteps.add(messageId);
      this.dropReasoningGaps(messageId);
    }
    let changed = false;
    const next = this.state.timeline.filter((part) => {
      if (!part.committed && same(part)) {
        changed = true;
        return false;
      }
      return true;
    });
    for (const [key, pending] of this.pendingChunks) {
      for (const [seq, chunk] of pending) {
        if (same(chunk) && chunk.type === 'stream_part') {
          pending.delete(seq);
        }
      }
      if (pending.size === 0) this.pendingChunks.delete(key);
    }
    if (changed) {
      this.state.timeline = next;
      this.emit();
    }
  }

  private dropReasoningGaps(messageId: string): void {
    for (const key of this.pendingReasoning.keys()) {
      if (JSON.parse(key)[3] === messageId) this.pendingReasoning.delete(key);
    }
  }

  dispose(): void {
    this.pendingChunks.clear();
    this.pendingReasoning.clear();
    this.retiredSteps.clear();
    this.retiredStreams.clear();
  }
}
