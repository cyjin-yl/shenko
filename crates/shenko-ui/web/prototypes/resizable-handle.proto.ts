import { asAccessible, asFocusable, definePrototype, tw, type AxisSample, type KeyFacts } from '@proto.ui/core/authoring';
import { RESIZABLE, SPLIT } from './resizable';

export default definePrototype({
  name: 'shenko-resizable-handle',
  setup(def) {
    def.anatomy.claim(RESIZABLE, { role: 'handle' });
    const split = def.context.consume(SPLIT);
    const disabled = def.derive('disabled', (read) => read.get(split).disabled);
    const extent = def.derive('extent', (read) => read.get(split).extent);
    const focus = asFocusable();
    focus.configure({ disabled });
    const a = asAccessible();
    a.role('separator');
    a.name('Resize panels');
    a.state('orientation', def.derive<'vertical'>('orientation', () => 'vertical'));
    a.state('valueNow', def.derive('value', (read) => read.get(split).primary));
    a.state('valueMin', def.derive('minimum', (read) => read.get(split).minimum));
    a.state('valueMax', def.derive('maximum', () => 100));
    a.state('disabled', disabled);
    const start = def.state.define<number>('start', { initialize: () => 0 });
    const drag = def.action<[AxisSample], void>('drag', (run, sample) => {
      const layout = run.get(split);
      if (layout.disabled || layout.extent <= 0 || sample.phase === 'cancel') return;
      if (sample.phase === 'start') {
        run.set(start, layout.primary);
        return;
      }
      // 0.4 axis 按输入宿主宽度归一化。用实测分隔条宽度还原位移，再除以两栏净宽。
      const requested = run.get(start) + sample.totalX * layout.separatorWidth * 100 / layout.extent;
      const roots = run.anatomy.order.partsOf(RESIZABLE, 'root');
      if (roots.length > 0) roots.at(0).call('requestSizes', requested, sample.phase === 'end');
    });
    def.view.axis({ mode: 'horizontal', disabled, epoch: extent, contactBasis: 'cancel-on-extent-change', onSample: drag });
    const resize = def.action<[KeyFacts], void>('resize', (run, event) => {
      const layout = run.get(split);
      if (!run.get(focus.focused) || layout.disabled || event.altKey || event.ctrlKey || event.metaKey) return;
      if (event.key !== 'Home' && event.key !== 'End' && event.key !== 'ArrowLeft' && event.key !== 'ArrowRight') return;
      const step = event.shiftKey ? 10 : 1;
      const requested = event.key === 'Home' ? layout.minimum : event.key === 'End' ? 100
        : event.key === 'ArrowLeft' ? layout.primary - step : layout.primary + step;
      const roots = run.anatomy.order.partsOf(RESIZABLE, 'root');
      if (roots.length > 0) roots.at(0).call('requestSizes', requested, true);
    });
    def.event.on('key.down', resize, {
      preventDefault: (read, e) => read.get(focus.focused) && !e.altKey && !e.ctrlKey && !e.metaKey &&
        (e.key === 'Home' || e.key === 'End' || e.key === 'ArrowLeft' || e.key === 'ArrowRight'),
    });
    def.rule({ when: (read) => read.get(focus.focusVisible), style: tw('resize-focus-visible') });
    def.expose.state('focusVisible', focus.focusVisible);
    return (r) => r.el('div', { tabIndex: r.get(disabled) ? -1 : 0 }, [r.slot()]);
  },
});
