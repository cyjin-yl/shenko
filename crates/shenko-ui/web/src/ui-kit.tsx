import { text as t, preferredLocale } from './messages';
import * as React from 'react';
import { createPortal } from 'react-dom';
import { createReactAdapter, type ProtoReactComponent, type ReactAdapterHandle } from '@proto.ui/adapter-react';
import { defineAsHook, definePrototype, type Prototype } from '@proto.ui/core';
import { asScrollSurface } from '@proto.ui/hooks';
import { shadcnButton } from '@proto.ui/prototypes-shadcn/button';
import { shadcnTextareaRoot } from '@proto.ui/prototypes-shadcn/textarea';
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
  shadcnCollapsibleRoot,
  shadcnCollapsibleTrigger,
  shadcnCollapsibleContent,
} from '@proto.ui/prototypes-shadcn/collapsible';
import {
  drawerRoot,
  drawerContent,
  drawerMask,
  drawerHeader,
  drawerTitle,
  drawerDescription,
} from '@proto.ui/prototypes-shadcn/drawer';
import { shadcnToggleGroupRoot, shadcnToggleGroupItem } from '@proto.ui/prototypes-shadcn/toggle-group';
import { shadcnInputRoot } from '@proto.ui/prototypes-shadcn/input';
import { shadcnSeparatorRoot } from '@proto.ui/prototypes-shadcn/separator';
import {
  shadcnResizableRoot,
  shadcnResizablePanel,
  shadcnResizableHandle,
} from '@proto.ui/prototypes-shadcn/resizable';
import { shadcnToggle } from '@proto.ui/prototypes-shadcn/toggle';
import { shadcnTreeRoot, shadcnTreeItem, shadcnTreeGroup } from '@proto.ui/prototypes-shadcn/tree';
import {
  shadcnCardRoot,
  shadcnCardHeader,
  shadcnCardContent,
  shadcnCardFooter,
} from '@proto.ui/prototypes-shadcn/card';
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
import shenkoTransportStatus from '../prototypes/transport-badge.proto';
import shenkoMessageBubble from '../prototypes/message-bubble.proto';

// The actual upstream prototypes and official runtime adapter, not local
// lookalikes. Shenko's own Prototypes (prototypes/*.proto.ts) run through the
// same adapter (decision 0010): upstream retired the compiler they were built
// with, and they switch back to compiled output only when the new compiler
// compiles these same files unchanged.
const baseAdapt = createReactAdapter({ ...React, createPortal });

// React callers pass `prop={value}` even when an optional prop is `undefined`.
// Proto-UI's props kernel normalizes explicit `undefined` to `null` before the
// authoring input decoder runs, where `null` on a field without `empty` is
// rejected instead of falling back to its default. Omit `undefined` host props
// at Shenko's adapter boundary so optional props behave as absent inputs.
function adapt<TProto extends Prototype<any, any>>(proto: TProto): ProtoReactComponent<TProto> {
  const Component = baseAdapt(proto) as unknown as React.ComponentType<Record<string, unknown>>;
  return React.forwardRef<ReactAdapterHandle<TProto>, Record<string, unknown>>(
    function ShenkoAdapterHostBoundary(props, ref) {
      const defined: Record<string, unknown> = {};
      for (const [key, value] of Object.entries(props)) {
        if (value !== undefined) defined[key] = value;
      }
      return <Component {...defined} ref={ref} />;
    },
  ) as unknown as ProtoReactComponent<TProto>;
}
const TransportStatus = adapt(shenkoTransportStatus);
export const MessageBubble = adapt(shenkoMessageBubble);
export const ProtoButton = adapt(shadcnButton);
export const ProtoTextarea = adapt(shadcnTextareaRoot);
export const ScrollRoot = adapt(shadcnScrollAreaRoot);
export const ScrollViewport = adapt(shadcnScrollAreaViewport);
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
export const CollapsibleRoot = adapt(shadcnCollapsibleRoot);
export const CollapsibleTrigger = adapt(shadcnCollapsibleTrigger);
export const CollapsibleContent = adapt(shadcnCollapsibleContent);
export const DrawerRoot = adapt(drawerRoot);
export const DrawerMask = adapt(drawerMask);
export const DrawerContent = adapt(drawerContent);
export const DrawerHeader = adapt(drawerHeader);
export const DrawerTitle = adapt(drawerTitle);
export const DrawerDescription = adapt(drawerDescription);
export const ToggleGroupRoot = adapt(shadcnToggleGroupRoot);
export const ToggleGroupItem = adapt(shadcnToggleGroupItem);
export const ProtoInput = adapt(shadcnInputRoot);
export const Separator = adapt(shadcnSeparatorRoot);
export const ProtoToggle = adapt(shadcnToggle);
export const ResizableRoot = adapt(shadcnResizableRoot);
export const ResizablePanel = adapt(shadcnResizablePanel);
export const ResizableHandle = adapt(shadcnResizableHandle);
export type InspectorResizeHandle = ReactAdapterHandle<typeof shadcnResizableRoot>;
export const TreeRoot = adapt(shadcnTreeRoot);
export const TreeItem = adapt(shadcnTreeItem);
export const TreeGroup = adapt(shadcnTreeGroup);
export type InspectorTreeHandle = ReactAdapterHandle<typeof shadcnTreeRoot>;
export const CardRoot = adapt(shadcnCardRoot);
export const CardHeader = adapt(shadcnCardHeader);
export const CardContent = adapt(shadcnCardContent);
export const CardFooter = adapt(shadcnCardFooter);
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

