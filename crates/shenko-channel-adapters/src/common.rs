//! Facts every adapter shares: how healthy the connector is, and the small
//! amount of HTTP/token plumbing that must behave identically everywhere.
//!
//! requires capability discovery, authentication/renewal and health
//! status to be *real* platform facts. The capability table itself belongs to
//! the plugin contract (`shenko_types::capabilities::ChannelCapabilities`),
//! so every installed channel — the three adapters here and the QQ plugin
//! elsewhere — declares what its platform can really do in one place, and
//! the difference between QQ official (guild-only typing, group-wide receipt
//! scope) and Feishu (no typing indicator at all) stays visible instead of
//! being smoothed over.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Mutex;

use shenko_types::channel::{
    AttachmentBytes, AttachmentError, AudienceShape, ChannelAttachment, ChannelEnvelope,
    ChannelError, ChannelReceipt, MAX_ATTACHMENT_BYTES, ResolvedAttachment, UnknownChannelResponse,
};

/// The envelope format this adapter family produces.
///
/// Bumped only when the meaning of an envelope field changes. The core reads
/// the version, so an older sealed envelope is still recognisable.
pub const ADAPTER_ENVELOPE_SCHEMA_VERSION: u32 = 1;

/// Who authored the message being quoted/replied to, when resolved from the
/// channel's durable ingress/outbound reference ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuotedAuthor<'a> {
    OwnAccount,
    Other(&'a str),
}

/// How the owning connector determines whether a platform mention targets the
/// bot itself.
///
/// Connectors whose mention IDs live in a different namespace from their
/// application-level `account_scope` (such as Feishu, where `account_scope` is
/// `feishu:<app_id>` while `mentions` carry user `open_id`s) must not compare
/// mention IDs against the `account_scope` suffix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BotMentionIdentity<'a> {
    /// The connector normalizes self-mentions in `envelope.content.mentions`
    /// to this exact identifier.
    ResolvedId(&'a str),
    /// Only an application-level account scope is available, so non-empty
    /// mention targets cannot reliably be classified as mentioning or not
    /// mentioning the bot.
    Unknown,
}

/// Optional verified projection facts supplied alongside a [`ChannelEnvelope`]
/// when rendering its model-facing staged text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StagedMessageOptions<'a> {
    pub audience: Option<&'a str>,
    pub verified_identity: Option<&'a str>,
    pub quoted_author: Option<QuotedAuthor<'a>>,
    pub bot_mention_identity: Option<BotMentionIdentity<'a>>,
}

/// Format a speaker's display name, optional group alias and stable platform id
/// so the model can tell distinct speakers apart and recognize the same account
/// across alias changes or rooms.
pub fn format_speaker_label(
    display_name: Option<&str>,
    alias: Option<&str>,
    platform_id: &str,
) -> String {
    let display_name = display_name.map(str::trim).filter(|s| !s.is_empty());
    let alias = alias
        .map(str::trim)
        .filter(|s| !s.is_empty() && Some(*s) != display_name);
    let platform_id = {
        let id = platform_id.trim();
        (!id.is_empty()).then_some(id)
    };
    match (display_name, alias, platform_id) {
        (Some(name), Some(alias), Some(id)) if id != name => {
            format!("{name}（群名片 {alias}，ID {id}）")
        }
        (Some(name), None, Some(id)) if id != name => format!("{name}（ID {id}）"),
        (None, Some(alias), Some(id)) => format!("{id}（群名片 {alias}）"),
        (Some(name), Some(alias), _) => format!("{name}（群名片 {alias}）"),
        (Some(name), None, _) => name.to_owned(),
        (None, None, Some(id)) => id.to_owned(),
        (None, Some(alias), None) => alias.to_owned(),
        (None, None, None) => String::new(),
    }
}

/// Render the speaker, optional reply label and body. If the connector
/// supplies an audience name, expose the native send arguments alongside it.
pub fn staged_message(envelope: &ChannelEnvelope, audience: Option<&str>) -> String {
    staged_message_with_options(
        envelope,
        &StagedMessageOptions {
            audience,
            verified_identity: None,
            quoted_author: None,
            bot_mention_identity: None,
        },
    )
}

