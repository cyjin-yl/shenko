import { definePrototype, tw } from '@proto.ui/core/authoring';
import { asCollapsibleTrigger } from '@proto.ui/prototypes-base/collapsible';

/** The line of a disclosure that is pressed. */
export default definePrototype({
  name: 'shenko-disclosure-trigger',
  setup(def) {
    asCollapsibleTrigger();
    const props = def.props.define({
      kind: { type: 'enum', options: ['work-row', 'identity', 'facts', 'section'] as const, default: 'work-row' },
    });
    def.rule({ when: (read) => read.get(props.kind) === 'work-row', style: tw('work-row-trigger') });
    def.rule({ when: (read) => read.get(props.kind) === 'identity', style: tw('identity-trigger') });
    def.rule({ when: (read) => read.get(props.kind) === 'facts', style: tw('inspector-disclosure-trigger') });
    def.rule({ when: (read) => read.get(props.kind) === 'section', style: tw('disclosure-trigger') });
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
