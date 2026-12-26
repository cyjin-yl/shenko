//! The official QQ bot OpenAPI client.
//!
//! Every call in this module is a real, named endpoint of the official
//! platform:
//!
//! | purpose | call |
//! | --- | --- |
//! | access token | `POST {token_base}/app/getAppAccessToken` |
//! | gateway | `GET {api_base}/gateway` |
//! | single chat send | `POST /v2/users/{user_openid}/messages` |
//! | group send | `POST /v2/groups/{group_openid}/messages` |
//! | channel send | `POST /channels/{channel_id}/messages` |
//! | retract | `DELETE /v2/{users\|groups}/{openid}/messages/{message_id}` |
//! | typing | `POST /channels/{channel_id}/typing` |
//! | media upload | `POST /v2/{users\|groups}/{openid}/files` |
//! | media send | `POST /v2/{users\|groups}/{openid}/messages` |
//! | media pre-upload | `POST /v2/{users\|groups}/{openid}/upload_prepare` |
//! | media part finish | `POST /v2/{users\|groups}/{openid}/upload_part_finish` |
//! | user info | `GET /v2/users/{user_openid}/info` |
//! | group info | `GET /v2/groups/{group_openid}/info` |
//! | bot group state | `GET /v2/groups/{group_openid}/bot_state` |
//! | group members | `GET /v2/groups/{group_openid}/members` |
//! | group member | `GET /v2/groups/{group_openid}/members/{member_openid}` |
//! | member blacklist list | `GET /v2/groups/{group_openid}/member_blacklist` |
//! | join request list | `GET /v2/groups/{group_openid}/join_request_list` |
//! | restrict chat status | `GET /v2/groups/{group_openid}/restrict_chat_setting` |
//! | announces list | `GET /v2/groups/{group_openid}/announces` |
//! | approval strategy list | `GET /v2/groups/join_approval_strategy` |
//! | batch remove members | `POST /v2/groups/{group_openid}/batch_remove_members` |
//! | member blacklist operate | `POST /v2/groups/{group_openid}/member_blacklist` |
//! | set member mute | `POST /v2/groups/{group_openid}/restrict_chat_setting` |
//! | approval join request | `POST /v2/groups/{group_openid}/approval_join_request/{member_openid}` |
//! | create approval strategy | `POST /v2/groups/join_approval_strategy` |
//! | update approval strategy | `PATCH /v2/groups/join_approval_strategy/{strategy_id}` |
//! | execute approval strategy | `POST /v2/groups/join_approval_strategy/{strategy_id}/execute` |
//! | strategy whitelist users | `POST /v2/groups/join_approval_strategy/{strategy_id}/whitelist_users` |
//! | delete approval strategy | `DELETE /v2/groups/join_approval_strategy/{strategy_id}` |
//!
//! The access token is requested with the app ticket and renewed before it
//! expires. It is sent as `Authorization: QQBot {token}` and never appears in
//! a URL, a log line or a receipt.

use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use shenko_types::channel::{ChannelAction, ChannelReceipt, UnknownChannelResponse};

use crate::common::{
    CachedToken, PlatformAnswer, PlatformHttp, TokenCache, endpoint_provenance, integer_field,
    text_field,
};

use super::config::QqOfficialConfig;

/// Renew the access token this long before it expires.
pub const TOKEN_RENEW_SKEW: Duration = Duration::from_secs(300);

/// QQ returns business data directly on success. The numeric error field
/// is optional and cannot stand in for a send's message identity.
#[derive(Debug, PartialEq, Eq)]
pub enum MessageVerdict {
    Accepted { code: Option<i64> },
    Refused(i64),
    Unknown(&'static str),
}

/// QQ's API call guide lists timeouts, deduplication and even successful
/// submission for audit among the 400xxxxx codes. Only documented denials
/// before a send qualify. Error text is mutable and never used as evidence.
fn send_refusal(code: i64, body: &Value) -> bool {
    matches!(code,
        // Invalid request, credentials, permission or nonexistent recipient.
        50006 | 40011000..=40011003 | 40011005 | 40011007 | 40011020..=40011022
        | 40011026..=40011029 | 40011032 | 40011033 | 40011035..=40011040
        | 40012001 | 40012002 | 40012004..=40012011 | 40022001
        // Unsupported payload, expired reply, audience restrictions or quota.
        | 40034002 | 40034005..=40034013 | 40034024..=40034036
        | 40034100..=40034103 | 40034105..=40034116 | 40034119
        | 40034124..=40034128 | 40034130..=40034135 | 40034137..=40034140
        | 40034142..=40034146 | 40054002..=40054004 | 40054007..=40054011 | 40054013
        | 40054017 | 40054018
    ) && body.as_object().is_some_and(|fields| fields.iter().all(|(key, value)| {
        match key.as_str() {
            "code" | "err_code" => true,
            "message" | "msg" | "trace_id" => value.is_string(),
            // Includes id, timestamp and data.message_audit. Never discard
            // possible evidence of an accepted or still-pending message.
            _ => false,
        }
    }))
}

/// Human-readable explanation for documented QQ Official send refusals
/// where the platform's raw error message alone can be terse or ambiguous.
pub fn send_refusal_hint(code: i64) -> Option<&'static str> {
    match code {
        40034142 => Some(
            "QQ 平台拒绝了 @全体成员（err_code 40034142）：该群今日 @全体成员 配额已用完，请改发不带 mention_all 的普通消息或明日再试。",
        ),
        40034143 => Some(
            "QQ 平台拒绝了 @全体成员（err_code 40034143）：机器人在该群没有 @全体成员 权限（需要群管理员身份及群主开启 @全体成员 权限），请改发不带 mention_all 的普通消息。",
        ),
        _ => None,
    }
}