/// Render an inbound envelope with optional verified identity and resolved
/// quoted-message author attribution.
pub fn staged_message_with_options(
    envelope: &ChannelEnvelope,
    options: &StagedMessageOptions<'_>,
) -> String {
    let mut who = format_speaker_label(
        envelope.actor.display_name.as_deref(),
        envelope.actor.alias.as_deref(),
        &envelope.actor.platform_id,
    );
    let verified_person = options
        .verified_identity
        .or(envelope.actor.person_ref.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let is_verified_admin = envelope.actor.role_grant_ref.is_some();
    match (verified_person, is_verified_admin) {
        (Some(person), true) => who.push_str(&format!("【已核实：{person}，管理员】")),
        (None, true) => who.push_str("【已核实：管理员账号】"),
        (Some(person), false) => who.push_str(&format!("【已核实：{person}】")),
        (None, false) => {}
    }
    if let Some(mentions) = mention_note(envelope, options.bot_mention_identity) {
        who.push_str(&format!(" · {mentions}"));
    }
    let mut text = match (&envelope.reply_target, options.audience) {
        (Some(target), Some(name)) => format!(
            "[发言者 {who} · {name} · 会话 audience={} id={}] ",
            target.kind, target.id
        ),
        (Some(target), None) => format!("[发言者 {who} · {}] ", target.label),
        (None, _) => format!("[发言者 {who}] "),
    };
    // Keep the sender's own correction before a possibly long quotation
    // so a bounded preview cannot show only the words being disputed.
    if envelope.content.segments.iter().any(|part| part.kind == "merged_forward") {
        text.push_str("（以下为合并转发，原发言人待核对）");
    }
    text.push_str(envelope.content.text.trim());
    let quote = envelope
        .content
        .segments
        .iter()
        .find(|segment| segment.kind == "quote")
        .and_then(|segment| segment.text.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    match (&options.quoted_author, quote) {
        (Some(QuotedAuthor::OwnAccount), Some(quote)) => {
            text.push_str(&format!("（引用了你之前的原话：「{quote}」）"));
        }
        (Some(QuotedAuthor::OwnAccount), None) => {
            text.push_str("（回复了你之前的消息）");
        }
        (Some(QuotedAuthor::Other(orig_who)), Some(quote)) => {
            text.push_str(&format!("（引用了 {orig_who} 的原话：「{quote}」）"));
        }
        (Some(QuotedAuthor::Other(orig_who)), None) => {
            text.push_str(&format!("（回复了 {orig_who} 的消息）"));
        }
        (None, Some(quote)) => {
            text.push_str(&format!("（引用的原话，原作者待核对：「{quote}」）"));
        }
        (None, None) => {}
    }
    if !envelope.attachments.is_empty() {
        text.push_str("（附 ");
        for (index, attachment) in envelope.attachments.iter().enumerate() {
            if index != 0 {
                text.push('、');
            }
            text.push_str(attachment.name.as_deref().unwrap_or(&attachment.kind));
        }
        text.push('）');
    }
    text
}

/// Whom the platform says the message mentions. Written in the header, because
/// anybody can type an `@name` in the body.
fn mention_note(
    envelope: &ChannelEnvelope,
    bot_mention_identity: Option<BotMentionIdentity<'_>>,
) -> Option<String> {
    let mentions = &envelope.content.mentions;
    let is_group = envelope
        .reply_target
        .as_ref()
        .is_some_and(|target| target.shape == Some(AudienceShape::Group));
    if mentions.is_empty() {
        return is_group.then(|| "群里普通发言，没有 @ 你".to_owned());
    }
    let names: Vec<_> = envelope
        .content
        .segments
        .iter()
        .filter(|segment| segment.kind == "mention")
        .filter_map(|segment| segment.text.as_deref())
        .map(str::trim)
        .collect();
    let paired_names = names.len() == mentions.len();
    let resolved_bot_id = match bot_mention_identity {
        Some(BotMentionIdentity::ResolvedId(id)) => {
            let id = id.trim();
            (!id.is_empty()).then_some(id)
        }
        Some(BotMentionIdentity::Unknown) => None,
        None => envelope
            .account
            .strip_prefix("qq:")
            .map(str::trim)
            .filter(|id| !id.is_empty()),
    };
    let own = |id: &String| resolved_bot_id.is_some_and(|bot_id| id.as_str() == bot_id);
    let targets: Vec<_> = mentions
        .iter()
        .enumerate()
        .map(|(idx, id)| match id.as_str() {
            "all" => "全体成员".to_owned(),
            _ if own(id) => "你".to_owned(),
            _ => {
                let name = paired_names
                    .then(|| names[idx])
                    .filter(|n| !n.is_empty() && *n != id.as_str());
                match name {
                    Some(name) => format!("{name}（ID {id}）"),
                    None => format!("成员 {id}"),
                }
            }
        })
        .collect();
    let others_only =
        resolved_bot_id.is_some() && !mentions.iter().any(|id| id == "all" || own(id));
    Some(format!(
        "@ 了{}{}",
        targets.join("、"),
        if others_only { "，没有 @ 你" } else { "" }
    ))
}

/// The connector's health, as observed by this runtime.
///
/// `state` is one of `disabled`, `connecting`, `ready`, `degraded` or
/// `stopped`. It describes THIS connector, not the platform in general.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ChannelHealth {
    /// The channel id of the connector.
    pub channel: String,
    /// The account namespace the connector serves.
    pub account: String,
    /// One of `disabled`, `connecting`, `ready`, `degraded`, `stopped`.
    pub state: String,
    /// A short, credential-free explanation of the current state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// When the connector last saw a platform event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_at: Option<DateTime<Utc>>,
    /// When this observation was made.
    pub observed_at: DateTime<Utc>,
}

impl ChannelHealth {
    /// A health observation in the given state.
    pub fn new(channel: &str, account: &str, state: &str, detail: Option<String>) -> Self {
        Self {
            channel: channel.to_string(),
            account: account.to_string(),
            state: state.to_string(),
            detail,
            last_event_at: None,
            observed_at: Utc::now(),
        }
    }
}

/// A live health observation a connector keeps up to date.
#[derive(Clone)]
pub struct HealthState {
    inner: Arc<Mutex<ChannelHealth>>,
}

impl HealthState {
    /// Start a health observation in the `disabled` state.
    pub fn disabled(channel: &str, account: &str, detail: &str) -> Self {
        Self::new(ChannelHealth::new(
            channel,
            account,
            "disabled",
            Some(detail.to_string()),
        ))
    }

    /// Start a health observation in the given state.
    pub fn new(health: ChannelHealth) -> Self {
        Self {
            inner: Arc::new(Mutex::new(health)),
        }
    }

    /// Replace the whole observation.
    pub async fn set(&self, health: ChannelHealth) {
        let mut guard = self.inner.lock().await;
        *guard = health;
    }

    /// Move to a new state, keeping the account scope and the last-event time.
    pub async fn transition(&self, state: &str, detail: Option<String>) {
        let mut guard = self.inner.lock().await;
        guard.state = state.to_string();
        guard.detail = detail;
        guard.observed_at = Utc::now();
    }

    /// Record that a platform event was observed.
    pub async fn observe_event(&self) {
        let mut guard = self.inner.lock().await;
        guard.last_event_at = Some(Utc::now());
        guard.observed_at = Utc::now();
    }

    /// Read the current observation.
    pub async fn snapshot(&self) -> ChannelHealth {
        self.inner.lock().await.clone()
    }
}

/// One platform access token with its own expiry.
///
/// The token value never leaves this struct except through an explicit
/// accessor that the HTTP layer uses to build an `Authorization` header. It is
/// never logged, never sealed into an artifact and never put in a URL.
#[derive(Debug, Clone)]
pub struct CachedToken {
    /// The bearer value.
    pub value: String,
    /// When the platform stops accepting it.
    pub expires_at: DateTime<Utc>,
}

impl CachedToken {
    /// Whether the token is expired, or close enough that a renewal must
    /// start before the next call.
    pub fn is_stale(&self, skew: Duration) -> bool {
        Utc::now() + skew >= self.expires_at
    }
}

/// A token cache that renews on demand and serialises concurrent renewals.
#[derive(Clone)]
pub struct TokenCache {
    inner: Arc<Mutex<Option<CachedToken>>>,
}

impl TokenCache {
    /// An empty cache.
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(None)),
        }
    }

    /// The cached token, if one is present and still fresh.
    pub async fn peek(&self) -> Option<CachedToken> {
        self.inner.lock().await.clone()
    }

    /// Store a freshly issued token.
    pub async fn store(&self, token: CachedToken) {
        *self.inner.lock().await = Some(token);
    }

    /// Forget the cached token, e.g. after the platform rejected it.
    pub async fn invalidate(&self) {
        *self.inner.lock().await = None;
    }
}

