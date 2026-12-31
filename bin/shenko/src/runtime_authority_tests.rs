use super::*;
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use shenko_store::{SubjectRequestAttempt, SubjectRequestState, SubjectRequestTerminal};
use shenko_types::{
    ids::{RecordRevision, TaskRevision},
    inbox::{InboxEvent, InboxEventKind},
    store::RawInboxEvent,
    subject::{StepDecision, SubjectBranchHead, SubjectModelOutcome, SubjectStep, SubjectStepState},
    task::{AbortScope, DispatchEligibility, TaskOwner, TaskRecord, TaskState},
};

struct Fixture(PathBuf);
impl Fixture {
    fn seeded() -> Result<(Self, Arc<Store>, EntityId)> {
        let path = std::env::temp_dir().join(format!("shenko-authority-{}", EntityId::new()));
        std::fs::create_dir_all(&path)?;
        let fixture = Self(path);
        let store = fixture.open()?;
        let home = shenko_seed::Bootstrap::new(shenko_seed::SeedConfig {
            data_dir: fixture.0.clone(), ..Default::default()
        }).prepare(store.ledger.ledger_id())?;
        let agent = crate::runtime_bootstrap::bootstrap_genesis(&store, None, &home.manifest, &shenko_seed::ModelProfile::from_env())?;
        Ok((fixture, store, agent))
    }
    fn dispatched(explicit_attempt: bool) -> Result<(Self, Arc<Store>, EntityId, SubjectRequestAttempt)> {
        let (fixture, store, agent) = Self::seeded()?;
        let request = Self::arm(&store, agent, explicit_attempt)?;
        store.mark_subject_request_dispatched(request.request_id)?;
        Ok((fixture, store, agent, request))
    }
    fn arm(store: &Arc<Store>, agent: EntityId, explicit_attempt: bool) -> Result<SubjectRequestAttempt> {
        let (head, mut step) = store.load_subject(agent)?;
        let plan = crate::recovery_integration_tests::prepare_fixture_s0(store, &head, &step);
        let old_revision = step.record_revision;
        step.state = SubjectStepState::Preparing;
        step.input_plan_ref = Some(plan.clone());
        step.record_revision = old_revision.next();
        store.upsert_step(&step, &head, old_revision)?;
        let request = SubjectRequestAttempt { schema_version: 1,
            request_id: EntityId::new(), attempt_id: EntityId::new(), agent_id: agent,
            step_id: step.step_id, send_id: None, state: SubjectRequestState::Armed,
            input_plan_ref: plan, payload_digest: Digest::blake3(b"original request"),
            provider_binding_digest: Digest::blake3(b"original provider"), terminal: None, resolved_terminal: None,
            created_commit: head.committed_at };
        let old_revision = step.record_revision;
        step.state = SubjectStepState::AwaitingModel;
        step.active_request_id = Some(request.request_id);
        step.active_attempt_id = explicit_attempt.then_some(request.attempt_id);
        step.record_revision = old_revision.next();
        store.upsert_step_arming_request(&step, &head, old_revision, None, &request)?;
        Ok(request)
    }
    fn open(&self) -> Result<Arc<Store>> {
        Ok(Arc::new(Store::open(self.0.join("shenko.db"), self.0.join("cas"))?))
    }
}
impl Drop for Fixture {
    fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.0); }
}

/// Real read-only wire evidence qualifies the fixture's local binding. The
/// finite HTTP owner is joined before returning; no generation, environment
/// override or synthetic primary/control grant is involved.
fn observe_fixture_model(path: &Path, store: &Store) -> Result<()> {
    let probe = tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let endpoint = format!("http://{}", listener.local_addr()?);
        let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(
            shenko_broker::local_provider::LocalModelProvider::new(endpoint, "authority-metadata-fixture".into()), 1)?;
        let server = tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(5), async move {
                let route = "/v1/models";
                let status = "200 OK";
                let body = r#"{"data":[{"id":"authority-metadata-fixture","max_model_len":65536}]}"#;
                let (mut socket, _) = listener.accept().await?;
                let mut request = Vec::new();
                while !request.windows(4).any(|part| part == b"\r\n\r\n") {
                    let mut chunk = [0_u8; 1024];
                    let count = socket.read(&mut chunk).await?;
                    anyhow::ensure!(count > 0, "metadata request closed before its headers");
                    request.extend_from_slice(&chunk[..count]);
                    anyhow::ensure!(request.len() <= 16 * 1024, "metadata request exceeds fixture bound");
                }
                let request = std::str::from_utf8(&request)?;
                anyhow::ensure!(request.starts_with(&format!("GET {route} HTTP/1.1\r\n")),
                    "fixture received an unexpected request; only metadata GETs are permitted");
                socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
                Ok::<(), anyhow::Error>(())
            }).await.context("owned metadata fixture exceeded five seconds")?
        });
        let observed = tokio::time::timeout(Duration::from_secs(5), handle.probe_binding(shenko_broker::ProbeScope::ModelMetadata)).await;
        // Join on probe failure too; a timeout never leaves a fixture server
        // running behind the authority/crash journey it was meant to prepare.
        let served = server.await.context("owned metadata fixture task failed")?;
        served?;
        observed.context("fixture model probe exceeded five seconds")?
    })?;
    assert_eq!(probe.usability, shenko_broker::BindingUsability::Available);
    let profile = shenko_seed::ModelProfile {
        provider: Some("local".into()), model: Some("authority-metadata-fixture".into()),
        configured: true, capacity: shenko_seed::ModelCapacity::Unprobed,
    };
    let profile_digest = Digest::blake3(&serde_json::to_vec(&profile)?);
    let original = store.cas.seal_object(&serde_json::to_vec(&probe)?, "application/json",
        "authority-fixture", "model-capability-probe", 1)?.object;
    let mut eligibility = shenko_node::ModelEligibility::default();
    eligibility.observe(profile_digest.clone(), shenko_node::ModelUsabilityOutcome::Available,
        shenko_node::ModelUsabilityEvidence {
            evidence_digest: original.digest, source: shenko_node::ModelUsabilitySource::CapabilityProbe,
            observed_at: probe.observed_at,
            valid_until: probe.observed_at + chrono::Duration::minutes(15),
        })?;
    let runtime_id = EntityId::new();
    let candidate = eligibility.candidate(runtime_id, &profile_digest, None)
        .context("real fixture metadata did not establish an eligible binding")?;
    crate::node_sync::open_node(path, store)?.advertise_component_runtime(runtime_id, Some(candidate))?;
    Ok(())
}

fn runtime(path: &Path, store: &Arc<Store>) -> Result<Arc<RuntimeAuthority>> {
    let cancel = CancellationToken::new();
    observe_fixture_model(path, store)?;
    crate::node_sync::establish_primary(path, store, &cancel)?.context("fixture singleton primary")?;
    let runtime = RuntimeAuthority::attach(path, store, cancel)?;
    runtime.recover_before_consumers()?;
    runtime.activate()?;
    Ok(runtime)
}

fn pending(store: &Store, agent: EntityId, owner: Option<EntityId>) -> Result<(TaskRecord, RawInboxEvent)> {
    let (head, _) = store.load_subject(agent)?;
    let mut task = store.get_task(head.subject_root_task_id)?.context("subject root missing")?;
    task.task_id = EntityId::new();
    task.task_revision = TaskRevision(0);
    task.record_revision = RecordRevision(0);
    task.kind = "fixture.native".into();
    task.owner = TaskOwner::Task { id: owner.unwrap_or(head.subject_root_task_id) };
    task.input_ref = store.cas.seal_object(b"{\"input\":\"frozen\"}", "application/json", "fixture", "json", 1)?.object;
    task.state = TaskState::Pending { checkpoint_ref: None };
    task.created_by_step_id = None;
    task.dispatch_eligibility = DispatchEligibility::Ready;
    task.memos.clear();
    task.memos.insert("native_input".into(), "object".into());
    task.memos.insert("intent_id".into(), serde_json::json!(task.task_id));
    let event = InboxEvent { event_id: EntityId::new(), kind: InboxEventKind::SystemEvent,
        source: "authority-fixture".into(), created_at: chrono::Utc::now(),
        payload: serde_json::json!({"task_id":task.task_id}) };
    let raw = RawInboxEvent { event_id: event.event_id, agent_id: agent, source: event.source.clone(),
        kind: "system_event".into(), payload_json: serde_json::to_string(&event)?,
        received_at_ms: event.created_at.timestamp_millis() };
    Ok((task, raw))
}

/// Pauses the real provider around its chosen-value/Node reservation boundary;
/// it does not replace authority with a mock. BeforeNativeArmOrder reproduces
/// a sibling claim after the arm's Store preparation but before its choice.
#[derive(Clone, Copy)]
enum PausePoint { BeforeNativeArmOrder(EntityId), BeforeNativeCompletionOrder(EntityId), AfterSubjectArmOrder, AfterDispatchOrder, LocalPark(EntityId), AfterOrder, AfterAcquire }
struct PauseAuthority {
    inner: Arc<RuntimeAuthority>,
    point: PausePoint,
    once: AtomicBool,
    reached: SyncSender<()>,
    release: Mutex<Receiver<()>>,
}
impl PauseAuthority {
    fn pause(&self) -> Result<(), ShenkoError> {
        if self.once.swap(false, Ordering::AcqRel) {
            self.reached.send(()).map_err(|error| ShenkoError::other(error.to_string()))?;
            self.release.lock().recv().map_err(|error| ShenkoError::other(error.to_string()))?;
        }
        Ok(())
    }
}
impl CommitAuthorityProvider for PauseAuthority {
    fn source_id(&self) -> &str { self.inner.source_id() }
    fn prepare(&self, admission: &CommitAdmission) -> Result<Option<CommitAuthorityGrant>, ShenkoError> {
        if let PausePoint::BeforeNativeArmOrder(task) = self.point
            && admission.conflict_key.starts_with(&format!("task/{task}/operation/"))
        {
            self.pause()?;
        }
        if let PausePoint::BeforeNativeCompletionOrder(task) = self.point
            && admission.conflict_key.starts_with(&format!("task/{task}/complete/"))
        {
            self.reached.send(()).map_err(|error| ShenkoError::other(error.to_string()))?;
            // Bound the wait if a regression holds a Store lock across prepare.
            self.release.lock().recv_timeout(Duration::from_secs(30))
                .map_err(|error| ShenkoError::other(error.to_string()))?;
        }
        let grant = self.inner.prepare(admission)?;
        if matches!(self.point, PausePoint::AfterDispatchOrder) && grant.is_some()
            && admission.conflict_key.starts_with("attempt/") && admission.conflict_key.ends_with("/dispatch")
        {
            self.pause()?;
        }
        if matches!(self.point, PausePoint::AfterSubjectArmOrder) && grant.is_some()
            && admission.conflict_key.contains("/request-after/")
        {
            self.pause()?;
        }
        if let PausePoint::LocalPark(task) = self.point
            && admission.conflict_key.starts_with(&format!("task/{task}/park/"))
        {
            assert!(grant.is_none());
            self.pause()?;
        }
        if matches!(self.point, PausePoint::AfterOrder) && grant.is_some() { self.pause()?; }
        Ok(grant)
    }
    fn acquire(&self, grant: Option<&CommitAuthorityGrant>) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
        let guard = self.inner.acquire(grant)?;
        if matches!(self.point, PausePoint::AfterAcquire) && grant.is_some() { self.pause()?; }
        Ok(guard)
    }
    fn acquire_installed(&self, grant: Option<&CommitAuthorityGrant>,
        permit: shenko_types::installation::InstallationPermit,
    ) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
        let guard = self.inner.acquire_installed(grant, permit)?;
        if matches!(self.point, PausePoint::AfterAcquire) && grant.is_some() { self.pause()?; }
        Ok(guard)
    }
    fn action_unmaterialized(&self, grant: &CommitAuthorityGrant) { self.inner.action_unmaterialized(grant); }
}
fn pausing(store: &Store, runtime: Arc<RuntimeAuthority>, point: PausePoint)
    -> Result<(Receiver<()>, SyncSender<()>)>
{
    let (reached, observed) = mpsc::sync_channel(1);
    let (release, proceed) = mpsc::sync_channel(1);
    store.attach_commit_authority(Arc::new(PauseAuthority { inner: runtime, point,
        once: AtomicBool::new(true), reached, release: Mutex::new(proceed) }))?;
    Ok((observed, release))
}

#[test]
fn dispatcher_park_replans_only_before_local_order() -> Result<()> {
    for isolated in [false, true] {
        let (fixture, store, agent) = Fixture::seeded()?;
        let cancel = CancellationToken::new();
        observe_fixture_model(&fixture.0, &store)?;
        crate::node_sync::establish_primary(&fixture.0, &store, &cancel)?.context("fixture primary")?;
        if isolated {
            // 先建立成员配置，再让实际 Node 与 Store 共同切到隔离分支。
            let mut node = crate::node_sync::open_node(&fixture.0, &store)?;
            node.campaign()?;
            let identity = node.local_identity()?.context("fixture identity")?;
            let branch = EntityId::new();
            node.open_availability_branch(branch, Some(agent), "isolated fixture")?;
            drop(node);
            crate::runtime_branches::fork_availability_branch(&fixture.0, &store, branch, "isolated fixture", &identity)?;
        }
        let authority = RuntimeAuthority::attach(&fixture.0, &store, cancel.clone())?;
        authority.recover_before_consumers()?;
        authority.activate()?;
        store.start_subject_dispatcher()?;
        let (parent, event) = pending(&store, agent, None)?;
        store.admit_native_task(&parent, &event)?;
        let (child, event) = pending(&store, agent, Some(parent.task_id))?;
        store.admit_native_task(&child, &event)?;
        let claim = store.claim_native_task(parent.task_id, parent.implementation_ref, false)?.context("parent claim")?;
        let point = if isolated { PausePoint::LocalPark(child.task_id) } else { PausePoint::AfterOrder };
        let (entered, release) = pausing(&store, authority.clone(), point)?;
        let service = Arc::new(shenko_subject::NativeChildService::new(store.clone(), claim.software_generation.clone()));
        let stop = CancellationToken::new();
        tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
            let dispatch = shenko_subject::dispatch::run_committed_dispatcher(
                store.clone(), service, agent, None, cancel.clone(), stop.clone(), || true);
            let advance = async {
                tokio::task::spawn_blocking(move || entered.recv_timeout(Duration::from_secs(20))).await??;
                assert!(store.park_native_task(parent.task_id, claim.task.record_revision, "reconciling", "parent moved", true)?);
                release.send(())?;
                while !cancel.is_cancelled() && store.external_task(child.task_id)?.record_revision == child.record_revision {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                stop.cancel();
                anyhow::Ok(())
            };
            tokio::time::timeout(Duration::from_secs(30), async { tokio::try_join!(dispatch, advance) }).await??;
            anyhow::Ok(())
        })?;
        let grants = crate::node_sync::open_node(&fixture.0, &store)?.committed_admissions(0)?;
        let park = grants.iter().find(|g| g.admission.conflict_key.starts_with(&format!("task/{}/park/", child.task_id)));
        let current = store.external_task(child.task_id)?;
        if isolated {
            assert!(park.is_none() && !cancel.is_cancelled());
            assert_eq!(current.record_revision, child.record_revision.next());
            assert_eq!(shenko_store::child::park_reason(&current), Some("handler_unavailable"));
            authority.finish_result(Ok(()))?;
        } else {
            let grant = park.context("missing chosen park")?;
            assert!(cancel.is_cancelled() && requires_reconstruction(&authority.finish_result(Ok(())).unwrap_err()));
            assert!(!store.control_admission_applied_here(&grant.admission)?);
            assert_eq!(current.record_revision, child.record_revision);
        }
        assert!(store.recent_runtime_errors(agent, 10)?.iter().all(|e| e.kind.as_deref() != Some("native_dispatcher")));
        assert!(store.external_operation_attempts(claim.operation_id)?.is_empty());
    }
    Ok(())
}

