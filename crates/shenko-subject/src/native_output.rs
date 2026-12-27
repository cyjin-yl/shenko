//! 原生工具目录和 S1 解码。网页直接取得 provider 的可见正文。
use crate::{NativeChildService, loop_runner::SubjectLoopState};
use serde::Deserialize;
use serde_json::{Value, json};
use shenko_types::{
    channel::{ChannelOperation, ChannelRegistry},
    error::{ErrorScope, ProtocolError, RetryStrategy, ShenkoError},
    identity::IdentityProfile,
    ids::EntityId, object::{Digest, ObjectRef}, output::*,
    subject::{ObligationTerminalChange, SemanticWait, SemanticWaitChange},
    task::NativeTaskDefinition, tool::{OfferedTool, ToolExecutor, channel_op_tool_name,
        channel_send_tool_name, parameters_for},
};
use std::collections::HashSet;

pub const CONTRACT: &str = "网页对话直接读到你的可见正文（content）。把回复和 Markdown 原样写在正文里。需要发送到外部渠道或采取其他动作时，从本次请求的工具表选择工具并提供结构化参数。一轮可以调用多个独立工具，随后按调用 ID 读取各自回执，再决定是否继续调用或回答。待执行、效果未知和已送达各有自己的回执。本轮运行记录由运行时附在历史之后。里面的认知卡片、引用和事件保留各自的来源与权限。通过 dispose 标明你怎样处理了本轮列出的输入。运行时消息若要求结束行，该行是可见正文的最后一行：先写完正文并单独一行给出结束行，再发起本轮的工具调用。同一次回复里正文总是排在工具调用之前，所以结束行也写在调用之前，不要写在调用之后。";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Remember {
    text: String,
    /// 被这条记忆替换的旧条目；旧字节仍然保留。
    #[serde(default)]
    supersedes_entry_id: Option<EntityId>,
    /// 知识类型，例如 note、preference；省略时按 note 处理。
    #[serde(default)]
    knowledge_kind: Option<String>,
    /// 这条记忆适用的范围；不是受众选择器。
    #[serde(default)]
    applicability: Option<String>,
    /// 记忆的来源引用，只保留出处。
    #[serde(default)]
    sources: Vec<String>,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Reply {
    audience: String,
    /// 目标会话在该渠道的原始标识。
    id: String,
    text: String,
    /// 回复哪条原消息。爬楼或回应特定发言时，复制同一会话内那条消息的 message_id。主动发言可省略。
    #[serde(default)]
    reply_to_message_id: Option<String>,
    /// 附带一张图片，不发图就省略。支持：本会话中带图消息的 message_id（转发那张图）、https 图片地址、/home 下的图片路径（含 .svg，发送时自动转为 PNG）、或已存对象的 blake3:<64位十六进制> / /objects/<64位十六进制>。只发图时 text 留空。
    #[serde(default)]
    image: Option<String>,
    /// 是否在群聊或频道消息中 @全体成员（默认 false；需具备群管理权限并受平台每日配额限制，单聊/私聊不可用）。
    #[serde(default)]
    mention_all: bool,
}

/// 一次渠道管理操作调用的参数。各操作的参数要求由插件的操作表声明，
/// 在解码时按该操作的 schema 校验。
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ChannelOp {
    /// 渠道管理操作名。
    operation: String,
    /// 该操作的参数对象。
    params: Value,
}

/// The management tool's schema: one closed branch per operation, plus the
/// merged top-level field hints that providers reading top-level properties
/// need. The plugin's per-operation schemas are the authoritative validation
/// and run at decode time.
fn management_tool_parameters(operations: &[ChannelOperation]) -> Value {
    let mut branches = Vec::with_capacity(operations.len());
    let mut names = Vec::with_capacity(operations.len());
    for operation in operations {
        names.push(operation.name);
        branches.push(json!({
            "type": "object",
            "properties": {
                "operation": {"const": operation.name},
                "params": operation.params,
            },
            "required": ["operation", "params"],
            "additionalProperties": false,
        }));
    }
    json!({
        "type": "object",
        "oneOf": branches,
        "properties": {
            "operation": {"type": "string", "enum": names},
            "params": {"type": "object"},
        },
        "required": ["operation", "params"],
        "additionalProperties": false,
    })
}

/// A compact per-operation parameter summary for the management tool's
/// description: the model reads the operation list from the description, and
/// the per-operation schemas validate at decode time.
fn operation_param_summary(schema: &Value) -> String {
    let Some(properties) = schema["properties"].as_object() else {
        return "无".to_string();
    };
    let required: Vec<&str> = schema["required"]
        .as_array()
        .map(|items| items.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut parts = Vec::new();
    for (name, prop) in properties {
        let type_name = prop["type"].as_str().unwrap_or("object");
        let mut details = vec![type_name.to_string()];
        if let Some(values) = prop["enum"].as_array() {
            let joined: Vec<&str> = values.iter().filter_map(Value::as_str).collect();
            if !joined.is_empty() {
                details.push(format!("enum {}", joined.join("|")));
            }
        }
        if required.contains(&name.as_str()) {
            parts.push(format!("{name}: {}", details.join(", ")));
        } else {
            parts.push(format!("{name}?: {}", details.join(", ")));
        }
    }
    if parts.is_empty() {
        "无".to_string()
    } else {
        parts.join("；")
    }
}

/// The management tool's description: the operation list the model may call,
/// each with what it does and the shape of its parameters.
fn management_tool_description(
    channel_id: &str,
    account: &str,
    operations: &[ChannelOperation],
) -> String {
    let mut lines = vec![format!(
        "通过 {channel_id} 账号 {account} 执行渠道管理操作。operation 为操作名，params 为该操作的参数对象。可用操作："
    )];
    for operation in operations {
        lines.push(format!(
            "- {}：{}（参数：{}）",
            operation.name,
            operation.description,
            operation_param_summary(&operation.params)
        ));
    }
    lines.join("\n")
}

#[derive(Deserialize, schemars::JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum WaitAction {
    Start,
    Continue,
    End,
    Replace,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct WaitToolInput {
    action: WaitAction,
    /// start/replace 必填：自然语言备忘，不参与自动唤醒匹配。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    condition: Option<String>,
    /// start/replace 必填（1–600）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "u64")]
    max_wait_secs: Option<u64>,
    /// start/continue/replace 可选。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "bool")]
    quiet: Option<bool>,
    /// 仅 end/replace 必填。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "String")]
    reason: Option<String>,
    /// 可选安静唤醒过滤（mentions_only / include_chat_ids / exclude_chat_ids / sources，取交集，exclude 优先）。continue 传入则更新过滤不续期；缺元数据保守唤醒；max_wait_secs 到期必醒。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wake_filter: Option<shenko_types::subject::WakeFilter>,
}

#[derive(Deserialize, schemars::JsonSchema, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum IdentityOp {
    /// 修订单个字段（需要提供 field 和 value）。
    Update,
    /// 只读查看当前全部三个字段（name、soul、personality）及版本号。
    Inspect,
    /// 只读查看历次身份修订历史与客观触发渠道来源。
    History,
    /// 将 name、soul、personality 恢复到指定的历史版本（追加新版本号，不删除历史）。
    Restore,
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct IdentityToolInput {
    /// 操作类型：省略或 "update" 表示修订字段；"inspect" 查看当前全部字段；"history" 查看修订历史与来源；"restore" 恢复到 target_revision。
    #[serde(default)]
    op: Option<IdentityOp>,
    /// 要修订的字段（"name" | "soul" | "personality"），op 省略或为 "update" 时必填。
    #[serde(default)]
    field: Option<String>,
    /// 新内容，op 省略或为 "update" 时必填。
    #[serde(default)]
    value: Option<String>,
    /// op 为 "restore" 时要恢复的历史版本号（>= 1）。
    #[serde(default)]
    target_revision: Option<u64>,
    /// op 为 "history" 时最多返回的最近修订条数（默认 10，最大 50）。
    #[serde(default)]
    limit: Option<usize>,
}

fn subject_tool<T: schemars::JsonSchema>(name: &str, description: &str, artifact: &Digest) -> OfferedTool {
    OfferedTool { name: name.into(), description: description.into(), parameters: parameters_for::<T>(),
        executor: ToolExecutor::Subject { artifact: artifact.clone() } }
}

/// The offered native-tool surface for one frozen subject projection.
/// Production supplies its installed native registry; behavior acceptance can
/// bind the same catalog without manufacturing a complete loop state.
pub fn catalog_for(
    channels: &ChannelRegistry,
    identity: Option<&IdentityProfile>,
    native: Vec<OfferedTool>,
) -> Result<Vec<OfferedTool>, ShenkoError> {
    let artifact = shenko_kernel::native_artifact::native_artifact_digest().map_err(|e| ShenkoError::storage(e.to_string()))?;
    let mut tools = vec![
        subject_tool::<Remember>("remember", "保存一条个人记忆。可用 knowledge_kind、applicability、sources 标明它的类型、适用范围和出处；supersedes_entry_id 指向被替换的旧条目。", &artifact),
        subject_tool::<DispositionSpec>("dispose", "处置本轮输入：event_id 单个或 event_ids 数组批量。reason 均可选，非 acknowledged 省略时记为 no action needed。最近刚在同会话回复且无新入站时回执附 recent_reply_in_chat 事实提示，仅供参考不拦截。", &artifact),
        subject_tool::<ObligationSpec>("obligation", "记下要持续跟进的义务，可绑定本轮或本分支历史中的输入事件。", &artifact),
        subject_tool::<ObligationTerminalChange>("obligation_terminal", "完成或取消本轮展示的义务，并说明原因。", &artifact),
        subject_tool::<DialogueSpec>("dialogue", "向正在运行的子任务发送消息。", &artifact),
        subject_tool::<ParticipationSpec>("participation", "引用真实发言的 event_id，记录该会话的参与约定。listen 可依据此前已读的原话，停止对外发送并继续接收。speak 依据本轮的新邀请恢复发言。约定跨轮有效，持续到新的决定。请求安静时，保持安静本身就可以是完整的回应。", &artifact),
        subject_tool::<AttentionSpec>("dnd", "调整关注状态。关闭时须指定来源和复查时间。", &artifact),
        subject_tool::<SteerSpec>("steer", "采用本轮已接纳的实时插入。", &artifact),
        subject_tool::<PolicySpec>("policy", "记录对运行政策的请求。", &artifact),
        subject_tool::<ReconcileSpec>("reconcile", "基于本轮列出的收据接受一项仍未知的外部效果。", &artifact),
        subject_tool::<WaitToolInput>("semantic_wait", "留意一件事，最长 600 秒；可 continue、end、replace，不延长原截止时间。condition 只是备忘，不参与自动唤醒匹配；安静过滤用可选 wake_filter。quiet=true 时：不传有效 wake_filter 默认任何待处置入站消息都会叫醒你，传了按 wake_filter 过滤；运行异常回执与到期时限仍必醒。回执写明实际唤醒规则。", &artifact),
        subject_tool::<TaskCancelSpec>("task_cancel", "取消一个真实子任务。取消只阻止新工作，不撤销已开始的效果，也不删除原始回执。", &artifact),
    ];
    if identity.is_some() {
        tools.push(subject_tool::<IdentityToolInput>(
            "identity",
            "查看、修订或恢复自己的名字（name）、灵魂（soul）和性格（personality）。省略 op 或 op=\"update\" 时提供 field 与 value 修订；op=\"inspect\" 查看当前全部三个字段；op=\"history\" 查看历史修订与触发渠道来源；op=\"restore\" 提供 target_revision 恢复到先前版本。每次调用均回显当前全部三个字段。",
            &artifact,
        ));
    }
    for channel in channels.plugins() {
        let channel_id = channel.channel_id();
        let account = channel.account_scope();
        let executor = ToolExecutor::channel(&channel, &artifact).map_err(ShenkoError::conflict)?;
        let audiences: Vec<_> = channel.kinds().iter().map(|kind| kind.tag).collect();
        if !audiences.is_empty() {
            let mut parameters = parameters_for::<Reply>();
            parameters["properties"]["audience"]["enum"] = json!(audiences);
            let capabilities = channel.capabilities_current().map_err(|e| ShenkoError::conflict(e.to_string()))?;
            if !capabilities.message_reference {
                parameters["properties"].as_object_mut().ok_or_else(|| ShenkoError::conflict("Reply 缺少对象参数声明"))?.remove("reply_to_message_id");
            }
            if !capabilities.send_image {
                parameters["properties"].as_object_mut().ok_or_else(|| ShenkoError::conflict("Reply 缺少对象参数声明"))?.remove("image");
            }
            if !capabilities.mention_all {
                parameters["properties"].as_object_mut().ok_or_else(|| ShenkoError::conflict("Reply 缺少对象参数声明"))?.remove("mention_all");
            }
            let audience_list = audiences.join(" / ");
            let mut description = format!(
                "通过 {channel_id} 账号 {account} 发送消息。id 为目标会话的原始标识，audience 为受众类型（可选：{audience_list}）。本工具仅用于外部渠道会话，不要用来回复网页直聊（web）——网页直聊直接输出正常可见正文即可。"
            );
            if capabilities.mention_all {
                description.push_str(
                    " 群聊或频道消息传 mention_all=true 可触发 @全体成员（需机器人具备群管理权限并受平台每日配额限制，私聊不可用）；正文开头写 @<成员标识> 可单独提及一位成员。",
                );
            }
            tools.push(OfferedTool { name: channel_send_tool_name(channel_id, &account),
                description,
                parameters, executor: executor.clone() });
        }
        let operations = channel.plugin().operations();
        if !operations.is_empty() {
            tools.push(OfferedTool { name: channel_op_tool_name(channel_id, &account),
                description: management_tool_description(channel_id, &account, operations),
                parameters: management_tool_parameters(operations),
                executor });
        }
    }
    tools.extend(native);
    tools.sort_by(|a,b| a.name.cmp(&b.name));
    if tools.windows(2).any(|pair| pair[0].name == pair[1].name) { return Err(ShenkoError::conflict("duplicate offered provider tool name")); }
    Ok(tools)
}

pub(super) fn catalog(state: &SubjectLoopState) -> Result<Vec<OfferedTool>, ShenkoError> {
    let native = state
        .plugin_context
        .try_service::<NativeChildService>()
        .map(|registry| registry.offered_tools(None))
        .unwrap_or_default();
    catalog_for(&state.channels, state.identity.as_ref(), native)
}

fn argument<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|e| e.to_string())
}