/// Shared by message dispatch and independent OpenAPI acceptance probes.
/// See the QQ API call guide and the send/DELETE schemas in channel-adapters.md.
pub fn message_verdict(action: ChannelAction, status: u16, body: &Value) -> MessageVerdict {
    use MessageVerdict::{Accepted, Refused, Unknown};

    let client_error = action == ChannelAction::Send && matches!(status, 400 | 401 | 403 | 404 | 405 | 429);
    if !client_error && status != 200 && !(status == 204 && action == ChannelAction::Retract && body.is_null()) {
        return Unknown("no synchronous success status for this action");
    }
    let mut code = None;
    for key in ["err_code", "code"] {
        if body.get(key).is_some() {
            let Some(value) = integer_field(body, key) else {
                return Unknown("malformed platform code");
            };
            if let Some(primary) = code {
                // Current err_code and legacy code are different namespaces.
                // QQ reports a missing guild as both a resource error and a
                // legacy guild authorization check failure in the same 400.
                if primary != value && !(client_error && status == 400 && (primary, value) == (40022001, 11263)) {
                    return Unknown("conflicting platform codes");
                }
            } else {
                code = Some(value);
            }
        }
    }
    let has_id = body["id"].as_str().is_some_and(|id| !id.trim().is_empty());
    match code {
        Some(304023 | 304024 | 40034120) => return Unknown("message awaiting audit"),
        Some(value) if value != 0 && action == ChannelAction::Send && !send_refusal(value, body) => {
            return Unknown("no conclusive send refusal");
        }
        Some(value) if value != 0 => {
            return if has_id {
                Unknown("message id accompanied by a refusal")
            } else {
                Refused(value)
            };
        }
        _ if client_error => return Unknown("client error without a refusal code"),
        _ => {}
    }
    match action {
        ChannelAction::Send
            if has_id
                && body["timestamp"].as_str().is_some_and(|timestamp| {
                    chrono::DateTime::parse_from_rfc3339(timestamp).is_ok()
                }) =>
        {
            Accepted { code }
        }
        ChannelAction::Retract
            if body.is_null() || body.as_object().is_some_and(|o| o.is_empty()) =>
        {
            Accepted { code }
        }
        ChannelAction::Retract | ChannelAction::Typing if code == Some(0) && !has_id => {
            Accepted { code }
        }
        _ => Unknown("missing or inconsistent action receipt"),
    }
}

/// Deterministically re-evaluate a previously sealed inconclusive QQ Official
/// send response under the current platform verdict rules.
///
/// Returns `Some(ChannelReceipt)` **only** when the current verdict proves an
/// explicit pre-delivery platform refusal (`MessageVerdict::Refused`). Every
/// uncertain, malformed, non-send, message-id-bearing or accepted-looking
/// response returns `None` so an uncertain external effect is never fabricated
/// into a failure or silently promoted to delivery.
pub fn reevaluate_unknown_send_refusal(
    action: ChannelAction,
    response: &UnknownChannelResponse,
    observed_at: chrono::DateTime<chrono::Utc>,
) -> Option<ChannelReceipt> {
    if action != ChannelAction::Send || response.provider_message_id.is_some() {
        return None;
    }
    match message_verdict(ChannelAction::Send, response.http_status, &response.raw) {
        MessageVerdict::Refused(code) => Some(ChannelReceipt {
            status: response.http_status.to_string(),
            retcode: code,
            accepted: false,
            provider_message_id: None,
            detail: send_refusal_hint(code).map(str::to_owned),
            raw: response.raw.clone(),
            observed_at,
        }),
        MessageVerdict::Accepted { .. } | MessageVerdict::Unknown(_) => None,
    }
}