/// Deterministic output goes through the real parser and S1 preparation. This
/// supplies a frozen canonical result, without claiming a provider generation.
fn prepared_fixture_step(store: &Arc<Store>, agent: EntityId)
    -> Result<(SubjectBranchHead, SubjectStep, EntityId)>
{
    let (head, mut step) = store.load_subject(agent)?;
    assert_eq!(step.state, SubjectStepState::Planned);
    let raw = store.cas.seal_object(b"continue", "text/plain", "test", "raw", 1)?.object;
    step.input_plan_ref = Some(crate::recovery_integration_tests::prepare_fixture_s0(store, &head, &step));
    let prior = step.record_revision;
    step.state = SubjectStepState::Preparing;
    step.record_revision = prior.next();
    store.upsert_step(&step, &head, prior)?;
    let prior = step.record_revision;
    step.state = SubjectStepState::AwaitingModel;
    step.active_request_id = Some(EntityId::new());
    step.record_revision = prior.next();
    store.upsert_step(&step, &head, prior)?;
    let prior = step.record_revision;
    step.state = SubjectStepState::ResultRecorded;
    step.model_result_ref = Some(raw.clone());
    step.model_outcome_ref = Some(store.cas.seal_object(&serde_json::to_vec(&SubjectModelOutcome {
        tool_calls: Vec::new(),
        schema_version: 2,
        request_id: step.active_request_id.context("fixture request missing")?,
        result_ref: raw.clone(),
        stop_reason: "end_turn".into(),
        raw_response: r#"{"fixture":true,"stop_reason":"end_turn"}"#.into(),
        usage: None,
    })?, "application/json", "model_outcomes", "SubjectModelOutcome", 2)?.object);
    step.record_revision = prior.next();
    store.upsert_step(&step, &head, prior)?;
    let identity = shenko_identity::IdentityService::new(Arc::new(shenko_identity::DefaultIdentityPolicy));
    let output = shenko_subject::output::parse_output(step.step_id, raw.clone(), "continue", &identity,
        &shenko_channel_napcat::qq_test_registry(), None)?;
    let next = EntityId::new();
    let decision = StepDecision {
        schema_version: 8, step_id: step.step_id, output, identity_intent: None,
        input_plan_ref: step.input_plan_ref.clone().context("fixture S0 missing")?,
        model_result_ref: Some(raw), applied_steering_refs: vec![], event_dispositions: vec![],
        delegated_task_intents: vec![], child_dialogue_intents: vec![], memory_intents: vec![],
        policy_intents: vec![], publication_intents: vec![], pending_obligations: vec![],
        unknown_acknowledgements: vec![], attention_policy: None, evidence_refs: vec![],
        successor_step_id: next,
    };
    step.decision_ref = Some(store.cas.seal_object(&serde_json::to_vec(&decision)?,
        "application/json", "test", "StepDecision", 8)?.object);
    step.state = SubjectStepState::Committed;
    step.record_revision = step.record_revision.next();
    Ok((head, step, next))
}


#[test]
fn admission_alias_reopen_discards_only_the_unordered_arm() -> Result<()> {
    let (fixture, store, agent) = Fixture::seeded()?;
    let (task, event) = pending(&store, agent, None)?;
    store.admit_native_task(&task, &event)?;
    let authority = runtime(&fixture.0, &store)?;
    let claim = store.claim_native_task(task.task_id, task.implementation_ref.clone(), false)?
        .context("missing claim")?;
    // 断在计划已封存、尚未交给 Node 的边界，随后 park 消费同一任务修订。
    let (entered, release) = pausing(&store, authority.clone(), PausePoint::BeforeNativeArmOrder(task.task_id))?;
    drop(release);
    assert!(crate::recovery_integration_tests::arm_simulated_native_operation(
        &store, &claim, task.implementation_ref, "fixture.native").is_err());
    entered.try_recv()?;
    let prepared = || -> Result<Option<CommitAdmission>> {
        use rusqlite::OptionalExtension;
        let raw: Option<String> = rusqlite::Connection::open(fixture.0.join("shenko.db"))?.query_row(
            "SELECT admission FROM control_prepared_transitions WHERE json_extract(admission,'$.conflict_key') LIKE ?1",
            [format!("task/{}/operation/%", task.task_id)], |row| row.get(0)).optional()?;
        Ok(raw.map(|raw| serde_json::from_str(&raw)).transpose()?)
    };
    let arm = prepared()?.context("unapplied arm missing")?;
    assert!(store.park_native_task(task.task_id, claim.task.record_revision, "reconciling", "interrupted", true)?);
    let node = crate::node_sync::open_node(&fixture.0, &store)?;
    let grants = node.committed_admissions(0)?;
    let park = grants.last().context("park grant missing")?;
    assert!(park.admission.conflict_aliases.iter().any(|key| arm.conflict_aliases.contains(key)));
    let term = node.current_term()?;
    drop((node, authority, store));

    let store = fixture.open()?;
    let cancel = CancellationToken::new();
    let mut node = crate::node_sync::open_node(&fixture.0, &store)?;
    node.campaign()?;
    assert!(node.current_term()? > term && !node.is_primary()?);
    let follower = RuntimeAuthority::attach(&fixture.0, &store, cancel.clone())?;
    follower.recover_before_following()?;
    follower.recover_before_following()?;
    assert_eq!(prepared()?.as_ref(), Some(&arm));
    assert!(follower.recovery_required().is_none() && !cancel.is_cancelled());
    assert_eq!(store.control_recovery_progress()?.context("settled prefix")?.1, park.grant_id);
    observe_fixture_model(&fixture.0, &store)?;
    crate::node_sync::establish_primary(&fixture.0, &store, &cancel)?.context("selected primary")?;
    let primary = RuntimeAuthority::attach(&fixture.0, &store, cancel.clone())?;
    assert!(!primary.recover_before_consumers()?);
    assert!(!primary.recover_before_consumers()?);
    assert!(prepared()?.is_none());
    primary.activate()?;
    let error = primary.prepare(&arm).unwrap_err();
    assert!(shenko_types::authority::is_admission_superseded(&error), "{error}");
    assert!(primary.recovery_required().is_none() && !cancel.is_cancelled());
    assert_eq!(node.committed_admissions(0)?.len(), grants.len());
    assert!(store.external_operation_attempts(claim.operation_id)?.is_empty());
    assert!(store.pending_control_reconciliations(agent)?.is_empty());
    Ok(())
}

fn prepare_native_tasks(store: &Arc<Store>, agent: EntityId, tasks: &[EntityId])
    -> Result<(StepDecision, shenko_types::task::ImplementationRef)>
{
    use shenko_types::{subject::DelegationIntent, task::{ImplementationRef, NativeTaskDefinition}};
    let (head, mut step, next) = prepared_fixture_step(store, agent)?;
    let mut decision: StepDecision = serde_json::from_slice(&store.cas.read_object(
        &step.decision_ref.as_ref().context("fixture decision missing")?.digest)?)?;
    for &id in tasks {
        decision.delegated_task_intents.push(DelegationIntent {
            intent_id: id, goal: "Freeze an arm-only native request".into(),
            system_prompt: String::new(), model: None, capabilities: vec![],
            budget_hint: None, reply_grant: None,
            definition: Some(NativeTaskDefinition { kind: "fixture.native.arm".into(),
                definition_version: 1, input: serde_json::json!({"task":id}) }),
        });
    }
    step.decision_ref = Some(store.cas.seal_object(&serde_json::to_vec(&decision)?,
        "application/json", "test", "StepDecision", 8)?.object);
    store.commit_step_and_advance_head(&step, &head, next)?;
    let implementation = ImplementationRef { plugin_id: EntityId::new(),
        artifact_digest: Digest::blake3(b"runtime-authority arm fixture"), registry_revision: 1 };
    Ok((decision, implementation))
}

fn shutdown_after_claim_order(store: &Store, authority: &Arc<RuntimeAuthority>, task: EntityId,
    implementation: shenko_types::task::ImplementationRef) -> Result<anyhow::Error>
{
    let (entered, release) = pausing(store, authority.clone(), PausePoint::AfterOrder)?;
    let result = std::thread::scope(|scope| -> Result<_> {
        let claim = scope.spawn(|| store.claim_native_task(task, implementation, false));
        let ordered = entered.recv_timeout(Duration::from_secs(30));
        authority.request_shutdown();
        release.send(())?;
        ordered?;
        Ok(claim.join().expect("claim thread panicked"))
    })?;
    result.err().context("shutdown did not refuse the selected claim")
}

