import { definePrototype, delay } from '@proto.ui/authoring';
import { MENU, MENU_CONTEXT } from './menu';

export default definePrototype({
  name: 'shenko-menu-root',
  setup(def) {
    def.anatomy.claim(MENU, { role: 'root' });
    const open = def.state.define<boolean>('open', { initialize: () => false });
    const x = def.state.define<number>('x', { initialize: () => 0 });
    const y = def.state.define<number>('y', { initialize: () => 0 });
    const last = def.state.define<boolean>('last', { initialize: () => false });
    const keyboard = def.state.define<boolean>('keyboard', { initialize: () => false });
    const entering = def.state.define<boolean>('entering', { initialize: () => false });
    def.context.provide(MENU_CONTEXT, (read) => ({ open: read.get(open), x: read.get(x), y: read.get(y) }));
    const show = def.action<[number, number, boolean, boolean], void>('show', (run, left, top, fromKey, fromEnd) => {
      run.set(x, left);
      run.set(y, top);
      run.set(keyboard, fromKey);
      run.set(last, fromEnd);
      run.set(entering, true);
      run.set(open, true);
    });
    // portal 完成定位才有可聚焦的行。滚动、缩放触发的后续测量不重置焦点。
    const enter = def.action('enter', (run) => {
      if (!run.get(open) || !run.get(entering)) return;
      const items = run.anatomy.order.partsOf(MENU, 'item').where('disabled', false);
      if (items.length === 0) return;
      run.set(entering, false);
      const target = run.get(last) ? items.length - 1 : 0;
      if (run.get(keyboard)) items.at(target).focusSelf({ reason: 'keyboard' });
      else items.at(target).focusSelf({ reason: 'pointer' });
    });
    const close = def.action<[boolean, boolean], void>('close', (run, restore, fromKey) => {
      if (!run.get(open)) return;
      run.set(open, false);
      run.set(entering, false);
      const triggers = run.anatomy.order.partsOf(MENU, 'trigger');
      if (!restore || triggers.length === 0) return;
      if (fromKey) triggers.at(0).focusSelf({ reason: 'keyboard' });
      else triggers.at(0).focusSelf({ reason: 'pointer' });
    });

    const buffer = def.state.define<string>('buffer', { initialize: () => '' });
    const reset = def.task('reset', { policy: 'latest' }, async (task) => {
      await task.await(delay, 400);
      task.set(buffer, '');
    });
    const search = def.action<[string, boolean, boolean], void>('search', (run, key, space, expanded) => {
      const previous = run.get(buffer);
      if (!run.get(open) || (previous === '' && space)) return;
      const items = run.anatomy.order.partsOf(MENU, 'item').where('disabled', false);
      const current = items.indexOfState('focused', true);
      if (current < 0) return;
      const query = previous + key;
      run.set(buffer, query);
      run.start(reset);
      // 编码前的小写长度决定是否包含当前行，单个 İ 也会展开为两个单元。
      const multi = previous !== '' || expanded;
      const from = multi ? current : current + 1;
      const label = items.matchPrefix('searchKey', query, from);
      const match = label >= 0 ? label : items.matchPrefix('phonetic', query, from);
      if (match >= 0) items.at(match).focusSelf({ reason: 'keyboard' });
      else if (multi) {
        const fallback = items.matchPrefix('searchKey', key, current + 1);
        const single = fallback >= 0 ? fallback : items.matchPrefix('phonetic', key, current + 1);
        if (single >= 0) {
          run.set(buffer, key);
          items.at(single).focusSelf({ reason: 'keyboard' });
        }
      }
    });
    def.expose.action('show', show);
    def.expose.action('enter', enter);
    def.expose.action('close', close);
    def.expose.action('search', search);
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
