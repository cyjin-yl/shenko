//! Real native consumer for the person directory (`person.directory/v1`, R059).
//!
//! Every case admits a real `person.directory` native task, lets the real
//! `NativeChildService` dispatch it against a real Store, and reads the durable
//! T2 observation back. Nothing is asserted from an internal helper.
//!
//! What it proves by observation, not by prose:
//!
//! * alias resolution resolves the current person, keeps every revision of one
//!   alias slot readable and folds case for a cased non-ASCII alias;
//! * two platform accounts on different providers resolve to one stable person
//!   id, and a binding the subject recorded stays a candidate, never verified;
//! * a merge keeps both sides' original attribution, both sides' revision
//!   history and the append-only identity event readable from either side;
//! * a split returns the named slots and leaves each side's origin traceable in
//!   the identity events;
//! * an admin fact is written only by the owner's local path: no native op can
//!   grant one, and the store refuses an admin fact without a human actor.
//!
//! Nothing here is a model-efficacy claim.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use shenko_exec_host::PersonDirectoryHandler;
use shenko_kernel::Supervisor;
use shenko_kernel::task::{NativeTaskHandler, validated_effect_contracts};
use shenko_store::Store;
use shenko_subject::{NativeChildPlugin, NativeChildService, NativeTaskHandlerPlugin};
use shenko_types::commit::CommitRef;
use shenko_types::contacts::*;
use shenko_types::effect::{EffectActionKind, ResourceAccess};
use shenko_types::error::ShenkoError;
use shenko_types::ids::*;
use shenko_types::inbox::{InboxEvent, InboxEventKind};
use shenko_types::store::RawInboxEvent;
use shenko_types::subject::*;
use shenko_types::task::*;

struct Sandbox {
    dir: PathBuf,
    store: Arc<Store>,
    agent: EntityId,
    supervisor: Supervisor,
    native: Arc<NativeChildService>,
    implementation: ImplementationRef,
}

impl Sandbox {
    async fn open(label: &str) -> Result<Self> {
        let dir = std::env::temp_dir().join(format!(
            "shenko-person-directory-{label}-{}",
            EntityId::new()
        ));
        std::fs::create_dir_all(&dir)?;
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
        let generation = RuntimeGeneration(format!("person-directory-{label}"));
        let agent = initialize(&store, generation.clone())?;
        let handler: Arc<dyn NativeTaskHandler> =
            Arc::new(PersonDirectoryHandler::new(Arc::clone(&store)));
        let descriptor = handler.descriptor()?;
        ensure!(
            descriptor.kind == "person.directory" && descriptor.definition_version == 1,
            "the child is the person directory: {descriptor:?}"
        );
        let contracts = validated_effect_contracts(handler.as_ref())?;
        ensure!(contracts.len() == 1, "the directory declares one operation contract");
        let contract = &contracts[0];
        ensure!(
            contract.operation_name == "person.directory.v1"
                && contract.resource_scope.iter().any(|scope| {
                    scope.kind == "person_directory" && scope.access == ResourceAccess::ReadWrite
                })
                && contract.supported_actions.contains(&EffectActionKind::Cancel)
                && contract.supported_actions.contains(&EffectActionKind::Compensate)
                && contract.external_effects.is_empty()
                && handler.capabilities().is_empty(),
            "the directory contract covers local identity claims without external effects or capabilities"
        );
        let supervisor = Supervisor::new(generation.clone());
        supervisor
            .spawn(NativeChildPlugin, (Arc::clone(&store), generation))
            .await?;
        let native = supervisor.context().try_service::<NativeChildService>()?;
        supervisor
            .spawn(NativeTaskHandlerPlugin, Arc::clone(&handler))
            .await?;
        // A generic task is dispatched only against the exact registration
        // that accepted the handler, so it carries that registered identity
        // rather than the descriptor read before installation.
        let implementation = native
            .installed_descriptors()
            .into_iter()
            .find(|registered| {
                registered.kind == descriptor.kind
                    && registered.definition_version == descriptor.definition_version
            })
            .context("the directory is registered")?
            .implementation_ref;
        // Recovery checks the real dispatcher owner even when this
        // installation has no finite work yet.
        store.start_subject_dispatcher()?;
        native.recover()?;
        Ok(Self {
            dir,
            store,
            agent,
            supervisor,
            native,
            implementation,
        })
    }

    /// One durable native call, driven to its settled T2 result.
    async fn call(&self, input: &Value) -> Result<TaskResult> {
        let task = admit_person_task(&self.store, self.agent, self.implementation.clone(), input)?;
        drive_until(&self.native, &self.store, task).await?;
        self.store
            .native_task_result(task)?
            .context("the person directory call produced a durable T2")
    }

    /// One call whose observation reports `ok`.
    async fn ok(&self, input: &Value) -> Result<Value> {
        let result = self.call(input).await?;
        ensure!(
            matches!(result.outcome, TaskOutcome::Succeeded),
            "expected a successful observation, got {:?}",
            result.outcome
        );
        let payload = result.result.context("the observation is kept")?;
        ensure!(
            payload["status"] == json!("ok"),
            "the observation reports ok: {payload}"
        );
        Ok(payload)
    }

    /// One call that arms and resolves, with a typed failure in its observation.
    async fn failed(&self, input: &Value) -> Result<Value> {
        let result = self.call(input).await?;
        ensure!(
            matches!(result.outcome, TaskOutcome::Failed { .. }),
            "expected a failed observation, got {:?}",
            result.outcome
        );
        let payload = result.result.context("the failed observation is kept")?;
        ensure!(
            payload["status"] == json!("failed"),
            "the observation reports the failure: {payload}"
        );
        Ok(payload)
    }

