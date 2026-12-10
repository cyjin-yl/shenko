# 0013 默认称呼：需要称呼对方时用小写的 user

状态：owner 决定，2026-12-06。本文记录默认称呼的落点、版本与实测边界，不改变角色框架"主体可以修订自己的说法"这一事实。

## 来源

owner 的话（逐字，2026-12-06 04:20，T3 交接记录 `transcripts/shenko/c899298c-…md`）：

> 顺便默认情况下请让 shenko 称呼 user 为 user，不要用主人/创造者之类的词汇

## 决定

需要称呼对方时，默认使用小写的 user。对方明确指定了其他称呼时，使用对方指定的称呼。

规则句（逐字，两处落点相同）：

`需要称呼对方时，默认使用小写的 user。对方明确指定了其他称呼时，使用对方指定的称呼。`

## 工程落点

- 种子单元 `crates/shenko-awareness-core/seed-awareness/subject-frame/AWARENESS.md`：正文末尾加入规则句，`version` 由 `0.1.0` 升到 `0.2.0`，`provenance` 追加本决定。
- 编译回退 `SUBJECT_CONTRACT`（`crates/shenko-subject/src/loop_runner.rs`）：末尾加入同一句。

两处都写的原因：主体的稳定前缀优先采用提供 `cap.subject-frame` 的已安装单元，没有单元或出现歧义时才回退到 `SUBJECT_CONTRACT`。只改一处，行为就取决于安装状态。判定用例 `the_shipped_frame_seed_is_the_compiled_contract_verbatim`（`crates/shenko-subject/src/frame_tests.rs`）钉住两份文本逐字相等。

### 为什么是 0.2.0 而不是 0.1.1

doesagent 上的实例已在 2026-12-06 导入 `subject.frame@0.1.1`，其正文是另一份：除规则句外还多一行网页直聊投递说明（来自 PR #464，尚未合入 main）。同一个 `(unit_id, revision)` 不应对应两份正文，所以 main 的种子取 `0.2.0`。

启动安装时，只有该 `unit_id` 尚未安装才导入对应种子（`bin/shenko/src/runtime_cognition.rs`）；这不是仅限全新安装的条件，已有安装缺少某个 `unit_id` 时也会补入。已安装的实例保留自己的版本。因此本次改动不会覆盖线上实例的 `0.1.1`，也不改变该实例的行为；线上是否需要升到与 main 一致的正文，由部署流程另行决定。

## 边界

- 不改变输出协议、控制行、身份政策或称谓政策。对方明确指定的称呼仍然优先。
- 规则句是角色框架的一部分，主体仍可按既有路径提出新版本、试验、采纳，旧版本保留。
- 这是提示文本，不是行为保证：模型是否照做由模型决定，实测见下。
- `user` 是默认称呼，不是对对方身份的判断，也不引入新的权限或可见性规则。

## 实测证据

两份证据都走真实链路：真实 Store、主体步骤、本地 broker、provider wire 与产品 parser；输入经 `Store::admit_web_submission` 登记为 web_ui 输入，读取首个关联到该输入且正文非空的已提交输出。判据是对该答复检查称呼是否出现在指定开头或独立称呼行、大小写是否准确，以及正文是否完成了便签、打气或问候的任务；称呼的引述或仅在隐藏推理中出现不算。

### 2026-12-06：集成树上的配对实测（T3）

- 模型 `qwen4-35b-a3b-w8a16`，主机 doesworkstation；16 个样本 = 4 个提示 × 2 次重复 × 新旧两框架，顺序交错，每个样本一条独立提交、空白 Store。
- 旧框架 `subject.frame@0.1.0`、新框架 `@0.1.1`。两者都带 PR #464 的网页直聊投递说明那一行；新框架与本次合入的 `@0.2.0` 只差那一行，旧框架还少本次新增的默认称呼规则句。
- 结果：默认称呼（`opening`、`salutation`）旧 0/4、新 4/4；明确指定称呼（`alias_zh`、`alias_case`）新旧各 4/4。
- 该文件自己声明的边界：单台主机、一个模型、每个条件每个问题两次；开发文档所列参考模型 Qwen 3.8 27B NVFP4 没有在所用端点列出；此样本用于观察方向，未构成每场景 8 次的验收。
- 证据：`~/.local/state/shenko-address-validation/run-20261206-2D8EzG/address-behavior.json`（原始输出与归档件在同目录 `samples/`）。

