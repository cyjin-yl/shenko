//! Bounded, non-blocking TTL cache mapping official QQ `group_openid` values
//! to human-readable group names fetched via `group_info`.
//!
//! Group OpenIDs are opaque 32-character hex strings. Showing the cached group
//! name alongside the authoritative `id=<group_openid>` in staged message
//! headers lets the subject distinguish simultaneous groups without changing
//! the addressing contract or requiring any database migration.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::Value;

use super::api::QqOfficialApi;

/// How long a resolved group name stays fresh before re-fetching.
pub const GROUP_NAME_POSITIVE_TTL: Duration = Duration::from_secs(20 * 60);
/// Negative-cache backoff after a failed or nameless `group_info` lookup, so
/// gateway ingress never hammers the API or stalls on outages/permission limits.
pub const GROUP_NAME_NEGATIVE_TTL: Duration = Duration::from_secs(2 * 60);
/// Upper bound on a cold-miss `group_info` lookup during gateway ingress.
pub const GROUP_NAME_FETCH_TIMEOUT: Duration = Duration::from_millis(800);
/// Maximum cached group entries per account.
const MAX_ENTRIES: usize = 256;
/// Maximum display characters kept from a platform group name.
const MAX_NAME_CHARS: usize = 64;

#[derive(Clone, Debug)]
struct CachedEntry {
    name: Option<String>,
    observed_at: Instant,
}

impl CachedEntry {
    fn is_fresh(&self, now: Instant, positive_ttl: Duration, negative_ttl: Duration) -> bool {
        let ttl = if self.name.is_some() {
            positive_ttl
        } else {
            negative_ttl
        };
        now.saturating_duration_since(self.observed_at) < ttl
    }
}

/// Thread-safe, bounded TTL cache shared by the gateway ingress and the
/// channel plugin of one official QQ account.
#[derive(Clone, Debug)]
pub struct GroupNameCache {
    inner: Arc<Mutex<HashMap<String, CachedEntry>>>,
    positive_ttl: Duration,
    negative_ttl: Duration,
    fetch_timeout: Duration,
}

impl Default for GroupNameCache {
    fn default() -> Self {
        Self::new()
    }
}

impl GroupNameCache {
    /// Create a cache with the default 20-minute positive TTL, 2-minute
    /// negative backoff, and 800 ms cold-miss fetch timeout.
    pub fn new() -> Self {
        Self::with_ttls(
            GROUP_NAME_POSITIVE_TTL,
            GROUP_NAME_NEGATIVE_TTL,
            GROUP_NAME_FETCH_TIMEOUT,
        )
    }