    /// Drive one call to whichever terminal disposition it reaches: a settled
    /// durable result, or a park with no result at all. Returns the park
    /// reason when the handler refused the input.
    async fn settle(&self, input: &Value) -> Result<Option<String>> {
        let task = admit_person_task(&self.store, self.agent, self.implementation.clone(), input)?;
        let started = Instant::now();
        loop {
            if self.store.native_task_result(task)?.is_some() {
                return Ok(None);
            }
            let current = self.store.external_task(task)?;
            if let Some(reason) = shenko_store::child::park_reason(&current) {
                return Ok(Some(reason.to_owned()));
            }
            if started.elapsed() > Duration::from_secs(60) {
                bail!(
                    "the call never settled or parked: state={:?}",
                    current.state
                );
            }
            let mut pass = Box::pin(self.native.run_once());
            match tokio::time::timeout(Duration::from_secs(30), &mut pass).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => return Err(error),
                Err(_) => bail!("one dispatch pass exceeded 30s"),
            }
            tokio::task::yield_now().await;
        }
    }

    /// One call the handler refuses before arming anything: the task parks and
    /// settles no result at all.
    async fn refused(&self, input: &Value) -> Result<String> {
        self.settle(input)
            .await?
            .context("the refused call parked instead of settling")
    }

    async fn close(self) -> Result<()> {
        self.supervisor.stop().await?;
        let _ = std::fs::remove_dir_all(&self.dir);
        Ok(())
    }
}

fn initialize(store: &Store, generation: RuntimeGeneration) -> Result<EntityId> {
    let agent = EntityId::new();
    let genesis_id = EntityId::new();
    let first_id = EntityId::new();
    let ledger_id = store.ledger.ledger_id();
    let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
    let object = store
        .cas
        .seal_object(
            b"synthetic person directory test",
            "text/plain",
            "fixture",
            "raw",
            1,
        )?
        .object;
    let genesis = SubjectGenesis {
        genesis_id,
        subject_id: agent,
        bootstrap_id: EntityId::new(),
        launch_id: EntityId::new(),
        seed_manifest_ref: object.clone(),
        initial_profile_ref: object.clone(),
        home_manifest_ref: object.clone(),
        bootstrap_event_ref: object.clone(),
        created_commit: precommit,
    };
    let head = SubjectBranchHead {
        branch_origin: None,
        agent_id: agent,
        branch_id: BranchId::new(),
        subject_root_task_id: EntityId::new(),
        controller_epoch: ControllerEpoch(1),
        software_generation: generation,
        genesis_ref: GenesisRef {
            ledger_id,
            genesis_id,
        },
        committed_step_no: 0,
        committed_step_id: None,
        committed_at: precommit,
        next_step_id: first_id,
        mode: SubjectMode::Active,
        mode_reason_ref: None,
        record_revision: RecordRevision(0),
    };
    let first = SubjectStep {
        step_id: first_id,
        branch_id: head.branch_id.clone(),
        step_no: 1,
        expected_parent_commit: precommit,
        controller_epoch: head.controller_epoch,
        software_generation: head.software_generation.clone(),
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
    let root = TaskRecord::subject_root(head.subject_root_task_id, agent, object, precommit);
    store.initialize_genesis(&genesis, &head, &first, &root)?;
    Ok(agent)
}

/// Admit one `person.directory` native task durably, outside a subject step.
fn admit_person_task(
    store: &Store,
    agent: EntityId,
    implementation: ImplementationRef,
    input: &Value,
) -> Result<EntityId> {
    let task_id = EntityId::new();
    let input_ref = store
        .cas
        .seal_object(
            &serde_json::to_vec(input)?,
            "application/json",
            "fixture",
            "person-directory-input",
            1,
        )?
        .object;
    let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
    let task = TaskRecord {
        record_schema_version: 1,
        task_id,
        task_revision: TaskRevision(0),
        record_revision: RecordRevision(0),
        agent_id: agent,
        conversation_id: agent,
        owner: TaskOwner::Task {
            id: store.load_subject(agent)?.0.subject_root_task_id,
        },
        background: false,
        kind: "person.directory".into(),
        definition_version: 1,
        implementation_ref: implementation,
        input_ref,
        state: TaskState::Pending {
            checkpoint_ref: None,
        },
        abort_request: None,
        memos: serde_json::Map::from_iter([
            ("intent_id".into(), json!(task_id)),
            (shenko_store::child::NATIVE_INPUT.into(), json!("object")),
        ]),
        residual_case_ids: vec![],
        created_by_step_id: None,
        dispatch_eligibility: DispatchEligibility::Ready,
        no_progress_crashes: 0,
        first_run_at: None,
        terminal_at: None,
        created_commit: zero,
        updated_commit: zero,
    };
    let event = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::ArtifactChanged,
        created_at: chrono::Utc::now(),
        source: "person-directory-test".into(),
        payload: json!({ "task_id": task_id }),
    };
    let raw = RawInboxEvent {
        event_id: event.event_id,
        agent_id: agent,
        source: event.source.clone(),
        kind: "artifact_changed".into(),
        payload_json: serde_json::to_string(&event)?,
        received_at_ms: event.created_at.timestamp_millis(),
    };
    ensure!(
        store.admit_native_task(&task, &raw)?.is_none(),
        "fresh native admission"
    );
    Ok(task_id)
}

async fn drive_until(
    service: &Arc<NativeChildService>,
    store: &Arc<Store>,
    task: EntityId,
) -> Result<()> {
    let started = Instant::now();
    loop {
        if store.native_task_result(task)?.is_some() {
            return Ok(());
        }
        if started.elapsed() > Duration::from_secs(60) {
            let current = store.external_task(task)?;
            bail!(
                "the person directory call did not settle: state={:?} park={:?}",
                current.state,
                shenko_store::child::park_reason(&current)
            );
        }
        let mut pass = Box::pin(service.run_once());
        match tokio::time::timeout(Duration::from_secs(30), &mut pass).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => bail!("one dispatch pass exceeded 30s"),
        }
        // A pass spawns managed executions without awaiting their handlers.
        // Let those workers run on this test's current-thread runtime.
        tokio::task::yield_now().await;
    }
}