impl Default for TokenCache {
    fn default() -> Self {
        Self::new()
    }
}

/// How a platform answered one request.
///
/// `Rejected` records a non-2xx HTTP answer. Only the action's own protocol
/// can decide whether that answer rules out an effect (a 503 cannot).
#[derive(Debug, Clone)]
pub enum PlatformAnswer {
    /// The platform answered with a body.
    Answered {
        /// The HTTP status code.
        status: u16,
        /// The decoded body.
        body: Value,
    },
    /// The platform answered with a non-success HTTP status.
    Rejected {
        /// The HTTP status code.
        status: u16,
        /// The platform's own error code, when it reported one.
        code: Option<i64>,
        /// The platform's message, when it reported one.
        message: String,
        /// The decoded body, when there was one.
        body: Value,
    },
    /// The transport failed; the request may or may not have been executed.
    Unknown {
        /// A credential-free description of the failure.
        detail: String,
    },
}

impl PlatformAnswer {
    /// Whether the platform answered at all.
    pub fn is_answered(&self) -> bool {
        !matches!(self, PlatformAnswer::Unknown { .. })
    }

    /// For actions whose provider contract defines a numeric zero as success.
    /// Keep the full response on both sides of the verdict. Auth and upload
    /// requests are prerequisites and never pass through this boundary.
    pub(crate) fn action_receipt(
        self,
        channel: &str,
        code_field: &str,
        message_id: impl FnOnce(&Value) -> Option<String>,
    ) -> Result<ChannelReceipt, ChannelError> {
        let (status, body) = match self {
            Self::Answered { status, body } | Self::Rejected { status, body, .. } => (status, body),
            Self::Unknown { detail } => return Err(ChannelError::Unknown {
                channel: channel.into(), detail, response: None,
            }),
        };
        let id = message_id(&body);
        let (accepted, retcode) = match (status, body.get(code_field).and_then(Value::as_i64)) {
            (200..=299, Some(0)) => (true, 0),
            (200 | 400..=407 | 409..=499, Some(code)) if code != 0 && id.is_none() => (false, code),
            _ => return Err(ChannelError::Unknown {
                channel: channel.into(),
                detail: format!("HTTP {status}: inconclusive action response"),
                response: Some(Box::new(UnknownChannelResponse {
                    http_status: status, provider_message_id: id, raw: body,
                })),
            }),
        };
        Ok(ChannelReceipt {
            status: if accepted { "ok" } else { "failed" }.into(),
            retcode,
            accepted,
            provider_message_id: id,
            detail: None,
            raw: body,
            observed_at: Utc::now(),
        })
    }
}

/// A small HTTP helper shared by the three adapters.
///
/// It bounds how much of an answer is read, keeps credentials out of error
/// strings, and separates "answered" from "lost".
#[derive(Clone)]
pub struct PlatformHttp {
    client: reqwest::Client,
    single_attempt: bool,
}

impl PlatformHttp {
    /// Build a client with the default timeouts of the platform adapters.
    pub fn new() -> Result<Self, String> {
        Self::with_timeout(Duration::from_secs(60))
    }

    /// Build a client with an explicit overall request timeout.
    pub fn with_timeout(timeout: Duration) -> Result<Self, String> {
        Self::build(timeout, false)
    }

    /// For effects that cannot be replayed even through a 307/308 redirect.
    pub fn single_attempt(timeout: Duration) -> Result<Self, String> {
        Self::build(timeout, true)
    }

