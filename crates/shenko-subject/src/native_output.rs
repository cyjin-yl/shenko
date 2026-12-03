//! 原生工具目录和 S1 解码。网页直接取得 provider 的可见正文。
use crate::{NativeChildService, loop_runner::SubjectLoopState};
use serde::Deserialize;
use serde_json::{Value, json};
use shenko_types::{
    channel::ChannelRegistry,
    error::{ErrorScope, ProtocolError, RetryStrategy, ShenkoError},
    ids::EntityId, object::{Digest, ObjectRef}, output::*,
    subject::{ObligationTerminalChange, SemanticWait, SemanticWaitChange},
    task::NativeTaskDefinition, tool::{OfferedTool, ToolExecutor, parameters_for, provider_tool_name},
};
use std::collections::HashSet;

pub const CONTRACT: &str = "网页对话直接读到你的可见正文（content）。把回复和 Markdown 原样写在正文里。需要发送到外部渠道或采取其他动作时，从本次请求的工具表选择工具并提供结构化参数。一轮可以调用多个独立工具，随后按调用 ID 读取各自回执，再决定是否继续调用或回答。待执行、效果未知和已送达各有自己的回执。本轮运行记录由运行时附在历史之后。里面的认知卡片、引用和事件保留各自的来源与权限。通过 dispose 标明你怎样处理了本轮列出的输入。";

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct Text { text: String }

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
}

#[derive(Deserialize, schemars::JsonSchema)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Wait {
    Start { condition: String, max_wait_secs: u64 },
    Continue,
    End { reason: String },
    Replace { condition: String, max_wait_secs: u64, reason: String },
}

fn subject_tool<T: schemars::JsonSchema>(name: &str, description: &str, artifact: &Digest) -> OfferedTool {
    OfferedTool { name: name.into(), description: description.into(), parameters: parameters_for::<T>(),
        executor: ToolExecutor::Subject { artifact: artifact.clone() } }
}

pub(super) fn catalog(state: &SubjectLoopState) -> Result<Vec<OfferedTool>, ShenkoError> {
    let artifact = shenko_kernel::native_artifact::native_artifact_digest().map_err(|e| ShenkoError::storage(e.to_string()))?;
    let mut tools = vec![
        subject_tool::<Text>("remember", "保存一条个人记忆。", &artifact),
        subject_tool::<DispositionSpec>("dispose", "按本轮 event_id 处置输入。deferred、delegated、ignored 必须给 reason；设置 priority 时须给 review_after。", &artifact),
        subject_tool::<ObligationSpec>("obligation", "记下要持续跟进的义务，可绑定本轮输入。", &artifact),
        subject_tool::<ObligationTerminalChange>("obligation_terminal", "完成或取消本轮展示的义务，并说明原因。", &artifact),
        subject_tool::<DialogueSpec>("dialogue", "向正在运行的子任务发送消息。", &artifact),
        subject_tool::<ParticipationSpec>("participation", "依据本轮发言，记录自己在该会话的参与约定。listen 停止对外发送，继续接收；speak 根据新的邀请恢复。约定跨轮有效，持续到新的决定。请求安静时，保持安静本身就可以是完整的回应。", &artifact),
        subject_tool::<AttentionSpec>("dnd", "调整关注状态。关闭时须指定来源和复查时间。", &artifact),
        subject_tool::<SteerSpec>("steer", "采用本轮已接纳的实时插入。", &artifact),
        subject_tool::<PolicySpec>("policy", "记录对运行政策的请求。", &artifact),
        subject_tool::<ReconcileSpec>("reconcile", "基于本轮列出的收据接受一项仍未知的外部效果。", &artifact),
        subject_tool::<Wait>("semantic_wait", "开始、继续、结束或替换语义等待。最长 600 秒，继续和替换都不能延长原截止时间。", &artifact),
    ];
    if state.identity.is_some() {
        tools.push(subject_tool::<shenko_types::identity::IdentityChange>("identity", "修订自己的名字、灵魂或性格。", &artifact));
    }
    for channel in state.channels.plugins() {
        let audiences: Vec<_> = channel.kinds().iter().map(|kind| kind.tag).collect();
        if audiences.is_empty() { continue; }
        let mut parameters = parameters_for::<Reply>();
        parameters["properties"]["audience"]["enum"] = json!(audiences);
        let capabilities = channel.capabilities_current().map_err(|e| ShenkoError::conflict(e.to_string()))?;
        if !capabilities.message_reference {
            parameters["properties"].as_object_mut().expect("Reply 是对象").remove("reply_to_message_id");
        }
        let channel_id = channel.channel_id();
        let account = channel.account_scope();
        tools.push(OfferedTool { name: provider_tool_name("send", &format!("{channel_id}_{account}"), 1),
            description: format!("通过 {channel_id} 账号 {account} 发送消息。id 为目标会话的原始标识，audience 为受众类型。"),
            parameters, executor: ToolExecutor::channel(&channel, &artifact).map_err(ShenkoError::conflict)? });
    }
    if let Ok(registry) = state.plugin_context.try_service::<NativeChildService>() { tools.extend(registry.offered_tools(None)); }
    tools.sort_by(|a,b| a.name.cmp(&b.name));
    if tools.windows(2).any(|pair| pair[0].name == pair[1].name) { return Err(ShenkoError::conflict("duplicate offered provider tool name")); }
    Ok(tools)
}

