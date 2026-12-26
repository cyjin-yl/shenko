import { text as t, resolveMessage } from './messages';
import type { Submission, UiNode } from './projection';

/** What the owner sees about one sent message: a word, and the fact behind it. */
export interface SubmissionStatus { label: string; detail: string; tone: 'pending' | 'delivered' | 'read' | 'error' }

export function submissionStatus(submission: Submission, online: boolean): SubmissionStatus {
  const { receipt, withdrawal } = submission;
  if (withdrawal) {
    return withdrawal.result === 'withdrawal_queued'
      ? { label: t('receipt.withdrawnLate'), detail: t('receipt.withdrawnLateDetail'), tone: 'read' }
      : { label: t('receipt.withdrawn'), detail: t('receipt.withdrawnDetail'), tone: 'pending' };
  }
  switch (receipt) {
    case 'sending': return online
      ? { label: t('receipt.sending'), detail: t('receipt.sendingDetail'), tone: 'pending' }
      : { label: t('receipt.waiting'), detail: t('receipt.waitingDetail'), tone: 'pending' };
    // A request the subject is in the middle of cannot take the message in;
    // the next one will.
    case 'accepted': return { label: t('receipt.accepted'), tone: 'delivered',
      detail: t(submission.placement?.target_request_id ? 'receipt.acceptedBusy' : 'receipt.acceptedDetail') };
    case 'selected': return { label: t('receipt.read'), detail: t('receipt.selectedDetail'), tone: 'read' };
    case 'committed': return { label: t('receipt.read'), detail: t('receipt.committedDetail'), tone: 'read' };
    case 'failed': return { label: t('receipt.failed'), detail: resolveMessage(submission.detail) ?? '', tone: 'error' };
  }
}

const offers = [['retry_action', 'common.retry'], ['edit_action', 'common.edit'],
  ['withdraw_action', 'common.withdraw'], ['discard_action', 'common.delete']] as const;
type SubmissionAction = Readonly<{ id: string; label: string }>;
const noActions: readonly SubmissionAction[] = [];

/** Snapshot the available actions in display order while projecting the submission. */
export function submissionActions(node: UiNode): readonly SubmissionAction[] {
  let actions: SubmissionAction[] | undefined;
  for (const [prop, label] of offers) {
    const id = node.props[prop];
    if (typeof id === 'string') (actions ??= []).push({ id, label: t(label) });
  }
  return actions ?? noActions;
}
