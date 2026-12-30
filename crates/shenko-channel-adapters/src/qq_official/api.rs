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
//! | stream send (C2C) | `POST /v2/users/{user_openid}/stream_messages` |
//! | interaction ack | `PUT /interactions/{interaction_id}` |
//! | channel retract | `DELETE /channels/{channel_id}/messages/{message_id}` |
//! | menu get/set | `GET/PUT /v2/menu` |
//! | panels | `GET/POST /v2/panels`, `GET/PUT/DELETE /v2/panels/{panel_id}`, `PUT /v2/panels/{panel_id}/target` |
//! | bot/guilds | `GET /users/@me`, `GET /users/@me/guilds`, `GET /guilds/{guild_id}`, `GET /guilds/{guild_id}/channels`, `GET /channels/{channel_id}` |
//! | guild members/roles/mute | `GET /guilds/{guild_id}/members[/{user_id}]`, `GET /guilds/{guild_id}/roles`, `PATCH /guilds/{guild_id}/mute`, `PATCH /guilds/{guild_id}/members/{user_id}/mute` |
//! | reactions | `PUT/DELETE/GET /channels/{channel_id}/messages/{message_id}/reactions/{type}/{id}` |
//! | channel pins | `GET /channels/{channel_id}/pins`, `PUT/DELETE /channels/{channel_id}/pins/{message_id}` |
//! | channel schedules (official docs mark offline) | `GET/POST /channels/{channel_id}/schedules`, `DELETE /channels/{channel_id}/schedules/{schedule_id}` |
//! | channel DMs | `POST /users/@me/dms`, `POST /dms/{guild_id}/messages` |
//!
//! The access token is requested with the app ticket and renewed before it
//! expires. It is sent as `Authorization: QQBot {token}` and never appears in
//! a URL, a log line or a receipt.

use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Value, json};
use shenko_types::channel::{
    ChannelAction, ChannelAttachment, ChannelReceipt, UnknownChannelResponse,
};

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

/// Documented QQ pre-send refusal error codes.
fn send_refusal_code(code: i64) -> bool {
    matches!(
        code,
        // Invalid request, credentials, permission or nonexistent recipient.
        50006
            | 40011000..=40011003
            | 40011005
            | 40011007
            | 40011020..=40011022
            | 40011026..=40011029
            | 40011032
            | 40011033
            | 40011035..=40011040
            | 40012001
            | 40012002
            | 40012004..=40012011
            | 40022001
            // Unsupported payload, expired reply, audience restrictions or quota.
            | 40034002
            | 40034005..=40034013
            | 40034024..=40034036
            | 40034100..=40034103
            | 40034105..=40034116
            | 40034119
            | 40034124..=40034128
            | 40034130..=40034135
            | 40034137..=40034140
            | 40034142..=40034146
            | 40054002..=40054004
            | 40054007..=40054011
            | 40054013
            | 40054017
            | 40054018
            | 40061001
    )
}

/// QQ error codes that indicate audit / uncertain external state and MUST NEVER
/// be folded into a deterministic refusal even when paired with another code.
fn is_audit_or_uncertain_code(code: i64) -> bool {
    matches!(code, 304023 | 304024 | 40034120)
}

/// Explicit dual-code pairs where QQ Official returns both a v2 `err_code` and
/// a legacy `code` that conclusively agree on a pre-effect client refusal.
fn known_dual_client_refusal(action: ChannelAction, err_code: i64, legacy_code: i64) -> bool {
    if is_audit_or_uncertain_code(err_code) || is_audit_or_uncertain_code(legacy_code) {
        return false;
    }
    if matches!(
        (err_code, legacy_code),
        (40022001, 11263) | (40012010, 11253)
    ) {
        return true;
    }
    match action {
        ChannelAction::Send => send_refusal_code(err_code) && send_refusal_code(legacy_code),
        ChannelAction::Retract | ChannelAction::Typing => {
            (send_refusal_code(err_code) || matches!(err_code, 40064004 | 40103011 | 40103012))
                && (send_refusal_code(legacy_code) || matches!(legacy_code, 11253 | 11263))
        }
        _ => false,
    }
}

/// QQ's API call guide lists timeouts, deduplication and even successful
/// submission for audit among the 400xxxxx codes. Only documented denials
/// before a send qualify. Error text is mutable and never used as evidence.
fn send_refusal(code: i64, body: &Value) -> bool {
    send_refusal_code(code)
        && body.as_object().is_some_and(|fields| {
            fields.iter().all(|(key, value)| match key.as_str() {
                "code" | "err_code" => true,
                "message" | "msg" | "trace_id" => value.is_string(),
                // Includes id, timestamp and data.message_audit. Never discard
                // possible evidence of an accepted or still-pending message.
                _ => false,
            })
        })
}

/// Human-readable explanation for documented QQ Official refusals
/// where the platform's raw error message alone can be terse or ambiguous.
pub fn send_refusal_hint(code: i64) -> Option<&'static str> {
    match code {
        11253 | 40012010 => Some("应用无该接口访问权限，请到开放平台申请权限，不要重试。"),
        40034003 => Some("富媒体文件上传超时，外部 URL 下载超时可改用有界 file_data 上传。"),
        40034142 => Some(
            "QQ 平台拒绝了 @全体成员（err_code 40034142）：该群今日 @全体成员 配额已用完，请改发不带 mention_all 的普通消息或明日再试。",
        ),
        40034143 => Some(
            "QQ 平台拒绝了 @全体成员（err_code 40034143）：机器人在该群没有 @全体成员 权限（需要群管理员身份及群主开启 @全体成员 权限），请改发不带 mention_all 的普通消息。",
        ),
        40061001 => Some("请求参数无效，请核对目标 ID、完整消息 ID 或参数格式，不要用相同参数重复重试。"),
        40064004 => Some("消息已超过平台 2 分钟撤回时限或不可撤回，不要重复重试。"),
        _ => None,
    }
}

