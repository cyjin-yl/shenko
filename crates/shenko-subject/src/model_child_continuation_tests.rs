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
    record_result(&store, &mut subject, &format!("[delegate] {args}"));
    assert_eq!(
        store.load_subject(subject.agent_id)?.1.state,
        SubjectStepState::ResultRecorded
    );
    Ok((dir, subject, previous))
}

#[tokio::test]
async fn store_s1_missing_answer_rolls_back_continuation() -> anyhow::Result<()> {
    let (_dir, subject, previous) = recorded_continuation(false).await?;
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
        control.action_id,
        step.step_id,
        &paired,
        input.provider_binding.as_ref().unwrap(),
        input.child_provider_bindings.as_deref(),
        &step.software_generation,
        false,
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
        let (dir, subject, previous) = recorded_continuation(foreign).await?;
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
