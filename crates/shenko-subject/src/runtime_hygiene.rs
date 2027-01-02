//! Factual model-facing projections for in-flight background tasks and recent
//! outbound publication receipts.
//!
//! Pure structural state only (Kernel K5 + K9): no instructions, no lecturing,
//! no confirmation gates, and never presenting unconfirmed `Unknown` effects as
//! succeeded or failed. Exported so both the pluggable perception providers and
//! real-model behavioral A/B evaluation send the exact same bytes.

use chrono::{DateTime, Utc};
use shenko_store::{
    ActiveBackgroundTask, ActiveBackgroundTasksSummary, OutboundPublicationRecord,
    OutboundPublicationSummary,
};

fn displayed_task_state(task: &ActiveBackgroundTask) -> &str {
    if matches!(task.state.as_str(), "terminal" | "completing") {
        return task.state.as_str();
    }
    if let Some(op) = task.facts.operation.as_ref() {
        let op_state = op.get("state").and_then(serde_json::Value::as_str);
        let outcome = op.get("outcome").and_then(serde_json::Value::as_str);
        let effect = op.get("effect").and_then(serde_json::Value::as_str);
        let conflict = op
            .get("outcome_conflict")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if op_state == Some("reconciling") {
            return "reconciling";
        }
        if op_state == Some("resolved") {
            if conflict || effect == Some("unknown") {
                return "unknown";
            }
            return match outcome {
                Some("succeeded") => "executed",
                Some("failed") => "failed",
                Some("cancelled") if effect == Some("none") => "cancelled",
                Some("interrupted") => "interrupted",
                _ => "unknown",
            };
        }
    } else if task.facts.parked.as_deref() == Some("handler_failed") {
        return "failed";
    }
    task.state.as_str()
}

fn format_elapsed(now: DateTime<Utc>, started_at: Option<DateTime<Utc>>) -> String {
    let Some(started) = started_at else {
        return "unknown".into();
    };
    let secs = (now - started).num_seconds().max(0);
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else {
        format!("{}h{}m", secs / 3600, (secs % 3600) / 60)
    }
}

/// Factual projection of currently active (non-terminal) background tasks.
///
/// Returns `None` when `summary.tasks` is empty and `show_when_empty` is false.
pub fn inflight_tasks_text(
    now: DateTime<Utc>,
    summary: &ActiveBackgroundTasksSummary,
    show_when_empty: bool,
) -> Option<String> {
    let at = now.format("%H:%M:%S");
    if summary.tasks.is_empty() {
        return show_when_empty.then(|| {
            format!("[正在跑的后台任务] 截至 {at}（UTC），现在没有正在跑的后台任务。")
        });
    }
    let mut text = format!(
        "[正在跑的后台任务] 截至 {at}（UTC），还有 {} 个任务没跑完。elapsed 是从开始算起的时间，unknown 表示结果还没确认。",
        summary.total_active_observed
    );
    for task in &summary.tasks {
        let elapsed = format_elapsed(now, task.started_at);
        let display_state = displayed_task_state(task);
        text.push_str(&format!(
            "\n- task_id={} kind={} state={} elapsed={}",
            task.task_id, task.kind, display_state, elapsed
        ));
        match display_state {
            "completing" => {
                text.push_str(&format!(
                    " 结果已准备好、正待交回 has_outcome={} sealed_elapsed={}",
                    task.facts.has_outcome,
                    format_elapsed(now, task.facts.sealed_at)
                ));
            }
            "executed" => {
                text.push_str(" 操作已执行完、正待结算交回");
            }
            "failed" => {
                text.push_str(" 操作已失败、正待结算交回");
            }
            "cancelled" => {
                text.push_str(" 操作已取消、正待结算交回");
            }
            "interrupted" => {
                text.push_str(" 操作已中断、正待结算交回");
            }
            "reconciling" | "unknown" => {
                text.push_str(" 外部结果尚未确认");
            }
            _ => {}
        }
        if let Some(op) = &task.facts.operation { text.push_str(&format!(" operation={op}")); }
        if let Some(reason) = &task.facts.parked { text.push_str(&format!(" parked={reason}")); }
        for child in task.facts.children.iter().filter(|child| child.blocking) {
            let elapsed = child.elapsed_secs.map_or_else(|| "unknown".to_owned(), |secs| format!("{secs}s"));
            text.push_str(&format!(" 等待子任务 task_id={} kind={} state={} elapsed={elapsed}",
                child.task_id, child.kind, child.state));
        }
        if task.facts.children_truncated { text.push_str(" 子任务列表已截断"); }
        if task.waiting_on_count > 0 {
            text.push_str(&format!(" waiting_on={}", task.waiting_on_count));
        }
        if let Some(until) = task.sleeping_until {
            text.push_str(&format!(" sleeping_until={}", until.format("%H:%M:%SZ")));
        }
        if task.abort_requested {
            text.push_str(" abort_requested=true");
        }
        if let Some(title) = &task.title {
            text.push_str(&format!(" title=\"{title}\""));
        }
    }
    let omitted = summary
        .total_active_observed
        .saturating_sub(summary.tasks.len());
    if omitted > 0 {
        text.push_str(&format!("\n- 另外还有 {omitted} 个正在跑的任务没列出来。"));
    }
    if summary.scan_truncated {
        text.push_str("\n- 注：这里只看了最近有动静的一批任务，更早启动还没结束的可能没列进来。");
    }
    Some(text)
}