fn persons(observation: &Value) -> Result<&[Value]> {
    observation["persons"]
        .as_array()
        .map(Vec::as_slice)
        .context("the observation carries a persons array")
}

fn claims_of(view: &Value) -> Result<&[Value]> {
    view["claims"]
        .as_array()
        .map(Vec::as_slice)
        .context("the view carries a claims array")
}

fn claim_of<'a>(view: &'a Value, kind: &str) -> Result<&'a Value> {
    claims_of(view)?
        .iter()
        .find(|claim| claim["kind"] == json!(kind))
        .with_context(|| format!("a {kind} claim in {view}"))
}

fn claim_count(view: &Value, kind: &str) -> Result<usize> {
    Ok(claims_of(view)?
        .iter()
        .filter(|claim| claim["kind"] == json!(kind))
        .count())
}

fn text<'a>(value: &'a Value, pointer: &str) -> Result<&'a str> {
    value
        .pointer(pointer)
        .and_then(Value::as_str)
        .with_context(|| format!("{pointer} in {value}"))
}

fn id(value: &str) -> Result<EntityId> {
    Ok(value.parse::<EntityId>()?)
}

/// Create one person through the native surface and return its id and profile
/// slot id.
async fn create(sandbox: &Sandbox, display_name: &str) -> Result<(String, String)> {
    let created = sandbox
        .ok(&json!({
            "op": "record",
            "what": { "what": "create", "display_name": display_name }
        }))
        .await?;
    ensure!(
        created["receipt"]["replayed"] == json!(false),
        "a fresh person is a fresh receipt: {created}"
    );
    Ok((
        text(&created, "/person/person_id")?.to_owned(),
        text(&created, "/receipt/slot_id")?.to_owned(),
    ))
}

/// Record one claim about an existing person and return its receipt slot id.
async fn record(sandbox: &Sandbox, person: &str, what: Value) -> Result<String> {
    let observation = sandbox
        .ok(&json!({ "op": "record", "person_id": person, "what": what }))
        .await?;
    Ok(text(&observation, "/receipt/slot_id")?.to_owned())
}

#[tokio::test(flavor = "current_thread")]
async fn alias_resolution_resolves_the_current_person_and_keeps_every_revision() -> Result<()> {
    let sandbox = Sandbox::open("alias").await?;
    let (person, _profile_slot) = create(&sandbox, "小王").await?;

    // One alias learned in two scopes is one fact slot with two revisions.
    let first = sandbox
        .ok(&json!({
            "op": "record",
            "person_id": person,
            "what": { "what": "alias", "alias": "小王", "scope_ref": "group-a" }
        }))
        .await?;
    let second = sandbox
        .ok(&json!({
            "op": "record",
            "person_id": person,
            "what": { "what": "alias", "alias": "小王", "scope_ref": "group-b" }
        }))
        .await?;
    let slot = text(&first, "/receipt/slot_id")?.to_owned();
    ensure!(
        text(&second, "/receipt/slot_id")? == slot,
        "the same alias text in another scope stays one fact slot: {second}"
    );
    ensure!(
        first["receipt"]["revision"] == json!(1) && second["receipt"]["revision"] == json!(2),
        "the second scope appends a revision instead of rewriting one: {first} / {second}"
    );

    // The subject's own alias guess is an inference, never a verified fact.
    let alias = claim_of(&second["person"], "alias")?;
    ensure!(
        alias["state"] == json!("active")
            && alias["provenance"]["source"]["kind"] == json!("model_inference")
            && alias["confidence"]["basis"] == json!("inferred"),
        "a recorded alias keeps its inference provenance: {alias}"
    );

    // Alias resolution finds the current person, and folds case.
    let by_alias = sandbox
        .ok(&json!({ "op": "lookup", "alias": "小王" }))
        .await?;
    ensure!(
        persons(&by_alias)?.len() == 1 && persons(&by_alias)?[0]["person_id"] == json!(person),
        "the alias resolves to its person: {by_alias}"
    );
    let cased = sandbox
        .ok(&json!({
            "op": "record",
            "person_id": person,
            "what": { "what": "alias", "alias": "Привет", "scope_ref": "group-c" }
        }))
        .await?;
    ensure!(
        cased["receipt"]["slot_id"] != json!(slot),
        "a different alias text is a different fact slot: {cased}"
    );
    let folded = sandbox
        .ok(&json!({ "op": "lookup", "alias": "  привет  " }))
        .await?;
    ensure!(
        persons(&folded)?.len() == 1 && persons(&folded)?[0]["person_id"] == json!(person),
        "alias resolution is case-insensitive and trims: {folded}"
    );
    let unknown = sandbox
        .ok(&json!({ "op": "lookup", "alias": "查无此人" }))
        .await?;
    ensure!(
        persons(&unknown)?.is_empty(),
        "an unknown alias resolves to nobody: {unknown}"
    );

    // Both revisions stay readable, oldest first, with their own scope.
    let history = sandbox
        .store
        .person_slot_history(sandbox.agent, id(&slot)?)?;
    ensure!(
        history.len() == 2
            && history[0].revision == 1
            && history[1].revision == 2
            && history[0].scope.reference.as_deref() == Some("group-a")
            && history[1].scope.reference.as_deref() == Some("group-b"),
        "the alias slot keeps both revisions: {history:?}"
    );
    let person_id = id(&person)?;
    ensure!(
        history.iter().all(|claim| claim.person_id == person_id),
        "the revisions keep their original attribution: {history:?}"
    );

    println!(
        "RECEIPT:{}",
        serde_json::to_string(&json!({
            "consumer": "person-directory-alias-resolution",
            "person_id": person,
            "alias_slot": slot,
            "revisions": history.iter().map(|c| c.revision).collect::<Vec<_>>(),
            "resolved_by_alias": persons(&by_alias)?[0]["person_id"],
            "resolved_by_folded_alias": persons(&folded)?[0]["person_id"],
        }))?
    );
    sandbox.close().await
}

