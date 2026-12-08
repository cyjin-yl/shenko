import * as React from 'react';
import { createRoot } from 'react-dom/client';
import { TimelineSurface } from '../src/timeline-surface';
import type { TimelinePart, UiNode, UiProjection } from '../src/projection';
import '../src/app.css';

declare global {
  interface Window {
    renderTimeline: (entries: UiNode[]) => void;
  }
}

const root = createRoot(document.getElementById('root')!);

function subjectPart(
  nodeId: string,
  step: number,
  content: string,
  committed: boolean,
  streaming = false,
): UiNode {
  const part: TimelinePart = {
    role: 'subject',
    content,
    message_id: `message-${nodeId}`,
    part_id: 'text/0',
    part_revision: '1',
    next_chunk_seq: 0,
    committed,
    step,
    step_id: `step-${nodeId}`,
    commit_ref: committed ? `commit-${nodeId}` : '',
    observed_at: '2026-12-08T00:00:00Z',
    gap: false,
    ...(streaming ? { stream_id: `stream-${nodeId}` } : {}),
  };
  return {
    node_id: nodeId,
    kind: 'subject_part',
    props: { part },
    a11y: {},
    layout: {},
    action_refs: ['copy'],
    children: [],
  };
}

function timelineNode(entries: UiNode[]): UiNode {
  return {
    node_id: 'timeline-fixture',
    kind: 'timeline',
    props: { entries, reading: 'following_latest', new_count: 0 },
    a11y: {},
    layout: {},
    action_refs: [],
    children: [],
  };
}

function projection(node: UiNode): UiProjection {
  return {
    locale: 'en',
    schema_version: 'shenko.ui-projection/v2',
    surface_id: 'timeline-announcement-fixture',
    revision: 0,
    source: 'demo',
    subject_id: null,
    connection: 'online',
    nodes: [node],
    capabilities: {
      append: false,
      steer: false,
      withdraw: false,
      actions: false,
      documents: false,
      streaming: true,
      attachments: false,
      durable_input_receipts: false,
      committed_replay: true,
    },
    actions: {},
    assets: {},
  };
}

function render(entries: UiNode[]) {
  const node = timelineNode(entries);
  root.render(
    <>
      <button id="focus-anchor" type="button">Focus anchor</button>
      <TimelineSurface
        node={node}
        projection={projection(node)}
        emit={() => {}}
        onOpenWork={() => {}}
      />
    </>,
  );
}

window.renderTimeline = render;
render([]);
