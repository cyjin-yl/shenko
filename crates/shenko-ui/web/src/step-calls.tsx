import { text as t } from './messages';
import * as React from 'react';
import type { StepInspectDto, TaskSummary, TimelinePart } from './projection';
import { callHint, callText, childParticipant, isDelegation, readable, taskStateLabel, trajectoryMessages, type DemoThreadData, type Participant, type ThreadWork, type TrajectoryResponse } from './threads';
import { Icon } from './icons';
import { WorkRow } from './work-row';

/// What Inspect needs beyond the projection: the task list (to find what a
/// call became) and a way to open a thread in 对话.
export const InspectContext = React.createContext<{
  tasks: TaskSummary[];
  openThread: (id: string) => void;
  subject: Participant;
  demo?: DemoThreadData;
}>({ tasks: [], openThread: () => undefined, subject: { id: 'subject', name: t('subject.name'), role: 'subject' } });

interface StepCall { key: string; name: string; arguments: string; writing: boolean; refused?: string; task?: TaskSummary }

/// Every call of one round in the order it was made: while the model writes
/// it, then as the step recorded it, with what became of it. A task the round
/// started without a recorded call (an older step) follows them.
function stepCalls(part: TimelinePart, step: StepInspectDto | undefined, tasks: TaskSummary[]): StepCall[] {
  const recorded = part.committed && step?.controls !== undefined;
  const calls: StepCall[] = recorded
    ? step.controls!.filter((control) => control.tool_call).map((control) => ({
      key: control.tool_call!.id || control.action_id, name: control.tool_call!.name, arguments: control.tool_call!.arguments, writing: false,
      refused: control.action?.kind === 'tool_error' ? String(control.action.reason ?? '') : undefined,
      task: tasks.find((task) => task.task_id === control.action_id),
    }))
    : (part.tool_calls ?? []).map((call) => ({ key: call.id || String(call.index), name: call.name, arguments: call.arguments, writing: !part.committed && !call.written }));
  if (!part.committed) return calls;
  const placed = new Set(calls.map((call) => call.task?.task_id));
  for (const task of tasks) {
    if (!isDelegation(task) || task.created_by_step_id !== part.step_id || placed.has(task.task_id)) continue;
    calls.push({ key: String(task.task_id), name: t('delegation.label'), arguments: task.goal ?? '', writing: false, task });
  }
  return calls;
}

export function StepCalls({ part, step }: { part: TimelinePart; step?: StepInspectDto }) {
  const { tasks } = React.useContext(InspectContext);
  const calls = stepCalls(part, step, tasks);
  if (calls.length === 0) return null;
  return <div className="step-calls" role="group" aria-label={t('inspect.toolCalls')}>
    {calls.map((call) => <CallRow key={call.key} call={call} committed={part.committed} />)}
  </div>;
}

function CallRow({ call, committed }: { call: StepCall; committed: boolean }) {
  const { task } = call;
  const [opened, setOpened] = React.useState(false);
  const outcome = task ? String(task.outcome ?? task.state) : undefined;
  // A child's exchange opens with its brief, so its arguments are not repeated.
  const blocks: ThreadWork['blocks'] = call.arguments && !(task && isDelegation(task)) ? [{ label: t('delegation.arguments'), text: callText(call.arguments) }] : [];
  if (call.refused !== undefined) blocks.push({ label: t('delegation.result'), text: call.refused });
  const work: ThreadWork = {
    kind: 'tool', title: task && isDelegation(task) ? childParticipant(String(task.task_id), task.name).name : call.name,
    hint: callHint(call.arguments), blocks,
    state: call.writing ? t('inspect.callWriting') : call.refused !== undefined ? t('delegation.notExecuted')
      : outcome ? taskStateLabel(outcome) : committed ? undefined : t('inspect.callWritten'),
    failed: call.refused !== undefined || outcome === 'failed',
  };
  return <WorkRow rowKey={call.key} work={work} live={call.writing} onOpen={() => setOpened(true)}>
    {opened && task && <TaskExchange task={task} />}
  </WorkRow>;
}

/// What a call became: a child's whole exchange, or the result of a tool.
function TaskExchange({ task }: { task: TaskSummary }) {
  const { subject, demo, openThread } = React.useContext(InspectContext);
  const id = String(task.task_id);
  const [loaded, setLoaded] = React.useState<TrajectoryResponse>();
  const [error, setError] = React.useState<string>();
  React.useEffect(() => {
    if (demo) return;
    const abort = new AbortController();
    fetch(`/api/tasks/${encodeURIComponent(id)}/trajectory`, { cache: 'no-store', signal: abort.signal })
      .then((response) => { if (!response.ok) throw new Error(String(response.status)); return response.json(); })
      .then((data: TrajectoryResponse) => { setLoaded(data); setError(undefined); })
      .catch((reason) => { if (!abort.signal.aborted) setError(String(reason?.message ?? reason)); });
    return () => abort.abort();
  }, [id, String(task.state), demo]);
  const trajectory = demo && isDelegation(task) ? demo.trajectory(id) : loaded;
  if (error && !trajectory) return <p className="muted is-error">{t('delegation.readError', { detail: error })}</p>;
  if (!trajectory) return task.result_preview ? <Result text={task.result_preview} /> : <p className="muted">{t('delegation.loading')}</p>;
  if (!isDelegation(task)) {
    const records = trajectory.operations.filter((operation) => operation.record);
    if (records.length === 0) return <Result text={task.result_preview ?? task.outcome_reason ?? t('delegation.noResult')} />;
    return <>{records.map((operation) => <Result key={operation.operation_id} text={callText(operation.record)} />)}</>;
  }
  return <>
    <ol className="trace">{trajectoryMessages(trajectory, subject).map((item) => (
      <li key={item.key} className={`trace-item role-${item.from.role} kind-${item.kind}`}>
        {item.work ? <WorkRow rowKey={item.key} work={item.work} /> : <>
          {item.kind !== 'system' && <span className="trace-who">{[item.from.name, item.tag, item.meta].filter(Boolean).join(' · ')}</span>}
          <span className="trace-text">{item.text || t('common.noText')}</span>
        </>}
      </li>
    ))}</ol>
    <button type="button" className="text-action" onClick={() => openThread(`delegation:${id}`)}><Icon name="chat" size={14} />{t('delegation.openChat')}</button>
  </>;
}

function Result({ text }: { text: string }) {
  return <div>
    <div className="work-row-label">{t('delegation.result')}</div>
    <pre className="work-row-text">{readable(text)}</pre>
  </div>;
}
