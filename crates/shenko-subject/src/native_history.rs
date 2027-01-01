//! 把同一请求的原生调用和已观察到的回执投影为连续的 assistant/tool 消息。
use std::collections::{BTreeMap, HashMap, HashSet};
use shenko_broker::request::{InferenceMessage, InferencePart};
use shenko_context_policy::{CallStatus, HistoryItem, HistorySource, ItemKind, NativeToolFact, Projected};
use shenko_store::{LEGACY_NATIVE_FAILED_REASON, Store};
use shenko_types::{error::ShenkoError, ids::EntityId, task::TaskOutcome};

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

#[derive(Debug, Clone, PartialEq, Eq)]
enum UnansweredExecutedReceipt {
    /// The tool result was already delivered in an earlier step and has since
    /// left or been compacted out of the current context window.
    OutsideCurrentWindow {
        result_seq: u64,
        failed_reason: Option<String>,
    },
    /// The operation and T2 settlement have persisted the result; it is queued
    /// to be delivered to the subject in a subsequent turn.
    QueuedForNextTurn { failed_reason: Option<String> },
    /// The call settled without a queued `task_result` (e.g. refused/parked
    /// before arming or settled on an ancestor branch after a fork).
    SettledWithoutQueuedReceipt,
}

fn non_legacy_failed_reason(outcome: &TaskOutcome) -> Option<String> {
    match outcome {
        TaskOutcome::Failed { reason }
            if !reason.trim().is_empty() && reason != LEGACY_NATIVE_FAILED_REASON =>
        {
            Some(reason.clone())
        }
        _ => None,
    }
}

fn load_history_result_seqs(history: &dyn HistorySource) -> Result<HashMap<EntityId, u64>, ShenkoError> {
    let mut seqs = HashMap::new();
    let Some(leaf) = history.leaf_seq().map_err(super::storage)? else {
        return Ok(seqs);
    };
    for item in history.call_items(leaf).map_err(super::storage)? {
        let ItemKind::ToolResult { call_id, .. } = &item.kind else {
            continue;
        };
        let action_id = item
            .native_tool
            .as_ref()
            .map(|fact| fact.exchange.action_id)
            .or_else(|| call_id.parse::<EntityId>().ok());
        if let Some(action_id) = action_id {
            seqs.entry(action_id)
                .and_modify(|seq: &mut u64| *seq = (*seq).max(item.at.seq))
                .or_insert(item.at.seq);
        }
    }
    Ok(seqs)
}

fn classify_executed_unanswered(
    call: &HistoryItem,
    fact: &NativeToolFact,
    ok: bool,
    history: &dyn HistorySource,
    store: Option<&Store>,
    history_results: &mut Option<HashMap<EntityId, u64>>,
) -> Result<UnansweredExecutedReceipt, ShenkoError> {
    if history_results.is_none() {
        *history_results = Some(load_history_result_seqs(history)?);
    }
    let result_seq = history_results
        .as_ref()
        .and_then(|map| map.get(&fact.exchange.action_id).copied())
        .filter(|&seq| seq > call.at.seq);
    let task_result = match store {
        Some(store) if !ok || result_seq.is_none() => {
            store.native_task_result(fact.exchange.action_id).map_err(super::storage)?
        }
        _ => None,
    };
    let failed_reason = if ok {
        None
    } else {
        task_result.as_ref().and_then(|res| non_legacy_failed_reason(&res.outcome))
    };
    if let Some(result_seq) = result_seq {
        return Ok(UnansweredExecutedReceipt::OutsideCurrentWindow {
            result_seq,
            failed_reason,
        });
    }
    if store.is_none() || task_result.is_some() {
        Ok(UnansweredExecutedReceipt::QueuedForNextTurn { failed_reason })
    } else {
        Ok(UnansweredExecutedReceipt::SettledWithoutQueuedReceipt)
    }
}

