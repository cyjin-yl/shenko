import { asAccessible, definePrototype } from '@proto.ui/authoring';


export default definePrototype({
  name: 'shenko-dropdown-separator',
  setup(def) {
    const a = asAccessible();
    a.role('separator');
    a.state('orientation', def.derive<'horizontal'>('orientation', () => 'horizontal'));
    return (r) => r.el('div', {}, []);
  },
});