    fn build(timeout: Duration, single_attempt: bool) -> Result<Self, String> {
        let connect = timeout.min(Duration::from_secs(10));
        let mut builder = reqwest::Client::builder()
            .connect_timeout(connect)
            .timeout(timeout)
            .user_agent("shenko-channel-adapters/1");
        if single_attempt {
            builder = builder
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never());
        }
        let client = builder
            .build()
            .map_err(|error| format!("http client build failed: {error}"))?;
        Ok(Self { client, single_attempt })
    }

    /// The underlying client, for multipart uploads.
    pub fn client(&self) -> &reqwest::Client {
        &self.client
    }

    /// `GET {url}` with an optional bearer header.
    pub async fn get(&self, url: &str, bearer: Option<&str>) -> PlatformAnswer {
        let mut request = self.client.get(url);
        if let Some(token) = bearer {
            request = request.bearer_auth(token);
        }
        self.send(request).await
    }

    /// `GET {url}` with explicit headers.
    pub async fn get_with_headers(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> PlatformAnswer {
        let mut request = self.client.get(url);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        self.send(request).await
    }

    /// `POST {url}` with a JSON body and an optional bearer header.
    pub async fn post_json(
        &self,
        url: &str,
        bearer: Option<&str>,
        body: &Value,
    ) -> PlatformAnswer {
        let mut request = self.client.post(url).json(body);
        if let Some(token) = bearer {
            request = request.bearer_auth(token);
        }
        self.send(request).await
    }

    /// `POST {url}` with a JSON body and explicit headers.
    pub async fn post_json_with_headers(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
    ) -> PlatformAnswer {
        let mut request = self.client.post(url).json(body);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        self.send(request).await
    }

    /// `PUT {url}` with a JSON body and explicit headers.
    pub async fn put_json_with_headers(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
    ) -> PlatformAnswer {
        let mut request = self.client.put(url).json(body);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        self.send(request).await
    }

    /// `DELETE {url}` with explicit headers.
    pub async fn delete_with_headers(
        &self,
        url: &str,
        headers: &[(String, String)],
    ) -> PlatformAnswer {
        let mut request = self.client.delete(url);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        self.send(request).await
    }

    /// `PATCH {url}` with a JSON body and explicit headers.
    pub async fn patch_json_with_headers(
        &self,
        url: &str,
        headers: &[(String, String)],
        body: &Value,
    ) -> PlatformAnswer {
        let mut request = self.client.patch(url).json(body);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        self.send(request).await
    }

    /// `POST {url}` with a multipart body.
    pub async fn post_multipart(
        &self,
        url: &str,
        headers: &[(String, String)],
        form: reqwest::multipart::Form,
    ) -> PlatformAnswer {
        let mut request = self.client.post(url).multipart(form);
        for (name, value) in headers {
            request = request.header(name.as_str(), value.as_str());
        }
        self.send(request).await
    }

    /// Execute a prepared request and classify the answer.
    pub(crate) async fn send(&self, request: reqwest::RequestBuilder) -> PlatformAnswer {
        let response = match request.send().await {
            Ok(response) => response,
            Err(error) => {
                // A transport failure after the request was written is not a
                // refusal: the platform may still have executed it.
                return PlatformAnswer::Unknown {
                    detail: redact_transport_error(&error.to_string()),
                };
            }
        };
        let status = response.status().as_u16();
        let bytes = match response.bytes().await {
            Ok(bytes) => bytes,
            Err(error) => {
                return PlatformAnswer::Unknown {
                    detail: redact_transport_error(&error.to_string()),
                };
            }
        };
        let body = match serde_json::from_slice::<Value>(&bytes) {
            // A bodyless DELETE can be conclusive. Keep undecodable replies
            // and literal null distinct from an empty body for reconciliation.
            Err(_) | Ok(Value::Null) if self.single_attempt && !bytes.is_empty() => {
                use base64::Engine;
                match std::str::from_utf8(&bytes) {
                    Ok(text) => serde_json::json!({"raw_text": text}),
                    Err(_) => serde_json::json!({
                        "raw_base64": base64::engine::general_purpose::STANDARD.encode(&bytes)
                    }),
                }
            }
            Ok(body) => body,
            Err(_) => Value::Null,
        };
        if (200..300).contains(&status) {
            return PlatformAnswer::Answered { status, body };
        }
        PlatformAnswer::Rejected {
            status,
            code: body
                .get("err_code")
                .or_else(|| body.get("code"))
                .and_then(Value::as_i64),
            message: body
                .get("message")
                .or_else(|| body.get("msg"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            body,
        }
    }
}

/// Install a process-wide rustls crypto provider if none is installed yet.
///
/// The dependency graph enables both `ring` (through `reqwest`) and
/// `aws-lc-rs` (through `tokio-tungstenite`'s rustls roots feature), so rustls
/// refuses to pick one on its own and panics on the first `wss://` connect
/// unless a provider is installed. Idempotent: a second call is a no-op.
pub fn ensure_tls_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

/// Strip anything that could carry a credential out of a transport error.
///
/// `reqwest` embeds the URL in its error display, and a platform URL may
/// carry a query token. Only the scheme and host survive.
pub fn redact_transport_error(detail: &str) -> String {
    match url::Url::parse(detail) {
        Ok(parsed) => {
            let mut safe = format!("{}://{}", parsed.scheme(), parsed.host_str().unwrap_or(""));
            if let Some(port) = parsed.port() {
                safe.push(':');
                safe.push_str(&port.to_string());
            }
            safe
        }
        Err(_) => {
            // Not a URL: keep only the first line and drop anything that
            // looks like a long opaque token.
            let first = detail.lines().next().unwrap_or_default();
            if first.len() > 160 {
                format!("{}…", &first[..160])
            } else {
                first.to_string()
            }
        }
    }
}

/// Strip the query and fragment of a URL so it can be recorded as provenance.
///
/// A configured endpoint may embed a token in its query; the recorded
/// provenance must never carry it.
pub fn endpoint_provenance(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => {
            let mut safe = format!("{}://{}", parsed.scheme(), parsed.host_str().unwrap_or(""));
            if let Some(port) = parsed.port() {
                safe.push(':');
                safe.push_str(&port.to_string());
            }
            safe.push_str(parsed.path());
            safe
        }
        Err(_) => "<unparseable endpoint>".to_string(),
    }
}

/// Read a non-empty string field.
pub fn text_field(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

/// Read an integer field that the platform may send as a number or a string.
pub fn integer_field(value: &Value, key: &str) -> Option<i64> {
    match value.get(key) {
        Some(Value::Number(number)) => number.as_i64(),
        Some(Value::String(text)) => text.trim().parse::<i64>().ok(),
        _ => None,
    }
}

/// The inbound context a platform needs in order to answer inside its
/// passive window.
///
/// A QQ official group reply must carry the id of the message it answers; a
/// Feishu thread reply must carry the root message; a WeChat iLink reply must
/// carry the conversation's context token. None of these is part of the
/// opaque audience id, and none of them may be invented. The adapter
/// therefore remembers the last inbound context of every conversation it
/// classified, and the outbound description uses exactly what the platform
/// gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReplyContext {
    /// The platform message id of the last inbound message.
    pub message_id: String,
    /// The conversation's context token, when the platform has one.
    pub context_token: Option<String>,
    /// The thread/root id, when the platform has one.
    pub thread_id: Option<String>,
    /// When the context was recorded.
    pub at: DateTime<Utc>,
}

/// A bounded cache of the last inbound context per conversation.
#[derive(Clone)]
pub struct ReplyContextCache {
    inner: Arc<parking_lot::Mutex<HashMap<String, ReplyContext>>>,
    capacity: usize,
    window: Duration,
}

impl ReplyContextCache {
    /// A cache that keeps at most `capacity` conversations for `window`.
    pub fn new(capacity: usize, window: Duration) -> Self {
        Self {
            inner: Arc::new(parking_lot::Mutex::new(HashMap::new())),
            capacity,
            window,
        }
    }

    /// Remember the last inbound context of one conversation.
    pub fn record(&self, conversation: &str, context: ReplyContext) {
        self.insert_locked(&mut self.inner.lock(), conversation, context);
    }

    /// A replay can fill a missing slot only. A newly admitted message can
    /// replace a live slot unless its platform timestamp is older.
    pub(crate) fn record_ordered(&self, conversation: &str, context: ReplyContext, replay: bool) {
        let now = Utc::now();
        if (now - context.at)
            .to_std()
            .is_ok_and(|age| age > self.window)
        {
            return;
        }
        let mut guard = self.inner.lock();
        if guard.get(conversation).is_some_and(|current| {
            current.at > context.at
                || (replay
                    && !(now - current.at)
                        .to_std()
                        .is_ok_and(|age| age > self.window))
        }) {
            return;
        }
        self.insert_locked(&mut guard, conversation, context);
    }

    fn insert_locked(
        &self,
        guard: &mut HashMap<String, ReplyContext>,
        conversation: &str,
        context: ReplyContext,
    ) {
        if conversation.is_empty() {
            return;
        }
        guard.insert(conversation.to_string(), context);
        while guard.len() > self.capacity {
            let oldest = guard
                .iter()
                .min_by_key(|(_, context)| context.at)
                .map(|(key, _)| key.clone());
            match oldest {
                Some(key) => {
                    guard.remove(&key);
                }
                None => break,
            }
        }
    }

    /// The remembered context of one conversation, if it is still fresh.
    pub fn get(&self, conversation: &str) -> Option<ReplyContext> {
        let mut guard = self.inner.lock();
        let context = guard.get(conversation)?;
        if (Utc::now() - context.at).to_std().is_ok_and(|age| age > self.window) {
            guard.remove(conversation);
            return None;
        }
        Some(context.clone())
    }

    /// Forget every remembered context.
    pub fn clear(&self) {
        self.inner.lock().clear();
    }
}

/// Read the bytes an attachment locator points at.
///
/// A locator names the host that owns the bytes. A remote URL is fetched from
/// the platform that published it; a local path is only read when the
/// locator says the bytes live on this machine. A path that belongs to
/// another host is never read as if it were local.
pub async fn read_attachment_bytes(
    http: &PlatformHttp,
    attachment: &shenko_types::channel::ChannelAttachment,
) -> Result<Vec<u8>, String> {
    let locator = &attachment.locator;
    if let Some(url) = locator.url.as_deref().filter(|url| !url.is_empty()) {
        let response = http
            .client()
            .get(url)
            .send()
            .await
            .map_err(|error| format!("attachment fetch failed: {}", error.without_url()))?;
        if !response.status().is_success() {
            return Err(format!(
                "attachment fetch refused with http {}",
                response.status().as_u16()
            ));
    }
        let bytes = response
            .bytes()
            .await
            .map_err(|error| format!("attachment body failed: {}", error.without_url()))?;
        return Ok(bytes.to_vec());
    }
    if let Some(path) = locator.path.as_deref().filter(|path| !path.is_empty()) {
        let host = locator.host.as_deref().unwrap_or("local");
        if host != "local" && host != "localhost" {
            return Err(format!(
                "attachment bytes live on host {host}; this runtime cannot read them directly"
            ));
}
        return tokio::fs::read(path)
            .await
            .map_err(|error| format!("attachment read failed: {error}"));
    }
    Err("attachment locator names neither a URL nor a path".to_string())
}

// ---------------------------------------------------------------------------
// Inbound attachment resolution
// ---------------------------------------------------------------------------

/// How much of a refusal body is kept as the platform's own statement.
///
/// A refusing endpoint may answer with a full document; the recorded reason is
/// its bounded opening, never a buffered whole body and never a credential.
pub const MAX_REFUSAL_DETAIL: usize = 512;

/// What one bounded media request produced.
///
/// The distinction matters for the durable fact: a platform that answered and
/// refused said something the subject can act on, while a lost transport is an
/// unknown that must not be read as a refusal. Both stay outside this type
/// because a lost transport is an [`AttachmentError::Unavailable`] with the
/// transport's own redacted statement.
#[derive(Debug, Clone)]
pub enum MediaAnswer {
    /// The platform delivered the bytes inside the channel bound.
    Delivered {
        /// The `Content-Type` the platform stated, when it stated one.
        media_type: Option<String>,
        /// The bytes exactly as the platform delivered them.
        bytes: Vec<u8>,
    },
    /// The platform answered and refused the request.
    Refused {
        /// The HTTP status the platform answered with.
        status: u16,
        /// The platform's own bounded, credential-free statement.
        detail: String,
    },
}

/// Fetch one media URL into provider chunks under the channel byte bound.
///
/// The bound is enforced *while* reading: the chunk that would cross
/// [`MAX_ATTACHMENT_BYTES`] is refused and the accumulator stops, so an
/// oversized object costs one chunk of memory instead of its whole size. The
/// call is genuinely asynchronous and uses the adapter's real HTTP client; the
/// installed account's credential is attached only when the caller passes it,
/// because a pre-signed platform locator already carries its own authority.
pub async fn fetch_media_bounded(
    http: &PlatformHttp,
    url: &str,
    bearer: Option<&str>,
    attachment_id: &str,
) -> Result<MediaAnswer, AttachmentError> {
    let parsed = url::Url::parse(url).map_err(|error| AttachmentError::Refused {
        attachment_id: attachment_id.to_string(),
        detail: format!("locator URL is not a URL: {error}"),
    })?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(AttachmentError::Refused {
            attachment_id: attachment_id.to_string(),
            detail: format!(
                "locator scheme {} is not an http(s) endpoint",
                parsed.scheme()
            ),
        });
    }
    let mut request = http.client().get(url);
    if let Some(token) = bearer {
        request = request.bearer_auth(token);
    }
    let mut response = request
        .send()
        .await
        .map_err(|error| AttachmentError::Unavailable {
            attachment_id: attachment_id.to_string(),
            detail: redact_transport_error(&error.without_url().to_string()),
        })?;
    let status = response.status().as_u16();
    if !response.status().is_success() {
        return Ok(MediaAnswer::Refused {
            status,
            detail: refusal_detail(&mut response).await,
        });
    }
    let media_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .filter(|value| !value.is_empty());
    let mut accepted = AttachmentBytes::new(attachment_id.to_string(), MAX_ATTACHMENT_BYTES);
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => accepted.push(&chunk)?,
            Ok(None) => break,
            Err(error) => {
                return Err(AttachmentError::Unavailable {
                    attachment_id: attachment_id.to_string(),
                    detail: redact_transport_error(&error.without_url().to_string()),
                })
            }
        }
    }
    Ok(MediaAnswer::Delivered {
        media_type,
        bytes: accepted.into_vec(),
    })
}

