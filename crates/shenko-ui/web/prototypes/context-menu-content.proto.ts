import { definePrototype } from '@proto.ui/authoring';
import { setupMenuContent } from './menu-content';

export default definePrototype({
  name: 'shenko-context-menu-content',
  setup(def) {
    setupMenuContent(def, true);
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