#[tokio::test(flavor = "current_thread")]
async fn cross_platform_accounts_resolve_to_one_stable_person() -> Result<()> {
    let sandbox = Sandbox::open("accounts").await?;
    let (person, _profile_slot) = create(&sandbox, "甲").await?;
    let (other, _other_profile_slot) = create(&sandbox, "乙").await?;

    let napcat = record(
        &sandbox,
        &person,
        json!({
            "what": "account",
            "provider": "napcat",
            "account": "bot-1",
            "tenant": "",
            "platform_user_id": "10001"
        }),
    )
    .await?;
    let feishu = record(
        &sandbox,
        &person,
        json!({
            "what": "account",
            "provider": "feishu",
            "account": "corp-1",
            "tenant": "tenant-a",
            "platform_user_id": "ou_abc"
        }),
    )
    .await?;
    let other_napcat = record(
        &sandbox,
        &other,
        json!({
            "what": "account",
            "provider": "napcat",
            "account": "bot-1",
            "tenant": "",
            "platform_user_id": "10002"
        }),
    )
    .await?;
    ensure!(
        napcat != feishu && napcat != other_napcat,
        "each account coordinate is its own fact slot"
    );

    // Two providers, one person: the mapping is by account, not by nickname.
    let by_napcat = sandbox
        .ok(&json!({
            "op": "lookup",
            "platform_account": {
                "provider": "napcat", "account": "bot-1", "tenant": "", "platform_user_id": "10001"
            }
        }))
        .await?;
    let by_feishu = sandbox
        .ok(&json!({
            "op": "lookup",
            "platform_account": {
                "provider": "feishu", "account": "corp-1", "tenant": "tenant-a", "platform_user_id": "ou_abc"
            }
        }))
        .await?;
    ensure!(
        persons(&by_napcat)?.len() == 1 && persons(&by_feishu)?.len() == 1,
        "each account resolves to exactly one person: {by_napcat} / {by_feishu}"
    );
    ensure!(
        persons(&by_napcat)?[0]["person_id"] == json!(person)
            && persons(&by_feishu)?[0]["person_id"] == json!(person),
        "both platforms resolve to the same stable person id: {by_napcat} / {by_feishu}"
    );
    ensure!(
        claim_count(&persons(&by_napcat)?[0], "platform_account")? == 2,
        "the resolved person carries both account bindings: {by_napcat}"
    );

    // A binding the subject recorded is a candidate from its own inference;
    // a verified binding can only come from the platform side.
    for account in ["napcat", "feishu"] {
        let claim = claims_of(&persons(&by_napcat)?[0])?
            .iter()
            .find(|claim| {
                claim["kind"] == json!("platform_account")
                    && claim["payload"]["provider"] == json!(account)
            })
            .with_context(|| format!("the {account} account claim"))?;
        ensure!(
            claim["state"] == json!("candidate")
                && claim["confidence"]["basis"] == json!("inferred")
                && claim["provenance"]["source"]["kind"] == json!("model_inference"),
            "a model-recorded account binding stays a candidate inference: {claim}"
        );
    }

    // Another account on the same provider belongs to the other person.
    let by_other = sandbox
        .ok(&json!({
            "op": "lookup",
            "platform_account": {
                "provider": "napcat", "account": "bot-1", "tenant": "", "platform_user_id": "10002"
            }
        }))
        .await?;
    ensure!(
        persons(&by_other)?.len() == 1 && persons(&by_other)?[0]["person_id"] == json!(other),
        "a neighbouring account does not cross over: {by_other}"
    );
    let unknown = sandbox
        .ok(&json!({
            "op": "lookup",
            "platform_account": {
                "provider": "napcat", "account": "bot-1", "tenant": "", "platform_user_id": "99999"
            }
        }))
        .await?;
    ensure!(
        persons(&unknown)?.is_empty(),
        "an unrecorded account resolves to nobody: {unknown}"
    );

    // Both persons remain distinct identities in the directory.
    let listed = sandbox.ok(&json!({ "op": "list", "limit": 10 })).await?;
    let ids = persons(&listed)?
        .iter()
        .filter_map(|entry| entry["person_id"].as_str().map(str::to_owned))
        .collect::<Vec<_>>();
    ensure!(
        ids.contains(&person) && ids.contains(&other),
        "two persons stay two persons: {listed}"
    );

    println!(
        "RECEIPT:{}",
        serde_json::to_string(&json!({
            "consumer": "person-directory-cross-platform",
            "person_id": person,
            "other_person_id": other,
            "napcat_slot": napcat,
            "feishu_slot": feishu,
            "resolved_by_napcat": persons(&by_napcat)?[0]["person_id"],
            "resolved_by_feishu": persons(&by_feishu)?[0]["person_id"],
        }))?
    );
    sandbox.close().await
}