/// What the subject reads in the place of a call whose result is not in its
/// history. Without it the model takes the call for lost and sends it again.
fn unanswered(
    call: &HistoryItem,
    fact: &NativeToolFact,
    executed_receipt: Option<&UnansweredExecutedReceipt>,
) -> String {
    let status = match &call.kind { ItemKind::ToolCall { status, .. } => *status, _ => CallStatus::Unknown };
    let task_id = fact.exchange.action_id;
    let (title, state): (&str, String) = match status {
        CallStatus::Pending => (
            "结果还没回来",
            "它在后台进行，结果到了会接在这次调用后面给你；再调用一次就会再做一遍。".into(),
        ),
        CallStatus::Executed { ok: true } => match executed_receipt {
            Some(UnansweredExecutedReceipt::OutsideCurrentWindow { result_seq, .. }) => (
                "已经执行完，正文已不在当前窗口",
                format!(
                    "它在更早窗口已完成（回执 seq={result_seq}），结果正文已不在当前上下文窗口；如需查看原文可用 history.inspect 按 task_id={task_id}（或 seq={result_seq}）查阅，不必重调。"
                ),
            ),
            Some(UnansweredExecutedReceipt::SettledWithoutQueuedReceipt) => (
                "已经执行完，正文不在当前窗口",
                format!(
                    "它已完成且不会再有新的待送达回执；如需核查可用 history.inspect 按 task_id={task_id} 查阅，不必重调。"
                ),
            ),
            Some(UnansweredExecutedReceipt::QueuedForNextTurn { .. }) | None => (
                "已经执行完，结果正在排队送达",
                format!(
                    "结果正文已落盘，正在队列中等待下一轮送达给你，不需要重复调用（task_id={task_id}）。"
                ),
            ),
        },
        CallStatus::Executed { ok: false } => match executed_receipt {
            Some(UnansweredExecutedReceipt::OutsideCurrentWindow {
                result_seq,
                failed_reason,
            }) => {
                let reason_note = failed_reason
                    .as_deref()
                    .map(|r| format!("；原因：{r}"))
                    .unwrap_or_default();
                (
                    "没有成功，详情已不在当前窗口",
                    format!(
                        "它在更早窗口已失败（回执 seq={result_seq}{reason_note}），失败正文已不在当前上下文窗口；如需查看完整报错可用 history.inspect 按 task_id={task_id}（或 seq={result_seq}）查阅，不必重调。"
                    ),
                )
            }
            Some(UnansweredExecutedReceipt::SettledWithoutQueuedReceipt) => (
                "没有成功",
                format!(
                    "这次调用已失败结束，不会再有后续结果正文；如需核查可查看运行错误记录或用 history.inspect 按 task_id={task_id} 查阅，不必盲目重调。"
                ),
            ),
            Some(UnansweredExecutedReceipt::QueuedForNextTurn { failed_reason }) => {
                let reason_note = failed_reason
                    .as_deref()
                    .map(|r| format!("（原因：{r}）"))
                    .unwrap_or_default();
                (
                    "没有成功，失败回执正在排队送达",
                    format!(
                        "失败回执已落盘{reason_note}，正在队列中等待下一轮送达给你，不需要为看报错重复调用（task_id={task_id}）。"
                    ),
                )
            }
            None => (
                "没有成功，失败回执正在排队送达",
                format!(
                    "失败回执已落盘，正在队列中等待下一轮送达给你，不需要为看报错重复调用（task_id={task_id}）。"
                ),
            ),
        },
        CallStatus::Cancelled => (
            "已经取消",
            "它没有做完，也不会再有结果。".into(),
        ),
        CallStatus::Unknown | CallStatus::AcknowledgedUnknown => (
            "外部结果未知",
            "没拿到确定的成功或失败回执（可能是超时、连接中断、远端返回不明确或运行中断），实际是否生效还不清楚。先查看待确认事项里的收据诊断或外部现状，再决定后续处理，不要盲目用相同参数重试。".into(),
        ),
    };
    format!("[你自己的工具调用，{title}] {}（{}），参数是 {}。{state}", fact.name, fact.provider_id, call.text)
}

impl NativeMessages {
    pub(super) fn take(&mut self, index: usize) -> Option<Vec<InferenceMessage>> {
        self.consumed.contains(&index).then(|| self.ready.remove(&index).unwrap_or_default())
    }

    pub(super) fn fresh_tokens(&self) -> u32 { self.fresh_tokens }

