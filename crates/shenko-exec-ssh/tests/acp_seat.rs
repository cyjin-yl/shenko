//! Real-subprocess ACP v2 (and live `omp --mode acp` v2->v1 negotiation) tests
//! for [`AcpSeat`] and [`SeatAcpHandler`].

use anyhow::{Context, Result, ensure};
use serde_json::json;
use shenko_exec_ssh::{
    SeatAcpHandler,
    seat::{
        QuestionKind, SeatAdapterId, SeatAnswer, SeatControlMode,
        acp::{ACP_ADAPTER_VERSION, AcpSeat},
        runtime::{SeatAttachment, SeatRespondRequest, SeatRuntime},
    },
};
use shenko_kernel::{NativeTaskHandler as _, NativeTaskInvocation};
use shenko_store::{SeatLeaseRequest, SeatLocation, SeatStatus, Store, child::NATIVE_INPUT};
use shenko_types::{
    agent::CallContext,
    commit::CommitRef,
    ids::*,
    object::ObjectRef,
    operation::{AuthorityRef, EffectStatus, OperationOutcome},
    store::WriteBatch,
    subject::*,
    task::*,
};
use std::{path::PathBuf, sync::Arc, time::Duration};

const ACP_V2_MOCK_AGENT_PY: &str = r#"
import json, sys

session_id = "acp-v2-sess-001"
turn = 0

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for raw in sys.stdin:
    line = raw.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}

    if method == "initialize":
        assert params.get("protocolVersion") == 2, f"expected v2, got {params}"
        assert "info" in params and "clientInfo" not in params, f"v2 info required: {params}"
        assert params.get("capabilities") == {}, f"honest empty capabilities required: {params}"
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {
                "protocolVersion": 2,
                "info": {"name": "mock-acp-v2", "title": "Mock ACP v2", "version": "2.0.0"},
                "capabilities": {"session": {"list": {}, "resume": {}, "close": {}}},
            },
        })
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": session_id}})
    elif method == "session/list":
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "result": {"sessions": [{"sessionId": session_id, "cwd": params.get("cwd", "/tmp")}]},
        })
    elif method == "session/resume":
        session_id = params.get("sessionId", session_id)
        send({"jsonrpc": "2.0", "id": req_id, "result": {"sessionId": session_id}})
    elif method == "session/prompt":
        turn += 1
        msg_id = f"msg-{turn}"
        # ACP v2: prompt response acknowledges acceptance with messageId immediately!
        send({"jsonrpc": "2.0", "id": req_id, "result": {"messageId": msg_id}})
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {"sessionId": session_id, "update": {"sessionUpdate": "state_update", "state": "running", "background": []}},
        })
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {"sessionUpdate": "agent_thought_chunk", "messageId": f"th-{turn}", "content": {"type": "text", "text": "Checking command"}},
            },
        })
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "plan_update",
                    "plan": {"planId": "plan-1", "type": "markdown", "content": "1. Run check"},
                },
            },
        })
        # Emit v2 permission request with integer id and command subject
        send({
            "jsonrpc": "2.0",
            "id": 42 + turn,
            "method": "session/request_permission",
            "params": {
                "sessionId": session_id,
                "title": "Run verification command",
                "description": "Execute echo check",
                "subject": {"type": "command", "command": "echo OK", "cwd": "/tmp", "toolCallId": f"tc-{turn}"},
                "options": [
                    {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "allow_always", "name": "Always allow", "kind": "allow_always"},
                    {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                ],
            },
        })
    elif method is None and req_id is not None:
        # Permission response from client
        outcome = (msg.get("result") or {}).get("outcome") or {}
        chosen = outcome.get("optionId")
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": f"tc-{turn}",
                    "name": "bash",
                    "kind": "execute",
                    "status": "completed",
                    "rawOutput": {"chosen": chosen},
                },
            },
        })
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "messageId": f"ans-{turn}",
                    "content": {"type": "text", "text": f"Approved via {chosen}"},
                },
            },
        })
        # First idle with active background job (NOT settled), then settled with background=[]
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "state_update",
                    "state": "idle",
                    "stopReason": "end_turn",
                    "background": [{"id": "bg-job-1", "title": "indexing"}],
                },
            },
        })
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "state_update",
                    "state": "idle",
                    "stopReason": "end_turn",
                    "background": [],
                },
            },
        })
    elif method == "session/cancel":
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "state_update",
                    "state": "idle",
                    "stopReason": "cancelled",
                    "background": [],
                },
            },
        })
    elif method == "session/close":
        send({"jsonrpc": "2.0", "id": req_id, "result": {}})
        break
