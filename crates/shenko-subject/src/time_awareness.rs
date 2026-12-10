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
}
