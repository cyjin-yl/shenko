//! Behavioural seams for the composed policy namespaces: real durable policy
//! selection and live context registry adoption, including restart/failure.
use super::*;
use shenko_types::ids::EntityId;
use shenko_ui::config_service::{ConfigActor, ConfigApplyRequest, ConfigService};

fn request(namespace: &str, key: &str, desired: Value, base: u64) -> ConfigApplyRequest {
    ConfigApplyRequest {
        namespace: namespace.into(),
        logical_key: key.into(),
        origin_identity: format!("policy-test/{}", EntityId::new()),
        actor: ConfigActor::Subject {
            task_id: EntityId::new(),
            delegation_ref: None,
        },
        desired,
        expected_base_revision: Some(base),
        coordinating_task_id: None,
    }
}

fn fixture() -> Result<(std::path::PathBuf, Arc<Store>)> {
    let root = std::env::temp_dir().join(format!("shenko-policy-config-{}", EntityId::new()));
    std::fs::create_dir_all(&root)?;
    let store = Arc::new(Store::open(root.join("shenko.db"), root.join("cas"))?);
    Ok((root, store))
}

fn quota_policy() -> shenko_quota::QuotaPolicy {
    use shenko_quota::*;
    QuotaPolicy {
        policy_id: EntityId::new(),
        revision: 1,
        profiles: vec![ModelProfile {
            profile_id: "local".into(),
            model_ref: "test-model".into(),
            local: true,
            cost_per_request: Vec::new(),
            effort_levels: Vec::new(),
            max_output_tokens: None,
        }],
        assumptions: Vec::new(),
        min_progress_per_hour: 0.0,
        switching_hysteresis: 0.0,
        on_unknown: UnknownQuota::Block,
        allow_overage: false,
        spending_authority_ref: None,
        decision_ttl: chrono::Duration::minutes(5),
        observation_sources: Vec::new(),
        objective: PolicyObjective::Balanced,
        target_utilization_range: None,
        planning_horizon: None,
        emergency_reserve_by_window: Vec::new(),
        uncertainty_margin: None,
        admission_pacing: AdmissionPacing::default(),
    }
}