fn message_receipt(
    action: ChannelAction,
    answer: PlatformAnswer,
) -> Result<ChannelReceipt, QqApiError> {
    let (status, body) = match answer {
        PlatformAnswer::Answered { status, body }
        | PlatformAnswer::Rejected { status, body, .. } => (status, body),
        PlatformAnswer::Unknown { detail } => return Err(QqApiError::Unknown(detail)),
    };
    let (accepted, retcode) = match message_verdict(action, status, &body) {
        // ChannelReceipt requires a normalized return code. Only raw records
        // whether QQ actually supplied one.
        MessageVerdict::Accepted { .. } => (true, 0),
        MessageVerdict::Refused(code) => (false, code),
        MessageVerdict::Unknown(reason) => {
            return Err(QqApiError::UncertainResponse {
                detail: format!("{action:?} HTTP {status}: {reason}"),
                response: Box::new(UnknownChannelResponse {
                    http_status: status,
                    provider_message_id: text_field(&body, "id"),
                    raw: body,
                }),
            });
        }
    };
    Ok(ChannelReceipt {
        status: status.to_string(),
        retcode,
        accepted,
        provider_message_id: (accepted && action == ChannelAction::Send)
            .then(|| text_field(&body, "id"))
            .flatten(),
        detail: (!accepted)
            .then(|| send_refusal_hint(retcode).map(str::to_owned))
            .flatten(),
        raw: body,
        observed_at: chrono::Utc::now(),
    })
}

/// The platform's answer to one group-management call.
///
/// Management endpoints answer with their own data or an empty object on
/// success, and with the platform's error fields on refusal. A 2xx answer
/// carrying a nonzero business code is the platform's own refusal; a 5xx
/// answer leaves the effect unknown, because the request may have been
/// executed even when the answer was lost. The body is kept verbatim
/// either way.
fn management_receipt(answer: PlatformAnswer) -> Result<ChannelReceipt, QqApiError> {
    let (status, body) = match answer {
        PlatformAnswer::Answered { status, body }
        | PlatformAnswer::Rejected { status, body, .. } => (status, body),
        PlatformAnswer::Unknown { detail } => return Err(QqApiError::Unknown(detail)),
    };
    let refusal = |code| QqApiError::Rejected {
        status,
        code,
        message: text_field(&body, "message")
            .or_else(|| text_field(&body, "msg"))
            .unwrap_or_default(),
    };
    if status >= 500 {
        return Err(QqApiError::Unknown(format!(
            "management call HTTP {status}: the platform may have executed it"
        )));
    }
    if !(200..300).contains(&status) {
        return Err(refusal(
            integer_field(&body, "err_code").or_else(|| integer_field(&body, "code")),
        ));
    }
    match integer_field(&body, "err_code").or_else(|| integer_field(&body, "code")) {
        Some(0) | None => Ok(ChannelReceipt {
            status: status.to_string(),
            retcode: 0,
            accepted: true,
            provider_message_id: None,
            detail: None,
            raw: body,
            observed_at: chrono::Utc::now(),
        }),
        Some(code) => Err(refusal(Some(code))),
    }
}

/// A percent-encoded query fragment for the optional list parameters.
///
/// A cursor is the platform's own opaque token; it may carry characters
/// that a raw URL would misread, so it is encoded like any other query
/// value.
fn list_query(cursor: Option<&str>, limit: Option<i64>) -> String {
    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
    if let Some(cursor) = cursor {
        serializer.append_pair("cursor", cursor);
    }
    if let Some(limit) = limit {
        serializer.append_pair("limit", &limit.to_string());
    }
    let query = serializer.finish();
    if query.is_empty() {
        String::new()
    } else {
        format!("?{query}")
    }
}

/// Why one official QQ call did not produce an accepted result.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum QqApiError {
    /// The platform answered and refused.
    #[error("qq official refused the request: {message} (err_code {code:?}, http {status})")]
    Rejected {
        /// The HTTP status.
        status: u16,
        /// The platform's own error code.
        code: Option<i64>,
        /// The platform's message.
        message: String,
    },
    /// The answer was lost; the request may have been executed.
    #[error("qq official outcome unknown: {0}")]
    Unknown(String),
    /// The answer arrived but cannot settle this message action.
    #[error("qq official outcome unknown: {detail}")]
    UncertainResponse {
        detail: String,
        response: Box<UnknownChannelResponse>,
    },
    /// The platform answered, but the answer did not carry what was promised.
    #[error("qq official answer was incomplete: {0}")]
    Incomplete(String),
}

/// The official QQ bot API client.
#[derive(Clone)]
pub struct QqOfficialApi {
    config: Arc<QqOfficialConfig>,
    http: PlatformHttp,
    tokens: TokenCache,
}

impl QqOfficialApi {
    /// Build a client for one bot configuration.
    pub fn new(config: Arc<QqOfficialConfig>, http: PlatformHttp) -> Self {
        Self {
            config,
            http,
            tokens: TokenCache::new(),
        }
    }

    /// The configuration this client serves.
    pub fn config(&self) -> &QqOfficialConfig {
        &self.config
    }

    /// The HTTP client this API uses, for attachment fetches.
    pub fn http(&self) -> &PlatformHttp {
        &self.http
    }

    /// The cached access token, if one is present.
    pub async fn cached_token(&self) -> Option<CachedToken> {
        self.tokens.peek().await
    }

