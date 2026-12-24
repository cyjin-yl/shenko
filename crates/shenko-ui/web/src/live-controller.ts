import { message as m, text as t } from './messages';
import {
  UI_INTENT_SCHEMA,
  UI_PROJECTION_SCHEMA,
  buildProjection,
  inTimelineWindow,
  semanticHash,
  type ProjectionController,
  type ServerCapabilities,
  type Submission,
  type SubmissionPayload,
  type TimelinePosition,
  type PendingAttachment,
  type WebAttachmentRef,
  type UiIntent,
  type UiProjection,
  type ViewName,
} from './projection';
import { applyDisplayIntent, DRAFT_KEY, ReadingPlace, storageSet } from './ui-preferences';
import { saveSubmission, saveAction, storedActions, type PendingAction } from './pending-inputs';
import { initialState } from './live-state';
import { isObject, validRevision } from './live-validation';
import { SocketTransport } from './socket-transport';
import { LiveReadModels } from './live-read-models';
import { TimelineReducer } from './timeline-reducer';
import { InputReducer } from './input-reducer';
import { UiApi } from './ui-api';
import { readTimelineHistory, saveTimelineHistory } from './timeline-history';

const RECEIPT_REFRESH_MS = 2000;
const PAINT_MS = 50;
const MAX_PAINT_GAP_MS = 500;
/** Longer than a scheduler hop, so the timer runs after the renderer's own task. */
const PAINT_PROBE_MS = 16;
const VALID_VIEWS: Record<ViewName, true> = { timeline: true, tasks: true, memory: true, config: true, playground: true };

function uid(): string {
  if (globalThis.crypto && typeof globalThis.crypto.randomUUID === 'function') {
    return globalThis.crypto.randomUUID();
  }
  return `id-${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 10)}`;
}

function timelinePosition(value: unknown): TimelinePosition | undefined {
  return isObject(value) && validRevision(value.seq) && validRevision(value.step_no) && typeof value.step_id === 'string'
    ? { seq: value.seq, step_no: value.step_no, step_id: value.step_id } : undefined;
}

export function createLiveController(): ProjectionController {
  return new LiveController();
}

class LiveController implements ProjectionController {
  private state = initialState();
  // Server history is readable without becoming this browser's pending outbox.
  private localOutbox = new Set(this.state.submissions.map((row) => row.payload.submission_id));
  private listeners = new Set<() => void>();
  private revision = 0;
  private cached: UiProjection;
  /** The state changed after `cached` was built. */
  private stale = false;
  /** Listeners have not been told about the newest state. */
  private unpainted = false;
  private paintTimer: number | null = null;
  private nextPaintAt = 0;
  private paintedDraft = this.state.draft;
  private handlingIntent = false;
  /** A reading place changes no action and nothing on screen, so moving it only makes `cached` stale. */
  private placeMoved = false;
  private readonly place = new ReadingPlace(() => { this.placeMoved = true; }, () => this.emit());
  private readonly api = new UiApi();
  private readonly readModels: LiveReadModels;
  private readonly timeline: TimelineReducer;
  private readonly inputs: InputReducer;
  private readonly transport: SocketTransport;
  private disposed = false;
  private inspectActive = false;
  private historyScope = document.documentElement.dataset.timelineScope || '';
  private historyTimer: number | null = null;
  private replayEpoch = '';
  /// The newest committed step received, and the one before it. Documents
  /// follow their step, so only the earlier step is known to be complete.
  private newestCommitted: { seq: number; step: string } | undefined;
  private resumeAfter: { seq: number; step: string } | undefined;
  private receiptTimer: number | null = null;
  /// One durable origin identity per (key, exact desired bytes): pressing save
  /// again for the same value resolves the original change instead of
  /// submitting a second one.
  private configOrigins = new Map<string, string>();
  /** One stable request id per (work, action, revision). */
  private workRequests = new Map<string, string>();
  /// Actions whose admission is still open, keyed by the durable submission
  /// ID the Store knows. Restored before the socket connects so a reopen
  /// reconciles the original decision instead of admitting a second one.
  private pendingActions = storedActions();
  private editing: Submission | undefined;

  constructor() {
    const history = readTimelineHistory(this.historyScope);
    if (history) {
      this.state.timeline = history.parts;
      const rows = new Map(this.state.submissions.map(row => [row.payload.submission_id, row]));
      for (const row of history.inputs) {
        const id = row.payload.submission_id;
        const pending = rows.get(id);
        if (!pending) rows.set(id, row);
        else if (pending.receipt === 'unknown' && pending.payload.subject_id === row.payload.subject_id
          && pending.payload.message_id === row.payload.message_id && pending.payload.content === row.payload.content
          && pending.payload.mode === row.payload.mode) {
          Object.assign(pending, row, { send_epoch: Math.max(row.send_epoch, pending.send_epoch) });
        }
      }
      this.state.submissions = [...rows.values()];
    }
    this.inputs = new InputReducer(this.state, this.localOutbox, this.pendingActions,
      () => this.emit(), () => this.scheduleReceiptRefresh(), (submission) => this.restoreEdit(submission));
    this.readModels = new LiveReadModels(this.state, this.api, () => this.emit(), {
      applySubmissionView: (submission, data, persist) => this.inputs.applySubmissionView(submission, data, persist),
      refreshSubmissions: () => this.refreshSubmissions(),
      scheduleReceiptRefresh: () => this.scheduleReceiptRefresh(),
    });
    this.timeline = new TimelineReducer(this.state, () => this.emit(), this.readModels);
    this.transport = new SocketTransport({
      resume: () => this.resumeQuery(),
      connection: (connection, seconds) => {
        this.state.connection = connection;
        this.state.reconnect_seconds = seconds;
        this.emit();
      },
      countdown: (seconds) => { this.state.reconnect_seconds = seconds; this.emit(); },
      opened: () => this.onOpen(),
      closed: () => this.onClose(),
      message: (event) => this.onMessage(event),
    });
    document.documentElement.dataset.theme = this.state.display.theme;
    document.documentElement.classList.toggle('dark', this.state.display.theme === 'dark');
    document.documentElement.classList.toggle('light', this.state.display.theme === 'light');
    this.cached = buildProjection(this.state, ++this.revision);
    this.transport.connect();
    void this.readModels.loadSelf();
    void this.readModels.loadConfig();
    void this.readModels.loadConfigEntries();
    void this.readModels.loadTasks();
    void this.readModels.loadMemory();
    void this.readModels.loadStepsInspect();
    // Works can be lenses beside the stream, so they are known from the start.
    void this.readModels.loadPlayground();
    void this.readModels.loadHealth();
    void this.readModels.loadManifest();
  }

