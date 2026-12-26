import { asAccessible, definePrototype } from '@proto.ui/authoring';
import { MENU_GROUP } from './menu';

export default definePrototype({
  name: 'shenko-dropdown-group',
  setup(def) {
    def.anatomy.claim(MENU_GROUP, { role: 'root' });
    const a = asAccessible();
    a.role('group');
    a.relation('labelledBy', { target: { kind: 'part', family: MENU_GROUP, role: 'label', key: 'label' } });
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
