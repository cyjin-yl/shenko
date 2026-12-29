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

整合后共有 43 个编译入口，其中 29 个由 Shenko 编写，14 个来自上游。浏览器依赖图禁止引入 Adapter、runtime 和旧版 Base、shadcn 组件。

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

### Playground 的 ContextMenu 和 Dropdown

`playground-widgets.tsx` 使用四个 ContextMenu 部件和七个 Dropdown 部件。两个菜单共用 `menu-root`、`menu-item` 和 `menu-panel`，各自实例隔离。固定编译器的 `SURFACE_ROOT` 不允许定位层同时声明 `accessible` 或 `style-rule`，因此两个 Content 用外层处理 portal、碰撞和关闭边界，内层 MenuPanel 声明菜单角色、方向、关联与进入退出样式。两组 Trigger 分别接收上下文意图和常规按压。Dropdown 的尺寸分组使用独立的 Group 与 Label 关系。应用没有子菜单、受控打开状态或公开菜单 ref 调用。

固定包没有独立发布 `@proto.ui/authoring`。菜单使用这一导入名，原型项目的 `paths` 直接指向同一固定编译器的 `prelude/authoring.d.ts`，与 `@proto.ui/core/authoring` 解析到同一声明，满足 `producer/authoring-origin`。不改上游源码，不引入运行时模块。

0.4 的 `PointerFacts` 不含坐标和指针编号。`menu-input.ts` 把右键、键盘与触摸或笔的长按转换为坐标和输入来源，保留 600 ms 长按、10 px 移动容差及释放后 800 ms 的兼容事件抑制。编译组件决定菜单开关、首尾焦点、方向键、选择、焦点交还、定位和关闭。指针靠右时先翻到左侧，再限制在视口内。

原型中的 `toLowerCase()` 会报 `proto/typescript-capability`。直接用 `matchPrefix` 搜索标签会经 `foldText` 去音标。宿主按原规则将整条标签和每个输入键分别小写化，再逐 UTF-16 单元编码成四位十六进制，保留组合字符、空白和音标差异。定长编码保持前缀关系，匹配器的规范化不会改变编码后的字符。编译 Root 按当前顺序回绕查找，多单元查询包含当前项，失败时再试末键，`latest` 任务从最后一次有效键入起计 400 ms 清空缓冲。

以下是 §4 固定提交上的行为与样式来源。路径相对 `packages/`。

| 源文件 | SHA-256 |
|---|---|
| `prototypes/base/src/behaviors/use-typeahead-navigation.ts` | `14f64a6337046da2d55b1180d4735127681b76a0c4f89b814f31b62651c4db06` |
| `modules/positioning/src/web/context-menu-input-host.ts` | `fed21b4bfcb84ee8fce071c9424f3aba66a368c6f8db384635fc0e63d83a5adb` |
| `prototypes/base/src/context-menu/root.proto.ts` | `dcdbf29a528372e3fb4569ded600d5bc02874b65edcb6c39c399c9eb9d4e09d3` |
| `prototypes/base/src/context-menu/trigger.proto.ts` | `f87f2684557d4c9cbcc41282ebe9765e2adc40be2b6473e4ee7bf7f213eedec7` |
| `prototypes/base/src/context-menu/content.proto.ts` | `cc51e7c998c4c9f41a361d7d36f961176260594d806330f93002c0f3c1281fc9` |
| `prototypes/base/src/context-menu/item.proto.ts` | `26d9781b7c489a60548c25e20aa5cb9409c88ed5b876bfe68bc4459b6c2aa575` |
| `prototypes/base/src/dropdown/root.proto.ts` | `e8ac11b43b7ceb2e1e42127974ca7d7f031fee3fc3dbe9ebf522188f38bef452` |
| `prototypes/base/src/dropdown/trigger.proto.ts` | `8a1a5e926b4b1e9c9ac1638eff838ca12c4a6eafd904350eece1ebe6e2e5d789` |
| `prototypes/base/src/dropdown/content.proto.ts` | `72f432eee06b72194fc05a82e46d9cb1f93025c72e553ed09496bc511b41c1e7` |
| `prototypes/base/src/dropdown/item.proto.ts` | `cc8113d4c45401bcd3e29f9df55fb56f474a7a58a4c269997a0c63e191e8dbfa` |
| `prototypes/base/src/dropdown/group.proto.ts` | `364ab1487b7ea897872668da37b0e765687a3bb7565408e5331f534e7afa4b27` |
| `prototypes/base/src/dropdown/label.proto.ts` | `69b92d8e7133a5c98bc8f0df3f0f201a0eb3dbe15ae79dd17dd28f956833a52f` |
| `prototypes/base/src/dropdown/separator.proto.ts` | `5a703ed0158acf206d1d708d0517eaf46b1a326c0c19348a29c0ba05ccb4900a` |
| `prototypes/shadcn/src/dropdown/visual.ts` | `793766dbff896071fdd189755f7efcc4f644142048c2da7060e8350eb29fd2b4` |
| `prototypes/shadcn/src/dropdown/trigger.proto.ts` | `49f4963e60324d8705c09212cfde62bb764c58e1effb2d2604d2a96e3bd6114f` |