  projection(): UiProjection {
    if (this.stale || this.placeMoved) {
      this.cached = buildProjection(this.state, ++this.revision);
      this.stale = false;
      this.placeMoved = false;
    }
    return this.cached;
  }

  subscribe(listener: () => void): () => void {
    this.listeners.add(listener);
    return () => this.listeners.delete(listener);
  }

  /** Socket frames and read results share one paint. An intent paints before
   * dispatch returns, and a changed draft paints at once because the next
   * keystroke edits the text on screen. */
  private emit(): void {
    this.queueHistorySave();
    this.stale = true;
    this.unpainted = true;
    if (this.handlingIntent) return;
    if (this.state.draft !== this.paintedDraft) this.notify();
    else this.schedulePaint();
  }

  private notify(): void {
    this.unpainted = false;
    this.paintedDraft = this.state.draft;
    this.listeners.forEach((listener) => listener());
  }

  private schedulePaint(): void {
    if (this.paintTimer !== null || this.disposed) return;
    this.paintTimer = window.setTimeout(() => this.paint(), Math.max(PAINT_MS, this.nextPaintAt - performance.now()));
  }

  /** Paints that follow each other leave a gap as long as the last one took,
   * so a long history cannot keep the main thread busy. A frame after a quiet
   * time waits only PAINT_MS. */
  private paint(): void {
    this.paintTimer = null;
    if (!this.unpainted) return;
    const started = performance.now();
    this.notify();
    this.paintTimer = window.setTimeout(() => {
      this.paintTimer = null;
      const now = performance.now();
      this.nextPaintAt = now + Math.min(MAX_PAINT_GAP_MS, now - started);
      if (this.unpainted) this.schedulePaint();
    }, PAINT_PROBE_MS);
  }

  dispatch(intent: UiIntent): void {
    if (this.disposed) return;
    const waiting = this.unpainted;
    this.unpainted = false;
    this.handlingIntent = true;
    try {
      this.handleIntent(intent);
    } finally {
      this.handlingIntent = false;
      if (this.unpainted) this.notify();
      else this.unpainted = waiting;
    }
  }

  private handleIntent(intent: UiIntent): void {
    const current = this.stale ? this.projection() : this.cached;
    const action = current.actions[intent.action_id];
    if (
      intent.schema_version !== UI_INTENT_SCHEMA ||
      intent.surface_id !== current.surface_id ||
      current.schema_version !== UI_PROJECTION_SCHEMA ||
      !action
    ) {
      return;
    }
    if (action.revision !== intent.action_revision) {
      this.state.display.notice = m('error.staleAction');
      this.emit();
      return;
    }
    if (!action.enabled) return;
    if (action.kind === 'composer.draft' && this.editing && typeof intent.payload.value === 'string') {
      if (this.saveEditDraft(intent.payload.value)) this.state.draft = intent.payload.value;
      this.emit();
      return;
    }
    if (applyDisplayIntent(this.state, action.kind, intent.payload, () => this.emit(), this.place)) return;

    switch (action.kind) {
      case 'view.select': {
        const view = intent.payload.view;
        if (typeof view === 'string' && Object.hasOwn(VALID_VIEWS, view)) {
          this.state.display.view = view as ViewName;
          this.state.display.panel_open = false;
          this.emit();
          if (view === 'tasks') void this.readModels.loadTasks();
          if (view === 'memory') void this.readModels.loadMemory();
          if (view === 'playground') void this.readModels.loadPlayground();
          if (view === 'config') {
            void this.readModels.loadConfig();
            void this.readModels.loadConfigEntries();
            void this.readModels.loadSelf();
            void this.readModels.loadHealth();
            void this.readModels.loadManifest();
          }
        }
        break;
      }
      case 'composer.attach': {
        const files = Array.isArray(intent.payload.files) ? intent.payload.files.filter((file): file is File => file instanceof File) : [];
        for (const file of files) void this.uploadAttachment(file);
        break;
      }
      case 'composer.detach': {
        const id = intent.payload.local_id;
        const removed = this.state.attachments.find((item) => item.local_id === id);
        const attachments = this.state.attachments.filter((item) => item.local_id !== id);
        if (this.saveEditDraft(this.state.draft, attachments)) {
          this.state.attachments = attachments;
          if (removed?.preview) URL.revokeObjectURL(removed.preview);
        }
        this.emit();
        break;
      }
      case 'part.copy':
        void this.copyText(String(action.payload?.content ?? ''));
        break;
      case 'config.draft': {
        const entry = intent.payload.entry;
        const value = intent.payload.value;
        if (typeof entry === 'string' && typeof value === 'string') {
          this.state.config_drafts = { ...(this.state.config_drafts ?? {}), [entry]: value };
          this.emit();
        }
        break;
      }
      case 'config.apply':
        void this.applyConfigEntry(action.payload?.namespace, action.payload?.logical_key);
        break;
      case 'owner.claim.draft':
        this.state.claim_draft = typeof intent.payload?.value === 'string' ? intent.payload.value : '';
        this.emit();
        break;
      case 'owner.claim':
        void this.claimOwnership();
        break;
      case 'work.open':
        void this.readModels.openWork(action.payload?.artifact_id);
        break;
      case 'work.stage':
        void this.actOnWork('stage', action.payload?.artifact_id);
        break;
      case 'work.publish':
        void this.actOnWork('publish', action.payload?.artifact_id);
        break;
      case 'work.rollback':
        void this.actOnWork('rollback', action.payload?.artifact_id);
        break;
      case 'composer.append':
        // One send, as in Claude Code: with steering available the server
        // binds the message to the request in flight, if there is one, and
        // otherwise places it at the next boundary like any message.
        this.sendWithMode(this.state.capabilities.steer ? 'steer' : 'append');
        break;
      case 'submission.edit': {
        const id = action.payload?.submission_id;
        const submission = this.state.submissions.find((item) => item.payload.submission_id === id);
        if (submission) this.editSubmission(submission);
        break;
      }
      case 'composer.steer':
        this.sendSteer();
        break;
      case 'submission.withdraw': {
        const id = action.payload?.submission_id;
        const submission = this.state.submissions.find((row) => row.payload.submission_id === id);
        if (submission && !submission.withdrawal) this.sendWithdraw(submission);
        break;
      }
      case 'document.action': {
        const documentId = action.payload?.document_id;
        const actionId = action.payload?.action_id;
        const document = this.state.documents.find((row) => row.document_id === documentId);
        const option = document?.options.find((row) => row.action_id === actionId);
        if (document && option && this.state.subject_id) {
          this.sendAction(document.document_id, option);
        }
        break;
      }
      case 'timeline.load_older':
        this.loadOlderTimeline();
        break;
      case 'submissions.load_older':
        void this.readModels.loadSubmissionHistory(this.state.submission_history?.next_before);
        break;
      case 'submission.retry': {
        const id = action.payload?.submission_id;
        const submission = this.state.submissions.find((row) => row.payload.submission_id === id);
        // A rejected or unknown-receipt row resends the SAME submission ID:
        // the server replays the original receipt instead of double-input.
        if (submission && (submission.receipt === 'rejected' || submission.receipt === 'unknown')) {
          this.sendSubmission(submission, true);
        }
        break;
      }
    }
  }

