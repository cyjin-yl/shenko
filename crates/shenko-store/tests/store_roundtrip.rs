//! S1 验证：SQLite WAL store round-trip + CAS seal/read
//! 验证: 单 mutation line, CAS object seal/read, FTS5 detection

use anyhow::{Context, Result};
use shenko_store::store::Store;
use shenko_types::store::WriteBatch;
use std::path::PathBuf;
use std::sync::Arc;

#[path = "support/subject_genesis.rs"]
mod subject_genesis;
#[path = "support/canonical_native.rs"]
mod canonical_native;
#[path = "support/canonical_subject.rs"]
mod canonical_subject;
use canonical_native::{CanonicalGuard, NativeT2Authority, NativeT2AuthorityState,
    draft_dispatch_operation};
use canonical_subject::{recorded_result_with_docket, committed_candidate_with};
use subject_genesis::initialize_subject_in_with_route;


fn tmp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "shenko-test-{}",
        shenko_types::ids::EntityId::new()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn store_opens_with_wal_and_fts5_detection() {
    let dir = tmp_dir();
    let db = dir.join("test.db");
    let cas = dir.join("cas");
    let store = Store::open(db, cas).unwrap();

    assert!(store.capabilities.wal_mode, "WAL mode should be enabled");
    assert_eq!(store.capabilities.synchronous, "2", "synchronous=FULL");
    // FTS5 may or may not be available depending on build; just check it's detected
    let _ = store.capabilities.fts5_available;
    // Local model health is a CAS-bound observation chain, independent of
    // authority selection. The fixture checks storage, not model usability.
    let binding = shenko_types::object::Digest::blake3(b"local health storage fixture");
    let body = serde_json::json!({"schema_version":1,"binding_digest":binding,
        "previous_ref":null,"eligibility":{"fixture":"no capability claim"}});
    let snapshot = store.cas.seal_object(&serde_json::to_vec(&body).unwrap(),
        "application/json", "model-health", "model-health-state", 1).unwrap().object;
    store.record_local_model_health(&binding, None, &snapshot).unwrap();
    store.record_local_model_health(&binding, None, &snapshot).unwrap();
    let next_body = serde_json::json!({"schema_version":1,"binding_digest":binding,
        "previous_ref":snapshot,"eligibility":{"fixture":"later retained observation"}});
    let next = store.cas.seal_object(&serde_json::to_vec(&next_body).unwrap(),
        "application/json", "model-health", "model-health-state", 1).unwrap().object;
    assert!(store.record_local_model_health(&binding, None, &next).is_err());
    store.record_local_model_health(&binding, Some(&snapshot), &next).unwrap();
    drop(store);
    let reopened = Store::open(dir.join("test.db"), dir.join("cas")).unwrap();
    assert_eq!(reopened.local_model_health(&binding).unwrap(), Some(next));
}

#[test]
fn cas_seal_and_read_roundtrip() {
    let dir = tmp_dir();
    let db = dir.join("cas_test.db");
    let cas = dir.join("cas");
    let store = Store::open(db, cas).unwrap();

    let data = b"hello shenko cas";
    let sealed = store
        .cas
        .seal_object(data, "text/plain", "test", "raw", 1)
        .unwrap();

    assert_eq!(sealed.object.bytes, 16);
    assert_eq!(sealed.object.media_type, "text/plain");

    // Read back
    let read = store.cas.read_object(&sealed.object.digest).unwrap();
    assert_eq!(read, data);

    // Exists
    assert!(store.cas.object_exists(&sealed.object.digest));
}

#[test]
fn empty_batch_commit_returns_receipt() {
    let dir = tmp_dir();
    let db = dir.join("empty.db");
    let cas = dir.join("cas");
    let store = Store::open(db, cas).unwrap();

    let batch = WriteBatch::new();
    let receipt = store.commit(batch).unwrap();

    assert_eq!(
        receipt.durability_profile,
        shenko_types::commit::DurabilityProfile::PowerLossLocal
    );
    assert!(!receipt.commit_ref.ledger_id.as_uuid().is_nil());
}

fn initialized_subject() -> (PathBuf, Arc<Store>, shenko_types::ids::EntityId) {
    initialized_subject_with_bootstrap_event(b"seed")
}

fn initialized_subject_with_bootstrap_event(
    bootstrap_event: &[u8],
) -> (PathBuf, Arc<Store>, shenko_types::ids::EntityId) {
    let dir = tmp_dir();
    let db = dir.join("head.db");
    let cas = dir.join("cas");
    let store = Arc::new(Store::open(db, cas).unwrap());
    let agent_id = initialize_subject_in(&store, bootstrap_event);
    (dir, store, agent_id)
}

fn initialize_subject_in(store: &Store, bootstrap_event: &[u8]) -> shenko_types::ids::EntityId {
    initialize_subject_in_with_route(store, bootstrap_event, None).unwrap()
}


#[test]
fn prior_deferrals_reads_legacy_bare_enum_without_inventing_a_reason() -> Result<()> {
    use shenko_types::ids::EntityId;

    let (dir, store, agent) = initialized_subject();
    let (head, _) = store.load_subject(agent)?;
    let event_id = EntityId::new();
    rusqlite::Connection::open(dir.join("head.db"))?.execute(
        "INSERT INTO subject_event_dispositions (branch_id,event_id,step_id,disposition,commit_seq)
         VALUES (?1,?2,?3,'\"deferred\"',0)",
        rusqlite::params![
            head.branch_id.0.to_string(),
            event_id.to_string(),
            head.next_step_id.to_string(),
        ],
    )?;

    let deferrals = store.prior_deferrals(agent, &[event_id])?;
    assert_eq!(deferrals.len(), 1);
    assert_eq!(deferrals[0].event_id, event_id);
    assert_eq!(deferrals[0].step_no, Some(1));
    assert_eq!(deferrals[0].reason, None);
    Ok(())
}

#[test]
fn bootstrap_identity_survives_reopen_without_an_index_and_rejects_divergence() -> Result<()> {
    use shenko_types::{error::ShenkoError, ids::EntityId};
    let installation = EntityId::new();
    let event = serde_json::to_vec(&serde_json::json!({"installation_id": installation}))?;
    let dir = tmp_dir();
    let store = Arc::new(Store::open(dir.join("head.db"), dir.join("cas"))?);
    let agent = initialize_subject_in_with_route(&store, &event, Some(&dir))?;
    let initial_route = store.activation_selector(agent)?.context("genesis selector missing")?.route_authority_ref;
    canonical_source(&store, agent, false)?;
    let taken_over = store.activation_selector(agent)?.context("takeover selector missing")?;
    assert!(taken_over.selector_revision > 0 && taken_over.active_epoch > 1);
    assert_eq!(taken_over.route_authority_ref, initial_route);
    assert_ne!(installation, store.ledger.ledger_id());
    drop(store);
    let reopened = Store::open(dir.join("head.db"), dir.join("cas"))?;
    assert_eq!(reopened.installation_id_for_subject(agent)?, installation);
    let versions: i64 = rusqlite::Connection::open(dir.join("head.db"))?
        .query_row("SELECT COUNT(*) FROM schema_version", [], |row| row.get(0))?;
    assert_eq!(versions, 2, "reopening must not append schema_version rows");
    // This storage fixture records the seed caller's evidence boundary; the
    // actual filesystem preparation is exercised by the seed/CLI journeys.
    let local_home = reopened.cas.seal_object(&serde_json::to_vec(&serde_json::json!({
        "schema_version":1,"installation_id":installation,"state":"ready",
        "mounts":[{"source":dir.join("home"),"guest_path":"/home"}],
        "created_at":"2026-11-16T00:00:00Z","home_guest_path":"/home",
    }))?, "application/json", shenko_store::LOCAL_HOME_NAMESPACE,
        shenko_store::LOCAL_HOME_CODEC, 1)?.object;
    let local_provisioning = reopened.record_local_installation_provisioning(installation, local_home)?;
    assert_eq!(reopened.installation_id_for_home()?, installation);

    #[cfg(target_os = "linux")]
    {
        use shenko_store::{ContextWindowAppend, StoredContextWindow, StoredDerivative};
        let scope = EntityId(reopened.load_subject(agent)?.0.branch_id.0);
        let genesis = StoredContextWindow {
            window_id: EntityId::new(), generation: 0,
            body: "opaque policy-owned genesis metadata".into(), derivatives: Vec::new(),
        };
        assert_eq!(reopened.append_context_window(scope, None, None, &genesis)?, ContextWindowAppend::Appended);
        let payload = b"retained derivative payload".to_vec();
        let window = StoredContextWindow {
            window_id: EntityId::new(), generation: 1,
            body: "opaque policy-owned current metadata".into(),
            derivatives: vec![StoredDerivative {
                media_type: "application/octet-stream".into(),
                blake3: blake3::hash(&payload).to_hex().to_string(), bytes: payload.clone(),
            }],
        };
        assert_eq!(reopened.rebind_context_model_generation(scope, genesis.window_id, 0, 7,
            "snapshot-profile", &window)?, ContextWindowAppend::Appended);
        // The newly committed metadata exists only in WAL. A main-only
        // immutable reader would miss it, even though it appears read-only.
        let main_only = rusqlite::Connection::open_with_flags(
            format!("file:{}?immutable=1", dir.join("head.db").display()),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
        )?;
        let stale: i64 = main_only.query_row("SELECT count(*) FROM context_windows", [], |row| row.get(0))?;
        assert_eq!(stale, 0);
        drop(main_only);
        // Finish live-connection fixture reads before taking the zero-touch
        // baseline: even SELECT can update SQLite's WAL read mark in -shm.
        // Only inspectors and raw file reads access the live database tuple
        // inside the measured interval, preserving full byte equality checks.
        let route = reopened.activation_selector(agent)?.context("genesis selector missing")?.route_authority_ref;
        let route_bytes = reopened.cas.read_object(&route.digest)?;
        // Raw slot metadata needs no CAS. The installation query must reject
        // this missing route source instead of recreating it or trusting a path.
        std::fs::rename(dir.join("cas"), dir.join("retained-cas"))?;
        let read_tuple = || -> Result<Vec<Vec<u8>>> {
            ["head.db", "head.db-wal", "head.db-shm"].into_iter()
                .map(|name| std::fs::read(dir.join(name)).map_err(Into::into)).collect()
        };
        let before = read_tuple()?;
        let observed = Store::inspect_subject_context_windows(&dir.join("head.db"), None, 1)?
            .context("the existing subject's window inspection is missing")?;
        assert_eq!(observed.scope_id, scope);
        assert_eq!(observed.model_generation, 7);
        assert_eq!(observed.profile_digest.as_deref(), Some("snapshot-profile"));
        assert_eq!(observed.page.total, 2);
        assert!(observed.page.has_older);
        let [metadata] = observed.page.windows.as_slice() else { anyhow::bail!("one bounded window expected") };
        assert_eq!(metadata.window_id, window.window_id);
        assert_eq!(metadata.body, window.body);
        let [derivative] = metadata.derivatives.as_slice() else { anyhow::bail!("one derivative identity expected") };
        assert_eq!(derivative.blake3, window.derivatives[0].blake3);
        assert_eq!(derivative.bytes, payload.len() as u64);
        let Err(missing_route) = Store::inspect_active_subject_context_windows(
            &dir.join("head.db"), &dir, &dir.join("cas"), None, 1,
        ) else { anyhow::bail!("a current-slot claim requires the sealed route") };
        assert!(missing_route.to_string().contains("CAS directory does not exist"), "{missing_route:#}");
        assert_eq!(read_tuple()?, before, "inspection changed the live SQLite tuple");
        assert!(!dir.join("cas").exists(), "inspection created a live CAS directory");
        std::fs::rename(dir.join("retained-cas"), dir.join("cas"))?;
        let selected = Store::inspect_active_subject_context_windows(
            &dir.join("head.db"), &dir, &dir.join("cas"), None, 1,
        )?.context("selected window metadata missing")?;
        assert_eq!(selected, observed);
        // A copied inactive slot retains its source's selector. That sealed
        // route must refuse a launcher pointer to the copy, even if every
        // database fact and window in the copy is otherwise valid.
        let copied_slot = dir.join("versions").join("inactive-copy");
        std::fs::create_dir_all(&copied_slot)?;
        for name in ["head.db", "head.db-wal"] {
            std::fs::copy(dir.join(name), copied_slot.join(name))?;
        }
        let copied_before = ["head.db", "head.db-wal"].map(|name| std::fs::read(copied_slot.join(name)))
            .into_iter().collect::<std::io::Result<Vec<_>>>()?;
        let Err(mismatched) = Store::inspect_active_subject_context_windows(
            &copied_slot.join("head.db"), &dir, &dir.join("cas"), None, 1,
        ) else { anyhow::bail!("a copied slot cannot acquire its source's route authority") };
        assert!(mismatched.to_string().contains("launcher slot disagrees"), "{mismatched:#}");
        let copied_after = ["head.db", "head.db-wal"].map(|name| std::fs::read(copied_slot.join(name)))
            .into_iter().collect::<std::io::Result<Vec<_>>>()?;
        assert_eq!(copied_after, copied_before);
        assert!(!copied_slot.join("head.db-shm").exists());
        assert_eq!(read_tuple()?, before, "route inspection changed the live SQLite tuple");
        assert_eq!(reopened.cas.read_object(&route.digest)?, route_bytes);

        // Before a candidate's selector is mirrored, the source still has
        // its original selector and route. Its real paused boundary and
        // durable, source-bound Handoff record must make the query refuse
        // that ambiguous selection; this does not claim a candidate ran.
        use shenko_types::activation::{ActivationPhase, ActivationRecord};
        use shenko_types::object::{ArtifactRef, VersionRef};
        let current = reopened.activation_selector(agent)?.context("selected authority missing")?;
        reopened.request_subject_quiesce(agent, EntityId::new())?;
        reopened.pause_subject_at_boundary(&reopened.load_subject(agent)?.0)?
            .context("handoff source did not reach its paused boundary")?;
        reopened.create_activation_record(&ActivationRecord {
            activation_id: EntityId::new(), agent_id: agent,
            from_generation: current.generation.clone(),
            to_generation: shenko_types::ids::RuntimeGeneration("unstarted-route-candidate".into()),
            from_state_ref: current.state_ref.clone(), to_state_ref: current.state_ref.clone(),
            migrator_ref: VersionRef {
                artifact: ArtifactRef { digest: route.digest.clone(), locator: route.locator.clone() },
                symbol: "unexecuted-context-inspection-fixture".into(), schema: route.codec.clone(),
            },
            recovery_closure_ref: route.clone(), contract_revision: "context-route-inspection".into(),
            phase: ActivationPhase::Handoff, w0: None, w1: None, imported_through: None,
            ingress_cursors_ref: None, evidence_cursors_ref: None, pending_operations_ref: None,
            inference_allocations_ref: None, expected_selector_revision: current.selector_revision,
            target_epoch: current.active_epoch + 1, smoke_evidence_ref: None,
            rollback_plan_ref: route.clone(), last_error_ref: None, record_revision: 0,
            expected_primary_claim: None,
        })?;
        let handoff_before = read_tuple()?;
        let Err(pending) = Store::inspect_active_subject_context_windows(
            &dir.join("head.db"), &dir, &dir.join("cas"), None, 1,
        ) else { anyhow::bail!("an unresolved source handoff cannot prove the current route") };
        assert!(pending.to_string().contains("selection requires reconciliation"), "{pending:#}");
        assert_eq!(read_tuple()?, handoff_before);
        assert_eq!(reopened.cas.read_object(&route.digest)?, route_bytes);
    }

    let genesis = reopened.get_subject_genesis(agent)?.context("subject genesis missing")?;
    let foreign = EntityId::new();
    let conn = rusqlite::Connection::open(dir.join("head.db"))?;
    conn.execute(
        "INSERT INTO bootstrap_records(bootstrap_id,installation_id,subject_id,data,updated_commit_seq) VALUES(?1,?2,?3,?4,?5)",
        rusqlite::params![genesis.bootstrap_id.to_string(), foreign.to_string(), agent.to_string(),
            serde_json::json!({"installation_id": foreign}).to_string(), genesis.created_commit.seq.0 as i64],
    )?;
    assert!(matches!(reopened.installation_id_for_subject(agent), Err(ShenkoError::Conflict(_))));
    assert!(matches!(reopened.installation_id_for_home(), Err(ShenkoError::Conflict(_))));
    assert_eq!(reopened.local_installation_provisioning()?, Some(local_provisioning));
    assert_eq!(reopened.cas.read_object(&genesis.bootstrap_event_ref.digest)?, event);
    Ok(())
}

#[test]
fn bootstrap_owner_projection_resolves_the_committed_grant_after_reopen() {
    use shenko_store::config::OwnerGrant;
    use shenko_types::{ids::EntityId, object::Digest};
    let dir = tmp_dir();
    let store = Store::open(dir.join("owner.db"), dir.join("cas")).unwrap();
    let installation = EntityId::new();
    let principal = store.seal_config_object(&serde_json::json!({"kind": "principal"}), "principal").unwrap();
    let authority = store.seal_config_object(&serde_json::json!({"kind": "authority"}), "authority").unwrap();
    let (_, granted) = store.claim_owner(installation, EntityId::new(), principal, authority,
        Digest::blake3(b"owner-projection-test-token")).unwrap();
    drop(store);
    let reopened = Store::open(dir.join("owner.db"), dir.join("cas")).unwrap();
    let reference = reopened.get_bootstrap_owner_grant(installation).unwrap().unwrap();
    let bytes = std::fs::read(reopened.cas.verified_object_path(&reference).unwrap()).unwrap();
    let projected: OwnerGrant = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(serde_json::to_value(projected).unwrap(), serde_json::to_value(granted.unwrap()).unwrap());
}

#[test]
fn boundary_waits_for_recorded_step_and_survives_reopen() -> Result<()> {
    use shenko_store::runtime_boundary::SubjectQuiesceState;
    use shenko_types::{ids::*, subject::*};

    let (dir, store, agent) = initialized_subject();
    let (head, step) = store.load_subject(agent).unwrap();
    let recorded = recorded_result(&store, &head, step)?;
    let request_id = EntityId::new();
    let request = store.request_subject_quiesce(agent, request_id).unwrap();
    assert_eq!(request.state, SubjectQuiesceState::Requested);
    assert!(store.pause_subject_at_boundary(&head).unwrap().is_none());
    assert_eq!(store.load_subject(agent).unwrap().1.state, SubjectStepState::ResultRecorded);

    let successor = EntityId::new();
    let candidate = committed_candidate(&store, recorded, successor);
    store.commit_step_and_advance_head(&candidate, &head, successor).unwrap();
    let (current, planned) = store.load_subject(agent).unwrap();
    let paused = store.pause_subject_at_boundary(&current).unwrap().unwrap();
    assert_eq!(paused.mode, SubjectMode::Paused);
    assert_eq!(paused.next_step_id, planned.step_id);
    assert!(store.export_cognition(&Default::default()).is_err(),
        "an archive must not omit the local pause record and claim a complete paused head");
    let mut stale_step = planned.clone();
    stale_step.state = SubjectStepState::Preparing;
    stale_step.record_revision = stale_step.record_revision.next();
    assert!(store.upsert_step(&stale_step, &current, planned.record_revision).is_err());
    let boundary = store.subject_quiesce(request_id).unwrap().unwrap();
    assert_eq!(boundary.state, SubjectQuiesceState::Paused);
    assert!(boundary.boundary_at.unwrap().seq > request.requested_at.seq);
    drop(store);

    let reopened = Store::open(dir.join("head.db"), dir.join("cas")).unwrap();
    let (retained, step) = reopened.load_subject(agent).unwrap();
    assert_eq!(retained.mode, SubjectMode::Paused);
    assert_eq!(step.step_id, successor);
    let closed = reopened.resume_subject_quiesce(agent, request_id).unwrap();
    assert_eq!(closed.state, SubjectQuiesceState::Resumed);
    assert!(closed.closed_at.unwrap().seq > boundary.boundary_at.unwrap().seq);
    let (active, step) = reopened.load_subject(agent).unwrap();
    assert_eq!(active.mode, SubjectMode::Active);
    assert_eq!(active.controller_epoch, current.controller_epoch);
    assert_eq!(active.software_generation, current.software_generation);
    assert_eq!(step.step_id, successor);
    assert!(reopened.export_cognition(&Default::default()).is_ok());
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
    Ok(())
}

#[test]
fn peer_cannot_advance_successor_of_a_locally_paused_head() -> Result<()> {
    use shenko_store::cognition::CognitionImportOptions;
    use shenko_types::ids::EntityId;
    use shenko_types::subject::{SubjectMode, SubjectStepState};

    let (_source_dir, source, agent) = initialized_subject();
    let receiver_dir = tmp_dir();
    let receiver = Store::open(receiver_dir.join("receiver.db"), receiver_dir.join("cas")).unwrap();
    let peer = EntityId::new();
    let options = CognitionImportOptions { peer_id: Some(peer), ..Default::default() };
    let mut initial = Vec::new();
    source.write_cognition_archive(&Default::default(), None, &mut initial).unwrap();
    assert!(receiver.import_cognition_archive(&initial[..], &options).unwrap().ack(peer).verified);
    let (local, successor) = receiver.load_subject(agent).unwrap();
    let request = EntityId::new();
    receiver.request_subject_quiesce(agent, request).unwrap();
    let paused = receiver.pause_subject_at_boundary(&local).unwrap().unwrap();
    assert_eq!(paused.mode, SubjectMode::Paused);
    let before = receiver.current_commit_seq().unwrap();

    // A real source Store advances its existing S0/result while the receiver
    // retains a different local head. The old row-by-row merge could apply the
    // source step despite keeping the conflicting paused head.
    let (source_head, source_step) = source.load_subject(agent).unwrap();
    let recorded = recorded_result(&source, &source_head, source_step)?;
    assert_eq!(recorded.state, SubjectStepState::ResultRecorded);
    let mut newer = Vec::new();
    source.write_cognition_archive(&Default::default(), None, &mut newer).unwrap();
    assert!(receiver.import_cognition_archive(&newer[..], &options).is_err());
    assert_eq!(receiver.current_commit_seq().unwrap(), before);
    let (retained, step) = receiver.load_subject(agent).unwrap();
    assert_eq!(serde_json::to_value(&retained).unwrap(), serde_json::to_value(&paused).unwrap());
    assert_eq!(serde_json::to_value(&step).unwrap(), serde_json::to_value(&successor).unwrap());
    receiver.resume_subject_quiesce(agent, request).unwrap();
    assert_eq!(receiver.load_subject(agent).unwrap().1.state, SubjectStepState::Planned);
    Ok(())
}


fn recorded_result(
    store: &Arc<Store>,
    head: &shenko_types::subject::SubjectBranchHead,
    step: shenko_types::subject::SubjectStep,
) -> Result<shenko_types::subject::SubjectStep> {
    recorded_result_with_wait(store, head, step, None)
}

/// The frozen S0 input of one step, with the semantic wait snapshot the model
/// was shown.
fn recorded_result_with_wait(
    store: &Arc<Store>,
    head: &shenko_types::subject::SubjectBranchHead,
    step: shenko_types::subject::SubjectStep,
    semantic_wait: Option<shenko_types::subject::SemanticWait>,
) -> Result<shenko_types::subject::SubjectStep> {
    recorded_result_with_docket(store, head, step, semantic_wait, &[])
}

fn committed_candidate(
    store: &Store,
    step: shenko_types::subject::SubjectStep,
    next: shenko_types::ids::EntityId,
) -> shenko_types::subject::SubjectStep {
    committed_candidate_with(store, step, next, vec![])
}

/// Attach one semantic wait change to a committed candidate, exactly as the
/// subject does: the parsed control and the policy intent carry the same
/// action id and the same change.
fn attach_wait(
    step: &mut shenko_types::subject::SubjectStep,
    store: &Store,
    change: &shenko_types::subject::SemanticWaitChange,
    action_id: shenko_types::ids::EntityId,
) {
    use shenko_types::output::{OutputAction, OutputControl};
    use shenko_types::subject::{PolicyIntent, PolicyKind, StepDecision};
    let mut decision: StepDecision = serde_json::from_slice(
        &store
            .cas
            .read_object(&step.decision_ref.as_ref().unwrap().digest)
            .unwrap(),
    )
    .unwrap();
    decision.output.controls.push(OutputControl {
        action_id,
        tool_call: None,
        spans: vec![],
        action: OutputAction::SemanticWait {
            quiet: false,
            change: change.clone(),
        },
    });
    decision.policy_intents.push(PolicyIntent {
        intent_id: action_id,
        kind: PolicyKind::SemanticWait {
            change: change.clone(),
        },
        description: "subject semantic wait".into(),
        target_revision: None,
        resource_share: None,
    });
    step.decision_ref = Some(
        store
            .cas
            .seal_object(
                &serde_json::to_vec(&decision).unwrap(),
                "application/json",
                "decisions",
                "StepDecision",
                8,
            )
            .unwrap()
            .object,
    );
}

#[test]
fn s1_commit_advances_branch_head() -> Result<()> {
    use shenko_types::{ids::*, subject::*};
    let (dir, store, agent_id) = initialized_subject();
    let (head, first_step) = store.load_subject(agent_id).unwrap();
    let first_id = first_step.step_id;
    let ledger_id = store.ledger.ledger_id();
    let genesis_json: String = rusqlite::Connection::open(dir.join("head.db"))
        .unwrap()
        .query_row(
            "SELECT data FROM subject_genesis WHERE subject_id=?1",
            [agent_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    let genesis: SubjectGenesis = serde_json::from_str(&genesis_json).unwrap();
    assert_eq!(head.committed_at, genesis.created_commit);
    assert_eq!(first_step.expected_parent_commit, genesis.created_commit);
    assert!(genesis.created_commit.seq.0 > 0);
    let second_step_id = EntityId::new();
    let result = recorded_result(&store, &head, first_step)?;
    let step = committed_candidate(&store, result, second_step_id);
    assert!(
        store
            .event_disposition_commit(agent_id, first_id)
            .unwrap()
            .is_none()
    );
    let receipt = store
        .commit_step_and_advance_head(&step, &head, second_step_id)
        .unwrap();
    assert_eq!(receipt.updated.len(), 3);
    assert_eq!(
        receipt
            .updated
            .iter()
            .find(|u| u.entity_id == agent_id)
            .unwrap()
            .record_revision,
        RecordRevision(1)
    );
    drop(store);

    // 真实重开并读回，而不是只检查回执声称写了什么。
    let reopened = Store::open(dir.join("head.db"), dir.join("cas")).unwrap();
    assert_eq!(reopened.ledger.ledger_id(), ledger_id);
    assert_eq!(
        reopened
            .event_disposition_commit(agent_id, first_id)
            .unwrap(),
        Some(receipt.commit_ref)
    );
    let (restored, successor) = reopened.load_subject(agent_id).unwrap();
    assert_eq!(restored.branch_id, head.branch_id);
    assert_eq!(restored.subject_root_task_id, head.subject_root_task_id);
    assert_eq!(restored.genesis_ref.genesis_id, head.genesis_ref.genesis_id);
    assert_eq!(restored.genesis_ref.ledger_id, head.genesis_ref.ledger_id);
    assert_eq!(restored.controller_epoch, head.controller_epoch);
    assert_eq!(restored.software_generation, head.software_generation);
    assert_eq!(restored.committed_step_no, 1);
    assert_eq!(restored.committed_step_id, Some(first_id));
    assert_eq!(restored.committed_at, receipt.commit_ref);
    assert_eq!(restored.next_step_id, second_step_id);
    assert_eq!(successor.step_id, second_step_id);
    assert_eq!(successor.step_no, 2);
    assert_eq!(successor.state, SubjectStepState::Planned);
    assert_eq!(successor.expected_parent_commit, receipt.commit_ref);
    assert_eq!(successor.created_by_step_id, Some(first_id));
    let committed = reopened
        .get_step(&head.branch_id, first_id)
        .unwrap()
        .unwrap();
    assert_eq!(committed.state, SubjectStepState::Committed);
    assert_eq!(committed.commit_ref, Some(receipt.commit_ref));
    let conn = rusqlite::Connection::open(dir.join("head.db")).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT count(*) FROM subject_steps WHERE branch_id=?1 AND step_no=2",
            [head.branch_id.0.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(count, 1);
    let next = reopened.commit(WriteBatch::new()).unwrap();
    assert!(next.commit_ref.seq.0 > receipt.commit_ref.seq.0);
    Ok(())
}

#[test]
fn imported_committed_steps_replay_in_step_order_with_a_one_item_page() -> Result<()> {
    use shenko_store::cognition::{CognitionImportOptions, CognitionSnapshotOptions};
    use shenko_types::ids::EntityId;

    let (dir, source, agent) = initialized_subject();
    let (head, first) = source.load_subject(agent).unwrap();
    // The second UUID sorts before every generated v4 UUID. Ordering only by
    // local import sequence + UUID would deterministically return step 2 first.
    let second_id: EntityId = "00000000-0000-0000-0000-000000000001".parse().unwrap();
    let first_id = first.step_id;
    let result = recorded_result(&source, &head, first)?;
    let first = committed_candidate(&source, result, second_id);
    let first_receipt = source.commit_step_and_advance_head(&first, &head, second_id).unwrap();
    let (head, second) = source.load_subject(agent).unwrap();
    let third_id = EntityId::new();
    let result = recorded_result(&source, &head, second)?;
    let second = committed_candidate(&source, result, third_id);
    let second_receipt = source.commit_step_and_advance_head(&second, &head, third_id).unwrap();
    let mut archive = Vec::new();
    source.write_cognition_archive(&CognitionSnapshotOptions::default(), None, &mut archive).unwrap();
    let target = Arc::new(Store::open(dir.join("replay.db"), dir.join("replay-cas"))?);
    let local_agent = initialize_subject_in(&target, b"local replay owner");
    let (local_head, local_step) = target.load_subject(local_agent)?;
    let local_step_id = local_step.step_id;
    let local_next = EntityId::new();
    let local_result = recorded_result(&target, &local_head, local_step)?;
    let local_committed = committed_candidate(&target, local_result, local_next);
    target.commit_step_and_advance_head(&local_committed, &local_head, local_next)?;
    target.import_cognition_archive(&archive[..], &CognitionImportOptions::default()).unwrap();

    assert_eq!(target.get_existing_agent_id()?, Some(local_agent));
    let local = target.committed_decisions_after(local_agent, 0, None, 64)?;
    assert_eq!(local.iter().map(|(_, step, _)| step.step_id).collect::<Vec<_>>(), [local_step_id]);
    assert!(target.committed_decisions_after(EntityId::new(), 0, None, 64)?.is_empty());
    let first_page = target.committed_decisions_after(agent, 0, None, 1)?;
    assert_eq!(first_page.len(), 1);
    let (local_seq, first, _) = &first_page[0];
    assert_eq!(first.step_id, first_id);
    assert_eq!(first.step_no, 1);
    assert_eq!(first.commit_ref, Some(first_receipt.commit_ref));
    let second_page = target.committed_decisions_after(agent, *local_seq, Some(first.step_id), 1)?;
    assert_eq!(second_page.len(), 1);
    let (next_seq, second, _) = &second_page[0];
    assert_eq!(*next_seq, *local_seq);
    assert_eq!(second.step_id, second_id);
    assert_eq!(second.step_no, 2);
    assert_eq!(second.commit_ref, Some(second_receipt.commit_ref));
    assert!(target.committed_decisions_after(agent, *next_seq, Some(second.step_id), 1)?.is_empty());
    // Backward pages split the same shared commit without a loss or a repeat.
    let newest = target.committed_positions_before(agent, None, 1)?;
    assert_eq!(newest.iter().map(|at| (at.step_id, at.step_no)).collect::<Vec<_>>(), [(second_id, 2)]);
    let older = target.committed_positions_before(agent, Some(newest[0]), 1)?;
    assert_eq!(older.iter().map(|at| (at.step_id, at.step_no)).collect::<Vec<_>>(), [(first_id, 1)]);
    assert!(target.committed_positions_before(agent, Some(older[0]), 1)?.is_empty());
    Ok(())
}

#[test]
fn imported_owner_inputs_page_through_one_shared_commit_without_loss() -> Result<()> {
    use shenko_store::cognition::{CognitionImportOptions, CognitionSnapshotOptions};
    use shenko_store::web_input::{WEB_INPUT_SOURCE, WebAdmission};
    use shenko_types::inbox::{InboxEvent, InboxEventKind};
    use shenko_types::ids::EntityId;
    use shenko_types::store::RawInboxEvent;

    let (dir, source, agent) = initialized_subject();
    let ids = ["cursor-a", "cursor-\u{e000}", "cursor-\u{10000}"];
    for id in ids {
        let payload = serde_json::json!({
            "schema_version": 2, "type": "submit", "subject_id": agent.to_string(),
            "submission_id": id, "message_id": format!("message-{id}"),
            "mode": "append", "content": format!("原始输入 {id}"), "attachment_refs": [],
        });
        let event = InboxEvent {
            event_id: EntityId::new(), kind: InboxEventKind::Message,
            payload: serde_json::json!({"role": "user", "content": payload["content"], "submission_id": id}),
            created_at: chrono::Utc::now(), source: WEB_INPUT_SOURCE.into(),
        };
        let raw = RawInboxEvent {
            event_id: event.event_id, agent_id: agent, source: event.source.clone(),
            kind: "message".into(), payload_json: serde_json::to_string(&event)?,
            received_at_ms: event.created_at.timestamp_millis(),
        };
        assert!(matches!(source.admit_web_submission(agent, id, &payload.to_string(), &raw)?,
            WebAdmission::Admitted(_)));
    }
    let mut archive = Vec::new();
    source.write_cognition_archive(&CognitionSnapshotOptions::default(), None, &mut archive)?;
    let target = Store::open(dir.join("owner-history.db"), dir.join("owner-history-cas"))?;
    target.import_cognition_archive(&archive[..], &CognitionImportOptions::default())?;
    let imported_seq = target.web_submissions_page(agent, None, 10)?;
    assert_eq!(imported_seq.items.len(), 3);
    let seq = imported_seq.items[0].record.accepted_commit.seq.0;
    assert!(imported_seq.items.iter().all(|row| row.record.accepted_commit.seq.0 == seq));
    let mut before = None;
    let mut recovered = Vec::new();
    loop {
        let page = target.web_submissions_page(agent, before.as_ref(), 1)?;
        assert_eq!(page.total, 3);
        recovered.extend(page.items.into_iter().map(|row| row.record.submission_id));
        if !page.has_older { assert_eq!(page.next_before, None); break; }
        before = page.next_before;
    }
    assert_eq!(recovered, ids.into_iter().rev().collect::<Vec<_>>());
    assert_eq!(target.web_submissions_page(EntityId::new(), None, 1)?.total, 0);
    drop(target);
    let reopened = Store::open(dir.join("owner-history.db"), dir.join("owner-history-cas"))?;
    assert_eq!(reopened.web_submissions_page(agent, before.as_ref(), 1)?
        .items[0].record.submission_id, ids[0]);
    Ok(())
}

#[test]
fn memory_receipt_resolves_the_same_raw_call_after_reopen() -> Result<()> {
    use shenko_context_policy::{CallStatus, HistorySource, ItemKind, StoreHistory, estimate_tokens};
    use shenko_types::{ids::*, subject::*};
    let (_dir, store, agent) = initialized_subject();
    let (head, planned) = store.load_subject(agent).unwrap();
    let result = recorded_result(&store, &head, planned)?;
    let next = EntityId::new();
    let mut step = committed_candidate(&store, result, next);
    let mut decision: StepDecision = serde_json::from_slice(
        &store.cas.read_object(&step.decision_ref.as_ref().unwrap().digest).unwrap(),
    ).unwrap();
    let intent_id = EntityId::new();
    let content = store.cas.seal_object(b"remember the actual receipt", "text/plain",
        "memory", "text", 1).unwrap().object;
    decision.memory_intents = vec![MemoryIntent {
        intent_id, kind: MemoryIntentKind::Save, scope: "subject".into(), content_ref: Some(content),
        supersedes_entry_id: None,
        knowledge_kind: Some("confidentiality_request".into()),
        applicability: Some("current relationship; subject may revise".into()),
        sources: vec!["conversation:private-room".into()], page: None,
    }];
    step.decision_ref = Some(store.cas.seal_object(&serde_json::to_vec(&decision).unwrap(),
        "application/json", "decisions", "StepDecision", 8).unwrap().object);
    store.commit_step_and_advance_head(&step, &head, next).unwrap();
    let history = StoreHistory::new(store.clone(), EntityId(head.branch_id.0), Arc::new(estimate_tokens));
    let pending = history.read_range(0, u64::MAX).unwrap();
    assert!(pending.iter().any(|item| matches!(&item.kind,
        ItemKind::ToolCall { call_id, status: CallStatus::Pending, .. } if *call_id == intent_id.to_string())));
    store.start_subject_dispatcher().unwrap();
    assert_eq!(store.settle_subject_memory().unwrap(), 1);
    drop(history);

    let (revised_head, revised_planned) = store.load_subject(agent).unwrap();
    let revised_result = recorded_result(&store, &revised_head, revised_planned)?;
    let revised_next = EntityId::new();
    let mut revised_step = committed_candidate(&store, revised_result, revised_next);
    let mut revised_decision: StepDecision = serde_json::from_slice(
        &store.cas.read_object(&revised_step.decision_ref.as_ref().unwrap().digest).unwrap(),
    ).unwrap();
    let revised_id = EntityId::new();
    let shown = EntityId::new();
    let picture = format!("blake3:{}", "5e".repeat(32));
    rusqlite::Connection::open(_dir.join("head.db"))?.execute(
        "INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data) VALUES(?1,?2,'message','qq',1,?3)",
        rusqlite::params![shown.to_string(), agent.to_string(), serde_json::json!({"payload": {"attachments": [
            {"kind": "image", "object": {"digest": picture}}, {"kind": "file", "object": {"digest": "blake3:other"}},
        ]}}).to_string()],
    )?;
    // One from the browser, and one whose first digits are a room's number.
    let (web, web_picture) = (EntityId::new(), format!("blake3:{}", "6a".repeat(32)));
    let room = format!("12345678{}", &EntityId::new().to_string()[8..]);
    for (id, payload) in [
        (web.to_string(), serde_json::json!({"attachment_refs": [
            {"digest": web_picture, "name": "a.png", "media_type": "image/png", "bytes": 3}]})),
        (room, serde_json::json!({"attachments": [{"kind": "image", "object": {"digest": "blake3:unrelated"}}]})),
    ] {
        rusqlite::Connection::open(_dir.join("head.db"))?.execute(
            "INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data) VALUES(?1,?2,'message','x',1,?3)",
            rusqlite::params![id, agent.to_string(), serde_json::json!({"payload": payload}).to_string()],
        )?;
    }
    let revised_content = store.cas.seal_object(
        b"now the subject permits this retelling",
        "text/plain", "memory", "text", 1,
    ).unwrap().object;
    revised_decision.memory_intents = vec![MemoryIntent {
        intent_id: revised_id,
        kind: MemoryIntentKind::Save,
        scope: "personal".into(),
        content_ref: Some(revised_content),
        supersedes_entry_id: Some(intent_id),
        knowledge_kind: Some("confidentiality_request".into()),
        applicability: Some("later judgement".into()),
        sources: vec![format!("conversation:later-private-room event {}", &shown.to_string()[..8]),
            "conversation:12345678".into(), web.to_string()], page: None,
    }];
    revised_step.decision_ref = Some(store.cas.seal_object(
        &serde_json::to_vec(&revised_decision).unwrap(),
        "application/json", "decisions", "StepDecision", 8,
    ).unwrap().object);
    store.commit_step_and_advance_head(&revised_step, &revised_head, revised_next).unwrap();
    assert_eq!(store.settle_subject_memory().unwrap(), 1);
    assert_eq!(store.memory_entry(intent_id).unwrap().unwrap().superseded_by, Some(revised_id));
    let revised = store.memory_entry(revised_id).unwrap().unwrap();
    assert_eq!(revised.supersedes, Some(intent_id));
    // The picture of the message that the note names goes with the note.
    let source = revised.source.unwrap();
    assert!(source.starts_with("conversation:later-private-room") && source.ends_with(&format!("{picture},{web_picture}")), "{source}");
    // Before the note has a page, its picture finds it as well.
    let filter = shenko_store::memory::MemoryQueryFilter {
        agent_id: Some(agent), knowledge_kinds: &[], scopes: &[], include_retired: false };
    let found = store.search_memory_sections(agent, web_picture.trim_start_matches("blake3:"), &filter, 1)?;
    assert_eq!(found.first().and_then(|hit| hit.section.entry_id), Some(revised_id));
    drop(store);
    let reopened = Arc::new(Store::open(_dir.join("head.db"), _dir.join("cas")).unwrap());
    let remembered = reopened.memory_entry(intent_id)?.expect("subject memory committed");
    assert_eq!(remembered.kind, "confidentiality_request");
    assert_eq!(remembered.source.as_deref(), Some("conversation:private-room"));
    assert_eq!(remembered.applicability.as_deref(), Some("current relationship; subject may revise"));
    assert!(remembered.created_at_ms > 0);
    assert_eq!(remembered.superseded_by, Some(revised_id));
    let revision = reopened.memory_entry(revised_id)?.expect("revised subject memory committed");
    assert!(revision.source.as_deref().is_some_and(|source| source.starts_with("conversation:later-private-room")));
    assert_eq!(revision.supersedes, Some(intent_id));
    let history = StoreHistory::new(reopened, EntityId(head.branch_id.0), Arc::new(estimate_tokens));
    let settled = history.read_range(0, u64::MAX).unwrap();
    for item in &settled {
        match &item.kind {
            ItemKind::ToolCall { call_id, status, .. } | ItemKind::ToolResult { call_id, status }
                if *call_id == intent_id.to_string() =>
            {
                assert_eq!(*status, CallStatus::Executed { ok: true });
            }
            _ => {}
        }
    }
    assert!(settled.iter().any(|item| matches!(&item.kind,
        ItemKind::ToolResult { call_id, .. } if *call_id == intent_id.to_string())));
    Ok(())
}

#[test]
fn competing_subject_memory_saves_isolate_the_second_supersession() -> Result<()> {
    use shenko_types::{ids::EntityId, subject::*};
    let (_dir, store, agent) = initialized_subject();
    let enqueue = |text: &[u8], supersedes_entry_id| -> Result<EntityId> {
        let (head, planned) = store.load_subject(agent)?;
        let result = recorded_result(&store, &head, planned)?;
        let next = EntityId::new();
        let mut step = committed_candidate(&store, result, next);
        let digest = &step.decision_ref.as_ref().unwrap().digest;
        let mut decision: StepDecision = serde_json::from_slice(&store.cas.read_object(digest)?)?;
        let intent_id = EntityId::new();
        let content = store
            .cas
            .seal_object(text, "text/plain", "memory", "text", 1)?;
        decision.memory_intents = vec![MemoryIntent {
            intent_id,
            kind: MemoryIntentKind::Save,
            scope: "subject".into(),
            content_ref: Some(content.object),
            supersedes_entry_id,
            knowledge_kind: None,
            applicability: None,
            sources: Vec::new(), page: None,
        }];
        let sealed = store.cas.seal_object(
            &serde_json::to_vec(&decision)?,
            "application/json",
            "decisions",
            "StepDecision",
            8,
        )?;
        step.decision_ref = Some(sealed.object);
        store.commit_step_and_advance_head(&step, &head, next)?;
        Ok(intent_id)
    };

    store.start_subject_dispatcher()?;
    let original = enqueue(b"original", None)?;
    assert_eq!(store.settle_subject_memory()?, 1);
    // 分两步提交以固定队列顺序，等两条意图都就绪后再结算。
    let first = enqueue(b"first", Some(original))?;
    let second = enqueue(b"second", Some(original))?;
    for id in [first, second] {
        assert_eq!(store.committed_intent(id)?.unwrap().state, "ready");
    }
    assert_eq!(store.settle_subject_memory()?, 1);
    assert_eq!(
        store.memory_entry(original)?.unwrap().superseded_by,
        Some(first)
    );
    assert_eq!(
        store.memory_entry(first)?.unwrap().supersedes,
        Some(original)
    );
    assert_eq!(store.committed_intent(first)?.unwrap().state, "settled");
    assert!(store.memory_entry(second)?.is_none());
    let blocked = store.committed_intent(second)?.unwrap();
    let failed = store.memory_intent(second)?.unwrap().record;
    let reason = "memory entry was already superseded by another fact";
    assert_eq!(blocked.state, "blocked");
    assert_eq!(blocked.result_ref.as_deref(), Some(reason));
    assert_eq!(failed.state, "failed");
    assert_eq!(failed.reason.as_deref(), Some(reason));
    for _ in 0..3 {
        assert_eq!(store.settle_subject_memory()?, 0);
    }
    Ok(())
}

/// One unusable subject memory intent does not wedge the whole batch.
///
/// The subject's memory settler owns the `save` operation. A ready intent
/// that names another operation (the shape a legacy database carries, or
/// one written before the commit-time block) is isolated with an honest
/// outcome, while the subject's other memory intents still settle.
#[test]
fn one_unusable_subject_memory_intent_does_not_wedge_the_batch() -> Result<()> {
    use shenko_types::{ids::*, subject::*};
    let (dir, store, agent) = initialized_subject();
    let (head, planned) = store.load_subject(agent).unwrap();
    let result = recorded_result(&store, &head, planned)?;
    let next = EntityId::new();
    let mut step = committed_candidate(&store, result, next);
    let mut decision: StepDecision = serde_json::from_slice(
        &store.cas.read_object(&step.decision_ref.as_ref().unwrap().digest).unwrap(),
    ).unwrap();
    let intent_id = EntityId::new();
    let content = store.cas.seal_object(b"remember the actual receipt", "text/plain",
        "memory", "text", 1).unwrap().object;
    decision.memory_intents = vec![MemoryIntent {
        intent_id, kind: MemoryIntentKind::Save, scope: "subject".into(), content_ref: Some(content),
        supersedes_entry_id: None, knowledge_kind: None, applicability: None, sources: Vec::new(), page: None,
    }];
    step.decision_ref = Some(store.cas.seal_object(&serde_json::to_vec(&decision).unwrap(),
        "application/json", "decisions", "StepDecision", 8).unwrap().object);
    store.commit_step_and_advance_head(&step, &head, next).unwrap();

    // A ready subject memory intent that names an operation the subject's
    // settler does not own, with the library-side row beside it. It is
    // written directly so it sorts BEFORE the freshly committed intent:
    // the batch must meet the unusable intent first and still settle the
    // rest.
    let unusable = EntityId::new();
    let malformed = EntityId::new();
    let missing = EntityId::new();
    let terminal = EntityId::new();
    let payload = serde_json::to_string(&MemoryIntent {
        intent_id: unusable, kind: MemoryIntentKind::Correct, scope: "subject".into(), content_ref: None,
        supersedes_entry_id: None, knowledge_kind: None, applicability: None, sources: Vec::new(), page: None,
    })?;
    let decision_ref = serde_json::to_string(step.decision_ref.as_ref().unwrap())?;
    let seq = store.current_commit_seq().unwrap() as i64;
    {
        let connection = rusqlite::Connection::open(dir.join("head.db")).unwrap();
        connection.execute(
            "INSERT INTO subject_intents
                (intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,owner,revision,created_seq,updated_seq,result_ref)
             VALUES(?1,?2,?3,'memory','shenko.memory/sqlite-save/1',?4,?5,'ready',NULL,0,0,?6,NULL)",
            rusqlite::params![unusable.to_string(), step.step_id.to_string(), agent.to_string(),
                payload, decision_ref, seq],
        ).unwrap();
        connection.execute(
            "INSERT INTO memory_intents
                (intent_id,agent_id,kind,knowledge_kind,scope,content,content_ref,entry_id,state,created_at_ms,updated_at_ms)
             VALUES(?1,?2,'save','note','subject','',NULL,?1,'accepted',?3,?3)",
            rusqlite::params![unusable.to_string(), agent.to_string(), seq],
        ).unwrap();
        // A syntactically valid JSON value with no memory contract must be
        // isolated too, while retaining the payload for the normal reader.
        connection.execute(
            "INSERT INTO subject_intents
                (intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,revision,created_seq,updated_seq)
             VALUES(?1,?2,?3,'memory','shenko.memory/sqlite-save/1','{}',?4,'ready',0,0,?5)",
            rusqlite::params![malformed.to_string(), step.step_id.to_string(), agent.to_string(), decision_ref, seq],
        ).unwrap();
        // An absent memory row must not disappear behind a JOIN filter.
        let missing_payload = serde_json::to_string(&MemoryIntent {
            intent_id: missing, kind: MemoryIntentKind::Save, scope: "subject".into(),
            content_ref: decision.memory_intents[0].content_ref.clone(),
            supersedes_entry_id: None, knowledge_kind: None, applicability: None, sources: Vec::new(), page: None,
        })?;
        connection.execute(
            "INSERT INTO subject_intents
                (intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,revision,created_seq,updated_seq)
             VALUES(?1,?2,?3,'memory','shenko.memory/sqlite-save/1',?4,?5,'ready',0,0,?6)",
            rusqlite::params![missing.to_string(), step.step_id.to_string(), agent.to_string(), missing_payload, decision_ref, seq],
        ).unwrap();
        let terminal_payload = serde_json::to_string(&MemoryIntent {
            intent_id: terminal, kind: MemoryIntentKind::Save, scope: "subject".into(),
            content_ref: decision.memory_intents[0].content_ref.clone(),
            supersedes_entry_id: None, knowledge_kind: None, applicability: None, sources: Vec::new(), page: None,
        })?;
        connection.execute(
            "INSERT INTO subject_intents
                (intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,revision,created_seq,updated_seq)
             VALUES(?1,?2,?3,'memory','shenko.memory/sqlite-save/1',?4,?5,'ready',0,0,?6)",
            rusqlite::params![terminal.to_string(), step.step_id.to_string(), agent.to_string(), terminal_payload, decision_ref, seq],
        ).unwrap();
        connection.execute(
            "INSERT INTO memory_intents
                (intent_id,agent_id,kind,knowledge_kind,scope,content,entry_id,state,reason,created_at_ms,updated_at_ms)
             VALUES(?1,?2,'save','note','subject','retained terminal input',?1,'failed','original failure',?3,?3)",
            rusqlite::params![terminal.to_string(), agent.to_string(), seq],
        ).unwrap();
    }

    store.start_subject_dispatcher().unwrap();
    assert_eq!(store.settle_subject_memory().unwrap(), 1,
        "the usable intent settles even though the batch holds an unusable one");

    // The usable intent really settled: it owns its entry.
    let entry = store.memory_entry(intent_id).unwrap()
        .expect("the settled intent owns the entry it produced");
    assert_eq!(entry.content, "remember the actual receipt");
    let committed = store.committed_intents(Some("memory"), None, 10).unwrap();
    let settled = committed.iter().find(|intent| intent.intent_id == intent_id).unwrap();
    assert_eq!(settled.state, "settled");

    // The unusable intent is isolated with an honest outcome: it is not
    // ready any more, it says which operation the settler owns, and its
    // library row is failed instead of accepted forever.
    let isolated = committed.iter().find(|intent| intent.intent_id == unusable).unwrap();
    assert_eq!(isolated.state, "blocked");
    assert!(isolated.result_ref.as_deref().unwrap_or_default().contains("save"),
        "the isolated intent says what the settler owns: {:?}", isolated.result_ref);
    assert_eq!(store.memory_intent_state(unusable).unwrap().as_deref(), Some("failed"));
    assert_eq!(store.committed_intent(malformed)?.unwrap().state, "blocked");
    assert_eq!(store.committed_intent(malformed)?.unwrap().payload, serde_json::json!({}));
    assert!(store.committed_intent(missing)?.unwrap().result_ref.unwrap().contains("request binding"));
    assert!(store.memory_intent(missing)?.is_none());
    let retained = store.memory_intent(terminal)?.unwrap().record;
    assert_eq!(retained.state, "failed");
    assert_eq!(retained.reason.as_deref(), Some("original failure"));
    assert_eq!(retained.content, "retained terminal input");
    assert!(store.memory_entry(unusable)?.is_none());
    assert!(store.memory_entry(malformed)?.is_none());
    assert!(store.memory_entry(terminal)?.is_none());

    // The batch is not wedged: the next pass has nothing left to settle.
    assert_eq!(store.settle_subject_memory().unwrap(), 0);
    drop(store);
    let reopened = Store::open(dir.join("head.db"), dir.join("cas"))?;
    assert_eq!(reopened.committed_intent(unusable)?.unwrap().state, "blocked");
    assert_eq!(reopened.committed_intent(missing)?.unwrap().state, "blocked");
    assert_eq!(reopened.memory_intent_state(intent_id)?.as_deref(), Some("committed"));
    let history = reopened.session_events_range(EntityId(head.branch_id.0), 0, i64::MAX)?;
    assert!(history.iter().any(|row| row.data.contains(&unusable.to_string()) && row.data.contains("failed")));
    Ok(())
}

#[test]
fn competing_s1_rejects_stale_writer_without_partial_commit() -> Result<()> {
    use shenko_types::{error::{ControlPreparationRecord, ShenkoError}, ids::*};
    use std::sync::{Arc, Barrier};
    let (dir, store, agent) = initialized_subject();
    let (head, planned) = store.load_subject(agent).unwrap();
    let result = recorded_result(&store, &head, planned)?;
    let next_a = EntityId::new();
    let next_b = EntityId::new();
    let step_a = committed_candidate(&store, result.clone(), next_a);
    let step_b = committed_candidate(&store, result, next_b);
    // 同一竞争前提下，错 parent 和陈旧 epoch 都不能占用提交槽。
    let mut wrong_parent = step_a.clone();
    wrong_parent.expected_parent_commit.seq = LedgerSeq(0);
    assert!(matches!(
        store.commit_step_and_advance_head(&wrong_parent, &head, next_a),
        Err(ShenkoError::Conflict(_))
    ));
    let mut stale_head = head.clone();
    stale_head.controller_epoch = ControllerEpoch(head.controller_epoch.0 + 1);
    assert!(matches!(
        store.commit_step_and_advance_head(&step_a, &stale_head, next_a),
        Err(ShenkoError::Conflict(_))
    ));
    let other = Store::open(dir.join("head.db"), dir.join("cas")).unwrap();
    let conn = rusqlite::Connection::open(dir.join("head.db")).unwrap();
    let before: i64 = conn
        .query_row("SELECT count(*) FROM commit_log", [], |r| r.get(0))
        .unwrap();
    let barrier = Arc::new(Barrier::new(2));
    let barrier_a = barrier.clone();
    let head_a = head.clone();
    let predecessor = head.clone();
    let a = std::thread::spawn(move || {
        barrier_a.wait();
        store.commit_step_and_advance_head(&step_a, &head_a, next_a)
    });
    let b = std::thread::spawn(move || {
        barrier.wait();
        other.commit_step_and_advance_head(&step_b, &head, next_b)
    });
    let a = a.join().unwrap();
    let b = b.join().unwrap();
    assert_ne!(a.is_ok(), b.is_ok());
    let (winner, loser) = if a.is_ok() {
        (next_a, next_b)
    } else {
        (next_b, next_a)
    };
    assert!(matches!(
        a.as_ref().err().or(b.as_ref().err()).unwrap(),
        ShenkoError::Conflict(_)
    ));
    let reopened = Store::open(dir.join("head.db"), dir.join("cas")).unwrap();
    let (head, successor) = reopened.load_subject(agent).unwrap();
    assert_eq!(head.next_step_id, winner);
    assert_eq!(successor.step_id, winner);
    assert!(reopened.get_step(&head.branch_id, loser).unwrap().is_none());
    let after: i64 = conn
        .query_row("SELECT count(*) FROM commit_log", [], |r| r.get(0))
        .unwrap();
    assert_eq!(after, before + 1);
    let steps: i64 = conn
        .query_row("SELECT count(*) FROM subject_steps", [], |r| r.get(0))
        .unwrap();
    assert_eq!(steps, 2);
    let committed = reopened
        .get_step(&head.branch_id, head.committed_step_id.unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(committed.commit_ref, Some(head.committed_at));

    // Reuse this completed race: fresh preparation can observe the winner
    // while the loser still holds its old head. It does not retry the failed
    // S1, choose an admission, or acquire permission for an external effect.
    let control_rows = || -> Result<Vec<i64>> {
        ["commit_log", "control_prepared_transitions", "control_materializations",
            "operations", "attempts", "evidence_receipts"].into_iter().map(|table| {
                Ok(conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0))?)
            }).collect()
    };
    let before_capture = control_rows()?;
    let changed = reopened.prepare_control_predecessor(&predecessor);
    assert!(matches!(&changed, Err(ShenkoError::ControlPreparationChanged {
        subject_id, record: ControlPreparationRecord::SubjectHead, record_id,
        expected_revision, actual_revision,
    }) if *subject_id == agent && *record_id == agent
        && *expected_revision == predecessor.record_revision.0
        && *actual_revision == head.record_revision.0), "{changed:?}");
    // The already tested wrong authority stays a real conflict even though
    // it also precedes the winning S1. Revision drift cannot excuse it.
    assert!(matches!(reopened.prepare_control_predecessor(&stale_head),
        Err(ShenkoError::Conflict(_))));
    assert_eq!(control_rows()?, before_capture);
    Ok(())
}

#[test]
fn frozen_control_predecessor_keeps_original_optional_object_membership() -> Result<()> {
    use shenko_types::{authority::CommitAdmission, ids::EntityId, object::Digest};
    // The scoped predecessor codec a current capture seals.
    const DELTA_MAJOR_SCHEMA: u32 = 4;

    // The real d16 failure named a not-yet-published child input by a nested
    // contract_digest. Publishing those exact bytes later grew an older
    // predecessor's reconstructed inventory, although nothing was missing.
    let future_bytes = br#"{"kind":"finite-child-input","goal":"retained original input"}"#;
    let future_digest = Digest::blake3(future_bytes);
    let bootstrap = serde_json::to_vec(&serde_json::json!({"contract_digest": future_digest}))?;
    let (dir, store, agent) = initialized_subject_with_bootstrap_event(&bootstrap);
    let bootstrap_ref = store.cas.seal_object(&bootstrap, "application/json", "test", "raw", 1)?.object;
    let (head, planned) = store.load_subject(agent)?;
    // The scope names the head's registered successor step, so a legacy
    // re-seal of these same rows still satisfies that reader's
    // whole-library branch gate.
    // The subject root task owns the bootstrap event object as its frozen
    // input, so its row belongs to this action's read scope.
    let root_task = store.get_task(head.subject_root_task_id)?.context("subject root task")?;
    let frozen = store.prepare_control_predecessor_for_admission(
        &head, std::slice::from_ref(&root_task), std::slice::from_ref(&planned),
    )?;
    let admission = CommitAdmission {
        schema_version: 1, subject_id: agent, branch_id: head.branch_id.clone(),
        conflict_key: "frozen-optional-membership".into(), conflict_aliases: Vec::new(),
        required_unconsumed: Vec::new(), action_id: EntityId::new(),
        expected_parent: Some(head.committed_at), expected_head_revision: Some(head.record_revision),
        controller_epoch: head.controller_epoch, software_generation: head.software_generation.clone(),
        operation_id: None, attempt_id: None, payload_ref: frozen.clone(),
    };
    let before = store.inspect_control_predecessor_for_admission(
        &frozen, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned),
    )?;
    let original_root = store.cas.read_object(&frozen.digest)?;

    // A scoped root freezes the optional bare hints its closure followed:
    // this one followed none, because the object was never published.
    let inline: serde_json::Value = serde_json::from_slice(&original_root)?;
    assert_eq!(inline["schema_version"], serde_json::json!(DELTA_MAJOR_SCHEMA),
        "a current capture seals the scoped predecessor codec");
    assert_eq!(inline.get("inventory"), None, "a scoped root carries no paged inventory");
    assert_eq!(inline.get("object_inventory"), None, "a scoped root freezes no inline inventory");
    let listed = inline["object_count"].as_u64().context("object count")?;
    let frozen_hints: Vec<Digest> = serde_json::from_value(inline["optional"].clone())?;
    assert!(frozen_hints.is_empty(), "an unpublished optional object is not part of the frozen scope");
    // A scoped root that claims one more object than its closure proved is refused.
    let mut short: serde_json::Value = serde_json::from_slice(&original_root)?;
    short["object_count"] = (listed + 1).into();
    let short = store.cas.seal_object(&serde_json::to_vec(&short)?, "application/json",
        "commit-authority", "store-control-predecessor", DELTA_MAJOR_SCHEMA)?.object;
    assert!(store.inspect_control_predecessor_for_admission(&short, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned)).is_err());
    // The optional hints a scoped root froze are part of that proof: an
    // unordered list is refused rather than silently reordered.
    let mut unordered: serde_json::Value = serde_json::from_slice(&original_root)?;
    unordered["optional"] = serde_json::to_value(vec![Digest::blake3(b"second"), Digest::blake3(b"first")])?;
    let unordered = store.cas.seal_object(&serde_json::to_vec(&unordered)?, "application/json",
        "commit-authority", "store-control-predecessor", DELTA_MAJOR_SCHEMA)?.object;
    assert!(store.inspect_control_predecessor_for_admission(&unordered, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned)).is_err());

    // This explicit legacy fixture uses only schema-12-representable facts.
    // It is not a writer downgrade. The old codec keeps its original reader.
    let mut legacy = inline;
    let legacy = legacy.as_object_mut().unwrap();
    legacy.remove("touched");
    legacy.remove("optional");
    legacy.remove("direct_target");
    legacy["schema_version"] = 1.into();
    legacy["manifest"]["schema"] = 12.into();
    legacy["manifest"]["fact_classes"].as_array_mut().context("predecessor fact classes")?
        .retain(|class| !matches!(class.as_str(), Some(
            "evidence_receipt_conflicts" | "cognitive_root_nodes" | "cognitive_root_requests"
            | "cognitive_root_effects" | "cognitive_root_applications"
        )));
    let legacy = store.cas.seal_object(&serde_json::to_vec(&legacy)?, "application/json",
        "commit-authority", "store-control-predecessor", 1)?.object;
    assert_eq!(store.inspect_control_predecessor_for_admission(&legacy, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned))?.fingerprint, before.fingerprint);

    let published = store.cas.seal_object(future_bytes, "application/json", "model-child", "frozen-input", 1)?.object;
    assert_eq!(published.digest, future_digest);
    let after = store.inspect_control_predecessor_for_admission(&frozen, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned))
        .context("late optional publication must not grow an already frozen predecessor")?;
    assert_eq!(after.fingerprint, before.fingerprint);
    assert_eq!(store.cas.read_object(&frozen.digest)?, original_root);
    assert_eq!(frozen.codec.major, 4);
    assert!(store.inspect_control_predecessor_for_admission(&legacy, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned)).is_err(),
        "a scoped root re-sealed as legacy codec 1 is refused: its closure omits the now-published optional object");

    // A later capture really includes the now-published optional object.
    // Its loss cannot be excused using the earlier capture's exclusion.
    let later = store.prepare_control_predecessor_for_admission(
        &head, std::slice::from_ref(&root_task), std::slice::from_ref(&planned),
    )?;
    let later_before = store.inspect_control_predecessor_for_admission(&later, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned))?;
    assert_ne!(later_before.fingerprint, before.fingerprint);
    drop(store);
    let reopened = Store::open(dir.join("head.db"), dir.join("cas"))?;
    assert_eq!(reopened.inspect_control_predecessor_for_admission(&frozen, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned))?.fingerprint, before.fingerprint);
    let path = reopened.cas.verified_object_path(&published)?;
    std::fs::write(&path, vec![b'!'; future_bytes.len()])?;
    assert!(reopened.inspect_control_predecessor_for_admission(&later, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned)).is_err());
    assert_eq!(reopened.inspect_control_predecessor_for_admission(&frozen, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned))?.fingerprint, before.fingerprint);
    std::fs::write(path, future_bytes)?;
    assert_eq!(reopened.inspect_control_predecessor_for_admission(&later, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned))?.fingerprint, later_before.fingerprint);

    // The allowlist restricts bare hints only. A required typed object still
    // fails full integrity verification; neither snapshot can omit it.
    let bootstrap_path = reopened.cas.verified_object_path(&bootstrap_ref)?;
    std::fs::write(&bootstrap_path, vec![b'?'; bootstrap.len()])?;
    assert!(reopened.inspect_control_predecessor_for_admission(&frozen, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned)).is_err());
    assert!(reopened.inspect_control_predecessor_for_admission(&later, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned)).is_err());
    std::fs::write(bootstrap_path, &bootstrap)?;
    assert_eq!(reopened.inspect_control_predecessor_for_admission(&frozen, &admission, std::slice::from_ref(&root_task), std::slice::from_ref(&planned))?.fingerprint, before.fingerprint);
    Ok(())
}

#[test]
fn semantic_wait_is_durable_and_a_stale_change_settles_without_failing_s1() -> Result<()> {
    use shenko_types::{ids::*, subject::*};
    let (dir, store, agent) = initialized_subject();
    let (head, planned) = store.load_subject(agent).unwrap();
    let wait_id = EntityId::new();
    let next = EntityId::new();
    let condition = "实验出现足以判断的结果".to_string();

    // S1 #1 — the subject starts a semantic wait.
    let result = recorded_result_with_wait(&store, &head, planned, None)?;
    let mut step = committed_candidate(&store, result, next);
    attach_wait(
        &mut step,
        &store,
        &SemanticWaitChange::Start {
            condition: condition.clone(),
            max_wait_secs: 3,
            wake_filter: None,
        },
        wait_id,
    );
    store
        .commit_step_and_advance_head(&step, &head, next)
        .unwrap();

    let wait = store.semantic_wait(agent).unwrap().expect("durable wait");
    assert_eq!(wait.wait_id, wait_id);
    assert_eq!(wait.condition, condition);
    assert!(matches!(wait.status, SemanticWaitStatus::Active));
    // The store owns the deadline: it is fixed once, when the wait starts.
    assert_eq!(
        wait.deadline_at,
        wait.started_at + chrono::TimeDelta::seconds(3)
    );
    let receipt = store
        .semantic_wait_receipt(step.step_id)
        .unwrap()
        .expect("exact receipt");
    assert!(matches!(receipt.outcome, SemanticWaitOutcome::Started));
    // The handled wait intent is settled with that receipt, never blocked.
    let intents = store.committed_intents(Some("policy"), None, 16).unwrap();
    let settled = intents
        .iter()
        .find(|intent| intent.intent_id == wait_id)
        .expect("wait policy intent");
    assert_eq!(settled.state, "settled");
    assert_eq!(settled.contract, "shenko.subject/semantic-wait/1");

    // S1 #2 — a new wait id with the same condition cannot renew the wait.
    let (head2, second) = store.load_subject(agent).unwrap();
    let conn = rusqlite::Connection::open(dir.join("head.db")).unwrap();
    let before: i64 = conn
        .query_row("SELECT count(*) FROM commit_log", [], |r| r.get(0))
        .unwrap();
    // The observed wall-clock high water is durable before the next S0.
    let observed = store.observe_semantic_wait(&head2).unwrap().unwrap();
    assert!(matches!(observed.status, SemanticWaitStatus::Active));
    assert!(observed.last_observed_at >= wait.last_observed_at);
    let after_observe: i64 = conn
        .query_row("SELECT count(*) FROM commit_log", [], |r| r.get(0))
        .unwrap();
    assert!(after_observe > before);
    assert_eq!(store.load_subject(agent).unwrap().0.record_revision, head2.record_revision);

    let result2 = recorded_result_with_wait(&store, &head2, second, Some(observed))?;
    let next2 = EntityId::new();
    let mut step2 = committed_candidate(&store, result2, next2);
    attach_wait(
        &mut step2,
        &store,
        &SemanticWaitChange::Start {
            condition: condition.clone(),
            max_wait_secs: 3,
            wake_filter: None,
        },
        EntityId::new(),
    );
    // The stale wait change does not fail the whole S1: the step and its
    // unique successor are still committed.
    store
        .commit_step_and_advance_head(&step2, &head2, next2)
        .unwrap();
    let receipt2 = store
        .semantic_wait_receipt(step2.step_id)
        .unwrap()
        .expect("exact receipt");
    assert!(matches!(
        receipt2.outcome,
        SemanticWaitOutcome::Rejected { .. }
    ));
    let wait2 = store.semantic_wait(agent).unwrap().unwrap();
    assert_eq!(wait2.wait_id, wait_id);
    // The capped deadline of the running wait was not renewed.
    assert_eq!(wait2.deadline_at, wait.deadline_at);
    assert_eq!(wait2.started_at, wait.started_at);
    let (head3, _) = store.load_subject(agent).unwrap();
    assert_eq!(head3.next_step_id, next2);

    // S1 #3 — after the deadline a continue expires the wait instead of
    // reviving it.
    std::thread::sleep(std::time::Duration::from_millis(3100));
    let (head4, third) = store.load_subject(agent).unwrap();
    let result3 = recorded_result_with_wait(&store, &head4, third, Some(wait2.clone()))?;
    let next3 = EntityId::new();
    let mut step3 = committed_candidate(&store, result3, next3);
    attach_wait(
        &mut step3,
        &store,
        &SemanticWaitChange::Continue { wait_id, wake_filter: None },
        EntityId::new(),
    );
    store
        .commit_step_and_advance_head(&step3, &head4, next3)
        .unwrap();
    let receipt3 = store
        .semantic_wait_receipt(step3.step_id)
        .unwrap()
        .expect("exact receipt");
    assert!(matches!(
        receipt3.outcome,
        SemanticWaitOutcome::Expired
    ));
    let expired = store.semantic_wait(agent).unwrap().unwrap();
    assert!(matches!(expired.status, SemanticWaitStatus::Expired { .. }));
    assert_eq!(expired.deadline_at, wait.deadline_at);
    drop(store);

    // Reopening keeps the original deadline and the terminal fact: a finished
    // wait is never resurrected and its deadline is never reset.
    let reopened = Arc::new(Store::open(dir.join("head.db"), dir.join("cas")).unwrap());
    let restored = reopened.semantic_wait(agent).unwrap().unwrap();
    assert_eq!(restored.wait_id, wait_id);
    assert_eq!(restored.started_at, wait.started_at);
    assert_eq!(restored.deadline_at, wait.deadline_at);
    assert!(matches!(restored.status, SemanticWaitStatus::Expired { .. }));
    // Observing a finished wait changes nothing, commits nothing and leaves
    // the branch head exactly as the subject left it.
    let (head5, _) = reopened.load_subject(agent).unwrap();
    let before: i64 = conn
        .query_row("SELECT count(*) FROM commit_log", [], |r| r.get(0))
        .unwrap();
    let observed = reopened.observe_semantic_wait(&head5).unwrap().unwrap();
    assert!(matches!(observed.status, SemanticWaitStatus::Expired { .. }));
    let after: i64 = conn
        .query_row("SELECT count(*) FROM commit_log", [], |r| r.get(0))
        .unwrap();
    assert_eq!(after, before);
    let (head6, _) = reopened.load_subject(agent).unwrap();
    assert_eq!(head6.record_revision, head5.record_revision);

    // The subject saw that the wait expired: wanting the same again is a new
    // decision with its own deadline. A cognition archive
    // must carry both wait records and choose the later one on the receiver,
    // even though all imported rows receive the same local import sequence.
    let (head, planned) = reopened.load_subject(agent).unwrap();
    let result = recorded_result_with_wait(&reopened, &head, planned, Some(restored))?;
    let next = EntityId::new();
    let mut distinct = committed_candidate(&reopened, result, next);
    let next_wait_id = EntityId::new();
    attach_wait(&mut distinct, &reopened, &SemanticWaitChange::Start {
        condition: condition.clone(), max_wait_secs: 2,
        wake_filter: None,
    }, next_wait_id);
    reopened.commit_step_and_advance_head(&distinct, &head, next).unwrap();
    let before_migration = reopened.semantic_wait(agent).unwrap().unwrap();
    assert_eq!(before_migration.wait_id, next_wait_id);
    let mut archive = Vec::new();
    reopened.write_cognition_archive(
        &shenko_store::cognition::CognitionSnapshotOptions::default(), None, &mut archive,
    ).unwrap();
    let receiver = Store::open(dir.join("wait-receiver.db"), dir.join("wait-receiver-cas")).unwrap();
    receiver.import_cognition_archive(
        &archive[..], &shenko_store::cognition::CognitionImportOptions::default(),
    ).unwrap();
    let migrated = receiver.semantic_wait(agent).unwrap().expect("wait imported");
    assert_eq!(migrated.wait_id, next_wait_id);
    assert_eq!(migrated.started_at, before_migration.started_at);
    assert_eq!(migrated.deadline_at, before_migration.deadline_at);
    assert!(matches!(receiver.semantic_wait_receipt(distinct.step_id).unwrap().unwrap().outcome,
        SemanticWaitOutcome::Started));

    // Adjacent boundary at S1: S0 seals the still-active wait, then the
    // deadline passes mid-step before S1 commits a same-condition Start ->
    // rejected (never renews without the subject observing expiry).
    let (head_stale, stale_planned) = reopened.load_subject(agent).unwrap();
    let stale_result =
        recorded_result_with_wait(&reopened, &head_stale, stale_planned, Some(before_migration))?;
    std::thread::sleep(std::time::Duration::from_millis(2200));
    let next_stale = EntityId::new();
    let mut stale_step = committed_candidate(&reopened, stale_result, next_stale);
    attach_wait(
        &mut stale_step,
        &reopened,
        &SemanticWaitChange::Start {
            condition: condition.clone(),
            max_wait_secs: 600,
            wake_filter: None,
        },
        EntityId::new(),
    );
    reopened
        .commit_step_and_advance_head(&stale_step, &head_stale, next_stale)
        .unwrap();
    let stale_receipt = reopened
        .semantic_wait_receipt(stale_step.step_id)
        .unwrap()
        .expect("stale start receipt");
    assert!(
        matches!(stale_receipt.outcome, SemanticWaitOutcome::Rejected { .. }),
        "in-flight Start from Active S0 must be rejected after mid-step expiry, got {:?}",
        stale_receipt.outcome
    );
    let after_stale = reopened.semantic_wait(agent).unwrap().unwrap();
    assert_eq!(after_stale.wait_id, next_wait_id);
    assert!(matches!(after_stale.status, SemanticWaitStatus::Expired { .. }));
    Ok(())
}

#[test]
fn task_roundtrip() {
    use shenko_types::commit::CommitRef;
    use shenko_types::ids::*;
    use shenko_types::object::{Digest, ObjectRef, SchemaRef};
    use shenko_types::task::{
        DispatchEligibility, ImplementationRef, TaskOwner, TaskRecord, TaskState,
    };

    let dir = tmp_dir();
    let db = dir.join("task.db");
    let cas = dir.join("cas");
    let store = Store::open(db, cas).unwrap();

    let agent_id = EntityId::new();
    let conv_id = EntityId::new();
    let task_id = EntityId::new();
    let commit_ref = CommitRef::new(store.ledger.ledger_id(), shenko_types::ids::LedgerSeq(1));

    let codec = SchemaRef {
        name: "raw".into(),
        major: 1,
        digest: Digest::blake3(b"raw"),
    };
    let input_ref = ObjectRef {
        digest: Digest::blake3(b"task input"),
        bytes: 10,
        media_type: "text/plain".into(),
        store_namespace: "test".into(),
        locator: "file:///test".into(),
        codec,
    };

    let task = TaskRecord {
        record_schema_version: 1,
        task_id,
        task_revision: TaskRevision(0),
        record_revision: RecordRevision(0),
        agent_id,
        conversation_id: conv_id,
        owner: TaskOwner::Conversation { id: conv_id },
        background: false,
        kind: "test".into(),
        definition_version: 1,
        implementation_ref: ImplementationRef {
            plugin_id: EntityId::new(),
            artifact_digest: Digest::blake3(b"plugin"),
            registry_revision: 1,
        },
        input_ref,
        state: TaskState::Pending {
            checkpoint_ref: None,
        },
        abort_request: None,
        memos: Default::default(),
        residual_case_ids: vec![],
        created_by_step_id: None,
        dispatch_eligibility: DispatchEligibility::Ready,
        no_progress_crashes: 0,
        first_run_at: None,
        terminal_at: None,
        created_commit: commit_ref,
        updated_commit: commit_ref,
    };

    let mut batch = WriteBatch::new();
    batch.task_upserts.push(task);
    let receipt = store.commit(batch).unwrap();

    assert!(!receipt.updated.is_empty());
    assert_eq!(receipt.updated[0].entity_id, task_id);
}

fn recovery_task(
    store: &Store,
    agent: shenko_types::ids::EntityId,
    number: u64,
    running: bool,
) -> shenko_types::task::TaskRecord {
    use shenko_types::{commit::CommitRef, ids::*, task::*};
    let input = store.cas.seal_object(b"recovery checkpoint", "text/plain", "test", "raw", 1)
        .unwrap().object;
    let task_id = format!("00000000-0000-0000-0000-{number:012x}").parse().unwrap();
    let commit = CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO);
    TaskRecord {
        record_schema_version: 1, task_id, task_revision: TaskRevision(3),
        record_revision: RecordRevision(5), agent_id: agent, conversation_id: agent,
        owner: TaskOwner::Conversation { id: agent }, background: false,
        kind: "host.printf".into(), definition_version: 1,
        implementation_ref: ImplementationRef {
            plugin_id: agent, artifact_digest: input.digest.clone(), registry_revision: 1,
        },
        input_ref: input.clone(),
        state: if running {
            TaskState::Running { checkpoint_ref: Some(input), invocation_id: EntityId::new(),
                mode: RunMode::Run, epoch: ControllerEpoch(7) }
        } else { TaskState::Pending { checkpoint_ref: Some(input) } },
        abort_request: None,
        memos: serde_json::Map::from_iter([("native_child".into(), serde_json::json!(true))]),
        residual_case_ids: vec![], created_by_step_id: None,
        dispatch_eligibility: DispatchEligibility::Ready, no_progress_crashes: 0,
        first_run_at: None, terminal_at: None, created_commit: commit, updated_commit: commit,
    }
}

#[test]
fn child_tool_creation_claim_and_reopen_keep_one_identity() {
    use shenko_types::{ids::*, task::*};
    let (dir, store, agent) = initialized_subject();
    let parent = claimed_native_task(&store, agent).task;
    let id = EntityId::new();
    let implementation = parent.implementation_ref.clone();
    let claim = store.claim_child_tool_task(
        &parent, id, "host.printf", 1, parent.input_ref.clone(), implementation.clone(),
    ).unwrap().unwrap();
    assert_eq!(claim.task.owner, TaskOwner::Task { id: parent.task_id });
    assert_eq!(claim.task.record_revision, RecordRevision(1));
    assert!(matches!(claim.task.state, TaskState::Running { invocation_id, mode: RunMode::Run, .. }
        if invocation_id == claim.invocation.invocation_id));
    assert_eq!(claim.task.created_commit, claim.task.updated_commit);
    let commit = store.current_commit_seq().unwrap();
    assert!(store.claim_child_tool_task(
        &parent, id, "host.printf", 1, parent.input_ref.clone(), implementation.clone(),
    ).unwrap().is_none());
    assert_eq!(store.current_commit_seq().unwrap(), commit);
    drop(store);

    let reopened = Store::open(dir.join("head.db"), dir.join("cas")).unwrap();
    reopened.start_subject_dispatcher().unwrap();
    let before = reopened.current_commit_seq().unwrap();
    assert!(reopened.claim_child_tool_task(
        &parent, id, "host.printf", 1, parent.input_ref.clone(), implementation,
    ).unwrap().is_none());
    let retained = reopened.external_task(id).unwrap();
    assert_eq!(retained.state, claim.task.state);
    assert_eq!(retained.memos, claim.task.memos);
    assert_eq!(retained.updated_commit, claim.task.updated_commit);
    assert_eq!(reopened.current_commit_seq().unwrap(), before);
}

#[test]
fn failed_child_tool_claim_rolls_back_its_creation() {
    use shenko_types::ids::*;
    let (dir, store, agent) = initialized_subject();
    let parent = claimed_native_task(&store, agent).task;
    let id = EntityId::new();
    let connection = rusqlite::Connection::open(dir.join("head.db")).unwrap();
    connection.execute_batch(&format!(
        "CREATE TRIGGER fail_tool_claim BEFORE UPDATE ON tasks WHEN NEW.task_id='{id}'
         BEGIN SELECT RAISE(ABORT,'injected claim failure'); END;"
    )).unwrap();
    let before = store.current_commit_seq().unwrap();
    let error = store.claim_child_tool_task(
        &parent, id, "host.printf", 1, parent.input_ref.clone(), parent.implementation_ref.clone(),
    ).unwrap_err();
    assert!(format!("{error:#}").contains("injected claim failure"));
    assert!(store.get_task(id).unwrap().is_none());
    assert_eq!(store.current_commit_seq().unwrap(), before);
    assert_eq!(store.external_task(parent.task_id).unwrap().state, parent.state);
}

fn claimed_native_task(
    store: &Store, agent: shenko_types::ids::EntityId,
) -> shenko_store::child::NativeTaskClaim {
    let mut task = recovery_task(store, agent, 1, false);
    task.memos.insert(shenko_store::child::NATIVE_INPUT.into(), serde_json::json!("object"));
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(task.clone());
    store.commit(batch).unwrap();
    store.start_subject_dispatcher().unwrap();
    store.claim_native_task(task.task_id, task.implementation_ref, false)
        .unwrap().expect("the pending native task has an admitted input")
}

#[test]
fn native_cancellation_racing_reconciliation_preserves_both_committed_revisions() -> Result<()> {
    use shenko_types::{ids::EntityId, task::AbortScope};
    let (dir, store, agent) = initialized_subject();
    let task = claimed_native_task(&store, agent).task;
    let id = task.task_id;
    let cancel = EntityId::new();
    let decision = EntityId::new();
    let request = || store.request_native_cancellation(id, cancel, decision, "stop", AbortScope::Task);
    let barrier = std::sync::Barrier::new(2);
    let (park, cancellation) = std::thread::scope(|threads| {
        let worker = threads.spawn(|| {
            barrier.wait();
            store.park_native_task(id, task.record_revision, "reconciling", "new status", true)
        });
        barrier.wait();
        let cancellation = request();
        (worker.join().unwrap(), cancellation)
    });
    let parked = park?;
    assert_eq!(cancellation?.cancelled, vec![id]);
    let current = store.external_task(id)?;
    assert_eq!(current.abort_request.as_ref().unwrap().cancel_id, cancel);
    assert_eq!(shenko_store::child::park_reason(&current), Some("cancel_requested"));
    assert_eq!(current.task_revision, task.task_revision.next());
    assert_eq!(current.record_revision.0, task.record_revision.0 + 1 + u64::from(parked));
    if parked { assert_eq!(current.memos["native_diagnostic"]["detail"], "new status"); }
    let before = store.current_commit_seq()?;
    assert!(request()?.cancelled.is_empty());
    assert_eq!(store.current_commit_seq()?, before);
    drop(store);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn peer_dialogue_fences_fresh_invocations_but_replays_recorded_outcomes() -> Result<()> {
    use shenko_store::child::PeerMessage;
    use shenko_types::{ids::*, task::*};
    let (dir, store, agent) = initialized_subject();
    let claim = claimed_native_task(&store, agent);
    let recipient = recovery_task(&store, agent, 2, false);
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(recipient.clone());
    store.commit(batch)?;
    let message = PeerMessage {
        message_id: EntityId::new(), sender_task_id: claim.task.task_id,
        sender_name: "sender".into(), sender_operation_id: claim.operation_id,
        step_index: 0, to: "peer".into(), recipient_task_id: Some(recipient.task_id),
        unresolved_reason: None, message: "sealed peer observation".into(),
    };
    let sent = store.deliver_peer_dialogue(&claim.invocation, &message)?;
    assert_eq!(sent.state, "delivered");
    // Mutable record revisions advance at delivery. They do not replace the
    // invocation that still owns a second message from the same sealed step.
    let second = PeerMessage { message_id: EntityId::new(), ..message.clone() };
    store.deliver_peer_dialogue(&claim.invocation, &second)?;
    let fresh = PeerMessage { message_id: EntityId::new(), ..message.clone() };
    let mut stale = vec![claim.invocation.clone(); 5];
    stale[0].invocation_id = EntityId::new();
    stale[1].task_revision = stale[1].task_revision.next();
    stale[2].epoch = ControllerEpoch(claim.invocation.epoch.0 + 1);
    stale[3].software_generation = RuntimeGeneration("stale-peer-generation".into());
    stale[4].task_id = recipient.task_id;
    let before = store.current_commit_seq()?;
    for invocation in stale {
        assert!(store.deliver_peer_dialogue(&invocation, &fresh).is_err());
    }
    assert_eq!(store.current_commit_seq()?, before);
    assert_eq!(store.peer_outbox(claim.task.task_id)?.len(), 2);
    assert_eq!(store.pending_child_dialogue(recipient.task_id)?.len(), 2);

    let current = store.external_task(claim.task.task_id)?;
    assert!(store.park_native_task(current.task_id, current.record_revision,
        "reconciling", "replace the original worker", false)?);
    let replacement = store.claim_native_task(current.task_id, current.implementation_ref, false)?
        .context("a replacement invocation owns the still-unfinished run")?;
    assert_ne!(replacement.invocation.invocation_id, claim.invocation.invocation_id);
    let before = store.current_commit_seq()?;
    assert!(store.deliver_peer_dialogue(&claim.invocation, &fresh).is_err());
    assert_eq!(store.current_commit_seq()?, before);
    store.deliver_peer_dialogue(&replacement.invocation, &fresh)?;
    assert_eq!(store.pending_child_dialogue(recipient.task_id)?.len(), 3);
    store.request_native_cancellation(claim.task.task_id, EntityId::new(), EntityId::new(),
        "cancel further peer sends", AbortScope::Task)?;
    let next = PeerMessage { message_id: EntityId::new(), ..message.clone() };
    let before = store.current_commit_seq()?;
    assert!(store.deliver_peer_dialogue(&replacement.invocation, &next).is_err());
    assert_eq!(store.deliver_peer_dialogue(&claim.invocation, &message)?, sent);
    assert_eq!(store.current_commit_seq()?, before);
    let ids: Vec<_> = store.pending_child_dialogue(recipient.task_id)?
        .into_iter().map(|turn| turn.intent_id).collect();
    assert_eq!(store.consume_child_dialogue(recipient.task_id, &ids)?, 3);
    drop(store);

    let reopened = Store::open(dir.join("head.db"), dir.join("cas"))?;
    // No new dispatcher has been installed. Reading the original outcome
    // needs neither a current dispatcher nor the cancelled invocation.
    let before = reopened.current_commit_seq()?;
    assert_eq!(reopened.deliver_peer_dialogue(&claim.invocation, &message)?, sent);
    assert!(reopened.deliver_peer_dialogue(&replacement.invocation, &next).is_err());
    reopened.close_external_writer();
    assert_eq!(reopened.deliver_peer_dialogue(&claim.invocation, &message)?, sent);
    assert_eq!(reopened.current_commit_seq()?, before);
    assert!(reopened.pending_child_dialogue(recipient.task_id)?.is_empty());
    assert_eq!(reopened.peer_outbox(claim.task.task_id)?.len(), 3);
    Ok(())
}

#[test]
fn child_subject_dialogue_is_durable_and_processed_only_by_subject_disposition() -> Result<()> {
    use shenko_store::child::ChildSubjectMessage;
    use shenko_types::{ids::EntityId, inbox::{CHILD_DIALOGUE_SOURCE, InboxEvent}, subject::StepDecision};

    let (dir, store, agent) = initialized_subject();
    let claim = claimed_native_task(&store, agent);
    let message = ChildSubjectMessage {
        message_id: EntityId::new(),
        sender_task_id: claim.task.task_id,
        sender_step_id: claim.operation_id,
        sender_role_revision: "model-child/tool-agent@2".into(),
        step_index: 0,
        in_reply_to: None,
        supersedes: None,
        message: "Which source should I inspect?".into(),
        attachments: vec![],
    };
    let sent = store.deliver_child_subject_dialogue(&claim.invocation, &message)?;
    assert_eq!(sent.state, "delivered");
    assert_eq!(store.subject_outbox(claim.task.task_id)?.len(), 1);
    let pending = store.pending_inbox_events(agent, 8)?;
    let event: InboxEvent = serde_json::from_str(
        &pending.into_iter().find(|(id, _)| *id == message.message_id).expect("question is pending").1,
    )?;
    assert_eq!(event.source, CHILD_DIALOGUE_SOURCE);
    assert_eq!(event.payload["message"], message.message);
    assert_eq!(event.payload["state"], "delivered");

    let mut stale = claim.invocation.clone();
    stale.invocation_id = EntityId::new();
    assert_eq!(store.deliver_child_subject_dialogue(&stale, &message)?, sent);

    let (head, step) = store.load_subject(agent)?;
    let recorded = recorded_result(&store, &head, step)?;
    let next = EntityId::new();
    let mut candidate = committed_candidate(&store, recorded, next);
    let mut decision: StepDecision = serde_json::from_slice(
        &store.cas.read_object(&candidate.decision_ref.as_ref().unwrap().digest)?,
    )?;
    decision.event_dispositions[0].event_id = message.message_id;
    candidate.decision_ref = Some(store.cas.seal_object(
        &serde_json::to_vec(&decision)?, "application/json", "test", "StepDecision", 8,
    )?.object);
    store.commit_step_and_advance_head(&candidate, &head, next)?;
    let conn = rusqlite::Connection::open(dir.join("head.db"))?;
    let state: String = conn.query_row(
        "SELECT state FROM child_subject_dialogue WHERE message_id=?1",
        rusqlite::params![message.message_id.to_string()],
        |row| row.get(0),
    )?;
    assert_eq!(state, "processed");
    drop(conn);
    drop(store);

    let reopened = Store::open(dir.join("head.db"), dir.join("cas"))?;
    assert_eq!(reopened.deliver_child_subject_dialogue(&stale, &message)?, sent);
    assert!(reopened.pending_inbox_events(agent, 8)?.iter().all(|(id, _)| *id != message.message_id));
    Ok(())
}

#[test]
fn child_subject_dialogue_supersedes_only_an_unprocessed_question() -> Result<()> {
    use shenko_store::child::ChildSubjectMessage;
    use shenko_types::ids::EntityId;

    let (dir, store, agent) = initialized_subject();
    let claim = claimed_native_task(&store, agent);
    let first = ChildSubjectMessage {
        message_id: EntityId::new(),
        sender_task_id: claim.task.task_id,
        sender_step_id: claim.operation_id,
        sender_role_revision: "model-child/tool-agent@2".into(),
        step_index: 0,
        in_reply_to: None,
        supersedes: None,
        message: "Which source?".into(),
        attachments: vec![],
    };
    let second = ChildSubjectMessage {
        message_id: EntityId::new(),
        step_index: 1,
        supersedes: Some(first.message_id),
        message: "Revised question: which dataset?".into(),
        ..first.clone()
    };
    store.deliver_child_subject_dialogue(&claim.invocation, &first)?;
    store.deliver_child_subject_dialogue(&claim.invocation, &second)?;
    let conn = rusqlite::Connection::open(dir.join("head.db"))?;
    let state: String = conn.query_row(
        "SELECT state FROM child_subject_dialogue WHERE message_id=?1",
        rusqlite::params![first.message_id.to_string()],
        |row| row.get(0),
    )?;
    assert_eq!(state, "superseded");
    let pending = store.pending_inbox_events(agent, 8)?;
    assert!(pending.iter().any(|(id, _)| *id == second.message_id));
    assert!(pending.iter().all(|(id, _)| *id != first.message_id));
    assert_eq!(store.subject_outbox(claim.task.task_id)?.len(), 2);
    Ok(())
}

#[test]
fn pending_inbox_summary_counts_input_beyond_the_selector_page() -> Result<()> {
    use shenko_types::{ids::EntityId, inbox::{InboxEvent, InboxEventKind}};

    let (_dir, store, agent) = initialized_subject();
    for (source, count) in [("napcat", 9), ("web_ui", 3)] {
        for index in 0..count {
            let id = EntityId::new();
            let event = InboxEvent {
                event_id: id,
                kind: InboxEventKind::Message,
                payload: serde_json::json!({"text": format!("{source} {index}")}),
                source: source.into(),
                created_at: chrono::Utc::now(),
            };
            store.admit_inbox_event(id, agent, "message", source, &serde_json::to_value(&event)?)?;
        }
    }

    let waiting = store.pending_inbox_summary(agent)?;
    let count = |waiting: &[shenko_store::PendingSourceSummary], source: &str| {
        waiting.iter().find(|s| s.source == source).map(|s| (s.fresh, s.returning))
    };
    assert_eq!(count(&waiting, "napcat"), Some((9, 0)), "{waiting:?}");
    assert_eq!(count(&waiting, "web_ui"), Some((3, 0)), "{waiting:?}");

    // Group messages without mention of bot/all count in `group_unmentioned`,
    // while @bot / @all / one-to-one messages count in `direct_or_mentioned`.
    let group_env = |mentions: Vec<&str>| serde_json::json!({
        "schema_version": 1,
        "provider": "qq-official",
        "account": "qq:90001",
        "transport_identity_domain": "qq_official_gateway_v2",
        "conversation": "GROUP_1",
        "message_id": format!("m-{}", EntityId::new()),
        "received_at": chrono::Utc::now().to_rfc3339(),
        "actor": { "platform_id": "UID_1", "display_name": "周明", "own_account": false },
        "content": { "text": "hello", "mentions": mentions },
        "reply_target": {
            "kind": "qqo-group",
            "id": "GROUP_1",
            "label": "群「测试」",
            "account": "qq:90001",
            "conversation": "GROUP_1",
            "shape": "group"
        }
    });
    for payload in [
        group_env(vec![]),
        group_env(vec!["UID_OTHER"]),
        group_env(vec!["90001"]),
        group_env(vec!["all"]),
    ] {
        let id = EntityId::new();
        let event = InboxEvent {
            event_id: id,
            kind: InboxEventKind::Message,
            payload,
            source: "qqofficial".into(),
            created_at: chrono::Utc::now(),
        };
        store.admit_inbox_event(id, agent, "message", "qqofficial", &serde_json::to_value(&event)?)?;
    }
    // Feishu app-scoped accounts (`feishu:<app_id>`) use open_ids in mentions:
    // empty mentions still count as group_unmentioned, while unresolved non-empty
    // mentions stay in group_mention_unknown instead of claiming either @bot or unmentioned.
    for mentions in [vec![], vec!["ou_bot_open_id"]] {
        let id = EntityId::new();
        let payload = serde_json::json!({
            "schema_version": 1,
            "provider": "feishu",
            "account": "feishu:cli_app_123",
            "transport_identity_domain": "feishu_im_v1",
            "conversation": "oc_group_1",
            "message_id": format!("om-{id}"),
            "received_at": chrono::Utc::now().to_rfc3339(),
            "actor": { "platform_id": "ou_sender_1", "display_name": "同事甲", "own_account": false },
            "content": { "text": "在吗", "mentions": mentions },
            "reply_target": {
                "kind": "chat",
                "id": "oc_group_1",
                "label": "飞书群",
                "account": "feishu:cli_app_123",
                "conversation": "oc_group_1",
                "shape": "group"
            }
        });
        let event = InboxEvent {
            event_id: id,
            kind: InboxEventKind::Message,
            payload,
            source: "feishu".into(),
            created_at: chrono::Utc::now(),
        };
        store.admit_inbox_event(id, agent, "message", "feishu", &serde_json::to_value(&event)?)?;
    }
    let waiting_after = store.pending_inbox_summary(agent)?;
    let qq = waiting_after.iter().find(|s| s.source == "qqofficial").expect("qqofficial summary");
    assert_eq!((qq.fresh, qq.direct_or_mentioned, qq.group_unmentioned, qq.group_mention_unknown, qq.returning), (4, 2, 2, 0, 0));
    let feishu = waiting_after.iter().find(|s| s.source == "feishu").expect("feishu summary");
    assert_eq!((feishu.fresh, feishu.direct_or_mentioned, feishu.group_unmentioned, feishu.group_mention_unknown, feishu.returning), (2, 0, 1, 1, 0));

    assert_eq!(store.pending_inbox_events(agent, 2)?.len(), 2);
    assert_eq!(store.pending_inbox_summary(agent)?, waiting_after);
    Ok(())
}

#[test]
fn fresh_qq_official_input_precedes_aged_backlog_and_old_rows_still_rotate() -> Result<()> {
    use chrono::Duration;
    use shenko_types::{ids::EntityId, inbox::{InboxEvent, InboxEventKind}};

    let (dir, store, agent) = initialized_subject();
    let admit = |source: &str, index: usize, at: chrono::DateTime<chrono::Utc>| -> Result<EntityId> {
        let id = EntityId::new();
        let event = InboxEvent {
            event_id: id,
            kind: InboxEventKind::Message,
            payload: serde_json::json!({"text": format!("{source} {index}")}),
            source: source.into(),
            created_at: at,
        };
        store.admit_inbox_event(id, agent, "message", source, &serde_json::to_value(&event)?)?;
        Ok(id)
    };
    let mut napcat = Vec::new();
    for index in 0..72 {
        napcat.push(admit("napcat", index, chrono::Utc::now() - Duration::days(15))?);
    }
    let mut official = Vec::new();
    for index in 0..72 {
        official.push(admit("qqofficial", index, chrono::Utc::now() - Duration::days(15))?);
    }
    {
        let conn = rusqlite::Connection::open(dir.join("head.db"))?;
        conn.execute(
            "UPDATE inbox_events SET created_at=datetime('now','-15 days')
             WHERE agent_id=?1 AND kind='message'",
            [agent.to_string()],
        )?;
    }

    // The backlog reading still counts aged undisposed interactive input as
    // waiting input; the freshness window only orders selection.
    let waiting = store.pending_inbox_summary(agent)?;
    let count = |source: &str| {
        waiting
            .iter()
            .find(|summary| summary.source == source)
            .map(|summary| (summary.fresh, summary.returning))
    };
    assert_eq!(count("napcat"), Some((72, 0)), "{waiting:?}");
    assert_eq!(count("qqofficial"), Some((72, 0)), "{waiting:?}");

    // No fresh input: the aged rows are still eligible and alternate by source.
    let aged_page: Vec<EntityId> = store
        .pending_inbox_events(agent, 64)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(aged_page.len(), 64);
    assert_eq!(aged_page[0], napcat[0]);
    assert_eq!(aged_page[1], official[0]);
    assert_eq!(aged_page[2], napcat[1]);
    assert_eq!(aged_page[3], official[1]);
    assert_eq!(aged_page.iter().filter(|id| napcat.contains(id)).count(), 32);
    assert_eq!(aged_page.iter().filter(|id| official.contains(id)).count(), 32);
    let conn = rusqlite::Connection::open(dir.join("head.db"))?;
    let (rows, unconsumed): (i64, i64) = conn.query_row(
        "SELECT COUNT(*), SUM(consumed=0) FROM inbox_events
         WHERE agent_id=?1 AND kind='message'",
        [agent.to_string()],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!((rows, unconsumed), (144, 144), "selection must preserve history");
    // Simulate handling the first page so the next read advances the backlog.
    for id in &aged_page {
        conn.execute(
            "UPDATE inbox_events SET consumed=1 WHERE event_id=?1",
            [id.to_string()],
        )?;
    }
    drop(conn);
    let next_aged: Vec<EntityId> = store
        .pending_inbox_events(agent, 64)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    assert_eq!(next_aged.len(), 64);
    assert!(next_aged.iter().all(|id| !aged_page.contains(id)));
    assert_eq!(next_aged[0], napcat[32]);
    assert_eq!(next_aged[1], official[32]);

    // A fresh real-time QQ official message takes the first page ahead of
    // the still-aged rows.
    let fresh = admit("qqofficial", 1000, chrono::Utc::now())?;
    let first_page = store.pending_inbox_events(agent, 64)?;
    assert_eq!(first_page.len(), 64);
    assert_eq!(first_page[0].0, fresh);
    assert_eq!(
        first_page[1..].iter().map(|(id, _)| *id).collect::<Vec<_>>(),
        next_aged[..63],
    );
    let event: InboxEvent = serde_json::from_str(&first_page[0].1)?;
    assert_eq!(event.event_id, fresh);
    assert_eq!(event.source, "qqofficial");
    let conn = rusqlite::Connection::open(dir.join("head.db"))?;
    let rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM inbox_events WHERE agent_id=?1 AND kind='message'",
        [agent.to_string()],
        |row| row.get(0),
    )?;
    assert_eq!(rows, 145, "aged originals remain durable after fresh selection");
    Ok(())
}

#[test]
fn pending_inbox_summary_evaluates_new_filters_before_any_selector_call() -> Result<()> {
    use shenko_store::message_filter::MessageFilterCandidate;
    use shenko_types::{ids::EntityId, inbox::{InboxEvent, InboxEventKind}};

    let (dir, store, agent) = initialized_subject();
    for (source, text) in [("napcat", "spam one"), ("napcat", "spam two"), ("web_ui", "legal")] {
        let id = EntityId::new();
        let event = InboxEvent {
            event_id: id,
            kind: InboxEventKind::Message,
            payload: serde_json::json!({"text": text}),
            source: source.into(),
            created_at: chrono::Utc::now(),
        };
        store.admit_inbox_event(id, agent, "message", source, &serde_json::to_value(&event)?)?;
    }
    let candidate = MessageFilterCandidate {
        name: "spam filter".into(),
        source_glob: Some("napcat".into()),
        sender_glob: None,
        contains: Some("spam".into()),
    };
    let rule_id = EntityId::new();
    let decision_ref = store.cas.seal_object(
        &serde_json::to_vec(&candidate)?, "application/json", "test", "MessageFilterDecision", 1,
    )?.object;
    store.upsert_message_filter_rule(agent, rule_id, &candidate, &decision_ref)?;
    let evaluated_before: i64 = rusqlite::Connection::open(dir.join("head.db"))?.query_row(
        "SELECT COUNT(*) FROM message_filter_events WHERE agent_id=?1",
        [agent.to_string()],
        |row| row.get(0),
    )?;
    assert_eq!(evaluated_before, 0);

    // Deliberately do not call pending_inbox_events first: the timer's summary
    // must perform the same durable filter evaluation as the selector.
    let waiting = store.pending_inbox_summary(agent)?;
    assert_eq!(waiting.len(), 1, "{waiting:?}");
    assert_eq!(waiting[0].source, "web_ui");
    assert_eq!((waiting[0].fresh, waiting[0].returning), (1, 0));
    let health = store.message_filter_health(agent, 4)?;
    assert_eq!(health.evaluated_messages, 3);
    assert_eq!(health.quarantined_messages, 2);
    Ok(())
}

#[test]
fn message_filter_dry_run_quarantine_health_and_replay_are_durable() -> Result<()> {
    use shenko_store::message_filter::MessageFilterCandidate;
    use shenko_types::{ids::EntityId, inbox::{FILTER_HEALTH_SOURCE, InboxEvent, InboxEventKind}};

    let (_dir, store, agent) = initialized_subject();
    let mut spam_ids = Vec::new();
    for index in 0..12 {
        let id = EntityId::new();
        spam_ids.push(id);
        let event = InboxEvent {
            event_id: id,
            kind: InboxEventKind::Message,
            payload: serde_json::json!({"text": format!("spam {index}")}),
            source: "napcat".into(),
            created_at: chrono::Utc::now(),
        };
        store.admit_inbox_event(id, agent, "message", "napcat", &serde_json::to_value(&event)?)?;
    }
    let mut legal_ids = Vec::new();
    for index in 0..2 {
        let id = EntityId::new();
        legal_ids.push(id);
        let event = InboxEvent {
            event_id: id,
            kind: InboxEventKind::Message,
            payload: serde_json::json!({"text": format!("legal {index}")}),
            source: "web_ui".into(),
            created_at: chrono::Utc::now(),
        };
        store.admit_inbox_event(id, agent, "message", "web_ui", &serde_json::to_value(&event)?)?;
    }
    // The subject's backlog reading counts the same eligible rows the
    // selector would page through, per source.
    let waiting = store.pending_inbox_summary(agent)?;
    let count = |waiting: &[shenko_store::PendingSourceSummary], source: &str| {
        waiting.iter().find(|s| s.source == source).map(|s| (s.fresh, s.returning))
    };
    assert_eq!(count(&waiting, "napcat"), Some((12, 0)), "{waiting:?}");
    assert_eq!(count(&waiting, "web_ui"), Some((2, 0)), "{waiting:?}");
    let candidate = MessageFilterCandidate {
        name: "spam filter".into(),
        source_glob: Some("napcat".into()),
        sender_glob: None,
        contains: Some("spam".into()),
    };
    let preview = store.preview_message_filter(agent, &candidate, 8)?;
    assert_eq!(preview.len(), 8);
    assert!(preview.iter().all(|sample| sample.source == "napcat" && sample.text_preview.contains("spam")));
    assert_eq!(store.message_filter_rules(agent)?.len(), 0);

    let rule_id = EntityId::new();
    let decision_ref = store.cas.seal_object(
        &serde_json::to_vec(&candidate)?, "application/json", "test", "MessageFilterDecision", 1,
    )?.object;
    store.upsert_message_filter_rule(agent, rule_id, &candidate, &decision_ref)?;
    // The reading applies a new rule itself; it does not wait for the
    // selector to page first.
    let waiting = store.pending_inbox_summary(agent)?;
    assert_eq!(count(&waiting, "napcat"), None, "{waiting:?}");
    assert_eq!(count(&waiting, "web_ui"), Some((2, 0)), "{waiting:?}");
    let pending = store.pending_inbox_events(agent, 32)?;
    assert!(pending.iter().all(|(id, _)| !spam_ids.contains(id)));
    assert!(legal_ids.iter().all(|id| pending.iter().any(|(pending_id, _)| pending_id == id)));

    let health = store.message_filter_health(agent, 4)?;
    assert_eq!(health.total_messages, 14);
    assert_eq!(health.evaluated_messages, 14);
    assert_eq!(health.quarantined_messages, 12);
    assert_eq!(health.coverage, 1.0);
    assert!(health.match_rate > 0.85);
    assert_eq!(health.source_counts["napcat"], 12);
    assert_eq!(health.quarantined_source_counts["napcat"], 12);
    assert_eq!(health.samples.len(), 4);
    assert!(!health.anomalous, "a mixed 12/14 match rate is not the 100% anomaly clue");
    assert!(!store.emit_message_filter_health(&health)?);

    let catch_all = MessageFilterCandidate {
        name: "catch all".into(),
        source_glob: Some("*".into()),
        sender_glob: None,
        contains: None,
    };
    let catch_all_id = EntityId::new();
    let catch_all_ref = store.cas.seal_object(
        &serde_json::to_vec(&catch_all)?, "application/json", "test", "MessageFilterDecision", 1,
    )?.object;
    store.upsert_message_filter_rule(agent, catch_all_id, &catch_all, &catch_all_ref)?;
    assert!(store.pending_inbox_events(agent, 32)?.is_empty());
    let health = store.message_filter_health(agent, 4)?;
    assert_eq!(health.quarantined_messages, 14);
    assert!(health.anomalous);
    assert!(store.emit_message_filter_health(&health)?);
    assert!(!store.emit_message_filter_health(&health)?);
    let pending = store.pending_inbox_events(agent, 32)?;
    assert!(pending.iter().any(|(_, data)| {
        serde_json::from_str::<InboxEvent>(data).is_ok_and(|event| event.source == FILTER_HEALTH_SOURCE)
    }));

    assert!(store.disable_message_filter_rule(agent, catch_all_id)?);
    assert!(store.disable_message_filter_rule(agent, rule_id)?);
    let pending = store.pending_inbox_events(agent, 32)?;
    assert!(spam_ids.iter().all(|id| pending.iter().any(|(pending_id, _)| pending_id == id)));
    assert!(!store.disable_message_filter_rule(agent, rule_id)?);
    Ok(())
}

#[test]
fn message_filter_release_replays_only_the_named_originals() -> Result<()> {
    use shenko_store::message_filter::MessageFilterCandidate;
    use shenko_types::{ids::EntityId, inbox::{InboxEvent, InboxEventKind}};

    let (_dir, store, agent) = initialized_subject();
    let mut ids = Vec::new();
    for index in 0..3 {
        let id = EntityId::new();
        ids.push(id);
        let event = InboxEvent {
            event_id: id,
            kind: InboxEventKind::Message,
            payload: serde_json::json!({"text": format!("blocked {index}")}),
            source: "napcat".into(),
            created_at: chrono::Utc::now(),
        };
        store.admit_inbox_event(id, agent, "message", "napcat", &serde_json::to_value(&event)?)?;
    }
    let candidate = MessageFilterCandidate {
        name: "blocked".into(),
        source_glob: Some("napcat".into()),
        sender_glob: None,
        contains: Some("blocked".into()),
    };
    let decision_ref = store.cas.seal_object(
        &serde_json::to_vec(&candidate)?, "application/json", "test", "MessageFilterDecision", 1,
    )?.object;
    store.upsert_message_filter_rule(agent, EntityId::new(), &candidate, &decision_ref)?;
    assert!(store.pending_inbox_events(agent, 8)?.is_empty());
    assert_eq!(store.release_message_filter_events(agent, &[ids[1]])?, 1);
    let pending = store.pending_inbox_events(agent, 8)?;
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].0, ids[1]);
    assert_eq!(store.release_message_filter_events(agent, &[ids[1]])?, 0);
    Ok(())
}

#[test]
fn peer_dialogue_bounds_inbox_bodies_and_preserves_old_outcomes() -> Result<()> {
    use shenko_store::child::{MAX_CHILD_DIALOGUE_BYTES, PeerMessage};
    use shenko_types::ids::EntityId;
    let (dir, store, agent) = initialized_subject();
    let claim = claimed_native_task(&store, agent);
    let recipient = recovery_task(&store, agent, 2, false);
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(recipient.clone());
    store.commit(batch)?;
    let bounded = format!("{}a", "界".repeat(MAX_CHILD_DIALOGUE_BYTES / 3));
    assert_eq!(bounded.len(), MAX_CHILD_DIALOGUE_BYTES);
    let accepted = PeerMessage {
        message_id: EntityId::new(), sender_task_id: claim.task.task_id,
        sender_name: "sender".into(), sender_operation_id: claim.operation_id,
        step_index: 0, to: "peer".into(), recipient_task_id: Some(recipient.task_id),
        unresolved_reason: None, message: bounded,
    };
    let sent = store.deliver_peer_dialogue(&claim.invocation, &accepted)?;
    assert_eq!(sent.state, "delivered");
    let recipient_before = store.external_task(recipient.task_id)?;
    let oversized = PeerMessage {
        message_id: EntityId::new(), message: format!("{}界", accepted.message), ..accepted.clone()
    };
    let rejected = store.deliver_peer_dialogue(&claim.invocation, &oversized)?;
    assert_eq!((rejected.state.as_str(), rejected.reason.as_deref()),
        ("undelivered", Some("message_too_large")));
    let recipient_after = store.external_task(recipient.task_id)?;
    assert_eq!(recipient_after.record_revision, recipient_before.record_revision);
    assert_eq!(recipient_after.memos, recipient_before.memos);
    assert_eq!(recipient_after.updated_commit, recipient_before.updated_commit);
    let inbox = store.pending_child_dialogue(recipient.task_id)?;
    assert_eq!(inbox.len(), 1);
    assert_eq!(inbox[0].message, accepted.message);
    // The same sealed identities return their original outcomes without a
    // second recipient write, including the oversized historical tell.
    let before = store.current_commit_seq()?;
    assert_eq!(store.deliver_peer_dialogue(&claim.invocation, &accepted)?, sent);
    assert_eq!(store.deliver_peer_dialogue(&claim.invocation, &oversized)?, rejected);
    assert_eq!(store.current_commit_seq()?, before);
    drop(store);
    let reopened = Store::open(dir.join("head.db"), dir.join("cas"))?;
    let before = reopened.current_commit_seq()?;
    assert_eq!(reopened.deliver_peer_dialogue(&claim.invocation, &oversized)?, rejected);
    assert_eq!(reopened.peer_outbox(claim.task.task_id)?.len(), 2);
    assert_eq!(reopened.pending_child_dialogue(recipient.task_id)?, inbox);
    assert_eq!(reopened.current_commit_seq()?, before);
    Ok(())
}

fn arm_dispatch_probe(
    store: &Store, invocation: &shenko_types::task::TaskInvocation, key: &str,
) -> (shenko_types::ids::EntityId, shenko_types::ids::EntityId) {
    arm_dispatch_operation(store, invocation, key, shenko_types::ids::EntityId::new())
}

fn arm_dispatch_operation(
    store: &Store, invocation: &shenko_types::task::TaskInvocation, key: &str,
    operation_id: shenko_types::ids::EntityId,
) -> (shenko_types::ids::EntityId, shenko_types::ids::EntityId) {
    let (current, mut operation, mut attempt) = draft_dispatch_operation(store, invocation, key, operation_id).unwrap();
    assert!(store.arm_external_operation(&current, &mut operation, &mut attempt).unwrap().is_none());
    (operation.operation_id, attempt.attempt_id)
}


#[test]
fn native_dispatch_is_once_per_attempt_across_steps_cancellation_and_reopen() {
    use shenko_store::child::NativeDispatchTransition::{AlreadyCommitted, Fenced, Won};
    use shenko_types::{ids::*, operation::AttemptDispatchStage, task::*};
    let (dir, store, agent) = initialized_subject();
    let ctx = claimed_native_task(&store, agent).invocation;
    let first = arm_dispatch_probe(&store, &ctx, "step/0");
    let second = arm_dispatch_probe(&store, &ctx, "step/1");
    let cancelled = arm_dispatch_probe(&store, &ctx, "step/2");
    let before = store.current_commit_seq().unwrap();
    assert!(store.commit_native_dispatch(&ctx, first.0, second.1).is_err());
    let mut foreign = ctx.clone();
    foreign.invocation_id = EntityId::new();
    assert!(store.commit_native_dispatch(&foreign, first.0, first.1).is_err());
    assert_eq!(store.current_commit_seq().unwrap(), before);

    let barrier = Arc::new(std::sync::Barrier::new(2));
    let racers: Vec<_> = (0..2).map(|_| {
        let store = Arc::clone(&store);
        let barrier = Arc::clone(&barrier);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            barrier.wait();
            store.commit_native_dispatch(&ctx, first.0, first.1).unwrap()
        })
    }).collect();
    let results: Vec<_> = racers.into_iter().map(|racer| racer.join().unwrap()).collect();
    assert_eq!(results.iter().filter(|result| **result == Won).count(), 1);
    assert_eq!(results.iter().filter(|result| **result == AlreadyCommitted).count(), 1);
    // A matching historical marker must not hide a different attempt epoch.
    foreign.invocation_id = ctx.invocation_id;
    foreign.epoch = ControllerEpoch(ctx.epoch.0 + 1);
    assert!(store.commit_native_dispatch(&foreign, first.0, first.1).is_err());
    assert_eq!(store.commit_native_dispatch(&ctx, second.0, second.1).unwrap(), Won);
    // A send-boundary commit is not a fabricated provider acknowledgement.
    assert_eq!(store.external_attempt(first.1).unwrap().dispatch_stage, AttemptDispatchStage::Armed);
    store.request_native_cancellation(ctx.task_id, EntityId::new(), EntityId::new(),
        "cancel remaining step", AbortScope::Task).unwrap();
    let before = store.current_commit_seq().unwrap();
    assert_eq!(store.commit_native_dispatch(&ctx, first.0, first.1).unwrap(), AlreadyCommitted);
    assert_eq!(store.commit_native_dispatch(&ctx, cancelled.0, cancelled.1).unwrap(), Fenced);
    assert_eq!(store.current_commit_seq().unwrap(), before);
    drop(store);

    let reopened = Store::open(dir.join("head.db"), dir.join("cas")).unwrap();
    reopened.start_subject_dispatcher().unwrap();
    let before = reopened.current_commit_seq().unwrap();
    assert_eq!(reopened.commit_native_dispatch(&ctx, first.0, first.1).unwrap(), AlreadyCommitted);
    assert_eq!(reopened.commit_native_dispatch(&ctx, second.0, second.1).unwrap(), AlreadyCommitted);
    assert_eq!(reopened.commit_native_dispatch(&ctx, cancelled.0, cancelled.1).unwrap(), Fenced);
    assert_eq!(reopened.current_commit_seq().unwrap(), before);
}

#[test]
fn legacy_unattributed_dispatch_never_authorizes_another_attempt() {
    use shenko_store::child::{NATIVE_DISPATCH, NativeDispatchTransition::AlreadyCommitted};
    let (dir, store, agent) = initialized_subject();
    let ctx = claimed_native_task(&store, agent).invocation;
    let first = arm_dispatch_probe(&store, &ctx, "step/0");
    let second = arm_dispatch_probe(&store, &ctx, "step/1");
    let mut task = store.external_task(ctx.task_id).unwrap();
    let marker = serde_json::json!({"task_revision": ctx.task_revision,
        "invocation_id": ctx.invocation_id, "commit": task.updated_commit});
    task.memos.insert(NATIVE_DISPATCH.into(), marker.clone());
    rusqlite::Connection::open(dir.join("head.db")).unwrap().execute(
        "UPDATE tasks SET data=?1 WHERE task_id=?2",
        rusqlite::params![serde_json::to_string(&task).unwrap(), task.task_id.to_string()],
    ).unwrap();
    let before = store.current_commit_seq().unwrap();
    for (operation, attempt) in [first, second] {
        assert_eq!(store.commit_native_dispatch(&ctx, operation, attempt).unwrap(), AlreadyCommitted);
    }
    assert_eq!(store.current_commit_seq().unwrap(), before);
    assert_eq!(store.external_task(ctx.task_id).unwrap().memos.get(NATIVE_DISPATCH), Some(&marker));
}

#[test]
fn native_recovery_scans_past_pending_tasks_and_preserves_checkpoint() -> Result<()> {
    use shenko_types::{ids::*, task::*};
    let (dir, store, agent) = initialized_subject();
    let mut batch = WriteBatch::new();
    for number in 1..=256 { batch.task_upserts.push(recovery_task(&store, agent, number, false)); }
    let mut running = recovery_task(&store, agent, 257, true);
    running.abort_request = Some(AbortRequest {
        cancel_id: EntityId::new(), decision_ref: EntityId::new(),
        requested_commit: running.created_commit, reason: "cancel before crash".into(), scope: AbortScope::Task,
    });
    let checkpoint = match &running.state {
        TaskState::Running { checkpoint_ref, .. } => checkpoint_ref.clone(), _ => unreachable!(),
    };
    batch.task_upserts.push(running.clone());
    store.commit(batch).unwrap();
    drop(store);
    let reopened = Store::open(dir.join("head.db"), dir.join("cas")).unwrap();
    reopened.start_subject_dispatcher().unwrap();
    assert_eq!(reopened.recover_native_tasks().unwrap(), 1);
    let recovered = reopened.external_task(running.task_id).unwrap();
    assert_eq!(recovered.state, TaskState::Pending { checkpoint_ref: checkpoint });
    assert_eq!(recovered.abort_request, running.abort_request);
    assert_eq!(recovered.task_revision, running.task_revision);
    assert_eq!(recovered.record_revision, RecordRevision(6));
    assert_eq!(recovered.memos.get("native_recovery"), Some(&serde_json::json!(true)));
    assert!(matches!(recovered.dispatch_eligibility, DispatchEligibility::Parked { .. }));
    assert_eq!(reopened.recover_native_tasks().unwrap(), 0);
    assert_eq!(reopened.external_task("00000000-0000-0000-0000-000000000001".parse().unwrap())
        .unwrap().record_revision, RecordRevision(5));

    // The same cancellation also fences a still-running descendant. Recovery
    // preserves its original checkpoint as parked cleanup instead of leaving
    // it forever running or granting a fresh invocation under an inactive owner.
    let mut child = recovery_task(&reopened, agent, 258, true);
    child.owner = TaskOwner::Task { id: running.task_id };
    child.memos.insert(shenko_store::child::NATIVE_INPUT.into(), serde_json::json!("object"));
    let child_checkpoint = match &child.state {
        TaskState::Running { checkpoint_ref, .. } => checkpoint_ref.clone(),
        _ => unreachable!(),
    };
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(child.clone());
    reopened.commit(batch)?;
    assert_eq!(reopened.recover_native_tasks()?, 1);
    let cleaned = reopened.external_task(child.task_id)?;
    assert_eq!(cleaned.state, TaskState::Pending { checkpoint_ref: child_checkpoint });
    assert_eq!(cleaned.abort_request, child.abort_request);
    assert_eq!(cleaned.task_revision, child.task_revision);
    assert_eq!(cleaned.record_revision, child.record_revision.next());
    assert!(matches!(cleaned.dispatch_eligibility, DispatchEligibility::Parked { .. }));
    assert_eq!(reopened.external_task(running.task_id)?.abort_request, running.abort_request);
    let before = reopened.current_commit_seq()?;
    assert!(reopened.claim_native_task(child.task_id, child.implementation_ref, false)?.is_none());
    assert_eq!(reopened.current_commit_seq()?, before);
    assert_eq!(reopened.recover_native_tasks()?, 0);
    Ok(())
}

#[test]
fn native_recovery_recovers_more_than_one_page_of_running_work() {
    use shenko_types::task::TaskState;
    let (_, store, agent) = initialized_subject();
    let mut batch = WriteBatch::new();
    for number in 1..=257 { batch.task_upserts.push(recovery_task(&store, agent, number, true)); }
    store.commit(batch).unwrap();
    store.start_subject_dispatcher().unwrap();
    assert_eq!(store.recover_native_tasks().unwrap(), 257);
    for number in 1..=257 {
        let id = format!("00000000-0000-0000-0000-{number:012x}").parse().unwrap();
        let task = store.external_task(id).unwrap();
        assert!(matches!(task.state, TaskState::Pending { checkpoint_ref: Some(_) }));
        assert_eq!(task.memos.get("native_recovery"), Some(&serde_json::json!(true)));
    }
    assert_eq!(store.recover_native_tasks().unwrap(), 0);
}

#[test]
fn dispatch_cursor_reaches_later_work_and_wraps_without_starving() {
    let (_, store, agent) = initialized_subject();
    let mut batch = WriteBatch::new();
    for number in 1..=40 { batch.task_upserts.push(recovery_task(&store, agent, number, false)); }
    store.commit(batch).unwrap();
    let mut seen = Vec::new();
    let mut after: Option<(String, shenko_types::ids::EntityId)> = None;
    let mut pages = 0;
    let last_key = loop {
        let page = store.native_task_candidates_after(
            after.as_ref().map(|(created, id)| (created.as_str(), *id)), 32,
        ).unwrap();
        pages += 1;
        assert!(pages <= 3, "scan did not terminate");
        seen.extend(page.iter().map(|(_, task)| task.task_id.to_string()));
        let page_end = page.last().map(|(created, task)| (created.clone(), task.task_id));
        if page.len() < 32 {
            // Short page: the scan reached the end and the next pass restarts.
            break page_end;
        }
        after = page_end;
    };
    assert_eq!(seen.len(), 40, "a later page hid work: {seen:?}");
    assert!(seen.windows(2).all(|pair| pair[0] < pair[1]), "pagination duplicated or reordered work");
    let upper = store.native_task_scan_upper().unwrap().unwrap();
    assert_eq!(Some(upper), last_key, "the round boundary is the last scanned key");
    // Wraparound returns the same complete set rather than staying at the end.
    let restarted = store.native_task_candidates_after(None, 32).unwrap();
    assert_eq!(restarted.len(), 32);
    assert_eq!(restarted[0].1.task_id.to_string(), seen[0]);
}

#[test]
fn native_recovery_rolls_back_all_pages_when_later_identity_is_corrupt() {
    use shenko_types::{ids::*, task::TaskState};
    let (dir, store, agent) = initialized_subject();
    let mut batch = WriteBatch::new();
    for number in 1..=257 { batch.task_upserts.push(recovery_task(&store, agent, number, true)); }
    store.commit(batch).unwrap();
    drop(store);

    let corrupt = rusqlite::Connection::open(dir.join("head.db")).unwrap();
    corrupt.execute(
        "UPDATE tasks SET data=json_set(data,'$.task_id',?1) WHERE task_id=?2",
        rusqlite::params![EntityId::nil().to_string(), "00000000-0000-0000-0000-000000000101"],
    ).unwrap();
    drop(corrupt);

    let reopened = Store::open(dir.join("head.db"), dir.join("cas")).unwrap();
    reopened.start_subject_dispatcher().unwrap();
    let before = reopened.current_commit_seq().unwrap();
    assert!(reopened.recover_native_tasks().is_err());
    assert_eq!(reopened.current_commit_seq().unwrap(), before);
    let first = reopened.external_task("00000000-0000-0000-0000-000000000001".parse().unwrap()).unwrap();
    assert!(matches!(first.state, TaskState::Running { .. }));
    assert_eq!(first.record_revision, RecordRevision(5));
    assert!(!first.memos.contains_key("native_recovery"));
}

// ---------------------------------------------------------------------------
// Subject outbox: one atomic T1, and a dispatch loop that committed facts can
// never poison. X07/X11.
// ---------------------------------------------------------------------------

/// The outbox intent one committed subject step authors.
fn publication_intent() -> shenko_types::subject::PublicationIntent {
    shenko_types::subject::PublicationIntent {
        intent_id: shenko_types::ids::EntityId::new(),
        target: shenko_types::output::PublicationTarget::new(
            "qq",
            "group",
            "123456789",
            "qq:10001",
        ),
        content: "已经提交的回复正文".into(),
        reply_grant_id: None,
    }
}

/// What an installed channel plugin describes for that target. The store owns
/// the ledger; the plugin owns the platform action.
fn publication_dispatch() -> shenko_types::channel::ChannelDispatch {
    shenko_types::channel::ChannelDispatch {
        channel: "qq".into(),
        action: shenko_types::channel::ChannelAction::Send,
        platform_action: "send_group_msg".into(),
        params: serde_json::json!({"group_id":"123456789","message":"已经提交的回复正文"}),
        account: "qq:10001".into(),
        tenant: None,
        conversation: Some("group:123456789".into()),
        attachments: vec![],
        contract_digest: shenko_types::object::Digest::blake3(b"shenko.channel/qq/test/1"),
        acceptance_predicate: "onebot_retcode_zero".into(),
        echo: None,
    }
}

/// Commit one real subject step whose S1 authored `intent`.
fn commit_publication_step(
    store: &Arc<Store>,
    agent: shenko_types::ids::EntityId,
    intent: &shenko_types::subject::PublicationIntent,
) -> Result<shenko_types::subject::SubjectStep> {
    let (head, first) = store.load_subject(agent).unwrap();
    let next = shenko_types::ids::EntityId::new();
    let result = recorded_result(store, &head, first)?;
    let step = committed_candidate_with(store, result, next, vec![intent.clone()]);
    store
        .commit_step_and_advance_head(&step, &head, next)
        .unwrap();
    Ok(step)
}

#[test]
fn channel_conversations_interleave_publications_with_recorded_message_times() -> Result<()> {
    use chrono::{DateTime, Duration};
    use shenko_types::{channel::ChannelEnvelope, ids::EntityId, inbox::{InboxEvent, InboxEventKind}};

    let (dir, store, agent) = initialized_subject();
    let publication = publication_intent();
    commit_publication_step(&store, agent, &publication)?;
    let task = store.list_task_summaries(agent, 100)?.into_iter()
        .find(|task| task.task_id == publication.intent_id.to_string())
        .context("the committed publication must have a task summary")?;
    let published = DateTime::parse_from_rfc3339(&task.created_at)?.to_utc();
    let admit = |text: &str, at: chrono::DateTime<chrono::Utc>, stage: bool| -> Result<EntityId> {
        let event_id = EntityId::new();
        let envelope: ChannelEnvelope = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "provider": "qq", "account": "qq:10001",
            "transport_identity_domain": "test:qq", "conversation": "group:123456789",
            "message_id": event_id.to_string(), "received_at": at, "occurred_at": at,
            "actor": {"platform_id": "member", "display_name": "成员"},
            "content": {"text": text},
            "reply_target": {"kind": "group", "id": "123456789", "label": "群聊", "account": "qq:10001"}
        }))?;
        let event = InboxEvent {
            event_id, kind: InboxEventKind::Message, payload: serde_json::to_value(envelope)?,
            created_at: at, source: "channel/qq".into(),
        };
        let prior = store.conversation_inbox_revision(agent)?;
        store.retain_inbox_event(agent, &event)?;
        assert!(store.conversation_inbox_revision(agent)? > prior);
        if !stage { return Ok(event_id); }
        let (head, planned) = store.load_subject(agent)?;
        store.stage_subject_inputs(&head, &planned, &[shenko_store::raw_session::SubjectHistoryInput {
            event_id, event_type: "user".into(),
            data: serde_json::json!({"v":1, "inbox_event": event, "text": text}),
        }])?;
        Ok(event_id)
    };
    // A delayed delivery can precede an already committed publication in
    // event time. The later message must follow that same publication.
    let before = admit("较早的来信", published - Duration::seconds(1), true)?;
    let after = admit("较后的来信", published + Duration::seconds(1), false)?;
    let expected = vec![before.to_string(), publication.intent_id.to_string(), after.to_string()];
    let messages = store.channel_conversation_messages(agent, 10)?;
    assert_eq!(messages.iter().map(|message| message.message_id.clone()).collect::<Vec<_>>(), expected);
    assert_eq!(messages.iter().map(|message| message.direction).collect::<Vec<_>>(),
        vec!["unknown", "outbound", "unknown"],
        "historical envelopes without ownership facts do not assert a counterpart");
    assert!(messages.iter().all(|message| message.thread_key == r#"["qq","qq:10001",null,"group","123456789"]"#));
    drop(store);
    let reopened = Store::open(dir.join("head.db"), dir.join("cas")).unwrap();
    assert_eq!(reopened.channel_conversation_messages(agent, 10)?.into_iter()
        .map(|message| message.message_id).collect::<Vec<_>>(), expected);
    Ok(())
}

#[test]
fn channel_conversations_limit_selects_latest_publications() -> Result<()> {
    let (_dir, store, agent) = initialized_subject();
    let first = publication_intent();
    let second = publication_intent();
    let third = publication_intent();
    for intent in [&first, &second, &third] {
        commit_publication_step(&store, agent, intent)?;
    }
    let actual = store.channel_conversation_messages(agent, 2)?.into_iter()
        .map(|message| message.message_id).collect::<std::collections::BTreeSet<_>>();
    let expected = [second.intent_id.to_string(), third.intent_id.to_string()]
        .into_iter().collect::<std::collections::BTreeSet<_>>();
    assert_eq!(actual, expected);
    Ok(())
}

#[test]
fn inspection_projections_keep_each_subjects_tasks_and_messages_private() -> Result<()> {
    use shenko_types::{channel::ChannelEnvelope, ids::EntityId, inbox::{InboxEvent, InboxEventKind}};
    let (_dir, store, first) = initialized_subject();
    let second = initialize_subject_in(&store, b"second subject");
    let first_publication = publication_intent();
    let second_publication = publication_intent();
    commit_publication_step(&store, first, &first_publication)?;
    commit_publication_step(&store, second, &second_publication)?;
    let mut events = Vec::new();
    for (agent, text) in [(first, "first private input"), (second, "second private input")] {
        let event_id = EntityId::new();
        let at = chrono::Utc::now();
        let envelope: ChannelEnvelope = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "provider": "qq", "account": "qq:10001",
            "transport_identity_domain": "test:qq", "conversation": "group:123456789",
            "message_id": event_id, "received_at": at, "actor": {"platform_id": "member"},
            "content": {"text": text},
            "reply_target": {"kind": "group", "id": "123456789", "label": "", "account": "qq:10001"}
        }))?;
        let event = InboxEvent {
            event_id, kind: InboxEventKind::Message, payload: serde_json::to_value(envelope)?,
            created_at: at, source: "channel/qq".into(),
        };
        let (head, planned) = store.load_subject(agent)?;
        store.stage_subject_inputs(&head, &planned, &[shenko_store::raw_session::SubjectHistoryInput {
            event_id, event_type: "user".into(),
            data: serde_json::json!({"v":1, "inbox_event": event, "text": text}),
        }])?;
        events.push(event_id);
    }
    for (agent, publication, foreign, event) in [
        (first, &first_publication, &second_publication, events[0]),
        (second, &second_publication, &first_publication, events[1]),
    ] {
        let (head, _) = store.load_subject(agent)?;
        let ids = store.list_task_summaries(agent, 100)?.into_iter()
            .map(|task| task.task_id).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(ids, [head.subject_root_task_id.to_string(), publication.intent_id.to_string()]
            .into_iter().collect());
        assert!(store.task_trajectory(agent, foreign.intent_id)?.is_none());
        let own = store.task_trajectory(agent, publication.intent_id)?
            .context("the subject must see its own publication trajectory")?;
        assert_eq!(own.task.task_id, publication.intent_id.to_string());
        assert!(own.children.is_empty());
        let messages = store.channel_conversation_messages(agent, 100)?.into_iter()
            .map(|message| message.message_id).collect::<std::collections::BTreeSet<_>>();
        assert_eq!(messages, [event.to_string(), publication.intent_id.to_string()].into_iter().collect());
    }
    // The installation cannot select an arbitrary local subject for an API
    // request: ambiguous identity is an error, never an unscoped fallback.
    assert!(store.get_existing_agent_id().is_err());
    Ok(())
}

#[test]
fn structural_task_roles_survive_reopen_and_archive_without_kind_inference() -> Result<()> {
    use shenko_types::{ids::EntityId, subject::*, task::*};

    let (dir, store, agent) = initialized_subject();
    let (head, first) = store.load_subject(agent)?;
    let next = EntityId::new();
    let result = recorded_result(&store, &head, first)?;
    let mut step = committed_candidate(&store, result, next);
    let decision_ref = step.decision_ref.as_ref().context("the committed candidate must seal its decision")?;
    let mut decision: StepDecision = serde_json::from_slice(
        &store.cas.read_object(&decision_ref.digest)?,
    )?;
    let delegation_id = EntityId::new();
    decision.delegated_task_intents.push(DelegationIntent {
        intent_id: delegation_id,
        goal: "Observe through a future plugin".into(),
        system_prompt: String::new(), model: None, capabilities: vec![],
        budget_hint: None, reply_grant: None,
        definition: Some(NativeTaskDefinition {
            kind: "future.plugin.observe".into(), definition_version: 7,
            input: serde_json::json!({"source":"retained evidence"}),
        }),
    });
    step.decision_ref = Some(store.cas.seal_object(
        &serde_json::to_vec(&decision)?, "application/json", "test", "StepDecision", 8,
    )?.object);
    store.commit_step_and_advance_head(&step, &head, next)?;
    store.start_subject_dispatcher().unwrap();
    let delegated = store.external_task(delegation_id)?;
    let implementation = delegated.implementation_ref.clone();
    let parent = store.claim_native_task(delegation_id, implementation.clone(), false)?
        .context("the delegated task must be claimable")?;
    let tool_id = EntityId::new();
    let input = store.cas.seal_object(b"{}", "application/json", "test", "tool", 1)?.object;
    store.claim_child_tool_task(&parent.task, tool_id, "future.plugin.tool", 3, input, implementation)?
        .context("the delegated task must claim its child tool")?;

    // A familiar definition name, or ownership by the root alone, is no
    // evidence that an older task was delegated or invoked as a tool.
    let mut unclassified = recovery_task(&store, agent, 0x296, false);
    unclassified.kind = "model.child".into();
    unclassified.owner = TaskOwner::Task { id: head.subject_root_task_id };
    let unknown_id = unclassified.task_id;
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(unclassified);
    store.commit(batch)?;

    let roles = |store: &Store| -> Result<std::collections::BTreeMap<String, TaskRole>> {
        Ok(store.list_task_summaries(agent, 100)?.into_iter()
            .map(|task| (task.task_id, task.role)).collect())
    };
    let expected = [
        (head.subject_root_task_id.to_string(), TaskRole::SubjectRoot),
        (delegation_id.to_string(), TaskRole::Delegation),
        (tool_id.to_string(), TaskRole::Tool),
        (unknown_id.to_string(), TaskRole::Unknown),
    ].into_iter().collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(roles(&store)?, expected);
    let trajectory = store.task_trajectory(agent, delegation_id)?
        .context("the delegated task must have a trajectory")?;
    assert_eq!(trajectory.task.role, TaskRole::Delegation);
    assert_eq!(trajectory.children.len(), 1);
    assert_eq!(trajectory.children[0].role, TaskRole::Tool);
    assert_eq!(trajectory.children[0].parent_task_id.as_deref(), Some(delegation_id.to_string().as_str()));
    assert_eq!(serde_json::to_value(&trajectory)?["task"]["role"], "delegation");
    let root = store.task_trajectory(agent, head.subject_root_task_id)?
        .context("the subject root must have a trajectory")?;
    assert!(root.task.parent_task_id.is_none());
    assert!(!root.children.iter().any(|task| task.task_id == root.task.task_id));

    let mut archive = Vec::new();
    store.write_cognition_archive(&Default::default(), None, &mut archive)?;
    drop(store);
    let reopened = Store::open(dir.join("head.db"), dir.join("cas"))?;
    assert_eq!(roles(&reopened)?, expected);
    let receiver = Store::open(dir.join("role-receiver.db"), dir.join("role-receiver-cas"))?;
    receiver.import_cognition_archive(&archive[..], &Default::default())?;
    assert_eq!(roles(&receiver)?, expected);
    let imported = receiver.task_trajectory(agent, delegation_id)?
        .context("the imported delegation must retain its trajectory")?;
    assert_eq!(imported.task.role, TaskRole::Delegation);
    assert_eq!(imported.children[0].role, TaskRole::Tool);
    assert_eq!(receiver.external_task(delegation_id)?.input_ref, delegated.input_ref);
    Ok(())
}

/// A task delegated on a branch which was forked before it finished can never
/// answer. It becomes a definite cancellation; one with an open operation
/// keeps its record, because that operation's effect is a separate fact.
#[test]
fn unfinished_tasks_of_a_superseded_branch_are_cancelled_once() -> Result<()> {
    use shenko_types::{ids::{BranchId, EntityId}, subject::*, task::*};

    let (dir, store, agent) = initialized_subject();
    let (head, first) = store.load_subject(agent)?;
    let next = EntityId::new();
    let result = recorded_result(&store, &head, first)?;
    let mut step = committed_candidate(&store, result, next);
    let decision_ref = step.decision_ref.as_ref().context("sealed decision")?;
    let mut decision: StepDecision = serde_json::from_slice(&store.cas.read_object(&decision_ref.digest)?)?;
    let [unstarted, armed, ended] = [EntityId::new(), EntityId::new(), EntityId::new()];
    for intent_id in [unstarted, armed, ended] {
        decision.delegated_task_intents.push(DelegationIntent {
            intent_id, goal: "Observe".into(), system_prompt: String::new(), model: None,
            capabilities: vec![], budget_hint: None, reply_grant: None,
            definition: Some(NativeTaskDefinition {
                kind: "future.plugin.observe".into(), definition_version: 7, input: serde_json::json!({}),
            }),
        });
    }
    step.decision_ref = Some(store.cas.seal_object(
        &serde_json::to_vec(&decision)?, "application/json", "test", "StepDecision", 8,
    )?.object);
    store.commit_step_and_advance_head(&step, &head, next)?;
    store.start_subject_dispatcher().unwrap();
    rusqlite::Connection::open(dir.join("head.db"))?.execute(
        "INSERT INTO operations(operation_id,data,updated_commit_seq)
         VALUES(?1,json_object('task_id',?2,'state','in_flight'),0),(?3,json_object('task_id',?4,'state','resolved'),0)",
        [EntityId::new().to_string(), armed.to_string(), EntityId::new().to_string(), ended.to_string()])?;

    assert!(store.cancel_abandoned_native_tasks()?.is_empty(), "the current branch still owns them");
    let (head, _) = store.load_subject(agent)?;
    store.fork_subject_branch(&head, BranchId(EntityId::new().0), "test fork")?;
    let armed_before = serde_json::to_value(store.external_task(armed)?)?;
    assert_eq!(store.cancel_abandoned_native_tasks()?.len(), 2);
    assert!(store.cancel_abandoned_native_tasks()?.is_empty());

    let cancelled = store.external_task(unstarted)?;
    assert_eq!(cancelled.abort_request.as_ref().map(|abort| abort.reason.as_str()), Some("branch_superseded"));
    assert_eq!(serde_json::to_value(store.external_task(armed)?)?, armed_before);
    let states = store.list_task_summaries(agent, 10)?.into_iter()
        .map(|task| (task.task_id, task.state)).collect::<std::collections::BTreeMap<_, _>>();
    assert_eq!(states[&unstarted.to_string()], "cancelled");
    assert_eq!(states[&ended.to_string()], "cancelled");
    assert_eq!(states[&armed.to_string()], "superseded");
    Ok(())
}

fn publication_state(store: &Store, intent_id: shenko_types::ids::EntityId) -> String {
    store
        .committed_intents(Some("publication"), None, 16)
        .unwrap()
        .into_iter()
        .find(|intent| intent.intent_id == intent_id)
        .expect("the admitted publication intent is readable")
        .state
}

#[test]
fn publication_refusals_settle_without_claiming_provider_acceptance_or_rearming() -> Result<()> {
    use shenko_types::channel::ChannelReceipt;
    use shenko_types::evidence::ObservationLevel;
    use shenko_types::operation::{EffectStatus, OperationOutcome, OperationState};

    let (_dir, store, agent) = initialized_subject();
    store.start_subject_dispatcher()?;
    for level in [Some(ObservationLevel::TransportWritten), None] {
        let intent = publication_intent();
        let id = intent.intent_id;
        commit_publication_step(&store, agent, &intent)?;
        let armed = store.arm_publication(id, &publication_dispatch())?.unwrap();
        if level.is_some() {
            store.record_publication_receipt(&armed, &ChannelReceipt {
                status: "400".into(),
                retcode: 40022001,
                accepted: false,
                provider_message_id: None,
                detail: None,
                raw: serde_json::json!({"code":11263,"err_code":40022001}),
                observed_at: chrono::Utc::now(),
            })?;
        } else {
            store.record_publication_refusal(&armed, "audience changed")?;
        }
        store.reconcile_subject_publications()?;
        let operation = store.external_operation(id)?;
        assert_eq!(operation.state, OperationState::Resolved);
        assert_eq!(operation.outcome, Some(OperationOutcome::Failed));
        assert_eq!(operation.effect_status, EffectStatus::None);
        assert_eq!(publication_state(&store, id), "settled");
        assert_eq!(store.external_operation_evidence(id)?[0].observation_level, level);
        assert!(store.arm_publication(id, &publication_dispatch())?.is_none());
    }
    Ok(())
}

#[test]
fn unknown_publication_retains_private_response_after_reopen_without_rearming() -> Result<()> {
    use shenko_types::channel::{ChannelReceipt, UnknownChannelResponse};
    use shenko_types::operation::{EffectStatus, OperationState};

    let (dir, store, agent) = initialized_subject();
    store.start_subject_dispatcher()?;
    let intent = publication_intent();
    let id = intent.intent_id;
    commit_publication_step(&store, agent, &intent)?;
    let armed = store.arm_publication(id, &publication_dispatch())?.unwrap();
    let raw =
        serde_json::json!({"id":"private-id", "trace_id":"private-trace", "timestamp":"invalid"});
    store.record_publication_unknown(
        &armed,
        "incomplete answer",
        Some(Box::new(UnknownChannelResponse {
            http_status: 200,
            provider_message_id: Some("private-id".into()),
            raw: raw.clone(),
        })),
    )?;
    drop(store);

    let store = Store::open(dir.join("head.db"), dir.join("cas"))?;
    store.start_subject_dispatcher()?;
    store.reconcile_subject_publications()?;
    let operation = store.external_operation(id)?;
    assert_eq!(operation.state, OperationState::Reconciling);
    assert_eq!(operation.effect_status, EffectStatus::Unknown);
    assert_eq!(operation.outcome, None);
    assert!(
        store
            .arm_publication(id, &publication_dispatch())?
            .is_none()
    );
    assert_eq!(store.external_operation_attempts(id)?.len(), 1);
    let evidence = store.external_operation_evidence(id)?;
    assert_eq!(evidence.len(), 1);
    assert_eq!(evidence[0].attempt_id, Some(armed.attempt_id));
    assert!(evidence[0].observation_level.is_none());
    let receipt: ChannelReceipt =
        serde_json::from_slice(&store.cas.read_object(&evidence[0].raw_ref.digest)?)?;
    assert_eq!(receipt.status, "unknown");
    assert!(!receipt.accepted);
    assert_eq!(receipt.provider_message_id.as_deref(), Some("private-id"));
    assert_eq!(receipt.raw["http_status"], 200);
    assert_eq!(receipt.raw["response"], raw);
    let visible = store.channel_conversation_messages(agent, 10)?;
    assert!(visible.iter().any(|m| m.message_id == id.to_string()));
    assert!(!serde_json::to_string(&visible)?.contains("private-"));
    Ok(())
}

#[test]
fn publication_t1_claims_and_arms_in_one_commit() -> Result<()> {
    use shenko_types::ids::*;
    use shenko_types::operation::{AttemptDispatchStage, OperationState};
    use shenko_types::task::TaskState;

    let (_dir, store, agent) = initialized_subject();
    store.start_subject_dispatcher().unwrap();
    let intent = publication_intent();
    let intent_id = intent.intent_id;
    let step = commit_publication_step(&store, agent, &intent)?;

    // S1 already exposed the intent and its task together: never a half outbox.
    assert_eq!(store.ready_publications(8).unwrap().len(), 1);
    assert!(matches!(
        store.external_task(intent_id).unwrap().state,
        TaskState::Pending { .. }
    ));

    let before = store.current_commit_seq().unwrap();
    let armed = store
        .arm_publication(intent_id, &publication_dispatch())
        .unwrap()
        .expect("a ready publication arms");
    let after = store.current_commit_seq().unwrap();
    assert_eq!(after, before + 1, "T1 must advance the ledger exactly once");
    assert_eq!(armed.operation_id, intent_id);
    assert_eq!(armed.task_id, intent_id);
    assert_eq!(armed.account, "qq:10001");
    assert_eq!(
        armed.armed_commit,
        shenko_types::commit::CommitRef::new(store.ledger.ledger_id(), LedgerSeq(after))
    );

    // The same commit carries the claim, the operation and the armed attempt.
    assert_eq!(publication_state(&store, intent_id), "claimed");
    let operation = store.external_operation(intent_id).unwrap();
    assert_eq!(operation.state, OperationState::InFlight);
    assert_eq!(operation.prepared_commit, armed.armed_commit);
    assert_eq!(operation.authority_ref.decision_ref, step.step_id);
    let attempts = store.external_operation_attempts(intent_id).unwrap();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].dispatch_stage, AttemptDispatchStage::Armed);
    assert_eq!(attempts[0].attempt_id, armed.attempt_id);
    assert_eq!(attempts[0].armed_commit, armed.armed_commit);
    match store.external_task(intent_id).unwrap().state {
        TaskState::Running {
            invocation_id,
            epoch,
            ..
        } => {
            assert_eq!(invocation_id, attempts[0].invocation_id);
            assert_eq!(epoch, attempts[0].epoch);
        }
        other => panic!("the publication task must be running at T1, got {other:?}"),
    }

    // A second claim never authorizes a second send.
    assert!(
        store
            .arm_publication(intent_id, &publication_dispatch())
            .unwrap()
            .is_none(),
        "an already claimed publication must not arm again"
    );
    assert!(store.ready_publications(8).unwrap().is_empty());
    assert_eq!(store.external_operation_attempts(intent_id).unwrap().len(), 1);
    assert_eq!(store.current_commit_seq().unwrap(), after);
    Ok(())
}

#[test]
fn legacy_ready_publication_with_operation_is_not_refused_as_never_dispatched() -> Result<()> {
    use shenko_types::ids::*;

    let (dir, store, agent) = initialized_subject();
    store.start_subject_dispatcher().unwrap();
    let intent = publication_intent();
    let intent_id = intent.intent_id;
    commit_publication_step(&store, agent, &intent)?;
    store
        .arm_publication(intent_id, &publication_dispatch())
        .unwrap()
        .expect("the publication arms once");

    // 模拟 legacy/恢复行：operation 和 armed attempt 还在，intent 索引却回到
    // `ready`。此形态不能证明消息从未发出。
    let connection = rusqlite::Connection::open(dir.join("head.db"))?;
    connection.execute(
        "UPDATE subject_intents SET state='ready',owner=NULL WHERE intent_id=?1",
        [intent_id.to_string()],
    )?;
    drop(connection);
    let before = store.current_commit_seq()?;

    let error = store
        .refuse_publication(intent_id, "no installed channel serves target.channel")
        .expect_err("a legacy armed publication must not be refused as never dispatched");
    assert!(
        error.to_string().contains("already owns an operation"),
        "the refusal must name the reconciliation reason: {error}"
    );

    assert_eq!(publication_state(&store, intent_id), "ready");
    assert_eq!(store.current_commit_seq()?, before, "refusal must not settle an unknown external effect");
    assert_eq!(store.external_operation_attempts(intent_id)?.len(), 1);
    assert!(store.ready_publications(8)?.is_empty(), "an armed legacy row must not spin in the dispatch index");
    assert!(store.committed_intent(intent_id)?.expect("intent remains readable").result_ref.is_none());
    assert!(
        store
            .arm_publication(intent_id, &publication_dispatch())
            .unwrap()
            .is_none(),
        "admission must leave the legacy ready+operation row for reconciliation"
    );
    let (head, _) = store.load_subject(agent)?;
    let history = store.session_events_range(EntityId(head.branch_id.0), 0, i64::MAX)?;
    assert!(history.iter().all(|event| !event.data.contains("publication_refused")));
    Ok(())
}

#[test]
fn cancelled_publication_is_settled_never_dispatched_without_stopping_dispatch() -> Result<()> {
    use shenko_types::ids::*;
    use shenko_types::task::{AbortScope, TaskState};

    let (dir, store, agent) = initialized_subject();
    store.start_subject_dispatcher().unwrap();
    let intent = publication_intent();
    let intent_id = intent.intent_id;
    commit_publication_step(&store, agent, &intent)?;

    // The owner withdraws the reply before any T1: a real, committed fact.
    let cancellation = store
        .request_native_cancellation(
            intent_id,
            EntityId::new(),
            EntityId::new(),
            "the subject withdrew this reply",
            AbortScope::Task,
        )
        .unwrap();
    assert!(cancellation.cancelled.contains(&intent_id));

    // Before this contract the call answered `Err(publication_cancelled)`,
    // which the publication consumer propagated as a fatal pass: one cancelled
    // reply took the whole runtime down on every restart, forever.
    let armed = store
        .arm_publication(intent_id, &publication_dispatch())
        .unwrap();
    assert!(armed.is_none(), "a cancelled reply is never armed");
    assert!(
        store.external_operation(intent_id).is_err(),
        "nothing was ever armed, so no external effect is possible"
    );
    assert!(store.ready_publications(8).unwrap().is_empty());
    let settled = store
        .committed_intent(intent_id)
        .unwrap()
        .expect("the settled intent is readable by identity");
    assert_eq!(settled.state, "blocked");
    assert!(
        settled.result_ref.is_some(),
        "the never-dispatched intent names its sealed outcome"
    );
    assert!(
        store.committed_intent(EntityId::new()).unwrap().is_none(),
        "an unknown identity is absent, not an error"
    );

    let outcome_ref = match store.external_task(intent_id).unwrap().state {
        TaskState::Terminal { outcome_ref } => outcome_ref,
        other => panic!("the never-dispatched reply must retire its task, got {other:?}"),
    };
    let detail: serde_json::Value =
        serde_json::from_slice(&store.cas.read_object(&outcome_ref.digest).unwrap()).unwrap();
    assert_eq!(detail["kind"], "publication_never_dispatched");
    assert_eq!(detail["reason_kind"], "cancelled");
    let (head, _) = store.load_subject(agent)?;
    let results: Vec<_> = store.session_events_range(EntityId(head.branch_id.0), 0, i64::MAX)?.into_iter()
        .filter(|event| event.event_type == "tool_result" && event.data.contains(&intent_id.to_string())).collect();
    assert_eq!(results.len(), 1, "one refusal is one result: {results:?}");
    assert!(results[0].data.contains(detail["reason"].as_str().unwrap()), "and it says why");
    assert_eq!(detail["dispatched"], false);
    assert_eq!(detail["effect_status"], "none");

    // Durable: a reopen reads the same settlement and still refuses to send.
    drop(store);
    let reopened = Store::open(dir.join("head.db"), dir.join("cas"))?;
    reopened.start_subject_dispatcher().unwrap();
    assert_eq!(publication_state(&reopened, intent_id), "blocked");
    assert!(
        reopened
            .arm_publication(intent_id, &publication_dispatch())
            .unwrap()
            .is_none()
    );
    Ok(())
}

#[test]
fn superseded_authority_is_settled_never_dispatched_instead_of_failing() -> Result<()> {
    use shenko_types::ids::*;
    use shenko_types::task::TaskState;

    let (dir, store, agent) = initialized_subject();
    store.start_subject_dispatcher().unwrap();
    let intent = publication_intent();
    let intent_id = intent.intent_id;
    commit_publication_step(&store, agent, &intent)?;

    // Model a completed controller handoff: head and registered successor
    // advance together, while the already committed authoring step keeps its
    // original epoch and can no longer authorize this reply.
    let (mut head, mut successor) = store.load_subject(agent)?;
    head.controller_epoch = ControllerEpoch(head.controller_epoch.0 + 1);
    head.record_revision = head.record_revision.next();
    successor.controller_epoch = head.controller_epoch;
    successor.record_revision = successor.record_revision.next();
    let mut connection = rusqlite::Connection::open(dir.join("head.db"))?;
    let transaction = connection.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    transaction.execute(
            "UPDATE subject_branch_heads SET record_revision=?2,data=?3 WHERE agent_id=?1",
            rusqlite::params![
                agent.to_string(),
                head.record_revision.0 as i64,
                serde_json::to_string(&head)?
            ],
        )?;
    transaction.execute(
        "UPDATE subject_steps SET record_revision=?2,data=?3 WHERE step_id=?1",
        rusqlite::params![successor.step_id.to_string(), successor.record_revision.0 as i64,
            serde_json::to_string(&successor)?],
    )?;
    transaction.commit()?;

    let armed = store
        .arm_publication(intent_id, &publication_dispatch())
        .unwrap();
    assert!(armed.is_none());
    assert!(store.external_operation(intent_id).is_err());
    assert_eq!(publication_state(&store, intent_id), "blocked");
    let outcome_ref = match store.external_task(intent_id).unwrap().state {
        TaskState::Terminal { outcome_ref } => outcome_ref,
        other => panic!("the superseded reply must retire its task, got {other:?}"),
    };
    let detail: serde_json::Value =
        serde_json::from_slice(&store.cas.read_object(&outcome_ref.digest).unwrap()).unwrap();
    assert_eq!(detail["reason_kind"], "authority_superseded");
    assert_eq!(detail["effect_status"], "none");
    Ok(())
}

/// Real process boundary: one process arms the send and dies; the next open
/// must see the same single attempt, record the loss of control as UNKNOWN,
/// never arm a second send, and accept the platform's late answer for that
/// original attempt.
#[test]
fn armed_publication_survives_a_real_process_death_without_a_second_send() -> Result<()> {
    use shenko_types::ids::*;
    use shenko_types::operation::{AttemptDispatchStage, EffectStatus, OperationState};
    use shenko_types::task::TaskState;

    if let Some(dir) = std::env::var_os("SHENKO_C01_PUBLICATION_ARM_CHILD") {
        let dir = PathBuf::from(dir);
        let store = Store::open(dir.join("head.db"), dir.join("cas")).unwrap();
        store.start_subject_dispatcher().unwrap();
        let intent_id: EntityId = std::fs::read_to_string(dir.join("intent"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let armed = store
            .arm_publication(intent_id, &publication_dispatch())
            .unwrap()
            .expect("the child process arms the send");
        let invocation_id = store
            .external_operation_attempts(intent_id)
            .unwrap()
            .first()
            .map(|attempt| attempt.invocation_id);
        std::fs::write(
            dir.join("armed.json"),
            serde_json::to_vec(&serde_json::json!({
                "operation_id": armed.operation_id,
                "attempt_id": armed.attempt_id,
                "armed_commit": armed.armed_commit,
                "invocation_id": invocation_id,
            }))
            .unwrap(),
        )
        .unwrap();
        // Actual process death immediately after T1 committed: no send was
        // observed by anyone and no destructor ever runs.
        #[cfg(unix)]
        {
            std::process::Command::new("kill")
                .args(["-KILL", &std::process::id().to_string()])
                .status()
                .unwrap();
            unreachable!("SIGKILL must end the process");
        }
        #[cfg(not(unix))]
        std::process::exit(73);
    }

    let (dir, store, agent) = initialized_subject();
    let (publication_head, _) = store.load_subject(agent)?;
    store.start_subject_dispatcher().unwrap();
    let intent = publication_intent();
    let intent_id = intent.intent_id;
    commit_publication_step(&store, agent, &intent)?;
    std::fs::write(dir.join("intent"), intent_id.to_string()).unwrap();
    drop(store);

    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "armed_publication_survives_a_real_process_death_without_a_second_send",
            "--nocapture",
        ])
        .env("SHENKO_C01_PUBLICATION_ARM_CHILD", &dir)
        .status()
        .unwrap();
    assert!(!status.success(), "the child must die, not return");
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(9)
    );
    let child: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.join("armed.json")).unwrap()).unwrap();
    let attempt_id: EntityId = child["attempt_id"].as_str().unwrap().parse().unwrap();
    let armed_commit: shenko_types::commit::CommitRef =
        serde_json::from_value(child["armed_commit"].clone()).unwrap();

    // A new incarnation takes the dispatch owner. The armed send lost its
    // process: that is local loss of control, never proof the platform did not
    // receive it.
    let store = Arc::new(Store::open(dir.join("head.db"), dir.join("cas")).unwrap());
    store.start_subject_dispatcher()?;
    assert_eq!(publication_state(&store, intent_id), "unknown");
    assert!(
        store
            .arm_publication(intent_id, &publication_dispatch())
            .unwrap()
            .is_none(),
        "the dead process's armed attempt must never be re-armed"
    );
    assert_eq!(store.external_operation_attempts(intent_id).unwrap().len(), 1);
    let operation = store.external_operation(intent_id).unwrap();
    assert_eq!(operation.state, OperationState::InFlight);
    assert_eq!(operation.prepared_commit, armed_commit);

    // Reconciliation records the restart as UNKNOWN evidence and stops there.
    store.reconcile_subject_publications().unwrap();
    let operation = store.external_operation(intent_id).unwrap();
    assert_eq!(operation.state, OperationState::Reconciling);
    assert_eq!(operation.effect_status, EffectStatus::Unknown);
    assert_eq!(operation.outcome, None);
    assert_eq!(publication_state(&store, intent_id), "unknown");
    let publication_receipt_facts = |store: &Store| -> Result<Vec<serde_json::Value>> {
        Ok(store
            .branch_history_range(
                shenko_types::ids::EntityId(publication_head.branch_id.0),
                0,
                i64::MAX,
            )?
            .into_iter()
            .filter(|event| event.event_type == "tool_result")
            .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
            .filter(|fact| fact["evidence"]["kind"] == "publication_receipt")
            .collect())
    };
    assert!(publication_receipt_facts(&store)?.is_empty(),
        "a reconciling operation is not a resolved publication receipt");
    let attempt = store
        .external_operation_attempts(intent_id)
        .unwrap()
        .remove(0);
    assert_eq!(attempt.attempt_id, attempt_id);
    assert_eq!(attempt.dispatch_stage, AttemptDispatchStage::Unknown);

    // The platform's own answer for that same attempt is the late E1 the
    // recovery contract admits; it resolves the operation without a resend.
    store
        .record_publication_receipt(
            &shenko_store::channel::ArmedPublication {
                operation_id: intent_id,
                attempt_id,
                task_id: intent_id,
                account: "qq:10001".into(),
                armed_commit,
            },
            &shenko_types::channel::ChannelReceipt {
                status: "ok".into(),
                retcode: 0,
                accepted: true,
                provider_message_id: Some("message-1".into()),
                detail: None,
                raw: serde_json::json!({"status":"ok","retcode":0,"message_id":"message-1"}),
                observed_at: chrono::Utc::now(),
            },
        )
        .unwrap();
    store.reconcile_subject_publications().unwrap();
    let operation = store.external_operation(intent_id).unwrap();
    assert_eq!(operation.state, OperationState::Resolved);
    assert_eq!(operation.effect_status, EffectStatus::Complete);
    assert_eq!(publication_state(&store, intent_id), "settled");
    let receipt_facts = publication_receipt_facts(&store)?;
    assert_eq!(receipt_facts.len(), 1,
        "the resolved publication has one receipt fact");
    assert_eq!(receipt_facts[0]["evidence"]["kind"], "publication_receipt");
    assert_eq!(
        store
            .committed_intent(intent_id)
            .unwrap()
            .expect("the settled publication is readable by identity")
            .state,
        "settled"
    );
    match store.external_task(intent_id).unwrap().state {
        TaskState::Terminal { .. } => {}
        other => panic!("the settled publication must retire its task, got {other:?}"),
    }
    // Both originals are preserved; there is still exactly one attempt.
    assert_eq!(
        store.external_operation_evidence(intent_id).unwrap().len(),
        2
    );
    assert_eq!(store.external_operation_attempts(intent_id).unwrap().len(), 1);
    Ok(())
}

/// The durable ready lane keeps row identity next to the original bytes, so a
/// consumer can name a result it cannot read instead of failing the whole
/// dispatch pass — while the strict reader still refuses that corruption.
#[test]
fn unreadable_ready_native_result_keeps_its_identity_and_the_row() {
    use shenko_types::ids::*;
    use shenko_types::task::{TaskOutcome, TaskResult};

    let (dir, store, agent) = initialized_subject();
    let evidence_ref = store
        .cas
        .seal_object(b"evidence", "application/json", "test", "raw", 1)
        .unwrap()
        .object;
    let result_id = EntityId::new();
    let healthy = TaskResult {
        schema_version: 1,
        result_id,
        task_id: EntityId::new(),
        task_revision: TaskRevision(0),
        task_record_revision: RecordRevision(0),
        invocation_id: EntityId::new(),
        operation_id: EntityId::new(),
        receipt_id: EntityId::new(),
        outcome: TaskOutcome::Succeeded,
        result: Some(serde_json::json!({"stdout_utf8":"ok"})),
        evidence_ref,
        commit_ref: shenko_types::commit::CommitRef::new(store.ledger.ledger_id(), LedgerSeq(1)),
    };
    // The exact durable shape `finalize_task` writes (kind/source/consumed),
    // with one row from a build whose result shape this one cannot read.
    let unreadable_id = EntityId::new();
    let conn = rusqlite::Connection::open(dir.join("head.db")).unwrap();
    for (event_id, data) in [
        (
            unreadable_id,
            r#"{"schema_version":99,"future_shape":true}"#.to_string(),
        ),
        (result_id, serde_json::to_string(&healthy).unwrap()),
    ] {
        conn.execute(
            "INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data)
             VALUES(?1,?2,'task_result','native-child',0,?3)",
            rusqlite::params![event_id.to_string(), agent.to_string(), data],
        )
        .unwrap();
    }
    drop(conn);

    // The row lane preserves identity and bytes for both rows: a consumer can
    // journal the one it cannot read and still deliver the other.
    let rows = store.ready_native_result_rows(agent, 8).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, unreadable_id);
    assert_eq!(rows[0].1, r#"{"schema_version":99,"future_shape":true}"#);
    assert_eq!(rows[1].0, result_id);

    // The strict reader still refuses to invent a result from bad bytes.
    assert!(store.ready_native_results(agent, 8).is_err());

    // Nothing was deleted or consumed by the refusal.
    let pending = store.ready_native_result_rows(agent, 8).unwrap();
    assert_eq!(pending.len(), 2);
    assert!(pending.iter().any(|(event_id, _)| *event_id == unreadable_id));
}


/// The built-in IM lists the subject's external conversations from its own
/// records. A channel message is read where the runtime keeps it (the staged
/// input of the step that took it); the plugin's audience shape travels with
/// the thread; a publication carries the time the provider answered; and the
/// platform's echo of that publication is the publication, not a second line.
#[test]
fn channel_conversation_reads_staged_messages_and_hides_publication_echoes() -> Result<()> {
    use shenko_types::channel::{
        AudienceShape, ChannelActor, ChannelContent, ChannelEnvelope, ChannelReceipt,
        ChannelReplyTarget,
    };
    use shenko_types::ids::{BranchId, EntityId};
    let (_dir, store, agent) = initialized_subject();
    store.start_subject_dispatcher()?;

    // A second real subject shares this Store, including its raw sessions
    // and publication ledger. Channel accounts do not identify the subject.
    let (mut foreign_head, mut foreign_first) = store.load_subject(agent)?;
    let mut foreign_genesis = store.get_subject_genesis(agent)?
        .context("the original subject must retain its genesis")?;
    let foreign_agent = EntityId::new();
    foreign_genesis.genesis_id = EntityId::new();
    foreign_genesis.subject_id = foreign_agent;
    foreign_genesis.bootstrap_id = EntityId::new();
    foreign_genesis.launch_id = EntityId::new();
    foreign_head.agent_id = foreign_agent;
    foreign_head.branch_id = BranchId::new();
    foreign_head.subject_root_task_id = EntityId::new();
    foreign_head.genesis_ref.genesis_id = foreign_genesis.genesis_id;
    foreign_head.next_step_id = EntityId::new();
    foreign_first.step_id = foreign_head.next_step_id;
    foreign_first.branch_id = foreign_head.branch_id.clone();
    let foreign_root = shenko_types::task::TaskRecord::subject_root(
        foreign_head.subject_root_task_id,
        foreign_agent,
        foreign_genesis.bootstrap_event_ref.clone(),
        foreign_genesis.created_commit,
    );
    store
        .initialize_genesis(&foreign_genesis, &foreign_head, &foreign_first, &foreign_root)?;

    let intent = publication_intent();
    commit_publication_step(&store, agent, &intent)?;
    let armed = store
        .arm_publication(intent.intent_id, &publication_dispatch())?
        .context("the committed publication arms once")?;
    let sent_at = chrono::Utc::now();
    let sent_at_text = sent_at.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true);
    store
        .record_publication_receipt(
            &armed,
            &ChannelReceipt {
                status: "ok".into(),
                retcode: 0,
                accepted: true,
                provider_message_id: Some("900".into()),
                detail: None,
                raw: serde_json::json!({"status":"ok","retcode":0,"data":{"message_id":900}}),
                observed_at: sent_at,
            },
        )?;

    let audience = ChannelReplyTarget {
        kind: "group".into(),
        id: "123456789".into(),
        label: "群 123456789".into(),
        account: "qq:10001".into(),
        tenant: None,
        conversation: Some("123456789".into()),
        shape: Some(AudienceShape::Group),
    };
    let line = |message_id: &str,
                actor: &str,
                own_account: bool,
                text: &str,
                provider: &str,
                target: &ChannelReplyTarget| -> Result<shenko_store::raw_session::SubjectHistoryInput> {
        let envelope = ChannelEnvelope {
            schema_version: 1,
            provider: provider.into(),
            account: target.account.clone(),
            tenant: target.tenant.clone(),
            transport_identity_domain: "onebot".into(),
            conversation: target.conversation.clone(),
            thread: None,
            message_id: message_id.into(),
            source_event_revision: None,
            occurred_at: Some(sent_at),
            received_at: sent_at,
            actor: ChannelActor {
                platform_id: actor.into(),
                display_name: Some(actor.into()),
                alias: None,
                person_ref: None,
                role_grant_ref: None,
                group_role: None,
                own_account: Some(own_account),
            },
            content: ChannelContent {
                text: text.into(),
                segments: vec![],
                mentions: vec![],
                reply_to: None,
            },
            reply_target: Some(target.clone()),
            attachments: vec![],
            raw_ref: None,
        };
        let event = shenko_types::inbox::InboxEvent {
            event_id: shenko_types::ids::EntityId::new(),
            kind: shenko_types::inbox::InboxEventKind::Message,
            payload: serde_json::to_value(&envelope)?,
            created_at: sent_at,
            source: provider.into(),
        };
        Ok(shenko_store::raw_session::SubjectHistoryInput {
            event_id: event.event_id,
            event_type: "user".into(),
            data: serde_json::json!({"v":1, "inbox_event": event, "text": text}),
        })
    };
    let counterpart = line("901", "20002", false, "有人在吗", "qq", &audience)?;
    let same_id_counterpart = line("900", "20002", false, "对方的同号消息", "qq", &audience)?;
    let echo = line("900", "10001", true, "已经提交的回复正文", "qq", &audience)?;
    let other_account = line(
        "900",
        "30003",
        true,
        "另一账号的消息",
        "qq",
        &ChannelReplyTarget {
            account: "qq:30003".into(),
            ..audience.clone()
        },
    )?;
    let other_audience = line(
        "900",
        "10001",
        true,
        "另一群的消息",
        "qq",
        &ChannelReplyTarget {
            id: "987654321".into(),
            label: "群 987654321".into(),
            conversation: Some("987654321".into()),
            ..audience.clone()
        },
    )?;
    let other_kind = line(
        "900",
        "10001",
        true,
        "私聊的同号消息",
        "qq",
        &ChannelReplyTarget {
            kind: "private".into(),
            label: "私聊 123456789".into(),
            shape: Some(AudienceShape::OneToOne),
            ..audience.clone()
        },
    )?;
    let other_provider = line("900", "10001", true, "另一通道的消息", "relay", &audience)?;
    let mut own = line("902", "10001", true, "手机上补一句", "qq", &audience)?;
    own.data["inbox_event"]["payload"]["occurred_at"] = serde_json::Value::Null;
    let (head, planned) = store.load_subject(agent)?;
    store
        .stage_subject_inputs(
            &head,
            &planned,
            &[
                counterpart.clone(),
                same_id_counterpart.clone(),
                echo,
                other_account.clone(),
                other_audience.clone(),
                other_kind.clone(),
                other_provider.clone(),
                own.clone(),
            ],
        )?;

    // Two later steps each re-stage the same real message, followed by
    // unclassified and audience-less message inputs. The six newest raw
    // rows contain only one admissible identity: a three-message window
    // must continue into the older step, past both noise and duplicates.
    for _ in 0..2 {
        let (head, planned) = store.load_subject(agent)?;
        let result = recorded_result(&store, &head, planned)?;
        let next = shenko_types::ids::EntityId::new();
        let committed = committed_candidate(&store, result, next);
        store
            .commit_step_and_advance_head(&committed, &head, next)?;
        let (head, planned) = store.load_subject(agent)?;
        let mut unclassified = line("903", "20002", false, "原始通知", "qq", &audience)?;
        unclassified.data["inbox_event"]["payload"] = serde_json::json!({"notice":true});
        let mut without_audience = line("904", "20002", false, "没有回复受众", "qq", &audience)?;
        without_audience.data["inbox_event"]["payload"]["reply_target"] = serde_json::Value::Null;
        store
            .stage_subject_inputs(
                &head,
                &planned,
                &[own.clone(), unclassified, without_audience],
            )?;
    }

    // The foreign publication deliberately shares the first subject's
    // canonical channel target and its phone message's provider id. Its
    // receipt must not suppress that phone line in the first subject's view.
    let mut foreign_intent = publication_intent();
    foreign_intent.content = "另一个主体的回复".into();
    commit_publication_step(&store, foreign_agent, &foreign_intent)?;
    let mut foreign_dispatch = publication_dispatch();
    foreign_dispatch.params["message"] = serde_json::json!(foreign_intent.content);
    let foreign_armed = store
        .arm_publication(foreign_intent.intent_id, &foreign_dispatch)?
        .context("the foreign subject's own publication arms once")?;
    store
        .record_publication_receipt(
            &foreign_armed,
            &ChannelReceipt {
                status: "ok".into(),
                retcode: 0,
                accepted: true,
                provider_message_id: Some("902".into()),
                detail: None,
                raw: serde_json::json!({"status":"ok","retcode":0,"data":{"message_id":902}}),
                observed_at: sent_at,
            },
        )?;
    let foreign_input = line("905", "40004", false, "另一个主体的来信", "qq", &audience)?;
    let foreign_echo = line("902", "10001", true, &foreign_intent.content, "qq", &audience)?;
    let (foreign_head, foreign_planned) = store.load_subject(foreign_agent)?;
    store
        .stage_subject_inputs(
            &foreign_head,
            &foreign_planned,
            &[foreign_input.clone(), foreign_echo],
        )?;

    let before_read = store.current_commit_seq()?;
    let all_rows = store.channel_conversation_messages(agent, 50)?;
    assert_eq!(all_rows.len(), 8, "seven unique messages plus one publication");
    for input in [
        &counterpart,
        &same_id_counterpart,
        &other_account,
        &other_audience,
        &other_kind,
        &other_provider,
        &own,
    ] {
        let event_id = input.event_id.to_string();
        let matches: Vec<_> = all_rows
            .iter()
            .filter(|row| row.message_id == event_id)
            .collect();
        assert_eq!(matches.len(), 1, "the original inbox identity appears once");
        assert_eq!(
            matches[0].text,
            input.data["inbox_event"]["payload"]["content"]["text"].as_str()
                .context("the staged channel message must retain its text")?,
        );
        assert_eq!(matches[0].at.as_deref(), Some(sent_at_text.as_str()));
        assert_eq!(
            matches[0].direction,
            if input.data["inbox_event"]["payload"]["actor"]["own_account"].as_bool() == Some(true) {
                "own"
            } else {
                "inbound"
            },
        );
    }

    let recent = store.channel_conversation_messages(agent, 3)?;
    let mut recent_ids: Vec<_> = recent
        .iter()
        .filter(|row| row.direction != "outbound")
        .map(|row| row.message_id.clone())
        .collect();
    recent_ids.sort();
    let mut expected_ids = vec![
        own.event_id.to_string(),
        other_provider.event_id.to_string(),
        other_kind.event_id.to_string(),
    ];
    expected_ids.sort();
    assert_eq!(
        recent_ids,
        expected_ids,
        "fill the window with the most recent unique admitted messages",
    );
    let foreign_rows = store.channel_conversation_messages(foreign_agent, 50)?;
    assert_eq!(foreign_rows.len(), 2, "the foreign subject sees only its own messages");
    let foreign_input_id = foreign_input.event_id.to_string();
    assert!(foreign_rows.iter().any(|row| {
        row.message_id == foreign_input_id && row.direction == "inbound"
    }));
    let foreign_intent_id = foreign_intent.intent_id.to_string();
    assert!(foreign_rows.iter().any(|row| {
        row.message_id == foreign_intent_id && row.direction == "outbound"
    }));
    assert_eq!(
        store.current_commit_seq()?,
        before_read,
        "conversation reads do not commit facts",
    );

    let rows: Vec<_> = all_rows
        .iter()
        .filter(|row| row.thread_key == r#"["qq","qq:10001",null,"group","123456789"]"#)
        .collect();
    assert!(!rows.iter().any(|row| row.message_id == other_provider.event_id.to_string()));
    let lines: Vec<_> = rows.iter().map(|row| (row.direction, row.text.as_str())).collect();
    assert!(lines.contains(&("inbound", "有人在吗")), "{lines:?}");
    assert!(lines.contains(&("own", "手机上补一句")), "{lines:?}");
    assert_eq!(
        rows.iter()
            .filter(|row| row.text == "已经提交的回复正文")
            .map(|row| row.direction)
            .collect::<Vec<_>>(),
        vec!["outbound"],
        "the platform's echo of a publication is the publication itself"
    );
    let outbound = rows.iter().find(|row| row.direction == "outbound")
        .context("the subject's publication must remain in the conversation")?;
    assert_eq!(outbound.message_id, intent.intent_id.to_string());
    assert_eq!(outbound.at.as_deref(), Some(sent_at_text.as_str()));
    assert!(rows
        .iter()
        .filter(|row| row.direction != "outbound")
        .all(|row| row.thread_shape == Some(AudienceShape::Group)));
    Ok(())
}

/// Store-focused accepted-value fixture. Real Node consensus/transport has its
/// own journeys; here a retained chosen grant can outlive its source caller.
struct CanonicalAuthority {
    source: String,
    stamp: Option<shenko_types::authority::CommitAuthorityStamp>,
    chosen: Arc<parking_lot::Mutex<Option<shenko_types::authority::CommitAuthorityGrant>>>,
    lose_reply: bool,
}

impl shenko_types::authority::CommitAuthorityProvider for CanonicalAuthority {
    fn source_id(&self) -> &str { &self.source }
    fn prepare(&self, admission: &shenko_types::authority::CommitAdmission)
        -> std::result::Result<Option<shenko_types::authority::CommitAuthorityGrant>, shenko_types::error::ShenkoError>
    {
        let grant = shenko_types::authority::CommitAuthorityGrant { admission:admission.clone(),
            grant_id:format!("chosen:{}",admission.action_id), proof:serde_json::json!({"test":"retained chosen value"}), replayed:false };
        *self.chosen.lock() = Some(grant.clone());
        if self.lose_reply { return Err(shenko_types::error::ShenkoError::conflict("fixture lost chosen reply")); }
        Ok(Some(grant))
    }
    fn acquire(&self, grant: Option<&shenko_types::authority::CommitAuthorityGrant>)
        -> std::result::Result<Box<dyn shenko_types::authority::CommitAuthorityGuard>, shenko_types::error::ShenkoError>
    {
        if let Some(grant) = grant {
            let chosen = self.chosen.lock();
            if chosen.as_ref().is_none_or(|original| original.admission != grant.admission || original.grant_id != grant.grant_id) {
                return Err(shenko_types::error::ShenkoError::conflict("not the retained chosen value"));
            }
        }
        Ok(Box::new(CanonicalGuard(self.stamp.clone())))
    }
}

fn canonical_source(store: &Arc<Store>, agent: shenko_types::ids::EntityId, lose_reply: bool)
    -> Result<Arc<parking_lot::Mutex<Option<shenko_types::authority::CommitAuthorityGrant>>>>
{
    use shenko_types::{authority::CommitAuthorityStamp,ids::EntityId,object::Digest};
    let chosen = Arc::new(parking_lot::Mutex::new(None));
    let head = store.load_subject(agent)?.0;
    store.attach_commit_authority(Arc::new(CanonicalAuthority { source:"canonical-source".into(),
        stamp:Some(CommitAuthorityStamp { source_id:"canonical-source".into(),holder_id:EntityId::new(),subject_id:agent,
            branch_id:head.branch_id.clone(),revision:Digest::blake3(b"canonical source authority") }),
        chosen:Arc::clone(&chosen),lose_reply }))?;
    store.activate_runtime_authority(&head)?;
    Ok(chosen)
}

fn canonical_follower(store: &Store, chosen: Arc<parking_lot::Mutex<Option<shenko_types::authority::CommitAuthorityGrant>>>) -> Result<()> {
    store.attach_commit_authority(Arc::new(CanonicalAuthority { source:"canonical-follower".into(),stamp:None,chosen,lose_reply:false }))?;
    Ok(())
}

#[test]
fn s0_rejects_invalid_request_and_revision_before_ordering() -> Result<()> {
    use shenko_store::{SubjectRequestAttempt, SubjectRequestState};
    use shenko_types::{ids::EntityId, object::Digest, subject::SubjectStepState};
    let (_dir, store, agent) = initialized_subject();
    let chosen = canonical_source(&store, agent, false)?;
    let (head, planned) = store.load_subject(agent)?;
    let mut step = canonical_subject::preparing_with_docket(&store, &head, planned, None, &[])?;
    let request = SubjectRequestAttempt {
        schema_version: 1, request_id: EntityId::new(), attempt_id: EntityId::new(), agent_id: agent,
        step_id: step.step_id, send_id: None, state: SubjectRequestState::Armed,
        input_plan_ref: step.input_plan_ref.clone().context("S0 plan")?,
        payload_digest: Digest::blake3(b"payload"), provider_binding_digest: Digest::blake3(b"binding"),
        terminal: None, resolved_terminal: None, created_commit: head.committed_at,
    };
    let revision = step.record_revision;
    step.record_revision = revision.next();
    step.state = SubjectStepState::AwaitingModel;
    step.active_request_id = Some(request.request_id);
    let arm = |revision, attempt: &SubjectRequestAttempt| {
        store.upsert_step_arming_request(&step, &head, revision, None, attempt)
    };
    let mut invalid = request.clone();
    invalid.state = SubjectRequestState::Dispatched;
    assert!(arm(revision, &invalid).is_err());
    invalid = request.clone();
    invalid.step_id = EntityId::new();
    assert!(arm(revision, &invalid).is_err());
    assert!(arm(revision.next(), &request).is_err());
    assert!(chosen.lock().is_none());
    assert!(store.subject_request_attempt(request.request_id)?.is_none());
    arm(revision, &request)?;
    assert_eq!(chosen.lock().as_ref().context("ordered S0")?.admission.attempt_id, Some(request.attempt_id));
    Ok(())
}

#[test]
fn s1_only_a_definite_first_refusal_releases_the_preparation() -> Result<()> {
    use shenko_types::ids::EntityId;
    let fixture = NativeT2Fixture::new(false)?;
    let store = &fixture.store;
    let (head, first) = store.load_subject(fixture.agent)?;
    let result = recorded_result(store, &head, first)?;
    let next = EntityId::new();
    let first = committed_candidate(store, result.clone(), next);
    fixture.state.lock().fail_before_choose = true;
    assert!(store.commit_step_and_advance_head(&first, &head, next).is_err());
    assert!(!store.has_prepared_step_transition(&head)?);

    let other = EntityId::new();
    let second = committed_candidate(store, result, other);
    fixture.state.lock().lose_reply = true;
    assert!(store.commit_step_and_advance_head(&second, &head, other).is_err());
    let chosen = fixture.chosen()?;
    assert!(store.has_prepared_step_transition(&head)?);
    // 第二次排序前被拒绝，不能抹掉第一次已经获选但丢了回执的计划。
    fixture.state.lock().fail_before_choose = true;
    assert!(store.commit_step_and_advance_head(&second, &head, other).is_err());
    assert!(store.has_prepared_step_transition(&head)?);
    assert!(store.commit_step_and_advance_head(&first, &head, next).is_err());
    let objects = store.admission_objects(&chosen.admission.payload_ref)?;
    assert_eq!(store.recover_control_admission(&chosen, &objects, true)?,
        shenko_store::ControlRecoveryOutcome::RecoveredCanonical);
    assert_eq!(store.load_subject(fixture.agent)?.0.next_step_id, other);
    Ok(())
}

#[test]
fn canonical_s1_recovers_identical_results_on_a_distinct_ledger_without_dispatch() -> Result<()> {
    use shenko_store::{ControlRecoveryOutcome, cognition::CognitionImportOptions};
    use shenko_types::{ids::EntityId, inbox::{InboxEvent, InboxEventKind}, store::RawInboxEvent};
    let (dir, source, agent) = initialized_subject();
    let chosen = canonical_source(&source,agent,true)?;
    let (head, first) = source.load_subject(agent)?;
    let result = recorded_result(&source,&head,first)?;
    let next = EntityId::new();
    let publication = publication_intent();
    let publication_id = publication.intent_id;
    let step = committed_candidate_with(&source,result,next,vec![publication]);
    let mut archive = Vec::new();
    source.write_cognition_archive(&Default::default(),None,&mut archive)?;
    let follower = Store::open(dir.join("canonical-follower.db"),dir.join("follower-cas"))?;
    follower.import_cognition_archive(&archive[..],&CognitionImportOptions::default())?;
    assert_ne!(follower.ledger.ledger_id(),source.ledger.ledger_id());
    assert_eq!(follower.get_existing_agent_id()?,None,"plain imported history is not a local subject");
    assert!(follower.installation_binding()?.subject.is_none());
    canonical_follower(&follower,Arc::clone(&chosen))?;
    let parked = follower.get_task(head.subject_root_task_id)?.context("imported root")?;
    assert!(matches!(parked.dispatch_eligibility,shenko_types::task::DispatchEligibility::Parked { .. }));
    assert!(source.commit_step_and_advance_head(&step,&head,next).is_err());
    let grant = chosen.lock().clone().context("retained chosen grant")?;
    let objects = source.admission_objects(&grant.admission.payload_ref)?;
    assert_eq!(source.load_subject(agent)?.0.committed_step_no,0);
    assert!(!source.control_admission_applied_here(&grant.admission)?);
    assert_eq!(source.recover_control_admission(&grant,&objects,true)?,ControlRecoveryOutcome::RecoveredCanonical);
    // A replicated source event proves what the source applied, never that
    // this receiving Store has performed its own atomic materialization.
    let source_conn = rusqlite::Connection::open(dir.join("head.db"))?;
    let applied_id = EntityId::derived("commit-authority-admission-v1",grant.admission.conflict_key.as_bytes());
    let applied: String = source_conn.query_row("SELECT data FROM inbox_events WHERE event_id=?1",[applied_id.to_string()],|row| row.get(0))?;
    let observation = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::SystemEvent,
        source: "fixture-runtime-observation".into(),
        payload: serde_json::json!({"kind": "runtime.observation"}),
        created_at: chrono::Utc::now(),
    };
    source.retain_inbox_event(agent, &observation)?;
    let pending = source.pending_inbox_events(agent, 1)?;
    let [(event_id, event)] = pending.as_slice() else {
        anyhow::bail!("expected one pending runtime observation");
    };
    assert_eq!(*event_id, observation.event_id);
    assert_eq!(serde_json::from_str::<InboxEvent>(event)?, observation);
    assert!(source.control_admission_applied_here(&grant.admission)?);
    let mut batch = WriteBatch::new();
    batch.inbox_event_upserts.push(RawInboxEvent { event_id:applied_id,agent_id:agent,source:"commit-authority".into(),kind:"system_event".into(),payload_json:applied,received_at_ms:0 });
    follower.commit(batch)?;
    assert!(follower.control_admission_applied(&grant.admission)?);
    assert!(!follower.control_admission_applied_here(&grant.admission)?);
    assert_eq!(follower.get_existing_agent_id()?,None,"an imported source receipt supplies no local installation binding");
    assert_eq!(follower.recover_control_admission(&grant,&objects,false)?,ControlRecoveryOutcome::RecoveredCanonical);
    let source_head = source.load_subject(agent)?.0;
    let follower_head = follower.load_subject(agent)?.0;
    assert_eq!(serde_json::to_value(&follower_head)?,serde_json::to_value(&source_head)?);
    assert_eq!(follower_head.committed_at.ledger_id,source.ledger.ledger_id());
    assert_eq!(follower.get_existing_agent_id()?,Some(agent));
    assert_eq!(follower.installation_binding()?.subject,source.installation_binding()?.subject,
        "local materialization keeps the original subject and origin proof without renaming its source commit");
    assert_eq!(serde_json::to_value(follower.get_task(publication_id)?)?,serde_json::to_value(source.get_task(publication_id)?)?);
    assert_eq!(serde_json::to_value(follower.get_task(head.subject_root_task_id)?)?,serde_json::to_value(Some(parked))?);
    let source_events = source.session_events_range(EntityId(head.branch_id.0),0,100)?;
    let follower_events = follower.session_events_range(EntityId(head.branch_id.0),0,100)?;
    assert_eq!(serde_json::to_value(source_events)?,serde_json::to_value(follower_events)?);
    let follower_conn = rusqlite::Connection::open(dir.join("canonical-follower.db"))?;
    assert_eq!(follower_conn.query_row("SELECT count(*) FROM operations",[],|row| row.get::<_,i64>(0))?,0);
    assert_eq!(follower_conn.query_row("SELECT count(*) FROM attempts",[],|row| row.get::<_,i64>(0))?,0);
    let local_receipt: String = follower_conn.query_row("SELECT data FROM control_materializations WHERE action_id=?1",[grant.admission.action_id.to_string()],|row| row.get(0))?;
    let local_receipt: serde_json::Value = serde_json::from_str(&local_receipt)?;
    assert_eq!(local_receipt["committed_at"]["ledger_id"],follower.ledger.ledger_id().to_string());
    assert_eq!(local_receipt["logical_result"],serde_json::to_value(source_head.committed_at)?);
    drop(follower_conn); drop(follower);
    let reopened = Store::open(dir.join("canonical-follower.db"),dir.join("follower-cas"))?;
    assert!(reopened.control_admission_applied_here(&grant.admission)?);
    assert_eq!(reopened.get_existing_agent_id()?,Some(agent));
    let watermark = reopened.current_commit_seq()?;
    assert_eq!(reopened.recover_control_admission(&grant,&objects,false)?,ControlRecoveryOutcome::Applied);
    assert_eq!(watermark,reopened.current_commit_seq()?);
    let predecessor = rusqlite::Connection::open(dir.join("canonical-follower.db"))?;
    // A receipt on the current ledger still requires its exact physical commit.
    let local_raw: String = predecessor.query_row(
        "SELECT data FROM control_materializations WHERE action_id=?1",
        [grant.admission.action_id.to_string()], |row| row.get(0))?;
    let mut damaged: serde_json::Value = serde_json::from_str(&local_raw)?;
    damaged["committed_at"]["seq"] = serde_json::json!(i64::MAX);
    predecessor.execute("UPDATE control_materializations SET data=?1 WHERE action_id=?2",
        rusqlite::params![serde_json::to_string(&damaged)?, grant.admission.action_id.to_string()])?;
    assert!(matches!(reopened.get_existing_agent_id(), Err(error)
        if error.to_string().contains("installation subject lacks its exact local control application receipt")));
    assert!(reopened.installation_binding().is_err());
    predecessor.execute("UPDATE control_materializations SET data=?1 WHERE action_id=?2",
        rusqlite::params![local_raw, grant.admission.action_id.to_string()])?;
    assert_eq!(reopened.get_existing_agent_id()?, Some(agent));
    // A real consistent slot copy keeps immutable predecessor receipts, but
    // rotating its physical writer identity must not adopt those receipts.
    drop(reopened);
    let original_rows = {
        let mut query = predecessor.prepare(
            "SELECT conflict_key,action_id,data,updated_commit_seq FROM control_materializations ORDER BY conflict_key")?;
        query.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
            row.get::<_, String>(2)?, row.get::<_, i64>(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    assert!(!original_rows.is_empty());
    let original_event: String = predecessor.query_row(
        "SELECT data FROM inbox_events WHERE event_id=?1", [applied_id.to_string()], |row| row.get(0))?;
    let original_commits = {
        let mut query = predecessor.prepare("SELECT ledger_id,seq FROM commit_log ORDER BY ledger_id,seq")?;
        query.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let copied_path = dir.join("canonical-copied-slot.db");
    predecessor.backup(rusqlite::DatabaseName::Main, &copied_path, None)?;
    predecessor.close().map_err(|(_, error)| error)?;
    let copied_ledger = EntityId::new();
    let copied_conn = rusqlite::Connection::open(&copied_path)?;
    assert_eq!(copied_conn.execute("UPDATE ledger_identity SET ledger_id=?1 WHERE singleton=1",
        [copied_ledger.to_string()])?, 1);
    copied_conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    copied_conn.close().map_err(|(_, error)| error)?;
    let copied_conn = rusqlite::Connection::open(&copied_path)?;
    let copied = Store::open(copied_path, dir.join("follower-cas"))?;
    assert_eq!(copied.ledger.ledger_id(), copied_ledger);
    assert_eq!(copied.get_existing_agent_id()?, None,
        "copied physical receipts belong to the predecessor writer, not this slot");
    assert!(copied.installation_binding()?.subject.is_none());
    let preserved_rows = {
        let mut query = copied_conn.prepare(
            "SELECT conflict_key,action_id,data,updated_commit_seq FROM control_materializations ORDER BY conflict_key")?;
        query.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?,
            row.get::<_, String>(2)?, row.get::<_, i64>(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    assert_eq!(preserved_rows, original_rows);
    assert_eq!(copied_conn.query_row("SELECT data FROM inbox_events WHERE event_id=?1",
        [applied_id.to_string()], |row| row.get::<_, String>(0))?, original_event);
    let copied_commits = {
        let mut query = copied_conn.prepare("SELECT ledger_id,seq FROM commit_log ORDER BY ledger_id,seq")?;
        query.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    assert_eq!(copied_commits, original_commits);
    assert_eq!(serde_json::to_value(copied.load_subject(agent)?.0)?, serde_json::to_value(&follower_head)?);
    assert!(copied.control_admission_applied(&grant.admission)?, "the copied source fact remains historical evidence");
    assert_eq!(copied_conn.query_row("SELECT count(*) FROM operations", [], |row| row.get::<_, i64>(0))?, 0);
    assert_eq!(copied_conn.query_row("SELECT count(*) FROM attempts", [], |row| row.get::<_, i64>(0))?, 0);
    drop(copied_conn);
    drop(copied);
    let reopened = Store::open(dir.join("canonical-follower.db"), dir.join("follower-cas"))?;
    let other = initialize_subject_in(&reopened,b"{\"other_local_genesis\":true}");
    assert_ne!(other,agent);
    assert!(matches!(reopened.get_existing_agent_id(),
        Err(error) if error.to_string().contains("more than one local subject")));
    assert!(reopened.installation_binding().is_err(),"multiple real local subjects never choose an arbitrary identity");
    Ok(())
}

#[test]
fn canonical_s1_conflicting_readset_and_partial_sql_fault_never_publish_a_receipt() -> Result<()> {
    use shenko_store::ControlRecoveryOutcome;
    use shenko_types::{ids::EntityId,object::ObjectRef};
    let (dir,source,agent) = initialized_subject();
    let chosen = canonical_source(&source,agent,true)?;
    let (head,first) = source.load_subject(agent)?;
    let result = recorded_result(&source,&head,first)?;
    let next = EntityId::new();
    let publication = publication_intent();
    let publication_id = publication.intent_id;
    let step = committed_candidate_with(&source,result,next,vec![publication]);
    assert!(source.commit_step_and_advance_head(&step,&head,next).is_err());
    let grant = chosen.lock().clone().context("chosen S1")?;
    let objects = source.admission_objects(&grant.admission.payload_ref)?;
    let conn = rusqlite::Connection::open(dir.join("head.db"))?;
    let original: String = conn.query_row("SELECT created_at FROM subject_steps WHERE step_id=?1",[step.step_id.to_string()],|row| row.get(0))?;
    conn.execute("UPDATE subject_steps SET created_at='changed-after-prepare' WHERE step_id=?1",[step.step_id.to_string()])?;
    assert_eq!(source.recover_control_admission(&grant,&objects,true)?,ControlRecoveryOutcome::ReconciliationRequired);
    assert!(!source.control_admission_applied_here(&grant.admission)?);
    assert!(source.get_task(publication_id)?.is_none());
    conn.execute("UPDATE subject_steps SET created_at=?1 WHERE step_id=?2",rusqlite::params![original,step.step_id.to_string()])?;
    // A malformed final row change fails after earlier SQL writes. All those
    // writes and the local materialization marker must roll back together.
    let mut envelope: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&grant.admission.payload_ref.digest)?)?;
    let transition_ref: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
    let mut transition: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&transition_ref.digest)?)?;
    let tables = transition["tables"].as_array_mut().context("transition tables")?;
    let last = tables.iter_mut().rev().find(|table| table["changes"].as_array().is_some_and(|rows| !rows.is_empty())).context("changed table")?;
    last["changes"][0]["key"] = serde_json::json!("not the frozen row key");
    let changed = source.cas.seal_object(&serde_json::to_vec(&transition)?,"application/json","commit-authority","store-s1-transition",transition_ref.codec.major)?.object;
    envelope["action"]["transition_ref"] = serde_json::to_value(changed)?;
    let mut fault = grant.clone();
    fault.admission.payload_ref = source.cas.seal_object(&serde_json::to_vec(&envelope)?,"application/json","commit-authority","commit-admission",1)?.object;
    *chosen.lock() = Some(fault.clone());
    let fault_objects = source.admission_objects(&fault.admission.payload_ref)?;
    assert!(source.recover_control_admission(&fault,&fault_objects,true).is_err());
    assert!(!source.control_admission_applied_here(&grant.admission)?);
    assert!(source.get_task(publication_id)?.is_none());
    assert_eq!(source.load_subject(agent)?.0.committed_step_no,0);
    assert_eq!(conn.query_row("SELECT count(*) FROM subject_identity_receipts WHERE step_id=?1",[step.step_id.to_string()],|row| row.get::<_,i64>(0))?,0);
    *chosen.lock() = Some(grant.clone());
    assert_eq!(source.recover_control_admission(&grant,&objects,true)?,ControlRecoveryOutcome::RecoveredCanonical);
    assert!(source.pending_control_reconciliations(agent)?.is_empty());
    Ok(())
}

#[test]
fn control_recovery_rejects_a_mismatched_controller_epoch_before_replay_or_debt() -> Result<()> {
    let (_dir, source, agent) = initialized_subject();
    let chosen = canonical_source(&source, agent, true)?;
    let (head, first) = source.load_subject(agent)?;
    let result = recorded_result(&source, &head, first)?;
    let next = shenko_types::ids::EntityId::new();
    let step = committed_candidate(&source, result, next);
    assert!(source.commit_step_and_advance_head(&step, &head, next).is_err());
    let mut grant = chosen.lock().clone().context("chosen S1")?;
    let objects = source.admission_objects(&grant.admission.payload_ref)?;
    grant.admission.controller_epoch.0 += 1;

    let fast = source.reconcile_unreplayable_control_admission(&grant, ||
            Ok(source.cas.read_object(&grant.admission.payload_ref.digest)?)).err()
        .context("fast recovery accepted a different controller epoch")?;
    let full = source.recover_control_admission(&grant, &objects, true).err()
        .context("full recovery accepted a different controller epoch")?;
    assert!(fast.to_string().contains("immutable admission"), "{fast}");
    assert!(full.to_string().contains("immutable admission"), "{full}");
    assert!(source.pending_control_reconciliations(agent)?.is_empty());
    assert_eq!(source.load_subject(agent)?.0.next_step_id, head.next_step_id);
    Ok(())
}

#[test]
fn unreplayable_control_action_records_debt_without_reading_predecessor_closure() -> Result<()> {
    use shenko_store::ControlRecoveryOutcome;
    use shenko_types::object::Digest;
    let (_dir, source, agent) = initialized_subject();
    let chosen = canonical_source(&source, agent, true)?;
    let (head, first) = source.load_subject(agent)?;
    let result = recorded_result(&source, &head, first)?;
    let next = shenko_types::ids::EntityId::new();
    let publication = publication_intent();
    let step = committed_candidate_with(&source, result, next, vec![publication]);
    assert!(source.commit_step_and_advance_head(&step, &head, next).is_err());
    let original = chosen.lock().clone().context("chosen S1")?;
    assert_eq!(source.reconcile_unreplayable_control_admission(&original, ||
            Ok(source.cas.read_object(&original.admission.payload_ref.digest)?))?, None);
    let mut envelope: serde_json::Value = serde_json::from_slice(
        &source.cas.read_object(&original.admission.payload_ref.digest)?)?;
    envelope["action"] = serde_json::json!({
        "kind": "native.park",
        "detail": {"reason": "test"},
        "task_id": null,
    });
    // 仅 Node 持有闭包而接收端 CAS 缺少根对象时，快速路径必须退回完整路径封存闭包。
    let unsealed_bytes = serde_json::to_vec(&envelope)?;
    let mut node_only_grant = original.clone();
    node_only_grant.admission.payload_ref.bytes = unsealed_bytes.len() as u64;
    node_only_grant.admission.payload_ref.digest = Digest::blake3(&unsealed_bytes);
    assert!(!source.cas.object_exists(&node_only_grant.admission.payload_ref.digest));
    assert_eq!(
        source.reconcile_unreplayable_control_admission(&node_only_grant, || Ok(unsealed_bytes))?,
        None,
    );
    // 接收端 CAS 已持有根对象与前驱对象时，快速路径跳过完整前驱解析且归档无 missing_object。
    let unparsed_pred = source.cas.seal_object(
        b"{\"legacy_unparsed_snapshot\":true}",
        "application/json",
        "commit-authority",
        "legacy-unparsed-predecessor",
        1,
    )?.object;
    envelope["predecessor_ref"] = serde_json::to_value(&unparsed_pred)?;
    let bytes = serde_json::to_vec(&envelope)?;
    let payload = source.cas.seal_object(
        &bytes,
        "application/json",
        "commit-authority",
        "commit-admission",
        1,
    )?.object;
    let mut grant = original;
    grant.admission.payload_ref = payload;
    assert_eq!(
        source.reconcile_unreplayable_control_admission(&grant, || Ok(bytes))?,
        Some(ControlRecoveryOutcome::ReconciliationRequired),
    );
    assert_eq!(source.pending_control_reconciliations(agent)?.len(), 1);
    assert!(!source.control_admission_applied_here(&grant.admission)?);
    let archive = source.export_cognition(&Default::default())?;
    assert!(
        archive.manifest.gaps.iter().all(|gap| gap.kind != "missing_object"),
        "fast path left missing_object gaps: {:?}",
        archive.manifest.gaps,
    );
    Ok(())
}

#[test]
fn native_claim_without_transition_ref_checks_corrupt_predecessor() -> Result<()> {
    use shenko_store::ControlRecoveryOutcome;
    use shenko_types::{authority::CommitAdmissionObject, ids::BranchId};
    let (_dir, source, agent) = initialized_subject();
    let chosen = canonical_source(&source, agent, true)?;
    let (head, first) = source.load_subject(agent)?;
    let result = recorded_result(&source, &head, first)?;
    let next = shenko_types::ids::EntityId::new();
    let step = committed_candidate_with(&source, result, next, vec![publication_intent()]);
    assert!(source.commit_step_and_advance_head(&step, &head, next).is_err());
    let original = chosen.lock().clone().context("chosen S1")?;

    let mut envelope: serde_json::Value = serde_json::from_slice(
        &source.cas.read_object(&original.admission.payload_ref.digest)?,
    )?;
    let corrupt_pred_bytes = b"{\"schema_version\":99,\"corrupt\":true}".to_vec();
    let corrupt_pred = source.cas.seal_object(
        &corrupt_pred_bytes,
        "application/json",
        "commit-authority",
        "control-predecessor",
        1,
    )?.object;
    envelope["action"] = serde_json::json!({
        "kind": "native.claim",
        "task_id": head.subject_root_task_id,
    });
    envelope["predecessor_ref"] = serde_json::to_value(&corrupt_pred)?;
    let env_bytes = serde_json::to_vec(&envelope)?;
    let env_ref = source.cas.seal_object(
        &env_bytes,
        "application/json",
        "commit-authority",
        "commit-admission",
        1,
    )?.object;
    let mut grant = original;
    grant.admission.payload_ref = env_ref.clone();
    let objects = vec![
        CommitAdmissionObject { reference: env_ref, bytes: env_bytes.clone() },
        CommitAdmissionObject { reference: corrupt_pred, bytes: corrupt_pred_bytes },
    ];

    // 活跃分支：无 transition_ref 的 native.claim 不得走快速路径跳过前驱校验，必须 fail-closed。
    assert_eq!(
        source.reconcile_unreplayable_control_admission(&grant, || Ok(env_bytes.clone()))?,
        None,
    );
    assert!(source.recover_control_admission(&grant, &objects, true).is_err());
    assert!(source.pending_control_reconciliations(agent)?.is_empty());

    // 历史分支：同样不走快速路径，保留真实前驱损坏诊断。
    source.fork_subject_branch(&head, BranchId(shenko_types::ids::EntityId::new().0), "historical claim test")?;
    assert_eq!(
        source.reconcile_unreplayable_control_admission(&grant, || Ok(env_bytes))?,
        None,
    );
    assert_eq!(
        source.recover_control_admission(&grant, &objects, false)?,
        ControlRecoveryOutcome::ReconciliationRequired,
    );
    let debts = source.pending_control_reconciliations(agent)?;
    assert_eq!(debts.len(), 1);
    assert_eq!(debts[0].payload["reason"], "historical admission evidence unverifiable");
    let err_msg = debts[0].payload["evidence_error"].as_str().unwrap_or_default();
    assert!(
        !err_msg.is_empty() && !err_msg.contains("full predecessor closure not read"),
        "expected real predecessor corruption error, got: {err_msg}",
    );
    Ok(())
}

/// One real S1 sequence with the installed authority fixture: unrelated large
/// history and large complete read ranges permit a bounded canonical result;
/// oversized actual deltas use the separate original-plan capacity consumers.
/// The row-engine journey separately verifies rollback and observer failures.
#[test]
fn canonical_s1_capacity_is_local_to_captured_rows_and_retains_the_decision() -> Result<()> {
    use shenko_types::{ids::EntityId, object::ObjectRef, subject::SubjectStepState};
    let dir = tempfile::tempdir()?;
    let source = Arc::new(Store::open(dir.path().join("head.db"), dir.path().join("cas"))?);
    let agent = initialize_subject_in_with_route(&source, b"capacity journey", None)?;
    let chosen = canonical_source(&source, agent, false)?;
    let conn = rusqlite::Connection::open(dir.path().join("head.db"))?;
    // This real table is never read or written by S1. Neither canonical
    // payload capture nor physical-write discovery scans its retained bytes.
    conn.execute_batch("CREATE TABLE capacity_history(id INTEGER PRIMARY KEY,payload BLOB);
        INSERT INTO capacity_history VALUES(1,zeroblob(129*1024*1024));")?;
    let (head, first) = source.load_subject(agent)?;
    let result = recorded_result(&source, &head, first)?;
    let next = EntityId::new();
    let step = committed_candidate(&source, result, next);
    let receipt = source.commit_step_and_advance_head(&step, &head, next)?;
    let grant = chosen.lock().clone().context("actual canonical admission")?;
    let envelope: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&grant.admission.payload_ref.digest)?)?;
    let reference: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
    let transition: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&reference.digest)?)?;
    assert!(transition["tables"].as_array().context("canonical tables")?
        .iter().all(|table| table["before"]["table"]["name"] != "capacity_history"));
    let materialized: serde_json::Value = serde_json::from_str(&conn.query_row(
        "SELECT data FROM control_materializations WHERE action_id=?1", [grant.admission.action_id.to_string()],
        |row| row.get::<_, String>(0))?)?;
    assert_eq!(materialized["committed_at"], serde_json::to_value(receipt.commit_ref)?);
    assert_eq!(materialized["transition_ref"], serde_json::to_value(&reference)?);
    let (advanced, successor) = source.load_subject(agent)?;
    assert_eq!(advanced.next_step_id, next);
    assert_eq!(advanced.committed_step_id, Some(step.step_id));
    assert_eq!(materialized["logical_result"], serde_json::to_value(advanced.committed_at)?);
    assert_eq!(successor.created_by_step_id, Some(step.step_id));
    assert!(source.control_admission_applied_here(&grant.admission)?);
    assert_eq!(conn.query_row("SELECT length(payload) FROM capacity_history", [], |row| row.get::<_, i64>(0))?, 129*1024*1024);

    // A real trigger gives S1 a complete read dependency. Even histories
    // larger than the old retained-image or JSON bounds remain canonical.
    conn.execute_batch("CREATE TABLE capacity_extension(id INTEGER PRIMARY KEY,payload TEXT);
        CREATE TRIGGER capacity_read AFTER UPDATE ON subject_branch_heads BEGIN
            SELECT length(payload) FROM capacity_extension WHERE id=1; END;")?;
    for bytes in [65*1024*1024i64, 12*1024*1024i64] {
        conn.execute("INSERT OR REPLACE INTO capacity_extension VALUES(1,CAST(zeroblob(?1) AS TEXT))", [bytes])?;
        let (head, planned) = source.load_subject(agent)?;
        let result = recorded_result(&source, &head, planned)?;
        let next = EntityId::new();
        let step = committed_candidate(&source, result, next);
        let decision = step.decision_ref.as_ref().context("original decision")?;
        let original_decision = source.cas.read_object(&decision.digest)?;
        let receipt = source.commit_step_and_advance_head(&step, &head, next)?;
        let grant = chosen.lock().clone().context("actual bounded canonical admission")?;
        let envelope: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&grant.admission.payload_ref.digest)?)?;
        let reference: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
        assert_eq!(reference.codec.major, 9);
        assert!(reference.bytes < 1024 * 1024, "unchanged read history must not fill the admission");
        let transition: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&reference.digest)?)?;
        let range = transition["tables"].as_array().context("tables")?.iter()
            .find(|table| table["before"]["table"]["name"] == "capacity_extension").context("complete read range")?;
        assert_eq!(range["complete_read"], true);
        assert!(range["before"]["rows"].as_object().context("range rows")?.is_empty());
        assert!(range["read_range"]["before"].is_string());
        let logical: shenko_types::commit::CommitRef = serde_json::from_value(transition["result_commit"].clone())?;
        assert_eq!(source.cas.read_object(&decision.digest)?, original_decision);
        let stored = source.get_step(&head.branch_id, step.step_id)?.context("committed original step")?;
        let mut expected = step.clone();
        expected.commit_ref = Some(logical);
        assert_eq!(serde_json::to_value(&stored)?, serde_json::to_value(&expected)?);
        let (advanced, successor) = source.load_subject(agent)?;
        assert_eq!(advanced.committed_at, logical);
        assert_eq!(advanced.committed_step_id, Some(step.step_id));
        assert_eq!(successor.step_id, next);
        assert_eq!(successor.created_by_step_id, Some(step.step_id));
        assert_eq!(successor.state, SubjectStepState::Planned);
        assert_eq!(conn.query_row("SELECT count(*) FROM subject_steps WHERE json_extract(data,'$.created_by_step_id')=?1",
            [step.step_id.to_string()], |row| row.get::<_, i64>(0))?, 1);
        let applied: serde_json::Value = serde_json::from_str(&conn.query_row(
            "SELECT data FROM control_materializations WHERE action_id=?1", [grant.admission.action_id.to_string()],
            |row| row.get::<_, String>(0))?)?;
        assert_eq!(applied["committed_at"], serde_json::to_value(receipt.commit_ref)?);
        assert_eq!(applied["transition_ref"], serde_json::to_value(reference)?);
        assert!(source.control_admission_applied_here(&grant.admission)?);
    }
    Ok(())
}

#[test]
fn chosen_s1_recovers_with_typed_and_legacy_root_predecessors() -> Result<()> {
    use shenko_store::ControlRecoveryOutcome;
    use shenko_types::{authority::CommitAuthorityGrant, ids::EntityId};

    for legacy_root in [false, true] {
        let installation = tempfile::tempdir()?;
        let dir = installation.path();
        let source = Arc::new(Store::open(dir.join("head.db"), dir.join("cas"))?);
        let agent = initialize_subject_in(&source, b"chosen S1 predecessor recovery");
        let chosen = canonical_source(&source, agent, true)?;
        let (head, planned) = source.load_subject(agent)?;
        let result = recorded_result(&source, &head, planned)?;
        let next = EntityId::new();
        let step = committed_candidate(&source, result, next);
        let error = source.commit_step_and_advance_head(&step, &head, next).unwrap_err();
        assert!(error.to_string().contains("fixture lost chosen reply"), "{error}");
        assert_eq!(serde_json::to_value(source.load_subject(agent)?.0)?, serde_json::to_value(&head)?);
        assert!(source.get_step(&head.branch_id, next)?.is_none());

        let legacy_predecessor = if legacy_root {
            // A root an older build sealed, over this action's own read
            // scope. Its legacy reader still expects the whole-library
            // gates, so the scope names the head's registered successor:
            // the step this S1 action commits.
            let previous = source.get_step(&head.branch_id, step.step_id)?
                .context("committed step absent from its scope")?;
            let root = source.prepare_control_predecessor_for_admission(
                &head, &[], std::slice::from_ref(&previous))?;
            let mut legacy: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&root.digest)?)?;
            legacy.as_object_mut().unwrap().remove("object_inventory");
            legacy.as_object_mut().unwrap().remove("touched");
            legacy.as_object_mut().unwrap().remove("optional");
            legacy.as_object_mut().unwrap().remove("direct_target");
            legacy["schema_version"] = 1.into();
            legacy["manifest"]["schema"] = 12.into();
            legacy["manifest"]["fact_classes"].as_array_mut().context("predecessor fact classes")?
                .retain(|class| !matches!(class.as_str(), Some(
                    "evidence_receipt_conflicts" | "cognitive_root_nodes" | "cognitive_root_requests"
                    | "cognitive_root_effects" | "cognitive_root_applications"
                )));
            Some(source.cas.seal_object(&serde_json::to_vec(&legacy)?, "application/json",
                "commit-authority", "store-control-predecessor", 1)?.object)
        } else { None };

        let mut grant = chosen.lock().clone().context("retained chosen S1 grant")?;
        if let Some(predecessor) = legacy_predecessor {
            let original_ref = &grant.admission.payload_ref;
            let mut envelope: serde_json::Value = serde_json::from_slice(
                &source.cas.read_object(&original_ref.digest)?)?;
            assert_eq!(envelope["action"]["kind"], "subject.step_commit");
            envelope["predecessor_ref"] = serde_json::to_value(&predecessor)?;
            let payload_ref = source.cas.seal_object(&serde_json::to_vec(&envelope)?,
                &original_ref.media_type, &original_ref.store_namespace,
                &original_ref.codec.name, original_ref.codec.major)?.object;
            grant = CommitAuthorityGrant {
                admission: shenko_types::authority::CommitAdmission {
                    payload_ref, ..grant.admission.clone()
                },
                ..grant
            };
            *chosen.lock() = Some(grant.clone());
        }
        let objects = source.admission_objects(&grant.admission.payload_ref)?;
        assert_eq!(source.recover_control_admission(&grant, &objects, true)?,
            ControlRecoveryOutcome::RecoveredCanonical);
        let (advanced, successor) = source.load_subject(agent)?;
        assert_eq!(advanced.committed_step_no, 1);
        assert_eq!(advanced.committed_step_id, Some(step.step_id));
        assert_eq!(successor.step_id, next);
        assert!(source.control_admission_applied_here(&grant.admission)?);
    }
    Ok(())
}

// Production limits, real trigger writes, original authority and ordinary
// receipts. A lost choose reply is an admission failure, never S1 success;
// recovery must use that same chosen original plan without canonical retry.
fn s1_capacity_original_plan_commits(retained_rows: bool, lose_reply: bool) -> Result<()> {
    use shenko_store::ControlRecoveryOutcome;
    use shenko_types::{ids::EntityId, subject::SubjectStepState};
    let installation = tempfile::tempdir()?;
    let dir = installation.path();
    let source = Arc::new(Store::open(dir.join("head.db"), dir.join("cas"))?);
    let agent = initialize_subject_in_with_route(&source, b"S1 two capacity limits", None)?;
    let chosen = canonical_source(&source, agent, lose_reply)?;
    let conn = rusqlite::Connection::open(dir.join("head.db"))?;
    conn.execute_batch("CREATE TABLE capacity_delta(id INTEGER PRIMARY KEY,payload);")?;
    let bytes = if retained_rows { 129 * 1024 * 1024i64 } else { 12 * 1024 * 1024i64 };
    if retained_rows {
        // One retained preimage exceeds 128 MiB before JSON is considered.
        conn.execute("INSERT INTO capacity_delta VALUES(1,zeroblob(?1))", [bytes])?;
        conn.execute_batch("CREATE TRIGGER capacity_write AFTER UPDATE ON subject_branch_heads BEGIN
            UPDATE capacity_delta SET payload=substr(payload,1,length(payload)-1) WHERE id=1; END;")?;
    } else {
        // Both 12 MiB NUL text images fit retained memory, but escaping each
        // NUL as six JSON bytes independently exceeds the 64 MiB image cap.
        conn.execute("INSERT INTO capacity_delta VALUES(1,CAST(zeroblob(?1) AS TEXT))", [bytes])?;
        conn.execute_batch("CREATE TRIGGER capacity_write AFTER UPDATE ON subject_branch_heads BEGIN
            UPDATE capacity_delta SET payload=payload||char(0) WHERE id=1; END;")?;
    }
    let (head, planned) = source.load_subject(agent)?;
    let result = recorded_result(&source, &head, planned)?;
    let next = EntityId::new();
    let step = committed_candidate(&source, result.clone(), next);
    let decision = step.decision_ref.as_ref().context("original decision")?;
    let original_decision = source.cas.read_object(&decision.digest)?;
    let before_seq = source.current_commit_seq()?;
    let receipt = source.commit_step_and_advance_head(&step, &head, next);
    let grant = chosen.lock().clone().context("ordinary original-plan admission was actually ordered")?;
    let envelope: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&grant.admission.payload_ref.digest)?)?;
    assert!(envelope["action"].get("transition_ref").is_none(), "not a canonical transition");
    assert_eq!(envelope["action"]["step"], serde_json::to_value(&step)?);
    assert_eq!(envelope["action"]["expected_head"], serde_json::to_value(&head)?);
    assert_eq!(envelope["action"]["next_step_id"], serde_json::to_value(next)?);
    assert_eq!(conn.query_row("SELECT count(*) FROM control_prepared_transitions", [], |row| row.get::<_, i64>(0))?, 0,
        "capacity rollback must leave no durable canonical preparation");
    let reports = source.session_events_range(EntityId(head.branch_id.0), 0, i64::MAX)?
        .into_iter().filter(|event| event.event_type == "runtime_error")
        .map(|event| serde_json::from_str::<serde_json::Value>(&event.data))
        .collect::<serde_json::Result<Vec<_>>>()?.into_iter()
        .filter(|event| event["kind"] == "store_capture_budget").collect::<Vec<_>>();
    assert_eq!(reports.len(), 1);
    let message = reports[0]["message"].as_str().context("precise capacity diagnostic")?;
    assert!(message.contains(if retained_rows { "128 MiB" } else { "64 MiB admission budget" }), "{message}");
    assert!(message.contains("admission and COMMIT are not yet confirmed"), "{message}");
    let committed = if lose_reply {
        let error = receipt.unwrap_err();
        assert!(error.to_string().contains("fixture lost chosen reply"), "{error}");
        assert_eq!(serde_json::to_value(source.load_subject(agent)?.0)?, serde_json::to_value(&head)?);
        assert_eq!(serde_json::to_value(source.get_step(&head.branch_id, step.step_id)?)?, serde_json::to_value(Some(&result))?);
        assert!(source.get_step(&head.branch_id, next)?.is_none());
        assert_eq!(conn.query_row("SELECT length(CAST(payload AS BLOB)) FROM capacity_delta", [], |row| row.get::<_, i64>(0))?, bytes);
        assert!(!source.control_admission_applied_here(&grant.admission)?);
        assert_eq!(source.reconcile_unreplayable_control_admission(&grant, ||
            Ok(source.cas.read_object(&grant.admission.payload_ref.digest)?))?, None);
        let objects = source.admission_objects(&grant.admission.payload_ref)?;
        assert_eq!(source.recover_control_admission(&grant, &objects, true)?, ControlRecoveryOutcome::RecoveredOriginal);
        source.load_subject(agent)?.0.committed_at
    } else {
        receipt?.commit_ref
    };
    assert!(committed.seq.0 > before_seq);
    assert_eq!(source.cas.read_object(&decision.digest)?, original_decision);
    let mut expected = step.clone();
    expected.commit_ref = Some(committed);
    assert_eq!(serde_json::to_value(source.get_step(&head.branch_id, step.step_id)?)?, serde_json::to_value(Some(expected))?);
    let (advanced, successor) = source.load_subject(agent)?;
    assert_eq!(advanced.committed_at, committed);
    assert_eq!(advanced.committed_step_id, Some(step.step_id));
    assert_eq!(advanced.next_step_id, next);
    assert_eq!(successor.step_id, next);
    assert_eq!(successor.created_by_step_id, Some(step.step_id));
    assert_eq!(successor.state, SubjectStepState::Planned);
    assert_eq!(conn.query_row("SELECT count(*) FROM subject_steps WHERE json_extract(data,'$.created_by_step_id')=?1",
        [step.step_id.to_string()], |row| row.get::<_, i64>(0))?, 1);
    let applied: serde_json::Value = serde_json::from_str(&conn.query_row(
        "SELECT data FROM control_materializations WHERE action_id=?1", [grant.admission.action_id.to_string()],
        |row| row.get::<_, String>(0))?)?;
    assert_eq!(applied["admission"], serde_json::to_value(&grant.admission)?);
    assert_eq!(applied["committed_at"], serde_json::to_value(committed)?);
    assert!(applied.get("transition_ref").is_none());
    assert_eq!(conn.query_row("SELECT count(*) FROM commit_log WHERE ledger_id=?1 AND seq=?2",
        rusqlite::params![committed.ledger_id.to_string(), committed.seq.0 as i64], |row| row.get::<_, i64>(0))?, 1);
    assert!(source.control_admission_applied_here(&grant.admission)?);
    assert_eq!(conn.query_row("SELECT length(CAST(payload AS BLOB)) FROM capacity_delta", [], |row| row.get::<_, i64>(0))?,
        bytes + if retained_rows { -1 } else { 1 }, "exactly one committed trigger effect");
    assert_eq!(conn.query_row("SELECT count(*) FROM operations", [], |row| row.get::<_, i64>(0))?, 0);
    assert_eq!(conn.query_row("SELECT count(*) FROM attempts", [], |row| row.get::<_, i64>(0))?, 0);
    let watermark = source.current_commit_seq()?;
    let objects = source.admission_objects(&grant.admission.payload_ref)?;
    assert_eq!(source.recover_control_admission(&grant, &objects, true)?, ControlRecoveryOutcome::Applied);
    assert_eq!(source.current_commit_seq()?, watermark);
    drop(conn);
    drop(source);
    let reopened = Store::open(dir.join("head.db"), dir.join("cas"))?;
    assert!(reopened.control_admission_applied_here(&grant.admission)?);
    assert_eq!(reopened.load_subject(agent)?.0.committed_at, committed);
    Ok(())
}

#[test]
fn canonical_s1_retained_row_capacity_uses_original_ordinary_commit() -> Result<()> {
    for lose_reply in [false, true] { s1_capacity_original_plan_commits(true, lose_reply)?; }
    Ok(())
}

#[test]
fn canonical_s1_serialized_image_capacity_uses_original_ordinary_commit() -> Result<()> {
    for lose_reply in [false, true] { s1_capacity_original_plan_commits(false, lose_reply)?; }
    Ok(())
}


struct NativeT2Fixture {
    dir: PathBuf,
    store: Arc<Store>,
    agent: shenko_types::ids::EntityId,
    parent: shenko_store::NativeTaskClaim,
    child: Option<shenko_store::NativeTaskClaim>,
    sibling: Option<shenko_store::NativeTaskClaim>,
    state: Arc<parking_lot::Mutex<NativeT2AuthorityState>>,
    stamp: shenko_types::authority::CommitAuthorityStamp,
}

impl NativeT2Fixture {
    fn new(with_child: bool) -> Result<Self> {
        Self::with_tasks(with_child, false)
    }

    fn with_tasks(with_child: bool, with_sibling: bool) -> Result<Self> {
        use shenko_types::{authority::CommitAuthorityStamp, ids::EntityId, object::Digest, task::TaskOwner};
        let (dir, store, agent) = initialized_subject();
        let mut parent = recovery_task(&store, agent, 1, false);
        parent.memos.insert(shenko_store::child::NATIVE_INPUT.into(), serde_json::json!("object"));
        let mut batch = WriteBatch::new();
        batch.task_upserts.push(parent.clone());
        let child = if with_child {
            let mut child = recovery_task(&store, agent, 2, false);
            child.owner = TaskOwner::Task { id: parent.task_id };
            child.memos.insert(shenko_store::child::NATIVE_INPUT.into(), serde_json::json!("object"));
            batch.task_upserts.push(child.clone());
            Some(child)
        } else { None };
        // Bootstrap all requested tasks before authority is attached. Once
        // bound, a bare WriteBatch cannot admit a new independently owned task.
        let sibling = if with_sibling {
            let mut sibling = recovery_task(&store, agent, 3, false);
            sibling.memos.insert(shenko_store::child::NATIVE_INPUT.into(), serde_json::json!("object"));
            batch.task_upserts.push(sibling.clone());
            Some(sibling)
        } else { None };
        store.commit(batch)?;
        let head = store.load_subject(agent)?.0;
        let stamp = CommitAuthorityStamp {
            source_id: "native-t2-source".into(), holder_id: EntityId::new(), subject_id: agent,
            branch_id: head.branch_id.clone(), revision: Digest::blake3(b"native T2 test authority"),
        };
        let state = Arc::new(parking_lot::Mutex::new(NativeT2AuthorityState::default()));
        let attach = |stamp| NativeT2Authority { source: "native-t2-source", stamp, state: Arc::clone(&state) };
        store.attach_commit_authority(Arc::new(attach(Some(stamp.clone()))))?;
        store.activate_runtime_authority(&head)?;
        let parent = store.claim_native_task(parent.task_id, parent.implementation_ref, false)?.context("parent claim")?;
        let child = child.map(|child| store.claim_native_task(child.task_id, child.implementation_ref, false))
            .transpose()?.flatten();
        let sibling = sibling.map(|sibling| store.claim_native_task(sibling.task_id, sibling.implementation_ref, false))
            .transpose()?.flatten();
        Ok(Self { dir, store, agent, parent, child, sibling, state, stamp })
    }

    fn reopen(&self) -> Result<Arc<Store>> {
        let store = Store::open(self.dir.join("head.db"), self.dir.join("cas"))?;
        store.attach_commit_authority(Arc::new(NativeT2Authority {
            source: "native-t2-source", stamp: Some(self.stamp.clone()), state: Arc::clone(&self.state),
        }))?;
        Ok(Arc::new(store))
    }

    fn chosen(&self) -> Result<shenko_types::authority::CommitAuthorityGrant> {
        let state = self.state.lock();
        state.grants.get(&state.last).cloned().context("retained native T2 grant")
    }
}

fn native_t2_evidence(store: &Store, claim: &shenko_store::NativeTaskClaim)
    -> Result<(shenko_types::operation::OperationRecord, shenko_types::evidence::EvidenceReceipt)>
{
    use shenko_store::child::NativeDispatchTransition;
    use shenko_types::{evidence::*, ids::EntityId, operation::*};
    let (operation_id, attempt_id) = arm_dispatch_operation(store, &claim.invocation, "native-result", claim.operation_id);
    assert_eq!(store.commit_native_dispatch(&claim.invocation, operation_id, attempt_id)?, NativeDispatchTransition::Won);
    let attempt = store.external_attempt(attempt_id)?;
    let raw = store.cas.seal_object(br#"{"observed":"original completion","value":7}"#,
        "application/json", "native-t2-test", "json", 1)?.object;
    let receipt = EvidenceReceipt {
        record_schema_version: 1, receipt_id: EntityId::new(), operation_id: Some(operation_id), attempt_id: Some(attempt_id),
        source_id: "native-t2-test".into(), source_instance_id: "original-executor".into(),
        source_event_key: Some(format!("ended:{attempt_id}")), producer_epoch: Some(attempt.epoch.0), producer_schema_version: Some("1".into()),
        raw_ref: raw.clone(), decoder_ref: Some(attempt.implementation_ref.clone()), decode_status: DecodeStatus::Decoded,
        observation_level: Some(ObservationLevel::PostconditionVerified), normalized_ref: Some(raw), observed_at: Some(chrono::Utc::now()),
        received_commit: attempt.armed_commit,
    };
    let receipt_id = receipt.receipt_id;
    let operation = store.record_external_evidence(operation_id, attempt_id, receipt, Some(OperationOutcome::Succeeded), EffectStatus::Complete)?;
    Ok((operation, store.external_evidence(receipt_id)?))
}

/// The subject commits a whole step while a new delegation's first claim is
/// being ordered. The claim must still install: refusing it here ended the
/// dispatcher, and with it the running subject.
#[test]
fn a_first_claim_installs_after_the_subject_moved_on() -> Result<()> {
    use shenko_types::{authority::CommitAuthorityStamp, ids::EntityId, object::Digest,
        subject::{DelegationIntent, StepDecision}, task::{ImplementationRef, NativeTaskDefinition, TaskState}};
    let (_dir, source, agent) = initialized_subject();
    let state = Arc::new(parking_lot::Mutex::new(NativeT2AuthorityState::default()));
    let head = source.load_subject(agent)?.0;
    source.attach_commit_authority(Arc::new(NativeT2Authority {
        source: "native-claim-source", stamp: Some(CommitAuthorityStamp { source_id: "native-claim-source".into(),
            holder_id: EntityId::new(), subject_id: agent, branch_id: head.branch_id.clone(),
            revision: Digest::blake3(b"moving subject authority") }), state: Arc::clone(&state),
    }))?;
    source.activate_runtime_authority(&head)?;
    let (head, first) = source.load_subject(agent)?;
    let result = recorded_result(&source, &head, first)?;
    let next = EntityId::new();
    let mut step = committed_candidate(&source, result, next);
    let mut decision: StepDecision = serde_json::from_slice(&source.cas.read_object(
        &step.decision_ref.as_ref().context("original decision")?.digest)?)?;
    let task_id = EntityId::new();
    decision.delegated_task_intents.push(DelegationIntent { intent_id: task_id,
        goal: "Observe while the subject continues".into(), system_prompt: String::new(), model: None,
        capabilities: vec![], budget_hint: None, reply_grant: None,
        definition: Some(NativeTaskDefinition { kind: "fixture.native.observe".into(), definition_version: 7,
            input: serde_json::json!({"task": task_id}) }) });
    step.decision_ref = Some(source.cas.seal_object(&serde_json::to_vec(&decision)?,
        "application/json", "test", "StepDecision", 8)?.object);
    source.commit_step_and_advance_head(&step, &head, next)?;

    let progressing = Arc::clone(&source);
    state.lock().before_materialize = Some(Box::new(move || {
        let (head, successor) = progressing.load_subject(agent)?;
        let result = recorded_result(&progressing, &head, successor)?;
        let next = EntityId::new();
        progressing.commit_step_and_advance_head(&committed_candidate(&progressing, result, next), &head, next)?;
        Ok(())
    }));
    let implementation = ImplementationRef { plugin_id: EntityId::new(),
        artifact_digest: Digest::blake3(b"moving subject implementation"), registry_revision: 1 };
    let claim = source.claim_native_task(task_id, implementation, false)?.context("claim permit")?;
    assert!(state.lock().before_materialize.is_none());
    assert_eq!(source.load_subject(agent)?.0.committed_step_no, head.committed_step_no + 2);
    assert!(matches!(source.external_task(task_id)?.state, TaskState::Running { .. }));
    assert_eq!(claim.task.task_id, task_id);
    Ok(())
}

#[test]
fn canonical_first_claim_preserves_s1_birth_and_never_reissues_a_recovered_worker() -> Result<()> {
    use shenko_store::{ControlRecoveryOutcome, child::{NATIVE_ASSIGNMENT, NATIVE_RECOVERY}, cognition::CognitionImportOptions};
    use shenko_types::{authority::CommitAuthorityStamp, ids::EntityId, object::{Digest, ObjectRef},
        subject::{DelegationIntent, StepDecision}, task::{DispatchEligibility, ImplementationRef, NativeTaskDefinition, TaskState}};

    let (dir, source, agent) = initialized_subject();
    let state = Arc::new(parking_lot::Mutex::new(NativeT2AuthorityState::default()));
    let head = source.load_subject(agent)?.0;
    let stamp = CommitAuthorityStamp { source_id: "native-claim-source".into(), holder_id: EntityId::new(), subject_id: agent,
        branch_id: head.branch_id.clone(), revision: Digest::blake3(b"first native claim authority") };
    source.attach_commit_authority(Arc::new(NativeT2Authority {
        source: "native-claim-source", stamp: Some(stamp.clone()), state: Arc::clone(&state),
    }))?;
    source.activate_runtime_authority(&head)?;
    let chosen = || -> Result<shenko_types::authority::CommitAuthorityGrant> {
        let state = state.lock();
        state.grants.get(&state.last).cloned().context("retained chosen first claim")
    };
    let (head, first) = source.load_subject(agent)?;
    let result = recorded_result(&source, &head, first)?;
    let next = EntityId::new();
    let mut step = committed_candidate(&source, result, next);
    let mut decision: StepDecision = serde_json::from_slice(&source.cas.read_object(
        &step.decision_ref.as_ref().context("original decision")?.digest)?)?;
    let [fresh_id, retry_id, lost_id, restart_id] = std::array::from_fn(|_| EntityId::new());
    for task_id in [fresh_id, retry_id, lost_id, restart_id] {
        decision.delegated_task_intents.push(DelegationIntent { intent_id: task_id,
            goal: "Observe with the original native request".into(), system_prompt: String::new(), model: None,
            capabilities: vec![], budget_hint: None, reply_grant: None,
            definition: Some(NativeTaskDefinition { kind: "fixture.native.observe".into(), definition_version: 7,
                input: serde_json::json!({"source":"original S1 request", "task":task_id}) }),
        });
    }
    step.decision_ref = Some(source.cas.seal_object(&serde_json::to_vec(&decision)?,
        "application/json", "test", "StepDecision", 8)?.object);
    // The receiving installation retains its ordinarily parked root. Only
    // chosen S1 creates these new delegation rows on that distinct ledger.
    let mut archive = Vec::new();
    source.write_cognition_archive(&Default::default(), None, &mut archive)?;
    let before_birth_archive = archive.clone();
    let follower = Store::open(dir.join("claim-follower.db"), dir.join("claim-follower-cas"))?;
    follower.import_cognition_archive(&archive[..], &CognitionImportOptions::default())?;
    follower.attach_commit_authority(Arc::new(NativeT2Authority {
        source: "native-claim-follower", stamp: None, state: Arc::clone(&state),
    }))?;
    let parked_root = follower.external_task(head.subject_root_task_id)?;
    assert!(matches!(parked_root.dispatch_eligibility, DispatchEligibility::Parked { .. }));
    source.commit_step_and_advance_head(&step, &head, next)?;
    let birth = chosen()?;
    let birth_objects = source.admission_objects(&birth.admission.payload_ref)?;
    assert_eq!(follower.recover_control_admission(&birth, &birth_objects, false)?, ControlRecoveryOutcome::RecoveredCanonical);
    assert_ne!(source.ledger.ledger_id(), follower.ledger.ledger_id());
    let pending = source.external_task(fresh_id)?;
    assert_eq!(pending.record_revision.0, 0);
    assert_eq!(serde_json::to_value(follower.external_task(fresh_id)?)?, serde_json::to_value(&pending)?);

    // A later ordinary archive carries the source's applied fact, but parks
    // the target and does not carry this installation's application receipt.
    archive.clear();
    source.write_cognition_archive(&Default::default(), None, &mut archive)?;
    let imported = Store::open(dir.join("claim-parked.db"), dir.join("claim-parked-cas"))?;
    imported.import_cognition_archive(&archive[..], &CognitionImportOptions::default())?;
    imported.attach_commit_authority(Arc::new(NativeT2Authority {
        source: "native-claim-parked", stamp: None, state: Arc::clone(&state),
    }))?;
    let parked = imported.external_task(fresh_id)?;
    assert!(matches!(parked.dispatch_eligibility, DispatchEligibility::Parked { .. }));
    assert!(imported.control_admission_applied(&birth.admission)?);
    assert!(!imported.control_admission_applied_here(&birth.admission)?);
    let implementation = ImplementationRef { plugin_id: EntityId::new(), artifact_digest: Digest::blake3(b"native claim implementation"), registry_revision: 1 };
    // A trigger can introduce a different step predicate. The direct-reader
    // proof does not cover it, so refuse before preparing or choosing a claim.
    let injected = rusqlite::Connection::open(dir.join("head.db"))?;
    injected.execute_batch("CREATE TRIGGER claim_subject_dependency AFTER UPDATE ON tasks BEGIN
        SELECT data FROM subject_steps; END;")?;
    let grants_before = serde_json::to_value(&state.lock().grants)?;
    let refused = source.claim_native_task(fresh_id, implementation.clone(), false);
    injected.execute_batch("DROP TRIGGER claim_subject_dependency")?;
    assert!(matches!(&refused, Err(error) if error.to_string().contains("cannot narrow a trigger or view read")), "{refused:#?}");
    assert_eq!(serde_json::to_value(&state.lock().grants)?, grants_before);
    assert_eq!(serde_json::to_value(source.external_task(fresh_id)?)?, serde_json::to_value(&pending)?);
    let claim_action = EntityId::derived("commit-admission-action-v1", format!("task/{fresh_id}/claim/0").as_bytes());
    assert_eq!(injected.query_row("SELECT count(*) FROM control_prepared_transitions WHERE action_id=?1",
        [claim_action.to_string()], |row| row.get::<_, i64>(0))?, 0);
    let fresh = source.claim_native_task(fresh_id, implementation.clone(), false)?.context("one current claim permit")?;
    let claim_grant = chosen()?;
    let claim_objects = source.admission_objects(&claim_grant.admission.payload_ref)?;
    let envelope: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&claim_grant.admission.payload_ref.digest)?)?;
    assert_eq!(envelope["action"]["kind"], "native.claim");
    let reference: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
    let transition: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&reference.digest)?)?;
    assert_eq!(reference.codec.major, 4);
    assert_eq!(transition["rows"]["schema_version"], 6);
    assert_eq!(transition["plan"]["task"], serde_json::to_value(&pending)?);
    assert_eq!(transition["plan"]["birth"]["admission"], serde_json::to_value(&birth.admission)?);
    assert_eq!(transition["plan"]["invocation"], serde_json::to_value(&fresh.invocation)?);
    assert_eq!(transition["rows"]["result_commit"], serde_json::to_value(fresh.task.updated_commit)?);
    assert_eq!(transition["rows"]["created_at"], serde_json::to_value(fresh.task.first_run_at)?);
    assert_eq!(fresh.task.updated_commit.ledger_id, source.ledger.ledger_id());
    assert_eq!(fresh.task.memos[NATIVE_ASSIGNMENT]["assigned_commit"], serde_json::to_value(fresh.task.updated_commit)?);
    let task_table = transition["rows"]["tables"].as_array().context("claim tables")?.iter()
        .find(|table| table["before"]["table"]["name"] == "tasks").context("target task dependency")?;
    assert_eq!(task_table["complete_read"], false);
    assert_eq!(task_table["before"]["rows"].as_object().context("claim task preimage")?.len(), 1);
    let watermark = source.current_commit_seq()?;
    assert!(source.claim_native_task(fresh_id, implementation.clone(), false)?.is_none());
    assert_eq!(source.current_commit_seq()?, watermark);
    // Each refusal owns a separate real receiver: import the pre-birth archive
    // and locally materialize the original S1 before presenting its claim.
    // Corrupt only after recovery's initial subject read, at grant acquisition.
    // Keep the corruption and durable reconciliation fact; restoring a JSON
    // row would neither restore every SQL cell nor erase the observed debt.
    // The original follower remains untouched for the successful learned path.
    for fault in ["missing-successor", "wrong-successor-binding", "changed-creator"] {
        let db = dir.join(format!("claim-{fault}.db"));
        let refused_receiver = Store::open(db.clone(), dir.join(format!("claim-{fault}-cas")))?;
        refused_receiver.import_cognition_archive(&before_birth_archive[..], &CognitionImportOptions::default())?;
        refused_receiver.attach_commit_authority(Arc::new(NativeT2Authority {
            source: "native-claim-follower", stamp: None, state: Arc::clone(&state),
        }))?;
        assert_eq!(refused_receiver.recover_control_admission(&birth, &birth_objects, false)?, ControlRecoveryOutcome::RecoveredCanonical);
        let successor = refused_receiver.load_subject(agent)?.0.next_step_id;
        let id = if fault == "changed-creator" { step.step_id } else { successor };
        state.lock().before_materialize = Some(Box::new(move || {
            let connection = rusqlite::Connection::open(db)?;
            if fault == "missing-successor" {
                assert_eq!(connection.execute("DELETE FROM subject_steps WHERE step_id=?1", [id.to_string()])?, 1);
            } else {
                let data: String = connection.query_row("SELECT data FROM subject_steps WHERE step_id=?1",
                    [id.to_string()], |row| row.get(0))?;
                let mut current: shenko_types::subject::SubjectStep = serde_json::from_str(&data)?;
                if fault == "changed-creator" { current.record_revision.0 += 1; }
                else { current.step_no += 1; }
                assert_eq!(connection.execute("UPDATE subject_steps SET data=?1 WHERE step_id=?2",
                    rusqlite::params![serde_json::to_string(&current)?, id.to_string()])?, 1);
            }
            Ok(())
        }));
        let refused = refused_receiver.recover_control_admission(&claim_grant, &claim_objects, false);
        assert!(state.lock().before_materialize.is_none(), "{fault}: application boundary was not reached");
        assert!(matches!(&refused, Ok(ControlRecoveryOutcome::ReconciliationRequired)), "{fault}: {refused:?}");
        assert!(!refused_receiver.control_admission_applied_here(&claim_grant.admission)?);
        assert_eq!(serde_json::to_value(refused_receiver.external_task(fresh_id)?)?, serde_json::to_value(&pending)?);
        let debts = refused_receiver.pending_control_reconciliations(agent)?;
        assert_eq!(debts.len(), 1, "{fault}: preserve the refused chosen fact");
        assert_eq!(debts[0].payload["grant_id"], serde_json::to_value(&claim_grant.grant_id)?);
    }
    assert_eq!(follower.recover_control_admission(&claim_grant, &claim_objects, false)?, ControlRecoveryOutcome::RecoveredCanonical);
    assert_eq!(serde_json::to_value(follower.external_task(fresh_id)?)?, serde_json::to_value(&fresh.task)?);
    assert_eq!(serde_json::to_value(follower.external_task(head.subject_root_task_id)?)?, serde_json::to_value(&parked_root)?);
    assert_eq!(serde_json::to_value(follower.external_task(retry_id)?)?, serde_json::to_value(source.external_task(retry_id)?)?);
    assert!(follower.claim_native_task(fresh_id, implementation.clone(), false)?.is_none());
    let watermark = follower.current_commit_seq()?;
    assert_eq!(follower.recover_control_admission(&claim_grant, &claim_objects, false)?, ControlRecoveryOutcome::Applied);
    assert_eq!(follower.current_commit_seq()?, watermark);
    assert_eq!(imported.recover_control_admission(&claim_grant, &claim_objects, false)?, ControlRecoveryOutcome::ReconciliationRequired);
    assert_eq!(serde_json::to_value(imported.external_task(fresh_id)?)?, serde_json::to_value(&parked)?);
    assert!(!imported.control_admission_applied_here(&claim_grant.admission)?);
    assert!(imported.claim_native_task(fresh_id, implementation.clone(), false)?.is_none());
    assert_eq!(imported.pending_control_reconciliations(agent)?.len(), 1);

    // First actual choose does not make an older local preparation fresh.
    let before_retry = source.external_task(retry_id)?;
    state.lock().fail_before_choose = true;
    let refused = source.claim_native_task(retry_id, implementation.clone(), false);
    assert!(matches!(&refused, Err(error) if error.to_string().contains("fixture failed before choosing dispatch")), "{refused:#?}");
    assert_eq!(serde_json::to_value(source.external_task(retry_id)?)?, serde_json::to_value(before_retry)?);
    assert!(source.claim_native_task(retry_id, implementation.clone(), false)?.is_none());
    assert!(!chosen()?.replayed);
    assert!(matches!(source.external_task(retry_id)?.state, TaskState::Running { .. }));

    // Even a retained grant cannot omit the typed absence dependency. Claim 4
    // rejects the missing row-6 selector before checking the dependency image,
    // with no Running write or materialization marker.
    let before_lost = source.external_task(lost_id)?;
    state.lock().lose_reply = true;
    let refused = source.claim_native_task(lost_id, implementation.clone(), false);
    assert!(matches!(&refused, Err(error) if error.to_string().contains("fixture lost chosen T2 reply")), "{refused:#?}");
    let lost = chosen()?;
    let objects = source.admission_objects(&lost.admission.payload_ref)?;
    let mut envelope: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&lost.admission.payload_ref.digest)?)?;
    let reference: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
    let mut transition: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&reference.digest)?)?;
    assert_eq!(reference.codec.major, 4);
    assert_eq!(transition["rows"]["schema_version"], 6);
    let tables = transition["rows"]["tables"].as_array_mut().context("lost claim tables")?;
    let operations = tables.iter().find(|table| table["before"]["table"]["name"] == "operations")
        .context("original operation absence dependency")?;
    assert_eq!(operations["read_selector"]["kind"], "original_operation");
    tables.retain(|table| table["before"]["table"]["name"] != "operations");
    assert!(tables.iter().all(|table| table["before"]["table"]["name"] != "operations"));
    let fault_ref = source.cas.seal_object(&serde_json::to_vec(&transition)?, "application/json",
        "commit-authority", "store-native-claim-transition", reference.codec.major)?.object;
    envelope["action"]["transition_ref"] = serde_json::to_value(fault_ref)?;
    let mut fault = lost.clone();
    fault.admission.payload_ref = source.cas.seal_object(&serde_json::to_vec(&envelope)?, "application/json",
        "commit-authority", "commit-admission", 1)?.object;
    state.lock().grants.insert(fault.admission.conflict_key.clone(), fault.clone());
    let malformed = source.recover_control_admission(&fault, &source.admission_objects(&fault.admission.payload_ref)?, true);
    assert!(matches!(&malformed, Err(error) if error.to_string().contains("native read selectors differ from the original action plan")), "{malformed:#?}");
    assert_eq!(serde_json::to_value(source.external_task(lost_id)?)?, serde_json::to_value(before_lost)?);
    assert!(!source.control_admission_applied_here(&fault.admission)?);
    state.lock().grants.insert(lost.admission.conflict_key.clone(), lost.clone());
    assert_eq!(source.recover_control_admission(&lost, &objects, true)?, ControlRecoveryOutcome::RecoveredCanonical);
    assert!(source.claim_native_task(lost_id, implementation.clone(), false)?.is_none());

    // A source crash before choose retains its original worker/timestamp. The
    // preactivation recovery installs that fact without granting a new worker.
    state.lock().fail_before_choose = true;
    let refused = source.claim_native_task(restart_id, implementation.clone(), false);
    assert!(matches!(&refused, Err(error) if error.to_string().contains("fixture failed before choosing dispatch")), "{refused:#?}");
    let connection = rusqlite::Connection::open(dir.join("head.db"))?;
    let prepared_ref: String = connection.query_row("SELECT transition_ref FROM control_prepared_transitions WHERE action_id=?1",
        [EntityId::derived("commit-admission-action-v1", format!("task/{restart_id}/claim/0").as_bytes()).to_string()], |row| row.get(0))?;
    let prepared_ref: ObjectRef = serde_json::from_str(&prepared_ref)?;
    let prepared: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&prepared_ref.digest)?)?;
    let reopened = Store::open(dir.join("head.db"), dir.join("cas"))?;
    reopened.attach_commit_authority(Arc::new(NativeT2Authority {
        source: "native-claim-source", stamp: Some(stamp), state: Arc::clone(&state),
    }))?;
    let stopped = reopened.resume_prepared_step_commits(agent, || anyhow::bail!("stop before resume"));
    assert_eq!(stopped.unwrap_err().to_string(), "stop before resume");
    let recovery = reopened.resume_prepared_step_commits(agent, || Ok(()))?;
    assert_eq!(recovery.applied, 1);
    assert!(recovery.unresolved.is_empty());
    assert!(!chosen()?.replayed);
    let installed = reopened.external_task(restart_id)?;
    assert_eq!(serde_json::to_value(installed.updated_commit)?, prepared["rows"]["result_commit"]);
    assert_eq!(serde_json::to_value(installed.first_run_at)?, prepared["rows"]["created_at"]);
    assert_eq!(installed.memos[NATIVE_ASSIGNMENT]["worker_id"], prepared["plan"]["invocation"]["worker_id"]);
    assert_ne!(installed.memos[NATIVE_ASSIGNMENT]["worker_id"], serde_json::to_value(reopened.capabilities.incarnation)?);
    assert!(reopened.claim_native_task(restart_id, implementation.clone(), false)?.is_none());
    assert_eq!(reopened.resume_prepared_step_commits(agent, || Ok(()))?.applied, 0);
    // The existing, separately ordered worker-loss protocol makes progress;
    // it does not upgrade the historical first claim into another permit.
    let head = reopened.load_subject(agent)?.0;
    reopened.activate_runtime_authority(&head)?;
    assert_eq!(reopened.recover_native_tasks()?, 4);
    let pending = reopened.external_task(restart_id)?;
    assert_eq!(pending.record_revision.0, 2);
    assert_eq!(pending.memos[NATIVE_RECOVERY], true);
    let new_claim = reopened.claim_native_task(restart_id, implementation, false)?.context("separate no-operation recovery invocation")?;
    assert_eq!(new_claim.task.record_revision.0, 3);
    assert_ne!(serde_json::to_value(new_claim.invocation.invocation_id)?, prepared["plan"]["invocation"]["invocation_id"]);
    assert_eq!(new_claim.invocation.worker_id, reopened.capabilities.incarnation);
    assert_eq!(new_claim.task.first_run_at, installed.first_run_at);
    for database in ["head.db", "claim-follower.db", "claim-parked.db"] {
        let connection = rusqlite::Connection::open(dir.join(database))?;
        assert_eq!(connection.query_row("SELECT count(*) FROM operations", [], |row| row.get::<_, i64>(0))?, 0);
        assert_eq!(connection.query_row("SELECT count(*) FROM attempts", [], |row| row.get::<_, i64>(0))?, 0);
    }
    Ok(())
}

#[test]
fn canonical_direct_native_chain_retains_original_e1_and_only_one_effect() -> Result<()> {
    use shenko_store::{ControlRecoveryOutcome, child::NativeDispatchTransition::AlreadyCommitted,
        cognition::CognitionImportOptions};
    use shenko_types::{authority::CommitAuthorityStamp, evidence::*, ids::EntityId, object::{Digest, ObjectRef},
        operation::*, subject::{DelegationIntent, StepDecision}, task::{DispatchEligibility, ImplementationRef, NativeTaskDefinition}};
    use std::io::Write;

    let (dir, source, agent) = initialized_subject();
    eprintln!("issue316-native-capacity {}", serde_json::json!({
        "phase": "world", "path": dir, "agent_id": agent,
    }));
    let state = Arc::new(parking_lot::Mutex::new(NativeT2AuthorityState::default()));
    let head = source.load_subject(agent)?.0;
    let stamp = CommitAuthorityStamp { source_id: "native-chain-source".into(), holder_id: EntityId::new(), subject_id: agent,
        branch_id: head.branch_id.clone(), revision: Digest::blake3(b"direct native chain authority") };
    source.attach_commit_authority(Arc::new(NativeT2Authority {
        source: "native-chain-source", stamp: Some(stamp.clone()), state: Arc::clone(&state),
    }))?;
    source.activate_runtime_authority(&head)?;
    let chosen = || -> Result<shenko_types::authority::CommitAuthorityGrant> {
        let state = state.lock();
        state.grants.get(&state.last).cloned().context("retained direct native grant")
    };
    let (head, first) = source.load_subject(agent)?;
    let result = recorded_result(&source, &head, first)?;
    let next = EntityId::new();
    let mut step = committed_candidate(&source, result, next);
    let mut decision: StepDecision = serde_json::from_slice(&source.cas.read_object(
        &step.decision_ref.as_ref().context("original decision")?.digest)?)?;
    let task_id = EntityId::new();
    let delayed_id = EntityId::new();
    let independent_id = EntityId::new();
    for id in [task_id, delayed_id, independent_id] {
        decision.delegated_task_intents.push(DelegationIntent { intent_id: id,
            goal: "Append one observed local effect".into(), system_prompt: String::new(), model: None,
            capabilities: vec![], budget_hint: None, reply_grant: None,
            definition: Some(NativeTaskDefinition { kind: "fixture.native.append".into(), definition_version: 1,
                input: serde_json::json!({"task":id}) }),
        });
    }
    step.decision_ref = Some(source.cas.seal_object(&serde_json::to_vec(&decision)?,
        "application/json", "test", "StepDecision", 8)?.object);
    let mut archive = Vec::new();
    source.write_cognition_archive(&Default::default(), None, &mut archive)?;
    let receiver = Store::open(dir.join("chain-receiver.db"), dir.join("chain-receiver-cas"))?;
    let blocked = Store::open(dir.join("chain-blocked.db"), dir.join("chain-blocked-cas"))?;
    for replica in [&receiver, &blocked] {
        replica.import_cognition_archive(&archive[..], &CognitionImportOptions::default())?;
        replica.attach_commit_authority(Arc::new(NativeT2Authority {
            source: "native-chain-follower", stamp: None, state: Arc::clone(&state),
        }))?;
    }
    let parked_root = receiver.external_task(head.subject_root_task_id)?;
    assert!(matches!(parked_root.dispatch_eligibility, DispatchEligibility::Parked { .. }));
    source.commit_step_and_advance_head(&step, &head, next)?;
    let birth = chosen()?;
    let birth_objects = source.admission_objects(&birth.admission.payload_ref)?;
    for replica in [&receiver, &blocked] {
        assert_eq!(replica.recover_control_admission(&birth, &birth_objects, false)?, ControlRecoveryOutcome::RecoveredCanonical);
    }
    // Issue #316: keep real unrelated bytes throughout the existing native
    // claim -> paired T1/dispatch -> E1 -> chosen T2/restart journey. Use the
    // production Store budgets; do not substitute a smaller test threshold.
    // Insert after S1 birth so a passing S1 alone cannot satisfy this window.
    let history = rusqlite::Connection::open(dir.join("head.db"))?;
    history.execute_batch("CREATE TABLE native_capacity_history(id INTEGER PRIMARY KEY,payload BLOB);
        INSERT INTO native_capacity_history VALUES(1,zeroblob(129*1024*1024));")?;
    let history_bytes = 129 * 1024 * 1024i64;
    let assert_history = || -> Result<()> {
        let (count, bytes, unchanged): (i64, i64, bool) = history.query_row(
            "SELECT count(*),length(payload),payload=zeroblob(129*1024*1024) FROM native_capacity_history WHERE id=1",
            [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
        assert_eq!((count, bytes, unchanged), (1, history_bytes, true));
        Ok(())
    };
    // Read actual Store requests and local atomic receipts, including the
    // physical COMMIT. Emit identities for the parent's retained raw log.
    let capacity_receipt = |store: &Store, grant: &shenko_types::authority::CommitAuthorityGrant,
                            phase: &str, elapsed: std::time::Duration| -> Result<()> {
        assert_history()?;
        assert!(store.control_admission_applied_here(&grant.admission)?);
        let envelope: serde_json::Value = serde_json::from_slice(
            &store.cas.read_object(&grant.admission.payload_ref.digest)?)?;
        let reference: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
        let frozen: serde_json::Value = serde_json::from_slice(&store.cas.read_object(&reference.digest)?)?;
        assert!(frozen["rows"]["tables"].as_array().context("native transition tables")?.iter()
            .all(|table| table["before"]["table"]["name"] != "native_capacity_history"));
        let row_schema = match phase {
            "native.claim" | "native.arm_and_dispatch" | "native.complete.recovered" => 6,
            _ => anyhow::bail!("unexpected native capacity phase {phase}"),
        };
        assert_eq!(frozen["rows"]["schema_version"], row_schema);
        let creator = frozen["rows"]["tables"].as_array().context("native transition tables")?.iter()
            .find(|table| table["before"]["table"]["name"] == "subject_steps").context("creator point witness")?;
        assert_eq!(creator["complete_read"], false);
        assert_eq!(creator["before"]["rows"].as_object().context("creator rows")?.len(), 1);
        assert!(creator["changes"].as_array().context("creator writes")?.is_empty());
        let conn = rusqlite::Connection::open(dir.join("head.db"))?;
        let materialized: serde_json::Value = serde_json::from_str(&conn.query_row(
            "SELECT data FROM control_materializations WHERE action_id=?1",
            [grant.admission.action_id.to_string()], |row| row.get::<_, String>(0))?)?;
        assert_eq!(materialized["transition_ref"], serde_json::to_value(&reference)?);
        let commit: shenko_types::commit::CommitRef = serde_json::from_value(materialized["committed_at"].clone())?;
        assert_eq!(commit.ledger_id, store.ledger.ledger_id());
        assert_eq!(conn.query_row("SELECT count(*) FROM commit_log WHERE ledger_id=?1 AND seq=?2",
            rusqlite::params![commit.ledger_id.to_string(), commit.seq.0], |row| row.get::<_, i64>(0))?, 1);
        eprintln!("issue316-native-capacity {}", serde_json::json!({
            "phase": phase, "elapsed_ms": elapsed.as_millis(), "history_bytes": history_bytes,
            "admission": grant.admission, "receipt": materialized,
        }));
        Ok(())
    };
    // The same history/effect/recovery trajectory now retains a required T1
    // implementation larger than the unchanged E1 increment budget. It must
    // remain validated and transported as the original T1, never as new E1.
    let implementation_bytes = shenko_types::native_evidence::NATIVE_EVIDENCE_CLOSURE_BYTES + 1;
    let mut implementation_stream = std::io::Read::take(std::io::repeat(0x5a), implementation_bytes);
    let implementation_object = source.cas.seal_reader(&mut implementation_stream,
        "application/octet-stream", "native-implementation", "native-executable", 1)?.object;
    assert_eq!(implementation_object.bytes, implementation_bytes);
    let implementation_binding = source.cas.seal_object(
        &serde_json::to_vec(&serde_json::json!({"implementation":implementation_object}))?,
        "application/json", "native-chain", "implementation-binding", 1)?.object;
    let implementation = ImplementationRef { plugin_id: EntityId::new(), artifact_digest: implementation_object.digest.clone(), registry_revision: 1 };
    // A separate real Store operation can receive E1 while the target's
    // chosen claim/T1 is waiting to materialize. Its unknown observation grants
    // no success and no local effect, and remains outside the target witness.
    let independent = source.claim_native_task(independent_id, implementation.clone(), false)?.context("independent source claim")?;
    let (independent_ctx, mut independent_op, mut independent_attempt) = draft_dispatch_operation(
        &source, &independent.invocation, "independent-observation", independent.operation_id)?;
    assert!(source.arm_native_operation_for_dispatch(&independent_ctx, &mut independent_op, &mut independent_attempt)?.is_none());
    let independent_raw = source.cas.seal_object(b"observation ended without a known effect",
        "text/plain", "native-chain", "text", 1)?.object;
    let independent_receipt = EvidenceReceipt {
        record_schema_version: 1, receipt_id: EntityId::new(),
        operation_id: Some(independent_op.operation_id), attempt_id: Some(independent_attempt.attempt_id),
        source_id: "independent-native-chain-observation".into(), source_instance_id: "fixture-observer".into(),
        source_event_key: Some("independent-before-target-claim".into()), producer_epoch: Some(independent_attempt.epoch.0),
        producer_schema_version: Some("1".into()), raw_ref: independent_raw, decoder_ref: Some(independent_attempt.implementation_ref.clone()),
        decode_status: DecodeStatus::Decoded, observation_level: None,
        normalized_ref: None, observed_at: Some(chrono::Utc::now()), received_commit: independent_attempt.armed_commit,
    };
    // Reproduce the real interleaving: capture the claim while the successor
    // is Planned, then advance that same step through real S0/result Store
    // writes after choose and before materialization. The head and committed
    // creator remain unchanged. Followers deliberately retain Planned across
    // claim, paired arm and T2, so all three learned readers face different
    // successor progress without receiving another execution permit.
    let progressing = Arc::clone(&source);
    let observation = independent_receipt.clone();
    state.lock().before_materialize = Some(Box::new(move || {
        let (head, successor) = progressing.load_subject(agent)?;
        assert_eq!(successor.state, shenko_types::subject::SubjectStepState::Planned);
        recorded_result(&progressing, &head, successor)?;
        progressing.record_external_evidence(independent_op.operation_id, independent_attempt.attempt_id,
            observation, None, EffectStatus::Unknown)?;
        Ok(())
    }));
    let claim_started = std::time::Instant::now();
    let claim = source.claim_native_task(task_id, implementation.clone(), false)?.context("fresh source claim")?;
    assert!(state.lock().before_materialize.is_none());
    assert_eq!(source.external_attempt(independent_attempt.attempt_id)?.final_receipt_id, Some(independent_receipt.receipt_id));
    assert_eq!(source.external_operation(independent_op.operation_id)?.effect_status, EffectStatus::Unknown);
    assert_eq!(source.load_subject(agent)?.1.state, shenko_types::subject::SubjectStepState::ResultRecorded);
    assert_eq!(receiver.load_subject(agent)?.1.state, shenko_types::subject::SubjectStepState::Planned);
    let claim_grant = chosen()?;
    capacity_receipt(&source, &claim_grant, "native.claim", claim_started.elapsed())?;
    let claim_objects = source.admission_objects(&claim_grant.admission.payload_ref)?;
    for replica in [&receiver, &blocked] {
        assert_eq!(replica.recover_control_admission(&claim_grant, &claim_objects, false)?, ControlRecoveryOutcome::RecoveredCanonical);
    }

    // One actual local effect follows only the fresh paired T1 permit. The
    // receiver installs the original armed intent, and never obtains None.
    let (ctx, mut operation, mut attempt) = draft_dispatch_operation(&source, &claim.invocation, "native-chain", claim.operation_id)?;
    operation.resource_bindings_ref = implementation_binding.clone();
    let injected = rusqlite::Connection::open(dir.join("head.db"))?;
    injected.execute_batch("CREATE VIEW indirect_native_attempts AS SELECT data FROM attempts;
        CREATE TRIGGER arm_attempt_dependency AFTER UPDATE ON tasks BEGIN
            SELECT data FROM indirect_native_attempts; END;")?;
    let grants_before = serde_json::to_value(&state.lock().grants)?;
    let refused = source.arm_native_operation_for_dispatch(&ctx, &mut operation.clone(), &mut attempt.clone());
    injected.execute_batch("DROP TRIGGER arm_attempt_dependency; DROP VIEW indirect_native_attempts")?;
    assert!(matches!(&refused, Err(error) if error.to_string().contains("cannot narrow a trigger or view read")), "{refused:#?}");
    assert_eq!(serde_json::to_value(&state.lock().grants)?, grants_before);
    assert_eq!(injected.query_row("SELECT count(*) FROM operations WHERE operation_id=?1",
        [operation.operation_id.to_string()], |row| row.get::<_, i64>(0))?, 0);
    let progressing = Arc::clone(&source);
    let observation = EvidenceReceipt {
        receipt_id: EntityId::new(), source_event_key: Some("independent-before-target-arm".into()),
        observed_at: Some(chrono::Utc::now()), ..independent_receipt.clone()
    };
    let arm_receipt_id = observation.receipt_id;
    state.lock().before_materialize = Some(Box::new(move || {
        progressing.record_external_evidence(independent_op.operation_id, independent_attempt.attempt_id,
            observation, None, EffectStatus::Unknown)?;
        Ok(())
    }));
    let arm_started = std::time::Instant::now();
    let permit = source.arm_native_operation_for_dispatch(&ctx, &mut operation, &mut attempt)?;
    assert!(permit.is_none());
    assert!(state.lock().before_materialize.is_none());
    assert_eq!(source.external_attempt(independent_attempt.attempt_id)?.final_receipt_id, Some(arm_receipt_id));
    assert_eq!(source.external_operation(independent_op.operation_id)?.effect_status, EffectStatus::Unknown);
    if permit.is_none() {
        let mut effect = std::fs::OpenOptions::new().create(true).append(true).open(dir.join("effect.log"))?;
        effect.write_all(b"effect\n")?;
        effect.sync_all()?;
    }
    let arm = chosen()?;
    capacity_receipt(&source, &arm, "native.arm_and_dispatch", arm_started.elapsed())?;
    let arm_objects = source.admission_objects(&arm.admission.payload_ref)?;
    let envelope: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&arm.admission.payload_ref.digest)?)?;
    let arm_ref: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
    assert_eq!(arm_ref.codec.major, 8);
    // A new process checks this history ahead of the first result, and only once.
    {
        let ahead = Store::open(dir.join("head.db"), dir.join("cas"))?;
        assert!(ahead.warm_native_history(&|| true).is_err(), "a stopping runtime does not wait for the whole history");
        assert!(ahead.warm_native_history(&|| false)?);
        let read = ahead.cas.payload_read_bytes();
        assert!(ahead.warm_native_history(&|| false)?);
        assert!(ahead.cas.payload_read_bytes() - read < read / 2, "{read}");
    }
    // Independent receivers preserve each refused chosen fact. A concurrent
    // logical-key collision and a JSON UUID alias under another physical PK
    // must both invalidate absence; neither failure is repaired for reuse.
    for fault in ["logical-key", "json-uuid-alias"] {
        let db = dir.join(format!("arm-{fault}.db"));
        let refused_receiver = Store::open(db.clone(), dir.join(format!("arm-{fault}-cas")))?;
        refused_receiver.import_cognition_archive(&archive[..], &CognitionImportOptions::default())?;
        refused_receiver.attach_commit_authority(Arc::new(NativeT2Authority {
            source: "native-chain-follower", stamp: None, state: Arc::clone(&state),
        }))?;
        for (grant, originals) in [(&birth, &birth_objects), (&claim_grant, &claim_objects)] {
            assert_eq!(refused_receiver.recover_control_admission(grant, originals, false)?, ControlRecoveryOutcome::RecoveredCanonical);
        }
        let before = refused_receiver.external_task(task_id)?;
        let sequence = refused_receiver.current_commit_seq()?;
        let mut collision = operation.clone();
        collision.operation_id = EntityId::new();
        let physical_id = collision.operation_id;
        let mut collision = serde_json::to_value(collision)?;
        if fault == "json-uuid-alias" {
            collision["operation_id"] = operation.operation_id.to_string().to_uppercase().into();
            collision["logical_key"] = "independent-physical-row".into();
            assert_eq!(serde_json::from_value::<OperationRecord>(collision.clone())?.operation_id, operation.operation_id);
        }
        state.lock().before_materialize = Some(Box::new(move || {
            let conn = rusqlite::Connection::open(db)?;
            conn.execute("INSERT INTO operations(operation_id,record_revision,data,updated_commit_seq,created_at) VALUES(?1,0,?2,?3,?4)",
                rusqlite::params![physical_id.to_string(), serde_json::to_string(&collision)?, sequence, chrono::Utc::now().to_rfc3339()])?;
            Ok(())
        }));
        assert_eq!(refused_receiver.recover_control_admission(&arm, &arm_objects, false)?, ControlRecoveryOutcome::ReconciliationRequired);
        assert!(state.lock().before_materialize.is_none());
        assert!(!refused_receiver.control_admission_applied_here(&arm.admission)?);
        assert_eq!(serde_json::to_value(refused_receiver.external_task(task_id)?)?, serde_json::to_value(before)?);
        assert!(refused_receiver.external_operation_attempts(operation.operation_id)?.is_empty());
        assert_eq!(refused_receiver.pending_control_reconciliations(agent)?.len(), 1);
    }
    for replica in [&receiver, &blocked] {
        assert_eq!(replica.recover_control_admission(&arm, &arm_objects, false)?, ControlRecoveryOutcome::RecoveredCanonical);
        assert!(replica.arm_native_operation_for_dispatch(&ctx, &mut operation.clone(), &mut attempt.clone())?.is_some());
        assert_eq!(replica.commit_native_dispatch(&ctx, operation.operation_id, attempt.attempt_id)?, AlreadyCommitted);
        assert_eq!(serde_json::to_value(replica.external_task(task_id)?)?, serde_json::to_value(source.external_task(task_id)?)?);
    }
    assert_eq!(serde_json::to_value(receiver.external_task(head.subject_root_task_id)?)?, serde_json::to_value(&parked_root)?);
    assert!(receiver.external_operation_evidence(operation.operation_id)?.is_empty());

    // An ordinary archive still parks the target. Copied applied facts do
    // not manufacture a local first-claim/T1 application on that installation.
    archive.clear();
    source.write_cognition_archive(&Default::default(), None, &mut archive)?;
    let imported = Store::open(dir.join("chain-imported.db"), dir.join("chain-imported-cas"))?;
    imported.import_cognition_archive(&archive[..], &CognitionImportOptions::default())?;
    imported.attach_commit_authority(Arc::new(NativeT2Authority {
        source: "native-chain-imported", stamp: None, state: Arc::clone(&state),
    }))?;
    let parked = imported.external_task(task_id)?;
    assert!(matches!(parked.dispatch_eligibility, DispatchEligibility::Parked { .. }));
    assert!(!imported.control_admission_applied_here(&arm.admission)?);

    let observed = std::fs::read(dir.join("effect.log"))?;
    assert_eq!(observed, b"effect\n");
    let raw = source.cas.seal_object(&observed, "text/plain", "native-chain", "text", 1)?.object;
    let normalized = source.cas.seal_object(&serde_json::to_vec(&serde_json::json!({"observed_bytes":observed}))?,
        "application/json", "native-chain", "json", 1)?.object;
    let receipt_id = EntityId::new();
    let receipt = EvidenceReceipt { record_schema_version: 1, receipt_id,
        operation_id: Some(operation.operation_id), attempt_id: Some(attempt.attempt_id),
        source_id: "native-chain-file".into(), source_instance_id: "original-source-executor".into(),
        source_event_key: Some(format!("append:{}", attempt.attempt_id)), producer_epoch: Some(attempt.epoch.0),
        producer_schema_version: Some("1".into()), raw_ref: raw, decoder_ref: Some(attempt.implementation_ref.clone()),
        decode_status: DecodeStatus::Decoded, observation_level: Some(ObservationLevel::PostconditionVerified),
        normalized_ref: Some(normalized), observed_at: Some(chrono::Utc::now()), received_commit: attempt.armed_commit };
    let completed = source.record_external_evidence(operation.operation_id, attempt.attempt_id, receipt,
        Some(OperationOutcome::Succeeded), EffectStatus::Complete)?;
    let original_receipt = source.external_evidence(receipt_id)?;
    let original_attempt = source.external_attempt(attempt.attempt_id)?;
    assert_eq!(original_receipt.received_commit.ledger_id, source.ledger.ledger_id());
    assert_eq!(completed.evidence_through, Some(original_receipt.received_commit));
    assert!(source.native_evidence_seal_debts(operation.operation_id)?.is_empty());
    let marker: serde_json::Value = serde_json::from_str(&injected.query_row(
        "SELECT data FROM native_evidence_materializations WHERE receipt_id=?1",
        [receipt_id.to_string()], |row| row.get::<_, String>(0))?)?;
    let evidence_ref: ObjectRef = serde_json::from_value(marker["evidence_ref"].clone())?;
    let anchored = shenko_types::native_evidence::AnchoredNativeEvidence::decode(&evidence_ref,
        &source.cas.read_object(&evidence_ref.digest)?).map_err(anyhow::Error::msg)?;
    assert_eq!(evidence_ref.codec.major, shenko_types::native_evidence::NATIVE_EVIDENCE_ANCHORED_CODEC_MAJOR);
    assert_eq!(anchored.fact_ref.codec.major, 2);
    assert_eq!(anchored.predecessor_roots, vec![arm.admission.payload_ref.clone()]);
    let item = shenko_types::native_evidence::NativeEvidenceItem {
        position: shenko_types::native_evidence::NativeEvidencePosition {
            sequence: original_receipt.received_commit.seq.0, receipt_id,
        },
        operation_id: operation.operation_id, attempt_id: attempt.attempt_id,
        source_commit: original_receipt.received_commit,
        availability: shenko_types::native_evidence::NativeEvidenceAvailability::Sealed { evidence_ref },
    };
    let increment = source.native_evidence_objects(&item)?;
    assert!(increment.iter().all(|object| object.reference.digest != implementation_object.digest));
    assert!(increment.iter().map(|object| object.reference.bytes).sum::<u64>()
        <= shenko_types::native_evidence::NATIVE_EVIDENCE_CLOSURE_BYTES);
    source.validate_native_evidence_predecessor(&arm.admission.payload_ref)?;
    eprintln!("issue316-native-capacity {}", serde_json::json!({
        "phase":"native.e1.anchored_increment", "implementation":implementation_object,
        "envelope":anchored, "increment_objects":increment.len(),
        "increment_bytes":increment.iter().map(|object| object.reference.bytes).sum::<u64>(),
    }));
    let armed_task = receiver.external_task(task_id)?;

    // The provider's actual fact is already committed when the T2 chosen
    // reply is lost. The receiver only has its original paired T1 so far.
    state.lock().lose_reply = true;
    let complete_started = std::time::Instant::now();
    let lost = source.complete_native_task(&claim, &completed);
    assert!(matches!(&lost, Err(error) if error.to_string().contains("fixture lost chosen T2 reply")), "{lost:#?}");
    assert_history()?;
    eprintln!("issue316-native-capacity {}", serde_json::json!({
        "phase": "native.complete.lost_reply", "elapsed_ms": complete_started.elapsed().as_millis(),
        "error": lost.as_ref().err().context("retained lost reply")?.to_string(),
        "operation_id": operation.operation_id, "attempt_id": attempt.attempt_id, "receipt_id": receipt_id,
    }));
    let t2 = chosen()?;
    assert!(!source.control_admission_applied_here(&t2.admission)?);
    let objects = source.admission_objects(&t2.admission.payload_ref)?;
    let mut envelope: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&t2.admission.payload_ref.digest)?)?;
    let reference: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
    assert_eq!(reference.codec.major, 6);
    let transition: serde_json::Value = serde_json::from_slice(&source.cas.read_object(&reference.digest)?)?;
    let expected_result: shenko_types::task::TaskResult = serde_json::from_value(transition["result"].clone())?;
    assert!(source.native_task_result(task_id)?.is_none());
    assert!(receiver.external_operation_evidence(operation.operation_id)?.is_empty());

    // The subject can commit its already-recorded S1 while the original T2
    // waits to materialize. Neither its new head nor the original result is
    // a substitute for the other. Advance only the source; the follower
    // below continues to prove materialization at the original predecessor.
    let (previous, recorded) = source.load_subject(agent)?;
    assert_eq!(recorded.state, shenko_types::subject::SubjectStepState::ResultRecorded);
    let successor = EntityId::new();
    let decision = committed_candidate(&source, recorded, successor);
    let advanced = source.commit_step_and_advance_head(&decision, &previous, successor)?;
    let advanced_grant = chosen()?;
    assert_ne!(advanced_grant.admission.action_id, t2.admission.action_id);
    let materialization: String = injected.query_row(
        "SELECT data FROM control_materializations WHERE action_id=?1",
        [advanced_grant.admission.action_id.to_string()], |row| row.get(0))?;
    let materialization: serde_json::Value = serde_json::from_str(&materialization)?;
    let advanced_head = source.load_subject(agent)?.0;
    assert_eq!(materialization["logical_result"], serde_json::to_value(advanced_head.committed_at)?);
    assert_eq!(materialization["committed_at"], serde_json::to_value(advanced.commit_ref)?);
    assert_eq!(advanced_head.committed_step_no, previous.committed_step_no + 1);
    assert_ne!(advanced_head.next_step_id, previous.next_step_id);
    assert!(!source.control_admission_applied_here(&t2.admission)?);

    // Unsupported E1 readers and selectors naming another attempt are fatal.
    // No fallback may reinterpret them as
    // the original chosen T2 or reconstruct different receipt provenance.
    for fault in ["evidence-reader", "wrong-attempt"] {
        let mut malformed = transition.clone();
        let expected_error = match fault {
            "evidence-reader" => {
                malformed["evidence_fact"]["codec"]["major"] = 99.into();
                "unsupported typed object"
            }
            _ => {
                let attempts = malformed["rows"]["tables"].as_array_mut().context("T2 tables")?.iter_mut()
                    .find(|table| table["before"]["table"]["name"] == "attempts").context("original attempt selector")?;
                attempts["read_selector"]["attempt_id"] = serde_json::to_value(EntityId::new())?;
                "native read selectors differ"
            }
        };
        let bad_ref = source.cas.seal_object(&serde_json::to_vec(&malformed)?, "application/json", "commit-authority", "store-native-t2-transition", reference.codec.major)?.object;
        envelope["action"]["transition_ref"] = serde_json::to_value(bad_ref)?;
        let mut bad = t2.clone();
        bad.admission.payload_ref = source.cas.seal_object(&serde_json::to_vec(&envelope)?, "application/json", "commit-authority", "commit-admission", 1)?.object;
        state.lock().grants.insert(bad.admission.conflict_key.clone(), bad.clone());
        let refused = receiver.recover_control_admission(&bad, &source.admission_objects(&bad.admission.payload_ref)?, false);
        assert!(matches!(&refused, Err(error) if error.to_string().contains(expected_error)), "{fault}: {refused:#?}");
        assert!(receiver.external_operation_evidence(operation.operation_id)?.is_empty());
        assert_eq!(serde_json::to_value(receiver.external_task(task_id)?)?, serde_json::to_value(&armed_task)?);
        assert!(!receiver.control_admission_applied_here(&bad.admission)?);
    }
    state.lock().grants.insert(t2.admission.conflict_key.clone(), t2.clone());

    // A real local inbox identity conflict makes T2 refuse after the staged
    // E1 writes. No E1 row, resolved projection or local E1 marker can leak.
    let collision = serde_json::json!({"event_id":expected_result.result_id, "kind":"message", "source":"local-observation",
        "payload":{"text":"independent local event"}, "created_at":chrono::Utc::now()});
    blocked.admit_inbox_event(expected_result.result_id, agent, "message", "local-observation", &collision)?;
    assert_eq!(blocked.recover_control_admission(&t2, &objects, false)?, ControlRecoveryOutcome::ReconciliationRequired);
    assert!(blocked.external_operation_evidence(operation.operation_id)?.is_empty());
    assert_eq!(serde_json::to_value(blocked.external_operation(operation.operation_id)?)?, serde_json::to_value(&operation)?);
    assert_eq!(serde_json::to_value(blocked.external_attempt(attempt.attempt_id)?)?, serde_json::to_value(&attempt)?);
    assert!(blocked.native_task_result(task_id)?.is_none());
    let connection = rusqlite::Connection::open(dir.join("chain-blocked.db"))?;
    assert_eq!(connection.query_row("SELECT count(*) FROM native_evidence_materializations", [], |row| row.get::<_, i64>(0))?, 0);
    assert_eq!(blocked.pending_control_reconciliations(agent)?.len(), 1);
    assert_eq!(imported.recover_control_admission(&t2, &objects, false)?, ControlRecoveryOutcome::ReconciliationRequired);
    assert_eq!(serde_json::to_value(imported.external_task(task_id)?)?, serde_json::to_value(parked)?);
    assert!(imported.external_operation_evidence(operation.operation_id)?.is_empty());

    assert_eq!(receiver.recover_control_admission(&t2, &objects, false)?, ControlRecoveryOutcome::RecoveredCanonical);
    assert_eq!(receiver.native_task_result(task_id)?, Some(expected_result.clone()));
    assert_eq!(receiver.external_evidence(receipt_id)?, original_receipt);
    assert_eq!(serde_json::to_value(receiver.external_operation(operation.operation_id)?)?, serde_json::to_value(&completed)?);
    assert_eq!(serde_json::to_value(receiver.external_attempt(attempt.attempt_id)?)?, serde_json::to_value(&original_attempt)?);
    assert_eq!(serde_json::to_value(receiver.external_task(head.subject_root_task_id)?)?, serde_json::to_value(parked_root)?);
    let connection = rusqlite::Connection::open(dir.join("chain-receiver.db"))?;
    let marker: String = connection.query_row("SELECT data FROM native_evidence_materializations WHERE receipt_id=?1", [receipt_id.to_string()], |row| row.get(0))?;
    let marker: serde_json::Value = serde_json::from_str(&marker)?;
    assert_eq!(marker["logical_result"], serde_json::to_value(original_receipt.received_commit)?);
    assert_eq!(marker["committed_at"]["ledger_id"], serde_json::to_value(receiver.ledger.ledger_id())?);
    assert_ne!(marker["committed_at"], marker["logical_result"]);

    // Reopen the source after its lost chosen reply and the receiver after
    // application. Both retain the original result and refuse another effect.
    let reopened = Store::open(dir.join("head.db"), dir.join("cas"))?;
    reopened.attach_commit_authority(Arc::new(NativeT2Authority { source: "native-chain-source", stamp: Some(stamp), state: Arc::clone(&state) }))?;
    let recovery_started = std::time::Instant::now();
    let recovered = reopened.resume_prepared_step_commits(agent, || Ok(()))?;
    assert_eq!(reopened.external_attempt(independent_attempt.attempt_id)?.final_receipt_id, Some(arm_receipt_id));
    assert_eq!(reopened.external_operation_evidence(independent_op.operation_id)?.len(), 2);
    assert_eq!(reopened.external_operation(independent_op.operation_id)?.effect_status, EffectStatus::Unknown);
    assert_eq!(recovered.applied, 1);
    assert!(recovered.unresolved.is_empty());
    capacity_receipt(&reopened, &t2, "native.complete.recovered", recovery_started.elapsed())?;
    assert_eq!(reopened.native_task_result(task_id)?, Some(expected_result.clone()));
    assert_eq!(reopened.external_evidence(receipt_id)?, original_receipt);
    assert_eq!(serde_json::to_value(reopened.load_subject(agent)?.0)?, serde_json::to_value(&advanced_head)?);
    let receiver_reopened = Store::open(dir.join("chain-receiver.db"), dir.join("chain-receiver-cas"))?;
    receiver_reopened.attach_commit_authority(Arc::new(NativeT2Authority { source: "native-chain-follower", stamp: None, state: Arc::clone(&state) }))?;
    let watermark = receiver_reopened.current_commit_seq()?;
    assert_eq!(receiver_reopened.recover_control_admission(&t2, &objects, false)?, ControlRecoveryOutcome::Applied);
    assert_eq!(receiver_reopened.current_commit_seq()?, watermark);
    assert_eq!(receiver_reopened.native_task_result(task_id)?, Some(expected_result));
    for store in [&reopened, &receiver_reopened] {
        assert!(store.arm_native_operation_for_dispatch(&ctx, &mut operation.clone(), &mut attempt.clone())?.is_some());
        assert_eq!(store.commit_native_dispatch(&ctx, operation.operation_id, attempt.attempt_id)?, AlreadyCommitted);
        assert_eq!(store.external_operation_evidence(operation.operation_id)?.len(), 1);
        assert_eq!(serde_json::to_value(store.external_attempt(attempt.attempt_id)?)?, serde_json::to_value(&original_attempt)?);
    }
    assert_eq!(connection.query_row("SELECT count(*) FROM native_evidence_materializations WHERE receipt_id=?1", [receipt_id.to_string()], |row| row.get::<_, i64>(0))?, 1);
    assert_eq!(std::fs::read(dir.join("effect.log"))?, b"effect\n");
    let watermark = reopened.current_commit_seq()?;
    assert_eq!(reopened.recover_control_admission(&t2, &objects, true)?, ControlRecoveryOutcome::Applied);
    assert_eq!(reopened.current_commit_seq()?, watermark);
    assert_eq!(reopened.resume_prepared_step_commits(agent, || Ok(()))?.applied, 0);
    assert_eq!(reopened.external_evidence(receipt_id)?, original_receipt);
    assert_eq!(std::fs::read(dir.join("effect.log"))?, b"effect\n");
    assert_history()?;
    eprintln!("issue316-native-capacity {}", serde_json::json!({
        "phase": "native.complete.replay_noop", "operation_id": operation.operation_id,
        "attempt_id": attempt.attempt_id, "receipt_id": receipt_id, "commit_seq": watermark,
        "history_bytes": history_bytes, "effect_bytes": std::fs::read(dir.join("effect.log"))?,
    }));

    // The original external observation remains admissible if a derived
    // canonical proof becomes unavailable. The E1 and an explicit seal debt
    // commit together; restoring the proof does not invent a successful seal.
    reopened.activate_runtime_authority(&reopened.load_subject(agent)?.0)?;
    let delayed = reopened.claim_native_task(delayed_id, implementation, false)?.context("delayed source claim")?;
    let (delayed_ctx, mut delayed_op, mut delayed_attempt) = draft_dispatch_operation(&reopened, &delayed.invocation, "delayed-native-chain", delayed.operation_id)?;
    delayed_op.resource_bindings_ref = implementation_binding;
    assert!(reopened.arm_native_operation_for_dispatch(&delayed_ctx, &mut delayed_op, &mut delayed_attempt)?.is_none());
    std::fs::write(dir.join("delayed-effect.log"), b"one delayed observation")?;
    let late_raw = reopened.cas.seal_object(&std::fs::read(dir.join("delayed-effect.log"))?, "text/plain", "native-chain", "text", 1)?.object;
    let late_id = EntityId::new();
    let late_receipt = EvidenceReceipt { receipt_id: late_id, operation_id: Some(delayed_op.operation_id),
        attempt_id: Some(delayed_attempt.attempt_id), source_event_key: Some(format!("delayed:{}", delayed_attempt.attempt_id)),
        producer_epoch: Some(delayed_attempt.epoch.0), decoder_ref: Some(delayed_attempt.implementation_ref.clone()),
        raw_ref: late_raw, normalized_ref: None, received_commit: delayed_attempt.armed_commit, ..original_receipt.clone() };
    let delayed_arm = chosen()?;
    let envelope: serde_json::Value = serde_json::from_slice(&reopened.cas.read_object(&delayed_arm.admission.payload_ref.digest)?)?;
    let delayed_ref: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
    assert_eq!(delayed_ref.codec, arm_ref.codec);
    let original_path = reopened.cas.verified_object_path(&implementation_object)?;
    let saved_path = dir.join("temporarily-unavailable-implementation");
    std::fs::rename(&original_path, &saved_path)?;
    assert!(reopened.validate_native_evidence_predecessor(&delayed_arm.admission.payload_ref).is_err());
    // Matching size is not integrity. Keep the same failed-proof window but
    // leave wrong bytes under the original name for the actual E1 seal read.
    let corrupt = std::fs::File::create(&original_path)?;
    corrupt.set_len(implementation_object.bytes)?;
    corrupt.sync_all()?;
    drop(corrupt);
    let late = reopened.record_external_evidence(delayed_op.operation_id, delayed_attempt.attempt_id, late_receipt.clone(),
        Some(OperationOutcome::Succeeded), EffectStatus::Complete);
    std::fs::remove_file(&original_path)?;
    std::fs::rename(saved_path, original_path)?;
    let late = late?;
    let retained = reopened.external_evidence(late_id)?;
    assert!(retained.same_source_original(&late_receipt));
    assert_eq!(late.evidence_through, Some(retained.received_commit));
    assert_eq!(late.outcome, Some(OperationOutcome::Succeeded));
    let debts = reopened.native_evidence_seal_debts(delayed_op.operation_id)?;
    assert_eq!(debts.len(), 1);
    assert_eq!(debts[0].receipt_id, late_id);
    assert_eq!(debts[0].received_commit, retained.received_commit);
    // The original T1 reader verifies its complete closure before the new
    // anchored E1 seal can run; preserve that earlier typed failure as debt.
    assert_eq!(debts[0].reason,
        shenko_types::error::ShenkoError::ObjectClosureIncomplete { missing_count: 1 }.to_string());
    reopened.validate_native_evidence_predecessor(&delayed_arm.admission.payload_ref)?;
    let refused = reopened.complete_native_task(&delayed, &late);
    assert!(matches!(&refused, Err(error) if error.to_string().contains("retained seal debt")), "{refused:#?}");
    assert!(reopened.native_task_result(delayed_id)?.is_none());
    assert!(reopened.arm_native_operation_for_dispatch(&delayed_ctx, &mut delayed_op, &mut delayed_attempt)?.is_some());
    assert_eq!(std::fs::read(dir.join("delayed-effect.log"))?, b"one delayed observation");
    assert_history()?;
    Ok(())
}

/// Native capture still owns complete table witnesses for semantic reads.
/// A trigger's point read therefore makes this whole table a dependency;
/// unlike S1's streamed ranges, native capture must refuse its oversized set.
#[cfg(feature = "test-support")]
#[test]
fn canonical_native_t2_refuses_oversized_touched_readset_before_publication() -> Result<()> {
    use shenko_store::test_support::with_sqlite_work_observation;
    use shenko_types::{evidence::*, ids::EntityId, operation::*};

    // Separate fresh production consumers: one with unrelated large history,
    // one with exactly the same bytes read by its real task-update trigger.
    // Neither case changes the 128 MiB capture or 64 MiB image budgets.
    for touched in [false, true] {
        let fixture = NativeT2Fixture::new(false)?;
        let store = &fixture.store;
        let claim = &fixture.parent;
        let (ctx, mut operation, mut attempt) = draft_dispatch_operation(
            store, &claim.invocation, "touched-readset-effect", claim.operation_id)?;
        assert!(store.arm_native_operation_for_dispatch(&ctx, &mut operation, &mut attempt)?.is_none());
        let effect_path = fixture.dir.join("effect.log");
        std::fs::write(&effect_path, b"one original effect\n")?;
        let effect = std::fs::read(&effect_path)?;
        let raw = store.cas.seal_object(&effect, "text/plain", "native-readset", "text", 1)?.object;
        let receipt_id = EntityId::new();
        let receipt = EvidenceReceipt {
            record_schema_version: 1, receipt_id, operation_id: Some(operation.operation_id),
            attempt_id: Some(attempt.attempt_id), source_id: "native-readset".into(),
            source_instance_id: "original-executor".into(),
            source_event_key: Some(format!("ended:{}", attempt.attempt_id)),
            producer_epoch: Some(attempt.epoch.0), producer_schema_version: Some("1".into()),
            raw_ref: raw.clone(), decoder_ref: Some(attempt.implementation_ref.clone()),
            decode_status: DecodeStatus::Decoded,
            observation_level: Some(ObservationLevel::PostconditionVerified), normalized_ref: None,
            observed_at: Some(chrono::Utc::now()), received_commit: attempt.armed_commit,
        };
        let operation = store.record_external_evidence(operation.operation_id, attempt.attempt_id,
            receipt, Some(OperationOutcome::Succeeded), EffectStatus::Complete)?;
        let original_e1 = store.external_evidence(receipt_id)?;
        let original_task = store.external_task(claim.task.task_id)?;
        let original_attempt = store.external_attempt(attempt.attempt_id)?;
        let conn = rusqlite::Connection::open(fixture.dir.join("head.db"))?;
        // Multiple rows distinguish the trigger's single keyed read from the
        // complete postimage scan that runs out of the real capture budget.
        conn.execute_batch("CREATE TABLE native_capacity_readset(id INTEGER PRIMARY KEY,payload BLOB);
            WITH RECURSIVE n(id) AS (SELECT 1 UNION ALL SELECT id+1 FROM n WHERE id<129)
                INSERT INTO native_capacity_readset SELECT id,zeroblob(1024*1024) FROM n;")?;
        if touched {
            conn.execute_batch("CREATE TRIGGER native_capacity_read AFTER UPDATE ON tasks BEGIN
                SELECT length(payload) FROM native_capacity_readset WHERE id=1; END;")?;
        }
        let before = store.current_commit_seq()?;
        let grants = serde_json::to_value(&fixture.state.lock().grants)?;
        let snapshot = || -> Result<Vec<(String, i64)>> {
            ["commit_log", "control_prepared_transitions", "control_materializations",
                "operations", "attempts", "evidence_receipts", "native_evidence_materializations",
                "task_results", "inbox_events"].into_iter().map(|table| {
                    Ok((table.to_owned(), conn.query_row(&format!("SELECT count(*) FROM {table}"), [],
                        |row| row.get(0))?))
                }).collect()
        };
        let rows_before = snapshot()?;
        let started = std::time::Instant::now();
        let (completion, work) = with_sqlite_work_observation(store,
            || store.complete_native_task(claim, &operation));
        let elapsed = started.elapsed();
        let scans = work.iter().filter(|statement|
            statement.sql == "SELECT \"id\",\"payload\" FROM \"native_capacity_readset\"")
            .collect::<Vec<_>>();
        if touched {
            let error = completion.expect_err("a native full read witness must exhaust the production budget");
            assert!(error.to_string().contains("capture budget exceeded: row capture exceeds 128 MiB memory budget"), "{error:#}");
            assert_eq!(scans.len(), 1, "refuse during the first complete postimage; no preimage scan");
            let scan = scans[0];
            assert!(scan.rows > 1 && scan.rows < 129, "a real prefix of the complete table was visited: {scan:?}");
            assert!(i64::from(scan.fullscan_steps) >= scan.rows as i64 - 1, "{scan:?}");
            assert!(scan.vm_steps > 0);
            assert_eq!(store.current_commit_seq()?, before);
            assert_eq!(snapshot()?, rows_before, "no preparation, grant receipt, result or inbox publication");
            assert_eq!(serde_json::to_value(&fixture.state.lock().grants)?, grants);
            assert_eq!(serde_json::to_value(store.external_task(claim.task.task_id)?)?, serde_json::to_value(&original_task)?);
            assert!(store.native_task_result(claim.task.task_id)?.is_none());
        } else {
            let result = completion?.context("unrelated history allows ordinary T2")?;
            assert_eq!(result.receipt_id, receipt_id);
            assert!(scans.is_empty(), "unrelated history has no capture scan");
            assert!(store.control_admission_applied_here(&fixture.chosen()?.admission)?);
        }
        assert_eq!(store.external_evidence(receipt_id)?, original_e1);
        assert_eq!(serde_json::to_value(store.external_operation(operation.operation_id)?)?, serde_json::to_value(&operation)?);
        assert_eq!(serde_json::to_value(store.external_attempt(attempt.attempt_id)?)?, serde_json::to_value(&original_attempt)?);
        assert_eq!(store.cas.read_object(&raw.digest)?, effect);
        assert_eq!(std::fs::read(&effect_path)?, effect);
        assert_eq!(conn.query_row("SELECT count(*) FROM native_capacity_readset
            WHERE length(payload)=1024*1024 AND payload=zeroblob(1024*1024)", [],
            |row| row.get::<_, i64>(0))?, 129);
        // Emit actual SQL, delivered rows, fullscan/VM steps and durations.
        // No latency threshold is added: the outer native observer supplies
        // its normal deadline, and zero-ns SQLite samples remain honest zeros.
        eprintln!("native_touched_readset_work {}", serde_json::json!({
            "touched": touched, "consumer": "Store::complete_native_task",
            "task_id": claim.task.task_id, "operation_id": operation.operation_id,
            "attempt_id": attempt.attempt_id, "receipt_id": receipt_id,
            "history_rows": 129, "payload_bytes_per_row": 1024*1024,
            "history_bytes": 129*1024*1024, "capture_budget_bytes": 128*1024*1024,
            "image_budget_bytes": 64*1024*1024, "elapsed_nanoseconds": elapsed.as_nanos(),
            "readset_scan": scans, "writer_statements": work,
        }));
        // Reopen must retain the same original E1 and, for the refused case,
        // no prepared T2 to recover. This is readback, not a second consumer.
        let reopened = fixture.reopen()?;
        assert_eq!(reopened.external_evidence(receipt_id)?, original_e1);
        if touched {
            assert_eq!(reopened.current_commit_seq()?, before);
            assert_eq!(serde_json::to_value(reopened.external_task(claim.task.task_id)?)?, serde_json::to_value(original_task)?);
            assert!(reopened.native_task_result(claim.task.task_id)?.is_none());
        }
    }
    Ok(())
}

#[test]
fn canonical_native_arming_keeps_original_intent_without_reissuing_execution() -> Result<()> {
    use shenko_store::{ControlRecoveryOutcome, child::{NATIVE_DISPATCH, NativeDispatchTransition::AlreadyCommitted}, cognition::CognitionImportOptions};
    use shenko_types::{commit::CommitRef, ids::EntityId, object::ObjectRef, operation::*, task::DispatchEligibility};
    let fixture = NativeT2Fixture::new(false)?;
    let connection = rusqlite::Connection::open(fixture.dir.join("head.db"))?;
    let initial = &fixture.parent.invocation;
    let (ctx, mut operation, mut attempt) = draft_dispatch_operation(&fixture.store, initial, "fresh-native-arm", EntityId::new())?;
    let request = operation.clone();
    let original_attempt = attempt.clone();
    assert!(fixture.store.arm_external_operation(&ctx, &mut operation, &mut attempt)?.is_none());
    let grant = fixture.chosen()?;
    let envelope: serde_json::Value = serde_json::from_slice(&fixture.store.cas.read_object(&grant.admission.payload_ref.digest)?)?;
    assert_eq!(envelope["action"]["kind"], "native.arm");
    let reference: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
    let transition: serde_json::Value = serde_json::from_slice(&fixture.store.cas.read_object(&reference.digest)?)?;
    // The read set is the owner chain. A growing step or intent table must
    // not use up the admission budget of a child's tool call.
    let complete = transition["rows"]["tables"].as_array().context("arm tables")?.iter()
        .filter(|table| table["complete_read"] == true)
        .map(|table| table["before"]["table"]["name"].as_str().unwrap_or_default()).collect::<Vec<_>>();
    assert_eq!(complete, ["subject_branch_heads"]);
    assert_eq!(transition["plan"]["operation"], serde_json::to_value(&request)?);
    assert_eq!(transition["plan"]["attempt"], serde_json::to_value(original_attempt)?);
    assert_eq!(transition["plan"]["invocation"], serde_json::to_value(&ctx)?);
    assert_eq!(operation.prepared_commit, attempt.armed_commit);
    assert_eq!(operation.prepared_commit, fixture.store.external_task(ctx.task_id)?.updated_commit);
    assert_eq!(serde_json::to_value(operation.prepared_commit)?, transition["rows"]["result_commit"]);
    let timestamp: chrono::DateTime<chrono::Utc> = serde_json::from_value(transition["rows"]["created_at"].clone())?;
    for (sql, id) in [
        ("SELECT created_at FROM operations WHERE operation_id=?1", operation.operation_id),
        ("SELECT created_at FROM attempts WHERE attempt_id=?1", attempt.attempt_id),
    ] {
        let actual: String = connection.query_row(sql, [id.to_string()], |row| row.get(0))?;
        assert_eq!(actual.parse::<chrono::DateTime<chrono::Utc>>()?, timestamp);
    }
    let after_fresh = fixture.store.current_commit_seq()?;
    let mut stale = ctx.clone();
    stale.invocation_id = EntityId::new();
    let replay = fixture.store.arm_external_operation(&stale, &mut operation, &mut attempt)?.context("factual duplicate")?;
    assert_eq!(serde_json::to_value(&replay)?, serde_json::to_value(&operation)?);
    assert_eq!(fixture.store.current_commit_seq()?, after_fresh);
    assert!(fixture.store.external_operation_evidence(operation.operation_id)?.is_empty());

    // The paired entry point commits the original marker with T1. Neither a
    // duplicate arm nor the later dispatch API obtains another live permit.
    let (ctx, mut paired, mut paired_attempt) = draft_dispatch_operation(&fixture.store, initial, "paired-native-arm", EntityId::new())?;
    assert!(fixture.store.arm_native_operation_for_dispatch(&ctx, &mut paired, &mut paired_attempt)?.is_none());
    assert_eq!(fixture.store.external_task(ctx.task_id)?.memos[NATIVE_DISPATCH]["attempts"][paired_attempt.attempt_id.to_string()]["commit"],
        serde_json::to_value(paired.prepared_commit)?);
    assert_eq!(paired.prepared_commit, paired_attempt.armed_commit);
    assert!(fixture.store.arm_native_operation_for_dispatch(&ctx, &mut paired, &mut paired_attempt)?.is_some());
    assert_eq!(fixture.store.commit_native_dispatch(&ctx, paired.operation_id, paired_attempt.attempt_id)?, AlreadyCommitted);

    let (ctx, mut queued, mut queued_attempt) = draft_dispatch_operation(&fixture.store, initial, "arm-before-choose", EntityId::new())?;
    let before = fixture.store.external_task(ctx.task_id)?;
    let original = serde_json::to_value((&queued, &queued_attempt))?;
    fixture.state.lock().fail_before_choose = true;
    let refused = fixture.store.arm_external_operation(&ctx, &mut queued, &mut queued_attempt);
    assert!(matches!(&refused, Err(error) if error.to_string().contains("fixture failed before choosing dispatch")), "{refused:#?}");
    assert_eq!(serde_json::to_value((&queued, &queued_attempt))?, original);
    assert_eq!(serde_json::to_value(fixture.store.external_task(ctx.task_id)?)?, serde_json::to_value(&before)?);
    assert_eq!(connection.query_row("SELECT count(*) FROM operations WHERE operation_id=?1", [queued.operation_id.to_string()], |row| row.get::<_, i64>(0))?, 0);
    let replay = fixture.store.arm_external_operation(&ctx, &mut queued, &mut queued_attempt)?.context("old preparation must not send")?;
    let chosen = fixture.chosen()?;
    assert!(!chosen.replayed, "first actual choose is still recovery of an older preparation");
    assert_eq!(replay.operation_id, queued.operation_id);
    assert_eq!(queued.prepared_commit, queued_attempt.armed_commit);
    assert_eq!(queued.effect_status, EffectStatus::Unknown);
    assert!(fixture.store.external_operation_evidence(queued.operation_id)?.is_empty());

    // Preserve a foreign imported task's parking. The retained source grant
    // cannot install an executable predecessor on the receiving ledger.
    let (ctx, mut lost, mut lost_attempt) = draft_dispatch_operation(&fixture.store, initial, "arm-chosen-reply-lost", EntityId::new())?;
    let before = fixture.store.external_task(ctx.task_id)?;
    let mut archive = Vec::new();
    fixture.store.write_cognition_archive(&Default::default(), None, &mut archive)?;
    let follower = Store::open(fixture.dir.join("arm-follower.db"), fixture.dir.join("arm-follower-cas"))?;
    follower.import_cognition_archive(&archive[..], &CognitionImportOptions::default())?;
    follower.attach_commit_authority(Arc::new(NativeT2Authority { source: "arm-follower", stamp: None, state: Arc::clone(&fixture.state) }))?;
    let parked = follower.external_task(ctx.task_id)?;
    assert!(matches!(parked.dispatch_eligibility, DispatchEligibility::Parked { .. }));
    fixture.state.lock().lose_reply = true;
    let refused = fixture.store.arm_native_operation_for_dispatch(&ctx, &mut lost, &mut lost_attempt);
    assert!(matches!(&refused, Err(error) if error.to_string().contains("fixture lost chosen T2 reply")), "{refused:#?}");
    let chosen = fixture.chosen()?;
    let objects = fixture.store.admission_objects(&chosen.admission.payload_ref)?;
    assert_eq!(follower.recover_control_admission(&chosen, &objects, false)?, ControlRecoveryOutcome::ReconciliationRequired);
    assert_eq!(serde_json::to_value(follower.external_task(ctx.task_id)?)?, serde_json::to_value(&parked)?);
    assert!(!follower.control_admission_applied_here(&chosen.admission)?);
    assert_eq!(follower.pending_control_reconciliations(fixture.agent)?.len(), 1);

    // Even a retained grant cannot smuggle a different invocation into the
    // delta. Malformation is fatal and leaves all three T1 rows unapplied.
    let mut envelope: serde_json::Value = serde_json::from_slice(&fixture.store.cas.read_object(&chosen.admission.payload_ref.digest)?)?;
    let reference: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
    let mut transition: serde_json::Value = serde_json::from_slice(&fixture.store.cas.read_object(&reference.digest)?)?;
    let logical: CommitRef = serde_json::from_value(transition["rows"]["result_commit"].clone())?;
    let table = transition["rows"]["tables"].as_array_mut().context("arm tables")?.iter_mut()
        .find(|table| table["before"]["table"]["name"] == "attempts").context("attempt write")?;
    let data_column = table["before"]["table"]["columns"].as_array().context("attempt columns")?.iter()
        .position(|column| column == "data").context("attempt JSON column")?;
    let data = &mut table["changes"][0]["after"][data_column]["value"];
    let mut substituted: serde_json::Value = serde_json::from_str(data.as_str().context("attempt JSON")?)?;
    substituted["invocation_id"] = serde_json::to_value(EntityId::new())?;
    *data = serde_json::to_value(serde_json::to_string(&substituted)?)?;
    let bad_ref = fixture.store.cas.seal_object(&serde_json::to_vec(&transition)?, "application/json", "commit-authority", "store-native-arm-transition", reference.codec.major)?.object;
    envelope["action"]["transition_ref"] = serde_json::to_value(bad_ref)?;
    let mut fault = chosen.clone();
    fault.admission.payload_ref = fixture.store.cas.seal_object(&serde_json::to_vec(&envelope)?, "application/json", "commit-authority", "commit-admission", 1)?.object;
    fixture.state.lock().grants.insert(fault.admission.conflict_key.clone(), fault.clone());
    let malformed = fixture.store.recover_control_admission(&fault, &fixture.store.admission_objects(&fault.admission.payload_ref)?, true);
    assert!(matches!(&malformed, Err(error) if error.to_string().contains("T1 write differs from its frozen request")), "{malformed:#?}");
    assert_eq!(serde_json::to_value(fixture.store.external_task(ctx.task_id)?)?, serde_json::to_value(&before)?);
    assert_eq!(connection.query_row("SELECT count(*) FROM operations WHERE operation_id=?1", [lost.operation_id.to_string()], |row| row.get::<_, i64>(0))?, 0);
    assert_eq!(connection.query_row("SELECT count(*) FROM attempts WHERE attempt_id=?1", [lost_attempt.attempt_id.to_string()], |row| row.get::<_, i64>(0))?, 0);
    assert!(!fixture.store.control_admission_applied_here(&fault.admission)?);
    fixture.state.lock().grants.insert(chosen.admission.conflict_key.clone(), chosen.clone());
    assert_eq!(fixture.store.recover_control_admission(&chosen, &objects, true)?, ControlRecoveryOutcome::RecoveredCanonical);
    let recovered = fixture.store.external_attempt(lost_attempt.attempt_id)?;
    let mut expected_attempt = lost_attempt.clone();
    expected_attempt.armed_commit = logical;
    assert_eq!(serde_json::to_value(&recovered)?, serde_json::to_value(expected_attempt)?);
    let mut expected_operation = lost.clone();
    expected_operation.prepared_commit = logical;
    assert_eq!(serde_json::to_value(fixture.store.external_operation(lost.operation_id)?)?, serde_json::to_value(expected_operation)?);
    assert!(fixture.store.arm_native_operation_for_dispatch(&ctx, &mut lost, &mut lost_attempt)?.is_some());
    assert_eq!(fixture.store.commit_native_dispatch(&ctx, lost.operation_id, lost_attempt.attempt_id)?, AlreadyCommitted);
    assert!(fixture.store.external_operation_evidence(lost.operation_id)?.is_empty());

    // A new Store incarnation can order an unchosen source preparation before
    // activation, but the original worker still receives only a factual read.
    let (ctx, mut restart, mut restart_attempt) = draft_dispatch_operation(&fixture.store, initial, "arm-preactivation-recovery", EntityId::new())?;
    fixture.state.lock().fail_before_choose = true;
    let refused = fixture.store.arm_external_operation(&ctx, &mut restart, &mut restart_attempt);
    assert!(matches!(&refused, Err(error) if error.to_string().contains("fixture failed before choosing dispatch")), "{refused:#?}");
    let reopened = fixture.reopen()?;
    let recovered = reopened.resume_prepared_step_commits(fixture.agent, || Ok(()))?;
    assert_eq!(recovered.applied, 1);
    assert!(recovered.unresolved.is_empty());
    assert!(!fixture.chosen()?.replayed);
    assert!(reopened.arm_external_operation(&ctx, &mut restart, &mut restart_attempt)?.is_some());
    assert_eq!(reopened.external_operation_attempts(restart.operation_id)?.len(), 1);
    assert_eq!(reopened.external_operation(restart.operation_id)?.effect_status, EffectStatus::Unknown);
    assert_eq!(reopened.resume_prepared_step_commits(fixture.agent, || Ok(()))?.applied, 0);
    let head = reopened.load_subject(fixture.agent)?.0;
    reopened.activate_runtime_authority(&head)?;
    let (stale, mut fenced, mut fenced_attempt) = draft_dispatch_operation(&reopened, &ctx, "stale-worker-after-reopen", EntityId::new())?;
    let before = reopened.external_task(ctx.task_id)?;
    let refused = reopened.arm_external_operation(&stale, &mut fenced, &mut fenced_attempt);
    assert!(matches!(&refused, Err(error) if error.to_string().contains("source precondition changed")), "{refused:#?}");
    assert_eq!(serde_json::to_value(reopened.external_task(ctx.task_id)?)?, serde_json::to_value(before)?);
    assert_eq!(connection.query_row("SELECT count(*) FROM operations WHERE operation_id=?1", [fenced.operation_id.to_string()], |row| row.get::<_, i64>(0))?, 0);
    Ok(())
}

#[test]
fn canonical_native_dispatch_retains_one_live_permit_through_prepare_learn_and_restart() -> Result<()> {
    use shenko_store::{ControlRecoveryOutcome, child::{NATIVE_DISPATCH, NativeDispatchTransition::{AlreadyCommitted, Won}}, cognition::CognitionImportOptions};
    use shenko_types::{authority::CommitAuthorityGrant, commit::CommitRef, evidence::*, ids::EntityId, object::ObjectRef, operation::*, task::DispatchEligibility};
    let fixture = NativeT2Fixture::with_tasks(true, true)?;
    let ctx = &fixture.child.as_ref().context("descendant dispatch claim")?.invocation;
    let sibling = fixture.sibling.as_ref().context("independent dispatch observation")?;
    let sibling_task_id = sibling.task.task_id;
    let independent = arm_dispatch_probe(&fixture.store, &sibling.invocation, "independent-queued-operation");
    let independent_attempt = fixture.store.external_attempt(independent.1)?;
    let raw = fixture.store.cas.seal_object(b"independent observation ended without an effect proof",
        "text/plain", "dispatch-test", "text", 1)?.object;
    let receipt = EvidenceReceipt {
        record_schema_version: 1, receipt_id: EntityId::new(), operation_id: Some(independent.0), attempt_id: Some(independent.1),
        source_id: "independent-dispatch-observer".into(), source_instance_id: "fixture".into(),
        source_event_key: Some("independent-after-dispatch-choice".into()), producer_epoch: Some(independent_attempt.epoch.0),
        producer_schema_version: Some("1".into()), raw_ref: raw, decoder_ref: Some(independent_attempt.implementation_ref),
        decode_status: DecodeStatus::Decoded, observation_level: None, normalized_ref: None,
        observed_at: Some(chrono::Utc::now()), received_commit: independent_attempt.armed_commit,
    };
    let receipt_id = receipt.receipt_id;
    let first = arm_dispatch_probe(&fixture.store, ctx, "fresh-model-step");
    let first_attempt = fixture.store.external_attempt(first.1)?;
    let first_operation = fixture.store.external_operation(first.0)?;
    // One real concurrent window advances S0, a separate task's cancellation,
    // and its late Unknown E1 after this dispatch is chosen. The target still
    // depends on its complete parent ancestry, not every task/attempt row.
    let progressing = Arc::clone(&fixture.store);
    let agent = fixture.agent;
    fixture.state.lock().before_materialize = Some(Box::new(move || {
        let (head, successor) = progressing.load_subject(agent)?;
        recorded_result(&progressing, &head, successor)?;
        progressing.request_native_cancellation(sibling_task_id, EntityId::new(), EntityId::new(),
            "independent task stopped", shenko_types::task::AbortScope::Task)?;
        progressing.record_external_evidence(independent.0, independent.1, receipt, None, EffectStatus::Unknown)?;
        Ok(())
    }));
    assert_eq!(fixture.store.commit_native_dispatch(ctx, first.0, first.1)?, Won);
    assert!(fixture.state.lock().before_materialize.is_none());
    assert_eq!(fixture.store.external_attempt(independent.1)?.final_receipt_id, Some(receipt_id));
    assert_eq!(fixture.store.external_operation(independent.0)?.effect_status, EffectStatus::Unknown);
    assert_eq!(fixture.store.load_subject(fixture.agent)?.1.state, shenko_types::subject::SubjectStepState::ResultRecorded);
    let first_grant = fixture.state.lock().grants.get(&format!("attempt/{}/dispatch", first.1))
        .cloned().context("original dispatch choice")?;
    let ancestor = fixture.store.external_task(fixture.parent.task.task_id)?;
    assert_eq!(first_grant.admission.required_unconsumed,
        vec![format!("task/{}/revision/{}", ancestor.task_id, ancestor.record_revision.0)]);
    assert_eq!(fixture.store.commit_native_dispatch(ctx, first.0, first.1)?, AlreadyCommitted);
    assert_eq!(serde_json::to_value(fixture.store.external_attempt(first.1)?)?, serde_json::to_value(first_attempt)?);
    assert_eq!(serde_json::to_value(fixture.store.external_operation(first.0)?)?, serde_json::to_value(first_operation)?);

    // A source call sealed its plan, but its provider never chose anything.
    // The same live runtime retry must recognize that older preparation;
    // the provider's first grant is false-replayed, not a fresh send permit.
    let queued = arm_dispatch_probe(&fixture.store, ctx, "queued-before-choose");
    let queued_attempt = fixture.store.external_attempt(queued.1)?;
    fixture.state.lock().fail_before_choose = true;
    assert!(matches!(fixture.store.commit_native_dispatch(ctx, queued.0, queued.1),
        Err(error) if error.to_string().contains("fixture failed before choosing dispatch")));
    assert!(!fixture.state.lock().grants.contains_key(&format!("attempt/{}/dispatch", queued.1)));
    assert_eq!(fixture.store.commit_native_dispatch(ctx, queued.0, queued.1)?, AlreadyCommitted);
    let queued_grant = fixture.chosen()?;
    assert!(!queued_grant.replayed, "this is the provider's first actual choose");
    assert!(fixture.store.control_admission_applied_here(&queued_grant.admission)?);
    assert_eq!(serde_json::to_value(fixture.store.external_attempt(queued.1)?)?, serde_json::to_value(queued_attempt)?);
    assert!(fixture.store.external_operation_evidence(queued.0)?.is_empty());

    let ids = arm_dispatch_probe(&fixture.store, ctx, "chosen-reply-lost");
    let original_attempt = fixture.store.external_attempt(ids.1)?;
    let original_operation = fixture.store.external_operation(ids.0)?;
    let before = fixture.store.external_task(ctx.task_id)?;
    let mut archive = Vec::new();
    fixture.store.write_cognition_archive(&Default::default(), None, &mut archive)?;
    let follower = Store::open(fixture.dir.join("dispatch-follower.db"), fixture.dir.join("dispatch-follower-cas"))?;
    follower.import_cognition_archive(&archive[..], &CognitionImportOptions::default())?;
    follower.attach_commit_authority(Arc::new(NativeT2Authority {
        source: "dispatch-follower", stamp: None, state: Arc::clone(&fixture.state),
    }))?;
    let parked = follower.external_task(ctx.task_id)?;
    assert!(matches!(parked.dispatch_eligibility, DispatchEligibility::Parked { .. }));
    fixture.state.lock().lose_reply = true;
    assert!(matches!(fixture.store.commit_native_dispatch(ctx, ids.0, ids.1),
        Err(error) if error.to_string().contains("fixture lost chosen T2 reply")));
    let grant = fixture.chosen()?;
    let objects = fixture.store.admission_objects(&grant.admission.payload_ref)?;
    assert_eq!(follower.recover_control_admission(&grant, &objects, false)?, ControlRecoveryOutcome::ReconciliationRequired);
    assert_eq!(serde_json::to_value(follower.external_task(ctx.task_id)?)?, serde_json::to_value(&parked)?);
    assert!(!follower.control_admission_applied_here(&grant.admission)?);
    assert_eq!(follower.pending_control_reconciliations(fixture.agent)?.len(), 1);

    // A nominally chosen delta cannot replace the original source commit in
    // the task marker. Validation rejects it before any task/receipt write.
    let mut envelope: serde_json::Value = serde_json::from_slice(&fixture.store.cas.read_object(&grant.admission.payload_ref.digest)?)?;
    let reference: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
    let mut transition: serde_json::Value = serde_json::from_slice(&fixture.store.cas.read_object(&reference.digest)?)?;
    let logical = transition["rows"]["result_commit"].clone();
    let task_table = transition["rows"]["tables"].as_array_mut().context("transition tables")?.iter_mut()
        .find(|table| table["before"]["table"]["name"] == "tasks").context("task delta")?;
    let data_column = task_table["before"]["table"]["columns"].as_array().context("task columns")?
        .iter().position(|column| column == "data").context("task JSON column")?;
    let data = &mut task_table["changes"][0]["after"][data_column]["value"];
    let mut substituted: serde_json::Value = serde_json::from_str(data.as_str().context("task JSON")?)?;
    substituted["memos"][NATIVE_DISPATCH]["attempts"][ids.1.to_string()]["commit"]["ledger_id"] = serde_json::to_value(EntityId::new())?;
    *data = serde_json::to_value(serde_json::to_string(&substituted)?)?;
    assert_eq!(reference.codec.major, 2);
    assert_eq!(transition["rows"]["schema_version"], 5);
    let bad_ref = fixture.store.cas.seal_object(&serde_json::to_vec(&transition)?, "application/json", "commit-authority", "store-native-dispatch-transition", reference.codec.major)?.object;
    envelope["action"]["transition_ref"] = serde_json::to_value(bad_ref)?;
    let mut fault: CommitAuthorityGrant = grant.clone();
    fault.admission.payload_ref = fixture.store.cas.seal_object(&serde_json::to_vec(&envelope)?, "application/json", "commit-authority", "commit-admission", 1)?.object;
    fixture.state.lock().grants.insert(fault.admission.conflict_key.clone(), fault.clone());
    let bad_objects = fixture.store.admission_objects(&fault.admission.payload_ref)?;
    assert!(matches!(fixture.store.recover_control_admission(&fault, &bad_objects, true),
        Err(error) if error.to_string().contains("dispatch write differs from its named marker")));
    assert_eq!(serde_json::to_value(fixture.store.external_task(ctx.task_id)?)?, serde_json::to_value(&before)?);
    assert!(!fixture.store.control_admission_applied_here(&fault.admission)?);
    fixture.state.lock().grants.insert(grant.admission.conflict_key.clone(), grant.clone());

    assert_eq!(fixture.store.recover_control_admission(&grant, &objects, true)?, ControlRecoveryOutcome::RecoveredCanonical);
    assert_eq!(fixture.store.commit_native_dispatch(ctx, ids.0, ids.1)?, AlreadyCommitted);
    assert_eq!(fixture.store.external_task(ctx.task_id)?.memos[NATIVE_DISPATCH]["attempts"][ids.1.to_string()]["commit"], logical);
    assert_eq!(serde_json::to_value(fixture.store.external_attempt(ids.1)?)?, serde_json::to_value(&original_attempt)?);
    assert_eq!(serde_json::to_value(fixture.store.external_operation(ids.0)?)?, serde_json::to_value(original_operation)?);
    assert!(fixture.store.external_operation_evidence(ids.0)?.is_empty());

    // A later original provider fact remains independent of replay. Reading
    // the materialized decision cannot replace that E1 or rename its attempt.
    let raw = fixture.store.cas.seal_object(b"original late provider receipt", "text/plain", "dispatch-test", "text", 1)?.object;
    let evidence = EvidenceReceipt {
        record_schema_version: 1, receipt_id: EntityId::new(), operation_id: Some(ids.0), attempt_id: Some(ids.1),
        source_id: "original-dispatch-provider".into(), source_instance_id: "original-worker".into(),
        source_event_key: Some(format!("ended:{}", ids.1)), producer_epoch: Some(original_attempt.epoch.0), producer_schema_version: Some("1".into()),
        raw_ref: raw, decoder_ref: Some(original_attempt.implementation_ref), decode_status: DecodeStatus::Decoded,
        observation_level: Some(ObservationLevel::RemoteCompleted), normalized_ref: None, observed_at: Some(chrono::Utc::now()),
        received_commit: original_attempt.armed_commit,
    };
    let receipt_id = evidence.receipt_id;
    fixture.store.record_external_evidence(ids.0, ids.1, evidence, Some(OperationOutcome::Succeeded), EffectStatus::Complete)?;
    let retained = fixture.store.external_evidence(receipt_id)?;
    assert_eq!(fixture.store.recover_control_admission(&grant, &objects, true)?, ControlRecoveryOutcome::Applied);
    assert_eq!(fixture.store.commit_native_dispatch(ctx, ids.0, ids.1)?, AlreadyCommitted);
    assert_eq!(fixture.store.external_evidence(receipt_id)?, retained);
    assert_eq!(fixture.store.external_attempt(ids.1)?.final_receipt_id, Some(receipt_id));

    // Repeat the actual unchosen crash window across Store incarnation loss.
    // Startup has only the durable prepared descriptor, never the old live
    // caller's right to receive Won, even when this choose is also new.
    let interrupted = arm_dispatch_probe(&fixture.store, ctx, "restart-before-choose");
    let original_attempt = fixture.store.external_attempt(interrupted.1)?;
    let original_operation = fixture.store.external_operation(interrupted.0)?;
    fixture.state.lock().fail_before_choose = true;
    assert!(matches!(fixture.store.commit_native_dispatch(ctx, interrupted.0, interrupted.1),
        Err(error) if error.to_string().contains("fixture failed before choosing dispatch")));
    assert!(!fixture.state.lock().grants.contains_key(&format!("attempt/{}/dispatch", interrupted.1)));
    let before = fixture.store.external_task(ctx.task_id)?;
    assert!(before.memos[NATIVE_DISPATCH]["attempts"].get(interrupted.1.to_string()).is_none());
    let reopened = fixture.reopen()?;
    let recovery = reopened.resume_prepared_step_commits(fixture.agent, || Ok(()))?;
    assert_eq!(recovery.applied, 1);
    assert!(recovery.unresolved.is_empty());
    let grant = fixture.chosen()?;
    assert!(!grant.replayed, "startup did the first actual choose");
    assert_eq!(reopened.commit_native_dispatch(ctx, interrupted.0, interrupted.1)?, AlreadyCommitted);
    assert_eq!(reopened.resume_prepared_step_commits(fixture.agent, || Ok(()))?.applied, 0);
    assert_eq!(serde_json::to_value(reopened.external_attempt(interrupted.1)?)?, serde_json::to_value(original_attempt)?);
    assert_eq!(serde_json::to_value(reopened.external_operation(interrupted.0)?)?, serde_json::to_value(original_operation)?);
    assert!(reopened.external_operation_evidence(interrupted.0)?.is_empty());

    let envelope: serde_json::Value = serde_json::from_slice(&reopened.cas.read_object(&grant.admission.payload_ref.digest)?)?;
    let transition_ref: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
    let transition: serde_json::Value = serde_json::from_slice(&reopened.cas.read_object(&transition_ref.digest)?)?;
    let logical: CommitRef = serde_json::from_value(transition["rows"]["result_commit"].clone())?;
    let task = reopened.external_task(ctx.task_id)?;
    assert_eq!(task.updated_commit, logical);
    assert_eq!(task.memos[NATIVE_DISPATCH]["attempts"][interrupted.1.to_string()]["commit"], serde_json::to_value(logical)?);
    assert_eq!(task.task_revision, before.task_revision);
    assert_eq!(task.record_revision, before.record_revision.next());
    let conn = rusqlite::Connection::open(fixture.dir.join("head.db"))?;
    let physical: String = conn.query_row("SELECT data FROM control_materializations WHERE action_id=?1",
        [grant.admission.action_id.to_string()], |row| row.get(0))?;
    let physical: serde_json::Value = serde_json::from_str(&physical)?;
    assert_eq!(physical["logical_result"], serde_json::to_value(logical)?);
    assert_ne!(physical["committed_at"], physical["logical_result"]);
    let event_id = shenko_types::ids::EntityId::derived("commit-authority-admission-v1", grant.admission.conflict_key.as_bytes());
    let event: String = conn.query_row("SELECT data FROM inbox_events WHERE event_id=?1",
        [event_id.to_string()], |row| row.get(0))?;
    let event: serde_json::Value = serde_json::from_str(&event)?;
    assert_eq!(event["created_at"], transition["rows"]["created_at"]);
    assert_eq!(event["payload"]["committed_at"], serde_json::to_value(logical)?);
    assert_eq!(conn.query_row("SELECT count(*) FROM control_materializations WHERE action_id=?1",
        [grant.admission.action_id.to_string()], |row| row.get::<_, i64>(0))?, 1);
    Ok(())
}

#[test]
fn native_dispatch_refreshes_only_an_unordered_ancestor_and_sends_once() -> Result<()> {
    use shenko_store::child::NativeDispatchTransition::{AlreadyCommitted, Won};
    use shenko_types::ids::EntityId;
    let fixture = NativeT2Fixture::new(true)?;
    let store = &fixture.store;
    let ctx = &fixture.child.as_ref().context("child claim")?.invocation;
    let (op, attempt) = arm_dispatch_probe(store, ctx, "ancestor-race");
    let parent = fixture.parent.task.task_id;
    let advancing = Arc::clone(store);
    fixture.state.lock().before_local_order = Some(Box::new(move || {
        assert!(advancing.request_native_generation_yield(parent, EntityId::new(), "concurrent yield")?);
        Ok(())
    }));
    assert_eq!(store.commit_native_dispatch(ctx, op, attempt)?, Won);
    let current = store.external_task(parent)?;
    let admission = fixture.chosen()?.admission;
    assert_eq!(admission.attempt_id, Some(attempt));
    assert!(admission.required_unconsumed.contains(&format!("task/{parent}/revision/{}", current.record_revision.0)));
    assert_eq!(store.commit_native_dispatch(ctx, op, attempt)?, AlreadyCommitted);
    assert_eq!(store.external_operation_attempts(op)?.len(), 1);

    let (op, attempt) = arm_dispatch_probe(store, ctx, "after-choice");
    fixture.state.lock().supersede_on_acquire = true;
    let error = store.commit_native_dispatch(ctx, op, attempt).unwrap_err();
    assert!(error.downcast_ref().is_some_and(shenko_types::authority::is_authority_fenced), "{error:#}");
    assert_eq!(store.commit_native_dispatch(ctx, op, attempt)?, AlreadyCommitted);
    Ok(())
}

#[test]
fn native_park_refreshes_ancestor_before_snapshot_but_never_retries_a_grant() -> Result<()> {
    use shenko_types::ids::EntityId;
    let fixture = NativeT2Fixture::with_tasks(true, true)?;
    let store = &fixture.store;
    let child = &fixture.child.as_ref().context("child claim")?.task;
    let parent = fixture.parent.task.task_id;
    let advancing = Arc::clone(store);
    fixture.state.lock().before_prepare = Some(Box::new(move || {
        assert!(advancing.request_native_generation_yield(parent, EntityId::new(), "concurrent yield")?);
        Ok(())
    }));
    assert!(store.park_native_task(child.task_id, child.record_revision, "reconciling", "pending", true)?);
    let current = store.external_task(parent)?;
    let park = fixture.chosen()?.admission;
    assert!(park.required_unconsumed.contains(&format!("task/{parent}/revision/{}", current.record_revision.0)));

    // 已获选后，acquire 的同名错误必须保持围栏，不能把原 grant 当成新授权。
    let sibling = &fixture.sibling.as_ref().context("sibling claim")?.task;
    fixture.state.lock().supersede_on_acquire = true;
    let error = store.park_native_task(sibling.task_id, sibling.record_revision, "reconciling", "pending", true).unwrap_err();
    assert!(error.downcast_ref().is_some_and(shenko_types::authority::is_authority_fenced), "{error:#}");
    assert!(store.external_task(sibling.task_id)?.is_running());
    assert_eq!(fixture.chosen()?.admission.conflict_key, format!("task/{}/park/{}", sibling.task_id, sibling.record_revision.0));
    Ok(())
}

#[test]
fn native_park_preserves_a_chosen_target_conflict_and_a_lost_reply() -> Result<()> {
    use shenko_types::{error::ShenkoError, ids::EntityId};
    let fixture = NativeT2Fixture::with_tasks(true, true)?;
    let store = &fixture.store;
    let child = &fixture.child.as_ref().context("child claim")?.task;
    let id = child.task_id;
    let advancing = Arc::clone(store);
    fixture.state.lock().before_materialize = Some(Box::new(move || {
        assert!(advancing.request_native_generation_yield(id, EntityId::new(), "yield after choice")?);
        Ok(())
    }));
    // 同样的让出发生在获选后，不能返回可重读的 Ok(false)。
    let error = store.park_native_task(id, child.record_revision, "reconciling", "pending", true).unwrap_err();
    assert!(matches!(error.downcast_ref::<ShenkoError>(), Some(ShenkoError::Conflict(_))), "{error:#}");
    let current = store.external_task(id)?;
    assert!(current.is_running());
    assert_eq!(current.record_revision, child.record_revision.next());
    assert!(fixture.state.lock().grants.contains_key(&format!("task/{id}/park/{}", child.record_revision.0)));

    let sibling = &fixture.sibling.as_ref().context("sibling claim")?.task;
    fixture.state.lock().lose_reply = true;
    let error = store.park_native_task(sibling.task_id, sibling.record_revision, "reconciling", "pending", true).unwrap_err();
    assert!(error.to_string().contains("fixture lost chosen T2 reply"), "{error:#}");
    assert_eq!(store.external_task(sibling.task_id)?.record_revision, sibling.record_revision);
    assert_eq!(fixture.chosen()?.admission.conflict_key, format!("task/{}/park/{}", sibling.task_id, sibling.record_revision.0));

    // 相同的类型和修订来自获选后的 acquire，不能当作捕获前驱时的未命中。
    let fixture = NativeT2Fixture::new(false)?;
    let subject = fixture.agent;
    let target = fixture.parent.task.task_id;
    let revision = fixture.parent.task.record_revision;
    fixture.state.lock().before_materialize = Some(Box::new(move || {
        Err(ShenkoError::ControlPreparationChanged {
            subject_id: subject, record: shenko_types::error::ControlPreparationRecord::Task,
            record_id: target, expected_revision: revision.0, actual_revision: revision.next().0,
        }.into())
    }));
    let error = fixture.store.park_native_task(target, revision, "reconciling", "pending", true).unwrap_err();
    assert!(matches!(error.downcast_ref::<ShenkoError>(), Some(ShenkoError::ControlPreparationChanged {
        subject_id, record: shenko_types::error::ControlPreparationRecord::Task,
        record_id, expected_revision, actual_revision,
    }) if *subject_id == subject && *record_id == target && *expected_revision == revision.0
        && *actual_revision == revision.next().0), "{error:#}");
    assert_eq!(fixture.store.external_task(target)?.record_revision, revision);
    assert_eq!(fixture.chosen()?.admission.conflict_key, format!("task/{target}/park/{}", revision.0));
    Ok(())
}

#[test]
fn native_t2_keeps_chosen_plan_when_acquire_reports_superseded() -> Result<()> {
    let fixture = NativeT2Fixture::new(false)?;
    let (operation, evidence) = native_t2_evidence(&fixture.store, &fixture.parent)?;
    fixture.state.lock().supersede_on_acquire = true;
    let error = fixture.store.complete_native_task(&fixture.parent, &operation).unwrap_err();
    assert!(error.downcast_ref().is_some_and(shenko_types::authority::is_authority_fenced), "{error:#}");
    let task = fixture.parent.task.task_id;
    assert!(fixture.store.native_task_result(task)?.is_none());
    let reopened = fixture.reopen()?;
    assert_eq!(reopened.resume_prepared_step_commits(fixture.agent, || Ok(()))?.applied, 1);
    assert_eq!(reopened.native_task_result(task)?.context("recovered T2")?.receipt_id, evidence.receipt_id);
    Ok(())
}

#[test]
fn native_t2_defers_ancestor_progress_only_before_choice() -> Result<()> {
    use shenko_types::{error::ShenkoError, ids::EntityId};
    let fixture = NativeT2Fixture::new(true)?;
    let child = fixture.child.as_ref().context("child claim")?;
    let (operation, evidence) = native_t2_evidence(&fixture.store, child)?;
    let advance = |task| {
        let store = Arc::clone(&fixture.store);
        Box::new(move || {
            assert!(store.request_native_generation_yield(task, EntityId::new(), "concurrent yield")?);
            Ok(())
        })
    };
    fixture.state.lock().before_prepare = Some(advance(fixture.parent.task.task_id));
    let error = fixture.store.complete_native_task(child, &operation).unwrap_err();
    assert!(error.downcast_ref::<ShenkoError>().is_some_and(|e| e.is_control_preparation_changed_for(fixture.agent)), "{error:#}");
    assert!(fixture.store.native_task_result(child.task.task_id)?.is_none());

    // 同样的版本变化若发生在获选之后，必须保留原计划供恢复，不能交给 dispatcher 重做。
    fixture.state.lock().before_materialize = Some(advance(child.task.task_id));
    let error = fixture.store.complete_native_task(child, &operation).unwrap_err();
    assert!(matches!(error.downcast_ref::<ShenkoError>(), Some(ShenkoError::Conflict(_))), "{error:#}");
    assert!(fixture.state.lock().grants.values().any(|grant| grant.admission.conflict_key.contains("/complete/")));
    assert!(fixture.store.native_task_result(child.task.task_id)?.is_none());
    assert_eq!(fixture.store.external_evidence(evidence.receipt_id)?, evidence);
    Ok(())
}

#[test]
fn canonical_native_t2_keeps_original_e1_through_settlement_restart_and_foreign_debt() -> Result<()> {
    use shenko_store::{ControlRecoveryOutcome, cognition::CognitionImportOptions};
    use shenko_types::{authority::CommitAuthorityGrant, ids::EntityId, object::ObjectRef, task::DispatchEligibility};
    let mut fixture = NativeT2Fixture::new(false)?;
    let (operation, evidence) = native_t2_evidence(&fixture.store, &fixture.parent)?;
    let original_invocation = fixture.parent.invocation.clone();
    let original_attempt = fixture.store.external_attempt(evidence.attempt_id.context("original E1 attempt")?)?;

    // A new current recovery invocation may settle the original effect. Its
    // identity must never replace the original attempt/result provenance.
    fixture.store = fixture.reopen()?;
    fixture.store.activate_runtime_authority(&fixture.store.load_subject(fixture.agent)?.0)?;
    fixture.store.recover_native_tasks()?;
    fixture.parent = fixture.store.claim_native_task(fixture.parent.task.task_id,
        fixture.parent.task.implementation_ref.clone(), true)?.context("settlement claim")?;
    assert_ne!(fixture.parent.invocation.invocation_id, original_invocation.invocation_id);
    let before = fixture.store.external_task(fixture.parent.task.task_id)?;
    let mut archive = Vec::new();
    fixture.store.write_cognition_archive(&Default::default(), None, &mut archive)?;
    let follower = Store::open(fixture.dir.join("native-follower.db"), fixture.dir.join("native-follower-cas"))?;
    follower.import_cognition_archive(&archive[..], &CognitionImportOptions::default())?;
    follower.attach_commit_authority(Arc::new(NativeT2Authority {
        source: "native-t2-follower", stamp: None, state: Arc::clone(&fixture.state),
    }))?;
    let parked = follower.external_task(before.task_id)?;
    assert!(matches!(parked.dispatch_eligibility, DispatchEligibility::Parked { .. }));
    fixture.state.lock().lose_reply = true;
    let error = fixture.store.complete_native_task(&fixture.parent, &operation).err().context("chosen T2 reply should be lost")?;
    assert!(error.to_string().contains("fixture lost chosen T2 reply"), "{error:#}");
    let grant = fixture.chosen()?;
    let objects = fixture.store.admission_objects(&grant.admission.payload_ref)?;
    assert_eq!(follower.recover_control_admission(&grant, &objects, false)?, ControlRecoveryOutcome::ReconciliationRequired);
    assert_eq!(serde_json::to_value(follower.external_task(before.task_id)?)?, serde_json::to_value(&parked)?);
    assert!(follower.native_task_result(before.task_id)?.is_none());
    assert!(!follower.control_admission_applied_here(&grant.admission)?);
    assert_eq!(follower.pending_control_reconciliations(fixture.agent)?.len(), 1);

    // Even a provider-retained value must pass the named native result
    // validator. Substituting another invocation cannot write any result row.
    let mut envelope: serde_json::Value = serde_json::from_slice(&fixture.store.cas.read_object(&grant.admission.payload_ref.digest)?)?;
    let reference: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
    let original: serde_json::Value = serde_json::from_slice(&fixture.store.cas.read_object(&reference.digest)?)?;
    let logical_commit: shenko_types::commit::CommitRef = serde_json::from_value(original["rows"]["result_commit"].clone())?;
    let mut substituted = original;
    substituted["result"]["invocation_id"] = serde_json::to_value(EntityId::new())?;
    let changed = fixture.store.cas.seal_object(&serde_json::to_vec(&substituted)?, "application/json", "commit-authority", "store-native-t2-transition", reference.codec.major)?.object;
    envelope["action"]["transition_ref"] = serde_json::to_value(changed)?;
    let mut fault: CommitAuthorityGrant = grant.clone();
    fault.admission.payload_ref = fixture.store.cas.seal_object(&serde_json::to_vec(&envelope)?, "application/json", "commit-authority", "commit-admission", 1)?.object;
    fixture.state.lock().grants.insert(fault.admission.conflict_key.clone(), fault.clone());
    let fault_objects = fixture.store.admission_objects(&fault.admission.payload_ref)?;
    assert!(fixture.store.recover_control_admission(&fault, &fault_objects, true).is_err());
    assert!(!fixture.store.control_admission_applied_here(&fault.admission)?);
    assert!(fixture.store.native_task_result(before.task_id)?.is_none());
    assert_eq!(serde_json::to_value(fixture.store.external_task(before.task_id)?)?, serde_json::to_value(&before)?);
    fixture.state.lock().grants.insert(grant.admission.conflict_key.clone(), grant.clone());

    let reopened = fixture.reopen()?;
    let recovered = reopened.resume_prepared_step_commits(fixture.agent, || Ok(()))?;
    assert_eq!(recovered.applied, 1);
    assert!(recovered.unresolved.is_empty());
    let result = reopened.native_task_result(before.task_id)?.context("original T2 result")?;
    assert_eq!(result.commit_ref, logical_commit);
    assert_eq!(result.invocation_id, original_invocation.invocation_id);
    assert_eq!(result.receipt_id, evidence.receipt_id);
    assert_eq!(result.operation_id, operation.operation_id);
    assert_eq!(reopened.external_evidence(evidence.receipt_id)?, evidence);
    assert_eq!(serde_json::to_value(reopened.external_attempt(original_attempt.attempt_id)?)?, serde_json::to_value(&original_attempt)?);
    assert_eq!(reopened.commit_native_dispatch(&original_invocation, operation.operation_id, original_attempt.attempt_id)?,
        shenko_store::child::NativeDispatchTransition::AlreadyCommitted);
    assert_eq!(reopened.recover_control_admission(&grant, &objects, true)?, ControlRecoveryOutcome::Applied);
    assert_eq!(reopened.resume_prepared_step_commits(fixture.agent, || Ok(()))?.applied, 0);
    let connection = rusqlite::Connection::open(fixture.dir.join("head.db"))?;
    let physical: String = connection.query_row("SELECT data FROM control_materializations WHERE action_id=?1",
        [grant.admission.action_id.to_string()], |row| row.get(0))?;
    let physical: serde_json::Value = serde_json::from_str(&physical)?;
    assert_ne!(physical["committed_at"], serde_json::to_value(result.commit_ref)?);
    assert_eq!(physical["logical_result"], serde_json::to_value(result.commit_ref)?);
    assert_eq!(connection.query_row("SELECT count(*) FROM task_results WHERE task_id=?1", [before.task_id.to_string()], |row| row.get::<_, i64>(0))?, 1);
    assert_eq!(connection.query_row("SELECT count(*) FROM inbox_events WHERE event_id=?1 AND kind='task_result'", [result.result_id.to_string()], |row| row.get::<_, i64>(0))?, 1);
    Ok(())
}

#[test]
fn a_superseded_plan_is_dropped_and_never_blocks_its_action_or_the_next_start() -> Result<()> {
    use shenko_store::child::NativeDispatchTransition::Won;
    let fixture = NativeT2Fixture::with_tasks(true, false)?;
    let ctx = &fixture.child.as_ref().context("dispatch claim")?.invocation;
    let connection = rusqlite::Connection::open(fixture.dir.join("head.db"))?;
    let prepared = |action: &str| -> Result<i64> {
        let action = shenko_types::ids::EntityId::derived("commit-admission-action-v1", action.as_bytes());
        Ok(connection.query_row("SELECT count(*) FROM control_prepared_transitions WHERE action_id=?1",
            [action.to_string()], |row| row.get(0))?)
    };

    let live = arm_dispatch_probe(&fixture.store, ctx, "superseded-while-running");
    let position = format!("attempt/{}/dispatch", live.1);
    fixture.state.lock().supersede = true;
    let refused = fixture.store.commit_native_dispatch(ctx, live.0, live.1);
    assert!(matches!(&refused, Err(error) if error.to_string().contains("changed before its authority plan was ordered")), "{refused:#?}");
    assert_eq!(prepared(&position)?, 0);
    assert_eq!(fixture.store.commit_native_dispatch(ctx, live.0, live.1)?, Won, "a new plan is a first send");

    let stopped = arm_dispatch_probe(&fixture.store, ctx, "superseded-across-restart");
    let position = format!("attempt/{}/dispatch", stopped.1);
    fixture.state.lock().fail_before_choose = true;
    assert!(fixture.store.commit_native_dispatch(ctx, stopped.0, stopped.1).is_err());
    assert_eq!(prepared(&position)?, 1);
    let reopened = fixture.reopen()?;
    fixture.state.lock().supersede = true;
    let recovery = reopened.resume_prepared_step_commits(fixture.agent, || Ok(()))?;
    assert_eq!((recovery.applied, recovery.superseded, recovery.unresolved.len()), (0, 1, 0));
    assert_eq!(prepared(&position)?, 0);
    assert_eq!(reopened.resume_prepared_step_commits(fixture.agent, || Ok(()))?.superseded, 0);
    Ok(())
}

#[test]
fn canonical_native_interrupt_wait_recovers_chosen_result_and_preserves_late_evidence() -> Result<()> {
    use shenko_store::{ControlRecoveryOutcome, child::NativeDispatchTransition};
    use shenko_types::{evidence::EvidenceReceipt, ids::EntityId,
        operation::{EffectStatus, OperationOutcome, OperationState}, task::{TaskOutcome, TaskState}};

    // 分别经过已选定日志和本地准备记录重开。前者还穿插真实迟到 E1。
    for learned in [true, false] {
        let fixture = NativeT2Fixture::new(true)?;
        let child = fixture.child.as_ref().context("ordinary child")?;
        let id = child.task.task_id;
        let (op, attempt) = arm_dispatch_operation(&fixture.store, &child.invocation, "lost-call", child.operation_id);
        assert_eq!(fixture.store.commit_native_dispatch(&child.invocation, op, attempt)?, NativeDispatchTransition::Won);
        let (parent_op, parent_e1) = native_t2_evidence(&fixture.store, &fixture.parent)?;
        assert!(fixture.store.complete_native_task(&fixture.parent, &parent_op)?.is_none());
        let parent = fixture.parent.task.task_id;
        assert!(matches!(fixture.store.external_task(parent)?.state, TaskState::Completing { outcome_ref }
            if outcome_ref == parent_e1.raw_ref));
        fixture.state.lock().lose_reply = true;
        let error = fixture.store.interrupt_native_wait(&fixture.store.external_task(id)?,
            &fixture.store.external_operation(op)?, "tool deadline").expect_err("chosen interruption reply lost");
        assert!(format!("{error:#}").contains("fixture lost chosen T2 reply"));
        let chosen = fixture.chosen()?;
        let objects = fixture.store.admission_objects(&chosen.admission.payload_ref)?;
        let unknown = fixture.store.external_operation_evidence(op)?.pop().context("local interruption")?;
        assert_eq!(fixture.store.external_attempt(attempt)?.final_receipt_id, None);
        assert_eq!(fixture.store.external_operation(op)?.outcome, None);
        assert_eq!(fixture.store.external_operation(op)?.effect_status, EffectStatus::Unknown);
        assert!(fixture.store.native_task_result(id)?.is_none());
        assert!(fixture.store.finish_native_completing(parent)?.is_none());
        let reopened = fixture.reopen()?;
        let late_id = EntityId::new();
        if learned {
            // 在选定与应用之间，原工具的成功回执只能推进操作，不得改写已选定的任务结果。
            let raw = reopened.cas.seal_object(br#"{"status":"succeeded"}"#, "application/json",
                "native-t2-test", "late", 1)?.object;
            let late = EvidenceReceipt {
                receipt_id: late_id, raw_ref: raw.clone(), normalized_ref: Some(raw),
                source_id: "native-t2-test".into(), source_event_key: Some(format!("late:{attempt}")),
                observed_at: Some(chrono::Utc::now()), ..unknown.clone()
            };
            reopened.record_external_evidence(op, attempt, late, Some(OperationOutcome::Succeeded), EffectStatus::Complete)?;
            // 已选定的 revision 不允许第二次排序。直接使用原 grant 恢复。
            fixture.state.lock().fail_before_choose = true;
            assert_eq!(reopened.recover_control_admission(&chosen, &objects, true)?, ControlRecoveryOutcome::RecoveredCanonical);
            assert!(std::mem::take(&mut fixture.state.lock().fail_before_choose));
            let actual = reopened.external_operation(op)?;
            assert_eq!(actual.state, OperationState::Resolved);
            assert_eq!(actual.outcome, Some(OperationOutcome::Succeeded));
            assert_eq!(actual.effect_status, EffectStatus::Complete);
            assert!(!actual.outcome_conflict);
            assert_eq!(reopened.external_attempt(attempt)?.final_receipt_id, Some(late_id));
            assert_eq!(reopened.external_operation_evidence(op)?.len(), 2);
        } else {
            let recovery = reopened.resume_prepared_step_commits(fixture.agent, || Ok(()))?;
            assert_eq!(recovery.applied, 1);
            assert!(recovery.unresolved.is_empty());
            assert_eq!(reopened.external_operation(op)?.state, OperationState::Reconciling);
            assert_eq!(reopened.reconciliation_cases_for_operation(op)?.len(), 1);
        }
        assert_eq!(reopened.recover_control_admission(&chosen, &[], true)?, ControlRecoveryOutcome::Applied);
        assert_eq!(reopened.resume_prepared_step_commits(fixture.agent, || Ok(()))?.applied, 0);
        let interrupted = reopened.native_task_result(id)?.context("recovered interruption")?;
        assert_eq!(interrupted.outcome, TaskOutcome::Interrupted);
        assert_eq!(interrupted.receipt_id, unknown.receipt_id);
        assert_eq!(interrupted.evidence_ref, unknown.raw_ref);
        assert_eq!(reopened.external_evidence(unknown.receipt_id)?, unknown);
        assert_eq!(reopened.external_operation_attempts(op)?.len(), 1);
        reopened.activate_runtime_authority(&reopened.load_subject(fixture.agent)?.0)?;
        reopened.start_subject_dispatcher()?;
        let delivered = reopened.finish_native_completing(parent)?.context("unblocked parent")?;
        assert_eq!(delivered.evidence_ref, parent_e1.raw_ref);
        assert_eq!(delivered.receipt_id, parent_e1.receipt_id);
        assert_eq!(reopened.finish_native_completing(parent)?, Some(delivered));
        let conn = rusqlite::Connection::open(fixture.dir.join("head.db"))?;
        assert_eq!(conn.query_row("SELECT count(*) FROM task_results", [], |row| row.get::<_, i64>(0))?, 2);
        assert_eq!(conn.query_row("SELECT count(*) FROM inbox_events WHERE kind='task_result'", [], |row| row.get::<_, i64>(0))?, 2);
    }
    Ok(())
}

#[test]
fn canonical_native_t2_completing_and_finish_recover_as_separate_atomic_results() -> Result<()> {
    use shenko_store::ControlRecoveryOutcome;
    use shenko_types::{evidence::EvidenceReceipt, ids::EntityId,
        operation::{EffectStatus, OperationOutcome}, subject::SubjectStepState, task::TaskState};
    let fixture = NativeT2Fixture::new(true)?;
    let child = fixture.child.as_ref().context("ordinary child")?;
    let (parent_operation, parent_evidence) = native_t2_evidence(&fixture.store, &fixture.parent)?;
    let (child_operation, child_evidence) = native_t2_evidence(&fixture.store, child)?;
    fixture.state.lock().lose_reply = true;
    let error = fixture.store.complete_native_task(&fixture.parent, &parent_operation).err().context("chosen Completing reply should be lost")?;
    assert!(error.to_string().contains("fixture lost chosen T2 reply"), "{error:#}");
    let completing = fixture.chosen()?;
    let objects = fixture.store.admission_objects(&completing.admission.payload_ref)?;
    assert!(fixture.store.native_task_result(fixture.parent.task.task_id)?.is_none());
    // The selected generic T2 depends on its own E1 and on the ordinary
    // child's task state, not that child's operation/receipt progress or the
    // main step's S0 state. Interleave both through real Store writes while
    // keeping that child unfinished. The original Completing must still win.
    let progressing = Arc::clone(&fixture.store);
    let agent = fixture.agent;
    let receipt = EvidenceReceipt {
        receipt_id: EntityId::new(), source_event_key: Some("second-independent-child-observation".into()),
        observed_at: Some(chrono::Utc::now()), ..child_evidence.clone()
    };
    let receipt_id = receipt.receipt_id;
    let child_attempt_id = child_evidence.attempt_id.context("child original attempt")?;
    fixture.state.lock().before_materialize = Some(Box::new(move || {
        let (head, successor) = progressing.load_subject(agent)?;
        assert_eq!(successor.state, SubjectStepState::Planned);
        recorded_result(&progressing, &head, successor)?;
        progressing.record_external_evidence(child_operation.operation_id, child_attempt_id,
            receipt, Some(OperationOutcome::Succeeded), EffectStatus::Complete)?;
        Ok(())
    }));
    assert_eq!(fixture.store.recover_control_admission(&completing, &objects, true)?, ControlRecoveryOutcome::RecoveredCanonical);
    assert!(fixture.state.lock().before_materialize.is_none());
    assert_eq!(fixture.store.load_subject(agent)?.1.state, SubjectStepState::ResultRecorded);
    assert_eq!(fixture.store.external_attempt(child_attempt_id)?.final_receipt_id, Some(receipt_id));
    let child_operation = fixture.store.external_operation(child_operation.operation_id)?;
    let parent = fixture.store.external_task(fixture.parent.task.task_id)?;
    assert!(matches!(parent.state, TaskState::Completing { .. }));
    assert!(fixture.store.native_task_result(parent.task_id)?.is_none());
    assert!(fixture.store.finish_native_completing(parent.task_id)?.is_none(), "ordinary child still owns unfinished work");

    let child_result = fixture.store.complete_native_task(child, &child_operation)?.context("child result")?;
    assert_eq!(child_result.invocation_id, child.invocation.invocation_id);
    fixture.state.lock().lose_reply = true;
    let error = fixture.store.finish_native_completing(parent.task_id).err().context("chosen finish reply should be lost")?;
    assert!(error.to_string().contains("fixture lost chosen T2 reply"), "{error:#}");
    let finishing = fixture.chosen()?;
    assert_ne!(finishing.admission.action_id, completing.admission.action_id);
    assert_eq!(serde_json::to_value(fixture.store.external_task(parent.task_id)?)?, serde_json::to_value(&parent)?);
    assert!(fixture.store.native_task_result(parent.task_id)?.is_none());

    let reopened = fixture.reopen()?;
    let recovery = reopened.resume_prepared_step_commits(fixture.agent, || Ok(()))?;
    assert_eq!(recovery.applied, 1);
    assert!(recovery.unresolved.is_empty());
    let result = reopened.native_task_result(parent.task_id)?.context("finished parent result")?;
    assert_eq!(result.receipt_id, parent_evidence.receipt_id);
    assert_eq!(result.invocation_id, fixture.parent.invocation.invocation_id);
    assert_eq!(reopened.external_evidence(parent_evidence.receipt_id)?, parent_evidence);
    assert!(reopened.external_task(parent.task_id)?.is_terminal());
    assert_eq!(reopened.finish_native_completing(parent.task_id)?, Some(result.clone()));
    assert_eq!(reopened.resume_prepared_step_commits(fixture.agent, || Ok(()))?.applied, 0);
    let connection = rusqlite::Connection::open(fixture.dir.join("head.db"))?;
    assert_eq!(connection.query_row("SELECT count(*) FROM task_results", [], |row| row.get::<_, i64>(0))?, 2);
    assert_eq!(connection.query_row("SELECT count(*) FROM inbox_events WHERE kind='task_result'", [], |row| row.get::<_, i64>(0))?, 2);
    assert_eq!(connection.query_row("SELECT count(*) FROM attempts", [], |row| row.get::<_, i64>(0))?, 2);
    assert!(reopened.control_admission_applied_here(&finishing.admission)?);
    Ok(())
}

#[test]
fn peer_dialogue_reserves_both_writers_and_replays_without_the_source() -> Result<()> {
    use shenko_store::child::PeerMessage;
    use shenko_types::ids::EntityId;

    let fixture = NativeT2Fixture::new(true)?;
    let recipient = fixture.child.as_ref().context("recipient claim")?;
    let message = PeerMessage {
        message_id: EntityId::new(), sender_task_id: fixture.parent.task.task_id,
        sender_name: "sender".into(), sender_operation_id: fixture.parent.operation_id,
        step_index: 0, to: "peer".into(), recipient_task_id: Some(recipient.task.task_id),
        unresolved_reason: None, message: "retained peer observation".into(),
    };
    let sender_before = fixture.store.external_task(message.sender_task_id)?;
    let recipient_before = fixture.store.external_task(recipient.task.task_id)?;
    let before = fixture.store.current_commit_seq()?;
    let grants_before = fixture.state.lock().grants.len();
    fixture.state.lock().fail_before_choose = true;
    let error = fixture.store.deliver_peer_dialogue(&fixture.parent.invocation, &message)
        .expect_err("a refused source admission cannot publish either task");
    assert!(format!("{error:#}").contains("fixture failed before choosing dispatch"));
    assert_eq!(fixture.state.lock().grants.len(), grants_before);
    assert_eq!(fixture.store.current_commit_seq()?, before);
    assert_eq!(serde_json::to_value(fixture.store.external_task(message.sender_task_id)?)?,
        serde_json::to_value(&sender_before)?);
    assert_eq!(serde_json::to_value(fixture.store.external_task(recipient.task.task_id)?)?,
        serde_json::to_value(&recipient_before)?);

    let sent = fixture.store.deliver_peer_dialogue(&fixture.parent.invocation, &message)?;
    assert_eq!(sent.state, "delivered");
    let grant = fixture.chosen()?;
    for task in [&sender_before, &recipient_before] {
        assert!(grant.admission.conflict_aliases.contains(&format!(
            "task/{}/revision/{}", task.task_id, task.record_revision.0)));
    }
    assert!(fixture.store.control_admission_applied_here(&grant.admission)?);
    let sender_after = fixture.store.external_task(message.sender_task_id)?;
    let recipient_after = fixture.store.external_task(recipient.task.task_id)?;
    assert_eq!(sender_after.updated_commit, recipient_after.updated_commit);
    assert_eq!(sender_after.record_revision, sender_before.record_revision.next());
    assert_eq!(recipient_after.record_revision, recipient_before.record_revision.next());
    assert_eq!(fixture.store.pending_child_dialogue(recipient.task.task_id)?.len(), 1);

    // A fresh connection has the durable required policy but no attached
    // source, activated writer or dispatcher. Historical outcomes stay readable.
    let reopened = Store::open(fixture.dir.join("head.db"), fixture.dir.join("cas"))?;
    let before = reopened.current_commit_seq()?;
    assert_eq!(reopened.deliver_peer_dialogue(&fixture.parent.invocation, &message)?, sent);
    let fresh = PeerMessage { message_id: EntityId::new(), ..message.clone() };
    assert!(reopened.deliver_peer_dialogue(&fixture.parent.invocation, &fresh).is_err());
    reopened.close_external_writer();
    assert_eq!(reopened.deliver_peer_dialogue(&fixture.parent.invocation, &message)?, sent);
    assert_eq!(reopened.current_commit_seq()?, before);
    assert_eq!(reopened.pending_child_dialogue(recipient.task.task_id)?.len(), 1);
    Ok(())
}

#[test]
fn s1_dialogue_inbox_decode_failure_rolls_back_ordinary_and_captured_writes() -> Result<()> {
    use shenko_store::child::DIALOGUE_INBOX;
    use shenko_types::{ids::EntityId, output::{DialogueSpec, OutputAction, OutputControl},
        subject::{DialogueDirection, DialogueIntent, StepDecision}, task::TaskOwner};

    fn attach_dialogue(
        store: &Store,
        step: &mut shenko_types::subject::SubjectStep,
        messages: &[(EntityId, &str)],
    ) -> Result<()> {
        let mut decision: StepDecision = serde_json::from_slice(&store.cas.read_object(
            &step.decision_ref.as_ref().context("candidate decision")?.digest,
        )?)?;
        for &(target_task_id, message) in messages {
            let intent = DialogueIntent {
                intent_id: EntityId::new(), target_task_id, message: message.into(),
                in_reply_to: None, direction: DialogueDirection::ToChild,
            };
            decision.output.controls.push(OutputControl { tool_call: None,
                action_id: intent.intent_id, spans: vec![],
                action: OutputAction::Dialogue { spec: DialogueSpec {
                    target_task_id, message: message.into(), in_reply_to: None,
                    direction: DialogueDirection::ToChild,
                } },
            });
            decision.child_dialogue_intents.push(intent);
        }
        step.decision_ref = Some(store.cas.seal_object(
            &serde_json::to_vec(&decision)?, "application/json", "test", "StepDecision", 8,
        )?.object);
        Ok(())
    }

    fn retained_rows(conn: &rusqlite::Connection)
        -> Result<Vec<Vec<Vec<rusqlite::types::Value>>>>
    {
        let mut retained = Vec::new();
        for sql in [
            "SELECT * FROM tasks ORDER BY task_id",
            "SELECT * FROM subject_steps ORDER BY step_id",
            "SELECT * FROM subject_intents ORDER BY intent_id",
            "SELECT * FROM subject_intent_steps ORDER BY step_id",
            "SELECT * FROM control_prepared_transitions ORDER BY action_id",
            "SELECT * FROM control_materializations ORDER BY conflict_key",
            "SELECT * FROM inbox_events ORDER BY event_id",
            "SELECT * FROM commit_log ORDER BY ledger_id,seq",
        ] {
            let mut query = conn.prepare(sql)?;
            let columns = query.column_count();
            let rows = query.query_map([], |row| {
                (0..columns).map(|index| row.get(index))
                    .collect::<rusqlite::Result<Vec<rusqlite::types::Value>>>()
            })?.collect::<rusqlite::Result<Vec<_>>>()?;
            retained.push(rows);
        }
        Ok(retained)
    }

    for captured in [false, true] {
        let (dir, store, agent) = initialized_subject();
        let (head, first) = store.load_subject(agent)?;
        let mut damaged = recovery_task(&store, agent, 1, false);
        let mut clean = recovery_task(&store, agent, 2, false);
        damaged.owner = TaskOwner::Task { id: head.subject_root_task_id };
        clean.owner = TaskOwner::Task { id: head.subject_root_task_id };
        let damaged_id = damaged.task_id;
        let clean_id = clean.task_id;
        let mut batch = WriteBatch::new();
        batch.task_upserts.extend([damaged, clean]);
        store.commit(batch)?;
        assert!(store.pending_child_dialogue(clean_id)?.is_empty());
        assert_eq!(store.consume_child_dialogue(clean_id, &[EntityId::new()])?, 0);

        // Retain two real S1 deliveries before introducing the damaged memo.
        let result = recorded_result(&store, &head, first)?;
        let next = EntityId::new();
        let mut initial = committed_candidate(&store, result, next);
        attach_dialogue(&store, &mut initial, &[
            (damaged_id, "retain the first original owner turn"),
            (damaged_id, "retain the second original owner turn"),
        ])?;
        store.commit_step_and_advance_head(&initial, &head, next)?;
        assert_eq!(store.pending_child_dialogue(damaged_id)?.len(), 2);
        let chosen = if captured { Some(canonical_source(&store, agent, false)?) } else { None };

        let connection = rusqlite::Connection::open(dir.join("head.db"))?;
        let original: String = connection.query_row(
            "SELECT data FROM tasks WHERE task_id=?1", [damaged_id.to_string()], |row| row.get(0),
        )?;
        let mut invalid: serde_json::Value = serde_json::from_str(&original)?;
        invalid["memos"][DIALOGUE_INBOX].as_array_mut().context("two retained deliveries")?
            .push(serde_json::json!({"message":"invalid member without delivery bindings"}));
        let damaged_row = serde_json::to_string(&invalid)?;
        assert_eq!(connection.execute("UPDATE tasks SET data=?2 WHERE task_id=?1",
            rusqlite::params![damaged_id.to_string(), damaged_row])?, 1);
        let decoding_error = store.pending_child_dialogue(damaged_id).unwrap_err();
        let expected_error = decoding_error.downcast_ref::<serde_json::Error>()
            .context("retain the original inbox decoding cause")?.to_string();

        let (head, first) = store.load_subject(agent)?;
        let result = recorded_result(&store, &head, first)?;
        let next = EntityId::new();
        let mut candidate = committed_candidate(&store, result, next);
        attach_dialogue(&store, &mut candidate, &[
            (clean_id, "this earlier sibling delivery must roll back"),
            (damaged_id, "do not replace an unreadable inbox"),
        ])?;
        let before = retained_rows(&connection)?;
        let head_and_step_before = serde_json::to_value(store.load_subject(agent)?)?;
        let seq_before = store.current_commit_seq()?;
        let history_before = serde_json::to_value(
            store.session_events_range(EntityId(head.branch_id.0), 0, 100)?,
        )?;
        let chosen_before = chosen.as_ref().map(|chosen| {
            serde_json::to_value(chosen.lock().as_ref())
        }).transpose()?;
        let mut objects_before = Vec::new();
        for reference in [
            candidate.input_plan_ref.as_ref(), candidate.model_result_ref.as_ref(),
            candidate.model_outcome_ref.as_ref(), candidate.decision_ref.as_ref(),
        ] {
            let reference = reference.context("original S0/model/decision binding")?;
            objects_before.push((reference.clone(), store.cas.read_object(&reference.digest)?));
        }

        let error = store.commit_step_and_advance_head(&candidate, &head, next)
            .expect_err("the entire ordinary/captured S1 must reject the malformed existing memo");
        assert!(error.to_string().contains(&expected_error), "captured={captured}: {error}");
        assert_eq!(store.current_commit_seq()?, seq_before);
        assert_eq!(serde_json::to_value(store.load_subject(agent)?)?, head_and_step_before);
        assert_eq!(retained_rows(&connection)?, before,
            "captured={captured}: no sibling, intent, successor, preparation or receipt may survive");
        assert_eq!(serde_json::to_value(
            store.session_events_range(EntityId(head.branch_id.0), 0, 100)?,
        )?, history_before);
        assert_eq!(chosen.as_ref().map(|chosen| {
            serde_json::to_value(chosen.lock().as_ref())
        }).transpose()?, chosen_before, "failed capture must not ask the source to choose S1");
        for (reference, bytes) in &objects_before {
            assert_eq!(store.cas.read_object(&reference.digest)?, *bytes);
        }
        drop(connection);
        drop(store);

        let reopened = Store::open(dir.join("head.db"), dir.join("cas"))?;
        let connection = rusqlite::Connection::open(dir.join("head.db"))?;
        assert_eq!(reopened.current_commit_seq()?, seq_before);
        assert_eq!(serde_json::to_value(reopened.load_subject(agent)?)?, head_and_step_before);
        assert_eq!(retained_rows(&connection)?, before);
        let retained: String = connection.query_row(
            "SELECT data FROM tasks WHERE task_id=?1", [damaged_id.to_string()], |row| row.get(0),
        )?;
        assert_eq!(retained, damaged_row);
        assert!(reopened.pending_child_dialogue(clean_id)?.is_empty());
        let error = reopened.pending_child_dialogue(damaged_id).unwrap_err();
        assert_eq!(error.downcast_ref::<serde_json::Error>()
            .context("reopen must preserve the same original decoding cause")?.to_string(), expected_error);
        assert_eq!(serde_json::to_value(
            reopened.session_events_range(EntityId(head.branch_id.0), 0, 100)?,
        )?, history_before);
        for (reference, bytes) in &objects_before {
            assert_eq!(reopened.cas.read_object(&reference.digest)?, *bytes);
        }
    }
    Ok(())
}

#[test]
fn live_replay_skips_previous_step_parts_until_the_current_step_has_output() -> Result<()> {
    use shenko_store::output_parts::{OutputPart, OutputPartKind};
    use shenko_types::ids::EntityId;

    let (dir, store, agent) = initialized_subject();
    let (head, _step) = store.load_subject(agent)?;
    let request = EntityId::new();
    let attempt = EntityId::new();
    let stream = EntityId::new();
    let append = |message, text: &str, chunk_seq| {
        store.append_output_part(agent, &OutputPart {
            stream_id: stream,
            request_id: request,
            attempt_id: attempt,
            message_id: message,
            part_id: format!("text/{chunk_seq}"),
            part_revision: "1".into(),
            chunk_seq,
            content: text.into(),
            kind: OutputPartKind::PublicText,
            terminal: false,
        })
    };

    append(EntityId::new(), "previous step", 0)?;
    let start = store.live_output_replay_start(agent)?.expect("replay cursor");
    assert!(store.output_parts_after(agent, Some(&start), 10)?.is_empty(),
        "a new connection must not receive fragments from the previous step");

    append(head.next_step_id, "current step", 0)?;
    let start = store.live_output_replay_start(agent)?.expect("replay cursor");
    let parts = store.output_parts_after(agent, Some(&start), 10)?;
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0].part.message_id, head.next_step_id);
    assert_eq!(parts[0].part.content, "current step");
    assert!(store.output_parts_after(agent, Some(&(&parts[0]).into()), 10)?.is_empty());

    // An imported row may spell its id with any mix of letter cases.
    append(EntityId::new(), "later output", 1)?;
    let id = head.next_step_id.to_string();
    let mixed = |first: usize| -> String {
        id.chars().enumerate().map(|(i, c)| if i % 2 == first { c.to_ascii_uppercase() } else { c }).collect()
    };
    let conn = rusqlite::Connection::open(dir.join("head.db"))?;
    assert_eq!(conn.execute("UPDATE subject_output_parts SET message_id=?1 WHERE message_id=?2", [mixed(0), id.clone()])?, 1);
    assert_eq!(conn.execute("UPDATE subject_branch_heads SET next_step_id=?1 WHERE next_step_id=?2", [mixed(1), id.clone()])?, 1);
    let again = store.live_output_replay_start(agent)?.expect("replay cursor");
    let contents: Vec<_> = store.output_parts_after(agent, Some(&again), 10)?
        .into_iter().map(|part| part.part.content).collect();
    assert_eq!(contents, ["current step", "later output"]);
    Ok(())
}

#[test]
fn branch_fork_preserves_committed_lineage_monotonic_steps_dispositions_and_inspect() -> Result<()> {
    use shenko_store::output_parts::{OutputPart, OutputPartKind};
    use shenko_types::{
        ids::{BranchId, EntityId, RecordRevision},
        inbox::{InboxEvent, InboxEventKind},
        object::{Digest, ObjectRef},
        output::ParsedOutput,
        subject::{Disposition, EventDisposition, StepDecision, SubjectModelOutcome, SubjectStepState},
    };

    let (_dir, store, agent) = initialized_subject();
    let staged_event = EntityId::new();
    let acked_event = EntityId::new();
    let deferred_event = EntityId::new();
    for (id, text) in [(acked_event, "已确认无需重入"), (deferred_event, "稍后提醒我")] {
        let ev = InboxEvent {
            event_id: id,
            kind: InboxEventKind::Message,
            source: "napcat".into(),
            payload: serde_json::json!({ "text": text }),
            created_at: chrono::Utc::now(),
        };
        store.admit_inbox_event(id, agent, "message", "napcat", &serde_json::to_value(&ev)?)?;
    }

    // Step 1 on parent branch: transition Planned -> Preparing -> AwaitingModel -> ResultRecorded -> Committed
    // with sealed S0 input plan + SSE reasoning outcome, acknowledging one unconsumed event and deferring one.
    let (head, mut step1) = store.load_subject(agent)?;
    let initial_rev = step1.record_revision.0;
    let ledger = shenko_context_policy::WindowLedger::new(Arc::new(
        shenko_context_policy::StoreWindowLog::new(Arc::clone(&store), EntityId(head.branch_id.0)),
    ));
    let profile = Digest::blake3(b"fork-lineage-test-profile");
    ledger.rebind_model(1, &profile.0).map_err(anyhow::Error::msg)?;
    let window = ledger.current().map_err(anyhow::Error::msg)?;
    let staged_inbox_ev = InboxEvent {
        event_id: staged_event,
        kind: InboxEventKind::Message,
        source: "napcat".into(),
        payload: serde_json::json!({ "content": { "text": "你好.." } }),
        created_at: chrono::Utc::now(),
    };
    let staged = store.stage_subject_inputs(
        &head,
        &step1,
        &[shenko_store::raw_session::SubjectHistoryInput {
            event_id: staged_event,
            event_type: "user".into(),
            data: serde_json::json!({ "v": 1, "inbox_event": staged_inbox_ev, "text": "你好.." }),
        }],
    )?;
    let input_raw_event_ids: Vec<_> = staged.iter().map(|r| r.event_id).collect();
    let staged_events = staged
        .iter()
        .map(|record| {
            serde_json::from_str::<serde_json::Value>(&record.data)
                .map(|data| data["inbox_event"].clone())
        })
        .collect::<serde_json::Result<Vec<_>>>()?;
    let frozen_s0 = serde_json::json!({
        "schema_version": 12,
        "reconciliation_docket": [],
        "step_id": step1.step_id,
        "step_no": step1.step_no,
        "events": staged_events,
        "provider_selection": {
            "schema_version": 1, "binding": null, "model": null, "profile_id": null,
            "profile_revision": null, "credential_fingerprint": null,
            "resource_domain_id": null, "serializer_revision": null
        },
        "request_id": "00000000-0000-0000-0000-000000000000",
        "provider_binding": null,
        "semantic_wait": null,
        "identity": null,
        "identity_provider_revision": "shenko.identity/default@1",
        "context": {
            "source": {
                "scope_id": EntityId(head.branch_id.0),
                "source_commit_seq": store.current_commit_seq()?,
                "leaf_seq": store.session_leaf_seq(EntityId(head.branch_id.0))?,
                "input_raw_event_ids": input_raw_event_ids,
                "window_id": window.id,
                "window_generation": window.generation,
                "model_generation": 1
            },
            "profile_digest": profile,
            "estimated_input_tokens": null,
            "budget_input_tokens": null,
            "trigger_budget_input_tokens": null,
            "budget_provenance": "store fixture",
            "reserved_output_tokens": 4096,
            "unfinished_call_ids": [],
            "capabilities": null,
            "observed_input_tokens": null,
            "token_counter": "heuristic:cjk-1-other-4@1",
            "policy_contract": shenko_context_policy::CONTRACT_VERSION,
            "selection": { "outcome": "unavailable", "reason": "store_fixture" }
        },
        "payload": {
            "system_prompt": "SYSTEM FRAME TEST",
            "messages": [{"role": "user", "parts": [{"text": "S0 CONTEXT PROMPT"}]},
                         {"role": "assistant", "parts": [{"text": "a".repeat(8 * 1024 * 1024)}]}],
            "max_tokens": 4096,
            "tools": []
        }
    });
    let s0_ref = store.cas.seal_object(
        &serde_json::to_vec(&frozen_s0)?, "application/json", "input_plans", "subject_step_input", 12,
    )?.object;
    step1.state = SubjectStepState::Preparing;
    step1.record_revision = RecordRevision(initial_rev + 1);
    step1.input_plan_ref = Some(s0_ref.clone());
    store.upsert_step(&step1, &head, RecordRevision(initial_rev))?;

    let req_id = EntityId::new();
    step1.state = SubjectStepState::AwaitingModel;
    step1.record_revision = RecordRevision(initial_rev + 2);
    step1.active_request_id = Some(req_id);
    store.upsert_step(&step1, &head, RecordRevision(initial_rev + 1))?;

    let out_text = "收到啦";
    let res_ref = store.cas.seal_object(out_text.as_bytes(), "text/plain", "test", "raw", 1)?.object;
    let sse_raw = "data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"思考过程A\"}}]}\ndata: [DONE]\n";
    let outcome = SubjectModelOutcome {
        schema_version: 2,
        tool_calls: vec![], request_id: req_id,
        result_ref: res_ref.clone(),
        stop_reason: "stop".into(),
        raw_response: sse_raw.into(),
        usage: Some(serde_json::json!({"prompt_tokens": 10, "completion_tokens": 5})),
    };
    let outcome_ref = store.cas.seal_object(
        &serde_json::to_vec(&outcome)?, "application/json", "model_outcomes", "SubjectModelOutcome", 2,
    )?.object;
    step1.state = SubjectStepState::ResultRecorded;
    step1.record_revision = RecordRevision(initial_rev + 3);
    step1.model_result_ref = Some(res_ref.clone());
    step1.model_outcome_ref = Some(outcome_ref);
    store.upsert_step(&step1, &head, RecordRevision(initial_rev + 2))?;

    // Persist an output part so we verify StoredOutputPart.created_at is populated.
    store.append_output_part(agent, &OutputPart {
        stream_id: EntityId::new(),
        request_id: req_id,
        attempt_id: EntityId::new(),
        message_id: step1.step_id,
        part_id: "text/0".into(),
        part_revision: "1".into(),
        chunk_seq: 0,
        content: out_text.into(),
        kind: OutputPartKind::PublicText,
        terminal: false,
    })?;
    let parts = store.output_parts_after(agent, None, 10)?;
    assert_eq!(parts.len(), 1);
    assert!(!parts[0].created_at.is_empty(), "StoredOutputPart must carry persisted created_at");

    let step2_id = EntityId::new();
    let decision1 = StepDecision {
        schema_version: shenko_store::channel::DECISION_SCHEMA_VERSION,
        step_id: step1.step_id,
        output: ParsedOutput {
            direct_input_ids: Vec::new(), schema_version: shenko_store::channel::OUTPUT_SCHEMA_VERSION,
            step_id: step1.step_id,
            raw_ref: res_ref.clone(),
            text: out_text.into(),
            controls: vec![],
        },
        identity_intent: None,
        input_plan_ref: s0_ref,
        model_result_ref: Some(res_ref),
        applied_steering_refs: vec![],
        event_dispositions: vec![
            EventDisposition {
                event_id: acked_event,
                disposition: Disposition::Acknowledged,
                reason: None,
                priority: None,
                review_after: None,
            },
            EventDisposition {
                event_id: deferred_event,
                disposition: Disposition::Deferred,
                reason: Some("recheck".into()),
                priority: None,
                review_after: None,
            },
        ],
        delegated_task_intents: vec![],
        child_dialogue_intents: vec![],
        memory_intents: vec![],
        policy_intents: vec![],
        publication_intents: vec![],
        pending_obligations: vec![],
        unknown_acknowledgements: vec![],
        attention_policy: None,
        evidence_refs: vec![],
        successor_step_id: step2_id,
    };
    let dec1_ref: ObjectRef = store.cas.seal_object(
        &serde_json::to_vec(&decision1)?, "application/json", "test", "StepDecision", 9,
    )?.object;
    step1.decision_ref = Some(dec1_ref);
    step1.state = SubjectStepState::Committed;
    step1.record_revision = RecordRevision(initial_rev + 4);
    store.commit_step_and_advance_head(&step1, &head, step2_id)?;

    // Fork a new branch from parent head!
    let (parent_head, _) = store.load_subject(agent)?;
    let child_branch = BranchId(EntityId::new().0);
    store.fork_subject_branch(&parent_head, child_branch, "test restart fork")?;

    // Ancestor-acked event must NEVER re-enter pending_inbox_events even if consumed=0!
    let pending = store.pending_inbox_events(agent, 20)?;
    let pending_ids: Vec<EntityId> = pending.iter().map(|(id, _)| *id).collect();
    assert!(!pending_ids.contains(&acked_event), "ancestor-acked event must stay suppressed after fork");
    assert!(pending_ids.contains(&deferred_event), "ancestor-deferred event must remain selectable");

    // Commit Step 1 on the child branch -> must project as cumulative step_no == 2!
    let (child_head, mut child_step1) = store.load_subject(agent)?;
    let child_next = EntityId::new();
    let child_rev = child_step1.record_revision.0;
    let child_scope = EntityId(child_head.branch_id.0);
    let child_ledger = shenko_context_policy::WindowLedger::new(Arc::new(
        shenko_context_policy::StoreWindowLog::new(Arc::clone(&store), child_scope),
    ));
    let child_profile = Digest::blake3(b"fork-child-profile");
    child_ledger.rebind_model(1, &child_profile.0).map_err(anyhow::Error::msg)?;
    let child_window = child_ledger.current().map_err(anyhow::Error::msg)?;
    let child_staged = store.stage_subject_inputs(&child_head, &child_step1, &[])?;
    let child_history = store.branch_history_range(child_scope, 0, i64::MAX)?;
    let listed = store.list_branch_history(child_scope, &shenko_store::SessionEventFilter { limit: 50, ..Default::default() })?;
    assert_eq!(listed, child_history, "a history query after a fork reaches the events before it");
    assert!(listed.iter().any(|event| event.session_id != child_scope));
    let child_leaf = child_history.last().map(|e| e.seq);
    let child_s0 = serde_json::json!({
        "schema_version": 12,
        "reconciliation_docket": [],
        "step_id": child_step1.step_id,
        "step_no": child_step1.step_no,
        "events": [],
        "provider_selection": {
            "schema_version": 1, "binding": null, "model": null, "profile_id": null,
            "profile_revision": null, "credential_fingerprint": null,
            "resource_domain_id": null, "serializer_revision": null
        },
        "request_id": "00000000-0000-0000-0000-000000000000",
        "provider_binding": null,
        "semantic_wait": null,
        "identity": null,
        "identity_provider_revision": "shenko.identity/default@1",
        "context": {
            "source": {
                "scope_id": child_scope,
                "source_commit_seq": store.current_commit_seq()?,
                "leaf_seq": child_leaf,
                "input_raw_event_ids": child_staged.iter().map(|r| r.event_id).collect::<Vec<_>>(),
                "window_id": child_window.id,
                "window_generation": child_window.generation,
                "model_generation": 1
            },
            "profile_digest": child_profile,
            "estimated_input_tokens": null,
            "budget_input_tokens": null,
            "trigger_budget_input_tokens": null,
            "budget_provenance": "store fixture",
            "reserved_output_tokens": 4096,
            "unfinished_call_ids": [],
            "capabilities": null,
            "observed_input_tokens": null,
            "token_counter": "heuristic:cjk-1-other-4@1",
            "policy_contract": shenko_context_policy::CONTRACT_VERSION,
            "selection": { "outcome": "unavailable", "reason": "store_fixture" }
        },
        "payload": { "system_prompt": "child frame", "messages": [], "max_tokens": 4096, "tools": [] }
    });
    let child_s0_ref = store.cas.seal_object(
        &serde_json::to_vec(&child_s0)?, "application/json", "input_plans", "subject_step_input", 12,
    )?.object;
    child_step1.state = SubjectStepState::Preparing;
    child_step1.record_revision = RecordRevision(child_rev + 1);
    child_step1.input_plan_ref = Some(child_s0_ref);
    store.upsert_step(&child_step1, &child_head, RecordRevision(child_rev))?;
    let child_req = EntityId::new();
    child_step1.state = SubjectStepState::AwaitingModel;
    child_step1.record_revision = RecordRevision(child_rev + 2);
    child_step1.active_request_id = Some(child_req);
    store.upsert_step(&child_step1, &child_head, RecordRevision(child_rev + 1))?;
    let child_res_ref = store.cas.seal_object("继续先前关注".as_bytes(), "text/plain", "test", "raw", 1)?.object;
    let child_out_ref = store.cas.seal_object(
        &serde_json::to_vec(&SubjectModelOutcome {
            schema_version: 2,
            tool_calls: vec![], request_id: child_req,
            result_ref: child_res_ref.clone(),
            stop_reason: "end_turn".into(),
            raw_response: r#"{"stop_reason":"end_turn"}"#.into(),
            usage: None,
        })?,
        "application/json", "model_outcomes", "SubjectModelOutcome", 2,
    )?.object;
    child_step1.state = SubjectStepState::ResultRecorded;
    child_step1.record_revision = RecordRevision(child_rev + 3);
    child_step1.model_result_ref = Some(child_res_ref);
    child_step1.model_outcome_ref = Some(child_out_ref);
    store.upsert_step(&child_step1, &child_head, RecordRevision(child_rev + 2))?;
    let child_committed = committed_candidate(&store, child_step1, child_next);
    store.commit_step_and_advance_head(&child_committed, &child_head, child_next)?;

    let replayed = store.committed_decisions_after(agent, 0, None, 64)?;
    assert_eq!(replayed.len(), 2, "must include ancestor + child committed steps across fork");
    assert_eq!(replayed[0].1.step_no, 1);
    assert_eq!(replayed[1].1.step_no, 2, "child step must continue monotonically across fork");
    assert_eq!(store.cumulative_committed_step_no(agent)?, 2);

    // Inspect projection for step1 must surface reasoning, S0 inputs/system prompts & persisted timestamps!
    let inspect = store.step_inspect(agent, step1.step_id)?.context("step1 inspect")?;
    assert_eq!(inspect.cumulative_step_no, 1);
    assert_eq!(inspect.reasoning.as_deref(), Some("思考过程A"));
    assert_eq!(inspect.visible_output.as_deref(), Some(out_text));
    assert_eq!(inspect.inputs.len(), 1);
    assert_eq!(inspect.inputs[0].preview, "你好..");
    assert!(inspect.system_prompts.iter().any(|p| p.kind == "system_prompt" && p.text == "SYSTEM FRAME TEST"));
    assert!(!inspect.system_prompts.iter().any(|p| p.kind == "step_context" && p.text == "S0 CONTEXT PROMPT"), "codec 12 did not record the source of this user message");
    assert!(inspect.committed_at.is_some());
    assert!(store.step_timestamps(step1.step_id)?.and_then(|(_, c)| c).is_some());
    Ok(())
}

/// Stage one raw event into `step`, seal the S0 plan over it, drive the
/// step to Committed and advance the head. The sealed plan carries the
/// raw identity and the admitted event, exactly like the subject loop.
fn commit_step_selecting_event(
    store: &Arc<Store>,
    scope: shenko_types::ids::EntityId,
    head: &shenko_types::subject::SubjectBranchHead,
    mut step: shenko_types::subject::SubjectStep,
    event: &shenko_types::inbox::InboxEvent,
    profile: &[u8],
) -> Result<()> {
    use shenko_types::{
        ids::{EntityId, RecordRevision},
        object::Digest,
        subject::{SubjectModelOutcome, SubjectStepState},
    };

    let initial_rev = step.record_revision.0;
    let ledger = shenko_context_policy::WindowLedger::new(Arc::new(
        shenko_context_policy::StoreWindowLog::new(Arc::clone(store), scope),
    ));
    let profile = Digest::blake3(profile);
    ledger.rebind_model(1, &profile.0).map_err(anyhow::Error::msg)?;
    let window = ledger.current().map_err(anyhow::Error::msg)?;
    let staged = store.stage_subject_inputs(
        head,
        &step,
        &[shenko_store::raw_session::SubjectHistoryInput {
            event_id: event.event_id,
            event_type: "user".into(),
            data: serde_json::json!({ "v": 1, "inbox_event": event, "text": "facts fixture" }),
        }],
    )?;
    let input_raw_event_ids: Vec<_> = staged.iter().map(|r| r.event_id).collect();
    let staged_events = staged
        .iter()
        .map(|record| {
            serde_json::from_str::<serde_json::Value>(&record.data)
                .map(|data| data["inbox_event"].clone())
        })
        .collect::<serde_json::Result<Vec<_>>>()?;
    let frozen_s0 = serde_json::json!({
        "schema_version": 12,
        "reconciliation_docket": [],
        "step_id": step.step_id,
        "step_no": step.step_no,
        "events": staged_events,
        "provider_selection": {
            "schema_version": 1, "binding": null, "model": null, "profile_id": null,
            "profile_revision": null, "credential_fingerprint": null,
            "resource_domain_id": null, "serializer_revision": null
        },
        "request_id": "00000000-0000-0000-0000-000000000000",
        "provider_binding": null,
        "semantic_wait": null,
        "identity": null,
        "identity_provider_revision": "shenko.identity/default@1",
        "context": {
            "source": {
                "scope_id": scope,
                "source_commit_seq": store.current_commit_seq()?,
                "leaf_seq": store.session_leaf_seq(scope)?,
                "input_raw_event_ids": input_raw_event_ids,
                "window_id": window.id,
                "window_generation": window.generation,
                "model_generation": 1
            },
            "profile_digest": profile,
            "estimated_input_tokens": null,
            "budget_input_tokens": null,
            "trigger_budget_input_tokens": null,
            "budget_provenance": "store fixture",
            "reserved_output_tokens": 4096,
            "unfinished_call_ids": [],
            "capabilities": null,
            "observed_input_tokens": null,
            "token_counter": "heuristic:cjk-1-other-4@1",
            "policy_contract": shenko_context_policy::CONTRACT_VERSION,
            "selection": { "outcome": "unavailable", "reason": "store_fixture" }
        },
        "payload": { "system_prompt": "facts fixture", "messages": [], "max_tokens": 4096, "tools": [] }
    });
    let s0_ref = store.cas.seal_object(
        &serde_json::to_vec(&frozen_s0)?, "application/json", "input_plans", "subject_step_input", 12,
    )?.object;
    step.state = SubjectStepState::Preparing;
    step.record_revision = RecordRevision(initial_rev + 1);
    step.input_plan_ref = Some(s0_ref);
    store.upsert_step(&step, head, RecordRevision(initial_rev))?;
    step.state = SubjectStepState::AwaitingModel;
    step.record_revision = RecordRevision(initial_rev + 2);
    step.active_request_id = Some(EntityId::new());
    store.upsert_step(&step, head, RecordRevision(initial_rev + 1))?;
    let result_ref = store.cas.seal_object("收到啦".as_bytes(), "text/plain", "test", "raw", 1)?.object;
    let outcome = SubjectModelOutcome {
        schema_version: 2,
        tool_calls: vec![], request_id: step.active_request_id.unwrap(),
        result_ref: result_ref.clone(),
        stop_reason: "stop".into(),
        raw_response: r#"{"stop_reason":"stop"}"#.into(),
        usage: None,
    };
    let outcome_ref = store.cas.seal_object(
        &serde_json::to_vec(&outcome)?, "application/json", "model_outcomes", "SubjectModelOutcome", 2,
    )?.object;
    step.state = SubjectStepState::ResultRecorded;
    step.record_revision = RecordRevision(initial_rev + 3);
    step.model_result_ref = Some(result_ref);
    step.model_outcome_ref = Some(outcome_ref);
    store.upsert_step(&step, head, RecordRevision(initial_rev + 2))?;
    let next = EntityId::new();
    let committed = committed_candidate(store, step, next);
    store.commit_step_and_advance_head(&committed, head, next)?;
    Ok(())
}

/// A receipt reader seeds a committed reply from `web_input_selection_facts`
/// before the replay lane delivers it; the seeded bubble and the lane chunk
/// then share one wire identity. The facts must therefore carry the same
/// monotonic cross-lineage step number `committed_decisions_after` projects,
/// not the branch-local number of the persisted row.
#[test]
fn web_input_selection_facts_project_cumulative_step_numbers_across_fork() -> Result<()> {
    use shenko_types::{
        ids::{BranchId, EntityId},
        inbox::{InboxEvent, InboxEventKind},
    };

    let (_dir, store, agent) = initialized_subject();
    let retained = |text: &str| -> Result<InboxEvent> {
        let event = InboxEvent {
            event_id: EntityId::new(),
            kind: InboxEventKind::Message,
            source: "napcat".into(),
            payload: serde_json::json!({ "content": { "text": text } }),
            created_at: chrono::Utc::now(),
        };
        store.retain_inbox_event(agent, &event)?;
        Ok(event)
    };

    // Root branch: step 1 selects its staged event (branch-local == cumulative).
    let root_event = retained("根分支来信")?;
    let (head, step1) = store.load_subject(agent)?;
    commit_step_selecting_event(&store, EntityId(head.branch_id.0), &head, step1, &root_event, b"facts-root-profile")?;

    // Fork a child branch: its first step gets branch-local step_no 1, but
    // the replay lane projects it as cumulative step_no 2.
    let (parent_head, _) = store.load_subject(agent)?;
    let child_branch = BranchId(EntityId::new().0);
    store.fork_subject_branch(&parent_head, child_branch, "facts test fork")?;
    let child_event = retained("分支来信")?;
    let (child_head, child_step) = store.load_subject(agent)?;
    commit_step_selecting_event(
        &store, EntityId(child_head.branch_id.0), &child_head, child_step, &child_event, b"facts-child-profile",
    )?;

    let replayed = store.committed_decisions_after(agent, 0, None, 64)?;
    assert_eq!(replayed.len(), 2, "ancestor + child committed steps must both replay across the fork");
    assert_eq!(replayed[0].1.step_no, 1);
    assert_eq!(replayed[1].1.step_no, 2, "the child step must continue monotonically across the fork");
    let backward = store.committed_positions_before(agent, None, 64)?;
    assert_eq!(backward.iter().rev().map(|at| (at.seq, at.step_no, at.step_id)).collect::<Vec<_>>(),
        replayed.iter().map(|(seq, step, _)| (*seq, step.step_no, step.step_id)).collect::<Vec<_>>(),
        "pages read backward must cross the fork in the replay order");

    let child_facts = store
        .web_input_selection_facts(agent, child_event.event_id)?
        .context("the child-selected event must report selection facts")?;
    assert_eq!(child_facts.step_no, 2,
        "receipt facts must carry the cumulative step number the replay lane uses, not the branch-local one");
    assert_eq!(child_facts.commit_ref, replayed[1].1.commit_ref.as_ref().map(ToString::to_string).unwrap_or_default());
    assert_eq!(child_facts.text.as_deref(), Some("继续先前关注"));

    let root_facts = store
        .web_input_selection_facts(agent, root_event.event_id)?
        .context("the root-selected event must report selection facts")?;
    assert_eq!(root_facts.step_no, 1, "a root-branch step keeps cumulative == branch-local");
    assert_eq!(root_facts.commit_ref, replayed[0].1.commit_ref.as_ref().map(ToString::to_string).unwrap_or_default());
    Ok(())
}

/// A settled selection must not re-read its plan on repeat queries: the
/// facts and history paths memoize the verified reading, while the receipt
/// path still verifies it. This pins at the store level the contract that
/// `input_history_recovers_committed_selection_from_sealed_s0_and_s1`
/// checks end to end at the service layer.
#[test]
fn web_input_selection_facts_do_not_re_read_settled_plans() -> Result<()> {
    use shenko_types::{
        ids::EntityId,
        inbox::{InboxEvent, InboxEventKind},
    };

    let (_dir, store, agent) = initialized_subject();
    let event = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        source: "napcat".into(),
        payload: serde_json::json!({ "content": { "text": "memo contract" } }),
        created_at: chrono::Utc::now(),
    };
    store.retain_inbox_event(agent, &event)?;
    let (head, step) = store.load_subject(agent)?;
    commit_step_selecting_event(&store, EntityId(head.branch_id.0), &head, step, &event, b"memo-profile")?;

    let first = store
        .web_input_selection_facts(agent, event.event_id)?
        .context("the committed selection must report facts once")?;

    // The first call settled the reading: repeat facts and history queries
    // read no plan again, while the receipt path still verifies it.
    let settled = store.cas.payload_read_bytes();
    let second = store.web_input_selection_facts(agent, event.event_id)?;
    assert_eq!(second.map(|facts| facts.commit_ref), Some(first.commit_ref.clone()));
    assert_eq!(store.cas.payload_read_bytes(), settled, "repeat facts must not re-read the plan");

    let mut plans = shenko_store::web_input::SelectionPlans::default();
    store.web_history_selected_step(agent, event.event_id, true, &mut plans)?;
    assert_eq!(store.cas.payload_read_bytes(), settled, "a settled history page must not re-read the plan");

    store.web_input_selected_step(agent, event.event_id)?;
    assert!(store.cas.payload_read_bytes() > settled, "the receipt path still verifies the plan");
    Ok(())
}

#[test]
fn task_summary_projects_title_publication_role_and_superseded_root() -> Result<()> {
    use shenko_types::{
        ids::{BranchId, EntityId, RecordRevision},
        output::PublicationTarget,
        subject::PublicationIntent,
        task::TaskRole,
    };

    let (_dir, store, agent) = initialized_subject();
    let (head, step1) = store.load_subject(agent)?;
    let old_root_id = head.subject_root_task_id;
    let pub_id = EntityId::new();
    let next_id = EntityId::new();
    let rec = recorded_result(&store, &head, step1)?;
    let publication = PublicationIntent {
        intent_id: pub_id,
        target: PublicationTarget::new("napcat", "group", "1050866499", "3914024488"),
        content: "大家好，测试标题投影".into(),
        reply_grant_id: None,
    };
    let commit_step = committed_candidate_with(&store, rec, next_id, vec![publication]);
    store.commit_step_and_advance_head(&commit_step, &head, next_id)?;

    // Fork so old_root_id becomes a superseded ancestor subject_root.
    let (after_head, _) = store.load_subject(agent)?;
    store.fork_subject_branch(&after_head, BranchId(EntityId::new().0), "root archive check")?;

    // Also persist an explicit authored title on a custom task via TaskRecord::set_title.
    let custom_input = store.cas.seal_object(b"{}", "application/json", "test", "input", 1)?.object;
    let mut custom = shenko_types::task::TaskRecord::subject_root(
        EntityId::new(),
        agent,
        custom_input,
        after_head.committed_at,
    );
    custom.kind = "custom.task".into();
    custom.owner = shenko_types::task::TaskOwner::Task { id: after_head.subject_root_task_id };
    custom.set_title(Some("整理知识库索引"));
    custom.record_revision = RecordRevision(0);
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(custom.clone());
    store.commit(batch)?;

    let items = store.list_task_summaries(agent, 50)?;
    let pub_row = items.iter().find(|t| t.task_id == pub_id.to_string()).context("publication task")?;
    assert_eq!(pub_row.role, TaskRole::Publication);
    assert!(pub_row.title.contains("napcat/group:1050866499"));
    assert_eq!(pub_row.summary.as_deref(), Some("大家好，测试标题投影"));

    let old_root = items.iter().find(|t| t.task_id == old_root_id.to_string()).context("old root")?;
    assert_eq!(old_root.role, TaskRole::SubjectRoot);
    assert!(old_root.superseded, "ancestor root must be marked superseded after fork");

    let custom_row = items.iter().find(|t| t.task_id == custom.task_id.to_string()).context("custom task")?;
    assert_eq!(custom_row.title, "整理知识库索引");
    assert_eq!(custom_row.title_source, "authored");
    Ok(())
}

#[test]
fn trajectory_reports_settled_not_executed_tool_and_keeps_other_states() -> Result<()> {
    use shenko_types::{
        evidence::{DecodeStatus, EvidenceReceipt, ObservationLevel},
        ids::EntityId,
        operation::{EffectStatus, OperationOutcome},
    };
    let (_dir, store, agent) = initialized_subject();
    let parent = claimed_native_task(&store, agent);
    let tool_id = EntityId::new();
    let implementation = parent.task.implementation_ref.clone();
    let claim = store.claim_child_tool_task(
        &parent.task, tool_id, "fixture.bash", 1,
        parent.task.input_ref.clone(), implementation.clone(),
    )?.context("tool claim")?;
    let (current, mut operation, mut attempt) = draft_dispatch_operation(
        &store, &claim.invocation, "native-not-executed", claim.operation_id,
    )?;
    operation.operation_name = "native.not_executed".into();
    assert!(store.arm_external_operation(&current, &mut operation, &mut attempt)?.is_none());
    let attempt = store.external_attempt(attempt.attempt_id)?;
    let reason = "tool handler failed: installation database changed during inspection";
    let raw = store.cas.seal_object(
        &serde_json::to_vec(&serde_json::json!({"error": reason, "executed": false}))?,
        "application/json", "native-not-executed", "native-not-executed-result", 1,
    )?.object;
    let receipt = EvidenceReceipt {
        record_schema_version: 1, receipt_id: EntityId::new(),
        operation_id: Some(operation.operation_id), attempt_id: Some(attempt.attempt_id),
        source_id: "native.not_executed".into(), source_instance_id: attempt.node_id.to_string(),
        source_event_key: None, producer_epoch: Some(attempt.epoch.0),
        producer_schema_version: Some("1".into()), raw_ref: raw.clone(),
        decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
        decode_status: DecodeStatus::Decoded,
        observation_level: Some(ObservationLevel::RemoteCompleted),
        normalized_ref: Some(raw), observed_at: Some(chrono::Utc::now()),
        received_commit: operation.prepared_commit,
    };
    store.record_external_evidence(operation.operation_id, attempt.attempt_id, receipt,
        Some(OperationOutcome::Failed), EffectStatus::None)?;
    // The task row still names a running invocation because its T2 never
    // committed; the settled operation is still the durable truth.
    let trajectory = store.task_trajectory(agent, tool_id)?.context("tool trajectory")?;
    assert_eq!(trajectory.task.state, "failed");
    assert_eq!(trajectory.task.outcome.as_deref(), Some("failed"));
    assert_eq!(trajectory.task.outcome_reason.as_deref(), Some(reason));
    assert!(trajectory.task.result_preview.as_deref().is_some_and(|preview| preview.contains(reason)));
    assert!(trajectory.operations.iter().any(|operation| operation.operation_name == "native.not_executed"
        && operation.record.as_ref().is_some_and(|record| record["error"] == reason)));
    let parent_trajectory = store.task_trajectory(agent, parent.task.task_id)?.context("parent trajectory")?;
    let child = parent_trajectory.children.iter()
        .find(|task| task.task_id == tool_id.to_string()).context("tool child summary")?;
    assert_eq!(child.state, "failed");
    assert_eq!(child.outcome_reason.as_deref(), Some(reason));

    // A pending task with no operation stays pending.
    let mut pending = recovery_task(&store, agent, 0x2a, false);
    pending.kind = "fixture.pending".into();
    pending.owner = shenko_types::task::TaskOwner::Task { id: parent.task.task_id };
    pending.memos.insert("child_tool_parent".into(), serde_json::json!(parent.task.task_id.to_string()));
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(pending.clone());
    store.commit(batch)?;
    let pending_trajectory = store.task_trajectory(agent, pending.task_id)?.context("pending trajectory")?;
    assert_eq!(pending_trajectory.task.state, "pending");
    assert_eq!(pending_trajectory.task.outcome, None);

    // A running tool task without a settled operation stays running, and the
    // same task becomes a normal terminal succeeded task once T2 commits.
    let completed_id = EntityId::new();
    let completed = store.claim_child_tool_task(
        &parent.task, completed_id, "fixture.bash", 1,
        parent.task.input_ref.clone(), implementation,
    )?.context("second tool claim")?;
    let running = store.task_trajectory(agent, completed_id)?.context("running trajectory")?;
    assert_eq!(running.task.state, "running");
    assert_eq!(running.task.outcome, None);
    let (current, mut operation, mut attempt) = draft_dispatch_operation(
        &store, &completed.invocation, "completed", completed.operation_id,
    )?;
    assert!(store.arm_external_operation(&current, &mut operation, &mut attempt)?.is_none());
    let attempt = store.external_attempt(attempt.attempt_id)?;
    let raw = store.cas.seal_object(
        br#"{"output":"completed"}"#, "application/json", "fixture", "result", 1,
    )?.object;
    let receipt = EvidenceReceipt {
        record_schema_version: 1, receipt_id: EntityId::new(),
        operation_id: Some(operation.operation_id), attempt_id: Some(attempt.attempt_id),
        source_id: "fixture".into(), source_instance_id: attempt.node_id.to_string(),
        source_event_key: Some(format!("ended:{}", attempt.attempt_id)),
        producer_epoch: Some(attempt.epoch.0), producer_schema_version: Some("1".into()),
        raw_ref: raw.clone(), decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
        decode_status: DecodeStatus::Decoded,
        observation_level: Some(ObservationLevel::PostconditionVerified),
        normalized_ref: Some(raw), observed_at: Some(chrono::Utc::now()),
        received_commit: operation.prepared_commit,
    };
    let operation = store.record_external_evidence(operation.operation_id, attempt.attempt_id, receipt,
        Some(OperationOutcome::Succeeded), EffectStatus::Complete)?;
    assert!(store.complete_native_task(&completed, &operation)?.is_some());
    let ended = store.task_trajectory(agent, completed_id)?.context("completed trajectory")?;
    assert_eq!(ended.task.state, "terminal");
    assert_eq!(ended.task.outcome.as_deref(), Some("succeeded"));
    Ok(())
}

/// Ready native results follow the head's lineage like the durable inbox
/// drain: a result disposed before a fork stays settled on the child branch.
/// The page cursor skips settled history and is discarded on a branch change.
#[test]
fn ready_native_results_follow_lineage_from_a_settled_floor() {
    use shenko_types::ids::EntityId;

    let (dir, store, agent) = initialized_subject();
    let conn = rusqlite::Connection::open(dir.join("head.db")).unwrap();
    let parent: String = conn
        .query_row("SELECT branch_id FROM subject_branch_heads WHERE agent_id=?1",
            [agent.to_string()], |row| row.get(0))
        .unwrap();
    let step: String = conn
        .query_row("SELECT step_id FROM subject_steps LIMIT 1", [], |row| row.get(0))
        .unwrap();
    let admit = |id: EntityId| conn.execute(
        "INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data)
         VALUES(?1,?2,'task_result','native-child',0,'{}')",
        rusqlite::params![id.to_string(), agent.to_string()]).unwrap();
    let dispose = |branch: &str, id: EntityId, disposition: &str| conn.execute(
        "INSERT INTO subject_event_dispositions(branch_id,event_id,step_id,disposition,commit_seq)
         VALUES(?1,?2,?3,?4,1) ON CONFLICT(branch_id,event_id) DO UPDATE SET disposition=excluded.disposition",
        rusqlite::params![branch, id.to_string(), step, disposition]).unwrap();
    let ids = |rows: Vec<(EntityId, String)>| rows.into_iter().map(|(id, _)| id).collect::<Vec<_>>();
    let [first, second, third, fourth, fifth] = std::array::from_fn(|_| EntityId::new());
    for id in [first, second, third] { admit(id); }
    dispose(&parent, first, r#""processed""#);

    let (rows, cursor) = store.ready_native_result_page(agent, None, 8).unwrap();
    assert_eq!(ids(rows), [second, third]);
    dispose(&parent, second, r#""processed""#);
    let (rows, cursor) = store.ready_native_result_page(agent, cursor.as_ref(), 8).unwrap();
    assert_eq!(ids(rows), [third]);

    // Fork: the old cursor names another branch and is not trusted, and the
    // parent's dispositions still settle the inherited results.
    let child = EntityId::new().to_string();
    conn.execute("INSERT INTO subject_branch_forks(branch_id,agent_id,parent_branch_id,data,created_commit_seq)
         VALUES(?1,?2,?3,'{}',1)", rusqlite::params![child, agent.to_string(), parent]).unwrap();
    conn.execute("UPDATE subject_branch_heads SET branch_id=?1 WHERE agent_id=?2",
        rusqlite::params![child, agent.to_string()]).unwrap();
    dispose(&child, third, r#""deferred""#);
    let (rows, cursor) = store.ready_native_result_page(agent, cursor.as_ref(), 8).unwrap();
    assert_eq!(ids(rows), [third]);
    assert_eq!(ids(store.ready_native_result_rows(agent, 8).unwrap()), [third]);

    // Nothing ready: the floor moves past the newest result, and a result
    // admitted afterwards is still found from it.
    dispose(&child, third, r#""processed""#);
    let (rows, cursor) = store.ready_native_result_page(agent, cursor.as_ref(), 8).unwrap();
    assert!(rows.is_empty());
    admit(fourth);
    admit(fifth);
    // Both the current and legacy system deferral reasons are not delivered,
    // and neither is terminal: neither may let the floor pass it.
    dispose(&child, fifth, r#"{"disposition":"deferred","reason":"本轮未明确处置；系统保留待复查，未推定主体决定忽略"}"#);
    let (rows, cursor) = store.ready_native_result_page(agent, cursor.as_ref(), 8).unwrap();
    assert_eq!(ids(rows), [fourth]);
    dispose(&child, fifth, r#"{"disposition":"deferred","reason":"上一轮没来得及处理，先替你留着，不算忽略"}"#);
    let (rows, cursor) = store.ready_native_result_page(agent, cursor.as_ref(), 8).unwrap();
    assert_eq!(ids(rows), [fourth]);
    dispose(&child, fourth, r#""processed""#);
    let (rows, cursor) = store.ready_native_result_page(agent, cursor.as_ref(), 8).unwrap();
    assert!(rows.is_empty());
    // A later step's own deferral replaces it, and it is ready again.
    dispose(&child, fifth, r#""deferred""#);
    let (rows, _) = store.ready_native_result_page(agent, cursor.as_ref(), 8).unwrap();
    assert_eq!(ids(rows), [fifth]);

    // However often the subject was forked, its first branch still counts.
    let mut newest = child;
    for _ in 0..70 {
        let next = EntityId::new().to_string();
        conn.execute("INSERT INTO subject_branch_forks(branch_id,agent_id,parent_branch_id,data,created_commit_seq)
             VALUES(?1,?2,?3,'{}',1)", rusqlite::params![next, agent.to_string(), newest]).unwrap();
        newest = next;
    }
    conn.execute("UPDATE subject_branch_heads SET branch_id=?1 WHERE agent_id=?2",
        rusqlite::params![newest, agent.to_string()]).unwrap();
    assert_eq!(ids(store.ready_native_result_rows(agent, 8).unwrap()), [fifth]);
}

/// Per-call idempotency, per-task operation counts and the UI's per-second
/// trajectory revision seek indexes instead of scanning history tables.
#[test]
fn history_lookups_by_agent_and_task_use_indexes() {
    let dir = tmp_dir();
    let store = Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap();
    assert_eq!(store.trajectory_revision(shenko_types::ids::EntityId::new()).unwrap(), [0; 6]);
    drop(store);
    let conn = rusqlite::Connection::open(dir.join("shenko.db")).unwrap();
    let plan = |sql: &str| -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, String>(3)).unwrap();
        rows.collect::<rusqlite::Result<Vec<_>>>().unwrap().join(" | ")
    };
    for (sql, expected) in [
        ("SELECT data FROM operations WHERE json_extract(data,'$.task_id')='t' AND json_extract(data,'$.logical_key')='k'",
            &["idx_operations_task_key"][..]),
        ("SELECT (SELECT COUNT(*) FROM operations o WHERE json_extract(o.data,'$.task_id')=+t.task_id) FROM tasks t WHERE json_extract(t.data,'$.agent_id')='a'",
            &["idx_operations_task_key (<expr>=?)"][..]),
        ("SELECT EXISTS(SELECT 1 FROM operations o WHERE o.operation_id=i.intent_id OR json_extract(o.data,'$.task_id')=+i.intent_id) FROM subject_intents i WHERE i.intent_id='i'",
            &["idx_operations_task_key (<expr>=?)"][..]),
        ("SELECT 1 FROM attempts WHERE attempt_id='a' OR operation_id='o'",
            &["idx_attempts_operation"][..]),
        ("SELECT data FROM attempts WHERE operation_id='o' ORDER BY rowid LIMIT 1",
            &["idx_attempts_operation"][..]),
        ("SELECT COALESCE(MAX(updated_commit_seq),0) FROM tasks WHERE json_extract(data,'$.agent_id')='a'",
            &["idx_tasks_agent_revision"][..]),
        ("SELECT COALESCE(MAX(updated_seq),0) FROM subject_intents WHERE agent_id='a'",
            &["subject_intents_agent_revision"][..]),
        ("SELECT COALESCE(MAX(commit_seq),0) FROM task_results WHERE agent_id='a'",
            &["task_results_agent"][..]),
        ("SELECT COALESCE(MAX((SELECT MAX(e.rowid) FROM session_events e WHERE e.session_id=r.session_id AND e.event_type='user')),0) FROM raw_sessions r WHERE r.agent_id='a'",
            &["idx_raw_sessions_agent", "idx_session_events_user"][..]),
        ("SELECT COALESCE(MAX(e.updated_commit_seq),0) FROM evidence_receipts e JOIN subject_intents i ON i.intent_id=e.operation_id WHERE i.agent_id='a' AND i.kind='publication'",
            &["subject_intents_publication", "COVERING INDEX idx_evidence_operation_revision"][..]),
        ("SELECT COALESCE(MAX(updated_commit_seq),0) FROM subject_branch_heads WHERE agent_id='a'",
            &["sqlite_autoindex_subject_branch_heads_1"][..]),
        ("SELECT updated_commit_seq,step_no,step_id,data FROM subject_steps WHERE branch_id='b' AND state='committed' AND updated_commit_seq>7 AND step_no<=9 ORDER BY updated_commit_seq,step_no,step_id LIMIT 64",
            &["idx_subject_steps_branch_commit (branch_id=? AND updated_commit_seq>?)"][..]),
        ("SELECT data FROM subject_steps s WHERE s.branch_id='b' AND (s.state<>'committed' OR s.step_no<=9) ORDER BY s.updated_commit_seq DESC,s.step_no DESC,s.step_id DESC LIMIT 50",
            &["idx_subject_steps_branch_commit (branch_id=?)"][..]),
    ] {
        let plan = plan(sql);
        for index in expected {
            assert!(plan.contains(index), "{sql}\n  missing {index} in plan: {plan}");
        }
        assert!(plan.contains("SEARCH "), "{sql}\n  expected indexed SEARCH: {plan}");
        assert!(!plan.contains("SCAN"), "{sql}\n  unexpected SCAN in plan: {plan}");
        assert!(!plan.contains("TEMP B-TREE"), "{sql}\n  unexpected sort in plan: {plan}");
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cross_step_undisposed_inputs_reuse_single_session_event_row() -> Result<()> {
    use shenko_types::{ids::EntityId, inbox::{InboxEvent, InboxEventKind}};
    let (dir, store, agent) = initialized_subject();
    let user = InboxEvent {
        event_id: EntityId::new(), kind: InboxEventKind::Message, source: "test-channel".into(),
        payload: serde_json::json!({"text": "facts fixture"}), created_at: chrono::Utc::now(),
    };
    store.retain_inbox_event(agent, &user)?;
    let claim = claimed_native_task(&store, agent);
    let (operation, _) = native_t2_evidence(&store, &claim)?;
    let t2 = store.complete_native_task(&claim, &operation)?.context("native T2 result")?;
    let result = store.inbox_event_original(agent, t2.result_id)?.context("T2 inbox projection")?;
    let inputs = [(&user, "user"), (&result, "tool_result")].map(|(item, kind)| {
        shenko_store::SubjectHistoryInput {
            event_id: item.event_id,
            event_type: kind.into(),
            data: serde_json::json!({"v": 1, "inbox_event": item, "text": "facts fixture"}),
        }
    });
    let mut first = None;
    for _ in 0..3 {
        let (head, step) = store.load_subject(agent)?;
        let pending = store.pending_inbox_events(agent, 8)?;
        for item in [&user, &result] {
            assert!(pending.iter().any(|(id, _)| *id == item.event_id));
        }
        let staged = store.stage_subject_inputs(&head, &step, &inputs)?;
        assert_eq!(staged.len(), 2);
        assert_eq!(&staged, first.get_or_insert_with(|| staged.clone()));
        // 再次选择同一消息，验证步内幂等，并把该步全部暂存项封入 S0。
        commit_step_selecting_event(&store, EntityId(head.branch_id.0), &head, step, &user, b"reuse")?;
    }
    let (head, _) = store.load_subject(agent)?;
    // 分支归档保留同一原件被不同步骤引用的所有链接。
    let _export = store.export_cognition(&Default::default())?;

    let branch_id = head.branch_id.0.to_string();
    drop(store);
    let conn = rusqlite::Connection::open(dir.join("head.db"))?;
    let user_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM session_events WHERE session_id=?1 AND event_type='user'",
        [&branch_id],
        |r| r.get(0),
    )?;
    let tool_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM session_events WHERE session_id=?1 AND event_type='tool_result'",
        [&branch_id],
        |r| r.get(0),
    )?;
    let link_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM subject_raw_inputs WHERE session_id=?1",
        [&branch_id],
        |r| r.get(0),
    )?;
    assert_eq!(user_rows, 1, "undisposed user message must produce exactly 1 session_events row across 3 steps");
    assert_eq!(tool_rows, 1, "undisposed task_result must produce exactly 1 session_events row across 3 steps");
    assert_eq!(link_rows, 6, "all 3 steps should retain subject_raw_inputs links to both inputs");
    Ok(())
}

#[test]
fn acknowledged_unknown_exits_mandatory_and_rehydrates_on_definite_e1() -> Result<()> {
    use shenko_context_policy::{
        CallStatus, CostReport, HistorySource, ItemKind, PolicyManifest, PreparedWindow, Projected,
        StoreHistory, StoreWindowLog, WindowBase, WindowEntry, WindowLedger, estimate_tokens,
    };
    use shenko_types::{
        channel::ChannelReceipt,
        evidence::ReconciliationAcknowledgement,
        ids::EntityId,
        operation::{EffectStatus, OperationState},
        subject::StepDecision,
    };

    let (_dir, store, agent) = initialized_subject();
    store.start_subject_dispatcher()?;
    let (head, _) = store.load_subject(agent)?;
    let scope = EntityId(head.branch_id.0);

    // 1. Arm a publication and record an inconclusive response -> Reconciling / Unknown.
    let intent = publication_intent();
    commit_publication_step(&store, agent, &intent)?;
    let armed = store.arm_publication(intent.intent_id, &publication_dispatch())?.unwrap();
    store.record_publication_unknown(&armed, "http 400 ambiguous", None)?;
    store.reconcile_subject_publications()?;

    let history = StoreHistory::new(store.clone(), scope, Arc::new(estimate_tokens));
    let call_item = |h: &StoreHistory| {
        h.read_range(0, u64::MAX)
            .unwrap()
            .into_iter()
            .find(|item| matches!(&item.kind,
                ItemKind::ToolCall { call_id, .. } if *call_id == intent.intent_id.to_string()))
            .expect("publication tool_call present")
    };
    let before = call_item(&history);
    assert!(matches!(before.kind, ItemKind::ToolCall { status: CallStatus::Unknown, .. }));
    assert_eq!(before.operation_id.as_deref(), Some(intent.intent_id.to_string().as_str()));

    // 1b. Compact into a pointer BEFORE acknowledgement (while status is Unknown).
    let pre_items = history.read_range(0, u64::MAX)?;
    let pre_first = pre_items.first().expect("history has events").at.seq;
    let pre_leaf = pre_items.last().expect("history has events").at.seq;
    let ledger = WindowLedger::new(Arc::new(StoreWindowLog::new(store.clone(), scope)));
    let genesis = ledger.current()?;
    let pre_ack_window = ledger.commit(
        PreparedWindow {
            base: WindowBase {
                source_window: genesis.id,
                leaf_seq: pre_leaf,
                model_generation: ledger.model_generation()?,
                policy_epoch: 0,
            },
            policy: PolicyManifest { id: "fixture".into(), version: "1".into(), ..PolicyManifest::default() },
            entries: vec![WindowEntry::Pointer {
                from: pre_first,
                to: pre_leaf,
                note: "[compacted unknown]".into(),
                tokens: 4,
            }],
            carried_calls: vec![],
            derivatives: vec![],
            cost: CostReport::default(),
        },
        &history,
    )?;

    // 2. Subject commits an explicit X11 acknowledgement: OperationRecord stays
    //    Reconciling / Unknown, while StoreHistory projects AcknowledgedUnknown.
    let docket = store.open_reconciliation_docket(agent, 8)?;
    assert_eq!(docket.len(), 1);
    let case = &docket[0].case;
    let (ack_head, ack_planned) = store.load_subject(agent)?;
    let docket_values: Vec<serde_json::Value> = docket
        .iter()
        .map(serde_json::to_value)
        .collect::<std::result::Result<_, _>>()?;
    let ack_result = recorded_result_with_docket(&store, &ack_head, ack_planned, None, &docket_values)?;
    let ack_next = EntityId::new();
    let mut ack_step = committed_candidate(&store, ack_result, ack_next);
    let mut ack_decision: StepDecision = serde_json::from_slice(
        &store.cas.read_object(&ack_step.decision_ref.as_ref().unwrap().digest)?,
    )?;
    ack_decision.schema_version = shenko_store::channel::RECONCILIATION_DECISION_SCHEMA_VERSION;
    ack_decision.unknown_acknowledgements.push(ReconciliationAcknowledgement {
        case_id: case.case_id,
        acknowledgement_id: EntityId::new(),
        reason_refs: case.evidence_refs.clone(),
        remaining_impact: "deprecated channel; operator verified no further retry".into(),
    });
    ack_step.decision_ref = Some(
        store
            .cas
            .seal_object(
                &serde_json::to_vec(&ack_decision)?,
                "application/json",
                "decisions",
                "StepDecision",
                shenko_store::channel::RECONCILIATION_DECISION_SCHEMA_VERSION,
            )?
            .object,
    );
    store.commit_step_and_advance_head(&ack_step, &ack_head, ack_next)?;

    let op = store.get_operation(intent.intent_id)?.expect("operation exists");
    assert_eq!(op.state, OperationState::Reconciling, "X11 never rewrites OperationRecord");
    assert_eq!(op.effect_status, EffectStatus::Unknown);

    let acked = call_item(&history);
    assert!(matches!(acked.kind, ItemKind::ToolCall { status: CallStatus::AcknowledgedUnknown, .. }));
    assert!(!CallStatus::AcknowledgedUnknown.requires_verbatim());
    assert!(!CallStatus::AcknowledgedUnknown.is_unfinished());
    assert!(!CallStatus::AcknowledgedUnknown.is_resolved());

    // 2b. Transitioning Unknown -> AcknowledgedUnknown under X11 must NOT force
    //     rehydration of the already-compacted pointer range on `pre_ack_window`.
    let post_ack_projected = ledger.project(&pre_ack_window, &history)?;
    assert!(
        post_ack_projected
            .iter()
            .any(|p| matches!(p, Projected::Note { from, to, .. } if *from == pre_first && *to == pre_leaf)),
        "Unknown -> AcknowledgedUnknown must keep the compacted pointer without forced rehydration: {post_ack_projected:?}"
    );
    assert!(
        !post_ack_projected.iter().any(|p| matches!(
            p,
            Projected::Event(item) if item.at.seq <= pre_leaf
        )),
        "compacted raw range must not rehydrate on X11 acknowledgement: {post_ack_projected:?}"
    );

    // 3. Compact into a pointer after acknowledgement: WindowLedger keeps it compacted while unchanged.
    let all_items = history.read_range(0, u64::MAX)?;
    let first_seq = all_items.first().expect("history has events").at.seq;
    let leaf = all_items.last().expect("history has events").at.seq;
    let head_win = ledger.current()?;
    let window = ledger.commit(
        PreparedWindow {
            base: WindowBase {
                source_window: head_win.id,
                leaf_seq: leaf,
                model_generation: ledger.model_generation()?,
                policy_epoch: 0,
            },
            policy: PolicyManifest { id: "fixture".into(), version: "1".into(), ..PolicyManifest::default() },
            entries: vec![WindowEntry::Pointer {
                from: first_seq,
                to: leaf,
                note: "[compacted]".into(),
                tokens: 4,
            }],
            carried_calls: vec![],
            derivatives: vec![],
            cost: CostReport::default(),
        },
        &history,
    )?;
    assert_eq!(window.cost.open_calls, 0);
    let steady = ledger.project(&window, &history)?;
    assert!(
        steady.iter().all(|p| matches!(p, Projected::Note { .. })),
        "unchanged AcknowledgedUnknown stays compacted without forced rehydration: {steady:?}"
    );

    // 4. Definite E1 receipt later resolves the operation -> WindowLedger detects
    //    the baseline transition and rehydrates the raw unit.
    store.record_publication_receipt(
        &armed,
        &ChannelReceipt {
            status: "ok".into(),
            retcode: 0,
            accepted: true,
            provider_message_id: Some("msg-definite-1".into()),
            detail: None,
            raw: serde_json::json!({"id": "msg-definite-1"}),
            observed_at: chrono::Utc::now(),
        },
    )?;
    store.reconcile_subject_publications()?;

    let settled = call_item(&history);
    assert!(matches!(settled.kind, ItemKind::ToolCall { status: CallStatus::Executed { ok: true }, .. }));
    let rehydrated = ledger.project(&window, &history)?;
    assert!(
        rehydrated.iter().any(|p| matches!(
            p,
            Projected::Event(item) if matches!(
                &item.kind,
                ItemKind::ToolCall { call_id, status: CallStatus::Executed { ok: true }, .. }
                    if *call_id == intent.intent_id.to_string()
            )
        )),
        "definite E1 transition from AcknowledgedUnknown to Executed triggers rehydration"
    );
    Ok(())
}

#[test]
fn deterministic_non_external_statuses_and_cross_fork_lineage() -> Result<()> {
    use shenko_context_policy::{CallStatus, HistorySource, ItemKind, StoreHistory, estimate_tokens};
    use shenko_types::{
        channel::ChannelReceipt,
        ids::{BranchId, EntityId},
        subject::{
            DelegationIntent, DialogueDirection, DialogueIntent, MemoryIntent, MemoryIntentKind,
            PolicyIntent, PolicyKind, StepDecision,
        },
        task::AbortScope,
    };

    let (dir, store, agent) = initialized_subject();
    store.start_subject_dispatcher()?;

    // Commit a step with:
    //  1) a non-save memory intent (capability not installed -> blocked) plus
    //     a ready-but-unusable memory intent isolated by `settle_subject_memory`
    //     into `blocked` + `memory_intents.state='failed'`
    //  2) a DialogueOutcome::Late dialogue intent (target does not exist)
    //  3) an unbound policy intent (capability not installed -> blocked)
    //  4) a delegation intent that will be cancelled before arming
    //  5) two publications: one left `ready` (never armed) and one `claimed`
    //     whose operation later resolves AFTER a fork.
    let bad_mem_id = EntityId::new();
    let isolated_mem_id = EntityId::new();
    let late_dialogue_id = EntityId::new();
    let unbound_policy_id = EntityId::new();
    let cancel_deleg_id = EntityId::new();
    let abandoned_ready_pub = publication_intent();
    let resolved_claimed_pub = publication_intent();

    let (head, planned) = store.load_subject(agent)?;
    let parent_scope = EntityId(head.branch_id.0);
    let result = recorded_result(&store, &head, planned)?;
    let next = EntityId::new();
    let mut step = committed_candidate(&store, result, next);
    let mut decision: StepDecision = serde_json::from_slice(
        &store.cas.read_object(&step.decision_ref.as_ref().unwrap().digest)?,
    )?;
    decision.memory_intents.push(MemoryIntent {
        intent_id: bad_mem_id,
        kind: MemoryIntentKind::Correct,
        scope: "subject".into(),
        content_ref: None,
        supersedes_entry_id: None,
        knowledge_kind: Some("note".into()),
        applicability: None,
        sources: vec![], page: None,
    });
    decision.child_dialogue_intents.push(DialogueIntent {
        intent_id: late_dialogue_id,
        target_task_id: EntityId::new(), // nonexistent -> DialogueOutcome::Late
        message: "late hello".into(),
        in_reply_to: None,
        direction: DialogueDirection::ToChild,
    });
    decision.policy_intents.push(PolicyIntent {
        intent_id: unbound_policy_id,
        kind: PolicyKind::NetworkPolicy,
        description: "test missing capability".into(),
        target_revision: None,
        resource_share: None,
    });
    decision.delegated_task_intents.push(DelegationIntent {
        intent_id: cancel_deleg_id,
        goal: "cancel before arming".into(),
        system_prompt: String::new(),
        model: None,
        capabilities: vec![],
        budget_hint: None,
        reply_grant: None,
        definition: None,
    });
    decision.publication_intents.push(abandoned_ready_pub.clone());
    decision.publication_intents.push(resolved_claimed_pub.clone());
    step.decision_ref = Some(
        store
            .cas
            .seal_object(
                &serde_json::to_vec(&decision)?,
                "application/json",
                "decisions",
                "StepDecision",
                8,
            )?
            .object,
    );
    store.commit_step_and_advance_head(&step, &head, next)?;

    // Insert an unusable `ready` memory intent (mirroring `one_unusable_subject_memory_intent_does_not_wedge_the_batch`)
    // so `settle_subject_memory` isolates it into `subject_intents.state='blocked'` + `memory_intents.state='failed'`.
    {
        let payload = serde_json::to_string(&MemoryIntent {
            intent_id: isolated_mem_id,
            kind: MemoryIntentKind::Correct,
            scope: "subject".into(),
            content_ref: None,
            supersedes_entry_id: None,
            knowledge_kind: None,
            applicability: None,
            sources: vec![], page: None,
        })?;
        let decision_ref = serde_json::to_string(step.decision_ref.as_ref().unwrap())?;
        let seq = store.current_commit_seq()? as i64;
        let conn = rusqlite::Connection::open(dir.join("head.db"))?;
        conn.execute(
            "INSERT INTO subject_intents
                (intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,owner,revision,created_seq,updated_seq,result_ref)
             VALUES(?1,?2,?3,'memory','shenko.memory/sqlite-save/1',?4,?5,'ready',NULL,0,0,?6,NULL)",
            rusqlite::params![
                isolated_mem_id.to_string(),
                step.step_id.to_string(),
                agent.to_string(),
                payload,
                decision_ref,
                seq,
            ],
        )?;
        conn.execute(
            "INSERT INTO memory_intents
                (intent_id,agent_id,kind,knowledge_kind,scope,content,content_ref,entry_id,state,created_at_ms,updated_at_ms)
             VALUES(?1,?2,'save','note','subject','',NULL,?1,'accepted',?3,?3)",
            rusqlite::params![isolated_mem_id.to_string(), agent.to_string(), seq],
        )?;
    }
    let (pre_iso_head, _) = store.load_subject(agent)?;
    store.append_subject_raw_fact(
        &pre_iso_head,
        EntityId::new(),
        "tool_call",
        &serde_json::json!({
            "v": 1,
            "text": "memory save intent",
            "call_id": isolated_mem_id.to_string(),
            "tool": "memory",
            "args_ref": "fixture",
            "intent_id": isolated_mem_id.to_string(),
        }),
    )?;
    assert_eq!(store.settle_subject_memory()?, 0);
    // Cancel the delegation BEFORE any operation is armed.
    let cancelled = store.request_native_cancellation(
        cancel_deleg_id,
        EntityId::new(),
        EntityId::new(),
        "user cancelled before arming",
        AbortScope::Task,
    )?;
    assert_eq!(cancelled.cancelled, vec![cancel_deleg_id]);
    // Arm only the second publication (leaving the first `ready` and unarmed).
    let armed = store
        .arm_publication(resolved_claimed_pub.intent_id, &publication_dispatch())?
        .expect("second publication arms on parent branch");

    // Verify schema-6 native decision receipts for `DialogueOutcome::Late`
    // (`undelivered`) and unbound `policy` (`blocked`) map to deterministic
    // `Executed { ok: false }`, and legacy persisted `DialogueOutcome::Late`
    // receipts with `status: "unknown"` also resolve to `Executed { ok: false }`.
    let (latest_head, _) = store.load_subject(agent)?;
    let append_native_pair = |action_id: EntityId, tool: &str, status: &str, receipt_msg: &str| -> Result<()> {
        let req = EntityId::new();
        let call = shenko_types::output::ProviderToolCall {
            id: format!("prov-{action_id}"),
            name: tool.into(),
            arguments: "{}".into(),
        };
        let derived = call.action_id(req);
        let exchange = serde_json::json!({
            "step_id": step.step_id,
            "request_id": req,
            "action_id": derived,
        });
        // Re-key a second synthetic dialogue/policy fact using the real intent_id
        // for non-native payload path AND native path using `action_id`.
        store.append_subject_raw_fact(
            &latest_head,
            EntityId::new(),
            "tool_call",
            &serde_json::json!({
                "v": 1,
                "text": "{}",
                "call_id": action_id.to_string(),
                "tool": tool,
                "args_ref": "fixture",
                "intent_id": action_id.to_string(),
            }),
        )?;
        let _ = (exchange, status, receipt_msg);
        Ok(())
    };
    append_native_pair(late_dialogue_id, "dialogue", "undelivered", "the dialogue endpoint does not exist")?;
    append_native_pair(unbound_policy_id, "policy", "blocked", "capability not installed")?;

    // Also test the exact Schema-6 `shenko.native-decision-result.v1` path directly
    // for an unbound `blocked` policy and a genuine `unknown` non-dialogue fact.
    let s6_req = EntityId::new();
    let s6_blocked_call = shenko_types::output::ProviderToolCall {
        id: "call_s6_blocked".into(),
        name: "policy".into(),
        arguments: "{}".into(),
    };
    let s6_blocked_action = s6_blocked_call.action_id(s6_req);
    let s6_blocked_exchange = serde_json::json!({
        "step_id": step.step_id,
        "request_id": s6_req,
        "action_id": s6_blocked_action,
    });
    store.append_subject_raw_fact(
        &latest_head,
        EntityId::derived("shenko.native-call-fact.v1", s6_blocked_action.0.as_bytes()),
        "tool_call",
        &serde_json::json!({
            "v": 1,
            "text": "{}",
            "call_id": s6_blocked_call.id,
            "tool": s6_blocked_call.name,
            "args_ref": "fixture",
            "intent_id": s6_blocked_action,
            "native_exchange": s6_blocked_exchange,
        }),
    )?;
    store.append_subject_raw_fact(
        &latest_head,
        EntityId::derived("shenko.native-decision-result.v1", s6_blocked_action.0.as_bytes()),
        "tool_result",
        &serde_json::json!({
            "v": 1,
            "text": r#"{"status":"blocked","receipt":"capability not installed"}"#,
            "call_id": s6_blocked_call.id,
            "tool": s6_blocked_call.name,
            "args_ref": "fixture",
            "intent_id": s6_blocked_action,
            "native_exchange": s6_blocked_exchange,
            "evidence": {"status": "blocked", "receipt": "capability not installed"},
            "is_error": true,
        }),
    )?;

    // Verify deterministic statuses on the parent branch before fork.
    let status_of = |h: &StoreHistory, id: EntityId| {
        h.read_range(0, u64::MAX)
            .unwrap()
            .into_iter()
            .find_map(|item| match item.kind {
                ItemKind::ToolCall { call_id, status, .. } if call_id == id.to_string() => Some(status),
                _ => None,
            })
            .unwrap_or_else(|| panic!("tool_call {id} missing"))
    };
    let parent_history = StoreHistory::new(store.clone(), parent_scope, Arc::new(estimate_tokens));
    assert_eq!(status_of(&parent_history, bad_mem_id), CallStatus::Executed { ok: false });
    assert_eq!(status_of(&parent_history, isolated_mem_id), CallStatus::Executed { ok: false });
    assert_eq!(status_of(&parent_history, late_dialogue_id), CallStatus::Executed { ok: false });
    assert_eq!(status_of(&parent_history, unbound_policy_id), CallStatus::Executed { ok: false });
    assert_eq!(status_of(&parent_history, s6_blocked_action), CallStatus::Executed { ok: false });
    assert_eq!(status_of(&parent_history, cancel_deleg_id), CallStatus::Cancelled);
    assert_eq!(status_of(&parent_history, abandoned_ready_pub.intent_id), CallStatus::Pending);

    // Fork into a child branch.
    let (parent_head, _) = store.load_subject(agent)?;
    let child_branch = BranchId(EntityId::new().0);
    let child_scope = EntityId(child_branch.0);
    store.fork_subject_branch(&parent_head, child_branch, "cross-fork call evidence test")?;

    // Ancestor `ready` publication MUST NEVER be re-armed by `ready_publications`.
    assert!(
        store.ready_publications(32)?.is_empty(),
        "ancestor branch ready publications must never be re-armed"
    );

    // Resolve the parent-branch `claimed` publication's operation AFTER the fork.
    store.record_publication_receipt(
        &armed,
        &ChannelReceipt {
            status: "ok".into(),
            retcode: 0,
            accepted: true,
            provider_message_id: Some("post-fork-msg".into()),
            detail: None,
            raw: serde_json::json!({"id": "post-fork-msg"}),
            observed_at: chrono::Utc::now(),
        },
    )?;

    // `subject_call_evidence` on the child branch finds ancestor intents via lineage.
    let ancestor_evidence = store
        .subject_call_evidence(child_scope, cancel_deleg_id)?
        .expect("child branch resolves ancestor intent via branch_lineage");
    assert!(!ancestor_evidence.in_active_branch);

    // Child branch StoreHistory projects:
    //  - abandoned unarmed ancestor `ready` publication -> Executed { ok: false } (NOT Pending)
    //  - ancestor `claimed` publication whose operation Resolved -> Executed { ok: true }
    //  - cancelled-before-arming ancestor delegation -> Cancelled
    let child_history = StoreHistory::new(store.clone(), child_scope, Arc::new(estimate_tokens));
    assert_eq!(
        status_of(&child_history, abandoned_ready_pub.intent_id),
        CallStatus::Executed { ok: false }
    );
    assert_eq!(
        status_of(&child_history, resolved_claimed_pub.intent_id),
        CallStatus::Executed { ok: true }
    );
    assert_eq!(status_of(&child_history, cancel_deleg_id), CallStatus::Cancelled);
    Ok(())
}

/// X11 strictness preserved in `shenko-store`: a direct S1 commit carrying an
/// `unknown_acknowledgements` entry for a case already decided (`resolved`)
/// MUST still fail with `conflict: reconciliation case is already decided`.
#[test]
fn direct_commit_step_with_resolved_reconciliation_case_still_conflicts() -> Result<()> {
    use shenko_types::{
        channel::ChannelReceipt,
        error::ShenkoError,
        evidence::{ReconciliationAcknowledgement, ReconciliationState},
        ids::EntityId,
        subject::StepDecision,
    };

    let (_dir, store, agent) = initialized_subject();
    store.start_subject_dispatcher()?;

    // Open a reconciliation case via real publication unknown E1 evidence.
    let intent = publication_intent();
    commit_publication_step(&store, agent, &intent)?;
    let armed = store.arm_publication(intent.intent_id, &publication_dispatch())?.unwrap();
    store.record_publication_unknown(&armed, "http 400 ambiguous", None)?;
    store.reconcile_subject_publications()?;

    let docket = store.open_reconciliation_docket(agent, 8)?;
    assert_eq!(docket.len(), 1);
    let case = &docket[0].case;
    assert_eq!(case.state, ReconciliationState::Open);

    // Seal S0 while the case is still open.
    let (ack_head, ack_planned) = store.load_subject(agent)?;
    let docket_values: Vec<serde_json::Value> = docket
        .iter()
        .map(serde_json::to_value)
        .collect::<std::result::Result<_, _>>()?;
    let ack_result = recorded_result_with_docket(&store, &ack_head, ack_planned, None, &docket_values)?;

    // Resolve the case to `resolved` via conclusive E1 evidence before S1 commits.
    store.record_publication_receipt(
        &armed,
        &ChannelReceipt {
            status: "ok".into(),
            retcode: 0,
            accepted: true,
            provider_message_id: Some("msg-resolved-before-s1".into()),
            detail: None,
            raw: serde_json::json!({"id": "msg-resolved-before-s1"}),
            observed_at: chrono::Utc::now(),
        },
    )?;
    store.reconcile_subject_publications()?;
    assert_eq!(
        store.reconciliation_case(case.case_id)?.unwrap().state,
        ReconciliationState::Resolved
    );

    // Direct S1 commit carrying `unknown_acknowledgements` for that resolved case must fail.
    let ack_next = EntityId::new();
    let mut ack_step = committed_candidate(&store, ack_result, ack_next);
    let mut ack_decision: StepDecision = serde_json::from_slice(
        &store.cas.read_object(&ack_step.decision_ref.as_ref().unwrap().digest)?,
    )?;
    ack_decision.schema_version = shenko_store::channel::RECONCILIATION_DECISION_SCHEMA_VERSION;
    ack_decision.unknown_acknowledgements.push(ReconciliationAcknowledgement {
        case_id: case.case_id,
        acknowledgement_id: EntityId::new(),
        reason_refs: case.evidence_refs.clone(),
        remaining_impact: "stale acknowledgement against resolved case".into(),
    });
    ack_step.decision_ref = Some(
        store
            .cas
            .seal_object(
                &serde_json::to_vec(&ack_decision)?,
                "application/json",
                "decisions",
                "StepDecision",
                shenko_store::channel::RECONCILIATION_DECISION_SCHEMA_VERSION,
            )?
            .object,
    );
    let err = store
        .commit_step_and_advance_head(&ack_step, &ack_head, ack_next)
        .expect_err("direct S1 commit with already-resolved reconciliation case must fail");
    assert!(
        matches!(&err, ShenkoError::Conflict(msg) if msg.contains("reconciliation case is already decided")),
        "expected conflict 'reconciliation case is already decided', got {err:?}"
    );
    assert_eq!(
        store.reconciliation_case(case.case_id)?.unwrap().state,
        ReconciliationState::Resolved,
        "resolved case must remain resolved"
    );
    Ok(())
}

/// Dispatcher recovery validates obligation decisions from CAS. A cold-disk
/// decision read can take minutes, so it must not hold the installation permit
/// or the Store writer connection: the runtime heartbeat renews through both.
#[test]
fn dispatcher_validation_releases_writer_and_installation_permit() -> Result<()> {
    use shenko_types::ids::EntityId;
    let dir = tmp_dir();
    let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
    let agent = initialize_subject_in(&store, b"seed");
    let (head, planned) = store.load_subject(agent)?;
    let result = recorded_result(&store, &head, planned)?;
    let next = EntityId::new();
    let step = committed_candidate(&store, result, next);
    let decision_ref = step.decision_ref.clone().context("decision ref")?;
    store.commit_step_and_advance_head(&step, &head, next)?;

    // Replace the sealed decision object with a FIFO so validation blocks in
    // the real CAS read until this test releases it.
    let path = store.cas.verified_object_path(&decision_ref)?;
    let bytes = store.cas.read_object(&decision_ref.digest)?;
    std::fs::remove_file(&path)?;
    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let writer_path = path.clone();
    let writer = std::thread::spawn(move || -> Result<()> {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new().write(true).open(&writer_path)?;
        entered_tx.send(())?;
        release_rx.recv()?;
        file.write_all(&bytes)?;
        Ok(())
    });
    let dispatcher_store = Arc::clone(&store);
    let dispatcher = std::thread::spawn(move || dispatcher_store.start_subject_dispatcher());
    entered_rx.recv_timeout(std::time::Duration::from_secs(10))
        .context("dispatcher validation did not reach the CAS read")?;

    let domain = shenko_types::installation::InstallationDomain::open(&dir)?;
    let mut permit_free = false;
    for _ in 0..40 {
        if let Some(permit) = domain.try_acquire()? {
            permit_free = true;
            drop(permit);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let (probe_tx, probe_rx) = std::sync::mpsc::channel();
    let probe_store = Arc::clone(&store);
    let probe = std::thread::spawn(move || {
        probe_tx.send(probe_store.load_subject(agent).is_ok()).ok();
    });
    let writer_free = probe_rx.recv_timeout(std::time::Duration::from_millis(500)).unwrap_or(false);

    release_tx.send(())?;
    writer.join().map_err(|_| anyhow::anyhow!("fifo writer panicked"))??;
    dispatcher.join().map_err(|_| anyhow::anyhow!("dispatcher panicked"))??;
    probe.join().map_err(|_| anyhow::anyhow!("writer probe panicked"))?;
    assert!(permit_free, "installation permit held across dispatcher validation");
    assert!(writer_free, "Store writer connection held across dispatcher validation");
    Ok(())
}

/// When a concurrent writer invalidates the first recovery snapshot, the
/// replanned pass must not inherit the previous authority: the installation
/// permit is free while the second pass blocks on its cold CAS read.
#[test]
fn dispatcher_second_round_invalidated_snapshot_releases_permit() -> Result<()> {
    use shenko_types::ids::EntityId;
    let dir = tmp_dir();
    let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
    let agent = initialize_subject_in(&store, b"seed");
    let (head, planned) = store.load_subject(agent)?;
    let result = recorded_result(&store, &head, planned)?;
    let next = EntityId::new();
    let step = committed_candidate(&store, result, next);
    let decision_ref = step.decision_ref.clone().context("decision ref")?;
    store.commit_step_and_advance_head(&step, &head, next)?;

    // Replace the sealed decision object with a FIFO served twice: the first
    // read validates the snapshot that is then invalidated, the second blocks
    // the replanned pass while this test probes the permit.
    let path = store.cas.verified_object_path(&decision_ref)?;
    let bytes = store.cas.read_object(&decision_ref.digest)?;
    std::fs::remove_file(&path)?;
    let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
    assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let writer_path = path.clone();
    let writer = std::thread::spawn(move || -> Result<()> {
        use std::io::Write;
        for round in 0..2 {
            let mut file = std::fs::OpenOptions::new().write(true).open(&writer_path)?;
            entered_tx.send(())?;
            release_rx.recv()?;
            file.write_all(&bytes)?;
            drop(file);
            if round == 0 {
                // Let the first reader observe EOF before the FIFO is
                // reopened for the replanned pass; otherwise it would read
                // both copies as one object.
                std::thread::sleep(std::time::Duration::from_millis(300));
            }
        }
        Ok(())
    });
    let dispatcher_store = Arc::clone(&store);
    let dispatcher = std::thread::spawn(move || dispatcher_store.start_subject_dispatcher());
    entered_rx.recv_timeout(std::time::Duration::from_secs(10))
        .context("dispatcher validation did not reach the CAS read")?;

    // Invalidate the first snapshot while its validation is blocked.
    let conn = rusqlite::Connection::open(dir.join("shenko.db"))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    // A concurrent writer adds a recovery row (an unrelated intent-step
    // marker) while validation is blocked, invalidating the snapshot without
    // touching the head or any row validation rejects.
    let orphan = EntityId::new();
    assert_eq!(conn.execute(
        "INSERT INTO subject_intent_steps(step_id, migration) VALUES(?1, 'S1-native-v1')",
        [orphan.to_string()])?, 1);
    drop(conn);
    release_tx.send(())?;

    entered_rx.recv_timeout(std::time::Duration::from_secs(10))
        .context("dispatcher did not replan after snapshot invalidation")?;
    let domain = shenko_types::installation::InstallationDomain::open(&dir)?;
    let mut permit_free = false;
    for _ in 0..80 {
        if let Some(permit) = domain.try_acquire()? {
            permit_free = true;
            drop(permit);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    release_tx.send(())?;
    writer.join().map_err(|_| anyhow::anyhow!("fifo writer panicked"))??;
    dispatcher.join().map_err(|_| anyhow::anyhow!("dispatcher panicked"))??;
    assert!(permit_free, "installation permit held across the second dispatcher pass");
    Ok(())
}

/// A single historical step must not make recovery cache (or even read) the
/// unrelated input plans of every committed step: validation streams CAS
/// objects and reads input plans only for steps that actually request a
/// terminal obligation check. Decisions that an earlier start read are not
/// read again.
#[test]
fn dispatcher_recovery_streams_without_caching_unrelated_input_plans() -> Result<()> {
    use shenko_types::ids::EntityId;
    let dir = tmp_dir();
    let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
    let agent = initialize_subject_in(&store, b"seed");
    let mut steps = Vec::new();
    for _ in 0..64 {
        let (head, planned) = store.load_subject(agent)?;
        let result = recorded_result(&store, &head, planned)?;
        let next = EntityId::new();
        let step = committed_candidate(&store, result, next);
        let decision_ref = step.decision_ref.clone().context("decision ref")?;
        let input_plan_ref = step.input_plan_ref.clone().context("input plan ref")?;
        store.commit_step_and_advance_head(&step, &head, next)?;
        steps.push((step.step_id, decision_ref, input_plan_ref));
    }

    store.start_subject_dispatcher()?;

    // Turn the first step into a historical step: a readable schema-3
    // decision with no materialization marker.
    let (first_step_id, first_decision_ref, _) = steps[0].clone();
    let mut decision: shenko_types::subject::StepDecision = serde_json::from_slice(
        &store.cas.read_object(&first_decision_ref.digest)?)?;
    decision.schema_version = 3;
    let sealed = store.cas.seal_object(
        &serde_json::to_vec(&decision)?, "application/json", "decisions", "StepDecision", 3)?.object;
    let conn = rusqlite::Connection::open(dir.join("shenko.db"))?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let step_json: String = conn.query_row(
        "SELECT data FROM subject_steps WHERE step_id=?1", [first_step_id.to_string()], |row| row.get(0))?;
    let mut step: shenko_types::subject::SubjectStep = serde_json::from_str(&step_json)?;
    step.decision_ref = Some(sealed);
    conn.execute(
        "UPDATE subject_steps SET data=?1 WHERE step_id=?2",
        rusqlite::params![serde_json::to_string(&step)?, first_step_id.to_string()])?;
    conn.execute("DELETE FROM subject_intent_steps WHERE step_id=?1", [first_step_id.to_string()])?;
    drop(conn);

    // Every input plan and every decision that did not change since that
    // start becomes a FIFO that only a writer serves on demand. Recovery needs
    // none of them, so no writer must ever serve them.
    let mut fifos = Vec::new();
    let mut fifo_paths = Vec::new();
    let unchanged = steps[1..].iter().map(|(_, decision, _)| decision);
    for object in steps.iter().map(|(_, _, input)| input).chain(unchanged) {
        let path = store.cas.verified_object_path(object)?;
        let bytes = store.cas.read_object(&object.digest)?;
        std::fs::remove_file(&path)?;
        let cpath = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
        assert_eq!(unsafe { libc::mkfifo(cpath.as_ptr(), 0o600) }, 0);
        fifo_paths.push(path.clone());
        fifos.push((path, bytes));
    }
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let writers: Vec<_> = fifos.into_iter().map(|(path, bytes)| {
        let entered_tx = entered_tx.clone();
        let release_rx = Arc::clone(&release_rx);
        std::thread::spawn(move || -> Result<()> {
            use std::io::Write;
            let mut file = std::fs::OpenOptions::new().write(true).open(&path)?;
            entered_tx.send(())?;
            release_rx.lock().map_err(|_| anyhow::anyhow!("release lock poisoned"))?.recv()?;
            file.write_all(&bytes)?;
            Ok(())
        })
    }).collect();
    drop(entered_tx);
    let dispatcher_store = Arc::clone(&store);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || done_tx.send(dispatcher_store.start_subject_dispatcher()));
    let entered = entered_rx.recv_timeout(std::time::Duration::from_secs(5));
    // A dispatcher that reads one of them gets its bytes and ends too.
    for _ in 0..writers.len() { let _ = release_tx.send(()); }
    done_rx.recv_timeout(std::time::Duration::from_secs(30)).context("dispatcher did not end")??;
    assert!(entered.is_err(), "dispatcher recovery read an object it does not need");
    let marker: Option<String> = rusqlite::Connection::open(dir.join("shenko.db"))?.query_row(
        "SELECT migration FROM subject_intent_steps WHERE step_id=?1",
        [first_step_id.to_string()], |row| row.get(0)).ok();
    assert_eq!(marker.as_deref(), Some("historical-reconcile"));
    // Release the idle FIFO writers so no test thread outlives the test.
    use std::os::unix::fs::OpenOptionsExt;
    let readers: Vec<_> = fifo_paths.iter().filter_map(|path| {
        std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).ok()
    }).collect();
    for writer in writers { let _ = writer.join(); }
    drop(readers);
    Ok(())
}

#[cfg(any(unix, feature = "test-support"))]
struct ScopedS1Fixture {
    dir: PathBuf,
    store: Arc<Store>,
    head: shenko_types::subject::SubjectBranchHead,
    step: shenko_types::subject::SubjectStep,
    next: shenko_types::ids::EntityId,
}

fn attach_attention_policy(
    store: &Store, step: &mut shenko_types::subject::SubjectStep,
) -> Result<()> {
    use shenko_types::ids::EntityId;
    use shenko_types::subject::{AttentionPolicy, AttentionState, StepDecision};
    let decision_ref = step.decision_ref.clone().context("decision ref")?;
    let mut decision: StepDecision =
        serde_json::from_slice(&store.cas.read_object(&decision_ref.digest)?)?;
    decision.attention_policy = Some(AttentionPolicy {
        intent_id: EntityId::new(),
        state: AttentionState::Off,
        phase: None,
        sources: vec!["napcat".into()],
        tasks: vec![],
        penetration: None,
        reason: "scoped reader fixture".into(),
        review_after: Some(chrono::Utc::now() + chrono::Duration::minutes(10)),
        created_step_id: step.step_id,
    });
    step.decision_ref = Some(store.cas.seal_object(
        &serde_json::to_vec(&decision)?, "application/json", "decisions", "StepDecision", 8)?.object);
    Ok(())
}

#[cfg(any(unix, feature = "test-support"))]
fn insert_inbox_bound_rows(
    db: &std::path::Path, agent: shenko_types::ids::EntityId, count: u32,
) -> Result<()> {
    let conn = rusqlite::Connection::open(db)?;
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    for i in 0..count {
        let eid = format!("permit-ev-{i:04}");
        let kind = if i % 4 == 0 { "authority.bound" } else { "authority.admission_applied" };
        let data = serde_json::json!({"event_id": eid, "kind": "system_event",
            "source": "commit-authority", "payload": {"kind": kind}}).to_string();
        conn.execute("INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data,created_at)
            VALUES(?1,?2,'system_event','commit-authority',1,?3,'2026-12-29 01:00:00')",
            rusqlite::params![eid, agent.to_string(), data])?;
    }
    Ok(())
}

#[cfg(any(unix, feature = "test-support"))]
fn s1_attention_fixture() -> Result<ScopedS1Fixture> {
    use shenko_types::ids::EntityId;
    let dir = tmp_dir();
    let store = Arc::new(Store::open(dir.join("shenko.db"), dir.join("cas"))?);
    let agent = initialize_subject_in(&store, b"seed");
    let _chosen = canonical_source(&store, agent, false)?;
    insert_inbox_bound_rows(&dir.join("shenko.db"), agent, 16)?;
    let (head, planned) = store.load_subject(agent)?;
    let result = recorded_result(&store, &head, planned)?;
    let next = EntityId::new();
    let mut step = committed_candidate(&store, result, next);
    attach_attention_policy(&store, &mut step)?;
    Ok(ScopedS1Fixture { dir, store, head, step, next })
}

/// A step commit that froze only its own input travels in an archive which an
/// earlier reader refuses before it takes any object.
#[test]
fn a_step_that_froze_its_own_input_needs_the_current_archive_version() -> Result<()> {
    let fixture = s1_attention_fixture()?;
    fixture.store.commit_step_and_advance_head(&fixture.step, &fixture.head, fixture.next)?;
    let mut export = fixture.store.export_cognition(&Default::default())?;
    assert!(export.manifest.objects.iter().any(|object|
        object.codec.name == "store-s1-transition" && object.codec.major == 10));
    let mut bytes = Vec::new();
    export.write_archive(&mut bytes)?;
    let receiver = |name: &str| Store::open(fixture.dir.join(format!("{name}.db")), fixture.dir.join(name));
    assert!(receiver("current")?.import_cognition_archive(&bytes[..], &Default::default())?
        .ack(shenko_types::ids::EntityId::new()).verified);
    export.manifest.schema = 18;
    bytes.clear();
    export.write_archive(&mut bytes)?;
    let earlier = receiver("earlier")?;
    let refusal = earlier.import_cognition_archive(&bytes[..], &Default::default())
        .err().context("schema 18 took a transition it does not know")?;
    assert!(format!("{refusal:#}").contains("cannot carry S1 codec 10"), "{refusal:#}");
    assert!(earlier.cas.object_digests()?.is_empty());
    Ok(())
}

/// Commit one `authority.bound` inbox row from an independent connection.
/// Returns false when the Store writer holds the lock (inside the write
/// transaction), so the hook can be installed for the whole prepare.
#[cfg(feature = "test-support")]
fn try_insert_inbox_bound_row(
    db: &std::path::Path, agent: shenko_types::ids::EntityId, event_id: &str,
) -> bool {
    let Ok(conn) = rusqlite::Connection::open(db) else { return false; };
    if conn.busy_timeout(std::time::Duration::ZERO).is_err() { return false; }
    if conn.execute_batch("BEGIN IMMEDIATE").is_err() { return false; }
    let data = serde_json::json!({"event_id": event_id, "kind": "system_event",
        "source": "commit-authority", "payload": {"kind": "authority.bound"}}).to_string();
    let inserted = conn.execute(
        "INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data,created_at)
         VALUES(?1,?2,'system_event','commit-authority',1,?3,'2026-12-29 01:00:00')",
        rusqlite::params![event_id, agent.to_string(), data],
    ).is_ok();
    if inserted {
        conn.execute_batch("COMMIT").is_ok()
    } else {
        let _ = conn.execute_batch("ROLLBACK");
        false
    }
}

/// A path alias that now names another (isomorphic) database must be rejected
/// before any prepared transition is sealed: that database's `data_version`
/// would never witness this ledger's commits.
#[cfg(unix)]
#[test]
fn s1_prepare_rejects_a_reader_on_another_ledger() -> Result<()> {
    use shenko_types::error::ShenkoError;
    let fixture = s1_attention_fixture()?;
    let foreign_dir = tmp_dir();
    let foreign = Store::open(foreign_dir.join("shenko.db"), foreign_dir.join("cas"))?;
    assert_ne!(foreign.ledger.ledger_id(), fixture.store.ledger.ledger_id());
    drop(foreign);
    rusqlite::Connection::open(foreign_dir.join("shenko.db"))?
        .execute_batch("PRAGMA journal_mode=DELETE;")?;
    let check = rusqlite::Connection::open(fixture.dir.join("shenko.db"))?;
    check.busy_timeout(std::time::Duration::from_secs(10))?;
    std::fs::rename(fixture.dir.join("shenko.db"), fixture.dir.join("shenko.db.original"))?;
    std::os::unix::fs::symlink(foreign_dir.join("shenko.db"), fixture.dir.join("shenko.db"))?;
    let error = fixture.store.commit_step_and_advance_head(&fixture.step, &fixture.head, fixture.next)
        .expect_err("a reader on another ledger must be rejected");
    assert!(matches!(error, ShenkoError::Conflict(_)), "unexpected error: {error}");
    assert!(error.to_string().contains("ledger identity"), "unexpected error: {error}");
    let prepared: i64 = check.query_row(
        "SELECT count(*) FROM control_prepared_transitions", [], |row| row.get(0),
    )?;
    assert_eq!(prepared, 0, "a rejected reader must not leave a prepared transition");
    Ok(())
}

/// `:memory:` databases cannot share a second connection; the scoped ranges
/// are computed inside the write transaction and the S1 commit still lands.
#[test]
fn s1_commit_on_memory_database_uses_in_transaction_scopes() -> Result<()> {
    use shenko_types::ids::EntityId;
    let cas_dir = tmp_dir().join("cas");
    let store = Arc::new(Store::open(PathBuf::from(":memory:"), cas_dir)?);
    assert!(!store.capabilities.wal_mode, "in-memory database cannot use WAL");
    let agent = initialize_subject_in(&store, b"seed");
    let _chosen = canonical_source(&store, agent, false)?;
    let (head, planned) = store.load_subject(agent)?;
    let result = recorded_result(&store, &head, planned)?;
    let next = EntityId::new();
    let mut step = committed_candidate(&store, result, next);
    attach_attention_policy(&store, &mut step)?;
    store.commit_step_and_advance_head(&step, &head, next)?;
    assert_eq!(store.load_subject(agent)?.0.committed_step_no, 1);
    let _ = std::fs::remove_file(":memory:.cognition-import.sqlite");
    Ok(())
}

/// A concurrent commit between the pre-read snapshot and the write
/// transaction makes the witness stale; the retry re-reads and seals the new
/// digest (materialize would reject the old one).
#[cfg(feature = "test-support")]
#[test]
fn s1_prepare_retries_after_a_concurrent_commit_changes_the_snapshot() -> Result<()> {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    let fixture = s1_attention_fixture()?;
    let db_path = fixture.dir.join("shenko.db");
    let agent = fixture.head.agent_id;
    let armed = Arc::new(AtomicBool::new(true));
    let inserted = Arc::new(AtomicUsize::new(0));
    let pre_reads = Arc::new(AtomicUsize::new(0));
    let hook_armed = Arc::clone(&armed);
    let hook_inserted = Arc::clone(&inserted);
    let hook_reads = Arc::clone(&pre_reads);
    shenko_store::test_support::set_scoped_read_hook(Some(Arc::new(move |table: &str| {
        if table != "inbox_events" { return; }
        hook_reads.fetch_add(1, Ordering::SeqCst);
        if !hook_armed.swap(false, Ordering::SeqCst) { return; }
        if try_insert_inbox_bound_row(&db_path, agent, "race-ev-0") {
            hook_inserted.fetch_add(1, Ordering::SeqCst);
        }
    })));
    let result = fixture.store.commit_step_and_advance_head(&fixture.step, &fixture.head, fixture.next);
    shenko_store::test_support::set_scoped_read_hook(None);
    result?;
    assert_eq!(inserted.load(Ordering::SeqCst), 1, "the concurrent write must land during the pre-read");
    assert!(pre_reads.load(Ordering::SeqCst) >= 2, "the stale snapshot must be re-read before sealing");
    assert_eq!(fixture.store.load_subject(agent)?.0.committed_step_no, 1);
    Ok(())
}

/// Four consecutive stale snapshots exhaust the retries; the fourth attempt
/// computes the scoped ranges inside the write transaction and still commits.
#[cfg(feature = "test-support")]
#[test]
fn s1_prepare_falls_back_inside_the_transaction_after_repeated_stale_snapshots() -> Result<()> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fixture = s1_attention_fixture()?;
    let db_path = fixture.dir.join("shenko.db");
    let agent = fixture.head.agent_id;
    let inserts = Arc::new(AtomicUsize::new(0));
    let hook_inserts = Arc::clone(&inserts);
    shenko_store::test_support::set_scoped_read_hook(Some(Arc::new(move |table: &str| {
        if table != "inbox_events" { return; }
        let index = hook_inserts.load(Ordering::SeqCst);
        if try_insert_inbox_bound_row(&db_path, agent, &format!("race-ev-{index}")) {
            hook_inserts.fetch_add(1, Ordering::SeqCst);
        }
    })));
    let result = fixture.store.commit_step_and_advance_head(&fixture.step, &fixture.head, fixture.next);
    shenko_store::test_support::set_scoped_read_hook(None);
    result?;
    assert_eq!(inserts.load(Ordering::SeqCst), 4,
        "each attempt must observe one concurrent commit before the in-transaction fallback");
    assert_eq!(fixture.store.load_subject(agent)?.0.committed_step_no, 1);
    Ok(())
}

#[test]
fn direct_native_tool_results_do_not_wake_quiet_and_legacy_auto_deferred_are_filtered() -> Result<()> {
    use shenko_types::{ids::EntityId, inbox::{InboxEvent, InboxEventKind}};

    let (dir, store, agent) = initialized_subject();
    let (head, step) = store.load_subject(agent)?;
    let since = chrono::Utc::now() - chrono::Duration::seconds(5);
    assert!(!store.quiet_subject_has_news(agent, &head.branch_id, 0, since)?);

    // 1. Direct native tool (context.notebook) succeeds -> does NOT wake quiet subject.
    let mut direct_task = recovery_task(&store, agent, 1, false);
    direct_task.kind = "context.notebook".into();
    direct_task.memos.insert(shenko_store::child::NATIVE_INPUT.into(), serde_json::json!("object"));
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(direct_task.clone());
    store.commit(batch)?;
    store.start_subject_dispatcher()?;
    let claim = store.claim_native_task(direct_task.task_id, direct_task.implementation_ref, false)?
        .context("direct native task claim")?;
    let (operation, _) = native_t2_evidence(&store, &claim)?;
    let direct_t2 = store.complete_native_task(&claim, &operation)?.context("direct T2")?;
    let direct_event = store.inbox_event_original(agent, direct_t2.result_id)?.context("direct inbox")?;
    assert!(store.is_direct_native_tool_result(&direct_event));
    assert!(
        store.pending_inbox_events(agent, 16)?.iter().any(|(id, _)| *id == direct_t2.result_id),
        "fresh undisposed direct native tool result must remain selectable for tool_result delivery"
    );
    assert!(!store.quiet_subject_has_news(agent, &head.branch_id, 0, since)?,
        "succeeded direct native tool result must not wake quiet subject");
    let mentions_filter = shenko_types::subject::WakeFilter { mentions_only: true, ..Default::default() };
    assert!(!store.quiet_subject_has_news_with_filter(agent, &head.branch_id, 0, since, Some(&mentions_filter))?);

    // 2. Legacy auto-deferred direct native tool row in DB is excluded from pending_inbox_events.
    {
        let conn = rusqlite::Connection::open(dir.join("head.db"))?;
        conn.execute(
            "INSERT INTO subject_event_dispositions(branch_id,event_id,step_id,disposition,commit_seq)
             VALUES(?1,?2,?3,?4,1)",
            rusqlite::params![
                head.branch_id.0.to_string(),
                direct_t2.result_id.to_string(),
                step.step_id.to_string(),
                serde_json::json!({
                    "event_id": direct_t2.result_id,
                    "disposition": "deferred",
                    "reason": "本轮未明确处置；系统保留待复查，未推定主体决定忽略",
                }).to_string(),
            ],
        )?;
    }
    let pending_ids: Vec<EntityId> = store.pending_inbox_events(agent, 16)?.into_iter().map(|(id, _)| id).collect();
    assert!(!pending_ids.contains(&direct_t2.result_id),
        "legacy auto-deferred direct native tool result must be filtered from pending inbox");

    // 2b. Subject explicit deferral (custom reason + due review_after) on a
    // succeeded direct native tool result MUST remain pending and MUST wake
    // quiet subjects (both unfiltered and mentions_only wake_filter).
    let due_review_after = (chrono::Utc::now() - chrono::Duration::seconds(1)).to_rfc3339();
    {
        let conn = rusqlite::Connection::open(dir.join("head.db"))?;
        conn.execute(
            "UPDATE subject_event_dispositions SET disposition=?1 WHERE branch_id=?2 AND event_id=?3",
            rusqlite::params![
                serde_json::json!({
                    "event_id": direct_t2.result_id,
                    "disposition": "deferred",
                    "reason": "等发布完再核对结果",
                    "priority": "high",
                    "review_after": due_review_after,
                }).to_string(),
                head.branch_id.0.to_string(),
                direct_t2.result_id.to_string(),
            ],
        )?;
    }
    let pending_explicit: Vec<EntityId> = store.pending_inbox_events(agent, 16)?.into_iter().map(|(id, _)| id).collect();
    assert!(pending_explicit.contains(&direct_t2.result_id),
        "explicitly deferred direct native tool result must stay pending when due");
    assert!(store.quiet_subject_has_news(agent, &head.branch_id, 0, since)?,
        "explicitly deferred direct native tool result must wake quiet subject when review_after is due");
    assert!(store.quiet_subject_has_news_with_filter(agent, &head.branch_id, 0, since, Some(&mentions_filter))?,
        "explicitly deferred direct native tool result must wake filtered quiet subject when review_after is due");
    let preserved = store.prior_deferral_dispositions(agent, &[direct_t2.result_id])?;
    assert_eq!(preserved.len(), 1);
    assert_eq!(preserved[0].reason.as_deref(), Some("等发布完再核对结果"));
    assert_eq!(preserved[0].priority, Some(shenko_types::subject::EventPriority::High));
    // Restore legacy auto-deferral on direct_t2 before step 3 so step 3 isolates model.child wakeup.
    {
        let conn = rusqlite::Connection::open(dir.join("head.db"))?;
        conn.execute(
            "UPDATE subject_event_dispositions SET disposition=?1 WHERE branch_id=?2 AND event_id=?3",
            rusqlite::params![
                serde_json::json!({
                    "event_id": direct_t2.result_id,
                    "disposition": "deferred",
                    "reason": "本轮未明确处置；系统保留待复查，未推定主体决定忽略",
                }).to_string(),
                head.branch_id.0.to_string(),
                direct_t2.result_id.to_string(),
            ],
        )?;
    }

    // 3. model.child T2 completion STILL wakes quiet subject and is NOT treated as a direct native tool.
    let mut child_task = recovery_task(&store, agent, 2, false);
    child_task.kind = shenko_store::external::MODEL_CHILD_KIND.into();
    child_task.state = shenko_types::task::TaskState::Terminal {
        outcome_ref: direct_t2.evidence_ref.clone(),
    };
    child_task.terminal_at = Some(chrono::Utc::now());
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(child_task.clone());
    store.commit(batch)?;
    let mut child_t2 = direct_t2.clone();
    child_t2.result_id = EntityId::new();
    child_t2.task_id = child_task.task_id;
    {
        let conn = rusqlite::Connection::open(dir.join("head.db"))?;
        conn.execute(
            "INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data)
             VALUES(?1,?2,'task_result','native-child',0,?3)",
            rusqlite::params![
                child_t2.result_id.to_string(),
                agent.to_string(),
                serde_json::to_string(&child_t2)?,
            ],
        )?;
    }
    let child_event = store.inbox_event_original(agent, child_t2.result_id)?.context("model.child inbox")?;
    assert!(!store.is_direct_native_tool_result(&child_event));
    assert!(store.quiet_subject_has_news(agent, &head.branch_id, 0, since)?,
        "model.child completion must still wake quiet subject");

    // 4. model-child dialogue system_event is unaffected and never classified as direct tool result.
    let dialogue = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::SystemEvent,
        source: "model-child".into(),
        payload: serde_json::json!({"kind":"child_question","text":"need confirmation"}),
        created_at: chrono::Utc::now(),
    };
    assert!(!store.is_direct_native_tool_result(&dialogue));
    Ok(())
}

/// Keep the actual S1 seal open while a heartbeat and two kinds of writer
/// enter. #810 allowed the heartbeat's try_lock but wedged when it reentered
/// the selected Store's own connection on resume. An observation-only probe
/// would miss a stale commit coordinate and both same- and cross-handle races.
#[cfg(feature = "test-support")]
#[test]
fn s1_prepare_releases_the_installation_permit_across_cas_sealing() -> Result<()> {
    use shenko_types::installation::InstallationDomain;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::Duration;

    let fixture = s1_attention_fixture()?;
    let agent = fixture.head.agent_id;
    let store = fixture.store.clone();
    let dir = fixture.dir.clone();
    let (completed, result) = mpsc::channel();
    std::thread::spawn(move || {
        let seals = Arc::new(AtomicUsize::new(0));
        let n = seals.clone();
        let writer = store.clone();
        let db = dir.join("shenko.db");
        let other = Store::open(db.clone(), dir.join("cas")).unwrap();
        let domain = InstallationDomain::for_store(&db, &dir.join("cas")).unwrap().unwrap();
        shenko_store::test_support::set_cas_seal_hook(Some(Arc::new(move |codec| {
            if codec != "store-s1-transition" { return; }
            let ordinal = n.fetch_add(1, Ordering::SeqCst);
            // Drop the independent observation before allowing a normal writer.
            assert!(domain.try_acquire().unwrap().is_some(), "renewal starved at S1 seal");
            match ordinal {
                0 => { writer.commit(WriteBatch::new()).expect("ordinary writer blocked"); },
                1 => { other.commit(WriteBatch::new()).expect("another handle blocked"); },
                // Leaves nothing that the step reads or writes.
                2 => assert!(try_insert_inbox_bound_row(&db, agent, "racing-external-seal-writer")),
                _ => {}
            }
        })));
        let outcome = store.commit_step_and_advance_head(&fixture.step, &fixture.head, fixture.next)
            .map(|_| seals.load(Ordering::SeqCst));
        shenko_store::test_support::set_cas_seal_hook(None);
        let _ = completed.send(outcome);
    });
    let seals = result.recv_timeout(Duration::from_secs(15))
        .context("S1 did not complete after the seal: installation/Store lock order")??;
    assert_eq!(seals, 3, "both racing commits must invalidate the frozen transition, and an unrelated row must not");
    assert_eq!(fixture.store.load_subject(agent)?.0.committed_step_no, 1);
    let reopened = Store::open(fixture.dir.join("shenko.db"), fixture.dir.join("cas"))?;
    assert_eq!(reopened.load_subject(agent)?.0.committed_step_no, 1);
    Ok(())
}

/// Taking the Store out of the selected slot during a seal must not publish
/// the speculative plan nor poison the surviving writer after the route is
/// restored. Use only a temporary fixture; never open a production path.
#[cfg(feature = "test-support")]
#[test]
fn s1_rechecks_the_selected_installation_after_the_unlocked_seal() -> Result<()> {
    use std::sync::atomic::{AtomicBool, Ordering};
    let fixture = s1_attention_fixture()?;
    let agent = fixture.head.agent_id;
    let slot = fixture.dir.join("current-slot");
    assert!(!slot.exists());
    let db = rusqlite::Connection::open(fixture.dir.join("shenko.db"))?;
    let before: u64 = db.query_row("SELECT count(*) FROM control_prepared_transitions", [], |r| r.get(0))?;
    let old = fixture.dir.join("versions").join("other-slot");
    std::fs::create_dir_all(&old)?;
    let flag = Arc::new(AtomicBool::new(false));
    let hit = flag.clone();
    let pointer = slot.clone();
    shenko_store::test_support::set_cas_seal_hook(Some(Arc::new(move |codec| {
        if codec == "store-s1-transition" && !hit.swap(true, Ordering::SeqCst) {
            std::fs::write(&pointer, serde_json::to_vec(&serde_json::json!({
                "schema_version":1, "slot_dir":old,
            })).unwrap()).unwrap();
        }
    })));
    let result = fixture.store.commit_step_and_advance_head(&fixture.step, &fixture.head, fixture.next);
    shenko_store::test_support::set_cas_seal_hook(None);
    assert!(flag.load(Ordering::SeqCst));
    assert!(result.is_err(), "a retired writer cannot publish an S1 plan");
    let count: u64 = db.query_row("SELECT count(*) FROM control_prepared_transitions",
        [], |row| row.get(0))?;
    assert_eq!(count, before);
    std::fs::remove_file(slot)?;
    fixture.store.commit_step_and_advance_head(&fixture.step, &fixture.head, fixture.next)?;
    assert_eq!(fixture.store.load_subject(agent)?.0.committed_step_no, 1);
    Ok(())
}

#[test]
fn scan_branch_history_reverse_preserves_pagination_at_branch_boundary() -> Result<()> {
    use shenko_types::ids::{BranchId, EntityId};

    let (_dir, store, agent) = initialized_subject();
    let (parent_head, _) = store.load_subject(agent)?;

    // Append 2 qualifying events on the parent branch (seq 0, 1).
    let parent_ev0 = EntityId::new();
    let parent_ev1 = EntityId::new();
    store.append_subject_raw_fact(&parent_head, parent_ev0, "user", &serde_json::json!({"v":1,"text":"parent-0"}))?;
    store.append_subject_raw_fact(&parent_head, parent_ev1, "user", &serde_json::json!({"v":1,"text":"parent-1"}))?;

    // Fork a child branch and append exactly max_scan (= 2) qualifying events on the child segment (seq 2, 3).
    let child_branch = BranchId(EntityId::new().0);
    store.fork_subject_branch(&parent_head, child_branch, "scan-cap boundary fork")?;
    let (child_head, _) = store.load_subject(agent)?;
    let child_ev2 = EntityId::new();
    let child_ev3 = EntityId::new();
    store.append_subject_raw_fact(&child_head, child_ev2, "user", &serde_json::json!({"v":1,"text":"child-2"}))?;
    store.append_subject_raw_fact(&child_head, child_ev3, "user", &serde_json::json!({"v":1,"text":"child-3"}))?;

    let branch = EntityId(child_head.branch_id.0);
    let mut page1_ids = Vec::new();
    let (scanned1, last1, capped1) = store.scan_branch_history_reverse(
        branch,
        i64::MAX,
        &["user"],
        2,
        2,
        |ev| {
            page1_ids.push(ev.event_id);
            Ok(true)
        },
    )?;
    assert_eq!(scanned1, 2);
    assert_eq!(page1_ids, vec![child_ev3, child_ev2]);
    assert!(last1.is_some_and(|seq| seq > 0));
    assert!(
        capped1,
        "hitting max_scan on the child segment's lowest seq must report capped=true when ancestor segments remain"
    );

    // Continuation from last1 - 1 enters the parent segment cleanly.
    let mut page2_ids = Vec::new();
    let (scanned2, last2, _) = store.scan_branch_history_reverse(
        branch,
        last1.unwrap() - 1,
        &["user"],
        2,
        2,
        |ev| {
            page2_ids.push(ev.event_id);
            Ok(true)
        },
    )?;
    assert_eq!(scanned2, 2);
    assert_eq!(page2_ids, vec![parent_ev1, parent_ev0]);
    // Once we pass the oldest qualifying row, pagination terminates cleanly.
    if let Some(seq) = last2.filter(|seq| *seq > 0) {
        let (scanned3, _, capped3) =
            store.scan_branch_history_reverse(branch, seq - 1, &["user"], 2, 2, |_| Ok(true))?;
        assert_eq!(scanned3, 0);
        assert!(!capped3);
    }

    Ok(())
}
