//! 把同一请求的原生调用和已观察到的回执投影为连续的 assistant/tool 消息。
use std::collections::{BTreeMap, HashMap, HashSet};
use shenko_broker::request::{InferenceMessage, InferencePart};
use shenko_context_policy::{CallStatus, HistoryItem, HistorySource, ItemKind, NativeToolFact, Projected};
use shenko_types::{error::ShenkoError, ids::EntityId};

#[derive(Default)]
struct Turn<'a> {
    assistant: Option<(usize, &'a HistoryItem)>,
    calls: HashMap<EntityId, HistoryItem>,
    results: HashMap<EntityId, (usize, &'a HistoryItem)>,
}

#[derive(Default)]
pub(super) struct NativeMessages {
    consumed: HashSet<usize>,
    ready: BTreeMap<usize, Vec<InferenceMessage>>,
    fresh_tokens: u32,
}

/// What the subject reads in the place of a call whose result is not in its
/// history. Without it the model takes the call for lost and sends it again.
fn unanswered(call: &HistoryItem, fact: &NativeToolFact) -> String {
    let status = match &call.kind { ItemKind::ToolCall { status, .. } => *status, _ => CallStatus::Unknown };
    let (title, state) = match status {
        CallStatus::Pending => ("结果还没回来", "它在后台进行，结果到了会接在这次调用后面给你；再调用一次就会再做一遍。"),
        CallStatus::Executed { ok: true } => ("已经执行完", "结果正文还没有出现在这里；再调用一次就会再做一遍。"),
        CallStatus::Executed { ok: false } => ("没有成功", "详细的结果没有出现在这里。"),
        CallStatus::Cancelled => ("已经取消", "它没有做完，也不会再有结果。"),
        CallStatus::Unknown | CallStatus::AcknowledgedUnknown => ("外部结果未知",
            "没拿到确定的成功或失败回执（可能是超时、连接中断、远端返回不明确或运行中断），实际是否生效还不清楚。先查看待确认事项里的收据诊断或外部现状，再决定后续处理，不要盲目用相同参数重试。"),
    };
    format!("[你自己的工具调用，{title}] {}（{}），参数是 {}。{state}", fact.name, fact.provider_id, call.text)
}

impl NativeMessages {
    pub(super) fn take(&mut self, index: usize) -> Option<Vec<InferenceMessage>> {
        self.consumed.contains(&index).then(|| self.ready.remove(&index).unwrap_or_default())
    }

    pub(super) fn fresh_tokens(&self) -> u32 { self.fresh_tokens }

    pub(super) fn collect(projection: &[Projected], history: &dyn HistorySource,
        fresh: &HashSet<EntityId>, native: bool) -> Result<Self, ShenkoError> {
        let mut out = Self::default();
        if !native { return Ok(out); }
        let mut turns: HashMap<EntityId, Turn<'_>> = HashMap::new();
        for (i, projected) in projection.iter().enumerate() {
            let Projected::Event(item) = projected else { continue; };
            if let Some(fact) = &item.native_tool {
                let turn = turns.entry(fact.exchange.request_id).or_default();
                match item.kind {
                    ItemKind::ToolCall { .. } => { turn.calls.insert(fact.exchange.action_id, item.clone()); }
                    ItemKind::ToolResult { .. } => {
                        // 同一 T2 可再次呈现，Unknown 的后续结算也会有独立回执。
                        turn.results.insert(fact.exchange.action_id, (i, item));
                    }
                    _ => return Err(ShenkoError::conflict("native fact has the wrong history role")),
                }
                out.consumed.insert(i);
            } else if let Some(request) = item.assistant_request {
                turns.entry(request).or_default().assistant = Some((i, item));
            }
        }
        // Original calls missing from the projected window are resolved in
        // one batch instead of one point read per receipt.
        // A call id may repeat across turns' results, so dedupe before the
        // batch read (which resolves each id once) and keep lookups by value.
        let mut seen = HashSet::new();
        let raw_ids: Vec<EntityId> = turns.values()
            .flat_map(|turn| turn.results.keys()
                .filter(|id| !turn.calls.contains_key(id))
                .map(|id| EntityId::derived("shenko.native-call-fact.v1", id.0.as_bytes())))
            .filter(|id| seen.insert(*id))
            .collect();
        let resolved: HashMap<EntityId, Option<HistoryItem>> = raw_ids.iter().copied()
            .zip(history.read_events(&raw_ids).map_err(super::storage)?)
            .collect();
        for (_, mut turn) in turns {
            if turn.results.is_empty() && turn.calls.is_empty() { continue; }
            // 经窗口裁剪后，首次呈现的真实回执仍须连回该分支、该窗口内的原调用。
            for (&id, (_, result)) in &turn.results {
                if let std::collections::hash_map::Entry::Vacant(entry) = turn.calls.entry(id) {
                    let raw_id = EntityId::derived("shenko.native-call-fact.v1", id.0.as_bytes());
                    let call = resolved.get(&raw_id).cloned().flatten()
                        .filter(|call| call.at.seq < result.at.seq && matches!(call.kind, ItemKind::ToolCall { .. }))
                        .ok_or_else(|| ShenkoError::conflict("tool receipt has no original call in this branch"))?;
                    entry.insert(call);
                }
            }
            let mut calls: Vec<_> = turn.calls.into_values().collect();
            calls.sort_by_key(|call| call.at.seq);
            let mut assistant = Vec::new();
            let mut results = Vec::new();
            let mut pending = Vec::new();
            for call in calls {
                let fact = call.native_tool.as_ref().ok_or_else(|| ShenkoError::conflict("missing original tool identity"))?;
                let Some((index, result)) = turn.results.remove(&fact.exchange.action_id) else {
                    // 暂无回执的动作不能作为未配对的 toolCall 发给 SDK，SDK 会为它补造错误结果。
                    pending.push((call.at.seq, InferenceMessage::text("user", unanswered(&call, fact))));
                    continue;
                };
                let Some(NativeToolFact { exchange, provider_id, name, is_error: Some(is_error), .. }) = result.native_tool.as_deref() else {
                    return Err(ShenkoError::conflict("missing native tool receipt"));
                };
                if *exchange != fact.exchange || *provider_id != fact.provider_id || *name != fact.name || result.at.seq <= call.at.seq {
                    return Err(ShenkoError::conflict("tool receipt does not match its original call"));
                }
                // 参数不是合法 JSON 时，只能回放被拒绝的原串。
                let arguments = match serde_json::from_str(&call.text) {
                    Ok(value) => value,
                    Err(_) if *is_error => serde_json::Value::String(call.text),
                    Err(_) => return Err(ShenkoError::conflict("successful tool call has invalid original arguments")),
                };
                let invocation = InferencePart::ToolCall { id: provider_id.clone(), name: name.clone(), arguments };
                let receipt = InferenceMessage { role: "tool".into(), parts: vec![InferencePart::ToolResult {
                    tool_call_id: provider_id.clone(), tool_name: name.clone(), content: result.text.clone(), is_error: *is_error }] };
                if fresh.contains(&result.at.event_id) {
                    out.fresh_tokens = out.fresh_tokens.saturating_add(super::json_tokens(&invocation))
                        .saturating_add(super::text_message_tokens(std::slice::from_ref(&receipt)));
                }
                assistant.push(invocation);
                results.push((index, receipt));
            }
            results.sort_by_key(|(index, _)| *index);
            if let Some(&(anchor, _)) = results.last() {
                if let Some((index, original)) = turn.assistant {
                    out.consumed.insert(index);
                    if !original.text.is_empty() {
                        let part = if matches!(original.kind, ItemKind::AssistantReasoning) {
                            InferencePart::Thinking { text: original.text.clone() }
                        } else { InferencePart::text(original.text.clone()) };
                        assistant.insert(0, part);
                    }
                }
                let messages = out.ready.entry(anchor).or_default();
                messages.push(InferenceMessage { role: "assistant".into(), parts: assistant });
                messages.extend(results.into_iter().map(|(_, message)| message));
            }
            for (seq, observation) in pending {
                if let Some(index) = projection.iter().position(|entry| matches!(entry, Projected::Event(item) if item.at.seq == seq)) {
                    out.ready.entry(index).or_default().push(observation);
                }
            }
        }
        Ok(out)
    }
}