/// Shared by message dispatch and independent OpenAPI acceptance probes.
/// See the QQ API call guide and the send/DELETE schemas in channel-adapters.md.
pub fn message_verdict(action: ChannelAction, status: u16, body: &Value) -> MessageVerdict {
    use MessageVerdict::{Accepted, Refused, Unknown};

    let send_client_error =
        action == ChannelAction::Send && matches!(status, 400 | 401 | 403 | 404 | 405 | 422 | 429);
    // Synchronous 4xx (excluding 408 Request Timeout) on DELETE retract / typing
    // is a deterministic client/auth/parameter rejection with zero external effect.
    let non_send_client_error = matches!(action, ChannelAction::Retract | ChannelAction::Typing)
        && matches!(status, 400..=407 | 409..=499);
    let client_error = send_client_error || non_send_client_error;
    if !client_error
        && status != 200
        && !(status == 204 && action == ChannelAction::Retract && body.is_null())
    {
        return Unknown("no synchronous success status for this action");
    }
    let err_code = if body.get("err_code").is_some() {
        let Some(value) = integer_field(body, "err_code") else {
            return Unknown("malformed platform code");
        };
        Some(value)
    } else {
        None
    };
    let legacy_code = if body.get("code").is_some() {
        let Some(value) = integer_field(body, "code") else {
            return Unknown("malformed platform code");
        };
        Some(value)
    } else {
        None
    };
    // Guard BOTH code fields against audit / uncertain codes regardless of field order.
    if err_code.is_some_and(is_audit_or_uncertain_code)
        || legacy_code.is_some_and(is_audit_or_uncertain_code)
    {
        return Unknown("message awaiting audit");
    }
    let code = match (err_code, legacy_code) {
        (Some(e), Some(c)) if e == c => Some(e),
        (Some(e), Some(c)) => {
            // Only explicitly allowlisted dual-code refusal pairs settle on 4xx;
            // any unknown combination or zero-paired code stays Unknown.
            let compatible_dual_refusal =
                client_error && e != 0 && c != 0 && known_dual_client_refusal(action, e, c);
            if !compatible_dual_refusal {
                return Unknown("conflicting platform codes");
            }
            Some(e)
        }
        (Some(e), None) => Some(e),
        (None, Some(c)) => Some(c),
        (None, None) => None,
    };
    let has_id = body["id"].as_str().is_some_and(|id| !id.trim().is_empty());
    match code {
        Some(value) if is_audit_or_uncertain_code(value) => {
            return Unknown("message awaiting audit");
        }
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
        Some(0) if client_error => return Unknown("conflicting zero code on client error"),
        None if non_send_client_error => {
            if has_id {
                return Unknown("message id accompanied by a refusal");
            }
            if body.get("raw_base64").is_some() {
                return Unknown("malformed binary refusal body");
            }
            return Refused(i64::from(status));
        }
        _ if send_client_error => return Unknown("client error without a refusal code"),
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
    let (status, mut body) = match answer {
        PlatformAnswer::Answered { status, body }
        | PlatformAnswer::Rejected { status, body, .. } => (status, body),
        PlatformAnswer::Unknown { detail } => return Err(QqApiError::Unknown(safe_detail(detail))),
    };
    let verdict = message_verdict(action, status, &body);
    clean_evidence(&mut body, !matches!(verdict, MessageVerdict::Accepted { .. }));
    let (accepted, retcode) = match verdict {
        // ChannelReceipt requires a normalized return code. Only raw records
        // whether QQ actually supplied one.
        MessageVerdict::Accepted { .. } => (true, 0),
        MessageVerdict::Refused(code) => (false, code),
        MessageVerdict::Unknown(reason) => {
            // Keep printable error text strictly free of response message/body/trace_id
            // (a 5xx or uncertain body may echo private content). Structured, redacted
            // diagnostics are projected solely from the sealed CAS evidence receipt.
            let codes = format_uncertain_codes(&body);
            let detail = if codes.is_empty() {
                format!("{action:?} HTTP {status}: {reason}")
            } else {
                format!("{action:?} HTTP {status}: {reason}（{codes}）")
            };
            return Err(QqApiError::UncertainResponse {
                detail,
                response: Box::new(UnknownChannelResponse {
                    http_status: status,
                    provider_message_id: text_field(&body, "id"),
                    raw: body,
                }),
            });
        }
    };
    let detail = if accepted {
        None
    } else {
        Some(format_refusal_detail(status, &body, Some(retcode)))
    };
    Ok(ChannelReceipt {
        status: status.to_string(),
        retcode,
        accepted,
        provider_message_id: (accepted && action == ChannelAction::Send)
            .then(|| text_field(&body, "id"))
            .flatten(),
        detail,
        raw: body,
        observed_at: chrono::Utc::now(),
    })
}

fn contains_sk_secret(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut offset = 0;
    while let Some(pos) = lower[offset..].find("sk-") {
        let start = offset + pos;
        let boundary_ok = start == 0 || !bytes[start - 1].is_ascii_alphanumeric();
        if boundary_ok {
            let run = bytes[start + 3..]
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                .count();
            if run >= 8 {
                return true;
            }
        }
        offset = start + 3;
    }
    false
}

/// 响应会封存并可能投影给主体。整段丢弃含签名的文本，避免错误信息
/// 回显地址、编码后的查询串或无法安全解析的二进制正文。
fn sensitive_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    [
        "presigned",
        "preview_url",
        "signature",
        "q-sign",
        "x-amz-",
        "x-cos-",
        "token",
        "bearer ",
        "basic ",
        "authorization",
        "secret",
        "api_key",
        "apikey",
        "api-key",
        "x-api-key",
        "passwd",
        "password",
        "pwd=",
        "pwd:",
        "private_key",
        "private-key",
        "access_key",
        "access-key",
        "cookie",
        "sig=",
        "sig%3d",
        "sign=",
        "credential=",
        "ossaccesskeyid",
        "access_key_id",
        "accesskeyid",
        "key-pair-id",
        "x-oss-",
        "x-goog-",
        "ghp_",
        "gho_",
        "github_pat_",
        "akia",
    ]
    .iter()
    .any(|key| lower.contains(key))
        || lower.contains("%3f")
        || contains_sk_secret(&lower)
}

