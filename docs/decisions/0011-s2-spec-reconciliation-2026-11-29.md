# S2 规格矛盾审查与合同对齐（2026-11-29）

状态：已裁决工程对齐（不修改冻结迁移块，不削减既有需求、验收或运行证据标准）。

背景：在 S2 交付前对现行领域合同与 Decision 0001–0010 做交叉审查时，发现五类跨章节矛盾或过期条文，涉及 `pi-ai` provider compat smoothing、已有 `tmux` coding seat 接管与围栏、A/B 自更新构建隔离与超时、Canonical Store 读集收窄（#266）及 `#325` 未处置输入与前端/插件既有决定的同步。本决定逐项给出无矛盾的现行读法与工程边界；所有历史 `<!-- migrated-contract: ... -->` 块保持原字节不变。

<a id="reconcile-compat-smoothing"></a>
## 1. Provider compat smoothing（`pi-ai`）与原生透传、能力声明及计价 effort 边界

涉及：[推理 §13.6](../specs/inference.md#spec-13-6)、[§13.7](../specs/inference.md#spec-13-7)、[§41.9](../specs/inference.md#spec-41-9)、[§41.10](../specs/inference.md#spec-41-10)、[§47.3](../specs/inference.md#spec-47-3)–[§47.4](../specs/inference.md#spec-47-4)、[额度 §42](../specs/quota-resources.md#spec-42)、[研究入口 §31](../requirements/research-sources.md#pi-ai-compat-reference-20261129)。

**审查出的张力：**
- 作者要求模型适配层参考 `earendil-works/pi@74f46864025c68504cd10c89eeb626b7e3d64cea` 的 provider smoothing 模块（`packages/ai/src/providers/compat-schema.ts`、`packages/ai/src/api/*`），处理 OpenAI-compatible 等异构端点的线协议差异（如 `max_tokens` vs `max_completion_tokens`、`developer` vs `system` 角色、`stream_options.include_usage`、`store`、`thinkingFormat`、`reasoning`/`reasoning_content` 提取与工具/思考回放整形）。
- `§13.7` / `§41.10` 同时规定：未探测 binding 不得宣称能力（每项 `BackendCapabilitySnapshot` 保持 `Unknown` 直到真实部署探测声明）；不能从 URL 或模型名推导物理资源域或生成允许模型清单；显式 `native.*` 透传、原始响应与错误必须保真；`quota-resources.md` 禁止用模型名或默认值猜测计价 `EffortLevel`。

**现行无矛盾合同：**（细则同步落于 [inference.md#provider-compat-smoothing-20261129](../specs/inference.md#provider-compat-smoothing-20261129) 与 [quota-resources.md#quota-compat-effort-boundary-20261129](../specs/quota-resources.md#quota-compat-effort-boundary-20261129)）
1. **三层分离**：将**线协议方言兼容（`ProviderCompatProfile`）**与**后端真实能力（`BackendCapabilitySnapshot`）**、**显式原生透传（`native.*`）**严格分开。
2. **显式三值来源（provenance）**：`ProviderCompatProfile` 及其生效字段记录来源 `declared | probed | profile_default`：
   - `declared`：绑定或策略显式声明的 compat 项，始终优先于 `profile_default`。
   - `probed`：经实际部署探测或真实响应观察到的持久事实。
   - `profile_default`：参考 `pi-ai` `compat-schema.ts` / `detectCompat` 的协议方言默认投影，**仅作为线协议序列化假设**，绝不把 `BackendCapabilitySnapshot` 的任意能力从 `Unknown` 提升为 `Available`，绝不推导物理 `ResourceDomainIdentity` 或合并容量预算，也绝不构造产品级模型 allowlist。
3. **封口与修订不可变性**：生效后的 `ProviderCompatProfile`、字段来源与映射摘要在派发前冻结进 `ProviderProfile` 与 `RequestSeal.provider_wire_profile`；更改 compat 配置产生新 binding revision 与新 `request_id`（`supersedes_request_id`），不得在途或重试时静默改写已封口请求的线协议表达。
4. **原文保真与 `native.*` 优先**：compat smoothing 只负责协议信封投影与入站标准化抽取（如抽取 `reasoning`/`reasoning_content`、归一化已知 usage 字段）。显式 `native.{ninfer,strata,vllm,1cat}` 字段原样透传；若与 compat 投影冲突，必须在封口前显式报错，不得静默丢弃。原始响应体、SSE 帧、reasoning 原文与错误响应完整保留；缺失的 usage / cache-read 字段保持 `None` / `unknown`，不得强转为 `0`。对 `§47.4` 禁止采样参数（如 Claude `2026-10-21` 的 `temperature`）的显式调用方意图仍返回结构化 capability mismatch。
5. **计价 `EffortLevel` 禁猜规则**：`quota-resources.md` 的 `ProviderRuntime::resolve_effort` 只能接受来源为 `declared` 或 `probed` 的 effort 映射；`profile_default` 的 `thinkingFormat` 方言默认不得用于计价 `EffortLevel` 准入，缺少显式或实测映射时继续在封口前返回 `QUOTA_EFFORT_BINDING_UNSUPPORTED`。
6. **双平面解耦（真实 `pi-ai` 数据平面与 Rust KV 控制平面兼得）**：引擎遥测与 KV 槽发现（`probe_http_backend` 直连 `/v1/models`、Prometheus `/metrics` `vllm:cache_config_info`、`1Cat` `/v1/sm70/acceleration`，驱动 `ResourceDomain`/`KvPoolState` 驻留账本）、请求封口、计价 effort 门禁与能力诚实声明固定保留在 Rust 控制平面；推理数据平面可按部署选择纯 Rust `compat` 适配（零 Node 依赖离线可用）或通过 `PiAiBridgeProvider` + `scripts/providers/pi-ai-bridge.mjs` 直接委托真实上游 `pi-ai`（借 `onPayload` 钩子在碰撞校验后原样注入 `cache_salt`/`kv_transfer_params`/`prompt_cache_key` 等 `native_options`，并保留 `#409` reasoning 与 `§13.5` 原始未扣减 usage）。

<a id="reconcile-tmux-fencing"></a>
## 2. 已有 `tmux` 座席接管（#12 / V1-02–04/09）与围栏、原子性边界

涉及：[远端座席 §17.1](../specs/remote-seats.md#spec-17-1)、[§17.2](../specs/remote-seats.md#spec-17-2)、[§35.5](../specs/remote-seats.md#spec-35-5)、[§41.11](../specs/remote-seats.md#spec-41-11)、[自更新 V1-02–04/09](../specs/self-update.md#spec-35-10)、[验证 DX17](../specs/verification.md#spec-41-16-1) / [RT09](../specs/verification.md#spec-41-16-2)。

**审查出的张力：**
- `§17.1`、`§17.2` 与 `V1-04` 在孤立阅读时写明“过期、被人先回答或已退回 shell 的问题不会被继续输入”，容易被误读成原始 `tmux` 具备针对旁路人类输入的原子排他锁。
- `§35.5`、`§41.11`、`DX17` 与 `RT09` 明确指出原始 `tmux` 没有原子 compare-and-send-keys（`check_and_input=best_effort`），受管 writer 无法阻断旁路人类输入。
- 此外，`remote-seats.md` 现行 `seat.attach.local` v1 仅是**只读绑定**（`read_only_operation` 在持久化写准入拒绝所有写入），与 `#12` / `V1-02` / `V1-04` / `V1-09` 要求的可写接管已有 coding seat 存在边界空白。

**现行无矛盾合同：**（细则同步落于 [remote-seats.md#tmux-takeover-fencing-reconciliation-20261129](../specs/remote-seats.md#tmux-takeover-fencing-reconciliation-20261129)）
1. **双层围栏划分**：
   - **Shenko 受管边界内（强排他）**：v2 writer lease（`lease_epoch`、`fence_capability`）、Store 的 CAS / T1 arm 核对与每座席 writer 串行化严格排除并发 Shenko writer 与旧 epoch 写入。
   - **旁路外部 / 人类 `tmux` 输入边界（`check_and_input=best_effort`）**：`§17.1`、`§17.2` 与 `V1-04` 的拒绝义务适用于**在 preflight 或目标端窗格/进程/命令守卫时可观测到的**人类接管、已回答、问题 revision 变更、窗格复用或退回 shell（返回 `not_sent`，并按事实保留 `externally_resolved` 或 `open`）。对于 preflight 之后、传输在途才发生的旁路竞态，必须诚实记录为 `answer_unknown`（严禁仅凭提示从屏幕消失记为 `answered`），并在恢复时先核对目标现场而不盲目重发 `Enter` 或答复。不得借此给已授权自主回答新增全局人工审批门（保留 `§17.2` 自主权）。
2. **只读 `seat.attach.local` v1 与可写接管分离**：`seat.attach.local` v1 保持只读观测绑定语义不变，不代表禁止可写接管已有 `tmux` 座席。对已有本地或 SSH `tmux` coding seat 的可写接管（#12、V1-02/04/09）是独立的已授权动作：显式获取 v2 writer lease、记录真实 `fence_capability`（如 `tmux.send-keys:<pane_id>`）与 `check_and_input=best_effort`，保留完整窗格/进程/socket/命令实例身份（本地 `LocalTmuxIdentity`，SSH 侧远端窗格/PID/命令守卫），且不得在无新显式持久接管记录与租约的情况下把只读绑定静默升级为可写。

<a id="reconcile-ab-build-timeouts"></a>
## 3. A/B 自更新构建隔离、有界超时配置与回滚闭包（#333 / V1-06–08/13）

涉及：[自更新 §9.3](../specs/self-update.md#spec-9-3)、[V1-06–08/13](../specs/self-update.md#spec-35-10)、[§41.12](../specs/self-update.md#spec-41-12)、[持久状态 §36](../specs/durable-state.md#spec-36)、[Decision 0009 §2](0009-agent-loop-tools-and-self-optimization-2026-11-20.md)。

**审查出的张力：**
- `self-update.md` 先前将 source/version/metadata probe 的 `15s` 写得像固定常量，而真实运行（2026-11-28 Root R15 实测）在 ZFS/NFS 与低并发（`--jobs=2`）下出现 `git status` 耗时 89s、冷编译超过 1800s 导致硬超时失败。
- `self-update.md` 强调每次构建获得新建的独占 `.shenko-builds/<build_id>` 输出目录（不作为共享增量 target cache），而 [Decision 0009 §2](0009-agent-loop-tools-and-self-optimization-2026-11-20.md) 明确鼓励优化开发循环构建耗时（缓存、增量、并行度、更快存储或工具链）。

**现行无矛盾合同：**（细则同步落于 [self-update.md#ab-build-isolation-and-timeouts-20261129](../specs/self-update.md#ab-build-isolation-and-timeouts-20261129)）
1. **30 分钟编译与 15 秒探测为默认值，而非不可配置上限**：`BuildProvider` 允许接收显式、有限、正值的编译超时、source/version/metadata 探测超时、目标根目录（`--target-dir` / `CARGO_TARGET_DIR`，例如本地 NVMe 或 `tmpfs`）及并行度（`--jobs N`），须满足三条不变量：
   - 零值、负值或无界超时必须 fail-closed 拒绝（不得退回无超时或静默回退默认值）；
   - 实际生效的全部限额、规范化目标根目录与完整 `argv` 必须原样密封进 `CommandObservation.limits` 与构建回执；
   - 限额必须在一次新的构建尝试开始前确定；不得事后放宽限额去把已失败尝试改判为通过，失败尝试仍保持失败记录。
2. **独占输出目录与合法加速边界**：每次构建仍必须分配全新独占的 `<canonical_target_root>/.shenko-builds/<build_id>` 输出树，禁止复用、预填充、软硬链接或覆盖先前/失败尝试的输出树与 `build_id`，接受的候选可执行文件必须规范解析位于本次 `.shenko-builds/<build_id>` 之内。在此前提下，将 target root 放到高速本地卷/内存盘、配置 `--jobs`、经 [§9.3](../specs/self-update.md#spec-9-3) 使用远端/Nix `BuildProvider`，或使用显式来源绑定的编译缓存包装器（把包装器身份、输入摘要与命中/未命中观测一并密封进构建回执，且最终产物仍产出在全新 `.shenko-builds/<build_id>` 中）均与隔离合同兼容；未记录来源的共享可变 target 目录仍被禁止。
3. **回滚闭包不受影响**：上述构建配置不削弱 source/manifest/lockfile 如实观测、`recovery_closure_ref` 或 V1-08 回滚闭包（保留旧代 A 可执行文件、B 激活后已发生的新事实与未竟债务、以及版本化 reader/migrator 闭包）。

<a id="reconcile-canonical-store-and-325"></a>
## 4. Canonical Store 读集收窄（#266）、`#325` 未处置输入裁决与 Schema 版本对齐

涉及：[持久状态 §41.2–§41.4](../specs/durable-state.md#spec-41-2)、[内核 1/3/4/5](../specs/kernel.md#kernel-1)、[主体运行时 #325](../specs/subject-runtime.md#subject-interactive-ingress-20261117)、[裁决记录](product-rulings.md#input-disposition-definition-conflict-20261112)、[验证 AW13 / §57.14](../specs/verification.md#spec-57-13)。

**审查出的张力与漂移：**
1. **Canonical Store 读集收窄（#266）**：当前 S1 v2 捕获对读表采用整表 `complete_read` 见证，而 `authority.bound` 与每次兄弟控制准入的 `authority.admission_applied` 回执共存在 `inbox_events` 中，导致互不干扰的并发准入产生虚假冲突。
2. **`product-rulings.md` 与 `#325` 直接矛盾**：[product-rulings.md](product-rulings.md#input-disposition-definition-conflict-20261112) 在冻结块之外仍把 R152 与 `§57.3`/`B58`/`AW13` 标为“未解决”并称实现返回 `ignored`，与已落地的 [Issue #325 修订](../specs/subject-runtime.md#subject-interactive-ingress-20261117)（未处置输入记为系统 `Deferred` + 明确无主体决定理由，显式 `Ignored` 仍为终态）直接冲突；`verification.md` 的冻结 `AW13`/`§57.14` 之后也缺少对应现行读法注释。
3. **非冻结正文内部 schema 版本漂移**：`durable-state.md` 第 93 行仍写 "`ARCHIVE_SCHEMA` is 13"，与同文下方 Schema 14/15 及源码（`ARCHIVE_SCHEMA = 15`，识别 `2–7` 与 `10–15`）矛盾；`subject-runtime.md` 第 116/121/129 行仍写 `FrozenStepInput` 为 "exactly `12`"，与同文第 355 行（14）、`model-children.md`（15）、`quota-resources.md`（16）及源码（接受 `12..=16`，新封口产出 `15` 或 `16`）矛盾。（本条引用的源码版本集是 2026-11-29 审查当时的状态；现行版本集以本节第 3 项的 2026-12-27 修订注记为准。）

**现行无矛盾合同：**
1. **Canonical Store 显式标记的收窄读见证（#266）**：[持久状态 §41.2–§41.4](../specs/durable-state.md#spec-41-2) 与[内核合同](../specs/kernel.md#kernel-1) 要求读见证完整证明所依赖事实的现行性与缺席性，但**不要求所有表一律采用整表 `complete_read` 哈希**。显式标记、版本化、封闭集合的收窄读见证（包括将 `inbox_events` 读见证收窄到本次动作精确选中的事件 ID 与/或 `authority.bound` 事实，从而隔离不相关的兄弟 `authority.admission_applied` 回执）在同时满足以下五项条件时完全符合持久性与围栏不变量（同步落于 [durable-state.md#canonical-scoped-read-witnesses-20261129](../specs/durable-state.md#canonical-scoped-read-witnesses-20261129)）：
   - **封闭类型化选择器**：选择器属于经校验动作计划派生的封闭枚举，绝不接受调用方或对端传入的任意 SQL 谓词；
   - **捕获与物化同谓词对称**：捕获端（savepoint 前后）与接收端物化（`IMMEDIATE` 事务内）执行同一谓词并核对精确行集与缺席证明；
   - **物理写封闭与禁止隐式读**：保留 `preupdate_hook` 物理写约束，并拒绝任何通过触发器或视图间接读取已收窄表的路径；
   - **显式版本升级**：引入新收窄读见证时提升对应行 schema / codec / `ARCHIVE_SCHEMA` 版本，旧 reader 在发布前 fail-closed 拒绝，历史 codec 保持原整表语义；
   - **围栏与幂等零削弱**：不削弱 `subject_authority_bindings`、`authority.bound`/epoch/generation 核对、`subject_branch_heads`，以及每项动作自身的确定性 `commit-authority-admission-v1` 幂等键与本地 `control_materializations` 核对。
2. **未处置输入定义以 `#325` 为准**：[product-rulings.md](product-rulings.md#input-disposition-definition-conflict-20261112) 已更新为“已由 2026-11-17 Issue #325 解决”，[verification.md#verification-reconciliation-20261129](../specs/verification.md#verification-reconciliation-20261129) 明确 `AW13` 与 `§57.14` D 项按 `#325` 现行语义（未处置输入记为系统 `Deferred` + 显式无主体决定理由，按处置提交轮转，显式 `Ignored` 仍为终态）判定；历史迁移块 `SPEC:57.3`、`SPEC:57.13`、`SPEC:57.14` 保持原字节不变。
3. **Schema 版本正文对齐**：已将 `durable-state.md` 顶部 `ARCHIVE_SCHEMA` 段落与 `subject-runtime.md` `FrozenStepInput` 表格对齐到现行版本集。

   **2026-12-27 修订注记（本项的现行读法）**：本项在 2026-11-29 裁决时记录的是 `ARCHIVE_SCHEMA = 15`（识别 `2–7` / `10–15`）与 `FrozenStepInput` 识别 `12–16`（新封口产出 `15` 或 `16`）。其后 schema 继续前移，现行 `origin/main` 源码为：

   - `crates/shenko-store/src/cognition_archive.rs:76` 的 `pub const ARCHIVE_SCHEMA: u32 = 17;`；同文件 `:80` 的 `pub(crate) const DELTA_SCOPE_SCHEMA: u32 = 17;`；同文件 `:91` 的读取器准入匹配 `2..=7 | 10..=ARCHIVE_SCHEMA`。
   - `crates/shenko-subject/src/loop_runner.rs:613` 的 `if !matches!(input.schema_version, 12..=20)`；同文件 `:3005-3006` 的 `let schema_version = if … max_output_tokens.is_some() { 20 } else { 19 };`。

   `docs/specs/durable-state.md:131` 与 `docs/specs/subject-runtime.md:157`（`schema_version` 行）的非冻结正文已随之更新（现行分别为 `ARCHIVE_SCHEMA` is 17、识别 `2–7` 与 `10–17`，以及 `FrozenStepInput` 识别 `12–20`、新封口产出 `19` 或 `20`）。阅读本项时以本注记的版本集为准；不得据 2026-11-29 的旧数字判定现行合同。历史 `<!-- migrated-contract: ... -->` 块仍保持原字节不变。

<a id="reconcile-cross-spec"></a>
## 5. 其他 S2 跨规格对齐（Web UI / Proto-UI、插件与 S2 QQ 验收）

1. **Web UI 与 Decision 0010 / Decision 0008 对齐**：
   - [Decision 0010](0010-proto-ui-adapter-and-compiler-source-compatibility-2026-11-25.md) 是 [§21.2](../specs/web-interface.md#spec-21-2) 与 [§40.4](../governance/development-contract.md#spec-40-4)（“持续跟随 Proto-UI 主线”与 2026-11-13 compiler 目标）的现行兼容裁决：上游 `#1915` 删除旧编译器后，当 Shenko 将 pin 越过 `#1915` 时，Shenko 仅有的 2 个本地 Prototype（`shenko-control`、`shenko-detail-drawer`）同步迁回 `@proto.ui/adapter-react`，与上游 shadcn family 同路跟随主线，而不是因此停滞 pin 追踪或伪造编译器产物。`web-interface.md` 已补充指向 Decision 0010，并在 [contracts.json](../contracts.json) 与 [INDEX.md](../INDEX.md) 登记 Decision 0010 与 0011。（注：`docs/governance/development-contract.md` 归属治理文档，本轮不改写其字节，阅读 `§40.4` 时以 Decision 0010 为准。）
   - `web-interface.md` 非冻结第 5 节的过期描述已与现行决定对齐：输入框采用 [Decision 0008](0008-files-encounters-attachments-2026-11-19.md) 的单发送入口（无独立 Steer 按钮/切换开关）；`Rich` 按 `UI-S11` 与 `§57.14` 渲染真实 `SemanticDocument` 组件（不再写成“显示节点树 JSON”）；图片附件在绑定 provider 声明 vision 能力时按 Decision 0008（2026-11-20）向请求投影静态 PNG 帧，否则如实保留“无图像输入”文本事实。
   - `verification.md` 冻结的 `§57.14` 曾提及 `<head>` 内联脚本实现首帧防闪暗，现行 CSP（`script-src 'self'`）下已由外部阻塞脚本 `/assets/theme-bootstrap.js` 履行同一 `UI-S12` 义务。
2. **原生插件与通用组合的分工（`§18.1` vs Decision 0009 §1）**：
   - [plugins.md §18.1](../specs/plugins.md#spec-18-1)（“常用执行能力优先包装成原生插件”）与 [Decision 0009 §1](0009-agent-loop-tools-and-self-optimization-2026-11-20.md)（“通用组合优先，专用工具只在满足五项判据之一时才建”）采用两阶段分工（同步落于 [plugins.md#plugin-vs-composition-reconciliation-20261129](../specs/plugins.md#plugin-vs-composition-reconciliation-20261129)）：**第一阶段**按 Decision 0009 §1 判断是否需要专用工具，不满足五项判据则优先用通用脚本/REPL/WASM/远端座席组合；**第二阶段**一旦满足判据需要专用工具，再按 `§18.1` 优先实现为 Shenko 原生插件（而非另起外部 MCP/常驻 wrapper 进程），并在 `§18.2` 帮助说明中记录对应的 Decision 0009 判据。
3. **S2 QQ 渠道验收与 `§57.15` 对齐**：
   - [verification.md §29](../specs/verification.md#spec-29) S2 阶段写明默认 NapCat，而 [channels.md §57.15](../specs/channels.md#spec-57-15) 在移除 SnowLuma 后将官方 QQ 机器人排至第二位。现行读法（同步落于 [verification.md#verification-reconciliation-20261129](../specs/verification.md#verification-reconciliation-20261129)）：S2 `V1-01`/`V1-10` 要求运营者配置并验证一条真实 QQ 往返通道，默认采用 NapCat；若目标部署显式配置官方 QQ 机器人凭据并满足对应消息/媒体/回执能力，也可作为 S2 真实 QQ 通道验收对象，但 `local_protocol` 始终与 `verified_real` 严格分离。

<a id="open-product-judgments"></a>
## 6. 仍可由 Owner 确认的产品取舍（不阻塞 S2 推进）

以下三项已有清晰的工程默认，不阻塞当前 S2 交付；若 owner 有不同偏好，可在后续裁决覆盖：

1. **`pi-ai` `profile_default` 的默认开启策略**：工程默认对通用 OpenAI-compatible HTTP 绑定开启 `profile_default` 方言平滑（带显式 provenance、可逐绑定覆盖、且严禁推导能力或计价 effort）；若 owner 更倾向“仅显式 opt-in 才启用方言默认”，可改为按 binding 显式开启。
2. **本地已有 `tmux` 可写接管的入口形态**：工程默认保留 `seat.attach.local` v1 为只读观测，把本地可写接管（#12）作为独立显式动作/版本（带 v2 writer lease 与 `check_and_input=best_effort`），避免隐式提升只读绑定；若 owner 希望单一接口按 `mode: read_only | writable` 分派，可作为 v2 接口形态确认。
3. **自更新编译缓存包装器（如 `sccache`）是否默认启用**：工程默认将其设为显式 opt-in（须完整密封包装器身份、输入摘要与命中观测，同时保持全新 `.shenko-builds/<build_id>` 输出树），首版缓解优先依靠可配置 `--target-dir`、`--jobs` 与有界有限超时。
