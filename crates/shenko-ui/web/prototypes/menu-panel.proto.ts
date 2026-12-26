import { asAccessible, definePrototype, tw } from '@proto.ui/authoring';
import { MENU, MENU_CONTEXT } from './menu';

// 固定的 React 目标要求定位层与可访问部件分开。
export default definePrototype({
  name: 'shenko-menu-panel',
  setup(def) {
    def.anatomy.claim(MENU, { role: 'content' });
    const menu = def.context.consume(MENU_CONTEXT);
    const open = def.derive('open', (read) => read.get(menu).open);
    const a = asAccessible();
    a.role('menu');
    a.part(MENU, { key: 'content' });
    a.state('orientation', def.derive<'vertical'>('orientation', () => 'vertical'));
    def.rule({ when: (read) => read.get(open), style: tw('animate-in') });
    def.rule({ when: (read) => !read.get(open), style: tw('animate-out') });
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