type ButtonVariant = 'default' | 'secondary' | 'outline' | 'ghost';
type ButtonSize = 'default' | 'sm' | 'icon';

/** One button vocabulary for the whole shell, always the upstream shadcn family. */
export function Button({
  variant = 'ghost',
  size = 'sm',
  className,
  disabled,
  onClick,
  label,
  children,
}: {
  variant?: ButtonVariant;
  size?: ButtonSize;
  className?: string;
  disabled?: boolean;
  onClick?: () => void;
  /** Accessible name for icon-only buttons, read as visually hidden text. */
  label?: string;
  children: React.ReactNode;
}) {
  return (
    <ProtoButton
      styleProfile="rhea"
      variant={variant}
      size={size}
      className={['sk-button', `sk-button-${variant}`, `sk-button-${size}`, className].filter(Boolean).join(' ')}
      disabled={disabled}
      onClick={onClick}
    >
      {children}
      {label && <span className="sr-only">{label}</span>}
    </ProtoButton>
  );
}

// The chip is Shenko's own Prototype, compiled at build time into React DOM
// source by the pinned Proto-UI compiler. This caller keeps the transport facts
// and decides only the label and tone; the Prototype renders markup and tokens.
export function TransportBadge({ connection, demo }: { connection: ConnectionState; demo: boolean }) {
  if (demo) return <TransportStatus label={t('transport.demo')} tone="local" />;
  return <TransportStatus label={connectionLabel(connection)} tone={connection} />;
}

/** A two-state control is the upstream toggle family, which owns aria-pressed. */
export function Toggle({ active, onChange, label, children }: {
  active: boolean; onChange: () => void; label: string; children: React.ReactNode;
}) {
  return (
    <ProtoToggle
      styleProfile="rhea"
      variant="default"
      size="sm"
      className="sk-toggle"
      active={active}
      onActiveChange={(detail: { active: boolean }) => { if (detail.active !== active) onChange(); }}
    >
      {children}
      <span className="sr-only">{label}</span>
    </ProtoToggle>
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

export function dayLabel(value: string | null): string {
  if (value === null) return t('time.unknown');
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) return t('time.unknown');
  const now = new Date();
  const sameDay = (left: Date, right: Date) => left.getFullYear() === right.getFullYear()
    && left.getMonth() === right.getMonth() && left.getDate() === right.getDate();
  const yesterday = new Date(now);
  yesterday.setDate(now.getDate() - 1);
  const base = new Intl.DateTimeFormat(preferredLocale(), {
    month: 'short', day: 'numeric', weekday: 'short',
    ...(date.getFullYear() === now.getFullYear() ? {} : { year: 'numeric' as const }),
  }).format(date);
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
