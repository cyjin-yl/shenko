import { asAccessible, asFocusable, definePrototype, tw } from '@proto.ui/authoring';
import { MENU, MENU_CONTEXT } from './menu';

export default definePrototype({
  name: 'shenko-context-menu-trigger',
  setup(def) {
    def.anatomy.claim(MENU, { role: 'trigger' });
    const menu = def.context.consume(MENU_CONTEXT);
    const focus = asFocusable();
    def.expose.method('focusSelf', focus.focusSelf);
    const a = asAccessible();
    a.state('disabled', def.derive('disabled', () => false));
    a.state('expanded', def.derive('expanded', (read) => read.get(menu).open));
    a.state('hasPopup', def.derive<'menu'>('hasPopup', () => 'menu'));
    a.relation('controls', { target: { kind: 'part', family: MENU, role: 'content', key: 'content' } });
    a.role('group');
    a.nameFromContent();
    const showAt = def.action<[number, number, boolean], void>('showAt', (run, x, y, keyboard) => {
      const roots = run.anatomy.order.partsOf(MENU, 'root');
      if (roots.length > 0) roots.at(0).call('show', x, y, keyboard, false);
    });
    def.expose.action('showAt', showAt);
    return (r) => r.el('div', { tabIndex: 0, style: tw('select-none') }, [r.slot()]);
  },
});
