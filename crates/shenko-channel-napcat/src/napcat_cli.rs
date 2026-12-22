//! napcat-cli as a SOURCE of the same QQ channel plugin.
//!
//! [`NapCatCliSource`] polls the event feed of an external napcat-cli daemon
//! and ingests every event into the SAME durable ingress spool the WebSocket
//! connector uses. The spool's source identity is
//! `["napcat", account, "onebot_v11", conversation, message_id]`, so a message
//! observed by both transports is admitted exactly once, under the same QQ
//! plugin personality: one registry entry, one classification, one ledger.
//!
//! The wire shape is the documented one — `GET {base}/events?after=<seq>&limit=<n>`
//! answering `{"events": [{"seq": <n>, "event": {<OneBot v11 message>}}]}` with
//! monotonically increasing `seq` — and MUST be verified against the pinned
//! upstream napcat-cli before this source is enabled against a
//! real daemon. A shape mismatch is a typed [`CliSourceError`], never a
//! guessed parse.
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::spool::IngressSpool;

/// Errors of the napcat-cli event source.
#[derive(Debug, thiserror::Error)]
pub enum CliSourceError {
    #[error("napcat-cli HTTP request failed: {0}")]
    Http(String),
    #[error("napcat-cli event feed shape mismatch: {0}")]
    Shape(String),
    #[error("napcat-cli ingress spool write failed: {0}")]
    Spool(String),
}

/// One page of the napcat-cli event feed.
#[derive(Debug, Deserialize)]
struct EventPage {
    events: Vec<SeqEvent>,
}

/// One sequenced event of the feed.
#[derive(Debug, Deserialize)]
struct SeqEvent {
    seq: i64,
    event: serde_json::Value,
}

/// The wait between two polls of a healthy daemon.
const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// The longest wait before an unreachable daemon is asked again.
const MAX_BACKOFF: Duration = Duration::from_secs(30);

/// Polls a napcat-cli daemon and feeds the shared ingress spool.
pub struct NapCatCliSource {
    base_url: String,
}

impl NapCatCliSource {
    /// A poller for the daemon at `base_url`.
    pub fn new(base_url: impl Into<String>) -> Self {
        Self { base_url: base_url.into().trim_end_matches('/').to_string() }
    }

    /// Run until `cancel` fires. Events only enter the spool here; the spool's
    /// delivery loop hands them to the subject, so an event that was stored
    /// before a crash is still delivered. An unreachable daemon is asked again
    /// until it answers, and `outage` hears of each outage once. The daemon may
    /// have restarted its numbering, so the feed is then read from the start.
    pub async fn run(
        self,
        spool: Arc<IngressSpool>,
        outage: impl Fn(&str),
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<(), CliSourceError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|error| CliSourceError::Http(error.to_string()))?;
        // The cursor is process-local; the durable dedup lives in the spool.
        // A restart may re-ingest an already-spooled event, which the spool
        // collapses to the same row.
        let mut after: Option<i64> = None;
        let mut wait = POLL_INTERVAL;
        let mut unreachable = false;
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                _ = tokio::time::sleep(wait) => {}
            }
            let page = tokio::select! {
                _ = cancel.cancelled() => return Ok(()),
                page = self.page(&client, after) => page,
            };
            let page = match page {
                Ok(page) => page,
                Err(CliSourceError::Http(error)) => {
                    wait = (wait * 2).min(MAX_BACKOFF);
                    after = None;
                    if !std::mem::replace(&mut unreachable, true) {
                        outage(&error);
                    }
                    tracing::warn!(err=%error, retry_in=?wait, "napcat-cli unreachable");
                    continue;
                }
                Err(error) => return Err(error),
            };
            wait = POLL_INTERVAL;
            if std::mem::take(&mut unreachable) {
                tracing::info!("napcat-cli answers again");
            }
            for item in page.events {
                spool
                    .ingest(item.event)
                    .map_err(|error| CliSourceError::Spool(error.to_string()))?;
                after = Some(item.seq);
            }
        }
    }

    async fn page(
        &self,
        client: &reqwest::Client,
        after: Option<i64>,
    ) -> Result<EventPage, CliSourceError> {
        let mut url = format!("{}/events?limit=256", self.base_url);
        if let Some(after) = after {
            url.push_str(&format!("&after={after}"));
        }
        let http = |error: reqwest::Error| CliSourceError::Http(error.without_url().to_string());
        let response = client.get(&url).send().await.map_err(http)?;
        if !response.status().is_success() {
            return Err(CliSourceError::Http(format!("napcat-cli answered {}", response.status())));
        }
        let body = response.bytes().await.map_err(http)?;
        serde_json::from_slice(&body).map_err(|error| CliSourceError::Shape(error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn an_unavailable_daemon_is_asked_again_and_its_event_is_stored() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let spool = Arc::new(IngressSpool::new(9));
        let cancel = tokio_util::sync::CancellationToken::new();
        let outages = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let heard = Arc::clone(&outages);
        let source = tokio::spawn(NapCatCliSource::new(url).run(
            Arc::clone(&spool),
            move |_| { heard.fetch_add(1, std::sync::atomic::Ordering::SeqCst); },
            cancel.clone(),
        ));
        let page = r#"{"events":[{"seq":5,"event":{"post_type":"message","message_type":"private","user_id":8,"message_id":1,"raw_message":"hi"}}]}"#;
        for (status, body, after) in [(503, "", false), (503, "", false), (200, page, false), (200, r#"{"events":[]}"#, true)] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = vec![0; 4096];
            let read = socket.read(&mut request).await.unwrap();
            assert_eq!(String::from_utf8_lossy(&request[..read]).contains("after=5"), after);
            let answer = format!(
                "HTTP/1.1 {status} Mock\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(answer.as_bytes()).await.unwrap();
        }
        assert_eq!(spool.pending_after(0, 8).unwrap().len(), 1);
        assert_eq!(outages.load(std::sync::atomic::Ordering::SeqCst), 1);
        cancel.cancel();
        source.await.unwrap().unwrap();
    }
}