  /// Seal one file on the server before any message names it. The composer
  /// shows it as uploading, then ready with its sealed reference, or failed
  /// with the server's reason; nothing is sent until every file is ready.
  private async uploadAttachment(file: File): Promise<void> {
    const local_id = uid();
    const media_type = file.type || 'application/octet-stream';
    this.state.attachments = [...this.state.attachments, {
      local_id, name: file.name || 'file', media_type, bytes: file.size, status: 'uploading',
      preview: media_type.startsWith('image/') ? URL.createObjectURL(file) : undefined,
    }];
    this.emit();
    const settle = (patch: Partial<PendingAttachment>) => {
      const pending = this.state.attachments.find((item) => item.local_id === local_id);
      if (!pending || this.disposed) return;
      const attachments = this.state.attachments.map((item) => item.local_id === local_id ? { ...item, ...patch } : item);
      if (this.saveEditDraft(this.state.draft, attachments)) {
        this.state.attachments = attachments;
      } else {
        // The sealed object exists, but it was never attached to the durable
        // edit. Keep an explicit failure locally rather than a false Ready.
        const error = patch.status === 'ready'
          ? 'Upload completed, but the edit could not be saved. Remove this file and attach it again.'
          : patch.error ?? 'The attachment could not be saved. Remove it and attach it again.';
        this.state.attachments = this.state.attachments.map((item) => item.local_id === local_id
          ? { ...pending, status: 'failed', error } : item);
        this.state.display.notice = error;
      }
      this.emit();
    };
    try {
      const response = await fetch(`/api/attachments?name=${encodeURIComponent(file.name || 'file')}`, {
        method: 'POST', headers: { 'content-type': media_type }, body: file,
      });
      const body = await response.json().catch(() => null) as { accepted?: boolean; attachment?: WebAttachmentRef; error?: string } | null;
      if (response.ok && body?.accepted && body.attachment) settle({ status: 'ready', ref: body.attachment });
      else settle({ status: 'failed', error: body?.error ?? `HTTP ${response.status}` });
    } catch (error) {
      settle({ status: 'failed', error: String((error as Error)?.message ?? error) });
    }
  }

  private async copyText(content: string): Promise<void> {
    let copied = false;
    try {
      if (navigator.clipboard && typeof navigator.clipboard.writeText === 'function') {
        await navigator.clipboard.writeText(content);
        copied = true;
      } else {
        copied = this.legacyCopy(content);
      }
    } catch {
      copied = this.legacyCopy(content);
    }
    this.state.display.notice = copied ? m('copy.visible') : m('copy.unavailable');
    this.emit();
  }

  private legacyCopy(content: string): boolean {
    try {
      const textarea = document.createElement('textarea');
      textarea.value = content;
      textarea.readOnly = true;
      textarea.style.position = 'fixed';
      textarea.style.opacity = '0';
      document.body.append(textarea);
      textarea.select();
      const copied = document.execCommand('copy');
      textarea.remove();
      return copied;
    } catch {
      return false;
    }
  }

  // Steer is admitted exactly like append; without a verified in-request
  // control capability the server's placement is next_boundary (UI02). The
  // client does not promise live injection.
  private sendSteer(): void {
    this.sendWithMode('steer');
  }

  private saveEditDraft(content = this.state.draft, attachments = this.state.attachments): boolean {
    if (!this.editing?.edit) return true;
    const source = this.editing;
    const edit = source.edit!;
    const previous = edit.draft;
    const previousState = edit.state;
    edit.draft = {
      content,
      attachment_refs: attachments.flatMap((item) => item.ref ? [{ ...item.ref }] : []),
    };
    const cleared = !content.trim() && attachments.length === 0;
    if (cleared) edit.state = 'closed';
    if (saveSubmission(source)) {
      if (cleared) {
        this.editing = undefined;
        storageSet(DRAFT_KEY, '');
      }
      return true;
    }
    edit.draft = previous;
    edit.state = previousState;
    this.state.display.notice = m('error.saveOriginal');
    return false;
  }

