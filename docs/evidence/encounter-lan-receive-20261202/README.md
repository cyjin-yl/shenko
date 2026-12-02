# 相遇渠道（局域网组播，只接收）：同机真实进程证据，2026-12-02

- **evidence_id**：`encounter-lan-receive-20261202`
- **requirements**：决定 0008 §4 工程合同第 1 条（相遇记录为持久事实：传输、对方公开身份、时间）与第 3 条（相遇后的对话是渠道会话，进入 IM），只覆盖接收一半；web-interface §5.2“尚未具备”第 2 项的局域网部分。
- **状态**：同机 `implemented` + `verified_real`。不是 `verified_long_run`。真实模型行为为 `waiting_observation`。
- **candidate**：两次最终旅程运行的源码树与提交 `cf09b327` 完全相同（运行后 `git diff cf09b327` 为空）。
  - `cf09b327`、`887dd98b` 与 `52d6323e` 是工作流在验证进行中拍下的 WIP 快照，不是本次作者提交。
  - 第 1 次运行的 `source_revision` 记作 `887dd98b`：读取 HEAD 时快照提交还没落下，但工作树内容已经与 `cf09b327` 相同。第 2 次运行记作 `cf09b327`。
  - 基线是 `9ffc6e1b`，即已合并 `origin/main` `11b77fe3` 的分支头。
- **environment**：项目 devcontainer，Linux 6.18.44，rustc/cargo 1.98.1，单机，单一网络命名空间。构建参数为 `CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0`。组播走本机回环投递（`IP_MULTICAST_LOOP`，TTL 1）。
- **不含密钥材料**：测试对方的私钥文件加载后立即删除；保留的 JSON 只含公开身份。

## 运行了什么，观察到什么

### 真实进程旅程：`cargo test -p shenko --test encounter_journey`

测试位于 `bin/shenko/tests/encounter_journey.rs`。它在临时目录里启动真实的 `shenko start`，测试组播端口取 `48100 + pid%1000`，永远不是产品端口 47077。

1. **阶段 A：只恢复运行时，没有配置模型。**
   - stdout 出现 `Subject: capacity blocked`。
   - 测试按顺序向组播组发送：1 张篡改名片、1 条乱码、同一对方的 3 张新鲜名片（nonce 各不相同）。
   - 结果：入口账本恰好 1 行，`source=encounter`，已投递、未确认；该行原始数据报与第一张新鲜名片逐字节相同；`inbox_events` 中 `encounter` 原件 1 条；没有创建 `encounter/` 密钥目录。
   - Store 里有 `health:listening`（端口即测试端口）与 `capabilities:declared`（第一条说明含 `239.255.77.77:<端口>`）两条渠道事实。
2. **阶段 B：同一安装，接本地 OpenAI 兼容桩端点。**
   - 第一个 `/v1/chat/completions` 请求（S0）里，暂存输入是插件的单行文本：`[event <id>] [相遇 · lan.multicast · <UTC>] 收到一张签名名片……公开身份：ed25519:<64 hex>（身份以此公钥为准）。展示名："Mika"……本通道目前只接收名片，没有可回复的路线。`
   - `GET /api/conversations` 恰好 1 条 `encounter` 消息，字段为：
     - `direction=inbound`，`thread_shape=one_to_one`；
     - `thread_key=encounter:<agent>|encounter|ed25519:<hex>`，`thread_label=相遇 · ed25519:<8 hex>…<4 hex>`；
     - `sender_id` 为对方公钥，`sender_name=Mika`；
     - `message_id` 等于账本行的 event id。
   - 桩端点回复显式的 `[dispose] … acknowledged` 之后，账本行的 `disposition_ref` 才出现（形如 `<ledger>/25`）。
   - 随后用 `shenko runtime pause` 在持久边界暂停主体，再发 SIGINT，进程干净退出。
3. **阶段 C：重开。**
   - 主体仍处于暂停：2 秒内模型请求 0 次。
   - 会话与阶段 B 完全相同；账本仍是同一行，已确认；`inbox_events` 原件仍是 1 条；仍没有密钥目录。
   - `runtime resume` 后，主体走了 1 轮，这一轮的最新用户消息不含该事件。再次暂停，然后干净退出。

两次最终运行都通过：

| 运行 | 用时 | 测试组播端口 | 结果 JSON |
| --- | --- | --- | --- |
| 1 | 19.00 s | 48740 | [journey-run-1-result.json](journey-run-1-result.json) |
| 2 | 18.90 s | 48282 | [journey-run-2-result.json](journey-run-2-result.json) |

两次的计数相同：

- 阶段 A：账本 1 行，原件 1 条，未确认，无密钥目录；
- 阶段 B：模型请求 2 次，S0 是第 0 个请求，原件 1 条，已确认；
- 阶段 C：暂停期间模型请求 0 次，恢复后 1 轮，该轮重新暂存该事件 0 次，原件 1 条，账本 1 行。

### 旅程成形前失败或被替换的尝试

以下尝试按原样记录，没有删去。

