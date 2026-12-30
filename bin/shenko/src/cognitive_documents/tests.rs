use super::*;
use axum::{
    Router,
    body::{Body, to_bytes},
    http::{Request, StatusCode},
};
use serde_json::Value;
use shenko_memory::{
    GitKnowledgeStore, MemoryDocumentChangeRequest, MemoryDocumentFileChange,
    MemoryDocumentPublishOutcome,
};
use shenko_ui::{
    ApiState, ConfigService, OwnerState,
    owner::{claim_installation, prepare_owner_claim},
};
use tower::ServiceExt as _;

async fn get(app: &Router, suffix: &str, expected: StatusCode) -> Result<Value> {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/memory/documents{suffix}"))
                .body(Body::empty())?,
        )
        .await?;
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1_000_000).await?;
    assert_eq!(
        status,
        expected,
        "{suffix}: {}",
        String::from_utf8_lossy(&bytes)
    );
    Ok(serde_json::from_slice(&bytes)?)
}

#[tokio::test]
async fn cognitive_documents_through_owner_router() -> Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    let root = std::env::temp_dir().join(format!("shenko-cognitive-{}", EntityId::new()));
    std::fs::DirBuilder::new().mode(0o700).create(&root)?;
    let result: Result<()> = async {
        let store = Arc::new(Store::open(root.join("shenko.db"), root.join("cas"))?);
        let installation_id = store.ledger.ledger_id();
        let home = shenko_seed::Bootstrap::new(shenko_seed::SeedConfig {
            data_dir: root.clone(),
            ..Default::default()
        })
        .prepare(installation_id)?;
        let agent = crate::runtime_bootstrap::bootstrap_genesis(
            &store,
            None,
            &home.manifest,
            &shenko_seed::ModelProfile::from_env(),
        )?;
        drop(home);
        let branch = store.current_subject_branch(agent)?.context("no branch")?;
        let knowledge = Arc::new(GitKnowledgeStore::open(root.join("memory"))?);
        let documents = Arc::new(MemoryDocumentStore::open(store.clone(), knowledge.clone())?);
        documents.ensure_default_entry(agent, branch)?;
        let publish = |op: &str, path: &str, text: Option<&str>| -> Result<EntityId> {
            let operation_id = EntityId::new();
            documents.submit(&MemoryDocumentChangeRequest {
                operation_id,
                agent_id: agent,
                branch_id: branch,
                op: op.into(),
                changes: vec![MemoryDocumentFileChange {
                    path: path.into(),
                    content: text.map(|s| s.as_bytes().to_vec()),
                    retired: text.is_none(),
                }],
                expected_head: None,
                summary: format!("test {op}"),
                sources: vec![format!("source:{op}")],
                provenance: Some("fixture:subject".into()),
            })?;
            let outcome = documents.publish(operation_id)?;
            ensure!(
                matches!(outcome, MemoryDocumentPublishOutcome::Committed(_)),
                "{outcome:?}"
            );
            Ok(operation_id)
        };
        let first = publish("create", "notes/topic.md", Some("# 第一版\n旧文\n"))?;
        publish(
            "revise",
            "notes/topic.md",
            Some(&format!("# 第二版\n{}深刻记忆 Alpha\n", "段".repeat(550))),
        )?;
        publish("create", "notes/old.md", Some("# 往事\n旧事\n"))?;
        publish("retire", "notes/old.md", None)?;
        let ui_store = store.read_view();
        let ui_documents = Arc::new(MemoryDocumentStore::open(ui_store.clone(), knowledge.clone())?);
        let provider = Arc::new(StoreGitCognitiveDocumentViewProvider {
            documents: ui_documents,
            store: ui_store,
        });
        let config = Arc::new(ConfigService::new(store.clone()));
        config.register_cognitive_documents(provider.clone());
        let delivery =
            prepare_owner_claim(&store, &root, installation_id)?.context("missing delivery")?;
        let secret: Value = serde_json::from_slice(&std::fs::read(delivery)?)?;
        let token = claim_installation(
            &store,
            &root,
            installation_id,
            secret["capability"]
                .as_str()
                .context("missing capability")?,
        )?
        .admin_bearer
        .context("missing bearer")?;
        let owner = OwnerState {
            store: store.clone(),
            installation_id,
            data_dir: root.clone(),
        };
        let app = shenko_ui::api::router(
            ApiState::new()
                .with_store(store.clone())
                .with_config(config)
                .with_owner(owner.clone()),
        );
        let no_provider = shenko_ui::api::router(ApiState::new().with_store(store.clone()));
        assert_eq!(
            get(&no_provider, "", StatusCode::OK).await?["available"],
            false
        );
        let direct = shenko_ui::api::router(
            ApiState::new()
                .with_store(store.clone())
                .with_cognitive_documents(provider.clone()),
        );
        assert_eq!(get(&direct, "", StatusCode::OK).await?["total"], 2);
        let tree = get(&app, "?limit=1", StatusCode::OK).await?;
        assert_eq!(tree["total"], 2);
        assert_eq!(tree["truncated"], true);
        assert_eq!(tree["entries"][0]["path"], "MEMORY.md");
        let all = get(&app, "?include_retired=true", StatusCode::OK).await?;
        assert_eq!(all["total"], 3);
        let archived = &all["entries"][1];
        assert_eq!(archived["retired"], true);
        let old_id = archived["document_id"].as_str().context("retired id")?;
        let old = get(&app, &format!("/read?document_id={old_id}"), StatusCode::OK).await?;
        assert_eq!(old["document"]["revision"], 1);
        assert_eq!(old["document"]["retired"], true);
        let archived_hits = get(
            &app,
            "/search?q=%E6%97%A7%E4%BA%8B&include_retired=true",
            StatusCode::OK,
        )
        .await?;
        assert_eq!(archived_hits["entries"][0]["document_id"], old_id);
        assert_eq!(archived_hits["entries"][0]["retired"], true);
        assert_eq!(
            get(&app, "/search?q=%E6%97%A7%E4%BA%8B", StatusCode::OK).await?["entries"],
            serde_json::json!([])
        );
        let current = get(&app, "/read?path=notes%2Ftopic.md", StatusCode::OK).await?;
        let doc = &current["document"];
        let id = doc["document_id"].as_str().context("topic id")?;
        assert!(doc["body"].as_str().unwrap().contains("# 第二版"));
        assert_eq!(doc["source_refs"][0], "source:revise");
        assert_eq!(doc["revision"], 2);
        get(&app, "/read?path=..%2Foutside.md", StatusCode::BAD_REQUEST).await?;
        get(
            &app,
            &format!("/read?document_id={id}&revision=3"),
            StatusCode::NOT_FOUND,
        )
        .await?;
        let previous = get(
            &app,
            &format!("/read?document_id={id}&revision=1"),
            StatusCode::OK,
        )
        .await?;
        assert!(
            previous["document"]["body"]
                .as_str()
                .unwrap()
                .contains("# 第一版")
        );
        assert_eq!(previous["document"]["operation_id"], first.to_string());
        assert_eq!(previous["document"]["source_refs"][0], "source:create");
        let list = get(
            &app,
            &format!("/revisions?document_id={id}"),
            StatusCode::OK,
        )
        .await?;
        assert_eq!(list["revisions"][0]["revision"], 1);
        assert_eq!(list["revisions"][1]["git_commit"], doc["git_commit"]);
        let delta = get(
            &app,
            &format!("/diff?document_id={id}&from=1&to=2"),
            StatusCode::OK,
        )
        .await?;
        let diff = delta["diff"].as_str().unwrap();
        assert!(diff.contains("-# 第一版") && diff.contains("+# 第二版"));
        for term in ["%E6%B7%B1%E5%88%BB", "alpha"] {
            let hits = get(&app, &format!("/search?q={term}"), StatusCode::OK).await?;
            let hit = &hits["entries"][0];
            assert_eq!(hit["document_id"], id);
            assert_eq!(hit["excerpt"]["match_visible"], true);
            assert!(
                hit["excerpt"]["preview"]
                    .as_str()
                    .unwrap()
                    .contains("深刻记忆")
            );
            assert_eq!(hit["excerpt"]["truncated_before"], true);
        }
        // Offset pagination reaches entries beyond a truncated page, and a held
        // subject writer connection never blocks read-only UI listing/search/read.
        let page1 = get(&app, "?limit=1", StatusCode::OK).await?;
        assert_eq!(page1["entries"].as_array().unwrap().len(), 1);
        assert_eq!(page1["entries"][0]["path"], "MEMORY.md");
        assert_eq!(page1["total"], 2);
        assert_eq!(page1["truncated"], true);
        let page2 = get(&app, "?limit=1&offset=1", StatusCode::OK).await?;
        assert_eq!(page2["entries"].as_array().unwrap().len(), 1);
        assert_eq!(page2["entries"][0]["path"], "notes/topic.md");
        assert_eq!(page2["truncated"], false);
        let capped_revs = get(
            &app,
            &format!("/revisions?document_id={id}&limit=1"),
            StatusCode::OK,
        )
        .await?;
        assert_eq!(capped_revs["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(capped_revs["revisions"][0]["revision"], 2);
        assert_eq!(capped_revs["total"], 2);
        assert_eq!(capped_revs["truncated"], true);
        let older_revs = get(
            &app,
            &format!("/revisions?document_id={id}&limit=1&offset=1"),
            StatusCode::OK,
        )
        .await?;
        assert_eq!(older_revs["revisions"].as_array().unwrap().len(), 1);
        assert_eq!(older_revs["revisions"][0]["revision"], 1);
        assert_eq!(older_revs["total"], 2);
        assert_eq!(older_revs["truncated"], false);
        {
            use std::time::Duration;
            assert!(store.capabilities.wal_mode);
            let writer = Arc::clone(&store);
            let (locked, ready) = tokio::sync::oneshot::channel();
            let (release, wait) = std::sync::mpsc::channel();
            let holder = tokio::task::spawn_blocking(move || {
                let mut locked = Some(locked);
                shenko_store::test_support::with_sqlite_statement_completion(
                    &writer,
                    move |_| {
                        if let Some(signal) = locked.take() {
                            let _ = signal.send(());
                            wait.recv_timeout(Duration::from_secs(10))
                                .expect("writer connection was never released");
                        }
                    },
                    || writer.current_commit_seq(),
                )
                .0
            });
            tokio::time::timeout(Duration::from_secs(5), ready).await??;
            let read_result = tokio::time::timeout(Duration::from_secs(5), async {
                let live_tree = get(&app, "?limit=1&offset=1", StatusCode::OK).await?;
                assert_eq!(live_tree["entries"][0]["path"], "notes/topic.md");
                let live_search = get(&app, "/search?q=alpha", StatusCode::OK).await?;
                assert_eq!(live_search["entries"][0]["document_id"], id);
                let live_read = get(&app, "/read?path=notes%2Ftopic.md", StatusCode::OK).await?;
                assert_eq!(live_read["document"]["document_id"], id);
                Ok::<(), anyhow::Error>(())
            })
            .await;
            let _ = release.send(());
            holder.await??;
            read_result
                .context("UI document browse/search stalled while subject writer lock was held")??;
        }
        let other = EntityId::new();
        assert!(
            provider
                .read_current(other, DocumentKey::Id(id.parse()?))?
                .is_none()
        );
        assert!(provider.revisions(other, id.parse()?, 0, 50)?.is_none());
        assert!(provider.diff(other, id.parse()?, 1, 2)?.is_none());
        let before = documents.tree_state()?;
        for paused in [false, true] {
            if paused {
                store.pause_subject_at_start(agent, EntityId::new())?;
            }
            assert_eq!(store.inspect_paused_subject()?.is_some(), paused);
            for suffix in ["", "/read?path=MEMORY.md", "/revisions", "/diff", "/search"] {
                for method in ["POST", "PUT", "PATCH", "DELETE"] {
                    let request = Request::builder()
                        .method(method)
                        .uri(format!("/api/memory/documents{suffix}"))
                        .header("x-shenko-admin", &token)
                        .body(Body::from("attempt"))?;
                    owner.require_owner(request.headers())?;
                    assert_eq!(
                        app.clone().oneshot(request).await?.status(),
                        StatusCode::METHOD_NOT_ALLOWED
                    );
                }
            }
        }
        assert_eq!(documents.tree_state()?, before);
        Ok(())
    }
    .await;
    std::fs::remove_dir_all(root)?;
    result
}

#[test]
fn cognitive_document_line_diff_preserves_context_and_final_newlines() {
    assert_eq!(
        line_diff("x\na\nb\nc\n", "x\nA\nb\nC\n"),
        " x\n-a\n+A\n b\n-c\n+C\n"
    );
    assert_eq!(
        line_diff("x", "x\n"),
        "-x\n\\ No newline at end of file\n+x\n"
    );
    assert_eq!(line_diff("", ""), "");
    assert_eq!(
        line_diff(&"a\n".repeat(1200), &"b\n".repeat(1200)),
        "-a\n".repeat(1200) + &"+b\n".repeat(1200)
    );
}