/// 解析依据封存的工具表。当前子能力清单只用于解释拒绝，不能据此调用。
pub struct DecisionContext<'a> {
    pub child_only: &'a [(String, u32)],
    pub channels: &'a ChannelRegistry,
    pub wait: Option<EntityId>,
    pub events: &'a [shenko_types::inbox::InboxEvent],
    pub store: &'a shenko_store::Store,
    pub source: &'a shenko_store::raw_session::SubjectContextRef,
}

fn decode(call: &ProviderToolCall, tool: &OfferedTool, ctx: &DecisionContext<'_>) -> Result<OutputAction, String> {
    let channels = ctx.channels;
    let wait = ctx.wait;
    let value = tool.arguments(&call.arguments)?;
    match &tool.executor {
        ToolExecutor::Channel { channel, account, artifact, .. } => {
            let handle = channels.plugins().into_iter().find(|handle| handle.channel_id()==channel && handle.account_scope()==*account)
                .ok_or("本轮封存的渠道或账号已不可用")?;
            let installed = shenko_kernel::native_artifact::native_artifact_digest().map_err(|e| e.to_string())?;
            if &installed != artifact || ToolExecutor::channel(&handle, &installed)? != tool.executor { return Err("渠道实现与本轮封存身份不一致".into()); }
            if call.name == channel_op_tool_name(channel, account) {
                let op: ChannelOp = argument(value)?;
                if op.operation.trim().is_empty() { return Err("操作名必须非空".into()); }
                let declared = handle.plugin().operations().iter().find(|o| o.name == op.operation)
                    .ok_or_else(|| format!("未知的渠道管理操作 {}", op.operation))?;
                declared.validate_params(&op.params)
                    .map_err(|error| format!("操作 {} 的参数不符合要求：{error}", op.operation))?;
                let target = handle.resolve_operation(declared, &op.params).map_err(|e| e.to_string())?
                    .ok_or("渠道无法解析此操作的目标")?;
                if target.channel != *channel || target.account != *account { return Err("渠道返回了另一个账号或通道".into()); }
                Ok(OutputAction::ChannelOp { target, operation: op.operation, params: op.params })
            } else {
                let reply: Reply = argument(value)?;
                if (reply.text.trim().is_empty() && reply.image.is_none()) || reply.id.trim().is_empty() { return Err("消息和会话标识必须非空".into()); }
                let target = handle.resolve_reply_checked(&reply.audience, &reply.id)?;
                if target.channel != *channel || target.account != *account { return Err("渠道返回了另一个账号或通道".into()); }
                if target.kind != reply.audience || target.id != reply.id {
                    return Err(format!("请使用渠道的原始会话标识 {}", target.id));
                }
                let mut target = target;
                if tool.parameters["properties"].get("reply_to_message_id").is_some() {
                    if reply.reply_to_message_id.as_ref().is_some_and(|id| id.trim().is_empty()) { return Err("原消息 ID 不能为空".into()); }
                    target = target.with_message_reference(reply.reply_to_message_id);
                }
                if tool.parameters["properties"].get("image").is_some() {
                    if reply.image.as_ref().is_some_and(|image| image.trim().is_empty()) { return Err("图片来源不能为空，不发图就省略 image".into()); }
                    target = target.with_image(reply.image);
                }
                if tool.parameters["properties"].get("mention_all").is_some() {
                    target = target.with_mention_all(reply.mention_all);
                }
                Ok(OutputAction::Reply { target, text: reply.text })
            }
        }
        ToolExecutor::Native { kind, .. } if kind == crate::model_child::MODEL_CHILD_KIND => {
            Ok(OutputAction::DelegateModel { spec: Box::new(argument(value)?) })
        }
        ToolExecutor::Native { kind, definition_version, .. } => Ok(OutputAction::Delegate { text: call.arguments.clone(), definition: Some(NativeTaskDefinition {
            kind: kind.clone(), definition_version: *definition_version, input: value,
        }) }),
        ToolExecutor::Subject { .. } => {
            let text = |s: String| if s.trim().is_empty() { Err("文本必须非空".to_owned()) } else { Ok(s) };
            let diagnostic = |error: ShenkoError| match error { ShenkoError::Protocol(p) => p.details["reason"].as_str().unwrap_or(&p.code).to_owned(), other => other.to_string() };
            let arguments = value.to_string();
            match call.name.as_str() {
                "remember" => {
                    let remember = argument::<Remember>(value)?;
                    let remember_text = text(remember.text)?;
                    if remember.knowledge_kind.as_ref().is_some_and(|kind| kind.trim().is_empty() || kind.len() > 64)
                        || remember.applicability.as_ref().is_some_and(|value| value.len() > 1024)
                        || remember.sources.len() > 16
                        || remember.sources.iter().any(|source| source.trim().is_empty() || source.len() > 512) {
                        return Err("remember 的 knowledge_kind、applicability 或 sources 超出范围".to_owned());
                    }
                    Ok(OutputAction::Remember {
                        text: remember_text,
                        supersedes_entry_id: remember.supersedes_entry_id,
                        knowledge_kind: remember.knowledge_kind,
                        applicability: remember.applicability,
                        sources: remember.sources,
                    })
                }
                "identity" => {
                    let req: IdentityToolInput = argument(value)?;
                    match req.op.unwrap_or(IdentityOp::Update) {
                        IdentityOp::Update => {
                            if req.target_revision.is_some() || req.limit.is_some() {
                                return Err("identity update 不接受 target_revision 或 limit".into());
                            }
                            let field = req.field.ok_or_else(|| "identity update 需要 field（name、soul 或 personality）".to_owned())?;
                            let val = req.value.ok_or_else(|| "identity update 需要 value".to_owned())?;
                            let change = match field.as_str() {
                                "name" => shenko_types::identity::IdentityChange::Name(val),
                                "soul" => shenko_types::identity::IdentityChange::Soul(val),
                                "personality" => shenko_types::identity::IdentityChange::Personality(val),
                                other => return Err(format!("未知的 identity 字段 {other:?}，仅支持 name、soul 或 personality")),
                            };
                            Ok(OutputAction::Identity { change })
                        }
                        IdentityOp::Inspect => {
                            if req.field.is_some() || req.value.is_some() || req.target_revision.is_some() || req.limit.is_some() {
                                return Err("identity inspect 不接受 field、value、target_revision 或 limit".into());
                            }
                            Ok(OutputAction::IdentityInspect { include_history: false, limit: None })
                        }
                        IdentityOp::History => {
                            if req.field.is_some() || req.value.is_some() || req.target_revision.is_some() {
                                return Err("identity history 只接受可选参数 limit".into());
                            }
                            if req.limit.is_some_and(|n| n == 0 || n > 50) {
                                return Err("identity history 的 limit 须在 1 到 50 之间".into());
                            }
                            Ok(OutputAction::IdentityInspect { include_history: true, limit: req.limit })
                        }
                        IdentityOp::Restore => {
                            if req.field.is_some() || req.value.is_some() || req.limit.is_some() {
                                return Err("identity restore 只接受 target_revision".into());
                            }
                            let target_revision = req.target_revision.filter(|r| *r >= 1)
                                .ok_or_else(|| "identity restore 需要 >= 1 的 target_revision".to_owned())?;
                            if let Ok(Some(agent_id)) = ctx.store.get_existing_agent_id()
                                && ctx.store.identity_at_revision(agent_id, target_revision).map_err(|e| e.to_string())?.is_none()
                            {
                                return Err(format!("找不到身份历史版本 revision {target_revision}，请先调用 identity {{\"op\":\"history\"}} 查看可用版本。"));
                            }
                            Ok(OutputAction::IdentityRestore { target_revision })
                        }
                    }
                }
                "dispose" => Ok(OutputAction::Dispose { spec: crate::authored_controls::parse_disposition(&arguments, call).map_err(diagnostic)? }),
                "obligation" => Ok(OutputAction::Obligation { spec: crate::authored_controls::parse_obligation(&arguments, call).map_err(diagnostic)? }),
                "obligation_terminal" => Ok(OutputAction::ObligationTerminal { change: crate::authored_controls::parse_obligation_terminal(&arguments, call).map_err(diagnostic)? }),
                "dialogue" => Ok(OutputAction::Dialogue { spec: crate::authored_controls::parse_dialogue(&arguments, call).map_err(diagnostic)? }),
                "participation" => {
                    let spec: ParticipationSpec = argument(value)?;
                    let original;
                    let event = match ctx.events.iter().find(|event| event.event_id == spec.event_id) {
                        Some(event) => event,
                        None if spec.state == ParticipationState::Listen => {
                            original = ctx.store.input_in_frozen_history(ctx.source, spec.event_id).map_err(|error| error.to_string())?
                                .ok_or("该来源事件不在本轮已封存的分支历史中")?;
                            &original
                        }
                        None => {
                            original = ctx.store.speak_input_in_frozen_history(ctx.source, &spec).map_err(|error| error.to_string())?
                                .ok_or("恢复发言需要收于当前只接收约定之后的新邀请")?;
                            &original
                        }
                    };
                    let target = spec.target(event).ok_or("来源不是可核实的入站会话发言")?;
                    let source = channels.channel_for_source(&event.source).ok_or("来源渠道未安装")?;
                    if source.channel_id() != target.channel || source.account_scope() != target.account || spec.reason.trim().is_empty() {
                        return Err("需要准确的来源账号、会话和决定原因".into());
                    }
                    Ok(OutputAction::Participation { spec, target: Some(target) })
                }
                "dnd" => Ok(OutputAction::Dnd { spec: crate::authored_controls::parse_dnd(&arguments, call).map_err(diagnostic)? }),
                "steer" => Ok(OutputAction::Steer { spec: crate::authored_controls::parse_steer(&arguments, call).map_err(diagnostic)? }),
                "policy" => Ok(OutputAction::Policy { spec: crate::authored_controls::parse_policy(&arguments, call).map_err(diagnostic)? }),
                "reconcile" => Ok(OutputAction::Reconcile { spec: crate::authored_controls::parse_reconcile(&arguments, call).map_err(diagnostic)? }),
                "task_cancel" => {
                    let spec: TaskCancelSpec = argument(value)?;
                    if spec.task_id == EntityId::nil() { return Err("取消需要真实的任务 ID".into()); }
                    if spec.reason.trim().is_empty() || spec.reason.len() > 600 { return Err("取消需要不超过 600 字的非空理由".into()); }
                    Ok(OutputAction::TaskCancel { spec })
                }
                "semantic_wait" => {
                    let wait_id = || wait.ok_or_else(|| "本轮没有活动的语义等待。如需开始等待，可用 action=\"start\" 并提供 condition、max_wait_secs（1 至 600 秒）。".to_owned());
                    let secs = |n: u64| if (1..=SemanticWait::MAX_WAIT_SECS).contains(&n) { Ok(n) } else { Err("等待时长须为 1 至 600 秒".to_owned()) };
                    let input: WaitToolInput = argument(value)?;
                    let (change, quiet) = match input.action {
                        WaitAction::Start => {
                            let condition = text(input.condition.ok_or_else(|| "semantic_wait start 需要 condition".to_owned())?)?;
                            let max_wait_secs = secs(input.max_wait_secs.ok_or_else(|| "semantic_wait start 需要 max_wait_secs（1 至 600）".to_owned())?)?;
                            if let Some(active_id) = wait {
                                if let Ok(Some(active)) = ctx.store.semantic_wait_by_id(active_id) {
                                    let remaining = (active.deadline_at - chrono::Utc::now()).num_seconds().max(0);
                                    let summary: String = active.condition.chars().take(80).collect();
                                    return Err(format!(
                                        "已有活动的语义等待（wait_id={}，截止 {} UTC，剩余约 {} 秒，条件：{}）。不能重复 start；请用 action=\"continue\" 继续当前等待，action=\"replace\"（需 condition、max_wait_secs、reason）更换条件，或 action=\"end\"（需 reason）结束它。",
                                        active.wait_id,
                                        active.deadline_at.format("%H:%M:%S"),
                                        remaining,
                                        summary,
                                    ));
                                }
                                return Err(format!(
                                    "已有活动的语义等待（wait_id={active_id}）；不能重复 start，请改用 action=\"continue\"、action=\"replace\"（需 condition、max_wait_secs、reason）或 action=\"end\"（需 reason）"
                                ));
                            }
                            (SemanticWaitChange::Start { condition, max_wait_secs, wake_filter: input.wake_filter }, input.quiet.unwrap_or(false))
                        }
                        WaitAction::Continue => {
                            if input.condition.is_some() || input.max_wait_secs.is_some() || input.reason.is_some() {
                                return Err("semantic_wait continue 只接受可选参数 quiet 和 wake_filter".into());
                            }
                            (SemanticWaitChange::Continue { wait_id: wait_id()?, wake_filter: input.wake_filter }, input.quiet.unwrap_or(false))
                        }
                        WaitAction::End => {
                            if input.condition.is_some() || input.max_wait_secs.is_some() || input.quiet.is_some() || input.wake_filter.is_some() {
                                return Err("semantic_wait end 只接受 reason".into());
                            }
                            let reason = text(input.reason.ok_or_else(|| "semantic_wait end 需要 reason".to_owned())?)?;
                            (SemanticWaitChange::End { wait_id: wait_id()?, reason }, false)
                        }
                        WaitAction::Replace => {
                            let condition = text(input.condition.ok_or_else(|| "semantic_wait replace 需要 condition".to_owned())?)?;
                            let max_wait_secs = secs(input.max_wait_secs.ok_or_else(|| "semantic_wait replace 需要 max_wait_secs（1 至 600）".to_owned())?)?;
                            let reason = text(input.reason.ok_or_else(|| "semantic_wait replace 需要 reason".to_owned())?)?;
                            (SemanticWaitChange::Replace { wait_id: wait_id()?, condition, max_wait_secs, reason, wake_filter: input.wake_filter }, input.quiet.unwrap_or(false))
                        }
                    };
                    Ok(OutputAction::SemanticWait { change, quiet })
                }
                _ => Err("无法解释此版本的主体工具".into()),
            }
        }
    }
}

