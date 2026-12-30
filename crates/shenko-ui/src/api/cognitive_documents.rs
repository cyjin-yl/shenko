use super::{ApiState, blocking, local_subject_id};
use crate::config_service::{CognitiveDocumentViewProvider, DocumentKey};
use axum::{
    Json,
    extract::{Query, State},
    http::StatusCode,
};
use serde::Deserialize;
use serde_json::{Value, json};
use shenko_types::ids::EntityId;

type Reply = (StatusCode, Json<Value>);

fn bad_request() -> Reply {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"available":false,"error":"invalid_document_query"})),
    )
}

async fn project(
    state: ApiState,
    read: impl FnOnce(&dyn CognitiveDocumentViewProvider, EntityId) -> anyhow::Result<Option<Value>>
    + Send
    + 'static,
) -> Reply {
    let provider = state
        .cognitive_documents
        .or_else(|| state.config.as_ref()?.cognitive_documents());
    let (Some(provider), Some(store)) = (provider, state.reads) else {
        return (
            StatusCode::OK,
            Json(json!({"available":false,"error":"documents_unavailable"})),
        );
    };
    blocking(move || {
        match local_subject_id(&store).and_then(|agent| read(provider.as_ref(), agent)) {
            Ok(Some(mut response)) => {
                response["available"] = json!(true);
                (StatusCode::OK, Json(response))
            }
            Ok(None) => (
                StatusCode::NOT_FOUND,
                Json(json!({"available":false,"error":"document_not_found"})),
            ),
            Err(error) => {
                tracing::warn!(%error, "document projection failed");
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"available":false,"error":"document_read_failed"})),
                )
            }
        }
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct Listing {
    #[serde(default)]
    include_retired: bool,
    #[serde(default)]
    offset: usize,
    limit: Option<usize>,
    q: Option<String>,
}

impl Listing {
    fn limit(&self) -> usize {
        self.limit
            .unwrap_or(100)
            .clamp(1, crate::config_namespaces::MAX_PAGE_LIMIT)
    }
}

pub(super) async fn tree(State(state): State<ApiState>, Query(query): Query<Listing>) -> Reply {
    project(state, move |p, agent| {
        Ok(Some(json!(p.tree(
            agent,
            query.include_retired,
            query.offset,
            query.limit()
        )?)))
    })
    .await
}

pub(super) async fn search(State(state): State<ApiState>, Query(query): Query<Listing>) -> Reply {
    project(state, move |p, agent| {
        let text = query.q.as_deref().unwrap_or_default().trim();
        Ok(Some(json!(p.search(
            agent,
            text,
            query.include_retired,
            query.limit()
        )?)))
    })
    .await
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Read {
    path: Option<String>,
    document_id: Option<EntityId>,
    revision: Option<u64>,
}

pub(super) async fn read(State(state): State<ApiState>, Query(query): Query<Read>) -> Reply {
    let key = match (query.document_id, query.path) {
        (Some(id), None) => DocumentKey::Id(id),
        (None, Some(path)) if shenko_store::is_valid_document_path(&path) => {
            DocumentKey::Path(path)
        }
        _ => return bad_request(),
    };
    project(state, move |p, agent| {
        let document = if let Some(revision) = query.revision {
            let id = match key {
                DocumentKey::Id(id) => id,
                DocumentKey::Path(_) => {
                    let Some(current) = p.read_current(agent, key)? else {
                        return Ok(None);
                    };
                    current.entry.version.document_id
                }
            };
            p.read_revision(agent, id, revision)?
        } else {
            p.read_current(agent, key)?
        };
        Ok(document.map(|value| json!({"document":value})))
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct History {
    document_id: EntityId,
    offset: Option<usize>,
    limit: Option<usize>,
}

impl History {
    fn offset(&self) -> usize {
        self.offset.unwrap_or(0)
    }

    fn limit(&self) -> usize {
        self.limit
            .unwrap_or(crate::config_namespaces::MAX_PAGE_LIMIT)
            .clamp(1, crate::config_namespaces::MAX_PAGE_LIMIT)
    }
}

pub(super) async fn revisions(
    State(state): State<ApiState>,
    Query(query): Query<History>,
) -> Reply {
    project(state, move |p, agent| {
        Ok(p.revisions(agent, query.document_id, query.offset(), query.limit())?
            .map(|page| json!({"revisions": page.revisions, "total": page.total, "truncated": page.truncated})))
    })
    .await
}

#[derive(Deserialize)]
pub(super) struct Diff {
    document_id: EntityId,
    from: u64,
    to: u64,
}

pub(super) async fn diff(State(state): State<ApiState>, Query(query): Query<Diff>) -> Reply {
    project(state, move |p, agent| {
        Ok(p.diff(agent, query.document_id, query.from, query.to)?
            .map(|diff| json!({"diff":diff,"from":query.from,"to":query.to})))
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{Body, to_bytes},
        http::Request,
    };
    use tower::ServiceExt as _;

    #[tokio::test]
    async fn cognitive_documents_without_a_provider_are_unavailable_and_read_only()
    -> anyhow::Result<()> {
        let app = crate::api::router(ApiState::new());
        for suffix in [
            "",
            "/read?path=MEMORY.md",
            "/search?q=hello",
            "/revisions?document_id=00000000-0000-0000-0000-000000000001",
            "/diff?document_id=00000000-0000-0000-0000-000000000001&from=1&to=2",
        ] {
            for method in ["GET", "POST", "PUT", "PATCH", "DELETE"] {
                let response = app
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(method)
                            .uri(format!("/api/memory/documents{suffix}"))
                            .body(Body::empty())?,
                    )
                    .await?;
                if method == "GET" {
                    assert_eq!(response.status(), StatusCode::OK);
                    let answer: Value =
                        serde_json::from_slice(&to_bytes(response.into_body(), 1024).await?)?;
                    assert_eq!(answer["available"], false);
                } else {
                    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
                }
            }
        }
        Ok(())
    }
}