fn clean_evidence(value: &mut Value, abnormal: bool) {
    match value {
        Value::Object(fields) => fields.retain(|key, item| {
            let name = key.to_ascii_lowercase().replace(['-', '_'], "");
            if matches!(
                name.as_str(),
                "previewurl"
                    | "presignedurl"
                    | "rawbase64"
                    | "authorization"
                    | "credential"
                    | "sig"
                    | "sign"
                    | "fileinfo"
                    | "filedata"
                    | "accesskey"
                    | "secretkey"
                    | "apikey"
                    | "passwd"
                    | "password"
                    | "pwd"
                    | "privatekey"
                    | "cookie"
                    | "setcookie"
                    | "qkeytime"
                    | "qak"
            ) || name.ends_with("token")
                || name.ends_with("secret")
                || name.ends_with("signature")
                || name.ends_with("apikey")
                || name.ends_with("password")
                || name.ends_with("passwd")
                || name.starts_with("xamz")
                || name.starts_with("xcos")
                || name.starts_with("qsign")
                || sensitive_text(key)
            {
                return false;
            }
            clean_evidence(item, abnormal);
            true
        }),
        Value::Array(items) => items.iter_mut().for_each(|item| clean_evidence(item, abnormal)),
        Value::String(text) if sensitive_text(text) || (abnormal && text.contains("://")) => *value = Value::Null,
        _ => {}
    }
}

fn safe_detail(detail: String) -> String {
    if sensitive_text(&detail) || detail.contains("://") {
        "平台返回的信息含临时凭据，已省略".into()
    } else {
        detail
    }
}

fn bounded_single_line(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut last_space = false;
    let mut count = 0usize;
    for ch in text.trim().chars() {
        let normalized = if ch.is_whitespace() { ' ' } else { ch };
        if normalized == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        if count >= max_chars {
            out.push('…');
            break;
        }
        out.push(normalized);
        count += 1;
    }
    out
}

/// Format only safe numeric platform error codes for printable uncertain errors.
/// Never copies response `message`, `msg`, `raw_text`, or `trace_id`.
fn format_uncertain_codes(body: &Value) -> String {
    let err = integer_field(body, "err_code");
    let code = integer_field(body, "code");
    let mut parts = Vec::new();
    if let Some(e) = err {
        parts.push(format!("err_code={e}"));
    }
    if let Some(c) = code
        && Some(c) != err
    {
        parts.push(format!("code={c}"));
    }
    parts.join("，")
}

/// Extract bounded, credential-free error fields (`err_code`, `code`, `message`,
/// optional `trace_id`, or bounded `raw_text`) from a cleaned QQ JSON body.
fn format_response_fields(body: &Value, include_trace_id: bool) -> String {
    let err = integer_field(body, "err_code");
    let code = integer_field(body, "code");
    let mut parts = Vec::new();
    if let Some(e) = err {
        parts.push(format!("err_code={e}"));
    }
    if let Some(c) = code
        && Some(c) != err
    {
        parts.push(format!("code={c}"));
    }
    if let Some(msg) = text_field(body, "message").or_else(|| text_field(body, "msg")) {
        let cleaned = bounded_single_line(&safe_detail(msg), 180);
        if !cleaned.is_empty() {
            parts.push(format!("message={cleaned}"));
        }
    } else if let Some(raw_text) = text_field(body, "raw_text") {
        let cleaned = bounded_single_line(&safe_detail(raw_text), 160);
        if !cleaned.is_empty() {
            parts.push(format!("body={cleaned}"));
        }
    }
    if include_trace_id
        && let Some(trace) = text_field(body, "trace_id")
    {
        let cleaned = bounded_single_line(&safe_detail(trace), 64);
        if !cleaned.is_empty() {
            parts.push(format!("trace_id={cleaned}"));
        }
    }
    parts.join("，")
}

/// Build a full, sanitized refusal detail preserving HTTP status, QQ error
/// codes, platform message, trace_id and any stable refusal hint.
fn format_refusal_detail(status: u16, body: &Value, primary_code: Option<i64>) -> String {
    let fields = format_response_fields(body, true);
    let base = if fields.is_empty() {
        format!("HTTP {status} 平台拒绝请求")
    } else {
        format!("HTTP {status}，{fields}")
    };
    let hint_code = primary_code
        .or_else(|| integer_field(body, "err_code"))
        .or_else(|| integer_field(body, "code"));
    let legacy_code = integer_field(body, "code");
    let hint = hint_code
        .and_then(send_refusal_hint)
        .or_else(|| legacy_code.and_then(send_refusal_hint));
    match hint {
        Some(hint) => format!("{hint}（{base}）"),
        None => base,
    }
}

/// 只有确定成功的中间上传结果可在内存中保留预签名地址。
enum ManagementResult {
    Accepted(u16, Value),
    Refused {
        status: u16,
        code: Option<i64>,
        receipt: ChannelReceipt,
    },
}

