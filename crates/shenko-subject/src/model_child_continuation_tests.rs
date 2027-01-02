use super::super::{initialize_subject, recorded_decision_output};
use super::*;
use crate::loop_runner::{SubjectLoopState, frozen_input, read_sealed};
use shenko_types::{
    error::ShenkoError,
    output::OutputAction,
    subject::{ControlOutputRejection, SubjectStepState},
};
use tokio_util::sync::CancellationToken;

fn continuation(id: EntityId) -> serde_json::Value {
    serde_json::json!({
        "goal":"继续记录", "system_prompt":"核对记录", "model":"child", "max_tokens":32,
        "budget":{"max_steps":2,"max_tool_calls":1,"max_total_tokens":64},
        "continue_task_id":id,
    })
}

fn assert_replaced(subject: &SubjectLoopState, original: EntityId, reason: &str) -> anyhow::Result<()> {
    let store = &subject.store;
    let retired = store.get_step(&subject.head.branch_id, original)?.unwrap();
    assert_eq!(retired.state, SubjectStepState::Retired);
    assert!(retired.decision_ref.is_none());
    let rejection: ControlOutputRejection =
        serde_json::from_slice(&read_sealed(store, retired.retry_reason_ref.as_ref().unwrap())?)?;
    assert_eq!(rejection.supersedes_step_id, original);
    assert_eq!(rejection.model_result_ref, retired.model_result_ref.unwrap());
    assert_eq!(rejection.model_outcome_ref, retired.model_outcome_ref.unwrap());
    assert_eq!(rejection.error.code, "CONTROL_PROTOCOL_INVALID");
    let detail = rejection.error.details["reason"].as_str().unwrap();
    assert!(detail.contains(reason), "{:?}", rejection.error);
    let (_, next) = store.load_subject(subject.agent_id)?;
    assert_eq!(next.step_id, rejection.replacement_step_id);
    assert_eq!(next.step_id, subject.step.step_id);
    assert_eq!(next.step_no, retired.step_no);
    assert_eq!(next.state, SubjectStepState::Preparing);
    let corrected = frozen_input(store, &next)?;
    assert!(serde_json::to_string(&corrected.payload.messages)?.contains(detail));
    Ok(())
}

#[tokio::test]
async fn fresh_missing_answer_is_rejected_before_target_lookup() -> anyhow::Result<()> {
    let (_dir, store, agent) = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(
            format!("http://{}", listener.local_addr()?),
            "subject-model".into(),
        ),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle, subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);
    let server = tokio::spawn(async move {
        let (mut socket, _) = read_wire(&listener).await;
        reply_calls(
            &mut socket,
            "",
            &[(tool_name("model.child"), continuation(EntityId::new()))],
        )
        .await;
    });
    let run = tokio::spawn(broker.run());
    let original = subject.step.step_id;
    let result = execute_step(1, &[], &mut subject, &CancellationToken::new()).await;
    run.abort();
    assert!(result?.is_none());
    server.await?;
    assert_replaced(&subject, original, "owner_answer")
}

// 用真实委派和终态回执创建可续传任务，保留其冻结路由和剩余额度。
async fn recorded_continuation(
    foreign: bool,
    configure: impl FnOnce(&mut serde_json::Value),
) -> anyhow::Result<(std::path::PathBuf, SubjectLoopState, TaskRecord)> {
    let (dir, store, owner) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(
            format!("http://{}", listener.local_addr()?),
            "subject-model".into(),
        ),
        1,
    )?;
    let mut subject = state(store.clone(), owner)?.with_broker(handle.clone());
    let native = service(&store, handle.clone(), subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation("child", "核对记录", "记录", 64),
    )
    .await;
    let id = store
        .native_task_candidates_after(None, 1)?
        .pop()
        .unwrap()
        .1
        .task_id;
    let server = tokio::spawn(async move {
        let (mut socket, _) = read_wire(&listener).await;
        reply_text(&mut socket, "记录已保存").await;
    });
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || store.external_task(id).unwrap().is_terminal(),
        || id.to_string(),
    )
    .await;
    server.await?;
    run.abort();
    native.close_and_join(0).await;
    let previous = store.external_task(id)?;
    let mut args = continuation(id);
    if foreign {
        // 配对和剩余额度均合法，只有 S1 会核验主体归属。
        args["owner_answer"] = "继续核对".into();
        subject = state(store.clone(), initialize_subject(&store))?.with_broker(handle);
    }
    let _other = foreign.then(|| publish_service(&mut subject, &native));
    let stop = CancellationToken::new();
    stop.cancel();
    execute_step(subject.step.step_no, &[], &mut subject, &stop).await?;
    configure(&mut args);
    let body = super::super::chat_body("", &[(&tool_name("model.child"), args)]);
    super::super::record_result_with_response(&store, &mut subject, "", &body);
    assert_eq!(
        store.load_subject(subject.agent_id)?.1.state,
        SubjectStepState::ResultRecorded
    );
    Ok((dir, subject, previous))
}

