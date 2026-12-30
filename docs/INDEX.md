# Shenko 文档索引

## 权威关系

最新明确用户决定控制目标；[领域合同](specs/architecture.md)定义行为及其 Why，当前源码和真实运行证据说明实现状态。根 `SPEC.md`、`WHY.md` 已退役为导航，不能作为内容来源。实现 Agent 从本索引进入具体文档，引用实际标题/锚点，不再写“完整合同见 SPEC §…”。

[内核合同](specs/kernel.md)规定九条不变量，回答哪些规则属于内核、哪些是默认安装并可以替换的参考插件；其余领域合同各自在开头标明相对内核的定位。既有领域义务保持有效，不能通过新内核文档的优先级减损或改写。结构差距与代码的收敛步骤列在[内核合同的差异一节](specs/kernel.md#与现行合同的差异)和[内核收敛计划](development/kernel-convergence.md)。

[迁移决定](decisions/0005-domain-contract-migration-2026-11-11.md)说明保全与边界；[机器映射](contract-migration.json)连接旧章节和现行目标。原编号仅为稳定追踪标识，不要求读者往返单体规格。历史归档不是当前指令。

## 当前入口

- [决定 0016：记忆是一本有页名的笔记，不是一堆编号文件（2026-12-30）](decisions/0016-memory-pages-2026-12-30.md)。
- [决定 0015：统一的 WASM 空间——一条版本链、一种文件形状、一个 shell、可独立更新的插件（2026-12-23）](decisions/0015-unified-wasm-space-2026-12-23.md)。目标合同，逐步实现；与旧条款冲突处以它为准。
- [决定 0014：文档化记忆、主体自主整理与全麻式维护（2026-12-14）](decisions/0014-document-first-memory-2026-12-14.md)；[记忆目标合同](specs/memory.md#document-first-memory-20261214)、[维护边界](specs/self-update.md#cognitive-maintenance-20261214)、[只读家园](specs/web-interface.md#cognitive-files-20261214)。所有者日常只读，主体自行维护；新目标尚未运行验收。

- [内核合同](specs/kernel.md)：先读这一份。九条不变量，每条带意图、前提、可观察效果、灵活边界、失效条件、来源，以及当前实现状态。
- [内核九条与参考插件](decisions/0007-kernel-and-reference-plugins-2026-11-11.md)：上述合同的来源与边界。
- [内核收敛计划](development/kernel-convergence.md)：代码向内核合同收敛的步骤；[依赖边界基线](state/kernel-boundary.json)由 `scripts/check_kernel_boundary.py` 检查，只查结构。
- [AGENTS](../AGENTS.md) 与 [shenko-dev](../.agents/skills/shenko-dev/SKILL.md)：开发哲学与协作。
- [实现地图](IMPLEMENTATION_DOCS_MAP.md)：调用点与实现缺口，不冒充运行验收。
- [Android 端侧 Agent 能力扩展（2026-12-05）](specs/mobile-runtime.md#mobile-agent-extension-20261205)：后台独立显示与 Root Sidecar、结构化 UI/中文输入、后台恢复、原生入口及 MOB-AG-01–08 验收；新增目标未冒充已实现。
- [构建来源与 CI](development/build-provenance.md)：固定工具链与依赖锁、离线安装所需缓存、前端摘要清单，以及六个必需 CI 检查各自验证什么；是方法说明，不是产品验收。
- [Poppy：身份、账号与商务接入](specs/ecosystem-adapters.md#poppy-foundation)：Issue #297 的可选安装、公开身份托管、节点凭据、原生账号/API/UCP 接口与未知结果恢复边界。
- [DSH 工具插件兼容 v0](specs/ecosystem-adapters.md#dsh-tool-compat-v0)：2026-11-20 作者请求的部分插件复用；可选 Node/Cordis 工具宿主经既有 MCP 接入，支持范围、安装与验证边界见[使用说明](../adapters/dsh/README.md)。
- [可选外部历史研究](specs/external-history.md)：Obelisk 查询、完整原文归档、可追溯引用；[实施 TODO 与验收](development/obelisk-history.md)。
- [持续学习与联邦学习研究储备](research/federated-continual-learning.md)：源码边界、同基座聚合与异构迁移、一手文献、离线代数探针及后续实验；研究准备不代表参数训练或效果验收已完成。
- [工作区工具组合](specs/workspace-tools.md)：读取、搜索、创建及可配置的 replace / hashline 编辑插件；[暂定默认、可运行诊断与证据](development/workspace-tool-defaults.md)。
- [完整交付合同](governance/COMPLETION.md)：正式范围及证据等级。
- [后台自我修改与即时消息优先](specs/subject-runtime.md#background-self-modification-and-interactive-ingress--2026-11-17)：2026-11-17 作者明确要求，消息持久接入、有限后台任务、真实打断边界与主体故障隔离。
- [主体知情：运行时替它做的决定要告诉它](specs/subject-runtime.md#the-subject-is-told-what-the-runtime-decided-for-it--2026-12-09)：2026-12-09 owner 要求“模型应该有知情权”；待处理积压、再次呈现、恢复分支、被拒回复、未知推理结果、未送达附件与提醒所指工具都在主体自己的上下文里如实说明。
- [需求索引](requirements/README.md)汇集现行需求、行为、来源与具名验收，包括 Android 端侧扩展。
- [用户原话](requirements/user-sources.md)、[裁决记录](decisions/product-rulings.md)、[追踪矩阵](requirements/traceability.md)、[设计来源](requirements/design-provenance.md)。
- [覆盖账本](state/coverage.json)与[运行证据](evidence/)：候选及验证状态。
- [历史归档](history/)：不可用旧方法覆盖新的明确决定。
- [默认称呼：需要称呼对方时用小写的 user](decisions/0013-default-address-user-2026-12-06.md)：owner 2026-12-06 的逐字决定；规则句同时落在 `subject.frame` 种子（升到 `0.2.0`）与编译回退 `SUBJECT_CONTRACT`，以及真实模型配对实测的结果与边界。
- [S2 规格矛盾审查与合同对齐](decisions/0011-s2-spec-reconciliation-2026-11-29.md)：2026-11-29 对 `pi-ai` provider compat smoothing、已有 `tmux` 座席接管围栏、A/B 构建隔离与超时、Canonical Store 收窄读见证（#266）、`#325` 未处置输入及跨规格漂移的统一对齐。
- [Proto-UI Adapter 与编译器源码兼容](decisions/0010-proto-ui-adapter-and-compiler-source-compatibility-2026-11-25.md)：2026-11-25 上游 `#1915` 移除旧编译器后，跟随主线与本地 2 个 Prototype 迁回 Adapter 的工程裁决。
- [工具取舍与开发循环自身的耗时](decisions/0009-agent-loop-tools-and-self-optimization-2026-11-20.md)：owner 2026-11-20 的决定。通用组合优先，专用工具只在有判据时才做；开发循环按阶段记录耗时，工具链也属于改进对象。
- [文件视图、主体相遇、附件与 iMessage 质感](decisions/0008-files-encounters-attachments-2026-11-19.md)：owner 2026-11-19 的逐字决定与工程合同：类 Finder 的文件视图跨家园、节点与网络挂载；主体之间的路过交换与能力共享；Reddit/X 渠道；附件输入；编译模式与 Messages 质感。
- [默认元感知与元 awareness 接续](decisions/0006-meta-perception-continuation-2026-11-11.md)：Issue #279 摘要的工程合同；原始用户决定全文尚未取得，实现与模型效果仍需各自验收。
- [§58 主体自观察、策略派发与能力状态](specs/self-observation-and-policy.md)列出追加的七项需求及十四个验收场景。

## 领域合同

按[领域与拥有者](IMPLEMENTATION_DOCS_MAP.md#领域合同)选择本次修改涉及的合同；正文、接口、失败和恢复一起阅读。认知单元可直接进入[为何分开安装](specs/cognition-units.md#why-6)、[安装与依赖](specs/cognition-units.md#spec-45-10)、[元概念与版本](specs/cognition-units.md#spec-51)或[有限沙箱比较](specs/cognition-units.md#measuring-a-unit-the-finite-sandbox-comparison)。长篇条款按问题查阅，不把每份全文都变成每次修改的前置阅读。

## Why 按领域阅读

完整的 [Why 导航](IMPLEMENTATION_DOCS_MAP.md#why-按领域阅读)与领域列表放在同一张地图。每份合同先说明意图与边界，再链接细节；修改某条行为时读取其完整条款和相关验收，不减少已有义务。

## 章节迁移导航

[旧章节到现行条款的完整映射](IMPLEMENTATION_DOCS_MAP.md#章节迁移导航)保留每个入口；[机器映射](contract-migration.json)保存原件、块与哈希。旧章节编号是来源身份，不能代替现行合同。

## 现行合同清单

[contracts.json](contracts.json) 枚举现行合同文档，消费者读取每份文档全文，包括迁移标记外的新条目。新增合同文档时同步此清单与机器索引。历史迁移映射只证明原件保全和去向，不规定未来合同边界，也不要求新条目虚构旧章节。