fn truncate_preview_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    out
}

fn format_publication_line(record: &OutboundPublicationRecord, status_tag: &str, include_id: bool) -> String {
    let target = format!("{}:{}:{}", record.channel, record.target_kind, record.target_id);
    let ts = record
        .timestamp
        .map(|dt| dt.format("%H:%M:%SZ").to_string())
        .unwrap_or_else(|| "unknown".into());
    let img_tag = if record.has_image { " +image" } else { "" };
    let mut line = String::from("\n- ");
    if include_id {
        line.push_str(&format!("intent_id={} ", record.intent_id));
    }
    line.push_str(&format!(
        "[{status_tag}] target={target} hash={} at={ts}{img_tag}",
        record.content_hash
    ));
    if !include_id {
        let op_id = record.operation_id.unwrap_or(record.intent_id);
        line.push_str(&format!(" operation_id={op_id}"));
    }
    if let Some(mid) = record.provider_message_id.as_deref().filter(|s| !s.is_empty()) {
        // Never truncate provider_message_id: platforms such as QQ Official
        // issue 96+ char opaque IDs required verbatim for retract_message.
        line.push_str(&format!(" provider_message_id={mid}"));
    }
    if let Some(diag) = record.diagnostic.as_deref().filter(|s| !s.is_empty()) {
        line.push_str(&format!(" diagnostic=\"{diag}\""));
    }
    if !record.content_preview.is_empty() {
        let preview = if record.provider_message_id.is_some() || record.diagnostic.is_some() {
            truncate_preview_chars(&record.content_preview, 36)
        } else {
            record.content_preview.clone()
        };
        line.push_str(&format!(" preview=\"{preview}\""));
    }
    line
}

