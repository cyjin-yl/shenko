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
        "[现在的时间] 现在是 {utc}（UTC，星期{weekday}），本机时间 {local}（每 30 秒更新一次）。\n\
         每条消息前标的时间不是现在：平台发送时间是对方发出来的时刻，接收时间只是收到时刻，不能当作发送时刻。\n\
         算一下离现在过了多久：几分钟到几十分钟是刚才，几小时或几天就早就过去了；回话前先判断对方还在不在等，不要把旧消息当成刚收到的新消息。\n\
         你写过的 review_after、due_at 早于现在的，就已经到点了。",
        utc = now.format("%Y-%m-%d %H:%M"),
        local = local.format("%Y-%m-%d %H:%M %:z"),
    )
}

/// A gap the subject did not choose: its own rests end within ten minutes.
const UNCHOSEN_GAP_MINUTES: i64 = 15;
const RESTART_GAP_MINUTES: i64 = 2;
/// Characters of a recorded error shown with a gap.
const GAP_ERROR_CHARS: usize = 200;

/// The model-facing text of an interruption of the subject's own thinking, or
/// nothing when it went on as usual. Only facts: when, how long, and what the
/// program recorded about it.
pub fn interruption_text(
    now: chrono::DateTime<chrono::Utc>,
    since: &shenko_store::trajectory::SinceLastThought,
) -> Option<String> {
    let minutes = (now - since.at).num_minutes();
    if minutes < if since.restarted { RESTART_GAP_MINUTES } else { UNCHOSEN_GAP_MINUTES } {
        return None;
    }
    let lasted = match minutes {
        0..120 => format!("{minutes} 分钟"),
        120..2_880 => format!("约 {} 小时", minutes / 60),
        _ => format!("约 {} 天", minutes / 1_440),
    };
    let what = if since.restarted {
        "程序停过，后来重新启动了"
    } else {
        "程序一直开着，但没有一轮思考完成"
    };
    let why = since.last_error.as_ref().map_or_else(|| "原因没有记下来".to_string(), |error| {
        let shown: String = error.chars().take(GAP_ERROR_CHARS).collect();
        format!("最近记下的错误：{shown}")
    });
    Some(format!(
        "[你中间停过] 从 {from} 到 {to}（UTC，{lasted}）你没有在想。{what}；{why}。这不是你选的，停着的时候别人发来的消息都留着。",
        from = since.at.format("%Y-%m-%d %H:%M"),
        to = now.format("%Y-%m-%d %H:%M"),
    ))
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
        return format!("[待看的消息] 截至 {at}（UTC），没有其他新消息在排队。");
    }
    let mut sources: Vec<&shenko_store::PendingSourceSummary> = waiting.iter().collect();
    sources.sort_by(|a, b| {
        (b.fresh + b.returning)
            .cmp(&(a.fresh + a.returning))
            .then(a.source.cmp(&b.source))
    });
    let mut text = format!(
        "[待看的消息] 截至 {at}（UTC），共有 {total} 条待处理记录（含这轮选进来的）："
    );
    for source in sources.iter().take(MAX_LISTED_SOURCES) {
        let (direct_or_mentioned, group_mention_unknown, group_unmentioned) =
            if source.direct_or_mentioned == 0
                && source.group_mention_unknown == 0
                && source.group_unmentioned == 0
                && source.fresh > 0
            {
                (source.fresh, 0, 0)
            } else {
                (
                    source.direct_or_mentioned,
                    source.group_mention_unknown,
                    source.group_unmentioned,
                )
            };
        let mut parts = Vec::new();
        if direct_or_mentioned > 0 {
            parts.push(format!("私聊或 @ 你的 {direct_or_mentioned} 条"));
        }
        if group_mention_unknown > 0 {
            parts.push(format!("群聊含 @ 但对象待核对的 {group_mention_unknown} 条"));
        }
        if group_unmentioned > 0 {
            parts.push(format!("群聊未 @ 你的 {group_unmentioned} 条"));
        }
        if source.returning > 0 {
            parts.push(format!("延后到期或其他事件 {} 条", source.returning));
        }
        text.push_str(&format!("\n- {}：{}", source.source, parts.join("，")));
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
    text.push_str("\n每轮只先拿出一部分给你看；没轮到的记录没有被丢弃，也不算已经处理过。群里没 @ 你的消息大多是群友彼此聊天，不一定在等你回复。");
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
    fn an_interruption_is_told_with_its_length_and_known_cause_and_a_chosen_rest_is_not() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-30T10:21:00Z").unwrap().to_utc();
        let since = |minutes, restarted, error: Option<&str>| shenko_store::trajectory::SinceLastThought {
            at: now - chrono::TimeDelta::minutes(minutes), restarted, last_error: error.map(str::to_owned),
        };
        let told = super::interruption_text(now, &since(19, true, None)).unwrap();
        assert!(told.contains("从 2026-12-30 10:02 到 2026-12-30 10:21（UTC，19 分钟）"), "{told}");
        assert!(told.contains("重新启动") && told.contains("原因没有记下来"), "{told}");
        let told = super::interruption_text(now, &since(180, false, Some("模型连不上"))).unwrap();
        assert!(told.contains("约 3 小时") && told.contains("模型连不上") && !told.contains("重新启动"), "{told}");
        assert_eq!(super::interruption_text(now, &since(10, false, None)), None);
        assert_eq!(super::interruption_text(now, &since(1, true, None)), None);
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
                direct_or_mentioned: 153,
                group_unmentioned: 3_600,
                group_mention_unknown: 0,
                returning: 708,
                oldest_created_at: "2026-12-04 03:18:00".into(),
            },
            shenko_store::PendingSourceSummary {
                source: "web_ui".into(),
                fresh: 2,
                direct_or_mentioned: 2,
                group_unmentioned: 0,
                group_mention_unknown: 0,
                returning: 0,
                oldest_created_at: "2026-12-05T18:00:00Z".into(),
            },
        ];
        let text = super::inbox_backlog_text(now, &waiting);
        assert!(text.contains("共有 4463 条待处理记录"), "{text}");
        assert!(
            text.contains(
                "napcat：私聊或 @ 你的 153 条，群聊未 @ 你的 3600 条，延后到期或其他事件 708 条；最早一条已等 约 38 小时"
            ),
            "{text}"
        );
        assert!(
            text.contains("web_ui：私聊或 @ 你的 2 条；最早一条已等 14 分钟"),
            "{text}"
        );
        assert!(text.contains("没有被丢弃"), "{text}");
        assert!(text.contains("不一定在等你回复"), "{text}");
        assert!(super::inbox_backlog_text(now, &[]).contains("没有其他新消息在排队"));
    }

    #[test]
    fn backlog_does_not_describe_aged_interactive_backlog_as_new() {
        let now = chrono::DateTime::parse_from_rfc3339("2026-12-19T12:00:00Z")
            .unwrap()
            .to_utc();
        let waiting = [
            shenko_store::PendingSourceSummary {
                source: "qqofficial".into(),
                fresh: 72,
                direct_or_mentioned: 0,
                group_unmentioned: 72,
                group_mention_unknown: 0,
                returning: 0,
                oldest_created_at: "2026-12-04 11:59:00".into(),
            },
            shenko_store::PendingSourceSummary {
                source: "feishu".into(),
                fresh: 2,
                direct_or_mentioned: 0,
                group_unmentioned: 1,
                group_mention_unknown: 1,
                returning: 0,
                oldest_created_at: "2026-12-19 11:50:00".into(),
            },
        ];
        let text = super::inbox_backlog_text(now, &waiting);
        assert!(
            text.contains("qqofficial：群聊未 @ 你的 72 条；最早一条已等 约 15 天"),
            "{text}"
        );
        assert!(
            text.contains("feishu：群聊含 @ 但对象待核对的 1 条，群聊未 @ 你的 1 条"),
            "{text}"
        );
        assert!(!text.contains("feishu：私聊或 @ 你的"), "{text}");
        assert!(!text.contains("新 72 条"), "{text}");
    }
}
