import { definePrototype, tw } from '@proto.ui/core/authoring';
import { asToggle } from '@proto.ui/prototypes-base/toggle/proto';

/** A two-state icon control. The upstream base owns the pressed state. */
export default definePrototype({
  name: 'shenko-toggle',
  setup(def) {
    const { active } = asToggle();
    def.rule({ when: () => true, style: tw('sk-toggle') });
    def.rule({ when: (read) => read.get(active), style: tw('is-active') });
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
