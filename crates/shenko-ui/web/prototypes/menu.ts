import { createAnatomyFamily, createContextKey } from '@proto.ui/authoring';

// 画板的 Dropdown 嵌在 ContextMenu 的 Trigger 内。每个 Root 单独拥有一组部件。
export const MENU = createAnatomyFamily('shenko-widget-menu', {
  roles: {
    root: { actions: {
      show: ['number', 'number', 'boolean', 'boolean'], enter: [], close: ['boolean', 'boolean'],
      search: ['string', 'boolean', 'boolean'],
    } },
    trigger: { focusSelf: true },
    layer: {},
    content: {},
    item: { states: { focused: 'boolean', disabled: 'boolean', searchKey: 'string', phonetic: 'string' }, focusSelf: true },
  },
  cardinality: {
    root: { min: 1, max: 1 }, trigger: { min: 1, max: 1 }, layer: { min: 1, max: 1 }, content: { min: 1, max: 1 }, item: { min: 0, max: '*' },
  },
  relations: [
    { kind: 'contains', parent: 'root', child: 'trigger' },
    { kind: 'contains', parent: 'root', child: 'layer' },
    { kind: 'contains', parent: 'layer', child: 'content' },
    { kind: 'contains', parent: 'content', child: 'item' },
  ],
});
export const MENU_CONTEXT = createContextKey<{ open: boolean; x: number; y: number }>('shenko-widget-menu');
export const MENU_GROUP = createAnatomyFamily('shenko-dropdown-group', {
  roles: { root: {}, label: {} },
  cardinality: { root: { min: 1, max: 1 }, label: { min: 1, max: 1 } },
  relations: [{ kind: 'contains', parent: 'root', child: 'label' }],
});
