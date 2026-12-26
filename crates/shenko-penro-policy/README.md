# shenko-penro-policy

本库移植 [DSH Live Compact v1.3.1 内的 Penro Loop v1.2.0](https://github.com/Tranquillitatis-Lab/dsh-live-compact/tree/06db77a52f9525d3e16eca2f20972ccf9fe8344b)。它只计算决策、归档视图和折叠计划。宿主负责注入通知、保存原始经历、授权有效期、归档和窗口提交。策略估价不能作为实际 KV 命中记录。

## 一次决策

1. 用 `PolicyConfig::new(usable_window)` 指定可用窗口。`rates::resolve_price_rates` 依次取显式 `PricingMode::Rates([输入, 缓存读取, 输出])`、有效宿主报价、目录或模型族估计，最后回退到 `[10, 1, 50]`。本地模型可传相同单位的相对成本，并独立设置 `cache_write_multiplier`。价格悬崖和轻量模型系数分别由 `resolve_pricing_cliff`、`resolve_model_conservatism` 解析，宿主将结果写入 `cliff` 和 `options.lambda`。
2. 按 surface 顺序提供 `DecisionInput.nodes`，包括用户、未完成组和其他占用后缀的内容。`latest_tokens` 使用当前总压力。每个实际请求只调用一次 `decide` 或 `decide_with_rent`。重复调用会重复计租并推进冷却。`DecisionOutput.notice` 是简短诊断，`notice::render_fold_notice` 生成实际展示内容和与之匹配的 `FoldGrant`。
3. 用户换轮调用 `on_user_turn`。复用和卸载反馈分别走 `on_reuse_observed` 和 `on_offload_outcome`。实验档可在卸载时调用 `register_offload` 并保存票据，首次回读时调用 `register_reread` 转移该次试验的剩余权重。同一事件只走一种记账方式。
4. 整个 `PolicyController` 可用 serde 持久化。恢复时连同会话和配置一起核对，重新提供自定义租金回调。`update_config` 允许调整窗口和费率，切换预设需新建控制器。

## 从通知到提交

- 只向模型开放 `FoldChange`。`text` 必填，显式 `null` 表示删除。实验档 `correction:true` 是单独的尾部追加操作，不能作为覆盖原文的折叠提交。
- 宿主保存通知返回的 `FoldGrant`，按会话、模型和 surface 代际绑定。`FoldValidationInput.groups` 包含完整的当前组序列。每组 `node.tokens` 为将移除的消息成本。`retained_tokens` 按 `changes` 顺序提供最终检查点成本，计入目录、删除标记和转移链接。模型不能提供这些计量值或授权状态。
- `balanced_before` 和 `balanced_after` 以 `surface_seqs` 的位置为索引，分别表示该消息之前和之后没有悬空工具调用。`outer_seq` 是本次调用的序号。`todo_updates` 按新到旧排列。
- `validate_fold_changes` 失败时可将 `FoldReject.reason` 作为普通工具错误返回。成功后仍要由宿主在写入前复核调用、授权和当前 surface，保留原始记录并整体提交。提交成功后以计划的 `observation` 调用 `on_compacted`。若只做本地确定性摘除，用 `on_local_work_pruned` 按比例核销相应租金，并用 `on_surface_delta` 修正步长基线。
- `readable` 处理原始文本。结构化消息使用 `render` 后接 `readable_lines`，可注入实际 token 估算器。`recover_body` 还原文本的原始 JSON 词素、空白和长行边界。完整消息对象由宿主另存。

单项净节省门槛为 `max(256, ceil(移除量 × 0.01))`。实验档允许对单条摘要显式 `override:true`。Shenko 对合并转移组始终校验整体净节省，主摘要的 `override` 不豁免整组。这一限制比上游 `penro-fold.js` 的 `commit` 更严格。
