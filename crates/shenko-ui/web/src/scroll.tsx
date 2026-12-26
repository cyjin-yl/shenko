import * as React from 'react';
import { ShadcnScrollAreaScrollbar } from '../generated/prototypes/ShadcnScrollAreaScrollbar';
import { ScrollThumb as Thumb, type ScrollThumbProps } from '../generated/prototypes/ScrollThumb';
import { ScrollViewportY as Vertical } from '../generated/prototypes/ScrollViewportY';
import { ScrollViewportX as Horizontal } from '../generated/prototypes/ScrollViewportX';
import { ScrollViewportBoth as Both } from '../generated/prototypes/ScrollViewportBoth';
import { ReadingViewport as Reading } from '../generated/prototypes/ReadingViewport';

export { ShadcnScrollAreaRoot as ScrollRoot } from '../generated/prototypes/ShadcnScrollAreaRoot';
export { MessageRoot } from '../generated/prototypes/MessageRoot';

export function ScrollScrollbar({ orientation = 'vertical', className, ...props }: React.ComponentProps<typeof ShadcnScrollAreaScrollbar>) {
  return <ShadcnScrollAreaScrollbar {...props} orientation={orientation} className={`sk-track-${orientation} ${className ?? ''}`} />;
}

// 编译后的 view.axis 持有指针。位移按按下时的滑块长度归一化。
type Drag = NonNullable<ScrollThumbProps['onDrag']>;
const drags = new WeakMap<HTMLElement, Drag>();
export function ScrollThumb({ children, ...props }: Omit<ScrollThumbProps, 'onDrag'>) {
  const marker = React.useRef<HTMLTemplateElement>(null);
  return <Thumb {...props} onDrag={event => {
    const thumb = marker.current?.parentElement;
    if (thumb) drags.get(thumb)?.(event);
  }}>{children}<template ref={marker} /></Thumb>;
}

type View = typeof Vertical | typeof Horizontal | typeof Both | typeof Reading;
type Policy = React.ComponentRef<typeof Vertical> | React.ComponentRef<typeof Horizontal>
  | React.ComponentRef<typeof Both> | React.ComponentRef<typeof Reading>;

