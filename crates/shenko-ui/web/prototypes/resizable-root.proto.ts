import { definePrototype } from '@proto.ui/core/authoring';
import { RESIZABLE, SPLIT } from './resizable';

export default definePrototype({
  name: 'shenko-resizable-root',
  setup(def) {
    def.anatomy.claim(RESIZABLE, { role: 'root' });
    const props = def.props.define({
      primary: { type: 'number', default: 100 },
      minimum: { type: 'number', default: 0 },
      maximumExpanded: { type: 'number', default: 100 },
      disabled: { type: 'boolean', default: false },
      extent: { type: 'number', default: 0 },
      separatorWidth: { type: 'number', default: 0 },
    });
    def.context.provide(SPLIT, (read) => ({
      primary: read.get(props.primary),
      minimum: read.get(props.minimum),
      disabled: read.get(props.disabled),
      extent: read.get(props.extent),
      separatorWidth: read.get(props.separatorWidth),
    }));
    const sizesChange = def.expose.event<{ sizes: number[] }>('sizesChange');
    const sizesCommit = def.expose.event<{ sizes: number[] }>('sizesCommit');
    const requestSizes = def.action<[number, boolean], boolean>('requestSizes', (run, requested, commit) => {
      if (run.get(props.disabled)) return false;
      // 两栏共 100%。可行域为展开区间与折叠点 100，恰在中点时保留展开。
      const low = run.get(props.minimum);
      const high = run.get(props.maximumExpanded);
      // 与上游按距离比较的运算顺序一致，直接计算中点会在边界舍入到另一侧。
      const next = requested - high > 100 - requested ? 100
        : requested < low ? low : requested > high ? high : requested;
      if (next !== run.get(props.primary)) run.emit(sizesChange, { sizes: [next, 100 - next] });
      if (commit) run.emit(sizesCommit, { sizes: [next, 100 - next] });
      return true;
    });
    def.expose.action('requestSizes', requestSizes);
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