  private editSubmission(submission: Submission): void {
    if (submission.edit && this.state.submissions.some(
      (row) => row.payload.submission_id === submission.edit?.submission_id)) return;
    if (submission.edit?.state === 'ready') {
      this.restoreEdit(submission);
      this.emit();
      return;
    }
    if (!this.transport.isOpen || !this.state.capabilities.withdraw) return;
    if (!submission.edit) {
      if (submission.withdrawal) return;
      submission.edit = {
        cancel_id: uid(), state: 'pending', submission_id: uid(), message_id: uid(),
        draft: { content: submission.payload.content,
          attachment_refs: submission.payload.attachment_refs.map((ref) => ({ ...ref })) },
      };
      if (!saveSubmission(submission)) {
        delete submission.edit;
        this.state.display.notice = m('error.saveOriginal');
        this.emit();
        return;
      }
      this.localOutbox.add(submission.payload.submission_id);
    }
    if (submission.edit.state !== 'pending') return;
    this.state.display.notice = 'Edit is awaiting a durable withdrawal result; the original message is retained.';
    // Retrying Edit reuses this exact cancel identity, including after reopen.
    this.sendWithdraw(submission, submission.edit.cancel_id);
    this.scheduleReceiptRefresh();
    this.emit();
  }

  private restoreEdit(submission: Submission): void {
    const edit = submission.edit;
    if (!edit || edit.state !== 'ready') return;
    if (!edit.draft.content.trim() && edit.draft.attachment_refs.length === 0) {
      edit.state = 'closed';
      if (!saveSubmission(submission)) {
        edit.state = 'ready';
        this.state.display.notice = m('error.saveOriginal');
      }
      return;
    }
    if (this.state.submissions.some((row) => row.payload.submission_id === edit.submission_id)) {
      this.state.display.notice = 'The replacement is already saved with its attachments. Use Retry on that message; the original edit cannot create another copy.';
      return;
    }
    if (this.editing || this.state.draft.length > 0 || this.state.attachments.length > 0) {
      this.state.display.notice = 'The withdrawn edit is saved with its attachments. Finish or clear the current draft, then choose Edit on the original message.';
      return;
    }
    edit.state = 'editing';
    if (!saveSubmission(submission)) {
      edit.state = 'ready';
      this.state.display.notice = m('error.saveOriginal');
      return;
    }
    this.editing = submission;
    this.state.draft = edit.draft.content;
    this.state.attachments = edit.draft.attachment_refs.map((ref, index) => ({
      local_id: `edit-${edit.cancel_id}-${index}`, name: ref.name, media_type: ref.media_type,
      bytes: ref.bytes, status: 'ready', ref: { ...ref },
    }));
    // The complete edit draft lives atomically beside its original identity,
    // including files. The text-only preference must not strand its files.
    this.state.display.notice = 'Withdrawal confirmed. The saved edit and attachments are in the composer; Send submits it once.';
  }

  private sendWithMode(mode: 'append' | 'steer'): void {
    if (this.editing && !this.transport.isOpen) return;
    const content = this.state.draft.trim();
    const subjectId = this.state.subject_id;
    const attachments = this.state.attachments;
    if (attachments.some((item) => item.status !== 'ready')) return;
    const refs = attachments.map((item) => item.ref).filter((ref): ref is WebAttachmentRef => Boolean(ref));
    if ((!content && refs.length === 0) || !subjectId || this.state.connection !== 'online') return;
    if (!this.saveEditDraft()) {
      this.emit();
      return;
    }
    if (mode === 'steer' && !this.state.capabilities.steer) {
      this.state.display.notice = m('error.steerUnavailable');
      this.emit();
      return;
    }
    const latestStep = [...this.state.timeline].reverse().find((part) => part.step_id);
    const payload: SubmissionPayload = {
      schema_version: 2,
      type: 'submit',
      submission_id: this.editing?.edit?.submission_id ?? uid(),
      message_id: this.editing?.edit?.message_id ?? uid(),
      subject_id: subjectId,
      mode,
      content,
      attachment_refs: refs,
      ...(latestStep ? { observed_step_id: latestStep.step_id } : {}),
    };
    const submission: Submission = {
      payload,
      created_at: new Date().toISOString(),
      receipt: 'sending',
      send_epoch: 0,
    };
    // Save the immutable ID and exact payload BEFORE the transport can send.
    // A page reopen after a lost ACK must recover this ID, not mint another.
    if (!saveSubmission(submission)) {
      this.state.display.notice = m('error.saveSubmission');
      this.emit();
      return;
    }
    this.localOutbox.add(payload.submission_id);
    if (this.editing?.edit) {
      // This exact payload now belongs to its retry row, even if finishing
      // the original recovery record fails. Never keep a mutable composer
      // capable of overwriting this already-persisted replacement identity.
      this.editing = undefined;
      this.state.draft = '';
      storageSet(DRAFT_KEY, '');
    }
    // The files now belong to this saved submission; a retry resends them.
    for (const item of attachments) if (item.preview) URL.revokeObjectURL(item.preview);
    this.state.attachments = [];
    this.state.submissions = [...this.state.submissions, submission];
    this.state.display.reading = 'following_latest';
    this.state.display.new_count = 0;
    this.state.display.scroll_request += 1;
    this.sendSubmission(submission, false);
  }

  private sendSubmission(submission: Submission, retry: boolean): void {
    const socket = this.transport;
    if (!socket.isOpen) return;
    const editSource = this.state.submissions.find(
      (source) => source.edit?.submission_id === submission.payload.submission_id);
    if (editSource?.edit) {
      const previous = editSource.edit.state;
      editSource.edit.state = 'finished';
      // Every send/retry must durably finish the original recovery first.
      // A reopened in-memory phase alone never authorizes this transition.
      if (!saveSubmission(editSource)) {
        editSource.edit.state = previous;
        submission.receipt = 'unknown';
        submission.detail = m('error.saveOriginal');
        saveSubmission(submission);
        this.scheduleReceiptRefresh();
        this.emit();
        return;
      }
    }
    submission.send_epoch += 1;
    submission.receipt = 'sending';
    submission.detail = undefined;
    if (!saveSubmission(submission)) {
      submission.receipt = 'unknown';
      submission.detail = m('error.saveOriginal');
      this.emit();
      return;
    }
    this.localOutbox.add(submission.payload.submission_id);
    this.emit();
    try {
      socket.send(JSON.stringify(submission.payload));
      submission.receipt = 'sent';
      if (!editSource && this.state.draft.trim() === submission.payload.content) {
        this.state.draft = '';
        storageSet(DRAFT_KEY, '');
      }
      this.state.display.notice = undefined;
      this.emit();
    } catch {
      submission.receipt = 'unknown';
      submission.detail = retry ? m('error.retryTransport') : m('error.submissionTransport');
      if (!editSource && !this.state.draft.trim()) {
        this.state.draft = submission.payload.content;
        storageSet(DRAFT_KEY, this.state.draft);
      }
      this.emit();
    }
    saveSubmission(submission);
    this.scheduleReceiptRefresh();
  }