    /// A valid access token, renewed when it is missing or close to expiry.
    pub async fn access_token(&self) -> Result<String, QqApiError> {
        if let Some(token) = self.tokens.peek().await {
            if !token.is_stale(TOKEN_RENEW_SKEW) {
                return Ok(token.value);
            }
        }
        let token = self.request_token().await?;
        self.tokens.store(token.clone()).await;
        Ok(token.value)
    }

    /// Ask the platform for a fresh access token.
    async fn request_token(&self) -> Result<CachedToken, QqApiError> {
        let secret = self.config.app_secret.as_deref().ok_or_else(|| {
            QqApiError::Incomplete("no app secret configured for this bot".to_string())
        })?;
        let url = format!("{}/app/getAppAccessToken", self.config.token_base());
        let body = json!({
            "appId": self.config.app_id,
            "clientSecret": secret,
        });
        let answer = self.http.post_json(&url, None, &body).await;
        let body = match answer {
            PlatformAnswer::Answered { body, .. } => body,
            PlatformAnswer::Rejected { status, code, message, .. } => {
                return Err(QqApiError::Rejected {
                    status,
                    code,
                    message,
                });
            }
            PlatformAnswer::Unknown { detail } => return Err(QqApiError::Unknown(detail)),
        };
        // Token acquisition requires a nonempty access_token.
        let code = integer_field(&body, "code").unwrap_or(0);
        if code != 0 {
            return Err(QqApiError::Rejected {
                status: 200,
                code: Some(code),
                message: text_field(&body, "message").unwrap_or_default(),
            });
        }
        let value = text_field(&body, "access_token").ok_or_else(|| {
            QqApiError::Incomplete("access token response carried no access_token".to_string())
        })?;
        let expires_in = integer_field(&body, "expires_in").unwrap_or(7200);
        Ok(CachedToken {
            value,
            expires_at: chrono::Utc::now() + chrono::Duration::seconds(expires_in),
        })
    }

    /// The `Authorization` header value of this bot.
    async fn authorization(&self) -> Result<String, QqApiError> {
        Ok(format!("QQBot {}", self.access_token().await?))
    }

    /// The WebSocket gateway address of this bot.
    ///
    /// The platform publishes a generic entry point (`GET /gateway`) and a
    /// sharded one (`GET /gateway/bot`). The generic one is tried first; a
    /// deployment that must shard configures the URL directly.
    pub async fn gateway_url(&self) -> Result<String, QqApiError> {
        if let Some(url) = &self.config.gateway_url {
            return Ok(url.clone());
        }
        let authorization = self.authorization().await?;
        for path in ["/gateway", "/gateway/bot"] {
            let url = format!("{}{path}", self.config.api_base());
            let headers = [("Authorization".to_string(), authorization.clone())];
            let answer = self.http.get_with_headers(&url, &headers).await;
            if let PlatformAnswer::Answered { body, .. } = answer {
                if let Some(gateway) = text_field(&body, "url") {
                    return Ok(gateway);
                }
            }
        }
        Err(QqApiError::Incomplete(
            "gateway discovery returned no url".to_string(),
        ))
    }

    /// The credential-free provenance of the gateway endpoint.
    pub async fn gateway_provenance(&self) -> String {
        match self.gateway_url().await {
            Ok(url) => endpoint_provenance(&url),
            Err(_) => "<unavailable>".to_string(),
        }
    }