fn management_result(answer: PlatformAnswer) -> Result<ManagementResult, QqApiError> {
    let (status, mut body) = match answer {
        PlatformAnswer::Answered { status, body }
        | PlatformAnswer::Rejected { status, body, .. } => (status, body),
        PlatformAnswer::Unknown { detail } => return Err(QqApiError::Unknown(safe_detail(detail))),
    };
    let err = integer_field(&body, "err_code");
    let code = integer_field(&body, "code");
    let business = err.or(code);
    let success = (200..300).contains(&status);
    let client_error = matches!(status, 400..=407 | 409..=499);
    let zero_on_error = !success && (err == Some(0) || code == Some(0));
    let audit_uncertain =
        err.is_some_and(is_audit_or_uncertain_code) || code.is_some_and(is_audit_or_uncertain_code);
    // On 4xx refusals, QQ frequently returns both a legacy `code` (e.g. 11253)
    // and a v2 `err_code` (e.g. 40012010). Two non-zero codes on 4xx agree on
    // refusal only when neither is an audit/uncertain signal; conflicting zero
    // vs non-zero or conflicting 2xx codes stay Unknown.
    let conflicting_codes = matches!((err, code), (Some(a), Some(b)) if a != b && !(client_error && a != 0 && b != 0 && !audit_uncertain));
    let raw_text_uncertain = body.get("raw_text").is_some() && !client_error;
    if !matches!(status, 200..=299 | 400..=499)
        || matches!(status, 202 | 408)
        || audit_uncertain
        || zero_on_error
        || raw_text_uncertain
        || body.get("raw_base64").is_some()
        || (body.get("err_code").is_some() && err.is_none())
        || (body.get("code").is_some() && code.is_none())
        || conflicting_codes
    {
        clean_evidence(&mut body, true);
        let codes = format_uncertain_codes(&body);
        let detail = if codes.is_empty() {
            format!("HTTP {status} 未能确认管理操作结果")
        } else {
            format!("HTTP {status} 未能确认管理操作结果（{codes}）")
        };
        return Err(QqApiError::UncertainResponse {
            detail,
            response: Box::new(UnknownChannelResponse {
                http_status: status,
                provider_message_id: None,
                raw: body,
            }),
        });
    }
    if success && matches!(business, Some(0) | None) {
        return Ok(ManagementResult::Accepted(status, body));
    }
    clean_evidence(&mut body, true);
    let detail = format_refusal_detail(status, &body, business);
    let receipt = ChannelReceipt {
        status: status.to_string(),
        retcode: business.unwrap_or(i64::from(status)),
        accepted: false,
        provider_message_id: None,
        detail: (!detail.is_empty()).then_some(detail),
        raw: body,
        observed_at: chrono::Utc::now(),
    };
    Ok(ManagementResult::Refused {
        status,
        code: business,
        receipt,
    })
}