fn argument<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|e| e.to_string())
}

fn decode(call: &ProviderToolCall, tool: &OfferedTool, channels: &ChannelRegistry, wait: Option<EntityId>, events: &[shenko_types::inbox::InboxEvent]) -> Result<OutputAction, String> {
    let value = tool.arguments(&call.arguments)?;
    match &tool.executor {
        ToolExecutor::Channel { channel, account, artifact, .. } => {
            let reply: Reply = argument(value)?;
            if reply.text.trim().is_empty() || reply.id.trim().is_empty() { return Err("消息和会话标识必须非空".into()); }
            let handle = channels.plugins().into_iter().find(|handle| handle.channel_id()==channel && handle.account_scope()==*account)
                .ok_or("本轮封存的渠道或账号已不可用")?;
            let installed = shenko_kernel::native_artifact::native_artifact_digest().map_err(|e| e.to_string())?;
            if &installed != artifact || ToolExecutor::channel(&handle, &installed)? != tool.executor { return Err("渠道实现与本轮封存身份不一致".into()); }
            let target = handle.resolve_reply(&reply.audience, &reply.id).map_err(|e| e.to_string())?.ok_or("渠道无法解析此目标")?;
            if target.channel != *channel || target.account != *account { return Err("渠道返回了另一个账号或通道".into()); }
            if target.kind != reply.audience || target.id != reply.id {
                return Err(format!("请使用渠道的原始会话标识 {}", target.id));
            }
            let target = if tool.parameters["properties"].get("reply_to_message_id").is_some() {
                if reply.reply_to_message_id.as_ref().is_some_and(|id| id.trim().is_empty()) { return Err("原消息 ID 不能为空".into()); }
                target.with_message_reference(reply.reply_to_message_id)
            } else { target };
            Ok(OutputAction::Reply { target, text: reply.text })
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
            match call.name.as_str() {
                "remember" => Ok(OutputAction::Remember { text: text(argument::<Text>(value)?.text)? }),
                "identity" => Ok(OutputAction::Identity { change: argument(value)? }),
                "dispose" => Ok(OutputAction::Dispose { spec: crate::authored_controls::parse_disposition(&call.arguments, call).map_err(diagnostic)? }),
                "obligation" => Ok(OutputAction::Obligation { spec: crate::authored_controls::parse_obligation(&call.arguments, call).map_err(diagnostic)? }),
                "obligation_terminal" => Ok(OutputAction::ObligationTerminal { change: crate::authored_controls::parse_obligation_terminal(&call.arguments, call).map_err(diagnostic)? }),
                "dialogue" => Ok(OutputAction::Dialogue { spec: crate::authored_controls::parse_dialogue(&call.arguments, call).map_err(diagnostic)? }),
                "participation" => {
                    let spec: ParticipationSpec = argument(value)?;
                    let target = spec.target(events).ok_or("此 event_id 没有本轮可核实的入站会话")?;
                    let event = events.iter().find(|event| event.event_id == spec.event_id).expect("target checked this event");
                    let source = channels.channel_for_source(&event.source).ok_or("来源渠道未安装")?;
                    if source.channel_id() != target.channel || source.account_scope() != target.account || spec.reason.trim().is_empty() {
                        return Err("需要准确的来源账号、会话和决定原因".into());
                    }
                    Ok(OutputAction::Participation { spec })
                }
                "dnd" => Ok(OutputAction::Dnd { spec: crate::authored_controls::parse_dnd(&call.arguments, call).map_err(diagnostic)? }),
                "steer" => Ok(OutputAction::Steer { spec: crate::authored_controls::parse_steer(&call.arguments, call).map_err(diagnostic)? }),
                "policy" => Ok(OutputAction::Policy { spec: crate::authored_controls::parse_policy(&call.arguments, call).map_err(diagnostic)? }),
                "reconcile" => Ok(OutputAction::Reconcile { spec: crate::authored_controls::parse_reconcile(&call.arguments, call).map_err(diagnostic)? }),
                "semantic_wait" => {
                    let wait_id = || wait.ok_or_else(|| "本轮没有活动的语义等待".to_owned());
                    let secs = |n: u64| if (1..=SemanticWait::MAX_WAIT_SECS).contains(&n) { Ok(n) } else { Err("等待时长须为 1 至 600 秒".to_owned()) };
                    let change = match argument(value)? {
                        Wait::Start { condition, max_wait_secs } if wait.is_none() => SemanticWaitChange::Start { condition:text(condition)?, max_wait_secs:secs(max_wait_secs)? },
                        Wait::Start { .. } => return Err("已有活动的语义等待".into()),
                        Wait::Continue => SemanticWaitChange::Continue { wait_id: wait_id()? },
                        Wait::End { reason } => SemanticWaitChange::End { wait_id:wait_id()?, reason:text(reason)? },
                        Wait::Replace { condition, max_wait_secs, reason } => SemanticWaitChange::Replace { wait_id:wait_id()?, condition:text(condition)?, max_wait_secs:secs(max_wait_secs)?, reason:text(reason)? },
                    };
                    Ok(OutputAction::SemanticWait { change })
                }
                _ => Err("无法解释此版本的主体工具".into()),
            }
        }
    }
}