#[test]
fn shutdown_after_claim_order_keeps_marker_write_failure() -> Result<()> {
    let (fixture, store, agent) = Fixture::seeded()?;
    let authority = runtime(&fixture.0, &store)?;
    let task = EntityId::new();
    let (_, implementation) = prepare_native_tasks(&store, agent, &[task])?;
    let conn = rusqlite::Connection::open(fixture.0.join("shenko.db"))?;
    conn.execute_batch("CREATE TRIGGER deny_marker BEFORE INSERT ON control_materializations
        BEGIN SELECT RAISE(ABORT,'claim marker write failed'); END;")?;
    let failure = shutdown_after_claim_order(&store, &authority, task, implementation)?;
    assert!(has_storage_failure(&failure), "{failure:#}");
    assert!(authority.recovery_required().is_some());
    let failure = authority.finish_result(Err(failure)).unwrap_err();
    assert!(format!("{failure:#}").contains("claim marker write failed"));
    assert!(matches!(store.external_task(task)?.state, TaskState::Pending { .. }));
    Ok(())
}

#[test]
fn shutdown_after_claim_order_materializes_without_granting_execution() -> Result<()> {
    let (fixture, store, agent) = Fixture::seeded()?;
    let authority = runtime(&fixture.0, &store)?;
    let task = EntityId::new();
    let (_, implementation) = prepare_native_tasks(&store, agent, &[task])?;
    let refusal = shutdown_after_claim_order(&store, &authority, task, implementation)?;
    assert!(refusal.downcast_ref::<ShenkoError>()
        .is_some_and(|e| e.is_runtime_admission_closed_for(store.capabilities().incarnation)), "{refusal:#}");
    authority.finish_result(Ok(()))?;
    let node = crate::node_sync::open_node(&fixture.0, &store)?;
    let grants = node.committed_admissions(0)?;
    let chosen = grants.last().context("missing chosen claim")?;
    assert_eq!(chosen.admission.conflict_key, format!("task/{task}/claim/0"));
    assert!(store.control_admission_applied_here(&chosen.admission)?);
    let running = store.external_task(task)?;
    assert!(matches!(running.state, TaskState::Running { .. }));
    let operation = shenko_store::child::memo_uuid(&running, shenko_store::child::NATIVE_OPERATION_ID)
        .context("missing chosen operation")?;
    assert!(store.external_operation_attempts(operation)?.is_empty());
    Ok(())
}

#[test]
fn arm_only_first_claim_survives_sibling_claim_before_ordering() -> Result<()> {
    use shenko_store::child::{NATIVE_DISPATCH, NativeDispatchTransition};
    use shenko_types::{object::ObjectRef, operation::AttemptDispatchStage};

    let (fixture, store, agent) = Fixture::seeded()?;
    let authority = runtime(&fixture.0, &store)?;
    let [first, sibling] = std::array::from_fn(|_| EntityId::new());
    let (decision, implementation) = prepare_native_tasks(&store, agent, &[first, sibling])?;
    let first_claim = store.claim_native_task(first, implementation.clone(), false)?
        .context("first original claim missing")?;
    let frozen_head = store.load_subject(agent)?.0;
    let before_sibling = store.external_task(sibling)?;
    assert!(matches!(before_sibling.state, TaskState::Pending { .. }));

    // Freeze the same arm-only public API used by native handlers. A sibling
    // first claim and then a real canonical S1 commit before Node orders T1.
    // The latter advances the live subject head beyond the sealed arm input.
    // OS threads keep this deterministic without a Tokio scheduling assumption.
    let (entered, release) = pausing(&store, authority.clone(),
        PausePoint::BeforeNativeArmOrder(first))?;
    let (mut operation, mut attempt, sibling_claim, advanced_head) = std::thread::scope(|scope| -> Result<_> {
        let arming = scope.spawn(|| crate::recovery_integration_tests::arm_simulated_native_operation(
            &store, &first_claim, implementation.clone(), "fixture.native.arm"));
        let interleaved = (|| -> Result<_> {
            entered.recv_timeout(Duration::from_secs(30))?;
            anyhow::ensure!(store.external_operation_attempts(first_claim.operation_id)?.is_empty(),
                "arm wrote an attempt before its original choice");
            let sibling_claim = store.claim_native_task(sibling, implementation.clone(), false)?
                .context("interleaved sibling claim missing")?;
            anyhow::ensure!(sibling_claim.task.record_revision == RecordRevision(1),
                "sibling did not advance from Pending to its first Running revision");
            let (head, mut step, next) = prepared_fixture_step(&store, agent)?;
            let mut concurrent: StepDecision = serde_json::from_slice(&store.cas.read_object(
                &step.decision_ref.as_ref().context("missing concurrent decision")?.digest)?)?;
            let mut new_task = decision.delegated_task_intents[0].clone();
            new_task.intent_id = EntityId::new();
            concurrent.delegated_task_intents.push(new_task);
            step.decision_ref = Some(store.cas.seal_object(&serde_json::to_vec(&concurrent)?,
                "application/json", "test", "StepDecision", 8)?.object);
            store.commit_step_and_advance_head(&step, &head, next)?;
            let advanced = store.load_subject(agent)?.0;
            anyhow::ensure!(advanced.committed_step_no == frozen_head.committed_step_no + 1
                && advanced.record_revision > frozen_head.record_revision
                && advanced.committed_step_id == Some(step.step_id),
                "interleaved S1 did not advance the actual committed subject head");
            Ok((sibling_claim, advanced))
        })();
        let released = release.send(());
        drop(release);
        let armed = arming.join().map_err(|_| anyhow::anyhow!("arm-only writer panicked"))?;
        let (sibling_claim, advanced_head) = interleaved?;
        released?;
        let (operation, attempt) = armed.context("frozen T1 failed after a real S1 advanced its subject head")?;
        Ok((operation, attempt, sibling_claim, advanced_head))
    })?;
    assert!(authority.recovery_required().is_none());
    assert!(!authority.cancel.is_cancelled());
    assert_eq!(serde_json::to_value(store.load_subject(agent)?.0)?, serde_json::to_value(&advanced_head)?,
        "T1 restored the frozen head over the later S1");
    assert_eq!(serde_json::to_value(store.external_task(sibling)?)?,
        serde_json::to_value(&sibling_claim.task)?);
    assert_eq!(operation.operation_id, first_claim.operation_id);
    assert_eq!(attempt.dispatch_stage, AttemptDispatchStage::Armed);
    assert_eq!(operation.prepared_commit, attempt.armed_commit);
    assert!(!store.external_task(first)?.memos.contains_key(NATIVE_DISPATCH));
    assert!(store.external_operation_evidence(operation.operation_id)?.is_empty());

    let grants = crate::node_sync::open_node(&fixture.0, &store)?.committed_admissions(0)?;
    let grant = grants.iter().find(|grant|
        grant.admission.operation_id == Some(operation.operation_id))
        .context("original arm was not chosen by the actual Node")?;
    assert!(store.control_admission_applied_here(&grant.admission)?);
    let envelope: serde_json::Value = serde_json::from_slice(
        &store.cas.read_object(&grant.admission.payload_ref.digest)?)?;
    let reference: ObjectRef = serde_json::from_value(envelope["action"]["transition_ref"].clone())?;
    assert_eq!(reference.codec.major, 9);
    let transition: serde_json::Value =
        serde_json::from_slice(&store.cas.read_object(&reference.digest)?)?;
    assert_eq!(transition["plan"]["native_dispatch"], false);
    assert_eq!(transition["rows"]["schema_version"], 6);
    assert_eq!(transition["rows"]["original_head"], serde_json::to_value(&frozen_head)?);
    assert_eq!(transition["canonical_claim"]["admission"]["action_id"],
        serde_json::to_value(EntityId::derived("commit-admission-action-v1",
            format!("task/{first}/claim/0").as_bytes()))?);
    let intents = transition["rows"]["tables"].as_array().context("arm table witnesses missing")?
        .iter().find(|table| table["before"]["table"]["name"] == "subject_intents").context("publication witness missing")?;
    assert_eq!(intents["read_selector"], serde_json::json!({"kind":"arm_publication","task_id":first}));
    assert!(intents["before"]["rows"].as_object().context("missing publication rows")?.is_empty());
    let tasks = transition["rows"]["tables"].as_array().context("arm table witnesses missing")?
        .iter().find(|table| table["before"]["table"]["name"] == "tasks")
        .context("arm task witness missing")?;
    assert_eq!(tasks["complete_read"], false);
    assert_eq!(tasks["before"]["rows"].as_object().context("arm predecessor missing")?.len(), 1);
    assert_eq!(transition["plan"]["task"], serde_json::to_value(&first_claim.task)?);
    assert_eq!(transition["plan"]["invocation"], serde_json::to_value(&first_claim.invocation)?);
    let head_read = transition["rows"]["tables"].as_array().context("arm table witnesses missing")?
        .iter().find(|table| table["before"]["table"]["name"] == "subject_branch_heads")
        .context("arm subject-head witness missing")?;
    assert_eq!(head_read["complete_read"], false);
    assert_eq!(head_read["read_selector"], serde_json::json!({
        "kind":"direct_completion_head", "agent_id":agent,
    }));
    assert!(head_read["changes"].as_array().context("arm head changes missing")?.is_empty());

    // The scoped proof cannot turn this ordinary T1 into paired dispatch or
    // give a duplicate another permit. Its separate dispatch still owns Won.
    let before_duplicate = store.current_commit_seq()?;
    assert!(store.arm_external_operation(&first_claim.invocation, &mut operation, &mut attempt)?.is_some());
    assert_eq!(store.current_commit_seq()?, before_duplicate);
    assert_eq!(store.external_operation_attempts(operation.operation_id)?.len(), 1);
    // The open step is replaced after the Node chose the dispatch, and a step
    // commits after it chose the completion. Neither may lose the child action.
    let replace_step = || -> Result<()> {
        let (head, mut step) = store.load_subject(agent)?;
        let prior = step.record_revision;
        step.input_plan_ref = Some(crate::recovery_integration_tests::prepare_fixture_s0(&store, &head, &step));
        step.state = SubjectStepState::Preparing;
        step.record_revision = prior.next();
        store.upsert_step(&step, &head, prior)?;
        store.reselect_inference_input(&head, &step, shenko_store::subject_request::InferenceReselection::HookGraphChanged)?;
        let (replaced, _) = store.load_subject(agent)?;
        anyhow::ensure!(replaced.committed_step_no == head.committed_step_no && replaced.next_step_id != head.next_step_id,
            "the open step was not replaced");
        Ok(())
    };
    let commit_step = || -> Result<()> {
        let (head, step, next) = prepared_fixture_step(&store, agent)?;
        store.commit_step_and_advance_head(&step, &head, next)?;
        Ok(())
    };
    let step_during = |step: &dyn Fn() -> Result<()>, act: &(dyn Fn() -> Result<()> + Sync)| -> Result<()> {
        let (entered, release) = pausing(&store, authority.clone(), PausePoint::AfterOrder)?;
        std::thread::scope(|scope| {
            let acting = scope.spawn(act);
            let interleaved = entered.recv_timeout(Duration::from_secs(30)).map_err(anyhow::Error::from)
                .and_then(|()| step());
            let released = release.send(());
            acting.join().map_err(|_| anyhow::anyhow!("child action panicked"))??;
            interleaved?;
            Ok(released?)
        })
    };
    step_during(&replace_step, &|| {
        assert_eq!(store.commit_native_dispatch(&first_claim.invocation,
            operation.operation_id, attempt.attempt_id)?, NativeDispatchTransition::Won);
        Ok(())
    })?;
    assert_eq!(store.commit_native_dispatch(&first_claim.invocation,
        operation.operation_id, attempt.attempt_id)?, NativeDispatchTransition::AlreadyCommitted);
    let resolved = fixture_success(&store, &operation, &attempt)?;
    step_during(&commit_step, &|| {
        store.complete_native_task(&first_claim, &resolved)?.context("chosen completion was lost")?;
        Ok(())
    })?;
    assert!(store.external_task(first)?.is_terminal());
    assert!(authority.recovery_required().is_none());

    // A changed target remains a real dependency. Cancellation while the
    // second arm is frozen must not overwrite that task or create its T1.
    let (entered, release) = pausing(&store, authority.clone(),
        PausePoint::BeforeNativeArmOrder(sibling))?;
    let (refused, cancelled) = std::thread::scope(|scope| -> Result<_> {
        let arming = scope.spawn(|| crate::recovery_integration_tests::arm_simulated_native_operation(
            &store, &sibling_claim, implementation.clone(), "fixture.native.arm"));
        let interleaved = (|| -> Result<_> {
            entered.recv_timeout(Duration::from_secs(30))?;
            store.request_native_cancellation(sibling, EntityId::new(), EntityId::new(),
                "the original owner cancelled its frozen request", AbortScope::Task)?;
            store.external_task(sibling)
        })();
        let released = release.send(());
        drop(release);
        let armed = arming.join().map_err(|_| anyhow::anyhow!("cancelled arm writer panicked"))?;
        let cancelled = interleaved?;
        released?;
        Ok((armed.is_err(), cancelled))
    })?;
    assert!(refused, "a cancelled target regained an arm-only execution permit");
    assert_eq!(serde_json::to_value(store.external_task(sibling)?)?, serde_json::to_value(cancelled)?);
    assert!(store.external_operation(sibling_claim.operation_id).is_err());
    assert!(store.external_operation_attempts(sibling_claim.operation_id)?.is_empty());
    Ok(())
}

// #316：A 的 T2 已封存，B 在同一主体下从首次 claim 一直走到结果落库，最后才让 Node 排序 A。
#[test]
fn prepared_native_completion_survives_a_sibling_claim_dispatch_and_completion() -> Result<()> {
    use shenko_store::child::NativeDispatchTransition::Won;

    let (fixture, store, agent) = Fixture::seeded()?;
    let authority = runtime(&fixture.0, &store)?;
    let [a, b] = std::array::from_fn(|_| EntityId::new());
    let (_, implementation) = prepare_native_tasks(&store, agent, &[a, b])?;
    let head = store.load_subject(agent)?.0;
    // 另外覆盖独立 dispatch 的生产预算，已有大历史用例走的是与 T1 成对的 dispatch。
    let db = rusqlite::Connection::open(fixture.0.join("shenko.db"))?;
    db.execute_batch("CREATE TABLE native_history(id INTEGER PRIMARY KEY, payload BLOB);
        INSERT INTO native_history VALUES(1, zeroblob(129*1024*1024));")?;
    let execute = |task| -> Result<_> {
        let claim = store.claim_native_task(task, implementation.clone(), false)?.context("缺少首次 claim")?;
        let (op, attempt) = crate::recovery_integration_tests::arm_simulated_native_operation(
            &store, &claim, implementation.clone(), "fixture.native.arm")?;
        assert_eq!(store.commit_native_dispatch(&claim.invocation, op.operation_id, attempt.attempt_id)?, Won);
        Ok((claim, fixture_success(&store, &op, &attempt)?, attempt.attempt_id))
    };
    let first = execute(a)?;
    let (entered, release) = pausing(&store, authority.clone(), PausePoint::BeforeNativeCompletionOrder(a))?;
    let (prepared, first_result, second, second_result) = std::thread::scope(|scope| -> Result<_> {
        let completing = scope.spawn(|| store.complete_native_task(&first.0, &first.1));
        entered.recv_timeout(Duration::from_secs(30))?;
        let frozen: String = db.query_row(
            "SELECT admission FROM control_prepared_transitions WHERE json_extract(admission,'$.conflict_key') LIKE ?1",
            [format!("task/{a}/complete/%")], |row| row.get(0))?;
        let prepared: CommitAdmission = serde_json::from_str(&frozen)?;
        let second = execute(b)?;
        let result = store.complete_native_task(&second.0, &second.1)?.context("B 未完成")?;
        assert!(store.native_task_result(a)?.is_none());
        assert!(!store.control_admission_applied_here(&prepared)?);
        release.send(())?;
        drop(release);
        let first_result = completing.join().expect("A 的 T2 线程异常")?.context("A 未完成")?;
        Ok((prepared, first_result, second, result))
    })?;

    let grants = crate::node_sync::open_node(&fixture.0, &store)?.committed_admissions(0)?;
    let index = |task| grants.iter().position(|g| g.admission.conflict_key.starts_with(&format!("task/{task}/complete/")))
        .context("缺少 Node 的 T2 排序记录");
    let a_index = index(a)?;
    let b_index = index(b)?;
    assert!(b_index < a_index);
    assert_eq!(grants[a_index].admission, prepared);
    assert!(store.control_admission_applied_here(&prepared)?);
    assert!(store.control_admission_applied_here(&grants[b_index].admission)?);
    assert!(authority.recovery_required().is_none() && !authority.cancel.is_cancelled());
    assert_eq!(store.load_subject(agent)?.0.branch_id, head.branch_id);
    assert!(store.pending_control_reconciliations(agent)?.is_empty());
    let watermark = store.current_commit_seq()?;
    for ((claim, operation, attempt), result) in [(first, first_result), (second, second_result)] {
        assert!(store.external_task(claim.task.task_id)?.is_terminal());
        assert_eq!(store.complete_native_task(&claim, &operation)?, Some(result));
        let attempts = store.external_operation_attempts(claim.operation_id)?;
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].attempt_id, attempt);
        let evidence = store.external_operation_evidence(claim.operation_id)?;
        assert_eq!(evidence.len(), 1);
        assert_eq!(attempts[0].final_receipt_id, Some(evidence[0].receipt_id));
    }
    assert_eq!(store.current_commit_seq()?, watermark);
    assert!(db.query_row("SELECT payload=zeroblob(129*1024*1024) FROM native_history WHERE id=1",
        [], |row| row.get::<_, bool>(0))?);
    Ok(())
}

#[test]
fn dispatcher_preparation_joins_own_writer_after_host_stop() -> Result<()> {
    let (fixture, store, _) = Fixture::seeded()?;
    let authority = runtime(&fixture.0, &store)?;
    let host = crate::runtime_host::HostStop::default();
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let mut joined = false;
        let prepare = async {
            // 先交出阻塞任务，等 host 关闭准入后才让它进入真实的 Store 预留路径。
            let writer = store.clone();
            let (release, wait) = mpsc::channel();
            let task = tokio::task::spawn_blocking(move || {
                wait.recv_timeout(Duration::from_secs(10))?;
                writer.start_subject_dispatcher()
            });
            host.request();
            authority.cancel.cancelled().await;
            release.send(())?;
            let result = task.await?;
            joined = true;
            assert!(result.as_ref().is_err_and(|error| error.downcast_ref::<ShenkoError>()
                .is_some_and(|e| e.is_runtime_admission_closed_for(store.capabilities().incarnation))));
            result
        };
        let ready = crate::runtime_start::await_dispatcher_preparation(
            &host, &authority.cancel, &CancellationToken::new(), &authority, &store, std::future::pending(), prepare,
        ).await?;
        assert!(joined && !ready);
        authority.finish_result(Ok(()))
    })
}

#[tokio::test]
async fn dispatcher_preparation_preserves_unrelated_and_compound_failures() -> Result<()> {
    let (fixture, store, _) = Fixture::seeded()?;
    let host = crate::runtime_host::HostStop::default();
    host.request();
    let writer = store.capabilities().incarnation;
    let closed = |writer_incarnation| ShenkoError::RuntimeAdmissionClosed { writer_incarnation };
    let stop = |error: anyhow::Error| async {
        let authority = RuntimeAuthority::attach(&fixture.0, &store, CancellationToken::new())?;
        crate::runtime_start::await_dispatcher_preparation(
            &host, &authority.cancel, &CancellationToken::new(), &authority, &store, std::future::pending(), std::future::ready(Err(error)),
        ).await
    };
    let other = EntityId::new();
    let failure = stop(closed(other).into()).await.unwrap_err();
    assert!(failure.downcast_ref::<ShenkoError>().is_some_and(|e| e.is_runtime_admission_closed_for(other)));
    let compound = crate::runtime_host::with_cleanup(
        Err(closed(writer).into()), Err(ShenkoError::storage("ledger failed").into()), "settlement",
    ).unwrap_err();
    let failure = stop(compound).await.unwrap_err();
    assert!(format!("{failure:#}").contains("ledger failed"));
    assert!(has_storage_failure(&failure));
    let authority = RuntimeAuthority::attach(&fixture.0, &store, CancellationToken::new())?;
    authority.cancel.cancel();
    let failure = crate::runtime_start::await_dispatcher_preparation(
        &host, &authority.cancel, &CancellationToken::new(), &authority, &store, std::future::pending(),
        std::future::ready(Err(closed(writer).into())),
    ).await.unwrap_err();
    assert_eq!(failure.root_cause().to_string(), "runtime stopped during dispatcher recovery");
    Ok(())
}

#[tokio::test]
async fn dispatcher_preparation_detects_consumer_failure_before_forwarding_and_during_join() -> Result<()> {
    let (fixture, store, _) = Fixture::seeded()?;
    for before_stop in [true, false] {
        let authority = RuntimeAuthority::attach(&fixture.0, &store, CancellationToken::new())?;
        let consumer = CancellationToken::new();
        let host = crate::runtime_host::HostStop::default();
        // 不启动转发任务，精确控制 ACK 故障相对 host 关停和 join 的顺序。
        if before_stop { consumer.cancel(); }
        assert!(!authority.cancel.is_cancelled());
        host.request();
        let mut joined = false;
        let prepare = async {
            assert!(authority.cancel.is_cancelled());
            assert_eq!(authority.shutdown_requested.load(Ordering::Acquire), !before_stop);
            if !before_stop { consumer.cancel(); }
            joined = true;
            Err(ShenkoError::RuntimeAdmissionClosed {
                writer_incarnation: store.capabilities().incarnation,
            }.into())
        };
        let failure = crate::runtime_start::await_dispatcher_preparation(
            &host, &authority.cancel, &consumer, &authority, &store, std::future::pending(), prepare,
        ).await.unwrap_err();
        assert!(joined);
        assert_eq!(failure.root_cause().to_string(), "runtime stopped during dispatcher recovery");
    }
    Ok(())
}

#[test]
fn dispatcher_preparation_retains_storage_failure_during_authority_recovery() -> Result<()> {
    let (fixture, store, _) = Fixture::seeded()?;
    let authority = runtime(&fixture.0, &store)?;
    authority.request_recovery("authority changed during dispatcher preparation");
    assert!(authority.recovery_required().is_some() && authority.cancel.is_cancelled());
    let host = crate::runtime_host::HostStop::default();
    host.request();
    let result = tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(
        crate::runtime_start::await_dispatcher_preparation(
            &host, &authority.cancel, &CancellationToken::new(), &authority, &store, std::future::pending(),
            std::future::ready(Err(ShenkoError::storage("CAS lease failed").into())),
        ),
    );
    assert!(store.ledger.writer_is_open());
    let failure = authority.finish_result(result.map(|_| ())).unwrap_err();
    assert!(matches!(failure.downcast_ref::<ShenkoError>(), Some(ShenkoError::Storage(message))
        if message == "CAS lease failed"));
    assert!(has_storage_failure(&failure) && !requires_reconstruction(&failure));
    assert!(format!("{failure:#}").contains("runtime stopped during dispatcher recovery"));
    Ok(())
}

