import * as React from 'react';
import {
  createWebScrollSurfaceHost, type ScrollSurfaceHostAttachment, type WebScrollSurfaceHostOptions,
} from '@proto.ui/module-scroll';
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

// view.axis 负责捕获、取消和指针所有权。将起点及相对于按下时滑块的位移还原成
// 宿主坐标，轨道内边距、抓取点、双轴交角和 RTL 均由 module-scroll 计算。
type Drag = NonNullable<ScrollThumbProps['onDrag']>;
const drags = new WeakMap<HTMLElement, Drag>();
const moveGestureHost: WebScrollSurfaceHostOptions['moveGestureHost'] = {
  attach(binding) {
    const thumb = binding.target;
    if (!(thumb instanceof HTMLElement)) throw new Error('Expected a scroll thumb');
    let start: { x: number; y: number; width: number; height: number } | undefined;
    drags.set(thumb, (event) => {
      if (event.phase === 'cancel') {
        if (start) binding.onCancel('host-cancel');
        start = undefined;
        return;
      }
      if (event.phase === 'start') {
        const { left, top, width, height } = thumb.getBoundingClientRect();
        start = { x: left + event.ratioX * width, y: top + event.ratioY * height, width, height };
      }
      if (!start) return;
      const totalDelta = { x: event.totalX * start.width, y: event.totalY * start.height };
      const sample = {
        input: 'unknown' as const, timestamp: performance.now(), totalDelta,
        position: { x: start.x + totalDelta.x, y: start.y + totalDelta.y },
        delta: { x: event.deltaX * start.width, y: event.deltaY * start.height },
      };
      if (event.phase === 'start') {
        if (binding.shouldStart?.(sample) === false) start = undefined;
        else binding.onStart(sample);
      } else if (event.phase === 'end') {
        start = undefined;
        binding.onEnd(sample);
      } else binding.onMove(sample);
    });
    return {
      update(next) { binding = next; },
      dispose() {
        drags.delete(thumb);
        if (start) binding.onCancel('disposed');
      },
    };
  },
};

export function ScrollThumb({ children, ...props }: Omit<ScrollThumbProps, 'onDrag'>) {
  const marker = React.useRef<HTMLTemplateElement>(null);
  return <Thumb {...props} onDrag={event => {
    const thumb = marker.current?.parentElement;
    if (thumb) drags.get(thumb)?.(event);
  }}>{children}<template ref={marker} /></Thumb>;
}

type Facts = Parameters<ScrollSurfaceHostAttachment['onFacts']>[0];
type View = typeof Vertical | typeof Horizontal | typeof Both | typeof Reading;

type Policy = React.ComponentRef<typeof Vertical> | React.ComponentRef<typeof Horizontal>
  | React.ComponentRef<typeof Both> | React.ComponentRef<typeof Reading>;

function attach(viewport: HTMLElement, policy: Policy, setScrollable: (value: boolean) => void) {
  const root = viewport.parentElement!;
  const controls = Array.from(root.querySelectorAll<HTMLElement>(':scope > :is(.sk-track-horizontal, .sk-track-vertical)'), track => ({
    trackTarget: track,
    thumbTarget: track.querySelector(':scope > .sk-native-thumb'),
    getAxis: () => track.classList.contains('sk-track-horizontal') ? 'horizontal' as const : 'vertical' as const,
  }));
  let facts: Facts;
  let scrollable = false;
  const listeners = new Set<() => void>();
  const notify = () => listeners.forEach(changed => changed());
  function observe<T>(read: (value: Facts) => T) {
    return {
      get: () => read(facts),
      subscribe(listener: (event: { type: 'next'; prev: T; next: T }) => void) {
        let previous = read(facts);
        const changed = () => {
          const next = read(facts);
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
  const axes = policy.scrollAxes;
  const connection: ScrollSurfaceHostAttachment = {
    config: {
      axes, projection: 'composed',
      endFollow: 'endFollow' in policy ? { mode: policy.endFollow, axis: policy.scrollAxes } : { mode: 'off' },
      anchor: { mode: 'anchor' in policy ? policy.anchor : 'off' },
    },
    projection: 'composed', composedChrome: { scope: root, controls },
    onFacts(next) {
      facts = next;
      const { horizontal: x, vertical: y } = next;
      const enabled = (axes !== 'vertical' && (x.canScrollBefore || x.canScrollAfter))
        || (axes !== 'horizontal' && (y.canScrollBefore || y.canScrollAfter));
      if (enabled !== scrollable) {
        scrollable = enabled;
        setScrollable(enabled);
      }
      viewport.toggleAttribute('data-scrolling', next.scrolling);
      notify();
    },
  };
  const lease = createWebScrollSurfaceHost(viewport, { moveGestureHost }).attach(connection);
  viewport.addEventListener('focus', notify);
  viewport.addEventListener('blur', notify);
  const exposed = {
    focused: observe(() => viewport.matches(':focus')),
    focusVisible: observe(() => viewport.matches(':focus-visible')),
    scrollAxes: observe(value => value.axes),
    scrolling: observe(value => value.scrolling),
    scrollProjection: observe(value => value.projection),
    scrollXPosition: observe(value => value.horizontal.position),
    scrollXVisibleRatio: observe(value => value.horizontal.visibleRatio),
    canScrollLeft: observe(value => value.horizontal.canScrollBefore),
    canScrollRight: observe(value => value.horizontal.canScrollAfter),
    scrollYPosition: observe(value => value.vertical.position),
    scrollYVisibleRatio: observe(value => value.vertical.visibleRatio),
    canScrollUp: observe(value => value.vertical.canScrollBefore),
    canScrollDown: observe(value => value.vertical.canScrollAfter),
    following: observe(value => value.endFollow.state),
    requestStatus: observe(value => value.endFollow.requestStatus),
    atEnd: observe(value => value.vertical.atEnd),
    pauseFollowing: () => lease.pauseFollowing?.()
      ? { kind: 'dispatched' } as const : { kind: 'rejected', reason: 'unavailable' } as const,
    jumpToEnd: () => lease.request({ kind: 'to-end', axis: 'vertical' }),
  };
  return {
    handle: { getExposes: () => exposed, update: () => lease.update(connection) },
    dispose() {
      listeners.clear();
      viewport.removeEventListener('focus', notify);
      viewport.removeEventListener('blur', notify);
      lease.dispose();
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
    // 在子组件提交后接入宿主，再向时间线和 IM 发布已可暂停的句柄。
    React.useLayoutEffect(() => {
      const current = attach(marker.current!.parentElement!, policy.current!, setScrollable);
      session.current = current;
      return () => { session.current = null; current.dispose(); };
    }, []);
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
