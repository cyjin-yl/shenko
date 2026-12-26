import { asAccessible, asFocusable, asTrigger, definePrototype, type KeyFacts, type PressCommitFacts } from '@proto.ui/authoring';
import { MENU, MENU_CONTEXT } from './menu';

export default definePrototype({
  name: 'shenko-dropdown-trigger',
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
    const props = def.props.define({ a11yLabel: { type: 'string', default: '' } });
    a.role('button');
    a.name(props.a11yLabel);
    asTrigger();
    def.event.on('press.commit', def.action<[PressCommitFacts], void>('toggle', (run, event) => {
      const roots = run.anatomy.order.partsOf(MENU, 'root');
      if (roots.length === 0) return;
      if (run.get(menu).open && event.key === '') roots.at(0).call('close', false, false);
      else roots.at(0).call('show', 0, 0, event.key !== '', false);
    }));
    def.event.on('key.down', def.action<[KeyFacts], void>('arrow', (run, event) => {
      if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return;
      const roots = run.anatomy.order.partsOf(MENU, 'root');
      if (roots.length > 0) roots.at(0).call('show', 0, 0, true, event.key === 'ArrowUp');
    }), {
      preventDefault: (read, e) => read.get(focus.focused) && (e.key === 'ArrowDown' || e.key === 'ArrowUp' || e.key === ' '),
    });
    return (r) => r.el('div', { tabIndex: 0 }, [r.slot()]);
  },
});
