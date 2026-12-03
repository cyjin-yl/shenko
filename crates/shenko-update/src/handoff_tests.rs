//! Regressions for the smoke-admission defect: a candidate whose smoke
//! report did not pass must never become activatable. `prepare` refuses it
//! before any activation record exists, `activate` re-reads the sealed
//! evidence before quiescing, and `rollback` smokes the retained executable
//! under the same rule. In every refusal the working runtime's selector,
//! generation and subject head are exactly what they were before.
//!
//! Contract basis — docs/specs/self-update.md: "`launch_smoke` actually
//! executes the selected candidate artifact against its copy. A
//! missing/malformed manifest, failed command or failed report is an
//! error", and "the previous executable is smoke-launched again against
//! that copy".

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use shenko_types::authority::{
    CommitAdmission, CommitAuthorityGrant, CommitAuthorityGuard, CommitAuthorityProvider,
    CommitAuthorityStamp,
};
use shenko_types::ids::{BranchId, LedgerSeq};
use shenko_types::subject::{GenesisRef, SubjectGenesis, SubjectStep, SubjectStepState};
use shenko_types::task::{DispatchEligibility, TaskRecord};

use super::*;
#[cfg(unix)]
use crate::test_evidence::FixtureEvidence;

/// An explicit local-installation authority: no committed node claim, a
/// present local-branch binding, stable across every re-read so authority
/// comparisons never fire inside these tests.
struct FixtureAuthority;

impl PrimaryClaimSource for FixtureAuthority {
    fn committed_primary_claim(&self) -> Result<Option<PrimaryClaim>> {
        Ok(None)
    }

    fn local_branch_authority(&self) -> Result<Option<serde_json::Value>> {
        Ok(Some(serde_json::json!({ "local_installation": true })))
    }

    fn authority_snapshot_under(&self, _permit: &InstallationPermit) -> Result<serde_json::Value> {
        Ok(authority_json())
    }
}

fn authority_json() -> serde_json::Value {
    serde_json::json!({
        "primary_claim": null,
        "local_branch": { "local_installation": true },
    })
}

struct FixtureControllerAuthority(CommitAuthorityStamp);

impl CommitAuthorityGuard for FixtureControllerAuthority {
    fn stamp(&self) -> Option<&CommitAuthorityStamp> {
        Some(&self.0)
    }
}

impl CommitAuthorityProvider for FixtureControllerAuthority {
    fn source_id(&self) -> &str {
        &self.0.source_id
    }

    fn prepare(&self, _: &CommitAdmission) -> std::result::Result<Option<CommitAuthorityGrant>, ShenkoError> {
        Ok(None)
    }

    fn acquire(&self, _: Option<&CommitAuthorityGrant>) -> std::result::Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
        Ok(Box::new(Self(self.0.clone())))
    }
}

/// One throwaway installation: a live slot with a real genesis store, the
/// shared CAS, the committed genesis selector at revision 0 and the sealed
/// route authority naming a real retained executable.
struct Installation {
    data_dir: PathBuf,
    live_slot: PathBuf,
    store: Arc<Store>,
    service: UpdateService,
    agent_id: EntityId,
    generation: RuntimeGeneration,
}

impl Installation {
    fn cleanup(self) {
        let dir = self.data_dir.clone();
        drop(self);
        let _ = fs::remove_dir_all(dir);
    }
}

fn seal(store: &Store, value: &serde_json::Value) -> ObjectRef {
    store
        .cas
        .seal_object(
            &serde_json::to_vec(value).unwrap(),
            "application/json",
            "test",
            "json",
            1,
        )
        .unwrap()
        .object
}

fn state_copy_json(slot_dir: &Path, generation: &RuntimeGeneration) -> serde_json::Value {
    serde_json::json!({
        "schema_version": 1,
        "generation": generation.0,
        "slot_dir": slot_dir.to_string_lossy(),
        "db_path": slot_dir.join(SLOT_DB_FILENAME).to_string_lossy(),
        "watermark": null,
    })
}