function attach(viewport: HTMLElement, policy: Policy, setScrollable: (value: boolean) => void) {
  const axes = policy.scrollAxes;
  const reading = 'endFollow' in policy && policy.endFollow === 'while-at-end';
  // view.scroll 已绑定主轴。双轴共享同一个元素，不额外嵌套滚动容器。
  viewport.style.overflowX = axes === 'vertical' ? 'hidden' : 'auto';
  viewport.style.overflowY = axes === 'horizontal' ? 'hidden' : 'auto';
  viewport.dataset.puiScrollProjection = 'composed';
  const tracks = viewport.parentElement!.querySelectorAll<HTMLElement>(':scope > :is(.sk-track-horizontal, .sk-track-vertical)');
  const controls = Array.from(tracks, track => {
    const thumb = track.querySelector<HTMLElement>(':scope > .sk-native-thumb')!;
    const x = track.classList.contains('sk-track-horizontal');
    const offset = x ? 'scrollLeft' : 'scrollTop';
    const extent = x ? 'scrollWidth' : 'scrollHeight';
    const size = x ? 'clientWidth' : 'clientHeight';
    const dimension = x ? 'width' : 'height';
    let start: { offset: number; scale: number } | undefined;
    let scale = 0;
    drags.set(thumb, event => {
      if (event.phase === 'start') start = { offset: viewport[offset], scale };
      if (start && event.phase !== 'cancel') viewport[offset] = start.offset + (x ? event.totalX : event.totalY) * start.scale;
      if (event.phase === 'cancel' || event.phase === 'end') start = undefined;
    });
    return { thumb, track, update() {
      const range = viewport[extent] - viewport[size];
      track.style.visibility = range > 0 ? 'visible' : 'hidden';
      if (range <= 0) return;
      const style = getComputedStyle(track);
      const padding = x ? parseFloat(style.paddingLeft) + parseFloat(style.paddingRight)
        : parseFloat(style.paddingTop) + parseFloat(style.paddingBottom);
      const available = Math.max(0, track[size] - padding);
      const length = Math.min(available, Math.max(18, available * viewport[size] / viewport[extent]));
      const travel = available - length;
      const rtl = x && getComputedStyle(viewport).direction === 'rtl';
      const position = Math.max(0, Math.min(1, (rtl ? -1 : 1) * viewport[offset] / range));
      const delta = travel * position * (rtl ? -1 : 1);
      scale = travel ? range * length / travel : 0;
      thumb.style[dimension] = `${length}px`;
      thumb.style.transform = `translate${x ? 'X' : 'Y'}(${delta}px)`;
    } };
  });
  const listeners = new Set<() => void>();
  const notify = () => listeners.forEach(changed => changed());
  function observe<T>(read: () => T) {
    return {
      get: read,
      subscribe(listener: (event: { type: 'next'; prev: T; next: T }) => void) {
        let previous = read();
        const changed = () => {
          const next = read();
          if (next === previous) return;
          const prev = previous;
          previous = next;
          listener({ type: 'next', prev, next });
        };
        listeners.add(changed);
        return () => { listeners.delete(changed); };
      },
      unsubscribe(off: () => void) { off(); },
    };
  }
  let following: 'pending' | 'following' | 'paused' | 'off' = reading ? 'pending' : 'off';
  let requestStatus: 'idle' | 'applied' | 'rejected' = 'idle';
  let idle: number | undefined;
  const atEnd = () => viewport.scrollHeight - viewport.clientHeight - viewport.scrollTop <= 1;
  const pauseFollowing = () => {
    if (reading) following = 'paused';
    notify();
    return { kind: 'dispatched' } as const;
  };
  const jumpToEnd = () => {
    if (reading) following = 'following';
    viewport.scrollTop = viewport.scrollHeight;
    requestStatus = atEnd() ? 'applied' : 'rejected';
    notify();
    return { kind: 'dispatched' } as const;
  };
  const paint = () => {
    for (const control of controls) control.update();
    setScrollable((axes !== 'horizontal' && viewport.scrollHeight > viewport.clientHeight)
      || (axes !== 'vertical' && viewport.scrollWidth > viewport.clientWidth));
    notify();
  };
  const onScroll = () => {
    if (reading) following = atEnd() ? 'following' : 'paused';
    viewport.toggleAttribute('data-scrolling', true);
    window.clearTimeout(idle);
    idle = window.setTimeout(() => { viewport.removeAttribute('data-scrolling'); notify(); }, 150);
    paint();
  };
  const update = () => {
    // 阅读历史时由时间线和 IM 按稳定键恢复偏移，禁止再次补偿前插高度。
    if (following === 'pending' || following === 'following') jumpToEnd();
    paint();
  };
  const resize = new ResizeObserver(update);
  function watch() {
    resize.disconnect();
    resize.observe(viewport);
    for (const child of viewport.children) resize.observe(child);
    for (const { track } of controls) resize.observe(track);
  }
  const children = new MutationObserver(() => { watch(); update(); });
  children.observe(viewport, { childList: true });
  watch();
  viewport.addEventListener('scroll', onScroll);
  viewport.addEventListener('focus', notify);
  viewport.addEventListener('blur', notify);
  const methods = {
    scrollTo: viewport.scrollTo.bind(viewport), scrollBy: viewport.scrollBy.bind(viewport),
    getScrollElement: () => viewport, getViewport: () => viewport,
  };
  const exposed = {
    ...methods,
    focused: observe(() => viewport.matches(':focus')),
    focusVisible: observe(() => viewport.matches(':focus-visible')),
    scrollAxes: observe(() => axes),
    scrolling: observe(() => viewport.hasAttribute('data-scrolling')),
    scrollProjection: observe(() => 'composed' as const),
    scrollXPosition: observe(() => Math.abs(viewport.scrollLeft) / Math.max(1, viewport.scrollWidth - viewport.clientWidth)),
    scrollXVisibleRatio: observe(() => viewport.clientWidth / (viewport.scrollWidth || 1)),
    canScrollLeft: observe(() => viewport.scrollLeft > 0),
    canScrollRight: observe(() => viewport.scrollLeft + viewport.clientWidth < viewport.scrollWidth),
    scrollYPosition: observe(() => viewport.scrollTop / Math.max(1, viewport.scrollHeight - viewport.clientHeight)),
    scrollYVisibleRatio: observe(() => viewport.clientHeight / (viewport.scrollHeight || 1)),
    canScrollUp: observe(() => viewport.scrollTop > 0),
    canScrollDown: observe(() => !atEnd()),
    following: observe(() => following),
    requestStatus: observe(() => requestStatus),
    atEnd: observe(atEnd), pauseFollowing, jumpToEnd,
  };
  return {
    handle: { ...methods, getExposes: () => exposed, update },
    dispose() {
      children.disconnect();
      resize.disconnect();
      window.clearTimeout(idle);
      for (const { thumb } of controls) drags.delete(thumb);
      listeners.clear();
      viewport.removeEventListener('scroll', onScroll);
      viewport.removeEventListener('focus', notify);
      viewport.removeEventListener('blur', notify);
    },
  };
}

export type ReadingViewportHandle = ReturnType<typeof attach>['handle'];
type ViewportProps = { className?: string; children?: React.ReactNode; ref?: React.Ref<ReadingViewportHandle> };

function viewport(Viewport: View) {
  return function ScrollViewport({ children, ref, className }: ViewportProps) {
    const [scrollable, setScrollable] = React.useState(false);
    const policy = React.useRef<Policy>(null);
    const marker = React.useRef<HTMLTemplateElement>(null);
    const session = React.useRef<ReturnType<typeof attach> | null>(null);
    // 编译器只公开原型的 ref。用不参与布局的 slot 标记定位同一个滚动节点，
    // 子组件提交后向时间线和 IM 发布已可暂停的句柄。
    React.useLayoutEffect(() => {
      const current = attach(marker.current!.parentElement!, policy.current!, setScrollable);
      session.current = current;
      return () => { session.current = null; current.dispose(); };
    }, []);
    // 固定 React 目标拒绝在同一个根节点同时声明 scroll 和 accessible。
    React.useLayoutEffect(() => {
      const element = marker.current?.parentElement;
      if (element && policy.current && 'label' in policy.current) {
        element.setAttribute('role', 'region');
        element.setAttribute('aria-label', policy.current.label);
      }
    });
    React.useImperativeHandle(ref, () => session.current!.handle, []);
    const bind = React.useCallback((value: Policy | null) => { policy.current = value; }, []);
    const onUserScrollIntent = () => {
      const element = marker.current?.parentElement;
      if (element && element.ownerDocument.activeElement === element && element.scrollTop > 0) {
        session.current?.handle.getExposes().pauseFollowing();
      }
    };
    return <Viewport className={className} ref={bind} scrollable={scrollable} onUserScrollIntent={onUserScrollIntent}>
      {children}<template ref={marker} />
    </Viewport>;
  };
}

export const ScrollViewportY = viewport(Vertical);
export const ScrollViewportX = viewport(Horizontal);
export const ScrollViewportBoth = viewport(Both);
export const ReadingViewport = viewport(Reading);
