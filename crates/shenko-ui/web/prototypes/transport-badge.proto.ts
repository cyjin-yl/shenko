import { definePrototype, tw } from '@proto.ui/core/authoring';

/** The transport status chip. The caller gives the label as children and decides the tone. */
export default definePrototype({
  name: 'shenko-transport-status',
  setup(def) {
    const props = def.props.define({
      tone: {
        type: 'enum',
        options: ['online', 'connecting', 'reconnecting', 'offline', 'local'] as const,
        default: 'offline',
      },
    });
    def.rule({ when: () => true, style: tw('shenko-status-chip') });
    def.rule({ when: (read) => read.get(props.tone) === 'online', style: tw('shenko-status-online') });
    def.rule({ when: (read) => read.get(props.tone) === 'connecting', style: tw('shenko-status-connecting') });
    def.rule({ when: (read) => read.get(props.tone) === 'reconnecting', style: tw('shenko-status-reconnecting') });
    def.rule({ when: (read) => read.get(props.tone) === 'local', style: tw('shenko-status-local') });
    return (r) => r.el('span', {}, [r.el('i', { style: tw('shenko-status-dot') }), r.slot()]);
  },
});
