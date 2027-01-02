//! S1 与其输入、模型原始调用及即将执行的意图使用同一套身份。
use std::collections::{HashMap, HashSet};
use serde::Deserialize;
use serde_json::Value;
use shenko_types::{error::ShenkoError, ids::EntityId, object::Digest,
    output::OutputAction, subject::{StepDecision, SubjectModelOutcome}, tool::{OfferedTool, ToolExecutor}};
use crate::Store;

#[derive(Deserialize)]
pub(crate) struct NativePlan {
    #[serde(default)]
    events: Vec<shenko_types::inbox::InboxEvent>,
    #[serde(default)]
    direct_input_ids: Vec<EntityId>,
    #[serde(default)]
    semantic_wait: Option<shenko_types::subject::SemanticWait>,
    pub(crate) offered_tools: Vec<OfferedTool>,
    payload: WireTools,
    context: NativeContext,
}
#[derive(Deserialize)]
struct WireTools { tools: Vec<Value> }
#[derive(Deserialize)]
struct NativeContext {
    source: crate::raw_session::SubjectContextRef,
    /// 这份 S0 向模型说明过的可见输出结束约定；旧封存没有该字段。
    #[serde(default)]
    payload_layout: Option<NativePayloadLayout>,
}
#[derive(Deserialize)]
struct NativePayloadLayout { #[serde(default)] require_output_end: bool }

impl Store {
    pub(crate) fn native_plan(&self, decision: &StepDecision) -> Result<NativePlan, ShenkoError> {
        let bytes = self.obligation_object_bytes(&decision.input_plan_ref)
            .map_err(|error| ShenkoError::storage(error.to_string()))?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// 按已提交的直接发布意图取回 S0 选定的渠道。
    pub fn publication_executor(&self, id: EntityId) -> Result<Option<ToolExecutor>, ShenkoError> {
        let task = self.external_task(id).map_err(|e| ShenkoError::storage(e.to_string()))?;
        if task.memos.contains_key("publication_parent_task_id") { return Ok(None); }
        let bytes = self.obligation_object_bytes(&task.input_ref).map_err(|e| ShenkoError::storage(e.to_string()))?;
        let decision: StepDecision = serde_json::from_slice(&bytes)?;
        if decision.output.schema_version != 6 { return Ok(None); }
        let plan = self.native_plan(&decision)?;
        let name = decision.output.controls.iter().find(|c| c.action_id == id && matches!(c.action, OutputAction::Reply { .. } | OutputAction::ChannelOp { .. }))
            .and_then(|c| c.tool_call.as_ref()).map(|c| &c.name);
        plan.offered_tools.into_iter().find(|tool| Some(&tool.name) == name && matches!(tool.executor, ToolExecutor::Channel { .. }))
            .map(|tool| Some(tool.executor)).ok_or_else(|| ShenkoError::conflict("publication is missing its frozen channel"))
    }

    pub(crate) fn validate_native_controls(&self, tx: &rusqlite::Transaction<'_>, decision: &StepDecision, outcome: &SubjectModelOutcome) -> Result<(), ShenkoError> {
        let plan = self.native_plan(decision)?;
        let output = &decision.output;
        let catalog: HashMap<_, _> = plan.offered_tools.iter().map(|tool| (tool.name.as_str(), tool)).collect();
        let invalid = || ShenkoError::conflict("native decision differs from sealed request, provider calls or resulting intents");
        if outcome.schema_version != 3 || outcome.result_ref != output.raw_ref
            || output.direct_input_ids != plan.direct_input_ids || output.controls.len() != outcome.tool_calls.len()
            || catalog.len() != plan.offered_tools.len()
            || !plan.offered_tools.iter().map(OfferedTool::declaration).eq(plan.payload.tools) { return Err(invalid()); }
        // 原始引用指向 provider 的完整响应；可见正文按本轮是否要求结束行剥离独立 [end]。
        let raw = self.obligation_object_bytes(&output.raw_ref).map_err(|error| ShenkoError::storage(error.to_string()))?;
        let raw = String::from_utf8(raw).map_err(|_| invalid())?;
        let require_end = plan.context.payload_layout.as_ref().is_some_and(|layout| layout.require_output_end);
        let visible = shenko_types::output::extract_native_visible_text(&raw, !outcome.tool_calls.is_empty(), require_end)
            .map_err(|_| invalid())?;
        if output.text != visible { return Err(invalid()); }
        let mut seen = HashSet::new();
        let mut delegates = HashSet::new();
        let mut publications = HashSet::new();
        let mut memories = HashSet::new();
        let mut participation = HashSet::new();
        for (control, call) in output.controls.iter().zip(&outcome.tool_calls) {
            let id = control.action_id;
            if control.tool_call.as_ref() != Some(call) || call.id.trim().is_empty() || !seen.insert(id)
                || id != call.action_id(outcome.request_id) || !control.spans.is_empty() { return Err(invalid()); }
            if let OutputAction::ToolError { reason } = &control.action {
                if reason.trim().is_empty() { return Err(invalid()); }
                continue;
            }
            let tool = shenko_types::tool::resolve_tool(&plan.offered_tools, &call.name).map_err(|_| invalid())?;
            let args = tool.arguments(&call.arguments).map_err(|_| invalid())?;
            match (&tool.executor, &control.action) {
                (ToolExecutor::Native { kind, definition_version, .. }, OutputAction::Delegate { definition: Some(def), .. })
                    if def.kind == *kind && def.definition_version == *definition_version && def.input == args => {
                    let i = decision.delegated_task_intents.iter().find(|i| i.intent_id == id).ok_or_else(invalid)?;
                    if i.definition.as_ref().is_none_or(|d| d.kind != def.kind || d.definition_version != def.definition_version || d.input != def.input) { return Err(invalid()); }
                    delegates.insert(id);
                }
                (ToolExecutor::Native { kind, .. }, OutputAction::DelegateModel { spec }) if kind == crate::external::MODEL_CHILD_KIND
                    && serde_json::from_value::<shenko_types::output::ModelChildSpec>(args.clone())? == **spec => { delegates.insert(id); }
                (ToolExecutor::Channel { channel, account, .. }, OutputAction::Reply { target, text })
                    if target.channel == *channel && target.account == *account && args["text"].as_str() == Some(text)
                    && args["audience"].as_str() == Some(target.kind.as_str()) && args["id"].as_str() == Some(target.id.as_str())
                    && args["reply_to_message_id"].as_str() == target.reply_to_message_id.as_deref()
                    && args["image"].as_str() == target.image.as_deref()
                    && args["mention_all"].as_bool().unwrap_or(false) == target.mention_all
                    && (target.schema_version == shenko_types::output::STRUCTURED_PUBLICATION_TARGET_VERSION)
                        == (tool.parameters["properties"].get("reply_to_message_id").is_some()
                            || target.image.is_some()
                            || target.mention_all)
                    && decision.publication_intents.iter().any(|i| i.intent_id == id && i.target == *target && i.content == *text && i.reply_grant_id.is_none()) => { publications.insert(id); }
                (ToolExecutor::Channel { channel, account, .. }, OutputAction::ChannelOp { target, operation, params })
                    if target.channel == *channel && target.account == *account
                    && args["operation"].as_str() == Some(operation)
                    && args.get("params") == Some(params)
                    && decision.publication_intents.iter().any(|i| i.intent_id == id && i.target == *target
                        && i.content == shenko_types::channel::channel_operation_content(operation, params)
                        && i.reply_grant_id.is_none()) => { publications.insert(id); }
                (ToolExecutor::Subject { .. }, OutputAction::Remember { text, supersedes_entry_id, knowledge_kind, applicability, sources, page })
                    if call.name == "remember" => {
                    // 原始参数必须原样解码成已封存的动作：显式 null、缺省和字节都保留。
                    let mut candidate = serde_json::Map::new();
                    candidate.insert("kind".into(), "remember".into());
                    candidate.extend(args.as_object().into_iter().flatten().map(|(key, value)| (key.clone(), value.clone())));
                    let decoded: OutputAction = serde_json::from_value(Value::Object(candidate)).map_err(|_| invalid())?;
                    if serde_json::to_value(decoded)? != serde_json::to_value(&control.action)?
                        || !decision.memory_intents.iter().any(|i| i.intent_id == id
                            && i.content_ref.as_ref().is_some_and(|r| r.digest == Digest::blake3(text.as_bytes()))
                            && i.supersedes_entry_id == *supersedes_entry_id && i.knowledge_kind == *knowledge_kind
                            && i.applicability == *applicability && i.sources == *sources && i.page == *page) { return Err(invalid()); }
                    memories.insert(id);
                }
                (ToolExecutor::Subject { .. }, OutputAction::Participation { spec, target }) => {
                    let source = match plan.events.iter().find(|event| event.event_id == spec.event_id) {
                        Some(event) => spec.target(event),
                        None if target.is_some() && spec.state == shenko_types::output::ParticipationState::Listen =>
                            Self::input_in_frozen_history_on(tx, &plan.context.source, spec.event_id)?.as_ref().and_then(|event| spec.target(event)),
                        None if target.is_some() =>
                            Self::speak_input_in_frozen_history_on(tx, &plan.context.source, spec)?.as_ref().and_then(|event| spec.target(event)),
                        None => None,
                    };
                    let source = source.ok_or_else(invalid)?;
                    if target.as_ref().is_some_and(|target| target != &source) { return Err(invalid()); }
                    if call.name != "participation" || spec.reason.trim().is_empty() || serde_json::from_value::<shenko_types::output::ParticipationSpec>(args)? != *spec
                        || !participation.insert(serde_json::to_string(&source)?)
                        || !decision.policy_intents.iter().any(|p| p.intent_id == id && matches!(&p.kind,
                            shenko_types::subject::PolicyKind::Participation { spec: recorded, target: t } if recorded == spec && t == &source)) { return Err(invalid()); }
                }
                (ToolExecutor::Subject { .. }, OutputAction::Identity { change })
                    if call.name == "identity" => {
                    let obj = args.as_object().ok_or_else(invalid)?;
                    let op_ok = match obj.get("op") {
                        None | Some(Value::Null) => true,
                        Some(v) => v.as_str() == Some("update"),
                    };
                    if !op_ok
                        || obj.get("target_revision").is_some_and(|v| !v.is_null())
                        || obj.get("limit").is_some_and(|v| !v.is_null())
                    {
                        return Err(invalid());
                    }
                    let field = obj.get("field").and_then(Value::as_str).ok_or_else(invalid)?;
                    let value = obj.get("value").and_then(Value::as_str).ok_or_else(invalid)?;
                    let decoded = match field {
                        "name" => shenko_types::identity::IdentityChange::Name(value.to_owned()),
                        "soul" => shenko_types::identity::IdentityChange::Soul(value.to_owned()),
                        "personality" => shenko_types::identity::IdentityChange::Personality(value.to_owned()),
                        _ => return Err(invalid()),
                    };
                    if &decoded != change { return Err(invalid()); }
                }
                (ToolExecutor::Subject { .. }, OutputAction::IdentityInspect { include_history, limit })
                    if call.name == "identity" => {
                    let obj = args.as_object().ok_or_else(invalid)?;
                    let expected_op = if *include_history { "history" } else { "inspect" };
                    if obj.get("op").and_then(Value::as_str) != Some(expected_op)
                        || obj.get("field").is_some_and(|v| !v.is_null())
                        || obj.get("value").is_some_and(|v| !v.is_null())
                        || obj.get("target_revision").is_some_and(|v| !v.is_null())
                    {
                        return Err(invalid());
                    }
                    let arg_limit = match obj.get("limit") {
                        None | Some(Value::Null) => None,
                        Some(v) => Some(usize::try_from(v.as_u64().ok_or_else(invalid)?).map_err(|_| invalid())?),
                    };
                    if !*include_history && arg_limit.is_some() { return Err(invalid()); }
                    if arg_limit != *limit { return Err(invalid()); }
                }
                (ToolExecutor::Subject { .. }, OutputAction::IdentityRestore { target_revision })
                    if call.name == "identity" => {
                    let obj = args.as_object().ok_or_else(invalid)?;
                    if obj.get("op").and_then(Value::as_str) != Some("restore")
                        || obj.get("target_revision").and_then(Value::as_u64) != Some(*target_revision)
                        || obj.get("field").is_some_and(|v| !v.is_null())
                        || obj.get("value").is_some_and(|v| !v.is_null())
                        || obj.get("limit").is_some_and(|v| !v.is_null())
                    {
                        return Err(invalid());
                    }
                }
                (ToolExecutor::Subject { .. }, action) => {
                    let encoded = serde_json::to_value(action)?;
                    if encoded["kind"].as_str() != Some(&call.name) || call.name == "remember" { return Err(invalid()); }
                    let mut arguments = args;
                    let mut candidate = serde_json::json!({ "kind": call.name });
                    if call.name == "dispose" {
                        let candidates: Vec<EntityId> =
                            plan.events.iter().map(|event| event.event_id).collect();
                        arguments = shenko_types::output::resolve_disposition_args(
                            arguments,
                            &candidates,
                        )
                        .map_err(|_| invalid())?;
                    }
                    if call.name == "obligation" {
                        let candidates: Vec<EntityId> =
                            plan.events.iter().map(|event| event.event_id).collect();
                        arguments = shenko_types::output::resolve_obligation_args_with(
                            arguments,
                            |raw| {
                                Self::resolve_obligation_origin_ref_on(
                                    tx,
                                    &candidates,
                                    &plan.context.source,
                                    raw,
                                )
                            },
                        )
                        .map_err(|_| invalid())?;
                    }
                    if call.name == "semantic_wait" {
                        // Being quiet belongs to the choice, not to the wait it changes.
                        if let Some(quiet) = arguments.as_object_mut().and_then(|arguments| arguments.remove("quiet")) {
                            candidate["quiet"] = quiet;
                        }
                        let active_wait = plan.semantic_wait.as_ref().filter(|wait| wait.is_active());
                        let continuable_wait = plan.semantic_wait.as_ref().filter(|wait| {
                            wait.is_active()
                                || matches!(
                                    wait.status,
                                    shenko_types::subject::SemanticWaitStatus::Expired { .. }
                                )
                        });
                        match arguments["action"].as_str() {
                            Some("start") => {}
                            Some("continue") => {
                                let wait = continuable_wait.ok_or_else(invalid)?;
                                if let Some(obj) = arguments.as_object_mut() {
                                    if let Some(reason) = obj.get("reason")
                                        && !reason.is_string()
                                        && !reason.is_null()
                                    {
                                        return Err(invalid());
                                    }
                                    obj.remove("reason");
                                }
                                arguments["wait_id"] = serde_json::to_value(wait.wait_id)?;
                            }
                            Some("end") => {
                                let wait = active_wait.ok_or_else(invalid)?;
                                arguments["wait_id"] = serde_json::to_value(wait.wait_id)?;
                            }
                            Some("replace") => {
                                let wait = active_wait.ok_or_else(invalid)?;
                                if arguments.get("max_wait_secs").is_none_or(Value::is_null) {
                                    arguments["max_wait_secs"] = serde_json::to_value(
                                        crate::semantic_wait::inherited_replace_wait_secs(wait),
                                    )?;
                                }
                                arguments["wait_id"] = serde_json::to_value(wait.wait_id)?;
                            }
                            _ => return Err(invalid()),
                        }
                    }
                    // 用与执行时相同的类型解码，保留原始调用中的 null、时间表示和参数字节。
                    let field = if encoded.get("spec").is_some() { "spec" } else if encoded.get("change").is_some() { "change" } else { return Err(invalid()); };
                    candidate[field] = arguments;
                    let decoded: OutputAction = serde_json::from_value(candidate).map_err(|_| invalid())?;
                    if serde_json::to_value(decoded)? != encoded { return Err(invalid()); }
                }
                _ => return Err(invalid()),
            }
        }
        if participation.len() != decision.policy_intents.iter().filter(|p| matches!(p.kind, shenko_types::subject::PolicyKind::Participation { .. })).count() { return Err(invalid()); }
        if !same_intents(&delegates, decision.delegated_task_intents.iter().map(|i| i.intent_id))
            || !same_intents(&publications, decision.publication_intents.iter().map(|i| i.intent_id))
            || !same_intents(&memories, decision.memory_intents.iter().map(|i| i.intent_id)) { return Err(invalid()); }
        Ok(())
    }
}

fn same_intents(expected: &HashSet<EntityId>, actual: impl Iterator<Item = EntityId>) -> bool {
    let ids: Vec<_> = actual.collect();
    ids.len() == expected.len() && ids.into_iter().collect::<HashSet<_>>() == *expected
}
