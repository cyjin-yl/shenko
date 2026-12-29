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
            format!("[正在跑的后台任务] 截至 {at}（UTC），现在没有正在跑的后台任务。")
        });
    }
    let mut text = format!(
        "[正在跑的后台任务] 截至 {at}（UTC），还有 {} 个任务没跑完。elapsed 是从开始算起的时间，unknown 表示结果还没确认。",
        summary.total_active_observed
    );
    for task in &summary.tasks {
        let elapsed = format_elapsed(now, task.started_at);
        text.push_str(&format!(
            "\n- task_id={} kind={} state={} elapsed={}",
            task.task_id, task.kind, task.state, elapsed
        ));
        if task.state == "completing" {
            text.push_str(&format!(" 结果已准备好、正待交回 has_outcome={} sealed_elapsed={}",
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
        text.push_str(&format!("\n- 另外还有 {omitted} 个正在跑的任务没列出来。"));
    }
    if summary.scan_truncated {
        text.push_str("\n- 注：这里只看了最近有动静的一批任务，更早启动还没结束的可能没列进来。");
    }
    Some(text)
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
    if !record.content_preview.is_empty() {
        line.push_str(&format!(" preview=\"{}\"", record.content_preview));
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
