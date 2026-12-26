import { text as t, preferredLocale } from './messages';
import * as React from 'react';
import type { ResizablePanelConstraint } from '@proto.ui/prototypes-shadcn/resizable';
import { ResizableRoot as CompiledResizableRoot, type ResizableRootHandle, type ResizableRootProps } from '../generated/prototypes/ResizableRoot';
import { ResizablePanel as CompiledResizablePanel } from '../generated/prototypes/ResizablePanel';
import { ResizableHandle as CompiledResizableHandle } from '../generated/prototypes/ResizableHandle';
import { TreeRoot as CompiledTreeRoot, type TreeRootHandle, type TreeRootProps } from '../generated/prototypes/TreeRoot';
import { TreeItem as CompiledTreeItem, type TreeItemHandle, type TreeItemProps } from '../generated/prototypes/TreeItem';
import { ScrollRoot, ScrollScrollbar, ScrollThumb, ScrollViewportY, ScrollViewportX, ScrollViewportBoth } from './scroll';
export { ScrollRoot, ScrollScrollbar, ScrollThumb, ScrollViewportY, ScrollViewportX, ScrollViewportBoth,
  MessageRoot, ReadingViewport, type ReadingViewportHandle } from './scroll';
import { ShadcnTabsRoot as TabsRoot } from '../generated/prototypes/ShadcnTabsRoot';
import { ShadcnTabsList } from '../generated/prototypes/ShadcnTabsList';
import { BaseTabsTrigger as TabsTrigger } from '../generated/prototypes/BaseTabsTrigger';
import { MenuPanel } from '../generated/prototypes/MenuPanel';
import { MenuRoot } from '../generated/prototypes/MenuRoot';
import { MenuItem, type MenuItemHandle } from '../generated/prototypes/MenuItem';
import { ContextMenuTrigger as ContextTrigger, type ContextMenuTriggerHandle } from '../generated/prototypes/ContextMenuTrigger';
import { ContextMenuContent as ContextContent } from '../generated/prototypes/ContextMenuContent';
import { DropdownTrigger as DropTrigger } from '../generated/prototypes/DropdownTrigger';
import { DropdownContent as DropContent } from '../generated/prototypes/DropdownContent';
import { DropdownGroup as DropGroup } from '../generated/prototypes/DropdownGroup';
import { DropdownLabel as DropLabel } from '../generated/prototypes/DropdownLabel';
import { DropdownSeparator as DropSeparator } from '../generated/prototypes/DropdownSeparator';
import { bindContextMenuInput, menuSearchKey } from './menu-input';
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
function useFocusMembers(children: React.ReactNode) {
  const [attached, setAttached] = React.useState(() => typeof document === 'undefined');
  React.useLayoutEffect(() => { setAttached(true); }, []);
  return attached ? children : null;
}
export function ToggleGroupRoot({ children, ...props }: ShadcnToggleGroupRootProps) {
  return <ShadcnToggleGroupRoot {...props}>{useFocusMembers(children)}</ShadcnToggleGroupRoot>;
}
export { TabsRoot, TabsTrigger };
export function TabsList({ children, ...props }: React.ComponentProps<typeof ShadcnTabsList>) {
  return <ShadcnTabsList {...props}>{useFocusMembers(children)}</ShadcnTabsList>;
}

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

export interface InspectorResizeHandle {
  getExposes(): { requestSizes(sizes: readonly number[], commit?: boolean): boolean };
}

type ResizeHost = { hostClassName: string; children?: React.ReactNode };
type ResizeProps = ResizeHost & Pick<ResizableRootProps, 'disabled' | 'onSizesChange' | 'onSizesCommit'> & {
  ref?: React.Ref<InspectorResizeHandle>;
  styleProfile: 'rhea';
  orientation: 'horizontal';
  sizes: readonly [number, number];
  constraints: readonly ResizablePanelConstraint[];
};

// Inspector 只使用水平双栏，左栏常驻，右栏可折叠至 0。约束取两栏展开区间的交集。
export function ResizableRoot({ ref, hostClassName, styleProfile, orientation, sizes, constraints, ...props }: ResizeProps) {
  const root = React.useRef<ResizableRootHandle>(null);
  React.useImperativeHandle(ref, () => ({
    getExposes: () => ({
      requestSizes(next, commit = false) {
        if (props.disabled || next.length !== 2 || !Number.isFinite(next[0]) || !Number.isFinite(next[1]) || next[0] < 0 || next[1] < 0) return false;
        const total = next[0] + next[1];
        if (!Number.isFinite(total) || total <= 0) return false;
        const result = root.current?.requestSizes(next[0] / total * 100, commit);
        // 编译按钮回调中嵌套的 action 会在外层返回前出队。已接收的请求不能清掉焦点交还意图。
        return result?.status === 'queued' || (result?.status === 'committed' && result.value);
      },
    }),
  }), [props.disabled]);
  const [left, right] = constraints;
  return <CompiledResizableRoot {...props} ref={root}
    className={`${hostClassName} resize-${styleProfile}-${orientation}`}
    primary={sizes[0]} minimum={Math.max(left.min ?? 0, 100 - (right.max ?? 100))}
    maximumExpanded={Math.min(left.max ?? 100, 100 - (right.min ?? 0))} />;
}

export function ResizablePanel({ index, hostClassName, children }: ResizeHost & { index: 0 | 1 }) {
  return <CompiledResizablePanel className={hostClassName} index={index}
    styleProjection={({ size }) => ({ flexBasis: `${size}%` })}>{children}</CompiledResizablePanel>;
}