#[test]
fn quota_config_changes_the_admission_policy_and_reopens_without_replaying_history() -> Result<()> {
    let (root, store) = fixture()?;
    let service = ConfigService::new(Arc::clone(&store));
    service.register(Arc::new(QuotaNamespace(Arc::clone(&store))));
    let first = quota_policy();
    let first_request = request(QUOTA_NAMESPACE, QUOTA_KEY, json!(first), 0);
    let result = service.apply(first_request.clone())?;
    ensure!(result.change.state == "applied" && result.change.adopted.len() == 1);
    let replay = service.apply(first_request)?;
    ensure!(replay.replayed && replay.change.change_id == result.change.change_id);
    let mut second = first.clone();
    second.revision += 1;
    second.profiles[0].profile_id = "replacement-local".into();
    service.apply(request(QUOTA_NAMESPACE, QUOTA_KEY, json!(second), 1))?;
    let policy = store
        .latest_quota_policy()?
        .context("quota policy not selected")?;
    let decision = shenko_quota::decide(
        &policy,
        &[],
        &std::collections::HashMap::from([(
            "replacement-local".into(),
            shenko_quota::BackendState::Available,
        )]),
        None,
        chrono::Utc::now(),
    )?;
    ensure!(
        matches!(decision.choice, shenko_quota::Choice::Local { ref profile_id }
        if profile_id == "replacement-local")
    );
    // Idempotent storage of an older policy is not selection of that policy.
    let historical = service.apply(request(QUOTA_NAMESPACE, QUOTA_KEY, json!(first), 2))?;
    ensure!(historical.change.state == "failed" && historical.change.adopted.is_empty());
    let view = service.read(QUOTA_NAMESPACE, QUOTA_KEY)?;
    ensure!(view.desired_value == Some(json!(first)) && view.current_value == Some(json!(second)));
    ensure!(
        view.adoptions
            .iter()
            .all(|adoption| adoption.adopted_revision == 2)
    );
    drop(service);
    drop(store);
    let reopened = Arc::new(Store::open(root.join("shenko.db"), root.join("cas"))?);
    let service = ConfigService::new(Arc::clone(&reopened));
    service.register(Arc::new(QuotaNamespace(Arc::clone(&reopened))));
    ensure!(
        service.read(QUOTA_NAMESPACE, QUOTA_KEY)?.current_value == Some(json!(second)),
        "reopen must not replay the failed historical policy request"
    );
    // Rollback is an appended revision with the desired former inputs.
    let mut restored = first;
    restored.revision = 3;
    let rollback = service.apply(request(QUOTA_NAMESPACE, QUOTA_KEY, json!(restored), 3))?;
    ensure!(
        rollback.change.state == "applied" && reopened.latest_quota_policy()? == Some(restored)
    );
    drop(service);
    drop(reopened);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn context_preference_is_live_and_restart_retains_unknown_strategy_requests() -> Result<()> {
    let (root, store) = fixture()?;
    let registry = Arc::new(PolicyRegistry::new());
    registry.install(Arc::new(shenko_compact_budget::BudgetCompact::new(
        Default::default(),
    )))?;
    registry.install(Arc::new(shenko_compact_snap::SnapCompact::new(
        Default::default(),
    )))?;
    let service = ConfigService::new(Arc::clone(&store));
    service.register(Arc::new(ContextPreferenceNamespace::open(
        Arc::clone(&store),
        Arc::clone(&registry),
    )?));
    let desired = json!([
        shenko_compact_snap::POLICY_ID,
        "future.compactor",
        shenko_compact_budget::POLICY_ID
    ]);
    let result = service.apply(request(
        CONTEXT_NAMESPACE,
        PREFERENCE_KEY,
        desired.clone(),
        0,
    ))?;
    ensure!(result.change.state == "applied" && result.change.adopted.len() == 1);
    ensure!(json!(registry.preference()) == desired);
    let inspected = inspect_context_preference(&root, &[])?;
    ensure!(inspected["preference"] == desired);
    ensure!(inspected["preference_source"] == "last recorded adoption");
    ensure!(
        inspected["desired_revision"] == 1 && inspected["adoptions"][0]["adopted_revision"] == 1
    );
    ensure!(inspected["runtime_observed"] == false);
    let receipt = result
        .change
        .receipt
        .context("missing context adoption receipt")?;
    ensure!(receipt.detail.contains("future.compactor"));
    let observation: Value =
        serde_json::from_slice(&store.cas.read_object(&receipt.observation_refs[0].digest)?)?;
    ensure!(observation["selection"]["unknown"] == json!(["future.compactor"]));
    ensure!(
        observation["selection"]["adopted"]
            == json!([
                shenko_compact_snap::POLICY_ID,
                shenko_compact_budget::POLICY_ID
            ])
    );
    let rejected = service.apply(request(CONTEXT_NAMESPACE, PREFERENCE_KEY, json!([""]), 1))?;
    ensure!(rejected.change.state == "failed" && rejected.change.adopted.is_empty());
    let inspected = inspect_context_preference(&root, &[])?;
    ensure!(inspected["preference"] == desired && inspected["adopted_value"] == desired);
    ensure!(inspected["preference_source"] == "last recorded adoption");
    ensure!(inspected["adopted_revision"] == 1 && inspected["adopted_value_error"].is_null());
    ensure!(inspected["desired_value"] == json!([""]) && inspected["desired_revision"] == 2);
    ensure!(
        inspected["desired_change_state"] == "failed"
            && inspected["desired_value_error"].is_string()
    );
    ensure!(
        inspected["runtime_observed"] == false,
        "offline durable adoption is not a live registry observation"
    );
    ensure!(
        service
            .read(CONTEXT_NAMESPACE, PREFERENCE_KEY)?
            .current_value
            == Some(desired.clone())
    );
    ensure!(
        json!(registry.preference()) == desired,
        "invalid preference mutated live selection"
    );
    drop(service);
    drop(registry);
    drop(store);
    let reopened = Arc::new(Store::open(root.join("shenko.db"), root.join("cas"))?);
    let registry = Arc::new(PolicyRegistry::new());
    let service = ConfigService::new(Arc::clone(&reopened));
    service.register(Arc::new(ContextPreferenceNamespace::open(
        Arc::clone(&reopened),
        Arc::clone(&registry),
    )?));
    let restored = service.read(CONTEXT_NAMESPACE, PREFERENCE_KEY)?;
    ensure!(restored.desired_value == Some(json!([""])));
    ensure!(restored.current_value == Some(desired.clone()));
    ensure!(restored.current_value_error.is_none());
    ensure!(restored.adoptions.len() == 1 && restored.adoptions[0].adopted_revision == 1);
    ensure!(
        json!(registry.preference()) == desired,
        "restart must retain the actual adoption after a newer desired value failed"
    );
    ensure!(
        reopened
            .config_change(rejected.change.change_id)?
            .is_some_and(|change| change.state == "failed" && change.adopted.is_empty())
    );
    drop(service);
    drop(registry);
    drop(reopened);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn subject_runtime_namespace_hot_reloads_max_output_tokens_and_persists_across_reopen() -> Result<()> {
    let (root, store) = fixture()?;
    let service = ConfigService::new(Arc::clone(&store));
    service.register(Arc::new(SubjectRuntimeNamespace::open(Arc::clone(&store))));

    // Default max_output_tokens is null (unlimited / backend-governed per #57).
    let initial = service.read(SUBJECT_NAMESPACE, MAX_OUTPUT_TOKENS_KEY)?;
    ensure!(initial.current_value == Some(Value::Null));

    // Apply an explicit cap, then reject out-of-range values without mutating live adoption.
    let capped = service.apply(request(SUBJECT_NAMESPACE, MAX_OUTPUT_TOKENS_KEY, json!(16384), 0))?;
    ensure!(
        capped.change.state == "applied"
            && service.read(SUBJECT_NAMESPACE, MAX_OUTPUT_TOKENS_KEY)?.current_value
                == Some(json!(16384))
    );
    let rejected = service.apply(request(SUBJECT_NAMESPACE, MAX_OUTPUT_TOKENS_KEY, json!(64), 1))?;
    ensure!(
        rejected.change.state == "failed"
            && service.read(SUBJECT_NAMESPACE, MAX_OUTPUT_TOKENS_KEY)?.current_value
                == Some(json!(16384))
    );
    let attention = service.apply(request(
        SUBJECT_NAMESPACE,
        ATTENTION_BUDGET_KEY,
        json!({"max_events_per_step": 12, "idle_wait_ms": 250}),
        0,
    ))?;
    ensure!(attention.change.state == "applied");

    // Reopen after a failed desired revision (64) must retain the last adopted value (16384),
    // never poisoning live readback with the rejected intent.
    drop(service);
    drop(store);

    let reopened = Arc::new(Store::open(root.join("shenko.db"), root.join("cas"))?);
    let service = ConfigService::new(Arc::clone(&reopened));
    service.register(Arc::new(SubjectRuntimeNamespace::open(Arc::clone(&reopened))));
    ensure!(
        service.read(SUBJECT_NAMESPACE, MAX_OUTPUT_TOKENS_KEY)?.current_value == Some(json!(16384))
    );
    ensure!(
        service.read(SUBJECT_NAMESPACE, ATTENTION_BUDGET_KEY)?.current_value
            == Some(json!({"max_events_per_step": 12, "idle_wait_ms": 250}))
    );
    let reset = service.apply(request(SUBJECT_NAMESPACE, MAX_OUTPUT_TOKENS_KEY, Value::Null, 2))?;
    ensure!(
        reset.change.state == "applied"
            && service.read(SUBJECT_NAMESPACE, MAX_OUTPUT_TOKENS_KEY)?.current_value
                == Some(Value::Null)
    );
    drop(service);
    drop(reopened);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

#[test]
fn runtime_namespaces_publish_schemas_enforce_read_only_and_apply_workspace_profile() -> Result<()> {
    let (root, store) = fixture()?;
    let workspace_dir = root.join("ws");
    std::fs::create_dir_all(&workspace_dir)?;
    let service = ConfigService::new(Arc::clone(&store));
    register_runtime_namespaces(&service, &store, &root);

    let discovered = service.discover();
    for expected in [
        shenko_ui::config_namespaces::UI_NAMESPACE,
        QUOTA_NAMESPACE,
        SUBJECT_NAMESPACE,
        WORKSPACE_NAMESPACE,
        UPDATE_NAMESPACE,
        CHANNELS_NAMESPACE,
    ] {
        let ns = discovered
            .iter()
            .find(|n| n.namespace == expected)
            .with_context(|| format!("missing namespace {expected}"))?;
        ensure!(!ns.category.is_empty() && !ns.title.is_empty() && !ns.keys.is_empty());
    }

    // Observational namespaces refuse mutation cleanly without creating a fake change.
    let denied = service.apply(request(UPDATE_NAMESPACE, UPDATE_STATE_KEY, json!({"hack": true}), 0));
    ensure!(denied.is_err());

    // Workspace profile persists to Node unit record with honest restart_service semantics.
    let ws_apply = service.apply(request(
        WORKSPACE_NAMESPACE,
        WORKSPACE_PROFILE_KEY,
        json!({"enabled": true, "editor": "hashline", "root": workspace_dir.display().to_string()}),
        0,
    ))?;
    ensure!(ws_apply.change.state == "applied");
    ensure!(ws_apply.change.adopted.is_empty(), "restart_service must not claim live adoption");
    let readback = service.read(WORKSPACE_NAMESPACE, WORKSPACE_PROFILE_KEY)?;
    let current = readback.current_value.context("workspace profile readback")?;
    ensure!(current["enabled"] == true && current["editor"] == "hashline");

    // Pluggable MemoryViewProvider registered for the reference Store+Git memory plugin.
    let provider = service.memory_view().context("reference memory view provider registered")?;
    ensure!(provider.descriptor().id == "shenko.memory.store-git");
    let agent = EntityId::new();
    let mut entry = shenko_store::memory::MemoryEntry::new(agent, "偏好夜间深色模式");
    entry.git_commit = Some("abcdef1234567890".into());
    entry.git_path = Some("entries/pref.md".into());
    store.insert_memory_entry(&entry)?;
    let view = provider.query(agent, &shenko_ui::config_service::MemoryViewQuery {
        text: Some("深色".into()),
        limit: 10,
        ..Default::default()
    })?;
    ensure!(view.items.len() == 1);
    let link = view.items[0].backing_link.as_ref().context("file_mount backing_link")?;
    ensure!(
        link.kind == "file_mount"
            && link.mount_id.as_deref() == Some("mount:/memory")
            && link.relative_path.as_deref() == Some("entries/pref.md")
    );
    ensure!(view.items[0].facets.iter().any(|f| f.label == "Git Commit" && f.value == "abcdef123456"));

    drop(service);
    drop(store);
    std::fs::remove_dir_all(root)?;
    Ok(())
}

/// Record one context preference in its own database.
fn record_context_preference(store: &Arc<Store>, desired: Value, base: u64) -> Result<()> {
    let registry = Arc::new(PolicyRegistry::new());
    registry.install(Arc::new(shenko_compact_budget::BudgetCompact::new(
        Default::default(),
    )))?;
    registry.install(Arc::new(shenko_compact_snap::SnapCompact::new(
        Default::default(),
    )))?;
    let service = ConfigService::new(Arc::clone(store));
    service.register(Arc::new(ContextPreferenceNamespace::open(
        Arc::clone(store),
        Arc::clone(&registry),
    )?));
    let applied = service.apply(request(CONTEXT_NAMESPACE, PREFERENCE_KEY, desired, base))?;
    ensure!(applied.change.state == "applied" && applied.change.adopted.len() == 1);
    Ok(())
}

#[test]
fn offline_context_inspection_reads_the_selected_live_slot() -> Result<()> {
    // A retired root database and the selected slot both exist, and the
    // launcher pointer names the slot. Offline inspection must report the
    // slot's own recorded adoption: reading the retired root would report a
    // generation that no longer holds authority.
    let root = std::env::temp_dir().join(format!("shenko-policy-config-slot-{}", EntityId::new()));
    std::fs::create_dir_all(&root)?;
    let root_db = root.join(shenko_update::SLOT_DB_FILENAME);
    let slot = root.join("versions").join("selected");
    let slot_db = slot.join(shenko_update::SLOT_DB_FILENAME);
    let live_desired = json!([
        shenko_compact_budget::POLICY_ID,
        shenko_compact_snap::POLICY_ID
    ]);
    // The selected generation is built the way the updater builds a slot: the
    // source database is copied with the SQLite backup API. Only the root
    // position ever takes a writer in this fixture.
    {
        let source = Arc::new(Store::open(root_db.clone(), root.join("cas"))?);
        record_context_preference(&source, live_desired.clone(), 0)?;
    }
    std::fs::create_dir_all(&slot)?;
    shenko_update::slots::backup_database(&root_db, &slot_db)
        .context("the selected slot is a backup copy of the source database")?;
    // The retired root then records a different preference, so a reader that
    // still opens the root database reports the retired generation.
    let retired_desired = json!([shenko_compact_snap::POLICY_ID]);
    {
        let retired = Arc::new(Store::open(root_db.clone(), root.join("cas"))?);
        record_context_preference(&retired, retired_desired.clone(), 1)?;
    }
    shenko_update::slots::publish_current_slot(&root, &slot)
        .context("the launcher pointer names the selected slot")?;
    let inspected =
        inspect_context_preference(&root, &[]).context("offline inspection of the installation")?;
    ensure!(
        inspected["preference"] == live_desired,
        "offline inspection read the retired root database instead of the selected slot: {inspected}"
    );
    ensure!(inspected["desired_revision"] == 1);
    ensure!(inspected["runtime_observed"] == false);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}

#[cfg(feature = "compat-mcp")]
#[test]
fn plugin_cognition_namespace_discovers_toggles_and_customizes_units() -> Result<()> {
    let root = std::env::temp_dir().join(format!("shenko-plugin-cognition-ns-{}", EntityId::new()));
    std::fs::create_dir_all(&root)?;
    let store = Arc::new(Store::open(root.join("shenko.db"), root.join("cas"))?);
    let installed = crate::plugins::install_default_plugins(&root, &store)?;
    ensure!(installed == vec!["shenko-constitution".to_string()]);

    let service = ConfigService::new(Arc::clone(&store));
    register_bootstrap_cognition_namespace(&service, &store, &root);
    service.register(Arc::new(SubjectRuntimeNamespace::open(Arc::clone(&store))));

    let mode_before = service.read(SUBJECT_NAMESPACE, CONSTITUTION_MODE_KEY)?;
    ensure!(mode_before.current_value == Some(json!("auto")));
    let mode_layered = service.apply(request(
        SUBJECT_NAMESPACE,
        CONSTITUTION_MODE_KEY,
        json!("layered"),
        0,
    ))?;
    ensure!(mode_layered.change.state == "applied");
    ensure!(
        service.read(SUBJECT_NAMESPACE, CONSTITUTION_MODE_KEY)?.current_value
            == Some(json!("layered"))
    );

    let ns = service
        .discover()
        .into_iter()
        .find(|ns| ns.namespace == PLUGIN_COGNITION_NAMESPACE)
        .context("shenko.plugin-cognition namespace must be discoverable")?;
    ensure!(ns.logical_keys.iter().any(|k| k == "constitution.01-overview-and-hierarchy"));

    let before = service.read(PLUGIN_COGNITION_NAMESPACE, "constitution.01-overview-and-hierarchy")?;
    ensure!(before.current_value.as_ref().and_then(|v| v["enabled"].as_bool()) == Some(true));

    // Toggle chapter off during bootstrap customization.
    let disabled = service.apply(request(
        PLUGIN_COGNITION_NAMESPACE,
        "constitution.01-overview-and-hierarchy",
        json!({ "enabled": false }),
        0,
    ))?;
    ensure!(disabled.change.state == "applied");
    let after_disable = service.read(PLUGIN_COGNITION_NAMESPACE, "constitution.01-overview-and-hierarchy")?;
    ensure!(after_disable.current_value.as_ref().and_then(|v| v["enabled"].as_bool()) == Some(false));

    // Customize title, card, and body and re-enable; preserves immutable history and `provides`.
    let customized = service.apply(request(
        PLUGIN_COGNITION_NAMESPACE,
        "constitution.01-overview-and-hierarchy",
        json!({
            "enabled": true,
            "title": "自定义总纲章节",
            "capability_card": "用户自定义的宪法总纲卡片。",
            "body": "这是用户在引导阶段改写的宪法总纲正文。"
        }),
        1,
    ))?;
    ensure!(customized.change.state == "applied");
    let after_edit = service.read(PLUGIN_COGNITION_NAMESPACE, "constitution.01-overview-and-hierarchy")?;
    let current = after_edit.current_value.context("current value present")?;
    ensure!(current["enabled"] == json!(true));
    ensure!(current["title"] == json!("自定义总纲章节"));
    ensure!(current["revision"] == json!("custom-r2"));

    let node = Arc::new(parking_lot::Mutex::new(crate::node_sync::open_node(&root, &store)?));
    let catalog = shenko_awareness_core::CognitionCatalog::new(node);
    ensure!(catalog.versions("constitution.01-overview-and-hierarchy")?.len() >= 2, "original bundled version must be retained");
    let chapters = catalog.constitution_chapters()?;
    let edited = chapters.iter().find(|c| c.unit_id == "constitution.01-overview-and-hierarchy").context("customized chapter must keep cap.subject-constitution")?;
    ensure!(edited.pinned, "customized pinned chapter must keep cap.subject-constitution.pinned");
    ensure!(edited.title == "自定义总纲章节");

    drop(catalog);
    drop(service);
    drop(store);
    std::fs::remove_dir_all(&root)?;
    Ok(())
}