#[tokio::test(flavor = "current_thread")]
async fn a_merge_keeps_both_sides_sources_and_revision_history_readable() -> Result<()> {
    let sandbox = Sandbox::open("merge").await?;
    let (source, source_profile_slot) = create(&sandbox, "甲").await?;
    let (target, target_profile_slot) = create(&sandbox, "乙").await?;

    let source_alias = record(
        &sandbox,
        &source,
        json!({ "what": "alias", "alias": "甲", "scope_ref": "group-a" }),
    )
    .await?;
    record(
        &sandbox,
        &source,
        json!({ "what": "alias", "alias": "甲", "scope_ref": "group-b" }),
    )
    .await?;
    let source_relation = record(
        &sandbox,
        &source,
        json!({ "what": "relationship", "relation": "同事", "note": "一起做过项目" }),
    )
    .await?;
    let target_account = record(
        &sandbox,
        &target,
        json!({
            "what": "account",
            "provider": "napcat",
            "account": "bot-1",
            "tenant": "",
            "platform_user_id": "10001"
        }),
    )
    .await?;

    let merged = sandbox
        .ok(&json!({
            "op": "merge",
            "source_person_id": source,
            "target_person_id": target,
            "reason": "同一个人"
        }))
        .await?;
    let event = &merged["event"];
    ensure!(
        event["kind"] == json!("merged")
            && event["source_person_id"] == json!(source)
            && event["target_person_id"] == json!(target),
        "the merge event names both sides: {merged}"
    );
    let moved = event["moved_slot_ids"]
        .as_array()
        .context("the merge event lists the moved slots")?;
    for slot in [&source_profile_slot, &source_alias, &source_relation] {
        ensure!(
            moved.contains(&json!(slot)),
            "the source's slot {slot} moved with the merge: {merged}"
        );
    }
    ensure!(
        !moved.contains(&json!(target_profile_slot)) && !moved.contains(&json!(target_account)),
        "the target's own slots are not moved: {merged}"
    );

    // Both sides stay readable through the native surface.
    let by_source = sandbox
        .ok(&json!({ "op": "lookup", "person_id": source }))
        .await?;
    let view = &persons(&by_source)?[0];
    ensure!(
        view["person_id"] == json!(target)
            && view["display_name"] == json!("乙")
            && claim_of(view, "relationship")?["person_id"] == json!(source),
        "the merged source resolves to the current person: {by_source}"
    );
    ensure!(
        view["merged_from"]
            .as_array()
            .is_some_and(|merged_from| merged_from.contains(&json!(source))),
        "the view names the person merged into it: {view}"
    );
    ensure!(
        claim_count(view, "alias")? == 1
            && claim_count(view, "relationship")? == 1
            && claim_count(view, "platform_account")? == 1,
        "the current person carries both sides' claims: {view}"
    );
    let by_source_alias = sandbox
        .ok(&json!({ "op": "lookup", "alias": "甲" }))
        .await?;
    ensure!(
        persons(&by_source_alias)?.len() == 1
            && persons(&by_source_alias)?[0]["person_id"] == json!(target),
        "the merged person's alias resolves to the current person: {by_source_alias}"
    );

    // Provenance is not rewritten: every moved slot keeps its original
    // attribution and its whole revision history.
    let source_id = id(&source)?;
    for slot in [&source_profile_slot, &source_alias, &source_relation] {
        let history = sandbox
            .store
            .person_slot_history(sandbox.agent, id(slot)?)?;
        ensure!(
            !history.is_empty() && history.iter().all(|claim| claim.person_id == source_id),
            "slot {slot} keeps its original attribution: {history:?}"
        );
    }
    let alias_history = sandbox
        .store
        .person_slot_history(sandbox.agent, id(&source_alias)?)?;
    ensure!(
        alias_history.len() == 2
            && alias_history[0].revision == 1
            && alias_history[1].revision == 2,
        "the merged alias keeps both of its revisions: {alias_history:?}"
    );

    // The identity event is readable from either side and keeps its own
    // attribution, reason and provenance.
    let source_events = sandbox
        .store
        .person_identity_events(sandbox.agent, id(&source)?)?;
    let target_events = sandbox
        .store
        .person_identity_events(sandbox.agent, id(&target)?)?;
    ensure!(
        source_events.len() == 1 && target_events.len() == 1,
        "the merge event is readable from both sides: {source_events:?} / {target_events:?}"
    );
    let recorded = &source_events[0];
    ensure!(
        recorded.event_id == target_events[0].event_id
            && recorded.agent_id == sandbox.agent
            && recorded.kind == PersonIdentityEventKind::Merged
            && recorded.reason.as_deref() == Some("同一个人")
            && recorded.provenance.source
                == ClaimSource::ModelInference {
                    model: "subject-self".into(),
                    revision: None,
                },
        "the readback keeps the durable event, agent, reason and provenance: {recorded:?}"
    );

    // A fact recorded against the merged person is refused and names the
    // current owner.
    let refused = sandbox
        .failed(&json!({
            "op": "record",
            "person_id": source,
            "what": { "what": "alias", "alias": "甲的新昵称", "scope_ref": "group-c" }
        }))
        .await?;
    ensure!(
        refused["error"]["code"] == json!("contacts_person_merged")
            && refused["error"]["retry"] == json!("never_automatically"),
        "the native failure keeps the typed contacts code: {refused}"
    );
    let detail = text(&refused, "/error/details/detail")?;
    ensure!(
        detail.contains("merged into") && detail.contains(&target),
        "the typed failure names the current owner: {refused}"
    );
    let typed = sandbox
        .store
        .admit_person_claim(
            sandbox.agent,
            &PersonClaimInput {
                person_id: id(&source)?,
                kind: PersonClaimKind::Alias,
                claim_key: "alias|group-c|甲的新昵称".into(),
                payload: json!({ "alias": "甲的新昵称" }),
                provenance: Provenance {
                    source: ClaimSource::ModelInference {
                        model: "subject-self".into(),
                        revision: None,
                    },
                    evidence_ref: None,
                    observed_at_ms: None,
                },
                confidence: Confidence::inferred(None),
                state: PersonClaimState::Active,
                scope: ClaimScope {
                    kind: ClaimScopeKind::Conversation,
                    reference: Some("group-c".into()),
                },
                slot_id: None,
            },
        )
        .err()
        .context("a merged person takes no new fact")?;
    match typed {
        ShenkoError::Protocol(error) => ensure!(
            error.code == "contacts_person_merged",
            "the store refuses with the typed code: {error:?}"
        ),
        other => bail!("expected a typed protocol error, got {other:?}"),
    }

    // Replaying the same merge returns the original event and does not fork
    // the history.
    let replay = sandbox
        .ok(&json!({
            "op": "merge",
            "source_person_id": source,
            "target_person_id": target,
            "reason": "同一个人"
        }))
        .await?;
    ensure!(
        replay["event"]["event_id"] == event["event_id"],
        "the replay returns the original merge event: {replay}"
    );
    ensure!(
        sandbox
            .store
            .person_identity_events(sandbox.agent, id(&source)?)?
            .len()
            == 1,
        "the replay does not append a second merge event"
    );

    println!(
        "RECEIPT:{}",
        serde_json::to_string(&json!({
            "consumer": "person-directory-merge-provenance",
            "source_person_id": source,
            "target_person_id": target,
            "event_id": event["event_id"],
            "moved_slot_ids": moved,
            "alias_revisions": alias_history.iter().map(|c| c.revision).collect::<Vec<_>>(),
            "merged_from": view["merged_from"],
        }))?
    );
    sandbox.close().await
}