    pub(super) fn collect(projection: &[Projected], history: &dyn HistorySource, store: Option<&Store>,
        fresh: &HashSet<EntityId>, native: bool) -> Result<Self, ShenkoError> {
        let mut out = Self::default();
        if !native { return Ok(out); }
        let mut history_results: Option<HashMap<EntityId, u64>> = None;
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
        for (_, mut turn) in turns {
            if turn.results.is_empty() && turn.calls.is_empty() { continue; }
            // 经窗口裁剪后，首次呈现的真实回执仍须连回该分支、该窗口内的原调用。
            for (&id, (_, result)) in &turn.results {
                if let std::collections::hash_map::Entry::Vacant(entry) = turn.calls.entry(id) {
                    let raw_id = EntityId::derived("shenko.native-call-fact.v1", id.0.as_bytes());
                    let call = history.read_event(raw_id).map_err(super::storage)?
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
                    let executed_receipt = match &call.kind {
                        ItemKind::ToolCall { status: CallStatus::Executed { ok }, .. } => Some(
                            classify_executed_unanswered(&call, fact, *ok, history, store, &mut history_results)?,
                        ),
                        _ => None,
                    };
                    pending.push((
                        call.at.seq,
                        InferenceMessage::text("user", unanswered(&call, fact, executed_receipt.as_ref())),
                    ));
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

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_context_policy::{ItemRef, NativeExchange, StorageError};

    struct StaticHistory {
        items: Vec<HistoryItem>,
    }

    impl HistorySource for StaticHistory {
        fn read_range(&self, from: u64, to: u64) -> Result<Vec<HistoryItem>, StorageError> {
            Ok(self
                .items
                .iter()
                .filter(|item| item.at.seq >= from && item.at.seq <= to)
                .cloned()
                .collect())
        }

        fn read_event(&self, event_id: EntityId) -> Result<Option<HistoryItem>, StorageError> {
            Ok(self.items.iter().find(|item| item.at.event_id == event_id).cloned())
        }

        fn leaf_seq(&self) -> Result<Option<u64>, StorageError> {
            Ok(self.items.iter().map(|item| item.at.seq).max())
        }
    }

    fn make_call(seq: u64, request_id: EntityId, action_id: EntityId, name: &str, status: CallStatus) -> HistoryItem {
        HistoryItem {
            readable_in_full: true,
            images: Vec::new(),
            native_tool: Some(Box::new(NativeToolFact {
                task_kind: Some(name.into()),
                exchange: NativeExchange {
                    step_id: EntityId::new(),
                    request_id,
                    action_id,
                },
                provider_id: format!("call_{seq}"),
                name: name.into(),
                is_error: None,
            })),
            assistant_request: None,
            operation_id: None,
            conversation_key: None,
            at: ItemRef {
                seq,
                event_id: EntityId::derived("shenko.native-call-fact.v1", action_id.0.as_bytes()),
            },
            kind: ItemKind::ToolCall {
                call_id: action_id.to_string(),
                tool: name.into(),
                args_ref: String::new(),
                status,
            },
            text: "{\"op\":\"read\"}".into(),
            tokens: 10,
        }
    }

    fn make_result(seq: u64, request_id: EntityId, action_id: EntityId, name: &str, ok: bool) -> HistoryItem {
        HistoryItem {
            readable_in_full: true,
            images: Vec::new(),
            native_tool: Some(Box::new(NativeToolFact {
                task_kind: Some(name.into()),
                exchange: NativeExchange {
                    step_id: EntityId::new(),
                    request_id,
                    action_id,
                },
                provider_id: format!("call_{}", seq - 1),
                name: name.into(),
                is_error: Some(!ok),
            })),
            assistant_request: None,
            operation_id: None,
            conversation_key: None,
            at: ItemRef {
                seq,
                event_id: EntityId::new(),
            },
            kind: ItemKind::ToolResult {
                call_id: action_id.to_string(),
                status: CallStatus::Executed { ok },
            },
            text: "{\"ok\":true}".into(),
            tokens: 10,
        }
    }

    fn message_text(msg: &InferenceMessage) -> &str {
        match msg.parts.first() {
            Some(InferencePart::Text { text }) => text.as_str(),
            _ => "",
        }
    }

    #[test]
    fn unanswered_distinguishes_queued_delivery_vs_rolled_out_window_and_surfaces_failed_reason() {
        let req = EntityId::new();
        let queued_ok_id = EntityId::new();
        let queued_fail_id = EntityId::new();
        let rolled_ok_id = EntityId::new();
        let rolled_fail_id = EntityId::new();

        let queued_ok_call = make_call(10, req, queued_ok_id, "context.notebook", CallStatus::Executed { ok: true });
        let queued_fail_call = make_call(11, req, queued_fail_id, "bash", CallStatus::Executed { ok: false });
        let rolled_ok_call = make_call(12, req, rolled_ok_id, "web.read", CallStatus::Executed { ok: true });
        let rolled_fail_call = make_call(13, req, rolled_fail_id, "github.read", CallStatus::Executed { ok: false });

        // History contains ToolResult events ONLY for the two rolled-out calls (at seq 14 & 15),
        // while the two queued calls have NOT yet had their ToolResult delivered into session history.
        let history = StaticHistory {
            items: vec![
                queued_ok_call.clone(),
                queued_fail_call.clone(),
                rolled_ok_call.clone(),
                rolled_fail_call.clone(),
                make_result(14, req, rolled_ok_id, "web.read", true),
                make_result(15, req, rolled_fail_id, "github.read", false),
            ],
        };

        // Current projection has only the 4 ToolCall items (the rolled-out ToolResults at seq 14/15
        // were compacted/rolled out, and the queued ones have not been staged yet).
        let projection = vec![
            Projected::Event(queued_ok_call.clone()),
            Projected::Event(queued_fail_call.clone()),
            Projected::Event(rolled_ok_call.clone()),
            Projected::Event(rolled_fail_call.clone()),
        ];

        let mut collected = NativeMessages::collect(&projection, &history, None, &HashSet::new(), true)
            .expect("collect native messages");

        let queued_ok_msg = collected.take(0).expect("queued ok");
        let queued_ok_text = message_text(&queued_ok_msg[0]);
        assert!(queued_ok_text.contains("结果正在排队送达"), "{queued_ok_text}");
        assert!(queued_ok_text.contains("等待下一轮送达"), "{queued_ok_text}");
        assert!(queued_ok_text.contains(&queued_ok_id.to_string()), "{queued_ok_text}");
        assert!(!queued_ok_text.contains("history.inspect"), "{queued_ok_text}");

        let queued_fail_msg = collected.take(1).expect("queued fail");
        let queued_fail_text = message_text(&queued_fail_msg[0]);
        assert!(queued_fail_text.contains("失败回执正在排队送达"), "{queued_fail_text}");
        assert!(queued_fail_text.contains("等待下一轮送达"), "{queued_fail_text}");
        assert!(queued_fail_text.contains(&queued_fail_id.to_string()), "{queued_fail_text}");

        let rolled_ok_msg = collected.take(2).expect("rolled ok");
        let rolled_ok_text = message_text(&rolled_ok_msg[0]);
        assert!(rolled_ok_text.contains("正文已不在当前窗口"), "{rolled_ok_text}");
        assert!(rolled_ok_text.contains("history.inspect"), "{rolled_ok_text}");
        assert!(rolled_ok_text.contains(&format!("task_id={rolled_ok_id}")), "{rolled_ok_text}");
        assert!(rolled_ok_text.contains("seq=14"), "{rolled_ok_text}");

        let rolled_fail_msg = collected.take(3).expect("rolled fail");
        let rolled_fail_text = message_text(&rolled_fail_msg[0]);
        assert!(rolled_fail_text.contains("详情已不在当前窗口"), "{rolled_fail_text}");
        assert!(rolled_fail_text.contains("history.inspect"), "{rolled_fail_text}");
        assert!(rolled_fail_text.contains(&format!("task_id={rolled_fail_id}")), "{rolled_fail_text}");
        assert!(rolled_fail_text.contains("seq=15"), "{rolled_fail_text}");

        // Direct check that queued failed receipt surfaces real bounded failure reason when available,
        // and settled-without-queued-receipt never falsely promises next-turn delivery.
        let fact = queued_fail_call.native_tool.as_ref().unwrap();
        let with_reason = unanswered(
            &queued_fail_call,
            fact,
            Some(&UnansweredExecutedReceipt::QueuedForNextTurn {
                failed_reason: Some("exit_code=1; stderr: missing target".into()),
            }),
        );
        assert!(with_reason.contains("exit_code=1; stderr: missing target"), "{with_reason}");
        assert!(with_reason.contains("等待下一轮送达"), "{with_reason}");

        let no_queue = unanswered(
            &queued_fail_call,
            fact,
            Some(&UnansweredExecutedReceipt::SettledWithoutQueuedReceipt),
        );
        assert!(no_queue.contains("不会再有后续结果正文"), "{no_queue}");
        assert!(!no_queue.contains("等待下一轮送达"), "{no_queue}");
    }
}
