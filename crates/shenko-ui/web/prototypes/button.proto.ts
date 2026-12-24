import { definePrototype, tw } from '@proto.ui/core/authoring';
import { asButton } from '@proto.ui/prototypes-base/button/proto';

/**
 * The one button of the shell. The upstream base owns press, focus, keyboard
 * and the accessible name; this file owns only which Shenko styles apply.
 * `place` names the few positions whose geometry differs.
 */
export default definePrototype({
  name: 'shenko-button',
  setup(def) {
    asButton();
    const props = def.props.define({
      variant: { type: 'enum', options: ['default', 'secondary', 'outline', 'ghost'] as const, default: 'ghost' },
      size: { type: 'enum', options: ['default', 'sm', 'icon'] as const, default: 'sm' },
      place: {
        type: 'enum',
        options: ['inline', 'send', 'open-dir', 'pane-collapse', 'pane-close', 'pane-restore', 'open-thread', 'card-close'] as const,
        default: 'inline',
      },
    });
    def.rule({ when: () => true, style: tw('sk-button') });
    def.rule({ when: (read) => read.get(props.variant) === 'default', style: tw('sk-button-default') });
    def.rule({ when: (read) => read.get(props.variant) === 'secondary', style: tw('sk-button-secondary') });
    def.rule({ when: (read) => read.get(props.variant) === 'outline', style: tw('sk-button-outline') });
    def.rule({ when: (read) => read.get(props.variant) === 'ghost', style: tw('sk-button-ghost') });
    def.rule({ when: (read) => read.get(props.size) === 'default', style: tw('sk-button-regular') });
    def.rule({ when: (read) => read.get(props.size) === 'sm', style: tw('sk-button-sm') });
    def.rule({ when: (read) => read.get(props.size) === 'icon', style: tw('sk-button-icon') });
    def.rule({ when: (read) => read.get(props.place) === 'send', style: tw('send') });
    def.rule({ when: (read) => read.get(props.place) === 'open-dir', style: tw('files-open-dir') });
    def.rule({ when: (read) => read.get(props.place) === 'pane-collapse', style: tw('inspector-collapse') });
    def.rule({ when: (read) => read.get(props.place) === 'pane-close', style: tw('inspector-close') });
    def.rule({ when: (read) => read.get(props.place) === 'pane-restore', style: tw('inspector-restore') });
    def.rule({ when: (read) => read.get(props.place) === 'open-thread', style: tw('inspector-open-thread') });
    def.rule({ when: (read) => read.get(props.place) === 'card-close', style: tw('card-close') });
    return (r) => r.el('div', {}, [r.slot()]);
  },
});