fn with_grant(args: &mut serde_json::Value) {
    args["owner_answer"] = "继续核对".into();
    args["reply_grant"] = serde_json::json!({
        "target":{"schema_version":2,"channel":"qq","kind":"group","id":"12345","account":"qq:9"},
        "allowed_message_types":["text"],"expires_at":chrono::Utc::now()+chrono::Duration::hours(1)
    });
}

#[tokio::test]
async fn contradictory_authored_account_still_requests_correction() -> anyhow::Result<()> {
    let (_dir, mut subject, previous) = recorded_continuation(false, |args| {
        with_grant(args);
        args["reply_grant"]["account"] = "qq:10".into();
    }).await?;
    let original = subject.step.step_id;
    let before = subject.store.model_child_budget_usage(previous.task_id)?;
    assert!(execute_step(2, &[], &mut subject, &CancellationToken::new()).await?.is_none());
    assert_eq!(subject.store.model_child_budget_usage(previous.task_id)?, before);
    assert_replaced(&subject, original, "reply grant account contradicts")
}

#[tokio::test]
async fn derived_reply_grant_conflicts_preserve_recorded_step_on_reopen() -> anyhow::Result<()> {
    use shenko_types::subject::{DelegationIntent, ReplyGrant};
    type Fault = fn(&mut DelegationIntent);
    let extra: Fault = |intent| {
        intent.reply_grant = Some(ReplyGrant {
            grant_id: EntityId::new(), task_id: intent.intent_id,
            target_provider: "qq".into(), target_account: "qq:9".into(),
            target_conversation: "12345".into(), reply_to_event_id: EntityId::nil(),
            allowed_message_types: vec!["text".into()],
            expires_at: chrono::Utc::now() + chrono::Duration::hours(1),
        });
    };
    let missing: Fault = |intent| intent.reply_grant = None;
    let wrong_task: Fault = |intent| intent.reply_grant.as_mut().unwrap().task_id = EntityId::new();
    let redirected: Fault = |intent| {
        intent.reply_grant.as_mut().unwrap().target_conversation = "other".into();
    };
    let wrong_id: Fault = |intent| {
        // 即使两个派生副本一致，也必须能由原任务和目标重新推导出授权标识。
        let id = EntityId::new();
        intent.reply_grant.as_mut().unwrap().grant_id = id;
        intent.definition.as_mut().unwrap().input["reply_grant"]["grant_id"] = serde_json::json!(id);
    };
    for (granted, faults) in [
        (false, &[extra][..]),
        (true, &[missing, wrong_task, redirected, wrong_id][..]),
    ] {
        let (dir, subject, previous) = recorded_continuation(false, |args| {
            if granted { with_grant(args); } else { args["owner_answer"] = "继续核对".into(); }
        }).await?;
        let agent = subject.agent_id;
        let head = subject.head.clone();
        let original = subject.step.clone();
        let child = recorded_decision_output(&subject.store, &subject).controls[0].action_id;
        let before = subject.store.model_child_budget_usage(previous.task_id)?;
        drop(subject);
        let reopen = || Store::open(dir.join("store.db"), dir.join("cas")).map(Arc::new);
        let mut resumed = state(reopen()?, agent)?;
        for &fault in faults {
            let outcome = crate::loop_runner::S1_DELEGATION_FAULT.scope(
                fault, execute_step(2, &[], &mut resumed, &CancellationToken::new()),
            ).await;
            drop(resumed);
            let store = reopen()?;
            resumed = state(store.clone(), agent)?;
            assert!(matches!(outcome, Err(ShenkoError::Conflict(_))), "{outcome:?}, {:?}",
                store.get_step(&head.branch_id, original.step_id)?.unwrap().state);
            assert_eq!(serde_json::to_value(&resumed.head)?, serde_json::to_value(&head)?);
            assert_eq!(serde_json::to_value(&resumed.step)?, serde_json::to_value(&original)?);
            assert!(store.committed_intent(child)?.is_none());
            assert!(store.get_task(child)?.is_none());
            assert_eq!(store.external_task(previous.task_id)?.record_revision, previous.record_revision);
            assert_eq!(store.model_child_budget_usage(previous.task_id)?, before);
        }
        // 同一原步去掉故障后能直接提交，避免由不相关的冲突让负例通过。
        assert!(execute_step(2, &[], &mut resumed, &CancellationToken::new()).await?.is_some());
        assert_eq!(resumed.head.committed_step_id, Some(original.step_id));
        let committed = resumed.store.get_step(&head.branch_id, original.step_id)?.unwrap();
        let decision: shenko_types::subject::StepDecision = serde_json::from_slice(
            &read_sealed(&resumed.store, committed.decision_ref.as_ref().unwrap())?,
        )?;
        let grant = &decision.delegated_task_intents[0].reply_grant;
        assert_eq!(grant.is_some(), granted);
        if let Some(grant) = grant {
            assert_eq!(grant.task_id, child);
            assert_eq!(grant.target_account, "qq:9");
            assert_eq!(grant.target_conversation, "12345");
        }
    }
    Ok(())
}

