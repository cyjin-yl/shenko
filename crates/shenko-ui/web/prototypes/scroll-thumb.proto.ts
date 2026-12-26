import { definePrototype, tw, type AxisSample } from '@proto.ui/core/authoring';

export default definePrototype({
  name: 'shenko-scroll-thumb',
  setup(def) {
    const drag = def.expose.event<AxisSample>('drag');
    // 按住滑块时保留键盘焦点和选区。
    def.event.on('pointer.down', def.action('retainFocus', () => {}), { preventDefault: () => true });
    // 由宿主按实际滚动方向处理 RTL，输入只报告指针在物理坐标中的位移。
    def.view.axis({
      mode: 'both', direction: 'ltr', activation: 'immediate',
      onSample: def.action<[AxisSample], void>('move', (run, sample) => run.emit(drag, sample)),
    });
    return (r) => r.el('div', { style: tw('sk-native-thumb') }, [r.slot()]);
  },
});
