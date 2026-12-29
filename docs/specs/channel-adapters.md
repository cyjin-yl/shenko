# 频道适配器功能合同（channel-adapters.md）

**内核定位。** 参考插件，登记在能力架上，建立在[内核合同](kernel.md)的[内核 5](kernel.md#kernel-5)、[内核 6](kernel.md#kernel-6)与[内核 7](kernel.md#kernel-7)之上。每个渠道适配器独立安装和卸载；目标标识对内核是不透明的字符串。

对应 [§15.3](channel-adapters.md#spec-15-3)、[§16](channel-adapters.md#spec-16)、[§35.6](channels.md#spec-35-6)；需求 R035、R057。本文只描述本切片
（ArchOtherChannels：官方 QQ / 微信 iLink / 飞书 Lark 三个新适配器及真实
运行时注册）的功能、接口、错误与恢复合同；不替代 SPEC，不把"已写源码"
冒充为"已运行验证"。运行证据由父控统一补齐后单独登记。

## 功能边界

本切片提供官方 QQ 机器人、微信 iLink 机器人、飞书/Lark 开放平台的三个
`ChannelPlugin` 适配器，以及把它们接入运行时的一条组合根。每个适配器拥有
该平台的一切：授权续期、入站分类、真实的 send/edit/retract/typing/
附件调用、能力声明、健康与回执。Shenko 核心只看见规范化
`ChannelEnvelope` 与不透明 `PublicationTarget`，平台自有字符串不外泄。

诚实的平台差异（是平台事实，不是偏好）：

- **官方 QQ**：OpenAPI v2 + WebSocket 网关（Identify 的 `intents`）。
  支持发送和单聊、群聊撤回。服务群（`group_openid`）、单聊
  （`user_openid`）、频道（`channel_id`）三类受众，全部使用按应用下发的
  OpenID——数值 QQ 号对官方机器人不可得，适配器绝不假装可得。入站消息直接标出
  `audience`（分别为 `qqo-group`、`qqo-private`、`qqo-channel`）和 `id`。
  同一账号已见过的目标必须与原受众一致，冲突时拒绝发送。仅作为发言者出现的 ID
  不能当作群或频道的会话 ID。重启和被动回复窗口过期
  不改变受众。未见过的目标仍可按明确指定的类型主动发送。受众账本暂时不可读时，
  尚未认领的发送保留待处理，恢复后重新核验。令牌和媒体准备完成后，发送前再次核对受众。
- **微信 iLink**：`getupdates` 长轮询入站 + 每会话 `context_token`；媒体走
  AES-128-ECB 加密 CDN。**无 edit、无 retract、无 typing；只服务单聊**，
  协议没有群发，故不声明群能力。
- **飞书/Lark**：事件分发 WebSocket（`/callback/ws`）入站 + open API 出站，
  app ticket（`app_id`+`app_secret`）换 `tenant_access_token`。消息是
  `post` 类型块文档。有 edit（PATCH）、retract（DELETE）、typing（独立端点）。
  受众是会话（`chat_id`）与会话内话题（话题根消息 `thread_id`）。

napcat（QQ 私有协议，OneBot）由 ArchChannels 负责，不在本切片。

## 授权与续期（[§16](channel-adapters.md#spec-16)）

- **官方 QQ**：`app_id`+`app_secret` 换 `access_token`，按平台
  `expires_in` 缓存并提前 300s 续期；令牌只进 `Authorization` 头，不进
  URL/日志/工件。WebSocket 网关用同一令牌 identify。
- **iLink**：无 app ticket。人扫二维码（`get_bot_qrcode?bot_type=3`），
  轮询 `get_qrcode_status`（wait/scaned/confirmed/need_verifycode/
  verify_code_blocked/expired/scaned_but_redirect），confirmed 后得到
  `bot_token`+`ilink_bot_id`+`ilink_user_id`(+可能换 `baseurl`)。
  令牌写本地文件（0600，仅属主可读），可过期、可换绑，绝不进日志/回执/URL。
  二维码端点只带应用头（`iLink-App-Id`、`iLink-App-ClientVersion`），不带
  授权——那时还没有令牌。
- **飞书**：`POST /auth/v3/tenant_access_token/internal` 用 `app_id`+
  `app_secret` 换 `tenant_access_token`（开放 API）与 `app_access_token`
  （事件分发 WS），各自缓存、提前 300s 续期；secret 只进令牌端点。

三个平台的凭证都**本地保存**；账号 scope 分别是 `qq:<app_id>`、
`ilink:<ilink_bot_id>`、`feishu:<app_id>`。管理员身份是 owner 显式设置
的本地事实（`admin_openids`/`admin_user_ids`/`admin_open_ids`），不从群
角色、app ticket 或亲密度推导（[§16](channel-adapters.md#spec-16)，R035）。

## 入站：分类、游标与回执语义（[§15.1](channels.md#spec-15-1)、[§15.3](channel-adapters.md#spec-15-3)）

- 每个适配器的 `classify(config, raw) -> Option<ChannelEnvelope>` 把平台
  帧分类为规范化信封；不归本适配器的事件返回 `None`，原始帧留在入站
  账本里。已规范化的信封重放时分类为自身（准入与回放投影一致）。
- **官方 QQ**：游标是网关 `s` 序号 + `session_id`，逐帧持久化，断线按
  opcode 7/9 决定 resume 还是重新 identify。[恢复连接](https://bot.q.qq.com/wiki/develop/api-v2/dev-prepare/event-emit/websocket.html)时先补发消息再收到 RESUMED。消息先入账再推进游标，按账号、消息 ID 和平台提供的 `msg_seq` 去重，网关序号不参与消息身份。
  重投只补缺失的被动回复上下文，沿用账本原消息时间（缺失时用原接收时间），不续期。迟到的旧消息仍入账，不覆盖更新的回复目标。升级时从同会话原帧核对 `msg_seq`，保留旧 `s` 身份与确认记录。两侧都无业务序号时按消息 ID 去重，只有一侧有序号时不能证明相同，分别留存。
  关闭码 4008、4009 和普通断线先 resume；4914（已下架）、4915（已封禁）停止连接，等主人处理后重启；其余 4xxx 清空游标后重新 identify。发出心跳后整个间隔没有任何帧时，连接视为已断开。
  被动回复的出站 `msg_seq` 对同一 `msg_id` 逐条递增，发送前先写入该账号的入账账本，重启后也不重复。
  空消息 ID 的原帧先在本账号入站账本中隔离保存，再推进游标。同一会话的完全相同异常帧只保留一次，不生成可回复的消息。任何写入失败都不能越过该帧。
  接入目标群需要机器人已加入群、可用的 WebSocket 订阅与 `GROUP_AND_C2C_EVENT`（`1 << 25`）。从[群 @ 事件](https://bot.q.qq.com/wiki/develop/api-v2/autogen/event/group_at_message_create.html)取得本应用的 `group_openid` 和被动回复所需的 `d.id`。[全量群消息](https://bot.q.qq.com/wiki/develop/api-v2/autogen/event/group_message_create.html)须另行开启。
- **iLink**：游标是 provider 的 `get_updates_buf`，每次轮询后原样持久化；
  平台建议的 `longpolling_timeout_ms` 决定下一次长轮询持有；`ret==-14`
  账号停一小时。
- **飞书**：WS 长连接无客户端游标，断线指数退避重连，平台补发缺口；
  应用层按事件去重归账本负责。

入站附件**字节不随行**：定位器（`AttachmentLocator`）命名平台宿主
（qq-platform 临时 URL / ilink-cdn 加密参数 / feishu-drive file_key），
由受控附件句柄取回（[§15.1](channels.md#spec-15-1)）。`ChannelAttachment` 使用共享落地形状
（`size`/`locator:Option`/`object`，无 bytes/hash/expires_at）。

## 出站：真实 send/edit/retract/typing/附件

`describe(target) -> ChannelDispatch` 把不透明目标翻译成平台自有参数，
被动应答必须携带平台给出的上下文（QQ 的 `msg_id`、iLink 的
`context_token`、飞书话题的根消息）——上下文来自 monitor 每会话记忆，
绝不自造。`dispatch(dispatch, content) -> Receipt` 做真实调用：

- **发送**：QQ `/v2/users/…/messages`、`/v2/groups/…/messages`、`/channels/…/messages`（见下方动作判据）；
  iLink `sendmessage`（`ret==0`）；飞书 `im/v1/messages`（`code==0`）。
- **编辑**：飞书 `PATCH messages/{id}`；**QQ 和 iLink 无**。
- **撤回**：QQ `DELETE messages/{id}`；飞书 `DELETE messages/{id}`；**iLink 无**。
- **typing**：QQ 插件未声明此动作；飞书 `typing` 端点；**iLink 无**。
- **附件**：QQ 先传媒体得 `file_info` 再随消息发送；iLink 先 AES-128-ECB
  加密上传 CDN（MD5+`getUploadUrl`+`x-encrypted-param`）再把加密媒体引用
  放进 `image/video/file/voice_item`；飞书先 `drive/v1/medias/upload_all`
  得 `file_key` 再放进 `post` 块（`img`/`media`/`file`）。

## 能力、健康与回执

- `capabilities()` 按平台事实声明（iLink 的 edit/retract/typing/群/主动投递全是
  false：iLink 的发送必须带该会话入站消息给出的 `context_token`，没有入站上下文的
  目标在 `describe` 就被拒绝），差异写进 `notes`，不夸大。
- `HealthState` 在 connecting/ready/degraded/stopped 间迁移，记录
  `last_event_at`；健康经 `record_channel_fact` 上报。
- QQ 按[调用指南](https://bot.q.qq.com/wiki/develop/api-v2/dev-prepare/api-call-guide.html)和具体动作判断。HTTP 200 的[单聊](https://bot.q.qq.com/wiki/develop/api-v2/autogen/api/v2_users_user_openid_messages.post.html)、[群聊](https://bot.q.qq.com/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_messages.post.html)及[频道](https://bot.q.qq.com/wiki/develop/api-v2/server-inter/channel/message/send.html)发送须有非空 `id` 和 RFC3339 `timestamp`，可缺错误码。单独的零码不能证明已发出。[单聊撤回](https://bot.q.qq.com/wiki/develop/api-v2/autogen/api/v2_users_user_openid_messages_message_id.delete.html)和[群聊撤回](https://bot.q.qq.com/wiki/develop/api-v2/autogen/api/v2_groups_group_openid_messages_message_id.delete.html)接受 HTTP 200 空响应、`{}` 或明确零码，也接受 HTTP 204 无包体。
- QQ 发送仅将 HTTP 200、400、401、403、404、405、422、429 中可确认的请求、权限、目标、内容或配额拒绝记为失败。依据[业务错误码](https://bot.q.qq.com/wiki/develop/api-v2/dev-prepare/api-call-guide.html)，不依据可变的错误文字。HTTP 4xx 同时附带新版 `err_code` 与旧版 `code`（两者均非零，如 `err_code=40022001` 与 `code=11263`，或 `err_code=40012010` 与 `code=11253`）时保留两者并以 `err_code` 为主，不误判为冲突未知。撤回（`DELETE`）与管理/查询接口收到同步 HTTP 4xx（408 超时除外）属零外部副作用的明确拒绝，保留 `http_status`、`err_code`/`code`、`message` 与 `trace_id`；`retract_message` 除显式 `scope + target_id + message_id` 外，也支持按本机已确认出站的 `operation_id` / `intent_id` / `message_hash` 自动解析完整 `provider_message_id` 与目标（未找到或存在歧义时本地确定拒绝，不向平台发请求）。明确拒绝的操作以失败、无效果结算，远端拒绝只证明请求已写出，本地拦截不声称已经写出。异步审核、去重、超时（含 HTTP 408）、断连、5xx、未识别的发送错误码、缺少动作证据、矛盾或畸形回执均保留为未知，须对账，不能据此重发。受理只证明平台接单。
  获取令牌或仅上传文件（`srv_send_msg=false`）失败时，消息请求尚未发出。消息请求发出后，未知结果已有的 HTTP 状态、原响应和可用消息 ID 留在封存回执中供对账，不作为已发送的依据，不向界面或日志输出响应字段。发送结果未知时停止按会话撤回上一条消息，明确拒绝才保留原撤回目标。
- 历史封存的 `qq-official` 发送未知回执（`operations` 为 `Reconciling / Unknown` 且 `evidence_receipts` 含封存的 `UnknownChannelResponse`）在启动对账（模型闸门之前即可独立执行 E1 重评）及 `shenko check --reconcile-qq-unknown`（离线维护须先取得停机目录锁 `RuntimeOwner`，运行中实例直接拒绝）时按严格单调递增游标分页只读重评：仅当现行 `message_verdict(Send, http_status, raw)` 确定性返回 `MessageVerdict::Refused`（例如历史 HTTP 400 同时含 `err_code=40022001` 与旧 `code=11263`）且无消息 ID 或矛盾回执时，在同一写事务内校验 `record_revision` 与完整证据清单未变化后，保留原回执不删改，追加一条确定性 E1 拒绝回执（`ObservationLevel::TransportWritten`）将操作结算为 `Resolved / Failed / EffectStatus::None`，并关闭关联对账单、由 `reconcile_subject_publications_batch()` 按 32 条批次持续排空结算任务与意图。仍为未知、超时、空体、5xx、并发新增证据或非 `qq-official` 操作绝不改写。
- 飞书和 iLink 消息接口的明确拒绝保留平台响应和业务码，记录请求已写出。账号、目标等本地校验失败没有远端观察。
- 回执 `ChannelReceipt` 的受理判据由平台动作决定；**应答丢失
  （`Unknown`/传输超时）与明确拒绝（`Rejected`）严格区分**——拒绝=远端
  未发生，丢失=可能已执行，按 no-blind-replay 对账而非重发（R057）。
  契约摘要（`contract_digest`+`acceptance_predicate`）把这条边界钉死。

## 注册与运行时接线

`crates/shenko-channel-adapters/src/runtime.rs` 是组合根：
`register_adapters(registry, AdapterDeps) -> Adapters`，
`AdapterDeps{data_dir, qq/ilink/feishu: Option<Arc<Config>>}`（纯配置，无
Store）。`Adapters::build` 每平台只建一份 `HealthState` 与
`ReplyContextCache`，出站插件与入站 monitor 共享，故应答上下文与 monitor
记录严格一致；`register` 把三插件注册进 `ChannelRegistry`；
`run_ingress(sender, cancel)` 产出 `InboundEvent{envelope, raw, source}`。
本 crate 不含 shenko-store：intent/attempt/receipt 归 Store 账本
（ArchChannels 的 `arm_publication`/`record_publication_receipt`/
`record_publication_unknown`/`refuse_publication` 契约）。

channel id：`qq-official` / `ilink` / `feishu`；source 标签：`qqofficial` /
`ilink` / `feishu`；reply tag（全局唯一，前缀化）：`qqo-group`/`qqo-private`/
`qqo-channel`、`ilink-direct`、`feishu-chat`/`feishu-thread`。

## 错误与恢复

- 明确拒绝（平台应答且拒绝）→ `ChannelError::Rejected`，可安全重试或拒投。
- 应答丢失 → `ChannelError::Unknown`，按可能已执行对账，绝不盲重放。
- 平台应答但缺承诺字段（如 `file_key`/`message_id`）→ `Incomplete`（归类
  为传输侧，保守按未知处理）。
- 传输错误经 `redact_transport_error` 去凭证（reqwest 会把带 token 的 URL
  嵌进错误串，只留 scheme+host）。
- **未装配外部渠道入站积压归档（本地非破坏性治理）**：运行时在安装完所有已配置渠道后（或显式执行 `shenko check --archive-unwired-inbox --channels-config ... / --wired-source ...` 时；离线 CLI 同样须先取得停机目录锁 `RuntimeOwner`，运行中实例直接拒绝），仅针对**显式外部渠道适配器白名单**（`napcat` / `qqofficial` / `ilink` / `feishu` / `discord`）中**当前未装配**来源的待处理交互事件（`message` / `media_priority`），按有界事务批次持续排空（不静默截断）并在本地 `inbox_unwired_channel_archives` 表记录 `state='archived', reason='archived_unwired_channel'`，使主循环入站选入与待处理统计跳过这些已失去回复能力的旧积压。Store 层同时拒绝任何内部/核心来源（`web_ui`、`commit-authority`、`commit-authority-reconciliation`、`native-child`、`encounter`、`system` 等）及当前已装配渠道。归档绝不删除或改写 `inbox_events` 原件（连 `consumed` 亦不伪造），不伪造 S1 处置或回复回执；渠道重新装配后，启动时把该来源最近 1 天内到达的归档行改为 `state='restored'`，原件重新进入待处理；更早的保持归档，只读可查，不再要求回应；所有原始事件仍可通过 `inbox_event_original` / `inbox_events_after` 只读查询，且重复执行幂等。

## 验证状态（诚实登记）

- **源码完整**：三适配器全协议路径、组合根、注册与入站接线均已实现，
  非桩非类型壳。
- **参考推导**：协议字段来自主版本文档（QQ 开放平台、微信 ilink bot
  文档/openclaw-weixin、飞书开放平台/lark-oapi）。iLink 媒体 AES-128-ECB
  向量以 FIPS-197/SP800-38A 已知答案在编译期自校验。
- **未执行（父控统一验证）**：本切片源码阶段未跑 build/clippy/测试/
  原生/真实模型。共享类型（`shenko_types::channel` 信封/dispatch/trait、
  `output::PublicationTarget` v2）由 ArchChannelsNext 落树后本 crate 方可
  编译；`PublicationTarget` 的 `id:String` 加宽是 sealed-wire 变更，归其
  owner。真实自有账号的 wire 路径（扫码授权、发/改/撤/typing、加密媒体
  上传下载）属父控后续按 eligible 账号验证的外部前提。

<a id="spec-15-3"></a>
<!-- migrated-contract: SPEC:15.3 -->
## 15.3 消息插件合同

MessageProvider/ChannelAdapter 支持 capability discovery、认证/续期、receive/ack、cursor、附件获取、send/edit/retract/typing、投递回执和健康状态。渠道插件故障不使主 loop/记忆服务一起退出。插件暴露真实平台能力，例如 direct/group、富文本、流式回复、主动投递和回复窗口。

入站按 account+provider message identity 去重；先持久写入再推进可重放游标。出站经 durable outbox，区分已生成、待发送、已送达、明确失败与结果未知。平台没有可靠幂等/回执时，不能承诺 exactly-once；不确定操作由 Agent/worker 观察核对再决定重试。

<!-- /migrated-contract: SPEC:15.3 -->

<a id="spec-16"></a>
<!-- migrated-contract: SPEC:16 -->
# 16 中国平台与开放对话

| 路线 | 正式接入范围与要求 | 已知边界 |
| --- | --- | --- |
| QQ 官方机器人 | 单聊、群聊、频道；认证、事件、媒体、回复/主动投递 | 可接全量群消息取决于平台设置；回复窗口与限频可变，不能写死成无限主动触达 |
| NapCat / OneBot | 原生客户端 adapter，连接已有本地/远端协议端 | NapCat/NTQQ 本体不要求塞进 WASM；账户命名空间与官方 OpenID 分开 |
| napcat-cli | 兼容用户已有 daemon/事件/HTTP wake 部署 | 保留其现有使用路径，不让 Python/FUSE 成为全产品必选 |
| 微信 iLinkBot 路线 | 基于明确版本的 iLink provider，处理二维码授权、游标、context token 与附件 | 当前 Tencent 官方插件声明 direct；微信群能力不能假称已具备；具体 iLinkBot wrapper 可后续指定 |
| 飞书 / Lark | 私聊、群、线程、卡片、文件；长连接或回调 | App/tenant/权限与国际 Lark 区别明确；回调快速确认，推理异步执行 |
| 其他平台 | 同一 provider 插件合同与市场 | 平台不可达或拒绝发送时，成果仍在网页 Inbox |

依据：[QQ 消息总览](https://bot.q.qq.com/wiki/develop/api-v2/server-inter/message/overview.html)、[Tencent iLink 协议](https://github.com/Tencent/openclaw-weixin/blob/main/docs/ilink-bot-protocol.md)、[iLink 渠道能力](https://github.com/Tencent/openclaw-weixin/blob/main/src/channel.ts)、[napcat-cli](https://github.com/cyjin-yl/napcat-cli)、[飞书消息事件](https://open.feishu.cn/document/server-docs/im-v1/message/events/receive?lang=zh-CN)。以实现时平台最新文档和契约测试为准；本文不把本次限频数值当长期核心常量。

默认所有能到达的用户可对话，不设默认 DM pairing/群 allowlist。群主身份不自动获得本 Agent 管理权；管理员由 owner 明确设置。服务保护使用可配置的公平份额/节流与可解释排队，不暗改成只允许少数人聊天。

“开放对话”不等于每条群消息都必须回答。群参与模式可设被叫到才答、自然参与、积极参与；消息仍按所配置的收取/留存能力进入主体，主体自行决定有无值得说的话。bot 互相唤醒、碎片消息合并、群休息时间和连续追问由行为插件处理。

任务完成与通知送达是两个状态。超过平台被动回复窗口、联系人关闭主动消息、账号掉线时，Agent 可以选择其他已授权渠道联系相关人；网页 Inbox 是可取结果的位置，不能被当成唯一固定的联络策略。

<!-- /migrated-contract: SPEC:16 -->

## Implementation appendix: installed-generation binding (2026-11-22)

`register_adapters` still registers each configured platform's plugin directly;
that registration happens before the composition root seals the installed
generation, so every adapter role carries the same exact binding as the NapCat
channel. The adapter's own ingress ledger and monitors are unchanged: they hold
a `ChannelRegistry` clone, which is a view of the same live installation, so an
event admitted after the seal is classified and resolved by the generation that
is actually running. An adapter plugin the sealed catalog does not publish is
never advertised, and a handle from a displaced generation refuses before any
send or attachment read. No adapter wire path, credential, health state or
platform capability changed, and this appendix adds no platform evidence.
