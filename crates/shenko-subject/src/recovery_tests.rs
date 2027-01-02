//! 本地 SQLite/CAS 恢复验证，不代表真实 provider 或部署验收。
use super::{SubjectLoopState, execute_step};
use crate::inbox::Inbox;
use anyhow::Context as _;
use shenko_context_policy::HistorySource;
use shenko_kernel::hooks::{
    HOOK_SCHEMA_VERSION, HookEntry, HookFailurePolicy, HookHandler, HookPayload, HookPointContract,
    HookPointId, HookRegistry, HookResult, HookSpec, STANDARD_HOOK_POINT_MAJOR,
};
use shenko_store::store::Store;
use shenko_types::error::{ErrorScope, ProtocolError, RetryStrategy, ShenkoError};
use shenko_types::{commit::CommitRef, ids::*, subject::*};
use shenko_types::{operation::OperationRecord, task::*};
use std::{path::PathBuf, sync::Arc};

#[path = "model_child_tests.rs"]
mod model_child_tests;

#[path = "obligation_tests.rs"]
mod obligation_tests;

#[path = "obligation_partition_tests.rs"]
mod obligation_partition_tests;

#[path = "request_recovery_tests.rs"]
mod request_recovery_tests;

#[path = "subject_attachment_tests.rs"]
mod subject_attachment_tests;

#[path = "s0_memory_tests.rs"]
mod s0_memory_tests;

#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn subject_write_leaves_the_runtime_timer_running() {
    use std::time::Duration;

    // 与真实 subject 一样，在 worker 上执行同步写入。若占住唯一的
    // worker，定时任务只能在 recv_timeout 超时之后运行。
    tokio::spawn(async {
        let (signal, tick) = std::sync::mpsc::channel();
        let timer = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = signal.send(());
        });
        let result = super::blocking_subject_write(|| tick.recv_timeout(Duration::from_secs(3)));
        timer.await.unwrap();
        result.expect("runtime timer starved during a synchronous subject write");
    }).await.unwrap();
}

fn fixture() -> (PathBuf, Arc<Store>, EntityId) {
    let dir = std::env::temp_dir().join(format!("shenko-recovery-{}", EntityId::new()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let agent = initialize_subject(&store);
    (dir, store, agent)
}

fn initialize_subject(store: &Store) -> EntityId {
    let agent = EntityId::new();
    let genesis_id = EntityId::new();
    let first_id = EntityId::new();
    let ledger_id = store.ledger.ledger_id();
    let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
    let object = store
        .cas
        .seal_object(b"seed", "text/plain", "test", "raw", 1)
        .unwrap()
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
        controller_epoch: ControllerEpoch(7),
        software_generation: RuntimeGeneration("fixture-generation".into()),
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
    let root_task = shenko_types::task::TaskRecord::subject_root(
        head.subject_root_task_id,
        agent,
        object,
        precommit,
    );
    store
        .initialize_genesis(&genesis, &head, &first, &root_task)
        .unwrap();
    agent
}

fn state(
    store: Arc<Store>,
    agent: EntityId,
) -> Result<SubjectLoopState, shenko_types::error::ShenkoError> {
    let ctx = cordis_core::Context::new();
    let _publication = ctx
        .provide(Arc::new(shenko_identity::IdentityService::new(Arc::new(
            shenko_identity::DefaultIdentityPolicy,
        ))))
        .unwrap();
    let (head, _) = store.load_subject(agent)?;
    let _context = ctx
        .provide(Arc::new(
            shenko_context_policy::PolicyRegistry::with_ledger(
                shenko_context_policy::WindowLedger::new(Arc::new(
                    shenko_context_policy::StoreWindowLog::new(
                        Arc::clone(&store),
                        EntityId(head.branch_id.0),
                    ),
                )),
            ),
        ))
        .unwrap();
    // Sealing a step requires a hook graph. The shared fixture mirrors the
    // production assembly: an admitted (empty) registry is installed, while
    // tests that exercise a specific graph replace it through `with_hooks`.
    SubjectLoopState::new(
        agent,
        Arc::new(Inbox::new(8)),
        store,
        ctx,
        shenko_channel_napcat::qq_test_registry(),
    )
    .map(|state| state.with_hooks(Arc::new(HookRegistry::new())))
}

#[tokio::test]
async fn real_loop_pauses_and_reopens_without_redispatch() {
    use shenko_store::runtime_boundary::SubjectQuiesceState;

    let (dir, store, agent) = fixture();
    let request_id = EntityId::new();
    store.request_subject_quiesce(agent, request_id).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    let task = tokio::spawn(super::run_subject_loop(
        state(store.clone(), agent).unwrap(),
        cancel.clone(),
    ));
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if store.subject_quiesce(request_id).unwrap().unwrap().state
                == SubjectQuiesceState::Paused
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let (paused, step) = store.load_subject(agent).unwrap();
    assert_eq!(paused.mode, SubjectMode::Paused);
    assert_eq!(step.state, SubjectStepState::Planned);
    cancel.cancel();
    task.await.unwrap().unwrap();
    drop(store);

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let recovered = state(reopened.clone(), agent).unwrap();
    assert_eq!(recovered.head.mode, SubjectMode::Paused);
    let cancel = tokio_util::sync::CancellationToken::new();
    let task = tokio::spawn(super::run_subject_loop(recovered, cancel));
    reopened.resume_subject_quiesce(agent, request_id).unwrap();
    // There is intentionally no broker in this fixture. A real admission is
    // impossible; the next S0 remains durable and reports that missing broker.
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .is_err()
    );
    let (active, next) = reopened.load_subject(agent).unwrap();
    assert_eq!(active.mode, SubjectMode::Active);
    assert_eq!(active.controller_epoch, paused.controller_epoch);
    assert_eq!(next.state, SubjectStepState::Preparing);
    assert!(next.active_request_id.is_none());
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn legacy_zero_without_a_bound_raw_input_count_is_not_observed() {
    let (dir, store, _) = fixture();
    let raw = r#"{"usage":{"completion_tokens":7}}"#;
    let result_ref = store
        .cas
        .seal_object(raw.as_bytes(), "application/json", "test", "raw", 1)
        .unwrap()
        .object;
    let outcome = SubjectModelOutcome {
        schema_version: 2,
        tool_calls: vec![],
        request_id: EntityId::new(),
        result_ref,
        stop_reason: "stop".into(),
        raw_response: raw.into(),
        usage: Some(serde_json::json!({"input_tokens": 0, "output_tokens": 7})),
    };
    let binding = shenko_broker::request::ProviderBinding::Local {
        base_url: "http://localhost".into(),
        model: "fixture".into(),
        allow_invalid_certs: false,
        serializer_revision: 1,
        default_max_tokens: 4096,
        request_timeout_ms: None,
    };
    assert_eq!(super::observed_input_tokens(&outcome, Some(&binding)), None);
    let mut streamed = outcome;
    streamed.raw_response = concat!(
        r#"{"choices":[{"delta":{"content":"你好"}}]}"#,
        "\n",
        r#"{"choices":[],"usage":{"prompt_tokens":35,"completion_tokens":7}}"#,
        "\n[DONE]"
    )
    .into();
    assert_eq!(
        super::observed_input_tokens(&streamed, Some(&binding)),
        None
    );
    streamed.usage = Some(serde_json::json!({"input_tokens":35,"output_tokens":7}));
    assert_eq!(
        super::observed_input_tokens(&streamed, Some(&binding)),
        Some(35)
    );
    let mut profile = shenko_broker::local_provider::LocalModelProvider::new(
        "http://localhost".into(), "fixture".into(),
    ).profile().clone();
    assert_eq!(super::observed_input_tokens(&streamed, Some(&profile.binding())), Some(35));
    profile.usage.input_tokens_path = Some("usage.other".into());
    assert_eq!(super::observed_input_tokens(&streamed, Some(&profile.binding())), None);
    // Per-choice nested usage: the broker's stream normalization reads it
    // from the choice object, so the projection mirrors the same read and
    // the sealed frames substantiate the normalized count.
    profile.usage.input_tokens_path = Some("usage.prompt_tokens".into());
    streamed.raw_response = concat!(
        r#"{"choices":[{"delta":{"content":"你好"}}]}"#,
        "\n",
        r#"{"choices":[{"usage":{"prompt_tokens":35,"completion_tokens":7}}]}"#,
        "\n[DONE]"
    )
    .into();
    streamed.usage = Some(serde_json::json!({"input_tokens":35,"output_tokens":7}));
    assert_eq!(
        super::observed_input_tokens(&streamed, Some(&profile.binding())),
        Some(35)
    );
    // A normalized count the sealed frames cannot substantiate stays unknown.
    streamed.usage = Some(serde_json::json!({"input_tokens":36,"output_tokens":7}));
    assert_eq!(
        super::observed_input_tokens(&streamed, Some(&profile.binding())),
        None
    );
    // An unmapped counter mirrors the broker's standard-field fallback: the
    // standard prompt_tokens of a present usage object still substantiates
    // the normalized count, from either the choice object or the frame; a
    // count the frames cannot substantiate stays unknown.
    profile.usage.input_tokens_path = None;
    streamed.usage = Some(serde_json::json!({"input_tokens":35,"output_tokens":7}));
    assert_eq!(
        super::observed_input_tokens(&streamed, Some(&profile.binding())),
        Some(35)
    );
    streamed.raw_response = concat!(
        r#"{"choices":[{"delta":{"content":"你好"}}]}"#,
        "\n",
        r#"{"usage":{"prompt_tokens":35,"completion_tokens":7}}"#,
        "\n[DONE]"
    )
    .into();
    assert_eq!(
        super::observed_input_tokens(&streamed, Some(&profile.binding())),
        Some(35)
    );
    streamed.usage = Some(serde_json::json!({"input_tokens":36,"output_tokens":7}));
    assert_eq!(
        super::observed_input_tokens(&streamed, Some(&profile.binding())),
        None
    );
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn anthropic_observed_input_tokens_substantiates_blocking_and_streamed_usage() {
    use shenko_broker::compat::{AnthropicMessagesCompat, StreamAccumulator};
    use shenko_broker::provider::AnthropicProvider;
    use shenko_broker::stream::{BoundedStreamPublisher, SseFrame, StreamIdentity};

    let (dir, store, _) = fixture();
    let provider = AnthropicProvider::with_endpoint(
        "offline-anthropic-key".into(),
        "https://api.anthropic.com".into(),
        "claude-opus-5-5",
    );
    let historical_binding = provider.binding();
    let profile_provider = AnthropicProvider::with_endpoint(
        "offline-anthropic-key".into(),
        "https://api.anthropic.com".into(),
        "claude-opus-5-5",
    )
    .with_compat(AnthropicMessagesCompat::default());
    let profile_binding = profile_provider.binding();
    let compat = profile_provider.profile().resolved_compat();

    let make_outcome = |raw: String, usage: Option<serde_json::Value>| {
        let result_ref = store
            .cas
            .seal_object(raw.as_bytes(), "application/json", "test", "raw", 1)
            .unwrap()
            .object;
        SubjectModelOutcome {
            schema_version: 2,
            tool_calls: vec![],
            request_id: EntityId::new(),
            result_ref,
            stop_reason: "end_turn".into(),
            raw_response: raw,
            usage,
        }
    };

    // 1. Non-streaming single JSON response (with and without cache counters).
    let blocking_plain = make_outcome(
        r#"{"id":"msg_1","type":"message","usage":{"input_tokens":42,"output_tokens":9}}"#.into(),
        Some(serde_json::json!({"input_tokens": 42, "output_tokens": 9})),
    );
    assert_eq!(
        super::observed_input_tokens(&blocking_plain, Some(&historical_binding)),
        Some(42)
    );
    assert_eq!(
        super::observed_input_tokens(&blocking_plain, Some(&profile_binding)),
        Some(42)
    );

    let blocking_cached = make_outcome(
        r#"{"id":"msg_2","type":"message","usage":{"input_tokens":100,"cache_read_input_tokens":400,"cache_creation_input_tokens":50,"output_tokens":12}}"#.into(),
        Some(serde_json::json!({
            "input_tokens": 100,
            "output_tokens": 12,
            "cache_read_tokens": 400,
            "cache_write_tokens": 50
        })),
    );
    assert_eq!(
        super::observed_input_tokens(&blocking_cached, Some(&historical_binding)),
        Some(550)
    );
    assert_eq!(
        super::observed_input_tokens(&blocking_cached, Some(&profile_binding)),
        Some(550)
    );

    // 2. Streamed multi-frame Anthropic response produced via real broker StreamAccumulator:
    //    `message_start` carries input + cache counters, `message_delta` carries output only.
    let run_stream = |frames: &[(&str, &str)]| {
        let mut acc = StreamAccumulator::for_profile(profile_provider.profile(), &compat);
        let pub_sink = BoundedStreamPublisher::new(
            EntityId::new(),
            StreamIdentity::default(),
            None,
            None,
        );
        for (idx, (event, data)) in frames.iter().enumerate() {
            let frame = SseFrame {
                event: Some((*event).to_string()),
                data: (*data).to_string(),
            };
            acc.push_frame(&frame, &pub_sink, idx as i64).unwrap();
        }
        let finished = acc.finish(Vec::new());
        let usage = finished
            .response
            .usage
            .as_ref()
            .map(serde_json::to_value)
            .transpose()
            .unwrap();
        make_outcome(finished.response.raw_response, usage)
    };

    let streamed_start_cached = run_stream(&[
        (
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_s1","usage":{"input_tokens":100,"cache_read_input_tokens":400,"cache_creation_input_tokens":50,"output_tokens":1}}}"#,
        ),
        (
            "content_block_delta",
            r#"{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hi"}}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":20}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    assert_eq!(
        super::observed_input_tokens(&streamed_start_cached, Some(&historical_binding)),
        Some(550)
    );
    assert_eq!(
        super::observed_input_tokens(&streamed_start_cached, Some(&profile_binding)),
        Some(550)
    );

    // 3. Streamed multi-frame where `message_delta` updates `input_tokens` and
    //    adds `cache_creation_input_tokens` while retaining `cache_read_input_tokens`
    //    from `message_start`.
    let streamed_merged = run_stream(&[
        (
            "message_start",
            r#"{"type":"message_start","message":{"id":"msg_s2","usage":{"input_tokens":80,"cache_read_input_tokens":300,"output_tokens":1}}}"#,
        ),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"input_tokens":120,"cache_creation_input_tokens":40,"output_tokens":15}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ]);
    assert_eq!(
        super::observed_input_tokens(&streamed_merged, Some(&historical_binding)),
        Some(460)
    );
    assert_eq!(
        super::observed_input_tokens(&streamed_merged, Some(&profile_binding)),
        Some(460)
    );

    // Historical `data:`-prefixed SSE frame format is also accepted.
    let mut sse_prefixed = streamed_merged.clone();
    sse_prefixed.raw_response = streamed_merged
        .raw_response
        .lines()
        .map(|line| format!("data: {line}"))
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(
        super::observed_input_tokens(&sse_prefixed, Some(&historical_binding)),
        Some(460)
    );

    // 4. Fail-closed boundaries: mismatched or fabricated counters must stay unknown.
    let mut bad_input = streamed_merged.clone();
    bad_input.usage = Some(serde_json::json!({
        "input_tokens": 80,
        "output_tokens": 15,
        "cache_read_tokens": 300,
        "cache_write_tokens": 40
    }));
    assert_eq!(
        super::observed_input_tokens(&bad_input, Some(&historical_binding)),
        None
    );

    let mut bad_cache = streamed_merged.clone();
    bad_cache.usage = Some(serde_json::json!({
        "input_tokens": 120,
        "output_tokens": 15,
        "cache_read_tokens": 301,
        "cache_write_tokens": 40
    }));
    assert_eq!(
        super::observed_input_tokens(&bad_cache, Some(&historical_binding)),
        None
    );

    let missing_input = make_outcome(
        concat!(
            r#"{"type":"message_start","message":{"id":"msg_s3","usage":{"output_tokens":1}}}"#,
            "\n",
            r#"{"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":15}}"#,
        )
        .into(),
        Some(serde_json::json!({"input_tokens": 0, "output_tokens": 15})),
    );
    assert_eq!(
        super::observed_input_tokens(&missing_input, Some(&historical_binding)),
        None
    );

    // Declared profile counter paths govern `ProviderBinding::Profile`:
    // mismatched or undeclared counters cannot substantiate normalized values.
    let mut wrong_input_path = profile_provider.profile().clone();
    wrong_input_path.usage.input_tokens_path = Some("usage.other".into());
    assert_eq!(
        super::observed_input_tokens(&streamed_merged, Some(&wrong_input_path.binding())),
        None
    );

    let mut undeclared_cache_read = profile_provider.profile().clone();
    undeclared_cache_read.usage.cache_read_tokens_path = None;
    assert_eq!(
        super::observed_input_tokens(&streamed_merged, Some(&undeclared_cache_read.binding())),
        None
    );

    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn reopening_awaiting_model_keeps_original_request_blocked() {
    let (dir, store, agent) = fixture();
    let (head, mut step) = store.load_subject(agent).unwrap();
    step.state = SubjectStepState::Preparing;
    let ledger = shenko_context_policy::WindowLedger::new(Arc::new(
        shenko_context_policy::StoreWindowLog::new(store.clone(), EntityId(head.branch_id.0)),
    ));
    let profile = shenko_types::object::Digest::blake3(b"unknown-request-fixture");
    ledger.rebind_model(1, &profile.0).unwrap();
    let window = ledger.current().unwrap();
    let scope_id = EntityId(head.branch_id.0);
    store.stage_subject_inputs(&head, &step, &[]).unwrap();
    let plan = serde_json::json!({
        "schema_version":12, "step_id":step.step_id, "step_no":step.step_no, "provider_selection":{"schema_version":1,"binding":null,"model":null,"profile_id":null,"profile_revision":null,"credential_fingerprint":null,"resource_domain_id":null,"serializer_revision":null}, "request_id":"00000000-0000-0000-0000-000000000000",
        "events":[], "semantic_wait":null,
        "context":{"source":{"scope_id":scope_id,
            "source_commit_seq":store.current_commit_seq().unwrap(), "leaf_seq":null,
            "input_raw_event_ids":[], "window_id":window.id,
            "window_generation":window.generation, "model_generation":1},
        "profile_digest":profile,
        "estimated_input_tokens":null, "budget_input_tokens":null,
        "trigger_budget_input_tokens":null,
        "budget_provenance":"recovery fixture without measured current input",
        "reserved_output_tokens":4096, "unfinished_call_ids":[],
        },
        "payload":{"system_prompt":"unknown request fixture", "messages":[],
            "max_tokens":4096, "tools":[]},
    });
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
    step.record_revision = RecordRevision(1);
    store.upsert_step(&step, &head, RecordRevision(0)).unwrap();
    let request = EntityId::new();
    let attempt = EntityId::new();
    step.state = SubjectStepState::AwaitingModel;
    step.active_request_id = Some(request);
    step.active_attempt_id = Some(attempt);
    step.record_revision = RecordRevision(2);
    store.upsert_step(&step, &head, RecordRevision(1)).unwrap();
    drop(store);

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let error = state(reopened.clone(), agent)
        .err()
        .expect("未知请求不得构造可运行主体");
    assert!(error.to_string().contains("recovery_blocked"));
    let (restored, unresolved) = reopened.load_subject(agent).unwrap();
    assert_eq!(restored.committed_at, head.committed_at);
    assert_eq!(restored.next_step_id, step.step_id);
    assert_eq!(unresolved.state, SubjectStepState::AwaitingModel);
    assert_eq!(unresolved.active_request_id, Some(request));
    assert_eq!(unresolved.active_attempt_id, Some(attempt));
    assert_eq!(unresolved.record_revision, RecordRevision(2));
    assert!(unresolved.commit_ref.is_none());
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}

fn message(content: &str) -> shenko_types::inbox::InboxEvent {
    shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({"content":content}),
        created_at: chrono::Utc::now(),
        source: "web_ui".into(),
    }
}

/// 通告一个上下文上限，使放行门按安全系数折算后的输入预算正好是 `budget`。
/// 启发式估算对工具声明、原生 JSON 和转义系统性低估，测试夹具因此按余量
/// 反向放大通告值，折算后仍与用例原本假设的输入预算一致。
fn advertised_for(budget: u32, reserved: u32) -> u32 {
    reserved + (budget * 10).div_ceil(7)
}

fn admit_web_event(
    store: &Store,
    agent: EntityId,
    id: &str,
    event: &shenko_types::inbox::InboxEvent,
) {
    let original = serde_json::to_string(event).unwrap();
    let raw = shenko_types::store::RawInboxEvent {
        event_id: event.event_id,
        agent_id: agent,
        source: "web_ui".into(),
        kind: "message".into(),
        payload_json: original.clone(),
        received_at_ms: event.created_at.timestamp_millis(),
    };
    store
        .admit_web_submission(agent, id, &original, &raw)
        .unwrap();
}

#[tokio::test]
async fn durable_web_selection_requires_actual_s0_seal() {
    let (dir, store, agent) = fixture();
    let event = message("需要保留原始用户输入");
    admit_web_event(&store, agent, "sealed-selection", &event);
    let mut subject = state(store.clone(), agent).unwrap();
    crate::context_projection::prepare_context(&mut subject, &[event.clone()])
        .unwrap()
        .expect("fixture projection must fit");
    // Durable staging is recovery data while Planned, not sealed presentation.
    assert!(
        store
            .web_input_selected_step(agent, event.event_id)
            .unwrap()
            .is_none()
    );
    // The real step path seals S0 before reporting the missing broker. There is
    // no provider call in this fixture and no S1 disposition is fabricated.
    assert!(
        execute_step(
            subject.step.step_no,
            &[],
            &mut subject,
            &tokio_util::sync::CancellationToken::new()
        )
        .await
        .is_err()
    );
    assert_eq!(
        store
            .web_input_selected_step(agent, event.event_id)
            .unwrap(),
        Some(subject.step.step_id)
    );
    // A repeated receipt poll reuses the reading of the sealed plan, but never
    // its byte verification: a plan altered on disk is still refused.
    assert_eq!(
        store
            .web_input_selected_step(agent, event.event_id)
            .unwrap(),
        Some(subject.step.step_id)
    );
    let plan = subject
        .step
        .input_plan_ref
        .clone()
        .expect("sealed step has an input plan");
    let path = store.cas.verified_object_path(&plan).unwrap();
    let mut bytes = std::fs::read(&path).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o600);
    std::fs::set_permissions(&path, permissions).unwrap();
    std::fs::write(&path, &bytes).unwrap();
    assert!(
        store
            .web_input_selected_step(agent, event.event_id)
            .is_err()
    );
    drop((subject, store));
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn pending_backlog_larger_than_inbox_reaches_bounded_s0() {
    let (dir, store, agent) = fixture();
    // Production has 1024 volatile slots. Admission is durable and has no such
    // capacity bound; reopening this backlog must not feed an undrained channel.
    for index in 0..1025 {
        admit_web_event(
            &store,
            agent,
            &format!("backlog-{index}"),
            &message("待接续"),
        );
    }
    let mut subject = state(store.clone(), agent).unwrap(); // Only 8 live slots.
    let first: Vec<shenko_types::inbox::InboxEvent> = store
        .pending_inbox_events(agent, 4)
        .unwrap()
        .into_iter()
        .map(|(_, data)| serde_json::from_str(&data).unwrap())
        .collect();
    crate::context_projection::prepare_context(&mut subject, &first)
        .unwrap()
        .unwrap();
    let step_id = subject.step.step_id;
    drop(subject);
    let subject = state(store.clone(), agent).unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        super::run_subject_loop(subject, tokio_util::sync::CancellationToken::new()),
    )
    .await
    .expect("recovery must not await its own full channel");
    // No broker is installed: one real S0 seals and stops at that prerequisite.
    assert!(result.is_err());
    let (_, step) = store.load_subject(agent).unwrap();
    assert_eq!(step.state, SubjectStepState::Preparing);
    let sealed = super::frozen_input(&store, &step).unwrap();
    assert_eq!(sealed.events.len(), 64);
    assert_eq!(sealed.events[..4], first);
    assert_eq!(sealed.step_id, step_id);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

/// Real Store/S0/S1 and queue mechanics. This does not claim a live model or
/// interruptibility of an in-flight provider generation.
#[tokio::test]
async fn interactive_input_precedes_background_backlog_and_survives_a_blocked_subject() {
    let (_dir, store, agent) = fixture();
    let subject = state(Arc::clone(&store), agent).unwrap();
    let inbox = Arc::clone(&subject.inbox);
    let mut background = Vec::new();
    for index in 0..70 {
        let event = shenko_types::inbox::InboxEvent {
            event_id: EntityId::new(),
            kind: shenko_types::inbox::InboxEventKind::SystemEvent,
            source: "background-progress".into(),
            payload: serde_json::json!({"progress": index}),
            created_at: chrono::Utc::now(),
        };
        store.retain_inbox_event(agent, &event).unwrap();
        let _ = inbox.sender().try_send(event.clone());
        background.push(event);
    }
    let interactive = shenko_types::inbox::InboxEvent {
        source: "web_ui".into(),
        ..message("后台继续修改；先处理这条消息")
    };
    store.retain_inbox_event(agent, &interactive).unwrap();
    assert!(matches!(
        inbox.sender().try_send(interactive.clone()),
        Err(tokio::sync::mpsc::error::TrySendError::Full(_))
    ));
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        super::run_subject_loop_retaining_inbox(
            subject,
            tokio_util::sync::CancellationToken::new(),
            || true,
        ),
    )
    .await
    .unwrap();
    assert!(
        result.is_err(),
        "fixture has no broker; its durable S0 remains inspectable"
    );
    assert!(
        !inbox.sender().is_closed(),
        "one failed incarnation must not close ingress"
    );
    let (_, step) = store.load_subject(agent).unwrap();
    let input = super::frozen_input(&store, &step).unwrap();
    assert_eq!(input.events[0].event_id, interactive.event_id);
    assert_eq!(input.events.len(), 64);
    let mut reopened = state(Arc::clone(&store), agent).unwrap();
    record_result(
        &store,
        &mut reopened,
        &format!(
            "[dispose] {}",
            serde_json::json!({
                "event_id": interactive.event_id, "disposition": "acknowledged",
            })
        ),
    );
    execute_step(
        1,
        &[],
        &mut reopened,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    assert!(
        store
            .event_disposition_commit(agent, interactive.event_id)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        store.pending_inbox_events(agent, 100).unwrap().len(),
        background.len(),
        "background progress remains durable, including the unmentioned inputs"
    );
    let next = shenko_types::inbox::InboxEvent {
        source: "web_ui".into(),
        ..message("又一条即时消息")
    };
    store.retain_inbox_event(agent, &next).unwrap();
    assert_eq!(
        store.pending_inbox_events(agent, 1).unwrap()[0].0,
        next.event_id
    );
    // Within the non-interactive class, never-presented work precedes deferred
    // work and the latter rotates by its last presentation commit.
    let rotated = store.pending_inbox_events(agent, 100).unwrap();
    assert_eq!(rotated[1].0, background[63].event_id);
    let group: Vec<_> = (0..70)
        .map(|_| shenko_types::inbox::InboxEvent {
            source: "napcat".into(),
            ..message("同一渠道的群聊消息")
        })
        .collect();
    for event in &group {
        store.retain_inbox_event(agent, event).unwrap();
    }
    let web = shenko_types::inbox::InboxEvent {
        source: "web_ui".into(),
        ..message("另一来源的消息")
    };
    store.retain_inbox_event(agent, &web).unwrap();
    let first: Vec<_> = store
        .pending_inbox_events(agent, 4)
        .unwrap()
        .into_iter()
        .map(|row| row.0)
        .collect();
    assert_eq!(
        first,
        [
            next.event_id,
            group[0].event_id,
            group[1].event_id,
            web.event_id
        ]
    );
}

#[tokio::test]
async fn idle_history_reopens_as_new_anthropic_turn_not_assistant_prefill() {
    use shenko_broker::{provider::AnthropicProvider, request::*};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn wire(payload: InferencePayload) -> serde_json::Value {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base_url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let (start, length) = loop {
                let mut chunk = [0_u8; 1024];
                let read = socket.read(&mut chunk).await.unwrap();
                assert_ne!(read, 0);
                bytes.extend_from_slice(&chunk[..read]);
                if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                    let headers = std::str::from_utf8(&bytes[..end]).unwrap();
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse().unwrap())
                        })
                        .unwrap();
                    if bytes.len() >= end + 4 + length {
                        break (end + 4, length);
                    }
                }
            };
            let body = serde_json::from_slice(&bytes[start..start + length]).unwrap();
            let raw = r#"{"content":[{"type":"text","text":"fixture"}],"stop_reason":"end_turn"}"#;
            socket.write_all(format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", raw.len(), raw).as_bytes()).await.unwrap();
            body
        });
        let provider =
            AnthropicProvider::with_endpoint("offline-fixture".into(), base_url.clone(), "fixture");
        let (result_tx, _) = tokio::sync::oneshot::channel();
        provider
            .complete(&InferenceRequest {
                request_id: EntityId::new(),
                agent_id: EntityId::new(),
                conversation_id: EntityId::new(),
                provider_binding: provider.binding(),
                priority: InferencePriority::Subject,
                epoch: ControllerEpoch(7),
                payload,
                result_tx,
            })
            .await
            .unwrap();
        server.await.unwrap()
    }

    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    store
        .append_subject_raw_fact(
            &subject.head,
            EntityId::new(),
            "user",
            &serde_json::json!({"v":1,"text":"earlier question"}),
        )
        .unwrap();
    store
        .append_subject_raw_fact(
            &subject.head,
            EntityId::new(),
            "assistant",
            &serde_json::json!({"v":1,"text":"completed answer"}),
        )
        .unwrap();
    // A committed maintenance receipt survives reopen and must reach the actual provider wire.
    let notice = serde_json::json!({"owner_maintenance":{"operator_uid":42,"reason":"fixture-567",
        "subject_authored":false,"before":"v1","after":"v2","unknown_effects":["pending-567"]},
        "committed":{"tree_revision":2}}).to_string();
    rusqlite::Connection::open(dir.join("store.db")).unwrap().execute(
        "INSERT INTO local_boundary_notices VALUES (?1,?2,?3,?4)",
        rusqlite::params![EntityId::new().to_string(), EntityId(subject.head.branch_id.0).to_string(), subject.step.step_no, notice],
    ).unwrap();
    let prepared = crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .expect("fixture projection must fit");
    assert!(prepared.events.is_empty());
    assert!(prepared.context.source.input_raw_event_ids.is_empty());
    let estimate = crate::context_projection::estimate_payload_tokens(&prepared.payload, 0);
    assert_eq!(prepared.context.estimated_input_tokens, estimate);
    let body = wire(prepared.payload).await;
    assert!(body["messages"].as_array().unwrap().iter().any(|message|
        message["content"].as_str().is_some_and(|text| text.contains(&notice))));
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][1]["role"], "assistant");
    assert_eq!(body["messages"][1]["content"], "completed answer");
    assert_eq!(body["messages"][2]["role"], "user");
    assert!(
        body["messages"][2]["content"]
            .as_str()
            .unwrap()
            .contains("此刻没有新消息")
    );
    drop(subject);
    drop(store);
    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let mut subject = state(reopened.clone(), agent).unwrap();
    let resumed = crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .expect("fixture projection must fit");
    assert_eq!(wire(resumed.payload).await, body);
    let fresh =
        crate::context_projection::prepare_context(&mut subject, &[message("new question")])
            .unwrap()
            .expect("fixture projection must fit");
    assert_eq!(
        fresh.context.estimated_input_tokens,
        crate::context_projection::estimate_payload_tokens(&fresh.payload, 0)
    );
    assert!(
        fresh
            .context
            .payload_layout
            .as_ref()
            .unwrap()
            .fresh_turn_boundary
    );
    let fresh_body = wire(fresh.payload).await;
    let fresh_wire = fresh_body["messages"].as_array().unwrap();
    let first = fresh_wire[2]["content"].as_str().unwrap();
    assert!(first.contains("new question"));
    assert!(
        fresh_wire.last().unwrap()["content"]
            .as_str()
            .unwrap()
            .contains("这一轮的消息看完了")
    );
    reopened
        .append_subject_raw_fact(
            &subject.head,
            EntityId::new(),
            "tool_result",
            &serde_json::json!({
                "v":1,"text":"observed tool output","call_id":EntityId::new().to_string()
            }),
        )
        .unwrap();
    let tool = crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .expect("fixture projection must fit");
    let tool_body = wire(tool.payload).await;
    let last = tool_body["messages"].as_array().unwrap().last().unwrap();
    assert_eq!(last["role"], "user");
    assert!(
        last["content"]
            .as_str()
            .unwrap()
            .contains("这一轮的消息看完了")
    );
    let messages = tool_body["messages"].as_array().unwrap();
    // The runtime tool result is history in the provider's own turn shape: a
    // user-role message, found by its content rather than by position, because
    // the step's own runtime record sits between history and the turn prompt.
    let tool_message = messages
        .iter()
        .find(|message| {
            message["content"]
                .as_str()
                .is_some_and(|text| text.contains("runtime tool_result"))
        })
        .expect("the runtime tool result is projected into the wire history");
    assert_eq!(tool_message["role"], "user");
    assert!(
        tool_message["content"]
            .as_str()
            .unwrap()
            .contains("observed tool output")
    );
}

/// 构造已落盘的旧文本协议 S0。调用方在第一次提交前决定原事件和结束约定。
fn sealed_preparing_step(
    subject: &mut SubjectLoopState,
    events: &[shenko_types::inbox::InboxEvent],
    require_end: bool,
) -> SubjectStep {
    let mut prepared = crate::context_projection::prepare_context(subject, events)
        .unwrap()
        .expect("fixture projection must fit");
    prepared.payload.tools.clear();
    if require_end {
        let layout = prepared.context.payload_layout.as_mut().unwrap();
        assert!(layout.fresh_turn_boundary);
        layout.require_output_end = true;
        *prepared.payload.messages.last_mut().unwrap() =
            shenko_broker::request::InferenceMessage::text(
                "user",
                "写完可见正文和本轮所有控制行后，最后单独一行写 [end] 表示已经写完。结束行从行首开始，放在代码块和引用之外。",
            );
    }
    let mut step = subject.step.clone();
    let input = super::FrozenStepInput {
        direct_input_ids: Vec::new(),
        schema_version: 14,
        step_id: step.step_id,
        step_no: step.step_no,
        events: prepared.events,
        provider_binding: subject
            .broker
            .as_ref()
            .map(|broker| broker.binding().clone()),
        child_provider_bindings: None,
        offered_tools: None,
        payload: prepared.payload,
        context: prepared.context,
        semantic_wait: prepared.semantic_wait,
        identity: subject.identity.clone(),
        identity_provider_revision: subject.identity_service.revision().into(),
        request_id: shenko_types::ids::EntityId::new(),
        hook_graph_ref: None,
        provider_selection: super::provider_selection(
            subject.broker.as_ref().map(|broker| broker.binding()),
        ),
        contributions: prepared.contributions,
        contribution_omissions: prepared.contribution_omissions,
        contribution_tokens: prepared.contribution_tokens,
        obligations: prepared.obligations,
        reconciliation_docket: vec![],
        attention: None,
    };
    step.input_plan_ref = Some(
        super::seal_step_object(
            &subject.store,
            step.step_no,
            &serde_json::to_vec(&input).unwrap(),
            "application/json",
            "input_plans",
            "subject_step_input",
            14,
        )
        .unwrap(),
    );
    step.state = SubjectStepState::Preparing;
    step.context_revision = Some(step.step_no);
    step.record_revision = RecordRevision(1);
    step
}

#[tokio::test]
async fn staged_input_recovers_before_s0_without_duplication() {
    let (_dir, store, agent) = fixture();
    let subject = state(store.clone(), agent).unwrap();
    let original = shenko_types::inbox::InboxEvent {
        source: "napcat".into(),
        ..message("recover this exact input")
    };
    store.stage_subject_inputs(&subject.head, &subject.step, &[
        shenko_store::SubjectHistoryInput {
            event_id: original.event_id, event_type: "user".into(),
            data: serde_json::json!({"v":1, "text":"[web_ui] recover this exact input", "inbox_event":&original}),
        },
    ]).unwrap();
    drop(subject);
    drop(store);
    let store = Arc::new(Store::open(_dir.join("store.db"), _dir.join("cas")).unwrap());
    let mut reopened = state(store.clone(), agent).unwrap();
    let replayed = shenko_types::inbox::InboxEvent {
        created_at: chrono::Utc::now() + chrono::Duration::seconds(5),
        ..original.clone()
    };
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    execute_step(1, &[replayed], &mut reopened, &cancel)
        .await
        .unwrap();
    let sealed = super::frozen_input(&store, &reopened.step).unwrap();
    assert_eq!(sealed.events, vec![original]);
    assert_eq!(sealed.context.source.input_raw_event_ids.len(), 1);
    let layout = sealed.context.payload_layout.as_ref().unwrap();
    assert_eq!(
        layout.history_message_count, 1,
        "staged input is neither lost nor duplicated"
    );
    assert!(layout.fresh_turn_boundary);
    assert_eq!(sealed.payload.messages.len(), 3);
    assert!(
        layout
            .step_context(&sealed.payload)
            .unwrap()
            .contains(&sealed.events[0].event_id.to_string()[..8])
    );
    let shenko_broker::request::InferencePart::Text { text } = &sealed.payload.messages[0].parts[0]
    else {
        panic!("native text projection missing")
    };
    assert!(text.contains("recover this exact input"));
}

fn admit_withdrawal_fixture(
    store: &Store,
    agent: EntityId,
    id: &str,
) -> shenko_types::inbox::InboxEvent {
    let event = message(id);
    admit_web_event(store, agent, id, &event);
    event
}

#[tokio::test]
async fn withdrawal_after_delivery_before_staging_excludes_original_through_s1_and_reopen() {
    use shenko_store::web_input::WebWithdrawResultKind;
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let original = admit_withdrawal_fixture(&store, agent, "withdraw-original");
    let accepted = store
        .web_submission(agent, "withdraw-original")
        .unwrap()
        .unwrap();
    // Both volatile delivery and a durable read can precede the cancellation.
    subject.inbox.sender().send(original.clone()).await.unwrap();
    let delivered = subject.inbox.recv_batch(1, 1).await;
    assert_eq!(delivered, vec![original.clone()]);
    assert_eq!(
        store.pending_inbox_events(agent, 1).unwrap()[0].0,
        original.event_id
    );
    assert!(
        !store
            .event_withdrawn_before_presentation(agent, original.event_id)
            .unwrap()
    );
    let receipt = store
        .submit_web_withdrawal(agent, "withdraw-original", "cancel-original")
        .unwrap()
        .unwrap();
    assert_eq!(
        receipt.result,
        WebWithdrawResultKind::WithdrawnBeforePresentation
    );
    let replacement = admit_withdrawal_fixture(&store, agent, "replacement-distinct");
    let pending = store.pending_inbox_events(agent, 1).unwrap();
    assert_eq!(pending.len(), 1, "withdrawn rows are excluded before LIMIT");
    assert_eq!(pending[0].0, replacement.event_id);
    // Bypass the loop's advisory filter: real S0 must enforce the transaction
    // boundary even when its caller already holds the original live copy.
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    execute_step(
        1,
        &[delivered[0].clone(), replacement.clone()],
        &mut subject,
        &cancel,
    )
    .await
    .unwrap();
    let sealed = super::frozen_input(&store, &subject.step).unwrap();
    assert_eq!(sealed.events, vec![replacement.clone()]);
    assert_eq!(sealed.context.source.input_raw_event_ids.len(), 1);
    assert!(
        store
            .first_subject_input(agent, original.event_id)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .event_disposition_commit(agent, original.event_id)
            .unwrap()
            .is_none()
    );
    record_result(
        &store,
        &mut subject,
        &format!(
            "replacement observed\n[dispose] {}",
            serde_json::json!({"event_id":replacement.event_id,"disposition":"acknowledged"})
        ),
    );
    let committed = execute_step(
        1,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(
        store
            .event_disposition_commit(agent, replacement.event_id)
            .unwrap(),
        Some(committed)
    );
    assert!(
        store
            .event_disposition_commit(agent, original.event_id)
            .unwrap()
            .is_none()
    );
    drop(subject);
    drop(store);
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let mut subject = state(store.clone(), agent).unwrap();
    assert!(store.pending_inbox_events(agent, 1).unwrap().is_empty());
    let replay = store
        .submit_web_withdrawal(agent, "withdraw-original", "cancel-original")
        .unwrap()
        .unwrap();
    assert_eq!(replay.commit, receipt.commit);
    assert_eq!(replay.result, receipt.result);
    let retained = store
        .web_submission(agent, "withdraw-original")
        .unwrap()
        .unwrap();
    assert_eq!(retained.event_id, original.event_id);
    assert_eq!(retained.payload, accepted.payload);
    assert_eq!(retained.accepted_commit, accepted.accepted_commit);
    let prepared =
        crate::context_projection::prepare_context(&mut subject, std::slice::from_ref(&original))
            .unwrap()
            .expect("fixture projection must fit");
    assert!(
        prepared.events.is_empty(),
        "replayed canceled input stays excluded after reopen"
    );
    assert!(
        store
            .first_subject_input(agent, original.event_id)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .event_disposition_commit(agent, original.event_id)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn staging_before_withdrawal_queues_control_and_retains_original_on_reopen() {
    use shenko_store::web_input::WebWithdrawResultKind;
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let original = admit_withdrawal_fixture(&store, agent, "stage-first-original");
    // Exercise the real projection consumer while the step is still Planned.
    let prepared =
        crate::context_projection::prepare_context(&mut subject, std::slice::from_ref(&original))
            .unwrap()
            .expect("fixture projection must fit");
    assert_eq!(prepared.events, vec![original.clone()]);
    let raw_ids = prepared.context.source.input_raw_event_ids;
    let receipt = store
        .submit_web_withdrawal(agent, "stage-first-original", "cancel-after-stage")
        .unwrap()
        .unwrap();
    assert_eq!(receipt.result, WebWithdrawResultKind::WithdrawalQueued);
    assert!(
        !store
            .event_withdrawn_before_presentation(agent, original.event_id)
            .unwrap()
    );
    assert!(
        store
            .event_disposition_commit(agent, original.event_id)
            .unwrap()
            .is_none()
    );
    drop(subject);
    drop(store);
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let mut subject = state(store.clone(), agent).unwrap();
    let replay = store
        .submit_web_withdrawal(agent, "stage-first-original", "cancel-after-stage")
        .unwrap()
        .unwrap();
    assert_eq!(replay.commit, receipt.commit);
    assert_eq!(replay.result, WebWithdrawResultKind::WithdrawalQueued);
    let controls = store.pending_web_withdrawals(agent, 0).unwrap();
    assert_eq!(controls.len(), 1);
    assert_eq!(controls[0].event_id, original.event_id);
    assert_eq!(controls[0].cancel_id, "cancel-after-stage");
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    execute_step(1, &[], &mut subject, &cancel).await.unwrap();
    let sealed = super::frozen_input(&store, &subject.step).unwrap();
    assert_eq!(sealed.events, vec![original.clone()]);
    assert_eq!(sealed.context.source.input_raw_event_ids, raw_ids);
    assert!(
        store
            .event_disposition_commit(agent, original.event_id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn racing_withdrawal_and_staging_agree_across_store_connections() {
    use shenko_store::web_input::WebWithdrawResultKind;
    let (dir, store, agent) = fixture();
    let original = admit_withdrawal_fixture(&store, agent, "racing-original");
    let (head, step) = store.load_subject(agent).unwrap();
    let other = Store::open(dir.join("store.db"), dir.join("cas")).unwrap();
    let gate = Arc::new(std::sync::Barrier::new(2));
    let stage_gate = Arc::clone(&gate);
    let event_id = original.event_id;
    let input = shenko_store::SubjectHistoryInput {
        event_id,
        event_type: "user".into(),
        data: serde_json::json!({"v":1,"text":"racing-original","inbox_event":&original}),
    };
    let stage = std::thread::spawn(move || {
        stage_gate.wait();
        other.stage_subject_inputs(&head, &step, &[input]).unwrap()
    });
    gate.wait();
    let withdrawal = store
        .submit_web_withdrawal(agent, "racing-original", "racing-cancel")
        .unwrap()
        .unwrap();
    let staged = stage.join().unwrap();
    match withdrawal.result {
        WebWithdrawResultKind::WithdrawnBeforePresentation => {
            assert!(staged.is_empty());
            assert!(
                store
                    .first_subject_input(agent, event_id)
                    .unwrap()
                    .is_none()
            );
            assert!(store.pending_inbox_events(agent, 1).unwrap().is_empty());
        }
        WebWithdrawResultKind::WithdrawalQueued => {
            assert_eq!(staged.len(), 1);
            assert_eq!(
                store.first_subject_input(agent, event_id).unwrap(),
                Some(staged[0].clone())
            );
        }
    }
    assert!(
        store
            .event_disposition_commit(agent, event_id)
            .unwrap()
            .is_none()
    );
    let mut subject = state(store.clone(), agent).unwrap();
    let recovered =
        crate::context_projection::prepare_context(&mut subject, std::slice::from_ref(&original))
            .unwrap()
            .expect("fixture projection must fit");
    assert_eq!(
        recovered.events,
        if withdrawal.result == WebWithdrawResultKind::WithdrawalQueued {
            vec![original]
        } else {
            vec![]
        }
    );
}

#[test]
fn browser_withdrawal_does_not_suppress_other_ingress() {
    let (_dir, store, agent) = fixture();
    let canceled = admit_withdrawal_fixture(&store, agent, "only-this-browser-input");
    store
        .submit_web_withdrawal(agent, "only-this-browser-input", "browser-cancel")
        .unwrap()
        .unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let mut events = vec![canceled.clone()];
    for source in [
        "playground",
        "subject",
        "media/audio",
        "napcat",
        "native-child",
    ] {
        events.push(shenko_types::inbox::InboxEvent {
            source: source.into(),
            ..message(source)
        });
    }
    let prepared = crate::context_projection::prepare_context(&mut subject, &events)
        .unwrap()
        .expect("fixture projection must fit");
    assert_eq!(prepared.events, events[1..]);
    assert_eq!(prepared.context.source.input_raw_event_ids.len(), 5);
    assert!(
        store
            .first_subject_input(agent, canceled.event_id)
            .unwrap()
            .is_none()
    );
    for event in &events {
        assert!(
            store
                .event_disposition_commit(agent, event.event_id)
                .unwrap()
                .is_none()
        );
    }
}

/// A `[dispose]` naming an unselected real event is tolerated only when that
/// event is already settled. An undecided event (here: admitted but not
/// selected) is corrected, never silently dropped.
#[tokio::test]
async fn unselected_dispose_is_dropped_only_when_already_settled() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let settled = message("first");
    let undecided = message("second");
    admit_web_event(&store, agent, "settled", &settled);
    admit_web_event(&store, agent, "undecided", &undecided);
    let mut subject = state(store.clone(), agent)?;
    let ack = |event: &shenko_types::inbox::InboxEvent| format!("[dispose] {}",
        serde_json::json!({"event_id":event.event_id,"disposition":"acknowledged"}));
    commit_output(&store, &mut subject, 1, std::slice::from_ref(&settled), &ack(&settled)).await;
    let settled_at = store.event_disposition_commit(agent, settled.event_id)?;
    assert!(settled_at.is_some());

    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    execute_step(2, &[], &mut subject, &cancel).await?;
    assert!(!super::frozen_input(&store, &subject.step)?.events.iter()
        .any(|event| event.event_id == undecided.event_id));
    record_result(&store, &mut subject, &format!("{}\n{}", ack(&settled), ack(&undecided)));
    let outcome = execute_step(2, &[], &mut subject, &tokio_util::sync::CancellationToken::new()).await?;
    assert!(outcome.is_none(), "the undecided event's disposition is corrected, not committed");
    assert_eq!(subject.head.committed_step_no, 1);
    assert!(store.event_disposition_commit(agent, undecided.event_id)?.is_none());
    assert_eq!(store.event_disposition_commit(agent, settled.event_id)?, settled_at);
    Ok(())
}

#[tokio::test]
async fn deferred_channel_restage_preserves_first_projection() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let original = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        source: "napcat".into(),
        created_at: chrono::Utc::now(),
        // Literal historical envelope: absence records no ownership claim.
        payload: serde_json::json!({
            "schema_version":1,"provider":"qq","account":"qq:10000",
            "transport_identity_domain":"onebot_v11","conversation":"7",
            "message_id":"42","occurred_at":"2026-11-11T15:59:58Z","received_at":"2026-11-12T00:00:00Z",
            "actor":{"platform_id":"10000","display_name":"深刻"},
            "content":{"text":"continue"},
            "reply_target":{"kind":"group","id":"7","label":"群 7",
                "account":"qq:10000","conversation":"7"}
        }),
    };
    let old_text = format!(
        "[event {}] [深刻（本账号发出） · 群 7] continue",
        original.event_id
    );
    assert!(
        crate::staged_message_text(&original.payload, &original.source, &subject.channels)
            .contains("不确定是不是自己发的")
    );
    let first = store
        .stage_subject_inputs(
            &subject.head,
            &subject.step,
            &[shenko_store::SubjectHistoryInput {
                event_id: original.event_id,
                event_type: "user".into(),
                data: serde_json::json!({"v":1,"text":old_text,"inbox_event":&original}),
            }],
        )?
        .into_iter()
        .next()
        .context("the first staged channel input is retained")?;
    let deferred = format!(
        "[dispose] {}",
        serde_json::json!({
            "event_id":original.event_id,"disposition":"deferred","reason":"Keep the original pending",
        })
    );
    let first_step = commit_output(&store, &mut subject, 1, &[], &deferred).await;
    assert_ne!(subject.step.step_id, first_step);
    assert!(
        store
            .event_disposition_commit(agent, original.event_id)?
            .is_none()
    );
    let prior = store.prior_deferrals(agent, &[original.event_id])?;
    assert_eq!(prior.len(), 1);
    assert_eq!((prior[0].step_no, prior[0].reason.as_deref()), (Some(1), Some("Keep the original pending")));
    drop(subject);
    drop(store);

    // Sealed history from before reasons were recorded stores the bare enum;
    // the re-presented event must still be recognised as deferred.
    rusqlite::Connection::open(dir.join("store.db"))?.execute(
        "UPDATE subject_event_dispositions SET disposition='\"deferred\"' WHERE event_id=?1",
        [original.event_id.to_string()])?;
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    // Bind verified identity and admin role AFTER step 1 staged `original`:
    // restaging the undisposed input in step 2 must reuse its immutable step-1
    // projection rather than failing with `already staged with different facts`.
    let bound_person = EntityId::new();
    let owner_prov = shenko_types::contacts::Provenance {
        source: shenko_types::contacts::ClaimSource::Operator,
        evidence_ref: Some("test:contacts-bind".into()),
        observed_at_ms: None,
    };
    let owner_scope = shenko_types::contacts::ClaimScope {
        kind: shenko_types::contacts::ClaimScopeKind::Operator,
        reference: Some("qq".into()),
    };
    let bound_acct = shenko_types::contacts::PlatformAccount {
        provider: "qq".into(),
        account: "qq:10000".into(),
        tenant: String::new(),
        platform_user_id: "10000".into(),
    };
    store.admit_person_claim(
        agent,
        &shenko_types::contacts::PersonClaimInput {
            person_id: bound_person,
            kind: shenko_types::contacts::PersonClaimKind::Profile,
            claim_key: "profile".into(),
            payload: serde_json::json!({ "display_name": "林青" }),
            provenance: owner_prov.clone(),
            confidence: shenko_types::contacts::Confidence::verified(),
            state: shenko_types::contacts::PersonClaimState::Confirmed,
            scope: owner_scope.clone(),
            slot_id: None,
        },
    )?;
    store.admit_person_claim(
        agent,
        &shenko_types::contacts::PersonClaimInput {
            person_id: bound_person,
            kind: shenko_types::contacts::PersonClaimKind::PlatformAccount,
            claim_key: bound_acct.key(),
            payload: serde_json::to_value(&bound_acct)?,
            provenance: owner_prov,
            confidence: shenko_types::contacts::Confidence::verified(),
            state: shenko_types::contacts::PersonClaimState::Confirmed,
            scope: owner_scope,
            slot_id: None,
        },
    )?;
    store.set_admin_fact(
        agent,
        &shenko_types::contacts::AdminFactInput {
            subject_kind: shenko_types::contacts::AdminSubjectKind::PlatformAccount,
            subject_key: bound_acct.key(),
            granted: true,
            granted_by: "owner-test".into(),
            reason: Some("owner qq account".into()),
        },
    )?;
    let legacy = store.prior_deferrals(agent, &[original.event_id])?;
    assert_eq!((legacy.len(), legacy[0].step_no, legacy[0].reason.as_deref()), (1, Some(1), None));
    let mut subject = state(store.clone(), agent)?;
    // Verify a non-channel/unregistered restage also preserves its immutable row when re-presented.
    assert!(
        crate::staged_message_text_for_agent(&store, agent, &original.payload, &original.source, &subject.channels)
            .contains("【已核实：林青"),
        "fresh projections after contacts bind must reflect the new verified identity"
    );
    let mut replayed = original.clone();
    replayed.created_at += chrono::Duration::seconds(5);
    let prepared = crate::context_projection::prepare_context(&mut subject, &[replayed])?
        .context("deferred original must fit")?;
    assert_eq!(prepared.events, vec![original.clone()]);
    assert_eq!(prepared.context.source.input_raw_event_ids.len(), 1);
    let restaged = store
        .session_event(prepared.context.source.input_raw_event_ids[0])?
        .context("the deferred original reuses its staged raw event")?;
    // A deferred input carried into a later step references the original raw
    // row instead of appending a duplicate `session_events` copy.
    assert_eq!(restaged.event_id, first.event_id);
    assert_eq!(restaged.data, first.data);
    assert_eq!(
        store
            .first_subject_input(agent, original.event_id)?
            .context("the first channel projection remains readable")?,
        first
    );

    // Use the actual subject S0 path, with cancellation before any provider
    // admission. The real request identity and projection survive another
    // reopen even when the volatile input is delivered again.
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    execute_step(2, &[], &mut subject, &cancel).await?;
    let sealed_ref = subject
        .step
        .input_plan_ref
        .clone()
        .context("S0 seals the deferred input plan")?;
    let sealed_bytes = store.cas.read_object(&sealed_ref.digest)?;
    let sealed = super::frozen_input(&store, &subject.step)?;
    let request_id = sealed.request_id;
    assert_eq!(sealed.events, vec![original.clone()]);
    let expected = format!("[平台发送时间 2026-11-11T15:59:58Z] {old_text}");
    assert!(
        sealed
            .context
            .payload_layout
            .as_ref()
            .is_some_and(|layout| layout.message_timestamps)
    );
    assert!(sealed.payload.messages.iter().flat_map(|message| &message.parts).any(|part| {
        matches!(part, shenko_broker::request::InferencePart::Text { text } if text == &expected)
    }));
    let mut without_source_time = original.clone();
    without_source_time
        .payload
        .as_object_mut()
        .context("channel envelope")?
        .remove("occurred_at");
    let (label, time) = without_source_time
        .message_time()
        .context("durable receipt time")?;
    assert_eq!(
        (
            label,
            time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
        ),
        (
            "接收时间（来源时间未知）",
            "2026-11-12T00:00:00Z".to_owned()
        )
    );
    drop(subject);
    drop(store);

    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    let mut subject = state(store.clone(), agent)?;
    execute_step(2, std::slice::from_ref(&original), &mut subject, &cancel).await?;
    assert_eq!(subject.step.input_plan_ref.as_ref(), Some(&sealed_ref));
    assert_eq!(store.cas.read_object(&sealed_ref.digest)?, sealed_bytes);
    assert_eq!(
        super::frozen_input(&store, &subject.step)?.request_id,
        request_id
    );
    // A deterministic recorded result exercises real S1; it makes no claim
    // about a model understanding the attribution.
    record_result(
        &store,
        &mut subject,
        &format!(
            "retain the first conversation original\n[dispose] {}",
            serde_json::json!({"event_id":original.event_id,"disposition":"acknowledged"})
        ),
    );
    let commit = execute_step(
        2,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await?
    .context("the recorded result commits the deferred input exactly once")?;
    assert_eq!(
        store.event_disposition_commit(agent, original.event_id)?,
        Some(commit)
    );
    Ok(())
}

/// A decision sealed before the disposition language was fixed recorded an
/// unhandled, already-presented input as `observed`. The sealed object is
/// immutable history, so the replay readers must still decode it instead of
/// failing the whole committed timeline the WebUI WS reads.
#[tokio::test]
async fn legacy_observed_disposition_replays_through_committed_outbox() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let event = message("已呈现但未显式处理的输入");
    let raw = format!(
        "[dispose] {}",
        serde_json::json!({
            "event_id": event.event_id, "disposition": "deferred", "reason": "Sealed legacy history"
        })
    );
    let step_id = commit_output(&store, &mut subject, 1, &[event], &raw).await;
    let committed = store
        .committed_decisions_after(agent, 0, None, 8)?
        .into_iter()
        .find(|(_, step, _)| step.step_id == step_id)
        .context("the sealed step has a committed decision")?;
    assert_eq!(committed.2.event_dispositions[0].disposition, Disposition::Deferred);

    // Rewrite the sealed decision the way an older archive wrote it: the same
    // decision, with the disposition the retired language used.
    let mut legacy = serde_json::to_value(&committed.2)?;
    legacy["event_dispositions"][0]["disposition"] = serde_json::json!("observed");
    let bytes = serde_json::to_vec(&legacy)?;
    let sealed = store
        .cas
        .seal_object(&bytes, "application/json", "subject_step", "step_decision", 1)?
        .object;
    rusqlite::Connection::open(dir.join("store.db"))?.execute(
        "UPDATE subject_steps SET data=json_set(data,'$.decision_ref',json(?2)) WHERE step_id=?1",
        rusqlite::params![step_id.to_string(), serde_json::to_string(&sealed)?],
    )?;
    drop(subject);
    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);

    let replayed = reopened
        .committed_decisions_after(agent, 0, None, 8)?
        .into_iter()
        .find(|(_, step, _)| step.step_id == step_id)
        .context("the legacy decision is still a committed decision")?;
    assert_eq!(replayed.2.event_dispositions[0].disposition, Disposition::Observed);
    // The outbox projection the WebUI WS consumes replays it too.
    let messages = crate::outbox::committed_after(&reopened, agent, 0, None, 8)?;
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].step_id, step_id);
    assert_eq!(messages[0].replay_seq, replayed.0);
    Ok(())
}

#[test]
fn native_result_replay_keeps_first_delivery_metadata() {
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let original = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::TaskResult,
        payload: serde_json::json!({"result":"volatile-delivery-fixture"}),
        created_at: chrono::Utc::now(),
        source: "native-child".into(),
    };
    store.stage_subject_inputs(&subject.head, &subject.step, &[
        shenko_store::SubjectHistoryInput {
            event_id: original.event_id, event_type: "tool_result".into(),
            data: serde_json::json!({"v":1,"text":"delivery fixture, not an execution receipt", "inbox_event":&original}),
        },
    ]).unwrap();
    let replayed = shenko_types::inbox::InboxEvent {
        created_at: chrono::Utc::now() + chrono::Duration::seconds(5),
        ..original.clone()
    };
    let prepared = crate::context_projection::prepare_context(&mut subject, &[replayed])
        .unwrap()
        .expect("fixture projection must fit");
    assert_eq!(prepared.events, vec![original]);
    assert_eq!(prepared.context.source.input_raw_event_ids.len(), 1);
    let events = store
        .session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)
        .unwrap();
    assert_eq!(events.len(), 1);
}

#[test]
fn installed_awareness_reaches_the_sealed_prompt_as_advisory_text() {
    fn install(dir: &std::path::Path) -> Arc<shenko_awareness_core::CognitionCatalog> {
        let packages = dir.join("awareness");
        std::fs::create_dir_all(packages.join("check-commitments")).unwrap();
        std::fs::write(
            packages.join("check-commitments/AWARENESS.md"),
            "---\nid: test.check-commitments\nversion: 1\nkind: awareness\ntitle: 承诺\n\
             capability_card: 约定 承诺 时间冲突\nprovenance: [SPEC §14]\n---\n\
             承诺一旦给出就落在时间里；不记得自己许过什么，很难说现在还剩下多少余地。\n",
        )
        .unwrap();
        let node = Arc::new(parking_lot::Mutex::new(
            shenko_node::Node::open(&dir.join("node")).unwrap(),
        ));
        let catalog = Arc::new(shenko_awareness_core::CognitionCatalog::new(node));
        shenko_awareness_core::install_dir(&catalog, &packages).unwrap();
        catalog
    }

    let (_dir, store, agent) = fixture();
    let catalog = install(&_dir);
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_cognition_projection(Arc::clone(&catalog));
    // The message mentions a word from the unit's own card, as ordinary
    // conversation would; retrieval must work from real input, not a keyword
    // command the user has to know.
    let event = shenko_types::inbox::InboxEvent {
        source: "napcat".into(),
        ..message("上次的约定还算数吗？周末一起看展览")
    };
    let prepared = crate::context_projection::prepare_context(&mut subject, &[event])
        .unwrap()
        .expect("fixture projection must fit");
    let layout = prepared.context.payload_layout.as_ref().unwrap();
    assert!(
        prepared
            .payload
            .system_prompt
            .starts_with(&crate::canonical_system_prompt(&subject.channels))
    );
    assert!(
        !prepared
            .payload
            .system_prompt
            .contains("约定 承诺 时间冲突")
    );
    assert!(layout.history_message_count > 0);
    let prompt = layout.step_context(&prepared.payload).unwrap();
    // Only the short card travels; the body is read on demand at an exact
    // version through cognition.unit.read, never injected whole.
    assert!(
        prompt.contains("约定 承诺 时间冲突"),
        "unit card missing: {prompt}"
    );
    assert!(
        !prompt.contains("不记得自己许过什么"),
        "unit body must not be injected without an exact-version read: {prompt}"
    );
    assert!(
        prompt.contains("cognition.unit.read"),
        "the card must tell the model how to read the body: {prompt}"
    );
    assert!(
        prompt.contains("不是命令"),
        "advisory framing missing: {prompt}"
    );
    // Disabled units are not injected at all; no code branch executes either way.
    catalog
        .set_enabled("test.check-commitments", false)
        .unwrap();
    let (_dir, store, agent) = fixture();
    let mut subject = state(store, agent)
        .unwrap()
        .with_cognition_projection(Arc::clone(&catalog));
    let event = shenko_types::inbox::InboxEvent {
        source: "napcat".into(),
        ..message("上次的约定还算数吗？周末一起看展览")
    };
    let prepared = crate::context_projection::prepare_context(&mut subject, &[event])
        .unwrap()
        .expect("fixture projection must fit");
    assert!(
        !prepared
            .context
            .payload_layout
            .as_ref()
            .unwrap()
            .step_context(&prepared.payload)
            .unwrap()
            .contains("约定 承诺 时间冲突")
    );
}

#[tokio::test]
async fn personality_stays_out_of_the_tool_contract() {
    use shenko_types::identity::{IdentityChange, IdentitySource};
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let genesis = shenko_identity::DefaultIdentityPolicy::genesis(agent, Some("岚"));
    subject.identity = Some(
        shenko_identity::DefaultIdentityPolicy::successor(
            &genesis,
            &IdentityChange::Personality("话少、直接，不把猜测说成事实".into()),
            IdentitySource::Operator,
        )
        .unwrap(),
    );
    let generation = subject.head.software_generation.clone();
    let supervisor = shenko_kernel::Supervisor::new(generation.clone());
    supervisor
        .spawn(crate::NativeChildPlugin, (store.clone(), generation))
        .await
        .unwrap();
    let native = supervisor
        .context()
        .try_service::<crate::NativeChildService>()
        .unwrap();
    let _publication = subject.plugin_context.provide(native).unwrap();
    let before = crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .unwrap();
    let name = shenko_types::tool::provider_tool_name("task", "cognition.unit.read", 1);
    let has_tool = |payload: &shenko_broker::request::InferencePayload| {
        payload
            .tools
            .iter()
            .any(|tool| tool["function"]["name"] == name)
    };
    assert!(!has_tool(&before.payload));

    supervisor
        .spawn(
            crate::NativeTaskHandlerPlugin,
            Arc::new(GatedHandler {
                store,
                started: Arc::new(tokio::sync::Notify::new()),
                release: Arc::new(tokio::sync::Notify::new()),
                hold_reconcile: false,
            }) as Arc<dyn shenko_kernel::task::NativeTaskHandler>,
        )
        .await
        .unwrap();
    let event = shenko_types::inbox::InboxEvent {
        source: "napcat".into(),
        ..message("你在吗")
    };
    let prepared = crate::context_projection::prepare_context(&mut subject, &[event])
        .unwrap()
        .expect("fixture projection must fit");
    let prompt = &prepared.payload.system_prompt;
    let contract = crate::canonical_system_prompt(&subject.channels);
    assert!(prompt.starts_with(&contract));
    assert!(prompt[contract.len()..].contains("话少、直接，不把猜测说成事实"));
    assert!(has_tool(&prepared.payload));
    assert_eq!(before.payload.system_prompt, *prompt);
    assert!(
        !prepared
            .payload
            .tools
            .iter()
            .any(|tool| tool.to_string().contains("话少"))
    );
    assert_ne!(
        prepared.context.profile_digest,
        before.context.profile_digest
    );

    supervisor.stop().await.unwrap();
    let withdrawn = crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .unwrap();
    assert!(!has_tool(&withdrawn.payload));
    assert_eq!(
        withdrawn.context.profile_digest,
        before.context.profile_digest
    );
}

#[tokio::test]
async fn late_history_change_rejects_s0_seal_without_advancing_step() {
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let step = sealed_preparing_step(&mut subject, &[], false);
    let late_id = EntityId::new();
    store
        .append_subject_raw_fact(
            &subject.head,
            late_id,
            "user",
            &serde_json::json!({"v":1,"text":"arrived between projection and seal"}),
        )
        .unwrap();
    let error = store
        .upsert_step(&step, &subject.head, RecordRevision(0))
        .unwrap_err();
    assert!(matches!(error, ShenkoError::ResnapshotRequired { .. }));
    let (_, current) = store.load_subject(agent).unwrap();
    assert_eq!(current.state, SubjectStepState::Planned);
    assert_eq!(current.input_plan_ref, None);
    assert_eq!(
        store.session_event(late_id).unwrap().unwrap().event_id,
        late_id
    );

    // A log-only commit between projection and admission must not starve S0.
    let step = sealed_preparing_step(&mut subject, &[], false);
    let scope = EntityId(subject.head.branch_id.0);
    let leaf = store.session_leaf_seq(scope).unwrap();
    let revision = store.context_execution_changes(None).unwrap().0;
    let source = super::frozen_input(&store, &step).unwrap().context.source;
    assert_eq!(source.execution_revision, Some(revision));
    assert_eq!(source.source_commit_seq, store.current_commit_seq().unwrap());
    store
        .commit(shenko_types::store::WriteBatch::new())
        .unwrap();
    assert!(store.current_commit_seq().unwrap() > source.source_commit_seq);
    assert_eq!(store.context_execution_changes(None).unwrap().0, revision);
    store
        .upsert_step(&step, &subject.head, RecordRevision(0))
        .unwrap();
    assert_eq!(store.session_leaf_seq(scope).unwrap(), leaf);
    let (_, current) = store.load_subject(agent).unwrap();
    assert_eq!(current.state, SubjectStepState::Preparing);

    // The sealed step now resumes: cancel stops dispatch before any model
    // admission, and the seal - made after the late fact arrived - carries
    // it. Reprojection is not replay of an already sent request.
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    let mut subject = state(store.clone(), agent).unwrap();
    execute_step(1, &[], &mut subject, &cancel).await.unwrap();
    assert_eq!(subject.step.state, SubjectStepState::Preparing);
    assert_eq!(subject.step.active_request_id, None);
    let input = super::frozen_input(&store, &subject.step).unwrap();
    assert!(
        serde_json::to_string(&input.payload)
            .unwrap()
            .contains("arrived between projection and seal")
    );
    assert_eq!(
        store.session_event(late_id).unwrap().unwrap().event_id,
        late_id
    );
}

fn prepared_contribution(
    subject: &mut SubjectLoopState,
) -> (
    Arc<shenko_context_policy::ContributionRegistry>,
    shenko_context_policy::ContributionScope,
    shenko_context_policy::ContextContribution,
) {
    prepared_contribution_text(subject, "one prepared observation")
}

fn prepared_contribution_text(
    subject: &mut SubjectLoopState,
    text: &str,
) -> (
    Arc<shenko_context_policy::ContributionRegistry>,
    shenko_context_policy::ContributionScope,
    shenko_context_policy::ContextContribution,
) {
    use shenko_context_policy::contribution::*;
    let registry = Arc::new(ContributionRegistry::new());
    let _publication = subject.plugin_context.provide(registry.clone()).unwrap();
    subject.refresh_contributions().unwrap();
    let scope = scope_wide(EntityId(subject.head.branch_id.0));
    let bytes = ContributionPayload::seal(text).unwrap();
    let item = ContextContribution {
        key: "observation".into(),
        slot: ContributionSlot::TransientReminder,
        source: ContributionSource {
            plugin_id: EntityId::new(),
            plugin_version: "test/1".into(),
            artifact_digest: None,
            kind: ContributionKind::Reminder,
        },
        scope: scope.clone(),
        input_revision: "revision-1".into(),
        lifetime: ContributionLifetime::ThisRequest,
        required: true,
        budget_tokens: 32,
        tokens: 8,
        data: subject
            .store
            .cas
            .seal_object(
                &bytes,
                "application/json",
                "fixture",
                "ContributionPayload",
                1,
            )
            .unwrap()
            .object,
        prepared_at_ms: 1,
    };
    let registration = registry.register_publisher(item.source.clone());
    let ticket = registry.begin_publication(registration, &scope).unwrap();
    registry.publish(ticket, vec![item.clone()]).unwrap();
    (registry, scope, item)
}

#[tokio::test]
async fn contribution_final_budget_rejects_underreported_body_before_s0() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(4096),
        vision: None,
    };
    drop(offline);
    // 放行门只看到按安全系数折算后的输入预算。
    let admitted = crate::context_projection::input_model_caps(&capabilities, 64).unwrap();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities.clone()))
        .with_hooks(Arc::new(HookRegistry::new()));
    subject.max_tokens = Some(64);
    let step_id = subject.step.step_id;
    let (registry, scope, item) = prepared_contribution_text(&mut subject, &"界".repeat(8192));
    let result = super::run_subject_loop(subject, tokio_util::sync::CancellationToken::new()).await;
    // The declared contribution is immutable material that alone exceeds the
    // admitted input budget, so no policy window could make the request fit:
    // the capacity refusal names it instead of reporting a missing policy.
    let error = result
        .err()
        .context("the contribution alone exhausts the context")?;
    assert!(
        matches!(&error, ShenkoError::Conflict(message)
            if message.contains("immutable input budget") && message.contains(&admitted.max_context.to_string())),
        "{error:?}"
    );
    let (_, step) = store.load_subject(agent).unwrap();
    assert_eq!(step.state, SubjectStepState::Planned);
    assert!(step.input_plan_ref.is_none());
    assert!(
        store
            .subject_request_attempts_for_step(agent, step_id)
            .unwrap()
            .is_empty()
    );
    assert_eq!(registry.collect(&scope, 2).contributions, vec![item]);
    Ok(())
}

#[test]
fn contribution_final_budget_calibrates_complete_payload_without_double_charge()
-> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (_offline, handle) = shenko_broker::broker::Broker::offline()?;
    let binding = handle.binding().clone();
    let mut subject = state(store, agent).unwrap().with_broker(handle);
    let baseline = crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .expect("fixture projection must fit");
    let base = baseline.context.estimated_input_tokens.unwrap();
    subject.previous_input_binding = Some(binding);
    subject.previous_input_tokens = Some(base + 200);
    subject.previous_estimated_input_tokens = Some(base + 100);
    prepared_contribution(&mut subject);
    let prepared = crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .expect("fixture projection must fit");
    let added = shenko_context_policy::estimate_tokens(
        "[prepared contributions]\none prepared observation",
    );
    assert_eq!(prepared.context.estimated_input_tokens, Some(base + added));
    assert_eq!(prepared.context.budget_input_tokens, Some(base + 200));
    assert_eq!(prepared.contribution_tokens, 8);
    Ok(())
}

#[test]
fn contribution_final_budget_keeps_image_estimate() -> anyhow::Result<()> {
    use shenko_context_policy::{
        CostReport, Derivative, HistorySource, PolicyManifest, PreparedWindow, StoreHistory,
        WindowBase, WindowEntry, estimate_tokens,
    };
    let (_dir, store, agent) = fixture();
    let (_offline, handle) = shenko_broker::broker::Broker::offline()?;
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(16384),
        vision: Some(shenko_broker::request::ProviderVisionCaps {
            max_image_context: 8192,
            patch_px: 1,
            max_images_per_request: None,
            video_clip_frames: None,
        }),
    };
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    subject.max_tokens = Some(64);
    store
        .append_subject_raw_fact(
            &subject.head,
            EntityId::new(),
            "user",
            &serde_json::json!({"v":1,"text":"source represented by the fixture frame"}),
        )
        .unwrap();
    crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .expect("fixture projection must fit");
    let history = StoreHistory::new(
        store,
        EntityId(subject.head.branch_id.0),
        Arc::new(estimate_tokens),
    );
    let ledger = subject.context_registry.ledger();
    let leaf = history.leaf_seq().unwrap().unwrap();
    // A valid one-pixel PNG; the fixture cost is an estimate, not encoder usage.
    let png = vec![
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 4,
        0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 156, 99, 248, 255, 31, 0, 3, 0,
        1, 255, 252, 37, 220, 81, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];
    ledger
        .commit(
            PreparedWindow {
                base: WindowBase {
                    source_window: ledger.current().unwrap().id,
                    leaf_seq: leaf,
                    model_generation: ledger.model_generation().unwrap(),
                    policy_epoch: 1,
                },
                policy: PolicyManifest {
                    id: "fixture-image".into(),
                    version: "1".into(),
                    ..Default::default()
                },
                entries: vec![
                    WindowEntry::Image { from: leaf, to: leaf, derivative: 0, tokens: 1 },
                    WindowEntry::Image { from: leaf, to: leaf, derivative: 1, tokens: 2 },
                ],
                carried_calls: vec![],
                derivatives: vec![
                    Derivative::new("image/png", png),
                    Derivative::new("image/png", image_png(2, 1, 7)),
                ],
                cost: CostReport {
                    window_tokens: 3,
                    vision_tokens_estimate: 3,
                    frames: 2,
                    ..Default::default()
                },
            },
            &history,
        )
        .unwrap();
    let baseline = crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .expect("fixture projection must fit");
    assert_eq!(baseline.context.payload_layout.as_ref().unwrap().vision_tokens, 3,
        "two frames charge their own patches, never twice the window total");
    assert!(
        baseline
            .payload
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .any(shenko_broker::request::InferencePart::is_visual)
    );
    prepared_contribution(&mut subject);
    let prepared = crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .expect("fixture projection must fit");
    let added = estimate_tokens("[prepared contributions]\none prepared observation");
    let expected = baseline.context.estimated_input_tokens.unwrap() + added;
    assert_eq!(prepared.context.estimated_input_tokens, Some(expected));
    assert_eq!(prepared.context.budget_input_tokens, Some(expected));
    Ok(())
}

#[test]
fn rejected_s0_does_not_consume_a_prepared_contribution() {
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let (registry, scope, item) = prepared_contribution(&mut subject);
    let rejected = sealed_preparing_step(&mut subject, &[], false);
    let input = super::frozen_input(&store, &rejected).unwrap();
    store
        .append_subject_raw_fact(
            &subject.head,
            EntityId::new(),
            "user",
            &serde_json::json!({"v":1,"text":"late input"}),
        )
        .unwrap();
    assert!(matches!(
        super::commit_s0(&mut subject, rejected, &input),
        Err(ShenkoError::ResnapshotRequired { .. })
    ));
    assert_eq!(subject.step.state, SubjectStepState::Planned);
    assert_eq!(
        registry.collect(&scope, 2).contributions,
        vec![item.clone()]
    );
    assert!(registry.usage(&input.request_id).is_none());

    let accepted = sealed_preparing_step(&mut subject, &[], false);
    let input = super::frozen_input(&store, &accepted).unwrap();
    super::commit_s0(&mut subject, accepted, &input).unwrap();
    assert_eq!(subject.step.state, SubjectStepState::Preparing);
    assert!(registry.collect(&scope, 2).contributions.is_empty());
    let usage = registry.usage(&input.request_id).unwrap();
    assert_eq!(usage.sent, vec![item]);
    assert_eq!(
        usage.seal_digest,
        subject.step.input_plan_ref.as_ref().unwrap().digest
    );
}

#[test]
fn expiring_pma_material_reaches_s0_once_and_stays_consumed_after_reopen() {
    use shenko_context_policy::contribution::*;
    use shenko_store::{InterventionDecisionKind, InterventionReminder};
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let scope = scope_wide(EntityId(subject.head.branch_id.0));
    let now = chrono::Utc::now().timestamp_millis();
    let reminder = InterventionReminder {
        reminder_id: EntityId::new(),
        epoch_id: EntityId::new(),
        lineage_id: EntityId::new(),
        decision: InterventionDecisionKind::Remind,
        policy: "fixture".into(),
        policy_revision: "1".into(),
        content: Some("PMA bounded observation for this request only".into()),
        provenance: vec!["fixture-source".into()],
        relevance: Some("current work".into()),
        scope: "subject".into(),
        expires_at_ms: Some(i64::MAX),
        transient: true,
        bank_entry_ids: vec![],
        reason: None,
        created_at_ms: now,
        used_step_id: None,
        used_at_ms: None,
    };
    let provider = shenko_memory::PmaContributionProvider::new(store.clone());
    let item = provider.contribution_for(&reminder, &scope, now).unwrap();
    let registry = Arc::new(ContributionRegistry::new());
    let _publication = subject.plugin_context.provide(registry.clone()).unwrap();
    subject.refresh_contributions().unwrap();
    let registration = registry.register_publisher(provider.manifest());
    registry
        .publish(
            registry.begin_publication(registration, &scope).unwrap(),
            vec![item.clone()],
        )
        .unwrap();
    let accepted = sealed_preparing_step(&mut subject, &[], false);
    let input = super::frozen_input(&store, &accepted).unwrap();
    let text = reminder.content.as_ref().unwrap();
    assert!(input.payload.messages.iter().flat_map(|message| &message.parts).any(|part| {
        matches!(part, shenko_broker::request::InferencePart::Text { text: body } if body.contains(text))
    }));
    super::commit_s0(&mut subject, accepted, &input).unwrap();
    let usage = registry.usage(&input.request_id).unwrap();
    assert_eq!(usage.sent, vec![item.clone()]);
    assert!(registry.collect(&scope, now + 1).contributions.is_empty());
    drop((provider, registry, subject, store));

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let mut restored = state(reopened, agent).unwrap();
    let registry = Arc::new(ContributionRegistry::new());
    let registration = registry.register_publisher(item.source.clone());
    registry
        .publish(
            registry.begin_publication(registration, &scope).unwrap(),
            vec![item],
        )
        .unwrap();
    let _publication = restored.plugin_context.provide(registry.clone()).unwrap();
    restored.refresh_contributions().unwrap();
    assert_eq!(registry.usage(&input.request_id), Some(usage));
    assert!(registry.collect(&scope, now + 2).contributions.is_empty());
}

#[tokio::test]
async fn contribution_recovery_includes_steps_older_than_the_committed_head() {
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_hooks(Arc::new(HookRegistry::new()));
    let (registry, scope, item) = prepared_contribution(&mut subject);
    // The result text is a deterministic fixture, not a provider receipt.
    let first = commit_output(&store, &mut subject, 1, &[], "First fixture observation.").await;
    let first_step = store
        .get_step(&subject.head.branch_id, first)
        .unwrap()
        .unwrap();
    let first_input = super::frozen_input(&store, &first_step).unwrap();
    let second = commit_output(&store, &mut subject, 2, &[], "Second fixture observation.").await;
    assert_eq!(subject.head.committed_step_id, Some(second));
    assert_ne!(first, second);
    drop((registry, subject, store));

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let mut restored = state(reopened.clone(), agent).unwrap();
    let registry = Arc::new(shenko_context_policy::ContributionRegistry::new());
    let registration = registry.register_publisher(item.source.clone());
    let ticket = registry.begin_publication(registration, &scope).unwrap();
    registry.publish(ticket, vec![item.clone()]).unwrap();
    let _publication = restored.plugin_context.provide(registry.clone()).unwrap();
    restored.refresh_contributions().unwrap();
    assert!(registry.collect(&scope, 2).contributions.is_empty());
    let usage = registry.usage(&first_input.request_id).unwrap();
    assert_eq!(usage.sent, vec![item]);
    assert_eq!(usage.seal_digest, first_step.input_plan_ref.unwrap().digest);
    assert_eq!(restored.step.state, SubjectStepState::Planned);
    assert_eq!(restored.step.step_no, 3);
}

#[tokio::test]
async fn contribution_recovery_keeps_retired_and_correction_request_usage() {
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_hooks(Arc::new(HookRegistry::new()));
    let (registry, scope, item) = prepared_contribution(&mut subject);
    let close = tokio_util::sync::CancellationToken::new();
    close.cancel();
    execute_step(1, &[], &mut subject, &close).await.unwrap();
    let first_id = subject.step.step_id;
    let first_input = super::frozen_input(&store, &subject.step).unwrap();
    let first_usage = registry.usage(&first_input.request_id).unwrap();
    // A recorded malformed tool call exercises R0 without a model transport.
    record_malformed_result(&store, &mut subject, "[delegate]");
    assert!(
        execute_step(
            1,
            &[],
            &mut subject,
            &tokio_util::sync::CancellationToken::new()
        )
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(
        store
            .get_step(&subject.head.branch_id, first_id)
            .unwrap()
            .unwrap()
            .state,
        SubjectStepState::Retired
    );
    assert_eq!(subject.head.committed_step_no, 0);
    let correction = super::frozen_input(&store, &subject.step).unwrap();
    assert_ne!(correction.request_id, first_input.request_id);
    let correction_usage = registry.usage(&correction.request_id).unwrap();
    assert_eq!(correction_usage.sent, vec![item.clone()]);
    assert_eq!(
        correction_usage.seal_digest,
        subject.step.input_plan_ref.as_ref().unwrap().digest
    );
    drop((registry, subject, store));

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let mut restored = state(reopened, agent).unwrap();
    let registry = Arc::new(shenko_context_policy::ContributionRegistry::new());
    let _publication = restored.plugin_context.provide(registry.clone()).unwrap();
    restored.refresh_contributions().unwrap();
    assert_eq!(registry.usage(&first_input.request_id), Some(first_usage));
    assert_eq!(
        registry.usage(&correction.request_id),
        Some(correction_usage)
    );
    let registration = registry.register_publisher(item.source.clone());
    let ticket = registry.begin_publication(registration, &scope).unwrap();
    registry.publish(ticket, vec![item]).unwrap();
    assert!(registry.collect(&scope, 2).contributions.is_empty());
    assert_eq!(restored.step.state, SubjectStepState::Preparing);
}

// Window preparation runs on the blocking pool, so this case needs the same
// Tokio context the subject always has in production.
#[tokio::test]
async fn budget_projection_commits_window_and_keeps_unknown_call_verbatim() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let binding = handle.binding().clone();
    let mut capabilities = shenko_broker::request::ProviderCapabilities {
        binding: binding.clone(),
        max_context_tokens: None,
        vision: None,
    };
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities.clone()));
    subject.max_tokens = Some(10);
    // Reserve room for compacted history in addition to the actual mandatory
    // prefix. This is not a fourfold context expansion: compaction triggers at
    // 85% of the input window and the resulting window must beat the current
    // one by at least MIN_GAIN_RATIO (5%). With recent_ratio 0.1, the fixture's
    // current history is only about 84 tokens inside that 5% gain boundary;
    // a larger prompt/reserve would make the compacted candidate fail the gain
    // guard rather than expose the unresolved-call behavior under test. Keep
    // the reserve proportional so this narrow margin does not depend on the
    // prompt's incidental byte length. The policy's recent tail is
    // `recent_ratio` of the whole context (prefix included), so a quarter of
    // the prefix keeps the tail at most half of the reserve while the fixture
    // history stays large enough for old history to be dropped.
    let prefix = crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .expect("fixture projection must fit")
        .context
        .estimated_input_tokens
        .unwrap();
    let reserve = prefix / 4;
    // 放行门只看到按安全系数折算后的输入预算，所以对外通告值按余量放大，
    // 折算后仍是这里算出的 prefix + reserve + max_tokens。
    let reserved = subject.max_tokens.unwrap() as u32;
    capabilities.max_context_tokens = Some(advertised_for(prefix + reserve + reserved, reserved));
    subject = subject.with_model_capabilities(Some(capabilities.clone()));
    // Establish the final binding before the preparer captures its generation.
    crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .expect("fixture projection must fit");
    subject.previous_input_binding = Some(binding);
    subject.previous_input_tokens = Some(700);
    subject.previous_estimated_input_tokens = Some(1);
    subject
        .context_registry
        .install(Arc::new(shenko_compact_budget::BudgetCompact::new(
            // The larger context still needs a bounded tail that actually drops
            // old history; the behavior under test is preserving unresolved calls.
            shenko_compact_budget::BudgetConfig {
                trigger_ratio: 0.85,
                recent_ratio: 0.1,
                ..Default::default()
            },
        )))
        .expect("install budget compact");
    let call_id = EntityId::new();
    store
        .append_subject_raw_fact(
            &subject.head,
            EntityId::new(),
            "tool_call",
            &serde_json::json!({
                "v":1,"text":"unresolved fixture call", "call_id":call_id,
                "intent_id":EntityId::new(), "tool":"fixture", "args_ref":"unbound-fixture",
            }),
        )
        .unwrap();
    // The tail is a share of the whole context, so the fixture history is
    // sized from that same tail instead of a fixed text length: 18 units of a
    // third of the tail leave the oldest units outside the window for any
    // prompt length, which is what makes the compaction a real reduction.
    // 策略看到的输入预算与放行门一致：按安全系数折算后的那一个。
    let admitted = crate::context_projection::input_model_caps(&capabilities, 10).unwrap();
    let context = admitted.max_context;
    let tail = (context as f32 * 0.1) as u32;
    let unit_chars = (tail as usize / 3) * 4;
    let mut raw_ids = Vec::new();
    for index in 0..18 {
        let fact = store.append_subject_raw_fact(&subject.head, EntityId::new(),
            if index % 2 == 0 { "user" } else { "assistant" },
            &serde_json::json!({"v":1,"text":format!("history-{index}-{}", "x".repeat(unit_chars))})).unwrap();
        raw_ids.push(fact.event_id);
    }
    let history = shenko_context_policy::StoreHistory::new(
        store.clone(),
        EntityId(subject.head.branch_id.0),
        Arc::new(shenko_context_policy::estimate_tokens),
    );
    subject
        .context_registry
        .prepare_and_publish(
            &history,
            &shenko_context_policy::ModelCaps {
                model_id: capabilities.binding.model().into(),
                max_context: context,
                vision: None,
            },
            subject.previous_input_tokens.unwrap(),
        )
        .unwrap();
    let prepared = crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .expect("fixture projection must fit");
    assert!(prepared.context.trigger_budget_input_tokens.unwrap() > 700);
    assert_eq!(prepared.context.observed_input_tokens, Some(700));
    assert_eq!(prepared.context.reserved_output_tokens, 10);
    assert!(matches!(
        &prepared.context.selection,
        crate::context_projection::ContextSelection::Compacted { .. }
    ));
    let projected = prepared
        .payload
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            shenko_broker::request::InferencePart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        projected
            .iter()
            .any(|text| text.contains("context derivative/pointer"))
    );
    assert!(
        projected
            .iter()
            .any(|text| text.contains(&call_id.to_string()) && text.contains("Unknown"))
    );
    assert!(projected.iter().any(|text| text.contains("history-17-")));
    let source = &prepared.context.source;
    assert_eq!(source.leaf_seq, Some(19));
    let head = store.context_window_head(source.scope_id).unwrap().unwrap();
    assert_eq!(
        (head.window_id, u64::try_from(head.generation).unwrap()),
        (source.window_id, source.window_generation)
    );
    let persisted = store
        .session_events_range(source.scope_id, 0, i64::MAX)
        .unwrap();
    assert!(
        raw_ids
            .iter()
            .all(|id| persisted.iter().any(|event| event.event_id == *id))
    );
    assert_eq!(persisted[0].event_type, "tool_call");
    let profile = prepared.context.profile_digest.clone();
    let window_id = source.window_id;
    drop((subject, offline));
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let mut reopened = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    reopened.max_tokens = Some(10);
    let resumed = crate::context_projection::prepare_context(&mut reopened, &[])
        .unwrap()
        .expect("fixture projection must fit");
    assert_eq!(resumed.context.profile_digest, profile);
    assert_eq!(resumed.context.source.window_id, window_id);
    assert_eq!(
        resumed.context.source.model_generation,
        source.model_generation
    );
    assert_eq!(
        resumed.context.source.window_generation,
        source.window_generation
    );
    // Another output budget is another profile. The carried window was not
    // prepared for it, so a wanted preparation starts, as a first round.
    reopened.previous_window_id = Some(window_id);
    reopened.context_registry.install(Arc::new(MispricedPointerPolicy::with_recompaction(16, 1)))?;
    reopened.max_tokens = Some(9);
    let rebound = crate::context_projection::prepare_context(&mut reopened, &[])
        .unwrap()
        .expect("fixture projection must fit");
    assert_ne!(rebound.context.source.window_id, window_id);
    assert!(matches!(rebound.context.selection,
        crate::context_projection::ContextSelection::Preparing { .. }));
    assert_eq!(store.subject_context_recompactions(&reopened.head.branch_id, reopened.step.step_id, 0)?, 0);
    crate::context_projection::stop_context_preparer(&mut reopened).await;
    drop((reopened, offline));
    Ok(())
}

#[test]
fn retained_calibrated_budget_over_limit_blocks_dispatch() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let binding = handle.binding().clone();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(shenko_broker::request::ProviderCapabilities {
            binding: binding.clone(),
            max_context_tokens: Some(1000),
            vision: None,
        }));
    subject.max_tokens = Some(10);
    subject.previous_input_binding = Some(binding);
    subject.previous_input_tokens = Some(1000);
    subject.previous_estimated_input_tokens = Some(1);
    let error = crate::context_projection::prepare_context(&mut subject, &[])
        .err()
        .expect("calibrated over-budget retention must be rejected");
    // The immutable material of this request (the compiled prompt and tool
    // envelope) already exceeds the admitted input budget, so no policy window
    // could make the calibrated payload fit: the capacity refusal names the
    // material and the budget instead of reporting a missing policy.
    assert!(
        matches!(&error, ShenkoError::Conflict(message)
            if message.contains("immutable input budget") && message.contains("693")),
        "{error:?}"
    );
    assert_eq!(subject.step.state, SubjectStepState::Planned);
    assert_eq!(subject.step.active_request_id, None);
    drop(offline);
    Ok(())
}

#[tokio::test]
async fn budget_fresh_batch_survives_uncommitted_reopen_and_successful_s1() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        // 放行门只看到按安全系数折算后的输入预算；通告值按余量放大后，
        // 折算结果是 5600 输入预算（随当前工具目录大小调整的夹具参数，下方断言不变）。
        max_context_tokens: Some(advertised_for(5600, 10)),
        vision: None,
    };
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities.clone()));
    subject.max_tokens = Some(10);
    // The fixture's history must fit the window TOGETHER WITH the subject's
    // own prompt: this test is about a fresh batch surviving a reopen, not
    // about a particular amount of history. The count is a fixture
    // parameter; the assertions below are the contract.
    for index in 0..5 {
        store
            .append_subject_raw_fact(
                &subject.head,
                EntityId::new(),
                "user",
                &serde_json::json!({"v":1,"text":format!("old-{index}-{}", "x".repeat(400))}),
            )
            .unwrap();
    }
    let events: Vec<_> = (0..12)
        .map(|index| shenko_types::inbox::InboxEvent {
            event_id: EntityId::new(),
            kind: shenko_types::inbox::InboxEventKind::Message,
            payload: serde_json::json!({"content":format!("fresh-{index}-{}", "z".repeat(80))}),
            source: "batch-fixture".into(),
            created_at: chrono::Utc::now(),
        })
        .collect();
    let initial = crate::context_projection::prepare_context(&mut subject, &events)
        .unwrap()
        .expect("fixture projection must fit");
    subject
        .context_registry
        .install(Arc::new(shenko_compact_budget::BudgetCompact::new(
            shenko_compact_budget::BudgetConfig {
                trigger_ratio: 0.1,
                recent_ratio: 0.01,
                ..Default::default()
            },
        )))
        .expect("install budget compact");
    // 策略看到的输入预算与放行门一致：按安全系数折算后的那一个。
    let admitted = crate::context_projection::input_model_caps(&capabilities, 10).unwrap();
    let history = shenko_context_policy::StoreHistory::new(
        store.clone(),
        EntityId(subject.head.branch_id.0),
        Arc::new(shenko_context_policy::estimate_tokens),
    );
    subject
        .context_registry
        .prepare_and_publish(
            &history,
            &shenko_context_policy::ModelCaps {
                model_id: capabilities.binding.model().into(),
                max_context: admitted.max_context,
                vision: None,
            },
            initial.context.budget_input_tokens.unwrap(),
        )
        .unwrap();
    // Shutdown before S0 must refuse sealing a new step.
    let pre_close = tokio_util::sync::CancellationToken::new();
    pre_close.cancel();
    assert!(execute_step(1, &events, &mut subject, &pre_close).await.unwrap().is_none());
    let (_, still_planned) = store.load_subject(agent).unwrap();
    assert_eq!(still_planned.state, SubjectStepState::Planned);
    assert!(still_planned.input_plan_ref.is_none());

    // Interrupt deterministically right after S0 seals (BeforeInference),
    // before broker dispatch or S1. No input may be disposed just because
    // the window has committed a compact derivative.
    struct CancelAfterS0Hook {
        token: tokio_util::sync::CancellationToken,
        armed: Arc<std::sync::atomic::AtomicBool>,
    }
    #[async_trait::async_trait]
    impl HookHandler for CancelAfterS0Hook {
        async fn handle(&self, _payload: &HookPayload) -> anyhow::Result<HookResult> {
            if self.armed.load(std::sync::atomic::Ordering::SeqCst) {
                self.token.cancel();
            }
            Ok(HookResult::NoChange)
        }
    }
    let close = tokio_util::sync::CancellationToken::new();
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let hooks = Arc::new(HookRegistry::new());
    hooks
        .declare_point(HookPointContract::standard(HookPointId::SUBJECT_BEFORE_INFERENCE))
        .unwrap();
    let hook_artifact = shenko_types::object::Digest::blake3(b"test:hook/cancel-after-s0".as_slice());
    let _hook_reg = hooks
        .register(HookEntry::new(
            HookSpec {
                hook_id: EntityId::new(),
                plugin_id: EntityId::new(),
                point: HookPointId::SUBJECT_BEFORE_INFERENCE,
                name: "cancel-after-s0".into(),
                schema_version: HOOK_SCHEMA_VERSION,
                point_major: STANDARD_HOOK_POINT_MAJOR,
                implementation: shenko_types::object::VersionedRef {
                    artifact: shenko_types::object::ArtifactRef {
                        digest: hook_artifact.clone(),
                        locator: "test:hook/cancel-after-s0".into(),
                    },
                    symbol: "hook.cancel_after_s0.handle".into(),
                    schema: shenko_types::object::SchemaRef {
                        name: "hook-payload-v1".into(),
                        major: HOOK_SCHEMA_VERSION,
                        digest: hook_artifact,
                    },
                },
                after: vec![],
                before: vec![],
                requires: vec![],
                possible_model_call: false,
                deterministic: false,
            },
            Arc::new(CancelAfterS0Hook {
                token: close.clone(),
                armed: armed.clone(),
            }),
        ))
        .unwrap();
    subject = subject.with_hooks(hooks.clone());
    assert!(execute_step(1, &events, &mut subject, &close).await.unwrap().is_none());
    assert!(close.is_cancelled(), "BeforeInference sync point must trigger after S0");
    armed.store(false, std::sync::atomic::Ordering::SeqCst);
    let frozen = super::frozen_input(&store, &subject.step).unwrap();
    assert!(matches!(
        frozen.context.selection,
        crate::context_projection::ContextSelection::Compacted { .. }
    ));
    assert!(
        frozen.context.budget_input_tokens.unwrap()
            <= admitted.max_context
    );
    let text = frozen
        .payload
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter_map(|part| match part {
            shenko_broker::request::InferencePart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("context derivative/pointer"));
    let mut previous = 0;
    for event in &events {
        let body = event.payload["content"].as_str().unwrap();
        let position = text
            .find(body)
            .expect("every acknowledged input needs its first body presentation");
        assert!(position >= previous);
        previous = position;
        assert!(
            store
                .event_disposition_commit(agent, event.event_id)
                .unwrap()
                .is_none()
        );
    }
    let raw_ids = frozen.context.source.input_raw_event_ids.clone();
    assert_eq!(raw_ids.len(), events.len());
    let sealed_payload = serde_json::to_vec(&frozen.payload).unwrap();
    drop((subject, offline, store));
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let mut subject = state(store.clone(), agent).unwrap();
    let resumed = super::frozen_input(&store, &subject.step).unwrap();
    assert_eq!(resumed.events, events);
    assert_eq!(resumed.context.source.input_raw_event_ids, raw_ids);
    assert_eq!(
        serde_json::to_vec(&resumed.payload).unwrap(),
        sealed_payload
    );
    // Feed the same durable result boundary used by recovery: this fixture
    // exercises real S1, not a live provider or network claim. The decision is
    // one offered dispose tool call per input, recorded as the provider
    // returned it.
    let acknowledged = events
        .iter()
        .map(|event| {
            format!(
                "[dispose] {}",
                serde_json::json!({"event_id":event.event_id,"disposition":"acknowledged"})
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    record_result(
        &store,
        &mut subject,
        &format!("batch understood\n{acknowledged}"),
    );
    execute_step(
        1,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(subject.head.committed_step_no, 1);
    for event in &events {
        assert!(
            store
                .event_disposition_commit(agent, event.event_id)
                .unwrap()
                .is_some()
        );
    }
    let raw = store
        .session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)
        .unwrap();
    let retained: Vec<_> = raw
        .iter()
        .filter(|record| raw_ids.contains(&record.event_id))
        .collect();
    assert_eq!(
        retained
            .iter()
            .map(|record| record.event_id)
            .collect::<Vec<_>>(),
        raw_ids
    );
    for (record, event) in retained.iter().zip(&events) {
        let staged: serde_json::Value = serde_json::from_str(&record.data).unwrap();
        assert_eq!(staged["inbox_event"]["payload"], event.payload);
    }
    Ok(())
}

fn project_with_counter(
    store: &Arc<Store>,
    scope: EntityId,
    count: impl Fn(&str) -> u32 + Send + Sync + 'static,
) -> Result<crate::context_projection::StableProjection, ShenkoError> {
    use crate::context_projection::{BoundedHistory, IDLE_CONTINUATION_PROMPT, PayloadProjectionOptions, project_payload_stable};
    use shenko_context_policy::{CommittedWindow, StoreHistory, WindowLedger};
    let history = StoreHistory::new(store.clone(), scope, Arc::new(count));
    project_payload_stable(store, scope, (&CommittedWindow::genesis(), &WindowLedger::default()),
        &BoundedHistory::capture(&history)?, "fixture".into(), &[], PayloadProjectionOptions {
            caps: None, max_tokens: Some(10), idle_text: Some(IDLE_CONTINUATION_PROMPT),
            message_timestamps: true, native_history_reasoning: false, native_history_tools: false,
            max_fresh_input_tokens: None,
        })
}

#[tokio::test]
async fn unrelated_execution_writes_allow_projection_and_s0() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let scope = EntityId(subject.head.branch_id.0);
    let referenced = EntityId::new();
    store.append_subject_raw_fact(&subject.head, EntityId::new(), "tool_call", &serde_json::json!({
        "v":1, "text":"pending", "call_id":"provider-id", "intent_id":referenced, "tool":"fixture"
    }))?;
    let other = EntityId::new();
    let task = EntityId::new();
    let operation = EntityId::new();
    let path = dir.join("store.db");
    let conn = rusqlite::Connection::open(&path)?;
    conn.execute("INSERT INTO subject_intents(intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,created_seq,updated_seq)
        VALUES(?1,?2,?3,'delegation','fixture','{}','fixture','ready',1,1)",
        [task.to_string(), EntityId::new().to_string(), other.to_string()])?;
    conn.execute("INSERT INTO tasks(task_id,data,updated_commit_seq) VALUES(?1,'{}',1)", [task.to_string()])?;
    conn.execute("INSERT INTO operations(operation_id,data,updated_commit_seq) VALUES(?1,?2,1)",
        [operation.to_string(), serde_json::json!({"task_id":task}).to_string()])?;
    conn.execute("INSERT INTO task_results(result_id,task_id,agent_id,kind,data,commit_seq) VALUES(?1,?2,?3,'native_child','{}',1)",
        [EntityId::new().to_string(), task.to_string(), other.to_string()])?;
    let advance = move || {
        let conn = rusqlite::Connection::open(&path).unwrap();
        for _ in 0..8 {
            for sql in [
                "UPDATE subject_intents SET revision=revision+1 WHERE intent_id=?1",
                "UPDATE tasks SET record_revision=record_revision+1 WHERE task_id=?1",
                "UPDATE operations SET record_revision=record_revision+1 WHERE json_extract(data,'$.task_id')=?1",
                "UPDATE task_results SET commit_seq=commit_seq+1 WHERE task_id=?1",
            ] {
                assert_eq!(conn.execute(sql, [task.to_string()]).unwrap(), 1);
            }
        }
    };
    // 在读取原件时交错写入，避免依赖线程调度或投影耗时。
    let quiet = project_with_counter(&store, scope, shenko_context_policy::estimate_tokens)?;
    let before = store.context_execution_changes(None)?.0;
    let write = advance.clone();
    let racing = project_with_counter(&store, scope, move |text| {
        write();
        shenko_context_policy::estimate_tokens(text)
    });
    assert!(store.context_execution_changes(None)?.0 >= before + 32);
    let step = sealed_preparing_step(&mut subject, &[], false);
    advance();
    let admission = store.upsert_step(&step, &subject.head, RecordRevision(0));
    assert!(racing.is_ok() && admission.is_ok(), "projection={:?}, S0={admission:?}", racing.as_ref().err());
    assert_eq!(serde_json::to_vec(&quiet.payload)?, serde_json::to_vec(&racing?.payload)?);
    subject.step = step;
    commit_output(&store, &mut subject, 1, &[], "完成。").await;
    assert_eq!(store.load_subject(agent)?.0.committed_step_no, 1);
    Ok(())
}

#[test]
fn newly_bound_intent_and_unprojected_history_reject_stale_s0() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let intent = EntityId::new();
    store.append_subject_raw_fact(&subject.head, EntityId::new(), "tool_call", &serde_json::json!({
        "v":1, "call_id":"provider-id", "intent_id":intent, "tool":"fixture"
    }))?;
    let step = sealed_preparing_step(&mut subject, &[], false);
    // The plan names its history and leaves out what that history depends on.
    let sealed = super::frozen_input(&store, &step)?;
    assert_eq!(sealed.context.source.execution_bindings, None);
    let mut listed = sealed;
    listed.context.source.execution_bindings = Some([intent.to_string()].into());
    let mut listed_step = step.clone();
    listed_step.input_plan_ref = Some(super::seal_step_object(&store, step.step_no,
        &serde_json::to_vec(&listed)?, "application/json", "input_plans", "subject_step_input", 14)?);
    let mut batch = shenko_types::store::WriteBatch::new();
    batch.operation_upserts.push(fixture_operation_record(&store, EntityId::new(), subject.head.committed_at)?);
    store.commit(batch)?;
    // A handle that has not projected this history refuses any execution
    // write; a plan that still lists its dependencies needs no memory.
    let reopened = Store::open(dir.join("store.db"), dir.join("cas"))?;
    assert!(matches!(reopened.upsert_step(&step, &subject.head, RecordRevision(0)),
        Err(ShenkoError::ResnapshotRequired { reason }) if reason.contains("execution facts")));
    // 首次写入的新操作通过 task_id 命中已投影的意图，operation_id 和提供者 ID 均不同。
    let mut operation = fixture_operation_record(&store, EntityId::new(), subject.head.committed_at)?;
    operation.task_id = intent;
    let mut batch = shenko_types::store::WriteBatch::new();
    batch.operation_upserts.push(operation);
    store.commit(batch)?;
    for step in [&step, &listed_step] {
        assert!(matches!(store.upsert_step(step, &subject.head, RecordRevision(0)),
            Err(ShenkoError::ResnapshotRequired { reason }) if reason.contains("execution facts")));
    }
    Ok(())
}

#[test]
fn execution_commit_during_projection_is_rejected() {
    let (_dir, store, agent) = fixture();
    let (head, _) = store.load_subject(agent).unwrap();
    let scope = EntityId(head.branch_id.0);
    store
        .append_subject_raw_fact(
            &head,
            EntityId::new(),
            "user",
            &serde_json::json!({"v":1,"text":"source"}),
        )
        .unwrap();
    // The history references this call; it starts unresolved.
    let call = EntityId::new();
    store
        .append_subject_raw_fact(
            &head,
            EntityId::new(),
            "tool_call",
            &serde_json::json!({
                "v":1,"text":"fixture call","call_id":call,
                "operation_id":call,"tool":"fixture","args_ref":"fixture",
            }),
        )
        .unwrap();
    let mut batch = shenko_types::store::WriteBatch::new();
    let mut operation = fixture_operation_record(&store, call, head.committed_at).unwrap();
    batch.operation_upserts.push(operation.clone());
    store.commit(batch).unwrap();
    let before = store.current_commit_seq().unwrap();
    let revision = store.context_execution_changes(None).unwrap().0;
    let project = |batch| {
        let mutation = std::sync::Mutex::new(Some(batch));
        let writer = store.clone();
        project_with_counter(&store, scope, move |text| {
            if let Some(batch) = mutation.lock().unwrap().take() {
                writer.commit(batch).unwrap();
            }
            shenko_context_policy::estimate_tokens(text)
        })
    };
    project(shenko_types::store::WriteBatch::new()).expect("a concurrent log-only commit must not invalidate the projection");
    assert_eq!(store.current_commit_seq().unwrap(), before + 1);
    assert_eq!(store.context_execution_changes(None).unwrap().0, revision);

    let mut subject = state(store.clone(), agent).unwrap();
    let step = sealed_preparing_step(&mut subject, &[], false);
    let input = super::frozen_input(&store, &step).unwrap();
    assert!(input.context.unfinished_call_ids.contains(&call.to_string()));
    let before = store.current_commit_seq().unwrap();
    let mut batch = shenko_types::store::WriteBatch::new();
    operation.record_revision = RecordRevision(1);
    operation.state = shenko_types::operation::OperationState::Resolved;
    operation.outcome = Some(shenko_types::operation::OperationOutcome::Succeeded);
    operation.effect_status = shenko_types::operation::EffectStatus::Complete;
    batch.operation_upserts.push(operation);
    let error = project(batch).err().expect("the referenced call resolved mid-projection");
    assert!(matches!(error, ShenkoError::ResnapshotRequired { .. }));
    // The mutation really landed: both the log and the clock advanced.
    assert_eq!(store.current_commit_seq().unwrap(), before + 1);
    let (current, changed) = store.context_execution_changes(Some(revision)).unwrap();
    assert_eq!(current, revision + 1);
    assert!(changed.contains(&call.to_string()));
    // The same write also landed between the earlier projection and its CAS.
    assert!(matches!(store.upsert_step(&step, &head, RecordRevision(0)),
        Err(ShenkoError::ResnapshotRequired { reason }) if reason.contains("execution facts")));
    assert_eq!(store.load_subject(agent).unwrap().1.state, SubjectStepState::Planned);
}

#[test]
fn staged_append_reprojects_both_inputs_on_the_same_planned_step() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let (first, second) = (message("first"), message("second"));
    let stale = sealed_preparing_step(&mut subject, std::slice::from_ref(&first), false);
    store.stage_subject_inputs(&subject.head, &subject.step, &[shenko_store::SubjectHistoryInput {
        event_id: second.event_id,
        event_type: "user".into(),
        data: serde_json::json!({"v":1, "text":"second", "inbox_event":&second}),
    }])?;
    assert!(matches!(store.upsert_step(&stale, &subject.head, RecordRevision(0)),
        Err(ShenkoError::ResnapshotRequired { .. })));
    let fresh = sealed_preparing_step(&mut subject, &[], false);
    store.upsert_step(&fresh, &subject.head, RecordRevision(0))?;
    let (_, admitted) = store.load_subject(agent)?;
    assert_eq!(admitted.step_id, stale.step_id);
    assert_eq!(super::frozen_input(&store, &admitted)?.events, [first, second]);
    Ok(())
}

#[tokio::test]
async fn s0_rejects_settlement_of_the_last_shown_obligation() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    commit_output(&store, &mut subject, 1, &[],
        r#"[obligation] {"description":"check the result","resume_condition":"when ready"}"#).await;
    let stale = sealed_preparing_step(&mut subject, &[], false);
    let shown = super::frozen_input(&store, &stale)?.obligations;
    assert_eq!(shown.len(), 1);
    // Peer settlement updates the obligation independently of the execution clock.
    let conn = rusqlite::Connection::open(dir.join("store.db"))?;
    assert_eq!(conn.execute("UPDATE subject_obligations SET state='completed' WHERE obligation_id=?1",
        [shown[0].obligation_id.to_string()])?, 1);
    assert!(matches!(store.upsert_step(&stale, &subject.head, RecordRevision(0)),
        Err(ShenkoError::ResnapshotRequired { reason }) if reason.contains("obligation frontier")));
    let fresh = sealed_preparing_step(&mut subject, &[], false);
    store.upsert_step(&fresh, &subject.head, RecordRevision(0))?;
    assert!(super::frozen_input(&store, &fresh)?.obligations.is_empty());
    Ok(())
}

#[test]
fn leaf_append_between_projection_and_seal_stays_retryable() {
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let step = sealed_preparing_step(&mut subject, &[], false);
    store
        .append_subject_raw_fact(
            &subject.head,
            EntityId::new(),
            "user",
            &serde_json::json!({"v":1,"text":"landed between projection and seal"}),
        )
        .unwrap();
    // The leaf-mismatch branch of the admission check must stay retryable:
    // a plain conflict here reaches loop_runner's break Err and exits the
    // subject loop instead of letting it reproject.
    let error = store
        .upsert_step(&step, &subject.head, RecordRevision(0))
        .unwrap_err();
    assert!(matches!(error, ShenkoError::ResnapshotRequired { .. }));
    // The loop's next pass reprojects instead of exiting: a fresh seal of
    // the same step is admitted, late facts intact.
    let fresh = sealed_preparing_step(&mut subject, &[], false);
    store
        .upsert_step(&fresh, &subject.head, RecordRevision(0))
        .unwrap();
    let (_, current) = store.load_subject(agent).unwrap();
    assert_eq!(current.state, SubjectStepState::Preparing);
    let input = super::frozen_input(&store, &current).unwrap();
    assert!(
        serde_json::to_string(&input.payload)
            .unwrap()
            .contains("landed between projection and seal")
    );
}

/// The seal's watermark above the live clock is a rollback (for example the
/// database was restored from an older copy): the tx read fails closed and
/// the seal is rejected instead of trusted to describe facts that no longer
/// exist.
#[test]
fn sealed_watermark_above_the_live_clock_fails_closed() {
    let (dir, store, agent) = fixture();
    // Move the clock the way an execution write would, then seal at that
    // revision.
    let conn = rusqlite::Connection::open(dir.join("store.db")).unwrap();
    conn.execute(
        "UPDATE context_execution_clock SET revision=3 WHERE singleton=1",
        [],
    )
    .unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let step = sealed_preparing_step(&mut subject, &[], false);
    let sealed = super::frozen_input(&store, &step).unwrap();
    assert_eq!(sealed.context.source.execution_revision, Some(3));
    // The database was restored from an older copy: the live clock is below
    // the sealed watermark.
    conn.execute(
        "UPDATE context_execution_clock SET revision=1 WHERE singleton=1",
        [],
    )
    .unwrap();
    let error = store
        .upsert_step(&step, &subject.head, RecordRevision(0))
        .unwrap_err();
    let ShenkoError::ResnapshotRequired { reason } = error else {
        panic!("rollback must fail closed: {error:?}");
    };
    assert!(reason.contains("rolled back"), "unexpected reason: {reason}");
    let (_, current) = store.load_subject(agent).unwrap();
    assert_eq!(current.state, SubjectStepState::Planned);
}

/// A plan sealed by an older binary carries no watermark: the legacy global
/// commit-log equation still gates its admission, and a log advance - even
/// one that touches no execution fact - rejects it.
#[test]
fn legacy_plan_without_watermark_keeps_the_global_equation() {
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let step = sealed_preparing_step(&mut subject, &[], false);
    // Downgrade the sealed plan to the legacy shape: no execution watermark.
    let mut legacy = serde_json::to_value(super::frozen_input(&store, &step).unwrap()).unwrap();
    legacy["context"].as_object_mut().unwrap().remove("obligation_frontier_digest");
    legacy["context"]["source"]
        .as_object_mut()
        .unwrap()
        .remove("execution_revision");
    let mut legacy_step = step.clone();
    legacy_step.input_plan_ref = Some(super::seal_step_object(
        &store,
        step.step_no,
        &serde_json::to_vec(&legacy).unwrap(),
        "application/json",
        "input_plans",
        "subject_step_input",
        14,
    )
    .unwrap());
    // The log advances without touching any execution fact.
    store
        .commit(shenko_types::store::WriteBatch::new())
        .unwrap();
    let error = store
        .upsert_step(&legacy_step, &subject.head, RecordRevision(0))
        .unwrap_err();
    let ShenkoError::ResnapshotRequired { reason } = error else {
        panic!("legacy plan must keep the global equation: {error:?}");
    };
    assert!(reason.contains("source commit"), "unexpected reason: {reason}");
    let (_, current) = store.load_subject(agent).unwrap();
    assert_eq!(current.state, SubjectStepState::Planned);
}

/// A fully-formed execution-ledger record for `operation_id`. The operations
/// table is one of the five the context clock indexes, so committing this is
/// how a test moves the watermark a real call resolution would.
fn fixture_operation_record(
    store: &Store,
    operation_id: EntityId,
    prepared_commit: CommitRef,
) -> anyhow::Result<OperationRecord> {
    let object = store
        .cas
        .seal_object(b"fixture call evidence", "text/plain", "fixture", "text", 1)?
        .object;
    let contract = shenko_types::operation::OperationContractRef {
        plugin_id: EntityId::new(),
        artifact_digest: object.digest.clone(),
        contract_digest: object.digest.clone(),
        receipt_reader_ref: shenko_types::object::VersionRef {
            artifact: shenko_types::object::ArtifactRef {
                digest: object.digest.clone(),
                locator: object.locator.clone(),
            },
            symbol: "fixture".into(),
            schema: object.codec.clone(),
        },
    };
    Ok(OperationRecord {
        record_schema_version: 1,
        operation_id,
        record_revision: RecordRevision(0),
        task_id: EntityId::new(),
        logical_key: "fixture-call".into(),
        operation_name: "fixture".into(),
        input_schema_version: 1,
        output_schema_version: 1,
        input_digest: object.digest.clone(),
        final_input_ref: object.clone(),
        contract_ref: contract,
        resource_bindings_ref: object.clone(),
        authority_ref: shenko_types::operation::AuthorityRef {
            delegation_id: EntityId::new(),
            delegation_revision: RecordRevision(0),
            decision_ref: EntityId::new(),
        },
        acceptance_predicate_ref: object.clone(),
        retry_contract_ref: object,
        checkpoint_scope_ref: None,
        state: shenko_types::operation::OperationState::InFlight,
        outcome: None,
        outcome_conflict: false,
        effect_status: shenko_types::operation::EffectStatus::Unknown,
        retry_of: None,
        compensates: None,
        possible_duplicate_of: Vec::new(),
        prepared_commit,
        evidence_through: None,
    })
}

#[tokio::test]
async fn oversized_fresh_batch_stays_pending_across_reopen() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(1000),
        vision: None,
    };
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities.clone()));
    subject.max_tokens = Some(10);
    subject
        .context_registry
        .install(Arc::new(shenko_compact_budget::BudgetCompact::new(
            shenko_compact_budget::BudgetConfig {
                trigger_ratio: 0.1,
                recent_ratio: 0.01,
                ..Default::default()
            },
        )))
        .expect("install budget compact");
    let events: Vec<_> = (0..12).map(|index| shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(), kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({"content":format!("oversized-{index}-{}", "q".repeat(800))}),
        source: "batch-fixture".into(), created_at: chrono::Utc::now(),
    }).collect();
    let cancel = tokio_util::sync::CancellationToken::new();
    // The whole fresh batch is immutable material that alone exceeds the
    // admitted input budget, so the request is refused before any strategy is
    // asked for a window; the pending inputs stay verbatim either way.
    let error = execute_step(1, &events, &mut subject, &cancel)
        .await
        .err()
        .context("the immutable fresh batch exhausts the context")?;
    assert!(
        matches!(&error, ShenkoError::Conflict(message)
            if message.contains("immutable input budget")),
        "{error:?}"
    );
    let error = execute_step(1, &[], &mut subject, &cancel)
        .await
        .err()
        .unwrap();
    assert!(matches!(error, ShenkoError::Conflict(_)));
    assert!(subject.step.input_plan_ref.is_none());
    let pending = store
        .stage_subject_inputs(&subject.head, &subject.step, &[])
        .unwrap();
    let original: Vec<_> = pending
        .iter()
        .map(|record| (record.event_id, record.data.clone()))
        .collect();
    assert_eq!(original.len(), events.len());
    drop((subject, offline, store));
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    subject.max_tokens = Some(10);
    let pending = store
        .stage_subject_inputs(&subject.head, &subject.step, &[])
        .unwrap();
    assert_eq!(
        pending
            .iter()
            .map(|record| (record.event_id, record.data.clone()))
            .collect::<Vec<_>>(),
        original
    );
    assert!(crate::context_projection::prepare_context(&mut subject, &[]).is_err());
    assert_eq!(subject.step.state, SubjectStepState::Planned);
    for event in &events {
        assert!(
            store
                .event_disposition_commit(agent, event.event_id)
                .unwrap()
                .is_none()
        );
    }
    drop(offline);
    Ok(())
}

/// 生产死锁的回归：一批大图让 fresh input 单独超出可用上下文。fresh 原始
/// 图像是不可压缩材料（位于每个策略窗口之外），门必须通过省略超出剩余
/// 空间的最早 fresh 图像并重新投影来恢复，而不是永久 `no dispatch`。
#[tokio::test]
async fn retained_fresh_image_bounds_even_a_text_only_history_candidate() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (_offline, handle) = shenko_broker::broker::Broker::offline()?;
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(65536),
        vision: Some(shenko_broker::request::ProviderVisionCaps {
            max_image_context: 12288, patch_px: 14,
            max_images_per_request: Some(1), video_clip_frames: None,
        }),
    };
    let mut subject = state(store.clone(), agent)?.with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    subject.max_tokens = Some(64);
    store.append_subject_raw_fact(&subject.head, EntityId::new(), "user",
        &serde_json::json!({"v":1,"text":"x".repeat(200_000)}))?;
    let (policy, offered) = OfferedCapacityPolicy::new();
    subject.context_registry.install(policy)?;
    let attachment = store.seal_web_attachment(&image_png(420, 420, 7), "fresh.png", "image/png")?;
    let mut event = message("new image");
    event.payload["attachment_refs"] = serde_json::json!([attachment]);
    admit_web_event(&store, agent, "fresh-room", &event);
    let cancel = tokio_util::sync::CancellationToken::new();
    assert!(crate::context_projection::prepare_context(&mut subject, &[event])?.is_none());
    crate::context_projection::wait_for_context_preparer(&mut subject, &cancel).await;
    let prepared = crate::context_projection::prepare_context(&mut subject, &[])?
        .context("a text window leaves room for the retained fresh picture")?;
    assert_eq!(prepared.context.payload_layout.as_ref().unwrap().vision_tokens, 900);
    assert!(prepared.context.budget_input_tokens.unwrap() <= 12288 - 64);
    assert!(offered.lock().unwrap()[0] <= 12288 - 64 - 900);
    Ok(())
}

#[tokio::test]
async fn immutable_fresh_image_overrun_recovers_by_omitting_oldest_images() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let max_context_tokens = 20_480_u32;
    let max_tokens = 64_u64;
    // 输入准入保留 (context - reserved output) 的 7/10；带图像时可用上下
    // 文取 image_request_context。
    let admitted = ((u64::from(max_context_tokens) - max_tokens) * 7 / 10) as u32;
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(max_context_tokens),
        vision: Some(shenko_broker::request::ProviderVisionCaps {
            max_image_context: max_context_tokens,
            patch_px: 14,
            max_images_per_request: Some(5),
            video_clip_frames: None,
        }),
    };
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    subject.max_tokens = Some(max_tokens);
    // 六张 840x840 图像按 patch_px 14 各计 60*60 = 3600 tokens：21600
    // tokens 的 fresh 视觉材料单独超出准入的 14291，且 fresh 原始体位于
    // 每个策略窗口之外。
    let mut events = Vec::new();
    for index in 0..6_u8 {
        let attachment = store
            .seal_web_attachment(&image_png(840, 840, index), &format!("p{index}.png"), "image/png")
            .unwrap();
        let mut event = message(&format!("图片事件 {index}"));
        event.payload["attachment_refs"] = serde_json::json!([attachment]);
        admit_web_event(&store, agent, &format!("img-overrun-{index}"), &event);
        events.push(event);
    }
    let prepared = crate::context_projection::prepare_context(&mut subject, &events)
        .expect("immutable image overrun must recover by omitting older images")
        .expect("the reduced fresh material must fit the admitted context");
    assert_eq!(prepared.events.len(), 6, "every pending input stays presented");
    let image_count = prepared
        .payload
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter(|part| part.is_visual())
        .count();
    assert!(
        (1..6).contains(&image_count),
        "some but not all fresh images must survive: {image_count}"
    );
    let message_with = |needle: &str| {
        prepared
            .payload
            .messages
            .iter()
            .find(|message| {
                message.parts.iter().any(|part| {
                    matches!(part, shenko_broker::request::InferencePart::Text { text } if text.contains(needle))
                })
            })
            .unwrap_or_else(move || panic!("event text {needle} must be presented"))
    };
    assert!(
        !message_with("图片事件 0").parts.iter().any(|part| part.is_visual()),
        "the oldest fresh image must be omitted"
    );
    assert!(
        message_with("图片事件 5").parts.iter().any(|part| part.is_visual()),
        "the newest fresh image must be retained"
    );
    assert!(
        prepared
            .payload
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .any(|part| matches!(part, shenko_broker::request::InferencePart::Text { text } if text.contains("这轮上下文篇幅不够放进全部图片"))),
        "budget omission notice must be present"
    );
    // 预算门未被弱化：投影估算保持在准入上下文之内。
    assert!(
        prepared.context.estimated_input_tokens.unwrap_or(u32::MAX) <= admitted,
        "projected estimate must stay within the admitted budget"
    );
    drop(offline);
    Ok(())
}

/// 「store 变化必须重算」：图像预算决策是投影期产物，必须从当前 store
/// 重新推导。首批大图恢复后追加第二批，下一次投影必须针对全部暂存输入
/// 重算——保留集反映新的材料（最新图像来自第二批），首批的“最新”不再
/// 保留，而不是沿用上一次投影的决策。
#[tokio::test]
async fn image_budget_recomputes_when_new_inputs_change_the_store() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let max_context_tokens = 20_480_u32;
    let max_tokens = 64_u64;
    let admitted = ((u64::from(max_context_tokens) - max_tokens) * 7 / 10) as u32;
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(max_context_tokens),
        vision: Some(shenko_broker::request::ProviderVisionCaps {
            max_image_context: max_context_tokens,
            patch_px: 14,
            max_images_per_request: Some(5),
            video_clip_frames: None,
        }),
    };
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    subject.max_tokens = Some(max_tokens);
    let image_events = |base: u8| -> Vec<shenko_types::inbox::InboxEvent> {
        (0..6_u8)
            .map(|index| {
                let id = base + index;
                let attachment = store
                    .seal_web_attachment(&image_png(840, 840, id), &format!("p{id}.png"), "image/png")
                    .unwrap();
                let mut event = message(&format!("图片事件 {id}"));
                event.payload["attachment_refs"] = serde_json::json!([attachment]);
                admit_web_event(&store, agent, &format!("img-recompute-{id}"), &event);
                event
            })
            .collect()
    };
    let first_batch = image_events(0);
    let first = crate::context_projection::prepare_context(&mut subject, &first_batch)
        .expect("first batch must recover by omitting older images")
        .expect("the reduced fresh material must fit the admitted context");
    assert_eq!(first.events.len(), 6);
    // 第二批到达：store 变化（追加暂存输入），下一次投影必须重算。
    let second_batch = image_events(6);
    let second = crate::context_projection::prepare_context(&mut subject, &second_batch)
        .expect("the enlarged batch must recover by omitting older images")
        .expect("the reduced fresh material must fit the admitted context");
    assert_eq!(second.events.len(), 12, "every pending input stays presented");
    let message_with = |needle: &str| {
        second
            .payload
            .messages
            .iter()
            .find(|message| {
                message.parts.iter().any(|part| {
                    matches!(part, shenko_broker::request::InferencePart::Text { text } if text.contains(needle))
                })
            })
            .unwrap_or_else(|| panic!("event text {needle} must be presented"))
    };
    // 重算证明：首批的“最新”（图片事件 5）在扩大的批次中不再保留，而
    // 新的最新（图片事件 11）被保留——决策来自当前 store，不是缓存。
    assert!(
        !message_with("图片事件 5").parts.iter().any(|part| part.is_visual()),
        "the first batch's newest image must be recomputed out"
    );
    assert!(
        message_with("图片事件 11").parts.iter().any(|part| part.is_visual()),
        "the new newest image must be retained"
    );
    assert!(
        second.context.estimated_input_tokens.unwrap_or(u32::MAX) <= admitted,
        "projected estimate must stay within the admitted budget"
    );
    // 恢复只发生在投影层：暂存输入仍 verbatim，没有密封或处置。
    assert_eq!(subject.step.state, SubjectStepState::Planned);
    for event in second.events.iter().chain(first_batch.iter()) {
        assert!(
            store
                .event_disposition_commit(agent, event.event_id)
                .unwrap()
                .is_none()
        );
    }
    drop(offline);
    Ok(())
}

/// 「correction + window reproject」：父 S0 以 fresh-image 预算封存（省略最早
/// fresh 图片）后，若窗口变化触发纠错重投影，project_correction 必须沿用父预算、
/// 复现同一省略集合；否则会把已省略的旧图重新装回，改变父 seal 的
/// vision_tokens/fresh_input_tokens，可能再次超出 image_request_context 或使纠错
/// 以 no dispatch/original result retained 失败。
#[tokio::test]
async fn correction_window_reproject_reuses_parent_fresh_image_omission() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let max_context_tokens = 20_480_u32;
    let max_tokens = 64_u64;
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(max_context_tokens),
        vision: Some(shenko_broker::request::ProviderVisionCaps {
            max_image_context: max_context_tokens,
            patch_px: 14,
            max_images_per_request: Some(5),
            video_clip_frames: None,
        }),
    };
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    subject.max_tokens = Some(max_tokens);
    // 六张 840x840 图像（patch_px 14，各 3600 tokens）的 fresh 视觉材料单独超出准入
    // 预算，prepare_context 必须省略最早图片恢复。
    let mut events = Vec::new();
    for index in 0..6_u8 {
        let attachment = store
            .seal_web_attachment(&image_png(840, 840, index), &format!("p{index}.png"), "image/png")
            .unwrap();
        let mut event = message(&format!("图片事件 {index}"));
        event.payload["attachment_refs"] = serde_json::json!([attachment]);
        admit_web_event(&store, agent, &format!("img-corr-{index}"), &event);
        events.push(event);
    }
    let prepared = crate::context_projection::prepare_context(&mut subject, &events)
        .expect("oversized fresh images must recover by omission")
        .expect("the reduced fresh material must fit");
    let parent_payload = prepared.payload;
    let mut parent_context = prepared.context;
    let parent_layout = parent_context
        .payload_layout
        .as_ref()
        .expect("seal records layout");
    assert!(
        parent_layout.max_fresh_input_tokens.is_some(),
        "the parent seal must record the fresh-image budget it applied"
    );
    let parent_vision = parent_layout.vision_tokens;
    let parent_image_count = parent_payload
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter(|part| part.is_visual())
        .count();
    assert!(
        (1..6).contains(&parent_image_count),
        "the parent must have omitted some but not all fresh images: {parent_image_count}"
    );

    // 模拟窗口变化：父记录的窗口与当前已提交窗口不同，纠错必须重投影。（生产中这
    // 发生在父 seal 之后又提交了新的策略窗口。）
    parent_context.source.window_id = EntityId::new();
    // execute_step 在密封 S0 时写入；仅 prepare_context 不会。
    subject.step.context_revision = Some(0);

    let raw_ref = store
        .cas
        .seal_object(b"{}", "application/json", "test", "raw", 1)
        .unwrap()
        .object;
    let outcome = SubjectModelOutcome {
        schema_version: 2,
        tool_calls: vec![],
        request_id: EntityId::new(),
        result_ref: raw_ref.clone(),
        stop_reason: "stop".into(),
        raw_response: "{}".into(),
        usage: None,
    };
    let rejection = ControlOutputRejection {
        schema_version: 3,
        supersedes_step_id: EntityId::new(),
        replacement_step_id: EntityId::new(),
        request_id: EntityId::new(),
        input_plan_ref: raw_ref.clone(),
        model_result_ref: raw_ref.clone(),
        model_outcome_ref: raw_ref.clone(),
        error: ProtocolError {
            code: "CONTROL_PROTOCOL_INVALID".into(),
            scope: ErrorScope::Call,
            retry: RetryStrategy::SameKey,
            operation_id: None,
            commit_ref: None,
            details: serde_json::json!({}),
        },
        correction: None,
    };
    let prepared_correction = crate::context_projection::prepare_corrected_context(
        &mut subject,
        crate::context_projection::CorrectionInput {
            parent_step_id: EntityId::new(),
            parent_ref: &raw_ref,
            parent_payload: &parent_payload,
            parent_context: &parent_context,
            contribution_tokens: 0,
            observed_input_tokens: None,
            raw_output: "修正输出",
            outcome: &outcome,
            rejection: &rejection,
        },
    )
    .expect("a correction whose window changed must reproject, not deadlock");
    let (corrected_payload, corrected_context) =
        prepared_correction.expect("the reprojection must fit the admitted context");

    // 重投影必须复现父 seal 的省略：fresh 视觉计费不变，已省略的旧图不被装回。
    let corrected_layout = corrected_context
        .payload_layout
        .as_ref()
        .expect("correction records layout");
    assert_eq!(
        corrected_layout.max_fresh_input_tokens,
        parent_layout.max_fresh_input_tokens,
        "reproject must reuse the parent's fresh-image budget"
    );
    assert_eq!(
        corrected_layout.vision_tokens, parent_vision,
        "reproject must reproduce the parent's fresh-image charge, not reload omitted images"
    );
    let corrected_image_count = corrected_payload
        .messages
        .iter()
        .flat_map(|message| &message.parts)
        .filter(|part| part.is_visual())
        .count();
    assert_eq!(
        corrected_image_count, parent_image_count,
        "reproject must not reload the images the parent seal omitted"
    );
    drop(offline);
    Ok(())
}

fn image_png(width: u32, height: u32, seed: u8) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().unwrap();
        writer
            .write_image_data(&vec![seed; (width as usize) * (height as usize) * 4])
            .unwrap();
    }
    bytes
}

#[tokio::test]
async fn compaction_wait_refuses_when_prepared_window_cannot_fit() -> anyhow::Result<()> {
    let (mut subject, _gate, release) = gated_context_subject(16384, false)?;
    subject
        .context_registry
        .install(Arc::new(WindowOverheadPolicy {
            budget: shenko_compact_budget::BudgetCompact::new(
                shenko_compact_budget::BudgetConfig {
                    trigger_ratio: 0.1,
                    recent_ratio: 0.01,
                    ..Default::default()
                },
            ),
        }))
        .unwrap();
    assert!(
        crate::context_projection::prepare_context(&mut subject, &[])
            .unwrap()
            .is_none()
    );
    release.release();
    crate::context_projection::wait_for_context_preparer(
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await;
    let result = crate::context_projection::prepare_context(&mut subject, &[]);
    assert!(matches!(result, Err(ShenkoError::Conflict(_))));
    let (_, pending) = subject.store.load_subject(subject.agent_id).unwrap();
    assert_eq!(pending.state, SubjectStepState::Planned);
    assert!(pending.input_plan_ref.is_none());
    assert!(subject.context_preparer.is_none());
    Ok(())
}

#[test]
fn compaction_wait_late_arrivals_retry_without_stale_refusal() -> anyhow::Result<()> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (mut subject, gate, release) = gated_context_subject(16384, false)?;
            assert!(crate::context_projection::prepare_context(&mut subject, &[])?.is_none());
            tokio::time::timeout(std::time::Duration::from_secs(5), gate.entered.notified())
                .await?;
            // A ledger commit past the worker's leaf touches no execution fact
            // it read. The worker's candidate stays valid and is adopted on
            // the next projection, which still carries the late event.
            subject.store.append_subject_raw_fact(
                &subject.head,
                EntityId::new(),
                "user",
                &serde_json::json!({"v":1,"text":"arrived during preparation"}),
            )?;
            release.release();
            crate::context_projection::wait_for_context_preparer(
                &mut subject,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await;
            let projected = crate::context_projection::prepare_context(&mut subject, &[])?
                .context("stable worker must produce the fitting projection")?;
            assert!(matches!(
                projected.context.selection,
                crate::context_projection::ContextSelection::Compacted { .. }
            ));
            assert!(
                projected
                    .payload
                    .messages
                    .iter()
                    .flat_map(|message| &message.parts)
                    .any(
                        |part| matches!(part, shenko_broker::request::InferencePart::Text { text }
                if text.contains("arrived during preparation"))
                    )
            );
            assert_eq!(gate.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
            let (_, pending) = subject.store.load_subject(subject.agent_id)?;
            assert_eq!(pending.state, SubjectStepState::Planned);
            assert!(pending.input_plan_ref.is_none());
            Ok(())
        })
}

#[derive(Default)]
struct PreparationGate {
    entered: tokio::sync::Notify,
    finished: tokio::sync::Notify,
    calls: std::sync::atomic::AtomicUsize,
    released: std::sync::Mutex<bool>,
    wake: std::sync::Condvar,
}

struct PreparationRelease(Arc<PreparationGate>);

impl PreparationRelease {
    fn release(&self) {
        *self.0.released.lock().unwrap() = true;
        self.0.wake.notify_all();
    }
}

impl Drop for PreparationRelease {
    fn drop(&mut self) {
        self.release();
    }
}

struct GatedContextPolicy {
    gate: Arc<PreparationGate>,
    fail: bool,
    budget: shenko_compact_budget::BudgetCompact,
}

struct WindowOverheadPolicy {
    budget: shenko_compact_budget::BudgetCompact,
}

impl shenko_context_policy::ContextPolicy for WindowOverheadPolicy {
    fn manifest(&self) -> shenko_context_policy::PolicyManifest {
        self.budget.manifest()
    }
    fn availability(
        &self,
        caps: &shenko_context_policy::ModelCaps,
    ) -> shenko_context_policy::Availability {
        self.budget.availability(caps)
    }
    fn should_compact(&self, trigger: &shenko_context_policy::TriggerInput<'_>) -> bool {
        self.budget.should_compact(trigger)
    }
    fn prepare(
        &self,
        input: &shenko_context_policy::ContextInput<'_>,
    ) -> Result<shenko_context_policy::PreparedWindow, shenko_context_policy::PolicyError> {
        let mut window = self.budget.prepare(input)?;
        window
            .entries
            .push(shenko_context_policy::WindowEntry::Pointer {
                from: 0,
                to: 0,
                note: "fixture overhead".into(),
                tokens: input.caps.max_context,
            });
        Ok(window)
    }
}

/// 策略账目与最终渲染的 pointer 成本故意不同：首个窗口能通过策略容量
/// 检查，却使完整 S0 载荷超限；后续窗口按主体给出的缩减容量重新准备。
struct MispricedPointerPolicy {
    initial_rendered_tokens: u32,
    recompaction_ratio: u32,
    calls: Arc<std::sync::atomic::AtomicUsize>,
    context_caps: Arc<std::sync::Mutex<Vec<u32>>>,
}

impl MispricedPointerPolicy {
    fn with_recompaction(initial_rendered_tokens: u32, recompaction_ratio: u32) -> Self {
        Self {
            initial_rendered_tokens,
            recompaction_ratio,
            calls: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            context_caps: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    fn observations(
        &self,
    ) -> (
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::Mutex<Vec<u32>>>,
    ) {
        (Arc::clone(&self.calls), Arc::clone(&self.context_caps))
    }
}

impl shenko_context_policy::ContextPolicy for MispricedPointerPolicy {
    fn manifest(&self) -> shenko_context_policy::PolicyManifest {
        shenko_compact_budget::BudgetCompact::new(shenko_compact_budget::BudgetConfig {
            trigger_ratio: 0.1,
            recent_ratio: 0.01,
            ..Default::default()
        })
        .manifest()
    }

    fn availability(
        &self,
        _: &shenko_context_policy::ModelCaps,
    ) -> shenko_context_policy::Availability {
        shenko_context_policy::Availability::Available
    }

    fn should_compact(&self, _: &shenko_context_policy::TriggerInput<'_>) -> bool {
        true
    }

    fn prepare(
        &self,
        input: &shenko_context_policy::ContextInput<'_>,
    ) -> Result<shenko_context_policy::PreparedWindow, shenko_context_policy::PolicyError> {
        let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.context_caps
            .lock()
            .unwrap()
            .push(input.caps.max_context);
        // Keep the estimated window strictly shrinking across re-open while
        // still underestimating the rendered pointer by a large factor.
        let tokens = (input.caps.max_context / 16).max(1);
        let note = if call == 0 {
            "m".repeat(usize::try_from(self.initial_rendered_tokens.saturating_mul(4)).unwrap())
        } else {
            "r".repeat(usize::try_from(
                input.caps.max_context.saturating_mul(self.recompaction_ratio) / 100,
            ).unwrap())
        };
        let entries = vec![shenko_context_policy::WindowEntry::Pointer {
            from: 0,
            to: input.base.leaf_seq,
            note,
            tokens,
        }];
        let cost = shenko_context_policy::CostReport {
            source_tokens: input.items.iter().map(|item| item.tokens).sum(),
            window_tokens: entries
                .iter()
                .map(shenko_context_policy::WindowEntry::tokens)
                .sum(),
            ..Default::default()
        };
        Ok(shenko_context_policy::PreparedWindow {
            base: input.base,
            policy: self.manifest(),
            entries,
            carried_calls: Vec::new(),
            derivatives: Vec::new(),
            cost,
        })
    }
}

impl shenko_context_policy::ContextPolicy for GatedContextPolicy {
    fn manifest(&self) -> shenko_context_policy::PolicyManifest {
        self.budget.manifest()
    }
    fn availability(
        &self,
        caps: &shenko_context_policy::ModelCaps,
    ) -> shenko_context_policy::Availability {
        self.budget.availability(caps)
    }
    fn should_compact(&self, _: &shenko_context_policy::TriggerInput<'_>) -> bool {
        true
    }
    fn prepare(
        &self,
        input: &shenko_context_policy::ContextInput<'_>,
    ) -> Result<shenko_context_policy::PreparedWindow, shenko_context_policy::PolicyError> {
        self.gate
            .calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.gate.entered.notify_one();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let mut released = self.gate.released.lock().unwrap();
        while !*released {
            if let Err(error) = input.check_cancelled() {
                self.gate.finished.notify_one();
                return Err(error);
            }
            if std::time::Instant::now() >= deadline {
                return Err(shenko_context_policy::PolicyError::Other("fixture gate timed out".into()));
            }
            (released, _) = self.gate.wake.wait_timeout(released, std::time::Duration::from_millis(10)).unwrap();
        }
        drop(released);
        let result = if self.fail {
            Err(shenko_context_policy::PolicyError::NoReduction)
        } else {
            self.budget.prepare(input)
        };
        self.gate.finished.notify_one();
        result
    }
}

fn gated_context_subject(
    history_bytes: usize,
    fail: bool,
) -> anyhow::Result<(SubjectLoopState, Arc<PreparationGate>, PreparationRelease)> {
    let (_dir, store, agent) = fixture();
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let caps = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(advertised_for(8192 - 64, 64)),
        vision: None,
    };
    drop(offline);
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(caps));
    subject.max_tokens = Some(64);
    for index in 0..4 {
        store.append_subject_raw_fact(&subject.head, EntityId::new(), "user",
            &serde_json::json!({"v":1,"text":format!("old-{index}-{}", "x".repeat(history_bytes))})).unwrap();
    }
    let gate = Arc::new(PreparationGate::default());
    subject
        .context_registry
        .install(Arc::new(GatedContextPolicy {
            gate: gate.clone(),
            fail,
            budget: shenko_compact_budget::BudgetCompact::new(
                shenko_compact_budget::BudgetConfig {
                    trigger_ratio: 0.1,
                    recent_ratio: 0.01,
                    ..Default::default()
                },
            ),
        }))
        .unwrap();
    Ok((subject, gate.clone(), PreparationRelease(gate)))
}

#[tokio::test]
async fn context_preparer_fitting_requests_share_worker_and_tolerate_failure() -> anyhow::Result<()>
{
    let (mut subject, gate, release) = gated_context_subject(256, true)?;
    for _ in 0..2 {
        let projected = crate::context_projection::prepare_context(&mut subject, &[])
            .unwrap()
            .expect("fitting requests do not wait for compaction");
        assert!(matches!(
            projected.context.selection,
            crate::context_projection::ContextSelection::Preparing { .. }
        ));
    }
    gate.entered.notified().await;
    release.release();
    crate::context_projection::wait_for_context_preparer(
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await;
    crate::context_projection::wait_for_context_preparer(
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await;
    let projected = crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .expect("background failure does not reject a fitting request");
    assert!(matches!(projected.context.selection,
        crate::context_projection::ContextSelection::NoUsablePolicy { attempts } if attempts.len() == 1));
    assert_eq!(gate.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(subject.context_preparer.is_none());
    Ok(())
}

#[tokio::test]
async fn context_preparer_waits_before_s0_and_seals_same_step_after_completion()
-> anyhow::Result<()> {
    let (mut subject, gate, release) = gated_context_subject(16384, false)?;
    let store = subject.store.clone();
    let agent = subject.agent_id;
    let planned = subject.step.step_id;
    let events = [message("exact fresh event during preparation")];
    let cancel = tokio_util::sync::CancellationToken::new();
    {
        let attempt = execute_step(1, &events, &mut subject, &cancel);
        tokio::pin!(attempt);
        tokio::select! {
            result = &mut attempt => panic!("oversized step did not wait: {result:?}"),
            _ = gate.entered.notified() => {}
        }
        let (_, pending) = store.load_subject(agent).unwrap();
        assert_eq!(pending.step_id, planned);
        assert_eq!(pending.state, SubjectStepState::Planned);
        assert!(pending.input_plan_ref.is_none());
        release.release();
        assert!(attempt.await.unwrap().is_none());
    }
    assert!(execute_step(1, &[], &mut subject, &cancel).await.is_err()); // Closed broker, after S0.
    let sealed = super::frozen_input(&store, &subject.step).unwrap();
    assert_eq!(sealed.step_id, planned);
    assert_eq!(sealed.events, events);
    assert!(matches!(
        sealed.context.selection,
        crate::context_projection::ContextSelection::Compacted { .. }
    ));
    assert_eq!(gate.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(store.load_subject(agent).unwrap().0.committed_step_no, 0);
    Ok(())
}

#[tokio::test]
async fn recompaction_reserves_immutable_input_and_seals_after_second_preparation()
-> anyhow::Result<()> {
    let (mut subject, _gate, _release) = gated_context_subject(16384, false)?;
    let policy = MispricedPointerPolicy::with_recompaction(9000, 60);
    let (calls, context_caps) = policy.observations();
    subject.context_registry.install(Arc::new(policy)).unwrap();
    let store = subject.store.clone();
    let event = message("fresh input remains exact through re-compaction");
    let cancel = tokio_util::sync::CancellationToken::new();
    tokio::time::timeout(std::time::Duration::from_secs(45), async {
        while subject.step.input_plan_ref.is_none() {
            match execute_step(1, std::slice::from_ref(&event), &mut subject, &cancel).await {
                Ok(None) => {}
                Err(_) if subject.step.input_plan_ref.is_some() => break,
                other => anyhow::bail!("unexpected step outcome: {other:?}"),
            }
        }
        anyhow::Ok(())
    })
    .await??;
    let projected = super::frozen_input(&store, &subject.step)?;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    let observed_caps = context_caps.lock().unwrap();
    assert_eq!(observed_caps.len(), 2);
    assert!(
        observed_caps[0] < 8192 - 64,
        "the first attempt already reserves the immutable material: {observed_caps:?}"
    );
    assert!(
        observed_caps[1] < observed_caps[0],
        "re-compaction must shrink history capacity after immutable reservation: {observed_caps:?}"
    );
    drop(observed_caps);
    assert_eq!(
        store.subject_context_recompactions(&subject.head.branch_id, subject.step.step_id, 0,)?,
        1
    );
    assert!(projected.context.budget_input_tokens.unwrap() <= 8192 - 64);
    assert!(
        projected
            .payload
            .messages
            .iter()
            .flat_map(|message| &message.parts)
            .any(
                |part| matches!(part, shenko_broker::request::InferencePart::Text { text }
            if text.contains("fresh input remains exact through re-compaction"))
            )
    );
    assert_eq!(projected.events, vec![event]);
    Ok(())
}

#[tokio::test]
async fn recompaction_keeps_pending_call_above_durable_target_within_real_room() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (_offline, handle) = shenko_broker::broker::Broker::offline()?;
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(advertised_for(8192 - 64, 64)),
        vision: None,
    };
    let mut subject = state(store.clone(), agent)?.with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    subject.max_tokens = Some(64);
    subject.context_registry.install(Arc::new(
        shenko_compact_budget::BudgetCompact::new(Default::default())))?;
    store.append_subject_raw_fact(&subject.head, EntityId::new(), "user",
        &serde_json::json!({"v":1,"text":"x".repeat(65536)}))?;
    let call = EntityId::new();
    subject.store.append_subject_raw_fact(&subject.head, EntityId::new(), "tool_call",
        &serde_json::json!({"v":1,"text":"x".repeat(4096),"call_id":call,
            "operation_id":call,"tool":"fixture","args_ref":"fixture"}))?;
    let mut batch = shenko_types::store::WriteBatch::new();
    batch.operation_upserts.push(fixture_operation_record(&store, call, subject.head.committed_at)?);
    store.commit(batch)?;
    let boundary = shenko_store::ContextRecompactionBoundary {
        step_id: subject.step.step_id, correction_context_revision: 0,
    };
    let window = subject.context_registry.ledger().current()?.id;
    let (_, target) = subject.store.reserve_subject_context_recompaction(
        &subject.head, boundary, 0, window, 749, false)?;
    assert_eq!(target, 749);
    let cancel = tokio_util::sync::CancellationToken::new();
    assert!(crate::context_projection::prepare_context(&mut subject, &[])?.is_none());
    crate::context_projection::wait_for_context_preparer(&mut subject, &cancel).await;
    let prepared = crate::context_projection::prepare_context(&mut subject, &[])?
        .context("a smaller representation fits despite the durable target")?;
    assert!(prepared.context.unfinished_call_ids.contains(&call.to_string()));
    assert!(prepared.context.budget_input_tokens.unwrap() <= 8192 - 64);
    let current = subject.context_registry.ledger().current()?;
    assert_ne!(current.id, window);
    assert!(current.cost.window_tokens > target);
    assert_eq!(subject.store.subject_context_recompactions(
        &subject.head.branch_id, boundary.step_id, 0)?, 2);
    Ok(())
}

#[tokio::test]
async fn recompaction_continues_from_durable_capacity_after_reopen() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(8192),
        vision: None,
    };
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities.clone()));
    subject.max_tokens = Some(64);
    for index in 0..4 {
        store
            .append_subject_raw_fact(
                &subject.head,
                EntityId::new(),
                "user",
                &serde_json::json!({"v":1,"text":format!("old-{index}-{}", "x".repeat(16384))}),
            )
            .unwrap();
    }
    let step_id = subject.step.step_id;
    let policy = MispricedPointerPolicy::with_recompaction(9000, 1000);
    let (initial_calls, _context_caps) = policy.observations();
    subject.context_registry.install(Arc::new(policy)).unwrap();
    let cancel = tokio_util::sync::CancellationToken::new();
    assert!(crate::context_projection::prepare_context(&mut subject, &[])?.is_none());
    crate::context_projection::wait_for_context_preparer(&mut subject, &cancel).await;
    assert!(crate::context_projection::prepare_context(&mut subject, &[])?.is_none());
    crate::context_projection::wait_for_context_preparer(&mut subject, &cancel).await;
    assert_eq!(initial_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert_eq!(
        store.subject_context_recompactions(&subject.head.branch_id, step_id, 0)?,
        1
    );
    drop((subject, offline, store));

    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(8192),
        vision: None,
    };
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    subject.max_tokens = Some(64);
    let policy = MispricedPointerPolicy::with_recompaction(9000, 1000);
    let (calls, _) = policy.observations();
    subject.context_registry.install(Arc::new(policy))?;
    assert!(crate::context_projection::prepare_context(&mut subject, &[])?.is_none());
    crate::context_projection::wait_for_context_preparer(&mut subject, &cancel).await;
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(
        store.subject_context_recompactions(&subject.head.branch_id, step_id, 0)?,
        2
    );
    let projected = tokio::time::timeout(std::time::Duration::from_secs(45), async {
        loop {
            if let Some(projected) = crate::context_projection::prepare_context(&mut subject, &[])?
            {
                return anyhow::Ok(projected);
            }
            crate::context_projection::wait_for_context_preparer(&mut subject, &cancel).await;
        }
    })
    .await??;
    assert!(projected.context.budget_input_tokens.unwrap() <= 8192 - 64);
    assert!(calls.load(std::sync::atomic::Ordering::SeqCst) >= 2);
    assert!(store.subject_context_recompactions(&subject.head.branch_id, step_id, 0)? >= 3);
    drop(offline);
    Ok(())
}

#[tokio::test]
async fn context_preparer_unchanged_failure_refuses_without_restart_or_s0() -> anyhow::Result<()> {
    let (mut subject, gate, release) = gated_context_subject(16384, true)?;
    let event = message("still pending after policy failure");
    assert!(
        crate::context_projection::prepare_context(&mut subject, &[event.clone()])
            .unwrap()
            .is_none()
    );
    gate.entered.notified().await;
    release.release();
    crate::context_projection::wait_for_context_preparer(
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await;
    let result = crate::context_projection::prepare_context(&mut subject, &[]);
    assert!(matches!(result, Err(ShenkoError::Conflict(_))));
    assert_eq!(gate.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(subject.context_preparer.is_none());
    let (_, pending) = subject.store.load_subject(subject.agent_id).unwrap();
    assert_eq!(pending.state, SubjectStepState::Planned);
    assert!(pending.input_plan_ref.is_none());
    assert!(
        subject
            .store
            .event_disposition_commit(subject.agent_id, event.event_id)
            .unwrap()
            .is_none()
    );
    Ok(())
}

#[tokio::test]
async fn context_preparer_replacement_does_not_inherit_old_failure() -> anyhow::Result<()> {
    let (mut subject, gate, release) = gated_context_subject(16384, true)?;
    assert!(
        crate::context_projection::prepare_context(&mut subject, &[])
            .unwrap()
            .is_none()
    );
    gate.entered.notified().await;
    subject
        .context_registry
        .install(Arc::new(shenko_compact_budget::BudgetCompact::new(
            shenko_compact_budget::BudgetConfig {
                trigger_ratio: 0.1,
                recent_ratio: 0.01,
                ..Default::default()
            },
        )))
        .unwrap();
    release.release();
    let cancel = tokio_util::sync::CancellationToken::new();
    crate::context_projection::wait_for_context_preparer(&mut subject, &cancel).await;
    assert!(
        crate::context_projection::prepare_context(&mut subject, &[])
            .unwrap()
            .is_none()
    );
    crate::context_projection::wait_for_context_preparer(&mut subject, &cancel).await;
    let projected = crate::context_projection::prepare_context(&mut subject, &[])
        .unwrap()
        .unwrap();
    assert!(matches!(
        projected.context.selection,
        crate::context_projection::ContextSelection::Compacted { .. }
    ));
    assert_eq!(gate.calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    Ok(())
}

#[test]
fn context_preparer_cancellation_and_owner_drop_prevent_late_publication() -> anyhow::Result<()> {
    for cancel_wait in [true, false] {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (registry, window_id) = runtime.block_on(async {
            let (mut subject, gate, release) = gated_context_subject(16384, false)?;
            assert!(
                crate::context_projection::prepare_context(&mut subject, &[])
                    .unwrap()
                    .is_none()
            );
            gate.entered.notified().await;
            let registry = subject.context_registry.clone();
            let window_id = registry.ledger().current().unwrap().id;
            if cancel_wait {
                let cancel = tokio_util::sync::CancellationToken::new();
                cancel.cancel();
                crate::context_projection::wait_for_context_preparer(&mut subject, &cancel).await;
                assert!(subject.context_preparer.is_none());
            }
            drop(subject);
            release.release();
            Ok::<_, anyhow::Error>((registry, window_id))
        })?;
        // Runtime drop joins actual blocking workers, not just their strategy
        // callback: a late publication would be visible after this barrier.
        drop(runtime);
        assert!(!registry.prepared_candidate_pending());
        assert_eq!(registry.ledger().current().unwrap().id, window_id);
    }
    Ok(())
}

/// A preparer that never finishes must not become an unbounded wait. The
/// watchdog ends the wait, reports what it waited for, keeps the worker, and
/// leaves the durable step exactly as it was, so the outer loop runs the same
/// Planned step again. An `Expired` outcome also proves nothing cancelled: a
/// wait that gave up through the subject's cancellation token would return
/// `Cancelled`, and no recovery or runtime teardown is reachable from here.
#[tokio::test]
async fn context_preparer_wait_expires_retries_and_never_seals_the_stalled_step()
-> anyhow::Result<()> {
    // `gated_context_subject` builds its own fixture, so the subject's own
    // store and agent are the only durable truth for this case.
    let cancel = tokio_util::sync::CancellationToken::new();
    let (mut subject, gate, release) = gated_context_subject(16384, false)?;
    let store = subject.store.clone();
    let agent = subject.agent_id;
    let planned = subject.step.step_id;
    assert!(crate::context_projection::prepare_context(&mut subject, &[]).unwrap().is_none());
    // The worker is inside its policy call and will not leave it until released.
    gate.entered.notified().await;
    assert!(subject.context_preparer.is_some());
    subject.context_preparer_watchdog.timeout = std::time::Duration::from_millis(50);
    subject.context_preparer_watchdog.backoff = std::time::Duration::from_millis(5);
    let (head, stalled) = store.load_subject(agent).unwrap();

    assert!(matches!(
        crate::context_projection::wait_for_context_preparer_bounded(&mut subject, &cancel).await,
        crate::context_projection::PreparerWait::Expired
    ));
    let first_backoff = subject.context_preparer_backoff;
    assert_eq!(first_backoff, std::time::Duration::from_millis(5));
    assert!(
        subject.context_preparer.is_some(),
        "the worker stays owned so a candidate that arrives later is still adoptable"
    );
    assert!(matches!(
        crate::context_projection::wait_for_context_preparer_bounded(&mut subject, &cancel).await,
        crate::context_projection::PreparerWait::Expired
    ));
    assert_eq!(subject.context_preparer_backoff, first_backoff * 2);

    // Waiting has not touched the durable step: no S0 seal, no request, no head
    // movement, and no revision bump. The gate semantics are unchanged.
    let (unchanged_head, unchanged_step) = store.load_subject(agent).unwrap();
    assert_eq!(unchanged_step.step_id, planned);
    assert_eq!(unchanged_step.state, SubjectStepState::Planned);
    assert!(unchanged_step.input_plan_ref.is_none());
    assert!(unchanged_step.active_request_id.is_none());
    assert_eq!(unchanged_step.record_revision, stalled.record_revision);
    assert_eq!(unchanged_head.committed_at, head.committed_at);
    assert_eq!(unchanged_head.next_step_id, planned);

    // The retry is real: once the worker finishes, the same Planned step reaches
    // S0 and arms its request under the ordinary rules.
    release.release();
    assert!(matches!(
        crate::context_projection::wait_for_context_preparer_bounded(&mut subject, &cancel).await,
        crate::context_projection::PreparerWait::Settled
    ));
    assert_eq!(subject.context_preparer_backoff, std::time::Duration::ZERO);
    // Only the offline fixture broker refuses, and only after the seal exists.
    assert!(execute_step(1, &[], &mut subject, &cancel).await.is_err());
    let (advanced_head, sealed) = store.load_subject(agent).unwrap();
    assert_eq!(advanced_head.committed_step_no, 0);
    assert_eq!(sealed.step_id, planned);
    assert!(sealed.input_plan_ref.is_some());
    assert!(sealed.active_request_id.is_some());
    drop(subject);
    drop(store);
    Ok(())
}

#[test]
fn context_preparer_shutdown_refuses_queued_and_new_work() -> anyhow::Result<()> {
    use std::time::Duration;
    use tokio_util::sync::CancellationToken;

    tokio::runtime::Builder::new_current_thread().enable_all().max_blocking_threads(1).build()?
        .block_on(async {
            let (mut subject, gate, _release) = gated_context_subject(16384, false)?;
            let host = CancellationToken::new();
            subject = subject.with_preparation_stop(host.clone());
            // 占满阻塞池，保证第一次准备已经入队却不可能开始执行。
            let (entered, ready) = tokio::sync::oneshot::channel();
            let (release, held) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = entered.send(());
                held.recv_timeout(Duration::from_secs(10))
            });
            ready.await?;
            assert!(crate::context_projection::prepare_context(&mut subject, &[])?.is_none());
            assert!(subject.context_preparer.is_some());
            host.cancel();
            // 保持唯一阻塞线程不放行：原子取消赢得排队任务后必须立即返回，不能互等。
            let live = CancellationToken::new();
            tokio::time::timeout(
                Duration::from_millis(500),
                crate::context_projection::stop_context_preparer(&mut subject),
            )
            .await?;
            assert!(subject.context_preparer.is_none());
            assert!(matches!(
                crate::context_projection::prepare_context(&mut subject, &[]),
                Err(ShenkoError::ResnapshotRequired { .. })
            ));
            // 现在才放行占位线程，确认已排队的任务出队后不会进入策略读取。
            release.send(())?;
            blocker.await??;
            tokio::task::spawn_blocking(|| ()).await?;
            tokio::time::timeout(
                Duration::from_secs(2),
                crate::context_projection::wait_for_context_preparer(&mut subject, &live),
            )
            .await?;
            assert_eq!(gate.calls.load(std::sync::atomic::Ordering::SeqCst), 0);
            assert!(subject.context_preparer.is_none());
            assert!(!subject.context_registry.prepared_candidate_pending());
            assert!(!tokio::task::spawn_blocking(shenko_context_policy::preparation_cancelled).await?);
            Ok(())
        })
}

/// 主体取消必须等到活跃策略返回。无需测试放行，退出后也不能发布或封口。
#[tokio::test]
async fn bounded_context_preparer_wait_releases_its_worker_on_cancellation()
-> anyhow::Result<()> {
    use std::time::Duration;
    let (mut subject, gate, _release) = gated_context_subject(16384, false)?;
    let agent = subject.agent_id;
    let scope = EntityId(subject.head.branch_id.0);
    let planned = subject.step.step_id;
    let dir = subject.store.cas.base().parent().unwrap().to_owned();
    let events = [message("staged input survives preparer shutdown")];
    let cancel = tokio_util::sync::CancellationToken::new();
    {
        let attempt = execute_step(1, &events, &mut subject, &cancel);
        tokio::pin!(attempt);
        tokio::select! {
            _ = &mut attempt => panic!("step ended before policy entry"),
            _entered = tokio::time::timeout(Duration::from_secs(5), gate.entered.notified()) => _entered?,
        }
        cancel.cancel();
        assert!(tokio::time::timeout(Duration::from_secs(2), attempt).await??.is_none());
    }
    tokio::time::timeout(Duration::from_secs(1), gate.finished.notified()).await?;
    assert!(subject.context_preparer.is_none());
    assert!(!subject.context_registry.prepared_candidate_pending());
    let history = subject.store.branch_history_range(scope, 1, i64::MAX)?;
    assert!(history.iter().any(|row| row.data.contains("staged input survives preparer shutdown")));
    drop(subject);
    let reopened = Store::open(dir.join("store.db"), dir.join("cas"))?;
    let (head, step) = reopened.load_subject(agent)?;
    assert_eq!(head.committed_step_no, 0);
    assert_eq!(step.step_id, planned);
    assert_eq!(step.state, SubjectStepState::Planned);
    assert!(step.input_plan_ref.is_none());
    assert_eq!(reopened.branch_history_range(scope, 1, i64::MAX)?, history);
    Ok(())
}

/// 不响应取消的阻塞策略在主体退出时受有界等待约束：不能卡死退出错误落盘与收件箱关闭，
/// 事后放行也不得迟到发布候选窗口。
#[tokio::test]
async fn unresponsive_context_preparer_does_not_block_error_journaling_or_inbox_close()
-> anyhow::Result<()> {
    use std::time::Duration;

    struct UnresponsiveContextPolicy {
        gate: Arc<PreparationGate>,
        budget: shenko_compact_budget::BudgetCompact,
    }

    impl shenko_context_policy::ContextPolicy for UnresponsiveContextPolicy {
        fn manifest(&self) -> shenko_context_policy::PolicyManifest {
            self.budget.manifest()
        }
        fn availability(
            &self,
            caps: &shenko_context_policy::ModelCaps,
        ) -> shenko_context_policy::Availability {
            self.budget.availability(caps)
        }
        fn should_compact(&self, _: &shenko_context_policy::TriggerInput<'_>) -> bool {
            true
        }
        fn prepare(
            &self,
            input: &shenko_context_policy::ContextInput<'_>,
        ) -> Result<shenko_context_policy::PreparedWindow, shenko_context_policy::PolicyError> {
            self.gate.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.gate.entered.notify_one();
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            let mut released = self.gate.released.lock().unwrap_or_else(|e| e.into_inner());
            while !*released {
                if std::time::Instant::now() >= deadline {
                    self.gate.finished.notify_one();
                    return Err(shenko_context_policy::PolicyError::Other(
                        "unresponsive fixture gate timed out".into(),
                    ));
                }
                (released, _) = self
                    .gate
                    .wake
                    .wait_timeout(released, Duration::from_millis(10))
                    .unwrap_or_else(|e| e.into_inner());
            }
            drop(released);
            let result = self.budget.prepare(input);
            self.gate.finished.notify_one();
            result
        }
    }

    let (_dir, store, agent) = fixture();
    let (offline, handle) = shenko_broker::broker::Broker::offline()?;
    let caps = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(advertised_for(8192 - 64, 64)),
        vision: None,
    };
    let mut subject = state(store.clone(), agent)?
        .with_broker(handle)
        .with_model_capabilities(Some(caps))
        .with_context_preparer_shutdown_wait(Duration::from_millis(50));
    subject.max_tokens = Some(64);
    for index in 0..4 {
        store.append_subject_raw_fact(
            &subject.head,
            EntityId::new(),
            "user",
            &serde_json::json!({"v":1,"text":format!("old-{index}-{}", "x".repeat(256))}),
        )?;
    }
    let gate = Arc::new(PreparationGate::default());
    let release = PreparationRelease(gate.clone());
    subject
        .context_registry
        .install(Arc::new(UnresponsiveContextPolicy {
            gate: gate.clone(),
            budget: shenko_compact_budget::BudgetCompact::new(
                shenko_compact_budget::BudgetConfig {
                    trigger_ratio: 0.1,
                    recent_ratio: 0.01,
                    ..Default::default()
                },
            ),
        }))?;
    let inbox = Arc::clone(&subject.inbox);
    let registry = Arc::clone(&subject.context_registry);
    // 让收件箱先有一条消息推动 step 1 投影并触发后台策略，同时离线 broker 会在派发时
    // 返回错误终止主循环，测试主体退出记录与收件箱关闭是否被不响应的策略卡住。
    inbox.sender().send(message("trigger step with unresponsive preparer")).await?;

    let loop_task = tokio::spawn(super::run_subject_loop(
        subject,
        tokio_util::sync::CancellationToken::new(),
    ));
    // 等后台准备器确定进入阻塞策略后，再断开 offline broker 触发主循环错误退出，
    // 避免主循环在准备线程调度之前抢先取消排队任务。
    tokio::time::timeout(Duration::from_secs(10), gate.entered.notified()).await?;
    drop(offline);
    // 策略仍在阻塞未放行，主循环仍必须在有界等待后退出并完成落盘与关闭收件箱。
    let outcome = tokio::time::timeout(Duration::from_secs(5), loop_task).await??;
    assert!(outcome.is_err(), "offline broker must terminate loop with error");
    assert!(inbox.is_closing(), "inbox must be closed on subject loop exit");
    let errors = store.recent_runtime_errors(agent, 10)?;
    assert!(
        !errors.is_empty(),
        "original subject loop error must be durably journaled despite unresponsive preparer"
    );

    // 事后放行阻塞策略，确认后台监督回收完成且无迟到候选发布。
    release.release();
    tokio::time::timeout(Duration::from_secs(2), gate.finished.notified()).await?;
    tokio::task::yield_now().await;
    assert!(
        !registry.prepared_candidate_pending(),
        "late detached preparer must never publish into registry"
    );
    Ok(())
}

#[tokio::test]
async fn cas_seal_failure_returns_error_without_head_advance_or_publication() {
    let (dir, store, agent) = fixture();
    let (head, planned) = store.load_subject(agent).unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    assert_eq!(subject.step.step_id, planned.step_id);
    assert_eq!(subject.head.branch_id, head.branch_id);
    let (tx, mut rx) = tokio::sync::broadcast::channel(8);
    subject = subject.with_outbox(tx);
    // 用普通文件占据 CAS 根，确定性触发 mkdir 错误，不依赖进程权限。
    std::fs::remove_dir_all(dir.join("cas")).unwrap();
    std::fs::write(dir.join("cas"), b"not a directory").unwrap();
    let result = execute_step(
        planned.step_no,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await;
    assert!(result.is_err());
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    ));
    let (after, still_planned) = store.load_subject(agent).unwrap();
    assert_eq!(after.committed_at, head.committed_at);
    assert_eq!(after.next_step_id, planned.step_id);
    assert_eq!(after.record_revision, head.record_revision);
    assert_eq!(still_planned.state, SubjectStepState::Planned);
    assert!(still_planned.input_plan_ref.is_none());
    assert_eq!(still_planned.record_revision, RecordRevision(0));
    drop(subject);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

/// R053/R054/R117：人格只在 S0 边界生效，合同前缀不随身份变化，改名不换 agent。
#[tokio::test]
async fn identity_revision_applies_at_step_boundary_behind_fixed_contract() {
    use shenko_types::identity::{IdentityChange, IdentitySource, NamingOrigin};
    let (dir, store, agent) = fixture();
    store
        .initialize_identity(&shenko_identity::DefaultIdentityPolicy::genesis(
            agent, None,
        ))
        .unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let before = super::build_system_prompt(&subject, &[], &[]);
    assert!(before.starts_with(super::SUBJECT_CONTRACT));
    assert!(!before.contains("你是 Shenko"));
    assert!(before.contains("你还没有名字"));

    let source = IdentitySource::Subject {
        step_id: subject.step.step_id,
        step_no: 1,
    };
    let current = subject.identity.as_ref().unwrap();
    let renamed = shenko_identity::DefaultIdentityPolicy::successor(
        current,
        &IdentityChange::Name("岚".into()),
        source,
    )
    .unwrap();
    store.append_identity(&renamed, current.revision).unwrap();
    assert_eq!(
        (renamed.agent_id, renamed.revision, renamed.naming),
        (agent, 2, NamingOrigin::SelfChosen)
    );
    // 本步尚未到边界：仍是 revision 1。
    assert_eq!(subject.identity.as_ref().unwrap().revision, 1);

    // 无 broker 时 execute_step 在 S0 之后报错，但 S0 已装配新身份并封存输入计划。
    let planned = subject.step.step_no;
    assert!(
        execute_step(
            planned,
            &[],
            &mut subject,
            &tokio_util::sync::CancellationToken::new()
        )
        .await
        .is_err()
    );
    assert_eq!(subject.identity.as_ref().unwrap().revision, 2);
    assert!(subject.step.input_plan_ref.is_some());
    let after = super::build_system_prompt(&subject, &[], &[]);
    assert!(after.starts_with(super::SUBJECT_CONTRACT));
    assert!(after.contains("「岚」") && after.contains("自己取的"));
    assert_eq!(store.identity_history(agent).unwrap().len(), 2);
    drop(subject);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

/// One interrupted input's recovery journey: close before dispatch, rejected
/// admission, then persisted result recovery and stale ingress replay.
#[test]
fn correction_capacity_waits_cancels_reopens_and_never_seals_an_oversized_tail()
-> anyhow::Result<()> {
    tokio::runtime::Builder::new_current_thread().enable_all().build()?.block_on(async {
        let (dir, store, agent) = fixture();
        let (offline, handle) = shenko_broker::broker::Broker::offline()?;
        let mut subject = state(Arc::clone(&store), agent)?.with_broker(handle.clone());
        subject.max_tokens = Some(64);
        for index in 0..4 {
            store.append_subject_raw_fact(&subject.head, EntityId::new(), "user",
                &serde_json::json!({"v":1,"text":format!("older-{index}-{}", "x".repeat(4096))}))?;
        }
        let call = EntityId::new();
        store.append_subject_raw_fact(&subject.head, EntityId::new(), "tool_call", &serde_json::json!({
            "v":1,"text":"old call","call_id":call,"operation_id":call,"tool":"fixture","args_ref":"fixture"
        }))?;
        let event = message("preserve this selected input through correction and reopen");
        let initial = crate::context_projection::prepare_context(&mut subject, std::slice::from_ref(&event))?
            .context("initial unbounded observation")?;
        let limit = initial.context.budget_input_tokens.context("initial estimate")?
            .checked_add(64 + 8).context("fixture context capacity")?;
        // The S0 sealed below is the legacy text protocol and carries no tool
        // declarations, so its own capacity is measured from that same shape:
        // the correction is meant to be a little larger than the room the
        // frozen legacy payload leaves, which a native tool envelope hides.
        let mut legacy_initial = initial.payload.clone();
        legacy_initial.tools.clear();
        let legacy_limit = crate::context_projection::estimate_payload_tokens(&legacy_initial,
                initial.context.payload_layout.as_ref().map_or(0, |layout| layout.vision_tokens))
            .context("legacy initial estimate")?
            .checked_add(64 + 8).context("legacy fixture context capacity")?;
        subject = subject.with_model_capabilities(Some(shenko_broker::request::ProviderCapabilities {
            binding: handle.binding().clone(),
            // 放行门只看到按安全系数折算后的输入预算，通告值按余量放大后，
            // 折算结果仍是这里算出的 limit。
            max_context_tokens: Some(advertised_for(limit, 64)),
            vision: None,
        }));
        // 用旧格式生成这个 Planned step 的第一份 S0。已提交的 seal 不可替换。
        let mut step = sealed_preparing_step(&mut subject, &[], false);
        let parent = super::frozen_input(&store, &step)?;
        let mut legacy_parent = serde_json::to_value(&parent)?;
        legacy_parent["context"].as_object_mut().unwrap().remove("obligation_frontier_digest");
        legacy_parent["context"]["source"].as_object_mut().unwrap().remove("execution_revision");
        legacy_parent["context"]["payload_layout"].as_object_mut().unwrap().remove("fresh_input_tokens");
        legacy_parent["context"]["capabilities"]["max_context_tokens"] =
            serde_json::json!(advertised_for(legacy_limit, 64));
        let legacy_bytes = serde_json::to_vec(&legacy_parent)?;
        let legacy_ref = super::seal_step_object(&store, step.step_no,
            &legacy_bytes, "application/json", "input_plans", "subject_step_input", parent.schema_version)?;
        step.input_plan_ref = Some(legacy_ref.clone());
        let parent = super::frozen_input(&store, &step)?;
        super::commit_s0(&mut subject, step, &parent)?;
        let legacy_sealed = super::read_sealed(&store, &legacy_ref)?;
        // S0 后到达的操作终局改变历史工具的呈现，原始输入和冻结 seal 仍然相同。
        let object = store.cas.seal_object(b"old call evidence", "text/plain", "fixture", "text", 1)?.object;
        let contract = shenko_types::operation::OperationContractRef {
            plugin_id: EntityId::new(), artifact_digest: object.digest.clone(), contract_digest: object.digest.clone(),
            receipt_reader_ref: shenko_types::object::VersionRef {
                artifact: shenko_types::object::ArtifactRef { digest: object.digest.clone(), locator: object.locator.clone() },
                symbol: "fixture".into(), schema: object.codec.clone(),
            },
        };
        let mut batch = shenko_types::store::WriteBatch::new();
        batch.operation_upserts.push(OperationRecord {
            record_schema_version: 1, operation_id: call, record_revision: RecordRevision(0),
            task_id: EntityId::new(), logical_key: "old-call".into(), operation_name: "fixture".into(),
            input_schema_version: 1, output_schema_version: 1, input_digest: object.digest.clone(),
            final_input_ref: object.clone(), contract_ref: contract, resource_bindings_ref: object.clone(),
            authority_ref: shenko_types::operation::AuthorityRef { delegation_id: EntityId::new(),
                delegation_revision: RecordRevision(0), decision_ref: EntityId::new() },
            acceptance_predicate_ref: object.clone(), retry_contract_ref: object, checkpoint_scope_ref: None,
            state: shenko_types::operation::OperationState::Resolved, outcome: Some(shenko_types::operation::OperationOutcome::Succeeded),
            outcome_conflict: false, effect_status: shenko_types::operation::EffectStatus::Complete,
            retry_of: None, compensates: None, possible_duplicate_of: Vec::new(),
            prepared_commit: subject.head.committed_at, evidence_through: None,
        });
        store.commit(batch)?;
        anyhow::ensure!(parent.context.unfinished_call_ids.contains(&call.to_string()));
        record_result(&store, &mut subject, "[delegate]");
        let original = subject.step.clone();
        let gate = Arc::new(PreparationGate::default());
        let release = PreparationRelease(Arc::clone(&gate));
        subject.context_registry.install(Arc::new(GatedContextPolicy {
            gate: Arc::clone(&gate), fail: false,
            budget: shenko_compact_budget::BudgetCompact::new(
                shenko_compact_budget::BudgetConfig { trigger_ratio: 0.1, recent_ratio: 0.01, ..Default::default() }),
        }))?;
        let registry = Arc::clone(&subject.context_registry);
        let window_before = registry.ledger().current()?.id;
        let cancel = tokio_util::sync::CancellationToken::new();
        {
            let pending = execute_step(1, &[], &mut subject, &cancel);
            tokio::pin!(pending);
            let entered = tokio::time::timeout(
                std::time::Duration::from_secs(5), gate.entered.notified(),
            );
            tokio::pin!(entered);
            match futures::future::select(pending.as_mut(), entered).await {
                futures::future::Either::Left((outcome, _)) => {
                    anyhow::bail!("correction did not wait for owned preparation: {outcome:?}");
                }
                futures::future::Either::Right((entered, _)) => { entered?; }
            }
            cancel.cancel();
            anyhow::ensure!(pending.await?.is_none());
        }
        anyhow::ensure!(subject.context_preparer.is_none());
        anyhow::ensure!(serde_json::to_vec(&subject.step)? == serde_json::to_vec(&original)?);
        anyhow::ensure!(store.load_subject(agent)?.1.state == SubjectStepState::ResultRecorded);
        release.release();
        tokio::time::timeout(std::time::Duration::from_secs(5), gate.finished.notified()).await?;
        anyhow::ensure!(registry.candidate().is_none() && registry.ledger().current()?.id == window_before);
        anyhow::ensure!(super::read_sealed(&store, &legacy_ref)? == legacy_sealed);
        drop((subject, registry, offline, store));

        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
        let mut subject = state(Arc::clone(&store), agent)?;
        anyhow::ensure!(serde_json::to_vec(&subject.step)? == serde_json::to_vec(&original)?);
        let policy = Arc::new(MispricedPointerPolicy::with_recompaction(legacy_limit, 50));
        let (calls, context_caps) = policy.observations();
        subject.context_registry.install(policy)?;
        let cancel = tokio_util::sync::CancellationToken::new();
        tokio::time::timeout(std::time::Duration::from_secs(30), async {
            while subject.step.step_id == original.step_id {
                anyhow::ensure!(execute_step(1, &[], &mut subject, &cancel).await?.is_none());
            }
            anyhow::Ok(())
        }).await??;
        let corrected_step = subject.step.clone();
        anyhow::ensure!(corrected_step.state == SubjectStepState::Preparing);
        anyhow::ensure!(calls.load(std::sync::atomic::Ordering::SeqCst) == 2);
        let caps = context_caps.lock().unwrap().clone();
        anyhow::ensure!(caps.len() == 2 && caps[1] < caps[0], "{caps:?}");
        anyhow::ensure!(store.subject_context_recompactions(&subject.head.branch_id,
            original.step_id, corrected_step.context_revision.context("corrected revision")?)? == 1);
        let corrected = super::frozen_input(&store, &corrected_step)?;
        let observation = corrected.context.correction_observation.as_ref().context("correction provenance")?;
        anyhow::ensure!(serde_json::to_value(&observation.parent_source)? == legacy_parent["context"]["source"]);
        let current = observation.new_execution_projection.as_ref().context("new policy observation")?;
        anyhow::ensure!(observation.parent_input_ref == legacy_ref && observation.parent_source == parent.context.source);
        anyhow::ensure!(current.scope_id == parent.context.source.scope_id
            && current.leaf_seq == parent.context.source.leaf_seq
            && current.input_raw_event_ids == parent.context.source.input_raw_event_ids
            && current.source_commit_seq > parent.context.source.source_commit_seq
            && current.window_id != parent.context.source.window_id);
        anyhow::ensure!(corrected.payload.system_prompt == parent.payload.system_prompt
            && corrected.payload.max_tokens == parent.payload.max_tokens
            && corrected.events == parent.events && corrected.provider_binding == parent.provider_binding);
        anyhow::ensure!(corrected.context.budget_input_tokens.context("corrected budget")?
            + corrected.context.reserved_output_tokens <= legacy_limit);
        let layout = corrected.context.payload_layout.as_ref().context("corrected payload layout")?;
        let (_, _, tail) = layout.partitions(&corrected.payload)?;
        anyhow::ensure!(corrected.payload.messages.len() - tail == 2);
        anyhow::ensure!(corrected.payload.messages[tail].parts
            == vec![shenko_broker::request::InferencePart::text("[delegate]")]);
        let retired = store.get_step(&subject.head.branch_id, original.step_id)?.context("original result retained")?;
        anyhow::ensure!(retired.state == SubjectStepState::Retired
            && retired.model_result_ref == original.model_result_ref
            && retired.model_outcome_ref == original.model_outcome_ref
            && retired.input_plan_ref == original.input_plan_ref);
        anyhow::ensure!(store.event_disposition_commit(agent, event.event_id)?.is_none());
        let corrected_bytes = serde_json::to_vec(&corrected)?;
        drop((subject, store));

        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
        let mut subject = state(Arc::clone(&store), agent)?;
        anyhow::ensure!(serde_json::to_vec(&super::frozen_input(&store, &subject.step)?)? == corrected_bytes);
        // This next recorded malformed output cannot fit even after every old
        // history entry is compacted. Its complete immutable tail must remain.
        let oversized = format!("[delegate]{}", "x".repeat(usize::try_from(legacy_limit)?.checked_mul(4).context("tail length")?));
        record_result(&store, &mut subject, &oversized);
        let blocked = subject.step.clone();
        let failure = execute_step(1, &[], &mut subject, &cancel).await.err()
            .context("immutable correction tail must refuse admission")?;
        anyhow::ensure!(failure.to_string().contains("correction immutable input budget"), "{failure}");
        anyhow::ensure!(serde_json::to_vec(&store.load_subject(agent)?.1)? == serde_json::to_vec(&blocked)?);
        anyhow::ensure!(store.event_disposition_commit(agent, event.event_id)?.is_none());
        anyhow::ensure!(super::read_sealed(&store, &legacy_ref)? == legacy_sealed);
        drop((subject, store));
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
        anyhow::ensure!(serde_json::to_vec(&state(Arc::clone(&store), agent)?.step)? == serde_json::to_vec(&blocked)?);
        Ok(())
    })
}

#[tokio::test]
async fn frozen_input_survives_shutdown_rejection_and_recorded_result_reopen() -> anyhow::Result<()>
{
    let (dir, store, agent) = fixture();
    let event = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({"content":"original frozen input"}),
        source: "fixture".into(),
        created_at: chrono::Utc::now(),
    };
    use shenko_broker::{broker::Broker, local_provider::LocalModelProvider};
    use shenko_store::subject_request::SubjectRequestState;
    use tokio::{
        io::AsyncWriteExt,
        net::TcpListener,
        time::{Duration, timeout},
    };
    use tokio_util::sync::CancellationToken;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let broker = || {
        Broker::with_local_provider(
            LocalModelProvider::new(endpoint.clone(), "frozen-reopen-fixture".into()),
            1,
        )
    };
    let (first, handle) = broker()?;
    drop(first);
    let mut subject = state(store.clone(), agent)?.with_broker(handle);
    let close = CancellationToken::new();
    close.cancel();
    assert!(
        execute_step(1, &[event.clone()], &mut subject, &close)
            .await?
            .is_none()
    );
    assert_eq!(subject.step.state, SubjectStepState::Preparing);
    let original_seal = subject.step.input_plan_ref.clone();
    let original_step_id = subject.step.step_id;
    drop((subject, store));

    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    let (closed, handle) = broker()?;
    drop(closed);
    let subject = state(store.clone(), agent)?.with_broker(handle);
    let retained_inbox = subject.inbox.clone();
    assert!(
        super::run_subject_loop(subject, CancellationToken::new())
            .await
            .is_err()
    );
    assert!(retained_inbox.sender().is_closed());
    let (head, pending) = store.load_subject(agent)?;
    assert_eq!(pending.state, SubjectStepState::RetryPending);
    let original = pending.active_request_id.context("original admission")?;
    assert_eq!(pending.input_plan_ref, original_seal);
    drop((retained_inbox, store));

    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    let prior = store
        .subject_request_attempt(original)?
        .context("original attempt")?;
    // 此 fixture 独占监听端口，原 broker 已关闭，也没有连接到达。
    assert!(
        timeout(Duration::from_millis(30), listener.accept())
            .await
            .is_err()
    );
    let (retry_broker, handle) = broker()?;
    let worker = tokio::spawn(retry_broker.run());
    let mut subject = state(store.clone(), agent)?.with_broker(handle);
    let input = super::frozen_input(&store, &subject.step)?;
    assert_eq!(input.events[0].payload, event.payload);
    let cancel = CancellationToken::new();
    let mut socket = {
        let pending = execute_step(1, &[], &mut subject, &cancel);
        tokio::pin!(pending);
        let (socket, _) = tokio::select! {
            _connection = timeout(Duration::from_secs(10), listener.accept()) => _connection??,
            _result = &mut pending => anyhow::bail!("retry returned before the fixture provider received it: {_result:?}"),
        };
        cancel.cancel();
        assert!(pending.await?.is_none());
        socket
    };
    let request_id = subject.step.active_request_id;
    let retry_id = request_id.context("fresh attempt")?;
    assert_ne!(retry_id, original);
    assert_eq!(subject.step.input_plan_ref, original_seal);
    let _wire = request_recovery_tests::read_wire(&mut socket).await;
    let malformed_visible = "malformed native result";
    let call = |text: &str| {
        serde_json::json!({"id":"call_0","type":"function",
        "function":{"name":"remember","arguments":serde_json::json!({"text":text}).to_string()}})
    };
    let body = serde_json::json!({"choices":[{"message":{"role":"assistant",
        "content":malformed_visible,"tool_calls":[call("first"),call("second")]},
        "finish_reason":"tool_calls"}]})
    .to_string();
    socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await?;
    socket.shutdown().await?;
    timeout(Duration::from_secs(10), async {
        while store
            .subject_request_attempt(retry_id)?
            .context("armed retry")?
            .state
            != SubjectRequestState::Terminal
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        anyhow::Ok(())
    })
    .await??;
    let mut step = subject.step.clone();
    assert!(matches!(
        super::recover_awaiting_model(&mut subject, &mut step, &input)?,
        super::AwaitingRecovery::Adopted { .. }
    ));
    assert_eq!(step.state, SubjectStepState::ResultRecorded);
    assert_eq!(
        serde_json::to_value(store.subject_request_attempt(original)?.unwrap())?,
        serde_json::to_value(&prior)?
    );
    drop((subject, store));
    worker.abort();

    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    let mut subject = state(store.clone(), agent)?;
    let parent_input = super::frozen_input(&store, &subject.step)?;
    let parent_seal = subject
        .step
        .input_plan_ref
        .clone()
        .context("recorded result's input seal")?;
    let parent_bytes = super::read_sealed(&store, &parent_seal)?;
    let (_tx, mut rx) = tokio::sync::broadcast::channel(8);
    subject = subject.with_outbox(_tx);
    assert_eq!(subject.step.active_request_id, request_id);
    assert!(
        execute_step(1, &[], &mut subject, &CancellationToken::new())
            .await?
            .is_none()
    );
    // A duplicate provider tool-call ID is rejected before S1. The original
    // input and terminal evidence remain sealed; only a correction may continue.
    assert_eq!(subject.head.committed_step_no, 0);
    assert_eq!(subject.head.committed_at, head.committed_at);
    assert_ne!(subject.step.step_id, original_step_id);
    assert!(subject.step.context_revision > step.context_revision);
    assert_eq!(subject.step.state, SubjectStepState::Preparing);
    assert!(rx.try_recv().is_err());
    assert!(
        store
            .event_disposition_commit(agent, event.event_id)?
            .is_none()
    );
    let retired = store.get_step(&head.branch_id, original_step_id)?.unwrap();
    assert_eq!(retired.state, SubjectStepState::Retired);
    assert_eq!(retired.model_result_ref, step.model_result_ref);
    assert_eq!(retired.input_plan_ref, step.input_plan_ref);
    let rejection: ControlOutputRejection = serde_json::from_slice(&super::read_sealed(
        &store,
        retired.retry_reason_ref.as_ref().unwrap(),
    )?)?;
    assert_eq!(rejection.request_id, retry_id);
    assert_eq!(rejection.error.code, "CONTROL_PROTOCOL_INVALID");
    assert!(
        rejection.error.details["reason"]
            .as_str()
            .unwrap()
            .contains("唯一的原始 ID")
    );
    assert_eq!(rejection.replacement_step_id, subject.step.step_id);
    let correction = super::frozen_input(&store, &subject.step)?;
    assert_eq!(correction.events[0].event_id, event.event_id);
    let tail = correction
        .payload
        .messages
        .split_at(parent_input.payload.messages.len())
        .1;
    assert_eq!(tail.len(), 2);
    let text = |message: &shenko_broker::request::InferenceMessage| {
        message
            .parts
            .iter()
            .filter_map(|part| match part {
                shenko_broker::request::InferencePart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<String>()
    };
    assert_eq!(text(&tail[0]), malformed_visible);
    assert!(text(&tail[1]).contains("CONTROL_PROTOCOL_INVALID"));
    assert!(text(&tail[1]).contains("唯一的原始 ID"));
    assert_eq!(correction.schema_version, parent_input.schema_version);
    let counted = crate::context_projection::estimate_payload_tokens(&correction.payload, 0)
        .context("correction payload token estimate")?;
    assert_eq!(correction.context.estimated_input_tokens, Some(counted));
    assert_eq!(correction.context.budget_input_tokens, Some(counted));
    assert!(
        counted
            > parent_input
                .context
                .estimated_input_tokens
                .context("parent estimate")?
    );
    assert_eq!(
        correction.payload.system_prompt,
        parent_input.payload.system_prompt
    );
    assert_eq!(
        correction.payload.max_tokens,
        parent_input.payload.max_tokens
    );
    assert_eq!(correction.provider_binding, parent_input.provider_binding);
    let observation = correction
        .context
        .correction_observation
        .as_ref()
        .context("new correction observation")?;
    assert_eq!(observation.parent_input_ref, parent_seal);
    assert_eq!(observation.parent_source, parent_input.context.source);
    assert!(observation.new_execution_projection.is_none());
    assert_eq!(observation.tail_message_count, 2);
    assert_ne!(correction.request_id, parent_input.request_id);
    assert_eq!(super::read_sealed(&store, &parent_seal)?, parent_bytes);
    let corrected_input_bytes = serde_json::to_vec(&correction)?;
    drop((subject, store));

    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    let mut subject = state(store.clone(), agent)?;
    assert_eq!(subject.step.step_id, rejection.replacement_step_id);
    assert_eq!(
        serde_json::to_vec(&super::frozen_input(&store, &subject.step)?)?,
        corrected_input_bytes
    );
    record_result(
        &store,
        &mut subject,
        &format!(
            "[dispose] {}",
            serde_json::json!({
                "event_id":event.event_id,"disposition":"acknowledged",
            })
        ),
    );
    assert!(
        execute_step(1, &[], &mut subject, &CancellationToken::new())
            .await?
            .is_some()
    );
    assert_eq!(subject.head.committed_step_no, 1);
    assert!(
        store
            .event_disposition_commit(agent, event.event_id)?
            .is_some()
    );
    // A previously queued replay is filtered after the resumed S1, even though
    // it was admitted before that disposition became visible.
    subject.inbox.sender().send(event).await?;
    assert!(
        super::run_subject_loop(subject, CancellationToken::new())
            .await
            .is_err()
    );
    let (head, next) = store.load_subject(agent)?;
    assert_eq!(head.committed_step_no, 1);
    assert!(super::frozen_input(&store, &next)?.events.is_empty());
    Ok(())
}

/// One real process-crash/CAS recovery journey: all-or-none S1, death before
/// postcommit work, then an operator editing during the successor's inference.
#[tokio::test]
async fn identity_s1_crash_and_concurrent_editor_keep_durable_decision() -> anyhow::Result<()> {
    use shenko_identity::DefaultIdentityPolicy as Policy;
    use shenko_types::{identity::*, output::*};
    if let Some(dir) = std::env::var_os("SHENKO_C22_CRASH_CHILD") {
        let dir = PathBuf::from(dir);
        let store = Store::open(dir.join("store.db"), dir.join("cas")).unwrap();
        let (step, head, next): (SubjectStep, SubjectBranchHead, EntityId) =
            serde_json::from_slice(&std::fs::read(dir.join("candidate.json")).unwrap()).unwrap();
        store
            .commit_step_and_advance_head(&step, &head, next)
            .unwrap();
        // Actual process death immediately after the SQL commit, with no loop
        // identity write, in-memory adoption, broadcaster or worker ever run.
        #[cfg(unix)]
        {
            std::process::Command::new("kill")
                .args(["-KILL", &std::process::id().to_string()])
                .status()
                .unwrap();
            unreachable!("SIGKILL must end the process");
        }
        #[cfg(not(unix))]
        std::process::exit(73); // abrupt exit without destructors on other platforms
    }
    let (dir, store, agent) = fixture();
    let profile = store
        .initialize_identity(&Policy::genesis(agent, None))
        .unwrap();
    let event = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({"content":"choose your name"}),
        source: "fixture".into(),
        created_at: chrono::Utc::now(),
    };
    let mut subject = state(store.clone(), agent).unwrap();
    let close = tokio_util::sync::CancellationToken::new();
    close.cancel();
    execute_step(1, &[event.clone()], &mut subject, &close)
        .await
        .unwrap();
    let head = subject.head.clone();
    // The result is recorded through the same durable boundary recovery uses,
    // and the decision is decoded by the real S1 parser for this native step.
    let raw = "[identity:name] 岚";
    record_result(&store, &mut subject, raw);
    let mut step = subject.step.clone();
    let raw_ref = step.model_result_ref.clone().unwrap();
    let output = recorded_decision_output(&store, &subject);
    assert_eq!(output.controls.len(), 1);
    let changes: Vec<_> = output
        .controls
        .iter()
        .map(|control| {
            let OutputAction::Identity { change } = &control.action else {
                panic!("no synthetic memory/task")
            };
            change.clone()
        })
        .collect();
    let next = EntityId::new();
    let mut decision = StepDecision {
        schema_version: 8,
        step_id: step.step_id,
        output,
        identity_intent: Some(IdentityIntent {
            intent_id: EntityId::new(),
            action_ids: vec![],
            expected_revision: 1,
            provider_revision: subject.identity_service.revision().into(),
            proposed: Policy::revise(
                &profile,
                &changes,
                IdentitySource::Subject {
                    step_id: step.step_id,
                    step_no: 1,
                },
            )
            .unwrap(),
        }),
        input_plan_ref: step.input_plan_ref.clone().unwrap(),
        model_result_ref: Some(raw_ref.clone()),
        applied_steering_refs: vec![],
        event_dispositions: vec![EventDisposition {
            event_id: event.event_id,
            disposition: Disposition::Acknowledged,
            reason: None,
            priority: None,
            review_after: None,
        }],
        delegated_task_intents: vec![],
        child_dialogue_intents: vec![],
        memory_intents: vec![],
        policy_intents: vec![],
        publication_intents: vec![],
        pending_obligations: vec![],
        attention_policy: None,
        evidence_refs: vec![],
        unknown_acknowledgements: vec![],
        successor_step_id: step.step_id,
    };
    step.state = SubjectStepState::Committed;
    step.record_revision = RecordRevision(4);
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
    // 后继不得复用当前步。拒绝后身份、回执、事件处置和 head 都保持原样。
    assert!(
        store
            .commit_step_and_advance_head(&step, &head, step.step_id)
            .is_err()
    );
    assert_eq!(store.latest_identity(agent).unwrap().unwrap().revision, 1);
    assert!(store.identity_receipt(step.step_id).unwrap().is_none());
    assert!(
        store
            .event_disposition_commit(agent, event.event_id)
            .unwrap()
            .is_none()
    );
    decision.successor_step_id = next;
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
    std::fs::write(
        dir.join("candidate.json"),
        serde_json::to_vec(&(&step, &head, next)).unwrap(),
    )
    .unwrap();
    drop(subject);
    drop(store);
    let status=std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact","loop_runner::recovery_tests::identity_s1_crash_and_concurrent_editor_keep_durable_decision","--nocapture"])
        .env("SHENKO_C22_CRASH_CHILD",&dir).status().unwrap();
    assert!(!status.success());
    #[cfg(unix)]
    assert_eq!(
        std::os::unix::process::ExitStatusExt::signal(&status),
        Some(9)
    );
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    let receipt = store.identity_receipt(step.step_id).unwrap().unwrap();
    assert!(matches!(
        receipt.outcome,
        IdentityOutcome::Applied {
            expected_revision: 1,
            revision: 2
        }
    ));
    assert_eq!(
        store.load_subject(agent).unwrap().0.committed_at,
        receipt.committed_at
    );
    assert_eq!(
        store
            .latest_identity(agent)
            .unwrap()
            .unwrap()
            .display_name
            .as_deref(),
        Some("岚")
    );
    let mut subject = state(store.clone(), agent).unwrap();
    assert_native_result_retains(&store, &subject, &step, raw);
    execute_step(2, &[], &mut subject, &close).await.unwrap();
    let sealed = super::frozen_input(&store, &subject.step)?;
    assert_eq!(sealed.identity.unwrap().revision, 2);
    let current = store.latest_identity(agent).unwrap().unwrap();
    let operator = Policy::revise(
        &current,
        &[IdentityChange::Name("operator choice".into())],
        IdentitySource::Operator,
    )
    .unwrap();
    store.append_identity(&operator, 2).unwrap();
    // The stale model choice is recorded through the same durable boundary;
    // its identity tool call is what S1 admits.
    let stale_id = record_result(&store, &mut subject, "[identity:name] stale model choice");
    drop(subject);
    let mut subject = state(store.clone(), agent).unwrap();
    let (tx, mut rx) = tokio::sync::broadcast::channel(4);
    subject = subject.with_outbox(tx);
    execute_step(
        2,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(rx.try_recv().unwrap().identity_revision, Some(3));
    let conflict = store.identity_receipt(stale_id).unwrap().unwrap();
    assert!(matches!(
        conflict.outcome,
        IdentityOutcome::Conflict {
            expected_revision: 2,
            actual_revision: Some(3)
        }
    ));
    assert_eq!(
        store
            .latest_identity(agent)
            .unwrap()
            .unwrap()
            .display_name
            .as_deref(),
        Some("operator choice")
    );
    assert_eq!(subject.head.committed_step_no, 2);
    assert!(super::build_system_prompt(&subject, &[], &[]).contains("上一轮改身份没生效"));
    drop(subject);
    // Simulate a pre-raw-history instance without deleting its committed
    // steps/CAS evidence. Admission must request migration, not thin history.
    rusqlite::Connection::open(dir.join("store.db"))
        .unwrap()
        .execute_batch(
            "DELETE FROM subject_raw_inputs; DELETE FROM session_events; DELETE FROM raw_sessions;",
        )
        .unwrap();
    let error = state(store.clone(), agent)
        .err()
        .expect("legacy raw gap must block");
    assert!(error.to_string().contains("raw history migration required"));
    // Retain this container-disk fixture as crash evidence, not production data.
    Ok(())
}

/// Native Cordis replacement reaches the real S0 consumer. The old generation
/// finishes only its sealed request; recovery never reinterprets it with B.
#[tokio::test]
async fn native_identity_replacement_is_bound_to_sealed_request() {
    use cordis_core::{Context, Plugin, PreparedPlugin};
    use shenko_identity::{
        DefaultIdentityPolicy as DefaultPolicy, IdentityPlugin, IdentityPolicy, IdentityService,
    };
    use shenko_types::identity::*;
    struct OtherPolicy;
    impl IdentityPolicy for OtherPolicy {
        fn revision(&self) -> &str {
            "test.identity/other@1"
        }
        fn genesis(&self, agent: EntityId, name: Option<&str>) -> IdentityProfile {
            DefaultPolicy::genesis(agent, name)
        }
        fn persona_section(&self, profile: &IdentityProfile) -> String {
            format!("replacement provider at revision {}", profile.revision)
        }
        fn parse_control(&self, header: &str, value: &str) -> Option<IdentityChange> {
            DefaultPolicy.parse_control(header, value)
        }
        fn revise(
            &self,
            profile: &IdentityProfile,
            changes: &[IdentityChange],
            source: IdentitySource,
        ) -> Option<IdentityProfile> {
            DefaultPolicy::revise(profile, changes, source)
        }
    }
    let (_dir, store, agent) = fixture();
    let ctx = Context::new();
    let (head, _) = store.load_subject(agent).unwrap();
    let registry = Arc::new(shenko_context_policy::PolicyRegistry::with_ledger(
        shenko_context_policy::WindowLedger::new(Arc::new(
            shenko_context_policy::StoreWindowLog::new(store.clone(), EntityId(head.branch_id.0)),
        )),
    ));
    let context_plugin = shenko_context_policy::ContextPolicyHost;
    let context_input = context_plugin.prepare(registry).unwrap();
    let _context_host = ctx
        .spawn(PreparedPlugin::from_input(context_plugin, context_input))
        .await
        .unwrap();
    let first = ctx.spawn(shenko_identity::default_plugin()).await.unwrap();
    let service = ctx.try_service::<IdentityService>().unwrap();
    store
        .initialize_identity(&service.genesis(agent, None))
        .unwrap();
    let mut subject = SubjectLoopState::new(
        agent,
        Arc::new(Inbox::new(8)),
        store.clone(),
        ctx.clone(),
        shenko_channel_napcat::qq_test_registry(),
    )
    .unwrap()
    .with_hooks(Arc::new(HookRegistry::new()));
    let close = tokio_util::sync::CancellationToken::new();
    close.cancel();
    execute_step(1, &[], &mut subject, &close).await.unwrap();
    let frozen = super::frozen_input(&store, &subject.step).unwrap();
    assert_eq!(
        frozen.identity_provider_revision,
        "shenko.identity/default@1"
    );
    assert!(frozen.payload.system_prompt.contains("你还没有名字"));
    first.dispose().await.unwrap();
    assert!(ctx.try_service::<IdentityService>().is_err());
    let plugin = IdentityPlugin;
    let prepared = plugin.prepare(Arc::new(OtherPolicy)).unwrap();
    let second = ctx
        .spawn(PreparedPlugin::from_input(plugin, prepared))
        .await
        .unwrap();
    assert_eq!(
        ctx.try_service::<IdentityService>().unwrap().revision(),
        "test.identity/other@1"
    );
    let reopened = SubjectLoopState::new(
        agent,
        Arc::new(Inbox::new(8)),
        store.clone(),
        ctx.clone(),
        shenko_channel_napcat::qq_test_registry(),
    );
    assert!(
        reopened
            .err()
            .unwrap()
            .to_string()
            .contains("IDENTITY_PROVIDER_REVISION_MISMATCH")
    );
    // The original live request retained its original service until S1, even
    // though Cordis withdrew that service from new consumers.
    let body = chat_body(
        "",
        &[("identity", serde_json::json!({"field":"name","value":"岚"}))],
    );
    record_result_with_response(&store, &mut subject, "", &body);
    execute_step(1, &[], &mut subject, &close).await.unwrap();
    assert_eq!(store.latest_identity(agent).unwrap().unwrap().revision, 2);
    execute_step(2, &[], &mut subject, &close).await.unwrap();
    let next = super::frozen_input(&store, &subject.step).unwrap();
    assert_eq!(next.identity_provider_revision, "test.identity/other@1");
    assert!(
        next.payload
            .system_prompt
            .contains("replacement provider at revision 2")
    );
    assert!(!next.payload.system_prompt.contains("你还没有名字"));
    second.dispose().await.unwrap();
    assert!(ctx.try_service::<IdentityService>().is_err());
}

fn chat_body(text: &str, calls: &[(&str, serde_json::Value)]) -> String {
    let calls: Vec<_> = calls
        .iter()
        .enumerate()
        .map(|(index, (name, arguments))| {
            serde_json::json!({"id":format!("call_{index}"),"type":"function","function":{
            "name":name,"arguments":arguments.to_string()}})
        })
        .collect();
    let mut message = serde_json::json!({"role":"assistant", "content":text});
    let reason = if calls.is_empty() {
        "stop"
    } else {
        message["tool_calls"] = calls.into();
        "tool_calls"
    };
    serde_json::json!({"choices":[{"message":message,"finish_reason":reason}],
        "usage":{"prompt_tokens":23,"completion_tokens":11}})
    .to_string()
}

#[tokio::test]
async fn native_output_end_binds_visible_text_to_the_complete_raw_result() {
    use shenko_types::output::OutputAction;
    for tampered in [false, true] {
        let (_dir, store, agent) = fixture();
        let mut subject = state(store.clone(), agent)
            .unwrap()
            .with_output_end_required(true);
        let cancelled = tokio_util::sync::CancellationToken::new();
        cancelled.cancel();
        let input = message("请写下完整结论");
        admit_web_event(&store, agent, "native-output-end", &input);
        execute_step(1, &[input], &mut subject, &cancelled)
            .await
            .unwrap();
        let input = super::frozen_input(&store, &subject.step).unwrap();
        assert!(input.offered_tools.is_some());
        assert!(
            input
                .context
                .payload_layout
                .as_ref()
                .unwrap()
                .require_output_end
        );
        let visible = "结论已经写完。\n";
        let raw = format!("{visible}[end]\n");
        let body = chat_body(
            &raw,
            &[("remember", serde_json::json!({"text":"保留这个结论"}))],
        );
        record_result_with_response(&store, &mut subject, &raw, &body);
        let mut output = recorded_decision_output(&store, &subject);
        assert_eq!(output.text, visible);
        if tampered {
            output.text.push_str("篡改");
        }
        let control = output.controls[0].clone();
        let action_id = control.action_id;
        let OutputAction::Remember {
            text,
            supersedes_entry_id,
            knowledge_kind,
            applicability,
            sources,
            page,
        } = &control.action
        else {
            panic!("fixture must produce one remember action");
        };
        let content_ref = super::seal_step_object(
            &store,
            1,
            text.as_bytes(),
            "text/plain",
            "memory_intents",
            "text",
            1,
        )
        .unwrap();
        let next = EntityId::new();
        let decision = StepDecision {
            schema_version: shenko_store::channel::DECISION_SCHEMA_VERSION,
            step_id: subject.step.step_id,
            output,
            identity_intent: None,
            input_plan_ref: subject.step.input_plan_ref.clone().unwrap(),
            model_result_ref: subject.step.model_result_ref.clone(),
            applied_steering_refs: vec![],
            event_dispositions: vec![],
            delegated_task_intents: vec![],
            child_dialogue_intents: vec![],
            memory_intents: vec![MemoryIntent {
                intent_id: action_id,
                kind: MemoryIntentKind::Save,
                scope: "personal".into(),
                content_ref: Some(content_ref),
                supersedes_entry_id: *supersedes_entry_id,
                knowledge_kind: knowledge_kind.clone(),
                applicability: applicability.clone(),
                sources: sources.clone(), page: page.clone(),
            }],
            policy_intents: vec![],
            publication_intents: vec![],
            pending_obligations: vec![],
            unknown_acknowledgements: vec![],
            attention_policy: None,
            evidence_refs: vec![],
            successor_step_id: next,
        };
        let mut step = subject.step.clone();
        step.state = SubjectStepState::Committed;
        step.record_revision = RecordRevision(step.record_revision.0 + 1);
        step.decision_ref = Some(
            super::seal_step_object(
                &store,
                1,
                &serde_json::to_vec(&decision).unwrap(),
                "application/json",
                "decisions",
                "StepDecision",
                decision.schema_version,
            )
            .unwrap(),
        );
        let result = store.commit_step_and_advance_head(&step, &subject.head, next);
        if tampered {
            assert!(
                result.is_err(),
                "visible text must match the sealed raw result minus [end]"
            );
            assert_eq!(store.load_subject(agent).unwrap().0.committed_step_no, 0);
            assert!(
                store
                    .committed_intents(Some("memory"), None, 8)
                    .unwrap()
                    .is_empty()
            );
        } else {
            result.unwrap();
            assert_eq!(store.load_subject(agent).unwrap().0.committed_step_no, 1);
            assert_eq!(
                store
                    .committed_intents(Some("memory"), None, 8)
                    .unwrap()
                    .len(),
                1
            );
        }
    }
}

#[tokio::test]
async fn native_duplicate_obligation_terminal_opens_a_recoverable_correction() {
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    execute_step(1, &[], &mut subject, &cancelled)
        .await
        .unwrap();
    record_result(
        &store,
        &mut subject,
        "[obligation] {\"description\":\"keep this promise\"}",
    );
    execute_step(1, &[], &mut subject, &cancelled)
        .await
        .unwrap()
        .unwrap();
    let obligation = store.open_subject_obligations(agent).unwrap().remove(0);
    execute_step(2, &[], &mut subject, &cancelled)
        .await
        .unwrap();
    let arguments = serde_json::json!({"obligation_id":obligation.obligation_id,
        "state":"completed","reason":"the promise is fulfilled"});
    let body = chat_body(
        "",
        &[
            ("obligation_terminal", arguments.clone()),
            ("obligation_terminal", arguments),
        ],
    );
    let rejected_id = record_result_with_response(&store, &mut subject, "", &body);
    let original_head = subject.head.clone();
    assert!(execute_step(
        2,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap()
    .is_none());
    assert_eq!(subject.head.committed_at, original_head.committed_at);
    assert_eq!(
        subject.head.committed_step_id,
        original_head.committed_step_id
    );
    assert_eq!(
        subject.head.committed_step_no,
        original_head.committed_step_no
    );
    assert_eq!(
        store.open_subject_obligations(agent).unwrap(),
        vec![obligation.clone()]
    );
    let retired = store
        .get_step(&original_head.branch_id, rejected_id)
        .unwrap()
        .unwrap();
    assert_eq!(retired.state, SubjectStepState::Retired);
    let rejection: ControlOutputRejection = serde_json::from_slice(
        &super::read_sealed(&store, retired.retry_reason_ref.as_ref().unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(rejection.error.code, "CONTROL_PROTOCOL_INVALID");
    assert!(
        rejection.error.details["reason"]
            .as_str()
            .unwrap()
            .contains("同一义务")
    );

    drop((subject, store));
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let mut subject = state(store.clone(), agent).unwrap();
    record_result(
        &store,
        &mut subject,
        &format!(
            "[obligation:terminal] {}",
            serde_json::json!({
        "obligation_id":obligation.obligation_id,"state":"completed","reason":"corrected judgment"})
        ),
    );
    execute_step(
        2,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap()
    .expect("the corrected result commits without another dispatch");
    assert_eq!(subject.head.committed_step_no, 2);
    assert!(store.open_subject_obligations(agent).unwrap().is_empty());
}

#[tokio::test]
async fn native_duplicate_identity_is_rejected_before_s1_and_can_be_corrected() {
    use shenko_identity::DefaultIdentityPolicy;
    let (_dir, store, agent) = fixture();
    store
        .initialize_identity(&DefaultIdentityPolicy::genesis(agent, None))
        .unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    execute_step(1, &[], &mut subject, &cancelled)
        .await
        .unwrap();
    let body = chat_body(
        "",
        &[
            (
                "identity",
                serde_json::json!({"field":"name","value":"first"}),
            ),
            (
                "identity",
                serde_json::json!({"field":"name","value":"second"}),
            ),
        ],
    );
    let rejected_id = record_result_with_response(&store, &mut subject, "", &body);
    let original_head = subject.head.clone();
    assert!(execute_step(
        1,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap()
    .is_none());
    assert_eq!(subject.head.committed_at, original_head.committed_at);
    assert_eq!(
        subject.head.committed_step_id,
        original_head.committed_step_id
    );
    assert_eq!(
        subject.head.committed_step_no,
        original_head.committed_step_no
    );
    assert_eq!(store.latest_identity(agent).unwrap().unwrap().revision, 1);
    let retired = store
        .get_step(&original_head.branch_id, rejected_id)
        .unwrap()
        .unwrap();
    assert_eq!(retired.state, SubjectStepState::Retired);
    let rejection: ControlOutputRejection = serde_json::from_slice(
        &super::read_sealed(&store, retired.retry_reason_ref.as_ref().unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(rejection.error.code, "CONTROL_PROTOCOL_INVALID");
    assert!(
        rejection.error.details["reason"]
            .as_str()
            .unwrap()
            .contains("身份修订")
    );

    record_result(&store, &mut subject, "[identity:name] 岚");
    execute_step(
        1,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap()
    .expect("one identity revision is admitted");
    assert_eq!(subject.head.committed_step_no, 1);
    assert_eq!(store.latest_identity(agent).unwrap().unwrap().revision, 2);
}

/// Feed one already-recorded model result through the real S1 admission path.
/// This is a deterministic product-mechanics fixture, not live-model proof.
fn record_result(
    store: &Arc<Store>,
    subject: &mut SubjectLoopState,
    raw: &str,
) -> shenko_types::ids::EntityId {
    if let Some((text, calls)) = native_fixture(store, subject, raw) {
        let calls: Vec<(&str, serde_json::Value)> = calls
            .iter()
            .map(|(name, arguments)| (name.as_str(), arguments.clone()))
            .collect();
        let body = chat_body(&text, &calls);
        return record_result_with_response(store, subject, &text, &body);
    }
    let body = serde_json::json!({"choices":[{"message":{"role":"assistant","content":raw},"finish_reason":"stop"}]}).to_string();
    record_result_with_response(store, subject, raw, &body)
}

/// Translate a legacy control-line fixture into the native tool-call shape the
/// sealed request actually offers. Tests keep writing the compact control text;
/// the helper records what a provider would have returned for the same decision
/// under the native protocol: the visible body without protocol lines and one
/// tool call per control. `None` means the step is not native, or the text is
/// not a decision the legacy protocol accepts, and the caller records the
/// original bytes.
fn native_fixture(
    store: &Arc<Store>,
    subject: &SubjectLoopState,
    raw: &str,
) -> Option<(String, Vec<(String, serde_json::Value)>)> {
    let input = super::frozen_input(store, &subject.step).ok()?;
    let tools = input.offered_tools.as_ref()?;
    let raw_ref = store
        .cas
        .seal_object(raw.as_bytes(), "text/plain", "model_results", "text", 1)
        .ok()?
        .object;
    let wait_id = input
        .semantic_wait
        .as_ref()
        .filter(|wait| wait.is_active())
        .map(|wait| wait.wait_id);
    let parsed = crate::output::parse_output(
        subject.step.step_id,
        raw_ref,
        raw,
        &subject.identity_service,
        &subject.channels,
        wait_id,
    )
    .ok()?;
    let calls = parsed
        .controls
        .iter()
        .map(|control| native_call(&control.action, tools))
        .collect::<Option<Vec<_>>>()?;
    Some((parsed.text, calls))
}

/// One offered provider tool call that decodes to the same decision as the
/// legacy control it replaces.
fn native_call(
    action: &shenko_types::output::OutputAction,
    tools: &[shenko_types::tool::OfferedTool],
) -> Option<(String, serde_json::Value)> {
    use shenko_types::tool::ToolExecutor;
    let encoded = serde_json::to_value(action).ok()?;
    match action {
        shenko_types::output::OutputAction::Reply { target, text } => {
            let tool = tools.iter().find(|tool| {
                matches!(&tool.executor, ToolExecutor::Channel { channel, account, .. }
                    if channel == &target.channel && account == &target.account)
            })?;
            let mut arguments = serde_json::json!({
                "audience": target.kind.clone(), "id": target.id.clone(), "text": text.clone(),
            });
            if tool.parameters["properties"]
                .get("reply_to_message_id")
                .is_some()
            {
                arguments["reply_to_message_id"] =
                    serde_json::to_value(&target.reply_to_message_id).ok()?;
            }
            if tool.parameters["properties"].get("mention_all").is_some() && target.mention_all {
                arguments["mention_all"] = serde_json::json!(true);
            }
            Some((tool.name.clone(), arguments))
        }
        shenko_types::output::OutputAction::Delegate {
            definition: Some(definition),
            ..
        } => {
            let tool = tools.iter().find(|tool| {
                matches!(&tool.executor, ToolExecutor::Native { kind, definition_version, .. }
                    if kind == &definition.kind && *definition_version == definition.definition_version)
            })?;
            Some((tool.name.clone(), definition.input.clone()))
        }
        shenko_types::output::OutputAction::DelegateModel { spec } => {
            let tool = tools.iter().find(|tool| {
                matches!(&tool.executor, ToolExecutor::Native { kind, .. }
                    if kind == crate::model_child::MODEL_CHILD_KIND)
            })?;
            Some((tool.name.clone(), serde_json::to_value(spec.as_ref()).ok()?))
        }
        shenko_types::output::OutputAction::SemanticWait { change, .. } => {
            let mut arguments = serde_json::to_value(change).ok()?;
            arguments.as_object_mut()?.remove("wait_id");
            Some(("semantic_wait".to_owned(), arguments))
        }
        shenko_types::output::OutputAction::Remember { .. } => {
            let mut arguments = encoded.as_object()?.clone();
            arguments.remove("kind");
            Some(("remember".to_owned(), serde_json::Value::Object(arguments)))
        }
        _ => {
            let name = encoded.get("kind")?.as_str()?.to_owned();
            let field = if encoded.get("spec").is_some() {
                "spec"
            } else if encoded.get("change").is_some() {
                "change"
            } else {
                return None;
            };
            Some((name, encoded.get(field)?.clone()))
        }
    }
}

fn record_result_with_response(
    store: &Arc<Store>,
    subject: &mut SubjectLoopState,
    raw: &str,
    provider_response: &str,
) -> EntityId {
    let head = subject.head.clone();
    let mut step = subject.step.clone();
    let step_id = step.step_id;
    let input = super::frozen_input(store, &step).unwrap();
    let response = shenko_broker::compat::parse_response(
        shenko_broker::compat::ApiProtocol::OpenAiCompletions,
        provider_response.to_owned(),
        None,
        Vec::new(),
    )
    .unwrap()
    .response;
    let version = if input.offered_tools.is_some() {
        assert_eq!(raw, response.content);
        3
    } else {
        assert!(response.tool_calls.is_empty());
        2
    };
    step.state = SubjectStepState::AwaitingModel;
    step.active_request_id = Some(input.request_id);
    let revision = step.record_revision;
    step.record_revision = RecordRevision(revision.0 + 1);
    store.upsert_step(&step, &head, revision).unwrap();
    let raw_ref = store
        .cas
        .seal_object(raw.as_bytes(), "text/plain", "model_results", "text", 1)
        .unwrap()
        .object;
    step.state = SubjectStepState::ResultRecorded;
    step.model_result_ref = Some(raw_ref.clone());
    step.model_outcome_ref = Some(
        store
            .cas
            .seal_object(
                &serde_json::to_vec(&SubjectModelOutcome {
                    schema_version: version,
                    tool_calls: response.tool_calls,
                    request_id: input.request_id,
                    result_ref: raw_ref,
                    stop_reason: response.stop_reason,
                    raw_response: response.raw_response,
                    usage: None,
                })
                .unwrap(),
                "application/json",
                "model_outcomes",
                "SubjectModelOutcome",
                version,
            )
            .unwrap()
            .object,
    );
    let revision = step.record_revision;
    step.record_revision = RecordRevision(revision.0 + 1);
    store.upsert_step(&step, &head, revision).unwrap();
    subject.step = step;
    step_id
}

/// Record a result the native protocol cannot admit: two tool calls that share
/// one provider ID, so no call can be attributed to a decision and the whole
/// result is rejected at R0. The visible text stays exactly what the model
/// wrote, so a correction's immutable tail is that text and nothing else.
fn record_malformed_result(
    store: &Arc<Store>,
    subject: &mut SubjectLoopState,
    visible: &str,
) -> shenko_types::ids::EntityId {
    let call = |text: &str| {
        serde_json::json!({"id":"call_0","type":"function",
        "function":{"name":"remember","arguments":serde_json::json!({"text":text}).to_string()}})
    };
    let body = serde_json::json!({"choices":[{"message":{"role":"assistant","content":visible,
        "tool_calls":[call("first"), call("second")]},"finish_reason":"tool_calls"}]})
    .to_string();
    record_result_with_response(store, subject, visible, &body)
}

/// What a retired native step retains of the legacy control text its fixture
/// wrote. The sealed result is exactly the visible body the provider returned,
/// the whole provider response is the terminal outcome's raw response, and the
/// retained tool calls still decode — through the real S1 parser, against this
/// step's own frozen request — to the same decision the control text expresses.
pub(super) fn assert_native_result_retains(
    store: &Store,
    subject: &SubjectLoopState,
    step: &SubjectStep,
    raw: &str,
) {
    let input = super::frozen_input(store, step).unwrap();
    let visible = String::from_utf8(
        super::read_sealed(
            store,
            step.model_result_ref
                .as_ref()
                .expect("the step keeps its model result"),
        )
        .unwrap(),
    )
    .unwrap();
    let outcome: SubjectModelOutcome = serde_json::from_slice(
        &super::read_sealed(
            store,
            step.model_outcome_ref
                .as_ref()
                .expect("the step keeps its terminal outcome"),
        )
        .unwrap(),
    )
    .unwrap();
    let provider: serde_json::Value = serde_json::from_str(&outcome.raw_response).unwrap();
    assert_eq!(
        provider["choices"][0]["message"]["content"].as_str(),
        Some(visible.as_str()),
        "the sealed result is exactly the visible content of the retained provider response"
    );
    let wait_id = input
        .semantic_wait
        .as_ref()
        .filter(|wait| wait.is_active())
        .map(|wait| wait.wait_id);
    let legacy_ref = store
        .cas
        .seal_object(raw.as_bytes(), "text/plain", "model_results", "text", 1)
        .unwrap()
        .object;
    let legacy = crate::output::parse_output(
        step.step_id,
        legacy_ref,
        raw,
        &subject.identity_service,
        &subject.channels,
        wait_id,
    )
    .unwrap();
    let native = crate::native_output::parse(
        step.step_id,
        outcome.result_ref.clone(),
        &visible,
        &outcome,
        input
            .offered_tools
            .as_deref()
            .expect("a native step seals the tools it offered"),
        &crate::native_output::DecisionContext {
            child_only: &[],
            channels: &subject.channels,
            events: &input.events,
            store,
            source: &input.context.source,
            wait: input.semantic_wait.as_ref(),
        },
        false,
    )
    .unwrap();
    assert_eq!(native.text, legacy.text, "the visible body is retained");
    assert_eq!(
        native.controls.len(),
        legacy.controls.len(),
        "every control line is retained as one offered tool call"
    );
    for (native_control, legacy_control) in native.controls.iter().zip(&legacy.controls) {
        assert_eq!(
            serde_json::to_value(&native_control.action).unwrap(),
            serde_json::to_value(&legacy_control.action).unwrap(),
            "the retained tool call still decodes to the decision the control text expresses"
        );
    }
}

/// The decision output the real S1 parser decodes from an already-recorded
/// native result. A hand-built decision must carry this native shape.
fn recorded_decision_output(
    store: &Arc<Store>,
    subject: &SubjectLoopState,
) -> shenko_types::output::ParsedOutput {
    let step = &subject.step;
    let outcome = store.recorded_model_outcome(step).unwrap();
    let input = super::frozen_input(store, step).unwrap();
    let visible = String::from_utf8(
        super::read_sealed(store, step.model_result_ref.as_ref().unwrap()).unwrap(),
    )
    .unwrap();
    let require_output_end = input
        .context
        .payload_layout
        .as_ref()
        .is_some_and(|layout| layout.require_output_end);
    crate::native_output::parse(
        step.step_id,
        outcome.result_ref.clone(),
        &visible,
        &outcome,
        input.offered_tools.as_deref().unwrap(),
        &crate::native_output::DecisionContext {
            child_only: &[],
            channels: &subject.channels,
            events: &input.events,
            store,
            source: &input.context.source,
            wait: None,
        },
        require_output_end,
    )
    .unwrap()
}

#[tokio::test]
async fn unselected_disposition_preserves_evidence_and_reopens_a_correction() {
    let (dir, store, agent) = fixture();
    let selected = message("retain this selected input");
    admit_web_event(&store, agent, "correction-original", &selected);
    let mut subject = state(store.clone(), agent).unwrap();
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    execute_step(1, &[selected.clone()], &mut subject, &cancelled)
        .await
        .unwrap();
    let unknown = EntityId::new();
    let raw = format!(
        "[remember] must not commit this partial decision\n[dispose] {}",
        serde_json::json!({"event_id":unknown,"disposition":"acknowledged"})
    );
    let withdrawn = message("已撤回的网页引导不会打断补写");
    admit_web_event(&store, agent, "correction-withdrawn", &withdrawn);
    store
        .submit_web_withdrawal(agent, "correction-withdrawn", "withdraw")
        .unwrap()
        .unwrap();
    let rejected_id = record_result(&store, &mut subject, &raw);
    let rejected = subject.step.clone();
    let original_head = subject.head.clone();
    assert!(
        execute_step(
            1,
            &[],
            &mut subject,
            &tokio_util::sync::CancellationToken::new()
        )
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(subject.head.committed_at, original_head.committed_at);
    assert_eq!(subject.head.committed_step_no, 0);
    assert!(store.committed_intents(None, None, 8).unwrap().is_empty());
    assert!(
        store
            .event_disposition_commit(agent, selected.event_id)
            .unwrap()
            .is_none()
    );
    assert!(
        store
            .event_disposition_commit(agent, unknown)
            .unwrap()
            .is_none()
    );
    let retired = store
        .get_step(&original_head.branch_id, rejected_id)
        .unwrap()
        .unwrap();
    assert_eq!(retired.state, SubjectStepState::Retired);
    assert_eq!(retired.model_result_ref, rejected.model_result_ref);
    assert_eq!(retired.model_outcome_ref, rejected.model_outcome_ref);
    assert_eq!(retired.input_plan_ref, rejected.input_plan_ref);
    assert_native_result_retains(&store, &subject, &retired, &raw);
    let rejection: ControlOutputRejection = serde_json::from_slice(
        &super::read_sealed(&store, retired.retry_reason_ref.as_ref().unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(rejection.error.code, "CONTROL_PROTOCOL_INVALID");
    assert_eq!(rejection.request_id, rejected.active_request_id.unwrap());
    assert_eq!(rejection.replacement_step_id, subject.step.step_id);
    drop(subject);
    drop(store);

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let mut subject = state(reopened.clone(), agent).unwrap();
    assert_eq!(subject.step.step_id, rejection.replacement_step_id);
    assert_eq!(subject.step.state, SubjectStepState::Preparing);
    let correction = super::frozen_input(&reopened, &subject.step).unwrap();
    assert_eq!(correction.events.len(), 1);
    assert_eq!(correction.events[0].event_id, selected.event_id);
    // A new IM interrupts the pinned correction at the next conclusive
    // invalid result. No controls from either invalid result are admitted.
    let fresh = message("new interaction must enter the next input selection");
    admit_web_event(&reopened, agent, "correction-fresh", &fresh);
    record_result(&reopened, &mut subject, &raw);
    let full_page = reopened
        .control_output_correction(&subject.head, &subject.step, 1)
        .unwrap();
    assert!(matches!(
        full_page.replacement,
        ControlOutputReplacement::PinnedCorrection
    ));
    execute_step(
        1,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(subject.step.state, SubjectStepState::Planned);
    assert!(subject.step.input_plan_ref.is_none() && subject.step.active_request_id.is_none());
    assert_eq!(subject.head.committed_step_no, 0);
    let reselection: ControlOutputRejection = serde_json::from_slice(
        &super::read_sealed(&reopened, subject.step.retry_reason_ref.as_ref().unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(reselection.schema_version, 3);
    assert!(
        matches!(reselection.correction.as_ref().unwrap().replacement,
        ControlOutputReplacement::ReselectInput { cause: ControlInputReselection::FreshInteractive { event_id } }
            if event_id == fresh.event_id)
    );
    let pending = reopened.pending_inbox_events(agent, 8).unwrap();
    assert!(pending.iter().any(|(id, _)| *id == selected.event_id));
    assert!(pending.iter().any(|(id, _)| *id == fresh.event_id));
    assert!(
        reopened
            .event_disposition_commit(agent, selected.event_id)
            .unwrap()
            .is_none()
    );
    assert!(
        reopened
            .committed_intents(None, None, 8)
            .unwrap()
            .is_empty()
    );
    drop((subject, reopened));
    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let mut subject = state(reopened.clone(), agent).unwrap();
    assert_eq!(subject.step.state, SubjectStepState::Planned);
    let events: Vec<shenko_types::inbox::InboxEvent> = reopened
        .pending_inbox_events(agent, 8)
        .unwrap()
        .into_iter()
        .map(|(_, data)| serde_json::from_str(&data).unwrap())
        .collect();
    execute_step(1, &events, &mut subject, &cancelled)
        .await
        .unwrap();
    let renewed = super::frozen_input(&reopened, &subject.step).unwrap();
    assert!(
        renewed
            .events
            .iter()
            .any(|event| event.event_id == fresh.event_id)
    );
    assert!(
        renewed
            .events
            .iter()
            .any(|event| event.event_id == selected.event_id)
    );
    assert!(renewed.context.correction_observation.is_none());
    let repaired = format!(
        "[dispose] {}\n[dispose] {}",
        serde_json::json!({"event_id":selected.event_id,"disposition":"acknowledged"}),
        serde_json::json!({"event_id":fresh.event_id,"disposition":"acknowledged"})
    );
    record_result(&reopened, &mut subject, &repaired);
    execute_step(
        1,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap()
    .expect("corrected S1 commits without another provider request");
    assert_eq!(subject.head.committed_step_no, 1);
    assert!(
        reopened
            .event_disposition_commit(agent, selected.event_id)
            .unwrap()
            .is_some()
    );
    assert!(
        reopened
            .event_disposition_commit(agent, fresh.event_id)
            .unwrap()
            .is_some()
    );
    assert!(
        reopened
            .event_disposition_commit(agent, unknown)
            .unwrap()
            .is_none()
    );
    assert!(
        reopened
            .committed_intents(Some("memory"), None, 8)
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn unknown_disposition_preserves_evidence_and_reopens_correction() {
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    execute_step(1, &[], &mut subject, &cancelled)
        .await
        .unwrap();
    let raw = format!(
        "[remember] this rejected decision must not save memory\n[dispose] {}",
        serde_json::json!({"event_id":EntityId::new(),"disposition":"acknowledged"})
    );
    let rejected_id = record_result(&store, &mut subject, &raw);
    let rejected = subject.step.clone();
    let original_head = subject.head.clone();
    let (tx, mut rx) = tokio::sync::broadcast::channel(8);
    subject = subject.with_outbox(tx);
    assert!(
        execute_step(
            1,
            &[],
            &mut subject,
            &tokio_util::sync::CancellationToken::new()
        )
        .await
        .unwrap()
        .is_none()
    );
    assert_eq!(subject.head.committed_at, original_head.committed_at);
    assert_eq!(subject.head.committed_step_no, 0);
    assert!(store.committed_intents(None, None, 8).unwrap().is_empty());
    assert!(store.open_subject_obligations(agent).unwrap().is_empty());
    assert!(rx.try_recv().is_err());
    let retired = store
        .get_step(&original_head.branch_id, rejected_id)
        .unwrap()
        .unwrap();
    assert_eq!(retired.state, SubjectStepState::Retired);
    assert_eq!(retired.model_result_ref, rejected.model_result_ref);
    assert_eq!(retired.model_outcome_ref, rejected.model_outcome_ref);
    assert_eq!(retired.input_plan_ref, rejected.input_plan_ref);
    assert_native_result_retains(&store, &subject, &retired, &raw);
    let rejection: ControlOutputRejection = serde_json::from_slice(
        &super::read_sealed(&store, retired.retry_reason_ref.as_ref().unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(rejection.error.code, "CONTROL_PROTOCOL_INVALID");
    assert_eq!(rejection.request_id, rejected.active_request_id.unwrap());
    assert_eq!(rejection.replacement_step_id, subject.step.step_id);
    assert!(rejection.error.details["reason"].as_str().unwrap().contains("not selected into this step"));
    drop(subject);
    drop(store);

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let mut subject = state(reopened.clone(), agent).unwrap();
    assert_eq!(subject.step.step_id, rejection.replacement_step_id);
    assert_eq!(subject.step.state, SubjectStepState::Preparing);
    let correction = super::frozen_input(&reopened, &subject.step).unwrap();
    assert!(correction.events.is_empty());
    assert!(correction.obligations.is_empty());
    record_result(&reopened, &mut subject, &raw);
    execute_step(
        1,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(subject.step.state, SubjectStepState::Preparing);
    // The third rejected result has exhausted two actual pinned corrections.
    // Count follows their immutable input parents, not process-local retries.
    record_result(&reopened, &mut subject, &raw);
    execute_step(
        1,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(subject.step.state, SubjectStepState::Planned);
    assert_eq!(subject.head.committed_step_no, 0);
    assert!(
        reopened
            .committed_intents(None, None, 8)
            .unwrap()
            .is_empty()
    );
    let boundary: ControlOutputRejection = serde_json::from_slice(
        &super::read_sealed(&reopened, subject.step.retry_reason_ref.as_ref().unwrap()).unwrap(),
    )
    .unwrap();
    let disposition = boundary.correction.as_ref().unwrap();
    assert_eq!(
        disposition.prior_pinned_corrections,
        MAX_PINNED_CONTROL_CORRECTIONS
    );
    assert!(matches!(
        disposition.replacement,
        ControlOutputReplacement::ReselectInput {
            cause: ControlInputReselection::CorrectionLimit
        }
    ));
    assert_native_result_retains(&reopened, &subject, &rejected, &raw);
    let mut unknown = reopened.recorded_model_outcome(&rejected).unwrap();
    unknown.stop_reason = "unknown".into();
    assert!(!unknown.permits_control_correction());
    drop((subject, reopened));
    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let mut subject = state(reopened.clone(), agent).unwrap();
    assert_eq!(subject.step.state, SubjectStepState::Planned);
    execute_step(1, &[], &mut subject, &cancelled)
        .await
        .unwrap();
    assert!(
        super::frozen_input(&reopened, &subject.step)
            .unwrap()
            .context
            .correction_observation
            .is_none()
    );
    record_result(
        &reopened,
        &mut subject,
        "Continue from the original durable receipts.",
    );
    execute_step(
        1,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap()
    .expect("corrected S1 commits without replaying the rejected request");
    assert_eq!(subject.head.committed_step_no, 1);
    assert!(reopened.open_subject_obligations(agent).unwrap().is_empty());
    assert!(
        reopened
            .committed_intents(Some("memory"), None, 8)
            .unwrap()
            .is_empty()
    );
}

/// R143: a wait is a durable subject decision, not an in-memory flag.
/// Polling never renews its deadline, an unrelated message does not end it and
/// a late continue cannot resurrect a wait that already ended.
async fn commit_output(
    store: &Arc<Store>,
    subject: &mut SubjectLoopState,
    seq: u64,
    events: &[shenko_types::inbox::InboxEvent],
    raw: &str,
) -> shenko_types::ids::EntityId {
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    execute_step(seq, events, subject, &cancel).await.unwrap();
    let step_id = record_result(store, subject, raw);
    execute_step(
        seq,
        &[],
        subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap()
    .expect("S1 commits");
    step_id
}

#[tokio::test]
async fn canonical_root_json_text_survives_reopen_and_archive() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let raw = serde_json::to_string("[remember] literal JSON data\n[reply] still data")?;
    let step_id = commit_output(&store, &mut subject, 1, &[], &raw).await;
    let original = crate::outbox::committed_after(&store, agent, 0, None, 8)?;
    assert_eq!(original.len(), 1);
    assert_eq!(original[0].step_id, step_id);
    assert_eq!(original[0].text, raw);
    let decision = store
        .committed_decisions_after(agent, 0, None, 8)?
        .pop()
        .context("the literal JSON output has a committed decision")?
        .2;
    assert!(decision.output.controls.is_empty());
    assert_eq!(
        store.cas.read_object(&decision.output.raw_ref.digest)?,
        raw.as_bytes()
    );
    let mut archive = Vec::new();
    store.write_cognition_archive(&Default::default(), None, &mut archive)?;
    drop(subject);
    drop(store);

    let reopened = Store::open(dir.join("store.db"), dir.join("cas"))?;
    assert_eq!(
        crate::outbox::committed_after(&reopened, agent, 0, None, 8)?
            .first()
            .context("the reopened outbox retains the literal JSON output")?
            .text,
        raw
    );
    let receiver = Store::open(dir.join("receiver.db"), dir.join("receiver-cas"))?;
    receiver.import_cognition_archive(&archive[..], &Default::default())?;
    let imported = crate::outbox::committed_after(&receiver, agent, 0, None, 8)?;
    assert_eq!(imported[0].text, raw);
    assert_eq!(imported[0].commit_ref, original[0].commit_ref);
    let retained = receiver
        .committed_decisions_after(agent, 0, None, 8)?
        .pop()
        .context("the archive receiver retains the original committed decision")?
        .2;
    assert_eq!(retained.output.raw_ref, decision.output.raw_ref);
    assert!(retained.output.controls.is_empty());
    Ok(())
}

#[tokio::test]
async fn semantic_wait_is_durable_and_never_renewed_by_polling() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    // The wait must retain an installed provider's real binding in its S0.
    // commit_output cancels before dispatch and then records the fixture result.
    let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(
        shenko_broker::local_provider::LocalModelProvider::new(
            "http://127.0.0.1:1".into(),
            "semantic-wait-fixture".into(),
        ),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let first = commit_output(
        &store,
        &mut subject,
        1,
        &[],
        "[wait] {\"condition\":\"实验出现足以判断的结果\",\"max_wait_secs\":120}\n继续观察，不作无依据的结论。",
    )
    .await;
    let wait = store
        .semantic_wait(agent)
        .unwrap()
        .expect("the start control creates a durable wait");
    assert!(wait.is_active());
    assert_eq!(wait.condition, "实验出现足以判断的结果");
    assert_eq!(wait.created_step_id, first);
    let origin = store
        .get_step(&subject.head.branch_id, first)?
        .context("the wait retains its original committed step")?;
    assert_eq!(Some(&wait.context_ref), origin.input_plan_ref.as_ref());
    let origin_input = super::frozen_input(&store, &origin)?;
    assert_eq!(
        origin_input.provider_binding.as_ref(),
        Some(handle.binding())
    );
    assert_eq!(
        wait.deadline_at
            .signed_duration_since(wait.started_at)
            .num_seconds(),
        120
    );
    assert!(matches!(
        store.semantic_wait_receipt(first).unwrap().unwrap().outcome,
        SemanticWaitOutcome::Started
    ));
    let original_deadline = wait.deadline_at;
    let original_start = wait.started_at;

    // Recovery must not silently continue this wait with a different model
    // binding. It remains durable rather than pretending the wait ended.
    let (offline, changed_binding) = shenko_broker::broker::Broker::offline()?;
    let mut changed_subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(changed_binding);
    let error = crate::context_projection::prepare_context(&mut changed_subject, &[])
        .err()
        .expect("a different model binding cannot continue this wait");
    assert!(
        error
            .to_string()
            .contains("semantic wait model binding changed")
    );
    assert!(store.semantic_wait(agent).unwrap().unwrap().is_active());
    drop((changed_subject, offline));

    // The next S0 binds the same wait without asking the model to copy its id.
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    execute_step(2, &[], &mut subject, &cancel).await?;
    let frozen = super::frozen_input(&store, &subject.step).unwrap();
    let sealed_wait = frozen.semantic_wait.expect("S0 freezes the active wait");
    assert_eq!(sealed_wait.wait_id, wait.wait_id);
    assert_eq!(sealed_wait.deadline_at, original_deadline);
    let material = frozen
        .context
        .payload_layout
        .as_ref()
        .unwrap()
        .step_context(&frozen.payload)
        .unwrap();
    assert!(material.contains(&wait.condition));
    assert!(!material.contains(&wait.wait_id.to_string()));
    // Discard this sealed input only by completing it: the recorded result is
    // bound to the same S0, exactly as after a process reopen.
    let continued = record_result(
        &store,
        &mut subject,
        "[wait:continue]\n条件尚未满足，继续等待。",
    );
    execute_step(
        2,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap()
    .expect("continue commits");
    let after_continue = store.semantic_wait(agent).unwrap().unwrap();
    assert_eq!(after_continue.wait_id, wait.wait_id);
    assert_eq!(after_continue.started_at, original_start);
    assert_eq!(after_continue.deadline_at, original_deadline);
    assert!(matches!(
        store
            .semantic_wait_receipt(continued)
            .unwrap()
            .unwrap()
            .outcome,
        SemanticWaitOutcome::Continued
    ));
    let history = store
        .session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)
        .unwrap();
    // The continue decision is durable history as the native tool call the
    // model made: the call carries the decision, and the recorded assistant
    // result is the visible body alone.
    assert!(history.iter().any(|event| {
        event.event_type == "tool_call"
            && serde_json::from_str::<serde_json::Value>(&event.data)
                .ok()
                .is_some_and(|data| {
                    data["tool"] == "semantic_wait"
                        && data["text"]
                            .as_str()
                            .is_some_and(|text| text.contains("\"action\":\"continue\""))
                })
    }));
    assert!(
        !history
            .iter()
            .any(|event| event.event_type == "assistant" && event.data.contains("[wait:continue]")),
        "the wait control is a tool call, not visible assistant text"
    );
    assert!(!history.iter().any(|event| {
        event.event_type == "tool_call"
            && serde_json::from_str::<serde_json::Value>(&event.data)
                .ok()
                .is_some_and(|data| data["tool"] == "policy")
    }));

    // A new message is context for the model, not an automatic wait exit.
    let event = message("还有别的事要说，但实验结果仍未出来");
    let with_event = commit_output(
        &store,
        &mut subject,
        3,
        &[event.clone()],
        &format!(
            "我记下了新消息，实验仍未完成。\n[dispose] {}",
            serde_json::json!({
                "event_id":event.event_id,"disposition":"acknowledged",
            })
        ),
    )
    .await;
    assert!(
        store
            .event_disposition_commit(agent, event.event_id)
            .unwrap()
            .is_some()
    );
    let after_event = store.semantic_wait(agent).unwrap().unwrap();
    assert!(after_event.is_active());
    assert_eq!(after_event.deadline_at, original_deadline);
    assert!(store.semantic_wait_receipt(with_event).unwrap().is_none());

    let ended = commit_output(
        &store,
        &mut subject,
        4,
        &[],
        "[wait:end] 条件已经满足\n回到正常思考。",
    )
    .await;
    let after_end = store.semantic_wait(agent).unwrap().unwrap();
    assert!(matches!(
        &after_end.status,
        SemanticWaitStatus::Ended { reason } if reason == "条件已经满足"
    ));
    assert_eq!(after_end.deadline_at, original_deadline);
    assert!(matches!(
        store.semantic_wait_receipt(ended).unwrap().unwrap().outcome,
        SemanticWaitOutcome::Ended
    ));

    let late = subject.step.step_id;
    commit_tools(
        &store,
        &mut subject,
        5,
        &[],
        "迟到的继续。",
        &[("semantic_wait", serde_json::json!({"action":"continue"}))],
    )
    .await;
    // A late continue is a rejected tool call under the native contract: the
    // turn commits, the ended wait is untouched, and the rejection is durable
    // history the model reads back instead of a wait receipt.
    assert!(
        store.semantic_wait_receipt(late).unwrap().is_none(),
        "a late continue makes no semantic-wait decision"
    );
    let late_history = store
        .session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)
        .unwrap();
    let rejected = late_history
        .iter()
        .filter(|event| event.event_type == "tool_result")
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|data| data["step_id"] == serde_json::json!(late) && data["tool"] == "semantic_wait")
        .expect("the rejected continue is durable history");
    assert_eq!(rejected["is_error"], true);
    assert_eq!(rejected["evidence"]["status"], "rejected");
    assert!(matches!(
        store.semantic_wait(agent).unwrap().unwrap().status,
        SemanticWaitStatus::Ended { .. }
    ));
    // A changed judgment may replace an active wait in one S1. The original
    // condition and deadline stay in the old record rather than being renewed.
    commit_output(
        &store,
        &mut subject,
        6,
        &[],
        "[wait] {\"condition\":\"收到对方的答复\",\"max_wait_secs\":120}\n等待答复。",
    )
    .await;
    let old = store.semantic_wait(agent).unwrap().unwrap();
    let replaced = commit_output(&store, &mut subject, 7, &[message("现在请关注另一个独立结果")],
        "[wait:replace] {\"condition\":\"收到新的独立结果\",\"max_wait_secs\":180,\"reason\":\"关注转向新的结果\"}\n我改变关注。").await;
    let new = store.semantic_wait(agent).unwrap().unwrap();
    assert_ne!(new.wait_id, old.wait_id);
    assert_eq!(new.condition, "收到新的独立结果");
    assert_eq!(new.deadline_at, old.deadline_at);
    assert!(
        new.deadline_at
            .signed_duration_since(new.started_at)
            .num_seconds()
            <= 180
    );
    assert!(matches!(
        store
            .semantic_wait_receipt(replaced)
            .unwrap()
            .unwrap()
            .outcome,
        SemanticWaitOutcome::Replaced
    ));
    let previous_json: String = rusqlite::Connection::open(dir.join("store.db"))
        .unwrap()
        .query_row(
            "SELECT data FROM semantic_waits WHERE wait_id=?1",
            [old.wait_id.to_string()],
            |r| r.get(0),
        )
        .unwrap();
    let previous: SemanticWait = serde_json::from_str(&previous_json).unwrap();
    assert_eq!(previous.deadline_at, old.deadline_at);
    assert!(matches!(previous.status, SemanticWaitStatus::Ended { .. }));

    let renewal = commit_output(&store, &mut subject, 8, &[],
        "[wait:replace] {\"condition\":\"收到新的独立结果\",\"max_wait_secs\":600,\"reason\":\"还想等\"}\n继续观察。").await;
    assert!(matches!(
        store
            .semantic_wait_receipt(renewal)
            .unwrap()
            .unwrap()
            .outcome,
        SemanticWaitOutcome::Rejected { .. }
    ));
    // The subject reads a refusal as a failed call, with its reason.
    let refused = store.session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)?.into_iter()
        .filter(|event| event.event_type == "tool_result")
        .map(|event| serde_json::from_str::<serde_json::Value>(&event.data).unwrap())
        .find(|data| data["step_id"] == serde_json::json!(renewal)).expect("the renewal has a result");
    assert_eq!(refused["is_error"], true);
    assert!(refused["text"].as_str().unwrap().contains("would renew the existing wait"));
    let after_renewal = store.semantic_wait(agent).unwrap().unwrap();
    assert_eq!(after_renewal.wait_id, new.wait_id);
    assert_eq!(after_renewal.deadline_at, new.deadline_at);
    // Rejecting stale or renewing controls never costs the subject its successor.
    assert_eq!(subject.head.committed_step_no, 8);
    assert_eq!(subject.step.step_no, 9);
    // Keep the fixture on container disk for independent inspection.
    Ok(())
}

/// The subject may choose to be quiet while a wait is open. Nothing happening
/// keeps it quiet; what it already saw does not wake it, anything new does.
#[tokio::test]
async fn a_chosen_quiet_lasts_until_something_happens() -> anyhow::Result<()> {
    use crate::own_time::stay_quiet;
    let (_dir, store, agent) = fixture();
    let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(
        shenko_broker::local_provider::LocalModelProvider::new("http://127.0.0.1:1".into(), "quiet-fixture".into()), 1)?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle);
    let start = serde_json::json!({"action":"start","condition":"有人说话","max_wait_secs":600});
    let quiet = |action: &str| serde_json::json!({"action":action,"quiet":true});
    commit_tools(&store, &mut subject, 1, &[], "先看看。", &[("semantic_wait", start)]).await;
    assert!(!stay_quiet(&mut subject).await?, "an open wait alone keeps thinking");

    // Rounds that only wait are read back as the newest one and a count.
    let plain = serde_json::json!({"action":"continue"});
    for seq in 2..=4 {
        commit_tools(&store, &mut subject, seq, &[], "继续等。", &[("semantic_wait", plain.clone())]).await;
    }
    let seen = message("先放着，晚点再看");
    store.retain_inbox_event(agent, &seen)?;
    let deferred = serde_json::json!({"event_id":seen.event_id,"disposition":"deferred","reason":"晚点"});
    commit_tools(&store, &mut subject, 5, &[seen], "歇一会儿。",
        &[("dispose", deferred), ("semantic_wait", quiet("continue"))]).await;
    let last = store.get_step(&subject.head.branch_id, subject.head.committed_step_id.unwrap())?.unwrap();
    let read = serde_json::to_string(&super::frozen_input(&store, &last)?.payload.messages)?;
    assert_eq!(read.matches("继续等。").count(), 1);
    assert!(read.contains("这里还有 2 轮，你都只写了继续等待"));
    assert!(stay_quiet(&mut subject).await?, "an input it put off is not news");

    let chatter = channel_message_event("napcat", "group", "9001", vec![], "今天好冷");
    store.retain_inbox_event(agent, &chatter)?;
    assert!(!stay_quiet(&mut subject).await?, "a new message is news");
    // It reads the message at once, does nothing with it, and is quiet again
    // without choosing it a second time. The deadline does not move.
    let deadline = subject.semantic_wait.as_ref().unwrap().deadline_at;
    let read_it = |event: &shenko_types::inbox::InboxEvent| serde_json::json!({"event_id":event.event_id,"disposition":"acknowledged"});
    commit_tools(&store, &mut subject, 6, std::slice::from_ref(&chatter), "看过了。", &[("dispose", read_it(&chatter))]).await;
    assert!(stay_quiet(&mut subject).await?, "reading does not undo the quiet");
    assert_eq!(subject.semantic_wait.as_ref().unwrap().deadline_at, deadline);

    // An answer on the web is an action: another thought comes first.
    // It may come in a later round that has only a tool's result.
    let committed = store.get_step(&subject.head.branch_id, subject.head.committed_step_id.unwrap())?.unwrap();
    let next = std::mem::replace(&mut subject.step, committed);
    let mut answer = recorded_decision_output(&store, &subject);
    subject.step = next;
    assert!(crate::own_time::settles(&answer, std::slice::from_ref(&chatter)));
    answer.direct_input_ids = vec![chatter.event_id];
    assert!(!crate::own_time::settles(&answer, &[]));

    // Ending the wait ends the quiet, too.
    let call = message("噗噗在吗");
    store.retain_inbox_event(agent, &call)?;
    assert!(!stay_quiet(&mut subject).await?);
    let end = serde_json::json!({"action":"end","reason":"有人找我"});
    commit_tools(&store, &mut subject, 7, std::slice::from_ref(&call), "在。", &[("dispose", read_it(&call)), ("semantic_wait", end)]).await;
    assert!(subject.quiet.is_none() && subject.quiet_wait.is_none());
    Ok(())
}

fn channel_message_event(
    source: &str, chat_kind: &str, chat_id: &str, mentions: Vec<String>, body: &str,
) -> shenko_types::inbox::InboxEvent {
    use shenko_types::channel::{
        AudienceShape, ChannelActor, ChannelContent, ChannelEnvelope, ChannelReplyTarget,
    };
    let now = chrono::Utc::now();
    let account = "qq:10000";
    let shape = if chat_kind == "private" { AudienceShape::OneToOne } else { AudienceShape::Group };
    let envelope = ChannelEnvelope {
        schema_version: 1,
        provider: "napcat".into(),
        account: account.into(),
        tenant: None,
        transport_identity_domain: "test".into(),
        conversation: Some(chat_id.to_owned()),
        thread: None,
        message_id: EntityId::new().to_string(),
        source_event_revision: None,
        occurred_at: Some(now),
        received_at: now,
        actor: ChannelActor {
            platform_id: "20002".into(),
            display_name: None,
            alias: None,
            person_ref: None,
            role_grant_ref: None,
            group_role: None,
            own_account: Some(false),
        },
        content: ChannelContent {
            text: body.to_owned(),
            segments: Vec::new(),
            mentions,
            reply_to: None,
        },
        reply_target: Some(ChannelReplyTarget {
            kind: chat_kind.to_owned(),
            id: chat_id.to_owned(),
            label: format!("{chat_kind} {chat_id}"),
            account: account.into(),
            tenant: None,
            conversation: Some(chat_id.to_owned()),
            shape: Some(shape),
        }),
        attachments: Vec::new(),
        raw_ref: None,
    };
    shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::to_value(envelope).unwrap(),
        created_at: now,
        source: source.to_owned(),
    }
}

#[tokio::test]
async fn quiet_wake_filter_controls_wakeup_and_never_overrides_deadline() -> anyhow::Result<()> {
    use crate::own_time::stay_quiet;
    use shenko_types::subject::{SemanticWaitStatus, WakeFilter};

    let (_dir, store, agent) = fixture();
    let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(
        shenko_broker::local_provider::LocalModelProvider::new("http://127.0.0.1:1".into(), "quiet-filter".into()), 1)?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle);
    let branch = subject.head.branch_id.clone();

    // 1. Natural-language condition alone without wake_filter: default rule stays intact.
    let start = serde_json::json!({"action":"start","condition":"只被 @我 或网页私聊叫醒","max_wait_secs":60,"quiet":true});
    commit_tools(&store, &mut subject, 1, &[], "先安静。", &[("semantic_wait", start)]).await;
    assert!(subject.quiet.is_some());
    let events = store.session_events_range(EntityId(branch.0), 0, i64::MAX)?;
    let wait_receipt = events.iter().filter(|e| e.event_type == "tool_result")
        .map(|e| serde_json::from_str::<serde_json::Value>(&e.data).unwrap())
        .rev().find(|row| row["tool"] == "semantic_wait").unwrap();
    assert_eq!(wait_receipt["is_error"], false);
    let rule_text = wait_receipt["evidence"]["effective_wakeup_rule"].as_str().unwrap_or_default();
    assert!(rule_text.contains("新的未处理消息") && rule_text.contains("wake_filter") && rule_text.contains("不会自动匹配"), "{rule_text}");
    assert!(stay_quiet(&mut subject).await?);

    let noise1 = channel_message_event("napcat", "group", "9001", vec!["20003".into()], "群友闲聊没叫你");
    store.retain_inbox_event(agent, &noise1)?;
    assert!(!stay_quiet(&mut subject).await?, "without wake_filter any pending message still wakes");

    // 2. Continue with mentions_only wake_filter updates filter without extending deadline.
    let deadline_before = subject.semantic_wait.as_ref().unwrap().deadline_at;
    let dispose_noise1 = serde_json::json!({"event_id":noise1.event_id,"disposition":"ignored"});
    let cont_filter = serde_json::json!({"action":"continue","quiet":true,"wake_filter":{"mentions_only":true}});
    commit_tools(&store, &mut subject, 2, std::slice::from_ref(&noise1), "只想被@叫醒。",
        &[("dispose", dispose_noise1), ("semantic_wait", cont_filter)]).await;
    let wait = subject.semantic_wait.as_ref().unwrap();
    assert_eq!(wait.deadline_at, deadline_before);
    assert!(wait.wake_filter.as_ref().is_some_and(|f| f.mentions_only));
    let events = store.session_events_range(EntityId(branch.0), 0, i64::MAX)?;
    let wait_receipt = events.iter().filter(|e| e.event_type == "tool_result")
        .map(|e| serde_json::from_str::<serde_json::Value>(&e.data).unwrap())
        .rev().find(|row| row["tool"] == "semantic_wait").unwrap();
    assert_eq!(wait_receipt["is_error"], false);
    assert!(wait_receipt["evidence"]["effective_wakeup_rule"].as_str().unwrap_or_default().contains("mentions_only=true"));
    assert!(stay_quiet(&mut subject).await?, "quiet begins");
    let noise2 = channel_message_event("napcat", "group", "9002", Vec::new(), "另一条无关群消息");
    store.retain_inbox_event(agent, &noise2)?;
    assert!(stay_quiet(&mut subject).await?, "ordinary group chatter does not wake mentions_only");

    // Combination filters on Store over the one remaining pending row (noise2).
    let since = chrono::Utc::now() - chrono::Duration::minutes(5);
    let has = |f: &WakeFilter| store.quiet_subject_has_news_with_filter(agent, &branch, 0, since, Some(f)).unwrap();
    assert!(!has(&WakeFilter { include_chat_ids: vec!["9001".into()], ..Default::default() }));
    assert!(has(&WakeFilter { include_chat_ids: vec!["9002".into()], ..Default::default() }));
    assert!(!has(&WakeFilter { exclude_chat_ids: vec!["9002".into()], ..Default::default() }));
    assert!(!has(&WakeFilter { sources: vec!["web_ui".into()], ..Default::default() }));
    assert!(has(&WakeFilter { sources: vec!["napcat".into()], ..Default::default() }));

    // 3. @mention wakes through stay_quiet; continue without wake_filter keeps filter.
    let at_me = channel_message_event("napcat", "group", "9002", vec!["10000".into()], "@噗噗 看一下");
    store.retain_inbox_event(agent, &at_me)?;
    assert!(!stay_quiet(&mut subject).await?, "@self mention wakes mentions_only");
    let dispose_at_me = serde_json::json!({"event_id":at_me.event_id,"disposition":"acknowledged"});
    commit_tools(&store, &mut subject, 3, std::slice::from_ref(&at_me), "继续安静。",
        &[("dispose", dispose_at_me), ("semantic_wait", serde_json::json!({"action":"continue","quiet":true}))]).await;
    assert!(subject.semantic_wait.as_ref().unwrap().wake_filter.as_ref().is_some_and(|f| f.mentions_only),
        "continue without wake_filter preserves the active filter");
    let dm = channel_message_event("napcat", "private", "30001", Vec::new(), "私聊噗噗");
    store.retain_inbox_event(agent, &dm)?;
    assert!(!stay_quiet(&mut subject).await?, "private message wakes mentions_only");

    // 4. Deadline always wakes even when a filter excludes every pending input.
    let dispose_dm = serde_json::json!({"event_id":dm.event_id,"disposition":"ignored"});
    let cont_exclude = serde_json::json!({"action":"continue","quiet":true,"wake_filter":{"exclude_chat_ids":["9002"]}});
    commit_tools(&store, &mut subject, 4, std::slice::from_ref(&dm), "继续安静。",
        &[("dispose", dispose_dm), ("semantic_wait", cont_exclude)]).await;
    assert!(stay_quiet(&mut subject).await?, "noise2 is excluded by exclude_chat_ids");
    let mut expired = subject.semantic_wait.clone().unwrap();
    assert!(matches!(expired.status, SemanticWaitStatus::Active));
    expired.deadline_at = chrono::Utc::now() - chrono::Duration::seconds(1);
    let last_seq = store.session_events_range(EntityId(branch.0), 0, i64::MAX)?.iter().map(|e| e.seq).max().unwrap_or(0);
    subject.semantic_wait = Some(expired.clone());
    subject.quiet = Some(crate::own_time::Quiet::until(&expired, Some(u64::try_from(last_seq).unwrap_or(u64::MAX)), chrono::Utc::now()));
    assert!(!stay_quiet(&mut subject).await?, "max_wait_secs deadline still wakes");
    assert!(subject.quiet.is_none());
    Ok(())
}

#[tokio::test]
async fn tool_error_blocks_same_step_quiet_sleep_and_surfaces_remediation_notice() -> anyhow::Result<()> {
    use crate::own_time::stay_quiet;

    let (_dir, store, agent) = fixture();
    let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(
        shenko_broker::local_provider::LocalModelProvider::new("http://127.0.0.1:1".into(), "toolerr-quiet".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let branch = subject.head.branch_id.clone();

    let incoming = message("帮我记住这个实验编号 EXP-404，记完再休息");
    store.retain_inbox_event(agent, &incoming)?;

    // Step 1: invalid `remember` (rejected as ToolError) alongside `dispose` and
    // `semantic_wait(start, max_wait_secs=600, quiet=true)`.
    let bad_remember = serde_json::json!({"text": "EXP-404", "page": "../invalid-path"});
    let dispose = serde_json::json!({"event_id": incoming.event_id, "disposition": "acknowledged"});
    let quiet_start = serde_json::json!({"action": "start", "condition": "等下一条消息", "max_wait_secs": 600, "quiet": true});
    commit_tools(
        &store,
        &mut subject,
        1,
        std::slice::from_ref(&incoming),
        "已记下，先安静一会儿。",
        &[("remember", bad_remember), ("dispose", dispose), ("semantic_wait", quiet_start)],
    )
    .await;

    // 1. Dispose and semantic_wait committed (respecting 600s cap), but long quiet MUST be blocked.
    assert!(store.event_disposition_commit(agent, incoming.event_id)?.is_some());
    let wait = subject.semantic_wait.as_ref().expect("semantic_wait recorded");
    let original_deadline = wait.deadline_at;
    assert!(
        (original_deadline - wait.started_at).num_seconds() <= 600,
        "semantic_wait deadline must never exceed 600s"
    );
    assert!(subject.quiet.is_none(), "ToolError must block same-step quiet sleep");
    assert!(subject.quiet_wait.is_none(), "failed step must not latch a fresh quiet_wait");
    assert!(subject.last_step_quiet_withheld);
    assert_eq!(subject.consecutive_tool_error_steps, 1);
    assert!(!stay_quiet(&mut subject).await?, "loop must wake immediately on next step");

    // 2. The semantic_wait tool_result receipt must honestly reflect quiet withheld.
    let session_events = store.session_events_range(EntityId(branch.0), 0, i64::MAX)?;
    let wait_receipt = session_events
        .iter()
        .filter(|e| e.event_type == "tool_result")
        .map(|e| serde_json::from_str::<serde_json::Value>(&e.data).unwrap())
        .rev()
        .find(|row| row["tool"] == "semantic_wait")
        .expect("semantic_wait tool_result recorded");
    assert_eq!(wait_receipt["evidence"]["quiet"], serde_json::json!(false), "{wait_receipt}");
    assert_eq!(
        wait_receipt["evidence"]["quiet_withheld_by_tool_error"],
        serde_json::json!(true),
        "{wait_receipt}"
    );
    assert!(
        wait_receipt["evidence"]["effective_wakeup_rule"]
            .as_str()
            .unwrap_or_default()
            .contains("ToolError"),
        "{wait_receipt}"
    );

    // 3. Next step prompt clearly surfaces the rejected tool call so the subject can remediate.
    let prompt_next = super::build_system_prompt(&subject, &[], &[]);
    assert!(prompt_next.contains("[上一轮有工具调用被拒]"), "{prompt_next}");
    assert!(prompt_next.contains("`remember`"), "{prompt_next}");
    assert!(prompt_next.contains("没有进入长静默"), "{prompt_next}");

    // Reopening from durable store also retains the last-step ToolError notice.
    let reopened = state(store.clone(), agent)?.with_broker(handle);
    assert_eq!(reopened.last_step_tool_errors.len(), 1);
    assert_eq!(reopened.last_step_tool_errors[0].tool_name, "remember");

    // 4. Step 2 remedies `remember` cleanly -> ToolError notice and streak clear; deadline stays unchanged.
    let fixed_remember = serde_json::json!({"text": "实验编号 EXP-404", "page": "notes/exp-404"});
    commit_tools(
        &store,
        &mut subject,
        2,
        &[],
        "上一轮 remember 路径不对，现在补记好了。",
        &[("remember", fixed_remember)],
    )
    .await;
    assert!(subject.last_step_tool_errors.is_empty());
    assert!(!subject.last_step_quiet_withheld);
    assert_eq!(subject.consecutive_tool_error_steps, 0);
    assert_eq!(subject.semantic_wait.as_ref().unwrap().deadline_at, original_deadline);
    let prompt_clean = super::build_system_prompt(&subject, &[], &[]);
    assert!(!prompt_clean.contains("[上一轮有工具调用被拒]"), "{prompt_clean}");

    // 5. Step 3 cleanly enters quiet without extending the original deadline.
    let quiet_cont = serde_json::json!({"action": "continue", "quiet": true});
    commit_tools(&store, &mut subject, 3, &[], "补记完了，现在安静等。", &[("semantic_wait", quiet_cont)]).await;
    assert!(subject.quiet.is_some());
    assert_eq!(subject.semantic_wait.as_ref().unwrap().deadline_at, original_deadline);
    assert!(stay_quiet(&mut subject).await?);
    Ok(())
}

#[tokio::test]
async fn consecutive_tool_errors_apply_bounded_backoff_and_avoid_infinite_spin() -> anyhow::Result<()> {
    use std::time::Duration;
    use crate::own_time::stay_quiet;

    let (_dir, store, agent) = fixture();
    let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(
        shenko_broker::local_provider::LocalModelProvider::new("http://127.0.0.1:1".into(), "toolerr-backoff".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle);
    let bad_remember = serde_json::json!({"text": "broken", "page": "../bad"});

    // Step 1 (streak 1): immediate wakeup (no quiet).
    let start = serde_json::json!({
        "action": "start",
        "condition": "等待消息",
        "max_wait_secs": 600,
        "quiet": true,
        "wake_filter": {"mentions_only": true}
    });
    commit_tools(
        &store,
        &mut subject,
        1,
        &[],
        "第 1 次失败。",
        &[("remember", bad_remember.clone()), ("semantic_wait", start)],
    )
    .await;
    let deadline = subject.semantic_wait.as_ref().unwrap().deadline_at;
    assert_eq!(subject.consecutive_tool_error_steps, 1);
    assert!(subject.quiet.is_none());
    assert!(!stay_quiet(&mut subject).await?);

    // Step 2 (streak 2): short bounded backoff (<= 2s), never 600s, and fresh message wakes immediately.
    let cont = serde_json::json!({"action": "continue", "quiet": true});
    commit_tools(
        &store,
        &mut subject,
        2,
        &[],
        "第 2 次失败。",
        &[("remember", bad_remember.clone()), ("semantic_wait", cont.clone())],
    )
    .await;
    assert_eq!(subject.consecutive_tool_error_steps, 2);
    let q2 = subject.quiet.as_ref().expect("streak 2 applies short bounded backoff");
    assert!(q2.at_most <= Duration::from_secs(2), "expected <= 2s backoff, got {:?}", q2.at_most);
    assert_eq!(subject.semantic_wait.as_ref().unwrap().deadline_at, deadline);

    // Even with mentions_only wake_filter, any new message wakes the short backoff immediately.
    let chatter = channel_message_event("napcat", "group", "9009", Vec::new(), "新消息打断退避");
    store.retain_inbox_event(agent, &chatter)?;
    assert!(!stay_quiet(&mut subject).await?, "new input must wake ToolError backoff immediately");
    let dispose_chatter = serde_json::json!({"event_id": chatter.event_id, "disposition": "acknowledged"});

    // Step 3 (streak 3): short bounded backoff (<= 5s), still never 600s.
    commit_tools(
        &store,
        &mut subject,
        3,
        std::slice::from_ref(&chatter),
        "第 3 次失败。",
        &[
            ("remember", bad_remember.clone()),
            ("dispose", dispose_chatter),
            ("semantic_wait", cont.clone()),
        ],
    )
    .await;
    assert_eq!(subject.consecutive_tool_error_steps, 3);
    let q3 = subject.quiet.as_ref().expect("streak 3 applies 5s bounded backoff");
    assert!(q3.at_most <= Duration::from_secs(5), "expected <= 5s backoff, got {:?}", q3.at_most);
    assert_eq!(subject.semantic_wait.as_ref().unwrap().deadline_at, deadline);

    // Step 4 (streak 4): quiet-block cap exhausted -> falls back to bounded quiet up to original deadline.
    commit_tools(
        &store,
        &mut subject,
        4,
        &[],
        "第 4 次失败。",
        &[("remember", bad_remember), ("semantic_wait", cont)],
    )
    .await;
    assert_eq!(subject.consecutive_tool_error_steps, 4);
    assert!(!subject.last_step_quiet_withheld);
    let q4 = subject.quiet.as_ref().expect("streak 4 allows bounded quiet to stop infinite spin");
    assert!(q4.at_most > Duration::from_secs(30) && q4.at_most <= Duration::from_secs(600), "got {:?}", q4.at_most);
    assert_eq!(subject.semantic_wait.as_ref().unwrap().deadline_at, deadline);
    assert!(stay_quiet(&mut subject).await?);
    Ok(())
}

#[tokio::test]
async fn dispose_reason_optional_and_batch_commit_with_honest_receipts() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(
        shenko_broker::local_provider::LocalModelProvider::new("http://127.0.0.1:1".into(), "dispose-batch".into()), 1)?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle);
    let m1 = message("第一条群闲聊");
    let m2 = message("第二条群闲聊");
    store.retain_inbox_event(agent, &m1)?;
    store.retain_inbox_event(agent, &m2)?;

    let batch = serde_json::json!({"event_ids":[m1.event_id, m2.event_id], "disposition":"ignored"});
    commit_tools(&store, &mut subject, 1, &[m1.clone(), m2.clone()], "", &[("dispose", batch)]).await;
    assert!(store.event_disposition_commit(agent, m1.event_id)?.is_some());
    assert!(store.event_disposition_commit(agent, m2.event_id)?.is_some());
    let events = store.session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)?;
    let batch_receipt = events.iter().filter(|e| e.event_type == "tool_result")
        .map(|e| serde_json::from_str::<serde_json::Value>(&e.data).unwrap())
        .rev().find(|row| row["tool"] == "dispose").unwrap();
    assert_eq!(batch_receipt["is_error"], false, "{batch_receipt}");
    assert_eq!(batch_receipt["evidence"]["disposed_count"], 2);
    let rows = batch_receipt["evidence"]["dispositions"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(row["reason"], "no action needed");
    }

    // Single event_id path without reason for a non-acknowledged disposition.
    let m4 = message("第三条单独处置");
    store.retain_inbox_event(agent, &m4)?;
    let single = serde_json::json!({"event_id":m4.event_id, "disposition":"deferred"});
    commit_tools(&store, &mut subject, 2, std::slice::from_ref(&m4), "", &[("dispose", single)]).await;
    let events = store.session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)?;
    let single_receipt = events.iter().filter(|e| e.event_type == "tool_result")
        .map(|e| serde_json::from_str::<serde_json::Value>(&e.data).unwrap())
        .rev().find(|row| row["tool"] == "dispose").unwrap();
    assert_eq!(single_receipt["is_error"], false);
    assert_eq!(single_receipt["evidence"]["disposition"]["reason"], "no action needed");

    // Boundary inputs never panic or block S1: malformed targets become typed tool errors.
    let empty_ids = serde_json::json!({"event_ids":[], "disposition":"ignored"});
    let nil_id = serde_json::json!({"event_id":EntityId::nil(), "disposition":"ignored"});
    commit_tools(&store, &mut subject, 3, &[], "", &[("dispose", empty_ids), ("dispose", nil_id)]).await;
    assert_eq!(subject.head.committed_step_no, 3);
    let events = store.session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)?;
    let rejected: Vec<_> = events.iter().filter(|e| e.event_type == "tool_result")
        .map(|e| serde_json::from_str::<serde_json::Value>(&e.data).unwrap())
        .filter(|row| row["tool"] == "dispose" && row["is_error"] == true).collect();
    assert_eq!(rejected.len(), 2);
    Ok(())
}

/// B03: a finite child whose handler waits is driven by a bounded managed
/// execution, not by the dispatcher pass. One short child must still project
/// its T2/result while a sibling holds an execution. The fixture seals real
/// T1/E1 records; nothing fakes a terminal outcome.
struct GatedHandler {
    store: Arc<Store>,
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    /// When set, `reconcile` signals `started` and parks on `release` before
    /// answering — a slow original-provider query, not a handler failure.
    hold_reconcile: bool,
}

impl GatedHandler {
    fn seal(&self, value: &serde_json::Value, schema: &str) -> shenko_types::object::ObjectRef {
        self.store
            .cas
            .seal_object(
                &serde_json::to_vec(value).unwrap(),
                "application/json",
                "gated-fixture",
                schema,
                1,
            )
            .unwrap()
            .object
    }

    fn fixed_operation(
        &self,
        invocation: &shenko_kernel::task::NativeTaskInvocation,
    ) -> (
        shenko_types::operation::OperationRecord,
        shenko_types::operation::AttemptRecord,
    ) {
        use shenko_types::{commit::CommitRef, ids::LedgerSeq, object::*, operation::*};
        let input_ref = self.seal(
            &serde_json::json!({"input":invocation.input}),
            "frozen-input",
        );
        let bindings = ResourceBindings {
            provider: "fixture.gated.v1".into(),
            account_identity: String::new(),
            runtime_node: invocation.task_invocation.node_id.to_string(),
            mount_generation: 0,
            capability_level: "no_declared_external_effects".into(),
            extra: serde_json::json!({"fixture":true}),
        };
        let resource = self.seal(&serde_json::to_value(bindings).unwrap(), "bindings");
        let acceptance = self.seal(&serde_json::json!("fixture resolves"), "acceptance");
        let retry = self.seal(&serde_json::json!("no automatic replay"), "retry");
        let version = VersionRef {
            artifact: ArtifactRef {
                digest: shenko_types::object::Digest::blake3(b"fixture.gated/v1"),
                locator: "builtin:fixture-gated-v1".into(),
            },
            symbol: "fixture.gated.execute".into(),
            schema: SchemaRef {
                name: "gated-observation-v1".into(),
                major: 1,
                digest: shenko_types::object::Digest::blake3(b"fixture.gated/v1"),
            },
        };
        let zero = CommitRef::new(EntityId::nil(), LedgerSeq::ZERO);
        let operation = OperationRecord {
            record_schema_version: 1,
            operation_id: invocation.operation_id,
            record_revision: RecordRevision(0),
            task_id: invocation.task_invocation.task_id,
            logical_key: "native-handler".into(),
            operation_name: "fixture.gated.v1".into(),
            input_schema_version: 1,
            output_schema_version: 1,
            final_input_ref: input_ref.clone(),
            input_digest: input_ref.digest.clone(),
            contract_ref: OperationContractRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_types::object::Digest::blake3(b"fixture.gated/v1"),
                contract_digest: shenko_types::object::Digest::blake3(b"fixture.gated/v1"),
                receipt_reader_ref: version.clone(),
            },
            resource_bindings_ref: resource,
            authority_ref: invocation.authority.clone(),
            acceptance_predicate_ref: acceptance,
            retry_contract_ref: retry,
            checkpoint_scope_ref: None,
            state: OperationState::InFlight,
            outcome: None,
            outcome_conflict: false,
            effect_status: EffectStatus::Unknown,
            retry_of: None,
            compensates: None,
            possible_duplicate_of: vec![],
            prepared_commit: zero,
            evidence_through: None,
        };
        let attempt = AttemptRecord {
            record_schema_version: 1,
            attempt_id: EntityId::new(),
            operation_id: invocation.operation_id,
            attempt_no: 1,
            invocation_id: invocation.task_invocation.invocation_id,
            worker_id: invocation.task_invocation.worker_id,
            node_id: invocation.task_invocation.node_id,
            epoch: invocation.task_invocation.epoch,
            implementation_ref: version,
            dispatch_stage: AttemptDispatchStage::Armed,
            armed_commit: zero,
            provider_handle: None,
            provider_idempotency: None,
            transport_ref: None,
            started_at: None,
            last_observed_at: None,
            final_receipt_id: None,
        };
        (operation, attempt)
    }
}

impl GatedHandler {
    fn plugin_id() -> EntityId {
        "0b8f2f2e-5b6b-4d5c-9a1e-1f2a3b4c5d6e"
            .parse()
            .expect("fixture plugin UUID")
    }
}

#[async_trait::async_trait]
impl shenko_kernel::task::NativeTaskHandler for GatedHandler {
    fn joins_execution_on_cancel(&self) -> bool {
        true
    }

    fn descriptor(&self) -> anyhow::Result<shenko_kernel::task::NativeTaskDescriptor> {
        Ok(shenko_kernel::task::NativeTaskDescriptor {
            kind: "cognition.unit.read".into(),
            definition_version: 1,
            implementation_ref: shenko_types::task::ImplementationRef {
                plugin_id: Self::plugin_id(),
                artifact_digest: shenko_types::object::Digest::blake3(b"fixture.gated/v1"),
                registry_revision: 0,
            },
            role_revision: "native-child/1".into(),
            authority_refs: vec!["fixture.gated.no_effects/v1".into()],
            prompt_section: Some("Wait at the gated execution boundary.".into()),
        })
    }

    async fn execute(
        &self,
        invocation: shenko_kernel::task::NativeTaskInvocation,
    ) -> anyhow::Result<OperationRecord> {
        use shenko_types::{evidence::*, operation::*};
        let hold = invocation
            .input
            .get("hold")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        let (mut operation, mut attempt) = self.fixed_operation(&invocation);
        if let Some(existing) = self.store.arm_external_operation(
            &invocation.task_invocation,
            &mut operation,
            &mut attempt,
        )? {
            return Ok(existing);
        }
        // `unresolved` children arm their operation but never produce
        // conclusive evidence: each managed execution ends parked reconciling
        // and the next reconcile observes the same in-flight record. This is
        // the shipped HostPrintfHandler behaviour for already-Reconciling
        // operations, not a synthetic failure.
        if invocation
            .input
            .get("unresolved")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(operation);
        }
        if hold {
            if let Some(marker) = invocation
                .input
                .get("blocking_stop_marker")
                .and_then(serde_json::Value::as_str)
            {
                let marker = std::path::PathBuf::from(marker);
                let started = self.started.clone();
                let cancellation = invocation.cancellation.clone();
                tokio::task::spawn_blocking(move || -> anyhow::Result<()> {
                    started.notify_one();
                    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                    while !cancellation.is_cancelled() && std::time::Instant::now() < deadline {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    anyhow::ensure!(
                        cancellation.is_cancelled(),
                        "real worker never received cancellation"
                    );
                    // An actual worker may need cleanup after its stop signal.
                    std::thread::sleep(std::time::Duration::from_millis(50));
                    std::fs::write(marker, b"worker joined")?;
                    Ok(())
                })
                .await??;
                return Ok(operation);
            }
            self.started.notify_one();
            tokio::select! {
                _ = self.release.notified() => {}
                _ = invocation.cancellation.cancelled(), if invocation.input["ignore_cancel"] != true => return Ok(operation),
            }
        }
        let raw = self.seal(
            &serde_json::json!({"operation_id":invocation.operation_id,"resolved":!hold}),
            "gated-observation",
        );
        let normalized = self.seal(&serde_json::json!({"outcome":"ok"}), "gated-result");
        let evidence = EvidenceReceipt {
            record_schema_version: 1,
            receipt_id: EntityId::new(),
            operation_id: Some(invocation.operation_id),
            attempt_id: Some(attempt.attempt_id),
            source_id: "fixture.gated.v1".into(),
            source_instance_id: invocation.task_invocation.node_id.to_string(),
            source_event_key: None,
            producer_epoch: Some(invocation.task_invocation.epoch.0),
            producer_schema_version: Some("1".into()),
            raw_ref: raw,
            decoder_ref: Some(operation.contract_ref.receipt_reader_ref.clone()),
            decode_status: DecodeStatus::Decoded,
            observation_level: Some(ObservationLevel::PostconditionVerified),
            normalized_ref: Some(normalized),
            observed_at: Some(chrono::Utc::now()),
            received_commit: operation.prepared_commit,
        };
        self.store.record_external_evidence(
            invocation.operation_id,
            attempt.attempt_id,
            evidence,
            Some(OperationOutcome::Succeeded),
            EffectStatus::None,
        )
    }

    async fn reconcile(
        &self,
        task: &TaskRecord,
        operation_id: EntityId,
    ) -> anyhow::Result<OperationRecord> {
        if self.hold_reconcile {
            self.started.notify_one();
            self.release.notified().await;
        }
        let operation = self.store.external_operation(operation_id)?;
        anyhow::ensure!(
            operation.task_id == task.task_id && operation.operation_name == "fixture.gated.v1",
            "original_operation_contract_mismatch"
        );
        Ok(operation)
    }
}

#[tokio::test]
async fn dispatcher_reconciles_superseded_native_completion_without_replaying_e1() -> anyhow::Result<()> {
    race_native_park(ParkRace::Head).await
}

#[tokio::test]
async fn dispatcher_cannot_park_a_changed_claim_after_head_progress() -> anyhow::Result<()> {
    race_native_park(ParkRace::Claim).await
}

#[tokio::test]
async fn dispatcher_replans_native_park_after_ancestor_consumption() -> anyhow::Result<()> {
    race_native_park(ParkRace::Ancestor).await
}

#[tokio::test]
async fn dispatcher_reports_unconfirmed_native_park_when_replanning_is_exhausted() -> anyhow::Result<()> {
    race_native_park(ParkRace::Exhausted).await
}

#[tokio::test]
async fn dispatcher_reconciles_local_completion_after_frozen_ancestor_moves() -> anyhow::Result<()> {
    race_native_park(ParkRace::LocalCompletion).await
}

#[derive(Clone, Copy, PartialEq)]
enum ParkRace { Head, Claim, Ancestor, Exhausted, LocalCompletion }

impl ParkRace {
    fn at_ordering(self) -> bool { matches!(self, Self::Ancestor | Self::Exhausted | Self::LocalCompletion) }
}

async fn race_native_park(race: ParkRace) -> anyhow::Result<()> {
    use shenko_types::authority::*;
    use tokio_util::sync::CancellationToken;

    struct RacingAuthority {
        stamp: CommitAuthorityStamp,
        completions: parking_lot::Mutex<Vec<CommitAdmission>>,
        displaced_claim: std::sync::atomic::AtomicBool,
        parking: tokio::sync::Notify,
        advanced: parking_lot::Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        settlement_parks: parking_lot::Mutex<Vec<CommitAdmission>>,
        task: EntityId,
        race: ParkRace,
    }
    impl RacingAuthority {
        fn interleave(&self) -> Result<(), ShenkoError> {
            let advanced = self.advanced.lock().take();
            if let Some(advanced) = advanced {
                self.parking.notify_one();
                advanced.recv_timeout(std::time::Duration::from_secs(5))
                    .map_err(|error| ShenkoError::other(error.to_string()))?;
            }
            Ok(())
        }
    }
    struct Guard(CommitAuthorityStamp);
    impl CommitAuthorityGuard for Guard {
        fn stamp(&self) -> Option<&CommitAuthorityStamp> { Some(&self.0) }
    }
    impl CommitAuthorityProvider for RacingAuthority {
        fn source_id(&self) -> &str { &self.stamp.source_id }
        fn prepare(&self, admission: &CommitAdmission) -> Result<Option<CommitAuthorityGrant>, ShenkoError> {
            let mut completions = self.completions.lock();
            if completions.len() == 2 && admission.conflict_key.starts_with(&format!("task/{}/park/", self.task)) {
                drop(completions);
                let first = {
                    let mut parks = self.settlement_parks.lock();
                    parks.push(admission.clone());
                    parks.len() == 1
                };
                // 已封存的 park 在排序时遇到祖先修订被消费。放行真实的祖先写入。
                if self.race == ParkRace::Exhausted || (self.race == ParkRace::Ancestor && first) {
                    self.interleave()?;
                    return Err(admission_superseded("park ancestor revision was consumed"));
                }
                return Ok(None);
            }
            // 执行线程留下已有 E1 的任务。同步恢复时，先让普通 claim 失效，
            // 再让已封存的 T2 失效，最后一次结算才能成功。
            if admission.conflict_key.contains("/claim/") && !completions.is_empty()
                && !self.displaced_claim.swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                return Err(admission_superseded("settlement claim lost its predecessor"));
            }
            if admission.conflict_key.contains("/complete/") {
                completions.push(admission.clone());
                if completions.len() == 2 && self.race == ParkRace::LocalCompletion {
                    // 隔离分支仅在 Store 事务中排序。放行父任务写入，再返回无 grant 的许可。
                    drop(completions);
                    self.interleave()?;
                    return Ok(None);
                }
                if completions.len() <= 2 {
                    return Err(admission_superseded("ancestor revision was consumed"));
                }
            }
            Ok(None)
        }
        fn acquire(&self, _: Option<&CommitAuthorityGrant>) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
            // 同步 T2 失效后，park 已读取任务位置，尚未捕获前驱快照。
            // 只在这一次放行并发 S1，不能在等待时持有夹具的锁。
            if !self.race.at_ordering() && self.completions.lock().len() == 2 {
                self.interleave()?;
            }
            Ok(Box::new(Guard(self.stamp.clone())))
        }
    }

    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let service = Arc::new(crate::NativeChildService::new(store.clone(), subject.head.software_generation.clone()));
    service.install(Arc::new(GatedHandler { store: store.clone(), started: Default::default(),
        release: Default::default(), hold_reconcile: false }))?;
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    commit_output(&store, &mut subject, 1, &[], "[delegate:cognition.unit.read:1] {}\n委派。").await;
    let mut child = store.native_task_candidates_after(None, 1)?[0].1.clone();
    let task = child.task_id;
    let mut parent = if race.at_ordering() {
        let mut parent = child.clone();
        parent.task_id = EntityId::new();
        parent.memos.clear();
        child.owner = TaskOwner::Task { id: parent.task_id };
        child.record_revision = child.record_revision.next();
        let mut batch = shenko_types::store::WriteBatch::new();
        batch.task_upserts.extend([parent.clone(), child]);
        store.ledger.commit(batch)?;
        Some(parent)
    } else { None };
    let head = store.load_subject(agent)?.0;
    let (advanced, wait) = std::sync::mpsc::channel();
    let source = Arc::new(RacingAuthority {
        stamp: CommitAuthorityStamp {
            source_id: "completion race".into(), holder_id: EntityId::new(), subject_id: agent,
            branch_id: head.branch_id.clone(), revision: shenko_types::object::Digest::blake3(b"race"),
        },
        completions: Default::default(), displaced_claim: Default::default(),
        parking: Default::default(), advanced: parking_lot::Mutex::new(Some(wait)),
        settlement_parks: Default::default(), task, race,
    });
    store.attach_commit_authority(source.clone())?;
    store.activate_runtime_authority(&head)?;
    store.start_subject_dispatcher()?;
    if let Some(parent) = &mut parent {
        assert!(store.park_native_task(parent.task_id, parent.record_revision, "definition_unavailable", "parent", false)?);
        *parent = store.external_task(parent.task_id)?;
    }
    let cancel = CancellationToken::new();
    let dispatcher = crate::dispatch::run_committed_dispatcher(store.clone(), service, agent,
        None, CancellationToken::new(), cancel.clone(), || true);
    let mut original_park = String::new();
    let observe = async {
        source.parking.notified().await;
        (subject.head, subject.step) = store.load_subject(agent)?;
        let claim = store.external_task(task)?;
        assert!(claim.is_running());
        if let Some(parent) = &parent {
            assert!(store.park_native_task(parent.task_id, parent.record_revision, "reconciling", "ancestor moved", false)?);
        } else {
            commit_output(&store, &mut subject, 2, &[], "继续。").await;
        }
        assert_eq!(store.external_task(task)?.record_revision, claim.record_revision);
        original_park = format!("task/{task}/park/{}", claim.record_revision.0);
        if race == ParkRace::Claim {
            assert!(store.request_native_generation_yield(task, EntityId::new(), "concurrent yield")?);
        }
        advanced.send(())?;
        loop {
            if let Some(result) = store.native_task_result(task)? {
                cancel.cancel();
                return anyhow::Ok(result);
            }
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
        }
    };
    let outcome = tokio::time::timeout(std::time::Duration::from_secs(12), async {
        tokio::try_join!(dispatcher, observe)
    }).await?;
    let parks = source.settlement_parks.lock();
    assert!(parks.iter().all(|park| park.conflict_key == original_park));
    if matches!(race, ParkRace::Claim | ParkRace::Exhausted) {
        let error = outcome.unwrap_err();
        assert!(error.is::<crate::child::NativeClaimNeedsRecovery>(), "{error:#}");
        if race == ParkRace::Exhausted {
            assert_eq!(parks.len(), 4);
            assert!(error.downcast_ref().is_some_and(shenko_store::authority::is_superseded_plan));
            let operation = source.completions.lock()[0].operation_id.context("original operation")?;
            assert_eq!(store.external_operation_attempts(operation)?.len(), 1);
            assert_eq!(store.external_operation_evidence(operation)?.len(), 1);
        } else {
            assert!(parks.is_empty());
        }
        assert!(store.external_task(task)?.is_running());
        assert!(store.native_task_result(task)?.is_none());
        return Ok(());
    }
    let ((), result) = outcome?;
    if race == ParkRace::LocalCompletion {
        let parent = parent.as_ref().unwrap();
        let completions = source.completions.lock();
        assert!(!store.control_admission_applied_here(&completions[1])?);
        assert!(completions[1].required_unconsumed.contains(&format!("task/{}/revision/{}", parent.task_id, parent.record_revision.0)));
        assert_eq!(parks.len(), 1);
        assert!(parks[0].required_unconsumed.contains(&format!("task/{}/revision/{}", parent.task_id, parent.record_revision.next().0)));
        assert!(store.recent_runtime_errors(agent, 10)?.iter().all(|e| e.kind.as_deref() != Some("native_dispatcher")));
    } else if let Some(parent) = &parent {
        assert_eq!(parks.len(), 2);
        assert_eq!(parks[0].action_id, parks[1].action_id);
        for (park, revision) in parks.iter().zip([parent.record_revision, parent.record_revision.next()]) {
            assert!(park.required_unconsumed.contains(&format!("task/{}/revision/{}", parent.task_id, revision.0)));
        }
    } else {
        assert_eq!(parks.len(), 1);
    }
    assert!(source.displaced_claim.load(std::sync::atomic::Ordering::SeqCst));
    let completions = source.completions.lock();
    assert_eq!(completions.len(), 3);
    assert_ne!(completions[1].action_id, completions[2].action_id);
    assert_eq!(completions[0].operation_id, Some(result.operation_id));
    let attempts = store.external_operation_attempts(result.operation_id)?;
    assert_eq!(attempts.len(), 1);
    assert_eq!(completions[0].attempt_id, Some(attempts[0].attempt_id));
    let receipts = store.external_operation_evidence(result.operation_id)?;
    assert_eq!(receipts.len(), 1);
    assert_eq!(receipts[0].receipt_id, result.receipt_id);
    if race == ParkRace::LocalCompletion {
        assert_eq!(completions[1].attempt_id, completions[2].attempt_id);
        assert_eq!(completions[1].operation_id, Some(result.operation_id));
        drop(completions);
        drop(parks);
        let reopened = Store::open(dir.join("store.db"), dir.join("cas"))?;
        reopened.attach_commit_authority(source.clone())?;
        let recovery = reopened.resume_prepared_step_commits(agent, || Ok(()))?;
        assert_eq!(recovery.applied, 0);
        assert!(recovery.unresolved.is_empty());
        assert_eq!(reopened.external_operation_attempts(result.operation_id)?.len(), 1);
        assert_eq!(reopened.native_task_result(task)?.unwrap().receipt_id, result.receipt_id);
    }
    Ok(())
}

fn attach_local_test_authority(store: &Store, agent: EntityId) -> anyhow::Result<()> {
    use shenko_types::authority::*;
    struct Local(CommitAuthorityStamp);
    struct Guard(CommitAuthorityStamp);
    impl CommitAuthorityGuard for Guard {
        fn stamp(&self) -> Option<&CommitAuthorityStamp> { Some(&self.0) }
    }
    impl CommitAuthorityProvider for Local {
        fn source_id(&self) -> &str { &self.0.source_id }
        fn prepare(&self, _: &CommitAdmission) -> Result<Option<CommitAuthorityGrant>, ShenkoError> { Ok(None) }
        fn acquire(&self, _: Option<&CommitAuthorityGrant>) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
            Ok(Box::new(Guard(self.0.clone())))
        }
    }
    let head = store.load_subject(agent)?.0;
    store.attach_commit_authority(Arc::new(Local(CommitAuthorityStamp { source_id: "local".into(),
        holder_id: EntityId::new(), subject_id: agent, branch_id: head.branch_id.clone(),
        revision: shenko_types::object::Digest::blake3(b"local") })))?;
    store.activate_runtime_authority(&head)?;
    Ok(())
}

#[tokio::test]
async fn inline_deadline_returns_before_uncooperative_join_and_keeps_late_evidence() -> anyhow::Result<()> {
    use shenko_kernel::task::ChildToolCall;
    use shenko_types::operation::{AuthorityRef, EffectStatus, OperationOutcome};
    use std::time::Duration;
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let generation = subject.head.software_generation.clone();
    let service = Arc::new(crate::NativeChildService::new(store.clone(), generation).with_tool_timeout(Duration::from_millis(200)));
    let handler = Arc::new(GatedHandler { store: store.clone(), started: Default::default(),
        release: Default::default(), hold_reconcile: false });
    service.install(handler.clone())?;
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    commit_output(&store, &mut subject, 1, &[], "[delegate:cognition.unit.read:1] {\"hold\":true}\n委派。").await;
    attach_local_test_authority(&store, agent)?;
    store.start_subject_dispatcher()?;
    service.run_once().await?;
    tokio::time::timeout(Duration::from_secs(5), handler.started.notified()).await?;
    let parent = store.native_task_candidates_after(None, 1)?[0].1.clone();
    let call = ChildToolCall { call_id: "lost".into(), task_id: EntityId::new(),
        kind: parent.kind.clone(), definition_version: 1, input: serde_json::json!({"hold":true,"ignore_cancel":true}) };
    let authority = AuthorityRef { delegation_id: parent.task_id,
        delegation_revision: shenko_types::ids::RecordRevision(parent.task_revision.0),
        decision_ref: parent.created_by_step_id.unwrap() };
    let answer = tokio::time::timeout(Duration::from_secs(5), service.call_tool(&call, &parent, &authority)).await??;
    assert_eq!(answer.outcome, "unknown");
    let result = store.native_task_result(call.task_id)?.unwrap();
    assert_eq!(result.outcome, TaskOutcome::Interrupted);
    assert_eq!(answer.evidence_ref, Some(result.evidence_ref.clone()));
    let op = result.operation_id;
    assert_eq!(store.external_operation(op)?.effect_status, EffectStatus::Unknown);
    handler.release.notify_waiters();
    tokio::time::timeout(Duration::from_secs(5), service.close_and_join(0)).await?;
    let resolved = store.external_operation(op)?;
    assert_eq!(resolved.outcome, Some(OperationOutcome::Succeeded));
    assert!(!resolved.outcome_conflict);
    assert_eq!(store.external_operation_evidence(op)?.len(), 2);
    assert_eq!(store.native_task_result(call.task_id)?.unwrap(), result);
    Ok(())
}

#[tokio::test]
async fn completing_child_survives_lost_tool_callback_and_restart() -> anyhow::Result<()> {
    use shenko_kernel::task::ChildToolCall;
    use shenko_types::operation::{AuthorityRef, EffectStatus, OperationState};
    use std::time::Duration;
    for restart in [false, true] {
        let (dir, store, agent) = fixture();
        let mut subject = state(store.clone(), agent)?;
        let generation = subject.head.software_generation.clone();
        let service = Arc::new(crate::NativeChildService::new(store.clone(), generation.clone()).with_tool_timeout(Duration::from_secs(1)));
        let handler = Arc::new(GatedHandler { store: store.clone(), started: Default::default(),
            release: Default::default(), hold_reconcile: false });
        service.install(handler.clone())?;
        let publication = subject.plugin_context.provide(service.clone()).unwrap();
        commit_output(&store, &mut subject, 1, &[], "[delegate:cognition.unit.read:1] {\"hold\":true}\n委派。").await;
        attach_local_test_authority(&store, agent)?;
        store.start_subject_dispatcher()?;
        service.run_once().await?;
        tokio::time::timeout(Duration::from_secs(5), handler.started.notified()).await?;
        let parent = store.native_task_candidates_after(None, 1)?[0].1.clone();
        let call = ChildToolCall { call_id: "lost".into(), task_id: EntityId::new(),
            kind: parent.kind.clone(), definition_version: 1, input: serde_json::json!({"hold":true}) };
        let authority = AuthorityRef { delegation_id: parent.task_id,
            delegation_revision: shenko_types::ids::RecordRevision(parent.task_revision.0),
            decision_ref: parent.created_by_step_id.unwrap() };
        // 只丢掉已武装的工具 future，父任务仍正常提交自己的 E1。
        tokio::select! {
            _result = service.call_tool(&call, &parent, &authority) => panic!("{_result:?}"),
            _ready = tokio::time::timeout(Duration::from_secs(5), handler.started.notified()) => _ready?,
        }
        let op = store.external_task_operations(call.task_id, "fixture.gated.v1")?[0].operation_id;
        handler.release.notify_one();
        let sealed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let TaskState::Completing { outcome_ref } = store.external_task(parent.task_id)?.state {
                    break anyhow::Ok(outcome_ref);
                }
                tokio::task::yield_now().await;
            }
        }).await??;
        for _ in 0..3 { service.run_once().await?; }
        assert!(store.external_task(call.task_id)?.is_running());
        assert!(store.native_task_result(parent.task_id)?.is_none());
        let branch = EntityId(subject.head.branch_id.0);
        let snapshot = store.inspect_tasks(agent, branch, Some(parent.task_id), None, 1, None)?;
        let row = &snapshot["tasks"][0];
        assert_eq!(row["delivery"], "结果已封存待交付");
        assert!(row["sealed_secs"].is_number());
        assert_eq!(row["children"][0]["task_id"], call.task_id.to_string());
        assert_eq!(row["children"][0]["blocking"], true);
        let active = store.active_background_tasks(agent, 8, 64)?;
        let text = crate::inflight_tasks_text(chrono::Utc::now(), &active, false).unwrap();
        assert!(text.contains("结果已准备好、正待交回") && text.contains(&format!("等待子任务 task_id={}", call.task_id)));
        drop((publication, handler, subject));
        let (store, service) = if restart {
            service.close_and_join(0).await;
            drop((service, store));
            let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
            attach_local_test_authority(&reopened, agent)?;
            reopened.start_subject_dispatcher()?;
            let next = Arc::new(crate::NativeChildService::new(reopened.clone(), generation).with_tool_timeout(Duration::from_secs(1)));
            next.recover()?;
            (reopened, next)
        } else { (store, service) };
        tokio::time::sleep(Duration::from_millis(1100)).await;
        for _ in 0..4 { service.run_once().await?; }
        let child = store.external_task(call.task_id)?;
        let owner = store.external_task(parent.task_id)?;
        assert!(child.is_terminal() && owner.is_terminal(),
            "restart={restart} child={:?} parent={:?} task_result={:?}", child.state, owner.state, store.native_task_result(parent.task_id)?);
        let result = store.native_task_result(parent.task_id)?.unwrap();
        assert_eq!(result.evidence_ref, sealed);
        assert_eq!(result.outcome, TaskOutcome::Succeeded);
        assert_eq!(store.native_task_result(call.task_id)?.unwrap().outcome, TaskOutcome::Interrupted);
        let original = store.external_operation(op)?;
        assert_eq!(original.state, OperationState::Reconciling);
        assert_eq!(original.effect_status, EffectStatus::Unknown);
        assert_eq!(original.outcome, None);
        assert_eq!(store.external_operation_attempts(op)?.len(), 1);
        let receipts = store.external_operation_evidence(op)?;
        assert_eq!(receipts.len(), 1);
        let ended = store.inspect_tasks(agent, branch, Some(parent.task_id), Some("terminal"), 1, None)?;
        assert_eq!(ended["tasks"][0]["outcome"], "succeeded");
        assert_eq!(ended["tasks"][0]["children"][0]["blocking"], false);
        assert_eq!(store.reconciliation_cases_for_operation(op)?.len(), 1);
        // 迟到的真实观察仍可追加，但不能改写已经送达的任务回执。
        let late = store.cas.seal_object(br#"{"status":"failed"}"#, "application/json", "gated-fixture", "late", 1)?.object;
        let observation = shenko_types::evidence::EvidenceReceipt {
            receipt_id: EntityId::new(), raw_ref: late.clone(), normalized_ref: Some(late),
            source_id: "fixture.gated.v1".into(), source_event_key: None,
            observed_at: Some(chrono::Utc::now()), ..receipts[0].clone()
        };
        let resolved = store.record_external_evidence(op, observation.attempt_id.unwrap(), observation,
            Some(shenko_types::operation::OperationOutcome::Failed), EffectStatus::None)?;
        assert_eq!(resolved.state, OperationState::Resolved);
        assert_eq!(resolved.outcome, Some(shenko_types::operation::OperationOutcome::Failed));
        assert!(!resolved.outcome_conflict);
        let cases = store.reconciliation_cases_for_operation(op)?;
        assert_eq!(cases[0].state, shenko_types::evidence::ReconciliationState::Resolved);
        assert!(cases[0].evidence_refs.contains(&receipts[0].receipt_id));
        assert_eq!(store.external_operation_evidence(op)?.len(), 2);
        assert_eq!(store.native_task_result(call.task_id)?.unwrap().receipt_id, receipts[0].receipt_id);
        assert_eq!(store.native_task_result(parent.task_id)?.unwrap(), result);
        service.close_and_join(0).await;
    }
    Ok(())
}

#[tokio::test]
async fn model_gate_settles_only_the_finished_native_claim() -> anyhow::Result<()> {
    use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
    use shenko_types::authority::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    struct Gate(CommitAuthorityStamp, AtomicBool);
    struct Guard(CommitAuthorityStamp);
    impl CommitAuthorityGuard for Guard {
        fn stamp(&self) -> Option<&CommitAuthorityStamp> { Some(&self.0) }
    }
    impl CommitAuthorityProvider for Gate {
        fn source_id(&self) -> &str { &self.0.source_id }
        fn prepare(&self, _: &CommitAdmission) -> Result<Option<CommitAuthorityGrant>, ShenkoError> { Ok(None) }
        fn acquire(&self, _: Option<&CommitAuthorityGrant>) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
            if self.1.load(Ordering::Acquire) { return Err(model_evidence_fenced("model expired")) }
            Ok(Box::new(Guard(self.0.clone())))
        }
    }
    struct Counted(GatedHandler, AtomicUsize);
    #[async_trait::async_trait]
    impl NativeTaskHandler for Counted {
        fn descriptor(&self) -> anyhow::Result<NativeTaskDescriptor> { self.0.descriptor() }
        async fn execute(&self, invocation: NativeTaskInvocation) -> anyhow::Result<OperationRecord> {
            self.1.fetch_add(1, Ordering::SeqCst);
            self.0.execute(invocation).await
        }
        async fn reconcile(&self, task: &TaskRecord, operation: EntityId) -> anyhow::Result<OperationRecord> {
            self.0.reconcile(task, operation).await
        }
    }
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let service = Arc::new(crate::NativeChildService::new(store.clone(), subject.head.software_generation.clone()));
    let handler = Arc::new(Counted(GatedHandler { store: store.clone(), started: Default::default(),
        release: Default::default(), hold_reconcile: false }, AtomicUsize::new(0)));
    service.install(handler.clone())?;
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    commit_output(&store, &mut subject, 1, &[], concat!(
        "[delegate:cognition.unit.read:1] {\"hold\":true}\n",
        "[delegate:cognition.unit.read:1] {\"hold\":true,\"nested\":true}\n委派有限 child。",
    )).await;
    let candidates = store.native_task_candidates_after(None, 8)?;
    let task = candidates[0].1.task_id;
    let mut child = candidates[1].1.clone();
    let mut parent = child.clone();
    parent.task_id = EntityId::new();
    parent.memos.clear();
    child.owner = TaskOwner::Task { id: parent.task_id };
    child.record_revision = child.record_revision.next();
    let mut batch = shenko_types::store::WriteBatch::new();
    batch.task_upserts.extend([parent.clone(), child.clone()]);
    store.ledger.commit(batch)?;
    let head = store.load_subject(agent)?.0;
    let gate = Arc::new(Gate(CommitAuthorityStamp { source_id: "native gate".into(), holder_id: EntityId::new(),
        subject_id: agent, branch_id: head.branch_id.clone(), revision: shenko_types::object::Digest::blake3(b"gate") },
        AtomicBool::new(false)));
    store.attach_commit_authority(gate.clone())?;
    store.activate_runtime_authority(&head)?;
    store.start_subject_dispatcher()?;
    // This owner has no native definition. Park it before either claim so
    // scanning it cannot change the child's frozen ancestry during arm.
    assert!(store.park_native_task(parent.task_id, parent.record_revision,
        "definition_unavailable", "parent has no native definition", false)?);
    // Register the independent worker's waiter first. Notify wakes in FIFO order.
    let first = store.native_task_candidates_after(None, 8)?.iter()
        .position(|(_, t)| t.task_id == task).unwrap();
    service.scan_once(None, None, true, first + 1)?;
    tokio::time::timeout(std::time::Duration::from_secs(5), handler.0.started.notified()).await?;
    service.run_once().await?;
    tokio::time::timeout(std::time::Duration::from_secs(5), handler.0.started.notified()).await?;
    let nested = store.external_task_operations(child.task_id, "fixture.gated.v1")?[0].operation_id;
    let operation = store.external_task_operations(task, "fixture.gated.v1")?[0].operation_id;
    gate.1.store(true, Ordering::Release);
    handler.0.release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Err(error) = service.run_once().await {
                assert!(crate::dispatch::deferred_by_model_gate(&error));
                break;
            }
            tokio::task::yield_now().await;
        }
    }).await?;
    assert!(store.external_task(task)?.is_running());
    assert!(store.native_task_result(task)?.is_none());
    let receipt = store.external_operation_evidence(operation)?[0].receipt_id;
    // A later completion used to pin finished.last() after parent-only cancellation.
    handler.0.release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while store.external_operation_evidence(nested)?.is_empty() { tokio::task::yield_now().await; }
        anyhow::Ok(())
    }).await??;
    let nested_receipt = store.external_operation_evidence(nested)?[0].receipt_id;
    gate.1.store(false, Ordering::Release);
    assert_eq!(service.cancel(parent.task_id, "stop parent only", AbortScope::Task)?.cancelled, [parent.task_id]);
    let revision = store.external_task(task)?.record_revision;
    assert!(store.request_native_generation_yield(task, EntityId::new(), "concurrent yield")?);
    assert!(!store.park_native_task(task, revision, "reconciling", "stale revision", true)?);
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            service.run_once().await?;
            if let Some(result) = store.native_task_result(task)? { break anyhow::Ok(result) }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }).await??;
    assert_eq!(handler.1.load(Ordering::SeqCst), 2);
    let inactive = store.external_task(child.task_id)?;
    assert!(inactive.is_running() && inactive.abort_request.is_none());
    assert!(store.native_task_result(child.task_id)?.is_none());
    assert_eq!(store.external_operation_evidence(nested)?[0].receipt_id, nested_receipt);
    assert_eq!(store.external_operation_attempts(nested)?.len(), 1);
    assert_eq!((result.operation_id, result.receipt_id), (operation, receipt));
    assert_eq!(store.external_operation_attempts(operation)?.len(), 1);
    assert!(matches!(result.outcome, TaskOutcome::Succeeded));
    Ok(())
}

#[tokio::test]
async fn a_slow_child_never_blocks_a_finished_childs_result_projection() {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let service = Arc::new(crate::NativeChildService::new(
        store.clone(),
        subject.head.software_generation.clone(),
    ));
    service
        .install(Arc::new(GatedHandler {
            store: store.clone(),
            started: started.clone(),
            release: release.clone(),
            hold_reconcile: false,
        }))
        .unwrap();
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        "[delegate:cognition.unit.read:1] {\"hold\":true}\n[delegate:cognition.unit.read:1] {\"hold\":false}\n已分别委派两个有限 child。",
    )
    .await;
    // Identify the two committed children by their frozen definition input;
    // task identity comes from the decision, not from creation order.
    let mut holds = Vec::new();
    let mut frees = Vec::new();
    for (_, task) in store.native_task_candidates_after(None, 8).unwrap() {
        let bytes = store.cas.read_object(&task.input_ref.digest).unwrap();
        let decision: StepDecision = serde_json::from_slice(&bytes).unwrap();
        let intent = decision
            .delegated_task_intents
            .iter()
            .find(|intent| intent.intent_id == task.task_id)
            .unwrap();
        let hold = intent
            .definition
            .as_ref()
            .and_then(|d| d.input.get("hold"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if hold {
            holds.push(task.task_id);
        } else {
            frees.push(task.task_id);
        }
    }
    assert_eq!(holds.len(), 1);
    assert_eq!(frees.len(), 1);
    let slow = holds[0];
    let fast = frees[0];

    // One pass claims both durable candidates synchronously. The gated child
    // is Running and its handler is still parked on `release` while the pass
    // has long since returned.
    service.run_once().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("slow handler did not start");
    service.run_once().await.unwrap();
    assert!(store.external_task(slow).unwrap().is_running());
    assert!(store.native_task_result(slow).unwrap().is_none());

    // The finished short child projects its T2/result and durable ready inbox
    // entry while the long child is still executing. Before managed
    // executions the second pass could not even run until the slow handler
    // returned.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while store.native_task_result(fast).unwrap().is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("short child result was not projected while a sibling ran");
    let fast_result = store.native_task_result(fast).unwrap().unwrap();
    assert!(matches!(fast_result.outcome, TaskOutcome::Succeeded));
    assert!(store.external_task(fast).unwrap().is_terminal());
    assert!(store.external_task(slow).unwrap().is_running());
    assert!(
        store
            .ready_native_results(agent, 8)
            .unwrap()
            .iter()
            .any(|result| result.result_id == fast_result.result_id)
    );

    // The exact internal T2 bytes stay bare TaskResult evidence. Both durable
    // selection and a volatile dispatcher replay derive one stable envelope
    // from that original; neither re-admits an external task_result envelope.
    let original = store
        .ready_native_result_rows(agent, 8)
        .unwrap()
        .into_iter()
        .find(|(id, _)| *id == fast_result.result_id)
        .unwrap()
        .1;
    let projected = store
        .inbox_event_original(agent, fast_result.result_id)
        .unwrap()
        .unwrap();
    assert_eq!(
        projected.payload,
        serde_json::to_value(&fast_result).unwrap()
    );
    assert_eq!(
        projected.created_at,
        store.external_task(fast).unwrap().terminal_at.unwrap()
    );
    let replay = shenko_types::inbox::InboxEvent {
        created_at: chrono::Utc::now() + chrono::Duration::seconds(10),
        ..projected.clone()
    };
    assert_eq!(store.retain_inbox_event(agent, &replay).unwrap(), projected);
    let pending = store
        .pending_inbox_events(agent, 64)
        .unwrap()
        .into_iter()
        .find(|(id, _)| *id == fast_result.result_id)
        .unwrap()
        .1;
    assert_eq!(
        serde_json::from_str::<shenko_types::inbox::InboxEvent>(&pending).unwrap(),
        projected
    );
    assert_eq!(
        store
            .ready_native_result_rows(agent, 8)
            .unwrap()
            .into_iter()
            .find(|(id, _)| *id == fast_result.result_id)
            .unwrap()
            .1,
        original
    );

    // Releasing the gate lets the original claim finish; recovery bookkeeping
    // keeps exactly one durable result per task.
    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while store.native_task_result(slow).unwrap().is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("slow child did not settle after release");
    assert!(matches!(
        store.native_task_result(slow).unwrap().unwrap().outcome,
        TaskOutcome::Succeeded
    ));
    drop(service);
    drop(subject);
    // Keep the fixture on container disk for independent inspection.
}

/// C02 fairness: a wave of earlier children that keep finishing
/// unresolved must not recapture every worker slot. Without least-recent-
/// admission ordering the eight reconciling tasks are re-claimed before the
/// later ready child on every pass, leaving it Pending forever. The ready
/// child is committed in a later durable decision so it deterministically
/// trails the wave in (created_at, task_id) scan order.
#[tokio::test]
async fn an_unresolved_reconciliation_wave_cannot_starve_a_later_ready_child() {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let wave = (0..8)
        .map(|n| format!("[delegate:cognition.unit.read:1] {{\"unresolved\":true,\"n\":{n}}}"))
        .collect::<Vec<_>>()
        .join("\n");
    let service = Arc::new(crate::NativeChildService::new(
        store.clone(),
        subject.head.software_generation.clone(),
    ));
    service
        .install(Arc::new(GatedHandler {
            store: store.clone(),
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            hold_reconcile: false,
        }))
        .unwrap();
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &format!("{wave}\n八个 child 持续对账中。"),
    )
    .await;
    // Task rows carry second-resolution created_at; a later durable decision
    // is what makes the ready child trail the wave in scan order.
    tokio::time::sleep(std::time::Duration::from_millis(1100)).await;
    commit_output(
        &store,
        &mut subject,
        2,
        &[],
        "[delegate:cognition.unit.read:1] {\"hold\":false}\n再委派一个立即可完成的 child。",
    )
    .await;

    let mut wave_ids = Vec::new();
    let mut ready = None;
    for (_, task) in store.native_task_candidates_after(None, 16).unwrap() {
        let Ok(bytes) = store.cas.read_object(&task.input_ref.digest) else {
            continue;
        };
        let Ok(decision) = serde_json::from_slice::<StepDecision>(&bytes) else {
            continue;
        };
        let Some(intent) = decision
            .delegated_task_intents
            .iter()
            .find(|intent| intent.intent_id == task.task_id)
        else {
            continue;
        };
        let unresolved = intent
            .definition
            .as_ref()
            .and_then(|d| d.input.get("unresolved"))
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(false);
        if unresolved {
            wave_ids.push(task.task_id);
        } else {
            ready = Some(task.task_id);
        }
    }
    assert_eq!(wave_ids.len(), 8);
    let ready = ready.expect("one ready child committed");

    // First pass: the eight wave children claim every worker slot and each
    // lands a retryable reconciling park; the ready child does not fit.
    service.run_once().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while wave_ids
            .iter()
            .filter(|id| {
                let task = store.external_task(**id).unwrap();
                shenko_store::child::park_reason(&task) == Some("reconciling") && !task.is_running()
            })
            .count()
            < 8
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("wave children did not all reach reconciling");
    assert!(!store.external_task(ready).unwrap().is_running());

    // Let every retry deadline expire so the wave is re-admissible, then take
    // the next pass. Fair ordering puts the never-admitted ready child ahead
    // of the wave instead of letting the same eight recapture all slots.
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    service.run_once().await.unwrap();
    let ready_task = store.external_task(ready).unwrap();
    assert!(
        ready_task.is_running() || ready_task.is_terminal(),
        "ready child must be claimed ahead of the re-parked wave, got {:?}",
        ready_task.state
    );

    // The wave itself keeps making progress: each task is re-admitted only
    // behind fresher work and stays durably parked reconciling, never starved
    // and never replayed.
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while wave_ids
            .iter()
            .filter(|id| {
                let task = store.external_task(**id).unwrap();
                // Each unanswered query is followed by a longer wait.
                shenko_store::child::park_reason(&task) == Some("reconciling") && !task.is_running()
                    && task.memos["native_diagnostic"]["retry_after_secs"].as_i64() >= Some(2)
            })
            .count()
            < 8
        {
            service.run_once().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("wave children must remain durably reconciling, not lost");

    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while store.native_task_result(ready).unwrap().is_none() {
            service.run_once().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("ready child must settle to a durable result");
    drop(service);
    drop(subject);
    // Keep the fixture on container disk for independent inspection.
}

/// C04: registry revision is a local installation epoch, not implementation
/// identity. A generic frozen task remains executable after the same plugin and
/// artifact are uninstalled and registered again, while another plugin's
/// implementation is refused by Store admission.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frozen_generic_task_survives_same_implementation_reregistration() {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let generation = subject.head.software_generation.clone();
    let supervisor = shenko_kernel::Supervisor::new(generation.clone());
    supervisor
        .spawn(crate::NativeChildPlugin, (store.clone(), generation))
        .await
        .unwrap();
    let first = supervisor
        .spawn(
            crate::NativeTaskHandlerPlugin,
            Arc::new(GatedHandler {
                store: store.clone(),
                started: Arc::new(tokio::sync::Notify::new()),
                release: Arc::new(tokio::sync::Notify::new()),
                hold_reconcile: false,
            }) as Arc<dyn shenko_kernel::task::NativeTaskHandler>,
        )
        .await
        .unwrap();
    let service = supervisor
        .context()
        .try_service::<crate::NativeChildService>()
        .unwrap();
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        "[delegate:cognition.unit.read:1] {\"hold\":false}\n同一实现重装后继续。",
    )
    .await;
    let frozen = store.native_task_candidates_after(None, 8).unwrap()[0]
        .1
        .clone();
    let original_epoch = frozen.implementation_ref.registry_revision;

    supervisor.uninstall(&first).await.unwrap();
    let _second = supervisor
        .spawn(
            crate::NativeTaskHandlerPlugin,
            Arc::new(GatedHandler {
                store: store.clone(),
                started: Arc::new(tokio::sync::Notify::new()),
                release: Arc::new(tokio::sync::Notify::new()),
                hold_reconcile: false,
            }) as Arc<dyn shenko_kernel::task::NativeTaskHandler>,
        )
        .await
        .unwrap();
    let offered = service
        .offered_tools(None)
        .into_iter()
        .find_map(|tool| match tool.executor {
            shenko_types::tool::ToolExecutor::Native { implementation, .. } => Some(implementation),
            _ => None,
        })
        .unwrap();
    assert_ne!(offered.registry_revision, original_epoch);
    assert!(offered.same_implementation(&frozen.implementation_ref));

    let mut changed = frozen.implementation_ref.clone();
    changed.plugin_id = EntityId::new();
    let error = store
        .claim_native_task(frozen.task_id, changed, false)
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("native_implementation_changed_since_offer")
    );

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while store.native_task_result(frozen.task_id).unwrap().is_none() {
            service.run_once().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("same implementation must dispatch after re-registration");
    assert!(matches!(
        store
            .native_task_result(frozen.task_id)
            .unwrap()
            .unwrap()
            .outcome,
        TaskOutcome::Succeeded
    ));
    supervisor.stop().await.unwrap();
}

/// The same plugin after an update of the installation.
struct UpdatedHandler(GatedHandler);

#[async_trait::async_trait]
impl shenko_kernel::task::NativeTaskHandler for UpdatedHandler {
    fn joins_execution_on_cancel(&self) -> bool { true }

    fn descriptor(&self) -> anyhow::Result<shenko_kernel::task::NativeTaskDescriptor> {
        let mut descriptor = self.0.descriptor()?;
        descriptor.implementation_ref.artifact_digest =
            shenko_types::object::Digest::blake3(b"fixture.gated/updated");
        Ok(descriptor)
    }

    async fn execute(
        &self, invocation: shenko_kernel::task::NativeTaskInvocation,
    ) -> anyhow::Result<OperationRecord> {
        self.0.execute(invocation).await
    }

    async fn reconcile(&self, task: &TaskRecord, operation_id: EntityId) -> anyhow::Result<OperationRecord> {
        self.0.reconcile(task, operation_id).await
    }
}

/// An action that ends before it arms an operation had no effect. Its owner
/// gets that as a result, not a silent parked task.
#[tokio::test]
async fn an_action_that_never_started_answers_its_owner() -> anyhow::Result<()> {
    use shenko_kernel::task::{NativeTaskDescriptor, NativeTaskHandler, NativeTaskInvocation};
    use shenko_types::error::ControlPreparationRecord;
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Scripted(GatedHandler, AtomicBool);
    #[async_trait::async_trait]
    impl NativeTaskHandler for Scripted {
        fn descriptor(&self) -> anyhow::Result<NativeTaskDescriptor> { self.0.descriptor() }
        fn input_schema(&self) -> serde_json::Value {
            serde_json::json!({"type":"object","properties":{"case":{"type":"string"}},"required":["case"],"additionalProperties":false})
        }
        async fn execute(&self, invocation: NativeTaskInvocation) -> anyhow::Result<OperationRecord> {
            let case = invocation.input["case"].as_str().unwrap_or_default().to_owned();
            anyhow::ensure!(case != "invalid", shenko_kernel::task::NativeInputError::invalid("search requires query"));
            anyhow::ensure!(case != "internal", "fixture storage failure");
            if case == "replaced" || (case == "moved" && !self.1.swap(true, Ordering::SeqCst)) {
                let id = invocation.task.agent_id;
                return Err(ShenkoError::ControlPreparationChanged { subject_id: id,
                    record: ControlPreparationRecord::SubjectHead, record_id: id, expected_revision: 1, actual_revision: 2 }.into());
            }
            self.0.execute(invocation).await
        }
        async fn reconcile(&self, task: &TaskRecord, operation: EntityId) -> anyhow::Result<OperationRecord> {
            self.0.reconcile(task, operation).await
        }
    }
    let gated = |store: &Arc<Store>| GatedHandler { store: store.clone(), started: Default::default(),
        release: Default::default(), hold_reconcile: false };
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    attach_local_test_authority(&store, agent)?;
    (subject.head, subject.step) = store.load_subject(agent)?;
    store.start_subject_dispatcher()?;
    let generation = subject.head.software_generation.clone();
    let service = Arc::new(crate::NativeChildService::new(store.clone(), generation.clone()));
    service.install(Arc::new(Scripted(gated(&store), AtomicBool::new(false))))?;
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    commit_tools(&store, &mut subject, 1, &[], "委派。", &[
        ("cognition.unit.read", serde_json::json!({"arguments":{"case":"invalid"}})),
        ("cognition_unit_read", serde_json::json!({"case":"internal"})),
        ("cognition_unit_read_1", serde_json::json!({"case":"moved"})),
        ("cognition.unit.read", serde_json::json!({"case":"replaced"})),
    ]).await;
    let mut tasks = std::collections::BTreeMap::new();
    for (_, task) in store.native_task_candidates_after(None, 8)? {
        tasks.insert(store.native_task_input(&task)?["case"].as_str().unwrap().to_owned(), task.task_id);
    }
    let answer = async |service: &Arc<crate::NativeChildService>, case: &str| {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                service.run_once().await?;
                if let Some(result) = store.native_task_result(tasks[case])? { break anyhow::Ok(result) }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        }).await?
    };
    let refused = answer(&service, "invalid").await?;
    assert!(matches!(refused.outcome, TaskOutcome::Failed { .. }));
    assert_eq!(refused.result, Some(serde_json::json!({"error": "search requires query", "executed": false})));
    assert_eq!(store.external_operation(refused.operation_id)?.effect_status, shenko_types::operation::EffectStatus::None);
    let internal = answer(&service, "internal").await?;
    assert!(matches!(internal.outcome, TaskOutcome::Failed { .. }));
    let errors = store.recent_runtime_errors(agent, 20)?;
    assert!(!errors.iter().any(|e| e.message.contains("search requires query")));
    assert!(errors.iter().any(|e| e.message.contains("fixture storage failure")));
    assert!(matches!(answer(&service, "moved").await?.outcome, TaskOutcome::Succeeded),
        "a step of the subject does not end the actions it is waiting for");
    assert!(store.native_task_result(tasks["replaced"])?.is_none());

    // After an update only the new executable is installed.
    let updated = Arc::new(crate::NativeChildService::new(store.clone(), generation));
    assert!(updated.run_once().await.is_ok());
    assert!(store.native_task_result(tasks["replaced"])?.is_none(), "its handler may still be registered");
    updated.install(Arc::new(UpdatedHandler(gated(&store))))?;
    let replaced = answer(&updated, "replaced").await?;
    assert!(matches!(replaced.outcome, TaskOutcome::Failed { .. }));
    assert!(replaced.result.unwrap()["error"].as_str().unwrap().contains("an update replaced the program"));
    Ok(())
}

/// The dispatcher settles an earlier action between the preparation of a step
/// commit and its apply. Both commits are valid, and the receipt comes after
/// the facts of the step.
#[tokio::test]
async fn a_step_commits_while_an_earlier_action_is_settled() -> anyhow::Result<()> {
    use shenko_types::authority::*;
    use std::sync::{Weak, atomic::{AtomicUsize, Ordering}};
    struct Between(CommitAuthorityStamp, Weak<Store>, AtomicUsize);
    struct Guard(CommitAuthorityStamp);
    impl CommitAuthorityGuard for Guard {
        fn stamp(&self) -> Option<&CommitAuthorityStamp> { Some(&self.0) }
    }
    impl CommitAuthorityProvider for Between {
        fn source_id(&self) -> &str { &self.0.source_id }
        fn prepare(&self, _: &CommitAdmission) -> Result<Option<CommitAuthorityGrant>, ShenkoError> {
            if let Some(store) = self.1.upgrade() {
                let settled = store.settle_subject_memory().map_err(|error| ShenkoError::conflict(format!("{error:#}")))?;
                self.2.fetch_add(settled, Ordering::SeqCst);
            }
            Ok(None)
        }
        fn acquire(&self, _: Option<&CommitAuthorityGrant>) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
            Ok(Box::new(Guard(self.0.clone())))
        }
    }
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let head = store.load_subject(agent)?.0;
    let provider = Arc::new(Between(CommitAuthorityStamp { source_id: "local".into(), holder_id: EntityId::new(),
        subject_id: agent, branch_id: head.branch_id.clone(), revision: shenko_types::object::Digest::blake3(b"local") },
        Arc::downgrade(&store), AtomicUsize::new(0)));
    store.attach_commit_authority(provider.clone())?;
    store.activate_runtime_authority(&head)?;
    (subject.head, subject.step) = store.load_subject(agent)?;
    store.start_subject_dispatcher()?;
    commit_output(&store, &mut subject, 1, &[], "[remember] the first fact\n记下。").await;
    assert_eq!(provider.2.load(Ordering::SeqCst), 0);
    let second = commit_output(&store, &mut subject, 2, &[], "[remember] the second fact\n再记一条。").await;
    assert_eq!(provider.2.load(Ordering::SeqCst), 1, "the first action was settled during the second commit");

    let history = store.branch_history_range(EntityId(head.branch_id.0), 1, i64::MAX)?;
    let place = |found: &dyn Fn(&serde_json::Value) -> bool| history.iter()
        .filter(|event| found(&serde_json::from_str(&event.data).unwrap())).map(|event| event.seq).collect::<Vec<_>>();
    let step = place(&|data| data["source"] == "subject_step" && data["step_id"] == second.to_string());
    let receipt = place(&|data| data["source"] == "subject_intent_receipt");
    assert!(!step.is_empty() && receipt.len() == 1 && step.iter().all(|seq| *seq < receipt[0]), "{step:?} {receipt:?}");
    Ok(())
}

/// C04 restart: a fresh Store/runtime registry starts its own epoch counter. A
/// task offered by the previous artifact and never claimed is parked while the
/// plugin is absent, then started by the artifact an update installed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn frozen_generic_task_survives_store_and_registry_restart() {
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let generation = subject.head.software_generation.clone();
    let first_runtime = shenko_kernel::Supervisor::new(generation.clone());
    first_runtime
        .spawn(
            crate::NativeChildPlugin,
            (store.clone(), generation.clone()),
        )
        .await
        .unwrap();
    let _first_handler = first_runtime
        .spawn(
            crate::NativeTaskHandlerPlugin,
            Arc::new(GatedHandler {
                store: store.clone(),
                started: Arc::new(tokio::sync::Notify::new()),
                release: Arc::new(tokio::sync::Notify::new()),
                hold_reconcile: false,
            }) as Arc<dyn shenko_kernel::task::NativeTaskHandler>,
        )
        .await
        .unwrap();
    let first_service = first_runtime
        .context()
        .try_service::<crate::NativeChildService>()
        .unwrap();
    let _publication = subject
        .plugin_context
        .provide(first_service.clone())
        .unwrap();
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        "[delegate:cognition.unit.read:1] {\"hold\":false}\n重启后继续。",
    )
    .await;
    let frozen = store.native_task_candidates_after(None, 8).unwrap()[0]
        .1
        .clone();
    first_runtime.stop().await.unwrap();
    drop((first_service, first_runtime, subject, store));

    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    store.start_subject_dispatcher().unwrap();
    let subject = state(store.clone(), agent).unwrap();
    let restarted = shenko_kernel::Supervisor::new(generation.clone());
    restarted
        .spawn(crate::NativeChildPlugin, (store.clone(), generation))
        .await
        .unwrap();
    let handler = || {
        Arc::new(UpdatedHandler(GatedHandler {
            store: store.clone(),
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            hold_reconcile: false,
        })) as Arc<dyn shenko_kernel::task::NativeTaskHandler>
    };
    let transient = restarted
        .spawn(crate::NativeTaskHandlerPlugin, handler())
        .await
        .unwrap();
    restarted.uninstall(&transient).await.unwrap();
    let dispatcher = restarted.context().try_service::<crate::NativeChildService>().unwrap();
    dispatcher.run_once().await.unwrap();
    assert_eq!(shenko_store::child::park_reason(&store.external_task(frozen.task_id).unwrap()),
        Some("handler_unavailable"));
    let _installed = restarted
        .spawn(crate::NativeTaskHandlerPlugin, handler())
        .await
        .unwrap();
    let service = restarted
        .context()
        .try_service::<crate::NativeChildService>()
        .unwrap();
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    let offered = service
        .offered_tools(None)
        .into_iter()
        .find_map(|tool| match tool.executor {
            shenko_types::tool::ToolExecutor::Native { implementation, .. } => Some(implementation),
            _ => None,
        })
        .unwrap();
    assert_ne!(
        offered.registry_revision,
        frozen.implementation_ref.registry_revision
    );
    assert!(!offered.same_implementation(&frozen.implementation_ref));

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while store.native_task_result(frozen.task_id).unwrap().is_none() {
            service.run_once().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("an unclaimed task must dispatch after the update");
    assert!(matches!(
        store
            .native_task_result(frozen.task_id)
            .unwrap()
            .unwrap()
            .outcome,
        TaskOutcome::Succeeded
    ));
    assert!(store.external_task(frozen.task_id).unwrap().implementation_ref.same_implementation(&offered));
    restarted.stop().await.unwrap();
}

/// C02 teardown: managed executions belong to the Cordis lifetime, not
/// to any retained `Arc<NativeChildService>`. Stopping the supervisor while a
/// worker is gated must signal/join it before `stop()` returns; releasing the
/// gate afterwards must not let the worker commit a late T2, and admission
/// stays closed even through the retained handle.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_joins_workers_even_while_a_service_handle_is_retained() {
    let (dir, store, agent) = fixture();
    let stopped = dir.join("blocking-worker-stopped");
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let supervisor = shenko_kernel::Supervisor::new(subject.head.software_generation.clone());
    supervisor
        .spawn(
            crate::NativeChildPlugin,
            (store.clone(), subject.head.software_generation.clone()),
        )
        .await
        .unwrap();
    supervisor
        .spawn(
            crate::NativeTaskHandlerPlugin,
            Arc::new(GatedHandler {
                store: store.clone(),
                started: started.clone(),
                release: release.clone(),
                hold_reconcile: false,
            }) as Arc<dyn shenko_kernel::task::NativeTaskHandler>,
        )
        .await
        .unwrap();
    let service = supervisor
        .context()
        .try_service::<crate::NativeChildService>()
        .unwrap();
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &format!(
            "[delegate:cognition.unit.read:1] {}\n委派一个会被门控的 child。",
            serde_json::json!({
                "hold":true, "blocking_stop_marker":stopped,
            })
        ),
    )
    .await;
    let gated = store
        .native_task_candidates_after(None, 8)
        .unwrap()
        .into_iter()
        .find(|(_, task)| {
            store
                .cas
                .read_object(&task.input_ref.digest)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<StepDecision>(&bytes).ok())
                .and_then(|decision| {
                    decision
                        .delegated_task_intents
                        .iter()
                        .find(|intent| intent.intent_id == task.task_id)
                        .and_then(|intent| intent.definition.clone())
                })
                .is_some_and(|definition| {
                    definition
                        .input
                        .get("hold")
                        .and_then(serde_json::Value::as_bool)
                        .unwrap_or(false)
                })
        })
        .map(|(_, task)| task.task_id)
        .expect("one gated child committed");

    service.run_once().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("gated handler did not start");
    assert!(store.external_task(gated).unwrap().is_running());

    // `stop()` returns after the real blocking worker acknowledged its stop
    // and finished cleanup, not merely after its outer future disappeared.
    tokio::time::timeout(std::time::Duration::from_secs(10), supervisor.stop())
        .await
        .expect("stop must not block on a gated worker")
        .unwrap();
    assert_eq!(std::fs::read(&stopped).unwrap(), b"worker joined");
    release.notify_one();
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;

    // No effect lands after the barrier: the claim stays durable for
    // the next generation to reconcile, and the retained service handle cannot
    // admit or drive anything new.
    assert!(store.native_task_result(gated).unwrap().is_none());
    assert!(!store.external_task(gated).unwrap().is_terminal());
    assert_eq!(service.run_once().await.unwrap(), 0);
    drop(service);
    drop(subject);
    // Keep the fixture on container disk for independent inspection.
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_publication_does_not_recover_or_fence_a_live_dispatcher() {
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let generation = subject.head.software_generation.clone();
    let live = shenko_kernel::Supervisor::new(generation.clone());
    live.spawn(
        crate::NativeChildPlugin,
        (store.clone(), generation.clone()),
    )
    .await
    .unwrap();
    live.spawn(
        crate::NativeTaskHandlerPlugin,
        Arc::new(GatedHandler {
            store: store.clone(),
            started: started.clone(),
            release: release.clone(),
            hold_reconcile: false,
        }) as Arc<dyn shenko_kernel::task::NativeTaskHandler>,
    )
    .await
    .unwrap();
    let service = live
        .context()
        .try_service::<crate::NativeChildService>()
        .unwrap();
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    commit_output(&store, &mut subject, 1, &[],
        "[delegate:cognition.unit.read:1] {\"hold\":true}\nRetain this live effect during discovery.").await;
    let task = store.native_task_candidates_after(None, 8).unwrap()[0]
        .1
        .task_id;
    service.run_once().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .unwrap();
    let running = store.external_task(task).unwrap();
    assert!(running.is_running());

    // Another Store incarnation has no dispatcher authority. Registering and
    // withdrawing its catalog must not normalize or take over the live claim.
    let observer = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let catalog = shenko_kernel::Supervisor::new(generation.clone());
    catalog
        .spawn(crate::NativeChildPlugin, (observer, generation))
        .await
        .unwrap();
    catalog.stop().await.unwrap();
    assert_eq!(
        serde_json::to_value(store.external_task(task).unwrap()).unwrap(),
        serde_json::to_value(running).unwrap()
    );

    release.notify_one();
    let result = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            service.run_once().await.unwrap();
            if let Some(result) = store.native_task_result(task).unwrap() {
                break result;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(result.outcome, TaskOutcome::Succeeded);
    live.stop().await.unwrap();
}

/// C02 restart: Cordis seals the plugin input at spawn, so a same-Fiber
/// `restart` re-applies the SAME `Arc<NativeChildService>` — still `closed`
/// from its teardown. Reactivation must reopen admission only after the
/// prior close+join barrier and after aborted Running claims were recovered
/// into query-only reconciliation; a fresh delegation must dispatch again,
/// and the interrupted claim must never re-arm a duplicate effect.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn same_fiber_restart_recovers_aborted_claims_and_reopens_dispatch() {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let supervisor = shenko_kernel::Supervisor::new(subject.head.software_generation.clone());
    let child_fiber = supervisor
        .spawn(
            crate::NativeChildPlugin,
            (store.clone(), subject.head.software_generation.clone()),
        )
        .await
        .unwrap();
    supervisor
        .spawn(
            crate::NativeTaskHandlerPlugin,
            Arc::new(GatedHandler {
                store: store.clone(),
                started: started.clone(),
                release: release.clone(),
                hold_reconcile: false,
            }) as Arc<dyn shenko_kernel::task::NativeTaskHandler>,
        )
        .await
        .unwrap();
    let service = supervisor
        .context()
        .try_service::<crate::NativeChildService>()
        .unwrap();
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        "[delegate:cognition.unit.read:1] {\"hold\":true}\n再起動で中断される child。",
    )
    .await;
    let gated = store
        .native_task_candidates_after(None, 8)
        .unwrap()
        .into_iter()
        .map(|(_, task)| task.task_id)
        .next()
        .expect("gated child committed");

    service.run_once().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("gated handler did not start");
    assert!(store.external_task(gated).unwrap().is_running());

    // Same-Fiber restart: teardown aborts/joins the gated worker, then the
    // SAME sealed service is re-applied — it must reopen and recover the
    // aborted claim into query-only reconciliation.
    tokio::time::timeout(
        std::time::Duration::from_secs(10),
        supervisor.restart(&child_fiber),
    )
    .await
    .expect("restart must complete the close+join barrier")
    .unwrap();
    release.notify_one();

    let reactivated = supervisor
        .context()
        .try_service::<crate::NativeChildService>()
        .unwrap();
    // Cordis reuses the sealed input: this is literally the same service Arc.
    assert!(Arc::ptr_eq(&service, &reactivated));

    // The aborted claim was recovered out of Running into reconciling —
    // query-only, never re-armed — and no late T2 landed.
    let recovered = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        loop {
            reactivated.run_once().await.unwrap();
            let task = store.external_task(gated).unwrap();
            // Reopen first makes the claim Ready; its managed query still
            // needs to finish before the durable reconciling park is visible.
            if shenko_store::child::park_reason(&task) == Some("reconciling") {
                break task;
            }
            assert!(
                !task.is_terminal(),
                "aborted unknown effect cannot acquire a terminal result"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("recovered claim did not finish query-only reconciliation");
    assert!(store.native_task_result(gated).unwrap().is_none());
    assert_eq!(
        shenko_store::child::park_reason(&recovered),
        Some("reconciling")
    );

    // Dispatch is live again on the same service: a fresh delegation commits,
    // is claimed and settles end-to-end.
    commit_output(
        &store,
        &mut subject,
        2,
        &[],
        "[delegate:cognition.unit.read:1] {\"hold\":false}\n再起動後の新規 child。",
    )
    .await;
    let fresh = store
        .native_task_candidates_after(None, 16)
        .unwrap()
        .into_iter()
        .filter(|(_, task)| task.task_id != gated)
        .filter_map(|(_, task)| {
            store
                .cas
                .read_object(&task.input_ref.digest)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<StepDecision>(&bytes).ok())
                .and_then(|decision| {
                    decision
                        .delegated_task_intents
                        .iter()
                        .any(|intent| intent.intent_id == task.task_id)
                        .then_some(task.task_id)
                })
        })
        .next()
        .expect("fresh child committed");
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while store.native_task_result(fresh).unwrap().is_none() {
            reactivated.run_once().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("post-restart dispatch never settled the fresh child");
    assert!(matches!(
        store.native_task_result(fresh).unwrap().unwrap().outcome,
        TaskOutcome::Succeeded
    ));
    supervisor.stop().await.unwrap();
    drop(service);
    drop(reactivated);
    drop(subject);
    // Keep the fixture on container disk for independent inspection.
}

/// C02 admission distinction: a task whose reconciliation worker is
/// still in flight is a per-task skip, NOT global capacity exhaustion. With
/// seven slots free, one gated reconcile must not stop the scan before a
/// later ready child is visited — pre-fix `NoCapacity` made every pass halt
/// at the earlier candidate.
#[tokio::test]
async fn a_single_gated_reconciliation_cannot_block_a_later_ready_child() {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let service = Arc::new(crate::NativeChildService::new(
        store.clone(),
        subject.head.software_generation.clone(),
    ));
    service
        .install(Arc::new(GatedHandler {
            store: store.clone(),
            started: started.clone(),
            release: release.clone(),
            hold_reconcile: true,
        }))
        .unwrap();
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        "[delegate:cognition.unit.read:1] {\"unresolved\":true}\n先派一个持续对账的 child。",
    )
    .await;
    let reconciler = store
        .native_task_candidates_after(None, 8)
        .unwrap()
        .into_iter()
        .map(|(_, task)| task.task_id)
        .next()
        .expect("one unresolved child committed");

    // Pass 1 claims the unresolved child; its worker arms the operation and
    // parks reconciling. The ready child trails it in scan order.
    service.run_once().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !matches!(
            shenko_store::child::park_reason(&store.external_task(reconciler).unwrap()),
            Some("reconciling")
        ) || store.external_task(reconciler).unwrap().is_running()
        {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("unresolved child did not reach reconciling");

    // Pass 2 (after the retry deadline): the child re-admits as a Settle
    // worker whose reconcile is gated — still in flight when the pass ends.
    tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
    service.run_once().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(5), started.notified())
        .await
        .expect("gated reconcile did not start");

    // Commit the ready child WHILE the reconciliation is still in flight, so
    // it trails the earlier candidate and is not yet claimed.
    commit_output(
        &store,
        &mut subject,
        2,
        &[],
        "[delegate:cognition.unit.read:1] {\"hold\":false}\n再派一个立即可完成的 child。",
    )
    .await;
    let ready = store
        .native_task_candidates_after(None, 8)
        .unwrap()
        .into_iter()
        .map(|(_, task)| task.task_id)
        .find(|id| *id != reconciler)
        .expect("one ready child committed");

    // Pass 3 with the reconcile still gated: the earlier candidate is
    // AlreadyManaged — a skip — and the scan must CONTINUE to the ready
    // child and claim it. Pre-fix this pass stopped at the first candidate.
    service.run_once().await.unwrap();
    let ready_task = store.external_task(ready).unwrap();
    assert!(
        ready_task.is_running() || ready_task.is_terminal(),
        "ready child must be claimed behind an in-flight reconciliation, got {:?}",
        ready_task.state
    );

    release.notify_one();
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while store.native_task_result(ready).unwrap().is_none() {
            service.run_once().await.unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("ready child did not settle");
    drop(service);
    drop(subject);
    // Keep the fixture on container disk for independent inspection.
}

/// C02 scan-boundary race: `native_task_scan_upper` reads before the
/// candidate fetch. A producer can insert a full page in between — the
/// recorded state is exactly fresh_round=true, upper=None, nonempty page.
/// The pass must freeze a finite upper at this page's last key BEFORE the
/// capacity-limited visit, so a partially visited page keeps a bounded
/// cursor+upper pair and the round still wraps; pre-fix it stored a
/// nonempty cursor with upper=None and never captured a bound again.
/// `scan_once` is the real production transition helper; the call replays
/// the race window deterministically.
#[tokio::test]
async fn an_empty_upper_read_with_inserted_page_still_bounds_the_round() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent)?;
    let wave = (0..8)
        .map(|n| format!("[delegate:cognition.unit.read:1] {{\"unresolved\":true,\"n\":{n}}}"))
        .collect::<Vec<_>>()
        .join("\n");
    let service = Arc::new(crate::NativeChildService::new(
        store.clone(),
        subject.head.software_generation.clone(),
    ));
    service
        .install(Arc::new(GatedHandler {
            store: store.clone(),
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            hold_reconcile: false,
        }))
        .unwrap();
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    commit_output(&store, &mut subject, 1, &[], &format!("{wave}\n[delegate:cognition.unit.read:1] {{\"unresolved\":true,\"n\":8}}\n插入期间到达的一页。"))
        .await;

    // Replay the recorded race state: fresh round, upper bound observed empty,
    // but the fetch now returns a page larger than the worker budget: the
    // ninth candidate cannot be visited, so the visit is partial.
    service.scan_once(None, None, true, 32).unwrap();
    let (cursor, upper) = service.scan_snapshot();
    assert!(
        upper.is_some(),
        "a partially visited page after an empty upper read must freeze a finite boundary"
    );
    assert!(
        cursor.is_some(),
        "capacity-limited visit must keep the cursor at the last visited key"
    );

    // The preserved cursor resumes at the first unvisited candidate; the
    // bound upper still lets the round wrap instead of extending forever.
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while service.scan_snapshot().0.is_some() {
            tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
            service.run_once().await.unwrap();
        }
    })
    .await
    .expect("scan round never wrapped within the frozen boundary");
    drop(service);
    drop(subject);
    // Keep the fixture on container disk for independent inspection.
    Ok(())
}

/// A transient failure can clear without replacing the sealed graph.
struct FailingHook(Arc<std::sync::atomic::AtomicBool>);

#[async_trait::async_trait]
impl HookHandler for FailingHook {
    async fn handle(&self, _payload: &HookPayload) -> anyhow::Result<HookResult> {
        anyhow::ensure!(
            !self.0.load(std::sync::atomic::Ordering::SeqCst),
            "hook stopped the unit"
        );
        Ok(HookResult::NoChange)
    }
}

fn hook_entry(hook_id: EntityId, plugin_id: EntityId, label: &str) -> HookEntry {
    use shenko_types::object::{ArtifactRef, Digest, SchemaRef, VersionedRef};
    let digest = Digest::blake3(format!("hook-impl/{label}").as_bytes());
    HookEntry::new(
        HookSpec {
            hook_id,
            plugin_id,
            point: HookPointId::RUNTIME_CAPABILITY_CHANGED,
            name: label.into(),
            schema_version: HOOK_SCHEMA_VERSION,
            point_major: STANDARD_HOOK_POINT_MAJOR,
            implementation: VersionedRef {
                artifact: ArtifactRef {
                    digest: digest.clone(),
                    locator: format!("test:hook/{label}"),
                },
                symbol: format!("hook.{label}.handle"),
                schema: SchemaRef {
                    name: "hook-payload-v1".into(),
                    major: HOOK_SCHEMA_VERSION,
                    digest,
                },
            },
            before: vec![],
            after: vec![],
            requires: vec![],
            possible_model_call: false,
            deterministic: true,
        },
        Arc::new(FailingHook(Arc::new(std::sync::atomic::AtomicBool::new(
            false,
        )))),
    )
}

/// Force the publication between capture and sealing, without scheduler timing
/// or a test-only production callback. Use the real lifecycle publication API
/// and the same Store/CAS helper that seals production S0 hook bindings.
#[tokio::test]
async fn hook_graph_seal_keeps_captured_binding_after_registry_upgrade() {
    let (_dir, store, _agent) = fixture();
    let registry = HookRegistry::new();
    let plugin_id = EntityId::new();
    let old_id = EntityId::new();
    let new_id = EntityId::new();
    // Follow hook_generation_lifecycle's real install/upgrade fixture. The
    // existing handler suffices: dispatch outcomes retain exact handler IDs.
    let entry = |hook_id, label: &str| hook_entry(hook_id, plugin_id, label);
    registry
        .install_generation(vec![entry(old_id, "seal-a")])
        .unwrap();
    let captured = registry.snapshot();
    let expected = serde_json::to_value(captured.binding()).unwrap();

    registry
        .upgrade_generation(plugin_id, vec![entry(new_id, "seal-b")])
        .unwrap();
    let current = registry.snapshot();
    assert_ne!(captured.graph_digest(), current.graph_digest());
    assert_eq!(registry.live_leases(captured.generation()), 1);

    let object = super::seal_hook_graph(&store, 1, Some(&captured)).unwrap();
    let sealed: serde_json::Value =
        serde_json::from_slice(&super::read_sealed(&store, &object).unwrap()).unwrap();
    // Complete equality includes revision, member implementations and the
    // captured lease epoch, even after another snapshot issues a newer epoch.
    assert_eq!(sealed, expected);
    assert_ne!(sealed, serde_json::to_value(registry.binding()).unwrap());

    let payload = HookPayload::CapabilityChanged {
        capability_id: "test.capability".into(),
        enabled: true,
    };
    let old_dispatch = captured.dispatch(&payload).await;
    let new_dispatch = current.dispatch(&payload).await;
    assert!(old_dispatch.allows());
    assert!(new_dispatch.allows());
    assert_eq!(old_dispatch.graph_digest, captured.binding().graph_digest);
    assert_eq!(new_dispatch.graph_digest, current.binding().graph_digest);
    assert_eq!(
        old_dispatch
            .results
            .iter()
            .map(|outcome| outcome.hook_id)
            .collect::<Vec<_>>(),
        vec![old_id]
    );
    assert_eq!(
        new_dispatch
            .results
            .iter()
            .map(|outcome| outcome.hook_id)
            .collect::<Vec<_>>(),
        vec![new_id]
    );
}

fn stop_registry(
    point: HookPointId,
) -> (
    HookRegistry,
    shenko_kernel::hooks::HookRegistration,
    Arc<std::sync::atomic::AtomicBool>,
) {
    let hooks = HookRegistry::new();
    let failing = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let mut contract = HookPointContract::standard(point.clone());
    contract.failure = HookFailurePolicy::StopUnit;
    hooks.declare_point(contract).unwrap();
    let artifact = shenko_types::object::Digest::blake3(b"test:hook/stop".as_slice());
    let registration = hooks
        .register(HookEntry::new(
            HookSpec {
                hook_id: EntityId::new(),
                plugin_id: EntityId::new(),
                point,
                name: "stop".into(),
                schema_version: HOOK_SCHEMA_VERSION,
                point_major: STANDARD_HOOK_POINT_MAJOR,
                implementation: shenko_types::object::VersionedRef {
                    artifact: shenko_types::object::ArtifactRef {
                        digest: artifact.clone(),
                        locator: "test:hook/stop".into(),
                    },
                    symbol: "hook.stop.handle".into(),
                    schema: shenko_types::object::SchemaRef {
                        name: "hook-payload-v1".into(),
                        major: HOOK_SCHEMA_VERSION,
                        digest: artifact,
                    },
                },
                after: vec![],
                before: vec![],
                requires: vec![],
                possible_model_call: false,
                deterministic: false,
            },
            Arc::new(FailingHook(failing.clone())),
        ))
        .unwrap();
    (hooks, registration, failing)
}

/// stop_unit at the real production boundaries. A stopped
/// BeforeInference dispatch submits nothing to the broker and the step stays
/// Preparing; a stopped BeforeOperation dispatch leaves the head, ledger
/// record and outbox untouched. In both cases the durable step keeps its
/// frozen evidence: changing the graph cannot authorize the old seal, while
/// recovery of the same handler may complete the original recorded result.
#[tokio::test]
async fn stop_unit_boundaries_leave_recoverable_step_state() {
    let (dir, store, agent) = fixture();

    // Pre-dispatch boundary: S0 seals, the stop_unit hook runs, and the error
    // is returned before the broker is even consulted (none is attached).
    let (hooks, registration, _) = stop_registry(HookPointId::SUBJECT_BEFORE_INFERENCE);
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_hooks(Arc::new(hooks));
    let cancel = tokio_util::sync::CancellationToken::new();
    let error = execute_step(
        1,
        &[message("stopped before dispatch")],
        &mut subject,
        &cancel,
    )
    .await
    .err()
    .expect("a stopped dispatch must not reach broker admission");
    assert!(error.to_string().contains("stopped the unit"));
    assert_eq!(subject.step.state, SubjectStepState::Preparing);
    assert!(subject.step.active_request_id.is_none());
    let (head, step) = store.load_subject(agent).unwrap();
    assert_eq!(head.committed_step_no, 0);
    assert_eq!(step.state, SubjectStepState::Preparing);
    assert!(step.active_request_id.is_none());
    // Withdrawing a sealed handler cannot turn its failed decision into
    // permission to dispatch the old seal. The inputs are planned again as a
    // new step, which the hooks of the current graph decide on.
    subject
        .hooks
        .as_ref()
        .unwrap()
        .unregister(&registration)
        .unwrap();
    cancel.cancel();
    assert!(execute_step(1, &[], &mut subject, &cancel).await.unwrap().is_none());
    assert_ne!(subject.step.step_id, step.step_id);
    assert!(subject.step.input_plan_ref.is_none());
    assert!(
        store
            .subject_request_attempts_for_step(agent, step.step_id)
            .unwrap()
            .is_empty()
    );
    assert_eq!(subject.step.state, SubjectStepState::Planned);
    drop(subject);
    drop(store);
    std::fs::remove_dir_all(&dir).unwrap();

    // Pre-commit boundary: a recorded result is already durable; the stopped
    // BeforeOperation dispatch prevents the decision seal, head advance and
    // outbox publication, and the step remains ResultRecorded.
    let (dir, store, agent) = fixture();
    let (hooks, _registration, failing) = stop_registry(HookPointId::SUBJECT_BEFORE_OPERATION);
    let (outbox_tx, mut outbox_rx) = tokio::sync::broadcast::channel(4);
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_hooks(Arc::new(hooks))
        .with_outbox(outbox_tx);
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel(); // seal S0 without a broker; dispatch boundary is never reached
    execute_step(
        1,
        &[message("stopped before commit")],
        &mut subject,
        &cancel,
    )
    .await
    .unwrap();
    let step_id = record_result(&store, &mut subject, "ledger-visible thought");
    let error = execute_step(
        1,
        &[],
        &mut subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .expect_err("a stopped dispatch must not reach S1 commit");
    assert!(error.to_string().contains("stopped the unit"));
    let (head, step) = store.load_subject(agent).unwrap();
    assert_eq!(head.committed_step_no, 0, "no head advance");
    assert_eq!(step.state, SubjectStepState::ResultRecorded);
    assert!(step.decision_ref.is_none() && step.commit_ref.is_none());
    assert!(
        matches!(
            outbox_rx.try_recv(),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty)
        ),
        "nothing is published for a step that never committed"
    );
    // Recoverable under the SAME graph once the external failure clears:
    // commit the original recorded result without invoking the model again.
    failing.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(
        execute_step(
            1,
            &[],
            &mut subject,
            &tokio_util::sync::CancellationToken::new()
        )
        .await
        .unwrap()
        .is_some()
    );
    let (head, _) = store.load_subject(agent).unwrap();
    assert_eq!(head.committed_step_no, 1);
    let published = outbox_rx.try_recv().unwrap();
    assert_eq!(published.step_id, step_id);
    assert_eq!(published.text, "ledger-visible thought");
    drop(subject);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

/// A runtime error that stops the loop commits as a durable
/// `runtime_error` fact in the subject's own raw session, readable after the
/// loop is gone. A malformed durable inbox row is the failure trigger.
#[tokio::test]
async fn subject_loop_error_is_journaled_as_runtime_error_fact() {
    let (dir, store, agent) = fixture();
    // Durable input the Planned loop drains but cannot parse: the loop fails,
    // and the failure itself must become a fact rather than only a warn!.
    let mut batch = shenko_types::store::WriteBatch::new();
    batch
        .inbox_event_upserts
        .push(shenko_types::store::RawInboxEvent {
            event_id: EntityId::new(),
            agent_id: agent,
            source: "playground".into(),
            kind: "playground".into(),
            payload_json: "{ not json".into(),
            received_at_ms: 0,
        });
    store.commit(batch).unwrap();

    let result = super::run_subject_loop(
        state(store.clone(), agent).unwrap(),
        tokio_util::sync::CancellationToken::new(),
    )
    .await;
    assert!(
        result.is_err(),
        "a malformed durable input must stop the loop"
    );

    let (head, _) = store.load_subject(agent).unwrap();
    let session_id = EntityId(head.branch_id.0);
    let events = store
        .list_session_events(
            session_id,
            &shenko_store::SessionEventFilter {
                from_seq: 0,
                to_seq: i64::MAX,
                limit: 20,
                event_types: vec![shenko_store::RUNTIME_ERROR_EVENT_TYPE.to_owned()],
                roles: vec![],
            },
        )
        .unwrap();
    // The loop's own stop is one durable runtime_error fact. Other facts may
    // share the type (an undecodable input is journaled as its own cause,
    // X11), so what is pinned here is the loop's fact, not the total
    // number of runtime errors in the session.
    let loop_facts: Vec<serde_json::Value> = events
        .iter()
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .filter(|data| data["kind"] == "subject_loop")
        .collect();
    assert_eq!(loop_facts.len(), 1, "the loop's stop is journaled once");
    let data = &loop_facts[0];
    assert_eq!(data["v"], 1);
    assert_eq!(data["step_no"], 1);
    assert!(
        data["message"]
            .as_str()
            .unwrap()
            .contains("subject loop stopped on error")
    );
    assert_eq!(data["journal_dropped_total"], 0);
    drop(store);
    std::fs::remove_dir_all(dir).unwrap();

    // Exercise the actual Store/loop boundary when cancellation arrives
    // inside an admitted pass. A source refusal grants no authority; only
    // the same writer's typed ordinary closure may finish without an error
    // journal. External fencing remains an error even with the token set.
    struct BoundaryRefusal {
        attached: std::sync::atomic::AtomicBool,
        stop: tokio_util::sync::CancellationToken,
        writer: EntityId,
        ordinary: bool,
    }
    struct NoGrant;
    impl shenko_types::authority::CommitAuthorityGuard for NoGrant {
        fn stamp(&self) -> Option<&shenko_types::authority::CommitAuthorityStamp> {
            None
        }
    }
    impl shenko_types::authority::CommitAuthorityProvider for BoundaryRefusal {
        fn source_id(&self) -> &str {
            "fixture:stop-boundary"
        }
        fn prepare(
            &self,
            _: &shenko_types::authority::CommitAdmission,
        ) -> Result<Option<shenko_types::authority::CommitAuthorityGrant>, ShenkoError> {
            self.acquire(None).map(|_| None)
        }
        fn acquire(
            &self,
            _: Option<&shenko_types::authority::CommitAuthorityGrant>,
        ) -> Result<Box<dyn shenko_types::authority::CommitAuthorityGuard>, ShenkoError> {
            if !self
                .attached
                .swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                return Ok(Box::new(NoGrant));
            }
            self.stop.cancel();
            Err(if self.ordinary {
                ShenkoError::RuntimeAdmissionClosed {
                    writer_incarnation: self.writer,
                }
            } else {
                shenko_types::authority::authority_fenced("external source changed during stop")
            })
        }
    }
    for ordinary in [true, false] {
        let (dir, store, agent) = fixture();
        let subject = state(store.clone(), agent).unwrap();
        let before = serde_json::to_value(store.load_subject(agent).unwrap()).unwrap();
        let stop = tokio_util::sync::CancellationToken::new();
        store
            .attach_commit_authority(Arc::new(BoundaryRefusal {
                attached: std::sync::atomic::AtomicBool::new(false),
                stop: stop.clone(),
                writer: store.capabilities().incarnation,
                ordinary,
            }))
            .unwrap();
        let result = super::run_subject_loop(subject, stop.clone()).await;
        assert!(
            stop.is_cancelled(),
            "the refusal must happen inside the running loop"
        );
        assert_eq!(result.is_ok(), ordinary, "{result:?}");
        assert!(store.ledger.writer_is_open());
        assert_eq!(
            serde_json::to_value(store.load_subject(agent).unwrap()).unwrap(),
            before
        );
        let (head, step) = store.load_subject(agent).unwrap();
        assert!(
            store
                .subject_request_attempts_for_step(agent, step.step_id)
                .unwrap()
                .is_empty()
        );
        let facts = store
            .list_session_events(
                EntityId(head.branch_id.0),
                &shenko_store::SessionEventFilter {
                    from_seq: 0,
                    to_seq: i64::MAX,
                    limit: 20,
                    event_types: vec![shenko_store::RUNTIME_ERROR_EVENT_TYPE.to_owned()],
                    roles: vec![],
                },
            )
            .unwrap();
        let errors: Vec<serde_json::Value> = facts
            .iter()
            .filter_map(|event| serde_json::from_str(&event.data).ok())
            .filter(|data: &serde_json::Value| data["kind"] == "subject_loop")
            .collect();
        assert_eq!(errors.len(), usize::from(!ordinary));
        if !ordinary {
            assert_eq!(
                errors[0]["extra"]["error"]["code"],
                "runtime_authority_fenced"
            );
        }
        drop(store);
        std::fs::remove_dir_all(dir).unwrap();
    }
}

/// The loop's real reporting path must retain cleanup failures as structured
/// facts, even though the original typed error's Display omits its details.
#[test]
fn broker_admission_error_journal_preserves_primary_and_cleanup_errors() {
    use shenko_types::error::{ErrorScope, ProtocolError, RetryStrategy};

    let (dir, store, agent) = fixture();
    let subject = state(store.clone(), agent).unwrap();
    let session_id = EntityId(subject.head.branch_id.0);
    let request_id = EntityId::new();
    let operation_id = EntityId::new();
    let commit_ref = subject.head.committed_at;
    let primary = "broker admission failed: accounting is unavailable";
    let recovery = "unknown charge restoration failed: accounting mutex poisoned";
    let retry_record = "retry evidence could not commit: step revision changed";
    let error = ProtocolError::new(
        "BROKER_ADMISSION_REJECTED",
        ErrorScope::Request,
        RetryStrategy::AfterReconcile,
    )
    .with_operation(operation_id)
    .with_commit(commit_ref)
    .with_details(serde_json::json!({
        "request_id": request_id,
        "admission_error": primary,
        "outcome": "unknown",
        "unknown_charge_restored": false,
        "recovery_error": recovery,
        "retry_record_error": retry_record,
    }))
    .into();

    super::journal_subject_loop_error(&subject, &error, None);
    assert_eq!(store.error_journal_dropped(), 0);
    drop(subject);
    drop(store);

    // Read the committed runtime-error fact through the same durable reader
    // used by errors.read, after reopening the store that owns the session.
    let reopened = Store::open(dir.join("store.db"), dir.join("cas")).unwrap();
    let events = reopened
        .list_session_events(
            session_id,
            &shenko_store::SessionEventFilter {
                from_seq: 0,
                to_seq: i64::MAX,
                limit: 20,
                event_types: vec![shenko_store::RUNTIME_ERROR_EVENT_TYPE.to_owned()],
                roles: vec![],
            },
        )
        .unwrap();
    assert_eq!(events.len(), 1);
    let data: serde_json::Value = serde_json::from_str(&events[0].data).unwrap();
    assert_eq!(data["kind"], "subject_loop");
    assert_eq!(data["step_no"], 1);
    assert_eq!(data["journal_dropped_total"], 0);
    assert_eq!(
        data["message"],
        format!("subject loop stopped on error: {error}: {primary}")
    );
    let protocol = &data["extra"]["error"];
    assert_eq!(protocol["code"], "BROKER_ADMISSION_REJECTED");
    assert_eq!(protocol["scope"], "request");
    assert_eq!(protocol["retry"], "after_reconcile");
    assert_eq!(protocol["operation_id"], operation_id.to_string());
    assert_eq!(
        protocol["commit_ref"],
        serde_json::to_value(commit_ref).unwrap()
    );
    let details = &protocol["details"];
    assert_eq!(details["request_id"], request_id.to_string());
    assert_eq!(details["admission_error"], primary);
    assert_eq!(details["outcome"], "unknown");
    assert_eq!(details["unknown_charge_restored"], false);
    assert_eq!(details["recovery_error"], recovery);
    assert_eq!(details["retry_record_error"], retry_record);
    drop(reopened);
    std::fs::remove_dir_all(dir).unwrap();
}

/// One admitted input this build cannot decode is a durable FACT, not a
/// licence to stop the subject (X11): the row stays pending with
/// its identity, the skip is journaled once, and the readable input beside it
/// still reaches a sealed S0.
#[tokio::test]
async fn undecodable_admitted_input_does_not_block_unrelated_subject_work() {
    use shenko_store::InboxAdmission;

    let (dir, store, agent) = fixture();
    // A newer producer version admitted an event kind this build does not
    // know. Admission is the durable fact; decoding is a later reader's work.
    let future_id = EntityId::new();
    let future = serde_json::json!({
        "event_id": future_id,
        "kind": "future_kind",
        "source": "web_ui",
        "payload": {"content": "from a newer producer"},
        "created_at": chrono::Utc::now(),
    });
    assert_eq!(
        store
            .admit_inbox_event(future_id, agent, "future_kind", "web_ui", &future)
            .unwrap(),
        InboxAdmission::Inserted
    );
    let readable = message("当前版本能读的输入");
    admit_web_event(&store, agent, "readable-after-undecodable", &readable);

    let subject = state(store.clone(), agent).unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        super::run_subject_loop(subject, tokio_util::sync::CancellationToken::new()),
    )
    .await
    .expect("an undecodable admitted row must not wedge the loop");
    // There is no broker in this fixture: the one real S0 seals and stops at
    // that prerequisite, which is the same boundary the readable-backlog
    // fixture asserts.
    assert!(result.is_err());

    // Unrelated work continued: the readable input reached the sealed S0.
    let (head, step) = store.load_subject(agent).unwrap();
    let sealed = super::frozen_input(&store, &step).unwrap();
    assert_eq!(sealed.events.len(), 1);
    assert_eq!(sealed.events[0].event_id, readable.event_id);

    // The undecodable row is preserved, unconsumed, with its identity intact.
    let pending = store.pending_inbox_events(agent, 64).unwrap();
    assert!(
        pending.iter().any(|(event_id, _)| *event_id == future_id),
        "an undecodable admitted input must stay durable: {pending:?}"
    );

    // The skip is a durable runtime fact naming the row it left untouched.
    let session = EntityId(head.branch_id.0);
    let journaled: Vec<serde_json::Value> = store
        .session_events_range(session, 1, i64::MAX)
        .unwrap()
        .iter()
        .map(|event| serde_json::from_str(&event.data).unwrap())
        .filter(|event: &serde_json::Value| event["kind"] == "undecodable_inbox_input")
        .collect();
    assert_eq!(
        journaled.len(),
        1,
        "the skip is journaled once, not per poll"
    );
    assert!(
        journaled[0]["message"]
            .as_str()
            .unwrap()
            .contains(&future_id.to_string()),
        "the skip names the row it left untouched: {}",
        journaled[0]["message"]
    );

    drop(store);
    std::fs::remove_dir_all(dir).unwrap();
}

/// AW13: an input the subject did not decide stays UNDECIDED — the harness
/// does not settle it for the subject, and the input keeps coming back.
#[test]
fn an_unmentioned_input_is_recorded_as_not_acted_on() {
    let event = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "这条我还没想好"}),
        source: "napcat".into(),
        created_at: chrono::Utc::now(),
    };
    let other = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        ..event.clone()
    };
    let mut authored = std::collections::HashMap::new();
    authored.insert(
        other.event_id,
        EventDisposition {
            event_id: other.event_id,
            disposition: Disposition::Acknowledged,
            reason: None,
            priority: None,
            review_after: None,
        },
    );
    let dispositions = crate::loop_runner::dispositions_for_events(
        &[event.clone(), other.clone()],
        &mut authored,
        None,
        |_| false,
        &std::collections::HashMap::new(),
    );
    assert_eq!(dispositions.len(), 2);
    let undecided = dispositions
        .iter()
        .find(|disposition| disposition.event_id == event.event_id)
        .expect("the unmentioned event is disposed too");
    assert_eq!(
        undecided.disposition,
        Disposition::Deferred,
        "an input the subject did not mention is recorded as not acted on, \
         never as acknowledged by the harness"
    );
    assert!(
        undecided.reason.is_some(),
        "the record says why: the subject did not act on it"
    );
    let decided = dispositions
        .iter()
        .find(|disposition| disposition.event_id == other.event_id)
        .expect("the authored event is disposed");
    assert_eq!(
        decided.disposition,
        Disposition::Acknowledged,
        "the model's own word about an event wins"
    );
}

/// Commit one real S1 step that carries an attention policy.
///
/// The policy is written by the same path production uses: the decision is
/// committed with the head, and the store writes the policy in that
/// transaction. A test that reached for a private table would prove nothing
/// about the contract the subject actually uses.
async fn commit_attention_policy(
    subject: &mut SubjectLoopState,
    event: &shenko_types::inbox::InboxEvent,
    policy: AttentionPolicy,
) {
    commit_step_with_policy(subject, event, policy, vec![]).await
}

/// Commit one real S1 step carrying an attention policy and any policy
/// intents the subject asked for.
async fn commit_step_with_policy(
    subject: &mut SubjectLoopState,
    event: &shenko_types::inbox::InboxEvent,
    attention: AttentionPolicy,
    policy_intents: Vec<PolicyIntent>,
) {
    let store = Arc::clone(&subject.store);
    let close = tokio_util::sync::CancellationToken::new();
    close.cancel();
    execute_step(subject.step.step_no, &[event.clone()], subject, &close)
        .await
        .unwrap();
    let head = subject.head.clone();
    // A real `[dnd]` control line: the grammar is one JSON object, and an
    // `off` decision names the silenced sources and a review time. It is
    // recorded as the native tool call a provider would have returned, and
    // the decision is decoded by the real S1 parser for this native step.
    let raw = format!(
        "[dnd] {}",
        serde_json::json!({
            "state": match attention.state {
                AttentionState::Off => "off",
                AttentionState::Active => "active",
            },
            "phase": attention.phase,
            "sources": attention.sources,
            "tasks": attention.tasks,
            "penetration": attention.penetration,
            "reason": attention.reason,
            "review_after": attention.review_after,
        })
    );
    record_result(&store, subject, &raw);
    let mut step = subject.step.clone();
    let output = recorded_decision_output(&store, subject);
    let next = EntityId::new();
    let decision = StepDecision {
        schema_version: 8,
        step_id: step.step_id,
        output,
        identity_intent: None,
        input_plan_ref: step.input_plan_ref.clone().unwrap(),
        model_result_ref: step.model_result_ref.clone(),
        applied_steering_refs: vec![],
        event_dispositions: vec![],
        delegated_task_intents: vec![],
        child_dialogue_intents: vec![],
        memory_intents: vec![],
        publication_intents: vec![],
        pending_obligations: vec![],
        attention_policy: Some(attention),
        policy_intents,
        evidence_refs: vec![],
        unknown_acknowledgements: vec![],
        successor_step_id: next,
    };
    step.state = SubjectStepState::Committed;
    step.record_revision = RecordRevision(4);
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
    store
        .commit_step_and_advance_head(&step, &head, next)
        .unwrap();
    let (head, successor) = store.load_subject(subject.agent_id).unwrap();
    subject.head = head;
    subject.step = successor;
}

async fn commit_tools(
    store: &Arc<Store>,
    subject: &mut SubjectLoopState,
    seq: u64,
    events: &[shenko_types::inbox::InboxEvent],
    text: &str,
    calls: &[(&str, serde_json::Value)],
) -> EntityId {
    let stop = tokio_util::sync::CancellationToken::new();
    stop.cancel();
    execute_step(seq, events, subject, &stop).await.unwrap();
    let request = super::frozen_input(store, &subject.step)
        .unwrap()
        .request_id;
    let body = chat_body(text, calls);
    record_result_with_response(store, subject, text, &body);
    execute_step(
        seq,
        &[],
        subject,
        &tokio_util::sync::CancellationToken::new(),
    )
    .await
    .unwrap()
    .expect("原生工具决定应提交 S1");
    request
}

#[tokio::test]
async fn priority_deferral_receipt_reports_the_committed_review_time() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let first = message("按默认节奏复查");
    let second = message("按指定时间复查");
    let start = chrono::Utc::now();
    let explicit = start + chrono::Duration::minutes(8);
    let calls = [
        ("dispose", serde_json::json!({"event_id":first.event_id, "disposition":"deferred",
            "reason":"等候更多信息", "priority":"high"})),
        ("dispose", serde_json::json!({"event_id":second.event_id, "disposition":"deferred",
            "reason":"稍后处理", "priority":"normal", "review_after":explicit})),
    ];
    commit_tools(&store, &mut subject, 1, &[first, second], "", &calls).await;
    let events = store.session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)?;
    let mut times = Vec::new();
    for event in events.iter().filter(|event| event.event_type == "tool_result") {
        let row: serde_json::Value = serde_json::from_str(&event.data)?;
        let receipt = &row["evidence"];
        assert_eq!(receipt["review_at"], receipt["disposition"]["review_after"]);
        times.push(serde_json::from_value::<chrono::DateTime<chrono::Utc>>(receipt["review_at"].clone())?);
    }
    assert_eq!(times.len(), 2);
    let cadence = chrono::Duration::seconds(20);
    assert!((start + cadence..=chrono::Utc::now() + cadence).contains(&times[0]));
    assert_eq!(times[1], explicit);
    Ok(())
}

/// AW14: the subject's own attention decision holds a source out of the
/// window, and the held fact is kept rather than dropped.
#[tokio::test]
async fn a_paused_source_is_held_out_of_the_window() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let event = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "群里在叫我"}),
        source: "napcat".into(),
        created_at: chrono::Utc::now(),
    };
    // No policy yet: the event enters the window.
    let kept = crate::loop_runner::hold_paused_sources(&mut subject, vec![event.clone()]).unwrap();
    assert_eq!(kept.len(), 1, "without a pause the event enters the window");

    // A pause over that source: the event does not enter the window, and the
    // fact is held instead of dropped.
    let review_after = chrono::Utc::now() + chrono::Duration::minutes(10);
    commit_tools(&store, &mut subject, 1, &[], "", &[("dnd", serde_json::json!({
        "state":"off", "sources":["napcat"], "reason":"这一类先放着", "review_after":review_after
    }))]).await;
    let kept = crate::loop_runner::hold_paused_sources(&mut subject, vec![event.clone()]).unwrap();
    assert!(kept.is_empty(), "a paused source does not enter the window");
    assert_eq!(
        store.inbox_event_original(agent, event.event_id)?.as_ref(),
        Some(&event)
    );
    assert!(
        store.pending_inbox_events(agent, 1)?.is_empty(),
        "a paused source is excluded before the bounded selection"
    );
    assert!(crate::loop_runner::hold_paused_sources(&mut subject, vec![event.clone()])?.is_empty());
    let live = shenko_types::inbox::InboxEvent {
        source: "web_ui".into(),
        event_id: EntityId::new(),
        ..event.clone()
    };
    store.retain_inbox_event(agent, &live)?;
    assert_eq!(store.pending_inbox_events(agent, 1)?[0].0, live.event_id);
    Ok(())
}

/// 真正 pending 但被 DND 藏在受限 pending 页面之外的事件并没有结算。
/// 未选中的 `[dispose]` 必须开启纠错，不能被当作冗余决定静默丢弃。
#[tokio::test]
async fn a_dnd_hidden_pending_event_is_not_treated_as_already_settled() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let event = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "群里在叫我"}),
        source: "napcat".into(),
        created_at: chrono::Utc::now(),
    };
    store.retain_inbox_event(agent, &event)?;
    let step_id = subject.step.step_id;
    commit_attention_policy(
        &mut subject,
        &event,
        AttentionPolicy {
            intent_id: EntityId::new(),
            state: AttentionState::Off,
            phase: None,
            sources: vec!["napcat".to_string()],
            tasks: vec![],
            penetration: None,
            reason: "这一类先放着".into(),
            review_after: Some(chrono::Utc::now() + chrono::Duration::minutes(10)),
            created_step_id: step_id,
        },
    )
    .await;
    assert!(store.pending_inbox_events(agent, 64 * 16)?.is_empty());
    assert_eq!(store.inbox_event_original(agent, event.event_id)?.as_ref(), Some(&event));
    assert!(store.event_disposition_commit(agent, event.event_id)?.is_none());

    let close = tokio_util::sync::CancellationToken::new();
    close.cancel();
    execute_step(2, &[], &mut subject, &close).await?;
    let raw = format!(
        "[dispose] {}",
        serde_json::json!({
            "event_id": event.event_id,
            "disposition": "acknowledged",
            "reason": "不能确认已经处理"
        })
    );
    let rejected_id = record_result(&store, &mut subject, &raw);
    assert!(execute_step(2, &[], &mut subject, &tokio_util::sync::CancellationToken::new())
        .await?
        .is_none());
    assert_eq!(subject.head.committed_step_no, 1, "the unselected disposition did not commit");
    assert!(store.event_disposition_commit(agent, event.event_id)?.is_none());
    assert!(store.inbox_event_original(agent, event.event_id)?.is_some());
    let retired = store.get_step(&subject.head.branch_id, rejected_id)?.unwrap();
    assert_eq!(retired.state, SubjectStepState::Retired);
    let rejection: ControlOutputRejection = serde_json::from_slice(
        &super::read_sealed(&store, retired.retry_reason_ref.as_ref().unwrap())?,
    )?;
    assert_eq!(rejection.error.code, "CONTROL_PROTOCOL_INVALID");
    assert_eq!(
        rejection.error.details["reason"],
        "disposition names an event that was not selected into this step"
    );
    Ok(())
}

/// AW14: a pause whose review time has passed is over — the source is not
/// held any more, and the fact comes back into the window.
#[tokio::test]
async fn a_pause_that_ended_releases_the_held_fact() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let event = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "群里在叫我"}),
        source: "napcat".into(),
        created_at: chrono::Utc::now(),
    };
    let review_after = chrono::Utc::now() - chrono::Duration::minutes(1);
    commit_tools(&store, &mut subject, 1, &[], "", &[("dnd", serde_json::json!({
        "state":"off", "sources":["napcat"], "reason":"这一类先放着", "review_after":review_after
    }))]).await;
    let kept = crate::loop_runner::hold_paused_sources(&mut subject, vec![event.clone()]).unwrap();
    assert_eq!(
        kept.len(),
        1,
        "an ended pause does not hold the source any more"
    );
    assert_eq!(kept[0].event_id, event.event_id);
    store.retain_inbox_event(agent, &event)?;
    assert!(
        store
            .pending_inbox_events(agent, 8)?
            .iter()
            .any(|(event_id, _)| *event_id == event.event_id)
    );
    Ok(())
}

#[tokio::test]
async fn dnd_phases_task_scope_and_penetration_are_durable() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let task_a = EntityId::new();
    let task_b = EntityId::new();
    let authoring = || shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({"task_id": task_a}),
        source: "napcat".into(),
        created_at: chrono::Utc::now(),
    };
    let event = |source: &str, task_id| shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        // A real task_result is already durable in the internal native T2
        // lane. These synthetic scope fixtures use an admissible envelope so
        // the hold path can retain them without impersonating that lane.
        kind: shenko_types::inbox::InboxEventKind::SystemEvent,
        payload: serde_json::json!({"task_id": task_id}),
        source: source.into(),
        created_at: chrono::Utc::now(),
    };
    let held = event("napcat", task_a);
    let other_task = event("napcat", task_b);
    let penetrated = event("web_ui", task_a);
    let policy = AttentionPolicy {
        intent_id: EntityId::new(),
        state: AttentionState::Off,
        phase: Some(AttentionPhase::Proposed),
        sources: vec!["napcat".into(), "web_ui".into()],
        tasks: vec![task_a],
        penetration: Some(AttentionPenetration {
            sources: vec!["web_ui".into()],
            tasks: vec![],
        }),
        reason: "先提议保护这个任务".into(),
        review_after: Some(chrono::Utc::now() + chrono::Duration::minutes(10)),
        created_step_id: subject.step.step_id,
    };
    commit_attention_policy(&mut subject, &authoring(), policy).await;
    let kept = crate::loop_runner::hold_paused_sources(
        &mut subject,
        vec![held.clone(), other_task.clone(), penetrated.clone()],
    )?;
    assert_eq!(
        kept.len(),
        3,
        "a proposal does not silently become active DND"
    );

    let policy = AttentionPolicy {
        intent_id: EntityId::new(),
        state: AttentionState::Off,
        phase: Some(AttentionPhase::Active),
        sources: vec!["napcat".into(), "web_ui".into()],
        tasks: vec![task_a],
        penetration: Some(AttentionPenetration {
            sources: vec!["web_ui".into()],
            tasks: vec![],
        }),
        reason: "主体接受保护这个任务".into(),
        review_after: Some(chrono::Utc::now() + chrono::Duration::minutes(10)),
        created_step_id: subject.step.step_id,
    };
    commit_attention_policy(&mut subject, &authoring(), policy).await;
    let kept = crate::loop_runner::hold_paused_sources(
        &mut subject,
        vec![held.clone(), other_task.clone(), penetrated.clone()],
    )?;
    assert_eq!(
        kept.iter().map(|event| event.event_id).collect::<Vec<_>>(),
        vec![other_task.event_id, penetrated.event_id]
    );
    assert_eq!(
        store.inbox_event_original(agent, held.event_id)?.as_ref(),
        Some(&held)
    );
    assert!(
        store
            .pending_inbox_events(agent, 8)?
            .iter()
            .all(|(id, _)| *id != held.event_id)
    );
    let current = store
        .current_subject_attention(agent)?
        .context("active attention policy is durable")?;
    assert_eq!(current.phase, Some(AttentionPhase::Active));
    assert_eq!(current.tasks, vec![task_a]);
    assert_eq!(
        current
            .penetration
            .context("active policy keeps its penetration rule")?
            .sources,
        vec!["web_ui".to_string()]
    );

    let policy = AttentionPolicy {
        intent_id: EntityId::new(),
        state: AttentionState::Active,
        phase: Some(AttentionPhase::Ending),
        sources: vec!["napcat".into(), "web_ui".into()],
        tasks: vec![task_a],
        penetration: None,
        reason: "主体结束保护".into(),
        review_after: None,
        created_step_id: subject.step.step_id,
    };
    commit_attention_policy(&mut subject, &authoring(), policy).await;
    let kept = crate::loop_runner::hold_paused_sources(
        &mut subject,
        vec![held.clone(), other_task.clone(), penetrated.clone()],
    )?;
    assert_eq!(kept.len(), 3, "ending releases the held scope");
    assert!(
        store
            .pending_inbox_events(agent, 8)?
            .iter()
            .any(|(id, _)| *id == held.event_id)
    );

    let reopened = Store::open(dir.join("store.db"), dir.join("cas"))?;
    let current = reopened
        .current_subject_attention(agent)?
        .context("ending policy survives reopen")?;
    assert_eq!(current.phase, Some(AttentionPhase::Ending));
    assert_eq!(current.tasks, vec![task_a]);
    Ok(())
}

#[test]
fn dnd_phase_grammar_distinguishes_proposal_active_ending_and_invalid_scope() -> anyhow::Result<()>
{
    let review = (chrono::Utc::now() + chrono::Duration::minutes(5)).to_rfc3339();
    let proposed = serde_json::json!({
        "state":"off", "phase":"proposed", "sources":["napcat"],
        "reason":"protect a stalled child", "review_after":review.clone(),
    });
    assert_eq!(
        crate::authored_controls::parse_dnd(&proposed.to_string(), 1)?.phase,
        Some(AttentionPhase::Proposed)
    );
    let ending = serde_json::json!({
        "state":"active", "phase":"ending", "reason":"release the held scope",
    });
    assert_eq!(
        crate::authored_controls::parse_dnd(&ending.to_string(), 1)?.phase,
        Some(AttentionPhase::Ending)
    );
    let contradictory = serde_json::json!({
        "state":"active", "phase":"active", "sources":["napcat"],
        "reason":"contradiction", "review_after":review,
    });
    assert!(crate::authored_controls::parse_dnd(&contradictory.to_string(), 1).is_err());
    let empty_penetration = serde_json::json!({
        "state":"active", "phase":"off", "reason":"done",
        "penetration":{"sources":[],"tasks":[]},
    });
    assert!(crate::authored_controls::parse_dnd(&empty_penetration.to_string(), 1).is_err());
    Ok(())
}

#[test]
fn task_cancel_grammar_requires_a_real_task_and_reason() -> anyhow::Result<()> {
    let task_id = EntityId::new();
    let valid = serde_json::json!({"task_id":task_id,"reason":"stop spawning new work"});
    assert_eq!(
        crate::authored_controls::parse_task_cancel(&valid.to_string(), 1)?.task_id,
        task_id
    );
    let nil = serde_json::json!({"task_id":EntityId::nil(),"reason":"invalid"});
    assert!(crate::authored_controls::parse_task_cancel(&nil.to_string(), 1).is_err());
    let blank = serde_json::json!({"task_id":task_id,"reason":" "});
    assert!(crate::authored_controls::parse_task_cancel(&blank.to_string(), 1).is_err());
    Ok(())
}

/// AW14/R108: expiry is one durable `dnd.ended` fact. It snapshots the
/// originals held during the decision, keeps them pending, and is not
/// duplicated by another poll or a reopen.
#[tokio::test]
async fn an_expired_pause_emits_one_durable_summary_without_acknowledging_inputs()
-> anyhow::Result<()> {
    use shenko_types::inbox::{DND_ENDED_KIND, SUBJECT_ATTENTION_SOURCE};

    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let authoring = message("先安静十分钟");
    let review_after = chrono::Utc::now() + chrono::Duration::seconds(2);
    let arguments = serde_json::json!({"state":"off", "sources":["napcat"],
        "reason":"集中处理当前任务", "review_after":review_after});
    let request_id = commit_tools(
        &store,
        &mut subject,
        1,
        &[authoring],
        "",
        &[("dnd", arguments.clone())],
    )
    .await;
    let intent_id = shenko_types::output::ProviderToolCall {
        id: "call_0".into(),
        name: "dnd".into(),
        arguments: arguments.to_string(),
    }
    .action_id(request_id);
    let held = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({
            "v": 1,
            "text": "期间消息",
            "attachments": [{"id": "image-1", "kind": "image"}],
        }),
        source: "napcat".into(),
        created_at: chrono::Utc::now(),
    };
    store.retain_inbox_event(agent, &held)?;
    assert!(
        store
            .pending_inbox_events(agent, 8)?
            .iter()
            .all(|(event_id, _)| *event_id != held.event_id)
    );

    tokio::time::sleep(std::time::Duration::from_millis(2200)).await;
    assert!(crate::loop_runner::hold_paused_sources(&mut subject, Vec::new())?.is_empty());
    let expiry_id = EntityId::derived(
        "subject-attention/dnd-ended/v1",
        format!("{agent}:{intent_id}").as_bytes(),
    );
    let expiry = store
        .inbox_event_original(agent, expiry_id)?
        .expect("expiry notice is durable");
    assert_eq!(
        expiry.kind,
        shenko_types::inbox::InboxEventKind::SystemEvent
    );
    assert_eq!(expiry.source, SUBJECT_ATTENTION_SOURCE);
    assert_eq!(expiry.payload["kind"], DND_ENDED_KIND);
    assert_eq!(expiry.payload["policy_intent_id"], intent_id.to_string());
    assert_eq!(expiry.payload["count"], 1);
    assert_eq!(expiry.payload["source_counts"]["napcat"], 1);
    assert_eq!(expiry.payload["attachment_count"], 1);
    assert_eq!(expiry.payload["attachment_events"], 1);
    assert_eq!(
        expiry.payload["range"]["oldest_event_id"],
        held.event_id.to_string()
    );
    assert_eq!(
        expiry.payload["range"]["newest_event_id"],
        held.event_id.to_string()
    );
    assert_eq!(expiry.payload["range"]["limit"], 32);
    assert_eq!(
        store.inbox_event_original(agent, held.event_id)?.as_ref(),
        Some(&held)
    );

    assert!(crate::loop_runner::hold_paused_sources(&mut subject, Vec::new())?.is_empty());
    assert_eq!(
        store.inbox_event_original(agent, expiry_id)?.as_ref(),
        Some(&expiry)
    );
    let pending = store.pending_inbox_events(agent, 8)?;
    assert!(pending.iter().any(|(event_id, _)| *event_id == expiry_id));
    assert!(
        pending
            .iter()
            .any(|(event_id, _)| *event_id == held.event_id)
    );
    let page = store.inbox_events_after(agent, Some(held.event_id), 1)?;
    assert_eq!(page.len(), 1);
    assert_eq!(page[0].0, expiry_id);
    assert!(
        store
            .inbox_events_after(agent, Some(expiry_id), 1)?
            .is_empty()
    );
    assert!(
        store
            .inbox_events_after(agent, Some(EntityId::new()), 1)
            .is_err()
    );
    Ok(())
}

/// G57: the subject's own policy request is a real, visible fact — not a
/// silent block. The request is recorded, the installation says plainly that
/// it has no dispatcher for it, and the subject sees that in its next step.
#[tokio::test]
async fn a_policy_request_is_unbound_and_visible_not_blocked() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let event = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "把更多算力分给探索任务"}),
        source: "napcat".into(),
        created_at: chrono::Utc::now(),
    };
    let spec = serde_json::json!({"kind":"resource_share", "description":"把更多算力分给探索任务"});
    let request_id = commit_tools(
        &store,
        &mut subject,
        1,
        &[event],
        "",
        &[("policy", spec.clone())],
    )
    .await;
    let intent_id = shenko_types::output::ProviderToolCall {
        id: "call_0".into(),
        name: "policy".into(),
        arguments: spec.to_string(),
    }
    .action_id(request_id);

    // The request is durable and names the gap.
    let unbound = store.unbound_subject_intents(agent, 8).unwrap();
    assert_eq!(unbound.len(), 1, "the policy request is one durable fact");
    assert_eq!(unbound[0].intent_id, intent_id);
    assert_eq!(unbound[0].kind, "policy");
    // The state keeps its established meaning (nothing was dispatched, so the
    // effect is unknown); what changed is that the reason says what is
    // missing and the subject can see the list.
    assert_eq!(unbound[0].state, "blocked");
    assert!(
        unbound[0]
            .result_ref
            .as_deref()
            .unwrap_or_default()
            .contains("capability not installed"),
        "the gap says what is missing: {:?}",
        unbound[0].result_ref
    );

    // And the subject sees it: the next step's material names the gap.
    let mut prompt = crate::loop_runner::SystemPrompt::default();
    crate::loop_runner::append_step_context(
        &subject,
        &[],
        &[],
        crate::loop_runner::OfferedStepTools {
            semantic_wait: true,
            notebook: false,
        },
        &mut prompt,
    );
    let suffix = prompt.text;
    assert!(
        suffix.contains("你之前提过、但这台机器还没装对应工具的请求")
            && suffix.contains("有没有产生外部影响还不确定"),
        "the subject is told which capabilities are missing and external impact stays uncertain: {suffix}"
    );
    assert!(
        suffix.contains("resource_share") || suffix.contains("policy"),
        "the gap names the policy contract: {suffix}"
    );
    Ok(())
}

#[tokio::test]
async fn typed_resource_share_updates_broker_and_returns_a_visible_revision() -> anyhow::Result<()>
{
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(
        shenko_broker::local_provider::LocalModelProvider::new(
            "http://127.0.0.1:1".into(),
            "resource-policy-fixture".into(),
        ),
        1,
    )?;
    let identity = handle.domain().identity();
    handle
        .domains()
        .observe_incarnation(&identity.domain_id, "resource-policy-fixture-inc")?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let event = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "把更多算力分给探索任务"}),
        source: "napcat".into(),
        created_at: chrono::Utc::now(),
    };
    let arguments = serde_json::json!({"kind":"resource_share", "description":"提高主体上下文的重建权重",
        "target_revision":0, "resource_share":{"subject_rebuild_weight":4,"children_rebuild_weight":1,"reset":false}});
    let request_id = commit_tools(
        &store,
        &mut subject,
        1,
        &[event],
        "",
        &[("policy", arguments.clone())],
    )
    .await;
    let intent_id = shenko_types::output::ProviderToolCall {
        id: "call_0".into(),
        name: "policy".into(),
        arguments: arguments.to_string(),
    }
    .action_id(request_id);

    // The committed step itself drives the ready intent: the real S1 path
    // dispatches typed resource-share policies with the subject's broker right
    // after the commit. A second pass is the retry that path relies on after a
    // crash between the broker apply and the settlement, so it finds nothing
    // ready and must not advance the revision again.
    assert_eq!(
        crate::resource_policy::dispatch_ready_resource_policies(&store, Some(&handle))?,
        0,
        "the committed step already dispatched the typed intent"
    );
    let snapshot = handle.kv_allocation_snapshot();
    assert_eq!(snapshot.revision, 1);
    assert_eq!(snapshot.preferences.subject_rebuild_weight, 4);
    assert_eq!(snapshot.preferences.children_rebuild_weight, 1);
    let intent = store
        .committed_intent(intent_id)?
        .context("resource-share intent missing")?;
    assert_eq!(intent.state, "settled");
    assert!(
        intent
            .result_ref
            .as_deref()
            .unwrap_or_default()
            .contains("resource-share:revision:1"),
        "the durable receipt names the applied revision"
    );
    let mut prompt = crate::loop_runner::SystemPrompt::default();
    crate::loop_runner::append_step_context(
        &subject,
        &[],
        &[],
        crate::loop_runner::OfferedStepTools {
            semantic_wait: true,
            notebook: false,
        },
        &mut prompt,
    );
    let suffix = prompt.text;
    assert!(
        suffix.contains("revision=1"),
        "the next step sees the current revision: {suffix}"
    );
    assert!(
        suffix.contains("resource-share:revision:1"),
        "the next step sees the receipt: {suffix}"
    );
    handle.request_stop();
    Ok(())
}

/// #248: a dispatched-then-refused policy is not the same fact as one this
/// installation never dispatched. It must not be projected as "nothing was
/// executed, external impact unknown": the dispatch evidence and the observed
/// refusal reason are the fact.
#[tokio::test]
async fn dispatched_but_refused_policy_is_not_projected_as_unbound() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(
        shenko_broker::local_provider::LocalModelProvider::new(
            "http://127.0.0.1:1".into(),
            "resource-policy-fixture".into(),
        ),
        1,
    )?;
    // No incarnation is observed on purpose: the broker refuses the apply with
    // a concrete reason after the dispatcher really tried it.
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let event = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "把更多算力分给探索任务"}),
        source: "napcat".into(),
        created_at: chrono::Utc::now(),
    };
    let arguments = serde_json::json!({"kind":"resource_share", "description":"提高主体上下文的重建权重",
        "target_revision":0, "resource_share":{"subject_rebuild_weight":4,"children_rebuild_weight":1,"reset":false}});
    let request_id = commit_tools(
        &store,
        &mut subject,
        1,
        &[event],
        "",
        &[("policy", arguments.clone())],
    )
    .await;
    let intent_id = shenko_types::output::ProviderToolCall {
        id: "call_0".into(),
        name: "policy".into(),
        arguments: arguments.to_string(),
    }
    .action_id(request_id);
    // The committed step normally drives the ready intent itself; this second
    // pass is the crash-retry path and must find nothing left to do.
    crate::resource_policy::dispatch_ready_resource_policies(&store, Some(&handle))?;

    let intent = store
        .committed_intent(intent_id)?
        .context("resource-share intent missing")?;
    assert_eq!(intent.state, "blocked");
    let reason = intent.result_ref.clone().unwrap_or_default();
    assert!(
        reason.contains("resource-share refused"),
        "the refusal keeps its real reason: {reason}"
    );
    // The dispatch really reached the broker, so it is no longer "unbound".
    assert!(
        store.unbound_subject_intents(agent, 8)?.is_empty(),
        "a dispatched intent must not be listed as never dispatched"
    );
    let attempted = store.attempted_but_blocked_subject_intents(agent, &subject.head.branch_id, 8)?;
    assert_eq!(attempted.len(), 1, "one dispatched-and-refused fact");
    assert_eq!(attempted[0].intent_id, intent_id);
    assert_eq!(attempted[0].kind, "policy");
    assert_eq!(
        attempted[0].contract,
        shenko_store::intents::RESOURCE_SHARE_CONTRACT
    );

    let mut prompt = crate::loop_runner::SystemPrompt::default();
    crate::loop_runner::append_step_context(
        &subject,
        &[],
        &[],
        crate::loop_runner::OfferedStepTools {
            semantic_wait: true,
            notebook: false,
        },
        &mut prompt,
    );
    let suffix = prompt.text;
    assert!(
        prompt
            .sections
            .iter()
            .any(|section| section.label == "已派发未生效"),
        "the projected section names the dispatch evidence: {:?}",
        prompt.sections
    );
    assert!(
        suffix.contains("resource-share refused"),
        "the subject sees the observed refusal reason: {suffix}"
    );
    assert!(
        !suffix.contains("有没有产生外部影响还不确定"),
        "an attempted dispatch must not be described as never executed: {suffix}"
    );
    handle.request_stop();
    Ok(())
}

#[tokio::test]
async fn stale_revision_and_missing_broker_project_distinct_blocked_reasons() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let mut subject = state(store.clone(), agent)?;

    // 1. Missing broker (no inference broker attached) -> unbound / capability not installed.
    let missing_args = serde_json::json!({
        "kind": "resource_share",
        "description": "在无 broker 环境下调整权重",
        "target_revision": 0,
        "resource_share": {"subject_rebuild_weight": 3, "children_rebuild_weight": 1, "reset": false}
    });
    let req_missing = commit_tools(&store, &mut subject, 1, &[], "", &[("policy", missing_args.clone())]).await;
    let missing_id = shenko_types::output::ProviderToolCall {
        id: "call_0".into(),
        name: "policy".into(),
        arguments: missing_args.to_string(),
    }
    .action_id(req_missing);
    crate::resource_policy::dispatch_ready_resource_policies(&store, None)?;

    assert_eq!(store.unbound_subject_intents(agent, 8)?.len(), 1);
    assert_eq!(store.unbound_subject_intents(agent, 8)?[0].intent_id, missing_id);
    assert!(store.pre_dispatch_refused_subject_intents(agent, &subject.head.branch_id, 8)?.is_empty());
    assert!(store.attempted_but_blocked_subject_intents(agent, &subject.head.branch_id, 8)?.is_empty());

    // 2. Installed broker, but request carries stale target_revision (expected 99, actual 0) ->
    //    pre-dispatch validation refusal, NOT "capability not installed".
    let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(
        shenko_broker::local_provider::LocalModelProvider::new(
            "http://127.0.0.1:1".into(),
            "resource-policy-stale-rev".into(),
        ),
        1,
    )?;
    subject = subject.with_broker(handle.clone());
    let stale_args = serde_json::json!({
        "kind": "resource_share",
        "description": "带过期版本调整权重",
        "target_revision": 99,
        "resource_share": {"subject_rebuild_weight": 4, "children_rebuild_weight": 1, "reset": false}
    });
    let req_stale = commit_tools(&store, &mut subject, 2, &[], "", &[("policy", stale_args.clone())]).await;
    let stale_id = shenko_types::output::ProviderToolCall {
        id: "call_0".into(),
        name: "policy".into(),
        arguments: stale_args.to_string(),
    }
    .action_id(req_stale);
    crate::resource_policy::dispatch_ready_resource_policies(&store, Some(&handle))?;

    let unbound = store.unbound_subject_intents(agent, 8)?;
    let pre_refused = store.pre_dispatch_refused_subject_intents(agent, &subject.head.branch_id, 8)?;
    let attempted = store.attempted_but_blocked_subject_intents(agent, &subject.head.branch_id, 8)?;
    assert_eq!(unbound.len(), 1);
    assert_eq!(unbound[0].intent_id, missing_id);
    assert_eq!(pre_refused.len(), 1);
    assert_eq!(pre_refused[0].intent_id, stale_id);
    assert!(attempted.is_empty());

    let mut prompt = crate::loop_runner::SystemPrompt::default();
    crate::loop_runner::append_step_context(
        &subject,
        &[],
        &[],
        crate::loop_runner::OfferedStepTools {
            semantic_wait: true,
            notebook: false,
        },
        &mut prompt,
    );
    assert!(prompt.sections.iter().any(|s| s.label == "未绑定意图"));
    assert!(prompt.sections.iter().any(|s| s.label == "派发前未通过"));
    let text = &prompt.text;
    let unbound_pos = text.find("还没装对应工具").ok_or_else(|| anyhow::anyhow!("missing unbound header"))?;
    let pre_pos = text.find("动手前校验未通过").ok_or_else(|| anyhow::anyhow!("missing pre-dispatch header"))?;
    let missing_pos = text.find(&format!("[intent {missing_id}]")).ok_or_else(|| anyhow::anyhow!("missing unbound intent_id"))?;
    let stale_pos = text.find(&format!("[intent {stale_id}]")).ok_or_else(|| anyhow::anyhow!("missing stale intent_id"))?;
    assert!(missing_pos > unbound_pos && missing_pos < pre_pos);
    assert!(stale_pos > pre_pos);
    assert!(text[pre_pos..].contains("resource-share target revision changed: expected 99, actual 0"));
    Ok(())
}

#[tokio::test]
async fn blocked_policy_projection_is_branch_scoped_and_newest_first() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let subject = state(store.clone(), agent)?;
    let current_branch = subject.head.branch_id.clone();
    let other_branch = shenko_types::ids::BranchId::new();
    let cur_step = EntityId::new();
    let other_step = EntityId::new();
    let mut cur_ids = Vec::new();
    let mut other_ids = Vec::new();
    let payload = serde_json::json!({"kind":"resource_share"}).to_string();
    let dec_obj = store.cas.seal_object(b"{}", "application/json", "test", "raw", 1)?.object;
    let dec = serde_json::to_string(&dec_obj)?;
    let make_step_json = |step_id: EntityId, branch_id: &shenko_types::ids::BranchId| -> anyhow::Result<String> {
        let step_rec = shenko_types::subject::SubjectStep {
            step_id,
            branch_id: branch_id.clone(),
            step_no: 99,
            expected_parent_commit: shenko_types::commit::CommitRef::new(store.ledger.ledger_id(), shenko_types::ids::LedgerSeq(0)),
            controller_epoch: shenko_types::ids::ControllerEpoch(1),
            software_generation: shenko_types::ids::RuntimeGeneration::new("test"),
            state: SubjectStepState::Committed,
            input_plan_ref: None,
            context_revision: None,
            active_request_id: None,
            active_attempt_id: None,
            model_result_ref: None,
            model_outcome_ref: None,
            decision_ref: None,
            commit_ref: None,
            retry_reason_ref: None,
            record_revision: shenko_types::ids::RecordRevision(1),
            created_by_step_id: None,
        };
        Ok(serde_json::to_string(&step_rec)?)
    };
    let cur_step_json = make_step_json(cur_step, &current_branch)?;
    let other_step_json = make_step_json(other_step, &other_branch)?;
    {
        let conn = rusqlite::Connection::open(dir.join("store.db"))?;
        conn.execute(
            "INSERT INTO subject_steps (step_id,branch_id,step_no,state,record_revision,data,updated_commit_seq,created_at)
             VALUES (?1,?2,99,'committed',1,?3,1,'2026-12-30T00:00:00Z')",
            rusqlite::params![cur_step.to_string(), current_branch.0.to_string(), cur_step_json],
        )?;
        conn.execute(
            "INSERT INTO subject_steps (step_id,branch_id,step_no,state,record_revision,data,updated_commit_seq,created_at)
             VALUES (?1,?2,99,'committed',1,?3,2,'2026-12-30T00:00:00Z')",
            rusqlite::params![other_step.to_string(), other_branch.0.to_string(), other_step_json],
        )?;
        for seq in 1..=10i64 {
            let id = EntityId::new();
            cur_ids.push(id);
            conn.execute(
                "INSERT INTO subject_intents (intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,revision,created_seq,updated_seq,result_ref,dispatch_attempted)
                 VALUES (?1,?2,?3,'policy',?4,?5,?6,'blocked',1,?7,?7,?8,1)",
                rusqlite::params![
                    id.to_string(), cur_step.to_string(), agent.to_string(),
                    shenko_store::intents::RESOURCE_SHARE_CONTRACT, payload, dec,
                    seq, format!("resource-share refused: current branch #{seq}")
                ],
            )?;
        }
        for seq in 11..=20i64 {
            let id = EntityId::new();
            other_ids.push(id);
            conn.execute(
                "INSERT INTO subject_intents (intent_id,step_id,agent_id,kind,contract,payload,decision_ref,state,revision,created_seq,updated_seq,result_ref,dispatch_attempted)
                 VALUES (?1,?2,?3,'policy',?4,?5,?6,'blocked',1,?7,?7,?8,1)",
                rusqlite::params![
                    id.to_string(), other_step.to_string(), agent.to_string(),
                    shenko_store::intents::RESOURCE_SHARE_CONTRACT, payload, dec,
                    seq, format!("resource-share refused: other branch #{seq}")
                ],
            )?;
        }
    }

    let projected = store.attempted_but_blocked_subject_intents(agent, &current_branch, 8)?;
    assert_eq!(projected.len(), 8);
    // Newest 8 on current_branch (seq 10 down to 3); seq 1 & 2 and all other_branch rows excluded.
    assert_eq!(projected[0].intent_id, cur_ids[9]);
    assert_eq!(projected[1].intent_id, cur_ids[8]);
    assert_eq!(projected[7].intent_id, cur_ids[2]);
    assert!(!projected.iter().any(|i| other_ids.contains(&i.intent_id)));

    let mut prompt = crate::loop_runner::SystemPrompt::default();
    crate::loop_runner::append_step_context(
        &subject,
        &[],
        &[],
        crate::loop_runner::OfferedStepTools {
            semantic_wait: true,
            notebook: false,
        },
        &mut prompt,
    );
    assert!(prompt.text.contains(&format!("[intent {}]", cur_ids[9])));
    assert!(prompt.text.contains(&format!("[intent {}]", cur_ids[8])));
    assert!(!prompt.text.contains(&format!("[intent {}]", cur_ids[0])));
    assert!(!prompt.text.contains("other branch #"));
    Ok(())
}

/// The `[policy]` control line is part of the output protocol: the subject
/// can ask, and the parser keeps the request's own words.
#[test]
fn the_policy_control_line_parses_into_a_policy_request() {
    let (_dir, store, agent) = fixture();
    let subject = state(Arc::clone(&store), agent).unwrap();
    let raw = "[policy] {\"kind\":\"resource_share\",\"description\":\"把更多算力分给探索任务\"}";
    let raw_ref = store
        .cas
        .seal_object(raw.as_bytes(), "text/plain", "model_results", "text", 1)
        .unwrap()
        .object;
    let output = crate::output::parse_output(
        EntityId::new(),
        raw_ref,
        raw,
        &subject.identity_service,
        &subject.channels,
        None,
    )
    .unwrap();
    let policy = output
        .controls
        .iter()
        .find_map(|control| match &control.action {
            shenko_types::output::OutputAction::Policy { spec } => Some(spec),
            _ => None,
        })
        .expect("the policy request is parsed");
    assert_eq!(
        policy.kind,
        shenko_types::output::PolicyRequestKind::ResourceShare
    );
    assert_eq!(policy.description, "把更多算力分给探索任务");
}

#[test]
fn the_policy_control_line_parses_typed_resource_share() {
    let (_dir, store, agent) = fixture();
    let subject = state(Arc::clone(&store), agent).unwrap();
    let raw = "[policy] {\"kind\":\"resource_share\",\"description\":\"提高主体重建权重\",\"target_revision\":7,\"resource_share\":{\"subject_rebuild_weight\":4,\"children_rebuild_weight\":1}}";
    let raw_ref = store
        .cas
        .seal_object(raw.as_bytes(), "text/plain", "model_results", "text", 1)
        .unwrap()
        .object;
    let output = crate::output::parse_output(
        EntityId::new(),
        raw_ref,
        raw,
        &subject.identity_service,
        &subject.channels,
        None,
    )
    .unwrap();
    let policy = output
        .controls
        .iter()
        .find_map(|control| match &control.action {
            shenko_types::output::OutputAction::Policy { spec } => Some(spec),
            _ => None,
        })
        .expect("typed resource-share request is parsed");
    assert_eq!(policy.target_revision, Some(7));
    assert_eq!(
        policy.resource_share,
        Some(ResourceShareChange {
            subject_rebuild_weight: Some(4),
            children_rebuild_weight: Some(1),
            reset: false,
        })
    );
}

/// AW13: the attention budget is the subject's own setting. The
/// installed unit that provides `cap.attention-policy` states the numbers;
/// the harness keeps only the bounds that prevent starvation.
#[tokio::test]
async fn the_attention_budget_comes_from_the_subjects_own_policy() {
    let (dir, store, agent) = fixture();

    // No catalog: the harness's own bounds apply.
    let subject = state(Arc::clone(&store), agent).unwrap();
    let budget = subject.attention_budget();
    assert_eq!(budget.max_events_per_step, 64, "the compiled default");
    assert_eq!(budget.idle_wait_ms, 80);

    // With a policy unit, the subject's numbers apply.
    let packages = dir.join("policy");
    std::fs::create_dir_all(&packages).unwrap();
    std::fs::write(
        packages.join("attention.md"),
        "---\nid: test.attention\nversion: 1\nkind: awareness\ncapability_card: 注意力\nprovides: [cap.attention-policy]\n---\n{\"max_events_per_step\": 8, \"idle_wait_ms\": 250}\n",
    )
    .unwrap();
    let node = Arc::new(parking_lot::Mutex::new(
        shenko_node::Node::open(&dir.join("node")).unwrap(),
    ));
    let catalog = Arc::new(shenko_awareness_core::CognitionCatalog::new(node));
    shenko_awareness_core::install_dir(&catalog, &packages).unwrap();
    let subject = state(Arc::clone(&store), agent)
        .unwrap()
        .with_cognition_projection(Arc::clone(&catalog));
    let supervisor = shenko_kernel::Supervisor::new(RuntimeGeneration::default());
    supervisor.publish_services().await.unwrap();
    supervisor
        .spawn(
            shenko_awareness_core::CognitionHookPlugin,
            Arc::clone(&catalog),
        )
        .await
        .unwrap();
    let hooks = supervisor.hooks.snapshot();
    let budget = subject.attention_budget_for_hooks(Some(&hooks)).await;
    assert_eq!(budget.max_events_per_step, 8, "the subject's own budget");
    assert_eq!(budget.idle_wait_ms, 250);

    // A policy that asks for more than the harness allows is bounded.
    std::fs::write(
        packages.join("attention.md"),
        "---\nid: test.attention\nversion: 2\nkind: awareness\ncapability_card: 注意力\nprovides: [cap.attention-policy]\n---\n{\"max_events_per_step\": 100000, \"idle_wait_ms\": 0}\n",
    )
    .unwrap();
    let node = Arc::new(parking_lot::Mutex::new(
        shenko_node::Node::open(&dir.join("node2")).unwrap(),
    ));
    let catalog = Arc::new(shenko_awareness_core::CognitionCatalog::new(node));
    shenko_awareness_core::install_dir(&catalog, &packages).unwrap();
    let subject = state(Arc::clone(&store), agent)
        .unwrap()
        .with_cognition_projection(Arc::clone(&catalog));
    let supervisor = shenko_kernel::Supervisor::new(RuntimeGeneration::default());
    supervisor.publish_services().await.unwrap();
    supervisor
        .spawn(
            shenko_awareness_core::CognitionHookPlugin,
            Arc::clone(&catalog),
        )
        .await
        .unwrap();
    let hooks = supervisor.hooks.snapshot();
    let budget = subject.attention_budget_for_hooks(Some(&hooks)).await;
    assert!(
        budget.max_events_per_step <= 64 * 4,
        "the harness keeps the bound: {}",
        budget.max_events_per_step
    );
    assert!(
        budget.idle_wait_ms >= 1,
        "a step always waits at least a moment"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn unreadable_child_dialogue_preserves_turns_and_rolls_back_delivery_and_settlement()
-> anyhow::Result<()> {
    use shenko_store::child::DIALOGUE_INBOX;

    for operation in ["delivery", "settlement"] {
        let (dir, store, agent) = fixture();
        let mut subject = state(store.clone(), agent)?;
        let service = Arc::new(crate::NativeChildService::new(
            store.clone(),
            subject.head.software_generation.clone(),
        ));
        service
            .install(Arc::new(GatedHandler {
                store: store.clone(),
                started: Arc::new(tokio::sync::Notify::new()),
                release: Arc::new(tokio::sync::Notify::new()),
                hold_reconcile: false,
            }))
            .unwrap();
        let _publication = subject.plugin_context.provide(service.clone()).unwrap();
        commit_output(
            &store,
            &mut subject,
            1,
            &[],
            concat!(
                "[delegate:cognition.unit.read:1] {\"hold\":false,\"endpoint\":\"first\"}\n",
                "[delegate:cognition.unit.read:1] {\"hold\":false,\"endpoint\":\"second\"}\n",
            ),
        )
        .await;
        let tasks = store.native_task_candidates_after(None, 8)?;
        assert_eq!(tasks.len(), 2);
        let damaged_task = tasks[0].1.task_id;
        let clean_task = tasks[1].1.task_id;
        // An absent memo is a genuine empty inbox. The first valid turn
        // creates it, and the second appends without replacing that turn.
        assert_eq!(
            store.consume_child_dialogue(clean_task, &[EntityId::new()])?,
            0
        );
        let turns = [
            "retain the first original owner turn",
            "retain the second original owner turn",
        ]
        .into_iter()
        .map(|message| {
            format!(
                "[dialogue] {}",
                serde_json::json!({
                    "target_task_id":damaged_task, "message":message,
                })
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
        commit_output(&store, &mut subject, 2, &[], &turns).await;
        let delivered = store.pending_child_dialogue(damaged_task)?;
        assert_eq!(delivered.len(), 2);
        let delivery_ids = delivered
            .iter()
            .map(|turn| turn.intent_id)
            .collect::<Vec<_>>();
        let prior_intents =
            serde_json::to_value(store.committed_intents(Some("dialogue"), None, 8)?)?;
        assert!(
            prior_intents
                .as_array()
                .unwrap()
                .iter()
                .all(|intent| intent["state"] == "claimed")
        );

        let connection = rusqlite::Connection::open(dir.join("store.db"))?;
        let original: String = connection.query_row(
            "SELECT data FROM tasks WHERE task_id=?1",
            [damaged_task.to_string()],
            |row| row.get(0),
        )?;
        let clean_before: String = connection.query_row(
            "SELECT data FROM tasks WHERE task_id=?1",
            [clean_task.to_string()],
            |row| row.get(0),
        )?;
        let mut invalid: serde_json::Value = serde_json::from_str(&original)?;
        invalid["memos"][DIALOGUE_INBOX]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"message":"invalid member without delivery bindings"}));
        let retained = serde_json::to_string(&invalid)?;
        connection.execute(
            "UPDATE tasks SET data=?2 WHERE task_id=?1",
            rusqlite::params![damaged_task.to_string(), retained],
        )?;
        let decoding_error = store.pending_child_dialogue(damaged_task).unwrap_err();
        let expected_error = decoding_error
            .downcast_ref::<serde_json::Error>()
            .context("the invalid member must expose its original decoding error")?
            .to_string();

        if operation == "delivery" {
            let cancel = tokio_util::sync::CancellationToken::new();
            cancel.cancel();
            execute_step(3, &[], &mut subject, &cancel).await?;
            let raw = format!(
                "[dialogue] {}\n[dialogue] {}",
                serde_json::json!({
                    "target_task_id":clean_task, "message":"this earlier delivery must roll back too",
                }),
                serde_json::json!({
                    "target_task_id":damaged_task, "message":"do not replace an unreadable inbox",
                })
            );
            let step_id = record_result(&store, &mut subject, &raw);
            let recorded = subject.step.clone();
            let head_before = store.load_subject(agent)?.0;
            let error = execute_step(
                3,
                &[],
                &mut subject,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await
            .unwrap_err();
            assert!(error.to_string().contains(&expected_error), "{error}");
            let (head, step) = store.load_subject(agent)?;
            assert_eq!(
                serde_json::to_value(head)?,
                serde_json::to_value(head_before)?
            );
            assert_eq!(step.step_id, step_id);
            assert_eq!(step.state, SubjectStepState::ResultRecorded);
            assert_eq!(step.input_plan_ref, recorded.input_plan_ref);
            assert_eq!(step.model_result_ref, recorded.model_result_ref);
            assert_eq!(step.model_outcome_ref, recorded.model_outcome_ref);
            assert_eq!(step.active_request_id, recorded.active_request_id);
            assert!(step.commit_ref.is_none());
            let marker_count: i64 = connection.query_row(
                "SELECT COUNT(*) FROM subject_intent_steps WHERE step_id=?1",
                [step_id.to_string()],
                |row| row.get(0),
            )?;
            assert_eq!(
                marker_count, 0,
                "failed S1 must not leave its materialization marker"
            );
        } else {
            let seq_before = store.current_commit_seq()?;
            let error = store
                .consume_child_dialogue(damaged_task, &delivery_ids)
                .unwrap_err();
            assert_eq!(
                error
                    .downcast_ref::<serde_json::Error>()
                    .context("settlement must propagate the original decoding error")?
                    .to_string(),
                expected_error
            );
            assert_eq!(store.current_commit_seq()?, seq_before);
        }

        let unchanged: String = connection.query_row(
            "SELECT data FROM tasks WHERE task_id=?1",
            [damaged_task.to_string()],
            |row| row.get(0),
        )?;
        assert_eq!(
            unchanged, retained,
            "{operation} must preserve the entire invalid task row byte for byte"
        );
        let clean_after: String = connection.query_row(
            "SELECT data FROM tasks WHERE task_id=?1",
            [clean_task.to_string()],
            |row| row.get(0),
        )?;
        assert_eq!(
            clean_after, clean_before,
            "{operation} must not commit an earlier sibling delivery"
        );
        assert_eq!(
            serde_json::to_value(store.committed_intents(Some("dialogue"), None, 8)?)?,
            prior_intents,
            "{operation} must preserve prior delivery states and must not retain new intents"
        );
    }
    Ok(())
}

fn install_capability_unit(
    dir: &std::path::Path,
    unit_id: &str,
    revision: u32,
    capability: &str,
    body: &str,
) -> Arc<shenko_awareness_core::CognitionCatalog> {
    let node = Arc::new(parking_lot::Mutex::new(
        shenko_node::Node::open(&dir.join("node")).unwrap(),
    ));
    let catalog = Arc::new(shenko_awareness_core::CognitionCatalog::new(node));
    install_capability_revision(&catalog, dir, unit_id, revision, capability, body);
    catalog
}

fn install_capability_revision(
    catalog: &shenko_awareness_core::CognitionCatalog,
    dir: &std::path::Path,
    unit_id: &str,
    revision: u32,
    capability: &str,
    body: &str,
) {
    let packages = dir.join(format!("capability-{unit_id}-{revision}"));
    std::fs::create_dir_all(&packages).unwrap();
    std::fs::write(
        packages.join("AWARENESS.md"),
        format!(
            "---\nid: {unit_id}\nversion: {revision}\nkind: awareness\ncapability_card: {unit_id}\nprovides: [{capability}]\n---\n{body}\n"
        ),
    )
    .unwrap();
    shenko_awareness_core::install_dir(catalog, &packages).unwrap();
}

async fn cognition_hook_supervisor(
    catalog: Arc<shenko_awareness_core::CognitionCatalog>,
) -> shenko_kernel::Supervisor {
    let supervisor = shenko_kernel::Supervisor::new(RuntimeGeneration::default());
    supervisor.publish_services().await.unwrap();
    supervisor
        .spawn(shenko_awareness_core::CognitionHookPlugin, catalog)
        .await
        .unwrap();
    supervisor
}

/// The shipped seed, not a fixture unit, is what a fresh installation's
/// subject reads: the `subject.frame` package from `seed_packages()`,
/// installed into a real catalog and resolved through the real hook, is the
/// head of the next step's system prompt. The hook decision is asserted as
/// well as the prompt because the compiled fallback has identical bytes and
/// cannot by itself prove that the fresh subject installed the seed.
#[tokio::test]
async fn the_shipped_frame_seed_is_the_prompt_prefix_of_a_fresh_subject() {
    use shenko_kernel::hooks::HookPointId;
    use shenko_types::cognition::{CAP_SUBJECT_FRAME, CapabilityDecision};

    let (dir, store, agent) = fixture();
    let node = Arc::new(parking_lot::Mutex::new(
        shenko_node::Node::open(&dir.join("node")).unwrap(),
    ));
    let catalog = Arc::new(shenko_awareness_core::CognitionCatalog::new(node));
    let seed = shenko_awareness_core::seed_packages()
        .unwrap()
        .into_iter()
        .find(|package| package.unit_id == "subject.frame")
        .expect("the shipped seeds include subject.frame");
    catalog.install(&seed, &dir.join("cognition")).unwrap();
    let supervisor = cognition_hook_supervisor(Arc::clone(&catalog)).await;
    let hooks = supervisor.hooks.snapshot();
    let decision = crate::cognition_hooks::dispatch_capability(
        Some(&hooks),
        HookPointId::SUBJECT_ROLE_FRAME,
        CAP_SUBJECT_FRAME,
    )
    .await
    .expect("the fresh subject resolves the shipped frame through the hook");
    assert_eq!(
        decision,
        CapabilityDecision::Installed {
            unit_id: "subject.frame".into(),
            revision: seed.revision.clone(),
            body: seed.body.clone(),
        },
        "the hook decision identifies the installed seed, not the compiled fallback"
    );
    let mut subject = state(store, agent)
        .unwrap()
        .with_cognition_projection(Arc::clone(&catalog))
        .with_hooks(Arc::clone(&supervisor.hooks));
    let prepared =
        crate::context_projection::prepare_context_with_hooks(&mut subject, &[], Some(&hooks))
            .await
            .unwrap()
            .unwrap();
    assert!(
        prepared
            .payload
            .system_prompt
            .starts_with(&crate::subject_prompt_with_frame(
                &seed.body,
                &subject.channels
            )),
        "the installed seed body, not a fixture, opens the system prompt"
    );
}

#[tokio::test]
async fn installed_subject_frame_replaces_the_prefix_and_revision_changes_profile() {
    use shenko_types::cognition::CAP_SUBJECT_FRAME;

    let (dir, store, agent) = fixture();
    let catalog = install_capability_unit(
        &dir,
        "test.r148.frame",
        1,
        CAP_SUBJECT_FRAME,
        "R148-FRAME-ONE",
    );
    let supervisor = cognition_hook_supervisor(Arc::clone(&catalog)).await;
    let hooks = supervisor.hooks.snapshot();
    let mut subject = state(store, agent)
        .unwrap()
        .with_cognition_projection(Arc::clone(&catalog))
        .with_hooks(Arc::clone(&supervisor.hooks));
    let first =
        crate::context_projection::prepare_context_with_hooks(&mut subject, &[], Some(&hooks))
            .await
            .unwrap()
            .unwrap();
    assert!(
        first
            .payload
            .system_prompt
            .starts_with(&crate::subject_prompt_with_frame(
                "R148-FRAME-ONE",
                &subject.channels,
            ))
    );
    assert!(
        !first
            .payload
            .system_prompt
            .starts_with(&crate::canonical_system_prompt(&subject.channels))
    );

    install_capability_revision(
        &catalog,
        &dir,
        "test.r148.frame",
        2,
        CAP_SUBJECT_FRAME,
        "R148-FRAME-TWO",
    );
    let hooks = supervisor.hooks.snapshot();
    let mut subject = subject.with_cognition_projection(Arc::clone(&catalog));
    let second =
        crate::context_projection::prepare_context_with_hooks(&mut subject, &[], Some(&hooks))
            .await
            .unwrap()
            .unwrap();
    assert!(
        second
            .payload
            .system_prompt
            .starts_with(&crate::subject_prompt_with_frame(
                "R148-FRAME-TWO",
                &subject.channels,
            ))
    );
    assert_ne!(first.context.profile_digest, second.context.profile_digest);
}

#[tokio::test]
async fn installed_idle_perception_is_the_idle_observation() {
    use shenko_broker::request::InferencePart;
    use shenko_types::cognition::CAP_IDLE_PERCEPTION;

    let (dir, store, agent) = fixture();
    let catalog = install_capability_unit(
        &dir,
        "test.r150.idle",
        1,
        CAP_IDLE_PERCEPTION,
        "R150-IDLE-OBSERVATION",
    );
    let supervisor = cognition_hook_supervisor(Arc::clone(&catalog)).await;
    let hooks = supervisor.hooks.snapshot();
    let mut subject = state(store, agent)
        .unwrap()
        .with_cognition_projection(Arc::clone(&catalog))
        .with_hooks(Arc::clone(&supervisor.hooks));
    let prepared =
        crate::context_projection::prepare_context_with_hooks(&mut subject, &[], Some(&hooks))
            .await
            .unwrap()
            .unwrap();
    assert!(prepared.payload.messages.iter().any(|message| {
        message.role == "user"
            && message.parts.iter().any(|part| {
                matches!(part, InferencePart::Text { text } if text == "R150-IDLE-OBSERVATION")
            })
    }));
}

#[tokio::test]
async fn ambiguous_capability_is_disclosed_without_selecting_a_provider() {
    use shenko_types::cognition::CAP_SUBJECT_FRAME;

    let (dir, store, agent) = fixture();
    install_capability_unit(
        &dir,
        "test.r149.frame-a",
        1,
        CAP_SUBJECT_FRAME,
        "R149-FRAME-A",
    );
    let catalog = install_capability_unit(
        &dir,
        "test.r149.frame-b",
        1,
        CAP_SUBJECT_FRAME,
        "R149-FRAME-B",
    );
    let supervisor = cognition_hook_supervisor(Arc::clone(&catalog)).await;
    let hooks = supervisor.hooks.snapshot();
    let mut subject = state(store, agent)
        .unwrap()
        .with_cognition_projection(Arc::clone(&catalog))
        .with_hooks(Arc::clone(&supervisor.hooks));
    let prepared =
        crate::context_projection::prepare_context_with_hooks(&mut subject, &[], Some(&hooks))
            .await
            .unwrap()
            .unwrap();
    let prompt = &prepared.payload.system_prompt;
    // Under the native tool protocol the stable system prompt is
    // channel-independent and the per-step material travels as a user
    // message, so the disclosure is read from the whole payload.
    let step_context: String = prepared
        .payload
        .messages
        .iter()
        .filter(|message| message.role == "user")
        .flat_map(|message| message.parts.iter())
        .filter_map(|part| match part {
            shenko_broker::request::InferencePart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    let disclosed = format!("{prompt}\n{step_context}");
    assert!(prompt.starts_with(&crate::canonical_system_prompt(&subject.channels)));
    assert!(disclosed.contains("test.r149.frame-a@1"), "{disclosed}");
    assert!(disclosed.contains("test.r149.frame-b@1"), "{disclosed}");
    assert!(disclosed.contains(CAP_SUBJECT_FRAME), "{disclosed}");
    assert!(!disclosed.contains("R149-FRAME-A"), "{disclosed}");
    assert!(!disclosed.contains("R149-FRAME-B"), "{disclosed}");
}

/// One provider response carries its visible content before its tool calls,
/// so a native turn that calls tools closes the content with the end line
/// first. The line keeps the control-line whitespace tolerance here too.
#[tokio::test]
async fn native_output_end_tolerates_control_line_whitespace() {
    use shenko_types::output::OutputAction;
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_output_end_required(true);
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let input = message("请写下完整结论");
    admit_web_event(&store, agent, "native-output-end-space", &input);
    execute_step(1, &[input], &mut subject, &cancelled)
        .await
        .unwrap();
    let input = super::frozen_input(&store, &subject.step).unwrap();
    assert!(input.offered_tools.is_some());
    assert!(
        input
            .context
            .payload_layout
            .as_ref()
            .unwrap()
            .require_output_end
    );
    let visible = "结论已经写完。\n";
    let raw = format!("{visible}  [end] \n");
    let body = chat_body(
        &raw,
        &[("remember", serde_json::json!({"text":"保留这个结论"}))],
    );
    record_result_with_response(&store, &mut subject, &raw, &body);
    let output = recorded_decision_output(&store, &subject);
    assert_eq!(output.text, visible);
    assert_eq!(output.controls.len(), 1);
    assert!(matches!(output.controls[0].action, OutputAction::Remember { .. }));
}

/// 启发式估算对工具声明、原生 JSON 和转义系统性低估，所以放行门只看到
/// 广告余量按安全系数折算后的输入预算。
#[tokio::test]
async fn input_budget_keeps_the_admission_margin() {
    let (dir, _store, agent) = fixture();
    let (_offline, handle) = shenko_broker::broker::Broker::offline().unwrap();
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(180_000),
        vision: None,
    };
    let admitted = crate::context_projection::input_model_caps(&capabilities, 8_192).unwrap();
    assert_eq!(admitted.max_context, 120_265);
    let largest = shenko_broker::request::ProviderCapabilities {
        max_context_tokens: Some(u32::MAX), ..capabilities
    };
    assert_eq!(crate::context_projection::input_model_caps(&largest, 0).unwrap().max_context, 3_006_477_106);
    drop((dir, agent));
}

/// The production shape of item 309: a system event, 15 unfinished call units,
/// ordinary chat around them, one old message carrying two non-BMP emoji and a
/// growing `runtime_error` tail, against the admitted input budget of the
/// refused attempts (16,574 tokens).
///
/// Returns the identity and seq of the old emoji message (production seq 333).
fn production_shape_history(
    store: &Arc<Store>,
    subject: &SubjectLoopState,
    runtime_errors: usize,
) -> (EntityId, u64) {
    // 2 of 82 non-whitespace characters have no frame glyph, as in seq 333.
    let emoji_record = format!("@{} {}👉👈{}", "3914024488", "旧".repeat(34), "新".repeat(35));
    assert_eq!(emoji_record.chars().filter(|c| !c.is_whitespace()).count(), 82);
    let mut emoji_identity = None;
    store
        .append_subject_raw_fact(
            &subject.head,
            EntityId::new(),
            "system",
            &serde_json::json!({"v":1,"text":"生产系统事件：主体运行规则与角色定义".repeat(2)}),
        )
        .unwrap();
    let mut pending_ops = shenko_types::store::WriteBatch::new();
    for call in 0..15 {
        let op_id = EntityId::new();
        pending_ops.operation_upserts.push(
            fixture_operation_record(store, op_id, subject.head.committed_at).unwrap(),
        );
        store
            .append_subject_raw_fact(
                &subject.head,
                EntityId::new(),
                "tool_call",
                &serde_json::json!({"v":1,"call_id":format!("ssh-{call}"),"tool":"ssh",
                    "operation_id":op_id,
                    "args_ref":format!("ledger://call/ssh-{call}"),
                    "text":"ssh host deploy check ".repeat(70)}),
            )
            .unwrap();
        let stored = store
            .append_subject_raw_fact(
                &subject.head,
                EntityId::new(),
                "user",
                &serde_json::json!({"v":1,"text": if call == 5 {
                    format!("转发自群聊的最新消息 {emoji_record}")
                } else {
                    format!("old chat message {call}")
                }}),
            )
            .unwrap();
        if call == 5 {
            emoji_identity = Some((stored.event_id, u64::try_from(stored.seq).unwrap()));
        }
    }
    store.commit(pending_ops).unwrap();
    // 714 committed entries carrying 89,515 estimated tokens before the retry
    // loop appends anything: the production window shape from item 309.
    for n in 0..341 {
        store
            .append_subject_raw_fact(
                &subject.head,
                EntityId::new(),
                "user",
                &serde_json::json!({"v":1,"text":format!("old message {n} {}", "x".repeat(450))}),
            )
            .unwrap();
        store
            .append_subject_raw_fact(
                &subject.head,
                EntityId::new(),
                "assistant",
                &serde_json::json!({"v":1,"text":format!("old answer {n} {}", "y".repeat(450))}),
            )
            .unwrap();
    }
    let mut source_tokens = shenko_context_policy::estimate_tokens(
        &"生产系统事件：主体运行规则与角色定义".repeat(2),
    );
    for call in 0..15 {
        source_tokens = source_tokens.saturating_add(shenko_context_policy::estimate_tokens(
            &"ssh host deploy check ".repeat(70),
        ));
        source_tokens = source_tokens.saturating_add(shenko_context_policy::estimate_tokens(
            &if call == 5 {
                format!("转发自群聊的最新消息 {emoji_record}")
            } else {
                format!("old chat message {call}")
            },
        ));
    }
    for n in 0..341 {
        source_tokens = source_tokens.saturating_add(shenko_context_policy::estimate_tokens(
            &format!("old message {n} {}", "x".repeat(450)),
        ));
        source_tokens = source_tokens.saturating_add(shenko_context_policy::estimate_tokens(
            &format!("old answer {n} {}", "y".repeat(450)),
        ));
    }
    assert!(source_tokens < 89_515, "fixture leaves room for its final entry");
    store
        .append_subject_raw_fact(
            &subject.head,
            EntityId::new(),
            "assistant",
            &serde_json::json!({"v":1,"text":"x".repeat((89_515 - source_tokens) as usize * 4)}),
        )
        .unwrap();
    let history = shenko_context_policy::StoreHistory::new(
        store.clone(),
        EntityId(subject.head.branch_id.0),
        Arc::new(shenko_context_policy::estimate_tokens),
    );
    let leaf = history.leaf_seq().unwrap().unwrap();
    let items = history.read_range(0, leaf).unwrap();
    assert_eq!(items.len(), 714);
    assert_eq!(items.iter().map(|item| item.tokens).sum::<u32>(), 89_515);
    for n in 0..runtime_errors {
        store
            .append_subject_raw_fact(
                &subject.head,
                EntityId::new(),
                "runtime_error",
                &serde_json::json!({"v":1,"kind":"subject_loop","source_module":"recovery_tests",
                    "message":format!(
                        "context preparation refused: no installed context policy produced a usable window (attempt {n}) {}",
                        "z".repeat(700)
                    ),
                    "step_no":1,"error_digest":format!("digest-{n}"),"occurred_at":"2026-12-19T00:00:00Z"}),
            )
            .unwrap();
    }
    emoji_identity.expect("the production shape carries the old emoji message")
}

/// The subject's own refusal facts, as the production loop wrote them every
/// ~31 seconds while no context policy produced a usable window.
fn append_runtime_errors(store: &Store, subject: &SubjectLoopState, from: usize, to: usize) {
    for n in from..to {
        store
            .append_subject_raw_fact(
                &subject.head,
                EntityId::new(),
                "runtime_error",
                &serde_json::json!({"v":1,"kind":"subject_loop","source_module":"recovery_tests",
                    "message":format!(
                        "context preparation refused: no installed context policy produced a usable window (attempt {n}) {}",
                        "z".repeat(700)
                    ),
                    "step_no":1,"error_digest":format!("digest-{n}"),"occurred_at":"2026-12-19T00:00:00Z"}),
            )
            .unwrap();
    }
}

/// Records the capacity each preparation attempt was offered, then delegates to
/// the real budget compact: the offered capacity is the subject's decision, the
/// window is the strategy's.
struct OfferedCapacityPolicy {
    inner: shenko_compact_budget::BudgetCompact,
    offered: Arc<std::sync::Mutex<Vec<u32>>>,
}

impl OfferedCapacityPolicy {
    fn new() -> (Arc<Self>, Arc<std::sync::Mutex<Vec<u32>>>) {
        let offered = Arc::new(std::sync::Mutex::new(Vec::new()));
        (
            Arc::new(Self {
                inner: shenko_compact_budget::BudgetCompact::new(
                    shenko_compact_budget::BudgetConfig::default(),
                ),
                offered: Arc::clone(&offered),
            }),
            offered,
        )
    }
}

impl shenko_context_policy::ContextPolicy for OfferedCapacityPolicy {
    fn manifest(&self) -> shenko_context_policy::PolicyManifest {
        self.inner.manifest()
    }
    fn availability(
        &self,
        caps: &shenko_context_policy::ModelCaps,
    ) -> shenko_context_policy::Availability {
        self.inner.availability(caps)
    }
    fn should_compact(&self, trigger: &shenko_context_policy::TriggerInput<'_>) -> bool {
        self.inner.should_compact(trigger)
    }
    fn prepare(
        &self,
        input: &shenko_context_policy::ContextInput<'_>,
    ) -> Result<shenko_context_policy::PreparedWindow, shenko_context_policy::PolicyError> {
        self.offered.lock().unwrap().push(input.caps.max_context);
        self.inner.prepare(input)
    }
}

/// A subject whose store already carries `runtime_errors` refusal facts and
/// whose history is the production shape, with an observing budget policy.
fn production_shape_subject(
    store: Arc<Store>,
    agent: EntityId,
    runtime_errors: usize,
    append_history: bool,
) -> anyhow::Result<(SubjectLoopState, Arc<std::sync::Mutex<Vec<u32>>>)> {
    let (offline, handle) = shenko_broker::broker::Broker::offline().unwrap();
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(advertised_for(16_574, 64)),
        vision: None,
    };
    drop(offline);
    let mut subject = state(store.clone(), agent)
        .unwrap()
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities));
    subject.max_tokens = Some(64);
    if append_history {
        production_shape_history(&store, &subject, runtime_errors);
    }
    let (policy, offered) = OfferedCapacityPolicy::new();
    subject.context_registry.install(policy).unwrap();
    Ok((subject, offered))
}

async fn seal_prepared_step(
    subject: &mut SubjectLoopState,
    events: &[shenko_types::inbox::InboxEvent],
) -> anyhow::Result<()> {
    let cancel = tokio_util::sync::CancellationToken::new();
    // The broker is closed on purpose: the sealed S0 is the proof, and the
    // dispatch that follows it reports the missing provider.
    tokio::time::timeout(std::time::Duration::from_secs(60), async {
        while subject.step.input_plan_ref.is_none() {
            match execute_step(1, events, subject, &cancel).await {
                Ok(_) => {}
                Err(_) if subject.step.input_plan_ref.is_some() => break,
                other => anyhow::bail!("unexpected step outcome: {other:?}"),
            }
        }
        anyhow::Ok(())
    })
    .await??;
    Ok(())
}

/// What the sealed step proves about one production-shape request.
struct ProductionSeal {
    trigger: u32,
    budget: u32,
    payload: String,
    unfinished_calls: usize,
    raw_runtime_errors: usize,
}

async fn seal_production_shape(
    runtime_errors: usize,
    events: &[shenko_types::inbox::InboxEvent],
) -> anyhow::Result<(Arc<std::sync::Mutex<Vec<u32>>>, ProductionSeal)> {
    let (_dir, store, agent) = fixture();
    let (mut subject, offered) =
        production_shape_subject(store.clone(), agent, runtime_errors, true)?;
    seal_prepared_step(&mut subject, events).await?;
    let sealed = super::frozen_input(&store, &subject.step).unwrap();
    let raw_runtime_errors = store.recent_runtime_errors(agent, 1_000)?.len();
    // A usable window was selected at the production shape instead of a
    // refusal loop: the step sealed with a compacted selection.
    assert!(
        matches!(
            sealed.context.selection,
            crate::context_projection::ContextSelection::Compacted { .. }
        ),
        "the step sealed with a compacted selection instead of refusing"
    );
    assert!(
        sealed.context.budget_input_tokens.unwrap() <= 16_574,
        "the sealed payload fits the admitted budget: {}",
        sealed.context.budget_input_tokens.unwrap()
    );
    Ok((
        offered,
        ProductionSeal {
            trigger: sealed.context.trigger_budget_input_tokens.unwrap(),
            budget: sealed.context.budget_input_tokens.unwrap(),
            payload: serde_json::to_string(&sealed.payload).unwrap(),
            unfinished_calls: sealed.context.unfinished_call_ids.len(),
            raw_runtime_errors,
        },
    ))
}

#[tokio::test]
async fn historical_system_material_is_charged_once_in_the_policy_window() -> anyhow::Result<()> {
    use crate::context_projection::{prepare_context, wait_for_context_preparer};
    let (_dir, store, agent) = fixture();
    let (_offline, handle) = shenko_broker::broker::Broker::offline()?;
    let caps = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(), max_context_tokens: Some(220_000), vision: None,
    };
    let mut subject = state(store.clone(), agent)?.with_broker(handle)
        .with_model_capabilities(Some(caps)).with_max_tokens(None);
    // Split the synthetic fixed charge between a live contribution and the
    // historical system row. The latter plus the range pointer costs 53,191.
    let header = shenko_context_policy::estimate_tokens("[prepared contributions]\n");
    prepared_contribution_text(&mut subject, &"材".repeat((44_845 - header) as usize));
    let base = prepare_context(&mut subject, &[])?.unwrap();
    assert_eq!(base.context.reserved_output_tokens, 8_192);
    let admitted = 148_265;
    // Measure the fixture's own immutable material. The old double charge
    // leaves exactly 46,878 for a window that must itself keep the system row.
    let fixed = base.context.estimated_input_tokens.unwrap();
    let prefix = shenko_context_policy::estimate_tokens(&base.payload.system_prompt);
    let with_separator = shenko_context_policy::estimate_tokens(&format!("{}\n\n", base.payload.system_prompt));
    let system = "文".repeat((admitted - 46_878 - fixed - (with_separator - prefix)) as usize);
    store.append_subject_raw_fact(&subject.head, EntityId::new(), "system",
        &serde_json::json!({"v":1,"text":system}))?;
    store.append_subject_raw_fact(&subject.head, EntityId::new(), "assistant",
        &serde_json::json!({"v":1,"text":"旧".repeat(60_000)}))?;
    let (policy, offered) = OfferedCapacityPolicy::new();
    subject.context_registry.install(policy).unwrap();
    assert!(prepare_context(&mut subject, &[])?.is_none());
    wait_for_context_preparer(&mut subject, &tokio_util::sync::CancellationToken::new()).await;
    let prepared = prepare_context(&mut subject, &[])?.unwrap();
    assert_eq!(offered.lock().unwrap()[0], admitted - fixed);
    assert!(prepared.payload.system_prompt.ends_with(&system));
    assert!(prepared.context.budget_input_tokens.unwrap() <= admitted);
    eprintln!("synthetic offered={} window={} charged={}", admitted - fixed,
        subject.context_registry.ledger().current()?.cost.window_tokens, prepared.context.budget_input_tokens.unwrap());
    Ok(())
}

#[tokio::test]
async fn production_shape_first_attempt_gets_the_room_and_a_usable_window() -> anyhow::Result<()> {
    let (offered, sealed) = seal_production_shape(12, &[]).await?;
    assert_eq!(sealed.unfinished_calls, 15, "every unfinished call is carried whole");
    let payload = &sealed.payload;
    assert!(
        payload.contains("no installed context policy produced a usable window (attempt 11)"),
        "the subject's own runtime_error tail is charged as part of the request"
    );
    assert!(
        payload.contains("is outside this window"),
        "the replaceable middle, the old emoji message included, is pointed at instead of dropped"
    );
    // The first oversized attempt offered the room the immutable material
    // leaves, not the whole admitted context: offering the whole context is
    // the production failure, because the sealed payload cannot fit it.
    let offered = offered.lock().unwrap();
    assert!(!offered.is_empty(), "at least one strategy attempt was made");
    assert!(
        offered[0] < 16_574,
        "the first attempt reserves the immutable material: offered {} of the admitted 16574: {offered:?}",
        offered[0]
    );
    assert!(
        offered.windows(2).all(|pair| pair[0] >= pair[1]),
        "the offered room never grows across rounds: {offered:?}"
    );
    Ok(())
}

/// The subject's own refusal facts are records of its raw session: they are
/// charged into the very request they describe, and whatever stays outside the
/// window — fresh input, the live tail after an adopted window — is charged
/// inside the reservation that hands a strategy its capacity.
#[tokio::test]
async fn the_runtime_error_facts_are_charged_into_the_request() -> anyhow::Result<()> {
    let (quiet_offered, quiet) = seal_production_shape(0, &[]).await?;
    let (_noisy_offered, noisy) = seal_production_shape(24, &[]).await?;
    let (with_input_offered, with_input) = seal_production_shape(0, &[
        message(&format!("本轮新输入 {}", "z".repeat(800))),
    ])
    .await?;
    assert!(quiet.budget <= 16_574, "the quiet request fits the admitted budget");
    assert!(noisy.budget <= 16_574, "the refusal tail does not break the seal");
    assert!(with_input.budget <= 16_574, "a large fresh input still seals");
    assert!(
        noisy.trigger > quiet.trigger,
        "the refusal facts are charged into the request before compaction: {} vs {}",
        quiet.trigger, noisy.trigger
    );
    assert!(
        noisy.payload.contains("no installed context policy produced a usable window (attempt 23)"),
        "the bounded projection retains the latest refusal fact"
    );
    assert!(
        noisy.payload.contains("24 consecutive runtime_error facts"),
        "the retry tail is folded instead of copied once per failed attempt"
    );
    assert_eq!(noisy.raw_runtime_errors, 24, "the raw failure facts are preserved");
    assert!(
        !quiet.payload.contains("no installed context policy produced a usable window"),
        "the quiet request has no such facts"
    );
    let quiet = quiet_offered.lock().unwrap();
    let with_input = with_input_offered.lock().unwrap();
    assert!(!quiet.is_empty() && !with_input.is_empty());
    assert!(
        with_input[0] < quiet[0],
        "the fresh input is charged inside the reservation: {quiet:?} vs {with_input:?}"
    );
    // Facts inside the compressible history are the strategy's to shrink, so
    // they do not enter the reservation itself; the facts that arrive after an
    // adopted window are its live tail and do. The sealed request carries all
    // of them either way, which is what the budgets above show.
    Ok(())
}

#[tokio::test]
async fn retry_runtime_error_growth_cannot_expand_the_live_tail_without_bound() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (mut subject, offered) = production_shape_subject(store.clone(), agent, 12, true)?;
    let cancel = tokio_util::sync::CancellationToken::new();
    assert!(
        execute_step(1, &[], &mut subject, &cancel).await?.is_none(),
        "the first oversized attempt starts preparation without sealing"
    );
    append_runtime_errors(&store, &subject, 12, 36);
    seal_prepared_step(&mut subject, &[]).await?;
    let sealed = super::frozen_input(&store, &subject.step)?;
    assert!(sealed.context.budget_input_tokens.unwrap() <= 16_574);
    let payload = serde_json::to_string(&sealed.payload)?;
    assert!(
        payload.contains("36 consecutive runtime_error facts"),
        "the adopted window folds the original and newly appended retry facts: {payload}"
    );
    assert_eq!(store.recent_runtime_errors(agent, 1_000)?.len(), 36);
    let offered = offered.lock().unwrap();
    assert!(!offered.is_empty());
    assert!(offered[0] <= 16_574, "retry growth does not grow the offered room: {offered:?}");
    Ok(())
}

#[tokio::test]
async fn a_starved_capacity_refuses_exactly_as_production_reported_it() -> anyhow::Result<()> {
    let registry = shenko_context_policy::PolicyRegistry::new();
    registry
        .install(Arc::new(shenko_compact_budget::BudgetCompact::new(
            shenko_compact_budget::BudgetConfig::default(),
        )))
        .unwrap();
    // The production mandatory window: a system prefix, 15 actively pending
    // call units and range pointers, about 53k tokens of material no strategy
    // may compress.
    let history = shenko_context_policy::MemoryHistory::new();
    history.append(shenko_context_policy::ItemKind::System, "system prompt", 100);
    for call in 0..15 {
        history.append(
            shenko_context_policy::ItemKind::ToolCall {
                call_id: format!("ssh-{call}"),
                tool: "ssh".into(),
                args_ref: format!("ledger://call/ssh-{call}"),
                status: shenko_context_policy::CallStatus::Pending,
            },
            "ssh host deploy".repeat(350),
            3_500,
        );
        history.append(
            shenko_context_policy::ItemKind::User,
            if call == 5 {
                "转发自群聊的最新消息 @3914024488 👉👈".to_string()
            } else {
                format!("old chat message {call}")
            },
            120,
        );
    }
    for n in 0..40 {
        history.append(shenko_context_policy::ItemKind::User, format!("old message {n}"), 200);
        history.append(
            shenko_context_policy::ItemKind::Assistant { cancelled: false },
            format!("old answer {n}"),
            200,
        );
    }
    let used: u32 = history.snapshot().iter().map(|item| item.tokens).sum();
    let starved = shenko_context_policy::ModelCaps {
        model_id: "text-only".into(),
        max_context: 16_574,
        vision: None,
    };
    let refused = match registry.prepare(&history, &starved, used) {
        Ok(_) => anyhow::bail!("the starved mandatory window unexpectedly fit"),
        Err(error) => error,
    };
    let attempts = refused.attempts();
    assert_eq!(attempts.len(), 1);
    assert_eq!(attempts[0].policy, "budget-compact");
    let mandated = match &attempts[0].outcome {
        Err(shenko_context_policy::PolicyError::OverBudget { window, limit }) => {
            assert_eq!(*limit, 16_574, "the refused attempts were given exactly this capacity");
            *window
        }
        other => panic!("expected the production OverBudget refusal, got {other:?}"),
    };
    // The system prefix (100), the 15 unfinished call units (15 x 3,500) and
    // one pointer per dropped run of units.
    assert!(mandated >= 100 + 15 * 3_500, "the mandatory keeps: {mandated}");
    assert!(
        mandated < 100 + 15 * 3_500 + 1_000,
        "only range pointers are added to the mandatory keeps: {mandated}"
    );
    assert!(mandated > 16_574, "the mandatory keeps exceed the starved capacity: {mandated}");

    // With the room the immutable material leaves, the same history produces a
    // usable window: the mandatory keeps plus the small tail budget.
    let room = mandated + 1_000;
    let caps = shenko_context_policy::ModelCaps {
        model_id: "text-only".into(),
        max_context: room,
        vision: None,
    };
    let (prepared, attempts) = registry.prepare(&history, &caps, used).unwrap();
    assert_eq!(prepared.policy.id, "budget-compact", "attempts: {attempts:?}");
    assert!(prepared.cost.window_tokens <= room, "the window fits the room it was offered");
    assert!(prepared.cost.window_tokens >= mandated, "the mandatory keeps are carried");
    assert_eq!(prepared.carried_calls.len(), 15);
    let committed = registry.commit(prepared, &history).unwrap();
    assert_eq!(committed.cost.open_calls, 15);
    Ok(())
}

async fn open_publication_reconciliation_case(
    store: &Arc<Store>,
    subject: &mut SubjectLoopState,
    label: &str,
) -> (shenko_store::channel::ArmedPublication, shenko_types::evidence::ReconciliationCase) {
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let seq = subject.step.step_no;
    execute_step(seq, &[], subject, &cancelled).await.unwrap();
    let sealed = super::frozen_input(store, &subject.step).unwrap();
    let channel_tool = sealed
        .offered_tools
        .as_ref()
        .expect("native tools offered")
        .iter()
        .find(|tool| matches!(tool.executor, shenko_types::tool::ToolExecutor::Channel { .. }))
        .expect("qq channel tool offered")
        .name
        .clone();
    let content = format!("publication {label}");
    let body = chat_body(
        &format!("seed publication {label}"),
        &[(
            channel_tool.as_str(),
            serde_json::json!({"audience": "group", "id": "123456789", "text": content}),
        )],
    );
    record_result_with_response(store, subject, &format!("seed publication {label}"), &body);
    let open = tokio_util::sync::CancellationToken::new();
    execute_step(seq, &[], subject, &open)
        .await
        .unwrap()
        .expect("seed publication step committed");

    let intent_id = store
        .ready_publications(16)
        .unwrap()
        .into_iter()
        .find(|row| row.content == content)
        .expect("seeded publication intent ready")
        .intent_id;

    let dispatch = shenko_types::channel::ChannelDispatch {
        channel: "qq".into(),
        action: shenko_types::channel::ChannelAction::Send,
        platform_action: "send_group_msg".into(),
        params: serde_json::json!({"group_id": "123456789", "message": content}),
        account: "qq:10001".into(),
        tenant: None,
        conversation: Some("group:123456789".into()),
        attachments: vec![],
        contract_digest: shenko_types::object::Digest::blake3(b"shenko.channel/qq/test/1"),
        acceptance_predicate: "onebot_retcode_zero".into(),
        echo: None,
    };
    let armed = store
        .arm_publication(intent_id, &dispatch)
        .unwrap()
        .expect("publication armed");
    store
        .record_publication_unknown(&armed, &format!("http 400 ambiguous ({label})"), None)
        .unwrap();
    store.reconcile_subject_publications().unwrap();
    let case = store
        .open_reconciliation_docket(subject.agent_id, 16)
        .unwrap()
        .into_iter()
        .find(|entry| entry.case.operation_id == armed.operation_id)
        .expect("open reconciliation case in docket")
        .case;
    (armed, case)
}

fn resolve_publication_with_e1(
    store: &Store,
    armed: &shenko_store::channel::ArmedPublication,
    provider_msg_id: &str,
) {
    store
        .record_publication_receipt(
            armed,
            &shenko_types::channel::ChannelReceipt {
                status: "ok".into(),
                retcode: 0,
                accepted: true,
                provider_message_id: Some(provider_msg_id.into()),
                detail: None,
                raw: serde_json::json!({"id": provider_msg_id}),
                observed_at: chrono::Utc::now(),
            },
        )
        .unwrap();
    store.reconcile_subject_publications().unwrap();
}

#[tokio::test]
async fn resolved_reconciliation_case_before_s1_commits_cleanly_without_downgrading() {
    use shenko_context_policy::{CallStatus, HistorySource, ItemKind, StoreHistory, estimate_tokens};
    use shenko_types::evidence::ReconciliationState;

    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let (armed_a, case_a) = open_publication_reconciliation_case(&store, &mut subject, "case-a").await;
    assert_eq!(case_a.state, ReconciliationState::Open);

    let sibling_event = message("sibling input to dispose alongside reconcile");
    admit_web_event(&store, agent, "reconcile-sibling", &sibling_event);

    // Seal S0 while Case A is still open.
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let target_seq = subject.step.step_no;
    execute_step(target_seq, std::slice::from_ref(&sibling_event), &mut subject, &cancelled)
        .await
        .unwrap();
    let sealed = super::frozen_input(&store, &subject.step).unwrap();
    assert!(sealed.offered_tools.is_some());
    assert!(sealed
        .reconciliation_docket
        .iter()
        .any(|entry| entry.case.case_id == case_a.case_id));

    // Before S1 commits, conclusive E1 evidence resolves Case A.
    resolve_publication_with_e1(&store, &armed_a, "msg-e1-resolved-a");
    assert_eq!(
        store.reconciliation_case(case_a.case_id).unwrap().unwrap().state,
        ReconciliationState::Resolved
    );

    // Model emits `reconcile` for Case A alongside a sibling `dispose`.
    let body = chat_body(
        "Acknowledged reconciliation case and disposed sibling event.",
        &[
            (
                "reconcile",
                serde_json::json!({
                    "case_id": case_a.case_id,
                    "reason_refs": case_a.evidence_refs,
                    "remaining_impact": "still uncertain from S0 view; continuing",
                }),
            ),
            (
                "dispose",
                serde_json::json!({
                    "event_id": sibling_event.event_id,
                    "disposition": "acknowledged",
                }),
            ),
        ],
    );
    record_result_with_response(
        &store,
        &mut subject,
        "Acknowledged reconciliation case and disposed sibling event.",
        &body,
    );

    let open = tokio_util::sync::CancellationToken::new();
    let committed = execute_step(target_seq, std::slice::from_ref(&sibling_event), &mut subject, &open)
        .await
        .expect("S1 must commit cleanly even when Case A resolved after S0");
    assert!(committed.is_some(), "step must commit and advance");
    assert_eq!(subject.step.step_no, target_seq + 1);

    // Case A remains Resolved (never overwritten to AcknowledgedUnknown).
    assert_eq!(
        store.reconciliation_case(case_a.case_id).unwrap().unwrap().state,
        ReconciliationState::Resolved
    );
    // Sibling disposition committed normally.
    assert!(
        store
            .event_disposition_commit(agent, sibling_event.event_id)
            .unwrap()
            .is_some(),
        "sibling disposition must commit"
    );

    // Native tool_result receipt records `already_decided` / `resolved` / `is_error == false`.
    let session_id = EntityId(subject.head.branch_id.0);
    let events = store.session_events_range(session_id, 0, i64::MAX).unwrap();
    let reconcile_result = events
        .iter()
        .filter(|event| event.event_type == "tool_result")
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|row| row["tool"].as_str() == Some("reconcile"))
        .expect("reconcile tool_result fact must exist");
    assert_eq!(reconcile_result["is_error"], serde_json::json!(false));
    assert_eq!(
        reconcile_result["evidence"]["status"].as_str(),
        Some("already_decided")
    );
    assert_eq!(
        reconcile_result["evidence"]["current_state"].as_str(),
        Some("resolved")
    );
    assert_eq!(
        reconcile_result["evidence"]["case_id"].as_str(),
        Some(case_a.case_id.to_string().as_str())
    );
    let reconcile_call_id = reconcile_result["intent_id"]
        .as_str()
        .expect("reconcile intent_id")
        .to_owned();

    // Runtime error journal contains `reconciliation_acknowledgement_superseded`.
    let runtime_errors = store.recent_runtime_errors(agent, 20).unwrap();
    let superseded = runtime_errors
        .iter()
        .find(|err| err.kind.as_deref() == Some("reconciliation_acknowledgement_superseded"))
        .expect("reconciliation_acknowledgement_superseded runtime_error must be journaled");
    assert_eq!(superseded.step_no, Some(target_seq));
    let cases = superseded
        .extra
        .as_ref()
        .and_then(|extra| extra["cases"].as_array())
        .expect("extra.cases array");
    assert_eq!(cases.len(), 1);
    assert_eq!(
        cases[0]["case_id"].as_str(),
        Some(case_a.case_id.to_string().as_str())
    );
    assert_eq!(cases[0]["current_state"].as_str(), Some("resolved"));

    // StoreHistory projects the native reconcile call as resolved and never unfinished.
    let history = StoreHistory::new(store.clone(), session_id, Arc::new(estimate_tokens));
    let items = history.read_range(0, u64::MAX).unwrap();
    let call_statuses: Vec<CallStatus> = items
        .iter()
        .filter_map(|item| match &item.kind {
            ItemKind::ToolCall { call_id, status, .. } if call_id == &reconcile_call_id => Some(*status),
            ItemKind::ToolResult { call_id, status } if call_id == &reconcile_call_id => Some(*status),
            _ => None,
        })
        .collect();
    assert_eq!(call_statuses.len(), 2, "both tool_call and tool_result must be present");
    for status in call_statuses {
        assert!(status.is_resolved(), "reconcile call must be resolved, got {status:?}");
        assert!(!status.is_unfinished(), "reconcile call must not be unfinished, got {status:?}");
    }

    // Seal next S0 and confirm `unfinished_call_ids` does not contain the reconcile call.
    execute_step(target_seq + 1, &[], &mut subject, &cancelled).await.unwrap();
    let next_input = super::frozen_input(&store, &subject.step).unwrap();
    assert!(
        !next_input.context.unfinished_call_ids.contains(&reconcile_call_id),
        "already_decided reconcile call must never stay in unfinished_call_ids: {:?}",
        next_input.context.unfinished_call_ids
    );
}

/// Object GC may retire a terminal step's input plan once it falls outside
/// the recovery window; `read_step` then hides the (possibly reclaimed) plan
/// seal while the step stays fully readable. The native-reasoning history
/// projection must keep projecting that step's recorded result: the sealed
/// outcome is self-describing and the history fact binds by exact request/
/// result reference to the step, so a retired plan seal cannot turn the
/// subject's own history into a permanent read conflict.
#[tokio::test]
async fn retired_input_plan_history_still_projects_recorded_result() {
    use shenko_context_policy::{HistorySource, ItemKind, StoreHistory, estimate_tokens};
    use shenko_store::ObjectGcPolicy;

    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let input = message("请写下完整结论");
    admit_web_event(&store, agent, "retired-plan-projection", &input);
    let target_seq = subject.step.step_no;

    // Seal S0 under the native tool plan.
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    execute_step(target_seq, std::slice::from_ref(&input), &mut subject, &cancelled)
        .await
        .unwrap();
    let sealed = super::frozen_input(&store, &subject.step).unwrap();
    assert!(sealed.offered_tools.is_some());

    // Record the result: the AwaitingModel -> ResultRecorded transition joins
    // an assistant history fact bound to this step's exact request/result/
    // outcome references and seals a schema-3 outcome under the native plan.
    let visible = "结论已经写完。";
    let body = chat_body(visible, &[]);
    let recorded_step_id = record_result_with_response(&store, &mut subject, visible, &body);

    // Commit S1; the successor planned row extends the branch.
    let open = tokio_util::sync::CancellationToken::new();
    let committed = execute_step(target_seq, std::slice::from_ref(&input), &mut subject, &open)
        .await
        .expect("S1 must commit cleanly");
    assert!(committed.is_some());

    // One GC pass with a single-step recovery window retires the committed
    // step's input plan.
    let report = store
        .reclaim_retired_objects(&ObjectGcPolicy {
            retain_recent_steps: 1,
            ..ObjectGcPolicy::default()
        })
        .unwrap();
    assert!(report.retired >= 1, "the committed plan must retire: {report:?}");

    assert!(report.released_bytes > 0, "{report:?}");
    let branch = subject.head.branch_id.clone();
    drop(subject);
    drop(store);
    let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas")).unwrap());
    let (head, _) = store.load_subject(agent).unwrap();
    assert_eq!(head.branch_id, branch);
    assert!(crate::outbox::direct_inputs(&store, &head, &[]).unwrap().is_empty());
    assert!(store.web_input_selected_step(agent, input.event_id).unwrap().is_none());
    let inspect = store.step_inspect(agent, recorded_step_id).unwrap().unwrap();
    assert!(inspect.input_plan_pruned);
    assert!(inspect.inputs.is_empty() && inspect.system_prompts.is_empty());
    assert_eq!(inspect.visible_output.as_deref(), Some(visible));
    // The step stays readable with only its plan seal hidden.
    let step = store
        .get_step(&branch, recorded_step_id)
        .unwrap()
        .expect("the committed step remains readable after GC");
    assert!(step.input_plan_ref.is_none());
    assert!(step.model_outcome_ref.is_some());
    let closure = shenko_store::roots::object_closure(&store.cas, vec![step.decision_ref.unwrap()]);
    assert!(closure.missing.is_empty(), "{:?}", closure.missing);

    // The production context projection reads exactly this history: a
    // preparer with native reasoning enabled must not fail on a retired plan
    // and must keep the recorded result projected.
    let session_id = EntityId(branch.0);
    let history = StoreHistory::new(store.clone(), session_id, Arc::new(estimate_tokens))
        .with_native_reasoning(true);
    let items = history.read_range(0, u64::MAX).unwrap();
    assert!(
        items
            .iter()
            .any(|item| matches!(item.kind, ItemKind::Assistant { .. })),
        "the recorded result must stay projected after its plan retired"
    );
}

#[tokio::test]
async fn mixed_reconciliation_docket_skips_resolved_and_acknowledges_open() {
    use shenko_context_policy::{CallStatus, HistorySource, ItemKind, StoreHistory, estimate_tokens};
    use shenko_types::evidence::ReconciliationState;

    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let (armed_a, case_a) = open_publication_reconciliation_case(&store, &mut subject, "mixed-a").await;
    let (_armed_b, case_b) = open_publication_reconciliation_case(&store, &mut subject, "mixed-b").await;

    // Seal S0 with both Case A and Case B open in the docket.
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let target_seq = subject.step.step_no;
    execute_step(target_seq, &[], &mut subject, &cancelled).await.unwrap();
    let sealed = super::frozen_input(&store, &subject.step).unwrap();
    assert!(sealed.reconciliation_docket.iter().any(|e| e.case.case_id == case_a.case_id));
    assert!(sealed.reconciliation_docket.iter().any(|e| e.case.case_id == case_b.case_id));

    // Case A resolves via E1 before S1; Case B stays Open.
    resolve_publication_with_e1(&store, &armed_a, "msg-e1-mixed-a");
    assert_eq!(
        store.reconciliation_case(case_a.case_id).unwrap().unwrap().state,
        ReconciliationState::Resolved
    );
    assert_eq!(
        store.reconciliation_case(case_b.case_id).unwrap().unwrap().state,
        ReconciliationState::Open
    );

    let body = chat_body(
        "Acknowledged both cases from docket.",
        &[
            (
                "reconcile",
                serde_json::json!({
                    "case_id": case_a.case_id,
                    "reason_refs": case_a.evidence_refs,
                    "remaining_impact": "case A uncertain at S0",
                }),
            ),
            (
                "reconcile",
                serde_json::json!({
                    "case_id": case_b.case_id,
                    "reason_refs": case_b.evidence_refs,
                    "remaining_impact": "case B uncertain; continuing",
                }),
            ),
        ],
    );
    record_result_with_response(&store, &mut subject, "Acknowledged both cases from docket.", &body);

    let open = tokio_util::sync::CancellationToken::new();
    let committed = execute_step(target_seq, &[], &mut subject, &open)
        .await
        .expect("mixed docket step must commit S1");
    assert!(committed.is_some());
    assert_eq!(subject.step.step_no, target_seq + 1);

    // Case A stays Resolved; Case B transitions to AcknowledgedUnknown.
    assert_eq!(
        store.reconciliation_case(case_a.case_id).unwrap().unwrap().state,
        ReconciliationState::Resolved
    );
    assert_eq!(
        store.reconciliation_case(case_b.case_id).unwrap().unwrap().state,
        ReconciliationState::AcknowledgedUnknown
    );

    // Verify both native tool_result receipts in raw_session.
    let session_id = EntityId(subject.head.branch_id.0);
    let events = store.session_events_range(session_id, 0, i64::MAX).unwrap();
    let reconcile_results: Vec<serde_json::Value> = events
        .iter()
        .filter(|event| event.event_type == "tool_result")
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .filter(|row| row["tool"].as_str() == Some("reconcile"))
        .collect();
    assert_eq!(reconcile_results.len(), 2);

    let res_a = reconcile_results
        .iter()
        .find(|row| row["evidence"]["case_id"].as_str() == Some(case_a.case_id.to_string().as_str()))
        .expect("Case A tool_result");
    assert_eq!(res_a["is_error"], serde_json::json!(false));
    assert_eq!(res_a["evidence"]["status"].as_str(), Some("already_decided"));
    assert_eq!(res_a["evidence"]["current_state"].as_str(), Some("resolved"));

    let res_b = reconcile_results
        .iter()
        .find(|row| row["evidence"]["case_id"].as_str() == Some(case_b.case_id.to_string().as_str()))
        .expect("Case B tool_result");
    assert_eq!(res_b["is_error"], serde_json::json!(false));
    assert_eq!(
        res_b["evidence"]["status"].as_str(),
        Some("acknowledged_unknown")
    );
    assert!(res_b["evidence"]["acknowledgement_id"].as_str().is_some());

    // Runtime error journal lists only Case A.
    let runtime_errors = store.recent_runtime_errors(agent, 20).unwrap();
    let superseded = runtime_errors
        .iter()
        .find(|err| err.kind.as_deref() == Some("reconciliation_acknowledgement_superseded"))
        .expect("superseded runtime_error journaled");
    let cases = superseded.extra.as_ref().unwrap()["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 1);
    assert_eq!(
        cases[0]["case_id"].as_str(),
        Some(case_a.case_id.to_string().as_str())
    );

    // Neither reconcile call is unfinished in StoreHistory.
    let history = StoreHistory::new(store.clone(), session_id, Arc::new(estimate_tokens));
    let items = history.read_range(0, u64::MAX).unwrap();
    for res in [&res_a, &res_b] {
        let id = res["intent_id"].as_str().unwrap();
        let statuses: Vec<CallStatus> = items
            .iter()
            .filter_map(|item| match &item.kind {
                ItemKind::ToolCall { call_id, status, .. } if call_id == id => Some(*status),
                ItemKind::ToolResult { call_id, status } if call_id == id => Some(*status),
                _ => None,
            })
            .collect();
        assert_eq!(statuses.len(), 2);
        assert!(statuses.iter().all(|s| s.is_resolved() && !s.is_unfinished()));
    }
}

#[tokio::test]
async fn duplicate_reconcile_control_for_one_case_is_rejected_even_if_resolved() {
    use shenko_types::evidence::ReconciliationState;

    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let (armed_a, case_a) = open_publication_reconciliation_case(&store, &mut subject, "dup-a").await;

    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let target_seq = subject.step.step_no;
    execute_step(target_seq, &[], &mut subject, &cancelled).await.unwrap();

    // Resolve Case A before S1 to prove duplicate rejection runs before live store checks.
    resolve_publication_with_e1(&store, &armed_a, "msg-e1-dup-a");
    assert_eq!(
        store.reconciliation_case(case_a.case_id).unwrap().unwrap().state,
        ReconciliationState::Resolved
    );

    let rejected_step_id = subject.step.step_id;
    let branch_id = subject.head.branch_id.clone();
    let body = chat_body(
        "Duplicate reconcile calls.",
        &[
            (
                "reconcile",
                serde_json::json!({
                    "case_id": case_a.case_id,
                    "reason_refs": case_a.evidence_refs,
                    "remaining_impact": "first",
                }),
            ),
            (
                "reconcile",
                serde_json::json!({
                    "case_id": case_a.case_id,
                    "reason_refs": case_a.evidence_refs,
                    "remaining_impact": "second",
                }),
            ),
        ],
    );
    record_result_with_response(&store, &mut subject, "Duplicate reconcile calls.", &body);

    let open = tokio_util::sync::CancellationToken::new();
    let committed = execute_step(target_seq, &[], &mut subject, &open)
        .await
        .expect("duplicate reconcile control must route through R0 rejection, not crash");
    assert!(committed.is_none(), "rejected step must not commit");

    let retired = store.get_step(&branch_id, rejected_step_id).unwrap().unwrap();
    assert_eq!(retired.state, SubjectStepState::Retired);
    let rejection: ControlOutputRejection = serde_json::from_slice(
        &super::read_sealed(&store, retired.retry_reason_ref.as_ref().unwrap()).unwrap(),
    )
    .unwrap();
    assert_eq!(rejection.error.code, "CONTROL_PROTOCOL_INVALID");
    assert_eq!(
        rejection.error.details["reason"].as_str(),
        Some("duplicate reconcile control for one case")
    );
    assert_eq!(
        store.reconciliation_case(case_a.case_id).unwrap().unwrap().state,
        ReconciliationState::Resolved
    );
    assert!(
        !store
            .recent_runtime_errors(agent, 20)
            .unwrap()
            .iter()
            .any(|err| err.kind.as_deref() == Some("reconciliation_acknowledgement_superseded")),
        "rejected step must not emit superseded acknowledgement journal"
    );
}

/// Somebody else always writes while a step is sealed on a slow disk. Rows the
/// step never read must not make it start over until it gives up.
#[tokio::test]
async fn a_step_commits_while_others_keep_writing() {
    use shenko_types::authority::{CommitAdmission, CommitAuthorityGrant, CommitAuthorityGuard, CommitAuthorityProvider, CommitAuthorityStamp};
    use shenko_types::{error::ShenkoError, object::Digest};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Guard(CommitAuthorityStamp);
    impl CommitAuthorityGuard for Guard {
        fn stamp(&self) -> Option<&CommitAuthorityStamp> { Some(&self.0) }
    }
    /// The step takes its authority again right after each seal.
    struct Busy { stamp: CommitAuthorityStamp, store: Arc<Store>, writes: AtomicUsize }
    impl CommitAuthorityProvider for Busy {
        fn source_id(&self) -> &str { &self.stamp.source_id }
        fn prepare(&self, _: &CommitAdmission) -> Result<Option<CommitAuthorityGrant>, ShenkoError> { Ok(None) }
        fn acquire(&self, _: Option<&CommitAuthorityGrant>) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
            self.writes.fetch_add(1, Ordering::AcqRel);
            self.store.record_memory_document_migrations(&[shenko_store::MemoryDocumentMigrationUpdate {
                entry_id: EntityId::new(), agent_id: self.stamp.subject_id, state: "skipped".into(), ..Default::default()
            }])?;
            Ok(Box::new(Guard(self.stamp.clone())))
        }
    }

    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let busy = Arc::new(Busy {
        stamp: CommitAuthorityStamp {
            source_id: "fixture.busy".into(), holder_id: EntityId::new(), subject_id: agent,
            branch_id: subject.head.branch_id.clone(), revision: Digest::blake3(b"fixture.busy"),
        },
        store: store.clone(), writes: AtomicUsize::new(0),
    });
    store.attach_commit_authority(busy.clone()).unwrap();
    store.activate_runtime_authority(&subject.head).unwrap();
    (subject.head, subject.step) = store.load_subject(agent).unwrap();
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let seq = subject.step.step_no;
    execute_step(seq, &[], &mut subject, &cancelled).await.unwrap();
    let body = chat_body("still here", &[]);
    record_result_with_response(&store, &mut subject, "still here", &body);

    let before = busy.writes.load(Ordering::Acquire);
    let open = tokio_util::sync::CancellationToken::new();
    let committed = execute_step(seq, &[], &mut subject, &open).await;
    assert!(busy.writes.load(Ordering::Acquire) > before);
    assert!(committed.expect("unrelated writes must not refuse the step").is_some());
    assert_eq!(subject.step.step_no, seq + 1);
}

#[tokio::test]
async fn authority_ungranted_toctou_between_prepare_and_apply_retries_cleanly() {
    use shenko_types::{
        authority::{CommitAdmission, CommitAuthorityGrant, CommitAuthorityGuard, CommitAuthorityProvider, CommitAuthorityStamp},
        evidence::ReconciliationState,
        object::Digest,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct LocalGuard(CommitAuthorityStamp);
    impl CommitAuthorityGuard for LocalGuard {
        fn stamp(&self) -> Option<&CommitAuthorityStamp> {
            Some(&self.0)
        }
    }

    struct ResolveInPrepareAuthority {
        stamp: CommitAuthorityStamp,
        store: Arc<Store>,
        armed: shenko_store::channel::ArmedPublication,
        inject_ready: AtomicBool,
        triggered: AtomicBool,
        prepares: AtomicUsize,
    }

    impl CommitAuthorityProvider for ResolveInPrepareAuthority {
        fn source_id(&self) -> &str {
            &self.stamp.source_id
        }
        fn prepare(
            &self,
            admission: &CommitAdmission,
        ) -> Result<Option<CommitAuthorityGrant>, shenko_types::error::ShenkoError> {
            if self.inject_ready.load(Ordering::Acquire)
                && admission.conflict_key.contains("/successor/")
            {
                self.prepares.fetch_add(1, Ordering::AcqRel);
                if !self.triggered.swap(true, Ordering::AcqRel) {
                    // Inject E1 resolution right between `prepare_step_transition`
                    // and `apply_step_transition` while returning `Ok(None)` (local
                    // availability branch, no consensus grant).
                    resolve_publication_with_e1(&self.store, &self.armed, "msg-e1-toctou-local");
                }
            }
            Ok(None)
        }
        fn acquire(
            &self,
            _grant: Option<&CommitAuthorityGrant>,
        ) -> Result<Box<dyn CommitAuthorityGuard>, shenko_types::error::ShenkoError> {
            Ok(Box::new(LocalGuard(self.stamp.clone())))
        }
    }

    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let (armed_a, case_a) =
        open_publication_reconciliation_case(&store, &mut subject, "toctou-local").await;

    let stamp = CommitAuthorityStamp {
        source_id: "fixture.toctou.local".into(),
        holder_id: EntityId::new(),
        subject_id: agent,
        branch_id: subject.head.branch_id.clone(),
        revision: Digest::blake3(b"fixture.toctou.local"),
    };
    let authority = Arc::new(ResolveInPrepareAuthority {
        stamp,
        store: store.clone(),
        armed: armed_a,
        inject_ready: AtomicBool::new(false),
        triggered: AtomicBool::new(false),
        prepares: AtomicUsize::new(0),
    });
    store.attach_commit_authority(authority.clone()).unwrap();
    store.activate_runtime_authority(&subject.head).unwrap();
    let (head, step) = store.load_subject(agent).unwrap();
    subject.head = head;
    subject.step = step;

    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let target_seq = subject.step.step_no;
    execute_step(target_seq, &[], &mut subject, &cancelled).await.unwrap();

    let body = chat_body(
        "Acknowledging case A under local authority.",
        &[(
            "reconcile",
            serde_json::json!({
                "case_id": case_a.case_id,
                "reason_refs": case_a.evidence_refs,
                "remaining_impact": "still open at S0 and pre-S1 check",
            }),
        )],
    );
    record_result_with_response(
        &store,
        &mut subject,
        "Acknowledging case A under local authority.",
        &body,
    );

    authority.inject_ready.store(true, Ordering::Release);
    let open = tokio_util::sync::CancellationToken::new();
    let committed = execute_step(target_seq, &[], &mut subject, &open)
        .await
        .expect("ungranted prepared transition conflict must clean up and commit via bounded retry");
    assert!(committed.is_some());
    assert_eq!(subject.step.step_no, target_seq + 1);
    assert_eq!(authority.prepares.load(Ordering::Acquire), 2);
    assert_eq!(
        store.reconciliation_case(case_a.case_id).unwrap().unwrap().state,
        ReconciliationState::Resolved
    );

    let session_id = EntityId(subject.head.branch_id.0);
    let reconcile_result = store
        .session_events_range(session_id, 0, i64::MAX)
        .unwrap()
        .into_iter()
        .filter(|event| event.event_type == "tool_result")
        .filter_map(|event| serde_json::from_str::<serde_json::Value>(&event.data).ok())
        .find(|row| row["tool"].as_str() == Some("reconcile"))
        .expect("reconcile tool_result must exist");
    assert_eq!(reconcile_result["is_error"], serde_json::json!(false));
    assert_eq!(
        reconcile_result["evidence"]["status"].as_str(),
        Some("already_decided")
    );
    assert_eq!(
        reconcile_result["evidence"]["current_state"].as_str(),
        Some("resolved")
    );
    assert!(
        store
            .recent_runtime_errors(agent, 20)
            .unwrap()
            .iter()
            .any(|err| err.kind.as_deref() == Some("reconciliation_acknowledgement_superseded")),
        "superseded acknowledgement journal must be recorded after bounded retry"
    );
}

#[tokio::test]
async fn authority_quorum_grant_toctou_preserves_prepared_transition_without_masking_conflict() {
    use shenko_types::{
        authority::{CommitAdmission, CommitAuthorityGrant, CommitAuthorityGuard, CommitAuthorityProvider, CommitAuthorityStamp},
        error::ShenkoError,
        evidence::ReconciliationState,
        object::Digest,
    };
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    struct QuorumGuard(CommitAuthorityStamp);
    impl CommitAuthorityGuard for QuorumGuard {
        fn stamp(&self) -> Option<&CommitAuthorityStamp> {
            Some(&self.0)
        }
    }

    struct QuorumResolveAuthority {
        stamp: CommitAuthorityStamp,
        store: Arc<Store>,
        armed: shenko_store::channel::ArmedPublication,
        inject_ready: AtomicBool,
        triggered: AtomicBool,
        prepares: AtomicUsize,
        unmaterialized: AtomicUsize,
    }

    impl CommitAuthorityProvider for QuorumResolveAuthority {
        fn source_id(&self) -> &str {
            &self.stamp.source_id
        }
        fn prepare(
            &self,
            admission: &CommitAdmission,
        ) -> Result<Option<CommitAuthorityGrant>, ShenkoError> {
            if self.inject_ready.load(Ordering::Acquire)
                && admission.conflict_key.contains("/successor/")
            {
                self.prepares.fetch_add(1, Ordering::AcqRel);
                if !self.triggered.swap(true, Ordering::AcqRel) {
                    resolve_publication_with_e1(&self.store, &self.armed, "msg-e1-toctou-quorum");
                }
            }
            Ok(Some(CommitAuthorityGrant {
                admission: admission.clone(),
                grant_id: format!("chosen:{}", admission.action_id),
                proof: serde_json::json!({"test": "quorum-chosen"}),
                replayed: false,
            }))
        }
        fn acquire(
            &self,
            _grant: Option<&CommitAuthorityGrant>,
        ) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
            Ok(Box::new(QuorumGuard(self.stamp.clone())))
        }
        fn action_unmaterialized(&self, _grant: &CommitAuthorityGrant) {
            self.unmaterialized.fetch_add(1, Ordering::AcqRel);
        }
    }

    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let (armed_a, case_a) =
        open_publication_reconciliation_case(&store, &mut subject, "toctou-quorum").await;

    let stamp = CommitAuthorityStamp {
        source_id: "fixture.toctou.quorum".into(),
        holder_id: EntityId::new(),
        subject_id: agent,
        branch_id: subject.head.branch_id.clone(),
        revision: Digest::blake3(b"fixture.toctou.quorum"),
    };
    let authority = Arc::new(QuorumResolveAuthority {
        stamp,
        store: store.clone(),
        armed: armed_a,
        inject_ready: AtomicBool::new(false),
        triggered: AtomicBool::new(false),
        prepares: AtomicUsize::new(0),
        unmaterialized: AtomicUsize::new(0),
    });
    store.attach_commit_authority(authority.clone()).unwrap();
    store.activate_runtime_authority(&subject.head).unwrap();
    let (head, step) = store.load_subject(agent).unwrap();
    subject.head = head;
    subject.step = step;

    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let target_seq = subject.step.step_no;
    execute_step(target_seq, &[], &mut subject, &cancelled).await.unwrap();

    let body = chat_body(
        "Acknowledging case A under quorum authority.",
        &[(
            "reconcile",
            serde_json::json!({
                "case_id": case_a.case_id,
                "reason_refs": case_a.evidence_refs,
                "remaining_impact": "still open at S0 and pre-S1 check",
            }),
        )],
    );
    record_result_with_response(
        &store,
        &mut subject,
        "Acknowledging case A under quorum authority.",
        &body,
    );

    let head_before = subject.head.clone();
    authority.inject_ready.store(true, Ordering::Release);
    let open = tokio_util::sync::CancellationToken::new();
    let err = execute_step(target_seq, &[], &mut subject, &open)
        .await
        .expect_err("quorum-chosen prepared transition conflict must surface without conflicting retry");
    assert!(
        matches!(&err, ShenkoError::Conflict(msg) if msg.contains("predecessor/schema differs for reconciliation_cases")),
        "must preserve the original apply_rows conflict instead of masking with reserved-position error: {err:?}"
    );
    assert_eq!(
        authority.prepares.load(Ordering::Acquire),
        1,
        "must not submit a second conflicting proposal for an already-chosen quorum position"
    );
    assert_eq!(
        authority.unmaterialized.load(Ordering::Acquire),
        1,
        "unmaterialized quorum grant must notify the authority provider for recovery"
    );
    assert!(
        store.has_prepared_step_transition(&head_before).unwrap(),
        "quorum-chosen prepared transition row must stay durable for recovery"
    );
    assert_eq!(
        store.reconciliation_case(case_a.case_id).unwrap().unwrap().state,
        ReconciliationState::Resolved
    );
}

#[tokio::test]
async fn participation_speak_accepts_post_listen_history_invitation_and_rejects_pre_listen_replay() {
    use shenko_types::channel::{
        ChannelActor, ChannelContent, ChannelEnvelope, ChannelReplyTarget,
    };

    fn qq_group_event(group_id: &str, message_id: &str, text: &str) -> shenko_types::inbox::InboxEvent {
        let envelope = ChannelEnvelope {
            schema_version: 1,
            provider: "qq".into(),
            account: "qq:10000".into(),
            tenant: None,
            transport_identity_domain: "napcat".into(),
            conversation: Some(group_id.into()),
            thread: None,
            message_id: message_id.into(),
            source_event_revision: None,
            occurred_at: None,
            received_at: chrono::Utc::now(),
            actor: ChannelActor {
                platform_id: "user-1".into(),
                display_name: Some("member".into()),
                alias: None,
                person_ref: None,
                role_grant_ref: None,
                group_role: None,
                own_account: Some(false),
            },
            content: ChannelContent {
                text: text.into(),
                segments: vec![],
                mentions: vec![],
                reply_to: None,
            },
            reply_target: Some(ChannelReplyTarget {
                kind: "group".into(),
                id: group_id.into(),
                label: format!("group {group_id}"),
                account: "qq:10000".into(),
                tenant: None,
                conversation: Some(group_id.into()),
                shape: None,
            }),
            attachments: vec![],
            raw_ref: None,
        };
        shenko_types::inbox::InboxEvent {
            event_id: EntityId::new(),
            kind: shenko_types::inbox::InboxEventKind::Message,
            payload: serde_json::to_value(envelope).unwrap(),
            created_at: chrono::Utc::now(),
            source: "napcat".into(),
        }
    }

    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent).unwrap();
    let branch = EntityId(subject.head.branch_id.0);
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let open = tokio_util::sync::CancellationToken::new();

    // Step 1: a pre-listen message in the group.
    let before = qq_group_event("99001", "m-1", "hello before quiet");
    execute_step(1, std::slice::from_ref(&before), &mut subject, &cancelled).await.unwrap();
    let body = chat_body("Noted.", &[]);
    record_result_with_response(&store, &mut subject, "Noted.", &body);
    execute_step(1, &[], &mut subject, &open).await.unwrap();

    // Step 2: group asks to listen; subject commits participation(listen).
    let listen_msg = qq_group_event("99001", "m-2", "please stay quiet");
    execute_step(2, std::slice::from_ref(&listen_msg), &mut subject, &cancelled).await.unwrap();
    let body = chat_body(
        "Staying quiet.",
        &[(
            "participation",
            serde_json::json!({
                "event_id": listen_msg.event_id,
                "state": "listen",
                "reason": "group asked for quiet",
            }),
        )],
    );
    record_result_with_response(&store, &mut subject, "Staying quiet.", &body);
    execute_step(2, &[], &mut subject, &open).await.unwrap();
    assert_eq!(store.listening_conversations(agent, branch).unwrap().len(), 1);

    // Step 3: new invitation arrives, subject runs work first without speaking yet.
    let invite = qq_group_event("99001", "m-3", "please search and answer this");
    execute_step(3, std::slice::from_ref(&invite), &mut subject, &cancelled).await.unwrap();
    let body = chat_body("Checking first.", &[]);
    record_result_with_response(&store, &mut subject, "Checking first.", &body);
    execute_step(3, &[], &mut subject, &open).await.unwrap();
    assert_eq!(store.listening_conversations(agent, branch).unwrap().len(), 1);

    // Step 4: after tool step (no new inbound messages in current ctx.events):
    // pre-listen and listen messages are rejected; post-listen invitation is accepted.
    execute_step(4, &[], &mut subject, &cancelled).await.unwrap();
    let sealed = super::frozen_input(&store, &subject.step).unwrap();
    let tools = crate::native_output::catalog(&subject).unwrap();
    let ctx = crate::native_output::DecisionContext {
        child_only: &[],
        channels: &subject.channels,
        wait: None,
        events: &sealed.events,
        store: &store,
        source: &sealed.context.source,
    };
    for stale in [before.event_id, listen_msg.event_id] {
        let raw = store
            .cas
            .seal_object(b"Try stale speak.", "text/plain", "fixture", "raw", 1)
            .unwrap()
            .object;
        let outcome = shenko_types::subject::SubjectModelOutcome {
            schema_version: 3,
            request_id: EntityId::new(),
            result_ref: raw.clone(),
            stop_reason: "tool_use".into(),
            tool_calls: vec![shenko_types::output::ProviderToolCall {
                id: "call_stale".into(),
                name: "participation".into(),
                arguments: serde_json::json!({
                    "event_id": stale,
                    "state": "speak",
                    "reason": "replaying old message",
                })
                .to_string(),
            }],
            raw_response: "{}".into(),
            usage: None,
        };
        let parsed = crate::native_output::parse(
            subject.step.step_id,
            raw,
            "Try stale speak.",
            &outcome,
            &tools,
            &ctx,
            false,
        )
        .unwrap();
        assert!(
            matches!(parsed.controls[0].action, shenko_types::output::OutputAction::ToolError { .. }),
            "stale event {stale} must not unlock listen mode: {:?}",
            parsed.controls[0].action
        );
    }

    let body = chat_body(
        "Resuming speech for the post-listen invitation.",
        &[(
            "participation",
            serde_json::json!({
                "event_id": invite.event_id,
                "state": "speak",
                "reason": "new invitation arrived after listen",
            }),
        )],
    );
    record_result_with_response(
        &store,
        &mut subject,
        "Resuming speech for the post-listen invitation.",
        &body,
    );
    execute_step(4, &[], &mut subject, &open).await.unwrap();
    assert!(
        store.listening_conversations(agent, branch).unwrap().is_empty(),
        "post-listen invitation in frozen history must settle speak through S1"
    );
}

#[tokio::test]
async fn semantic_wait_start_rejection_discloses_active_wait_details() {
    let (_dir, store, agent) = fixture();
    let (_offline, handle) = shenko_broker::broker::Broker::offline().unwrap();
    let mut subject = state(store.clone(), agent).unwrap().with_broker(handle);
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let open = tokio_util::sync::CancellationToken::new();

    // Step 1: start an active semantic wait.
    execute_step(1, &[], &mut subject, &cancelled).await.unwrap();
    let body = chat_body(
        "Starting wait.",
        &[(
            "semantic_wait",
            serde_json::json!({
                "action": "start",
                "condition": "wait for tool result",
                "max_wait_secs": 300,
                "quiet": false,
            }),
        )],
    );
    record_result_with_response(&store, &mut subject, "Starting wait.", &body);
    execute_step(1, &[], &mut subject, &open).await.unwrap();
    let active = store.semantic_wait(agent).unwrap().expect("active wait committed");

    // Step 2: attempting `start` again discloses wait_id, deadline/remaining secs, and valid actions.
    execute_step(2, &[], &mut subject, &cancelled).await.unwrap();
    let sealed = super::frozen_input(&store, &subject.step).unwrap();
    let tools = crate::native_output::catalog(&subject).unwrap();
    let ctx = crate::native_output::DecisionContext {
        child_only: &[],
        channels: &subject.channels,
        wait: Some(&active),
        events: &sealed.events,
        store: &store,
        source: &sealed.context.source,
    };
    let raw = store
        .cas
        .seal_object(b"Try duplicate start.", "text/plain", "fixture", "raw", 1)
        .unwrap()
        .object;
    let outcome = shenko_types::subject::SubjectModelOutcome {
        schema_version: 3,
        request_id: EntityId::new(),
        result_ref: raw.clone(),
        stop_reason: "tool_use".into(),
        tool_calls: vec![shenko_types::output::ProviderToolCall {
            id: "call_dup_start".into(),
            name: "semantic_wait".into(),
            arguments: serde_json::json!({
                "action": "start",
                "condition": "second wait",
                "max_wait_secs": 120,
                "quiet": false,
            })
            .to_string(),
        }],
        raw_response: "{}".into(),
        usage: None,
    };
    let parsed = crate::native_output::parse(
        subject.step.step_id,
        raw,
        "Try duplicate start.",
        &outcome,
        &tools,
        &ctx,
        false,
    )
    .unwrap();
    match &parsed.controls[0].action {
        shenko_types::output::OutputAction::ToolError { reason } => {
            assert!(reason.contains(&active.wait_id.to_string()), "{reason}");
            assert!(reason.contains("剩余约"), "{reason}");
            assert!(reason.contains("continue") && reason.contains("replace") && reason.contains("end"), "{reason}");
        }
        other => panic!("expected ToolError disclosing active wait, got {other:?}"),
    }
}

#[tokio::test]
async fn context_collect_hook_contributions_merge_seal_and_withdraw_on_s0() {
    use shenko_context_policy::contribution::{ContributionPayload, scope_wide};
    use shenko_kernel::hooks::{
        HOOK_SCHEMA_VERSION, HookEntry, HookHandler, HookPayload, HookPointId, HookRegistry,
        HookResult, HookSpec, STANDARD_HOOK_POINT_MAJOR,
    };
    use shenko_types::object::{ArtifactRef, SchemaRef, VersionRef};
    use shenko_types::plugin_runtime::{
        ContextCollectRequest, ContextContribution, ContributionKind, ContributionLifetime,
        ContributionSlot, ContributionSource,
    };

    struct SyntheticCollectHook {
        store: Arc<Store>,
        plugin_id: EntityId,
    }

    #[async_trait::async_trait]
    impl HookHandler for SyntheticCollectHook {
        async fn handle(&self, payload: &HookPayload) -> anyhow::Result<HookResult> {
            let HookPayload::Custom { value, .. } = payload else {
                return Ok(HookResult::NoChange);
            };
            let req: ContextCollectRequest = serde_json::from_value(value.clone())?;
            for selected in &req.selected_events {
                let raw_id = selected.raw_event_id.expect("a staged history row");
                assert_ne!(selected.event_id, raw_id);
                let row = self.store.branch_history_event(req.scope_id, raw_id)?.unwrap();
                let data: serde_json::Value = serde_json::from_str(&row.data)?;
                assert_eq!(data["inbox_event"]["event_id"], serde_json::json!(selected.event_id));
            }
            let text = format!("[hook continuity step={}] events={}", req.step_no, req.selected_events.len());
            let bytes = ContributionPayload::seal(&text)?;
            let sealed = self.store.cas.seal_object(
                &bytes, "application/json", "context-contribution", "test-hook", 1,
            )?;
            let tokens = u64::from(shenko_context_policy::estimate_tokens(&text));
            Ok(HookResult::Contribute {
                items: vec![ContextContribution {
                    key: "test.continuity".into(),
                    slot: ContributionSlot::TransientReminder,
                    source: ContributionSource {
                        plugin_id: self.plugin_id,
                        plugin_version: "0.1.0".into(),
                        artifact_digest: None,
                        kind: ContributionKind::Reminder,
                    },
                    scope: scope_wide(req.scope_id),
                    input_revision: format!("step-{}", req.step_no),
                    lifetime: ContributionLifetime::ThisRequest,
                    required: false,
                    budget_tokens: tokens,
                    tokens,
                    data: sealed.object,
                    prepared_at_ms: chrono::Utc::now().timestamp_millis(),
                }],
            })
        }
    }

    let (_dir, store, agent) = fixture();
    let hooks = Arc::new(HookRegistry::new());
    let plugin_id = EntityId::new();
    let publication = hooks
        .install_generation(vec![HookEntry::new(
            HookSpec {
                hook_id: EntityId::new(),
                plugin_id,
                point: HookPointId::CONTEXT_COLLECT,
                name: "test.continuity".into(),
                schema_version: HOOK_SCHEMA_VERSION,
                point_major: STANDARD_HOOK_POINT_MAJOR,
                implementation: VersionRef {
                    artifact: ArtifactRef {
                        digest: shenko_types::object::Digest::blake3(b"test-continuity"),
                        locator: "test:continuity".into(),
                    },
                    symbol: "test.continuity".into(),
                    schema: SchemaRef {
                        name: "context-collect".into(),
                        major: STANDARD_HOOK_POINT_MAJOR,
                        digest: shenko_types::object::Digest::blake3(b"context-collect/v1"),
                    },
                },
                after: Vec::new(),
                before: Vec::new(),
                requires: Vec::new(),
                possible_model_call: false,
                deterministic: true,
            },
            Arc::new(SyntheticCollectHook { store: Arc::clone(&store), plugin_id }),
        )])
        .unwrap();

    let mut subject = state(store, agent).unwrap().with_hooks(Arc::clone(&hooks));
    let event = message("你好，检查一下上下文收集钩子");
    let snapshot = hooks.snapshot();
    let prepared = crate::context_projection::prepare_context_with_hooks(
        &mut subject,
        std::slice::from_ref(&event),
        Some(&snapshot),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(prepared.contributions.len(), 1);
    assert!(prepared.contribution_tokens > 0);
    let rendered: String = prepared
        .payload
        .messages
        .iter()
        .flat_map(|m| &m.parts)
        .filter_map(|p| match p {
            shenko_broker::request::InferencePart::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(rendered.contains("[hook continuity step=1] events=1"), "{rendered}");

    // Withdrawing the hook leaves no contribution on the next projection.
    hooks.withdraw_generation(&publication).unwrap();
    let snapshot_after = hooks.snapshot();
    let after = crate::context_projection::prepare_context_with_hooks(
        &mut subject,
        std::slice::from_ref(&event),
        Some(&snapshot_after),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(after.contributions.is_empty());
}

#[tokio::test]
async fn identity_tool_full_echo_provenance_history_and_restore_non_blocking() {
    use shenko_types::cognition::{ConstitutionChapter, ConstitutionDecision};

    let (_dir, store, agent) = fixture();
    let genesis_identity =
        shenko_identity::DefaultIdentityPolicy::genesis(agent, Some("青岚"));
    let base = store.initialize_identity(&genesis_identity).unwrap();
    let baseline = shenko_identity::DefaultIdentityPolicy::revise(
        &base,
        &[
            shenko_types::identity::IdentityChange::Soul("保持清醒、诚实与善意。".into()),
            shenko_types::identity::IdentityChange::Personality("温和直接".into()),
        ],
        shenko_types::identity::IdentitySource::Operator,
    )
    .unwrap();
    store.append_identity(&baseline, base.revision).unwrap();

    let mut subject = state(store.clone(), agent).unwrap();

    // Verify 4-tier system_prompt section order:
    // 1. Without constitution -> 3 sections, zero constitution text.
    let without = super::stable_system_prompt_with_frame(
        &subject,
        None,
        Some(&ConstitutionDecision::Absent),
    );
    let labels_without: Vec<&str> = without.sections.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(labels_without, vec!["主体角色", "正文与工具", "身份"]);
    assert!(!without.text.contains("## 已安装的宪法"));

    // 2. With constitution -> 4 sections in exact order, constitution strictly ABOVE persona_section.
    let sample_chapters = vec![ConstitutionChapter {
        unit_id: "constitution.01-overview-and-hierarchy".into(),
        revision: "0.1.0".into(),
        title: "第一章：总纲".into(),
        capability_card: "总纲卡片".into(),
        body: "宪法正文。".into(),
        pinned: true,
    }];
    let with = super::stable_system_prompt_with_frame(
        &subject,
        None,
        Some(&ConstitutionDecision::Installed {
            chapters: sample_chapters,
        }),
    );
    let labels_with: Vec<&str> = with.sections.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(
        labels_with,
        vec!["主体角色", "正文与工具", "已安装的宪法", "身份"]
    );
    let const_pos = with.text.find("## 已安装的宪法").unwrap();
    let persona_pos = with.text.find("## 你自己（第 2 版）").unwrap();
    assert!(const_pos < persona_pos, "constitution must appear above persona_section");
    assert!(
        with.text[persona_pos..].contains("也不能覆盖或抵触上方已安装的宪法"),
        "persona_section must state that identity does not override installed constitution"
    );

    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let open = tokio_util::sync::CancellationToken::new();

    // Step 1: external group event arrives; subject calls legacy-shape `identity`
    // update (`{"field":"soul","value":"..."}`) — MUST NOT be blocked by channel/sender,
    // MUST record factual provenance, and MUST echo all three fields in tool_result.
    let group_ev = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({
            "channel": "qq",
            "audience": "group",
            "id": "99002",
            "text": "test non-blocking identity edit",
        }),
        created_at: chrono::Utc::now(),
        source: "napcat".into(),
    };
    execute_step(1, std::slice::from_ref(&group_ev), &mut subject, &cancelled)
        .await
        .unwrap();
    let update_body = chat_body(
        "Updating soul.",
        &[(
            "identity",
            serde_json::json!({
                "field": "soul",
                "value": "一条需要回退的临时灵魂内容。",
            }),
        )],
    );
    record_result_with_response(&store, &mut subject, "Updating soul.", &update_body);
    execute_step(1, &[], &mut subject, &open).await.unwrap();

    let after_update = store.latest_identity(agent).unwrap().unwrap();
    assert_eq!(after_update.revision, 3);
    assert_eq!(
        after_update.soul.as_deref(),
        Some("一条需要回退的临时灵魂内容。")
    );
    let prov = after_update
        .provenance
        .as_ref()
        .expect("factual provenance recorded");
    assert!(
        prov.trigger_channels.iter().any(|c| c == "napcat:group"),
        "trigger channels should record napcat:group: {:?}",
        prov.trigger_channels
    );
    assert!(prov.trigger_event_ids.contains(&group_ev.event_id));

    let session_id = EntityId(subject.head.branch_id.0);
    let read_tool_results = || -> Vec<serde_json::Value> {
        store
            .session_events_range(session_id, 0, i64::MAX)
            .unwrap()
            .into_iter()
            .filter(|ev| ev.event_type == "tool_result")
            .map(|ev| serde_json::from_str::<serde_json::Value>(&ev.data).unwrap())
            .collect()
    };
    let update_result = read_tool_results().pop().expect("update tool_result");
    assert_eq!(update_result["evidence"]["op"], serde_json::json!("update"));
    assert_eq!(
        update_result["evidence"]["changed_fields"],
        serde_json::json!(["soul"])
    );
    assert_eq!(
        update_result["evidence"]["current"]["name"],
        serde_json::json!("青岚")
    );
    assert_eq!(
        update_result["evidence"]["current"]["soul"],
        serde_json::json!("一条需要回退的临时灵魂内容。")
    );
    assert_eq!(
        update_result["evidence"]["current"]["personality"],
        serde_json::json!("温和直接")
    );

    // Step 2: `op: "history"` is read-only (does not bump revision) and returns
    // full current snapshot + history with provenance.
    execute_step(2, &[], &mut subject, &cancelled).await.unwrap();
    let history_body = chat_body(
        "Inspecting identity history.",
        &[("identity", serde_json::json!({ "op": "history", "limit": 10 }))],
    );
    record_result_with_response(
        &store,
        &mut subject,
        "Inspecting identity history.",
        &history_body,
    );
    execute_step(2, &[], &mut subject, &open).await.unwrap();
    assert_eq!(store.latest_identity(agent).unwrap().unwrap().revision, 3);
    let history_result = read_tool_results().pop().expect("history tool_result");
    assert_eq!(
        history_result["evidence"]["op"],
        serde_json::json!("history")
    );
    assert_eq!(
        history_result["evidence"]["total_revisions"],
        serde_json::json!(3)
    );
    assert_eq!(
        history_result["evidence"]["history"].as_array().unwrap().len(),
        3
    );

    // Step 3: `op: "restore"` to revision 2 appends revision 4 monotonically,
    // restores baseline soul, records `restored_from_revision: 2`, and echoes all 3 fields.
    execute_step(3, &[], &mut subject, &cancelled).await.unwrap();
    let restore_body = chat_body(
        "Restoring identity to revision 2.",
        &[("identity", serde_json::json!({ "op": "restore", "target_revision": 2 }))],
    );
    record_result_with_response(
        &store,
        &mut subject,
        "Restoring identity to revision 2.",
        &restore_body,
    );
    execute_step(3, &[], &mut subject, &open).await.unwrap();
    let restored = store.latest_identity(agent).unwrap().unwrap();
    assert_eq!(restored.revision, 4);
    assert_eq!(restored.soul.as_deref(), Some("保持清醒、诚实与善意。"));
    assert_eq!(
        restored
            .provenance
            .as_ref()
            .and_then(|p| p.restored_from_revision),
        Some(2)
    );
    let restore_result = read_tool_results().pop().expect("restore tool_result");
    assert_eq!(
        restore_result["evidence"]["op"],
        serde_json::json!("restore")
    );
    assert_eq!(
        restore_result["evidence"]["changed_fields"],
        serde_json::json!(["soul"])
    );
    assert_eq!(
        restore_result["evidence"]["current"]["soul"],
        serde_json::json!("保持清醒、诚实与善意。")
    );
    assert_eq!(
        restore_result["evidence"]["current"]["personality"],
        serde_json::json!("温和直接")
    );
}

#[tokio::test]
async fn obligation_branch_history_scoped_refusal_child_hints_and_cancel_cleanup() {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let service = Arc::new(crate::NativeChildService::new(
        store.clone(),
        subject.head.software_generation.clone(),
    ));
    service
        .install(Arc::new(GatedHandler {
            store: store.clone(),
            started: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
            hold_reconcile: false,
        }))
        .unwrap();
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let open = tokio_util::sync::CancellationToken::new();

    // Step 1 commits with an incoming user event `historical` and delegates one child task.
    let historical = message("please check logs later");
    execute_step(1, std::slice::from_ref(&historical), &mut subject, &cancelled)
        .await
        .unwrap();
    let delegate_tool = shenko_types::tool::provider_tool_name("task", "cognition.unit.read", 1);
    let step1_body = chat_body(
        "Noted.",
        &[
            (
                "dispose",
                serde_json::json!({"event_id": historical.event_id, "disposition": "acknowledged"}),
            ),
            (&delegate_tool, serde_json::json!({"hold": true})),
        ],
    );
    record_result_with_response(&store, &mut subject, "Noted.", &step1_body);
    execute_step(1, std::slice::from_ref(&historical), &mut subject, &open)
        .await
        .unwrap();
    let delegated_task_id = store
        .native_task_candidates_after(None, 8)
        .unwrap()
        .pop()
        .expect("delegated child task")
        .1
        .task_id;

    // 历史原件和源收件 ID 都可以引用。无效的第三项不能撤销同批义务和取消操作。
    execute_step(2, &[], &mut subject, &cancelled).await.unwrap();
    let frozen = super::frozen_input(&store, &subject.step).unwrap();
    let raw = store.first_subject_input(agent, historical.event_id).unwrap().unwrap();
    let bad_origin = EntityId::new();
    let cancel_step_id = subject.step.step_id;
    let body = chat_body("继续。", &[
        ("obligation", serde_json::json!({"description":"核对原话", "origin_event_id":raw.event_id})),
        ("obligation", serde_json::json!({"description":"后续跟进", "origin_event_id":historical.event_id})),
        ("obligation", serde_json::json!({"description":"无效来源", "origin_event_id":bad_origin})),
        ("task_cancel", serde_json::json!({"task_id":delegated_task_id, "reason":"已不需要"})),
    ]);
    assert!(!store.obligation_origin_in_history(&shenko_store::raw_session::SubjectContextRef {
        leaf_seq: None, ..frozen.context.source.clone()
    }, raw.event_id).unwrap());
    record_result_with_response(&store, &mut subject, "继续。", &body);
    execute_step(2, &[], &mut subject, &open).await.unwrap();
    let obligations = store.open_subject_obligations(agent).unwrap();
    assert_eq!(obligations.len(), 2);
    for id in [raw.event_id, historical.event_id] {
        assert!(obligations.iter().any(|o| o.origin_event_id == Some(id)));
    }
    let events = store.session_events_range(frozen.context.source.scope_id, 0, i64::MAX).unwrap();
    assert!(events.iter().any(|e| e.event_type == "tool_result" && e.data.contains(&bad_origin.to_string())));
    let hint = crate::native_output::unoffered_tool_hint("task_fixture_read_2_c6996434629b6490",
        &[], &[("fixture.read".into(), 2)]).expect("child-only grant hint");
    assert!(hint.contains("model.child") && hint.contains("fixture.read") && hint.contains("definition_version"));
    let cancel_intent = store
        .committed_intents(Some("task_cancel"), Some("settled"), 8)
        .unwrap()
        .pop()
        .expect("settled task_cancel intent");
    assert_eq!(subject.head.committed_step_id, Some(cancel_step_id));
    // Step 3 (immediately after cancel step): settled receipt shown once.
    let prompt_step3 = super::build_system_prompt(&subject, &[], &[]);
    assert!(prompt_step3.contains(&cancel_intent.intent_id.to_string()));
    // Commit step 3, then on step 4 the settled cancel intent no longer lingers in prompt.
    execute_step(3, &[], &mut subject, &cancelled).await.unwrap();
    let step3_body = chat_body("Moving on.", &[]);
    record_result_with_response(&store, &mut subject, "Moving on.", &step3_body);
    execute_step(3, &[], &mut subject, &open).await.unwrap();
    let prompt_step4 = super::build_system_prompt(&subject, &[], &[]);
    assert!(
        !prompt_step4.contains(&cancel_intent.intent_id.to_string()),
        "settled cancel intent must not linger in projected prompt: {prompt_step4}"
    );
}

#[tokio::test]
async fn direct_native_tool_result_auto_settles_without_manual_dispose_while_model_child_stays_visible()
-> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let (_offline, handle) = shenko_broker::broker::Broker::offline()?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle);
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let service = Arc::new(crate::NativeChildService::new(
        store.clone(),
        subject.head.software_generation.clone(),
    ));
    service.install(Arc::new(GatedHandler {
        store: store.clone(),
        started,
        release,
        hold_reconcile: false,
    }))?;
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    let open = tokio_util::sync::CancellationToken::new();
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();

    // Step 1: subject invokes a direct native tool (`cognition.unit.read`).
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        "[delegate:cognition.unit.read:1] {\"hold\":false}\n查询单元。",
    )
    .await;
    let task_id = store.native_task_candidates_after(None, 8)?[0].1.task_id;
    service.run_once().await?;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while store.native_task_result(task_id).unwrap().is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("direct native tool did not finish T2");
    let t2 = store.native_task_result(task_id)?.context("direct T2")?;
    let direct_event = store.inbox_event_original(agent, t2.result_id)?.context("direct inbox")?;
    assert!(store.is_direct_native_tool_result(&direct_event));
    // Succeeded direct native tool result must NOT wake a quiet subject.
    assert!(
        !store.quiet_subject_has_news(
            agent,
            &subject.head.branch_id,
            0,
            chrono::Utc::now() - chrono::Duration::seconds(5),
        )?,
        "succeeded direct native tool result must not falsely wake quiet=true"
    );

    // Step 2: S0 stages the tool_result into session_events, omits its event_id from
    // `[本轮待处置事件]`, and S1 auto-acknowledges it without any manual `dispose` call.
    execute_step(2, std::slice::from_ref(&direct_event), &mut subject, &cancelled).await?;
    let frozen2 = super::frozen_input(&store, &subject.step)?;
    let step_ctx2 = frozen2
        .context
        .payload_layout
        .as_ref()
        .unwrap()
        .step_context(&frozen2.payload)
        .unwrap();
    assert!(
        step_ctx2.contains(&crate::context_projection::selectable_events_prompt(
            std::iter::empty()
        )),
        "direct native tool result must not be advertised in selectable events: {step_ctx2}"
    );
    assert!(
        !step_ctx2.contains(&direct_event.event_id.to_string()[..8]),
        "direct native tool event_id must not appear in [本轮待处置事件]: {step_ctx2}"
    );
    let body2 = chat_body("查完了。\n[end]", &[]);
    record_result_with_response(&store, &mut subject, "查完了。\n[end]", &body2);
    execute_step(2, &[], &mut subject, &open).await?.context("step 2 commits")?;
    assert!(
        store.event_disposition_commit(agent, direct_event.event_id)?.is_some(),
        "direct native tool result must be terminally settled on S1 without manual dispose"
    );
    assert!(
        store.pending_inbox_events(agent, 16)?.is_empty(),
        "settled direct native tool result must not reappear in pending inbox"
    );

    // Contrast: a `model-child` dialogue event STILL wakes quiet subjects and appears in `[本轮待处置事件]`.
    let child_dialogue = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::SystemEvent,
        source: "model-child".into(),
        payload: serde_json::json!({"kind": "child_question", "text": "需要确认下一步方案"}),
        created_at: chrono::Utc::now(),
    };
    store.retain_inbox_event(agent, &child_dialogue)?;
    assert!(store.quiet_subject_has_news(
        agent,
        &subject.head.branch_id,
        0,
        chrono::Utc::now() - chrono::Duration::seconds(5),
    )?);
    execute_step(3, std::slice::from_ref(&child_dialogue), &mut subject, &cancelled).await?;
    let frozen3 = super::frozen_input(&store, &subject.step)?;
    let step_ctx3 = frozen3
        .context
        .payload_layout
        .as_ref()
        .unwrap()
        .step_context(&frozen3.payload)
        .unwrap();
    assert!(
        step_ctx3.contains(&child_dialogue.event_id.to_string()[..8]),
        "model-child dialogue event must stay visible in [本轮待处置事件]: {step_ctx3}"
    );
    Ok(())
}

#[tokio::test]
async fn explicitly_deferred_direct_native_tool_wakes_on_review_stays_visible_and_survives_unmentioned_step()
-> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let (_offline, handle) = shenko_broker::broker::Broker::offline()?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle);
    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let service = Arc::new(crate::NativeChildService::new(
        store.clone(),
        subject.head.software_generation.clone(),
    ));
    service.install(Arc::new(GatedHandler {
        store: store.clone(),
        started,
        release,
        hold_reconcile: false,
    }))?;
    let _publication = subject.plugin_context.provide(service.clone()).unwrap();
    let open = tokio_util::sync::CancellationToken::new();
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();

    // Step 1: subject invokes a direct native tool (`cognition.unit.read`) and it succeeds.
    let step1_id = subject.step.step_id;
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        "[delegate:cognition.unit.read:1] {\"hold\":false}\n查询单元。",
    )
    .await;
    let task_id = store.native_task_candidates_after(None, 8)?[0].1.task_id;
    service.run_once().await?;
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while store.native_task_result(task_id).unwrap().is_none() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("direct native tool did not finish T2");
    let t2 = store.native_task_result(task_id)?.context("direct T2")?;
    let direct_event = store.inbox_event_original(agent, t2.result_id)?.context("direct inbox")?;
    assert!(store.is_direct_native_tool_result(&direct_event));

    // Simulate a pre-upgrade DB row where the subject explicitly deferred this
    // direct native tool receipt with its own reason, priority, and due review_after.
    let since = chrono::Utc::now() - chrono::Duration::seconds(10);
    let due_review = chrono::Utc::now() - chrono::Duration::seconds(1);
    {
        let conn = rusqlite::Connection::open(dir.join("store.db"))?;
        conn.execute(
            "INSERT INTO subject_event_dispositions(branch_id,event_id,step_id,disposition,commit_seq)
             VALUES(?1,?2,?3,?4,1)",
            rusqlite::params![
                subject.head.branch_id.0.to_string(),
                direct_event.event_id.to_string(),
                step1_id.to_string(),
                serde_json::json!({
                    "event_id": direct_event.event_id,
                    "disposition": "deferred",
                    "reason": "等发布完再核对结果",
                    "priority": "high",
                    "review_after": due_review.to_rfc3339(),
                })
                .to_string(),
            ],
        )?;
    }

    // 1. Due explicit deferral wakes quiet subject (both unfiltered and mentions_only).
    assert!(
        store.quiet_subject_has_news(agent, &subject.head.branch_id, 0, since)?,
        "due explicit deferral on direct native tool must wake quiet subject"
    );
    let mentions_filter = WakeFilter { mentions_only: true, ..Default::default() };
    assert!(
        store.quiet_subject_has_news_with_filter(
            agent,
            &subject.head.branch_id,
            0,
            since,
            Some(&mentions_filter),
        )?,
        "due explicit deferral on direct native tool must wake filtered quiet subject"
    );
    assert!(
        store
            .pending_inbox_events(agent, 16)?
            .iter()
            .any(|(id, _)| *id == direct_event.event_id),
        "explicitly deferred direct native tool must remain in pending inbox"
    );

    // 2. Step 2 S0 projects it visibly with the subject's prior deferral reason;
    //    subject does NOT mention it in Step 2 -> S1 must preserve the deferral
    //    instead of overwriting with Acknowledged or AUTO_DEFER_REASON.
    execute_step(2, std::slice::from_ref(&direct_event), &mut subject, &cancelled).await?;
    let frozen2 = super::frozen_input(&store, &subject.step)?;
    let step_ctx2 = frozen2
        .context
        .payload_layout
        .as_ref()
        .unwrap()
        .step_context(&frozen2.payload)
        .unwrap();
    assert!(
        step_ctx2.contains(&direct_event.event_id.to_string()[..8])
            && step_ctx2.contains("等发布完再核对结果"),
        "explicitly deferred direct native tool must stay visible with its reason: {step_ctx2}"
    );
    let body2 = chat_body("先忙别的。\n[end]", &[]);
    record_result_with_response(&store, &mut subject, "先忙别的。\n[end]", &body2);
    execute_step(2, &[], &mut subject, &open).await?.context("step 2 commits")?;

    assert!(
        store.event_disposition_commit(agent, direct_event.event_id)?.is_none(),
        "unmentioned explicitly deferred direct native tool must not be overwritten as Acknowledged"
    );
    assert!(
        store
            .pending_inbox_events(agent, 16)?
            .iter()
            .any(|(id, _)| *id == direct_event.event_id),
        "unmentioned explicitly deferred direct native tool must stay pending after review step"
    );
    let preserved = store.prior_deferral_dispositions(agent, &[direct_event.event_id])?;
    assert_eq!(preserved.len(), 1);
    assert_eq!(preserved[0].reason.as_deref(), Some("等发布完再核对结果"));
    assert_eq!(preserved[0].priority, Some(EventPriority::High));

    // 3. Step 3 S0 STILL shows it visibly, and an explicit dispose settles it terminally.
    execute_step(3, std::slice::from_ref(&direct_event), &mut subject, &cancelled).await?;
    let frozen3 = super::frozen_input(&store, &subject.step)?;
    let step_ctx3 = frozen3
        .context
        .payload_layout
        .as_ref()
        .unwrap()
        .step_context(&frozen3.payload)
        .unwrap();
    assert!(
        step_ctx3.contains(&direct_event.event_id.to_string()[..8])
            && step_ctx3.contains("等发布完再核对结果"),
        "preserved explicit deferral must stay visible on subsequent S0: {step_ctx3}"
    );
    let body3 = chat_body(
        "核对完了。\n[end]",
        &[(
            "dispose",
            serde_json::json!({
                "event_id": direct_event.event_id,
                "disposition": "acknowledged",
            }),
        )],
    );
    record_result_with_response(&store, &mut subject, "核对完了。\n[end]", &body3);
    execute_step(3, &[], &mut subject, &open).await?.context("step 3 commits")?;
    assert!(
        store.event_disposition_commit(agent, direct_event.event_id)?.is_some(),
        "explicit dispose must terminally settle the previously deferred direct tool result"
    );
    assert!(store.pending_inbox_events(agent, 16)?.is_empty());
    Ok(())
}

#[tokio::test]
async fn semantic_wait_expired_start_midstep_continue_reason_and_replace_default_secs()
-> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(
        shenko_broker::local_provider::LocalModelProvider::new(
            "http://127.0.0.1:1".into(),
            "wait-ux-fixture".into(),
        ),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle);
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();
    let open = tokio_util::sync::CancellationToken::new();

    // Step 1: start a 3-second wait.
    commit_tools(
        &store,
        &mut subject,
        1,
        &[],
        "开始等待。",
        &[(
            "semantic_wait",
            serde_json::json!({"action": "start", "condition": "等待回复", "max_wait_secs": 3}),
        )],
    )
    .await;
    let first = store.semantic_wait(agent)?.expect("active wait");
    assert!(first.is_active());

    // Step 2: continue with optional `reason` is accepted.
    let step2 = subject.step.step_id;
    commit_tools(
        &store,
        &mut subject,
        2,
        &[],
        "继续等。",
        &[(
            "semantic_wait",
            serde_json::json!({"action": "continue", "reason": "对方还没回", "quiet": false}),
        )],
    )
    .await;
    assert!(matches!(
        store.semantic_wait_receipt(step2)?.expect("step 2 receipt").outcome,
        SemanticWaitOutcome::Continued
    ));

    // Step 3: replace omitting `max_wait_secs` inherits duration without extending deadline.
    let step3 = subject.step.step_id;
    commit_tools(
        &store,
        &mut subject,
        3,
        &[],
        "收窄条件。",
        &[(
            "semantic_wait",
            serde_json::json!({"action": "replace", "condition": "只等管理员确认", "reason": "收窄关注范围"}),
        )],
    )
    .await;
    assert!(matches!(
        store.semantic_wait_receipt(step3)?.expect("step 3 receipt").outcome,
        SemanticWaitOutcome::Replaced
    ));
    let replaced = store.semantic_wait(agent)?.expect("replaced wait");
    assert_eq!(replaced.deadline_at, first.deadline_at);

    // Step 4: S0 sees active wait, then deadline elapses before S1 commits `continue` ->
    // settles smoothly as Expired (`is_error = false`, never revived).
    execute_step(4, &[], &mut subject, &cancelled).await?;
    let step4 = subject.step.step_id;
    let body4 = chat_body(
        "再等等。",
        &[("semantic_wait", serde_json::json!({"action": "continue", "quiet": true}))],
    );
    record_result_with_response(&store, &mut subject, "再等等。", &body4);
    std::thread::sleep(std::time::Duration::from_millis(3200));
    execute_step(4, &[], &mut subject, &open).await?.expect("step 4 commits");
    assert!(matches!(
        store.semantic_wait_receipt(step4)?.expect("step 4 receipt").outcome,
        SemanticWaitOutcome::Expired
    ));
    assert!(matches!(
        store.semantic_wait(agent)?.expect("expired wait").status,
        SemanticWaitStatus::Expired { .. }
    ));
    assert!(subject.quiet.is_none(), "expired wait must not enter quiet sleep");
    let step4_tool = store
        .session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)?
        .into_iter()
        .filter(|e| e.event_type == "tool_result")
        .filter_map(|e| serde_json::from_str::<serde_json::Value>(&e.data).ok())
        .find(|d| d["step_id"] == serde_json::json!(step4) && d["tool"] == "semantic_wait")
        .expect("step 4 semantic_wait tool_result");
    assert_eq!(step4_tool["is_error"], false, "mid-step expired continue must not be an error: {step4_tool}");

    // Step 5: S0 sees just-expired wait, model still calls `continue` -> settles smoothly as Expired.
    let step5 = subject.step.step_id;
    commit_tools(
        &store,
        &mut subject,
        5,
        &[],
        "继续。",
        &[("semantic_wait", serde_json::json!({"action": "continue"}))],
    )
    .await;
    assert!(matches!(
        store.semantic_wait_receipt(step5)?.expect("step 5 receipt").outcome,
        SemanticWaitOutcome::Expired
    ));

    // Step 6 + Step 7 (Adjacent Boundary 1): S0 freezes a 2s active wait,
    // deadline passes before S1 parses an in-flight SAME-condition `start(quiet=true)`.
    // The subject never saw expiry, so the stale `start` must be rejected (no silent 600s renewal).
    commit_tools(
        &store,
        &mut subject,
        6,
        &[],
        "开短等待。",
        &[("semantic_wait", serde_json::json!({"action": "start", "condition": "守候管理员确认", "max_wait_secs": 2}))],
    )
    .await;
    let short_wait = store.semantic_wait(agent)?.expect("short wait");
    execute_step(7, &[], &mut subject, &cancelled).await?;
    assert!(
        super::frozen_input(&store, &subject.step)?
            .semantic_wait
            .as_ref()
            .is_some_and(|w| w.is_active()),
        "step 7 S0 must freeze the still-active short wait before mid-step expiry"
    );
    let step7 = subject.step.step_id;
    let body7 = chat_body(
        "重复开始等待。",
        &[(
            "semantic_wait",
            serde_json::json!({"action": "start", "condition": "守候管理员确认", "max_wait_secs": 600, "quiet": true}),
        )],
    );
    record_result_with_response(&store, &mut subject, "重复开始等待。", &body7);
    std::thread::sleep(std::time::Duration::from_millis(2200));
    execute_step(7, &[], &mut subject, &open).await?.expect("step 7 commits");
    let step7_receipt = store.semantic_wait_receipt(step7)?.expect("step 7 receipt");
    assert!(
        matches!(step7_receipt.outcome, SemanticWaitOutcome::Expired),
        "in-flight start from Active S0 must not start a new wait; got {:?}",
        step7_receipt.outcome
    );
    let step7_tool = store
        .session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)?
        .into_iter()
        .filter(|e| e.event_type == "tool_result")
        .filter_map(|e| serde_json::from_str::<serde_json::Value>(&e.data).ok())
        .find(|d| d["step_id"] == serde_json::json!(step7) && d["tool"] == "semantic_wait")
        .expect("step 7 semantic_wait tool_result");
    assert_eq!(step7_tool["is_error"], true, "in-flight start during active S0 must return ToolError: {step7_tool}");
    assert!(subject.quiet.is_none(), "rejected in-flight start must not enter 600s quiet sleep");
    let still_short = store.semantic_wait(agent)?.expect("expired short wait");
    assert_eq!(still_short.wait_id, short_wait.wait_id);
    assert!(matches!(still_short.status, SemanticWaitStatus::Expired { .. }));

    // Step 8 (Adjacent Boundary 2): S0 observes the wait as ALREADY Expired;
    // the subject sees expiry and starts a new wait with the EXACT SAME condition -> accepted.
    execute_step(8, &[], &mut subject, &cancelled).await?;
    assert!(
        matches!(
            super::frozen_input(&store, &subject.step)?
                .semantic_wait
                .as_ref()
                .map(|w| &w.status),
            Some(SemanticWaitStatus::Expired { .. })
        ),
        "step 8 S0 must observe the prior wait as already Expired"
    );
    let step8 = subject.step.step_id;
    let body8 = chat_body(
        "看到到期后重新开始等待。",
        &[(
            "semantic_wait",
            serde_json::json!({"action": "start", "condition": "守候管理员确认", "max_wait_secs": 60, "quiet": true}),
        )],
    );
    record_result_with_response(&store, &mut subject, "看到到期后重新开始等待。", &body8);
    execute_step(8, &[], &mut subject, &open).await?.expect("step 8 commits");
    assert!(matches!(
        store.semantic_wait_receipt(step8)?.expect("step 8 receipt").outcome,
        SemanticWaitOutcome::Started
    ));
    let newest = store.semantic_wait(agent)?.expect("new wait after observed expiry");
    assert_ne!(newest.wait_id, short_wait.wait_id);
    assert!(newest.is_active());
    assert_eq!(newest.condition, "守候管理员确认");
    assert!(subject.quiet.is_some(), "new post-expiry quiet wait must enter quiet sleep");
    let prior_row = store.semantic_wait_by_id(short_wait.wait_id)?.expect("old wait retained");
    assert!(matches!(prior_row.status, SemanticWaitStatus::Expired { .. }));
    Ok(())
}

#[tokio::test]
async fn dispose_native_tool_resolves_short_prefix_and_rejects_ambiguous_or_missing()
-> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(
        shenko_broker::local_provider::LocalModelProvider::new(
            "http://127.0.0.1:1".into(),
            "dispose-prefix-fixture".into(),
        ),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle);

    let mut e1 = message("第一条");
    e1.event_id = "d60fa98d-1111-4111-8111-111111111111".parse().unwrap();
    let mut e2 = message("第二条");
    e2.event_id = "a1b2c3d4-2222-4222-8222-222222222222".parse().unwrap();
    let mut e3 = message("第三条");
    e3.event_id = "f0e1d2c3-3333-4333-8333-333333333333".parse().unwrap();
    for ev in [&e1, &e2, &e3] {
        store.retain_inbox_event(agent, ev)?;
    }

    // Step 1: single 8-char prefix in event_id + mixed prefix/full in event_ids commit full UUIDs.
    commit_tools(
        &store,
        &mut subject,
        1,
        &[e1.clone(), e2.clone(), e3.clone()],
        "已处理。",
        &[
            ("dispose", serde_json::json!({"event_id": "d60fa98d", "disposition": "acknowledged"})),
            (
                "dispose",
                serde_json::json!({
                    "event_ids": ["a1b2c3d4", e3.event_id.to_string()],
                    "disposition": "ignored",
                    "reason": "批量处理",
                }),
            ),
        ],
    )
    .await;
    for ev in [&e1, &e2, &e3] {
        assert!(
            store.event_disposition_commit(agent, ev.event_id)?.is_some(),
            "full UUID {} must be committed from short prefix",
            ev.event_id
        );
    }

    // Step 2: ambiguous 8-char prefix & missing prefix both return ToolError listing conflicts.
    let mut dup1 = message("碰撞一");
    dup1.event_id = "cafe1234-aaaa-4aaa-8aaa-aaaaaaaaaaaa".parse().unwrap();
    let mut dup2 = message("碰撞二");
    dup2.event_id = "cafe1234-bbbb-4bbb-8bbb-bbbbbbbbbbbb".parse().unwrap();
    store.retain_inbox_event(agent, &dup1)?;
    store.retain_inbox_event(agent, &dup2)?;
    let step2 = subject.step.step_id;
    commit_tools(
        &store,
        &mut subject,
        2,
        &[dup1.clone(), dup2.clone()],
        "尝试处置。",
        &[
            ("dispose", serde_json::json!({"event_id": "cafe1234", "disposition": "acknowledged"})),
            ("dispose", serde_json::json!({"event_id": "99998888", "disposition": "ignored"})),
        ],
    )
    .await;
    let errors: Vec<serde_json::Value> = store
        .session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)?
        .into_iter()
        .filter(|e| e.event_type == "tool_result")
        .filter_map(|e| serde_json::from_str::<serde_json::Value>(&e.data).ok())
        .filter(|d| d["step_id"] == serde_json::json!(step2) && d["tool"] == "dispose" && d["is_error"] == true)
        .collect();
    assert_eq!(errors.len(), 2, "expected 2 ToolErrors, got {errors:#?}");
    assert!(errors.iter().any(|d| {
        let text = d["text"].as_str().unwrap_or_default();
        text.contains("歧义") && text.contains(&dup1.event_id.to_string()) && text.contains(&dup2.event_id.to_string())
    }));
    assert!(errors.iter().any(|d| d["text"].as_str().unwrap_or_default().contains("未匹配")));
    Ok(())
}

#[tokio::test]
async fn bounded_maintenance_notices_dispatch_within_small_window_and_preserve_diff_ref()
-> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let (_offline, handle) = shenko_broker::broker::Broker::offline()?;
    let capabilities = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        // Small window where raw before/after bodies (3 * 64 KiB) would exhaust budget
        // immediately if embedded uncompressed.
        max_context_tokens: Some(advertised_for(5200, 16)),
        vision: None,
    };
    let mut subject = state(store.clone(), agent)?
        .with_broker(handle)
        .with_model_capabilities(Some(capabilities.clone()));
    subject.max_tokens = Some(16);
    let admitted = crate::context_projection::input_model_caps(&capabilities, 16)
        .ok_or_else(|| anyhow::anyhow!("missing input_model_caps"))?;
    let branch = EntityId(subject.head.branch_id.0);

    let mut diff_refs = Vec::new();
    let conn = rusqlite::Connection::open(dir.join("store.db"))?;
    for idx in 0..3usize {
        let before = format!("before-{idx}-{}", "A".repeat(32_768));
        let after = format!("after-{idx}-{}", "B".repeat(32_768));
        let diff_payload = serde_json::json!({
            "schema": "shenko.owner-maintenance-diff.v1",
            "path": format!("notes/doc-{idx}.md"),
            "before": before,
            "after": after,
        });
        let diff_ref = store
            .cas
            .seal_object(
                &serde_json::to_vec(&diff_payload)?,
                "application/json",
                "owner-maintenance",
                "shenko.owner-maintenance-diff",
                1,
            )?
            .object;
        let hex = diff_ref.digest.canonical_blake3_hex().ok_or_else(|| anyhow::anyhow!("missing blake3 hex"))?;
        let notice = serde_json::json!({
            "owner_maintenance": {
                "operation_id": EntityId::new(),
                "operator_uid": 1000 + idx,
                "subject_authored": false,
                "path": format!("notes/doc-{idx}.md"),
                "reason": format!("maintenance-reason-{idx}-{}", "R".repeat(4000)),
                "old_version": idx as u64 + 1,
                "unknown_effects": [format!("pending-effect-{idx}")],
                "diff_ref": diff_ref,
                "diff_object_path": format!("/objects/{hex}"),
            },
            "outcome": "committed",
            "committed": { "tree_revision": idx as u64 + 2 },
        })
        .to_string();
        conn.execute(
            "INSERT INTO local_boundary_notices VALUES (?1,?2,?3,?4)",
            rusqlite::params![EntityId::new().to_string(), branch.to_string(), subject.step.step_no, notice],
        )?;
        diff_refs.push((diff_ref, idx));
    }
    drop(conn);

    // Must fit within the small admitted window and build a dispatchable first request.
    let prepared = crate::context_projection::prepare_context(&mut subject, &[])?
        .ok_or_else(|| anyhow::anyhow!("bounded maintenance notices must fit small model window"))?;
    let estimated_tokens = prepared
        .context
        .estimated_input_tokens
        .ok_or_else(|| anyhow::anyhow!("estimated_input_tokens must be populated"))?;
    assert!(
        estimated_tokens <= admitted.max_context,
        "estimated {} exceeded admitted {}",
        estimated_tokens,
        admitted.max_context
    );
    let joined = serde_json::to_string(&prepared.payload.messages)?;
    for (diff_ref, idx) in &diff_refs {
        assert!(joined.contains(&format!("maintenance-reason-{idx}")));
        assert!(joined.contains(&format!("pending-effect-{idx}")));
        assert!(joined.contains(&diff_ref.digest.0));
        // Subject can read back the exact full before/after diff from CAS using diff_ref.
        let roundtrip: serde_json::Value =
            serde_json::from_slice(&store.cas.read_object(&diff_ref.digest)?)?;
        assert_eq!(roundtrip["path"], format!("notes/doc-{idx}.md"));
        assert!(roundtrip["before"].as_str().is_some_and(|s| s.starts_with(&format!("before-{idx}-"))));
        assert!(roundtrip["after"].as_str().is_some_and(|s| s.starts_with(&format!("after-{idx}-"))));
    }
    Ok(())
}

#[tokio::test]
async fn a_restarted_loop_finishes_the_step_that_a_locked_node_interrupted() {
    use shenko_types::authority::{
        CommitAdmission, CommitAuthorityGrant, CommitAuthorityGuard, CommitAuthorityProvider,
        CommitAuthorityStamp,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

    struct Guard(CommitAuthorityStamp);
    impl CommitAuthorityGuard for Guard {
        fn stamp(&self) -> Option<&CommitAuthorityStamp> { Some(&self.0) }
    }
    struct LockedOnce(CommitAuthorityStamp, AtomicBool);
    impl CommitAuthorityProvider for LockedOnce {
        fn source_id(&self) -> &str { &self.0.source_id }
        fn prepare(&self, admission: &CommitAdmission) -> Result<Option<CommitAuthorityGrant>, ShenkoError> {
            if admission.conflict_key.contains("/successor/") && self.1.swap(false, Ordering::AcqRel) {
                return Err(ShenkoError::other("commit authority refused the immutable action: database is locked"));
            }
            Ok(Some(CommitAuthorityGrant {
                admission: admission.clone(),
                grant_id: format!("chosen:{}", admission.action_id),
                proof: serde_json::json!({"test": "locked-once"}),
                replayed: false,
            }))
        }
        fn acquire(&self, _: Option<&CommitAuthorityGrant>) -> Result<Box<dyn CommitAuthorityGuard>, ShenkoError> {
            Ok(Box::new(Guard(self.0.clone())))
        }
    }

    let (_dir, store, agent) = fixture();
    store.start_subject_dispatcher().unwrap();
    store.initialize_identity(
        &shenko_identity::IdentityService::new(Arc::new(shenko_identity::DefaultIdentityPolicy)).genesis(agent, None),
    ).unwrap();
    let mut subject = state(store.clone(), agent).unwrap();
    let authority = Arc::new(LockedOnce(CommitAuthorityStamp {
        source_id: "fixture.locked.once".into(),
        holder_id: EntityId::new(),
        subject_id: agent,
        branch_id: subject.head.branch_id.clone(),
        revision: shenko_types::object::Digest::blake3(b"fixture.locked.once"),
    }, AtomicBool::new(false)));
    store.attach_commit_authority(authority.clone()).unwrap();
    store.activate_runtime_authority(&subject.head).unwrap();
    (subject.head, subject.step) = store.load_subject(agent).unwrap();

    let sealed = tokio_util::sync::CancellationToken::new();
    sealed.cancel();
    let open = tokio_util::sync::CancellationToken::new();
    let rename = |name: &str| chat_body("renaming", &[("identity", serde_json::json!({"field":"name","value":name}))]);
    let first = subject.step.step_no;
    execute_step(first, &[], &mut subject, &sealed).await.unwrap();
    record_result_with_response(&store, &mut subject, "renaming", &rename("岚"));
    execute_step(first, &[], &mut subject, &open).await.unwrap();

    let interrupted = subject.step.step_id;
    execute_step(first + 1, &[], &mut subject, &sealed).await.unwrap();
    record_result_with_response(&store, &mut subject, "renaming", &rename("岚二"));
    let before = subject.head.clone();
    authority.1.store(true, Ordering::Release);
    execute_step(first + 1, &[], &mut subject, &open).await.expect_err("the Node was locked");
    assert!(store.has_prepared_step_transition(&before).unwrap());
    let stale = subject.identity_receipt.clone().expect("the first rename was answered");

    // The same process builds a new loop from the durable state. It stands
    // after the interrupted step, and tells the subject about that step.
    let mut subject = state(store.clone(), agent).unwrap();
    assert_eq!(subject.head.committed_step_id, Some(interrupted));
    assert_eq!(subject.step.step_no, first + 2);
    let receipt = subject.identity_receipt.clone().expect("the interrupted rename is answered");
    assert_ne!(receipt.outcome.revision(), stale.outcome.revision());
    assert_eq!(receipt.committed_at, subject.head.committed_at);
    assert_eq!(store.latest_identity(agent).unwrap().unwrap().display_name.as_deref(), Some("岚二"));
    assert_eq!(subject.previous_input_binding.is_some(), subject.previous_input_tokens.is_some());
    execute_step(first + 2, &[], &mut subject, &sealed).await.unwrap();
}

/// Production 7fa2c696: a writer on another connection took the commit number
/// the sealed S1 plan was given; every bounded attempt lost it, and the
/// transient Conflict ended the loop, forcing a restart before the same sealed
/// step could commit. The retry must happen inside the running step: no loop
/// exit, no re-inference, and exactly one S1 commit. The CAS seal hook installs
/// that writer deterministically at the seal window (the first four
/// "commit-admission" seals each commit one ledger line from another
/// connection; later seals are clean so the retry can land).
#[tokio::test]
async fn result_recorded_s1_snapshot_conflict_retries_inside_the_step() -> anyhow::Result<()> {
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::Duration;

    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let raw = "继续先前关注";

    // S0 seals under a cancelled dispatch; the fixture then records the
    // model result exactly once, durably ResultRecorded.
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    execute_step(1, &[], &mut subject, &cancel).await?;
    let step_id = record_result(&store, &mut subject, raw);
    let recorded_ref = subject
        .step
        .model_result_ref
        .clone()
        .context("the recorded result is durable")?;

    // Bind the commit authority so S1 takes the prepared seal window.
    attach_local_test_authority(&store, agent)?;

    let writes = Arc::new(AtomicU32::new(0));
    let hook_writes = Arc::clone(&writes);
    let hook_db = dir.join("store.db");
    shenko_store::test_support::set_cas_seal_hook(Some(Arc::new(move |codec: &str| {
        if codec != "commit-admission" { return; }
        let ordinal = hook_writes.fetch_add(1, Ordering::SeqCst);
        if ordinal < 4 {
            // The production contention: another process's ledger commit takes
            // the number the sealed plan was given, inside the seal window.
            let external = rusqlite::Connection::open(&hook_db)
                .expect("opening the external witness connection");
            external.busy_timeout(Duration::from_secs(5))
                .expect("external connection timeout");
            external
                .execute_batch(
                    "INSERT INTO commit_lines(seq, writer, entity_count, at)
                     SELECT (SELECT COALESCE(MAX(seq), 0) + 1 FROM commit_lines),
                            (SELECT MIN(writer) FROM commit_writers), 1,
                            CAST(strftime('%s', 'now') AS INTEGER)",
                )
                .expect("committing the external witness write");
        }
    })));

    // The real loop commits the durable ResultRecorded step after the exhausted
    // bounded attempts instead of ending for a restart.
    let loop_cancel = tokio_util::sync::CancellationToken::new();
    let loop_task = tokio::spawn(super::run_subject_loop(
        state(store.clone(), agent)?,
        loop_cancel.clone(),
    ));
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if store.load_subject(agent)?.0.committed_step_no >= 1 { break; }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("the loop commits S1 despite the transient seal-window conflict")?
    .context("observing the commit")?;

    // Committed exactly once with the same sealed result: no second
    // inference and no duplicate publication.
    let (head, step) = store.load_subject(agent)?;
    assert_eq!(head.committed_step_no, 1);
    assert_eq!(head.next_step_id, step.step_id);
    assert_eq!(step.state, SubjectStepState::Planned);
    let published = crate::outbox::committed_after(&store, agent, 0, None, 8)?;
    assert_eq!(published.len(), 1, "exactly one publication: S1 committed exactly once");
    assert_eq!(published[0].step_id, step_id);
    assert_eq!(published[0].text, raw);
    let decision = store
        .committed_decisions_after(agent, 0, None, 8)?
        .pop()
        .context("the committed decision is readable")?
        .2;
    assert_eq!(decision.step_id, step_id);
    assert_eq!(
        decision.model_result_ref.as_ref().map(|reference| &reference.digest),
        Some(&recorded_ref.digest),
        "the same sealed result was committed; inference was not repeated"
    );
    assert_eq!(writes.load(Ordering::SeqCst), 5, "four exhausted attempts, then the retry that landed");

    // The loop did not end for the transient conflict: it either is still
    // running (cancellation stops it) or already moved on past S1, in which
    // case its stop cause is the fixture's missing broker — never the
    // seal-window conflict.
    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        loop_cancel.cancel();
        loop_task.await
    })
    .await
    .context("the loop stops promptly after the commit")?
    .context("the loop join succeeded")?;
    shenko_store::test_support::set_cas_seal_hook(None);
    if let Err(error) = &outcome {
        assert!(
            !shenko_store::is_s1_snapshot_conflict(error),
            "the running loop must retry the transient conflict instead of ending for a restart: {error:#}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn grouped_short_prefix_batch_dispose_resolves_and_records_ignored_coverage_receipt()
-> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (_broker, handle) = shenko_broker::broker::Broker::with_local_provider(
        shenko_broker::local_provider::LocalModelProvider::new(
            "http://127.0.0.1:1".into(),
            "dispose-grouping".into(),
        ),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle);
    let now = chrono::Utc::now();

    let web_direct = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        source: shenko_types::inbox::WEB_INPUT_SOURCE.into(),
        payload: serde_json::json!({"content": "请帮我确认发布窗口"}),
        created_at: now,
    };
    let group_mention = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        source: "napcat".into(),
        payload: serde_json::json!({
            "account": "qq:10000",
            "actor": {"platform_id": "20002", "own_account": false},
            "content": {"text": "帮我看下日志", "mentions": ["10000"]},
            "reply_target": {
                "kind": "group",
                "id": "81001",
                "label": "群 81001",
                "account": "qq:10000",
                "shape": "group"
            }
        }),
        created_at: now,
    };
    let group_chatter = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        source: "napcat".into(),
        payload: serde_json::json!({
            "account": "qq:10000",
            "actor": {"platform_id": "20003", "own_account": false},
            "content": {"text": "中午吃面", "mentions": []},
            "reply_target": {
                "kind": "group",
                "id": "81001",
                "label": "群 81001",
                "account": "qq:10000",
                "shape": "group"
            }
        }),
        created_at: now,
    };
    for ev in [&web_direct, &group_mention, &group_chatter] {
        store.retain_inbox_event(agent, ev)?;
    }

    let all_ids = [web_direct.event_id, group_mention.event_id, group_chatter.event_id];
    let p_web = shenko_types::output::minimal_event_id_prefix(web_direct.event_id, &all_ids);
    let p_mention = shenko_types::output::minimal_event_id_prefix(group_mention.event_id, &all_ids);
    let p_chatter = shenko_types::output::minimal_event_id_prefix(group_chatter.event_id, &all_ids);

    // S0 freezes the grouped short-prefix projection before S1 commits.
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    execute_step(
        1,
        &[group_chatter.clone(), group_mention.clone(), web_direct.clone()],
        &mut subject,
        &cancel,
    )
    .await?;
    let frozen = super::frozen_input(&store, &subject.step)?;
    let step_ctx = frozen
        .context
        .payload_layout
        .as_ref()
        .unwrap()
        .step_context(&frozen.payload)
        .unwrap();
    let idx_direct = step_ctx.find("- 直聊/操作台（1 条）").expect("direct section");
    let idx_mention = step_ctx.find("- 群聊 @你（1 条").expect("mention section");
    let idx_other_group = step_ctx.find("- 其余群聊（1 条").expect("other group section");
    assert!(idx_direct < idx_mention && idx_mention < idx_other_group, "{step_ctx}");
    assert!(step_ctx.contains(&p_web) && step_ctx.contains(&p_mention) && step_ctx.contains(&p_chatter));

    // Subject calls batch `dispose(ignored)` using 8-char short prefixes spanning all 3:
    // S1 must NOT block it, must resolve all 3 to full UUIDs, and must record `ignored_coverage`.
    let batch = serde_json::json!({
        "event_ids": [p_web, p_mention, p_chatter],
        "disposition": "ignored",
    });
    let raw_body = chat_body("", &[("dispose", batch)]);
    record_result_with_response(&store, &mut subject, "", &raw_body);
    let open = tokio_util::sync::CancellationToken::new();
    execute_step(1, &[], &mut subject, &open)
        .await?
        .context("batch dispose with short prefixes commits without blocking")?;

    for id in all_ids {
        assert!(store.event_disposition_commit(agent, id)?.is_some());
    }
    let events = store.session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)?;
    let receipt = events
        .iter()
        .filter(|e| e.event_type == "tool_result")
        .map(|e| serde_json::from_str::<serde_json::Value>(&e.data).unwrap())
        .rev()
        .find(|row| row["tool"] == "dispose")
        .expect("dispose tool_result");
    assert_eq!(receipt["is_error"], false, "{receipt}");
    assert_eq!(receipt["evidence"]["disposed_count"], 3);
    let coverage = &receipt["evidence"]["ignored_coverage"];
    assert_eq!(coverage["direct_count"], 1, "{receipt}");
    assert_eq!(coverage["group_mention_self_count"], 1, "{receipt}");
    assert_eq!(coverage["group_other_count"], 1, "{receipt}");
    assert!(
        coverage["note"]
            .as_str()
            .unwrap_or_default()
            .contains("1 条直聊/操作台消息")
            && coverage["note"]
                .as_str()
                .unwrap_or_default()
                .contains("1 条平台明确 @你的群聊消息"),
        "{coverage}"
    );
    Ok(())
}

struct StubNotebookTool;

#[async_trait::async_trait]
impl shenko_kernel::NativeTaskHandler for StubNotebookTool {
    fn input_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object", "properties": {"op": {"type": "string"}}})
    }

    fn descriptor(&self) -> anyhow::Result<shenko_kernel::NativeTaskDescriptor> {
        Ok(shenko_kernel::NativeTaskDescriptor {
            kind: "context.notebook".into(),
            definition_version: 1,
            implementation_ref: shenko_types::task::ImplementationRef {
                plugin_id: EntityId::new(),
                artifact_digest: shenko_kernel::native_artifact::native_artifact_digest()?,
                registry_revision: 0,
            },
            role_revision: "stub-notebook/1".into(),
            authority_refs: Vec::new(),
            prompt_section: Some("stub context.notebook tool".into()),
        })
    }

    async fn execute(
        &self,
        _invocation: shenko_kernel::NativeTaskInvocation,
    ) -> anyhow::Result<shenko_types::operation::OperationRecord> {
        Err(anyhow::anyhow!("stub notebook tool should not execute"))
    }

    async fn reconcile(
        &self,
        _task: &shenko_types::task::TaskRecord,
        _operation_id: EntityId,
    ) -> anyhow::Result<shenko_types::operation::OperationRecord> {
        Err(anyhow::anyhow!("stub notebook tool should not reconcile"))
    }
}

#[tokio::test]
async fn step_context_projects_live_notebook_status_and_rollover_reminder_without_mutating_stable_prefix()
-> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let scope = EntityId(subject.head.branch_id.0);
    let journal = shenko_context_policy::StoreNotesJournal::new(Arc::clone(&store), scope);
    let stable_before = crate::loop_runner::stable_system_prompt(&subject).text;

    // 0. When `context.notebook` is NOT offered in this step, neither `[工作笔记状态]`
    // nor notebook rollover guidance is emitted even if a note or pending_reminder exists.
    let body = format!(
        "## 旧实验归档\n{}\n\n## 当前任务清单\n核对发布检查项。",
        "归档数据。".repeat(900),
    );
    assert!(body.len() > (shenko_context_policy::MAX_NOTE_BYTES * 3) / 4);
    subject.pending_reminder = Some(shenko_context_policy::RolloverReminder {
        window: EntityId::new(),
        used_tokens: 8_000,
        max_context: 10_000,
        policy_epoch: 1,
    });
    let notebook_offered_default = crate::native_output::catalog(&subject)
        .map(|tools| crate::loop_runner::has_notebook_tool(&tools))
        .unwrap_or(false);
    assert!(!notebook_offered_default);
    let mut prompt_without_tool = crate::loop_runner::SystemPrompt::default();
    crate::loop_runner::append_step_context(
        &subject,
        &[],
        &[],
        crate::loop_runner::OfferedStepTools {
            semantic_wait: false,
            notebook: notebook_offered_default,
        },
        &mut prompt_without_tool,
    );
    assert!(
        !prompt_without_tool.text.contains("[工作笔记状态]")
            && !prompt_without_tool.text.contains("context.notebook"),
        "notebook hints must be omitted when context.notebook is not offered: {}",
        prompt_without_tool.text
    );

    // 1. With `context.notebook` offered, empty notebook + rollover reminder reports revision=0.
    let mut prompt_empty = crate::loop_runner::SystemPrompt::default();
    crate::loop_runner::append_step_context(
        &subject,
        &[],
        &[],
        crate::loop_runner::OfferedStepTools {
            semantic_wait: false,
            notebook: true,
        },
        &mut prompt_empty,
    );
    assert!(
        prompt_empty.text.contains("尚未建立工作笔记（revision=0"),
        "{}",
        prompt_empty.text
    );

    // 2. High-usage notebook (>75%) updates dynamic reminder with latest revision, byte share,
    // sections, and explicit read-before-replace guidance.
    let mut rev = 0;
    for i in 1..=12 {
        let text = if i == 12 {
            body.clone()
        } else {
            format!("## 进度\n第 {i} 版")
        };
        rev = shenko_context_policy::NotesJournal::replace(
            &journal,
            rev,
            &text,
            shenko_context_policy::NoteSource::Tool,
        )?
        .revision;
    }
    assert_eq!(rev, 12);

    // Still suppressed on regular step when `context.notebook` is not offered.
    subject.pending_reminder = None;
    let mut prompt_unoffered_regular = crate::loop_runner::SystemPrompt::default();
    crate::loop_runner::append_step_context(
        &subject,
        &[],
        &[],
        crate::loop_runner::OfferedStepTools {
            semantic_wait: false,
            notebook: false,
        },
        &mut prompt_unoffered_regular,
    );
    assert!(
        !prompt_unoffered_regular.text.contains("[工作笔记状态]"),
        "{}",
        prompt_unoffered_regular.text
    );

    subject.pending_reminder = Some(shenko_context_policy::RolloverReminder {
        window: EntityId::new(),
        used_tokens: 8_000,
        max_context: 10_000,
        policy_epoch: 1,
    });
    let mut prompt_reminder = crate::loop_runner::SystemPrompt::default();
    crate::loop_runner::append_step_context(
        &subject,
        &[],
        &[],
        crate::loop_runner::OfferedStepTools {
            semantic_wait: false,
            notebook: true,
        },
        &mut prompt_reminder,
    );
    assert!(prompt_reminder.text.contains("revision=12"), "{}", prompt_reminder.text);
    assert!(
        prompt_reminder.text.contains(&format!(
            "{}/{}",
            body.len(),
            shenko_context_policy::MAX_NOTE_BYTES
        )),
        "{}",
        prompt_reminder.text
    );
    assert!(
        prompt_reminder.text.contains("75%")
            && prompt_reminder.text.contains("upsert_section")
            && prompt_reminder.text.contains("旧实验归档")
            && prompt_reminder.text.contains("先 read 确认最新内容"),
        "{}",
        prompt_reminder.text
    );

    // 3. Regular step with `context.notebook` offered still exposes live revision in dynamic tail.
    subject.pending_reminder = None;
    let mut prompt_regular = crate::loop_runner::SystemPrompt::default();
    crate::loop_runner::append_step_context(
        &subject,
        &[],
        &[],
        crate::loop_runner::OfferedStepTools {
            semantic_wait: false,
            notebook: true,
        },
        &mut prompt_regular,
    );
    assert!(
        prompt_regular.text.contains("[工作笔记状态]")
            && prompt_regular.text.contains("revision=12")
            && prompt_regular.text.contains("expected_revision=12")
            && prompt_regular.text.contains("先 read 确认最新内容"),
        "{}",
        prompt_regular.text
    );

    // 4. Static system_prompt prefix stays byte-for-byte stable across all notebook mutations.
    let stable_after = crate::loop_runner::stable_system_prompt(&subject).text;
    assert_eq!(stable_before, stable_after);
    Ok(())
}

#[tokio::test]
async fn working_note_projection_header_shows_window_snapshot_bytes_without_breaking_prefix()
-> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let scope = EntityId(subject.head.branch_id.0);
    let native = Arc::new(crate::NativeChildService::new(
        Arc::clone(&store),
        subject.head.software_generation.clone(),
    ));
    native.install(Arc::new(StubNotebookTool))?;
    let _native_pub = subject
        .plugin_context
        .provide(native)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    // Seed raw event + committed window carrying an older revision-9 notebook snapshot.
    let event = shenko_types::inbox::InboxEvent {
        event_id: EntityId::new(),
        kind: shenko_types::inbox::InboxEventKind::Message,
        payload: serde_json::json!({"v": 1, "text": "继续整理当前笔记"}),
        source: "web".into(),
        created_at: chrono::Utc::now(),
    };
    store.retain_inbox_event(agent, &event)?;
    let snap_text = "## 初始记录\n窗口开窗时的笔记快照。";
    let mut raw_batch = shenko_types::store::WriteBatch::new();
    raw_batch
        .raw_session_upserts
        .push(shenko_types::store::RawSession {
            session_id: scope,
            agent_id: agent,
            started_at: "2027-01-01T00:00:00Z".into(),
            data: serde_json::json!({
                "v": 1,
                "kind": "subject_branch",
                "agent_id": agent.to_string(),
                "branch_id": scope.0.to_string(),
            })
            .to_string(),
        });
    raw_batch
        .session_event_upserts
        .push(shenko_types::store::RawSessionEvent {
            event_id: EntityId::new(),
            session_id: scope,
            seq: 1,
            event_type: "user".into(),
            role: "user".into(),
            data: "开窗前的历史消息".into(),
        });
    store.commit(raw_batch)?;
    // Seed notebook up to revision 9 and commit a window carrying that snapshot.
    let journal = shenko_context_policy::StoreNotesJournal::new(Arc::clone(&store), scope);
    let mut rev = 0;
    for i in 1..=9 {
        let body = if i == 9 {
            snap_text.to_owned()
        } else {
            format!("## 阶段\n第 {i} 版")
        };
        rev = shenko_context_policy::NotesJournal::replace(
            &journal,
            rev,
            &body,
            shenko_context_policy::NoteSource::Tool,
        )?
        .revision;
    }
    assert_eq!(rev, 9);

    let ledger = subject.context_registry.ledger();
    let history = shenko_context_policy::StoreHistory::new(
        Arc::clone(&store),
        scope,
        Arc::new(shenko_context_policy::estimate_tokens),
    );
    let current_window = ledger.current()?;
    ledger.commit(
        shenko_context_policy::PreparedWindow {
            base: shenko_context_policy::WindowBase {
                source_window: current_window.id,
                leaf_seq: 1,
                model_generation: 0,
                policy_epoch: 0,
            },
            policy: shenko_context_policy::PolicyManifest::default(),
            entries: vec![
                shenko_context_policy::WindowEntry::Note {
                    revision: 9,
                    source: shenko_context_policy::NoteSource::Tool,
                    text: snap_text.into(),
                    tokens: shenko_context_policy::estimate_tokens(snap_text),
                },
                shenko_context_policy::WindowEntry::Pointer {
                    from: 1,
                    to: 1,
                    note: "archived".into(),
                    tokens: 2,
                },
            ],
            carried_calls: Vec::new(),
            derivatives: Vec::new(),
            cost: shenko_context_policy::CostReport::default(),
        },
        &history,
    )?;

    // Commit step 1 so the context profile binds model_generation=1 with the revision-9 snapshot.
    commit_output(&store, &mut subject, 1, &[], "已确认开窗快照。").await;

    // Live journal advances to revision 10 inside the same window without mutating the frozen window.
    let rev10 = shenko_context_policy::NotesJournal::replace(
        &journal,
        9,
        "## 当前进度\n第 10 版内容",
        shenko_context_policy::NoteSource::Tool,
    )?
    .revision;
    assert_eq!(rev10, 10);

    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    execute_step(2, &[event], &mut subject, &cancel).await?;
    let frozen = super::frozen_input(&store, &subject.step)?;
    let note_msg = frozen
        .payload
        .messages
        .iter()
        .find_map(|msg| {
            msg.parts.iter().find_map(|part| match part {
                shenko_broker::request::InferencePart::Text { text }
                    if text.contains("branch working notebook snapshot at window start") =>
                {
                    Some(text.as_str())
                }
                _ => None,
            })
        })
        .expect("working note projection message");
    assert!(
        note_msg.contains("revision 9 (tool)")
            && note_msg.contains(&format!(
                "{}/{} UTF-8 bytes",
                snap_text.len(),
                shenko_context_policy::MAX_NOTE_BYTES
            )),
        "{note_msg}"
    );
    let step_ctx = frozen
        .context
        .payload_layout
        .as_ref()
        .unwrap()
        .step_context(&frozen.payload)
        .unwrap();
    assert!(
        step_ctx.contains("revision=10") && step_ctx.contains("expected_revision=10"),
        "{step_ctx}"
    );
    Ok(())
}

#[tokio::test]
async fn semantic_wait_prompt_gated_on_offered_tool_and_omits_duplicate_receipt()
-> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let (_offline, handle) = shenko_broker::broker::Broker::offline()?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle);

    let stable_before = super::stable_system_prompt(&subject).text;

    // 1. No active wait + semantic_wait offered -> single-line no-active-wait hint in tail.
    let offered_none = super::build_system_prompt_with_tools(&subject, &[], &[], true);
    assert!(offered_none.contains("当前语义等待：当前无活动等待；"), "{offered_none}");
    assert!(!stable_before.contains("当前语义等待："), "static prefix must remain KV-cache stable");

    // 2. Active wait + quiet_wait set -> single-line active status; non-rejected receipt omitted.
    commit_tools(
        &store,
        &mut subject,
        1,
        &[],
        "开始等待。",
        &[(
            "semantic_wait",
            serde_json::json!({
                "action": "start",
                "condition": "等待打包回执",
                "max_wait_secs": 300,
                "quiet": true
            }),
        )],
    )
    .await;
    let offered_active = super::build_system_prompt_with_tools(&subject, &[], &[], true);
    assert!(offered_active.contains("当前语义等待：进行中（"), "{offered_active}");
    assert!(offered_active.contains("已静默"), "{offered_active}");
    assert!(
        !offered_active.contains("上一轮调整留意的结果"),
        "must not duplicate settled wait receipt alongside single-line status: {offered_active}"
    );
    assert_eq!(
        super::stable_system_prompt(&subject).text,
        stable_before,
        "active semantic wait must not mutate static prefix"
    );

    // 3. When semantic_wait tool is NOT offered, inject neither status line nor receipt feedback.
    subject.semantic_wait_receipt = Some(SemanticWaitReceipt {
        step_id: subject.step.step_id,
        intent_id: Some(EntityId::new()),
        outcome: SemanticWaitOutcome::Rejected {
            reason: "test rejection".into(),
        },
        wait: subject.semantic_wait.clone(),
        committed_at: subject.head.committed_at,
    });
    let unoffered = super::build_system_prompt_with_tools(&subject, &[], &[], false);
    assert!(!unoffered.contains("当前语义等待："), "{unoffered}");
    assert!(!unoffered.contains("上一轮 semantic_wait 未生效"), "{unoffered}");

    // 4. When offered AND last receipt was Rejected, surface bounded single-line rejection note.
    let offered_rejected = super::build_system_prompt_with_tools(&subject, &[], &[], true);
    assert!(
        offered_rejected.contains("上一轮 semantic_wait 未生效：test rejection"),
        "{offered_rejected}"
    );
    Ok(())
}

#[tokio::test]
async fn semantic_wait_schema_and_parse_enforce_per_action_matrix_and_600s_no_renewal()
-> anyhow::Result<()> {
    use shenko_types::output::OutputAction;
    let (_dir, store, agent) = fixture();
    let (_offline, handle) = shenko_broker::broker::Broker::offline()?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle);
    let cancelled = tokio_util::sync::CancellationToken::new();
    cancelled.cancel();

    // 1. JSON Schema compatibility (flat object, no top-level oneOf/anyOf, 1..=600 cap, per-action docs).
    let tools = crate::native_output::catalog(&subject)?;
    let wait_tool = tools
        .iter()
        .find(|t| t.name == "semantic_wait")
        .expect("semantic_wait tool in catalog");
    assert_eq!(wait_tool.parameters["type"], serde_json::json!("object"));
    assert_eq!(
        wait_tool.parameters["additionalProperties"],
        serde_json::json!(false)
    );
    assert!(
        wait_tool.parameters.get("oneOf").is_none()
            && wait_tool.parameters.get("anyOf").is_none(),
        "top-level oneOf/anyOf breaks OpenAI/vLLM tool backends: {}",
        wait_tool.parameters
    );
    assert_eq!(wait_tool.parameters["required"], serde_json::json!(["action"]));
    assert_eq!(
        wait_tool.parameters["properties"]["max_wait_secs"]["minimum"],
        serde_json::json!(1)
    );
    assert_eq!(
        wait_tool.parameters["properties"]["max_wait_secs"]["maximum"],
        serde_json::json!(600)
    );
    assert!(
        wait_tool.description.contains("start")
            && wait_tool.description.contains("continue")
            && wait_tool.description.contains("replace")
            && wait_tool.description.contains("end")
            && wait_tool.description.contains("禁止condition,max_wait_secs"),
        "{}",
        wait_tool.description
    );
    // Pre-validator accepts legal payloads and rejects >600 or 0 at schema boundary.
    assert!(wait_tool
        .arguments(r#"{"action":"start","condition":"ok","max_wait_secs":600}"#)
        .is_ok());
    assert!(wait_tool
        .arguments(r#"{"action":"start","condition":"too long","max_wait_secs":601}"#)
        .is_err());
    assert!(wait_tool
        .arguments(r#"{"action":"start","condition":"zero","max_wait_secs":0}"#)
        .is_err());

    // Seal step 1 to get valid S0 source ref for native_output::parse checks.
    execute_step(1, &[], &mut subject, &cancelled).await?;
    let sealed = super::frozen_input(&store, &subject.step)?;
    let parse_step_id = subject.step.step_id;
    let parse_channels = subject.channels.clone();
    let parse_wait = |wait: Option<&SemanticWait>, args: serde_json::Value| -> OutputAction {
        let raw = store
            .cas
            .seal_object(b"check", "text/plain", "fixture", "raw", 1)
            .unwrap()
            .object;
        let outcome = shenko_types::subject::SubjectModelOutcome {
            schema_version: 3,
            request_id: EntityId::new(),
            result_ref: raw.clone(),
            stop_reason: "tool_use".into(),
            tool_calls: vec![shenko_types::output::ProviderToolCall {
                id: format!("call_{}", EntityId::new()),
                name: "semantic_wait".into(),
                arguments: args.to_string(),
            }],
            raw_response: "{}".into(),
            usage: None,
        };
        let ctx = crate::native_output::DecisionContext {
            child_only: &[],
            channels: &parse_channels,
            wait,
            events: &sealed.events,
            store: &store,
            source: &sealed.context.source,
        };
        crate::native_output::parse(
            parse_step_id,
            raw,
            "check",
            &outcome,
            &tools,
            &ctx,
            false,
        )
        .unwrap()
        .controls
        .pop()
        .unwrap()
        .action
    };

    // 2. Class 1 (`no_active_wait`): continue/replace/end when no wait is active -> ToolError guiding to start.
    for args in [
        serde_json::json!({"action": "continue"}),
        serde_json::json!({"action": "replace", "condition": "new", "reason": "why"}),
        serde_json::json!({"action": "end", "reason": "done"}),
    ] {
        match parse_wait(None, args) {
            OutputAction::ToolError { reason } => {
                assert!(reason.contains("没有活动") && reason.contains("\"start\""), "{reason}");
            }
            other => panic!("expected no_active_wait ToolError, got {other:?}"),
        }
    }

    // Commit a real active wait via S1 (200s, < 600s cap).
    let open = tokio_util::sync::CancellationToken::new();
    let start_body = chat_body(
        "开启等待。",
        &[(
            "semantic_wait",
            serde_json::json!({"action": "start", "condition": "等待回归结果", "max_wait_secs": 200}),
        )],
    );
    record_result_with_response(&store, &mut subject, "开启等待。", &start_body);
    execute_step(1, &[], &mut subject, &open).await?;
    let active = store.semantic_wait(agent)?.expect("active wait");

    // 3. Class 2 (`start_while_active`): start while active -> ToolError disclosing active wait.
    match parse_wait(
        Some(&active),
        serde_json::json!({"action": "start", "condition": "again", "max_wait_secs": 120}),
    ) {
        OutputAction::ToolError { reason } => {
            assert!(
                reason.contains("不能重复 start")
                    && reason.contains("continue")
                    && reason.contains("replace"),
                "{reason}"
            );
        }
        other => panic!("expected start_while_active ToolError, got {other:?}"),
    }

    // 4. Class 3 (`continue_forbidden_args`): continue with condition or max_wait_secs -> ToolError.
    for args in [
        serde_json::json!({"action": "continue", "condition": "still waiting"}),
        serde_json::json!({"action": "continue", "max_wait_secs": 600}),
    ] {
        match parse_wait(Some(&active), args) {
            OutputAction::ToolError { reason } => {
                assert!(
                    reason.contains("禁止传入") && reason.contains("replace"),
                    "{reason}"
                );
            }
            other => panic!("expected continue_forbidden_args ToolError, got {other:?}"),
        }
    }

    // 5. Class 4 (`replace_missing_reason`) + end forbidden args -> ToolError.
    match parse_wait(
        Some(&active),
        serde_json::json!({"action": "replace", "condition": "新条件"}),
    ) {
        OutputAction::ToolError { reason } => {
            assert!(reason.contains("缺少必填参数 reason"), "{reason}");
        }
        other => panic!("expected replace_missing_reason ToolError, got {other:?}"),
    }
    match parse_wait(
        Some(&active),
        serde_json::json!({"action": "end", "reason": "done", "quiet": true}),
    ) {
        OutputAction::ToolError { reason } => {
            assert!(reason.contains("禁止传入 quiet"), "{reason}");
        }
        other => panic!("expected end forbidden arg ToolError, got {other:?}"),
    }

    // 6. 600s cap & no-renewal invariant on real Store S1:
    //    `continue` keeps exact deadline; `replace(max_wait_secs=600)` caps at original deadline.
    commit_tools(
        &store,
        &mut subject,
        2,
        &[],
        "继续等。",
        &[("semantic_wait", serde_json::json!({"action": "continue"}))],
    )
    .await;
    let after_continue = store.semantic_wait(agent)?.expect("continued wait");
    assert_eq!(after_continue.wait_id, active.wait_id);
    assert_eq!(after_continue.deadline_at, active.deadline_at);

    commit_tools(
        &store,
        &mut subject,
        3,
        &[],
        "更换条件。",
        &[(
            "semantic_wait",
            serde_json::json!({
                "action": "replace",
                "condition": "只等最终发布确认",
                "max_wait_secs": 600,
                "reason": "目标收窄"
            }),
        )],
    )
    .await;
    let after_replace = store.semantic_wait(agent)?.expect("replaced wait");
    assert_ne!(after_replace.wait_id, active.wait_id);
    assert!(
        after_replace.deadline_at <= active.deadline_at,
        "replace must never extend original deadline: {:?} > {:?}",
        after_replace.deadline_at,
        active.deadline_at
    );
    Ok(())
}

#[tokio::test]
async fn obligation_origin_event_id_short_prefix_resolution_and_replay_compat() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    let mut subject = state(store.clone(), agent)?;
    let now = chrono::Utc::now();

    // Seed two colliding historical events on current branch and one event on a foreign branch.
    let hist_unique: EntityId = "11223344-aaaa-4aaa-8aaa-aaaaaaaaaaaa".parse()?;
    let hist_amb_a: EntityId = "aabbccdd-1111-4111-8111-111111111111".parse()?;
    let hist_amb_b: EntityId = "aabbccdd-2222-4222-8222-222222222222".parse()?;
    let foreign_evt: EntityId = "55667788-ffff-4fff-8fff-ffffffffffff".parse()?;
    for (id, text) in [
        (hist_unique, "历史待办来源一"),
        (hist_amb_a, "历史冲突来源甲"),
        (hist_amb_b, "历史冲突来源乙"),
    ] {
        store.append_subject_raw_fact(&subject.head, id, "user", &serde_json::json!({"v":1,"text":text}))?;
    }
    let foreign_branch = EntityId::new();
    {
        let conn = rusqlite::Connection::open(dir.join("store.db"))?;
        conn.execute(
            "INSERT INTO raw_sessions(session_id,agent_id,started_at,data) VALUES(?1,?2,datetime('now'),'{}')",
            rusqlite::params![foreign_branch.to_string(), agent.to_string()],
        )?;
        conn.execute(
            "INSERT INTO session_events(event_id,session_id,seq,event_type,role,data,created_at)
             VALUES(?1,?2,1,'user','user',?3,datetime('now'))",
            rusqlite::params![
                foreign_evt.to_string(),
                foreign_branch.to_string(),
                serde_json::json!({"v":1,"text":"外部分支事件"}).to_string(),
            ],
        )?;
    }

    // Current turn visible event with unique 8-char prefix.
    let cur_evt = shenko_types::inbox::InboxEvent {
        event_id: "99aabbcc-3333-4333-8333-333333333333".parse()?,
        kind: shenko_types::inbox::InboxEventKind::Message,
        source: "web_ui".into(),
        payload: serde_json::json!({"text":"当前轮消息"}),
        created_at: now,
    };
    store.retain_inbox_event(agent, &cur_evt)?;

    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    execute_step(1, std::slice::from_ref(&cur_evt), &mut subject, &cancel).await?;

    // 1. Current-turn 8-char prefix + historical 8-char prefix + full UUID all resolve and commit at S1;
    //    ambiguous prefix, missing prefix, and foreign-branch prefix turn into clear ToolErrors.
    let calls = [
        ("obligation", serde_json::json!({"description":"跟进本轮短前缀","origin_event_id":"99aabbcc"})),
        ("obligation", serde_json::json!({"description":"跟进历史短前缀","origin_event_id":"11223344"})),
        ("obligation", serde_json::json!({"description":"跟进完整 UUID","origin_event_id":hist_amb_a.to_string()})),
        ("obligation", serde_json::json!({"description":"冲突前缀应拒收","origin_event_id":"aabbccdd"})),
        ("obligation", serde_json::json!({"description":"不存在前缀应拒收","origin_event_id":"deadbeef"})),
        ("obligation", serde_json::json!({"description":"外部分支前缀应隔离","origin_event_id":"55667788"})),
    ];
    let committed_step_id = subject.step.step_id;
    let raw_body = chat_body("已登记待办。", &calls);
    record_result_with_response(&store, &mut subject, "已登记待办。", &raw_body);
    let open = tokio_util::sync::CancellationToken::new();
    execute_step(1, &[], &mut subject, &open)
        .await?
        .context("step with valid and invalid obligation prefixes must commit")?;

    let committed_step = store
        .get_step(&subject.head.branch_id, committed_step_id)?
        .context("committed step")?;
    let decision_ref = committed_step.decision_ref.as_ref().context("decision_ref")?;
    let decision: StepDecision =
        serde_json::from_slice(&store.cas.read_object(&decision_ref.digest)?)?;

    let resolved_origins: Vec<Option<EntityId>> = decision
        .pending_obligations
        .iter()
        .map(|o| o.origin_event_id)
        .collect();
    assert_eq!(resolved_origins, vec![Some(cur_evt.event_id), Some(hist_unique), Some(hist_amb_a)]);

    let tool_errors: Vec<&str> = decision
        .output
        .controls
        .iter()
        .filter_map(|c| match &c.action {
            shenko_types::output::OutputAction::ToolError { reason } => Some(reason.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(tool_errors.len(), 3, "{tool_errors:?}");
    assert!(
        tool_errors[0].contains("歧义")
            && tool_errors[0].contains(&hist_amb_a.to_string())
            && tool_errors[0].contains(&hist_amb_b.to_string()),
        "{}",
        tool_errors[0]
    );
    assert!(tool_errors[1].contains("未匹配"), "{}", tool_errors[1]);
    assert!(tool_errors[2].contains("未匹配"), "{}", tool_errors[2]);

    // 2. Legacy sealed ObligationSpec & StepDecision JSON with full UUID still deserialize cleanly.
    let legacy_spec: shenko_types::output::ObligationSpec = serde_json::from_value(serde_json::json!({
        "description": "旧封存待办",
        "origin_event_id": hist_unique.to_string()
    }))?;
    assert_eq!(legacy_spec.origin_event_id, Some(hist_unique));
    let roundtrip_decision: StepDecision =
        serde_json::from_slice(&serde_json::to_vec(&decision)?)?;
    assert_eq!(roundtrip_decision.pending_obligations.len(), 3);
    Ok(())
}

#[tokio::test]
async fn native_visible_text_strips_residual_end_and_keeps_require_end_strict() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    // 1. Default native mode (require_output_end=false): strips trailing \n\n[end] and leading [end]  residual,
    //    while preserving fenced code blocks and prose mentions, and passes S1 validate_native_controls.
    let mut subject = state(store.clone(), agent)?;
    let input = message("请回复并附上代码示例");
    admit_web_event(&store, agent, "native-end-strip", &input);
    let cancel = tokio_util::sync::CancellationToken::new();
    cancel.cancel();
    execute_step(1, &[input], &mut subject, &cancel).await?;

    let committed_step_id = subject.step.step_id;
    let raw = "[end]  代码里的 [end] 标记保留。\n```text\n[end]\n```\n\n[end]   ";
    let body = chat_body(raw, &[]);
    record_result_with_response(&store, &mut subject, raw, &body);
    let open = tokio_util::sync::CancellationToken::new();
    execute_step(1, &[], &mut subject, &open)
        .await?
        .context("native response with residual [end] must commit cleanly")?;
    let committed_step = store
        .get_step(&subject.head.branch_id, committed_step_id)?
        .context("committed step")?;
    let decision_ref = committed_step.decision_ref.as_ref().context("decision_ref")?;
    let decision: StepDecision =
        serde_json::from_slice(&store.cas.read_object(&decision_ref.digest)?)?;
    assert_eq!(
        decision.output.text,
        "代码里的 [end] 标记保留。\n```text\n[end]\n```\n\n"
    );

    // 2. When require_output_end=true, truncated output without standalone [end] is still rejected.
    let (_dir2, store2, agent2) = fixture();
    let mut strict = state(store2.clone(), agent2)?.with_output_end_required(true);
    let input2 = message("严格截断测试");
    admit_web_event(&store2, agent2, "strict-end-check", &input2);
    execute_step(1, &[input2], &mut strict, &cancel).await?;
    let truncated = "[end]  只写了一半";
    let truncated_body = chat_body(truncated, &[]);
    record_result_with_response(&store2, &mut strict, truncated, &truncated_body);
    let frozen2 = super::frozen_input(&store2, &strict.step)?;
    let outcome2 = store2.recorded_model_outcome(&strict.step)?;
    let err = crate::native_output::parse(
        strict.step.step_id,
        outcome2.result_ref.clone(),
        truncated,
        &outcome2,
        frozen2.offered_tools.as_deref().unwrap(),
        &crate::native_output::DecisionContext {
            channels: &strict.channels,
            events: &frozen2.events,
            store: &store2,
            child_only: &[],
            source: &frozen2.context.source,
            wait: frozen2.semantic_wait.as_ref(),
        },
        true,
    )
    .unwrap_err();
    assert!(
        matches!(&err, ShenkoError::Protocol(p) if p.code == "MODEL_RESULT_INCOMPLETE"),
        "require_output_end=true must still reject truncated turn: {err:?}"
    );
    Ok(())
}
#[tokio::test]
async fn context_preparation_fits_real_room_despite_pointer_hygiene_splits() -> anyhow::Result<()> {
    use crate::context_projection::{prepare_context, wait_for_context_preparer};
    use shenko_types::operation::{EffectStatus, OperationOutcome, OperationState};

    // 220_000 advertised tokens reserve 8_192 output tokens and admit 148_265
    // input tokens (7/10 margin). The contribution below leaves 2_109 tokens of
    // real history room, far above this history's mandatory floor (a system
    // prefix, one pending ssh call, and dropped-range pointers all fit under 1_200).
    let (_dir, store, agent) = fixture();
    let (_offline, handle) = shenko_broker::broker::Broker::offline()?;
    let caps = shenko_broker::request::ProviderCapabilities {
        binding: handle.binding().clone(),
        max_context_tokens: Some(220_000),
        vision: None,
    };
    let mut subject = state(store.clone(), agent)?
        .with_broker(handle)
        .with_model_capabilities(Some(caps))
        .with_max_tokens(None);
    store.append_subject_raw_fact(
        &subject.head,
        EntityId::new(),
        "system",
        &serde_json::json!({"v": 1, "text": "system prompt"}),
    )?;

    let mut batch = shenko_types::store::WriteBatch::new();
    let pending_id = EntityId::new();
    batch.operation_upserts.push(fixture_operation_record(
        &store,
        pending_id,
        subject.head.committed_at,
    )?);
    store.append_subject_raw_fact(
        &subject.head,
        EntityId::new(),
        "tool_call",
        &serde_json::json!({
            "v": 1, "call_id": pending_id.to_string(), "operation_id": pending_id.to_string(),
            "tool": "ssh", "args_ref": "ledger://call/pending", "text": "ssh host deploy pending-must-keep",
        }),
    )?;

    // Confirmed outbound sends and unknown calls across several conversations
    // make each pointer's hygiene suffix large, so splitting one dropped span
    // into several spans by optional tail/anchor units multiplies suffix tokens.
    for conversation in 0..8u32 {
        for unit in 0..6u32 {
            let send_op = EntityId::new();
            let mut record =
                fixture_operation_record(&store, send_op, subject.head.committed_at)?;
            record.state = OperationState::Resolved;
            record.outcome = Some(OperationOutcome::Succeeded);
            record.effect_status = EffectStatus::Complete;
            record.logical_key = format!("send-{conversation}-{unit}");
            batch.operation_upserts.push(record);
            let args = serde_json::json!({
                "audience": "group",
                "id": format!("12345{conversation}"),
                "text": format!("c{conversation}u{unit} {}", "预览消息内容".repeat(10)),
            })
            .to_string();
            store.append_subject_raw_fact(
                &subject.head,
                EntityId::new(),
                "tool_call",
                &serde_json::json!({
                    "v": 1, "call_id": send_op.to_string(), "operation_id": send_op.to_string(),
                    "tool": format!("send_notice_{conversation}"), "args_ref": "ref", "text": args,
                }),
            )?;
            store.append_subject_raw_fact(
                &subject.head,
                EntityId::new(),
                "tool_call",
                &serde_json::json!({
                    "v": 1, "call_id": EntityId::new().to_string(),
                    "operation_id": EntityId::new().to_string(),
                    "tool": "exec_shell", "args_ref": "ref", "text": "run",
                }),
            )?;
        }
    }
    for index in 0..40 {
        store.append_subject_raw_fact(
            &subject.head,
            EntityId::new(),
            "user",
            &serde_json::json!({"v": 1, "text": format!("recent {index} {}", "近".repeat(30))}),
        )?;
    }
    store.commit(batch)?;
    subject.context_registry.install(Arc::new(
        shenko_compact_budget::BudgetCompact::new(Default::default()),
    ))?;
    let _ = prepared_contribution_text(&mut subject, &"材".repeat(142_000));

    let cancel = tokio_util::sync::CancellationToken::new();
    let mut prepared = None;
    for _ in 0..8 {
        match prepare_context(&mut subject, &[]) {
            Ok(Some(projected)) => {
                prepared = Some(projected);
                break;
            }
            Ok(None) => wait_for_context_preparer(&mut subject, &cancel).await,
            Err(error) => panic!("a mandatory window well inside real room must seal: {error}"),
        }
    }
    let prepared = prepared.context("context preparation should seal within real room")?;
    assert!(prepared.context.budget_input_tokens.unwrap() <= 148_265);
    assert!(
        prepared
            .context
            .unfinished_call_ids
            .contains(&pending_id.to_string()),
        "the pending ssh call must remain carried as unfinished"
    );
    let window = subject.context_registry.ledger().current()?;
    assert!(
        window.cost.window_tokens <= 2_109,
        "committed window {} exceeds real history room 2109",
        window.cost.window_tokens
    );

    // Raw session events are never deleted by compaction.
    let raw = store.session_events_range(EntityId(subject.head.branch_id.0), 0, i64::MAX)?;
    assert_eq!(
        raw.iter().filter(|event| event.event_type == "tool_call").count(),
        1 + 8 * 6 * 2
    );
    Ok(())
}
