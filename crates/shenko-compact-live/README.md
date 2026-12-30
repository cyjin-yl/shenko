# shenko-compact-live

本 crate 将 [DSH Live Compact v1.3.1](https://github.com/Tranquillitatis-Lab/dsh-live-compact/tree/06db77a5) 的入站预览和确定性小切移植到 Shenko `ContextPolicy` 合同，manifest 跟随 `shenko_context_policy::CONTRACT_VERSION`。它不调用模型、不执行文件或网络 I/O，也不自行启用。宿主可以通过 Cordis 加载 `LiveCompactPlugin`，或用 `LiveCompactPolicy::new(config)` 构造策略。注册、归档与读权限属于宿主。

## 安装与使用

`shenko context policy list` 列出 `policy.live-compact`。首次安装默认停用。以下命令替换配置并启用策略，配置中省略的字段使用默认值。

```sh
shenko context policy config live-compact '{"trigger_ratio":0.8,"keep_rounds":2,"ingress":{"read_hard_cap_tokens":10000}}'
shenko context policy enable live-compact
```

启用保留原有策略顺序。要优先尝试 Live，可将 `shenko.context-policy` 的 `compaction_preference` 设为 `["live-compact"]`，其他策略依次留作候选。`shenko context policy disable live-compact` 撤回运行实例，已提交窗口仍可读取。

`LiveCompactPolicy::prepare` 只读已提交的历史。对独立成功的超长工具对和达到 `ingress.read_hard_cap_tokens` 的独立成功读取，L1 可以在 L2 证据卡上附加预览。图片、未完成调用和最近保留轮不参与替换。原始事件和工具执行路径不变。

`StoreHistory` 从当前分支可见的原生委托合同取得工具种类，保留 provider 名供回放。Live 按该种类排除编辑、写入和历史回读，无法绑定的原生工具保持原样。对 MCP 纯文本回执，只用 `result.observation.text` 估价并扫描诊断，卡片另列 `source_receipt`、`learning_source`、`evidence_ref` 等来源。原生工具没有合格预览时放弃指针。

`history.query op=read seq=…` 按原始事件序号取回完整记录。`StoreHistory` 按实际读取响应的 JSON 字节数核对 480 KiB 交付上限，包括行内重复的回执和转义开销。区间内任何事件超限，Live 都保留该事件。停用策略不会撤回已提交的窗口，也不会影响历史工具的读取权限。

`ingress` 的默认价格、读阈值、携带步数和回读先验来自 `shenko-penro-policy`。`read_hard_cap_tokens` 默认为 12000，最小为预览成本的两倍。非读工具的预览使用 Penro 的 `compute_bash_ingress_threshold` 和 `should_offload_measured_ingress`。重复准备窗口不会给会话重复计租。此路径不调用模型、不发折叠通知，也不提供 `context.fold`。

## 单独启用 Penro Compact

`policy.penro-compact` 与 `policy.live-compact` 共用历史读取合同，分别安装、配置和停用。新节点和升级节点首次安装 Penro 时都保持停用。可用以下命令设置相对费率后启用。

```sh
shenko context policy config penro-compact '{"preset":"latest","rates":[10,1,50],"trigger_ratio":0.85,"keep_recent_units":2}'
shenko context policy enable penro-compact
```

如需优先尝试该策略，将 `compaction_preference` 设为 `["penro-compact"]`。`shenko context policy disable penro-compact` 可撤回实例。三个预设为 `latest`（默认）、`paper-v1`、`experimental`。`rates` 依次为输入、缓存读取、输出价格，缓存读取价须大于零且不超过输入价。`paper-v1` 固定保守系数，其余预设可设正数 `lambda`。`keep_recent_units` 默认 0，表示在最后一轮用户消息及其后续事件之外，不再额外保留更早的可折叠单元。

策略从只读事件生成授权，按整个条目生成摘录，使用原始序号提供回读位置。短 JSON 正文经 [Penro 可逆视图](../shenko-penro-policy/README.md) 展开，`@@json-layout` 等归档元数据不进入摘录。每条摘录默认最多 1200 个 UTF-16 单元，`digest_max_chars` 可设为 256 至 32000。每批最多 8 条。任一条未通过配对、授权或净节省校验时，注册表可尝试后续策略。策略不调用模型，不把内部通知或工具说明添加到请求，也不修改历史或安装权限。

## 接入约定

- `preview(&IngressInput)` 只计算候选。宿主提供结果原文、经核实的前台退出码、估算函数（可用 `shenko_context_policy::estimate_tokens`）以及不可变归档地址。仅当原文已成功归档且可按该地址回读时，宿主才可替换文本，保留原始错误状态和非文本内容。无候选、写入失败或地址冲突均保留原文。`seq:42` 或 `42` 表示 `history.query` 的原始事件序号。使用 CAS 地址时需由宿主提供对应的 `context_read` 解析服务。
- `workspace.read`、`media.read`、只读 PTC 等在 12000 tokens 起考虑预览。编辑、写入和历史回读排除在外。非读默认使用上游无定价卡时的相对价格 `[10, 1, 50]`、10 步携带和 0.1 回读先验，可经 `ingress` 配置覆盖。错误或非零退出至少保留到 8000 tokens；正文末尾的 `[error: …]` 或 `[error]` 标记先于阈值识别，同样按错误处理。只有成功搜索或退出码确定为零的前台 shell 才能因窗口压力提前预览。宿主应排除中止、嵌套、封存或仍在执行的结果，不能把未知退出状态填成零。
- `read_page` 只接收已经获准读取的内存字符串。行从 1 开始，列从 0 开始按 Unicode 标量计数。每页最多 500 行，每行最多 16000 个字符，含 JSON 开销不超过估算 3900 tokens。`query` 是在整行上匹配的字面量，超过 512 字符会返回 `invalid_query`。按 `next_offset` 和 `next_column` 续读，同行分片直接拼接，恢复不同原始行时用 LF 连接。
- `LiveCompactConfig` 支持部分 JSON 配置。默认触发比例为 0.85，历史起点为 20000 tokens，一次选一个 1000 至 32000 tokens 的平衡区间，用户与系统正文不计入可节省量。默认保留最近 3 个已结束工具轮，`keep_rounds = 0` 可关闭此项。始终保留领先原文、系统项、末条用户消息、待处理或配对不完整的工具单元、独立思考字段和宿主写入的检查点。检查点只由账本记为系统角色的宿主事件推进保护边界，工具正文、用户消息和模型输出里的同名前缀不生效。`Pointer` 只覆盖独立成功的超长工具对或通过预览门槛的长读取。
- 文本扫描限定于一个候选区间，最多 256 个事件、512 KiB 正文，每次工具结果最多分析 16384 个不同的非空行。入站预览不按行数分配内存：逐行诊断和状态扫描最多覆盖前 65536 行，超出后只保留首 30 行、末 35 行采样和精确行数，原文仍按归档地址回读。卡片上限 8000 字符，失败诊断共用 2400 字符。预算不足、需要截断关键证据、未决助手决策、未覆盖散文达到 20000 字符或占比达到 20% 时，返回 `NoReduction` 让注册表尝试其它策略。实际保留区仍超出硬预算时返回 `OverBudget`。前缀复用由窗口账本在提交时核算。

## 来源与许可证

以各文件的 SPDX 声明为准。`src/cut.rs`、`src/card.rs`、`src/plan.rs` 来源于 Merkyor 的 `plan.js`，沿用 [MIT](LICENSES/MIT.txt)。`src/ingress.rs`、`src/ingress_econ.rs` 和 `src/readback.rs` 分别改写自 `penro-ingress.js`、`penro-policy.js` 及其先验参数、`penro-vault.js`，沿用 [Apache-2.0](LICENSES/Apache-2.0.txt)，归属与修改见 [NOTICE](NOTICE)。其余新增 Rust 代码按 `MIT OR Apache-2.0` 提供。crate 同时包含仅 MIT 与仅 Apache-2.0 的文件，因此 `Cargo.toml` 的包级许可为 `MIT AND Apache-2.0`。移植不包含上游宿主、存储、会话学习或模型压缩逻辑。
