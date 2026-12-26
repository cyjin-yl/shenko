import { defineAsHook, definePrototype } from '@proto.ui/core';
import { asScrollSurface } from '@proto.ui/hooks';
import { shadcnScrollAreaViewport } from '@proto.ui/prototypes-shadcn/scroll-area';

const asScrollViewport = defineAsHook(shadcnScrollAreaViewport);
export default definePrototype({
  name: 'shenko-scroll-viewport-x',
  modules: asScrollViewport.modules,
  setup() {
    const inherited = asScrollViewport();
    asScrollSurface().configure({ axes: 'horizontal', projection: 'composed' });
    return inherited.render;
  },
});