## 6 2026-12-27 adapter 剩余清单盘点

§5 之后没有任何家族再走 `createReactAdapter` 运行时解释：11 个原始家族和 §5 之后新增的家族全部是固定 0.4 编译器的产物。本次盘点在 `origin/main` 上逐项核对，剩余清单为空。

证据（路径相对仓库根）：

- `crates/shenko-ui/web/upstream-pin.json`：`compiler.status` 为 `compiled`，`adopted_families` 为 `[]`，`adapted_variants` 为 `{}`，`compiled_families` 共 17 族，`own_prototypes` 29 项、`upstream_prototypes` 14 项。
- `scripts/ci/web_assets.py:270`：清单与 pin 必须同时满足 `adopted_families == []`、`adapted_variants == {}`、`realisation.adapter == []`，否则报 `All Proto-UI families must be compiled without the runtime adapter`。
- `crates/shenko-ui/web/build.mjs:207`：发布打包时对整张浏览器图（含应用包装、分块与间接依赖）断言零 `packages/adapters`、`packages/runtime`、`@proto.ui/adapter-*` 与 `@proto.ui/runtime` 输入；`build.mjs:216` 另禁旧版 `packages/prototypes/(base|shadcn)/dist` 组件入口；`build.mjs:203` 禁绕过公共包导出的上游源码；`build.mjs:220` 要求每个 pinned Prototype 都以 `generated/prototypes/<Component>.ts` 进入打包。
- `crates/shenko-ui/web/src/ui-kit.tsx`：宿主包装只从 `../generated/prototypes/*` 导入编译产物，没有任何 adapter 导入。

`@proto.ui/adapter-react` 仍列在 `pin.packages`：它是 `scripts/ci/web_assets.py:190` 复核的三个公共入口之一（`prepare()` 要求恰好这三个），只表示包被链接并被复核，不表示任何家族在浏览器里使用它。

没有受上游 0.4 编译器硬限制阻塞的家族。§4 记录的四个上游问题在 §5 均已由宿主侧桥接解决：`proto/typescript-capability`（`toLowerCase`）在 `menu-input.ts` 走宿主编码；`SURFACE_ROOT` 不允许定位层同时声明 `accessible` 或 `style-rule` 时由外层 Content 处理 portal、碰撞与关闭边界；`@proto.ui/authoring` 未独立发布时原型项目的 `paths` 指向同一固定编译器的 `prelude/authoring.d.ts`；`PointerFacts` 不含坐标与指针编号时由 `menu-input.ts` 转换。

`crates/shenko-ui/web/tests/adapter-ban.test.mjs` 在 `pnpm run test` 阶段用与发布相同的 esbuild 设置打包真实入口 `src/main.tsx`，把上述四条发布期断言前移到测试期：浏览器图零 adapter 与 runtime 输入、零旧版原型 dist、每个 pinned Prototype 都出现为 `generated/prototypes/<Component>.ts` 且不导入 `@proto.ui/core` 或 `@proto.ui/hooks`、源码只导入白名单入口，并核对 pin 与已提交静态清单一致。

遗留注释（非本次改动，属聊天页所有者）：`crates/shenko-ui/web/src/im.tsx:54` 仍称 `message-bubble` 经 adapter 运行，实际该组件已是编译产物。

## 7 2026-12-29 固定提交上的上游遗留项复核

