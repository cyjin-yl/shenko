import { asAccessible, definePrototype, list } from '@proto.ui/core/authoring';
import { TREE, TREE_CONTEXT } from './tree';

export default definePrototype({
  name: 'shenko-tree-root',
  setup(def) {
    def.anatomy.claim(TREE, { role: 'root' });
    const props = def.props.define({
      a11yLabel: { type: 'string', default: 'Tree' },
      value: { type: 'string', default: '' },
      expandedKeys: { type: 'string-list', default: [] },
      visibleKeys: { type: 'string-list', default: [] },
      firstKey: { type: 'string', default: '' },
      invalid: { type: 'boolean', default: false },
    });
    const active = def.state.define<string>('active', { initialize: (read) => read.get(props.firstKey) });
    const previousParent = def.state.define<string>('previousParent', { initialize: () => '' });
    const valueChange = def.expose.event<{ value: string }>('valueChange');
    const expandedChange = def.expose.event<{ expandedKeys: string[] }>('expandedChange');
    def.context.provide(TREE_CONTEXT, (read) => ({ active: read.get(active), value: read.get(props.value) }));
    const reconcile = def.action('reconcile', (run) => {
      const items = run.anatomy.order.partsOf(TREE, 'item');
      const current = items.where('nodeKey', run.get(active));
      const visible = run.get(props.visibleKeys);
      if (list.contains(visible, run.get(active))) {
        if (current.length === 1) run.set(previousParent, current.at(0).get('parentKey'));
        return;
      }
      // 隐藏时退到最近可见祖先。记录已删除时仍可沿用上次的父项。
      const ancestor = current.length === 1 ? current.at(0).get('visibleAncestor') : run.get(previousParent);
      const next = list.contains(visible, ancestor) ? ancestor : run.get(props.firstKey);
      run.set(active, next);
      const target = items.where('nodeKey', next);
      if (next !== '' && target.length === 1 && current.length === 1 && current.at(0).get('focused')) {
        target.at(0).focusSelf({ reason: 'programmatic' });
      }
    });
    def.observe([props.visibleKeys, props.firstKey], reconcile);
    const setActive = def.action<[string], void>('setActive', (run, key) => {
      if (!list.contains(run.get(props.visibleKeys), key)) return;
      const items = run.anatomy.order.partsOf(TREE, 'item').where('nodeKey', key);
      if (items.length === 1) run.set(previousParent, items.at(0).get('parentKey'));
      run.set(active, key);
    });
    const activate = def.action<[string], void>('activate', (run, key) => {
      if (run.get(props.invalid) || !list.contains(run.get(props.visibleKeys), key)) return;
      run.set(active, key);
      if (key !== run.get(props.value)) run.emit(valueChange, { value: key });
    });
    const requestExpanded = def.action<[string, boolean], boolean>('requestExpanded', (run, key, open) => {
      const items = run.anatomy.order.partsOf(TREE, 'item').where('nodeKey', key);
      const keys = run.get(props.expandedKeys);
      if (run.get(props.invalid) || items.length !== 1 || !items.at(0).get('branch') || list.contains(keys, key) === open) return false;
      run.emit(expandedChange, { expandedKeys: open ? list.append(keys, key) : list.without(keys, key) });
      return true;
    });
    const a = asAccessible();
    a.role('tree');
    a.name(props.a11yLabel);
    a.state('invalid', props.invalid);
    def.expose.state('expandedKeys', props.expandedKeys);
    def.expose.action('setActive', setActive);
    def.expose.action('activate', activate);
    def.expose.action('requestExpanded', requestExpanded);
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
