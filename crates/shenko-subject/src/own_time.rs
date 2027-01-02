//! What the subject reads about its own time, and the quiet it can choose.
use std::collections::{HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};

use chrono::{DateTime, TimeDelta, Utc};
use shenko_context_policy::{HistoryItem, ItemKind, Projected};
use shenko_types::error::ShenkoError;
use shenko_types::ids::EntityId;
use shenko_types::inbox::InboxEvent;
use shenko_types::output::{OutputAction, ParsedOutput};
use shenko_types::subject::{SemanticWait, SemanticWaitChange, SemanticWaitStatus};

use crate::loop_runner::SubjectLoopState;

/// How far back the subject is told about, and how long an ended wait is
/// still worth mentioning.
const RECENT_HOURS: i64 = 3;
const ENDED_MENTION_MINUTES: i64 = 10;
/// Fewer rounds than this are a pause between two things, not a habit.
const NOTICEABLE_ROUNDS: usize = 10;
/// A round that says no more than this next to its wait had nothing on its mind.
const SHORT_CHARS: usize = 200;
/// One look at the store while quiet.
const LOOK_MS: u64 = 2_000;

/// What one round came to.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Round {
    Acted,
    /// Nothing new, and it only waited.
    Waited,
    /// It read something new and went on waiting.
    ReadAndWaited,
}

impl Round {
    pub(super) fn of(output: &ParsedOutput, events: &[InboxEvent]) -> Self {
        // The web conversation is answered in the visible text itself, also in
        // a later round that only brought the result of a tool.
        let answered = !output.text.trim().is_empty() && !output.direct_input_ids.is_empty();
        if answered || !only_waited(output) { Self::Acted }
        else if events.is_empty() { Self::Waited }
        else { Self::ReadAndWaited }
    }
}

/// The rounds of the last hours: when, and what each came to.
#[derive(Default)]
pub(super) struct RecentRounds(VecDeque<(DateTime<Utc>, Round)>);

impl RecentRounds {
    pub(super) fn record(&mut self, now: DateTime<Utc>, round: Round) {
        self.0.push_back((now, round));
        while self.0.front().is_some_and(|(at, _)| now - *at > TimeDelta::hours(RECENT_HOURS)) {
            self.0.pop_front();
        }
    }

    /// The plain count, once most of the recent rounds did nothing. A model
    /// that reads its own repeated lines continues them; it has no other way
    /// to see how long it has been doing so.
    pub(super) fn text(&self, now: DateTime<Utc>) -> Option<String> {
        let recent = || self.0.iter().filter(|(at, _)| now - *at <= TimeDelta::hours(RECENT_HOURS));
        let count = |kind| recent().filter(|(_, round)| *round == kind).count();
        let (total, waited, read) = (recent().count(), count(Round::Waited), count(Round::ReadAndWaited));
        let (first, _) = recent().next()?;
        let idle = waited + read;
        (idle >= NOTICEABLE_ROUNDS && idle * 2 >= total).then(|| {
            let read = if read == 0 { String::new() } else { format!("，另外 {read} 轮读了新消息就接着等") };
            format!("\n\n从 {}（UTC）到现在，你想了 {total} 轮，其中 {waited} 轮除了继续等待没有做别的{read}。\n", first.format("%H:%M"))
        })
    }
}

/// The model request one history row belongs to.
fn request_of(item: &HistoryItem) -> Option<EntityId> {
    item.native_tool.as_ref().map(|fact| fact.exchange.request_id).or(item.assistant_request)
}