#[test]
fn reserved_store_commit_and_ancestor_cancellation_fence_live_owners() -> Result<()> {
    let (fixture, store, agent, original_request) = Fixture::dispatched(true)?;
    let old = runtime(&fixture.0, &store)?;
    let bound = store.load_subject(agent)?.0;
    assert_eq!(store.activation_selector(agent)?.context("selector missing")?.active_epoch, bound.controller_epoch.0);
    let pause = store.request_subject_quiesce(agent, EntityId::new())?;
    let (task, event) = pending(&store, agent, None)?;
    let id = task.task_id;
    let implementation = task.implementation_ref.clone();
    let (entered, release) = pausing(&store, old.clone(), PausePoint::AfterAcquire)?;
    let committing = std::thread::spawn({ let store = store.clone(); move || store.admit_native_task(&task, &event) });
    entered.recv_timeout(Duration::from_secs(10))?;
    let (started, ready) = mpsc::sync_channel(1);
    let (changed, observed) = mpsc::sync_channel(1);
    let writer = std::thread::spawn({ let path = fixture.0.join("node"); move || -> Result<()> {
        started.send(())?;
        let mut node = Node::open(&path)?;
        node.campaign()?;
        changed.send(())?;
        Ok(())
    }});
    ready.recv_timeout(Duration::from_secs(5))?;
    assert!(matches!(observed.recv_timeout(Duration::from_millis(100)), Err(mpsc::RecvTimeoutError::Timeout)));
    release.send(())?;
    assert!(committing.join().map_err(|_| anyhow::anyhow!("Store writer panicked"))??.is_none());
    observed.recv_timeout(Duration::from_secs(10))?;
    writer.join().map_err(|_| anyhow::anyhow!("Node writer panicked"))??;
    assert!(store.get_task(id)?.is_some());

    // A real completed binding read holds this Store's connection mutex.
    // The Node has already lost its original primary fence, so cancellation
    // and refusal of a fresh stamp must not depend on releasing that mutex.
    assert!(!old.cancel.is_cancelled());
    let reservation = Node::open(&fixture.0.join("node"))?.reserve_authority()?;
    assert!(reservation.snapshot().fence.is_none());
    assert!(!is_availability(reservation.snapshot()));
    drop(reservation);
    std::thread::scope(|scope| -> Result<()> {
        let (held, observed_held) = mpsc::sync_channel(1);
        let (release_binding, proceed) = mpsc::sync_channel::<()>(1);
        let binding_store = store.as_ref();
        let holding = scope.spawn(move || {
            let mut proceed = Some(proceed);
            shenko_store::test_support::with_sqlite_statement_completion(binding_store, move |work| {
                if work.sql == "SELECT data FROM subject_authority_bindings WHERE agent_id=?1"
                    && let Some(proceed) = proceed.take()
                {
                    let _ = held.send(());
                    let _ = proceed.recv();
                }
            }, || binding_store.subject_authority_binding(agent)).0
        });
        let held_result = observed_held.recv_timeout(Duration::from_secs(5));
        let (finished, observed_finished) = mpsc::sync_channel(1);
        let authority = old.as_ref();
        let recovering = scope.spawn(move || {
            let result = authority.acquire(None).map(|guard| guard.stamp().is_none());
            let _ = finished.send(result);
        });
        let acquired = observed_finished.recv_timeout(Duration::from_secs(3));
        let cancelled_while_held = old.cancel.is_cancelled();
        // Release and join both owners before propagating any failed
        // observation. Scope unwinding also drops this sender before joining.
        drop(release_binding);
        let binding = holding.join();
        let recovered = recovering.join();
        held_result.context("real binding lookup did not hold the Store connection")?;
        assert!(binding.map_err(|_| anyhow::anyhow!("binding reader panicked"))??.is_some());
        recovered.map_err(|_| anyhow::anyhow!("authority acquisition panicked"))?;
        assert!(acquired.context("known Node loss waited for the Store connection")??,
            "known Node loss retained a fresh authority stamp");
        assert!(cancelled_while_held, "known Node loss did not cancel while Store was held");
        Ok(())
    })?;

    assert!(store.claim_native_task(id, implementation, false).is_err());
    assert!(old.recovery_required().is_some());
    old.request_shutdown();
    assert!(!old.shutdown_requested.load(Ordering::Acquire),
        "a later user stop cannot relabel an already-cancelled authority failure");
    assert!(!old.admission_cancelled().is_runtime_admission_closed_for(store.capabilities().incarnation));

    // A new incarnation binds a coherent head/step/selector epoch. The old
    // incarnation cannot take the writer back when the source is current again.
    let successor = fixture.open()?;
    let current = runtime(&fixture.0, &successor)?;
    let (head, step) = successor.load_subject(agent)?;
    assert!(head.controller_epoch.0 > bound.controller_epoch.0);
    assert_eq!(head.controller_epoch, step.controller_epoch);
    let carried = successor.subject_quiesce(pause.request_id)?.context("takeover lost requested pause")?;
    assert_eq!(carried.state, shenko_store::runtime_boundary::SubjectQuiesceState::Requested);
    assert_eq!(carried.epoch, head.controller_epoch);
    assert_eq!(carried.requested_at, pause.requested_at);
    assert!(carried.boundary_at.is_none());
    successor.resume_subject_quiesce(agent, pause.request_id)?;
    assert_eq!(successor.activation_selector(agent)?.context("selector missing")?.active_epoch, head.controller_epoch.0);
    assert!(store.activate_runtime_authority(&head).is_err());
    let (parent, event) = pending(&successor, agent, None)?;
    successor.admit_native_task(&parent, &event)?;
    let (child, event) = pending(&successor, agent, Some(parent.task_id))?;
    successor.admit_native_task(&child, &event)?;
    let child_id = child.task_id;
    let (chosen, release) = pausing(&successor, current.clone(), PausePoint::AfterOrder)?;
    let claiming = std::thread::spawn({ let store = successor.clone(); move ||
        store.claim_native_task(child.task_id, child.implementation_ref, false) });
    chosen.recv_timeout(Duration::from_secs(10))?;
    let cancelled = successor.request_native_cancellation(parent.task_id, EntityId::new(), EntityId::new(),
        "original owner stopped this task", AbortScope::Task)?;
    assert_eq!(cancelled.cancelled, vec![parent.task_id]);
    release.send(())?;
    assert!(claiming.join().map_err(|_| anyhow::anyhow!("child claimant panicked"))?.is_err());
    assert!(matches!(successor.get_task(child_id)?.context("child missing")?.state, TaskState::Pending { .. }));
    assert!(current.recovery_required().is_some());

    // Original E1 ingress has no new-control fence, even after both runtimes
    // lost authority. Reopen without an adapter still refuses new control.
    let terminal = SubjectRequestTerminal { outcome: serde_json::json!({"kind":"unknown","reason":"lost original response"}),
        result_ref: None, recorded_commit: original_request.created_commit };
    store.record_subject_request_terminal(original_request.request_id, &terminal)?;
    let reopened = fixture.open()?;
    assert!(reopened.start_subject_dispatcher().is_err());
    let retained = reopened.subject_request_attempt(original_request.request_id)?.context("original request missing")?;
    assert_eq!(retained.attempt_id, original_request.attempt_id);
    assert_eq!(retained.state, SubjectRequestState::Terminal);

    // A new actual runtime may close its own admission without claiming it
    // lost the Node authority. No new grant, task, head or original receipt
    // may be manufactured by that ordinary stop.
    let closing_store = fixture.open()?;
    let closing = runtime(&fixture.0, &closing_store)?;
    let before = serde_json::to_value(closing_store.load_subject(agent)?)?;
    let original = serde_json::to_value(closing_store.subject_request_attempt(original_request.request_id)?)?;
    let grants_before = crate::node_sync::open_node(&fixture.0, &closing_store)?.committed_admissions(0)?.len();
    let (unadmitted, event) = pending(&closing_store, agent, None)?;
    closing.request_shutdown();
    let refusal = closing_store.admit_native_task(&unadmitted, &event).err()
        .context("shutdown admitted a new task")?;
    assert!(refusal.downcast_ref::<ShenkoError>().is_some_and(|error|
        error.is_runtime_admission_closed_for(closing_store.capabilities().incarnation)));
    let refusal = closing.acquire(None).err().context("shutdown retained fresh admission")?;
    assert!(refusal.is_runtime_admission_closed_for(closing_store.capabilities().incarnation));
    assert!(closing_store.ledger.writer_is_open(), "ordinary admission closure is not storage damage");
    assert!(closing_store.get_task(unadmitted.task_id)?.is_none());
    assert_eq!(serde_json::to_value(closing_store.load_subject(agent)?)?, before);
    assert_eq!(serde_json::to_value(closing_store.subject_request_attempt(original_request.request_id)?)?, original);
    assert_eq!(crate::node_sync::open_node(&fixture.0, &closing_store)?.committed_admissions(0)?.len(), grants_before);
    assert!(closing.finish_result(Ok(())).is_ok());
    let storage = closing.finish_result(Err(ShenkoError::storage("retained shutdown storage failure").into()))
        .err().context("shutdown hid a storage failure")?;
    assert!(matches!(storage.downcast_ref::<ShenkoError>(), Some(ShenkoError::Storage(_))));

    // A real subsequent Node change still wins over the ordinary-stop flag.
    crate::node_sync::open_node(&fixture.0, &closing_store)?.campaign()?;
    let revoked = closing.acquire(None)?;
    assert!(revoked.stamp().is_none());
    drop(revoked);
    assert!(closing.recovery_required().is_some());
    assert!(!closing.admission_cancelled().is_runtime_admission_closed_for(closing_store.capabilities().incarnation));
    assert!(closing.finish_result(Ok(())).is_err());
    Ok(())
}

struct ExitAfterChosen { inner: Arc<RuntimeAuthority> }
impl CommitAuthorityProvider for ExitAfterChosen {
    fn source_id(&self) -> &str { self.inner.source_id() }
    fn prepare(&self, admission: &CommitAdmission) -> Result<Option<CommitAuthorityGrant>, ShenkoError> {
        let grant = self.inner.prepare(admission)?;
        if grant.is_some() { std::process::exit(71); }
        Ok(grant)
    }
    fn acquire(&self, grant: Option<&CommitAuthorityGrant>) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
        self.inner.acquire(grant)
    }
    fn acquire_installed(&self, grant: Option<&CommitAuthorityGrant>,
        permit: shenko_types::installation::InstallationPermit,
    ) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
        self.inner.acquire_installed(grant, permit)
    }
}

fn fixture_success(
    store: &Store,
    operation: &shenko_types::operation::OperationRecord,
    attempt: &shenko_types::operation::AttemptRecord,
) -> Result<shenko_types::operation::OperationRecord> {
    let raw = store.cas.seal_object(b"{\"done\":true}", "application/json", "test", "result", 1)?.object;
    store.record_external_evidence(operation.operation_id, attempt.attempt_id,
        shenko_types::evidence::EvidenceReceipt {
            record_schema_version: 1, receipt_id: EntityId::new(),
            operation_id: Some(operation.operation_id), attempt_id: Some(attempt.attempt_id),
            source_id: "boundary.fixture".into(), source_instance_id: attempt.node_id.to_string(),
            source_event_key: Some(format!("result/{}", attempt.attempt_id)), producer_epoch: Some(attempt.epoch.0),
            producer_schema_version: Some("1".into()), raw_ref: raw,
            decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
            decode_status: shenko_types::evidence::DecodeStatus::Decoded,
            observation_level: Some(shenko_types::evidence::ObservationLevel::PostconditionVerified),
            normalized_ref: None, observed_at: Some(chrono::Utc::now()),
            received_commit: operation.prepared_commit,
        }, Some(shenko_types::operation::OperationOutcome::Succeeded),
        shenko_types::operation::EffectStatus::Complete)
}

#[test]
fn chosen_interrupted_wait_releases_sealed_parent_after_crash() -> Result<()> {
    use shenko_types::{operation::OperationOutcome, task::TaskOutcome};
    const HELPER: &str = "SHENKO_INTERRUPT_WAIT_CRASH_HELPER";
    if let Some(path) = std::env::var_os(HELPER) {
        let path = PathBuf::from(path);
        let store = Arc::new(Store::open(path.join("shenko.db"), path.join("cas"))?);
        let authority = runtime(&path, &store)?;
        let [parent, child]: [EntityId; 2] = serde_json::from_slice(&std::fs::read(path.join("ids"))?)?;
        let dispatch = |id| -> Result<_> {
            let task = store.external_task(id)?;
            let claim = store.claim_native_task(id, task.implementation_ref.clone(), false)?.context("claim")?;
            let (op, attempt) = crate::recovery_integration_tests::arm_simulated_native_operation(
                &store, &claim, task.implementation_ref, "fixture.native")?;
            assert_eq!(store.commit_native_dispatch(&claim.invocation, op.operation_id, attempt.attempt_id)?,
                shenko_store::child::NativeDispatchTransition::Won);
            Ok((claim, op, attempt))
        };
        let (claim, op, attempt) = dispatch(parent)?;
        let (_, tool, _) = dispatch(child)?;
        let result = fixture_success(&store, &op, &attempt)?;
        assert!(store.complete_native_task(&claim, &result)?.is_none());
        std::fs::write(path.join("op"), tool.operation_id.to_string())?;
        store.attach_commit_authority(Arc::new(ExitAfterChosen { inner: authority }))?;
        store.interrupt_native_wait(&store.external_task(child)?, &store.external_operation(tool.operation_id)?, "deadline")?;
        anyhow::bail!("interruption was never chosen");
    }
    let (fixture, store, agent) = Fixture::seeded()?;
    let (parent, event) = pending(&store, agent, None)?;
    store.admit_native_task(&parent, &event)?;
    let (child, event) = pending(&store, agent, Some(parent.task_id))?;
    store.admit_native_task(&child, &event)?;
    let (parent, child) = (parent.task_id, child.task_id);
    std::fs::write(fixture.0.join("ids"), serde_json::to_vec(&[parent, child])?)?;
    drop(store);
    let status = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "runtime_authority::tests::chosen_interrupted_wait_releases_sealed_parent_after_crash", "--nocapture"])
        .env(HELPER, &fixture.0).status()?;
    assert_eq!(status.code(), Some(71));
    let store = fixture.open()?;
    let op = std::fs::read_to_string(fixture.0.join("op"))?.parse()?;
    let TaskState::Completing { outcome_ref } = store.external_task(parent)?.state else { anyhow::bail!("parent not sealed") };
    assert!(store.native_task_result(child)?.is_none());
    let local = store.external_operation_evidence(op)?.pop().context("local receipt")?;
    let attempt = store.external_operation_attempt(op)?;
    assert!(attempt.final_receipt_id.is_none());
    // 同一 attempt 的真实回执在 Node 已选定中断、Store 尚未物化时到达。
    fixture_success(&store, &store.external_operation(op)?, &attempt)?;
    let authority = runtime(&fixture.0, &store)?;
    assert!(store.pending_control_reconciliations(agent)?.is_empty());
    let interrupted = store.native_task_result(child)?.context("startup failed to replay interruption")?;
    assert_eq!(interrupted.outcome, TaskOutcome::Interrupted);
    assert_eq!(interrupted.receipt_id, local.receipt_id);
    let current = store.external_operation(op)?;
    let debts = store.native_evidence_seal_debts(op)?;
    assert!(debts.is_empty(), "{debts:?}");
    assert_eq!(current.outcome, Some(OperationOutcome::Succeeded));
    assert!(!current.outcome_conflict);
    assert_eq!(store.external_operation_evidence(op)?.len(), 2);
    assert_eq!(store.external_operation_attempts(op)?.len(), 1);
    let delivered = store.finish_native_completing(parent)?.context("sealed parent blocked")?;
    assert_eq!(delivered.evidence_ref, outcome_ref);
    assert!(!authority.recover_before_consumers()?);
    assert_eq!(store.finish_native_completing(parent)?.context("parent")?.receipt_id, delivered.receipt_id);
    let db = rusqlite::Connection::open(fixture.0.join("shenko.db"))?;
    assert_eq!(db.query_row("SELECT count(*) FROM task_results", [], |row| row.get::<_, i64>(0))?, 2);
    assert_eq!(db.query_row("SELECT count(*) FROM inbox_events WHERE kind='task_result'", [], |row| row.get::<_, i64>(0))?, 2);
    Ok(())
}

