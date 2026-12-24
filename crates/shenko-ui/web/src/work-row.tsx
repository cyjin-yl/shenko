import * as React from 'react';
import type { ThreadWork } from './threads';
import { Icon } from './icons';
import { CollapsibleRoot, CollapsibleTrigger, CollapsibleContent } from './ui-kit';

/// A thought, a call or a note, wherever it is read. It stays one line until
/// it is opened, and only then puts its text on the page. `live` keeps it open
/// while the text is still being written, until the reader decides otherwise.
export const WorkRow = React.memo(function WorkRow({ work, rowKey, live = false, onOpen, children }: {
  work: ThreadWork;
  rowKey: string;
  live?: boolean;
  onOpen?: () => void;
  children?: React.ReactNode;
}) {
  const [chosen, setChosen] = React.useState<boolean>();
  const open = chosen ?? live;
  return (
    <CollapsibleRoot className="work-row" data-message-key={rowKey} data-live={live ? 'true' : undefined} open={open}
      onOpenChange={(detail: { open: boolean }) => { setChosen(detail.open); if (detail.open) onOpen?.(); }}>
      <CollapsibleTrigger className="work-row-trigger">
        <Icon name="chevron" size={12} />
        <span className="work-row-title">{work.title}</span>
        {work.hint && <span className="work-row-hint">{work.hint}</span>}
        {work.state && <span className={`work-row-state${work.failed ? ' is-error' : ''}`}>{work.state}</span>}
      </CollapsibleTrigger>
      <CollapsibleContent className="work-row-body">
        {open && work.blocks.map((block, index) => (
          <div key={index}>
            {block.label && <div className="work-row-label">{block.label}</div>}
            <pre className="work-row-text">{block.text}</pre>
          </div>
        ))}
        {open && children}
      </CollapsibleContent>
    </CollapsibleRoot>
  );
}, (previous, next) => previous.live === next.live && previous.children === next.children
  && JSON.stringify(previous.work) === JSON.stringify(next.work));