  // Withdrawal is a durable control record, not a delete: the admitted input
  // stays in the ledger and the server reports withdrawal_queued vs
  // withdrawn_before_presentation through the next submission_view.
  private sendWithdraw(submission: Submission, cancelId = uid()): void {
    const socket = this.transport;
    if (!socket.isOpen) return;
    if (!this.state.capabilities.withdraw) {
      this.state.display.notice = m('error.withdrawUnavailable');
      this.emit();
      return;
    }
    try {
      socket.send(
        JSON.stringify({
          schema_version: 2,
          type: 'withdraw',
          submission_id: submission.payload.submission_id,
          subject_id: submission.payload.subject_id,
          cancel_id: cancelId,
        }),
      );
    } catch {
      // onclose schedules the reconnect; the pending record stays durable.
    }
  }

  // An action click admits a durable input; execution authority comes from
  // the subject's disposition of that input, never from the click.
  private sendAction(documentId: string, option: {
    action_id: string;
    nonce: string;
    revision: string;
    payload: Record<string, unknown>;
  }): void {
    const socket = this.transport;
    const subjectId = this.state.subject_id;
    if (!subjectId) {
      this.state.display.notice = m('error.subjectUnbound');
      this.emit();
      return;
    }
    if (!this.state.capabilities.actions) {
      this.state.display.notice = m('error.actionUnavailable');
      this.emit();
      return;
    }
    // The same (document, action, revision) may already be durably admitted
    // and merely awaiting disposition. A second click would admit a second
    // decision, so the pending receipt is shown instead of resending it.
    const open = this.state.action_receipts.find(
      (row) => row.document_id === documentId && row.action_id === option.action_id
        && ['sending', 'accepted', 'selected'].includes(row.stage),
    );
    if (open) {
      this.state.display.notice = open.stage === 'sending'
        ? m('action.awaiting')
        : m('action.alreadyAdmitted');
      this.emit();
      return;
    }
    const action: PendingAction = {
      submission_id: uid(),
      subject_id: subjectId,
      document_id: documentId,
      action_id: option.action_id,
      revision: option.revision,
      nonce: option.nonce,
      payload: option.payload,
      created_at: new Date().toISOString(),
      send_epoch: 0,
    };
    if (!saveAction(action)) {
      this.state.display.notice = m('error.saveAction');
      this.emit();
      return;
    }
    this.pendingActions.set(action.submission_id, action);
    this.inputs.pushActionReceipt({
      submission_id: action.submission_id,
      document_id: documentId,
      action_id: option.action_id,
      revision: option.revision,
      stage: 'sending',
    });
    if (!socket.isOpen) {
      // Not admitted: the transport never took it. Keep the durable ID so a
      // reconnect can resend this exact decision rather than mint a new one.
      this.inputs.setActionReceipt(action.submission_id, {
        stage: 'unavailable',
        detail: m('error.actionOffline'),
      });
      return;
    }
    try {
      socket.send(
        JSON.stringify({
          schema_version: 2,
          type: 'action',
          submission_id: action.submission_id,
          document_id: documentId,
          action_id: option.action_id,
          revision: option.revision,
          nonce: option.nonce,
          subject_id: subjectId,
          payload: option.payload,
        }),
      );
      action.send_epoch += 1;
      saveAction(action);
      this.scheduleReceiptRefresh();
    } catch {
      this.inputs.setActionReceipt(action.submission_id, {
        stage: 'unavailable',
        detail: m('error.actionTransport'),
      });
    }
  }

  private queueHistorySave(): void {
    if (this.historyTimer !== null || !this.historyScope || !this.state.subject_id
      || this.historyScope.split('/')[0] !== this.state.subject_id) return;
    this.historyTimer = window.setTimeout(() => {
      this.historyTimer = null;
      saveTimelineHistory(this.historyScope, this.state);
    }, 300);
  }

  inspectReasoning = (enabled: boolean): void => {
    if (this.disposed || enabled === this.inspectActive) return;
    this.inspectActive = enabled;
    if (this.transport.isOpen) this.sendInspectSubscription();
  };

  private sendInspectSubscription(): void {
    this.transport.send(JSON.stringify({ schema_version: 2, type: 'inspect_subscription', enabled: this.inspectActive }));
  }

  private loadOlderTimeline(): void {
    const window = this.state.timeline_window;
    if (!window?.floor || window.loading) return;
    this.transport.send(JSON.stringify({ schema_version: 2, type: 'timeline_before', before: window.floor }));
    this.state.timeline_window = { floor: window.floor, loading: true };
    this.emit();
  }

  private handleTimelinePage(data: Record<string, unknown>): void {
    const window = this.state.timeline_window;
    // A page that this window did not ask for would leave a gap above it.
    if (!window?.loading || !window.floor || (isObject(data.before) && data.before.step_id !== window.floor.step_id)) return;
    if (typeof data.error === 'string' || !Array.isArray(data.items)) {
      this.state.timeline_window = { floor: window.floor, loading: false, error: String(data.error ?? t('common.unknown')) };
    } else {
      this.timeline.mergeOlder(data.items);
      this.state.timeline_window = { floor: timelinePosition(data.floor), loading: false };
      void this.coverWindowInputs();
    }
    this.emit();
  }