/// Factual projection of recent outbound publications, strictly separating
/// E1-confirmed sends (`Resolved/Succeeded/Complete`) from unreconciled
/// `Unknown` entries and archived `acknowledged_unknown` counts (K5).
///
/// Returns `None` when there are no confirmed, unknown, pending, or
/// acknowledged-unknown outbound publications in the bounded window.
pub fn outbound_publications_text(
    now: DateTime<Utc>,
    summary: &OutboundPublicationSummary,
) -> Option<String> {
    if summary.confirmed.is_empty()
        && summary.unknown.is_empty()
        && summary.acknowledged_unknown_count == 0
        && summary.pending_count == 0
    {
        return None;
    }
    let at = now.format("%H:%M:%S");
    let mut text = format!(
        "[最近发出去的消息] 截至 {at}（UTC），近期外发情况如下："
    );
    if !summary.confirmed.is_empty() {
        text.push_str("\n已确认发出：");
        for record in &summary.confirmed {
            text.push_str(&format_publication_line(record, "confirmed", false));
        }
    }
    if !summary.unknown.is_empty() {
        text.push_str("\n还没确认有没有发出（不算成功，也不算失败）：");
        for record in &summary.unknown {
            text.push_str(&format_publication_line(record, "Unknown", true));
        }
        let omitted_unknown = summary
            .total_unknown_observed
            .saturating_sub(summary.unknown.len());
        if omitted_unknown > 0 {
            text.push_str(&format!(
                "\n- 另外还有 {omitted_unknown} 条没确认结果的发送没列出来（可以看下面的待确认列表，或用 history.query 查）。"
            ));
        }
    }
    if summary.pending_count > 0 {
        text.push_str(&format!(
            "\n正在发出的：{} 条。",
            summary.pending_count
        ));
    }
    if summary.acknowledged_unknown_count > 0 {
        text.push_str(&format!(
            "\n你已决定先放着继续往前走的（结果仍不确定）：{} 条。",
            summary.acknowledged_unknown_count
        ));
    }
    Some(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_store::OutboundPublicationStatus;
    use shenko_types::ids::EntityId;

    #[test]
    fn outbound_publications_text_keeps_full_provider_message_id_and_unknown_diagnostic() {
        let now = Utc::now();
        let op_id: EntityId = "6b326343-7bae-914d-77a2-5e871a6f1afc".parse().unwrap();
        let full_mid = "ROBOT1.0_AcC6FK6.ozchTTP.fSNqdMWSEKSV89YeF5QnZNGplKRWtvzCCAfvUywsMA4aISNnvxwhxvG.VwLT68YPL6-wYA!!";
        let summary = OutboundPublicationSummary {
            confirmed: vec![OutboundPublicationRecord {
                intent_id: op_id,
                operation_id: Some(op_id),
                channel: "qq-official".into(),
                account: "qq:app-1".into(),
                target_kind: "qqo-group".into(),
                target_id: "group-1".into(),
                content_hash: "4ce760c4".into(),
                content_preview: "这是一段超过三十六个字符的较长群消息正文预览用于验证缩短正文绝不截断消息编号".into(),
                has_image: false,
                status: OutboundPublicationStatus::Confirmed,
                timestamp: Some(now),
                provider_message_id: Some(full_mid.into()),
                diagnostic: None,
            }],
            unknown: vec![OutboundPublicationRecord {
                intent_id: EntityId::new(),
                operation_id: None,
                channel: "qq-official".into(),
                account: "qq:app-1".into(),
                target_kind: "qqo-group".into(),
                target_id: "group-1".into(),
                content_hash: "11223344".into(),
                content_preview: "retract".into(),
                has_image: false,
                status: OutboundPublicationStatus::Unknown,
                timestamp: Some(now),
                provider_message_id: None,
                diagnostic: Some("http=503 code=50001 msg=backend busy".into()),
            }],
            total_unknown_observed: 1,
            acknowledged_unknown_count: 0,
            pending_count: 0,
            failed_no_effect_count: 0,
            scan_truncated: false,
        };
        let rendered = outbound_publications_text(now, &summary).expect("rendered summary");
        assert!(rendered.contains(&format!("operation_id={op_id}")), "{rendered}");
        assert!(
            rendered.contains(&format!("provider_message_id={full_mid}")),
            "96-char provider_message_id must never be truncated: {rendered}"
        );
        assert!(
            rendered.contains("diagnostic=\"http=503 code=50001 msg=backend busy\""),
            "unknown diagnostic must be rendered: {rendered}"
        );
        assert!(rendered.contains("…\""), "long preview should shorten to save tokens: {rendered}");
    }

    #[test]
    fn inflight_tasks_text_renders_settled_operation_states_without_running_contradiction() {
        let now = Utc::now();
        let failed_id = EntityId::new();
        let executed_id = EntityId::new();
        let conflicted_id = EntityId::new();
        // Deliberately pass raw `state: "running"` alongside resolved operation facts
        // to prove `inflight_tasks_text` itself never emits a running/failed contradiction.
        let summary = ActiveBackgroundTasksSummary {
            tasks: vec![
                shenko_store::ActiveBackgroundTask {
                    task_id: failed_id,
                    kind: "bash".into(),
                    state: "running".into(),
                    started_at: Some(now - chrono::Duration::seconds(5)),
                    created_at: (now - chrono::Duration::seconds(5)).to_rfc3339(),
                    title: None,
                    background: false,
                    abort_requested: false,
                    waiting_on_count: 0,
                    sleeping_until: None,
                    facts: shenko_store::runtime_hygiene::TaskFacts {
                        operation: Some(serde_json::json!({
                            "operation_id": EntityId::new(),
                            "state": "resolved",
                            "effect": "none",
                            "outcome": "failed",
                            "logical_key": "bash/run"
                        })),
                        ..Default::default()
                    },
                },
                shenko_store::ActiveBackgroundTask {
                    task_id: executed_id,
                    kind: "web.read".into(),
                    state: "running".into(),
                    started_at: Some(now - chrono::Duration::seconds(2)),
                    created_at: (now - chrono::Duration::seconds(2)).to_rfc3339(),
                    title: None,
                    background: false,
                    abort_requested: false,
                    waiting_on_count: 0,
                    sleeping_until: None,
                    facts: shenko_store::runtime_hygiene::TaskFacts {
                        operation: Some(serde_json::json!({
                            "operation_id": EntityId::new(),
                            "state": "resolved",
                            "effect": "complete",
                            "outcome": "succeeded",
                            "logical_key": "web.read/run"
                        })),
                        ..Default::default()
                    },
                },
                shenko_store::ActiveBackgroundTask {
                    task_id: conflicted_id,
                    kind: "github.read".into(),
                    state: "running".into(),
                    started_at: Some(now - chrono::Duration::seconds(4)),
                    created_at: (now - chrono::Duration::seconds(4)).to_rfc3339(),
                    title: None,
                    background: false,
                    abort_requested: false,
                    waiting_on_count: 0,
                    sleeping_until: None,
                    facts: shenko_store::runtime_hygiene::TaskFacts {
                        operation: Some(serde_json::json!({
                            "operation_id": EntityId::new(),
                            "state": "resolved",
                            "effect": "complete",
                            "outcome": "succeeded",
                            "outcome_conflict": true,
                            "logical_key": "github.read/run"
                        })),
                        ..Default::default()
                    },
                },
            ],
            total_active_observed: 3,
            scan_truncated: false,
        };
        let rendered = inflight_tasks_text(now, &summary, false).expect("rendered tasks");
        assert!(
            rendered.contains(&format!("task_id={failed_id} kind=bash state=failed")),
            "{rendered}"
        );
        assert!(rendered.contains("操作已失败、正待结算交回"), "{rendered}");
        assert!(
            rendered.contains(&format!("task_id={executed_id} kind=web.read state=executed")),
            "{rendered}"
        );
        assert!(rendered.contains("操作已执行完、正待结算交回"), "{rendered}");
        assert!(
            rendered.contains(&format!("task_id={conflicted_id} kind=github.read state=unknown")),
            "{rendered}"
        );
        assert!(rendered.contains("外部结果尚未确认"), "{rendered}");
        assert!(!rendered.contains("state=running"), "{rendered}");
    }
}
