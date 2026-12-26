import { definePrototype } from '@proto.ui/core/authoring';

export default definePrototype({
  name: 'shenko-scroll-viewport-y',
  setup(def) {
    const props = def.props.define({ scrollable: { type: 'boolean', default: false } });
    def.view.scroll({ mode: 'vertical', preserveAnchor: false });
    def.expose.state('scrollAxes', def.derive<'vertical'>('axes', () => 'vertical'));
    return (r) => r.el('div', { tabIndex: r.get(props.scrollable) ? 0 : -1 }, [r.slot()]);
  },
});