pub(super) fn parse(step_id: EntityId, raw_ref: ObjectRef, content: &str, outcome: &shenko_types::subject::SubjectModelOutcome,
    tools: &[OfferedTool], channels: &ChannelRegistry, wait: Option<EntityId>, events: &[shenko_types::inbox::InboxEvent]) -> Result<ParsedOutput, ShenkoError> {
    if raw_ref != outcome.result_ref || raw_ref.bytes != content.len() as u64 || Digest::blake3(content.as_bytes()) != raw_ref.digest {
        return Err(ShenkoError::conflict("visible model content differs from the recorded result"));
    }
    let mut seen = HashSet::new();
    let mut controls = Vec::new();
    for call in &outcome.tool_calls {
        if call.id.trim().is_empty() || !seen.insert(&call.id) {
            return Err(ProtocolError::new("CONTROL_PROTOCOL_INVALID", ErrorScope::Request, RetryStrategy::NewRevision)
                .with_details(json!({"reason":"工具调用缺少唯一的原始 ID，本轮没有执行任何动作。", "tool_call_id":call.id})).into());
        }
        let action = tools.iter().find(|tool| tool.name == call.name).ok_or_else(|| "该工具未在本请求中提供".to_owned())
            .and_then(|tool| decode(call, tool, channels, wait, events)).unwrap_or_else(|reason| OutputAction::ToolError { reason });
        controls.push(OutputControl { action_id: call.action_id(outcome.request_id), spans: Vec::new(), tool_call: Some(call.clone()), action });
    }
    Ok(ParsedOutput { direct_input_ids: Vec::new(), schema_version: 6, step_id, raw_ref, text: content.to_owned(), controls })
}
