import { asAccessible, asFocusable, asTrigger, definePrototype, tw, type KeyFacts, type PointerFacts, type PressCommitFacts } from '@proto.ui/authoring';
import { MENU, MENU_CONTEXT } from './menu';

export default definePrototype({
  name: 'shenko-menu-item',
  setup(def) {
    def.anatomy.claim(MENU, { role: 'item' });
    const menu = def.context.consume(MENU_CONTEXT);
    const props = def.props.define({
      value: { type: 'string', default: '' },
      disabled: { type: 'boolean', default: false },
      phonetic: { type: 'string', default: '' },
      searchKey: { type: 'string', default: '' },
    });
    asTrigger();
    const focus = asFocusable();
    focus.configure({ disabled: props.disabled });
    const select = def.expose.event<{ value: string; reason: string }>('select');
    const printable = def.expose.event<{ key: string }>('printable');
    const commit = def.action<[PressCommitFacts], void>('commit', (run, event) => {
      if (run.get(props.disabled) || !run.get(menu).open) return;
      const keyboard = event.key !== '';
      run.emit(select, { value: run.get(props.value), reason: keyboard ? 'keyboard' : 'pointer' });
      const roots = run.anatomy.order.partsOf(MENU, 'root');
      if (roots.length > 0) roots.at(0).call('close', run.get(focus.focused), keyboard);
    });
    const move = def.action<[KeyFacts], void>('move', (run, event) => {
      if (run.get(props.disabled) || !run.get(menu).open || !run.get(focus.focused)) return;
      if (event.key === 'Tab') {
        run.anatomy.order.partsOf(MENU, 'root').at(0).call('close', false, true);
        return;
      }
      if (event.altKey || event.metaKey || event.ctrlKey) return;
      if (event.key !== 'ArrowDown' && event.key !== 'ArrowUp' && event.key !== 'Home' && event.key !== 'End') {
        run.emit(printable, { key: event.key });
        return;
      }
      const items = run.anatomy.order.partsOf(MENU, 'item').where('disabled', false);
      const index = items.indexOfState('focused', true);
      const next = event.key === 'Home' ? 0 : event.key === 'End' ? items.length - 1
        : items.step(index, event.key === 'ArrowDown' ? 1 : -1, false);
      if (next >= 0) items.at(next).focusSelf({ reason: 'keyboard' });
    });
    def.event.on('key.down', move, {
      preventDefault: (read, e) => read.get(focus.focused) && !e.altKey && !e.ctrlKey && !e.metaKey &&
        (e.key === 'ArrowUp' || e.key === 'ArrowDown' || e.key === 'Home' || e.key === 'End' || e.key === ' '),
    });
    def.event.on('press.commit', commit);
    def.event.on('pointer.move', def.action<[PointerFacts], void>('hover', (run, event) => {
      if (!run.get(props.disabled) && run.get(menu).open && event.pointerType === 'mouse' && event.pointerButtons === 'none') {
        run.focusSelf({ reason: 'pointer', preventScroll: true });
      }
    }));
    const search = def.action<[string, boolean, boolean], void>('search', (run, key, space, expanded) => {
      const roots = run.anatomy.order.partsOf(MENU, 'root');
      if (roots.length > 0) roots.at(0).call('search', key, space, expanded);
    });
    def.expose.action('search', search);
    def.expose.state('disabled', props.disabled);
    def.expose.state('phonetic', props.phonetic);
    def.expose.state('searchKey', props.searchKey);
    def.expose.state('focused', focus.focused);
    def.expose.method('focusSelf', focus.focusSelf);
    const a = asAccessible();
    a.role('menuitem');
    a.nameFromContent();
    a.state('disabled', props.disabled);
    def.rule({ when: (read) => read.get(focus.focused), style: tw('widget-menu-focused') });
    return (r) => r.el('div', { tabIndex: -1 }, [r.slot()]);
  },
});