/// A process that stops between the choice of an action and its Store commit
/// goes on in the same history: the start finishes what was chosen, sends
/// nothing and leaves the task to be claimed again.
#[test]
fn chosen_action_is_finished_after_a_crash_without_a_branch() -> Result<()> {
    const HELPER: &str = "SHENKO_CHOSEN_ACTION_CRASH_HELPER";
    if let Some(path) = std::env::var_os(HELPER) {
        let path = PathBuf::from(path);
        let store = Arc::new(Store::open(path.join("shenko.db"), path.join("cas"))?);
        let runtime = runtime(&path, &store)?;
        let (action, agent, task): (String, EntityId, EntityId) = serde_json::from_slice(&std::fs::read(path.join("action"))?)?;
        let claim = || store.claim_native_task(task, store.get_task(task)?.context("crash task missing")?.implementation_ref, false);
        if action == "recover" { claim()?.context("claimed task")?; }
        store.attach_commit_authority(Arc::new(ExitAfterChosen { inner: runtime }))?;
        match action.as_str() {
            "arm" => { Fixture::arm(&store, agent, true)?; }
            "claim" => { claim()?; }
            _ => { store.recover_native_tasks()?; }
        }
        anyhow::bail!("fault injection never reached a durable chosen action");
    }
    for action in ["arm", "claim", "recover"] {
        let (fixture, store, agent) = Fixture::seeded()?;
        let (task, event) = pending(&store, agent, None)?;
        store.admit_native_task(&task, &event)?;
        std::fs::write(fixture.0.join("action"), serde_json::to_vec(&(action, agent, task.task_id))?)?;
        let (head, planned) = store.load_subject(agent)?;
        drop(store);
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "runtime_authority::tests::chosen_action_is_finished_after_a_crash_without_a_branch", "--nocapture"])
            .env(HELPER, &fixture.0).status()?;
        assert_eq!(status.code(), Some(71), "{action}");
        let store = fixture.open()?;
        assert!(store.subject_request_attempts_for_step(agent, planned.step_id)?.is_empty());
        // A write that fails stops this start and leaves the action to the next one.
        let disk = rusqlite::Connection::open(fixture.0.join("shenko.db"))?;
        disk.execute_batch("CREATE TRIGGER write_fails BEFORE INSERT ON control_materializations
            BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;")?;
        let failed = runtime(&fixture.0, &store).err().context("a failed write was swallowed")?;
        assert!(format!("{failed:#}").contains("fixture write failure"), "{action}: {failed:#}");
        assert_eq!(store.load_subject(agent)?.0.branch_id, head.branch_id, "{action}");
        assert!(store.pending_control_reconciliations(agent)?.is_empty(), "{action}");
        disk.execute_batch("DROP TRIGGER write_fails;")?;
        drop(store);
        let store = fixture.open()?;
        let authority = runtime(&fixture.0, &store)?;
        let (reopened, step) = store.load_subject(agent)?;
        assert_eq!((reopened.branch_id, step.step_id), (head.branch_id, planned.step_id), "{action}");
        assert!(store.pending_control_reconciliations(agent)?.is_empty(), "{action}");
        let attempts = store.subject_request_attempts_for_step(agent, step.step_id)?;
        assert_eq!(attempts.iter().map(|attempt| (Some(attempt.request_id), attempt.state)).collect::<Vec<_>>(),
            if action == "arm" { vec![(step.active_request_id, SubjectRequestState::Armed)] } else { Vec::new() });
        let current = store.get_task(task.task_id)?.context("task missing")?;
        assert_eq!(matches!(current.state, TaskState::Running { .. }), action == "claim", "{action}");
        assert_eq!(store.recover_native_tasks()?, usize::from(action == "claim"), "{action}");
        assert!(store.claim_native_task(task.task_id, current.implementation_ref, false)?.is_some(), "{action}");
        assert!(!authority.recover_before_consumers()?);
    }
    Ok(())
}

#[test]
fn chosen_unmaterialized_action_reopens_on_a_real_branch_with_original_unknown() -> Result<()> {
    const HELPER: &str = "SHENKO_AUTHORITY_CRASH_HELPER";
    if let Some(path) = std::env::var_os(HELPER) {
        let path = PathBuf::from(path);
        let store = Arc::new(Store::open(path.join("shenko.db"), path.join("cas"))?);
        let runtime = runtime(&path, &store)?;
        store.attach_commit_authority(Arc::new(ExitAfterChosen { inner: runtime }))?;
        let task_id: EntityId = std::fs::read_to_string(path.join("task-id"))?.parse()?;
        let task = store.get_task(task_id)?.context("crash task missing")?;
        store.park_native_task(task_id, task.record_revision, "handler_failed", "no recovery from its plan", true)?;
        anyhow::bail!("fault injection never reached a durable chosen action");
    }
    let (fixture, store, agent, original_request) = Fixture::dispatched(true)?;
    let (task, event) = pending(&store, agent, None)?;
    store.admit_native_task(&task, &event)?;
    std::fs::write(fixture.0.join("task-id"), task.task_id.to_string())?;
    let parent = store.load_subject(agent)?.0;
    drop(store);
    let status = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "runtime_authority::tests::chosen_unmaterialized_action_reopens_on_a_real_branch_with_original_unknown", "--nocapture"])
        .env(HELPER, &fixture.0).status()?;
    assert_eq!(status.code(), Some(71));
    let store = fixture.open()?;
    let cancel = CancellationToken::new();
    let mut waiting = crate::node_sync::open_node(&fixture.0, &store)?;
    waiting.campaign()?;
    let follower = RuntimeAuthority::attach(&fixture.0, &store, cancel.clone())?;
    follower.recover_before_following()?;
    follower.recover_before_following()?;
    assert!(store.control_recovery_progress()?.is_none());
    assert_eq!(store.pending_control_reconciliations(agent)?.len(), 1);
    assert!(follower.recovery_required().is_none() && !cancel.is_cancelled());
    observe_fixture_model(&fixture.0, &store)?;
    crate::node_sync::establish_primary(&fixture.0, &store, &cancel)?.context("selected primary")?;
    let runtime = RuntimeAuthority::attach(&fixture.0, &store, cancel)?;
    assert!(runtime.recover_before_consumers()?);
    runtime.activate()?;
    let (head, step) = store.load_subject(agent)?;
    assert_ne!(head.branch_id, parent.branch_id);
    assert_ne!(head.subject_root_task_id, parent.subject_root_task_id);
    assert!(head.branch_origin.is_some());
    assert_eq!(step.state, SubjectStepState::Planned);
    assert!(step.active_request_id.is_none() && step.active_attempt_id.is_none());
    let node = crate::node_sync::open_node(&fixture.0, &store)?;
    assert_eq!(node.local_identity()?.context("node identity missing")?.branch_id.0, head.branch_id.0);
    let debts = store.pending_control_reconciliations(agent)?;
    assert_eq!(debts.len(), 1);
    assert_eq!(debts[0].payload["reason"], "selected-plan recovery unavailable");
    assert_eq!(store.control_recovery_progress()?.context("fork progress")?.1, debts[0].payload["grant_id"]);
    assert_eq!(debts[0].payload["original_branch"], serde_json::to_value(&parent.branch_id)?);
    let grant: CommitAuthorityGrant = serde_json::from_value(debts[0].payload["grant"].clone())?;
    assert!(grant.replayed);
    assert!(!store.control_admission_applied_here(&grant.admission)?);
    let objects = node.admission_objects(&grant.admission.payload_ref)?;
    assert!(!objects.is_empty());
    // A retained debt of a branch this Store no longer runs is settled. Its
    // closure can span the whole subject state; later startups never read
    // it, so even a damaged Node copy cannot stop them.
    assert_eq!(store.settled_control_recovery(&grant)?,
        Some(shenko_store::ControlRecoveryOutcome::ReconciliationRequired));
    let raw = rusqlite::Connection::open(fixture.0.join("node").join("node.sqlite3"))?;
    let digest = &grant.admission.payload_ref.digest.0;
    let original: Vec<u8> = raw.query_row("SELECT bytes FROM objects WHERE digest=?1", [digest], |row| row.get(0))?;
    raw.execute("UPDATE objects SET bytes=x'00' WHERE digest=?1", [digest])?;
    assert!(!runtime.recover_before_consumers()?);
    raw.execute("UPDATE objects SET bytes=?1 WHERE digest=?2", rusqlite::params![original, digest])?;
    assert!(store.pending_inbox_events(agent, 100)?.iter().any(|(id, _)| *id == debts[0].event_id));
    // Its outcome is final, so the next start continues after it.
    let (through, last) = store.control_recovery_progress()?.context("recovery progress")?;
    assert_eq!(node.committed_grant_id(through)?, Some(last));
    // Without that debt the historical action still has only one outcome.
    // Evidence that no longer verifies is retained with its actual error
    // instead of stopping this and every later start.
    rusqlite::Connection::open(fixture.0.join("shenko.db"))?
        .execute("DELETE FROM inbox_events WHERE event_id=?1", [debts[0].event_id.to_string()])?;
    assert_eq!(store.settled_control_recovery(&grant)?, None);
    assert!(!runtime.recover_before_consumers()?);
    assert!(store.pending_control_reconciliations(agent)?.is_empty(), "a recorded outcome was examined again");
    store.record_control_recovery_progress(through, "control:of another log")?;
    raw.execute("UPDATE objects SET bytes=x'00' WHERE digest=?1", [digest])?;
    assert!(!runtime.recover_before_consumers()?);
    raw.execute("UPDATE objects SET bytes=?1 WHERE digest=?2", rusqlite::params![original, digest])?;
    let retained = store.pending_control_reconciliations(agent)?;
    assert_eq!(retained.len(), 1);
    assert_eq!(retained[0].event_id, debts[0].event_id);
    assert_eq!(retained[0].payload["reason"], "historical admission evidence unverifiable");
    assert!(retained[0].payload["evidence_error"].as_str()
        .is_some_and(|error| error.contains("invalid control admission object")));
    assert!(retained[0].payload["predecessor_fingerprint"].is_null());
    assert_eq!(store.settled_control_recovery(&grant)?,
        Some(shenko_store::ControlRecoveryOutcome::ReconciliationRequired));
    // The same holds when the closure arrives but fails the Store's checks.
    rusqlite::Connection::open(fixture.0.join("shenko.db"))?
        .execute("DELETE FROM inbox_events WHERE event_id=?1", [debts[0].event_id.to_string()])?;
    let mut tampered = objects.clone();
    tampered[0].bytes.push(0);
    assert_eq!(store.recover_control_admission(&grant, &tampered, false)?,
        shenko_store::ControlRecoveryOutcome::ReconciliationRequired);
    let retained = store.pending_control_reconciliations(agent)?;
    assert_eq!(retained.len(), 1);
    assert!(retained[0].payload["evidence_error"].as_str()
        .is_some_and(|error| error.contains("does not match its declared identity")));
    assert!(matches!(store.get_task(task.task_id)?.context("parent task missing")?.state, TaskState::Pending { .. }));
    assert!(!store.native_task_candidates_after(None, 100)?.iter().any(|(_, candidate)| candidate.task_id == task.task_id));
    let original = store.subject_request_attempt(original_request.request_id)?.context("parent request missing")?;
    assert_eq!(original.attempt_id, original_request.attempt_id);
    assert_eq!(original.state, SubjectRequestState::Dispatched);

    // Reconstruct the same production SubjectLoopState and a new actual
    // branch-scoped context registry. No model call is fabricated here.
    let context = cordis_core::Context::new();
    let _identity = context.provide(Arc::new(shenko_identity::IdentityService::new(
        Arc::new(shenko_identity::DefaultIdentityPolicy))))?;
    let _registry = context.provide(Arc::new(shenko_context_policy::PolicyRegistry::with_ledger(
        shenko_context_policy::WindowLedger::new(Arc::new(shenko_context_policy::StoreWindowLog::new(
            store.clone(), EntityId(head.branch_id.0)))))))?;
    let rebuilt = shenko_subject::loop_runner::SubjectLoopState::new(agent,
        Arc::new(shenko_subject::inbox::Inbox::new(8)), store.clone(), context,
        shenko_types::channel::ChannelRegistry::new())?;
    assert_eq!(rebuilt.head.branch_id, head.branch_id);
    assert_eq!(rebuilt.step.step_id, step.step_id);
    store.record_subject_request_terminal(original_request.request_id, &SubjectRequestTerminal {
        outcome: serde_json::json!({"kind":"unknown","reason":"retained source transport"}), result_ref: None,
        recorded_commit: original.created_commit,
    })?;
    assert_eq!(store.load_subject(agent)?.1.active_attempt_id, None);
    assert_eq!(store.pending_control_reconciliations(agent)?.len(), 1);
    let (new_task, event) = pending(&store, agent, None)?;
    store.admit_native_task(&new_task, &event)?;
    assert!(store.claim_native_task(new_task.task_id, new_task.implementation_ref, false)?.is_some());
    assert!(!runtime.recover_before_consumers()?);
    assert_eq!(store.load_subject(agent)?.0.branch_id, head.branch_id);

    // Learning another term ends this branch's opening authority. A new
    // singleton election can select the same actual branch, but fresh work
    // must then enter the quorum log instead of reusing its historical mode.
    let mut node = crate::node_sync::open_node(&fixture.0, &store)?;
    let admissions_before = node.committed_admissions(0)?.len();
    node.campaign()?;
    let revoked = runtime.acquire(None)?;
    assert!(revoked.stamp().is_none());
    drop(revoked);
    assert!(runtime.recovery_required().is_some());
    assert!(requires_reconstruction(&runtime.finish_result(Ok(())).unwrap_err()));
    assert!(!requires_reconstruction(&runtime.finish_result(Err(consumer_failure(
        anyhow::anyhow!("dispatcher panicked")))).unwrap_err()));
    assert!(!requires_reconstruction(&runtime.finish_result(Err(observation_failure(
        anyhow::anyhow!("heartbeat failed")))).unwrap_err()));
    let successor = fixture.open()?;
    let global = self::runtime(&fixture.0, &successor)?;
    let selected = crate::node_sync::open_node(&fixture.0, &successor)?.reserve_authority()?;
    assert!(!selected.snapshot().is_current_availability());
    assert_eq!(selected.snapshot().identity.branch_id.0, head.branch_id.0);
    drop(selected);
    assert_eq!(successor.load_subject(agent)?.0.branch_id, head.branch_id);
    let (connected_task, event) = pending(&successor, agent, None)?;
    successor.admit_native_task(&connected_task, &event)?;
    let admissions = crate::node_sync::open_node(&fixture.0, &successor)?.committed_admissions(0)?;
    assert_eq!(admissions.len(), admissions_before + 1);
    let connected_grant = admissions.iter().find(|grant|
        grant.admission.conflict_key == format!("task/{}/create", connected_task.task_id))
        .context("connected admission missing from its actual quorum log")?;
    assert_eq!(connected_grant.admission.branch_id, head.branch_id);
    assert!(successor.control_admission_applied_here(&connected_grant.admission)?);

    // Lose model eligibility after a real quorum chose S1 but before its
    // Store materialization. Recovery consumes only those original bytes;
    // missing model configuration cannot convert a learned result into debt.
    let (expected, committed, next) = prepared_fixture_step(&successor, agent)?;
    let chosen_step = committed.step_id;
    let (chosen, release) = pausing(&successor, global.clone(), PausePoint::AfterOrder)?;
    let committing = std::thread::spawn({
        let store = successor.clone();
        let expected = expected.clone();
        move || store.commit_step_and_advance_head(&committed, &expected, next)
    });
    chosen.recv_timeout(Duration::from_secs(10))?;
    let node = crate::node_sync::open_node(&fixture.0, &successor)?;
    let grants = node.committed_admissions(0)?;
    let grant = grants.last().context("chosen canonical S1 missing")?.clone();
    let objects = node.admission_objects(&grant.admission.payload_ref)?;
    let envelope: serde_json::Value = serde_json::from_slice(
        &successor.cas.read_object(&grant.admission.payload_ref.digest)?)?;
    assert_eq!(envelope["action"]["kind"], "subject.step_commit");
    assert_eq!(envelope["action"]["step"]["step_id"], serde_json::to_value(chosen_step)?);
    assert!(envelope["action"].get("transition_ref").is_some());
    assert!(!successor.control_admission_applied_here(&grant.admission)?);
    let health = tokio::runtime::Builder::new_current_thread().build()?.block_on(
        crate::runtime_model_health::initial_probe(&shenko_seed::ModelProfile {
            provider: None, model: None, configured: false, capacity: shenko_seed::ModelCapacity::Blocked,
        }, successor.clone(), &CancellationToken::new(), None))?;
    let runtime_id = EntityId::new();
    assert!(!health.is_eligible(runtime_id));
    global.bind_model_health(health.clone(), runtime_id);
    release.send(())?;
    let error = committing.join().map_err(|_| anyhow::anyhow!("canonical writer panicked"))?
        .err().context("fresh S1 unexpectedly applied without model eligibility")?;
    assert!(shenko_types::authority::is_authority_fenced(&error));
    use shenko_types::error::{ErrorScope, RetryStrategy};
    let ShenkoError::Protocol(protocol) = &error else { panic!("expected fenced protocol error") };
    assert_eq!(protocol.code, "runtime_authority_fenced");
    assert_eq!(protocol.retry, RetryStrategy::AfterReconcile);
    assert!(!matches!(protocol.scope, ErrorScope::Writer | ErrorScope::Request));
    assert_eq!(protocol.details["gate"], "model_eligibility");
    assert_eq!(successor.load_subject(agent)?.0.next_step_id, expected.next_step_id);
    assert!(!successor.control_admission_applied_here(&grant.admission)?);
    assert!(global.prepare(&grant.admission).is_err());
    assert!(global.acquire(None).is_err());
    assert!(global.recovery_required().is_none() && !global.cancel.is_cancelled());
    assert!(successor.ledger.writer_is_open());

    // A replay request still reserves the real Node and verifies the exact
    // stored descriptor. Neither a forged certificate identity nor another
    // branch gains a materialization guard merely by setting replayed=true.
    let mut replay = grant.clone();
    replay.replayed = true;
    let mut forged = replay.clone();
    forged.grant_id.push_str("-forged");
    let error = global.acquire(Some(&forged)).err().context("forged grant accepted")?;
    assert!(!shenko_types::authority::is_authority_fenced(&error));
    // A forged grant is a real acquisition failure. Exercise recovery on
    // its own pre-activation Store, as at startup. Sending it through the
    // live writer would correctly ask that writer to reconstruct.
    {
        let verifying = fixture.open()?;
        let verifier = RuntimeAuthority::attach(&fixture.0, &verifying, CancellationToken::new())?;
        verifier.bind_model_health(health.clone(), runtime_id);
        assert!(verifying.recover_control_admission(&forged, &objects, false).is_err());
        assert!(verifier.recovery_required().is_none() && !verifier.cancel.is_cancelled());
    }
    assert!(!successor.control_admission_applied_here(&grant.admission)?);
    let mut foreign = replay.clone();
    foreign.admission.branch_id = BranchId(EntityId::new().0);
    let error = global.acquire(Some(&foreign)).err().context("foreign branch accepted")?;
    assert!(!shenko_types::authority::is_authority_fenced(&error));
    let reservation = global.acquire(Some(&replay))?;
    assert!(reservation.stamp().is_none());
    assert!(reservation.installation_permit().is_some());
    drop(reservation);
    assert_eq!(successor.recover_control_admission(&replay, &objects, false)?,
        shenko_store::ControlRecoveryOutcome::RecoveredCanonical);
    assert_eq!(successor.load_subject(agent)?.0.next_step_id, next);
    assert!(successor.control_admission_applied_here(&replay.admission)?);
    assert_eq!(successor.recover_control_admission(&replay, &objects, false)?,
        shenko_store::ControlRecoveryOutcome::Applied);
    assert!(global.recovery_required().is_none() && !global.cancel.is_cancelled());
    // Startup waits with UI running, then registers this incarnation before settlement.
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        let plugins = shenko_kernel::Supervisor::new(shenko_types::ids::RuntimeGeneration::default());
        plugins.spawn(shenko_subject::NativeChildPlugin, (successor.clone(), Default::default())).await?;
        let native = plugins.context().try_service::<shenko_subject::NativeChildService>()?;
        let live = Arc::new(shenko_ui::ws::LiveStatus::new());
        let mut gate = crate::runtime_subject::ModelGate::new(health.clone(), runtime_id);
        let mut state = crate::runtime_lifecycle::RuntimeState::default();
        let replica_stop = CancellationToken::new();
        let mut observer = crate::node_sync::open_node(&fixture.0, &successor)?;
        // The loop observes the Store for a peer. This one never answers, which
        // is irrelevant here: the report is published before the exchange.
        observer.register_sync_peer(&shenko_node::SyncPeer {
            node_id: EntityId::new(), ssh_target: "127.0.0.1".into(), remote_binary: "/nonexistent/shenko".into(),
            remote_data_dir: fixture.0.join("peer"), workspaces: Vec::new(), remote_workspace_root: None,
        })?;
        let generation = observer.cognition_report()?.map_or(0, |report| report.generation);
        crate::runtime_consumers::RuntimeConsumers::start_replication(&mut state,
            &successor, &fixture.0, &global.cancel,
            crate::runtime_consumers::ReplicationMode::Selected { consumer_cancel: &replica_stop },
            runtime_id, agent)?.context("replica not admitted")?;
        let prepare = crate::runtime_consumers::RuntimeConsumers::prepare(
            &successor, &native, agent, &live, &mut gate, &global.cancel);
        tokio::pin!(prepare);
        assert!(tokio::time::timeout(Duration::from_millis(50), &mut prepare).await.is_err());
        assert!(live.subject_blocked().is_some());
        tokio::time::timeout(Duration::from_secs(15), async {
            while observer.cognition_report()?.is_none_or(|report| report.generation <= generation) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            anyhow::Ok(())
        }).await.context("replication did not publish while model evidence was absent")??;
        assert_eq!(observer.role_status()?["last_runtime_observation"]["roles"],
            serde_json::json!([shenko_node::NodeRole::Replica]));
        assert!(!health.is_eligible(runtime_id));
        state.consumers.take().unwrap().stop(Ok(())).await?;
        assert!(replica_stop.is_cancelled());
        assert_eq!(crate::node_sync::open_node(&fixture.0, &successor)?.committed_admissions(0)?.len(), grants.len());
        health.retain(shenko_broker::BindingUsability::Available, shenko_node::ModelUsabilitySource::CapabilityProbe,
            chrono::Utc::now(), &"local recovery fixture")?;
        // This includes a full native recovery quorum, not just the wakeup.
        tokio::time::timeout(Duration::from_secs(30), prepare).await
            .context("dispatcher ownership and native recovery did not finish")??;
        successor.settle_subject_memory()?;
        assert!(live.subject_blocked().is_none() && !global.cancel.is_cancelled());
        plugins.stop().await?;
        anyhow::Ok(())
    })?;
    // After reopening, the earlier native claim does require startup recovery.
    let resumed = crate::node_sync::open_node(&fixture.0, &successor)?.committed_admissions(0)?;
    assert_eq!(resumed.len(), grants.len() + 1);
    assert!(resumed[grants.len()].admission.conflict_key.starts_with("native-recovery/"));
    Ok(())
}

