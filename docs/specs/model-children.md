# 模型 child：有限、多步、可调用真实能力的子 Agent

**内核定位。** 参考插件：能力架上的委派执行者，建立在[内核合同](kernel.md)之上。委派是带回执的效果（[内核 5](kernel.md#kernel-5)）；child 与主体共用推理容量而互不饿死（[内核 2](kernel.md#kernel-2)）；经[内核 7](kernel.md#kernel-7)登记。child 的角色框是可修订的单元内容（[内核 9](kernel.md#kernel-9)）。


<a id="why-2"></a>
<!-- migrated-contract: WHY:2 -->
## 为什么只有一条主思考流，却鼓励很多孩子

主流承载持续身份和决定顺序；children 承载需要文件、进程、版本分支、研究试探和实际记忆维护的工作。这样可以同时保有连续的人格与廉价、多路线的行动能力。主子可以交谈、共享可发现的能力、使用不同模型和 prompt；角色不同不意味着孩子必须是功能残缺的模型。见 [§5](subject-runtime.md#spec-5)–[§6](subject-runtime.md#spec-6)、[§17](remote-seats.md#spec-17)–[§18](plugins.md#spec-18)。

主流不直接操作任意文件，并非为了让它无能。它通过语义记忆、委派与自解释理解自己，通过 children 完成可跟踪的效果。实际操作属于任务，就能被版本化、核验、恢复和继续。开发 Shenko 的外部 Claude 是开发者角色，不能把产品主流的窄工具约束误套成“开发 Agent 不准改仓库”。

<!-- /migrated-contract: WHY:2 -->

适用范围：[§5.3](model-children.md#spec-5-3)（委派与对话）、[§5.5](model-children.md#spec-5-5)（主体—child 双向协作）、[§6](subject-runtime.md#spec-6)（child 的独立
system prompt / 模型 / 上下文 / 工具 / 输出预算）、[§14.5](model-children.md#spec-14-5)（递归收敛：父预算账户、去重）、
[§41.5](subject-runtime.md#spec-41-5)（有限子任务）、R106/R107。

实现位置：`crates/shenko-subject/src/model_child.rs`（运行时）、
`crates/shenko-subject/src/child.rs`（共享 native runtime）、
`crates/shenko-kernel/src/task.rs`（任务处理器与工具合同）、
`crates/shenko-store/src/{external,intents,child}.rs`（账本与准入）、
`crates/shenko-types/src/output.rs`（作者可见的 spec 类型）。

本文描述合同与接口；已执行的机制验证及未通过的边界见 [§9](self-update.md#spec-9)。脚本 provider 配合真实
CLI、Store、broker 的验证不等于真实模型行为验收，也不覆盖未执行的恢复场景。

---

## 1. 一个模型 child 是什么

模型 child 是**一次有界的 agent 运行**，不是"带 `tools=[]` 的单次生成"：

| 事实 | 归属 | 持久位置 |
| --- | --- | --- |
| 冻结的 child 合同（契约 schema 4；历史 schema 2/3 保留原通路语义） | 委派者写、运行器绑定 | `subject_intents` 的 delegation 行 + CAS 对象 |
| 每个模型步（一次真实 generation） | child 自己的 operation/attempt/evidence | `operations` / `attempts` / `evidence_receipts`，operation 名 `model.child.generate.v1` |
| 每次工具调用 | 一个**真实的** native 子任务 | `tasks`（kind = 工具 kind，owner = child 任务） |
| 运行结果（transcript、答案、预算、终止原因） | child 的 run operation | operation 名 `model.child.result.v1` + 其 normalized 记录 |

child 与主体共用同一套 broker、同一 quota gate、同一 native handler 注册表、同一
provider 通路。child 不新增第二个 registry、第二个循环或第二套账本。

主体的 native 能力说明由 `NativeChildService::installed_prompt_sections()` 生成：每条可见
说明先给出描述符中真实的 `[delegate:<kind>:<definition_version>]`，再给出该 handler 的
用法。安装单元 ID 不能代替调用定义；例如 `compat.mcp` 单元提供的调用是
`compat.mcp.request:1`，`compat.skill` 单元提供的是 `compat.skill.source:2`。
主体的 S0 随请求封存这份实际说明；说明不替模型选择工具，也不改写已经创建的任务。

### 1.1 有限性

child 运行永远有界，三条预算同时生效（`ModelChildBudget`）：

* `max_steps`：本运行可取的模型步数；
* `max_tool_calls`：本运行可发起的工具调用数；
* `max_total_tokens`：本运行可预留的输出 token 总量。

未显式给出预算时，默认由 child 自己的每步输出预算推导（`max_steps = 8`）。
显式预算采用作者给出的有限整数，不额外限制为 32 步或 32 次工具调用；嵌套运行仍受
父任务剩余额度和实际资源准入约束。child 不会变成第二条无限主动循环。

---

## 2. 作者可见的选择（`ModelChildSpec`）

主体用 `[delegate] {json}` 写一个 child。字段：

| 字段 | 含义 | 约束 |
| --- | --- | --- |
| `goal` | 任务目标 | 非空，≤64 KiB |
| `system_prompt` | **委派者独立撰写的完整语义 prompt** | 新建非空，≤64 KiB；传 `continue_task_id` 续跑时可省略或传 `null`，自动沿用原封存任务的 `system_prompt`（传入新的非空值则覆盖） |
| `model` | 本次运行选择的模型 | 非空，≤512，无控制字符 |
| `profile_id` | 显式选择本步 S0 已冻结的 provider 通路 | 可空；缺省保留原通路，精确匹配已安装 profile，不按模型名猜测供应商、端点或账号 |
| `max_tokens` | **本 child 每步的输出预算** | >0，不超过本 child 的总预算；实际发送仍须通过资源准入 |
| `tools` | 本 child 被授予的工具（`{kind, definition_version}`） | 可空；空 = 纯文本 child |
| `context` | 交给 child 的上下文块（`{label, text}`） | 可空 |
| `budget` | 本运行的有限预算 | 可空；缺省 = 由 `max_tokens` 推导 |
| `reply_grant` | 外发授权（目标、消息类型、有效期） | 可空；缺省 = 该 child 完全不能外发 |
| `continue_task_id` | 继续先前某次 child 运行 | 可空；见 [§6](subject-runtime.md#spec-6) |
| `owner_answer` | owner 对该 child 提问的回答 | 回答问题时与 `continue_task_id` 同时出现。让出推理后的例外见下文 |

让出推理后，若同一主体的原任务有让出记录且没有撤销请求，原任务的封存终态为
`cancelled`、没有待答问题，并且 `continuation` 指向原任务且明确给出
`owner_answer_required=false`，续跑可以省略 `owner_answer`。主体预检和 S1 都核对这份回执。
旧步从 `result_recorded` 继续使用原调用和 S0，仍按原任务的剩余额度一次扣账。
`needs_decision` 仍须提供非空答复。

**输出预算不是主体单步上限的函数。** 主体某一步的 `max_tokens`（S0 payload 的
输出预算）不限制 child 的每步预算；`default_max_tokens` 只是未指定时的默认值，不是
硬上限。child 自己的预算、父任务剩余额度及实际 provider/资源约束分别保留。

child 的每步预算、工具选择、上下文与语义 prompt 全部**独立于主体**：child 不会
机械继承主体的 prompt、性格或模型。

[工作区工具 profile](workspace-tools.md)只决定节点装配哪组实际工具，不改写上述作者选择。
`tools: []` 仍表示纯文本 child；作者需显式授予当前已注册的读取、搜索、创建或编辑定义。
profile 的持久配置在下次 runtime start 装配，不修改已经冻结的工具集或回放旧调用。

---

## 3. 冻结合同与指纹

`FrozenModelChild`（当前契约 schema 4）是 child 的冻结身份，内容包括：

* `task_id`、`created_by_step_id`、`software_generation`、`role_revision`；
* `spec`（作者写的全部选择）、`provider_binding`（transport + 选定 model 的确切绑定）；
* `child_provider_bindings`（委派 S0 观察到的完整已安装 binding；嵌套 child 继承同一份事实）；
* `budget`、`max_tokens`；
* `reply_grant`（已绑定到本 child 的 `task_id`）；
* `continued_from`（继续链上的前一个 child 任务）；
* `prompt_fingerprint`（语义 prompt 的 blake3）、`toolset_fingerprint`（工具选择的 blake3）。

`Store::validate_model_child_intent` 在 S1 提交时逐项核对这份合同与主体当次 S0 的
provider 绑定、决定内容、预算提示一致；不一致即拒绝该委派（`ShenkoError::conflict`）。
运行器在执行前再次用 `FrozenModelChild::validate` 重建并全等比较。

该准入同时读取主体的 **FrozenStepInput plan schema**（当前 = `19`，带 quota 输出
上限时为 `20`；读侧准入 `12..=20`，见 `crates/shenko-subject/src/loop_runner.rs:613`
与 `:3005-3006`，以及 [subject-runtime.md](subject-runtime.md) 的 `schema_version` 行）。
新 S0 在模型
生成前封存完整 routing 表；`profile_id` 只选择表内原 binding，模型字段只替换该
通路的模型。端点、鉴权指纹、API/schema revision 与物理资源身份都保留。handler
执行时仍须有匹配原 binding 的已安装 provider，配置变更不能重解释在途合同。
历史 S0 12–14 与 child schema 2/3 仍按原通路恢复，不接受新 `profile_id` 或新表；
纠错请求继承原表，不从 live registry 补充路由。

不同 provider 仍使用同一个 broker 队列；每个提交随身携带解析后的物理 domain 与
该域的 KV 账。满域的请求留在原 lane，其他可用域继续运行。Unknown 保留原域的
charge，之后由任意 handle 读取原证据时，也只释放原域。安装事实不等于当前可达，
运行时仍可返回真实的 unavailable/refused/unknown；此选择不会安装新 provider。

每个模型步另有自己的冻结输入 `FrozenModelChildStep`（当前 step schema 2；历史读取见 [§7.1](plugins.md#spec-7)），它携带
`contract_digest`（= 冻结合同的 digest）、`request_id`、该步的 `provider_binding`、
`max_tokens` 和**实际发出的 payload** 与其 `payload_fingerprint`。账本上每个 step
operation 的 `final_input_ref` 指向它，`input_digest == final_input_ref.digest`。

---

## 4. 工具调用协议

child 与主体用同一种方式调用工具：provider 自己的工具通道。每个模型步的请求带上 child
本步能用的工具声明（名称、说明、参数 schema），模型返回的 `tool_calls` 就是调用；下一步
把每次调用的结果作为 `tool` 消息按同一个调用身份交回。写在正文里的调用只是文字，不会执行。
声明随这一步一起封存（`FrozenModelChildStep.offered_tools`），重启后按封存的那一份解释输出。

**Why。** 旧协议要求 child 在正文里写 `[tool:<kind>:<version>] {json}` 这样的控制行。真实模型
在有工具通道时学的是工具通道：主体也会照自己的经验，在委派里要求 child 发真正的 tool_call。
程序却告诉 child “本轮没有任何已注册工具”，于是 child 什么都做不了，只能交回一段说明
（owner 在 2026-12-24 看到的就是一排没有回应的委派）。

一次输出可以有多个调用，按出现顺序执行。每个调用单独解析：名字不在本步声明里，或参数不是
JSON 对象时，只有那一个调用被拒绝，原因作为它的结果交回，其余照常执行。被拒绝的调用在原有
限预算内可以改正；预算耗尽时如果最后一步只剩被拒绝的调用，终止原因是 `protocol_invalid`，
不能当作任务成功。

**没有任何调用的一步就是最终回答**，运行随之结束。带调用的一步总会先读到结果，再决定下一步。

除了被授予的工具，child 还有几个自己的动作，同样声明在工具表里：`ask`（问 owner 一个问题，
结束本次运行）、`report`（途中告诉 owner 一件事，不结束）、`reply`（只在有 `reply_grant` 时出现，
每次运行一次）、`tell` 和 `wait`（只在团队里出现，见 [§5.1](#team)）。

旧记录（角色修订 `model-child/tool-agent@2`）仍按它封存的控制行字段读取和显示。

* 主体可以授予的能力直接列在 `model.child` 工具说明里：来自当前注册表的 kind、版本和一句
  用途，安装或撤下插件后随之变化；
* 只有 `spec.tools` 里列出的 `(kind, definition_version)` 才被允许；
* 目标（尚未实现）：授予 child 的工具同时是它在 [WASM shell](../decisions/0015-unified-wasm-space-2026-12-23.md#shell) 里的命令，授权、预算与回执不变；
* 只有 **registry 里真实注册**的 handler 才会出现在给 child 的工具目录里
  （`ChildToolRuntime::offered_tools`：作者写下的工具名不等于能力）；授权了但没有安装的，在 system prompt 里如实说明；
* 请求发出后才被卸载的工具 → 结果 `unavailable`，换成另一版本的 → `failed`；嵌套委派超出授权 → `not_allowed`；
  handler 失败 → 结果 `failed`；结果尚未落地 → `unknown`。
  这些都以事实形式回灌给模型，不伪装成成功。

工具调用执行方式：child 通过共享 native runtime（`ChildToolRuntime`）请求一次
**真实的** native 子任务。该子任务有自己的 task 行（owner = child 任务）、operation、
attempt、evidence 与 T2，走的是主体委派时完全相同的 handler、authority 与账本。
子任务 id 由调用身份派生（`tool_task_id(call_id)`）。不存在的子任务先插入，再在
同一事务中认领；认领失败时创建也回滚，不留下可被另一 dispatcher 抢走的中间任务。
已有调用身份不再新建任务：重启、恢复或继续讨论时读取、协调原任务的持久结果，
未知效果不能被当作一次新调用。

**没有 T2 不等于没有观察。** 原生子任务的原尝试可能已经保存 E1，却仍没有可接受的
任务结果。下一模型步按原工具子任务绑定的 operation / attempt 读取并核验这份回执，
把 normalized 诊断和原始 `evidence_ref` 一起放进这次调用的结果，外层结果保持
`unknown`。这样，模型能看到已有错误与不确定性细节，避免因泛化的“没有结果”而误判
原调用从未发生。该投影只读 Store / CAS，不要求 handler 仍安装，不调用 `execute`
或 `reconcile`，不创建 T2、不重放效果。原始引用先于有界诊断正文；正文超限仍按工具
结果预算裁剪，完整证据由引用指认。没有 E1 时才保留“尚无持久结果”的未知提示。

**没有 operation 的失败是确定的失败。** handler 在登记 operation 之前报错（输入不合
schema、缺字段）时，什么都没有发出：任务停在 `handler_failed`，不再被认领。下一模型步
读到 `failed: <原因>; nothing was executed`，可以改正后重新调用。这样的子任务不算未完成的
工作，不阻止外层 child 收束；它自己名下若还有未决子任务，仍按那些子任务计算。已登记
operation 的任务不适用本条：效果未决时外层 child 继续等待对账。这条规则对所有 handler
成立，因为任何效果都必须先登记 operation。

### 4.1 嵌套的模型 child

`kind = "model.child"` 的工具调用是一个**真实的嵌套 child 运行**：它有自己的冻结合同、
自己的模型步、自己的 transcript，并作为外层 child 的持久子任务存在。

* 嵌套 child 只能花费外层 child **剩余**的预算（`budget.max_total_tokens` 不得超过
  外层剩余额度）。递归**不增加**总预算（[§14.5](model-children.md#spec-14-5)）。
  创建嵌套任务时，在同一 Store 事务中从父任务持久预留它的完整 token 额度，以及
  本次调用加嵌套 `max_tool_calls` 的工具额度；兄弟任务共同消费这份余额。每次模型
  T1 同样扣减本任务 token/step 额度。成功、取消、Unknown 和重启均不退款，未使用
  的子额度不会自动转授给下一兄弟或继续链。原有安装从原 T1 和已冻结子任务重建余额，
  缺失或损坏的原件不能按零消费计算。
* 一个工具任务自己再发起工具调用时（例如 [`bash`](wasm-tools.md#bash-child) 里的命令），
  每次调用同样从所有者链上最近的 model child 扣一次工具额度，不能用中间任务绕开预算。
* 工具预算在**每次调用准入**时检查，一次模型输出中的批量调用不能越界；拒绝原因
  与调用身份持久保存。零工具余额仍允许在剩余 token/step 额度内生成纯文本或最终总结。
* provider 的终止成功与调用是否有效分别记录。被拒绝的调用保留原名称、参数和原因，不执行，
  允许使用同一有限预算修复；修复额度耗尽为 `protocol_invalid`，不能推导为 `completed`。
* 嵌套 child **没有**自己的外发授权：外层 child 持有被授予的 `reply_grant`，
  一个逻辑回复只有一个负责发布者。
* 嵌套 child 的每步输出预算不因 transport 默认值而缩小，仍受自己的总预算和实际资源约束。

---

## 5. 双向对话

* **child → owner（问题）**：child 可以调用 `ask`。该步结束时运行以
  `termination = needs_decision` 收束（这是一个**结论性**的生成边界，运行本身成功），
  问题、答案正文与 transcript 一起写进 child 的持久结果。owner 在下一步的 context
  里看到该 child 的 T2 结果。
* **owner → child（回答）**：owner 用一个新的 `[delegate]`，带上
  `continue_task_id`（先前那个已完成的 child 任务）与 `owner_answer`。
  这次运行**继承**前一次运行的 transcript（读的是前一次运行的持久结果对象），
  从前一次的下一个步号继续，**不重新发起孩子，也不重复执行已完成的工具调用**
  （继承的记录里带着原调用身份，工具结果按原身份读取）。
* 继续链的预算约束：继续运行的 `budget.max_total_tokens` 不得超过被继续运行
  **剩余**的额度；`budget.max_tool_calls` 不得超过其剩余的工具调用额度。
  同一原任务的多个 continuation 共用这份余额，不能各自复制同一个结果里曾显示的
  remaining。S1 在创建新任务的同一事务中，把完整转授额度记到原 task 的 continuation
  reservation memo，并消费原 task record revision；取消、Unknown 和重启不退款。
  原 T1、原问题与结果回执保持不变。旧安装缺少 memo 时，从已准入 continuation 的
  原任务与冻结合同重建转授；坏对象或缺少原任务不能按零消费处理。
  解析批次先只读检查累计需求，把明显越额作为有界纠错反馈；S1 原子复核仍是最终准入。

<a id="team"></a>
### 5.1 团队：子代理之间直接交流（owner 决定，2026-11-13）

owner 决定：主体之下的子代理之间可以直接交流，不必每句都经主体转达。

**Why。** 多个子代理协作时，如果所有沟通都要经过主体，主体的上下文和推理就成了瓶颈。
同伴直接交流，压力就分散到各个子代理上。主体仍只有一条决策序列（[§5.5](#spec-5-5)），
这不是对等多主体：团队里的每个成员仍是有限、有预算、有终止条件的 child。参照见 Antigravity
swarm 的公开拓扑图，其中 sub agent 之间互相交流。

**谁是同伴。**
- 同一个决定里、`team` 相同的 child 互为同伴，按 `name` 寻址（[§53](#spec-53)）。
- 有 `team` 就必须有 `name`；两者都是短标签。
- 名册由同伴的冻结合同决定，一次运行内不变。
- 同一个名字对应两个同伴时，哪一个都不投递，绝不猜收件人。

**怎么说。**
- 调用 `tell`，写明同伴的名字和消息；一步里可以调用多次。
- 消息在发出它的那一步封存为结构化字段（`tells`）。这一步结束后，消息投进同伴的持久对话收件箱，
  链路与主体发给 child 的消息相同（[§5](#5-双向对话)）。
- 投递和发送方的发件箱记录在同一事务里完成，按消息 id 去重。崩溃后重试不会重复投递，
  即使对方已经读完并移走了那条消息。
- 发送方在下一步读到这次调用的投递回执。对方已结束、已取消、不存在或名字不对，都如实记为未送达，
  未送达原因存为原因码。
- 同伴的消息以 `[来自 名字 的消息 …]` 出现在接收方讨论的末尾。它不是 owner 的指令，
  不扩大工具或外发授权，外发仍只走 `reply_grant`。

**怎么等。**
- 调用 `wait`、写明在等什么后，child 在运行内等同伴的消息，期间不持有推理许可。
- 收到消息、到期（最多 600 秒）、被取消、或同伴都已结束时，提前继续下一步。没收到消息时，
  这次调用的结果会如实写明没有等到。
- 等待起点封存在 step 记录里（`wait_from`），重启后只等剩下的时间。
- 每条消息、每次等待都在 child 自己的步数和预算之内。预算有限，所以不会出现互相等待或
  自动回复的无限链。

**KV：看起来是很多子代理，物理上共享一段前缀。**
- 团队块附在 system prompt 末尾，依次是团队名、按名字排序的完整名册、协议说明，最后一行是
  "你是「名字」"。
- 主体给同队成员相同的 system_prompt 和 tools、把分工写进 goal 时，成员的 system prompt
  只有最后一行不同。在支持前缀缓存的后端上，这段前缀就能被整队共享（[推理 §13.5](inference.md#spec-13-5)）。
- 同伴消息、回执和等待结果都只追加到讨论末尾，各成员自己的前缀不会因此失效。
- 共享前缀在实际物理占用上只计一次，公平归账另记（[推理 §13](inference.md#spec-13)）；
  不为追命中率牺牲新证据（[§14.5](#spec-14-5)）。

**证据。** `team_members_talk_directly_and_share_one_prompt_prefix`（脚本化 provider，真实 Store
和 child 运行时）证明了以下几点：
- 甲、乙双向送达，主体没有任何 dialogue intent 参与；
- 等待被消息唤醒；
- 发给不存在的"丙"记为 `unknown_name`；
- 回执和同伴消息出现在讨论里；
- 两人的 system prompt 除最后一行外逐字节相同。

尚未验证的部分：
- **真实模型。** 本地模型会不会恰当地使用 `tell`/`wait` 还没有测：这次会话连不上本地模型
  端点。
- **前缀缓存命中。** 前缀相同是缓存命中的结构前提，不等于已观测到命中。

**尚未具备。**
- 嵌套 child 组建的团队还没有专门验证。
- broker 按共享前缀把同队请求排在一起：需要实测收益后再决定，公平性规则优先。
- 长讨论的前缀稳定性：讨论超过 256 KiB 后，会从最早的往来开始丢弃（`MAX_TRANSCRIPT_BYTES`）。
  一旦触发，每一步的前缀都会变化。长讨论应该换成只追加的窗口或显式换窗（[推理 §13.5](inference.md#spec-13-5)）。
- Inspect 里的团队拓扑图。

---

## 6. 外发：回复授权走通用渠道服务

child 的 `reply` 只有在它**确实被授予** `reply_grant` 时才会外发：

* 授权未过期；
* 正文非空。

**目标由授权固定**：child 不能选择、收窄或改投目标 —— 冻结合同里存的是授权解析出的
那一个 `PublicationTarget`（`reply_target`），发布时原样使用。`reply` 没有
目标参数，因此 child 与渠道侧的 `PublicationTarget` 结构演进解耦。

没有授权就不发布（不降级、不改投其它目标）。

授权的账号绑定：账号命名空间属于**目标**。`PublicationTarget.account` 是拥有该会话
的连接器账号；`ModelChildReplyGrant.account` 可以显式给出同一个账号，缺省（或空串）
时用目标自己的账号。audience kind（`group`/`private`/`feishu-chat` …）只是"这个平台
id 属于哪一类受众"，**永远不是账号**；把它当账号会让授权记录与实际投递账号不一致。
显式账号与目标账号同时存在且不相等时，冻结阶段拒绝该调用，由模型自纠。
S1 按原控制核对派生的 `reply_grant`。多出或缺少授权，或授权标识、任务、目的地、
消息类型、回复事件、有效期任一绑定不一致时，S1 返回 `Conflict`，保留原 `ResultRecorded`
和分支头，不退役原步、不创建委派、不扣续跑额度。

授权里的目标是**版本化**的：`schema_version` 固定 2，`id` 是平台不透明字符串，`account`
是账号命名空间（未知时留空字符串）。主体看到的委派语法给出的就是这个形状；未版本化
或数字 id 的目标在通道侧根本无法绑定，因此不再作为可用写法出现在语法里。

冻结合同版本随之升级：`FrozenModelChild` 的 schema 2 → 3。schema 2 的历史合同保留
它自己的旧账号推导（audience kind），校验时不会被新语义改写；schema 3 的合同记录
账号命名空间。Store 的准入同时认识两个版本，并按封存时的版本核对授权。
这不是所有历史运行都能在新二进制接续的证明：恢复还依赖被冻结的 handler artifact
可用，重新构造 schema 2 再校验的测试不能替代真实旧记录的恢复观察。

发布复用主体的 native publication 任务链：`Store::admit_child_publication` 写入
与主体 S1 发布同构的 `subject_intents`（`kind='publication'`，state=`ready`）与
`subject_publication` 任务行，已安装的渠道插件因此用同一个 service、同一套
prepared/dispatched/confirmed/failed/unknown 状态与回执处理它。发布任务挂在主体的
owner 链上（不是 child 任务上），因此 child 自己的完成**不会**被一次远端发送拖住。

child 回复与主体回复共用同一条通用渠道发布链（同一 `subject_intents`
/`subject_publication` 行、`CHANNEL_PUBLISH_CONTRACT`、同一组 prepared/dispatched/
confirmed/failed/unknown 状态），child 侧不再残留 `shenko.qq/onebot11-send/1`
这样的写死合同字符串（该字符串是 NapCat 插件自己的发送合同，见
`crates/shenko-channel-napcat/src/channel.rs:44`；同一插件的结构化发送另用
`crates/shenko-channel-napcat/src/channel.rs:728` 的 `shenko.qq/onebot11-send/2`）。

### 原生证据（2026-11-03）

默认 CLI 的真实进程 + 真实 NapCat/OneBot 插件 + 本地 OneBot WebSocket 双工 +
脚本 provider：主体委派一个带 `reply_grant` 的 child（目标
`{schema_version:2, channel:qq, kind:group, id:"123456789", account:"qq:10001"}`），
child 回 `[reply] …`，CLI 自己的发布循环经插件 `describe`/`dispatch` 把消息发出。

观察到的事实：

* 平台双工收到**一次** `send_group_msg`，`group_id=123456789`，正文就是 child 的
  `[reply]` 原文；
* 持久层里的发布行 `contract=shenko.channel/publish/2`，目标 `schema_version=2`，
  `account=qq:10001`（**不是** audience kind `group`），并带 `reply_grant_id`；
* 该发布的 E1 回执 `observation_level=provider_accepted`；
* 输出中没有任何凭据样式，provider 无错误。

边界：平台侧是**本地 OneBot 双工**，不是真实 QQ 平台；provider 是脚本，不是真实
模型；不含崩溃/掉电耐久性；也**没有**证明真实模型会照着委派语法写出可绑定的
`reply_grant`。因此本条只证明"授权→发布→插件→回执"这条链路本身，不等于通用渠道
外发的完整验收。

证据根：`build/spec-architecture-20261101/child-channel-r{3,5,6,7}/`、
`child-channel-publication-assessment.json`。

早期实测曾暴露正常关机被误报为 `channel closed` 的缺陷；把所有 closed send 都
吞掉虽通过当时的关机对照，却掩盖了运行中的接收者丢失。公开的 `Inbox::close()`
在持有 `Arc` 时也能关闭接收端，持久结果存在不等于投递成功。

当前生命周期区分**主体停止接收**与**持久消费者停止**。CLI 先发出主体停止信号，
再关闭 inbox，等主体到达可恢复结算边界后才停止消费者。dispatcher 只在主体或
自身已开始停止时正常结束投递；其他 closed send 返回原始通道错误并写入现有
`native_dispatcher` journal，结果及 E1 仍留在 Store。NapCat 入站同样区分预期
停止与意外关闭，后者走现有 `napcat_admission_failed` journal，spool 不因此 ACK。
直接使用 `run_committed_dispatcher` 的调用者须分别传入主体停止与消费者停止信号；
两者确实同生命周期时才复用同一个 token。

有限验证（2026-11-04）：扩充既有真实 `printf` 子进程/重开消费者回归，修复前
关闭仍被持有的 inbox 后没有返回错误、没有 journal；修复后返回类型化的 send
错误并留下恰一条 journal。仅停止主体接收时，另一个真实 `printf` 仍能由消费者
执行和结算，不新增错误；新 inbox 收到两个持久结果，ACK 后重开保持原 E1 和
journal。`dispatch-lifetime-verification-after-r1` 还通过主体库 63 项及 CLI 构建；
数量变化来自删除旧错误预期和纯转发的两个小测试，不是过滤失败用例。

同一保留 CLI 的 `dispatch-lifetime-channel-native-r1` 收到一次获授目标的
`send_group_msg`、一条带 child grant 的发布及 `provider_accepted` 回执，正常
退出且没有 runtime error；拒绝与截断两个默认 CLI 场景也正常退出、无重复 child
请求或失败输出的发布效果。回执根为 `build/spec-architecture-20261101/`，独立
只读账本投影为 `dispatch-lifetime-native-before-after-facts.json`。平台仍是本地
OneBot 双工，provider 仍是脚本；不是实际 QQ、真实模型或掉电验收，也不代表已
穷尽 NapCat 入站关闭的所有交错。

---

## 7. 错误、取消与恢复

| 情况 | 行为 |
| --- | --- |
| 模型步结果未知（provider 未给终态证据） | 该步 operation 停在 `reconciling`；child **不再发第二次**，整体以"未决 claim"返回，dispatcher 把 child 停在 `reconciling`，绝不伪造结果 |
| 恢复（进程重启） | `ModelChildHandler::new` 在 broker 启动前扫描所有 `model.child.generate.v1` operation，为每个未决请求注册原始读取器（`register_recovered`），债务按账本重建，不重发 |
| 取消 | 取消 child 会 fence 它的工具子任务（owner 链）与其下一次发送（`may_dispatch` 的 durable fence）；**晚到的 E1 仍然被记录**（E1 没有 T2 权限），但不会推进已取消的任务 |
| 配额 | 每一步都走共享 quota gate；step 的配额预留只属于那一步 |
| 重复身份 | 同一 `(task_id, step_index)` 的 operation 与同一 `call_id` 的工具子任务都是幂等读取，不是第二次执行 |

步骤的 `model.child.generate.v1` 与整次运行的 `model.child.result.v1` 各有自己的
operation。运行结果尚未登记时，若已有未决步骤，执行失败后停放原任务，不用旧 claim
补写“未执行”。同一实现的 dispatcher 在停放到期后只读检查这些步骤，重开也一样。
没有确定证据时不领取、不刷新任务修订，保留原 attempt、Unknown 回执和容量债务。
原步骤后来收到确定 E1，下一轮扫描才按原历史继续或结算。实现更换可以独立结束旧运行，
该任务的失败结果不改变旧步骤的未知效果，迟到的 E1 仍可追加。

内联嵌套步骤没有单独的托管 worker。停放时若让出请求在捕获前驱前或本地排序前推进了
目标修订，且 [Store 确认本次未写入](durable-state.md)，只在任务、原 invocation、
epoch、输入、实现和运行 operation 仍匹配且没有取消时再取修订，最多额外三次。无法确认停放时
保留原 claim 并报告恢复错误。补到明确拒绝时以 `model.child.result.v1` 结算失败。

**主体换分支时**：未完成的 child 不随主体转移。它名下没有未决 operation 时就此取消，主体收到一条
`child_abandoned` 说明，不再等待；已结束的 operation 保留各自结果，未决的仍是未知。名下还有未决 operation
的 child 保留原记录，主体在历史里看到这次调用“没有等到结果”（[上下文策略](context-policies.md)），也不再等待。

**成功的含义**：child 的成功只证明"该定义的 generation 到达了终态边界"，不证明自然
语言目标已达成。截断、拒绝、Unknown 分开记录（`ModelChildStepRecord.complete` 与
`stop_reason`）。

**失败传播**：沿用 generation 已有的接受条件：状态为成功、存在 provider 响应、
终止类型为 `provider_terminal` 且 stop reason 为 `stop`/`end_turn`/`stop_sequence`。
不满足时 `ModelChildStepRecord.complete = false`；正文空字符串本身不是新增拒绝条件。
运行循环不执行该步输出的任何调用，也不把它当空答案：run 以
`termination = generation_failed` 收束，run-result operation 记 `Failed`，原 step 的
outcome 与其原始 E1 保持不变。若该失败步因触及单步 `max_tokens` 上限截断（`stop_reason`
为 `length` / `max_tokens` / `max_output_tokens` / `incomplete` / `truncated`），run 结果
保持 `Failed` 与 `termination = generation_failed`，并附带结构化 `failure_diagnostic`（在思考段
占满且未产出正文或工具调用时标记 `reason = "reasoning_truncated_at_max_tokens"`，否则标记
`"output_truncated_at_max_tokens"`，记录当前生效的 `max_tokens`、观测到的 `output_tokens` /
`reasoning_bytes` / `text_bytes` 以及调大 `max_tokens` 或拆分步骤的提示）与顶层摘要 `reason`。修复前 run 可能会被误记为 `Completed`/成功；
真实试验 `child-channel-live-r3` 中主体使用 Coder390，但 child 请求了未服务的模型，
原始 provider 回执为 HTTP 404，
因此留下 `model.child.generate.v1 = failed` 而 `model.child.result.v1 = succeeded`
的配对，见 `child-provider-terminal-facts-20261104.json`。旧记录不改写，新代码按
原样读取。E1 已落盘但 run-result 尚未生成时，恢复按已有失败步收束，不发送下一步。
完整 SPEC 验收、真实模型行为与所有恢复组合仍需分别验证。

嵌套 child 的运行在生成之外出错时，以 `termination = run_stopped` 和 `Failed` 收束，`answer` 带原因，
外层 child 不再等待它。仍有结果未知的 step 时不收束，保留原来的未知状态。

有限验证（2026-11-04）：`subject-controls-verification-r6` 的 65 项主体库回归通过，
包括真实 broker 已落 E1、handler 不再被 poll、run-result 尚不存在时替换服务与
重开 Store 的恢复用例；同一原始 step/receipt/E1 保留，没有第二次 provider 请求。
同一保留 CLI 二进制分别运行脚本 HTTP 404 和 HTTP 200/`length` 场景，两者都是
一次 child 请求、step/run 失败、`generation_failed`、零发布意图和零工具 operation。
截断正文仍保留其解析出的工具行，但没有执行；解析计数不是执行回执。
对应回执位于 `build/spec-architecture-20261101/` 下
`child-generation-rejected-after-r1/receipt.json` 与
`child-generation-truncated-after-r1/receipt.json`，均正常退出且进程组消失。
旧二进制截断对照留下八个失败 generation 和一条带 child grant 的发布意图，最终
run 因预算耗尽失败；这与上述 HTTP 404 的错误成功是两份不同证据，不代表消息已
送到真实平台。这里没有真实模型、真实 IM 平台或物理掉电验收。

同一个 invocation 的 T1 与发送记录会推进任务的 `record_revision`。下一模型步、工具
调用或最终 run-result 操作必须读取新的记录版本，不能继续用最初 claim 的旧版本。
刷新只更新记录版本，不采用新任务或新权限：任务版本、输入、实现、invocation id、epoch
必须保持一致，已取消或已替换的运行拒绝继续。Store 在下一次 T1 内仍原子检查 CAS、
owner、controller generation 与可执行状态；晚到的模型 E1 不因此获得 T2 权限。

发送边界按 **operation/attempt** 而不是整个 task 记账。
`Store::commit_native_dispatch(ctx, operation_id, attempt_id)` 在同一事务中核对持久
operation 的任务归属、attempt 的 operation/invocation/epoch 和当前执行权限。一个
attempt 只有一个调用者能获得发送权；同一 invocation 的下一模型步使用自己的
operation/attempt，不会被前一步的发送记录误判为重发。

模型步在准备时遇到主体头或有效祖先推进、本地排序前遇到有效祖先推进，或授权源在排序前明确
拒绝并由 Store 撤销本次新准备时，三者共用至多三次额外准备，始终核对同一 operation 与 attempt。只有 `Won` 才能发送。重备耗尽、无法核实围栏
或已提交过派发时保留 Unknown，不能由此次检查失败推断从未发送。

task memo 中 schema 2 的发送记录保留每个 attempt 的绑定和提交位置，不删除前一步
记录，也不伪造 provider 已接收的事实。已经提交的 attempt 即使随后被取消，重复
回调仍按“可能已发送”处理；尚未提交的 attempt 被取消后不得发送。旧的任务级
发送标记不能归属到某个 attempt 时保留未知状态，不能以字段缺失推断“从未发送”。

---

### 7.1 准备材料的作用域、单次消费与恢复

child 与主体共用同一个准备材料注册表，但**收集作用域不同**：child 只收集自己的
任务作用域 `{ scope_id: task_id, task_id: Some(task_id) }`，主体只收集自己的分支级
作用域 `{ scope_id: branch_id, task_id: None }`。主体的范围级收集不会取走 child 的
任务材料，child 也不会取走主体的材料。

准备材料在**请求封装里**随 step 一起封存（`model-child-step-input` schema 2），
不进入由工具结果重建的滚动历史；模型看到的是一条 `[prepared contributions]` 的
用户消息。schema 1 的历史 step 没有这份计划，仍然可读；schema 2 缺失或为 null
的计划一律拒绝，不能把一次请求降级成“这次没有使用任何材料”。

单次消费以 **T1 被接受** 为准：只有请求真正被接受之后，child 才把这次封口的用量
登记到注册表；仅写完 CAS 对象不算消费。注册表实例被替换（插件重启）时，child 从
live 服务重新解析注册表，并遍历当前 Store 中全部已接受的 model-child step
operation，从各自封口输入重放用量，包括已完成或取消任务的旧步骤，而不是只读
当前 child 或最新一步。

Store 在 T1 准入时复核这份计划：计划里的每一项都必须属于该 child 的任务作用域、
声明 token 不得超过自身预算、合计 token 与计划一致，且每个材料正文的 CAS 闭包
可读。范围、token 或闭包不符即拒绝准入，不做静默裁剪。

---

## 8. 接口清单

新增/变更的公开面：

* `shenko_types::output`：`ModelChildTool`、`ModelChildContext`、`ModelChildBudget`
  （含 `resolve` / `is_finite`）、`ModelChildReplyGrant`；`ModelChildSpec` 新增
  `tools` / `context` / `budget` / `reply_grant` / `continue_task_id` / `owner_answer`。
* `shenko_store::external`：`MODEL_CHILD_KIND`、`MODEL_CHILD_STEP_OPERATION`
  （`model.child.generate.v1`）、`MODEL_CHILD_RESULT_OPERATION`（`model.child.result.v1`）、
  `Store::external_task_operations(task_id, operation_name)`。
* `shenko_store::Store`：`Store::claim_child_tool_task(...)`（原子创建并 claim 一个
  工具子任务）、`Store::commit_native_dispatch(ctx, operation_id, attempt_id)`（单次
  attempt 的发送边界）、`Store::admit_child_publication(...)`（child 发布准入）。
* `shenko_kernel::task`：`ChildToolRuntime` / `ChildToolCall` / `ChildToolOutcome` /
  `NativeTaskInvocation.child_tools`；
* `shenko_subject`：`NativeChildService::tool_runtime()` / `offered_tools()` /
  `call_tool()`。
* `ModelChildHandler` 的 `descriptor().prompt_section` 现在描述多步 + 工具能力。

---

## 9. 验证范围与未通过的边界

2026-11-17 的 `unresolved_tool_e1_reaches_the_next_child_wire_without_t2_or_replay`
通过真实 Store / subject S1、broker HTTP、工具调用解码与 native T1/E1，验证下一轮
provider 输入和封存 payload 都保留未决观察的诊断，wire 同时保留原始证据引用。
修复前同一场景只得到泛化的“尚无持久结果”；修复后工具仍为 `Reconciling` / `Unknown`，
工具与等待它的父任务均无 T2，只有一次执行和一个 attempt。该单条机制测试在项目
Rust 1.98.1 容器通过；provider 与未决工具由夹具提供，不是真实模型行为或实际文件故障验收。

2026-11-02 的集成记录已覆盖 Linux 工作区构建，以及真实 Store/parser/broker 配合
脚本 loopback 响应的限定机制验证。它们不是实际模型行为验收，不证明下列全部行为。

2026-11-03 的同一有界原生场景依次暴露并保留了两次失败：首次工具任务使用更新而非
插入，导致 revision 下溢；修复插入后，整个 task 共用的发送标记又阻止了第二模型步。
修复两处后，真实默认 CLI 完成了五个 child 模型步，执行研究工具与一次 PMA 调用，
最终结果回到主体，CLI 正常退出。网络响应由脚本提供，不是真实 Coder390 行为证明。

证据位于 `build/spec-architecture-20261101/` 的 `pma-epoch-before-r1/`、
`pma-epoch-admission-fixed-r1/` 和 `pma-epoch-dispatch-fixed-r2/`。
最后一次观察的 CLI SHA-256 为
`a79deb1e5972f3f74fb1573f23a161f86837b01b574e1f68aec45bd67e345e5b`；
原始 provider 请求与独立 Store/CAS 回读分别保存在后者的
`provider-observation.json` 和 `store-observation.json`。

该观察当时还证明 **epoch 定向瞬态提醒未通过**：五个 child 请求都没有收到 prepared
contribution，而提醒正文作为 PMA 工具结果出现在最后三个请求的滚动历史中。PMA
决策成功落账不等于提醒投递和单次消费正确。

2026-11-03 修复 epoch 定向投递与请求恢复边界后，同一有界原生场景重跑并通过：提醒
正文只出现在**拥有该 epoch 的 model child 自己的 prepared contribution** 中一次
（`step_index = 2`，即第三次 child 请求），此后不再出现；它没有进入任何 child 请求的滚动 tool
历史，也没有进入主体的请求。持久化的投递作用域是该 model child 的任务作用域
`{scope_id: child_task, task_id: Some(child_task)}`，而不是 epoch id——epoch id
从来不是收集作用域。PMA 决策结果只保留身份摘要与封口的决策引用，提醒正文不再成为
永久的滚动上下文。

该次证据位于 `build/spec-architecture-20261101/child-epoch-r2/`（provider 观察
`provider-observation.json`、独立 Store/CAS 回读 `store-observation.json`、
`receipt.json`），构建与回归证据位于同目录 `child-epoch-build-1/`。CLI SHA-256 为
`456d1157eef27232debec08c03bdaeb5e7779a8baa61ffb1b4cdc8104bff855c`。provider 响应
仍由脚本给出，不是真实 Coder390 行为证明。

**来源绑定更正**：上述二进制上的机制观察保留，但旧构建脚本在构建后才取源码摘要，
没有构建前后比较；不能把 `sources_unchanged: true` 解释成完整构建来源证明。
合并树补跑 `child-epoch-merge-r1/` 的七项机制检查也为真，但其绑定脚本先追加
`Cargo.lock` 再判断空列表，导致完整源码分支不可达，回执只绑定了锁文件。
该补跑的 Store observer 仍从分支工作树编译，不能称为独立的合并树消费者。
共享 Cargo target 的跨工作树产物风险也未被这些退出码排除。

`agent-heavy` 当时有四个槽，并非单槽互斥。保留的
`child-epoch-build-1/merge-process-snapshot-20261103.json` 显示两个 merge supervisor
及其 Cargo 进程同时存在；不声称两作业串行，也不据此推断两个编译器或测试同时执行。
这些限定另存于 `child-epoch-build-1/evidence-correction-20261103.json`，不覆盖原回执。

上述限定场景之外，嵌套 child 的预算账户、继续链的 transcript 继承、child 经通用
渠道外发以及全部中断/恢复组合仍需各自的原生和真实模型证据。

本次 Store roundtrip 21 项、Subject library 55 项、PMA contribution 3 项、PMA 决策
结算 3 项测试通过；新增断言覆盖工具任务创建/认领的原子性与回滚、不同模型步的独立
发送、同 attempt 竞争、取消前后及重开后的防重复、旧任务级发送记录的保守恢复，
以及 child 一次性材料在注册表换代与重开之后不被复活。初次测试因 fixture 缺少
native input 绑定而失败，修正的是测试初始化，未放宽产品准入。

回归期间还暴露并修复了一处投影缺陷：按需发布的作用域被并入周期作用域集合后，
会被当作“不再 pending”而清空，抹掉另一个归属仍在读取的批次。现在按需发布只发布
该作用域，不改动周期集合。

`child-epoch-build-1/rerun.log` 中 Subject library 的 420 秒阶段先报告两个用例
`FAILED`，随后在完整失败摘要产生前被终止。后续四线程局部运行与默认线程完整运行
分别通过，只证明各次运行的结果，不能据此归因于宿主负载或排除产品竞态；原因未定。

`child-tool-verification-r3/receipt.json` 的两条测试命令均退出 0，但外层检查因
进程组仍存在而退出 1；原始失败保持不变。后续进程快照发现一个已退出、由 PID 1
持有的 `kill` zombie，其组内没有执行中进程。由于外层未保留原 Cargo PID，不能把
该组归属写成确定事实，也不能声称本次所有进程组均已消失；这与原生 CLI 观察中
已确认的正常退出、进程组消失是不同的证据边界。

测试超时仅说明观察未在指定窗口内完成，不能单独归因于宿主负载，也不能由后续通过
排除产品缺陷。完整用例耗时不能代替内部等待阶段的耗时；逐次启动并等待结束的重复
运行不构成并发证据。必须保留原始失败、实际命令与可执行文件身份，不以放宽观察
时限代替原因调查。

2026-11-02 的探针记录了一次约 6.92 秒后被观察到的超时：完成了三轮派发检查，
其中已完成的 `run_once` 调用最长约 164.7ms；到期后的快照有一个 ready 结果、
一个 `Running` 任务和一个 broker 占用。`progress_events` 实际计数的是循环迭代，
不是持久化进展；来自多个用例的逐轮日志也未绑定唯一用例身份。这些读数没有直接
测量 SQLite/fsync 阻塞、任务调度间隔或 provider 的发送阶段，因而不能据此证明
"产品正常推进"或将原因确定为磁盘阻塞。此前相应的因果结论撤回。

现有测试辅助函数使用 30 秒的逐轮 `tokio::time::timeout`，并在轮次开始时检查
120 秒的累计墙钟时间。这是比原 5 秒等待更大的观察窗口，不是产品修复证明，
也不是脱离墙钟的轮次预算。对照仅覆盖可挂起的 pending future 与可协作调度的
不收敛循环；Tokio 超时不能抢占同步阻塞代码，累计时间检查也不构成严格的函数
返回时限。原始超时及其原因仍应单独保留，不能由放宽后通过的套件代替结论。

父代理集成后的验证建议（同一套 native consumer / loopback 装置）：

1. 编译 + `cargo test -p shenko-subject`（含已迁移的 `model_child_tests.rs`）；
2. loopback provider 依次返回：一次带 `tool_calls` 的输出 → 一句结果 →
   一句最终答案，断言产生了 **两个** step operation、**一个** 工具子任务、工具结果
   出现在第二个 step 的 payload 里；
3. 断言有限的作者预算可超过主体单步预算、transport 默认输出值及 32 步/工具次数；
   保留并另行验证父任务剩余额度和实际 provider/资源准入；
4. 断言 `[reply:...]` 在无授权时不产生 publication 行、有授权时产生与主体自身
   publication 同构的行；
5. 断言未决步在重启后**没有**第二次 wire 请求，且 operation 停在 `reconciling`；
6. 真实模型（owner 选定的 Coder390 通路）跑一次多步 + 一次工具调用，记录真实
   transcript 与结果。

未验证项不得被当作"已通过"。

<a id="spec-5-3"></a>
<!-- migrated-contract: SPEC:5.3 -->
## 5.3 委派与对话

外部消息默认进入主体结构化输入序列，由它决定理解、回复或委派；不能默认跳过主体直接交给另一个长期聊天人格。普通聊天可由有限对话 child 生成并在有效委派内发送。主体选择其角色、完整 system prompt、所用模型与必要的人格上下文；child 可以有不同工作角色，不必机械复制整份主体 system。免打扰/垃圾过滤按 [§13.8](subject-runtime.md#spec-13-8) 进入可追溯的延期或隔离状态，仍可由主体回看。

D2 已裁决：允许有限直接发布。主体在 handoff 时可一次授予 ReplyGrant，绑定 task/generation、目标 provider/account/conversation/thread、所回复事件、可发消息类型、完成/取消条件和必要的有效期。child 在有效委派内可把文本、附件或动态 UI 交给渠道插件直接发送，无需主体逐条再写一次，也无需每条询问人类；研究任务没有该委派时按通常结果路径回传。

一个逻辑回复只登记一个发布责任人。进展、澄清、阶段成果、最终答案和失败分别记录；“收到，正在查”不吞掉最终答案或随后失败。直接发送后，主体消费内容摘要、来源和投递回执，不默认再复述同一答案。peer 广播/自动回传不产生新的外部发言委派，也不形成主子互相自动回复的无限链。

发送前校验当前任务版本与有效委派；取消/改目标后的晚结果不抢发。发件箱持久记录 prepared/dispatched/confirmed/failed/unknown、逻辑 reply ID、结果 revision 和平台消息 ID。内部 Agent 收到、平台接受、人类已读、任务完成是不同状态；发送后断线先核查，平台缺少幂等/查询时如实保留不确定性。消息已经发出后，撤回/编辑是独立操作，不能把 task 取消当消息从未存在。已完成结果的交付不应额外占用推理 slot。

参考 OMP 固定版本的 owner-routed async-result、父消息/有效 steer 驱动的有限跟进、canonical result 接受条件、delivery epoch 与防重复 relay。其 IRC 为 Agent 间 mailbox，主 UI relay 为展示；这不是现成的 QQ/飞书外发能力。本产品在相应思想上增加 durable 渠道发布合同。[OMP 结果接受/回传](https://github.com/can1357/oh-my-pi/blob/0b5c27ab24719c86a5986b95ee55f4e75bc1aaa0/packages/coding-agent/src/task/executor.ts)、[async delivery](https://github.com/can1357/oh-my-pi/blob/0b5c27ab24719c86a5986b95ee55f4e75bc1aaa0/packages/coding-agent/src/session/async-job-delivery.ts)、[IRC bus](https://github.com/can1357/oh-my-pi/blob/0b5c27ab24719c86a5986b95ee55f4e75bc1aaa0/packages/coding-agent/src/irc/bus.ts)。每次完整指定 child system prompt 和不同模型是本产品一级能力，不误称 OMP 普通 task wire 已普遍提供这两个参数。

子 Agent 进度应包含：当前阶段、完成证据、下一阻碍、预算使用、工作分支、待处理外部副作用。主体获得有限结果包，不把每个孩子的全部思考串回自己的 context。记忆读写的确定性步骤可以在 memory worker 内不调用模型；只有语义反思/综合需要推理，避免每次读取强制额外 LLM 回合。

<!-- /migrated-contract: SPEC:5.3 -->

<a id="spec-5-5"></a>
<!-- migrated-contract: SPEC:5.5 -->
## 5.5 共享能力全集与主体—child 双向协作

主体和 child 使用同一套 Agent 定义、能力目录、插件实现与版本体系；“主/子”是当前任务与 role 的区别，不是两套互不相通、孩子天然缺能力的框架。任何一方都可认识已安装能力、发现缺口、提出安装或开发意图，并按任务需要请求另一方协助。一个 child 产出的插件经验证与提升后进入共享 registry，主体和其他孩子在后续安全边界即可发现，不要求重新启动或复制整套安装。

当前有效 role 决定本轮直接执行入口：主体继续保留 [§5.2](subject-runtime.md#spec-5-2) 的意图、语义记忆和委派职责；文件、SSH、REPL、安装与版本操作由执行角色的 child 完成。共享能力全集不把主体变成第二个文件操作者，也不要求所有 child 接收全部工具 schema 或所有私密上下文。角色、任务 scope、数据可见性、执行 lease 与资源预算分别表达；切换 role 或提升插件有版本回执，不能借修改角色名字绕过当前有效合同。框架本身和这些角色实现仍可按 [§9](self-update.md#spec-9) 自改。

协作不是只返回一次最终摘要。提供持久的双向 dialogue：主体可追问假设、解释目标、讨论设计、提供来源、请求验证；child 可反问需求、报告观察不足、提出能力方案、请求同伴或反馈冲突。每条消息带 task/conversation、sender/recipient instance、role revision、in-reply-to、来源与附件引用；状态至少区分已收、已投递、已处理、已取代。恢复后续接同一讨论，不重复发起孩子或执行已完成动作。

对话可以异步进行。等待回答、等待工具和等待孩子时释放模型计算许可；每个接收者的对话更新按自己的顺序处理。主体仍只有一条有效决策序列，child 仍有目标与终止条件。主子双方引用同一证据/插件产物，而非在各自 context 中反复复制全部历史。自然任务验收应包含 child 主动指出“现有工具看不到选中项”并与主体共同收敛出修复方案。

<!-- /migrated-contract: SPEC:5.5 -->

<a id="spec-14-5"></a>
<!-- migrated-contract: SPEC:14.5 -->
## 14.5 递归收敛

子任务形成 DAG，有父预算账户和唯一语义指纹；相同查询/来源/实验去重。spawn 只分配已有预算，不凭递归增加总预算；为最终比较、复核和交付预留份额。工具 IO 可并行，推理 admission 与 KV 驻留独立调度。

研究阶段先扩展假设，再围绕证据缺口收敛；达到阶段验收、边际收益下降或本阶段资源需要调整时，保存当前结论、证据、未知点和继续成本。D9 允许兴趣长期续开，不能把阶段结束、暂时没有用户用途或一次预算耗尽当作必须永久停止的理由。主体可自主分配下一阶段，也可选择改变/放弃兴趣；阶段产物便于连续性，不是必须定期向人交作业。

验证采用相同总资源预算比较：保留全部上下文、summary、reset、selective reminders、reset+reminders；计入主体/子 Agent/记忆/judge 的全部推理与冷 prefill。任务正确率、证据覆盖、重复错误、延迟、资源消耗共同评估，避免只追 cache hit 或多开孩子数量。

<!-- /migrated-contract: SPEC:14.5 -->

<a id="spec-53"></a>
<!-- migrated-contract: SPEC:53 -->
# 53 子代理命名 / Child Agent Naming

来源：用户指示 2026-11-06；与 [§1](architecture.md#spec-1)「框架／产品名与每个 Agent 的姓名分开，实例初始化时由用户命名或让 Agent 自己命名」一致。

Shenko 的子代理（child agents, `ChildIdentity`）由主体自主命名，而非使用随机 UUID 或数字序号。命名规则：

- **有意义**（meaningful）：名字反映任务性质、角色或个性特征，使人和主体在日志、对话和 journal 中能直觉识别。
- **可记忆**（memorable）：名字简短、可发音，适合在对话和消息中引用。不使用 `child-3f8a-b2c1` 这类标识。
- **反映任务或个性**（task- or personality-reflective）：执行编码任务的子代理、执行研究的子代理、执行通讯的子代理各有不同名字风格，主体可按自己的 awareness 和 taste 决定命名方案。

```rust
/// 子代理身份。名字由主体选择，不随机生成。
/// Child agent identity. Name chosen by the subject, never randomly generated.
pub struct ChildIdentity {
    /// 人类可读名字，例如 "Kael"、"笔砚"、"Scout"。
    pub name: String,
    /// 可选的角色或任务描述。
    pub role: Option<String>,
    /// 内部唯一标识，仍由 CAS 或序列生成，不暴露给用户。
    pub internal_id: ChildId,
}
```

命名不是装饰。`ChildIdentity.name` 出现在 journal 条目、outbox 消息署名、日志输出和主体对话引用中。主体可以修改已有子代理的名字（作为该 identity 的一次 revision），旧名字保留在 journal 历史中。

当用户在实例初始化时选择让 Shenko 命名自己的子代理时，主体按自身 awareness 和 personality 选名，不请求人类逐个批准。如果用户希望自行命名某个子代理，这是一条普通指令，主体执行即可。

<!-- /migrated-contract: SPEC:53 -->

## Implementation appendix: owner-answer continuation

Continuation admission reads the completed child through the existing S1
transaction, without re-locking the Store connection. A continued finite run
inherits the recorded discussion and remaining budget but has its own operation,
request and attempt. The question's original operation, attempt, E1 and raw
receipt remain unchanged across reopen and continuation. The scripted loopback
consumer answers native metadata probes separately from generation requests;
this mechanism check does not establish real-model efficacy.

## Implementation appendix: frozen construction inputs

`FrozenChildRouting` groups the retained schema and child-provider bindings.
Transport and software generation remain explicit construction inputs selected
by the delegating S0 or stored in the frozen contract. This grouping is not
serialized, does not resolve live routes, and cannot add a grant. Schema 2/3/4
validation rebuilds from those same retained inputs; this continuation-entry
change leaves the serialized `FrozenModelChild`, prompts, budgets and equality
check unchanged.

Why: construction and validation need a single explicit set of frozen runtime
inputs, not an additional source of policy. Continuation accounting uses the
occupied/vacant map entry itself: a newly observed source reads its durable
remaining budget once, and subsequent siblings subtract from that same entry.
A fallible Store read remains an error; an assumed map insertion must not add a
panic to S1 admission.
