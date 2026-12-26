import { createContextKey, definePrototype, tw } from '@proto.ui/core/authoring';

export const MESSAGES = createContextKey<{ label: string; newContentCount: number }>('shenko-messages');

export default definePrototype({
  name: 'shenko-message-root',
  setup(def) {
    const props = def.props.define({
      a11yLabel: { type: 'string', default: 'Messages' },
      newContentCount: { type: 'number', default: 0 },
    });
    def.context.provide(MESSAGES, (read) => ({
      label: read.get(props.a11yLabel), newContentCount: read.get(props.newContentCount),
    }));
    return (r) => r.el('div', { style: tw('sk-message-root') }, [r.slot()]);
  },
});
