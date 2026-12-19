# 当前状态地图

这个目录记录**当前状态**，不记录历史快照与进度板。

| 文件 | 内容 | 维护者 |
| --- | --- | --- |
| [coverage.json](coverage.json) | 逐项记录[需求索引](../requirements/requirements.json)中全部需求的规格、实现、证据状态、验收用例归属及阻塞原因，并以真实符号关联源码与合同 | 验证与证据切片 |

阅读方式：

- 需求、行为、来源和验收用例的当前总数以[各 JSON 索引](../requirements/README.md)的 `count` 为准。
- `specification_state` 记录需求在[现行领域合同](../INDEX.md#领域合同)中的规定情况。根 `SPEC.md` 仅作导航。`implementation_state` 记录源码的实现程度，`evidence_state` 记录已取得的证据状态，三者互不替代。
- `satisfied` 只有在有真实证据引用时才为真。源码存在、类型齐备、模拟通过都不构成满足。
- `acceptance_case_ids` 指向 [../requirements/acceptance-cases.json](../requirements/acceptance-cases.json) 中的具名验收场景；需求没有具名 case 时仍需补足验证，条件不适用要保留依据，不能删项提高比例。
- `source_contract_trace.symbols` 是源码到当前合同的单一追踪入口；注释迁移来源、原始字节和历史任务卡另外标明，不能作为运行证据。字段、绑定范围与源码拥有者的引用清理规则见[索引说明](../requirements/README.md#源码注释到合同的单一追踪)。

证据只归属于实际覆盖的合同。组件运行通过可保留为组件事实；playground helper、事件分类、脚本化流或 Node 测试不能直接完成主体自改、主体输入、真实流式调用或浏览器验收。case 的 `applicability` 说明既有记录的范围，`verification_status` 按该行完整合同判定。RT17、RT19、AW15 保留其组件或单元级通过范围；G58、G60、RT18、RT20、UI-S11–UI-S14、PG06、PG07 的完整合同仍未验证。原 236 条验收定义作为历史基线与既有通过记录一并保留。

R148–R165 的 case 与证据按各自需求收窄，不复用其他领域的通过记录。

R152 的默认处置规则已由 [#325](../decisions/product-rulings.md#input-disposition-definition-conflict-20261112) 确定。主体未处置的输入由系统记为 `Deferred`，并注明“无主体决定”。主体显式给出的 `Ignored` 仍为终态。[AW13](../specs/verification.md#verification-reconciliation-20261129) 尚未通过验收。R152 仍缺覆盖自动延期、轮转和重启接续的具名真实运行证据，[覆盖账本](coverage.json)记录为 `implementation_state=partial`、`evidence_level=none`、`satisfied=false`。

历史上的 goal 状态快照（2026-10-27）与旧进度板、22 张社区任务卡已按 [§48.5](../specs/architecture.md#spec-48-5) 归档到 [../history/progress-20261101/](../history/progress-20261101) 与 [../history/task-cards-20261101/](../history/task-cards-20261101)，只保留来源，不是现行状态。

当前源码的接线程度（已接线 / 仅源码 / 未实现）按实现范围记录在 [../IMPLEMENTATION_DOCS_MAP.md](../IMPLEMENTATION_DOCS_MAP.md)；真实运行证据在 [../evidence/](../evidence/README.md)。

更新保留可恢复事实，不记私有思维链或凭据。接续规则见 [../governance/CONTINUATION.md](../governance/CONTINUATION.md)。