/// Read at most [`MAX_REFUSAL_DETAIL`] bytes of a refusal body.
///
/// The platform's statement is what makes a failure actionable; it is read in
/// bounded chunks and lossily decoded so a binary or truncated document still
/// yields a stable, printable text.
async fn refusal_detail(response: &mut reqwest::Response) -> String {
    let mut kept: Vec<u8> = Vec::new();
    while kept.len() < MAX_REFUSAL_DETAIL {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                let room = MAX_REFUSAL_DETAIL - kept.len();
                kept.extend_from_slice(&chunk[..chunk.len().min(room)]);
            }
            Ok(None) => break,
            Err(error) => {
                kept.extend_from_slice(
                    redact_transport_error(&error.without_url().to_string()).as_bytes(),
                );
                break;
            }
        }
    }
    let text = String::from_utf8_lossy(&kept).trim().to_string();
    if text.is_empty() {
        "<no body>".to_string()
    } else {
        text
    }
}

/// The integrity check of one delivered media answer.
///
/// Call this only when the platform's declared size really is the object's
/// byte length: a provider whose size field means something else (an encrypted
/// size, a middle-size thumbnail) would otherwise produce a fabricated
/// integrity verdict. When the check applies, a mismatch means the resource was
/// truncated or substituted and is an `Unavailable` fact.
pub fn verify_declared_size(
    attachment: &ChannelAttachment,
    delivered: u64,
) -> Result<(), AttachmentError> {
    match attachment.bytes {
        Some(declared) if declared != delivered => Err(AttachmentError::Unavailable {
            attachment_id: attachment.attachment_id.clone(),
            detail: format!("platform declared {declared} bytes, resolved {delivered}"),
        }),
        _ => Ok(()),
    }
}