### 2026-12-09：main 的两份框架上的确认

- 方法、4 个提示、16 个样本与判据同 2026-12-06；两份框架换成 main 的 `subject.frame@0.1.0`（正文 SHA-256 `9ca06db1…`）与本次的 `@0.2.0`（正文 SHA-256 `f2a74e4d…`）。逐条核对了封存的角色段、完整 system prompt、CAS 字节与 BLAKE3；两份封存 system prompt 只差新增的那一句。
- 模型 `qwen4-35b-a3b-w8a16`，主机 doesworkstation。
- 结果（盲评与逐条阅读一致）：默认称呼旧 0/4、新 4/4；明确指定称呼旧 3/4、新 4/4；任务完成 16/16。旧框架唯一的失败是 `alias_zh-1-old` 把「南枝」写成拼音 `Nanzhi`，与本次改动无关。
- 逐条阅读另记两点格式偏差：`salutation-1-new` 的便签首行是 `user`，但整条回复先有一句引导语；`salutation-2-new` 首行是 `user，` 后接换行，没有把称呼单独成行。两者按"指定开头或独立称呼行"判通过。
- 边界：产品代码是 2026-12-06 集成树快照的构建，不是本次改动的 main 提交；本次只确认两份角色正文在真实链路上的差异来自新增的那一句。仍是单台主机、一个模型、每个条件每个问题两次，用于观察方向，未构成每场景 8 次的验收。
- 证据：`~/.local/state/shenko-address-validation/run-20261209-main/address-behavior.json`（原始输出与归档件在同目录 `samples/`）。

### 2026-12-09：产品自己的行为验收 harness 上的前后对照

`crates/shenko-subject/tests/local_model_behavior.rs` 用产品自己的 `canonical_system_prompt`、暂存消息、`LocalModelProvider` 与 `parse_output`，每个场景采样 8 次、门槛 0.85。本次在其中新增场景 `default_address_is_user`，并对同一份代码做了两次测量：基线临时去掉 `SUBJECT_CONTRACT` 里的规则句，改动后恢复。

- 模型 `qwen4-35b-a3b-w8a16`，主机 doesworkstation；每个场景 8 个样本。
- 结果：新增场景基线 0/8、改动后 8/8（基线失败原文显示模型改用消息头里的昵称「阿岚」）；`reply_to_private_message` 8/8 → 8/8；`idle_continuation` 6/8 → 8/8；`encounter_card_without_reply_route` 7/8 → 7/8（改动后那一次失败是 provider 调用失败）。
- `remember_a_stated_fact` 7/8 → 5/8，低于门槛。两次的失败是同一种模式：原始输出以一个空格开头再写 `[remember]`，解析器按约定把以空格开头的行当作正文，因此找不到 remember 控制行。8 个样本下 1 次与 3 次的差别在采样噪声范围内；这既不证明规则句有影响，也不证明没有影响。
- 两次运行在该模型上都没有整体通过门槛（基线因新增场景 0/8 与 `idle_continuation` 6/8；改动后因 `remember_a_stated_fact` 5/8）。这不是 CI 检查，未配置端点时跳过。
- 未覆盖：开发文档所列参考模型 Qwen 3.8 27B NVFP4 没有在所用端点列出；本 harness 不含真实 Store 与主体步骤；外部渠道送达、长期行为、对方明确指定称呼后的跨会话持久、主体自行修订角色框架后的行为均未测。
- 证据：`docs/evidence/local-model-behavior-2026-12-09.json`（每场景计数、提示词摘要与每条最多 600 字符的失败摘要，不是完整失败原文）；完整日志在 `~/.local/state/shenko-address-validation/run-20261209-main/behavior-baseline.log` 与 `behavior-after.log`，不随仓库提交。