    /// Finish all asynchronous prerequisites before the plugin checks the
    /// audience one last time. Only `PreparedMessage::post` can send it.
    pub(super) async fn prepare_message(
        &self,
        scope: super::outbound::OutboundScope,
        id: &str,
        mut body: Value,
        reply_to: Option<&str>,
        msg_seq: u32,
    ) -> Result<PreparedMessage<'_>, QqApiError> {
        use super::outbound::OutboundScope;
        let base = self.config.api_base();
        let url = match scope {
            OutboundScope::Private => format!("{base}/v2/users/{id}/messages"),
            OutboundScope::Group => format!("{base}/v2/groups/{id}/messages"),
            OutboundScope::Channel => format!("{base}/channels/{id}/messages"),
        };
        if let Some(reply) = reply_to {
            body["msg_id"] = Value::String(reply.to_string());
            body["msg_seq"] = json!(msg_seq);
        }
        Ok(PreparedMessage {
            http: &self.http,
            authorization: self.authorization().await?,
            url,
            body,
        })
    }

    /// Retract one message of a single chat.
    pub async fn retract_private(
        &self,
        openid: &str,
        message_id: &str,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/users/{openid}/messages/{message_id}",
            self.config.api_base()
        );
        self.delete_authorized(&url).await
    }

    /// Retract one message of a group.
    pub async fn retract_group(
        &self,
        group_openid: &str,
        message_id: &str,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/{group_openid}/messages/{message_id}",
            self.config.api_base()
        );
        self.delete_authorized(&url).await
    }

    /// Publish a typing indicator in a guild channel.
    ///
    /// The platform offers this only for channels. A single chat or a group
    /// has no typing endpoint, and this adapter does not pretend otherwise.
    pub async fn typing(&self, channel_id: &str) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/channels/{channel_id}/typing",
            self.config.api_base()
        );
        message_receipt(ChannelAction::Typing, self.post_authorized(&url, &json!({})).await?)
    }

    // ----------------------------------------------------------------
    // Group management
    //
    // Every call below is a named endpoint of the official platform's
    // management family. The platform decides what the bot may actually
    // do: a group-admin-only endpoint answers with its own permission
    // error (for example 40103012 when the owner closed the removal
    // switch, or 11253 when the app lacks the interface permission), and
    // this client reports that answer verbatim instead of guessing.
    // ----------------------------------------------------------------

    /// Basic information of one user.
    pub async fn user_info(&self, user_openid: &str) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/users/{user_openid}/info",
            self.config.api_base()
        );
        management_receipt(self.get_authorized(&url).await?)
    }

    /// Basic information of one group, including its owner.
    pub async fn group_info(&self, group_openid: &str) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/{group_openid}/info",
            self.config.api_base()
        );
        management_receipt(self.get_authorized(&url).await?)
    }

    /// This bot's state inside one group, including its admin permissions.
    pub async fn group_bot_state(&self, group_openid: &str) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/{group_openid}/bot_state",
            self.config.api_base()
        );
        management_receipt(self.get_authorized(&url).await?)
    }

    /// The member list of one group, paginated by the platform's cursor.
    pub async fn group_members(
        &self,
        group_openid: &str,
        cursor: Option<&str>,
        limit: Option<i64>,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/{group_openid}/members{}",
            self.config.api_base(),
            list_query(cursor, limit)
        );
        management_receipt(self.get_authorized(&url).await?)
    }

    /// One member of one group.
    pub async fn group_member(
        &self,
        group_openid: &str,
        member_openid: &str,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/{group_openid}/members/{member_openid}",
            self.config.api_base()
        );
        management_receipt(self.get_authorized(&url).await?)
    }

    /// The member blacklist of one group, paginated by the platform's cursor.
    pub async fn group_member_blacklist(
        &self,
        group_openid: &str,
        cursor: Option<&str>,
        limit: Option<i64>,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/{group_openid}/member_blacklist{}",
            self.config.api_base(),
            list_query(cursor, limit)
        );
        management_receipt(self.get_authorized(&url).await?)
    }

    /// The pending join requests of one group, paginated by the cursor.
    pub async fn group_join_requests(
        &self,
        group_openid: &str,
        cursor: Option<&str>,
        limit: Option<i64>,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/{group_openid}/join_request_list{}",
            self.config.api_base(),
            list_query(cursor, limit)
        );
        management_receipt(self.get_authorized(&url).await?)
    }

    /// The restrict-chat status of one group.
    pub async fn group_restrict_chat_setting(
        &self,
        group_openid: &str,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/{group_openid}/restrict_chat_setting",
            self.config.api_base()
        );
        management_receipt(self.get_authorized(&url).await?)
    }

    /// The announce list of one group, paginated by the platform's cursor.
    pub async fn group_announces(
        &self,
        group_openid: &str,
        cursor: Option<&str>,
        limit: Option<i64>,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/{group_openid}/announces{}",
            self.config.api_base(),
            list_query(cursor, limit)
        );
        management_receipt(self.get_authorized(&url).await?)
    }

    /// The join-approval strategy list of this bot, paginated by the cursor.
    pub async fn join_approval_strategies(
        &self,
        cursor: Option<&str>,
        limit: Option<i64>,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/join_approval_strategy{}",
            self.config.api_base(),
            list_query(cursor, limit)
        );
        management_receipt(self.get_authorized(&url).await?)
    }

    /// Remove up to 20 members from one group in one call.
    pub async fn batch_remove_members(
        &self,
        group_openid: &str,
        member_openids: &[String],
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/{group_openid}/batch_remove_members",
            self.config.api_base()
        );
        let body = json!({"member_openids": member_openids});
        management_receipt(self.post_authorized(&url, &body).await?)
    }

    /// Add or remove members of one group's blacklist, at most 20 at a time.
    pub async fn operate_member_blacklist(
        &self,
        group_openid: &str,
        op: &str,
        member_openids: &[String],
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/{group_openid}/member_blacklist",
            self.config.api_base()
        );
        let body = json!({"op": op, "member_openids": member_openids});
        management_receipt(self.post_authorized(&url, &body).await?)
    }

    /// Set member-level muting in one group. The `members` array carries the
    /// platform's own `SetMemberMuteState` objects (`op`, `member_openid`,
    /// `mute_expire_at`), at most 20 at a time.
    pub async fn set_member_mute(
        &self,
        group_openid: &str,
        members: &Value,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/{group_openid}/restrict_chat_setting",
            self.config.api_base()
        );
        let body = json!({"members": members});
        management_receipt(self.post_authorized(&url, &body).await?)
    }

    /// Approve or decline one join request of one group. The `body` carries
    /// the platform's own approval fields (`op`, `join_request_id`,
    /// `reject_reason`, `add_to_member_blacklist`).
    pub async fn approval_join_request(
        &self,
        group_openid: &str,
        member_openid: &str,
        body: &Value,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/{group_openid}/approval_join_request/{member_openid}",
            self.config.api_base()
        );
        management_receipt(self.post_authorized(&url, body).await?)
    }

    /// Create one join-approval strategy. The `body` carries the platform's
    /// own creation fields; `group_openids` and `group_ids` are exclusive.
    pub async fn create_join_approval_strategy(
        &self,
        body: &Value,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!("{}/v2/groups/join_approval_strategy", self.config.api_base());
        management_receipt(self.post_authorized(&url, body).await?)
    }

    /// Modify one join-approval strategy. The `body` carries the platform's
    /// own modification fields.
    pub async fn update_join_approval_strategy(
        &self,
        strategy_id: &str,
        body: &Value,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/join_approval_strategy/{strategy_id}",
            self.config.api_base()
        );
        management_receipt(self.patch_authorized(&url, body).await?)
    }

    /// Execute one join-approval strategy. The platform scans asynchronously
    /// (about ten minutes) and answers with its own acceptance.
    pub async fn execute_join_approval_strategy(
        &self,
        strategy_id: &str,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/join_approval_strategy/{strategy_id}/execute",
            self.config.api_base()
        );
        management_receipt(self.post_authorized(&url, &json!({})).await?)
    }

    /// Add or remove whitelist QQ numbers of one join-approval strategy, at
    /// most 10000 at a time.
    pub async fn update_strategy_whitelist(
        &self,
        strategy_id: &str,
        op: &str,
        whitelist_users: &[String],
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/join_approval_strategy/{strategy_id}/whitelist_users",
            self.config.api_base()
        );
        let body = json!({"op": op, "whitelist_users": whitelist_users});
        management_receipt(self.post_authorized(&url, &body).await?)
    }

    /// Delete one join-approval strategy.
    pub async fn delete_join_approval_strategy(
        &self,
        strategy_id: &str,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/v2/groups/join_approval_strategy/{strategy_id}",
            self.config.api_base()
        );
        management_receipt(self.delete_raw_authorized(&url).await?)
    }

    /// Upload media and return the platform's `file_info`.
    ///
    /// Small payloads are uploaded directly as base64 (`file_data`); larger
    /// ones use the platform's pre-upload / part-finish / merge flow. Both
    /// flows end in the same `POST /v2/.../files` call and the same
    /// `file_info`, which the message endpoint consumes as `media.file_info`.
    pub async fn upload_media(
        &self,
        scope: &MediaScope,
        bytes: &[u8],
        file_name: &str,
        file_type: u8,
    ) -> Result<UploadedMedia, QqApiError> {
        let upload_id = if bytes.len() > DIRECT_UPLOAD_LIMIT {
            Some(self.prepare_upload(scope, bytes, file_name, file_type).await?)
        } else {
            None
        };
        let mut body = json!({
            "file_type": file_type,
            "file_name": file_name,
            "srv_send_msg": false,
        });
        match &upload_id {
            Some(upload_id) => {
                body["upload_id"] = Value::String(upload_id.clone());
            }
            None => {
                body["file_data"] = Value::String(base64_encode(bytes));
            }
        }
        self.finish_upload(scope, body, upload_id).await
    }

    /// Let the platform fetch a public image itself.
    pub async fn upload_image_url(&self, scope: &MediaScope, url: &str) -> Result<UploadedMedia, QqApiError> {
        self.finish_upload(scope, json!({"file_type": 1, "url": url, "srv_send_msg": false}), None).await
    }

    async fn finish_upload(&self, scope: &MediaScope, body: Value, upload_id: Option<String>) -> Result<UploadedMedia, QqApiError> {
        let url = scope.files_url(self.config.api_base());
        let answer = self.post_upload(&url, &body).await?;
        let file_info = text_field(&answer, "file_info").ok_or_else(|| {
            QqApiError::Incomplete("media upload answer carried no file_info".to_string())
        })?;
        Ok(UploadedMedia {
            file_info,
            ttl: integer_field(&answer, "ttl"),
            upload_id,
        })
    }

    /// Start the chunked upload and push every part to its pre-signed URL.
    async fn prepare_upload(
        &self,
        scope: &MediaScope,
        bytes: &[u8],
        file_name: &str,
        file_type: u8,
    ) -> Result<String, QqApiError> {
        let url = scope.prepare_url(self.config.api_base());
        let body = json!({
            "file_type": file_type,
            "file_size": bytes.len().to_string(),
            "file_name": file_name,
            "md5": md5_hex(bytes),
            "sha1": sha1_hex(bytes),
            "md5_10m": md5_hex(&bytes[..bytes.len().min(10_002_432)]),
        });
        let answer = self.post_upload(&url, &body).await?;
        let upload_id = text_field(&answer, "upload_id").ok_or_else(|| {
            QqApiError::Incomplete("upload_prepare answer carried no upload_id".to_string())
        })?;
        let block_size = integer_field(&answer, "block_size").unwrap_or(5 * 1024 * 1024) as usize;
        let parts = answer
            .get("parts")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        for part in parts {
            let index = integer_field(&part, "index").unwrap_or(0) as usize;
            let Some(presigned) = text_field(&part, "presigned_url") else {
                continue;
            };
            let start = index * block_size;
            let end = (start + block_size).min(bytes.len());
            let chunk = &bytes[start.min(bytes.len())..end];
            let part_url = presigned;
            let response = self
                .http
                .client()
                .put(&part_url)
                .header("Content-Type", "application/octet-stream")
                .body(chunk.to_vec())
                .send()
                .await;
            let status = match response {
                Ok(response) => response.status().as_u16(),
                Err(error) => {
                    return Err(QqApiError::Unknown(crate::common::redact_transport_error(
                        &error.to_string(),
                    )));
                }
            };
            if !(200..300).contains(&status) {
                return Err(QqApiError::Rejected {
                    status,
                    code: None,
                    message: "media part upload refused".to_string(),
                });
            }
            let finish_url = scope.part_finish_url(self.config.api_base());
            let finish_body = json!({
                "upload_id": upload_id,
                "part_index": index,
                "block_size": block_size.to_string(),
                "md5": md5_hex(chunk),
            });
            self.post_upload(&finish_url, &finish_body).await?;
        }
        Ok(upload_id)
    }

    /// `POST` with the bot's authorization header.
    async fn post_authorized(&self, url: &str, body: &Value) -> Result<PlatformAnswer, QqApiError> {
        let authorization = self.authorization().await?;
        let headers = vec![("Authorization".to_string(), authorization)];
        Ok(self.http.post_json_with_headers(url, &headers, body).await)
    }

    /// `GET` with the bot's authorization header.
    async fn get_authorized(&self, url: &str) -> Result<PlatformAnswer, QqApiError> {
        let authorization = self.authorization().await?;
        let headers = vec![("Authorization".to_string(), authorization)];
        Ok(self.http.get_with_headers(url, &headers).await)
    }

    /// `PATCH` with the bot's authorization header.
    async fn patch_authorized(&self, url: &str, body: &Value) -> Result<PlatformAnswer, QqApiError> {
        let authorization = self.authorization().await?;
        let headers = vec![("Authorization".to_string(), authorization)];
        Ok(self.http.patch_json_with_headers(url, &headers, body).await)
    }

    /// `DELETE` with the bot's authorization header, settled by the caller's
    /// own acceptance vocabulary rather than the retract one.
    async fn delete_raw_authorized(&self, url: &str) -> Result<PlatformAnswer, QqApiError> {
        let authorization = self.authorization().await?;
        let headers = vec![("Authorization".to_string(), authorization)];
        Ok(self.http.delete_with_headers(url, &headers).await)
    }

    async fn post_upload(&self, url: &str, body: &Value) -> Result<Value, QqApiError> {
        match self.post_authorized(url, body).await? {
            PlatformAnswer::Answered { status, body } => {
                if let Some(code) =
                    integer_field(&body, "err_code").or_else(|| integer_field(&body, "code"))
                {
                    if code != 0 {
                        return Err(QqApiError::Rejected {
                            status,
                            code: Some(code),
                            message: text_field(&body, "message").unwrap_or_default(),
                        });
                    }
                }
                Ok(body)
            }
            PlatformAnswer::Rejected {
                status,
                code,
                message,
                ..
            } => Err(QqApiError::Rejected {
                status,
                code,
                message,
            }),
            PlatformAnswer::Unknown { detail } => Err(QqApiError::Unknown(detail)),
        }
    }

    /// `DELETE` with the bot's authorization header.
    async fn delete_authorized(&self, url: &str) -> Result<ChannelReceipt, QqApiError> {
        let authorization = self.authorization().await?;
        let headers = vec![("Authorization".to_string(), authorization)];
        message_receipt(
            ChannelAction::Retract,
            self.http.delete_with_headers(url, &headers).await,
        )
    }
}

