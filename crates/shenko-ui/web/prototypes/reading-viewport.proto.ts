import { definePrototype, type KeyFacts } from '@proto.ui/core/authoring';
import { MESSAGES } from './message-root.proto';

export default definePrototype({
  name: 'shenko-reading-viewport',
  setup(def) {
    const props = def.props.define({ scrollable: { type: 'boolean', default: false } });
    const messages = def.context.consume(MESSAGES);
    def.expose.state('label', def.derive('label', (read) => read.get(messages).label));
    // 键盘平滑翻页的首帧可能仍在贴底阈值内，先撤销待执行的跟随，再让浏览器翻页。
    const intent = def.expose.event<void>('userScrollIntent');
    def.event.on('key.down', def.action<[KeyFacts], void>('readHistory', (run, key) => {
      if (key.altKey || key.metaKey || key.ctrlKey) return;
      if (key.key === 'ArrowUp' || key.key === 'PageUp' || key.key === 'Home' || (key.shiftKey && key.key === ' ')) {
        run.emit(intent, undefined);
      }
    }));
    def.view.scroll({ mode: 'vertical', preserveAnchor: false });
    def.expose.state('scrollAxes', def.derive<'vertical'>('axes', () => 'vertical'));
    def.expose.state('endFollow', def.derive<'while-at-end'>('follow', () => 'while-at-end'));
    def.expose.state('anchor', def.derive<'off'>('anchorMode', () => 'off'));
    return (r) => r.el('div', { tabIndex: r.get(props.scrollable) ? 0 : -1 }, [r.slot()]);
  },
});