- **桩只回一行普通想法。** 阶段 A 通过；阶段 B 的 S0 与 IM 会话检查都通过。之后等待账本确认 120 秒超时。
  - Store 里该事件的处置是 `deferred`，理由为“本轮未明确处置；系统保留待复查，未推定主体决定忽略”。
  - 该事件在之后每一步都重新暂存，约 2 分钟内共 25 个模型请求，账本行一直未确认。
  - 这是现行合同的行为：未显式处置的输入保持 `deferred`。所以桩改为对每个暂存事件回复显式 `[dispose]`。真实模型是否会这样处置，本证据不证明。
- **桩回复 `[dispose]`，但在任意时刻发 SIGINT。** 连续通过 3 次（16.06 s、15.46 s、15.36 s）。
  - 第 4 次在阶段 C 的 SIGINT 恰好落在一步的 S1 提交期间。进程以状态 1 退出：`runtime authority requires reconstruction: chosen action … has no local applied marker`（`runtime_authority_fenced`）。
  - 这是既有的停机语义，与相遇渠道无关。
- **改为挂起空闲轮次的请求再停止。** 阶段 B 干净退出，但重开后主体按 Unknown 规则停在“subject step 3 holds unreconciled dispatch debt”。
  - 最终改用 `shenko runtime pause`：在持久边界暂停后再停止，并跨重开保持暂停。这一版在提交 `887dd98b` 加上未提交的测试文件上通过 2 次（18.40 s、18.77 s）。
- 之后 `runtime_encounter.rs` 只改了一处：监听关闭且账本打不开时，也写一条 `encounter_ledger_unavailable` 运行时错误。这条路径旅程不经过。上表两次运行就是改动后的最终源码。

### 其他检查

| 命令 | 结果 |
| --- | --- |
| `cargo build -p shenko` | 通过。触及的文件没有新告警；库原有 5 条告警。 |
| `cargo test -p shenko-encounter` | 10 通过：第一步原有 7 条（card 与 lan 两条已迁移到新接口），阶段 A 新增 3 条（channel、presence、listener）。 |
| `cargo test -p shenko-subject --test channel_boundary` | 8 通过。`contract_text_comes_from_the_registry` 断言：注册 `EncounterChannel` 后，`canonical_system_prompt` 与 qq-only 以及空注册表两种情况都逐字节相同。 |
| `cargo test -p shenko-subject --test local_model_behavior` | 打印 `SKIP local_model_behavior: set SHENKO_LOCAL_MODEL_URL …`，未运行。 |
| 同上，`SHENKO_LOCAL_MODEL_URL` 指向本地脚本桩，`SHENKO_BEHAVIOR_SAMPLES=1`、`SHENKO_BEHAVIOR_MIN_RATE=0` | 只检查管线，不是模型测量。`encounter_card_without_reply_route` 一行送出的用户消息是插件的相遇单行文本，没有退回通用的 `[source] {...}`。桩的固定回答在该行检查下为 1/1；在 QQ 回复与记忆两行下为 0/1，符合预期。 |
| `cargo test -p shenko --test start_boundary` | 2 通过（13.18 s），harness 设置了 `SHENKO_ENCOUNTER_LAN=off`。运行于上述账本日志改动之前；该改动只影响“监听关闭且账本打不开”的路径。 |
| `cargo clippy -p shenko-encounter -p shenko --lib --no-deps -- --force-warn clippy::all --force-warn clippy::unwrap_used --force-warn clippy::expect_used`（最终源码上重跑） | `shenko-encounter` 0 条。`shenko` 库 16 条，没有一条落在新增或改动的行上：`runtime_adapters.rs:118` 的 `type_complexity` 是原有健康循环，提取函数后行号前移。 |
| `cargo clippy -p shenko --test encounter_journey --no-deps -- --force-warn clippy::all` | 该测试文件 0 条。 |
| `python3 scripts/check_kernel_boundary.py --baseline-ref origin/main` | `new_violations: []`。基线违例 19 条 plugin_reaches_core、7 条 core_depends_on_plugin，均未变化。 |
| `python3 scripts/check_docs.py --verify-migration` | `errors: []`，在本记录写入之后运行。 |

## 未覆盖，不能据此声称

- 真实模型对相遇输入的反应：`encounter_card_without_reply_route` 未在任何模型上运行，状态为 `waiting_observation`。
- 真实模型会不会显式处置相遇输入：不处置时，该输入会以 `deferred` 在之后每一步重新暂存，见上面第一次尝试。这一点需要用真实模型测量；必要时为该场景补一条处置检查。
- 两个产品 Shenko 相遇：本主体不广播名片，也不持有密钥。
- 多主机局域网、Wi‑Fi、过滤组播的交换机、IPv6 与蓝牙。
- 相遇原件复制到同主体的其他节点：走的是既有复制类别，本次没有运行。
- 超出单元测试预算的持续泛洪，以及长时间运行。
- 重启后相遇期从账本恢复：相遇期状态目前只在内存里。
- `component_process`、`ssh_wasi_client` 与 `cognition_self_learning` 三个 harness 只加了 `SHENKO_ENCOUNTER_LAN=off`，本次没有重跑。
