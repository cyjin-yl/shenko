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
    const measure = () => {
      const range = Math.max(0, viewport[extent] - viewport[size]);
      const style = getComputedStyle(track);
      const inset = parseFloat(x ? style.paddingLeft : style.paddingTop);
      const available = Math.max(0, track[size] - inset - parseFloat(x ? style.paddingRight : style.paddingBottom));
      const length = Math.min(available, Math.max(18, available * viewport[size] / (viewport[extent] || 1)));
      const rtl = x && getComputedStyle(viewport).direction === 'rtl';
      return { range, inset, length, travel: available - length, rtl };
    };
    let start: { pointer: number; length: number; grip: number } | undefined;
    drags.set(thumb, event => {
      if (event.phase === 'start') {
        const box = thumb.getBoundingClientRect();
        const length = box[dimension];
        const grip = x ? event.ratioX : event.ratioY;
        start = { pointer: (x ? box.left : box.top) + grip * length, length, grip };
      } else if (start && event.phase !== 'cancel') {
        // 输入位移基于按下时的尺寸。内容可在两次采样之间增长，按当前轨道和抓取点重新定位。
        const { range, inset, length, travel, rtl } = measure();
        const box = track.getBoundingClientRect();
        const pointer = start.pointer + (x ? event.totalX : event.totalY) * start.length;
        const left = pointer - (x ? box.left : box.top) - inset - start.grip * length;
        if (travel > 0) viewport[offset] = (rtl ? left - travel : left) * range / travel;
      }
      if (event.phase === 'cancel' || event.phase === 'end') start = undefined;
    });
    return { thumb, track, update() {
      const { range, length, travel, rtl } = measure();
      track.style.visibility = range > 0 ? 'visible' : 'hidden';
      if (range <= 0) return;
      const position = Math.max(0, Math.min(1, (rtl ? -1 : 1) * viewport[offset] / range));
      const delta = travel * position * (rtl ? -1 : 1);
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
  // 浏览器会合并同一帧的滚动通知。只认最近一次程序写入后实际落到的位置，
  // 后续手势改变了位置时仍按用户滚动处理。内容增长会改变底部，不能用它识别写入。
  let writtenTop: number | undefined;
  function programmatic(method: HTMLElement['scrollTo']): HTMLElement['scrollTo'] {
    return (leftOrOptions?: number | ScrollToOptions, top?: number) => {
      const before = viewport.scrollTop;
      if (typeof leftOrOptions === 'number') method(leftOrOptions, top!);
      else method(leftOrOptions);
      if (reading && viewport.scrollTop !== before) writtenTop = viewport.scrollTop;
    };
  }
  const scrollTo = programmatic(viewport.scrollTo.bind(viewport));
  const scrollBy = programmatic(viewport.scrollBy.bind(viewport));
  const jumpToEnd = () => {
    if (reading) following = 'following';
    scrollTo({ top: viewport.scrollHeight });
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
    if (reading && viewport.scrollTop !== writtenTop) following = atEnd() ? 'following' : 'paused';
    writtenTop = undefined;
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
    scrollTo, scrollBy,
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