#[test]
fn model_gate_only_current_writer_can_reconcile_unknown() -> Result<()> {
    use shenko_types::subject::{InferenceRetryFact, SubjectRetryEvidence};
    let (fixture, store, agent, request) = Fixture::dispatched(false)?;
    let old = runtime(&fixture.0, &store)?;
    store.record_subject_request_terminal(request.request_id, &SubjectRequestTerminal {
        outcome: serde_json::json!({"status":"failed","termination":{"kind":"unknown"}}),
        result_ref: None, recorded_commit: request.created_commit,
    })?;
    let before = serde_json::to_value(store.subject_request_attempt(request.request_id)?)?;
    let (head, mut step) = store.load_subject(agent)?;
    let revision = step.record_revision;
    step.state = SubjectStepState::RetryPending;
    step.record_revision = revision.next();
    step.retry_reason_ref = Some(store.cas.seal_object(&serde_json::to_vec(&SubjectRetryEvidence {
        request_id: request.request_id, fact: InferenceRetryFact::DispatchLost { reason: "lost transport".into() },
    })?, "application/json", "retry_evidence", "subject_retry_evidence", 1)?.object);
    store.upsert_step(&step, &head, revision)?;
    let successor = fixture.open()?;
    let current = RuntimeAuthority::attach(&fixture.0, &successor, CancellationToken::new())?;
    current.activate()?;
    let runtime_id = EntityId::new();
    let health = tokio::runtime::Builder::new_current_thread().build()?.block_on(
        crate::runtime_model_health::initial_probe(&shenko_seed::ModelProfile {
            provider: None, model: None, configured: false, capacity: shenko_seed::ModelCapacity::Blocked,
        }, successor.clone(), &current.cancel, None))?;
    current.bind_model_health(health.clone(), runtime_id);
    assert!(!health.is_eligible(runtime_id));
    let latest = successor.load_subject(agent)?.1;
    assert!(shenko_types::authority::is_authority_fenced(&store.reconcile_subject_dispatch_debt(agent, "stale").unwrap_err()));
    assert!(old.recovery_required().is_some());
    assert_eq!(successor.load_subject(agent)?.1.record_revision, latest.record_revision);
    let updated = successor.reconcile_subject_dispatch_debt(agent, "current operator")?;
    assert_eq!(updated.record_revision, latest.record_revision.next());
    assert!(current.recovery_required().is_none());
    assert_eq!(serde_json::to_value(successor.subject_request_attempt(request.request_id)?)?, before);
    Ok(())
}

#[test]
fn model_gate_recovers_chosen_subject_arm_without_an_inbox_wake() -> Result<()> {
    recover_ordered_request(PausePoint::AfterSubjectArmOrder)
}

#[test]
fn model_gate_reconciles_chosen_dispatch_without_resending() -> Result<()> {
    recover_ordered_request(PausePoint::AfterDispatchOrder)
}

