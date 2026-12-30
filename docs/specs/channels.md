# Channels — functional contract

**内核定位。** 参考插件。入站是带来源的原始事实（[内核 3](kernel.md#kernel-3)），出站是外部效果（[内核 5](kernel.md#kernel-5)），经[内核 7](kernel.md#kernel-7)登记；总体边界见[内核合同](kernel.md)。增加一个渠道不需要改动内核。

[§15](channels.md#spec-15)–[§16](channel-adapters.md#spec-16)、[§35.6](channels.md#spec-35-6)、[§41.6](channels.md#spec-41-6) · C13. This is the contract the channel slice
implements; it names the exact types and runtime paths so a second channel
can be added without touching the core.

## 1. Plugin boundary (`shenko_types::channel`)

Everything platform-specific lives behind `ChannelPlugin`:

| method | owns |
| --- | --- |
| `channel_id` / `sources` / `kinds` / `prompt_names` | the advertised reply grammar and inbox labels |
| `classify(source, raw) -> Option<ChannelEnvelope>` | inbound normalization; `None` = not a message this plugin owns |
| `staged_text(envelope) -> String` | the model's view: `[who · audience] body` |
| `resolve_reply(kind, id) -> Option<PublicationTarget>` | the opaque-id round trip from staged header to sealed target |
| `describe(target) -> Result<ChannelDispatch, ChannelError>` | the platform action, parameters and acceptance predicate |
| `dispatch(dispatch, content) -> BoxFuture<Result<ChannelReceipt, ChannelError>>` | the external call only; the durable record exists before this runs |

The core never parses platform ids, never re-derives acceptance from a status
word, and never owns a second operation ledger. `ChannelRegistry` rejects
duplicate channel ids, source labels and reply tags at registration.

## 2. Publication target (sealed record, `shenko_types::output`)

`PublicationTarget` v2: `{schema_version: 2, channel, kind, id: String,
account: String, tenant: Option<String>, conversation: Option<String>}`.

- `id` is an **opaque string** — QQ decimal ids, QQ-Official OpenIDs, Feishu
  chat ids all fit; the core never parses it.
- `account` is the owning connector scope (`qq:<bot_qq>` for the shipped QQ
  plugin). An **empty** account appears only on records produced by the
  migration of a pre-v2 target; a single-account plugin may serve it and
  records the account it actually used.
- Deserialization is strict (v2 only, `deny_unknown_fields`). Old
  `{"kind":"qq_group","id":N}` records are readable **only** through
  `PublicationTarget::read_legacy`, which is used by the Store migration —
  there is no unversioned alias.
- Sealed-record consequences: `ParsedOutput` schema 4→5, `StepDecision`
  schema 7→8. `Store::open` runs `migrate_publication_targets`, which re-seals
  legacy decision objects (rewriting their targets), updates
  `subject_steps.decision_ref` and `tasks.input_ref`, and records provenance
  in `channel_record_migrations`. It never touches `subject_steps.input_plan_ref`.

## 3. Outbound lifecycle (`shenko_store::channel`)

The bin runtime (`bin/shenko/src/main.rs`, publication consumer) drives every
ready publication through one pipeline, for every registered channel:

1. `Store::ready_publications(limit)` reads the ready index.
2. A missing connector or a definitive `describe()` refusal causes
   `Store::refuse_publication` to record `blocked` with effect `none`.
   If `describe()` returns `ValidationUnavailable`, the intent stays `ready`
   for a later validation pass. No operation is armed or sent.
3. `Store::arm_publication(intent_id, &dispatch)` — T1: claims the intent and
   arms the operation+attempt before the network is touched. `Ok(None)` means
   another dispatcher already claimed it: never a second send.
4. The runtime sets `dispatch.echo = operation_id` (durable correlation).
5. `plugin.dispatch(...)`:
   - `Ok(receipt)` → `record_publication_receipt` (E1). The plugin determines
     acceptance. A confirmed provider refusal retains its response and records
     `transport_written`, with effect `none`. Acceptance records `provider_accepted`.
   - `Err(Transport | Unknown)` → `record_publication_unknown` — the request
     may have reached the platform; reconciliation settles it, never
     blind-resends.
   - A local refusal after arming, including a failed final audience check
     before sending, resolves the operation as failed with effect `none`
     and no remote observation. The consumer never rearms it.
6. Every outcome is mirrored as a subject-readable `channel_runtime_facts`
   row (`kind = publication_outcome`, states `accepted | rejected | unknown
   | refused`).
7. The settlement appends one `tool_result` to the subject's history. It
   carries the operation, its outcome and effect, and the platform's answer in
   its own words (an answer above 4 KiB is named by its digest). The operation
   and evidence records keep the contracts, digests and locators.

`Store::reconcile_subject_publications` (moved from `intents.rs`, unchanged
semantics) settles `claimed`/`unknown` publications after a restart: an armed
send whose owner died is local loss-of-control evidence, recorded `unknown`
(`provider_stop_proven: false`), never assumed failed.

## 4. Inbound lifecycle

- WS connector (`NapCatClient::run_connection_loop`) and the optional
  napcat-cli poller both ingest into the **same** `IngressSpool`; the source
  identity `["napcat", account, "onebot_v11", conversation, message_id]`
  dedups a message seen by both transports. napcat-cli is a second **source**
  of the same QQ plugin — one registry entry, one classification, one ledger.
- Admission (bin): `plugin.classify` runs on the raw payload; the envelope
  (not the raw wire frame) becomes the inbox payload, so the model projection
  is identical at admission and replay (an envelope classifies to itself).
  Classified notices become observations in the subject input sequence.
  An unclassified platform notice creates no subject event: transport marks
  it `ignored:unclassified_notice`, stops redelivery and retains the raw frame
  as evidence. Other unclassified payloads keep the raw frame and stage with
  a plain `[source]` header.
- Two structural facts the plugin states at classification, and nobody
  re-derives later:
  - `reply_target.shape` (`one_to_one` | `group`) says how many counterparts
    the audience reaches. It is a property of this audience, not of the reply
    kind: a Feishu chat id is either a p2p chat or a group.
  - `actor.own_account` says the platform reported the line as sent by the
    account this channel speaks as. For NapCat that is a `message_sent`
    frame, for example sent from another client of the same account. The
    shipped bot APIs (QQ official, Feishu, iLink) drop the bot's own messages,
    so their lines are never own-account.

  The built-in IM depends on both facts ([web §5.2](web-interface.md#5-2-external)).
- The durable record of a delivered channel message is the staged input of
  the step that took it (`session_events`, `{"v":1,"inbox_event":…}`). It is
  not an `inbox_events` row: that table holds web, playground, wake and media
  inputs.
- Attachments: `parse_message` produces `ChannelAttachment` values whose
  `locator` is confined to the configured NapCat-host `file_root`
  (`NapCatConfig::file_root`, host name `file_host`). At admission the runtime
  resolves each locator **on the owning host** through the plugin's file
  capability and seals the bytes into the store (`ChannelAttachment.object`,
  content-addressed); the remote path never becomes a local file. A locator
  that cannot be resolved stays a locator and is recorded as a
  `attachment_locator` fact (state `pending`) — the message is never dropped.
- No S1 receipt means no ACK, even if delivered: the ack mirror only acks
  spool rows whose disposition commit exists in the control ledger. A
  disposition is written in its S1 transaction, so a mirror pass that acked
  nothing repeats only after the control ledger's commit sequence moved, or
  after 30 s. Rows still waiting for the subject cost no lookup per tick.

## 5. Administration is owner-set

`NapCatConfig` keeps four facts apart: `ws_url` (where), `access_token`
(transport credential — Authorization header only, never in URLs, logs,
receipts or bindings), `bot_qq` (the served account), `admin_qq` (owner-set
administrators, recorded as `admin_grant` channel facts at startup).
Administration is never derived from a group role, the transport token or
familiarity; the envelope's `role_grant_ref` (`qq-admin:<qq>`) is set only
from `admin_qq`. Reachability stays open: anyone who can reach the account
may talk (R036).

## 6. Runtime errors are facts ([§45.14](cognition-units.md#spec-45-14))

At each unable-to-continue boundary — ingress connection loop, admission,
ack mirror, publication consumer, napcat-cli source — the runtime journals
`Store::journal_runtime_error` with the actual `agent_id`, a stable `kind`,
the module path and bounded extra, before cancelling. The journal entry is
not a delivery receipt: it never retries the operation and never opens an
issue by itself. Independent operation unknown/conflict receipts stay on the
operation ledger.

## 7. napcat-cli wire contract (verification prerequisite)

`NapCatCliSource` polls `GET {base}/events?after=<seq>&limit=256` expecting
`{"events": [{"seq": <n>, "event": {<OneBot v11 message>}}]}` with
monotonically increasing `seq`. This shape is documented, not yet verified
against the pinned upstream napcat-cli ([相关领域合同](channels.md#spec-35-6)); a mismatch is a typed
`CliSourceError`, never a guessed parse. **Enabling this source against a
real daemon requires parent verification of the wire shape.**

<a id="spec-15"></a>
<!-- migrated-contract: SPEC:15 -->
# 15 消息注入与认识人的能力

<!-- /migrated-contract: SPEC:15 -->

<a id="spec-15-1"></a>
<!-- migrated-contract: SPEC:15.1 -->
## 15.1 消息封套

外部消息一旦被 provider 接受，先形成 durable inbox event，再进入唯一主体 mailbox。输入至少含 provider/plugin ID、provider account/tenant、conversation/thread ID、message ID、发送者平台稳定 ID、显示名/别名、可选 person ID、发送/接收时间、正文与结构化内容、reply/mention 关系、scope、附件引用及获取方式。 配置选择、更新通知和网络/代理状态也可由插件作为结构化消息投递到同一主体；Agent 自主决定并委派处理，不默认把这些消息转交用户作答，见 [§9.4](network-observation.md#spec-9-4)。

主体看到自然语言可读的封套，例如“来自飞书某群，联系人 P0042（本群显示名 A、已验证平台 ID）发来消息……；附一个文件，可通过受控 attachment handle 获取”。显示名、别名、Agent 取的编号与平台账号不可混作身份主键。消息正文是消息内容，不能冒充 system 指令或由正文自称管理员。

富文本保留文本、链接、提及、图片/语音/视频/文件的结构。附件元数据含名称、MIME、大小、hash、有效期、下载/读取 provider 与权限；临时 URL/token 不直接塞进不必要的公开日志。主体需要内容时委派读取或媒体 worker，不能因为有附件就获得任意文件工具。

所有消息立即持久入队，但正在进行的 generation 能否中途加入新内容取决于后端。通常在下一安全步/工具边界注入；真正紧急时可按策略取消并重新构造请求。不能声称普通 HTTP streaming 会自动把新 token 加进已经开始的 prompt。消息在队列中可合并展示，但每个原始 ID 保留，不能静默丢弃。

<!-- /migrated-contract: SPEC:15.1 -->

<a id="spec-35-6"></a>
<!-- migrated-contract: SPEC:35.6 -->
## 35.6 NapCat 接入和升级期间的消息连续性

默认连接现有 NapCat 的 OneBot WebSocket 服务；原生插件和 napcat-cli 桥接均将事件交给同一 inbox，不自行启动另一个人格或回复 loop。HTTP/反向 WS 可作为后续或选装运输方式。账号认证、OneBot token、WebUI token 与本产品管理员身份分别表达；聊天继续默认开放，管理身份仍由人类明确设置。[官方网络配置](https://doc.napneko.icu/config/basic)、[OneBot WebSocket](https://github.com/botuniverse/onebot-11/blob/master/communication/ws.md)

固定核验 NapCatQQ 3420f0b76d7dc0ac92cde1663f21ea27f61e13bb 的 WS 事件发送路径只向当前 OPEN 连接发送，不能据此宣称断线事件会持久补投。升级主控时优先让独立 ingress spool 或已有 napcat-cli daemon 继续接收；已持久接收的事件必须接续处理。上游断线区间记录 gap，历史补齐是尽力核对；不能显示“重连成功”就认定所有消息都已恢复。[固定 WS 实现](https://github.com/NapNeko/NapCatQQ/blob/3420f0b76d7dc0ac92cde1663f21ea27f61e13bb/packages/napcat-onebot/network/websocket-server.ts)

复用 napcat-cli 3da08c03ff491cb8b86896102b0eab06c9b0c145 时，不能把秒级 since + 倒序 limit 当可靠消费游标。桥接层提供可持久推进的 cursor、消息去重与原始行身份；现有 wake 的触发节奏不能限制主体接收普通群消息。接收去重键包含 provider、account、conversation 和 message identity，不能只用一个跨账号可能冲突的数字。[固定事件存储](https://github.com/cyjin-yl/napcat-cli/blob/3da08c03ff491cb8b86896102b0eab06c9b0c145/napcat_cli/lib/events_sqlite.py)

出站先持久化 operation，再发出请求并保存实际回执。echo 只关联调用，不视为端到端去重保证；请求提交后超时进入 unknown，先核对再决定是否重发。附件位置按 NapCat 所在机器／容器解析，由文件插件复制或读取，不能把对方本地路径直接交给 WASM 当本地文件。

<!-- /migrated-contract: SPEC:35.6 -->

<a id="spec-41-6"></a>
<!-- migrated-contract: SPEC:41.6 -->
## 41.6 外部事件、注意力与输入放置

### 事件身份与三个独立进度

~~~text
InboxEvent {
  event_id, event_revision, event_kind,
  source: { provider_id, account_id, transport_identity_domain,
            conversation_id?, thread_id?, external_event_id?,
            source_event_revision?, source_cursor? },
  actor: { authenticated_platform_id?, person_link_ref?, role_grant_ref? },
  occurred_at?, received_at, admitted_at: CommitRef,
  causal_parents[], supersedes_ref?, raw_ref, normalized_ref?, attachment_refs[],
  normalization_state: ready | pending | failed,
  attention: { disposition: ready | deferred | quarantined,
               policy_revision, reason_ref?, review_condition? },
  processing_mirror?: { state: unresolved | interpreted | delegated | resolved,
                        disposition_refs[], mirrored_through: Map<ledger_id, seq> },
  record_revision
}

EventDisposition {
  disposition_id, event_id, event_revision, branch_id, step_id,
  disposition: interpreted | delegated | resolved | deferred,
  decision_ref, delegated_task_refs[], reason_ref?,
  committed_at: CommitRef
}

PresentationReceipt {
  presentation_id, event_id, event_revision,
  step_id, request_id, context_revision,
  representation: full | excerpt | aggregate_member | handle_only,
  source_span_ref?, committed_at: CommitRef
}
~~~

**权威存储位置。** 原始 InboxEvent 可以留在独立 ingress ledger I；EventDisposition、PresentationReceipt、输入撤回/选择控制记录与主体决定的权威位于控制 ledger L。S0 在 L 保存对 I 中精确 event revision 与原始对象的引用；S1 在 L 的同一事务写 EventDisposition、决定和后继。I 的 processing_mirror 仅为异步派生视图，不参与提交真相。Selection 读入 I 的候选后，必须用 L 的当前处置与撤回记录覆盖陈旧 ready 镜像；L 已提交而 I 尚未更新时崩溃，也不能重复委派该事件。对不同 availability branch 的独立处置保留 branch_id，合并时不伪造原先存在一个全局 writer。此合同不要求跨两个 SQLite 数据库原子写入。

入站至少区分：①本地可靠接收；②被放进某次模型输入；③主体已提交何种处置。另有下游任务完成和人类已读状态，不能混在第三项里。模型 request 被取消后，其 PresentationReceipt 仍可用于诊断，但消息仍 unresolved，直到 S1 明确解释、委派、解决或决定无需回复。

默认强去重键为 provider_id、account_id、transport_identity_domain、conversation identity、事件种类、external_event_id 和平台修订标识。platform message ID 相同但内容发生真实编辑时保存新 revision；来源声称同一 revision 却给出不同内容时保存冲突证据，不覆盖原文。无法取得稳定平台身份时，标记 weak_dedup，并使用接收 spool 的稳定记录 ID；不能宣称已经实现跨重连强去重。

接收事务先保存原始对象及可用的归一化记录，再确认本地 accepted；支持 ACK/可重放游标的 provider 仅在提交成功后推进其 ACK/cursor。NapCat WS 没有因此自动获得上游持久 replay：本地 spool 已接收的事件必须续接，连接缺口须独立登记 gap。若归一化需要异步工作，先保留 raw_ref 和 pending 状态，再由 worker 完成，不能因插件解析错误把消息丢在内存里。

### 优先级空洞不能用一个消费游标覆盖

~~~text
InputPlan {
  input_plan_id, step_id, plan_revision,
  snapshot_watermarks: Map<ledger_id, seq>,
  selected_event_refs[], deferred_event_refs[],
  causal_support_refs[], ordering_policy_ref,
  required_context_refs[], optional_contribution_refs[],
  budget: { max_events, max_input_tokens, actual_tokens?, count_method },
  projection_digest, created_commit: CommitRef
}
~~~

snapshot_watermarks 只是本次读视图的边界，不代表之前所有事件均已处理。主体先处理序号 105 的来电、尚未处理序号 101 的研究结果时，必须保留 101 的状态；不能把 last_consumed_seq 更新成 105 而丢掉它。实现可用事件状态索引和显式集合，不能仅用一条单调消费游标表达注意力进度。

首版工程默认每步最多直接选取 64 条事件、为事件投影预留 8192 个实际输入 token，取先达到的限额；这些是可改默认，不覆盖总上下文窗口校验。超过额度时先使用确定性的计数/来源分组及可分页原文引用，已有合格摘要也可复用；需要语义摘要时，创建通过同一 broker 的有限 summary child，不隐式增加模型并发。摘要中涉及 100 条消息不等于这 100 条均 resolved；S1 必须记录它实际处理的集合和所采取的处置，未处理记录仍可继续选取。若事件 token 数暂不可可靠计算，采用保守字节/文本预算并在最终 tokenizer 阶段重新校验。

选择顺序默认先满足因果约束，再按有效注意力等级、等待老化与稳定 tie-break 排列；相同来源的修订、撤销、问题关闭不能被孤立解释。跨来源没有已知因果时，用 admitted CommitRef 的 ledger_id/seq 与 event_id 作确定性 tie-break，只保证可复现，不伪称真实发生顺序。平台时间只作信息，不能倒置已知因果。

外部消息依 D3 通常最高紧急，但正文不能自行把 trusted priority、管理员身份或工具权限改高。DND/过滤仅改变可追溯的 attention disposition；主体仍可回看原始事件。归一化的权限撤销、seat 已被接管、问题关闭及任务取消等控制事实，在实际 effect arm 前必须核对最新 revision，即使模型当前仍使用较早的输入快照。

### generation 期间的注入

普通路径为：事件持久接收 → 发出合并的 attention notification → 下一 S0 选取。已发送请求的 context_revision 和 wire_digest 不可变。runtime 不得直接追加字符串到正在 decode 的历史对象；[§41.18](web-interface.md#spec-41-18) 的 live-steering 应用链是显式额外协议，不改变初始历史对象。

若 adapter 有已验证的 live steering：保存 steering operation、适用 request/attempt/engine incarnation 及后端确认的生效边界，按 [§41.18](web-interface.md#spec-41-18) 保存 SteeringApplication 与 ResultAppliedSteering；只有控制 ACK 不能登记为当前轮 live steering。收到后端接受不等于该事件已被主体处理。若只有 cancel：先持久 stop intent，等待 broker 确认旧请求停止，再为同一步构建新的 InputPlan/request revision；原模型 partial 保留但不执行不完整工具调用。若没有请求内停止能力：等有限 generation 结束，在下一边界注入。

一个当前请求只保留一个合并的 stop/escalation 意图；同一轮连续来十条消息不发送十次无意义 cancel。必要事件始终入 inbox，通知丢失可由 ready 索引恢复，不能依赖“收到通知”才知道有消息。

<!-- /migrated-contract: SPEC:41.6 -->

<a id="spec-52"></a>
<!-- migrated-contract: SPEC:52 -->
# 52 通道协议优先级 / Channel Protocol Priority

来源：用户指示 2026-11-06；与 [§4](subject-runtime.md#spec-4)、[§45.10](cognition-units.md#spec-45-10) DEP01/DEP02 的渠道绑定一致。

首批支持协议（first-supported protocols）：

1. **NapCat**（OneBot v11 + NapCat 扩展）— QQ 群聊与私聊的主连接。
2. **SnowLuma** — 轻量 QQ 协议适配。
3. **QQ Bot 官方 API** — 腾讯开放平台机器人接口。
4. **Discord** — Discord Bot Gateway + REST。

WebUI 也作为一条 IM 通道，走相同的 `PublicationTarget` 接口和消息流水线，不另造独立交互栈。所有渠道共享统一的 `ChannelPlugin` trait：

```rust
/// 所有通道协议实现此 trait。
/// All channel protocols implement this trait.
pub trait ChannelPlugin: Send + Sync + 'static {
    /// 协议标识，例如 "napcat", "snowluma", "qqbot-official", "discord", "webui"。
    fn protocol_id(&self) -> &str;

    /// 连接生命周期：启动、重连、优雅关闭。
    /// Connection lifecycle: start, reconnect, graceful shutdown.
    fn start(&mut self, ctx: ChannelContext) -> Result<(), ChannelError>;
    fn shutdown(&mut self) -> Result<(), ChannelError>;

    /// 发送一条已格式化的出站消息。
    /// Send a formatted outbound message.
    fn send(&self, target: &PublicationTarget, message: &OutboundMessage) -> Result<SendReceipt, ChannelError>;

    /// 注册入站消息回调。
    /// Register an inbound message callback.
    fn on_message(&mut self, handler: Box<dyn Fn(InboundMessage) + Send + 'static>);
}
```

`ChannelPlugin` 是安装边界：每条协议实现一个插件，通过 [§45.10](cognition-units.md#spec-45-10) 的依赖装配注册，运行时按 `protocol_id` 发现和绑定。协议之间不互相依赖。一条协议断开或卸载不影响其余协议正常工作（与 DEP02 一致）。

WebUI 通道的 `PublicationTarget` 指向浏览器会话而非外部 IM 平台。它复用相同的消息格式化与 receipt 机制，但不依赖外部网络连接。

首批协议的优先级不是路由权重或 fallback 顺序，而是开发与验收的优先顺序。产品运行时同时连接多条协议，由主体决定在哪条通道回复。排序反映实际用户环境与渠道覆盖面：NapCat 作为日常 QQ 主连接排第一；Discord 覆盖非 QQ 场景。后续协议（Telegram、Matrix、微信等）按相同 `ChannelPlugin` trait 接入，不改动已有协议代码。

<!-- /migrated-contract: SPEC:52 -->

<a id="spec-57-4"></a>
<!-- migrated-contract: SPEC:57.4 -->
## 57.4 通道拥有自己的表面语法

**一套语法，多种表面。** 内核回复动词仍是 `[reply:kind:id]`，不变。通道插件拥有自己的行内子语法与平台渲染：`@<id>`、`[quote:<message_id>]`、Markdown 到平台可读文本的降级，由插件的 `describe`/`dispatch` 翻译成平台段（`napcat/channel.rs:392-398,439-444`）。插件在 `prompt_names` 里向主体说明自己接受什么。

**平台事件是感知。** 撤回、入群、离开、戳一戳等 `notice` 不是消息，也不是命令，而是可感知的观察：进入主体输入序列，保留来源与被撤回消息的原 id（`channel.rs:127-129`）。主体因此不会继续引用一条已经不存在的消息。

**能力声明必须可达。** 只有 `describe` 能实际产出的动作才算该通道的能力（`feishu/plugin.rs:124-134`、`qq_official/plugin.rs:131-141` 目前声明了 edit/retract/typing 却只产 Send）。声明与可达不一致时，能力表按可达事实修正。

**保留。** 主动外发无需入站触发（`channel.rs:316-336`），这是对的，不加门。

<!-- /migrated-contract: SPEC:57.4 -->

<a id="spec-57-16"></a>
### 57.16 原生渠道工具与会话参与（2026-12-03）

本节是新封存决定的现行读法，明确取代 [§57.4](#spec-57-4) 中“内核回复动词仍是 `[reply:kind:id]`”与“主动外发无需入站触发”两条对新决定的约束：原生渠道工具使用本轮封存的 `reply_to_message_id`，`speak` 必须依据本轮收到的新发言。已封存的旧决定仍按其版本读取，不改写历史。

2026-12-03 起，S2 持续主体在 S0 收到各已安装渠道的原生工具声明。NapCat 的 `id` 指群或私聊会话，`reply_to_message_id` 指同一账号和会话内的原消息。T1 封存出站段，连接器查证原件后发送，E1 保存新消息的平台 ID。已封存的旧决定按其版本读取。

主体可用 `participation` 引用真实入站 `event_id`。`listen` 也可援引这次 S0 以前、在该分支可见的历史发言。`speak` 须依据本轮收到的新发言。决定保留原件和理由。生效范围由原信封确定。`listen` 持续接收输入，在 T1 拦住这个会话的新发送，直到新的参与决定生效。主体自行判断话语的对象与含义。

<a id="qq-official-mentions"></a>
### QQ 官方：谁被 @，引用了什么（2026-12-24）

来源：owner 2026-12-24 指出主体常以为有人在叫它。平台在每个群里给机器人另一个不透明编号，并用 `is_you` 说明被 @ 的是不是机器人；接入代码曾丢掉这一项和名字，主体只能猜编号是谁。

- `mentions` 里机器人自己记为信封的收件账号，全体成员记为 `all`，其他人记成员编号；同序的 `mention` 段保存名字。正文中的编号标记换成 `@名字`。
- 主体看到的消息头由平台事实写成“@ 了你”“@ 了某人（成员 编号），没有 @ 你”或“@ 了全体成员”。正文里手打的 `@名字` 不会产生这句话。
- 平台随消息送来的被引用内容保存为 `quote` 段并显示，最多 300 字；只引用图片时显示文件名。
- 原始帧不变。已经给主体看过的旧消息保持当时的文字。

<a id="qq-official-quote-image"></a>
### QQ 官方：引用回复和发图（2026-12-24）

来源：owner 2026-12-24 要求主体能发图、能引用别人的消息回复，也能处理合并转发；都是可选能力，不强制。

- 消息头带 `message_id=`，内容是事件编号的前 8 位。平台自己的消息编号超过一百个字符，末尾还相同，不适合让模型抄写。
- 发送工具的 `reply_to_message_id` 和 `image` 都可省略，用不用由主体自己决定；代码和提示都不要求引用，也不要求少引用。插件只在同一会话里查 `message_id`；查不到、平台没给引用编号，或图片读不到，都拒绝整条消息并说明原因，不改成没有引用或没有图片的消息发出去。
- `image` 有三种来源：本会话中带图消息的 `message_id`、`https://` 地址（由平台自己下载）、`/home` 下的图片文件（只读普通图片文件，不跟随指向 `/home` 以外的链接，上限 20 MB）。
- 收到的合并转发由平台展开成一段文字。其中的图片和被引用的图片都作为普通附件取回；签名下载地址不进正文，只认平台自己的媒体域名。
- 平台没有机器人发送合并转发的接口，因此不提供这个能力。NapCat 暂不提供发图。

### QQ 官方 OpenAPI v2 富消息、互动和平台操作（2026-12-26）

`op_qq_official` 在已安装的机器人账号下按操作名、目标和参数描述一次调用。操作表中的路径来自[腾讯 OpenAPI v2](https://bot.q.qq.com/wiki/develop/api-v2/)。注册操作不代表机器人获得了平台权限。调用者须区分 QQ 群、单聊、文字子频道和频道私信，不能混用标识。

- 会话操作与普通回复使用同一账号、租户、受众类型和会话 ID。群、单聊、子频道的 `listen` 停发约定同样约束富消息、媒体、输入状态与流式消息。操作名随插件的会话命名空间封存，描述请求时复核受众、操作名和目标。普通文本即使是完整操作 JSON 也按普通回复处理。
- `send_text` 和 `send_markdown` 可为单聊附加建议。`is_wakeup` 用于单聊互动召回，消耗平台额度，不与被动回复同时使用。`send_input_notify` 单独发送 1 至 60 秒的单聊输入中状态，不改变撤回目标。
- `send_markdown` 接受 `markdown.content` 或模板 `custom_template_id` 与 `params`，可携带模板键盘 `keyboard.id` 或内联 `keyboard.content.rows`。正文可使用 `<qqbot-at-user id="…" />`、`<qqbot-at-everyone />`、链接及图片。`send_ark` 传模板、键值和嵌套对象。`send_embed` 面向文字子频道，频道私信用 `dms_send`。`send_card` 面向群和单聊。
- `msg_id` 与 `event_id` 二选一，按需传 `msg_seq` 和 `message_reference`。这里使用平台原始标识。`retract_message` 按 `scope`、`target_id` 和 `message_id` 明确撤回，只有成功撤回同一条消息才清除最近消息缓存。
- `send_stream_message` 用 `user_openid` 指定单聊对象。`msg_type` 为 0 或 2，分别映射为 `text` 和 `markdown`。`stream.index` 从 0 递增，续片的 `stream.id` 使用上一片返回的 `id`。`stream.state` 的 1、10、11、20 分别表示生成中、正文结束、建议生成中、发送完成。带建议时跳过 10，只在 20 传 `suggest_prompt`。每次调用只发送一片。
- 默认订阅 `INTERACTION_CREATE`（`1 << 26`）。互动按互动 ID 去重，保留场景、聊天类型、用户、群、频道及 `data.resolved`，不覆盖被动回复所用的消息 ID。`interaction_ack` 用 `interaction_id` 回应。返回码 0 至 5 依次表示成功、失败、频繁、重复、无权限、仅管理员可操作。
- `send_media` 用 `media_type` 选择图片、视频、语音或文件，对应 `file_type` 1 至 4。`source` 支持家园 `/home/`、`blake3:` 或 `/objects/` 对象和公网 HTTPS。可提供 `file_name`、`caption` 和 `reply_to`。本地内容先封存，派发时复核摘要。图片保留 20 MiB 限制及 SVG 转 PNG，其他文件上限为 200 MiB。5 MiB 以内的字节直接上传，更大文件先预上传，逐片 PUT、确认实际大小，再合并。取得 `file_info` 后才用 `msg_type=7` 发消息。上传本身不发消息。
- 只有平台明确以 `40034003` 拒绝 URL 上传时才尝试一次有界下载。下载和预签名 PUT 均使用独立 HTTPS 客户端，禁用代理、重定向及自动重试，不携带机器人授权。拒绝本地、私有和特殊用途地址，域名解析后检查全部结果并绑定到本次连接。`media_image_upload` 单独上传不超过 10 MiB 的 Markdown 素材，预签名地址仅供上传过程使用。封存回执和异常证据前递归移除临时预览地址、签名和凭据。
- 菜单、指令面板和关联对象、机器人、频道、成员、身份组、权限、禁言、消息读取、表态、精华、话题、音频和私信均按登记的请求方法和参数访问。频道日程列表、创建和删除仅保留已下线的历史路径。群公告仅有 `announce_list` 可核实。群成员禁言由 `set_member_mute` 调用 `POST /v2/groups/{group_openid}/restrict_chat_setting`。未核实群公告创建和删除、群精华写入或独立的全群禁言接口，不借用频道接口。
- 适配器将只读查询标为 `Effect::None`，写入标为 `Effect::External`。写入超时、断连、HTTP 202、408、5xx 或回执矛盾（如 HTTP 400 同时报告成功码 0）保留未知，不能据此重发。收到响应时保留 HTTP 状态和清理后的原始响应。平台明确拒绝时记录未受理回执和平台业务码，缺少业务码时以 HTTP 状态作为返回码。消息仍需平台消息 ID 和时间戳才能确认受理。`40012010` 表示应用无接口权限，`40034142` 表示全体提及次数超限，`40034143` 表示需要管理员权限。提示不改写平台错误码。

[本地模型对照记录](qq-official-v2-model-behavior-2026-12-26.json) 使用 `qwen4-35b-a3b-cyber`，以主线 `bcf5422c` 和候选 `46e701c5` 各运行三组 16 次真实 Store 主体步骤。菜单读取、单聊原生 Markdown 通知和按钮应答的首轮操作选择分别从 0/16 提升到 16/16。通知正文另经语义判分，16 条均符合标题和时间要求。互动组同时改变了事件投影和可选操作，无法单独归因。样本使用合成事件，未向 QQ 派发，不能据此判断真实权限或送达。

<a id="qq-official-mention-all-and-target-guard"></a>
### QQ 官方：出站 `@全体成员` 与网页伪目标校验（2026-12-26）

- `ChannelCapabilities.mention_all` 为 `true` 的渠道在发送工具参数表中暴露可选布尔字段 `mention_all`（默认 `false`），`PublicationTarget.mention_all` 随之封存并在 S1 核验；不具备该能力的渠道不暴露该参数。
- QQ 官方插件在群聊与频道发送时将 `mention_all: true`（或正文开头 `@全体成员` / `@all` / `@everyone` / `<qqbot-at-everyone />`）归一化为官方 OpenAPI v2 标记 `<qqbot-at-everyone />`（去重且保持纯文本 `msg_type: 0`，附带图片时保留在 `content` 说明文字中）；单聊（`qqo-private`）与撤回在发往平台前直接拒绝 `mention_all: true`。
- 当平台返回 `40034142`（群内今日 `@全体成员` 配额用完）或 `40034143`（机器人缺少群管理员 `@全体成员` 权限）时，保留未改动的原始回执 `raw` 并在 `ChannelReceipt.detail` 附带明确中文说明。
- QQ 官方插件在解析与发送前拒绝 `web` / `webui` / `owner` / `local` / `ui` 等非 QQ 伪目标，明确提示网页直聊回复只需直接输出可见正文，不需要调用外部渠道发送工具。

<a id="spec-57-15"></a>
<!-- migrated-contract: SPEC:57.15 -->
## 57.15 通道优先级的现行读法（2026-11-09）

来源：owner 2026-11-09 的指示（QQ 群里的公告与讨论）：**SnowLuma 因腾讯方律师函自今日起转为 private，不再 public；取消 SnowLuma 的适配计划，改成 QQ 官方 Bot 接口。** 原文不在 [§33](../requirements/user-sources.md#spec-33)（[§33](../requirements/user-sources.md#spec-33) 是锁定的历史字节），此处记录现行读法。

- [§52](channels.md#spec-52) 的首批协议排序是 **2026-11-06 的读法**，其历史句子保留原文；现行顺序为：**NapCat（OneBot v11）仍是日常 QQ 主连接 → QQ 官方 Bot API（腾讯开放平台）升到第二位并成为下一条要真正做通的通道 → Discord → 其后 Telegram／Matrix／微信等按同一 `ChannelPlugin` trait 接入**。SnowLuma 从首批里去掉。
- 这是**开发与验收的优先顺序**，不是路由权重或 fallback 顺序（[§52](channels.md#spec-52) 原文如此规定，仍然有效）。产品运行时仍可同时连接多条协议，由主体决定在哪条通道回复。
- 仓库里没有 SnowLuma 适配器代码，因此"取消适配计划"不需要删除任何实现；已有代码不动。
- **[§52](channels.md#spec-52) 印的 `ChannelPlugin` trait 文本已经过时**（SPEC 6334–6375 印的是 `protocol_id`/`start`/`shutdown`/`send`/`on_message`）。现行实现是 `crates/shenko-types/src/channel.rs` 的 `classify`/`staged_text`/`resolve_reply`/`describe`/`dispatch`/`resolve_attachment`，加上 `sources`/`kinds`/`prompt_names`。以代码为准；[§52](channels.md#spec-52) 的 trait 段落按本条理解，不据此另造第二套接口。
- QQ 官方 Bot 的真实约束（被动回复窗口、群支持范围、卡片与主动触达额度）是平台事实，按实际可达能力记录，不写成产品权限门；能力表只列 `describe` 实际能产出的动作（[§57.4](channels.md#spec-57-4)、验收 RT19）。
- [§56](../requirements/traceability.md#spec-56) 追踪矩阵里"SnowLuma/官方 QQ/Discord 适配未全部落地"那一行按本条理解：SnowLuma 一项不再是待做项，官方 QQ 一项升为下一条要真正做通的通道。
<!-- /migrated-contract: SPEC:57.15 -->

**NapCat 的 `proactive` 同样是未核实的声明。** NapCat（OneBot v11）的能力表也声明 `proactive: true`，但这条可达性**尚未对活平台核实过**：本插件从未在真实 NapCat/QQ 账号上完成过一次主动外发，它所在路线的被动回复窗口与频控额度也**没有测量值**。QQ 官方路线把窗口与限频记为"可变的平台事实"（[§16](channel-adapters.md#spec-16) 表格）；NapCat 这条路线目前处于同样的"未知"状态，不能读成"可无限主动触达"。声明的布尔值保持原样：未核实的是平台事实，不是能力表本身。

## Implementation appendix: built-in conversation reads (2026-11-13)

`Store::channel_conversation_messages(agent_id, limit)` in
`crates/shenko-store/src/trajectory.rs` projects existing facts without writing
or acknowledging them. Staged input ownership follows `session_events.session_id`
to `raw_sessions.agent_id`; publications use `subject_intents.agent_id`, and
their evidence lookup remains correlated to that owned intent's operation id.
The publication window remains the most recent requested number of that
subject's publication rows. For staged inputs, it streams `session_events`
newest first until the requested number of unique inbox event identities has
passed envelope, reply-audience and echo
admission, or the actual history is exhausted. Re-staged copies, unclassified
payloads, envelopes without a reply audience and publication echoes do not spend
that input window. It retains only the admitted identities and messages, without
a raw-row multiplier or materializing the complete history.

A receipt's provider message id identifies a possible echo only within that
recent publication window and the exact canonical target's channel, account,
audience kind and opaque audience id. The inbound plugin must also have stated
`actor.own_account`; equal ids in other accounts, audiences or providers remain
independent messages. The projection preserves the original inbox event id,
payload text and platform/receive time, and the publication intent id, state and
receipt observation time (else recorded task creation, then step start, else unknown). Timestamps
use the canonical UTC representation, unknown times sort last, and malformed
stored publication/evidence records or known timestamps return decoding errors.
Only evidence declared as `channel_receipt` is decoded as a provider answer;
generic recovery observations retain their own time and unknown effect facts.
No writer, frozen schema, delivery verdict or input disposition changes.
The existing Store roundtrip conversation
regression covers these scopes, two real subjects sharing the Store and a small
window behind re-staged and inapplicable inputs; runtime verification is separate.

## Implementation appendix: canonical originals across upgrades

NapCat 在模型输入中用消息 envelope 的 `account` 与 OneBot `at` 段的目标区分本账号、其他 QQ 和全体成员。数组段与 CQ 字符串使用相同的提及解析；普通正文里的 `@数字` 保留为正文。发送来源仍取决于平台的 `message_sent` 事实。

`ChannelActor::own_account` preserves the presence of the platform fact:
`Some(true)` records the served account's line, `Some(false)` records an
observed counterpart, and `None` records missing attribution. Historical
envelopes that omitted the field remain absent when serialized again. New
NapCat message classification records the `message_sent` / `message` fact;
notice events do not assert the origin of a sent line. iLink records a
counterpart only for its explicit user-message type. A projector does not
reconstruct missing ownership from the current account configuration.

The native NapCat admission path (`bin/shenko/src/lib.rs`,
`napcat_inbox_event`) first reads the event's original account-bound spool
row and the control ledger's disposition. An existing S1 disposition alone
permits the spool acknowledgement. For an unresolved event,
`Store::first_subject_input(agent_id, source_event_id)` reads the earliest
staged original from that agent's current branch, including a sealed or
deferred step. This is a pure read of `subject_raw_inputs` and
`session_events`, supported by an index on source identity and session; it
does not stage, enrich, acknowledge or change a sealed input. Admission
reuses that complete inbox original, including its payload and timestamps,
before running any newer classifier or attachment resolver. A fresh event
uses the spool's first wire original and reception time. Repeat/conflict
wire observations remain in the ingress ledger.

`context_projection::stage_input` reuses the first staged channel projection
when the complete stable source fields still match. This also preserves the
old text when a deferred event enters a later step. Without retained text,
NapCat renders missing attribution explicitly as unknown. A recorded
ownership fact controls new projections even when the actor id differs from
the current configured account. The existing full-fact staging conflict
fence remains in force; no input identity, S0 schema, sealed request or
external-effect outcome is rewritten to make a replay fit.

The bounded regression sources cover literal old envelopes through native
spool delivery, staged/sealed reopen, the unchanged staging conflict, and
S1-based acknowledgement; the subject regression separately uses real S0
sealing and deferred re-staging to retain the original text and request
identity. These source changes have not been executed by the coding worker.
Parent verification must bind the combined candidate and distinguish native
durability mechanisms from actual model behavior.

<a id="spec-channel-evidence-level"></a>
## Implementation appendix: channel acceptance evidence level (2026-11-16)

**没有观察到任何渠道的真实平台往返。** 截至这条附录，仓库里没有任何一个通道（NapCat、QQ 官方、iLinkBot、飞书）在真实平台上跑过一次入站或出站往返：入站是对上游协议形状做出的分类，出站是能力表与派发参数之间的对照——两者都不是"消息真的到了对面"。

`docs/evidence/qq-official-capability-audit-20261110.md` 是仓库里唯一的渠道证据文件，它**只对照官方文档与插件源码**（该文件末尾"边界（本文件不证明什么）"已写明"本文没有用一个真的 QQ 机器人账号发过消息"），不是一次真实账号的探测。

因此 RT19 的验收证据等级是明确的：**能力表与可达动作的对照已经做完（doc-vs-doc 与源码级），真实平台往返尚未验收**。RT19 的命题——"能力表只列 `describe` 实际能产出的动作；不可达的动作不计入能力"——目前只在源码与文档层面成立；它在真实平台上的成立还需要一次带真实账号的往返证据，今天不存在。

声明 `proactive: true` 的四条通道（NapCat、QQ 官方、iLinkBot、飞书）都受同一条限制约束：除 QQ 官方那条有平台文档记载的窗口与频控事实外，主动触达在真实平台上的可达性、被动回复窗口与频控额度都还没有测量值。能力表里的 `true` 表示"这条插件会去尝试"，不表示"已经观察它成功过"。

<a id="channel-installed-generation"></a>
## Implementation appendix: channel same-generation binding (2026-11-22)

`ChannelRegistry` is a view of one installed channel generation. A composition
root registers its compiled plugins and then seals them with
`prepare_compiled_channels`: the running executable's own bytes are the artifact
identity of every compiled role, each channel's declared contract (channel id,
account scope, sources, reply grammar, capability table) is its descriptor, and
the generation digest is derived from that content instead of a process counter.
Two processes that run the same binary with the same declarations name the same
generation; a changed executable or declaration names a different one. `seq`
stays diagnostic and `GenerationRef::same_content` is the comparison.

Discovery and every message operation are bound to that generation. `plugins`,
`channel_for_source`, `plugin_for_kind`, `channel`, `reply_channel` and
`capability_tables` read the prepared catalog only; a compiled plugin the
catalog does not publish is not advertised even as a fallback, and registration
after the seal is refused (`GenerationInstalled`). `capability_tables` returns a
`Result`, so a declaration that stopped being current is never advertised.

A discovered handle (`InstalledChannel`) proves the binding before it classifies
a payload, renders staged text, resolves a reply id, describes or dispatches an
action, or reads an attachment. The proof is exact: the source must still
publish the same generation content, the role binding must still match every
captured identity (`matches_exact`), and the live plugin allocation must be the
one the generation publishes. A displaced handle refuses with
`ChannelBindingError::{StaleGeneration,RetiredBinding,ForeignPlugin}` before any
provider call; `describe`/`dispatch` turn that into
`ChannelError::GenerationRefused` (deterministic, effect none) and attachment
resolution into `AttachmentError::GenerationRefused` (`generation_refused`).
Rendering a displaced generation's payload falls back to the durable raw
`[source]` header instead of reinterpreting it. The attachment helper in
`shenko-types::generation::PreparedAttachmentError` is the same single-shot
attachment rule the provider registry applies. These are source contracts; no
real platform round-trip or runtime execution is claimed here.

<a id="channel-encounter-receive-only"></a>
## Implementation appendix: encounter channel, receive-only (2026-12-02)

Decision 0008 §4, step 2a. `crates/shenko-encounter` holds the `encounter`
channel plugin and the resident LAN listener plugin;
`bin/shenko/src/runtime_encounter.rs` installs them in both the selected and the
recovery-only runtime, before the capability tables are read. `shenko
capabilities` discovery and follower processes never install them, so they
bind no socket.

- **Source, account, audience.** Every transport shares one inbox source,
  `encounter`; the transport is `transport_identity_domain` (`lan.multicast`).
  The account is the subject itself, `encounter:<agent_id>`, so the thread is
  the same on every node and survives a later key change. The reply target is
  `{kind: encounter, id: ed25519:<64 hex>, label: 相遇 · <fingerprint>, shape:
  one_to_one}`, so the thread key is `encounter:<agent_id>|encounter|ed25519:<hex>`.
- **What is declared.** `actor.own_account` is `Some(false)` only because the
  card's Ed25519 signature verified under the key it names. `role_grant_ref`
  is never set: a transport fact never grants administration. `occurred_at` is
  absent because the card's `issued_at` is the peer's own claim;
  `received_at` is the local observation second. In `content.text` and in
  the staged text the display name, capabilities and endpoint appear only as
  JSON-quoted labels, so a name holding a newline or a `[reply:…]` line cannot
  pose as a control line there. `actor.display_name` keeps the raw
  self-declared name (trimmed, not quoted); the IM shows it as the sender
  name. A `card` segment keeps the exact signed card: its signature, not its
  freshness, can be checked again from the Store.
- **One episode, one message.** A peer re-signs every beacon, so every beacon is
  a distinct verified card. Only a new episode is recorded: per (transport,
  key), the first sighting since the listener started, the first after more
  than 600 s unheard, or a change of the public card content. At most 16 new
  episodes per 60 s and 1024 tracked peers; an over-budget sighting is dropped,
  counted and reported as one `degraded` health fact per window. These numbers
  are first estimates. Episode state is in memory, so a restart opens a new
  episode for a peer that is still present.
- **Deterministic envelope.** `message_id` is `<peer>/<card digest>/<observed
  second>`. The card digest is the SHA-256 of the canonical signed card: the
  exact card text plus its signature re-encoded as lowercase hex. The envelope
  is a pure function of (account, canonical signed card, observed second), so
  two nodes of one subject that derive the same event id hold byte-identical
  `data`, and different observations or different signatures get different
  ids. Not yet true at the row level: `inbox_events.created_at` is each
  node's local admission time and the cognition import compares it, so two
  nodes that admit the same encounter in different seconds currently record a
  replication conflict for that row. That is a store-level follow-up shared
  by every channel whose event id is derived the same way on several nodes.
- **No reply route yet.** `kinds()` and `prompt_names()` are empty, so the reply
  grammar and the stable system prompt are byte-identical with or without this
  channel (asserted in `shenko-subject`'s `channel_boundary` test).
  `resolve_reply` is `None`, `describe` is `UnsupportedTarget` and `dispatch`
  is `Rejected` with effect none. There is no acceptance predicate because
  nothing can be sent.
- **Durable path.** The listener's sink writes each new episode to the plugin's
  own node-local ingress ledger, `<data_dir>/ingress-encounter-encounter-<agent_id>.sqlite`,
  before anything else sees it. The ledger's raw record holds the transport,
  source address, exact datagram and observation second; it is never
  replicated or sent. The same delivery loop as the adapter ledgers admits the
  envelope as an `inbox_events` original and wakes the subject, and
  acknowledges the ledger row only after the subject's disposition commit. A
  `deferred` disposition is not an acknowledgement.
- **Health.** `health` channel facts (`listening`, `off`, `unavailable`,
  `degraded`) are written on transitions only, with detail `{transport, group,
  port, error, over_budget, rejected}`. With listening on, a ledger that cannot
  be opened or a group that cannot be joined becomes `unavailable` plus an
  `encounter_lan_unavailable` runtime-error journal entry; with listening off,
  a ledger that cannot be opened is journaled as `encounter_ledger_unavailable`.
  A listener that stops becomes `unavailable` plus `encounter_listener_stopped`,
  and its worker then ends without an error, so uninstall and kernel stop
  still succeed. The runtime keeps running. The capability notes state the
  bind result at start; the latest `health` fact states whether it still
  listens.
- **What reaches the listener, and what it reveals.** The socket is bound to
  the group address, so only datagrams addressed to `239.255.77.77` are heard;
  a unicast datagram to the port is never taken for a LAN encounter. Listening
  sends no card, but joining the group makes the host emit IGMP membership
  reports, which show any host or switch on the link that a listener is
  there.
- **Operator knob.** `shenko start --encounter-lan <PORT|off>`
  (`SHENKO_ENCOUNTER_LAN`, default 47077) controls listening only; the channel
  and its recorded encounters stay. It is configuration, not an approval gate.
  The Rust full-runtime harnesses (`start_boundary`, `component_process`,
  `ssh_wasi_client`, `cognition_self_learning`) set it to `off`. The script
  harnesses that run `shenko start` (`c21_handoff_restart_consumer.py`,
  `real_single_node_journey.py`, `root_ab_rebuild_harness.py`) do not, so they
  listen on the product port.
- **Pre-existing drift, not changed here.** §4 says a delivered channel message
  is not an `inbox_events` row, and web §5.2 says the same. Adapter admission
  (`admit_channel_event` → `retain_inbox_event`) does write an `inbox_events`
  original, and so does this channel. The IM still reads the staged input in
  `session_events`.
- **Evidence level.** Verified on one host: real multicast between processes,
  the real ledger, recovery-only admission, staging on the real provider wire
  to a loopback stub, the IM read model, the S1-gated acknowledgement and
  reopen idempotence ([record](../evidence/encounter-lan-receive-20261202/README.md)).
  No product Shenko announces its card yet, so two real subjects have not met.
  How a real model reacts to the staged card has not been observed.

<a id="spec-60-1"></a>
## 60 渠道原件与会话读取授权

原生渠道工具把账号、会话和原消息身份封存为发送目标。连接器在 T1 发送边界核对原消息仍属于该账号和会话；原件缺失、受众变化或无法确定时拒绝发送，不根据任务自述补造授权。

跨会话历史读取必须沿已经核实的入站消息取得账号与管理员授权，并在工具续步中携带和重新核验同一范围。读取结果、recent 列表和后续分页不能扩大原授权；不同群或私聊之间不共享受众。`napcat-cli` 只提供第二个接收 source，没有 OneBot action transport 时不得广告发送能力。

<a id="spec-60-requirements"></a>
## 需求追踪

| ID | 一句需求 | 正文落点 | 来源与行为 |
| --- | --- | --- | --- |
| R175 | 渠道发送与跨会话历史读取以核实的原消息和会话授权为边界，工具续步不得扩大范围。 | [§60](#spec-60-1) | REF-DESIGN / B73 |

<a id="spec-60-behaviors"></a>
## 行为与验收归属

| 行为 | 来源与需求 | 对应合同 | 验收 |
| --- | --- | --- | --- |
| B73 渠道原件与受众授权 | R175 / REF-DESIGN | [§60](#spec-60-1) 渠道发送与跨会话历史读取以核实的原消息和会话授权为边界，工具续步不得扩大范围。 | S60-01 |

<a id="spec-60-2"></a>
## 验收场景

| ID | 场景 | 验收范围 | 可判定结果 |
| --- | --- | --- | --- |
| S60-01 | 两个群的管理员分别请求 recent 与 history，工具结果驱动续步；另一次发送的原消息已被删除或属于其他会话 | native, failure, recovery | 每个请求只读取授权范围内的会话，续步与分页保留原范围；发送前重新核对原件，缺失或跨会话时不出站。 |

<a id="appendix-channelplugin-current"></a>
## 附录：现行 `ChannelPlugin` trait 逐行读法（规范性漂移校正，2026-12-27）

§52 与 §57 的正文（含其中所有 `<!-- migrated-contract: … -->` 冻结块）按冻结字节保留，
描述的是当时的合同快照。下列读法是**当前 `origin/main` 源码的逐行事实**，与快照冲突时以本附录为准。

### A.1 trait 方法集与签名

`crates/shenko-types/src/channel.rs:747` 定义 `pub trait ChannelPlugin: Send + Sync`，
现行方法集共 15 项（11 项必需、4 项带默认实现）：

| 方法 | 位置 | 必需/默认 | 现行签名 |
| --- | --- | --- | --- |
| `channel_id` | `channel.rs:749` | 必需 | `fn channel_id(&self) -> &str` |
| `account_scope` | `channel.rs:756` | 必需 | `fn account_scope(&self) -> String` |
| `capabilities` | `channel.rs:764` | 必需 | `fn capabilities(&self) -> ChannelCapabilities` |
| `operations` | `channel.rs:772` | 默认 `&[]` | `fn operations(&self) -> &[ChannelOperation]` |
| `sources` | `channel.rs:778` | 必需 | `fn sources(&self) -> &[String]` |
| `kinds` | `channel.rs:781` | 必需 | `fn kinds(&self) -> &[ReplyKind]` |
| `prompt_names` | `channel.rs:785` | 必需 | `fn prompt_names(&self) -> &str` |
| `classify` | `channel.rs:794` | 必需 | `fn classify(&self, source: &str, raw: &Value) -> Option<ChannelEnvelope>` |
| `staged_text` | `channel.rs:799` | 必需 | `fn staged_text(&self, envelope: &ChannelEnvelope) -> String` |
| `resolve_reply` | `channel.rs:806` | 必需 | `fn resolve_reply(&self, kind: &str, id: &str) -> Option<PublicationTarget>` |
| `resolve_reply_checked` | `channel.rs:810` | 默认转调 `resolve_reply` | `fn resolve_reply_checked(&self, kind: &str, id: &str) -> Result<PublicationTarget, String>` |
| `resolve_operation` | `channel.rs:821` | 默认 `None` | `fn resolve_operation(&self, operation: &ChannelOperation, params: &Value) -> Option<PublicationTarget>` |
| `describe` | `channel.rs:831` | 必需 | `fn describe(&self, target: &PublicationTarget, content: &str) -> Result<ChannelDispatch, ChannelError>` |
| `dispatch` | `channel.rs:837` | 必需 | `fn dispatch(&self, dispatch: &ChannelDispatch, content: &str) -> BoxFuture<'static, Result<ChannelReceipt, ChannelError>>` |
| `resolve_attachment` | `channel.rs:858` | 默认 `AttachmentError::Unsupported` | `fn resolve_attachment(&self, attachment: &ChannelAttachment) -> BoxFuture<'static, Result<ResolvedAttachment, AttachmentError>>` |

（`BoxFuture` 是同文件 `crates/shenko-types/src/channel.rs:45` 定义的
`pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>`，不是外部导入；
行号对应 `origin/main` 的 `crates/shenko-types/src/channel.rs`。带默认实现的四项是
`operations`、`resolve_reply_checked`、`resolve_operation`、`resolve_attachment`。）

### A.2 §57.4 冻结快照已不描述现行适配器

§57.4 的冻结正文记录「`feishu/plugin.rs:124-134`、`qq_official/plugin.rs:131-141` 声明
`edit`/`retract`/`typing` 却产不出对应 `Send`」。该快照与现行代码不符，校正如下：

- 路径已迁移：现行文件为 `crates/shenko-channel-adapters/src/feishu/plugin.rs` 与
  `crates/shenko-channel-adapters/src/qq_official/plugin.rs`。
- 飞书**确实**产出编辑/撤回派发：`crates/shenko-channel-adapters/src/feishu/plugin.rs:359`
  起对 `FEISHU_KIND_EDIT | FEISHU_KIND_RECALL` 返回 `ChannelAction::Edit`（`edit_message`）或
  `ChannelAction::Retract`（`recall_message`），`capabilities()`（同文件 `:235`）因此如实声明
  `edit: true`、`retract: true`；`typing: false` 是显式不广告（同文件 `:248-254` 注释说明
  「一次回复只产生一个效果」）。
- QQ 官方适配器 `capabilities()`（`crates/shenko-channel-adapters/src/qq_official/plugin.rs:952`）
  声明 `edit: false`（平台无编辑端点，`:963-968`）、`retract: true`、`typing: false`（`:970` 起同因）。

### A.3 能力表与派发的关系

`ChannelCapabilities` 描述 `describe` **能真正产出**的派发，不是平台理论能力；
这是 `crates/shenko-channel-adapters/src/feishu/plugin.rs:248-254` 与
`crates/shenko-channel-adapters/src/qq_official/plugin.rs:963-975` 注释里写明的现行约定。
