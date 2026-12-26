import { asAccessible, definePrototype } from '@proto.ui/authoring';
import { MENU_GROUP } from './menu';

export default definePrototype({
  name: 'shenko-dropdown-label',
  setup(def) {
    def.anatomy.claim(MENU_GROUP, { role: 'label' });
    asAccessible().part(MENU_GROUP, { key: 'label' });
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