#[tokio::test]
async fn store_s1_missing_answer_rolls_back_continuation() -> anyhow::Result<()> {
    let (_dir, subject, previous) = recorded_continuation(false, |_| {}).await?;
    let store = &subject.store;
    let before = store.model_child_continuation_remaining_budget(previous.task_id)?;
    let mut step = subject.step.clone();
    let input = frozen_input(store, &step)?;
    let output = recorded_decision_output(store, &subject);
    let control = &output.controls[0];
    let OutputAction::DelegateModel { spec } = &control.action else {
        panic!("缺少委派")
    };
    // 还原旧准入产生的契约，绕过新的主体预检，直接测试 Store 的 S1 事务。
    let mut paired = spec.as_ref().clone();
    paired.owner_answer = Some("继续核对".into());
    let mut intent = crate::model_child::prepare_model_delegation(
        store,
        crate::model_child::ModelDelegationRequest {
            agent_id: subject.agent_id,
            task_id: control.action_id,
            step: &step,
            spec: &paired,
            transport: input.provider_binding.as_ref().unwrap(),
            child_provider_bindings: input.child_provider_bindings.as_deref(),
            allow_missing_answer: false,
        },
    )?;
    intent.definition.as_mut().unwrap().input["spec"] = serde_json::to_value(spec)?;
    let mut decision = store
        .committed_decisions_after(subject.agent_id, 0, None, 1)?
        .pop()
        .unwrap()
        .2;
    decision.step_id = step.step_id;
    decision.output = output;
    decision.input_plan_ref = step.input_plan_ref.clone().unwrap();
    decision.model_result_ref = step.model_result_ref.clone();
    decision.delegated_task_intents = vec![intent];
    decision.successor_step_id = EntityId::new();
    step.state = SubjectStepState::Committed;
    step.record_revision = step.record_revision.next();
    step.decision_ref = Some(
        store
            .cas
            .seal_object(
                &serde_json::to_vec(&decision)?,
                "application/json",
                "decisions",
                "StepDecision",
                decision.schema_version,
            )?
            .object,
    );
    let result = store.commit_step_and_advance_head(&step, &subject.head, decision.successor_step_id);
    assert_eq!(
        store.external_task(previous.task_id)?.record_revision,
        previous.record_revision
    );
    assert_eq!(
        store.model_child_continuation_remaining_budget(previous.task_id)?,
        before
    );
    assert!(
        store
            .get_task(decision.delegated_task_intents[0].intent_id)?
            .is_none()
    );
    assert_eq!(
        store.load_subject(subject.agent_id)?.1.state,
        SubjectStepState::ResultRecorded
    );
    let Err(ShenkoError::Protocol(error)) = result else {
        panic!("S1 未返回参数拒绝：{result:?}")
    };
    assert_eq!(error.code, "CONTROL_PROTOCOL_INVALID");
    assert_eq!(error.details["reason"], "owner_answer_required_for_continuation");
    Ok(())
}

#[tokio::test]
async fn recorded_continuation_reopens_replaces_and_commits_correction() -> anyhow::Result<()> {
    for foreign in [false, true] {
        let (dir, subject, previous) = recorded_continuation(foreign, |_| {}).await?;
        let agent = subject.agent_id;
        let original = subject.step.step_id;
        let seq = subject.step.step_no;
        drop(subject);
        let store = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
        let mut subject = state(store.clone(), agent)?;
        let cancel = CancellationToken::new();
        assert!(execute_step(seq, &[], &mut subject, &cancel).await?.is_none());
        assert_replaced(
            &subject,
            original,
            if foreign {
                "continue_target_not_terminal_model_child"
            } else {
                "owner_answer"
            },
        )?;
        assert_eq!(
            store.external_task(previous.task_id)?.record_revision,
            previous.record_revision
        );
        let replacement = record_result(&store, &mut subject, "已停止本次续传。");
        assert!(execute_step(seq, &[], &mut subject, &cancel).await?.is_some());
        assert_eq!(subject.head.committed_step_id, Some(replacement));
    }
    Ok(())
}

