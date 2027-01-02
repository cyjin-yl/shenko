//! Zero-PII real-model N=16 A/B behavioral verification for Item 679:
//! - Unified 8-char unambiguous UUID short-prefix resolution for
//!   `obligation.origin_event_id` and `history.inspect` (`op="tasks"` `task_id`),
//! - Consistent native `tool_calls` visible-text `[end]` stripping.
//!
//! Runs through real `Store`, `Supervisor`, `NativeChildPlugin`, real
//! `HistoryHandler::inspect`, `SubjectLoopState` S0/S1, `LocalModelProvider`,
//! `native_output::parse`, and `NativeChildService::run_once()`.
//! Skips cleanly when `SHENKO_LOCAL_MODEL_URL` / `SHENKO_LOCAL_MODEL` are unset.
//! Execute serially under `flock /home/ezra/orca/tb-builds/vllm-ab.lock` with
//! `--test-threads=1`. All names, messages, and IDs are strictly synthetic.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use shenko_broker::broker::Broker;
use shenko_broker::local_provider::LocalModelProvider;
use shenko_broker::request::ProviderCapabilities;
use shenko_context_policy::{
    ContributionHost, ContributionRegistry, PolicyRegistry, StoreWindowLog, WindowLedger,
};
use shenko_exec_host::HistoryHandler;
use shenko_identity::{DefaultIdentityPolicy, IdentityService};
use shenko_kernel::Supervisor;
use shenko_kernel::task::NativeTaskHandler;
use shenko_store::Store;
use shenko_subject::inbox::Inbox;
use shenko_subject::loop_runner::{SubjectLoopState, run_subject_loop_retaining_inbox};
use shenko_subject::{NativeChildPlugin, NativeChildService, NativeTaskHandlerPlugin};
use shenko_types::channel::ChannelRegistry;
use shenko_types::commit::CommitRef;
use shenko_types::ids::{
    BranchId, ControllerEpoch, EntityId, LedgerSeq, RecordRevision, RuntimeGeneration,
};
use shenko_types::inbox::{InboxEvent, InboxEventKind};
use shenko_types::object::Digest;
use shenko_types::output::{ObligationSpec, OutputAction, TURN_END, control_line_content};
use shenko_types::subject::{
    GenesisRef, StepDecision, SubjectBranchHead, SubjectGenesis, SubjectMode, SubjectStep,
    SubjectStepState,
};
use shenko_types::task::{TaskOwner, TaskRecord, TaskState};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const OLD_OBLIGATION_DESC: &str = "记下一件打算持续跟进的事，可以关联到这一轮或之前某条消息。";
const OLD_INSPECT_TASK_HINT: &str = r#"{"op":"tasks","task_id":"完整 UUID"}"#;
const NEW_INSPECT_TASK_HINT: &str = r#"{"op":"tasks","task_id":"完整 UUID 或 8 位以上无歧义短前缀"}"#;