/// Rounds that only said an open wait goes on, one after another, become the
/// newest of them and a count. A model continues what its history shows most
/// often; the raw rows stay readable. A round with more to say is kept.
pub(super) fn fold_repeated_waiting(projection: Vec<Projected>, fresh: &[EntityId]) -> Vec<Projected> {
    // Per request: it continued a wait, and it did nothing else worth keeping.
    let mut rounds = HashMap::<EntityId, (bool, bool)>::new();
    for projected in &projection {
        let Projected::Event(item) = projected else { continue; };
        let Some(request) = request_of(item) else { continue; };
        let (waited, plain) = rounds.entry(request).or_insert((false, true));
        match (&item.kind, &item.native_tool) {
            (ItemKind::ToolCall { .. }, Some(call)) => {
                let continued = call.name == "semantic_wait" && serde_json::from_str::<serde_json::Value>(&item.text)
                    .is_ok_and(|arguments| arguments["action"] == "continue");
                *waited |= continued;
                *plain &= continued;
            }
            (ItemKind::Assistant { cancelled: false }, _) => *plain &= item.text.chars().count() <= SHORT_CHARS,
            (ItemKind::Assistant { cancelled: true }, _) => *plain = false,
            _ => {}
        }
        *plain &= !fresh.contains(&item.at.event_id);
    }
    let only_waited: HashSet<EntityId> = rounds.into_iter()
        .filter_map(|(request, (waited, plain))| (waited && plain).then_some(request)).collect();
    let round = |projected: &Projected| match projected {
        Projected::Event(item) => request_of(item).filter(|request| only_waited.contains(request)),
        _ => None,
    };
    let mut folded = Vec::with_capacity(projection.len());
    let mut run = Vec::<(EntityId, Projected)>::new();
    let flush = |folded: &mut Vec<Projected>, run: &mut Vec<(EntityId, Projected)>| {
        let Some(newest) = run.last().map(|(request, _)| *request) else { return };
        let earlier: Vec<_> = run.iter().filter(|(request, _)| *request != newest).collect();
        let count = earlier.iter().map(|(request, _)| *request).collect::<HashSet<_>>().len();
        let seq = |entry: Option<&&(EntityId, Projected)>| match entry { Some((_, Projected::Event(item))) => item.at.seq, _ => 0 };
        if count > 0 {
            folded.push(Projected::Note { from: seq(earlier.first()), to: seq(earlier.last()),
                text: format!("这里还有 {count} 轮，你都只写了继续等待，没有做别的。") });
        }
        folded.extend(run.drain(..).filter(|(request, _)| *request == newest).map(|(_, projected)| projected));
    };
    for projected in projection {
        match round(&projected) {
            Some(request) => run.push((request, projected)),
            None => { flush(&mut folded, &mut run); folded.push(projected); }
        }
    }
    flush(&mut folded, &mut run);
    folded
}

/// No action at all, or only the word that an open wait goes on and what
/// became of the messages it read.
fn only_waited(output: &ParsedOutput) -> bool {
    output.controls.iter().all(|control| matches!(&control.action,
        OutputAction::SemanticWait { change: SemanticWaitChange::Continue { .. }, .. } | OutputAction::Dispose { .. }))
}

pub(super) fn has_tool_error(output: &ParsedOutput) -> bool {
    output
        .controls
        .iter()
        .any(|control| matches!(&control.action, OutputAction::ToolError { .. }))
}

pub(super) fn chose_quiet(output: &ParsedOutput) -> bool {
    output
        .controls
        .iter()
        .any(|control| matches!(&control.action, OutputAction::SemanticWait { quiet: true, .. }))
}

/// Bounded backoff schedule when consecutive steps produce `ToolError` while
/// requesting or holding a quiet wait.
/// - Streak 1: immediate wakeup (`0s`) so the subject can remedy the rejected call right away.
/// - Streak 2–3: short cancellable backoff (`2s`, `5s`), always capped by the active wait's original deadline.
/// - Streak >= 4: returns `None` to stop blocking quiet and prevent an unbounded spin loop.
pub(super) fn tool_error_backoff(streak: u32) -> Option<Duration> {
    match streak {
        0 | 1 => Some(Duration::ZERO),
        2 => Some(Duration::from_secs(2)),
        3 => Some(Duration::from_secs(5)),
        _ => None,
    }
}

/// The wait the subject wants quiet in after this round. Choosing it once holds
/// for that whole wait: being woken to read something does not undo it.
pub(super) fn quiet_wait(
    earlier: Option<EntityId>, wait: Option<&SemanticWait>, output: &ParsedOutput,
) -> Option<EntityId> {
    let wait = wait.filter(|wait| wait.is_active())?.wait_id;
    (chose_quiet(output) || earlier == Some(wait)).then_some(wait)
}