fn recover_ordered_request(point: PausePoint) -> Result<()> {
    let (fixture, store, agent) = Fixture::seeded()?;
    let authority = runtime(&fixture.0, &store)?;
    let (entered, release) = pausing(&store, authority.clone(), point)?;
    let (head, original) = store.load_subject(agent)?;
    tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?.block_on(async {
        let stub = crate::notice_ingress_tests::StubModel::start(Default::default()).await?;
        let (broker, handle) = shenko_broker::broker::Broker::with_local_provider(
            shenko_broker::local_provider::LocalModelProvider::new(stub.url(), "notice-ingress-stub".into()), 1)?;
        let worker = tokio::spawn(broker.run());
        let health = crate::runtime_model_health::initial_probe(&shenko_seed::ModelProfile {
            provider: None, model: None, configured: false, capacity: shenko_seed::ModelCapacity::Blocked,
        }, store.clone(), &authority.cancel, None).await?;
        let admit = || health.retain(shenko_broker::BindingUsability::Available,
            shenko_node::ModelUsabilitySource::CapabilityProbe, chrono::Utc::now(), &"fixture metadata");
        admit()?;
        let runtime_id = EntityId::new();
        authority.bind_model_health(health.clone(), runtime_id);
        let policies = Arc::new(shenko_context_policy::PolicyRegistry::with_ledger(
            shenko_context_policy::WindowLedger::new(Arc::new(shenko_context_policy::StoreWindowLog::new(
                store.clone(), EntityId(head.branch_id.0))))));
        let ctx = cordis_core::Context::new();
        let _identity = ctx.provide(Arc::new(shenko_identity::IdentityService::new(
            Arc::new(shenko_identity::DefaultIdentityPolicy)))).unwrap();
        let _policies = ctx.provide(policies.clone()).unwrap();
        let inbox = Arc::new(shenko_subject::inbox::Inbox::new(8));
        let hooks = Arc::new(shenko_kernel::hooks::HookRegistry::new());
        let live = Arc::new(shenko_ui::ws::LiveStatus::new());
        let stop = authority.cancel.child_token();
        let subject_store = store.clone();
        let binding = handle.clone();
        let subject = tokio::spawn(crate::runtime_subject::supervise(move || {
            Ok(shenko_subject::loop_runner::SubjectLoopState::new(agent, inbox.clone(), subject_store.clone(),
                ctx.clone(), shenko_channel_napcat::qq_test_registry())?
                .with_broker(binding.clone()).with_hooks(hooks.clone()))
        }, store.clone(), agent, policies, live.clone(), stop.clone(),
            crate::runtime_subject::ModelGate::new(health.clone(), runtime_id)));
        entered.recv_timeout(Duration::from_secs(30)).with_context(||
            format!("did not reach request boundary: {:?}", live.subject_blocked()))?;
        let node = crate::node_sync::open_node(&fixture.0, &store)?;
        let arm_key = format!("step/{}/request-after/{}", original.step_id, EntityId::nil());
        let chosen = node.committed_admissions(0)?.into_iter().find(|g| g.admission.conflict_key == arm_key);
        if matches!(point, PausePoint::AfterDispatchOrder) {
            let armed = store.subject_request_attempts_for_step(agent, original.step_id)?.pop().context("missing arm")?;
            assert_eq!(armed.state, SubjectRequestState::Armed);
            let key = format!("attempt/{}/dispatch", armed.attempt_id);
            let dispatch = node.committed_admissions(0)?.into_iter().find(|g| g.admission.conflict_key == key)
                .context("missing dispatch admission")?;
            assert!(!store.control_admission_applied_here(&dispatch.admission)?);
            *health.eligibility().write() = Default::default();
            release.send(())?;
            tokio::time::timeout(Duration::from_secs(5), async {
                while live.subject_blocked().is_none() || handle.active_count() != 0 { tokio::task::yield_now().await; }
            }).await?;
            let unsent = store.subject_request_attempt(armed.request_id)?.unwrap();
            let receipt = unsent.latest_terminal().context("missing unsent receipt")?;
            assert_eq!(unsent.attempt_id, armed.attempt_id);
            assert_eq!(unsent.state, SubjectRequestState::Terminal);
            assert_eq!(dispatch.admission.attempt_id, Some(armed.attempt_id));
            assert!(store.control_admission_applied_here(&chosen.context("missing chosen arm")?.admission)?);
            assert!(!store.control_admission_applied_here(&dispatch.admission)?);
            assert_eq!(receipt.outcome["status"], "cancelled");
            assert_eq!(receipt.outcome["termination"]["kind"], "never_dispatched");
            assert!(stub.bodies().is_empty());
            admit()?;
            tokio::time::timeout(Duration::from_secs(30), async {
                while store.load_subject(agent)?.0.next_step_id == original.step_id {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
                anyhow::Ok(())
            }).await.with_context(|| format!("dispatch retry did not advance: {:?}, posts={}, recovery={:?}",
                live.subject_blocked(), stub.bodies().len(), authority.recovery_required()))??;
            stop.cancel();
            subject.await??;
            handle.request_stop();
            worker.await?;
            let attempts = store.subject_request_attempts_for_step(agent, original.step_id)?;
            assert_eq!(store.settled_control_recovery(&dispatch)?, None);
            assert!(authority.recovery_required().is_none() && !authority.cancel.is_cancelled());
            assert_eq!(stub.bodies().len(), 1);
            stub.finish().await;
            assert_eq!(attempts.len(), 2);
            let retry = attempts.iter().find(|a| a.request_id != armed.request_id).context("missing new request")?;
            assert_ne!(retry.attempt_id, armed.attempt_id);
            assert_eq!(retry.latest_terminal().unwrap().outcome["status"], "success");
            let (advanced, next) = store.load_subject(agent)?;
            assert_eq!(advanced.branch_id, head.branch_id);
            assert_eq!(advanced.committed_step_id, Some(original.step_id));
            assert_eq!(next.created_by_step_id, Some(original.step_id));
            // A never-sent receipt releases broker capacity. It cannot stand in
            // for application of the Node's chosen dispatch on a later startup.
            let reopened = fixture.open()?;
            let recovery = RuntimeAuthority::attach(&fixture.0, &reopened, CancellationToken::new())?;
            assert!(recovery.recover_before_consumers()?);
            let (child, planned) = reopened.load_subject(agent)?;
            let fork = reopened.subject_branch_fork(child.branch_id.clone())?.context("missing recovery fork")?;
            assert_eq!(fork.parent_head.branch_id, advanced.branch_id);
            assert_eq!(fork.parent_head.committed_step_id, Some(original.step_id));
            assert_eq!(fork.parent_head.next_step_id, next.step_id);
            assert_eq!(planned.state, SubjectStepState::Planned);
            assert_eq!(reopened.settled_control_recovery(&dispatch)?,
                Some(shenko_store::ControlRecoveryOutcome::ReconciliationRequired));
            assert!(!recovery.recover_before_consumers()?);
            let debts = reopened.pending_control_reconciliations(agent)?;
            assert_eq!(debts.len(), 1);
            let debt = &debts[0].payload;
            assert_eq!(debt["grant_id"], dispatch.grant_id);
            assert_eq!(debt["action_kind"], "subject.request_dispatch");
            assert_eq!(debt["attempt_id"], serde_json::json!(armed.attempt_id));
            let observation = &debt["original_effect_observation"];
            assert_eq!(observation["request_id"], serde_json::json!(armed.request_id));
            assert_eq!(observation["terminal"], serde_json::to_value(receipt)?);
            assert_eq!(serde_json::to_value(reopened.subject_request_attempts_for_step(agent, original.step_id)?)?,
                serde_json::to_value(attempts)?);
            return Ok(());
        }
        assert_eq!(chosen.is_some(), matches!(point, PausePoint::AfterSubjectArmOrder));
        *health.eligibility().write() = Default::default();
        release.send(())?;
        tokio::time::timeout(Duration::from_secs(5), async {
            while live.subject_blocked().is_none() { tokio::task::yield_now().await; }
        }).await?;
        let (blocked_head, frozen) = store.load_subject(agent)?;
        assert_eq!(blocked_head.next_step_id, original.step_id);
        assert_eq!(frozen.state, SubjectStepState::Preparing);
        assert!(frozen.active_request_id.is_none() && frozen.active_attempt_id.is_none());
        assert!(frozen.model_result_ref.is_none() && frozen.model_outcome_ref.is_none() && frozen.decision_ref.is_none());
        let plan = frozen.input_plan_ref.context("missing S0")?;
        assert_eq!(plan.codec.major, 19);
        let input: serde_json::Value = serde_json::from_slice(&store.cas.read_object(&plan.digest)?)?;
        assert!(store.subject_request_attempts_for_step(agent, original.step_id)?.is_empty());
        assert!(stub.bodies().is_empty());
        if let Some(grant) = &chosen {
            assert!(!store.control_admission_applied_here(&grant.admission)?);
            let envelope: serde_json::Value = serde_json::from_slice(&store.cas.read_object(&grant.admission.payload_ref.digest)?)?;
            assert_eq!(envelope["action"]["kind"], "subject.request_arm");
            assert_eq!(envelope["action"]["attempt"]["request_id"], input["request_id"]);
            assert_eq!(envelope["action"]["attempt"]["attempt_id"], serde_json::json!(grant.admission.attempt_id));
            assert_eq!(envelope["action"]["attempt"]["input_plan_ref"], serde_json::json!(plan));
            assert!(authority.recovery_required().is_none() && !authority.cancel.is_cancelled());
        }
        // No message, controller restart, or operator reconciliation.
        admit()?;
        tokio::time::timeout(Duration::from_secs(30), async {
            while store.load_subject(agent)?.0.next_step_id == original.step_id {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            anyhow::Ok(())
        }).await.with_context(|| format!("sealed step did not commit: {:?}, chosen={:?}, recovery={:?}, posts={}, attempts={}, errors={:?}",
            live.subject_blocked(), chosen.as_ref().map(|g| (&g.grant_id, &g.proof["term"])), authority.recovery_required(),
            stub.bodies().len(), store.subject_request_attempts_for_step(agent, original.step_id).unwrap().len(),
            store.recent_runtime_errors(agent, 8).unwrap().iter().map(|e| &e.message).collect::<Vec<_>>()))??;
        stop.cancel();
        subject.await??;
        handle.request_stop();
        worker.await?;
        assert_eq!(stub.bodies().len(), 1, "one physical generation before the successor");
        stub.finish().await;
        let attempts = store.subject_request_attempts_for_step(agent, original.step_id)?;
        assert_eq!(attempts.len(), 1);
        assert_eq!(attempts[0].input_plan_ref, plan);
        assert_eq!(serde_json::json!(attempts[0].request_id), input["request_id"]);
        assert_eq!(attempts[0].state, SubjectRequestState::Terminal);
        if let Some(grant) = chosen {
            assert_eq!(Some(attempts[0].attempt_id), grant.admission.attempt_id);
            assert!(store.control_admission_applied_here(&grant.admission)?);
            let retained = node.committed_admission(&grant.admission)?.unwrap();
            assert_eq!(retained.grant_id, grant.grant_id);
            assert_eq!(retained.proof, grant.proof);
            let mut conflict = grant.admission.clone();
            conflict.attempt_id = Some(EntityId::new());
            assert!(matches!(authority.prepare(&conflict), Err(ShenkoError::Other(_))));
            // A plan that read an already consumed record lost a race. It is
            // final for the plan and must not ask for a runtime rebuild.
            let mut late = conflict.clone();
            late.action_id = EntityId::new();
            late.conflict_key = format!("late/{}", late.action_id);
            late.conflict_aliases = Vec::new();
            late.required_unconsumed = vec![grant.admission.conflict_key.clone()];
            assert!(authority.prepare(&late).err().is_some_and(|error| shenko_types::authority::is_admission_superseded(&error)));
            let envelope: serde_json::Value = serde_json::from_slice(&store.cas.read_object(&grant.admission.payload_ref.digest)?)?;
            let action = &envelope["action"]["attempt"];
            assert_eq!(action["payload_digest"], serde_json::to_value(&attempts[0].payload_digest)?);
            assert_eq!(action["provider_binding_digest"], serde_json::to_value(&attempts[0].provider_binding_digest)?);
            let receipt = attempts[0].latest_terminal().context("missing original terminal")?;
            assert_eq!(receipt.outcome["status"], "success");
            assert_eq!(receipt.outcome["termination"]["kind"], "provider_terminal");
            let result: serde_json::Value = serde_json::from_slice(&store.cas.read_object(
                &receipt.result_ref.as_ref().context("missing result")?.digest)?)?;
            assert_eq!(result["request_id"], input["request_id"]);
            let (advanced, next) = store.load_subject(agent)?;
            assert_eq!(advanced.committed_step_id, Some(original.step_id));
            assert_eq!(next.created_by_step_id, Some(original.step_id));
            assert_eq!(advanced.branch_id, head.branch_id);
            assert!(store.deferred_subject_arm(&original).is_none());
        }
        assert!(authority.recovery_required().is_none() && !authority.cancel.is_cancelled());
        Ok(())
    })
}

/// A self-owning subject root is the owner-chain boundary: its admission
/// position retains the root record exactly once. Pushing the root a second
/// time would freeze duplicate task identities in the admission's read
/// scope, so cancelling the root itself must commit cleanly.
#[test]
fn self_owned_subject_root_admission_commits_without_duplicate_identity() -> Result<()> {
    let (fixture, store, agent) = Fixture::seeded()?;
    let authority = runtime(&fixture.0, &store)?;
    let (head, _) = store.load_subject(agent)?;
    let root = head.subject_root_task_id;
    store.request_native_cancellation(root, EntityId::new(),
        EntityId::new(), "fixture self-owned root admission", AbortScope::Task)?;
    assert!(store.get_task(root)?.context("fixture root missing")?
        .record_revision > RecordRevision(0));
    assert!(authority.recovery_required().is_none());
    Ok(())
}

#[test]
fn heartbeat_renews_while_dispatcher_validation_reads_cold_cas() -> Result<()> {
    use shenko_node::{ModelEligibility, ModelUsabilityEvidence, ModelUsabilityOutcome, ModelUsabilitySource};
    use std::time::Instant;
    let (fixture, store, agent) = Fixture::seeded()?;
    let (head, step, next) = prepared_fixture_step(&store, agent)?;
    let decision_ref = step.decision_ref.clone().context("decision ref")?;
    store.commit_step_and_advance_head(&step, &head, next)?;

    // Block the real CAS decision read used by dispatcher obligation
    // validation until this test releases it.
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

    let profile = shenko_seed::ModelProfile {
        provider: Some("fixture".into()), model: Some("fixture-model".into()),
        configured: true, capacity: shenko_seed::ModelCapacity::Unprobed,
    };
    let profile_digest = Digest::blake3(&serde_json::to_vec(&profile)?);
    let mut eligibility = ModelEligibility::default();
    let now = chrono::Utc::now();
    eligibility.observe(profile_digest, ModelUsabilityOutcome::Available, ModelUsabilityEvidence {
        evidence_digest: Digest::blake3(b"fixture-evidence"),
        source: ModelUsabilitySource::CapabilityProbe,
        observed_at: now - chrono::Duration::seconds(1),
        valid_until: now + chrono::Duration::minutes(15),
    })?;
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let cancel = CancellationToken::new();
    let selection = runtime.block_on(crate::node_sync::establish_runtime(
        &fixture.0, &store, &cancel, EntityId::new(), &profile,
        Arc::new(parking_lot::RwLock::new(eligibility)), std::future::pending(),
    ))?;
    let (authority, heartbeat) = match selection {
        crate::node_sync::RuntimeSelection::Selected { authority, heartbeat, .. } => (authority, heartbeat),
        _ => anyhow::bail!("fixture runtime was not selected"),
    };
    authority.activate()?;

    let dispatcher_store = Arc::clone(&store);
    let dispatcher = std::thread::spawn(move || dispatcher_store.start_subject_dispatcher());
    entered_rx.recv_timeout(Duration::from_secs(10))
        .context("dispatcher validation did not reach the CAS read")?;
    let observation = || -> Result<String> {
        let conn = rusqlite::Connection::open(fixture.0.join("node").join("node.sqlite3"))?;
        conn.busy_timeout(Duration::from_secs(1))?;
        Ok(conn.query_row("SELECT v FROM meta WHERE k='component_candidate'", [], |row| row.get(0))?)
    };
    let before = observation()?;
    let mut renewed = false;
    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline {
        if observation()? != before { renewed = true; break; }
        std::thread::sleep(Duration::from_millis(50));
    }
    release_tx.send(())?;
    writer.join().map_err(|_| anyhow::anyhow!("fifo writer panicked"))??;
    dispatcher.join().map_err(|_| anyhow::anyhow!("dispatcher panicked"))??;
    cancel.cancel();
    let joined = runtime.block_on(heartbeat).map_err(anyhow::Error::from).and_then(std::convert::identity);
    assert!(renewed, "heartbeat did not renew during dispatcher validation");
    joined?;
    Ok(())
}

/// A concurrent writer invalidating the first recovery snapshot must not make
/// the replanned second pass inherit the previous authority: the heartbeat
/// renews and the installation permit is free while the second pass blocks on
/// its own cold CAS read.
#[test]
fn heartbeat_renews_while_second_dispatcher_pass_reads_cold_cas() -> Result<()> {
    use shenko_node::{ModelEligibility, ModelUsabilityEvidence, ModelUsabilityOutcome, ModelUsabilitySource};
    use std::time::Instant;
    let (fixture, store, agent) = Fixture::seeded()?;
    let (head, step, next) = prepared_fixture_step(&store, agent)?;
    let decision_ref = step.decision_ref.clone().context("decision ref")?;
    store.commit_step_and_advance_head(&step, &head, next)?;

    // Block the real CAS decision read used by dispatcher obligation
    // validation, serving the FIFO twice: the invalidated first pass and the
    // replanned second pass.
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

    let profile = shenko_seed::ModelProfile {
        provider: Some("fixture".into()), model: Some("fixture-model".into()),
        configured: true, capacity: shenko_seed::ModelCapacity::Unprobed,
    };
    let profile_digest = Digest::blake3(&serde_json::to_vec(&profile)?);
    let mut eligibility = ModelEligibility::default();
    let now = chrono::Utc::now();
    eligibility.observe(profile_digest, ModelUsabilityOutcome::Available, ModelUsabilityEvidence {
        evidence_digest: Digest::blake3(b"fixture-evidence"),
        source: ModelUsabilitySource::CapabilityProbe,
        observed_at: now - chrono::Duration::seconds(1),
        valid_until: now + chrono::Duration::minutes(15),
    })?;
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let cancel = CancellationToken::new();
    let selection = runtime.block_on(crate::node_sync::establish_runtime(
        &fixture.0, &store, &cancel, EntityId::new(), &profile,
        Arc::new(parking_lot::RwLock::new(eligibility)), std::future::pending(),
    ))?;
    let (authority, heartbeat) = match selection {
        crate::node_sync::RuntimeSelection::Selected { authority, heartbeat, .. } => (authority, heartbeat),
        _ => anyhow::bail!("fixture runtime was not selected"),
    };
    authority.activate()?;

    let dispatcher_store = Arc::clone(&store);
    let dispatcher = std::thread::spawn(move || dispatcher_store.start_subject_dispatcher());
    entered_rx.recv_timeout(Duration::from_secs(10))
        .context("first dispatcher validation did not reach the CAS read")?;

    // Invalidate the first snapshot while its validation is blocked.
    let conn = rusqlite::Connection::open(fixture.0.join("shenko.db"))?;
    conn.busy_timeout(Duration::from_secs(5))?;
    // A concurrent writer adds a recovery row (an unrelated intent-step
    // marker) while validation is blocked, invalidating the snapshot without
    // touching the head or any row validation rejects.
    let orphan = EntityId::new();
    assert_eq!(conn.execute(
        "INSERT INTO subject_intent_steps(step_id, migration) VALUES(?1, 'S1-native-v1')",
        [orphan.to_string()])?, 1);
    drop(conn);
    release_tx.send(())?;
    entered_rx.recv_timeout(Duration::from_secs(10))
        .context("dispatcher did not replan after snapshot invalidation")?;

    let observation = || -> Result<String> {
        let conn = rusqlite::Connection::open(fixture.0.join("node").join("node.sqlite3"))?;
        conn.busy_timeout(Duration::from_secs(1))?;
        Ok(conn.query_row("SELECT v FROM meta WHERE k='component_candidate'", [], |row| row.get(0))?)
    };
    let before = observation()?;
    let domain = shenko_types::installation::InstallationDomain::open(&fixture.0)?;
    let mut renewed = false;
    let mut permit_free = false;
    // A node without peers renews every 10 s, so wait for more than one round.
    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        if observation()? != before { renewed = true; }
        if !permit_free && let Some(permit) = domain.try_acquire()? {
            permit_free = true;
            drop(permit);
        }
        if renewed && permit_free { break; }
        std::thread::sleep(Duration::from_millis(50));
    }
    release_tx.send(())?;
    writer.join().map_err(|_| anyhow::anyhow!("fifo writer panicked"))??;
    dispatcher.join().map_err(|_| anyhow::anyhow!("dispatcher panicked"))??;
    cancel.cancel();
    let joined = runtime.block_on(heartbeat).map_err(anyhow::Error::from).and_then(std::convert::identity);
    assert!(renewed, "heartbeat did not renew during the second dispatcher pass");
    assert!(permit_free, "installation permit held across the second dispatcher pass");
    joined?;
    Ok(())
}

/// A slow scoped read-range freeze (`inbox_events` authority fence) in S1
/// preparation must not starve runtime observation renewal: the freeze runs on
/// a read-only snapshot before the installation permit is acquired, so the
/// heartbeat renews while the read is still blocked.
#[test]
fn heartbeat_renews_while_s1_prepare_freezes_scoped_read() -> Result<()> {
    use shenko_node::{ModelEligibility, ModelUsabilityEvidence, ModelUsabilityOutcome, ModelUsabilitySource};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Instant;
    let (fixture, store, agent) = Fixture::seeded()?;
    let profile = shenko_seed::ModelProfile {
        provider: Some("fixture".into()), model: Some("fixture-model".into()),
        configured: true, capacity: shenko_seed::ModelCapacity::Unprobed,
    };
    let profile_digest = Digest::blake3(&serde_json::to_vec(&profile)?);
    let mut eligibility = ModelEligibility::default();
    let now = chrono::Utc::now();
    eligibility.observe(profile_digest, ModelUsabilityOutcome::Available, ModelUsabilityEvidence {
        evidence_digest: Digest::blake3(b"fixture-evidence"),
        source: ModelUsabilitySource::CapabilityProbe,
        observed_at: now - chrono::Duration::seconds(1),
        valid_until: now + chrono::Duration::minutes(15),
    })?;
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let cancel = CancellationToken::new();
    let selection = runtime.block_on(crate::node_sync::establish_runtime(
        &fixture.0, &store, &cancel, EntityId::new(), &profile,
        Arc::new(parking_lot::RwLock::new(eligibility)), std::future::pending(),
    ))?;
    let (authority, heartbeat) = match selection {
        crate::node_sync::RuntimeSelection::Selected { authority, heartbeat, .. } => (authority, heartbeat),
        _ => anyhow::bail!("fixture runtime was not selected"),
    };
    authority.activate()?;
    let (head, mut step, next) = prepared_fixture_step(&store, agent)?;
    {
        let conn = rusqlite::Connection::open(fixture.0.join("shenko.db"))?;
        conn.busy_timeout(Duration::from_secs(5))?;
        for i in 0..8u32 {
            let eid = format!("s1-scope-ev-{i:04}");
            let kind = if i % 4 == 0 { "authority.bound" } else { "authority.admission_applied" };
            let data = serde_json::json!({"event_id": eid, "kind": "system_event",
                "source": "commit-authority", "payload": {"kind": kind}}).to_string();
            conn.execute("INSERT INTO inbox_events(event_id,agent_id,kind,source,consumed,data,created_at)
                VALUES(?1,?2,'system_event','commit-authority',1,?3,'2026-12-29 01:00:00')",
                rusqlite::params![eid, agent.to_string(), data])?;
        }
    }
    let decision_ref = step.decision_ref.clone().context("decision ref")?;
    let mut decision: shenko_types::subject::StepDecision =
        serde_json::from_slice(&store.cas.read_object(&decision_ref.digest)?)?;
    decision.attention_policy = Some(shenko_types::subject::AttentionPolicy {
        intent_id: EntityId::new(),
        state: shenko_types::subject::AttentionState::Off,
        phase: None,
        sources: vec!["napcat".into()],
        tasks: vec![],
        penetration: None,
        reason: "s1 scope heartbeat fixture".into(),
        review_after: Some(chrono::Utc::now() + chrono::Duration::minutes(10)),
        created_step_id: step.step_id,
    });
    step.decision_ref = Some(store.cas.seal_object(
        &serde_json::to_vec(&decision)?, "application/json", "decisions", "StepDecision", 8)?.object);

    let observation = || -> Result<String> {
        let conn = rusqlite::Connection::open(fixture.0.join("node").join("node.sqlite3"))?;
        conn.busy_timeout(Duration::from_secs(1))?;
        Ok(conn.query_row("SELECT v FROM meta WHERE k='component_candidate'", [], |row| row.get(0))?)
    };
    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let armed = Arc::new(AtomicBool::new(true));
    let commit = {
        let store = Arc::clone(&store);
        let armed = Arc::clone(&armed);
        std::thread::spawn(move || -> Result<()> {
            let entered = std::sync::Mutex::new(Some(entered_tx));
            let release = std::sync::Mutex::new(Some(release_rx));
            shenko_store::test_support::set_scoped_read_hook(Some(Arc::new(move |table: &str| {
                if table != "inbox_events" { return; }
                if !armed.swap(false, Ordering::SeqCst) { return; }
                if let Some(tx) = entered.lock().unwrap().take() { let _ = tx.send(()); }
                if let Some(rx) = release.lock().unwrap().take() { let _ = rx.recv(); }
            })));
            let result = store.commit_step_and_advance_head(&step, &head, next);
            shenko_store::test_support::set_scoped_read_hook(None);
            result.map(|_| ()).map_err(anyhow::Error::from)
        })
    };
    entered_rx.recv_timeout(Duration::from_secs(10)).context("scoped read did not start")?;
    let before = observation()?;
    // The read stays blocked until then, so a starved renewal still fails.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut renewed = false;
    while Instant::now() < deadline {
        if observation()? != before { renewed = true; break; }
        std::thread::sleep(Duration::from_millis(50));
    }
    release_tx.send(())?;
    commit.join().map_err(|_| anyhow::anyhow!("commit thread panicked"))??;
    cancel.cancel();
    let joined = runtime.block_on(heartbeat).map_err(anyhow::Error::from).and_then(std::convert::identity);
    assert!(renewed, "heartbeat did not renew while the scoped read was blocked");
    joined?;
    Ok(())
}

struct CommitThenAbortProvider {
    inner: Arc<RuntimeAuthority>,
    chosen: Mutex<Option<CommitAuthorityGrant>>,
}

impl CommitAuthorityProvider for CommitThenAbortProvider {
    fn source_id(&self) -> &str { self.inner.source_id() }
    fn prepare(&self, admission: &CommitAdmission) -> Result<Option<CommitAuthorityGrant>, ShenkoError> {
        let grant = self.inner.prepare(admission)?;
        if let Some(grant) = grant {
            *self.chosen.lock() = Some(grant);
            return Err(ShenkoError::other("simulated crash after node commit before local apply"));
        }
        Ok(None)
    }
    fn acquire(&self, grant: Option<&CommitAuthorityGrant>) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
        self.inner.acquire(grant)
    }
    fn acquire_installed(
        &self,
        grant: Option<&CommitAuthorityGrant>,
        permit: shenko_types::installation::InstallationPermit,
    ) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
        self.inner.acquire_installed(grant, permit)
    }
    fn action_unmaterialized(&self, grant: &CommitAuthorityGrant) {
        self.inner.action_unmaterialized(grant);
    }
}