    /// Create a cache with explicit TTLs and fetch timeout (used in tests).
    pub fn with_ttls(
        positive_ttl: Duration,
        negative_ttl: Duration,
        fetch_timeout: Duration,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(HashMap::new())),
            positive_ttl,
            negative_ttl,
            fetch_timeout,
        }
    }

    /// Non-blocking lookup of a fresh cached group name.
    pub fn get(&self, group_openid: &str) -> Option<String> {
        self.get_at(group_openid, Instant::now())
    }

    /// Lookup evaluated at an explicit `Instant` (deterministic TTL testing).
    pub(crate) fn get_at(&self, group_openid: &str, now: Instant) -> Option<String> {
        let guard = self.inner.lock();
        let entry = guard.get(group_openid)?;
        if entry.is_fresh(now, self.positive_ttl, self.negative_ttl) {
            entry.name.clone()
        } else {
            None
        }
    }

    /// Whether a fresh positive or negative entry already exists (so callers
    /// should not issue a network lookup right now).
    pub(crate) fn lookup_state_at(&self, group_openid: &str, now: Instant) -> CacheLookup {
        let guard = self.inner.lock();
        match guard.get(group_openid) {
            Some(entry) if entry.is_fresh(now, self.positive_ttl, self.negative_ttl) => {
                match &entry.name {
                    Some(name) => CacheLookup::Hit(name.clone()),
                    None => CacheLookup::NegativeHit,
                }
            }
            _ => CacheLookup::Miss,
        }
    }

    /// Store a resolved group name.
    pub fn insert(&self, group_openid: &str, name: impl AsRef<str>) -> Option<String> {
        self.insert_at(group_openid, name.as_ref(), Instant::now())
    }

    pub(crate) fn insert_at(&self, group_openid: &str, raw_name: &str, now: Instant) -> Option<String> {
        let sanitized = sanitize_group_name(raw_name)?;
        self.put_at(group_openid, Some(sanitized.clone()), now);
        Some(sanitized)
    }

    /// Record a failed or empty lookup so subsequent messages back off cleanly.
    pub fn record_miss(&self, group_openid: &str) {
        self.record_miss_at(group_openid, Instant::now());
    }

    pub(crate) fn record_miss_at(&self, group_openid: &str, now: Instant) {
        self.put_at(group_openid, None, now);
    }

    fn put_at(&self, group_openid: &str, name: Option<String>, now: Instant) {
        if group_openid.is_empty() {
            return;
        }
        let mut guard = self.inner.lock();
        guard.insert(
            group_openid.to_owned(),
            CachedEntry {
                name,
                observed_at: now,
            },
        );
        while guard.len() > MAX_ENTRIES {
            let oldest = guard
                .iter()
                .min_by_key(|(_, entry)| entry.observed_at)
                .map(|(key, _)| key.clone());
            match oldest {
                Some(key) => {
                    guard.remove(&key);
                }
                None => break,
            }
        }
    }

    /// Extract and cache a group name from a `group_info` response payload.
    pub fn observe_group_info(&self, group_openid: &str, raw: &Value) -> Option<String> {
        match extract_group_name(raw) {
            Some(name) => self.insert(group_openid, &name),
            None => {
                self.record_miss(group_openid);
                None
            }
        }
    }

    /// Resolve a group name, serving from cache when fresh and otherwise
    /// calling `api.group_info` with a bounded timeout and negative-cache
    /// fallback so ingress never blocks on platform errors.
    pub async fn resolve(&self, api: &QqOfficialApi, group_openid: &str) -> Option<String> {
        if group_openid.is_empty() {
            return None;
        }
        match self.lookup_state_at(group_openid, Instant::now()) {
            CacheLookup::Hit(name) => return Some(name),
            CacheLookup::NegativeHit => return None,
            CacheLookup::Miss => {}
        }
        match tokio::time::timeout(self.fetch_timeout, api.group_info(group_openid)).await {
            Ok(Ok(receipt)) if receipt.accepted => {
                self.observe_group_info(group_openid, &receipt.raw)
            }
            Ok(Ok(receipt)) => {
                tracing::debug!(
                    group_openid,
                    status = receipt.status.as_str(),
                    "qq official group_info was not accepted; caching negative backoff"
                );
                self.record_miss(group_openid);
                None
            }
            Ok(Err(error)) => {
                tracing::debug!(
                    group_openid,
                    err = %error,
                    "qq official group_info failed; caching negative backoff"
                );
                self.record_miss(group_openid);
                None
            }
            Err(_) => {
                tracing::debug!(
                    group_openid,
                    "qq official group_info timed out; caching negative backoff"
                );
                self.record_miss(group_openid);
                None
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CacheLookup {
    Hit(String),
    NegativeHit,
    Miss,
}

/// Extract a sanitized human-readable group name from a QQ OpenAPI `group_info`
/// JSON body (`group_name`, `name`, or nested `group.group_name` / `group.name`).
pub fn extract_group_name(raw: &Value) -> Option<String> {
    let candidate = raw
        .get("group_name")
        .and_then(Value::as_str)
        .or_else(|| raw.get("name").and_then(Value::as_str))
        .or_else(|| raw.pointer("/group/group_name").and_then(Value::as_str))
        .or_else(|| raw.pointer("/group/name").and_then(Value::as_str))?;
    sanitize_group_name(candidate)
}

/// Sanitize a platform-provided group name so it cannot break the `[...]`
/// staged message header framing or inject newlines/control characters.
pub fn sanitize_group_name(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '[' | ']' | '「' | '」') {
                ' '
            } else {
                ch
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    Some(collapsed.chars().take(MAX_NAME_CHARS).collect())
}

/// Format a persisted `ChannelReplyTarget.label` carrying a resolved group name.
pub(crate) fn labeled_group_name(name: &str) -> String {
    format!("群「{name}」")
}

/// Recover a previously resolved group name persisted on `target.label` (for
/// replay after restart before the in-memory cache warms up again).
pub(crate) fn group_name_from_label(label: &str) -> Option<String> {
    let rest = label.strip_prefix("群「")?.strip_suffix('」')?;
    sanitize_group_name(rest)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use crate::common::{HealthState, PlatformHttp, ReplyContextCache};
    use crate::ingress::AdapterIngress;
    use crate::qq_official::api::QqOfficialApi;
    use crate::qq_official::config::QqOfficialConfig;
    use crate::qq_official::events::QQ_OFFICIAL_SOURCE;
    use crate::qq_official::plugin::QqOfficialChannel;
    use shenko_types::channel::ChannelPlugin;

    use super::*;

    #[test]
    fn cache_hits_expire_and_negative_backoff_prevents_hammering() {
        let cache = GroupNameCache::with_ttls(
            Duration::from_secs(600),
            Duration::from_secs(60),
            Duration::from_millis(500),
        );
        let t0 = Instant::now();
        assert_eq!(cache.lookup_state_at("g1", t0), CacheLookup::Miss);

        let stored = cache.insert_at("g1", "  研发[核心]\n讨论群  ", t0);
        assert_eq!(stored.as_deref(), Some("研发 核心 讨论群"));
        assert_eq!(
            cache.get_at("g1", t0 + Duration::from_secs(599)).as_deref(),
            Some("研发 核心 讨论群")
        );
        assert_eq!(cache.get_at("g1", t0 + Duration::from_secs(600)), None);
        assert_eq!(
            cache.lookup_state_at("g1", t0 + Duration::from_secs(600)),
            CacheLookup::Miss
        );

        cache.record_miss_at("g2", t0);
        assert_eq!(
            cache.lookup_state_at("g2", t0 + Duration::from_secs(30)),
            CacheLookup::NegativeHit
        );
        assert_eq!(
            cache.lookup_state_at("g2", t0 + Duration::from_secs(60)),
            CacheLookup::Miss
        );
    }

    #[tokio::test]
    async fn resolve_fetches_group_name_and_backs_off_on_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let g1_hits = Arc::new(AtomicUsize::new(0));
        let g2_hits = Arc::new(AtomicUsize::new(0));
        let g1_hits_srv = Arc::clone(&g1_hits);
        let g2_hits_srv = Arc::clone(&g2_hits);

        let server = tokio::spawn(async move {
            // Token + g1 info + g2 info (cache prevents second calls for both)
            for _ in 0..3 {
                let (mut stream, _) = listener.accept().await.expect("accept");
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).await.expect("read");
                let req = String::from_utf8_lossy(&buf[..n]);
                let line = req.lines().next().unwrap_or("");
                let (status, body) = if line.contains("/app/getAppAccessToken") {
                    ("200 OK", r#"{"access_token":"tok","expires_in":7200}"#)
                } else if line.contains("/v2/groups/G1_HEX/info") {
                    g1_hits_srv.fetch_add(1, Ordering::SeqCst);
                    ("200 OK", r#"{"group_openid":"G1_HEX","group_name":"项目协作群"}"#)
                } else if line.contains("/v2/groups/G2_HEX/info") {
                    g2_hits_srv.fetch_add(1, Ordering::SeqCst);
                    ("503 Service Unavailable", r#"{"message":"unavailable"}"#)
                } else {
                    ("404 Not Found", r#"{"message":"not found"}"#)
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(resp.as_bytes()).await.expect("write");
            }
        });

        let base = format!("http://{addr}");
        let mut config = QqOfficialConfig::new("app-1", "secret-1");
        config.api_base = base.clone();
        config.token_base = base;
        let api = QqOfficialApi::new(Arc::new(config), PlatformHttp::new().expect("http"));
        let cache = GroupNameCache::new();

        assert_eq!(
            cache.resolve(&api, "G1_HEX").await.as_deref(),
            Some("项目协作群")
        );
        // Second call serves directly from cache without touching the server.
        assert_eq!(
            cache.resolve(&api, "G1_HEX").await.as_deref(),
            Some("项目协作群")
        );
        assert_eq!(g1_hits.load(Ordering::SeqCst), 1);

        // Failed lookup falls back cleanly to None and negative-caches.
        assert_eq!(cache.resolve(&api, "G2_HEX").await, None);
        assert_eq!(cache.resolve(&api, "G2_HEX").await, None);
        assert_eq!(g2_hits.load(Ordering::SeqCst), 1);

        server.await.expect("server done");
    }

    #[test]
    fn staged_text_shows_cached_or_persisted_group_name_alongside_authoritative_id() {
        let config = Arc::new(QqOfficialConfig::new("app-1", "secret-1"));
        let api = QqOfficialApi::new(Arc::clone(&config), PlatformHttp::new().expect("http"));
        let cache = GroupNameCache::new();
        let plugin = QqOfficialChannel::new(
            config,
            api,
            HealthState::disabled("qq-official", "app-1", "test"),
            ReplyContextCache::new(16, Duration::from_secs(3600)),
            Arc::new(AdapterIngress::in_memory("qq-official", "qq:app-1").expect("ingress")),
        )
        .with_group_names(cache.clone());

        let raw = serde_json::json!({
            "op": 0,
            "t": "GROUP_AT_MESSAGE_CREATE",
            "d": {
                "id": "msg-1",
                "group_openid": "A7DE841309BF462D925FC8B0E6974381",
                "author": {"member_openid": "U1", "username": "Alice"},
                "content": "周末聚餐吗？"
            }
        });
        let mut envelope = plugin.classify(QQ_OFFICIAL_SOURCE, &raw).expect("classify");

        // Fallback when group name is unknown keeps the original header shape.
        let without_name = plugin.staged_text(&envelope);
        assert!(
            without_name.contains("QQ 群 · 会话 audience=qqo-group id=A7DE841309BF462D925FC8B0E6974381]"),
            "{without_name}"
        );

        // With cached group name, header displays name alongside the exact OpenID.
        cache.insert("A7DE841309BF462D925FC8B0E6974381", "户外徒步群");
        let with_cached = plugin.staged_text(&envelope);
        assert!(
            with_cached.contains("QQ 群「户外徒步群」 · 会话 audience=qqo-group id=A7DE841309BF462D925FC8B0E6974381]"),
            "{with_cached}"
        );

        // Even with a fresh empty cache, a persisted label on the envelope still renders the name.
        let cold_plugin = QqOfficialChannel::new(
            Arc::new(QqOfficialConfig::new("app-1", "secret-1")),
            QqOfficialApi::new(
                Arc::new(QqOfficialConfig::new("app-1", "secret-1")),
                PlatformHttp::new().expect("http"),
            ),
            HealthState::disabled("qq-official", "app-1", "test"),
            ReplyContextCache::new(16, Duration::from_secs(3600)),
            Arc::new(AdapterIngress::in_memory("qq-official", "qq:app-1").expect("ingress")),
        );
        envelope.reply_target.as_mut().unwrap().label = labeled_group_name("户外徒步群");
        let from_label = cold_plugin.staged_text(&envelope);
        assert!(
            from_label.contains("QQ 群「户外徒步群」 · 会话 audience=qqo-group id=A7DE841309BF462D925FC8B0E6974381]"),
            "{from_label}"
        );
    }
}
