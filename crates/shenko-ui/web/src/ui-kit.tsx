import { text as t, preferredLocale } from './messages';
import * as React from 'react';
import { createPortal } from 'react-dom';
import { createReactAdapter, type ReactAdapterHandle } from '@proto.ui/adapter-react';
import { defineAsHook, definePrototype } from '@proto.ui/core';
import { asScrollSurface } from '@proto.ui/hooks';
import {
  shadcnScrollAreaRoot,
  shadcnScrollAreaViewport,
  shadcnScrollAreaScrollbar,
  shadcnScrollAreaThumb,
} from '@proto.ui/prototypes-shadcn/scroll-area';
import {
  shadcnMessageScrollerRoot,
  shadcnMessageScrollerViewport,
  type ShadcnMessageScrollerViewportProps,
  type MessageScrollerViewportExposes,
} from '@proto.ui/prototypes-shadcn/message-scroller';
import {
  shadcnResizableRoot,
  shadcnResizablePanel,
  shadcnResizableHandle,
} from '@proto.ui/prototypes-shadcn/resizable';
import { shadcnTreeRoot, shadcnTreeItem, shadcnTreeGroup } from '@proto.ui/prototypes-shadcn/tree';
import {
  shadcnTabsRoot,
  shadcnTabsList,
  shadcnTabsTrigger,
} from '@proto.ui/prototypes-shadcn/tabs';
import {
  contextMenuRoot,
  contextMenuTrigger,
  contextMenuContent,
  contextMenuItem,
} from '@proto.ui/prototypes-shadcn/context-menu';
import {
  shadcnDropdownRoot,
  shadcnDropdownTrigger,
  shadcnDropdownContent,
  shadcnDropdownItem,
  dropdownGroup,
  dropdownLabel,
  dropdownSeparator,
} from '@proto.ui/prototypes-shadcn/dropdown';
import type { ConnectionState } from './projection';
import { Button as ShenkoButton, type ButtonProps as ShenkoButtonProps } from '../generated/prototypes/Button';
import { Toggle as ShenkoToggle } from '../generated/prototypes/Toggle';
import { TransportBadge as TransportStatus } from '../generated/prototypes/TransportBadge';
import { ShadcnToggleGroupRoot, type ShadcnToggleGroupRootProps } from '../generated/prototypes/ShadcnToggleGroupRoot';

// Shenko's own controls are Prototypes in ../prototypes, compiled to React by
// the pinned upstream compiler (decision 0010). They carry no runtime.
export { MessageBubble } from '../generated/prototypes/MessageBubble';
export { LiquidGlassButton } from '../generated/prototypes/LiquidGlassButton';
export { DisclosureRoot } from '../generated/prototypes/DisclosureRoot';
export { DisclosureTrigger } from '../generated/prototypes/DisclosureTrigger';
export { DisclosureContent } from '../generated/prototypes/DisclosureContent';
export { ShadcnCardRoot as CardRoot } from '../generated/prototypes/ShadcnCardRoot';
export { ShadcnCardHeader as CardHeader } from '../generated/prototypes/ShadcnCardHeader';
export { ShadcnCardContent as CardContent } from '../generated/prototypes/ShadcnCardContent';
export { ShadcnCardFooter as CardFooter } from '../generated/prototypes/ShadcnCardFooter';
export { ShadcnToggleGroupItem as ToggleGroupItem } from '../generated/prototypes/ShadcnToggleGroupItem';
export { ShadcnInputRoot as ProtoInput } from '../generated/prototypes/ShadcnInputRoot';
export { ShadcnTextareaRoot as ProtoTextarea } from '../generated/prototypes/ShadcnTextareaRoot';

// The pinned focus module looks up the provider once, in each item's ref.
// React attaches child refs first. In the client-only shell, commit the group
// before its members so they all register with the generated controller.
export function ToggleGroupRoot({ children, ...props }: ShadcnToggleGroupRootProps) {
  const [attached, setAttached] = React.useState(() => typeof document === 'undefined');
  React.useLayoutEffect(() => { setAttached(true); }, []);
  return <ShadcnToggleGroupRoot {...props}>{attached ? children : null}</ShadcnToggleGroupRoot>;
}