#[tokio::test(flavor = "current_thread")]
async fn a_split_returns_slots_and_keeps_each_side_origin_traceable() -> Result<()> {
    let sandbox = Sandbox::open("split").await?;
    let (source, source_profile_slot) = create(&sandbox, "甲").await?;
    let (target, _target_profile_slot) = create(&sandbox, "乙").await?;
    let source_alias = record(
        &sandbox,
        &source,
        json!({ "what": "alias", "alias": "甲", "scope_ref": "group-a" }),
    )
    .await?;
    let source_account = record(
        &sandbox,
        &source,
        json!({
            "what": "account",
            "provider": "napcat",
            "account": "bot-1",
            "tenant": "",
            "platform_user_id": "10001"
        }),
    )
    .await?;

    sandbox
        .ok(&json!({
            "op": "merge",
            "source_person_id": source,
            "target_person_id": target,
            "reason": "看起来是同一个人"
        }))
        .await?;

    // Return only the profile and the alias: the account stays with the
    // target, so the split is partial and both sides keep a traceable origin.
    let split = sandbox
        .ok(&json!({
            "op": "split",
            "source_person_id": source,
            "target_person_id": target,
            "slot_ids": [source_profile_slot, source_alias],
            "reason": "错误合并"
        }))
        .await?;
    let event = &split["event"];
    ensure!(
        event["kind"] == json!("split")
            && event["source_person_id"] == json!(source)
            && event["target_person_id"] == json!(target),
        "the split event names both sides: {split}"
    );
    let returned = event["returned_slot_ids"]
        .as_array()
        .context("the split event lists the returned slots")?;
    ensure!(
        returned.contains(&json!(source_profile_slot))
            && returned.contains(&json!(source_alias))
            && !returned.contains(&json!(source_account)),
        "the split returns exactly the named slots: {split}"
    );

    // The returned person is an independent identity again.
    let by_source = sandbox
        .ok(&json!({ "op": "lookup", "person_id": source }))
        .await?;
    let source_view = &persons(&by_source)?[0];
    ensure!(
        source_view["person_id"] == json!(source),
        "the split restores the original person id: {by_source}"
    );
    ensure!(
        claim_count(source_view, "profile")? == 1
            && claim_count(source_view, "alias")? == 1
            && claim_count(source_view, "platform_account")? == 0,
        "the returned person holds exactly the returned slots: {source_view}"
    );
    let by_target = sandbox
        .ok(&json!({ "op": "lookup", "person_id": target }))
        .await?;
    let target_view = &persons(&by_target)?[0];
    ensure!(
        claim_count(target_view, "alias")? == 0
            && claim_count(target_view, "platform_account")? == 1,
        "the target keeps only what was not returned: {target_view}"
    );
    ensure!(
        target_view["merged_from"]
            .as_array()
            .is_some_and(|merged_from| merged_from.contains(&json!(source))),
        "the target still names the origin of the slot it kept: {target_view}"
    );

    // Both sides' origin stays traceable in the append-only identity events.
    let source_events = sandbox
        .store
        .person_identity_events(sandbox.agent, id(&source)?)?;
    let target_events = sandbox
        .store
        .person_identity_events(sandbox.agent, id(&target)?)?;
    ensure!(
        source_events.len() == 2 && target_events.len() == 2,
        "both sides read the merge and the split: {source_events:?} / {target_events:?}"
    );
    ensure!(
        source_events[0].kind == PersonIdentityEventKind::Merged
            && source_events[1].kind == PersonIdentityEventKind::Split
            && source_events[1].reason.as_deref() == Some("错误合并"),
        "the merge stays on the record after the split: {source_events:?}"
    );
    ensure!(
        source_events
            .iter()
            .chain(target_events.iter())
            .all(|event| event.agent_id == sandbox.agent),
        "every read-back event keeps its durable agent attribution: {source_events:?}"
    );
    ensure!(
        source_events[1].returned_slot_ids.len() == 2 && source_events[1].moved_slot_ids.is_empty(),
        "the split event names the returned slots only: {:?}",
        source_events[1]
    );

    // The returned slots still carry their original attribution and history.
    let source_id = id(&source)?;
    for slot in [&source_profile_slot, &source_alias] {
        let history = sandbox
            .store
            .person_slot_history(sandbox.agent, id(slot)?)?;
        ensure!(
            !history.is_empty() && history.iter().all(|claim| claim.person_id == source_id),
            "slot {slot} keeps its original attribution after the split: {history:?}"
        );
    }

    let split_slots = |slots: Value| {
        json!({
            "op": "split", "source_person_id": source, "target_person_id": target,
            "slot_ids": slots, "reason": "错误合并"
        })
    };
    let mixed = sandbox
        .failed(&split_slots(json!([source_alias, source_account])))
        .await?;
    ensure!(mixed["error"]["code"] == "contacts_slot_not_owned_by_target");
    let other = sandbox.ok(&split_slots(json!([source_account]))).await?;
    ensure!(other["event"]["event_id"] != event["event_id"]);
    let replay = sandbox
        .ok(&split_slots(json!([source_alias, source_profile_slot])))
        .await?;
    ensure!(
        replay["event"] == *event,
        "the older exact split is replayed after a disjoint split"
    );
    let subset = sandbox.failed(&split_slots(json!([source_alias]))).await?;
    ensure!(subset["error"]["code"] == "contacts_slot_not_owned_by_target");
    ensure!(
        sandbox
            .store
            .person_identity_events(sandbox.agent, id(&source)?)?
            .len()
            == 3
    );

    // The restored person accepts new facts again.
    let after = record(
        &sandbox,
        &source,
        json!({ "what": "relationship", "relation": "朋友", "note": "拆分后重新认识" }),
    )
    .await?;
    ensure!(!after.is_empty(), "the restored person takes new facts");

    println!(
        "RECEIPT:{}",
        serde_json::to_string(&json!({
            "consumer": "person-directory-split-provenance",
            "source_person_id": source,
            "target_person_id": target,
            "returned_slot_ids": returned,
            "events": source_events
                .iter()
                .map(|event| json!({"kind": event.kind, "event_id": event.event_id}))
                .collect::<Vec<_>>(),
            "target_merged_from": target_view["merged_from"],
        }))?
    );
    sandbox.close().await
}