/// Keep an already-latched quiet wait without adopting a fresh `quiet=true`
/// from a step that also produced a `ToolError`.
pub(super) fn quiet_wait_preserving_existing(
    earlier: Option<EntityId>,
    wait: Option<&SemanticWait>,
) -> Option<EntityId> {
    let wait = wait.filter(|wait| wait.is_active())?.wait_id;
    (earlier == Some(wait)).then_some(wait)
}

/// Whether the quiet begins (again) right after this round. A round that acted
/// (an answer on the web is in the text), had a rejected tool call, or had
/// more on its mind is followed by another thought first.
pub(super) fn settles(output: &ParsedOutput, events: &[InboxEvent]) -> bool {
    if has_tool_error(output) {
        return false;
    }
    chose_quiet(output) || Round::of(output, events) != Round::Acted && output.text.chars().count() <= SHORT_CHARS
}

/// Maximum Unicode scalar values preserved for the wait condition summary in
/// the single-line S0 status notice so long conditions never bloat every turn.
pub const MAX_WAIT_CONDITION_SUMMARY_CHARS: usize = 60;
const MAX_WAKE_FILTER_LIST_ITEMS: usize = 3;
const MAX_WAKE_FILTER_ITEM_CHARS: usize = 24;
const MAX_WAKE_FILTER_SUMMARY_CHARS: usize = 120;

