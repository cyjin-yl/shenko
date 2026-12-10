use axum::{
    body::Body,
    extract::{Extension, Path},
    http::{Response, StatusCode, header},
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

pub async fn theme_bootstrap_handler() -> Response<Body> {
    response("text/javascript; charset=utf-8", THEME_BOOTSTRAP)
}

pub async fn app_js_handler() -> Response<Body> {
    response("text/javascript; charset=utf-8", APP_JS)
}

pub async fn browser_module_handler(Path(filename): Path<String>) -> Response<Body> {
    match BROWSER_MODULES.iter().find(|(name, _)| *name == filename) {
        Some((_, source)) => response("text/javascript; charset=utf-8", *source),
        None => {
            let mut missing = response("text/plain; charset=utf-8", "Module not found");
            *missing.status_mut() = StatusCode::NOT_FOUND;
            missing
        }
    }
}

pub async fn app_css_handler() -> Response<Body> {
    response("text/css; charset=utf-8", APP_CSS)
}

pub async fn proto_style_handler() -> Response<Body> {
    response("text/css; charset=utf-8", PROTO_STYLE)
}

pub async fn proto_tokens_handler() -> Response<Body> {
    response("text/css; charset=utf-8", PROTO_TOKENS)
}

pub async fn shadcn_theme_handler() -> Response<Body> {
    response("text/css; charset=utf-8", SHADCN_THEME)
}

pub async fn build_manifest_handler() -> Response<Body> {
    response("application/json; charset=utf-8", BUILD_MANIFEST)
}

pub async fn proto_license_handler() -> Response<Body> {
    response("text/plain; charset=utf-8", PROTO_LICENSE)
}

pub async fn shadcn_notices_handler() -> Response<Body> {
    response("text/plain; charset=utf-8", SHADCN_NOTICES)
}

pub async fn react_license_handler() -> Response<Body> {
    response("text/plain; charset=utf-8", REACT_LICENSE)
}

pub async fn react_dom_license_handler() -> Response<Body> {
    response("text/plain; charset=utf-8", REACT_DOM_LICENSE)
}

pub async fn health_handler() -> Json<serde_json::Value> {
    health_response(shenko_kernel::resident_bytes())
}

pub async fn capacity_handler(
    Extension(state): Extension<std::sync::Arc<crate::ws::WsState>>,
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
const THEME_BOOTSTRAP: &str = include_str!("static/theme-bootstrap.js");
const APP_JS: &str = include_str!("static/app.js");
const APP_CSS: &str = include_str!("static/app.css");
const PROTO_STYLE: &str = include_str!("static/proto-ui-style.css");
const PROTO_TOKENS: &str = include_str!("static/proto-ui-tokens.generated.css");
const SHADCN_THEME: &str = include_str!("static/shadcn-theme.css");
const BUILD_MANIFEST: &str = include_str!("static/build-manifest.json");
const PROTO_LICENSE: &str = include_str!("static/licenses/PROTO-UI-LICENSE");
const SHADCN_NOTICES: &str = include_str!("static/licenses/SHADCN-NOTICES.md");
const REACT_LICENSE: &str = include_str!("static/licenses/REACT-LICENSE");
const REACT_DOM_LICENSE: &str = include_str!("static/licenses/REACT-DOM-LICENSE");

include!(concat!(env!("OUT_DIR"), "/browser_modules.rs"));

#[cfg(test)]
mod resident_health_tests {
    use super::*;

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
        let state = std::sync::Arc::new(crate::ws::WsState::new());
        let Json(value) = capacity_handler(Extension(state)).await;
        assert_eq!(value["status"], json!("unavailable"));
        assert_eq!(value["domains"], json!([]));
        assert!(value["note"].as_str().is_some_and(|note| note.contains("never zero")));
    }
}