pub(super) struct PreparedMessage<'a> {
    http: &'a PlatformHttp,
    authorization: String,
    url: String,
    body: Value,
}

impl PreparedMessage<'_> {
    pub(super) async fn post(self) -> Result<ChannelReceipt, QqApiError> {
        let headers = [("Authorization".to_string(), self.authorization)];
        let answer = self.http.post_json_with_headers(&self.url, &headers, &self.body).await;
        message_receipt(ChannelAction::Send, answer)
    }
}

/// The largest payload the platform accepts in the direct `file_data` upload.
pub const DIRECT_UPLOAD_LIMIT: usize = 5 * 1024 * 1024;

/// Which conversation scope an upload belongs to.
///
/// The official platform keeps the single-chat and the group upload
/// namespaces apart: a file uploaded for a single chat can never be sent to
/// a group. The scope therefore travels with the upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MediaScope {
    /// A single chat of one user OpenID.
    User(String),
    /// A group of one group OpenID.
    Group(String),
}

impl MediaScope {
    fn files_url(&self, base: &str) -> String {
        match self {
            MediaScope::User(openid) => format!("{base}/v2/users/{openid}/files"),
            MediaScope::Group(openid) => format!("{base}/v2/groups/{openid}/files"),
        }
    }

    fn prepare_url(&self, base: &str) -> String {
        match self {
            MediaScope::User(openid) => format!("{base}/v2/users/{openid}/upload_prepare"),
            MediaScope::Group(openid) => format!("{base}/v2/groups/{openid}/upload_prepare"),
        }
    }

