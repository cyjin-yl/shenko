//! The calls one model child step makes, decoded from the provider's own tool
//! channel against the declarations sealed with that step.
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_broker::request::{InferenceMessage, InferencePart};
use shenko_types::{
    object::Digest,
    output::{ModelChildSpec, ProviderToolCall},
    tool::{OfferedTool, ToolExecutor, parameters_for},
};

pub(crate) const ASK: &str = "ask";
pub(crate) const REPORT: &str = "report";
pub(crate) const REPLY: &str = "reply";
pub(crate) const TELL: &str = "tell";
pub(crate) const WAIT: &str = "wait";

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Ask {
    question: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Report {
    message: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Reply {
    text: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Tell {
    /// 同伴的名字。
    to: String,
    message: String,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Wait {
    /// 你在等什么。
    waiting_for: String,
}

/// The child's own actions. Registered handlers are added by the runtime.
pub(crate) fn own_tools(may_reply: bool, in_team: bool) -> anyhow::Result<Vec<OfferedTool>> {
    let artifact = shenko_kernel::native_artifact::native_artifact_digest()?;
    let tool = |name: &str, description: &str, parameters: Value| OfferedTool {
        name: name.into(),
        description: description.into(),
        parameters,
        executor: ToolExecutor::Subject { artifact: artifact.clone() },
    };
    let mut tools = vec![
        tool(ASK, "向 owner 提一个必须由对方决定的问题。本轮运行随之结束，回答会作为同一讨论的下一条用户消息交回给你。", parameters_for::<Ask>()),
        tool(REPORT, "在途中向 owner 报告观察、能力缺口或方案。它不是最终结果，运行会继续。", parameters_for::<Report>()),
    ];
    if may_reply {
        tools.push(tool(REPLY, "向授权固定的那个会话直接发送一条消息。你不能选择或改投目标。", parameters_for::<Reply>()));
    }
    if in_team {
        tools.push(tool(TELL, "给团队里的一个同伴发消息。", parameters_for::<Tell>()));
        tools.push(tool(WAIT, "等同伴的消息，最多 600 秒，不占推理资源。收到消息、或同伴都已结束，会提前继续。", parameters_for::<Wait>()));
    }
    Ok(tools)
}

/// One message the child addressed to a team peer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelChildTell {
    pub to: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ModelChildSubjectTurn {
    Question { message: String },
    Message { message: String },
}

/// One call of a registered native handler.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelChildToolCall {
    /// The child's stable call identity (derived, so a restart repeats it).
    pub call_id: String,
    pub kind: String,
    pub definition_version: u32,
    pub input: Value,
}

/// One reply the child was granted to send. The destination is NOT chosen by
/// the child: the grant names the single target.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelChildReply {
    pub body: String,
}

/// One provider call as the model made it, and what it turned into.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ModelChildCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
    pub action: ModelChildAction,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ModelChildAction {
    /// The `index`-th entry of the record's `tool_calls`.
    Tool { index: usize },
    Ask,
    Report,
    Reply,
    /// The `index`-th entry of the record's `tells`.
    Tell { index: usize },
    Wait,
    /// Nothing was executed; the model reads why.
    Rejected { reason: String },
}

/// What one model output asked for.
#[derive(Default)]
pub(crate) struct DecodedCalls {
    pub calls: Vec<ModelChildCall>,
    pub tool_calls: Vec<ModelChildToolCall>,
    pub reply: Option<ModelChildReply>,
    pub question: Option<String>,
    pub tells: Vec<ModelChildTell>,
    pub subject_turns: Vec<ModelChildSubjectTurn>,
    pub wait: Option<String>,
}

/// Decode every call on its own: one refused call says why and leaves the
/// others in force. `scope` prefixes the derived identity of a handler call.
pub(crate) fn decode(calls: &[ProviderToolCall], offered: &[OfferedTool], scope: &str) -> DecodedCalls {
    let mut decoded = DecodedCalls::default();
    for call in calls {
        let original = if call.arguments.trim().is_empty() { "{}" } else { &call.arguments };
        // A provider replays only object arguments; the reason quotes the rest.
        let arguments = serde_json::from_str::<Value>(original)
            .ok()
            .filter(Value::is_object)
            .unwrap_or_else(|| json!({}));
        let action = decoded
            .admit(&call.name, original, offered, scope)
            .unwrap_or_else(|reason| ModelChildAction::Rejected { reason });
        decoded.calls.push(ModelChildCall { id: call.id.clone(), name: call.name.clone(), arguments, action });
    }
    decoded
}

fn argument<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, String> {
    serde_json::from_value(value).map_err(|error| error.to_string())
}

fn text(value: String, field: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() { Err(format!("{field} 不能为空")) } else { Ok(value.to_owned()) }
}

impl DecodedCalls {
    fn admit(&mut self, name: &str, original: &str, offered: &[OfferedTool], scope: &str) -> Result<ModelChildAction, String> {
        let tool = offered
            .iter()
            .find(|tool| tool.name == name)
            .ok_or_else(|| format!("本次请求没有名为 {name} 的工具"))?;
        let value = tool.arguments(original).map_err(|error| {
            let quoted: String = original.chars().take(400).collect();
            format!("参数不符合 {name} 的要求：{error}。收到的参数：{quoted}")
        })?;
        if let ToolExecutor::Native { kind, definition_version, .. } = &tool.executor {
            let input = Digest::blake3(value.to_string().as_bytes());
            let index = self.tool_calls.len();
            self.tool_calls.push(ModelChildToolCall {
                call_id: format!("{scope}.call{index}.{}", &input.hex()[..16]),
                kind: kind.clone(),
                definition_version: *definition_version,
                input: value,
            });
            return Ok(ModelChildAction::Tool { index });
        }
        let once = |taken: bool| if taken { Err(format!("{name} 每一步只能用一次")) } else { Ok(()) };
        match name {
            ASK => {
                once(self.question.is_some())?;
                let message = text(argument::<Ask>(value)?.question, "question")?;
                self.question = Some(message.clone());
                self.subject_turns.push(ModelChildSubjectTurn::Question { message });
                Ok(ModelChildAction::Ask)
            }
            REPORT => {
                let message = text(argument::<Report>(value)?.message, "message")?;
                self.subject_turns.push(ModelChildSubjectTurn::Message { message });
                Ok(ModelChildAction::Report)
            }
            REPLY => {
                once(self.reply.is_some())?;
                let body = text(argument::<Reply>(value)?.text, "text")?;
                self.reply = Some(ModelChildReply { body });
                Ok(ModelChildAction::Reply)
            }
            TELL => {
                let tell: Tell = argument(value)?;
                if !ModelChildSpec::valid_label(&tell.to) {
                    return Err("to 须是同伴的名字".into());
                }
                let index = self.tells.len();
                self.tells.push(ModelChildTell { to: tell.to, message: text(tell.message, "message")? });
                Ok(ModelChildAction::Tell { index })
            }
            WAIT => {
                once(self.wait.is_some())?;
                self.wait = Some(argument::<Wait>(value)?.waiting_for.trim().to_owned());
                Ok(ModelChildAction::Wait)
            }
            _ => Err(format!("{name} 没有对应的动作")),
        }
    }
}

/// The result message that answers one call.
pub(crate) fn answer(call: &ModelChildCall, content: String, is_error: bool) -> InferenceMessage {
    InferenceMessage {
        role: "tool".into(),
        parts: vec![InferencePart::ToolResult {
            tool_call_id: call.id.clone(),
            tool_name: call.name.clone(),
            content,
            is_error,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_call_is_decoded_on_its_own() -> anyhow::Result<()> {
        let offered = own_tools(false, true)?;
        let call = |id: &str, name: &str, arguments: &str| ProviderToolCall {
            id: id.into(), name: name.into(), arguments: arguments.into(),
        };
        let decoded = decode(&[
            call("a", TELL, r#"{"to":"lin","message":"看过了"}"#),
            call("b", REPLY, r#"{"text":"没有授权"}"#),
            call("c", TELL, "{\"to\":"),
            call("d", ASK, r#"{"question":"用哪份数据？"}"#),
            call("e", ASK, r#"{"question":"再问一次"}"#),
        ], &offered, "task:step0");
        assert_eq!(decoded.tells, [ModelChildTell { to: "lin".into(), message: "看过了".into() }]);
        assert_eq!(decoded.question.as_deref(), Some("用哪份数据？"));
        assert!(decoded.reply.is_none());
        let actions: Vec<_> = decoded.calls.iter().map(|call| &call.action).collect();
        assert!(matches!(actions[..], [
            ModelChildAction::Tell { index: 0 },
            ModelChildAction::Rejected { .. },
            ModelChildAction::Rejected { .. },
            ModelChildAction::Ask,
            ModelChildAction::Rejected { .. },
        ]), "{actions:?}");
        assert_eq!(decoded.calls[2].arguments, json!({}), "a provider only accepts object arguments back");
        Ok(())
    }
}