#[tokio::test]
async fn continuation_omitting_system_prompt_inherits_frozen_prompt_and_runs() -> anyhow::Result<()> {
    let (dir, store, agent) = fixture();
    store.start_subject_dispatcher()?;
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let endpoint = format!("http://{}", listener.local_addr()?);
    let (wires_tx, mut wires_rx) = tokio::sync::mpsc::unbounded_channel();
    let initial_reasoning = "Thinking through the first step before asking the owner.";
    let server = tokio::spawn(async move {
        let mut turn = 0usize;
        loop {
            let (mut socket, wire) = read_wire(&listener).await;
            wires_tx.send(wire).unwrap();
            turn += 1;
            match turn {
                1 => {
                    let body = serde_json::json!({
                        "choices": [{
                            "message": {
                                "role": "assistant",
                                "content": "",
                                "reasoning_content": initial_reasoning,
                                "tool_calls": [{
                                    "id": "call_0",
                                    "type": "function",
                                    "function": {
                                        "name": "ask",
                                        "arguments": "{\"question\":\"need owner confirmation\"}"
                                    }
                                }]
                            },
                            "finish_reason": "tool_calls"
                        }]
                    })
                    .to_string();
                    socket
                        .write_all(
                            format!(
                                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                                body.len()
                            )
                            .as_bytes(),
                        )
                        .await
                        .unwrap();
                    socket.shutdown().await.unwrap();
                }
                _ => {
                    reply_text(&mut socket, "continued with inherited prompt").await;
                }
            }
        }
    });
    let (broker, handle) = Broker::with_local_provider(
        LocalModelProvider::new(endpoint.clone(), "subject-model".into()),
        1,
    )?;
    let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
    let native = service(&store, handle.clone(), subject.head.software_generation.clone());
    let _publication = publish_service(&mut subject, &native);

    let original_prompt = "INHERITED_FROZEN_CHILD_SYSTEM_PROMPT_678";
    commit_output(
        &store,
        &mut subject,
        1,
        &[],
        &delegation("child-model", original_prompt, "Initial question step.", 128),
    )
    .await;
    let first_id = store
        .native_task_candidates_after(None, 8)?
        .pop()
        .unwrap()
        .1
        .task_id;
    let run = tokio::spawn(broker.run());
    drive_until(
        &native,
        || store.external_task(first_id).unwrap().is_terminal(),
        || first_id.to_string(),
    )
    .await;
    let first_wire = wires_rx.recv().await.unwrap();
    assert!(
        first_wire["messages"][0]["content"]
            .as_str()
            .is_some_and(|s| s.contains(original_prompt)),
        "initial child must receive explicit system_prompt: {first_wire}"
    );

    // Continue the finished child via native tool call while omitting `system_prompt`.
    let stop = CancellationToken::new();
    stop.cancel();
    execute_step(subject.step.step_no, &[], &mut subject, &stop).await?;
    let continue_args = serde_json::json!({
        "goal": "Finish after owner answer.",
        "model": "child-model",
        "max_tokens": 64,
        "budget": {"max_steps": 2, "max_tool_calls": 1, "max_total_tokens": 128},
        "continue_task_id": first_id,
        "owner_answer": "proceed now",
    });
    let body = super::super::chat_body("", &[(&tool_name("model.child"), continue_args)]);
    super::super::record_result_with_response(&store, &mut subject, "", &body);
    let committed = execute_step(subject.step.step_no, &[], &mut subject, &CancellationToken::new()).await?;
    assert!(committed.is_some(), "continuation omitting system_prompt must commit");

    let second_id = store
        .native_task_candidates_after(None, 8)?
        .into_iter()
        .map(|(_, task)| task.task_id)
        .find(|id| *id != first_id)
        .expect("continued model child task");
    drive_until(
        &native,
        || store.native_task_result(second_id).unwrap().is_some(),
        || second_id.to_string(),
    )
    .await;
    let second_wire = wires_rx.recv().await.unwrap();
    assert!(
        second_wire["messages"][0]["content"]
            .as_str()
            .is_some_and(|s| s.contains(original_prompt)),
        "continued child must inherit original frozen system_prompt: {second_wire}"
    );
    let second_result = store.native_task_result(second_id)?.unwrap();
    assert!(matches!(second_result.outcome, TaskOutcome::Succeeded));
    assert_eq!(
        second_result.result.as_ref().unwrap()["answer"],
        "continued with inherited prompt"
    );
    // Inherited step preserves its recorded reasoning_bytes even though transcript strips reasoning text.
    let first_result = store.native_task_result(first_id)?.unwrap();
    assert_eq!(
        first_result.result.as_ref().unwrap()["step_records"][0]["reasoning_bytes"],
        serde_json::json!(initial_reasoning.len())
    );
    assert_eq!(
        second_result.result.as_ref().unwrap()["step_records"][0]["reasoning_bytes"],
        serde_json::json!(initial_reasoning.len())
    );

    // Reopen Store and verify both the explicit-prompt original and inherited-prompt continuation stay readable.
    native.close_and_join(0).await;
    drop(native);
    drop(subject);
    run.abort();
    let _ = run.await;
    drop(handle);
    server.abort();
    let _ = server.await;
    drop(store);

    let reopened = Arc::new(Store::open(dir.join("store.db"), dir.join("cas"))?);
    assert_eq!(
        reopened.model_child_system_prompt(agent, first_id)?.as_deref(),
        Some(original_prompt)
    );
    assert_eq!(
        reopened.model_child_system_prompt(agent, second_id)?.as_deref(),
        Some(original_prompt)
    );
    Ok(())
}

