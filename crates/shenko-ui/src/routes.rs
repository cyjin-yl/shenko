use axum::{
    body::Body,
    extract::{Extension, Path},
    http::{HeaderMap, HeaderValue, Response, StatusCode, header},
    response::Json,
};
use serde_json::json;

const SECURITY_HEADERS: &[(&str, &str)] = &[
    ("x-content-type-options", "nosniff"),
    ("referrer-policy", "no-referrer"),
    (
        "content-security-policy",
        "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; connect-src 'self' ws: wss:; img-src 'self' data: blob:; font-src 'self'; object-src 'none'; base-uri 'none'; frame-ancestors 'none'",
    ),
];

fn response(content_type: &'static str, body: impl Into<Body>) -> Response<Body> {
    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, "no-cache");
    for (name, value) in SECURITY_HEADERS {
        builder = builder.header(*name, *value);
    }
    builder.body(body.into()).expect("static response")
}

pub async fn index_handler(axum::Extension(state): axum::Extension<crate::ws::WsState>) -> Response<Body> {
    let scope = match (state.subject_id, state.timeline_head()) {
        (Some(subject), Some((branch, _))) => format!("{subject}/{branch}"),
        _ => String::new(),
    };
    response("text/html; charset=utf-8", INDEX_HTML.replace("__TIMELINE_SCOPE__", &scope))
}

/// One file of the browser build, embedded as built and once compressed.
struct Asset {
    name: &'static str,
    sha256: &'static str,
    body: &'static [u8],
    gzip: &'static [u8],
}

/// A page load used to transfer every asset again in full. Each encoding has
/// its own validator, so a revisit costs one empty `304` per file.
pub async fn asset_handler(Path(name): Path<String>, request: HeaderMap) -> Response<Body> {
    let Some(asset) = ASSETS.iter().find(|asset| asset.name == name) else {
        let mut missing = response("text/plain; charset=utf-8", "Asset not found");
        *missing.status_mut() = StatusCode::NOT_FOUND;
        return missing;
    };
    let content_type = match name.rsplit('.').next() {
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        _ => "text/plain; charset=utf-8",
    };
    let gzip = accepts_gzip(&request);
    let tag = format!("\"{}{}\"", asset.sha256, if gzip { "-gzip" } else { "" });
    let known = holds_validator(&request, &tag);
    let mut reply = response(content_type, match (known, gzip) {
        (true, _) => Body::empty(),
        (false, true) => Body::from(asset.gzip),
        (false, false) => Body::from(asset.body),
    });
    if known { *reply.status_mut() = StatusCode::NOT_MODIFIED; }
    let headers = reply.headers_mut();
    if let Ok(tag) = HeaderValue::try_from(tag) { headers.insert(header::ETAG, tag); }
    headers.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    if gzip && !known {
        headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    }
    if name.starts_with("chunks/") {
        // The build puts a content hash into every chunk name.
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("public, max-age=31536000, immutable"));
    }
    reply
}

/// Whether the reader already holds the representation with this quoted tag.
pub(crate) fn holds_validator(request: &HeaderMap, tag: &str) -> bool {
    request.get_all(header::IF_NONE_MATCH).iter().filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(',')).map(|value| value.trim().trim_start_matches("W/"))
        .any(|value| value == tag || value == "*")
}

fn accepts_gzip(request: &HeaderMap) -> bool {
    request.get_all(header::ACCEPT_ENCODING).iter().filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .any(|coding| {
            let mut parts = coding.split(';').map(str::trim);
            parts.next().is_some_and(|name| name.eq_ignore_ascii_case("gzip"))
                && !parts.any(|parameter| parameter.strip_prefix("q=")
                    .is_some_and(|quality| quality.parse::<f32>().is_ok_and(|quality| quality == 0.0)))
        })
}

pub async fn health_handler() -> Json<serde_json::Value> {
    health_response(shenko_kernel::resident_bytes())
}

pub async fn capacity_handler(
    Extension(state): Extension<crate::ws::WsState>,
) -> Json<serde_json::Value> {
    let available = state.capacity.is_some();
    let domains = state.capacity.as_ref()
        .map(|registry| registry.capacity_diagnostics())
        .unwrap_or_default();
    Json(json!({
        "schema_version": 1,
        "status": if available { "ok" } else { "unavailable" },
        "domains": domains,
        "note": "empty domains means no live registry was attached; unknown capacity remains null, never zero or infinity",
    }))
}

fn health_response(resident_bytes: Option<u64>) -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "product": "Shenko",
        "version": "0.1.0",
        "process_rss": {
            "bytes": resident_bytes,
            "source": resident_bytes.map(|_| "/proc/self/status:VmRSS"),
        },
    }))
}

/// The one served UI. Rust embeds only actual artifacts built from the pinned
/// Proto-UI source; no Node server or runtime package download is required.
const INDEX_HTML: &str = include_str!("index.html");

include!(concat!(env!("OUT_DIR"), "/assets.rs"));

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn assets_are_compressed_and_revalidated_per_encoding() {
        let get = |headers: &[(header::HeaderName, &str)]| {
            let headers = headers.iter()
                .map(|(name, value)| (name.clone(), HeaderValue::from_str(value).unwrap())).collect();
            asset_handler(Path("app.js".into()), headers)
        };
        let size = async |reply: Response<Body>| axum::body::to_bytes(reply.into_body(), usize::MAX).await.unwrap().len();
        let plain = get(&[(header::ACCEPT_ENCODING, "br, gzip;q=0")]).await;
        assert!(!plain.headers().contains_key(header::CONTENT_ENCODING));
        let packed = get(&[(header::ACCEPT_ENCODING, "gzip, br")]).await;
        assert_eq!(packed.headers()[header::CONTENT_ENCODING], "gzip");
        let tag = packed.headers()[header::ETAG].to_str().unwrap().to_owned();
        assert_ne!(plain.headers()[header::ETAG], tag.as_str());

        let again = get(&[(header::ACCEPT_ENCODING, "gzip"), (header::IF_NONE_MATCH, &tag)]).await;
        assert_eq!(again.status(), StatusCode::NOT_MODIFIED);
        assert!(again.headers().contains_key("content-security-policy"));
        assert_eq!(size(again).await, 0);
        let other = get(&[(header::IF_NONE_MATCH, &tag)]).await;
        assert_eq!(other.status(), StatusCode::OK, "a validator belongs to one encoding");
        assert!(size(packed).await * 3 < size(plain).await);

        let missing = asset_handler(Path("chunks/none.js".into()), HeaderMap::new()).await;
        assert_eq!(missing.status(), StatusCode::NOT_FOUND);
        assert_eq!(missing.headers()[header::CACHE_CONTROL], "no-cache");
    }

    #[test]
    fn reports_process_bytes_with_source_and_retains_unknown() {
        let measured = health_response(Some(65536)).0;
        assert_eq!(
            measured["process_rss"],
            json!({"bytes": 65536, "source": "/proc/self/status:VmRSS"})
        );
        let unknown = health_response(None).0;
        assert_eq!(
            unknown["process_rss"],
            json!({"bytes": null, "source": null})
        );
    }

    #[tokio::test]
    async fn capacity_without_a_live_broker_is_unavailable_not_zero() {
        let state = crate::ws::WsState::new();
        let Json(value) = capacity_handler(Extension(state)).await;
        assert_eq!(value["status"], json!("unavailable"));
        assert_eq!(value["domains"], json!([]));
        assert!(value["note"].as_str().is_some_and(|note| note.contains("never zero")));
    }
}
