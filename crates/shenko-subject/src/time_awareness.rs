//! Model-facing text of the time awareness reading. The producer lives with
//! the host perception plugins; the words live here, beside the rest of the
//! subject's model-facing text, so the behavioral test sends the same bytes.

use chrono::Datelike;

/// The model-facing text for one reading.
pub fn time_awareness_text(now: chrono::DateTime<chrono::Utc>) -> String {
    let local = now.with_timezone(&chrono::Local);
    let weekday = match now.weekday().number_from_monday() {
        1 => "一",
        2 => "二",
        3 => "三",
        4 => "四",
        5 => "五",
        6 => "六",
        7 => "日",
        _ => unreachable!("chrono weekdays are numbered 1 through 7"),
    };
    format!(
        "[时间感知] 现在是 {utc}（UTC，星期{weekday}），本机时区 {local}；分钟级读数，每 30 秒刷新。\n\
         每条输入前的发送/接收时间不是现在：平台发送时间是那条消息发出的时刻；接收时间只是收到时刻，不能当作发送时刻。\n\
         消息年龄 = 现在减发送时间：几分钟到几十分钟是刚才，数小时或数天已经过去；回应前先判断对方是否还在等你，\
         不要把旧消息当成刚收到的新消息。\n\
         你写过的 review_after、due_at 早于现在的，已经到期。",
        utc = now.format("%Y-%m-%d %H:%M"),
        local = local.format("%Y-%m-%d %H:%M %:z"),
    )
}

/// Sources listed by name in one backlog reading; the rest are summed.
const MAX_LISTED_SOURCES: usize = 8;

/// The model-facing text of one inbox backlog reading: how much input is
/// still waiting under the selector's own eligibility, per source, and how
/// long the oldest has waited. A step only ever sees one bounded page of it.
pub fn inbox_backlog_text(
    now: chrono::DateTime<chrono::Utc>,
    waiting: &[shenko_store::PendingSourceSummary],
) -> String {
    let total: u64 = waiting
        .iter()
        .map(|source| source.fresh + source.returning)
        .sum();
    let at = now.format("%H:%M");
    if total == 0 {
        return format!("[待处理输入] 截至 {at}（UTC），没有其他输入在等你。");
    }
    let mut sources: Vec<&shenko_store::PendingSourceSummary> = waiting.iter().collect();
    sources.sort_by(|a, b| {
        (b.fresh + b.returning)
            .cmp(&(a.fresh + a.returning))
            .then(a.source.cmp(&b.source))
    });
    let mut text = format!(
        "[待处理输入] 截至 {at}（UTC），按选入规则仍在等你的输入共 {total} 条（含本轮可能选入的）："
    );
    for source in sources.iter().take(MAX_LISTED_SOURCES) {
        text.push_str(&format!("\n- {}：交互 {} 条", source.source, source.fresh));
        if source.returning > 0 {
            text.push_str(&format!("，推迟后到期或非对话事件 {} 条", source.returning));
        }
        if let Some(age) = waited(now, &source.oldest_created_at) {
            text.push_str(&format!("；最早一条已等 {age}"));
        }
    }
    if sources.len() > MAX_LISTED_SOURCES {
        let rest: u64 = sources[MAX_LISTED_SOURCES..]
            .iter()
            .map(|s| s.fresh + s.returning)
            .sum();
        text.push_str(&format!(
            "\n- 其余 {} 个来源共 {rest} 条",
            sources.len() - MAX_LISTED_SOURCES
        ));
    }
    text.push_str("\n每轮只选入其中一页给你；没被选入的输入没有被丢弃，也不算已处理。");
    text
}

/// How long ago a store timestamp was, in words; `None` if it cannot be read.
fn waited(now: chrono::DateTime<chrono::Utc>, created_at: &str) -> Option<String> {
    let at = chrono::DateTime::parse_from_rfc3339(created_at)
        .map(|at| at.to_utc())
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(created_at, "%Y-%m-%d %H:%M:%S%.f")
                .map(|at| at.and_utc())
        })
        .ok()?;
    let minutes = (now - at).num_minutes().max(0);
    Some(match minutes {
        0..60 => format!("{minutes} 分钟"),
        60..2_880 => format!("约 {} 小时", minutes / 60),
        _ => format!("约 {} 天", minutes / 1_440),
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn reading_names_the_current_minute_and_how_to_weigh_age() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-05T18:14:30Z")
            .unwrap()
            .to_utc();
        let text = super::time_awareness_text(now);
        assert!(text.contains("2026-12-05 18:14（UTC，星期六）"), "{text}");
        assert!(text.contains("不是现在"), "{text}");
        assert!(text.contains("接收时间只是收到时刻"), "{text}");
    }

    #[test]
    fn backlog_names_each_source_its_oldest_wait_and_that_unselected_input_is_kept() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-05T18:14:30Z")
            .unwrap()
            .to_utc();
        let waiting = [
            shenko_store::PendingSourceSummary {
                source: "napcat".into(),
                fresh: 3_753,
                returning: 708,
                oldest_created_at: "2026-12-04 03:18:00".into(),
            },
            shenko_store::PendingSourceSummary {
                source: "web_ui".into(),
                fresh: 2,
                returning: 0,
                oldest_created_at: "2026-12-05T18:00:00Z".into(),
            },
        ];
        let text = super::inbox_backlog_text(now, &waiting);
        assert!(text.contains("共 4463 条"), "{text}");
        assert!(
            text.contains(
                "napcat：交互 3753 条，推迟后到期或非对话事件 708 条；最早一条已等 约 38 小时"
            ),
            "{text}"
        );
        assert!(
            text.contains("web_ui：交互 2 条；最早一条已等 14 分钟"),
            "{text}"
        );
        assert!(text.contains("没有被丢弃"), "{text}");
        assert!(super::inbox_backlog_text(now, &[]).contains("没有其他输入在等你"));
    }

    #[test]
    fn backlog_does_not_describe_aged_interactive_backlog_as_new() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .to_utc();
        let waiting = [shenko_store::PendingSourceSummary {
            source: "qqofficial".into(),
            fresh: 72,
            returning: 0,
            oldest_created_at: "2026-12-04 11:59:00".into(),
        }];
        let text = super::inbox_backlog_text(now, &waiting);
        assert!(
            text.contains("qqofficial：交互 72 条；最早一条已等 约 15 天"),
            "{text}"
        );
        assert!(!text.contains("新 72 条"), "{text}");
    }
}
