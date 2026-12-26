import * as React from 'react';
import { createRoot } from 'react-dom/client';
import { ScrollBox, MessageRoot, ReadingViewport, type ReadingViewportHandle } from '../src/ui-kit';
import { TimelineSurface } from '../src/timeline-surface';
import { readDisplayState, saveReadingAnchor } from '../src/reading-state';
import { applyDisplayIntent, ReadingPlace } from '../src/ui-preferences';
import type { ReadingAnchor, TimelinePart, UiNode, UiProjection, UiState } from '../src/projection';
import '../../src/static/proto-ui-style.css';
import '../src/app.css';

declare global {
  interface Window {
    renderTimeline: (entries: UiNode[]) => void;
    savePlace: (anchor: ReadingAnchor) => void;
    readPlace: () => ReadingAnchor | null | undefined;
    readingRef: ReadingViewportHandle | null;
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

function timelineNode(entries: UiNode[], reading: string): UiNode {
  return {
    node_id: 'timeline-fixture',
    kind: 'timeline',
    props: { entries, reading, new_count: 0 },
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

function Fixture({ entries }: { entries: UiNode[] }) {
  const [reading, setReading] = React.useState(state.display.reading);
  const node = timelineNode(entries, reading);
  node.props.anchor = state.display.anchor;
  return <>
    <button id="focus-anchor" type="button">Focus anchor</button>
    <TimelineSurface
      node={node}
      projection={projection(node)}
      emit={(_, action, payload) => {
        if (action === 'timeline.reading' || action === 'timeline.latest') {
          applyDisplayIntent(state, action, payload ?? {}, () => setReading(state.display.reading), place);
        }
      }}
      onOpenWork={() => {}}
    />
    <div style={{ width: 320, height: 160 }}>
      <ScrollBox orientation="both"><div style={{ width: 960, height: 480 }} /></ScrollBox>
    </div>
    <div style={{ position: 'fixed', left: -500, width: 200, height: 100 }}>
      <MessageRoot><ReadingViewport ref={value => { window.readingRef = value; }}>
        <div style={{ height: 800 }} />
      </ReadingViewport></MessageRoot>
    </div>
  </>;
}

function render(entries: UiNode[]) {
  root.render(<Fixture entries={entries} />);
}

const saved = readDisplayState(localStorage);
const state = { display: { reading: saved.reading, anchor: saved.anchor ?? undefined, new_count: 0, scroll_request: 0 } } as UiState;
const place = new ReadingPlace(() => {}, () => {});
window.savePlace = anchor => { place.settle(); saveReadingAnchor(localStorage, anchor); };
window.readPlace = () => readDisplayState(localStorage).anchor;
window.renderTimeline = render;
render([]);
