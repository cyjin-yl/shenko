import { defineAsHook, definePrototype } from '@proto.ui/core';
import { asScrollSurface } from '@proto.ui/hooks';
import {
  shadcnMessageScrollerViewport,
  type ShadcnMessageScrollerViewportProps,
  type MessageScrollerViewportExposes,
} from '@proto.ui/prototypes-shadcn/message-scroller';

// Proto-UI 管理跟随与暂停。回填和内容延迟挂载时，仅由 Shenko 按持久化键恢复阅读锚点。
const asMessageViewport = defineAsHook(shadcnMessageScrollerViewport);
export default definePrototype<ShadcnMessageScrollerViewportProps, MessageScrollerViewportExposes>({
  name: 'shenko-reading-viewport',
  modules: asMessageViewport.modules,
  setup() {
    const inherited = asMessageViewport();
    asScrollSurface().configure({ anchor: { mode: 'off' }, projection: 'composed' });
    return inherited.render;
  },
});