// The adopted upstream families run through the official runtime adapter.
const adapt = createReactAdapter({ ...React, createPortal });
export const ScrollRoot = adapt(shadcnScrollAreaRoot);
export const ScrollScrollbar = adapt(shadcnScrollAreaScrollbar);
export const ScrollThumb = adapt(shadcnScrollAreaThumb);
const asScrollViewport = defineAsHook(shadcnScrollAreaViewport);
const verticalScrollViewport = definePrototype({
  name: 'shenko-scroll-viewport-y',
  modules: asScrollViewport.modules,
  setup() {
    const inherited = asScrollViewport();
    asScrollSurface().configure({ axes: 'vertical', projection: 'composed' });
    return inherited.render;
  },
});
const horizontalScrollViewport = definePrototype({
  name: 'shenko-scroll-viewport-x',
  modules: asScrollViewport.modules,
  setup() {
    const inherited = asScrollViewport();
    asScrollSurface().configure({ axes: 'horizontal', projection: 'composed' });
    return inherited.render;
  },
});
const bothScrollViewport = definePrototype({
  name: 'shenko-scroll-viewport-both',
  modules: asScrollViewport.modules,
  setup() {
    const inherited = asScrollViewport();
    asScrollSurface().configure({ axes: 'both', projection: 'composed' });
    return inherited.render;
  },
});
export const ScrollViewportY = adapt(verticalScrollViewport);
export const ScrollViewportX = adapt(horizontalScrollViewport);
export const ScrollViewportBoth = adapt(bothScrollViewport);

/** Proto-UI composed scroll container: hides native browser scrollbars everywhere. */
export function ScrollBox({
  orientation = 'vertical',
  className,
  viewportClassName,
  children,
}: {
  orientation?: 'vertical' | 'horizontal' | 'both';
  className?: string;
  viewportClassName?: string;
  children: React.ReactNode;
}) {
  if (typeof document === 'undefined') {
    return (
      <div className={['sk-scroll-root', `is-${orientation}`, className].filter(Boolean).join(' ')}>
        <div className={['sk-scroll-viewport', viewportClassName].filter(Boolean).join(' ')}>
          {children}
        </div>
      </div>
    );
  }
  const Viewport = orientation === 'vertical'
    ? ScrollViewportY
    : orientation === 'horizontal'
      ? ScrollViewportX
      : ScrollViewportBoth;
  return (
    <ScrollRoot className={['sk-scroll-root', `is-${orientation}`, className].filter(Boolean).join(' ')}>
      <Viewport className={['sk-scroll-viewport', viewportClassName].filter(Boolean).join(' ')}>
        {children}
      </Viewport>
      {(orientation === 'vertical' || orientation === 'both') && (
        <ScrollScrollbar orientation="vertical" className="sk-scrollbar sk-scrollbar-y">
          <ScrollThumb className="sk-scroll-thumb" />
        </ScrollScrollbar>
      )}
      {(orientation === 'horizontal' || orientation === 'both') && (
        <ScrollScrollbar orientation="horizontal" className="sk-scrollbar sk-scrollbar-x">
          <ScrollThumb className="sk-scroll-thumb" />
        </ScrollScrollbar>
      )}
    </ScrollRoot>
  );
}
export const MessageRoot = adapt(shadcnMessageScrollerRoot);
// Integration boundary: Proto-UI owns follow/depart/resume and its
// lease. Shenko owns persisted entry keys and selection offsets. Turn off the
// generic visible anchor so there is exactly one anchor owner, including
// backfill and the late mounting of compiled message content.
const asMessageViewport = defineAsHook(shadcnMessageScrollerViewport);
const readingViewport = definePrototype<ShadcnMessageScrollerViewportProps, MessageScrollerViewportExposes>({
  name: 'shenko-reading-viewport',
  modules: asMessageViewport.modules,
  setup() {
    const inherited = asMessageViewport();
    asScrollSurface().configure({ anchor: { mode: 'off' }, projection: 'composed' });
    return inherited.render;
  },
});
export type ReadingViewportHandle = ReactAdapterHandle<typeof readingViewport>;
const AdaptedReadingViewport = adapt(readingViewport);
// The Adapter publishes its imperative ref before its own setup layout
// effect. Publish the bridge ref in the parent layout effect, after that
// child has installed its public exposes, including on StrictMode replay.
export const ReadingViewport = React.forwardRef<ReadingViewportHandle, React.ComponentPropsWithoutRef<typeof AdaptedReadingViewport>>(
  function ReadingViewport(props, ref) {
    const child = React.useRef<ReadingViewportHandle>(null);
    React.useImperativeHandle(ref, () => child.current!, []);
    return <AdaptedReadingViewport {...props} ref={child} />;
  },
);
export const ResizableRoot = adapt(shadcnResizableRoot);
export const ResizablePanel = adapt(shadcnResizablePanel);
export const ResizableHandle = adapt(shadcnResizableHandle);
export type InspectorResizeHandle = ReactAdapterHandle<typeof shadcnResizableRoot>;
export const TreeRoot = adapt(shadcnTreeRoot);
export const TreeItem = adapt(shadcnTreeItem);
export const TreeGroup = adapt(shadcnTreeGroup);
export type InspectorTreeHandle = ReactAdapterHandle<typeof shadcnTreeRoot>;
export const TabsRoot = adapt(shadcnTabsRoot);
export const TabsList = adapt(shadcnTabsList);
export const TabsTrigger = adapt(shadcnTabsTrigger);
export const ContextMenuRoot = adapt(contextMenuRoot);
export const ContextMenuTrigger = adapt(contextMenuTrigger);
export const ContextMenuContent = adapt(contextMenuContent);
export const ContextMenuItem = adapt(contextMenuItem);
export const DropdownRoot = adapt(shadcnDropdownRoot);
export const DropdownTrigger = adapt(shadcnDropdownTrigger);
export const DropdownContent = adapt(shadcnDropdownContent);
export const DropdownItem = adapt(shadcnDropdownItem);
export const DropdownGroup = adapt(dropdownGroup);
export const DropdownLabel = adapt(dropdownLabel);
export const DropdownSeparator = adapt(dropdownSeparator);

