import { definePrototype } from '@proto.ui/core/authoring';
import { RESIZABLE, SPLIT } from './resizable';

export default definePrototype({
  name: 'shenko-resizable-panel',
  setup(def) {
    def.anatomy.claim(RESIZABLE, { role: 'panel' });
    const props = def.props.define({ index: { type: 'number', default: 0 } });
    const split = def.context.consume(SPLIT);
    const size = def.derive('size', (read) => {
      const primary = read.get(split).primary;
      return read.get(props.index) === 0 ? primary : 100 - primary;
    });
    def.expose.state('size', size);
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
