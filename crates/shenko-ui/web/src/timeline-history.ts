import { inTimelineWindow, type Submission, type TimelinePart, type UiState } from './projection';
import { isObject, validRevision } from './live-validation';

// Only this tab can read its snapshot. The served shell supplies the real subject and branch.
// A snapshot has no transport, credentials, write capability, or pending actions.
const key = 'shenko.timeline.history.v1';
const maxChars = 1_000_000;

type History = { scope: string; parts: TimelinePart[]; inputs: Submission[] };

export function readTimelineHistory(scope: string | undefined): History | undefined {
  if (!scope) return;
  try {
    const saved: unknown = JSON.parse(sessionStorage.getItem(key) ?? 'null');
    if (!isObject(saved) || saved.scope !== scope || !Array.isArray(saved.parts) || !Array.isArray(saved.inputs)) return;
    const parts = saved.parts.filter((part): part is TimelinePart => isObject(part) && part.role === 'subject'
      && part.committed === true && part.terminal === true && typeof part.content === 'string'
      && typeof part.step_id === 'string' && typeof part.message_id === 'string' && typeof part.part_id === 'string'
      && typeof part.commit_ref === 'string' && typeof part.part_revision === 'string'
      && validRevision(part.step) && validRevision(part.next_chunk_seq));
    const inputs = saved.inputs.filter((row): row is Submission => isObject(row) && isObject(row.payload)
      && row.payload.subject_id === scope.split('/')[0] && typeof row.payload.submission_id === 'string'
      && typeof row.payload.content === 'string' && Array.isArray(row.payload.attachment_refs)
      && typeof row.created_at === 'string' && typeof row.event_id === 'string' && typeof row.accepted_commit === 'string'
      && ['accepted', 'selected', 'committed'].includes(String(row.receipt)));
    return { scope, parts, inputs };
  } catch { return; }
}

export function saveTimelineHistory(scope: string, state: UiState): void {
  try {
    const subject = scope.split('/')[0];
    // The next page shows this before the server answers, so it holds one unbroken run.
    const parts = state.timeline.filter(p => p.committed && p.terminal && inTimelineWindow({ seq: p.commit_seq, step: p.step }, state.timeline_window))
      .sort((a, b) => (a.commit_seq ?? 0) - (b.commit_seq ?? 0) || a.step - b.step).slice(-100).map(p => ({
      role: p.role, web_content: p.web_content, committed: true, terminal: true, gap: false, step: p.step, step_id: p.step_id,
      message_id: p.message_id, part_id: p.part_id, part_revision: p.part_revision, commit_ref: p.commit_ref,
      commit_seq: p.commit_seq, recorded_at: p.recorded_at ?? state.steps_inspect[p.step_id]?.committed_at ?? undefined,
      content: p.content, next_chunk_seq: p.next_chunk_seq, observed_at: '',
    }));
    const inputs = state.submissions.filter(row => row.payload.subject_id === subject && row.accepted_commit && row.event_id
      && ['accepted', 'selected', 'committed'].includes(row.receipt)).sort((a, b) => (a.accepted_seq ?? 0) - (b.accepted_seq ?? 0))
      .slice(-100).map(({ edit: _edit, ...row }) => row);
    // Each row is encoded once. A row costs its text and the comma after it;
    // the last row of a list has no comma.
    const partRows = parts.map(row => JSON.stringify(row));
    const inputRows = inputs.map(row => JSON.stringify(row));
    const size = (rows: string[]) => rows.reduce((total, row) => total + row.length + 1, 0);
    let total = JSON.stringify({scope, parts: [], inputs: []}).length + size(partRows) + size(inputRows);
    let part = 0;
    let input = 0;
    const length = () => total - (part < parts.length ? 1 : 0) - (input < inputs.length ? 1 : 0);
    while (length() > maxChars && (part < parts.length || input < inputs.length)) {
      if (input === inputs.length || part < parts.length
        && (parts[part].commit_seq ?? 0) <= (inputs[input].accepted_seq ?? 0)) total -= partRows[part++].length + 1;
      else total -= inputRows[input++].length + 1;
    }
    sessionStorage.setItem(key, `{"scope":${JSON.stringify(scope)},"parts":[${partRows.slice(part).join(',')}],"inputs":[${inputRows.slice(input).join(',')}]}`);
  } catch { /* The Store remains available on reconnect when browser storage is full or disabled. */ }
}
