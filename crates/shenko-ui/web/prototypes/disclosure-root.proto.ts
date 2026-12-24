import { definePrototype, tw } from '@proto.ui/core/authoring';
import { asCollapsibleRoot } from '@proto.ui/prototypes-base/collapsible';

/** A disclosure: one line that opens to show more. `kind` names the list it belongs to. */
export default definePrototype({
  name: 'shenko-disclosure-root',
  setup(def) {
    asCollapsibleRoot();
    const props = def.props.define({
      kind: { type: 'enum', options: ['work-row', 'identity', 'facts', 'section'] as const, default: 'work-row' },
    });
    def.rule({ when: (read) => read.get(props.kind) === 'identity', style: tw('identity') });
    def.rule({ when: (read) => read.get(props.kind) === 'facts', style: tw('inspector-disclosure') });
    def.rule({ when: (read) => read.get(props.kind) === 'section', style: tw('disclosure') });
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