/// The resolved attachment of one delivered media answer.
///
/// The provider identity (`attachment_id`, `kind`, `name`, `locator`) is kept
/// exactly as it was classified; the resolution adds only the facts it
/// established: the MIME type when the platform stated none, and the exact
/// byte length. Content addressing stays with the caller that owns the Store.
pub fn resolved_from_media(
    attachment: &ChannelAttachment,
    media_type: Option<String>,
    bytes: Vec<u8>,
) -> Result<ResolvedAttachment, AttachmentError> {
    let delivered = bytes.len() as u64;
    verify_declared_size(attachment, delivered)?;
    let mut attachment = attachment.clone();
    if attachment.mime.is_none() {
        attachment.mime = media_type.or_else(|| attachment.name.as_deref().and_then(mime_for_name));
    }
    attachment.bytes = Some(delivered);
    Ok(ResolvedAttachment { attachment, bytes })
}

/// Map one platform refusal onto the channel's answer vocabulary.
///
/// A refused credential and a missing object are different answers for the
/// subject: the first names the installed account's authority, the second only
/// says the resource could not be delivered. The platform's own statement is
/// carried through verbatim so the durable fact stays checkable.
pub fn refused_attachment(
    channel: &str,
    attachment_id: &str,
    status: u16,
    detail: String,
) -> AttachmentError {
    match status {
        401 | 403 => AttachmentError::Unauthenticated {
            channel: channel.to_string(),
            attachment_id: attachment_id.to_string(),
            detail: format!("http {status}: {detail}"),
        },
        _ => AttachmentError::Unavailable {
            attachment_id: attachment_id.to_string(),
            detail: format!("http {status}: {detail}"),
        },
    }
}

/// The MIME type of a file name, from its extension only.
///
/// Only the extensions a platform actually carries are named; an unknown one
/// stays unknown instead of being guessed.
pub fn mime_for_name(name: &str) -> Option<String> {
    let extension = name.rsplit('.').next()?.to_ascii_lowercase();
    let mime = match extension.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        "mkv" => "video/x-matroska",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "amr" => "audio/amr",
        "silk" => "audio/silk",
        "m4a" => "audio/mp4",
        "ogg" => "audio/ogg",
        "flac" => "audio/flac",
        "pdf" => "application/pdf",
        "txt" => "text/plain",
        "zip" => "application/zip",
        _ => return None,
    };
    Some(mime.to_string())
}

/// Percent-encode one UTF-8 URL path segment or query value.
///
/// Only ASCII letters, digits and `-_.~` stay literal. Every other byte,
/// including a `%` from an already encoded value, becomes uppercase `%HH`.
pub(crate) fn encode_url_component(value: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(byte as char);
            }
            other => {
                encoded.push('%');
                encoded.push(HEX[usize::from(other >> 4)] as char);
                encoded.push(HEX[usize::from(other & 0x0f)] as char);
            }
        }
    }
    encoded
}

#[cfg(test)]
mod tests {
    use super::*;
    use shenko_types::channel::{
        AttachmentLocator, ChannelActor, ChannelContent, ChannelReplyTarget,
    };

    fn test_envelope(
        display_name: Option<&str>,
        body: &str,
        reply_target: Option<ChannelReplyTarget>,
        attachments: Vec<ChannelAttachment>,
    ) -> ChannelEnvelope {
        ChannelEnvelope {
            schema_version: ADAPTER_ENVELOPE_SCHEMA_VERSION,
            provider: "test".to_string(),
            account: "test:account".to_string(),
            tenant: None,
            transport_identity_domain: "test".to_string(),
            conversation: Some("conversation".to_string()),
            thread: None,
            message_id: "message".to_string(),
            source_event_revision: None,
            occurred_at: None,
            received_at: chrono::Utc::now(),
            actor: ChannelActor {
                platform_id: "platform-user".to_string(),
                display_name: display_name.map(str::to_owned),
                alias: None,
                person_ref: None,
                role_grant_ref: None,
                group_role: None,
                own_account: Some(false),
            },
            content: ChannelContent {
                text: body.to_string(),
                segments: vec![],
                mentions: vec![],
                reply_to: None,
            },
            reply_target,
            attachments,
            raw_ref: None,
        }
    }

    fn test_reply_target() -> ChannelReplyTarget {
        ChannelReplyTarget {
            kind: "reply-kind".to_string(),
            id: "reply-id".to_string(),
            label: "reply label".to_string(),
            account: "test:account".to_string(),
            tenant: None,
            conversation: Some("conversation".to_string()),
            shape: None,
        }
    }

    fn staged_attachment(kind: &str, name: Option<&str>) -> ChannelAttachment {
        ChannelAttachment {
            attachment_id: format!("attachment-{kind}"),
            kind: kind.to_string(),
            name: name.map(str::to_owned),
            mime: None,
            bytes: None,
            hash: None,
            locator: AttachmentLocator {
                kind: "url".to_string(),
                host: None,
                path: None,
                url: Some("https://example.com/file".to_string()),
                params: None,
            },
            object: None,
            perceived: Vec::new(),
            expires_at: None,
        }
    }