#[tokio::test]
async fn fresh_child_without_system_prompt_is_rejected() -> anyhow::Result<()> {
    for prompt_variant in [None, Some(""), Some("   ")] {
        let (_dir, store, agent) = fixture();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let (broker, handle) = Broker::with_local_provider(
            LocalModelProvider::new(
                format!("http://{}", listener.local_addr()?),
                "subject-model".into(),
            ),
            1,
        )?;
        let mut subject = state(store.clone(), agent)?.with_broker(handle.clone());
        let native = service(&store, handle, subject.head.software_generation.clone());
        let _publication = publish_service(&mut subject, &native);
        let mut args = serde_json::json!({
            "goal": "Fresh child missing prompt",
            "model": "child-model",
            "max_tokens": 64,
        });
        if let Some(prompt) = prompt_variant {
            args["system_prompt"] = serde_json::json!(prompt);
        }
        let server = tokio::spawn(async move {
            let (mut socket, _) = read_wire(&listener).await;
            reply_calls(&mut socket, "", &[(tool_name("model.child"), args)]).await;
        });
        let run = tokio::spawn(broker.run());
        let original = subject.step.step_id;
        let result = execute_step(1, &[], &mut subject, &CancellationToken::new()).await;
        run.abort();
        assert!(result?.is_none());
        server.await?;
        assert_replaced(
            &subject,
            original,
            if prompt_variant.is_none() {
                "system_prompt"
            } else {
                "invalid child semantic prompt"
            },
        )?;
    }
    Ok(())
}

#[tokio::test]
async fn storage_error_during_continuation_lookup_preserves_step_not_protocol_error() -> anyhow::Result<()> {
    let (dir, mut subject, previous) = recorded_continuation(false, |args| {
        args.as_object_mut().unwrap().remove("system_prompt");
        args["owner_answer"] = "继续核对".into();
    })
    .await?;
    let original = subject.step.step_id;
    // Corrupt the previous task's sealed CAS object so inheriting system_prompt hits a storage error.
    let hex = previous
        .input_ref
        .digest
        .canonical_blake3_hex()
        .expect("canonical blake3 hex");
    let object_path = dir.join("cas").join(&hex[..2]).join(&hex[2..4]).join(hex);
    std::fs::remove_file(&object_path)?;
    let outcome = execute_step(2, &[], &mut subject, &CancellationToken::new()).await;
    assert!(
        matches!(outcome, Err(ShenkoError::Storage(_))),
        "storage read failure during continuation lookup must surface ShenkoError::Storage, not CONTROL_PROTOCOL_INVALID: {outcome:?}"
    );
    let kept = subject
        .store
        .get_step(&subject.head.branch_id, original)?
        .unwrap();
    assert_eq!(
        kept.state,
        SubjectStepState::ResultRecorded,
        "recorded step must stay resumable instead of being retired on storage failure"
    );
    assert!(kept.retry_reason_ref.is_none());
    Ok(())
}