/** Scope bar backed by Proto-UI shadcn Tabs (roving arrow keys + ARIA tabs). */
export function ScopeTabs<T extends string>({
  value,
  onChange,
  label,
  className,
  items,
}: {
  value: T;
  onChange: (next: T) => void;
  label: string;
  className?: string;
  items: ReadonlyArray<{ id: T; label: string; count?: number }>;
}) {
  return (
    <TabsRoot
      styleProfile="rhea"
      className={['scope-tabs-root', className].filter(Boolean).join(' ')}
      value={value}
      onValueChange={(detail: { value?: string }) => {
        if (detail?.value && detail.value !== value) onChange(detail.value as T);
      }}
    >
      <TabsList styleProfile="rhea" a11yLabel={label} className="scope-bar">
        {items.map((item) => (
          <TabsTrigger
            key={item.id}
            styleProfile="rhea"
            value={item.id}
            className={`scope-item scope-id-${item.id}`}
          >
            <span>{item.label}</span>
            {item.count !== undefined && item.count > 0 && (
              <span className="scope-count">{item.count}</span>
            )}
          </TabsTrigger>
        ))}
      </TabsList>
    </TabsRoot>
  );
}

export type Emit = (nodeId: string, actionId: string, payload?: Record<string, unknown>) => void;

/** The one button of the shell. */
export function Button({ disabled = false, onClick, label, children, ...look }:
  Pick<ShenkoButtonProps, 'variant' | 'size' | 'place' | 'disabled' | 'children'> & {
    onClick?: () => void;
    /** Accessible name for icon-only buttons, read as visually hidden text. */
    label?: string;
  }) {
  return (
    <ShenkoButton {...look} disabled={disabled} onClick={() => onClick?.()}>
      {children}
      {label && <span className="sr-only">{label}</span>}
    </ShenkoButton>
  );
}

export function TransportBadge({ connection, demo }: { connection: ConnectionState; demo: boolean }) {
  if (demo) return <TransportStatus tone="local">{t('transport.demo')}</TransportStatus>;
  return <TransportStatus tone={connection}>{connectionLabel(connection)}</TransportStatus>;
}

/**
 * A panel that covers the page until it is dismissed. The native modal dialog
 * keeps focus inside, makes the page inert, closes on Escape and gives focus
 * back; `onClose` also runs for a press on the dimmed page.
 */
export function Sheet({ open, onClose, side, label, className, children }: {
  open: boolean;
  onClose: () => void;
  side: 'left' | 'bottom';
  label: string;
  className: string;
  children: React.ReactNode;
}) {
  const dialog = React.useRef<HTMLDialogElement>(null);
  // The content stays while the sheet slides away.
  const [present, setPresent] = React.useState(open);
  if (open && !present) setPresent(true);
  React.useLayoutEffect(() => {
    const element = dialog.current!;
    if (open) { if (!element.open) element.showModal(); return; }
    if (element.open) element.close();
    const timer = setTimeout(() => setPresent(false), 300);
    return () => clearTimeout(timer);
  }, [open]);
  return (
    <dialog ref={dialog} className={`sheet is-${side} ${className}`} aria-label={label}
      onCancel={(event) => { event.preventDefault(); onClose(); }}
      onClick={(event) => { if (event.target === event.currentTarget) onClose(); }}>
      {present && children}
    </dialog>
  );
}

