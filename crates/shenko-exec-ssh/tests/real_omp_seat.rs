//! Bounded real-seat proof: spawn the actual `omp --mode rpc` binary through
//! OmpRpcSeat and verify the adapter discovers a live seat, reports its
//! structured-question capability, and observes without error. This proves
//! the real process is drivable over the JSON-RPC stdio protocol — it does
//! NOT claim a full question→answer journey (that needs an LLM round-trip).
//! Gated on SHENKO_REAL_OMP pointing at the omp binary.

use anyhow::Result;
use shenko_exec_ssh::seat::omp_rpc::OmpRpcSeat;
use shenko_exec_ssh::seat::{SeatAdapter, SeatAdapterId};
use std::path::PathBuf;

fn omp_bin() -> Option<PathBuf> {
    let p = std::env::var_os("SHENKO_REAL_OMP").map(PathBuf::from)?;
    if p.is_file() { Some(p) } else { None }
}

#[tokio::test]
async fn real_omp_rpc_seat_discovers_and_observes() -> Result<()> {
    let Some(omp) = omp_bin() else {
        eprintln!("SKIP: SHENKO_REAL_OMP not set/absent");
        return Ok(());
    };
    let seat = OmpRpcSeat::spawn(
        vec![omp.to_string_lossy().into_owned(), "--mode".into(), "rpc".into()],
        None,
    )
    .await?;

    // Adapter identity + capability are the contract a real seat promises.
    assert_eq!(seat.adapter_id(), SeatAdapterId::OmpRpc);
    let capability = seat.capability();
    assert!(capability.structured_questions);
    assert!(capability.structured_answers);
    assert!(capability.steer && capability.interrupt && capability.resume);

    // discover yields one live handle keyed by the spawn command.
    let handles = seat.discover().await?;
    assert_eq!(handles.len(), 1);
    let handle = &handles[0];
    assert_eq!(handle.adapter, SeatAdapterId::OmpRpc);
    assert!(handle.location_id.contains("omp"), "location_id={}", handle.location_id);
    assert!(handle.current_command.is_some());

    // With a provisioned OMP model config the real process emits `ready` and
    // begins streaming JSONL frames. Wait for the adapter to see it, then the
    // seat is genuinely protocol-ready (not just spawned).
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    let mut ready = false;
    while tokio::time::Instant::now() < deadline {
        let observation = seat.observe(handle).await?;
        if !observation.unknown.iter().any(|u| u.contains("ready")) {
            ready = true;
            eprintln!("OMP ready frame received; questions={} unknown={:?}",
                observation.questions.len(), observation.unknown);
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    }
    assert!(ready, "omp --mode rpc never emitted its ready frame");

    seat.close().await?;
    Ok(())
}

/// Live end-to-end V1-03 + V1-04 verification against the real `omp --mode rpc`
/// binary + real `SeatRuntime` + real Store. Opt in explicitly with
/// `SHENKO_REAL_OMP=/path/to/omp` and `SHENKO_REAL_OMP_LIVE=1`.
#[tokio::test]
async fn real_omp_v1_03_lifecycle_and_v1_04_approval() -> Result<()> {
    let Some(omp) = omp_bin() else {
        eprintln!("SKIP: SHENKO_REAL_OMP not set/absent");
        return Ok(());
    };
    if std::env::var("SHENKO_REAL_OMP_LIVE").as_deref() != Ok("1") {
        eprintln!("SKIP: set SHENKO_REAL_OMP_LIVE=1 to run live LLM OMP RPC journey");
        return Ok(());
    }
    use anyhow::{Context, ensure};
    use shenko_exec_ssh::seat::runtime::{SeatAttachment, SeatRespondRequest, SeatRuntime};
    use shenko_exec_ssh::seat::{QuestionKind, SeatAnswer, SeatControlMode};
    use shenko_store::{SeatLeaseRequest, SeatLocation, Store};
    use shenko_types::{commit::CommitRef, ids::*, store::WriteBatch, task::TaskRecord};
    use std::sync::Arc;
    use std::time::Duration;

    let root = std::env::temp_dir().join(format!("shenko-real-omp-live-{}", EntityId::new()));
    let work_dir = root.join("work");
    std::fs::create_dir_all(&work_dir)?;
    let cfg_path = root.join("async.yml");
    std::fs::write(&cfg_path, "async:\n  enabled: true\n")?;

    let store = Arc::new(Store::open(root.join("ledger.db"), root.join("cas"))?);
    let task_id = EntityId::new();
    let seed = store
        .cas
        .seal_object(b"real-omp-live", "text/plain", "fixture", "raw", 1)?
        .object;
    let mut batch = WriteBatch::new();
    batch.task_upserts.push(TaskRecord::subject_root(
        task_id,
        EntityId::new(),
        seed,
        CommitRef::new(store.ledger.ledger_id(), LedgerSeq::ZERO),
    ));
    store.commit(batch)?;
    let runtime = SeatRuntime::new(Arc::clone(&store));

    // --- Part A (V1-03): Accepted -> Turn Completed + Background Active -> Settled ---
    let bg_cmd = vec![
        omp.to_string_lossy().into_owned(),
        "--mode".into(),
        "rpc".into(),
        "--no-session".into(),
        "--no-lsp".into(),
        "--no-extensions".into(),
        "--no-skills".into(),
        "--no-rules".into(),
        "--no-context-files".into(),
        "--config".into(),
        cfg_path.to_string_lossy().into_owned(),
        "--tools=bash,wait".into(),
        "--auto-approve".into(),
        "--cwd".into(),
        work_dir.to_string_lossy().into_owned(),
    ];
    let bg_seat = Arc::new(OmpRpcSeat::spawn(bg_cmd.clone(), Some(work_dir.clone())).await?);
    let bg_seat_id = EntityId::new();
    let bg_lease_id = EntityId::new();
    store.register_seat(
        bg_seat_id,
        task_id,
        SeatAdapterId::OmpRpc.as_str(),
        bg_seat.adapter_version(),
        SeatLocation::OmpRpc {
            host: "local".into(),
            remote_session_id: bg_cmd.join(" "),
        },
    )?;
    store.acquire_seat_lease(SeatLeaseRequest {
        lease_id: bg_lease_id,
        seat_id: bg_seat_id,
        holder_task_id: task_id,
        lease_epoch: 1,
        fence_capability: "omp.rpc:v1-03-bg".into(),
    })?;
    let bg_handle = runtime
        .attach(
            bg_seat.clone(),
            SeatAttachment {
                task_id,
                seat_record_id: bg_seat_id,
                lease_id: bg_lease_id,
            },
        )
        .await?;

    let (fleet, _) = runtime.fleet_view(Some(task_id)).await?;
    ensure!(fleet.len() == 1);
    ensure!(fleet[0].control_mode == Some(SeatControlMode::OmpRpc));
    ensure!(fleet[0].sdk_owned == Some(true));
    ensure!(fleet[0].transport_live == Some(true));

    // Wait for `ready`.
    let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < ready_deadline {
        if bg_seat.session_lifecycle().await.ready {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    ensure!(bg_seat.session_lifecycle().await.ready, "omp bg seat never became ready");

    // Submit real prompt launching a 4-second async bash job.
    runtime
        .submit(
            &bg_handle.location_id,
            "Call the bash tool with command `sleep 4 && echo BG_V103_DONE > bg_v103.txt` and `async: true`. Do NOT call wait; reply immediately after starting it.",
        )
        .await?;

    let mut saw_accepted_unsettled = false;
    let mut saw_turn_done_bg_active = false;
    let mut saw_settled = false;
    let bg_deadline = tokio::time::Instant::now() + Duration::from_secs(45);
    while tokio::time::Instant::now() < bg_deadline {
        let lc = runtime
            .omp_session_lifecycle(&bg_handle.location_id)
            .await
            .context("omp lifecycle missing")?;
        if lc.accepted_prompts == 1 && !lc.session_settled {
            saw_accepted_unsettled = true;
        }
        if lc.turn_ended && !lc.turn_terminal && lc.background_active && !lc.session_settled {
            saw_turn_done_bg_active = true;
            eprintln!("V1-03_OBSERVED_BG_ACTIVE: {}", serde_json::to_string(&lc)?);
        }
        if lc.session_settled && !lc.background_active && lc.turn_terminal {
            saw_settled = true;
            eprintln!("V1-03_OBSERVED_SETTLED: {}", serde_json::to_string(&lc)?);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    ensure!(saw_accepted_unsettled, "never observed prompt accepted before settle");
    ensure!(saw_turn_done_bg_active, "never observed turn_ended + background_active before settle");
    ensure!(saw_settled, "never observed final session_settled");
    let bg_file = std::fs::read_to_string(work_dir.join("bg_v103.txt"))
        .context("async background job output missing")?;
    ensure!(bg_file.contains("BG_V103_DONE"), "unexpected bg output: {bg_file:?}");

    // --- Part B (V1-04 over structured OMP RPC): live tool approval + durable respond ---
    let perm_cmd = vec![
        omp.to_string_lossy().into_owned(),
        "--mode".into(),
        "rpc".into(),
        "--no-session".into(),
        "--no-lsp".into(),
        "--no-extensions".into(),
        "--no-skills".into(),
        "--no-rules".into(),
        "--no-context-files".into(),
        "--approval-mode=always-ask".into(),
        "--tools=bash".into(),
        "--cwd".into(),
        work_dir.to_string_lossy().into_owned(),
    ];
    let perm_seat = Arc::new(OmpRpcSeat::spawn(perm_cmd.clone(), Some(work_dir.clone())).await?);
    let perm_seat_id = EntityId::new();
    let perm_lease_id = EntityId::new();
    store.register_seat(
        perm_seat_id,
        task_id,
        SeatAdapterId::OmpRpc.as_str(),
        perm_seat.adapter_version(),
        SeatLocation::OmpRpc {
            host: "local".into(),
            remote_session_id: perm_cmd.join(" "),
        },
    )?;
    store.acquire_seat_lease(SeatLeaseRequest {
        lease_id: perm_lease_id,
        seat_id: perm_seat_id,
        holder_task_id: task_id,
        lease_epoch: 1,
        fence_capability: "omp.rpc:v1-04-perm".into(),
    })?;
    let perm_handle = runtime
        .attach(
            perm_seat.clone(),
            SeatAttachment {
                task_id,
                seat_record_id: perm_seat_id,
                lease_id: perm_lease_id,
            },
        )
        .await?;

    let ready_deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    while tokio::time::Instant::now() < ready_deadline {
        if perm_seat.session_lifecycle().await.ready {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    ensure!(perm_seat.session_lifecycle().await.ready, "omp perm seat never became ready");

    runtime
        .submit(
            &perm_handle.location_id,
            "Run the bash command `echo RPC_APPROVED_V104 > rpc_v104.txt` right now.",
        )
        .await?;

    let mut observed_q = None;
    let q_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while tokio::time::Instant::now() < q_deadline {
        let obs = runtime.observe(&perm_handle.location_id).await?;
        if let Some(q) = obs.questions.into_iter().next() {
            observed_q = Some(q);
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    let q = observed_q.context("real OMP RPC never emitted tool approval extension_ui_request")?;
    ensure!(q.question_kind == QuestionKind::ToolPermission, "expected ToolPermission, got {:?}", q.question_kind);
    ensure!(q.text.contains("Allow tool: bash"), "unexpected approval text: {}", q.text);
    eprintln!("V1-04_RPC_QUESTION: {}", serde_json::to_string(&q)?);

    let bindings = runtime
        .observed_question_bindings(&perm_handle.location_id, std::slice::from_ref(&q))
        .await?;
    ensure!(bindings.len() == 1);
    let b = &bindings[0];

    // Stale fingerprint MUST be refused before sending anything.
    let stale_err = runtime
        .respond(SeatRespondRequest {
            location_id: perm_handle.location_id.clone(),
            semantic_question_id: q.question_id.clone(),
            answer: SeatAnswer {
                option_id: None,
                text: None,
                allow: Some(true),
                reason: "stale check".into(),
            },
            deciding_actor: "subject".into(),
            delegation_grant_ref: Some("v1-04-delegated".into()),
            authority_revision: Some(1),
            operation_id: EntityId::new(),
            expected_question_revision: Some(b.question_revision),
            expected_fingerprint: Some("wrong-fingerprint".into()),
            expected_seat_incarnation: Some(b.seat_incarnation),
            expected_lease_epoch: Some(b.lease_epoch),
        })
        .await
        .unwrap_err();
    ensure!(format!("{stale_err:#}").contains("stale_question"));

    // Authorized single-shot approval succeeds and executes the bash command.
    let outcome = runtime
        .respond(SeatRespondRequest {
            location_id: perm_handle.location_id.clone(),
            semantic_question_id: q.question_id.clone(),
            answer: SeatAnswer {
                option_id: None,
                text: None,
                allow: Some(true),
                reason: "authorized single-shot bash approval".into(),
            },
            deciding_actor: "subject".into(),
            delegation_grant_ref: Some("v1-04-delegated".into()),
            authority_revision: Some(1),
            operation_id: EntityId::new(),
            expected_question_revision: Some(b.question_revision),
            expected_fingerprint: Some(b.fingerprint.clone()),
            expected_seat_incarnation: Some(b.seat_incarnation),
            expected_lease_epoch: Some(b.lease_epoch),
        })
        .await?;
    eprintln!("V1-04_RPC_RESPOND: state={} digest={}", outcome.decision_state.as_str(), outcome.effect_input_digest);

    let settle_deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    let mut perm_settled = false;
    while tokio::time::Instant::now() < settle_deadline {
        if perm_seat.session_lifecycle().await.session_settled {
            perm_settled = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    ensure!(perm_settled, "OMP perm seat never settled after approval");
    let approved_file = std::fs::read_to_string(work_dir.join("rpc_v104.txt"))
        .context("approved bash tool did not write rpc_v104.txt")?;
    ensure!(approved_file.contains("RPC_APPROVED_V104"), "unexpected output: {approved_file:?}");

    runtime.close().await?;
    let _ = std::fs::remove_dir_all(&root);
    Ok(())
}
