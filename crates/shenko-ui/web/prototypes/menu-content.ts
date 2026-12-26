import { type Definition, type DismissReason, type PositionSample } from '@proto.ui/authoring';
import { MENU, MENU_CONTEXT } from './menu';

export function setupMenuContent(def: Definition, atPoint: boolean) {
  def.anatomy.claim(MENU, { role: 'layer' });
  const menu = def.context.consume(MENU_CONTEXT);
  const open = def.derive('open', (read) => read.get(menu).open);
  const availableHeight = def.state.define<number>('availableHeight', { initialize: () => 0 });
  const flipped = def.state.define<boolean>('flipped', { initialize: () => false });
  const onSample = def.action<[PositionSample], void>('positioned', (run, sample) => {
    if (!sample.anchored) return;
    run.set(availableHeight, sample.availableHeight);
    // 指针右边放不下时，按上游顺序先翻到左侧，再交给定位层夹紧。
    // start 被夹紧时右边界就是视口边界，end 时可由指针和左边界还原宽度。
    const point = run.get(menu).x;
    if (sample.align === 'start' && point > sample.x && point >= sample.availableWidth - sample.x) {
      run.set(flipped, true);
    } else if (sample.align === 'end' && point - sample.x <= sample.availableWidth - point) {
      run.set(flipped, false);
    }
    const roots = run.anatomy.order.partsOf(MENU, 'root');
    if (roots.length > 0) roots.at(0).call('enter');
  });
  def.expose.state('availableHeight', availableHeight);
  def.view.overlay({ open, portal: true, family: MENU, trigger: 'trigger' });
  if (atPoint) {
    const align = def.derive('pointAlign', (read) => read.get(flipped) ? 'end' : 'start');
    const x = def.derive('x', (read) => read.get(menu).x);
    const y = def.derive('y', (read) => read.get(menu).y);
    def.view.positioning({ x, y, strategy: 'fixed', placement: 'bottom', align, avoidCollisions: true, collisionPadding: 0, onSample });
  } else {
    const props = def.props.define({
      align: { type: 'enum', options: ['start', 'center', 'end'], default: 'center' },
      sideOffset: { type: 'number', default: 4 },
    });
    def.view.positioning({ strategy: 'fixed', placement: 'bottom', align: props.align, sideOffset: props.sideOffset, avoidCollisions: true, collisionPadding: 0, onSample });
  }
  def.view.boundary({
    closeOnEscape: true, closeOnOutsidePress: true, closeOnFocusOutside: false,
    onDismiss: def.action<[DismissReason], void>('dismiss', (run, reason) => {
      const roots = run.anatomy.order.partsOf(MENU, 'root');
      if (roots.length > 0) roots.at(0).call('close', reason === 'escape', true);
    }),
  });
  def.view.focusScope({ entry: 'manual', restore: 'none' });
  def.view.presence({ present: open, mode: 'transition', duration: 100 });
}