"#;

struct TestFixture {
    root: PathBuf,
    store: Arc<Store>,
    agent_id: EntityId,
    step_id: EntityId,
    root_task_id: EntityId,
    seed: ObjectRef,
    zero: CommitRef,
}

fn setup_store_and_task(prefix: &str) -> Result<TestFixture> {
    let root = std::env::temp_dir().join(format!("shenko-{prefix}-{}", EntityId::new()));
    std::fs::create_dir_all(&root)?;
    let store = Arc::new(Store::open(root.join("shenko.db"), root.join("cas"))?);
    let zero = CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO);
    let agent_id = EntityId::new();
    let genesis_id = EntityId::new();
    let seed = store
        .cas
        .seal_object(prefix.as_bytes(), "text/plain", "fixture", "raw", 1)?
        .object;
    let head = SubjectBranchHead {
        branch_origin: None,
        agent_id,
        branch_id: BranchId::new(),
        subject_root_task_id: EntityId::new(),
        controller_epoch: ControllerEpoch(1),
        software_generation: RuntimeGeneration::new("acp-fixture"),
        genesis_ref: GenesisRef {
            ledger_id: store.ledger.ledger_id(),
            genesis_id,
        },
        committed_step_no: 0,
        committed_step_id: None,
        committed_at: zero,
        next_step_id: EntityId::new(),
        mode: SubjectMode::Active,
        mode_reason_ref: None,
        record_revision: RecordRevision(0),
    };
    let genesis = SubjectGenesis {
        genesis_id,
        subject_id: agent_id,
        bootstrap_id: EntityId::new(),
        launch_id: EntityId::new(),
        seed_manifest_ref: seed.clone(),
        initial_profile_ref: seed.clone(),
        home_manifest_ref: seed.clone(),
        bootstrap_event_ref: seed.clone(),
        created_commit: zero,
    };
    let step = SubjectStep {
        step_id: head.next_step_id,
        branch_id: head.branch_id.clone(),
        step_no: 1,
        expected_parent_commit: zero,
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
    let root_task = TaskRecord::subject_root(head.subject_root_task_id, agent_id, seed.clone(), zero);
    store.initialize_genesis(&genesis, &head, &step, &root_task)?;
    store.start_subject_dispatcher()?;
    Ok(TestFixture {
        root,
        store,
        agent_id,
        step_id: step.step_id,
        root_task_id: head.subject_root_task_id,
        seed,
        zero,
    })
}

