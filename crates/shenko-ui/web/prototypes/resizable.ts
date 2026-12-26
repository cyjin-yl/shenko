import { createAnatomyFamily, createContextKey } from '@proto.ui/core/authoring';

export const RESIZABLE = createAnatomyFamily('shenko-resizable', {
  roles: {
    root: { actions: { requestSizes: ['number', 'boolean'] } },
    panel: {},
    handle: {},
  },
  cardinality: { root: { min: 1, max: 1 }, panel: { min: 2, max: 2 }, handle: { min: 1, max: 1 } },
  relations: [
    { kind: 'contains', parent: 'root', child: 'panel' },
    { kind: 'contains', parent: 'root', child: 'handle' },
  ],
});

export const SPLIT = createContextKey<{
  primary: number;
  minimum: number;
  disabled: boolean;
  extent: number;
  separatorWidth: number;
}>('shenko-resizable');