fn management_receipt(answer: PlatformAnswer) -> Result<ChannelReceipt, QqApiError> {
    match management_result(answer)? {
        ManagementResult::Refused { receipt, .. } => Ok(receipt),
        ManagementResult::Accepted(status, mut body) => {
            clean_evidence(&mut body, false);
            Ok(ChannelReceipt {
                status: status.to_string(),
                retcode: 0,
                accepted: true,
                provider_message_id: None,
                detail: None,
                raw: body,
                observed_at: chrono::Utc::now(),
            })
        }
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

/// Attach the stable error-code hint to the platform's own message, keeping
/// the message verbatim and both the code and the hint readable.
pub fn attach_error_hint(message: String, code: Option<i64>) -> String {
    let Some(code) = code else {
        return message;
    };
    let Some(hint) = send_refusal_hint(code) else {
        return message;
    };
    if message.contains(hint) {
        message
    } else if message.trim().is_empty() {
        hint.to_owned()
    } else {
        format!("{hint}（平台返回：{message}）")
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

impl QqApiError {
    /// Build a refusal answer, attaching the stable code hint when one exists.
    pub fn rejected(status: u16, code: Option<i64>, message: String) -> Self {
        Self::Rejected {
            status,
            code,
            message: attach_error_hint(safe_detail(message), code),
        }
    }
}

/// Percent-encode one URL path segment (not a full path).
pub(super) fn encode_segment(segment: &str) -> String {
    let mut out = String::with_capacity(segment.len());
    for byte in segment.as_bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(*byte));
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

/// Decode a percent-encoded path segment produced by [`encode_segment`].
pub(super) fn decode_segment(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = char::from(bytes[i + 1]).to_digit(16)?;
            let lo = char::from(bytes[i + 2]).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// 拒绝本地、保留、文档和特殊用途地址。
pub fn private_or_reserved_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_documentation()
                || ip.is_multicast()
                || matches!(
                    ip.octets(),
                    [0 | 240..=255, ..]
                        | [100, 64..=127, ..]
                        | [198, 18..=19, ..]
                        | [192, 0, 0, _]
                        | [192, 88, 99, _]
                )
        }
        IpAddr::V6(ip) => {
            // 只接受全球单播地址，排除转换、文档和特殊用途地址段。
            !(0x2000..=0x3fff).contains(&ip.segments()[0])
                || matches!(
                    ip.segments(),
                    [0x2001, 0..=0x1ff | 0xdb8, ..] | [0x2002, ..] | [0x3fff, 0..=0xfff, ..]
                )
        }
    }
}

/// Check an external rich-media URL before it is handed to the platform or
/// fetched by this adapter.
///
/// Only `https://` addresses without embedded credentials and without a
/// loopback/private/link-local literal host are accepted. A domain name is
/// additionally resolved and checked before this adapter itself fetches it
/// ([`fetch_public_media_bounded`]).
pub fn validate_media_url(url: &str) -> Result<url::Url, String> {
    let parsed =
        url::Url::parse(url).map_err(|error| format!("media URL is not valid: {error}"))?;
    if parsed.scheme() != "https" {
        return Err(format!(
            "media URL must use https, got scheme {}",
            parsed.scheme()
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("media URL must not carry credentials".to_string());
    }
    let host = parsed
        .host()
        .ok_or_else(|| "media URL carries no host".to_string())?;
    match host {
        url::Host::Ipv4(ip) => {
            if private_or_reserved_ip(IpAddr::V4(ip)) {
                return Err(
                    "media URL host is a private, loopback or link-local IP; refused (SSRF guard)"
                        .to_string(),
                );
            }
        }
        url::Host::Ipv6(ip) => {
            if private_or_reserved_ip(IpAddr::V6(ip)) {
                return Err(
                    "media URL host is a private, loopback or link-local IP; refused (SSRF guard)"
                        .to_string(),
                );
            }
        }
        url::Host::Domain(name) => {
            let lowered = name.trim_end_matches('.').to_ascii_lowercase();
            if lowered == "localhost"
                || lowered.ends_with(".localhost")
                || lowered.ends_with(".local")
                || lowered.ends_with(".internal")
            {
                return Err("media URL host is local/private; refused (SSRF guard)".to_string());
            }
        }
    }
    Ok(parsed)
}

/// Fetch an external media URL under a strict byte bound after checking that
/// every resolved address is public.
///
/// Redirects are never followed, the body is read in chunks and the chunk
/// that would exceed `max_bytes` stops the fetch. Transport errors are
/// credential-free and redacted.
async fn public_client(url: &str) -> Result<(reqwest::Client, url::Url), String> {
    let parsed = validate_media_url(url)?;
    let mut builder = reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(60));
    if let Some(host) = parsed.domain() {
        let port = parsed.port_or_known_default().unwrap_or(443);
        let addresses: Vec<_> = tokio::time::timeout(
            Duration::from_secs(10),
            tokio::net::lookup_host((host, port)),
        )
        .await
        .map_err(|_| "媒体域名解析超时")?
        .map_err(|_| "无法解析媒体域名")?
        .collect();
        if addresses.is_empty() || addresses.iter().any(|a| private_or_reserved_ip(a.ip())) {
            return Err("媒体地址不是公网地址".into());
        }
        // 只连接本次验证过的地址，避免再次解析、系统代理和跳转改变目的地。
        builder = builder.resolve_to_addrs(host, &addresses);
    }
    Ok((builder.build().map_err(|_| "无法创建媒体客户端")?, parsed))
}

pub(super) async fn fetch_public_media_bounded(
    url: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    let (client, url) = public_client(url).await?;
    let response = client.get(url).send().await.map_err(|_| "媒体下载失败")?;
    let status = response.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(format!("media fetch refused with http {status}"));
    }
    if let Some(length) = response.content_length()
        && length > max_bytes
    {
        return Err(format!(
            "media is {length} bytes, above the {max_bytes} byte limit"
        ));
    }
    let mut bytes = Vec::new();
    let mut response = response;
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => {
                if bytes.len() as u64 + chunk.len() as u64 > max_bytes {
                    return Err(format!(
                        "media exceeds the {max_bytes} byte limit; bounded fetch stopped"
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(error) => {
                return Err(format!(
                    "media body failed: {}",
                    crate::common::redact_transport_error(&error.without_url().to_string())
                ));
            }
        }
    }
    Ok(bytes)
}

/// 只读取运行时已封存的临时副本，上传前再次比对摘要。
pub(super) async fn read_media_attachment(
    attachment: &ChannelAttachment,
) -> Result<Vec<u8>, String> {
    use tokio::io::AsyncReadExt;
    let object = attachment.object.as_ref().ok_or("媒体尚未由运行时封存")?;
    let path = attachment
        .locator
        .path
        .as_deref()
        .ok_or("缺少封存媒体的临时副本")?;
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|_| "无法读取临时副本")?;
    let mut bytes = Vec::new();
    file.take(MEDIA_HARD_LIMIT + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| "媒体读取失败")?;
    if bytes.is_empty()
        || bytes.len() as u64 > MEDIA_HARD_LIMIT
        || shenko_types::object::Digest::blake3(&bytes) != object.digest
    {
        return Err("媒体为空、超限或与封存内容不符".into());
    }
    Ok(bytes)
}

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
            PlatformAnswer::Rejected {
                status,
                code,
                message,
                ..
            } => {
                return Err(QqApiError::rejected(status, code, message));
            }
            PlatformAnswer::Unknown { detail } => return Err(QqApiError::Unknown(safe_detail(detail))),
        };
        // Token acquisition requires a nonempty access_token.
        let code = integer_field(&body, "code").unwrap_or(0);
        if code != 0 {
            return Err(QqApiError::rejected(
                200,
                Some(code),
                text_field(&body, "message").unwrap_or_default(),
            ));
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

    /// `POST /v2/users/{user_openid}/stream_messages`。
    pub(super) async fn prepare_stream(
        &self,
        user_openid: &str,
        body: Value,
    ) -> Result<PreparedMessage<'_>, QqApiError> {
        Ok(PreparedMessage {
            http: &self.http,
            authorization: self.authorization().await?,
            url: format!(
                "{}/v2/users/{user_openid}/stream_messages",
                self.config.api_base()
            ),
            body,
        })
    }

    /// `DELETE /v2/users/{user_openid}/messages/{message_id}`。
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
    /// `DELETE /v2/groups/{group_openid}/messages/{message_id}`。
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

    /// Retract one message of a guild channel.
    ///
    /// Official endpoint: `DELETE /channels/{channel_id}/messages/{message_id}`
    /// with optional `hidetip`. Success is HTTP 200 (no message body).
    pub async fn retract_channel(
        &self,
        channel_id: &str,
        message_id: &str,
        hidetip: bool,
    ) -> Result<ChannelReceipt, QqApiError> {
        let url = format!(
            "{}/channels/{channel_id}/messages/{message_id}?hidetip={hidetip}",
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

    /// 仅允许 operations 中已登记的方法和路径。私信和撤回使用消息的严格回执。
    pub(super) async fn operation(
        &self,
        endpoint: &super::operations::Endpoint,
        params: &Value,
    ) -> Result<ChannelReceipt, QqApiError> {
        use super::operations::Method::*;
        let (path, body) = endpoint
            .request(params)
            .map_err(|detail| QqApiError::rejected(0, None, detail))?;
        let url = format!("{}{path}", self.config.api_base());
        let answer = match endpoint.method {
            Get => self.get_authorized(&url).await?,
            Post => self.post_authorized(&url, &body).await?,
            Put => self.put_authorized(&url, &body).await?,
            Patch => self.patch_authorized(&url, &body).await?,
            Delete if body.as_object().is_some_and(|o| !o.is_empty()) => {
                let request = self
                    .http
                    .client()
                    .delete(&url)
                    .header("Authorization", self.authorization().await?)
                    .json(&body);
                self.http.send(request).await
            }
            Delete => self.delete_raw_authorized(&url).await?,
        };
        match endpoint.operation.name {
            "dms_send" => message_receipt(ChannelAction::Send, answer),
            "dms_retract" => message_receipt(ChannelAction::Retract, answer),
            _ => management_receipt(answer),
        }
    }

    /// Markdown 素材使用 `POST /v2/media-images/prepare`、预签名 PUT 和
    /// `POST /v2/media-images/complete`。预签名 URL 不进入回执或日志。
    pub(super) async fn upload_markdown_image(
        &self,
        attachment: &ChannelAttachment,
    ) -> Result<ChannelReceipt, QqApiError> {
        let bytes = read_media_attachment(attachment)
            .await
            .map_err(QqApiError::Incomplete)?;
        let mime = attachment.mime.as_deref().unwrap_or_default();
        if bytes.len() > 10 * 1024 * 1024
            || !matches!(
                mime,
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            )
        {
            return Err(QqApiError::rejected(
                0,
                None,
                "素材须为不超过 10 MB 的 PNG/JPEG/GIF/WebP".into(),
            ));
        }
        let base = self.config.api_base();
        let md5 = md5_hex(&bytes);
        let body = json!({"file_name":attachment.name,"file_size":bytes.len(),"content_type":mime,"md5":md5,"sha1":sha1_hex(&bytes)});
        let answer = self
            .post_authorized(&format!("{base}/v2/media-images/prepare"), &body)
            .await?;
        let prepared = match management_result(answer)? {
            ManagementResult::Accepted(_, data) => data,
            ManagementResult::Refused { receipt, .. } => return Ok(receipt),
        };
        let upload_id = prepared["upload_id"]
            .as_str()
            .ok_or_else(|| QqApiError::Incomplete("缺少 upload_id".into()))?;
        let presigned = prepared["presigned_url"]
            .as_str()
            .ok_or_else(|| QqApiError::Incomplete("缺少素材上传地址".into()))?;
        let (client, url) = public_client(presigned)
            .await
            .map_err(QqApiError::Incomplete)?;
        let response = client
            .put(url)
            .header("Content-Type", mime)
            .body(bytes)
            .send()
            .await
            .map_err(|_| QqApiError::Unknown("素材上传未收到响应".into()))?;
        if !response.status().is_success()
            || !response
                .headers()
                .get("etag")
                .and_then(|h| h.to_str().ok())
                .is_some_and(|etag| etag.trim_matches('"').eq_ignore_ascii_case(&md5))
        {
            return Err(QqApiError::Incomplete("素材上传未确认或 ETag 不符".into()));
        }
        management_receipt(
            self.post_authorized(
                &format!("{base}/v2/media-images/complete"),
                &json!({"upload_id":upload_id,"md5":md5}),
            )
            .await?,
        )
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
        if bytes.is_empty()
            || bytes.len() as u64 > MEDIA_HARD_LIMIT
            || !(1..=4).contains(&file_type)
        {
            return Err(QqApiError::Incomplete("媒体为空、超限或类型无效".into()));
        }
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

    /// Let the platform fetch a public media URL itself.
    ///
    /// `POST /v2/users/{user_openid}/files` 或 `POST /v2/groups/{group_openid}/files`，
    /// 指定 `file_type`、`url` 和 `srv_send_msg: false`。
    pub(super) async fn upload_url(
        &self,
        scope: &MediaScope,
        url: &str,
        file_type: u8,
        file_name: &str,
    ) -> Result<UploadedMedia, QqApiError> {
        self.upload_url_with_fallback(scope, url, file_type, file_name,
            fetch_public_media_bounded(url, MEDIA_HARD_LIMIT)).await
    }

    /// 仅在腾讯明确拒绝 URL 上传后才启动下载，其他结果均不轮询下载任务。
    pub(super) async fn upload_url_with_fallback(
        &self,
        scope: &MediaScope,
        url: &str,
        file_type: u8,
        file_name: &str,
        download: impl Future<Output = Result<Vec<u8>, String>>,
    ) -> Result<UploadedMedia, QqApiError> {
        validate_media_url(url).map_err(QqApiError::Incomplete)?;
        let mut body = json!({"file_type":file_type,"url":url,"srv_send_msg":false});
        if file_type == 4 {
            body["file_name"] = json!(file_name);
        }
        match self.finish_upload(scope, body, None).await {
            Err(QqApiError::Rejected {
                code: Some(40034003),
                status,
                ..
            }) if (200..500).contains(&status) => {
                let bytes = download
                    .await
                    .map_err(|reason| QqApiError::rejected(status, Some(40034003), reason))?;
                self.upload_media(scope, &bytes, file_name, file_type).await
            }
            result => result,
        }
    }

    async fn finish_upload(&self, scope: &MediaScope, body: Value, upload_id: Option<String>) -> Result<UploadedMedia, QqApiError> {
        let url = scope.files_url(self.config.api_base());
        let answer = self.post_upload(&url, &body).await?;
        let file_info = text_field(&answer, "file_info")
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                QqApiError::Incomplete("media upload answer carried no file_info".to_string())
            })?;
        Ok(UploadedMedia {
            file_info,
            ttl: integer_field(&answer, "ttl"),
            upload_id,
        })
    }

    /// `POST /v2/groups/{group_openid}/upload_prepare` 或 `POST /v2/users/{user_openid}/upload_prepare`。
    /// 每片预签名 PUT 后调用 `POST /v2/groups/{group_openid}/upload_part_finish`
    /// 或 `POST /v2/users/{user_openid}/upload_part_finish`。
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
        let invalid = || QqApiError::Incomplete("分片清单不完整或大小无效".into());
        let block_size = integer_field(&answer, "block_size")
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0)
            .ok_or_else(invalid)?;
        let parts = answer["parts"]
            .as_array()
            .filter(|parts| parts.len() == bytes.len().div_ceil(block_size))
            .ok_or_else(invalid)?;
        for (index, (part, chunk)) in parts.iter().zip(bytes.chunks(block_size)).enumerate() {
            if integer_field(part, "index") != Some(index as i64)
                || (part.get("block_size").is_some()
                    && integer_field(part, "block_size") != Some(chunk.len() as i64))
            {
                return Err(invalid());
            }
            let presigned = part["presigned_url"].as_str().ok_or_else(invalid)?;
            let (client, url) = public_client(presigned)
                .await
                .map_err(QqApiError::Incomplete)?;
            let response = client
                .put(url)
                .header("Content-Type", "application/octet-stream")
                .body(chunk.to_vec())
                .send()
                .await;
            let status = match response {
                Ok(response) => response.status().as_u16(),
                Err(error) => {
                    return Err(QqApiError::Unknown(crate::common::redact_transport_error(
                        &error.without_url().to_string(),
                    )));
                }
            };
            if !(200..300).contains(&status) {
                return Err(QqApiError::rejected(
                    status,
                    None,
                    "media part upload refused".to_string(),
                ));
            }
            let finish_url = scope.part_finish_url(self.config.api_base());
            let finish_body = json!({
                "upload_id": upload_id,
                "part_index": index,
                "block_size": chunk.len().to_string(),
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

    /// `PUT` with the bot's authorization header.
    async fn put_authorized(&self, url: &str, body: &Value) -> Result<PlatformAnswer, QqApiError> {
        let authorization = self.authorization().await?;
        let headers = vec![("Authorization".to_string(), authorization)];
        Ok(self.http.put_json_with_headers(url, &headers, body).await)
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
        match management_result(self.post_authorized(url, body).await?)? {
            ManagementResult::Accepted(_, data) => Ok(data),
            ManagementResult::Refused {
                status,
                code,
                receipt,
            } => Err(QqApiError::rejected(
                status,
                code,
                receipt.detail.unwrap_or_default(),
            )),
        }
    }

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

/// 所有富媒体的硬上限。超过直接上传阈值时使用分片。
pub const MEDIA_HARD_LIMIT: u64 = 200 * 1024 * 1024;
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
    fn refusal_hints_preserve_the_platform_code_and_body() {
        for (code, reason) in [
            (40012010, "权限"),
            (40034003, "超时"),
            (40034142, "配额"),
            (40034143, "管理员"),
        ] {
            let raw = json!({"err_code":code});
            let answer = || PlatformAnswer::Answered {
                status: 400,
                body: raw.clone(),
            };
            let rejected = management_receipt(answer()).unwrap();
            assert!(!rejected.accepted);
            assert_eq!(rejected.retcode, code);
            assert_eq!(rejected.raw, raw);
            assert!(
                rejected
                    .detail
                    .as_deref()
                    .is_some_and(|text| text.contains(reason))
            );
            let result = message_receipt(ChannelAction::Send, answer());
            if code == 40034003 {
                // 上传阶段的拒绝不能拿来判定已派发消息的效果。
                assert!(matches!(result, Err(QqApiError::UncertainResponse { .. })));
                continue;
            }
            let receipt = result.unwrap();
            assert!(!receipt.accepted);
            assert_eq!(receipt.retcode, code);
            assert!(
                receipt
                    .detail
                    .as_deref()
                    .is_some_and(|detail| detail.contains(reason))
            );
            assert_eq!(receipt.raw, raw);
        }
    }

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

    #[test]
    fn retract_and_management_http_4xx_are_deterministic_refusals_preserving_qq_error_fields() {
        // 1. Retract HTTP 400 with QQ 40061001 ("请求参数无效") must be a deterministic refusal,
        //    never Unknown, and keep code/err_code/message/trace_id in detail and raw.
        let retract_400 = json!({
            "code": 40061001,
            "err_code": 40061001,
            "message": "请求参数无效",
            "trace_id": "trace-retract-400"
        });
        let receipt = message_receipt(
            ChannelAction::Retract,
            PlatformAnswer::Rejected {
                status: 400,
                code: Some(40061001),
                message: "请求参数无效".into(),
                body: retract_400.clone(),
            },
        )
        .expect("Retract HTTP 400 40061001 must settle as deterministic refusal");
        assert!(!receipt.accepted);
        assert_eq!(receipt.status, "400");
        assert_eq!(receipt.retcode, 40061001);
        assert_eq!(receipt.raw, retract_400);
        let detail = receipt.detail.as_deref().unwrap_or_default();
        assert!(
            detail.contains("400")
                && detail.contains("40061001")
                && detail.contains("请求参数无效")
                && detail.contains("trace-retract-400"),
            "detail must preserve QQ error fields: {detail}"
        );

        // 2. Retract HTTP 404 without numeric code is still a deterministic client refusal;
        //    HTTP 408 and 503 stay Unknown and NEVER copy free-form message/raw_text/trace_id
        //    into printable error text (preventing private echo leaks), while keeping safe
        //    numeric codes in printable detail and cleaned structured body in sealed response.
        let retract_404 = message_receipt(
            ChannelAction::Retract,
            PlatformAnswer::Rejected {
                status: 404,
                code: None,
                message: "message not found".into(),
                body: json!({"message": "message not found"}),
            },
        )
        .expect("Retract HTTP 404 must be deterministic refusal");
        assert!(!retract_404.accepted);
        assert_eq!(retract_404.retcode, 404);
        for (status, body, expected_code) in [
            (
                408u16,
                json!({"message": "private-echo-408 request timeout", "trace_id": "t-408"}),
                None,
            ),
            (
                503u16,
                json!({
                    "err_code": 50001,
                    "message": "private-echo-503 upstream busy",
                    "raw_text": "api_key=sk-live12345678 passwd=hunter2",
                    "trace_id": "t-503"
                }),
                Some("err_code=50001"),
            ),
        ] {
            let err = message_receipt(
                ChannelAction::Retract,
                PlatformAnswer::Rejected {
                    status,
                    code: None,
                    message: String::new(),
                    body,
                },
            )
            .expect_err("408/503 retract must stay Unknown");
            let printable = format!("{err} {err:?}");
            assert!(
                !printable.contains("private-echo-")
                    && !printable.contains("sk-live12345678")
                    && !printable.contains("hunter2")
                    && !printable.contains("t-408")
                    && !printable.contains("t-503"),
                "printable uncertain error must never leak echoed body/credentials/trace: {printable}"
            );
            let QqApiError::UncertainResponse { detail, response } = err else {
                panic!("expected UncertainResponse for HTTP {status}");
            };
            assert_eq!(response.http_status, status);
            assert!(detail.contains(&status.to_string()), "{detail}");
            if let Some(code_tag) = expected_code {
                assert!(detail.contains(code_tag), "{detail}");
            }
            assert!(
                !response.raw.to_string().contains("sk-live12345678")
                    && !response.raw.to_string().contains("hunter2"),
                "sealed response must redact api_key and passwd: {}",
                response.raw
            );
        }

        // 3. Dual-code audit/uncertain guard in BOTH field orders and allowlist enforcement:
        //    any audit/uncertain code paired with a refusal code MUST stay Unknown in
        //    message_verdict (Send & Retract), management_receipt, and reevaluate_unknown_send_refusal.
        let observed_at = chrono::DateTime::parse_from_rfc3339("2026-12-29T06:45:00Z")
            .unwrap()
            .with_timezone(&chrono::Utc);
        for audit_dual in [
            json!({"err_code": 40012010, "code": 304023, "message": "awaiting audit"}),
            json!({"err_code": 304023, "code": 40012010, "message": "awaiting audit"}),
            json!({"err_code": 40061001, "code": 40034120, "message": "audit pending"}),
            json!({"err_code": 40034120, "code": 40061001, "message": "audit pending"}),
            json!({"err_code": 40012010, "code": 999999, "message": "unknown legacy code"}),
        ] {
            assert!(
                matches!(
                    message_verdict(ChannelAction::Send, 400, &audit_dual),
                    MessageVerdict::Unknown(_)
                ),
                "Send must stay Unknown for dual body {audit_dual}"
            );
            assert!(
                matches!(
                    message_verdict(ChannelAction::Retract, 400, &audit_dual),
                    MessageVerdict::Unknown(_)
                ),
                "Retract must stay Unknown for dual body {audit_dual}"
            );
            let sealed = UnknownChannelResponse {
                http_status: 400,
                provider_message_id: None,
                raw: audit_dual.clone(),
            };
            assert!(
                reevaluate_unknown_send_refusal(ChannelAction::Send, &sealed, observed_at)
                    .is_none(),
                "reevaluate must keep Unknown for dual body {audit_dual}"
            );
        }
        // Audit code on management endpoint must also stay Unknown in both field orders.
        for mgmt_audit in [
            json!({"err_code": 40012010, "code": 304023, "message": "audit"}),
            json!({"err_code": 304023, "code": 40012010, "message": "audit"}),
        ] {
            assert!(
                matches!(
                    management_receipt(PlatformAnswer::Rejected {
                        status: 400,
                        code: None,
                        message: String::new(),
                        body: mgmt_audit.clone(),
                    }),
                    Err(QqApiError::UncertainResponse { .. })
                ),
                "management audit dual-code must stay Unknown: {mgmt_audit}"
            );
        }
        // Allowlisted dual-code refusal (40012010 + 11253) settles deterministically.
        let allowed_dual = json!({"err_code": 40012010, "code": 11253, "message": "无权限"});
        assert_eq!(
            message_verdict(ChannelAction::Send, 400, &allowed_dual),
            MessageVerdict::Refused(40012010)
        );
        assert!(
            reevaluate_unknown_send_refusal(
                ChannelAction::Send,
                &UnknownChannelResponse {
                    http_status: 400,
                    provider_message_id: None,
                    raw: allowed_dual,
                },
                observed_at,
            )
            .is_some()
        );

        // 4. Management HTTP 400 carrying both legacy code=11253 and v2 err_code=40012010
        //    must be a deterministic refusal keeping both codes, message, and trace_id.
        let admin_400 = json!({
            "code": 11253,
            "err_code": 40012010,
            "message": "应用无接口访问权限",
            "trace_id": "trace-admin-400"
        });
        let admin_receipt = management_receipt(PlatformAnswer::Rejected {
            status: 400,
            code: Some(40012010),
            message: "应用无接口访问权限".into(),
            body: admin_400.clone(),
        })
        .expect("dual-code HTTP 400 on management endpoint must be deterministic refusal");
        assert!(!admin_receipt.accepted);
        assert_eq!(admin_receipt.status, "400");
        assert_eq!(admin_receipt.retcode, 40012010);
        assert_eq!(admin_receipt.raw, admin_400);
        let admin_detail = admin_receipt.detail.as_deref().unwrap_or_default();
        assert!(
            admin_detail.contains("40012010")
                && admin_detail.contains("11253")
                && admin_detail.contains("应用无接口访问权限")
                && admin_detail.contains("trace-admin-400"),
            "management refusal detail must preserve all QQ fields: {admin_detail}"
        );

        // 5. Plain-text HTTP 400 on management endpoint is a deterministic refusal;
        //    HTTP 503 stays UncertainResponse and keeps printable error free of echoed message/trace.
        let text_400 = management_receipt(PlatformAnswer::Rejected {
            status: 400,
            code: None,
            message: String::new(),
            body: json!({"raw_text": "bad query limit"}),
        })
        .expect("plain-text HTTP 400 must be deterministic refusal");
        assert!(!text_400.accepted);
        assert!(
            text_400
                .detail
                .as_deref()
                .is_some_and(|d| d.contains("bad query limit")),
            "{:?}",
            text_400.detail
        );
        let err_503 = management_receipt(PlatformAnswer::Rejected {
            status: 503,
            code: None,
            message: "private-mgmt-echo".into(),
            body: json!({
                "err_code": 50002,
                "message": "private-mgmt-echo",
                "trace_id": "t-503-priv"
            }),
        })
        .expect_err("503 management must stay Unknown");
        let printed_503 = format!("{err_503} {err_503:?}");
        assert!(
            printed_503.contains("503") && printed_503.contains("err_code=50002"),
            "503 error must retain status and numeric code: {printed_503}"
        );
        assert!(
            !printed_503.contains("private-mgmt-echo") && !printed_503.contains("t-503-priv"),
            "503 printable error must not echo raw message or trace_id: {printed_503}"
        );
        if let QqApiError::UncertainResponse { response, .. } = err_503 {
            assert_eq!(response.raw["message"], "private-mgmt-echo");
        } else {
            panic!("expected UncertainResponse for 503");
        }
    }
}
