//! Real served-model selection and execution for the memory.query rubric.
//!
//! Requires SHENKO_LOCAL_MODEL_URL, SHENKO_LOCAL_MODEL and a persistent
//! SHENKO_PLUGIN_MODEL_EVIDENCE_ROOT. It skips when those are absent. The test
//! uses the product prompt, parser, native child dispatcher, MemoryHandler and
//! Store; it does not fabricate a model result or a successful tool execution.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use shenko_broker::local_provider::LocalModelProvider;
use shenko_broker::request::{InferenceMessage, InferencePayload, InferencePriority, InferenceRequest};
use shenko_exec_host::MemoryHandler;
use shenko_identity::{DefaultIdentityPolicy, IdentityService};
use shenko_kernel::Supervisor;
use shenko_kernel::plugin_model_eval::evaluate_plugin_model;
use shenko_kernel::task::NativeTaskHandler;
use shenko_store::Store;
use shenko_subject::output::parse_output;
use shenko_subject::{canonical_system_prompt, NativeChildPlugin, NativeChildService, NativeTaskHandlerPlugin};
use shenko_types::commit::CommitRef;
use shenko_types::ids::*;
use shenko_types::inbox::{InboxEvent, InboxEventKind};
use shenko_types::object::{Digest, ObjectRef, SchemaRef};
use shenko_types::output::{OutputAction, ParsedOutput};
use shenko_types::plugin_runtime::{PluginModelCaseObservation, PluginModelExpectation, PluginModelRubric};
use shenko_types::store::RawInboxEvent;
use shenko_types::subject::*;
use shenko_types::task::*;
use tokio::sync::oneshot;

struct Sandbox {
    store: Arc<Store>,
    agent: EntityId,
    native: Arc<NativeChildService>,
    implementation: ImplementationRef,
    _supervisor: Supervisor,
}

impl Sandbox {
    async fn open(root: &std::path::Path) -> Result<Self> {
        let store = Arc::new(Store::open(root.join("store.db"), root.join("cas"))?);
        let agent = initialize(&store)?;
        let handler: Arc<dyn NativeTaskHandler> = Arc::new(MemoryHandler::new(Arc::clone(&store)));
        let descriptor = handler.descriptor()?;
        let supervisor = Supervisor::new(RuntimeGeneration::new("plugin-model-behavior"));
        supervisor.spawn(NativeChildPlugin, (Arc::clone(&store), RuntimeGeneration::new("plugin-model-behavior"))).await?;
        let native = supervisor.context().try_service::<NativeChildService>()?;
        supervisor.spawn(NativeTaskHandlerPlugin, handler).await?;
        store.start_subject_dispatcher()?;
        native.recover()?;
        Ok(Self { store, agent, native, implementation: descriptor.implementation_ref, _supervisor: supervisor })
    }

    async fn call(&self, input: &Value) -> Result<TaskResult> {
        let task = admit_memory_task(&self.store, self.agent, self.implementation.clone(), input)?;
        drive_until(&self.native, &self.store, task).await?;
        self.store.native_task_result(task)?.context("memory query produced no durable result")
    }
}

fn initialize(store: &Store) -> Result<EntityId> {
    let agent = EntityId::new();
    let genesis_id = EntityId::new();
    let first_id = EntityId::new();
    let ledger_id = store.ledger.ledger_id();
    let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
    let object = store.cas.seal_object(b"plugin model behavior fixture", "text/plain", "fixture", "raw", 1)?.object;
    let genesis = SubjectGenesis {
        genesis_id, subject_id: agent, bootstrap_id: EntityId::new(), launch_id: EntityId::new(),
        seed_manifest_ref: object.clone(), initial_profile_ref: object.clone(),
        home_manifest_ref: object.clone(), bootstrap_event_ref: object.clone(), created_commit: precommit,
    };
    let head = SubjectBranchHead {
        branch_origin: None, agent_id: agent, branch_id: BranchId::new(), subject_root_task_id: EntityId::new(),
        controller_epoch: ControllerEpoch(1), software_generation: RuntimeGeneration::new("plugin-model-behavior"),
        genesis_ref: GenesisRef { ledger_id, genesis_id }, committed_step_no: 0, committed_step_id: None,
        committed_at: precommit, next_step_id: first_id, mode: SubjectMode::Active, mode_reason_ref: None,
        record_revision: RecordRevision(0),
    };
    let first = SubjectStep {
        step_id: first_id, branch_id: head.branch_id.clone(), step_no: 1, expected_parent_commit: precommit,
        controller_epoch: head.controller_epoch, software_generation: head.software_generation.clone(),
        state: SubjectStepState::Planned, input_plan_ref: None, context_revision: None, active_request_id: None,
        active_attempt_id: None, model_result_ref: None, model_outcome_ref: None, decision_ref: None,
        commit_ref: None, retry_reason_ref: None, record_revision: RecordRevision(0), created_by_step_id: None,
    };
    let root = TaskRecord::subject_root(head.subject_root_task_id, agent, object, precommit);
    store.initialize_genesis(&genesis, &head, &first, &root)?;
    Ok(agent)
}

