# 相遇渠道（局域网组播，只接收）：同机真实进程证据，2026-12-02

- **evidence_id**：`encounter-lan-receive-20261202`
- **requirements**：决定 0008 §4 工程合同第 1 条（相遇记录为持久事实：传输、对方公开身份、时间）与第 3 条（相遇后的对话是渠道会话，进入 IM），只覆盖接收一半；web-interface §5.2“尚未具备”第 2 项的局域网部分。
- **状态**：同机 `implemented` + `verified_real`。不是 `verified_long_run`。真实模型行为为 `waiting_observation`。
- **candidate**：`4229f5cbc9da426cb1ee624956f52d6a390f1d58`，即分支 `claude/shenko-ui-redesign-qqgizc` 合并 `origin/main` 后的头。合并基是 `764c1fec`。
  - 下文所有命令都在这个提交上运行，运行前工作树干净（`git status --short` 为空）。
  - 运行之后，本记录、决定 0008 的状态条目和 `docs/evidence/README.md` 索引行才改写，并加入两个 `verify-run-*-result.json`。这些都是文档，不改变被测源码。
- **本次验证之前**：第二阶段先由两次实现运行完成，提交为 WIP 快照 `52d6323e`、`887dd98b`、`cf09b327`、`df3a3f71`、`8346dc57`。两次实现运行都在最终验证和复核之前中断，一次因为容器重启，一次因为用量上限。之后 owner 合并了 main（`4229f5cb`）。所以那些运行的观察只作历史记录保留在下面，没有一条被当作本次的证据。
- **environment**：项目 devcontainer，Linux 6.18.44，rustc/cargo 1.98.1，单机，单一网络命名空间。构建参数为 `CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0`。组播走本机回环投递（`IP_MULTICAST_LOOP`，TTL 1）。
- **不含密钥材料**：测试对方的私钥文件加载后立即删除；保留的 JSON 只含公开身份。

## 本次验证运行了什么，观察到什么（2026-12-02，`4229f5cb`）

### 真实进程旅程：`cargo test -p shenko --test encounter_journey`，连续运行两次

运行时设置 `SHENKO_SOURCE_REVISION=$(git rev-parse HEAD)`，并用 `SHENKO_ENCOUNTER_EVIDENCE` 把每次的日志、模型请求体与结果写到临时目录。两次的结果 JSON 保留在本目录。

| 运行 | 开始（UTC） | 测试用时 | 测试组播端口 | 结果 | 结果 JSON |
| --- | --- | --- | --- | --- | --- |
| 1 | 05:32:19（含编译测试目标） | 37.93 s | 48172 | `1 passed; 0 failed` | [verify-run-1-result.json](verify-run-1-result.json) |
| 2 | 05:34:15 | 24.54 s | 48403 | `1 passed; 0 failed` | [verify-run-2-result.json](verify-run-2-result.json) |

两次结果 JSON 的 `source_revision` 都是 `4229f5cb…`，`journey_passed` 都是 `true`，`error` 都是 `null`。测试位于 `bin/shenko/tests/encounter_journey.rs`。它在临时目录里启动真实的 `shenko start`，测试组播端口取 `48100 + pid%1000`，永远不是产品端口 47077。两次的观察如下，计数完全相同。

1. **阶段 A：只恢复运行时，没有配置模型。**
   - 两次的 stdout 都出现 `Subject: capacity blocked; durable input and recovery remain available`。
   - stderr 出现一次 `encounter LAN listener installed (listen-only) port=<测试端口> group=239.255.77.77`。
   - 测试按顺序向组播组发送 1 张篡改名片、1 条乱码、同一对方的 3 张新鲜名片（nonce 各不相同）。
   - 结果：
     - 入口账本恰好 1 行，`source=encounter`，已投递、未确认；该行原始数据报与第一张新鲜名片逐字节相同。
     - `inbox_events` 中 `encounter` 原件 1 条。
     - 没有创建 `encounter/` 密钥目录。
     - Store 的渠道事实依次为 `health:listening` 与 `capabilities:declared`。`health` 的端口就是测试端口，`capabilities` 的第一条说明含 `239.255.77.77:<测试端口>`。
   - 消息 id 形如 `ed25519:<64 hex>/<名片 sha256>/<观察秒>`。运行 1 的观察秒 `1796189610` 就是 IM 里的 `2026-12-02T05:33:30Z`。