§6 的结论是「没有家族被 0.4 编译阻塞」。本节记录**行为级**的上游限制：它们不阻塞编译，只影响运行时行为或成本，因此没有诊断码可等，只能靠固定提交上的文件行号追踪。固定上游为 `Proto-UI/Proto-UI` 的 `f947e99011c27538c52c9c0e695da574ff7b63d3`（`crates/shenko-ui/web/upstream-pin.json` 的 `commit`，`migrated_from` 为 `206da75b4772e676dde10ac4f171ce66b628afcf`）；模块版本 `0.4.0-alpha.0`，`@proto.ui/compiler` 是 workspace 内部私有包、不带版本号并要求 Node ≥ 24。上游包路径相对 `crates/shenko-ui/web/node_modules/@proto.ui/`，仓库内路径相对仓库根。

### 7.1 #711 反馈一（编译控件不在 adapter 焦点范围）—— 前提已不成立

零 adapter 前提下该反馈不适用。

- `crates/shenko-ui/web/build.mjs:207` 对整张浏览器图断言零 adapter 与 runtime 输入，`:216` 禁旧版原型 dist 入口，`:220` 要求每个 pinned Prototype 以 `generated/prototypes/<Component>.ts` 进入打包；`crates/shenko-ui/web/tests/adapter-ban.test.mjs` 在 `pnpm run test` 阶段复跑同样断言。
- 63 个生成文件只从 18 个 `@proto.ui/compiler/support/*` 共享入口导入，`@proto.ui/core` 与 `@proto.ui/hooks` 的导入为 0。
- 编译产物的根元素是普通 DOM 元素，焦点由浏览器处理：Button 的根是带 `role="button"` 与 `tabIndex`（禁用时 `-1`）的 `<div>`（`generated/prototypes/Button.ts:283`、`:293`、`:294`），宿主的 `onFocus`/`onBlur` 拿到真实元素；键盘激活由 a11y 模块接管（`:296` 的 `data-pui-a11y-actions: "activate"`）。

### 7.2 #711 反馈二（className 未转发）—— 已在固定 0.4 修复

`props.className` 参与根元素类名拼接（`generated/prototypes/Button.ts:285`）。宿主侧因此不需要类名桥接，`crates/shenko-ui/web/src/ui-kit.tsx` 只在需要可访问名称时包一层 sr-only 文本（`:302`、`:355`）。

### 7.3 #711 反馈三（commitRender 每次提交都测量几何）—— 仍在

- 调用点：10 个生成文件各调用一次 `$geometry.commitRender(...)`，即 `ContextMenuContent.ts`、`DisclosureContent.ts`、`DropdownContent.ts`、`LiquidGlassButton.ts`、`ReadingViewport.ts`、`ResizableHandle.ts`、`ScrollThumb.ts`、`ScrollViewportBoth.ts`、`ScrollViewportX.ts`、`ScrollViewportY.ts`（例：`generated/prototypes/ResizableHandle.ts:198`），都从共享入口 `import { ViewGeometry } from "@proto.ui/compiler/support/view-geometry"`（例：`ResizableHandle.ts:11`、`ScrollThumb.ts:6`）。
- 链路（源码 `module-positioning/src/web/view-geometry.ts`）：`commitRender` `:87`；`sameInputs` 未变时只不递增修订号（`:92`、`:93`），仍然进入 `#commit` `:216` → `#measure` `:223`/`:226` → `root.getBoundingClientRect()` `:230` 与 `root.getClientRects()` `:231`。ResizeObserver 回调（`:118`、`:132`）经 `#remeasure` `:139` 再次进入 `#measure` `:146`。
- 发布包同构：`module-positioning/dist/web/view-geometry.js:64`、`:72`、`:73`、`:191`、`:198`、`:200`、`:204`、`:205`。
- 影响：每次 React 提交对每个带几何的部件强制一次同步布局读。这 10 个部件位于菜单与浮层、滚动视口、阅读视口和 Inspector 分隔条，不在聊天消息热路径。
- 解除条件：上游提供「inputs 未变且无 ResizeObserver 信号时跳过测量」的实现。宿主不改固定包，Shenko 侧没有 workaround；升级 pin 时用上面 10 个导入点复核。

### 7.4 宿主属性不透传 —— 仍在，宿主侧桥接已就位