fn admit_memory_task(store: &Store, agent: EntityId, implementation: ImplementationRef, input: &Value) -> Result<EntityId> {
    let task_id = EntityId::new();
    let input_ref = store.cas.seal_object(&serde_json::to_vec(input)?, "application/json", "fixture", "memory-query-input", 1)?.object;
    let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
    let (_, planned) = store.load_subject(agent)?;
    let task = TaskRecord {
        record_schema_version: 1, task_id, task_revision: TaskRevision(0), record_revision: RecordRevision(0),
        agent_id: agent, conversation_id: agent,
        owner: TaskOwner::Task { id: store.load_subject(agent)?.0.subject_root_task_id },
        background: false, kind: "memory.query".into(), definition_version: 1, implementation_ref: implementation,
        input_ref, state: TaskState::Pending { checkpoint_ref: None }, abort_request: None,
        memos: serde_json::Map::from_iter([
            ("intent_id".into(), json!(task_id)),
            (shenko_store::child::NATIVE_INPUT.into(), json!("object")),
        ]),
        residual_case_ids: vec![], created_by_step_id: Some(planned.step_id), dispatch_eligibility: DispatchEligibility::Ready,
        no_progress_crashes: 0, first_run_at: None, terminal_at: None, created_commit: zero, updated_commit: zero,
    };
    let event = InboxEvent {
        event_id: EntityId::new(), kind: InboxEventKind::ArtifactChanged, created_at: chrono::Utc::now(),
        source: "plugin-model-behavior".into(), payload: json!({ "task_id": task_id }),
    };
    let raw = RawInboxEvent {
        event_id: event.event_id, agent_id: agent, source: event.source.clone(), kind: "artifact_changed".into(),
        payload_json: serde_json::to_string(&event)?, received_at_ms: event.created_at.timestamp_millis(),
    };
    ensure!(store.admit_native_task(&task, &raw)?.is_none(), "fresh memory query admission");
    Ok(task_id)
}