2. **阶段 B：同一安装，接本地 OpenAI 兼容桩端点。** 播报端保持静默。
   - 第一个 `/v1/chat/completions` 请求（第 0 个，S0）里，最新用户消息含插件的单行文本。运行 1 的原文：

     ```text
     [event a042c338-c0eb-54c0-8516-77fe7568626c] [相遇 · lan.multicast · 2026-12-02T05:33:30Z] 收到一张签名名片，签名已用名片中的公钥验证。公开身份：ed25519:b82c515c96bdc5246cff59ca80438cedcbf5ee57688cf4725facb57e45a23850（身份以此公钥为准）。展示名："Mika"（对方自报的标签，不代表身份或权限）。自报能力：[]（未经核实）。自报接收端点：无。本通道目前只接收名片，没有可回复的路线。
     ```

   - `GET /api/conversations` 恰好 1 条 `encounter` 消息：
     - `direction=inbound`，`thread_shape=one_to_one`；
     - `thread_key=encounter:<agent>|encounter|ed25519:<hex>`，`thread_label=相遇 · ed25519:<8 hex>…<4 hex>`；
     - `sender_id` 为对方公钥，`sender_name=Mika`，`sender_admin=false`；
     - `text=相遇名片 · 展示名 "Mika" · 自报能力 [] · 自报接收端点 无`；
     - `message_id` 等于账本行的 event id。
   - 桩端点对暂存的事件回复显式的 `[dispose] … acknowledged`。之后账本行的 `disposition_ref` 才出现：运行 1 是 `d4caaf1e-…/25`，运行 2 是 `9abe2c37-…/25`。`inbox_events` 原件仍是 1 条。
   - 阶段 B 共有 2 个模型请求。随后用 `shenko runtime pause` 在持久边界暂停主体（两次都停在 seq 41），再发 SIGINT，进程干净退出。
3. **阶段 C：重开。** 播报端保持静默。
   - 主体仍处于暂停：2 秒内模型请求 0 次。
   - 会话与阶段 B 完全相同；账本仍是同一行，已确认；`inbox_events` 原件仍是 1 条；仍没有密钥目录。
   - `runtime resume` 后，主体走了 1 轮，这一轮的最新用户消息不含该事件。再次暂停，然后干净退出。

桩端点只证明线路与持久路径，不证明模型行为。`[dispose]` 一行是桩写好的：现行合同里，没有显式处置的输入保持 `deferred`，账本行也保持未确认。

### 其他检查（同一提交）

| 命令 | 结果 |
| --- | --- |
| `cargo build -p shenko` | 通过（2 分 56 秒）。`shenko` 库 5 条告警，都在 `node_sync.rs` 与 `context_policy.rs`，不在本增量触及的文件里。 |
| `cargo test -p shenko-subject --test channel_boundary` | 8 通过。`contract_text_comes_from_the_registry` 断言：注册 `EncounterChannel` 后，`canonical_system_prompt` 与 qq-only 以及空注册表两种情况都逐字节相同。 |
| `cargo test -p shenko-subject --test local_model_behavior` | 打印 `SKIP local_model_behavior: set SHENKO_LOCAL_MODEL_URL and SHENKO_LOCAL_MODEL …`。测试框架记为 1 通过，但没有任何场景在模型上运行，包括 `encounter_card_without_reply_route`。 |
| `cargo test -p shenko-encounter` | 10 通过，文档测试 0 条：第一步原有 7 条（其中 card 与 lan 两条已迁移到新接口），第一阶段新增 3 条（channel、presence、listener）。 |
| `cargo test -p shenko --test start_boundary` | 运行一次，2 通过（21.33 s）。该 harness 设置了 `SHENKO_ENCOUNTER_LAN=off`。 |
| `cargo clippy -p shenko -p shenko-encounter --lib --bins --no-deps -- --force-warn clippy::all` | 通过。`shenko-encounter` 0 条。`shenko` 12 条，没有一条落在本增量新增的行上。触及的文件里只有 `runtime_adapters.rs:118` 的 `type_complexity`，那是合并基里已有的健康循环（原第 137 行），提取函数后行号前移。 |
| `cargo clippy -p shenko -p shenko-encounter --lib --no-deps -- -W clippy::unwrap_used -W clippy::expect_used` | 通过。`shenko-encounter` 0 条；`shenko` 16 条，新增的行上 0 条。 |
| `cargo clippy -p shenko --test encounter_journey --test start_boundary --no-deps -- --force-warn clippy::all`；`-p shenko-encounter --tests`；`-p shenko-subject --test channel_boundary --test local_model_behavior` | 新增的行上 0 条。`channel_boundary.rs` 第 12 行的 `unused_imports` 与第 490 行的 `dead_code` 在合并基里已有。 |
| 在本增量相对合并基的差异里查找新增的 `#[allow(`、`#[expect(`、`#[ignore` | 没有。按 CI 棘轮的源码策略逐文件比较（合并基与 `origin/main` 都比过）：抑制与忽略共 288 处，没有新增，lint 配置相同。 |
| `python3 scripts/check_kernel_boundary.py --baseline-ref origin/main` | `new_violations: []`。基线违例为 19 条 plugin_reaches_core、7 条 core_depends_on_plugin、0 条 interface_depends_outward，均未变化。 |
| `python3 scripts/check_docs.py --verify-migration` 与 `python3 scripts/check_docs.py` | 都是 `errors: []`。改写本记录之前运行一次，改写之后再运行一次。 |

