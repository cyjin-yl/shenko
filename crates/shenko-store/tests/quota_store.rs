//! C18 durable quota ↔ Store lifecycle: typed admission persisted on the
//! mutation line, armed reservations surviving reopen, and the AwaitingModel
//! CAS refusing requests with no armed reservation. Synthetic policies and
//! quota values only; no provider/account traffic is claimed.
use shenko_quota::{
    decide, forecast, from_api_headers, AdmissionOutcome, AdmissionState,
    Attribution, BackendState, DispatchEvidence, ForecastOptions, ModelProfile, ObservationContext,
    PolicyDecision, QuotaPolicy, QuotaSnapshot, Range, SourceKind, SourceObservationPolicy,
    StaleUse, UnknownQuota, WindowCost, WindowRef,
};
use shenko_store::store::Store;
use shenko_types::ids::{BranchId, EntityId, RecordRevision};
use shenko_types::subject::{
    GenesisRef, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep, SubjectStepState,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

fn tmp_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("shenko-quota-test-{}", EntityId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn now() -> chrono::DateTime<chrono::Utc> {
    chrono::Utc::now()
}

/// One cloud profile priced at one request against the api:requests bucket.
fn policy() -> QuotaPolicy {
    QuotaPolicy {
        policy_id: EntityId::new(),
        revision: 1,
        profiles: vec![ModelProfile {
            profile_id: "cloud".into(),
            model_ref: "model/cloud".into(),
            local: false,
            cost_per_request: vec![WindowCost {
                window: WindowRef {
                    provider_id: "anthropic".into(),
                    account_scope_ref: "sub".into(),
                    window_key: "api:requests".into(),
                },
                unit: "requests".into(),
                amount: Range::point(1.0).unwrap(),
            }],
            effort_levels: Vec::new(),
            max_output_tokens: None,
        }],
        assumptions: Vec::new(),
        min_progress_per_hour: 0.0,
        switching_hysteresis: 0.0,
        on_unknown: UnknownQuota::Block,
        allow_overage: false,
        spending_authority_ref: None,
        decision_ttl: chrono::Duration::minutes(20),
        observation_sources: vec![SourceObservationPolicy {
            source_kind: SourceKind::ApiHeaders,
            // This policy admits every contract of the API-header source
            // kind: the reading it plans from is the header reading.
            contract: None,
            ttl: chrono::Duration::minutes(5),
            stale: StaleUse::Refuse,
            clock_uncertainty: chrono::Duration::zero(),
        }],
        objective: shenko_quota::PolicyObjective::Balanced,
        target_utilization_range: None,
        planning_horizon: None,
        emergency_reserve_by_window: Vec::new(),
        uncertainty_margin: None,
        admission_pacing: shenko_quota::AdmissionPacing::default(),
    }
}

fn availability() -> HashMap<String, BackendState> {
    HashMap::from([("cloud".to_string(), BackendState::Available)])
}

fn snapshot(remaining: u64) -> QuotaSnapshot {
    let ctx = ObservationContext {
        provider_id: "anthropic".into(),
        account_scope_ref: "sub".into(),
        source_version: None,
        attribution: Attribution::Exclusive,
        observed_at: now(),
    };
    let remaining = remaining.to_string();
    from_api_headers(
        &ctx,
        [
            ("anthropic-ratelimit-requests-limit", "10"),
            ("anthropic-ratelimit-requests-remaining", remaining.as_str()),
            ("anthropic-ratelimit-requests-reset", "2099-01-01T00:00:00Z"),
        ],
    )
}

/// Record a fresh snapshot → forecast → decision chain for `remaining`.
fn decide_fixture(store: &Store, policy: &QuotaPolicy, remaining: u64) -> PolicyDecision {
    let snap = snapshot(remaining);
    store.record_quota_snapshot(&snap).unwrap();
    let forecast = forecast(
        &snap,
        &store.quota_forecast_inputs(&snap, chrono::Duration::zero()).unwrap(),
        &HashMap::new(),
        now(),
        ForecastOptions { ttl: chrono::Duration::minutes(5), stale: StaleUse::Refuse, ..ForecastOptions::default() },
    );
    store.record_quota_forecast(&forecast).unwrap();
    let decision = decide(policy, &[forecast], &availability(), None, now()).unwrap();
    store.record_quota_decision(&decision).unwrap();
    decision
}

/// Admit and return (sealed request id, admission): the send's admission
/// identity and the immutable request it charges are distinct, and every
/// caller binds both.
fn admitted(
    store: &Store,
    policy: &QuotaPolicy,
    decision: &PolicyDecision,
) -> (EntityId, shenko_quota::QuotaAdmission) {
    let request_id = EntityId::new();
    let send_id = EntityId::new();
    let receipt = store
        .admit_quota_send(request_id, policy, decision, send_id, &availability(), now())
        .unwrap();
    match receipt.outcome {
        AdmissionOutcome::Quota(admission) if admission.state == AdmissionState::Admitted => {
            (request_id, admission)
        }
        other => panic!("expected a fresh admitted outcome, got {other:?}"),
    }
}

fn pacer_reservation(store: &Store, request_id: EntityId) -> shenko_quota::Reservation {
    store
        .quota_pacer()
        .unwrap()
        .reservation(&request_id)
        .cloned()
        .expect("reservation recorded")
}

/// Armed reservations keep their exact commit identity and bound attempt
/// rows across a Store reopen.
#[test]
fn armed_reservation_survives_reopen() {
    let dir = tmp_dir();
    let store = Arc::new(Store::open(dir.join("quota.db"), dir.join("cas")).unwrap());
    let policy = policy();
    store.record_quota_policy(&policy, now()).unwrap();
    let decision = decide_fixture(&store, &policy, 10);
    let (sealed, admission) = admitted(&store, &policy, &decision);
    let (armed, arm_commit) = store.arm_quota_send(sealed, &admission).unwrap();
    assert_eq!(armed.state, AdmissionState::Admitted);
    let reservation = pacer_reservation(&store, admission.request_id);
    assert_eq!(reservation.attempts.len(), 1);
    let bound = reservation.attempts[0].ledger_commit;
    assert_eq!(bound, arm_commit);
    assert_eq!(reservation.outstanding.len(), 1);
    assert_eq!(
        store.quota_send_ids(sealed).unwrap(),
        vec![(admission.request_id, 0)]
    );
    drop(store);

    // Reopen: durable reservation and its bound commit survive verbatim.
    let reopened = Arc::new(Store::open(dir.join("quota.db"), dir.join("cas")).unwrap());
    let retained = pacer_reservation(&reopened, admission.request_id);
    assert_eq!(retained.admission, armed);
    assert_eq!(retained.attempts[0].ledger_commit, bound);
    assert_eq!(retained.dispatch, Some(DispatchEvidence::ArmedOrUnknown));
    assert_eq!(
        reopened.quota_send_ids(sealed).unwrap(),
        vec![(admission.request_id, 0)]
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// A never-dispatched cancellation cannot downgrade armed evidence: it is
/// rejected before any mutation and the armed charge stays.
#[test]
fn armed_cancel_rejects_contradictory_never_dispatched() {
    let dir = tmp_dir();
    let store = Store::open(dir.join("quota.db"), dir.join("cas")).unwrap();
    let policy = policy();
    store.record_quota_policy(&policy, now()).unwrap();
    let decision = decide_fixture(&store, &policy, 10);
    let (sealed, admission) = admitted(&store, &policy, &decision);
    let (armed, _) = store.arm_quota_send(sealed, &admission).unwrap();
    assert!(store
        .cancel_quota_admission(&armed, DispatchEvidence::NeverDispatched)
        .is_err());
    let after = pacer_reservation(&store, admission.request_id);
    assert_eq!(after.dispatch, Some(DispatchEvidence::ArmedOrUnknown));
    assert_eq!(after.outstanding[0].amount.upper, 1.0);
    let _ = std::fs::remove_dir_all(dir);
}

/// The honest armed cancellation retains [0, upper] until coverage; the
/// record is terminal and re-admission only reports it.
#[test]
fn armed_cancel_retains_unknown_charge() {
    let dir = tmp_dir();
    let store = Store::open(dir.join("quota.db"), dir.join("cas")).unwrap();
    let policy = policy();
    store.record_quota_policy(&policy, now()).unwrap();
    let decision = decide_fixture(&store, &policy, 10);
    let (sealed, admission) = admitted(&store, &policy, &decision);
    let (armed, _) = store.arm_quota_send(sealed, &admission).unwrap();
    let (cancelled, retained_costs, _) = store
        .cancel_quota_admission(&armed, DispatchEvidence::ArmedOrUnknown)
        .unwrap();
    assert_eq!(cancelled.state, AdmissionState::Cancelled);
    assert_eq!(retained_costs[0].amount.lower, 0.0);
    assert_eq!(retained_costs[0].amount.upper, 1.0);
    let replay = store
        .admit_quota_send(sealed, &policy, &decision, admission.request_id, &availability(), now())
        .unwrap();
    assert!(matches!(
        &replay.outcome,
        AdmissionOutcome::Existing { admission }
            if admission.state == AdmissionState::Cancelled
    ));
    let _ = std::fs::remove_dir_all(dir);
}

/// With no recorded policy the unconfigured provider path stays open: the
/// AwaitingModel CAS needs no quota state at all.
#[test]
fn awaiting_model_cas_open_without_quota_policy() {
    let (dir, store, agent_id) = initialized_subject();
    let (head, planned) = store.load_subject(agent_id).unwrap();
    let preparing = preparing_step(&store, &head, planned);
    let mut awaiting = preparing.clone();
    awaiting.state = SubjectStepState::AwaitingModel;
    awaiting.record_revision = RecordRevision(2);
    awaiting.active_request_id = Some(EntityId::new());
    store
        .upsert_step(&awaiting, &head, preparing.record_revision)
        .unwrap();
    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

/// With a recorded policy the same transition is gated: an unarmed request
/// is refused, and the identical CAS succeeds after admit+arm of that exact
/// request id.
#[test]
fn awaiting_model_cas_requires_armed_reservation() {
    let (dir, store, agent_id) = initialized_subject();
    let policy = policy();
    store.record_quota_policy(&policy, now()).unwrap();
    let decision = decide_fixture(&store, &policy, 10);
    let (head, planned) = store.load_subject(agent_id).unwrap();
    let preparing = preparing_step(&store, &head, planned);
    let request_id = EntityId::new();
    let mut blocked = preparing.clone();
    blocked.state = SubjectStepState::AwaitingModel;
    blocked.record_revision = RecordRevision(2);
    blocked.active_request_id = Some(request_id);
    assert!(store
        .upsert_step(&blocked, &head, preparing.record_revision)
        .is_err());
    // Admit and arm one send of this exact request id; the identical CAS
    // succeeds only when it claims that exact send.
    let send_id = EntityId::new();
    let receipt = store
        .admit_quota_send(request_id, &policy, &decision, send_id, &availability(), now())
        .unwrap();
    let AdmissionOutcome::Quota(admission) = receipt.outcome else {
        panic!("expected fresh admission");
    };
    store.arm_quota_send(request_id, &admission).unwrap();
    store
        .upsert_step_claiming_send(&blocked, &head, preparing.record_revision, send_id)
        .unwrap();
    drop(store);
    let _ = std::fs::remove_dir_all(dir);
}

/// An admitted-but-never-armed request releases its reservation on
/// never-dispatched evidence; the freed budget admits the next request.
#[test]
fn never_dispatched_releases_reservation() {
    let dir = tmp_dir();
    let store = Store::open(dir.join("quota.db"), dir.join("cas")).unwrap();
    let policy = policy();
    store.record_quota_policy(&policy, now()).unwrap();
    let decision = decide_fixture(&store, &policy, 2);
    // Two reservations exhaust the bucket; a third must wait.
    let (_req1, first) = admitted(&store, &policy, &decision);
    let (_req2, _second) = admitted(&store, &policy, &decision);
    let third_id = EntityId::new();
    let req3 = EntityId::new();
    let waiting = store
        .admit_quota_send(req3, &policy, &decision, third_id, &availability(), now())
        .unwrap();
    assert!(matches!(
        &waiting.outcome,
        AdmissionOutcome::Quota(a) if a.state == AdmissionState::QuotaPolicyWait
    ));
    let (_, retained, _) = store
        .cancel_quota_admission(&first, DispatchEvidence::NeverDispatched)
        .unwrap();
    assert!(retained.is_empty());
    assert!(store
        .quota_attempts("anthropic", "sub")
        .unwrap()
        .iter()
        .all(|attempt| attempt.request_id != first.request_id));
    let retried = store
        .admit_quota_send(req3, &policy, &decision, third_id, &availability(), now())
        .unwrap();
    assert!(matches!(
        &retried.outcome,
        AdmissionOutcome::Quota(a) if a.state == AdmissionState::Admitted
    ));
    let _ = std::fs::remove_dir_all(dir);
}

/// A decision whose cited forecast was computed under options the policy's
/// source admission does not match is rejected: the forecast chain must run
/// under the authorizing policy's own source TTL and stale-use.
#[test]
fn decision_requires_policy_admitted_source_options() {
    let dir = tmp_dir();
    let store = Store::open(dir.join("quota.db"), dir.join("cas")).unwrap();
    let policy = policy();
    store.record_quota_policy(&policy, now()).unwrap();
    let snap = snapshot(10);
    store.record_quota_snapshot(&snap).unwrap();
    // Same admitted source kind, but a stale-use the policy refuses.
    let forecast = forecast(
        &snap,
        &shenko_quota::ForecastInputs::default(),
        &HashMap::new(),
        now(),
        ForecastOptions { ttl: chrono::Duration::minutes(5), stale: StaleUse::LastKnown, ..ForecastOptions::default() },
    );
    store.record_quota_forecast(&forecast).unwrap();
    let decision =
        decide(&policy, std::slice::from_ref(&forecast), &availability(), None, now()).unwrap();
    assert!(store.record_quota_decision(&decision).is_err());
    let _ = std::fs::remove_dir_all(dir);
}

/// An already-admitted request re-evaluated under a DIFFERENT recorded
/// decision reconciles: the armed attempt rows and their commit identity
/// survive, the admission refreshes to the new decision, and no second
/// budget is granted.
#[test]
fn admitted_request_reconciles_under_refreshed_decision() {
    let dir = tmp_dir();
    let store = Store::open(dir.join("quota.db"), dir.join("cas")).unwrap();
    let policy = policy();
    store.record_quota_policy(&policy, now()).unwrap();
    let decision = decide_fixture(&store, &policy, 10);
    let (sealed, admission) = admitted(&store, &policy, &decision);
    let (armed, bound) = store.arm_quota_send(sealed, &admission).unwrap();
    // A superseding decision (e.g. recomputed after expiry by another
    // worker) shares the same forecasts but carries a fresh identity.
    let mut refreshed = decision.clone();
    refreshed.decision_id = EntityId::new();
    store.record_quota_decision(&refreshed).unwrap();
    let outcome = store
        .admit_quota_send(sealed, &policy, &refreshed, admission.request_id, &availability(), now())
        .unwrap();
    assert!(matches!(
        &outcome.outcome,
        AdmissionOutcome::Existing { admission }
            if admission.state == AdmissionState::Admitted
                && admission.decision_id == refreshed.decision_id
                && admission.request_id == armed.request_id
    ));
    // The preserved armed binding still verifies its original attempt rows.
    let reservation = pacer_reservation(&store, admission.request_id);
    assert_eq!(reservation.attempts[0].ledger_commit, bound);
    assert_eq!(reservation.dispatch, Some(DispatchEvidence::ArmedOrUnknown));
    let (rearmed, _) = store.arm_quota_send(sealed, &reservation.admission).unwrap();
    assert_eq!(rearmed.state, AdmissionState::Admitted);
    assert_eq!(store.quota_attempts("anthropic", "sub").unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}


/// Pacer history is append-only discounting: a newer snapshot covering the
/// armed attempt lets the next decision stop double counting, while the
/// reservation record itself remains intact.
#[test]
fn coverage_proof_discounts_but_never_erases_reservation() {
    let dir = tmp_dir();
    let store = Store::open(dir.join("quota.db"), dir.join("cas")).unwrap();
    let policy = policy();
    store.record_quota_policy(&policy, now()).unwrap();
    let decision = decide_fixture(&store, &policy, 1);
    let (sealed, admission) = admitted(&store, &policy, &decision);
    let (armed, bound) = store.arm_quota_send(sealed, &admission).unwrap();
    // Bucket had room for exactly one: the next admission must wait.
    let waiting = store
        .admit_quota_send(EntityId::new(), &policy, &decision, EntityId::new(), &availability(), now())
        .unwrap();
    assert!(matches!(
        &waiting.outcome,
        AdmissionOutcome::Quota(a) if a.state == AdmissionState::QuotaPolicyWait
    ));
    // A newer snapshot whose provider view already covers our armed commit
    // frees the budget for a fresh decision without touching the record.
    let mut covered = snapshot(10);
    covered.covered_through = Some(shenko_quota::CoveredThrough {
        local_ledger_commit: bound,
    });
    store.record_quota_snapshot(&covered).unwrap();
    let covered_forecast = forecast(
        &covered,
        &store.quota_forecast_inputs(&covered, chrono::Duration::zero()).unwrap(),
        &HashMap::new(),
        now(),
        ForecastOptions { ttl: chrono::Duration::minutes(5), stale: StaleUse::Refuse, ..ForecastOptions::default() },
    );
    store.record_quota_forecast(&covered_forecast).unwrap();
    let next = decide(&policy, &[covered_forecast], &availability(), Some(&decision), now()).unwrap();
    store.record_quota_decision(&next).unwrap();
    let admitted_next = store
        .admit_quota_send(EntityId::new(), &policy, &next, EntityId::new(), &availability(), now())
        .unwrap();
    assert!(matches!(
        &admitted_next.outcome,
        AdmissionOutcome::Quota(a) if a.state == AdmissionState::Admitted
    ));
    let retained = pacer_reservation(&store, admission.request_id);
    assert_eq!(retained.admission, armed);
    assert_eq!(retained.attempts[0].ledger_commit, bound);
    let _ = std::fs::remove_dir_all(dir);
}

fn initialized_subject() -> (PathBuf, Arc<Store>, EntityId) {
    use shenko_types::commit::CommitRef;
    use shenko_types::ids::*;

    let dir = tmp_dir();
    let store = Arc::new(Store::open(dir.join("head.db"), dir.join("cas")).unwrap());
    let agent_id = EntityId::new();
    let branch_id = BranchId::new();
    let ledger_id = store.ledger.ledger_id();
    let dummy_ref = store
        .cas
        .seal_object(b"seed", "application/json", "test", "raw", 1)
        .unwrap()
        .object;
    let genesis_commit = CommitRef::new(ledger_id, LedgerSeq(0));
    let genesis = SubjectGenesis {
        genesis_id: EntityId::new(),
        subject_id: agent_id,
        bootstrap_id: EntityId::new(),
        launch_id: EntityId::new(),
        seed_manifest_ref: dummy_ref.clone(),
        initial_profile_ref: dummy_ref.clone(),
        home_manifest_ref: dummy_ref.clone(),
        bootstrap_event_ref: dummy_ref.clone(),
        created_commit: genesis_commit,
    };
    let first_step_id = EntityId::new();
    let head = SubjectBranchHead { branch_origin: None,
        agent_id,
        branch_id: branch_id.clone(),
        subject_root_task_id: EntityId::new(),
        controller_epoch: ControllerEpoch(1),
        software_generation: RuntimeGeneration::default(),
        genesis_ref: GenesisRef { ledger_id, genesis_id: genesis.genesis_id },
        committed_step_no: 0,
        committed_step_id: None,
        committed_at: genesis_commit,
        next_step_id: first_step_id,
        mode: SubjectMode::Active,
        mode_reason_ref: None,
        record_revision: RecordRevision(0),
    };
    let first_step = SubjectStep {
        step_id: first_step_id,
        branch_id,
        step_no: 1,
        expected_parent_commit: genesis_commit,
        controller_epoch: ControllerEpoch(1),
        software_generation: RuntimeGeneration::default(),
        state: SubjectStepState::Planned,
        input_plan_ref: None,
        context_revision: None,
        active_request_id: None,
        active_attempt_id: None,
        model_result_ref: None,
        model_outcome_ref: None,
        decision_ref: None,
        commit_ref: None,
        retry_reason_ref: None,
        record_revision: RecordRevision(0),
        created_by_step_id: None,
    };
    let root_task = shenko_types::task::TaskRecord::subject_root(
        head.subject_root_task_id,
        agent_id,
        dummy_ref,
        genesis_commit,
    );
    store
        .initialize_genesis(&genesis, &head, &first_step, &root_task)
        .unwrap();
    (dir, store, agent_id)
}

/// Drive a planned step to Preparing with a valid sealed S0, matching the
/// store_roundtrip fixture's context binding.
fn preparing_step(
    store: &Arc<Store>,
    head: &SubjectBranchHead,
    mut step: SubjectStep,
) -> SubjectStep {
    use shenko_types::ids::EntityId;
    let ledger = shenko_context_policy::WindowLedger::new(Arc::new(
        shenko_context_policy::StoreWindowLog::new(Arc::clone(store), EntityId(head.branch_id.0)),
    ));
    let profile = shenko_types::object::Digest::blake3(b"quota-store-profile");
    ledger.rebind_model(1, &profile.0).unwrap();
    let window = ledger.current().unwrap();
    store.stage_subject_inputs(head, &step, &[]).unwrap();
    let plan = serde_json::json!({
        "schema_version":12, "step_id":step.step_id, "step_no":step.step_no, "events":[],
        "provider_binding":null, "semantic_wait":null, "identity":null,
        "identity_provider_revision":"shenko.identity/default@1",
        "context":{"source":{"scope_id":EntityId(head.branch_id.0),
            "source_commit_seq":store.current_commit_seq().unwrap(),
            "leaf_seq":store.session_leaf_seq(EntityId(head.branch_id.0)).unwrap(),
            "input_raw_event_ids":[], "window_id":window.id,
            "window_generation":window.generation, "model_generation":1},
        "profile_digest":profile,
        "estimated_input_tokens":null, "budget_input_tokens":null,
        "trigger_budget_input_tokens":null,
        "budget_provenance":"store fixture without measured current input",
        "reserved_output_tokens":4096, "unfinished_call_ids":[],
        "capabilities":null, "observed_input_tokens":null,
        "token_counter":"heuristic:cjk-1-other-4@1; not a provider tokenizer",
        "policy_contract":shenko_context_policy::CONTRACT_VERSION,
        "selection":{"outcome":"unavailable","reason":"store_fixture_without_model_capabilities"},
        },
        "payload":{"system_prompt":"quota store fixture", "messages":[],
            "max_tokens":4096, "tools":[]},
    });
    step.state = SubjectStepState::Preparing;
    step.record_revision = RecordRevision(1);
    step.input_plan_ref = Some(
        store
            .cas
            .seal_object(
                &serde_json::to_vec(&plan).unwrap(),
                "application/json",
                "input_plans",
                "subject_step_input",
                12,
            )
            .unwrap()
            .object,
    );
    step.context_revision = Some(1);
    store
        .upsert_step(&step, head, RecordRevision(0))
        .unwrap();
    step
}

/// A replaceable admission cadence may withhold a fresh
/// admission on the durable path: the pacer keeps the deferral, no budget is
/// reserved, and the same send still admits once the strategy stops holding
/// it. The deferral is a `quota_policy_wait`, never a capacity or exhaustion
/// claim.
#[test]
fn cadence_strategy_withholds_admission_without_spending_budget() {
    struct Deferring(chrono::DateTime<chrono::Utc>);
    impl shenko_quota::QuotaCadence for Deferring {
        fn descriptor(&self) -> shenko_quota::StrategyDescriptor {
            shenko_quota::StrategyDescriptor {
                protocol_version: shenko_quota::QUOTA_STRATEGY_PROTOCOL_VERSION,
                strategy_id: "test.deferring_cadence".into(),
                version: "1".into(),
                kind: shenko_quota::StrategyKind::Cadence,
            }
        }
        fn plan(
            &self,
            _request: shenko_quota::CadenceRequest<'_>,
        ) -> Result<shenko_quota::CadencePlan, shenko_quota::StrategyError> {
            Ok(shenko_quota::CadencePlan::Defer {
                until: Some(self.0),
                reason: "protect the period reserve".into(),
            })
        }
    }
    let dir = tmp_dir();
    let store = Store::open(dir.join("quota.db"), dir.join("cas")).unwrap();
    let policy = policy();
    store.record_quota_policy(&policy, now()).unwrap();
    let decision = decide_fixture(&store, &policy, 6);
    let mut registry = shenko_quota::QuotaStrategyRegistry::new();
    registry
        .register_cadence(Box::new(Deferring(now() + chrono::Duration::minutes(4))))
        .unwrap();
    registry
        .select(shenko_quota::StrategyKind::Cadence, "test.deferring_cadence")
        .unwrap();
    let strategies = shenko_quota::QuotaStrategies::from_registry(registry);
    let request_id = EntityId::new();
    let send_id = EntityId::new();
    let receipt = store
        .admit_quota_send_with(
            &strategies,
            request_id,
            &policy,
            &decision,
            send_id,
            &availability(),
            now(),
        )
        .unwrap();
    let AdmissionOutcome::Quota(held) = receipt.outcome else {
        panic!("expected a withheld admission record");
    };
    assert_eq!(held.state, AdmissionState::QuotaPolicyWait);
    assert!(held.reason.contains("cadence deferred"));
    assert!(held.estimated_cost.is_empty());
    let reservation = pacer_reservation(&store, send_id);
    assert!(
        reservation.outstanding.is_empty(),
        "a deferral must not reserve budget"
    );
    assert!(reservation.dispatch.is_none());
    assert!(reservation.attempts.is_empty());

    // Nothing was spent: the same send admits under the built-in baseline.
    let receipt = store
        .admit_quota_send(request_id, &policy, &decision, send_id, &availability(), now())
        .unwrap();
    let AdmissionOutcome::Quota(admitted) = receipt.outcome else {
        panic!("expected the baseline admission");
    };
    assert_eq!(admitted.state, AdmissionState::Admitted);
    assert_eq!(admitted.estimated_cost.len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

/// The scope and stream readers seek their indexes instead of scanning and
/// sorting the whole append-only quota history.
#[test]
fn quota_history_readers_use_their_indexes() {
    let dir = tmp_dir();
    drop(Store::open(dir.join("shenko.db"), dir.join("cas")).unwrap());
    let conn = rusqlite::Connection::open(dir.join("shenko.db")).unwrap();
    let plan = |sql: &str| -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let rows = stmt.query_map([], |r| r.get::<_, String>(3)).unwrap();
        rows.collect::<rusqlite::Result<Vec<_>>>().unwrap().join(" | ")
    };
    for (sql, index) in [
        ("SELECT data FROM quota_attempts WHERE provider_id='p' AND account_scope_ref='s' ORDER BY commit_seq",
            "idx_quota_attempts_scope"),
        ("SELECT data FROM quota_snapshots WHERE provider_id='p' AND account_scope_ref='s' ORDER BY commit_seq DESC LIMIT 1",
            "idx_quota_snapshots_scope"),
        ("SELECT data, policy_id, policy_revision FROM quota_decisions ORDER BY commit_seq DESC LIMIT 1",
            "idx_quota_decisions_seq"),
        ("SELECT data FROM quota_forecasts WHERE json_extract(data,'$.provider_id')='p'
            AND json_extract(data,'$.account_scope_ref')='s' ORDER BY commit_seq DESC LIMIT 1",
            "idx_quota_forecasts_scope"),
        ("SELECT commit_seq, data FROM quota_events WHERE commit_seq > 0 ORDER BY commit_seq LIMIT 8",
            "idx_quota_events_seq"),
    ] {
        let plan = plan(sql);
        assert!(plan.contains(index) && !plan.contains("TEMP B-TREE"), "{sql}: {plan}");
    }
}

/// Synthetic clock for the period scenarios: start of the first five-hour
/// period of a subscription.
fn period_start() -> chrono::DateTime<chrono::Utc> {
    use chrono::TimeZone;
    chrono::Utc.with_ymd_and_hms(2026, 11, 1, 0, 0, 0).unwrap()
}

const PERIOD_CLOCK_UNCERTAINTY: chrono::Duration = chrono::Duration::seconds(2);

fn window(key: &str) -> WindowRef {
    WindowRef { provider_id: "anthropic".into(), account_scope_ref: "sub".into(), window_key: key.into() }
}

/// A subscription profile charged on the API request bucket and on the
/// statusline five-hour window, admitted from both sources, unpaced.
fn subscription_policy() -> QuotaPolicy {
    let mut policy = policy();
    policy.profiles[0].cost_per_request.push(WindowCost {
        window: window("five_hour"),
        unit: "percent".into(),
        amount: Range::point(1.0).unwrap(),
    });
    policy.observation_sources.push(SourceObservationPolicy {
        source_kind: SourceKind::CliStatusline,
        contract: None,
        ttl: chrono::Duration::minutes(5),
        stale: StaleUse::Refuse,
        clock_uncertainty: PERIOD_CLOCK_UNCERTAINTY,
    });
    policy.admission_pacing.enabled = false;
    policy
}

/// Record one statusline reading (`used` percent, ending at `resets_at`) and
/// one roomy request-bucket reading, both taken at `at`.
fn observe_period(store: &Store, at: chrono::DateTime<chrono::Utc>, used: u32,
    resets_at: chrono::DateTime<chrono::Utc>)
{
    let ctx = ObservationContext {
        provider_id: "anthropic".into(),
        account_scope_ref: "sub".into(),
        source_version: None,
        attribution: Attribution::Exclusive,
        observed_at: at,
    };
    let statusline = shenko_quota::from_statusline(
        &ctx,
        &format!(r#"{{"rate_limits":{{"five_hour":{{"used_percentage":{used},"resets_at":{}}}}}}}"#, resets_at.timestamp()),
        true,
    );
    store.record_quota_snapshot(&statusline).unwrap();
    let headers = from_api_headers(&ctx, [
        ("anthropic-ratelimit-requests-limit", "1000"),
        ("anthropic-ratelimit-requests-remaining", "1000"),
        ("anthropic-ratelimit-requests-reset", "2099-01-01T00:00:00Z"),
    ]);
    store.record_quota_snapshot(&headers).unwrap();
}

/// Forecast every admitted source from its latest reading and decide, the
/// way the subject's quota gate does, recording each row.
fn plan_at(store: &Store, policy: &QuotaPolicy, at: chrono::DateTime<chrono::Utc>)
    -> (Vec<shenko_quota::QuotaForecast>, PolicyDecision)
{
    let strategies = shenko_quota::QuotaStrategies::baseline();
    let mut forecasts = Vec::new();
    for source in &policy.observation_sources {
        let snapshot = store
            .latest_quota_snapshot_for_source("anthropic", "sub", source.source_kind)
            .unwrap()
            .unwrap();
        let inputs = store.quota_forecast_inputs(&snapshot, source.clock_uncertainty).unwrap();
        let forecast = strategies
            .forecast(shenko_quota::ForecastRequest {
                snapshot: &snapshot,
                inputs: &inputs,
                assumptions: &HashMap::new(),
                now: at,
                options: source.options(),
            })
            .unwrap();
        store.record_quota_forecast(&forecast).unwrap();
        forecasts.push(forecast);
    }
    let decision = strategies
        .route(shenko_quota::RouteRequest {
            policy,
            forecasts: &forecasts,
            availability: &availability(),
            previous: None,
            work: None,
            now: at,
        })
        .unwrap();
    store.record_quota_decision(&decision).unwrap();
    (forecasts, decision)
}

/// Admit and arm one send under `decision` at `at`; returns its send id.
fn armed_send(store: &Store, policy: &QuotaPolicy, decision: &PolicyDecision,
    at: chrono::DateTime<chrono::Utc>) -> EntityId
{
    let request_id = EntityId::new();
    let send_id = EntityId::new();
    let receipt = store
        .admit_quota_send(request_id, policy, decision, send_id, &availability(), at)
        .unwrap();
    let AdmissionOutcome::Quota(admission) = receipt.outcome else {
        panic!("expected a fresh admission, got {:?}", receipt.outcome);
    };
    assert_eq!(admission.state, AdmissionState::Admitted, "{}", admission.reason);
    store.arm_quota_send(request_id, &admission).unwrap();
    send_id
}

fn attempt_rows(dir: &std::path::Path, send_id: EntityId) -> Vec<(String, Option<i64>)> {
    let conn = rusqlite::Connection::open(dir.join("quota.db")).unwrap();
    let mut stmt = conn
        .prepare("SELECT data, ended_by_ns FROM quota_attempts WHERE request_id=?1 ORDER BY window_key")
        .unwrap();
    stmt.query_map([send_id.to_string()], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// Provider-terminal evidence for one send lands on every bound window in
/// one commit: measured windows settle, unmeasured ones keep their unknown
/// amount, and all carry the same end. The first end is final.
#[test]
fn send_terminal_ends_every_window_in_one_commit() {
    let dir = tmp_dir();
    let store = Store::open(dir.join("quota.db"), dir.join("cas")).unwrap();
    let policy = subscription_policy();
    let start = period_start();
    store.record_quota_policy(&policy, start).unwrap();
    observe_period(&store, start, 10, start + chrono::Duration::hours(5));
    let (_, decision) = plan_at(&store, &policy, start);
    let send = armed_send(&store, &policy, &decision, start);
    let unmeasured = armed_send(&store, &policy, &decision, start);

    let by = start + chrono::Duration::minutes(1);
    let measured = [(window("api:requests"), Range::point(1.0).unwrap())];
    let receipt = store.record_quota_send_terminal(send, by, &measured).unwrap();
    let rows = attempt_rows(&dir, send);
    assert_eq!(rows.len(), 2);
    for (data, ended_by_ns) in &rows {
        let attempt: shenko_quota::LocalAttempt = serde_json::from_str(data).unwrap();
        let ended = attempt.ended.expect("every bound window is ended");
        assert_eq!(ended, shenko_quota::AttemptEnded { by, commit: receipt.commit_ref });
        assert_eq!(*ended_by_ns, by.timestamp_nanos_opt());
        match attempt.window_key.as_str() {
            "api:requests" => assert_eq!((attempt.billing, attempt.cost), (shenko_quota::AttemptBilling::Settled,
                Range::point(1.0).unwrap())),
            _ => assert_eq!((attempt.billing, attempt.cost), (shenko_quota::AttemptBilling::Unknown,
                Range::point(1.0).unwrap())),
        }
    }
    // A replay at a later time neither moves the end nor commits again.
    let replay = store
        .record_quota_send_terminal(send, by + chrono::Duration::hours(1), &measured)
        .unwrap();
    assert!(replay.updated.is_empty());
    assert_eq!(attempt_rows(&dir, send), rows);
    // A different measurement of an ended attempt is a conflict, not a rewrite.
    assert!(store
        .record_quota_send_terminal(send, by, &[(window("api:requests"), Range::point(2.0).unwrap())])
        .is_err());
    assert_eq!(attempt_rows(&dir, send), rows);
    // Nothing measured: the amount stays unknown, the end is still recorded.
    store.record_quota_send_terminal(unmeasured, by, &[]).unwrap();
    for (data, _) in attempt_rows(&dir, unmeasured) {
        let attempt: shenko_quota::LocalAttempt = serde_json::from_str(&data).unwrap();
        assert_eq!(attempt.billing, shenko_quota::AttemptBilling::Unknown);
        assert!(attempt.ended.is_some());
    }
    // Only a window bound to the send can be measured, and only an armed
    // send has rows to end.
    let other = armed_send(&store, &policy, &decision, start);
    assert!(store
        .record_quota_send_terminal(other, by, &[(window("seven_day"), Range::point(1.0).unwrap())])
        .is_err());
    assert!(attempt_rows(&dir, other).iter().all(|(data, ended)| ended.is_none() && !data.contains("ended")));
    assert!(store.record_quota_send_terminal(EntityId::new(), by, &[]).is_err());
    let _ = std::fs::remove_dir_all(dir);
}

/// Across three five-hour periods each new period's plan counts only its
/// own cost: attempts the provider finished before the announced reset stop
/// charging later periods, the attempt without terminal evidence keeps
/// charging, and recorded forecasts and decisions stop growing with history.
#[test]
fn each_fixed_period_counts_only_its_own_attempts() {
    let dir = tmp_dir();
    let store = Store::open(dir.join("quota.db"), dir.join("cas")).unwrap();
    let policy = subscription_policy();
    let start = period_start();
    store.record_quota_policy(&policy, start).unwrap();
    let five_hours = chrono::Duration::hours(5);
    let five_hour = |decision: &PolicyDecision| decision.constraints.iter()
        .find(|constraint| constraint.window.window_key == "five_hour")
        .and_then(|constraint| constraint.available)
        .expect("five_hour constraint");
    let mut sizes = Vec::new();
    let mut ended_sends: Vec<EntityId> = Vec::new();
    for (period, sends) in [(0i32, 6), (1, 12), (2, 24)] {
        let at = start + five_hours * period + chrono::Duration::hours(1);
        let resets_at = start + five_hours * (period + 1);
        observe_period(&store, at, 10, resets_at);
        let (forecasts, decision) = plan_at(&store, &policy, at);
        // 100 − 10 reported − 1 for the send that never reached a terminal
        // result (from period 0 on): earlier periods' finished sends are gone.
        let expected = if period == 0 { 90.0 } else { 89.0 };
        assert_eq!(five_hour(&decision), expected, "period {period}");
        assert!(forecasts.iter().flat_map(|f| &f.windows).all(|w| w.accounted_attempts.is_empty()));
        assert!(decision.constraints.iter().all(|c| c.accounted_attempts.is_empty() && c.local_ledger_commit.is_some()));
        sizes.push((serde_json::to_string(&forecasts).unwrap().len(), serde_json::to_string(&decision).unwrap().len()));
        if period == 2 {
            // Only rows that may still charge the period are read: the open
            // send; the finished ones lie before the recorded floor.
            let statusline = store
                .latest_quota_snapshot_for_source("anthropic", "sub", SourceKind::CliStatusline)
                .unwrap()
                .unwrap();
            let inputs = store.quota_forecast_inputs(&statusline, PERIOD_CLOCK_UNCERTAINTY).unwrap();
            assert_eq!(inputs.period_floors.get("five_hour"), Some(&(start + five_hours * 2)));
            assert_eq!(inputs.attempts.len(), 1);
            assert_eq!(inputs.local_ledger_commit.unwrap().seq.0, store.current_commit_seq().unwrap());
            // A row whose end exists only in its JSON (as a replicated row
            // has) is read, and the forecast rule still places it earlier.
            let conn = rusqlite::Connection::open(dir.join("quota.db")).unwrap();
            conn.execute("UPDATE quota_attempts SET ended_by_ns=NULL WHERE request_id=?1",
                [ended_sends[0].to_string()]).unwrap();
            let inputs = store.quota_forecast_inputs(&statusline, PERIOD_CLOCK_UNCERTAINTY).unwrap();
            assert_eq!(inputs.attempts.len(), 2);
            let (_, replanned) = plan_at(&store, &policy, at);
            assert_eq!(five_hour(&replanned), 89.0);
        }
        for index in 0..sends {
            let send = armed_send(&store, &policy, &decision, at);
            if period == 0 && index == 0 {
                // Disconnected: the provider may still bill it, in any period.
                continue;
            }
            store
                .record_quota_send_terminal(send, at + chrono::Duration::minutes(1),
                    &[(window("api:requests"), Range::point(1.0).unwrap())])
                .unwrap();
            ended_sends.push(send);
        }
        if period == 1 {
            // Within the period its own finished sends still charge it.
            let (_, mid) = plan_at(&store, &policy, at + chrono::Duration::minutes(2));
            assert_eq!(five_hour(&mid), 89.0 - 12.0);
        }
    }
    // The recorded rows do not grow with the attempt history.
    let (first, last) = (sizes[1], sizes[2]);
    assert!(last.0 <= first.0 + 64 && last.1 <= first.1 + 64, "{sizes:?}");
    // Only working provider readings of fixed periods announce a period end.
    let conn = rusqlite::Connection::open(dir.join("quota.db")).unwrap();
    let ends: i64 = conn.query_row("SELECT count(*) FROM quota_period_ends", [], |r| r.get(0)).unwrap();
    assert_eq!(ends, 3);
    // A boundary the ledger cannot store exactly gives that window no floor
    // instead of rejecting the whole reading.
    let at = start + five_hours * 2 + chrono::Duration::hours(2);
    let statusline = shenko_quota::from_statusline(
        &ObservationContext {
            provider_id: "anthropic".into(),
            account_scope_ref: "sub".into(),
            source_version: None,
            attribution: Attribution::Exclusive,
            observed_at: at,
        },
        &format!(r#"{{"rate_limits":{{"five_hour":{{"used_percentage":10,"resets_at":{}}},"seven_day":{{"used_percentage":10,"resets_at":32503680000}}}}}}"#,
            (start + five_hours * 3).timestamp()),
        true,
    );
    store.record_quota_snapshot(&statusline).unwrap();
    let inputs = store.quota_forecast_inputs(&statusline, PERIOD_CLOCK_UNCERTAINTY).unwrap();
    assert_eq!(inputs.period_floors.get("five_hour"), Some(&(start + five_hours * 2)));
    assert!(!inputs.period_floors.contains_key("seven_day"));
    let _ = std::fs::remove_dir_all(dir);
}

/// Attempt rows armed before ends were recorded get an end only from the
/// durable provider-terminal evidence of their own send: the subject's
/// request terminal that names the send, at its commit time. A send the
/// terminal does not name, and a send whose outcome stayed unknown, keep
/// charging every later period. A request that ended before the provider was
/// reached releases exactly its own send.
#[test]
fn legacy_attempts_end_only_from_durable_provider_terminal_evidence() {
    use chrono::{SubsecRound, Utc};
    use shenko_store::subject_request::{SubjectRequestAttempt, SubjectRequestState, SubjectRequestTerminal};
    use shenko_types::commit::CommitRef;
    use shenko_types::ids::LedgerSeq;
    for (kind, status) in [("provider_terminal", "success"), ("unknown", "failed"), ("never_dispatched", "unavailable")] {
        let unsent = kind == "never_dispatched";
        let (dir, store, agent_id) = initialized_subject();
        let policy = subscription_policy();
        // Real clock: the evidence commit time is the store's own.
        let base = Utc::now().trunc_subsecs(0);
        store.record_quota_policy(&policy, base).unwrap();
        observe_period(&store, base, 10, base + chrono::Duration::hours(1));
        let (_, decision) = plan_at(&store, &policy, base);
        let (head, planned) = store.load_subject(agent_id).unwrap();
        let preparing = preparing_step(&store, &head, planned);
        // Two armed sends of one request; the step dispatches the first.
        let request_id = EntityId::new();
        let sends = [EntityId::new(), EntityId::new()];
        for send in sends {
            let receipt = store
                .admit_quota_send(request_id, &policy, &decision, send, &availability(), base)
                .unwrap();
            let AdmissionOutcome::Quota(admission) = receipt.outcome else {
                panic!("expected a fresh admission, got {:?}", receipt.outcome);
            };
            assert_eq!(admission.state, AdmissionState::Admitted, "{}", admission.reason);
            store.arm_quota_send(request_id, &admission).unwrap();
        }
        let mut awaiting = preparing.clone();
        awaiting.state = SubjectStepState::AwaitingModel;
        awaiting.record_revision = RecordRevision(2);
        awaiting.active_request_id = Some(request_id);
        let attempt = SubjectRequestAttempt {
            schema_version: 1,
            request_id,
            attempt_id: EntityId::new(),
            agent_id,
            step_id: awaiting.step_id,
            send_id: Some(sends[0]),
            state: SubjectRequestState::Armed,
            input_plan_ref: awaiting.input_plan_ref.clone().unwrap(),
            payload_digest: shenko_types::object::Digest::blake3(b"payload"),
            provider_binding_digest: shenko_types::object::Digest::blake3(b"binding"),
            terminal: None,
            resolved_terminal: None,
            created_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
        };
        store
            .upsert_step_arming_request(&awaiting, &head, preparing.record_revision, Some(sends[0]), &attempt)
            .unwrap();
        if !unsent { store.mark_subject_request_dispatched(request_id).unwrap(); }
        let before = Utc::now().trunc_subsecs(0);
        store
            .record_subject_request_terminal(request_id, &SubjectRequestTerminal {
                outcome: serde_json::json!({"status": status, "termination": {"kind": kind}}),
                result_ref: None,
                recorded_commit: CommitRef::new(EntityId::nil(), LedgerSeq::ZERO),
            })
            .unwrap();
        assert!(store.release_unsent_quota_send(request_id, sends[1]).is_err(), "{kind}");
        let released = store.release_unsent_quota_send(request_id, sends[0]);
        assert_eq!(released.is_ok_and(|released| released), unsent, "{kind}");
        // A ledger from before attempt ends: every row here predates them.
        drop(store);
        rusqlite::Connection::open(dir.join("head.db"))
            .unwrap()
            .execute("DELETE FROM quota_legacy_attempt_ends", [])
            .unwrap();
        let store = Store::open(dir.join("head.db"), dir.join("cas")).unwrap();
        // The next period's reading, after the announced end has passed.
        observe_period(&store, base + chrono::Duration::hours(2), 10, base + chrono::Duration::hours(6));
        let statusline = store
            .latest_quota_snapshot_for_source("anthropic", "sub", SourceKind::CliStatusline)
            .unwrap()
            .unwrap();
        let inputs = store.quota_forecast_inputs(&statusline, PERIOD_CLOCK_UNCERTAINTY).unwrap();
        assert_eq!(inputs.period_floors.get("five_hour"), Some(&(base + chrono::Duration::hours(1))));
        let charged: Vec<EntityId> = inputs.attempts.iter()
            .filter(|attempt| attempt.window_key == "five_hour")
            .map(|attempt| attempt.request_id)
            .collect();
        let ended = kind == "provider_terminal";
        assert_eq!(charged, if ended || unsent { vec![sends[1]] } else { sends.to_vec() }, "{kind}");
        for attempt in store.quota_attempts("anthropic", "sub").unwrap() {
            assert_eq!(attempt.billing, shenko_quota::AttemptBilling::Unknown, "no cost is measured");
            match attempt.ended {
                Some(end) => {
                    assert!(ended && attempt.request_id == sends[0], "{kind}: {attempt:?}");
                    assert!(end.by > before && end.by <= Utc::now() + chrono::Duration::seconds(1));
                }
                None => assert!(!ended || attempt.request_id == sends[1], "{kind}: {attempt:?}"),
            }
        }
        // Reconciliation runs once: a second forecast writes nothing.
        let head_seq = store.current_commit_seq().unwrap();
        store.quota_forecast_inputs(&statusline, PERIOD_CLOCK_UNCERTAINTY).unwrap();
        assert_eq!(store.current_commit_seq().unwrap(), head_seq);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }
}