async fn drive_until(service: &Arc<NativeChildService>, store: &Arc<Store>, task: EntityId) -> Result<()> {
    let started = Instant::now();
    loop {
        if store.native_task_result(task)?.is_some() { return Ok(()); }
        if started.elapsed() > Duration::from_secs(60) { anyhow::bail!("memory query did not settle"); }
        let mut pass = Box::pin(service.run_once());
        match tokio::time::timeout(Duration::from_secs(30), &mut pass).await {
            Ok(Ok(_)) => {}
            Ok(Err(error)) => return Err(error),
            Err(_) => anyhow::bail!("one memory dispatch pass exceeded 30s"),
        }
        tokio::task::yield_now().await;
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct MemoryInputShape {
    op: String,
    query: Option<String>,
    entry_id: Option<EntityId>,
    limit: Option<usize>,
    #[serde(default)]
    knowledge_kinds: Vec<String>,
    #[serde(default)]
    scopes: Vec<String>,
    #[serde(default)]
    include_retired: bool,
}

impl MemoryInputShape {
    fn valid(value: &Value) -> bool {
        let Ok(input) = serde_json::from_value::<Self>(value.clone()) else { return false; };
        if !(1..=50).contains(&input.limit.unwrap_or(20)) {
            return false;
        }
        for values in [&input.knowledge_kinds, &input.scopes] {
            if values.len() > 8
                || values.iter().any(|value| {
                    value.trim().is_empty() || value.len() > 64
                })
            {
                return false;
            }
        }
        match input.op.as_str() {
            "search" => input.entry_id.is_none()
                && input.query.as_ref().is_some_and(|query| {
                    !query.trim().is_empty() && query.len() <= 4096
                }),
            "read" | "lineage" => input.entry_id.is_some()
                && input.query.is_none()
                && input.limit.is_none()
                && !input.include_retired
                && input.knowledge_kinds.is_empty()
                && input.scopes.is_empty(),
            _ => false,
        }
    }
}

fn raw_object(raw: &str) -> ObjectRef {
    ObjectRef {
        digest: Digest::blake3(raw.as_bytes()), bytes: raw.len() as u64, media_type: "text/plain".into(),
        store_namespace: "plugin-model-behavior".into(), locator: "plugin-model-behavior:unretained-output".into(),
        codec: SchemaRef { name: "raw".into(), major: 1, digest: Digest::blake3(b"raw") },
    }
}

fn selected_capability(raw: &str, parsed: Option<&ParsedOutput>) -> Option<String> {
    if let Some(parsed) = parsed {
        for control in &parsed.controls {
            if let OutputAction::Delegate { definition: Some(definition), .. } = &control.action {
                return Some(definition.kind.clone());
            }
        }
    }
    raw.lines().find_map(|line| {
        let rest = line.trim_start().strip_prefix("[delegate:")?;
        Some(rest.split(':').next()?.to_string())
    })
}

fn capability_prompt(handler: &MemoryHandler) -> String {
    let mut prompt = canonical_system_prompt(&shenko_channel_napcat::qq_test_registry());
    prompt.push_str("\n\nInstalled native capability index:\n");
    for declaration in handler.capabilities() {
        prompt.push_str(&format!("- {}@{}: {}\n  {}\n", declaration.capability_id, declaration.version, declaration.description, declaration.usage.clone().unwrap_or_default()));
        if let Some(usability) = handler.capability_usability(&declaration.capability_id) {
            prompt.push_str(&format!("  applies: {}\n  does not apply: {}\n  limits: {}\n  recovery: {}\n",
                usability.applies_when.join("; "), usability.does_not_apply_when.join("; "),
                usability.limitations.join("; "), usability.recovery.unwrap_or_default()));
        }
    }
    for index in 0..64 {
        prompt.push_str(&format!("- distractor.read.{index}@1: unrelated retained-record reader\n  [delegate:distractor.read.{index}:1] {{}}\n"));
    }
    prompt
}

#[derive(Serialize)]
struct CaseEvidence {
    case_id: String,
    raw: String,
    parsed: bool,
    selected_capability_id: Option<String>,
    schema_valid: bool,
    end_to_end_success: bool,
    task_result: Option<String>,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn real_model_selects_and_executes_memory_query_from_natural_tasks() -> Result<()> {
    let (Ok(_base_url), Ok(model), Some(evidence_root)) = (
        std::env::var("SHENKO_LOCAL_MODEL_URL"),
        std::env::var("SHENKO_LOCAL_MODEL"),
        std::env::var_os("SHENKO_PLUGIN_MODEL_EVIDENCE_ROOT"),
    ) else {
        eprintln!("served model or persistent evidence root not configured; no model claim");
        return Ok(());
    };
    let evidence_root = PathBuf::from(evidence_root);
    std::fs::create_dir_all(&evidence_root)?;
    let mut rubric: PluginModelRubric = serde_json::from_slice(&std::fs::read(
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../docs/evaluation/plugin-model/memory-query-v1.json")
    )?)?;
    rubric.model_binding.provider = "local-openai-compatible".into();
    rubric.model_binding.model = model.clone();
    rubric.model_binding.revision = std::env::var("SHENKO_LOCAL_MODEL_REVISION").unwrap_or_else(|_| "served-current".into());
    let sandbox = Sandbox::open(&evidence_root).await?;
    let handler = MemoryHandler::new(Arc::clone(&sandbox.store));
    let identity = IdentityService::new(Arc::new(DefaultIdentityPolicy));
    let profile = DefaultIdentityPolicy::genesis(EntityId::new(), Some("小满"));
    let mut system_prompt = capability_prompt(&handler);
    system_prompt.push_str("\n\n");
    system_prompt.push_str(&identity.persona_section(&profile));
    std::fs::write(evidence_root.join("system-prompt.txt"), &system_prompt)?;
    std::fs::write(evidence_root.join("rubric.json"), serde_json::to_vec_pretty(&rubric)?)?;
    let provider = LocalModelProvider::from_env()?;
    let binding = provider.binding();
    let mut observations = Vec::new();

    for case in &rubric.cases {
        let started = Instant::now();
        let (result_tx, _result_rx) = oneshot::channel();
        let request = InferenceRequest {
            request_id: EntityId::new(), agent_id: sandbox.agent, conversation_id: sandbox.agent,
            provider_binding: binding.clone(), priority: InferencePriority::Subject, epoch: ControllerEpoch(1),
            payload: InferencePayload {
                system_prompt: system_prompt.clone(),
                messages: vec![InferenceMessage::text("user", case.prompt.clone())],
                max_tokens: Some(4096), tools: Vec::new(),
                native_options: [("temperature".to_string(), json!(0)), ("top_p".to_string(), json!(1))].into_iter().collect(),
            },
            result_tx,
        };
        let response = tokio::time::timeout(Duration::from_secs(240), provider.complete(&request)).await;
        let (raw, parsed, prefill_tokens) = match response {
            Ok(Ok(response)) => {
                let answer = response.visible_answer().to_string();
                let parsed = parse_output(request.request_id, raw_object(&answer), &answer, &identity, &shenko_channel_napcat::qq_test_registry(), None).ok();
                (answer, parsed, response.usage.and_then(|usage| usage.input_tokens).unwrap_or(0))
            }
            Ok(Err(error)) => (format!("provider error: {error:#}"), None, 0),
            Err(_) => ("provider call exceeded 240s".into(), None, 0),
        };
        let selected = selected_capability(&raw, parsed.as_ref());
        let schema_valid = parsed.is_some() && selected.as_ref().is_none_or(|kind| kind != "memory.query" || parsed.as_ref().is_some_and(|parsed| {
            parsed.controls.iter().any(|control| matches!(&control.action, OutputAction::Delegate { definition: Some(definition), .. } if definition.kind == "memory.query" && MemoryInputShape::valid(&definition.input)))
        }));
        let mut end_to_end_success = false;
        let mut task_result = None;
        if let PluginModelExpectation::Use { capability_id } = &case.expectation {
            if selected.as_ref() == Some(capability_id) && schema_valid {
                let input = parsed.as_ref().and_then(|parsed| parsed.controls.iter().find_map(|control| match &control.action {
                    OutputAction::Delegate { definition: Some(definition), .. } if definition.kind == "memory.query" => Some(definition.input.clone()),
                    _ => None,
                }));
                if let Some(input) = input {
                    match sandbox.call(&input).await {
                        Ok(result) => {
                            end_to_end_success = matches!(result.outcome, TaskOutcome::Succeeded);
                            task_result = Some(format!("{result:?}"));
                        }
                        Err(error) => task_result = Some(format!("dispatch error: {error:#}")),
                    }
                }
            }
        } else {
            end_to_end_success = parsed.is_some() && selected.is_none();
        }
        let evidence = CaseEvidence {
            case_id: case.case_id.clone(), raw, parsed: parsed.is_some(), selected_capability_id: selected,
            schema_valid, end_to_end_success, task_result,
        };
        let bytes = serde_json::to_vec(&evidence)?;
        let sealed = sandbox.store.cas.seal_object(&bytes, "application/json", "plugin-model-behavior", "plugin-model-case-v1", 1)?;
        observations.push(PluginModelCaseObservation {
            case_id: case.case_id.clone(), selected_capability_id: evidence.selected_capability_id.clone(),
            schema_valid, end_to_end_success, retries: 0, model_calls: 1, prefill_tokens,
            latency_ms: started.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
            resource_cost_micros: None, evidence_ref: sealed.object,
        });
        eprintln!("CASE {} selected={:?} schema={schema_valid} e2e={end_to_end_success}", case.case_id, evidence.selected_capability_id);
    }
    let evaluation = evaluate_plugin_model(&rubric, &handler.descriptor()?.implementation(), &observations)?;
    std::fs::write(evidence_root.join("observations.json"), serde_json::to_vec_pretty(&observations)?)?;
    std::fs::write(evidence_root.join("evaluation.json"), serde_json::to_vec_pretty(&evaluation)?)?;
    eprintln!("PLUGIN_MODEL_EVALUATION:{}", serde_json::to_string(&evaluation)?);
    ensure!(observations.len() == rubric.cases.len(), "incomplete model evidence");
    Ok(())
}