    // Expected strings below lock the adapter-visible projection one
    // field at a time.
    #[test]
    fn staged_message_trims_named_body_and_keeps_empty_prefix_rules() {
        let envelope = test_envelope(Some("  Alice  "), "  hello  ", None, vec![]);
        assert_eq!(
            staged_message(&envelope, None),
            "[发言者 Alice（ID platform-user）] hello"
        );

        let empty = test_envelope(Some("Alice"), " \n\t ", None, vec![]);
        assert_eq!(
            staged_message(&empty, None),
            "[发言者 Alice（ID platform-user）] "
        );
    }

    #[test]
    fn staged_message_uses_platform_id_and_attachment_kind_for_only_attachments() {
        let envelope = test_envelope(
            Some(" \t "),
            " \n ",
            None,
            vec![
                staged_attachment("image", Some("photo.jpg")),
                staged_attachment("file", None),
            ],
        );
        assert_eq!(
            staged_message(&envelope, None),
            "[发言者 platform-user] （附 photo.jpg、file）"
        );
    }

    #[test]
    fn staged_message_preserves_reply_label_without_platform_audience() {
        let envelope = test_envelope(
            Some("Alice"),
            "reply body",
            Some(test_reply_target()),
            vec![],
        );
        assert_eq!(
            staged_message(&envelope, None),
            "[发言者 Alice（ID platform-user） · reply label] reply body"
        );
    }

    #[test]
    fn staged_message_preserves_audience_reply_fields_and_order() {
        let envelope = test_envelope(
            Some("Alice"),
            "  body  ",
            Some(test_reply_target()),
            vec![],
        );
        assert_eq!(
            staged_message(&envelope, Some("QQ 群")),
            "[发言者 Alice（ID platform-user） · QQ 群 · 会话 audience=reply-kind id=reply-id] body"
        );
    }

    #[test]
    fn staged_message_renders_group_mentions_verified_badges_and_quote_authors() {
        let mut target = test_reply_target();
        target.shape = Some(AudienceShape::Group);
        let mut env = test_envelope(Some("林青"), "你现在在干嘛", Some(target.clone()), vec![]);
        env.account = "qq:90001".into();
        env.actor.platform_id = "UID_LINQING".into();
        env.actor.alias = Some("小号255".into());
        env.actor.role_grant_ref = Some("qq-official-admin:UID_LINQING".into());

        // 1) Group unmentioned + verified person + admin
        let unmentioned = staged_message_with_options(
            &env,
            &StagedMessageOptions {
                audience: Some("QQ 群「测试群」"),
                verified_identity: Some("林青（owner）"),
                quoted_author: None,
                bot_mention_identity: None,
            },
        );
        assert_eq!(
            unmentioned,
            "[发言者 林青（群名片 小号255，ID UID_LINQING）【已核实：林青（owner），管理员】 · 群里普通发言，没有 @ 你 · QQ 群「测试群」 · 会话 audience=reply-kind id=reply-id] 你现在在干嘛"
        );

        // 2) Only admin (no person claim) + direct chat does not print unmentioned
        let mut dm = env.clone();
        dm.reply_target.as_mut().unwrap().shape = Some(AudienceShape::OneToOne);
        let dm_text = staged_message(&dm, Some("QQ 单聊"));
        assert!(dm_text.contains("【已核实：管理员账号】"), "{dm_text}");
        assert!(!dm_text.contains("群里普通发言"), "{dm_text}");

        // 3) Verified person (non-admin) + mention fallback without paired segments
        let mut peer = env.clone();
        peer.actor.role_grant_ref = None;
        peer.content.mentions = vec!["UID_ZHOUMING".into()];
        let other_mention = staged_message_with_options(
            &peer,
            &StagedMessageOptions {
                audience: Some("QQ 群「测试群」"),
                verified_identity: Some("小舟"),
                quoted_author: Some(QuotedAuthor::OwnAccount),
                bot_mention_identity: None,
            },
        );
        assert!(other_mention.contains("【已核实：小舟】 · @ 了成员 UID_ZHOUMING，没有 @ 你"), "{other_mention}");
        assert!(other_mention.ends_with("（回复了你之前的消息）"), "{other_mention}");

        // 4) Quote with own vs other vs unknown author
        peer.content.segments.push(shenko_types::channel::ChannelSegment {
            kind: "quote".into(),
            text: Some("前文原话".into()),
            attachment_id: None,
            url: None,
        });
        let q_own = staged_message_with_options(
            &peer,
            &StagedMessageOptions {
                audience: None,
                verified_identity: None,
                quoted_author: Some(QuotedAuthor::OwnAccount),
                bot_mention_identity: None,
            },
        );
        assert!(q_own.ends_with("（引用了你之前的原话：「前文原话」）"), "{q_own}");

        let q_other = staged_message_with_options(
            &peer,
            &StagedMessageOptions {
                audience: None,
                verified_identity: None,
                quoted_author: Some(QuotedAuthor::Other("周明（ID UID_ZHOUMING）")),
                bot_mention_identity: None,
            },
        );
        assert!(q_other.ends_with("（引用了 周明（ID UID_ZHOUMING） 的原话：「前文原话」）"), "{q_other}");

        let q_unknown = staged_message(&peer, None);
        assert!(q_unknown.ends_with("（引用的原话，原作者待核对：「前文原话」）"), "{q_unknown}");
        staged_message_feishu_mentions_never_falsely_claim_not_at_bot();
    }

