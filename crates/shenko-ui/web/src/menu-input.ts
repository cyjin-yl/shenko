// 0.4 的 PointerFacts 只含设备类型和按键状态。宿主把原生事件转换为视口坐标，
// 菜单的开关、焦点、碰撞处理和选择由编译部件负责。
export function bindContextMenuInput(target: HTMLElement, show: (x: number, y: number, keyboard: boolean) => void) {
  const doc = target.ownerDocument;
  const life = new AbortController();
  const { signal } = life;
  const capture = { signal, capture: true };
  let contact: { id: number; x: number; y: number } | undefined;
  let suppress: { id: number | null; click: boolean; context: boolean } | undefined;
  let hold: number | undefined;
  let expiry: number | undefined;
  function cancel() {
    clearTimeout(hold);
    contact = undefined;
  }
  function reset() {
    cancel();
    clearTimeout(expiry);
    suppress = undefined;
  }
  function expire() {
    clearTimeout(expiry);
    expiry = window.setTimeout(() => { suppress = undefined; }, 800);
  }
  function openContact(point: NonNullable<typeof contact>) {
    cancel();
    if (!target.isConnected) return;
    // 把本次接触从嵌套按钮交给上下文触发器。按钮收到 lostpointercapture
    // 或目标外的 pointerup 后正常取消按压，不会提交第二个菜单。
    target.setPointerCapture(point.id);
    show(point.x, point.y, false);
    suppress = { id: point.id, click: true, context: true };
  }
  doc.addEventListener('pointerdown', reset, capture);
  target.addEventListener('pointerdown', (e) => {
    if (!e.isPrimary || e.button !== 0 || (e.pointerType !== 'touch' && e.pointerType !== 'pen')) return;
    const point = { id: e.pointerId, x: e.clientX, y: e.clientY };
    contact = point;
    hold = window.setTimeout(() => openContact(point), 600);
  }, { signal });
  doc.addEventListener('pointermove', (e) => {
    if (contact?.id === e.pointerId && Math.hypot(e.clientX - contact.x, e.clientY - contact.y) > 10) cancel();
  }, capture);
  function release(e: PointerEvent) {
    if (contact?.id === e.pointerId) cancel();
    if (suppress?.id === e.pointerId) {
      if (e.type === 'pointercancel') reset();
      else expire();
    }
  }
  doc.addEventListener('pointerup', release, capture);
  doc.addEventListener('pointercancel', release, capture);
  doc.addEventListener('scroll', reset, capture);
  doc.addEventListener('visibilitychange', () => { if (doc.hidden) reset(); }, { signal });
  doc.defaultView?.addEventListener('blur', reset, { signal });
  function keyboard() {
    const bounds = target.getBoundingClientRect();
    // 卡片可比视口更高。定位层按锚点计算上下可用高度，先收回屏幕外的坐标。
    const { clientWidth, clientHeight } = doc.documentElement;
    show(Math.max(0, Math.min(bounds.left, clientWidth)), Math.max(0, Math.min(bounds.bottom, clientHeight)), true);
  }
  target.addEventListener('keydown', (e) => {
    if (e.defaultPrevented || e.repeat || !(e.key === 'ContextMenu' || (e.shiftKey && e.key === 'F10'))) return;
    reset();
    keyboard();
    e.preventDefault();
    suppress = { id: null, click: false, context: true };
    expire();
  }, { signal });
  target.addEventListener('contextmenu', (e) => {
    if (e.defaultPrevented) return;
    e.preventDefault();
    if (suppress?.context) suppress.context = false;
    else if (contact) openContact(contact);
    else if (e.button === 0 && e.clientX === 0 && e.clientY === 0) keyboard();
    else show(e.clientX, e.clientY, false);
  }, { signal });
  target.addEventListener('click', (e) => {
    if (!suppress?.click || e.button !== 0 || e.detail === 0) return;
    suppress.click = false;
    e.preventDefault();
    e.stopImmediatePropagation();
  }, capture);
  return () => { reset(); life.abort(); };
}

// 先按原语义对完整 label 或单键做 Unicode 小写转换。每个 UTF-16 单元占四位，
// 匹配器只会读到 0–9、a–f，无法折叠音标，也不会把空白或组合字符丢掉。
export function menuSearchKey(value: string) {
  const lower = value.toLowerCase();
  let key = '';
  for (let i = 0; i < lower.length; i++) key += lower.charCodeAt(i).toString(16).padStart(4, '0');
  return key;
}