  /** Reads input pages until they reach as far back as the steps do. */
  private async coverWindowInputs(): Promise<void> {
    for (;;) {
      const [history, window] = [this.state.submission_history, this.state.timeline_window];
      const next = history?.next_before;
      if (this.disposed || !window || !next || history.loading || history.error
        || !inTimelineWindow({ seq: next.seq }, window)) return;
      await this.readModels.loadSubmissionHistory(next);
      if (this.state.submission_history?.next_before?.submission_id === next.submission_id) return;
    }
  }

  private forgetReplayPosition(): void {
    this.newestCommitted = undefined;
    this.resumeAfter = undefined;
  }

  private noteReplayPosition(data: Record<string, unknown>): void {
    if (typeof data.step_id !== 'string' || !validRevision(data.commit_seq)) return;
    if (data.step_id !== this.newestCommitted?.step) this.resumeAfter = this.newestCommitted;
    this.newestCommitted = { seq: data.commit_seq, step: data.step_id };
  }

  private resumeQuery(): string {
    if (!this.resumeAfter) return '';
    return `?${new URLSearchParams({
      branch: this.historyScope.split('/')[1], epoch: this.replayEpoch,
      after_seq: String(this.resumeAfter.seq), after_step: this.resumeAfter.step,
    })}`;
  }

  private onOpen(): void {
      // Attest this connection's display facts so the server degrades
      // documents to what THIS surface can actually render.
      try {
        this.transport.send(
          JSON.stringify({
            schema_version: 2,
            type: 'client_hello',
            viewport: [window.innerWidth, window.innerHeight],
            language: navigator.language,
            theme: this.state.display.theme,
            reduced_motion: window.matchMedia?.('(prefers-reduced-motion: reduce)').matches === true,
          }),
        );
      } catch {
        // A failed attestation only means baseline capabilities; the socket
        // itself is still usable for committed replay and input receipts.
      }
      if (this.inspectActive) this.sendInspectSubscription();
      this.refreshSubmissions();
      if (!this.state.subject_id && !this.historyScope) void this.readModels.loadSelf();
  }

  private onClose(): void {
      this.state.append_available = false;
      this.state.durable_receipts = false;
      if (this.state.timeline_window?.loading) this.state.timeline_window = { ...this.state.timeline_window, loading: false };
      for (const key of Object.keys(this.state.capabilities) as (keyof ServerCapabilities)[]) this.state.capabilities[key] = false;
      if (this.receiptTimer !== null) window.clearTimeout(this.receiptTimer);
      this.receiptTimer = null;
      for (const submission of this.state.submissions) {
        if (submission.receipt === 'sending' || submission.receipt === 'sent') {
          submission.receipt = 'unknown';
          submission.detail = m('error.submissionDisconnected');
          saveSubmission(submission);
        }
      }
      // The action's admission result is unknown too, but its ID and payload
      // stay durable so the reconnect query settles the same decision.
      for (const row of this.state.action_receipts) {
        if (row.stage !== 'sending') continue;
        row.stage = 'unavailable';
        row.detail = m('error.actionDisconnected');
      }
  }

  private onMessage(event: MessageEvent): void {
    if (this.disposed || typeof event.data !== 'string') return;
    let data: unknown;
    try {
      data = JSON.parse(event.data);
    } catch {
      return;
    }
    if (!isObject(data)) return;
    try {
      if (data.type === 'hello') {
        if (typeof data.server_version === 'string') this.state.server_version = data.server_version;
        const capabilities = isObject(data.capabilities) ? data.capabilities : {};
        const caps: ServerCapabilities = {
          append: capabilities.append === true,
          steer: capabilities.steer === true,
          withdraw: capabilities.withdraw === true,
          actions: capabilities.actions === true,
          documents: capabilities.documents === true,
          attachments: capabilities.attachments === true,
          durable_input_receipts: capabilities.durable_input_receipts === true,
          committed_replay: capabilities.committed_replay === true,
          streaming: capabilities.streaming === true,
        };
        if (data.subject_id === null || typeof data.subject_id === 'string' && data.subject_id.length > 0) {
          this.state.subject_id = data.subject_id;
        }
        const replayEpoch = typeof data.replay_epoch === 'string' ? data.replay_epoch : '';
        if (replayEpoch !== this.replayEpoch) this.forgetReplayPosition();
        this.replayEpoch = replayEpoch;
        if (Object.hasOwn(data, 'branch_id')) {
          const scope = typeof data.subject_id === 'string' && typeof data.branch_id === 'string'
            ? `${data.subject_id}/${data.branch_id}` : '';
          if (scope !== this.historyScope) {
            this.forgetReplayPosition();
            this.timeline.dispose();
            this.state.timeline = [];
            this.state.steps_inspect = {};
            this.state.timeline_window = undefined;
            this.state.documents = [];
            this.state.document_errors = [];
            this.state.submission_history = undefined;
            this.state.submissions = this.state.submissions.filter(row => this.localOutbox.has(row.payload.submission_id)
              && row.payload.subject_id === data.subject_id);
            this.historyScope = scope;
          }
          if (typeof data.active_step_id === 'string') {
            this.state.timeline = this.state.timeline.filter(part => part.committed || part.step_id === data.active_step_id);
          }
        }
        if (isObject(data.timeline) && (data.timeline.resumed !== true || !this.state.timeline_window)) {
          this.state.timeline_window = { floor: timelinePosition(data.timeline.floor), loading: false };
        }
        this.state.capabilities = caps;
        if (isObject(data.surface)) this.state.surface = data.surface;
        this.state.append_available = capabilities.append === true;
        this.state.durable_receipts = capabilities.durable_input_receipts === true;
        this.state.committed_replay = capabilities.committed_replay === true;
        // A new connection replays durable history again: history-wide
        // counts are Unknown until its replay_caught_up marker arrives. A
        // server without durable replay never sends that marker, so its
        // history is complete the moment hello lands.
        this.state.committed_replay_caught_up = !this.state.committed_replay;
        // Streaming is real only when the server advertises a durable sink;
        // the client never fabricates a typewriter from this flag alone.
        this.state.streaming = caps.streaming;
        this.state.conversations_revision += 1;
        this.refreshSubmissions();
        void this.readModels.loadSubmissionHistory().then(() => this.coverWindowInputs());
        this.scheduleReceiptRefresh();
        this.emit();
        return;
      }
      if (data.type === 'capabilities') {
        // Renegotiated surface facts (client_hello answer or server change).
        if (isObject(data.surface)) {
          this.state.surface = data.surface;
          const surface = data.surface as { streaming?: unknown };
          if (typeof surface.streaming === 'boolean') this.state.streaming = surface.streaming;
        }
        this.emit();
        return;
      }
      if (data.type === 'document') {
        this.timeline.handleDocument(data);
        return;
      }
      if (data.type === 'document_error') {
        const reason = this.timeline.noteDocumentError(data);
        if (reason !== undefined) {
          this.state.display.notice = m('error.document', { detail: reason });
          this.emit();
        }
        return;
      }
      if (data.type === 'identity') {
        if (validRevision(data.revision)) {
          const shown = this.state.identity?.revision ?? null;
          this.state.wanted_identity_revision = Math.max(
            this.state.wanted_identity_revision ?? 0,
            data.revision,
          );
          if (shown === null || shown < this.state.wanted_identity_revision) void this.readModels.loadSelf();
          else this.emit();
        }
        return;
      }
      if (data.type === 'receipt') {
        this.inputs.handleReceipt(data);
        return;
      }
      if (data.type === 'submission_view') {
        this.inputs.handleSubmissionView(data);
        return;
      }
      if (data.type === 'timeline_part') {
        this.timeline.handleTimelinePart(data);
        this.noteReplayPosition(data);
        return;
      }
      if (data.type === 'timeline_page') {
        this.handleTimelinePage(data);
        return;
      }
      if (data.type === 'replay_caught_up') {
        // Durable replay drained for this connection; counts that sum the
        // whole history may finally be shown.
        this.state.committed_replay_caught_up = true;
        this.emit();
        return;
      }
      if (data.type === 'inspect_reasoning') {
        if (this.inspectActive) this.timeline.handleReasoning(data);
        return;
      }
      if (data.type === 'inspect_tool_call') {
        if (this.inspectActive) this.timeline.handleToolCall(data);
        return;
      }
      if (data.type === 'stream_part') {
        this.timeline.handleStreamPart(data);
        return;
      }
      if (data.type === 'stream_retired') {
        this.timeline.handleStreamRetired(data);
        return;
      }
      if (data.type === 'conversations_changed') {
        this.state.conversations_revision += 1;
        this.emit();
        return;
      }
      if (data.type === 'tasks_changed') {
        this.state.conversations_revision += 1;
        this.emit();
        void this.readModels.loadTasks();
        void this.readModels.loadSelf();
        this.readModels.noteWorksRevision(data.works_revision);
      }
    } catch {
      // One malformed DTO or projection is contained; transport stays alive.
      this.state.display.notice = m('error.messageRender');
      this.emit();
    }
  }