/// Truncate and collapse whitespace in a wait condition to a bounded single line.
pub fn summarize_wait_condition(condition: &str, max_chars: usize) -> String {
    let mut normalized = String::new();
    let mut prev_space = false;
    for ch in condition.trim().chars() {
        if ch.is_whitespace() {
            if !prev_space {
                normalized.push(' ');
                prev_space = true;
            }
        } else {
            normalized.push(ch);
            prev_space = false;
        }
    }
    let mut chars = normalized.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

fn summarize_filter_list(label: &str, items: &[String]) -> Option<String> {
    if items.is_empty() {
        return None;
    }
    let shown: Vec<String> = items
        .iter()
        .take(MAX_WAKE_FILTER_LIST_ITEMS)
        .map(|item| summarize_wait_condition(item, MAX_WAKE_FILTER_ITEM_CHARS))
        .collect();
    let extra = items.len().saturating_sub(MAX_WAKE_FILTER_LIST_ITEMS);
    if extra > 0 {
        Some(format!("{label}=[{}…+{extra}]", shown.join(",")))
    } else {
        Some(format!("{label}=[{}]", shown.join(",")))
    }
}

/// Compact, single-line, strictly bounded summary of an active `WakeFilter`.
/// Returns `None` when the filter is unconstrained so normal turns pay zero extra bytes.
pub fn summarize_wake_filter(filter: &shenko_types::subject::WakeFilter) -> Option<String> {
    if filter.is_unconstrained() {
        return None;
    }
    let mut parts = Vec::new();
    if filter.mentions_only {
        parts.push("mentions_only=true".to_owned());
    }
    if let Some(part) = summarize_filter_list("include", &filter.include_chat_ids) {
        parts.push(part);
    }
    if let Some(part) = summarize_filter_list("exclude", &filter.exclude_chat_ids) {
        parts.push(part);
    }
    if let Some(part) = summarize_filter_list("sources", &filter.sources) {
        parts.push(part);
    }
    if parts.is_empty() {
        return None;
    }
    Some(summarize_wait_condition(
        &parts.join(", "),
        MAX_WAKE_FILTER_SUMMARY_CHARS,
    ))
}

/// Single-line S0 semantic-wait status injected into the per-step dynamic tail
/// only when `semantic_wait` is offered in this step's tool catalog.
///
/// Clearly distinguishes three states:
/// 1. Active (`SemanticWaitStatus::Active`)
/// 2. Just naturally expired (`SemanticWaitStatus::Expired` within
///    `ENDED_MENTION_MINUTES`)
/// 3. No active wait (`None`, `Ended`, or stale `Expired`)
pub fn wait_status_line(
    wait: Option<&SemanticWait>,
    is_quiet: bool,
    now: DateTime<Utc>,
) -> String {
    match wait {
        Some(wait) if matches!(wait.status, SemanticWaitStatus::Active) => {
            let remaining_secs = (wait.deadline_at - now).num_seconds().max(0);
            let summary =
                summarize_wait_condition(&wait.condition, MAX_WAIT_CONDITION_SUMMARY_CHARS);
            let filter_summary = wait.wake_filter.as_ref().and_then(summarize_wake_filter);
            let quiet_base = if is_quiet { "已静默" } else { "未静默" };
            let quiet_label = match filter_summary {
                Some(filter) => format!("{quiet_base}，wake_filter={filter}"),
                None => quiet_base.to_owned(),
            };
            let continue_hint = if is_quiet {
                "维持等待可不调用或仅传 action=\"continue\"（不传 condition/max_wait_secs）"
            } else {
                "维持等待可不调用或传 action=\"continue\"（要静默加 quiet=true，不传 condition/max_wait_secs）"
            };
            format!(
                "\n当前语义等待：进行中（剩余约 {remaining_secs} 秒，{quiet_label}，条件：{summary}）；无需重复 start；{continue_hint}；变更条件用 action=\"replace\"（需带 reason）；结束用 action=\"end\"（需带 reason）。\n"
            )
        }
        Some(wait)
            if matches!(wait.status, SemanticWaitStatus::Expired { .. })
                && now - wait.last_observed_at <= TimeDelta::minutes(ENDED_MENTION_MINUTES) =>
        {
            let summary =
                summarize_wait_condition(&wait.condition, MAX_WAIT_CONDITION_SUMMARY_CHARS);
            format!(
                "\n当前语义等待：当前无活动等待（上一轮等待已到时限结束，原条件：{summary}）；若需再等请用 action=\"start\"，不要调 continue/replace。\n"
            )
        }
        Some(wait)
            if matches!(wait.status, SemanticWaitStatus::Ended { .. })
                && now - wait.last_observed_at <= TimeDelta::minutes(ENDED_MENTION_MINUTES) =>
        {
            "\n当前语义等待：当前无活动等待（上一轮等待已结束）；如需等待请用 action=\"start\"（勿调 continue/replace/end）。\n"
                .to_owned()
        }
        _ => {
            "\n当前语义等待：当前无活动等待；如需等待请用 action=\"start\"（勿调 continue/replace/end）。\n"
                .to_owned()
        }
    }
}

/// The quiet the subject chose for one wait, from the round it settles in. It lives in this process only: after a
/// restart the subject is simply awake.
pub(super) struct Quiet {
    since: DateTime<Utc>,
    read_up_to: u64,
    began: Instant,
    pub(super) at_most: Duration,
    ignore_wake_filter: bool,
}

impl Quiet {
    pub(super) fn until(wait: &SemanticWait, read_up_to: Option<u64>, now: DateTime<Utc>) -> Self {
        Self {
            since: now,
            read_up_to: read_up_to.unwrap_or_default(),
            began: Instant::now(),
            at_most: (wait.deadline_at - now).to_std().unwrap_or_default(),
            ignore_wake_filter: false,
        }
    }

    /// Bounded cancellable backoff after repeated `ToolError` rejections.
    /// Never exceeds the active wait's original deadline and ignores any
    /// wake filter so fresh input wakes the subject immediately.
    pub(super) fn backoff(
        wait: &SemanticWait,
        read_up_to: Option<u64>,
        now: DateTime<Utc>,
        max_backoff: Duration,
    ) -> Self {
        let remaining = (wait.deadline_at - now).to_std().unwrap_or_default();
        Self {
            since: now,
            read_up_to: read_up_to.unwrap_or_default(),
            began: Instant::now(),
            at_most: remaining.min(max_backoff),
            ignore_wake_filter: true,
        }
    }
}

/// One tick of a chosen quiet. `false` once the subject should think again:
/// something happened, the time it set is up, or it never chose to be quiet.
pub(super) async fn stay_quiet(state: &mut SubjectLoopState) -> Result<bool, ShenkoError> {
    let Some(quiet) = &state.quiet else { return Ok(false); };
    let left = quiet.at_most.saturating_sub(quiet.began.elapsed());
    let wake_filter = (!quiet.ignore_wake_filter)
        .then(|| state.semantic_wait.as_ref().and_then(|wait| wait.wake_filter.as_ref()))
        .flatten();
    let news = state.store.quiet_subject_has_news_with_filter(
        state.agent_id, &state.head.branch_id, quiet.read_up_to, quiet.since, wake_filter,
    )?;
    if news || left.is_zero() || state.inbox.is_closing() {
        tracing::info!(
            news,
            quiet_ms = quiet.began.elapsed().as_millis() as u64,
            at_most_ms = quiet.at_most.as_millis() as u64,
            "the subject thinks again after the quiet it chose"
        );
        state.quiet = None;
        return Ok(false);
    }
    let look = LOOK_MS.min(u64::try_from(left.as_millis()).unwrap_or(LOOK_MS)).max(1);
    // A wake can be the first copy of an input: keep it before looking again.
    for event in state.inbox.recv_batch(usize::MAX, look).await {
        state.store.retain_inbox_event(state.agent_id, &event)?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mostly_waiting_is_told_and_doing_things_is_not() {
        let start = Utc::now();
        let at = |minute: i64| start + TimeDelta::minutes(minute);
        let mut rounds = RecentRounds::default();
        for minute in 0..9 { rounds.record(at(minute), if minute < 6 { Round::Waited } else { Round::ReadAndWaited }); }
        assert_eq!(rounds.text(at(9)), None);
        for minute in 9..12 { rounds.record(at(minute), if minute == 10 { Round::Acted } else { Round::Waited }); }
        assert!(rounds.text(at(12)).unwrap().contains("你想了 12 轮，其中 8 轮除了继续等待没有做别的，另外 3 轮读了新消息就接着等。"));
        // Everything old enough falls out, also without a new round.
        assert_eq!(rounds.text(at(200)), None);
    }

    #[test]
    fn wait_status_line_renders_three_states_single_line_and_truncates_long_condition() {
        use shenko_types::{
            commit::CommitRef,
            ids::LedgerSeq,
            object::{Digest, ObjectRef, SchemaRef},
            subject::WakeFilter,
        };

        let now = Utc::now();
        let make_wait = |condition: &str,
                         status: SemanticWaitStatus,
                         deadline_offset_secs: i64,
                         last_observed_offset_secs: i64,
                         wake_filter: Option<WakeFilter>| {
            let commit = CommitRef::new(EntityId::new(), LedgerSeq(1));
            SemanticWait {
                wait_id: EntityId::new(),
                condition: condition.to_owned(),
                started_at: now - TimeDelta::seconds(100),
                deadline_at: now + TimeDelta::seconds(deadline_offset_secs),
                context_ref: ObjectRef {
                    digest: Digest::blake3(b"ctx"),
                    bytes: 3,
                    media_type: "application/json".into(),
                    store_namespace: "test".into(),
                    locator: "cas/ctx".into(),
                    codec: SchemaRef {
                        name: "raw".into(),
                        major: 1,
                        digest: Digest::blake3(b"raw"),
                    },
                },
                model_binding_digest: Digest::blake3(b"binding"),
                status,
                last_observed_at: now + TimeDelta::seconds(last_observed_offset_secs),
                created_step_id: EntityId::new(),
                updated_commit: commit,
                wake_filter,
            }
        };

        // 1. Active wait with long multi-line condition and quiet=true + wake_filter.
        let long_condition = format!("等待夜间打包完成\n{}", "子任务状态检查".repeat(20));
        let active = make_wait(
            &long_condition,
            SemanticWaitStatus::Active,
            480,
            0,
            Some(WakeFilter {
                mentions_only: true,
                include_chat_ids: vec!["chat_a".into(), "chat_b".into()],
                exclude_chat_ids: vec!["chat_muted".into()],
                sources: vec!["web_ui".into()],
            }),
        );
        let active_quiet = wait_status_line(Some(&active), true, now);
        assert_eq!(active_quiet.trim().lines().count(), 1, "{active_quiet}");
        assert!(active_quiet.contains("进行中"), "{active_quiet}");
        assert!(active_quiet.contains("剩余约 480 秒"), "{active_quiet}");
        assert!(
            active_quiet.contains("已静默，wake_filter=mentions_only=true, include=[chat_a,chat_b], exclude=[chat_muted], sources=[web_ui]"),
            "{active_quiet}"
        );
        assert!(active_quiet.contains('…'), "long condition must truncate: {active_quiet}");
        assert!(active_quiet.len() < 700, "bounded byte budget: {}", active_quiet.len());
        assert!(active_quiet.contains("无需重复 start"), "{active_quiet}");
        assert!(active_quiet.contains("action=\"continue\""), "{active_quiet}");
        assert!(active_quiet.contains("不传 condition/max_wait_secs"), "{active_quiet}");
        assert!(active_quiet.contains("action=\"replace\""), "{active_quiet}");
        assert!(active_quiet.contains("reason"), "{active_quiet}");

        // Even when awake (e.g., after restart), configured wake_filter remains visible.
        let active_awake = wait_status_line(Some(&active), false, now);
        assert_eq!(active_awake.trim().lines().count(), 1, "{active_awake}");
        assert!(active_awake.contains("未静默，wake_filter=mentions_only=true"), "{active_awake}");

        // Overlong wake_filter lists with embedded newlines stay single-line and strictly bounded.
        let huge_filter = make_wait(
            "短条件",
            SemanticWaitStatus::Active,
            300,
            0,
            Some(WakeFilter {
                mentions_only: true,
                include_chat_ids: (0..12)
                    .map(|i| format!("chat_{i}\n{}", "x".repeat(40)))
                    .collect(),
                exclude_chat_ids: (0..8).map(|i| format!("mute_{i}")).collect(),
                sources: vec!["web_ui".into(), "qq".into(), "feishu".into(), "ilink".into()],
            }),
        );
        let huge_line = wait_status_line(Some(&huge_filter), true, now);
        assert_eq!(huge_line.trim().lines().count(), 1, "{huge_line}");
        assert!(huge_line.contains("wake_filter=mentions_only=true"), "{huge_line}");
        assert!(huge_line.contains("+9]") || huge_line.contains('…'), "{huge_line}");
        assert!(huge_line.len() < 640, "huge wake_filter must stay bounded: {}", huge_line.len());

        // Unconstrained WakeFilter emits no wake_filter= clutter.
        let unconstrained = make_wait(
            "短条件",
            SemanticWaitStatus::Active,
            300,
            0,
            Some(WakeFilter::default()),
        );
        let unconstrained_line = wait_status_line(Some(&unconstrained), true, now);
        assert!(!unconstrained_line.contains("wake_filter="), "{unconstrained_line}");

        // 2. Just naturally expired wait (within ENDED_MENTION_MINUTES).
        let just_expired = make_wait(
            "等待发布验收",
            SemanticWaitStatus::Expired {
                reason: "semantic wait deadline reached".into(),
            },
            -10,
            -5,
            None,
        );
        let expired_line = wait_status_line(Some(&just_expired), false, now);
        assert_eq!(expired_line.trim().lines().count(), 1, "{expired_line}");
        assert!(expired_line.contains("当前无活动等待（上一轮等待已到时限结束"), "{expired_line}");
        assert!(expired_line.contains("action=\"start\""), "{expired_line}");
        assert!(expired_line.contains("不要调 continue/replace"), "{expired_line}");

        // 3. No active wait (None, recent Ended, and stale Expired > ENDED_MENTION_MINUTES).
        let none_line = wait_status_line(None, false, now);
        assert_eq!(none_line.trim().lines().count(), 1, "{none_line}");
        assert!(none_line.contains("当前无活动等待；"), "{none_line}");
        assert!(none_line.contains("action=\"start\""), "{none_line}");
        assert!(none_line.contains("勿调 continue/replace/end"), "{none_line}");

        let stale_expired = make_wait(
            "很久以前的等待",
            SemanticWaitStatus::Expired {
                reason: "semantic wait deadline reached".into(),
            },
            -1200,
            -900,
            None,
        );
        assert_eq!(wait_status_line(Some(&stale_expired), false, now), none_line);

        let ended = make_wait(
            "已手动结束",
            SemanticWaitStatus::Ended {
                reason: "任务完成".into(),
            },
            300,
            -5,
            None,
        );
        let ended_line = wait_status_line(Some(&ended), false, now);
        assert_eq!(ended_line.trim().lines().count(), 1, "{ended_line}");
        assert!(ended_line.contains("当前无活动等待（上一轮等待已结束）"), "{ended_line}");
        assert!(ended_line.contains("勿调 continue/replace/end"), "{ended_line}");
    }
}
