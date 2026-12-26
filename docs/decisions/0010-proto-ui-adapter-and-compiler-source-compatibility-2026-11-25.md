# 0010 继续使用 Adapter；上游 compiler 须原样编译这些源文件

2026-11-25 的决定保留为历史依据。2026-12-24 和 2026-12-26 的 owner 决定已取代 §1 的过渡目标。§2 同源限制的调整见文末。本文补充 [0008 §1](0008-files-encounters-attachments-2026-11-19.md#1-界面proto-ui-compiler-与-imessage-质感) 与 [web-interface §6](../specs/web-interface.md)，不减损既有义务。

## 来源（逐字）

> 先继续adapter吧但要求对方的编译器能原样编译我们走adapter的文件并规定好他们compiler的linting规范

这句话答复两个问题。背景是上游 Proto-UI 准备推倒重写 compiler（[#1809](https://github.com/Proto-UI/Proto-UI/issues/1809)），[#1915](https://github.com/Proto-UI/Proto-UI/pull/1915) 删除旧实现、提交 0.4 规格。两个问题是：已采用的 family 现在是否切到编译产物；Shenko 自有的 Prototype 在旧 compiler 删除后怎么办。

## 1 Shenko 继续经 Adapter 运行

**决定。**
- 已采用的上游 family 继续经运行时 Adapter 执行，现阶段不切换到旧 compiler 的产物。
- 当 pin 越过旧 compiler 的删除点时，Shenko 自有的 Prototype（`transport-badge`、`message-bubble`）也改为经 Adapter 运行，不为保留编译而停止跟进上游。

**可观察效果。**
- 构建清单如实标明每个 Prototype 走 Adapter 还是编译产物。
- 0008 §1 以编译为目标的意图不变。切换的条件见下一节：上游新 compiler 能原样编译这些文件，并通过行为比对。

## 2 对上游的要求：原样编译，并有明确的 lint 规范

**原样编译。** Shenko 经 Adapter 运行的文件，上游新 compiler 必须能**不经修改**地编译。“同一文件”指同一份源文件同时满足两点：
- Adapter 能运行它；
- compiler 能编译它，且两者行为一致。

不得另写一份“可编译版本”，也不得要求 Shenko 改写。如果新语言判定某处写法不合法，由上游修改它自己的官方源文件，让 Adapter 与 compiler 读取同一份新文件；Shenko 自有文件需要改动时，规则必须提供自动修复。

**文件范围。** 统计基于上游 main `67fd94f5`：
- 16 个已采用 shadcn family 的源文件，及其传递依赖的 base 源文件：共 204 个文件，其中 98 个 `.proto.ts`，18,483 行；
- 加上 Shenko 自有的 2 个 Prototype。

**lint 规范。** 上游需要提供一份版本化的 lint 规范，让作者在编辑时就知道一个文件能否编译。要点：
- **与 compiler 同源：** lint 由 compiler 前端的同一份分析产生，不另维护一张准入表。
- **区分作者错误与 compiler 欠账：**
  - 只有违反语言定义的写法（`source-invalid`）是作者错误；
  - compiler 或后端尚未实现的合法写法，是上游自己的工作项，不能报成作者错误。
- **规则可追溯：** 每条规则有稳定 ID、对应的合同条款、正反例；机械性问题附自动修复。
- **CI 门禁：** 官方库与登记的消费方文件集合（包括 Shenko 的这一份）必须 lint 通过并能编译，回退会被 CI 阻止。

## 实现状态

- 本文写成时，Shenko 的 pin 是 `710a90df`，早于旧 compiler 的删除，两个自有 Prototype 仍由旧 compiler 编译。
- 要求已提交到上游 [#1915 的评论](https://github.com/Proto-UI/Proto-UI/pull/1915#issuecomment-7170144913)，附 `proto-lint/v1` 规则草案、19 处首处阻塞的分类，以及建议写进合同的三项。上游尚未答复。
- 2026-12-02：pin 前移到 `206da75b`（#2179 合入后的 main），越过了旧 compiler 的删除点。按 §1，两个自有 Prototype 改经 Adapter 运行；`web/compiler.mjs` 已删除，构建清单记 `compiler.status: not_used`，CI 的独立重建核对这一点。78 项 Web 测试通过，桌面与手机布局在 Chromium 中查看过。新 compiler 是否能原样编译这些文件，尚未测量。见 [升级记录](../evidence/proto-ui-mainline-206da75-20261202.md)。
- 2026-12-24：owner 新的决定取代 §1 中自有 Prototype 经 adapter 的部分。原话：“宝宝我们的组件也应该改写成0.4 author api的proto ts形式并且走proto compiler了”，“如果我们是react写的就react吧”。Shenko 自有控件改用 0.4 author API 编写，并由 pin 里的 compiler 编译成 React；已采用而上游尚不能完整编译的 family 仍经 adapter。§2 对上游的要求不变。现行规则与实测见 [web-interface §6](../specs/web-interface.md#6-compiler-mode)。
- 2026-12-26，owner 要求「对对 全部用 proto-ui 0.4 alpha 的 compiler 来！」。以整组预编译为目标，继续遵守 §2 的同源及行为要求。

## 4 2026-12-26 编译实测

Crater 用 Node 24.22.1、pnpm 10.32.1、固定提交 `f947e99011c27538c52c9c0e695da574ff7b63d3` 的 42 包公共闭包和 `packages/app/src/cli-entry.mjs build` 实测 React 目标。原有 16 个编译入口之外，26 个 shadcn 部件和 4 个本地视口中，9 个成功，21 个报 `source-invalid`。多导出文件按 `export` 指定各部件，四个本地文件与产品使用同一份源。

| 家族 | 原样编译通过 | 阻塞部件及代表诊断 |
|---|---|---|
| Tabs | Root、List | shadcn Trigger 在 `tabs/trigger.proto.ts:23` 读取不存在的 `stateHandles`，报 `PUI_TYPESCRIPT_2339`。改用官方 Base Trigger 后三个部件共用同一组 `TABS_FAMILY` 和 `TABS_AUTHORING_CONTEXT`，均能编译。 |
| ScrollArea | Root、Scrollbar、Thumb | Viewport 和三个本地轴向变体在 Base `scroll-area/viewport.proto.ts:13` 的 anatomy 声明报 `PUI_TYPESCRIPT_2345`。 |
| MessageScroller | 无 | Root、Viewport 和本地 ReadingViewport 在 Base `message-scroller/message-scroller.proto.ts:32` 报 `PUI_TYPESCRIPT_2345`。 |
| Resizable | 无 | Root、Panel、Handle 在 Base `resizable/model.ts:104` 报 `PUI_COMPOSITE_MUTATION`。 |
| Tree | 无 | Root、Item、Group 在 Base `tree/tree.proto.ts:158` 报 `PUI_COMPOSITE_OPERATOR_EQUALITY`。 |
| ContextMenu | 无 | Root、Trigger、Content、Item 在 Base `behaviors/use-typeahead-navigation.ts:35` 报 `PUI_TEXT_API`。 |
| Dropdown | Trigger、Group、Label、Separator | Root、Content、Item 同样在 `use-typeahead-navigation.ts:35` 报 `PUI_TEXT_API`。 |

最终 19 个编译入口中 7 个来自 Shenko、12 个来自上游。后六组仍用 Adapter，保证每组上下文与公开 ref 完整。`reading-viewport` 继续关闭通用锚点，由 Proto-UI 维护跟随状态和租约，Shenko 保留持久化条目键与选区偏移。升级 pin 时重测以上入口和交互。

## 5 2026-12-26 原生 0.4 移植

协调员授权按家族放开 §2 的同源限制。固定 §4 的提交和锁摘要，允许 Shenko 在 `web/prototypes` 下用 `@proto.ui/core/authoring` 新建 `.proto.ts`，逐族替换旧实现。迁移要保留应用实际使用的交互、可访问关系和公开接口，分别核对编译输入、独立重建、Chromium 行为与截图。同一家族整体切换，未迁移的家族仍逐一登记。

只修复旧语法不足以完成迁移。固定版本 `packages/compiler/src/producer.ts` 要求 `definePrototype` 解析到 `@proto.ui/core/authoring`，否则报 `PUI_COMPILER_MISSING [producer/authoring-origin]`。隔离副本中修正首批诊断后，Resizable 三个入口与四个视口到达这条拒绝规则。Tree 在更早阶段还会遇到旧 Toggle 读取 `stateHandles` 的类型错误。生产构建不修改 vendor。

移植后共有 25 个编译入口，其中 13 个由 Shenko 编写，12 个来自上游。ScrollArea、MessageScroller、ContextMenu 和 Dropdown 仍使用 Adapter。

### Tree

`tree-root.proto.ts`、`tree-item.proto.ts`、`tree-group.proto.ts` 共用 `tree.ts` 的 family 和 context。以下为固定提交上的行为和样式来源。

| 源文件 | SHA-256 |
|---|---|
| `packages/prototypes/base/src/tree/tree.proto.ts` | `86c6b6de37613c5203e5ff316e5eb0caddd6c5eca279a1fc1a79d55ba9b670d4` |
| `packages/prototypes/base/src/tree/model.ts` | `cfd7f7e76d0fd32416dd7ee9f9a2270b8e2d378822f7e5955b6bed7c9a130818` |
| `packages/prototypes/shadcn/src/tree/tree.proto.ts` | `7e22e308f45fcebb8aaa00ddbaebbd618326ad39ad7212318e3a87ba7c6dfbb9` |

`matchPrefix` 会经 `foldText` 去除音标。Tree 把可见项标签与当前索引交给宿主按原有 `toLowerCase().startsWith()` 比较，再由编译组件定位。宿主补齐 `aria-posinset`、`aria-setsize` 与分支独有的 `aria-expanded`，后者在 0.4 中只能声明为布尔值，叶项须省略。

### Resizable

`resizable-root.proto.ts`、`resizable-panel.proto.ts`、`resizable-handle.proto.ts` 用 `resizable.ts` 的同一个 family 和 context 处理 Inspector 的水平双栏。固定上游的对应源文件如下。

| 源文件 | SHA-256 |
|---|---|
| `packages/prototypes/base/src/resizable/resizable.proto.ts` | `596bd262a9abde77cd4b30a712abde72031574366206ed58d2f5e4d9d73bce66` |
| `packages/prototypes/base/src/resizable/model.ts` | `2e63e74b7101966b64c98e302f30ae9207f1cdf34ccb739483fc5d28842aac3e` |
| `packages/prototypes/shadcn/src/resizable/resizable.proto.ts` | `373fe76305173b5a0745d82de7e3c6ab6491e64174f608ffe7122dbea8d0d312` |

左栏常驻，右栏可收至零。两个展开区间的交集与折叠点构成可行位置，恰好等距时选展开位置。固定版本的 Web 编译目标要求 `view.axis` 的输入和测量属于同一个部件。Handle 用实测宽度把 `totalX` 还原为 CSS px，再按两栏净宽换算百分比。净宽作为 `epoch`，分隔条自身尺寸变化由 `cancel-on-extent-change` 处理。取消不发布 `sizesCommit`。Handle 直接接收禁用状态、净宽和分隔条宽度。刷新时 Root 可能先释放上下文，Handle 在失焦清理时仍可从自身属性读取轴输入所需的状态。按钮内嵌套的 `requestSizes` 入队后保留焦点交还意图，宽度偏好仍只在对应的提交事件中保存。