#[tokio::test]
async fn acp_v2_subprocess_full_lifecycle_permission_cancel_and_close() -> Result<()> {
    let f = setup_store_and_task("acp-v2-subproc")?;
    let (root, store, task_id) = (f.root, f.store, f.root_task_id);
    let runtime = Arc::new(SeatRuntime::new(Arc::clone(&store)));
    let script = root.join("mock_acp_v2.py");
    std::fs::write(&script, ACP_V2_MOCK_AGENT_PY)?;

    let seat = Arc::new(
        AcpSeat::spawn_initialized(
            vec!["python3".into(), "-u".into(), script.to_string_lossy().into()],
            Some(root.clone()),
        )
        .await?,
    );
    let session_id = seat.new_session(&root.to_string_lossy(), Vec::new()).await?;
    assert_eq!(session_id, "acp-v2-sess-001");

    let seat_id = EntityId::new();
    let lease_id = EntityId::new();
    store.register_seat(
        seat_id,
        task_id,
        SeatAdapterId::Acp.as_str(),
        ACP_ADAPTER_VERSION,
        SeatLocation::Acp {
            host: "local".into(),
            remote_session_id: session_id.clone(),
        },
    )?;
    store.acquire_seat_lease(SeatLeaseRequest {
        lease_id,
        seat_id,
        holder_task_id: task_id,
        lease_epoch: 1,
        fence_capability: "acp:v2-test".into(),
    })?;
    let handle = runtime
        .attach(
            seat.clone(),
            SeatAttachment {
                task_id,
                seat_record_id: seat_id,
                lease_id,
            },
        )
        .await?;
    assert_eq!(handle.adapter, SeatAdapterId::Acp);
    assert_eq!(handle.adapter.control_mode(), SeatControlMode::Acp);
    assert!(handle.adapter.control_mode().is_sdk_owned());

    // Fleet reports honest ACP mode & location summary.
    let (fleet, _) = runtime.fleet_view(Some(task_id)).await?;
    assert_eq!(fleet.len(), 1);
    assert_eq!(fleet[0].control_mode, Some(SeatControlMode::Acp));
    assert_eq!(fleet[0].sdk_owned, Some(true));
    assert!(fleet[0].seat.location_summary.starts_with("ACP seat "));

    // session/list works over the live connection.
    let listed = seat.list_sessions(Some(&root.to_string_lossy()), None).await?;
    assert_eq!(listed["sessions"][0]["sessionId"], "acp-v2-sess-001");

    // Prompt returns immediate v2 acceptance (`messageId`).
    let prompt_out = seat.prompt("run check", Some("idem-1")).await?;
    assert_eq!(prompt_out.protocol_version, 2);
    assert_eq!(prompt_out.status, "accepted");
    assert_eq!(prompt_out.message_id.as_deref(), Some("msg-1"));

    // Observe durable permission question.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut observed_q = None;
    while tokio::time::Instant::now() < deadline {
        let obs = runtime.observe(&handle.location_id).await?;
        if let Some(q) = obs.questions.into_iter().next() {
            observed_q = Some(q);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let q = observed_q.context("expected ACP v2 permission question")?;
    assert_eq!(q.question_kind, QuestionKind::ToolPermission);
    assert!(q.text.contains("Run verification command"));
    assert!(q.text.contains("echo OK"));

    // Answer single-shot `allow: true` -> selects `allow_once` (never `allow_always`).
    let bindings = runtime
        .observed_question_bindings(&handle.location_id, std::slice::from_ref(&q))
        .await?;
    let b = &bindings[0];
    let resp = runtime
        .respond(SeatRespondRequest {
            location_id: handle.location_id.clone(),
            semantic_question_id: q.question_id.clone(),
            answer: SeatAnswer {
                option_id: None,
                text: None,
                allow: Some(true),
                reason: "authorized single-shot".into(),
            },
            deciding_actor: "subject".into(),
            delegation_grant_ref: None,
            authority_revision: Some(1),
            operation_id: EntityId::new(),
            expected_question_revision: Some(b.question_revision),
            expected_fingerprint: Some(b.fingerprint.clone()),
            expected_seat_incarnation: Some(b.seat_incarnation),
            expected_lease_epoch: Some(b.lease_epoch),
        })
        .await?;
    assert_eq!(resp.decision_state.as_str(), "answer_unknown");

    // Wait for v2 settled state (`background: []` + `state: "idle"`).
    let settle_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < settle_deadline {
        let lc = seat.session_lifecycle().await;
        if lc.session_settled {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let snap = seat.dialogue_snapshot().await;
    assert!(snap.lifecycle.session_settled);
    assert_eq!(snap.lifecycle.accepted_prompts, 1);
    assert_eq!(snap.lifecycle.completed_turns, 1);
    assert_eq!(snap.lifecycle.stop_reason.as_deref(), Some("end_turn"));
    assert_eq!(snap.lifecycle.background_active, Some(false));
    assert_eq!(snap.tool_calls[0].raw_output, Some(json!({"chosen": "allow_once"})));
    assert_eq!(snap.messages[0].content[0]["text"], "Approved via allow_once");
    assert_eq!(snap.thoughts[0].content[0]["text"], "Checking command");
    assert_eq!(snap.plans.len(), 1);

    // Resume + cancel + clean close.
    seat.resume_session("acp-v2-sess-001", &root.to_string_lossy(), Vec::new()).await?;
    runtime.interrupt(&handle.location_id).await?;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(seat.session_lifecycle().await.stop_reason.as_deref(), Some("cancelled"));

    runtime.close().await?;
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn acp_v2_unsupported_version_refuses_and_disconnect_reports_unknown() -> Result<()> {
    let root = std::env::temp_dir().join(format!("shenko-acp-err-{}", EntityId::new()));
    std::fs::create_dir_all(&root)?;

    // 1. Peer rejecting protocolVersion with -32022 fails closed cleanly.
    let reject_script = root.join("reject_ver.py");
    std::fs::write(
        &reject_script,
        r#"
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if m.get("method") == "initialize":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0", "id": m["id"],
            "error": {"code": -32022, "message": "Unsupported protocol version", "data": {"requested": 2, "supported": [99]}}
        }) + "\n")
        sys.stdout.flush()
        break
"#,
    )?;
    let err = match AcpSeat::spawn_initialized(
        vec!["python3".into(), "-u".into(), reject_script.to_string_lossy().into()],
        Some(root.clone()),
    )
    .await
    {
        Ok(_) => anyhow::bail!("expected -32022 initialization refusal"),
        Err(err) => err,
    };
    assert!(format!("{err:#}").contains("-32022"), "unexpected error: {err:#}");

    // 2. Peer crashing immediately on session/prompt produces honest `unknown` outcome.
    let crash_script = root.join("crash_prompt.py");
    std::fs::write(
        &crash_script,
        r#"
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    method = m.get("method")
    if method == "initialize":
        sys.stdout.write(json.dumps({
            "jsonrpc": "2.0", "id": m["id"],
            "result": {"protocolVersion": 2, "info": {"name": "crash-peer", "version": "1.0"}, "capabilities": {}}
        }) + "\n")
        sys.stdout.flush()
    elif method == "session/new":
        sys.stdout.write(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": {"sessionId": "s-crash"}}) + "\n")
        sys.stdout.flush()
    elif method == "session/prompt":
        sys.exit(1)
"#,
    )?;
    let seat = AcpSeat::spawn_initialized(
        vec!["python3".into(), "-u".into(), crash_script.to_string_lossy().into()],
        Some(root.clone()),
    )
    .await?;
    seat.new_session(&root.to_string_lossy(), Vec::new()).await?;
    let outcome = seat.prompt("trigger crash", None).await?;
    assert_eq!(outcome.status, "unknown", "disconnect after prompt write must stay unknown");
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(seat.session_lifecycle().await.transport_closed);
    let _ = seat.close().await;
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}

#[tokio::test]
async fn seat_acp_native_handler_executes_open_prompt_list_cancel_and_close() -> Result<()> {
    let f = setup_store_and_task("acp-native-handler")?;
    let runtime = Arc::new(SeatRuntime::new(Arc::clone(&f.store)));
    let handler = SeatAcpHandler::new(Arc::clone(&f.store), Arc::clone(&runtime));
    let descriptor = handler.descriptor()?;
    let script = f.root.join("mock_acp_v2.py");
    std::fs::write(&script, ACP_V2_MOCK_AGENT_PY)?;

    let make_invocation = |input: serde_json::Value| -> Result<NativeTaskInvocation> {
        let task_id = EntityId::new();
        let mut memos = serde_json::Map::new();
        memos.insert(NATIVE_INPUT.into(), input.clone());
        let task = TaskRecord {
            record_schema_version: 1,
            task_id,
            task_revision: TaskRevision(1),
            record_revision: RecordRevision(1),
            agent_id: f.agent_id,
            conversation_id: f.agent_id,
            owner: TaskOwner::Task { id: f.root_task_id },
            background: false,
            kind: descriptor.kind.clone(),
            definition_version: descriptor.definition_version,
            implementation_ref: descriptor.implementation_ref.clone(),
            input_ref: f.seed.clone(),
            state: TaskState::Pending { checkpoint_ref: None },
            abort_request: None,
            memos,
            residual_case_ids: vec![],
            created_by_step_id: Some(f.step_id),
            dispatch_eligibility: DispatchEligibility::Ready,
            no_progress_crashes: 0,
            first_run_at: None,
            terminal_at: None,
            created_commit: f.zero,
            updated_commit: f.zero,
        };
        let mut batch = WriteBatch::new();
        batch.task_upserts.push(task);
        f.store.commit(batch)?;
        let claim = f
            .store
            .claim_native_task(task_id, descriptor.implementation_ref.clone(), false)?
            .context("seat.acp task must be claimable")?;
        Ok(NativeTaskInvocation {
            child_tools: None,
            cancellation: Default::default(),
            context: CallContext {
                caller_instance_id: f.store.capabilities.incarnation,
                role_revision: descriptor.role_revision.clone(),
                task_id: Some(task_id),
                expected_task_revision: Some(claim.invocation.task_revision.0),
                invocation_id: Some(claim.invocation.invocation_id),
                controller_epoch: claim.invocation.epoch,
                software_generation: claim.software_generation.clone(),
                authority_refs: descriptor.authority_refs.clone(),
                trace_id: EntityId::new(),
            },
            task_invocation: claim.invocation.clone(),
            task: claim.task.clone(),
            operation_id: claim.operation_id,
            authority: AuthorityRef {
                delegation_id: task_id,
                delegation_revision: RecordRevision(claim.invocation.task_revision.0),
                decision_ref: f.step_id,
            },
            input,
        })
    };

    let seat_id = EntityId::new();
    let lease_id = EntityId::new();
    let open_rec = handler
        .execute(make_invocation(json!({
            "op": "open",
            "command": ["python3", "-u", script.to_string_lossy()],
            "cwd": f.root.to_string_lossy(),
            "seat_id": seat_id,
            "lease_id": lease_id,
            "lease_epoch": 1,
            "fence_capability": "acp:native-test",
        }))?)
        .await?;
    assert_eq!(open_rec.outcome, Some(OperationOutcome::Succeeded));
    assert_eq!(open_rec.effect_status, EffectStatus::Complete);
    assert_eq!(
        f.store.seat(seat_id)?.context("seat persisted")?.adapter,
        "acp"
    );

    let list_rec = handler
        .execute(make_invocation(json!({
            "op": "list_sessions",
            "location_id": "acp-v2-sess-001",
            "cwd": f.root.to_string_lossy(),
        }))?)
        .await?;
    assert_eq!(list_rec.outcome, Some(OperationOutcome::Succeeded));

    let prompt_rec = handler
        .execute(make_invocation(json!({
            "op": "prompt",
            "location_id": "acp-v2-sess-001",
            "text": "hello acp v2",
            "idempotency_key": "k-1",
        }))?)
        .await?;
    assert_eq!(prompt_rec.outcome, Some(OperationOutcome::Succeeded));

    let cancel_rec = handler
        .execute(make_invocation(json!({
            "op": "cancel",
            "location_id": "acp-v2-sess-001",
        }))?)
        .await?;
    assert_eq!(cancel_rec.outcome, Some(OperationOutcome::Succeeded));

    let close_rec = handler
        .execute(make_invocation(json!({
            "op": "close",
            "location_id": "acp-v2-sess-001",
            "retire": true,
        }))?)
        .await?;
    assert_eq!(close_rec.outcome, Some(OperationOutcome::Succeeded));
    assert_eq!(
        f.store.seat(seat_id)?.map(|s| s.status),
        Some(SeatStatus::Retired)
    );

    runtime.close().await?;
    let _ = std::fs::remove_dir_all(&f.root);
    Ok(())
}

/// Live test against real `omp --mode acp` (opt-in via `SHENKO_REAL_OMP` + `SHENKO_REAL_OMP_LIVE=1`):
/// exercises v2 -> v1 version negotiation, `session/new`, `session/prompt`,
/// real `session/request_permission` (integer JSON-RPC id 0) answered via
/// `SeatRuntime::respond(allow: true)` -> `allow_once`, and turn completion.
#[tokio::test]
async fn real_omp_acp_live_v2_to_v1_negotiation_and_permission() -> Result<()> {
    let Ok(omp) = std::env::var("SHENKO_REAL_OMP") else {
        return Ok(());
    };
    if std::env::var("SHENKO_REAL_OMP_LIVE").as_deref() != Ok("1") {
        return Ok(());
    }
    let f = setup_store_and_task("real-omp-acp")?;
    let (root, store, task_id) = (f.root, f.store, f.root_task_id);
    let work_dir = root.join("work");
    std::fs::create_dir_all(&work_dir)?;
    let runtime = Arc::new(SeatRuntime::new(Arc::clone(&store)));

    let seat = Arc::new(
        AcpSeat::spawn_initialized(
            vec![
                omp,
                "--mode".into(),
                "acp".into(),
                "--no-session".into(),
                "--no-lsp".into(),
                "--no-extensions".into(),
                "--no-skills".into(),
                "--no-rules".into(),
                "--no-context-files".into(),
                "--approval-mode=always-ask".into(),
                "--tools=bash".into(),
                "--cwd".into(),
                work_dir.to_string_lossy().into(),
            ],
            Some(work_dir.clone()),
        )
        .await?,
    );
    let init_lc = seat.session_lifecycle().await;
    eprintln!("LIVE_OMP_ACP_INIT: {}", serde_json::to_string(&init_lc)?);
    ensure!(init_lc.initialized);
    ensure!(init_lc.requested_protocol_version == 2);
    ensure!(matches!(init_lc.negotiated_protocol_version, Some(1 | 2)));

    let session_id = seat.new_session(&work_dir.to_string_lossy(), Vec::new()).await?;
    let seat_id = EntityId::new();
    let lease_id = EntityId::new();
    store.register_seat(
        seat_id,
        task_id,
        SeatAdapterId::Acp.as_str(),
        ACP_ADAPTER_VERSION,
        SeatLocation::Acp {
            host: "local".into(),
            remote_session_id: session_id.clone(),
        },
    )?;
    store.acquire_seat_lease(SeatLeaseRequest {
        lease_id,
        seat_id,
        holder_task_id: task_id,
        lease_epoch: 1,
        fence_capability: "acp:real-omp-live".into(),
    })?;
    let handle = runtime
        .attach(
            seat.clone(),
            SeatAttachment {
                task_id,
                seat_record_id: seat_id,
                lease_id,
            },
        )
        .await?;

    let prompt_out = seat
        .prompt(
            "Run ONLY the single bash command `echo ACP_LIVE_SEAT_OK > acp_live.txt` right now using the bash tool. Do not run anything else.",
            Some("live-omp-1"),
        )
        .await?;
    eprintln!("LIVE_OMP_ACP_PROMPT: {}", serde_json::to_string(&prompt_out)?);

    let mut observed_q = None;
    let q_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < q_deadline {
        let obs = runtime.observe(&handle.location_id).await?;
        if let Some(q) = obs.questions.into_iter().next() {
            observed_q = Some(q);
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let q = observed_q.context("real omp --mode acp never emitted session/request_permission")?;
    eprintln!("LIVE_OMP_ACP_PERMISSION: {}", serde_json::to_string(&q)?);
    ensure!(q.question_kind == QuestionKind::ToolPermission);

    let bindings = runtime
        .observed_question_bindings(&handle.location_id, std::slice::from_ref(&q))
        .await?;
    let b = &bindings[0];
    let resp = runtime
        .respond(SeatRespondRequest {
            location_id: handle.location_id.clone(),
            semantic_question_id: q.question_id.clone(),
            answer: SeatAnswer {
                option_id: None,
                text: None,
                allow: Some(true),
                reason: "live ACP single-shot bash approval".into(),
            },
            deciding_actor: "subject".into(),
            delegation_grant_ref: Some("acp-live-test".into()),
            authority_revision: Some(1),
            operation_id: EntityId::new(),
            expected_question_revision: Some(b.question_revision),
            expected_fingerprint: Some(b.fingerprint.clone()),
            expected_seat_incarnation: Some(b.seat_incarnation),
            expected_lease_epoch: Some(b.lease_epoch),
        })
        .await?;
    eprintln!(
        "LIVE_OMP_ACP_RESPOND: state={} digest={}",
        resp.decision_state.as_str(),
        resp.effect_input_digest
    );

    let done_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < done_deadline {
        let lc = seat.session_lifecycle().await;
        if lc.completed_turns >= 1 && work_dir.join("acp_live.txt").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let final_snap = seat.dialogue_snapshot().await;
    eprintln!("LIVE_OMP_ACP_FINAL: {}", serde_json::to_string(&final_snap.lifecycle)?);
    let content = std::fs::read_to_string(work_dir.join("acp_live.txt"))
        .context("approved ACP bash command did not write acp_live.txt")?;
    ensure!(content.contains("ACP_LIVE_SEAT_OK"), "unexpected content: {content:?}");
    ensure!(final_snap.lifecycle.completed_turns >= 1);

    runtime.close().await?;
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}