#[tokio::test(flavor = "current_thread")]
async fn admin_facts_are_owner_only_and_read_only_on_the_native_surface() -> Result<()> {
    let sandbox = Sandbox::open("admin").await?;
    let (person, _profile_slot) = create(&sandbox, "甲").await?;

    // Nothing is granted by default, and ordinary conversation stays open.
    let before = sandbox
        .ok(&json!({ "op": "admin_status", "person_id": person }))
        .await?;
    ensure!(
        before["admin"] == json!(null) && before["op"] == json!("admin_status"),
        "a person without an owner decision has no admin fact: {before}"
    );

    // Familiarity, a platform role and a voiceprint match never derive admin.
    record(
        &sandbox,
        &person,
        json!({ "what": "relationship", "relation": "老朋友", "note": "认识很久" }),
    )
    .await?;
    record(
        &sandbox,
        &person,
        json!({
            "what": "speaker",
            "speaker": "rank-1",
            "person_id": person,
            "confidence": 0.99,
            "source": "voiceprint-v1",
            "corrected": false,
            "recording_scope": "rec-2026-12-05"
        }),
    )
    .await?;
    let derived = sandbox
        .ok(&json!({ "op": "admin_status", "person_id": person }))
        .await?;
    ensure!(
        derived["admin"] == json!(null),
        "an inferred relationship or speaker match grants nothing: {derived}"
    );

    // No native op can grant admin: an unknown op and an unknown claim kind
    // are both refused before anything is armed.
    let unknown_op = sandbox
        .refused(&json!({
            "op": "admin_grant",
            "person_id": person,
            "granted_by": "subject-self"
        }))
        .await?;
    ensure!(
        unknown_op == "handler_failed",
        "an unknown op is refused: {unknown_op}"
    );
    let unknown_kind = sandbox
        .refused(&json!({
            "op": "record",
            "person_id": person,
            "what": { "what": "admin_grant", "granted": true, "granted_by": "subject-self" }
        }))
        .await?;
    ensure!(
        unknown_kind == "handler_failed",
        "an admin-shaped claim kind is refused: {unknown_kind}"
    );
    // Extra admin-shaped fields on an ordinary claim are not honoured either:
    // whether the handler refuses them or ignores them, nothing is granted.
    sandbox
        .settle(&json!({
            "op": "record",
            "what": {
                "what": "create",
                "display_name": "夹带",
                "admin": true,
                "granted_by": "subject-self"
            }
        }))
        .await?;
    ensure!(
        sandbox.store.list_admin_facts(sandbox.agent)?.is_empty(),
        "no native op wrote an admin fact"
    );

    // The store itself refuses an admin fact without an explicit human actor.
    for actor in ["", "   "] {
        let error = sandbox
            .store
            .set_admin_fact(
                sandbox.agent,
                &AdminFactInput {
                    subject_kind: AdminSubjectKind::Person,
                    subject_key: person.clone(),
                    granted: true,
                    granted_by: actor.into(),
                    reason: None,
                },
            )
            .err()
            .context("an admin fact needs a human actor")?;
        match error {
            ShenkoError::Protocol(error) => ensure!(
                error.code == "contacts_invalid_input",
                "the refusal is typed: {error:?}"
            ),
            other => bail!("expected a typed protocol error, got {other:?}"),
        }
    }
    ensure!(
        sandbox.store.list_admin_facts(sandbox.agent)?.is_empty(),
        "a refused admin fact leaves nothing behind"
    );

    // The owner's local path writes it, and the native surface only reads it.
    let granted = sandbox.store.set_admin_fact(
        sandbox.agent,
        &AdminFactInput {
            subject_kind: AdminSubjectKind::Person,
            subject_key: person.clone(),
            granted: true,
            granted_by: "owner-local-cli".into(),
            reason: Some("owner decision".into()),
        },
    )?;
    let read = sandbox
        .ok(&json!({ "op": "admin_status", "person_id": person }))
        .await?;
    ensure!(
        read["admin"]["granted"] == json!(true)
            && read["admin"]["granted_by"] == json!("owner-local-cli")
            && read["admin"]["reason"] == json!("owner decision"),
        "the native read reports the owner's fact unchanged: {read}"
    );
    // The same decision again is an idempotent no-op.
    let again = sandbox.store.set_admin_fact(
        sandbox.agent,
        &AdminFactInput {
            subject_kind: AdminSubjectKind::Person,
            subject_key: person.clone(),
            granted: true,
            granted_by: "owner-local-cli".into(),
            reason: Some("owner decision".into()),
        },
    )?;
    ensure!(
        again.commit_seq == granted.commit_seq,
        "repeating the same owner decision commits nothing new: {again:?}"
    );
    // An account without a decision has no admin fact either.
    let account = sandbox
        .ok(&json!({
            "op": "admin_status",
            "platform_account": {
                "provider": "napcat", "account": "bot-1", "tenant": "", "platform_user_id": "10001"
            }
        }))
        .await?;
    ensure!(
        account["admin"] == json!(null),
        "an account without an owner decision is not an admin: {account}"
    );
    // The native read never revokes the owner's fact.
    let after_reads = sandbox.store.list_admin_facts(sandbox.agent)?;
    ensure!(
        after_reads.len() == 1 && after_reads[0].granted,
        "reading admin status changes nothing: {after_reads:?}"
    );

    println!(
        "RECEIPT:{}",
        serde_json::to_string(&json!({
            "consumer": "person-directory-owner-only-admin",
            "person_id": person,
            "refused_unknown_op": unknown_op,
            "refused_unknown_kind": unknown_kind,
            "admin_facts_after_native_ops": 0,
            "owner_granted_by": granted.granted_by,
            "native_read": read["admin"],
        }))?
    );
    sandbox.close().await
}