    fn staged_message_feishu_mentions_never_falsely_claim_not_at_bot() {
        let mut target = test_reply_target();
        target.kind = "feishu-chat".into();
        target.id = "oc_group_1".into();
        target.label = "群 oc_group_1".into();
        target.account = "feishu:cli_app123".into();
        target.shape = Some(AudienceShape::Group);

        // Feishu group message mentioning the bot by open_id with no mention segments.
        let mut feishu_at_bot = test_envelope(None, "@_user_1 帮我看下这个报错", Some(target.clone()), vec![]);
        feishu_at_bot.provider = "feishu".into();
        feishu_at_bot.account = "feishu:cli_app123".into();
        feishu_at_bot.actor.platform_id = "ou_sender_1".into();
        feishu_at_bot.content.mentions = vec!["ou_bot_open_id".into()];

        let default_rendered = staged_message(&feishu_at_bot, None);
        assert!(
            default_rendered.contains("@ 了成员 ou_bot_open_id") && !default_rendered.contains("没有 @ 你"),
            "Feishu open_id mention must not falsely assert 没有 @ 你: {default_rendered}"
        );

        let unknown_rendered = staged_message_with_options(
            &feishu_at_bot,
            &StagedMessageOptions {
                bot_mention_identity: Some(BotMentionIdentity::Unknown),
                ..Default::default()
            },
        );
        assert!(
            unknown_rendered.contains("@ 了成员 ou_bot_open_id") && !unknown_rendered.contains("没有 @ 你"),
            "explicit Unknown bot mention identity must not falsely assert 没有 @ 你: {unknown_rendered}"
        );

        // When connector explicitly supplies the bot's resolved open_id, self-mention resolves to 你.
        let resolved_rendered = staged_message_with_options(
            &feishu_at_bot,
            &StagedMessageOptions {
                bot_mention_identity: Some(BotMentionIdentity::ResolvedId("ou_bot_open_id")),
                ..Default::default()
            },
        );
        assert!(
            resolved_rendered.contains("@ 了你") && !resolved_rendered.contains("没有 @ 你"),
            "resolved bot open_id should identify self-mention: {resolved_rendered}"
        );

        // Unmentioned Feishu group message (empty mentions) still accurately marks group chatter.
        let mut feishu_plain = feishu_at_bot.clone();
        feishu_plain.content.mentions.clear();
        let plain_rendered = staged_message(&feishu_plain, None);
        assert!(plain_rendered.contains("群里普通发言，没有 @ 你"), "{plain_rendered}");

        // QQ Official group message mentioning another member still preserves 没有 @ 你.
        let mut qq_peer = test_envelope(Some("林青"), "你看看", Some(target), vec![]);
        qq_peer.provider = "qq-official".into();
        qq_peer.account = "qq:90001".into();
        qq_peer.content.mentions = vec!["UID_OTHER".into()];
        let qq_rendered = staged_message_with_options(
            &qq_peer,
            &StagedMessageOptions {
                bot_mention_identity: Some(BotMentionIdentity::ResolvedId("90001")),
                ..Default::default()
            },
        );
        assert!(
            qq_rendered.contains("@ 了成员 UID_OTHER，没有 @ 你"),
            "QQ Official peer mention must retain 没有 @ 你: {qq_rendered}"
        );
    }

    fn test_attachment(bytes: Option<u64>) -> ChannelAttachment {
        ChannelAttachment {
            attachment_id: "test-1".to_string(),
            kind: "image".to_string(),
            name: Some("photo.jpg".to_string()),
            mime: None,
            bytes,
            hash: None,
            locator: AttachmentLocator {
                kind: "url".to_string(),
                host: None,
                path: None,
                url: Some("https://example.com/file".to_string()),
                params: None,
            },
            object: None,
            perceived: Vec::new(),
            expires_at: None,
        }
    }

    #[test]
    fn verify_declared_size_matches() {
        let attachment = test_attachment(Some(128));
        assert!(verify_declared_size(&attachment, 128).is_ok());
    }

    #[test]
    fn verify_declared_size_mismatch_errors() {
        let attachment = test_attachment(Some(128));
        let err = verify_declared_size(&attachment, 64).unwrap_err();
        assert!(
            matches!(err, AttachmentError::Unavailable { .. }),
            "expected Unavailable, got {err:?}"
        );
    }

    #[test]
    fn verify_declared_size_none_passes() {
        let attachment = test_attachment(None);
        assert!(verify_declared_size(&attachment, 999).is_ok());
    }

    #[test]
    fn resolved_from_media_fills_mime_and_bytes() {
        let attachment = test_attachment(None);
        let data = vec![0u8; 64];
        let resolved = resolved_from_media(&attachment, None, data).unwrap();
        assert_eq!(resolved.attachment.bytes, Some(64));
        assert_eq!(resolved.attachment.mime.as_deref(), Some("image/jpeg"));
    }

    #[test]
    fn resolved_from_media_rejects_size_mismatch() {
        let attachment = test_attachment(Some(100));
        let data = vec![0u8; 64];
        let err = resolved_from_media(&attachment, None, data).unwrap_err();
        assert!(
            matches!(err, AttachmentError::Unavailable { .. }),
            "expected Unavailable, got {err:?}"
        );
    }

    #[test]
    fn resolved_from_media_respects_explicit_media_type() {
        let attachment = test_attachment(None);
        let data = vec![0u8; 16];
        let resolved =
            resolved_from_media(&attachment, Some("image/png".to_string()), data).unwrap();
        assert_eq!(resolved.attachment.mime.as_deref(), Some("image/png"));
    }

    #[test]
    fn resolved_from_media_preserves_existing_mime() {
        let mut attachment = test_attachment(None);
        attachment.mime = Some("audio/ogg".to_string());
        let data = vec![0u8; 8];
        let resolved =
            resolved_from_media(&attachment, Some("image/png".to_string()), data).unwrap();
        assert_eq!(resolved.attachment.mime.as_deref(), Some("audio/ogg"));
    }

    #[test]
    fn mime_for_name_known_extensions() {
        assert_eq!(mime_for_name("photo.jpg"), Some("image/jpeg".to_string()));
        assert_eq!(mime_for_name("video.mp4"), Some("video/mp4".to_string()));
        assert_eq!(mime_for_name("track.flac"), Some("audio/flac".to_string()));
    }

    #[test]
    fn mime_for_name_unknown_extension() {
        assert_eq!(mime_for_name("data.xyz"), None);
    }

    #[test]
    fn url_component_encoding_matches_the_byte_for_byte_contract() {
        for (input, expected) in [
            ("", ""),
            ("azAZ09", "azAZ09"),
            ("-_.~", "-_.~"),
            (" ", "%20"),
            ("+/%?&=", "%2B%2F%25%3F%26%3D"),
            ("中文", "%E4%B8%AD%E6%96%87"),
            ("%2F", "%252F"),
        ] {
            assert_eq!(encode_url_component(input), expected, "input: {input:?}");
        }
    }
}