fn installation() -> Installation {
    let data_dir = std::env::temp_dir().join(format!("shenko-update-smoke-{}", EntityId::new()));
    // The live slot sits where the launcher layout allows one and is named
    // by the installation's current-slot pointer, as in a real install.
    let live_slot = data_dir.join("versions").join("live");
    fs::create_dir_all(&live_slot).unwrap();
    let cas_dir = data_dir.join("cas");
    let store = Arc::new(Store::open(live_slot.join(SLOT_DB_FILENAME), cas_dir).unwrap());
    slots::publish_current_slot(&data_dir, &live_slot).unwrap();
    let ledger_id = store.ledger.ledger_id();
    let generation = RuntimeGeneration::default();

    // The retained executable of the genesis generation: a real program that
    // answers the bounded smoke command for this generation, so a rollback
    // can smoke-launch the retained closure exactly like a forward candidate.
    let executable = write_executable(&data_dir, "shenko-program", &smoke_script(&generation.0));

    let agent_id = EntityId::new();
    let genesis_id = EntityId::new();
    let installation_id = EntityId::new();
    let seed_manifest = seal(
        &store,
        &serde_json::json!({ "kind": "seed_manifest", "complete_product_seed": false }),
    );
    let genesis = SubjectGenesis {
        genesis_id,
        subject_id: agent_id,
        bootstrap_id: EntityId::new(),
        launch_id: EntityId::new(),
        seed_manifest_ref: seed_manifest.clone(),
        initial_profile_ref: seal(&store, &serde_json::json!({ "kind": "model_profile" })),
        home_manifest_ref: seal(&store, &serde_json::json!({ "kind": "home" })),
        bootstrap_event_ref: seal(
            &store,
            &serde_json::json!({
                "event": "bootstrap",
                "kind": "genesis",
                "installation_id": installation_id,
                "seed_manifest_ref": seed_manifest,
            }),
        ),
        created_commit: CommitRef::new(ledger_id, LedgerSeq(0)),
    };
    let first_step_id = EntityId::new();
    let head = SubjectBranchHead { branch_origin: None,
        agent_id,
        branch_id: BranchId::new(),
        subject_root_task_id: EntityId::new(),
        controller_epoch: ControllerEpoch(1),
        software_generation: generation.clone(),
        genesis_ref: GenesisRef { ledger_id, genesis_id },
        committed_step_no: 0,
        committed_step_id: None,
        committed_at: CommitRef::new(ledger_id, LedgerSeq(0)),
        next_step_id: first_step_id,
        mode: SubjectMode::Active,
        mode_reason_ref: None,
        record_revision: RecordRevision(0),
    };
    let first_step = SubjectStep {
        step_id: first_step_id,
        branch_id: head.branch_id.clone(),
        step_no: 1,
        expected_parent_commit: genesis.created_commit,
        controller_epoch: ControllerEpoch(1),
        software_generation: generation.clone(),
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
    let state_ref = seal(&store, &state_copy_json(&live_slot, &generation));
    let route_ref = seal(
        &store,
        &serde_json::to_value(RouteAuthority {
            schema_version: RouteAuthority::SCHEMA_VERSION,
            agent_id,
            generation: generation.clone(),
            active_epoch: 1,
            selector_revision: 0,
            data_dir: data_dir.to_string_lossy().into_owned(),
            slot_dir: live_slot.to_string_lossy().into_owned(),
            artifact_path: executable.to_string_lossy().into_owned(),
            artifact_digest: Digest::blake3(&fs::read(&executable).unwrap()),
            launch_command: vec![
                executable.to_string_lossy().into_owned(),
                "--data-dir".to_string(),
                data_dir.to_string_lossy().into_owned(),
                "start".to_string(),
            ],
            primary_claim: None,
            activation_id: None,
        })
        .unwrap(),
    );
    let selector = ActivationSelector {
        agent_id,
        selector_revision: 0,
        active_epoch: 1,
        generation: generation.clone(),
        state_ref,
        origin: ActivationOrigin::Genesis {
            genesis_ref: GenesisRef { ledger_id, genesis_id },
        },
        route_authority_ref: route_ref,
    };
    let root_task = TaskRecord::subject_root(
        head.subject_root_task_id,
        agent_id,
        seed_manifest,
        genesis.created_commit,
    );
    store
        .initialize_genesis_with(&genesis, &head, &first_step, &root_task, Some(&selector))
        .unwrap();

    let service = UpdateService::new(
        data_dir.clone(),
        live_slot.clone(),
        store.clone(),
        Arc::new(HandoffParticipantRegistry::for_exclusively_owned_stopped_installation()),
        Arc::new(crate::build::CargoBuildProvider::default()),
    )
    .with_claim_source(Arc::new(FixtureAuthority));
    Installation {
        data_dir,
        live_slot,
        store,
        service,
        agent_id,
        generation,
    }
}

/// The working runtime is still the committed genesis generation: the
/// selector never moved and the subject head is active and unpaused.
fn assert_working_runtime_intact(fixture: &Installation) {
    let selector = fixture
        .store
        .activation_selector(fixture.agent_id)
        .unwrap()
        .expect("the committed selector must still exist");
    assert_eq!(selector.selector_revision, 0);
    assert_eq!(selector.generation, fixture.generation);
    let (head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    assert_eq!(head.mode, SubjectMode::Active);
    assert_eq!(head.software_generation, fixture.generation);
}

/// The canonical candidate slot directory for a generation, exactly where
/// `copy_slot` publishes and `activate_inner` opens the candidate store.
fn candidate_slot(fixture: &Installation, generation: &RuntimeGeneration) -> PathBuf {
    slots::SlotLayout::new(fixture.data_dir.clone()).slot_dir(generation)
}

struct FixturePreparation<'a> {
    smoke: Option<ObjectRef>,
    program: Option<(&'a Path, Digest)>,
}

/// An activation record shaped like the ones `prepare` creates, over real
/// sealed references, with a caller-chosen phase and smoke evidence.
fn activation_record(
    fixture: &Installation,
    from_generation: &RuntimeGeneration,
    to_generation: &RuntimeGeneration,
    from_slot: &Path,
    to_slot: &Path,
    phase: ActivationPhase,
    preparation: FixturePreparation<'_>,
) -> ActivationRecord {
    let FixturePreparation { smoke: smoke_evidence_ref, program: prepared_program } = preparation;
    ActivationRecord {
        activation_id: EntityId::new(),
        agent_id: fixture.agent_id,
        from_generation: from_generation.clone(),
        to_generation: to_generation.clone(),
        from_state_ref: seal(&fixture.store, &state_copy_json(from_slot, from_generation)),
        to_state_ref: seal(&fixture.store, &state_copy_json(to_slot, to_generation)),
        migrator_ref: delta_migrator_ref(),
        recovery_closure_ref: seal(
            &fixture.store,
            &serde_json::json!({
                "schema_version": 1,
                "authority": authority_json(),
                "from_slot": from_slot,
                "to_slot": to_slot,
                "to_artifact": prepared_program.map(|(path, digest)|
                    serde_json::json!({ "path": path, "digest": digest })),
            }),
        ),
        contract_revision: "shenko.update.activation/v1".to_string(),
        phase,
        w0: None,
        w1: None,
        imported_through: None,
        ingress_cursors_ref: None,
        evidence_cursors_ref: None,
        pending_operations_ref: None,
        inference_allocations_ref: None,
        expected_selector_revision: 0,
        target_epoch: 2,
        smoke_evidence_ref,
        rollback_plan_ref: seal(&fixture.store, &serde_json::json!({ "schema_version": 1, "steps": [] })),
        last_error_ref: None,
        record_revision: 0,
        expected_primary_claim: None,
    }
}

/// Commit only the successor's real selector transaction. The source keeps
/// its old selection and paused boundary until the caller runs recovery.
fn commit_fixture_successor(
    source: &Installation,
    generation: &RuntimeGeneration,
) -> (Installation, ActivationRecord, EntityId) {
    let selected = source.store.activation_selector(source.agent_id).unwrap().unwrap();
    let request_id = EntityId::new();
    source.store.request_subject_quiesce(source.agent_id, request_id).unwrap();
    let (head, _) = source.store.load_subject(source.agent_id).unwrap();
    source.store.pause_subject_at_boundary(&head).unwrap().expect("the source must pause");
    let target = candidate_slot(source, generation);
    let mut record = activation_record(
        source, &selected.generation, generation, &source.live_slot, &target,
        ActivationPhase::Handoff, FixturePreparation { smoke: None, program: None },
    );
    record.expected_selector_revision = selected.selector_revision;
    record.target_epoch = selected.active_epoch + 1;
    let record = source.store.create_activation_record(&record).unwrap();

    // Keep the actual retained executable and source manifest available to
    // the same rollback driver used by a real offline helper.
    let route: RouteAuthority = serde_json::from_slice(
        &source.store.cas.read_object(&selected.route_authority_ref.digest).unwrap(),
    ).unwrap();
    slots::write_slot_manifest(&source.live_slot, &slots::SlotManifest {
        schema_version: slots::SlotManifest::SCHEMA_VERSION,
        generation: selected.generation.0.clone(),
        cas_dir: source.data_dir.join("cas").to_string_lossy().into_owned(),
        artifact_path: Some(route.artifact_path), artifact_digest: Some(route.artifact_digest),
        copied_through_seq: None, created_at: "2026-11-02T00:00:00Z".into(),
    }).unwrap();
    let live = AbSlot {
        generation: selected.generation.clone(), slot_dir: source.live_slot.clone(),
        db_path: source.live_slot.join(SLOT_DB_FILENAME), cas_dir: source.data_dir.join("cas"),
        artifact_path: None, artifact_digest: None, is_active: true,
    };
    let slot = slots::copy_slot(&live, &SlotLayout::new(source.data_dir.clone()), generation).unwrap();
    let program = write_executable(&slot.slot_dir, "candidate-program", &smoke_script(&generation.0));
    let digest = Digest::blake3(&fs::read(&program).unwrap());
    let mut manifest = slots::read_slot_manifest(&slot.slot_dir).unwrap();
    manifest.artifact_path = Some(program.to_string_lossy().into_owned());
    manifest.artifact_digest = Some(digest.clone());
    slots::write_slot_manifest(&slot.slot_dir, &manifest).unwrap();
    let store = Arc::new(Store::open(slot.db_path, source.data_dir.join("cas")).unwrap());
    let route = seal(&store, &serde_json::to_value(RouteAuthority {
        schema_version: RouteAuthority::SCHEMA_VERSION,
        agent_id: source.agent_id, generation: generation.clone(),
        active_epoch: record.target_epoch, selector_revision: selected.selector_revision + 1,
        data_dir: source.data_dir.to_string_lossy().into_owned(),
        slot_dir: slot.slot_dir.to_string_lossy().into_owned(),
        artifact_path: program.to_string_lossy().into_owned(), artifact_digest: digest,
        launch_command: vec![program.to_string_lossy().into_owned(), "--data-dir".into(),
            source.data_dir.to_string_lossy().into_owned(), "start".into()],
        primary_claim: None, activation_id: Some(record.activation_id),
    }).unwrap());
    let next = ActivationSelector {
        agent_id: source.agent_id, selector_revision: selected.selector_revision + 1,
        active_epoch: record.target_epoch, generation: generation.clone(),
        state_ref: record.to_state_ref.clone(),
        origin: ActivationOrigin::Activation { activation_id: record.activation_id },
        route_authority_ref: route,
    };
    let mut copied = store.activation_record(record.activation_id).unwrap().unwrap();
    let watermark = CommitRef::new(source.store.ledger.ledger_id(),
        LedgerSeq(source.store.current_commit_seq().unwrap()));
    copied.w1 = Some(watermark);
    copied.imported_through = Some(watermark);
    let (_, committed, _) = store.activate_successor(selected.selector_revision, &next, &copied).unwrap();
    let service = UpdateService::new(
        source.data_dir.clone(), slot.slot_dir.clone(), Arc::clone(&store),
        Arc::new(HandoffParticipantRegistry::for_exclusively_owned_stopped_installation()),
        Arc::new(crate::build::CargoBuildProvider::default()),
    ).with_claim_source(Arc::new(FixtureAuthority));
    (Installation {
        data_dir: source.data_dir.clone(), live_slot: slot.slot_dir, store, service,
        agent_id: source.agent_id, generation: generation.clone(),
    }, committed, request_id)
}

fn record_fixture_launch(fixture: &Installation, slot: &Path) {
    let selector = fixture.store.activation_selector(fixture.agent_id).unwrap().unwrap();
    let launch_id = EntityId::new();
    fixture.store.record_activation_launch(launch_id, &selector, &serde_json::json!({
        "launch_id": launch_id,
        "slot_dir": slot,
        "generation": selector.generation,
        "selector_revision": selector.selector_revision,
        "selector_epoch": selector.active_epoch,
        "origin": selector.origin,
        "read_only": false,
    })).unwrap();
}

fn activate_fixture_controller(fixture: &Installation) -> ActivationSelector {
    let (head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    fixture.store.attach_commit_authority(Arc::new(FixtureControllerAuthority(CommitAuthorityStamp {
        source_id: "fixture-controller".into(),
        holder_id: EntityId::new(),
        subject_id: fixture.agent_id,
        branch_id: head.branch_id.clone(),
        revision: Digest::blake3(b"fixture-controller"),
    }))).unwrap();
    fixture.store.activate_runtime_authority(&head).unwrap();
    fixture.store.activation_selector(fixture.agent_id).unwrap().unwrap()
}

fn smoke_report(
    generation: &RuntimeGeneration,
    passed: bool,
    exit_code: i32,
    checks: Vec<smoke::SmokeCheckOutcome>,
) -> SmokeReport {
    SmokeReport {
        schema_version: smoke::SMOKE_SCHEMA_VERSION,
        generation: generation.0.clone(),
        checks,
        passed,
        exit_code,
        stdout_tail: String::new(),
        stderr_tail: String::new(),
        launched_at: "2026-11-02T00:00:00Z".to_string(),
    }
}

fn write_executable(dir: &Path, name: &str, script: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(&path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&path, permissions).unwrap();
    }
    path
}

/// A real program that answers the bounded candidate smoke command for one
/// generation: it prints the report the candidate itself would print and
/// exits zero. It never drives a subject or sends an outbox message.
fn smoke_script(generation: &str) -> String {
    let report = serde_json::json!({
        "schema_version": smoke::SMOKE_SCHEMA_VERSION,
        "generation": generation,
        "checks": [{ "name": "state_copy", "passed": true, "detail": null }],
        "passed": true,
        "exit_code": 0,
        "stdout_tail": "",
        "stderr_tail": "",
        "launched_at": "2026-11-02T00:00:00Z",
    });
    format!("#!/bin/sh\ncat <<'SHENKO_SMOKE_EOF'\n{report}\nSHENKO_SMOKE_EOF\nexit 0\n")
}

/// A failed smoke outcome — non-zero exit, no usable report, or an
/// explicit `passed: false` — refuses the prepare before an activation
/// record exists. A missing report is never treated as a pass and a failed
/// report is never fabricated into one.
#[tokio::test]
#[cfg(unix)]
async fn prepare_refuses_a_candidate_whose_smoke_did_not_pass() {
    let mut evidence = FixtureEvidence::new("refused-prebuilt-observations").unwrap();
    let fixture = installation();
    evidence.watch_installation(&fixture.data_dir);
    let failed_report = serde_json::to_string(&smoke_report(
        &RuntimeGeneration::new("gen-failed-report"),
        false,
        0,
        vec![smoke::SmokeCheckOutcome {
            name: "state_copy".to_string(),
            passed: false,
            detail: Some("the candidate state copy did not open".to_string()),
        }],
    ))
    .unwrap();
    let report_path = fixture.data_dir.join("failed-report.json");
    fs::write(&report_path, &failed_report).unwrap();
    let cases: Vec<(&str, String, &str)> = vec![
        (
            "nonzero-exit-no-report",
            "#!/bin/sh\nexit 3\n".to_string(),
            "exit code 3",
        ),
        (
            "unreadable-report",
            "#!/bin/sh\necho not-a-report\nexit 0\n".to_string(),
            "did not print a readable smoke report",
        ),
        (
            "failed-report",
            format!("#!/bin/sh\ncat '{}'\nexit 0\n", report_path.display()),
            "state_copy",
        ),
    ];
    let mut refused_generations = Vec::new();
    for (name, script, detail) in cases {
        let candidate = write_executable(&fixture.data_dir, name, &script);
        evidence.file("original-prebuilt-candidate", &candidate);
        let prepared = fixture
            .service
            .prepare(PrepareRequest {
                agent_id: fixture.agent_id,
                generation: RuntimeGeneration::new(format!("gen-{name}")),
                source: CandidateSource::Prebuilt { path: candidate },
                primary_claim: None,
            })
            .await;
        evidence.record("original-prepare-result", &serde_json::json!({
            "case": name, "result_debug": format!("{prepared:?}"),
            "original_error": prepared.as_ref().err().map(|error| format!("{error:#}")),
        }));
        let error = prepared.unwrap_err();
        let UpdateError::SmokeFailed(message) = &error else {
            panic!("expected SmokeFailed for {name}, got {error:?}");
        };
        assert!(
            message.contains(detail),
            "the refusal for {name} must name the failed smoke outcome, got: {message}"
        );
        assert!(
            fixture
                .store
                .activation_records(fixture.agent_id)
                .unwrap()
                .is_empty(),
            "a refused candidate must never create an activation record"
        );
        assert_working_runtime_intact(&fixture);
        refused_generations.push(format!("gen-{name}"));
    }
    let retained = verify_refused_build_observations_after_reopen(fixture, &refused_generations, evidence);
    assert!(retained.is_ok(), "refused build observation was not retained: {retained:?}");
}

/// An activation record that reaches `activate` with a saved smoke report
/// that failed — e.g. written by an older build or by direct durable
/// manipulation — is refused before the subject is quiesced: the phase is
/// not enough, the sealed evidence itself must say the candidate passed.
#[tokio::test]
async fn activate_refuses_a_saved_smoke_report_that_failed() {
    let fixture = installation();
    let target = RuntimeGeneration::new("gen-b");
    let evidence = seal(
        &fixture.store,
        &serde_json::to_value(smoke_report(
            &target,
            false,
            2,
            vec![smoke::SmokeCheckOutcome {
                name: "state_copy".to_string(),
                passed: false,
                detail: Some("the candidate state copy did not open".to_string()),
            }],
        ))
        .unwrap(),
    );
    let record = activation_record(
        &fixture,
        &fixture.generation,
        &target,
        &fixture.live_slot,
        &candidate_slot(&fixture, &target),
        ActivationPhase::Smoke,
        FixturePreparation { smoke: Some(evidence), program: None },
    );
    fixture.store.create_activation_record(&record).unwrap();

    let error = fixture
        .service
        .activate(record.activation_id, 0)
        .await
        .unwrap_err();
    let UpdateError::SmokeFailed(message) = &error else {
        panic!("expected SmokeFailed, got {error:?}");
    };
    assert!(
        message.contains("did not pass") && message.contains("state_copy"),
        "the refusal must name the saved smoke outcome, got: {message}"
    );
    let record = fixture
        .store
        .activation_record(record.activation_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        record.phase,
        ActivationPhase::Abandoned,
        "the refused activation is abandoned with its error retained"
    );
    assert!(record.last_error_ref.is_some());
    assert_working_runtime_intact(&fixture);
    fixture.cleanup();
}

/// A Smoke-phase record without any saved report is refused the same way:
/// a missing report is never a pass.
#[tokio::test]
async fn activate_refuses_a_record_without_smoke_evidence() {
    let fixture = installation();
    let target = RuntimeGeneration::new("gen-b");
    let record = activation_record(
        &fixture,
        &fixture.generation,
        &target,
        &fixture.live_slot,
        &candidate_slot(&fixture, &target),
        ActivationPhase::Smoke,
        FixturePreparation { smoke: None, program: None },
    );
    fixture.store.create_activation_record(&record).unwrap();

    let error = fixture
        .service
        .activate(record.activation_id, 0)
        .await
        .unwrap_err();
    let UpdateError::SmokeFailed(message) = &error else {
        panic!("expected SmokeFailed, got {error:?}");
    };
    assert!(
        message.contains("no saved smoke report"),
        "the refusal must name the missing report, got: {message}"
    );
    assert_working_runtime_intact(&fixture);
    fixture.cleanup();
}

/// Saved smoke evidence that actually passed is not refused by the gate:
/// the activation proceeds through the real hand-off machinery. The
/// fixture gives the candidate a real slot copy and manifest so the full
/// quiesce → catch-up → selector CAS can commit; if a later phase still
/// fails in this reduced fixture, the refusal is never about smoke.
#[tokio::test]
async fn activate_admits_a_saved_smoke_report_that_passed() {
    let fixture = installation();
    let target = RuntimeGeneration::new("gen-b");
    let slot = candidate_slot(&fixture, &target);
    fs::create_dir_all(&slot).unwrap();
    slots::backup_database(
        &fixture.live_slot.join(SLOT_DB_FILENAME),
        &slot.join(SLOT_DB_FILENAME),
    )
    .unwrap();
    let program = fixture.data_dir.join("candidate-b-program");
    fs::write(&program, b"candidate executable fixture\n").unwrap();
    slots::write_slot_manifest(
        &slot,
        &slots::SlotManifest {
            schema_version: slots::SlotManifest::SCHEMA_VERSION,
            generation: target.0.clone(),
            cas_dir: fixture.data_dir.join("cas").to_string_lossy().into_owned(),
            artifact_path: Some(program.to_string_lossy().into_owned()),
            artifact_digest: Some(Digest::blake3(&fs::read(&program).unwrap())),
            copied_through_seq: None,
            created_at: "2026-11-02T00:00:00Z".to_string(),
        },
    )
    .unwrap();
    let evidence = seal(
        &fixture.store,
        &serde_json::to_value(smoke_report(&target, true, 0, vec![])).unwrap(),
    );
    let record = activation_record(
        &fixture,
        &fixture.generation,
        &target,
        &fixture.live_slot,
        &candidate_slot(&fixture, &target),
        ActivationPhase::Smoke,
        FixturePreparation { smoke: Some(evidence), program: Some((program.as_path(), Digest::blake3(b"candidate executable fixture\n"))) },
    );
    fixture.store.create_activation_record(&record).unwrap();

    let outcome = fixture
        .service
        .activate(record.activation_id, 0)
        .await;
    match outcome {
        Ok(outcome) => {
            assert_eq!(outcome.selector.generation, target);
            assert_eq!(outcome.selector.selector_revision, 1);
            let selector = fixture
                .store
                .activation_selector(fixture.agent_id)
                .unwrap()
                .unwrap();
            assert_eq!(selector, outcome.selector);
        }
        Err(error) => {
            assert!(
                !matches!(error, UpdateError::SmokeFailed(_)),
                "a passed, generation-bound smoke report must not be refused, got {error:?}"
            );
            let record = fixture
                .store
                .activation_record(record.activation_id)
                .unwrap()
                .unwrap();
            assert_ne!(
                record.phase,
                ActivationPhase::Smoke,
                "the activation advanced past the smoke gate"
            );
        }
    }
    fixture.cleanup();
}

/// The retained previous executable is smoke-launched again before any
/// rollback record exists (docs/specs/self-update.md). A rollback candidate
/// that fails its smoke is refused; the selected generation, the selector
/// revision and the resumed subject stay exactly as the working runtime
/// left them.
#[tokio::test]
#[cfg(unix)]
async fn rollback_refuses_a_retained_executable_whose_smoke_did_not_pass() {
    let fixture = installation();
    let previous_generation = RuntimeGeneration::new("gen-a");
    let previous_slot = fixture
        .data_dir
        .join("versions")
        .join(slots::sanitize_generation(&previous_generation));
    fs::create_dir_all(&previous_slot).unwrap();
    slots::backup_database(
        &fixture.live_slot.join(SLOT_DB_FILENAME),
        &previous_slot.join(SLOT_DB_FILENAME),
    )
    .unwrap();
    let retained = write_executable(&fixture.data_dir, "retained-a", "#!/bin/sh\nexit 5\n");
    slots::write_slot_manifest(
        &previous_slot,
        &slots::SlotManifest {
            schema_version: slots::SlotManifest::SCHEMA_VERSION,
            generation: previous_generation.0.clone(),
            cas_dir: fixture.data_dir.join("cas").to_string_lossy().into_owned(),
            artifact_path: Some(retained.to_string_lossy().into_owned()),
            artifact_digest: Some(Digest::blake3(&fs::read(&retained).unwrap())),
            copied_through_seq: None,
            created_at: "2026-11-02T00:00:00Z".to_string(),
        },
    )
    .unwrap();

    // The completed forward activation this rollback walks back. Its own
    // smoke evidence passed; the refusal must come from the rollback smoke
    // of the retained executable.
    let passed_evidence = seal(
        &fixture.store,
        &serde_json::to_value(smoke_report(&fixture.generation, true, 0, vec![])).unwrap(),
    );
    let record = activation_record(
        &fixture,
        &previous_generation,
        &fixture.generation,
        &previous_slot,
        &fixture.live_slot,
        ActivationPhase::Activated,
        FixturePreparation { smoke: Some(passed_evidence), program: None },
    );
    fixture.store.create_activation_record(&record).unwrap();

    let retained_before = {
        let conn = rusqlite::Connection::open_with_flags(previous_slot.join(SLOT_DB_FILENAME),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        (
            conn.query_row("SELECT data FROM subject_branch_heads WHERE agent_id=?1",
                [fixture.agent_id.to_string()], |row| row.get::<_, String>(0)).unwrap(),
            shenko_store::activation::read_selector(&conn, fixture.agent_id).unwrap(),
        )
    };
    let error = fixture
        .service
        .rollback(record.activation_id, 0)
        .await
        .unwrap_err();
    let UpdateError::SmokeFailed(message) = &error else {
        panic!("expected SmokeFailed, got {error:?}");
    };
    assert!(
        message.contains("exit code 5") && message.contains("did not print a readable smoke report"),
        "the refusal must name the rollback smoke outcome, got: {message}"
    );
    let records = fixture.store.activation_records(fixture.agent_id).unwrap();
    assert_eq!(
        records.len(),
        1,
        "a refused rollback must never create its activation record"
    );
    assert_eq!(records[0].activation_id, record.activation_id);
    assert_eq!(records[0].phase, ActivationPhase::Activated);
    assert_working_runtime_intact(&fixture);
    let conn = rusqlite::Connection::open_with_flags(previous_slot.join(SLOT_DB_FILENAME),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let retained_after = (
        conn.query_row("SELECT data FROM subject_branch_heads WHERE agent_id=?1",
            [fixture.agent_id.to_string()], |row| row.get::<_, String>(0)).unwrap(),
        shenko_store::activation::read_selector(&conn, fixture.agent_id).unwrap(),
    );
    assert_eq!(retained_after, retained_before, "failed rollback must not overwrite its historical retired mirror");
    drop(conn);
    let failed_candidates: Vec<_> = fs::read_dir(fixture.data_dir.join("versions")).unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.file_name().unwrap().to_string_lossy().contains("-rollback-"))
        .collect();
    assert_eq!(failed_candidates.len(), 1, "the failed candidate remains inspectable");
    assert!(failed_candidates[0].join(SLOT_DB_FILENAME).is_file());
    let events = fixture.store.session_events_range(
        EntityId(fixture.store.load_subject(fixture.agent_id).unwrap().0.branch_id.0),
        0, i64::MAX).unwrap();
    assert!(events.iter().any(|event| event.data.contains("update_rollback") && event.data.contains("exit code 5")),
        "the primary smoke error is durable before compensation");
    fixture.cleanup();
}

/// The live activate/rollback path freezes its request, pauses the subject and
/// hands the final catch-up and the selector CAS to a finite helper. If that
/// helper dies before the CAS, nobody on the old side knows the private request
/// id any more. The next owner of the installation takes the boundary back as
/// the *same* controller generation — no new controller epoch, no second
/// primary, no replayed operation — and keeps the abandoned activation and its
/// stopped-resource receipts as evidence.
#[tokio::test]
async fn reconcile_resumes_the_same_controller_after_an_interrupted_handoff() {
    let fixture = installation();
    let target = RuntimeGeneration::new("gen-b");
    let request_id = EntityId::new();
    fixture
        .store
        .request_subject_quiesce(fixture.agent_id, request_id)
        .unwrap();
    let (head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    let paused = fixture
        .store
        .pause_subject_at_boundary(&head)
        .unwrap()
        .expect("the clean boundary must pause");
    assert_eq!(paused.mode, SubjectMode::Paused);

    // The frozen live-control request exactly as the control transport seals
    // it, and the activation record that names it.
    let installation_id = fixture
        .store
        .installation_id_for_subject(fixture.agent_id)
        .unwrap();
    let selected = fixture
        .store
        .activation_selector(fixture.agent_id)
        .unwrap()
        .unwrap();
    let frozen = seal(
        &fixture.store,
        &serde_json::json!({
            "schema_version": 1,
            "request_id": request_id,
            "agent_id": fixture.agent_id,
            "installation_id": installation_id,
            "command": { "Activate": { "activation": EntityId::new(), "expected_selector_revision": 0 } },
            "source_selector": selected,
            "source_slot": fixture.live_slot,
            "helper_digest": Digest::blake3(b"helper executable"),
        }),
    );
    let mut record = activation_record(
        &fixture,
        &fixture.generation,
        &target,
        &fixture.live_slot,
        &candidate_slot(&fixture, &target),
        ActivationPhase::Handoff,
        FixturePreparation { smoke: None, program: None },
    );
    record.recovery_closure_ref = seal(
        &fixture.store,
        &serde_json::json!({
            "schema_version": 1,
            "authority": authority_json(),
            "process_handoff_request_ref": frozen,
        }),
    );
    // What the old process actually stopped before it died: debt evidence that
    // must survive the abandonment unchanged.
    record.pending_operations_ref = Some(seal(
        &fixture.store,
        &serde_json::json!({
            "receipts": [
                { "participant": "native-children", "stopped": [] },
                { "participant": "playground-services", "stopped": ["4242:1:digest"] },
            ],
        }),
    ));
    let record = fixture.store.create_activation_record(&record).unwrap();

    let answer = fixture
        .service
        .reconcile_interrupted_handoff(fixture.agent_id)
        .unwrap();
    assert_eq!(
        answer.state,
        HandoffReconciliationState::ResumedSameController,
        "an uncommitted hand-over must be taken back, not abandoned: {answer:?}"
    );
    assert!(answer.resumed);
    assert_eq!(answer.request_id, Some(request_id));
    assert_eq!(answer.activation_id, Some(record.activation_id));
    assert_eq!(answer.activation_phase, Some(ActivationPhase::Abandoned));
    assert!(answer.receipt_ref.is_some(), "the answer is a sealed fact");

    let (head, step) = fixture.store.load_subject(fixture.agent_id).unwrap();
    assert_eq!(head.mode, SubjectMode::Active);
    assert_eq!(
        head.controller_epoch,
        ControllerEpoch(1),
        "resuming the same controller never advances the epoch"
    );
    assert_eq!(head.software_generation, fixture.generation);
    assert_eq!(
        step.state,
        SubjectStepState::Planned,
        "the planned successor is preserved for the real loop"
    );

    let boundary = fixture.store.subject_quiesce(request_id).unwrap().unwrap();
    assert_eq!(boundary.state, SubjectQuiesceState::Resumed);
    assert_eq!(boundary.generation, fixture.generation);
    assert_eq!(boundary.epoch, ControllerEpoch(1));

    let abandoned = fixture
        .store
        .activation_record(record.activation_id)
        .unwrap()
        .unwrap();
    assert_eq!(abandoned.phase, ActivationPhase::Abandoned);
    assert_eq!(
        abandoned.pending_operations_ref, record.pending_operations_ref,
        "the stopped-resource receipts must survive the abandonment"
    );
    assert!(abandoned.last_error_ref.is_some());
    assert_working_runtime_intact(&fixture);

    // A second cold start finds nothing left to do and changes nothing.
    let again = fixture
        .service
        .reconcile_interrupted_handoff(fixture.agent_id)
        .unwrap();
    assert_eq!(again.state, HandoffReconciliationState::NothingToDo);
    assert!(!again.resumed);
    fixture.cleanup();
}

/// An operator's `runtime pause` is a control state, not an interrupted
/// hand-over: reconciliation leaves it exactly as it is.
#[tokio::test]
async fn reconcile_leaves_a_deliberate_pause_alone() {
    let fixture = installation();
    let request_id = EntityId::new();
    fixture
        .store
        .request_subject_quiesce(fixture.agent_id, request_id)
        .unwrap();
    let (head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    fixture
        .store
        .pause_subject_at_boundary(&head)
        .unwrap()
        .expect("the clean boundary must pause");

    let answer = fixture
        .service
        .reconcile_interrupted_handoff(fixture.agent_id)
        .unwrap();
    assert_eq!(answer.state, HandoffReconciliationState::NothingToDo);
    assert!(!answer.resumed);
    assert_eq!(answer.request_id, Some(request_id));
    assert!(
        answer.reason.contains("not an open hand-over"),
        "the reason must say why the pause was left alone, got {}",
        answer.reason
    );
    let (head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    assert_eq!(head.mode, SubjectMode::Paused);
    assert_eq!(
        fixture
            .store
            .subject_quiesce(request_id)
            .unwrap()
            .unwrap()
            .state,
        SubjectQuiesceState::Paused
    );
    fixture.cleanup();
}

/// Restarting from the published successor B must complete its retired A
/// ledger, even if B committed Observing before A mirrored the selector.
/// It must not wake A, overwrite the original activation, or advance twice.
#[tokio::test]
async fn selected_successor_restart_finishes_retired_ledger_before_admission() {
    let fixture = installation();
    let target = RuntimeGeneration::new("gen-b");
    let request_id = EntityId::new();
    fixture
        .store
        .request_subject_quiesce(fixture.agent_id, request_id)
        .unwrap();
    let (head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    fixture
        .store
        .pause_subject_at_boundary(&head)
        .unwrap()
        .expect("the clean boundary must pause");
    let record = activation_record(
        &fixture,
        &fixture.generation,
        &target,
        &fixture.live_slot,
        &candidate_slot(&fixture, &target),
        ActivationPhase::Handoff,
        FixturePreparation { smoke: None, program: None },
    );
    let record = fixture.store.create_activation_record(&record).unwrap();

    // The candidate copy the paused subject was migrated into.
    let slot = candidate_slot(&fixture, &target);
    fs::create_dir_all(&slot).unwrap();
    slots::backup_database(
        &fixture.live_slot.join(SLOT_DB_FILENAME),
        &slot.join(SLOT_DB_FILENAME),
    )
    .unwrap();
    let candidate = Store::open(slot.join(SLOT_DB_FILENAME), fixture.data_dir.join("cas")).unwrap();
    let route = seal(
        &candidate,
        &serde_json::to_value(RouteAuthority {
            schema_version: RouteAuthority::SCHEMA_VERSION,
            agent_id: fixture.agent_id,
            generation: target.clone(),
            active_epoch: 2,
            selector_revision: 1,
            data_dir: fixture.data_dir.to_string_lossy().into_owned(),
            slot_dir: slot.to_string_lossy().into_owned(),
            artifact_path: fixture.data_dir.join("candidate-b").to_string_lossy().into_owned(),
            artifact_digest: Digest::blake3(b"candidate-b"),
            launch_command: Vec::new(),
            primary_claim: None,
            activation_id: Some(record.activation_id),
        })
        .unwrap(),
    );
    let mut copied = candidate
        .activation_record(record.activation_id)
        .unwrap()
        .unwrap();
    let watermark = CommitRef::new(fixture.store.ledger.ledger_id(), LedgerSeq(7));
    copied.w1 = Some(watermark);
    copied.imported_through = Some(watermark);
    let next = ActivationSelector {
        agent_id: fixture.agent_id,
        selector_revision: 1,
        active_epoch: 2,
        generation: target.clone(),
        state_ref: record.to_state_ref.clone(),
        origin: ActivationOrigin::Activation {
            activation_id: record.activation_id,
        },
        route_authority_ref: route,
    };
    // The linearization point commits. A first owner advances only the
    // candidate's Observing phase, then dies before mirroring the selection
    // or fencing the retired writer. This is a real partial cross-DB write,
    // not a fabricated success receipt.
    let (_, activated, _) = candidate.activate_successor(0, &next, &copied).unwrap();
    let mut half_observed = activated.clone();
    half_observed.phase = ActivationPhase::Observing;
    candidate.update_activation_record(
        &half_observed, RecordRevision(activated.record_revision),
    ).unwrap();
    drop(candidate);

    // Publication can precede a crash. At cold start the installation opens
    // B, not A; the old implementation's source-side scan skipped B entirely.
    slots::publish_current_slot(&fixture.data_dir, &slot).unwrap();
    let selected_store = Arc::new(Store::open(
        slot.join(SLOT_DB_FILENAME), fixture.data_dir.join("cas")).unwrap());
    assert_eq!(
        fixture.store.activation_selector(fixture.agent_id).unwrap().unwrap().selector_revision,
        0, "the interrupted retired A has not yet mirrored B's revision"
    );
    let restarted = UpdateService::new(
        fixture.data_dir.clone(), slot.clone(), Arc::clone(&selected_store),
        Arc::new(HandoffParticipantRegistry::for_exclusively_owned_stopped_installation()),
        Arc::new(crate::build::CargoBuildProvider::default()),
    );
    restarted.finish_committed_handoff(fixture.agent_id).unwrap();
    let old_selector = fixture.store.activation_selector(fixture.agent_id).unwrap().unwrap();
    let new_selector = selected_store.activation_selector(fixture.agent_id).unwrap().unwrap();
    assert_eq!(old_selector, new_selector, "retired A must mirror B's committed authority");
    let (old_head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    assert_eq!(old_head.mode, SubjectMode::Handoff, "retired A must stay fenced");
    assert_eq!(old_head.software_generation, fixture.generation);
    let old_record = fixture.store.activation_record(record.activation_id).unwrap().unwrap();
    let new_record = selected_store.activation_record(record.activation_id).unwrap().unwrap();
    assert_eq!(old_record, new_record);
    assert_eq!(new_record.phase, ActivationPhase::Observing);
    let revision = new_record.record_revision;
    restarted.finish_committed_handoff(fixture.agent_id).unwrap();
    assert_eq!(
        fixture.store.activation_record(record.activation_id).unwrap().unwrap().record_revision,
        revision, "cold-start reconciliation must not fabricate an extra phase revision"
    );
    assert_eq!(slots::resolve_live_slot(&fixture.data_dir).unwrap(), Some(slot));

    // An inconsistent late write to the retired ledger can make its
    // source-side scan skip this selection and return Ok. The selected-first
    // caller must not interpret that no-op as proof that A was reconciled.
    let mut divergent = fixture.store.activation_record(record.activation_id)
        .unwrap().unwrap();
    divergent.expected_selector_revision += 1;
    fixture.store.update_activation_record(
        &divergent, RecordRevision(divergent.record_revision),
    ).unwrap();
    let error = restarted.finish_committed_handoff(fixture.agent_id).unwrap_err();
    assert!(error.to_string().contains("SELECTED_RECOVERY_RECORD_CONFLICT"),
        "unreconciled retired ledger was admitted: {error:#}");

    drop(restarted);
    drop(selected_store);
    fixture.cleanup();
}

/// B still selects its completed A->B activation when C alone commits B->C.
/// Recovery must find C before touching A and must never resume B's boundary.
#[tokio::test]
async fn committed_successor_precedes_historical_selected_recovery() {
    let a = installation();
    let (b, ab, _) = commit_fixture_successor(&a, &RuntimeGeneration::new("gen-b"));
    a.service.finish_committed_handoff(a.agent_id).unwrap();
    let selected_b = b.store.activation_selector(b.agent_id).unwrap().unwrap();
    let (c, bc, request_id) = commit_fixture_successor(&b, &RuntimeGeneration::new("gen-c"));
    let selected_c = c.store.activation_selector(c.agent_id).unwrap().unwrap();
    assert_eq!(b.store.activation_selector(b.agent_id).unwrap(), Some(selected_b));
    assert_eq!(selected_c.selector_revision, 2);
    assert_eq!(slots::resolve_live_slot(&a.data_dir).unwrap(), Some(b.live_slot.clone()));

    // A cannot certify the historical pair. That must not hide the newer
    // committed selection or cause recovery to open A before finishing C.
    let mut historical = a.store.activation_record(ab.activation_id).unwrap().unwrap();
    historical.expected_selector_revision += 1;
    let historical = a.store.update_activation_record(
        &historical, RecordRevision(historical.record_revision),
    ).unwrap();
    let answer = b.service.reconcile_interrupted_handoff(b.agent_id).unwrap();
    assert_eq!(answer.state, HandoffReconciliationState::SelectionCommitted);
    assert!(!answer.resumed);
    assert_eq!(answer.selector, Some(selected_c.clone()));
    assert_eq!(b.store.activation_selector(b.agent_id).unwrap(), Some(selected_c.clone()));
    assert_eq!(c.store.activation_selector(c.agent_id).unwrap(), Some(selected_c));
    assert_eq!(slots::resolve_live_slot(&a.data_dir).unwrap(), Some(c.live_slot.clone()));
    let (retired, _) = b.store.load_subject(b.agent_id).unwrap();
    assert_eq!(retired.mode, SubjectMode::Handoff);
    assert_eq!(retired.software_generation, b.generation);
    assert_eq!(b.store.subject_quiesce(request_id).unwrap().unwrap().state, SubjectQuiesceState::Paused);
    let (head, step) = c.store.load_subject(c.agent_id).unwrap();
    assert_eq!(head.mode, SubjectMode::Active);
    assert_eq!(head.software_generation, c.generation);
    assert_eq!(head.controller_epoch, ControllerEpoch(3));
    assert_eq!(step.software_generation, c.generation);
    let retired_record = b.store.activation_record(bc.activation_id).unwrap().unwrap();
    assert_eq!(retired_record.phase, ActivationPhase::Observing);
    assert_eq!(c.store.activation_record(bc.activation_id).unwrap(), Some(retired_record.clone()));
    c.service.finish_committed_handoff(c.agent_id).unwrap();
    b.service.finish_committed_handoff(b.agent_id).unwrap();
    assert_eq!(b.store.activation_record(bc.activation_id).unwrap(), Some(retired_record));
    assert_eq!(a.store.activation_record(ab.activation_id).unwrap(), Some(historical));
    assert!(b.service.reconcile_interrupted_handoff(b.agent_id).unwrap_err()
        .to_string().contains("HANDOFF_NOT_RESUMABLE"));
    drop(c);
    drop(b);
    a.cleanup();
}

#[tokio::test]
async fn started_selection_refuses_launch_receipt_for_another_slot() {
    let a = installation();
    let (b, _, _) = commit_fixture_successor(&a, &RuntimeGeneration::new("gen-b"));
    a.service.finish_committed_handoff(a.agent_id).unwrap();
    record_fixture_launch(&b, &a.live_slot);
    activate_fixture_controller(&b);
    let retired_seq = a.store.current_commit_seq().unwrap();
    let selected_seq = b.store.current_commit_seq().unwrap();
    let error = b.service.finish_committed_handoff(b.agent_id).unwrap_err();
    assert!(error.to_string().contains("launch receipt does not bind the selected controller"), "{error:#}");
    assert_eq!(a.store.current_commit_seq().unwrap(), retired_seq);
    assert_eq!(b.store.current_commit_seq().unwrap(), selected_seq);
    assert_eq!(slots::resolve_live_slot(&a.data_dir).unwrap(), Some(b.live_slot.clone()));
    drop(b);
    a.cleanup();
}

/// B records its launch, takes controller authority and freezes a rollback.
/// The helper must recognize A's original mirror and retain B's new receipts.
#[tokio::test]
#[cfg(unix)]
async fn live_rollback_request_preserves_completed_predecessor_recovery() {
    let a = installation();
    // Capture A's sealed program before completed recovery mirrors B into A.
    let retained_route_ref = a.store.activation_selector(a.agent_id).unwrap().unwrap().route_authority_ref;
    let retained_route_bytes = a.store.cas.read_object(&retained_route_ref.digest).unwrap();
    assert_eq!(Digest::blake3(&retained_route_bytes), retained_route_ref.digest);
    assert_eq!(retained_route_bytes.len() as u64, retained_route_ref.bytes);
    let retained_route: RouteAuthority = serde_json::from_slice(&retained_route_bytes).unwrap();
    assert_eq!(retained_route.agent_id, a.agent_id);
    assert_eq!(retained_route.generation, a.generation);
    let retained_program_bytes = fs::read(&retained_route.artifact_path).unwrap();
    assert_eq!(Digest::blake3(&retained_program_bytes), retained_route.artifact_digest);
    let (b, ab, _) = commit_fixture_successor(&a, &RuntimeGeneration::new("gen-b"));
    a.service.finish_committed_handoff(a.agent_id).unwrap();
    let original = a.store.activation_record(ab.activation_id).unwrap().unwrap();
    assert_eq!(original.phase, ActivationPhase::Observing);
    let mirrored = a.store.activation_selector(a.agent_id).unwrap().unwrap();
    let original_boundary = serde_json::to_value(a.store.load_subject(a.agent_id).unwrap()).unwrap();
    record_fixture_launch(&b, &b.live_slot);
    let selected = activate_fixture_controller(&b);
    assert_eq!(selected.selector_revision, mirrored.selector_revision + 1);
    assert_eq!(selected.active_epoch, mirrored.active_epoch + 1);
    let request_id = EntityId::new();
    let command = crate::cli::UpdateCommand::Rollback {
        activation: ab.activation_id, expected_selector_revision: selected.selector_revision,
    };
    let frozen = seal(&b.store, &serde_json::json!({
        "schema_version": 1, "request_id": request_id, "agent_id": b.agent_id,
        "installation_id": b.store.installation_id_for_subject(b.agent_id).unwrap(),
        "command": command.clone(), "source_selector": selected,
        "source_slot": b.live_slot,
        "helper_digest": Digest::blake3(&fs::read(std::env::current_exe().unwrap()).unwrap()),
    }));
    let mut record = b.store.activation_record(ab.activation_id).unwrap().unwrap();
    let mut closure: serde_json::Value = serde_json::from_slice(
        &b.store.cas.read_object(&record.recovery_closure_ref.digest).unwrap(),
    ).unwrap();
    closure["process_handoff_request_ref"] = serde_json::to_value(&frozen).unwrap();
    record.recovery_closure_ref = seal(&b.store, &closure);
    b.store.update_activation_record(&record, RecordRevision(record.record_revision)).unwrap();
    b.service.quiesce_for_process_handoff(ab.activation_id, request_id, selected.selector_revision)
        .await.unwrap();
    let prepared = b.store.activation_record(ab.activation_id).unwrap().unwrap();
    assert_eq!(prepared.phase, ActivationPhase::Observing);
    assert!(prepared.record_revision > original.record_revision);
    assert_ne!(prepared.recovery_closure_ref, original.recovery_closure_ref);
    assert_ne!(prepared.pending_operations_ref, original.pending_operations_ref);
    assert_eq!(prepared.pending_operations_ref, prepared.inference_allocations_ref);
    assert_eq!(b.store.load_subject(b.agent_id).unwrap().0.mode, SubjectMode::Paused);

    // The initial helper step must neither converge these later facts back
    // into A nor overwrite the frozen request or resource receipts on B.
    b.service.finish_committed_handoff(b.agent_id).unwrap();
    b.service.finish_committed_handoff(b.agent_id).unwrap();
    assert_eq!(a.store.activation_selector(a.agent_id).unwrap(), Some(mirrored.clone()));
    assert_eq!(a.store.activation_record(ab.activation_id).unwrap(), Some(original.clone()));
    assert_eq!(b.store.activation_record(ab.activation_id).unwrap(), Some(prepared.clone()));
    assert_eq!(b.store.activation_selector(b.agent_id).unwrap().as_ref(), Some(&selected));
    assert_eq!(slots::resolve_live_slot(&a.data_dir).unwrap(), Some(b.live_slot.clone()));
    assert_eq!(b.store.subject_quiesce(request_id).unwrap().unwrap().state, SubjectQuiesceState::Paused);
    let saved: serde_json::Value = serde_json::from_slice(
        &b.store.cas.read_object(&prepared.recovery_closure_ref.digest).unwrap(),
    ).unwrap();
    assert_eq!(saved["process_handoff_request_ref"], serde_json::to_value(&frozen).unwrap());

    let outcome = crate::cli::execute(command, &b.service, b.agent_id).await.unwrap();
    let next: ActivationSelector = serde_json::from_value(outcome["selector"].clone()).unwrap();
    assert_eq!(next.selector_revision, selected.selector_revision + 1);
    assert_eq!(next.active_epoch, selected.active_epoch + 1);
    assert_eq!(next.generation, a.generation);
    assert_eq!(b.store.load_subject(b.agent_id).unwrap().0.mode, SubjectMode::Handoff);
    let ActivationOrigin::Activation { activation_id } = next.origin else {
        panic!("rollback must commit a new activation");
    };
    assert_ne!(activation_id, ab.activation_id);
    let rollback = b.store.activation_record(activation_id).unwrap().unwrap();
    assert_eq!(rollback.pending_operations_ref, prepared.pending_operations_ref);
    assert_eq!(rollback.inference_allocations_ref, prepared.inference_allocations_ref);
    let recovery: serde_json::Value = serde_json::from_slice(
        &b.store.cas.read_object(&rollback.recovery_closure_ref.digest).unwrap(),
    ).unwrap();
    assert_eq!(recovery["process_handoff_request_ref"], serde_json::to_value(&frozen).unwrap());
    assert_eq!(recovery["rollback_of"], serde_json::to_value(ab.activation_id).unwrap());

    // Rollback publishes the older program in a fresh current-state copy.
    // Bind the pointer through this activation's sealed state and custody;
    // the retired A slot remains the completed predecessor's exact witness.
    let rollback_slot = b.service.state_slot(&next.state_ref).unwrap();
    assert_eq!(next.state_ref, rollback.to_state_ref);
    assert_eq!(rollback.from_state_ref, selected.state_ref);
    assert_ne!(rollback_slot, a.live_slot);
    assert_ne!(rollback_slot, b.live_slot);
    assert_eq!(slots::resolve_live_slot(&a.data_dir).unwrap(), Some(rollback_slot.clone()));
    assert_eq!(recovery["to_slot"], serde_json::to_value(&rollback_slot).unwrap());
    assert_eq!(recovery["retained_program_state_ref"], serde_json::to_value(&original.from_state_ref).unwrap());
    assert_eq!(recovery["retained_program_closure_ref"], serde_json::to_value(&prepared.recovery_closure_ref).unwrap());
    let manifest = slots::read_slot_manifest(&rollback_slot).unwrap();
    let executable = rollback_slot.join("artifact/shenko");
    assert_eq!(manifest.artifact_path, Some(executable.to_string_lossy().into_owned()));
    assert_eq!(manifest.artifact_digest, Some(retained_route.artifact_digest.clone()));
    let rollback_program_bytes = fs::read(&executable).unwrap();
    assert_eq!(rollback_program_bytes, retained_program_bytes);
    assert_eq!(Digest::blake3(&rollback_program_bytes), retained_route.artifact_digest);
    assert_eq!(a.store.activation_selector(a.agent_id).unwrap(), Some(mirrored));
    assert_eq!(a.store.activation_record(ab.activation_id).unwrap(), Some(original));
    assert_eq!(serde_json::to_value(a.store.load_subject(a.agent_id).unwrap()).unwrap(), original_boundary);
    drop(b);
    a.cleanup();
}

#[tokio::test]
#[cfg(unix)]
async fn finish_committed_handoff_skips_older_retired_slots_without_mutating_db_bytes() {
    let boot = installation();
    let (a, _boot_a, _) = commit_fixture_successor(&boot, &RuntimeGeneration::new("gen-a"));
    boot.service.finish_committed_handoff(boot.agent_id).unwrap();
    record_fixture_launch(&a, &a.live_slot);
    let _ = activate_fixture_controller(&a);

    let (b, _a_b, _) = commit_fixture_successor(&a, &RuntimeGeneration::new("gen-b"));
    a.service.finish_committed_handoff(a.agent_id).unwrap();
    record_fixture_launch(&b, &b.live_slot);
    let _ = activate_fixture_controller(&b);

    // Retired slot A is the immediate predecessor of active slot B (mirroring
    // AB-10 when live rollback's complete_handoff calls finish_committed_handoff
    // on B after B has already started). Capture A's exact SQLite file bytes and
    // mtime, mark it read-only, and prove finish_committed_handoff on B verifies
    // retired A read-only without mutating retired A's shenko.db bytes or mtime.
    let retired_a_db = a.live_slot.join(SLOT_DB_FILENAME);
    let retired_a_wal = a.live_slot.join("shenko.db-wal");
    drop(a);
    let before_db = fs::read(&retired_a_db).unwrap();
    let before_mtime = fs::metadata(&retired_a_db).unwrap().modified().unwrap();
    let original_a_mode = fs::metadata(&retired_a_db).unwrap().permissions();
    let mut readonly_a_mode = original_a_mode.clone();
    readonly_a_mode.set_readonly(true);
    fs::set_permissions(&retired_a_db, readonly_a_mode.clone()).unwrap();

    let b_recovery = b.service.finish_committed_handoff(b.agent_id);
    fs::set_permissions(&retired_a_db, original_a_mode.clone()).unwrap();
    b_recovery.unwrap();

    assert_eq!(fs::read(&retired_a_db).unwrap(), before_db,
        "finish_committed_handoff on B mutated settled retired A shenko.db bytes");
    assert_eq!(fs::metadata(&retired_a_db).unwrap().modified().unwrap(), before_mtime,
        "finish_committed_handoff on B touched settled retired A shenko.db mtime");

    let (c, _b_c, _) = commit_fixture_successor(&b, &RuntimeGeneration::new("gen-c"));
    b.service.finish_committed_handoff(b.agent_id).unwrap();
    record_fixture_launch(&c, &c.live_slot);
    let _ = activate_fixture_controller(&c);

    // Retired slot A is now two hops behind active slot C (mirroring the real
    // boot -> A -> B -> A-rollback chain), and retired slot B is C's settled
    // immediate predecessor. Capture both DBs after dropping B's handle, mark
    // both read-only, and prove finish_committed_handoff on C leaves both
    // retired DBs completely untouched.
    let retired_b_db = b.live_slot.join(SLOT_DB_FILENAME);
    drop(b);
    let before_a_wal = retired_a_wal.is_file().then(|| fs::read(&retired_a_wal).unwrap());
    let before_b_db = fs::read(&retired_b_db).unwrap();
    let before_b_mtime = fs::metadata(&retired_b_db).unwrap().modified().unwrap();
    let original_b_mode = fs::metadata(&retired_b_db).unwrap().permissions();
    let mut readonly_b_mode = original_b_mode.clone();
    readonly_b_mode.set_readonly(true);

    fs::set_permissions(&retired_a_db, readonly_a_mode).unwrap();
    fs::set_permissions(&retired_b_db, readonly_b_mode).unwrap();
    let recovery_result = c.service.finish_committed_handoff(c.agent_id);
    fs::set_permissions(&retired_a_db, original_a_mode).unwrap();
    fs::set_permissions(&retired_b_db, original_b_mode).unwrap();
    recovery_result.unwrap();

    assert_eq!(fs::read(&retired_a_db).unwrap(), before_db,
        "finish_committed_handoff on C mutated historical retired A shenko.db bytes");
    assert_eq!(fs::metadata(&retired_a_db).unwrap().modified().unwrap(), before_mtime,
        "finish_committed_handoff on C touched historical retired A shenko.db mtime");
    assert_eq!(retired_a_wal.is_file().then(|| fs::read(&retired_a_wal).unwrap()),
        before_a_wal);
    assert_eq!(fs::read(&retired_b_db).unwrap(), before_b_db,
        "finish_committed_handoff on C mutated settled retired B shenko.db bytes");
    assert_eq!(fs::metadata(&retired_b_db).unwrap().modified().unwrap(), before_b_mtime,
        "finish_committed_handoff on C touched settled retired B shenko.db mtime");

    drop(c);
    boot.cleanup();
}

/// A selection that committed before its mirror/fence/publication completed is
/// never undone: the retired writer is fenced, the mirrored selector is
/// published, and the paused old boundary is left closed. Reviving it would
/// create a second primary for a generation that no longer owns the subject.
#[tokio::test]
async fn reconcile_fences_the_retired_writer_of_a_committed_selection() {
    let fixture = installation();
    let target = RuntimeGeneration::new("gen-b");
    let request_id = EntityId::new();
    fixture
        .store
        .request_subject_quiesce(fixture.agent_id, request_id)
        .unwrap();
    let (head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    fixture
        .store
        .pause_subject_at_boundary(&head)
        .unwrap()
        .expect("the clean boundary must pause");
    let record = activation_record(
        &fixture,
        &fixture.generation,
        &target,
        &fixture.live_slot,
        &candidate_slot(&fixture, &target),
        ActivationPhase::Handoff,
        FixturePreparation { smoke: None, program: None },
    );
    let record = fixture.store.create_activation_record(&record).unwrap();

    // The candidate copy the paused subject was migrated into.
    let slot = candidate_slot(&fixture, &target);
    fs::create_dir_all(&slot).unwrap();
    slots::backup_database(
        &fixture.live_slot.join(SLOT_DB_FILENAME),
        &slot.join(SLOT_DB_FILENAME),
    )
    .unwrap();
    let candidate = Store::open(slot.join(SLOT_DB_FILENAME), fixture.data_dir.join("cas")).unwrap();
    let route = seal(
        &candidate,
        &serde_json::to_value(RouteAuthority {
            schema_version: RouteAuthority::SCHEMA_VERSION,
            agent_id: fixture.agent_id,
            generation: target.clone(),
            active_epoch: 2,
            selector_revision: 1,
            data_dir: fixture.data_dir.to_string_lossy().into_owned(),
            slot_dir: slot.to_string_lossy().into_owned(),
            artifact_path: fixture.data_dir.join("candidate-b").to_string_lossy().into_owned(),
            artifact_digest: Digest::blake3(b"candidate-b"),
            launch_command: Vec::new(),
            primary_claim: None,
            activation_id: Some(record.activation_id),
        })
        .unwrap(),
    );
    let mut copied = candidate
        .activation_record(record.activation_id)
        .unwrap()
        .unwrap();
    let watermark = CommitRef::new(fixture.store.ledger.ledger_id(), LedgerSeq(7));
    copied.w1 = Some(watermark);
    copied.imported_through = Some(watermark);
    let next = ActivationSelector {
        agent_id: fixture.agent_id,
        selector_revision: 1,
        active_epoch: 2,
        generation: target.clone(),
        state_ref: record.to_state_ref.clone(),
        origin: ActivationOrigin::Activation {
            activation_id: record.activation_id,
        },
        route_authority_ref: route,
    };
    // The linearization point commits. A first owner advances only the
    // candidate's Observing phase, then dies before mirroring the selection
    // or fencing the retired writer. This is a real partial cross-DB write,
    // not a fabricated success receipt.
    let (_, activated, _) = candidate.activate_successor(0, &next, &copied).unwrap();
    let mut half_observed = activated.clone();
    half_observed.phase = ActivationPhase::Observing;
    candidate.update_activation_record(
        &half_observed, RecordRevision(activated.record_revision),
    ).unwrap();
    drop(candidate);

    let answer = fixture
        .service
        .reconcile_interrupted_handoff(fixture.agent_id)
        .unwrap();
    assert_eq!(
        answer.state,
        HandoffReconciliationState::SelectionCommitted,
        "a committed selection is completed, never undone: {answer:?}"
    );
    assert!(!answer.resumed);

    let selector = fixture
        .store
        .activation_selector(fixture.agent_id)
        .unwrap()
        .unwrap();
    assert_eq!(selector.selector_revision, 1);
    assert_eq!(selector.generation, target);
    let (head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    assert_eq!(
        head.mode,
        SubjectMode::Handoff,
        "the retired writer is fenced, never resumed"
    );
    assert_eq!(head.controller_epoch, ControllerEpoch(2));
    assert_eq!(
        head.software_generation, fixture.generation,
        "the retired head keeps its own generation"
    );
    assert_eq!(
        fixture
            .store
            .subject_quiesce(request_id)
            .unwrap()
            .unwrap()
            .state,
        SubjectQuiesceState::Paused,
        "a committed selection must not resume the retired boundary"
    );
    let reopened = Store::open(slot.join(SLOT_DB_FILENAME), fixture.data_dir.join("cas")).unwrap();
    let source_record = fixture.store.activation_record(record.activation_id).unwrap().unwrap();
    let selected_record = reopened.activation_record(record.activation_id).unwrap().unwrap();
    assert_eq!(selected_record.phase, ActivationPhase::Observing);
    assert_eq!(source_record, selected_record,
        "the earlier one-sided Observing write must converge after recovery");
    let original_revision = source_record.record_revision;
    fixture.service.finish_committed_handoff(fixture.agent_id).unwrap();
    assert_eq!(
        fixture.store.activation_record(record.activation_id).unwrap().unwrap().record_revision,
        original_revision,
        "reopening and finishing again must not manufacture an extra revision"
    );
    drop(reopened);
    fixture.cleanup();
}

/// The program that would become the selection must still be the bytes its
/// smoke ran against. A candidate that changed on disk after its smoke is
/// refused before any resource is quiesced, so the working runtime is never
/// stopped for a generation nobody qualified.
#[tokio::test]
#[cfg(unix)]
async fn activate_refuses_a_candidate_program_that_changed_after_its_smoke() {
    let fixture = installation();
    let target = RuntimeGeneration::new("gen-b");
    let slot = candidate_slot(&fixture, &target);
    fs::create_dir_all(&slot).unwrap();
    slots::backup_database(
        &fixture.live_slot.join(SLOT_DB_FILENAME),
        &slot.join(SLOT_DB_FILENAME),
    )
    .unwrap();
    let program = write_executable(&fixture.data_dir, "candidate-b", &smoke_script(&target.0));
    let digested = Digest::blake3(&fs::read(&program).unwrap());
    slots::write_slot_manifest(
        &slot,
        &slots::SlotManifest {
            schema_version: slots::SlotManifest::SCHEMA_VERSION,
            generation: target.0.clone(),
            cas_dir: fixture.data_dir.join("cas").to_string_lossy().into_owned(),
            artifact_path: Some(program.to_string_lossy().into_owned()),
            artifact_digest: Some(digested.clone()),
            copied_through_seq: None,
            created_at: "2026-11-02T00:00:00Z".to_string(),
        },
    )
    .unwrap();
    let evidence = seal(
        &fixture.store,
        &serde_json::to_value(smoke_report(&target, true, 0, vec![])).unwrap(),
    );
    let record = activation_record(
        &fixture,
        &fixture.generation,
        &target,
        &fixture.live_slot,
        &slot,
        ActivationPhase::Smoke,
        FixturePreparation { smoke: Some(evidence), program: Some((program.as_path(), digested)) },
    );
    let record = fixture.store.create_activation_record(&record).unwrap();

    // Same path, different bytes: the smoke report no longer describes it.
    fs::write(&program, b"#!/bin/sh\nexit 0\n").unwrap();

    let error = fixture
        .service
        .activate(record.activation_id, 0)
        .await
        .unwrap_err();
    let message = format!("{error:#}");
    assert!(
        message.contains("does not match its prepared artifact digest"),
        "the refusal must name the changed artifact, got: {message}"
    );
    assert_working_runtime_intact(&fixture);
    assert!(
        fixture
            .store
            .open_subject_quiesce(fixture.agent_id)
            .unwrap()
            .is_none(),
        "the refusal happened before the subject was quiesced"
    );
    let stored = fixture
        .store
        .activation_record(record.activation_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        stored.phase,
        ActivationPhase::Smoke,
        "no phase advanced for a candidate whose bytes nobody smoked"
    );
    fixture.cleanup();
}

/// A paused boundary is only resumed when it is provably this installation's
/// own interrupted hand-over. A frozen live request that names another request
/// id is not ours: the boundary stays paused and every record stays as it was.
#[tokio::test]
async fn reconcile_refuses_a_boundary_bound_to_another_frozen_request() {
    let fixture = installation();
    let target = RuntimeGeneration::new("gen-b");
    let request_id = EntityId::new();
    fixture
        .store
        .request_subject_quiesce(fixture.agent_id, request_id)
        .unwrap();
    let (head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    fixture
        .store
        .pause_subject_at_boundary(&head)
        .unwrap()
        .expect("the clean boundary must pause");
    let selected = fixture
        .store
        .activation_selector(fixture.agent_id)
        .unwrap()
        .unwrap();
    let foreign = seal(
        &fixture.store,
        &serde_json::json!({
            "schema_version": 1,
            "request_id": EntityId::new(),
            "agent_id": fixture.agent_id,
            "installation_id": fixture.store.installation_id_for_subject(fixture.agent_id).unwrap(),
            "command": { "Activate": { "activation": EntityId::new(), "expected_selector_revision": 0 } },
            "source_selector": selected,
            "source_slot": fixture.live_slot,
            "helper_digest": Digest::blake3(b"other helper"),
        }),
    );
    let mut record = activation_record(
        &fixture,
        &fixture.generation,
        &target,
        &fixture.live_slot,
        &candidate_slot(&fixture, &target),
        ActivationPhase::Handoff,
        FixturePreparation { smoke: None, program: None },
    );
    record.recovery_closure_ref = seal(
        &fixture.store,
        &serde_json::json!({
            "schema_version": 1,
            "authority": authority_json(),
            "process_handoff_request_ref": foreign,
        }),
    );
    let record = fixture.store.create_activation_record(&record).unwrap();

    let error = fixture
        .service
        .reconcile_interrupted_handoff(fixture.agent_id)
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("is not this boundary"),
        "the refusal must name the mismatched binding, got: {error:#}"
    );
    let (head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    assert_eq!(head.mode, SubjectMode::Paused, "a foreign boundary is never resumed");
    assert_eq!(
        fixture
            .store
            .subject_quiesce(request_id)
            .unwrap()
            .unwrap()
            .state,
        SubjectQuiesceState::Paused
    );
    let stored = fixture
        .store
        .activation_record(record.activation_id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.phase, ActivationPhase::Handoff);
    let selector = fixture
        .store
        .activation_selector(fixture.agent_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        selector.selector_revision, 0,
        "a refused boundary never moves the selector"
    );
    assert_eq!(selector.generation, fixture.generation);
    fixture.cleanup();
}

/// A head that already carries the retired generation's fence is never
/// revived: that copy has lost the right to admit anything.
#[tokio::test]
async fn reconcile_refuses_to_revive_a_fenced_retired_writer() {
    let fixture = installation();
    let request_id = EntityId::new();
    fixture
        .store
        .request_subject_quiesce(fixture.agent_id, request_id)
        .unwrap();
    let (head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    let paused = fixture
        .store
        .pause_subject_at_boundary(&head)
        .unwrap()
        .expect("the clean boundary must pause");
    let reason = seal(&fixture.store, &serde_json::json!({ "activation_id": EntityId::new() }));
    let fenced = fixture
        .store
        .fence_head_for_handoff(&paused, paused.record_revision, &reason)
        .unwrap();
    assert_eq!(fenced.mode, SubjectMode::Handoff);

    let error = fixture
        .service
        .reconcile_interrupted_handoff(fixture.agent_id)
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("HANDOFF_NOT_RESUMABLE"),
        "a fenced writer must be refused explicitly, got: {error:#}"
    );
    let (head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    assert_eq!(head.mode, SubjectMode::Handoff);
    assert_eq!(head.controller_epoch, fenced.controller_epoch);
    fixture.cleanup();
}

/// A prepared slot predates a real S1 successor. Final paused catch-up must
/// retain its source creation metadata while allocating local control commits,
/// otherwise the genuine archive refuses the row the boundary copy just made.
#[test]
#[cfg(unix)]
fn paused_catchup_preserves_source_creation_times_for_a_later_successor() {
    use rusqlite::{params, types::Value, Connection};
    use shenko_types::subject::{StepDecision, SubjectModelOutcome};
    use std::os::unix::fs::{DirBuilderExt, MetadataExt};

    // Compare every archived column, including the JSON bytes, while keeping
    // the physical receiver commit coordinate out of the source fact identity.
    fn archived_row(conn: &Connection, sql: &str, key: EntityId) -> Vec<(String, Value)> {
        let mut statement = conn.prepare(sql).unwrap();
        let columns: Vec<_> = statement.column_names().iter().map(|name| name.to_string()).collect();
        statement.query_row([key.to_string()], |row| {
            columns.iter().enumerate().filter(|(_, name)| name.as_str() != "updated_commit_seq")
                .map(|(index, name)| Ok((name.clone(), row.get::<_, Value>(index)?)))
                .collect()
        }).unwrap()
    }

    let fixture = installation();
    let source_db = fixture.live_slot.join(SLOT_DB_FILENAME);
    let (head, mut step) = fixture.store.load_subject(fixture.agent_id).unwrap();
    let scope = EntityId(head.branch_id.0);
    let profile = Digest::blake3(b"paused-successor-creation-profile");
    // Use the owning canonical_native fixture's real policy-backed window
    // chain and persist the model/profile binding through StoreWindowLog.
    let ledger = shenko_context_policy::WindowLedger::new(Arc::new(
        shenko_context_policy::StoreWindowLog::new(fixture.store.clone(), scope),
    ));
    ledger.rebind_model(1, &profile.0).unwrap();
    let window = ledger.current().unwrap();
    let live = AbSlot {
        generation: fixture.generation.clone(), slot_dir: fixture.live_slot.clone(),
        db_path: source_db.clone(), cas_dir: fixture.data_dir.join("cas"),
        artifact_path: None, artifact_digest: None, is_active: true,
    };
    let target = RuntimeGeneration::new("creation-time-candidate");
    let private_dir = live.slot_dir.join("private-state");
    fs::DirBuilder::new().mode(0o700).create(&private_dir).unwrap();
    fs::write(private_dir.join("retained"), b"source private state").unwrap();
    let slot = slots::copy_slot(
        &live, &SlotLayout::new(fixture.data_dir.clone()), &target,
    ).unwrap();
    let copied_private_dir = slot.slot_dir.join("private-state");
    assert_eq!(fs::metadata(&copied_private_dir).unwrap().mode() & 0o077, 0,
        "the published copy must keep source-private directories private");
    assert_eq!(fs::read(copied_private_dir.join("retained")).unwrap(), b"source private state");
    // The ordinary prepare path opens the published copy and imports once
    // before the source advances, establishing genuine source row baselines.
    drop(Store::open(slot.db_path.clone(), fixture.data_dir.join("cas")).unwrap());
    let initial = migration::import_delta(&source_db, &slot.db_path, &fixture.data_dir.join("cas")).unwrap();
    assert!(initial.blocked_units.is_empty(), "initial typed import refused: {:?}", initial.blocked_units);
    assert_eq!(initial.uncovered_source_commits, 0);
    assert!(Path::new(initial.archive_path.as_deref().unwrap()).is_file());

    // Drive the ordinary Store transitions through a real committed S1. The
    // sealed result is fixture evidence; this regression makes no model claim.
    let staged = fixture.store.stage_subject_inputs(&head, &step, &[]).unwrap();
    let input_raw_event_ids: Vec<_> = staged.iter().map(|record| record.event_id).collect();
    let events: Vec<_> = staged.iter().map(|record| {
        let data: serde_json::Value = serde_json::from_str(&record.data).unwrap();
        data["inbox_event"].clone()
    }).collect();
    let plan = serde_json::json!({
        "schema_version": 12, "step_id": step.step_id, "step_no": step.step_no,
        "events": events, "reconciliation_docket": [], "semantic_wait": null,
        "identity": null, "identity_provider_revision": "shenko.identity/default@1",
        "provider_binding": null,
        "provider_selection": {"schema_version": 1, "binding": null, "model": null,
            "profile_id": null, "profile_revision": null, "credential_fingerprint": null,
            "resource_domain_id": null, "serializer_revision": null},
        "request_id": "00000000-0000-0000-0000-000000000000",
        "context": {
            "source": { "scope_id": scope,
                "source_commit_seq": fixture.store.current_commit_seq().unwrap(),
                "leaf_seq": fixture.store.session_leaf_seq(scope).unwrap(),
                "input_raw_event_ids": input_raw_event_ids, "window_id": window.id,
                "window_generation": window.generation, "model_generation": 1 },
            "profile_digest": profile,
            "estimated_input_tokens": null, "budget_input_tokens": null,
            "trigger_budget_input_tokens": null,
            "budget_provenance": "Store fixture without measured current input",
            "reserved_output_tokens": 4096, "unfinished_call_ids": [],
            "capabilities": null, "observed_input_tokens": null,
            "token_counter": "heuristic:cjk-1-other-4@1; not a provider tokenizer",
            "policy_contract": shenko_context_policy::CONTRACT_VERSION,
            "selection": {"outcome": "unavailable", "reason": "store_fixture_without_model_capabilities"}
        },
        "payload": {"system_prompt": "paused successor metadata fixture", "messages": [],
            "max_tokens": 4096, "tools": []}
    });
    step.input_plan_ref = Some(fixture.store.cas.seal_object(
        &serde_json::to_vec(&plan).unwrap(), "application/json", "input_plans", "subject_step_input", 12,
    ).unwrap().object);
    step.state = SubjectStepState::Preparing;
    step.record_revision = RecordRevision(1);
    fixture.store.upsert_step(&step, &head, RecordRevision(0)).unwrap();
    step.state = SubjectStepState::AwaitingModel;
    step.record_revision = RecordRevision(2);
    step.active_request_id = Some(EntityId::new());
    fixture.store.upsert_step(&step, &head, RecordRevision(1)).unwrap();
    let raw = fixture.store.cas.seal_object(
        b"fixture result", "text/plain", "test", "raw", 1,
    ).unwrap().object;
    step.model_result_ref = Some(raw.clone());
    step.model_outcome_ref = Some(seal(&fixture.store, &serde_json::to_value(SubjectModelOutcome {
        schema_version: 2, tool_calls: vec![], request_id: step.active_request_id.unwrap(), result_ref: raw.clone(),
        stop_reason: "end_turn".into(), raw_response: "fixture result".into(), usage: None,
    }).unwrap()));
    step.state = SubjectStepState::ResultRecorded;
    step.record_revision = RecordRevision(3);
    fixture.store.upsert_step(&step, &head, RecordRevision(2)).unwrap();
    let successor = EntityId::new();
    let decision = StepDecision {
        schema_version: 8,
        output: shenko_types::output::ParsedOutput {
            direct_input_ids: Vec::new(), schema_version: 5, step_id: step.step_id, raw_ref: raw,
            text: "fixture result".into(), controls: vec![],
        },
        identity_intent: None, step_id: step.step_id,
        input_plan_ref: step.input_plan_ref.clone().unwrap(), model_result_ref: step.model_result_ref.clone(),
        applied_steering_refs: vec![], event_dispositions: vec![], delegated_task_intents: vec![],
        child_dialogue_intents: vec![], memory_intents: vec![], policy_intents: vec![],
        publication_intents: vec![], pending_obligations: vec![], attention_policy: None,
        evidence_refs: vec![], unknown_acknowledgements: vec![], successor_step_id: successor,
    };
    step.decision_ref = Some(seal(&fixture.store, &serde_json::to_value(decision).unwrap()));
    step.state = SubjectStepState::Committed;
    step.record_revision = RecordRevision(4);
    fixture.store.commit_step_and_advance_head(&step, &head, successor).unwrap();
    let request_id = EntityId::new();
    fixture.store.request_subject_quiesce(fixture.agent_id, request_id).unwrap();
    let (advanced, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    let paused = fixture.store.pause_subject_at_boundary(&advanced).unwrap().unwrap();
    assert_eq!(paused.next_step_id, successor);
    assert_eq!(paused.committed_step_id, Some(step.step_id));

    // Exact source metadata makes this independent of SQLite's one-second
    // wall clock resolution. No production row or archive bytes are rewritten.
    let source = Connection::open(&source_db).unwrap();
    assert_eq!(source.execute(
        "UPDATE subject_branch_heads SET created_at='2001-02-03 04:05:06' WHERE agent_id=?1",
        [fixture.agent_id.to_string()],
    ).unwrap(), 1);
    assert_eq!(source.execute(
        "UPDATE subject_steps SET created_at='2002-03-04 05:06:07' WHERE step_id=?1 AND branch_id=?2",
        params![successor.to_string(), paused.branch_id.0.to_string()],
    ).unwrap(), 1);
    let source_head = archived_row(&source, "SELECT * FROM subject_branch_heads WHERE agent_id=?1", fixture.agent_id);
    let source_step = archived_row(&source, "SELECT * FROM subject_steps WHERE step_id=?1", successor);
    let source_boundary = fixture.store.subject_quiesce(request_id).unwrap().unwrap();
    let source_selector = fixture.store.activation_selector(fixture.agent_id).unwrap();

    let copied = slots::open_slot_db(&slot).unwrap();
    let absent: i64 = copied.query_row("SELECT count(*) FROM subject_steps WHERE step_id=?1",
        [successor.to_string()], |row| row.get(0)).unwrap();
    assert_eq!(absent, 0, "the prepared copy must genuinely predate the successor");
    let old_created: String = copied.query_row("SELECT created_at FROM subject_branch_heads WHERE agent_id=?1",
        [fixture.agent_id.to_string()], |row| row.get(0)).unwrap();
    assert_ne!(old_created, "2001-02-03 04:05:06");
    drop(copied);
    let receiver = Store::open(slot.db_path.clone(), fixture.data_dir.join("cas")).unwrap();
    assert_ne!(receiver.ledger.ledger_id(), fixture.store.ledger.ledger_id());
    assert!(receiver.inspect_paused_subject().unwrap().is_none());
    let before_copy = receiver.current_commit_seq().unwrap();
    receiver.copy_paused_activation_boundary(&fixture.store, fixture.agent_id).unwrap();
    assert_eq!(receiver.get_existing_agent_id().unwrap(), None);
    let (inspected_head, inspected_step) = receiver.inspect_paused_subject().unwrap().unwrap();
    assert_eq!(inspected_head.agent_id, fixture.agent_id);
    assert_eq!(inspected_head.branch_id, paused.branch_id);
    assert_eq!(inspected_step.step_id, successor);
    let local_boundary = receiver.subject_quiesce(request_id).unwrap().unwrap();
    let requested_at = local_boundary.requested_at;
    let boundary_at = local_boundary.boundary_at.unwrap();
    assert_eq!(requested_at.ledger_id, receiver.ledger.ledger_id());
    assert_eq!(boundary_at.ledger_id, receiver.ledger.ledger_id());
    assert_eq!(requested_at.seq.0, before_copy + 1);
    assert_eq!(boundary_at.seq.0, requested_at.seq.0 + 1);
    assert_ne!(boundary_at, source_boundary.boundary_at.unwrap());
    assert_ne!(boundary_at.seq, source_boundary.boundary_at.unwrap().seq);
    assert_eq!(receiver.activation_selector(fixture.agent_id).unwrap(), source_selector);
    let copied = slots::open_slot_db(&slot).unwrap();
    assert_eq!(archived_row(&copied, "SELECT * FROM subject_branch_heads WHERE agent_id=?1", fixture.agent_id), source_head);
    assert_eq!(archived_row(&copied, "SELECT * FROM subject_steps WHERE step_id=?1", successor), source_step);
    for (table, key, id) in [("subject_branch_heads", "agent_id", fixture.agent_id), ("subject_steps", "step_id", successor)] {
        let seq: i64 = copied.query_row(&format!("SELECT updated_commit_seq FROM {table} WHERE {key}=?1"),
            [id.to_string()], |row| row.get(0)).unwrap();
        assert_eq!(seq as u64, boundary_at.seq.0);
    }
    for commit in [requested_at, boundary_at] {
        let exists: i64 = copied.query_row("SELECT count(*) FROM commit_log WHERE ledger_id=?1 AND seq=?2",
            params![commit.ledger_id.to_string(), commit.seq.0 as i64], |row| row.get(0)).unwrap();
        assert_eq!(exists, 1, "the receiver owns both physical control commits");
    }
    assert_eq!(receiver.load_subject(fixture.agent_id).unwrap().0.mode, SubjectMode::Paused);
    drop(copied);

    // Use the production archive writer/consumer, including its divergence
    // guards, rather than constructing or modifying an archive in the test.
    let report = migration::import_delta(&source_db, &slot.db_path, &fixture.data_dir.join("cas")).unwrap();
    assert!(report.blocked_units.is_empty(), "typed import refused: {:?}", report.blocked_units);
    assert_eq!(report.uncovered_source_commits, 0);
    assert!(report.rows_written() > 0, "the older committed S1 must really be imported");
    assert!(Path::new(report.archive_path.as_deref().unwrap()).is_file());
    let copied = slots::open_slot_db(&slot).unwrap();
    assert_eq!(archived_row(&copied, "SELECT * FROM subject_branch_heads WHERE agent_id=?1", fixture.agent_id), source_head);
    assert_eq!(archived_row(&copied, "SELECT * FROM subject_steps WHERE step_id=?1", successor), source_step);
    let committed = receiver.get_step(&head.branch_id, step.step_id).unwrap().unwrap();
    assert_eq!(committed.state, SubjectStepState::Committed);
    assert_eq!(committed.commit_ref.unwrap().ledger_id, fixture.store.ledger.ledger_id());
    assert_eq!(archived_row(&source, "SELECT * FROM subject_steps WHERE step_id=?1", successor), source_step);
    assert_eq!(fixture.store.activation_selector(fixture.agent_id).unwrap(), source_selector);
    drop(copied);
    drop(source);
    drop(receiver);
    drop(ledger);
    fixture.cleanup();
}

/// The forward hand-over really commits: real slot copy with its own ledger
/// writer identity, real typed catch-up of the paused boundary, the selector
/// CAS with a strictly larger epoch, a clean successor for the new controller,
/// the retired writer's fence and the launcher pointer. The retired copy can no
/// longer admit anything, and the selected generation owns the subject.
#[tokio::test]
#[cfg(unix)]
async fn activate_commits_a_new_generation_and_fences_the_retired_writer() {
    let fixture = installation();
    let original_observation = seal(&fixture.store, &serde_json::json!({
        "source": "original-inflight-observer", "event": "observed-before-cutover"
    }));
    let target = RuntimeGeneration::new("gen-b");
    let initial_selector = fixture.store.activation_selector(fixture.agent_id).unwrap().unwrap();
    let retained_route: RouteAuthority = serde_json::from_value(
        read_build_json(&fixture.store, &initial_selector.route_authority_ref).unwrap(),
    ).unwrap();
    slots::write_slot_manifest(
        &fixture.live_slot,
        &slots::SlotManifest {
            schema_version: slots::SlotManifest::SCHEMA_VERSION,
            generation: fixture.generation.0.clone(),
            cas_dir: fixture.data_dir.join("cas").to_string_lossy().into_owned(),
            artifact_path: Some(retained_route.artifact_path),
            artifact_digest: Some(retained_route.artifact_digest),
            copied_through_seq: None,
            created_at: "2026-11-19T00:00:00Z".to_string(),
        },
    ).unwrap();
    let live = AbSlot {
        generation: fixture.generation.clone(),
        slot_dir: fixture.live_slot.clone(),
        db_path: fixture.live_slot.join(SLOT_DB_FILENAME),
        cas_dir: fixture.data_dir.join("cas"),
        artifact_path: None,
        artifact_digest: None,
        is_active: true,
    };
    // Exactly what `prepare` does: an independent slot whose copied state has
    // its own ledger writer identity, then the candidate program.
    let layout = SlotLayout::new(fixture.data_dir.clone());
    let prepared = slots::prepare_slot_copy(&live, &layout, &target).unwrap();
    let competing = slots::prepare_slot_copy(&live, &layout, &target).unwrap();
    let stale = slots::prepare_slot_copy(&live, &layout, &RuntimeGeneration::new("gen-stale")).unwrap();
    assert!(!layout.slot_dir(&target).exists(), "an incomplete candidate is not published");
    // Prepared private copies hold no live mutation permit. An original IM
    // delivery is accepted while they exist, and the final catch-up must keep
    // that delivery even though none of these backup snapshots contains it.
    let incoming = EntityId::new();
    let mut input = shenko_types::store::WriteBatch::new();
    input.inbox_event_upserts.push(shenko_types::store::RawInboxEvent {
        event_id: incoming, agent_id: fixture.agent_id, source: "fixture-im".into(),
        kind: "message".into(), payload_json: serde_json::json!({ "text": "new input during preparation" }).to_string(),
        received_at_ms: 1,
    });
    fixture.store.commit(input).expect("live ingress continues while a private candidate is prepared");
    let slot = prepared.publish().unwrap();
    assert!(slots::read_slot_manifest(&slot.slot_dir).unwrap().copied_through_seq.is_some());
    let publication = competing.publish().unwrap_err();
    match publication {
        slots::SlotError::Publication { staged, published, .. } => {
            assert!(staged.is_dir(), "a losing complete copy is retained for inspection");
            assert_eq!(published, slot.slot_dir);
        }
        error => panic!("competing slot publication must retain both paths: {error}"),
    }
    let copied = slots::open_slot_db(&slot).unwrap();
    let copied_incoming: i64 = copied.query_row("SELECT count(*) FROM inbox_events WHERE event_id=?1",
        [incoming.to_string()], |row| row.get(0)).unwrap();
    assert_eq!(copied_incoming, 0, "the snapshot precedes the new IM");
    drop(copied);
    let program = write_executable(&fixture.data_dir, "candidate-b", &smoke_script(&target.0));
    let artifact_digest = Digest::blake3(&fs::read(&program).unwrap());
    slots::write_slot_manifest(
        &slot.slot_dir,
        &slots::SlotManifest {
            schema_version: slots::SlotManifest::SCHEMA_VERSION,
            generation: target.0.clone(),
            cas_dir: fixture.data_dir.join("cas").to_string_lossy().into_owned(),
            artifact_path: Some(program.to_string_lossy().into_owned()),
            artifact_digest: Some(artifact_digest.clone()),
            copied_through_seq: None,
            created_at: "2026-11-02T00:00:00Z".to_string(),
        },
    )
    .unwrap();
    let evidence = seal(
        &fixture.store,
        &serde_json::to_value(smoke_report(&target, true, 0, vec![])).unwrap(),
    );
    let record = activation_record(
        &fixture,
        &fixture.generation,
        &target,
        &fixture.live_slot,
        &slot.slot_dir,
        ActivationPhase::Smoke,
        FixturePreparation { smoke: Some(evidence), program: Some((program.as_path(), artifact_digest)) },
    );
    let record = fixture.store.create_activation_record(&record).unwrap();

    let outcome = fixture
        .service
        .activate(record.activation_id, 0)
        .await
        .expect("the hand-over must commit");
    assert_eq!(outcome.selector.selector_revision, 1);
    assert_eq!(outcome.selector.generation, target);
    assert_eq!(
        outcome.selector.active_epoch,
        2,
        "the controller epoch advances exactly once per hand-over"
    );
    assert_eq!(outcome.fenced_head.mode, SubjectMode::Handoff);
    assert_eq!(outcome.fenced_head.controller_epoch, ControllerEpoch(2));

    let retired_selector = fixture
        .store
        .activation_selector(fixture.agent_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        retired_selector, outcome.selector,
        "the retired copy mirrors the committed selection"
    );
    let (retired_head, _) = fixture.store.load_subject(fixture.agent_id).unwrap();
    assert_eq!(retired_head.mode, SubjectMode::Handoff);
    assert_eq!(retired_head.software_generation, fixture.generation);
    assert_eq!(retired_head.controller_epoch, ControllerEpoch(2));

    let selected = Store::open(
        slot.slot_dir.join(SLOT_DB_FILENAME),
        fixture.data_dir.join("cas"),
    )
    .unwrap();
    let selected_db = slots::open_slot_db(&slot).unwrap();
    let retained_incoming: i64 = selected_db.query_row("SELECT count(*) FROM inbox_events WHERE event_id=?1",
        [incoming.to_string()], |row| row.get(0)).unwrap();
    assert_eq!(retained_incoming, 1, "final typed catch-up retains input accepted after the private backup");
    drop(selected_db);
    match stale.publish().unwrap_err() {
        slots::SlotError::SourceChanged(staged) => assert!(staged.is_dir()),
        error => panic!("source selection must be rechecked before publishing an earlier preparation: {error}"),
    }
    // The final watermark is materialized by the successor's selector CAS.
    // The retired ledger must mirror that exact durable activation identity:
    // a local selector match alone does not prove the two records agree.
    let retired_activation = fixture.store.activation_record(record.activation_id).unwrap().unwrap();
    let selected_activation = selected.activation_record(record.activation_id).unwrap().unwrap();
    assert!(selected_activation.w1.is_some());
    assert_eq!(selected_activation.imported_through, selected_activation.w1);
    assert_eq!(retired_activation, selected_activation, "source/selected activation records drifted");
    assert_eq!(outcome.record, selected_activation, "returned activation differs from durable ledgers");
    let (new_head, new_step) = selected.load_subject(fixture.agent_id).unwrap();
    assert_eq!(new_head.mode, SubjectMode::Active);
    assert_eq!(new_head.software_generation, target);
    assert_eq!(new_head.controller_epoch, ControllerEpoch(2));
    assert_eq!(new_head.next_step_id, new_step.step_id);
    assert_eq!(new_step.state, SubjectStepState::Planned);
    assert!(
        selected.open_subject_quiesce(fixture.agent_id).unwrap().is_none(),
        "the successor starts from a closed boundary, not a paused one"
    );
    let pointer: serde_json::Value = serde_json::from_slice(
        &fs::read(fixture.data_dir.join(slots::CURRENT_SLOT_FILENAME)).unwrap(),
    )
    .unwrap();
    assert_eq!(
        pointer["slot_dir"],
        serde_json::json!(slot.slot_dir),
        "the launcher pointer follows the selection"
    );
    // The selected generation produced a launch-bound receipt of its own: the
    // successor, not the helper, records readiness for this selector.
    assert!(
        selected
            .activation_launch_for_selector(fixture.agent_id, 1)
            .unwrap()
            .is_none(),
        "no launch receipt exists before a process actually starts the selection"
    );
    // A Store opened before the swap is fenced at its actual mutation, not
    // just at a later CLI open. Factual late arrivals retain their own origin.
    let request = EntityId::new();
    let refused = fixture.store.request_subject_quiesce(fixture.agent_id, request).unwrap_err();
    assert!(shenko_types::authority::is_authority_fenced(&refused));
    assert!(fixture.store.subject_quiesce(request).unwrap().is_none());
    let receipt_id = EntityId::new();
    let mut batch = shenko_types::store::WriteBatch::new();
    batch.evidence_upserts.push(shenko_types::evidence::EvidenceReceipt {
        record_schema_version: 1, receipt_id, operation_id: None, attempt_id: None,
        source_id: "original-inflight-observer".into(), source_instance_id: "source-a".into(),
        source_event_key: Some("event-before-cutover".into()), producer_epoch: Some(1),
        producer_schema_version: Some("1".into()), raw_ref: original_observation,
        decoder_ref: None, decode_status: shenko_types::evidence::DecodeStatus::Uninterpreted,
        observation_level: None, normalized_ref: None, observed_at: None,
        received_commit: CommitRef::new(fixture.store.ledger.ledger_id(), LedgerSeq(0)),
    });
    fixture.store.commit(batch).expect("retired slot must retain original late evidence");
    let received = fixture.store.external_evidence(receipt_id).unwrap();
    assert_eq!(received.received_commit.ledger_id, fixture.store.ledger.ledger_id());
    assert!(received.received_commit.seq.0 > retired_activation.w1.unwrap().seq.0);

    // A real runtime backup is not an unbound data copy, even under a new
    // layout with no current-slot or versions directory. Preserve its facts
    // but refuse fresh authority rather than silently dropping the fence.
    let detached_home = fixture.data_dir.join("detached-copy-home");
    let detached_db = detached_home.join("data").join(SLOT_DB_FILENAME);
    fs::create_dir_all(detached_db.parent().unwrap()).unwrap();
    slots::backup_database(&slot.db_path, &detached_db).unwrap();
    let detached = Store::open(detached_db, detached_home.join("cas")).unwrap();
    let copied_selector = detached.activation_selector(fixture.agent_id).unwrap();
    let detached_request = EntityId::new();
    let refused = detached.request_subject_quiesce(fixture.agent_id, detached_request).unwrap_err();
    assert!(shenko_types::authority::is_authority_fenced(&refused));
    assert!(detached.subject_quiesce(detached_request).unwrap().is_none());
    assert_eq!(detached.activation_selector(fixture.agent_id).unwrap(), copied_selector);
    drop(detached);

    // Resolving a different parent of the same old database must not turn it
    // into a writable data copy. No new runtime or dispatch is launched here.
    let alias_dir = fixture.data_dir.join("retired-database-alias");
    fs::create_dir_all(&alias_dir).unwrap();
    let alias_db = alias_dir.join(SLOT_DB_FILENAME);
    std::os::unix::fs::symlink(fixture.live_slot.join(SLOT_DB_FILENAME), &alias_db).unwrap();
    let alias = Store::open(alias_db, fixture.data_dir.join("cas")).unwrap();
    let intent = shenko_store::MemoryIntentRecord::accepted(
        EntityId::new(), fixture.agent_id, "save", "personal", "retired alias must not write",
        None, Some(EntityId::new()),
    );
    let refused = alias.admit_memory_intent(&intent, None).unwrap_err();
    assert!(shenko_types::authority::is_authority_fenced(&refused));
    drop(alias);
    selected.request_subject_quiesce(fixture.agent_id, request)
        .expect("current selected slot still admits a fresh control mutation");
    let cancelled = selected.resume_subject_quiesce(fixture.agent_id, request)
        .expect("close the admission probe before exercising rollback's own boundary");
    assert_eq!(cancelled.state, shenko_store::runtime_boundary::SubjectQuiesceState::Cancelled);

    // A real successor owns this same subject before producing its first S1;
    // the historical committed_at and genesis still belong to A.
    assert_eq!(new_head.committed_step_no, 0);
    assert_ne!(selected.ledger.ledger_id(), new_head.committed_at.ledger_id);
    assert_eq!(selected.get_existing_agent_id().unwrap(), Some(fixture.agent_id));
    assert_eq!(selected.installation_binding().unwrap().subject.unwrap().agent_id, fixture.agent_id);
    assert_eq!(Store::inspect_installation_binding(&slot.db_path).unwrap().subject.unwrap().agent_id, fixture.agent_id);

    // A candidate backup carries the local witness as bytes but rekeys its
    // writer. Neither that copied witness nor the old route grants identity.
    let copied = slots::copy_slot(
        &slot, &SlotLayout::new(fixture.data_dir.clone()), &RuntimeGeneration::new("unselected-copy"),
    ).unwrap();
    let copied_store = Store::open(copied.db_path, fixture.data_dir.join("cas")).unwrap();
    assert_ne!(copied_store.ledger.ledger_id(), selected.ledger.ledger_id());
    assert_eq!(copied_store.get_existing_agent_id().unwrap(), None);
    drop(copied_store);

    // Ordinary peer replication retains the exact foreign subject history,
    // including activation facts, without the local materialization witness.
    let mut archive = Vec::new();
    selected.write_cognition_archive(&Default::default(), None, &mut archive).unwrap();
    let peer_db = fixture.data_dir.join("peer.db");
    let peer = Store::open(peer_db.clone(), fixture.data_dir.join("cas")).unwrap();
    let imported = peer.import_cognition_archive(&archive[..], &Default::default()).unwrap();
    assert!(imported.conflicts.is_empty(), "foreign history must remain readable: {:?}", imported.conflicts);
    assert_eq!(peer.get_existing_agent_id().unwrap(), None);
    drop(peer);
    let peer = Store::open(peer_db, fixture.data_dir.join("cas")).unwrap();
    assert_eq!(peer.get_existing_agent_id().unwrap(), None);
    drop(peer);

    // Reconstruct the exact older on-disk shape: the selector CAS and both
    // records exist, but its producer had no local successor witness table.
    drop(selected);
    let legacy = rusqlite::Connection::open(&slot.db_path).unwrap();
    legacy.execute_batch("DROP TABLE local_successor_materializations").unwrap();
    drop(legacy);
    let detached_root = fixture.data_dir.join("detached-legacy");
    fs::create_dir(&detached_root).unwrap();
    let detached_db = detached_root.join(SLOT_DB_FILENAME);
    slots::backup_database(&slot.db_path, &detached_db).unwrap();
    let detached = Store::open(detached_db, detached_root.join("cas")).unwrap();
    assert_eq!(detached.get_existing_agent_id().unwrap(), None);
    drop(detached);
    let withheld_source = fixture.data_dir.join("withheld-retired-slot");
    fs::rename(&fixture.live_slot, &withheld_source).unwrap();
    let missing_source = Store::open(slot.db_path.clone(), fixture.data_dir.join("cas"));
    fs::rename(&withheld_source, &fixture.live_slot).unwrap();
    assert!(missing_source.is_err(), "legacy identity cannot be recovered without its retained physical source");
    let selected = Store::open(slot.db_path.clone(), fixture.data_dir.join("cas")).unwrap();
    assert_eq!(selected.get_existing_agent_id().unwrap(), Some(fixture.agent_id));
    assert_eq!(selected.activation_selector(fixture.agent_id).unwrap().as_ref(), Some(&outcome.selector));
    assert_eq!(selected.activation_record(record.activation_id).unwrap().as_ref(), Some(&outcome.record));
    let (recovered_head, recovered_step) = selected.load_subject(fixture.agent_id).unwrap();
    assert_eq!(serde_json::to_value(&recovered_head).unwrap(), serde_json::to_value(&new_head).unwrap());
    assert_eq!(serde_json::to_value(&recovered_step).unwrap(), serde_json::to_value(&new_step).unwrap());
    let recovered_commit = selected.current_commit_seq().unwrap();
    drop(selected);
    let selected = Store::open(slot.db_path.clone(), fixture.data_dir.join("cas")).unwrap();
    assert_eq!(selected.get_existing_agent_id().unwrap(), Some(fixture.agent_id));
    assert_eq!(selected.current_commit_seq().unwrap(), recovered_commit,
        "legacy identity materialization must not repeat on the next reopen");

    // The actual selected generation now rolls back through the retained
    // executable and typed import. Keep the forward recovery closure's frozen
    // bindings; rollback adds only its current authority and original identity.
    let selected = Arc::new(selected);
    let rollback_service = UpdateService::new(
        fixture.data_dir.clone(), slot.slot_dir.clone(), Arc::clone(&selected),
        Arc::new(HandoffParticipantRegistry::for_exclusively_owned_stopped_installation()),
        Arc::new(crate::build::CargoBuildProvider::default()),
    ).with_claim_source(Arc::new(FixtureAuthority));
    let original_retired_selector = fixture.store.activation_selector(fixture.agent_id).unwrap();
    let original_retired_head = serde_json::to_value(fixture.store.load_subject(fixture.agent_id).unwrap()).unwrap();
    let rollback = rollback_service.rollback(record.activation_id, 1).await
        .expect("the retained generation must accept the successful rollback");
    assert_ne!(rollback.record.activation_id, record.activation_id);
    assert_eq!(rollback.selector.selector_revision, 2);
    assert_eq!(rollback.selector.active_epoch, 3);
    assert_eq!(rollback.selector.generation, fixture.generation);
    assert_ne!(rollback.selector.state_ref, record.from_state_ref);
    let destination_slot = rollback_service.state_slot(&rollback.selector.state_ref).unwrap();
    assert_ne!(destination_slot, fixture.live_slot);
    assert_ne!(destination_slot, slot.slot_dir);
    let destination = Store::open(destination_slot.join(SLOT_DB_FILENAME), fixture.data_dir.join("cas")).unwrap();
    assert_ne!(destination.ledger.ledger_id(), selected.ledger.ledger_id());
    assert_eq!(rollback.selector.origin, ActivationOrigin::Activation {
        activation_id: rollback.record.activation_id,
    });
    assert_eq!(rollback.record.phase, ActivationPhase::Observing);
    assert_eq!(rollback.record.record_revision, 2,
        "each ledger commits Activated revision 1, then Observing revision 2");
    assert!(rollback.record.w1.is_some());
    assert_eq!(rollback.record.imported_through, rollback.record.w1);
    assert_eq!(rollback.record.rollback_plan_ref, selected_activation.rollback_plan_ref);
    assert_eq!(rollback.record.pending_operations_ref, selected_activation.pending_operations_ref);
    assert_eq!(rollback.record.inference_allocations_ref, selected_activation.inference_allocations_ref);
    let recovery = read_build_json(&selected, &rollback.record.recovery_closure_ref).unwrap();
    assert_eq!(recovery["authority"], authority_json());
    assert_eq!(recovery["rollback_of"], serde_json::json!(record.activation_id));
    assert_eq!(recovery["retained_program_closure_ref"], serde_json::to_value(&selected_activation.recovery_closure_ref).unwrap());
    assert_eq!(recovery["retained_program_state_ref"], serde_json::to_value(&record.from_state_ref).unwrap());
    assert_eq!(recovery["from_slot"], serde_json::json!(slot.slot_dir));
    assert_eq!(recovery["to_slot"], serde_json::json!(destination_slot));
    assert_eq!(rollback.fenced_head.mode, SubjectMode::Handoff);
    assert_eq!(rollback.fenced_head.software_generation, target);
    assert_eq!(selected.activation_record(rollback.record.activation_id).unwrap().as_ref(), Some(&rollback.record));
    assert_eq!(destination.activation_record(rollback.record.activation_id).unwrap().as_ref(), Some(&rollback.record));
    assert!(fixture.store.activation_record(rollback.record.activation_id).unwrap().is_none());
    assert_eq!(fixture.store.activation_selector(fixture.agent_id).unwrap(), original_retired_selector);
    assert_eq!(serde_json::to_value(fixture.store.load_subject(fixture.agent_id).unwrap()).unwrap(), original_retired_head);

    // Finish through B, the retired source of this new B -> A activation.
    // The previous one-sided Activated rewrite made this call fail with
    // OBSERVING_REVISION_CONFLICT despite a successfully committed rollback.
    rollback_service.finish_committed_handoff(fixture.agent_id).unwrap();
    let source_commit = selected.current_commit_seq().unwrap();
    let destination_commit = destination.current_commit_seq().unwrap();
    drop(destination);
    let data_dir = fixture.data_dir.clone();
    let agent_id = fixture.agent_id;
    drop(rollback_service);
    drop(selected);
    drop(fixture);

    // Close every original handle, reopen both durable ledgers, and complete
    // again through a fresh retired-source service. Neither record nor ledger
    // watermark may change on this second completion.
    let source = Arc::new(Store::open(slot.db_path, data_dir.join("cas")).unwrap());
    let destination = Store::open(destination_slot.join(SLOT_DB_FILENAME), data_dir.join("cas")).unwrap();
    assert_eq!(source.get_existing_agent_id().unwrap(), Some(agent_id),
        "local identity survives retirement without reviving the source writer");
    assert_eq!(destination.get_existing_agent_id().unwrap(), Some(agent_id));
    let retired_source = UpdateService::new(
        data_dir.clone(), slot.slot_dir, Arc::clone(&source),
        Arc::new(HandoffParticipantRegistry::for_exclusively_owned_stopped_installation()),
        Arc::new(crate::build::CargoBuildProvider::default()),
    ).with_claim_source(Arc::new(FixtureAuthority));
    for store in [source.as_ref(), &destination] {
        assert_eq!(store.activation_selector(agent_id).unwrap().as_ref(), Some(&rollback.selector));
        assert_eq!(store.activation_record(rollback.record.activation_id).unwrap().as_ref(), Some(&rollback.record));
    }
    retired_source.finish_committed_handoff(agent_id).unwrap();
    for store in [source.as_ref(), &destination] {
        assert_eq!(store.activation_selector(agent_id).unwrap().as_ref(), Some(&rollback.selector));
        assert_eq!(store.activation_record(rollback.record.activation_id).unwrap().as_ref(), Some(&rollback.record));
    }
    assert_eq!(source.current_commit_seq().unwrap(), source_commit);
    assert_eq!(destination.current_commit_seq().unwrap(), destination_commit);
    let (source_head, _) = source.load_subject(agent_id).unwrap();
    assert_eq!(source_head.mode, SubjectMode::Handoff);
    assert_eq!(source_head.software_generation, target);
    let (destination_head, destination_step) = destination.load_subject(agent_id).unwrap();
    assert_eq!(destination_head.mode, SubjectMode::Active);
    assert_eq!(destination_head.software_generation, initial_selector.generation);
    assert_eq!(destination_head.next_step_id, destination_step.step_id);
    assert_eq!(destination_step.state, SubjectStepState::Planned);
    let pointer: serde_json::Value = serde_json::from_slice(
        &fs::read(data_dir.join(slots::CURRENT_SLOT_FILENAME)).unwrap(),
    ).unwrap();
    assert_eq!(pointer["slot_dir"], serde_json::json!(destination_slot));
    drop(retired_source);
    drop(source);
    drop(destination);
    fs::remove_dir_all(data_dir).unwrap();
}


#[cfg(unix)]
fn read_build_json(store: &Store, reference: &ObjectRef) -> Result<serde_json::Value> {
    let bytes = store.cas.read_object(&reference.digest)?;
    anyhow::ensure!(Digest::blake3(&bytes) == reference.digest && bytes.len() as u64 == reference.bytes);
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(unix)]
fn verify_refused_build_observations_after_reopen(
    fixture: Installation,
    generations: &[String],
    mut evidence: FixtureEvidence,
) -> Result<()> {
    let db = fixture.live_slot.join(SLOT_DB_FILENAME);
    let dir = fixture.data_dir.clone();
    let agent = fixture.agent_id;
    drop(fixture);
    let reopened = Store::open(db, dir.join("cas"))?;
    let head = reopened.load_subject(agent)?.0;
    let events = reopened.session_events_range(EntityId(head.branch_id.0), 0, i64::MAX)?;
    evidence.record("original-reopened-session-events", &events);
    let mut observed = Vec::new();
    for event in &events {
        if event.event_type != "runtime_error" { continue; }
        let data: serde_json::Value = serde_json::from_str(&event.data)?;
        if data["kind"] != "update_prepare" { continue; }
        let reference: ObjectRef = serde_json::from_value(data["extra"]["build_receipt_ref"].clone())?;
        let receipt = read_build_json(&reopened, &reference)?;
        let generation = receipt["prepare_request"]["generation"].as_str()
            .context("original candidate generation missing")?;
        anyhow::ensure!(generations.iter().any(|expected| expected == generation));
        anyhow::ensure!(receipt["original_branch_head"]["agent_id"] == serde_json::to_value(agent)?);
        let outcome_ref: ObjectRef = serde_json::from_value(receipt["build_outcome_ref"].clone())?;
        let outcome = read_build_json(&reopened, &outcome_ref)?;
        anyhow::ensure!(outcome["artifact"]["generation"] == generation);
        anyhow::ensure!(outcome["invocation"].is_null(), "prebuilt input cannot claim a compiler invocation");
        anyhow::ensure!(outcome["validation_tests_executed_by_builder"] == false);
        let rooted = events.iter().filter(|event| event.event_type == "update_build_observation")
            .map(|event| serde_json::from_str::<serde_json::Value>(&event.data))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let expected_digest = serde_json::to_value(&reference.digest)?;
        anyhow::ensure!(rooted.iter().any(|fact| fact["build_id"] == outcome["build_id"]
            && fact["build_receipt_ref"]["digest"] == expected_digest));
        observed.push(generation.to_owned());
    }
    anyhow::ensure!(observed.len() == generations.len());
    anyhow::ensure!(reopened.activation_records(agent)?.is_empty());
    drop(reopened);
    evidence.closed_installation(&dir);
    evidence.finish()?;
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
#[cfg(unix)]
fn prepare_keeps_its_build_observation_in_raw_history_and_the_recovery_closure() -> Result<()> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let mut evidence = FixtureEvidence::new("prepared-build-observation-reopened")?;
        let fixture = installation();
        evidence.watch_installation(&fixture.data_dir);
        let generation = RuntimeGeneration::new("receipt-qualified");
        let request = EntityId::new();
        let (active_head, _) = fixture.store.load_subject(fixture.agent_id)?;
        fixture.store.request_subject_quiesce(fixture.agent_id, request)?;
        fixture.store.pause_subject_at_boundary(&active_head)?.context("durable prepare pause")?;
        let pause = fixture.store.subject_quiesce(request)?.context("durable prepare pause receipt")?;
        let (original_head, original_step) = fixture.store.load_subject(fixture.agent_id)?;
        anyhow::ensure!(original_head.mode == shenko_types::subject::SubjectMode::Paused);
        anyhow::ensure!(fixture.store.append_subject_raw_fact(&original_head, EntityId::new(), "user",
            &serde_json::json!({"text": "subject mutation during a pause"})).is_err());
        let candidate = write_executable(&fixture.data_dir, "candidate-with-receipt", &smoke_script(&generation.0));
        evidence.file("original-prebuilt-candidate", &candidate);
        let prepared = fixture.service.prepare(PrepareRequest {
            agent_id: fixture.agent_id, generation: generation.clone(),
            source: CandidateSource::Prebuilt { path: candidate.clone() }, primary_claim: None,
        }).await;
        evidence.record("original-prepare-result", &serde_json::json!({
            "result_debug": format!("{prepared:?}"),
            "original_error": prepared.as_ref().err().map(|error| format!("{error:#}")),
            "activation_record": prepared.as_ref().ok(),
        }));
        let record = prepared?;
        anyhow::ensure!(record.phase == ActivationPhase::Smoke);
        let copied_store = Store::open(
            candidate_slot(&fixture, &generation).join(SLOT_DB_FILENAME),
            fixture.data_dir.join("cas"),
        )?;
        let copied_task = copied_store.external_task(original_head.subject_root_task_id)?;
        anyhow::ensure!(copied_task.dispatch_eligibility == DispatchEligibility::Ready);
        drop(copied_store);
        let closure = read_build_json(&fixture.store, &record.recovery_closure_ref)?;
        let receipt_ref: ObjectRef = serde_json::from_value(closure["build_receipt_ref"].clone())?;
        let receipt = read_build_json(&fixture.store, &receipt_ref)?;
        anyhow::ensure!(receipt["original_branch_head"] == serde_json::to_value(&original_head)?);
        anyhow::ensure!(receipt["prepare_request"]["generation"] == generation.0);
        let outcome_ref: ObjectRef = serde_json::from_value(receipt["build_outcome_ref"].clone())?;
        let outcome = read_build_json(&fixture.store, &outcome_ref)?;
        anyhow::ensure!(outcome["artifact"]["path"] == serde_json::to_value(&candidate)?);
        anyhow::ensure!(outcome["invocation"].is_null() && outcome["source_snapshot_frozen"] == false);
        let build_id: EntityId = serde_json::from_value(outcome["build_id"].clone())?;
        anyhow::ensure!(fixture.store.append_update_build_observation(&active_head, build_id, &receipt_ref).is_err());
        fixture.store.append_update_build_observation(&original_head, build_id, &receipt_ref)?;
        anyhow::ensure!(fixture.store.append_update_build_observation(&original_head, build_id, &outcome_ref).is_err());
        let db = fixture.live_slot.join(SLOT_DB_FILENAME);
        let dir = fixture.data_dir.clone();
        let agent = fixture.agent_id;
        drop(fixture);
        let reopened = Store::open(db, dir.join("cas"))?;
        let restored = reopened.activation_record(record.activation_id)?.context("activation was lost")?;
        anyhow::ensure!(restored.recovery_closure_ref == record.recovery_closure_ref);
        let (restored_head, restored_step) = reopened.load_subject(agent)?;
        anyhow::ensure!(serde_json::to_value(restored_head)? == serde_json::to_value(&original_head)?);
        anyhow::ensure!(serde_json::to_value(restored_step)? == serde_json::to_value(original_step)?);
        anyhow::ensure!(serde_json::to_value(reopened.subject_quiesce(request)?)? == serde_json::to_value(Some(pause))?);
        let events = reopened.session_events_range(EntityId(original_head.branch_id.0), 0, i64::MAX)?;
        evidence.record("original-reopened-session-events", &events);
        let rooted = events.iter().filter(|event| event.event_type == "update_build_observation")
            .map(|event| serde_json::from_str::<serde_json::Value>(&event.data))
            .collect::<std::result::Result<Vec<_>, _>>()?;
        anyhow::ensure!(rooted.len() == 1 && rooted[0]["build_id"] == outcome["build_id"]);
        anyhow::ensure!(rooted[0]["build_receipt_ref"] == serde_json::to_value(&receipt_ref)?);
        anyhow::ensure!(rooted[0]["native_operation_settled"] == false);
        anyhow::ensure!(reopened.activation_selector(agent)?.context("working selector lost")?.selector_revision == 0);
        anyhow::ensure!(read_build_json(&reopened, &receipt_ref)? == receipt);
        let retained = reopened.retained_object_snapshot(shenko_store::RetentionLimits::default())?;
        anyhow::ensure!(retained.complete, "build retention gaps: {:?}", retained.gaps);
        for reference in [&restored.recovery_closure_ref, &receipt_ref, &outcome_ref] {
            anyhow::ensure!(retained.verified_objects.contains(&reference.digest));
        }
        // Both independently committed carriers must survive the read: the
        // original raw observation and the candidate's recovery closure.
        for table_name in ["session_events", "activation_records"] {
            anyhow::ensure!(retained.references.iter().any(|reference| matches!(&reference.origin,
                shenko_store::retained_objects::RetentionOrigin::Row { table, .. }
                    if table == table_name)));
        }
        anyhow::ensure!(reopened.current_commit_seq()? == retained.source_through.0);
        drop(reopened);
        evidence.closed_installation(&dir);
        evidence.finish()?;
        std::fs::remove_dir_all(dir)?;
        Ok(())
    })
}

#[test]
#[cfg(unix)]
fn activate_refuses_replaced_program_and_manifest_after_preparation_reopens() -> Result<()> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let fixture = installation();
        let generation = RuntimeGeneration::new("prepared-artifact-b");
        let candidate = write_executable(&fixture.data_dir, "original-b", &smoke_script(&generation.0));
        let record = fixture.service.prepare(PrepareRequest {
            agent_id: fixture.agent_id, generation: generation.clone(),
            source: CandidateSource::Prebuilt { path: candidate }, primary_claim: None,
        }).await?;
        anyhow::ensure!(record.phase == ActivationPhase::Smoke);
        let closure = read_build_json(&fixture.store, &record.recovery_closure_ref)?;
        let smoke_ref = record.smoke_evidence_ref.as_ref().context("prepared smoke was not retained")?;
        let smoke = read_build_json(&fixture.store, smoke_ref)?;
        let slot = candidate_slot(&fixture, &generation);
        let mut manifest = slots::read_slot_manifest(&slot)?;
        let program = PathBuf::from(manifest.artifact_path.as_deref().context("prepared program missing")?);
        let prepared_digest = Digest::blake3(&fs::read(&program)?);
        anyhow::ensure!(manifest.artifact_digest.as_ref() == Some(&prepared_digest));
        anyhow::ensure!(closure["to_artifact"]["path"] == serde_json::to_value(&program)?);
        anyhow::ensure!(closure["to_artifact"]["digest"] == serde_json::to_value(&prepared_digest)?);
        let live_slot = fixture.live_slot.clone();
        let dir = fixture.data_dir.clone();
        let agent = fixture.agent_id;
        drop(fixture);

        let reopened = Arc::new(Store::open(live_slot.join(SLOT_DB_FILENAME), dir.join("cas"))?);
        anyhow::ensure!(reopened.activation_record(record.activation_id)?.as_ref() == Some(&record));
        let selector_before = reopened.activation_selector(agent)?.context("working selector missing")?;
        let head_before = reopened.load_subject(agent)?.0;
        let service = UpdateService::new(
            dir.clone(), live_slot, Arc::clone(&reopened),
            Arc::new(HandoffParticipantRegistry::for_exclusively_owned_stopped_installation()),
            Arc::new(crate::build::CargoBuildProvider::default()),
        ).with_claim_source(Arc::new(FixtureAuthority));

        // Both mutable witnesses now agree about C, while the sealed
        // preparation and successful smoke still describe the original B.
        let replacement = b"#!/bin/sh\nexit 23\n";
        fs::write(&program, replacement)?;
        let replacement_digest = Digest::blake3(replacement);
        anyhow::ensure!(replacement_digest != prepared_digest);
        manifest.artifact_digest = Some(replacement_digest.clone());
        slots::write_slot_manifest(&slot, &manifest)?;
        anyhow::ensure!(slots::read_slot_manifest(&slot)?.artifact_digest == Some(replacement_digest.clone()));
        anyhow::ensure!(Digest::blake3(&fs::read(&program)?) == replacement_digest);
        let error = match service.activate(record.activation_id, selector_before.selector_revision).await {
            Err(error) => error,
            Ok(_) => anyhow::bail!("a different program was admitted under B's preparation"),
        };
        anyhow::ensure!(format!("{error:#}").contains("does not match the sealed prepared artifact digest"),
            "the refusal did not identify the original preparation: {error:#}");
        anyhow::ensure!(reopened.activation_selector(agent)?.as_ref() == Some(&selector_before));
        anyhow::ensure!(serde_json::to_value(reopened.load_subject(agent)?.0)? == serde_json::to_value(&head_before)?);
        anyhow::ensure!(reopened.open_subject_quiesce(agent)?.is_none());
        anyhow::ensure!(reopened.activation_record(record.activation_id)?.as_ref() == Some(&record));
        anyhow::ensure!(read_build_json(&reopened, &record.recovery_closure_ref)? == closure);
        anyhow::ensure!(read_build_json(&reopened, smoke_ref)? == smoke);
        drop(service);
        drop(reopened);
        fs::remove_dir_all(dir)?;
        Ok(())
    })
}

/// Full A -> B takeover + new facts committed on B + tampered rollback refusal
/// against immutable sealed `from_artifact` + clean B -> A rollback preserving
/// B's new facts and verifying complete CAS object closure on both slots.
#[tokio::test]
#[cfg(unix)]
async fn ab_takeover_and_rollback_preserves_b_facts_verifies_sealed_custody_and_clean_closure() {
    let fixture = installation();
    let initial_generation = fixture.generation.clone();
    let target = RuntimeGeneration::new("gen-b-closure");
    let candidate = write_executable(&fixture.data_dir, "candidate-b-closure", &smoke_script(&target.0));
    let record = fixture
        .service
        .prepare(PrepareRequest {
            agent_id: fixture.agent_id,
            generation: target.clone(),
            source: CandidateSource::Prebuilt { path: candidate },
            primary_claim: None,
        })
        .await
        .expect("prepare(gen-b) must succeed");

    let slot_b = candidate_slot(&fixture, &target);
    assert!(
        !slot_b.join("recovery-programs").exists(),
        "copy_slot must never duplicate installation-level recovery-programs into version slots"
    );

    let activated = fixture
        .service
        .activate(record.activation_id, 0)
        .await
        .expect("activate(gen-b) must succeed");
    assert_eq!(activated.selector.selector_revision, 1);
    assert_eq!(activated.selector.generation, target);

    // Commit a new durable fact on live B after activation.
    let store_b = Arc::new(Store::open(slot_b.join(SLOT_DB_FILENAME), fixture.data_dir.join("cas")).unwrap());
    // Commit the original A-planned step on B through the ordinary Store S1
    // path. A has no peer-B baseline for it: this is the actual rollback race,
    // not a fabricated SQL conflict or merely a new unrelated row.
    use shenko_types::subject::{StepDecision, SubjectModelOutcome};
    let (head, mut step) = store_b.load_subject(fixture.agent_id).unwrap();
    let original_step_id = step.step_id;
    let base_revision = step.record_revision.0;
    let scope = EntityId(head.branch_id.0);
    let profile = Digest::blake3(b"rollback-committed-b-step");
    let ledger = shenko_context_policy::WindowLedger::new(Arc::new(
        shenko_context_policy::StoreWindowLog::new(store_b.clone(), scope)));
    ledger.rebind_model(1, &profile.0).unwrap();
    let window = ledger.current().unwrap();
    let staged = store_b.stage_subject_inputs(&head, &step, &[]).unwrap();
    let input_raw_event_ids: Vec<_> = staged.iter().map(|record| record.event_id).collect();
    let events: Vec<_> = staged.iter().map(|record| {
        let data: serde_json::Value = serde_json::from_str(&record.data).unwrap();
        data["inbox_event"].clone()
    }).collect();
    let plan = serde_json::json!({
        "schema_version": 12, "step_id": step.step_id, "step_no": step.step_no,
        "events": events, "reconciliation_docket": [], "semantic_wait": null,
        "identity": null, "identity_provider_revision": "shenko.identity/default@1",
        "provider_binding": null,
        "provider_selection": {"schema_version": 1, "binding": null, "model": null,
            "profile_id": null, "profile_revision": null, "credential_fingerprint": null,
            "resource_domain_id": null, "serializer_revision": null},
        "request_id": "00000000-0000-0000-0000-000000000000",
        "context": {
            "source": { "scope_id": scope,
                "source_commit_seq": store_b.current_commit_seq().unwrap(),
                "leaf_seq": store_b.session_leaf_seq(scope).unwrap(),
                "input_raw_event_ids": input_raw_event_ids, "window_id": window.id,
                "window_generation": window.generation, "model_generation": 1 },
            "profile_digest": profile,
            "estimated_input_tokens": null, "budget_input_tokens": null,
            "trigger_budget_input_tokens": null,
            "budget_provenance": "Store fixture without measured current input",
            "reserved_output_tokens": 4096, "unfinished_call_ids": [],
            "capabilities": null, "observed_input_tokens": null,
            "token_counter": "heuristic:cjk-1-other-4@1; not a provider tokenizer",
            "policy_contract": shenko_context_policy::CONTRACT_VERSION,
            "selection": {"outcome": "unavailable", "reason": "store_fixture_without_model_capabilities"}
        },
        "payload": {"system_prompt": "paused successor metadata fixture", "messages": [],
            "max_tokens": 4096, "tools": []}
    });
    step.input_plan_ref = Some(store_b.cas.seal_object(
        &serde_json::to_vec(&plan).unwrap(), "application/json", "input_plans", "subject_step_input", 12,
    ).unwrap().object);
    step.state = SubjectStepState::Preparing;
    step.record_revision = RecordRevision(base_revision + 1);
    store_b.upsert_step(&step, &head, RecordRevision(base_revision)).unwrap();
    step.state = SubjectStepState::AwaitingModel;
    step.record_revision = RecordRevision(base_revision + 2);
    step.active_request_id = Some(EntityId::new());
    store_b.upsert_step(&step, &head, RecordRevision(base_revision + 1)).unwrap();
    let raw = store_b.cas.seal_object(
        b"fixture result", "text/plain", "test", "raw", 1,
    ).unwrap().object;
    step.model_result_ref = Some(raw.clone());
    step.model_outcome_ref = Some(seal(&store_b, &serde_json::to_value(SubjectModelOutcome {
        schema_version: 2, tool_calls: vec![], request_id: step.active_request_id.unwrap(), result_ref: raw.clone(),
        stop_reason: "end_turn".into(), raw_response: "fixture result".into(), usage: None,
    }).unwrap()));
    step.state = SubjectStepState::ResultRecorded;
    step.record_revision = RecordRevision(base_revision + 3);
    store_b.upsert_step(&step, &head, RecordRevision(base_revision + 2)).unwrap();
    let successor = EntityId::new();
    let decision = StepDecision {
        schema_version: 8,
        output: shenko_types::output::ParsedOutput {
            direct_input_ids: Vec::new(), schema_version: 5, step_id: step.step_id, raw_ref: raw,
            text: "fixture result".into(), controls: vec![],
        },
        identity_intent: None, step_id: step.step_id,
        input_plan_ref: step.input_plan_ref.clone().unwrap(), model_result_ref: step.model_result_ref.clone(),
        applied_steering_refs: vec![], event_dispositions: vec![], delegated_task_intents: vec![],
        child_dialogue_intents: vec![], memory_intents: vec![], policy_intents: vec![],
        publication_intents: vec![], pending_obligations: vec![], attention_policy: None,
        evidence_refs: vec![], unknown_acknowledgements: vec![], successor_step_id: successor,
    };
    step.decision_ref = Some(seal(&store_b, &serde_json::to_value(decision).unwrap()));
    step.state = SubjectStepState::Committed;
    step.record_revision = RecordRevision(base_revision + 4);
    store_b.commit_step_and_advance_head(&step, &head, successor).unwrap();
    let (head_b, _) = store_b.load_subject(fixture.agent_id).unwrap();
    assert_eq!(head_b.committed_step_id, Some(original_step_id));
    let original_retired_selector = fixture.store.activation_selector(fixture.agent_id).unwrap();
    let original_retired_boundary = serde_json::to_value(fixture.store.load_subject(fixture.agent_id).unwrap()).unwrap();
    let b_fact_ref = seal(
        &store_b,
        &serde_json::json!({
            "schema_version": 1,
            "kind": "post_takeover_fact_on_b",
            "fact": "must survive B -> A rollback",
        }),
    );
    let b_observation_id = EntityId::new();
    store_b
        .append_update_build_observation(&head_b, b_observation_id, &b_fact_ref)
        .expect("B must commit new durable facts");

    let rollback_service = UpdateService::new(
        fixture.data_dir.clone(),
        slot_b.clone(),
        Arc::clone(&store_b),
        Arc::new(HandoffParticipantRegistry::for_exclusively_owned_stopped_installation()),
        Arc::new(crate::build::CargoBuildProvider::default()),
    )
    .with_claim_source(Arc::new(FixtureAuthority));

    // Tamper BOTH mutable slot A witnesses (slot.json + retained executable)
    // so they agree on a rogue binary while immutable sealed `from_artifact`
    // still binds the real generation A binary. Rollback MUST refuse BEFORE
    // quiescing B.
    let original_manifest = slots::read_slot_manifest(&fixture.live_slot).unwrap();
    let retained_path = PathBuf::from(original_manifest.artifact_path.as_ref().unwrap());
    let original_binary = fs::read(&retained_path).unwrap();
    let rogue_binary = b"#!/bin/sh\nexit 42\n";
    fs::write(&retained_path, rogue_binary).unwrap();
    let mut tampered_manifest = original_manifest.clone();
    tampered_manifest.artifact_digest = Some(Digest::blake3(rogue_binary));
    slots::write_slot_manifest(&fixture.live_slot, &tampered_manifest).unwrap();

    let tamper_err = rollback_service
        .rollback(record.activation_id, 1)
        .await
        .expect_err("rollback must refuse tampered retained manifest/binary against sealed from_artifact");
    assert!(
        format!("{tamper_err:#}").contains("does not match the sealed previous route authority"),
        "expected sealed previous route refusal, got: {tamper_err:#}"
    );
    assert!(
        store_b.open_subject_quiesce(fixture.agent_id).unwrap().is_none(),
        "pre-quiesce custody refusal must never quiesce live B"
    );
    assert_eq!(store_b.load_subject(fixture.agent_id).unwrap().0.mode, SubjectMode::Active);
    assert_eq!(
        store_b.activation_selector(fixture.agent_id).unwrap().unwrap().selector_revision,
        1
    );

    // Restore original retained executable & manifest, then execute real B -> A rollback.
    fs::write(&retained_path, &original_binary).unwrap();
    slots::write_slot_manifest(&fixture.live_slot, &original_manifest).unwrap();

    let rollback = rollback_service
        .rollback(record.activation_id, 1)
        .await
        .expect("verified rollback B -> A must succeed");
    assert_eq!(rollback.selector.selector_revision, 2);
    assert_eq!(rollback.selector.active_epoch, 3);
    assert_eq!(rollback.selector.generation, initial_generation);
    assert_eq!(rollback.fenced_head.mode, SubjectMode::Handoff);
    assert_eq!(rollback.fenced_head.software_generation, target);

    let rollback_slot = rollback_service.state_slot(&rollback.selector.state_ref).unwrap();
    assert_ne!(rollback_slot, fixture.live_slot);
    assert_ne!(rollback_slot, slot_b);
    let rollback_store = Store::open(rollback_slot.join(SLOT_DB_FILENAME), fixture.data_dir.join("cas")).unwrap();
    assert_ne!(rollback_store.ledger.ledger_id(), store_b.ledger.ledger_id());
    assert_eq!(fixture.store.activation_selector(fixture.agent_id).unwrap(), original_retired_selector);
    assert_eq!(serde_json::to_value(fixture.store.load_subject(fixture.agent_id).unwrap()).unwrap(), original_retired_boundary,
        "retired A remains an exact historical recovery witness");
    let current_b_step: String = rusqlite::Connection::open_with_flags(slot_b.join(SLOT_DB_FILENAME),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap().query_row(
            "SELECT data FROM subject_steps WHERE step_id=?1", [original_step_id.to_string()],
            |row| row.get(0)).unwrap();
    let restored_b_step: String = rusqlite::Connection::open_with_flags(rollback_slot.join(SLOT_DB_FILENAME),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap().query_row(
            "SELECT data FROM subject_steps WHERE step_id=?1", [original_step_id.to_string()],
            |row| row.get(0)).unwrap();
    assert_eq!(restored_b_step, current_b_step, "B's exact committed S1 survives; no merge or replay");
    rollback_service.finish_committed_handoff(fixture.agent_id).unwrap();

    // Verify B's new fact survived into the new A state and all retained slots.
    let a_events = rollback_store
        .session_events_range(EntityId(head_b.branch_id.0), 0, i64::MAX)
        .unwrap();
    let expected_obs_id = b_observation_id.to_string();
    let expected_fact_digest = b_fact_ref.digest.to_string();
    assert!(
        a_events.iter().any(|event| {
            event.event_type == "update_build_observation"
                && event.data.contains(&expected_obs_id)
                && event.data.contains(&expected_fact_digest)
        }),
        "new fact committed on B must be preserved in A after rollback"
    );
    assert_eq!(
        read_build_json(&rollback_store, &b_fact_ref).unwrap()["fact"],
        serde_json::json!("must survive B -> A rollback")
    );

    let retained_a = rollback_store
        .retained_object_snapshot(shenko_store::RetentionLimits::default())
        .unwrap();
    assert!(retained_a.complete, "slot A retention gaps: {:?}", retained_a.gaps);
    assert!(retained_a.verified_objects.contains(&b_fact_ref.digest));

    let cas = shenko_store::ContentStore::open_existing(fixture.data_dir.join("cas")).unwrap();
    for db_path in [
        fixture.live_slot.join(SLOT_DB_FILENAME),
        slot_b.join(SLOT_DB_FILENAME),
        rollback_slot.join(SLOT_DB_FILENAME),
    ] {
        let conn = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        let closure = shenko_store::roots::referenced_objects(&conn, &cas).unwrap();
        assert!(
            closure.missing.is_empty(),
            "slot {} object closure must have zero missing objects, missing={:?}",
            db_path.display(),
            closure.missing
        );
    }

    drop(rollback_service);
    drop(rollback_store);
    drop(store_b);
    fixture.cleanup();
}