#[test]
fn shared_profile_receipts_survive_reopen_catalog_update_merge_and_split() -> Result<()> {
    use shenko_exec_host::LifeIdentityAdapter;
    let agent = EntityId::new();
    let shared = global_slot_id(agent, PersonClaimKind::Profile, "profile");
    let root = std::env::temp_dir().join(format!("shenko-old-profiles-{agent}"));
    std::fs::create_dir_all(&root)?;
    let open = || Store::open(root.join("store.db"), root.join("cas"));
    let entry = |slug: &str, name: &str| -> Result<LifePersonEntry> {
        Ok(serde_json::from_value(
            json!({"life_person_id": slug, "display_name": name}),
        )?)
    };
    let first = entry("old-a", "甲")?;
    let second = entry("old-b", "乙")?;
    // The old default was an explicit, agent-wide slot in the persisted claim.
    // Supply that address through real admission so receipts and ledger commits
    // have the exact storage shape produced by the historical writer.
    let physical = |e: &LifePersonEntry| PersonClaimInput {
        person_id: life_person_id(&e.life_person_id),
        kind: PersonClaimKind::Profile,
        claim_key: "profile".into(),
        payload: json!({"display_name": e.display_name, "life_person_id": e.life_person_id}),
        provenance: Provenance {
            source: ClaimSource::LifeAdapter {
                life_person_id: Some(e.life_person_id.clone()),
                model_revision: None,
            },
            evidence_ref: None,
            observed_at_ms: None,
        },
        confidence: Confidence::unknown(),
        state: PersonClaimState::Active,
        scope: ClaimScope {
            kind: ClaimScopeKind::Catalog,
            reference: None,
        },
        slot_id: Some(shared),
    };
    let old = open()?;
    let a0 = old.admit_person_claim(agent, &physical(&first))?;
    let b0 = old.admit_person_claim(agent, &physical(&second))?;
    let first = entry("old-a", "甲二")?;
    let a1 = old.admit_person_claim(agent, &physical(&first))?;
    ensure!([a0.revision, b0.revision, a1.revision] == [1, 2, 3]);
    let raw = old.person_slot_history(agent, shared)?;
    ensure!(
        raw.iter().map(|r| r.claim_id).collect::<Vec<_>>()
            == [a0.claim_id, b0.claim_id, a1.claim_id]
    );
    drop(old);

    let store = Arc::new(open()?);
    let a = a1.person_id;
    let b = b0.person_id;
    let sa = person_slot_id(agent, PersonClaimKind::Profile, a, "profile");
    let sb = person_slot_id(agent, PersonClaimKind::Profile, b, "profile");
    for (id, slot, expected) in [(a, sa, &a1), (b, sb, &b0)] {
        let view = store
            .person_view(agent, id)?
            .context("historical profile")?;
        ensure!(view.person_id == id && view.claims.len() == 1);
        ensure!(view.claims[0].slot_id == slot && view.claims[0].claim_id == expected.claim_id);
    }
    let mut replay_input = physical(&second);
    replay_input.slot_id = None;
    let replay = store.admit_person_claim(agent, &replay_input)?;
    ensure!(
        replay.replayed
            && replay.claim_id == b0.claim_id
            && replay.slot_id == shared
            && replay.revision == b0.revision
            && replay.commit_ref == b0.commit_ref
    );
    ensure!(store.persons(agent, 10)?.len() == 2);
    let foreign = EntityId::new();
    ensure!(
        store.persons(foreign, 10)?.is_empty()
            && store.person_slot_history(foreign, shared)?.is_empty()
    );

    let adapter = LifeIdentityAdapter::new(Arc::clone(&store));
    let update = entry("old-a", "甲三")?;
    let imported = adapter.import_people(agent, &[update, second])?;
    ensure!(
        imported.skipped.is_empty()
            && imported.persons_updated == 1
            && imported.persons_created == 0
    );
    let a_history = store.person_slot_history(agent, sa)?;
    ensure!(a_history.iter().map(|r| r.revision).collect::<Vec<_>>() == [1, 3, 4]);
    ensure!(a_history.iter().all(|r| r.person_id == a) && a_history[2].slot_id == sa);
    ensure!(store.person_slot_history(agent, sb)? == vec![raw[1].clone()]);

    let provenance = replay_input.provenance;
    let merged = store.merge_persons(agent, a, b, None, provenance.clone())?;
    ensure!(merged.moved_slot_ids.contains(&sa) && !merged.moved_slot_ids.contains(&sb));
    ensure!(store.resolve_person(agent, a)? == b);
    let split = store.split_persons(agent, b, a, &[shared], None, provenance.clone())?;
    ensure!(split.returned_slot_ids == [sa] && store.resolve_person(agent, a)? == a);
    let replay = store.split_persons(agent, b, a, &[sa], None, provenance)?;
    ensure!(replay == split && store.person_identity_events(agent, a)?.len() == 2);
    drop(adapter);
    drop(store);
    let reopened = open()?;
    ensure!(reopened.person_slot_history(agent, shared)? == raw);
    ensure!(reopened.person_slot_history(agent, sa)? == a_history);
    ensure!(reopened.resolve_person(agent, a)? == a && reopened.resolve_person(agent, b)? == b);
    Ok(())
}
