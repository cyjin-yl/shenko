import { asAccessible, definePrototype } from '@proto.ui/core/authoring';
import { TREE } from './tree';

export default definePrototype({
  name: 'shenko-tree-group',
  setup(def) {
    def.anatomy.claim(TREE, { role: 'group' });
    const props = def.props.define({
      nodeKey: { type: 'string', default: '' },
      hidden: { type: 'boolean', default: false },
    });
    const a = asAccessible();
    a.part(TREE, { key: props.nodeKey });
    a.relation('labelledBy', { target: { kind: 'part', family: TREE, role: 'item', key: props.nodeKey } });
    a.role('group');
    a.state('hidden', props.hidden);
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