  // Poll only while unresolved receipts exist and the real socket advertises
  // durable queries. Timeline traffic is not evidence of this input's S0/S1.
  private needsReceiptRefresh(submission: Submission): boolean {
    if (submission.payload.subject_id !== this.state.subject_id || submission.edit?.state === 'retired') return false;
    if (submission.edit?.state === 'pending') return true;
    // Withdrawal is its own durable outcome. The original can remain accepted
    // forever; it must never be painted as committed to stop local polling.
    if (submission.withdrawal?.result === 'withdrawn_before_presentation') return false;
    return ['sending', 'sent', 'unknown', 'accepted', 'selected'].includes(submission.receipt);
  }

  private scheduleReceiptRefresh(): void {
    if (this.receiptTimer !== null || this.disposed || this.state.connection !== 'online'
      || !this.state.durable_receipts || !this.state.subject_id
      || !this.state.submissions.some((submission) => this.needsReceiptRefresh(submission))
      && this.pendingActions.size === 0) return;
    this.receiptTimer = window.setTimeout(() => {
      this.receiptTimer = null;
      this.refreshSubmissions();
      this.scheduleReceiptRefresh();
    }, RECEIPT_REFRESH_MS);
  }

  /// Query the original durable key after reconnect and during live progress.
  private refreshSubmissions(): void {
    const socket = this.transport;
    if (!socket.isOpen || !this.state.durable_receipts) return;
    const subjectId = this.state.subject_id;
    if (!subjectId) return;
    for (const submission of this.state.submissions) {
      if (!this.needsReceiptRefresh(submission)) {
        continue;
      }
      try {
        socket.send(
          JSON.stringify({
            schema_version: 2,
            type: 'query_submission',
            submission_id: submission.payload.submission_id,
            subject_id: submission.payload.subject_id,
            send_epoch: submission.send_epoch,
          }),
        );
      } catch {
        // A dead socket triggers onclose and schedules reconnect on its own.
      }
    }
    // Actions share the same ledger and the same query message; the original
    // decision key is what the Store matches, so no second admission happens.
    for (const action of this.pendingActions.values()) {
      if (action.subject_id !== subjectId) continue;
      try {
        socket.send(
          JSON.stringify({
            schema_version: 2,
            type: 'query_submission',
            submission_id: action.submission_id,
            subject_id: action.subject_id,
            send_epoch: action.send_epoch,
          }),
        );
      } catch {
        // onclose schedules the reconnect; the record stays durable.
      }
    }
  }