pub(crate) fn unoffered_tool_hint(requested: &str, tools: &[OfferedTool], child_only: &[(String, u32)]) -> Option<String> {
    // 仅识别子能力的原名或带版本的供应商名称。错误的摘要不能成为调用授权。
    let mut matches = child_only.iter().filter(|(kind, version)| {
        if requested == kind { return true; }
        let name = shenko_types::tool::provider_tool_name("task", kind, *version);
        let Some((prefix, _)) = name.rsplit_once('_') else { return false; };
        requested.rsplit_once('_').is_some_and(|(base, digest)| base == prefix
            && (10..=16).contains(&digest.len()) && digest.bytes().all(|b| b.is_ascii_hexdigit()))
    });
    if let Some((kind, version)) = matches.next() && matches.next().is_none() {
        let delegate = tools.iter().find(|tool| matches!(&tool.executor,
            ToolExecutor::Native { kind, .. } if kind == crate::model_child::MODEL_CHILD_KIND));
        let grant = json!({"kind":kind, "definition_version":version});
        return Some(match delegate {
            Some(tool) => format!("`{kind}` 仅供子任务使用。请用 `{}` 委派 model.child，并在 tools 中加入 {grant}。", tool.name),
            None => format!("`{kind}` 仅供子任务使用。本轮未提供 model.child，委派时需在 tools 中加入 {grant}。"),
        });
    }
    None
}

