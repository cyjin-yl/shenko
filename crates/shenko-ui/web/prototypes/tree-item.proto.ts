import { asAccessible, asFocusable, asTrigger, definePrototype, type KeyFacts } from '@proto.ui/core/authoring';
import { TREE, TREE_CONTEXT } from './tree';

export default definePrototype({
  name: 'shenko-tree-item',
  setup(def) {
    def.anatomy.claim(TREE, { role: 'item' });
    const props = def.props.define({
      nodeKey: { type: 'string', default: '' },
      parentKey: { type: 'string', default: '' },
      relationshipKey: { type: 'string', default: '' },
      textValue: { type: 'string', default: '' },
      level: { type: 'number', default: 1 },
      branch: { type: 'boolean', default: false },
      expanded: { type: 'boolean', default: false },
      hidden: { type: 'boolean', default: false },
    });
    const tree = def.context.consume(TREE_CONTEXT);
    const selected = def.derive('selected', (read) => !read.get(props.hidden) && read.get(tree).value === read.get(props.nodeKey));
    const active = def.derive('active', (read) => !read.get(props.hidden) && read.get(tree).active === read.get(props.nodeKey));
    asTrigger();
    const focus = asFocusable();
    focus.configure({ disabled: props.hidden });
    def.observe(focus.focused, def.action('onFocus', (run) => {
      if (!run.get(focus.focused) || run.get(props.hidden)) return;
      const roots = run.anatomy.order.partsOf(TREE, 'root');
      if (roots.length > 0) roots.at(0).call('setActive', run.get(props.nodeKey));
    }));
    const activate = def.action('activate', (run) => {
      if (run.get(props.hidden)) return;
      const roots = run.anatomy.order.partsOf(TREE, 'root');
      if (roots.length > 0) roots.at(0).call('activate', run.get(props.nodeKey));
    });
    const navigate = def.expose.event<{ key: string }>('navigate');
    const search = def.expose.event<{ key: string; index: number; labels: readonly string[] }>('search');
    const focusAt = def.action<[number], void>('focusAt', (run, index) => {
      const items = run.anatomy.order.partsOf(TREE, 'item').where('hidden', false);
      if (index >= 0 && index < items.length) items.at(index).focusSelf({ reason: 'keyboard' });
    });
    const move = def.action<[KeyFacts], void>('move', (run, event) => {
      if (run.get(props.hidden) || !run.get(focus.focused) || event.altKey || event.ctrlKey || event.metaKey) return;
      const items = run.anatomy.order.partsOf(TREE, 'item').where('hidden', false);
      const key = run.get(props.nodeKey);
      const index = items.indexOfState('nodeKey', key);
      if (index < 0) return;
      const forward = event.key === 'ArrowRight';
      const backward = event.key === 'ArrowLeft';
      if ((forward || backward) && run.get(props.branch) && run.get(props.expanded) !== forward) {
        const roots = run.anatomy.order.partsOf(TREE, 'root');
        if (roots.length > 0) roots.at(0).call('requestExpanded', key, forward);
        return;
      }
      if (!forward && !backward && event.key !== 'ArrowDown' && event.key !== 'ArrowUp' && event.key !== 'Home' && event.key !== 'End') {
        if (event.key !== ' ' && event.key !== 'Enter') run.emit(search, { key: event.key, index, labels: items.values('textValue') });
        return;
      }
      const target = forward ? items.indexOfState('parentKey', key)
        : backward ? items.indexOfState('nodeKey', run.get(props.parentKey))
        : event.key === 'Home' ? 0 : event.key === 'End' ? items.length - 1
        : event.key === 'ArrowDown' ? index + 1 : index - 1;
      if (target >= 0 && target < items.length) {
        if (event.key === 'ArrowDown' || event.key === 'ArrowUp') run.emit(navigate, { key: event.key });
        items.at(target).focusSelf({ reason: 'keyboard' });
      }
    });
    def.event.on('press.commit', activate);
    // 与固定上游一致，左右键即使没有可达的父子项也由 Tree 消费。
    def.event.on('key.down', move, {
      preventDefault: (read, e) => read.get(focus.focused) && !e.ctrlKey && !e.metaKey && !e.altKey &&
        (e.key === ' ' || e.key === 'ArrowLeft' || e.key === 'ArrowRight' || e.key === 'Home' || e.key === 'End'),
    });
    const a = asAccessible();
    a.part(TREE, { key: props.relationshipKey });
    a.relation('controls', { target: { kind: 'part', family: TREE, role: 'group', key: props.relationshipKey } });
    a.role('treeitem');
    a.nameFromContent();
    a.state('selected', selected);
    a.state('level', props.level);
    a.state('hidden', props.hidden);
    a.action('activate', activate);
    def.expose.state('focused', focus.focused);
    def.expose.state('hidden', props.hidden);
    def.expose.state('nodeKey', props.nodeKey);
    def.expose.state('parentKey', props.parentKey);
    def.expose.state('branch', props.branch);
    def.expose.state('textValue', props.textValue);
    def.expose.action('focusAt', focusAt);
    def.expose.method('focusSelf', focus.focusSelf);
    return (r) => r.el('div', { tabIndex: r.get(active) ? 0 : -1 }, [r.slot()]);
  },
});