    fn part_finish_url(&self, base: &str) -> String {
        match self {
            MediaScope::User(openid) => format!("{base}/v2/users/{openid}/upload_part_finish"),
            MediaScope::Group(openid) => format!("{base}/v2/groups/{openid}/upload_part_finish"),
        }
    }
}

/// What the platform answered after an upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UploadedMedia {
    /// The opaque `file_info` the message endpoint consumes.
    pub file_info: String,
    /// The lifetime of `file_info` in seconds, when the platform reported it.
    pub ttl: Option<i64>,
    /// The chunked upload id, when the chunked flow was used.
    pub upload_id: Option<String>,
}

/// Standard base64 with padding.
pub fn base64_encode(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

/// The MD5 of the bytes, lowercase hexadecimal.
pub fn md5_hex(bytes: &[u8]) -> String {
    format!("{:x}", md5::compute(bytes))
}

/// The SHA-1 of the bytes, lowercase hexadecimal.
pub fn sha1_hex(bytes: &[u8]) -> String {
    use sha1::Digest as _;
    let digest = sha1::Sha1::digest(bytes);
    hex::encode(digest)
}

#[cfg(test)]
mod reevaluate_tests {
    use super::*;

    #[test]
    fn reevaluate_unknown_send_refusal_settles_only_conclusive_send_refusals() {
        let observed_at = chrono::DateTime::parse_from_rfc3339("2026-12-19T10:00:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);

        // Historical QQ Official HTTP 400 carrying both err_code=40022001 and legacy code=11263.
        let legacy_400 = UnknownChannelResponse {
            http_status: 400,
            provider_message_id: None,
            raw: json!({
                "code": 11263,
                "err_code": 40022001,
                "message": "channel does not exist",
                "trace_id": "trace-400"
            }),
        };
        let refusal = reevaluate_unknown_send_refusal(ChannelAction::Send, &legacy_400, observed_at)
            .expect("legacy HTTP 400 40022001+11263 must deterministically re-evaluate to refusal");
        assert_eq!(refusal.status, "400");
        assert_eq!(refusal.retcode, 40022001);
        assert!(!refusal.accepted);
        assert_eq!(refusal.provider_message_id, None);
        assert_eq!(refusal.raw, legacy_400.raw);
        assert_eq!(refusal.observed_at, observed_at);

        // Truly uncertain or non-send responses must NEVER become refusals.
        let uncertain_cases = [
            (
                ChannelAction::Send,
                UnknownChannelResponse {
                    http_status: 500,
                    provider_message_id: None,
                    raw: json!({"err_code": 40022001, "message": "server error"}),
                },
            ),
            (
                ChannelAction::Send,
                UnknownChannelResponse {
                    http_status: 400,
                    provider_message_id: None,
                    raw: json!({}),
                },
            ),
            (
                ChannelAction::Send,
                UnknownChannelResponse {
                    http_status: 400,
                    provider_message_id: None,
                    raw: json!({"err_code": 304023, "message": "awaiting audit"}),
                },
            ),
            (
                ChannelAction::Send,
                UnknownChannelResponse {
                    http_status: 400,
                    provider_message_id: Some("msg-1".into()),
                    raw: json!({"err_code": 40022001, "code": 11263}),
                },
            ),
            (
                ChannelAction::Send,
                UnknownChannelResponse {
                    http_status: 200,
                    provider_message_id: None,
                    raw: json!({"id": "msg-2", "timestamp": "2026-12-19T10:00:00Z"}),
                },
            ),
            (ChannelAction::Retract, legacy_400),
        ];
        for (action, response) in uncertain_cases {
            assert!(
                reevaluate_unknown_send_refusal(action, &response, observed_at).is_none(),
                "must stay unknown for action={action:?} status={} body={}",
                response.http_status,
                response.raw
            );
        }
    }
}