export function ResizableHandle({ hostClassName, withHandle, disabled, extent, separatorWidth }: ResizeHost & {
  index: 0; withHandle?: boolean; disabled: boolean; extent: number; separatorWidth: number;
}) {
  return <CompiledResizableHandle className={hostClassName} disabled={disabled} extent={extent} separatorWidth={separatorWidth}>
    <span className="resize-hit" aria-hidden="true" />
    {withHandle && <span className="resize-grip" aria-hidden="true" />}
  </CompiledResizableHandle>;
}

export { TreeGroup } from '../generated/prototypes/TreeGroup';

export interface InspectorTreeHandle {
  getExposes(): {
    getActiveKey(): string;
    reconcile(ancestors: string[], lostFocus: boolean): void;
    getExpandedKeys(): string[];
    requestExpanded(key: string, open: boolean): boolean;
  };
}

type TreeStyle = { styleProfile: 'rhea'; appearance: 'embedded' };
export function TreeRoot({ ref, styleProfile, appearance, className, ...props }:
  Omit<TreeRootProps, 'ref'> & TreeStyle & { ref?: React.Ref<InspectorTreeHandle> }) {
  const root = React.useRef<TreeRootHandle>(null);
  React.useImperativeHandle(ref, () => ({
    getExposes: () => ({
      getActiveKey: () => root.current?.active ?? '',
      reconcile: (ancestors, lostFocus) => { root.current?.reconcile(ancestors, lostFocus); },
      getExpandedKeys: () => [...(root.current?.expandedKeys ?? [])],
      requestExpanded(key, open) {
        const result = root.current?.requestExpanded(key, open);
        // 在 valueChange 回调里，内层 action 先入队，外层返回前才会发出 expandedChange。
        return result?.status === 'queued' || (result?.status === 'committed' && result.value);
      },
    }),
  }), []);
  return <CompiledTreeRoot {...props} ref={root} className={`${className ?? ''} tree-${styleProfile}-${appearance}`} />;
}

export function TreeItem({ styleProfile, appearance, className, ...props }: TreeItemProps & TreeStyle) {
  const item = React.useRef<TreeItemHandle>(null);
  return <CompiledTreeItem {...props} ref={item} className={`${className ?? ''} tree-${styleProfile}-${appearance}`}
    onSearch={({ key, index, labels }) => {
      // 0.4 的 matchPrefix 会去音标。保留原 Tree 的单 UTF-16 单元、小写前缀和回绕顺序。
      if (key.length !== 1) return;
      const prefix = key.toLowerCase();
      for (let step = 1; step <= labels.length; step++) {
        const next = (index + step) % labels.length;
        if (labels[next].toLowerCase().startsWith(prefix)) {
          props.onNavigate?.({ key });
          item.current?.focusAt(next);
          return;
        }
      }
    }} />;
}

type MenuPart = { styleProfile: 'rhea'; className?: string; children?: React.ReactNode };
export function ContextMenuRoot({ children }: MenuPart) {
  return <MenuRoot className="context-menu">{children}</MenuRoot>;
}
export function DropdownRoot({ children }: MenuPart) {
  return <MenuRoot className="dropdown">{children}</MenuRoot>;
}
export function ContextMenuTrigger({ children, className }: MenuPart) {
  const trigger = React.useRef<ContextMenuTriggerHandle>(null);
  const host = React.useRef<HTMLDivElement>(null);
  React.useLayoutEffect(() => {
    const target = host.current?.firstElementChild;
    if (target instanceof HTMLElement) {
      return bindContextMenuInput(target, (x, y, keyboard) => trigger.current?.showAt(x, y, keyboard));
    }
  }, []);
  return <div ref={host} style={{ display: 'contents' }}>
    <ContextTrigger ref={trigger} className={className}>{children}</ContextTrigger>
  </div>;
}
export function DropdownTrigger({ children, className, 'aria-label': label }: MenuPart & { 'aria-label': string }) {
  return <DropTrigger className={className} a11yLabel={label}>{children}</DropTrigger>;
}
function menuBounds({ availableHeight }: { availableHeight: number }) {
  return { maxHeight: availableHeight > 0 ? `${availableHeight}px` : '100vh' };
}
export function ContextMenuContent({ styleProfile, ...props }: MenuPart) {
  return <ContextContent className="widget-menu-layer" styleProjection={menuBounds}><MenuPanel {...props} /></ContextContent>;
}
export function DropdownContent({ styleProfile, align, sideOffset, ...props }: MenuPart & { align: 'end'; sideOffset: number }) {
  return <DropContent align={align} sideOffset={sideOffset} className="widget-menu-layer" styleProjection={menuBounds}>
    <MenuPanel {...props} />
  </DropContent>;
}
export function ContextMenuItem({ textValue, phonetic, disabled, hidden, 'aria-disabled': ariaDisabled, styleProfile, ...props }: MenuPart & {
  phonetic?: string; disabled?: boolean; hidden?: boolean; 'aria-disabled'?: React.AriaAttributes['aria-disabled'];
  value: string; textValue: string; onSelect: () => void;
}) {
  const item = React.useRef<MenuItemHandle>(null);
  if (hidden) return null;
  return <MenuItem {...props} ref={item} disabled={disabled || ariaDisabled === true || ariaDisabled === 'true'}
    searchKey={menuSearchKey(textValue || props.value)} phonetic={menuSearchKey(phonetic ?? '')}
    onPrintable={({ key }) => {
      if ([...key].length !== 1) return;
      const encoded = menuSearchKey(key);
      item.current?.search(encoded, key.trim() === '', encoded.length > 4);
    }} />;
}
export const DropdownItem = ContextMenuItem;
export function DropdownGroup({ styleProfile, ...props }: MenuPart) { return <DropGroup {...props} />; }
export function DropdownLabel({ styleProfile, ...props }: MenuPart) { return <DropLabel {...props} />; }
export function DropdownSeparator({ className }: MenuPart) { return <DropSeparator className={className} />; }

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
