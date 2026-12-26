import { definePrototype } from '@proto.ui/authoring';
import { setupMenuContent } from './menu-content';

export default definePrototype({
  name: 'shenko-dropdown-content',
  setup(def) {
    setupMenuContent(def, false);
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