pub fn parse(step_id: EntityId, raw_ref: ObjectRef, content: &str, outcome: &shenko_types::subject::SubjectModelOutcome,
    tools: &[OfferedTool], ctx: &DecisionContext<'_>, require_end: bool) -> Result<ParsedOutput, ShenkoError> {
    if raw_ref != outcome.result_ref || raw_ref.bytes != content.len() as u64 || Digest::blake3(content.as_bytes()) != raw_ref.digest {
        return Err(ShenkoError::conflict("visible model content differs from the recorded result"));
    }
    // The sealed output-end contract is protocol-independent: the same
    // standalone `[end]` line closes a native-tool result, so a provider that
    // stops mid-identifier cannot pass a truncated turn off as complete. A call
    // that arrived after the text proves the same.
    let visible = if require_end { shenko_types::output::require_turn_end(content, !outcome.tool_calls.is_empty())? } else { content.to_owned() };
    let mut seen = HashSet::new();
    let mut controls = Vec::new();
    let mut conversations = HashSet::new();
    // 一轮结果只承载一项身份修订、一项语义等待决定；义务终止和取消按目标去重。
    let mut identity_decided = false;
    let mut wait_decided = false;
    let mut cancelled = HashSet::new();
    let mut obligation_terminals = HashSet::new();
    for call in &outcome.tool_calls {
        if call.id.trim().is_empty() || !seen.insert(&call.id) {
            return Err(ProtocolError::new("CONTROL_PROTOCOL_INVALID", ErrorScope::Request, RetryStrategy::NewRevision)
                .with_details(json!({"reason":"工具调用缺少唯一的原始 ID，本轮没有执行任何动作。", "tool_call_id":call.id})).into());
        }
        let decoded = crate::tool_lookup::resolve_offered_tool(tools, &call.name)
            .map_err(|error| {
                let mut reason = error.to_string();
                if let Some(hint) = unoffered_tool_hint(&call.name, tools, ctx.child_only) {
                    reason.push_str(&hint);
                }
                reason
            })
            .and_then(|tool| decode(call, tool, ctx));
        let action = match decoded {
            Ok(action) => {
                // 这些重复会使两个 action ID 指向同一不可同时成立的目标。必须作为可恢复的
                // 协议错误拒绝整个结果，不能降级为单项 ToolError 后再让 Store 以 Conflict 卡住。
                if matches!(&action, OutputAction::Identity { .. } | OutputAction::IdentityRestore { .. }) {
                    if identity_decided {
                        return Err(ProtocolError::new("CONTROL_PROTOCOL_INVALID", ErrorScope::Request, RetryStrategy::NewRevision)
                            .with_details(json!({"reason":"本轮已经提交了一项身份修订或恢复。", "tool_call_id":call.id})).into());
                    }
                    identity_decided = true;
                }
                if let OutputAction::ObligationTerminal { change } = &action
                    && !obligation_terminals.insert(change.obligation_id) {
                    return Err(ProtocolError::new("CONTROL_PROTOCOL_INVALID", ErrorScope::Request, RetryStrategy::NewRevision)
                        .with_details(json!({"reason":"本轮已经对同一义务提交了终止决定。", "tool_call_id":call.id,
                            "obligation_id":change.obligation_id})).into());
                }
                match action {
                    OutputAction::Obligation { ref spec }
                        if let Some(origin) = spec.origin_event_id
                            && !ctx.events.iter().any(|event| event.event_id == origin)
                            && !ctx.store.obligation_origin_in_history(ctx.source, origin)? =>
                        OutputAction::ToolError { reason: format!("origin_event_id {origin} 不在本轮或本分支已封存历史中。请使用真实事件 ID 或省略此字段。") },
                    OutputAction::Participation { target: Some(target), .. }
                        if !conversations.insert((target.channel.clone(), target.account.clone(), target.tenant.clone(), target.kind.clone(), target.id.clone())) =>
                        OutputAction::ToolError { reason: "本轮已为同一会话提交了参与决定".to_owned() },
                    OutputAction::SemanticWait { .. } if wait_decided =>
                        OutputAction::ToolError { reason: "本轮已经提交了一项语义等待决定".to_owned() },
                    OutputAction::TaskCancel { spec } if !cancelled.insert(spec.task_id) =>
                        OutputAction::ToolError { reason: "本轮已经对同一任务提交了取消".to_owned() },
                    action => {
                        if let OutputAction::SemanticWait { .. } = &action {
                            wait_decided = true;
                        }
                        action
                    }
                }
            }
            Err(reason) => OutputAction::ToolError { reason },
        };
        controls.push(OutputControl { action_id: call.action_id(outcome.request_id), spans: Vec::new(), tool_call: Some(call.clone()), action });
    }
    Ok(ParsedOutput { direct_input_ids: Vec::new(), schema_version: 6, step_id, raw_ref, text: visible, controls })
}
