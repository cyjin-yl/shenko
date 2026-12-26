import * as React from 'react';
import type { ThreadWork } from './threads';
import { Icon } from './icons';
import { DisclosureRoot, DisclosureTrigger, DisclosureContent } from './ui-kit';

/// A thought, a call or a note, wherever it is read. It stays one line until
/// it is opened, and only then puts its text on the page. `live` keeps it open
/// while the text is still being written, until the reader decides otherwise.
export const WorkRow = React.memo(function WorkRow({ work, rowKey, live = false, expanded, onExpandedChange, onOpen, children }: {
  work: ThreadWork;
  rowKey: string;
  live?: boolean;
  /** Controlled disclosure state; when absent the row keeps its own state. */
  expanded?: boolean;
  onExpandedChange?: (expanded: boolean) => void;
  onOpen?: () => void;
  children?: React.ReactNode;
}) {
  const [chosen, setChosen] = React.useState<boolean>();
  const open = expanded ?? chosen ?? live;
  return (
    <div className="work-row" data-message-key={rowKey} data-live={live ? 'true' : undefined}><DisclosureRoot open={open}
      onOpenChange={(detail: { open: boolean }) => {
        if (expanded === undefined) setChosen(detail.open);
        onExpandedChange?.(detail.open);
        if (detail.open) onOpen?.();
      }}>
      <DisclosureTrigger>
        <Icon name="chevron" size={12} />
        <span className="work-row-title">{work.title}</span>
        {work.hint && <span className="work-row-hint">{work.hint}</span>}
        {work.state && <span className={`work-row-state${work.failed ? ' is-error' : ''}`}>{work.state}</span>}
      </DisclosureTrigger>
      <DisclosureContent>
        {open && work.blocks.map((block, index) => (
          <div key={index}>
            {block.label && <div className="work-row-label">{block.label}</div>}
            <pre className="work-row-text">{block.text}</pre>
          </div>
        ))}
        {open && children}
      </DisclosureContent>
    </DisclosureRoot></div>
  );
}, (previous, next) => previous.live === next.live && previous.rowKey === next.rowKey
  && previous.expanded === next.expanded && previous.children === next.children
  && JSON.stringify(previous.work) === JSON.stringify(next.work));