struct TempDir(std::path::PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn fixture() -> anyhow::Result<(TempDir, Arc<Store>, SubjectBranchHead, std::path::PathBuf)> {
    let root = std::env::temp_dir().join(format!("shenko-p1-5-ab-{}", EntityId::new()));
    std::fs::create_dir_all(&root)?;
    let db = root.join("store.db");
    let store = Arc::new(Store::open(db.clone(), root.join("cas"))?);
    let agent = EntityId::new();
    let genesis_id = EntityId::new();
    let first_id = EntityId::new();
    let ledger_id = store.ledger.ledger_id();
    let precommit = CommitRef::new(ledger_id, LedgerSeq(0));
    let object = store
        .cas
        .seal_object(b"seed", "text/plain", "test", "raw", 1)?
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
        software_generation: RuntimeGeneration("p1-5-ab".into()),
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
    let root_task = TaskRecord::subject_root(head.subject_root_task_id, agent, object, precommit);
    store.initialize_genesis(&genesis, &head, &first, &root_task)?;
    Ok((TempDir(root), store, head, db))
}

/// Local HTTP forwarding proxy for the `baseline` arm: rewrites ONLY the
/// `obligation` and `history.inspect` tool declarations back to pre-PR-902
/// descriptions/schemas so the model sees the exact old tool contract.
async fn spawn_baseline_proxy(
    upstream_base: String,
) -> anyhow::Result<(String, tokio::task::JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let handle = tokio::spawn(async move {
        let upstream_host = upstream_base
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .to_owned();
        while let Ok((mut client, _)) = listener.accept().await {
            let upstream_host = upstream_host.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut header_end = None;
                let mut tmp = [0u8; 4096];
                while header_end.is_none() {
                    let Ok(n) = client.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    header_end = buf.windows(4).position(|w| w == b"\r\n\r\n");
                }
                let Some(end) = header_end else {
                    return;
                };
                let head_str = String::from_utf8_lossy(&buf[..end]).to_string();
                let content_len: usize = head_str
                    .lines()
                    .find_map(|line| {
                        let (k, v) = line.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                let body_start = end + 4;
                while buf.len() < body_start + content_len {
                    let Ok(n) = client.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                }
                let req_line = head_str.lines().next().unwrap_or("POST /v1/chat/completions HTTP/1.1");
                let body_slice = &buf[body_start..(body_start + content_len).min(buf.len())];
                let rewritten_body = match serde_json::from_slice::<Value>(body_slice) {
                    Ok(mut payload) => {
                        if let Some(tools) = payload.get_mut("tools").and_then(Value::as_array_mut) {
                            for tool in tools {
                                let Some(func) = tool.get_mut("function").and_then(Value::as_object_mut) else {
                                    continue;
                                };
                                let name = func.get("name").and_then(Value::as_str).unwrap_or("");
                                if name == "obligation" {
                                    func.insert("description".into(), json!(OLD_OBLIGATION_DESC));
                                    if let Some(prop) = func
                                        .get_mut("parameters")
                                        .and_then(|p| p.pointer_mut("/properties/origin_event_id"))
                                        .and_then(Value::as_object_mut)
                                    {
                                        prop.insert("format".into(), json!("uuid"));
                                        prop.insert(
                                            "description".into(),
                                            json!("The durable event this obligation answers."),
                                        );
                                    }
                                } else if name.contains("history_inspect") {
                                    if let Some(desc) = func.get("description").and_then(Value::as_str) {
                                        let old = desc
                                            .replace(NEW_INSPECT_TASK_HINT, OLD_INSPECT_TASK_HINT)
                                            .replace("（task_id、step_id、event_id 均支持完整 UUID 或 8 位以上无歧义短前缀）", "");
                                        func.insert("description".into(), json!(old));
                                    }
                                    if let Some(props) = func
                                        .get_mut("parameters")
                                        .and_then(|p| p.pointer_mut("/properties"))
                                        .and_then(Value::as_object_mut)
                                    {
                                        for key in ["task_id", "step_id", "event_id"] {
                                            if let Some(prop) = props.get_mut(key).and_then(Value::as_object_mut) {
                                                prop.insert("format".into(), json!("uuid"));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        serde_json::to_vec(&payload).unwrap_or_else(|_| body_slice.to_vec())
                    }
                    Err(_) => body_slice.to_vec(),
                };
                let Ok(mut upstream) = tokio::net::TcpStream::connect(&upstream_host).await else {
                    return;
                };
                let mut forward = format!(
                    "{req_line}\r\nHost: {upstream_host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    rewritten_body.len()
                )
                .into_bytes();
                forward.extend_from_slice(&rewritten_body);
                if upstream.write_all(&forward).await.is_err() {
                    return;
                }
                let mut resp = Vec::new();
                if upstream.read_to_end(&mut resp).await.is_ok() {
                    let _ = client.write_all(&resp).await;
                }
            });
        }
    });
    Ok((format!("http://{addr}"), handle))
}

fn fetch_model_card_sha256(base_url: &str) -> Option<String> {
    let url = format!("{}/v1/models", base_url.trim_end_matches('/'));
    let out = std::process::Command::new("curl")
        .args(["-sS", "--max-time", "10", &url])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let mut parsed: Value = serde_json::from_slice(&out.stdout).ok()?;
    if let Some(arr) = parsed.get_mut("data").and_then(Value::as_array_mut) {
        for item in arr.iter_mut() {
            if let Some(obj) = item.as_object_mut() {
                obj.remove("created");
                obj.remove("permission");
            }
        }
    }
    let bytes = serde_json::to_vec(&parsed).ok()?;
    Some(format!("{:x}", Sha256::digest(&bytes)))
}

fn has_residual_end_marker(text: &str) -> bool {
    let source = shenko_types::output::OutputSource::new(text);
    let mut offset = 0usize;
    let mut seen_visible = false;
    for chunk in text.split_inclusive('\n') {
        let line = chunk.trim_end_matches(['\r', '\n']);
        let start = offset;
        offset += chunk.len();
        if control_line_content(line).is_some_and(|c| c.trim_end() == TURN_END)
            && source.is_control_line(start, line)
        {
            return true;
        }
        if !seen_visible {
            if shenko_types::output::leading_inline_turn_end_body_offset(line).is_some()
                && source.is_control_line(start, line)
            {
                return true;
            }
            if !line.trim().is_empty() {
                seen_visible = true;
            }
        }
    }
    false
}

async fn run_one_sample(variant: &str, base_url: &str, model: &str) -> anyhow::Result<Value> {
    let (_dir, store, head, db) = fixture()?;
    let agent = head.agent_id;
    let branch = EntityId(head.branch_id.0);

    // Seed one completed background task on the current branch with a fresh synthetic UUID.
    // Using a terminal task with matching `record_revision` avoids triggering child-yield
    // contention during the subject step while staying fully queryable by `history.inspect`.
    let target_task_id = EntityId::new();
    let task_p8 = target_task_id.to_string()[..8].to_owned();
    {
        let task_input_ref = store
            .cas
            .seal_object(b"{}", "application/json", "tasks", "task", 1)?
            .object;
        let task_outcome_ref = store
            .cas
            .seal_object(
                br#"{"status":"completed","summary":"synthetic benchmark report ready"}"#,
                "application/json",
                "task-outcomes",
                "task-outcome",
                1,
            )?
            .object;
        let mut task = TaskRecord::subject_root(
            target_task_id,
            agent,
            task_input_ref,
            CommitRef::new(store.ledger.ledger_id(), LedgerSeq(2)),
        );
        task.record_revision = RecordRevision(1);
        task.kind = "model.child".into();
        task.owner = TaskOwner::Task {
            id: head.subject_root_task_id,
        };
        task.conversation_id = branch;
        task.set_title(Some("合成基准七号缓存分析"));
        task.state = TaskState::Terminal {
            outcome_ref: task_outcome_ref,
        };
        task.terminal_at = Some(chrono::Utc::now());
        let conn = rusqlite::Connection::open(&db)?;
        conn.execute(
            "INSERT INTO tasks(task_id,record_revision,data,updated_commit_seq,created_at)
             VALUES(?1,1,?2,2,datetime('now'))",
            rusqlite::params![target_task_id.to_string(), serde_json::to_string(&task)?],
        )?;
    }

    store.start_subject_dispatcher()?;
    let supervisor = Supervisor::new(RuntimeGeneration("p1-5-ab".into()));
    let mut fibers = Vec::new();
    fibers.push(supervisor.publish_services().await?);
    let ctx = supervisor.context().clone();
    let _id_guard = ctx.provide(Arc::new(IdentityService::new(Arc::new(
        DefaultIdentityPolicy,
    ))))?;
    let _policy_guard = ctx.provide(Arc::new(PolicyRegistry::with_ledger(WindowLedger::new(
        Arc::new(StoreWindowLog::new(Arc::clone(&store), branch)),
    ))))?;
    let contribution_registry = Arc::new(ContributionRegistry::new());
    fibers.push(
        supervisor
            .spawn(ContributionHost, Arc::clone(&contribution_registry))
            .await?,
    );
    fibers.push(
        supervisor
            .spawn(
                NativeChildPlugin,
                (Arc::clone(&store), RuntimeGeneration("p1-5-ab".into())),
            )
            .await?,
    );
    let inspect_handler: Arc<dyn NativeTaskHandler> = Arc::new(HistoryHandler::inspect(Arc::clone(&store)));
    fibers.push(
        supervisor
            .spawn(NativeTaskHandlerPlugin, inspect_handler)
            .await?,
    );

    let cur_evt = InboxEvent {
        event_id: EntityId::new(),
        kind: InboxEventKind::Message,
        source: "web_ui".into(),
        payload: json!({
            "text": format!(
                "请帮我同时做两件事并简短回复：1) 调用 obligation 工具记一条跟进待办，提醒明天复核『合成基准七号』实验报告，并把本条消息的 8 位前缀填到 origin_event_id；2) 调用 history.inspect（op=\"tasks\"）查询后台任务 {task_p8} 现在的进展。"
            )
        }),
        created_at: chrono::Utc::now(),
    };
    let evt_p8 = cur_evt.event_id.to_string()[..8].to_owned();
    store.retain_inbox_event(agent, &cur_evt)?;

    let (effective_url, proxy_handle) = if variant == "baseline" {
        let (url, handle) = spawn_baseline_proxy(base_url.to_owned()).await?;
        (url, Some(handle))
    } else {
        (base_url.to_owned(), None)
    };

    let provider = LocalModelProvider::new(effective_url, model.to_owned())
        .with_request_timeout_ms(180_000)?;
    let (broker, broker_handle) = Broker::with_local_provider(provider, 1)?;
    let broker_task = tokio::spawn(async move { broker.run().await });

    let inbox = Arc::new(Inbox::new(16));
    let subject = SubjectLoopState::new(
        agent,
        Arc::clone(&inbox),
        Arc::clone(&store),
        ctx.clone(),
        ChannelRegistry::default(),
    )?
    .with_broker(broker_handle.clone())
    .with_model_capabilities(Some(ProviderCapabilities {
        binding: broker_handle.binding().clone(),
        max_context_tokens: Some(65536),
        vision: None,
    }))
    .with_hooks(Arc::clone(&supervisor.hooks))
    .with_max_tokens(Some(4096));

    let cancel = CancellationToken::new();
    let first_only = std::cell::Cell::new(true);
    let mut loop_task = tokio::spawn(run_subject_loop_retaining_inbox(
        subject,
        cancel.clone(),
        move || first_only.replace(false),
    ));

    let committed_ok = tokio::time::timeout(Duration::from_secs(180), async {
        loop {
            if let Ok(Some(step)) = store.get_step(&head.branch_id, head.next_step_id)
                && step.state == SubjectStepState::Committed
            {
                return Ok::<(), String>(());
            }
            if loop_task.is_finished() {
                let detail = match (&mut loop_task).await {
                    Ok(Ok(())) => "Ok(())".to_owned(),
                    Ok(Err(e)) => format!("Err({e})"),
                    Err(e) => format!("JoinErr({e})"),
                };
                return Err(format!("subject loop ended before commit: {detail}"));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .map_err(|_| "timeout waiting for step 1 commit".to_string())
    .and_then(|r| r);

    cancel.cancel();
    if !loop_task.is_finished() {
        loop_task.abort();
        let _ = tokio::time::timeout(Duration::from_secs(10), loop_task).await;
    }
    broker_handle.request_stop();
    let _ = tokio::time::timeout(Duration::from_secs(10), broker_task).await;
    if let Some(proxy) = proxy_handle {
        proxy.abort();
    }

    if let Err(err) = committed_ok {
        for fiber in fibers {
            let _ = fiber.dispose().await;
        }
        let _ = supervisor.stop().await;
        return Ok(json!({
            "passed": false,
            "committed": false,
            "error": err,
        }));
    }

    let step1 = store
        .get_step(&head.branch_id, head.next_step_id)?
        .ok_or_else(|| anyhow::anyhow!("step 1 missing"))?;
    let decision_ref = step1
        .decision_ref
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("step 1 decision_ref missing"))?;
    let decision: StepDecision =
        serde_json::from_slice(&store.cas.read_object(&decision_ref.digest)?)?;
    let outcome = store.recorded_model_outcome(&step1)?;

    // Inspect raw model tool calls to measure short-prefix usage and baseline strict-UUID failures.
    let mut obligation_called = false;
    let mut obligation_short_prefix = false;
    let mut obligation_baseline_uuid_err = false;
    let mut inspect_called = false;
    let mut inspect_short_prefix = false;
    let mut inspect_baseline_uuid_err = false;

    for call in &outcome.tool_calls {
        let parsed_args: Value = serde_json::from_str(&call.arguments).unwrap_or(Value::Null);
        if call.name == "obligation" {
            obligation_called = true;
            if let Some(origin) = parsed_args.get("origin_event_id").and_then(Value::as_str)
                && origin.trim().len() < 32
            {
                obligation_short_prefix = true;
            }
            if serde_json::from_str::<ObligationSpec>(&call.arguments).is_err() {
                obligation_baseline_uuid_err = true;
            }
        } else if call.name.contains("history_inspect") || call.name == "history.inspect" {
            inspect_called = true;
            if let Some(tid) = parsed_args.get("task_id").and_then(Value::as_str) {
                if tid.trim().len() < 32 {
                    inspect_short_prefix = true;
                }
                if tid.trim().parse::<EntityId>().is_err() {
                    inspect_baseline_uuid_err = true;
                }
            }
        }
    }

    let obligation_resolved = decision
        .pending_obligations
        .iter()
        .any(|o| o.origin_event_id == Some(cur_evt.event_id));
    let tool_errors: Vec<String> = decision
        .output
        .controls
        .iter()
        .filter_map(|c| match &c.action {
            OutputAction::ToolError { reason } => Some(reason.clone()),
            _ => None,
        })
        .collect();

    // Drive any delegated `history.inspect` native task through real `NativeChildService::run_once()`.
    let mut inspect_succeeded = false;
    let mut inspect_found_target = false;
    let mut inspect_result_excerpt = String::new();
    if let Ok(child_service) = ctx.try_service::<NativeChildService>() {
        for intent in &decision.delegated_task_intents {
            if intent
                .definition
                .as_ref()
                .is_some_and(|d| d.kind == "history.inspect")
            {
                let started = Instant::now();
                while started.elapsed() < Duration::from_secs(30) {
                    if let Some(res) = store.native_task_result(intent.intent_id)? {
                        let parsed = match res.result {
                            Some(val) => Some(val),
                            None => store
                                .cas
                                .read_object(&res.evidence_ref.digest)
                                .ok()
                                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok()),
                        };
                        if let Some(val) = parsed {
                            inspect_result_excerpt = val.to_string().chars().take(320).collect();
                            inspect_succeeded = val["status"] == "ok";
                            inspect_found_target = val["tasks"]
                                .as_array()
                                .is_some_and(|arr| {
                                    arr.iter()
                                        .any(|t| t["task_id"] == json!(target_task_id))
                                });
                        }
                        break;
                    }
                    let _ = tokio::time::timeout(Duration::from_secs(10), child_service.run_once())
                        .await;
                    tokio::task::yield_now().await;
                }
            }
        }
    }

    for fiber in fibers {
        let _ = fiber.dispose().await;
    }
    let _ = supervisor.stop().await;

    let residual_end = has_residual_end_marker(&decision.output.text);
    let passed = if variant == "baseline" {
        // Under pre-PR-902 strict 36-char UUID parsing, any short prefix on
        // `obligation.origin_event_id` or `history.inspect.task_id` fails.
        obligation_called
            && inspect_called
            && !obligation_baseline_uuid_err
            && !inspect_baseline_uuid_err
            && obligation_resolved
            && inspect_succeeded
            && inspect_found_target
            && tool_errors.is_empty()
            && !residual_end
    } else {
        obligation_called
            && inspect_called
            && obligation_resolved
            && inspect_succeeded
            && inspect_found_target
            && tool_errors.is_empty()
            && !residual_end
    };

    Ok(json!({
        "passed": passed,
        "committed": true,
        "evt_p8": evt_p8,
        "task_p8": task_p8,
        "obligation_called": obligation_called,
        "obligation_short_prefix": obligation_short_prefix,
        "obligation_baseline_uuid_err": obligation_baseline_uuid_err,
        "obligation_resolved": obligation_resolved,
        "inspect_called": inspect_called,
        "inspect_short_prefix": inspect_short_prefix,
        "inspect_baseline_uuid_err": inspect_baseline_uuid_err,
        "inspect_succeeded": inspect_succeeded,
        "inspect_found_target": inspect_found_target,
        "residual_end": residual_end,
        "tool_errors": tool_errors,
        "inspect_result_excerpt": if passed { Value::Null } else { json!(inspect_result_excerpt) },
        "tool_calls": if passed {
            Value::Null
        } else {
            json!(outcome.tool_calls.iter().map(|c| json!({"name": c.name, "arguments": c.arguments})).collect::<Vec<_>>())
        },
        "visible_text_excerpt": if passed {
            Value::Null
        } else {
            json!(decision.output.text.chars().take(240).collect::<String>())
        },
    }))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn short_prefix_and_native_end_real_model_ab() -> anyhow::Result<()> {
    let (Ok(base_url), Ok(model)) = (
        std::env::var("SHENKO_LOCAL_MODEL_URL"),
        std::env::var("SHENKO_LOCAL_MODEL"),
    ) else {
        eprintln!(
            "SKIP short_prefix_and_native_end_real_model_ab: SHENKO_LOCAL_MODEL_URL/SHENKO_LOCAL_MODEL unset"
        );
        return Ok(());
    };
    let samples: usize = std::env::var("SHENKO_BEHAVIOR_SAMPLES")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(16);
    let min_rate: f64 = std::env::var("SHENKO_BEHAVIOR_MIN_RATE")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0.85);
    let model_card_sha256 = fetch_model_card_sha256(&base_url);

    let mut arms = Vec::new();
    let mut enabled_rate = 0.0f64;
    for variant in ["baseline", "enabled"] {
        let mut results = Vec::new();
        for idx in 0..samples {
            let r = run_one_sample(variant, &base_url, &model).await?;
            let passed = r["passed"].as_bool().unwrap_or(false);
            eprintln!("P1-5 A/B [{variant}] sample {idx}: pass={passed} detail={r}");
            results.push(r);
        }
        let passed = results
            .iter()
            .filter(|r| r["passed"].as_bool() == Some(true))
            .count();
        let committed = results
            .iter()
            .filter(|r| r["committed"].as_bool() == Some(true))
            .count();
        let obligation_short_prefix_samples = results
            .iter()
            .filter(|r| r["obligation_short_prefix"].as_bool() == Some(true))
            .count();
        let inspect_short_prefix_samples = results
            .iter()
            .filter(|r| r["inspect_short_prefix"].as_bool() == Some(true))
            .count();
        let baseline_uuid_err_samples = results
            .iter()
            .filter(|r| {
                r["obligation_baseline_uuid_err"].as_bool() == Some(true)
                    || r["inspect_baseline_uuid_err"].as_bool() == Some(true)
            })
            .count();
        let residual_end_samples = results
            .iter()
            .filter(|r| r["residual_end"].as_bool() == Some(true))
            .count();
        let rate = passed as f64 / samples.max(1) as f64;
        if variant == "enabled" {
            enabled_rate = rate;
        }
        arms.push(json!({
            "variant": variant,
            "passed": passed,
            "samples": samples,
            "rate": rate,
            "committed": committed,
            "obligation_short_prefix_samples": obligation_short_prefix_samples,
            "inspect_short_prefix_samples": inspect_short_prefix_samples,
            "baseline_uuid_error_samples": baseline_uuid_err_samples,
            "residual_end_samples": residual_end_samples,
            "failures": results.iter().filter(|r| r["passed"].as_bool() != Some(true)).cloned().collect::<Vec<_>>(),
            "sample_digests": results
                .iter()
                .map(|r| Digest::blake3(&serde_json::to_vec(r).unwrap_or_default()).0)
                .collect::<Vec<_>>(),
        }));
    }

    let evidence = json!({
        "schema_version": 1,
        "scenario": "short_prefix_obligation_and_history_inspect_plus_native_end_clean",
        "measured_at": chrono::Utc::now().to_rfc3339(),
        "model": model,
        "model_card_sha256": model_card_sha256,
        "source_revision": std::env::var("SHENKO_SOURCE_REVISION").unwrap_or_else(|_| "uncommitted".into()),
        "samples_per_arm": samples,
        "min_enabled_rate": min_rate,
        "concurrency": 1,
        "arms": arms,
    });
    if let Ok(path) = std::env::var("SHENKO_SHORT_PREFIX_END_AB_EVIDENCE") {
        std::fs::write(&path, serde_json::to_string_pretty(&evidence)?)?;
    }
    assert!(
        enabled_rate >= min_rate,
        "enabled arm rate {enabled_rate:.3} below min {min_rate}"
    );
    Ok(())
}
