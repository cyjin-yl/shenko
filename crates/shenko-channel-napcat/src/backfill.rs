//! Read-only NapCat/OneBot v11 history backfill for `IngressGap` intervals.
//!
//! When the WebSocket reconnects after a drop or process restart, NapCat does
//! not replay missed push frames. This module performs a bounded, strictly
//! read-only sweep (`get_recent_contact`, `get_group_msg_history`,
//! `get_friend_msg_history`) over the newly opened socket before handing the
//! stream to the steady-state loop:
//!
//! - Live `post_type` frames arriving while queries are in flight are buffered
//!   and flushed through `IngressSpool::ingest` right after the sorted history
//!   slice, preserving chronological order and strong `source_identity` dedup.
//! - Only incoming `post_type == "message"` frames (excluding the bot's own
//!   account echoes) within `[window_start - skew, now]` are admitted.
//! - Gaps transition to `GapStatus::Acknowledged` only when every query
//!   succeeds without lookback clamping or page truncation; any error,
//!   timeout, or truncation settles them honestly as `GapStatus::FilledPartially`.

use std::collections::HashSet;
use std::time::Duration;

use chrono::{DateTime, Utc};
use futures::{Sink, SinkExt, Stream, StreamExt};
use serde_json::{Value, json};
use shenko_types::ids::EntityId;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite::{self, Message};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::client::{ContactQuery, OneBotAction};
use crate::spool::{GapStatus, IngressGap, IngressSpool, Ingested};

/// Maximum number of recent conversations requested from `get_recent_contact`.
pub const BACKFILL_RECENT_CONTACT_LIMIT: usize = 20;
/// Maximum number of messages requested per active conversation.
pub const BACKFILL_MESSAGES_PER_CHAT: usize = 20;
/// Per-query response wait timeout during inline reconnect backfill.
pub const BACKFILL_QUERY_TIMEOUT: Duration = Duration::from_secs(3);
/// Total wall-clock budget for one reconnect backfill sweep.
pub const BACKFILL_TOTAL_BUDGET: Duration = Duration::from_secs(10);
/// Small overlap before `disconnected_at` to tolerate clock skew; `spool.ingest`
/// deduplicates any overlap cleanly via strong `source_identity`.
pub const BACKFILL_CLOCK_SKEW_SECS: i64 = 5;
/// Hard ceiling on lookback duration; longer outages settle honestly as
/// `GapStatus::FilledPartially`.
pub const MAX_BACKFILL_LOOKBACK_SECS: i64 = 24 * 60 * 60;

/// Summary of one completed inline backfill sweep.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackfillSummary {
    pub status: GapStatus,
    pub chats_checked: usize,
    pub messages_fetched: usize,
    pub messages_ingested: usize,
    pub live_buffered: usize,
}

