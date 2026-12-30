# Shenko 记忆 — 功能合同（memory.md）

**内核定位。** 参考插件，建立在[内核合同](kernel.md)之上。记忆必须能回到原始事实（[内核 3](kernel.md#kernel-3)）；它向上下文提供材料的路径属于钩子架（[内核 7](kernel.md#kernel-7)）。


<a id="why-5"></a>
<!-- migrated-contract: WHY:5 -->
## 为什么记忆必须能回到原始事实

摘要、向量索引、主动提醒和 compact 都是为了更容易想起关键材料；它们不是唯一真相。原始 session、文件版本、消息、结果与证据需要能按 ID 找回。选择性提醒可以在该想到时帮忙，研究 child 可以从最好结果重新开始，主体的个人经历不因此被清空。见 [§12](memory.md#spec-12)、[§14](research-memory.md#spec-14)。

默认长期保留文字、音频、帧和产物，是因为丢掉的真实经历可能无法再造。空间不足时由主体自主决定归档、迁移或遗忘；先证实新副本存在，再处理唯一副本。升级允许 breaking change，并优先付磁盘成本保留旧副本。见 [§9](self-update.md#spec-9)–[§10](durable-state.md#spec-10)、[§28](../decisions/product-rulings.md#spec-28)、[§41](architecture.md#spec-41)；U20。

<!-- /migrated-contract: WHY:5 -->

适用条款：[§10.3](memory.md#spec-10-3)、[§10.4](durable-state.md#spec-10-4)、[§10.5](memory.md#spec-10-5)、[§12.1](memory.md#spec-12-1)–[§12.4](memory.md#spec-12-4)、[§45.12](memory.md#spec-45-12)；需求 R006、R010、R014、R015、R041、R043、R050、R065、R066、R104、R111、R113。本文是稳定的功能/接口/错误/恢复合同，不是任务板。

## 1. 职责边界

记忆层负责：请求的持久接纳（intent）、提交为可检索记忆条目（entry）、按段查找（[怎样查](#memory-search-20261230)）、语义遗忘（tombstone）、真实取代（supersession）、写到记忆页（[决定 0016](../decisions/0016-memory-pages-2026-12-30.md)）与二进制对象指针（[§10.5](memory.md#spec-10-5)）。SQLite 台账 + CAS 是真相；条目是不改的原始记录，主体读到的当前记忆是[页](#document-first-memory-20261214)。

不负责：原始会话存储（raw session，Ledger/ArchLedger）、受众过滤（[§6](subject-runtime.md#spec-6)/R104：无 audience ACL）、研究 worker 的 bank/intervention（ArchResearch 在同一合同接口上扩展）。

## 2. 数据模型（store/src/memory.rs + migrations）

`memory_entries`：`entry_id, agent_id, kind(开放知识种类), content, source, source_ref, applicability, confidence, scope, record_revision, created_at_ms, updated_commit_seq, deleted(bool tombstone), superseded_by, supersedes, git_commit, git_path`。

- `kind` 是开放知识种类（"note"、"commitment"、"insight"、"reflection"…），**不是**操作。操作种类（save/correct/forget/recall/reflect）只存在于 intent 行（`memory_intents.kind`，常量 `MEMORY_OP_*`）。2026-11-06 起，这个开放字符串保留为可学习的自由标签，只作提示。fact 与 conclusion 不是两种 kind；差别是理由停在何处（[51 认知元概念：内容、态度与理由](cognition-units.md#spec-51)）。默认检索只返回当前存活修订，并对属于修订链的事实附带 `revision` 投影（`latest_entry_id`、`old_version_count`、`latest_modified_at_ms`）；旧修订正文不随默认检索返回，按 `entry_id`/lineage 读取。该投影是默认展示规则，不改变"默认隐藏旧行"的检索边界，也不改写任何历史字节。
- tombstone 单调：`deleted` 只增不改回为假（语义遗忘是叠加标记，不是删除行）。被取代条目保留原文。
- `record_revision` 在每次写入 +1；`base_revision` 不匹配当前 revision 时是持久冲突，不是静默覆盖。

`memory_intents`：完整请求信封（`MemoryIntentRequest`）——operation、knowledge_kind、scope、content、content_ref(CAS)、entry_id、supersedes_entry_id、applicability、confidence、base_revision、idempotency_key、sources、state(accepted|committed|failed|conflicted)、reason。`idempotency_key` 按 (agent_id, key) 幂等：同 key 重放返回既有行；信封字段不一致是持久冲突。

CAS 定位符跨节点比较使用内容寻址尾段（`<ab>/<cd>/<64hex>`，`portable_locator`）；节点本地路径差异不构成冲突（R113 合并）。

## 3. 操作语义

- **retain/save**：接纳（持久 `accepted` 行 + 内容封入 CAS）→ worker 提交（写入 entry、intent 置 `committed`）。accepted ≠ remembered（[§12.2](memory.md#spec-12-2)）。
- **reflect**：knowledge_kind 默认 "reflection"，必带来源（sources）。
- **correct**：新 entry 的 `supersedes` 指向旧 entry；旧 entry 保留原文、`superseded_by` 回填、`record_revision`+1。拒绝取代已删除/已取代/不存在的条目。`base_revision` 不匹配 → `conflicted` 持久行 + commit_log，两侧证据都保留。
- **forget**：绑定目标 entry；提交时 tombstone 标记。原文通过 `read` 永远可读；`search/list/recall` 默认不返回（`*_including_retired` 返回并带状态）。
- **recall**：按段查找，规则见[怎样查](#memory-search-20261230)。主体、knowledge_kinds、scopes 与 retirement 条件先于 limit 生效，不能先取若干条再过滤造成假空结果；给了 knowledge_kinds 或 scopes 时只剩由条目写成的段落。`include_retired=true` 同时包含 forgotten 和 superseded，保留各自状态。无 audience ACL（[§6](subject-runtime.md#spec-6)/R104）。文字为空时返回最近的条目。

主体自存路径（`settle_subject_memory`）是刻意的不带 sidecar 表示，不算损坏；认知对账（cognition.rs）将其排除在绑定缺口之外。

Store 的持久操作协议由 `MEMORY_OP_*` 定义；未知操作在接纳前以 typed conflict 拒绝，不限制知识的开放 `kind`。库侧 pending 枚举仍包含旧数据中已接纳的未知操作，worker 将其结为 `failed` 并保留原操作和原因，不能把它默认为 save。`recall` 走只读查询；送进写入 worker 的 recall 请求明确结为 failed，不生成记忆条目。reflect 明确走产生条目的路径，保留自己的操作及知识标签。

主体自存 settler 只兑现 `shenko.memory/sqlite-save/1` 的 save。它直接枚举有界的 ready 主体队列，核对请求身份、owner、scope 与封存内容；不通过 inner join 隐去缺失的 memory 行。某项 payload、操作或请求绑定不可兑现时，该项原文不变、主体 intent 置 blocked，并将仍 accepted 的 memory 行置 failed；同一事务写入原因和原始 memory receipt，继续结算批内其他项。终态 memory 行不被覆盖。数据库及提交失败仍使事务失败，不能被伪装成单项已处理；返回数只计算实际 committed 的记忆。

## 4. 接口

Rust（`shenko-memory`）：
- `MemoryBackend` trait：`retain/reflect/correct/forget/recall/read/lineage/flush/health`。可替换后端（R010：QMD/OpenViking/Hindsight 等是同一合同的其它实现）。
- `StoreMemoryBackend`：台账真相实现；`with_knowledge(git)` 附加页所在的 Git 仓库，用于健康状态。
- `MemoryRequest`（完整信封）、`RecallQuery`（无受众）、`MemoryHit`（页、标题、整段文字、命中的词、对应的条目）、`RetainOutcome`/`ForgetOutcome`/`MemoryHealth`/`FlushOutcome`。
- `MemoryWorker` + `MemoryWorkerPlugin`（Cordis）：常驻 drain，间隔 5s，token 关闭即停；不阻塞主体循环，不持台账写锁。
- `GitKnowledgeStore`：`open(data_dir/memory)`（缺 `.git` 时初始化，恢复复制来的数据目录同样成立）、`record_pointer`、`health`。

原生 child（shenko-exec-host/src/memory_task.rs；在 WASM 空间里也可以用普通 unix 工具直接查 `/memory`）：
- `memory.query/v1`，只读、仅本主体（task.agent_id 必须是活体主体分支）、有界。op：
  - `search`：`{"op":"search","query":"…","knowledge_kinds":[],"scopes":[],"include_retired":false,"limit":8}` → hits：整段文字、所在的页 `page`、标题、命中的词 `matched`；由条目写成的段落另带 entry_id、出处与 supersession_status。
  - `read`：`{"op":"read","page":"people/小明.md"}` → 整页；`{"op":"read","entry_id":"…"}` → 一条的原文（含已遗忘的）。
  - `lineage`：`{"op":"lineage","entry_id":"…"}` → 取代链。
- 观测经 `record_external_evidence` 密封原始结果；规范化超 480KiB 时以 `normalized_result_too_large` 显式失败，不截断冒充。

## 5. 运行时接线（bin/shenko）

启动时：注册 `MemoryHandler`（NativeTaskHandlerPlugin，prompt section 自动呈现给模型）；以 `data_dir/memory` 打开 `GitKnowledgeStore`；spawn `MemoryWorkerPlugin`。模型经 `[delegate:memory.query:1]` 使用；worker 处理图书馆侧（`pending_library_memory_intents`，排除主体自有 intent）的异步提交。

## 6. 错误与恢复

- 冲突（base_revision/信封不一致/idempotency 重放字段不一致）：持久 `conflicted` 行 + commit_log；无写入发生；双方证据保留供主体裁决。
- 处理失败：intent 行 `failed` + reason；重放返回 `AlreadyProcessed`，不重复副作用。
- 某一页写不进去：条目已提交，不回滚；原因记入 `memory_document_migrations`，隔 10 秒起逐次加倍、最多一小时后重试，不影响其他页。
- 断电或被杀后：启动时打开记忆仓库会清除中断的 Git 命令留下的锁文件，读不出的索引从最后一次提交重建。打开仓库的只有拥有该安装的运行时，此时没有正在执行的 Git 命令。
- 崩溃恢复：`process_intent` 以 `memory_intents` 持久状态为准重建 in-process 队列（`process_all` 同时 drain 队列与 durable pending）。
- 跨节点归档导入：定位符比较按内容尾段，相同的 bytes 不产生冲突。

## 7. 显式未覆盖

- 研究 worker 的 MemoryInterventionPolicy/bank（ArchResearch，在同一 `MemoryBackend` 合同上实现）。
- 原始会话历史检索：今天的入口是 `history.query`；目标另有只读的 [`/history`](../decisions/0015-unified-wasm-space-2026-12-23.md#shape) 文件树，尚未实现。
- 受众/亲密度过滤：合同层面不存在（[§6](subject-runtime.md#spec-6)/R104）。

<a id="spec-10-3"></a>
<!-- migrated-contract: SPEC:10.3 -->
## 10.3 默认 Git 记忆和私有仓库

首次启动创建宿主 memory 目录，初始化本地 Git，并挂载为 guest 的 /memory。目录的实际位置可配置。factory 恢复把原目录改名保留到备份，不删除。文件化记忆与知识由主体自己组织与发布，worker 只应落实主体已接纳的变更（今天的缺口见[实现状态](#document-first-memory-20261214)），保留出处引用和 schema；SQLite 原始事件独立存放，不将持续变化的数据库二进制每轮提交进 Git。

GitHub/Gitea remote 支持私有认证、多个仓库、read/write scope、pull 冲突和 token 到期。默认不创建公开仓库、不自动推任何远端。配置私库同步后，在授权范围内自动提交与推送；远端可见性变更、认证失败、同步落后要明确可见。SSH key、token 和会话凭据不进入普通 memory Git/snapshot。

二进制附件进入对象存储，Git 保存引用；用户选择 Git LFS 时记录其独立认证、配额与可用性。Git 与对象存储共享版本引用的完整性需要验证，不能成功 push Markdown 却遗漏实际附件。

<!-- /migrated-contract: SPEC:10.3 -->

<a id="spec-10-5"></a>
<!-- migrated-contract: SPEC:10.5 -->
## 10.5 二进制引用、提交和回收协议

采用“Git 文本 + 对象引用”作为建议默认：文本、Markdown、配置直接版本化；大音频、屏幕帧、向量和其他二进制由对象 provider 存储。自定义 pointer 记录格式版本、object/manifest ID、大小、backend namespace 与不含秘密的 key handle；标准 Git LFS 则使用其自己的协议，自定义 BLAKE3 pointer 不自动与 LFS 兼容。具体 hash/分块算法可换，不能把选 BLAKE3 当成已实现持久性或加密。[Git LFS spec](https://github.com/git-lfs/git-lfs/blob/main/docs/spec.md)

提交顺序是持久登记 intent、写完整对象闭包、确认本地持久化，再以预期旧 revision 发布 branch/head 和 receipt。对象在外部文件而 metadata 在 SQLite 时要处理两者间崩溃间隙。发布冲突显式保留候选；LWW 仅适用于明确选择该规则的路径，不能称 Merkle/CAS 天然自动合并。

远端同步先确认对象可取，再发布 Git ref/共享 root。区分 accepted、committed-local、replicated；Git push 成功不代表大文件已同步。凭据过期、payload 缺失、key handle 失效和远端不支持条件更新分别报告。默认本地 Git 仍能离线完整工作，不要求远端仓库作为唯一 durability 来源。

GC 保护活跃分支、保留的 Git 历史、原始会话附件、读者/transfer lease、pending 提交/上传、候选与上一代恢复闭包和 owner pin。基于一致 roots/epoch 标记，删除前处理并发新根；不能只扫当前 main 然后删掉正在提交的对象。失败实验分支可清理，但 research reset 不删原始证据。GC 有界运行，记录回执；满盘时不能先删唯一恢复闭包来腾空间。

SQLite 同步模式、底层 flush 行为和故障类型共同决定实际 durability；WAL、内容寻址和“对象不可变”都不能单独推出断电保证。提交中断、head 更新前后、receipt 发送前后、满盘与并发 GC 属于未来专项验收。[SQLite 原子提交](https://www.sqlite.org/atomiccommit.html)

<!-- /migrated-contract: SPEC:10.5 -->

<a id="spec-12"></a>
<!-- migrated-contract: SPEC:12 -->
# 12 会话真相源和记忆

<!-- /migrated-contract: SPEC:12 -->

<a id="spec-12-1"></a>
<!-- migrated-contract: SPEC:12.1 -->
## 12.1 数据模型与来源

建议宿主 SQLite 保存 append-only 原始事件及必要索引，主要实体为 agent/epoch、session、scope、window、task/attempt、event、tool receipt、operation/outbox、memory intent/revision、object ref、generation。每条事件有稳定 ID、顺序、时间、身份、可见范围和来源；完整大输出/附件在 CAS，事件保存 hash/ref，模型获得有限预览。

SQLite 原始事件是“发生了什么”的证据；Git 文件是明确整理过的知识与记忆，两者互相引用而不混同。summary、FTS、embedding 和 UI 投影可重建。模型猜测、用户陈述、工具观测、已验证事实与过时事实必须能区分；摘要不能将未证实陈述升级为事实。

采用短事务、单写入协调、合理 checkpoint，不让 worker 持有数据库写锁等待推理或网络。SQLite WAL 不放到不满足其共享内存/锁语义的网络文件系统；备份使用一致备份机制，不能只复制主 db 忽略 WAL。依赖要包含已知 WAL-reset 修复，并在开发时核对当前稳定版本。[SQLite WAL](https://sqlite.org/wal.html)、[备份 API](https://sqlite.org/backup.html)、[SQLite 变更记录](https://sqlite.org/changes.html)

<!-- /migrated-contract: SPEC:12.1 -->

<a id="spec-12-2"></a>
<!-- migrated-contract: SPEC:12.2 -->
## 12.2 记忆请求与提交

memory save 接收语义内容、source refs、scope、期望 revision 和幂等键，不接收任意文件路径、脚本或裸 SQL；按路径编辑文档走[文档化默认记忆](memory.md#document-first-memory-20261214)的候选与提交。运行时先持久登记 intent，返回 accepted/pending。memory worker 检索相关项、处理冲突、写文件/选定 backend、提交 Git 或 revision，再返回 committed/failed/conflicted 与出处。

**accepted 不等于 remembered。** 主体和 UI 只有收到 committed 回执才称“已记住”。需要 read-your-writes 时可以返回清楚标记的 pending overlay；任务承诺/权限等关键状态需要等待正式提交，普通补充知识可最终一致。SQLite intent、Git commit 与搜索索引不是一个天然跨系统事务，采用可重放的提交 ledger；崩溃后按 intent ID 找回 commit，补齐 receipt/索引，不重复写一条新记忆。

同一事实被多个 worker 更新时使用 base revision 与来源冲突检查，保留矛盾证据，不以最后写入时间无声覆盖。主体理解冲突并委派核实，不直接修改数据库解决。

<!-- /migrated-contract: SPEC:12.2 -->

<a id="spec-12-4"></a>
<!-- migrated-contract: SPEC:12.4 -->
## 12.4 遗忘、保留和隐私

区分研究 worker 的 context/workspace reset、语义记忆 forget 和真实 erase：reset 改变新尝试看见什么，semantic forget 改变默认回忆，erase 才删除内容。真实删除可来自 owner 指示，也可来自 D8 已授权的主体空间处置决定；前两者不自动删除原始会话、实验档案或外部效果记录。研究 reset 后新 worker 默认不被旧失败叙事重新填满，原始档案仍可按策略独立回查。

D8 已裁决：原始文字、录音和实际采集的屏幕帧默认永久保留，没有隐含 TTL；默认永久并非无限存储承诺。RetentionPolicy/ArchiveProvider 将空间、增长、可重建缓存、候选存储和预计迁移成本作为事件交给主体。主体可自主决定去重/压缩、迁往用户自己的网盘/对象存储/其他节点，或真正遗忘某些内容，不需要逐次询问用户。这些操作由 child/provider 执行，策略本身可继续改写。

| 意图 | 要求 |
| --- | --- |
| semantic_forget | 改变默认 recall/关系判断或标记过时，保留原文；与物理删档分开 |
| archive_move | 认证用户自有目标，传完整对象与 manifest，核对 hash、必要密钥引用并读回验证；可恢复后才释放本地唯一完整副本 |
| erase | 主体选择具体范围与原因，worker 删除原对象、索引、派生摘要和可控历史/备份，记录实际删除与尚不可达副本 |
| restore / merge | 先应用有效删除标记再开放旧快照；不复活已删正文，不用摘要再造后冒充原文 |
| GC | 保留活跃分支、迁移、恢复闭包、未决动作与归档 manifest 的根；不能按对象年龄直接清掉仍有用途的资料 |

真实删除的墓碑只保留必要身份、范围和效果记录，不保留本来要删除的秘密正文。它在断电恢复和分支同步中继续生效；明确重新创建的内容使用新事件。空间压力下可优先清理可重建缓存、再迁移原文，这只是可替换的建议策略，不能成为永远禁止主体选择遗忘的固定规则。Git 历史、备份和远端副本的删除能力分别报告，不能声称删除本地 key 就使所有副本消失。

预警应在耗尽前进入主体，预留必要控制/journal 空间；主体可提前委派无模型时也可执行的压力处置方案。若突发满盘且无可执行方案，记录真实捕获缺口，不静默删掉未被选中的唯一原始资料。长期兴趣与长期资料分开管理，研究 reset/compact 本身不触发 erase。

原始数据保存期限已裁决为默认永久，不再等待固定天数。Agent 的自主真实删除能力不把 compact、研究 reset、回滚或投票落选变成隐式删档；每种操作保留准确语义与可核对结果。

<!-- /migrated-contract: SPEC:12.4 -->

WASM 空间改为[版本链](../decisions/0015-unified-wasm-space-2026-12-23.md#secrets)后，erase 从最早含有该内容的节点起重写链，并保留新旧节点对照；其他节点上的副本另行报告。目标，尚未实现。

<a id="spec-45-12"></a>
<!-- migrated-contract: SPEC:45.12 -->
## 45.12 个性化适配、反思与自我推翻的插件合同

2026-10-26 用户明确要求个性化与反思插件化，并强调“它要能自我推翻”。本节扩展 [§45.7](cognition-units.md#spec-45-7) 的自主学习，不把特定认知策略、固定反思阶段或自动泛化规则写死在统一 Node 的最小核心里；尚未宣称产品实现或验收完成。相关跨包工作沿用 [#71](https://github.com/cyjin-yl/shenko/issues/71)、C10/C09/C17，不另造重复工作包。

个性化适配、反馈解释、反思与修正方法可以由独立 awareness、Skill 和代码插件组合，实现可替换、可停用、可演进。主体可即时理解和自我质疑，不要求每次先安装一个反思单元。底座提供版本、来源、事实与恢复机制；何时反思、采用何种假设和怎样调整行为由主体及其插件决定。

可复用认知保留情境、适用范围、原始来源、推断与实际证据的区别、版本、反例、置信与未知之处，以及被撤回或由哪个新认知替代的关系（supersession）。一次反馈可能只针对当前任务、某个受众或一个时段；不能自动升级为用户的全局永久偏好。新事实可以促成收窄、分情境、修订或推翻，修订理由可追溯，不靠删除反例把旧判断包装成一直正确。

跨节点同步既传当前认知，也传其证据历史、撤回状态和替代关系。迟到的旧 revision、离线节点回流或从旧备份恢复，不能让已被撤回的结论无声复活为当前规则；真正重新采用应形成带当前依据的新判断。重连时保留差异与不确定性，主体自主解释冲突，不按最新墙钟时间或复制副本数量认定真伪。适用的删除、遗忘与保留合同继续有效；保存修订谱系不创设“用户不能删除”的新原则。

同一观察在多个可信本地模型间传播只能算同一来源；独立环境复现、另取观察与模型复述必须区分。可以共享学到的解决方法，但每节点能力仍按 [§5.4.4](nodes.md#spec-5-4-4) 和 [§24.5](mobile-runtime.md#spec-24-5) 核实；认知传播不复制实际授权或成功运行事实。

<!-- /migrated-contract: SPEC:45.12 -->

<a id="spec-45-12-1"></a>
<!-- migrated-contract: SPEC:45.12.1 -->
### 45.12.1 可判定结果与剩余工作

后续实现应证明：针对局部反馈形成有限适用认知；遇到反例能够自主撤回或替代；离线重连/旧版本回流后仍能识别撤回与 supersession；多个节点转述同一证据不被误计为独立验证；同一插件在不同节点的能力差异如实显示，bundle 后未授权或服务未运行不假报 ready。复用现有任务、记忆、包和同步机制，不为每条认知新建数据库或审批流程。

当前只完成设计表达。认知同步、节点能力发现、各移动 OS/应用后端、root/Shizuku/Dhizuku 集成及 SQLite 实际读取仍需对应源码、环境和结果证据；设计、静态资料核查、构建、真实运行与容灾验收分别记录。

<!-- /migrated-contract: SPEC:45.12.1 -->

### Git 知识库的本地投影进度

`sync_pending` 按请求的 agent 枚举尚未投影的记忆修订，使用条目 ID 分页，包含已退休修订。写入并核验 Git 文本后，安装实例才确认该条目的确切修订。导入的 Git commit 和路径只记录出处。它们不能确认本次安装的投影进度。单条投影失败后，当前扫描继续处理后续条目。旧修订的确认不能覆盖同步期间产生的新修订。

### 安装 CAS 的发布与回收互斥

安装内的 Store 写入先取得实际 CAS 的共享发布许可，再发布引用该 CAS 的持久根。导入、导出、预备副本与接任沿用原许可，直到最后使用者完成或放弃。嵌套阶段核对实际 CAS 身份并借用原许可，避免在排队的排他回收请求之后重新申请共享许可。

回收入口必须以同一实际 CAS 的排他围栏隔离发布。围栏内的根读取使用只读入口，包含所有适用的根生产者和仍有效的排除条件。发布许可和只读根入口独立于回收启用状态。

### 主体记忆请求的来源、修订与保密事实

`[remember]` 的纯文本形式保持原义。主体需要保留出处、适用情境或取代旧事实时，可在同一行写 JSON：`{"text":"事实内容","knowledge_kind":"confidentiality_request","applicability":"当前关系与情境","sources":["conversation:来源"],"supersedes_entry_id":"旧条目 uuid"}`。`knowledge_kind` 是开放知识种类；`sources` 是主体选择的来源引用；`supersedes_entry_id` 保留旧正文并建立取代关系。缺少这些可选字段的历史决定仍按 `note`、无适用情境、无来源引用和无取代关系读取。

“请勿向某受众转述”可以作为带来源、范围与创建时间的保密请求进入统一记忆。主体日后可以保存新判断并取代旧请求。来源和受众描述只用于理解事实，不参与回忆准入，不形成永久 ACL、亲密度分数或信任阈值；面对另一受众时，主体仍能回忆该事实并自行决定是否表达。

<a id="document-first-memory-20261214"></a>
## 文档化默认记忆（2026-12-14）

[决定 0014](../decisions/0014-document-first-memory-2026-12-14.md) 是目标合同。前文 §1–7 描述原始条目与请求；条目的正文写到页上，页是当前认知的组织单位（[决定 0016](../decisions/0016-memory-pages-2026-12-30.md)）。这里在默认组织和写入方向上补充 §10.3、§12.2，不改变 §12.4、§45.12、原始会话真相和内核 3。尚无新运行验收。

### 家园与文档的所有权

默认 `/memory` 是真实的版本化 Markdown 文档工作面。首启可提供如下种子（除入口外均为可选示例，不能把目录当成固定知识分类）：

```text
/memory/
  MEMORY.md                 # 主体维护的短入口、当前重要知识和链接
  journal/2026-12.md        # 可选时间组织
  people/user.md
  projects/proto-ui.md
  research/editable-kv.md
  reflections/
  objects/                  # 受管的对象引用（非正文分类）
```

`/skills`、`/tools`、`/history` 将与 `/memory` [形状相同](../decisions/0015-unified-wasm-space-2026-12-23.md#shape)，但只读；尚未实现。

主体可自行创建/重命名/移动/拆分/合并文档、增删目录、修订/撤回内容与更新链接，无须 owner 批准。一个文档可以包含多条事实或结论，开放 kind、scope、来源和修订等语义仍可记录于文档或绑定元数据，不能因为不同主题而新增强制认知类别。日期格式、标题、分类和文档长度由主体决定。MEMORY.md 是可替换默认策略的入口，不必包含所有知识，不强制每轮注入全文。文件名不是永久身份；同一文档移动保留稳定身份及历史引用，旧链接可解析或如实显示已迁移。独立知识、反思、日志均属于同一记忆，不为 child 建长期人格记忆库。

owner 正常运行时只读（含 CLI、WebUI、远端入口）；可在对话中提供建议、事实和纠正，交由主体按自身判断修订，不从人类消息直接生成覆盖操作。唯一外部直接编辑例外见 [全麻式维护](self-update.md#cognitive-maintenance-20261214)，其事实与主体自产记忆明确区别。该约束作用于产品入口与受管认知状态，不假装能约束拥有宿主 root 的外部物理操作；发现未授权改动时保留候选并拒绝无声采纳。真实擦除仍服从 §12.4 与内核 3 的明确用户权利，不借普通编辑规避。

### 单一当前文档状态与可恢复提交

- 原始消息、工具结果、决定与回执继续由 Store/CAS 封存。记忆文档的**已提交版本**是默认语义记忆；SQLite 台账记录唯一当前文档树/版本、作者/主体或维护来源、来源引用及 intent/receipt，实际正文可按内容引用保存。Git/工作树、FTS、embedding、UI 与旧 entry 展示由此派生，不可独立成为当前知识。实际编码复用已有 Store/CAS、版本及受管文件能力，不要求新增专用数据库或逐段强制结构化。
- 主体使用现有可发现文件操作和受管提交路径；普通编辑体验应接近编辑 Markdown，而不是每次手填 UUID、JSON 信封或 SQL。实际操作仍绑定主体/分支、写入权、稳定 document ID、预期旧 revision/路径、操作 ID、新内容摘要及出处；支持创建、修改、移动、合并、拆分、撤回与一次多文档变更。文件写入只是候选；必须经一个可恢复提交链发布新树及正式回执。不能令直接 WASM 写入、Git push/pull 或编辑工作树绕过提交。
- `/memory` 的工作副本属于 WASM 空间的一条版本链，不另设版本机制；当前认知由[已发布的头与账本行](../decisions/0015-unified-wasm-space-2026-12-23.md#publication)决定。目标，今天 `/memory` 仍不在链内。提交的步骤是：先封存候选及引用闭包，再以期望版本提交当前树及 receipt，最后可重放地物化 Git/视图。所有读取只承认已提交版本或明确标记的 pending 工作副本。重启、并发、磁盘不足、Git 失败不能丢候选或伪造成功；多文档操作不得出现半拆分/半移动。接受、已提交、已投影、已复制各自可观察。
- 过时/矛盾材料允许并存为来源或待主体处理的候选；修订当前文档不改写已提交版本。删除文档或段落的语义遗忘应退休对应当前表示，不能因旧索引、Git checkout、复制副本、恢复根而复活；物理擦除另走既有合同。原条目的 tombstone、supersession、来源、稳定 ID、旧 revision 和旧历史读回能力保留；迁移不得把退休内容重新注入。
- 检索分两种：在 WASM 空间里用 `grep`、`ls`、`cat` 等普通 unix 工具直接查 `/memory` 工作副本，不另设专用查找命令，结果可能含未发布的候选，不能当作已发布的认知；面向已提交文档，可中文全文搜索、按路径/稳定 ID 读完整文档、按命中段落读回来源与修订，索引不可用仍能按已提交树读取。若兼容 recall/entry API 保留，必须读取同一当前文档版本或注明是历史，不并行维护互相漂移的两套当前知识。原有知识类型、scope 的过滤在 LIMIT 前生效；不增加 audience ACL。
- 多节点沿现有认知复制/权威机制保留文档树、版本、出处、冲突候选与退休标记。并发变更不按墙钟 LWW、不静默选择 Git 合并结果、不把远端 commit 直接当作本地主体判断。保留可合并差异，由主体裁决；节点尚未完成复制时如实披露水位和缺口。

### 自主整理与上下文

主体自行选择有意义的经历、主题、当前结论、反例和未解问题；可将整理交给有限 child，经同一 broker 和真实预算。默认策略可有轻量的整理机会（例如会话接续、积累或冲突出现），不要求固定凌晨时间、固定周期或每轮推理。整理不独立拥有长期目标，不阻塞即时 IM，不强迫整理全部经历，不将工作日志当作已验证结论。用来源链接回到原事实，区分推断、观察、承诺和不确定性；未获知的事实不能伪造。当前的 context/检索机制继续可用，按 [上下文合同](context-policies.md#document-memory-context-20261214) 选择性使用文档。

### 条目怎样到页上

`remember` 的 `page` 写页名；省略时写进当天的 `journal/YYYY-MM-DD.md`，取代旧条目时写在旧条目所在的那一页。每条在页上是一段，标题行带时间与条目编号。被取代的段落就地换成新的，被遗忘的段落离开页面，主体把它搬到或抄到别的页也一样；读不出来的页保持原样，不挡住别的页；主体改写过的文字不再自动改动。一页约 32 KiB，满了续到 `名字-2.md`。

页名可以有目录，不能用 `..`、空的一段、反斜杠或以点开头的文件名，也不能放在 `knowledge/`、`objects/`、`legacy/` 下。

页出现之前，每条各占一个文件。它们按记下的日期搬进日记页，不猜主题；已被取代或遗忘的不再上页，按编号仍可读回。搬完后 `legacy/` 与 `knowledge/` 从当前树移除，字节留在历史里。

<a id="memory-search-20261230"></a>
### 怎样查（2026-12-30）

- **查的是段，给的也是段。** 已发布的页按 `#`、`##` 标题切成段（代码块里的 `#` 不算标题，过长的一段再切开），结果是完整的一段和它所在的页，读的人不用再开第二次。主体直接写在页上的文字同样查得到。还没上页的条目先按原文查，不因等待而消失；`include_retired=true` 时已取代和已遗忘的条目也按原文查。
- **怎样算像。** 中文按相邻两字切词，外文按整词、不分大小写；用 BM25 排序，页名和标题里的词算两倍。词和整句都可以查：一句话里常见的字几乎不计分，少见的词决定名次。引号里的内容必须一字不差；哪里都没有时，照普通的词查。
- **得分可以跨记忆量比较。** 1 分约等于命中一个别处都没有的词。
- **索引只是缓存。** 它在内存里，由已发布的页和台账直接建成，每次查找前只重读摘要变了的页；不写数据库，坏了、旧了都不会留下来。
- **自动回忆用同一套查找。** 每条新消息单独查一次，取得分不低于 `min_query_score`（默认 1）的段落，合起来最多 `max_query_hits` 条，已经列在“最近记下来的事”里的不重复。先看场合尚未实现。
- **说话的人先带出来。** 每个说话的人最多一条，合起来最多 `max_people`（默认 3）人：标题或首句写着这个账号或名字的笔记优先，其次是正文提到的。每条写明是账号对得上，还是只有名字一样；同名绝不当成同一个人。账号按它所在的平台认：同一轮里两个平台恰好有相同的账号时，账号不算数；渠道没说明是不是主体自己发的消息，不当成别人。名字只有一个字的只按账号认。2026-12-30 用一份真实群聊（162 条消息、24 个人）量过：99 条翻得出笔记，73 条的笔记主要就在讲这个人，26 条是提到，没有一条讲的是别人；让真实模型带着和不带着它各回 48 次，带着更像认识对方的 20 次，不带更好的 11 次，一样的 17 次，两边都没有把别人的事安到说话的人头上。
- **同一张图也认得。** 笔记的出处写了某条消息的事件编号（整个，或写明是 event 的前八位且只对得上一条）时，不论消息来自渠道还是网页，落库时把那条消息里图片的内容编号一并记进出处。同一张图再出现，哪怕一个字也没有，自动回忆也会带出这条笔记。按字节认，截图或重新压缩过的认不出；没写事件编号的笔记不补。梗没有另外的表或工具：就是普通的页，写在哪一页由主体决定。

选定这套做法的依据：在一个运行中的主体的 649 条真实记忆上，用另一个模型为其中 160 条各出一个问法，看前五条里有没有它。

| 问法 | 旧（整句或词匹配，按时间） | 新 |
| --- | --- | --- |
| 关键词 | 88% | 100% |
| 说不准原话的一句 | 1% | 80% |
| 聊天里的一句（自动回忆） | 3% | 76% |

问题由记忆本身生成，所以真实命中率会低一些。另取 121 条真实收到的消息，由模型判断带出来的段落是否有用：旧做法 133 条里 93 条有用，新做法在默认门槛附近 297 条里 188 条有用；有用的多了一倍，有用的比例从 70% 降到 63%。

再让主体所用的模型拿着新旧两份工具说明从头答 80 题：查了记忆的由 36 次升到 53 次，答出笔记内容的由 52 题升到 59 题。没查却答对的也算在内，所以这个数字包含模型自己的常识。

### 实现状态（2026-12-15，issue #566）

文档工作面已在 `shenko-store` 的 `memory_documents` 台账与 `shenko-memory` 的
`document` 模块落地：主题文档的创建、修订、移动、拆分、合并与退休都由主体自行
决定，默认入口 `MEMORY.md` 只在仓库与台账都没有文档时播种一次。任何文件写入只是
候选：候选先封入 CAS、按主体与分支登记持久 intent（含预期树版本与出处），再一次性
提交整组路径、核对已提交字节并写入回执。按合同，裸文件或外部 Git 变化不能自行成为当前认知；现有实现尚未做到：常驻 worker 会把在受管 memory 目录观察到的改动当作主体的改动发布，与[决定 0015](../decisions/0015-unified-wasm-space-2026-12-23.md#publication)不符，待修。合同要求：
未纳管的工作树改动与外部 head 都被拒绝并保留候选，中断在 Git 提交与台账落账之间
的发布按"仅本组路径差异"恢复。条目写到页上由 `shenko-memory` 的 `pages` 模块完成，
`memory_document_migrations` 记下每条所在的页、失败原因与重试次数。中文全文检索、按路径/稳定 ID 读回、版本
导航均基于已提交版本；并发发布、重启与回放都保持唯一当前树。

### 验收（目标；实现状态见上节，逐项验收证据待取得）

- DOCMEM-01：真实首启、重启、既有数据升级，主体能浏览 MEMORY.md、创建人类可读主题文档、移动/拆分/合并并按旧身份找到历史。
- DOCMEM-02：主体/受托 child 的真实编辑经过同一提交链；正常 owner 的直接编辑、普通暂停下编辑与未经准入的远端改动均不能成为当前认知。
- DOCMEM-03：并发、重复操作、崩溃、满盘、Git 失败及旧版回流不产生部分提交、两套当前记忆或已退休内容复活；核对原件/出处、回执、恢复闭包与复制水位。
- DOCMEM-04：中文文档全文检索、命中来源、路径/ID 读回和版本导航，索引损坏后按正式版本重建，不将旧行与新文档重复计数。
- DOCMEM-05：模型在真实历史和真实文件能力上自主选择主题、整理、修订、拒绝不实信息；以未启用策略对照，记录实际模型请求、正确性、预算、IM 延迟与失败，不把纯 fixture 当成模型行为。
- DOCMEM-06：正常 owner 文件树、文档阅读、搜索和版本对比只读，权限在服务端成立；UI 不出现常规编辑入口。
- DOCMEM-07：全麻式维护的排他、失败、重启/跨节点围栏、变更归属和苏醒披露，见 [维护合同](self-update.md#cognitive-maintenance-20261214)。
- DOCMEM-08：上下文按版本选择和有界注入，旧 S0 可重放，已退休内容不被旧材料重新注入；记录真实 provider payload 和 KV 命中/重算。
