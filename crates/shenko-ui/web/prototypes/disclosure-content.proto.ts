import { definePrototype, tw } from '@proto.ui/core/authoring';
import { asCollapsibleContent } from '@proto.ui/prototypes-base/collapsible';

/** What a disclosure shows while it is open. */
export default definePrototype({
  name: 'shenko-disclosure-content',
  setup(def) {
    asCollapsibleContent();
    const props = def.props.define({
      kind: { type: 'enum', options: ['work-row', 'identity', 'facts', 'section'] as const, default: 'work-row' },
    });
    def.rule({ when: (read) => read.get(props.kind) === 'work-row', style: tw('work-row-body') });
    def.rule({ when: (read) => read.get(props.kind) === 'identity', style: tw('identity-body') });
    def.rule({ when: (read) => read.get(props.kind) === 'facts', style: tw('inspector-disclosure-body') });
    def.rule({ when: (read) => read.get(props.kind) === 'section', style: tw('disclosure-body') });
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
