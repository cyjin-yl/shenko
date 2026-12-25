# 浏览器能力功能合同（docs/specs/browser.md）

**内核定位。** 参考插件，登记在能力架上，建立在[内核合同](kernel.md)的[内核 5](kernel.md#kernel-5)、[内核 6](kernel.md#kernel-6)与[内核 7](kernel.md#kernel-7)之上。浏览器引擎、会话与接管方式都可以替换。

绑定：[§24.6](browser.md#spec-24-6)（原生浏览器能力、持久身份与人类接管）、[§19.1](repl.md#spec-19-1)（多 kernel 与统一会话生命周期）、[§41](architecture.md#spec-41)（插件效果声明、重试/取消/补偿与恢复边界）、[§24.3](desktop-runtime.md#spec-24-3)（显示域接管语义）。实现位于 `crates/shenko-exec-host/src/browser/`，共享运行装配位于 `bin/shenko/src/runtime_sessions.rs`。

本文件定义浏览器能力的功能、接口与恢复合同。身份/会话/接管/恢复语义以 [§24.6](browser.md#spec-24-6) 为准；源码存在或编译通过不替代真实引擎运行证据。

## 1 能力定位

浏览器是原生可发现、可解释的受委派能力：worker 通过类型化原生任务（native task kind）打开/复用标签页、导航、观察、交互并取得结构化结果；授予的 `browser.*` 同时是 [WASM shell](../decisions/0015-unified-wasm-space-2026-12-23.md#shell) 里的命令，授权与回执不变；本包不新增第二条 agent 循环，不内置自主策略。`shenko browser` CLI 子命令是同一 `BrowserProvider` 的直接驱动面，仅用于原生验证与诊断。

内建 provider 只启动节点上已有的引擎，并实测 `--version`。选择顺序：请求中点名的引擎 → `SHENKO_BROWSER_ENGINE` → [已启用插件供给的引擎](#browser-engine-plugin) → 已安装的浏览器（`chromium`/`chrome`、`firefox`/`camoucat`/`camoufox` 的系统与 PATH 候选）。`engine` 可以是 `auto`（无偏好）、`chromium` 或 `firefox`（只选该家族）、程序名，或绝对路径；路径可以直接指向程序，也可以指向 Playwright 式的安装目录（其中含 `chrome-linux/chrome`、`chrome-linux64/chrome` 或 `firefox/firefox`）。指名的程序不存在是错误，不改用别的引擎。没有偏好时，已被浏览器使用过的 profile 保持它的引擎族（族记录在盘上，进程重启后仍有效）；该族当前没有可用引擎时，打开会话返回错误并写明原因，不改用另一族，因为另一族读不到其中的登录态。点名引擎可以用另一族打开它，但不改变记录的族。新 profile 用顺序中的第一个。内建 provider 从不自己下载浏览器；下载只由已安装的引擎插件完成。无可用引擎时打开会话返回明确错误，写明插件尚未就绪的原因。默认虚拟显示（Xvfb）+ 有头引擎 = virtual-headed；`SHENKO_BROWSER_DISPLAY` 可指向人类显示域；`mode: headless` 显式真无头。节点无任何显示能力时，`auto` 模式如实降级为 headless 并在 `mode_degradation` 记录原因。私有 Xvfb 用 SIGTERM 停止，由它自己删除锁文件与 socket；选择显示号时，持有者已死的残留文件被清除，仍有服务应答的显示号不动。

## 2 协议适配层

`protocol.rs` 定义引擎无关 `BrowserProtocol` trait（目标/标签页、导航、JS 求值、真实坐标点击/悬停/拖拽/二维滚轮/带修饰键按键、托管下载、cookie/storageState、截图、AX、关闭），两种真实适配：

- `protocol_cdp.rs` — Chromium DevTools Protocol（`Target.createTarget` + flatten session、`Page`/`Runtime`/`Input`/`Storage`/`Accessibility`），端口 0 由浏览器自选，浏览器级 WebSocket 地址（端口与每进程唯一的路径）直接从 profile 的 DevToolsActivePort 文件读取，不猜测，也不经过 HTTP 发现端点。
- `protocol_bidi.rs` — WebDriver BiDi（Firefox 族，含 Camoucat；`session.new` + browsingContext/script/storage/input 模块），ws URL 从引擎 stderr 解析。对话框按与 CDP 相同的规则处理：alert 与 beforeunload 接受，confirm 与 prompt 取消，并作为 notices 报告；BiDi 由引擎自己执行这条规则，因此无命令运行时打开的对话框也立即被处理。

两者共用 `WsClient`：请求/响应按 id 配对，每个请求有时限，连接关闭使所有未答请求立即失败。失败带有阶段（`FaultStage`）：`NotSent` 未发出、`Refused` 引擎在执行前拒绝、`Answered` 引擎执行后报错、`Raised` 页面脚本抛出异常、`Lost` 已发出但没有应答。只有 `Lost` 是未知效果。

导航等待页面加载，最长 15 秒，并报告页面自己的 `ready_state`；服务器 30 秒没有应答时停止加载，如实报告请求可能已到达。Chromium 页面弹出的 JavaScript 对话框会挡住发给该页的命令：命令执行期间出现的 alert/beforeunload 自动接受，confirm/prompt 自动取消，并写进结果的 `notices`；没有命令在执行时，对话框留给人处理，直到下一条命令需要该页。新标签页一打开就自动接入，弹窗加载途中的对话框同样处理；弹窗与打开它的页面算同一组，任一页的对话框都会挡住另一页。标签页关闭时，发给它而未答的命令立即以 `Lost` 结束。输入、滚轮和截图之前先把标签页切到前台，因为 Chromium 不应答发给后台标签页的滚轮事件。不支持的观察维度如实上报（如 BiDi 的 `ax_available=false, ax_note`），不伪造。

会话枚举保留原生查询错误：某个会话的事实读取失败时返回错误，不把该会话静默删出结果并报告成功。两种引擎的 stderr 在整个进程期间持续排空；末尾内容写进启动失败的错误文本。

## 3 身份与会话（[§24.6.1](browser.md#spec-24-6-1)）

标识与 SPEC 概念表一一对应：

| 标识 | 实现 |
| --- | --- |
| `profile_id` | 长期身份。`data_dir/browser/profiles/<profile_id>/` 即真实引擎 profile 目录（chromium `--user-data-dir` / firefox `--profile`），cookies/localStorage/IndexedDB/登录态由引擎自己持久化，跨关闭重开与进程重启保留且 `browser.identity list/describe` 自动从盘面恢复。显式传 `ephemeral: true` 则使用 `data_dir/browser/ephemeral/<session_id>/` 临时目录并在关闭时删除。两者均不进入 `/home`、记忆同步或 CAS 快照。 |
| `session_id` | 一次实际运行（新 `EntityId` + 派生 `run_id`）。重启后 open 形成新运行身份。 |
| `tab_group`/`tab_id` | 会话内分组与具名标签页；不形成独立登录身份。每次使用前与引擎的实际标签页对齐：页面或人打开的标签页以 `opened-elsewhere` 分组加入，已关闭的移除。 |
| `controller_epoch`/`input lease` | 每会话原子 epoch + 互斥 lease（`Agent`/`Human`）；迟到输入携带旧 epoch 即被拒。 |

关闭会话时先请浏览器自行退出，使最近的 cookie 落盘；8 秒内没有退出才杀掉，并在结果的 `notes` 说明最近的修改可能丢失。

同 profile 单写者：文件锁（`create_new` + `/proc` PID 存活核对 + 持有者 instance/session 匹配）保证任何时刻只有一个进程/会话以写者身份打开 profile 目录；跨进程/节点接续前核对原 writer 状态。`IdentityFacts` 分别报告持久状态（profile 在盘）、活进程状态（engine 会话）、以及恢复覆盖缺口（见 [§6](subject-runtime.md#spec-6)）。

`storageState`（cookies + localStorage）可显式导出/导入，用于身份迁移；它**不**宣称恢复活页面内存、表单或 WebSocket。凭证/登录态不因记忆同步自动复制（[§24.6.1](browser.md#spec-24-6-1) 末段）。

## 4 观察与动作回执

`observe` 返回结构化 `Observation`：DOM 快照（url/title/`viewport`/具名元素边界框 `rect`）、内容文本、AX 树（能力可用时；按 `MAX_AX_NODES` 截断）、可选截图（PNG 字节进 CAS、镜像写入 `/home/.browser/screenshots/` 或显式 `save_to`，并作为有界图像 `images` 直接交给主体与 model child 视觉）、托管下载通知（`op: "downloads"` 亦可查询，下载目录为 `/home/.browser/downloads/<profile_id>/`，完成后封存 CAS 并在通知中给出 `{filename, bytes, mime, digest, sandbox_path, status}`）、content/identity digest。导航与 `open_tab` 支持安全本地预览 `/home/...`、`shenko-home:///...` 与 `file:///home/...`（严格校验规范路径在 `<data_dir>/home` 内，拒绝 `..` 与逃逸符号链接）。`observation_id` 由内容绑定 digest 派生——同一页面状态重复观察得到同一 id，变化才产生新 id。

模型 child 只看得到工具结果的前 16 KiB，因此 normalized 结果由 `view.rs` 控制在 15 KiB 内：先放 `observation_id`、url、标题、回执与正文，再用剩余空间放 `usable_targets`。`usable_targets_total` 给出总数；正文未完时 `text_next_offset` 给出续读位置，用 `observe` 的 `text_offset` 接着读。完整观察作为该 operation 的 raw 证据保存。

每个 `PageAction` 一个 `ActionReceipt`，写明 `transport`、`effect`、`detail` 与 `observed_effect`：

| 情形 | transport | effect |
| --- | --- | --- |
| 点击、填写、输入、按键、滚动已被确认 | `acked` | `partial`，`detail` 写明应用如何反应未经验证 |
| 导航完成、脚本返回值、截图、等到了目标 | `acked` | `complete` |
| `wait_for` 在时限内没有等到 | `acked` | `none`，`detail` 写明结果 |
| 导航失败，且错误发生在连接建立之前（如域名无法解析、连接被拒绝） | `acked` | `none` |
| 导航因其他错误失败，请求可能已到达服务器 | `acked` | `partial` |
| 输入不可用、目标不存在、填写的元素不保存值、命令未发出或在执行前被拒绝 | `rejected` | `none` |
| 引擎执行后报错，或 `evaluate` 的脚本中途抛出异常 | `acked` | `partial` |
| 命令已发出但没有应答 | `unknown` | `unknown` |
| 前一动作未知，或执行期间租约被撤销 | `refused` | `none` |

批次在第一个未知回执处停止。聚合效果：有未知即 `unknown`，全部为 `none` 即 `none`，全部为 `complete` 即 `complete`，其余为 `partial`。批次结束后等待页面加载并重新观察，结果带新的 `observation_id`；批次中新开的标签页写进 `notices`。

除未知效果外，operation 一律终结：提供者在发出命令之前的错误（页面已变化、租约不符、标签页或会话不存在、profile 被占用、找不到引擎、启动失败）以 `Failed` / `None` 终结，正文带原因；没有任何动作被确认的批次以 `Failed` 终结。只读操作失败没有外部效果，因此也不会未知；进程重启打断的只读操作同样以 `Failed` / `None` 终结。未知效果保持 `Reconciling`，不猜测、不重放。

## 5 接管（[§24.6.2](browser.md#spec-24-6-2)、[§24.3](desktop-runtime.md#spec-24-3)）

`control` 操作：`acquire`（取 lease+当前 epoch）、`release`、`takeover`（撤销旧 lease、epoch+1，旧输入全部失效）、`hand_back`（同样 bump epoch 交还 agent）、`status`。同一显示域的接管只影响该域的会话，不暂停主体思考；跨域会话独立。`HumanInputObserver` trait 暴露给 display 域实现：检测到人类真实输入时调用 `on_human_input(domain_id)`，该域所有会话的 agent lease 被撤销、epoch+1（已由 `bin/shenko/src/runtime_sessions.rs` 接线）。

## 6 崩溃恢复（[§24.6.3](browser.md#spec-24-6-3)）

三种恢复边界分别实现，不混同：

1. **provider 重启、浏览器存活**：chromium profile 的 DevToolsActivePort 仍被服务时，open 直接 reattach 到活进程（新 session_id/run_id，但浏览器状态——含未提交表单——原样保留），不重复执行任何已发生的页面状态。
2. **浏览器崩溃**：连接断开时已发出而未应答的动作记为未知；之后的调用以 `Failed` 终结并写明连接已断开；旧 session/run/epoch/回执关联保留在 Store。`reconcile` 读取冻结输入（CAS 中的原始 `ActionRequest`），按 session_id/profile_id 找到（或重开）会话，**重新观察当前页面**，效果记 `Unknown`——绝不因重开页面自动重发提交/发送/付款。重开产生新 run_id；新观察不抹去原先未知结果。
3. **对账完成的副作用**：`EffectStatus` 与证据（截图、前后 digest、错误文本）一起封存，恢复后由主体基于事实判断，代码不内置自动重试。

Store 记录沿用既有外部操作原语：`arm_external_operation` → 执行 → `seal` 证据 → `record_external_evidence`；输入不合 schema 等在登记 operation 之前的失败，以 `native.not_executed` 记为 `failed`、无效果，不自动重跑（[§41.4](durable-state.md#spec-41-4)），调用它的 child 读到原因并可继续（[model-children §4](model-children.md)）。

## 7 注册与调用路径

`bin/shenko` start 路径注册 5 个原生任务处理器（`browser.session`/`browser.page`/`browser.action`/`browser.control`/`browser.identity`，prompt 与由输入类型导出的 JSON Schema 进模型可见能力目录），与 `computer_use` 同等待遇。CLI：`shenko browser --file batch.json`，step 形态 `op: identity|session|page|action|control`，同一 batch 内 session 句柄有效。

## 8 明确不做

- 内建 provider 不下载/安装浏览器引擎，引擎插件自己下载；不做 Camoucat 反检测适配的核心固定（Camoucat 走同一 `EngineFamily::Firefox` 路线，不生成设备身份）。
- 不恢复活页面 RAM/表单/WebSocket 跨重启续接（SPEC 明确不承诺）。
- 无头/有头模式切换需重开会话并恢复持久状态，不承诺无损热切换。
- 不把 VNC/RDP 端口当共享入口；接管语义只用既有显示域控制锁。

<a id="browser-engine-plugin"></a>
## 9 引擎插件：浏览器与插件解耦（2026-12-23）

用户于 2026-12-23 决定（[来源](../requirements/user-sources.md#plugin-engine-20261223)）：「也做成和实际二进制解耦合的那种插件 我们不需要在插件打包camofox二进制它会自己下载自己更新的思路」。因此「从不下载浏览器」只约束内建 provider。插件包里没有浏览器；驱动页面的仍是内建 `browser.*`，插件只供给和更新引擎。

**交接文件。** 插件把当前引擎写入 `SHENKO_PLUGIN_DATA/browser-engine.json`，一次替换，读者只会看到旧的或新的完整内容：

```json
{"schema":"shenko.browser-engine.v1","family":"firefox","program":"/abs/path","version":"...","env":{}}
```

`family` 是 `firefox` 或 `chromium`；`env` 是启动引擎时附加的环境变量。provider 在每次打开会话时重新读取已启用插件的交接文件，所以启用、停用、更新和回退只影响之后打开的会话。文件缺失、格式错误，或程序运行 `--version` 失败、10 秒内没有回答时，跳过该引擎，使用下一个候选引擎，并在 `notes` 中写明原因；已使用过的 profile 仍只用本族的引擎。

**[`plugins/browser-camoucat`](../../plugins/browser-camoucat/plugin.json)** 供给 Camoucat（原名 Camoufox）：

- 只从上游 GitHub 发布页取当前架构的 Linux 包，默认只取非预发布版本。首次启动即下载，此后每天检查一次，时间带随机偏移。
- 下载可断点续传；下载前和解包前检查剩余空间；sha256 与发布页给出的摘要一致才解包；解包拒绝越出目录的路径和链接；真正启动一次并连上远程控制端口后才写交接文件。
- 每个版本有自己的目录，发布后不再改动。保留当前版本和恰好一个旧版本；仍有进程在运行的更旧版本留到之后的检查再删除。
- 同一时刻只有一个进程下载。服务器不支持续传时会从头重发，连续 5 次没有越过已到达的最远位置就结束这次尝试。网络失败按 15 分钟、1、4、16 小时、每天的间隔重试；摘要不符、包不安全或不能启动的版本不再自动重取，直到有人要求更新或出现新版本。上游限流时等到它给出的时间。
- 工具 `browser.engine`（命令 `browser-engine`）：`status`、`update`、`rollback`、`use`。`update` 立即返回，进度见 `status`。回退离开的版本不会自动装回；`use` 固定在一个版本。更新下载期间做出的 `use` 或 `rollback` 优先，该次更新不再切换版本。

Firefox 族以 `--allow-downgrade` 启动，因为回退后的旧引擎要打开新引擎写过的 profile。

<a id="spec-24-6"></a>
<!-- migrated-contract: SPEC:24.6 -->
## 24.6 原生浏览器能力、持久身份与人类接管

2026-10-26 用户要求浏览器像 OMP 自带能力一样自然，支持多个持久状态及有头/无头运行，人类可以接管有头会话。本节与 [§19.1](repl.md#spec-19-1) 是**设计补充**；浏览器部分已有实现（见上文 1–7 节），尚未完成真实引擎验收，引擎插件与 shell 命令已实现；沿用统一 Node、最小核心、Cordis 插件、能力目录和主委派合同，关联 [#71](https://github.com/cyjin-yl/shenko/issues/71) 及既有 REPL/OS 工作包。

浏览器是原生可发现、可解释的能力：worker 可通过类型化工具、Eval/REPL facade 或 WASM shell 里的同名命令打开/复用标签页、导航、观察、交互和取得结构化结果，三者是同一组操作，无需临时拼驱动脚本。facade 与底层 adapter 分离；Camofox/Camoufox 是拟适配路线，不固定在核心，也不把反检测特征当作通用访问成功保证。Browser 能力与可替换 kernel 可以组合，但不要求所有 kernel 都执行相同浏览器脚本或具备完整 Node API。

参考 [OMP 固定 browser 文档](https://github.com/can1357/oh-my-pi/blob/9519abfe7d5068868555ef6d9cbe00beccddf519/docs/tools/browser.md)：其 browser 默认在启用 Eval 时提供 facade，并非独立 AgentTool；managed 后端为 Chromium，不是 Camoufox。采用的是自然发现、具名句柄、结构化观察与会话复用的交互思路，不原样移植其工具权限制度或宣称后端已经兼容。

<!-- /migrated-contract: SPEC:24.6 -->

<a id="spec-24-6-1"></a>
<!-- migrated-contract: SPEC:24.6.1 -->
### 24.6.1 身份、运行会话和真实持久化范围

以下为设计概念，不是已发布 API：

| 标识 | 含义 |
| --- | --- |
| profile_id | 长期浏览器身份及其持久状态归属，可存在多个隔离身份 |
| session_id | 一次实际运行的 browser/context 会话；重启后形成新运行身份 |
| tab_group / tab_id | 同一会话内的分组与标签页，不自动形成独立登录身份 |
| controller_epoch / input lease | 当前输入控制权和观察有效期，不是登录状态或 profile 版本 |

默认支持多个持久浏览器身份，按需启动会话，而不是要求所有身份常驻。持久状态、活进程状态和恢复完成分别报告。不同身份的 cookies/storage 隔离；同 profile 只能有一个实际写入所有者，跨进程/节点接续也须核对原 writer 状态，不能同时打开同一 profile 目录写入。

[jo-inc/camofox-browser](https://github.com/jo-inc/camofox-browser/tree/39c82094013480b373df6600d44c7f036f58356e) 与 [daijro/camoufox](https://github.com/daijro/camoufox/tree/8589f980fda690af63181350e7904bd621bf088e) 是不同项目。前者在该快照中按 userId 建独立 context；sessionKey 只是 context 内 tab group，不能作为第二个独立账号身份。[persistence 插件](https://github.com/jo-inc/camofox-browser/blob/39c82094013480b373df6600d44c7f036f58356e/plugins/persistence/README.md) 保存 cookies、localStorage，可选 IndexedDB；这是 storageState 恢复，不是完整浏览器 profile 或 RAM、表单、WebSocket、所有标签页运行态的跨重启恢复。

需要 profile 级持久化时，可另做 Camoufox persistent_context/user_data_dir adapter：[Python API](https://github.com/daijro/camoufox/blob/8589f980fda690af63181350e7904bd621bf088e/python/src/camoufox/sync_api.py) 走 launch_persistent_context；当前 [launch_server](https://github.com/daijro/camoufox/blob/8589f980fda690af63181350e7904bd621bf088e/python/src/camoufox/server.py) 明确拒绝 persistent_context/user_data_dir，不得假定服务端接口直接支持。完整 profile 仍不等于活页面内存恢复；adapter 要明示恢复覆盖、缺口和候选版本。

Cookies/profile 包含敏感登录持久态，不因 [§5.4](nodes.md#spec-5-4) 的记忆同步自动复制凭据、扩大账号或节点访问权。只同步任务/认知不表示已转移浏览器登录身份；实际持久态保全、恢复和迁移按既有凭据/数据合同单独表达。本次设计未创建任何用户凭据。

<!-- /migrated-contract: SPEC:24.6.1 -->

浏览器 profile 与引擎[不在 WASM 空间的版本链内](../decisions/0015-unified-wasm-space-2026-12-23.md#past)：恢复旧版本不会恢复旧登录，也不撤销网页上已经发生的动作。

<a id="spec-24-6-2"></a>
<!-- migrated-contract: SPEC:24.6.2 -->
### 24.6.2 virtual-headed 默认与同会话接管

默认采用可显示的 virtual-headed 路线，在实际支持的节点上让 Agent 与人类操作同一 live session；true headless 保留为可选模式。virtual-headed 是虚拟显示上的有头浏览器，不等于 true headless。若节点缺少显示能力，报告真实条件并选择可行 adapter，不按设备名硬拒绝。模式切换可需要重启并恢复持久状态，不承诺 headless/headed 无损热切换或恢复活表单与 WebSocket。

人类接管沿用 [§24.3](desktop-runtime.md#spec-24-3)：暂停旧 Agent 的新输入，撤销旧 controller epoch/lease，使其迟到输入失效；人类交回后取得新观察和新 lease，再继续任务。只暂停受接管显示域的执行，不把整条主体思考改成人工等待，也不把“允许接管”变成每次操作必须人类审批。多个接管者共享同一显示域控制锁，不能同时与 Agent 双写；跨显示域可以独立控制。

可用 [Camofox VNC 插件](https://github.com/jo-inc/camofox-browser/blob/39c82094013480b373df6600d44c7f036f58356e/plugins/vnc/README.md) 等作为 adapter 参考，但不能把 VNC 端口本身当作安全共享入口。接管只向用户显式选定的对象提供受认证、受保护传输的入口，准确限定能看到和控制的 session/显示域；不广泛公开带登录态的桌面，也不能在实际共享整个显示域时声称只暴露一个 tab。认证传输、控制权与观察锁是已有会话边界的实现，不是新增产品决策的人类 gate。

<!-- /migrated-contract: SPEC:24.6.2 -->

<a id="spec-24-6-3"></a>
<!-- migrated-contract: SPEC:24.6.3 -->
### 24.6.3 崩溃恢复与待验收行为

浏览器崩溃或断线后，恢复 profile/storageState 与恢复任务事实分别处理。提交、发送、付款等动作结果未知时先观察/对账，不因为重新打开页面、profile 恢复或 cell replay 自动重发。保留旧 session、输入 epoch、操作及实际回执的关联；新观察不抹去原先未知结果。

后续以固定源码/环境验证：多个身份与 tab group 的登录隔离、正常重启恢复及真实覆盖缺口；人类接管/交回时旧输入失效且无双写；profile 崩溃与未知提交的对账；多 REPL session 的变量保持、中断/取消、并发与迟到输出、失败以及跨节点显式恢复。沿用现有 R0/R1/R2 和效果证据，少量针对性检查即可，不为本次设计新增测试工厂。

上游资料静态核查于 2026-10-26；源码可见能力不等于 Shenko 已集成或实测。本次仅改设计，没有运行浏览器、REPL、VNC 或任何项目源码，没有安装服务、建立登录态或改变权限。

<!-- /migrated-contract: SPEC:24.6.3 -->