## 早先被中断的 WIP 运行（历史记录，不是本次证据）

以下内容来自本次验证之前、被中断的两次实现运行。它们没有经过最终验证与复核，源码也不是 `4229f5cb`：之后旅程测试还改过一次（`8346dc57`），分支还合并了 main。这里照原样保留，没有删去失败的尝试。

- [journey-run-1-result.json](journey-run-1-result.json)（`source_revision` 记作 `887dd98b`）与 [journey-run-2-result.json](journey-run-2-result.json)（记作 `cf09b327`）是那时两次通过的旅程结果，端口 48740 与 48282。计数与本次相同。
- **桩只回一行普通想法。** 阶段 A 通过；阶段 B 的 S0 与 IM 会话检查都通过。之后等待账本确认 120 秒超时。
  - Store 里该事件的处置是 `deferred`，理由为“本轮未明确处置；系统保留待复查，未推定主体决定忽略”。
  - 该事件在之后每一步都重新暂存，约 2 分钟内共 25 个模型请求，账本行一直未确认。
  - 这是现行合同的行为：未显式处置的输入保持 `deferred`。所以桩改为对每个暂存事件回复显式 `[dispose]`。真实模型是否会这样处置，这份证据不证明。
- **桩回复 `[dispose]`，但在任意时刻发 SIGINT。** 连续通过 3 次。第 4 次在阶段 C 的 SIGINT 恰好落在一步的 S1 提交期间，进程以状态 1 退出：`runtime authority requires reconstruction: chosen action … has no local applied marker`（`runtime_authority_fenced`）。这是既有的停机语义，与相遇渠道无关。
- **改为挂起空闲轮次的请求再停止。** 阶段 B 干净退出，但重开后主体按 Unknown 规则停在“subject step 3 holds unreconciled dispatch debt”。所以最终改用 `shenko runtime pause`：在持久边界暂停后再停止，并跨重开保持暂停。本次验证运行的就是这一版。
- 那时还用本地脚本桩跑过一次 `local_model_behavior` 的管线检查：`encounter_card_without_reply_route` 送出的是插件的相遇单行文本，没有退回通用的 `[source] {...}`。这只检查管线，不是模型测量。本次没有重跑。

## 未覆盖，不能据此声称

- 真实模型对相遇输入的反应：`encounter_card_without_reply_route` 未在任何模型上运行，状态为 `waiting_observation`。
- 真实模型会不会显式处置相遇输入。不处置时，该输入会以 `deferred` 在之后每一步重新暂存，见上面早先的第一次尝试。这一点需要用真实模型测量；必要时为该场景补一条处置检查。
- 两个产品 Shenko 相遇：本主体不广播名片，也不持有密钥。
- 多主机局域网、Wi‑Fi、过滤组播的交换机、IPv6 与蓝牙。
- 相遇原件复制到同主体的其他节点：走的是既有复制类别，本次没有运行。
- 超出单元测试预算的持续泛洪，以及长时间运行。
- 重启后相遇期从账本恢复：相遇期状态目前只在内存里。
- `component_process`、`ssh_wasi_client` 与 `cognition_self_learning` 三个 harness 只加了 `SHENKO_ENCOUNTER_LAN=off`，本次没有重跑。
- 本次没有运行 `cargo test --workspace`、完整的 `scripts/ci/clippy_ratchet.py`（它要两份工作区构建，本机磁盘只剩约 5.6 GB）和 `cargo fmt --check`。CI 不跑 rustfmt。