- 63 个生成文件没有任何宿主属性展开通道（`hostProps`、`hostAttrs`、`restProps`、`...rest`、`...props`、`forwardProps` 全部零命中）。根元素只写 Prototype 声明或模块发布的属性（`generated/prototypes/Button.ts:283`–`:297`）；`aria-label` 只来自 a11y 发布（例：`generated/prototypes/ShadcnInputRoot.ts:542`）；`data-*` 只有 `data-pui-a11y-actions` 一种。
- 现状桥接：`crates/shenko-ui/web/src/ui-kit.tsx:302`、`:355` 用 sr-only 文本提供可访问名称。
- 解除条件：上游提供 host 属性转发通道后，删除 sr-only 桥接并补回归测试。

### 7.5 #294 Item 8（toggle-group 超线性挂载）—— 上游已在 0.4 落地共享读取

- 上游已把「一次通知共享一次读取」落地：`module-anatomy/src/impl.ts:343` 的 `sharedOrderObservers` 为每个 family 与 root 保留一个观察者（`:1055`、`:1060`），通知时只创建一份 `OrderNotificationReads`（`:1074`）并分发给全部监听者（`:1076`）；逐监听者路径复用同一份 reads（`:977`、`:979`、`:980`）。reads 持有成对比较缓存、按 role 的轨迹与比较纪元（类型 `:115`–`:120`，创建 `:963`–`:968`，清理 `:125`–`:129`），排序在 `sortClaims` `:1190` 中复用已观察到的比较；顺序变化用元素级签名比较（`emitOrderChangeIfNeeded` `:1122`、`:1129`，`computeOrderSignature` `:1163`），未变化不派发（`:1151`、`:1159`）。
- 旧的 `__collectionItem` 通道在固定包中已不存在（全包零命中）。collection 现在把 `readPosition()` 与 `buildSnapshot(meta)` 分成两个入口（`module-collection/src/types.ts:40`–`:45`；`module-collection/src/create.ts:50`、`:51`）；`buildItemSnapshot` 仍把 position 并入快照（`create.ts:128`），`readItemPosition` 仍自行读一次域（`create.ts:105`）。
- Shenko 侧：63 个生成文件没有任何 collection 调用，因此「编译拓扑仍在 meta key 上暴露完整快照」这条跟进项对本仓库不适用；零 adapter 使「每个 owner 一个 parent-getter 闭包」的放大器同样不适用。
- 未复核：固定包的 `module-anatomy/test` 只有 7 个 `*.test.ts`（另有 `contract/` 与 `utils/`），没有 `order-pass-cost.test.ts`；本仓库也没有挂载成本基准，50/100/150/300 项的挂载耗时需要 Node 24 通道实测。

### 7.6 本次未复核（需要 Node 24 通道）

Dialog 与 Sheet 的关闭动作接线、ScrollArea 与 Dialog 的嵌套滚动锁、未挂载 provider 时的 context 行为、props 变化后的重渲染，本次只做静态核对：25 个生成文件通过 `useRequiredContext` 或 `useOptionalContext` 读取 context，6 个 context 模块为 `COLLAPSIBLE_CONTEXT-f923f854.ts`、`MENU_CONTEXT-1e6f0dd1.ts`、`SCROLL_AREA_CONTEXT-12aff337.ts`、`TABS_AUTHORING_CONTEXT-a08b966f.ts`、`TOGGLE_GROUP_CONTEXT-987e74fd.ts`、`TREE_CONTEXT-0aaa21b5.ts`。没有跑浏览器行为测试。

### 7.7 #335 与 #295 的现状

- #335 记录为无法稳定复现。当前 pin 下 17 族全部编译、零 adapter，并有构建期（`build.mjs:207`、`:216`、`:220`）与测试期（`tests/adapter-ban.test.mjs`）双重断言；若复现需要浏览器版本与最小复现。
- #295 的 compiler 0.3 审计基线是 `35195a6`；当前 pin 为 `f947e99011c27538c52c9c0e695da574ff7b63d3`（模块 `0.4.0-alpha.0`）。两条可核验差异：编译产物之间通过生成的 context 模块互通（6 个 `*_CONTEXT-*.ts`、25 个读取点）；helper 运行时不再每个组件复制一份，生成文件统一从 18 个 `@proto.ui/compiler/support/*` 共享入口导入。
