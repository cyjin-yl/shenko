import { createAnatomyFamily, createContextKey } from '@proto.ui/core/authoring';

export const TREE = createAnatomyFamily('shenko-tree', {
  roles: {
    root: { actions: { activate: ['string'], setActive: ['string'], requestExpanded: ['string', 'boolean'] } },
    item: {
      states: { nodeKey: 'string', parentKey: 'string', textValue: 'string', hidden: 'boolean', branch: 'boolean',
        visibleAncestor: 'string', focused: 'boolean' },
      focusSelf: true,
    },
    group: {},
  },
  cardinality: { root: { min: 1, max: 1 }, item: { min: 0, max: '*' }, group: { min: 0, max: '*' } },
  relations: [
    { kind: 'contains', parent: 'root', child: 'item' },
    { kind: 'contains', parent: 'root', child: 'group' },
  ],
});
export const TREE_CONTEXT = createContextKey<{ active: string; value: string }>('shenko-tree');