  /// Submit one panel edit through the same durable change contract the
  /// subject's `config.manage` tool uses. The saved revision, the apply
  /// receipt and each consumer's adoption stay separate facts: a rejected or
  /// unadopted change is reported as such, never as success.
  private async applyConfigEntry(namespace: unknown, logicalKey: unknown): Promise<void> {
    if (typeof namespace !== 'string' || typeof logicalKey !== 'string') return;
    const key = `${namespace}/${logicalKey}`;
    const entry = this.state.config_entries?.find(
      (row) => row.namespace === namespace && row.logical_key === logicalKey,
    );
    const baseline = entry?.desired_value !== undefined && entry?.desired_value !== null
      ? entry.desired_value
      : entry?.effective_value !== undefined
        ? entry.effective_value
        : entry?.current_value !== undefined
          ? entry.current_value
          : entry?.schema?.default_value !== undefined
            ? entry.schema.default_value
            : entry?.desired_value;
    const text = this.state.config_drafts?.[key]
      ?? (baseline === undefined ? '' : JSON.stringify(baseline));
    let desired: unknown;
    try {
      desired = JSON.parse(text);
    } catch {
      this.state.display.notice = m('error.configJson', { key });
      this.emit();
      return;
    }
    const originKey = `${key}:${semanticHash(JSON.stringify(desired))}`;
    if (!this.configOrigins.has(originKey)) {
      this.configOrigins.set(originKey, `panel-${originKey}-${Date.now().toString(36)}`);
    }
    try {
      const data = await this.api.post('/api/config/apply', {
        namespace,
        logical_key: logicalKey,
        desired,
        origin_identity: this.configOrigins.get(originKey),
        expected_base_revision: entry?.entry?.desired_revision ?? 0,
      });
      if (!isObject(data) || data.accepted !== true) {
        const code = isObject(data) && typeof data.code === 'string' ? data.code : t('config.rejected');
        this.state.display.notice = m('config.outcome', { key, outcome: code });
      } else {
        const change = isObject(data.change) ? data.change : undefined;
        const state = change && typeof change.state === 'string' ? change.state : 'unknown';
        const receipt = change && isObject(change.receipt) && typeof change.receipt.outcome === 'string'
          ? change.receipt.outcome
          : undefined;
        this.state.display.notice = m('config.applied', { key, submission: t(data.replayed === true ? 'config.replayed' : 'timeline.committed'), state, receipt: receipt ? ` · ${receipt}` : '' });
        // The saved revision now exists; the next edit is a new intent.
        this.configOrigins.delete(originKey);
        const drafts = { ...(this.state.config_drafts ?? {}) };
        delete drafts[key];
        this.state.config_drafts = drafts;
      }
    } catch (error) {
      if (this.disposed || (error instanceof DOMException && error.name === 'AbortError')) return;
      this.state.display.notice = m('error.configUnconfirmed', { key, detail: error instanceof Error ? error.message : String(error) });
    }
    if (!this.disposed) this.emit();
    await this.readModels.loadConfigEntries();
  }

  /// One action on the opened work.
  ///
  /// The action names the revision the reader saw and a request id that is
  /// stable for that (work, action, revision): a repeated submit is the same
  /// request, and the server's revision binding is what keeps it from
  /// producing a second effect.
  private async actOnWork(op: string, artifactId: unknown): Promise<void> {
    if (typeof artifactId !== 'string' || artifactId === '') return;
    const work = this.state.work;
    if (!work || work.artifact_id !== artifactId) {
      this.state.display.notice = m('work.openFirst');
      this.emit();
      return;
    }
    const revision = work.revision ?? 0;
    const key = `${artifactId}:${op}:${revision}`;
    if (!this.workRequests.has(key)) {
      this.workRequests.set(key, `work-${key}-${Date.now().toString(36)}`);
    }
    const requestId = this.workRequests.get(key) as string;
    try {
      if (op === 'publish') {
        const candidate = work.candidates?.at(-1);
        if (!candidate) {
          this.state.display.notice = m('work.noCandidate');
          this.emit();
          return;
        }
        await this.api.post(`/playground/${artifactId}/publish`, {
          manifest_digest: candidate.digest,
          revision,
          request_id: requestId,
        });
      } else if (op === 'rollback') {
        const source = work.revisions?.filter((entry) => entry !== revision).at(-1);
        if (source === undefined) {
          this.state.display.notice = m('work.noOlderRevision');
          this.emit();
          return;
        }
        await this.api.post(`/playground/${artifactId}/rollback`, {
          revision: source,
          request_id: requestId,
        });
      } else {
        await this.api.post(`/playground/${artifactId}/stage`, { revision, request_id: requestId });
      }
      this.state.display.notice = m('work.actionRecorded');
      await this.readModels.openWork(artifactId);
      void this.readModels.loadPlayground();
    } catch (error) {
      if (this.disposed || (error instanceof DOMException && error.name === 'AbortError')) return;
      this.state.display.notice = m('error.workAction', { detail: error instanceof Error ? error.message : String(error) });
      this.emit();
    }
  }

  /// Claim this installation.
  ///
  /// The capability is what the installation issued; the server answers with
  /// the outcome it really reached.
  private async claimOwnership(): Promise<void> {
    const capability = this.state.claim_draft?.trim() ?? '';
    if (capability === '') {
      this.state.display.notice = m('owner.empty');
      this.emit();
      return;
    }
    try {
      const data = await this.api.post('/api/owner/claim', { capability });
      const outcome = isObject(data) && typeof data.outcome === 'string' ? data.outcome : t('common.unknown');
      this.state.display.notice = outcome === 'granted' ? m('owner.granted') : m('owner.outcome', { outcome });
      this.state.claim_draft = '';
      await this.readModels.loadOwnerState();
      this.emit();
    } catch (error) {
      if (this.disposed || (error instanceof DOMException && error.name === 'AbortError')) return;
      this.state.display.notice = m('owner.error', { detail: error instanceof Error ? error.message : String(error) });
      this.emit();
    }
  }

  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    if (this.historyTimer !== null) {
      clearTimeout(this.historyTimer);
      this.historyTimer = null;
      saveTimelineHistory(this.historyScope, this.state);
    }
    this.place.flush();
    if (this.paintTimer !== null) clearTimeout(this.paintTimer);
    this.paintTimer = null;
    this.transport.dispose();
    this.readModels.dispose();
    this.timeline.dispose();
    // The timer belongs to the browser's window; a controller disposed after
    // its environment is gone must still be able to stop its own timer.
    if (this.receiptTimer !== null) {
      const clear = typeof window !== 'undefined' ? window.clearTimeout.bind(window) : clearTimeout;
      clear(this.receiptTimer);
    }
    this.receiptTimer = null;
    this.api.dispose();
    this.listeners.clear();
  }
}
