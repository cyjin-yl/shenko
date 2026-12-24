import { definePrototype, tw } from '@proto.ui/core/authoring';

/**
 * One IM message bubble. It owns only the geometry and the side it sits on:
 * `side` is `self` (the viewer's side of this thread) or `other`, `tail` marks
 * the last bubble of a run, and `tone` is `plain`, `steer` or `pending`. The
 * message itself is the caller's children.
 */
export default definePrototype({
  name: 'shenko-message-bubble',
  setup(def) {
    const props = def.props.define({
      side: { type: 'enum', options: ['self', 'other'] as const, default: 'other' },
      tail: { type: 'boolean', default: false },
      tone: { type: 'enum', options: ['plain', 'steer', 'pending'] as const, default: 'plain' },
    });
    def.rule({ when: () => true, style: tw('shenko-bubble') });
    def.rule({ when: (read) => read.get(props.side) === 'self', style: tw('shenko-bubble-self') });
    def.rule({ when: (read) => read.get(props.tail), style: tw('shenko-bubble-tail') });
    def.rule({ when: (read) => read.get(props.tone) === 'steer', style: tw('shenko-bubble-steer') });
    def.rule({ when: (read) => read.get(props.tone) === 'pending', style: tw('shenko-bubble-pending') });
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
