import { text as t } from './messages';
import * as React from 'react';
import { singleFlight } from './single-flight';
import type { ConversationRow } from './threads';

const UNSETTLED_PUBLICATION_STATES = new Set(['ready', 'claimed', 'acknowledged']);

const readConversations = singleFlight(async () => {
  const response = await fetch('/api/conversations', { cache: 'no-cache' });
  if (!response.ok) throw new Error(t('conversation.httpError', { status: response.status }));
  return response.json();
});

/// Channel conversations, re-read on committed steps, WS task/publication
/// notifications, new channel arrivals and each successful WS reconnection.
export function useConversations(
  live: boolean,
  step: number | null,
  refreshKey = 0,
): { rows: ConversationRow[]; error?: string } {
  const [rows, setRows] = React.useState<ConversationRow[]>([]);
  const [error, setError] = React.useState<string>();
  React.useEffect(() => {
    if (!live) return;
    let current = true;
    let pollTimer: number | undefined;
    const load = () => {
      readConversations()
        .then((data) => {
          if (!current) return;
          if (!data || data.available !== true || !Array.isArray(data.messages)) {
            throw new Error(typeof data?.note === 'string' ? data.note : t('conversation.unavailable'));
          }
          const messages = data.messages as ConversationRow[];
          setRows(messages);
          setError(undefined);
          const hasUnsettled = messages.some(
            (row) => row.direction === 'outbound' && typeof row.state === 'string' && UNSETTLED_PUBLICATION_STATES.has(row.state),
          );
          if (hasUnsettled) {
            pollTimer = window.setTimeout(() => { if (current) load(); }, 2500);
          }
        })
        .catch((failure) => {
          if (!current) return;
          setError(failure instanceof Error ? failure.message : t('conversation.unavailable'));
          // A failed read does not create its own endless retry loop. The next
          // committed step, channel notification or WS reconnect demands a new read.
        });
    };
    load();
    return () => {
      current = false;
      if (pollTimer !== undefined) window.clearTimeout(pollTimer);
    };
  }, [live, step, refreshKey]);
  return { rows, error };
}