#[test]
fn empty_cas_receiver_recovers_node_only_unreplayable_closure_and_exports_archive() -> Result<()> {
    let (fixture, store, agent) = Fixture::seeded()?;
    let (task, event) = pending(&store, agent, None)?;
    store.admit_native_task(&task, &event)?;
    let rt = runtime(&fixture.0, &store)?;
    let before_digests: std::collections::HashSet<Digest> =
        store.cas.object_digests()?.into_iter().collect();
    let provider = Arc::new(CommitThenAbortProvider {
        inner: rt,
        chosen: Mutex::new(None),
    });
    store.attach_commit_authority(provider.clone())?;
    assert!(store.park_native_task(task.task_id, task.record_revision, "handler_failed", "node-only closure", true).is_err());
    let grant = provider.chosen.lock().clone().context("committed native.park grant")?;

    // 清空接收端 CAS 中本次准入产生的所有对象，模拟仅 Node 持有完整闭包。
    let mut removed = Vec::new();
    for digest in store.cas.object_digests()? {
        if !before_digests.contains(&digest) {
            store.cas.remove_object(&digest)?;
            removed.push(digest);
        }
    }
    assert!(!removed.is_empty());
    assert!(!store.cas.object_exists(&grant.admission.payload_ref.digest));

    // 同时验证全新空 CAS 目录的接收端也能经完整路径封存全部闭包对象且无 missing_object。
    let empty_cas_dir = fixture.0.join("empty-cas");
    let empty_db = fixture.0.join("empty-receiver.db");
    // The newest commits may still be in the write-ahead log only.
    rusqlite::Connection::open(fixture.0.join("shenko.db"))?
        .execute("VACUUM INTO ?1", [empty_db.to_str().context("database path")?])?;
    let empty_store = Arc::new(Store::open(empty_db, empty_cas_dir)?);
    assert!(empty_store.cas.object_digests()?.is_empty());
    let node = crate::node_sync::open_node(&fixture.0, &store)?;
    assert_eq!(
        empty_store.reconcile_unreplayable_control_admission(&grant, || {
            node.admission_envelope(&grant.admission.payload_ref)
        })?,
        None,
    );
    let node_objects = node.admission_objects(&grant.admission.payload_ref)?;
    assert_eq!(
        empty_store.recover_control_admission(&grant, &node_objects, false)?,
        shenko_store::ControlRecoveryOutcome::ReconciliationRequired,
    );
    for object in &node_objects {
        assert!(empty_store.cas.object_exists(&object.reference.digest));
    }

    // 真实 RuntimeAuthority::recover_before_consumers() 恢复并完整导出认知归档。
    let cancel = CancellationToken::new();
    let recovered_rt = RuntimeAuthority::attach(&fixture.0, &store, cancel)?;
    let _ = recovered_rt.recover_before_consumers()?;
    let debts = store.pending_control_reconciliations(agent)?;
    assert_eq!(debts.len(), 1);
    for object in &node_objects {
        assert!(
            store.cas.object_exists(&object.reference.digest),
            "receiver CAS must seal node object {}",
            object.reference.digest,
        );
    }
    let archive = store.export_cognition(&Default::default())?;
    assert!(
        archive.manifest.gaps.iter().all(|gap| gap.kind != "missing_object"),
        "expected full archive without missing_object gaps, got: {:?}",
        archive.manifest.gaps,
    );
    Ok(())
}

#[test]
fn missing_node_root_object_row_skips_historical_reopen_and_refuses_live_branch() -> Result<()> {
    let (fixture, store, agent) = Fixture::seeded()?;
    let (task, event) = pending(&store, agent, None)?;
    store.admit_native_task(&task, &event)?;
    let grant = {
        let rt = runtime(&fixture.0, &store)?;
        let provider = Arc::new(CommitThenAbortProvider {
            inner: rt,
            chosen: Mutex::new(None),
        });
        store.attach_commit_authority(provider.clone())?;
        assert!(
            store
                .park_native_task(
                    task.task_id,
                    task.record_revision,
                    "handler_failed",
                    "missing root row",
                    true,
                )
                .is_err()
        );
        provider
            .chosen
            .lock()
            .clone()
            .context("committed native.park grant")?
    };
    drop(store);
    let digest = grant.admission.payload_ref.digest.0.clone();

    // 删除 Node 根对象行（触发 QueryReturnedNoRows，而非字节损坏），先保留原行用于建立真实新分支。
    let node_conn = rusqlite::Connection::open(fixture.0.join("node").join("node.sqlite3"))?;
    let (original_bytes, compressed): (Vec<u8>, bool) = node_conn.query_row(
        "SELECT bytes,compressed FROM objects WHERE digest=?1",
        [&digest],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    assert_eq!(node_conn.execute("DELETE FROM objects WHERE digest=?1", [&digest])?, 1);

    // 1. 活跃分支缺根对象行必须 fail-closed 拒绝启动。
    {
        let store = Arc::new(Store::open(fixture.0.join("shenko.db"), fixture.0.join("cas"))?);
        let live_rt = RuntimeAuthority::attach(&fixture.0, &store, CancellationToken::new())?;
        let live_err = live_rt
            .recover_before_consumers()
            .err()
            .context("live branch must refuse missing node root object row")?;
        assert!(
            live_err.to_string().contains("control admission object missing"),
            "unexpected live branch error: {live_err:#}",
        );
        assert!(store.pending_control_reconciliations(agent)?.is_empty());
    }

    // 2. 恢复原行让主节点完成真实可用性分叉，随后清除旧债务与进度并再次删除根对象行，
    //    使该准入成为历史分支且 Node 根对象缺行。
    node_conn.execute(
        "INSERT INTO objects(digest,bytes,compressed) VALUES(?1,?2,?3)",
        rusqlite::params![&digest, &original_bytes, compressed],
    )?;
    let initial_debt_id = {
        let store = Arc::new(Store::open(fixture.0.join("shenko.db"), fixture.0.join("cas"))?);
        let fork_rt = RuntimeAuthority::attach(&fixture.0, &store, CancellationToken::new())?;
        assert!(fork_rt.recover_before_consumers()?);
        let initial_debts = store.pending_control_reconciliations(agent)?;
        assert_eq!(initial_debts.len(), 1);
        assert_ne!(store.load_subject(agent)?.0.branch_id, grant.admission.branch_id);
        initial_debts[0].event_id
    };
    rusqlite::Connection::open(fixture.0.join("shenko.db"))?
        .execute("DELETE FROM inbox_events WHERE event_id=?1", [initial_debt_id.to_string()])?;
    {
        let store = Arc::new(Store::open(fixture.0.join("shenko.db"), fixture.0.join("cas"))?);
        store.record_control_recovery_progress(0, "control:reset-for-missing-row")?;
    }
    assert_eq!(node_conn.execute("DELETE FROM objects WHERE digest=?1", [&digest])?, 1);

    let hist_debt_id = {
        let store = Arc::new(Store::open(fixture.0.join("shenko.db"), fixture.0.join("cas"))?);
        let hist_rt = RuntimeAuthority::attach(&fixture.0, &store, CancellationToken::new())?;
        assert!(!hist_rt.recover_before_consumers()?);
        let debts = store.pending_control_reconciliations(agent)?;
        assert_eq!(debts.len(), 1);
        assert_eq!(debts[0].payload["reason"], "historical admission evidence unverifiable");
        assert!(
            debts[0].payload["evidence_error"]
                .as_str()
                .is_some_and(|msg| msg.contains("control admission object missing")),
            "expected missing object error, got: {:?}",
            debts[0].payload["evidence_error"],
        );
        assert!(debts[0].payload["predecessor_ref"].is_null());
        assert!(debts[0].payload["predecessor_fingerprint"].is_null());
        assert_eq!(
            store.settled_control_recovery(&grant)?,
            Some(shenko_store::ControlRecoveryOutcome::ReconciliationRequired),
        );
        // 重开后跳过，不再重复报错或写入第二条债务。
        assert!(!hist_rt.recover_before_consumers()?);
        assert_eq!(store.pending_control_reconciliations(agent)?.len(), 1);
        debts[0].event_id
    };

    // 3. 真正的 SQLite 故障（如 objects 表损坏/缺失）在历史分支也必须继续 fail-closed。
    rusqlite::Connection::open(fixture.0.join("shenko.db"))?
        .execute("DELETE FROM inbox_events WHERE event_id=?1", [hist_debt_id.to_string()])?;
    {
        let store = Arc::new(Store::open(fixture.0.join("shenko.db"), fixture.0.join("cas"))?);
        store.record_control_recovery_progress(0, "control:reset-for-sqlite-fault")?;
    }
    {
        let store = Arc::new(Store::open(fixture.0.join("shenko.db"), fixture.0.join("cas"))?);
        let fault_rt = RuntimeAuthority::attach(&fixture.0, &store, CancellationToken::new())?;
        // 附着成功后再破坏 objects 表，确保故障发生在 read_admission_object 的 SQLite 查询阶段。
        node_conn.execute("DROP TABLE objects", [])?;
        let fault_err = fault_rt
            .recover_before_consumers()
            .err()
            .context("real SQLite failure must still fail closed on historical branch")?;
        assert!(
            !fault_err.to_string().contains("control admission object missing"),
            "real SQLite failure must not be misclassified as missing object row: {fault_err:#}",
        );
    }
    Ok(())
}