/** A two-state icon control. */
export function Toggle({ active, onChange, label, children }: {
  active: boolean; onChange: () => void; label: string; children: React.ReactNode;
}) {
  return (
    <ShenkoToggle
      active={active}
      onActiveChange={(detail) => { if (detail.active !== active) onChange(); }}
    >
      {children}
      <span className="sr-only">{label}</span>
    </ShenkoToggle>
  );
}

export function connectionLabel(connection: ConnectionState): string {
  switch (connection) {
    case 'online': return t('transport.online');
    case 'connecting': return t('transport.connecting');
    case 'reconnecting': return t('transport.reconnecting');
    default: return t('transport.offline');
  }
}

export function connectionAnnouncement(connection: ConnectionState): string {
  return connection === 'online' ? t('transport.connectedAnnouncement') : connection === 'reconnecting' ? t('transport.reconnectAnnouncement') : t('transport.offlineAnnouncement');
}

export function Note({ text, tone = 'neutral', icon }: { text: string; tone?: 'neutral' | 'error'; icon?: React.ReactNode }) {
  return <div className={`note is-${tone}`} role={tone === 'error' ? 'alert' : undefined}>
    {icon}
    <p>{text}</p>
  </div>;
}

export function formatTime(value: unknown): string {
  if (typeof value !== 'string' || !value) return '—';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return '—';
  return `${String(date.getHours()).padStart(2, '0')}:${String(date.getMinutes()).padStart(2, '0')}`;
}

const dayFormats = new Map<string, Intl.DateTimeFormat>();
/** Labels of the days shown, valid while `labelledToday` is today. */
const dayLabels = new Map<string, string>();
let labelledToday = '';

export function dayLabel(value: string | Date | null): string {
  if (value === null) return t('time.unknown');
  const date = typeof value === 'string' ? new Date(value) : value;
  if (Number.isNaN(date.getTime())) return t('time.unknown');
  const now = new Date();
  const locale = preferredLocale();
  const today = now.toDateString();
  if (today !== labelledToday) {
    labelledToday = today;
    dayLabels.clear();
  }
  const key = `${locale} ${date.toDateString()}`;
  const known = dayLabels.get(key);
  if (known !== undefined) return known;
  const label = buildDayLabel(date, now, locale);
  dayLabels.set(key, label);
  return label;
}

function buildDayLabel(date: Date, now: Date, locale: ReturnType<typeof preferredLocale>): string {
  const sameDay = (left: Date, right: Date) => left.getFullYear() === right.getFullYear()
    && left.getMonth() === right.getMonth() && left.getDate() === right.getDate();
  const yesterday = new Date(now);
  yesterday.setDate(now.getDate() - 1);
  const withYear = date.getFullYear() !== now.getFullYear();
  const formatKey = `${locale} ${withYear}`;
  let format = dayFormats.get(formatKey);
  if (!format) {
    format = new Intl.DateTimeFormat(locale, {
      month: 'short', day: 'numeric', weekday: 'short', ...(withYear ? { year: 'numeric' as const } : {}),
    });
    dayFormats.set(formatKey, format);
  }
  const base = format.format(date);
  if (sameDay(date, now)) return t('time.today', { date: base });
  if (sameDay(date, yesterday)) return t('time.yesterday', { date: base });
  return base;
}

export function formatStamp(value: unknown): string {
  if (typeof value !== 'string' || !value) return '—';
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return value;
  return `${new Intl.DateTimeFormat(preferredLocale(), { month: 'short', day: 'numeric' }).format(date)} ${formatTime(value)}`;
}

/** Disclosure timestamps are epoch milliseconds; only presentation changes here. */
export function formatStampMs(value: number): string {
  return Number.isFinite(value) ? formatStamp(new Date(value).toISOString()) : '—';
}

export function firstLine(text: string): string {
  return text.split('\n').find((line) => line.trim())?.trim() ?? t('common.empty');
}

export function formatCompactAge(value: unknown): string {
  if (typeof value !== 'string' || !value) return '—';
  const ms = Date.parse(value);
  if (!Number.isFinite(ms)) return '—';
  const diff = Math.max(0, Math.floor((Date.now() - ms) / 1000));
  if (diff < 60) return `${diff}s`;
  if (diff < 3600) return `${Math.floor(diff / 60)}m`;
  if (diff < 86400) return `${Math.floor(diff / 3600)}h`;
  const days = Math.floor(diff / 86400);
  if (days < 30) return `${days}d`;
  if (days < 365) return `${Math.max(1, Math.floor(days / 30))}mo`;
  return `${Math.max(1, Math.floor(days / 365))}y`;
}