/// Control outcome returned to `NapCatClient::connection_loop`.
pub(crate) enum BackfillOutcome {
    Completed(BackfillSummary),
    Disconnected,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ChatKind {
    Group,
    Private,
}

struct ChatCandidate {
    kind: ChatKind,
    peer_uin: u64,
    latest_msg: Option<Value>,
}

enum QueryResult {
    Response(Value),
    TimedOut,
    Disconnected,
    Cancelled,
}

/// Reconcile `Reconciling` gaps over the freshly opened WebSocket stream.
///
/// Propagates `Err` only on durable spool failures (never hiding storage loss).
/// Network drops and cancellation flush any buffered live frames into the spool
/// and return `BackfillOutcome::Disconnected` / `Cancelled`, leaving the gaps
/// in `Reconciling` for the next connection attempt.
pub(crate) async fn reconcile_reconnecting_gaps<S>(
    ws_stream: &mut S,
    spool: &IngressSpool,
    bot_qq: u64,
    gaps: &[IngressGap],
    cancel: &CancellationToken,
) -> anyhow::Result<BackfillOutcome>
where
    S: Stream<Item = Result<Message, tungstenite::Error>>
        + Sink<Message, Error = tungstenite::Error>
        + Unpin,
{
    let Some(earliest) = gaps.iter().map(|gap| gap.disconnected_at).min() else {
        return Ok(BackfillOutcome::Completed(BackfillSummary {
            status: GapStatus::Acknowledged,
            chats_checked: 0,
            messages_fetched: 0,
            messages_ingested: 0,
            live_buffered: 0,
        }));
    };

    let now = Utc::now();
    let min_allowed = now - chrono::Duration::seconds(MAX_BACKFILL_LOOKBACK_SECS);
    let (window_start, mut complete) = if earliest < min_allowed {
        (min_allowed, false)
    } else {
        (earliest, true)
    };
    let cutoff_ts = window_start
        .timestamp()
        .saturating_sub(BACKFILL_CLOCK_SKEW_SECS);
    let total_deadline = Instant::now() + BACKFILL_TOTAL_BUDGET;
    let gap_ids: Vec<EntityId> = gaps.iter().map(|gap| gap.gap_id).collect();
    let mut live_buffer: Vec<Value> = Vec::new();
    let mut collected: Vec<Value> = Vec::new();
    let mut chats_checked = 0usize;

    let recent = ContactQuery::Recent { count: BACKFILL_RECENT_CONTACT_LIMIT };
    let recent_response = query_inline(
        ws_stream,
        recent.action(),
        recent.params(),
        total_deadline,
        &mut live_buffer,
        cancel,
    )
    .await?;

    let recent_value = match recent_response {
        QueryResult::Response(value) => value,
        QueryResult::TimedOut => {
            warn!("NapCat backfill: get_recent_contact timed out");
            return finish_backfill(
                spool,
                &gap_ids,
                GapStatus::FilledPartially,
                0,
                collected,
                live_buffer,
            );
        }
        QueryResult::Disconnected => {
            flush_live_buffer(spool, &mut live_buffer)?;
            return Ok(BackfillOutcome::Disconnected);
        }
        QueryResult::Cancelled => {
            flush_live_buffer(spool, &mut live_buffer)?;
            return Ok(BackfillOutcome::Cancelled);
        }
    };

    if !is_ok_response(&recent_value) {
        warn!(
            retcode = recent_value
                .get("retcode")
                .and_then(serde_json::Value::as_i64),
            "NapCat backfill: get_recent_contact returned non-ok status"
        );
        return finish_backfill(
            spool,
            &gap_ids,
            GapStatus::FilledPartially,
            0,
            collected,
            live_buffer,
        );
    }

    let Some(entries) = recent_value.get("data").and_then(Value::as_array) else {
        warn!("NapCat backfill: get_recent_contact response missing array data");
        return finish_backfill(
            spool,
            &gap_ids,
            GapStatus::FilledPartially,
            0,
            collected,
            live_buffer,
        );
    };

    let candidates = select_chat_candidates(entries, cutoff_ts);

    for candidate in candidates {
        if Instant::now() >= total_deadline {
            warn!("NapCat backfill: total budget reached before checking all active chats");
            complete = false;
            break;
        }
        chats_checked += 1;

        let query = match candidate.kind {
            ChatKind::Group => ContactQuery::GroupHistory { group_id: candidate.peer_uin, count: BACKFILL_MESSAGES_PER_CHAT, message_seq: None },
            ChatKind::Private => ContactQuery::PrivateHistory { user_id: candidate.peer_uin, count: BACKFILL_MESSAGES_PER_CHAT, message_seq: None },
        };
        let (action, params) = (query.action(), query.params());

        match query_inline(
            ws_stream,
            action,
            params,
            total_deadline,
            &mut live_buffer,
            cancel,
        )
        .await?
        {
            QueryResult::Response(value) => {
                if !is_ok_response(&value) {
                    warn!(
                        action,
                        peer = candidate.peer_uin,
                        retcode = value.get("retcode").and_then(serde_json::Value::as_i64),
                        "NapCat backfill: history query failed"
                    );
                    complete = false;
                    if let Some(latest) = candidate
                        .latest_msg
                        .filter(|msg| is_eligible_message(msg, bot_qq, cutoff_ts))
                    {
                        collected.push(latest);
                    }
                    continue;
                }
                let Some(messages) = value
                    .get("data")
                    .and_then(|data| data.get("messages"))
                    .and_then(Value::as_array)
                else {
                    warn!(
                        action,
                        peer = candidate.peer_uin,
                        "NapCat backfill: history response missing data.messages array"
                    );
                    complete = false;
                    if let Some(latest) = candidate
                        .latest_msg
                        .filter(|msg| is_eligible_message(msg, bot_qq, cutoff_ts))
                    {
                        collected.push(latest);
                    }
                    continue;
                };

                // If the page is full and even its oldest message falls inside
                // the offline window, older missed messages may exist beyond
                // the single-page bound; mark the gap partially filled honestly.
                if messages.len() >= BACKFILL_MESSAGES_PER_CHAT {
                    let oldest_in_page = messages.iter().filter_map(message_time_secs).min();
                    if oldest_in_page.is_none_or(|ts| ts >= cutoff_ts) {
                        complete = false;
                    }
                }

                for msg in messages {
                    if is_eligible_message(msg, bot_qq, cutoff_ts) {
                        collected.push(msg.clone());
                    }
                }
            }
            QueryResult::TimedOut => {
                warn!(
                    action,
                    peer = candidate.peer_uin,
                    "NapCat backfill: history query timed out"
                );
                complete = false;
                if let Some(latest) = candidate
                    .latest_msg
                    .filter(|msg| is_eligible_message(msg, bot_qq, cutoff_ts))
                {
                    collected.push(latest);
                }
            }
            QueryResult::Disconnected => {
                // Persist anything already collected plus buffered live frames
                // before returning so no wire observation is lost; leave gaps
                // Reconciling so the next reconnect completes the sweep.
                ingest_collected(spool, collected)?;
                flush_live_buffer(spool, &mut live_buffer)?;
                return Ok(BackfillOutcome::Disconnected);
            }
            QueryResult::Cancelled => {
                ingest_collected(spool, collected)?;
                flush_live_buffer(spool, &mut live_buffer)?;
                return Ok(BackfillOutcome::Cancelled);
            }
        }
    }

    let status = if complete {
        GapStatus::Acknowledged
    } else {
        GapStatus::FilledPartially
    };
    finish_backfill(spool, &gap_ids, status, chats_checked, collected, live_buffer)
}

fn finish_backfill(
    spool: &IngressSpool,
    gap_ids: &[EntityId],
    status: GapStatus,
    chats_checked: usize,
    collected: Vec<Value>,
    mut live_buffer: Vec<Value>,
) -> anyhow::Result<BackfillOutcome> {
    let messages_fetched = collected.len();
    let messages_ingested = ingest_collected(spool, collected)?;
    let live_buffered = live_buffer.len();
    flush_live_buffer(spool, &mut live_buffer)?;
    spool.settle_reconciling_gaps(gap_ids, status)?;
    let summary = BackfillSummary {
        status,
        chats_checked,
        messages_fetched,
        messages_ingested,
        live_buffered,
    };
    Ok(BackfillOutcome::Completed(summary))
}

fn ingest_collected(spool: &IngressSpool, mut collected: Vec<Value>) -> anyhow::Result<usize> {
    collected.sort_by_key(message_sort_key);
    let mut ingested = 0usize;
    for msg in collected {
        if matches!(spool.ingest(msg)?, Ingested::Event(_)) {
            ingested += 1;
        }
    }
    Ok(ingested)
}

fn flush_live_buffer(spool: &IngressSpool, live_buffer: &mut Vec<Value>) -> anyhow::Result<()> {
    for frame in live_buffer.drain(..) {
        spool.ingest(frame)?;
    }
    Ok(())
}

async fn query_inline<S>(
    ws_stream: &mut S,
    action: &str,
    params: Value,
    total_deadline: Instant,
    live_buffer: &mut Vec<Value>,
    cancel: &CancellationToken,
) -> anyhow::Result<QueryResult>
where
    S: Stream<Item = Result<Message, tungstenite::Error>>
        + Sink<Message, Error = tungstenite::Error>
        + Unpin,
{
    let echo = format!("backfill-{}", uuid::Uuid::new_v4());
    let frame = OneBotAction {
        action: action.to_string(),
        params,
        echo: Some(echo.clone()),
    };
    let payload = serde_json::to_string(&frame)?;
    if let Err(err) = ws_stream.send(Message::Text(payload.into())).await {
        warn!(action, err = %err, "NapCat backfill: send failed");
        return Ok(QueryResult::Disconnected);
    }

    let query_deadline = total_deadline.min(Instant::now() + BACKFILL_QUERY_TIMEOUT);
    loop {
        let now = Instant::now();
        if now >= query_deadline {
            return Ok(QueryResult::TimedOut);
        }
        let remaining = query_deadline.saturating_duration_since(now);
        let Some(next) = cancel
            .run_until_cancelled(tokio::time::timeout(remaining, ws_stream.next()))
            .await
        else {
            return Ok(QueryResult::Cancelled);
        };
        match next {
            Err(_) => return Ok(QueryResult::TimedOut),
            Ok(Some(Ok(Message::Text(text)))) => {
                let value: Value = match serde_json::from_str(&text) {
                    Ok(v) => v,
                    Err(err) => {
                        warn!(err = %err, "NapCat backfill: non-JSON message");
                        continue;
                    }
                };
                if value.get("post_type").is_some() {
                    live_buffer.push(value);
                } else if value.get("echo").and_then(Value::as_str) == Some(echo.as_str()) {
                    return Ok(QueryResult::Response(value));
                } else {
                    debug!("NapCat backfill: ignoring unmatched non-event frame");
                }
            }
            Ok(Some(Ok(Message::Close(_)))) | Ok(None) => {
                warn!("NapCat backfill: connection closed mid-query");
                return Ok(QueryResult::Disconnected);
            }
            Ok(Some(Err(err))) => {
                warn!(err = %err, "NapCat backfill: WS error mid-query");
                return Ok(QueryResult::Disconnected);
            }
            Ok(Some(Ok(_))) => {}
        }
    }
}

fn select_chat_candidates(entries: &[Value], cutoff_ts: i64) -> Vec<ChatCandidate> {
    let mut seen: HashSet<(ChatKind, u64)> = HashSet::new();
    let mut out = Vec::new();
    for entry in entries {
        let Some((kind, peer_uin, msg_time, latest_msg)) = recent_entry(entry) else { continue; };
        if msg_time.is_some_and(|ts| ts < cutoff_ts) {
            continue;
        }
        if seen.insert((kind, peer_uin)) {
            out.push(ChatCandidate {
                kind,
                peer_uin,
                latest_msg: latest_msg.cloned(),
            });
        }
    }
    out
}

fn recent_entry(entry: &Value) -> Option<(ChatKind, u64, Option<i64>, Option<&Value>)> {
    let peer = entry.get("peerUin").or_else(|| entry.get("peer_uin")).and_then(parse_u64).filter(|id| *id > 0)?;
    let latest = entry.get("lastestMsg").or_else(|| entry.get("latestMsg")).filter(|v| v.is_object());
    let kind = classify_chat_kind(entry, latest)?;
    let time = entry.get("msgTime").or_else(|| entry.get("msg_time")).and_then(parse_i64)
        .or_else(|| latest.and_then(message_time_secs));
    Some((kind, peer, time, latest))
}

/// 与补录使用同一份平台会话标识和时间解码。列表只公开会话坐标。
pub fn recent_conversation(entry: &Value) -> Option<Value> {
    let (kind, peer, time, _) = recent_entry(entry)?;
    Some(json!({"audience": match kind { ChatKind::Group => "group", ChatKind::Private => "private" },
        "id": peer.to_string(), "occurred_at": time.and_then(|ts| DateTime::from_timestamp(ts, 0))}))
}

fn classify_chat_kind(entry: &Value, latest_msg: Option<&Value>) -> Option<ChatKind> {
    if let Some(chat_type) = entry
        .get("chatType")
        .or_else(|| entry.get("chat_type"))
        .and_then(parse_i64)
    {
        return match chat_type {
            2 => Some(ChatKind::Group),
            1 | 100 => Some(ChatKind::Private),
            _ => None,
        };
    }
    match latest_msg
        .and_then(|msg| msg.get("message_type"))
        .and_then(Value::as_str)
    {
        Some("group") => Some(ChatKind::Group),
        Some("private") => Some(ChatKind::Private),
        _ => None,
    }
}

fn is_ok_response(value: &Value) -> bool {
    let retcode = value.get("retcode").and_then(Value::as_i64);
    let status = value.get("status").and_then(Value::as_str);
    retcode == Some(0) && status != Some("failed")
}

fn is_eligible_message(msg: &Value, bot_qq: u64, cutoff_ts: i64) -> bool {
    if msg.get("post_type").and_then(Value::as_str) != Some("message") {
        return false;
    }
    if bot_qq > 0 {
        let sender = msg
            .get("user_id")
            .and_then(parse_u64)
            .or_else(|| msg.pointer("/sender/user_id").and_then(parse_u64));
        if sender == Some(bot_qq) {
            return false;
        }
    }
    match message_time_secs(msg) {
        Some(ts) => ts >= cutoff_ts,
        None => false,
    }
}

fn message_time_secs(msg: &Value) -> Option<i64> {
    msg.get("time").and_then(parse_i64)
}

fn message_sort_key(msg: &Value) -> (i64, i128, String) {
    let time = message_time_secs(msg).unwrap_or(0);
    let seq = msg
        .get("message_seq")
        .and_then(parse_i128)
        .or_else(|| msg.get("message_id").and_then(parse_i128))
        .unwrap_or(0);
    let id_str = msg
        .get("message_id")
        .map(|v| match v {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default();
    (time, seq, id_str)
}

fn parse_u64(value: &Value) -> Option<u64> {
    match value {
        Value::Number(n) => n.as_u64(),
        Value::String(s) => s.trim().parse::<u64>().ok(),
        _ => None,
    }
}

fn parse_i64(value: &Value) -> Option<i64> {
    match value {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn parse_i128(value: &Value) -> Option<i128> {
    match value {
        Value::Number(n) => n
            .as_i64()
            .map(i128::from)
            .or_else(|| n.as_u64().map(i128::from)),
        Value::String(s) => s.trim().parse::<i128>().ok(),
        _ => None,
    }
}

/// Choose the disconnect anchor timestamp for a process startup gap.
///
/// When an `Open` gap already exists (e.g. from a clean shutdown), the new
/// startup gap takes `now` because the existing `Open` gap already preserves
/// the earlier disconnect timestamp. When no `Open` gap exists (e.g. after a
/// sudden crash), anchor to the last durably observed event/heartbeat when
/// available so reconnect backfill covers the full crash interval.
pub(crate) fn startup_disconnect_anchor(
    existing_gaps: &[IngressGap],
    last_observed: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> DateTime<Utc> {
    if existing_gaps.iter().any(|gap| gap.status == GapStatus::Open) {
        now
    } else {
        last_observed.map_or(now, |observed| observed.min(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::NapCatClient;
    use crate::config::NapCatConfig;
    use std::sync::atomic::{AtomicBool, Ordering};
    use tokio::sync::oneshot;

    struct Scratch(std::path::PathBuf);
    impl Scratch {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!("shenko-backfill-{label}-{}", EntityId::new()));
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
        fn db(&self) -> std::path::PathBuf {
            self.0.join("ingress.sqlite")
        }
    }
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[tokio::test]
    async fn reconnect_backfills_missed_group_and_private_messages_in_order_and_dedups() {
        let scratch = Scratch::new("ok");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = NapCatConfig {
            ws_url: format!("ws://{}", listener.local_addr().unwrap()),
            bot_qq: 3914024488,
            reconnect_interval_ms: 40,
            backfill_on_reconnect: true,
            ..Default::default()
        };
        let (client, mut rx, actions) =
            NapCatClient::open_persistent(config.clone(), scratch.db()).unwrap();
        let now_ts = Utc::now().timestamp();

        let msg_100 = json!({
            "post_type": "message", "message_type": "group", "group_id": 121u64,
            "user_id": 1001u64, "message_id": 100i64, "message_seq": 100i64,
            "time": now_ts - 2, "raw_message": "before-drop"
        });
        let msg_old = json!({
            "post_type": "message", "message_type": "group", "group_id": 121u64,
            "user_id": 1001u64, "message_id": 90i64, "message_seq": 90i64,
            "time": now_ts - 3600, "raw_message": "ancient-before-gap"
        });
        let msg_101 = json!({
            "post_type": "message", "message_type": "group", "group_id": 121u64,
            "user_id": 1002u64, "message_id": 101i64, "message_seq": 101i64,
            "time": now_ts, "raw_message": "missed-group"
        });
        let msg_201 = json!({
            "post_type": "message", "message_type": "private",
            "user_id": 1293883574u64, "message_id": 201i64, "message_seq": 201i64,
            "time": now_ts + 1, "raw_message": "missed-private"
        });
        let msg_self_echo = json!({
            "post_type": "message_sent", "message_type": "private",
            "user_id": 3914024488u64, "message_id": 202i64, "message_seq": 202i64,
            "time": now_ts + 1, "raw_message": "own-echo-skip"
        });
        let msg_102_live = json!({
            "post_type": "message", "message_type": "group", "group_id": 121u64,
            "user_id": 1003u64, "message_id": 102i64, "message_seq": 102i64,
            "time": now_ts + 2, "raw_message": "live-during-backfill"
        });

        let inactive_queried = std::sync::Arc::new(AtomicBool::new(false));
        let inactive_queried_server = std::sync::Arc::clone(&inactive_queried);
        let (drop_tx, drop_rx) = oneshot::channel::<()>();
        let (done_tx, done_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            // Connection 1: push live msg_100, then wait for client receipt and drop socket.
            {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
                ws.send(Message::Text(msg_100.to_string().into())).await.unwrap();
                let _ = drop_rx.await;
            }
            // Connection 2: answer get_recent_contact + per-chat history queries,
            // and push a live message while backfill is in flight.
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let action = req["action"].as_str().unwrap();
                let echo = req["echo"].as_str().unwrap();
                match action {
                    "get_recent_contact" => {
                        ws.send(Message::Text(json!({
                            "status": "ok", "retcode": 0, "echo": echo,
                            "data": [
                                {"peerUin": "121", "chatType": 2, "msgTime": (now_ts + 1).to_string()},
                                {"peerUin": "1293883574", "chatType": 1, "msgTime": (now_ts + 1).to_string()},
                                {"peerUin": "999999", "chatType": 2, "msgTime": (now_ts - 7200).to_string()}
                            ]
                        }).to_string().into())).await.unwrap();
                    }
                    "get_group_msg_history" => {
                        let gid = req["params"]["group_id"].as_str().unwrap();
                        if gid == "999999" {
                            inactive_queried_server.store(true, Ordering::SeqCst);
                        }
                        assert_eq!(gid, "121");
                        // Interleave a brand-new live message before replying to history!
                        ws.send(Message::Text(msg_102_live.to_string().into())).await.unwrap();
                        ws.send(Message::Text(json!({
                            "status": "ok", "retcode": 0, "echo": echo,
                            "data": { "messages": [msg_old, msg_100, msg_101] }
                        }).to_string().into())).await.unwrap();
                    }
                    "get_friend_msg_history" => {
                        assert_eq!(req["params"]["user_id"].as_str().unwrap(), "1293883574");
                        ws.send(Message::Text(json!({
                            "status": "ok", "retcode": 0, "echo": echo,
                            "data": { "messages": [msg_self_echo, msg_201] }
                        }).to_string().into())).await.unwrap();
                        break;
                    }
                    other => panic!("unexpected backfill action: {other}"),
                }
            }
            let _ = done_rx.await;
        });

        let cancel = CancellationToken::new();
        let connector = tokio::spawn(NapCatClient::run_connection_loop(
            config,
            client.event_sender(),
            actions,
            client.pending_actions.clone(),
            client.spool.clone(),
            cancel.clone(),
        ));

        // Receive msg_100 on connection 1, then trigger socket drop.
        let first = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first.data["message_id"].as_i64(), Some(100));
        drop_tx.send(()).unwrap();

        // Expect missed group (#101), missed private (#201), then buffered live (#102) in order.
        let mut received_ids = vec![100i64];
        for _ in 0..3 {
            let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            received_ids.push(ev.data["message_id"].as_i64().unwrap());
        }
        assert_eq!(received_ids, vec![100, 101, 201, 102]);
        assert!(
            tokio::time::timeout(Duration::from_millis(200), rx.recv())
                .await
                .is_err(),
            "no duplicates, ancient messages, or self-echoes should be admitted"
        );
        assert!(!inactive_queried.load(Ordering::SeqCst));
        assert_eq!(client.spool.pending_count().unwrap(), 4);

        let gaps = client.spool.gaps().unwrap();
        assert!(gaps.len() >= 2);
        assert!(
            gaps.iter().all(|g| g.status == GapStatus::Acknowledged),
            "all reconciled gaps must be Acknowledged on complete backfill, got: {gaps:?}"
        );

        cancel.cancel();
        let _ = done_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), connector)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn partial_history_failure_keeps_gap_honest_as_filled_partially() {
        let scratch = Scratch::new("partial");
        let now_ts = Utc::now().timestamp();
        // Pre-populate spool with a prior event and an Open shutdown gap so
        // startup immediately triggers offline backfill.
        {
            let spool = IngressSpool::open(scratch.db(), 3914024488).unwrap();
            spool
                .ingest(json!({
                    "post_type": "message", "message_type": "group", "group_id": 77u64,
                    "user_id": 1001u64, "message_id": 300i64, "time": now_ts - 30,
                    "raw_message": "prior"
                }))
                .unwrap();
            spool
                .record_disconnect_at(Utc::now() - chrono::Duration::seconds(20))
                .unwrap();
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = NapCatConfig {
            ws_url: format!("ws://{}", listener.local_addr().unwrap()),
            bot_qq: 3914024488,
            reconnect_interval_ms: 40,
            backfill_on_reconnect: true,
            ..Default::default()
        };
        let (client, mut rx, actions) =
            NapCatClient::open_persistent(config.clone(), scratch.db()).unwrap();

        let msg_301 = json!({
            "post_type": "message", "message_type": "group", "group_id": 77u64,
            "user_id": 1002u64, "message_id": 301i64, "time": now_ts - 5,
            "raw_message": "recovered-group-msg"
        });
        let msg_302_live = json!({
            "post_type": "message", "message_type": "private",
            "user_id": 88u64, "message_id": 302i64, "time": now_ts + 1,
            "raw_message": "live-after-partial"
        });
        let (done_tx, done_rx) = oneshot::channel::<()>();

        let server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            while let Some(Ok(Message::Text(text))) = ws.next().await {
                let req: Value = serde_json::from_str(&text).unwrap();
                let action = req["action"].as_str().unwrap();
                let echo = req["echo"].as_str().unwrap();
                match action {
                    "get_recent_contact" => {
                        ws.send(Message::Text(json!({
                            "status": "ok", "retcode": 0, "echo": echo,
                            "data": [
                                {"peerUin": "77", "chatType": 2, "msgTime": (now_ts - 5).to_string()},
                                {"peerUin": "88", "chatType": 1, "msgTime": (now_ts - 3).to_string()}
                            ]
                        }).to_string().into())).await.unwrap();
                    }
                    "get_group_msg_history" => {
                        ws.send(Message::Text(json!({
                            "status": "ok", "retcode": 0, "echo": echo,
                            "data": { "messages": [msg_301] }
                        }).to_string().into())).await.unwrap();
                    }
                    "get_friend_msg_history" => {
                        ws.send(Message::Text(json!({
                            "status": "failed", "retcode": 1200, "echo": echo,
                            "message": "peer history unavailable"
                        }).to_string().into())).await.unwrap();
                        // Prove socket keeps running normally after partial backfill.
                        ws.send(Message::Text(msg_302_live.to_string().into())).await.unwrap();
                        break;
                    }
                    other => panic!("unexpected backfill action: {other}"),
                }
            }
            let _ = done_rx.await;
        });

        let cancel = CancellationToken::new();
        let connector = tokio::spawn(NapCatClient::run_connection_loop(
            config,
            client.event_sender(),
            actions,
            client.pending_actions.clone(),
            client.spool.clone(),
            cancel.clone(),
        ));

        let mut received_ids = Vec::new();
        for _ in 0..3 {
            let ev = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            received_ids.push(ev.data["message_id"].as_i64().unwrap());
        }
        assert_eq!(received_ids, vec![300, 301, 302]);

        let gaps = client.spool.gaps().unwrap();
        assert!(!gaps.is_empty());
        assert!(
            gaps.iter().all(|g| g.status == GapStatus::FilledPartially),
            "partial history failure must settle gaps as FilledPartially, got: {gaps:?}"
        );

        cancel.cancel();
        let _ = done_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), connector)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        server.await.unwrap();
    }
}
