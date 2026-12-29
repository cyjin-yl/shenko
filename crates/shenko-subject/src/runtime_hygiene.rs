//! Factual model-facing projections for in-flight background tasks and recent
//! outbound publication receipts.
//!
//! Pure structural state only (Kernel K5 + K9): no instructions, no lecturing,
//! no confirmation gates, and never presenting unconfirmed `Unknown` effects as
//! succeeded or failed. Exported so both the pluggable perception providers and
//! real-model behavioral A/B evaluation send the exact same bytes.

use chrono::{DateTime, Utc};
use shenko_store::{
    ActiveBackgroundTasksSummary, OutboundPublicationRecord, OutboundPublicationSummary,
};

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
            format!("[运行中后台任务] 截至 {at}（UTC），当前没有仍在执行的后台任务。")
        });
    }
    let mut text = format!(
        "[运行中后台任务] 持久账本截至 {at}（UTC）观测到 {} 个未终结任务。elapsed 自首次运行计，unknown 表示效果未确认。",
        summary.total_active_observed
    );
    for task in &summary.tasks {
        let elapsed = format_elapsed(now, task.started_at);
        text.push_str(&format!(
            "\n- task_id={} kind={} state={} elapsed={}",
            task.task_id, task.kind, task.state, elapsed
        ));
        if task.state == "completing" {
            text.push_str(&format!(" 结果已封存待交付 has_outcome={} sealed_elapsed={}",
                task.facts.has_outcome, format_elapsed(now, task.facts.sealed_at)));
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
        text.push_str(&format!("\n- 另有 {omitted} 个进行中任务未列出。"));
    }
    if summary.scan_truncated {
        text.push_str("\n- 注：仅扫描了最近修订的任务窗口，更早之前启动的未终结任务可能未包含。");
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
        "[近期出站发送账本摘要] 截至 {at}（UTC），以下状态来自持久发送与 E1 回执账本："
    );
    if !summary.confirmed.is_empty() {
        text.push_str("\n已确认送达（E1 Resolved/Succeeded/Complete）：");
        for record in &summary.confirmed {
            text.push_str(&format_publication_line(record, "confirmed", false));
        }
    }
    if !summary.unknown.is_empty() {
        text.push_str("\n结果仍未知（未对账，既非成功亦非失败）：");
        for record in &summary.unknown {
            text.push_str(&format_publication_line(record, "Unknown", true));
        }
        let omitted_unknown = summary
            .total_unknown_observed
            .saturating_sub(summary.unknown.len());
        if omitted_unknown > 0 {
            text.push_str(&format!(
                "\n- 另有 {omitted_unknown} 条未对账 Unknown 发送未列出（可经 reconciliation docket 或 history.query 查看）。"
            ));
        }
    }
    if summary.pending_count > 0 {
        text.push_str(&format!(
            "\n进行中发送（Prepared/InFlight）：{} 条。",
            summary.pending_count
        ));
    }
    if summary.acknowledged_unknown_count > 0 {
        text.push_str(&format!(
            "\n已显式接受为未知（acknowledged_unknown，账本仍为效果未知）：{} 条。",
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
}
